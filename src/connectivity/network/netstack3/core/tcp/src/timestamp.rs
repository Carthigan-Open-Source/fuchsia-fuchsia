// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! TCP Timestamp Option as defined in RFC 7323.

use core::time::Duration;

use netstack3_base::{
    Instant, Milliseconds, RxTimestampOption, SeqNum, Timestamp, TxTimestampOption, Unitless,
};

use crate::internal::rtt::Rto;

/// Whether the TCP timestamp option should be used.
///
/// Note this choice should be made only once for each TCP connection, at the
/// time of the handshake, and retained for the lifetime of the connection.
// TODO(https://fxbug.dev/436529062): Allow users to configure whether the
// timestamp option should be used. For now, assume it always enabled.
pub const IS_TS_OPT_LOCALLY_ENABLED: bool = true;

/// The echo reply value to include in the timestamp option for non-ACK.
///
/// Per RFC 7323 section 3.2:
///   The TSecr field is valid if the ACK bit is set in the TCP header.  If
///   the ACK bit is not set in the outgoing TCP header, the sender of that
///   segment SHOULD set the TSecr field to zero.
pub(super) const TS_ECHO_REPLY_FOR_NON_ACKS: Timestamp<Unitless> = Timestamp::new(0);

/// The maximum backwards timestamp difference (in peer timestamp ticks) that
/// PAWS tolerates before rejecting a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PawsReplayWindow {
    /// Strict RFC 7323 Section 5.3 check (`SEG.TSval >= TS.Recent`).
    ///
    /// Used in `SynRcvd` and `TimeWait`, where in-flight data reordering
    /// combined with retransmission cannot occur and strict checking maximizes
    /// protection against old duplicates and cross-incarnation reuse.
    Zero,
    /// Tolerate segments trailing `TS.Recent` by 1 tick (inspired by Linux's
    /// `TCP_PAWS_WINDOW = 1`) to avoid dropping valid in-flight segments under
    /// minor reordering combined with retransmission during data transfer.
    OneTick,
}

impl PawsReplayWindow {
    pub(super) const fn ticks(self) -> u32 {
        match self {
            PawsReplayWindow::Zero => 0,
            PawsReplayWindow::OneTick => 1,
        }
    }
}

/// The idle duration after which `TS.Recent` is considered outdated and
/// bypassed by PAWS (`2147` seconds, ~35.8 minutes).
///
/// Deviates from RFC 7323 Section 5.5's 24-day threshold (inspired by Linux's
/// `TCP_PAWS_WRAP = INT_MAX / USEC_PER_SEC`) so idle connections against 1 MHz
/// microsecond-timestamp peers do not stall when their 31-bit half-space wraps.
pub(super) const PAWS_IDLE_THRESHOLD: Duration = Duration::from_secs(i32::MAX as u64 / 1_000_000);

/// A peer's most recently recorded timestamp (`TS.Recent`, RFC 7323 Section
/// 4.3) paired with the local instant when it was last updated for PAWS idle
/// invalidation (RFC 7323 Section 5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RecentTimestamp<I> {
    pub(super) value: Timestamp<Unitless>,
    pub(super) updated_at: I,
}

impl<I: Instant> RecentTimestamp<I> {
    pub(super) fn is_outdated(&self, now: I) -> bool {
        now.saturating_duration_since(self.updated_at) > PAWS_IDLE_THRESHOLD
    }
}

/// Outcome of a PAWS check on an incoming segment (RFC 7323 Section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PawsCheckResult {
    /// The segment passed PAWS (or timestamps are disabled / absent).
    Accept,
    /// The segment failed PAWS and must be dropped with an ACK reply.
    Reject,
}

/// State used to calculate the `ts_val` to populate in timestamp options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TimestampValueState<I> {
    /// A randomized offset to apply to our timestamps.
    pub(super) offset: Timestamp<Milliseconds>,
    /// The time at which this connection was initialized.
    pub(super) initialized_at: I,
}

