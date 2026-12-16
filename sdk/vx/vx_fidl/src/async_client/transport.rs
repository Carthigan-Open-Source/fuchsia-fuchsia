// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verified non-generic FIDL v2 request-send, reply/event header validation,
//! and channel/port wait primitives.

use vx_async::{CHANNEL_WAIT_SIGNALS, PacketKind, arm_channel, cancel_slot};
use vx_fidl::server::close_handle_infos;
use vx_fidl::{AlignedBuf, check_rx_bounds, check_tx_bounds, decode_epitaph};
use vx_fidl_wire::{FIDL_EPITAPH_SIZE, FIDL_ORDINAL_EPITAPH, parse_header, write_header};
use vx_types::ZxTime;
use vx_zx::{
    AsHandleRef, Channel, HandleDisposition, HandleInfo, Port, Signals, Status,
    ZX_CHANNEL_READ_MAY_DISCARD,
};

use crate::types::{
    PendingCall, PollReply, PortWait, ReadReply, ReadReplyOutcome, ReplyLen, Txid,
    USERSPACE_TXID_MASK,
};

/// Allocate the next monotonic userspace FIDL two-way [`Txid`] in
/// `1..=0x7FFF_FFFF` ([`USERSPACE_TXID_MASK`]), wrapping `0x7FFF_FFFF -> 1`
/// and never returning `0` or colliding with kernel `zx_channel_call` txids.
#[curry::verified]
pub fn next_txid(counter: &mut u32) -> Txid {
    let mut next = counter.wrapping_add(1) & USERSPACE_TXID_MASK;
    if next == 0 {
        next = 1;
    }
    *counter = next;
    match Txid::new(next) {
        Some(id) => id,
        None => Txid::MIN,
    }
}

/// Validate a received FIDL v2 reply header in 8-byte-aligned `msg` against
/// `expected` (`txid`, `ordinal`) and `nhandles`.
///
/// - Valid 0-handle epitaph -> `Err(epitaph_status)` verbatim per RFC-0053
///   (including [`Status::NEXT`] and [`Status::SHOULD_WAIT`]).
/// - Epitaph carrying handles or corrupt header -> `Err(Status::INVALID_ARGS)`.
/// - Well-formed non-epitaph event (`txid == 0`) -> `Ok(ReadReplyOutcome::EventSkipped)`.
/// - Late reply to an earlier timed-out call (`0 < txid < expected.txid`,
///   prior to 31-bit wraparound) -> `Ok(ReadReplyOutcome::StaleSkipped)`.
/// - Bogus/never-issued reply `txid > expected.txid` -> `Err(Status::IO_INVALID)`.
/// - Matching `txid` with wrong `ordinal` -> `Err(Status::INVALID_ARGS)`.
/// - Matching `txid` and `ordinal` -> `Ok(ReadReplyOutcome::Ready)` for all
///   256 `dynamic_flags` values per RFC-0138.
#[curry::verified]
pub fn validate_reply_header(
    msg: &[u8],
    nhandles: usize,
    expected: &PendingCall,
) -> Result<ReadReplyOutcome, Status> {
    if let Some(epi_status) = decode_epitaph(msg) {
        return if nhandles == 0 { Err(epi_status) } else { Err(Status::INVALID_ARGS) };
    }
    let Some(hdr) = parse_header(msg) else {
        return Err(Status::INVALID_ARGS);
    };
    if hdr.ordinal.get() == FIDL_ORDINAL_EPITAPH {
        return Err(Status::INVALID_ARGS);
    }
    if hdr.txid == 0 {
        return Ok(ReadReplyOutcome::EventSkipped);
    }
    if hdr.txid < expected.txid.get() {
        return Ok(ReadReplyOutcome::StaleSkipped);
    }
    if hdr.txid > expected.txid.get() {
        return Err(Status::IO_INVALID);
    }
    if hdr.ordinal.get() == expected.ordinal {
        Ok(ReadReplyOutcome::Ready)
    } else {
        Err(Status::INVALID_ARGS)
    }
}

