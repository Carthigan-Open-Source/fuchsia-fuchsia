// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Unified `#![no_std]` FIDL channel server dispatch over [`crate::FidlProtocol`]
//! and [`vx_async`].
//!
//! Provides a single generic channel-read, handle-transfer, validation, decode,
//! and handler-dispatch implementation shared by both stateless (`S = ()`) and
//! stateful servers, as well as [`service_receiver`] /
//! [`service_receiver_bounded`] `PacketReceiverFn` adapters for `vx_async` /
//! `vx_component::ServiceFs`.

use core::mem::MaybeUninit;
use vx_async::{PacketAction, ReceiverSlot};
use vx_zx::{AsHandleRef, Channel, HandleInfo, HandleRef, Port, Signals, Status};

use crate::{AlignedBuf, FidlProtocol};

/// Type-erased FIDL message dispatch callback invoked by [`dispatch_channel_msg_raw`]
/// after reading one message and its handles from `chan`.
pub type RawFidlDispatchFn = fn(HandleRef<'_>, &[u8], &mut [HandleInfo], *mut u8) -> PacketAction;

/// Close every remaining non-invalid handle in `handles`, clearing each slot's
/// handle field to [`vx_zx::NullableHandle::invalid()`] so subsequent drops
/// never double-close consumed handles.
#[curry::verified]
pub fn close_handle_infos(handles: &mut [HandleInfo]) {
    for slot in handles.iter_mut() {
        drop(slot.take_handle());
    }
}

/// Non-generic core of FIDL channel server dispatch, compiled and verified once
/// in `vx_fidl`.
///
/// 1. If `!observed.contains(Signals::CHANNEL_READABLE)`, returns
///    [`PacketAction::Close`] immediately with zero syscalls.
/// 2. Reads one message from `chan` into `msg_buf` and `handle_buf` via
///    `zx_channel_read_etc` (closing any previously valid handles in `handle_buf`).
///    On read error, returns [`PacketAction::Close`].
/// 3. Validates `nbytes <= msg_buf.len()` and `nhandles <= handle_buf.len()`;
///    if out of range, closes any handles in `handle_buf` and returns
///    [`PacketAction::Close`].
/// 4. Calls `dispatch(chan, msg, handles, ctx)` and then closes any unconsumed
///    handles remaining in `handle_buf[..nhandles]` via [`close_handle_infos`],
///    preventing both handle leaks and double-closes.
#[curry::verified]
pub fn dispatch_channel_msg_raw(
    chan: HandleRef<'_>,
    observed: Signals,
    msg_buf: &mut [MaybeUninit<u8>],
    handle_buf: &mut [HandleInfo],
    ctx: *mut u8,
    dispatch: RawFidlDispatchFn,
) -> PacketAction {
    if !observed.contains(Signals::CHANNEL_READABLE) {
        return PacketAction::Close;
    }
    // SAFETY: `chan` is a borrowed live channel handle valid for this call.
    let channel = unsafe { Channel::from_handle_ref(chan.as_handle_ref()) };
    let msg_cap = msg_buf.len();
    let Ok((nbytes, nhandles)) = channel.read_etc_uninit(msg_buf, handle_buf) else {
        return PacketAction::Close;
    };
    if nbytes > msg_cap || nhandles > handle_buf.len() {
        close_handle_infos(handle_buf);
        return PacketAction::Close;
    }
    // SAFETY: `read_etc_uninit` succeeded and initialized the first `nbytes <= msg_cap` bytes
    // of `msg_buf`.
    let msg = unsafe { core::slice::from_raw_parts(msg_buf.as_ptr() as *const u8, nbytes) };
    let Some(handles) = handle_buf.get_mut(..nhandles) else {
        close_handle_infos(handle_buf);
        return PacketAction::Close;
    };
    let action = dispatch(chan.as_handle_ref(), msg, handles, ctx);
    close_handle_infos(handles);
    action
}

struct TypedDispatchCtx<'a, S, F> {
    state: &'a mut S,
    handler: &'a mut F,
}

