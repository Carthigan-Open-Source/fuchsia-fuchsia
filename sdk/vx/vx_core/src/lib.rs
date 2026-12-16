// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-0 ground-up `#![no_std]` Rust `core` analog for VX (`//sdk/vx/vx_core`).
//!
//! Standalone `PT_INTERP`-free Fuchsia AArch64 binaries link raw `.o` files
//! without `libcore.rlib`. `vx_core` re-exports only zero-cost inline/type items
//! from `::core` and provides verified (`#[curry::verified]`), panic-free,
//! zero-`SRET(x8)` implementations of out-of-line routines (`str`, `slice`,
//! `num`, `hash`, `fmt`, `ascii`).
#![no_std]

pub use ::core::{cmp, convert, marker, mem, ops, option, ptr, result};

pub mod ascii;
pub mod fmt;
pub mod hash;
pub mod num;
pub mod slice;
pub mod str;

/// Assert at compile time that `F` is a zero-sized `Copy + 'static` type.
#[inline(always)]
pub const fn assert_zst<F: Copy + 'static>() {
    const {
        assert!(core::mem::size_of::<F>() == 0, "expected a stateless (zero-sized) Copy type");
    }
}

/// Reconstruct a zero-sized `Copy + 'static` value of type `F`.
///
/// # Safety
///
/// `F` must be inhabited and must carry no unfulfilled construction safety
/// invariant (for example, a closure or function item previously witnessed by
/// value).
#[inline(always)]
pub unsafe fn instantiate_zst<F: Copy + 'static>() -> F {
    assert_zst::<F>();
    // SAFETY: `size_of::<F>() == 0`, `F: Copy`, and the caller guarantees `F` is inhabited
    // with no unfulfilled construction safety invariant.
    unsafe { core::mem::MaybeUninit::<F>::zeroed().assume_init() }
}
