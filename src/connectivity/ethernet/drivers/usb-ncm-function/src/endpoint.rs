// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pre-registered USB Endpoint FIDL VMO pools, DMA cache maintenance, configuration, and
//! cancellation helpers.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::num::NonZeroUsize;
use std::slice;

use fidl_fuchsia_hardware_usb_endpoint as fusb_endpoint;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fidl_fuchsia_hardware_usb_request as fusb_request;
use fuchsia_runtime::vmar_root_self;
use futures::channel::oneshot;
use log::{error, warn};
use usb::{EndpointAddress, VmoId};

/// Upper bound for waiting on canceled endpoint transfers to emit completions.
///
/// Conforming endpoint servers deliver canceled completions promptly on `CancelAll`, whereas
/// controllers such as `dwc2` may quarantine an unhalted active transfer without emitting a
/// completion while keeping the endpoint channel open. Bounding the wait avoids wedging
/// reconfiguration or driver stop while quarantining uncompleted VMO IDs so hardware cannot race
/// CPU reuse and subsequent transitions do not stall again.
pub(crate) const CANCEL_IDLE_WAIT_TIMEOUT: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(5);

pub(crate) fn vmo_slot_index(id: VmoId) -> Option<usize> {
    usize::try_from(id.get().checked_sub(1)?).ok()
}

/// Validates that `RegisterVmos` returned `count` handles with distinct sequential IDs in
/// `1..=count` and VMOs of at least `buf_size` bytes, mapping each VMO as a [`DmaBuffer`] and
/// building the indexed slot table and free queue in a single pass.
fn build_pool_slots(
    registered: Vec<fusb_endpoint::VmoHandle>,
    ep_addr: EndpointAddress,
    count: NonZeroUsize,
    buf_size: NonZeroUsize,
) -> Result<(Vec<PoolSlot>, VecDeque<VmoId>), zx::Status> {
    let count = count.get();
    if registered.len() != count {
        warn!("Endpoint {ep_addr} registered {} VMOs instead of {count}", registered.len());
        return Err(zx::Status::NO_RESOURCES);
    }

    let mut slots: Vec<Option<PoolSlot>> = (0..count).map(|_| None).collect();
    let mut free_ids = VecDeque::with_capacity(count);
    for handle in registered {
        let id = VmoId::new(handle.id.ok_or(zx::Status::INVALID_ARGS)?);
        let vmo = handle.vmo.ok_or(zx::Status::INVALID_ARGS)?;
        let Some(index) = vmo_slot_index(id).filter(|&i| i < count) else {
            warn!("Endpoint {ep_addr} returned out-of-range VMO id {id} (expected 1..={count})");
            return Err(zx::Status::INVALID_ARGS);
        };
        if slots[index].is_some() {
            warn!("Endpoint {ep_addr} returned duplicate VMO id {id}");
            return Err(zx::Status::INVALID_ARGS);
        }
        if usize::try_from(vmo.get_size()?).expect("Fuchsia is 64-bit") < buf_size.get() {
            return Err(zx::Status::OUT_OF_RANGE);
        }
        let buf = DmaBuffer::map(vmo, buf_size)?;
        slots[index] = Some(PoolSlot { buf, state: SlotState::Free });
        free_ids.push_back(id);
    }
    let slots = slots
        .into_iter()
        .map(|slot| slot.expect("count distinct IDs in 1..=count populate every slot"))
        .collect();
    Ok((slots, free_ids))
}

/// Unregisters `vmo_ids` from `ep`, logging unexpected FIDL or per-VMO failures and ignoring
/// closed endpoint channels.
pub(crate) async fn unregister_vmo_ids(
    ep: &fusb_endpoint::EndpointProxy,
    ep_addr: EndpointAddress,
    vmo_ids: &[u64],
) {
    if vmo_ids.is_empty() {
        return;
    }
    match ep.unregister_vmos(vmo_ids).await {
        Ok((failed_vmo_ids, errors)) => {
            if !failed_vmo_ids.is_empty() {
                let statuses: Vec<zx::Status> =
                    errors.into_iter().map(zx::Status::err_from_raw).collect();
                warn!(
                    "Endpoint {ep_addr} failed to unregister VMOs {failed_vmo_ids:?}: {statuses:?}"
                );
            }
        }
        Err(err) if err.is_closed() => {}
        Err(err) => {
            warn!("FIDL error calling unregister_vmos on ep {ep_addr}: {err:?}");
        }
    }
}

/// Builds a single-region `fuchsia.hardware.usb.request/Request` targeting `vmo_id` at offset 0.
fn make_vmo_request(
    info: fusb_request::RequestInfo,
    vmo_id: VmoId,
    size: u64,
    short: Option<bool>,
) -> fusb_request::Request {
    fusb_request::Request {
        information: Some(info),
        data: Some(vec![fusb_request::BufferRegion {
            vmo_id: Some(vmo_id.get()),
            offset: Some(0),
            size: Some(size),
            __source_breaking: fidl::marker::SourceBreaking,
        }]),
        defer_completion: Some(false),
        short,
        __source_breaking: fidl::marker::SourceBreaking,
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
)]
fn make_bulk_request(vmo_id: VmoId, size: u64, short: Option<bool>) -> fusb_request::Request {
    make_vmo_request(
        fusb_request::RequestInfo::Bulk(fusb_request::BulkRequestInfo {
            __source_breaking: fidl::marker::SourceBreaking,
        }),
        vmo_id,
        size,
        short,
    )
}

/// Returns the registered [`VmoId`] of the first buffer region in `req`, if present.
pub(crate) fn request_vmo_id(req: &fusb_request::Request) -> Option<VmoId> {
    req.data.as_ref()?.first()?.vmo_id.map(VmoId::new)
}

/// Returns the registered [`VmoId`] of the first buffer region in `completion`'s request, if present.
pub(crate) fn completion_vmo_id(completion: &fusb_endpoint::Completion) -> Option<VmoId> {
    request_vmo_id(completion.request.as_ref()?)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum SlotState {
    Free,
    InFlight,
    /// Completed by the USB controller and held briefly by the CPU while reading OUT transfer
    /// bytes before re-queuing or releasing to `Free`.
    Completed,
    /// Canceled transfer whose completion did not arrive before timeout or after a `CancelAll`
    /// failure. Kept out of `free_ids` (and pinned on the controller) so CPU access cannot race
    /// active DMA, while excluded from `in_flight_count` so later transitions do not stall again.
    /// A late completion safely reclaims the slot back to `Free`.
    Quarantined,
}

struct PoolSlot {
    buf: DmaBuffer,
    state: SlotState,
}

/// Failure modes when preparing an Interrupt IN request from [`IntInEndpoint`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum MakeRequestError {
    /// Endpoint has been closed; no further requests can be allocated.
    Closed,
    /// All VMO slots are currently in flight or quarantined; caller may defer until a completion
    /// frees a slot.
    PoolExhausted,
    /// Cleaning CPU caches for the mapped DMA buffer failed.
    CacheClean(zx::Status),
}