impl<I: Instant> TimestampValueState<I> {
    pub(super) fn ts_val(&self, now: I) -> Timestamp<Milliseconds> {
        let Self { offset, initialized_at } = self;
        *offset + now.checked_duration_since(*initialized_at).unwrap_or(Duration::ZERO)
    }

    /// Computes an RTT sample from `ts_echo_reply` received on an ACK segment,
    /// if it falls within the elapsed lifetime since `initialized_at` and does
    /// not exceed [`Rto::MAX`].
    ///
    /// Per RFC 7323 Section 3.2, `TSecr` is only valid when the `ACK` bit is
    /// set; callers must ensure this method is only invoked for ACK segments.
    /// Zero timestamps are accepted because `TSval` uses modular `u32`
    /// arithmetic and can legitimately wrap through 0.
    pub(super) fn rtt_sample(
        &self,
        now: I,
        ts_echo_reply: Timestamp<Milliseconds>,
    ) -> Option<Duration> {
        let sample = self.ts_val(now).duration_since(&ts_echo_reply)?;
        // Guard against uninitialized, stale, or forged TSecr values predating
        // connection creation or exceeding `Rto::MAX` (120s, matching Linux's
        // `TCP_RTT_MAX_US` cap in `tcp_rtt_tsopt_us()`), which would otherwise
        // look like an artificially large RTT sample.
        let max_possible = now.saturating_duration_since(self.initialized_at).min(Rto::MAX.get());
        (sample <= max_possible).then_some(sample)
    }
}

/// State held for a TCP connection that is in the process of negotiating
/// the timestamp option (e.g. is undergoing the TCP handshake).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TimestampOptionNegotiationState<I> {
    /// The timestamp option is not being negotiated for this connection.
    Disabled,
    /// The timestamp option is being negotiated for this connection.
    ///
    /// This connection is currently waiting for the peer to confirm that
    /// the timestamp option is supported.
    Negotiating(TimestampValueState<I>),
}

impl<I> TimestampOptionNegotiationState<I> {
    /// Constructs a new [`TimestampOptionNegotiationState`].
    pub(super) fn new(now: I, offset: Timestamp<Milliseconds>) -> Self {
        if IS_TS_OPT_LOCALLY_ENABLED {
            Self::Negotiating(TimestampValueState { offset, initialized_at: now })
        } else {
            Self::Disabled
        }
    }
}

impl<I: Instant> TimestampOptionNegotiationState<I> {
    /// Converts this state into the appropriate [`TimestampOption`] to send
    /// as part of a SYN segment.
    ///
    /// Note: Note this function is explicitly for SYNs (rather than SYN-ACKs),
    /// and as such, we populate `ts_echo_reply` in the resulting option with
    /// `TS_ECHO_REPLY_FOR_NON_ACKS` (i.e. zeroing it).
    pub(super) fn make_option_for_syn(&self, now: I) -> Option<TxTimestampOption> {
        match self {
            TimestampOptionNegotiationState::Disabled => None,
            TimestampOptionNegotiationState::Negotiating(ts_val) => Some(TxTimestampOption {
                ts_val: ts_val.ts_val(now),
                ts_echo_reply: TS_ECHO_REPLY_FOR_NON_ACKS,
            }),
        }
    }
}

/// State held for each TCP connection regarding the timestamp option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TimestampOptionState<I> {
    /// The timestamp option is not in use for this connection.
    Disabled,
    /// The timestamp option is in use for this connection.
    Enabled {
        /// A recent timestamp value received from the peer and when it was last
        /// updated. This corresponds to `TS.Recent` as defined in RFC 7323
        /// section 4.3.
        ts_recent: RecentTimestamp<I>,
        /// The most recent ACK we've sent. This corresponds to `Last.ACK.sent`
        /// as defined in RFC 7323 section 4.3.
        last_ack_sent: SeqNum,
        /// State used to calculate the `ts_val` field.
        ts_val: TimestampValueState<I>,
    },
}

