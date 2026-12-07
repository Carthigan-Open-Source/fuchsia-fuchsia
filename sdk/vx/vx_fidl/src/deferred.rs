// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Copyable, lifetime-free [`DeferredResponder`] for Hanging-Get and watcher
//! FIDL servers (`#![forbid(unsafe_code)]`).
//!
//! Servers implementing Hanging-Get protocols (such as `regulatory_region`,
//! `memory_pressure_signaler`, and `activity`) park incoming two-way requests
//! across event-loop turns until state changes. Storing [`crate::Responder`]
//! directly is not possible across turns because it borrows a transient
//! `HandleRef<'a>`.
//!
//! [`DeferredResponder`] stores `(ordinal, channel_slot, channel_gen, txid, flexible)`
//! with a fixed 24-byte `#[repr(C)]` ABI layout and zero raw handle ownership:
//! - Servers that reuse channel/session slots pass a monotonic per-slot
//!   `channel_gen` (via [`Self::new_with_gen`] + [`Self::send_if_gen_matches`])
//!   so a deferred reply can never be sent onto a recycled connection after
//!   peer close.
//! - Servers that store `DeferredResponder` directly inside per-connection
//!   session state MUST clear it on channel close (`clear-on-close`).

#![forbid(unsafe_code)]

use core::mem::{align_of, offset_of, size_of};

use vx_zx::{HandleDisposition, HandleRef, Status};

use crate::Responder;

/// Copyable, move-safe, lifetime-free FIDL v2 deferred two-way responder
/// (`#[repr(C)]`, `24` bytes, `8`-byte aligned).
///
/// `txid == 0` marks an empty / already-consumed slot ([`Self::EMPTY`]).
#[curry::opaque]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct DeferredResponder {
    /// FIDL v2 method ordinal of the deferred two-way transaction.
    ordinal: u64,
    /// Opaque server-defined channel/session slot index identifying the peer
    /// channel in the server's live connection table.
    channel_slot: u32,
    /// Monotonic generation tag of `channel_slot` (`0` when generation checks
    /// are unused and the server enforces clear-on-close).
    channel_gen: u32,
    /// Non-zero FIDL v2 transaction identifier (`0` = empty/consumed sentinel).
    txid: u32,
    /// `true` for flexible methods (`FIDL_DYNAMIC_FLAGS_FLEXIBLE`),
    /// `false` for strict methods (`FIDL_DYNAMIC_FLAGS_STRICT`).
    flexible: bool,
    /// Explicit zero padding for deterministic `#[repr(C)]` ABI layout.
    _pad: [u8; 3],
}

const _: () = assert!(size_of::<DeferredResponder>() == 24);
const _: () = assert!(align_of::<DeferredResponder>() == 8);
const _: () = assert!(offset_of!(DeferredResponder, ordinal) == 0);
const _: () = assert!(offset_of!(DeferredResponder, channel_slot) == 8);
const _: () = assert!(offset_of!(DeferredResponder, channel_gen) == 12);
const _: () = assert!(offset_of!(DeferredResponder, txid) == 16);
const _: () = assert!(offset_of!(DeferredResponder, flexible) == 20);
const _: () = assert!(offset_of!(DeferredResponder, _pad) == 21);

impl DeferredResponder {
    /// Empty (inactive / already-consumed) sentinel (`txid == 0`, `ordinal == 0`).
    pub const EMPTY: Self = Self {
        ordinal: 0,
        channel_slot: 0,
        channel_gen: 0,
        txid: 0,
        flexible: false,
        _pad: [0; 3],
    };

    /// Construct an empty [`DeferredResponder`] (`Self::EMPTY`).
    #[inline(always)]
    pub const fn empty() -> Self {
        Self::EMPTY
    }

    /// Reset `self` to [`Self::EMPTY`] in place without inlining its layout into callers.
    #[curry::verified]
    pub fn init_empty(&mut self) {
        self.clear();
    }

    /// Construct a [`DeferredResponder`] with explicit `(channel_slot, channel_gen, txid, ordinal, flexible)`.
    #[inline(always)]
    pub const fn new_with_gen(
        channel_slot: u32,
        channel_gen: u32,
        txid: u32,
        ordinal: u64,
        flexible: bool,
    ) -> Self {
        Self { ordinal, channel_slot, channel_gen, txid, flexible, _pad: [0; 3] }
    }

    /// Construct a [`DeferredResponder`] from `(channel_slot, txid, ordinal, flexible)`
    /// (`channel_gen = 0`; callers using slot reuse should prefer [`Self::new_with_gen`]).
    #[inline(always)]
    pub const fn new(channel_slot: u32, txid: u32, ordinal: u64, flexible: bool) -> Self {
        Self::new_with_gen(channel_slot, 0, txid, ordinal, flexible)
    }

    /// Capture `(txid, ordinal)` from a live [`Responder`] with explicit slot generation.
    #[inline(always)]
    pub const fn from_responder_with_gen(
        channel_slot: u32,
        channel_gen: u32,
        responder: &Responder<'_>,
        flexible: bool,
    ) -> Self {
        Self::new_with_gen(channel_slot, channel_gen, responder.txid, responder.ordinal, flexible)
    }

    /// Capture `(txid, ordinal)` from a live [`Responder`] (`channel_gen = 0`).
    #[inline(always)]
    pub const fn from_responder(
        channel_slot: u32,
        responder: &Responder<'_>,
        flexible: bool,
    ) -> Self {
        Self::new(channel_slot, responder.txid, responder.ordinal, flexible)
    }