/// Why in-flight transfers on an [`EndpointPool`] were quarantined.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum QuarantineReason {
    /// `Endpoint::CancelAll` failed or returned a non-close FIDL error.
    CancelAllFailed,
    /// Canceled transfers did not complete before [`CANCEL_IDLE_WAIT_TIMEOUT`].
    CancelIdleTimeout,
}

/// What an `OnCompletion` entry matched in an endpoint's VMO pool.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum CompletionKind {
    /// A transfer that was in flight.
    InFlight,
    /// A transfer quarantined after an earlier `CancelAll` failed or timed out. Its slot is free
    /// again, but its status describes that earlier teardown, not the endpoint's current state.
    Late,
    /// No outstanding transfer: the pool is closed, the VMO ID is unknown, or the slot was
    /// already free or completed.
    Unmatched,
}

/// Failure modes when preparing a Bulk IN request from [`BulkInEndpoint`].
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum BulkInRequestError {
    /// Endpoint has been closed; no further requests can be allocated.
    Closed,
    /// All VMO slots are currently in flight or quarantined; caller may wait for a completion.
    PoolExhausted,
    /// Cleaning CPU caches for the mapped DMA buffer failed.
    CacheClean(zx::Status),
}

enum CompleteDisposition {
    Release,
    Hold,
}

enum AcquireError<E> {
    Closed,
    PoolExhausted,
    Fill(E),
}

struct OpenPool {
    /// Indexed by `vmo_id.get() - 1` (since `register` requests IDs `1..=pool_size`).
    slots: Vec<PoolSlot>,
    free_ids: VecDeque<VmoId>,
    in_flight_count: usize,
    idle_waiter: Option<oneshot::Sender<()>>,
}

impl OpenPool {
    fn slot_mut(&mut self, id: VmoId) -> Option<&mut PoolSlot> {
        vmo_slot_index(id).and_then(|i| self.slots.get_mut(i))
    }

    fn notify_idle(&mut self) {
        if let Some(tx) = self.idle_waiter.take() {
            // Receiver may have been dropped if a waiter was canceled.
            let _: Result<(), ()> = tx.send(());
        }
    }

    fn decrement_in_flight(&mut self) {
        self.in_flight_count = self
            .in_flight_count
            .checked_sub(1)
            .expect("in_flight_count must cover every InFlight slot");
        if self.in_flight_count == 0 {
            self.notify_idle();
        }
    }
}

/// One-way open-to-closed state machine for [`EndpointPool`].
///
/// Transitioning to `Closed` drops `free_ids`, `in_flight_count`, and any idle waiter by
/// construction while retaining any still-in-flight or quarantined buffers so hardware DMA cannot
/// race handle drop or VMAR unmapping.
enum PoolState {
    Open(OpenPool),
    Closed { _retained_bufs: Vec<DmaBuffer> },
}

/// Manages a fixed pool of pre-registered endpoint DMA VMOs, tracking `Free`/`InFlight`/`Completed`
/// ownership so Rust never accesses memory owned by the USB controller and waking the idle waiter
/// when all in-flight transfers complete.
///
/// Only lifecycle inspection and close/quarantine methods are exposed outside this module; slot
/// acquisition, completion, and buffer access stay encapsulated in the direction-specific endpoint
/// wrappers.
pub(crate) struct EndpointPool {
    ep_addr: EndpointAddress,
    state: PoolState,
    buf_size: NonZeroUsize,
}

impl EndpointPool {
    /// Registers `pool_size` server-allocated VMOs of at least `buf_size` bytes on `ep`, validates
    /// and maps each VMO as a [`DmaBuffer`], and unregisters any returned IDs on failure.
    async fn register(
        ep: &fusb_endpoint::EndpointProxy,
        ep_addr: EndpointAddress,
        pool_size: NonZeroUsize,
        buf_size: NonZeroUsize,
    ) -> Result<Self, zx::Status> {
        let buf_size_u64 = u64::try_from(buf_size.get()).expect("Fuchsia is 64-bit");
        let vmo_infos = (1..=pool_size.get())
            .map(|id| fusb_endpoint::VmoInfo {
                id: Some(u64::try_from(id).expect("Fuchsia is 64-bit")),
                size: Some(buf_size_u64),
                vmo: None,
                __source_breaking: fidl::marker::SourceBreaking,
            })
            .collect();

        let registered = ep.register_vmos(vmo_infos).await.map_err(|err| {
            warn!("Failed to call register_vmos on ep {ep_addr}: {err:?}");
            zx::Status::INTERNAL
        })?;

        let cleanup_ids: Vec<u64> = registered.iter().filter_map(|h| h.id).collect();
        let (slots, free_ids) = match build_pool_slots(registered, ep_addr, pool_size, buf_size) {
            Ok(pool) => pool,
            Err(status) => {
                unregister_vmo_ids(ep, ep_addr, &cleanup_ids).await;
                return Err(status);
            }
        };
        Ok(Self {
            ep_addr,
            state: PoolState::Open(OpenPool {
                slots,
                free_ids,
                in_flight_count: 0,
                idle_waiter: None,
            }),
            buf_size,
        })
    }

    fn buf_size(&self) -> NonZeroUsize {
        self.buf_size
    }

    /// Returns `true` once the endpoint pool has transitioned to the closed state.
    pub(crate) fn is_closed(&self) -> bool {
        matches!(self.state, PoolState::Closed { .. })
    }

    /// Returns the number of requests currently tracked as in flight.
    pub(crate) fn in_flight_count(&self) -> usize {
        match &self.state {
            PoolState::Open(pool) => pool.in_flight_count,
            PoolState::Closed { .. } => 0,
        }
    }

    /// Returns the number of currently free VMO slots (0 when closed).
    #[cfg(test)]
    pub(crate) fn free_len(&self) -> usize {
        match &self.state {
            PoolState::Open(pool) => pool.free_ids.len(),
            PoolState::Closed { .. } => 0,
        }
    }

