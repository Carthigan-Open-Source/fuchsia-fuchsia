// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error, anyhow, bail, ensure};
use blob_pager_and_verifier::{BlobPagerAndVerifier, DeliveryQueueProcessor, TestVmoProvider};
use blob_writer::BlobWriter;
use block_client::BlockClient as _;
use delivery_blob::{CompressionMode, Type1Blob, Type3Blob};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_fs_startup::{CreateOptions, MountOptions};
use fidl_fuchsia_fxfs::BlobCreatorMarker;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_block as fblock;
use fidl_fuchsia_storage_mapping::MappingProviderMarker;
use fidl_fuchsia_storage_partitions as fpartitions;
use fs_management::Fxfs;
use fs_management::filesystem::{BlockConnector, Filesystem as FsManagementFilesystem};
use fuchsia_async::{self as fasync, TimeoutExt as _};
use fuchsia_component::client::{Service, connect_to_protocol, connect_to_protocol_at_dir_svc};
use fuchsia_merkle::Hash;
use fuchsia_runtime::vmar_root_self;
use std::hint::black_box;
use std::slice::from_raw_parts;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use storage_profile::{BlobMessage, Message as _};
use test_vmo_backed_block_server::{
    InitialContents, VmoBackedServer, VmoBackedServerConnector, VmoBackedServerOptions,
};

struct TestBlob {
    data: Vec<u8>,
    delivery_data: Vec<u8>,
    hash: Hash,
}

impl TestBlob {
    fn new_uncompressed(data: Vec<u8>) -> Self {
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);
        Self { data, delivery_data, hash }
    }

    fn new_type1_compressed(data: Vec<u8>) -> Self {
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Always);
        Self { data, delivery_data, hash }
    }

    fn new_type3_compressed(data: Vec<u8>) -> Self {
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type3Blob::generate(&data, CompressionMode::Always);
        Self { data, delivery_data, hash }
    }
}

const BENCHMARK_BLOCK_PATH: &str = "/block/tests/benchmark";

struct TestPartitionEnv {
    partition: Arc<dyn BlockConnector>,
    serving: fs_management::filesystem::ServingMultiVolumeFilesystem,
    volume: fs_management::filesystem::ServingVolume,
    blob_creator: fidl_fuchsia_fxfs::BlobCreatorProxy,
    mapping_provider: fidl_fuchsia_storage_mapping::MappingProviderProxy,
    mapper_proxy: fblock::MapperProxy,
    _gpt: Option<fs_management::filesystem::ServingMultiVolumeFilesystem>,
}

impl TestPartitionEnv {
    async fn new() -> Result<Self, Error> {
        let (partition, _gpt): (Arc<dyn BlockConnector>, _) = if let Some(connector) =
            block_matcher::try_connect_benchmark_block(BENCHMARK_BLOCK_PATH)
                .await
                .context("Failed to check /block/tests/benchmark")?
        {
            (Arc::new(connector), None)
        } else {
            log::info!("Connecting to partition service...");
            let (partition_service, partitions_manager, _gpt) = match (
                Service::open(fpartitions::PartitionServiceMarker),
                connect_to_protocol::<fpartitions::PartitionsManagerMarker>(),
            ) {
                (Ok(service), Ok(manager))
                    if service.clone().enumerate().await.is_ok_and(|list| !list.is_empty()) =>
                {
                    log::info!("Using system GPT partition service on block device.");
                    (service, manager, None)
                }
                _ => {
                    log::warn!(
                        "=========================================================================="
                    );
                    log::warn!(
                        "WARNING: No system GPT partition service found! \
                            Falling back to VmoBackedServer!"
                    );
                    log::warn!(
                        "=========================================================================="
                    );
                    let block_size = 4096u64;
                    let block_count = 256 * 1024 * 1024 / block_size;
                    let vmo = zx::Vmo::create(block_count * block_size)?;
                    let block_server = Arc::new(
                        VmoBackedServer::from_vmo(block_size as u32, vmo)
                            .context("Failed to create VmoBackedServer")?,
                    );
                    let gpt_fs = FsManagementFilesystem::new(
                        VmoBackedServerConnector::new(block_server),
                        fs_management::Gpt { ..fs_management::Gpt::dynamic_child() },
                    );
                    let serving =
                        gpt_fs.serve_multi_volume().await.context("Failed to start GPT")?;
                    let partitions_admin =
                        fuchsia_component::client::connect_to_protocol_at_dir_root::<
                            fpartitions::PartitionsAdminMarker,
                        >(serving.exposed_dir())
                        .context("Failed to connect to PartitionsAdmin")?;
                    let num_blocks = block_matcher::DEFAULT_BENCHMARK_FVM_SIZE_BYTES / block_size;
                    let initial_partitions = vec![fpartitions::PartitionEntry {
                        name: fs_management::format::constants::BENCHMARK_FVM_VOLUME_NAME
                            .to_string(),
                        type_guid: fblock::Guid {
                            value: fs_management::format::constants::BENCHMARK_FVM_TYPE_GUID,
                        },
                        instance_guid: fblock::Guid { value: [1u8; 16] },
                        start_block: 4,
                        num_blocks,
                        flags: 0,
                    }];
                    partitions_admin
                        .reset_partition_table(&initial_partitions)
                        .await
                        .context("FIDL error on reset_partition_table")?
                        .map_err(zx::Status::err_from_raw)
                        .context("Failed to reset partition table")?;
                    let partitions = Service::open_from_dir(
                        serving.exposed_dir(),
                        fpartitions::PartitionServiceMarker,
                    )
                    .context("Failed to open PartitionService from GPT")?;
                    let manager = fuchsia_component::client::connect_to_protocol_at_dir_root::<
                        fpartitions::PartitionsManagerMarker,
                    >(serving.exposed_dir())
                    .context("Failed to connect to PartitionsManager")?;
                    (partitions, manager, Some(serving))
                }
            };

            let partition = block_matcher::find_or_create_test_partition(
                partition_service,
                partitions_manager,
                block_matcher::DEFAULT_BENCHMARK_FVM_SIZE_BYTES,
            )
            .await
            .context("Failed to find or create test partition")?;
            (Arc::new(partition), _gpt)
        };

        log::info!("Formatting Fxfs on test partition...");
        let mut fs = FsManagementFilesystem::new(
            partition.clone(),
            fs_management::Fxfs { allow_type3_blobs: true, ..Default::default() },
        );
        fs.format().await.context("Failed to format Fxfs")?;

        log::info!("Serving Fxfs multi-volume...");
        let serving = fs.serve_multi_volume().await.context("Failed to serve Fxfs")?;
        let volume = serving
            .create_volume(
                "blob",
                CreateOptions::default(),
                MountOptions {
                    as_blob: Some(true),
                    use_driver_blob_paging: Some(true),
                    ..Default::default()
                },
            )
            .await
            .context("Failed to create blob volume")?;

        let blob_creator =
            connect_to_protocol_at_dir_svc::<BlobCreatorMarker>(volume.exposed_dir())
                .context("Failed to connect to BlobCreator")?;
        let mapping_provider =
            connect_to_protocol_at_dir_svc::<MappingProviderMarker>(volume.exposed_dir())
                .context("Failed to connect to MappingProvider")?;

        let block_proxy = partition.connect_block()?.into_proxy();
        let (mapper_proxy, mapper_server) = create_proxy::<fblock::MapperMarker>();
        block_proxy
            .connect_mapper(mapper_server)
            .await
            .context("FIDL error on connect_mapper")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to connect to Mapper")?;

        Ok(Self { partition, serving, volume, blob_creator, mapping_provider, mapper_proxy, _gpt })
    }

