// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fiber-local storage (`tpidr_el0`) accessors.
//!
//! This module contains the **sole** `mrs`/`msr tpidr_el0` instructions in the
//! entire VX runtime stack (under `#[cfg(target_arch = "aarch64")]`). Both
//! [`current_context`] and [`set_current_context`] are annotated with
//! `#[curry::verified]` (which currently expands to `#[inline(never)]`) so
//! system-register instructions never inline into caller crates and remain
//! confined to `visor_abi` symbols.
//!
//! On non-AArch64 hosts (`#[cfg(not(target_arch = "aarch64"))]`), the same API
//! is backed by a standard `thread_local!` cell for native unit testing without
//! custom `--cfg` flags.

use crate::context::VisorContext;

#[cfg(not(target_arch = "aarch64"))]
std::thread_local! {
    static HOST_TPIDR_EL0: std::cell::Cell<*mut VisorContext> =
        const { std::cell::Cell::new(core::ptr::null_mut()) };
}

/// Read the current fiber-local [`VisorContext`] pointer from `tpidr_el0`
/// (returns null when no context is installed, e.g. during early `_start`).
#[cfg(target_arch = "aarch64")]
#[curry::verified]
pub fn current_context() -> *mut VisorContext {
    let raw: usize;
    // SAFETY: Reading `tpidr_el0` in EL0 is architectural and touches no
    // memory, stack, flags, or `x18`.
    unsafe {
        core::arch::asm!(
            "mrs {out}, tpidr_el0",
            out = out(reg) raw,
            options(nomem, nostack, preserves_flags),
        );
    }
    raw as *mut VisorContext
}

/// Read the current fiber-local [`VisorContext`] pointer from the host
/// `thread_local!` FLS stub (returns null when unset).
#[cfg(not(target_arch = "aarch64"))]
#[curry::verified]
pub fn current_context() -> *mut VisorContext {
    HOST_TPIDR_EL0.with(std::cell::Cell::get)
}

/// Write `ctx` into the current thread's `tpidr_el0` fiber-local storage
/// register (`null` clears FLS back to pass-through mode).
///
/// # Safety
///
/// When non-null, `ctx` must be aligned to `align_of::<VisorContext>()` and
/// point to a live [`VisorContext`] for the duration it remains installed in
/// `tpidr_el0`. Callers must restore the prior value before the backing
/// [`VisorContext`] is dropped or invalidated.
#[cfg(target_arch = "aarch64")]
#[curry::verified]
pub unsafe fn set_current_context(ctx: *mut VisorContext) {
    let raw = ctx as usize;
    // SAFETY: Caller upholds the `tpidr_el0` pointer lifetime/alignment
    // invariant; writing `tpidr_el0` in EL0 touches no memory, stack, flags,
    // or `x18`.
    unsafe {
        core::arch::asm!(
            "msr tpidr_el0, {val}",
            val = in(reg) raw,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Write `ctx` into the host `thread_local!` FLS stub.
///
/// # Safety
///
/// When non-null, `ctx` must be aligned to `align_of::<VisorContext>()` and
/// point to a live [`VisorContext`] while installed.
#[cfg(not(target_arch = "aarch64"))]
#[curry::verified]
pub unsafe fn set_current_context(ctx: *mut VisorContext) {
    HOST_TPIDR_EL0.with(|slot| slot.set(ctx));
}

/// Read the raw `usize` value of `tpidr_el0` via [`current_context`] (never
/// emits an inline `mrs` in callers).
#[inline(always)]
pub fn read_tpidr_el0() -> usize {
    current_context() as usize
}

/// Write a raw `usize` value into `tpidr_el0` via [`set_current_context`]
/// (never emits an inline `msr` in callers).
///
/// # Safety
///
/// `val` must be `0` or the address of a live, properly aligned
/// [`VisorContext`] satisfying [`set_current_context`]'s safety contract.
#[inline(always)]
pub unsafe fn write_tpidr_el0(val: usize) {
    // SAFETY: Caller upholds `set_current_context`'s safety contract.
    unsafe { set_current_context(val as *mut VisorContext) };
}
