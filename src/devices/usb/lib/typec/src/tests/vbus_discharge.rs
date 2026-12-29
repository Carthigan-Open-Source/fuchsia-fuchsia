// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use crate::power::{DesiredHw, RoleTarget};

/// Verifies that `handle_vbus_change` debounces `vSafe0V` when residual discharge is armed in
/// `Unattached` (including while `Disabled`) or `AttachWait.SRC`, holds the wake lease across the
/// debounce, disarms VBUS discharge before `on_vsafe0v` (calling `on_vsafe0v` only in
/// `Unattached`), cancels the timer when VBUS rises or on entering `AttachWait.SNK`, and starts
/// none when discharge is disarmed.
#[fuchsia::test(logging = false)]
fn test_handle_vbus_change_vsafe0v_debounce_and_cancellation() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const VSAFE0V_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEB).with_vsafe0v_debounce(VSAFE0V_DEB)
    });
    let arm_unattached_discharge = |h: &mut FakeTimeHarness| {
        h.tcpc.set_cc(OPEN);
        h.tcpc.set_vsafe0v(false);
        h.sync(None).unwrap();
        assert!(h.tcpc.is_vbus_discharge_armed());
        h.tcpc.clear_events();
    };

    // 1. When VBUS is not at `vSafe0V` or discharge was never armed, no debounce starts.
    h.tcpc.set_vsafe0v(false);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_busy());
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_busy());
    assert!(h.tcpc.discharge_writes().is_empty());
    assert!(h.tcpc.events().is_empty());

    // 2. `vSafe0V` in `Unattached` with discharge armed holds the wake lease across the debounce,
    // re-verifies `is_vbus_safe0v()`, and calls `on_vsafe0v` once the disarm write succeeds.
    arm_unattached_discharge(&mut h);
    h.tcpc.set_vsafe0v(true);
    h.tcpc.hw().faults.discharge = Fault::Always;
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(VSAFE0V_DEB);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.events().is_empty());
    h.tcpc.hw().faults.discharge = Fault::Ok;

    let (lease, lease_peer) = zx::EventPair::create();
    h.vbus_alert(Some(lease)).unwrap();
    assert!(h.tcpc.is_busy());
    assert_eq!(h.tcpc.active_debounce_direction(), None);
    assert!(!is_lease_closed(&lease_peer));
    h.advance_to_expiry(VSAFE0V_DEB);
    assert!(!h.tcpc.is_busy());
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true, false]);
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: true }]);
    h.tcpc.clear_events();
    h.tcpc.clear_discharge_writes();

    // 3. Transient `vSafe0V` that rises above 0.8V during debounce keeps discharge armed,
    // re-issues `write_vbus_discharge(true)` for a fresh edge on TCPCI `ForceDischarge`
    // controllers so the stopped bleed load resumes, and does not call `on_vsafe0v`.
    arm_unattached_discharge(&mut h);
    assert!(h.tcpc.hw().hw_discharge_bleeding);
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_busy());
    h.tcpc.set_vsafe0v(false);
    h.advance_to_expiry(VSAFE0V_DEB);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.hw().hw_discharge_bleeding);
    assert_eq!(h.tcpc.discharge_writes(), vec![true, true]);
    assert!(h.tcpc.events().is_empty());

    // 3b. A VBUS-change alert while VBUS is back above `vSafe0V` cancels a pending `vSafe0V`
    // timer immediately, re-arms discharge, and avoids passing the noise filter; an `is_vbus_safe0v`
    // error at expiry leaves discharge armed without calling `on_vsafe0v`.
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    h.tcpc.hw().faults.vsafe0v = Fault::Once;
    h.advance_to_expiry(VSAFE0V_DEB);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.events().is_empty());

    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    h.tcpc.set_vsafe0v(false);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(h.tcpc.hw().hw_discharge_bleeding);
    assert_eq!(h.tcpc.discharge_writes(), vec![true, true, true]);
    assert!(!h.advance(VSAFE0V_DEB));

    // 4. Entering `AttachWait.SNK` while the `vSafe0V` debounce is in flight disarms discharge
    // and cancels the `vSafe0V` timer so `on_vsafe0v` does not fire.
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(!h.tcpc.is_vsafe0v_timer_active());
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Sink, lease: false }]
    );
    h.cancel_scope();
    drop(h);

    // 5. In `AttachWait.SRC` with residual discharge armed (e.g. unsupported `Ra/Ra` held in
    // `AttachWait.SRC`), `vSafe0V` disarms residual discharge without invoking `on_vsafe0v`.
    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEB).with_vsafe0v_debounce(VSAFE0V_DEB)
    });
    arm_unattached_discharge(&mut h);
    h.cc_alert(SRC_RA_RA, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(VSAFE0V_DEB);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true, false]);
    assert!(h.tcpc.events().is_empty());
    h.cancel_scope();
    drop(h);

    // 6. When discharge is not armed, no `vSafe0V` debounce starts in `AttachWait.SRC` (where
    // `vSafe0V` qualifies the attach instead), `Attached.SRC`, or `Disabled`.
    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEB).with_vsafe0v_debounce(VSAFE0V_DEB)
    });
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!h.tcpc.is_busy());
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_busy());
    h.set_enabled(false, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_busy());
    h.tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Vsafe0v { .. }), 0);
}

/// Verifies that duplicate `vSafe0V` alerts while a `vSafe0V` debounce is already running neither
/// reset the countdown nor drop an existing wake lease when called with `None`.
#[fuchsia::test]
fn test_duplicate_vsafe0v_alerts_preserve_countdown_and_wake_lease() {
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(50);
    const DUPLICATE_ALERT_AT: zx::BootDuration = zx::BootDuration::from_millis(20);
    const REMAINING: zx::BootDuration = zx::BootDuration::from_nanos(
        VSAFE0V_DEBOUNCE.into_nanos() - DUPLICATE_ALERT_AT.into_nanos(),
    );

    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_vsafe0v_debounce(VSAFE0V_DEBOUNCE));

    // Case 1: duplicate `handle_vbus_change(None)` keeps `lease1` open and fires at `t = 50ms`.
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();
    h.tcpc.set_vsafe0v(true);
    let (lease1, peer1) = zx::EventPair::create();
    h.vbus_alert(Some(lease1)).unwrap();

    assert!(!h.advance(DUPLICATE_ALERT_AT));
    h.vbus_alert(None).unwrap();
    assert!(!is_lease_closed(&peer1));

    h.advance_to_expiry(REMAINING);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: true }]);
    h.tcpc.clear_events();

    // Case 2: duplicate `handle_vbus_change(Some(lease2))` replaces `lease1` immediately without
    // extending the original deadline.
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();
    h.tcpc.set_vsafe0v(true);
    let (lease1, peer1) = zx::EventPair::create();
    h.vbus_alert(Some(lease1)).unwrap();

    assert!(!h.advance(DUPLICATE_ALERT_AT));
    let (lease2, peer2) = zx::EventPair::create();
    h.vbus_alert(Some(lease2)).unwrap();
    assert!(is_lease_closed(&peer1));
    assert!(!is_lease_closed(&peer2));

    assert!(h.advance(REMAINING));
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: true }]);
}

/// Verifies that the actor arms VBUS discharge after a detach (and after a bounced attach) unless
/// VBUS is already at `vSafe0V`, disarms it on `AttachWait` without redundant writes, and
/// invalidates cached confirmation when the hardware write fails.
#[fuchsia::test(logging = false)]
fn test_vbus_discharge_policy() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const PD_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const VSAFE0V_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEB).with_pd_debounce(PD_DEB).with_vsafe0v_debounce(VSAFE0V_DEB)
    });
    let attach = |h: &mut FakeTimeHarness| {
        h.cc_alert(SNK_CC1, None).unwrap();
        h.advance_to_expiry(CC_DEB);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    };
    let detach = |h: &mut FakeTimeHarness| {
        h.tcpc.set_cc(OPEN);
        h.tcpc.set_vbus_present(false);
        h.vbus_alert(None).unwrap();
        h.tcpc.set_vbus_present(true);
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    };

    // 1. `AttachWait.SNK` disarms discharge; detaching with residual VBUS arms it once and
    // `on_unattached` does not re-arm it.
    h.tcpc.set_vsafe0v(false);
    attach(&mut h);
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    detach(&mut h);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![false, true]);
    h.tcpc.clear_discharge_writes();

    // 2. An attach that bounces back to `Unattached` with residual VBUS re-arms discharge.
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(PD_DEB);
    assert!(h.tcpc.typec_state().is_unattached());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![false, true]);
    h.tcpc.clear_discharge_writes();

    // 3. Detaching with VBUS already at `vSafe0V` leaves discharge disarmed without redundant
    // `false` writes once discharge is already recorded as disarmed.
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(VSAFE0V_DEB);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.clear_discharge_writes();
    attach(&mut h);
    detach(&mut h);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.discharge_writes().is_empty());

    // 4. A failed arm write leaves `is_vbus_discharge_armed()` false while invalidating the prior
    // `Disabled` cache entry, so the next `AttachWait.SNK` still writes `false`.
    h.tcpc.set_vsafe0v(false);
    attach(&mut h);
    h.tcpc.hw().faults.discharge = Fault::Always;
    detach(&mut h);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.discharge_writes().is_empty());
    h.sync(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.hw().faults.discharge = Fault::Ok;
    h.tcpc.clear_discharge_writes();

    // 5. Sink VBUS loss with `Rp` still asserted detaches to `Unattached` (even if closing the
    // sink path fails), which starts discharge, and re-entering `AttachWait.SNK` stops it again.
    attach(&mut h);
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    h.tcpc.clear_discharge_writes();
    h.tcpc.hw().faults.sink = Fault::Always;
    h.tcpc.set_vbus_present(false);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(CC_DEB);
    h.tcpc.hw().faults.sink = Fault::Ok;
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true, false]);
}

