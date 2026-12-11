// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context as _, Error};
use block_server::verifier::Verifier;
use block_server::{MapperHandler, serve_mapper_session};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_storage_block as fblock;
use fuchsia_async as fasync;
use futures::channel::oneshot;
use futures::future::FutureExt as _;
use futures::select_biased;
use futures::stream::TryStreamExt as _;
use mapping::reader::BlockService;
use std::sync::Arc;
use storage_device::Device;
use storage_device::buffer::OwnedBuffer;
use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
use storage_units::BlockSize;

/// Test-only adapter that implements [`BlockService`] over a [`Device`].
pub struct DeviceBlockService {
    device: Arc<dyn Device>,
    scope: fasync::Scope,
    // Must remain the last field (Rust drops struct fields in declaration order) so `device`
    // and `scope` are dropped before `with_drop_signal` wakes any teardown waiter.
    _drop_signal: Option<oneshot::Sender<()>>,
}

impl DeviceBlockService {
    pub fn new(device: Arc<dyn Device>) -> Self {
        Self {
            device,
            scope: fasync::Scope::new_with_name("device_block_service"),
            _drop_signal: None,
        }
    }

    /// Returns `self` paired with a future that resolves once `self` is dropped (after `device`
    /// has already been dropped).
    pub fn with_drop_signal(mut self) -> (Self, impl Future<Output = ()> + Send + 'static) {
        let (tx, rx) = oneshot::channel();
        self._drop_signal = Some(tx);
        // Dropping `tx` without sending closes the channel (`Err(Canceled)`), waking `rx`.
        (self, rx.map(|_| ()))
    }
}

impl BlockService for DeviceBlockService {
    fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
        let block_size = BlockSize::new(self.device.block_size() as u64)
            .expect("block_size must be a non-zero power of two");
        let nblocks =
            block_size.align_up_to_blocks(std::cmp::max(max_len as u64, block_size.get()));
        let aligned_len = (nblocks * block_size) as usize;
        let pool_size = (nblocks.next_power_of_two() * block_size) as usize;
        let buffer_source = BufferSource::new(pool_size);
        let allocator = BufferAllocator::new(block_size, buffer_source);
        Ok(Arc::new(allocator).allocate_buffer_sync_owned(aligned_len))
    }

    fn read_blocks(
        &self,
        device_offset: u64,
        mut dest_buffer: OwnedBuffer,
        on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
    ) -> Result<(), Error> {
        let device = self.device.clone();
        self.scope.spawn(async move {
            let res = device.read(device_offset, dest_buffer.as_mut()).await;
            // Drop `device` before invoking `on_complete` so `with_drop_signal` cannot resolve
            // while a completed read task is still holding a clone of `Arc<dyn Device>`.
            drop(device);
            on_complete(res.map(|_| dest_buffer));
        });
        Ok(())
    }
}

/// Test-only helper that runs a `fuchsia.storage.block.Mapper` server backed by a [`Device`] on a
/// dedicated [`fasync::LocalExecutor`] thread.
///
/// Serving on a dedicated thread avoids deadlocks if a test executor worker takes a synchronous
/// page fault on a driver-paged VMO while `DeviceBlockService::read_blocks` schedules reads on the
/// same executor.
///
/// Dropping `DeviceMapper` without calling [`Self::close`] closes the `Mapper` channel and
/// detaches the mapper thread rather than joining it (e.g. on early `?` returns). Callers that
/// expect `device` to be released before continuing must call [`Self::close`].
pub struct DeviceMapper {
    proxy: fblock::MapperProxy,
    thread: std::thread::JoinHandle<()>,
}

impl DeviceMapper {
    /// Spawns a dedicated mapper thread serving `device`.
    pub fn new(device: Arc<dyn Device>) -> Result<Self, Error> {
        let (proxy, server) = create_proxy::<fblock::MapperMarker>();
        let thread = std::thread::Builder::new()
            .name("device-mapper".to_string())
            .spawn(move || {
                fasync::LocalExecutor::default()
                    .run_singlethreaded(serve_device_mapper(device, server.into_stream()));
            })
            .context("spawning device-mapper thread")?;
        Ok(Self { proxy, thread })
    }

    /// Returns a proxy to the mapper service.
    pub fn proxy(&self) -> &fblock::MapperProxy {
        &self.proxy
    }

