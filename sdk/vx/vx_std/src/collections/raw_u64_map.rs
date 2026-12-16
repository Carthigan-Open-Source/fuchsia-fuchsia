// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Non-generic verified open-addressed linear-probing map for inline `u64` keys
//! ([`RawU64Map`], zero heap key allocations, seeded SipHash-1-3).

use core::mem::{align_of, size_of};
use core::ptr;

use vx_alloc::alloc::AllocError;

use crate::collections::raw_table::{
    HEADER_ALIGN, RawTable, SlotPrefix, SlotState, compute_slot_layout, hash_u64_seeded,
};

/// 24-byte slot header for inline `u64` keys.
#[repr(C)]
struct U64SlotHeader {
    prefix: SlotPrefix,
    key: u64,
}

pub(crate) const U64_HEADER_SIZE: usize = size_of::<U64SlotHeader>();

const _: () = assert!(U64_HEADER_SIZE == 24);
const _: () = assert!(align_of::<U64SlotHeader>() == HEADER_ALIGN);
const _: () = assert!(core::mem::offset_of!(U64SlotHeader, prefix) == 0);
const _: () = assert!(core::mem::offset_of!(U64SlotHeader, key) == 16);

/// Non-generic open-addressed linear-probing map with inline `u64` keys and
/// fixed-layout value bytes.
///
/// Teardown is sealed via `#[curry::opaque(drop = Self::free_all)]`, which
/// generates `impl Drop` delegating directly to `#[inline(never)] pub fn sealed_drop(&mut self)`.
#[curry::opaque(drop = Self::free_all)]
#[repr(transparent)]
pub struct RawU64Map(pub(crate) RawTable);

const _: () = assert!(size_of::<RawU64Map>() == 64);
const _: () = assert!(align_of::<RawU64Map>() == 8);

impl RawU64Map {
    /// Construct an empty [`RawU64Map`] for values of layout `(val_size, val_align)`.
    #[curry::verified]
    pub const fn new(val_size: usize, val_align: usize) -> Option<Self> {
        let Some((val_offset, slot_stride, slot_align)) =
            compute_slot_layout(U64_HEADER_SIZE, val_size, val_align)
        else {
            return None;
        };
        Some(Self(RawTable::empty(val_size, val_offset, slot_stride, slot_align)))
    }

    #[inline(always)]
    pub(crate) const fn from_table_ref(t: &RawTable) -> &Self {
        // SAFETY: `RawU64Map` is `#[repr(transparent)]` over `RawTable`.
        unsafe { &*(t as *const RawTable as *const Self) }
    }

    #[inline(always)]
    pub(crate) fn from_table_mut(t: &mut RawTable) -> &mut Self {
        // SAFETY: `RawU64Map` is `#[repr(transparent)]` over `RawTable`.
        unsafe { &mut *(t as *mut RawTable as *mut Self) }
    }

    /// Return the number of live entries.
    #[curry::verified]
    pub const fn len(&self) -> usize {
        self.0.len
    }

    /// Return the allocated bucket count (`0` or a power of 2 `>= 8`).
    #[curry::verified]
    pub const fn capacity(&self) -> usize {
        self.0.cap
    }

    /// Return `true` if the map contains no entries.
    #[curry::verified]
    pub const fn is_empty(&self) -> bool {
        self.0.len == 0
    }

    /// Reserve capacity for at least `additional` more entries.
    #[curry::verified]
    pub fn try_reserve(&mut self, additional: usize) -> Result<(), AllocError> {
        self.0.reserve_for(additional)
    }

    /// Advance `*cursor` to the next occupied slot and return a mutable pointer
    /// to its value bytes, or null when finished.
    #[curry::verified]
    pub fn next_occupied_val_ptr(&self, cursor: &mut usize) -> *mut u8 {
        self.0.next_occupied_val_ptr(cursor)
    }

    /// Probe for an occupied bucket matching `(key, hash)`.
    #[curry::verified]
    fn find_slot(&self, key: u64, hash: u64) -> Option<usize> {
        if self.0.table.is_null() || self.0.cap == 0 {
            return None;
        }
        let mask = self.0.cap - 1;
        let mut idx = (hash as usize) & mask;
        let mut steps: usize = 0;
        while steps < self.0.cap {
            // SAFETY: `idx < self.0.cap` and `self.0.table` holds `self.0.cap` slots.
            let hdr = unsafe { &*(self.0.slot_ptr(idx) as *const U64SlotHeader) };
            if hdr.prefix.state == SlotState::Empty {
                return None;
            }
            if hdr.prefix.hash == hash && hdr.key == key {
                return Some(idx);
            }
            idx = (idx + 1) & mask;
            steps += 1;
        }
        None
    }

