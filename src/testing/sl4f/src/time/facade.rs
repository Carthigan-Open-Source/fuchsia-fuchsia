// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use fidl_fuchsia_time as ftime;
use std::time::SystemTime;

const NANOS_IN_MILLIS: u64 = 1000000;

/// Facade providing access to system time.
#[derive(Debug)]
pub struct TimeFacade {}

impl TimeFacade {
    pub fn new() -> Self {
        TimeFacade {}
    }

    /// Returns the system's reported UTC time in millis since the Unix epoch retrieved
    /// through standard language libraries.
    pub fn system_time_millis() -> Result<u64, Error> {
        let time_millis = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_millis();
        // Zircon stores time as 64 bits so truncating from u128 should not fail.
        Ok(time_millis.try_into()?)
    }

    /// Returns the system's reported UTC time in millis since the Unix epoch, retrieved by
    /// explicitly using the clock handle provided to the runtime.
    pub fn userspace_time_millis() -> Result<u64, Error> {
        let clock = fuchsia_runtime::duplicate_utc_clock_handle(zx::Rights::READ)?;
        Ok(clock.read()?.into_nanos() as u64 / NANOS_IN_MILLIS)
    }

    /// Returns true iff system time has reached at least logging quality
    /// (initialized from a valid RTC or synchronized with an external source).
    pub async fn is_synchronized() -> Result<bool, Error> {
        let clock = fuchsia_runtime::duplicate_utc_clock_handle(zx::Rights::WAIT)?;
        Self::is_clock_synchronized(&clock)
    }

    fn is_clock_synchronized(clock: &fuchsia_runtime::UtcClock) -> Result<bool, Error> {
        let signal = zx::Signals::from_bits(ftime::SIGNAL_UTC_CLOCK_LOGGING_QUALITY)
            .expect("SIGNAL_UTC_CLOCK_LOGGING_QUALITY is a valid signal bit");
        match clock.wait_one(signal, zx::MonotonicInstant::ZERO).to_result() {
            Ok(_) => Ok(true),
            Err(zx::Status::TIMED_OUT) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_clock_synchronized_unstarted_returns_false() {
        let clock = fuchsia_runtime::UtcClock::create(zx::ClockOpts::empty(), None).unwrap();
        assert!(!TimeFacade::is_clock_synchronized(&clock).unwrap());
    }

    #[test]
    fn is_clock_synchronized_backstop_only_returns_false() {
        let clock = fuchsia_runtime::UtcClock::create(zx::ClockOpts::empty(), None).unwrap();
        clock
            .update(
                fuchsia_runtime::UtcClockUpdate::builder()
                    .approximate_value(fuchsia_runtime::UtcInstant::from_nanos(1_000)),
            )
            .unwrap();
        assert_eq!(
            clock.wait_one(zx::Signals::CLOCK_STARTED, zx::MonotonicInstant::ZERO).to_result(),
            Ok(zx::Signals::CLOCK_STARTED)
        );
        assert!(!TimeFacade::is_clock_synchronized(&clock).unwrap());
    }

    #[test]
    fn is_clock_synchronized_logging_quality_returns_true() {
        let clock = fuchsia_runtime::UtcClock::create(zx::ClockOpts::empty(), None).unwrap();
        clock
            .update(
                fuchsia_runtime::UtcClockUpdate::builder()
                    .approximate_value(fuchsia_runtime::UtcInstant::from_nanos(1_000)),
            )
            .unwrap();
        let logging_quality = zx::Signals::from_bits(ftime::SIGNAL_UTC_CLOCK_LOGGING_QUALITY)
            .expect("SIGNAL_UTC_CLOCK_LOGGING_QUALITY is a valid signal bit");
        clock.signal(zx::Signals::NONE, logging_quality).unwrap();
        assert!(TimeFacade::is_clock_synchronized(&clock).unwrap());
    }
}
