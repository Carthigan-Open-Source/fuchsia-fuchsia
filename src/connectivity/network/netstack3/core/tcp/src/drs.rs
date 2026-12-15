// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Dynamic Right Sizing (DRS) for TCP send and receive buffers.
//!
//! Based on the [TCP Dynamic Right-Sizing] algorithm, automatically scales TCP
//! send and receive buffers up to match the connection's Bandwidth-Delay
//! Product (BDP) within the bounds configured by
//! [`TcpSettings`](crate::internal::settings::TcpSettings).
//!
//! Both send and receive DRS are grow-only: buffers grow when throughput
//! demands it, and memory reclamation for idle connections is expected to be
//! handled by bindings (for example, via idle deallocation). Explicitly
//! configuring `SO_SNDBUF` or `SO_RCVBUF` disables DRS for that direction on
//! the socket.
//!
//! [TCP Dynamic Right-Sizing]: https://www.osti.gov/servlets/purl/975768

use core::num::NonZeroUsize;
use core::time::Duration;

use derivative::Derivative;
use netstack3_base::{BufferSizeSettings, Instant, SeqNum, WindowScale, WindowSize};

use crate::internal::buffer::{Buffer, BufferLimits};
use crate::internal::rtt::RecvRttEstimator;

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

/// Multiplier applied to `cwnd` when sizing the send buffer (`2 * cwnd`).
///
/// Provides headroom for both the current in-flight window and the next window
/// of data during slow start.
const SNDBUF_CWND_MULTIPLIER: usize = 2;

/// Cushion denominator for send buffer sizing (`SNDBUF_CUSHION = 1.25 = 1 + 1/4`).
const SNDBUF_CUSHION_DIVISOR: usize = 4;

/// Multiplier applied to the estimated receive read window (`4 * read_window`).
///
/// Accounts for 2x SACK headroom and 2x cwnd growth per RTT during slow start.
const RCVBUF_READ_WINDOW_MULTIPLIER: usize = 4;

/// Cushion denominator applied on top of `max_wire_window` when clamping the
/// desired receive buffer size (`RCVBUF_CUSHION = 1.25 = 1 + 1/4`).
///
/// In the normal (non-wire-clamped) case, [`RCVBUF_READ_WINDOW_MULTIPLIER`]
/// already provides generous headroom, so the cushion is applied only to the
/// wire-window ceiling. Allowing the receive buffer to exceed `max_wire_window`
/// by 25% gives the receiving application a cushion to lag slightly behind
/// without reducing the advertised wire window.
const RCVBUF_CUSHION_DIVISOR: usize = 4;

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

        // desired = SNDBUF_CUSHION (1.25) * min(SNDBUF_CWND_MULTIPLIER * cwnd, snd_wnd).
        // Capping by `snd_wnd` avoids wasting memory for receivers with small
        // advertised windows, while the 1.25x cushion keeps pre-queued bytes
        // ready to transmit while waiting for the application to refill the
        // send buffer (in addition to any staging buffer held by bindings).
        let scaled_cwnd =
            usize::try_from(cwnd).unwrap_or(usize::MAX).saturating_mul(SNDBUF_CWND_MULTIPLIER);
        let base = scaled_cwnd.min(usize::from(snd_wnd));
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

/// Active read-window measurement tracking bytes consumed by the application
/// over one RTT.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(test, derive(PartialEq, Eq))]
struct ReadWindowMeasurement<I> {
    start_time: I,
    start_rcv_nxt: SeqNum,
    start_occupied_len: usize,
}

/// Per-connection Dynamic Right Sizing state for the TCP receive buffer.
#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(crate) struct RecvDrs<I> {
    /// Receive-side RTT estimator used as a fallback when no fresh sender-side
    /// SRTT is available.
    rtt_estimator: RecvRttEstimator<I>,
    /// Active per-RTT read-window measurement, initialized on the first data
    /// segment.
    read_window: Option<ReadWindowMeasurement<I>>,
}

impl<I> Default for RecvDrs<I> {
    fn default() -> Self {
        Self { rtt_estimator: RecvRttEstimator::default(), read_window: None }
    }
}

impl<I> RecvDrs<I> {
    /// Creates a new [`RecvDrs`], optionally seeded with an initial RTT
    /// measurement from the TCP handshake.
    ///
    /// `initial_rtt` is `None` when no valid handshake RTT sample was obtained
    /// (for example, after a SYN/SYN-ACK retransmission without timestamps per
    /// Karn's algorithm).
    pub(crate) fn new(now: I, initial_rtt: Option<Duration>) -> Self {
        Self { rtt_estimator: RecvRttEstimator::new(now, initial_rtt), read_window: None }
    }
}