/// Verifies that recovering from a `CC_STATUS` read error at the end of `tCCDebounce`, while a
/// Source still supplies VBUS, neither closes the sink path (`DisableSinkVbus` would discharge that
/// VBUS) nor starts VBUS discharge, and re-detects the partner.
#[fuchsia::test(logging = false)]
fn test_attach_read_error_recovery_keeps_live_vbus() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_cc_debounce(CC_DEB));
    h.tcpc.set_vsafe0v(false);
    h.tcpc.set_vbus_present(true);

    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    h.tcpc.clear_discharge_writes();
    h.tcpc.clear_sink_writes();

    h.tcpc.hw().faults.cc_read = Fault::Once;
    h.advance_to_expiry(CC_DEB);
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(!h.tcpc.discharge_writes().contains(&true));
    assert_eq!(h.tcpc.sink_writes(), vec![true]);
}

/// Verifies that `with_discharge_timeout` stops an armed `Unattached` VBUS discharge when
/// `vSafe0V` never arrives (without extending the deadline across intermediate `AttachWait.SRC`
/// bounces) and increments `discharge_timeout_count`.
#[fuchsia::test(logging = false)]
fn test_unattached_discharge_timeout_stops_discharge() {
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);
    const BOUNCE_AT: zx::BootDuration = zx::BootDuration::from_millis(200);
    const REMAINING: zx::BootDuration =
        zx::BootDuration::from_nanos(DISCHARGE_TIMEOUT.into_nanos() - BOUNCE_AT.into_nanos());

    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");

    // Bouncing through `AttachWait.SRC` and back to `Unattached` while discharge stays armed keeps
    // the original `DISCHARGE_TIMEOUT` deadline instead of restarting a fresh 650ms window.
    assert!(!h.advance(BOUNCE_AT));
    h.cc_alert(SRC_RA_RA, None).unwrap();
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.advance_to_expiry(REMAINING);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 1);
}

/// Verifies that stopping VBUS discharge on `discharge_timeout` runs `on_vsafe0v` when VBUS
/// reaches `vSafe0V`, or drops the in-flight `vSafe0V` timer and releases its lease when VBUS
/// bounced above `vSafe0V`.
#[fuchsia::test(logging = false)]
fn test_discharge_timeout_with_inflight_vsafe0v_timer() {
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    // VBUS reaches `vSafe0V` this long before the discharge timeout, inside the debounce window.
    const VSAFE0V_LEAD: zx::BootDuration = zx::BootDuration::from_millis(50);

    for bounced_above in [false, true] {
        let mut h = FakeTimeHarness::new(OPEN, |p| {
            p.with_discharge_timeout(DISCHARGE_TIMEOUT).with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
        });
        h.tcpc.set_vsafe0v(false);
        h.sync(None).unwrap();
        assert!(h.tcpc.is_vbus_discharge_armed());
        h.tcpc.clear_events();

        assert!(!h.advance(DISCHARGE_TIMEOUT - VSAFE0V_LEAD));
        h.tcpc.set_vsafe0v(true);
        let (lease, observer) = zx::EventPair::create();
        h.vbus_alert(Some(lease)).unwrap();
        assert!(h.tcpc.is_busy());
        assert_eq!(h.tcpc.pending_timer(), "vsafe0v");

        if bounced_above {
            h.tcpc.set_vsafe0v(false);
        }
        assert!(h.advance(VSAFE0V_LEAD));
        assert!(!h.tcpc.is_vbus_discharge_armed());
        assert!(!h.tcpc.is_busy());
        assert_eq!(h.tcpc.pending_timer(), "none");
        assert!(is_lease_closed(&observer));
        if bounced_above {
            assert!(h.tcpc.events().is_empty());
        } else {
            assert_eq!(h.tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: true }]);
            assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 0);
            assert!(!h.advance(VSAFE0V_DEBOUNCE));
            assert_eq!(h.tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: true }]);
        }
        h.cancel_scope();
    }
}

/// Verifies that retaining an active `vSafe0V` timer preserves its existing wake lease when a
/// follow-up alert passes an un-duplicatable handle instead of clearing the slot's lease to `None`.
#[fuchsia::test(logging = false)]
fn test_vsafe0v_retain_preserves_existing_lease_when_duplication_fails() {
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(20);
    const HALF_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_vsafe0v_debounce(VSAFE0V_DEBOUNCE));
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();

    let (initial_lease, observer) = zx::EventPair::create();
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(Some(initial_lease)).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    assert!(!is_lease_closed(&observer));

    assert!(!h.advance(HALF_DEBOUNCE));
    let (raw_lease, _raw_peer) = zx::EventPair::create();
    let non_dup_lease = raw_lease.replace_handle(zx::Rights::TRANSFER).unwrap();
    h.tcpc.clear_events();
    h.vbus_alert(Some(non_dup_lease)).unwrap();
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(HALF_DEBOUNCE);
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: true }]);
    assert!(is_lease_closed(&observer));
}

/// Verifies that `Attached.SRC` will not commit while the VBUS sink path remains open: a transient
/// `write_vbus_sink(false)` failure on `AttachWait.SRC` is retried at attach, and a persistent
/// failure holds the partner in `AttachWait.SRC`.
#[fuchsia::test(logging = false)]
async fn test_source_attach_requires_closed_sink_path() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);

    // Hold a failed Sink attach so the sink path stays open in `AttachWait.SNK`.
    tcpc.hw().faults.attach = Fault::Always;
    tcpc.set_cc(SNK_CC1);
    assert!(tcpc.sync_initial_state(None).await.is_err());
    tcpc.hw().faults.attach = Fault::Ok;
    assert_eq!(tcpc.sink_writes(), vec![true]);

    // Persistent `write_vbus_sink(false)` failure holds the Source partner in `AttachWait.SRC`
    // and invalidates the cached `vbus_sink` state.
    tcpc.clear_sink_writes();
    tcpc.set_vsafe0v(true);
    tcpc.hw().faults.sink = Fault::Always;
    tcpc.set_cc(SRC_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    // Leaving `AttachWait.SNK` (`STATIC_RD`) enters `Unattached.SRC` and starts DRP toggling so
    // the TCPC then reports `SRC_CC1` on the next alert.
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert!(tcpc.sink_writes().is_empty());

    // Unplugging while `faults.sink = Fault::Once` fails `Unattached`'s close still succeeds at
    // Source attach once the bus recovers.
    tcpc.hw().faults.sink = Fault::Once;
    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.sink_writes().is_empty());
    tcpc.set_cc(SRC_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.sink_writes(), vec![false]);
}

/// Verifies that cancelling the actor scope while idle clears `discharge_timer` so
/// `pending_timer` returns to `"none"`.
#[fuchsia::test]
fn test_scope_cancel_clears_discharge_timer() {
    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_discharge_timeout(DEFAULT_DISCHARGE_TIMEOUT));
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    h.cancel_scope();
    assert_eq!(h.tcpc.pending_timer(), "none");
}

/// Verifies that a fresh port whose sink path has never been written explicitly closes the sink
/// path (`write_vbus_sink(false)`) before committing `Attached.SRC` (TCPCI Rev 2.0 Ver 1.3 Table
/// 4-27) and holds the partner if closing fails.
#[fuchsia::test(logging = false)]
async fn test_fresh_source_attach_closes_unsynced_sink_path() {
    let scope = fasync::Scope::new();

    // Direct cold Source attach without an earlier `Unattached` or Sink session writes `false`.
    let fresh = FakeTcpc::new(&scope, OPEN);
    fresh.set_vsafe0v(true);
    fresh.set_cc(SRC_CC1);
    fresh.handle_cc_status(None).await.unwrap();
    fresh.wait_for_debounce().await;
    assert_eq!(fresh.typec_state(), TypecState::AttachedSrc);
    assert_eq!(fresh.sink_writes(), vec![false]);

    // Persistent failure holds the Source partner in `AttachWait.SRC` with no confirmed sink write.
    let held_fresh = FakeTcpc::new(&scope, OPEN);
    held_fresh.set_vsafe0v(true);
    held_fresh.hw().faults.sink = Fault::Always;
    held_fresh.set_cc(SRC_CC1);
    held_fresh.handle_cc_status(None).await.unwrap();
    held_fresh.wait_for_debounce().await;
    assert_eq!(held_fresh.typec_state(), TypecState::AttachWaitSrc);
    assert!(held_fresh.hold_reason().is_some());
    assert!(held_fresh.sink_writes().is_empty());
}

/// Verifies that `discharge_timer` holds a duplicated wake lease across the bound, drops the
/// timer without looping when `write_vbus_discharge(false)` fails, and handles an `is_vbus_safe0v`
/// read error by stopping discharge.
#[fuchsia::test(logging = false)]
fn test_discharge_timeout_error_paths_and_wake_lease() {
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);

    {
        let mut h = FakeTimeHarness::new(OPEN, |p| p.with_discharge_timeout(DISCHARGE_TIMEOUT));
        h.tcpc.set_vsafe0v(false);
        let (boot_lease, boot_observer) = zx::EventPair::create();
        h.sync(Some(boot_lease)).unwrap();
        assert!(h.tcpc.is_vbus_discharge_armed());
        assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
        // `discharge_timer` keeps the duplicated wake lease alive until the timeout fires.
        assert!(!is_lease_closed(&boot_observer));

        // 1. Disarm fails at `DISCHARGE_TIMEOUT`: discharge stays armed, the wake lease is
        // released, and the actor stops without re-arming `discharge_timer`.
        h.tcpc.hw().faults.discharge = Fault::Always;
        assert!(h.advance(DISCHARGE_TIMEOUT));
        assert!(h.tcpc.is_vbus_discharge_armed());
        assert_eq!(h.tcpc.pending_timer(), "none");
        assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 0);
        assert!(is_lease_closed(&boot_observer));
        h.cancel_scope();
    }

    // 2. An `is_vbus_safe0v` read error still stops discharge and counts without `on_vsafe0v`.
    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.clear_events();
    h.tcpc.hw().faults.vsafe0v = Fault::Once;
    assert!(h.advance(DISCHARGE_TIMEOUT));
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 1);
    assert!(h.tcpc.events().is_empty());
    h.cancel_scope();
}

