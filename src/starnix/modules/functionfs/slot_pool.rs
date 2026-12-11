// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_hardware_usb_endpoint as fendpoint;
use fidl_fuchsia_hardware_usb_request as frequest;
use fuchsia_async as fasync;
use fuchsia_async::TimeoutExt as _;
use futures::FutureExt as _;
use starnix_core::power::mark_proxy_message_handled;
use starnix_logging::log_warn;
use std::collections::HashSet;
use std::sync::Once;

// TODO(https://fxbug.dev/548750576): Remove dead_code allowances once direct endpoint paths wire up
// `RxSlotPool`, `TxSlotPool`, and their helpers.
#[allow(dead_code)]
pub(crate) const BULK_PIPELINE_DEPTH: usize = 8;
const _: () = assert!(BULK_PIPELINE_DEPTH <= u16::BITS as usize);

#[allow(dead_code)]
pub(crate) const BULK_RX_SG_SLOT_SIZE: usize = 65536;
#[allow(dead_code)]
pub(crate) const BULK_TX_SG_SLOT_SIZE: usize = 16384;

/// Slot size for bulk endpoints without scatter-gather support.
///
/// `EndpointServer` allocates paged VMOs, so non-SG endpoints require each request buffer to fit
/// within a single physical page (`<= zx::system_get_page_size()`).
#[allow(dead_code)]
pub(crate) const BULK_NON_SG_SLOT_SIZE: usize = 4096;

const ENDPOINT_CONTROL_RPC_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

#[allow(dead_code)]
pub(crate) fn is_shutdown_status(status: zx::Status) -> bool {
    matches!(
        status,
        zx::Status::BAD_STATE
            | zx::Status::CANCELED
            | zx::Status::PEER_CLOSED
            | zx::Status::IO_NOT_PRESENT
    )
}

/// Flushes CPU cache lines for a mapped VMO range.
///
/// # Safety
/// `addr` must point to a live, readable and writable VMAR mapping covering at least `len` bytes
/// (writable permission is required for cache invalidation on some architectures).
unsafe fn flush_cache(addr: usize, len: usize, flags: u32, context: &str) {
    static CACHE_FLUSH_WARN_ONCE: Once = Once::new();
    // SAFETY: Caller guarantees `[addr, addr + len)` is a live readable/writable VMAR mapping.
    let status = unsafe { zx::sys::zx_cache_flush(addr as *const u8, len, flags) };
    if let Err(err) = zx::Status::ok(status) {
        CACHE_FLUSH_WARN_ONCE.call_once(|| {
            log_warn!("zx_cache_flush failed {context}: {err}");
        });
    }
}

#[allow(dead_code)]
pub(crate) async fn probe_slot_size(
    ep: &fendpoint::EndpointProxy,
    counter: Option<&zx::Counter>,
    sg_slot_size: usize,
) -> Result<usize, zx::Status> {
    let res = ep
        .get_info()
        .map(Some)
        .on_timeout(fasync::MonotonicInstant::after(ENDPOINT_CONTROL_RPC_TIMEOUT), || None)
        .await;
    match res {
        Some(Ok(info_res)) => {
            if let Some(counter) = counter {
                mark_proxy_message_handled(counter);
            }
            match info_res {
                Ok(fendpoint::EndpointInfo::Bulk(info))
                    if info.supports_scatter_gather == Some(true) =>
                {
                    Ok(sg_slot_size)
                }
                _ => {
                    debug_assert!(BULK_NON_SG_SLOT_SIZE <= zx::system_get_page_size() as usize);
                    Ok(BULK_NON_SG_SLOT_SIZE)
                }
            }
        }
        Some(Err(_)) => Err(zx::Status::PEER_CLOSED),
        None => Err(zx::Status::TIMED_OUT),
    }
}

#[derive(Debug)]
struct MappedSlot {
    _vmo: zx::Vmo,
    addr: usize,
    map_len: usize,
}

impl Drop for MappedSlot {
    fn drop(&mut self) {
        // SAFETY: `self.addr` was mapped into `vmar_root_self()` with `self.map_len` and is
        // unmapped here before `self._vmo` drops.
        unsafe {
            let _ = fuchsia_runtime::vmar_root_self().unmap(self.addr, self.map_len);
        }
    }
}

/// Shared backing store of pre-registered, memory-mapped VMO DMA buffers and pre-allocated
/// `Request` templates for a USB bulk endpoint.
#[derive(Debug)]
struct MappedSlotPool {
    slots: [MappedSlot; BULK_PIPELINE_DEPTH],
    requests: [Option<frequest::Request>; BULK_PIPELINE_DEPTH],
    slot_size: usize,
}

