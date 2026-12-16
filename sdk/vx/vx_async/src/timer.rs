// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Virtualized `#![no_std]` guest timer and sleep API (`vx_async::timer`).
//!
//! Multiplexes per-fiber wakeup deadlines onto the runtime's port wait loop
//! via the link-time C-ABI hook `__vx_sleep_until(deadline: ZxTime) -> ZxStatus`,
//! creating **zero** kernel `TimerDispatcher` objects.
//!
//! Provides strongly-typed timeline wrappers ([`MonotonicInstant`] and
//! [`BootInstant`]) alongside the raw `ZxTime` APIs for zero-churn
//! compatibility with existing callers.
#![deny(unsafe_code)]

use core::mem::{align_of, offset_of, size_of};

use vx_types::{ZX_TIME_INFINITE, ZxInstantMono, ZxTime};
use vx_zx::{Status, clock_get_monotonic};

pub use vx_zx::BootInstant;

mod ffi {
    #![allow(unsafe_code)]

    use vx_types::{ZxStatus, ZxTime};

    unsafe extern "C" {
        fn __vx_sleep_until(deadline: ZxTime) -> ZxStatus;
    }

    #[inline(always)]
    pub(crate) fn sleep_until_raw(deadline: ZxTime) -> ZxStatus {
        // SAFETY: `__vx_sleep_until` is a link-time C-ABI runtime symbol
        // provided by the runtime scheduler (or host test harness) that takes a
        // plain `i64` deadline and returns a `ZxStatus`.
        unsafe { __vx_sleep_until(deadline) }
    }
}

/// Strongly-typed Zircon monotonic clock timestamp (nanoseconds, pauses during
/// system suspend; mirrors `fuchsia_async::MonotonicInstant`).
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonotonicInstant(ZxInstantMono);

const _: () = assert!(size_of::<MonotonicInstant>() == 8);
const _: () = assert!(align_of::<MonotonicInstant>() == 8);

impl MonotonicInstant {
    /// Infinite future monotonic deadline (`ZX_TIME_INFINITE`).
    pub const INFINITE: Self = Self(ZX_TIME_INFINITE);
    /// Earliest representable monotonic timestamp (`i64::MIN`).
    pub const INFINITE_PAST: Self = Self(i64::MIN);
    /// Monotonic epoch (`0` ns).
    pub const ZERO: Self = Self(0);

    /// Construct a [`MonotonicInstant`] from raw nanoseconds.
    #[inline(always)]
    pub const fn from_nanos(nanos: ZxInstantMono) -> Self {
        Self(nanos)
    }

    /// Return the underlying raw monotonic nanoseconds.
    #[inline(always)]
    pub const fn into_nanos(self) -> ZxInstantMono {
        self.0
    }

    /// Return `true` iff this timestamp equals [`Self::INFINITE`].
    #[inline(always)]
    pub const fn is_infinite(self) -> bool {
        self.0 == ZX_TIME_INFINITE
    }

    /// Read the current Zircon monotonic clock via `zx_clock_get_monotonic`.
    #[curry::verified]
    pub fn now() -> Self {
        Self(clock_get_monotonic())
    }
}

impl From<ZxInstantMono> for MonotonicInstant {
    #[inline(always)]
    fn from(nanos: ZxInstantMono) -> Self {
        Self(nanos)
    }
}

impl From<MonotonicInstant> for ZxInstantMono {
    #[inline(always)]
    fn from(instant: MonotonicInstant) -> Self {
        instant.0
    }
}

/// Cooperatively sleep the calling guest fiber until monotonic timestamp
/// `deadline` (nanoseconds) using the runtime's virtual timer wheel
/// (`0` kernel `TimerDispatcher` objects).
///
/// - Fast path: if `deadline <= vx_zx::clock_get_monotonic()`, returns `Ok(())`
///   immediately without parking or calling `__vx_sleep_until`.
/// - Returns `Ok(())` when `deadline` expires.
/// - Returns `Err(Status::CANCELED)` if the fiber is cooperatively stopped
///   (`ComponentController.Stop`) while sleeping.
/// - Returns `Err(Status::NOT_SUPPORTED)` when invoked outside a hosted
///   runtime with virtual timer support.
#[curry::verified]
pub fn sleep_until(deadline: ZxTime) -> Result<(), Status> {
    if deadline <= clock_get_monotonic() {
        return Ok(());
    }
    Status::ok(ffi::sleep_until_raw(deadline))
}

