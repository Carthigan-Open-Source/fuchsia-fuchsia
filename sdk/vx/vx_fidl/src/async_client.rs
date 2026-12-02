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
//! - Well-formed stale/late replies (`txid != expected`) and unsolicited
//!   non-epitaph events (`txid == 0`) have all attached handles closed cleanly
//!   via [`vx_fidl::server::close_handle_infos`] and return `Err(Status::NEXT)`
//!   from [`read_reply_matching_txid_into`]; [`poll_reply`], [`wait_for_reply`],
//!   and [`wait_for_reply_on_port`] automatically skip them and continue
//!   draining/waiting so late replies after `TIMED_OUT` never wedge the channel.
//! - Verified `*_into` core seams live behind `#[inline(always)]` wrappers
//!   returning `Result<ReplyLen, Status>` / `Result<PollReply, Status>`, keeping
//!   compiled `.o` at `HOT=0, WARN=0, GENERIC=0, SRET(x8)=0`.
#![no_std]
#![forbid(unsafe_code)]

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

/// Non-blocking poll result for [`poll_reply`].
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum PollReply {
    /// No matching reply is queued yet (`ZX_ERR_SHOULD_WAIT`); caller should
    /// arm or continue waiting on the channel/port.
    Pending,
    /// A matching reply arrived and passed FIDL v2 header validation.
    Ready(ReplyLen),
}

