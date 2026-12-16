// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon Job object (`ZX_OBJ_TYPE_JOB`), mirroring upstream
//! `sdk/vx/zx/src/job.rs`.

use crate::handle::{NullableHandle, impl_handle_based};
use crate::rights::Rights;
use crate::status::Status;

impl_handle_based!(
    /// Owned RAII handle to a Zircon Job (`ZX_OBJ_TYPE_JOB`).
    Job
);

impl Job {
    /// Wrap a startup/default job handle (e.g. `PA_JOB_DEFAULT`) as an owned [`Job`].
    #[inline(always)]
    pub fn default_from_handle(handle: impl Into<NullableHandle>) -> Self {
        Self::from_handle(handle.into())
    }

    /// Duplicate this job handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Job, Status> {
        self.0.duplicate(rights).map(Job)
    }
}
