// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! library for target side of filesystem integrity host-target interaction tests

#![deny(missing_docs)]

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use block_matcher::{
    BlockDeviceMatcher, Guid, create_random_guid, find_block_device, into_guid,
    try_connect_benchmark_block_dir,
};
use fidl_fuchsia_blackout_test::{ControllerRequest, ControllerRequestStream};
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_partitions as fpartitions;
use fs_management::filesystem::BlockConnector;
use fuchsia_async as fasync;
use fuchsia_component::client::{Service, connect_to_protocol};
use fuchsia_component::server::{ServiceFs, ServiceObj};
use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt, future};
use rand::distr::StandardUniform;
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use std::pin::pin;
use std::sync::Arc;

pub mod random_op;
pub mod static_tree;

/// The three steps the target-side of a blackout test needs to implement.
#[async_trait]
pub trait Test {
    /// Setup the test run on the given block_device.
    async fn setup(
        self: Arc<Self>,
        device_label: String,
        device_path: Option<String>,
        seed: u64,
    ) -> Result<()>;
    /// Run the test body on the given device_path.
    async fn test(
        self: Arc<Self>,
        device_label: String,
        device_path: Option<String>,
        seed: u64,
    ) -> Result<()>;
    /// Verify the consistency of the filesystem on the device_path.
    async fn verify(
        self: Arc<Self>,
        device_label: String,
        device_path: Option<String>,
        seed: u64,
    ) -> Result<()>;
}

struct BlackoutController(ControllerRequestStream);

/// A test server, which serves the fuchsia.blackout.test.Controller protocol.
pub struct TestServer<'a, T> {
    fs: ServiceFs<ServiceObj<'a, BlackoutController>>,
    test: Arc<T>,
}

impl<'a, T> TestServer<'a, T>
where
    T: Test + 'static,
{
    /// Create a new test server for this test.
    pub fn new(test: T) -> Result<TestServer<'a, T>> {
        let mut fs = ServiceFs::new();
        fs.dir("svc").add_fidl_service(BlackoutController);
        fs.take_and_serve_directory_handle()?;

        Ok(TestServer { fs, test: Arc::new(test) })
    }

    /// Start serving the outgoing directory. Blocks until all connections are closed.
    pub async fn serve(self) {
        const MAX_CONCURRENT: usize = 10_000;
        let test = self.test;
        self.fs
            .for_each_concurrent(MAX_CONCURRENT, move |stream| {
                handle_request(test.clone(), stream).unwrap_or_else(|e| log::error!("{}", e))
            })
            .await;
    }
}

async fn handle_request<T: Test + 'static>(
    test: Arc<T>,
    BlackoutController(mut stream): BlackoutController,
) -> Result<()> {
    while let Some(request) = stream.try_next().await? {
        handle_controller(test.clone(), request).await?;
    }

    Ok(())
}

async fn handle_controller<T: Test + 'static>(
    test: Arc<T>,
    request: ControllerRequest,
) -> Result<()> {
    match request {
        ControllerRequest::Setup { responder, device_label, device_path, seed } => {
            let res = test.setup(device_label, device_path, seed).await.map_err(|err| {
                log::error!(err:?; "Setup failed");
                zx::Status::INTERNAL.into_raw()
            });
            responder.send(res)?;
        }
        ControllerRequest::Test { responder, device_label, device_path, seed, duration } => {
            let test_fut = test.test(device_label, device_path, seed).map_err(|err| {
                log::error!(err:?; "Test failed");
                zx::Status::INTERNAL.into_raw()
            });
            if duration != 0 {
                // If a non-zero duration is provided, spawn the test and then return after that
                // duration.
                log::info!("starting test and replying in {} seconds...", duration);
                let timer = pin!(fasync::Timer::new(std::time::Duration::from_secs(duration)));
                let res = match future::select(test_fut, timer).await {
                    future::Either::Left((res, _)) => res,
                    future::Either::Right((_, test_fut)) => {
                        fasync::Task::spawn(test_fut.map(|_| ())).detach();
                        Ok(())
                    }
                };
                responder.send(res)?;
            } else {
                // If a zero duration is provided, return once the test step is complete.
                log::info!("starting test...");
                responder.send(test_fut.await)?;
            }
        }
        ControllerRequest::Verify { responder, device_label, device_path, seed } => {
            let res = test.verify(device_label, device_path, seed).await.map_err(|e| {
                // The test tries failing on purpose, so only print errors as warnings.
                log::warn!("{:?}", e);
                zx::Status::BAD_STATE.into_raw()
            });
            responder.send(res)?;
        }
    }

    Ok(())
}

