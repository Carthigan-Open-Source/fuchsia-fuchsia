// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Common `#![no_std]` FIDL v2 transactional channel runtime, endpoints, and
//! protocol traits.
//!
//! Provides:
//! - [`endpoints`]: Fuchsia-aligned `ClientEnd`, `ServerEnd`, `ProtocolMarker`,
//!   `DiscoverableProtocolMarker`, `SynchronousProxy`, `create_endpoints`, and
//!   `create_sync_proxy`.
//! - [`AlignedBuf`]: 8-byte-aligned fixed-capacity stack scratch buffer
//!   (zero-instruction `uninit`, `.fill(0)` `as_zeroed_mut`).
//! - [`Responder`], [`EventSender`], and [`FidlProtocol`]: server-side typed
//!   request decoding and reply/event framing using [`vx_zx`] RAII handles and
//!   [`Status`].
//! - [`server`]: unified generic FIDL channel dispatch and `vx_async`
//!   `PacketReceiverFn` adapters.
#![no_std]

pub mod deferred;
pub mod endpoints;
pub mod server;

use core::mem::MaybeUninit;
use vx_fidl_wire::{FIDL_HEADER_SIZE, FIDL_ORDINAL_EPITAPH, decode_epitaph_raw, write_header};
use vx_types::{ZX_CHANNEL_MAX_MSG_BYTES, ZX_CHANNEL_MAX_MSG_HANDLES};
use vx_zx::AsHandleRef;

pub use deferred::DeferredResponder;

pub use endpoints::{
    ClientEnd, DiscoverableProtocolMarker, ProtocolMarker, ServerEnd, SynchronousProxy,
    create_endpoints, create_sync_proxy,
};
pub use vx_zx::{
    Channel, Handle, HandleDisposition, HandleInfo, HandleRef, NullableHandle, Status,
};

#[inline(always)]
fn check_rx_bounds_inline(buf: &[u8], ordinal: u64) -> Result<(), Status> {
    if ((buf.as_ptr() as usize) & 7) != 0 || ordinal == 0 || ordinal == FIDL_ORDINAL_EPITAPH {
        return Err(Status::INVALID_ARGS);
    }
    if buf.len() < FIDL_HEADER_SIZE {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    Ok(())
}

#[inline(always)]
fn check_tx_bounds_inline(buf: &[u8], ordinal: u64, handles_len: usize) -> Result<(), Status> {
    check_rx_bounds_inline(buf, ordinal)?;
    if buf.len() > (ZX_CHANNEL_MAX_MSG_BYTES as usize)
        || handles_len > (ZX_CHANNEL_MAX_MSG_HANDLES as usize)
    {
        return Err(Status::OUT_OF_RANGE);
    }
    Ok(())
}

/// Validate buffer alignment, minimum header size, and non-epitaph non-zero
/// ordinal for FIDL message receive paths (allowing oversized receive buffers).
#[curry::verified]
pub fn check_rx_bounds(buf: &[u8], ordinal: u64) -> Result<(), Status> {
    check_rx_bounds_inline(buf, ordinal)
}

/// Validate send-side alignment, ordinal, minimum header size, and Zircon
/// channel message limits.
#[curry::verified]
pub fn check_tx_bounds(buf: &[u8], ordinal: u64, handles_len: usize) -> Result<(), Status> {
    check_tx_bounds_inline(buf, ordinal, handles_len)
}

/// Decode a canonical 24-byte FIDL v2 epitaph message from 8-byte-aligned `msg`.
///
/// Any negative raw status (`< 0`, including [`Status::NEXT`] and
/// [`Status::SHOULD_WAIT`]) is returned verbatim per RFC-0053; non-negative raw
/// statuses (`>= 0`, including `ZX_OK`) map to [`Status::PEER_CLOSED`].
#[curry::verified]
pub fn decode_epitaph(msg: &[u8]) -> Option<Status> {
    let raw_err = decode_epitaph_raw(msg)?;
    Some(if raw_err < 0 { Status::err_from_raw(raw_err) } else { Status::PEER_CLOSED })
}

/// Zero-initialize `buf` in place and return it as a mutable byte slice.
#[curry::verified]
pub fn zero_init_bytes(buf: &mut [MaybeUninit<u8>]) -> &mut [u8] {
    let ptr = buf.as_mut_ptr().cast::<u8>();
    let len = buf.len();
    // SAFETY: `buf` is uniquely borrowed and valid for writes of `len` bytes;
    // zero-initializing every byte upholds `u8`'s initialization invariant.
    unsafe {
        core::ptr::write_bytes(ptr, 0, len);
        core::slice::from_raw_parts_mut(ptr, len)
    }
}

/// 8-byte-aligned fixed-capacity scratch buffer for zero-`unsafe` FIDL
/// encoding, decoding, and RFC-0120 persistence.
#[curry::stable(generic)]
#[repr(C, align(8))]
pub struct AlignedBuf<const N: usize> {
    bytes: MaybeUninit<[u8; N]>,
}

impl<const N: usize> AlignedBuf<N> {
    /// Create an uninitialized 8-byte-aligned buffer (0 instructions, never emits `memset`).
    #[inline(always)]
    pub const fn uninit() -> Self {
        Self { bytes: MaybeUninit::uninit() }
    }

    /// Return an 8-byte-aligned mutable byte pointer to the buffer.
    #[inline(always)]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.bytes.as_mut_ptr() as *mut u8
    }

    /// Return an 8-byte-aligned mutable slice of uninitialized bytes without
    /// zeroing first.
    ///
    /// Suitable for write-only receive buffers (`Channel::call_uninit`,
    /// `Channel::read_uninit`, `Channel::read_etc_uninit`). Never emits `memset`.
    #[inline(always)]
    pub fn as_uninit_bytes_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        // SAFETY: `self.bytes` is `N` bytes of aligned `MaybeUninit<[u8; N]>` storage,
        // which has the exact same layout as `[MaybeUninit<u8>; N]`.
        unsafe {
            core::slice::from_raw_parts_mut(self.bytes.as_mut_ptr() as *mut MaybeUninit<u8>, N)
        }
    }

    /// Zero the buffer in place and return it as an 8-byte-aligned mutable byte slice.
    #[inline(always)]
    pub fn as_zeroed_mut(&mut self) -> &mut [u8] {
        zero_init_bytes(self.as_uninit_bytes_mut())
    }
}

