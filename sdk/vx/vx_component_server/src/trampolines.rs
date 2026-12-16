// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Thin PIC-safe generic `PacketReceiverFn` trampolines bridging
//! [`crate::ServiceFs`] registrations to `vx_fidl::server` and per-connection
//! or auxiliary channel callbacks.

use vx_async::{PacketAction, ReceiverSlot, has_raw_handle};
use vx_core::{assert_zst, instantiate_zst};
use vx_fidl::FidlProtocol;
use vx_fidl::server::{
    service_receiver, service_receiver_bounded, service_receiver_bounded_stateless,
    service_receiver_stateless,
};
use vx_zx::sys::ZxHandle;
use vx_zx::{Channel, Handle, HandleRef, Port, Signals, Status};

use crate::service_fs_core::register_child_slot_capped;
use crate::session::{PerConnectionSession, session_slot_ptr};

pub(crate) fn local_service_receiver_stateless<P, F>(
    port: &Port,
    slots: &mut [ReceiverSlot],
    slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut (), P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    // SAFETY: `ServiceFs` only registers this trampoline after witnessing the
    // stateless handler value by move, so `F` is inhabited with no unfulfilled invariant.
    unsafe { service_receiver_stateless::<P, F>(port, slots, slot_idx, chan, observed, ctx) }
}

pub(crate) fn local_service_receiver_bounded_stateless<P, F, const MSG_BUF_CAP: usize>(
    port: &Port,
    slots: &mut [ReceiverSlot],
    slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut (), P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    // SAFETY: `ServiceFs` only registers this trampoline after witnessing the
    // stateless handler value by move, so `F` is inhabited with no unfulfilled invariant.
    unsafe {
        service_receiver_bounded_stateless::<P, F, MSG_BUF_CAP>(
            port, slots, slot_idx, chan, observed, ctx,
        )
    }
}

pub(crate) fn local_service_receiver<P, S, F>(
    port: &Port,
    slots: &mut [ReceiverSlot],
    slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    // SAFETY: `ServiceFs::serve` sets `ctx` to `&mut self.state` (valid, aligned, and uniquely
    // borrowed for the entire single-threaded executor loop).
    unsafe { service_receiver::<P, S, F>(port, slots, slot_idx, chan, observed, ctx) }
}

pub(crate) fn local_service_receiver_bounded<P, S, F, const MSG_BUF_CAP: usize>(
    port: &Port,
    slots: &mut [ReceiverSlot],
    slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    // SAFETY: `ServiceFs::serve` sets `ctx` to `&mut self.state` (valid, aligned, and uniquely
    // borrowed for the entire single-threaded executor loop).
    unsafe {
        service_receiver_bounded::<P, S, F, MSG_BUF_CAP>(port, slots, slot_idx, chan, observed, ctx)
    }
}

pub(crate) fn local_service_receiver_per_connection<P, S, F, const MAX_SLOTS: usize>(
    port: &Port,
    slots: &mut [ReceiverSlot],
    slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    S: PerConnectionSession,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    let session_ptr = session_slot_ptr(ctx, slot_idx, MAX_SLOTS, core::mem::size_of::<S>());
    if session_ptr.is_null() {
        return PacketAction::Close;
    }
    // SAFETY: `ServiceFs::serve` sets `ctx` to `&mut self.state`
    // (`#[repr(C)] SessionPool<S, MAX_SLOTS>`), and `session_slot_ptr`
    // verified `ctx != null` and `slot_idx < MAX_SLOTS`.
    let action =
        unsafe { service_receiver::<P, S, F>(port, slots, slot_idx, chan, observed, session_ptr) };
    if !matches!(action, PacketAction::Rearm) {
        // SAFETY: `service_receiver` has returned; `session_ptr` remains uniquely borrowed.
        unsafe { (&mut *session_ptr.cast::<S>()).reset() };
    }
    action
}

pub(crate) fn local_service_receiver_per_connection_bounded<
    P,
    S,
    F,
    const MAX_SLOTS: usize,
    const MSG_BUF_CAP: usize,
>(
    port: &Port,
    slots: &mut [ReceiverSlot],
    slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    S: PerConnectionSession,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    let session_ptr = session_slot_ptr(ctx, slot_idx, MAX_SLOTS, core::mem::size_of::<S>());
    if session_ptr.is_null() {
        return PacketAction::Close;
    }
    // SAFETY: `ServiceFs::serve` sets `ctx` to `&mut self.state`
    // (`#[repr(C)] SessionPool<S, MAX_SLOTS>`), and `session_slot_ptr`
    // verified `ctx != null` and `slot_idx < MAX_SLOTS`.
    let action = unsafe {
        service_receiver_bounded::<P, S, F, MSG_BUF_CAP>(
            port,
            slots,
            slot_idx,
            chan,
            observed,
            session_ptr,
        )
    };
    if !matches!(action, PacketAction::Rearm) {
        // SAFETY: `service_receiver_bounded` has returned; `session_ptr` remains uniquely borrowed.
        unsafe { (&mut *session_ptr.cast::<S>()).reset() };
    }
    action
}

