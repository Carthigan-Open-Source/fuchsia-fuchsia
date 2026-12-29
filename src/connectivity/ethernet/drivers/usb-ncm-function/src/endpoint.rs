// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pre-registered USB Endpoint FIDL VMO pools, configuration, request, and cancellation helpers.

use std::collections::VecDeque;

use fidl_fuchsia_hardware_usb_endpoint as fusb_endpoint;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fidl_fuchsia_hardware_usb_request as fusb_request;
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

fn vmo_slot_index(id: VmoId) -> Option<usize> {
    usize::try_from(id.get().checked_sub(1)?).ok()
}

/// Validates that `RegisterVmos` returned `count` handles with distinct sequential IDs in
/// `1..=count` and VMOs of at least `buf_size` bytes, building the indexed slot table and free
/// queue in a single pass.
fn build_int_in_slots(
    registered: Vec<fusb_endpoint::VmoHandle>,
    ep_addr: EndpointAddress,
    count: usize,
    buf_size: u64,
) -> Result<(Vec<IntInSlot>, VecDeque<VmoId>), zx::Status> {
    if registered.len() != count {
        warn!("Endpoint {ep_addr} registered {} VMOs instead of {count}", registered.len());
        return Err(zx::Status::NO_RESOURCES);
    }

    let mut slots: Vec<Option<IntInSlot>> = (0..count).map(|_| None).collect();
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
        if vmo.get_size()? < buf_size {
            return Err(zx::Status::OUT_OF_RANGE);
        }
        slots[index] = Some(IntInSlot { vmo, state: SlotState::Free });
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
async fn unregister_vmo_ids(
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
    /// Canceled transfer whose completion did not arrive before timeout or after a `CancelAll`
    /// failure. Kept out of `free_ids` (and pinned on the controller) so CPU writes cannot race
    /// active DMA, while excluded from `in_flight_count` so later transitions do not stall again.
    /// A late completion safely reclaims the slot back to `Free`.
    Quarantined,
}

struct IntInSlot {
    vmo: zx::Vmo,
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
    /// Writing the notification payload into the registered VMO failed.
    VmoWrite(zx::Status),
    /// Cleaning CPU caches for the registered VMO failed.
    VmoCacheClean(zx::Status),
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
    /// already free.
    Unmatched,
}

struct OpenIntInPool {
    /// Indexed by `vmo_id.get() - 1` (since `register` requests IDs `1..=pool_size`).
    slots: Vec<IntInSlot>,
    free_ids: VecDeque<VmoId>,
    in_flight_count: usize,
}

/// One-way open-to-closed state machine for [`IntInEndpoint`].
///
/// Transitioning to `Closed` drops `free_ids` and `in_flight_count` by construction while
/// retaining any still-in-flight or quarantined VMO handles so hardware DMA cannot race handle
/// drop.
enum IntInState {
    Open(OpenIntInPool),
    Closed { _retained_vmos: Vec<zx::Vmo> },
}

/// Manages pre-registered Interrupt IN notification VMOs using safe Zircon VMO syscalls
/// (`Vmo::write` + `VmoOp::CACHE_CLEAN`), avoiding VMAR mappings for small, infrequent events.
pub(crate) struct IntInEndpoint {
    state: IntInState,
    buf_size: usize,
}

impl IntInEndpoint {
    /// Registers `pool_size` server-allocated VMOs of at least `buf_size` bytes on Interrupt IN
    /// endpoint `ep`. Unregisters any returned IDs if validation fails.
    pub(crate) async fn register(
        ep: &fusb_endpoint::EndpointProxy,
        ep_addr: EndpointAddress,
        pool_size: usize,
        buf_size: usize,
    ) -> Result<Self, zx::Status> {
        if buf_size == 0 {
            return Err(zx::Status::INVALID_ARGS);
        }
        let buf_size_u64 = u64::try_from(buf_size).map_err(|_| zx::Status::OUT_OF_RANGE)?;
        let vmo_infos = (1..=pool_size)
            .map(|id| {
                let id = u64::try_from(id).map_err(|_| zx::Status::OUT_OF_RANGE)?;
                Ok(fusb_endpoint::VmoInfo {
                    id: Some(id),
                    size: Some(buf_size_u64),
                    vmo: None,
                    __source_breaking: fidl::marker::SourceBreaking,
                })
            })
            .collect::<Result<Vec<_>, zx::Status>>()?;

        let registered = ep.register_vmos(vmo_infos).await.map_err(|err| {
            warn!("Failed to call register_vmos on ep {ep_addr}: {err:?}");
            zx::Status::INTERNAL
        })?;

        let cleanup_ids: Vec<u64> = registered.iter().filter_map(|h| h.id).collect();
        let (slots, free_ids) =
            match build_int_in_slots(registered, ep_addr, pool_size, buf_size_u64) {
                Ok(pool) => pool,
                Err(status) => {
                    unregister_vmo_ids(ep, ep_addr, &cleanup_ids).await;
                    return Err(status);
                }
            };

        Ok(Self {
            state: IntInState::Open(OpenIntInPool { slots, free_ids, in_flight_count: 0 }),
            buf_size,
        })
    }

    /// Returns `true` once the endpoint pool has transitioned to the closed state.
    pub(crate) fn is_closed(&self) -> bool {
        matches!(self.state, IntInState::Closed { .. })
    }

    /// Returns the number of Interrupt IN requests currently tracked as in flight.
    pub(crate) fn in_flight_count(&self) -> usize {
        match &self.state {
            IntInState::Open(pool) => pool.in_flight_count,
            IntInState::Closed { .. } => 0,
        }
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
        assert!(
            data.len() <= self.buf_size,
            "Interrupt IN payload ({} bytes) exceeds buffer size ({})",
            data.len(),
            self.buf_size
        );
        let pool = match &mut self.state {
            IntInState::Open(pool) => pool,
            IntInState::Closed { .. } => return Err(MakeRequestError::Closed),
        };
        let data_size = u64::try_from(data.len()).expect("buffer length fits in u64");
        let Some(vmo_id) = pool.free_ids.pop_front() else {
            return Err(MakeRequestError::PoolExhausted);
        };
        let slot = vmo_slot_index(vmo_id)
            .and_then(|i| pool.slots.get_mut(i))
            .expect("free_ids only contains registered VMO IDs");
        assert_eq!(slot.state, SlotState::Free, "free_ids contained non-free VMO {vmo_id}");
        if let Err(err) = slot.vmo.write(data, 0) {
            pool.free_ids.push_front(vmo_id);
            return Err(MakeRequestError::VmoWrite(err));
        }
        if data_size > 0
            && let Err(err) = slot.vmo.op_range(zx::VmoOp::CACHE_CLEAN, 0, data_size)
        {
            pool.free_ids.push_front(vmo_id);
            return Err(MakeRequestError::VmoCacheClean(err));
        }
        slot.state = SlotState::InFlight;
        pool.in_flight_count += 1;
        Ok(make_vmo_request(
            fusb_request::RequestInfo::Interrupt(fusb_request::InterruptRequestInfo {
                __source_breaking: fidl::marker::SourceBreaking,
            }),
            vmo_id,
            data_size,
            Some(data.len() < self.buf_size),
        ))
    }

    /// Marks `vmo_id` complete and returns it to the free pool (no-op if the pool is closed),
    /// reporting what the completion matched. Also reclaims a previously quarantined slot if a
    /// late completion arrives.
    pub(crate) fn complete(&mut self, vmo_id: VmoId) -> CompletionKind {
        let IntInState::Open(pool) = &mut self.state else {
            return CompletionKind::Unmatched;
        };
        let Some(slot) = vmo_slot_index(vmo_id).and_then(|i| pool.slots.get_mut(i)) else {
            error!("Interrupt IN completion referenced unknown VMO id {vmo_id}");
            return CompletionKind::Unmatched;
        };
        match slot.state {
            SlotState::InFlight => {
                slot.state = SlotState::Free;
                pool.in_flight_count = pool
                    .in_flight_count
                    .checked_sub(1)
                    .expect("in_flight_count must cover every InFlight slot");
                pool.free_ids.push_back(vmo_id);
                CompletionKind::InFlight
            }
            SlotState::Quarantined => {
                slot.state = SlotState::Free;
                pool.free_ids.push_back(vmo_id);
                CompletionKind::Late
            }
            SlotState::Free => {
                error!("Interrupt IN completion referenced already-free VMO id {vmo_id}");
                CompletionKind::Unmatched
            }
        }
    }

    /// Moves every currently in-flight slot to `SlotState::Quarantined` and resets
    /// `in_flight_count` to zero, returning the number of newly quarantined slots.
    pub(crate) fn quarantine_in_flight(&mut self) -> usize {
        let IntInState::Open(pool) = &mut self.state else {
            return 0;
        };
        let mut quarantined = 0;
        for slot in &mut pool.slots {
            if slot.state == SlotState::InFlight {
                slot.state = SlotState::Quarantined;
                quarantined += 1;
            }
        }
        pool.in_flight_count = 0;
        quarantined
    }

    /// Transitions `Open -> Closed`, dropping `free_ids` and `in_flight_count` by construction,
    /// retaining any `InFlight`/`Quarantined` VMOs for DMA safety, and returning the IDs of
    /// `Free` VMOs that are safe to unregister.
    fn close(&mut self) -> Vec<u64> {
        let IntInState::Open(pool) = &mut self.state else {
            return Vec::new();
        };
        let slots = std::mem::take(&mut pool.slots);
        let mut free_vmo_ids = Vec::with_capacity(pool.free_ids.len());
        let mut retained_vmos = Vec::new();
        for (index, slot) in slots.into_iter().enumerate() {
            let id = u64::try_from(index + 1).expect("registered VMO id fits in u64");
            match slot.state {
                SlotState::Free => free_vmo_ids.push(id),
                SlotState::InFlight | SlotState::Quarantined => retained_vmos.push(slot.vmo),
            }
        }
        self.state = IntInState::Closed { _retained_vmos: retained_vmos };
        free_vmo_ids
    }

    /// Closes the pool and unregisters all currently free VMOs from `ep`, leaving any in-flight or
    /// quarantined VMOs pinned on the controller so hardware DMA cannot race unpinning.
    pub(crate) async fn unregister_free(
        &mut self,
        ep: &fusb_endpoint::EndpointProxy,
        ep_addr: EndpointAddress,
    ) {
        let ids = self.close();
        unregister_vmo_ids(ep, ep_addr, &ids).await;
    }

    /// Marks the endpoint channel closed, dropping the free queue and retaining any still-in-flight
    /// or quarantined VMOs for DMA safety.
    pub(crate) fn mark_closed(&mut self) {
        let _free_ids: Vec<u64> = self.close();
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

    #[fuchsia::test]
    async fn test_register_vmos_validation() {
        let scope = Scope::new();

        let int_ep_addr = EndpointAddress::new_in(EndpointNumber::new(1).unwrap());

        // Fewer VMOs than requested -> NO_RESOURCES.
        let (ep, stream) = create_proxy_and_stream::<fusb_endpoint::EndpointMarker>();
        spawn_register_server(stream, &scope, |_| Vec::new());
        assert_eq!(
            IntInEndpoint::register(&ep, int_ep_addr, 2, 4096).await.err(),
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
            IntInEndpoint::register(&ep, int_ep_addr, 2, 4096).await.err(),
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
            IntInEndpoint::register(&ep, int_ep_addr, 2, 4096).await.err(),
            Some(zx::Status::INVALID_ARGS)
        );

        // Zero buffer size -> INVALID_ARGS (rejected before calling server).
        let (ep, _stream) = create_proxy_and_stream::<fusb_endpoint::EndpointMarker>();
        assert_eq!(
            IntInEndpoint::register(&ep, int_ep_addr, 1, 0).await.err(),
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
            IntInEndpoint::register(&ep, int_ep_addr, 1, 8192).await.err(),
            Some(zx::Status::OUT_OF_RANGE)
        );
        assert_eq!(unreg_rx.await.expect("cleanup unregister"), vec![1]);
    }
}
