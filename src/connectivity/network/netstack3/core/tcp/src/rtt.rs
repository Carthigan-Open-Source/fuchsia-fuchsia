// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! TCP RTT estimation per
//!   * [RFC 6298](https://tools.ietf.org/html/rfc6298),
//!   * [RFC 7323, Section 4](https://tools.ietf.org/html/rfc7323#section-4), and
//!   * receive-side RTT estimation for TCP Dynamic Right Sizing.
use core::num::NonZeroU32;
use core::ops::Range;
use core::time::Duration;

use netstack3_base::{EffectiveMss, Instant, RxTimestampOption, SeqNum, WindowSize};

use crate::internal::timestamp::{TimestampOptionState, TimestampValueState};

const ONE: NonZeroU32 = NonZeroU32::new(1).unwrap();

/// Number of RTTs after the most recent sender-side RTT sample during which
/// the SRTT estimate is considered fresh for receive-side DRS.
const SRTT_FRESHNESS_RTTS: u32 = 8;

/// Minimum freshness window for sender-side SRTT when SRTT is sub-millisecond
/// (for example on loopback with millisecond-granularity TCP timestamps).
const MIN_SRTT_FRESHNESS: Duration = Duration::from_millis(SRTT_FRESHNESS_RTTS as u64);

/// Maximum age of a receive-side `min_rtt` sample before a larger timestamp RTT
/// sample is allowed to replace it.
///
/// Prevents a stale all-time minimum (for example from a prior lower-latency
/// path or same-millisecond timestamp truncation) from permanently throttling
/// receive DRS if the path RTT later increases, while still filtering out
/// transient delayed-ACK or queuing spikes within the lifetime.
const MIN_RTT_LIFETIME: Duration = Duration::from_secs(10);

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(super) enum Estimator<I> {
    NoSample,
    Measured {
        /// The smoothed round-trip time.
        srtt: Duration,
        /// The round-trip time variation.
        rtt_var: Duration,
        /// The timestamp at which the most recent sample was recorded.
        last_sampled: I,
    },
}

impl<I> Default for Estimator<I> {
    fn default() -> Self {
        Self::NoSample
    }
}

impl<I> Estimator<I> {
    /// The following constants are defined in [RFC 6298 Section 2]:
    ///
    /// [RFC 6298 Section 2]: https://tools.ietf.org/html/rfc6298#section-2
    const K: u32 = 4;
    const G: Duration = Duration::from_millis(100);

    /// Updates the estimates with a newly sampled RTT.
    pub(super) fn sample(&mut self, rtt: Duration, samples_per_round_trip: NonZeroU32, now: I) {
        match self {
            Self::NoSample => {
                // Per RFC 6298 section 2,
                //   When the first RTT measurement R is made, the host MUST set
                //   SRTT <- R
                //   RTTVAR <- R/2
                *self = Self::Measured { srtt: rtt, rtt_var: rtt / 2, last_sampled: now }
            }
            Self::Measured { srtt, rtt_var, last_sampled } => {
                // Per RFC 6298 section 2,
                //   When a subsequent RTT measurement R' is made, a host MUST set
                //     RTTVAR <- (1 - beta) * RTTVAR + beta * |SRTT - R'|
                //     SRTT <- (1 - alpha) * SRTT + alpha * R'
                //   ...
                //   The above SHOULD be computed using alpha=1/8 and beta=1/4.
                //
                // Per RFC 7323 Appendix G, when taking N RTT samples per round trip,
                // the weights alpha and beta should be scaled by 1/N to maintain
                // roughly the same historical smoothing across one RTT. This
                // scaling yields alpha' and beta'.
                let alpha_prime_reciprocal = 8 * samples_per_round_trip.get();
                let beta_prime_reciprocal = 4 * samples_per_round_trip.get();
                let diff = srtt.checked_sub(rtt).unwrap_or_else(|| rtt - *srtt);
                // Using fixed point integer division below rather than using
                // floating points just to define the exact constants.
                *rtt_var =
                    ((*rtt_var * (beta_prime_reciprocal - 1)) + diff) / beta_prime_reciprocal;
                *srtt = ((*srtt * (alpha_prime_reciprocal - 1)) + rtt) / alpha_prime_reciprocal;
                *last_sampled = now;
            }
        }
    }

    /// Returns the current retransmission timeout.
    pub(super) fn rto(&self) -> Rto {
        //   Until a round-trip time (RTT) measurement has been made for a
        //   segment sent between the sender and receiver, the sender SHOULD
        //   set RTO <- 1 second;
        //   ...
        //   RTO <- SRTT + max (G, K*RTTVAR)
        match self {
            Estimator::NoSample => Rto::DEFAULT,
            Estimator::Measured { srtt, rtt_var, last_sampled: _ } => {
                // `Duration::MAX` is 2^64 seconds which is about 6 * 10^11
                // years. If the following expression panics due to overflow,
                // we must have some serious errors in the estimator itself.
                Rto::new(*srtt + Self::G.max(*rtt_var * Self::K))
            }
        }
    }

