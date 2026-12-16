// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Allocator delegating VMO allocation and deletion to an external `fuchsia.hardware.sysmem.Heap`
//! driver registered via `fuchsia.hardware.sysmem.Sysmem.RegisterHeap` or `RegisterHeapV2`.

use crate::memory_allocator::{
    DestroyCallbacks, MemoryAllocator, MemoryAllocatorOwner, next_allocator_id,
};
use fidl_fuchsia_hardware_sysmem as fhw_sysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_inspect as inspect;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

#[derive(Copy, Clone, Debug)]
struct BufferKey {
    buffer_collection_id: u64,
    buffer_index: u32,
}

/// Allocates and frees VMOs through an external [`fhw_sysmem::HeapSynchronousProxy`].
///
/// Using a synchronous proxy keeps `MemoryAllocator::allocate` atomic with respect to
/// `LocalExecutor` turns so no other client requests interleave mid-collection allocation.
///
/// # Deadlock-avoidance precondition
///
/// Because [`allocate`](MemoryAllocator::allocate) and [`delete`](MemoryAllocator::delete) make
/// blocking synchronous FIDL calls with [`zx::MonotonicInstant::INFINITE`] on the single-threaded
/// `LocalExecutor`, the external `Heap` server must run on a separate thread or process (never on
/// the same `LocalExecutor`).
pub struct ExternalMemoryAllocator {
    id: u64,
    owner: Weak<RefCell<dyn MemoryAllocatorOwner>>,
    // Declared before `heap` and `destroy_callbacks` so dropping `ExternalMemoryAllocator` cancels
    // `watcher_task` first (dropping any cloned `Heap` proxy inside the watcher future).
    watcher_task: Option<fuchsia_async::Task<()>>,
    heap: Rc<fhw_sysmem::HeapSynchronousProxy>,
    heap_properties: fhw_sysmem::HeapProperties,
    // Keyed by the returned `parent_vmo`'s raw handle (`zx_handle_t`). Sound against handle reuse
    // (ABA) because the caller keeps `parent_vmo` open until passing it back by value to
    // `delete()`, and `delete()` removes this entry before consuming/closing `parent_vmo` via
    // `self.heap.delete_vmo(...)`.
    allocations: HashMap<zx::sys::zx_handle_t, BufferKey>,
    destroy_callbacks: DestroyCallbacks,
    _node: inspect::Node,
}

impl Drop for ExternalMemoryAllocator {
    fn drop(&mut self) {
        self.watcher_task.take();
        if !self.is_empty() && !std::thread::panicking() {
            log::warn!(
                "ExternalMemoryAllocator dropped with {} live allocations",
                self.allocations.len()
            );
        }
    }
}

impl ExternalMemoryAllocator {
    /// Creates a new `ExternalMemoryAllocator` wrapping `heap` with its advertised `properties`.
    pub fn new(
        owner: Weak<RefCell<dyn MemoryAllocatorOwner>>,
        heap: Rc<fhw_sysmem::HeapSynchronousProxy>,
        properties: fhw_sysmem::HeapProperties,
    ) -> Self {
        let id = next_allocator_id();
        let node = {
            let owner_rc = owner
                .upgrade()
                .expect("MemoryAllocatorOwner must be live during allocator creation");
            let owner_ref = owner_rc.borrow();
            let node = owner_ref.heap_node().create_child(format!("ExternalMemoryAllocator-{id}"));
            node.record_uint("id", id);
            node
        };
        Self {
            id,
            owner,
            watcher_task: None,
            heap,
            heap_properties: properties,
            allocations: HashMap::new(),
            destroy_callbacks: DestroyCallbacks::default(),
            _node: node,
        }
    }

    /// Attaches the peer-closed watcher task so it is cancelled automatically when this allocator
    /// is dropped.
    pub fn set_peer_closed_watcher(&mut self, task: fuchsia_async::Task<()>) {
        self.watcher_task = Some(task);
    }
}

