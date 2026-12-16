// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::arch::asm;

/// # Safety
///
/// `addr` must be valid for reads.
#[inline]
pub(super) unsafe fn load_u8_relaxed(addr: *const u8) -> u8 {
    let value: u8;
    // SAFETY: Caller guarantees `addr` is valid for reads.
    unsafe {
        asm!(
            "mov {val}, [{addr}]",
            addr = in(reg) addr,
            val = lateout(reg_byte) value,
            options(nostack, preserves_flags),
        );
    }
    value
}

/// # Safety
///
/// `addr` must be valid for writes.
#[inline]
pub(super) unsafe fn store_u8_relaxed(addr: *mut u8, value: u8) {
    // SAFETY: Caller guarantees `addr` is valid for writes.
    unsafe {
        asm!(
            "mov [{addr}], {val}",
            addr = in(reg) addr,
            val = in(reg_byte) value,
            options(nostack, preserves_flags),
        );
    }
}

/// # Safety
///
/// `addr` must be valid for reads of 2 bytes and either 2-byte aligned or in normal (non-device)
/// memory.
#[inline]
pub(super) unsafe fn load_u16_unaligned_relaxed(addr: *const u16) -> u16 {
    let value: u16;
    // SAFETY: Caller guarantees `addr` is valid for reads of 2 bytes and either 2-byte aligned or
    // in normal memory; on x86-64 (`RFLAGS.AC == 0`), ordinary `mov` handles aligned accesses and
    // unaligned normal-memory loads without faulting.
    unsafe {
        asm!(
            "mov {val:x}, [{addr}]",
            addr = in(reg) addr,
            val = lateout(reg) value,
            options(nostack, preserves_flags),
        );
    }
    value
}