/// RFC-0138 protocol openness qualifier governing server-side handling of
/// unrecognized method ordinals.
#[curry::stable]
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum ProtocolOpenness {
    /// Closed protocol: every unrecognized ordinal tears down the channel.
    Closed = 0,
    /// Ajar protocol: unrecognized flexible one-way requests are accepted
    /// (with attached handles closed); unrecognized strict or two-way requests
    /// tear down the channel.
    Ajar = 1,
    /// Open protocol: unrecognized flexible one-way requests are accepted;
    /// unrecognized flexible two-way requests receive an automatic 32-byte
    /// RFC-0138 `FrameworkErr::UnknownMethod` (`-2i32`) reply; unrecognized
    /// strict requests tear down the channel.
    Open = 2,
}

/// Compile-time metadata, stack receive storage, and request decoder for a
/// generated FIDL server protocol.
///
/// Implemented automatically by `//tools/fidl/fidlgen_curry` on each protocol's
/// `<Protocol>Marker` type so `vx_component::ServiceFs::add_fidl_service` can
/// wire channel I/O, validation, and dispatch with zero heap allocation and
/// zero `unsafe` in server code.
pub trait FidlProtocol {
    /// Discoverable protocol name (without `"svc/"` prefix), e.g.
    /// `"fuchsia.examples.Echo"`.
    const PROTOCOL_NAME: &'static str;

    /// RFC-0138 protocol openness (`Closed` by default).
    const OPENNESS: ProtocolOpenness = ProtocolOpenness::Closed;

    /// Relocation-free `.rodata` RFC-0138 openness & known-request-ordinal table.
    ///
    /// Format: `[openness_tag, count, ord_0, ..., ord_{count-1}]` where
    /// `openness_tag` is `ProtocolOpenness as u64` (`0` = Closed, `1` = Ajar,
    /// `2` = Open) and `count == OPENNESS_TABLE.len() - 2`. Contains pure `u64`
    /// words (zero internal pointers -> zero `.data.rel.ro` / `.rela.dyn`).
    const OPENNESS_TABLE: &'static [u64] = &[0, 0];

    /// Maximum incoming request message size in bytes (8-byte aligned).
    const MAX_MSG_BYTES: usize;

    /// Maximum incoming handle count per request (`0` for handle-free protocols).
    const MAX_HANDLES: usize;

    /// 8-byte-aligned backing storage for one incoming request (`[u64; N]`).
    type MsgBuf;

    /// Handle backing storage for one incoming request (`[HandleInfo; M]`).
    type HandleBuf;

    /// Decoded request enum borrowing the receive buffer and channel.
    type Request<'a>;

    /// Protocol control handle / event sender (`()` if the protocol has no events).
    type ControlHandle<'a>;

    /// Return an 8-byte-aligned mutable slice of uninitialized bytes into `buf`
    /// (capacity `Self::MAX_MSG_BYTES`).
    #[inline(always)]
    fn msg_buf_bytes(buf: &mut MaybeUninit<Self::MsgBuf>) -> &mut [MaybeUninit<u8>] {
        const {
            assert!(
                core::mem::size_of::<Self::MsgBuf>() >= Self::MAX_MSG_BYTES,
                "FidlProtocol::MsgBuf must be at least MAX_MSG_BYTES bytes",
            );
            assert!(
                core::mem::align_of::<Self::MsgBuf>() >= 8,
                "FidlProtocol::MsgBuf must be at least 8-byte aligned",
            );
        }
        // SAFETY: `buf` is valid for `size_of::<Self::MsgBuf>()` bytes of `MaybeUninit<u8>`,
        // and the compile-time assertions above guarantee `Self::MAX_MSG_BYTES` fits in `buf`.
        unsafe {
            core::slice::from_raw_parts_mut(
                buf.as_mut_ptr() as *mut MaybeUninit<u8>,
                Self::MAX_MSG_BYTES,
            )
        }
    }