impl MemoryAllocator for ExternalMemoryAllocator {
    fn allocate(
        &mut self,
        raw_vmo_size: u64,
        min_physical_alignment: Option<u64>,
        settings: &fsysmem2::SingleBufferSettings,
        name: Option<&str>,
        buffer_collection_id: u64,
        buffer_index: u32,
    ) -> Result<zx::Vmo, zx::Status> {
        fuchsia_trace::duration!(c"gfx", c"ExternalMemoryAllocator::Allocate", "size_bytes" => raw_vmo_size);
        let page_size = u64::from(zx::system_get_page_size());
        debug_assert_eq!(raw_vmo_size % page_size, 0, "raw_vmo_size: {raw_vmo_size:#x}");
        debug_assert_eq!(
            settings.buffer_settings.as_ref().and_then(|s| s.raw_vmo_size),
            Some(raw_vmo_size)
        );
        // `min_physical_alignment` isn't (so far) plumbed to
        // `fuchsia.hardware.sysmem/Heap.AllocateVmo` called below, so fail if the requested
        // physical alignment is greater than `PAGE_SIZE`. All sysmem allocations have start and
        // size aligned to `PAGE_SIZE`.
        if let Some(align) = min_physical_alignment
            && align > page_size
        {
            log::error!("min_physical_alignment > PAGE_SIZE unexpected");
            return Err(zx::Status::NOT_SUPPORTED);
        }

        let allocate_result = self.heap.allocate_vmo(
            raw_vmo_size,
            settings,
            buffer_collection_id,
            u64::from(buffer_index),
            zx::MonotonicInstant::INFINITE,
        );
        let result_vmo = match allocate_result {
            Ok(Ok(vmo)) => vmo,
            Ok(Err(raw_status)) => {
                log::error!("Heap.AllocateVmo failed with status: {raw_status}");
                // Sanitize to NO_MEMORY regardless of why.
                return Err(zx::Status::NO_MEMORY);
            }
            Err(err) => {
                log::error!("Heap.AllocateVmo FIDL failed: {err:?}");
                // Sanitize to NO_MEMORY regardless of why.
                return Err(zx::Status::NO_MEMORY);
            }
        };

        let vmo_name = match name {
            Some(n) => format!("sysmem-ext {n}"),
            None => "sysmem-ext".to_string(),
        };
        let _ = result_vmo.set_name(&zx::Name::new_lossy(&vmo_name));
        // Caller keeps `result_vmo` open until passing it by value to `delete()`, preventing raw
        // handle reuse (ABA) while this entry exists.
        self.allocations
            .insert(result_vmo.raw_handle(), BufferKey { buffer_collection_id, buffer_index });
        Ok(result_vmo)
    }

    fn delete(&mut self, parent_vmo: zx::Vmo) {
        // Remove the raw handle entry *before* consuming/closing `parent_vmo` via `delete_vmo` so
        // no subsequently allocated handle can collide with a stale entry.
        let raw = parent_vmo.raw_handle();
        let Some(buffer_key) = self.allocations.remove(&raw) else {
            log::error!("Invalid allocation - vmo_handle: {raw}");
            return;
        };
        if let Err(err) = self.heap.delete_vmo(
            buffer_key.buffer_collection_id,
            u64::from(buffer_key.buffer_index),
            parent_vmo,
            zx::MonotonicInstant::INFINITE,
        ) {
            log::error!("Heap.DeleteVmo() failed - err: {err:?}");
            // Fall through; the server also watches `ZX_VMO_ZERO_CHILDREN`, so if the server still
            // exists it will find out that way.
        }
        if self.is_empty()
            && let Some(owner) = self.owner.upgrade()
        {
            owner.borrow_mut().check_for_unbind();
        }
    }

    fn heap_properties(&self) -> &fhw_sysmem::HeapProperties {
        &self.heap_properties
    }

    fn add_destroy_callback(&mut self, key: u64, callback: Box<dyn FnOnce()>) {
        self.destroy_callbacks.add(key, callback);
    }

    fn remove_destroy_callback(&mut self, key: u64) {
        self.destroy_callbacks.remove(key);
    }

    fn is_empty(&self) -> bool {
        self.allocations.is_empty()
    }