fn dispatch_typed<P, S, F>(
    chan: HandleRef<'_>,
    msg: &[u8],
    handles: &mut [HandleInfo],
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>,
{
    if ctx.is_null() {
        return PacketAction::Close;
    }
    let Some(req) = P::decode(chan.as_handle_ref(), msg, handles) else {
        return PacketAction::Close;
    };
    // SAFETY: `dispatch_channel_msg_with_buf` passes a valid non-null pointer to its
    // stack-allocated `TypedDispatchCtx<'_, S, F>` for the duration of `dispatch_channel_msg_raw`.
    let dctx = unsafe { &mut *(ctx as *mut TypedDispatchCtx<'_, S, F>) };
    let control = P::control_handle(chan.as_handle_ref());
    match (dctx.handler)(dctx.state, req, control) {
        Ok(()) => PacketAction::Rearm,
        Err(_) => PacketAction::Close,
    }
}

/// Read one FIDL request from `chan` into `msg_buf` (and `P::HandleBuf` via
/// `zx_channel_read_etc`), validate and decode it via `P::decode`, and invoke
/// `handler(state, req, control)`.
///
/// Returns [`PacketAction::Rearm`] if `handler` returns `Ok(())`, or
/// [`PacketAction::Close`] if the channel is not readable, reading fails,
/// validation/decoding fails, or `handler` returns `Err(_)`. All unconsumed
/// received handles are closed cleanly via RAII on every path.
pub fn dispatch_channel_msg_with_buf<P, S, F>(
    chan: HandleRef<'_>,
    observed: Signals,
    msg_buf: &mut [MaybeUninit<u8>],
    state: &mut S,
    handler: &mut F,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>,
{
    let mut handle_buf = P::init_handle_buf();
    let hslice = P::handle_buf_slice(&mut handle_buf);
    let mut dctx = TypedDispatchCtx { state, handler };
    dispatch_channel_msg_raw(
        chan,
        observed,
        msg_buf,
        hslice,
        (&mut dctx as *mut TypedDispatchCtx<'_, S, F>) as *mut u8,
        dispatch_typed::<P, S, F>,
    )
}

/// Allocate `P::MsgBuf` on the stack and dispatch one FIDL request from `chan`
/// via [`dispatch_channel_msg_with_buf`].
pub fn dispatch_channel_msg<P, S, F>(
    chan: HandleRef<'_>,
    observed: Signals,
    state: &mut S,
    handler: &mut F,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>,
{
    let mut msg_buf = MaybeUninit::<P::MsgBuf>::uninit();
    let msg_slice = P::msg_buf_bytes(&mut msg_buf);
    dispatch_channel_msg_with_buf::<P, S, F>(chan, observed, msg_slice, state, handler)
}

#[inline(always)]
fn instantiate_zst_handler<P, S, F>() -> F
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    const {
        assert!(
            core::mem::size_of::<F>() == 0,
            "vx_fidl::server::service_receiver requires a stateless (zero-sized) closure or fn item"
        );
    }
    // SAFETY: `F` is a zero-sized `Copy` closure/fn item (never an uninhabited type because
    // `service_receiver` can only be instantiated with a concrete callable `F`), and
    // `size_of::<F>() == 0` is enforced at compile time above.
    unsafe { MaybeUninit::<F>::zeroed().assume_init() }
}

fn dispatch_typed_zst<P, S, F>(
    chan: HandleRef<'_>,
    msg: &[u8],
    handles: &mut [HandleInfo],
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    if ctx.is_null() {
        return PacketAction::Close;
    }
    let Some(req) = P::decode(chan.as_handle_ref(), msg, handles) else {
        return PacketAction::Close;
    };
    // SAFETY: Caller guarantees non-null `ctx` points to a valid, uniquely borrowed `S`
    // for the duration of this call.
    let state: &mut S = unsafe { &mut *(ctx as *mut S) };
    let mut handler = instantiate_zst_handler::<P, S, F>();
    let control = P::control_handle(chan.as_handle_ref());
    match handler(state, req, control) {
        Ok(()) => PacketAction::Rearm,
        Err(_) => PacketAction::Close,
    }
}

fn dispatch_typed_zst_stateless<P, F>(
    chan: HandleRef<'_>,
    msg: &[u8],
    handles: &mut [HandleInfo],
    _ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut (), P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    let Some(req) = P::decode(chan.as_handle_ref(), msg, handles) else {
        return PacketAction::Close;
    };
    let mut unit = ();
    let mut handler = instantiate_zst_handler::<P, (), F>();
    let control = P::control_handle(chan.as_handle_ref());
    match handler(&mut unit, req, control) {
        Ok(()) => PacketAction::Rearm,
        Err(_) => PacketAction::Close,
    }
}

/// # Safety
///
/// If `ctx` is non-null, it must be properly aligned and point to a valid,
/// initialized `S` with exclusive mutable access for the duration of this call.
#[inline(always)]
unsafe fn invoke_service_receiver<P, S, F>(
    chan: HandleRef<'_>,
    observed: Signals,
    msg_buf: &mut [MaybeUninit<u8>],
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    if ctx.is_null() {
        return PacketAction::Close;
    }
    let mut handle_buf = P::init_handle_buf();
    let hslice = P::handle_buf_slice(&mut handle_buf);
    dispatch_channel_msg_raw(chan, observed, msg_buf, hslice, ctx, dispatch_typed_zst::<P, S, F>)
}

/// Safe stateless (`S = ()`) [`vx_async::PacketReceiverFn`] adapter for FIDL
/// protocol `P` and zero-sized handler `F`. Ignores `ctx`.
pub fn service_receiver_stateless<P, F>(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    _ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut (), P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    let mut msg_buf = MaybeUninit::<P::MsgBuf>::uninit();
    let msg_slice = P::msg_buf_bytes(&mut msg_buf);
    let mut handle_buf = P::init_handle_buf();
    let hslice = P::handle_buf_slice(&mut handle_buf);
    dispatch_channel_msg_raw(
        chan,
        observed,
        msg_slice,
        hslice,
        core::ptr::null_mut(),
        dispatch_typed_zst_stateless::<P, F>,
    )
}

/// Safe bounded-stack stateless (`S = ()`) [`vx_async::PacketReceiverFn`]
/// adapter using an explicit 8-byte-aligned stack receive buffer of
/// `MSG_BUF_CAP` bytes. Ignores `ctx`.
pub fn service_receiver_bounded_stateless<P, F, const MSG_BUF_CAP: usize>(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    _ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut (), P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    const {
        assert!(
            MSG_BUF_CAP >= 16 && (MSG_BUF_CAP & 7) == 0,
            "MSG_BUF_CAP must be at least 16 and 8-byte aligned"
        );
    }
    let mut msg_buf = AlignedBuf::<MSG_BUF_CAP>::uninit();
    let read_cap = if MSG_BUF_CAP < P::MAX_MSG_BYTES { MSG_BUF_CAP } else { P::MAX_MSG_BYTES };
    let Some(msg_slice) = msg_buf.as_uninit_bytes_mut().get_mut(..read_cap) else {
        return PacketAction::Close;
    };
    let mut handle_buf = P::init_handle_buf();
    let hslice = P::handle_buf_slice(&mut handle_buf);
    dispatch_channel_msg_raw(
        chan,
        observed,
        msg_slice,
        hslice,
        core::ptr::null_mut(),
        dispatch_typed_zst_stateless::<P, F>,
    )
}

/// Stateful FIDL channel receiver adapter for protocol `P`, state `S`, and
/// zero-sized handler `F`.
///
/// Reads into `P::MsgBuf` (`P::MAX_MSG_BYTES` bytes) and delegates to
/// [`dispatch_channel_msg_raw`].
///
/// # Safety
///
/// If `ctx` is non-null, it must be properly aligned and point to a valid,
/// initialized `S` with exclusive mutable access for the duration of this call.
pub unsafe fn service_receiver<P, S, F>(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    let mut msg_buf = MaybeUninit::<P::MsgBuf>::uninit();
    let msg_slice = P::msg_buf_bytes(&mut msg_buf);
    // SAFETY: Caller upholds the `ctx` precondition documented on `service_receiver`.
    unsafe { invoke_service_receiver::<P, S, F>(chan, observed, msg_slice, ctx) }
}

/// Bounded-stack stateful FIDL channel receiver adapter using an explicit
/// 8-byte-aligned stack receive buffer of `MSG_BUF_CAP` bytes (for protocols
/// with extensible FIDL tables whose `P::MAX_MSG_BYTES` exceeds the initial stack).
///
/// # Safety
///
/// If `ctx` is non-null, it must be properly aligned and point to a valid,
/// initialized `S` with exclusive mutable access for the duration of this call.
pub unsafe fn service_receiver_bounded<P, S, F, const MSG_BUF_CAP: usize>(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    chan: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    const {
        assert!(
            MSG_BUF_CAP >= 16 && (MSG_BUF_CAP & 7) == 0,
            "MSG_BUF_CAP must be at least 16 and 8-byte aligned"
        );
    }
    let mut msg_buf = AlignedBuf::<MSG_BUF_CAP>::uninit();
    let read_cap = if MSG_BUF_CAP < P::MAX_MSG_BYTES { MSG_BUF_CAP } else { P::MAX_MSG_BYTES };
    let Some(msg_slice) = msg_buf.as_uninit_bytes_mut().get_mut(..read_cap) else {
        return PacketAction::Close;
    };
    // SAFETY: Caller upholds the `ctx` precondition documented on `service_receiver_bounded`.
    unsafe { invoke_service_receiver::<P, S, F>(chan, observed, msg_slice, ctx) }
}