#[allow(dead_code)]
impl MappedSlotPool {
    async fn new(
        ep: &fendpoint::EndpointProxy,
        counter: Option<&zx::Counter>,
        sg_slot_size: usize,
        invalidate_on_init: bool,
    ) -> Result<Self, zx::Status> {
        let slot_size = probe_slot_size(ep, counter, sg_slot_size).await?;
        // TODO(https://fxbug.dev/42078432): Unregister VMOs while USB is offline and re-register
        // them on ONLINE transitions so scatter-gather DMA buffers (up to 640 KiB across RX and
        // TX pools) do not remain pinned while disconnected.
        let vmo_infos: Vec<fendpoint::VmoInfo> = (0..BULK_PIPELINE_DEPTH)
            .map(|id| fendpoint::VmoInfo {
                id: Some(id as u64),
                size: Some(slot_size as u64),
                ..Default::default()
            })
            .collect();

        let registered = match ep
            .register_vmos(vmo_infos)
            .map(Some)
            .on_timeout(fasync::MonotonicInstant::after(ENDPOINT_CONTROL_RPC_TIMEOUT), || None)
            .await
        {
            Some(Ok(registered)) => registered,
            Some(Err(_)) => return Err(zx::Status::PEER_CLOSED),
            None => return Err(zx::Status::TIMED_OUT),
        };
        if let Some(counter) = counter {
            mark_proxy_message_handled(counter);
        }

        let mut seen_registered_ids = HashSet::with_capacity(registered.len());
        let mut registered_ids = Vec::with_capacity(registered.len());
        let mut vmo_slots: [Option<zx::Vmo>; BULK_PIPELINE_DEPTH] = std::array::from_fn(|_| None);
        let mut validation_err: Option<zx::Status> = None;

        for mut handle in registered {
            let Some(raw_id) = handle.id else {
                validation_err.get_or_insert(zx::Status::INVALID_ARGS);
                continue;
            };
            if seen_registered_ids.insert(raw_id) {
                registered_ids.push(raw_id);
            }
            let Some(id) = usize::try_from(raw_id).ok().filter(|&id| id < BULK_PIPELINE_DEPTH)
            else {
                validation_err.get_or_insert(zx::Status::OUT_OF_RANGE);
                continue;
            };
            let Some(vmo) = handle.vmo.take() else {
                validation_err.get_or_insert(zx::Status::INVALID_ARGS);
                continue;
            };
            if vmo_slots[id].is_some() {
                validation_err.get_or_insert(zx::Status::ALREADY_EXISTS);
                continue;
            }
            vmo_slots[id] = Some(vmo);
        }

        if let Some(err) = validation_err {
            Self::unregister_slots(ep, counter, &registered_ids).await;
            return Err(err);
        }
        if vmo_slots.iter().any(Option::is_none) {
            Self::unregister_slots(ep, counter, &registered_ids).await;
            return Err(zx::Status::NO_RESOURCES);
        }

        let vmos: [zx::Vmo; BULK_PIPELINE_DEPTH] =
            vmo_slots.map(|vmo| vmo.expect("validated all slots present"));

        match Self::map_slots(vmos, slot_size, invalidate_on_init) {
            Ok(slots) => {
                let requests =
                    std::array::from_fn(|id| Some(make_slot_request(id, slot_size, false)));
                Ok(Self { slots, requests, slot_size })
            }
            Err(status) => {
                Self::unregister_slots(ep, counter, &registered_ids).await;
                Err(status)
            }
        }
    }

    async fn unregister_slots(
        ep: &fendpoint::EndpointProxy,
        counter: Option<&zx::Counter>,
        registered_ids: &[u64],
    ) {
        if registered_ids.is_empty() {
            return;
        }
        let res = ep
            .unregister_vmos(registered_ids)
            .map(Some)
            .on_timeout(fasync::MonotonicInstant::after(ENDPOINT_CONTROL_RPC_TIMEOUT), || None)
            .await;
        match res {
            Some(Ok((failed_vmo_ids, errors))) => {
                if let Some(counter) = counter {
                    mark_proxy_message_handled(counter);
                }
                if !failed_vmo_ids.is_empty() || !errors.is_empty() {
                    log_warn!(
                        "Endpoint.UnregisterVmos failed during rollback: failed_vmo_ids={failed_vmo_ids:?}, errors={errors:?}"
                    );
                }
            }
            Some(Err(err)) => {
                log_warn!("Endpoint.UnregisterVmos failed during rollback: {err}");
            }
            None => {
                log_warn!("Endpoint.UnregisterVmos timed out during rollback");
            }
        }
    }

    fn map_slots(
        vmos: [zx::Vmo; BULK_PIPELINE_DEPTH],
        slot_size: usize,
        invalidate_on_init: bool,
    ) -> Result<[MappedSlot; BULK_PIPELINE_DEPTH], zx::Status> {
        let page_size = zx::system_get_page_size() as usize;
        debug_assert!(BULK_NON_SG_SLOT_SIZE <= page_size);
        let map_len = slot_size.next_multiple_of(page_size);

        let mut seen_koids = HashSet::with_capacity(BULK_PIPELINE_DEPTH);
        for vmo in &vmos {
            let info = vmo.info()?;
            if info.size_bytes < map_len as u64 {
                return Err(zx::Status::OUT_OF_RANGE);
            }
            if info.flags.intersects(
                zx::VmoInfoFlags::RESIZABLE
                    | zx::VmoInfoFlags::PAGER_BACKED
                    | zx::VmoInfoFlags::DISCARDABLE,
            ) {
                return Err(zx::Status::NOT_SUPPORTED);
            }
            if info.cache_policy() != zx::CachePolicy::Cached {
                return Err(zx::Status::NOT_SUPPORTED);
            }
            if !seen_koids.insert(info.koid) {
                return Err(zx::Status::ALREADY_EXISTS);
            }
        }

        // Map with PERM_READ | PERM_WRITE on both endpoints because zx_cache_flush requires a
        // writable mapping on some architectures, and require non-resizable VMOs so mapped slot
        // ranges remain backed for the lifetime of the pool.
        let flags = zx::VmarFlags::PERM_READ
            | zx::VmarFlags::PERM_WRITE
            | zx::VmarFlags::REQUIRE_NON_RESIZABLE;

        let mut mapped = Vec::with_capacity(BULK_PIPELINE_DEPTH);
        for vmo in vmos {
            let addr = fuchsia_runtime::vmar_root_self().map(0, &vmo, 0, map_len, flags)?;
            let slot = MappedSlot { _vmo: vmo, addr, map_len };
            if invalidate_on_init {
                // SAFETY: `slot.addr` is a live readable/writable mapping of `map_len >= slot_size`
                // bytes. Clean and invalidate CPU cache lines before hardware DMA writes into this
                // RX buffer.
                unsafe {
                    flush_cache(
                        slot.addr,
                        slot_size,
                        zx::sys::ZX_CACHE_FLUSH_DATA | zx::sys::ZX_CACHE_FLUSH_INVALIDATE,
                        "during RX slot pool init",
                    );
                }
            }
            mapped.push(slot);
        }
        mapped.try_into().map_err(|_| zx::Status::INTERNAL)
    }