    fn id(&self) -> u64 {
        self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_allocator::build_heap_properties_with_coherency_domain_support;
    use crate::metrics::SysmemMetrics;
    use crate::snapshot_annotation::SnapshotAnnotationRegister;
    use futures::StreamExt as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DummyOwner {
        inspector: inspect::Inspector,
        bti: fake_bti::FakeBti,
        metrics: SysmemMetrics,
        unbind_checks: usize,
    }

    impl DummyOwner {
        fn new() -> Self {
            Self {
                inspector: inspect::Inspector::default(),
                bti: fake_bti::FakeBti::create().unwrap(),
                metrics: SysmemMetrics::new(),
                unbind_checks: 0,
            }
        }
    }

    impl MemoryAllocatorOwner for DummyOwner {
        fn heap_node(&self) -> &inspect::Node {
            self.inspector.root()
        }
        fn bti(&self) -> Option<&zx::Bti> {
            Some(&self.bti)
        }
        fn create_physical_vmo(&self, _base: u64, size: u64) -> Result<zx::Vmo, zx::Status> {
            zx::Vmo::create(size)
        }
        fn check_for_unbind(&mut self) {
            self.unbind_checks += 1;
        }
        fn snapshot_annotation_register(&mut self) -> Option<&mut SnapshotAnnotationRegister> {
            None
        }
        fn metrics(&mut self) -> &mut SysmemMetrics {
            &mut self.metrics
        }
    }

    #[fuchsia::test]
    fn allocate_and_delete_round_trip() {
        let (client_end, server_end) =
            fidl::endpoints::create_endpoints::<fhw_sysmem::HeapMarker>();
        let deleted = Arc::new(AtomicUsize::new(0));
        let deleted_clone = Arc::clone(&deleted);

        // Run mock external Heap server on a separate thread since `ExternalMemoryAllocator` uses
        // synchronous FIDL calls.
        let server_thread = std::thread::spawn(move || {
            let mut exec = fuchsia_async::LocalExecutor::default();
            exec.run_singlethreaded(async move {
                let mut stream = server_end.into_stream();
                while let Some(Ok(req)) = stream.next().await {
                    match req {
                        fhw_sysmem::HeapRequest::AllocateVmo {
                            size,
                            buffer_collection_id,
                            buffer_index,
                            responder,
                            ..
                        } => {
                            assert_eq!(buffer_collection_id, 42);
                            assert_eq!(buffer_index, 3);
                            let vmo = zx::Vmo::create(size).unwrap();
                            responder.send(Ok(vmo)).unwrap();
                        }
                        fhw_sysmem::HeapRequest::DeleteVmo {
                            buffer_collection_id,
                            buffer_index,
                            responder,
                            ..
                        } => {
                            assert_eq!(buffer_collection_id, 42);
                            assert_eq!(buffer_index, 3);
                            deleted_clone.fetch_add(1, Ordering::Relaxed);
                            responder.send().unwrap();
                        }
                    }
                }
            });
        });

        let owner = Rc::new(RefCell::new(DummyOwner::new()));
        let owner_weak =
            Rc::downgrade(&(Rc::clone(&owner) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
        let sync_proxy = Rc::new(fhw_sysmem::HeapSynchronousProxy::new(client_end.into_channel()));
        let props = build_heap_properties_with_coherency_domain_support(
            /*cpu_supported=*/ true, /*ram_supported=*/ true,
            /*inaccessible_supported=*/ true, /*need_clear=*/ false,
            /*need_flush=*/ false,
        );
        let mut allocator = ExternalMemoryAllocator::new(owner_weak, sync_proxy, props);
        assert!(allocator.is_empty());

        let page = u64::from(zx::system_get_page_size());
        let settings = fsysmem2::SingleBufferSettings {
            buffer_settings: Some(fsysmem2::BufferMemorySettings {
                raw_vmo_size: Some(page),
                ..Default::default()
            }),
            ..Default::default()
        };

        // Alignment > page size rejected.
        assert_eq!(
            allocator.allocate(page, Some(page * 2), &settings, Some("buf"), 42, 3),
            Err(zx::Status::NOT_SUPPORTED)
        );

        let vmo = allocator.allocate(page, None, &settings, Some("buf"), 42, 3).unwrap();
        assert!(!allocator.is_empty());
        assert_eq!(vmo.get_name().unwrap().as_bstr(), "sysmem-ext buf");

        allocator.delete(vmo);
        assert!(allocator.is_empty());
        assert_eq!(deleted.load(Ordering::Relaxed), 1);
        assert_eq!(owner.borrow().unbind_checks, 1);

        drop(allocator);
        server_thread.join().unwrap();
    }

    #[fuchsia::test(logging = false)]
    fn drop_with_live_allocation_does_not_panic() {
        struct RecordingLogger {
            records: Arc<std::sync::Mutex<Vec<(log::Level, String)>>>,
        }

        impl log::Log for RecordingLogger {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                metadata.level() <= log::Level::Warn
            }

            fn log(&self, record: &log::Record<'_>) {
                if self.enabled(record.metadata()) {
                    self.records.lock().unwrap().push((record.level(), record.args().to_string()));
                }
            }

            fn flush(&self) {}
        }

        let records = Arc::new(std::sync::Mutex::new(Vec::new()));
        log::set_boxed_logger(Box::new(RecordingLogger { records: Arc::clone(&records) })).unwrap();
        log::set_max_level(log::LevelFilter::Warn);

        let (client_end, server_end) =
            fidl::endpoints::create_endpoints::<fhw_sysmem::HeapMarker>();

        let server_thread = std::thread::spawn(move || {
            let mut exec = fuchsia_async::LocalExecutor::default();
            exec.run_singlethreaded(async move {
                let mut stream = server_end.into_stream();
                while let Some(Ok(req)) = stream.next().await {
                    if let fhw_sysmem::HeapRequest::AllocateVmo { size, responder, .. } = req {
                        let vmo = zx::Vmo::create(size).unwrap();
                        responder.send(Ok(vmo)).unwrap();
                    }
                }
            });
        });

        let mut exec = fuchsia_async::LocalExecutor::default();
        exec.run_singlethreaded(async {
            let owner = Rc::new(RefCell::new(DummyOwner::new()));
            let owner_weak =
                Rc::downgrade(&(Rc::clone(&owner) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
            let sync_proxy =
                Rc::new(fhw_sysmem::HeapSynchronousProxy::new(client_end.into_channel()));
            let proxy_weak = Rc::downgrade(&sync_proxy);
            let props = build_heap_properties_with_coherency_domain_support(
                /*cpu_supported=*/ true, /*ram_supported=*/ true,
                /*inaccessible_supported=*/ true, /*need_clear=*/ false,
                /*need_flush=*/ false,
            );
            let mut allocator = ExternalMemoryAllocator::new(
                Weak::clone(&owner_weak),
                Rc::clone(&sync_proxy),
                props.clone(),
            );

            let watcher_started = Rc::new(std::cell::Cell::new(false));
            let watcher_started_for_task = Rc::clone(&watcher_started);
            let watcher = fuchsia_async::Task::local(async move {
                let _keep = sync_proxy;
                watcher_started_for_task.set(true);
                futures::future::pending::<()>().await;
            });
            allocator.set_peer_closed_watcher(watcher);
            fuchsia_async::yield_now().await;
            assert!(watcher_started.get());

            let page = u64::from(zx::system_get_page_size());
            let settings = fsysmem2::SingleBufferSettings {
                buffer_settings: Some(fsysmem2::BufferMemorySettings {
                    raw_vmo_size: Some(page),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let _live_vmo_0 =
                allocator.allocate(page, None, &settings, Some("leaked-0"), 7, 0).unwrap();
            let _live_vmo_1 =
                allocator.allocate(page, None, &settings, Some("leaked-1"), 7, 1).unwrap();
            assert!(!allocator.is_empty());

            // Dropping while allocations are still live must log a warning without panicking, and
            // cancelling `watcher_task` must drop `sync_proxy` on the next executor poll so
            // `server_thread` sees peer-closed and terminates cleanly.
            drop(allocator);
            fuchsia_async::yield_now().await;
            assert!(proxy_weak.upgrade().is_none());
            assert_eq!(
                records.lock().unwrap().as_slice(),
                &[(
                    log::Level::Warn,
                    "ExternalMemoryAllocator dropped with 2 live allocations".to_string(),
                )]
            );

            // Dropping an empty allocator must not emit any warnings.
            records.lock().unwrap().clear();
            let (empty_client_end, _empty_server_end) =
                fidl::endpoints::create_endpoints::<fhw_sysmem::HeapMarker>();
            let empty_proxy =
                Rc::new(fhw_sysmem::HeapSynchronousProxy::new(empty_client_end.into_channel()));
            let empty_allocator = ExternalMemoryAllocator::new(owner_weak, empty_proxy, props);
            assert!(empty_allocator.is_empty());
            drop(empty_allocator);
            assert!(records.lock().unwrap().is_empty());
        });

        server_thread.join().unwrap();
    }
}
