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
use vx_core::instantiate_zst;
use vx_fidl_wire::{
    FIDL_DYNAMIC_FLAGS_FLEXIBLE, FIDL_FRAMEWORK_ERR_REPLY_SIZE, FIDL_FRAMEWORK_ERR_UNION_ORDINAL,
    FIDL_FRAMEWORK_ERR_UNKNOWN_METHOD, FIDL_HEADER_SIZE, FIDL_ORDINAL_EPITAPH, parse_header,
    write_union_inline,
};
use vx_zx::{AsHandleRef, Channel, HandleInfo, HandleRef, Port, Signals, Status};

use crate::{AlignedBuf, FidlProtocol, ProtocolOpenness, Responder};

/// Byte capacity of the cold RFC-0138 unknown-interaction drain buffer used
/// when an unknown flexible request exceeds a protocol's known-method `MsgBuf`.
///
/// `[INTENTIONAL_DIVERGENCE: #![no_std] bounded-stack RFC-0138 unknown-interaction drain caps oversized unknown flexible requests at 256 bytes and 8 handles (closing the channel cleanly without handle leaks if exceeded), contrasting with upstream Fuchsia heap-allocated 64 KiB / 64-handle buffers (`src/lib/fidl/rust/fidl/src/server.rs`), so verified servers remain within tight stack budgets.]`
pub const UNKNOWN_DRAIN_BYTES: usize = 256;

/// Handle capacity of the cold RFC-0138 unknown-interaction drain buffer used
/// when an unknown flexible request carries more handles than `P::MAX_HANDLES`.
///
/// See [`UNKNOWN_DRAIN_BYTES`] for the `[INTENTIONAL_DIVERGENCE]` rationale.
pub const UNKNOWN_DRAIN_HANDLES: usize = 8;

/// Type-erased FIDL message dispatch callback invoked by [`dispatch_channel_msg_raw`]
/// after reading one message and its handles from `chan`.
pub type RawFidlDispatchFn = fn(HandleRef<'_>, &[u8], &mut [HandleInfo], *mut u8) -> PacketAction;

/// Type-erased fallible FIDL message dispatch callback invoked by
/// [`try_dispatch_channel_msg_raw`]: returns `None` when decoding fails (or
/// `ctx` is null), `Some(Ok(()))` when handled, or `Some(Err(err))` on handler
/// failure.
pub type RawTryFidlDispatchFn =
    fn(HandleRef<'_>, &[u8], &mut [HandleInfo], *mut u8) -> Option<Result<(), Status>>;

const _: () = assert!(core::mem::size_of::<Option<Result<(), Status>>>() <= 8);

/// Close every remaining non-invalid handle in `handles`, clearing each slot's
/// handle field to [`vx_zx::NullableHandle::invalid()`] so subsequent drops
/// never double-close consumed handles.
#[curry::verified]
pub fn close_handle_infos(handles: &mut [HandleInfo]) {
    for slot in handles.iter_mut() {
        drop(slot.take_handle());
    }
}

struct CloseHandlesGuard<'a>(&'a mut [HandleInfo]);

impl Drop for CloseHandlesGuard<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        close_handle_infos(self.0);
    }
}

#[repr(C, align(8))]
struct AlignedHeader([u8; FIDL_HEADER_SIZE]);

#[inline(always)]
fn read_channel_msg_uninit<'m, 'h>(
    chan: HandleRef<'_>,
    msg_buf: &'m mut [MaybeUninit<u8>],
    handle_buf: &'h mut [HandleInfo],
) -> Result<(&'m [u8], &'h mut [HandleInfo]), Status> {
    // SAFETY: `chan` is a borrowed live channel handle valid for this call.
    let channel = unsafe { Channel::from_handle_ref(chan) };
    let msg_cap = msg_buf.len();
    let (nbytes, nhandles) = channel.read_etc_uninit(msg_buf, handle_buf)?;
    if nbytes > msg_cap || nhandles > handle_buf.len() {
        close_handle_infos(handle_buf);
        return Err(Status::INVALID_ARGS);
    }
    // SAFETY: `read_etc_uninit` succeeded and initialized the first `nbytes <= msg_cap` bytes
    // of `msg_buf`.
    let msg = unsafe { core::slice::from_raw_parts(msg_buf.as_ptr().cast::<u8>(), nbytes) };
    let Some(handles) = handle_buf.get_mut(..nhandles) else {
        close_handle_infos(handle_buf);
        return Err(Status::INVALID_ARGS);
    };
    Ok((msg, handles))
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
    let Ok((msg, handles)) = read_channel_msg_uninit(chan.as_handle_ref(), msg_buf, handle_buf)
    else {
        return PacketAction::Close;
    };
    let guard = CloseHandlesGuard(handles);
    dispatch(chan.as_handle_ref(), msg, guard.0, ctx)
}