impl<I> TimestampOptionState<I> {
    pub(super) fn is_enabled(&self) -> bool {
        match self {
            Self::Disabled => false,
            Self::Enabled { .. } => true,
        }
    }

    /// Negotiate whether the timestamp option should be used for a given
    /// connection, based on whether it's locally enabled, and whether the
    /// peer requested it.
    pub(super) fn negotiate(
        locally_enabled: TimestampOptionNegotiationState<I>,
        received_option: Option<RxTimestampOption>,
        initial_ack_sent: SeqNum,
        now: I,
    ) -> Self {
        match (locally_enabled, received_option) {
            // Disabled by us.
            (TimestampOptionNegotiationState::Disabled, _) => TimestampOptionState::Disabled,
            // Disabled by the peer.
            (_, None) => TimestampOptionState::Disabled,
            // Successfully negotiated.
            (
                TimestampOptionNegotiationState::Negotiating(our_ts_val),
                Some(RxTimestampOption { ts_val: their_ts_val, ts_echo_reply: _ }),
            ) => {
                // Per RFC 7323 section 3.2, a
                //   TSopt has been successfully negotiated, that is both <SYN>
                //   and <SYN,ACK> contain TSopt.
                TimestampOptionState::Enabled {
                    ts_recent: RecentTimestamp { value: their_ts_val, updated_at: now },
                    last_ack_sent: initial_ack_sent,
                    ts_val: our_ts_val,
                }
            }
        }
    }

    /// Updates internal state based on a sent ACK.
    ///
    /// Note: `ack` is the sequence number being ACKed, NOT the sequence
    /// number of the segment.
    pub(super) fn process_tx_ack(&mut self, ack: SeqNum) {
        match self {
            TimestampOptionState::Disabled => {}
            TimestampOptionState::Enabled { ts_recent: _, last_ack_sent, ts_val: _ } => {
                // Per RFC 7323 section 4.3:
                //   Last.ACK.sent holds the ACK field from the last segment
                //   sent. Last.ACK.sent will equal RCV.NXT except when <ACK>s
                //   have been delayed.
                *last_ack_sent = ack;
            }
        }
    }
}

impl<I: Instant> TimestampOptionState<I> {
    /// Checks an incoming non-RST segment's timestamp against PAWS (RFC 7323
    /// Section 5).
    ///
    /// Callers must not invoke this check on RST segments (RFC 7323 Section
    /// 5.2). Segments missing `TSopt` are accepted (deviating from RFC 7323
    /// Section 3.2's `SHOULD`, inspired by Linux, for middlebox robustness).
    pub(super) fn check_paws(
        &self,
        now: I,
        received_option: Option<RxTimestampOption>,
        replay_window: PawsReplayWindow,
    ) -> PawsCheckResult {
        match (self, received_option) {
            (TimestampOptionState::Disabled, _) | (_, None) => PawsCheckResult::Accept,
            (
                TimestampOptionState::Enabled { ts_recent, last_ack_sent: _, ts_val: _ },
                Some(RxTimestampOption { ts_val, ts_echo_reply: _ }),
            ) => {
                // Per RFC 7323 section 5.3:
                //   R1)  If there is a Timestamps option in the arriving
                //        segment, SEG.TSval < TS.Recent, TS.Recent is valid
                //        (see later discussion), and if the RST bit is not
                //        set, then treat the arriving segment as not
                //        acceptable:
                //
                //           Send an acknowledgment in reply as specified in
                //           Section 3.9 of [RFC0793], page 69, and drop the
                //           segment.
                //
                // When `replay_window` is `OneTick`, also accept segments whose
                // `TSval` trails `TS.Recent` by at most 1 tick.
                if ts_val >= ts_recent.value
                    || ts_recent.is_outdated(now)
                    || ts_recent.value.get().wrapping_sub(ts_val.get()) <= replay_window.ticks()
                {
                    PawsCheckResult::Accept
                } else {
                    PawsCheckResult::Reject
                }
            }
        }
    }

