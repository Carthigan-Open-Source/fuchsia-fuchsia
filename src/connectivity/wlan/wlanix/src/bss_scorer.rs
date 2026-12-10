// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_wlan_ieee80211 as fidl_ieee80211;
use fidl_fuchsia_wlan_sme as fidl_sme;
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use ieee80211::Bssid;
use std::cmp::max;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use wlan_common::bss::BssDescription;

/// 5GHz score bonus constants
const LOWER_RSSI_BOUND_FOR_5G_BONUS: i16 = -64; // Bonus tapers below this RSSI
const UPPER_RSSI_BOUND_FOR_5G_BONUS: i16 = -25; // Bonus tapers above this RSSI
const MAX_5G_PREFERENCE_BOOST: i16 = 20;
const TAPER_AMOUNT_FOR_5G_BONUS_PER_DBM_OUTSIDE_RANGE: i16 = 2;

/// Only connect failures that were RECENT_CONNECT_FAILURE_WINDOW from now would
/// contribute to score penalty.
const RECENT_CONNECT_FAILURE_WINDOW: zx::BootDuration = zx::BootDuration::from_minutes(5);

/// Only short disconnects that occurred within RECENT_DISCONNECT_WINDOW from now would
/// contribute to score penalty.
const RECENT_DISCONNECT_WINDOW: zx::BootDuration = zx::BootDuration::from_minutes(15);
/// Connections that last less than SHORT_CONNECT_DURATION before disconnecting are penalized.
const SHORT_CONNECT_DURATION: zx::BootDuration = zx::BootDuration::from_minutes(7);

/// The amount to decrease the score by for each failed connection attempt.
const SCORE_PENALTY_FOR_RECENT_CONNECT_FAILURE: i16 = 5;
/// Excessive recent connect failures warrant a higher penalty.
const THRESHOLD_EXCESSIVE_RECENT_CONNECT_FAILURES: usize = 5;
const SCORE_PENALTY_FOR_EXCESSIVE_RECENT_CONNECT_FAILURES: i16 = 10;
/// This penalty is much higher than for a general failure because we are not likely to succeed
/// on a retry.
const SCORE_PENALTY_FOR_RECENT_CREDENTIAL_REJECTED: i16 = 30;
/// The amount to decrease the score by for each recent short connection.
const SCORE_PENALTY_FOR_SHORT_CONNECTION: i16 = 20;

#[derive(Debug)]
struct RecentConnectFailure {
    timestamp: fasync::BootInstant,
    is_credential_rejected: bool,
}

/// BssScorer implements a subset of the scoring algorithm in wlancfg.
#[derive(Debug)]
pub(crate) struct BssScorer {
    inner: Arc<Mutex<BssScorerInner>>,
}

impl BssScorer {
    pub fn new() -> Self {
        Self { inner: Arc::new(Mutex::new(BssScorerInner::default())) }
    }

    pub fn report_connect_failure(&self, bssid: Bssid, connect_result: &fidl_sme::ConnectResult) {
        self.inner.lock().report_connect_failure(bssid, connect_result)
    }

    pub fn report_disconnect(
        &self,
        bssid: Bssid,
        disconnect_source: &fidl_sme::DisconnectSource,
        connected_duration: zx::BootDuration,
    ) {
        self.inner.lock().report_disconnect(bssid, disconnect_source, connected_duration)
    }

    pub fn score_bss(&self, bss_description: &BssDescription) -> i16 {
        self.inner.lock().score_bss(bss_description)
    }
}

#[derive(Debug, Default)]
struct BssScorerInner {
    recent_connect_failures: HashMap<Bssid, VecDeque<RecentConnectFailure>>,
    recent_short_disconnects: HashMap<Bssid, VecDeque<fasync::BootInstant>>,
}

impl BssScorerInner {
    pub fn report_connect_failure(
        &mut self,
        bssid: Bssid,
        connect_result: &fidl_sme::ConnectResult,
    ) {
        let now = fasync::BootInstant::now();
        let failure = RecentConnectFailure {
            timestamp: now,
            is_credential_rejected: connect_result.is_credential_rejected,
        };
        self.recent_connect_failures.entry(bssid).or_default().push_back(failure);
    }