    async fn write_blob(&self, blob: &TestBlob) -> Result<(), Error> {
        self.write_blob_with_options(blob, false).await
    }

    async fn write_blob_with_options(
        &self,
        blob: &TestBlob,
        allow_existing: bool,
    ) -> Result<(), Error> {
        let writer_client_end = self
            .blob_creator
            .create(&blob.hash.into(), allow_existing)
            .await
            .context("FIDL error on BlobCreator.Create")?
            .map_err(|e| anyhow!("CreateBlob error: {e:?}"))
            .context("Failed to create blob")?;
        let writer_proxy = writer_client_end.into_proxy();
        let mut blob_writer = BlobWriter::create(writer_proxy, blob.delivery_data.len() as u64)
            .await
            .context("Failed to create BlobWriter")?;
        blob_writer.write(&blob.delivery_data).await.context("Failed to write blob data")?;
        Ok(())
    }

    /// Queries the single contiguous physical device extent `(block_offset, byte_len)` for `hash`
    /// by opening a short-lived `MappingSession` and inspecting the `Mappings` command.
    async fn get_blob_device_extent(&self, hash: &Hash) -> Result<(u64, u64), Error> {
        let (session_proxy, session_server) = fidl::endpoints::create_proxy();
        let mapping_vmo = self
            .mapping_provider
            .open_session(session_server)
            .await
            .context("FIDL error on open_session")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to open mapping session")?;
        let mut receiver = vmo_fifo::Receiver::<mapping::RawMappingCommand>::new(
            mapping_vmo,
            mapping::PENDING_COMMANDS_CAPACITY,
        )
        .context("Failed to create mapping receiver")?;
        let key = 9999;
        session_proxy
            .open(key, hash.as_bytes())
            .await
            .context("FIDL error on MappingSession.Open")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to open blob in mapping session")?;
        let msg = receiver.peek().context("Failed to peek Mappings command")?;
        let cmd = mapping::MappingCommand::decode(&msg).context("Invalid MappingCommand")?;
        let data_extents = match cmd {
            mapping::MappingCommand::Payload {
                payload: mapping::MappingPayload::Blob { data_extents, .. },
                ..
            } => data_extents,
            other => bail!("Expected Blob payload command, got {other:?}"),
        };
        ensure!(
            data_extents.len() == 1,
            "Expected 1 contiguous data extent, got {}",
            data_extents.len()
        );
        let mut iter = data_extents.iter_extents(0);
        let first_extent = iter.next().ok_or_else(|| anyhow!("Expected 1 decoded data extent"))?;
        ensure!(iter.next().is_none(), "Expected a single decoded data extent");
        let device_offset = first_extent
            .device_offset()
            .ok_or_else(|| anyhow!("Expected non-sparse data extent"))?;
        let extent_len = first_extent.len();
        msg.pop().context("Failed to pop Mappings command")?;
        session_proxy
            .close(key)
            .await
            .context("FIDL error on MappingSession.Close")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to close blob in mapping session")?;
        Ok((device_offset / mapping::BLOCK_SIZE, extent_len))
    }

    async fn shutdown(self) -> Result<(), Error> {
        self.serving.shutdown().await.context("Failed to shutdown Fxfs")?;
        Ok(())
    }
}

#[fuchsia::test(threads = 4)]
async fn test_mapper_no_verification_on_gpt_partition() -> Result<(), Error> {
    let env = TestPartitionEnv::new().await?;

    log::info!("Setting up Pager, Port, and Delivery Queue...");
    let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
    let port = zx::Port::create();
    let delivery_queue = zx::Vmo::create(mapping::DELIVERY_VMO_SIZE).unwrap();

    let vmo_provider = Arc::new(TestVmoProvider::new(
        pager.clone(),
        delivery_queue.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
    ));
    let delivery_receiver = vmo_fifo::Receiver::<mapping::RawDeliveryCommand>::new(
        delivery_queue.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
    )
    .context("Failed to create delivery queue receiver")?;
    let _delivery_processor = DeliveryQueueProcessor::spawn(
        delivery_receiver,
        vmo_provider.clone(),
        delivery_queue.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
    )
    .context("Failed to spawn DeliveryQueueProcessor")?;

    log::info!("Opening mapping sessions...");
    let (mapping_session_proxy, mapping_session_server) = fidl::endpoints::create_proxy();
    let mapping_vmo = env
        .mapping_provider
        .open_session(mapping_session_server)
        .await
        .context("FIDL error on open_session")?
        .map_err(zx::Status::err_from_raw)
        .context("Failed to open mapping session")?;

    let (mapper_session_proxy, mapper_session_server) = fidl::endpoints::create_proxy();
    env.mapper_proxy
        .open_session(
            mapper_session_server,
            mapping_vmo,
            Some(port.duplicate_handle(zx::Rights::SAME_RIGHTS)?),
            Some(delivery_queue),
        )
        .await
        .context("FIDL error on Mapper.OpenSession")?
        .map_err(zx::Status::err_from_raw)
        .context("Failed to open mapper session on partition")?;

    let test_blobs = vec![
        TestBlob::new_uncompressed(b"Short uncompressed blob payload".to_vec()),
        TestBlob::new_uncompressed(vec![0x42u8; 3500]),
        TestBlob::new_uncompressed(vec![0x77u8; 32 * 1024]),
        TestBlob::new_type1_compressed(vec![0xAAu8; 64 * 1024]),
        TestBlob::new_type3_compressed(vec![0x55u8; 128 * 1024]),
    ];

    for (idx, blob) in test_blobs.iter().enumerate() {
        log::info!("Writing test blob {idx} (size: {} bytes)...", blob.data.len());
        env.write_blob(blob).await?;

        let key = (idx + 1) as u64;
        log::info!("Opening blob {idx} (key {key}) in mapping session...");
        let uncompressed_size = mapping_session_proxy
            .open(key, blob.hash.as_bytes())
            .await
            .context("FIDL error on MappingSession.Open")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to open blob in mapping session")?;

        assert_eq!(uncompressed_size, blob.data.len() as u64);

        log::info!("Creating paged VMO for blob {idx} (key {key})...");
        let paged_vmo = pager
            .create_vmo(zx::VmoOptions::empty(), &port, key, uncompressed_size)
            .context("Failed to create paged VMO")?;

        vmo_provider.register_vmo(key, paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?);

        log::info!("Reading blob {idx} data back from paged VMO...");
        let expected_len = blob.data.len();
        let paged_vmo_reader = paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        let read_data = fasync::unblock(move || {
            let mut read_buf = vec![0u8; expected_len];
            paged_vmo_reader.read(&mut read_buf, 0).expect("paged vmo read failed");
            read_buf
        })
        .await;
        assert_eq!(&read_data, &blob.data, "Blob {idx} data readback mismatch!");

        vmo_provider.unregister_vmo(key);
        mapping_session_proxy
            .close(key)
            .await
            .context("FIDL error on MappingSession.Close")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to close blob in mapping session")?;
        log::info!("Blob {idx} verified and closed successfully.");
    }

    log::info!("Closing mapper session...");
    mapper_session_proxy
        .close()
        .await
        .context("FIDL error on MapperSession.Close")?
        .map_err(zx::Status::err_from_raw)
        .context("Failed to close mapper session")?;
    env.shutdown().await?;

    log::info!("All blobs read successfully without verification on GPT partition!");
    Ok(())
}

