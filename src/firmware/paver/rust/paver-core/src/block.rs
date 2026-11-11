// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Helpers for opening named block partitions from a capability directory.

use crate::partition::BlockPartitionClient;
use block_client::RemoteBlockClient;
use fidl::endpoints::DiscoverableProtocolMarker as _;
use fidl_fuchsia_storage_block as fblock;
use fidl_next_fuchsia_io as fio;
use std::num::NonZero;

/// Maximum time to wait when probing a named partition entry in a block directory.
///
/// `fshost` pre-creates a `StagedPublisher` (`vfs::remote::remote_dir`) for each configured
/// `block_devices` rule and leaves the server end unserved until a matching partition binds; if no
/// partition on storage satisfies that rule, the channel stays unserved indefinitely, so probes
/// need a finite timeout to return `zx::Status::NOT_FOUND`.
const STAGED_ENTRY_PROBE_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

/// Returns `true` if `name` is a valid single relative directory entry segment.
fn is_valid_partition_segment(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

/// Returns `true` if `channel` already has `ZX_CHANNEL_PEER_CLOSED` asserted.
fn is_channel_peer_closed(channel: &zx::Channel) -> bool {
    channel
        .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
        .to_result()
        .is_ok()
}

/// Probes `block_proxy` with `GetInfo` within [`STAGED_ENTRY_PROBE_TIMEOUT`] to check that the
/// directory entry exists and is served by a block device.
async fn probe_block_entry(block_proxy: &fblock::BlockProxy) -> Result<(), zx::Status> {
    let probe_fut = async {
        match block_proxy.get_info().await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(raw)) => Err(zx::Status::err_from_raw(raw)),
            Err(_) => Err(zx::Status::NOT_FOUND),
        }
    };
    fuchsia_async::TimeoutExt::on_timeout(
        probe_fut,
        fuchsia_async::MonotonicInstant::after(STAGED_ENTRY_PROBE_TIMEOUT),
        || Err(zx::Status::NOT_FOUND),
    )
    .await
}

/// Opens a [`BlockPartitionClient<RemoteBlockClient>`] from an already-probed `block_proxy`.
async fn open_block_partition_client(
    block_proxy: fblock::BlockProxy,
    bounce_buffer_bytes: NonZero<usize>,
    transfer_vmo_pool_bytes: NonZero<usize>,
) -> Result<BlockPartitionClient<RemoteBlockClient>, zx::Status> {
    let client = RemoteBlockClient::new(block_proxy).await?;
    BlockPartitionClient::new(client, bounce_buffer_bytes, transfer_vmo_pool_bytes).await
}