    /// Closes the mapper service and waits for all sessions, in-flight reads, and detached pager
    /// threads to release `device`.
    ///
    /// Callers must close any open sessions before calling `close()`, or this will wait until
    /// those sessions end.
    pub async fn close(self) {
        let Self { proxy, thread } = self;
        drop(proxy);
        fasync::unblock(move || thread.join().expect("device-mapper thread panicked")).await;
    }
}

/// Serves a [`fblock::MapperRequestStream`] backed by `device`.
async fn serve_device_mapper(device: Arc<dyn Device>, mut stream: fblock::MapperRequestStream) {
    // Hold an active guard on the caller's scope so cooperative `Scope::cancel()` cannot drop this
    // future mid-flight and skip the teardown sequence below (leaving in-flight reads or detached
    // worker threads still holding `device` after cancellation returns).
    let Some(guard) = fasync::Scope::current().active_guard() else {
        return;
    };
    let (service, service_dropped) = DeviceBlockService::new(device).with_drop_signal();
    let read_scope = service.scope.to_handle();
    let service: Arc<dyn BlockService> = Arc::new(service);
    let handler: Arc<dyn MapperHandler> =
        Arc::new(|_mapping_vmo: &zx::Vmo, delivery_queue: zx::Vmo| Verifier::new(delivery_queue));
    let session_scope = fasync::Scope::new();
    // Poll `guard.on_cancel()` first so cancellation stops accepting new sessions immediately,
    // even if an `OpenSession` request is already buffered in `stream`.
    while let Some(request) = select_biased! {
        () = guard.on_cancel().fuse() => None,
        res = stream.try_next().fuse() => res.ok().flatten(),
    } {
        match request {
            fblock::MapperRequest::OpenSession {
                session,
                mapping_vmo,
                port,
                delivery_queue,
                responder,
            } => {
                match serve_mapper_session(
                    handler.clone(),
                    service.clone(),
                    session,
                    mapping_vmo,
                    port,
                    delivery_queue,
                ) {
                    Ok(fut) => {
                        session_scope.spawn(async move {
                            let _ = fut.await;
                        });
                        let _ = responder.send(Ok(()));
                    }
                    Err(status) => {
                        let _ = responder.send(Err(status.into_raw()));
                    }
                }
            }
            fblock::MapperRequest::_UnknownMethod { .. } => {}
        }
    }
    // Teardown order is load-bearing to avoid deadlocks and ensure `device` is fully released
    // before returning:
    //
    // 1. Finish or abort all session tasks. If `stream` closed normally, let open sessions drain
    //    unless the caller's scope is cancelled in the meantime. If cancellation already fired
    //    (exiting the loop above) or arrives now, `guard.on_cancel()` resolves first (it is
    //    level-triggered) and aborts all parent and child session tasks. Dropping those tasks
    //    drops every `PagerThread` / `MapperVmoThread` guard (signaling detached threads to exit)
    //    and releases all session-held `Arc<dyn BlockService>` clones.
    let session_scope_handle = session_scope.to_handle();
    select_biased! {
        () = guard.on_cancel().fuse() => session_scope_handle.abort().await,
        () = session_scope.join().fuse() => {}
    }
    // 2. Cancel all in-flight `Device::read` tasks and close `read_scope` *before* waiting for
    //    detached threads (unconditionally, even on normal stream close, because `Scope::drop`
    //    only aborts asynchronously without awaiting task termination):
    //    - Releases any `Arc<Files>` (e.g. metadata read callbacks) or buffers held by in-flight
    //      reads that could keep `DeviceBlockService` alive or block exiting threads; awaiting
    //      `service_dropped` first would deadlock.
    //    - Releases every read task's `Arc<dyn Device>` clone and prevents exiting threads from
    //      spawning new reads.
    read_scope.cancel().await;
    // 3. Release our own `Arc<dyn BlockService>` so the strong count can reach 0 once all
    //    detached parent and child worker threads finish exiting.
    drop(service);
    // 4. Wait for all detached worker threads to exit and drop the last `Arc<DeviceBlockService>`,
    //    which drops `device` before dropping `_drop_signal`.
    service_dropped.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use mapping::{DELIVERY_VMO_SIZE, Extent, Extents, MappingCommand, RawMappingCommand};
    use storage_device::fake_device::FakeDevice;
    use vmo_fifo::{Alignment, SyncSender};

    #[fuchsia::test]
    async fn test_serve_device_mapper() {
        let device: Arc<dyn Device> = Arc::new(FakeDevice::new(64, 512));
        let block_data = vec![0x5Au8; 8192];
        let mut write_buf = device.allocate_buffer(block_data.len()).await;
        write_buf.as_mut_ptr_slice().copy_from_slice(&block_data);
        device.write(4096, write_buf.as_ref()).await.expect("device write failed");
        drop(write_buf);

        let (mapper_proxy, mapper_server) = create_proxy::<fblock::MapperMarker>();
        let mapper_task =
            fasync::Task::spawn(serve_device_mapper(device, mapper_server.into_stream()));

        let (session_proxy, session_server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(65536).expect("create mapping_vmo failed");
        mapper_proxy
            .open_session(
                session_server,
                mapping_vmo
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .expect("duplicate_handle failed"),
                None,
                None,
            )
            .await
            .expect("open_session fidl failed")
            .expect("open_session failed");

        let (key, paged_vmo) = session_proxy
            .create_vmo(8192, fblock::CreateVmoOptions::empty())
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo failed");

        let extents = vec![Extent::try_new(0..8192, Some(4096)).expect("Extent::try_new failed")];
        let encoded_extents = Extents::try_new(&extents, 0).expect("Extents::try_new failed");
        let mut sender = SyncSender::<RawMappingCommand>::new(mapping_vmo, Alignment::SIZE_8B, 256)
            .expect("SyncSender::new failed");
        let mut payload = sender.reserve_payload(8).expect("reserve_payload failed");
        for (mut chunk, val) in
            payload.data().chunks_mut(8).zip(Extents::encode_extents(&encoded_extents))
        {
            chunk.copy_from_slice(&val.to_le_bytes());
        }
        let cmd = MappingCommand::Mappings {
            key,
            offset: payload.offset() as u32,
            stored_size: 8192,
            uncompressed_size: 8192,
            device_offset: 0,
            metadata_count: 0,
            extent_count: 1,
            encrypted: false,
        };
        payload.commit(cmd.into()).expect("payload commit failed");

        let mut read_buf = vec![0u8; 8192];
        let read_buf = fasync::unblock(move || {
            paged_vmo.read(&mut read_buf, 0).expect("read paged_vmo failed");
            read_buf
        })
        .await;
        assert_eq!(read_buf, block_data);

        session_proxy.close().await.expect("close fidl failed").expect("close session failed");
        drop(mapper_proxy);
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_serve_device_mapper_rejects_bad_payload_offsets() {
        let device: Arc<dyn Device> = Arc::new(FakeDevice::new(64, 512));
        let block_data = vec![0x5Au8; 8192];
        let mut write_buf = device.allocate_buffer(block_data.len()).await;
        write_buf.as_mut_ptr_slice().copy_from_slice(&block_data);
        device.write(4096, write_buf.as_ref()).await.expect("device write failed");
        drop(write_buf);

        let (mapper_proxy, mapper_server) = create_proxy::<fblock::MapperMarker>();
        let mapper_task =
            fasync::Task::spawn(serve_device_mapper(device, mapper_server.into_stream()));

        let (session_proxy, session_server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(65536).expect("create mapping_vmo failed");
        mapper_proxy
            .open_session(
                session_server,
                mapping_vmo
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .expect("duplicate_handle failed"),
                None,
                None,
            )
            .await
            .expect("open_session fidl failed")
            .expect("open_session failed");

        let (oob_key, oob_vmo) = session_proxy
            .create_vmo(8192, fblock::CreateVmoOptions::empty())
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo failed");
        let (misaligned_key, misaligned_vmo) = session_proxy
            .create_vmo(8192, fblock::CreateVmoOptions::empty())
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo failed");
        let (key, paged_vmo) = session_proxy
            .create_vmo(8192, fblock::CreateVmoOptions::empty())
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo failed");

        let extents = vec![Extent::try_new(0..8192, Some(4096)).expect("Extent::try_new failed")];
        let encoded_extents = Extents::try_new(&extents, 0).expect("Extents::try_new failed");
        let mut sender = SyncSender::<RawMappingCommand>::new(mapping_vmo, Alignment::SIZE_8B, 256)
            .expect("SyncSender::new failed");
        let mappings = |key, offset| MappingCommand::Mappings {
            key,
            offset,
            stored_size: 8192,
            uncompressed_size: 8192,
            device_offset: 0,
            metadata_count: 0,
            extent_count: 1,
            encrypted: false,
        };

        // The server must reject commands whose payload offset is out of bounds or misaligned
        // without crashing, fail the affected keys so readers do not hang, and keep processing
        // subsequent commands.
        sender
            .push(mappings(oob_key, u32::MAX - 7).into())
            .expect("push out-of-bounds command failed");
        sender.push(mappings(misaligned_key, 4).into()).expect("push misaligned command failed");

        let mut payload = sender.reserve_payload(8).expect("reserve_payload failed");
        for (mut chunk, val) in
            payload.data().chunks_mut(8).zip(Extents::encode_extents(&encoded_extents))
        {
            chunk.copy_from_slice(&val.to_le_bytes());
        }
        let offset = payload.offset() as u32;
        payload.commit(mappings(key, offset).into()).expect("payload commit failed");

        let mut read_buf = vec![0u8; 8192];
        let read_buf = fasync::unblock(move || {
            let mut bad_buf = vec![0u8; 8192];
            assert_eq!(oob_vmo.read(&mut bad_buf, 0), Err(zx::Status::BAD_STATE));
            assert_eq!(misaligned_vmo.read(&mut bad_buf, 0), Err(zx::Status::BAD_STATE));
            paged_vmo.read(&mut read_buf, 0).expect("read paged_vmo failed");
            read_buf
        })
        .await;
        assert_eq!(read_buf, block_data);

        session_proxy.close().await.expect("close fidl failed").expect("close session failed");
        drop(mapper_proxy);
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_serve_device_mapper_drops_device_after_child_session_shutdown() {
        // Exercise both explicit child-then-parent close and closing the parent while the child
        // channel is still open (repeating 10x to catch teardown timing races).
        for close_child_first in [true, false] {
            for _ in 0..10 {
                let device: Arc<dyn Device> = Arc::new(FakeDevice::new(64, 512));
                let (mapper_proxy, mapper_server) = create_proxy::<fblock::MapperMarker>();
                let mapper_task = fasync::Task::spawn(serve_device_mapper(
                    device.clone(),
                    mapper_server.into_stream(),
                ));

                let (parent_proxy, parent_server) = create_proxy::<fblock::MapperSessionMarker>();
                let parent_vmo = zx::Vmo::create(65536).expect("create parent_vmo");
                let parent_port = zx::Port::create();
                let delivery_queue = zx::Vmo::create(DELIVERY_VMO_SIZE as u64).unwrap();
                mapper_proxy
                    .open_session(
                        parent_server,
                        parent_vmo,
                        Some(parent_port),
                        Some(delivery_queue),
                    )
                    .await
                    .expect("open_session fidl")
                    .expect("open_session");

                let (child_proxy, child_server) = create_proxy::<fblock::MapperSessionMarker>();
                let child_vmo = zx::Vmo::create(65536).expect("create child_vmo");
                let child_port = zx::Port::create();
                parent_proxy
                    .open_child_session(
                        child_server,
                        child_vmo,
                        fblock::ChildSessionOptions {
                            port: Some(child_port),
                            ..Default::default()
                        },
                    )
                    .expect("open_child_session");

                if close_child_first {
                    drop(child_proxy);
                    drop(parent_proxy);
                } else {
                    // Intentionally keep `child_proxy` alive until after `mapper_task` finishes to
                    // verify closing the parent session tears down still-open child sessions.
                    drop(parent_proxy);
                }
                drop(mapper_proxy);
                mapper_task.await;

                // All session and child-session worker threads must have exited and released
                // `device` before `serve_device_mapper` returns.
                assert_eq!(Arc::strong_count(&device), 1);
            }
        }
    }

    #[fuchsia::test]
    async fn test_serve_device_mapper_cancel_drops_device() {
        // Test cancelling both before and after parent/child worker threads are known to be
        // running, and both with client proxies still open and dropped just before cancel
        // (repeating 10x to catch teardown timing races).
        for (ensure_started, drop_proxies_before_cancel) in
            [(true, false), (true, true), (false, false), (false, true)]
        {
            for _ in 0..10 {
                let device: Arc<dyn Device> = Arc::new(FakeDevice::new(64, 512));
                let (mapper_proxy, mapper_server) = create_proxy::<fblock::MapperMarker>();
                let scope = fasync::Scope::new();
                scope.spawn(serve_device_mapper(device.clone(), mapper_server.into_stream()));

                let (parent_proxy, parent_server) = create_proxy::<fblock::MapperSessionMarker>();
                let parent_vmo = zx::Vmo::create(65536).expect("create parent_vmo");
                let parent_port = zx::Port::create();
                let delivery_queue = zx::Vmo::create(DELIVERY_VMO_SIZE as u64).unwrap();
                mapper_proxy
                    .open_session(
                        parent_server,
                        parent_vmo,
                        Some(parent_port),
                        Some(delivery_queue),
                    )
                    .await
                    .expect("open_session fidl")
                    .expect("open_session");

                let (child_proxy, child_server) = create_proxy::<fblock::MapperSessionMarker>();
                let child_vmo = zx::Vmo::create(65536).expect("create child_vmo");
                let child_port = zx::Port::create();
                parent_proxy
                    .open_child_session(
                        child_server,
                        child_vmo,
                        fblock::ChildSessionOptions {
                            port: Some(child_port),
                            ..Default::default()
                        },
                    )
                    .expect("open_child_session");

                if ensure_started {
                    // Round-trip two-way calls on both parent and child so both session loops have
                    // polled and spawned their detached worker threads before cancellation.
                    assert_eq!(
                        parent_proxy
                            .create_vmo(4096, fblock::CreateVmoOptions::empty())
                            .await
                            .expect("create_vmo fidl"),
                        Err(zx::Status::NOT_SUPPORTED.into_raw())
                    );
                    assert_eq!(
                        child_proxy
                            .create_vmo(4096, fblock::CreateVmoOptions::empty())
                            .await
                            .expect("child create_vmo fidl"),
                        Err(zx::Status::NOT_SUPPORTED.into_raw())
                    );
                }

                if drop_proxies_before_cancel {
                    drop(child_proxy);
                    drop(parent_proxy);
                    drop(mapper_proxy);
                }
                scope.cancel().await;

                // Cooperative scope cancellation must wait for detached mapper worker threads to
                // exit and drop `device` before returning.
                assert_eq!(Arc::strong_count(&device), 1);
            }
        }
    }

    #[fuchsia::test]
    async fn test_device_mapper_sync_fault_and_close() {
        let device: Arc<dyn Device> = Arc::new(FakeDevice::new(64, 512));
        let block_data = vec![0x5Au8; 8192];
        let mut write_buf = device.allocate_buffer(block_data.len()).await;
        write_buf.as_mut_ptr_slice().copy_from_slice(&block_data);
        device.write(4096, write_buf.as_ref()).await.expect("device write failed");
        drop(write_buf);

        let mapper = DeviceMapper::new(device.clone()).expect("DeviceMapper::new failed");

        let (session_proxy, session_server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(65536).expect("create mapping_vmo failed");
        mapper
            .proxy()
            .open_session(
                session_server,
                mapping_vmo
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .expect("duplicate_handle failed"),
                None,
                None,
            )
            .await
            .expect("open_session fidl failed")
            .expect("open_session failed");

        let (key, paged_vmo) = session_proxy
            .create_vmo(8192, fblock::CreateVmoOptions::empty())
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo failed");

        let extents = vec![Extent::try_new(0..8192, Some(4096)).expect("Extent::try_new failed")];
        let encoded_extents = Extents::try_new(&extents, 0).expect("Extents::try_new failed");
        let mut sender = SyncSender::<RawMappingCommand>::new(mapping_vmo, Alignment::SIZE_8B, 256)
            .expect("SyncSender::new failed");
        let mut payload = sender.reserve_payload(8).expect("reserve_payload failed");
        for (mut chunk, val) in
            payload.data().chunks_mut(8).zip(Extents::encode_extents(&encoded_extents))
        {
            chunk.copy_from_slice(&val.to_le_bytes());
        }
        let cmd = MappingCommand::Mappings {
            key,
            offset: payload.offset() as u32,
            stored_size: 8192,
            uncompressed_size: 8192,
            device_offset: 0,
            metadata_count: 0,
            extent_count: 1,
            encrypted: false,
        };
        payload.commit(cmd.into()).expect("payload commit failed");

        // Reading synchronously on the test's single-threaded executor must not deadlock because
        // `DeviceMapper` serves reads on a dedicated executor thread.
        let mut read_buf = vec![0u8; 8192];
        paged_vmo.read(&mut read_buf, 0).expect("read paged_vmo failed");
        assert_eq!(read_buf, block_data);

        session_proxy.close().await.expect("close fidl failed").expect("close session failed");
        mapper.close().await;
        assert_eq!(Arc::strong_count(&device), 1);
    }
}