#[fuchsia::test(threads = 4)]
async fn test_mapper_with_verification_on_gpt_partition() -> Result<(), Error> {
    let env = TestPartitionEnv::new().await?;

    log::info!("Initializing BlobPagerAndVerifier...");
    let blob_pager = BlobPagerAndVerifier::new(&env.mapping_provider, &env.mapper_proxy)
        .await
        .context("Failed to create BlobPagerAndVerifier")?;

    let test_blobs = vec![
        TestBlob::new_uncompressed(b"Short uncompressed blob payload".to_vec()),
        TestBlob::new_uncompressed(vec![0x42u8; 3500]),
        TestBlob::new_uncompressed(vec![0x77u8; 32 * 1024]),
        TestBlob::new_type1_compressed(vec![0xAAu8; 64 * 1024]),
        TestBlob::new_type1_compressed(vec![0xBBu8; 200 * 1024]),
        TestBlob::new_type3_compressed(vec![0x55u8; 128 * 1024]),
        TestBlob::new_type3_compressed(vec![0x66u8; 300 * 1024]),
    ];

    for (idx, blob) in test_blobs.iter().enumerate() {
        log::info!("Writing verified test blob {idx} (size: {} bytes)...", blob.data.len());
        env.write_blob(blob).await?;

        log::info!("Creating verified paged VMO for blob {idx}...");
        let root_hash = <[u8; 32]>::from(blob.hash);
        let paged_vmo = blob_pager
            .create_vmo(&root_hash)
            .await
            .context("Failed to create paged VMO via BlobPagerAndVerifier")?;

        log::info!("Reading blob {idx} data back from verified paged VMO...");
        let expected_len = blob.data.len();
        let paged_vmo_reader = paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        let read_data = fasync::unblock(move || {
            let mut read_buf = vec![0u8; expected_len];
            paged_vmo_reader.read(&mut read_buf, 0).expect("paged vmo read failed");
            read_buf
        })
        .await;
        assert_eq!(&read_data, &blob.data, "Blob {idx} data readback mismatch!");
        drop(paged_vmo);
        log::info!("Blob {idx} verified and closed successfully.");
    }

    drop(blob_pager);
    env.shutdown().await?;
    log::info!("All blobs verified successfully over mapper on GPT partition!");
    Ok(())
}

#[fuchsia::test(threads = 4)]
async fn test_mapper_with_verification_corrupted_block_on_gpt_partition() -> Result<(), Error> {
    let env = TestPartitionEnv::new().await?;

    log::info!("Initializing BlobPagerAndVerifier...");
    let blob_pager = BlobPagerAndVerifier::new(&env.mapping_provider, &env.mapper_proxy)
        .await
        .context("Failed to create BlobPagerAndVerifier")?;

    log::info!("Testing verification failure on corrupted disk blocks...");
    let original_data = vec![0x33u8; 32 * 1024];
    let target_blob = TestBlob::new_uncompressed(original_data);
    env.write_blob(&target_blob).await?;

    // Open a temporary mapping session to discover the device block offset of the blob.
    let (temp_session, temp_server) = fidl::endpoints::create_proxy();
    let temp_mapping_vmo = env
        .mapping_provider
        .open_session(temp_server)
        .await
        .context("FIDL error on temp open_session")?
        .map_err(zx::Status::err_from_raw)
        .context("Failed to open temp mapping session")?;
    let temp_key = 1u64;
    let _uncompressed_size = temp_session
        .open(temp_key, target_blob.hash.as_bytes())
        .await
        .context("FIDL error on temp_session.Open")?
        .map_err(zx::Status::err_from_raw)
        .context("Failed to open test blob in temp mapping session")?;

    let mut receiver = vmo_fifo::Receiver::<mapping::RawMappingCommand>::new(
        temp_mapping_vmo,
        mapping::PENDING_COMMANDS_CAPACITY,
    )
    .context("Failed to create receiver for temp mapping vmo")?;
    let msg = receiver.peek().context("Failed to peek temp mapping message")?;
    let cmd = mapping::MappingCommand::decode(&msg)
        .map_err(|e| anyhow!("Invalid mapping command: {e:?}"))?;
    let data_extents = match cmd {
        mapping::MappingCommand::Payload {
            payload: mapping::MappingPayload::Blob { data_extents, .. },
            ..
        } => data_extents,
        other => bail!("Expected Blob payload command, got {other:?}"),
    };
    let first_extent = data_extents
        .iter_extents(0)
        .next()
        .ok_or_else(|| anyhow!("Expected at least one extent for test blob"))?;
    let device_block_offset = first_extent
        .device_offset()
        .ok_or_else(|| anyhow!("Expected non-sparse extent for test blob"))?
        / mapping::BLOCK_SIZE;
    drop(msg);
    drop(receiver);
    temp_session
        .close(temp_key)
        .await
        .context("FIDL error on temp_session.Close")?
        .map_err(zx::Status::err_from_raw)
        .context("Failed to close temp session")?;

    log::info!("Corrupting physical block {device_block_offset} on disk...");
    let block_proxy = env.partition.connect_block()?.into_proxy();
    let block_client = block_client::RemoteBlockClient::new(block_proxy)
        .await
        .context("Failed to create RemoteBlockClient")?;
    let garbage = vec![0xDEu8; 4096];
    block_client
        .write_at(block_client::BufferSlice::Memory(&garbage), device_block_offset * 4096)
        .await
        .context("Failed to overwrite block with garbage")?;
    block_client.flush().await.context("Failed to flush corrupted block")?;

    log::info!("Creating verified paged VMO for blob with corrupted disk block...");
    let root_hash = <[u8; 32]>::from(target_blob.hash);
    let paged_vmo = blob_pager
        .create_vmo(&root_hash)
        .await
        .context("Failed to create paged VMO for test blob")?;

    let paged_vmo_reader = paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
    let read_result = fasync::unblock(move || {
        let mut read_buf = vec![0u8; 4096];
        paged_vmo_reader.read(&mut read_buf, 0)
    })
    .await;
    assert_eq!(
        read_result.expect_err("Paging corrupted block must fail verification!"),
        zx::Status::IO_DATA_INTEGRITY
    );
    drop(paged_vmo);
    log::info!("Corrupted block correctly failed verification with IO_DATA_INTEGRITY.");

    drop(blob_pager);
    env.shutdown().await?;
    log::info!("Corrupted block verification failure test completed successfully!");
    Ok(())
}