    fn acquire_with<T, E>(
        &mut self,
        fill: impl FnOnce(VmoId, &mut DmaBuffer) -> Result<T, E>,
    ) -> Result<(VmoId, T), AcquireError<E>> {
        let pool = match &mut self.state {
            PoolState::Open(pool) => pool,
            PoolState::Closed { .. } => return Err(AcquireError::Closed),
        };
        let Some(vmo_id) = pool.free_ids.pop_front() else {
            return Err(AcquireError::PoolExhausted);
        };
        let slot = pool.slot_mut(vmo_id).expect("free_ids only contains registered VMO IDs");
        assert_eq!(slot.state, SlotState::Free, "free_ids contained non-free VMO {vmo_id}");
        match fill(vmo_id, &mut slot.buf) {
            Ok(meta) => {
                slot.state = SlotState::InFlight;
                pool.in_flight_count += 1;
                Ok((vmo_id, meta))
            }
            Err(err) => {
                pool.free_ids.push_front(vmo_id);
                Err(AcquireError::Fill(err))
            }
        }
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
    )]
    fn pop_free_for_in_flight(&mut self) -> Option<VmoId> {
        self.acquire_with(|_, _| Ok::<(), Infallible>(())).ok().map(|(id, ())| id)
    }

    fn complete(&mut self, vmo_id: VmoId, disposition: CompleteDisposition) -> CompletionKind {
        let PoolState::Open(pool) = &mut self.state else {
            return CompletionKind::Unmatched;
        };
        let Some(slot) = pool.slot_mut(vmo_id) else {
            error!("Endpoint {} completion referenced unknown VMO id {vmo_id}", self.ep_addr);
            return CompletionKind::Unmatched;
        };
        match slot.state {
            SlotState::InFlight => {
                match disposition {
                    CompleteDisposition::Release => {
                        slot.state = SlotState::Free;
                        pool.free_ids.push_back(vmo_id);
                    }
                    CompleteDisposition::Hold => slot.state = SlotState::Completed,
                }
                pool.decrement_in_flight();
                CompletionKind::InFlight
            }
            SlotState::Quarantined => {
                // Reclaim late completions of canceled/timed-out transfers directly to `Free`
                // rather than holding stale RX bytes from an earlier teardown.
                slot.state = SlotState::Free;
                pool.free_ids.push_back(vmo_id);
                CompletionKind::Late
            }
            SlotState::Free | SlotState::Completed => {
                error!(
                    "Endpoint {} completion referenced non-in-flight VMO id {vmo_id} (state={:?})",
                    self.ep_addr, slot.state
                );
                CompletionKind::Unmatched
            }
        }
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
    )]
    fn get_completed(&self, vmo_id: VmoId) -> Result<&DmaBuffer, zx::Status> {
        let PoolState::Open(pool) = &self.state else {
            return Err(zx::Status::BAD_STATE);
        };
        let slot =
            vmo_slot_index(vmo_id).and_then(|i| pool.slots.get(i)).ok_or(zx::Status::NOT_FOUND)?;
        if slot.state != SlotState::Completed {
            return Err(zx::Status::BAD_STATE);
        }
        Ok(&slot.buf)
    }

    /// Returns a `Completed` slot to `Free`, or rolls back an `InFlight` slot if `QueueRequests`
    /// failed before submission. Closed pools quarantine `InFlight` slots.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
    )]
    fn release(&mut self, vmo_id: VmoId) {
        let PoolState::Open(pool) = &mut self.state else {
            return;
        };
        let Some(slot) = pool.slot_mut(vmo_id) else {
            error!("Endpoint {} release referenced unknown VMO id {vmo_id}", self.ep_addr);
            return;
        };
        match slot.state {
            SlotState::InFlight => {
                slot.state = SlotState::Free;
                pool.free_ids.push_back(vmo_id);
                pool.decrement_in_flight();
            }
            SlotState::Completed => {
                slot.state = SlotState::Free;
                pool.free_ids.push_back(vmo_id);
            }
            SlotState::Free | SlotState::Quarantined => {}
        }
    }

    /// Returns a receiver that fires once all currently in-flight transfers complete, or `None` if
    /// no transfers are in flight. Supports at most one active waiter at a time (a previously
    /// dropped receiver is replaced).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
    )]
    pub(crate) fn prepare_wait_idle(&mut self) -> Option<oneshot::Receiver<()>> {
        let PoolState::Open(pool) = &mut self.state else {
            return None;
        };
        if pool.in_flight_count == 0 {
            return None;
        }
        debug_assert!(
            pool.idle_waiter.as_ref().is_none_or(oneshot::Sender::is_canceled),
            "at most one active idle waiter is expected per endpoint pool",
        );
        let (tx, rx) = oneshot::channel();
        pool.idle_waiter = Some(tx);
        Some(rx)
    }

    /// Moves every currently in-flight slot to `SlotState::Quarantined`, resets `in_flight_count`
    /// to zero, wakes any idle waiter, and logs a warning if any slots were quarantined.
    pub(crate) fn quarantine_in_flight(&mut self, reason: QuarantineReason) {
        let PoolState::Open(pool) = &mut self.state else {
            return;
        };
        let mut quarantined = 0;
        for slot in &mut pool.slots {
            if slot.state == SlotState::InFlight {
                slot.state = SlotState::Quarantined;
                quarantined += 1;
            }
        }
        pool.in_flight_count = 0;
        pool.notify_idle();
        if quarantined > 0 {
            warn!("Endpoint {} quarantining {quarantined} transfer(s): {reason:?}", self.ep_addr);
        }
    }

    /// Closes the pool, drops idle (`Free` / `Completed`) slots, wakes any idle waiter, and returns
    /// their VMO IDs for `UnregisterVmos`, leaving any `InFlight` or `Quarantined` slots retained
    /// so hardware DMA cannot race unmapping or unpinning.
    pub(crate) fn take_idle_vmo_ids_and_close(&mut self) -> Vec<u64> {
        let PoolState::Open(pool) = &mut self.state else {
            return Vec::new();
        };
        pool.notify_idle();
        let slots = std::mem::take(&mut pool.slots);
        let mut idle_ids = Vec::with_capacity(pool.free_ids.len());
        let mut retained_bufs = Vec::new();
        for (index, slot) in slots.into_iter().enumerate() {
            let id = u64::try_from(index + 1).expect("registered VMO id fits in u64");
            match slot.state {
                SlotState::Free | SlotState::Completed => idle_ids.push(id),
                SlotState::InFlight | SlotState::Quarantined => retained_bufs.push(slot.buf),
            }
        }
        self.state = PoolState::Closed { _retained_bufs: retained_bufs };
        idle_ids
    }

    /// Closes the pool and unregisters all idle VMOs from `ep`.
    pub(crate) async fn unregister_free(&mut self, ep: &fusb_endpoint::EndpointProxy) {
        let ids = self.take_idle_vmo_ids_and_close();
        unregister_vmo_ids(ep, self.ep_addr, &ids).await;
    }

    /// Marks the endpoint channel closed, waking any idle waiter and retaining any still-in-flight
    /// or quarantined buffers so Rust never accesses memory that may still be under controller DMA.
    pub(crate) fn mark_closed(&mut self) {
        let _idle_ids: Vec<u64> = self.take_idle_vmo_ids_and_close();
    }
}

/// Manages pre-registered, VMAR-mapped DMA VMOs for a USB Interrupt IN notification endpoint.
pub(crate) struct IntInEndpoint {
    pool: EndpointPool,
}