/// Verifies that when `handle_vbus_change` observes `vSafe0V` in `AttachWait.SRC (WaitingForVbus)`
/// and `CC_STATUS` simultaneously re-evaluates into `AttachWait.SRC` (either held on `Ra/Ra` or
/// restarting `tCCDebounce` on a pin swap) while residual discharge is armed, `vsafe0v_timer`
/// starts with the wake lease and disarms discharge without calling `on_vsafe0v`.
#[fuchsia::test]
fn test_waiting_for_vbus_src_reevaluation_arms_vsafe0v_timer() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(20);

    for (next_cc, expected_timer_before_vsafe0v) in [(SRC_RA_RA, "vsafe0v"), (SRC_CC2, "cc_attach")]
    {
        let mut h = FakeTimeHarness::new(OPEN, |p| {
            p.with_cc_debounce(CC_DEBOUNCE).with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
        });
        h.tcpc.set_vsafe0v(false);
        h.sync(None).unwrap();
        assert!(h.tcpc.is_vbus_discharge_armed());

        // Enter `AttachWait.SRC (WaitingForVbus)` with residual VBUS discharge still armed.
        h.cc_alert(SRC_CC1, None).unwrap();
        assert!(h.advance(CC_DEBOUNCE));
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
        assert_eq!(h.tcpc.pending_timer(), "none");
        assert!(h.tcpc.is_vbus_discharge_armed());

        // `vSafe0V` arrives as `CC_STATUS` changes to `next_cc`.
        h.tcpc.clear_events();
        h.tcpc.set_vsafe0v(true);
        h.tcpc.set_cc(next_cc);
        let (lease, observer) = zx::EventPair::create();
        h.vbus_alert(Some(lease)).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
        assert_eq!(h.tcpc.pending_timer(), expected_timer_before_vsafe0v);
        assert!(h.tcpc.is_vsafe0v_timer_active());
        assert!(!is_lease_closed(&observer));

        assert!(h.advance(VSAFE0V_DEBOUNCE));
        assert!(!h.tcpc.is_vbus_discharge_armed());
        assert!(h.tcpc.events().is_empty());
        if next_cc == SRC_RA_RA {
            assert!(is_lease_closed(&observer));
        }
    }
}

/// Verifies that entering `Unattached` without detaching from our own session (both cold-boot
/// `sync_initial_state` and a runtime `AttachWait.SNK` CC insertion bounce on a cable with live
/// 5 V VBUS) preserves an unknown sink path until VBUS drops and avoids arming VBUS discharge
/// against live partner VBUS.
#[fuchsia::test]
fn test_unattached_without_detach_preserves_live_vbus() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const PD_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    // 1. Fresh port with `CC == Open` or `Looking4Connection` and live 5 V VBUS does not close the
    // unknown sink path or arm discharge while VBUS stays live, then closes it once VBUS drops.
    for boot_cc in [OPEN, CcStatus::LOOKING4CONNECTION] {
        let mut h = FakeTimeHarness::new(boot_cc, |p| p);
        h.tcpc.set_vbus_level(VbusLevel::Present);
        h.sync(None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert!(h.tcpc.sink_writes().is_empty());
        assert_eq!(h.tcpc.discharge_writes(), vec![false]);
        assert!(!h.tcpc.is_vbus_discharge_armed());

        h.vbus_alert(None).unwrap();
        assert!(h.tcpc.sink_writes().is_empty());

        h.tcpc.set_vbus_level(VbusLevel::Safe0V);
        h.vbus_alert(None).unwrap();
        assert_eq!(h.tcpc.sink_writes(), vec![false]);
        h.cancel_scope();
        drop(h);
    }

    // 2. Runtime `AttachWait.SNK` CC bounce (`SnkDefault -> Open`) while live 5 V VBUS is already
    // on the connector (e.g. legacy Type-A-to-C cable whose VBUS pins mated before CC settled)
    // exits `tPDDebounce` to `Unattached` without arming discharge onto partner VBUS.
    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_cc_debounce(CC_DEB).with_pd_debounce(PD_DEB));
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);

    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(PD_DEB);

    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    assert!(h.tcpc.sink_writes().is_empty());
}

/// Verifies that detaching from `Attached.SRC` while our own 5 V VBUS rail is still decaying above
/// `vSafe0V` arms VBUS discharge, preserves discharge and its original `discharge_timer` deadline
/// across an `AttachWait.SRC` CC contact bounce even while our decaying rail still reads
/// `VbusPresent` (`> 4.0 V`), and disarms discharge with `on_vsafe0v` once `vSafe0V` is debounced.
#[fuchsia::test]
fn test_source_detach_discharges_vbus_until_vsafe0v() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);
    const BOUNCE_AT: zx::BootDuration = zx::BootDuration::from_millis(200);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(20);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE)
            .with_src_disconnect(zx::BootDuration::ZERO)
            .with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.cc_alert(SRC_CC1, None).unwrap();
    assert!(h.advance(CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.sink_writes(), vec![false]);

    // Unplug the Sink while our 5 V rail is still above `VbusPresent` (`> 4.0 V`): because
    // `detached_from == Some(PowerRole::Source)`, `apply_unattached_hw` arms VBUS discharge to bleed
    // our own rail down to `vSafe0V`.
    h.tcpc.clear_events();
    h.tcpc.clear_discharge_writes();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    let (detach_lease, detach_observer) = zx::EventPair::create();
    h.cc_alert(OPEN, Some(detach_lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Detached { lease: true }]);
    assert!(!is_lease_closed(&detach_observer));

    // A CC contact bounce through `AttachWait.SRC` (`open -> src_cc1 -> open`) while our decaying
    // 5 V rail still reads `VbusPresent` (`> 4.0 V`) keeps discharge armed and preserves the
    // running `discharge_timer` wake lease rather than mistaking our own rail for partner VBUS.
    assert!(!h.advance(BOUNCE_AT));
    for bounce_cc in [SRC_CC1, OPEN] {
        h.cc_alert(bounce_cc, None).unwrap();
    }
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(!is_lease_closed(&detach_observer));

    // Once VBUS decays below `vSafe0V`, `handle_vbus_change` debounces `vSafe0V`, disarms
    // discharge, clears `discharge_timer`, invokes `on_vsafe0v`, and releases both wake leases.
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    let (vsafe_lease, vsafe_observer) = zx::EventPair::create();
    h.vbus_alert(Some(vsafe_lease)).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    assert!(h.tcpc.is_discharge_timer_active());

    assert!(h.advance(VSAFE0V_DEBOUNCE));
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Detached { lease: true }, CallbackEvent::Vsafe0v { lease: true }]
    );
    assert!(is_lease_closed(&detach_observer));
    assert!(is_lease_closed(&vsafe_observer));
}

/// Verifies that failed `write_vbus_discharge` and `write_vbus_sink` writes invalidate cached
/// confirmation in both directions so subsequent opposite writes are never skipped.
#[fuchsia::test(logging = false)]
fn test_power_path_write_error_invalidates_cache() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const PD_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const VSAFE0V_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEB).with_pd_debounce(PD_DEB).with_vsafe0v_debounce(VSAFE0V_DEB)
    });

    // 1. A failed disarm from `Enabled { confirmed: true }` leaves `Enabled { confirmed: false }`,
    // which keeps `is_vbus_discharge_armed()` true and still re-issues
    // `write_vbus_discharge(true)` when bouncing back to `Unattached`.
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.clear_discharge_writes();

    h.tcpc.hw().faults.discharge = Fault::Once;
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.discharge_writes().is_empty());

    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(PD_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);

    // 2. Sink open failure invalidates `vbus_sink` to `Unknown` and holds the partner so
    // `Unattached` at `vSafe0V` still issues `write_vbus_sink(false)`.
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(VSAFE0V_DEB);
    assert_eq!(h.tcpc.sink_writes(), vec![false]);
    h.tcpc.clear_sink_writes();

    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.hw().faults.sink = Fault::Always;
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    h.tcpc.hw().faults.sink = Fault::Ok;
    assert!(h.tcpc.hold_reason().is_some());
    assert_eq!(h.tcpc.cached_sink(), PowerPathState::Unknown);
    assert!(h.tcpc.sink_writes().is_empty());

    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(PD_DEB);
    assert_eq!(h.tcpc.sink_writes(), vec![false]);

    // 3. Failed `write_vbus_sink(false)` from `Enabled { confirmed: true }` records
    // `Enabled { confirmed: false }` (so Inspect keeps `vbus_sink_enabled: true`), yet re-attaching
    // as a Sink still issues `write_vbus_sink(true)` and a subsequent successful close clears
    // `vbus_sink_enabled` to `false`.
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    h.tcpc.clear_sink_writes();

    h.tcpc.hw().faults.sink = Fault::Always;
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(CC_DEB);
    h.tcpc.hw().faults.sink = Fault::Ok;
    assert_eq!(h.tcpc.cached_sink(), PowerPathState::Enabled { confirmed: false });
    assert!(h.tcpc.sink_writes().is_empty());
    let inspector = fuchsia_inspect::Inspector::default();
    h.tcpc.record_typec_inspect(inspector.root());
    h.run(async move {
        assert_data_tree!(inspector, root: contains {
            vbus_sink_enabled: true,
        });
    });

    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.sink_writes(), vec![true]);

    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.tcpc.set_cc(OPEN);
    h.vbus_alert(None).unwrap();
    let inspector = fuchsia_inspect::Inspector::default();
    h.tcpc.record_typec_inspect(inspector.root());
    h.run(async move {
        assert_data_tree!(inspector, root: contains {
            vbus_sink_enabled: false,
        });
    });
}

/// Verifies that a held Sink partner whose sink path is open (`vbus_sink == Enabled`) keeps its
/// sink path open across a CC dropout (`SNK.Open` for `tPDDebounce`) while partner VBUS stays live,
/// and closes the path once a later VBUS alert sees VBUS gone.
#[fuchsia::test(logging = false)]
fn test_held_sink_open_path_preserved_on_live_vbus_cc_dropout() {
    let mut h = FakeTimeHarness::new(SNK_CC1, |p| p.with_pd_debounce(DEFAULT_T_PD_DEBOUNCE));
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.hw().faults.attach = Fault::Always;
    assert!(h.sync(None).is_err());
    h.tcpc.hw().faults.attach = Fault::Ok;
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(h.tcpc.hold_reason().is_some());
    assert_eq!(h.tcpc.sink_writes(), vec![true]);

    // Ground offset pulls CC to `SNK.Open` for `tPDDebounce` while 5 V VBUS remains live:
    // `Unattached` must not send `DisableSinkVbus` (`write_vbus_sink(false)`) or arm discharge.
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.advance(DEFAULT_T_PD_DEBOUNCE));

    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSrc);
    assert_eq!(h.tcpc.sink_writes(), vec![true]);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);

    // A VBUS alert while VBUS is still live leaves the sink path open; once VBUS drops, the next
    // VBUS alert closes it.
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.sink_writes(), vec![true]);

    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.sink_writes(), vec![true, false]);
}

