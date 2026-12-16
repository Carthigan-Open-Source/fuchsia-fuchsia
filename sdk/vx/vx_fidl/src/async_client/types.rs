// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compact `#[curry::stable]` transaction descriptors and receive outcomes for
//! `vx_fidl_async_client`.

use core::num::NonZeroU32;

use vx_types::ZxTime;
use vx_zx::{Port, Status};

/// Bitmask for userspace-allocated FIDL two-way `txid`s (`1..=0x7FFF_FFFF`).
///
/// Zircon reserves `0x8000_0000..=0xFFFF_FFFF` for kernel `zx_channel_call`
/// allocations (`kUserspaceTxidMask`), so masking with `0x7FFF_FFFF` ensures
/// async client calls never collide with synchronous `SynchronousProxy` calls.
pub const USERSPACE_TXID_MASK: u32 = 0x7FFF_FFFF;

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

/// Byte and handle counts of a validated two-way FIDL reply or server event.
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

    /// Number of populated `HandleInfo` entries (`usize`).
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

/// Non-blocking poll result for [`crate::poll_reply`].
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

/// Compact non-SRET classification returned by [`crate::validate_reply_header`]
/// and [`crate::read_reply_matching_txid_into`], disambiguating internal loop
/// states from terminal RFC-0053 epitaph statuses (which may legitimately carry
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

/// Single-message non-blocking receive result for [`crate::read_reply_matching_txid`]
/// and [`crate::AsyncClient::read_pending`].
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