    /// On reception of a new in-window non-RST segment, update our internal
    /// cached `ts_recent` and its update instant.
    pub(super) fn update_recent_timestamp(
        &mut self,
        now: I,
        seq: SeqNum,
        received_option: Option<RxTimestampOption>,
    ) {
        match (self, received_option) {
            // Either TS options are disabled, or the peer chose not to include
            // the option on this segment.
            (TimestampOptionState::Disabled, _) | (_, None) => {}
            (
                TimestampOptionState::Enabled { ts_recent, last_ack_sent, ts_val: _ },
                Some(RxTimestampOption { ts_val, ts_echo_reply: _ }),
            ) => {
                // Per RFC 7323 section 4.3:
                //   If SEG.TSval >= TS.Recent and SEG.SEQ <= Last.ACK.sent,
                //   then SEG.TSval is copied to TS.Recent; otherwise, it is
                //   ignored.
                //
                // Per RFC 7323 section 5.5, if `TS.Recent` is outdated after an
                // idle period, refresh it even when `SEG.TSval < TS.Recent`
                // (still gated on `SEG.SEQ <= Last.ACK.sent`).
                if (ts_val >= ts_recent.value || ts_recent.is_outdated(now))
                    && seq.before_or_eq(*last_ack_sent)
                {
                    *ts_recent = RecentTimestamp { value: ts_val, updated_at: now };
                }
            }
        }
    }

    /// Constructs the [`TimestampOption`] to send as part of an ACK segment.
    pub(super) fn make_option_for_ack(&self, now: I) -> Option<TxTimestampOption> {
        match self {
            TimestampOptionState::Disabled => None,
            TimestampOptionState::Enabled { ts_recent, last_ack_sent: _, ts_val } => {
                let ts_echo_reply = ts_recent.value;
                let ts_val = ts_val.ts_val(now);
                Some(TxTimestampOption { ts_val, ts_echo_reply })
            }
        }
    }

    /// Constructs the [`TimestampOption`] to send as part of a non-ACK segment.
    pub(super) fn make_option_for_non_ack(&self, now: I) -> Option<TxTimestampOption> {
        match self {
            TimestampOptionState::Disabled => None,
            TimestampOptionState::Enabled { ts_recent: _, last_ack_sent: _, ts_val } => {
                let ts_echo_reply = TS_ECHO_REPLY_FOR_NON_ACKS;
                let ts_val = ts_val.ts_val(now);
                Some(TxTimestampOption { ts_val, ts_echo_reply })
            }
        }
    }

    /// Computes an RTT sample from the echoed timestamp in an incoming ACK
    /// segment (including incoming `ESTABLISHED` data segments, which carry the
    /// `ACK` bit per RFC 9293 Section 3.10.7.4), if timestamps are negotiated
    /// and the echoed value falls within this connection's elapsed lifetime.
    ///
    /// Callers must ensure `received_option` came from a segment with the `ACK`
    /// bit set (RFC 7323 Section 3.2).
    pub(super) fn rtt_sample(
        &self,
        now: I,
        received_option: Option<RxTimestampOption>,
    ) -> Option<Duration> {
        match (self, received_option) {
            (TimestampOptionState::Disabled, _) | (_, None) => None,
            (
                TimestampOptionState::Enabled { ts_recent: _, last_ack_sent: _, ts_val },
                Some(RxTimestampOption { ts_val: _, ts_echo_reply }),
            ) => ts_val.rtt_sample(now, ts_echo_reply),
        }
    }
}

#[cfg(test)]
mod test {
    use assert_matches::assert_matches;
    use test_case::test_case;

    use super::*;
    use netstack3_base::testutil::FakeInstant;