// Compile-time ABI assertions guaranteeing compact register-friendly layouts.
const _: () = assert!(core::mem::size_of::<Txid>() == 4);
const _: () = assert!(core::mem::size_of::<Option<Txid>>() == 4);
const _: () = assert!(core::mem::size_of::<Result<Txid, Status>>() <= 8);
const _: () = assert!(core::mem::size_of::<Option<Status>>() == 4);
const _: () = assert!(core::mem::size_of::<Result<(), Status>>() == 4);
const _: () = assert!(core::mem::size_of::<ReplyLen>() == 8);
const _: () = assert!(core::mem::align_of::<ReplyLen>() == 4);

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
/// Returns `Some(status)` for a valid strict FIDL v2 epitaph (`txid == 0`,
/// `ordinal == FIDL_ORDINAL_EPITAPH`, `len == 24`, zero trailing padding).
/// Any non-negative raw status (`>= 0`, including `ZX_OK`) maps to
/// [`Status::PEER_CLOSED`]; negative Zircon errors preserve their exact [`Status`].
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
/// non-epitaph transactional header (magic `0x01`, V2 flag, strict or flexible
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
    let dyn_flags = ((w0 >> 48) & 0xff) as u8;
    let magic = ((w0 >> 56) & 0xff) as u8;
    if magic != FIDL_MAGIC_NUMBER_INITIAL
        || (flags0 & FIDL_AT_REST_FLAGS_0_USE_V2) != FIDL_AT_REST_FLAGS_0_USE_V2
        || (dyn_flags != FIDL_DYNAMIC_FLAGS_STRICT && dyn_flags != FIDL_DYNAMIC_FLAGS_FLEXIBLE)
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
/// - Valid 0-handle epitaph -> `Err(epitaph_status)`.
/// - Epitaph carrying handles or corrupt header -> `Err(Status::INVALID_ARGS)`.
/// - Well-formed non-epitaph FIDL v2 message with `txid != expected.txid`
///   (e.g., unsolicited `txid == 0` event or late reply from a timed-out call)
///   -> `Err(Status::NEXT)` so callers close its handles and keep reading.
/// - Matching `txid` with wrong `ordinal` or `dynamic_flags` -> `Err(Status::INVALID_ARGS)`.
/// - Exact match -> `Ok(())`.
#[curry::verified]
pub fn validate_reply_header(
    msg: &[u8],
    nhandles: usize,
    expected: &PendingCall,
) -> Result<(), Status> {
    if let Some(epi_status) = decode_epitaph(msg) {
        return if nhandles == 0 { Err(epi_status) } else { Err(Status::INVALID_ARGS) };
    }
    let Some(msg_txid) = parse_valid_v2_header_txid(msg) else {
        return Err(Status::INVALID_ARGS);
    };
    if msg_txid != expected.txid.get() {
        return Err(Status::NEXT);
    }
    let dyn_flags =
        if expected.flexible { FIDL_DYNAMIC_FLAGS_FLEXIBLE } else { FIDL_DYNAMIC_FLAGS_STRICT };
    match check_header_with_flags(msg, expected.ordinal, true, dyn_flags, 0) {
        Some(_) => Ok(()),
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

/// Verified single-message receive core: reads one message via
/// `zx_channel_read_etc` and validates its FIDL v2 header against `expected`.
///
/// - `Ok(())`: matching reply; counts written to `out_len`.
/// - `Err(Status::SHOULD_WAIT)`: no message queued yet.
/// - `Err(Status::NEXT)`: well-formed stale/late reply or unsolicited event
///   (`txid != expected.txid`); all received handles were closed cleanly, and
///   callers should retry reading the next queued message.
/// - `Err(epitaph_status)` / `Err(Status::PEER_CLOSED)` / `Err(Status::INVALID_ARGS)`:
///   terminal error; all received handles were closed cleanly.
#[curry::verified]
pub fn read_reply_matching_txid_into(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<(), Status> {
    check_rx_bounds(resp_buf, expected.ordinal)?;
    let mut len = ReplyLen::ZERO;
    read_channel_etc_into(chan, resp_buf, resp_handles, &mut len)?;
    let res = match resp_buf.get(..len.byte_len()) {
        Some(msg) => validate_reply_header(msg, len.handle_len(), expected),
        None => Err(Status::INVALID_ARGS),
    };
    if let Err(err) = res {
        close_handle_infos(resp_handles);
        return Err(err);
    }
    *out_len = len;
    Ok(())
}

/// Verified core of [`wait_for_reply`]: waits using `zx_object_wait_one`
/// (which under `visor_vdso` parks only the calling fiber on the host `Port`
/// without blocking the OS thread), skipping any stale/unsolicited
/// `Status::NEXT` messages (closing their handles) and always draining queued
/// replies/epitaphs before reporting [`Status::PEER_CLOSED`].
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
        match read_reply_matching_txid_into(chan, expected, resp_buf, resp_handles, out_len) {
            Ok(()) => return Ok(()),
            Err(Status::NEXT) => continue,
            Err(Status::SHOULD_WAIT) => {
                if peer_closed_seen {
                    return Err(Status::PEER_CLOSED);
                }
            }
            Err(err) => return Err(err),
        }
        let observed = chan.wait_one(REPLY_WAIT_SIGNALS, deadline)?;
        peer_closed_seen = observed.contains(Signals::CHANNEL_PEER_CLOSED);
    }
}

/// Verified core of [`wait_for_reply_on_port`]: waits on a **dedicated**
/// [`Port`] via [`arm_reply_wait`] + [`wait_port_signal`], skipping any
/// stale/unsolicited `Status::NEXT` messages (closing their handles) and
/// draining queued replies/epitaphs before reporting [`Status::PEER_CLOSED`].
///
/// **Dedicated-port precondition:** unrelated packets on `port` are dropped by
/// [`wait_port_signal`]. Shared-port callers should use [`arm_reply_wait`] +
/// [`poll_reply`] in their own reactor.
///
/// **Timeout note:** returning `Err(Status::TIMED_OUT)` leaves the one-shot
/// `ZX_WAIT_ASYNC_ONCE` observer armed on `port` until `zx_port_cancel` is
/// added to `vx_zx` (subsequent waits tolerate any resulting spurious wakeup).
#[curry::verified]
pub fn wait_for_reply_on_port_into(
    chan: &Channel,
    port: &Port,
    key: u64,
    expected: &PendingCall,
    deadline: ZxTime,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
    out_len: &mut ReplyLen,
) -> Result<(), Status> {
    let mut peer_closed_seen = false;
    loop {
        match read_reply_matching_txid_into(chan, expected, resp_buf, resp_handles, out_len) {
            Ok(()) => return Ok(()),
            Err(Status::NEXT) => continue,
            Err(Status::SHOULD_WAIT) => {
                if peer_closed_seen {
                    return Err(Status::PEER_CLOSED);
                }
            }
            Err(err) => return Err(err),
        }
        arm_reply_wait(chan, port, key)?;
        let observed = wait_port_signal(port, key, deadline)?;
        peer_closed_seen = observed.contains(Signals::CHANNEL_PEER_CLOSED);
    }
}

// ============================================================================
// Ergonomic Free-Function Wrappers (`Result<ReplyLen, Status>` / `PollReply`)
// ============================================================================

/// Non-blockingly read one message from `chan` and validate its FIDL v2 header
/// against `expected` (returns `Err(Status::NEXT)` after closing handles if a
/// stale reply or unsolicited event was dequeued).
#[inline(always)]
pub fn read_reply_matching_txid(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
) -> Result<ReplyLen, Status> {
    let mut len = ReplyLen::ZERO;
    read_reply_matching_txid_into(chan, expected, resp_buf, resp_handles, &mut len)?;
    Ok(len)
}

/// Non-blockingly poll `chan` for a reply matching `expected`, automatically
/// draining and closing handles on any queued stale/unsolicited `Status::NEXT`
/// messages and mapping `Status::SHOULD_WAIT` to `Ok(PollReply::Pending)`.
#[inline(always)]
pub fn poll_reply(
    chan: &Channel,
    expected: &PendingCall,
    resp_buf: &mut [u8],
    resp_handles: &mut [HandleInfo],
) -> Result<PollReply, Status> {
    let mut len = ReplyLen::ZERO;
    loop {
        match read_reply_matching_txid_into(chan, expected, resp_buf, resp_handles, &mut len) {
            Ok(()) => return Ok(PollReply::Ready(len)),
            Err(Status::NEXT) => continue,
            Err(Status::SHOULD_WAIT) => return Ok(PollReply::Pending),
            Err(err) => return Err(err),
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
/// one-shot `ZX_WAIT_ASYNC_ONCE` observer remains armed until `zx_port_cancel`
/// is added to `vx_zx`.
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
    wait_for_reply_on_port_into(
        chan,
        port,
        key,
        expected,
        deadline,
        resp_buf,
        resp_handles,
        &mut len,
    )?;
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
/// with zero handle leaks). All methods are `#[inline(always)]` wrappers over
/// the verified non-generic core functions.
pub struct AsyncClient {
    channel: Channel,
    txid_counter: u32,
}

impl AsyncClient {
    /// Wrap an owned [`Channel`] with a fresh monotonic `txid` counter.
    #[inline(always)]
    pub const fn new(channel: Channel) -> Self {
        Self { channel, txid_counter: 0 }
    }

    /// Construct an [`AsyncClient`] from a typed [`ClientEnd<P>`].
    #[inline(always)]
    pub fn from_client_end<P: ProtocolMarker>(end: ClientEnd<P>) -> Self {
        Self::new(end.into_channel())
    }

    /// Unwrap this client and return the owned [`Channel`].
    #[inline(always)]
    pub fn into_channel(self) -> Channel {
        self.channel
    }

    /// Borrow the underlying [`Channel`].
    #[inline(always)]
    pub const fn as_channel(&self) -> &Channel {
        &self.channel
    }

    /// Return the most recently allocated [`Txid`], or `None` if no request
    /// has been sent yet.
    #[inline(always)]
    pub const fn last_txid(&self) -> Option<Txid> {
        Txid::new(self.txid_counter)
    }

    /// Allocate a non-zero userspace [`Txid`], frame `req_buf`, and send via
    /// `zx_channel_write_etc`.
    #[inline(always)]
    pub fn send_request(
        &mut self,
        ordinal: u64,
        flexible: bool,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
    ) -> Result<Txid, Status> {
        send_request(&self.channel, &mut self.txid_counter, ordinal, flexible, req_buf, req_handles)
    }

    /// Send a two-way request and return a [`PendingCall`] descriptor for
    /// split receive / `Port` event loops.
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
    #[inline(always)]
    pub fn arm_reply_wait(&self, port: &Port, key: u64) -> Result<(), Status> {
        arm_reply_wait(&self.channel, port, key)
    }

    /// Non-blockingly read one message and validate it against `pending`
    /// (returns `Err(Status::NEXT)` after closing handles on stale/unsolicited
    /// `txid != pending.txid` messages).
    #[inline(always)]
    pub fn read_pending(
        &self,
        pending: PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        read_reply_matching_txid(&self.channel, &pending, resp_buf, resp_handles)
    }

    /// Non-blockingly poll for a reply matching `pending`, skipping any queued
    /// stale/unsolicited messages with zero handle leaks.
    #[inline(always)]
    pub fn poll_pending(
        &self,
        pending: PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<PollReply, Status> {
        poll_reply(&self.channel, &pending, resp_buf, resp_handles)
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
        wait_for_reply(&self.channel, &pending, deadline, resp_buf, resp_handles)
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
        wait_for_reply_on_port(&self.channel, port, key, &pending, deadline, resp_buf, resp_handles)
    }

    /// Execute a full cooperative two-way FIDL call (`send_pending` +
    /// `wait_pending`).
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
        let pending = self.send_pending(ordinal, flexible, req_buf, req_handles)?;
        self.wait_pending(pending, deadline, resp_buf, resp_handles)
    }

    /// Execute a full two-way FIDL call using a **dedicated** [`Port`]
    /// (`send_pending` + `wait_pending_on_port`).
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
        let pending = self.send_pending(ordinal, flexible, req_buf, req_handles)?;
        self.wait_pending_on_port(port, key, pending, deadline, resp_buf, resp_handles)
    }
}

impl AsHandleRef for AsyncClient {
    #[inline(always)]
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