// Verifies that unlinking an open blob does not deallocate its extents while held open in a mapping
// session.
#[fuchsia::test(threads = 4)]
async fn test_unlink_open_blob() -> Result<(), Error> {
    let env = TestPartitionEnv::new().await?;

    log::info!("Initialising BlobPagerAndVerifier...");
    let blob_pager = BlobPagerAndVerifier::new(&env.mapping_provider, &env.mapper_proxy)
        .await
        .context("Failed to create BlobPagerAndVerifier")?;

    let blob_a = TestBlob::new_uncompressed(vec![0xAAu8; 65536]);
    env.write_blob(&blob_a).await?;

    log::info!("Opening Blob A...");
    let paged_vmo = blob_pager
        .create_vmo(&blob_a.hash.into())
        .await
        .context("Failed to create paged VMO in BlobPagerAndVerifier")?;

    log::info!("Unlinking Blob A while its VMO is held open...");
    let unlink_res = env
        .volume
        .root()
        .unlink(&format!("{}", blob_a.hash), &fio::UnlinkOptions::default())
        .await
        .context("FIDL error on unlink")?;
    unlink_res.map_err(zx::Status::err_from_raw).context("Failed to unlink Blob A")?;

    log::info!("Syncing filesystem to flush graveyard entries...");
    env.volume
        .root()
        .sync()
        .await
        .context("FIDL error on sync")?
        .map_err(zx::Status::err_from_raw)
        .context("Failed to sync filesystem")?;

    log::info!("Writing Blob B to attempt block reuse...");
    let blob_b = TestBlob::new_uncompressed(vec![0xBBu8; blob_a.data.len()]);
    env.write_blob(&blob_b).await?;

    log::info!("Reading Blob A from paged VMO...");
    let expected_len = blob_a.data.len();
    let paged_vmo_reader = paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
    let read_data = fasync::unblock(move || {
        let mut read_buf = vec![0u8; expected_len];
        paged_vmo_reader.read(&mut read_buf, 0).map(|_| read_buf)
    })
    .await
    .context("read failed on paged VMO")?;

    ensure!(read_data == blob_a.data, "Paged VMO read corrupted data");

    drop(paged_vmo);
    drop(blob_pager);
    env.shutdown().await?;
    log::info!(
        "Successfully verified unlinked blob remained valid and readable if blob remains opened"
    );
    Ok(())
}

// Verifies that calling `BlobPagerAndVerifier::evict` after unlinking an unreferenced blob
// releases Fxfs's open blob handle so deleted blob space is reclaimed without evicting the entire
// LRU cache.
#[fuchsia::test(threads = 4)]
async fn test_evict_reclaims_unlinked_blob_space() -> Result<(), Error> {
    let env = TestPartitionEnv::new().await?;
    let blob_pager = BlobPagerAndVerifier::new(&env.mapping_provider, &env.mapper_proxy)
        .await
        .context("Failed to create BlobPagerAndVerifier")?;

    let query_used_bytes = || async {
        let (status, info) = env.volume.root().query_filesystem().await?;
        zx::Status::ok(status)?;
        Ok::<u64, Error>(info.context("missing FilesystemInfo")?.used_bytes)
    };

    let blob_a = TestBlob::new_uncompressed(vec![0xAAu8; 512 * 1024]);
    env.write_blob(&blob_a).await?;

    let paged_vmo = blob_pager
        .create_vmo(&blob_a.hash.into())
        .await
        .context("Failed to create paged VMO for Blob A")?;
    let paged_vmo_reader = paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
    let byte = fasync::unblock(move || {
        let mut buf = [0u8; 1];
        paged_vmo_reader.read(&mut buf, 0).map(|_| buf[0])
    })
    .await
    .context("Failed to read Blob A")?;
    assert_eq!(byte, 0xAA);
    drop(paged_vmo);

    let used_with_blob = query_used_bytes().await?;

    let unlink_res = env
        .volume
        .root()
        .unlink(&blob_a.hash.to_string(), &fio::UnlinkOptions::default())
        .await
        .context("FIDL error on unlink")?;
    unlink_res.map_err(zx::Status::err_from_raw).context("Failed to unlink Blob A")?;

    // Evict the deleted blob from `BlobPagerAndVerifier` so Fxfs drops its `OpenedNode<FxBlob>`
    // and tombstones the blob.
    blob_pager.evict(&blob_a.hash.into()).await;

    // A subsequent open must miss the cache and observe `NOT_FOUND`.
    let reopen_err = blob_pager
        .create_vmo(&blob_a.hash.into())
        .await
        .expect_err("re-opening evicted deleted blob unexpectedly succeeded");
    assert_eq!(reopen_err.root_cause().downcast_ref::<zx::Status>(), Some(&zx::Status::NOT_FOUND));

    // Wait for Fxfs's background graveyard tombstoner to reclaim the unlinked blob's space.
    let mut reclaimed = false;
    for _ in 0..200 {
        let used_now = query_used_bytes().await?;
        if used_with_blob.saturating_sub(used_now) >= 256 * 1024 {
            reclaimed = true;
            break;
        }
        fasync::Timer::new(std::time::Duration::from_millis(25)).await;
    }
    ensure!(reclaimed, "Expected space for evicted unlinked blob to be reclaimed");

    drop(blob_pager);
    env.shutdown().await?;
    Ok(())
}