/// Validate a received FIDL v2 server event header in 8-byte-aligned `msg`
/// against `expected_ordinal` (`txid == 0`, non-zero non-epitaph ordinal),
/// propagating valid 0-handle RFC-0053 epitaphs verbatim as `Err(status)`.
///
/// Unlike [`validate_reply_header`], this check is intentionally strict: any
/// other message (including a late reply with `txid != 0` or a different event
/// ordinal) returns `Err(Status::INVALID_ARGS)`. The event-receive helpers are
/// designed for single-event waits on quiet/fresh channels (such as initial
/// `LogSink.OnInit`), not channels multiplexed with concurrent or timed-out
/// two-way calls.
#[curry::verified]
pub fn validate_event_header(
    msg: &[u8],
    nhandles: usize,
    expected_ordinal: u64,
) -> Result<(), Status> {
    if expected_ordinal == 0 || expected_ordinal == FIDL_ORDINAL_EPITAPH {
        return Err(Status::INVALID_ARGS);
    }
    if let Some(epi_status) = decode_epitaph(msg) {
        return if nhandles == 0 { Err(epi_status) } else { Err(Status::INVALID_ARGS) };
    }
    let Some(hdr) = parse_header(msg) else {
        return Err(Status::INVALID_ARGS);
    };
    if hdr.txid != 0 || hdr.ordinal.get() != expected_ordinal {
        return Err(Status::INVALID_ARGS);
    }
    Ok(())
}