/// Opens a [`BlockPartitionClient<RemoteBlockClient>`] from the direct entry
/// `<block_dir>/<partition_name>`, configuring the client with `bounce_buffer_bytes` and
/// `transfer_vmo_pool_bytes` (see [`BlockPartitionClient::new`]).
///
/// Callers supply the directory whose direct entries are named block partitions (for example, the
/// `/block/ota` directory passed to [`PartitionIo`](crate::partition_io::PartitionIo)). Discovery
/// connects directly to `<partition_name>/fuchsia.storage.block.Block` without enumerating sibling
/// entries or traversing subdirectories, probing `Block.GetInfo` within
/// [`STAGED_ENTRY_PROBE_TIMEOUT`] to confirm the entry is served without requiring its underlying
/// partition label to match `partition_name`.
///
/// # Errors
///
/// - Returns `Err(zx::Status::INVALID_ARGS)` if `transfer_vmo_pool_bytes < bounce_buffer_bytes`.
/// - Returns `Err(zx::Status::NOT_FOUND)` if `partition_name` is not a single relative path segment
///   or no served `<partition_name>` entry responds within [`STAGED_ENTRY_PROBE_TIMEOUT`].
/// - Returns `Err(zx::Status::IO)` (or the underlying [`zx::Status`]) if `block_dir` is closed or
///   probing/opening a session on the block device fails.
pub async fn open_partition_in_block_dir(
    block_dir: &fidl_next::ClientEnd<fio::Directory>,
    partition_name: &str,
    bounce_buffer_bytes: NonZero<usize>,
    transfer_vmo_pool_bytes: NonZero<usize>,
) -> Result<BlockPartitionClient<RemoteBlockClient>, zx::Status> {
    // Fail fast before opening block protocol connections if buffer sizes are invalid.
    if transfer_vmo_pool_bytes < bounce_buffer_bytes {
        return Err(zx::Status::INVALID_ARGS);
    }
    if !is_valid_partition_segment(partition_name) {
        return Err(zx::Status::NOT_FOUND);
    }
    let raw_block_dir = block_dir.as_ref().into_untyped();
    // Best-effort check to tell "directory gone" (`IO`) from "entry missing" (`NOT_FOUND`);
    // concurrent channel closure can still race with the probe below.
    if is_channel_peer_closed(raw_block_dir) {
        return Err(zx::Status::IO);
    }
    let (block_proxy, server_end) = fidl::endpoints::create_proxy::<fblock::BlockMarker>();
    let protocol_path = format!("{partition_name}/{}", fblock::BlockMarker::PROTOCOL_NAME);
    fdio::service_connect_at(raw_block_dir, &protocol_path, server_end.into_channel())?;
    if let Err(err) = probe_block_entry(&block_proxy).await {
        if err == zx::Status::NOT_FOUND {
            if is_channel_peer_closed(raw_block_dir) {
                return Err(zx::Status::IO);
            }
            log::debug!(partition_name; "Partition not found in block_dir");
        }
        return Err(err);
    }
    log::info!(partition_name; "Found partition in block directory");
    open_block_partition_client(block_proxy, bounce_buffer_bytes, transfer_vmo_pool_bytes).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::partition::PartitionClient;
    use fuchsia_async as fasync;
    use fuchsia_component::server::ServiceFs;
    use futures::StreamExt as _;
    use std::task::Poll;

    const TEST_BOUNCE_BYTES: NonZero<usize> = NonZero::new(64 * 1024).unwrap();

    #[derive(Clone, Copy)]
    enum MockBlockBehavior {
        Ready { block_count: u64, block_size: u32 },
        FailGetInfo(zx::Status),
    }

    async fn serve_mock_session(mut stream: fblock::SessionRequestStream) {
        let (server_fifo, _client_fifo) =
            zx::Fifo::<block_client::BlockFifoResponse, block_client::BlockFifoRequest>::create(16)
                .expect("create mock block fifo");
        let mut maybe_fifo = Some(server_fifo);
        let mut next_vmo_id = 1u16;
        while let Some(Ok(req)) = stream.next().await {
            match req {
                fblock::SessionRequest::GetFifo { responder } => match maybe_fifo.take() {
                    Some(fifo) => {
                        let _ = responder.send(Ok(fifo.downcast()));
                    }
                    None => {
                        let _ = responder.send(Err(zx::Status::NO_RESOURCES.into_raw()));
                    }
                },
                fblock::SessionRequest::AttachVmo { vmo: _, responder } => {
                    let id = next_vmo_id;
                    next_vmo_id = next_vmo_id.saturating_add(1);
                    let _ = responder.send(Ok(&fblock::VmoId { id }));
                }
                fblock::SessionRequest::RegisterKey { responder, .. } => {
                    let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                }
                fblock::SessionRequest::Close { responder } => {
                    let _ = responder.send(Ok(()));
                    break;
                }
            }
        }
    }

    /// Serves a mock `fuchsia.storage.block.Block` stream on its own spawned task so live
    /// `OpenSession` connections never block `ServiceFs` from accepting subsequent requests.
    fn spawn_mock_block(
        scope: &fasync::ScopeHandle,
        mut stream: fblock::BlockRequestStream,
        label: Option<&'static str>,
        behavior: MockBlockBehavior,
    ) {
        let session_scope = scope.clone();
        scope.spawn_local(async move {
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    fblock::BlockRequest::GetMetadata { responder } => match label {
                        Some(name) => {
                            let _ = responder.send(Ok(&fblock::PartitionInfo {
                                name: Some(name.to_string()),
                                ..Default::default()
                            }));
                        }
                        None => {
                            let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                        }
                    },
                    fblock::BlockRequest::GetName { responder } => match label {
                        Some(name) => {
                            let _ = responder.send(zx::sys::ZX_OK, Some(name));
                        }
                        None => {
                            let _ = responder.send(zx::sys::ZX_ERR_NOT_SUPPORTED, None);
                        }
                    },
                    fblock::BlockRequest::GetInfo { responder } => match behavior {
                        MockBlockBehavior::Ready { block_count, block_size } => {
                            let _ = responder.send(Ok(&fblock::BlockInfo {
                                block_count,
                                block_size,
                                max_transfer_size: 1024 * 1024,
                                flags: fblock::DeviceFlag::empty(),
                            }));
                        }
                        MockBlockBehavior::FailGetInfo(status) => {
                            let _ = responder.send(Err(status.into_raw()));
                        }
                    },
                    fblock::BlockRequest::OpenSession { session, .. } => {
                        session_scope.spawn_local(serve_mock_session(session.into_stream()));
                    }
                    _ => {}
                }
            }
        });
    }

    /// Verifies [`open_partition_in_block_dir`] direct `<partition_name>` lookup (including entries
    /// whose underlying physical label differs or is unsupported), sibling `StagedPublisher`
    /// isolation, invalid path segment rejection, and propagation of `GetInfo` errors.
    #[fuchsia::test]
    async fn test_open_partition_in_block_dir_scoping_and_discovery() {
        enum MockBlock {
            DirectVbmetaA(fblock::BlockRequestStream),
            AliasedZirconA(fblock::BlockRequestStream),
            GetInfoErr(fblock::BlockRequestStream),
            UnrelatedStagedFts(fblock::BlockRequestStream),
            NestedSubdirEntry(fblock::BlockRequestStream),
        }

        let mut fs = ServiceFs::new_local();
        fs.dir("vbmeta_a").add_fidl_service(MockBlock::DirectVbmetaA);
        fs.dir("zircon_a").add_fidl_service(MockBlock::AliasedZirconA);
        fs.dir("broken_part").add_fidl_service(MockBlock::GetInfoErr);
        fs.dir("fts").add_fidl_service(MockBlock::UnrelatedStagedFts);
        fs.dir("subdir").dir("nested_only").add_fidl_service(MockBlock::NestedSubdirEntry);

        let (block_dir_client, block_dir_server) =
            fidl_next::fuchsia::create_channel::<fio::Directory>();
        fs.serve_connection(fidl::endpoints::ServerEnd::new(block_dir_server.into_untyped()))
            .expect("serve mock block_dir");

        let scope = fasync::Scope::new_with_name("test_block_dir");
        let worker_scope = scope.to_handle();
        scope.spawn_local(async move {
            let mut stalled_streams = Vec::new();
            while let Some(service) = fs.next().await {
                match service {
                    MockBlock::DirectVbmetaA(stream) => {
                        // Simulates a non-GPT block device (`GetMetadata`/`GetName` unsupported).
                        spawn_mock_block(
                            &worker_scope,
                            stream,
                            None,
                            MockBlockBehavior::Ready { block_count: 16, block_size: 512 },
                        );
                    }
                    MockBlock::AliasedZirconA(stream) => {
                        // Simulates an entry published under a normalized name (`"zircon_a"`) whose
                        // underlying partition label (`"zircon-a"`) differs.
                        spawn_mock_block(
                            &worker_scope,
                            stream,
                            Some("zircon-a"),
                            MockBlockBehavior::Ready { block_count: 32, block_size: 512 },
                        );
                    }
                    MockBlock::GetInfoErr(stream) => {
                        spawn_mock_block(
                            &worker_scope,
                            stream,
                            Some("broken_part"),
                            MockBlockBehavior::FailGetInfo(zx::Status::IO_REFUSED),
                        );
                    }
                    MockBlock::UnrelatedStagedFts(stream) => {
                        // Simulates an unserved `StagedPublisher` for an unrelated partition;
                        // opening other partitions must never touch `"fts"`.
                        stalled_streams.push(stream);
                    }
                    MockBlock::NestedSubdirEntry(stream) => {
                        spawn_mock_block(
                            &worker_scope,
                            stream,
                            Some("nested_only"),
                            MockBlockBehavior::FailGetInfo(zx::Status::INTERNAL),
                        );
                    }
                }
            }
        });

        // 1. Direct `"vbmeta_a"` opens via `GetInfo` even when `GetMetadata`/`GetName` return
        // `NOT_SUPPORTED`, without touching unrelated `"fts"`.
        let vbmeta_client = open_partition_in_block_dir(
            &block_dir_client,
            "vbmeta_a",
            TEST_BOUNCE_BYTES,
            TEST_BOUNCE_BYTES,
        )
        .await
        .expect("open vbmeta_a");
        assert_eq!(vbmeta_client.partition_size(), Ok(16 * 512));

        // 2. Entry published under an alias (`"zircon_a"` backed by physical `"zircon-a"`) opens.
        let zircon_client = open_partition_in_block_dir(
            &block_dir_client,
            "zircon_a",
            TEST_BOUNCE_BYTES,
            TEST_BOUNCE_BYTES,
        )
        .await
        .expect("open aliased zircon_a");
        assert_eq!(zircon_client.partition_size(), Ok(32 * 512));

        // 3. Explicit driver `GetInfo` error (`IO_REFUSED`) propagates instead of masking as
        // `NOT_FOUND`.
        assert_eq!(
            open_partition_in_block_dir(
                &block_dir_client,
                "broken_part",
                TEST_BOUNCE_BYTES,
                TEST_BOUNCE_BYTES,
            )
            .await
            .err(),
            Some(zx::Status::IO_REFUSED)
        );

        // 4. Invalid buffer sizes (`transfer_vmo_pool_bytes < bounce_buffer_bytes`) fail fast with
        // `INVALID_ARGS` before probing entries.
        assert_eq!(
            open_partition_in_block_dir(
                &block_dir_client,
                "nonexistent_part",
                TEST_BOUNCE_BYTES,
                NonZero::new(4096).unwrap(),
            )
            .await
            .err(),
            Some(zx::Status::INVALID_ARGS)
        );

        // 5. Empty, `.`, `..`, multi-segment, and nonexistent names return `NOT_FOUND`.
        for invalid_or_missing in
            ["", ".", "..", "subdir/nested_only", "nested_only", "nonexistent_part"]
        {
            assert_eq!(
                open_partition_in_block_dir(
                    &block_dir_client,
                    invalid_or_missing,
                    TEST_BOUNCE_BYTES,
                    TEST_BOUNCE_BYTES,
                )
                .await
                .err(),
                Some(zx::Status::NOT_FOUND),
                "unexpected result for {invalid_or_missing:?}"
            );
        }

        // 6. Closed `block_dir` channel fails immediately with `IO`.
        let (closed_dir, closed_server) = fidl_next::fuchsia::create_channel::<fio::Directory>();
        drop(closed_server);
        assert_eq!(
            open_partition_in_block_dir(
                &closed_dir,
                "zircon_a",
                TEST_BOUNCE_BYTES,
                TEST_BOUNCE_BYTES,
            )
            .await
            .err(),
            Some(zx::Status::IO)
        );

        drop(vbmeta_client);
        drop(zircon_client);
        scope.cancel().await;
    }

    /// Verifies that an unserved exact-name `StagedPublisher` entry (`"zircon_a"`) times out after
    /// [`STAGED_ENTRY_PROBE_TIMEOUT`] under fake time and returns `Err(zx::Status::NOT_FOUND)`.
    #[fuchsia::test]
    fn test_open_partition_in_block_dir_staged_entry_timeout() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let mut fs = ServiceFs::new_local();
        fs.dir("zircon_a").add_fidl_service(|stream: fblock::BlockRequestStream| stream);

        let (block_dir_client, block_dir_server) =
            fidl_next::fuchsia::create_channel::<fio::Directory>();
        fs.serve_connection(fidl::endpoints::ServerEnd::new(block_dir_server.into_untyped()))
            .expect("serve mock block_dir");

        let scope = fasync::Scope::new_with_name("test_staged_timeout");
        scope.spawn_local(async move {
            let mut stalled_streams = Vec::new();
            while let Some(stream) = fs.next().await {
                stalled_streams.push(stream);
            }
        });

        let start = exec.now();
        let mut open_fut = std::pin::pin!(open_partition_in_block_dir(
            &block_dir_client,
            "zircon_a",
            TEST_BOUNCE_BYTES,
            TEST_BOUNCE_BYTES,
        ));

        assert!(matches!(exec.run_until_stalled(&mut open_fut), Poll::Pending));

        // 1 ms before `STAGED_ENTRY_PROBE_TIMEOUT`: still waiting on staged `"zircon_a"`.
        exec.set_fake_time(
            start + STAGED_ENTRY_PROBE_TIMEOUT - zx::MonotonicDuration::from_millis(1),
        );
        exec.wake_expired_timers();
        assert!(matches!(exec.run_until_stalled(&mut open_fut), Poll::Pending));

        // At `STAGED_ENTRY_PROBE_TIMEOUT`: staged `"zircon_a"` times out with `NOT_FOUND`.
        exec.set_fake_time(start + STAGED_ENTRY_PROBE_TIMEOUT);
        exec.wake_expired_timers();
        assert!(matches!(
            exec.run_until_stalled(&mut open_fut),
            Poll::Ready(Err(zx::Status::NOT_FOUND))
        ));
    }
}