impl<I: Instant> RecvDrs<I> {
    /// Evaluates the application read window over one RTT and grows `buffer`
    /// if needed. Returns `true` if `buffer` was resized.
    fn maybe_grow_from_read_window<R: Buffer>(
        &mut self,
        now: I,
        rcv_nxt: SeqNum,
        max_wire_window: usize,
        buffer: &mut R,
        fresh_sender_srtt: Option<Duration>,
        settings: &BufferSizeSettings<NonZeroUsize>,
    ) -> bool {
        let Some(ReadWindowMeasurement { start_time, start_rcv_nxt, start_occupied_len }) =
            self.read_window
        else {
            let BufferLimits { capacity: _, len: start_occupied_len } = buffer.limits();
            self.read_window = Some(ReadWindowMeasurement {
                start_time: now,
                start_rcv_nxt: rcv_nxt,
                start_occupied_len,
            });
            return false;
        };

        let Some(rtt) = fresh_sender_srtt.or_else(|| self.rtt_estimator.min_rtt()) else {
            return false;
        };
        let pacing_interval = rtt.max(MIN_DRS_INTERVAL);
        let elapsed = now.saturating_duration_since(start_time);
        if elapsed < pacing_interval {
            return false;
        }

        let BufferLimits { capacity: _, len: curr_occupied_len } = buffer.limits();
        let received = usize::try_from(rcv_nxt - start_rcv_nxt).unwrap_or(0);
        let read_window =
            start_occupied_len.saturating_add(received).saturating_sub(curr_occupied_len);
        // Normalize to a single RTT (handles `elapsed > pacing_interval`
        // during an idle gap or zero-window stall, and reduces to
        // `read_window` when `elapsed == pacing_interval`).
        // `elapsed >= pacing_interval >= MIN_DRS_INTERVAL > 0`, so dividing by
        // `elapsed.as_nanos()` cannot divide by zero.
        let read_per_rtt = usize::try_from(
            u128::try_from(read_window)
                .unwrap_or(u128::MAX)
                .saturating_mul(pacing_interval.as_nanos())
                / elapsed.as_nanos(),
        )
        .unwrap_or(usize::MAX);
        let max_wire_window_with_cushion =
            max_wire_window.saturating_add(max_wire_window / RCVBUF_CUSHION_DIVISOR);
        let desired = read_per_rtt
            .saturating_mul(RCVBUF_READ_WINDOW_MULTIPLIER)
            .min(max_wire_window_with_cushion);
        let old_size = buffer.target_capacity();
        let resized = if let Some(new_size) = compute_grown_size(old_size, desired, settings) {
            buffer.request_capacity(new_size);
            true
        } else {
            false
        };
        self.read_window = Some(ReadWindowMeasurement {
            start_time: now,
            start_rcv_nxt: rcv_nxt,
            start_occupied_len: curr_occupied_len,
        });
        resized
    }

    /// Processes an incoming data segment for receive-side RTT estimation and
    /// receive buffer DRS.
    ///
    /// Must be called after the incoming segment's bytes have been written to
    /// `buffer` and marked readable, and before constructing the outgoing ACK
    /// so that any buffer growth is reflected immediately in the advertised
    /// window.
    ///
    /// Returns `true` if the receive buffer was resized.
    pub(crate) fn on_data_received<R: Buffer>(
        &mut self,
        now: I,
        rcv_nxt: SeqNum,
        rcv_nxt_advanced: bool,
        wnd_scale: WindowScale,
        buffer: &mut R,
        fresh_sender_srtt: Option<Duration>,
        ts_rtt_sample: Option<Duration>,
        settings: &BufferSizeSettings<NonZeroUsize>,
    ) -> bool {
        // Always update the receive-side RTT estimator (even when a fresh
        // sender-side SRTT is available) so that the fallback stays warm.
        self.rtt_estimator.record_samples(now, rcv_nxt, ts_rtt_sample);

        // Largest window representable on the wire for the negotiated RFC 7323
        // window scale.
        let max_wire_window = usize::from(u16::MAX) << wnd_scale.get();

        // Measure the application read window over one RTT and grow the
        // receive buffer if needed.
        let resized = self.maybe_grow_from_read_window(
            now,
            rcv_nxt,
            max_wire_window,
            buffer,
            fresh_sender_srtt,
            settings,
        );

        // Start a new receive-side RTT measurement window if none is active
        // and `RCV.NXT` advanced. Cap the measurement window at
        // `max_wire_window` (without the application cushion) because the peer
        // can never have more than `max_wire_window` bytes in flight in one
        // RTT.
        if rcv_nxt_advanced {
            self.rtt_estimator.maybe_start_window_measurement(now, rcv_nxt, || {
                WindowSize::new(buffer.target_capacity().min(max_wire_window))
                    .unwrap_or(WindowSize::MAX)
            });
        }

        resized
    }