impl IntInEndpoint {
    /// Registers and maps `pool_size` server-allocated VMOs of at least `buf_size` bytes on
    /// Interrupt IN endpoint `ep`. Unregisters any returned IDs if validation fails.
    pub(crate) async fn register(
        ep: &fusb_endpoint::EndpointProxy,
        ep_addr: EndpointAddress,
        pool_size: NonZeroUsize,
        buf_size: NonZeroUsize,
    ) -> Result<Self, zx::Status> {
        let pool = EndpointPool::register(ep, ep_addr, pool_size, buf_size).await?;
        Ok(Self { pool })
    }

    /// Returns `true` once the endpoint pool has transitioned to the closed state.
    pub(crate) fn is_closed(&self) -> bool {
        self.pool.is_closed()
    }

    /// Returns the number of Interrupt IN requests currently tracked as in flight.
    pub(crate) fn in_flight_count(&self) -> usize {
        self.pool.in_flight_count()
    }

    /// Acquires a free VMO slot, copies `data` into it with cache cleaning, and returns the
    /// prepared Interrupt IN request.
    ///
    /// # Panics
    ///
    /// Panics if `data.len()` exceeds the endpoint's configured `buf_size`.
    pub(crate) fn make_request(
        &mut self,
        data: &[u8],
    ) -> Result<fusb_request::Request, MakeRequestError> {
        let buf_size = self.pool.buf_size().get();
        assert!(
            data.len() <= buf_size,
            "Interrupt IN payload ({} bytes) exceeds buffer size ({buf_size})",
            data.len(),
        );
        let data_size = u64::try_from(data.len()).expect("buffer length fits in u64");
        match self.pool.acquire_with(|vmo_id, buf| {
            // SAFETY: `EndpointPool::acquire_with` only lends `SlotState::Free` buffers, so
            // neither hardware DMA nor the trusted parent endpoint server accesses this buffer.
            let (written, ()) = unsafe {
                buf.fill_and_clean(data.len(), |dst| {
                    dst.copy_from_slice(data);
                    (data.len(), ())
                })
            }
            .map_err(MakeRequestError::CacheClean)?;
            debug_assert_eq!(written, data.len());
            Ok(make_vmo_request(
                fusb_request::RequestInfo::Interrupt(fusb_request::InterruptRequestInfo {
                    __source_breaking: fidl::marker::SourceBreaking,
                }),
                vmo_id,
                data_size,
                Some(data.len() < buf_size),
            ))
        }) {
            Ok((_vmo_id, req)) => Ok(req),
            Err(AcquireError::Closed) => Err(MakeRequestError::Closed),
            Err(AcquireError::PoolExhausted) => Err(MakeRequestError::PoolExhausted),
            Err(AcquireError::Fill(err)) => Err(err),
        }
    }

    /// Marks `vmo_id` complete and returns it to the free pool (no-op if the pool is closed),
    /// reporting what the completion matched. Also reclaims a previously quarantined slot if a
    /// late completion arrives.
    pub(crate) fn complete(&mut self, vmo_id: VmoId) -> CompletionKind {
        self.pool.complete(vmo_id, CompleteDisposition::Release)
    }

    /// Moves every currently in-flight slot to `SlotState::Quarantined`, resets `in_flight_count`
    /// to zero, and logs a warning if any slots were quarantined.
    pub(crate) fn quarantine_in_flight(&mut self, reason: QuarantineReason) {
        self.pool.quarantine_in_flight(reason);
    }

    /// Closes the pool and unregisters all currently free VMOs from `ep`, leaving any in-flight or
    /// quarantined VMOs pinned on the controller so hardware DMA cannot race unpinning.
    pub(crate) async fn unregister_free(&mut self, ep: &fusb_endpoint::EndpointProxy) {
        self.pool.unregister_free(ep).await;
    }

    /// Marks the endpoint channel closed, dropping the free queue and retaining any still-in-flight
    /// or quarantined VMOs for DMA safety.
    pub(crate) fn mark_closed(&mut self) {
        self.pool.mark_closed();
    }
}

/// Opaque mapped DMA buffer for a VMO registered on a USB endpoint.
///
/// Maintained inside [`EndpointPool`] with all fields and methods private to this module so CPU
/// slices are only constructed when the owning slot is not in flight, with CPU cache coherency
/// maintained via `zx_cache_flush`.
struct DmaBuffer {
    addr: usize,
    size: NonZeroUsize,
    _vmo: zx::Vmo,
}

impl DmaBuffer {
    /// Maps `vmo` into the driver's root VMAR for `size` bytes and cleans/invalidates the newly
    /// mapped range before any DMA transfer.
    ///
    /// Callers (`EndpointPool::register`) must already validate `vmo.get_size() >= size`. The
    /// one-time clean-and-invalidate at registration avoids leaving dirty cache lines from initial
    /// kernel zero-fill that could later evict over controller-written RX bytes on non-coherent
    /// ARM64 systems, and is done unconditionally for all endpoints to keep registration uniform
    /// (runs once at driver start).
    fn map(vmo: zx::Vmo, size: NonZeroUsize) -> Result<Self, zx::Status> {
        if size.get() > isize::MAX as usize {
            return Err(zx::Status::OUT_OF_RANGE);
        }
        // Include `PERM_WRITE` even on Bulk OUT mappings because `zx_cache_flush` requires write
        // permission on RISC-V.
        let addr = vmar_root_self().map(
            0,
            &vmo,
            0,
            size.get(),
            zx::VmarFlags::PERM_READ
                | zx::VmarFlags::PERM_WRITE
                | zx::VmarFlags::REQUIRE_NON_RESIZABLE,
        )?;
        let buf = Self { addr, size, _vmo: vmo };
        // SAFETY: `buf.size` equals the full mapped range owned by `buf`, and no USB DMA request
        // has been queued on this VMO yet. Constructing `buf` first ensures `Drop` unmaps the VMAR
        // region if `zx_cache_flush` fails.
        unsafe { buf.flush_and_invalidate(buf.size.get()) }?;
        Ok(buf)
    }

    /// Cleans CPU data cache lines for `0..len` so prior CPU writes are visible to DMA.
    ///
    /// # Safety
    ///
    /// `len <= self.size`, and no USB DMA transfer may be in flight on this buffer.
    unsafe fn flush(&self, len: usize) -> Result<(), zx::Status> {
        // SAFETY: Caller upholds the `flush_cache_with_options` preconditions.
        unsafe { self.flush_cache_with_options(len, zx::sys::ZX_CACHE_FLUSH_DATA) }
    }

