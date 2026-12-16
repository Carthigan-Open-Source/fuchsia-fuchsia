// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verification-friendly `#![no_std]` Zircon port reactor mirroring Fuchsia's
//! `fuchsia_async::LocalExecutor` + `PacketReceiver` layer.
//!
//! Provides a slice-backed [`Executor`] and opaque ABA-safe [`ReceiverSlot`]
//! table with zero heap allocation, zero panics, and RAII handle-ownership
//! invariants:
//!
//! - [`ReceiverSlot`]: opaque `#[repr(C)]` slot carrying a monotonic 48-bit
//!   generation counter so recycled slots never misroute stale port packets
//!   (`key = (generation << 16) | slot_idx`).
//! - [`Executor`]: owns a [`Port`] and borrows `&'a mut [ReceiverSlot]`,
//!   providing [`Executor::new`], [`Executor::register`],
//!   [`Executor::close_all`], and [`Executor::run_singlethreaded`], with RAII
//!   [`Drop`] canceling pending waits and closing every active slot and the
//!   port on any exit path.
//! - [`find_free_slot`] / [`has_active_slots`]: pure read-only 0B-frame leaves.
//! - [`arm_slot`] / [`cancel_slot`]: arm one-shot `zx_object_wait_async` waits
//!   and cancel pending waits/packets via `zx_port_cancel_key` (`Port::cancel`).
//! - [`register_slot`]: finds a free slot, advances its generation, arms
//!   `handle` on `port` with the generation-tagged key, and stores the
//!   [`ReceiverSlot`] entry; closes `handle` cleanly via RAII on failure.
//! - [`close_all`] / [`run_singlethreaded`]: convenience wrappers over
//!   [`Executor::from_parts`].
//! - [`timer`]: virtualized cooperative guest timers ([`Timer`],
//!   [`MonotonicInstant`], [`BootInstant`], [`sleep_until`]).
#![no_std]
#![deny(unsafe_code)]

pub mod timer;

use core::mem::{ManuallyDrop, MaybeUninit};

use vx_types::{
    ZX_HANDLE_INVALID, ZX_PKT_TYPE_SIGNAL_ONE, ZX_PKT_TYPE_USER, ZX_TIME_INFINITE,
    ZX_WAIT_ASYNC_ONCE, ZxHandle,
};

pub use timer::{BootInstant, MonotonicInstant, Timer, sleep_until, sleep_until_instant};
pub use vx_zx::{AsHandleRef, Channel, Handle, HandleRef, NullableHandle, Port, Signals, Status};

/// Default Zircon channel signals waited on for readable messages or peer closure.
pub const CHANNEL_WAIT_SIGNALS: Signals =
    Signals::CHANNEL_READABLE.union(Signals::CHANNEL_PEER_CLOSED);

/// Number of low bits reserved for the slot index in an ABA-safe port key.
const SLOT_IDX_BITS: u32 = 16;

/// Bitmask extracting the 16-bit slot index from a port wait key.
const SLOT_IDX_MASK: u64 = (1u64 << SLOT_IDX_BITS) - 1;

/// Maximum slot index representable in an ABA-safe port wait key (`65_535`).
pub const MAX_SLOT_IDX: usize = SLOT_IDX_MASK as usize;

/// Bitmask for the 48-bit monotonic slot generation counter (`1..=GENERATION_MASK`).
const GENERATION_MASK: u64 = (1u64 << (u64::BITS - SLOT_IDX_BITS)) - 1;

/// Advance a 48-bit slot generation counter monotonically, skipping `0` on wrap.
#[inline(always)]
const fn next_generation(generation: u64) -> u64 {
    let next = generation.wrapping_add(1) & GENERATION_MASK;
    if next == 0 { 1 } else { next }
}

/// Encode `(generation, slot_idx)` into an ABA-safe 64-bit Zircon port key:
/// `((generation & ((1 << 48) - 1)) << 16) | (slot_idx as u64 & 0xffff)`.
#[curry::verified]
pub const fn encode_port_key(generation: u64, slot_idx: usize) -> u64 {
    ((generation & GENERATION_MASK) << SLOT_IDX_BITS) | ((slot_idx as u64) & SLOT_IDX_MASK)
}