    /// Return `true` iff this deferred responder holds an active two-way
    /// transaction (`txid != 0 && ordinal != 0`).
    #[inline(always)]
    pub const fn is_pending(&self) -> bool {
        self.txid != 0 && self.ordinal != 0
    }

    /// Return the server's channel/session slot index.
    #[inline(always)]
    pub const fn channel_slot(&self) -> u32 {
        self.channel_slot
    }

    /// Return the server's channel/session slot generation (`0` if untagged).
    #[inline(always)]
    pub const fn channel_gen(&self) -> u32 {
        self.channel_gen
    }

    /// Return `true` iff `self` is pending and matches `(slot, gen_val)` exactly.
    #[inline(always)]
    pub const fn matches_slot(&self, slot: u32, gen_val: u32) -> bool {
        self.is_pending() && self.channel_slot == slot && self.channel_gen == gen_val
    }

    /// Return the FIDL transaction ID (`0` if empty).
    #[inline(always)]
    pub const fn txid(&self) -> u32 {
        self.txid
    }

    /// Return the FIDL method ordinal (`0` if empty).
    #[inline(always)]
    pub const fn ordinal(&self) -> u64 {
        self.ordinal
    }

    /// Return `true` iff this transaction uses flexible dynamic flags.
    #[inline(always)]
    pub const fn is_flexible(&self) -> bool {
        self.flexible
    }

    /// Reset `self` to [`Self::EMPTY`].
    #[curry::verified]
    pub fn clear(&mut self) {
        *self = Self::EMPTY;
    }

    /// Atomically consume a pending [`DeferredResponder`], resetting `self` to
    /// [`Self::EMPTY`] so the transaction can never be answered twice.
    #[inline(always)]
    pub fn take(&mut self) -> Option<Self> {
        if !self.is_pending() {
            return None;
        }
        let taken = *self;
        *self = Self::EMPTY;
        Some(taken)
    }

    /// Bind `self` back to a live borrowed channel [`HandleRef`] as a standard
    /// [`Responder`].
    #[inline(always)]
    pub const fn into_responder<'a>(self, chan: HandleRef<'a>) -> Responder<'a> {
        Responder::new(chan, self.txid, self.ordinal)
    }

    /// Write the FIDL v2 reply header into 8-byte-aligned `buf` (body at
    /// `buf[16..]`) and send `buf` + RFC-0028 `handles` dispositions on `chan`
    /// via `zx_channel_write_etc`.
    #[curry::verified]
    pub(crate) fn send(
        &self,
        chan: HandleRef<'_>,
        buf: &mut [u8],
        handles: &mut [HandleDisposition<'_>],
    ) -> Result<(), Status> {
        if !self.is_pending() {
            return Err(Status::BAD_STATE);
        }
        if chan.is_invalid() {
            return Err(Status::BAD_HANDLE);
        }
        Responder::new(chan, self.txid, self.ordinal).send(self.flexible, buf, handles)
    }

    /// Convenience handle-free variant of [`Self::send`].
    #[curry::verified]
    #[allow(dead_code)]
    pub(crate) fn send_bytes(&self, chan: HandleRef<'_>, buf: &mut [u8]) -> Result<(), Status> {
        self.send(chan, buf, &mut [])
    }

    /// Single-shot Hanging-Get reply: validates `self.is_pending()`, clears
    /// `self` to [`Self::EMPTY`] before sending, and sends `buf` + `handles`
    /// on `chan` via `zx_channel_write_etc`.
    #[curry::verified]
    pub fn send_and_clear(
        &mut self,
        chan: HandleRef<'_>,
        buf: &mut [u8],
        handles: &mut [HandleDisposition<'_>],
    ) -> Result<(), Status> {
        if !self.is_pending() {
            return Err(Status::BAD_STATE);
        }
        let resp = *self;
        *self = Self::EMPTY;
        resp.send(chan, buf, handles)
    }

    /// Generation-checked single-shot Hanging-Get reply: clears `self` and
    /// returns `Err(Status::BAD_STATE)` without touching `chan` or `handles`
    /// if `(slot, gen_val)` does not match `(self.channel_slot, self.channel_gen)`
    /// (preventing replies from ever leaking onto a reused channel slot).
    #[curry::verified]
    pub fn send_if_gen_matches(
        &mut self,
        slot: u32,
        gen_val: u32,
        chan: HandleRef<'_>,
        buf: &mut [u8],
        handles: &mut [HandleDisposition<'_>],
    ) -> Result<(), Status> {
        if !self.matches_slot(slot, gen_val) {
            *self = Self::EMPTY;
            return Err(Status::BAD_STATE);
        }
        let resp = *self;
        *self = Self::EMPTY;
        resp.send(chan, buf, handles)
    }

    /// Single-shot handle-free Hanging-Get reply combining [`Self::send_and_clear`]
    /// with an empty handle slice.
    #[curry::verified]
    pub fn send_bytes_and_clear(
        &mut self,
        chan: HandleRef<'_>,
        buf: &mut [u8],
    ) -> Result<(), Status> {
        self.send_and_clear(chan, buf, &mut [])
    }
}

impl Default for DeferredResponder {
    #[inline(always)]
    fn default() -> Self {
        Self::empty()
    }
}