    /// Cleans and invalidates CPU data cache lines for `0..len` so subsequent CPU reads observe
    /// DMA writes and no dirty lines can evict over them.
    ///
    /// # Safety
    ///
    /// `len <= self.size`, and no USB DMA transfer may be in flight on this buffer.
    unsafe fn flush_and_invalidate(&self, len: usize) -> Result<(), zx::Status> {
        // SAFETY: Caller upholds the `flush_cache_with_options` preconditions.
        unsafe {
            self.flush_cache_with_options(
                len,
                zx::sys::ZX_CACHE_FLUSH_DATA | zx::sys::ZX_CACHE_FLUSH_INVALIDATE,
            )
        }
    }

    /// # Safety
    ///
    /// `len <= self.size`, and no USB DMA transfer may be in flight on this buffer.
    unsafe fn flush_cache_with_options(&self, len: usize, options: u32) -> Result<(), zx::Status> {
        assert!(len <= self.size.get());
        // SAFETY: `self.addr..self.addr + len` lies within the mapped range owned by `self` with
        // `PERM_READ | PERM_WRITE`, and the caller guarantees no concurrent DMA on this buffer.
        zx::Status::ok(unsafe { zx::sys::zx_cache_flush(self.addr as *const u8, len, options) })
    }

    /// # Safety
    ///
    /// Neither hardware DMA nor the trusted parent USB endpoint server may access this buffer for
    /// the duration of the call (guaranteed by `EndpointPool` only lending `SlotState::Free`
    /// slots).
    ///
    /// Direct raw slices are used instead of `mapped_vmo::Mapping` (`SharedBuffer`) or
    /// `zx::Vmo::write` syscalls because `Ntb16Builder` operates on a contiguous `&mut [u8]`
    /// without an intermediate copy, and unlike untrusted Netdevice client memory, the parent
    /// endpoint server is a trusted driver in the USB stack contracted not to touch idle VMOs.
    unsafe fn fill_and_clean<T>(
        &mut self,
        max_len: usize,
        fill: impl FnOnce(&mut [u8]) -> (usize, T),
    ) -> Result<(usize, T), zx::Status> {
        let capped_len = max_len.min(self.size.get());
        // SAFETY: `self.addr` is a non-null, non-resizable Zircon VMO mapping of `self.size`
        // (`<= isize::MAX`) initialized bytes mapped with `PERM_READ | PERM_WRITE`, `&mut self`
        // prevents concurrent driver access, and the caller guarantees no hardware DMA or parent
        // endpoint server CPU access is active on this buffer.
        let dst = unsafe { slice::from_raw_parts_mut(self.addr as *mut u8, capped_len) };
        let (written, meta) = fill(dst);
        assert!(
            written <= capped_len,
            "fill callback wrote {written} bytes into a {capped_len}-byte DMA slice"
        );
        // SAFETY: `written <= capped_len <= self.size`, and the caller guarantees no active DMA.
        unsafe { self.flush(written) }?;
        Ok((written, meta))
    }

    /// # Safety
    ///
    /// Neither hardware DMA nor the trusted parent USB endpoint server may write to this buffer
    /// for the lifetime of the returned slice (guaranteed by `EndpointPool` only lending
    /// `SlotState::Completed` slots).
    ///
    /// Direct raw slices are used instead of `mapped_vmo::Mapping` (`SharedBuffer`) or
    /// `zx::Vmo::read` syscalls because `parse_ntb16` borrows a contiguous `&[u8]` directly for
    /// zero-copy datagram iteration, relying on the trusted parent endpoint server contract.
    unsafe fn invalidate_and_read(&self, actual_len: usize) -> Result<&[u8], zx::Status> {
        if actual_len > self.size.get() {
            return Err(zx::Status::OUT_OF_RANGE);
        }
        // SAFETY: `actual_len <= self.size`, and the caller guarantees no active DMA writes.
        unsafe { self.flush_and_invalidate(actual_len) }?;
        // SAFETY: `self.addr` is a non-null, non-resizable Zircon VMO mapping of `self.size`
        // (`<= isize::MAX`) initialized bytes, cache lines for `actual_len <= self.size` have been
        // invalidated above, and the caller guarantees no concurrent DMA or parent endpoint server
        // CPU writes for the lifetime of `&self`.
        Ok(unsafe { slice::from_raw_parts(self.addr as *const u8, actual_len) })
    }
}

impl Drop for DmaBuffer {
    fn drop(&mut self) {
        // SAFETY: `self.addr` and `self.size` were mapped in `DmaBuffer::map` and no references
        // into the mapped slice can outlive `self`.
        if let Err(err) = unsafe { vmar_root_self().unmap(self.addr, self.size.get()) } {
            warn!("Failed to unmap USB DMA VMO: {err:?}");
        }
    }
}

/// Manages pre-registered, VMAR-mapped DMA VMOs for a USB Bulk IN endpoint.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
)]
pub(crate) struct BulkInEndpoint {
    pub(crate) pool: EndpointPool,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
)]
impl BulkInEndpoint {
    /// Registers and maps `pool_size` VMOs of `buf_size` bytes on Bulk IN endpoint `ep`.
    pub(crate) async fn register(
        ep: &fusb_endpoint::EndpointProxy,
        ep_addr: EndpointAddress,
        pool_size: NonZeroUsize,
        buf_size: NonZeroUsize,
    ) -> Result<Self, zx::Status> {
        let pool = EndpointPool::register(ep, ep_addr, pool_size, buf_size).await?;
        Ok(Self { pool })
    }

    /// Acquires a free VMO slot, invokes `fill` with a writable slice capped to
    /// `max_len.min(buf_size)`, cleans the written cache range, and builds a Bulk IN request.
    ///
    /// Sets `short = Some(written < max_len.min(buf_size))` so transfers shorter than the transfer
    /// ceiling are terminated with a ZLP when aligned to `wMaxPacketSize`.
    pub(crate) fn make_request_with<T>(
        &mut self,
        max_len: NonZeroUsize,
        fill: impl FnOnce(&mut [u8]) -> (usize, T),
    ) -> Result<(VmoId, fusb_request::Request, T), BulkInRequestError> {
        let capped_len = max_len.min(self.pool.buf_size()).get();
        match self.pool.acquire_with(|vmo_id, buf| {
            // SAFETY: `EndpointPool::acquire_with` only lends `SlotState::Free` buffers, so
            // neither hardware DMA nor the trusted parent endpoint server accesses this buffer.
            let (written, meta) = unsafe { buf.fill_and_clean(capped_len, fill) }
                .map_err(BulkInRequestError::CacheClean)?;
            let written_u64 = u64::try_from(written).expect("buffer length fits in u64");
            let req = make_bulk_request(vmo_id, written_u64, Some(written < capped_len));
            Ok((req, meta))
        }) {
            Ok((vmo_id, (req, meta))) => Ok((vmo_id, req, meta)),
            Err(AcquireError::Closed) => Err(BulkInRequestError::Closed),
            Err(AcquireError::PoolExhausted) => Err(BulkInRequestError::PoolExhausted),
            Err(AcquireError::Fill(err)) => Err(err),
        }
    }