/// Decode an ABA-safe 64-bit Zircon port key into `(generation, slot_idx)`.
#[curry::verified]
pub const fn decode_port_key(key: u64) -> (u64, usize) {
    (key >> SLOT_IDX_BITS, (key & SLOT_IDX_MASK) as usize)
}

/// Classification of a Zircon port packet (`zx_port_packet_t::type`).
#[curry::stable]
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PacketKind {
    /// User-queued packet (`ZX_PKT_TYPE_USER`, `0`).
    User = 0,
    /// One-shot async signal wait notification (`ZX_PKT_TYPE_SIGNAL_ONE`, `1`).
    SignalOne = 1,
    /// Other kernel packet type (guest, interrupt, page request, or unknown).
    Other = 2,
}

impl PacketKind {
    /// Classify a raw `zx_packet_type_t` (`ZxPortPacket::pkt_type`).
    #[curry::verified]
    pub const fn from_raw(pkt_type: u32) -> Self {
        match pkt_type {
            ZX_PKT_TYPE_USER => Self::User,
            ZX_PKT_TYPE_SIGNAL_ONE => Self::SignalOne,
            _ => Self::Other,
        }
    }
}

/// Action returned by a [`PacketReceiverFn`] callback after handling a packet.
#[curry::stable]
#[repr(u32)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum PacketAction {
    /// Close the slot's handle, cancel any pending wait, and free the slot.
    Close = 0,
    /// Re-arm the same handle and signals on the port.
    Rearm = 1,
    /// Stop the single-threaded executor loop cleanly.
    Stop = 2,
}

