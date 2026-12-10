// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::verifier::Verifier;
use anyhow::Error;
use delivery_blob::compression::{ChunkedArchiveError, DataBuffer};
use fidl::endpoints::{ControlHandle as _, RequestStream as _, ServerEnd};
use fidl_fuchsia_storage_block as fblock;
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use futures::channel::oneshot;
use futures::future::{BoxFuture, FutureExt as _};
use futures::select_biased;
use futures::stream::TryStreamExt as _;
use mapping::reader::{BlockService, ChildBlockService, MAX_READ_BUFFER_SIZE};
use mapping::{
    DeliveryHandler, Files, PENDING_COMMANDS_CAPACITY, PagePrecommit, PageRequest,
    RawMappingCommand, process_mapping_command,
};
use std::collections::HashMap;
use std::num::NonZero;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use storage_device::Device;
use storage_device::buffer::OwnedBuffer;
use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
use storage_ptr_slice::MutPtrByteSlice;
use storage_units::{BlockSize, page_size};
use vmo_fifo::Receiver;

/// Adapter that implements [`BlockService`] over a [`Device`].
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

/// Serves a [`fblock::MapperRequestStream`] backed by `device`.
pub async fn serve_device_mapper(device: Arc<dyn Device>, mut stream: fblock::MapperRequestStream) {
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

pub trait MapperHandler: Send + Sync + 'static {
    fn on_open_mapper_session(
        &self,
        mapping_vmo: &zx::Vmo,
        delivery_queue: zx::Vmo,
    ) -> Result<Verifier, zx::Status>;
}

impl<F> MapperHandler for F
where
    F: Fn(&zx::Vmo, zx::Vmo) -> Result<Verifier, zx::Status> + Send + Sync + 'static,
{
    fn on_open_mapper_session(
        &self,
        mapping_vmo: &zx::Vmo,
        delivery_queue: zx::Vmo,
    ) -> Result<Verifier, zx::Status> {
        self(mapping_vmo, delivery_queue)
    }
}

const TRANSFER_BUFFER_POOL_SIZE: usize = MAX_READ_BUFFER_SIZE * 16;

struct PagedVmo {
    vmo: zx::Vmo,
    options: fblock::CreateVmoOptions,
}

/// Services page faults directly using a [`zx::Pager`] owned by the driver mapper session.
#[derive(Clone)]
pub struct DirectPager {
    pager: Arc<zx::Pager>,
    port: Arc<zx::Port>,
    vmos: Arc<Mutex<HashMap<u64, Arc<PagedVmo>>>>,
    next_key: Arc<AtomicU64>,
    transfer_allocator: Arc<BufferAllocator>,
}

impl DirectPager {
    pub fn new(pager: Arc<zx::Pager>, port: zx::Port) -> Self {
        Self::new_with_transfer_pool_size(pager, port, TRANSFER_BUFFER_POOL_SIZE)
    }

    fn new_with_transfer_pool_size(
        pager: Arc<zx::Pager>,
        port: zx::Port,
        transfer_pool_size: usize,
    ) -> Self {
        debug_assert!(transfer_pool_size.is_power_of_two());
        let transfer_allocator = Arc::new(BufferAllocator::new(
            page_size().into(),
            BufferSource::new(transfer_pool_size),
        ));
        Self {
            pager,
            port: Arc::new(port),
            vmos: Arc::new(Mutex::new(HashMap::new())),
            next_key: Arc::new(AtomicU64::new(1)),
            transfer_allocator,
        }
    }

    pub fn create_vmo(
        &self,
        size: u64,
        options: fblock::CreateVmoOptions,
    ) -> Result<(u64, zx::Vmo), zx::Status> {
        let key = self.next_key.fetch_add(1, Ordering::Relaxed);
        let vmo = self.pager.create_vmo(zx::VmoOptions::empty(), &self.port, key, size)?;
        let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        self.vmos.lock().insert(key, Arc::new(PagedVmo { vmo: dup, options }));
        Ok((key, vmo))
    }

    fn get_vmo(&self, key: u64) -> Option<Arc<PagedVmo>> {
        self.vmos.lock().get(&key).cloned()
    }

    fn close_vmo(&self, key: u64) {
        let removed = self.vmos.lock().remove(&key);
        if let Some(paged_vmo) = removed {
            let _ = self.pager.detach_vmo(&paged_vmo.vmo);
        }
    }

    fn fail_paged_vmo(&self, paged_vmo: &PagedVmo, range: Range<u64>, status: zx::Status) {
        if range.is_empty() {
            return;
        }
        if paged_vmo.options.contains(fblock::CreateVmoOptions::SUPPLY_ZEROES_ON_ERROR) {
            let _ = paged_vmo.vmo.signal(zx::Signals::empty(), zx::Signals::USER_0);
            if let Ok(zero_vmo) = zx::Vmo::create_with_opts(zx::VmoOptions::UNBOUNDED, 0) {
                let _ = self.pager.supply_pages(&paged_vmo.vmo, range, &zero_vmo, 0);
            }
        } else {
            let _ = self.pager.op_range(
                zx::PagerOp::Fail(mapping::pager_fail_status(status)),
                &paged_vmo.vmo,
                range,
            );
        }
    }
}

impl DeliveryHandler for DirectPager {
    type Request = DirectPageRequest;
    type BlobRegistration = ();

    fn get_page_request(
        self: &Arc<Self>,
        key: u64,
        original_range: Range<u64>,
    ) -> DirectPageRequest {
        DirectPageRequest {
            pager: Arc::clone(self),
            key,
            original_range: original_range.clone(),
            read_range: original_range,
            committed_len: 0,
            transfer: None,
            failure_status: zx::Status::IO,
            trace_flow_id: 0,
        }
    }

    fn prepare_register_blob(
        &self,
        _key: u64,
        _max_leaf_bytes: usize,
    ) -> Result<Self::BlobRegistration, Error> {
        Ok(())
    }

    fn fail_page_request(&self, key: u64, status: zx::Status, range: Range<u64>) {
        if let Some(paged_vmo) = self.get_vmo(key) {
            self.fail_paged_vmo(&paged_vmo, range, status);
        }
    }

    fn fail_blob_transition(
        &self,
        key: u64,
        status: zx::Status,
        mut requests: Vec<DirectPageRequest>,
    ) {
        if let Some(paged_vmo) = self.get_vmo(key) {
            if paged_vmo.options.contains(fblock::CreateVmoOptions::SUPPLY_ZEROES_ON_ERROR) {
                // Avoid zero-supplying `0..size`, which inserts non-evictable page markers
                // across the entire VMO in Zircon. Zero-supply only each queued request's
                // uncommitted range with a single unbounded zero VMO; subsequent faults arrive
                // via `fail_page_request`.
                let _ = paged_vmo.vmo.signal(zx::Signals::empty(), zx::Signals::USER_0);
                let zero_vmo = if requests.is_empty() {
                    None
                } else {
                    zx::Vmo::create_with_opts(zx::VmoOptions::UNBOUNDED, 0).ok()
                };
                for req in &mut requests {
                    let range = req.take_uncommitted_range();
                    if !range.is_empty()
                        && let Some(aux) = zero_vmo.as_ref()
                    {
                        let _ = self.pager.supply_pages(&paged_vmo.vmo, range, aux, 0);
                    }
                }
            } else if let Ok(size) = paged_vmo.vmo.get_size()
                && size > 0
            {
                let _ = self.pager.op_range(
                    zx::PagerOp::Fail(mapping::pager_fail_status(status)),
                    &paged_vmo.vmo,
                    0..size,
                );
            }
        }
        for req in &mut requests {
            let _ = req.take_uncommitted_range();
        }
    }

    fn is_known_key(&self, key: u64) -> bool {
        self.vmos.lock().contains_key(&key)
    }

    fn unregister_file(&self, key: u64) {
        self.close_vmo(key);
    }
}

/// Implementation of [`PageRequest`] for direct driver page supplies to the kernel pager.
pub struct DirectPageRequest {
    pager: Arc<DirectPager>,
    key: u64,
    original_range: Range<u64>,
    read_range: Range<u64>,
    committed_len: usize,
    transfer: Option<OwnedBuffer>,
    failure_status: zx::Status,
    trace_flow_id: u64,
}

impl DirectPageRequest {
    // Returns the uncommitted portion of `original_range` and disarms subsequent `Drop` handling.
    fn take_uncommitted_range(&mut self) -> Range<u64> {
        let uncommitted_start = std::cmp::max(
            self.original_range.start,
            self.read_range.start + self.committed_len as u64,
        );
        let end = self.original_range.end;
        self.original_range.start = end;
        uncommitted_start..end
    }
}

impl DataBuffer for DirectPageRequest {
    fn range(&self) -> Range<u64> {
        self.read_range.clone()
    }

    fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
        let total_len = (self.read_range.end - self.read_range.start) as usize;
        let remaining = total_len.saturating_sub(self.committed_len);
        match &mut self.transfer {
            Some(buf) => buf.as_mut_ptr_slice().subslice_mut(self.committed_len..total_len),
            None => {
                assert_eq!(remaining, 0, "prepare must be called before accessing mut_ptr_slice");
                MutPtrByteSlice::from(&mut [][..])
            }
        }
    }

    fn commit(&mut self, size: usize) -> Result<(), ChunkedArchiveError> {
        if size == 0 {
            return Ok(());
        }
        let aligned_size = page_size().align_up(size as u64).unwrap() as usize;
        if let Some(paged_vmo) = self.pager.get_vmo(self.key) {
            let offset = self.read_range.start + self.committed_len as u64;
            let buf = self.transfer.as_mut().expect("prepare must be called before commit");
            if aligned_size > size {
                buf.as_mut_ptr_slice()
                    .subslice_mut(self.committed_len + size..self.committed_len + aligned_size)
                    .fill(0);
            }
            let transfer_vmo = buf.vmo().expect("transfer allocator must be VMO-backed");
            let transfer_offset = (buf.range().start + self.committed_len) as u64;
            if let Err(error) = self.pager.pager.supply_pages(
                &paged_vmo.vmo,
                offset..offset + aligned_size as u64,
                &transfer_vmo,
                transfer_offset,
            ) {
                log::error!(error:?; "DirectPageRequest::commit: supply_pages failed");
                self.set_failure_status(error);
                return Err(ChunkedArchiveError::IntegrityError);
            }
        }
        self.committed_len += size;
        Ok(())
    }
}

impl PageRequest for DirectPageRequest {
    fn prepare(
        &mut self,
        read_range: Range<u64>,
        _flush_alignment: Option<NonZero<usize>>,
    ) -> Result<(), ChunkedArchiveError> {
        assert!(self.transfer.is_none(), "prepare must only be called once");
        self.read_range = read_range;
        let len = (self.read_range.end - self.read_range.start) as usize;
        if len == 0 {
            return Ok(());
        }
        let alloc_len = page_size()
            .align_up(len as u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(ChunkedArchiveError::IntegrityError)?;
        if alloc_len > self.pager.transfer_allocator.buffer_source().size() {
            return Err(ChunkedArchiveError::IntegrityError);
        }

        self.transfer = Some(self.pager.transfer_allocator.allocate_buffer_sync_owned(alloc_len));
        Ok(())
    }

    fn with_trace_flow_id(mut self, trace_flow_id: u64) -> Self {
        self.trace_flow_id = trace_flow_id;
        self
    }

    fn trace_flow_id(&self) -> u64 {
        self.trace_flow_id
    }

    fn split_at(&mut self, mid: u64) -> Self {
        assert!(self.transfer.is_none(), "split_at must be called before prepare");
        assert!(mid > self.original_range.start && mid < self.original_range.end);
        let head_range = self.original_range.start..mid;
        self.original_range.start = mid;
        self.read_range.start = mid;
        DirectPageRequest {
            pager: Arc::clone(&self.pager),
            key: self.key,
            original_range: head_range.clone(),
            read_range: head_range,
            committed_len: 0,
            transfer: None,
            failure_status: self.failure_status,
            trace_flow_id: 0,
        }
    }

    fn precommit(&self) -> PagePrecommit {
        let len = (self.read_range.end - self.read_range.start) as usize;
        match &self.transfer {
            Some(buf) => PagePrecommit::new(
                buf.as_ptr() as usize,
                len,
                Arc::clone(&self.pager.transfer_allocator) as Arc<dyn Send + Sync>,
            ),
            None => PagePrecommit::default(),
        }
    }

    fn set_failure_status(&mut self, status: zx::Status) {
        self.failure_status = status;
    }
}

impl Drop for DirectPageRequest {
    fn drop(&mut self) {
        let range = self.take_uncommitted_range();
        if !range.is_empty() {
            if let Some(paged_vmo) = self.pager.get_vmo(self.key) {
                self.pager.fail_paged_vmo(&paged_vmo, range, self.failure_status);
            }
        }
    }
}

/// RAII guard for the detached mapping VMO command thread.
///
/// The thread is detached rather than joined synchronously in `Drop` for the same reason as
/// [`mapping::PagerThread`]: this guard is dropped on an async executor thread, while metadata
/// reads triggered by `process_mapping_command` can block on `BufferAllocator` capacity waiting
/// for async `BlockService` completions on that same executor.
///
/// Dropping this guard signals `SIG_SHUTDOWN` on the VMO FIFO; the thread retains its
/// `Arc<Files>` until just before it exits.
struct MapperVmoThread {
    receiver: Arc<Receiver<RawMappingCommand>>,
}

impl MapperVmoThread {
    fn spawn<D: DeliveryHandler>(
        receiver: Arc<Receiver<RawMappingCommand>>,
        files: Arc<Files<dyn BlockService, D>>,
    ) -> Self {
        let thread_receiver = receiver.clone();
        std::thread::spawn(move || {
            while let Ok(msg) = thread_receiver.claim() {
                if let Err(error) = process_mapping_command(msg, &thread_receiver, &files) {
                    log::error!(error:?; "Failed to process mapping command");
                }
            }
        });
        Self { receiver }
    }
}

impl Drop for MapperVmoThread {
    fn drop(&mut self) {
        let _ = self.receiver.shutdown();
    }
}

async fn serve_recording<D: DeliveryHandler>(
    files: Arc<Files<dyn BlockService, D>>,
    mut stream: fblock::RecordingRequestStream,
) {
    let guard = scopeguard::guard(&files, |files| {
        files.abort_recording();
    });
    while let Ok(Some(request)) = stream.try_next().await {
        match request {
            fblock::RecordingRequest::Stop { responder } => {
                scopeguard::ScopeGuard::into_inner(guard);
                let res = files.stop_recording().map_err(zx::Status::into_raw);
                let _ = responder.send(res);
                return;
            }
            fblock::RecordingRequest::_UnknownMethod { .. } => {}
        }
    }
}

enum SessionPager {
    // External pager + `Verifier` delivery queue; retains concrete `Verifier`-backed `Files`
    // so `OpenChildSession` with `parent_key: None` can share the parent's `Verifier`.
    Verifier(Arc<Files<dyn BlockService, Verifier>>),

    // Driver-owned `zx::Pager` servicing `CreateVmo` / `CloseVmo` directly.
    Direct(DirectPager),

    // Multi-parent child session sharing its parent's `Verifier`; the caller owns the
    // `zx::Pager` and pushes `ChildMappings` commands over `mapping_vmo`.
    Child,
}

struct PreparedMapperSession {
    run: Box<
        dyn FnOnce(ServerEnd<fblock::MapperSessionMarker>) -> BoxFuture<'static, Result<(), Error>>
            + Send,
    >,
}

impl PreparedMapperSession {
    fn new<D: DeliveryHandler>(
        handler: Arc<dyn MapperHandler>,
        service: Arc<dyn BlockService>,
        mapping_vmo: zx::Vmo,
        files: Arc<Files<dyn BlockService, D>>,
        session_pager: SessionPager,
        pager_thread_name: &'static str,
    ) -> Result<Self, zx::Status> {
        // Map and validate `mapping_vmo` synchronously so `OpenSession` / `OpenChildSession`
        // reject invalid handles up front, while deferring worker thread startup until the
        // returned future is polled (for example, after `async_interface::Interface::on_attach_vmo`
        // has completed).
        let receiver =
            Arc::new(Receiver::<RawMappingCommand>::new(mapping_vmo, PENDING_COMMANDS_CAPACITY)?);
        Ok(Self {
            run: Box::new(move |session| {
                async move {
                    let _pager_thread = files.spawn_pager_thread(pager_thread_name);
                    let _mapper_vmo_thread = MapperVmoThread::spawn(receiver, files.clone());
                    run_mapper_session_loop(handler, service, session, files, session_pager).await
                }
                .boxed()
            }),
        })
    }

    fn run(
        self,
        session: ServerEnd<fblock::MapperSessionMarker>,
    ) -> BoxFuture<'static, Result<(), Error>> {
        (self.run)(session)
    }
}

