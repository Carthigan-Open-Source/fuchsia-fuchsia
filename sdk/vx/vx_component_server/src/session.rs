// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Per-connection stateful session management for [`crate::ServiceFs`].

use core::marker::PhantomData;
use core::mem::MaybeUninit;

use vx_async::PacketAction;
use vx_fidl::server::{RawFidlDispatchFn, dispatch_channel_msg_raw};
use vx_zx::{HandleInfo, HandleRef, Signals, Status};

/// Per-connection session state owned by one slot in a [`SessionPool`].
pub trait PerConnectionSession {
    /// Release all resources owned by this connection and restore it to a clean
    /// initial state ready for reuse.
    fn reset(&mut self);
}

/// Compute the byte pointer for `slot_idx` inside a contiguous `max_slots`-slot
/// buffer at `pool_ptr` with element byte stride `stride`, or return null if
/// out of range or `slot_idx * stride` overflows `usize`.
#[curry::verified]
pub fn session_slot_ptr(
    pool_ptr: *mut u8,
    slot_idx: usize,
    max_slots: usize,
    stride: usize,
) -> *mut u8 {
    if pool_ptr.is_null() || slot_idx >= max_slots {
        return core::ptr::null_mut();
    }
    let Some(offset) = slot_idx.checked_mul(stride) else {
        return core::ptr::null_mut();
    };
    pool_ptr.wrapping_add(offset)
}

/// Non-generic verified core of [`SessionPool`] (`24` bytes, `8`-byte aligned).
#[curry::opaque(drop = Self::clear_fields)]
#[repr(C)]
pub struct SessionPoolCore<'a> {
    base: *mut u8,
    len: usize,
    stride: usize,
    _marker: PhantomData<&'a mut [MaybeUninit<u8>]>,
}