    /// Construct an empty initialized `HandleBuf` (`HandleInfo::invalid()` slots).
    fn init_handle_buf() -> Self::HandleBuf;

    /// Borrow `buf` as a mutable `[HandleInfo]` slice (capacity `Self::MAX_HANDLES`).
    fn handle_buf_slice(buf: &mut Self::HandleBuf) -> &mut [HandleInfo];

    /// Validate and decode a received message into a typed request, taking RAII
    /// ownership of transferred handles out of `handles` on `Some(...)`.
    fn decode<'a>(
        chan: HandleRef<'a>,
        msg: &'a [u8],
        handles: &'a mut [HandleInfo],
    ) -> Option<Self::Request<'a>>;

    /// Construct the protocol's control handle / event sender for `chan`.
    fn control_handle<'a>(chan: HandleRef<'a>) -> Self::ControlHandle<'a>;
}

/// Server responder bound to a `(channel, txid, ordinal)` two-way FIDL transaction.
#[curry::stable]
#[repr(C)]
pub struct Responder<'a> {
    pub ordinal: u64,
    pub chan: HandleRef<'a>,
    pub txid: u32,
}

const _: () = assert!(core::mem::size_of::<Responder<'_>>() == 16);
const _: () = assert!(core::mem::align_of::<Responder<'_>>() == 8);
const _: () = assert!(core::mem::offset_of!(Responder<'_>, ordinal) == 0);
const _: () = assert!(core::mem::offset_of!(Responder<'_>, chan) == 8);
const _: () = assert!(core::mem::offset_of!(Responder<'_>, txid) == 12);

impl<'a> Responder<'a> {
    /// Construct a `Responder` for a validated two-way request.
    #[inline(always)]
    pub const fn new(chan: HandleRef<'a>, txid: u32, ordinal: u64) -> Self {
        Self { chan, txid, ordinal }
    }

    /// Borrow the underlying channel handle reference.
    #[inline(always)]
    pub fn channel(&self) -> HandleRef<'_> {
        self.chan.as_handle_ref()
    }

    #[inline(always)]
    pub(crate) fn write_and_send(
        &self,
        flexible: bool,
        buf: &mut [u8],
        handles: &mut [HandleDisposition<'_>],
    ) -> Result<(), Status> {
        if !write_header(buf, self.txid, self.ordinal, flexible) {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        // SAFETY: `self.chan` is a borrowed live channel handle valid for the call.
        let chan = unsafe { Channel::from_handle_ref(self.chan.as_handle_ref()) };
        chan.write_etc(buf, handles)
    }

    /// Write the transactional header for `self` into 8-byte-aligned `buf`
    /// (body at `buf[16..]`) and send `buf` and RFC-0028 `handles` dispositions
    /// on `self.chan` via `zx_channel_write_etc`.
    #[curry::verified]
    pub fn send(
        &self,
        flexible: bool,
        buf: &mut [u8],
        handles: &mut [HandleDisposition<'_>],
    ) -> Result<(), Status> {
        check_tx_bounds_inline(buf, self.ordinal, handles.len())?;
        self.write_and_send(flexible, buf, handles)
    }
}

/// Server event sender bound to a protocol channel (`txid = 0` per FIDL v2).
#[curry::stable]
#[repr(transparent)]
pub struct EventSender<'a> {
    pub chan: HandleRef<'a>,
}

const _: () = assert!(core::mem::size_of::<EventSender<'_>>() == 4);
const _: () = assert!(core::mem::align_of::<EventSender<'_>>() == 4);

impl<'a> EventSender<'a> {
    /// Construct an `EventSender` for `chan`.
    #[inline(always)]
    pub const fn new(chan: HandleRef<'a>) -> Self {
        Self { chan }
    }

    /// Borrow the underlying channel handle reference.
    #[inline(always)]
    pub fn channel(&self) -> HandleRef<'_> {
        self.chan.as_handle_ref()
    }

    /// Write a canonical FIDL v2 event header (`txid = 0`, `ordinal`) into
    /// 8-byte-aligned `buf` (body at `buf[16..]`) and send `buf` and RFC-0028
    /// `handles` dispositions via `zx_channel_write_etc`.
    #[curry::verified]
    pub fn send(
        &self,
        ordinal: u64,
        flexible: bool,
        buf: &mut [u8],
        handles: &mut [HandleDisposition<'_>],
    ) -> Result<(), Status> {
        Responder::new(self.chan.as_handle_ref(), 0, ordinal).send(flexible, buf, handles)
    }
}
