// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Dynamic Right Sizing (DRS) for TCP buffers.
//!
//! Automatically scales TCP buffers up to match the connection's
//! Bandwidth-Delay Product (BDP) within the bounds configured by
//! [`TcpSettings`](crate::internal::settings::TcpSettings).
//!
//! DRS is grow-only: buffers grow when throughput demands it, and memory
//! reclamation for idle connections is expected to be handled by bindings
//! (for example, via idle deallocation). Explicitly configuring `SO_SNDBUF`
//! disables send-side DRS on the socket.

use core::num::NonZeroUsize;
use core::time::Duration;

use derivative::Derivative;
use netstack3_base::{BufferSizeSettings, Instant, WindowSize};

use crate::internal::buffer::Buffer;

/// Minimum DRS evaluation interval.
///
/// Prevents resize thrashing on sub-millisecond links (such as loopback, where
/// millisecond-granularity TCP timestamps can report a 0ms SRTT) and avoids
/// spurious resizes when zero simulated time has elapsed.
const MIN_DRS_INTERVAL: Duration = Duration::from_millis(1);

/// Fractional threshold (denominator for 10%, i.e. `RESIZE_THRESH = 0.1`) by
/// which the desired buffer size must exceed the current buffer size before a
/// resize is issued.
const RESIZE_THRESH_DIVISOR: usize = 10;

/// Cushion denominator for send buffer sizing (`SNDBUF_CUSHION = 1.25 = 1 + 1/4`).
const SNDBUF_CUSHION_DIVISOR: usize = 4;

/// Computes the new buffer size for a grow-only DRS update.
///
/// Returns `Some(new_size)` if `desired` exceeds `old_size` by at least the
/// 10% resize threshold (`RESIZE_THRESH = 0.1`) and clamping to `settings`
/// yields a size strictly larger than `old_size`.
fn compute_grown_size(
    old_size: usize,
    desired: usize,
    settings: &BufferSizeSettings<NonZeroUsize>,
) -> Option<usize> {
    let min_size = settings.min().get();
    let max_size = settings.max().get();
    let clamped = desired.clamp(min_size, max_size);
    if clamped <= old_size {
        return None;
    }
    let threshold = old_size.saturating_add(old_size / RESIZE_THRESH_DIVISOR);
    (desired >= threshold).then_some(clamped)
}

/// Per-connection Dynamic Right Sizing state for the TCP send buffer.
#[derive(Derivative)]
#[derivative(Debug, Default(bound = ""))]
#[cfg_attr(test, derivative(PartialEq, Eq))]
pub(crate) struct SendDrs<I> {
    /// Timestamp of the last send buffer resize, if any.
    last_resize: Option<I>,
}

