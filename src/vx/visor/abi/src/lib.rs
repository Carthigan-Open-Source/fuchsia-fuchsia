// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Canonical V0 visor ABI crate (`//src/vx/visor/abi`).
//!
//! Defines the single source of truth for visor identity newtypes
//! ([`TenantId`], [`ProgramId`], [`FiberId`]), execution mode ([`VisorMode`]),
//! the opaque `tpidr_el0` fiber-local storage block ([`VisorContext`]), and
//! the **sole** `mrs`/`msr tpidr_el0` system-register accessors in the VX
//! runtime stack ([`current_context`], [`set_current_context`]).
//!
//! On AArch64 (`target_arch = "aarch64"`), this crate is strictly `#![no_std]`
//! with zero mutable globals and zero `x18` touches. On non-AArch64 hosts
//! (for native unit tests), it transparently backs `tpidr_el0` with a standard
//! `thread_local!` slot without requiring custom `--cfg` flags.
#![cfg_attr(target_arch = "aarch64", no_std)]

pub mod context;
pub mod fls;
#[forbid(unsafe_code)]
pub mod ids;

pub use context::VisorContext;
pub use fls::{current_context, read_tpidr_el0, set_current_context, write_tpidr_el0};
pub use ids::{FiberId, ProgramId, TenantId, VisorMode};