pub(crate) fn local_service_receiver_extra_channel<S, F>(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    F: FnMut(&mut S, &Channel) -> Result<bool, Status> + Copy + 'static,
{
    assert_zst::<F>();
    if !observed.contains(Signals::CHANNEL_READABLE) || ctx.is_null() {
        return PacketAction::Close;
    }
    // SAFETY: `ServiceFs::serve_with` sets `ctx` to `&mut self.state`, `chan`
    // is a live channel owned by the executor slot, and `F` was witnessed at registration.
    let state = unsafe { &mut *(ctx as *mut S) };
    let unowned = unsafe { Channel::from_handle_ref(chan) };
    let mut handler: F = unsafe { instantiate_zst::<F>() };
    match handler(state, &unowned) {
        Ok(_) => PacketAction::Rearm,
        Err(_) => PacketAction::Close,
    }
}

fn local_service_receiver_child_channel<C>(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    _ctx: *mut u8,
) -> PacketAction
where
    C: FnMut(&Channel) -> Result<bool, Status> + Copy + 'static,
{
    assert_zst::<C>();
    if !observed.contains(Signals::CHANNEL_READABLE) {
        return PacketAction::Close;
    }
    // SAFETY: `chan` is a live channel owned by the executor slot and `C` was witnessed.
    let unowned = unsafe { Channel::from_handle_ref(chan) };
    let mut child_handler: C = unsafe { instantiate_zst::<C>() };
    match child_handler(&unowned) {
        Ok(false) => PacketAction::Rearm,
        Ok(true) | Err(_) => PacketAction::Close,
    }
}

pub(crate) fn local_service_receiver_extra_channel_with<T, F>(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    F: FnMut(&T, &Channel) -> Result<bool, Status> + Copy + 'static,
{
    assert_zst::<F>();
    if !observed.contains(Signals::CHANNEL_READABLE) || ctx.is_null() {
        return PacketAction::Close;
    }
    // SAFETY: `ServiceFs::serve_with` bounds `ctx` to `'env`, which strictly
    // outlives `exec`, `chan` is a live channel owned by the executor slot,
    // and `F` was witnessed at registration.
    let state = unsafe { &*ctx.cast::<T>() };
    let unowned = unsafe { Channel::from_handle_ref(chan) };
    let mut handler: F = unsafe { instantiate_zst::<F>() };
    match handler(state, &unowned) {
        Ok(_) => PacketAction::Rearm,
        Err(_) => PacketAction::Close,
    }
}

fn dispatch_spawning_result<const MAX_CHILD_SLOTS: usize, C>(
    port: &Port,
    slots: &mut [ReceiverSlot],
    chan_raw: ZxHandle,
    res: Result<Option<Handle>, Status>,
) -> PacketAction
where
    C: FnMut(&Channel) -> Result<bool, Status> + Copy + 'static,
{
    match res {
        Ok(Some(h)) => {
            let raw = h.raw_handle();
            if raw == port.raw_handle() || raw == chan_raw || has_raw_handle(slots, raw) {
                core::mem::forget(h);
                return PacketAction::Rearm;
            }
            register_child_slot_capped(
                slots,
                port,
                h,
                local_service_receiver_child_channel::<C>,
                MAX_CHILD_SLOTS,
            );
            PacketAction::Rearm
        }
        Ok(None) => PacketAction::Rearm,
        Err(_) => PacketAction::Close,
    }
}

pub(crate) fn local_service_receiver_spawning_channel<const MAX_CHILD_SLOTS: usize, S, F, C>(
    port: &Port,
    slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    F: FnMut(&mut S, &Channel) -> Result<Option<Handle>, Status> + Copy + 'static,
    C: FnMut(&Channel) -> Result<bool, Status> + Copy + 'static,
{
    assert_zst::<F>();
    assert_zst::<C>();
    if !observed.contains(Signals::CHANNEL_READABLE) || ctx.is_null() {
        return PacketAction::Close;
    }
    // SAFETY: `ServiceFs::serve_with` sets `ctx` to `&mut self.state`,
    // `chan` is a live channel owned by the executor slot, and `F` was witnessed.
    let state = unsafe { &mut *(ctx as *mut S) };
    let unowned = unsafe { Channel::from_handle_ref(chan) };
    let mut handler: F = unsafe { instantiate_zst::<F>() };
    let res = handler(state, &unowned);
    dispatch_spawning_result::<MAX_CHILD_SLOTS, C>(port, slots, unowned.raw_handle(), res)
}

pub(crate) fn local_service_receiver_spawning_channel_with<const MAX_CHILD_SLOTS: usize, T, F, C>(
    port: &Port,
    slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    F: FnMut(&T, &Channel) -> Result<Option<Handle>, Status> + Copy + 'static,
    C: FnMut(&Channel) -> Result<bool, Status> + Copy + 'static,
{
    assert_zst::<F>();
    assert_zst::<C>();
    if !observed.contains(Signals::CHANNEL_READABLE) || ctx.is_null() {
        return PacketAction::Close;
    }
    // SAFETY: `ServiceFs::serve_with` bounds `ctx` to `'env`, which strictly
    // outlives `exec`, `chan` is a live channel owned by the executor slot,
    // and `F` was witnessed at registration.
    let state = unsafe { &*ctx.cast::<T>() };
    let unowned = unsafe { Channel::from_handle_ref(chan) };
    let mut handler: F = unsafe { instantiate_zst::<F>() };
    let res = handler(state, &unowned);
    dispatch_spawning_result::<MAX_CHILD_SLOTS, C>(port, slots, unowned.raw_handle(), res)
}