    fn slot_size(&self) -> usize {
        self.slot_size
    }

    fn take_request(
        &mut self,
        slot_id: usize,
        size: usize,
        defer_completion: bool,
    ) -> frequest::Request {
        assert!(slot_id < BULK_PIPELINE_DEPTH && size <= self.slot_size);
        if let Some(mut req) = self.requests[slot_id].take() {
            if let Some(data) = req.data.as_mut() {
                if data.len() == 1 {
                    let region = &mut data[0];
                    region.vmo_id = Some(slot_id as u64);
                    region.offset = Some(0);
                    region.size = Some(size as u64);
                    req.defer_completion = Some(defer_completion);
                    return req;
                }
            }
        }
        make_slot_request(slot_id, size, defer_completion)
    }

    fn return_request(&mut self, slot_id: usize, req: frequest::Request) {
        assert!(slot_id < BULK_PIPELINE_DEPTH);
        if matches!(req.information, Some(frequest::RequestInfo::Bulk(_)))
            && req.data.as_ref().is_some_and(|d| d.len() == 1)
        {
            self.requests[slot_id] = Some(req);
        }
    }
}

/// A fixed-size pool of pre-registered, memory-mapped VMO DMA buffers for a USB bulk OUT (RX)
/// endpoint.
///
/// Create a pool with [`RxSlotPool::new`], which probes the endpoint's scatter-gather support to
/// select [`Self::slot_size`] and registers one offset-0 VMO per slot (`0..BULK_PIPELINE_DEPTH`).
/// Reuse pre-allocated FIDL requests via [`Self::take_request`] / [`Self::return_request`] and
/// recover slot indices from completions via [`completion_slot_id`].
///
/// Callers own slot lifecycle and DMA exclusivity: call [`Self::invalidate_and_flush`] after a
/// completion arrives, then read bytes via [`Self::slice`] before re-queuing the slot.
///
/// All VMAR mappings remain valid until the `RxSlotPool` is dropped.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct RxSlotPool(MappedSlotPool);

#[allow(dead_code)]
impl RxSlotPool {
    pub(crate) async fn new(
        ep: &fendpoint::EndpointProxy,
        counter: Option<&zx::Counter>,
    ) -> Result<Self, zx::Status> {
        MappedSlotPool::new(ep, counter, BULK_RX_SG_SLOT_SIZE, true).await.map(Self)
    }

    pub(crate) fn slot_size(&self) -> usize {
        self.0.slot_size()
    }

    pub(crate) fn take_request(
        &mut self,
        slot_id: usize,
        size: usize,
        defer_completion: bool,
    ) -> frequest::Request {
        self.0.take_request(slot_id, size, defer_completion)
    }

    pub(crate) fn return_request(&mut self, slot_id: usize, req: frequest::Request) {
        self.0.return_request(slot_id, req);
    }

    /// Invalidates CPU cache lines for a completed RX DMA buffer.
    ///
    /// # Safety
    /// Caller must ensure `slot_id` is not concurrently owned by hardware DMA or accessed by
    /// another CPU thread for the duration of the cache flush.
    pub(crate) unsafe fn invalidate_and_flush(&self, slot_id: usize, len: usize) {
        assert!(slot_id < BULK_PIPELINE_DEPTH && len <= self.0.slot_size);
        if len == 0 {
            return;
        }
        // SAFETY: `self.0.slots[slot_id].addr` points to a live readable/writable mapping of at
        // least `self.0.slot_size` bytes, `len <= self.0.slot_size`, and caller guarantees
        // DMA/CPU exclusivity.
        unsafe {
            flush_cache(
                self.0.slots[slot_id].addr,
                len,
                zx::sys::ZX_CACHE_FLUSH_DATA | zx::sys::ZX_CACHE_FLUSH_INVALIDATE,
                "on RX completion",
            );
        }
    }

