// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Non-blocking `Port`- and fiber-backed two-way FIDL v2 client runtime
//! (`//sdk/vx/vx_fidl:vx_fidl_async_client`).
//!
//! Mirroring upstream Fuchsia's single-threaded `fidl::client::Client`, this
//! crate enables components such as `process_launcher` (`ldsvc.LoadObject`) and
//! hosted `visor` components to perform two-way FIDL transactions without ever
//! blocking the host OS thread in `zx_channel_call`.
//!
//! # Execution Modes
//!
//! 1. **Cooperative fiber mode** ([`wait_for_reply`], [`AsyncClient::call`]):
//!    writes via `zx_channel_write_etc`, parks in `zx_object_wait_one` (under
//!    `visor_vdso` this parks only the calling fiber on the host `Port` without
//!    blocking the OS thread), and reads/validates via `zx_channel_read_etc`.
//! 2. **Direct `Port` mode**:
//!    - **Shared `Port` event loops:** use [`send_request`], [`arm_reply_wait`],
//!      and [`poll_reply`] / [`read_reply_matching_txid`].
//!    - **Dedicated wait `Port`:** use [`wait_for_reply_on_port`] or
//!      [`AsyncClient::call_on_port`].
//!
//! # Safety, Protocol & Verification Invariants
//!
//! - 100% safe (`#![forbid(unsafe_code)]`), `#![no_std]`, zero heap allocation,
//!   zero indirect calls.
//! - Userspace `txid`s allocate monotonically in `1..=0x7FFF_FFFF`
//!   ([`USERSPACE_TXID_MASK`]), disjoint from kernel `zx_channel_call` txids
//!   (`0x8000_0000..=0xFFFF_FFFF`).
//! - Unsolicited non-epitaph events (`txid == 0`) and late replies to earlier
//!   timed-out calls (`0 < txid < expected.txid`, matching upstream
//!   `MessageInterest::Discard`) have all attached handles closed cleanly via
//!   [`vx_fidl::server::close_handle_infos`] and return
//!   `Ok(ReadReplyOutcome::EventSkipped)` / `Ok(ReadReplyOutcome::StaleSkipped)`
//!   from [`read_reply_matching_txid_into`]; [`poll_reply`], [`wait_for_reply`],
//!   and [`wait_for_reply_on_port`] automatically skip them and continue
//!   draining/waiting. Bogus/never-issued non-zero reply `txid`s
//!   (`txid > expected.txid`) close their handles and return
//!   `Err(Status::IO_INVALID)` per upstream `InvalidResponseTxid` / dynsuite #64.
//! - Epitaph errors (`ordinal == FIDL_ORDINAL_EPITAPH`) return their exact
//!   negative [`Status`] verbatim per RFC-0053 (including [`Status::NEXT`] and
//!   [`Status::SHOULD_WAIT`]), cleanly disambiguated from internal loop states
//!   via [`ReadReplyOutcome`].
//! - Dynamic header flags follow RFC-0138 (`DynamicFlags::from_bits_truncate`):
//!   on known ordinals (including epitaphs per upstream `client.rs:713`), all
//!   256 `dynamic_flags` values are accepted via
//!   `vx_fidl_wire::check_header_with_flags`.
//! - Monotonic txid note: `0 < txid < expected.txid` classification assumes the
//!   31-bit userspace txid counter (`1..=0x7FFF_FFFF`) has not wrapped around
//!   (over 2 billion sequential calls on a single channel).
//! - Verified `*_into` core seams live behind `#[inline(always)]` wrappers
//!   returning `Result<ReplyLen, Status>` / `Result<PollReply, Status>` /
//!   `Result<ReadReply, Status>`, keeping compiled `.o` at
//!   `HOT=0, WARN=0, GENERIC=0, SRET(x8)=0`.
#![no_std]
#![forbid(unsafe_code)]

use core::mem::ManuallyDrop;
use core::num::NonZeroU32;

use vx_core::slice::read_u64_le;
use vx_fidl::endpoints::{
    ClientEnd, ProtocolMarker, ServerEnd, SynchronousProxy, create_endpoints,
};
use vx_fidl::server::close_handle_infos;
use vx_fidl_wire::{
    FIDL_AT_REST_FLAGS_0_USE_V2, FIDL_DYNAMIC_FLAGS_FLEXIBLE, FIDL_DYNAMIC_FLAGS_STRICT,
    FIDL_HEADER_SIZE, FIDL_MAGIC_NUMBER_INITIAL, check_header_with_flags, write_header,
};
use vx_types::{
    ZX_CHANNEL_MAX_MSG_BYTES, ZX_CHANNEL_MAX_MSG_HANDLES, ZX_PKT_TYPE_SIGNAL_ONE,
    ZX_WAIT_ASYNC_ONCE, ZxTime,
};
use vx_zx::{
    AsHandleRef, Channel, HandleDisposition, HandleInfo, HandleRef, Peered, Port, Signals,
};