#[fuchsia::test(threads = 4)]
async fn test_profile_record_and_replay() -> Result<(), Error> {
    let env = TestPartitionEnv::new().await?;

    let blob_a = TestBlob::new_type1_compressed(vec![0xAAu8; 64 * 1024]);
    let blob_b = TestBlob::new_uncompressed(vec![0xBBu8; 32 * 1024]);
    let blob_c = TestBlob::new_type3_compressed(vec![0xCCu8; 200 * 1024]);
    env.write_blob(&blob_a).await?;
    env.write_blob(&blob_b).await?;
    env.write_blob(&blob_c).await?;

    // 1. Start `.boot` profile recording from `BlobPagerAndVerifier` and read all three blobs.
    let blob_pager_1 = BlobPagerAndVerifier::new(&env.mapping_provider, &env.mapper_proxy)
        .await
        .context("Failed to create BlobPagerAndVerifier (run 1)")?;
    let recording_1 = blob_pager_1
        .start_profile(".boot")
        .await
        .context("Failed to start profile recording (run 1)")?;

    for blob in [&blob_a, &blob_b, &blob_c] {
        let vmo = blob_pager_1.create_vmo(&blob.hash.into()).await?;
        let expected_len = blob.data.len();
        let read_data = fasync::unblock(move || {
            let mut buf = vec![0u8; expected_len];
            vmo.read(&mut buf, 0).expect("paged vmo read failed");
            buf
        })
        .await;
        assert_eq!(read_data, blob.data);
    }

    recording_1.stop().await.context("Failed to stop profile recording (run 1)")?;
    drop(blob_pager_1);

    // 2. Create a fresh `BlobPagerAndVerifier` (empty cache) and start a second `.boot` profile
    // run. It replays `blob_a`, `blob_b`, and `blob_c` into `blob_pager_2`'s VMO cache.
    let blob_pager_2 = BlobPagerAndVerifier::new(&env.mapping_provider, &env.mapper_proxy)
        .await
        .context("Failed to create BlobPagerAndVerifier (run 2)")?;
    let recording_2 = blob_pager_2
        .start_profile(".boot")
        .await
        .context("Failed to start profile recording (run 2)")?;

    // Open `blob_a` and `blob_c` as a client during run 2 without reading them, so only
    // background replay's `ZX_VMO_OP_PREFETCH` faults their pages through the driver. Leave
    // `blob_b` unopened during run 2 so it is filtered out of the new `.boot` recording.
    let vmo_a = blob_pager_2.create_vmo(&blob_a.hash.into()).await?;
    let vmo_c = blob_pager_2.create_vmo(&blob_c.hash.into()).await?;

    // Wait for background replay to prefetch all pages of `blob_a`, `blob_b`, and `blob_c` before
    // stopping `recording_2`, since `stop()` cancels any remaining pending replay work.
    let page_size = zx::system_get_page_size() as u64;
    let expected_pages = [blob_a.data.len(), blob_b.data.len(), blob_c.data.len()]
        .into_iter()
        .map(|len| (len as u64).div_ceil(page_size))
        .sum::<u64>();
    async {
        loop {
            if blob_pager_2.page_fault_counter().read_faults(Ordering::Relaxed) >= expected_pages {
                return Ok::<(), Error>(());
            }
            fasync::Timer::new(std::time::Duration::from_millis(10)).await;
        }
    }
    .on_timeout(std::time::Duration::from_secs(30), || {
        Err(anyhow!("Timed out waiting for profile replay to prefetch blob_a, blob_b, and blob_c"))
    })
    .await?;

    // Stopping `recording_2` stops replay and driver recording, filters out unopened `blob_b`, and
    // commits the new `.boot` profile containing only `blob_a` and `blob_c`.
    recording_2.stop().await.context("Failed to stop profile recording (run 2)")?;
    drop(vmo_a);
    drop(vmo_c);
    drop(blob_pager_2);

    // 3. Call `MappingSession.GetProfile(".boot")` to verify that the persisted `.boot` profile
    // from run 2 contains `blob_a` and both 128 KiB readahead windows of `blob_c`, and filtered
    // out `blob_b`.
    let (mapping_session, mapping_session_server) = fidl::endpoints::create_proxy();
    let _mapping_vmo = env
        .mapping_provider
        .open_session(mapping_session_server)
        .await
        .context("FIDL error on open_session (run 3)")?
        .map_err(zx::Status::err_from_raw)
        .context("Failed to open mapping session (run 3)")?;
    let replay_vmo = mapping_session
        .get_profile(".boot")
        .await
        .context("FIDL error on get_profile (run 3)")?
        .map_err(zx::Status::err_from_raw)
        .context("Failed to get profile (run 3)")?;

    let messages: Vec<_> = BlobMessage::decode_from_vmo(replay_vmo, 4096)
        .context("Failed to decode replay_vmo in run 3")?
        .collect();
    assert_eq!(messages.len(), 3);
    assert!(messages.contains(&BlobMessage { id: blob_a.hash, offset: 0 }));
    assert!(messages.contains(&BlobMessage { id: blob_c.hash, offset: 0 }));
    assert!(messages.contains(&BlobMessage { id: blob_c.hash, offset: 128 * 1024 }));
    assert!(!messages.iter().any(|m| m.id == blob_b.hash));

    env.shutdown().await?;
    Ok(())
}

#[fuchsia::test(threads = 4)]
async fn test_mapper_close_during_read() -> Result<(), Error> {
    let block_size = 4096u64;
    let block_count = 64 * 1024 * 1024 / block_size;
    let vmo = zx::Vmo::create(block_count * block_size)?;
    let block_server = Arc::new(
        VmoBackedServerOptions {
            block_size: block_size as u32,
            initial_contents: InitialContents::FromVmo(vmo),
            max_jitter_usec: Some(5000),
            ..Default::default()
        }
        .build()
        .context("Failed to create VmoBackedServer")?,
    );

    let connector = Arc::new(VmoBackedServerConnector::new(block_server));

    let mut fxfs = FsManagementFilesystem::new(
        connector.clone(),
        Fxfs { allow_type3_blobs: true, ..Default::default() },
    );
    fxfs.format().await.context("Failed to format Fxfs")?;
    let serving = fxfs.serve_multi_volume().await.context("Failed to serve Fxfs")?;
    let volume = serving
        .create_volume(
            "blob",
            CreateOptions::default(),
            MountOptions { as_blob: Some(true), ..Default::default() },
        )
        .await
        .context("Failed to create blob volume")?;

    let blob_creator = connect_to_protocol_at_dir_svc::<BlobCreatorMarker>(volume.exposed_dir())?;
    let mapping_provider =
        connect_to_protocol_at_dir_svc::<MappingProviderMarker>(volume.exposed_dir())?;
    let block_proxy = connector.connect_block()?.into_proxy();
    let (mapper_proxy, mapper_server) = create_proxy::<fblock::MapperMarker>();
    block_proxy
        .connect_mapper(mapper_server)
        .await
        .context("FIDL error on ConnectMapper")?
        .map_err(zx::Status::err_from_raw)
        .context("ConnectMapper failed")?;
    drop(block_proxy);

    let blob = TestBlob::new_type1_compressed(vec![0xAAu8; 128 * 1024]);
    let writer_client_end = blob_creator
        .create(&blob.hash.into(), false)
        .await?
        .map_err(|e| anyhow!("CreateBlob error: {e:?}"))?;
    let mut blob_writer =
        BlobWriter::create(writer_client_end.into_proxy(), blob.delivery_data.len() as u64).await?;
    blob_writer.write(&blob.delivery_data).await?;

    let root_hash = <[u8; 32]>::from(blob.hash);
    let blob_pager = BlobPagerAndVerifier::new(&mapping_provider, &mapper_proxy).await?;
    let paged_vmo = blob_pager.create_vmo(&root_hash).await?;
    fasync::unblock(move || {
        let len = 128 * 1024;
        let addr = vmar_root_self()
            .map(0, &paged_vmo, 0, len, zx::VmarFlags::PERM_READ)
            .expect("vmar map failed");

        // SAFETY: `addr` is mapped for `len` bytes and remains mapped until `unmap` below.
        let slice = unsafe { from_raw_parts(addr as *const u8, len) };

        // Faulting at 0 triggers a 128 KiB readahead that flushes the first 96 KiB early for
        // verification, waking this thread before 96..128 KiB is supplied. Faulting immediately at
        // 96 KiB queues a second pager read that is still in flight when `blob_pager` is dropped
        // below.
        black_box(slice[0]);
        black_box(slice[96 * 1024]);

        // SAFETY: Unmaps the region mapped above after `slice` is no longer used.
        unsafe {
            let _ = vmar_root_self().unmap(addr, len);
        }
    })
    .await;
    drop(blob_pager);

    serving.shutdown().await.context("Failed to shutdown Fxfs")?;
    drop(connector);

    Ok(())
}