/// Verifies that a held Sink partner whose sink path stayed open keeps that path while partner
/// VBUS stays live, closes it when a VBUS alert observes `vSafe0V` with `Rp` still asserted, and
/// remains held without re-attaching if VBUS returns.
#[fuchsia::test(logging = false)]
async fn test_held_sink_closes_sink_path_on_vbus_loss_with_rp_present() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, SNK_CC1);
    tcpc.set_vbus_level(VbusLevel::Present);
    tcpc.hw().faults.attach = Fault::Always;
    assert!(tcpc.sync_initial_state(None).await.is_err());
    tcpc.hw().faults.attach = Fault::Ok;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(tcpc.hold_reason().is_some());
    assert_eq!(tcpc.sink_writes(), vec![true]);
    tcpc.clear_events();

    // A VBUS alert while VBUS remains present leaves the open sink path untouched.
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.sink_writes(), vec![true]);

    // When VBUS drops to `vSafe0V` while `Rp` stays present, the held Sink closes its sink path
    // without releasing the hold.
    tcpc.set_vbus_level(VbusLevel::Safe0V);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.sink_writes(), vec![true, false]);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(tcpc.hold_reason().is_some());

    // VBUS returning on the held Sink does not re-attach or re-open the sink path.
    tcpc.set_vbus_level(VbusLevel::Present);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.sink_writes(), vec![true, false]);
    assert!(!tcpc.is_connected());
    assert!(tcpc.events().is_empty());
}

/// Verifies that entering `AttachWait.SNK` cancels any pending `vSafe0V` timer and releases its
/// wake lease even when `write_vbus_discharge(false)` fails (`Enabled { confirmed: false }`), so an
/// elapsed `vSafe0V` deadline drops as stale without firing `on_vsafe0v`.
#[fuchsia::test(logging = false)]
fn test_vsafe0v_expiry_clears_slot_after_failed_disarm() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(15);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE).with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
    });
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.set_vsafe0v(true);
    let (vsafe_lease, observer) = zx::EventPair::create();
    h.vbus_alert(Some(vsafe_lease)).unwrap();
    assert!(h.tcpc.is_vsafe0v_timer_active());

    // Pause `handle_cc_status` inside `read_cc_status` while `Unattached` still permits `vSafe0V`
    // disarm, advance fake time past `VSAFE0V_DEBOUNCE` mid-turn, then transition into
    // `AttachWait.SNK` so `vsafe0v_timer` is cleared even if the disarm write fails and does not
    // fire once the turn completes.
    let tcpc = Arc::clone(&h.tcpc);
    let (cc_hold, cc_started) = h.run(tcpc.cc_read_gate().arm());
    h.tcpc.set_cc(SNK_CC1);
    h.tcpc.hw().faults.discharge = Fault::Once;
    let tcpc_cc = Arc::clone(&h.tcpc);
    let mut cc_fut = pin!(async move { tcpc_cc.handle_cc_status(None).await });
    assert_matches!(h.exec.run_until_stalled(&mut cc_fut), Poll::Pending);
    assert_matches!(h.exec.run_until_stalled(&mut pin!(cc_started)), Poll::Ready(Ok(())));

    assert!(!h.advance(VSAFE0V_DEBOUNCE));
    assert_matches!(h.exec.run_until_stalled(&mut cc_fut), Poll::Pending);

    drop(cc_hold);
    assert_matches!(h.exec.run_until_stalled(&mut cc_fut), Poll::Ready(Ok(())));
    h.flush();

    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.is_vsafe0v_timer_active());
    assert!(is_lease_closed(&observer));
    assert!(!h.advance(VSAFE0V_DEBOUNCE));
    assert!(h.tcpc.events().is_empty());
}

/// Verifies that at `tCCDebounce` expiry in `AttachWait.SRC`, a `read_cc_status` error preserves
/// an active `vsafe0v_timer` so it still disarms discharge after `vsafe0v_debounce`, whereas
/// sampling `is_vbus_safe0v() == false` cancels `vsafe0v_timer` and releases its wake lease
/// immediately.
#[fuchsia::test(logging = false)]
fn test_attach_wait_src_expiry_vsafe0v_timer_handling() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(40);
    const ALERT_AT: zx::BootDuration = zx::BootDuration::from_millis(80);
    const CC_EXPIRY_REMAINING: zx::BootDuration =
        zx::BootDuration::from_nanos(CC_DEBOUNCE.into_nanos() - ALERT_AT.into_nanos());
    const VSAFE0V_REMAINING: zx::BootDuration = zx::BootDuration::from_nanos(
        VSAFE0V_DEBOUNCE.into_nanos() - CC_EXPIRY_REMAINING.into_nanos(),
    );

    let stage_src_debounce_with_vsafe0v = || {
        let mut h = FakeTimeHarness::new(OPEN, |p| {
            p.with_cc_debounce(CC_DEBOUNCE).with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
        });
        h.tcpc.set_vsafe0v(false);
        h.sync(None).unwrap();
        h.cc_alert(SRC_CC1, None).unwrap();
        assert!(!h.advance(ALERT_AT));

        h.tcpc.set_vsafe0v(true);
        let (lease, observer) = zx::EventPair::create();
        h.vbus_alert(Some(lease)).unwrap();
        assert!(h.tcpc.is_vsafe0v_timer_active());
        (h, observer)
    };

    // 1. A `read_cc_status` error on `tCCDebounce` expiry stays in states permitting `vSafe0V`
    // disarm across `on_unattached` recovery, so `vsafe0v_timer` and its wake lease remain active
    // and still disarm discharge at `VSAFE0V_DEBOUNCE`.
    {
        let (mut recovery, observer) = stage_src_debounce_with_vsafe0v();

        recovery.tcpc.hw().faults.cc_read = Fault::Once;
        recovery.advance_to_expiry(CC_EXPIRY_REMAINING);
        assert_eq!(recovery.tcpc.typec_state(), TypecState::AttachWaitSrc);
        assert!(recovery.tcpc.is_vsafe0v_timer_active());
        assert!(recovery.tcpc.is_vbus_discharge_armed());
        assert!(!is_lease_closed(&observer));

        recovery.advance_to_expiry(VSAFE0V_REMAINING);
        assert!(!recovery.tcpc.is_vbus_discharge_armed());
        assert!(!recovery.tcpc.is_vsafe0v_timer_active());
        assert!(is_lease_closed(&observer));
    }

    // 2. Sampling `is_vbus_safe0v() == false` at `tCCDebounce` expiry cancels any in-flight
    // `vsafe0v_timer` immediately and releases its wake lease without disarming discharge.
    {
        let (mut bounced, observer) = stage_src_debounce_with_vsafe0v();

        // VBUS rises back above `vSafe0V` before `tCCDebounce` expires without a `VbusChange` alert.
        bounced.tcpc.set_vsafe0v(false);
        bounced.advance_to_expiry(CC_EXPIRY_REMAINING);
        assert_eq!(bounced.tcpc.typec_state(), TypecState::AttachWaitSrc);
        assert!(!bounced.tcpc.is_vsafe0v_timer_active());
        assert!(bounced.tcpc.is_vbus_discharge_armed());
        assert!(!bounced.tcpc.is_busy());
        assert!(is_lease_closed(&observer));
        assert!(!bounced.advance(VSAFE0V_REMAINING));
        assert!(bounced.tcpc.is_vbus_discharge_armed());
    }
}

/// Verifies that `with_discharge_timeout(zx::BootDuration::ZERO)` fires immediately rather than
/// disabling the safety bound.
#[fuchsia::test]
fn test_zero_discharge_timeout_fires_immediately() {
    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_discharge_timeout(zx::BootDuration::ZERO));
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 1);
}

/// Verifies that `Unattached` VBUS read-error fallbacks arm discharge when `is_vbus_safe0v()`
/// fails without live VBUS, assume live VBUS (never arming discharge) when `is_vbus_present()`
/// fails, and still run the `vSafe0V` debounce after an `is_vbus_present()` failure in
/// `poll_unattached_vbus`.
#[fuchsia::test(logging = false)]
async fn test_unattached_vbus_read_error_fallbacks() {
    let scope = fasync::Scope::new();

    // 1. `is_vbus_safe0v()` error in `apply_unattached_hw` closes the sink path and arms discharge.
    {
        let tcpc = FakeTcpc::new(&scope, OPEN);
        tcpc.set_vbus_level(VbusLevel::Safe0V);
        tcpc.hw().faults.vsafe0v = Fault::Once;
        tcpc.sync_initial_state(None).await.unwrap();
        assert!(tcpc.is_vbus_discharge_armed());
        assert_eq!(tcpc.sink_writes(), vec![false]);
        assert_eq!(tcpc.discharge_writes(), vec![true]);
    }

    // 2a. `is_vbus_present()` error in `apply_unattached_hw` with `vbus_sink == Disabled` assumes
    // live partner VBUS and does not arm discharge.
    {
        let tcpc = FakeTcpc::new(&scope, OPEN);
        tcpc.set_vbus_level(VbusLevel::Safe0V);
        tcpc.sync_initial_state(None).await.unwrap();
        assert_eq!(tcpc.sink_writes(), vec![false]);
        assert!(!tcpc.is_vbus_discharge_armed());
        tcpc.clear_discharge_writes();
        tcpc.clear_sink_writes();

        tcpc.set_vbus_level(VbusLevel::Present);
        tcpc.hw().faults.vbus_present = Fault::Once;
        tcpc.sync_initial_state(None).await.unwrap();
        assert!(!tcpc.is_vbus_discharge_armed());
        assert!(tcpc.sink_writes().is_empty());
        assert!(tcpc.discharge_writes().is_empty());
    }

    // 2b. `is_vbus_present()` error in `apply_unattached_hw` when a held Sink (`Enabled`) drops
    // CC to `Open` preserves `vbus_sink == Enabled` and does not arm discharge.
    {
        let tcpc = FakeTcpc::new(&scope, SNK_CC1);
        tcpc.set_vbus_level(VbusLevel::Present);
        tcpc.hw().faults.attach = Fault::Always;
        assert!(tcpc.sync_initial_state(None).await.is_err());
        tcpc.hw().faults.attach = Fault::Ok;
        assert!(tcpc.hold_reason().is_some());
        assert_eq!(tcpc.sink_writes(), vec![true]);
        tcpc.clear_discharge_writes();
        tcpc.clear_sink_writes();

        tcpc.set_cc(OPEN);
        tcpc.hw().faults.vbus_present = Fault::Once;
        tcpc.handle_cc_status(None).await.unwrap();
        tcpc.wait_for_debounce().await;
        assert_eq!(tcpc.typec_state(), TypecState::UnattachedSrc);
        assert!(!tcpc.is_vbus_discharge_armed());
        assert!(tcpc.sink_writes().is_empty());
        assert!(tcpc.discharge_writes().is_empty());
    }

    // 3. `is_vbus_present()` error in `poll_unattached_vbus` when `vbus_sink == Unknown` and
    // discharge is armed returns `Err` while still running the `vSafe0V` debounce to disarm.
    {
        let tcpc = FakeTcpc::new(&scope, OPEN);
        tcpc.set_vbus_level(VbusLevel::Gap);
        tcpc.hw().faults.sink = Fault::Once;
        tcpc.sync_initial_state(None).await.unwrap();
        assert!(tcpc.sink_writes().is_empty());
        assert!(tcpc.is_vbus_discharge_armed());
        tcpc.clear_events();

        tcpc.set_vbus_level(VbusLevel::Safe0V);
        tcpc.hw().faults.vbus_present = Fault::Once;
        assert!(tcpc.handle_vbus_change(None).await.is_err());
        tcpc.wait_for_debounce().await;
        assert!(!tcpc.is_vbus_discharge_armed());
        assert_eq!(tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: false }]);
    }
}