/// Decode an RFC-0138 [`FidlProtocol::OPENNESS_TABLE`] pointer into
/// `(openness, known_ordinals)`.
///
/// # Safety
///
/// `openness_table` must be non-null and point to a `'static` `[u64]` table
/// formatted as `[openness_tag, count, ord_0, ..., ord_{count-1}]`.
#[inline(always)]
unsafe fn decode_openness_table<'a>(openness_table: *const u64) -> (ProtocolOpenness, &'a [u64]) {
    if openness_table.is_null() {
        return (ProtocolOpenness::Closed, &[]);
    }
    // SAFETY: Caller guarantees `openness_table` points to `[openness_tag, count, ord_0..]`.
    let tag = unsafe { *openness_table };
    // SAFETY: Element 1 holds `count` (number of following `u64` ordinals).
    let count = unsafe { *openness_table.add(1) } as usize;
    let openness = match tag {
        1 => ProtocolOpenness::Ajar,
        2 => ProtocolOpenness::Open,
        _ => ProtocolOpenness::Closed,
    };
    let ordinals = if count == 0 {
        &[]
    } else {
        // SAFETY: Caller guarantees `count` initialized `u64` ordinals follow index 1.
        unsafe { core::slice::from_raw_parts(openness_table.add(2), count) }
    };
    (openness, ordinals)
}

#[curry::verified]
fn parse_unknown_flexible_header(msg: &[u8]) -> Option<(u32, u64)> {
    let hdr_bytes = msg.get(..FIDL_HEADER_SIZE)?;
    let mut aligned_hdr = AlignedHeader([0u8; FIDL_HEADER_SIZE]);
    aligned_hdr.0.copy_from_slice(hdr_bytes);
    let hdr = parse_header(&aligned_hdr.0)?;
    let ordinal = hdr.ordinal.get();
    if ordinal == FIDL_ORDINAL_EPITAPH || (hdr.dynamic_flags & FIDL_DYNAMIC_FLAGS_FLEXIBLE) == 0 {
        return None;
    }
    Some((hdr.txid, ordinal))
}

#[repr(C, align(8))]
struct AlignedReply([u8; FIDL_FRAMEWORK_ERR_REPLY_SIZE]);

#[curry::verified]
fn send_unknown_method_reply(chan: HandleRef<'_>, txid: u32, ordinal: u64) -> PacketAction {
    let mut reply_buf = AlignedReply([0u8; FIDL_FRAMEWORK_ERR_REPLY_SIZE]);
    if !write_union_inline(
        &mut reply_buf.0,
        FIDL_HEADER_SIZE,
        FIDL_FRAMEWORK_ERR_UNION_ORDINAL,
        FIDL_FRAMEWORK_ERR_UNKNOWN_METHOD as u32,
        0,
    ) {
        return PacketAction::Close;
    }
    match Responder::new(chan, txid, ordinal).write_and_send(true, &mut reply_buf.0, &mut []) {
        Ok(()) => PacketAction::Rearm,
        Err(_) => PacketAction::Close,
    }
}

