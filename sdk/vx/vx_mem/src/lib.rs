// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verified `#![no_std]` Layer-0 memory intrinsics (`memset`, `memcpy`,
//! `memmove`, `memcmp`, `bcmp`) for standalone `PT_INTERP`-free Fuchsia
//! AArch64 binaries.
//!
//! Exports the five C-ABI symbols LLVM lowers aggregate copies, zero-inits,
//! `.fill(0)`, and slice/byte equality & ordering comparisons to, compiled with
//! zero stack frames, zero `x18` touches, zero traps, and zero external calls.
#![no_std]
#![allow(suspicious_runtime_symbol_definitions)]

use core::mem::MaybeUninit;
use core::ptr::{read_volatile, write_volatile};

/// Fill `len` bytes starting at `dst` with `val as u8`, returning `dst`.
///
/// # Safety
///
/// `dst` must be valid for writes of `len` bytes when `len > 0`.
#[curry::verified(c)]
pub unsafe fn memset(dst: *mut u8, val: i32, len: usize) -> *mut u8 {
    let byte = val as u8;
    let mut i: usize = 0;
    while i < len {
        // Volatile write prevents LLVM from lowering this loop into a recursive `memset` call.
        // SAFETY: `i < len`, and the caller guarantees `dst` is valid for writes of `len` bytes.
        unsafe {
            write_volatile(dst.add(i), byte);
        }
        i += 1;
    }
    dst
}

/// Copy `len` non-overlapping bytes from `src` to `dst`, returning `dst`.
///
/// # Safety
///
/// `src` must be valid for reads of `len` bytes, `dst` must be valid for writes
/// of `len` bytes, and `[src, src + len)` must not overlap `[dst, dst + len)`
/// when `len > 0`.
#[curry::verified(c)]
pub unsafe fn memcpy(dst: *mut u8, src: *const u8, len: usize) -> *mut u8 {
    let dst_u = dst as *mut MaybeUninit<u8>;
    let src_u = src as *const MaybeUninit<u8>;
    let mut i: usize = 0;
    while i < len {
        // SAFETY: `i < len`; caller guarantees `src` is valid for reads and `dst` for writes
        // of `len` bytes. Operating on `MaybeUninit<u8>` preserves uninitialized/padding bytes
        // without UB.
        unsafe {
            let b = read_volatile(src_u.add(i));
            write_volatile(dst_u.add(i), b);
        }
        i += 1;
    }
    dst
}

/// Copy `len` potentially overlapping bytes from `src` to `dst`, returning `dst`.
///
/// # Safety
///
/// `src` must be valid for reads of `len` bytes and `dst` must be valid for
/// writes of `len` bytes when `len > 0`.
#[curry::verified(c)]
pub unsafe fn memmove(dst: *mut u8, src: *const u8, len: usize) -> *mut u8 {
    let d = dst as usize;
    let s = src as usize;
    let dst_u = dst as *mut MaybeUninit<u8>;
    let src_u = src as *const MaybeUninit<u8>;
    if d < s {
        let mut i: usize = 0;
        while i < len {
            // SAFETY: `i < len`; caller guarantees `src` is valid for reads and `dst` for writes
            // of `len` bytes, and `d < s` makes forward copying safe for overlapping ranges.
            unsafe {
                let b = read_volatile(src_u.add(i));
                write_volatile(dst_u.add(i), b);
            }
            i += 1;
        }
    } else if d > s {
        let mut i: usize = len;
        while i > 0 {
            i -= 1;
            // SAFETY: `i < len`; caller guarantees `src` is valid for reads and `dst` for writes
            // of `len` bytes, and `d > s` makes backward copying safe for overlapping ranges.
            unsafe {
                let b = read_volatile(src_u.add(i));
                write_volatile(dst_u.add(i), b);
            }
        }
    }
    dst
}

/// Compare `len` bytes of `a` and `b` as unsigned `u8` values.
///
/// Returns `0` if equal, `< 0` if the first differing byte in `a` is less than
/// `b`, or `> 0` if greater.
///
/// # Safety
///
/// `a` and `b` must each be valid for reads of `len` initialized bytes when
/// `len > 0`.
#[curry::verified(c)]
pub unsafe fn memcmp(a: *const u8, b: *const u8, len: usize) -> i32 {
    let mut i: usize = 0;
    while i < len {
        // SAFETY: `i < len`, and the caller guarantees `a` and `b` are valid for reads of `len`
        // initialized bytes.
        let ba = unsafe { read_volatile(a.add(i)) };
        // SAFETY: Same precondition as `a.add(i)` above.
        let bb = unsafe { read_volatile(b.add(i)) };
        if ba != bb {
            return (ba as i32) - (bb as i32);
        }
        i += 1;
    }
    0
}

/// Compare `len` bytes of `a` and `b` for equality.
///
/// Returns `0` if all `len` bytes are equal (including when `len == 0`), or
/// `1` (non-zero) if any byte differs.
///
/// # Safety
///
/// `a` and `b` must each be valid for reads of `len` initialized bytes when
/// `len > 0`.
#[curry::verified(c)]
pub unsafe fn bcmp(a: *const u8, b: *const u8, len: usize) -> i32 {
    let mut i: usize = 0;
    while i < len {
        // Volatile reads prevent LLVM from lowering this loop into a recursive `bcmp`/`memcmp` call.
        // SAFETY: `i < len`, and the caller guarantees `a` and `b` are valid for reads of `len`
        // initialized bytes.
        let ba = unsafe { read_volatile(a.add(i)) };
        // SAFETY: Same precondition as `a.add(i)` above.
        let bb = unsafe { read_volatile(b.add(i)) };
        if ba != bb {
            return 1;
        }
        i += 1;
    }
    0
}