/// Verifies that persistent `write_vbus_discharge(false)` failure warns and commits cold-boot Sink
/// attach while holding Source attach until `vSafe0V` clears disarm.
#[fuchsia::test(logging = false)]
async fn test_persistent_discharge_disarm_failure_on_attach() {
    let scope = fasync::Scope::new();

    // Cold-boot Sink attach with VBUS present still commits `Attached.SNK` when disarm fails.
    {
        let tcpc = FakeTcpc::new(&scope, SNK_CC1);
        tcpc.set_vbus_level(VbusLevel::Present);
        tcpc.hw().faults.discharge = Fault::Always;
        tcpc.sync_initial_state(None).await.unwrap();
        assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
        assert!(tcpc.is_connected());
        assert_eq!(tcpc.sink_writes(), vec![true]);
        assert_eq!(
            tcpc.events(),
            vec![CallbackEvent::Attached { role: PowerRole::Sink, lease: false }]
        );
        let state = tcpc.test_state();
        assert_eq!(state.telemetry.attach_count, 1);
        assert_eq!(state.telemetry.sink_attach_failure_count, 0);
    }

    // Source attach while VBUS discharge is armed holds in `AttachWait.SRC` if disarm keeps
    // failing, then clears unconfirmed-enabled discharge once `vSafe0V` polling succeeds.
    {
        let tcpc = FakeTcpc::new(&scope, OPEN);
        tcpc.set_vbus_level(VbusLevel::Gap);
        tcpc.sync_initial_state(None).await.unwrap();
        assert!(tcpc.is_vbus_discharge_armed());
        tcpc.clear_sink_writes();
        tcpc.clear_discharge_writes();
        tcpc.clear_events();

        tcpc.hw().faults.discharge = Fault::Always;
        tcpc.set_vbus_level(VbusLevel::Safe0V);
        tcpc.set_cc(SRC_CC1);
        tcpc.handle_cc_status(None).await.unwrap();
        tcpc.wait_for_debounce().await;
        assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
        assert!(tcpc.hold_reason().is_some());
        assert!(!tcpc.is_connected());
        assert!(tcpc.is_vbus_discharge_armed());
        assert!(!tcpc.is_vbus_source_enabled());
        assert!(tcpc.sink_writes().is_empty());
        assert!(tcpc.events().is_empty());
        let state = tcpc.test_state();
        assert_eq!(state.telemetry.attach_count, 0);
        assert_eq!(state.telemetry.source_attach_failure_count, 1);

        tcpc.hw().faults.discharge = Fault::Ok;
        tcpc.handle_vbus_change(None).await.unwrap();
        tcpc.wait_for_debounce().await;
        assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
        assert!(tcpc.hold_reason().is_some());
        assert!(!tcpc.is_vbus_discharge_armed());
        assert_eq!(tcpc.discharge_writes().last(), Some(&false));
    }
}

/// Verifies that a controller whose `write_vbus_discharge(true)` returns `Ok(false)` (unsupported)
/// stays disarmed without timing or holding a wake lease in `Unattached`, while `AttachWait.SRC`
/// still bounds its `vSafe0V` wait with `discharge_timeout` and holds the wake lease.
#[fuchsia::test]
fn test_unsupported_vbus_discharge_bounds_attach_wait_src_only() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_discharge_timeout(DEFAULT_DISCHARGE_TIMEOUT)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
    });
    h.tcpc.hw().discharge_mode = PowerRailMode::Unsupported;
    h.tcpc.set_vsafe0v(false);

    let (unattached_lease, unattached_observer) = zx::EventPair::create();
    h.sync(Some(unattached_lease)).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(is_lease_closed(&unattached_observer));

    let (wait_lease, wait_observer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(wait_lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    // AttachWait.SRC bounds waiting for vSafe0V with `tVsafe0V` even when VBUS discharge hardware
    // is unsupported (USB Type-C R2.5 Section 4.5.2.2.8.2).
    assert!(h.tcpc.is_discharge_timer_active());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(!is_lease_closed(&wait_observer));
    assert!(h.tcpc.discharge_writes().is_empty());

    h.advance_to_expiry(DEFAULT_DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    h.advance_to_expiry(DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(is_lease_closed(&wait_observer));
    h.cancel_scope();
}

/// Verifies that when `vSafe0V` arrives via `handle_vbus_change(None)` while `discharge_timer`
/// holds a wake lease from Source detach, disarming discharge forwards `discharge_timer`'s wake
/// lease into `on_vsafe0v` and releases it once `on_vsafe0v` finishes.
#[fuchsia::test]
fn test_discharge_timer_wake_lease_forwarded_to_on_vsafe0v() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(20);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE)
            .with_src_disconnect(zx::BootDuration::ZERO)
            .with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.cc_alert(SRC_CC1, None).unwrap();
    assert!(h.advance(CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.clear_events();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    let (detach_lease, detach_observer) = zx::EventPair::create();
    h.cc_alert(OPEN, Some(detach_lease)).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(!is_lease_closed(&detach_observer));

    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    assert!(!is_lease_closed(&detach_observer));

    assert!(h.advance(VSAFE0V_DEBOUNCE));
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Detached { lease: true }, CallbackEvent::Vsafe0v { lease: true }]
    );
    assert!(is_lease_closed(&detach_observer));

    let inspector = fuchsia_inspect::Inspector::default();
    h.tcpc.record_typec_inspect(inspector.root());
    h.run(async move {
        assert_data_tree!(inspector, root: contains {
            vsafe0v_count: 1u64,
        });
    });
}

/// Verifies that if unconfirmed-enabled discharge carries `discharge_timer` into `Attached.SNK` on
/// live 5 V partner VBUS, `handle_discharge_timeout` retries disarming without sampling
/// `is_vbus_safe0v()` or incrementing `discharge_timeout_count`.
#[fuchsia::test(logging = false)]
fn test_discharge_timeout_in_attached_snk_skips_vsafe0v_and_counter() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE).with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");

    h.tcpc.hw().faults.discharge = Fault::Always;
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(SNK_CC1, None).unwrap();
    assert!(h.advance(CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");

    h.tcpc.hw().faults.discharge = Fault::Ok;
    h.tcpc.hw().faults.vsafe0v = Fault::Always;
    assert!(h.advance(DISCHARGE_TIMEOUT - CC_DEBOUNCE));
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 0);
}

