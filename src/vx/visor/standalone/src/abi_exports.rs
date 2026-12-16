// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Link-time C-ABI runtime symbols exported by `//src/vx/visor/standalone` for
//! `//sdk/vx/vx_runtime:vx_runtime_fls` and `//sdk/vx/vx_std::process`:
//! - [`__vx_take_startup_handle`]
//! - [`__vx_take_namespace_dir`]
//! - [`__vx_exit`]
//!
//! All `tpidr_el0` access goes strictly through `//src/vx/visor/abi` (zero
//! inline `mrs`/`msr` instructions in `visor_standalone.o`).

use core::mem::align_of;
use core::ptr::null_mut;

use visor_abi::{VisorContext, current_context, set_current_context};
use visor_heap::Heap;
use vx_types::{ZX_ERR_NOT_SUPPORTED, ZX_HANDLE_INVALID, ZxStatus, ZxTime};
use vx_zx::Process;

use crate::runtime::destroy_and_close_vmar;
use crate::startup::{MAX_NS_PATH_LEN, StandaloneStartupCtx};

/// Validate `tpidr_el0` and return the active [`VisorContext`] pointer iff
/// FLS is non-null, aligned, and executing in
/// [`visor_abi::VisorMode::StandaloneRoot`].
#[inline(always)]
fn active_standalone_ctx() -> Option<*mut VisorContext> {
    let ctx_ptr = current_context();
    let ctx_addr = ctx_ptr as usize;
    if ctx_addr == 0 || (ctx_addr & (align_of::<VisorContext>() - 1)) != 0 {
        return None;
    }
    // SAFETY: Non-null, aligned `tpidr_el0` points to the live `VisorContext`
    // maintained by the visor scheduler or standalone bootstrap.
    let ctx = unsafe { &*ctx_ptr };
    if !ctx.mode().is_standalone() {
        return None;
    }
    Some(ctx_ptr)
}

/// Resolve the active [`StandaloneStartupCtx`] pointer from `tpidr_el0`,
/// returning `None` if FLS is inactive, non-standalone, or has a null/misaligned
/// `startup` pointer.
#[inline(always)]
fn resolve_active_startup() -> Option<*mut StandaloneStartupCtx> {
    let ctx_ptr = active_standalone_ctx()?;
    // SAFETY: `active_standalone_ctx` verified `ctx_ptr` is non-null, aligned,
    // and in `StandaloneRoot` mode.
    let ctx = unsafe { &*ctx_ptr };
    let startup_ptr = ctx.startup_as::<StandaloneStartupCtx>();
    let startup_addr = startup_ptr as usize;
    if startup_addr == 0 || (startup_addr & (align_of::<StandaloneStartupCtx>() - 1)) != 0 {
        return None;
    }
    Some(startup_ptr)
}

/// Link-time C-ABI startup handle accessor consumed by
/// `//sdk/vx/vx_runtime:vx_runtime_fls`.
///
/// Looks up `info` (`PA_HND(type, arg)`) in the active `StandaloneStartupCtx`
/// referenced by `tpidr_el0`, transferring sole ownership of the raw Zircon
/// handle on first match (one-shot move) or returning `ZX_HANDLE_INVALID` (`0`)
/// when absent or when no standalone FLS context is installed.
#[curry::verified(c)]
pub extern "C" fn __vx_take_startup_handle(info: u32) -> u32 {
    let Some(startup_ptr) = resolve_active_startup() else {
        return ZX_HANDLE_INVALID;
    };
    // SAFETY: `startup_ptr` is non-null, aligned, and uniquely accessed on the
    // single standalone thread.
    let startup = unsafe { &mut *startup_ptr };
    match startup.take_handle(info) {
        Some(handle) => handle.into_raw(),
        None => ZX_HANDLE_INVALID,
    }
}

/// Link-time C-ABI namespace directory accessor consumed by
/// `//sdk/vx/vx_runtime:vx_runtime_fls`.
///
/// Looks up the mount path `[path_ptr, path_ptr + path_len)` in the active
/// `StandaloneStartupCtx` referenced by `tpidr_el0`, transferring sole
/// ownership of the directory channel handle on first match (one-shot move) or
/// returning `ZX_HANDLE_INVALID` (`0`) on invalid arguments, missing path, or
/// missing standalone FLS context.
///
/// # Safety
///
/// When `path_len > 0`, `path_ptr` must be non-null and valid for reading
/// `path_len` contiguous bytes for the duration of this call.
#[curry::verified(c)]
pub unsafe extern "C" fn __vx_take_namespace_dir(path_ptr: *const u8, path_len: usize) -> u32 {
    if path_ptr.is_null() || path_len == 0 || path_len > MAX_NS_PATH_LEN {
        return ZX_HANDLE_INVALID;
    }
    let Some(startup_ptr) = resolve_active_startup() else {
        return ZX_HANDLE_INVALID;
    };
    // SAFETY: Caller guarantees `[path_ptr, path_ptr + path_len)` is readable
    // for the duration of this call and `path_ptr` is non-null.
    let path = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
    // SAFETY: `startup_ptr` is non-null, aligned, and uniquely accessed on the
    // single standalone thread.
    let startup = unsafe { &mut *startup_ptr };
    match startup.take_namespace_dir(path) {
        Some(ch) => ch.into_raw(),
        None => ZX_HANDLE_INVALID,
    }
}