/// Generate a Vec<u8> of random bytes from a seed using a standard distribution.
pub fn generate_content(seed: u64) -> Vec<u8> {
    let mut rng = StdRng::seed_from_u64(seed);

    let size = rng.random_range(1..1 << 16);
    rng.sample_iter(&StandardUniform).take(size).collect()
}

/// This type guid is only used if the test has to create the gpt partition itself. Otherwise, only
/// the label is used to find the partition.
const BLACKOUT_TYPE_GUID: &Guid = &[
    0x68, 0x45, 0x23, 0x01, 0xab, 0x89, 0xef, 0xcd, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
];

const GPT_PARTITION_SIZE: u64 = 60 * 1024 * 1024;
const BENCHMARK_BLOCK_PATH: &str = "/block/tests/benchmark";

async fn find_existing_partition_in(
    device_label: &str,
    benchmark_dir: Option<fio::DirectoryProxy>,
    partitions: Service<fpartitions::PartitionServiceMarker>,
) -> Result<Option<Box<dyn BlockConnector>>> {
    // Prefer the board-configured `/block/tests/benchmark` partition when present, overriding
    // host-side `device_label` lookups and avoiding dynamic GPT partition creation.
    if let Some(benchmark_dir) = benchmark_dir
        && let Some(connector) = try_connect_benchmark_block_dir(benchmark_dir)
            .await
            .context("Failed to check /block/tests/benchmark")?
    {
        return Ok(Some(Box::new(connector)));
    }

    let service_instances =
        partitions.enumerate().await.context("Failed to enumerate partitions")?;
    if let Some(connector) =
        find_block_device(&[BlockDeviceMatcher::Name(device_label)], service_instances.into_iter())
            .await
            .context("Failed to find block device")?
    {
        log::info!(device_label:%; "found existing partition");
        return Ok(Some(Box::new(connector)));
    }
    Ok(None)
}

async fn find_existing_partition(device_label: &str) -> Result<Option<Box<dyn BlockConnector>>> {
    let benchmark_dir =
        fuchsia_fs::directory::open_in_namespace(BENCHMARK_BLOCK_PATH, fio::PERM_READABLE).ok();
    let partitions = Service::open(fpartitions::PartitionServiceMarker)
        .context("Failed to open PartitionService")?;
    find_existing_partition_in(device_label, benchmark_dir, partitions).await
}

/// Set up a partition for testing. Uses `/block/tests/benchmark` if available; otherwise finds or
/// creates a GPT partition matching `device_label`.
pub async fn set_up_partition(device_label: String) -> Result<Box<dyn BlockConnector>> {
    if let Some(connector) = find_existing_partition(&device_label).await? {
        return Ok(connector);
    }

    log::info!(device_label:%; "adding new partition to the system gpt");
    let partitions = Service::open(fpartitions::PartitionServiceMarker)
        .context("Failed to open PartitionService")?;
    let manager = connect_to_protocol::<fpartitions::PartitionsManagerMarker>()
        .context("Failed to connect to PartitionsManager")?;
    let info = manager
        .get_block_info()
        .await
        .context("FIDL error on get_block_info")?
        .map_err(zx::Status::err_from_raw)
        .context("get_block_info failed")?;
    let transaction = manager
        .create_transaction()
        .await
        .context("FIDL error on create_transaction")?
        .map_err(zx::Status::err_from_raw)
        .context("create_transaction failed")?;
    let request = fpartitions::PartitionsManagerAddPartitionRequest {
        transaction: Some(
            transaction
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .context("Failed to duplicate transaction handle")?,
        ),
        name: Some(device_label.clone()),
        type_guid: Some(into_guid(BLACKOUT_TYPE_GUID.clone())),
        instance_guid: Some(into_guid(create_random_guid())),
        num_blocks: Some(GPT_PARTITION_SIZE / info.1 as u64),
        ..Default::default()
    };
    manager
        .add_partition(request)
        .await
        .context("FIDL error on add_partition")?
        .map_err(zx::Status::err_from_raw)
        .context("add_partition failed")?;
    manager
        .commit_transaction(transaction)
        .await
        .context("FIDL error on commit_transaction")?
        .map_err(zx::Status::err_from_raw)
        .context("commit_transaction failed")?;
    let service_instances =
        partitions.enumerate().await.context("Failed to enumerate partitions")?;
    let connector = find_block_device(
        &[BlockDeviceMatcher::Name(&device_label)],
        service_instances.into_iter(),
    )
    .await
    .context("Failed to find block device")?
    .ok_or_else(|| anyhow!("Failed to find newly created partition"))?;
    Ok(Box::new(connector))
}

