// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon Thread object (`ZX_OBJ_TYPE_THREAD`), mirroring upstream
//! `sdk/vx/zx/src/thread.rs`.

use vx_sys::{ZX_HANDLE_INVALID, ZxHandle, zx_object_set_profile, zx_thread_create};

use crate::handle::impl_handle_based;
use crate::process::Process;
use crate::profile::Profile;
use crate::rights::Rights;
use crate::status::Status;

impl_handle_based!(
    /// Owned RAII handle to a Zircon Thread (`ZX_OBJ_TYPE_THREAD`).
    Thread
);

impl Thread {
    /// Create a new Zircon thread inside `process` with `name` via `zx_thread_create`.
    #[inline(always)]
    pub fn create(process: &Process, name: &[u8]) -> Result<Thread, Status> {
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `process` is a borrowed handle, `name.as_ptr()` is guaranteed non-null
        // (even when empty, matching Zircon's non-null `name` check) and valid for
        // `name.len()` bytes, and `out` is a valid writable out-pointer.
        let st = unsafe {
            zx_thread_create(
                process.raw_handle(),
                name.as_ptr(),
                name.len(),
                0,
                &mut out as *mut ZxHandle,
            )
        };
        Status::ok(st)?;
        // SAFETY: `zx_thread_create` returned `ZX_OK`, transferring sole ownership of `out`.
        Ok(unsafe { Thread::from_raw(out) })
    }

    /// Duplicate this thread handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Thread, Status> {
        self.0.duplicate(rights).map(Thread)
    }

    /// Apply a scheduler [`Profile`] to this thread via `zx_object_set_profile`.
    #[inline(always)]
    pub fn set_profile(&self, profile: &Profile) -> Result<(), Status> {
        // SAFETY: Both handles are borrowed for the duration of `zx_object_set_profile`.
        let st = unsafe { zx_object_set_profile(self.raw_handle(), profile.raw_handle(), 0) };
        Status::ok(st)
    }
}
