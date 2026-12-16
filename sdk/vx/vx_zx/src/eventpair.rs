// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon paired event object (`ZX_OBJ_TYPE_EVENTPAIR`), mirroring upstream
//! `sdk/vx/zx/src/eventpair.rs`.

use vx_sys::{ZX_HANDLE_INVALID, ZxHandle, zx_eventpair_create};

use crate::handle::{Peered, impl_handle_based};
use crate::rights::Rights;
use crate::status::Status;

impl_handle_based!(
    /// Owned RAII handle to a Zircon eventpair (`ZX_OBJ_TYPE_EVENTPAIR`).
    EventPair
);

impl Peered for EventPair {}

impl EventPair {
    /// Create a connected pair of Zircon eventpair handles via `zx_eventpair_create`.
    #[inline(always)]
    pub fn create() -> Result<(EventPair, EventPair), Status> {
        let mut h0: ZxHandle = ZX_HANDLE_INVALID;
        let mut h1: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `h0` and `h1` are valid writable out-pointers for `zx_eventpair_create`.
        let st =
            unsafe { zx_eventpair_create(0, &mut h0 as *mut ZxHandle, &mut h1 as *mut ZxHandle) };
        Status::ok(st)?;
        // SAFETY: `zx_eventpair_create` returned `ZX_OK`, transferring sole ownership of two
        // newly created eventpair handles in `h0` and `h1`.
        Ok((unsafe { EventPair::from_raw(h0) }, unsafe { EventPair::from_raw(h1) }))
    }

    /// Duplicate this eventpair handle with `rights`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<EventPair, Status> {
        self.0.duplicate(rights).map(EventPair)
    }
}