const _: () = assert!(core::mem::size_of::<SessionPoolCore<'_>>() == 24);
const _: () = assert!(core::mem::align_of::<SessionPoolCore<'_>>() == 8);
const _: () = assert!(core::mem::offset_of!(SessionPoolCore<'_>, base) == 0);
const _: () = assert!(core::mem::offset_of!(SessionPoolCore<'_>, len) == 8);
const _: () = assert!(core::mem::offset_of!(SessionPoolCore<'_>, stride) == 16);

impl<'a> SessionPoolCore<'a> {
    #[inline(always)]
    fn clear_fields(&mut self) {
        self.base = core::ptr::null_mut();
        self.len = 0;
        self.stride = 0;
    }

    /// Initialize an uninitialized `out` slot to the empty inactive [`SessionPoolCore`].
    #[curry::verified]
    pub fn init_empty_uninit(out: &mut MaybeUninit<Self>) {
        out.write(Self::empty());
    }

    /// Construct an empty inactive [`SessionPoolCore`].
    #[curry::verified]
    pub const fn empty() -> Self {
        Self { base: core::ptr::null_mut(), len: 0, stride: 0, _marker: PhantomData }
    }

    /// Reset an initialized [`SessionPoolCore`] to the empty inactive state in place.
    #[curry::verified]
    pub fn init_empty(&mut self) {
        self.clear_fields();
    }

    /// Initialize an uninitialized `out` slot from `storage`, `len`, and `stride`.
    #[curry::verified]
    pub fn init_into(
        storage: &'a mut [MaybeUninit<u8>],
        len: usize,
        stride: usize,
        out: &mut MaybeUninit<Self>,
    ) -> Result<(), Status> {
        let Some(total) = len.checked_mul(stride) else {
            out.write(Self::empty());
            return Err(Status::INVALID_ARGS);
        };
        if total > storage.len() {
            out.write(Self::empty());
            return Err(Status::BUFFER_TOO_SMALL);
        }
        out.write(Self {
            base: storage.as_mut_ptr().cast::<u8>(),
            len,
            stride,
            _marker: PhantomData,
        });
        Ok(())
    }

    /// Construct a [`SessionPoolCore`] over `storage` via [`Self::init_into`].
    #[inline(always)]
    pub fn new(
        storage: &'a mut [MaybeUninit<u8>],
        len: usize,
        stride: usize,
    ) -> Result<Self, Status> {
        let mut out = MaybeUninit::<Self>::uninit();
        Self::init_into(storage, len, stride, &mut out)?;
        // SAFETY: `init_into` unconditionally initializes `out` on `Ok(())`.
        Ok(unsafe { out.assume_init() })
    }

    /// Return the number of session slots in this pool.
    #[curry::verified]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Return `true` iff this pool has zero slots.
    #[curry::verified]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Return the element byte stride of this pool.
    #[curry::verified]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    /// Return the raw base pointer to slot `0` (or null when empty/unbacked).
    #[curry::verified]
    pub const fn base_ptr(&self) -> *mut u8 {
        self.base
    }

    /// Return the raw byte pointer to `slot_idx`, or null if out of range.
    #[curry::verified]
    pub fn slot_ptr(&self, slot_idx: usize) -> *mut u8 {
        session_slot_ptr(self.base, slot_idx, self.len, self.stride)
    }

    /// Advance `*cursor` by one slot and return the raw byte pointer to the
    /// slot at the previous `*cursor`, or null once `*cursor >= self.len`.
    #[curry::verified]
    pub fn next_slot_ptr(&self, cursor: &mut usize) -> *mut u8 {
        let idx = *cursor;
        let ptr = session_slot_ptr(self.base, idx, self.len, self.stride);
        if ptr.is_null() {
            return core::ptr::null_mut();
        }
        *cursor = idx + 1;
        ptr
    }

    /// Deterministically invoke `reset(slot_ptr)` on slot `slot_idx` if in range.
    #[inline(always)]
    pub fn reset_slot_with<F: FnOnce(*mut u8)>(&mut self, slot_idx: usize, reset: F) -> bool {
        let ptr = self.slot_ptr(slot_idx);
        if ptr.is_null() {
            return false;
        }
        reset(ptr);
        true
    }

    /// Deterministically invoke `reset(slot_ptr)` on every slot `0..self.len`.
    #[inline(always)]
    pub fn reset_all_with<F: FnMut(*mut u8)>(&mut self, mut reset: F) {
        let mut cursor: usize = 0;
        loop {
            let ptr = self.next_slot_ptr(&mut cursor);
            if ptr.is_null() {
                break;
            }
            reset(ptr);
        }
    }

    /// Dispatch one FIDL message on `chan` for `slot_idx`, invoking
    /// `reset(slot_ptr)` whenever `action != PacketAction::Rearm`.
    ///
    /// # Safety
    ///
    /// `dispatch` must only read or write `slot_ptr` (pointing to `self.stride`
    /// bytes at slot `slot_idx`) according to the initialized type stored in
    /// the backing storage.
    #[inline(always)]
    pub unsafe fn dispatch_slot_with<F: FnOnce(*mut u8)>(
        &mut self,
        slot_idx: usize,
        chan: HandleRef<'_>,
        observed: Signals,
        msg_buf: &mut [MaybeUninit<u8>],
        handle_buf: &mut [HandleInfo],
        dispatch: RawFidlDispatchFn,
        reset: F,
    ) -> PacketAction {
        let ptr = self.slot_ptr(slot_idx);
        if ptr.is_null() {
            return PacketAction::Close;
        }
        let action = dispatch_channel_msg_raw(chan, observed, msg_buf, handle_buf, ptr, dispatch);
        if !matches!(action, PacketAction::Rearm) {
            reset(ptr);
        }
        action
    }
}

/// Fixed-capacity pool of per-connection [`PerConnectionSession`] slots.
#[curry::opaque]
#[repr(C)]
pub struct SessionPool<S: PerConnectionSession, const MAX_SLOTS: usize> {
    slots: [S; MAX_SLOTS],
}

impl<S: PerConnectionSession, const MAX_SLOTS: usize> SessionPool<S, MAX_SLOTS> {
    /// Construct a new session pool from pre-initialized slot values.
    #[inline(always)]
    pub const fn new(slots: [S; MAX_SLOTS]) -> Self {
        Self { slots }
    }

    /// Number of session slots in this pool.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        MAX_SLOTS
    }

    /// Whether the pool has zero slots.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        MAX_SLOTS == 0
    }

    /// Borrow all session slots as a fixed-size array reference.
    #[inline(always)]
    pub const fn slots(&self) -> &[S; MAX_SLOTS] {
        &self.slots
    }

    /// Mutably borrow all session slots as a fixed-size array reference.
    #[inline(always)]
    pub fn slots_mut(&mut self) -> &mut [S; MAX_SLOTS] {
        &mut self.slots
    }

    /// Borrow session slot `slot_idx`, returning `None` if out of range.
    #[inline(always)]
    pub fn get(&self, slot_idx: usize) -> Option<&S> {
        self.slots.get(slot_idx)
    }

    /// Mutably borrow session slot `slot_idx`, returning `None` if out of range.
    #[inline(always)]
    pub fn get_mut(&mut self, slot_idx: usize) -> Option<&mut S> {
        self.slots.get_mut(slot_idx)
    }

    /// Deterministically reset session slot `slot_idx` if in range.
    #[inline(always)]
    pub fn reset_slot(&mut self, slot_idx: usize) {
        let ptr = session_slot_ptr(
            self.slots.as_mut_ptr().cast::<u8>(),
            slot_idx,
            MAX_SLOTS,
            core::mem::size_of::<S>(),
        );
        if !ptr.is_null() {
            // SAFETY: `session_slot_ptr` verified `slot_idx < MAX_SLOTS`.
            unsafe { (&mut *ptr.cast::<S>()).reset() };
        }
    }

    /// Deterministically reset every session slot in this pool.
    #[inline(always)]
    pub fn reset_all(&mut self) {
        for slot in self.slots.iter_mut() {
            slot.reset();
        }
    }

    /// Borrow this pool as a non-generic [`SessionPoolCore`] view tied to
    /// `self`'s mutable borrow lifetime (preserving uninitialized padding bytes
    /// via `MaybeUninit<u8>`).
    #[inline(always)]
    pub fn as_core_into<'a>(
        &'a mut self,
        out: &mut MaybeUninit<SessionPoolCore<'a>>,
    ) -> Result<(), Status> {
        let total = core::mem::size_of::<[S; MAX_SLOTS]>();
        // SAFETY: `self.slots` is a live contiguous `[S; MAX_SLOTS]` of `total` bytes, and
        // `MaybeUninit<u8>` permits arbitrary (including uninitialized padding) byte values.
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                self.slots.as_mut_ptr().cast::<MaybeUninit<u8>>(),
                total,
            )
        };
        SessionPoolCore::init_into(bytes, MAX_SLOTS, core::mem::size_of::<S>(), out)
    }
}

impl<S: PerConnectionSession, const MAX_SLOTS: usize> Drop for SessionPool<S, MAX_SLOTS> {
    #[inline(always)]
    fn drop(&mut self) {
        self.reset_all();
    }
}