    /// Returns a shared slice over `[pos..end)` of an RX slot buffer.
    ///
    /// # Safety
    /// Caller must ensure `slot_id` is not re-queued to hardware DMA or concurrently written while
    /// the returned slice is alive.
    pub(crate) unsafe fn slice(&self, slot_id: usize, pos: usize, end: usize) -> &[u8] {
        assert!(slot_id < BULK_PIPELINE_DEPTH && pos <= end && end <= self.0.slot_size);
        let slice_len = end - pos;
        if slice_len == 0 {
            return &[];
        }
        // SAFETY: `self.0.slots[slot_id].addr` is mapped for `map_len >= self.0.slot_size` bytes
        // for the lifetime of `self`, `pos + slice_len == end <= self.0.slot_size`, and caller
        // guarantees no concurrent DMA or CPU writes to `slot_id` during the borrow.
        unsafe {
            let ptr = (self.0.slots[slot_id].addr as *const u8).add(pos);
            std::slice::from_raw_parts(ptr, slice_len)
        }
    }
}

/// A fixed-size pool of pre-registered, memory-mapped VMO DMA buffers for a USB bulk IN (TX)
/// endpoint.
///
/// Create a pool with [`TxSlotPool::new`], which probes the endpoint's scatter-gather support to
/// select [`Self::slot_size`] and registers one offset-0 VMO per slot (`0..BULK_PIPELINE_DEPTH`).
/// Reuse pre-allocated FIDL requests via [`Self::take_request`] / [`Self::return_request`] and
/// recover slot indices from completions via [`completion_slot_id`].
///
/// Callers own slot lifecycle and DMA exclusivity: write payload bytes and flush caches via
/// [`Self::write_and_flush`] before queuing the slot.
///
/// All VMAR mappings remain valid until the `TxSlotPool` is dropped.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct TxSlotPool(MappedSlotPool);

#[allow(dead_code)]
impl TxSlotPool {
    pub(crate) async fn new(
        ep: &fendpoint::EndpointProxy,
        counter: Option<&zx::Counter>,
    ) -> Result<Self, zx::Status> {
        MappedSlotPool::new(ep, counter, BULK_TX_SG_SLOT_SIZE, false).await.map(Self)
    }

    pub(crate) fn slot_size(&self) -> usize {
        self.0.slot_size()
    }

    pub(crate) fn take_request(
        &mut self,
        slot_id: usize,
        size: usize,
        defer_completion: bool,
    ) -> frequest::Request {
        self.0.take_request(slot_id, size, defer_completion)
    }

    pub(crate) fn return_request(&mut self, slot_id: usize, req: frequest::Request) {
        self.0.return_request(slot_id, req);
    }

    /// Copies `src` into a TX slot buffer and cleans CPU cache lines for DMA submission.
    ///
    /// # Safety
    /// Caller must hold exclusive access to `slot_id` (neither queued to hardware DMA nor accessed
    /// concurrently by another thread) and `src` must not alias this slot's mapped memory.
    pub(crate) unsafe fn write_and_flush(&self, slot_id: usize, src: &[u8]) {
        assert!(slot_id < BULK_PIPELINE_DEPTH && src.len() <= self.0.slot_size);
        if src.is_empty() {
            return;
        }
        let addr = self.0.slots[slot_id].addr;
        // SAFETY: `addr` is mapped readable/writable for `map_len >= self.0.slot_size` bytes,
        // `src.len() <= self.0.slot_size`, and caller guarantees exclusive non-aliasing access.
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, src.len());
            flush_cache(addr, src.len(), zx::sys::ZX_CACHE_FLUSH_DATA, "on TX submission");
        }
    }
}

#[allow(dead_code)]
pub(crate) fn make_slot_request(
    slot_id: usize,
    size: usize,
    defer_completion: bool,
) -> frequest::Request {
    frequest::Request {
        information: Some(frequest::RequestInfo::Bulk(frequest::BulkRequestInfo {
            ..Default::default()
        })),
        data: Some(vec![frequest::BufferRegion {
            vmo_id: Some(slot_id as u64),
            offset: Some(0),
            size: Some(size as u64),
            ..Default::default()
        }]),
        defer_completion: Some(defer_completion),
        ..Default::default()
    }
}