/// Tests overwriting an open pager-backed blob (e.g., migrating an uncompressed or Type 1 blob to
/// Type 3 while the blob's VMO is open and actively serving page faults).
#[fuchsia::test(threads = 4)]
async fn test_overwrite_open_blob() -> Result<(), Error> {
    let env = TestPartitionEnv::new().await?;
    let blob_pager = BlobPagerAndVerifier::new(&env.mapping_provider, &env.mapper_proxy)
        .await
        .context("Failed to create BlobPagerAndVerifier")?;

    // Create a 256 KiB payload with distinct contents in each 4 KiB page.
    let mut raw_data = vec![0u8; 256 * 1024];
    for (page_idx, chunk) in raw_data.chunks_mut(4096).enumerate() {
        chunk.fill((page_idx as u8).wrapping_mul(17).wrapping_add(3));
    }

    let initial_blob = TestBlob::new_uncompressed(raw_data.clone());
    let overwritten_blob = TestBlob::new_type3_compressed(raw_data.clone());
    assert_eq!(initial_blob.hash, overwritten_blob.hash);

    log::info!("Writing initial uncompressed blob...");
    env.write_blob(&initial_blob).await?;
    let (initial_device_block, initial_extent_len) =
        env.get_blob_device_extent(&initial_blob.hash).await?;
    assert!(
        initial_extent_len >= raw_data.len() as u64,
        "Expected initial extent ({initial_extent_len}) to cover full payload ({})",
        raw_data.len()
    );

    let root_hash = <[u8; 32]>::from(initial_blob.hash);
    let paged_vmo = blob_pager
        .create_vmo(&root_hash)
        .await
        .context("Failed to create paged VMO via BlobPagerAndVerifier")?;

    // Fault in only the first 64 KiB before overwriting the blob.
    let first_half_len = 64 * 1024;
    let vmo_reader = paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
    let first_read = fasync::unblock(move || {
        let mut buf = vec![0u8; first_half_len];
        vmo_reader.read(&mut buf, 0).expect("paged vmo read of first 64 KiB failed");
        buf
    })
    .await;
    assert_eq!(&first_read[..], &raw_data[..first_half_len]);

    // Overwrite the blob in place with a Type 3 compressed delivery blob while `paged_vmo` is
    // still open and registered with the pager/mapper session.
    log::info!("Overwriting open blob with Type 3 compressed blob...");
    env.write_blob_with_options(&overwritten_blob, true).await?;
    let (overwritten_device_block, _) = env.get_blob_device_extent(&overwritten_blob.hash).await?;
    assert_ne!(
        overwritten_device_block, initial_device_block,
        "Overwritten blob should be allocated at new physical device blocks"
    );

    // Overwrite the old uncompressed blob's physical blocks with garbage to prove that subsequent
    // page faults read from the new compressed blob's extents rather than stale old blocks.
    let block_proxy = env.partition.connect_block()?.into_proxy();
    let block_client = block_client::RemoteBlockClient::new(block_proxy)
        .await
        .context("Failed to create RemoteBlockClient")?;
    let garbage = vec![0xDEu8; raw_data.len()];
    block_client
        .write_at(
            block_client::BufferSlice::Memory(&garbage),
            initial_device_block * mapping::BLOCK_SIZE,
        )
        .await
        .context("Failed to overwrite old blob blocks with garbage")?;
    block_client.flush().await.context("Failed to flush overwritten old blocks")?;

    // Now fault in the remaining 192 KiB of the original `paged_vmo` (which was NOT paged in
    // before the overwrite) and verify the entire 256 KiB matches `raw_data`.
    let total_len = raw_data.len();
    let vmo_reader2 = paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
    let full_read = fasync::unblock(move || {
        let mut buf = vec![0u8; total_len];
        vmo_reader2.read(&mut buf, 0).expect("paged vmo read after overwrite failed");
        buf
    })
    .await;
    assert_eq!(&full_read[..], &raw_data[..]);

    drop(paged_vmo);
    drop(blob_pager);
    env.shutdown().await?;
    Ok(())
}

// Verifies that corrupting a blob's on-disk `BLOB_METADATA` block causes `BlobPagerAndVerifier` to
// report `IO_DATA_INTEGRITY` (rather than hanging on page fault) and allows overwriting and
// reopening the repaired blob cleanly.
#[fuchsia::test(threads = 4)]
async fn test_corrupted_blob_metadata_fails_and_recovers_on_overwrite() -> Result<(), Error> {
    let env = TestPartitionEnv::new().await?;
    let blob_pager = BlobPagerAndVerifier::new(&env.mapping_provider, &env.mapper_proxy)
        .await
        .context("Failed to create BlobPagerAndVerifier")?;

    let mut raw_data = vec![0u8; 64 * 1024];
    for (i, chunk) in raw_data.chunks_exact_mut(4096).enumerate() {
        chunk.fill((i as u8).wrapping_mul(17).wrapping_add(1));
    }
    let blob = TestBlob::new_type3_compressed(raw_data.clone());
    env.write_blob(&blob).await?;

    // Locate the physical device offset of `AttributeId::BLOB_METADATA` via a temporary session.
    let metadata_device_offset = {
        let (session_proxy, session_server) = fidl::endpoints::create_proxy();
        let mapping_vmo = env
            .mapping_provider
            .open_session(session_server)
            .await
            .context("FIDL error on open_session")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to open mapping session")?;
        let mut receiver = vmo_fifo::Receiver::<mapping::RawMappingCommand>::new(
            mapping_vmo,
            mapping::PENDING_COMMANDS_CAPACITY,
        )
        .context("Failed to create mapping receiver")?;
        let temp_key = 9998;
        session_proxy
            .open(temp_key, blob.hash.as_bytes())
            .await
            .context("FIDL error on MappingSession.Open")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to open blob in temporary mapping session")?;
        let msg = receiver.peek().context("Failed to peek Mappings command")?;
        let cmd = mapping::MappingCommand::decode(&msg).context("Invalid MappingCommand")?;
        let metadata_extents = match cmd {
            mapping::MappingCommand::Payload {
                payload: mapping::MappingPayload::Blob { metadata_extents, .. },
                ..
            } => metadata_extents,
            other => bail!("Expected Blob payload command, got {other:?}"),
        };
        ensure!(!metadata_extents.is_empty(), "Expected metadata extents for compressed blob");
        let first_meta = metadata_extents
            .iter_extents(0)
            .next()
            .ok_or_else(|| anyhow!("Expected at least one metadata extent"))?;
        let meta_dev_offset = first_meta
            .device_offset()
            .ok_or_else(|| anyhow!("Expected non-sparse metadata extent"))?;
        msg.pop().context("Failed to pop Mappings command")?;
        session_proxy
            .close(temp_key)
            .await
            .context("FIDL error on MappingSession.Close")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to close temporary mapping session")?;
        meta_dev_offset
    };

    // Corrupt the on-disk `BLOB_METADATA` block directly on the block device.
    let block_proxy = env.partition.connect_block()?.into_proxy();
    let block_client = block_client::RemoteBlockClient::new(block_proxy)
        .await
        .context("Failed to create RemoteBlockClient")?;
    let garbage = vec![0xFFu8; mapping::BLOCK_SIZE as usize];
    block_client
        .write_at(block_client::BufferSlice::Memory(&garbage), metadata_device_offset)
        .await
        .context("Failed to corrupt metadata block")?;
    block_client.flush().await.context("Failed to flush corrupted metadata block")?;

    // Opening or reading the blob must fail cleanly with `IO_DATA_INTEGRITY` (never hang).
    let root_hash = <[u8; 32]>::from(blob.hash);
    match blob_pager.create_vmo(&root_hash).await {
        Err(err) => {
            assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));
        }
        Ok(paged_vmo) => {
            let read_result = fasync::unblock(move || {
                let mut buf = vec![0u8; 4096];
                paged_vmo.read(&mut buf, 0)
            })
            .await;
            assert_eq!(
                read_result.expect_err("Reading blob with corrupt metadata must fail"),
                zx::Status::IO_DATA_INTEGRITY
            );
        }
    }

    // Overwrite the corrupted blob with a clean copy (simulating system-updater repair) and
    // verify that reopening and reading it succeeds.
    env.write_blob_with_options(&blob, true).await?;
    let repaired_vmo =
        blob_pager.create_vmo(&root_hash).await.context("Failed to reopen repaired blob")?;
    let total_len = raw_data.len();
    let read_back = fasync::unblock(move || {
        let mut buf = vec![0u8; total_len];
        repaired_vmo.read(&mut buf, 0).expect("reading repaired blob failed");
        buf
    })
    .await;
    assert_eq!(read_back, raw_data);

    drop(blob_pager);
    env.shutdown().await?;
    Ok(())
}