/// # Safety
///
/// `addr` must be valid for writes of 2 bytes and either 2-byte aligned or in normal (non-device)
/// memory.
#[inline]
pub(super) unsafe fn store_u16_unaligned_relaxed(addr: *mut u16, value: u16) {
    // SAFETY: Caller guarantees `addr` is valid for writes of 2 bytes and either 2-byte aligned or
    // in normal memory; on x86-64 (`RFLAGS.AC == 0`), ordinary `mov` handles aligned accesses and
    // unaligned normal-memory stores without faulting.
    unsafe {
        asm!(
            "mov [{addr}], {val:x}",
            addr = in(reg) addr,
            val = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

/// # Safety
///
/// `addr` must be valid for reads of 4 bytes and either 4-byte aligned or in normal (non-device)
/// memory.
#[inline]
pub(super) unsafe fn load_u32_unaligned_relaxed(addr: *const u32) -> u32 {
    let value: u32;
    // SAFETY: Caller guarantees `addr` is valid for reads of 4 bytes and either 4-byte aligned or
    // in normal memory; on x86-64 (`RFLAGS.AC == 0`), ordinary `mov` handles aligned accesses and
    // unaligned normal-memory loads without faulting.
    unsafe {
        asm!(
            "mov {val:e}, [{addr}]",
            addr = in(reg) addr,
            val = lateout(reg) value,
            options(nostack, preserves_flags),
        );
    }
    value
}

/// # Safety
///
/// `addr` must be valid for writes of 4 bytes and either 4-byte aligned or in normal (non-device)
/// memory.
#[inline]
pub(super) unsafe fn store_u32_unaligned_relaxed(addr: *mut u32, value: u32) {
    // SAFETY: Caller guarantees `addr` is valid for writes of 4 bytes and either 4-byte aligned or
    // in normal memory; on x86-64 (`RFLAGS.AC == 0`), ordinary `mov` handles aligned accesses and
    // unaligned normal-memory stores without faulting.
    unsafe {
        asm!(
            "mov [{addr}], {val:e}",
            addr = in(reg) addr,
            val = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

/// # Safety
///
/// `addr` must be valid for reads of 8 bytes and either 8-byte aligned or in normal (non-device)
/// memory.
#[inline]
pub(super) unsafe fn load_u64_unaligned_relaxed(addr: *const u64) -> u64 {
    let value: u64;
    // SAFETY: Caller guarantees `addr` is valid for reads of 8 bytes and either 8-byte aligned or
    // in normal memory; on x86-64 (`RFLAGS.AC == 0`), ordinary `mov` handles aligned accesses and
    // unaligned normal-memory loads without faulting.
    unsafe {
        asm!(
            "mov {val}, [{addr}]",
            addr = in(reg) addr,
            val = lateout(reg) value,
            options(nostack, preserves_flags),
        );
    }
    value
}

/// # Safety
///
/// `addr` must be valid for writes of 8 bytes and either 8-byte aligned or in normal (non-device)
/// memory.
#[inline]
pub(super) unsafe fn store_u64_unaligned_relaxed(addr: *mut u64, value: u64) {
    // SAFETY: Caller guarantees `addr` is valid for writes of 8 bytes and either 8-byte aligned or
    // in normal memory; on x86-64 (`RFLAGS.AC == 0`), ordinary `mov` handles aligned accesses and
    // unaligned normal-memory stores without faulting.
    unsafe {
        asm!(
            "mov [{addr}], {val}",
            addr = in(reg) addr,
            val = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

/// # Safety
///
/// `addr` must be valid for reads and 4-byte aligned.
#[inline]
pub(super) unsafe fn load_u32_acquire(addr: *const u32) -> u32 {
    let value: u32;
    // SAFETY: Caller guarantees `addr` is valid for reads and 4-byte aligned. On x86-64 all
    // loads have acquire semantics, and omitting `readonly`/`nomem` prevents compiler reordering.
    unsafe {
        asm!(
            "mov {val:e}, [{addr}]",
            addr = in(reg) addr,
            val = lateout(reg) value,
            options(nostack, preserves_flags),
        );
    }
    value
}

/// # Safety
///
/// `addr` must be valid for writes and 4-byte aligned.
#[inline]
pub(super) unsafe fn store_u32_release(addr: *mut u32, value: u32) {
    // SAFETY: Caller guarantees `addr` is valid for writes and 4-byte aligned. On x86-64 all
    // stores have release semantics, and omitting `nomem` prevents compiler reordering.
    unsafe {
        asm!(
            "mov [{addr}], {val:e}",
            addr = in(reg) addr,
            val = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

/// # Safety
///
/// `addr` must be valid for reads and 8-byte aligned.
#[inline]
pub(super) unsafe fn load_u64_acquire(addr: *const u64) -> u64 {
    let value: u64;
    // SAFETY: Caller guarantees `addr` is valid for reads and 8-byte aligned. On x86-64 all
    // loads have acquire semantics, and omitting `readonly`/`nomem` prevents compiler reordering.
    unsafe {
        asm!(
            "mov {val}, [{addr}]",
            addr = in(reg) addr,
            val = lateout(reg) value,
            options(nostack, preserves_flags),
        );
    }
    value
}

/// # Safety
///
/// `addr` must be valid for writes and 8-byte aligned.
#[inline]
pub(super) unsafe fn store_u64_release(addr: *mut u64, value: u64) {
    // SAFETY: Caller guarantees `addr` is valid for writes and 8-byte aligned. On x86-64 all
    // stores have release semantics, and omitting `nomem` prevents compiler reordering.
    unsafe {
        asm!(
            "mov [{addr}], {val}",
            addr = in(reg) addr,
            val = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

/// # Safety
///
/// `addr` must be valid for reads and writes, 4-byte aligned, and in normal (non-device) memory.
#[inline]
pub(super) unsafe fn fetch_add_u32_acq_rel(addr: *mut u32, value: u32) -> u32 {
    let old_value: u32;
    // SAFETY: Caller guarantees `addr` is valid for reads/writes, 4-byte aligned, and in normal
    // memory.
    unsafe {
        asm!(
            "lock xadd [{addr}], {val:e}",
            addr = in(reg) addr,
            val = inout(reg) value => old_value,
            options(nostack),
        );
    }
    old_value
}