/// Handle an unrecognized request on a non-closed (`Ajar` or `Open`) protocol
/// per RFC-0138 (`0138_handling_unknown_interactions.md`).
///
/// - Rejects truncated/malformed FIDL v2 headers, zero/epitaph ordinals, known
///   ordinals in `openness_table` (malformed known-method requests), and unknown
///   strict requests (`(dynamic_flags & FLEXIBLE) == 0`) with [`PacketAction::Close`].
/// - Accepts unknown flexible one-way (`txid == 0`) requests on `Ajar`/`Open`
///   with [`PacketAction::Rearm`].
/// - On unknown flexible two-way (`txid != 0`) requests: closes on `Ajar`, or
///   sends the exact 32-byte RFC-0138 `FrameworkErr::UnknownMethod` (`-2i32`)
///   reply and returns [`PacketAction::Rearm`] on `Open`.
///
/// `[INTENTIONAL_DIVERGENCE: Curry's #![no_std] transport handles unknown flexible interactions directly (accepting one-way calls, replying FrameworkErr::UnknownMethod on two-way calls, and closing attached handles) without invoking a user-level unknown-method callback (contrasting with upstream RFC-0138 / server_suite kOnReceivedUnknownMethod), keeping generated <Proto>Request enums exhaustive with zero overhead on existing servers.]`
///
/// # Safety
///
/// `openness_table` must be a valid [`FidlProtocol::OPENNESS_TABLE`] pointer
/// (`[openness_tag, count, ord_0, ..., ord_{count-1}]`).
#[curry::verified]
pub unsafe fn handle_unknown_request_non_closed(
    openness_table: *const u64,
    chan: HandleRef<'_>,
    msg: &[u8],
) -> PacketAction {
    // SAFETY: Caller upholds the `OPENNESS_TABLE` invariant.
    let (openness, known_ordinals) = unsafe { decode_openness_table(openness_table) };
    let Some((txid, ordinal)) = parse_unknown_flexible_header(msg) else {
        return PacketAction::Close;
    };
    for &known in known_ordinals {
        if known == ordinal {
            return PacketAction::Close;
        }
    }
    if txid == 0 {
        return match openness {
            ProtocolOpenness::Ajar | ProtocolOpenness::Open => PacketAction::Rearm,
            ProtocolOpenness::Closed => PacketAction::Close,
        };
    }
    if openness != ProtocolOpenness::Open {
        return PacketAction::Close;
    }
    send_unknown_method_reply(chan, txid, ordinal)
}

#[cold]
#[curry::verified]
fn read_and_drain_unknown_header_status(
    chan: HandleRef<'_>,
    hdr_out: &mut [u8; FIDL_HEADER_SIZE],
) -> Result<(), Status> {
    let mut msg_buf = AlignedBuf::<UNKNOWN_DRAIN_BYTES>::uninit();
    let mut handle_buf = [const { HandleInfo::invalid() }; UNKNOWN_DRAIN_HANDLES];
    // SAFETY: `chan` is a borrowed live channel handle valid for this call.
    let channel = unsafe { Channel::from_handle_ref(chan.as_handle_ref()) };
    let (nbytes, nhandles) =
        channel.read_etc_uninit(msg_buf.as_uninit_bytes_mut(), &mut handle_buf)?;
    let res = if nbytes > UNKNOWN_DRAIN_BYTES || nhandles > UNKNOWN_DRAIN_HANDLES {
        Err(Status::BUFFER_TOO_SMALL)
    } else if nbytes < FIDL_HEADER_SIZE {
        Err(Status::INVALID_ARGS)
    } else {
        // SAFETY: `read_etc_uninit` succeeded and initialized at least `FIDL_HEADER_SIZE` bytes.
        let s = unsafe { core::slice::from_raw_parts(msg_buf.as_mut_ptr(), FIDL_HEADER_SIZE) };
        hdr_out.copy_from_slice(s);
        Ok(())
    };
    if let Some(hs) = handle_buf.get_mut(..nhandles) {
        close_handle_infos(hs);
    } else {
        close_handle_infos(&mut handle_buf);
    }
    res
}

/// Non-generic cold drain helper that reads one oversized message (up to
/// [`UNKNOWN_DRAIN_BYTES`] / [`UNKNOWN_DRAIN_HANDLES`]) from `chan`,
/// immediately closes all received handles, and copies the 16-byte FIDL v2
/// header into `hdr_out` (zero `SRET`).
#[cold]
#[curry::verified]
pub fn read_and_drain_unknown_header(
    chan: HandleRef<'_>,
    hdr_out: &mut [u8; FIDL_HEADER_SIZE],
) -> bool {
    read_and_drain_unknown_header_status(chan, hdr_out).is_ok()
}

