// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::callback_interface::{Interface, Request, SessionManager};
use crate::{Operation, RequestId};
use anyhow::{Error, ensure};
use fuchsia_async as fasync;
use mapping::reader::{BlockService, MAX_READ_BUFFER_SIZE};
use std::borrow::Borrow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use storage_device::buffer::OwnedBuffer;
use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
use storage_units::{BlockSize, page_size};

const DEFAULT_BUFFER_POOL_CAPACITY: usize = MAX_READ_BUFFER_SIZE * 16;

// Matches Fxfs's transfer-buffer cleanup interval so bursty I/O avoids extra decommit syscalls
// while idle pools release their committed pages.
const CLEAN_TRANSFER_BUFFER_INTERVAL: fasync::MonotonicDuration =
    fasync::MonotonicDuration::from_seconds(60);

/// Default fallback implementation of [`BlockService`] for
/// [`callback_interface::Interface`] backends (such as C++ drivers / virtio-block)
/// that return the default implementation from `into_block_service`.
pub struct DefaultCallbackBlockService<I: Interface + ?Sized> {
    orchestrator: Weak<I::Orchestrator>,
    allocator: Arc<BufferAllocator>,
    clean_scheduled: Arc<AtomicBool>,
    cleaner_scope: fasync::Scope,
    block_size: u32,
    max_transfer_bytes: usize,
}

impl<I: Interface + ?Sized> DefaultCallbackBlockService<I> {
    /// Creates a new service with the default transfer-buffer pool capacity.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor, or if the
    /// session manager's block size is not a non-zero power of two or exceeds the default pool
    /// capacity.
    pub fn new(orchestrator: &Arc<I::Orchestrator>) -> Self {
        Self::new_with_pool_capacity(orchestrator, DEFAULT_BUFFER_POOL_CAPACITY)
    }

    /// Creates a new service with a transfer-buffer pool of `pool_capacity` bytes.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor, if the session
    /// manager's block size is not a non-zero power of two, or if `pool_capacity` is smaller than
    /// `max(block_size, page_size())`.
    pub fn new_with_pool_capacity(
        orchestrator: &Arc<I::Orchestrator>,
        pool_capacity: usize,
    ) -> Self {
        let sm: &SessionManager<I> = orchestrator.as_ref().borrow();
        let block_size = sm.block_size();
        let max_transfer_bytes = sm
            .interface
            .get_info()
            .max_transfer_blocks()
            .map(|blocks| {
                let bytes = (blocks.get() as usize).saturating_mul(block_size as usize);
                std::cmp::max(
                    bytes & !(mapping::BLOCK_SIZE as usize - 1),
                    mapping::BLOCK_SIZE as usize,
                )
            })
            .unwrap_or(MAX_READ_BUFFER_SIZE);
        let source = BufferSource::new(pool_capacity);
        let allocator = Arc::new(BufferAllocator::new(
            BlockSize::new(block_size as u64)
                .expect("block_size must be a non-zero power of two")
                .max(page_size().into()),
            source,
        ));

        // Attach the cleaner to a child of the global scope rather than the caller's scope so it
        // survives if the first FIDL connection that initialized this memoized service closes,
        // while still cancelling pending timers when this service is dropped.
        let cleaner_scope = fasync::Scope::global().new_child_with_name("block_service_cleaner");
        Self {
            orchestrator: Arc::downgrade(orchestrator),
            allocator,
            clean_scheduled: Arc::new(AtomicBool::new(false)),
            cleaner_scope,
            block_size,
            max_transfer_bytes,
        }
    }