/// Verifies that a `vSafe0V` bounce re-arms VBUS discharge across `AttachWait.SRC` VBUS
/// qualification, Source `tCCDebounce` expiry (`vbus_ready == false`), and a failed re-arm write
/// (keeping `Enabled { confirmed: false }` and `discharge_timer` active until VBUS settles at
/// `vSafe0V`).
#[fuchsia::test(logging = false)]
fn test_vsafe0v_bounce_rearms_across_attach_wait_src_and_write_error() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(200);

    // 1. `qualify_vbus_attach(PowerRole::Source)` bounce in `AttachWait.SRC` (`WaitingForVbus`).
    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE)
            .with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert!(h.advance(CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.hw().hw_discharge_bleeding);
    h.tcpc.clear_discharge_writes();

    // `vSafe0V` while `CC` switches to `SRC_RA_RA` keeps `AttachWait.SRC (WaitingForVbus)` and arms
    // `vsafe0v_timer`; bouncing back to `Gap` cancels `vsafe0v_timer` in `qualify_vbus_attach` and
    // re-arms discharge.
    h.tcpc.set_cc(SRC_RA_RA);
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    assert!(!h.tcpc.hw().hw_discharge_bleeding);

    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.hw().hw_discharge_bleeding);
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);

    // 2. Source `tCCDebounce` expiry (`handle_debounce_expired` with `!vbus_ready`) cancels an
    // active `vSafe0V` timer and re-arms discharge.
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.cc_alert(OPEN, None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());

    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_vsafe0v_timer_active());
    assert!(!h.tcpc.hw().hw_discharge_bleeding);
    h.tcpc.clear_discharge_writes();

    h.tcpc.set_vbus_level(VbusLevel::Gap);
    assert!(h.advance(CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!h.tcpc.is_vsafe0v_timer_active());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.hw().hw_discharge_bleeding);
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);

    // 3. Failed re-arm write in `AttachWait.SRC` (`SRC_RA_RA`) records `Enabled { confirmed: false }`,
    // leaves `is_vbus_discharge_armed()` true and `discharge_timer` active without attempting a
    // `false` write, and later disarms cleanly once VBUS settles at `vSafe0V`.
    h.tcpc.set_cc(SRC_RA_RA);
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_vsafe0v_timer_active());
    h.tcpc.clear_discharge_writes();
    h.tcpc.hw().faults.discharge = Fault::Once;
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Enabled { confirmed: false });
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.is_discharge_timer_active());
    assert!(!h.tcpc.hw().hw_discharge_bleeding);
    assert!(h.tcpc.discharge_writes().is_empty());

    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_vsafe0v_timer_active());
    assert!(h.advance(VSAFE0V_DEBOUNCE));
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Disabled);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);

    // 4a. If VBUS rises all the way to live 5 V partner VBUS (`VbusLevel::Present`) while
    // `vsafe0v_timer` is sleeping in `Unattached`, `rearm_vbus_discharge_after_bounce` disarms
    // VBUS discharge (without invoking `on_vsafe0v`) so level-triggered hardware removes its load.
    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE)
            .with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    h.tcpc.clear_discharge_writes();
    h.tcpc.clear_events();

    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.hw().hw_discharge, Some(false));
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(h.tcpc.events().is_empty());

    // 4b. In `AttachWait.SRC` (`SRC_RA_RA`), a `Safe0V -> Present` bounce skips re-arming without
    // disarming the existing discharge state.
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert!(h.advance(CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.set_cc(SRC_RA_RA);
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    h.tcpc.clear_discharge_writes();

    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.discharge_writes().is_empty());
    assert!(!h.tcpc.hw().hw_discharge_bleeding);

    // Return to `Unattached` with VBUS in the `Gap` band so Step 5 starts with discharge armed.
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.typec_state().is_unattached());
    assert!(h.tcpc.is_vbus_discharge_armed());

    // 5. An `is_vbus_present()` read failure during a `vSafe0V` bounce assumes live VBUS and skips
    // re-arming discharge so a Source plugging in concurrently is not clamped.
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    h.tcpc.clear_discharge_writes();

    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.tcpc.hw().faults.vbus_present = Fault::Once;
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(h.tcpc.discharge_writes().is_empty());
    assert!(!h.tcpc.hw().hw_discharge_bleeding);

    // 6. If a prior timeout left unconfirmed-enabled discharge with no active deadline, a
    // subsequent bounce re-arm (even if `write_vbus_discharge(true)` fails) arms a fresh
    // `discharge_timeout` that expires and stops discharge.
    h.tcpc.hw().faults.discharge = Fault::Always;
    assert!(h.advance(DISCHARGE_TIMEOUT));
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Enabled { confirmed: false });

    h.tcpc.hw().faults.discharge = Fault::Ok;
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");

    h.tcpc.hw().faults.discharge = Fault::Once;
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Enabled { confirmed: false });
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");

    // Exhaust the newly armed deadline again, then verify a succeeding bounce re-arm also arms a
    // fresh `discharge_timeout` that disarms on expiry.
    h.tcpc.hw().faults.discharge = Fault::Always;
    assert!(h.advance(DISCHARGE_TIMEOUT));
    assert_eq!(h.tcpc.pending_timer(), "none");

    h.tcpc.hw().faults.discharge = Fault::Ok;
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");

    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Enabled { confirmed: true });
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(h.advance(DISCHARGE_TIMEOUT));
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "none");
}

/// Verifies that if `write_vbus_discharge(false)` returns `Ok(true)` (still armed), the actor
/// records `PowerPathState::Enabled { confirmed: false }`, preserves `discharge_timeout` without
/// invoking `on_vsafe0v`, and recovers to `Disabled` once a subsequent disarm returns `Ok(false)`.
#[fuchsia::test(logging = false)]
fn test_disarm_reporting_still_armed_records_unconfirmed_enabled() {
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);
    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.tcpc.set_vsafe0v(false);
    h.tcpc.hw().discharge_mode = PowerRailMode::StuckEnabled;

    h.sync(None).unwrap();
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Enabled { confirmed: true });
    assert!(h.tcpc.is_discharge_timer_active());

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Enabled { confirmed: false });
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.is_discharge_timer_active());
    assert!(h.tcpc.events().is_empty());

    h.tcpc.hw().discharge_mode = PowerRailMode::Normal;
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Disabled);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.is_discharge_timer_active());
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: false }]);
}

/// Verifies that when disarming VBUS discharge fails on entering `AttachWait.SNK`
/// (`Enabled { confirmed: false }`) and CC later drops out (`tPDDebounce` -> `Unattached`) while
/// 5 V partner VBUS remains live, `Unattached` re-checks `is_vbus_present()`, preserves any open
/// or unknown sink path, and retries disarming (including across follow-up `vbus_alert` calls if
/// the `Unattached` disarm itself fails) instead of clamping live partner VBUS.
#[fuchsia::test(logging = false)]
fn test_failed_disarm_cc_dropout_on_live_vbus_preserves_sink_and_retries_disarm() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const PD_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(20);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE).with_pd_debounce(PD_DEBOUNCE)
    });

    // 1. Failed disarm on entering `AttachWait.SNK` followed by CC dropout while VBUS is `Present`
    // and `vbus_sink == Unknown`.
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.tcpc.hw().faults.sink = Fault::Once;
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.cached_sink(), PowerPathState::Unknown);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.hw().faults.discharge = Fault::Always;
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Enabled { confirmed: false });

    h.tcpc.hw().faults.discharge = Fault::Ok;
    h.tcpc.clear_sink_writes();
    h.tcpc.clear_discharge_writes();
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.advance(PD_DEBOUNCE));
    assert!(h.tcpc.typec_state().is_unattached());
    assert!(h.tcpc.sink_writes().is_empty());
    assert_eq!(h.tcpc.cached_sink(), PowerPathState::Unknown);
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    assert!(!h.tcpc.is_vbus_discharge_armed());

    // 2. Held Sink with open sink path (`Enabled { confirmed: true }`) and unconfirmed discharge:
    // CC dropout on live 5 V preserves the open sink path and retries disarming.
    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE).with_pd_debounce(PD_DEBOUNCE)
    });
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.hw().faults.discharge = Fault::Always;
    h.tcpc.hw().faults.attach = Fault::Always;
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(SNK_CC1, None).unwrap();
    assert!(h.advance(CC_DEBOUNCE));
    assert!(h.tcpc.hold_reason().is_some());
    assert_eq!(h.tcpc.cached_sink(), PowerPathState::Enabled { confirmed: true });
    assert_eq!(h.tcpc.cached_discharge(), PowerPathState::Enabled { confirmed: false });

    h.tcpc.hw().faults.discharge = Fault::Ok;
    h.tcpc.hw().faults.attach = Fault::Ok;
    h.tcpc.clear_sink_writes();
    h.tcpc.clear_discharge_writes();
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.advance(PD_DEBOUNCE));
    assert!(h.tcpc.typec_state().is_unattached());
    assert!(h.tcpc.sink_writes().is_empty());
    assert_eq!(h.tcpc.cached_sink(), PowerPathState::Enabled { confirmed: true });
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    assert!(!h.tcpc.is_vbus_discharge_armed());

    // 3. If the `Unattached` disarm itself fails on live VBUS (`Enabled { confirmed: false }`),
    // `vbus_seen_below_present` stays `false` while follow-up `vbus_alert` calls keep retrying
    // until it succeeds (reusing a failed `has_deferred_open_sink()` presence read rather than
    // issuing a second bus read on the same alert).
    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE).with_pd_debounce(PD_DEBOUNCE)
    });
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.cached_sink(), PowerPathState::Unknown);

    h.tcpc.hw().faults.sink = Fault::Always;
    h.cc_alert(SRC_CC1, None).unwrap();
    h.cc_alert(OPEN, None).unwrap();
    h.tcpc.hw().faults.sink = Fault::Ok;
    assert!(h.tcpc.typec_state().is_unattached());
    assert_eq!(h.tcpc.cached_sink(), PowerPathState::Unknown);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.vbus_seen_below_present());

    h.tcpc.hw().faults.discharge = Fault::Always;
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.clear_sink_writes();
    h.tcpc.clear_discharge_writes();
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.advance(PD_DEBOUNCE));
    assert!(h.tcpc.typec_state().is_unattached());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.vbus_seen_below_present());
    assert!(h.tcpc.sink_writes().is_empty());

    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.hw().faults.discharge = Fault::Ok;
    h.tcpc.hw().faults.vbus_present = Fault::Once;
    assert!(h.vbus_alert(None).is_err());
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
}

/// Verifies that when VBUS discharge is armed in `Unattached` in the `vSafe0V..vVBUSPresent` gap
/// (or after a Sink VBUS-loss detach into the gap, or after a Source-detach rail decays below
/// `vVBUSPresent`) and 5 V partner VBUS arrives without dipping to `vSafe0V`, `handle_vbus_change`
/// disarms discharge without firing `on_vsafe0v`, while keeping an initial `> 4 V` Source-detach
/// decay or transient `is_vbus_present()` read error armed.
#[fuchsia::test(logging = false)]
fn test_live_vbus_arrival_during_gap_discharge_disarms_without_vsafe0v_dip() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);

    let new_harness = || {
        FakeTimeHarness::new(OPEN, |p| {
            p.with_cc_debounce(CC_DEBOUNCE)
                .with_src_disconnect(zx::BootDuration::ZERO)
                .with_discharge_timeout(DISCHARGE_TIMEOUT)
        })
    };

    // 1. Direct `Gap -> Present` arrival without dipping to `vSafe0V`.
    let mut h = new_harness();
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    h.tcpc.clear_discharge_writes();
    h.tcpc.clear_events();

    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.hw().hw_discharge, Some(false));
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(h.tcpc.events().is_empty());

    // 2. Detaching from `Attached.SRC` at `Present` keeps discharge armed until VBUS drops below
    // `vVBUSPresent`, then disarms if external `Present` VBUS arrives without dipping to `vSafe0V`.
    drop(h);
    let mut h = new_harness();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert!(h.advance(CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.clear_discharge_writes();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.typec_state().is_unattached());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);

    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);

    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.clear_discharge_writes();
    h.tcpc.clear_events();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.hw().hw_discharge, Some(false));
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(h.tcpc.events().is_empty());

    // 3. Detaching from `Attached.SNK` on VBUS loss directly into `Gap` marks
    // `vbus_seen_below_present` so external `Present` VBUS arriving without a `vSafe0V` dip
    // disarms discharge.
    drop(h);
    let mut h = new_harness();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.sync(None).unwrap();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(SNK_CC1, None).unwrap();
    assert!(h.advance(CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    h.tcpc.clear_discharge_writes();
    h.tcpc.clear_events();

    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.typec_state().is_unattached());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.vbus_seen_below_present());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);

    h.tcpc.clear_discharge_writes();
    h.tcpc.clear_events();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.hw().hw_discharge, Some(false));
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(h.tcpc.events().is_empty());

    // 4. An `is_vbus_present()` error in `check_unattached_discharge_live_vbus` keeps the bounded
    // bleed armed and retries on the next alert.
    drop(h);
    let mut h = new_harness();
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.vbus_seen_below_present());
    h.tcpc.clear_discharge_writes();
    h.tcpc.clear_events();

    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.hw().faults.vbus_present = Fault::Once;
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.discharge_writes().is_empty());

    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    assert!(h.tcpc.events().is_empty());

    // 5. Exiting `AttachWait.SRC` with armed discharge after observing `vbus_seen_below_present`
    // while partner drives live `Present` VBUS classifies as `PartnerLive`, disarming discharge
    // and preserving the sink path.
    drop(h);
    let mut h = new_harness();
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    assert!(h.tcpc.vbus_seen_below_present());

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.clear_discharge_writes();
    h.tcpc.clear_sink_writes();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.typec_state().is_unattached());
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![false]);
    assert!(h.tcpc.sink_writes().is_empty());
}