/// Non-generic cold handler for `ZX_ERR_BUFFER_TOO_SMALL` on `Ajar` / `Open`
/// protocols: drains up to [`UNKNOWN_DRAIN_BYTES`] / [`UNKNOWN_DRAIN_HANDLES`],
/// closes all received handles, and dispatches the header through
/// [`handle_unknown_request_non_closed`].
///
/// # Safety
///
/// `openness_table` must satisfy the [`handle_unknown_request_non_closed`] precondition.
#[cold]
#[curry::verified]
pub unsafe fn drain_oversized_unknown_non_closed(
    openness_table: *const u64,
    chan: HandleRef<'_>,
) -> PacketAction {
    let mut hdr = AlignedHeader([0u8; FIDL_HEADER_SIZE]);
    if read_and_drain_unknown_header_status(chan.as_handle_ref(), &mut hdr.0).is_err() {
        return PacketAction::Close;
    }
    // SAFETY: Caller upholds the `OPENNESS_TABLE` invariant, and `hdr.0` is 8-byte aligned.
    unsafe { handle_unknown_request_non_closed(openness_table, chan, &hdr.0) }
}

#[curry::verified]
fn read_channel_msg_packed(
    chan: HandleRef<'_>,
    msg_buf: &mut [MaybeUninit<u8>],
    handle_buf: &mut [HandleInfo],
) -> Result<u64, Status> {
    let (msg, handles) = read_channel_msg_uninit(chan, msg_buf, handle_buf)?;
    let (Ok(nb), Ok(nh)) = (u32::try_from(msg.len()), u32::try_from(handles.len())) else {
        close_handle_infos(handles);
        return Err(Status::INVALID_ARGS);
    };
    Ok((nb as u64) | ((nh as u64) << 32))
}

/// Non-generic core of FIDL channel server dispatch for `Ajar` / `Open`
/// protocols (all 8 parameters fit in AArch64 `x0..x7` with zero stack args).
///
/// `caps` packs `msg_cap` in the low 32 bits and `handle_cap` in the high 32
/// bits. Identical to [`dispatch_channel_msg_raw`] on the fast path, plus:
/// - If `zx_channel_read_etc` returns `ZX_ERR_BUFFER_TOO_SMALL`, delegates to
///   [`drain_oversized_unknown_non_closed`] (up to [`UNKNOWN_DRAIN_BYTES`] /
///   [`UNKNOWN_DRAIN_HANDLES`]).
/// - If `dispatch` returns [`PacketAction::Close`], delegates to
///   [`handle_unknown_request_non_closed`] (returning `Close` for any known
///   ordinal in `openness_table` and handling unknown flexible interactions per
///   RFC-0138 without adding any instructions to thin `dispatch_typed*` thunks).
///
/// # Safety
///
/// - `msg_ptr` must be valid for writing `caps as u32` `MaybeUninit<u8>` bytes.
/// - `handle_ptr` must be valid for reading/writing `(caps >> 32) as u32`
///   initialized `HandleInfo` slots (may be dangling when `handle_cap == 0`).
/// - `openness_table` must satisfy the [`handle_unknown_request_non_closed`] precondition.
#[curry::verified]
pub unsafe fn dispatch_channel_msg_raw_open(
    chan: HandleRef<'_>,
    observed: Signals,
    msg_ptr: *mut MaybeUninit<u8>,
    handle_ptr: *mut HandleInfo,
    caps: u64,
    ctx: *mut u8,
    dispatch: RawFidlDispatchFn,
    openness_table: *const u64,
) -> PacketAction {
    if !observed.contains(Signals::CHANNEL_READABLE) {
        return PacketAction::Close;
    }
    let msg_cap = (caps as u32) as usize;
    let handle_cap = ((caps >> 32) as u32) as usize;
    // SAFETY: Caller guarantees `msg_ptr` is valid for `msg_cap` bytes.
    let msg_buf = unsafe { core::slice::from_raw_parts_mut(msg_ptr, msg_cap) };
    // SAFETY: Caller guarantees `handle_ptr` is valid for `handle_cap` `HandleInfo` slots.
    let handle_buf = if handle_cap == 0 {
        &mut []
    } else {
        unsafe { core::slice::from_raw_parts_mut(handle_ptr, handle_cap) }
    };
    let packed = match read_channel_msg_packed(chan.as_handle_ref(), msg_buf, handle_buf) {
        Ok(packed) => packed,
        Err(Status::BUFFER_TOO_SMALL) => {
            // SAFETY: Caller upholds the `OPENNESS_TABLE` invariant.
            return unsafe { drain_oversized_unknown_non_closed(openness_table, chan) };
        }
        Err(_) => return PacketAction::Close,
    };
    let nbytes = ((packed as u32) as usize).min(msg_buf.len());
    let nhandles = ((packed >> 32) as usize).min(handle_buf.len());
    // SAFETY: `read_channel_msg_packed` initialized the first `nbytes <= msg_buf.len()` bytes.
    let msg = unsafe { core::slice::from_raw_parts(msg_buf.as_ptr().cast::<u8>(), nbytes) };
    let guard = CloseHandlesGuard(&mut handle_buf[..nhandles]);
    let mut action = dispatch(chan.as_handle_ref(), msg, guard.0, ctx);
    if action == PacketAction::Close {
        // SAFETY: Caller upholds the `OPENNESS_TABLE` invariant.
        action =
            unsafe { handle_unknown_request_non_closed(openness_table, chan.as_handle_ref(), msg) };
    }
    drop(guard);
    action
}