/// Packet receiver callback invoked when an armed handle fires on `port`.
///
/// A receiver may also register new handles into `slots` using [`register_slot`]
/// (or [`register_slot_with_key_base`] when `slots` uses a non-zero `key_base`,
/// since `slot_idx` is always table-local).
pub type PacketReceiverFn = fn(
    port: &Port,
    slots: &mut [ReceiverSlot],
    slot_idx: usize,
    handle: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction;

/// Opaque entry in the executor's parametric packet-receiver table (`32` bytes,
/// `8`-byte aligned for `+strict-align`).
///
/// Carries an owned [`NullableHandle`] (dropped via auto-generated
/// [`ReceiverSlot::sealed_drop`]) and a monotonic 48-bit generation counter
/// that prevents stale port packets from being misrouted after slot reuse (ABA).
#[curry::opaque(drop = Self::reset_metadata)]
#[repr(C)]
pub struct ReceiverSlot {
    #[owned]
    handle: NullableHandle,
    signals: Signals,
    receiver: Option<PacketReceiverFn>,
    ctx: *mut u8,
    generation: u64,
}

const _: () = assert!(core::mem::size_of::<ReceiverSlot>() == 32);
const _: () = assert!(core::mem::align_of::<ReceiverSlot>() == 8);
const _: () = assert!(core::mem::offset_of!(ReceiverSlot, handle) == 0);
const _: () = assert!(core::mem::offset_of!(ReceiverSlot, signals) == 4);
const _: () = assert!(core::mem::offset_of!(ReceiverSlot, receiver) == 8);
const _: () = assert!(core::mem::offset_of!(ReceiverSlot, ctx) == 16);
const _: () = assert!(core::mem::offset_of!(ReceiverSlot, generation) == 24);

impl Default for ReceiverSlot {
    #[inline(always)]
    fn default() -> Self {
        Self::EMPTY
    }
}

impl ReceiverSlot {
    /// Empty (all-zero) slot sentinel (`generation == 0`, inactive).
    pub const EMPTY: Self = Self {
        handle: ManuallyDrop::new(NullableHandle::invalid()),
        signals: Signals::NONE,
        receiver: None,
        ctx: core::ptr::null_mut(),
        generation: 0,
    };

    /// Pre-drop hook invoked by `#[curry::opaque]`'s generated
    /// [`Self::sealed_drop`] before closing `self.handle`: clears metadata and
    /// monotonically advances `self.generation` (skipping `0`) so any already-
    /// queued port packets carrying the prior generation are rejected.
    #[inline(always)]
    fn reset_metadata(&mut self) {
        self.signals = Signals::NONE;
        self.receiver = None;
        self.ctx = core::ptr::null_mut();
        self.generation = next_generation(self.generation);
    }

    /// Initialize an uninitialized [`ReceiverSlot`] to [`ReceiverSlot::EMPTY`]
    /// without exposing private field layout to callers.
    #[curry::verified]
    pub fn init_empty_uninit(out: &mut MaybeUninit<Self>) {
        out.write(Self::EMPTY);
    }

    /// Return `true` iff this slot currently owns a valid handle and a
    /// registered packet receiver callback.
    #[curry::verified]
    pub fn is_active(&self) -> bool {
        !self.handle.is_invalid() && self.receiver.is_some()
    }

    /// Return `true` iff this slot is completely free (`find_free_slot` eligible).
    #[curry::verified]
    pub fn is_empty(&self) -> bool {
        self.handle.is_invalid() && self.receiver.is_none()
    }

    /// Return the raw Zircon handle currently stored in this slot
    /// (`ZX_HANDLE_INVALID` if empty or mid-dispatch).
    #[curry::verified]
    pub fn raw_handle(&self) -> ZxHandle {
        self.handle.raw_handle()
    }

    /// Return the armed [`Signals`] mask for this slot.
    #[curry::verified]
    pub fn signals(&self) -> Signals {
        self.signals
    }

    /// Return the registered [`PacketReceiverFn`] callback for this slot, if any.
    #[curry::verified]
    pub fn receiver(&self) -> Option<PacketReceiverFn> {
        self.receiver
    }

    /// Return the opaque callback context pointer stored in this slot.
    #[curry::verified]
    pub fn ctx(&self) -> *mut u8 {
        self.ctx
    }

    /// Return the current monotonic 48-bit generation tag for this slot.
    #[curry::verified]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Close any owned handle, clear metadata, and monotonically increment this
    /// slot's generation counter.
    #[curry::verified]
    pub fn clear(&mut self) {
        self.reset_metadata();
        let _ = core::mem::take(&mut *self.handle);
    }

    /// Cancel any pending async wait and queued packets on `port` matching this
    /// slot's generation-tagged key for `key_idx` via `zx_port_cancel_key`,
    /// then close the handle, clear metadata, and advance the slot's generation
    /// counter.
    ///
    /// For slots registered via [`register_slot_with_key_base`], pass
    /// `key_base + slot_idx` or call [`Self::clear_on_port_with_key_base`].
    #[curry::verified]
    pub fn clear_on_port(&mut self, port: &Port, key_idx: usize) {
        if !port.is_invalid() && !self.handle.is_invalid() && key_idx <= MAX_SLOT_IDX {
            let key = encode_port_key(self.generation, key_idx);
            let _ = cancel_slot(port, key);
        }
        self.clear();
    }

    /// Cancel any pending async wait and queued packets on `port` for a slot
    /// registered via [`register_slot_with_key_base`] at `key_base + slot_idx`,
    /// then close the handle, clear metadata, and advance the slot's generation.
    ///
    /// If `key_base + slot_idx` overflows or exceeds [`MAX_SLOT_IDX`], skips
    /// port cancellation and still clears the slot.
    #[curry::verified]
    pub fn clear_on_port_with_key_base(&mut self, port: &Port, key_base: usize, slot_idx: usize) {
        if let Some(key_idx) = key_base.checked_add(slot_idx) {
            self.clear_on_port(port, key_idx);
        } else {
            self.clear();
        }
    }
}

/// Initialize every element of `slots` to [`ReceiverSlot::EMPTY`] in place
/// without exposing `ReceiverSlot` layout into caller object code.
#[curry::verified]
pub fn init_slots_empty(slots: &mut [MaybeUninit<ReceiverSlot>]) {
    let mut i: usize = 0;
    while let Some(slot) = slots.get_mut(i) {
        slot.write(ReceiverSlot::EMPTY);
        i += 1;
    }
}

/// Close every valid handle in `slots`, clear metadata, and advance each
/// slot's generation.
///
/// Used during [`Executor`] construction and final teardown right before
/// closing the owned [`Port`] (closing the port automatically cancels all
/// pending waits and discards queued packets, avoiding redundant per-slot
/// `zx_port_cancel_key` syscalls).
#[curry::verified]
pub fn clear_slots(slots: &mut [ReceiverSlot]) {
    let mut idx: usize = 0;
    while let Some(slot) = slots.get_mut(idx) {
        slot.clear();
        idx += 1;
    }
}

/// Single-threaded Zircon port reactor owning a [`Port`] and borrowing a
/// caller-supplied [`ReceiverSlot`] table.
///
/// Opaque `#[repr(C)]` aggregate (`24` bytes, `8`-byte aligned): constructors,
/// accessors, and auto-generated [`Executor::sealed_drop`] are non-inlined
/// `#[curry::verified]` functions, and [`Drop`] delegates exclusively to
/// [`Executor::sealed_drop`] so callers never inline field layout or per-field
/// drop glue.
#[curry::opaque(drop = Self::clear_slots)]
#[repr(C)]
pub struct Executor<'a> {
    slots: &'a mut [ReceiverSlot],
    #[owned]
    port: Port,
}

