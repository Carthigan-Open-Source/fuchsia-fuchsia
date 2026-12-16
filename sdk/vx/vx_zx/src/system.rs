// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon system & clock queries (`zx_system_*`, `zx_clock_get_monotonic`,
//! `zx_clock_get_boot`), mirroring upstream `sdk/rust/zx/src/system.rs` and `time.rs`.

use vx_sys::{
    ZX_HANDLE_INVALID, ZX_SYSTEM_EVENT_IMMINENT_OUT_OF_MEMORY,
    ZX_SYSTEM_EVENT_MEMORY_PRESSURE_CRITICAL, ZX_SYSTEM_EVENT_MEMORY_PRESSURE_NORMAL,
    ZX_SYSTEM_EVENT_MEMORY_PRESSURE_WARNING, ZX_SYSTEM_EVENT_OUT_OF_MEMORY, ZX_TIME_INFINITE,
    ZxHandle, ZxInstantBoot, ZxInstantMono, zx_clock_get_boot, zx_clock_get_monotonic,
    zx_cprng_draw, zx_system_event_type_t, zx_system_get_event, zx_system_get_page_size,
};

use crate::event::Event;
use crate::job::Job;
use crate::status::Status;

/// System memory-pressure event kinds (`zx_system_event_type_t`).
#[curry::stable]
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

/// A timestamp from the Zircon boot clock (`zx_instant_boot_t`), which advances
/// even while the system is suspended (mirroring upstream `zx::BootInstant`).
#[curry::stable]
#[derive(Copy, Clone, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct BootInstant(ZxInstantBoot);

impl BootInstant {
    /// Zero boot timestamp (`0` nanoseconds).
    pub const ZERO: Self = Self(0);

    /// Infinite future boot timestamp (`ZX_TIME_INFINITE`).
    pub const INFINITE: Self = Self(ZX_TIME_INFINITE);

    /// Infinite past boot timestamp (`i64::MIN`).
    pub const INFINITE_PAST: Self = Self(i64::MIN);

    /// Construct a [`BootInstant`] from a raw nanosecond count.
    #[inline(always)]
    pub const fn from_nanos(nanos: ZxInstantBoot) -> Self {
        Self(nanos)
    }

    /// Return the raw nanosecond count (`zx_instant_boot_t`).
    #[inline(always)]
    pub const fn into_nanos(self) -> ZxInstantBoot {
        self.0
    }

    /// Read the current boot clock via `zx_clock_get_boot`.
    #[inline(always)]
    pub fn get() -> Self {
        Self(clock_get_boot())
    }
}

/// Return the current monotonic time in nanoseconds (`zx_clock_get_monotonic`).
#[inline(always)]
pub fn clock_get_monotonic() -> ZxInstantMono {
    // SAFETY: `zx_clock_get_monotonic` is a pure vDSO query taking no arguments.
    unsafe { zx_clock_get_monotonic() }
}

/// Return the current boot time in nanoseconds (`zx_clock_get_boot`).
#[inline(always)]
pub fn clock_get_boot() -> ZxInstantBoot {
    // SAFETY: `zx_clock_get_boot` is a pure vDSO query taking no arguments.
    unsafe { zx_clock_get_boot() }
}

/// Fill `buf` with cryptographically secure random bytes from the kernel CPRNG
/// (`zx_cprng_draw`).
#[inline(always)]
pub fn cprng_draw(buf: &mut [u8]) {
    // SAFETY: `buf` is a valid, exclusively borrowed writable byte slice for `buf.len()` bytes.
    unsafe { zx_cprng_draw(buf.as_mut_ptr(), buf.len()) };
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