pub use vx_fidl::AlignedBuf;
pub use vx_zx::Status;

/// Bitmask for userspace-allocated FIDL two-way `txid`s (`1..=0x7FFF_FFFF`).
///
/// Zircon reserves `0x8000_0000..=0xFFFF_FFFF` for kernel `zx_channel_call`
/// allocations (`kUserspaceTxidMask`), so masking with `0x7FFF_FFFF` ensures
/// async client calls never collide with synchronous `SynchronousProxy` calls.
pub const USERSPACE_TXID_MASK: u32 = 0x7FFF_FFFF;

/// Canonical FIDL v2 epitaph ordinal (`kFidlOrdinalEpitaph`).
pub const FIDL_ORDINAL_EPITAPH: u64 = 0xFFFF_FFFF_FFFF_FFFF;

/// Wire size in bytes of a canonical FIDL v2 epitaph (`fidl_epitaph_t`:
/// 16-byte header + 4-byte `zx_status_t` + 4-byte zero padding).
pub const FIDL_EPITAPH_SIZE: usize = 24;

/// Zircon channel signals waited on while awaiting a two-way FIDL reply.
pub const REPLY_WAIT_SIGNALS: Signals =
    Signals::CHANNEL_READABLE.union(Signals::CHANNEL_PEER_CLOSED);

/// Non-zero FIDL v2 two-way transaction identifier (`txid != 0`).
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct Txid(NonZeroU32);

impl Txid {
    /// Smallest valid two-way transaction identifier (`1`).
    pub const MIN: Self = Self(NonZeroU32::MIN);

    /// Wrap a raw `u32` transaction identifier, returning `None` for `0`.
    #[inline(always)]
    pub const fn new(raw: u32) -> Option<Self> {
        match NonZeroU32::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Return the underlying non-zero `u32` transaction identifier.
    #[inline(always)]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Byte and handle counts of a validated two-way FIDL reply.
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct ReplyLen {
    pub bytes: u32,
    pub handles: u32,
}

impl ReplyLen {
    /// Zero-length initial value for `*_into` out-parameters.
    pub const ZERO: Self = Self { bytes: 0, handles: 0 };

    /// Construct a [`ReplyLen`] from validated `(bytes, handles)` counts.
    #[inline(always)]
    pub const fn new(bytes: u32, handles: u32) -> Self {
        Self { bytes, handles }
    }

    /// Number of initialized reply bytes (`usize`).
    #[inline(always)]
    pub const fn byte_len(self) -> usize {
        self.bytes as usize
    }

    /// Number of populated [`HandleInfo`] entries (`usize`).
    #[inline(always)]
    pub const fn handle_len(self) -> usize {
        self.handles as usize
    }
}

/// Descriptor of an in-flight two-way FIDL transaction passed by reference
/// across verified receive/wait seams (keeping register pressure low).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct PendingCall {
    pub txid: Txid,
    pub flexible: bool,
    pub ordinal: u64,
}

impl PendingCall {
    /// Construct a [`PendingCall`] descriptor for an already-sent request.
    #[inline(always)]
    pub const fn new(txid: Txid, ordinal: u64, flexible: bool) -> Self {
        Self { txid, flexible, ordinal }
    }
}

/// Dedicated-port wait parameters passed by reference across verified
/// port-backed receive seams (keeping AArch64 arguments within `x0..=x7` with
/// zero stack-passed arguments).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct PortWait<'a> {
    pub port: &'a Port,
    pub key: u64,
    pub deadline: ZxTime,
}

impl<'a> PortWait<'a> {
    /// Construct a [`PortWait`] descriptor for a dedicated-port wait.
    #[inline(always)]
    pub const fn new(port: &'a Port, key: u64, deadline: ZxTime) -> Self {
        Self { port, key, deadline }
    }
}

/// Non-blocking poll result for [`poll_reply`].
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum PollReply {
    /// No matching reply is queued yet (`ZX_ERR_SHOULD_WAIT`); caller should
    /// arm or continue waiting on the channel/port.
    Pending,
    /// A matching reply arrived and passed FIDL v2 header validation.
    Ready(ReplyLen),
}

/// Compact non-SRET classification returned by [`validate_reply_header`] and
/// [`read_reply_matching_txid_into`], disambiguating internal loop states from
/// terminal RFC-0053 epitaph statuses (which may legitimately carry
/// [`Status::NEXT`] or [`Status::SHOULD_WAIT`]).
#[curry::stable]
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ReadReplyOutcome {
    /// Matching two-way reply validated; byte/handle counts written to `out_len`.
    Ready = 0,
    /// Channel queue is currently empty (`ZX_ERR_SHOULD_WAIT`); caller should wait.
    Pending = 1,
    /// Unsolicited non-epitaph event (`txid == 0`) was dequeued and its handles
    /// were closed; caller should read the next queued message.
    EventSkipped = 2,
    /// Late reply to an earlier timed-out call (`0 < txid < expected.txid`) was
    /// dequeued and its handles were closed; caller should read the next message.
    StaleSkipped = 3,
}