const _: () = assert!(core::mem::size_of::<Executor<'_>>() == 24);
const _: () = assert!(core::mem::align_of::<Executor<'_>>() == 8);
const _: () = assert!(core::mem::offset_of!(Executor<'_>, slots) == 0);
const _: () = assert!(core::mem::offset_of!(Executor<'_>, port) == 16);

impl<'a> Executor<'a> {
    /// Pre-drop hook invoked by `#[curry::opaque]`'s generated
    /// [`Self::sealed_drop`] before closing `self.port`: closes every valid
    /// handle in `slots`, advances slot generations, and detaches the borrowed
    /// slot slice (closing `self.port` immediately afterward discards all
    /// pending waits and queued packets).
    #[inline(always)]
    fn clear_slots(&mut self) {
        clear_slots(self.slots);
        self.slots = &mut [];
    }

    /// Construct an empty inactive [`Executor`] holding an empty slot slice
    /// and [`Port::invalid()`], suitable for out-parameter initialization via
    /// [`Executor::new_into`] or [`Executor::from_parts_into`].
    #[curry::verified]
    pub fn empty() -> Self {
        Self { slots: &mut [], port: ManuallyDrop::new(Port::invalid()) }
    }

    /// Reset `self` to the empty inactive state in place, closing any active
    /// slot handles and the owned [`Port`].
    #[curry::verified]
    pub fn init_empty(&mut self) {
        *self = Self { slots: &mut [], port: ManuallyDrop::new(Port::invalid()) };
    }

    /// Create a fresh [`Port`], clear all entries in `slots`, and write the
    /// initialized [`Executor`] into `out` (closing any previously owned
    /// resources in `out` first).
    ///
    /// Non-`sret` out-parameter counterpart to [`Executor::new`], keeping the
    /// ABI return value to a register-sized `Result<(), Status>`.
    #[curry::verified]
    pub fn new_into(slots: &'a mut [ReceiverSlot], out: &mut Self) -> Result<(), Status> {
        let port = Port::create()?;
        clear_slots(slots);
        *out = Self { slots, port: ManuallyDrop::new(port) };
        Ok(())
    }

    /// Create a fresh [`Port`], clear all entries in `slots`, and return a new
    /// [`Executor`].
    #[curry::verified]
    pub fn new(slots: &'a mut [ReceiverSlot]) -> Result<Self, Status> {
        let port = Port::create()?;
        clear_slots(slots);
        Ok(Self { slots, port: ManuallyDrop::new(port) })
    }

    /// Initialize `out` from an existing [`Port`] and pre-initialized `slots`
    /// slice (closing any previously owned resources in `out` first).
    ///
    /// Non-`sret` out-parameter counterpart to [`Executor::from_parts`].
    #[curry::verified]
    pub fn from_parts_into(port: Port, slots: &'a mut [ReceiverSlot], out: &mut Self) {
        *out = Self { slots, port: ManuallyDrop::new(port) };
    }

    /// Construct an [`Executor`] from an existing [`Port`] and pre-initialized
    /// `slots` slice.
    #[curry::verified]
    pub fn from_parts(port: Port, slots: &'a mut [ReceiverSlot]) -> Self {
        Self { slots, port: ManuallyDrop::new(port) }
    }

    /// Return `true` iff this executor holds a valid (non-invalid) [`Port`].
    #[curry::verified]
    pub fn has_port(&self) -> bool {
        !self.port.is_invalid()
    }

    /// Borrow the underlying Zircon [`Port`].
    #[curry::verified]
    pub fn port(&self) -> &Port {
        &self.port
    }

    /// Borrow the underlying [`ReceiverSlot`] slice.
    #[curry::verified]
    pub fn slots(&mut self) -> &mut [ReceiverSlot] {
        self.slots
    }

    /// Return the number of slots in the underlying [`ReceiverSlot`] slice.
    #[curry::verified]
    pub fn slots_len(&self) -> usize {
        self.slots.len()
    }

    /// Register `handle` into the first free slot, arming it on this
    /// executor's port with an ABA-safe generation-tagged key and `signals`.
    #[curry::verified]
    pub fn register(
        &mut self,
        handle: Handle,
        signals: Signals,
        receiver: PacketReceiverFn,
        ctx: *mut u8,
    ) -> Result<usize, Status> {
        register_slot(&self.port, self.slots, handle, signals, receiver, ctx)
    }

    /// Cancel pending waits, close every valid handle in `slots`, and close the
    /// port.
    #[curry::verified]
    pub fn close_all(self) {
        drop(self);
    }

    /// Run the single-threaded Zircon port reactor over `self`.
    ///
    /// Exits cleanly (`Ok(())`) as soon as no active slots remain (preventing
    /// deadlock when all slots close without returning [`PacketAction::Stop`]).
    ///
    /// Otherwise loops `port.wait(ZX_TIME_INFINITE)`:
    /// - [`PacketKind::User`]: safely ignored without inspecting signal payload
    ///   or mutating any slot.
    /// - [`PacketKind::Other`]: returns `Err(Status::NOT_SUPPORTED)` cleanly.
    /// - [`PacketKind::SignalOne`]: decodes `(pkt_gen, slot_idx)` from
    ///   `pkt.key`, drops stale/mismatched packets whenever `pkt_gen == 0`,
    ///   `slot_idx >= slots.len()`, `!slot.is_active()`, or
    ///   `slot.generation() != pkt_gen`, and otherwise invokes
    ///   `recv(&port, slots, slot_idx, h_ref, observed, ctx)`:
    ///   - [`PacketAction::Stop`]: cancels wait, closes handle, clears slot,
    ///     and exits the loop cleanly (`Ok(())`).
    ///   - [`PacketAction::Rearm`]: re-arms the slot's handle and signals with
    ///     the same generation-tagged key (canceling, closing, and clearing the
    ///     slot if re-arm fails).
    ///   - [`PacketAction::Close`]: calls `zx_port_cancel_key`, closes the slot's
    ///     handle, clears the slot, and increments its generation.
    ///
    /// Cancels and closes all remaining active slot handles and the port via
    /// RAII [`Drop`] before returning.
    #[curry::verified]
    pub fn run_singlethreaded(mut self) -> Result<(), Status> {
        self.run_singlethreaded_in_place()
    }

    /// Borrowed counterpart to [`Executor::run_singlethreaded`] that avoids
    /// passing the 24-byte opaque [`Executor`] by value across verified seams.
    ///
    /// Resets `self` to the empty inactive state via [`Executor::init_empty`]
    /// (canceling and closing all remaining active slot handles and the port)
    /// before returning on every exit path.
    #[curry::verified]
    pub fn run_singlethreaded_in_place(&mut self) -> Result<(), Status> {
        let res = loop {
            if !has_active_slots(self.slots) {
                break Ok(());
            }
            let pkt = match self.port.wait(ZX_TIME_INFINITE) {
                Ok(pkt) => pkt,
                Err(err) => break Err(err),
            };
            match PacketKind::from_raw(pkt.pkt_type) {
                PacketKind::User => continue,
                PacketKind::Other => break Err(Status::NOT_SUPPORTED),
                PacketKind::SignalOne => {}
            }
            let observed = Signals::from_bits_retain(pkt.signal.observed);
            if let Some(PacketAction::Stop) =
                dispatch_slot_packet(&self.port, self.slots, pkt.key, observed)
            {
                break Ok(());
            }
        };
        self.init_empty();
        res
    }
}

#[curry::verified]
fn take_slot_at(slots: &mut [ReceiverSlot], idx: usize, pkt_gen: u64) -> Option<Handle> {
    if pkt_gen == 0 {
        return None;
    }
    let slot = slots.get_mut(idx)?;
    if slot.handle.is_invalid() || slot.generation != pkt_gen {
        return None;
    }
    if slot.receiver.is_none() {
        slot.clear();
        return None;
    }
    Handle::try_from(core::mem::take(&mut *slot.handle)).ok()
}

/// Validate an incoming `ZX_PKT_TYPE_SIGNAL_ONE` packet key against `slots`
/// and take ownership of the matching slot's [`Handle`].
///
/// Drops stale or malformed packets (`pkt_gen == 0`, out-of-bounds `idx`,
/// inactive slot, or generation mismatch) by returning `None`. On match,
/// returns `Some((idx, handle))` while keeping `slot.receiver` and `slot.ctx`
/// intact so `find_free_slot` will not reuse `idx` during callback execution
/// and callers may inspect `slots[idx].receiver()` / `slots[idx].ctx()`.
#[curry::verified]
pub fn take_slot_for_packet(slots: &mut [ReceiverSlot], pkt_key: u64) -> Option<(usize, Handle)> {
    let (pkt_gen, idx) = decode_port_key(pkt_key);
    let owned = take_slot_at(slots, idx, pkt_gen)?;
    Some((idx, owned))
}

/// Dispatch one `ZX_PKT_TYPE_SIGNAL_ONE` packet key against `slots` whose port
/// keys encode slot indices starting at `key_base`.
///
/// The receiver callback receives the table-local index (`0..slots.len()`), not
/// `key_base + idx`, so callbacks targeting another entry in `slots` must pass
/// the same `key_base` (for example via [`ReceiverSlot::clear_on_port_with_key_base`]).
///
/// Returns `None` if `pkt_key` falls outside `key_base..key_base + slots.len()`
/// or is stale/mismatched; otherwise invokes the matching receiver, applies
/// [`finish_packet_action`], and returns `Some(action)`.
#[curry::verified]
pub fn dispatch_slot_packet_with_key_base(
    port: &Port,
    slots: &mut [ReceiverSlot],
    key_base: usize,
    pkt_key: u64,
    observed: Signals,
) -> Option<PacketAction> {
    let (pkt_gen, raw_idx) = decode_port_key(pkt_key);
    let idx = raw_idx.checked_sub(key_base)?;
    let owned_handle = take_slot_at(slots, idx, pkt_gen)?;
    let slot = slots.get(idx)?;
    let recv = slot.receiver?;
    let ctx = slot.ctx;
    let action = recv(port, slots, idx, owned_handle.as_handle_ref(), observed, ctx);
    let _ = finish_packet_action(port, slots, idx, pkt_key, owned_handle, action);
    Some(action)
}

/// Dispatch one `ZX_PKT_TYPE_SIGNAL_ONE` packet key against `slots` (with key
/// index base `0`), returning `Some(action)` when matched or `None` when stale.
#[inline(always)]
pub fn dispatch_slot_packet(
    port: &Port,
    slots: &mut [ReceiverSlot],
    pkt_key: u64,
    observed: Signals,
) -> Option<PacketAction> {
    dispatch_slot_packet_with_key_base(port, slots, 0, pkt_key, observed)
}

/// Apply the post-callback [`PacketAction`] for slot `idx`, `pkt_key`, and
/// `owned_handle`.
///
/// Returns `true` iff the executor loop should stop ([`PacketAction::Stop`]).
#[curry::verified]
pub fn finish_packet_action(
    port: &Port,
    slots: &mut [ReceiverSlot],
    idx: usize,
    pkt_key: u64,
    owned_handle: Handle,
    action: PacketAction,
) -> bool {
    let (pkt_gen, _) = decode_port_key(pkt_key);
    if action == PacketAction::Rearm
        && let Some(slot_after) = slots.get_mut(idx)
        && slot_after.handle.is_invalid()
        && slot_after.receiver.is_some()
        && slot_after.generation == pkt_gen
    {
        let sig = slot_after.signals;
        if arm_slot(port, owned_handle.as_handle_ref(), pkt_key, sig).is_ok() {
            slot_after.handle = ManuallyDrop::new(owned_handle.into());
            return false;
        }
    }
    let _ = cancel_slot(port, pkt_key);
    drop(owned_handle);
    if let Some(slot_after) = slots.get_mut(idx)
        && slot_after.handle.is_invalid()
        && slot_after.generation == pkt_gen
    {
        slot_after.clear();
    }
    action == PacketAction::Stop
}

/// Return `Some(idx)` for the first empty (`handle.is_invalid()` and
/// `receiver.is_none()`) slot in `slots`, or `None` if all slots are occupied.
///
/// Pure read-only leaf (zero writes, zero stack frame).
#[curry::verified]
pub fn find_free_slot(slots: &[ReceiverSlot]) -> Option<usize> {
    slots.iter().position(|slot| slot.handle.is_invalid() && slot.receiver.is_none())
}

/// Return `true` iff at least one slot in `slots` currently holds a valid
/// handle and a registered receiver callback.
///
/// Pure read-only leaf (zero writes, zero stack frame).
#[curry::verified]
pub fn has_active_slots(slots: &[ReceiverSlot]) -> bool {
    let mut i: usize = 0;
    while let Some(slot) = slots.get(i) {
        if !slot.handle.is_invalid() && slot.receiver.is_some() {
            return true;
        }
        i += 1;
    }
    false
}

/// Return `true` iff `raw` is non-invalid and matches the raw handle of any
/// slot in `slots`.
///
/// Note: while a callback runs inside [`dispatch_slot_packet`] /
/// [`dispatch_slot_packet_with_key_base`] (or after [`take_slot_for_packet`]),
/// the active slot's handle is temporarily moved out and excluded here; compare
/// against the callback's `handle` argument as well when checking for aliases.
#[curry::verified]
pub fn has_raw_handle(slots: &[ReceiverSlot], raw: ZxHandle) -> bool {
    if raw == ZX_HANDLE_INVALID {
        return false;
    }
    let mut i: usize = 0;
    while let Some(slot) = slots.get(i) {
        if slot.handle.raw_handle() == raw {
            return true;
        }
        i += 1;
    }
    false
}

/// Arm a one-shot `zx_object_wait_async` on `handle` delivering packets to
/// `port` with `key` and `signals`.
#[curry::verified]
pub fn arm_slot(
    port: &Port,
    handle: HandleRef<'_>,
    key: u64,
    signals: Signals,
) -> Result<(), Status> {
    handle.wait_async(port, key, signals, ZX_WAIT_ASYNC_ONCE)
}

/// Arm a one-shot `zx_object_wait_async` on `ch` for [`CHANNEL_WAIT_SIGNALS`]
/// (`CHANNEL_READABLE | CHANNEL_PEER_CLOSED`).
#[curry::verified]
pub fn arm_channel(port: &Port, ch: &Channel, key: u64) -> Result<(), Status> {
    arm_slot(port, ch.as_handle_ref(), key, CHANNEL_WAIT_SIGNALS)
}

/// Rearm `ch` on `port` for [`CHANNEL_WAIT_SIGNALS`], clearing `*ch = None`
/// (closing the channel via RAII) and returning `false` if absent or on error.
#[curry::verified]
pub fn rearm_channel(port: &Port, ch: &mut Option<Channel>, key: u64) -> bool {
    let ok = match ch.as_ref() {
        Some(channel) => arm_channel(port, channel, key).is_ok(),
        None => return false,
    };
    if !ok {
        *ch = None;
    }
    ok
}

/// Rearm an active [`ReceiverSlot`] on `port` under `encode_port_key(slot.generation(), key_idx)`
/// with its stored signals, canceling and clearing the slot on `arm_slot` error
/// and returning `false`.
///
/// Returns `false` without mutating `slot` if `key_idx > MAX_SLOT_IDX` or `slot`
/// is inactive. For slots registered via [`register_slot_with_key_base`], pass
/// `key_base + slot_idx`.
#[curry::verified]
pub fn rearm_slot(port: &Port, slot: &mut ReceiverSlot, key_idx: usize) -> bool {
    if key_idx > MAX_SLOT_IDX || !slot.is_active() {
        return false;
    }
    let key = encode_port_key(slot.generation, key_idx);
    if arm_slot(port, slot.handle.as_handle_ref(), key, slot.signals).is_ok() {
        true
    } else {
        let _ = cancel_slot(port, key);
        slot.clear();
        false
    }
}

/// Cancel pending async port waits and queued packets on `port` matching
/// `key` via `zx_port_cancel_key` (`Port::cancel`).
#[curry::verified]
pub fn cancel_slot(port: &Port, key: u64) -> Result<(), Status> {
    port.cancel(key)
}

/// Find a free slot in `slots`, advance its generation, arm `handle` on `port`
/// with `encode_port_key(next_gen, key_base + idx)`, and store the slot entry.
///
/// Returns the table-local index `idx`; use [`ReceiverSlot::clear_on_port_with_key_base`]
/// (or pass `key_base + idx` to [`ReceiverSlot::clear_on_port`]) when canceling.
/// Closes `handle` cleanly via RAII on every error path without mutating `slots`.
#[curry::verified]
pub fn register_slot_with_key_base(
    port: &Port,
    slots: &mut [ReceiverSlot],
    key_base: usize,
    handle: Handle,
    signals: Signals,
    receiver: PacketReceiverFn,
    ctx: *mut u8,
) -> Result<usize, Status> {
    let idx = find_free_slot(slots).ok_or(Status::NO_RESOURCES)?;
    let key_idx = idx.checked_add(key_base).ok_or(Status::NO_RESOURCES)?;
    if key_idx > MAX_SLOT_IDX {
        return Err(Status::NO_RESOURCES);
    }
    let Some(slot) = slots.get_mut(idx) else {
        return Err(Status::NO_RESOURCES);
    };
    let next_gen = next_generation(slot.generation);
    let key = encode_port_key(next_gen, key_idx);
    arm_slot(port, handle.as_handle_ref(), key, signals)?;
    slot.handle = ManuallyDrop::new(handle.into());
    slot.signals = signals;
    slot.receiver = Some(receiver);
    slot.ctx = ctx;
    slot.generation = next_gen;
    Ok(idx)
}

/// Find a free slot in `slots`, advance its generation, arm `handle` on `port`
/// with the ABA-safe key `((next_gen) << 16) | (idx as u64)`, and store
/// `(handle, signals, receiver, ctx, next_gen)` into the slot.
///
/// Returns `Ok(idx)` (`< slots.len()` and `<= MAX_SLOT_IDX`) on success, or
/// `Err(status)` on failure (`Status::NO_RESOURCES` if full or `idx > MAX_SLOT_IDX`,
/// or the `zx_object_wait_async` error), closing `handle` cleanly via RAII on
/// every error path without mutating the slot.
#[inline(always)]
pub fn register_slot(
    port: &Port,
    slots: &mut [ReceiverSlot],
    handle: Handle,
    signals: Signals,
    receiver: PacketReceiverFn,
    ctx: *mut u8,
) -> Result<usize, Status> {
    register_slot_with_key_base(port, slots, 0, handle, signals, receiver, ctx)
}

/// Cancel pending waits and close every valid handle in `slots`, then drop `port`.
#[curry::verified]
pub fn close_all(port: Port, slots: &mut [ReceiverSlot]) {
    Executor::from_parts(port, slots).close_all();
}

/// Run the single-threaded Zircon port reactor over `port` and `slots`.
///
/// Convenience wrapper around [`Executor::from_parts`] and
/// [`Executor::run_singlethreaded`].
#[curry::verified]
pub fn run_singlethreaded(port: Port, slots: &mut [ReceiverSlot]) -> Result<(), Status> {
    Executor::from_parts(port, slots).run_singlethreaded()
}