impl<I: Instant> SendDrs<I> {
    /// Evaluates send buffer DRS on an incoming ACK and resizes `buffer` if
    /// needed.
    ///
    /// Returns `true` if the send buffer was resized.
    pub(crate) fn maybe_resize<S: Buffer>(
        &mut self,
        now: I,
        rtt: Duration,
        cwnd: u32,
        snd_wnd: WindowSize,
        buffer: &mut S,
        settings: &BufferSizeSettings<NonZeroUsize>,
    ) -> bool {
        let pacing_interval = rtt.max(MIN_DRS_INTERVAL);
        if let Some(last_resize) = self.last_resize {
            if now.saturating_duration_since(last_resize) < pacing_interval {
                return false;
            }
        }

        // desired = SNDBUF_CUSHION (1.25) * min(2 * cwnd, snd_wnd).
        // Capping by `snd_wnd` avoids wasting memory for receivers with small
        // advertised windows, while the 1.25x cushion keeps pre-queued bytes
        // ready to transmit while waiting for the application to refill the
        // send buffer (in addition to any staging buffer held by bindings).
        let double_cwnd = usize::try_from(cwnd).unwrap_or(usize::MAX).saturating_mul(2);
        let base = double_cwnd.min(usize::from(snd_wnd));
        let desired = base.saturating_add(base / SNDBUF_CUSHION_DIVISOR);

        let old_size = buffer.target_capacity();
        if let Some(new_size) = compute_grown_size(old_size, desired, settings) {
            buffer.request_capacity(new_size);
            self.last_resize = Some(now);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use netstack3_base::testutil::FakeInstant;
    use test_case::test_case;

    use crate::testutil::RingBuffer;

    fn test_settings(min: usize, default: usize, max: usize) -> BufferSizeSettings<NonZeroUsize> {
        BufferSizeSettings::new(
            NonZeroUsize::new(min).unwrap(),
            NonZeroUsize::new(default).unwrap(),
            NonZeroUsize::new(max).unwrap(),
        )
        .unwrap()
    }

    #[test_case(65536, 32768 => None; "smaller_than_old")]
    #[test_case(65536, 65536 => None; "equal_to_old")]
    #[test_case(65536, 72088 => None; "below_threshold")]
    #[test_case(65536, 72089 => Some(72089); "at_threshold")]
    #[test_case(65536, 200_000 => Some(200_000); "above_threshold")]
    #[test_case((4 << 20) - 100_000, 4 << 20 => None; "near_max_below_threshold")]
    #[test_case((4 << 20) - 100_000, 5 << 20 => Some(4 << 20); "near_max_clamped")]
    #[test_case(4 << 20, 8 << 20 => None; "already_at_max")]
    fn compute_grown_size_threshold_and_bounds(old_size: usize, desired: usize) -> Option<usize> {
        let settings = test_settings(1024, 65536, 4 << 20);
        compute_grown_size(old_size, desired, &settings)
    }

    #[test_case(
        65536, None, 100_000, 500_000 => (true, 250_000);
        "first_resize_unpaced"
    )]
    #[test_case(
        250_000, Some(Duration::from_millis(50)), 400_000, 1_000_000 => (false, 250_000);
        "paced_within_rtt"
    )]
    #[test_case(
        250_000, Some(Duration::from_millis(100)), 500_000, 300_000 => (true, 375_000);
        "bounded_by_snd_wnd_at_rtt"
    )]
    #[test_case(
        375_000, Some(Duration::from_millis(100)), 20_000, 40_000 => (false, 375_000);
        "grow_only_cwnd_drop"
    )]
    fn send_drs_formula_pacing_and_grow_only(
        initial_cap: usize,
        elapsed_since_last_resize: Option<Duration>,
        cwnd: u32,
        snd_wnd: usize,
    ) -> (bool, usize) {
        let settings = test_settings(4096, 65536, 4 << 20);
        let rtt = Duration::from_millis(100);
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let (mut drs, now) = match elapsed_since_last_resize {
            None => (SendDrs::default(), t0),
            Some(elapsed) => (SendDrs { last_resize: Some(t0) }, t0 + elapsed),
        };
        let mut buf = RingBuffer::new(initial_cap);
        let resized = drs.maybe_resize(
            now,
            rtt,
            cwnd,
            WindowSize::new(snd_wnd).unwrap(),
            &mut buf,
            &settings,
        );
        (resized, buf.target_capacity())
    }

    #[test]
    fn send_drs_noop_does_not_reset_pacing() {
        let settings = test_settings(4096, 65536, 4 << 20);
        let rtt = Duration::from_millis(100);
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut drs = SendDrs { last_resize: Some(t0) };
        let mut buf = RingBuffer::new(375_000);

        // No-op evaluation after 1 RTT must not advance `last_resize`.
        let t1 = t0 + rtt;
        assert!(!drs.maybe_resize(
            t1,
            rtt,
            20_000,
            WindowSize::new(40_000).unwrap(),
            &mut buf,
            &settings,
        ));
        assert!(drs.maybe_resize(
            t1 + Duration::from_millis(1),
            rtt,
            400_000,
            WindowSize::new(800_000).unwrap(),
            &mut buf,
            &settings,
        ));
        assert_eq!(buf.target_capacity(), 1_000_000);
    }
}
