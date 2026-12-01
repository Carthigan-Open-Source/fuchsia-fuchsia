// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use fuchsia_async as fasync;
use netstack3_core::{AtomicInstant, Instant};

use crate::bindings::util::IntoFidl;
use crate::bindings::{InspectableValue, Inspector};

/// Abstraction over `fuchsia_async` instant types backed by an `i64` nanosecond
/// count.
pub(crate) trait TimeInNanos:
    Copy + Clone + Ord + Eq + std::fmt::Debug + Send + Sync + 'static
{
    fn now() -> Self;
    fn into_nanos(self) -> i64;
    fn from_nanos(nanos: i64) -> Self;
}

impl TimeInNanos for fasync::MonotonicInstant {
    fn now() -> Self {
        fasync::MonotonicInstant::now()
    }

    fn into_nanos(self) -> i64 {
        fasync::MonotonicInstant::into_nanos(self)
    }

    fn from_nanos(nanos: i64) -> Self {
        fasync::MonotonicInstant::from_nanos(nanos)
    }
}

impl TimeInNanos for fasync::BootInstant {
    fn now() -> Self {
        fasync::BootInstant::now()
    }

    fn into_nanos(self) -> i64 {
        fasync::BootInstant::into_nanos(self)
    }

    fn from_nanos(nanos: i64) -> Self {
        fasync::BootInstant::from_nanos(nanos)
    }
}

/// A thin wrapper around a `fuchsia_async` instant that implements `core::Instant`.
#[derive(PartialEq, Eq, PartialOrd, Ord, Copy, Clone, Debug)]
pub(crate) struct GenericStackTime<T>(T);

/// A thin wrapper around `fuchsia_async::MonotonicInstant` that implements `core::Instant`.
pub(crate) type StackTime = GenericStackTime<fasync::MonotonicInstant>;

/// A thin wrapper around `fuchsia_async::BootInstant` that implements `core::Instant`.
pub(crate) type BootStackTime = GenericStackTime<fasync::BootInstant>;

impl<T> GenericStackTime<T> {
    /// Construct a new instant wrapper from the given `fuchsia_async` instant.
    pub(crate) const fn new(time: T) -> Self {
        Self(time)
    }

    /// Convert into the underlying `fuchsia_async` instant.
    pub(crate) fn into_fuchsia_time(self) -> T {
        let Self(time) = self;
        time
    }
}

impl<T: TimeInNanos> GenericStackTime<T> {
    /// Construct a new instant wrapper at the current time.
    pub(crate) fn now() -> Self {
        Self(T::now())
    }
}

impl StackTime {
    /// Construct a new [`StackTime`] from a [`zx::MonotonicInstant`].
    pub(crate) fn from_zx(time: zx::MonotonicInstant) -> StackTime {
        Self(fasync::MonotonicInstant::from_zx(time))
    }

    /// Convert [`StackTime`] into a [`zx::MonotonicInstant`].
    pub(crate) fn into_zx(self) -> zx::MonotonicInstant {
        let Self(time) = self;
        time.into_zx()
    }
}

impl<T: TimeInNanos> Instant for GenericStackTime<T> {
    fn checked_duration_since(&self, earlier: Self) -> Option<Duration> {
        (self >= &earlier)
            .then(|| Duration::from_nanos(self.0.into_nanos().abs_diff(earlier.0.into_nanos())))
    }

    fn checked_add(&self, duration: Duration) -> Option<Self> {
        Some(Self(T::from_nanos(
            self.0.into_nanos().checked_add(i64::try_from(duration.as_nanos()).ok()?)?,
        )))
    }

    fn saturating_add(&self, duration: Duration) -> Self {
        Self(T::from_nanos(
            self.0
                .into_nanos()
                .saturating_add(i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)),
        ))
    }

    fn checked_sub(&self, duration: Duration) -> Option<Self> {
        Some(Self(T::from_nanos(
            self.0.into_nanos().checked_sub(i64::try_from(duration.as_nanos()).ok()?)?,
        )))
    }
}

impl<T: TimeInNanos> std::fmt::Display for GenericStackTime<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(time) = *self;
        write!(f, "{:.6}", time.into_nanos() as f64 / 1_000_000_000f64)
    }
}

impl<T: TimeInNanos> InspectableValue for GenericStackTime<T> {
    fn record<I: Inspector>(&self, name: &str, inspector: &mut I) {
        let Self(inner) = self;
        inspector.record_int(name, inner.into_nanos())
    }
}

impl IntoFidl<i64> for StackTime {
    fn into_fidl(self) -> i64 {
        self.into_zx().into_nanos()
    }
}

/// A wrapper around [`AtomicI64`] to implement [`AtomicInstant`].
#[derive(Debug)]
pub(crate) struct AtomicStackTime(AtomicI64);

impl AtomicInstant<StackTime> for AtomicStackTime {
    fn new(instant: StackTime) -> AtomicStackTime {
        AtomicStackTime(AtomicI64::new(instant.0.into_nanos()))
    }

    fn load(&self, ordering: Ordering) -> StackTime {
        StackTime::new(fasync::MonotonicInstant::from_nanos(self.0.load(ordering)))
    }

    fn store(&self, instant: StackTime, ordering: Ordering) {
        self.0.store(instant.0.into_nanos(), ordering);
    }

    fn store_max(&self, instant: StackTime, ordering: Ordering) {
        let _prev = self.0.fetch_max(instant.0.into_nanos(), ordering);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_stack_time() {
        let t1 = StackTime::new(fasync::MonotonicInstant::from_nanos(1));
        let t2 = StackTime::new(fasync::MonotonicInstant::from_nanos(1));
        let t3 = StackTime::new(fasync::MonotonicInstant::from_nanos(1));
        let time = AtomicStackTime::new(t1);
        assert_eq!(time.load(Ordering::Relaxed), t1);
        time.store(t2, Ordering::Relaxed);
        assert_eq!(time.load(Ordering::Relaxed), t2);

        // Verify `store_max`.
        time.store_max(t1, Ordering::Relaxed);
        assert_eq!(time.load(Ordering::Relaxed), t2);
        time.store_max(t3, Ordering::Relaxed);
        assert_eq!(time.load(Ordering::Relaxed), t3);
    }

    #[test]
    fn boot_stack_time_arithmetic() {
        let t1 = BootStackTime::new(fasync::BootInstant::from_nanos(100));
        let t2 = BootStackTime::new(fasync::BootInstant::from_nanos(250));
        assert_eq!(t2.checked_duration_since(t1), Some(Duration::from_nanos(150)));
        assert_eq!(t1.checked_duration_since(t2), None);
        assert_eq!(t1.checked_add(Duration::from_nanos(150)), Some(t2));
        assert_eq!(t2.checked_sub(Duration::from_nanos(150)), Some(t1));

        // Ensure subtraction across INFINITE_PAST does not overflow i64.
        let past = BootStackTime::new(fasync::BootInstant::INFINITE_PAST);
        let max = BootStackTime::new(fasync::BootInstant::INFINITE);
        assert_eq!(max.checked_duration_since(past), Some(Duration::from_nanos(u64::MAX)));
        assert_eq!(past.checked_duration_since(max), None);
        assert_eq!(max.checked_add(Duration::from_nanos(1)), None);
        assert_eq!(max.saturating_add(Duration::from_nanos(1)), max);
    }
}