    pub(super) fn srtt(&self) -> Option<Duration> {
        match self {
            Self::NoSample => None,
            Self::Measured { srtt, rtt_var: _, last_sampled: _ } => Some(*srtt),
        }
    }

    pub(super) fn rtt_var(&self) -> Option<Duration> {
        match self {
            Self::NoSample => None,
            Self::Measured { srtt: _, rtt_var, last_sampled: _ } => Some(*rtt_var),
        }
    }
}

impl<I: Instant> Estimator<I> {
    /// Returns the smoothed RTT if a sample has been recorded recently enough
    /// (within [`SRTT_FRESHNESS_RTTS`] RTTs).
    pub(super) fn fresh_srtt(&self, now: I) -> Option<Duration> {
        match self {
            Self::NoSample => None,
            Self::Measured { srtt, rtt_var: _, last_sampled } => {
                let max_age = srtt.saturating_mul(SRTT_FRESHNESS_RTTS).max(MIN_SRTT_FRESHNESS);
                (now.saturating_duration_since(*last_sampled) <= max_age).then_some(*srtt)
            }
        }
    }
}

/// A retransmit timeout value.
///
/// This type serves as a witness for a valid retransmit timeout value that is
/// clamped to the interval `[Rto::MIN, Rto::MAX]`. It can be transformed into a
/// [`Duration`].
#[derive(Debug, Eq, PartialEq, PartialOrd, Ord, Copy, Clone)]
pub(super) struct Rto(Duration);

impl Rto {
    /// The minimum retransmit timeout value.
    ///
    /// [RFC 6298 Section 2] states:
    ///
    /// > Whenever RTO is computed, if it is less than 1 second, then the RTO
    /// > SHOULD be rounded up to 1 second. [...] Therefore, this specification
    /// > requires a large minimum RTO as a conservative approach, while at the
    /// > same time acknowledging that at some future point, research may show
    /// > that a smaller minimum RTO is acceptable or superior.
    ///
    /// We hard code the default value used by [Linux] here.
    ///
    /// [RFC 6298 Section 2]: https://datatracker.ietf.org/doc/html/rfc6298#section-2
    /// [Linux]: https://github.com/torvalds/linux/blob/4701f33a10702d5fc577c32434eb62adde0a1ae1/include/net/tcp.h#L148
    pub(super) const MIN: Rto = Rto(Duration::from_millis(200));

    /// The maximum retransmit timeout value.
    ///
    /// [RFC 67298 Section 2] states:
    ///
    /// > (2.5) A maximum value MAY be placed on RTO provided it is at least 60
    /// > seconds.
    ///
    /// We hard code the default value used by [Linux] here.
    ///
    /// [RFC 6298 Section 2]: https://datatracker.ietf.org/doc/html/rfc6298#section-2
    /// [Linux]: https://github.com/torvalds/linux/blob/4701f33a10702d5fc577c32434eb62adde0a1ae1/include/net/tcp.h#L147
    pub(super) const MAX: Rto = Rto(Duration::from_secs(120));

    /// The default RTO value.
    pub(super) const DEFAULT: Rto = Rto(Duration::from_secs(1));

    /// Creates a new [`Rto`] by clamping `duration` to the allowed range.
    pub(super) fn new(duration: Duration) -> Self {
        Self(duration).clamp(Self::MIN, Self::MAX)
    }

    pub(super) fn get(&self) -> Duration {
        let Self(inner) = self;
        *inner
    }

    /// Returns the result of doubling this RTO value and saturating to the
    /// valid range.
    pub(super) fn double(&self) -> Self {
        let Self(d) = self;
        Self(d.saturating_mul(2)).min(Self::MAX)
    }
}

impl From<Rto> for Duration {
    fn from(Rto(value): Rto) -> Self {
        value
    }
}

impl Default for Rto {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A RTT sampler that collects samples by measuring the time between sending
/// a segment and receiving the ACK for that segment.
#[derive(Debug, Default, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(super) enum MeasuredSampler<I> {
    #[default]
    NotTracking,
    Tracking {
        range: Range<SeqNum>,
        timestamp: I,
    },
}

impl<I> MeasuredSampler<I> {
    /// Returns the number of samples per round trip collected by this sampler.
    #[inline(always)]
    fn samples_per_round_trip() -> NonZeroU32 {
        ONE
    }
}

