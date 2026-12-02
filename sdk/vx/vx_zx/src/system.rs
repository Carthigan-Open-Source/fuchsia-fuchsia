// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon system & monotonic clock queries (`zx_system_*`, `zx_clock_get_monotonic`),
//! mirroring upstream `sdk/rust/zx/src/system.rs` and `clock.rs`.

use vx_sys::{
    ZX_HANDLE_INVALID, ZX_SYSTEM_EVENT_IMMINENT_OUT_OF_MEMORY,
    ZX_SYSTEM_EVENT_MEMORY_PRESSURE_CRITICAL, ZX_SYSTEM_EVENT_MEMORY_PRESSURE_NORMAL,
    ZX_SYSTEM_EVENT_MEMORY_PRESSURE_WARNING, ZX_SYSTEM_EVENT_OUT_OF_MEMORY, ZxHandle,
    ZxInstantMono, zx_clock_get_monotonic, zx_system_event_type_t, zx_system_get_event,
    zx_system_get_page_size,
};

use crate::event::Event;
use crate::job::Job;
use crate::status::Status;

/// System memory-pressure event kinds (`zx_system_event_type_t`).
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct SystemEventType(zx_system_event_type_t);

impl SystemEventType {
    pub const OUT_OF_MEMORY: Self = Self(ZX_SYSTEM_EVENT_OUT_OF_MEMORY);
    pub const MEMORY_PRESSURE_CRITICAL: Self = Self(ZX_SYSTEM_EVENT_MEMORY_PRESSURE_CRITICAL);
    pub const MEMORY_PRESSURE_WARNING: Self = Self(ZX_SYSTEM_EVENT_MEMORY_PRESSURE_WARNING);
    pub const MEMORY_PRESSURE_NORMAL: Self = Self(ZX_SYSTEM_EVENT_MEMORY_PRESSURE_NORMAL);
    pub const IMMINENT_OUT_OF_MEMORY: Self = Self(ZX_SYSTEM_EVENT_IMMINENT_OUT_OF_MEMORY);

    #[inline(always)]
    pub const fn from_raw(raw: zx_system_event_type_t) -> Self {
        Self(raw)
    }

    #[inline(always)]
    pub const fn into_raw(self) -> zx_system_event_type_t {
        self.0
    }
}

/// Return the runtime system page size in bytes (`zx_system_get_page_size`).
#[inline(always)]
pub fn system_get_page_size() -> usize {
    // SAFETY: `zx_system_get_page_size` is a pure vDSO query taking no arguments.
    unsafe { zx_system_get_page_size() as usize }
}

/// Return the current monotonic time in nanoseconds (`zx_clock_get_monotonic`).
#[inline(always)]
pub fn clock_get_monotonic() -> ZxInstantMono {
    // SAFETY: `zx_clock_get_monotonic` is a pure vDSO query taking no arguments.
    unsafe { zx_clock_get_monotonic() }
}

/// Retrieve a kernel-signaled system memory-pressure event handle via `zx_system_get_event`.
#[inline(always)]
pub fn system_get_event(root_job: &Job, kind: SystemEventType) -> Result<Event, Status> {
    let mut out: ZxHandle = ZX_HANDLE_INVALID;
    // SAFETY: `root_job` is borrowed and `out` is a valid writable out-pointer.
    let st = unsafe {
        zx_system_get_event(root_job.raw_handle(), kind.into_raw(), &mut out as *mut ZxHandle)
    };
    Status::ok(st)?;
    // SAFETY: `zx_system_get_event` returned `ZX_OK`, transferring sole ownership of `out`.
    Ok(unsafe { Event::from_raw(out) })
}