// End-to-end test of compressed EROFS child VMO paging through the full stack:
// `erofs::VolumeMapper` -> `FileSession.CreateCompressedVmo` -> `BlobPagerAndVerifier` ->
// `block_server` (`"child-pager"` + `"pager"` + `Verifier`) -> Fxfs.
//
// Exercises both compact (`simple_lz4.erofs` at a non-zero APEX-style `file_offset` in an
// uncompressed Fxblob) and full (`simple_lz4_legacy.erofs` in a Type1 compressed Fxblob) zmaps
// starting from a completely cold parent VMO (guaranteeing evicted-zmap fault re-entry concurrently
// with `ChildInlineTail` faults).
#[fuchsia::test(threads = 4)]
async fn test_erofs_compressed_child_paging_end_to_end() -> Result<(), Error> {
    let env = TestPartitionEnv::new().await?;

    let expected_files: Vec<(&str, Vec<u8>)> =
        ["file1", "mixed_compression", "photosynthesis", "quantum"]
            .into_iter()
            .map(|name| {
                let bytes = std::fs::read(format!("/pkg/data/simple/{name}"))
                    .with_context(|| format!("read expected {name}"))?;
                Ok((name, bytes))
            })
            .collect::<Result<_, Error>>()?;

    let compact_erofs_bytes =
        std::fs::read("/pkg/data/simple_lz4.erofs").context("read simple_lz4.erofs")?;
    let legacy_erofs_bytes = std::fs::read("/pkg/data/simple_lz4_legacy.erofs")
        .context("read simple_lz4_legacy.erofs")?;

    // Embed `simple_lz4.erofs` at a 4 KiB offset inside an uncompressed blob (simulating an APEX
    // container where the EROFS image starts at a non-zero offset).
    let compact_file_offset = 4096u64;
    let mut compact_blob_bytes = vec![0xA5u8; compact_file_offset as usize];
    compact_blob_bytes.extend_from_slice(&compact_erofs_bytes);
    let compact_blob = TestBlob::new_uncompressed(compact_blob_bytes);
    env.write_blob(&compact_blob).await.context("write compact EROFS blob")?;

    // Store `simple_lz4_legacy.erofs` inside a Type1 chunked-compressed Fxblob.
    let legacy_blob = TestBlob::new_type1_compressed(legacy_erofs_bytes.clone());
    env.write_blob(&legacy_blob).await.context("write legacy EROFS blob")?;

    async fn wait_for_faults(
        blob_pager: &BlobPagerAndVerifier,
        min_faults: u64,
        context: &str,
    ) -> Result<(), Error> {
        let counter = blob_pager.page_fault_counter();
        async {
            loop {
                if counter.read_faults(Ordering::Relaxed) >= min_faults {
                    return Ok::<(), Error>(());
                }
                fasync::Timer::new(std::time::Duration::from_millis(10)).await;
            }
        }
        .on_timeout(std::time::Duration::from_secs(30), || {
            Err(anyhow!(
                "{context}: timed out waiting for at least {min_faults} page faults (got {})",
                counter.read_faults(Ordering::Relaxed)
            ))
        })
        .await
    }

    let page_size = zx::system_get_page_size() as u64;
    for (label, blob_hash, erofs_bytes, file_offset, expected_compressed_layout) in [
        (
            "compact_lz4_offset_4k",
            compact_blob.hash,
            compact_erofs_bytes,
            compact_file_offset,
            erofs::InodeDataLayout::CompressedCompact,
        ),
        (
            "legacy_lz4_type1_blob",
            legacy_blob.hash,
            legacy_erofs_bytes,
            0u64,
            erofs::InodeDataLayout::CompressedFull,
        ),
    ] {
        // Use a fresh `BlobPagerAndVerifier` per case so `page_fault_counter` starts at 0 with no
        // carry-over from the previous iteration.
        let blob_pager = BlobPagerAndVerifier::new(&env.mapping_provider, &env.mapper_proxy)
            .await
            .with_context(|| format!("{label}: create BlobPagerAndVerifier"))?;
        let faults_before = blob_pager.page_fault_counter().read_faults(Ordering::Relaxed);
        assert_eq!(faults_before, 0, "{label}: fresh BlobPagerAndVerifier must start at 0 faults");

        let root_hash = <[u8; 32]>::from(blob_hash);
        // Opening `parent_vmo` registers the blob without faulting any pages, so the zmap pages
        // in `parent_vmo` start completely unpopulated when `"child-pager"` reads them.
        // Note: `create_vmo` returns a `REFERENCE` child VMO whose `committed_bytes` is always 0
        // in Zircon, so we verify coldness via `page_fault_counter` rather than `parent_vmo.info()`.
        let parent_vmo = blob_pager
            .create_vmo(&root_hash)
            .await
            .with_context(|| format!("{label}: create parent VMO"))?;
        assert!(
            parent_vmo.info()?.flags.contains(zx::VmoInfoFlags::PAGER_BACKED),
            "{label}: parent_vmo must be pager-backed"
        );

        let (session, session_server) =
            fidl::endpoints::create_sync_proxy::<fidl_fuchsia_storage_mapping::FileSessionMarker>();
        blob_pager
            .open_child_session(&root_hash, session_server)
            .map_err(Error::from)
            .with_context(|| format!("{label}: open_child_session"))?;

        let erofs_fs = Arc::new(
            erofs::ErofsFilesystem::new(Arc::new(erofs::readers::VecReader::new(erofs_bytes)))
                .with_context(|| format!("{label}: parse EROFS"))?,
        );
        let mapper = Arc::new(erofs::VolumeMapper::new(session, file_offset));

        let root = erofs_fs.root_node();
        let mut child_vmos = Vec::new();
        let mut mixed_node = None;
        for (name, expected) in &expected_files {
            let Some(erofs::Node::File(file_node)) =
                erofs_fs.lookup(&root, name).with_context(|| format!("{label}: lookup({name})"))?
            else {
                bail!("{label}: {name} is missing or not a file");
            };
            if *name == "file1" {
                assert_eq!(
                    file_node.data_layout(),
                    erofs::InodeDataLayout::FlatInline,
                    "{label}: expected file1 to use FlatInline layout"
                );
            } else if *name == "mixed_compression" {
                assert_eq!(
                    file_node.data_layout(),
                    expected_compressed_layout,
                    "{label}: unexpected EROFS data layout for {name}"
                );
                mixed_node = Some(file_node.clone());
            }
            let mapper_clone = mapper.clone();
            let erofs_fs_clone = erofs_fs.clone();
            // `get_or_create_vmo` uses a synchronous FIDL proxy served on the current executor,
            // so run it on a blocking thread while this async task drives `BlobPagerAndVerifier`.
            let vmo = fasync::unblock(move || {
                mapper_clone.get_or_create_vmo(&erofs_fs_clone, &file_node)
            })
            .await
            .map_err(Error::from)
            .with_context(|| format!("{label}: get_or_create_vmo({name})"))?;
            let vmo_info = vmo.info()?;
            assert!(
                vmo_info.flags.contains(zx::VmoInfoFlags::PAGER_BACKED),
                "{label}: child VMO for {name} must be pager-backed"
            );
            assert_eq!(
                vmo_info.committed_bytes, 0,
                "{label}: child VMO for {name} must start uncommitted"
            );
            child_vmos.push((*name, vmo, expected.clone()));
        }
        assert_eq!(
            blob_pager.page_fault_counter().read_faults(Ordering::Relaxed),
            faults_before,
            "{label}: neither create_vmo nor get_or_create_vmo may fault pages"
        );
        let expected_child_pages: u64 = child_vmos
            .iter()
            .map(|(_, _, expected)| (expected.len() as u64).div_ceil(page_size))
            .sum();

        // Fault all files concurrently (compressed files + FlatInline `file1`) against the cold
        // parent VMO to verify concurrent zmap fault re-entry and `ChildInlineTail` progress.
        let mut handles = Vec::new();
        for (name, vmo, expected) in &child_vmos {
            let vmo_dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
            let expected = expected.clone();
            let name = *name;
            let label = label.to_string();
            handles.push(fasync::unblock(move || -> Result<(), Error> {
                let mut buf = vec![0u8; expected.len()];
                vmo_dup
                    .read(&mut buf, 0)
                    .map_err(Error::from)
                    .with_context(|| format!("{label}: read {name}"))?;
                ensure!(buf == expected, "{label}: content mismatch for {name}");
                Ok(())
            }));
        }
        // Await every blocking reader before returning an error so `blob_pager` is never dropped
        // while another worker is mid-fault.
        let mut first_err = None;
        for handle in handles {
            if let Err(err) = handle.await
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        for (name, vmo, _) in &child_vmos {
            assert!(
                vmo.info()?.committed_bytes > 0,
                "{label}: child VMO for {name} must commit pages on read"
            );
        }
        // Expect at least all child pages plus >= 1 cold parent zmap page fault.
        wait_for_faults(
            &blob_pager,
            faults_before + expected_child_pages + 1,
            &format!("{label}: child reads"),
        )
        .await?;

        // Verify `DONT_NEED` hints succeed on both parent and child VMOs, then open a fresh
        // `FileSession` and child VMO for `mixed_compression` so the second read is guaranteed to
        // fault fresh uncommitted child pages across a second session on the same parent blob.
        let parent_size = parent_vmo.get_size()?;
        parent_vmo
            .op_range(zx::VmoOp::DONT_NEED, 0, parent_size)
            .with_context(|| format!("{label}: DONT_NEED on parent_vmo"))?;
        let (mixed_name, mixed_vmo, mixed_expected) = child_vmos
            .iter()
            .find(|(name, _, _)| *name == "mixed_compression")
            .expect("mixed_compression present");
        mixed_vmo
            .op_range(zx::VmoOp::DONT_NEED, 0, mixed_vmo.get_size()?)
            .with_context(|| format!("{label}: DONT_NEED on {mixed_name}"))?;

        let (session2, session2_server) =
            fidl::endpoints::create_sync_proxy::<fidl_fuchsia_storage_mapping::FileSessionMarker>();
        blob_pager
            .open_child_session(&root_hash, session2_server)
            .map_err(Error::from)
            .with_context(|| format!("{label}: open second child session"))?;
        let mapper2 = Arc::new(erofs::VolumeMapper::new(session2, file_offset));
        let mixed_node = mixed_node.expect("mixed_compression node");
        let mapper2_clone = mapper2.clone();
        let erofs_fs_clone = erofs_fs.clone();
        let fresh_mixed_vmo =
            fasync::unblock(move || mapper2_clone.get_or_create_vmo(&erofs_fs_clone, &mixed_node))
                .await
                .map_err(Error::from)
                .with_context(|| format!("{label}: fresh get_or_create_vmo({mixed_name})"))?;
        let fresh_info = fresh_mixed_vmo.info()?;
        assert!(
            fresh_info.flags.contains(zx::VmoInfoFlags::PAGER_BACKED),
            "{label}: fresh child VMO for {mixed_name} must be pager-backed"
        );
        assert_eq!(
            fresh_info.committed_bytes, 0,
            "{label}: fresh child VMO for {mixed_name} must start uncommitted"
        );
        let faults_before_fresh = blob_pager.page_fault_counter().read_faults(Ordering::Relaxed);
        let expected_fresh_pages = (mixed_expected.len() as u64).div_ceil(page_size);
        let expected_clone = mixed_expected.clone();
        let mixed_name = *mixed_name;
        let fresh_mixed_vmo_dup = fresh_mixed_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        fasync::unblock(move || -> Result<(), Error> {
            let mut buf = vec![0u8; expected_clone.len()];
            fresh_mixed_vmo_dup
                .read(&mut buf, 0)
                .map_err(Error::from)
                .with_context(|| format!("{label}: read fresh {mixed_name}"))?;
            ensure!(buf == expected_clone, "{label}: fresh read mismatch for {mixed_name}");
            Ok(())
        })
        .await?;
        assert!(
            fresh_mixed_vmo.info()?.committed_bytes > 0,
            "{label}: fresh child VMO for {mixed_name} must commit pages on read"
        );
        wait_for_faults(
            &blob_pager,
            faults_before_fresh + expected_fresh_pages,
            &format!("{label}: fresh {mixed_name}"),
        )
        .await?;

        drop(fresh_mixed_vmo);
        drop(mapper2);
        drop(child_vmos);
        drop(mapper);
        drop(parent_vmo);
        drop(blob_pager);
    }

    env.shutdown().await?;
    Ok(())
}
