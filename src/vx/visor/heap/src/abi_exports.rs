// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Link-time C-ABI allocator and hash-seed symbols backed by `visor_abi` FLS.
//!
//! Exports the exact symbols consumed by `//sdk/vx/vx_alloc` and
//! `//sdk/vx/vx_std`:
//! - [`__vx_alloc`]
//! - [`__vx_dealloc`]
//! - [`__vx_hash_seed`]
//!
//! Each symbol resolves the active [`VisorContext`] strictly via
//! [`visor_abi::current_context`] (zero inline `mrs`/`msr tpidr_el0`
//! instructions in `visor_heap.o`).

use core::mem::align_of;
use core::ptr::{NonNull, null_mut};

use visor_abi::{VisorContext, current_context, set_current_context};

use crate::Heap;

/// Deterministic non-zero fallback 64-bit hash seed returned by
/// [`__vx_hash_seed`] when no [`VisorContext`] is currently installed in
/// `tpidr_el0` (`ctx == null`, e.g. during early `_start`).
pub const FALLBACK_HASH_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Validate `ctx_ptr` and extract `(ctx_ptr, heap_ptr, tenant)`.
#[inline(always)]
unsafe fn resolve_active_heap() -> Option<(*mut VisorContext, *mut Heap, visor_abi::TenantId)> {
    let ctx_ptr = current_context();
    let ctx_addr = ctx_ptr as usize;
    if ctx_addr == 0 || (ctx_addr & (align_of::<VisorContext>() - 1)) != 0 {
        return None;
    }
    // SAFETY: Non-null, aligned `tpidr_el0` points to the live `VisorContext`
    // maintained by the visor scheduler or standalone bootstrap.
    let ctx = unsafe { &*ctx_ptr };
    let heap_ptr = ctx.heap_as::<Heap>();
    let heap_addr = heap_ptr as usize;
    if heap_addr == 0 || (heap_addr & (align_of::<Heap>() - 1)) != 0 {
        return None;
    }
    Some((ctx_ptr, heap_ptr, ctx.tenant_id()))
}

/// Link-time C-ABI allocator entrypoint for `//sdk/vx/vx_alloc`.
///
/// Allocates `size` bytes aligned to `align` from the [`Heap`] and
/// [`visor_abi::TenantId`] recorded in the current fiber-local [`VisorContext`].
/// Temporarily clears `tpidr_el0` while inside `Heap::alloc` so the allocator's
/// internal VMO/VMAR syscalls on the host's `compact_heap_vmar` bypass guest
/// handle interposition cleanly, then restores `ctx_ptr` unconditionally.
/// Returns null cleanly on null/invalid FLS, OOM, quota exceeded, or invalid
/// arguments without panicking.
///
/// # Safety
///
/// When `tpidr_el0` is non-null, it must point to a valid, aligned
/// [`VisorContext`] whose `heap` pointer (when non-null) references an active
/// [`Heap`] exclusively owned by the current single-threaded execution context.
#[curry::verified(c)]
pub unsafe extern "C" fn __vx_alloc(size: usize, align: usize) -> *mut u8 {
    // SAFETY: Upheld by the `tpidr_el0` FLS contract documented above.
    let Some((ctx_ptr, heap_ptr, tenant)) = (unsafe { resolve_active_heap() }) else {
        return null_mut();
    };
    // SAFETY: Single-threaded visor/standalone execution grants exclusive access
    // to `Heap`. Clearing `tpidr_el0` puts `visor_vdso_trampolines` into direct
    // real-vDSO pass-through for `Heap`'s own host-VMAR syscalls, and we
    // unconditionally restore `ctx_ptr` before returning.
    unsafe { set_current_context(null_mut()) };
    let heap = unsafe { &mut *heap_ptr };
    let out = match heap.alloc(tenant, size, align) {
        Ok(ptr) => ptr.as_ptr(),
        Err(_) => null_mut(),
    };
    unsafe { set_current_context(ctx_ptr) };
    out
}

/// Link-time C-ABI deallocator entrypoint for `//sdk/vx/vx_alloc`.
///
/// Frees an allocation previously obtained from [`__vx_alloc`] for the current
/// fiber-local [`VisorContext`]'s tenant with matching `(size, align)`.
/// Temporarily clears `tpidr_el0` around `Heap::free` so slab/large VMAR unmaps
/// bypass guest handle interposition cleanly, then restores `ctx_ptr`. Safely
/// ignores null `ptr` or null/invalid FLS without panicking.
///
/// # Safety
///
/// - When `tpidr_el0` is non-null, it must point to a valid, aligned
///   [`VisorContext`] whose `heap` pointer (when non-null) references an active
///   [`Heap`] exclusively owned by the current single-threaded execution context.
/// - When `ptr` is non-null, it must be a live allocation previously returned
///   by [`__vx_alloc`] for the same tenant and `(size, align)` with no
///   remaining live references.
#[curry::verified(c)]
pub unsafe extern "C" fn __vx_dealloc(ptr: *mut u8, size: usize, align: usize) {
    let Some(nn) = NonNull::new(ptr) else {
        return;
    };
    // SAFETY: Upheld by the `tpidr_el0` FLS contract documented above.
    let Some((ctx_ptr, heap_ptr, tenant)) = (unsafe { resolve_active_heap() }) else {
        return;
    };
    // SAFETY: Single-threaded visor/standalone execution grants exclusive access
    // to `Heap`; clear `tpidr_el0` during host-VMAR unmaps and restore on exit.
    unsafe { set_current_context(null_mut()) };
    let heap = unsafe { &mut *heap_ptr };
    // SAFETY: Caller returns a live allocation obtained for `tenant` with matching `(size, align)`.
    let _ = unsafe { heap.free(tenant, nn, size, align) };
    unsafe { set_current_context(ctx_ptr) };
}

/// Link-time C-ABI per-context hash seed accessor for `//sdk/vx/vx_std`.
///
/// Reads `VisorContext::hash_seed` from the current `tpidr_el0` FLS block, or
/// returns [`FALLBACK_HASH_SEED`] when no context is installed (`ctx == null`).
#[curry::verified(c)]
pub extern "C" fn __vx_hash_seed() -> u64 {
    let ctx_ptr = current_context();
    let ctx_addr = ctx_ptr as usize;
    if ctx_addr == 0 || (ctx_addr & (align_of::<VisorContext>() - 1)) != 0 {
        return FALLBACK_HASH_SEED;
    }
    // SAFETY: Non-null, aligned `tpidr_el0` points to the live `VisorContext`
    // maintained by the visor scheduler or standalone bootstrap.
    let ctx = unsafe { &*ctx_ptr };
    ctx.hash_seed()
}
