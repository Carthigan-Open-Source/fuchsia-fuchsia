// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon Event object (`ZX_OBJ_TYPE_EVENT`), mirroring upstream
//! `sdk/rust/zx/src/event.rs`.

use vx_sys::{ZX_HANDLE_INVALID, ZxHandle, zx_event_create};

use crate::handle::impl_handle_based;
use crate::rights::Rights;
use crate::status::Status;

impl_handle_based!(
    /// Owned RAII handle to a Zircon Event (`ZX_OBJ_TYPE_EVENT`).
    Event
);

impl Event {
    /// Create a new Zircon event object via `zx_event_create`.
    #[inline(always)]
    pub fn create() -> Result<Event, Status> {
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `out` is a valid writable out-pointer for `zx_event_create`.
        let st = unsafe { zx_event_create(0, &mut out as *mut ZxHandle) };
        Status::ok(st)?;
        // SAFETY: `zx_event_create` returned `ZX_OK`, transferring sole ownership of `out`.
        Ok(unsafe { Event::from_raw(out) })
    }

    /// Duplicate this event handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Event, Status> {
        self.0.duplicate(rights).map(Event)
    }
}
