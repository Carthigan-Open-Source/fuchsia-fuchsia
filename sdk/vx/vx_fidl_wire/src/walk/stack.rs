// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Internal cursor, explicit fixed-size frame stack, and shared status enums.

use core::mem::MaybeUninit;

use vx_fidl_wire::all_zero;
use vx_zx::HandleInfo;

/// Explicit walker stack capacity (covers 32 nested OOL envelopes + 32 containers + 16 inline levels).
pub(crate) const MAX_STACK: usize = 80;

/// Mutable byte and handle traversal cursor (48 bytes, matching `FidlCursor`).
#[repr(C)]
pub(crate) struct WalkCursor<'a> {
    pub(crate) buf: &'a [u8],
    pub(crate) handles: &'a [HandleInfo],
    pub(crate) ool: usize,
    pub(crate) next_handle: usize,
}

const _: () = assert!(core::mem::size_of::<WalkCursor<'_>>() == 48);
const _: () = assert!(core::mem::align_of::<WalkCursor<'_>>() == 8);
const _: () = assert!(core::mem::offset_of!(WalkCursor<'_>, buf) == 0);
const _: () = assert!(core::mem::offset_of!(WalkCursor<'_>, handles) == 16);
const _: () = assert!(core::mem::offset_of!(WalkCursor<'_>, ool) == 32);
const _: () = assert!(core::mem::offset_of!(WalkCursor<'_>, next_handle) == 40);

/// Continuation frame discriminant on [`WalkStack`].
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum FrameKind {
    Struct = 1,
    SeqLeaf = 2,
    SeqCompound = 3,
    Table = 4,
    EndEnv = 5,
    PopOol = 6,
}

const _: () = assert!(core::mem::size_of::<FrameKind>() == 1);

/// Fixed 16-byte stack frame (power-of-2 size for single-shift indexing on AArch64).
///
/// Field meanings per `kind`:
/// - `FrameKind::Struct`:      `a = base_off`, `b = next_op_idx`, `c = remaining_ops`
/// - `FrameKind::SeqLeaf`:     `a = cur_off`, `b = elem_idx`, `c = remaining_elems`, `aux16 = elem_size`
/// - `FrameKind::SeqCompound`: `a = cur_off`, `b = elem_idx`, `c = remaining_elems`, `aux16 = elem_size`
/// - `FrameKind::Table`:       `a = env_off`, `b = table_known_idx`, `c = remaining_slots`, `aux16 = cur_ord_sat`
/// - `FrameKind::EndEnv`:      `a = expected_ool`, `b = expected_handle`, `c = 0`
/// - `FrameKind::PopOol`:      decrements `ool_depth` on pop (`ool_dec = 1`)
#[repr(C)]
#[derive(Copy, Clone)]
pub(crate) struct Frame {
    pub(crate) kind: FrameKind,
    pub(crate) ool_dec: u8,
    pub(crate) aux16: u16,
    pub(crate) a: u32,
    pub(crate) b: u32,
    pub(crate) c: u32,
}

const _: () = assert!(core::mem::size_of::<Frame>() == 16);
const _: () = assert!(core::mem::align_of::<Frame>() == 4);

/// Fixed-capacity explicit frame stack backed by uninitialized storage to avoid
/// zeroing `MAX_STACK * 16` (1,280 bytes) on every IPC validation call.
///
/// Invariant: `self.sp <= MAX_STACK`, and `self.slots[0..self.sp]` are initialized.
#[repr(C)]
pub(crate) struct WalkStack {
    pub(crate) sp: usize,
    slots: [MaybeUninit<Frame>; MAX_STACK],
}

#[allow(unsafe_code)]
impl WalkStack {
    #[inline(always)]
    pub(crate) const fn new() -> Self {
        Self { sp: 0, slots: [const { MaybeUninit::uninit() }; MAX_STACK] }
    }

    #[inline(always)]
    pub(crate) fn push(&mut self, frame: Frame) -> bool {
        if self.sp >= MAX_STACK {
            return false;
        }
        // SAFETY: `self.sp < MAX_STACK`, so `slots.get_unchecked_mut(self.sp)` is in-bounds
        // and writing initializes slot `self.sp` before incrementing `self.sp`.
        unsafe {
            self.slots.get_unchecked_mut(self.sp).write(frame);
        }
        self.sp += 1;
        true
    }

    #[inline(always)]
    pub(crate) fn top(&self) -> Option<Frame> {
        if self.sp == 0 || self.sp > MAX_STACK {
            return None;
        }
        // SAFETY: `0 < self.sp <= MAX_STACK` and invariant guarantees `slots[self.sp - 1]`
        // was initialized by `push`.
        Some(unsafe { self.slots.get_unchecked(self.sp - 1).assume_init() })
    }

    #[inline(always)]
    pub(crate) fn top_mut(&mut self) -> Option<&mut Frame> {
        if self.sp == 0 || self.sp > MAX_STACK {
            return None;
        }
        // SAFETY: `0 < self.sp <= MAX_STACK` and invariant guarantees `slots[self.sp - 1]`
        // was initialized by `push`.
        Some(unsafe { self.slots.get_unchecked_mut(self.sp - 1).assume_init_mut() })
    }

    #[inline(always)]
    pub(crate) fn pop(&mut self) -> Option<Frame> {
        if self.sp == 0 || self.sp > MAX_STACK {
            return None;
        }
        self.sp -= 1;
        // SAFETY: `self.sp < MAX_STACK` was previously `< old_sp`, so `slots[self.sp]`
        // was initialized by `push` (`Frame: Copy`).
        Some(unsafe { self.slots.get_unchecked(self.sp).assume_init() })
    }
}

/// Complete non-recursive walker state (allocated once on compound validation).
#[repr(C)]
pub(crate) struct WalkState<'a> {
    pub(crate) cur: WalkCursor<'a>,
    pub(crate) ool_depth: u32,
    pub(crate) stack: WalkStack,
}

/// Mutable state for advancing a struct's op list across pads and leaf fields.
#[repr(C)]
pub(crate) struct StructWalkCursor {
    pub(crate) op_idx: usize,
    pub(crate) rem: u32,
    pub(crate) child_type: u32,
    pub(crate) child_off: usize,
}

const _: () = assert!(core::mem::size_of::<StructWalkCursor>() == 24);
const _: () = assert!(core::mem::align_of::<StructWalkCursor>() == 8);
const _: () = assert!(core::mem::offset_of!(StructWalkCursor, op_idx) == 0);
const _: () = assert!(core::mem::offset_of!(StructWalkCursor, rem) == 8);
const _: () = assert!(core::mem::offset_of!(StructWalkCursor, child_type) == 12);
const _: () = assert!(core::mem::offset_of!(StructWalkCursor, child_off) == 16);

/// Result of advancing a struct's op list in-place over pads and leaf fields.
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum StructWalkResult {
    Invalid = 0,
    Done = 1,
    Compound = 2,
}

/// Classification returned by leaf validation.
///
/// Discriminants align with Rust `bool` (`Invalid = 0`, `Valid = 1`) so leaf
/// helpers compile to zero-frame tail calls on AArch64.
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum LeafStatus {
    Invalid = 0,
    Valid = 1,
    Compound = 2,
}

const _: () = assert!(core::mem::size_of::<LeafStatus>() == 1);

#[inline(always)]
pub(crate) const fn leaf_from_bool(ok: bool) -> LeafStatus {
    if ok { LeafStatus::Valid } else { LeafStatus::Invalid }
}

#[inline(always)]
pub(crate) fn check_pad_range(buf: &[u8], off: usize, len: usize) -> bool {
    let Some(end) = off.checked_add(len) else {
        return false;
    };
    let Some(slice) = buf.get(off..end) else {
        return false;
    };
    all_zero(slice)
}

#[inline(always)]
pub(crate) fn pop_top_frame(state: &mut WalkState<'_>) {
    if let Some(f) = state.stack.pop() {
        state.ool_depth = state.ool_depth.saturating_sub(f.ool_dec as u32);
    }
}

#[inline(always)]
pub(crate) fn claim_ool_inline(cur: &mut WalkCursor<'_>, raw_len: usize) -> Option<usize> {
    let rem = cur.buf.len().checked_sub(cur.ool)?;
    if raw_len > rem {
        return None;
    }
    let pad = (8usize.wrapping_sub(raw_len & 7)) & 7;
    if pad > rem - raw_len {
        return None;
    }
    let start = cur.ool;
    let alen = raw_len + pad;
    if pad != 0 && !check_pad_range(cur.buf, start + raw_len, pad) {
        return None;
    }
    cur.ool = start + alen;
    Some(start)
}

/// Claim `align8(raw_len)` out-of-line bytes from `cur`, verifying trailing zero padding.
#[curry::verified]
pub(crate) fn claim_ool(cur: &mut WalkCursor<'_>, raw_len: usize) -> Option<usize> {
    claim_ool_inline(cur, raw_len)
}