    fn schedule_clean(&self) {
        // `Relaxed` is sufficient: `scope.spawn` establishes happens-before between `swap(true)`
        // and the timer task's `store(false)`, and `allocator`'s internal mutex synchronizes
        // `clean_transfer_buffer` with subsequent allocations.
        if self.clean_scheduled.load(Ordering::Relaxed)
            || self.clean_scheduled.swap(true, Ordering::Relaxed)
        {
            return;
        }
        let allocator = Arc::downgrade(&self.allocator);
        let scheduled = Arc::clone(&self.clean_scheduled);
        self.cleaner_scope.spawn(async move {
            loop {
                fasync::Timer::new(CLEAN_TRANSFER_BUFFER_INTERVAL).await;

                // Clear `scheduled` before cleaning so a concurrent `allocate_buffer` that acquires
                // the allocator lock after the clean observes `false` and schedules a follow-up
                // clean. If allocations remain in use, keep looping unless another caller already
                // claimed the next timer.
                scheduled.store(false, Ordering::Relaxed);
                if allocator.upgrade().is_none_or(|a| a.clean_transfer_buffer() == 0)
                    || scheduled.swap(true, Ordering::Relaxed)
                {
                    return;
                }
            }
        });
    }

    pub fn orchestrator(&self) -> Option<Arc<I::Orchestrator>> {
        self.orchestrator.upgrade()
    }

    pub fn allocator(&self) -> &Arc<BufferAllocator> {
        &self.allocator
    }
}

