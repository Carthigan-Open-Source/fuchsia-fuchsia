// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-2 ground-up `#![no_std]` Rust `std` analog for Curry (`//sdk/vx/vx_std`).
//!
//! Depends strictly on `//sdk/vx/vx_core` (Layer 0) and `//sdk/vx/vx_alloc`
//! (Layer 1) with **zero `vx_zx`**, **zero FIDL**, and **zero `//src/vx/`**
//! dependencies. Connects to fiber-local / standalone runtime services solely
//! via link-time C-ABI symbols (`__vx_alloc`, `__vx_dealloc`, `__vx_hash_seed`,
//! `__vx_exit`).
#![no_std]

// Re-export `vx_core` modules.
pub use vx_core::{
    ascii, cmp, convert, fmt, hash, marker, mem, num, ops, option, ptr, result, slice, str,
};

// Re-export public `vx_alloc` modules (hiding internal `raw_vec`).
pub use vx_alloc::{alloc, boxed, string, vec};

pub mod collections;
pub mod prelude;
pub mod process;