/// Typed [`MonotonicInstant`] wrapper around [`sleep_until`].
#[curry::verified]
pub fn sleep_until_instant(deadline: MonotonicInstant) -> Result<(), Status> {
    sleep_until(deadline.into_nanos())
}

/// Reusable virtual timer handle storing a single monotonic wakeup deadline
/// (`#[repr(C)]`, `16` bytes, `8`-byte aligned, `Copy`, zero kernel handles).
///
/// Designed for single-threaded state machines such as `activity` that arm,
/// reset, cancel, and wait on idle-transition deadlines without allocating
/// kernel `zx::Timer` objects.
#[curry::opaque]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct Timer {
    /// Monotonic wakeup timestamp in nanoseconds (`ZX_TIME_INFINITE` when disarmed).
    deadline: ZxTime,
    /// `true` iff a finite or explicit wakeup deadline is armed.
    armed: bool,
}

const _: () = assert!(size_of::<Timer>() == 16);
const _: () = assert!(align_of::<Timer>() == 8);
const _: () = assert!(offset_of!(Timer, deadline) == 0);
const _: () = assert!(offset_of!(Timer, armed) == 8);

impl Timer {
    /// Disarmed [`Timer`] sentinel (`is_armed() == false`).
    const DISARMED: Self = Self { deadline: ZX_TIME_INFINITE, armed: false };

    /// Construct a disarmed [`Timer`] without inlining its layout into callers.
    #[curry::verified]
    pub const fn disarmed() -> Self {
        Self::DISARMED
    }

    /// Construct an armed [`Timer`] set to expire at monotonic `deadline` (ns).
    #[curry::verified]
    pub const fn at(deadline: ZxTime) -> Self {
        Self { deadline, armed: true }
    }

    /// Construct an armed [`Timer`] set to expire at [`MonotonicInstant`] `deadline`.
    #[curry::verified]
    pub const fn at_instant(deadline: MonotonicInstant) -> Self {
        Self { deadline: deadline.into_nanos(), armed: true }
    }

    /// Return `true` iff this timer is currently armed.
    #[curry::verified]
    pub const fn is_armed(&self) -> bool {
        self.armed
    }

    /// Return the armed monotonic wakeup deadline, or `None` if disarmed.
    #[curry::verified]
    pub const fn deadline(&self) -> Option<ZxTime> {
        if self.armed { Some(self.deadline) } else { None }
    }

    /// Return the armed [`MonotonicInstant`] wakeup deadline, or `None` if disarmed.
    #[curry::verified]
    pub const fn deadline_instant(&self) -> Option<MonotonicInstant> {
        if self.armed { Some(MonotonicInstant::from_nanos(self.deadline)) } else { None }
    }

    /// Arm (or reschedule) this timer to `deadline` (monotonic ns).
    #[curry::verified]
    pub fn reset(&mut self, deadline: ZxTime) {
        self.deadline = deadline;
        self.armed = true;
    }

    /// Arm (or reschedule) this timer to [`MonotonicInstant`] `deadline`.
    #[curry::verified]
    pub fn reset_instant(&mut self, deadline: MonotonicInstant) {
        self.deadline = deadline.into_nanos();
        self.armed = true;
    }

    /// Disarm this timer without issuing any syscall.
    #[curry::verified]
    pub fn cancel(&mut self) {
        self.deadline = ZX_TIME_INFINITE;
        self.armed = false;
    }

    /// Sleep until this timer's armed deadline via [`sleep_until`], returning
    /// `Err(Status::BAD_STATE)` if disarmed.
    #[curry::verified]
    pub fn wait(&self) -> Result<(), Status> {
        if !self.armed {
            return Err(Status::BAD_STATE);
        }
        sleep_until(self.deadline)
    }

    /// One-shot sleep: sleeps until this timer's armed deadline and disarms
    /// `self` **only** when [`sleep_until`] returns `Ok(())`.
    ///
    /// - Returns `Err(Status::BAD_STATE)` immediately if disarmed.
    /// - On `Err(Status::CANCELED)` or `Err(Status::NOT_SUPPORTED)`, leaves
    ///   `self` armed with its original deadline intact.
    #[curry::verified]
    pub fn wait_once(&mut self) -> Result<(), Status> {
        if !self.armed {
            return Err(Status::BAD_STATE);
        }
        sleep_until(self.deadline)?;
        self.deadline = ZX_TIME_INFINITE;
        self.armed = false;
        Ok(())
    }
}

impl Default for Timer {
    #[inline(always)]
    fn default() -> Self {
        Self::disarmed()
    }
}