/// Single-message non-blocking receive result for [`read_reply_matching_txid`]
/// and [`AsyncClient::read_pending`].
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ReadReply {
    /// No message is queued yet (`ZX_ERR_SHOULD_WAIT`).
    Pending,
    /// An unsolicited non-epitaph event (`txid == 0`) was dequeued and its
    /// handles were closed; caller should read again.
    EventSkipped,
    /// A late reply to an earlier timed-out call (`0 < txid < expected.txid`)
    /// was dequeued and its handles were closed; caller should read again.
    StaleSkipped,
    /// A matching two-way reply arrived and passed FIDL v2 header validation.
    Ready(ReplyLen),
}

// Compile-time ABI assertions guaranteeing compact register-friendly layouts.
const _: () = assert!(core::mem::size_of::<Txid>() == 4);
const _: () = assert!(core::mem::size_of::<Option<Txid>>() == 4);
const _: () = assert!(core::mem::size_of::<Result<Txid, Status>>() <= 8);
const _: () = assert!(core::mem::size_of::<Option<Status>>() == 4);
const _: () = assert!(core::mem::size_of::<Result<(), Status>>() == 4);
const _: () = assert!(core::mem::size_of::<ReadReplyOutcome>() == 1);
const _: () = assert!(core::mem::size_of::<Result<ReadReplyOutcome, Status>>() == 8);
const _: () = assert!(core::mem::size_of::<ReplyLen>() == 8);
const _: () = assert!(core::mem::align_of::<ReplyLen>() == 4);
const _: () = assert!(core::mem::size_of::<PortWait<'_>>() == 24);
const _: () = assert!(core::mem::align_of::<PortWait<'_>>() == 8);
const _: () = assert!(core::mem::offset_of!(PortWait<'_>, port) == 0);
const _: () = assert!(core::mem::offset_of!(PortWait<'_>, key) == 8);
const _: () = assert!(core::mem::offset_of!(PortWait<'_>, deadline) == 16);

// ============================================================================
// Verified Non-Generic Core Functions (Zero SRET(x8), Zero Indirect Calls)
// ============================================================================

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

/// Validate buffer alignment, minimum header size, and non-epitaph non-zero
/// ordinal for receive paths (allowing oversized caller receive buffers).
#[curry::verified]
fn check_rx_bounds(buf: &[u8], ordinal: u64) -> Result<(), Status> {
    if ((buf.as_ptr() as usize) & 7) != 0 || ordinal == 0 || ordinal == FIDL_ORDINAL_EPITAPH {
        return Err(Status::INVALID_ARGS);
    }
    if buf.len() < FIDL_HEADER_SIZE {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    Ok(())
}

/// Validate send-side alignment, ordinal, and Zircon channel message limits.
#[curry::verified]
fn check_tx_bounds(buf: &[u8], ordinal: u64, handles_len: usize) -> Result<(), Status> {
    check_rx_bounds(buf, ordinal)?;
    if buf.len() > (ZX_CHANNEL_MAX_MSG_BYTES as usize)
        || handles_len > (ZX_CHANNEL_MAX_MSG_HANDLES as usize)
    {
        return Err(Status::OUT_OF_RANGE);
    }
    Ok(())
}

/// Decode a canonical 24-byte FIDL v2 epitaph message from 8-byte-aligned `msg`.
///
/// Returns `Some(status)` for a valid FIDL v2 epitaph (`txid == 0`,
/// `ordinal == FIDL_ORDINAL_EPITAPH`, `len == 24`, zero trailing padding; all
/// 256 `dynamic_flags` values accepted via `check_header_with_flags` per
/// RFC-0138 and upstream `client.rs:713`). Any negative raw status (`< 0`,
/// including [`Status::NEXT`] and [`Status::SHOULD_WAIT`]) is returned
/// verbatim per RFC-0053; non-negative raw statuses (`>= 0`, including `ZX_OK`)
/// map to [`Status::PEER_CLOSED`].
#[curry::verified]
pub fn decode_epitaph(msg: &[u8]) -> Option<Status> {
    if msg.len() != FIDL_EPITAPH_SIZE || ((msg.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    let txid =
        check_header_with_flags(msg, FIDL_ORDINAL_EPITAPH, false, FIDL_DYNAMIC_FLAGS_STRICT, 8)?;
    if txid != 0 {
        return None;
    }
    let raw_body = read_u64_le(msg, FIDL_HEADER_SIZE)?;
    if (raw_body >> 32) != 0 {
        return None;
    }
    let raw_err = raw_body as i32;
    let status = if raw_err < 0 { Status::err_from_raw(raw_err) } else { Status::PEER_CLOSED };
    Some(status)
}

/// Validate that 8-byte-aligned `msg` starts with a structurally valid FIDL v2
/// non-epitaph transactional header (magic `0x01`, V2 flag, RFC-0138
/// `dynamic_flags`, non-zero non-epitaph ordinal), returning its raw `txid`
/// (`0` for unsolicited events, non-zero for replies).
#[curry::verified]
fn parse_valid_v2_header_txid(msg: &[u8]) -> Option<u32> {
    if msg.len() < FIDL_HEADER_SIZE || ((msg.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    let w0 = read_u64_le(msg, 0)?;
    let ord = read_u64_le(msg, 8)?;
    let flags0 = ((w0 >> 32) & 0xff) as u8;
    let magic = ((w0 >> 56) & 0xff) as u8;
    if magic != FIDL_MAGIC_NUMBER_INITIAL
        || (flags0 & FIDL_AT_REST_FLAGS_0_USE_V2) != FIDL_AT_REST_FLAGS_0_USE_V2
        || ord == 0
        || ord == FIDL_ORDINAL_EPITAPH
    {
        return None;
    }
    Some(w0 as u32)
}

/// Validate a received FIDL v2 reply header in 8-byte-aligned `msg` against
/// `expected` (`txid`, `ordinal`, `flexible`) and `nhandles`.
///
/// - Valid 0-handle epitaph -> `Err(epitaph_status)` verbatim per RFC-0053
///   (including [`Status::NEXT`] and [`Status::SHOULD_WAIT`]).
/// - Epitaph carrying handles or corrupt header -> `Err(Status::INVALID_ARGS)`.
/// - Well-formed non-epitaph event (`txid == 0`) -> `Ok(ReadReplyOutcome::EventSkipped)`.
/// - Late reply to an earlier timed-out call (`0 < txid < expected.txid`,
///   prior to 31-bit wraparound) -> `Ok(ReadReplyOutcome::StaleSkipped)` so
///   callers close its handles and keep reading.
/// - Bogus/never-issued reply `txid > expected.txid` -> `Err(Status::IO_INVALID)`
///   (`InvalidResponseTxid`; handles closed by caller).
/// - Matching `txid` with wrong `ordinal` -> `Err(Status::INVALID_ARGS)`.
/// - Matching `txid` and `ordinal` -> `Ok(ReadReplyOutcome::Ready)` for all
///   256 `dynamic_flags` values per RFC-0138:513-515.
#[curry::verified]
pub fn validate_reply_header(
    msg: &[u8],
    nhandles: usize,
    expected: &PendingCall,
) -> Result<ReadReplyOutcome, Status> {
    if let Some(epi_status) = decode_epitaph(msg) {
        return if nhandles == 0 { Err(epi_status) } else { Err(Status::INVALID_ARGS) };
    }
    let Some(msg_txid) = parse_valid_v2_header_txid(msg) else {
        return Err(Status::INVALID_ARGS);
    };
    if msg_txid == 0 {
        return Ok(ReadReplyOutcome::EventSkipped);
    }
    if msg_txid < expected.txid.get() {
        return Ok(ReadReplyOutcome::StaleSkipped);
    }
    if msg_txid > expected.txid.get() {
        return Err(Status::IO_INVALID);
    }
    let dyn_flags =
        if expected.flexible { FIDL_DYNAMIC_FLAGS_FLEXIBLE } else { FIDL_DYNAMIC_FLAGS_STRICT };
    match check_header_with_flags(msg, expected.ordinal, true, dyn_flags, 0) {
        Some(_) => Ok(ReadReplyOutcome::Ready),
        None => Err(Status::INVALID_ARGS),
    }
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
/// [`REPLY_WAIT_SIGNALS`] (`CHANNEL_READABLE | CHANNEL_PEER_CLOSED`).
#[curry::verified]
pub fn arm_reply_wait(chan: &Channel, port: &Port, key: u64) -> Result<(), Status> {
    chan.wait_async(port, key, REPLY_WAIT_SIGNALS, ZX_WAIT_ASYNC_ONCE)
}

/// Wait on a **dedicated** `port` until a `ZX_PKT_TYPE_SIGNAL_ONE` packet
/// matching `key` arrives (or `deadline` expires), returning its observed
/// [`Signals`].
///
/// **Dedicated-port precondition:** any packet on `port` with a different
/// `pkt_type` or `key` (including user packets) is discarded. Callers sharing
/// a `Port` across multiple channels must use [`arm_reply_wait`] +
/// [`poll_reply`] in their own `Port` / `vx_async` loop.
#[curry::verified]
pub fn wait_port_signal(port: &Port, key: u64, deadline: ZxTime) -> Result<Signals, Status> {
    loop {
        let pkt = port.wait(deadline)?;
        if pkt.pkt_type == ZX_PKT_TYPE_SIGNAL_ONE && pkt.key == key {
            return Ok(Signals::from_bits_retain(pkt.signal.observed));
        }
    }
}

/// Read one message via `zx_channel_read_etc`, writing validated counts into
/// `out_len` and closing received handles if the kernel reports out-of-range
/// counts.
#[curry::verified]
fn read_channel_etc_into(
    chan: &Channel,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<(), Status> {
    let (nbytes, nhandles) = chan.read_etc(resp_buf, resp_handles)?;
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

/// Cancel an armed one-shot `ZX_WAIT_ASYNC_ONCE` port observer on timeout/error
/// via `zx_port_cancel`.
#[inline(always)]
fn cancel_reply_wait(chan: &Channel, port: &Port, key: u64) {
    let _ = port.cancel_source(chan.as_handle_ref(), key);
}

/// Verified single-message receive core: reads one message via
/// `zx_channel_read_etc` and validates its FIDL v2 header against `expected`.
///
/// - `Ok(ReadReplyOutcome::Ready)`: matching reply; counts written to `out_len`.
/// - `Ok(ReadReplyOutcome::Pending)`: no message queued yet (`ZX_ERR_SHOULD_WAIT`).
/// - `Ok(ReadReplyOutcome::EventSkipped)`: well-formed unsolicited event
///   (`txid == 0`); all received handles were closed cleanly, and callers should
///   retry reading the next queued message.
/// - `Err(Status::IO_INVALID)`: unexpected non-zero reply `txid != expected.txid`;
///   all received handles were closed cleanly.
/// - `Err(epitaph_status)` / `Err(Status::PEER_CLOSED)` / `Err(Status::INVALID_ARGS)`:
///   terminal error (including epitaphs carrying `Status::NEXT` or
///   `Status::SHOULD_WAIT`); all received handles were closed cleanly.
#[curry::verified]
pub fn read_reply_matching_txid_into(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<ReadReplyOutcome, Status> {
    check_rx_bounds(resp_buf, expected.ordinal)?;
    match read_channel_etc_into(chan, resp_buf, resp_handles, out_len) {
        Ok(()) => {}
        Err(Status::SHOULD_WAIT) => return Ok(ReadReplyOutcome::Pending),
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

/// Verified core of [`wait_for_reply`]: waits using `zx_object_wait_one`
/// (which under `visor_vdso` parks only the calling fiber on the host `Port`
/// without blocking the OS thread), skipping any unsolicited `txid == 0` events
/// (closing their handles), rejecting bogus non-zero reply txids with
/// `Err(Status::IO_INVALID)`, returning RFC-0053 epitaph statuses verbatim, and
/// always draining queued replies/epitaphs before reporting
/// [`Status::PEER_CLOSED`].
#[curry::verified]
pub fn wait_for_reply_into(
    chan: &Channel,
    expected: &PendingCall,
    deadline: ZxTime,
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
        let observed = chan.wait_one(REPLY_WAIT_SIGNALS, deadline)?;
        peer_closed_seen = observed.contains(Signals::CHANNEL_PEER_CLOSED);
    }
}

/// Verified core of [`wait_for_reply_on_port`]: waits on a **dedicated**
/// [`Port`] via [`arm_reply_wait`] + [`wait_port_signal`], skipping any
/// unsolicited `txid == 0` events (closing their handles), rejecting bogus
/// non-zero reply txids with `Err(Status::IO_INVALID)`, returning RFC-0053
/// epitaph statuses verbatim, and draining queued replies/epitaphs before
/// reporting [`Status::PEER_CLOSED`].
///
/// **Dedicated-port precondition:** unrelated packets on `port` are dropped by
/// [`wait_port_signal`]. Shared-port callers should use [`arm_reply_wait`] +
/// [`poll_reply`] in their own reactor.
///
/// On `wait_port_signal` error (such as [`Status::TIMED_OUT`]), invokes
/// `cancel_reply_wait` (`port.cancel_source(chan.as_handle_ref(), wait.key)`)
/// so zero armed `ZX_WAIT_ASYNC_ONCE` observers leak on the port.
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
        arm_reply_wait(chan, wait.port, wait.key)?;
        match wait_port_signal(wait.port, wait.key, wait.deadline) {
            Ok(observed) => {
                peer_closed_seen = observed.contains(Signals::CHANNEL_PEER_CLOSED);
            }
            Err(err) => {
                cancel_reply_wait(chan, wait.port, wait.key);
                return Err(err);
            }
        }
    }
}

// ============================================================================
// Ergonomic Free-Function Wrappers (`Result<ReplyLen, Status>` / `PollReply`)
// ============================================================================

/// Non-blockingly read one message from `chan` and validate its FIDL v2 header
/// against `expected`, returning [`ReadReply`] to disambiguate `Pending` and
/// `EventSkipped` from RFC-0053 epitaph errors.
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
/// draining and closing handles on any queued unsolicited `txid == 0` events
/// or stale `0 < txid < expected.txid` replies and mapping empty queues to
/// `Ok(PollReply::Pending)`.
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
/// `zx_object_wait_one` (fiber-parked under `visor_vdso`).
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
/// **Dedicated-port precondition:** unrelated packets on `port` are dropped by
/// [`wait_port_signal`]; shared-port callers must use [`arm_reply_wait`] +
/// [`poll_reply`] in their own reactor. On `Err(Status::TIMED_OUT)`, the
/// one-shot `ZX_WAIT_ASYNC_ONCE` observer is canceled via `zx_port_cancel`.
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

// ============================================================================
// Ergonomic RAII `AsyncClient` Wrapper
// ============================================================================

/// Single-threaded non-blocking two-way FIDL client owning a Zircon [`Channel`]
/// and monotonic userspace `txid` counter (`1..=0x7FFF_FFFF`).
///
/// Designed for one in-flight call at a time (or sequential calls across
/// timeouts, where late replies to timed-out transactions are safely discarded
/// with zero handle leaks). Marked `#[curry::opaque]` and `#[repr(C)]` with
/// `#[owned]` handle storage and non-inlined constructors, accessors, and
/// auto-generated [`AsyncClient::sealed_drop`] teardown backing [`Drop`] so
/// callers never inline internal field offsets or drop glue.
#[curry::opaque(drop = Self::reset_counter, align = 4)]
#[repr(C)]
pub struct AsyncClient {
    #[owned]
    channel: Channel,
    txid_counter: u32,
}

const _: () = assert!(core::mem::size_of::<AsyncClient>() == 8);
const _: () = assert!(core::mem::align_of::<AsyncClient>() == 4);
const _: () = assert!(core::mem::offset_of!(AsyncClient, channel) == 0);
const _: () = assert!(core::mem::offset_of!(AsyncClient, txid_counter) == 4);

impl Default for AsyncClient {
    #[inline(always)]
    fn default() -> Self {
        Self::empty()
    }
}

impl AsyncClient {
    /// Pre-drop hook invoked by `#[curry::opaque]`'s generated
    /// [`Self::sealed_drop`] before closing `self.channel`.
    #[inline(always)]
    fn reset_counter(&mut self) {
        self.txid_counter = 0;
    }

    /// Wrap an owned [`Channel`] with a fresh monotonic `txid` counter.
    #[curry::verified]
    pub const fn new(channel: Channel) -> Self {
        Self { channel: ManuallyDrop::new(channel), txid_counter: 0 }
    }

    /// Construct an empty [`AsyncClient`] holding an invalid [`Channel`]
    /// without inlining its layout into callers.
    #[curry::verified]
    pub fn empty() -> Self {
        Self { channel: ManuallyDrop::new(Channel::invalid()), txid_counter: 0 }
    }

    /// Reset `self` in place, closing any owned [`Channel`] handle and zeroing
    /// the `txid` counter.
    #[curry::verified]
    pub fn init_empty(&mut self) {
        self.sealed_drop();
    }

    /// Construct an [`AsyncClient`] from a typed [`ClientEnd<P>`].
    #[inline(always)]
    pub fn from_client_end<P: ProtocolMarker>(end: ClientEnd<P>) -> Self {
        Self::new(end.into_channel())
    }

    /// Unwrap this client and return the owned [`Channel`].
    #[curry::verified]
    pub fn into_channel(mut self) -> Channel {
        let ch = core::mem::take(&mut *self.channel);
        core::mem::forget(self);
        ch
    }

    /// Borrow the underlying [`Channel`].
    #[curry::verified]
    pub fn as_channel(&self) -> &Channel {
        &self.channel
    }

    /// Return the most recently allocated [`Txid`], or `None` if no request
    /// has been sent yet.
    #[curry::verified]
    pub const fn last_txid(&self) -> Option<Txid> {
        Txid::new(self.txid_counter)
    }

    /// Allocate a non-zero userspace [`Txid`], frame `req_buf`, and send via
    /// `zx_channel_write_etc`.
    #[curry::verified]
    pub fn send_request(
        &mut self,
        ordinal: u64,
        flexible: bool,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
    ) -> Result<Txid, Status> {
        send_request(&self.channel, &mut self.txid_counter, ordinal, flexible, req_buf, req_handles)
    }

    /// Send a two-way request and write the resulting [`PendingCall`] descriptor
    /// into `out` (zero-`SRET(x8)` out-parameter seam).
    #[curry::verified]
    pub fn send_pending_into(
        &mut self,
        ordinal: u64,
        flexible: bool,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
        out: &mut PendingCall,
    ) -> Result<(), Status> {
        let txid = self.send_request(ordinal, flexible, req_buf, req_handles)?;
        *out = PendingCall::new(txid, ordinal, flexible);
        Ok(())
    }

    /// Send a two-way request and return a [`PendingCall`] descriptor for
    /// split receive / `Port` event loops.
    ///
    /// Routes through [`Self::send_request`] (`Result<Txid, Status>`) so callers
    /// incur zero `SRET(x8)` and zero client-side `memcpy`.
    #[inline(always)]
    pub fn send_pending(
        &mut self,
        ordinal: u64,
        flexible: bool,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
    ) -> Result<PendingCall, Status> {
        let txid = self.send_request(ordinal, flexible, req_buf, req_handles)?;
        Ok(PendingCall::new(txid, ordinal, flexible))
    }

    /// Arm a one-shot `zx_object_wait_async` on `port` for this client's channel.
    #[curry::verified]
    pub fn arm_reply_wait(&self, port: &Port, key: u64) -> Result<(), Status> {
        arm_reply_wait(&self.channel, port, key)
    }

    /// Non-blockingly read one message and validate it against `pending`,
    /// writing counts into `out_len` (zero-`SRET(x8)` verified seam).
    #[curry::verified]
    pub fn read_pending_into(
        &self,
        pending: &PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
        out_len: &mut ReplyLen,
    ) -> Result<ReadReplyOutcome, Status> {
        read_reply_matching_txid_into(&self.channel, pending, resp_buf, resp_handles, out_len)
    }

    /// Non-blockingly read one message and validate it against `pending`,
    /// returning [`ReadReply`] to disambiguate `Pending` / `EventSkipped` from
    /// RFC-0053 epitaph errors.
    #[inline(always)]
    pub fn read_pending(
        &self,
        pending: PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReadReply, Status> {
        let mut len = ReplyLen::ZERO;
        match self.read_pending_into(&pending, resp_buf, resp_handles, &mut len)? {
            ReadReplyOutcome::Ready => Ok(ReadReply::Ready(len)),
            ReadReplyOutcome::Pending => Ok(ReadReply::Pending),
            ReadReplyOutcome::EventSkipped => Ok(ReadReply::EventSkipped),
            ReadReplyOutcome::StaleSkipped => Ok(ReadReply::StaleSkipped),
        }
    }

    /// Non-blockingly poll for a reply matching `pending`, skipping any queued
    /// unsolicited `txid == 0` events or late `0 < txid < pending.txid` replies
    /// with zero handle leaks.
    #[inline(always)]
    pub fn poll_pending(
        &self,
        pending: PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<PollReply, Status> {
        let mut len = ReplyLen::ZERO;
        loop {
            match self.read_pending_into(&pending, resp_buf, resp_handles, &mut len)? {
                ReadReplyOutcome::Ready => return Ok(PollReply::Ready(len)),
                ReadReplyOutcome::EventSkipped | ReadReplyOutcome::StaleSkipped => continue,
                ReadReplyOutcome::Pending => return Ok(PollReply::Pending),
            }
        }
    }

    /// Wait for a reply matching `pending` using `zx_object_wait_one`
    /// (fiber-parked under `visor_vdso`), writing counts into `out_len`
    /// (zero-`SRET(x8)` verified seam avoiding a separate `as_channel` call).
    #[curry::verified]
    pub fn wait_pending_into(
        &self,
        pending: &PendingCall,
        deadline: ZxTime,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
        out_len: &mut ReplyLen,
    ) -> Result<(), Status> {
        wait_for_reply_into(&self.channel, pending, deadline, resp_buf, resp_handles, out_len)
    }

    /// Wait for a reply matching `pending` using `zx_object_wait_one`
    /// (fiber-parked under `visor_vdso`).
    #[inline(always)]
    pub fn wait_pending(
        &self,
        pending: PendingCall,
        deadline: ZxTime,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        let mut len = ReplyLen::ZERO;
        self.wait_pending_into(&pending, deadline, resp_buf, resp_handles, &mut len)?;
        Ok(len)
    }

    /// Wait for a reply matching `pending` using a **dedicated** [`Port`],
    /// writing counts into `out_len` (zero-`SRET(x8)` verified seam).
    #[curry::verified]
    pub fn wait_pending_on_port_into(
        &self,
        wait: &PortWait<'_>,
        pending: &PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
        out_len: &mut ReplyLen,
    ) -> Result<(), Status> {
        wait_for_reply_on_port_into(&self.channel, wait, pending, resp_buf, resp_handles, out_len)
    }

    /// Wait for a reply matching `pending` using a **dedicated** [`Port`].
    ///
    /// **Dedicated-port precondition:** unrelated packets on `port` are dropped;
    /// shared-port callers must use [`Self::arm_reply_wait`] +
    /// [`Self::poll_pending`]. On `Err(Status::TIMED_OUT)`, the one-shot
    /// `ZX_WAIT_ASYNC_ONCE` observer remains armed until `zx_port_cancel` is
    /// added to `vx_zx`.
    #[inline(always)]
    pub fn wait_pending_on_port(
        &self,
        port: &Port,
        key: u64,
        pending: PendingCall,
        deadline: ZxTime,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        let mut len = ReplyLen::ZERO;
        let wait = PortWait::new(port, key, deadline);
        self.wait_pending_on_port_into(&wait, &pending, resp_buf, resp_handles, &mut len)?;
        Ok(len)
    }

    /// Execute a full cooperative two-way FIDL call (`send_request` +
    /// `wait_pending_into`, zero `SRET(x8)` and zero client `memcpy`).
    #[inline(always)]
    pub fn call(
        &mut self,
        ordinal: u64,
        flexible: bool,
        deadline: ZxTime,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        let txid = self.send_request(ordinal, flexible, req_buf, req_handles)?;
        let pending = PendingCall::new(txid, ordinal, flexible);
        self.wait_pending(pending, deadline, resp_buf, resp_handles)
    }

    /// Execute a full two-way FIDL call using a **dedicated** [`Port`]
    /// (`send_request` + `wait_pending_on_port_into`, zero `SRET(x8)` and zero
    /// client `memcpy`).
    ///
    /// **Dedicated-port precondition:** unrelated packets on `port` are dropped;
    /// shared-port callers must use [`Self::send_pending`] +
    /// [`Self::arm_reply_wait`] + [`Self::poll_pending`]. On
    /// `Err(Status::TIMED_OUT)`, the one-shot `ZX_WAIT_ASYNC_ONCE` observer
    /// remains armed until `zx_port_cancel` is added to `vx_zx`.
    #[inline(always)]
    pub fn call_on_port(
        &mut self,
        port: &Port,
        key: u64,
        ordinal: u64,
        flexible: bool,
        deadline: ZxTime,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        let txid = self.send_request(ordinal, flexible, req_buf, req_handles)?;
        let pending = PendingCall::new(txid, ordinal, flexible);
        self.wait_pending_on_port(port, key, pending, deadline, resp_buf, resp_handles)
    }
}

impl AsHandleRef for AsyncClient {
    #[curry::verified]
    fn as_handle_ref(&self) -> HandleRef<'_> {
        self.channel.as_handle_ref()
    }
}

impl Peered for AsyncClient {}

impl From<Channel> for AsyncClient {
    #[inline(always)]
    fn from(channel: Channel) -> Self {
        Self::new(channel)
    }
}

impl From<AsyncClient> for Channel {
    #[inline(always)]
    fn from(client: AsyncClient) -> Self {
        client.into_channel()
    }
}

impl<P: ProtocolMarker> From<ClientEnd<P>> for AsyncClient {
    #[inline(always)]
    fn from(end: ClientEnd<P>) -> Self {
        Self::from_client_end(end)
    }
}

// ============================================================================
// Non-Blocking Proxy Traits & Endpoint Helpers
// ============================================================================

/// A typed FIDL client proxy that executes two-way calls non-blockingly via
/// [`AsyncClient`] (`zx_channel_write_etc` + `zx_object_wait_one` +
/// `zx_channel_read_etc`), never calling blocking `zx_channel_call`.
pub trait AsyncProxy: Sized {
    /// Construct an async proxy over the given [`Channel`].
    fn from_channel(channel: Channel) -> Self;

    /// Consume the proxy and return its underlying [`Channel`].
    fn into_channel(self) -> Channel;

    /// Borrow the proxy's underlying [`Channel`].
    fn as_channel(&self) -> &Channel;
}

/// Placeholder [`SynchronousProxy`] type used by async-only generated FIDL
/// crates (where blocking `SynchronousProxy` methods are intentionally omitted).
///
/// Carries no RPC methods so blocking `zx_channel_call` can never be invoked on
/// async-only protocol markers while still satisfying `ProtocolMarker` for
/// `ClientEnd<T>` / `ServerEnd<T>`.
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct NoSyncProxy(Channel);

impl SynchronousProxy for NoSyncProxy {
    #[inline(always)]
    fn from_channel(channel: Channel) -> Self {
        Self(channel)
    }

    #[inline(always)]
    fn into_channel(self) -> Channel {
        self.0
    }

    #[inline(always)]
    fn as_channel(&self) -> &Channel {
        &self.0
    }
}

/// Extension of [`ProtocolMarker`] linking a FIDL protocol to its generated
/// non-blocking [`AsyncProxy`].
pub trait AsyncProtocolMarker: ProtocolMarker {
    /// The non-blocking client proxy type for this protocol.
    type AsyncProxy: AsyncProxy;
}

/// Convert a typed [`ClientEnd<T>`] into its non-blocking [`AsyncProtocolMarker::AsyncProxy`].
#[inline(always)]
pub fn into_async_proxy<T: AsyncProtocolMarker>(end: ClientEnd<T>) -> T::AsyncProxy {
    T::AsyncProxy::from_channel(end.into_channel())
}

/// Create a connected `(T::AsyncProxy, ServerEnd<T>)` pair without ever using
/// blocking `zx_channel_call`.
#[inline(always)]
pub fn create_async_proxy<T: AsyncProtocolMarker>() -> Result<(T::AsyncProxy, ServerEnd<T>), Status>
{
    let (client, server) = create_endpoints::<T>()?;
    Ok((into_async_proxy(client), server))
}
