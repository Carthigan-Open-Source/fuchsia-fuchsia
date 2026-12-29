// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Reusable component health Inspect publisher
//! (`fuchsia.inspect.Health` + `fuchsia.inspect.InspectSink`).
#![deny(unsafe_code)]

use core::mem::ManuallyDrop;

use vx_async::{
    CHANNEL_WAIT_SIGNALS, Executor, PacketAction, ReceiverSlot, cancel_slot, clear_slots,
    dispatch_slot_packet_with_key_base, has_raw_handle, rearm_channel, register_slot,
    register_slot_with_key_base,
};
use vx_component_client::IncomingSvc;
use vx_component_server::ServiceReactor;
use vx_fidl::AlignedBuf;
use vx_inspect::{INSPECT_VMO_SIZE, build_health_vmo_with_buf};
use vx_zx::sys::ZxHandle;
use vx_zx::{Channel, Handle, HandleRef, Port, Signals, Status, Vmo, clock_get_monotonic};

use crate::service::{
    serve_empty_tree_name_iterator_once, serve_empty_tree_name_iterator_once_ref, serve_tree_once,
    serve_tree_once_or_defer, serve_tree_once_or_defer_ref,
};
use crate::{connect_inspect_sink_at, publish_new_tree};

/// Maximum number of non-pipelined `fuchsia.inspect/TreeNameIterator` channels
/// parked concurrently inside a [`HealthPublisher`].
pub const MAX_PENDING_TREE_ITERATORS: usize = 4;

#[curry::verified]
fn on_pending_iter_packet(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    handle: HandleRef<'_>,
    observed: Signals,
    _ctx: *mut u8,
) -> PacketAction {
    if !observed.contains(Signals::CHANNEL_READABLE) {
        return PacketAction::Close;
    }
    match serve_empty_tree_name_iterator_once_ref(handle) {
        Ok(false) => PacketAction::Rearm,
        Ok(true) | Err(_) => PacketAction::Close,
    }
}

#[curry::verified]
fn count_active_iter_slots(slots: &[ReceiverSlot]) -> usize {
    let mut active: usize = 0;
    let mut i: usize = 0;
    while let Some(slot) = slots.get(i) {
        if slot.is_active()
            && slot.receiver().is_some_and(|r| {
                core::ptr::fn_addr_eq(r, on_pending_iter_packet as vx_async::PacketReceiverFn)
            })
        {
            active += 1;
        }
        i += 1;
    }
    active
}