#[allow(dead_code)]
pub(crate) fn completion_slot_id(completion: &fendpoint::Completion) -> Option<usize> {
    let region = completion.request.as_ref()?.data.as_ref()?.first()?;
    usize::try_from(region.vmo_id?).ok().filter(|&slot_id| slot_id < BULK_PIPELINE_DEPTH)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use fidl::endpoints::RequestStream as _;
    use futures::StreamExt as _;
    use std::collections::{HashMap, VecDeque};

    #[allow(dead_code)]
    pub(crate) struct TestEndpoint {
        pub(crate) stream: fendpoint::EndpointRequestStream,
        pub(crate) vmos: HashMap<u64, zx::Vmo>,
        queued_batches: VecDeque<VecDeque<frequest::Request>>,
        pub(crate) supports_scatter_gather: bool,
    }

    #[allow(dead_code)]
    impl TestEndpoint {
        pub(crate) fn new(stream: fendpoint::EndpointRequestStream) -> Self {
            Self {
                stream,
                vmos: HashMap::new(),
                queued_batches: VecDeque::new(),
                supports_scatter_gather: true,
            }
        }

        pub(crate) async fn handle_init(&mut self) {
            loop {
                match self.stream.next().await.expect("init item").expect("init fidl") {
                    fendpoint::EndpointRequest::GetInfo { responder } => {
                        responder
                            .send(Ok(&fendpoint::EndpointInfo::Bulk(fendpoint::BulkEndpointInfo {
                                supports_scatter_gather: Some(self.supports_scatter_gather),
                                ..Default::default()
                            })))
                            .expect("send GetInfo response");
                    }
                    fendpoint::EndpointRequest::RegisterVmos { vmo_ids, responder } => {
                        let mut handles = Vec::with_capacity(vmo_ids.len());
                        for info in vmo_ids {
                            let id = info.id.expect("vmo id");
                            let size = info.size.expect("vmo size");
                            let vmo = zx::Vmo::create(size).expect("create vmo");
                            let dup = vmo
                                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                .expect("duplicate vmo");
                            self.vmos.insert(id, dup);
                            handles.push(fendpoint::VmoHandle {
                                id: Some(id),
                                vmo: Some(vmo),
                                ..Default::default()
                            });
                        }
                        responder.send(handles).expect("send RegisterVmos response");
                        return;
                    }
                    other => panic!("Expected GetInfo or RegisterVmos, got {other:?}"),
                }
            }
        }

        pub(crate) async fn next_queued_batch(&mut self) -> Vec<frequest::Request> {
            while let Some(batch) = self.queued_batches.pop_front() {
                if !batch.is_empty() {
                    return batch.into_iter().collect();
                }
            }
            match self.stream.next().await.expect("queue item").expect("queue fidl") {
                fendpoint::EndpointRequest::QueueRequests { req, .. } => req,
                other => panic!("Expected QueueRequests, got {other:?}"),
            }
        }

        pub(crate) async fn next_queued_request(&mut self) -> frequest::Request {
            loop {
                while let Some(front) = self.queued_batches.front_mut() {
                    if let Some(req) = front.pop_front() {
                        if front.is_empty() {
                            self.queued_batches.pop_front();
                        }
                        return req;
                    }
                    self.queued_batches.pop_front();
                }
                match self.stream.next().await.expect("queue item").expect("queue fidl") {
                    fendpoint::EndpointRequest::QueueRequests { req, .. } => {
                        if !req.is_empty() {
                            self.queued_batches.push_back(req.into_iter().collect());
                        }
                    }
                    other => panic!("Expected QueueRequests, got {other:?}"),
                }
            }
        }

        pub(crate) fn write_request_data(&self, req: &frequest::Request, payload: &[u8]) {
            let region = &req.data.as_ref().expect("data")[0];
            let offset = region.offset.expect("offset");
            assert_eq!(offset, 0, "slot requests must use offset = 0");
            let size = region.size.expect("size") as usize;
            assert!(
                payload.len() <= size,
                "payload length {} exceeds request BufferRegion size {}",
                payload.len(),
                size
            );
            let vmo_id = region.vmo_id.expect("vmo_id");
            let vmo = self.vmos.get(&vmo_id).expect("registered vmo");
            vmo.write(payload, offset).expect("vmo write");
        }

        pub(crate) fn read_request_data(&self, req: &frequest::Request) -> Vec<u8> {
            let region = &req.data.as_ref().expect("data")[0];
            let offset = region.offset.expect("offset");
            assert_eq!(offset, 0, "slot requests must use offset = 0");
            let size = region.size.expect("size") as usize;
            assert!(size > 0, "EndpointServer rejects zero-size BufferRegions");
            let vmo_id = region.vmo_id.expect("vmo_id");
            let vmo = self.vmos.get(&vmo_id).expect("registered vmo");
            let mut out = vec![0u8; size];
            vmo.read(&mut out, offset).expect("vmo read");
            out
        }

        pub(crate) fn complete(
            &self,
            req: frequest::Request,
            status: Result<(), zx::Status>,
            transfer_size: u64,
        ) {
            let raw_status = match status {
                Ok(()) => zx::sys::ZX_OK,
                Err(s) => s.into_raw(),
            };
            let completion = fendpoint::Completion {
                request: Some(req),
                status: Some(raw_status),
                transfer_size: Some(transfer_size),
                ..Default::default()
            };
            let _ = self.stream.control_handle().send_on_completion(vec![completion]);
        }
    }

    fn make_valid_registered_handles(
        slot_size: usize,
    ) -> (Vec<zx::Vmo>, Vec<fendpoint::VmoHandle>) {
        let mut originals = Vec::with_capacity(BULK_PIPELINE_DEPTH);
        let mut handles = Vec::with_capacity(BULK_PIPELINE_DEPTH);
        for id in 0..BULK_PIPELINE_DEPTH {
            let vmo = zx::Vmo::create(slot_size as u64).expect("create slot vmo");
            let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate slot vmo");
            originals.push(vmo);
            handles.push(fendpoint::VmoHandle {
                id: Some(id as u64),
                vmo: Some(dup),
                ..Default::default()
            });
        }
        (originals, handles)
    }

    #[fuchsia::test]
    async fn test_slot_pools_probe_sizes_reuse_requests_and_handle_zero_length() {
        let (sg_proxy, sg_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut sg_ep = TestEndpoint::new(sg_stream);
        let counter = zx::Counter::create();
        counter.add(2).expect("seed counter");
        let (_, rx_pool_res) =
            futures::join!(sg_ep.handle_init(), RxSlotPool::new(&sg_proxy, Some(&counter)));
        let mut rx_pool = rx_pool_res.expect("SG RX pool init");
        assert_eq!(counter.read().expect("read counter"), 0);
        assert_eq!(rx_pool.slot_size(), BULK_RX_SG_SLOT_SIZE);
        assert_eq!(sg_ep.vmos.len(), BULK_PIPELINE_DEPTH);

        let req = rx_pool.take_request(3, 6, false);
        let req_buf_ptr = req.data.as_ref().expect("data").as_ptr();
        sg_ep.write_request_data(&req, &[10, 20, 30, 40, 50, 60]);
        // SAFETY: Slot 3 is not queued to hardware DMA or accessed concurrently in this test.
        unsafe {
            rx_pool.invalidate_and_flush(3, 0);
            rx_pool.invalidate_and_flush(3, 6);
            assert_eq!(rx_pool.slice(3, 4, 4), &[] as &[u8]);
            assert_eq!(rx_pool.slice(3, 2, 6), &[30, 40, 50, 60]);
        }
        rx_pool.return_request(3, req);
        let reused_req = rx_pool.take_request(3, 12, true);
        assert_eq!(reused_req.data.as_ref().expect("data").as_ptr(), req_buf_ptr);
        assert_eq!(reused_req.data.as_ref().expect("data")[0].size, Some(12));
        assert_eq!(reused_req.defer_completion, Some(true));

        let (sg_tx_proxy, sg_tx_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut sg_tx_ep = TestEndpoint::new(sg_tx_stream);
        let (_, sg_tx_pool_res) =
            futures::join!(sg_tx_ep.handle_init(), TxSlotPool::new(&sg_tx_proxy, None));
        let sg_tx_pool = sg_tx_pool_res.expect("SG TX pool init");
        assert_eq!(sg_tx_pool.slot_size(), BULK_TX_SG_SLOT_SIZE);
        assert_eq!(sg_tx_ep.vmos.len(), BULK_PIPELINE_DEPTH);

        let (non_sg_proxy, non_sg_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut non_sg_ep = TestEndpoint::new(non_sg_stream);
        non_sg_ep.supports_scatter_gather = false;
        let (_, tx_pool_res) =
            futures::join!(non_sg_ep.handle_init(), TxSlotPool::new(&non_sg_proxy, None));
        let mut tx_pool = tx_pool_res.expect("non-SG TX pool init");
        assert_eq!(tx_pool.slot_size(), BULK_NON_SG_SLOT_SIZE);
        assert_eq!(non_sg_ep.vmos.len(), BULK_PIPELINE_DEPTH);

        // SAFETY: Slot 5 is exclusively owned by this test with no active DMA or overlapping slice.
        unsafe {
            tx_pool.write_and_flush(5, &[]);
            tx_pool.write_and_flush(5, &[7, 8, 9]);
        }
        let tx_req = tx_pool.take_request(5, 3, true);
        assert_eq!(non_sg_ep.read_request_data(&tx_req), vec![7, 8, 9]);
        tx_pool.return_request(5, tx_req);
    }

    #[fuchsia::test]
    async fn test_probe_slot_size_fallbacks_and_transport_error() {
        // GetInfo returning Err(NOT_SUPPORTED) falls back quietly to BULK_NON_SG_SLOT_SIZE.
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let server_fut = async move {
            match stream.next().await.expect("GetInfo").expect("fidl") {
                fendpoint::EndpointRequest::GetInfo { responder } => {
                    responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw())).expect("reply");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
        };
        let ((), res) =
            futures::join!(server_fut, probe_slot_size(&proxy, None, BULK_RX_SG_SLOT_SIZE));
        assert_eq!(res, Ok(BULK_NON_SG_SLOT_SIZE));

        // Non-bulk EndpointInfo falls back quietly to BULK_NON_SG_SLOT_SIZE.
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let server_fut = async move {
            match stream.next().await.expect("GetInfo").expect("fidl") {
                fendpoint::EndpointRequest::GetInfo { responder } => {
                    responder
                        .send(Ok(&fendpoint::EndpointInfo::Interrupt(
                            fendpoint::InterruptEndpointInfo::default(),
                        )))
                        .expect("reply");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
        };
        let ((), res) =
            futures::join!(server_fut, probe_slot_size(&proxy, None, BULK_TX_SG_SLOT_SIZE));
        assert_eq!(res, Ok(BULK_NON_SG_SLOT_SIZE));

        // Closed endpoint proxy fails early without proceeding to RegisterVmos.
        let (proxy, server_end) = fidl::endpoints::create_proxy::<fendpoint::EndpointMarker>();
        drop(server_end);
        assert_eq!(RxSlotPool::new(&proxy, None).await.err(), Some(zx::Status::PEER_CLOSED));
    }

    #[fuchsia::test]
    async fn test_slot_pool_register_vmos_empty_and_peer_closed() {
        // Empty RegisterVmos reply returns NO_RESOURCES without calling UnregisterVmos.
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let server_fut = async move {
            match stream.next().await.expect("GetInfo").expect("fidl") {
                fendpoint::EndpointRequest::GetInfo { responder } => {
                    responder
                        .send(Ok(&fendpoint::EndpointInfo::Bulk(fendpoint::BulkEndpointInfo {
                            supports_scatter_gather: Some(true),
                            ..Default::default()
                        })))
                        .expect("reply GetInfo");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
            match stream.next().await.expect("RegisterVmos").expect("fidl") {
                fendpoint::EndpointRequest::RegisterVmos { responder, .. } => {
                    responder.send(vec![]).expect("reply empty RegisterVmos");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
            assert!(stream.next().await.is_none());
        };
        let client_fut = async move { RxSlotPool::new(&proxy, None).await };
        let ((), res) = futures::join!(server_fut, client_fut);
        assert_eq!(res.err(), Some(zx::Status::NO_RESOURCES));

        // Peer-closed during RegisterVmos returns PEER_CLOSED.
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let server_fut = async move {
            match stream.next().await.expect("GetInfo").expect("fidl") {
                fendpoint::EndpointRequest::GetInfo { responder } => {
                    responder
                        .send(Ok(&fendpoint::EndpointInfo::Bulk(fendpoint::BulkEndpointInfo {
                            supports_scatter_gather: Some(true),
                            ..Default::default()
                        })))
                        .expect("reply GetInfo");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
            let _req = stream.next().await;
            drop(stream);
        };
        let ((), res) = futures::join!(server_fut, RxSlotPool::new(&proxy, None));
        assert_eq!(res.err(), Some(zx::Status::PEER_CLOSED));
    }

    #[fuchsia::test]
    async fn test_slot_pool_partial_init_failure_unregisters_and_updates_counter() {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let slot0_vmo = zx::Vmo::create(BULK_RX_SG_SLOT_SIZE as u64).expect("vmo");
        let slot0_vmo_for_server =
            slot0_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo");
        let counter = zx::Counter::create();
        counter.add(3).expect("seed counter");
        let server_fut = async move {
            match stream.next().await.expect("GetInfo").expect("fidl") {
                fendpoint::EndpointRequest::GetInfo { responder } => {
                    responder
                        .send(Ok(&fendpoint::EndpointInfo::Bulk(fendpoint::BulkEndpointInfo {
                            supports_scatter_gather: Some(true),
                            ..Default::default()
                        })))
                        .expect("reply GetInfo");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
            match stream.next().await.expect("RegisterVmos").expect("fidl") {
                fendpoint::EndpointRequest::RegisterVmos { responder, .. } => {
                    responder
                        .send(vec![fendpoint::VmoHandle {
                            id: Some(0),
                            vmo: Some(slot0_vmo_for_server),
                            ..Default::default()
                        }])
                        .expect("reply partial RegisterVmos");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
            match stream.next().await.expect("UnregisterVmos").expect("fidl") {
                fendpoint::EndpointRequest::UnregisterVmos { vmo_ids, responder } => {
                    assert_eq!(vmo_ids, vec![0]);
                    responder.send(&[], &[]).expect("reply UnregisterVmos");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
        };

        let ((), res) = futures::join!(server_fut, RxSlotPool::new(&proxy, Some(&counter)));
        assert_eq!(res.err(), Some(zx::Status::NO_RESOURCES));
        assert_eq!(counter.read().expect("read counter"), 0);
        assert_eq!(slot0_vmo.info().expect("vmo info").num_mappings, 0);
    }

    async fn assert_rejected_register_vmos_response(
        handles: Vec<fendpoint::VmoHandle>,
        expected_unregistered: Vec<u64>,
        expected_status: zx::Status,
    ) {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let server_fut = async move {
            match stream.next().await.expect("GetInfo").expect("fidl") {
                fendpoint::EndpointRequest::GetInfo { responder } => {
                    responder
                        .send(Ok(&fendpoint::EndpointInfo::Bulk(fendpoint::BulkEndpointInfo {
                            supports_scatter_gather: Some(true),
                            ..Default::default()
                        })))
                        .expect("reply GetInfo");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
            match stream.next().await.expect("RegisterVmos").expect("fidl") {
                fendpoint::EndpointRequest::RegisterVmos { responder, .. } => {
                    responder.send(handles).expect("reply RegisterVmos");
                }
                other => panic!("Unexpected request: {other:?}"),
            }
            if !expected_unregistered.is_empty() {
                match stream.next().await.expect("UnregisterVmos").expect("fidl") {
                    fendpoint::EndpointRequest::UnregisterVmos { vmo_ids, responder } => {
                        assert_eq!(vmo_ids, expected_unregistered);
                        responder.send(&[], &[]).expect("reply UnregisterVmos");
                    }
                    other => panic!("Unexpected request: {other:?}"),
                }
            }
        };
        let ((), res) = futures::join!(server_fut, RxSlotPool::new(&proxy, None));
        assert_eq!(res.err(), Some(expected_status));
    }

    #[fuchsia::test]
    async fn test_slot_pool_rejects_malformed_register_vmos_responses_and_dedups_rollback() {
        // Missing id.
        let vmo = zx::Vmo::create(BULK_RX_SG_SLOT_SIZE as u64).expect("vmo");
        assert_rejected_register_vmos_response(
            vec![fendpoint::VmoHandle { id: None, vmo: Some(vmo), ..Default::default() }],
            vec![],
            zx::Status::INVALID_ARGS,
        )
        .await;

        // Missing vmo handle.
        assert_rejected_register_vmos_response(
            vec![fendpoint::VmoHandle { id: Some(0), vmo: None, ..Default::default() }],
            vec![0],
            zx::Status::INVALID_ARGS,
        )
        .await;

        // Out-of-range id.
        let vmo = zx::Vmo::create(BULK_RX_SG_SLOT_SIZE as u64).expect("vmo");
        assert_rejected_register_vmos_response(
            vec![fendpoint::VmoHandle {
                id: Some(BULK_PIPELINE_DEPTH as u64),
                vmo: Some(vmo),
                ..Default::default()
            }],
            vec![BULK_PIPELINE_DEPTH as u64],
            zx::Status::OUT_OF_RANGE,
        )
        .await;

        // Duplicate id: rollback must deduplicate registered_ids.
        let vmo_a = zx::Vmo::create(BULK_RX_SG_SLOT_SIZE as u64).expect("vmo a");
        let vmo_b = zx::Vmo::create(BULK_RX_SG_SLOT_SIZE as u64).expect("vmo b");
        assert_rejected_register_vmos_response(
            vec![
                fendpoint::VmoHandle { id: Some(0), vmo: Some(vmo_a), ..Default::default() },
                fendpoint::VmoHandle { id: Some(0), vmo: Some(vmo_b), ..Default::default() },
            ],
            vec![0],
            zx::Status::ALREADY_EXISTS,
        )
        .await;
    }

    async fn assert_invalid_slot1_vmo_rejected(slot1_vmo: zx::Vmo, expected_status: zx::Status) {
        let (mut originals, mut handles) = make_valid_registered_handles(BULK_RX_SG_SLOT_SIZE);
        let slot1_dup =
            slot1_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate slot1 vmo");
        originals[1] = slot1_vmo;
        handles[1].vmo = Some(slot1_dup);

        let expected_ids: Vec<u64> = (0..BULK_PIPELINE_DEPTH as u64).collect();
        assert_rejected_register_vmos_response(handles, expected_ids, expected_status).await;
        for vmo in &originals {
            assert_eq!(vmo.info().expect("vmo info").num_mappings, 0);
        }
    }

    #[fuchsia::test]
    async fn test_slot_pool_rejects_undersized_resizable_uncached_and_duplicate_koid_vmos() {
        let undersized = zx::Vmo::create(zx::system_get_page_size() as u64).expect("small vmo");
        assert_invalid_slot1_vmo_rejected(undersized, zx::Status::OUT_OF_RANGE).await;

        let resizable =
            zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, BULK_RX_SG_SLOT_SIZE as u64)
                .expect("resizable vmo");
        assert_invalid_slot1_vmo_rejected(resizable, zx::Status::NOT_SUPPORTED).await;

        let uncached = zx::Vmo::create(BULK_RX_SG_SLOT_SIZE as u64).expect("uncached vmo");
        uncached.set_cache_policy(zx::CachePolicy::UnCached).expect("set uncached");
        assert_invalid_slot1_vmo_rejected(uncached, zx::Status::NOT_SUPPORTED).await;

        // Duplicate koid across slot 0 and slot 1 must be rejected with ALREADY_EXISTS.
        let (originals, mut handles) = make_valid_registered_handles(BULK_RX_SG_SLOT_SIZE);
        handles[1].vmo =
            Some(originals[0].duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup slot0"));
        let expected_ids: Vec<u64> = (0..BULK_PIPELINE_DEPTH as u64).collect();
        assert_rejected_register_vmos_response(handles, expected_ids, zx::Status::ALREADY_EXISTS)
            .await;
        for vmo in &originals {
            assert_eq!(vmo.info().expect("vmo info").num_mappings, 0);
        }
    }

    #[fuchsia::test]
    fn test_completion_slot_id_bounds_and_missing_fields() {
        let make_completion = |request: Option<frequest::Request>| fendpoint::Completion {
            request,
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(0),
            ..Default::default()
        };

        assert_eq!(
            completion_slot_id(&make_completion(Some(make_slot_request(0, 4, false)))),
            Some(0)
        );
        assert_eq!(
            completion_slot_id(&make_completion(Some(make_slot_request(
                BULK_PIPELINE_DEPTH - 1,
                4,
                false
            )))),
            Some(BULK_PIPELINE_DEPTH - 1)
        );
        assert_eq!(
            completion_slot_id(&make_completion(Some(make_slot_request(
                BULK_PIPELINE_DEPTH,
                4,
                false
            )))),
            None
        );
        assert_eq!(completion_slot_id(&make_completion(None)), None);
        assert_eq!(completion_slot_id(&make_completion(Some(frequest::Request::default()))), None);
        assert_eq!(
            completion_slot_id(&make_completion(Some(frequest::Request {
                data: Some(vec![]),
                ..Default::default()
            }))),
            None
        );
        assert_eq!(
            completion_slot_id(&make_completion(Some(frequest::Request {
                data: Some(vec![frequest::BufferRegion { vmo_id: None, ..Default::default() }]),
                ..Default::default()
            }))),
            None
        );
        assert_eq!(
            completion_slot_id(&make_completion(Some(frequest::Request {
                data: Some(vec![frequest::BufferRegion {
                    vmo_id: Some(u64::MAX),
                    ..Default::default()
                }]),
                ..Default::default()
            }))),
            None
        );
    }
}