    /// Look up `key`, returning a raw pointer to its stored value bytes or null
    /// if absent.
    #[curry::verified]
    pub fn get_ptr(&self, key: u64) -> *const u8 {
        if self.0.len == 0 || self.0.cap == 0 || self.0.table.is_null() {
            return ptr::null();
        }
        let hash = hash_u64_seeded(self.0.seed, key);
        let Some(idx) = self.find_slot(key, hash) else {
            return ptr::null();
        };
        // SAFETY: `idx < self.0.cap`, so `slot_ptr(idx) + val_offset` lies in slot `idx`.
        unsafe { self.0.slot_ptr(idx).add(self.0.val_offset) as *const u8 }
    }

    /// Populate empty bucket `idx` with a new `u64` entry and increment `len`.
    #[curry::verified]
    unsafe fn write_new_slot(&mut self, idx: usize, hash: u64, key: u64, val_src: *const u8) {
        // SAFETY: Caller guarantees `idx < self.0.cap` is an empty bucket.
        let dst_slot = unsafe { self.0.slot_ptr(idx) };
        unsafe {
            ptr::write(
                dst_slot as *mut U64SlotHeader,
                U64SlotHeader { prefix: SlotPrefix { state: SlotState::Occupied, hash }, key },
            );
            if self.0.val_size > 0 {
                ptr::copy_nonoverlapping(val_src, dst_slot.add(self.0.val_offset), self.0.val_size);
            }
        }
        self.0.len += 1;
    }

    /// Insert or overwrite `key` with `val_size` bytes from `val_src`.
    ///
    /// Returns `Ok(true)` if `key` already existed (copying its previous value
    /// bytes into `old_val_out` when non-null), or `Ok(false)` if newly inserted.
    ///
    /// # Safety
    ///
    /// When `val_size > 0`, `val_src` (and non-null `old_val_out`) must be valid
    /// for `val_size` bytes and disjoint from `self.0.table`.
    #[curry::verified]
    pub unsafe fn try_insert_raw(
        &mut self,
        key: u64,
        val_src: *const u8,
        old_val_out: *mut u8,
    ) -> Result<bool, AllocError> {
        let existing_hash = if self.0.cap > 0 {
            let h = hash_u64_seeded(self.0.seed, key);
            if let Some(existing) = self.find_slot(key, h) {
                // SAFETY: `existing < self.0.cap`, forwarded from caller.
                unsafe {
                    self.0.overwrite_slot(existing, val_src, old_val_out);
                }
                return Ok(true);
            }
            Some(h)
        } else {
            None
        };
        self.0.ensure_insert_capacity()?;
        // Reuse the hash computed above whenever `cap > 0` (the seed only
        // initializes on the `cap == 0` -> `INITIAL_MAP_CAP` transition).
        let hash = match existing_hash {
            Some(h) => h,
            None => hash_u64_seeded(self.0.seed, key),
        };
        let Some(dst_idx) = self.0.find_empty_slot(hash) else {
            return Err(AllocError);
        };
        // SAFETY: `dst_idx < self.0.cap` is an empty bucket.
        unsafe {
            self.write_new_slot(dst_idx, hash, key, val_src);
        }
        Ok(false)
    }

    /// Remove `key`, copying its value bytes into `out_val` when non-null.
    ///
    /// # Safety
    ///
    /// When `val_size > 0` and `out_val` is non-null, `out_val` must be valid
    /// for writes of `val_size` bytes disjoint from `self.0.table`.
    #[curry::verified]
    pub unsafe fn remove_raw(&mut self, key: u64, out_val: *mut u8) -> bool {
        if self.0.len == 0 || self.0.cap == 0 || self.0.table.is_null() {
            return false;
        }
        let hash = hash_u64_seeded(self.0.seed, key);
        let Some(idx) = self.find_slot(key, hash) else {
            return false;
        };
        // SAFETY: `idx < self.0.cap` is an occupied slot.
        let slot = unsafe { self.0.slot_ptr(idx) };
        if !out_val.is_null() && self.0.val_size > 0 {
            // SAFETY: `out_val` is disjoint and valid for `self.0.val_size` bytes.
            unsafe {
                ptr::copy_nonoverlapping(slot.add(self.0.val_offset), out_val, self.0.val_size);
            }
        }
        self.0.len -= 1;
        self.0.backward_shift(idx);
        true
    }

    /// Mark all buckets empty while retaining the allocated bucket array.
    #[curry::verified]
    pub fn clear(&mut self) {
        if self.0.table.is_null() || self.0.cap == 0 {
            self.0.len = 0;
            return;
        }
        let mut i: usize = 0;
        while i < self.0.cap {
            // SAFETY: `i < self.0.cap` and `self.0.table` holds `self.0.cap` slots.
            let hdr = unsafe { &mut *(self.0.slot_ptr(i) as *mut U64SlotHeader) };
            hdr.prefix.state = SlotState::Empty;
            hdr.prefix.hash = 0;
            hdr.key = 0;
            i += 1;
        }
        self.0.len = 0;
    }

    /// Free the bucket array and reset to empty.
    #[curry::verified]
    pub fn free_all(&mut self) {
        self.0.free_table_buf();
    }
}