/// Find an existing test partition. Uses `/block/tests/benchmark` if available; otherwise matches
/// `device_label`.
pub async fn find_partition(device_label: String) -> Result<Box<dyn BlockConnector>> {
    find_existing_partition(&device_label).await?.ok_or_else(|| anyhow!("Block device not found"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::DiscoverableProtocolMarker as _;
    use fidl_fuchsia_storage_block as fblock;
    use vfs::execution_scope::ExecutionScope;

    fn mock_block_service(
        name: &'static str,
        get_info_error: Option<zx::Status>,
    ) -> Arc<vfs::service::Service> {
        vfs::service::host(move |mut stream: fblock::BlockRequestStream| async move {
            while let Some(request) = stream.try_next().await.expect("block stream failed") {
                match request {
                    fblock::BlockRequest::GetInfo { responder } => {
                        let response = match get_info_error {
                            Some(err) => Err(err.into_raw()),
                            None => Ok(fblock::BlockInfo {
                                block_count: 1024,
                                block_size: 4096,
                                max_transfer_size: 4096,
                                flags: fblock::DeviceFlag::empty(),
                            }),
                        };
                        responder.send(response.as_ref().map_err(|e| *e)).expect("GetInfo send");
                    }
                    fblock::BlockRequest::GetName { responder } => {
                        responder.send(zx::sys::ZX_OK, Some(name)).expect("GetName send");
                    }
                    other => panic!("unexpected BlockRequest: {other:?}"),
                }
            }
        })
    }

    fn mock_partition_service(
        scope: &ExecutionScope,
        partition_name: &'static str,
    ) -> Service<fpartitions::PartitionServiceMarker> {
        let dir = vfs::pseudo_directory! {
            "part-000" => vfs::pseudo_directory! {
                "volume" => mock_block_service(partition_name, None),
            },
        };
        let proxy = vfs::directory::serve_read_only(dir, scope.clone());
        Service::from_service_dir_proxy(proxy, fpartitions::PartitionServiceMarker)
    }

    async fn partition_name(connector: &dyn BlockConnector) -> Option<String> {
        let proxy = connector.connect_block().expect("connect_block failed").into_proxy();
        let (status, name) = proxy.get_name().await.expect("get_name FIDL failed");
        zx::ok(status).expect("get_name failed");
        name
    }

    #[fuchsia::test]
    async fn find_existing_partition_prefers_benchmark_block() {
        let scope = ExecutionScope::new();
        let benchmark_dir = vfs::directory::serve_read_only(
            vfs::pseudo_directory! {
                fblock::BlockMarker::PROTOCOL_NAME => mock_block_service("benchmark-part", None),
            },
            scope.clone(),
        );
        let partitions = mock_partition_service(&scope, "fallback-part");

        let connector =
            find_existing_partition_in("fallback-part", Some(benchmark_dir), partitions)
                .await
                .expect("find_existing_partition_in failed")
                .expect("expected benchmark partition");

        assert_eq!(partition_name(&*connector).await.as_deref(), Some("benchmark-part"));
        scope.shutdown();
    }

    #[fuchsia::test]
    async fn find_existing_partition_falls_back_when_benchmark_unavailable() {
        let scope = ExecutionScope::new();
        let block_root = vfs::directory::serve_read_only(vfs::pseudo_directory! {}, scope.clone());
        let unconfigured_dir = fuchsia_fs::directory::open_directory_async(
            &block_root,
            "tests/benchmark",
            fio::PERM_READABLE,
        )
        .expect("open_directory_async failed");

        let connector = find_existing_partition_in(
            "fallback-part",
            Some(unconfigured_dir),
            mock_partition_service(&scope, "fallback-part"),
        )
        .await
        .expect("find_existing_partition_in failed on unconfigured benchmark")
        .expect("expected fallback partition");
        assert_eq!(partition_name(&*connector).await.as_deref(), Some("fallback-part"));

        let connector = find_existing_partition_in(
            "fallback-part",
            None,
            mock_partition_service(&scope, "fallback-part"),
        )
        .await
        .expect("find_existing_partition_in failed when benchmark unrouted")
        .expect("expected fallback partition");
        assert_eq!(partition_name(&*connector).await.as_deref(), Some("fallback-part"));

        scope.shutdown();
    }

    #[fuchsia::test]
    async fn find_existing_partition_propagates_benchmark_error() {
        let scope = ExecutionScope::new();
        let benchmark_dir = vfs::directory::serve_read_only(
            vfs::pseudo_directory! {
                fblock::BlockMarker::PROTOCOL_NAME =>
                    mock_block_service("benchmark-part", Some(zx::Status::IO)),
            },
            scope.clone(),
        );
        let partitions = mock_partition_service(&scope, "fallback-part");

        let err = find_existing_partition_in("fallback-part", Some(benchmark_dir), partitions)
            .await
            .err()
            .expect("expected error from failing benchmark GetInfo");
        assert_eq!(err.root_cause().downcast_ref::<zx::Status>(), Some(&zx::Status::IO));
        scope.shutdown();
    }
}
