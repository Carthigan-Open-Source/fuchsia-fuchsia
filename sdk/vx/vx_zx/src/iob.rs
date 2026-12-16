// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon IOBuffer object (`ZX_OBJ_TYPE_IOB`), mirroring upstream
//! `sdk/rust/zx/src/iob.rs`.

use vx_sys::{ZxIobWriteOptions, ZxIovec, zx_iob_writev};

use crate::handle::{Peered, impl_handle_based};
use crate::rights::Rights;
use crate::status::Status;

impl_handle_based!(
    /// Owned RAII handle to a Zircon IOBuffer endpoint (`ZX_OBJ_TYPE_IOB`).
    Iob
);

impl Peered for Iob {}

impl Iob {
    /// Perform a mediated scatter-gather write to `region_index` via `zx_iob_writev`.
    ///
    /// # Safety
    ///
    /// Every non-empty entry in `vectors` must point to a valid readable buffer of at least
    /// `capacity` bytes for the duration of the syscall.
    #[inline(always)]
    pub unsafe fn writev_raw(
        &self,
        options: ZxIobWriteOptions,
        region_index: u32,
        vectors: &[ZxIovec],
    ) -> Result<(), Status> {
        // SAFETY: Caller guarantees each iovec buffer is readable; `vectors.as_ptr()` is valid
        // for `vectors.len()` elements.
        let st = unsafe {
            zx_iob_writev(self.raw_handle(), options, region_index, vectors.as_ptr(), vectors.len())
        };
        Status::ok(st)
    }

    /// Perform a mediated write of `data` into `region_index` (with `options = 0`) via
    /// `zx_iob_writev`.
    #[inline(always)]
    pub fn write(&self, region_index: u32, data: &[u8]) -> Result<(), Status> {
        let iov = [ZxIovec { buffer: data.as_ptr(), capacity: data.len() }];
        // SAFETY: `data` is borrowed and readable for `data.len()` bytes.
        unsafe { self.writev_raw(0, region_index, &iov) }
    }

    /// Duplicate this IOBuffer handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Iob, Status> {
        self.0.duplicate(rights).map(Iob)
    }
}