/// Allocate a monotonic userspace [`Txid`], write the canonical FIDL v2 request
/// header into 8-byte-aligned `req_buf` (body at `req_buf[16..]`), and send via
/// `zx_channel_write_etc`.
///
/// On pre-syscall validation errors, `txid_counter` and `req_handles` are
/// untouched so caller RAII `Drop` closes moved handles cleanly. Once
/// `write_etc` runs, all [`vx_zx::HandleOp::Move`] slots are consumed and
/// cleared on both success and error.
#[curry::verified]
pub fn send_request(
    chan: &Channel,
    txid_counter: &mut u32,
    ordinal: u64,
    flexible: bool,
    req_buf: &mut [u8],
    req_handles: &mut [HandleDisposition<'_>],
) -> Result<Txid, Status> {
    check_tx_bounds(req_buf, ordinal, req_handles.len())?;
    let txid = next_txid(txid_counter);
    if !write_header(req_buf, txid.get(), ordinal, flexible) {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    chan.write_etc(req_buf, req_handles)?;
    Ok(txid)
}

/// Arm a one-shot `zx_object_wait_async` on `port` for `chan` waiting on
/// [`CHANNEL_WAIT_SIGNALS`] (`CHANNEL_READABLE | CHANNEL_PEER_CLOSED`).
#[curry::verified]
pub fn arm_reply_wait(chan: &Channel, port: &Port, key: u64) -> Result<(), Status> {
    arm_channel(port, chan, key)
}

/// Wait on a **dedicated** `port` until a `ZX_PKT_TYPE_SIGNAL_ONE` packet
/// matching `key` arrives (or `deadline` expires), returning its observed
/// [`Signals`].
///
/// **Dedicated-port precondition:** any packet on `port` with a different
/// `pkt_type` or `key` is discarded. Shared-port callers must use
/// [`arm_reply_wait`] + [`poll_reply`] in their own `vx_async` loop.
#[curry::verified]
pub fn wait_port_signal(port: &Port, key: u64, deadline: ZxTime) -> Result<Signals, Status> {
    loop {
        let pkt = port.wait(deadline)?;
        if PacketKind::from_raw(pkt.pkt_type) == PacketKind::SignalOne && pkt.key == key {
            return Ok(Signals::from_bits_retain(pkt.signal.observed));
        }
    }
}

#[curry::verified]
fn wait_on_port_once(chan: &Channel, wait: &PortWait<'_>) -> Result<bool, Status> {
    arm_reply_wait(chan, wait.port, wait.key)?;
    match wait_port_signal(wait.port, wait.key, wait.deadline) {
        Ok(observed) => Ok(observed.contains(Signals::CHANNEL_PEER_CLOSED)),
        Err(err) => {
            let _ = cancel_slot(wait.port, wait.key);
            Err(err)
        }
    }
}

#[curry::verified]
fn read_channel_etc_into(
    chan: &Channel,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
    may_discard: bool,
) -> Result<(), Status> {
    let options = if may_discard { ZX_CHANNEL_READ_MAY_DISCARD } else { 0 };
    let (nbytes, nhandles) =
        chan.read_etc_with_actual_options(options, resp_buf, resp_handles).into_result()?;
    if nbytes <= resp_buf.len()
        && nhandles <= resp_handles.len()
        && let (Ok(nb), Ok(nh)) = (u32::try_from(nbytes), u32::try_from(nhandles))
    {
        *out_len = ReplyLen::new(nb, nh);
        return Ok(());
    }
    close_handle_infos(resp_handles);
    Err(Status::INVALID_ARGS)
}

#[cold]
#[curry::verified]
fn recover_epitaph_may_discard(chan: &Channel) -> Status {
    let mut epi = AlignedBuf::<FIDL_EPITAPH_SIZE>::uninit();
    let epi_bytes = epi.as_zeroed_mut();
    if let Ok((FIDL_EPITAPH_SIZE, 0)) = chan.read_etc_may_discard(epi_bytes, &mut [])
        && let Some(epi_status) = decode_epitaph(epi_bytes)
    {
        return epi_status;
    }
    Status::BUFFER_TOO_SMALL
}

/// Non-blockingly discard any already-queued messages on `chan` prior to
/// sending a new single-in-flight request, propagating any valid 24-byte
/// zero-handle RFC-0053 epitaph verbatim.
#[curry::verified]
pub(crate) fn drain_queued_messages(chan: &Channel) -> Result<(), Status> {
    let mut epi = AlignedBuf::<FIDL_EPITAPH_SIZE>::uninit();
    let epi_bytes = epi.as_zeroed_mut();
    loop {
        match chan.read_etc_may_discard(epi_bytes, &mut []) {
            Ok((FIDL_EPITAPH_SIZE, 0)) => {
                if let Some(epi_status) = decode_epitaph(epi_bytes) {
                    return Err(epi_status);
                }
            }
            Ok(_) | Err(Status::BUFFER_TOO_SMALL) => {}
            Err(Status::SHOULD_WAIT) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
}

/// After an oversized message is discarded via `ZX_CHANNEL_READ_MAY_DISCARD`,
/// scan any remaining already-queued messages without blocking in case the
/// reply matching `expected` is already queued right behind the stray message.
/// Returns `Err(Status::BUFFER_TOO_SMALL)` once the queue is empty rather than
/// blocking until `deadline` (since the discarded message may have been the
/// matching reply itself).
#[cold]
#[curry::verified]
fn drain_after_discard_into(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<(), Status> {
    loop {
        match read_reply_matching_txid_may_discard_into(
            chan,
            expected,
            resp_buf,
            resp_handles,
            out_len,
        ) {
            Ok(ReadReplyOutcome::Ready) => return Ok(()),
            Ok(ReadReplyOutcome::EventSkipped | ReadReplyOutcome::StaleSkipped)
            | Err(Status::BUFFER_TOO_SMALL) => continue,
            Ok(ReadReplyOutcome::Pending) => return Err(Status::BUFFER_TOO_SMALL),
            Err(err) => return Err(err),
        }
    }
}

#[inline(always)]
fn read_reply_body(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
    may_discard: bool,
) -> Result<ReadReplyOutcome, Status> {
    *out_len = ReplyLen::ZERO;
    check_rx_bounds(resp_buf, expected.ordinal)?;
    let discard_on_read = may_discard && resp_buf.len() >= FIDL_EPITAPH_SIZE;
    match read_channel_etc_into(chan, resp_buf, resp_handles, out_len, discard_on_read) {
        Ok(()) => {}
        Err(Status::SHOULD_WAIT) => return Ok(ReadReplyOutcome::Pending),
        Err(Status::BUFFER_TOO_SMALL) if may_discard && resp_buf.len() < FIDL_EPITAPH_SIZE => {
            return Err(recover_epitaph_may_discard(chan));
        }
        Err(err) => return Err(err),
    }
    let len = *out_len;
    let res = match resp_buf.get(..len.byte_len()) {
        Some(msg) => validate_reply_header(msg, len.handle_len(), expected),
        None => Err(Status::INVALID_ARGS),
    };
    if res != Ok(ReadReplyOutcome::Ready) {
        *out_len = ReplyLen::ZERO;
        close_handle_infos(resp_handles);
    }
    res
}

/// Verified single-message receive core: reads one message via
/// `zx_channel_read_etc` and validates its FIDL v2 header against `expected`.
///
/// Resets `*out_len` to [`ReplyLen::ZERO`] unless returning `Ok(Ready)`.
/// Pass `resp_buf.len() >= FIDL_EPITAPH_SIZE` (24 bytes) to decode RFC-0053
/// epitaphs verbatim instead of receiving [`Status::BUFFER_TOO_SMALL`].
#[curry::verified]
pub fn read_reply_matching_txid_into(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<ReadReplyOutcome, Status> {
    read_reply_body(chan, expected, resp_buf, resp_handles, out_len, false)
}

/// Same as [`read_reply_matching_txid_into`], passing
/// `ZX_CHANNEL_READ_MAY_DISCARD` so oversized or excess-handle replies are
/// popped and closed by the kernel instead of wedging a borrowed channel.
///
/// When `resp_buf.len()` is smaller than [`FIDL_EPITAPH_SIZE`], a 24-byte
/// zero-handle RFC-0053 epitaph is still recovered via a small scratch read
/// before discarding. Because `ZX_CHANNEL_READ_MAY_DISCARD` drops oversized
/// messages without copying their headers, an unsolicited event or stale reply
/// exceeding `resp_buf` or `resp_handles` is discarded and reported as
/// `Err(Status::BUFFER_TOO_SMALL)` instead of being skipped.
#[curry::verified]
pub fn read_reply_matching_txid_may_discard_into(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<ReadReplyOutcome, Status> {
    read_reply_body(chan, expected, resp_buf, resp_handles, out_len, true)
}

#[curry::verified]
fn wait_channel_once(chan: &Channel, deadline: ZxTime) -> Result<bool, Status> {
    let observed = chan.wait_one(CHANNEL_WAIT_SIGNALS, deadline)?;
    Ok(observed.contains(Signals::CHANNEL_PEER_CLOSED))
}

#[inline(always)]
fn wait_for_reply_loop(
    chan: &Channel,
    expected: &PendingCall,
    deadline: ZxTime,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
    may_discard: bool,
) -> Result<(), Status> {
    let mut peer_closed_seen = false;
    loop {
        let outcome = if may_discard {
            match read_reply_matching_txid_may_discard_into(
                chan,
                expected,
                resp_buf,
                resp_handles,
                out_len,
            ) {
                Ok(outcome) => outcome,
                Err(Status::BUFFER_TOO_SMALL) => {
                    return drain_after_discard_into(
                        chan,
                        expected,
                        resp_buf,
                        resp_handles,
                        out_len,
                    );
                }
                Err(err) => return Err(err),
            }
        } else {
            read_reply_matching_txid_into(chan, expected, resp_buf, resp_handles, out_len)?
        };
        match outcome {
            ReadReplyOutcome::Ready => return Ok(()),
            ReadReplyOutcome::EventSkipped | ReadReplyOutcome::StaleSkipped => continue,
            ReadReplyOutcome::Pending => {
                if peer_closed_seen {
                    return Err(Status::PEER_CLOSED);
                }
            }
        }
        peer_closed_seen = wait_channel_once(chan, deadline)?;
    }
}

/// Wait for a reply matching `expected` via `zx_object_wait_one`, skipping
/// unsolicited events and stale replies, returning RFC-0053 epitaphs verbatim,
/// and draining queued messages before reporting [`Status::PEER_CLOSED`].
#[curry::verified]
pub fn wait_for_reply_into(
    chan: &Channel,
    expected: &PendingCall,
    deadline: ZxTime,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<(), Status> {
    wait_for_reply_loop(chan, expected, deadline, resp_buf, resp_handles, out_len, false)
}

/// Same as [`wait_for_reply_into`], passing `ZX_CHANNEL_READ_MAY_DISCARD` so
/// oversized or excess-handle messages are discarded instead of wedging `chan`.
///
/// If a discard occurs, any remaining already-queued messages are drained
/// without blocking so a matching reply sitting directly behind the discarded
/// message still succeeds; if none is queued, returns
/// `Err(Status::BUFFER_TOO_SMALL)` without blocking. See
/// [`read_reply_matching_txid_may_discard_into`] for epitaph recovery on
/// 16..24 byte buffers.
#[curry::verified]
pub fn wait_for_reply_may_discard_into(
    chan: &Channel,
    expected: &PendingCall,
    deadline: ZxTime,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<(), Status> {
    wait_for_reply_loop(chan, expected, deadline, resp_buf, resp_handles, out_len, true)
}

/// Wait for a reply matching `expected` on a **dedicated** [`Port`] via
/// [`arm_reply_wait`] + [`wait_port_signal`], canceling the observer via
/// `zx_port_cancel_key` (`vx_async::cancel_slot`) on timeout or error.
#[curry::verified]
pub fn wait_for_reply_on_port_into(
    chan: &Channel,
    wait: &PortWait<'_>,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<(), Status> {
    let mut peer_closed_seen = false;
    loop {
        match read_reply_matching_txid_into(chan, expected, resp_buf, resp_handles, out_len)? {
            ReadReplyOutcome::Ready => return Ok(()),
            ReadReplyOutcome::EventSkipped | ReadReplyOutcome::StaleSkipped => continue,
            ReadReplyOutcome::Pending => {
                if peer_closed_seen {
                    return Err(Status::PEER_CLOSED);
                }
            }
        }
        peer_closed_seen = wait_on_port_once(chan, wait)?;
    }
}

/// Non-blockingly read one FIDL v2 server event matching `expected_ordinal`
/// (`txid == 0`) from `chan`.
///
/// Returns `Ok(true)` with counts written to `out_len` when the event is ready,
/// `Ok(false)` when no message is queued (`Status::SHOULD_WAIT`), or
/// `Err(status)` on channel error, protocol error, or RFC-0053 epitaph
/// (disambiguated cleanly from `Ok(false)` even if an epitaph carries
/// `Status::SHOULD_WAIT`). Resets `*out_len` to [`ReplyLen::ZERO`] unless
/// returning `Ok(true)`. Pass `resp_buf.len() >= FIDL_EPITAPH_SIZE` (24 bytes)
/// to decode RFC-0053 epitaphs verbatim instead of receiving
/// [`Status::BUFFER_TOO_SMALL`]. Closes all received handles on error. Unlike
/// [`read_reply_matching_txid_into`], unrelated events and late replies are not
/// skipped and return `Err(Status::INVALID_ARGS)` (see [`validate_event_header`]).
#[curry::verified]
pub fn read_event_into(
    chan: &Channel,
    expected_ordinal: u64,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<bool, Status> {
    *out_len = ReplyLen::ZERO;
    check_rx_bounds(resp_buf, expected_ordinal)?;
    match read_channel_etc_into(chan, resp_buf, resp_handles, out_len, false) {
        Ok(()) => {}
        Err(Status::SHOULD_WAIT) => return Ok(false),
        Err(err) => return Err(err),
    }
    let len = *out_len;
    let res = match resp_buf.get(..len.byte_len()) {
        Some(msg) => validate_event_header(msg, len.handle_len(), expected_ordinal),
        None => Err(Status::INVALID_ARGS),
    };
    if let Err(err) = res {
        *out_len = ReplyLen::ZERO;
        close_handle_infos(resp_handles);
        return Err(err);
    }
    Ok(true)
}

/// Wait until `deadline` for a FIDL v2 server event matching `expected_ordinal`
/// on `chan` via `zx_object_wait_one`, checking any queued message or epitaph
/// before reporting [`Status::PEER_CLOSED`].
///
/// Unlike [`wait_for_reply_into`], this helper is strict: unrelated events and
/// non-zero `txid` messages are **not** skipped and instead close their handles
/// and return `Err(Status::INVALID_ARGS)` (see [`validate_event_header`]).
#[curry::verified]
pub fn wait_for_event_into(
    chan: &Channel,
    expected_ordinal: u64,
    deadline: ZxTime,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<(), Status> {
    let mut peer_closed_seen = false;
    loop {
        if read_event_into(chan, expected_ordinal, resp_buf, resp_handles, out_len)? {
            return Ok(());
        }
        if peer_closed_seen {
            return Err(Status::PEER_CLOSED);
        }
        let observed = chan.wait_one(CHANNEL_WAIT_SIGNALS, deadline)?;
        peer_closed_seen = observed.contains(Signals::CHANNEL_PEER_CLOSED);
    }
}

/// Wait for a FIDL v2 server event matching `expected_ordinal` on `chan` via a
/// **dedicated** [`Port`], checking any queued message or epitaph before
/// reporting [`Status::PEER_CLOSED`] and canceling the port observer on
/// timeout/error.
///
/// Unlike [`wait_for_reply_on_port_into`], this helper is strict: unrelated
/// events and non-zero `txid` messages are **not** skipped and instead close
/// their handles and return `Err(Status::INVALID_ARGS)` (see
/// [`validate_event_header`]).
#[curry::verified]
pub fn wait_for_event_on_port_into(
    chan: &Channel,
    wait: &PortWait<'_>,
    expected_ordinal: u64,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<(), Status> {
    let mut peer_closed_seen = false;
    loop {
        if read_event_into(chan, expected_ordinal, resp_buf, resp_handles, out_len)? {
            return Ok(());
        }
        if peer_closed_seen {
            return Err(Status::PEER_CLOSED);
        }
        peer_closed_seen = wait_on_port_once(chan, wait)?;
    }
}

/// Non-blockingly read one message from `chan` and validate its FIDL v2 header
/// against `expected`.
#[inline(always)]
pub fn read_reply_matching_txid(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
) -> Result<ReadReply, Status> {
    let mut len = ReplyLen::ZERO;
    match read_reply_matching_txid_into(chan, expected, resp_buf, resp_handles, &mut len)? {
        ReadReplyOutcome::Ready => Ok(ReadReply::Ready(len)),
        ReadReplyOutcome::Pending => Ok(ReadReply::Pending),
        ReadReplyOutcome::EventSkipped => Ok(ReadReply::EventSkipped),
        ReadReplyOutcome::StaleSkipped => Ok(ReadReply::StaleSkipped),
    }
}

/// Non-blockingly poll `chan` for a reply matching `expected`, automatically
/// draining any queued unsolicited events or stale replies.
#[inline(always)]
pub fn poll_reply(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
) -> Result<PollReply, Status> {
    let mut len = ReplyLen::ZERO;
    loop {
        match read_reply_matching_txid_into(chan, expected, resp_buf, resp_handles, &mut len)? {
            ReadReplyOutcome::Ready => return Ok(PollReply::Ready(len)),
            ReadReplyOutcome::EventSkipped | ReadReplyOutcome::StaleSkipped => continue,
            ReadReplyOutcome::Pending => return Ok(PollReply::Pending),
        }
    }
}

/// Wait for a matching two-way FIDL reply on `chan` until `deadline` using
/// `zx_object_wait_one`.
#[inline(always)]
pub fn wait_for_reply(
    chan: &Channel,
    expected: &PendingCall,
    deadline: ZxTime,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
) -> Result<ReplyLen, Status> {
    let mut len = ReplyLen::ZERO;
    wait_for_reply_into(chan, expected, deadline, resp_buf, resp_handles, &mut len)?;
    Ok(len)
}

/// Wait for a matching two-way FIDL reply on `chan` via a **dedicated** [`Port`].
///
/// On timeout or error, the one-shot `ZX_WAIT_ASYNC_ONCE` observer is canceled
/// via `zx_port_cancel_key`.
#[inline(always)]
pub fn wait_for_reply_on_port(
    chan: &Channel,
    port: &Port,
    key: u64,
    expected: &PendingCall,
    deadline: ZxTime,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
) -> Result<ReplyLen, Status> {
    let mut len = ReplyLen::ZERO;
    let wait = PortWait::new(port, key, deadline);
    wait_for_reply_on_port_into(chan, &wait, expected, resp_buf, resp_handles, &mut len)?;
    Ok(len)
}