    pub fn report_disconnect(
        &mut self,
        bssid: Bssid,
        disconnect_source: &fidl_sme::DisconnectSource,
        connected_duration: zx::BootDuration,
    ) {
        if matches!(disconnect_source, fidl_sme::DisconnectSource::User(_)) {
            return;
        }
        if connected_duration < SHORT_CONNECT_DURATION {
            let now = fasync::BootInstant::now();
            self.prune_expired_short_disconnects(now);
            self.recent_short_disconnects.entry(bssid).or_default().push_back(now);
        }
    }

    fn prune_expired_short_disconnects(&mut self, now: fasync::BootInstant) {
        let cutoff = now - RECENT_DISCONNECT_WINDOW;
        self.recent_short_disconnects.retain(|_, timestamps| {
            while timestamps.front().is_some_and(|&timestamp| timestamp < cutoff) {
                let _ = timestamps.pop_front();
            }
            !timestamps.is_empty()
        });
    }

    pub fn score_bss(&mut self, bss_description: &BssDescription) -> i16 {
        let mut score = bss_description.rssi_dbm as i16;
        if bss_description.channel.band == fidl_ieee80211::WlanBand::FiveGhz {
            score = score.saturating_add(calculate_5g_bonus(score));
        }
        score = score.saturating_sub(self.compute_connect_failure_penalty(bss_description.bssid));
        score = score.saturating_sub(self.compute_short_disconnect_penalty(bss_description.bssid));
        score
    }

    fn compute_connect_failure_penalty(&mut self, bssid: Bssid) -> i16 {
        let mut penalty: i16 = 0;
        if let Some(recent_connect_failures) = self.recent_connect_failures.get_mut(&bssid) {
            let now = fasync::BootInstant::now();
            // Remove connect failures that are no longer recent
            while let Some(failure) = recent_connect_failures.front() {
                if failure.timestamp >= now - RECENT_CONNECT_FAILURE_WINDOW {
                    break;
                }
                let _failure = recent_connect_failures.pop_front();
            }

            let mut non_credential_failure_count: usize = 0;
            for failure in recent_connect_failures {
                if failure.is_credential_rejected {
                    penalty = penalty.saturating_add(SCORE_PENALTY_FOR_RECENT_CREDENTIAL_REJECTED)
                } else {
                    non_credential_failure_count += 1;
                    if non_credential_failure_count <= THRESHOLD_EXCESSIVE_RECENT_CONNECT_FAILURES {
                        penalty = penalty.saturating_add(SCORE_PENALTY_FOR_RECENT_CONNECT_FAILURE);
                    } else {
                        penalty = penalty
                            .saturating_add(SCORE_PENALTY_FOR_EXCESSIVE_RECENT_CONNECT_FAILURES);
                    }
                }
            }
        }
        penalty
    }

    fn compute_short_disconnect_penalty(&mut self, bssid: Bssid) -> i16 {
        if self.recent_short_disconnects.is_empty() {
            return 0;
        }
        self.prune_expired_short_disconnects(fasync::BootInstant::now());
        let Some(recent_short_disconnects) = self.recent_short_disconnects.get(&bssid) else {
            return 0;
        };
        i16::try_from(recent_short_disconnects.len())
            .unwrap_or(i16::MAX)
            .saturating_mul(SCORE_PENALTY_FOR_SHORT_CONNECTION)
    }
}