async fn run_mapper_session_loop<D: DeliveryHandler>(
    handler: Arc<dyn MapperHandler>,
    service: Arc<dyn BlockService>,
    session: ServerEnd<fblock::MapperSessionMarker>,
    files: Arc<Files<dyn BlockService, D>>,
    session_pager: SessionPager,
) -> Result<(), Error> {
    let scope = fasync::Scope::new();
    let mut active_recording: Option<(fblock::RecordingControlHandle, fasync::JoinHandle<()>)> =
        None;
    let mut stream = session.into_stream();
    while let Some(request) = stream.try_next().await? {
        match request {
            fblock::MapperSessionRequest::CreateVmo { size, options, responder } => {
                let res = match &session_pager {
                    SessionPager::Direct(direct_pager) => direct_pager.create_vmo(size, options),
                    SessionPager::Verifier(_) | SessionPager::Child => {
                        Err(zx::Status::NOT_SUPPORTED)
                    }
                };
                responder.send(res.map_err(zx::Status::into_raw))?;
            }
            fblock::MapperSessionRequest::CloseVmo { key, .. } => {
                if let SessionPager::Direct(direct_pager) = &session_pager {
                    direct_pager.close_vmo(key);
                }
            }
            fblock::MapperSessionRequest::OpenChildSession {
                session,
                mapping_vmo,
                options,
                ..
            } => {
                if matches!(session_pager, SessionPager::Child) {
                    let _ = session.close_with_epitaph(zx::Status::NOT_SUPPORTED);
                    continue;
                }
                match (options.parent_key, options.port, options.delivery_queue) {
                    // Multi-parent shared-verifier child session (used by
                    // `BlobPagerAndVerifier`): shares the parent's `Verifier` and delivery
                    // queue while resolving each child file's `parent_key` from `ChildMappings`
                    // commands against `parent_files`.
                    (None, Some(child_port), None) => {
                        let SessionPager::Verifier(parent_files) = &session_pager else {
                            let _ = session.close_with_epitaph(zx::Status::NOT_SUPPORTED);
                            continue;
                        };
                        let child_files =
                            Files::new_child(service.clone(), child_port, parent_files.clone());
                        match PreparedMapperSession::new(
                            handler.clone(),
                            service.clone(),
                            mapping_vmo,
                            child_files,
                            SessionPager::Child,
                            "child-pager",
                        ) {
                            Ok(prepared) => {
                                let child_fut = prepared.run(session);
                                scope.spawn(async move {
                                    if let Err(e) = child_fut.await {
                                        log::warn!(e:?; "Child mapper session failed");
                                    }
                                });
                            }
                            Err(status) => {
                                log::warn!(
                                    status:?;
                                    "Failed to prepare multi-parent child mapper session"
                                );
                                let _ = session.close_with_epitaph(status);
                            }
                        }
                    }

                    // Single-parent passthrough child session (e.g., over a GPT partition's
                    // `parent_key`), translating child block offsets via `ChildBlockService`.
                    (Some(parent_key), port, delivery_queue)
                        if port.is_some() == delivery_queue.is_some() =>
                    {
                        let files = files.clone();
                        let handler = handler.clone();
                        let service = service.clone();
                        scope.spawn(async move {
                            if let Err(error) = files.wait_for_file(parent_key).await {
                                log::warn!(
                                    error:?;
                                    "Failed to load parent file for key {parent_key}"
                                );
                                let _ = session.close_with_epitaph(zx::Status::NOT_FOUND);
                                return;
                            }
                            let child_service =
                                Arc::new(ChildBlockService::new(service, files, parent_key));
                            match prepare_mapper_session(
                                handler,
                                child_service,
                                mapping_vmo,
                                port,
                                delivery_queue,
                            ) {
                                Ok(prepared) => {
                                    if let Err(e) = prepared.run(session).await {
                                        log::warn!(e:?; "Child mapper session failed");
                                    }
                                }
                                Err(status) => {
                                    log::warn!(
                                        status:?;
                                        "prepare_mapper_session failed for child session"
                                    );
                                    let _ = session.close_with_epitaph(status);
                                }
                            }
                        });
                    }
                    _ => {
                        let _ = session.close_with_epitaph(zx::Status::INVALID_ARGS);
                    }
                }
            }
            fblock::MapperSessionRequest::RecordProfile { recording, responder } => {
                if matches!(session_pager, SessionPager::Child) {
                    responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()))?;
                    continue;
                }
                if let Some((control_handle, task)) = active_recording.take() {
                    // Reject concurrent recordings if the previous recording has neither been
                    // stopped via `Recording.Stop` nor had its client channel closed. If the
                    // client dropped its `Recording` channel and immediately sent a new
                    // `RecordProfile` request before `serve_recording` was polled, aborting
                    // `task` here runs the cleanup guard before starting the new recording.
                    if files.is_recording() && !control_handle.is_closed() {
                        active_recording = Some((control_handle, task));
                        responder.send(Err(zx::Status::BAD_STATE.into_raw()))?;
                        continue;
                    }
                    drop(control_handle);
                    let _ = task.abort().await;
                }
                if let Err(status) = files.start_recording() {
                    responder.send(Err(status.into_raw()))?;
                    continue;
                }
                let recording_stream = recording.into_stream();
                let control_handle = recording_stream.control_handle();
                let files_clone = files.clone();
                let task = scope.spawn(async move {
                    serve_recording(files_clone, recording_stream).await;
                });
                active_recording = Some((control_handle, task));
                responder.send(Ok(()))?;
            }
            fblock::MapperSessionRequest::Close { responder } => {
                responder.send(Ok(()))?;
                break;
            }
            fblock::MapperSessionRequest::_UnknownMethod { .. } => {}
        }
    }

    scope.cancel().await;
    Ok(())
}

fn prepare_mapper_session(
    handler: Arc<dyn MapperHandler>,
    service: Arc<dyn BlockService>,
    mapping_vmo: zx::Vmo,
    port: Option<zx::Port>,
    delivery_queue: Option<zx::Vmo>,
) -> Result<PreparedMapperSession, zx::Status> {
    match (port, delivery_queue) {
        (Some(port), Some(delivery_queue)) => {
            let verifier = handler.on_open_mapper_session(&mapping_vmo, delivery_queue)?;
            let files = Arc::new(Files::new(service.clone(), verifier, port));
            let session_pager = SessionPager::Verifier(files.clone());
            PreparedMapperSession::new(
                handler,
                service,
                mapping_vmo,
                files,
                session_pager,
                "blob-pager",
            )
        }
        (None, None) => {
            let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty())?);
            let port = zx::Port::create();
            let direct_pager =
                DirectPager::new(pager, port.duplicate_handle(zx::Rights::SAME_RIGHTS)?);
            let files = Arc::new(Files::new(service.clone(), direct_pager.clone(), port));
            PreparedMapperSession::new(
                handler,
                service,
                mapping_vmo,
                files,
                SessionPager::Direct(direct_pager),
                "pager",
            )
        }
        _ => Err(zx::Status::INVALID_ARGS),
    }
}