#[allow(unsafe_code)]
#[curry::verified]
fn on_executor_tree_packet(
    port: &Port,
    slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    handle: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction {
    if !observed.contains(Signals::CHANNEL_READABLE) || ctx.is_null() {
        return PacketAction::Close;
    }
    // SAFETY: `HealthPublisher::register_on` passes `&*self.vmo`, which the
    // caller guarantees remains valid, at a fixed address, and unmutated for
    // as long as this slot remains active on the executor.
    let vmo = unsafe { &*ctx.cast::<Vmo>() };
    let handle_raw = handle.raw_handle();
    match serve_tree_once_or_defer_ref(handle, vmo, INSPECT_VMO_SIZE as u64) {
        Ok(Some(iter)) => {
            let raw = iter.raw_handle();
            if raw == port.raw_handle() || raw == handle_raw || has_raw_handle(slots, raw) {
                core::mem::forget(iter);
                return PacketAction::Rearm;
            }
            if count_active_iter_slots(slots) < MAX_PENDING_TREE_ITERATORS
                && let Ok(iter_handle) = Handle::try_from(iter.into_handle())
            {
                let _ = register_slot(
                    port,
                    slots,
                    iter_handle,
                    CHANNEL_WAIT_SIGNALS,
                    on_pending_iter_packet,
                    core::ptr::null_mut(),
                );
            }
            PacketAction::Rearm
        }
        Ok(None) => PacketAction::Rearm,
        Err(_) => PacketAction::Close,
    }
}

/// Owned component `fuchsia.inspect/Tree` publisher holding the active server
/// [`Channel`], backing `fuchsia.inspect.Health` [`Vmo`], and up to
/// [`MAX_PENDING_TREE_ITERATORS`] deferred `TreeNameIterator` server channels
/// stored in ABA-safe [`vx_async::ReceiverSlot`] entries.
///
/// `#[owned]` fields are automatically wrapped in [`ManuallyDrop`] by
/// `#[curry::opaque]` and [`Drop::drop`] delegates exclusively to the
/// generated non-inlined teardown path.
#[curry::opaque]
#[repr(C, align(8))]
pub struct HealthPublisher {
    #[owned]
    tree: Option<Channel>,
    #[owned]
    vmo: Option<Vmo>,
    #[owned]
    pending_iters: [ReceiverSlot; MAX_PENDING_TREE_ITERATORS],
}

const _: () = assert!(core::mem::size_of::<HealthPublisher>() == 144);
const _: () = assert!(core::mem::align_of::<HealthPublisher>() == 8);
const _: () = assert!(core::mem::offset_of!(HealthPublisher, tree) == 0);
const _: () = assert!(core::mem::offset_of!(HealthPublisher, vmo) == 8);
const _: () = assert!(core::mem::offset_of!(HealthPublisher, pending_iters) == 16);

impl Default for HealthPublisher {
    #[inline(always)]
    fn default() -> Self {
        Self::empty()
    }
}

impl HealthPublisher {
    /// Total [`ReceiverSlot`] entries needed by [`Self::register_on_reactor`]
    /// (one `Tree` channel plus up to [`MAX_PENDING_TREE_ITERATORS`] deferred
    /// `TreeNameIterator` channels).
    pub const SLOTS: usize = 1 + MAX_PENDING_TREE_ITERATORS;

    /// Empty inactive publisher (no `Tree` channel, backing VMO, or parked iterators).
    pub const EMPTY: Self = Self {
        tree: ManuallyDrop::new(None),
        vmo: ManuallyDrop::new(None),
        pending_iters: ManuallyDrop::new(
            [const { ReceiverSlot::EMPTY }; MAX_PENDING_TREE_ITERATORS],
        ),
    };

    /// Construct an empty inactive publisher.
    #[curry::verified]
    pub fn empty() -> Self {
        Self::EMPTY
    }

    /// Reset `self` to the empty inactive state, closing any active `Tree`
    /// channel, backing `Vmo`, and parked `TreeNameIterator` channels while
    /// preserving/advancing slot generations so stale `Port` packets remain
    /// rejected (ABA-safe).
    ///
    /// Callers reusing a shared `Port` across resets should call
    /// [`Self::close_on_port`] instead (or pass a fresh `tree_key` on the next
    /// publish) so pending/queued packets for `tree_key` are canceled.
    #[curry::verified]
    pub fn init_empty(&mut self) {
        *self.tree = None;
        *self.vmo = None;
        clear_slots(&mut *self.pending_iters);
    }

    /// Cancel pending async waits and queued packets for `tree_key` and all
    /// parked iterator slots (`iter_key_base..iter_key_base + MAX_PENDING_TREE_ITERATORS`)
    /// on `port`, then close the `Tree` channel, backing `Vmo`, and parked
    /// iterators while advancing slot generations.
    #[curry::verified]
    pub fn close_on_port(&mut self, port: &Port, tree_key: u64, iter_key_base: usize) {
        if !port.is_invalid() {
            let _ = cancel_slot(port, tree_key);
        }
        *self.tree = None;
        *self.vmo = None;
        let mut i: usize = 0;
        while let Some(slot) = self.pending_iters.get_mut(i) {
            slot.clear_on_port_with_key_base(port, iter_key_base, i);
            i += 1;
        }
    }

    /// Return `true` iff an active `fuchsia.inspect/Tree` server channel is held.
    #[curry::verified]
    pub fn has_channel(&self) -> bool {
        self.tree.is_some()
    }

    /// Return the raw Zircon handle of the active `fuchsia.inspect/Tree` server
    /// channel by value, without exposing an interior pointer into `self`.
    #[curry::verified]
    pub fn channel_handle(&self) -> Option<ZxHandle> {
        self.tree.as_ref().map(Channel::raw_handle)
    }

    /// Borrow the active `fuchsia.inspect/Tree` server channel, if any.
    #[curry::verified]
    pub fn tree(&self) -> Option<&Channel> {
        self.tree.as_ref()
    }

    /// Borrow the backing Inspect [`Vmo`], if any.
    #[curry::verified]
    pub fn vmo(&self) -> Option<&Vmo> {
        self.vmo.as_ref()
    }

    /// Close and drop the active `fuchsia.inspect/Tree` server channel.
    ///
    /// Note: does not cancel a previously armed `tree_key` wait on a reused
    /// `Port`; use [`Self::close_on_port`] or rotate `tree_key` before
    /// re-publishing on the same `Port`.
    #[curry::verified]
    pub fn close_tree(&mut self) {
        *self.tree = None;
    }

    /// Take ownership of the active `fuchsia.inspect/Tree` server [`Channel`],
    /// leaving `None` while keeping the backing Inspect [`Vmo`] alive.
    ///
    /// Intended for pairing with [`Self::serve_channel`] (for example via
    /// `vx_component_server::ServiceReactor::add_spawning_channel` or
    /// `add_spawning_channel_with`).
    #[curry::verified]
    pub fn take_tree(&mut self) -> Option<Channel> {
        self.tree.take()
    }

    /// Populate `fuchsia.inspect.Health = OK` at `start_ns` using 4 KiB scratch
    /// `buf`, connect to `fuchsia.inspect.InspectSink` on borrowed `svc`,
    /// publish a new `Tree`, and write the live publisher into `out` (preserving
    /// and advancing parked iterator slot generations).
    ///
    /// Builds the VMO before opening `InspectSink` so an invalid buffer or VMO
    /// allocation failure never opens a spurious connection. Callers reusing a
    /// `Port` across re-publish should call [`Self::close_on_port`] first or
    /// rotate `tree_key`.
    #[curry::verified]
    pub fn publish_ok_at_with_buf(
        svc: &IncomingSvc,
        buf: &mut [u8],
        start_ns: i64,
        out: &mut Self,
    ) -> Result<(), Status> {
        let vmo = build_health_vmo_with_buf(buf, start_ns)?;
        let sink = connect_inspect_sink_at(svc)?;
        let tree_server = publish_new_tree(&sink, None)?;
        *out.tree = Some(tree_server);
        *out.vmo = Some(vmo);
        clear_slots(&mut *out.pending_iters);
        Ok(())
    }

    /// Connect to `fuchsia.inspect.InspectSink` on borrowed `svc`, publish a
    /// 4 KiB `fuchsia.inspect.Health = OK` tree stamped with `start_ns`, and
    /// write the live publisher into `self` (preserving and advancing parked
    /// iterator slot generations).
    ///
    /// Non-inlined (`#[curry::verified]`) so the 4 KiB VMO scratch buffer stays
    /// isolated in this frame rather than bloating callers' stack frames.
    #[curry::verified]
    pub fn init_ok_at(&mut self, svc: &IncomingSvc, start_ns: i64) -> Result<(), Status> {
        let mut storage = AlignedBuf::<INSPECT_VMO_SIZE>::uninit();
        Self::publish_ok_at_with_buf(svc, storage.as_zeroed_mut(), start_ns, self)
    }

    /// Connect to `fuchsia.inspect.InspectSink` on borrowed `svc` and publish
    /// a 4 KiB `fuchsia.inspect.Health = OK` tree stamped with `start_ns`.
    ///
    /// Delegates to non-inlined [`Self::init_ok_at`] so the 4 KiB scratch
    /// buffer is not inlined into callers' stack frames.
    #[inline(always)]
    pub fn publish_ok_at(svc: &IncomingSvc, start_ns: i64) -> Result<Self, Status> {
        let mut out = Self::empty();
        out.init_ok_at(svc, start_ns)?;
        Ok(out)
    }

    /// Best-effort publish `fuchsia.inspect.Health = OK` stamped with
    /// `vx_zx::clock_get_monotonic()` to `InspectSink` on borrowed `svc`, storing
    /// the resulting publisher into `self` (no-op on error).
    ///
    /// Non-inlined (`#[curry::verified]`) so neither the clock call nor the
    /// 4 KiB VMO scratch buffer (inside [`Self::init_ok_at`]) bloats callers'
    /// stack frames.
    #[curry::verified]
    pub fn init_ok_now_at(&mut self, svc: &IncomingSvc) {
        let _ = self.init_ok_at(svc, clock_get_monotonic());
    }

    /// Best-effort publish `fuchsia.inspect.Health = OK` stamped with
    /// `vx_zx::clock_get_monotonic()` to `InspectSink` on borrowed `svc`.
    #[inline(always)]
    pub fn publish_ok_now_at(svc: &IncomingSvc) -> Self {
        let mut out = Self::empty();
        out.init_ok_now_at(svc);
        out
    }

    /// Serve one incoming `fuchsia.inspect/Tree` request on `tree_server`
    /// backed by `self`'s [`Vmo`], returning `Ok(Some(iter_handle))` when a
    /// `TreeNameIterator` has no pipelined `GetNext` ready.
    ///
    /// Returns `Err(Status::BAD_STATE)` if `self` holds no backing [`Vmo`].
    /// Designed to pass directly to
    /// `ServiceReactor::add_spawning_channel` / `add_spawning_channel_with`
    /// alongside [`crate::serve_empty_tree_name_iterator_once`].
    #[curry::verified]
    pub fn serve_channel(&self, tree_server: &Channel) -> Result<Option<Handle>, Status> {
        let Some(vmo) = self.vmo.as_ref() else {
            return Err(Status::BAD_STATE);
        };
        match serve_tree_once_or_defer(tree_server, vmo, INSPECT_VMO_SIZE as u64)? {
            Some(iter) => Handle::try_from(iter.into_handle()).map(Some),
            None => Ok(None),
        }
    }

    /// Safe counterpart to [`Self::register_on`] for [`ServiceReactor`]: takes
    /// the active `fuchsia.inspect/Tree` channel (if any) and registers it with
    /// up to [`MAX_PENDING_TREE_ITERATORS`] deferred `TreeNameIterator` child
    /// slots, borrowing `self`'s backing [`Vmo`] for `'env`.
    ///
    /// Size the enclosing `ServiceFs`'s `MAX_SLOTS` to include [`Self::SLOTS`].
    /// No-op (`Ok(())`) when `self` has no active `Tree` channel or backing
    /// [`Vmo`] (dropping any stray channel cleanly). On `Err(status)`, the
    /// taken `Tree` channel is closed via RAII and `self` is left inactive
    /// (`!self.has_channel()`).
    #[inline(always)]
    pub fn register_on_reactor<'env, S>(
        &'env mut self,
        reactor: &mut ServiceReactor<'_, '_, 'env, S>,
    ) -> Result<(), Status> {
        let Some(tree) = self.take_tree() else {
            return Ok(());
        };
        if self.vmo.is_none() {
            return Ok(());
        }
        reactor.add_spawning_channel_with::<MAX_PENDING_TREE_ITERATORS, _, _, _>(
            tree,
            self,
            Self::serve_channel,
            serve_empty_tree_name_iterator_once,
        )
    }

    /// Register the active `fuchsia.inspect/Tree` server channel (if any) on
    /// `exec`, transferring ownership of the `Tree` channel into `exec`'s
    /// ABA-safe slot table.
    ///
    /// Deferred `TreeNameIterator` channels returned by `ListChildNames` /
    /// `ListBlobChildNames` are registered directly into `exec`'s remaining
    /// slots (capped at [`MAX_PENDING_TREE_ITERATORS`] active iterators), so
    /// callers should size `exec`'s slot slice accordingly and do not need to
    /// pick raw port keys or call [`Self::on_port_event`].
    ///
    /// Returns `Ok(None)` when `self` has no active `Tree` channel (or backing
    /// [`Vmo`], dropping any stray channel cleanly), `Ok(Some(slot_idx))` when
    /// registered, or `Err(status)` if `exec.register` fails (closing the
    /// taken `Tree` channel via RAII).
    ///
    /// # Safety
    ///
    /// `self` must remain at its current memory address, valid, and unmutated
    /// (do not call [`Self::init_empty`], [`Self::init_ok_at`],
    /// [`Self::init_ok_now_at`], [`Self::publish_ok_at_with_buf`], or
    /// [`Self::close_on_port`]) for as long as the registered slot remains
    /// active on `exec` (i.e. declare `self` before `exec` or drop/finish
    /// `exec` first).
    #[allow(unsafe_code)]
    #[curry::verified]
    pub unsafe fn register_on(&mut self, exec: &mut Executor<'_>) -> Result<Option<usize>, Status> {
        let Some(tree) = self.tree.take() else {
            return Ok(None);
        };
        let Some(vmo) = self.vmo.as_ref() else {
            return Ok(None);
        };
        let handle = Handle::try_from(tree.into_handle())?;
        let ctx = (vmo as *const Vmo).cast_mut().cast::<u8>();
        let idx = exec.register(handle, CHANNEL_WAIT_SIGNALS, on_executor_tree_packet, ctx)?;
        Ok(Some(idx))
    }

    /// Serve one queued `fuchsia.inspect/Tree` request; returns `false` if no
    /// tree is active or if the tree channel closed/errored (clearing `tree`).
    #[curry::verified]
    pub fn serve_once(&mut self) -> bool {
        let (Some(tree), Some(vmo)) = (self.tree.as_ref(), self.vmo.as_ref()) else {
            return false;
        };
        match serve_tree_once(tree, vmo, INSPECT_VMO_SIZE as u64) {
            Ok(_) => true,
            Err(_) => {
                *self.tree = None;
                false
            }
        }
    }

    /// Park a deferred `TreeNameIterator` channel in a free [`ReceiverSlot`]
    /// and arm a one-shot async wait on `port` with ABA-safe key
    /// `vx_async::encode_port_key(gen, iter_key_base + slot)`.
    ///
    /// Drops and closes `iter` cleanly without touching any armed slot if all
    /// slots are full or `wait_async` fails.
    #[curry::verified]
    fn park_pending_iter(&mut self, port: &Port, iter_key_base: usize, iter: Channel) {
        let Ok(handle) = Handle::try_from(iter.into_handle()) else {
            return;
        };
        let _ = register_slot_with_key_base(
            port,
            &mut *self.pending_iters,
            iter_key_base,
            handle,
            CHANNEL_WAIT_SIGNALS,
            on_pending_iter_packet,
            core::ptr::null_mut(),
        );
    }

    /// Serve one queued `fuchsia.inspect/Tree` request, parking any deferred
    /// `TreeNameIterator` channel on `port` under ABA-safe slot indices
    /// `iter_key_base..iter_key_base + MAX_PENDING_TREE_ITERATORS`.
    ///
    /// Callers must ensure `iter_key_base + MAX_PENDING_TREE_ITERATORS - 1 <= vx_async::MAX_SLOT_IDX`
    /// (`65_535`); out-of-range indices cause deferred iterators to be dropped.
    ///
    /// Returns `false` if no tree is active or if the tree channel closed/errored
    /// (clearing `self.tree`).
    #[curry::verified]
    pub fn serve_tree_on_port(&mut self, port: &Port, iter_key_base: usize) -> bool {
        let (Some(tree), Some(vmo)) = (self.tree.as_ref(), self.vmo.as_ref()) else {
            return false;
        };
        match serve_tree_once_or_defer(tree, vmo, INSPECT_VMO_SIZE as u64) {
            Ok(Some(iter)) => {
                self.park_pending_iter(port, iter_key_base, iter);
                true
            }
            Ok(None) => true,
            Err(_) => {
                *self.tree = None;
                false
            }
        }
    }

    /// Handle a `Port` signal packet for a parked `TreeNameIterator` slot whose
    /// key was armed with `iter_key_base`.
    ///
    /// Returns `true` if `pkt_key` matched an active slot generation, or `false`
    /// if the packet was stale, out of range, or targeted an empty slot.
    #[curry::verified]
    pub fn on_iter_event(
        &mut self,
        port: &Port,
        iter_key_base: usize,
        pkt_key: u64,
        observed: Signals,
    ) -> bool {
        dispatch_slot_packet_with_key_base(
            port,
            &mut *self.pending_iters,
            iter_key_base,
            pkt_key,
            observed,
        )
        .is_some()
    }

    /// Handle a `Port` signal packet for this [`HealthPublisher`]:
    /// - `pkt_key == tree_key`: serves the `Tree` channel and re-arms it on
    ///   `port` with `tree_key` (closing `self.tree` on peer-closed or re-arm
    ///   error). Callers must pick `tree_key` disjoint from
    ///   `vx_async::encode_port_key(1.., iter_key_base..iter_key_base + MAX_PENDING_TREE_ITERATORS)`
    ///   (for example, with the upper 48 generation bits cleared), and call
    ///   [`Self::close_on_port`] (or rotate `tree_key`) when closing or
    ///   re-publishing on a reused `Port`.
    /// - Otherwise: dispatches to [`Self::on_iter_event`] (requires
    ///   `iter_key_base + MAX_PENDING_TREE_ITERATORS - 1 <= vx_async::MAX_SLOT_IDX`).
    #[curry::verified]
    pub fn on_port_event(
        &mut self,
        port: &Port,
        tree_key: u64,
        iter_key_base: usize,
        pkt_key: u64,
        observed: Signals,
    ) {
        if pkt_key == tree_key {
            if !observed.contains(Signals::CHANNEL_READABLE) {
                *self.tree = None;
            } else if self.serve_tree_on_port(port, iter_key_base) {
                let _ = rearm_channel(port, &mut *self.tree, tree_key);
            }
        } else {
            let _ = self.on_iter_event(port, iter_key_base, pkt_key, observed);
        }
    }
}
