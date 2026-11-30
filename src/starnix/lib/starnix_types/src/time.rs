// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use linux_uapi::itimerval;
use starnix_uapi::errors::{Errno, error};
use starnix_uapi::{itimerspec, timespec, timeval};
use static_assertions::const_assert_eq;

const NANOS_PER_MICRO: i64 = 1000;
const MICROS_PER_SECOND: i64 = 1000 * 1000;
pub const NANOS_PER_SECOND: i64 = 1000 * 1000 * 1000;

// Frequence of the "scheduler clock", which is used to report time values in some APIs, e.g. in
// `/proc` and `times()`. The same clock may be referred to as "USER_HZ" or "clock ticks".
// Passed to Linux processes by the loader as `AT_CLKTCK`, which they can get it from libc using
// `sysconf(_SC_CLK_TCK)`. Linux usually uses 100Hz.
pub const SCHEDULER_CLOCK_HZ: i64 = 100;

const_assert_eq!(NANOS_PER_SECOND % SCHEDULER_CLOCK_HZ, 0);
const NANOS_PER_SCHEDULER_TICK: i64 = NANOS_PER_SECOND / SCHEDULER_CLOCK_HZ;

fn timespec_from_nanos(nanos: i64) -> timespec {
    timespec {
        tv_sec: nanos.div_euclid(NANOS_PER_SECOND),
        tv_nsec: nanos.rem_euclid(NANOS_PER_SECOND),
    }
}

fn timeval_from_nanos(nanos: i64) -> timeval {
    let timespec { tv_sec, tv_nsec } = timespec_from_nanos(nanos);
    timeval { tv_sec, tv_usec: tv_nsec / NANOS_PER_MICRO }
}

pub fn timeval_from_time<T: zx::Timeline>(time: zx::Instant<T>) -> timeval {
    timeval_from_nanos(time.into_nanos())
}

pub fn timeval_from_duration<T: zx::Timeline>(duration: zx::Duration<T>) -> timeval {
    timeval_from_nanos(duration.into_nanos())
}

pub fn timespec_from_time<T: zx::Timeline>(time: zx::Instant<T>) -> timespec {
    timespec_from_nanos(time.into_nanos())
}

pub fn timespec_from_duration<T: zx::Timeline>(duration: zx::Duration<T>) -> timespec {
    timespec_from_nanos(duration.into_nanos())
}

pub fn duration_from_timespec<T: zx::Timeline>(ts: timespec) -> Result<zx::Duration<T>, Errno> {
    if ts.tv_nsec >= NANOS_PER_SECOND {
        return error!(EINVAL);
    }
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return error!(EINVAL);
    }
    Ok(zx::Duration::from_seconds(ts.tv_sec) + zx::Duration::from_nanos(ts.tv_nsec))
}

pub fn duration_from_timeval<T: zx::Timeline>(tv: timeval) -> Result<zx::Duration<T>, Errno> {
    if tv.tv_usec < 0 || tv.tv_usec >= MICROS_PER_SECOND {
        return error!(EDOM);
    }
    Ok(zx::Duration::from_seconds(tv.tv_sec) + zx::Duration::from_micros(tv.tv_usec))
}

pub fn duration_from_poll_timeout(timeout_ms: i32) -> Result<zx::MonotonicDuration, Errno> {
    if timeout_ms == -1 {
        return Ok(zx::MonotonicDuration::INFINITE);
    }

    if timeout_ms < 0 {
        return error!(EINVAL);
    }

    Ok(zx::MonotonicDuration::from_millis(timeout_ms.into()))
}

pub fn itimerspec_from_itimerval(tv: itimerval) -> itimerspec {
    itimerspec {
        it_interval: timespec_from_timeval(tv.it_interval),
        it_value: timespec_from_timeval(tv.it_value),
    }
}

pub fn timespec_from_timeval(tv: timeval) -> timespec {
    timespec { tv_sec: tv.tv_sec, tv_nsec: tv.tv_usec * NANOS_PER_MICRO }
}

pub fn time_from_timeval<T: zx::Timeline + Copy>(tv: timeval) -> Result<zx::Instant<T>, Errno> {
    let duration = duration_from_timeval::<T>(tv)?;
    if duration.into_nanos() < 0 { error!(EINVAL) } else { Ok(zx::Instant::ZERO + duration) }
}

/// Returns a `zx::SyntheticInstant` for the given `timespec`, treating the `timespec` as an absolute
/// point in time (i.e., not relative to "now").
pub fn time_from_timespec<T: zx::Timeline>(ts: timespec) -> Result<zx::Instant<T>, Errno> {
    let duration = duration_from_timespec::<T>(ts)?;
    Ok(zx::Instant::ZERO + duration)
}

pub fn timespec_is_zero(ts: timespec) -> bool {
    ts.tv_sec == 0 && ts.tv_nsec == 0
}