impl<I: Instant> MeasuredSampler<I> {
    /// Updates the `MeasuredSampler` with a new segment that is about to be sent.
    ///
    /// - `now` is the current timestamp.
    /// - `range` is the sequence number range in the newly produced segment.
    /// - `snd_max` is the SND.MAX value *not considering* the new segment in `range`.
    pub(super) fn on_will_send_segment(&mut self, now: I, range: Range<SeqNum>, snd_max: SeqNum) {
        match self {
            Self::NotTracking => {
                // If we're currently not tracking any segments, we can consider
                // this segment for RTT IFF at least part of `range` is new
                // bytes.
                if !range.end.after(snd_max) {
                    return;
                }
                // The segment could be partially retransmitting some data, so
                // the left edge of our tracking must be the latest between the
                // start and snd_max.
                let start = if range.start.before(snd_max) { snd_max } else { range.start };
                *self = Self::Tracking { range: start..range.end, timestamp: now }
            }
            Self::Tracking { range: tracking, timestamp: _ } => {
                // Per Karn's algorithm (RFC 6298 Section 3), RTT measurements
                // MUST NOT be made using segments that were retransmitted.
                // Discard this tracking segment if we retransmit anything prior
                // to the right edge of the tracked segment. Note that if
                // `range` also extends past `snd_max` (e.g. a segment or GSO
                // burst straddling `snd_max`), we also skip starting a new
                // sample on `snd_max..range.end` for this send rather than
                // timing a burst that contains retransmitted data.
                if range.start.before(tracking.end) {
                    *self = Self::NotTracking;
                }
            }
        }
    }

    /// Updates the `MeasuredSampler` with a new ack that arrived for the connection.
    ///
    /// - `now` is the current timestamp.
    /// - `ack` is the acknowledgement number in the ACK segment.
    ///
    /// If the sampler was able to produce a new RTT sample, `Some` is returned.
    ///
    /// This function assumes that `ack` is a valid ACK number and is within the
    /// window the sender is expecting to receive (i.e. it's not an ACK for data
    /// we did not send).
    fn on_ack(&mut self, now: I, ack: SeqNum) -> Option<Duration> {
        match self {
            Self::NotTracking => None,
            Self::Tracking { range, timestamp } => {
                if ack.after(range.start) {
                    // Any acknowledgement that is at or after the tracked range
                    // is a valid rtt sample.
                    let rtt = now.saturating_duration_since(*timestamp);
                    // Segment has been acked, we're not going to be tracking it
                    // anymore.
                    *self = Self::NotTracking;
                    Some(rtt)
                } else {
                    None
                }
            }
        }
    }
}

/// An RTT Sampler that uses the TCP Timestamp option. Samples once per ACK.
///
/// As defined in
/// [RFC 7323, Section 4](https://tools.ietf.org/html/rfc7323#section-4).
#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(super) struct TimestampSampler<I> {
    /// State used to convert between wall clock time and Timestamp option
    /// values.
    pub(super) ts_state: TimestampValueState<I>,
}

impl<I> TimestampSampler<I> {
    fn samples_per_round_trip(mss: &EffectiveMss, flight_size: u32) -> NonZeroU32 {
        // Per [RFC 7323, Appendix G](https://datatracker.ietf.org/doc/html/rfc7323#appendix-G):
        //     ExpectedSamples = ceiling(FlightSize / (SMSS * 2))
        let expected_samples = flight_size.div_ceil(u32::from(mss.get()) * 2);
        NonZeroU32::new(expected_samples).unwrap_or(ONE)
    }
}

impl<I: Instant> TimestampSampler<I> {
    fn on_ack(&self, now: I, rx_ts_opt: Option<RxTimestampOption>) -> Option<Duration> {
        let Self { ts_state } = self;
        let RxTimestampOption { ts_val: _, ts_echo_reply } = rx_ts_opt?;
        ts_state.rtt_sample(now, ts_echo_reply)
    }
}

/// The strategy used for sampling RTT measurements on a connection.
#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(super) enum SamplingStrategy<I> {
    /// Sample the RTT once per round trip by tracking when an individual
    /// segment is sent & ACKed.
    Measured(MeasuredSampler<I>),
    /// Sample the RTT on the reception of every ACK by using the TCP Timestamp
    /// option.
    Timestamp(TimestampSampler<I>),
}

impl<I> Default for SamplingStrategy<I> {
    fn default() -> Self {
        Self::Measured(MeasuredSampler::default())
    }
}

impl<I: Clone> SamplingStrategy<I> {
    /// Constructs a [`SamplingStrategy`] for a TCP Connection.
    ///
    /// If the connection is using the Timestamp option, use a
    /// [`TimestampSampler`]. Otherwise, use the provided [`MeasuredSampler`].
    pub(super) fn new(
        ts_opt: &TimestampOptionState<I>,
        measured_sampler: &MeasuredSampler<I>,
    ) -> Self {
        match ts_opt {
            TimestampOptionState::Disabled => Self::Measured(measured_sampler.clone()),
            TimestampOptionState::Enabled { ts_recent: _, last_ack_sent: _, ts_val } => {
                Self::Timestamp(TimestampSampler { ts_state: ts_val.clone() })
            }
        }
    }
}

impl<I> SamplingStrategy<I> {
    /// Returns the number of samples collected per round trip by this strategy.
    pub(super) fn samples_per_round_trip(
        &self,
        mss: &EffectiveMss,
        flight_size: u32,
    ) -> NonZeroU32 {
        match self {
            Self::Measured(_) => MeasuredSampler::<I>::samples_per_round_trip(),
            Self::Timestamp(_) => TimestampSampler::<I>::samples_per_round_trip(mss, flight_size),
        }
    }
}