    /// Returns the minimum receive-side RTT observed so far, if any.
    #[cfg(test)]
    pub(crate) fn min_rtt(&self) -> Option<Duration> {
        self.rtt_estimator.min_rtt()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloc::vec;

    use netstack3_base::testutil::FakeInstant;
    use test_case::test_case;

    use crate::internal::buffer::ReceiveBuffer as _;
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

    const TEST_WND_SCALE: WindowScale = WindowScale::new(7).unwrap();

    #[test]
    fn recv_drs_rtt_estimation_and_growth() {
        let settings = test_settings(4096, 65536, 4 << 20);
        let rtt = Duration::from_millis(100);
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut drs = RecvDrs::default();
        let mut buf = RingBuffer::new(65536);
        let mut rcv_nxt = SeqNum::new(1000);

        // First burst of 65536 bytes arrives at t0 across multiple segments.
        // App drains each segment immediately.
        let seg = vec![0u8; 16384];
        for _ in 0..4 {
            assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
            buf.make_readable(seg.len(), false);
            rcv_nxt = rcv_nxt + seg.len();
            assert!(!drs.on_data_received(
                t0,
                rcv_nxt,
                true,
                TEST_WND_SCALE,
                &mut buf,
                None,
                None,
                &settings,
            ));
            assert_eq!(buf.read_with(|slices| slices.iter().map(|s| s.len()).sum()), seg.len());
        }
        // In-flight burst at t0 must NOT produce a 0ms RTT sample.
        assert_eq!(drs.min_rtt(), None);
        assert_eq!(buf.target_capacity(), 65536);

        // Next RTT (t0 + 100ms): first segment of the next flight arrives,
        // crossing target_seq = (1000 + 16384) + 65536.
        let t1 = t0 + rtt;
        assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
        buf.make_readable(seg.len(), false);
        rcv_nxt = rcv_nxt + seg.len();
        assert!(drs.on_data_received(
            t1,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            None,
            None,
            &settings,
        ));
        assert_eq!(drs.min_rtt(), Some(rtt));
        // Read window = start_occupied(16384) + received(65536) - curr_occupied(16384) = 65536.
        // Desired = 4 * 65536 = 262144.
        assert_eq!(buf.target_capacity(), 262_144);
    }

    #[test]
    fn recv_drs_backpressure_when_app_does_not_read() {
        let settings = test_settings(4096, 65536, 4 << 20);
        let rtt = Duration::from_millis(100);
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut drs = RecvDrs::default();
        let mut buf = RingBuffer::new(65536);
        let mut rcv_nxt = SeqNum::new(1000);

        // Receive 32 KiB at t0, app does NOT read any bytes.
        let chunk = vec![0u8; 32768];
        assert_eq!(buf.write_at(0, &&chunk[..]), chunk.len());
        buf.make_readable(chunk.len(), false);
        rcv_nxt = rcv_nxt + chunk.len();
        assert!(!drs.on_data_received(
            t0,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            Some(rtt),
            None,
            &settings,
        ));

        // Receive another 32 KiB at t0 + rtt, app STILL does not read.
        // read_window = 32768 + 32768 - 65536 = 0 => must not grow!
        assert_eq!(buf.write_at(0, &&chunk[..]), chunk.len());
        buf.make_readable(chunk.len(), false);
        rcv_nxt = rcv_nxt + chunk.len();
        assert!(!drs.on_data_received(
            t0 + rtt,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            Some(rtt),
            None,
            &settings,
        ));
        assert_eq!(buf.target_capacity(), 65536);
    }

    #[test]
    fn recv_drs_prefers_fresh_sender_srtt_over_min_rtt() {
        let settings = test_settings(4096, 65536, 4 << 20);
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut drs = RecvDrs::default();
        let mut buf = RingBuffer::new(65536);
        let mut rcv_nxt = SeqNum::new(1000);

        // Establish a receive-side min_rtt of 200ms while a fresh sender SRTT
        // of 100ms is provided.
        let seg = vec![0u8; 32768];
        assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
        buf.make_readable(seg.len(), false);
        rcv_nxt = rcv_nxt + seg.len();
        assert!(!drs.on_data_received(
            t0,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            Some(Duration::from_millis(100)),
            None,
            &settings,
        ));
        assert_eq!(buf.read_with(|slices| slices.iter().map(|s| s.len()).sum()), seg.len());

        // At t0 + 100ms, receive 32 KiB -> read_window = 32 KiB -> desired = 128 KiB.
        // Should resize at 100ms using fresh sender SRTT even though min_rtt is
        // not yet populated.
        let t1 = t0 + Duration::from_millis(100);
        assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
        buf.make_readable(seg.len(), false);
        rcv_nxt = rcv_nxt + seg.len();
        assert!(drs.on_data_received(
            t1,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            Some(Duration::from_millis(100)),
            None,
            &settings,
        ));
        assert_eq!(buf.target_capacity(), 131_072);
        assert_eq!(buf.read_with(|slices| slices.iter().map(|s| s.len()).sum()), seg.len());

        // At t0 + 200ms, crossing the initial target_seq populates min_rtt = 200ms
        // even while fresh sender SRTT is still provided.
        let t2 = t0 + Duration::from_millis(200);
        assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
        buf.make_readable(seg.len(), false);
        rcv_nxt = rcv_nxt + seg.len();
        let _: bool = drs.on_data_received(
            t2,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            Some(Duration::from_millis(100)),
            None,
            &settings,
        );
        assert_eq!(drs.min_rtt(), Some(Duration::from_millis(200)));

        // Once sender SRTT goes stale (`None`), RecvDrs falls back to `min_rtt`
        // (200ms) and continues growing the buffer.
        assert_eq!(buf.read_with(|slices| slices.iter().map(|s| s.len()).sum()), seg.len());
        // Before 200ms elapses, no resize.
        let t3_early = t2 + Duration::from_millis(100);
        let big = vec![0u8; 65536];
        assert_eq!(buf.write_at(0, &&big[..]), big.len());
        buf.make_readable(big.len(), false);
        rcv_nxt = rcv_nxt + big.len();
        assert!(!drs.on_data_received(
            t3_early,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            None,
            None,
            &settings,
        ));
        assert_eq!(buf.read_with(|slices| slices.iter().map(|s| s.len()).sum()), big.len());

        // At t2 + 200ms (`min_rtt`), RecvDrs triggers and grows based on the
        // 64 KiB + 32 KiB = 96 KiB read window => 4 * 96 KiB = 384 KiB.
        let t3 = t2 + Duration::from_millis(200);
        assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
        buf.make_readable(seg.len(), false);
        rcv_nxt = rcv_nxt + seg.len();
        assert!(drs.on_data_received(
            t3,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            None,
            None,
            &settings,
        ));
        assert_eq!(buf.target_capacity(), 4 * (32768 + 65536));
    }

    #[test]
    fn recv_drs_normalizes_read_window_over_long_elapsed_gap() {
        let settings = test_settings(4096, 65536, 4 << 20);
        let rtt = Duration::from_millis(100);
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut drs = RecvDrs::new(t0, Some(rtt));
        let mut buf = RingBuffer::new(65536);
        let mut rcv_nxt = SeqNum::new(1000);

        // Fill 64 KiB at t0.
        let full = vec![0u8; 65536];
        assert_eq!(buf.write_at(0, &&full[..]), full.len());
        buf.make_readable(full.len(), false);
        rcv_nxt = rcv_nxt + full.len();
        assert!(!drs.on_data_received(
            t0,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            None,
            None,
            &settings,
        ));

        // Slow reader drains 32 KiB over 8 RTTs (4 KiB per RTT), then a new
        // segment arrives at t0 + 800ms. Without normalization, 4 * 32 KiB =
        // 128 KiB would spuriously double the buffer; normalized rate is
        // 32 KiB * 100ms / 800ms = 4 KiB => desired = 16 KiB => no growth.
        assert_eq!(buf.read_with(|_| 32768), 32768);
        let chunk = vec![0u8; 4096];
        assert_eq!(buf.write_at(0, &&chunk[..]), chunk.len());
        buf.make_readable(chunk.len(), false);
        rcv_nxt = rcv_nxt + chunk.len();
        assert!(!drs.on_data_received(
            t0 + rtt * 8,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            None,
            Some(rtt),
            &settings,
        ));
        assert_eq!(buf.target_capacity(), 65536);
    }

    #[test]
    fn recv_drs_uses_timestamp_rtt_sample() {
        let settings = test_settings(4096, 65536, 4 << 20);
        let rtt = Duration::from_millis(80);
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut drs = RecvDrs::default();
        let mut buf = RingBuffer::new(65536);
        let mut rcv_nxt = SeqNum::new(1000);

        let seg = vec![0u8; 32768];
        assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
        buf.make_readable(seg.len(), false);
        rcv_nxt = rcv_nxt + seg.len();
        assert!(!drs.on_data_received(
            t0,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            None,
            Some(rtt),
            &settings,
        ));
        assert_eq!(drs.min_rtt(), Some(rtt));
        assert_eq!(buf.read_with(|slices| slices.iter().map(|s| s.len()).sum()), seg.len());

        // After 1 timestamp-measured RTT, fast reader triggers growth even
        // without fresh sender SRTT or completing a full window sequence span.
        assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
        buf.make_readable(seg.len(), false);
        rcv_nxt = rcv_nxt + seg.len();
        assert!(drs.on_data_received(
            t0 + rtt,
            rcv_nxt,
            true,
            TEST_WND_SCALE,
            &mut buf,
            None,
            Some(rtt),
            &settings,
        ));
        assert_eq!(buf.target_capacity(), 4 * 32768);
    }

    #[test]
    fn recv_drs_clamps_to_wire_advertisable_window_with_cushion() {
        let settings = test_settings(4096, 32768, 4 << 20);
        let rtt = Duration::from_millis(50);
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut drs = RecvDrs::default();
        let mut buf = RingBuffer::new(32768);
        let mut rcv_nxt = SeqNum::new(1000);

        // With `WindowScale::ZERO`, the maximum wire-advertisable window is
        // `u16::MAX` (65,535 bytes), even though `settings.max()` is 4 MiB.
        let seg = vec![0u8; 32768];
        assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
        buf.make_readable(seg.len(), false);
        rcv_nxt = rcv_nxt + seg.len();
        assert!(!drs.on_data_received(
            t0,
            rcv_nxt,
            true,
            WindowScale::ZERO,
            &mut buf,
            None,
            Some(rtt),
            &settings,
        ));
        assert_eq!(buf.read_with(|slices| slices.iter().map(|s| s.len()).sum()), seg.len());

        // 4 * 32768 = 131072, but must be clamped to `u16::MAX` plus the 25%
        // application cushion.
        assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
        buf.make_readable(seg.len(), false);
        rcv_nxt = rcv_nxt + seg.len();
        assert!(drs.on_data_received(
            t0 + rtt,
            rcv_nxt,
            true,
            WindowScale::ZERO,
            &mut buf,
            None,
            Some(rtt),
            &settings,
        ));
        let max_wire_window = usize::from(u16::MAX);
        assert_eq!(
            buf.target_capacity(),
            max_wire_window + max_wire_window / RCVBUF_CUSHION_DIVISOR
        );
    }

    // Regression test for receive-side DRS runaway without TCP timestamps:
    // once the receive buffer exceeds BDP (DRS may grow it up to 4 * BDP;
    // the initial buffer may also start above BDP), window progression takes
    // `rcvbuf / bandwidth > RTT`. After `MIN_RTT_LIFETIME` (10s), those
    // inflated window samples must not overwrite `min_rtt` and ratchet the
    // buffer up to `settings.max()`.
    #[test_case(512 * 1024, 4 * 480 * 1024; "grows_to_4x_bdp_and_stabilizes")]
    #[test_case(2 << 20, 2 << 20; "initial_buffer_above_4x_bdp_stays_stable")]
    fn recv_drs_no_runaway_past_min_rtt_lifetime_without_timestamps(
        initial_cap: usize,
        expected_cap: usize,
    ) {
        let settings = test_settings(4096, initial_cap, 8 << 20);
        let rtt = Duration::from_millis(150);
        let tick = Duration::from_millis(10);
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut drs = RecvDrs::new(t0, Some(rtt));
        let mut buf = RingBuffer::new(initial_cap);
        let mut rcv_nxt = SeqNum::new(1000);

        // Steady 32 KiB every 10ms = 480 KiB per 150ms RTT (BDP = 480 KiB,
        // 4 * BDP = 1920 KiB). Run for 30s (3 * MIN_RTT_LIFETIME) with no
        // timestamp samples and no fresh sender SRTT.
        let seg = vec![0u8; 32 * 1024];
        for step in 0..=3000u32 {
            let now = t0 + tick * step;
            assert_eq!(buf.write_at(0, &&seg[..]), seg.len());
            buf.make_readable(seg.len(), false);
            rcv_nxt = rcv_nxt + seg.len();
            let _: bool = drs.on_data_received(
                now,
                rcv_nxt,
                true,
                TEST_WND_SCALE,
                &mut buf,
                None,
                None,
                &settings,
            );
            assert_eq!(buf.read_with(|slices| slices.iter().map(|s| s.len()).sum()), seg.len());
        }

        assert_eq!(drs.min_rtt(), Some(rtt));
        assert_eq!(buf.target_capacity(), expected_cap);
    }
}