pub fn duration_to_scheduler_clock(duration: zx::MonotonicDuration) -> i64 {
    duration.into_nanos() / NANOS_PER_SCHEDULER_TICK
}

#[cfg(test)]
mod test {
    use super::*;

    #[::fuchsia::test]
    fn test_time_from_timespec() {
        let time_spec = timespec { tv_sec: 100, tv_nsec: 100 };
        let time: zx::MonotonicInstant =
            time_from_timespec(time_spec).expect("failed to create time from time spec");
        assert_eq!(time.into_nanos(), 100 * NANOS_PER_SECOND + 100);
    }

    #[::fuchsia::test]
    fn test_invalid_time_from_timespec() {
        let time_spec = timespec { tv_sec: 100, tv_nsec: NANOS_PER_SECOND * 2 };
        assert_eq!(time_from_timespec::<zx::MonotonicTimeline>(time_spec), error!(EINVAL));

        let time_spec = timespec { tv_sec: 1, tv_nsec: -1 };
        assert_eq!(time_from_timespec::<zx::MonotonicTimeline>(time_spec), error!(EINVAL));

        let time_spec = timespec { tv_sec: -1, tv_nsec: 1 };
        assert_eq!(time_from_timespec::<zx::MonotonicTimeline>(time_spec), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn test_time_from_timeval() {
        let tv = timeval { tv_sec: 100, tv_usec: 100 };
        let time: zx::MonotonicInstant =
            time_from_timeval(tv).expect("failed to create time from time spec");
        assert_eq!(time.into_nanos(), 100 * NANOS_PER_SECOND + 100 * NANOS_PER_MICRO);
    }

    #[::fuchsia::test]
    fn test_invalid_time_from_timeval() {
        let tv = timeval { tv_sec: 100, tv_usec: MICROS_PER_SECOND * 2 };
        assert_eq!(time_from_timeval::<zx::MonotonicTimeline>(tv), error!(EDOM));

        let tv = timeval { tv_sec: 1, tv_usec: -1 };
        assert_eq!(time_from_timeval::<zx::MonotonicTimeline>(tv), error!(EDOM));

        let tv = timeval { tv_sec: -1, tv_usec: 1 };
        assert_eq!(time_from_timeval::<zx::MonotonicTimeline>(tv), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn test_timespec_from_time_and_duration() {
        let cases = [
            (0, (0, 0)),
            (100 * NANOS_PER_SECOND + 123, (100, 123)),
            (-1, (-1, NANOS_PER_SECOND - 1)),
            (-500_000_000, (-1, 500_000_000)),
            (-NANOS_PER_SECOND, (-1, 0)),
            (-10 * NANOS_PER_SECOND + 500_000_000, (-10, 500_000_000)),
            (i64::MIN, (-9_223_372_037, 145_224_192)),
            (i64::MAX, (9_223_372_036, 854_775_807)),
        ];

        for (nanos, expected) in cases {
            let ts = timespec_from_time(zx::MonotonicInstant::from_nanos(nanos));
            assert_eq!((ts.tv_sec, ts.tv_nsec), expected, "timespec_from_time({nanos})");

            let ts = timespec_from_duration(zx::MonotonicDuration::from_nanos(nanos));
            assert_eq!((ts.tv_sec, ts.tv_nsec), expected, "timespec_from_duration({nanos})");
        }
    }

    #[::fuchsia::test]
    fn test_timeval_from_time_and_duration() {
        let cases = [
            (0, (0, 0)),
            (100 * NANOS_PER_SECOND + 1234, (100, 1)),
            (-1, (-1, MICROS_PER_SECOND - 1)),
            (-500, (-1, MICROS_PER_SECOND - 1)),
            (-999, (-1, MICROS_PER_SECOND - 1)),
            (-1000, (-1, MICROS_PER_SECOND - 1)),
            (-1001, (-1, MICROS_PER_SECOND - 2)),
            (-500_000_000, (-1, 500_000)),
            (-NANOS_PER_SECOND, (-1, 0)),
            (-10 * NANOS_PER_SECOND + 500_000_000, (-10, 500_000)),
            (i64::MIN, (-9_223_372_037, 145_224)),
            (i64::MAX, (9_223_372_036, 854_775)),
        ];

        for (nanos, expected) in cases {
            let tv = timeval_from_time(zx::MonotonicInstant::from_nanos(nanos));
            assert_eq!((tv.tv_sec, tv.tv_usec), expected, "timeval_from_time({nanos})");

            let duration = zx::MonotonicDuration::from_nanos(nanos);
            let tv = timeval_from_duration(duration);
            assert_eq!((tv.tv_sec, tv.tv_usec), expected, "timeval_from_duration({nanos})");
            if nanos % NANOS_PER_MICRO == 0 {
                assert_eq!(duration_from_timeval(tv), Ok(duration), "round-trip({nanos})");
            }
        }
    }
}
