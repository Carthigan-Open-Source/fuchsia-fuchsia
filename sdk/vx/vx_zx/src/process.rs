// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon Process object (`ZX_OBJ_TYPE_PROCESS`), mirroring upstream
//! `sdk/vx/zx/src/process.rs`.

use vx_sys::{
    ZX_HANDLE_INVALID, ZxHandle, ZxVaddr, zx_process_create, zx_process_exit, zx_process_start,
};

use crate::handle::{Handle, NullableHandle, impl_handle_based};
use crate::job::Job;
use crate::rights::Rights;
use crate::status::Status;
use crate::thread::Thread;
use crate::vmar::ChildVmar;

impl_handle_based!(
    /// Owned RAII handle to a Zircon Process (`ZX_OBJ_TYPE_PROCESS`).
    Process
);

impl Process {
    /// Terminate the current Zircon process with exit status `retcode` via
    /// `zx_process_exit`.
    #[inline(always)]
    pub fn exit(retcode: i64) -> ! {
        // SAFETY: Terminating the current process via `zx_process_exit` is always valid.
        unsafe { zx_process_exit(retcode) }
    }

    /// Create a new Zircon process inside `job` with `name` and `options`
    /// (`0` or [`vx_sys::ZX_PROCESS_SHARED`]) via `zx_process_create`,
    /// returning `(process, root_vmar)`.
    ///
    /// The returned [`ChildVmar`] refers strictly to the new child process's
    /// address space (disjoint from the caller's address space), enabling safe
    /// `map`, `unmap`, `allocate`, and `destroy` operations without `unsafe`.
    #[inline(always)]
    pub fn create(job: &Job, name: &[u8], options: u32) -> Result<(Process, ChildVmar), Status> {
        let mut proc_h: ZxHandle = ZX_HANDLE_INVALID;
        let mut vmar_h: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `job` is a borrowed handle, `name.as_ptr()` is guaranteed non-null
        // (even when empty, matching Zircon's non-null `name` check) and valid for
        // `name.len()` bytes, and `proc_h`/`vmar_h` are valid writable out-pointers.
        let st = unsafe {
            zx_process_create(
                job.raw_handle(),
                name.as_ptr(),
                name.len(),
                options,
                &mut proc_h as *mut ZxHandle,
                &mut vmar_h as *mut ZxHandle,
            )
        };
        Status::ok(st)?;
        // SAFETY: `zx_process_create` returned `ZX_OK`, transferring sole ownership of the
        // new child process handle and its distinct child-process root VMAR handle.
        Ok((unsafe { Process::from_raw(proc_h) }, unsafe { ChildVmar::from_raw(vmar_h) }))
    }

    /// Start execution of `thread` inside this process at `(entry, stack)` with
    /// initial argument handle `arg1` and scalar `arg2` via `zx_process_start`.
    ///
    /// Per Zircon's syscall contract (`@release`), `arg1` is **always** consumed
    /// by the kernel (transferred to the child process on `ZX_OK`, or closed on
    /// error), so `arg1` is moved by value and never closed by `Drop`.
    #[inline(always)]
    pub fn start(
        &self,
        thread: &Thread,
        entry: usize,
        stack: usize,
        arg1: Handle,
        arg2: usize,
    ) -> Result<(), Status> {
        self.start_with_nullable(thread, entry, stack, NullableHandle::from(arg1), arg2)
    }

    /// Variant of [`Process::start`] accepting a [`NullableHandle`] for `arg1`
    /// (permitting [`NullableHandle::invalid()`] when no handle is transferred).
    ///
    /// Per Zircon's syscall contract (`@release`), if `arg1` is valid it is
    /// unconditionally consumed by the kernel on both success and failure.
    #[inline(always)]
    pub fn start_with_nullable(
        &self,
        thread: &Thread,
        entry: usize,
        stack: usize,
        arg1: NullableHandle,
        arg2: usize,
    ) -> Result<(), Status> {
        let raw_arg1 = arg1.into_raw();
        // SAFETY: `self` and `thread` are borrowed live handles, and `arg1` ownership has
        // been transferred to `zx_process_start` via `into_raw()` (consumed unconditionally
        // on both success and error when non-zero; `ZX_HANDLE_INVALID` transfers no handle).
        let st = unsafe {
            zx_process_start(
                self.raw_handle(),
                thread.raw_handle(),
                entry as ZxVaddr,
                stack as ZxVaddr,
                raw_arg1,
                arg2,
            )
        };
        Status::ok(st)
    }

    /// Duplicate this process handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Process, Status> {
        self.0.duplicate(rights).map(Process)
    }
}