    /// Marks `vmo_id` complete and returns it to the free pool (no-op if the pool is closed),
    /// reporting what the completion matched.
    pub(crate) fn complete(&mut self, vmo_id: VmoId) -> CompletionKind {
        self.pool.complete(vmo_id, CompleteDisposition::Release)
    }
}

/// Manages pre-registered, VMAR-mapped DMA VMOs for a USB Bulk OUT endpoint.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
)]
pub(crate) struct BulkOutEndpoint {
    pub(crate) pool: EndpointPool,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TODO(https://fxbug.dev/502205225): wired in datapath CL")
)]
impl BulkOutEndpoint {
    /// Registers and maps `pool_size` VMOs of `buf_size` bytes on Bulk OUT endpoint `ep`,
    /// initially cleaning and invalidating each VMO before any DMA transfer is queued.
    pub(crate) async fn register(
        ep: &fusb_endpoint::EndpointProxy,
        ep_addr: EndpointAddress,
        pool_size: NonZeroUsize,
        buf_size: NonZeroUsize,
    ) -> Result<Self, zx::Status> {
        let pool = EndpointPool::register(ep, ep_addr, pool_size, buf_size).await?;
        Ok(Self { pool })
    }

    fn capped_size_u64(&self, size: usize) -> u64 {
        u64::try_from(size.min(self.pool.buf_size().get())).expect("buffer length fits in u64")
    }

    /// Drains all free slots into in-flight Bulk OUT requests of up to `size` bytes each.
    pub(crate) fn drain_requests(&mut self, size: usize) -> Vec<fusb_request::Request> {
        let capped = self.capped_size_u64(size);
        let mut reqs = Vec::new();
        while let Some(vmo_id) = self.pool.pop_free_for_in_flight() {
            reqs.push(make_bulk_request(vmo_id, capped, None));
        }
        reqs
    }

    /// Transitions an in-flight `vmo_id` to `Completed` so the caller can inspect its payload
    /// via [`Self::read_completed`] before re-queuing or calling [`Self::release`],
    /// reporting what the completion matched. A late completion of a quarantined slot goes
    /// directly to `Free` instead.
    pub(crate) fn complete(&mut self, vmo_id: VmoId) -> CompletionKind {
        self.pool.complete(vmo_id, CompleteDisposition::Hold)
    }

    /// Invalidates CPU cache lines for `actual_len` bytes of a completed slot and returns the
    /// DMA-written payload slice.
    pub(crate) fn read_completed(
        &self,
        vmo_id: VmoId,
        actual_len: usize,
    ) -> Result<&[u8], zx::Status> {
        let buf = self.pool.get_completed(vmo_id)?;
        // SAFETY: `EndpointPool::get_completed` requires `SlotState::Completed` (rejecting
        // `SlotState::Free`, `SlotState::InFlight`, and `SlotState::Quarantined`), and `&self`
        // prevents concurrent re-queuing.
        unsafe { buf.invalidate_and_read(actual_len) }
    }

    /// Returns a completed (or failed-to-queue in-flight) slot to the free pool.
    pub(crate) fn release(&mut self, vmo_id: VmoId) {
        self.pool.release(vmo_id);
    }
}

/// Result of calling `Endpoint::CancelAll`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum CancelOutcome {
    /// Server acknowledged cancellation; queued transfers are expected to complete.
    Canceled,
    /// Server rejected cancellation or returned a non-close FIDL error; completions may not arrive
    /// for every in-flight transfer.
    Failed,
    /// Endpoint channel is closed; no further completions can ever arrive.
    Closed,
}

/// Cancels all in-flight requests on `ep`, logging unexpected failures and classifying the outcome.
pub(crate) async fn cancel_endpoint_all(
    ep: &fusb_endpoint::EndpointProxy,
    addr: EndpointAddress,
) -> CancelOutcome {
    match ep.cancel_all().await.map(|res| res.map_err(zx::Status::err_from_raw)) {
        Ok(Ok(())) => CancelOutcome::Canceled,
        Ok(Err(zx::Status::PEER_CLOSED | zx::Status::CANCELED | zx::Status::IO_NOT_PRESENT)) => {
            CancelOutcome::Failed
        }
        Ok(Err(status)) => {
            warn!("cancel_all({addr}) failed: {status:?}");
            CancelOutcome::Failed
        }
        Err(err) if err.is_closed() => CancelOutcome::Closed,
        Err(err) => {
            warn!("FIDL error canceling endpoint {addr}: {err:?}");
            CancelOutcome::Failed
        }
    }
}

/// Configures endpoint `addr` on `function`, logging failures.
pub(crate) async fn configure_endpoint(
    function: &fusb_function::UsbFunctionProxy,
    addr: EndpointAddress,
    cfg: &fusb_function::EndpointConfiguration,
) -> Result<(), zx::Status> {
    match function.configure_endpoint(addr.get(), cfg).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(raw)) => {
            let status = zx::Status::err_from_raw(raw);
            warn!("configure_endpoint({addr}) failed: {status:?}");
            Err(status)
        }
        Err(err) if err.is_closed() => Err(zx::Status::PEER_CLOSED),
        Err(err) => {
            warn!("FIDL error configuring endpoint {addr}: {err:?}");
            Err(zx::Status::INTERNAL)
        }
    }
}

/// Disables endpoint `addr` on `function`, treating expected disconnect statuses and closed
/// channels as `Ok(())` and logging unexpected failures.
pub(crate) async fn disable_endpoint(
    function: &fusb_function::UsbFunctionProxy,
    addr: EndpointAddress,
) -> Result<(), zx::Status> {
    match function
        .disable_endpoint(addr.get())
        .await
        .map(|res| res.map_err(zx::Status::err_from_raw))
    {
        Ok(Ok(()))
        | Ok(Err(zx::Status::PEER_CLOSED | zx::Status::CANCELED | zx::Status::IO_NOT_PRESENT)) => {
            Ok(())
        }
        Ok(Err(status)) => {
            warn!("disable_endpoint({addr}) failed: {status:?}");
            Err(status)
        }
        Err(err) if err.is_closed() => Ok(()),
        Err(err) => {
            warn!("FIDL error disabling endpoint {addr}: {err:?}");
            Err(zx::Status::INTERNAL)
        }
    }
}