/// Tear down the active `StandaloneRoot` context installed in `tpidr_el0`
/// without invoking `zx_process_exit`:
/// 1. Clears [`VisorContext`] and resets `tpidr_el0` to null via `visor_abi`.
/// 2. Drains and closes all remaining unconsumed startup handles and namespace
///    directory channels in [`StandaloneStartupCtx`].
/// 3. Calls [`visor_heap::Heap::destroy`] to reclaim tenant 0, unmap all slabs
///    and large guarded VMOs, and close the heap's VMAR handle.
/// 4. Calls `zx_vmar_destroy` and closes the owned compact sub-VMAR (if any).
///
/// No-op when `tpidr_el0` is null, misaligned, or not in `StandaloneRoot` mode.
///
/// # Safety
///
/// Unmaps the entire standalone heap and destroys its backing VMAR without
/// exiting the process. Callers must guarantee that no live heap allocations
/// (such as `Box`/`Vec` values) or references into the standalone heap or
/// startup context remain accessible after this call.
#[curry::verified]
pub unsafe fn teardown_current_standalone() {
    let Some(ctx_ptr) = active_standalone_ctx() else {
        return;
    };
    // SAFETY: `active_standalone_ctx` verified `ctx_ptr` is non-null, aligned,
    // and in `StandaloneRoot` mode, exclusively owned by this single thread.
    let ctx = unsafe { &mut *ctx_ptr };

    let startup_ptr = ctx.startup_as::<StandaloneStartupCtx>();
    let heap_ptr = ctx.heap_as::<Heap>();

    // Clear `ctx` and `tpidr_el0` before releasing resources so teardown is
    // strictly one-shot and re-entrancy-safe.
    ctx.clear();
    // SAFETY: Clearing `tpidr_el0` back to null is always valid.
    unsafe { set_current_context(null_mut()) };

    let startup_valid = (startup_ptr as usize) != 0
        && ((startup_ptr as usize) & (align_of::<StandaloneStartupCtx>() - 1)) == 0;
    if startup_valid {
        // SAFETY: `startup_ptr` is non-null, aligned, and live for this context.
        unsafe { (*startup_ptr).drain_handles() };
    }

    if (heap_ptr as usize) != 0 && ((heap_ptr as usize) & (align_of::<Heap>() - 1)) == 0 {
        // SAFETY: `heap_ptr` is non-null, aligned, and live for this context.
        let _ = unsafe { (*heap_ptr).destroy() };
    }

    if startup_valid {
        // SAFETY: `heap.destroy()` unmapped every slab and large VMO inside the
        // owned compact sub-VMAR, and no active code or stack resides within it.
        let owned_vmar = unsafe { (*startup_ptr).take_owned_heap_vmar() };
        unsafe { destroy_and_close_vmar(owned_vmar) };
    }
}

/// Link-time C-ABI `HandleLinear`-safe process exit entrypoint consumed by
/// `//sdk/vx/vx_std::process` and standalone component `_start` wrappers.
///
/// Drains and closes every remaining unconsumed handle in
/// [`StandaloneStartupCtx`], destroys the standalone [`visor_heap::Heap`]
/// (including `zx_vmar_destroy` + close on the owned compact sub-VMAR), clears
/// `tpidr_el0` via `visor_abi`, and terminates the process via
/// `zx_process_exit(code as i64)` so `sf.kernel.handles = []` holds in
/// `Arm64ComponentStart`.
#[curry::verified(c)]
pub extern "C" fn __vx_exit(code: i32) -> ! {
    // SAFETY: Process termination follows immediately via `Process::exit`, so
    // no user code can observe freed heap memory or drained handles afterward.
    unsafe { teardown_current_standalone() };
    Process::exit(code as i64)
}

/// Link-time C-ABI fallback for `//sdk/vx/vx_async` (`vx_async::timer`) in
/// standalone `PT_INTERP`-free binaries (which do not link `visor_sched`).
///
/// Always returns `ZX_ERR_NOT_SUPPORTED` until `s27a-zx45-syscalls` provides
/// `zx_nanosleep` for standalone processes.
// TODO(stage27-integration): delegate to `vx_zx::nanosleep(deadline)` once `zx45` lands.
#[curry::verified(c)]
pub extern "C" fn __vx_sleep_until(_deadline: ZxTime) -> ZxStatus {
    ZX_ERR_NOT_SUPPORTED
}