/// Verifies that `write_vbus_sink` returning `Ok(false)` (externally managed) records
/// `PowerPathState::Disabled` (`vbus_sink_enabled: false` in Inspect) and skips redundant closes,
/// while `write_vbus_sink(false)` returning `Ok(true)` (still open) records
/// `PowerPathState::Enabled { confirmed: false }` (`vbus_sink_enabled: true`) and holds `Attached.SRC`.
#[fuchsia::test(logging = false)]
async fn test_write_vbus_sink_unsupported_and_stuck_open() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);

    // 1. Externally managed sink path (`Ok(false)`): Sink attach commits with `Disabled` cache and
    // `vbus_sink_enabled: false`, detach skips redundant `write_vbus_sink(false)`, and Source
    // attach commits normally.
    tcpc.hw().sink_mode = PowerRailMode::Unsupported;
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Disabled);
    assert!(tcpc.sink_writes().is_empty());
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        vbus_sink_enabled: false,
    });

    tcpc.set_vsafe0v(true);
    tcpc.set_cc(SRC_CC1);
    tcpc.handle_vbus_change(None).await.unwrap();
    // Exiting `Attached.SNK` (`STATIC_RD`) starts DRP toggling so the TCPC then reports `SRC_CC1`.
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.sink_writes().is_empty());

    // 2. Managed sink path whose close reports `Ok(true)` (still open): records
    // `Enabled { confirmed: false }`, keeps `vbus_sink_enabled: true`, and holds the Source
    // partner in `AttachWait.SRC` until a later close succeeds.
    let tcpc = FakeTcpc::new(&scope, OPEN);
    tcpc.set_vbus_level(VbusLevel::Present);
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    tcpc.clear_sink_writes();

    tcpc.hw().sink_mode = PowerRailMode::StuckEnabled;
    tcpc.set_vsafe0v(true);
    tcpc.set_cc(SRC_CC1);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert_eq!(tcpc.telemetry().source_attach_failure_count, 1);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: false });
    assert_eq!(tcpc.sink_writes(), vec![false; 4]);
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        vbus_sink_enabled: true,
    });

    tcpc.hw().sink_mode = PowerRailMode::Normal;
    tcpc.clear_sink_writes();
    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.set_cc(SRC_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Disabled);
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        vbus_sink_enabled: false,
    });
}

/// Verifies that `reconcile_hw` applies hardware updates in safe teardown-before-bringup order:
/// `BeforePower` `ROLE_CONTROL`, close sink path, VBUS discharge, `Unattached` `ROLE_CONTROL`,
/// then open sink path.
#[fuchsia::test]
async fn test_reconcile_hw_write_ordering() {
    let config = FakeTcpc::default_config().with_port_type(PortType::Drp(TryRole::None));
    let hw = FakeTcpcHw::new(&config, OPEN);
    let mut port = TypecPort::new(config);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    port.state.runner.hw.needs_clear_attached = false;

    // `BeforePower` role -> close sink -> arm discharge.
    let mut turn = crate::engine::PortTurn::new(&mut port, &mut driver, None);
    let outcome = turn
        .reconcile_hw(DesiredHw {
            role: Some(RoleTarget::BeforePower(RoleControl::STATIC_RD)),
            sink: Some(false),
            discharge: Some(true),
        })
        .await;
    turn.finish();
    assert!(outcome.role_err.is_none());
    assert!(outcome.sink_err.is_none());
    assert_eq!(
        hw.hw_writes(),
        vec![HwWrite::Role(RoleControl::STATIC_RD), HwWrite::Sink(false), HwWrite::Discharge(true),]
    );

    // Close sink -> disarm discharge -> `Unattached` role.
    let hw = FakeTcpcHw::new(&config, OPEN);
    let mut port = TypecPort::new(config);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    port.state.runner.hw.needs_clear_attached = false;
    let mut turn = crate::engine::PortTurn::new(&mut port, &mut driver, None);
    let outcome = turn
        .reconcile_hw(DesiredHw {
            role: Some(RoleTarget::Unattached(RoleControl::DRP_RP)),
            sink: Some(false),
            discharge: Some(false),
        })
        .await;
    turn.finish();
    assert!(outcome.role_err.is_none());
    assert!(outcome.sink_err.is_none());
    assert_eq!(
        hw.hw_writes(),
        vec![HwWrite::Sink(false), HwWrite::Discharge(false), HwWrite::Role(RoleControl::DRP_RP),]
    );

    // `BeforePower` role -> disarm discharge -> open sink.
    let hw = FakeTcpcHw::new(&config, OPEN);
    let mut port = TypecPort::new(config);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    port.state.runner.hw.needs_clear_attached = false;
    let mut turn = crate::engine::PortTurn::new(&mut port, &mut driver, None);
    let outcome = turn
        .reconcile_hw(DesiredHw {
            role: Some(RoleTarget::BeforePower(RoleControl::STATIC_RD)),
            sink: Some(true),
            discharge: Some(false),
        })
        .await;
    turn.finish();
    assert!(outcome.role_err.is_none());
    assert!(outcome.sink_err.is_none());
    assert_eq!(
        hw.hw_writes(),
        vec![HwWrite::Role(RoleControl::STATIC_RD), HwWrite::Discharge(false), HwWrite::Sink(true),]
    );
}

/// Verifies that `reconcile_hw_strict` aborts immediately on the first error without executing
/// later power-path writes.
#[fuchsia::test(logging = false)]
async fn test_reconcile_hw_strict_aborts_on_first_error() {
    let config = FakeTcpc::default_config().with_port_type(PortType::Drp(TryRole::None));
    let hw = FakeTcpcHw::new(&config, OPEN);
    let mut port = TypecPort::new(config);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    port.state.runner.hw.needs_clear_attached = false;

    hw.hw().faults.role_write = Fault::Always;
    let mut turn = crate::engine::PortTurn::new(&mut port, &mut driver, None);
    let res = turn
        .reconcile_hw_strict(DesiredHw {
            role: Some(RoleTarget::BeforePower(RoleControl::STATIC_RD)),
            sink: Some(false),
            discharge: Some(false),
        })
        .await;
    turn.finish();
    assert!(res.is_err());
    assert!(hw.hw_writes().is_empty());

    let hw = FakeTcpcHw::new(&config, OPEN);
    let mut port = TypecPort::new(config);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    port.state.runner.hw.needs_clear_attached = false;
    hw.hw().faults.sink = Fault::Always;
    let mut turn = crate::engine::PortTurn::new(&mut port, &mut driver, None);
    let res = turn
        .reconcile_hw_strict(DesiredHw {
            role: Some(RoleTarget::BeforePower(RoleControl::STATIC_RD)),
            sink: Some(false),
            discharge: Some(false),
        })
        .await;
    turn.finish();
    assert!(res.is_err());
    assert_eq!(hw.hw_writes(), vec![HwWrite::Role(RoleControl::STATIC_RD)]);
}

/// Verifies that infallible `reconcile_hw` records `role_err` and `sink_err` in `ReconcileOutcome`
/// while continuing through remaining discharge updates.
#[fuchsia::test(logging = false)]
async fn test_reconcile_hw_best_effort_continues_and_records_errors() {
    let config = FakeTcpc::default_config().with_port_type(PortType::Drp(TryRole::None));
    let hw = FakeTcpcHw::new(&config, OPEN);
    let mut port = TypecPort::new(config);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    port.state.runner.hw.needs_clear_attached = false;
    hw.hw().faults.role_write = Fault::Always;
    hw.hw().faults.sink = Fault::Always;

    let mut turn = crate::engine::PortTurn::new(&mut port, &mut driver, None);
    let outcome = turn
        .reconcile_hw(DesiredHw {
            role: Some(RoleTarget::BeforePower(RoleControl::STATIC_RD)),
            sink: Some(false),
            discharge: Some(true),
        })
        .await;
    turn.finish();
    assert!(outcome.role_err.is_some());
    assert!(outcome.sink_err.is_some());
    assert_eq!(hw.hw_writes(), vec![HwWrite::Discharge(true)]);
}

/// Verifies that `reconcile_hw` still arms `DischargeTimeout` when an arm write fails from an
/// already `Enabled { confirmed: false }` discharge state so an active hardware bleed stays bounded.
#[fuchsia::test(logging = false)]
fn test_reconcile_hw_arms_discharge_timeout_after_failed_arm_from_unconfirmed_enabled() {
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_discharge_timeout(DEFAULT_DISCHARGE_TIMEOUT);
    let hw = FakeTcpcHw::new(&config, OPEN);
    let mut port = TypecPort::new(config);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    port.state.runner.hw.vbus_discharge = PowerPathState::Enabled { confirmed: false };
    hw.hw().faults.discharge = Fault::Always;

    {
        let mut turn = crate::engine::PortTurn::new(&mut port, &mut driver, None);
        {
            let mut fut = pin!(
                turn.reconcile_hw(DesiredHw { discharge: Some(true), ..DesiredHw::default() })
            );
            assert!(exec.run_until_stalled(&mut fut).is_ready());
        }
        turn.finish();
    }
    assert!(port.status().vbus_discharge_armed);
    assert!(port.state.runner.discharge_timer.is_active());
}