/// Disables every endpoint in `addrs`, continuing past errors and returning the first unexpected
/// failure.
pub(crate) async fn disable_endpoints(
    function: &fusb_function::UsbFunctionProxy,
    addrs: impl IntoIterator<Item = EndpointAddress>,
) -> Result<(), zx::Status> {
    let mut first_err: Result<(), zx::Status> = Ok(());
    for addr in addrs {
        if let Err(status) = disable_endpoint(function, addr).await
            && first_err.is_ok()
        {
            first_err = Err(status);
        }
    }
    first_err
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use fidl::endpoints::create_proxy_and_stream;
    use fuchsia_async::{JoinHandle, Scope};
    use futures::TryStreamExt as _;
    use futures::channel::oneshot;
    use usb::EndpointNumber;

    use super::*;

    fn spawn_register_server(
        mut stream: fusb_endpoint::EndpointRequestStream,
        scope: &Scope,
        handler: impl FnOnce(Vec<fusb_endpoint::VmoInfo>) -> Vec<fusb_endpoint::VmoHandle>
        + Send
        + 'static,
    ) {
        let _: JoinHandle<()> = scope.spawn(async move {
            match stream.try_next().await.expect("Endpoint request stream") {
                Some(fusb_endpoint::EndpointRequest::RegisterVmos { vmo_ids, responder }) => {
                    let handles = handler(vmo_ids);
                    responder.send(handles).expect("send RegisterVmos response");
                }
                other => panic!("expected RegisterVmos request, got {other:?}"),
            }
            while let Some(req) = stream.try_next().await.expect("Endpoint cleanup stream") {
                match req {
                    fusb_endpoint::EndpointRequest::UnregisterVmos { responder, .. } => {
                        responder.send(&[], &[]).expect("send UnregisterVmos response");
                    }
                    other => panic!("unexpected Endpoint request after RegisterVmos: {other:?}"),
                }
            }
        });
    }

    // Arbitrary distinct endpoint addresses used by the endpoint-pool unit tests.
    const TEST_BULK_OUT_EP: EndpointAddress =
        EndpointAddress::new_out(EndpointNumber::new(2).unwrap());
    const TEST_BULK_IN_EP: EndpointAddress =
        EndpointAddress::new_in(EndpointNumber::new(3).unwrap());

    fn spawn_test_vmo_endpoint(
        scope: &Scope,
    ) -> (fusb_endpoint::EndpointProxy, oneshot::Receiver<HashMap<VmoId, zx::Vmo>>) {
        let (ep_proxy, mut ep_stream) = create_proxy_and_stream::<fusb_endpoint::EndpointMarker>();
        let (tx, rx) = oneshot::channel();
        let _: JoinHandle<()> = scope.spawn(async move {
            match ep_stream.try_next().await.expect("Endpoint request stream") {
                Some(fusb_endpoint::EndpointRequest::RegisterVmos { vmo_ids, responder }) => {
                    let mut vmos = HashMap::new();
                    let mut handles = Vec::with_capacity(vmo_ids.len());
                    for info in vmo_ids {
                        let id = VmoId::new(info.id.expect("vmo id"));
                        let size = info.size.expect("vmo size");
                        let vmo = zx::Vmo::create(size).expect("create test vmo");
                        let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup vmo");
                        assert!(vmos.insert(id, vmo).is_none(), "duplicate test VMO id {id}");
                        handles.push(fusb_endpoint::VmoHandle {
                            id: Some(id.get()),
                            vmo: Some(dup),
                            __source_breaking: fidl::marker::SourceBreaking,
                        });
                    }
                    responder.send(handles).expect("send RegisterVmos handles");
                    tx.send(vmos).expect("send test vmos");
                }
                other => panic!("expected RegisterVmos request, got {other:?}"),
            }
            if let Some(req) = ep_stream.try_next().await.expect("Endpoint cleanup stream") {
                panic!("unexpected Endpoint request after RegisterVmos: {req:?}");
            }
        });
        (ep_proxy, rx)
    }

    #[fuchsia::test]
    async fn test_register_vmos_validation() {
        let scope = Scope::new();

        let int_ep_addr = EndpointAddress::new_in(EndpointNumber::new(1).unwrap());

        // Fewer VMOs than requested -> NO_RESOURCES.
        let (ep, stream) = create_proxy_and_stream::<fusb_endpoint::EndpointMarker>();
        spawn_register_server(stream, &scope, |_| Vec::new());
        assert_eq!(
            IntInEndpoint::register(
                &ep,
                int_ep_addr,
                NonZeroUsize::new(2).unwrap(),
                NonZeroUsize::new(4096).unwrap()
            )
            .await
            .err(),
            Some(zx::Status::NO_RESOURCES)
        );

        // Duplicate VMO IDs -> INVALID_ARGS.
        let (ep, stream) = create_proxy_and_stream::<fusb_endpoint::EndpointMarker>();
        spawn_register_server(stream, &scope, |_| {
            vec![
                fusb_endpoint::VmoHandle {
                    id: Some(1),
                    vmo: Some(zx::Vmo::create(4096).expect("vmo")),
                    __source_breaking: fidl::marker::SourceBreaking,
                },
                fusb_endpoint::VmoHandle {
                    id: Some(1),
                    vmo: Some(zx::Vmo::create(4096).expect("vmo")),
                    __source_breaking: fidl::marker::SourceBreaking,
                },
            ]
        });
        assert_eq!(
            IntInEndpoint::register(
                &ep,
                int_ep_addr,
                NonZeroUsize::new(2).unwrap(),
                NonZeroUsize::new(4096).unwrap()
            )
            .await
            .err(),
            Some(zx::Status::INVALID_ARGS)
        );

        // Out-of-range VMO ID -> INVALID_ARGS.
        let (ep, stream) = create_proxy_and_stream::<fusb_endpoint::EndpointMarker>();
        spawn_register_server(stream, &scope, |_| {
            vec![
                fusb_endpoint::VmoHandle {
                    id: Some(1),
                    vmo: Some(zx::Vmo::create(4096).expect("vmo")),
                    __source_breaking: fidl::marker::SourceBreaking,
                },
                fusb_endpoint::VmoHandle {
                    id: Some(3),
                    vmo: Some(zx::Vmo::create(4096).expect("vmo")),
                    __source_breaking: fidl::marker::SourceBreaking,
                },
            ]
        });
        assert_eq!(
            IntInEndpoint::register(
                &ep,
                int_ep_addr,
                NonZeroUsize::new(2).unwrap(),
                NonZeroUsize::new(4096).unwrap()
            )
            .await
            .err(),
            Some(zx::Status::INVALID_ARGS)
        );

        // Undersized VMO -> OUT_OF_RANGE, and returned ID is unregistered on cleanup.
        let (ep, mut stream) = create_proxy_and_stream::<fusb_endpoint::EndpointMarker>();
        let (unreg_tx, unreg_rx) = oneshot::channel();
        let _: JoinHandle<()> = scope.spawn(async move {
            match stream.try_next().await.expect("Endpoint request stream") {
                Some(fusb_endpoint::EndpointRequest::RegisterVmos { responder, .. }) => {
                    responder
                        .send(vec![fusb_endpoint::VmoHandle {
                            id: Some(1),
                            vmo: Some(zx::Vmo::create(4096).expect("vmo")),
                            __source_breaking: fidl::marker::SourceBreaking,
                        }])
                        .expect("send undersized VMO");
                }
                other => panic!("expected RegisterVmos request, got {other:?}"),
            }
            match stream.try_next().await.expect("Endpoint cleanup stream") {
                Some(fusb_endpoint::EndpointRequest::UnregisterVmos { vmo_ids, responder }) => {
                    responder.send(&[], &[]).expect("send unregister");
                    unreg_tx.send(vmo_ids).expect("send unregistered ids");
                }
                other => panic!("expected UnregisterVmos request, got {other:?}"),
            }
        });
        assert_eq!(
            IntInEndpoint::register(
                &ep,
                int_ep_addr,
                NonZeroUsize::new(1).unwrap(),
                NonZeroUsize::new(8192).unwrap()
            )
            .await
            .err(),
            Some(zx::Status::OUT_OF_RANGE)
        );
        assert_eq!(unreg_rx.await.expect("cleanup unregister"), vec![1]);
    }

    #[fuchsia::test]
    async fn test_bulk_in_endpoint_callback_and_error_recovery() {
        const POOL_SIZE: NonZeroUsize = NonZeroUsize::new(1).unwrap();
        const BUF_SIZE: NonZeroUsize = NonZeroUsize::new(256).unwrap();
        const MAX_LEN: NonZeroUsize = NonZeroUsize::new(128).unwrap();
        const PAYLOAD: &[u8] = b"hello";

        let scope = Scope::new();
        let (ep_proxy, vmos_rx) = spawn_test_vmo_endpoint(&scope);
        let mut bulk_in = BulkInEndpoint::register(&ep_proxy, TEST_BULK_IN_EP, POOL_SIZE, BUF_SIZE)
            .await
            .expect("register bulk IN");
        let vmos = vmos_rx.await.expect("receive registered VMOs");

        // Successful write caps slice to `max_len.min(buf_size)` and sets `short`.
        let (vmo_id, req, ()) = bulk_in
            .make_request_with(MAX_LEN, |dst| {
                assert_eq!(dst.len(), MAX_LEN.get());
                dst[..PAYLOAD.len()].copy_from_slice(PAYLOAD);
                (PAYLOAD.len(), ())
            })
            .expect("ok");
        assert_eq!(req.short, Some(true));
        let mut readback = [0u8; PAYLOAD.len()];
        vmos[&vmo_id].read(&mut readback, 0).expect("readback");
        assert_eq!(&readback, PAYLOAD);

        assert_eq!(
            bulk_in.make_request_with(MAX_LEN, |_| (1, ())),
            Err(BulkInRequestError::PoolExhausted)
        );

        // Dropping a canceled idle waiter allows registering a replacement waiter.
        let canceled_waiter = bulk_in.pool.prepare_wait_idle().expect("canceled waiter");
        drop(canceled_waiter);
        let waiter = bulk_in.pool.prepare_wait_idle().expect("waiter");
        assert_eq!(bulk_in.complete(vmo_id), CompletionKind::InFlight);
        assert_eq!(waiter.await, Ok(()));

        let (_vmo_id2, req2, ()) =
            bulk_in.make_request_with(MAX_LEN, |_| (MAX_LEN.get(), ())).expect("ok");
        assert_eq!(req2.short, Some(false));
        bulk_in.pool.mark_closed();
        assert_eq!(
            bulk_in.make_request_with(MAX_LEN, |_| (1, ())),
            Err(BulkInRequestError::Closed)
        );
    }

    // Logging is disabled because this test intentionally triggers a duplicate-completion `error!`
    // log to verify unmatched completions are rejected without raising package-wide log severity.
    #[fuchsia::test(logging = false)]
    async fn test_bulk_out_endpoint_lifecycle_and_mark_closed_quarantine() {
        const POOL_SIZE: NonZeroUsize = NonZeroUsize::new(2).unwrap();
        const BUF_SIZE: NonZeroUsize = NonZeroUsize::new(4096).unwrap();
        const MAX_TRANSFER_LEN: usize = 2048;
        const PAYLOAD: &[u8] = b"rx-data";

        let scope = Scope::new();
        let (ep_proxy, vmos_rx) = spawn_test_vmo_endpoint(&scope);
        let mut bulk_out =
            BulkOutEndpoint::register(&ep_proxy, TEST_BULK_OUT_EP, POOL_SIZE, BUF_SIZE)
                .await
                .expect("register bulk OUT");
        let vmos = vmos_rx.await.expect("receive registered VMOs");

        let reqs = bulk_out.drain_requests(MAX_TRANSFER_LEN);
        assert_eq!(reqs.len(), POOL_SIZE.get());
        assert_eq!(bulk_out.pool.free_len(), 0);

        let ids: Vec<VmoId> = reqs.iter().filter_map(request_vmo_id).collect();
        let (id1, id2) = (ids[0], ids[1]);

        // Cannot read while still in flight.
        assert_eq!(bulk_out.read_completed(id1, 4), Err(zx::Status::BAD_STATE));

        // Simulate controller DMA write into VMO, then complete and read back.
        vmos[&id1].write(PAYLOAD, 0).expect("write vmo");
        let mut waiter = bulk_out.pool.prepare_wait_idle().expect("waiter");
        assert_eq!(bulk_out.complete(id1), CompletionKind::InFlight);
        assert_eq!(bulk_out.complete(id1), CompletionKind::Unmatched);
        assert_eq!(waiter.try_recv(), Ok(None));
        assert_eq!(bulk_out.read_completed(id1, PAYLOAD.len()).expect("read"), PAYLOAD);
        assert_eq!(bulk_out.read_completed(id1, BUF_SIZE.get() + 1), Err(zx::Status::OUT_OF_RANGE));

        // Release returns VMO to the free list so reading is rejected and the slot can be drained
        // again.
        bulk_out.release(id1);
        assert_eq!(bulk_out.read_completed(id1, 1), Err(zx::Status::BAD_STATE));
        let redrained: Vec<VmoId> =
            bulk_out.drain_requests(2048).iter().filter_map(request_vmo_id).collect();
        assert_eq!(redrained, vec![id1]);
        assert_eq!(bulk_out.pool.free_len(), 0);

        // Closing wakes the idle waiter and quarantines uncompleted `id2` so Rust cannot read memory
        // potentially still under controller DMA.
        bulk_out.pool.mark_closed();
        assert_eq!(waiter.await, Ok(()));
        assert_eq!(bulk_out.read_completed(id2, 1), Err(zx::Status::BAD_STATE));
        assert!(bulk_out.drain_requests(64).is_empty());
    }
}