impl<I: Instant> SamplingStrategy<I> {
    /// Updates the sampler with a new segment that is about to be sent.
    pub(super) fn on_will_send_segment(&mut self, now: I, range: Range<SeqNum>, snd_max: SeqNum) {
        match self {
            Self::Measured(sampler) => sampler.on_will_send_segment(now, range, snd_max),
            Self::Timestamp(_) => {}
        }
    }

    /// Updates the sampler with a new ack that arrived for the connection.
    pub(super) fn on_ack(
        &mut self,
        now: I,
        ack: SeqNum,
        rx_ts_opt: Option<RxTimestampOption>,
    ) -> Option<Duration> {
        match self {
            Self::Measured(sampler) => sampler.on_ack(now, ack),
            Self::Timestamp(sampler) => sampler.on_ack(now, rx_ts_opt),
        }
    }
}

impl<I> From<MeasuredSampler<I>> for SamplingStrategy<I> {
    fn from(sampler: MeasuredSampler<I>) -> Self {
        Self::Measured(sampler)
    }
}

/// Active receive-side RTT measurement tracking the time for `RCV.NXT` to
/// advance across one full receive window.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(test, derive(PartialEq, Eq))]
struct RecvWindowMeasurement<I> {
    start_time: I,
    target_seq: SeqNum,
}

/// Minimum observed receive-side RTT together with when it was last refreshed.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(test, derive(PartialEq, Eq))]
struct MinRttSample<I> {
    rtt: Duration,
    updated_at: I,
}

/// Source of a receive-side RTT sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecvRttSource {
    /// Derived from an echoed TCP timestamp ([RFC 7323, Section 4]).
    ///
    /// [RFC 7323, Section 4]: https://tools.ietf.org/html/rfc7323#section-4
    Timestamp,
    /// Derived from timing `RCV.NXT` advancing across a full receive window.
    Window,
}

/// Receive-side RTT estimator used by receive-side Dynamic Right Sizing.
///
/// Estimates the path RTT from incoming data segments when no fresh sender-side
/// SRTT is available (for example, on unidirectional download connections).
/// Combines two independent sample sources:
///
/// 1. Echoed TCP timestamps ([RFC 7323, Section 4]), when present on incoming
///    segments.
/// 2. Receive-window progression, timing how long `RCV.NXT` takes to advance
///    across one full receive window.
///
/// Both forms of receive-side RTT estimation are upper bounds that are prone
/// to overestimating the true RTT: timestamp samples can be inflated by
/// delayed ACKs, sender processing delays, or 1ms clock quantization, while
/// window-progression samples are inflated whenever `rcvbuf > BDP` or the
/// sender is application-limited, paced, or experiences idle gaps. Tracking
/// the minimum across both sources filters out inflated samples so the
/// estimate converges on the real path RTT. Timestamp samples may expire and
/// replace `min_rtt` after [`MIN_RTT_LIFETIME`] if the path RTT genuinely
/// increases, whereas window-progression samples never replace a smaller
/// `min_rtt`.
///
/// [RFC 7323, Section 4]: https://tools.ietf.org/html/rfc7323#section-4
#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(super) struct RecvRttEstimator<I> {
    /// Active receive-window progression measurement, if any.
    measurement: Option<RecvWindowMeasurement<I>>,
    /// Minimum observed receive-side RTT.
    ///
    /// Keeping the minimum is important because both timestamp and window
    /// estimates are upper bounds prone to overestimating; taking the minimum
    /// converges on the real RTT.
    min_rtt: Option<MinRttSample<I>>,
}

impl<I> Default for RecvRttEstimator<I> {
    fn default() -> Self {
        Self { measurement: None, min_rtt: None }
    }
}

impl<I> RecvRttEstimator<I> {
    /// Creates a new [`RecvRttEstimator`], optionally seeded with an initial
    /// RTT measurement from the TCP handshake.
    ///
    /// `initial_rtt` is `None` when no valid handshake RTT sample was obtained
    /// (for example, after a SYN/SYN-ACK retransmission without timestamps per
    /// Karn's algorithm).
    pub(super) fn new(now: I, initial_rtt: Option<Duration>) -> Self {
        Self {
            measurement: None,
            min_rtt: initial_rtt.map(|rtt| MinRttSample { rtt, updated_at: now }),
        }
    }

    /// Returns the minimum receive-side RTT observed so far, if any.
    pub(super) fn min_rtt(&self) -> Option<Duration> {
        self.min_rtt.as_ref().map(|s| s.rtt)
    }
}