impl<I: Interface + ?Sized> BlockService for DefaultCallbackBlockService<I> {
    fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
        let max_len = max_len
            .min(MAX_READ_BUFFER_SIZE)
            .min(self.max_transfer_bytes)
            .min(self.allocator.buffer_source().size());
        let buffer = self.allocator.allocate_buffer_sync_owned(max_len);
        self.schedule_clean();
        Ok(buffer)
    }

    fn read_blocks(
        &self,
        device_offset: u64,
        dest_buffer: OwnedBuffer,
        on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
    ) -> Result<(), Error> {
        let orchestrator =
            self.orchestrator.upgrade().ok_or_else(|| anyhow::anyhow!("Orchestrator dropped"))?;
        let sm: &SessionManager<I> = orchestrator.as_ref().borrow();
        let block_size = self.block_size as u64;
        ensure!(
            device_offset % block_size == 0
                && dest_buffer.len() as u64 % block_size == 0
                && dest_buffer.range().start as u64 % block_size == 0,
            "Unaligned read request: device_offset={device_offset}, len={}, vmo_offset={}",
            dest_buffer.len(),
            dest_buffer.range().start
        );
        let device_block_offset = device_offset / block_size;
        let block_count = (dest_buffer.len() as u64 / block_size) as u32;

        let vmo_offset = dest_buffer.range().start as u64;
        let vmo = self.allocator.buffer_source().vmo().clone();

        let guard = scopeguard::guard((dest_buffer, on_complete), |(dest_buffer, on_complete)| {
            drop(dest_buffer);
            on_complete(Err(
                anyhow::Error::from(zx::Status::CANCELED).context("Block read cancelled")
            ));
        });
        sm.submit_internal_request(
            |request_id: RequestId| Request {
                request_id,
                operation: Operation::Read {
                    device_block_offset,
                    block_count,
                    _unused: 0,
                    vmo_offset,
                    options: block_protocol::ReadOptions::default(),
                },
                trace_flow_id: None,
                vmo: Some(vmo),
            },
            Box::new(move |status| {
                let (dest_buffer, on_complete) = scopeguard::ScopeGuard::into_inner(guard);
                match status {
                    Ok(()) => on_complete(Ok(dest_buffer)),
                    Err(status) => {
                        drop(dest_buffer);
                        on_complete(Err(anyhow::Error::from(status).context("Block read failed")));
                    }
                }
            }),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callback_interface::{Session, SessionManager};
    use crate::{BlockInfo, DeviceInfo};
    use fidl_fuchsia_storage_block as fblock;
    use fuchsia_sync::Mutex;
    use mapping::Extents;
    use mapping::reader::read_aligned_range;
    use std::borrow::Cow;
    use std::ops::ControlFlow;
    use std::pin::pin;

    const BLOCK_SIZE: u32 = 512;

    use crate::testing::MockInterface;

    #[fuchsia::test]
    async fn test_into_block_service_memoization() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let service1 = session_manager.into_block_service(&session_manager);
        let service2 = session_manager.into_block_service(&session_manager);
        assert!(Arc::ptr_eq(&service1, &service2));
    }

    struct CustomBlockService;
    impl BlockService for CustomBlockService {
        fn allocate_buffer(&self, _max_len: usize) -> Result<OwnedBuffer, Error> {
            unimplemented!()
        }
        fn read_blocks(
            &self,
            _device_offset: u64,
            _dest_buffer: OwnedBuffer,
            _on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
        ) -> Result<(), Error> {
            unimplemented!()
        }
    }

    struct CustomInterface {
        custom_service: Arc<CustomBlockService>,
    }

    impl Interface for CustomInterface {
        type Orchestrator = SessionManager<Self>;

        fn get_info(&self) -> Cow<'_, DeviceInfo> {
            Cow::Owned(DeviceInfo::Block(BlockInfo {
                block_count: 100,
                max_transfer_blocks: None,
                device_flags: fblock::DeviceFlag::empty(),
            }))
        }

        fn spawn_session(&self, _session: Arc<Session<Self>>) {}

        fn on_requests(&self, _requests: &[Request]) {}

        fn into_block_service(
            self: Arc<Self>,
            _orchestrator: &Arc<Self::Orchestrator>,
        ) -> Arc<dyn BlockService> {
            self.custom_service.clone()
        }
    }

    #[test]
    fn test_custom_into_block_service_override() {
        let custom_service = Arc::new(CustomBlockService);
        let interface = Arc::new(CustomInterface { custom_service: custom_service.clone() });
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));
        let service = session_manager.into_block_service(&session_manager);
        assert!(Arc::ptr_eq(&service, &(custom_service as Arc<dyn BlockService>)));
    }

    #[fuchsia::test]
    async fn test_default_callback_block_service_weak_ref_no_cycle() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));
        let service = DefaultCallbackBlockService::<MockInterface>::new(&session_manager);
        assert!(service.orchestrator().is_some());

        let weak_sm = Arc::downgrade(&session_manager);
        drop(session_manager);
        assert!(weak_sm.upgrade().is_none());
        assert!(service.orchestrator().is_none());
    }

    #[fuchsia::test]
    async fn test_default_callback_block_service_read_aligned_range() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));
        let service = session_manager.into_block_service(&session_manager);

        let test_data = vec![0xaa_u8; 4096];
        let encoded = (8u64 << 32) | 0u64;
        let extents = Extents::from_encoded([encoded], 0).unwrap();

        let (send, recv) = futures::channel::oneshot::channel();
        let send = Mutex::new(Some(send));
        let read_buf = Mutex::new(Vec::new());

        let service_clone = service.clone();
        read_aligned_range(&extents, 0..4096, &*service_clone, move |buffer_result| {
            let buffer = buffer_result.unwrap();
            let mut read_guard = read_buf.lock();
            buffer.as_ref().append_to(&mut *read_guard);
            if read_guard.len() == 4096 {
                if let Some(s) = send.lock().take() {
                    let _ = s.send(read_guard.clone());
                }
            }
            ControlFlow::Continue(())
        });

        let req = rx.recv().unwrap();
        if let Operation::Read { vmo_offset, .. } = &req.operation {
            req.vmo.as_ref().unwrap().write(&test_data, *vmo_offset).unwrap();
        } else {
            panic!("Expected Operation::Read");
        }
        session_manager.complete_request(req.request_id, Ok(()));

        let result = recv.await.unwrap();
        assert_eq!(result, test_data);
    }

    #[fuchsia::test]
    async fn test_default_callback_block_service_read_aligned_range_failure() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));
        let service = session_manager.into_block_service(&session_manager);

        let encoded = (8u64 << 32) | 0u64;
        let extents = Extents::from_encoded([encoded], 0).unwrap();

        let (send, recv) = futures::channel::oneshot::channel();
        let send = Mutex::new(Some(send));

        let service_clone = service.clone();
        read_aligned_range(&extents, 0..4096, &*service_clone, move |buffer_result| {
            assert!(buffer_result.is_err());
            if let Some(s) = send.lock().take() {
                let _ = s.send(());
            }
            ControlFlow::Break(())
        });

        let req = rx.recv().unwrap();
        session_manager.complete_request(req.request_id, Err(zx::Status::IO));

        recv.await.unwrap();
    }

    #[fuchsia::test]
    async fn test_default_callback_block_service_respects_max_transfer_blocks() {
        struct MaxTransferInterface {
            max_transfer_blocks: Option<std::num::NonZero<u32>>,
        }
        impl Interface for MaxTransferInterface {
            type Orchestrator = SessionManager<Self>;
            fn get_info(&self) -> Cow<'_, DeviceInfo> {
                Cow::Owned(DeviceInfo::Block(BlockInfo {
                    block_count: 1024,
                    max_transfer_blocks: self.max_transfer_blocks,
                    device_flags: fblock::DeviceFlag::empty(),
                }))
            }
            fn spawn_session(&self, _session: Arc<Session<Self>>) {}
            fn on_requests(&self, _requests: &[Request]) {}
        }

        // 16 blocks * 512 bytes = 8192 bytes max transfer size.
        let interface =
            Arc::new(MaxTransferInterface { max_transfer_blocks: std::num::NonZero::new(16) });
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));
        let service = session_manager.into_block_service(&session_manager);

        let buf = service.allocate_buffer(64 * 1024).unwrap();
        assert_eq!(buf.len(), 8192);
    }

    #[fuchsia::test]
    async fn test_dropped_internal_read_callback_completes_with_canceled() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));
        let service = DefaultCallbackBlockService::<MockInterface>::new_with_pool_capacity(
            &session_manager,
            4096,
        );

        let buf = service.allocate_buffer(4096).unwrap();
        assert!(service.allocator().try_allocate_buffer(4096).is_err());

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        service
            .read_blocks(
                0,
                buf,
                Box::new(move |res| {
                    let _ = done_tx.send(res);
                }),
            )
            .unwrap();
        let _req = rx.recv().unwrap();

        // Dropping `session_manager` without completing `_req` drops the stored internal callback,
        // which must free the `OwnedBuffer` and invoke `on_complete` with `zx::Status::CANCELED`.
        drop(session_manager);

        let err = done_rx.recv().unwrap().expect_err("Expected CANCELED error");
        assert_eq!(err.root_cause().downcast_ref::<zx::Status>(), Some(&zx::Status::CANCELED));
        assert!(service.allocator().try_allocate_buffer(4096).is_ok());
    }

    fn make_test_service(
        pool_capacity: usize,
    ) -> (Arc<SessionManager<MockInterface>>, DefaultCallbackBlockService<MockInterface>) {
        let (tx, _rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));
        let service = DefaultCallbackBlockService::<MockInterface>::new_with_pool_capacity(
            &session_manager,
            pool_capacity,
        );
        (session_manager, service)
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_clean_transfer_buffer_after_idle_is_one_shot() {
        let mut now = fasync::MonotonicInstant::from_nanos(0);
        fasync::TestExecutor::advance_to(now).await;

        let (_session_manager, service) = make_test_service(64 * 1024);
        let vmo = service.allocator().vmo().unwrap();

        let buf = service.allocate_buffer(4096).unwrap();
        vmo.write(&[0x5a; 4096], buf.range().start as u64).unwrap();
        drop(buf);
        assert!(vmo.info().unwrap().committed_bytes >= 4096);

        // Not cleaned before the interval elapses, and a second allocation while already armed
        // does not schedule a duplicate timer.
        fasync::TestExecutor::advance_to(
            now + CLEAN_TRANSFER_BUFFER_INTERVAL - fasync::MonotonicDuration::from_seconds(1),
        )
        .await;
        assert!(vmo.info().unwrap().committed_bytes >= 4096);
        drop(service.allocate_buffer(4096).unwrap());

        // Cleaned once the interval elapses, with no further timer armed while idle.
        now += CLEAN_TRANSFER_BUFFER_INTERVAL;
        fasync::TestExecutor::advance_to(now).await;
        assert_eq!(vmo.info().unwrap().committed_bytes, 0);
        assert_eq!(fasync::TestExecutor::next_timer(), None);

        // A later allocation after going idle re-arms cleanup.
        let buf = service.allocate_buffer(4096).unwrap();
        vmo.write(&[0x5b; 4096], buf.range().start as u64).unwrap();
        drop(buf);
        assert!(vmo.info().unwrap().committed_bytes >= 4096);

        now += CLEAN_TRANSFER_BUFFER_INTERVAL;
        fasync::TestExecutor::advance_to(now).await;
        assert_eq!(vmo.info().unwrap().committed_bytes, 0);
        assert_eq!(fasync::TestExecutor::next_timer(), None);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_clean_transfer_buffer_reschedules_when_buffer_crosses_interval() {
        let start = fasync::MonotonicInstant::from_nanos(0);
        fasync::TestExecutor::advance_to(start).await;

        let (_session_manager, service) = make_test_service(64 * 1024);
        let vmo = service.allocator().vmo().unwrap();

        let buf = service.allocate_buffer(4096).unwrap();
        vmo.write(&[0xab; 4096], buf.range().start as u64).unwrap();

        // Timer fires while the buffer is still held (e.g. in-flight read or deferred drop); its
        // pages must remain intact and a follow-up timer must be scheduled.
        fasync::TestExecutor::advance_to(start + CLEAN_TRANSFER_BUFFER_INTERVAL).await;
        assert!(vmo.info().unwrap().committed_bytes >= 4096);
        assert!(fasync::TestExecutor::next_timer().is_some());

        // Dropping the buffer lets the follow-up clean reclaim its pages and then stop.
        drop(buf);
        fasync::TestExecutor::advance_to(start + CLEAN_TRANSFER_BUFFER_INTERVAL * 2).await;
        assert_eq!(vmo.info().unwrap().committed_bytes, 0);
        assert_eq!(fasync::TestExecutor::next_timer(), None);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_clean_transfer_buffer_survives_child_scope_and_cancels_on_drop() {
        let start = fasync::MonotonicInstant::from_nanos(0);
        fasync::TestExecutor::advance_to(start).await;

        // Construct the service inside a child scope that is then cancelled.
        let child_scope = fasync::Scope::new_with_name("test_child");
        let (_session_manager, service) =
            child_scope.compute(async { make_test_service(64 * 1024) }).await;
        child_scope.cancel().await;

        drop(service.allocate_buffer(4096).unwrap());
        fasync::TestExecutor::advance_to(start).await;
        assert!(fasync::TestExecutor::next_timer().is_some());

        // Dropping the service cancels its pending cleanup timer.
        drop(service);
        fasync::TestExecutor::advance_to(start).await;
        assert_eq!(fasync::TestExecutor::next_timer(), None);
    }

    #[fuchsia::test]
    fn test_clean_transfer_buffer_drop_after_executor() {
        let start = fasync::MonotonicInstant::from_nanos(0);

        for expire_timer in [false, true] {
            let mut executor = fasync::TestExecutor::new_with_fake_time();
            executor.set_fake_time(start);
            let (session_manager, service) = make_test_service(4096);

            drop(service.allocate_buffer(4096).unwrap());
            let target = if expire_timer { start + CLEAN_TRANSFER_BUFFER_INTERVAL } else { start };
            assert!(
                executor
                    .run_until_stalled(&mut pin!(fasync::TestExecutor::advance_to(target)))
                    .is_ready()
            );
            assert_eq!(fasync::TestExecutor::next_timer().is_some(), !expire_timer);

            // Mirrors `c_interface` teardown, where the executor is dropped before the
            // `SessionManager` and `DefaultCallbackBlockService`.
            drop(executor);
            if expire_timer {
                drop(service.allocate_buffer(4096).unwrap());
            }
            drop(service);
            drop(session_manager);
        }
    }
}