    #[test_case(Timestamp::new(0), Duration::ZERO, Duration::ZERO
        => Timestamp::new(0); "zero")]
    #[test_case(Timestamp::new(20), Duration::ZERO, Duration::ZERO
        => Timestamp::new(20); "offset")]
    #[test_case(Timestamp::new(0), Duration::from_millis(10), Duration::from_millis(15)
        => Timestamp::new(5); "elapsed_time")]
    #[test_case(Timestamp::new(20), Duration::from_millis(10), Duration::from_millis(15)
        => Timestamp::new(25); "offset_and_elapsed_time")]
    fn ts_val(
        offset: Timestamp<Milliseconds>,
        initialized_at: Duration,
        now: Duration,
    ) -> Timestamp<Milliseconds> {
        let initialized_at = FakeInstant::from(initialized_at);
        let now = FakeInstant::from(now);
        TimestampValueState { offset, initialized_at }.ts_val(now)
    }

    const INITIAL_ACK: SeqNum = SeqNum::new(1);
    const INITIAL_NOW: FakeInstant = FakeInstant { offset: Duration::from_secs(3) };
    const TS_VAL: TimestampValueState<FakeInstant> =
        TimestampValueState { offset: Timestamp::new(2), initialized_at: INITIAL_NOW };
    const THEIR_TS_VAL: Timestamp<Unitless> = Timestamp::new(4);
    const THEIR_RECENT_TS: RecentTimestamp<FakeInstant> =
        RecentTimestamp { value: THEIR_TS_VAL, updated_at: INITIAL_NOW };

    #[test_case(
        TimestampOptionNegotiationState::Disabled,
        None
        => TimestampOptionState::Disabled;
        "both_disabled"
    )]
    #[test_case(
        TimestampOptionNegotiationState::Disabled,
        Some(RxTimestampOption {ts_val: THEIR_TS_VAL, ts_echo_reply: Timestamp::new(0)})
        => TimestampOptionState::Disabled;
        "locally_disabled"
    )]
    #[test_case(
        TimestampOptionNegotiationState::Negotiating(TS_VAL),
        None
        => TimestampOptionState::Disabled;
        "remotely_disabled"
    )]
    #[test_case(
        TimestampOptionNegotiationState::Negotiating(TS_VAL),
        Some(RxTimestampOption {ts_val: THEIR_TS_VAL, ts_echo_reply: Timestamp::new(0)})
        => TimestampOptionState::Enabled {
            ts_recent: THEIR_RECENT_TS,
            last_ack_sent: INITIAL_ACK,
            ts_val: TS_VAL
        };
        "enabled"
    )]
    fn negotiation(
        locally_enabled: TimestampOptionNegotiationState<FakeInstant>,
        received_option: Option<RxTimestampOption>,
    ) -> TimestampOptionState<FakeInstant> {
        TimestampOptionState::negotiate(locally_enabled, received_option, INITIAL_ACK, INITIAL_NOW)
    }

    #[test_case(
        SeqNum::new(1),
        SeqNum::new(2),
        Timestamp::new(1),
        Timestamp::new(2),
        Duration::from_secs(1)
        => RecentTimestamp { value: Timestamp::new(1), updated_at: INITIAL_NOW };
        "ignore_update_if_seq_num_is_greater"
    )]
    #[test_case(
        SeqNum::new(1),
        SeqNum::new(0),
        Timestamp::new(1),
        Timestamp::new(0),
        Duration::from_secs(1)
        => RecentTimestamp { value: Timestamp::new(1), updated_at: INITIAL_NOW };
        "ignore_update_if_timestamp_is_earlier"
    )]
    #[test_case(
        SeqNum::new(1),
        SeqNum::new(0),
        Timestamp::new(1),
        Timestamp::new(0),
        PAWS_IDLE_THRESHOLD
        => RecentTimestamp { value: Timestamp::new(1), updated_at: INITIAL_NOW };
        "ignore_update_if_timestamp_is_earlier_at_idle_boundary"
    )]
    #[test_case(
        SeqNum::new(1),
        SeqNum::new(0),
        Timestamp::new(10),
        Timestamp::new(2),
        PAWS_IDLE_THRESHOLD + Duration::from_millis(1)
        => RecentTimestamp {
            value: Timestamp::new(2),
            updated_at: INITIAL_NOW + PAWS_IDLE_THRESHOLD + Duration::from_millis(1),
        };
        "refresh_outdated_ts_recent_when_seq_le_last_ack_sent"
    )]
    #[test_case(
        SeqNum::new(1),
        SeqNum::new(2),
        Timestamp::new(10),
        Timestamp::new(2),
        PAWS_IDLE_THRESHOLD + Duration::from_millis(1)
        => RecentTimestamp { value: Timestamp::new(10), updated_at: INITIAL_NOW };
        "do_not_refresh_outdated_ts_recent_when_out_of_order"
    )]
    #[test_case(
        SeqNum::new(1),
        SeqNum::new(0),
        Timestamp::new(1),
        Timestamp::new(1),
        Duration::from_secs(5)
        => RecentTimestamp {
            value: Timestamp::new(1),
            updated_at: INITIAL_NOW + Duration::from_secs(5),
        };
        "refresh_updated_at_when_timestamp_is_equal"
    )]
    #[test_case(
        SeqNum::new(1),
        SeqNum::new(0),
        Timestamp::new(1),
        Timestamp::new(2),
        Duration::from_secs(5)
        => RecentTimestamp {
            value: Timestamp::new(2),
            updated_at: INITIAL_NOW + Duration::from_secs(5),
        };
        "update_if_seq_num_is_less_than"
    )]
    #[test_case(
        SeqNum::new(1),
        SeqNum::new(1),
        Timestamp::new(1),
        Timestamp::new(2),
        Duration::from_secs(5)
        => RecentTimestamp {
            value: Timestamp::new(2),
            updated_at: INITIAL_NOW + Duration::from_secs(5),
        };
        "update_if_seq_num_is_equal"
    )]
    fn update_ts_recent(
        last_ack_sent: SeqNum,
        new_seq: SeqNum,
        ts_recent: Timestamp<Unitless>,
        new_ts: Timestamp<Unitless>,
        elapsed: Duration,
    ) -> RecentTimestamp<FakeInstant> {
        let mut state = TimestampOptionState::Enabled {
            last_ack_sent,
            ts_recent: RecentTimestamp { value: ts_recent, updated_at: INITIAL_NOW },
            ts_val: TS_VAL,
        };
        state.update_recent_timestamp(
            INITIAL_NOW + elapsed,
            new_seq,
            Some(RxTimestampOption { ts_val: new_ts, ts_echo_reply: Timestamp::new(0) }),
        );
        assert_matches!(
            state,
            TimestampOptionState::Enabled { ts_recent, .. } => ts_recent
        )
    }

    #[test_case(
        100, Some(100), Duration::ZERO, PawsReplayWindow::Zero
        => PawsCheckResult::Accept;
        "equal"
    )]
    #[test_case(
        100, Some(101), Duration::ZERO, PawsReplayWindow::Zero
        => PawsCheckResult::Accept;
        "newer"
    )]
    #[test_case(
        100, Some(99), Duration::ZERO, PawsReplayWindow::OneTick
        => PawsCheckResult::Accept;
        "one_tick_behind_accepted_with_one_tick_window"
    )]
    #[test_case(
        100, Some(99), Duration::ZERO, PawsReplayWindow::Zero
        => PawsCheckResult::Reject;
        "one_tick_behind_rejected_with_zero_window"
    )]
    #[test_case(
        100, Some(98), Duration::ZERO, PawsReplayWindow::OneTick
        => PawsCheckResult::Reject;
        "two_ticks_behind_rejected_with_one_tick_window"
    )]
    #[test_case(
        100, None, Duration::ZERO, PawsReplayWindow::Zero
        => PawsCheckResult::Accept;
        "missing_ts_opt_accepted"
    )]
    #[test_case(
        0, Some(u32::MAX), Duration::ZERO, PawsReplayWindow::OneTick
        => PawsCheckResult::Accept;
        "wrap_zero_one_tick_behind_one_tick_window"
    )]
    #[test_case(
        0, Some(u32::MAX), Duration::ZERO, PawsReplayWindow::Zero
        => PawsCheckResult::Reject;
        "wrap_zero_one_tick_behind_zero_window"
    )]
    #[test_case(
        0, Some(u32::MAX - 1), Duration::ZERO, PawsReplayWindow::OneTick
        => PawsCheckResult::Reject;
        "wrap_zero_two_ticks_behind_not_exempt"
    )]
    #[test_case(
        u32::MAX, Some(0), Duration::ZERO, PawsReplayWindow::Zero
        => PawsCheckResult::Accept;
        "wrap_u32_max_to_zero"
    )]
    #[test_case(
        0, Some(1 << 31), Duration::ZERO, PawsReplayWindow::Zero
        => PawsCheckResult::Accept;
        "half_space_boundary_accept"
    )]
    #[test_case(
        0, Some((1 << 31) + 1), Duration::ZERO, PawsReplayWindow::Zero
        => PawsCheckResult::Reject;
        "half_space_boundary_reject"
    )]
    #[test_case(
        100, Some(50), PAWS_IDLE_THRESHOLD, PawsReplayWindow::Zero
        => PawsCheckResult::Reject;
        "stale_at_idle_threshold"
    )]
    #[test_case(
        100, Some(50), PAWS_IDLE_THRESHOLD + Duration::from_millis(1), PawsReplayWindow::Zero
        => PawsCheckResult::Accept;
        "stale_past_idle_threshold"
    )]
    fn check_paws(
        ts_recent: u32,
        incoming_ts_val: Option<u32>,
        elapsed: Duration,
        replay_window: PawsReplayWindow,
    ) -> PawsCheckResult {
        let state = TimestampOptionState::Enabled {
            ts_recent: RecentTimestamp {
                value: Timestamp::new(ts_recent),
                updated_at: INITIAL_NOW,
            },
            last_ack_sent: INITIAL_ACK,
            ts_val: TS_VAL,
        };
        let rx_opt = incoming_ts_val.map(|ts_val| RxTimestampOption {
            ts_val: Timestamp::new(ts_val),
            ts_echo_reply: Timestamp::new(0),
        });
        state.check_paws(INITIAL_NOW + elapsed, rx_opt, replay_window)
    }

    #[test]
    fn check_paws_disabled() {
        assert_eq!(
            TimestampOptionState::<FakeInstant>::Disabled.check_paws(
                INITIAL_NOW,
                Some(RxTimestampOption {
                    ts_val: Timestamp::new(1),
                    ts_echo_reply: Timestamp::new(0),
                }),
                PawsReplayWindow::Zero,
            ),
            PawsCheckResult::Accept
        );
    }

    #[test]
    fn make_option_when_disabled() {
        assert_eq!(
            TimestampOptionNegotiationState::Disabled.make_option_for_syn(FakeInstant::default()),
            None
        );
        assert_eq!(
            TimestampOptionState::Disabled.make_option_for_ack(FakeInstant::default()),
            None
        );
        assert_eq!(
            TimestampOptionState::Disabled.make_option_for_non_ack(FakeInstant::default()),
            None
        );
    }

    #[test]
    fn make_option_when_enabled() {
        let ts_val = TimestampValueState {
            offset: Timestamp::new(10),
            initialized_at: FakeInstant { offset: Duration::from_millis(5) },
        };
        let now = FakeInstant { offset: Duration::from_millis(10) };

        assert_eq!(
            TimestampOptionNegotiationState::Negotiating(ts_val.clone()).make_option_for_syn(now),
            Some(TxTimestampOption {
                ts_val: Timestamp::new(15),
                ts_echo_reply: TS_ECHO_REPLY_FOR_NON_ACKS
            })
        );

        let state = TimestampOptionState::Enabled {
            ts_recent: THEIR_RECENT_TS,
            last_ack_sent: SeqNum::new(0),
            ts_val: ts_val,
        };
        assert_eq!(
            state.make_option_for_ack(now),
            Some(TxTimestampOption { ts_val: Timestamp::new(15), ts_echo_reply: THEIR_TS_VAL })
        );
        assert_eq!(
            state.make_option_for_non_ack(now),
            Some(TxTimestampOption {
                ts_val: Timestamp::new(15),
                ts_echo_reply: TS_ECHO_REPLY_FOR_NON_ACKS
            })
        );
    }

    #[test]
    fn rtt_sample_validation() {
        let t0 = FakeInstant { offset: Duration::from_secs(1) };
        let ts_val = TimestampValueState { offset: Timestamp::new(1000), initialized_at: t0 };
        let enabled = TimestampOptionState::Enabled {
            ts_recent: THEIR_RECENT_TS,
            last_ack_sent: SeqNum::new(1),
            ts_val: ts_val.clone(),
        };
        let now = t0 + Duration::from_millis(150);

        // Disabled or missing option returns None.
        assert_eq!(
            TimestampOptionState::Disabled.rtt_sample(
                now,
                Some(RxTimestampOption {
                    ts_val: THEIR_TS_VAL,
                    ts_echo_reply: Timestamp::new(1050),
                }),
            ),
            None
        );
        assert_eq!(enabled.rtt_sample(now, None), None);

        // TSecr from before initialized_at (sample > elapsed) returns None.
        assert_eq!(
            enabled.rtt_sample(
                now,
                Some(RxTimestampOption {
                    ts_val: THEIR_TS_VAL,
                    ts_echo_reply: Timestamp::new(999),
                }),
            ),
            None
        );

        // TSecr in the future returns None.
        assert_eq!(
            enabled.rtt_sample(
                now,
                Some(RxTimestampOption {
                    ts_val: THEIR_TS_VAL,
                    ts_echo_reply: Timestamp::new(1151),
                }),
            ),
            None
        );

        // Valid TSecr within [offset, offset + elapsed] returns the RTT.
        assert_eq!(
            enabled.rtt_sample(
                now,
                Some(RxTimestampOption {
                    ts_val: THEIR_TS_VAL,
                    ts_echo_reply: Timestamp::new(1050),
                }),
            ),
            Some(Duration::from_millis(100))
        );

        // Zero TSecr is valid when TSval has wrapped through 0 (modular u32).
        let wrapping = TimestampOptionState::Enabled {
            ts_recent: THEIR_RECENT_TS,
            last_ack_sent: SeqNum::new(1),
            ts_val: TimestampValueState {
                offset: Timestamp::new(u32::MAX - 50),
                initialized_at: t0,
            },
        };
        assert_eq!(
            wrapping.rtt_sample(
                t0 + Duration::from_millis(100),
                Some(RxTimestampOption { ts_val: THEIR_TS_VAL, ts_echo_reply: Timestamp::new(0) }),
            ),
            Some(Duration::from_millis(49))
        );

        // On a long-lived connection, TSecr samples up to Rto::MAX are accepted
        // and samples exceeding Rto::MAX are rejected.
        let long_lived_now = t0 + Rto::MAX.get() + Duration::from_secs(10);
        let at_max = ts_val.ts_val(t0 + Duration::from_secs(10));
        assert_eq!(
            enabled.rtt_sample(
                long_lived_now,
                Some(RxTimestampOption { ts_val: THEIR_TS_VAL, ts_echo_reply: at_max }),
            ),
            Some(Rto::MAX.get())
        );
        let over_max = ts_val.ts_val(t0 + Duration::from_secs(10) - Duration::from_millis(1));
        assert_eq!(
            enabled.rtt_sample(
                long_lived_now,
                Some(RxTimestampOption { ts_val: THEIR_TS_VAL, ts_echo_reply: over_max }),
            ),
            None
        );
    }
}