impl<I: Instant> RecvRttEstimator<I> {
    fn update_min_rtt(&mut self, now: I, sample: Duration, source: RecvRttSource) {
        if let Some(prev) = self.min_rtt
            && sample > prev.rtt
        {
            match source {
                RecvRttSource::Timestamp => {
                    if now.saturating_duration_since(prev.updated_at) < MIN_RTT_LIFETIME {
                        return;
                    }
                }
                RecvRttSource::Window => {
                    // Because receive DRS sizes the receive buffer to a
                    // multiple of BDP (and connections may start with a default
                    // receive buffer larger than BDP), window-progression
                    // duration is routinely `rcvbuf / bandwidth > RTT` on
                    // steady non-window-limited flows. Allowing a larger window
                    // sample to replace an expired `min_rtt` creates a positive
                    // feedback loop that inflates `min_rtt` and ratchets the
                    // receive buffer to its maximum. Window samples therefore
                    // only initialize `min_rtt` or lower it (matching Linux's
                    // `tcp_rcv_rtt_update` with `win_dep = 1`).
                    return;
                }
            }
        }
        self.min_rtt = Some(MinRttSample { rtt: sample, updated_at: now });
    }

    /// Records any receive-side RTT samples completed by an incoming segment.
    ///
    /// Both echoed TCP timestamp samples and completed receive-window
    /// measurements update `min_rtt`. Because both are upper bounds on the true
    /// RTT, taking the minimum of the two improves accuracy when timestamp RTTs
    /// artificially inflate or when the true RTT is shorter than the 1ms
    /// timestamp granularity.
    pub(super) fn record_samples(
        &mut self,
        now: I,
        rcv_nxt: SeqNum,
        ts_rtt_sample: Option<Duration>,
    ) {
        // Process the timestamp sample before checking window completion: if a
        // timestamp sample expires an old `min_rtt` on the same segment that
        // completes a smaller window measurement, processing the timestamp
        // sample first ensures `min_rtt` keeps the smaller of the two.
        if let Some(sample) = ts_rtt_sample {
            self.update_min_rtt(now, sample, RecvRttSource::Timestamp);
        }

        if let Some(RecvWindowMeasurement { start_time, target_seq }) = self.measurement {
            if rcv_nxt.after_or_eq(target_seq) {
                let sample = now.saturating_duration_since(start_time);
                self.update_min_rtt(now, sample, RecvRttSource::Window);
                self.measurement = None;
            }
        }
    }