/// Verifies that an unattached CC bounce (`SRC_RA_RA -> OPEN`) while a `vSafe0V` debounce timer
/// is active preserves the remaining elapsed time and wake lease until `on_vsafe0v`, while a
/// `Safe0V -> Gap` bounce on re-entry cancels the stale `vSafe0V` timer without extending the turn's
/// wake lease and re-arms VBUS discharge once.
#[fuchsia::test(logging = false)]
fn test_unattached_reentry_preserves_active_vsafe0v_debounce() {
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(50);
    const HALF_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(25);
    const REMAINING_DEBOUNCE: zx::BootDuration =
        zx::BootDuration::from_nanos(VSAFE0V_DEBOUNCE.into_nanos() - HALF_DEBOUNCE.into_nanos());

    // 1. CC bounce while still at `vSafe0V` preserves elapsed countdown and wake lease.
    let mut h = FakeTimeHarness::new(SNK_CC1, |p| {
        p.with_vsafe0v_debounce(VSAFE0V_DEBOUNCE).with_discharge_timeout(DEFAULT_DISCHARGE_TIMEOUT)
    });
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.sync(None).unwrap();
    h.tcpc.clear_events();

    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.tcpc.set_cc(OPEN);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.is_vsafe0v_timer_active());

    let (vsafe0v_lease, vsafe0v_peer) = zx::EventPair::create();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(Some(vsafe0v_lease)).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.is_vsafe0v_timer_active());
    assert!(!is_lease_closed(&vsafe0v_peer));

    assert!(!h.advance(HALF_DEBOUNCE));
    h.tcpc.clear_events();
    h.cc_alert(SRC_RA_RA, None).unwrap();
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.is_vsafe0v_timer_active());
    assert!(!is_lease_closed(&vsafe0v_peer));
    assert!(h.tcpc.events().is_empty());

    assert!(h.advance(REMAINING_DEBOUNCE));
    assert!(is_lease_closed(&vsafe0v_peer));
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.is_vsafe0v_timer_active());
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: true }]);

    // 2. `Safe0V -> Gap` bounce on Unattached re-entry cancels `vSafe0V`, re-arms discharge once,
    // and does not extend the bounce turn's wake lease onto `discharge_timer`.
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(SNK_CC1, None).unwrap();
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.tcpc.set_cc(OPEN);
    h.vbus_alert(None).unwrap();
    let (vsafe0v_lease2, vsafe0v_peer2) = zx::EventPair::create();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(Some(vsafe0v_lease2)).unwrap();
    assert!(h.tcpc.is_vsafe0v_timer_active());
    assert!(!is_lease_closed(&vsafe0v_peer2));

    h.cc_alert(SRC_RA_RA, None).unwrap();
    h.tcpc.clear_events();
    h.tcpc.clear_discharge_writes();
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    let (bounce_lease, bounce_peer) = zx::EventPair::create();
    h.cc_alert(OPEN, Some(bounce_lease)).unwrap();
    assert!(is_lease_closed(&vsafe0v_peer2));
    assert!(is_lease_closed(&bounce_peer));
    assert!(!h.tcpc.is_vsafe0v_timer_active());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);
    assert!(h.tcpc.events().is_empty());

    // 3. `PartnerLive` disarm failure still cancels `vsafe0v_timer` and releases its wake lease.
    let (vsafe0v_lease3, vsafe0v_peer3) = zx::EventPair::create();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(Some(vsafe0v_lease3)).unwrap();
    assert!(h.tcpc.is_vsafe0v_timer_active());
    assert!(!is_lease_closed(&vsafe0v_peer3));

    h.cc_alert(SRC_RA_RA, None).unwrap();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.hw().faults.discharge = Fault::Once;
    h.cc_alert(OPEN, None).unwrap();
    assert!(is_lease_closed(&vsafe0v_peer3));
    assert!(!h.tcpc.is_vsafe0v_timer_active());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    h.cancel_scope();
    drop(h);

    // 4. `sync_initial_state` arriving after reset recovery with a failed role write while
    // `vsafe0v_timer` is active uses the same Unattached power path, preserving the active
    // `vSafe0V` countdown.
    let mut h_sync = FakeTimeHarness::new(OPEN, |p| p.with_vsafe0v_debounce(VSAFE0V_DEBOUNCE));
    h_sync.tcpc.set_vbus_level(VbusLevel::Gap);
    h_sync.sync(None).unwrap();
    assert!(h_sync.tcpc.is_vbus_discharge_armed());

    h_sync.tcpc.hw().faults.role_write = Fault::Always;
    assert!(h_sync.recover_from_reset(None).is_err());
    assert!(h_sync.tcpc.is_vbus_discharge_armed());
    assert!(!h_sync.tcpc.status().role_control_synced);

    let (sync_lease, sync_peer) = zx::EventPair::create();
    h_sync.tcpc.set_vbus_level(VbusLevel::Safe0V);
    assert!(h_sync.vbus_alert(Some(sync_lease)).is_err());
    assert!(!h_sync.tcpc.status().role_control_synced);
    assert!(h_sync.tcpc.is_vsafe0v_timer_active());
    assert!(!is_lease_closed(&sync_peer));
    assert!(!h_sync.advance(HALF_DEBOUNCE));

    h_sync.tcpc.clear_events();
    h_sync.tcpc.hw().faults.role_write = Fault::Ok;
    h_sync.sync(None).unwrap();
    assert!(h_sync.tcpc.status().role_control_synced);
    assert!(h_sync.tcpc.is_vbus_discharge_armed());
    assert!(h_sync.tcpc.is_vsafe0v_timer_active());
    assert!(!is_lease_closed(&sync_peer));
    assert!(h_sync.tcpc.events().is_empty());

    assert!(h_sync.advance(REMAINING_DEBOUNCE));
    assert!(is_lease_closed(&sync_peer));
    assert!(!h_sync.tcpc.is_vbus_discharge_armed());
    assert_eq!(h_sync.tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: true }]);
}

/// Verifies that entering `AttachWait.SRC` while an active `vSafe0V` debounce is running and VBUS
/// bounced above `vSafe0V` immediately cancels `vsafe0v_timer`, re-strobes `ForceDischarge` on
/// sub-`vVBUSPresent` residual VBUS, and skips clamping live 5 V partner VBUS while keeping
/// `DischargeTimeout` armed.
#[fuchsia::test]
fn test_attach_wait_src_entry_cancels_vsafe0v_and_rearms_discharge_on_bounce() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE)
            .with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
            .with_discharge_timeout(DEFAULT_DISCHARGE_TIMEOUT)
    });
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    // 1. `Safe0V -> Gap` bounce on entering `AttachWait.SRC` cancels `vsafe0v_timer` and
    // immediately re-strobes hardware discharge.
    let (vsafe0v_lease, vsafe0v_peer) = zx::EventPair::create();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(Some(vsafe0v_lease)).unwrap();
    assert!(h.tcpc.is_vsafe0v_timer_active());
    assert!(!is_lease_closed(&vsafe0v_peer));

    h.tcpc.clear_discharge_writes();
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    let (cc_lease, cc_peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(cc_lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(is_lease_closed(&vsafe0v_peer));
    assert!(!is_lease_closed(&cc_peer));
    assert!(!h.tcpc.is_vsafe0v_timer_active());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.hw().hw_discharge_bleeding);
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);

    // 2. `Safe0V -> Present` live 5 V bounce on entering `AttachWait.SRC` cancels `vsafe0v_timer`,
    // avoids clamping live VBUS, and keeps `AttachWait.SRC` bounded by `DischargeTimeout` with the
    // CC alert's wake lease retained.
    h.cc_alert(OPEN, None).unwrap();
    let (vsafe0v_lease2, vsafe0v_peer2) = zx::EventPair::create();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(Some(vsafe0v_lease2)).unwrap();
    assert!(h.tcpc.is_vsafe0v_timer_active());
    assert!(!is_lease_closed(&vsafe0v_peer2));

    h.tcpc.clear_discharge_writes();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    let (cc_lease2, cc_peer2) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(cc_lease2)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(is_lease_closed(&vsafe0v_peer2));
    assert!(!is_lease_closed(&cc_peer2));
    assert!(!h.tcpc.is_vsafe0v_timer_active());
    assert!(h.tcpc.discharge_writes().is_empty());

    assert!(h.advance(CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(is_lease_closed(&cc_peer));
    assert!(!is_lease_closed(&cc_peer2));
    h.cancel_scope();
}

/// Verifies that `retry_source_attach` invalidates the confirmed `vbus_discharge` cache when it
/// cancels an active `vSafe0V` debounce timer, so a `Safe0V -> Gap` bounce emits a fresh `0 -> 1`
/// `ForceDischarge` edge before entering `DischargeTimeout`.
#[fuchsia::test]
fn test_retry_source_attach_rearms_discharge_after_vsafe0v_bounce() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEBOUNCE)
            .with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
            .with_discharge_timeout(DEFAULT_DISCHARGE_TIMEOUT)
    });
    h.sync(None).unwrap();

    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    // Supply loss while VBUS is in the gap arms `ForceDischarge`, then dipping to `vSafe0V` starts
    // the `vSafe0V` debounce timer while `vbus_discharge` remains `Enabled { confirmed: true }`.
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.source_supply_lost(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_vsafe0v_timer_active());

    // VBUS bounces above `vSafe0V` before `vsafe0v_debounce` expires, and `retry_source_attach`
    // must re-strobe `write_vbus_discharge(true)` (`0 -> 1` edge) rather than skipping it.
    h.tcpc.clear_discharge_writes();
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.retry_source_attach(None).unwrap();
    assert!(!h.tcpc.is_vsafe0v_timer_active());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    h.cancel_scope();
}