pub fn serve_mapper_session(
    handler: Arc<dyn MapperHandler>,
    service: Arc<dyn BlockService>,
    session: ServerEnd<fblock::MapperSessionMarker>,
    mapping_vmo: zx::Vmo,
    port: Option<zx::Port>,
    delivery_queue: Option<zx::Vmo>,
) -> Result<BoxFuture<'static, Result<(), Error>>, zx::Status> {
    Ok(prepare_mapper_session(handler, service, mapping_vmo, port, delivery_queue)?.run(session))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_proxy;
    use fidl_fuchsia_storage_block as fblock;
    use futures::StreamExt as _;
    use mapping::testing::serialize_fsverity_metadata;
    use mapping::{
        DELIVERY_VMO_SIZE, DeliveryCommand, Extent, Extents, MappingCommand,
        PENDING_DELIVERY_COMMANDS_CAPACITY, RawDeliveryCommand, TARGET_READ_AHEAD_SIZE,
    };
    use storage_device::buffer::OwnedBuffer;
    use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
    use storage_device::fake_device::FakeDevice;
    use storage_profile::{FileMessage, Message as _};
    use vmo_fifo::{Alignment, SIG_SHUTDOWN, SyncSender};

    struct FakeHandler;
    impl MapperHandler for FakeHandler {
        fn on_open_mapper_session(
            &self,
            _mapping_vmo: &zx::Vmo,
            delivery_queue: zx::Vmo,
        ) -> Result<Verifier, zx::Status> {
            Verifier::new(delivery_queue)
        }
    }

    struct FakeBlockService {
        allocator: Arc<BufferAllocator>,
        device_data: Vec<u8>,
    }

    impl FakeBlockService {
        fn new(device_data: Vec<u8>) -> Self {
            let source = BufferSource::new(1024 * 1024);
            let allocator = Arc::new(BufferAllocator::new(BlockSize::SIZE_4KIB, source));
            Self { allocator, device_data }
        }
    }

    impl BlockService for FakeBlockService {
        fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
            Ok(self.allocator.allocate_buffer_sync_owned(max_len))
        }

        fn read_blocks(
            &self,
            device_offset: u64,
            mut dest_buffer: OwnedBuffer,
            on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
        ) -> Result<(), Error> {
            let start = device_offset as usize;
            let len = dest_buffer.len();
            if start.checked_add(len).is_none_or(|end| end > self.device_data.len()) {
                on_complete(Err(anyhow::anyhow!("Simulated block read I/O error")));
                return Ok(());
            }
            dest_buffer.copy_from_slice(&self.device_data[start..start + len]);
            on_complete(Ok(dest_buffer));
            Ok(())
        }
    }

    #[fuchsia::test]
    fn test_direct_page_request_incremental_commit() {
        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new(
            pager.clone(),
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        ));

        let (key, vmo) = direct_pager.create_vmo(8192, fblock::CreateVmoOptions::empty()).unwrap();

        let mut request = direct_pager.get_page_request(key, 0..8192);
        request.prepare(0..8192, None).expect("prepare");

        let page1 = vec![0xAAu8; 4096];
        request.mut_ptr_slice().subslice_mut(0..4096).copy_from_slice(&page1);
        request.commit(4096).expect("commit page 1");

        let page2 = vec![0xBBu8; 4096];
        request.mut_ptr_slice().subslice_mut(0..4096).copy_from_slice(&page2);
        request.commit(4096).expect("commit page 2");

        let mut read_buf = vec![0u8; 8192];
        vmo.read(&mut read_buf, 0).expect("read vmo");
        assert_eq!(&read_buf[..4096], &page1[..]);
        assert_eq!(&read_buf[4096..], &page2[..]);
    }

    #[fuchsia::test]
    fn test_direct_page_request_drop_fails_uncommitted() {
        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new(
            pager.clone(),
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        ));

        let (key, vmo) = direct_pager.create_vmo(8192, fblock::CreateVmoOptions::empty()).unwrap();
        let vmo_clone = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        let reader_thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            vmo_clone.read(&mut buf, 0)
        });

        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait");
        assert_eq!(packet.key(), key);

        let mut request = direct_pager.get_page_request(key, 0..8192);
        request.prepare(0..8192, None).expect("prepare");
        drop(request);

        assert_eq!(reader_thread.join().unwrap(), Err(zx::Status::IO));
    }

    #[fuchsia::test]
    fn test_direct_page_request_drop_reports_custom_failure_status() {
        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new(
            pager.clone(),
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        ));

        let (key, vmo) = direct_pager.create_vmo(8192, fblock::CreateVmoOptions::empty()).unwrap();
        let vmo_clone = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        let reader_thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            vmo_clone.read(&mut buf, 0)
        });

        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait");
        assert_eq!(packet.key(), key);

        // Even without `prepare()`, setting `IO_DATA_INTEGRITY` and dropping must fail the VMO
        // page request with `ZX_ERR_IO_DATA_INTEGRITY`.
        let mut request = direct_pager.get_page_request(key, 0..4096);
        request.set_failure_status(zx::Status::IO_DATA_INTEGRITY);
        drop(request);

        assert_eq!(reader_thread.join().unwrap(), Err(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_direct_page_request_drop_supplies_zeroes_on_error() {
        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new(
            pager.clone(),
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        ));

        let (key, vmo) = direct_pager
            .create_vmo(8192, fblock::CreateVmoOptions::SUPPLY_ZEROES_ON_ERROR)
            .unwrap();
        assert_eq!(
            vmo.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST).to_result(),
            Err(zx::Status::TIMED_OUT)
        );
        let vmo_clone = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        let reader_thread = std::thread::spawn(move || {
            let mut buf = vec![0xFFu8; 4096];
            vmo_clone.read(&mut buf, 0).expect("read should succeed with zeroes");
            buf
        });

        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait");
        assert_eq!(packet.key(), key);

        let mut request = direct_pager.get_page_request(key, 0..8192);
        request.prepare(0..8192, None).expect("prepare");
        drop(request);

        let buf = reader_thread.join().unwrap();
        assert_eq!(buf, vec![0u8; 4096]);
        assert!(
            vmo.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_ok()
        );
    }

    #[fuchsia::test]
    fn test_direct_pager_fail_blob_unblocks_reader_with_status() {
        let pager =
            Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("Pager::create failed"));
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new(
            pager,
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate port failed"),
        ));

        let (key, vmo) = direct_pager
            .create_vmo(8192, fblock::CreateVmoOptions::empty())
            .expect("create_vmo failed");
        let vmo_clone = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo");

        let reader_thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            vmo_clone.read(&mut buf, 0)
        });

        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
        assert_eq!(packet.key(), key);

        direct_pager.fail_blob_transition(key, zx::Status::IO_DATA_INTEGRITY, Vec::new());

        assert_eq!(
            reader_thread.join().expect("reader thread panicked"),
            Err(zx::Status::IO_DATA_INTEGRITY)
        );
        assert!(direct_pager.is_known_key(key));
        assert!(!direct_pager.is_known_key(key + 999));
        direct_pager.unregister_file(key);
        assert!(!direct_pager.is_known_key(key));
    }

    #[fuchsia::test]
    fn test_direct_pager_fail_blob_supplies_zeroes_on_error() {
        let pager =
            Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("Pager::create failed"));
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new(
            pager,
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate port failed"),
        ));

        let (key, vmo) = direct_pager
            .create_vmo(16384, fblock::CreateVmoOptions::SUPPLY_ZEROES_ON_ERROR)
            .expect("create_vmo failed");
        assert_eq!(
            vmo.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST).to_result(),
            Err(zx::Status::TIMED_OUT)
        );

        // `fail_page_request` sets `USER_0` and zero-supplies only the faulted first page.
        let vmo_first = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo");
        let first_reader = std::thread::spawn(move || {
            let mut buf = vec![0xFFu8; 4096];
            vmo_first.read(&mut buf, 0).expect("first page read should succeed with zeroes");
            buf
        });
        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
        assert_eq!(packet.key(), key);
        direct_pager.fail_page_request(key, zx::Status::IO_DATA_INTEGRITY, 0..4096);
        assert_eq!(first_reader.join().expect("first reader panicked"), vec![0u8; 4096]);
        assert!(
            vmo.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_ok()
        );

        // `fail_blob_transition` zero-supplies multiple queued requests (reusing one unbounded
        // zero VMO) without zero-supplying untouched pages beyond them.
        let vmo_second = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo");
        let second_reader = std::thread::spawn(move || {
            let mut buf = vec![0xAAu8; 4096];
            vmo_second.read(&mut buf, 4096).expect("second page read should succeed with zeroes");
            buf
        });
        let vmo_third = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo");
        let third_reader = std::thread::spawn(move || {
            let mut buf = vec![0xBBu8; 4096];
            vmo_third.read(&mut buf, 8192).expect("third page read should succeed with zeroes");
            buf
        });
        for _ in 0..2 {
            let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
            assert_eq!(packet.key(), key);
        }
        let req_second = direct_pager.get_page_request(key, 4096..8192);
        let req_third = direct_pager.get_page_request(key, 8192..12288);
        direct_pager.fail_blob_transition(
            key,
            zx::Status::IO_DATA_INTEGRITY,
            vec![req_second, req_third],
        );
        assert_eq!(second_reader.join().expect("second reader panicked"), vec![0u8; 4096]);
        assert_eq!(third_reader.join().expect("third reader panicked"), vec![0u8; 4096]);

        // Page 3 was not zero-supplied by `fail_blob_transition`, so reading it still generates a
        // pager request on `port`.
        let vmo_fourth = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo");
        let fourth_reader = std::thread::spawn(move || {
            let mut buf = vec![0xCCu8; 4096];
            vmo_fourth.read(&mut buf, 12288).expect("fourth page read should succeed with zeroes");
            buf
        });
        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
        assert_eq!(packet.key(), key);
        direct_pager.fail_page_request(key, zx::Status::IO_DATA_INTEGRITY, 12288..16384);
        assert_eq!(fourth_reader.join().expect("fourth reader panicked"), vec![0u8; 4096]);
    }

    #[fuchsia::test]
    fn test_direct_pager_queued_request_observes_metadata_failure_status() {
        struct DelayedCorruptService {
            pending: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
        }

        impl BlockService for DelayedCorruptService {
            fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
                let block_size = BlockSize::new(4096).expect("valid block size");
                let aligned = max_len.max(4096).next_multiple_of(4096);
                let allocator = BufferAllocator::new(
                    block_size,
                    BufferSource::new(aligned.next_power_of_two()),
                );
                Ok(Arc::new(allocator).allocate_buffer_sync_owned(aligned))
            }

            fn read_blocks(
                &self,
                _device_offset: u64,
                mut dest_buffer: OwnedBuffer,
                on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
            ) -> Result<(), Error> {
                dest_buffer.as_mut_ptr_slice().fill(0xFF);
                self.pending.lock().push(Box::new(move || on_complete(Ok(dest_buffer))));
                Ok(())
            }
        }

        struct CountingDirectPager {
            inner: Arc<DirectPager>,
            request_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        }

        impl DeliveryHandler for CountingDirectPager {
            type Request = DirectPageRequest;
            type BlobRegistration = ();

            fn get_page_request(
                self: &Arc<Self>,
                key: u64,
                range: Range<u64>,
            ) -> DirectPageRequest {
                let req = self.inner.get_page_request(key, range);
                if let Some(tx) = self.request_tx.lock().take() {
                    let _ = tx.send(());
                }
                req
            }

            fn prepare_register_blob(&self, key: u64, max_leaf_bytes: usize) -> Result<(), Error> {
                self.inner.prepare_register_blob(key, max_leaf_bytes)
            }

            fn fail_page_request(&self, key: u64, status: zx::Status, range: Range<u64>) {
                self.inner.fail_page_request(key, status, range);
            }

            fn fail_blob_transition(
                &self,
                key: u64,
                status: zx::Status,
                requests: Vec<DirectPageRequest>,
            ) {
                self.inner.fail_blob_transition(key, status, requests);
            }

            fn is_known_key(&self, key: u64) -> bool {
                self.inner.is_known_key(key)
            }

            fn unregister_file(&self, key: u64) {
                self.inner.unregister_file(key);
            }
        }

        let pager =
            Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("Pager::create failed"));
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new(
            pager,
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate port failed"),
        ));
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        let handler = Arc::new(CountingDirectPager {
            inner: direct_pager.clone(),
            request_tx: Mutex::new(Some(request_tx)),
        });
        let service = Arc::new(DelayedCorruptService { pending: Mutex::new(Vec::new()) });
        let files =
            Arc::new(Files::new_with_shared_handler(service.clone(), handler.clone(), port));
        let _pager_thread = files.spawn_pager_thread("test-direct-pager");

        let (key, vmo) = direct_pager
            .create_vmo(4096, fblock::CreateVmoOptions::empty())
            .expect("create_vmo failed");

        let mapping_vmo = zx::Vmo::create(65536).expect("create mapping_vmo failed");
        let mut sender = SyncSender::<RawMappingCommand>::new(
            mapping_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate mapping_vmo failed"),
            Alignment::SIZE_8B,
            16,
        )
        .expect("SyncSender::new failed");
        let receiver =
            Arc::new(Receiver::<RawMappingCommand>::new(mapping_vmo, 16).expect("Receiver::new"));

        let data_extents = Extents::try_new([Extent::new(0..4096, Some(0))], 0)
            .expect("data Extents::try_new failed");
        let meta_extents = Extents::try_new([Extent::new(0..4096, Some(4096))], 0)
            .expect("meta Extents::try_new failed");
        let words: Vec<u64> = Extents::encode_extents(&data_extents)
            .chain(Extents::encode_extents(&meta_extents))
            .collect();
        let mut payload = sender.reserve_payload(words.len() * 8).expect("reserve_payload failed");
        for (mut chunk, word) in payload.data().chunks_mut(8).zip(words) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        let cmd = MappingCommand::Mappings {
            key,
            offset: payload.offset() as u32,
            stored_size: 4096,
            uncompressed_size: 4096,
            device_offset: 0,
            metadata_count: 1,
            extent_count: 1,
            encrypted: false,
        };
        payload.commit(cmd.into()).expect("commit mapping failed");

        let msg = receiver.claim().expect("claim mapping failed");
        process_mapping_command(msg, &receiver, &files).expect("process_mapping_command failed");

        // Fault while metadata is still loading so `DirectPageRequest` is queued in `LoadingSlot`.
        let vmo_clone = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo");
        let reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            vmo_clone.read(&mut buf, 0)
        });
        request_rx.recv().expect("wait for page request");
        // Synchronize with `Files::state` so `slot.requests.push` has finished. This works only
        // because `Files::handle_page_request` invokes `get_page_request` while holding
        // `Files::state`.
        assert!(files.get_file(key).is_none());

        // Complete the corrupt metadata read; the reader must observe `IO_DATA_INTEGRITY` (from
        // `fail_blob_transition`) rather than `DirectPageRequest::drop`'s fallback `IO`.
        let cb = service.pending.lock().pop().expect("missing pending metadata read");
        cb();
        assert_eq!(reader.join().expect("reader panicked"), Err(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    async fn test_mapper_session_create_vmo_and_page_fault() {
        let block_data = vec![0x42u8; 8192];
        let service = Arc::new(FakeBlockService::new(block_data.clone()));
        let handler = Arc::new(FakeHandler);

        let (proxy, server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(65536).unwrap();

        let fut = serve_mapper_session(
            handler,
            service,
            server,
            mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            None,
            None,
        )
        .unwrap();
        let task = fasync::Task::spawn(async move {
            let _ = fut.await;
        });

        let (key, paged_vmo) = proxy
            .create_vmo(8192, fblock::CreateVmoOptions::empty())
            .await
            .unwrap()
            .expect("create_vmo failed");

        let extents = vec![Extent::try_new(0..8192, Some(0)).unwrap()];
        let encoded_extents = Extents::try_new(&extents, 0).unwrap();
        let mut sender =
            SyncSender::<RawMappingCommand>::new(mapping_vmo, Alignment::SIZE_8B, 256).unwrap();
        let mut payload = sender.reserve_payload(8).unwrap();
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
        payload.commit(cmd.into()).unwrap();

        let mut read_buf = vec![0u8; 8192];
        let read_buf = fasync::unblock(move || {
            paged_vmo.read(&mut read_buf, 0).expect("read paged_vmo");
            read_buf
        })
        .await;
        assert_eq!(read_buf, block_data);

        proxy.close().await.unwrap().expect("close session");
        task.await;
    }

    #[fuchsia::test]
    async fn test_mapper_session_record_profile() {
        let read_ahead = mapping::TARGET_READ_AHEAD_SIZE;
        let file_size = read_ahead * 2;
        let block_data = vec![0x33u8; file_size as usize];
        let service = Arc::new(FakeBlockService::new(block_data.clone()));
        let handler = Arc::new(FakeHandler);

        let (proxy, server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(65536).expect("create mapping_vmo failed");

        let fut = serve_mapper_session(
            handler,
            service,
            server,
            mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle failed"),
            None,
            None,
        )
        .expect("serve_mapper_session failed");
        let task = fasync::Task::spawn(async move {
            let _ = fut.await;
        });

        let mut sender = SyncSender::<RawMappingCommand>::new(mapping_vmo, Alignment::SIZE_8B, 256)
            .expect("SyncSender::new failed");
        let mut map_key = |key: u64| {
            let extents =
                vec![Extent::try_new(0..file_size, Some(0)).expect("Extent::try_new failed")];
            let encoded_extents = Extents::try_new(&extents, 0).expect("Extents::try_new failed");
            let mut payload = sender.reserve_payload(8).expect("reserve_payload failed");
            for (mut chunk, val) in
                payload.data().chunks_mut(8).zip(Extents::encode_extents(&encoded_extents))
            {
                chunk.copy_from_slice(&val.to_le_bytes());
            }
            let cmd = MappingCommand::Mappings {
                key,
                offset: payload.offset() as u32,
                stored_size: file_size,
                uncompressed_size: file_size,
                device_offset: 0,
                metadata_count: 0,
                extent_count: 1,
                encrypted: false,
            };
            payload.commit(cmd.into()).expect("payload commit failed");
        };

        let (key1, vmo1) = proxy
            .create_vmo(file_size, fblock::CreateVmoOptions::empty())
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo failed");
        let (key2, vmo2) = proxy
            .create_vmo(file_size, fblock::CreateVmoOptions::empty())
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo failed");
        map_key(key1);
        map_key(key2);

        // Start recording.
        let (recording_proxy, recording_server) = create_proxy::<fblock::RecordingMarker>();
        proxy
            .record_profile(recording_server)
            .await
            .expect("record_profile fidl failed")
            .expect("record_profile failed");

        // Starting a second recording while one is active must fail with BAD_STATE.
        let (_dup_proxy, dup_server) = create_proxy::<fblock::RecordingMarker>();
        let dup_err = proxy
            .record_profile(dup_server)
            .await
            .expect("record_profile fidl failed")
            .expect_err("concurrent record_profile succeeded");
        assert_eq!(zx::Status::err_from_raw(dup_err), zx::Status::BAD_STATE);

        // Trigger page faults on vmo1 (first and second readahead windows) and vmo2 (first window).
        let vmo1_dup = vmo1.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup vmo1 failed");
        let vmo2_dup = vmo2.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup vmo2 failed");
        fasync::unblock(move || {
            let mut buf = [0u8; 4096];
            vmo1_dup.read(&mut buf, 4096).expect("read vmo1 window 0 failed");
            vmo2_dup.read(&mut buf, 0).expect("read vmo2 window 0 failed");
            vmo1_dup.read(&mut buf, read_ahead + 4096).expect("read vmo1 window 1 failed");
        })
        .await;

        let profile_vmo = recording_proxy
            .stop()
            .await
            .expect("Recording.Stop fidl failed")
            .expect("Recording.Stop failed");
        let entries: Vec<_> =
            FileMessage::decode_from_vmo(profile_vmo, mapping::BLOCK_SIZE as usize)
                .expect("decode_from_vmo failed")
                .collect();
        assert_eq!(
            entries,
            vec![
                FileMessage { id: key1, offset: 0 },
                FileMessage { id: key2, offset: 0 },
                FileMessage { id: key1, offset: read_ahead },
            ]
        );

        // Dropping a RecordingProxy without calling Stop() and starting a new recording should
        // succeed and discard any entries from the aborted session.
        let (aborted_proxy, aborted_server) = create_proxy::<fblock::RecordingMarker>();
        proxy
            .record_profile(aborted_server)
            .await
            .expect("record_profile fidl failed")
            .expect("record_profile failed");
        drop(aborted_proxy);

        let (recording_proxy2, recording_server2) = create_proxy::<fblock::RecordingMarker>();
        proxy
            .record_profile(recording_server2)
            .await
            .expect("record_profile after drop fidl failed")
            .expect("record_profile after drop failed");
        fasync::unblock(move || {
            let mut buf = [0u8; 4096];
            vmo2.read(&mut buf, read_ahead).expect("read vmo2 window 1 failed");
        })
        .await;
        let profile_vmo2 = recording_proxy2
            .stop()
            .await
            .expect("Recording.Stop fidl failed")
            .expect("Recording.Stop failed");
        let entries2: Vec<_> =
            FileMessage::decode_from_vmo(profile_vmo2, mapping::BLOCK_SIZE as usize)
                .expect("decode_from_vmo failed")
                .collect();
        assert_eq!(entries2, vec![FileMessage { id: key2, offset: read_ahead }]);

        proxy.close().await.expect("close fidl failed").expect("close session failed");
        task.await;
    }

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
    async fn test_open_child_session_multi_parent() {
        fn commit_single_extent(
            sender: &mut SyncSender<RawMappingCommand>,
            len: u64,
            dev_offset: u64,
            make_cmd: impl FnOnce(u32) -> MappingCommand,
        ) {
            let extents = vec![Extent::try_new(0..len, Some(dev_offset)).expect("Extent")];
            let encoded = Extents::try_new(&extents, 0).expect("Extents::try_new");
            let mut payload = sender.reserve_payload(8).expect("reserve_payload");
            for (elem, val) in payload.data().iter_as_mut::<u64>().zip(encoded.encode()) {
                elem.write(val.to_le());
            }
            let offset = payload.offset();
            payload.commit(make_cmd(offset).into()).expect("commit mapping");
        }

        let count_threads_named = |expected_name: &str| {
            let process = fuchsia_runtime::process_self();
            process
                .threads()
                .expect("threads failed")
                .into_iter()
                .filter(|koid| {
                    process
                        .get_child(koid, zx::Rights::SAME_RIGHTS)
                        .and_then(|t| t.get_name())
                        .map(|name| name == expected_name)
                        .unwrap_or(false)
                })
                .count()
        };

        let parent1_len = TARGET_READ_AHEAD_SIZE as usize;
        let parent2_len = TARGET_READ_AHEAD_SIZE as usize;
        let mut block_data = vec![0xAAu8; parent1_len];
        block_data.resize(parent1_len + parent2_len, 0xBB);
        let service = Arc::new(FakeBlockService::new(block_data));
        let handler = Arc::new(FakeHandler);

        let (root_proxy, root_server) = create_proxy::<fblock::MapperSessionMarker>();
        let root_mapping_vmo = zx::Vmo::create(65536).expect("create root_mapping_vmo failed");
        let root_port = zx::Port::create();
        let delivery_queue = zx::Vmo::create(DELIVERY_VMO_SIZE).expect("create delivery_queue");

        let fut = serve_mapper_session(
            handler,
            service,
            root_server,
            root_mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup root_mapping"),
            Some(root_port.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup root_port")),
            Some(delivery_queue.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup delivery")),
        )
        .expect("serve_mapper_session failed");
        let root_task = fasync::Task::spawn(async move {
            let _ = fut.await;
        });

        let mut root_sender =
            SyncSender::<RawMappingCommand>::new(root_mapping_vmo, Alignment::SIZE_8B, 256)
                .expect("SyncSender");
        let write_root_mapping =
            |sender: &mut SyncSender<RawMappingCommand>, key: u64, len: u64, dev_offset: u64| {
                commit_single_extent(sender, len, dev_offset, |offset| MappingCommand::Mappings {
                    key,
                    offset,
                    stored_size: len,
                    uncompressed_size: len,
                    device_offset: 0,
                    metadata_count: 0,
                    extent_count: 1,
                    encrypted: false,
                });
            };

        let parent_key_1 = 1u64;
        let parent_key_2 = 2u64;
        write_root_mapping(&mut root_sender, parent_key_1, parent1_len as u64, 0);

        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("create pager"));
        let child_port = zx::Port::create();
        let child_mapping_vmo = zx::Vmo::create(65536).expect("create child_mapping_vmo");
        let (child_proxy, child_server) = create_proxy::<fblock::MapperSessionMarker>();
        root_proxy
            .open_child_session(
                child_server,
                child_mapping_vmo
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .expect("dup child_mapping_vmo"),
                fblock::ChildSessionOptions {
                    port: Some(
                        child_port.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup port"),
                    ),
                    ..Default::default()
                },
            )
            .expect("open_child_session fidl");

        while count_threads_named("child-pager") == 0 {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(count_threads_named("child-pager"), 1);

        let mut child_sender =
            SyncSender::<RawMappingCommand>::new(child_mapping_vmo, Alignment::SIZE_8B, 256)
                .expect("SyncSender");
        let write_child_mapping =
            |sender: &mut SyncSender<RawMappingCommand>, key: u64, parent_key: u64, len: u64| {
                commit_single_extent(sender, len, 0, |offset| MappingCommand::ChildMappings {
                    key,
                    parent_key,
                    offset,
                    stored_size: len,
                    extent_count: 1,
                });
            };

        // Push both child mappings before `parent_key_2` has been mapped in `root_sender` to
        // verify `ChildMappings` defers until `parent_key_2` loads without needing a separate wait.
        let child_key_1 = 101u64;
        let child_key_2 = 102u64;
        write_child_mapping(&mut child_sender, child_key_1, parent_key_1, 4096);
        write_child_mapping(&mut child_sender, child_key_2, parent_key_2, 4096);
        write_root_mapping(&mut root_sender, parent_key_2, parent2_len as u64, parent1_len as u64);

        let child_vmo_1 = pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key_1, 4096)
            .expect("create child_vmo_1");
        let child_vmo_2 = pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key_2, 4096)
            .expect("create child_vmo_2");

        let mut vmos_by_key = HashMap::new();
        vmos_by_key.insert(
            child_key_1,
            child_vmo_1.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup child_vmo_1"),
        );
        vmos_by_key.insert(
            child_key_2,
            child_vmo_2.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup child_vmo_2"),
        );

        let delivery_for_rx =
            delivery_queue.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup delivery_queue");
        let supply_vmo =
            delivery_queue.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup supply_vmo");
        let pager_for_rx = pager.clone();
        let delivery_thread = std::thread::spawn(move || {
            let receiver = Receiver::<RawDeliveryCommand>::new(
                delivery_for_rx,
                PENDING_DELIVERY_COMMANDS_CAPACITY,
            )
            .expect("Receiver::new");
            while let Ok(msg) = receiver.claim() {
                if let Ok(DeliveryCommand::ChildData {
                    offset,
                    child_key,
                    child_target_offset,
                    in_chunk_offset,
                    child_length,
                    ..
                }) = DeliveryCommand::try_from(*msg)
                {
                    let vmo = vmos_by_key.get(&child_key).expect("unknown child_key");
                    let vmo_offset =
                        msg.payload_region_offset() as u64 + offset as u64 + in_chunk_offset as u64;
                    pager_for_rx
                        .supply_pages(
                            vmo,
                            child_target_offset..(child_target_offset + child_length as u64),
                            &supply_vmo,
                            vmo_offset,
                        )
                        .expect("supply_pages");
                }
                msg.pop().expect("pop");
            }
        });

        let buf1 = fasync::unblock(move || {
            let mut buf = vec![0u8; 4096];
            child_vmo_1.read(&mut buf, 0).expect("read child_vmo_1");
            buf
        })
        .await;
        assert_eq!(buf1, vec![0xAAu8; 4096]);

        let buf2 = fasync::unblock(move || {
            let mut buf = vec![0u8; 4096];
            child_vmo_2.read(&mut buf, 0).expect("read child_vmo_2");
            buf
        })
        .await;
        assert_eq!(buf2, vec![0xBBu8; 4096]);

        child_proxy.close().await.expect("close child fidl").expect("close child");
        while count_threads_named("child-pager") != 0 {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        root_proxy.close().await.expect("close root fidl").expect("close root");
        root_task.await;

        let _ = delivery_queue.signal(zx::Signals::empty(), SIG_SHUTDOWN);
        delivery_thread.join().expect("join delivery_thread");
    }

    #[fuchsia::test]
    async fn test_open_child_session_epitaphs() {
        async fn expect_epitaph(proxy: fblock::MapperSessionProxy, expected: zx::Status) {
            let event = proxy.take_event_stream().next().await;
            assert!(
                matches!(
                    event,
                    Some(Err(fidl::Error::ClientChannelClosed {
                        epitaph: fidl::Epitaph::Explicit(Err(status)),
                        ..
                    })) if status == expected
                ),
                "expected epitaph {expected:?}, got {event:?}"
            );
        }

        let service = Arc::new(FakeBlockService::new(vec![0xAAu8; 8192]));
        let handler = Arc::new(FakeHandler);

        // 1. Direct (non-verifier) root session rejects `(None, Some(port), None)` with
        // `NOT_SUPPORTED`, and rejects invalid option combinations with `INVALID_ARGS`.
        let (direct_proxy, direct_server) = create_proxy::<fblock::MapperSessionMarker>();
        let direct_vmo = zx::Vmo::create(65536).expect("create direct_vmo");
        let direct_fut = serve_mapper_session(
            handler.clone(),
            service.clone(),
            direct_server,
            direct_vmo,
            None,
            None,
        )
        .expect("serve direct session");
        let direct_task = fasync::Task::spawn(async move {
            let _ = direct_fut.await;
        });

        let (c_proxy, c_server) = create_proxy::<fblock::MapperSessionMarker>();
        direct_proxy
            .open_child_session(
                c_server,
                zx::Vmo::create(65536).unwrap(),
                fblock::ChildSessionOptions {
                    port: Some(zx::Port::create()),
                    ..Default::default()
                },
            )
            .expect("open_child_session");
        expect_epitaph(c_proxy, zx::Status::NOT_SUPPORTED).await;

        let (c_proxy, c_server) = create_proxy::<fblock::MapperSessionMarker>();
        direct_proxy
            .open_child_session(
                c_server,
                zx::Vmo::create(65536).unwrap(),
                fblock::ChildSessionOptions::default(),
            )
            .expect("open_child_session");
        expect_epitaph(c_proxy, zx::Status::INVALID_ARGS).await;

        let (c_proxy, c_server) = create_proxy::<fblock::MapperSessionMarker>();
        direct_proxy
            .open_child_session(
                c_server,
                zx::Vmo::create(65536).unwrap(),
                fblock::ChildSessionOptions {
                    parent_key: Some(1),
                    port: Some(zx::Port::create()),
                    delivery_queue: None,
                    ..Default::default()
                },
            )
            .expect("open_child_session");
        expect_epitaph(c_proxy, zx::Status::INVALID_ARGS).await;

        direct_proxy.close().await.expect("close direct fidl").expect("close direct");
        direct_task.await;

        // 2. Verifier root session: test nested `OpenChildSession` (`NOT_SUPPORTED`),
        // `PreparedMapperSession::new` failure (`ACCESS_DENIED`) on both multi-parent and
        // single-parent child sessions, `on_open_mapper_session` failure (`ACCESS_DENIED`), and
        // cancelled `wait_for_file` (`NOT_FOUND`).
        let (root_proxy, root_server) = create_proxy::<fblock::MapperSessionMarker>();
        let root_mapping_vmo = zx::Vmo::create(65536).expect("create root_mapping_vmo");
        let root_port = zx::Port::create();
        let delivery_queue = zx::Vmo::create(DELIVERY_VMO_SIZE).expect("create delivery_queue");
        let root_fut = serve_mapper_session(
            handler,
            service,
            root_server,
            root_mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            Some(root_port),
            Some(delivery_queue),
        )
        .expect("serve verifier session");
        let root_task = fasync::Task::spawn(async move {
            let _ = root_fut.await;
        });

        let mut root_sender =
            SyncSender::<RawMappingCommand>::new(root_mapping_vmo, Alignment::SIZE_8B, 256)
                .expect("SyncSender");
        let extents = vec![Extent::try_new(0..4096, Some(0)).expect("Extent")];
        let encoded = Extents::try_new(&extents, 0).expect("Extents::try_new");
        let mut payload = root_sender.reserve_payload(8).expect("reserve_payload");
        for (elem, val) in payload.data().iter_as_mut::<u64>().zip(encoded.encode()) {
            elem.write(val.to_le());
        }
        let offset = payload.offset();
        payload
            .commit(
                MappingCommand::Mappings {
                    key: 1,
                    offset,
                    stored_size: 4096,
                    uncompressed_size: 4096,
                    device_offset: 0,
                    metadata_count: 0,
                    extent_count: 1,
                    encrypted: false,
                }
                .into(),
            )
            .expect("commit root mapping");

        // Open a valid multi-parent child session and verify nested `OpenChildSession` returns
        // `NOT_SUPPORTED`.
        let (child_proxy, child_server) = create_proxy::<fblock::MapperSessionMarker>();
        root_proxy
            .open_child_session(
                child_server,
                zx::Vmo::create(65536).unwrap(),
                fblock::ChildSessionOptions {
                    port: Some(zx::Port::create()),
                    ..Default::default()
                },
            )
            .expect("open valid child");
        let (nested_proxy, nested_server) = create_proxy::<fblock::MapperSessionMarker>();
        child_proxy
            .open_child_session(
                nested_server,
                zx::Vmo::create(65536).unwrap(),
                fblock::ChildSessionOptions {
                    port: Some(zx::Port::create()),
                    ..Default::default()
                },
            )
            .expect("open nested child");
        expect_epitaph(nested_proxy, zx::Status::NOT_SUPPORTED).await;
        child_proxy.close().await.expect("close child fidl").expect("close child");

        // `PreparedMapperSession::new` failure (`Receiver::new` rejects unmappable `mapping_vmo`)
        // on both child session modes sends `ACCESS_DENIED`.
        let no_map_rights = zx::Rights::VMO_DEFAULT - zx::Rights::MAP;
        let (bad_multi_proxy, bad_multi_server) = create_proxy::<fblock::MapperSessionMarker>();
        root_proxy
            .open_child_session(
                bad_multi_server,
                zx::Vmo::create(65536).unwrap().replace_handle(no_map_rights).unwrap(),
                fblock::ChildSessionOptions {
                    port: Some(zx::Port::create()),
                    ..Default::default()
                },
            )
            .expect("open bad multi child");
        expect_epitaph(bad_multi_proxy, zx::Status::ACCESS_DENIED).await;

        let (bad_single_proxy, bad_single_server) = create_proxy::<fblock::MapperSessionMarker>();
        root_proxy
            .open_child_session(
                bad_single_server,
                zx::Vmo::create(65536).unwrap().replace_handle(no_map_rights).unwrap(),
                fblock::ChildSessionOptions { parent_key: Some(1), ..Default::default() },
            )
            .expect("open bad single child");
        expect_epitaph(bad_single_proxy, zx::Status::ACCESS_DENIED).await;

        // `prepare_mapper_session` failure (`Verifier::new` rejects unmappable `delivery_queue`)
        // sends `ACCESS_DENIED`.
        let (bad_verifier_proxy, bad_verifier_server) =
            create_proxy::<fblock::MapperSessionMarker>();
        root_proxy
            .open_child_session(
                bad_verifier_server,
                zx::Vmo::create(65536).unwrap(),
                fblock::ChildSessionOptions {
                    parent_key: Some(1),
                    port: Some(zx::Port::create()),
                    delivery_queue: Some(
                        zx::Vmo::create(DELIVERY_VMO_SIZE)
                            .unwrap()
                            .replace_handle(no_map_rights)
                            .unwrap(),
                    ),
                    ..Default::default()
                },
            )
            .expect("open bad verifier child");
        expect_epitaph(bad_verifier_proxy, zx::Status::ACCESS_DENIED).await;

        // Removing key 999 via `CloseBlob` while `wait_for_file(999)` is pending cancels loading
        // and sends `NOT_FOUND`.
        let (unmapped_proxy, unmapped_server) = create_proxy::<fblock::MapperSessionMarker>();
        root_proxy
            .open_child_session(
                unmapped_server,
                zx::Vmo::create(65536).unwrap(),
                fblock::ChildSessionOptions { parent_key: Some(999), ..Default::default() },
            )
            .expect("open unmapped child");
        assert_eq!(
            root_proxy.create_vmo(4096, fblock::CreateVmoOptions::empty()).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );
        fasync::Task::spawn(async {}).await;
        root_sender.push(MappingCommand::CloseBlob { key: 999 }.into()).expect("push CloseBlob");
        expect_epitaph(unmapped_proxy, zx::Status::NOT_FOUND).await;

        root_proxy.close().await.expect("close root fidl").expect("close root");
        root_task.await;
    }

    #[fuchsia::test]
    fn test_map_pager_failure_status_fallback() {
        // Verify against the real Zircon pager that an unsupported failure status falls back via
        // `mapping::pager_fail_status` rather than failing `op_range` with `ZX_ERR_INVALID_ARGS`.
        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new(
            pager,
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        ));
        let (key, vmo) = direct_pager.create_vmo(4096, fblock::CreateVmoOptions::empty()).unwrap();
        let vmo_clone = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            vmo_clone.read(&mut buf, 0)
        });
        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait");
        assert_eq!(packet.key(), key);

        let mut request = direct_pager.get_page_request(key, 0..4096);
        request.set_failure_status(zx::Status::INTERNAL);
        drop(request);

        assert_eq!(reader_thread.join().unwrap(), Err(zx::Status::BAD_STATE));
    }

    #[fuchsia::test]
    async fn test_mapper_session_fsverity_and_error_reporting() {
        // Use a 2-block (8192-byte) file so `valid_merkle` spans 2 blocks (leaf layer + descriptor
        // block), ensuring `corrupt_merkle[0] ^= 0xFF` fails Merkle tree validation during metadata
        // loading (`FileEntry::Failed(IO_DATA_INTEGRITY)`).
        let file_size = 8192u64;
        let valid_data = vec![0x42u8; file_size as usize];
        let valid_merkle = serialize_fsverity_metadata(&valid_data, file_size, &[0xAB; 8]);
        assert_eq!(valid_merkle.len(), file_size as usize);
        let mut corrupt_data = valid_data.clone();
        corrupt_data[128] ^= 0xFF;
        let mut corrupt_merkle = valid_merkle.clone();
        corrupt_merkle[0] ^= 0xFF; // Corrupt leaf 0 digest in leaf layer.

        // Layout on `FakeBlockService` (reads at >= 32768 simulate block read I/O errors):
        // - 0..8192: valid data
        // - 8192..16384: valid fsverity metadata
        // - 16384..24576: corrupted data
        // - 24576..32768: corrupted fsverity metadata
        let mut device_data = vec![0u8; 32768];
        device_data[0..8192].copy_from_slice(&valid_data);
        device_data[8192..16384].copy_from_slice(&valid_merkle);
        device_data[16384..24576].copy_from_slice(&corrupt_data);
        device_data[24576..32768].copy_from_slice(&corrupt_merkle);

        let service = Arc::new(FakeBlockService::new(device_data));
        let handler = Arc::new(FakeHandler);

        let (proxy, server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(65536).expect("create mapping_vmo failed");
        let fut = serve_mapper_session(
            handler,
            service,
            server,
            mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle failed"),
            None,
            None,
        )
        .expect("serve_mapper_session failed");
        let task = fasync::Task::spawn(async move {
            let _ = fut.await;
        });

        let mut sender = SyncSender::<RawMappingCommand>::new(mapping_vmo, Alignment::SIZE_8B, 256)
            .expect("SyncSender::new failed");
        let mut send_fsverity_map = |key: u64, data_dev_offset: u64, meta_dev_offset: u64| {
            let data_extents = Extents::try_new(
                [Extent::try_new(0..file_size, Some(data_dev_offset)).unwrap()],
                0,
            )
            .unwrap();
            let meta_extents = Extents::try_new(
                [Extent::try_new(0..file_size, Some(meta_dev_offset)).unwrap()],
                0,
            )
            .unwrap();
            let mut payload = sender.reserve_payload(16).expect("reserve_payload failed");
            for (mut chunk, val) in payload.data().chunks_mut(8).zip(
                Extents::encode_extents(&data_extents)
                    .chain(Extents::encode_extents(&meta_extents)),
            ) {
                chunk.copy_from_slice(&val.to_le_bytes());
            }
            let cmd = MappingCommand::FsverityMappings {
                key,
                offset: payload.offset() as u32,
                stored_size: file_size,
                device_offset: 0,
                metadata_count: 1,
                extent_count: 1,
                encrypted: false,
            };
            payload.commit(cmd.into()).expect("payload commit failed");
        };

        // 1. Valid fsverity file: VMO read succeeds with verified contents.
        let (key_ok, vmo_ok) = proxy
            .create_vmo(file_size, fblock::CreateVmoOptions::empty())
            .await
            .unwrap()
            .expect("create_vmo ok failed");
        send_fsverity_map(key_ok, 0, 8192);
        let read_ok = fasync::unblock(move || {
            let mut buf = vec![0u8; file_size as usize];
            vmo_ok.read(&mut buf, 0).map(|()| buf)
        })
        .await;
        assert_eq!(read_ok, Ok(valid_data));

        // 2. Corrupted fsverity data block: VMO read fails with `ZX_ERR_IO_DATA_INTEGRITY`.
        let (key_corrupt_data, vmo_corrupt_data) = proxy
            .create_vmo(file_size, fblock::CreateVmoOptions::empty())
            .await
            .unwrap()
            .expect("create_vmo corrupt_data failed");
        send_fsverity_map(key_corrupt_data, 16384, 8192);
        let read_corrupt_data = fasync::unblock(move || {
            let mut buf = [0u8; 4096];
            vmo_corrupt_data.read(&mut buf, 0)
        })
        .await;
        assert_eq!(read_corrupt_data, Err(zx::Status::IO_DATA_INTEGRITY));

        // 3. Storage I/O failure reading fsverity data block: VMO read fails with `ZX_ERR_IO`.
        let (key_io_data, vmo_io_data) = proxy
            .create_vmo(file_size, fblock::CreateVmoOptions::empty())
            .await
            .unwrap()
            .expect("create_vmo io_data failed");
        send_fsverity_map(key_io_data, 32768, 8192);
        let read_io_data = fasync::unblock(move || {
            let mut buf = [0u8; 4096];
            vmo_io_data.read(&mut buf, 0)
        })
        .await;
        assert_eq!(read_io_data, Err(zx::Status::IO));

        // 4. Corrupted fsverity metadata: both first and subsequent VMO reads fail with
        //    `ZX_ERR_IO_DATA_INTEGRITY` without hanging.
        let (key_corrupt_meta, vmo_corrupt_meta) = proxy
            .create_vmo(file_size, fblock::CreateVmoOptions::empty())
            .await
            .unwrap()
            .expect("create_vmo corrupt_meta failed");
        send_fsverity_map(key_corrupt_meta, 0, 24576);
        let vmo_corrupt_meta = fasync::unblock(move || {
            let mut buf = [0u8; 4096];
            assert_eq!(vmo_corrupt_meta.read(&mut buf, 0), Err(zx::Status::IO_DATA_INTEGRITY));
            assert_eq!(vmo_corrupt_meta.read(&mut buf, 0), Err(zx::Status::IO_DATA_INTEGRITY));
            vmo_corrupt_meta
        })
        .await;
        drop(vmo_corrupt_meta);

        // 5. Storage I/O failure reading fsverity metadata: both first and subsequent VMO reads
        //    fail with `ZX_ERR_IO` without hanging.
        let (key_io_meta, vmo_io_meta) = proxy
            .create_vmo(file_size, fblock::CreateVmoOptions::empty())
            .await
            .unwrap()
            .expect("create_vmo io_meta failed");
        send_fsverity_map(key_io_meta, 0, 32768);
        fasync::unblock(move || {
            let mut buf = [0u8; 4096];
            assert_eq!(vmo_io_meta.read(&mut buf, 0), Err(zx::Status::IO));
            assert_eq!(vmo_io_meta.read(&mut buf, 0), Err(zx::Status::IO));
        })
        .await;

        proxy.close().await.expect("close fidl failed").expect("close session failed");
        task.await;
    }

    #[fuchsia::test]
    fn test_direct_page_request_split_at_precommit_and_detach() {
        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new(pager, port));

        let (key, vmo) = direct_pager
            .create_vmo(8192, fblock::CreateVmoOptions::empty())
            .expect("create_vmo failed");

        let mut tail_req = direct_pager.get_page_request(key, 0..8192);
        tail_req.set_failure_status(zx::Status::IO_DATA_INTEGRITY);
        let mut head_req = tail_req.split_at(4096);
        assert_eq!(head_req.range(), 0..4096);
        assert_eq!(tail_req.range(), 4096..8192);
        assert_eq!(head_req.failure_status, zx::Status::IO_DATA_INTEGRITY);
        assert_eq!(tail_req.failure_status, zx::Status::IO_DATA_INTEGRITY);

        head_req.prepare(0..4096, None).expect("prepare failed");
        let precommit = head_req.precommit();
        assert!(!precommit.is_empty());
        precommit.run();
        head_req.mut_ptr_slice().fill(0x7B);
        head_req.commit(4096).expect("commit failed");
        drop(head_req);

        let mut first_page = [0u8; 4096];
        vmo.read(&mut first_page, 0).expect("reading committed head page failed");
        assert_eq!(first_page, [0x7Bu8; 4096]);

        // Drop `tail_req` uncommitted on a background fault to verify `split_at` preserved
        // `IO_DATA_INTEGRITY` across the split.
        drop(tail_req);

        // Detaching via `unregister_file` detaches the VMO and fails subsequent faults cleanly
        // rather than hanging on a live `DirectPager`.
        direct_pager.unregister_file(key);
        let mut second_page = [0u8; 4096];
        assert!(vmo.read(&mut second_page, 4096).is_err());
    }

    #[fuchsia::test]
    fn test_direct_page_request_pools_transfer_buffers() {
        let page_size = zx::system_get_page_size() as usize;
        let pool_size = page_size * 4;
        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
        let port = zx::Port::create();
        let direct_pager = Arc::new(DirectPager::new_with_transfer_pool_size(
            pager,
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            pool_size,
        ));

        let (key, vmo) = direct_pager
            .create_vmo((page_size * 4) as u64, fblock::CreateVmoOptions::empty())
            .expect("create_vmo failed");

        // Oversized requests return an error rather than panicking `BufferAllocator`, and empty
        // preparations succeed without allocating from the pool.
        let mut oversized = direct_pager.get_page_request(key, 0..(pool_size + page_size) as u64);
        assert!(oversized.prepare(0..(pool_size + page_size) as u64, None).is_err());
        let mut empty = direct_pager.get_page_request(key, 0..0);
        empty.prepare(0..0, None).expect("empty prepare failed");
        assert!(empty.precommit().is_empty());

        // Hold an initial single-page transfer buffer so the next two-page request is allocated at
        // a non-zero offset inside `transfer_vmo`.
        let mut held = direct_pager.get_page_request(key, 0..page_size as u64);
        held.prepare(0..page_size as u64, None).expect("held prepare failed");
        held.mut_ptr_slice().fill(0xAB);

        let mut second =
            direct_pager.get_page_request(key, page_size as u64..(page_size * 3) as u64);
        second
            .prepare(page_size as u64..(page_size * 3) as u64, None)
            .expect("second prepare failed");
        assert_ne!(second.transfer.as_ref().unwrap().range().start, 0);
        second.mut_ptr_slice().subslice_mut(0..page_size).fill(0xCD);
        second.mut_ptr_slice().subslice_mut(page_size..page_size * 2).fill(0xEF);
        second.commit(page_size).expect("commit first page of second request");
        second.commit(page_size).expect("commit second page of second request");
        drop(second);

        let mut read_buf = vec![0u8; page_size * 2];
        vmo.read(&mut read_buf, page_size as u64).expect("read second request pages");
        assert_eq!(&read_buf[..page_size], &vec![0xCDu8; page_size][..]);
        assert_eq!(&read_buf[page_size..], &vec![0xEFu8; page_size][..]);

        // Dropping `held` returns offset 0 to `transfer_allocator` so the next request reuses it,
        // and an unaligned `commit` zeroes any leftover bytes in the trailing page.
        drop(held);
        let mut reused = direct_pager.get_page_request(key, 0..page_size as u64);
        reused.prepare(0..page_size as u64, None).expect("reused prepare failed");
        assert_eq!(reused.transfer.as_ref().unwrap().range().start, 0);
        reused.mut_ptr_slice().subslice_mut(0..16).fill(0x55);
        reused.commit(16).expect("unaligned commit failed");
        drop(reused);

        let mut first_page = vec![0u8; page_size];
        vmo.read(&mut first_page, 0).expect("read reused page");
        assert_eq!(&first_page[..16], &[0x55u8; 16]);
        assert_eq!(&first_page[16..], &vec![0u8; page_size - 16][..]);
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
}