    /// Starts a new receive-window RTT measurement if one is not already active
    /// and `window()` is non-zero.
    ///
    /// Setting `target_seq = rcv_nxt + window` places the completion target
    /// strictly past the right edge previously advertised to the peer, so bytes
    /// already in flight cannot complete the sample in zero elapsed time.
    pub(super) fn maybe_start_window_measurement(
        &mut self,
        now: I,
        rcv_nxt: SeqNum,
        window: impl FnOnce() -> WindowSize,
    ) {
        if self.measurement.is_some() {
            return;
        }
        let window = window();
        if window != WindowSize::ZERO {
            self.measurement =
                Some(RecvWindowMeasurement { start_time: now, target_seq: rcv_nxt + window });
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use netstack3_base::testutil::FakeInstant;
    use netstack3_base::{EffectiveMss, Milliseconds, Mss, MssSizeLimiters, Timestamp};
    use test_case::test_case;

    impl MeasuredSampler<FakeInstant> {
        fn from_range(Range { start, end }: Range<u32>) -> Self {
            Self::Tracking {
                range: SeqNum::new(start)..SeqNum::new(end),
                timestamp: FakeInstant::default(),
            }
        }
    }

    const SAMPLE_TIME: FakeInstant = FakeInstant { offset: Duration::from_secs(10) };

    #[test_case(
        Estimator::NoSample,
        Duration::from_secs(2),
        NonZeroU32::new(1).unwrap()
        => Estimator::Measured {
            srtt: Duration::from_secs(2),
            rtt_var: Duration::from_secs(1),
            last_sampled: SAMPLE_TIME,
        };
        "first_sample"
    )]
    #[test_case(
        Estimator::Measured {
            srtt: Duration::from_secs(1),
            rtt_var: Duration::from_secs(1),
            last_sampled: FakeInstant::default(),
        },
        Duration::from_secs(2),
        NonZeroU32::new(1).unwrap()
        => Estimator::Measured {
            srtt: Duration::from_millis(1125),
            rtt_var: Duration::from_secs(1),
            last_sampled: SAMPLE_TIME,
        };
        "different_sample_changes_srtt"
    )]
    #[test_case(
        Estimator::Measured {
            srtt: Duration::from_secs(1),
            rtt_var: Duration::from_secs(2),
            last_sampled: FakeInstant::default(),
        },
        Duration::from_secs(1),
        NonZeroU32::new(1).unwrap()
        => Estimator::Measured {
            srtt: Duration::from_secs(1),
            rtt_var: Duration::from_millis(1500),
            last_sampled: SAMPLE_TIME,
        };
        "same_sample_changes_rtt_var"
    )]
    #[test_case(
        Estimator::Measured {
            srtt: Duration::from_secs(1),
            rtt_var: Duration::from_secs(1),
            last_sampled: FakeInstant::default(),
        },
        Duration::from_secs(2),
        NonZeroU32::new(2).unwrap()
        => Estimator::Measured {
            srtt: Duration::from_micros(1062500),
            rtt_var: Duration::from_millis(1000),
            last_sampled: SAMPLE_TIME,
        };
        "multiple_samples_per_round_trip_scales_decay"
    )]
    fn sample_rtt(
        mut estimator: Estimator<FakeInstant>,
        rtt: Duration,
        samples_per_round_trip: NonZeroU32,
    ) -> Estimator<FakeInstant> {
        estimator.sample(rtt, samples_per_round_trip, SAMPLE_TIME);
        estimator
    }

    #[test_case(Estimator::NoSample => Rto::DEFAULT.get())]
    #[test_case(Estimator::Measured {
        srtt: Duration::from_secs(1),
        rtt_var: Duration::from_secs(2),
        last_sampled: FakeInstant::default(),
    } => Duration::from_secs(9))]
    fn calculate_rto(estimator: Estimator<FakeInstant>) -> Duration {
        estimator.rto().get()
    }

    #[test]
    fn fresh_srtt_tracks_sample_age() {
        let mut estimator = Estimator::<FakeInstant>::default();
        let t0 = FakeInstant::from(Duration::from_secs(1));
        assert_eq!(estimator.fresh_srtt(t0), None);

        let rtt = Duration::from_millis(50);
        estimator.sample(rtt, ONE, t0);

        let freshness_limit = rtt * SRTT_FRESHNESS_RTTS;
        assert_eq!(estimator.fresh_srtt(t0), Some(rtt));
        assert_eq!(estimator.fresh_srtt(t0 + freshness_limit), Some(rtt));
        assert_eq!(estimator.fresh_srtt(t0 + freshness_limit + Duration::from_nanos(1)), None);

        // Recording a new sample refreshes the timestamp.
        let t1 = t0 + freshness_limit + Duration::from_secs(5);
        estimator.sample(rtt, ONE, t1);
        assert_eq!(estimator.fresh_srtt(t1), Some(rtt));
    }

    // Useful for representing wrapping-around TCP seqnum ranges.
    #[allow(clippy::reversed_empty_ranges)]
    #[test_case(
        MeasuredSampler::NotTracking, 1..10, 1 => MeasuredSampler::from_range(1..10)
        ; "segment after SND.MAX"
    )]
    #[test_case(
        MeasuredSampler::NotTracking, 1..10, 10 => MeasuredSampler::NotTracking
        ; "segment before SND.MAX"
    )]
    #[test_case(
        MeasuredSampler::NotTracking, 1..10, 5 => MeasuredSampler::from_range(5..10)
        ; "segment contains SND.MAX"
    )]
    #[test_case(
        MeasuredSampler::from_range(1..10), 10..20, 10 => MeasuredSampler::from_range(1..10)
        ; "send further segments"
    )]
    #[test_case(
        MeasuredSampler::from_range(10..20), 1..10, 20 => MeasuredSampler::NotTracking
        ; "retransmit prior segments"
    )]
    #[test_case(
        MeasuredSampler::from_range(1..10), 1..10, 10 => MeasuredSampler::NotTracking
        ; "retransmit same segment"
    )]
    #[test_case(
        MeasuredSampler::from_range(1..10), 5..15, 15 => MeasuredSampler::NotTracking
        ; "retransmit same partial 1"
    )]
    #[test_case(
        MeasuredSampler::from_range(10..20), 5..15, 20 => MeasuredSampler::NotTracking
        ; "retransmit same partial 2"
    )]
    #[test_case(
        MeasuredSampler::NotTracking, (u32::MAX - 5)..5,
        u32::MAX - 5 => MeasuredSampler::from_range((u32::MAX - 5)..5)
        ; "SND.MAX wraparound good"
    )]
    #[test_case(
        MeasuredSampler::NotTracking, (u32::MAX - 5)..5,
        5 => MeasuredSampler::NotTracking
        ; "SND.MAX wraparound retransmit not tracking"
    )]
    #[test_case(
        MeasuredSampler::from_range(u32::MAX - 5..5), (u32::MAX - 5)..5,
        5 => MeasuredSampler::NotTracking
        ; "SND.MAX wraparound retransmit tracking"
    )]
    #[test_case(
        MeasuredSampler::NotTracking, (u32::MAX - 5)..5, u32::MAX => MeasuredSampler::from_range(u32::MAX..5)
        ; "SND.MAX wraparound partial 1"
    )]
    #[test_case(
        MeasuredSampler::NotTracking, (u32::MAX - 5)..5, 1 => MeasuredSampler::from_range(1..5)
        ; "SND.MAX wraparound partial 2"
    )]
    fn measured_sampler_on_segment(
        mut sampler: MeasuredSampler<FakeInstant>,
        range: Range<u32>,
        snd_max: u32,
    ) -> MeasuredSampler<FakeInstant> {
        sampler.on_will_send_segment(
            FakeInstant::default(),
            SeqNum::new(range.start)..SeqNum::new(range.end),
            SeqNum::new(snd_max),
        );
        sampler
    }

    const ACK_DELAY: Duration = Duration::from_millis(10);

    #[test_case(
        MeasuredSampler::NotTracking, 10 => (None, MeasuredSampler::NotTracking)
        ; "not tracking"
    )]
    #[test_case(
        MeasuredSampler::from_range(1..10), 10 => (Some(ACK_DELAY), MeasuredSampler::NotTracking)
        ; "ack segment"
    )]
    #[test_case(
        MeasuredSampler::from_range(1..10), 20 => (Some(ACK_DELAY), MeasuredSampler::NotTracking)
        ; "ack after"
    )]
    #[test_case(
        MeasuredSampler::from_range(10..20), 9 => (None, MeasuredSampler::from_range(10..20))
        ; "ack before 1"
    )]
    #[test_case(
        MeasuredSampler::from_range(10..20), 10 => (None, MeasuredSampler::from_range(10..20))
        ; "ack before 2"
    )]
    #[test_case(
        MeasuredSampler::from_range(10..20), 11 => (Some(ACK_DELAY), MeasuredSampler::NotTracking)
        ; "ack single"
    )]
    #[test_case(
        MeasuredSampler::from_range(10..20), 15 => (Some(ACK_DELAY), MeasuredSampler::NotTracking)
        ; "ack partial"
    )]
    fn measured_sampler_on_ack(
        mut sampler: MeasuredSampler<FakeInstant>,
        ack: u32,
    ) -> (Option<Duration>, MeasuredSampler<FakeInstant>) {
        let res = sampler.on_ack(FakeInstant::default() + ACK_DELAY, SeqNum::new(ack));
        (res, sampler)
    }

    #[test]
    fn timestamp_sampler_on_ack() {
        const OFFSET: u32 = 100;
        const RTT: u32 = 50;

        let now = FakeInstant::default();
        let sampler = TimestampSampler {
            ts_state: crate::internal::timestamp::TimestampValueState {
                offset: Timestamp::<Milliseconds>::new(OFFSET),
                initialized_at: now,
            },
        };

        let now = now + Duration::from_millis(RTT.into());

        // A TSecr *after* now should be ignored. In practice this will never
        // happen unless our peer is manipulating the TSecr in ways they
        // shouldn't, or the network delays our packet by multiple days.
        assert_eq!(
            sampler.on_ack(
                now,
                Some(RxTimestampOption {
                    ts_val: Timestamp::new(1234),
                    ts_echo_reply: Timestamp::new(RTT + OFFSET + 1),
                })
            ),
            None
        );

        // A TSecr predating `initialized_at` should be ignored.
        assert_eq!(
            sampler.on_ack(
                now,
                Some(RxTimestampOption {
                    ts_val: Timestamp::new(1234),
                    ts_echo_reply: Timestamp::new(OFFSET - 1),
                })
            ),
            None
        );

        // Valid TSecr should yield RTT.
        assert_eq!(
            sampler.on_ack(
                now,
                Some(RxTimestampOption {
                    ts_val: Timestamp::new(1234),
                    ts_echo_reply: Timestamp::new(OFFSET),
                })
            ),
            Some(Duration::from_millis(RTT.into()))
        );
    }

    #[test]
    fn timestamp_sampler_samples_per_round_trip() {
        let mss = EffectiveMss::from_mss(
            Mss::new(1012).unwrap(),
            MssSizeLimiters { timestamp_enabled: true },
        );
        assert_eq!(mss.get(), 1000);

        // The number of samples should round up to the nearest whole MSS,
        // divided by 2 (because of TCP Delayed Acknowledgements).
        assert_eq!(TimestampSampler::<FakeInstant>::samples_per_round_trip(&mss, 10001).get(), 6);

        // The number of expected samples should always be at least one.
        assert_eq!(TimestampSampler::<FakeInstant>::samples_per_round_trip(&mss, 0).get(), 1);
    }

    #[test]
    fn recv_rtt_estimator_window_measurement_and_lifetime() {
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut estimator = RecvRttEstimator::default();
        let window = WindowSize::new(65536).unwrap();
        let mut rcv_nxt = SeqNum::new(1000);

        // Start a window measurement after receiving the first 16 KiB.
        rcv_nxt = rcv_nxt + 16384;
        estimator.record_samples(t0, rcv_nxt, None);
        estimator.maybe_start_window_measurement(t0, rcv_nxt, || window);
        assert_eq!(estimator.min_rtt(), None);

        // Remainder of the initial flight arrives at t0: still below target_seq
        // so it must not complete with a 0ms sample.
        rcv_nxt = rcv_nxt + 49152;
        estimator.record_samples(t0, rcv_nxt, None);
        assert_eq!(estimator.min_rtt(), None);

        // First segment of the next flight crosses target_seq at t0 + 50ms.
        let t1 = t0 + Duration::from_millis(50);
        rcv_nxt = rcv_nxt + 16384;
        estimator.record_samples(t1, rcv_nxt, None);
        assert_eq!(estimator.min_rtt(), Some(Duration::from_millis(50)));
        estimator.maybe_start_window_measurement(t1, rcv_nxt, || window);

        // An inflated sample after a 5s idle gap (within MIN_RTT_LIFETIME)
        // must not overwrite the 50ms minimum.
        let t2 = t1 + Duration::from_secs(5);
        rcv_nxt = rcv_nxt + 65536;
        estimator.record_samples(t2, rcv_nxt, None);
        assert_eq!(estimator.min_rtt(), Some(Duration::from_millis(50)));
        estimator.maybe_start_window_measurement(t2, rcv_nxt, || window);

        // Once MIN_RTT_LIFETIME has elapsed since the 50ms sample (t1), a
        // larger path RTT (120ms) is allowed to replace it.
        let t3 = t1 + MIN_RTT_LIFETIME;
        estimator.record_samples(t3, rcv_nxt, Some(Duration::from_millis(120)));
        assert_eq!(estimator.min_rtt(), Some(Duration::from_millis(120)));
    }

    #[test]
    fn recv_rtt_estimator_combines_timestamp_and_window_samples() {
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let mut estimator = RecvRttEstimator::default();
        let window = WindowSize::new(65536).unwrap();
        let mut rcv_nxt = SeqNum::new(1000);

        // First segment arrives with a 1ms quantized timestamp sample while a
        // window measurement also starts concurrently.
        rcv_nxt = rcv_nxt + 16384;
        estimator.record_samples(t0, rcv_nxt, Some(Duration::from_millis(1)));
        estimator.maybe_start_window_measurement(t0, rcv_nxt, || window);
        assert_eq!(estimator.min_rtt(), Some(Duration::from_millis(1)));

        // Completing one window in 200us beats the 1ms timestamp sample even
        // though the segment also carries a 1ms timestamp sample.
        let t1 = t0 + Duration::from_micros(200);
        rcv_nxt = rcv_nxt + 65536;
        estimator.record_samples(t1, rcv_nxt, Some(Duration::from_millis(1)));
        assert_eq!(estimator.min_rtt(), Some(Duration::from_micros(200)));
        estimator.maybe_start_window_measurement(t1, rcv_nxt, || window);

        // Conversely, after MIN_RTT_LIFETIME expires, if a fresh 10ms
        // timestamp sample arrives on the same segment that completes an old
        // multi-second window measurement, min_rtt converges to the smaller
        // 10ms timestamp sample rather than the stale window measurement.
        let t2 = t1 + MIN_RTT_LIFETIME;
        rcv_nxt = rcv_nxt + 65536;
        estimator.record_samples(t2, rcv_nxt, Some(Duration::from_millis(10)));
        assert_eq!(estimator.min_rtt(), Some(Duration::from_millis(10)));
    }

    #[test]
    fn recv_rtt_estimator_window_sample_does_not_overwrite_expired_min_rtt() {
        let t0 = FakeInstant::from(Duration::from_secs(1));
        let initial_rtt = Duration::from_millis(50);
        let mut estimator = RecvRttEstimator::new(t0, Some(initial_rtt));
        let window = WindowSize::new(65536).unwrap();
        let mut rcv_nxt = SeqNum::new(1000);

        // Start a window measurement once min_rtt has already aged past
        // MIN_RTT_LIFETIME, and complete it with a larger 500ms sample. It must
        // not overwrite the existing smaller min_rtt.
        let t1 = t0 + MIN_RTT_LIFETIME;
        estimator.maybe_start_window_measurement(t1, rcv_nxt, || window);
        let t2 = t1 + Duration::from_millis(500);
        rcv_nxt = rcv_nxt + 65536;
        estimator.record_samples(t2, rcv_nxt, None);
        assert_eq!(estimator.min_rtt(), Some(initial_rtt));

        // A strictly smaller window measurement must still lower min_rtt.
        estimator.maybe_start_window_measurement(t2, rcv_nxt, || window);
        let smaller_rtt = Duration::from_millis(30);
        let t3 = t2 + smaller_rtt;
        rcv_nxt = rcv_nxt + 65536;
        estimator.record_samples(t3, rcv_nxt, None);
        assert_eq!(estimator.min_rtt(), Some(smaller_rtt));

        // By contrast, a timestamp sample arriving after MIN_RTT_LIFETIME is
        // allowed to replace min_rtt with a larger path RTT.
        let t4 = t3 + MIN_RTT_LIFETIME;
        let higher_ts_rtt = Duration::from_millis(120);
        estimator.record_samples(t4, rcv_nxt, Some(higher_ts_rtt));
        assert_eq!(estimator.min_rtt(), Some(higher_ts_rtt));
    }
}