#[inline(always)]
fn pack_dispatch_caps(msg_len: usize, handle_len: usize) -> u64 {
    ((msg_len as u32) as u64) | (((handle_len as u32) as u64) << 32)
}

#[inline(always)]
fn openness_table_ptr<P: FidlProtocol>() -> *const u64 {
    const {
        assert!(
            P::OPENNESS_TABLE.len() >= 2
                && (P::OPENNESS_TABLE[1] as usize) == P::OPENNESS_TABLE.len() - 2,
            "FidlProtocol::OPENNESS_TABLE must encode [openness_tag, count, ord_0, ...]",
        );
    }
    P::OPENNESS_TABLE.as_ptr()
}

/// Handle an unrecognized request for FIDL protocol `P` per RFC-0138, safely
/// validating `P::OPENNESS_TABLE` at compile time before delegating to
/// [`handle_unknown_request_non_closed`].
#[inline(always)]
pub fn handle_unknown_request<P: FidlProtocol>(chan: HandleRef<'_>, msg: &[u8]) -> PacketAction {
    // SAFETY: `openness_table_ptr::<P>()` validates `P::OPENNESS_TABLE`'s layout at compile time.
    unsafe { handle_unknown_request_non_closed(openness_table_ptr::<P>(), chan, msg) }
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
/// Returns [`PacketAction::Rearm`] if `handler` returns `Ok(())` (or if an
/// `Ajar`/`Open` protocol accepts an RFC-0138 unknown flexible request), or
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
    if const { matches!(P::OPENNESS, ProtocolOpenness::Closed) } {
        dispatch_channel_msg_raw(
            chan,
            observed,
            msg_buf,
            hslice,
            (&mut dctx as *mut TypedDispatchCtx<'_, S, F>) as *mut u8,
            dispatch_typed::<P, S, F>,
        )
    } else {
        // SAFETY: `msg_buf` and `hslice` are valid writable slices for their lengths, and
        // `openness_table_ptr::<P>()` validates `P::OPENNESS_TABLE`'s layout at compile time.
        unsafe {
            dispatch_channel_msg_raw_open(
                chan,
                observed,
                msg_buf.as_mut_ptr(),
                hslice.as_mut_ptr(),
                pack_dispatch_caps(msg_buf.len(), hslice.len()),
                (&mut dctx as *mut TypedDispatchCtx<'_, S, F>) as *mut u8,
                dispatch_typed::<P, S, F>,
                openness_table_ptr::<P>(),
            )
        }
    }
}

#[cold]
#[curry::verified]
unsafe fn try_drain_oversized_unknown(
    openness_table: *const u64,
    chan: HandleRef<'_>,
) -> Result<bool, Status> {
    if openness_table.is_null() {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    let mut hdr = AlignedHeader([0u8; FIDL_HEADER_SIZE]);
    read_and_drain_unknown_header_status(chan.as_handle_ref(), &mut hdr.0)?;
    // SAFETY: Caller upholds the `OPENNESS_TABLE` invariant, and `hdr.0` is 8-byte aligned.
    match unsafe { handle_unknown_request_non_closed(openness_table, chan, &hdr.0) } {
        PacketAction::Rearm => Ok(true),
        PacketAction::Close | PacketAction::Stop => Err(Status::NOT_SUPPORTED),
    }
}

/// Non-generic core of [`try_dispatch_channel_msg_with_buf`], compiled and
/// verified once in `vx_fidl` (all 8 scalar arguments fit in AArch64 `x0..x7`).
///
/// Pass `core::ptr::null()` for `openness_table` on `Closed` protocols, or a
/// valid [`FidlProtocol::OPENNESS_TABLE`] pointer on `Ajar`/`Open` protocols.
///
/// # Safety
///
/// If non-null, `openness_table` must satisfy the
/// [`handle_unknown_request_non_closed`] precondition.
#[curry::verified]
pub unsafe fn try_dispatch_channel_msg_raw(
    chan: HandleRef<'_>,
    msg_buf: &mut [MaybeUninit<u8>],
    handle_buf: &mut [HandleInfo],
    ctx: *mut u8,
    dispatch: RawTryFidlDispatchFn,
    openness_table: *const u64,
) -> Result<bool, Status> {
    let packed = match read_channel_msg_packed(chan.as_handle_ref(), msg_buf, handle_buf) {
        Ok(packed) => packed,
        Err(Status::SHOULD_WAIT) => return Ok(false),
        Err(Status::BUFFER_TOO_SMALL) => {
            // SAFETY: Caller guarantees `openness_table` is null or valid.
            return unsafe { try_drain_oversized_unknown(openness_table, chan) };
        }
        Err(err) => return Err(err),
    };
    let nbytes = ((packed as u32) as usize).min(msg_buf.len());
    let nhandles = ((packed >> 32) as usize).min(handle_buf.len());
    // SAFETY: `read_channel_msg_packed` initialized the first `nbytes <= msg_buf.len()` bytes.
    let msg = unsafe { core::slice::from_raw_parts(msg_buf.as_ptr().cast::<u8>(), nbytes) };
    let guard = CloseHandlesGuard(&mut handle_buf[..nhandles]);
    let res = match dispatch(chan.as_handle_ref(), msg, guard.0, ctx) {
        Some(Ok(())) => Ok(true),
        Some(Err(err)) => Err(err),
        // SAFETY: Caller guarantees non-null `openness_table` is valid.
        None if !openness_table.is_null()
            && unsafe {
                handle_unknown_request_non_closed(openness_table, chan.as_handle_ref(), msg)
            } == PacketAction::Rearm =>
        {
            Ok(true)
        }
        None => Err(Status::NOT_SUPPORTED),
    };
    drop(guard);
    res
}

fn dispatch_typed_try<P, S, F>(
    chan: HandleRef<'_>,
    msg: &[u8],
    handles: &mut [HandleInfo],
    ctx: *mut u8,
) -> Option<Result<(), Status>>
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>,
{
    if ctx.is_null() {
        return None;
    }
    let req = P::decode(chan.as_handle_ref(), msg, handles)?;
    // SAFETY: `try_dispatch_channel_msg_with_buf` passes a valid non-null pointer to its
    // stack-allocated `TypedDispatchCtx<'_, S, F>` for the duration of
    // `try_dispatch_channel_msg_raw`.
    let dctx = unsafe { &mut *(ctx as *mut TypedDispatchCtx<'_, S, F>) };
    let control = P::control_handle(chan.as_handle_ref());
    Some((dctx.handler)(dctx.state, req, control))
}

/// Non-blockingly read and dispatch one FIDL request from `chan` into 8-byte-aligned
/// `msg_buf` (and `P::HandleBuf`), distinguishing an empty channel from fatal errors.
///
/// - `Ok(false)`: no message queued (`Status::SHOULD_WAIT`).
/// - `Ok(true)`: request decoded and handled, or an `Ajar`/`Open` protocol accepted an
///   RFC-0138 unknown flexible request (draining up to [`UNKNOWN_DRAIN_BYTES`] /
///   [`UNKNOWN_DRAIN_HANDLES`] when oversized).
/// - `Err(err)`: terminal error (channel read error including `Status::BUFFER_TOO_SMALL`
///   when an oversized message exceeds [`UNKNOWN_DRAIN_BYTES`] / [`UNKNOWN_DRAIN_HANDLES`],
///   handler error, or unknown strict/malformed request / rejected RFC-0138 reply returning
///   `Status::NOT_SUPPORTED`). Callers must close `chan` on any `Err`, because a message
///   exceeding the drain cap remains queued at the head of the channel.
///
/// All unconsumed received handles are closed cleanly on every exit path.
#[inline(always)]
pub fn try_dispatch_channel_msg_with_buf<P, S, F>(
    chan: HandleRef<'_>,
    msg_buf: &mut [MaybeUninit<u8>],
    state: &mut S,
    handler: &mut F,
) -> Result<bool, Status>
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>,
{
    let mut handle_buf = P::init_handle_buf();
    let hslice = P::handle_buf_slice(&mut handle_buf);
    let mut dctx = TypedDispatchCtx { state, handler };
    let table = if const { matches!(P::OPENNESS, ProtocolOpenness::Closed) } {
        core::ptr::null()
    } else {
        openness_table_ptr::<P>()
    };
    // SAFETY: `table` is either null (`Closed`) or validated at compile time by
    // `openness_table_ptr::<P>()`.
    unsafe {
        try_dispatch_channel_msg_raw(
            chan,
            msg_buf,
            hslice,
            (&mut dctx as *mut TypedDispatchCtx<'_, S, F>) as *mut u8,
            dispatch_typed_try::<P, S, F>,
            table,
        )
    }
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

/// # Safety
///
/// `F` must be inhabited and carry no unfulfilled construction safety invariant
/// (see [`vx_core::instantiate_zst`]).
#[inline(always)]
unsafe fn instantiate_zst_handler<P, S, F>() -> F
where
    P: FidlProtocol,
    F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    // SAFETY: Forwarded from caller; `instantiate_zst` enforces `size_of::<F>() == 0`.
    unsafe { instantiate_zst::<F>() }
}

/// # Safety
///
/// `F` must satisfy [`instantiate_zst_handler`]'s precondition, and non-null `ctx`
/// must point to a valid, uniquely borrowed `S` for the duration of this call.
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
    // SAFETY: Caller of `invoke_service_receiver` guarantees non-null `ctx` points to a
    // valid, uniquely borrowed `S` and `F` is inhabited with no unfulfilled invariant.
    let state: &mut S = unsafe { &mut *(ctx as *mut S) };
    let mut handler = unsafe { instantiate_zst_handler::<P, S, F>() };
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
    // SAFETY: Caller of `service_receiver_{,bounded_}stateless` guarantees `F` is
    // inhabited with no unfulfilled construction safety invariant.
    let mut handler = unsafe { instantiate_zst_handler::<P, (), F>() };
    let control = P::control_handle(chan.as_handle_ref());
    match handler(&mut unit, req, control) {
        Ok(()) => PacketAction::Rearm,
        Err(_) => PacketAction::Close,
    }
}

/// # Safety
///
/// - `F` must be inhabited and carry no unfulfilled construction safety
///   invariant (for example, a closure or function item previously witnessed by
///   value; see [`vx_core::instantiate_zst`]).
/// - If `ctx` is non-null, it must be properly aligned and point to a valid,
///   initialized `S` with exclusive mutable access for the duration of this call.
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
    if const { matches!(P::OPENNESS, ProtocolOpenness::Closed) } {
        let mut handle_buf = P::init_handle_buf();
        let hslice = P::handle_buf_slice(&mut handle_buf);
        dispatch_channel_msg_raw(
            chan,
            observed,
            msg_buf,
            hslice,
            ctx,
            dispatch_typed_zst::<P, S, F>,
        )
    } else {
        // `handle_buf` starts with all `HandleInfo::invalid()` slots; `dispatch_channel_msg_raw_open`
        // closes and clears every received handle via `CloseHandlesGuard` on both normal return and
        // unwind, so `ManuallyDrop` avoids emitting N redundant `HandleInfo::sealed_drop` calls in
        // thin generic server thunks while preserving 100% RAII / unwind safety.
        let mut handle_buf = core::mem::ManuallyDrop::new(P::init_handle_buf());
        let hslice = P::handle_buf_slice(&mut handle_buf);
        // SAFETY: `msg_buf` and `hslice` are valid writable slices for their lengths, and
        // `openness_table_ptr::<P>()` validates `P::OPENNESS_TABLE`'s layout at compile time.
        unsafe {
            dispatch_channel_msg_raw_open(
                chan,
                observed,
                msg_buf.as_mut_ptr(),
                hslice.as_mut_ptr(),
                pack_dispatch_caps(msg_buf.len(), hslice.len()),
                ctx,
                dispatch_typed_zst::<P, S, F>,
                openness_table_ptr::<P>(),
            )
        }
    }
}

/// Stateless (`S = ()`) [`vx_async::PacketReceiverFn`] adapter for FIDL
/// protocol `P` and zero-sized handler `F`. Ignores `ctx`.
///
/// # Safety
///
/// `F` must be inhabited and carry no unfulfilled construction safety invariant
/// (for example, a closure or function item previously witnessed by value; see
/// [`vx_core::instantiate_zst`]).
pub unsafe fn service_receiver_stateless<P, F>(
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
    if const { matches!(P::OPENNESS, ProtocolOpenness::Closed) } {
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
    } else {
        let mut handle_buf = core::mem::ManuallyDrop::new(P::init_handle_buf());
        let hslice = P::handle_buf_slice(&mut handle_buf);
        // SAFETY: `msg_slice` and `hslice` are valid writable slices for their lengths, and
        // `openness_table_ptr::<P>()` validates `P::OPENNESS_TABLE`'s layout at compile time.
        unsafe {
            dispatch_channel_msg_raw_open(
                chan,
                observed,
                msg_slice.as_mut_ptr(),
                hslice.as_mut_ptr(),
                pack_dispatch_caps(msg_slice.len(), hslice.len()),
                core::ptr::null_mut(),
                dispatch_typed_zst_stateless::<P, F>,
                openness_table_ptr::<P>(),
            )
        }
    }
}

/// Bounded-stack stateless (`S = ()`) [`vx_async::PacketReceiverFn`] adapter
/// using an explicit 8-byte-aligned stack receive buffer of `MSG_BUF_CAP`
/// bytes. Ignores `ctx`.
///
/// # Safety
///
/// `F` must be inhabited and carry no unfulfilled construction safety invariant
/// (for example, a closure or function item previously witnessed by value; see
/// [`vx_core::instantiate_zst`]).
pub unsafe fn service_receiver_bounded_stateless<P, F, const MSG_BUF_CAP: usize>(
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
    if const { matches!(P::OPENNESS, ProtocolOpenness::Closed) } {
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
    } else {
        let mut handle_buf = core::mem::ManuallyDrop::new(P::init_handle_buf());
        let hslice = P::handle_buf_slice(&mut handle_buf);
        // SAFETY: `msg_slice` and `hslice` are valid writable slices for their lengths, and
        // `openness_table_ptr::<P>()` validates `P::OPENNESS_TABLE`'s layout at compile time.
        unsafe {
            dispatch_channel_msg_raw_open(
                chan,
                observed,
                msg_slice.as_mut_ptr(),
                hslice.as_mut_ptr(),
                pack_dispatch_caps(msg_slice.len(), hslice.len()),
                core::ptr::null_mut(),
                dispatch_typed_zst_stateless::<P, F>,
                openness_table_ptr::<P>(),
            )
        }
    }
}

/// Stateful FIDL channel receiver adapter for protocol `P`, state `S`, and
/// zero-sized handler `F`.
///
/// Reads into `P::MsgBuf` (`P::MAX_MSG_BYTES` bytes) and delegates to
/// [`dispatch_channel_msg_raw`].
///
/// # Safety
///
/// - `F` must be inhabited and carry no unfulfilled construction safety
///   invariant (see [`vx_core::instantiate_zst`]).
/// - If `ctx` is non-null, it must be properly aligned and point to a valid,
///   initialized `S` with exclusive mutable access for the duration of this call.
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
/// - `F` must be inhabited and carry no unfulfilled construction safety
///   invariant (see [`vx_core::instantiate_zst`]).
/// - If `ctx` is non-null, it must be properly aligned and point to a valid,
///   initialized `S` with exclusive mutable access for the duration of this call.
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