fn calculate_5g_bonus(rssi: i16) -> i16 {
    // Determine "distance" (in dBm) the RSSI falls outside of the bonus range.
    let taper_rate = max(
        max(LOWER_RSSI_BOUND_FOR_5G_BONUS - rssi, 0),
        max(rssi - UPPER_RSSI_BOUND_FOR_5G_BONUS, 0),
    );
    // For each dBm outside bonus range, reduce bonus by the taper amount, down to a minimum of 0.
    max(0, MAX_5G_PREFERENCE_BOOST - (taper_rate * TAPER_AMOUNT_FOR_5G_BONUS_PER_DBM_OUTSIDE_RANGE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;
    use wlan_common::channel::{Bandwidth, Channel};
    use wlan_common::fake_bss_description;

    const BSSID: [u8; 6] = [1, 3, 3, 7, 4, 2];

    fn setup_test() -> (fasync::TestExecutor, BssScorer) {
        let exec = fasync::TestExecutor::new_with_fake_time();
        let bss_scorer = BssScorer::new();
        (exec, bss_scorer)
    }

    fn connect_failure() -> fidl_sme::ConnectResult {
        fidl_sme::ConnectResult {
            code: fidl_ieee80211::StatusCode::RejectedSequenceTimeout,
            is_credential_rejected: false,
            is_reconnect: false,
        }
    }

    fn fake_bss(rssi_dbm: i8) -> BssDescription {
        fake_bss_description!(Open, bssid: BSSID, rssi_dbm: rssi_dbm)
    }

    fn fake_5ghz_bss(rssi_dbm: i8) -> BssDescription {
        fake_bss_description!(
            Open,
            bssid: BSSID,
            channel: Channel::new(44, Bandwidth::Cbw40, fidl_ieee80211::WlanBand::FiveGhz),
            rssi_dbm: rssi_dbm,
        )
    }

    #[fuchsia::test]
    fn test_score_without_penalty() {
        let (_exec, bss_scorer) = setup_test();
        let score = bss_scorer.score_bss(&fake_bss(-50));
        assert_eq!(score, -50);
    }

    #[test]
    fn test_score_without_executor_or_penalties() {
        let bss_scorer = BssScorer::new();
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -50);
    }

    #[fuchsia::test]
    fn test_score_with_one_connect_failure() {
        let (_exec, bss_scorer) = setup_test();
        bss_scorer.report_connect_failure(Bssid::from(BSSID), &connect_failure());
        let score = bss_scorer.score_bss(&fake_bss(-50));
        assert_eq!(score, -55);
    }

    #[fuchsia::test]
    fn test_score_with_one_recent_credential_rejected_connect_failure() {
        let (_exec, bss_scorer) = setup_test();
        bss_scorer.report_connect_failure(
            Bssid::from(BSSID),
            &fidl_sme::ConnectResult { is_credential_rejected: true, ..connect_failure() },
        );
        let score = bss_scorer.score_bss(&fake_bss(-50));
        assert_eq!(score, -80);
    }

    #[fuchsia::test]
    fn test_score_with_excessive_connect_failures() {
        let (_exec, bss_scorer) = setup_test();
        for _i in 0..8 {
            bss_scorer.report_connect_failure(Bssid::from(BSSID), &connect_failure());
        }
        let score = bss_scorer.score_bss(&fake_bss(-50));
        assert_eq!(score, -105);
    }

    #[fuchsia::test]
    fn test_connect_failure_eviction() {
        let (exec, bss_scorer) = setup_test();
        // Two connect failures at the 0th second mark.
        bss_scorer.report_connect_failure(Bssid::from(BSSID), &connect_failure());
        bss_scorer.report_connect_failure(Bssid::from(BSSID), &connect_failure());
        exec.set_fake_time(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(
            300,
        )));
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -60);
        bss_scorer.report_connect_failure(Bssid::from(BSSID), &connect_failure());
        // At 300th second mark, three connect failures are considered as recent.
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -65);

        exec.set_fake_time(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(1)));
        // At 301th second mark, the two connect failures from the 0th second mark are
        // evicted, leaving one recent connect failure.
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -55);
    }

    #[fuchsia::test]
    fn test_connect_failure_eviction_across_suspend() {
        let (exec, bss_scorer) = setup_test();
        bss_scorer.report_connect_failure(Bssid::from(BSSID), &connect_failure());

        // Simulate suspend advancing only the boot clock up to the window boundary.
        exec.set_fake_boot_to_mono_offset(RECENT_CONNECT_FAILURE_WINDOW);
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -55);

        // One second past the window on the boot clock, the failure is evicted even though
        // monotonic time has not advanced.
        exec.set_fake_boot_to_mono_offset(
            RECENT_CONNECT_FAILURE_WINDOW + zx::BootDuration::from_seconds(1),
        );
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -50);
    }

    #[fuchsia::test]
    fn test_connect_failure_penalty_overflow() {
        let (_exec, bss_scorer) = setup_test();
        for _i in 0..1100 {
            bss_scorer.report_connect_failure(
                Bssid::from(BSSID),
                &fidl_sme::ConnectResult { is_credential_rejected: true, ..connect_failure() },
            );
        }
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), i16::MIN);
    }

    fn ap_disconnect() -> fidl_sme::DisconnectSource {
        fidl_sme::DisconnectSource::Ap(fidl_sme::DisconnectCause {
            mlme_event_name: fidl_sme::DisconnectMlmeEventName::DeauthenticateIndication,
            reason_code: fidl_ieee80211::ReasonCode::UnspecifiedReason,
        })
    }

    fn mlme_disconnect() -> fidl_sme::DisconnectSource {
        fidl_sme::DisconnectSource::Mlme(fidl_sme::DisconnectCause {
            mlme_event_name: fidl_sme::DisconnectMlmeEventName::DisassociateIndication,
            reason_code: fidl_ieee80211::ReasonCode::LeavingNetworkDeauth,
        })
    }

    #[test_case(ap_disconnect(), zx::BootDuration::from_seconds(10), -70; "ap short disconnect")]
    #[test_case(
        mlme_disconnect(),
        SHORT_CONNECT_DURATION - zx::BootDuration::from_seconds(1),
        -70;
        "mlme short disconnect just below threshold"
    )]
    #[test_case(
        fidl_sme::DisconnectSource::User(fidl_sme::UserDisconnectReason::Unknown),
        zx::BootDuration::from_seconds(10),
        -50;
        "user short disconnect ignored"
    )]
    #[test_case(ap_disconnect(), SHORT_CONNECT_DURATION, -50; "disconnect at threshold ignored")]
    #[test_case(
        ap_disconnect(),
        SHORT_CONNECT_DURATION + zx::BootDuration::from_seconds(60),
        -50;
        "long disconnect ignored"
    )]
    #[fuchsia::test(add_test_attr = false)]
    fn test_score_with_single_disconnect(
        disconnect_source: fidl_sme::DisconnectSource,
        connected_duration: zx::BootDuration,
        expected_score: i16,
    ) {
        let (_exec, bss_scorer) = setup_test();
        bss_scorer.report_disconnect(Bssid::from(BSSID), &disconnect_source, connected_duration);
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), expected_score);
    }

    #[fuchsia::test]
    fn test_score_with_multiple_short_disconnects() {
        let (_exec, bss_scorer) = setup_test();
        for _ in 0..3 {
            bss_scorer.report_disconnect(
                Bssid::from(BSSID),
                &ap_disconnect(),
                zx::BootDuration::from_seconds(10),
            );
        }
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -110);
    }

    #[fuchsia::test]
    fn test_short_disconnect_eviction() {
        let (exec, bss_scorer) = setup_test();
        bss_scorer.report_disconnect(
            Bssid::from(BSSID),
            &ap_disconnect(),
            zx::BootDuration::from_seconds(10),
        );
        exec.set_fake_time(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_minutes(
            15,
        )));
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -70);

        bss_scorer.report_disconnect(
            Bssid::from(BSSID),
            &ap_disconnect(),
            zx::BootDuration::from_seconds(10),
        );
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -90);

        exec.set_fake_time(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(1)));
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -70);
    }

    #[fuchsia::test]
    fn test_short_disconnect_eviction_across_suspend() {
        let (exec, bss_scorer) = setup_test();
        bss_scorer.report_disconnect(
            Bssid::from(BSSID),
            &ap_disconnect(),
            zx::BootDuration::from_seconds(10),
        );

        exec.set_fake_boot_to_mono_offset(RECENT_DISCONNECT_WINDOW);
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -70);

        exec.set_fake_boot_to_mono_offset(
            RECENT_DISCONNECT_WINDOW + zx::BootDuration::from_seconds(1),
        );
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -50);
        assert!(bss_scorer.inner.lock().recent_short_disconnects.is_empty());
    }

    #[fuchsia::test]
    fn test_short_disconnect_pruned_on_report_without_scoring() {
        let (exec, bss_scorer) = setup_test();
        let old_bssid = Bssid::from([9, 8, 7, 6, 5, 4]);
        bss_scorer.report_disconnect(
            old_bssid,
            &ap_disconnect(),
            zx::BootDuration::from_seconds(10),
        );

        exec.set_fake_boot_to_mono_offset(
            RECENT_DISCONNECT_WINDOW + zx::BootDuration::from_seconds(1),
        );
        bss_scorer.report_disconnect(
            Bssid::from(BSSID),
            &ap_disconnect(),
            zx::BootDuration::from_seconds(10),
        );

        let inner = bss_scorer.inner.lock();
        assert!(!inner.recent_short_disconnects.contains_key(&old_bssid));
        assert_eq!(
            inner.recent_short_disconnects.get(&Bssid::from(BSSID)).map(VecDeque::len),
            Some(1)
        );
    }

    #[fuchsia::test]
    fn test_short_disconnect_penalty_overflow() {
        let (_exec, bss_scorer) = setup_test();
        for _ in 0..2000 {
            bss_scorer.report_disconnect(
                Bssid::from(BSSID),
                &ap_disconnect(),
                zx::BootDuration::from_seconds(10),
            );
        }
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), i16::MIN);
    }

    #[fuchsia::test]
    fn test_combined_connect_failure_and_short_disconnect_penalty() {
        let (_exec, bss_scorer) = setup_test();
        bss_scorer.report_connect_failure(Bssid::from(BSSID), &connect_failure());
        bss_scorer.report_disconnect(
            Bssid::from(BSSID),
            &ap_disconnect(),
            zx::BootDuration::from_seconds(10),
        );
        assert_eq!(bss_scorer.score_bss(&fake_bss(-50)), -75);
    }

    #[test_case(LOWER_RSSI_BOUND_FOR_5G_BONUS, MAX_5G_PREFERENCE_BOOST; "at lower bound")]
    #[test_case(LOWER_RSSI_BOUND_FOR_5G_BONUS + 1, MAX_5G_PREFERENCE_BOOST; "above lower bound")]
    #[test_case(UPPER_RSSI_BOUND_FOR_5G_BONUS - 1, MAX_5G_PREFERENCE_BOOST; "below upper bound")]
    #[test_case(UPPER_RSSI_BOUND_FOR_5G_BONUS, MAX_5G_PREFERENCE_BOOST; "at upper bound")]
    #[test_case(
        LOWER_RSSI_BOUND_FOR_5G_BONUS - 1,
        MAX_5G_PREFERENCE_BOOST - TAPER_AMOUNT_FOR_5G_BONUS_PER_DBM_OUTSIDE_RANGE;
        "1 dbm below lower bound"
    )]
    #[test_case(
        LOWER_RSSI_BOUND_FOR_5G_BONUS - 2,
        MAX_5G_PREFERENCE_BOOST - (2 * TAPER_AMOUNT_FOR_5G_BONUS_PER_DBM_OUTSIDE_RANGE);
        "2 dbm below lower bound"
    )]
    #[test_case(LOWER_RSSI_BOUND_FOR_5G_BONUS - 10, 0; "tapered to zero below lower bound")]
    #[test_case(LOWER_RSSI_BOUND_FOR_5G_BONUS - 20, 0; "clamped at zero far below lower bound")]
    #[test_case(
        UPPER_RSSI_BOUND_FOR_5G_BONUS + 1,
        MAX_5G_PREFERENCE_BOOST - TAPER_AMOUNT_FOR_5G_BONUS_PER_DBM_OUTSIDE_RANGE;
        "1 dbm above upper bound"
    )]
    #[test_case(
        UPPER_RSSI_BOUND_FOR_5G_BONUS + 2,
        MAX_5G_PREFERENCE_BOOST - (2 * TAPER_AMOUNT_FOR_5G_BONUS_PER_DBM_OUTSIDE_RANGE);
        "2 dbm above upper bound"
    )]
    #[test_case(UPPER_RSSI_BOUND_FOR_5G_BONUS + 10, 0; "tapered to zero above upper bound")]
    #[test_case(UPPER_RSSI_BOUND_FOR_5G_BONUS + 20, 0; "clamped at zero far above upper bound")]
    #[fuchsia::test(add_test_attr = false)]
    fn test_calculate_5g_bonus(rssi: i16, expected_bonus: i16) {
        assert_eq!(calculate_5g_bonus(rssi), expected_bonus);
    }

    #[fuchsia::test]
    fn test_score_prefers_strong_5ghz_over_2ghz() {
        let (_exec, bss_scorer) = setup_test();
        assert_eq!(bss_scorer.score_bss(&fake_5ghz_bss(-50)), -30);
        assert_eq!(bss_scorer.score_bss(&fake_bss(-40)), -40);
    }

    #[fuchsia::test]
    fn test_score_5ghz_with_short_disconnect_penalty() {
        let (_exec, bss_scorer) = setup_test();
        bss_scorer.report_disconnect(
            Bssid::from(BSSID),
            &ap_disconnect(),
            zx::BootDuration::from_seconds(10),
        );
        // -50 RSSI + 20 5GHz bonus - 20 short disconnect penalty = -50
        assert_eq!(bss_scorer.score_bss(&fake_5ghz_bss(-50)), -50);
    }
}
