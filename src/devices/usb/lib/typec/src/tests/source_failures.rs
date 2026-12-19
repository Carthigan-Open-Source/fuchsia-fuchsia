// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Source VBUS failure, `AttachWait.SRC` discharge bound, `ErrorRecovery`, stuck-source
//! self-disable, `retry_source_attach`, and `EnableHold` cut-before-hold tests.

use super::*;

/// Discharge bound used across the fake-time timeout tests.
const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(300);
const T_ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(100);
const PARTIAL_HOLD_DELAY: zx::BootDuration = zx::BootDuration::from_millis(25);

/// Builds a fake-time harness with zero debounce delays and `T_ERROR_RECOVERY`.
fn hold_harness() -> FakeTimeHarness {
    FakeTimeHarness::new(OPEN, |config| {
        config
            .with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(T_ERROR_RECOVERY)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    })
}

/// Verifies that when VBUS does not reach `vSafe0V` within the discharge bound in `AttachWait.SRC`,
/// the port exits through `ErrorRecovery` (R2.5 §4.5.2.2.8.2): CC opens, then `Unattached.SNK`
/// presents the DRP seed and restarts detection.
#[fuchsia::test(logging = false)]
fn test_attach_wait_src_discharge_timeout_enters_error_recovery() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();

    // A Sink partner appears while residual VBUS stays above `vSafe0V`.
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.clear_role_writes();
    let toggles = h.tcpc.hw().toggle_count;

    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.role_writes(), vec![RoleControl::FORCE_OPEN, RoleControl::DRP_RD]);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.hw().toggle_count, toggles + 1);
}

/// Verifies that VBUS rising during `tCCDebounce` in an `AttachWait.SRC` entered at `vSafe0V` is
/// still loaded and bounded (R2.5 §4.5.2.2.8.1-2): discharge arms at `tCCDebounce` expiry while
/// holding the wake lease, and the port exits through `ErrorRecovery` after `discharge_timeout`.
#[fuchsia::test(logging = false)]
fn test_attach_wait_src_vbus_rising_after_entry_is_discharged_and_bounded() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(DEFAULT_T_CC_DEBOUNCE).with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.sync(None).unwrap();

    // A Sink partner appears at `vSafe0V`, so entry neither arms discharge nor bounds the wait.
    let (lease, lease_peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.is_discharge_timer_active());

    // VBUS rises before `tCCDebounce` ends.
    h.tcpc.set_vsafe0v(false);
    h.advance_to_expiry(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.is_discharge_timer_active());
    assert!(!is_lease_closed(&lease_peer));
    h.tcpc.clear_role_writes();

    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.role_writes(), vec![RoleControl::FORCE_OPEN, RoleControl::DRP_RD]);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 1);
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that a second consecutive `AttachWait.SRC` discharge timeout holds the attachable Sink
/// partner (`HoldReason::DischargeTimeout`) until unplug without disabling the port, and that an
/// intervening attach and unplug resets the consecutive count so a later timeout enters
/// `ErrorRecovery` again.
#[fuchsia::test(logging = false)]
fn test_repeated_attach_wait_src_discharge_timeout_holds_partner() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();

    // First timeout exits through `ErrorRecovery` to `Unattached.SNK`.
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    // An intervening attach and unplug resets the consecutive count, so the next timeout enters
    // `ErrorRecovery` (`Unattached.SNK`) rather than holding.
    h.tcpc.set_vsafe0v(true);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    // Toggling re-detects the still-connected Sink while VBUS remains above `vSafe0V`.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.tcpc.clear_role_writes();
    h.tcpc.clear_events();
    let toggles = h.tcpc.hw().toggle_count;

    // Second consecutive timeout holds the partner in `AttachWait.SRC` without disabling.
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::DischargeTimeout));
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(h.tcpc.role_writes().is_empty());
    assert_eq!(h.tcpc.hw().toggle_count, toggles);
    assert!(h.tcpc.events().is_empty());
    assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 3);

    // `retry_source_attach` and VBUS faults do not restart or override the discharge-timeout hold.
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.retry_source_attach(None).await }).unwrap();
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::DischargeTimeout));
    let faults_before = h.tcpc.telemetry().vbus_fault_count;
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_vbus_fault(None).await }).unwrap();
    assert_eq!(h.tcpc.telemetry().vbus_fault_count, faults_before);
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::DischargeTimeout));

    // Once the partner unplugs (`OPEN`), `Unattached.SNK` resumes and a subsequent replug at
    // `vSafe0V` attaches normally.
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.hold_reason(), None);
    h.tcpc.set_vsafe0v(true);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that `AttachWait.SRC` still bounds its wait for `vSafe0V` and holds the caller's wake
/// lease across `ErrorRecovery` even when arming VBUS discharge fails (R2.5 §4.5.2.2.8.2).
#[fuchsia::test(logging = false)]
fn test_attach_wait_src_failed_discharge_write_times_out_holding_wake_lease() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_error_recovery(DEFAULT_T_ERROR_RECOVERY).with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.sync(None).unwrap();

    h.tcpc.set_vsafe0v(false);
    h.tcpc.hw().faults.discharge = Fault::Always;
    let (lease, lease_peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!is_lease_closed(&lease_peer));

    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert!(!is_lease_closed(&lease_peer));

    h.advance_to_expiry(DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that a failed discharge disarm at attach retries once (succeeding when the failure is
/// transient) and, if still failing, aborts the attach and holds the partner in `AttachWait`
/// rather than sinking or sourcing against an armed discharge load.
#[fuchsia::test(logging = false)]
async fn test_failed_discharge_disarm_at_attach_retries_then_holds_partner() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    // 1. A transient disarm write failure succeeds on the immediate retry and commits
    // `Attached.SRC`.
    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.hw().faults.discharge = Fault::Once;
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!tcpc.is_vbus_discharge_armed());
    assert!(tcpc.is_vbus_source_enabled());

    // 2. A persistent disarm write failure aborts the attach and holds the partner in
    // `AttachWait.SRC`.
    settle_cc(&tcpc, OPEN).await;
    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.hw().faults.discharge = Fault::Always;
    tcpc.set_vsafe0v(true);
    assert!(tcpc.handle_vbus_change(None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert!(tcpc.is_vbus_discharge_armed());
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().source_attach_failure_count, 1);
}

/// Verifies that when a held `AttachWait.SRC` partner reaches `vSafe0V` before the discharge bound
/// fires, expiry disarms discharge cleanly without counting a timeout or entering `ErrorRecovery`.
#[fuchsia::test(logging = false)]
fn test_held_attach_wait_src_reaching_vsafe0v_disarms_without_timeout() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.set_vsafe0v(false);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_vbus_fault(None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    // VBUS reaches `vSafe0V` before the bound expires.
    h.tcpc.set_vsafe0v(true);
    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.hold_reason().is_some());
    assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 0);
}

/// Verifies that a partner held in `AttachWait.SRC` after a VBUS fault stays held when VBUS never
/// reaches `vSafe0V`, rather than cycling through `ErrorRecovery`.
#[fuchsia::test(logging = false)]
fn test_held_attach_wait_src_discharge_timeout_stays_held() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    // Something keeps VBUS up after the fault cuts the sourced VBUS.
    h.tcpc.set_vsafe0v(false);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_vbus_fault(None).await }).unwrap();
    assert!(h.tcpc.hold_reason().is_some());
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.clear_role_writes();

    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.hold_reason().is_some());
    assert!(h.tcpc.role_writes().is_empty());
}

/// Verifies that a port-type change requested during `ErrorRecovery` defers behind
/// `tErrorRecovery` with CC open (R2.5 §4.5.2.2.2), then presents the new port type's
/// terminations without loading VBUS again.
#[fuchsia::test(logging = false)]
fn test_port_type_change_during_error_recovery_waits_for_t_error_recovery() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(DEFAULT_T_CC_DEBOUNCE)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.sync(None).unwrap();
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(DEFAULT_T_CC_DEBOUNCE);
    h.advance_to_expiry(DISCHARGE_TIMEOUT - DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    h.tcpc.clear_role_writes();

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_port_type(PortType::Sink, None).await }).unwrap();
    assert!(h.tcpc.role_writes().is_empty());

    h.advance_to_expiry(DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert!(!h.tcpc.is_vbus_discharge_armed());
}

/// Verifies that `retry_source_attach` re-qualifies a partner held after a failed Source attach,
/// loading residual VBUS down to `vSafe0V` before entering `Attached.SRC` (R2.5 §4.5.2.2.8.1-2),
/// and leaves a partner held for unattachable terminations (`SRC.Ra/SRC.Ra`) alone.
#[fuchsia::test(logging = false)]
async fn test_retry_source_attach_after_failed_attach() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    tcpc.retry_source_attach(None).await.unwrap();
    assert!(tcpc.typec_state().is_unattached());

    tcpc.hw().faults.attach = Fault::Always;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert!(!tcpc.is_vbus_source_enabled());

    // Residual VBUS is loaded down first; the attach completes only at `vSafe0V`.
    tcpc.hw().faults.attach = Fault::Ok;
    tcpc.set_vsafe0v(false);
    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.hold_reason(), None);
    assert!(tcpc.is_vbus_discharge_armed());
    assert!(!tcpc.is_vbus_source_enabled());

    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!tcpc.is_vbus_discharge_armed());
    assert!(tcpc.is_vbus_source_enabled());

    settle_cc(&tcpc, OPEN).await;
    settle_cc(&tcpc, SRC_RA_RA).await;
    assert!(tcpc.hold_reason().is_some());
    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
}

/// Verifies that `retry_source_attach` does not supply VBUS again to a partner held after a VBUS
/// fault (which stays held until it is unplugged), while reaching `vSafe0V` disarms VBUS discharge
/// without invoking `on_vsafe0v`.
#[fuchsia::test(logging = false)]
async fn test_retry_source_attach_ignores_vbus_fault_hold() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.set_vsafe0v(false);
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert!(tcpc.hold_reason().is_some());
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.clear_events();
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert!(tcpc.events().is_empty());

    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;

    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert!(!tcpc.is_vbus_source_enabled());
}

/// Verifies that `handle_vbus_fault` and `handle_source_supply_lost` during an in-flight
/// `tSRCDisconnect` cancel the disconnect, restore committed CC for bounce-backs so the hold stays
/// intact, re-sample CC so a real unplug exits `Held` to `Unattached`, and leave an
/// `UnsupportedAccessory` hold untouched.
#[fuchsia::test(logging = false)]
fn test_source_teardown_during_src_disconnect_preserves_hold_or_exits_on_unplug() {
    const SRC_DISCONNECT: zx::BootDuration = zx::BootDuration::from_millis(10);
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_src_disconnect(SRC_DISCONNECT));
    h.sync(None).unwrap();

    // 1. VBUS fault during `tSRCDisconnect` when CC bounces back to `SRC.Rd` keeps the partner
    // held for `VbusFault` rather than re-attaching and sourcing VBUS again.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "disconnect");

    h.tcpc.set_cc(SRC_CC1);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_vbus_fault(None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::VbusFault));
    assert_eq!(h.tcpc.telemetry().debounce_cancelled_count, 1);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(!h.tcpc.is_vbus_source_enabled());

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::VbusFault));
    assert!(!h.tcpc.is_vbus_source_enabled());

    // 2. Supply loss during `tSRCDisconnect` retries a transient CC read failure and exits `Held`
    // to `Unattached.SNK` when CC stays `Open`.
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "disconnect");

    h.tcpc.hw().faults.cc_read = Fault::Once;
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_source_supply_lost(None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(h.tcpc.telemetry().debounce_cancelled_count, 2);

    // 3. A VBUS fault reported while held for `UnsupportedAccessory` (`SRC.Ra/SRC.Ra`) leaves that
    // hold reason and `vbus_fault_count` untouched.
    let faults_before = h.tcpc.telemetry().vbus_fault_count;
    h.cc_alert(SRC_RA_RA, None).unwrap();
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::UnsupportedAccessory));

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_vbus_fault(None).await }).unwrap();
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::UnsupportedAccessory));
    assert_eq!(h.tcpc.telemetry().vbus_fault_count, faults_before);
}

/// Verifies that when an unheld `AttachWait.SRC` partner reaches `vSafe0V` before
/// `discharge_timeout` without a `handle_vbus_change` alert, timer expiry disarms discharge and
/// qualifies the partner into `Attached.SRC` with the wake lease forwarded.
#[fuchsia::test]
fn test_unheld_attach_wait_src_reaching_vsafe0v_at_discharge_timeout_attaches() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();

    h.tcpc.set_vsafe0v(false);
    let (lease, lease_peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.hold_reason(), None);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(!is_lease_closed(&lease_peer));
    h.tcpc.clear_events();

    // VBUS reaches `vSafe0V` silently before the bound expires.
    h.tcpc.set_vsafe0v(true);
    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 0);
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Source, lease: true }]
    );
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that `retry_source_attach` loads VBUS and starts the `discharge_timeout` bound when
/// VBUS rises above `vSafe0V` between `is_vbus_safe0v` and `handle_vbus_change`.
#[fuchsia::test(logging = false)]
fn test_retry_source_attach_bounds_late_vbus_rise() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();

    h.tcpc.hw().faults.attach = Fault::Always;
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::AttachFailed));
    h.tcpc.hw().faults.attach = Fault::Ok;

    let vsafe0v_read = h.tcpc.vsafe0v_read_gate().clone();
    let mut arm_gate = pin!(vsafe0v_read.arm());
    let Poll::Ready((guard, rx)) = h.exec.run_until_stalled(&mut arm_gate) else {
        panic!("vsafe0v_read.arm() should succeed immediately");
    };
    let (lease, lease_peer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    let mut retry = pin!(tcpc.retry_source_attach(Some(lease)));
    assert!(h.exec.run_until_stalled(&mut retry).is_pending());
    assert!(h.exec.run_until_stalled(&mut pin!(rx)).is_ready());

    // First `is_vbus_safe0v()` already sampled `Ok(true)`; raise VBUS before the second read in
    // `handle_vbus_change`.
    h.tcpc.set_vsafe0v(false);
    drop(guard);
    assert!(h.exec.run_until_stalled(&mut retry).is_ready());
    h.flush();

    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.hold_reason(), None);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(!is_lease_closed(&lease_peer));

    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that a transient status-read failure during `retry_source_attach` at steady `vSafe0V`
/// restores `Held` with the original `HoldReason` so a follow-up `retry_source_attach` succeeds.
#[fuchsia::test(logging = false)]
fn test_retry_source_attach_read_error_restores_held_reason() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_source_supply_lost(None).await }).unwrap();
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::SupplyLost));

    h.tcpc.hw().faults.cc_read = Fault::Once;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.retry_source_attach(None).await }).is_err());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::SupplyLost));

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.retry_source_attach(None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that a transient `CC_STATUS` read failure during `handle_discharge_timeout`'s `vSafe0V`
/// qualification recovers to `Unattached.SNK` and re-detects the partner instead of stranding
/// `WaitingForVbus`.
#[fuchsia::test(logging = false)]
fn test_discharge_timeout_vsafe0v_read_error_recovers_to_unattached() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();

    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);

    h.tcpc.set_vsafe0v(true);
    h.tcpc.hw().faults.cc_read = Fault::Once;
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that `handle_vbus_fault` cuts VBUS before `on_partner_detached` and holds the
/// partner in `AttachWait.SRC` (keeping `PortType::Drp`) until it is unplugged during a Source
/// session, and is ignored during a Sink session.
#[fuchsia::test(logging = false)]
async fn test_vbus_fault_holds_source_partner() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    tcpc.clear_source_writes();
    settle_cc(&tcpc, SRC_CC1).await;

    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.hw().source_enabled_at_detach, Some(false));
    assert_eq!(tcpc.source_writes(), vec![true, false]);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert_eq!(tcpc.telemetry().disconnect_count, 1);
    assert_eq!(tcpc.telemetry().vbus_fault_count, 1);
    assert_eq!(tcpc.hold_reason(), Some(HoldReason::VbusFault));

    // A repeated fault while already held for `vbus_fault` does not re-count or re-write VBUS.
    let discharge_writes = tcpc.discharge_writes().len();
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.telemetry().vbus_fault_count, 1);
    assert_eq!(tcpc.hold_reason(), Some(HoldReason::VbusFault));
    assert_eq!(tcpc.source_writes(), vec![true, false]);
    assert_eq!(tcpc.discharge_writes().len(), discharge_writes);

    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    settle_cc(&tcpc, SNK_CC1).await;
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
}

/// Verifies that `AttachWait.SRC` discharges residual VBUS until `vSafe0V` and that discharge is
/// stopped before VBUS is sourced on `Attached.SRC`.
#[fuchsia::test]
async fn test_attach_wait_src_discharges_until_vsafe0v() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    tcpc.clear_discharge_writes();
    tcpc.clear_source_writes();

    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.discharge_writes(), vec![true, false]);
    assert_eq!(tcpc.source_writes(), vec![true]);
}

/// Verifies that a VBUS fault during `AttachWait.SRC` (before callbacks committed) holds the
/// partner without invoking `on_partner_detached`.
#[fuchsia::test(logging = false)]
async fn test_vbus_fault_during_attach_wait_src_holds_without_detach() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    tcpc.clear_source_writes();

    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    tcpc.handle_vbus_fault(None).await.unwrap();
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Detached { .. }), 0);
    assert!(tcpc.hold_reason().is_some());
    assert!(tcpc.source_writes().is_empty());
}

/// Verifies that Inspect reports the Source-side state: the `PortType`, the last `ROLE_CONTROL`
/// written, sourced VBUS, and why a partner is held (a failed attach, then a VBUS fault).
#[fuchsia::test(logging = false)]
async fn test_inspect_source_session_and_held_partner() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    let inspect = |tcpc: &FakeTcpc| {
        let inspector = fuchsia_inspect::Inspector::default();
        tcpc.record_typec_inspect(inspector.root());
        inspector
    };
    assert_data_tree!(inspect(&tcpc), root: contains {
        port_type: "drp",
        role_control: "DRP Rd",
        partner_held: false,
        partner_held_reason: "none",
    });

    tcpc.hw().faults.attach = Fault::Always;
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.hw().faults.attach = Fault::Ok;
    assert_data_tree!(inspect(&tcpc), root: contains {
        typec_state: "AttachWait.SRC",
        partner_held: true,
        partner_held_reason: "attach_failed",
        source_attach_failure_count: 1u64,
    });

    settle_cc(&tcpc, OPEN).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_data_tree!(inspect(&tcpc), root: contains {
        typec_state: "Attached.SRC",
        vbus_source_enabled: true,
        role_control: "Rp/Rp",
        partner_held_reason: "none",
    });

    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_data_tree!(inspect(&tcpc), root: contains {
        typec_state: "AttachWait.SRC",
        vbus_source_enabled: false,
        partner_held: true,
        partner_held_reason: "vbus_fault",
        vbus_fault_count: 1u64,
    });
}

/// Verifies that when VBUS sourcing cannot be stopped after the Sink partner leaves, the port is
/// disabled instead of looking for a connection while it drives VBUS, and that `set_port_type`
/// returns the error when its Source teardown cannot cut VBUS (marking `ROLE_CONTROL` unsynced if
/// forcing CC open also fails so the next CC alert resyncs `FORCE_OPEN`).
#[fuchsia::test(logging = false)]
async fn test_failed_vbus_cut_disables_port() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);
    tcpc.sync_initial_state(None).await.unwrap();
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.hw().faults.source_disable = Fault::Always;
    let toggles = tcpc.hw().toggle_count;
    // Pin that stuck-source physical detach enters `Disabled` and writes `FORCE_OPEN` before
    // `on_partner_detached` runs.
    tcpc.set_cc(OPEN);
    let (detach_hold, detach_started) = tcpc.detach_gate().arm().await;
    tcpc.handle_cc_status(None).await.unwrap();
    let mut wait_fut = pin!(tcpc.wait_for_debounce());
    poll_until_oneshot(wait_fut.as_mut(), detach_started).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    drop(detach_hold);
    wait_fut.await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.hw().toggle_count, toggles);
    tcpc.assert_has_event(|e| matches!(e, CallbackEvent::Detached { .. }));
    tcpc.assert_has_event(|e| {
        *e == CallbackEvent::PortDisabled {
            reason: DisableReason::SourceStuck {
                detached_partner: true,
                vbus_source_enabled: true,
                vconn_enabled: false,
            },
            role: Some(RoleControl::FORCE_OPEN),
            lease: false,
        }
    });
    let telemetry = tcpc.telemetry();
    assert_eq!((telemetry.disconnect_count, telemetry.source_stuck_count), (1, 1));

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.typec_state().is_unattached());
    assert_eq!(tcpc.hw().toggle_count, toggles + 1);

    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), None);
    assert_eq!(tcpc.telemetry().disable_failure_count, 1);

    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    tcpc.hw().faults.source_disable = Fault::Ok;
}

/// Verifies that a VBUS fault whose cut keeps failing enters `Disabled` and writes `FORCE_OPEN`
/// before `on_partner_detached`, instead of holding the partner, so no Sink attach can follow while
/// VBUS may still be sourced, and counts the detach once.
#[fuchsia::test(logging = false)]
async fn test_vbus_fault_with_stuck_source_disables_port() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);
    tcpc.sync_initial_state(None).await.unwrap();
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.clear_sink_writes();
    // Pin that stuck-source self-disable enters `Disabled` and writes `FORCE_OPEN` before
    // `on_partner_detached` runs.
    let (detach_hold, detach_started) = tcpc.detach_gate().arm().await;
    let mut fault_fut = pin!(tcpc.handle_vbus_fault(None));
    poll_until_oneshot(fault_fut.as_mut(), detach_started).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    drop(detach_hold);
    assert!(fault_fut.await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    let events = tcpc.events();
    let detached = events.iter().position(|e| matches!(e, CallbackEvent::Detached { .. })).unwrap();
    let disabled =
        events.iter().position(|e| matches!(e, CallbackEvent::PortDisabled { .. })).unwrap();
    assert!(detached < disabled, "{events:?}");

    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.sink_writes().is_empty());
    let telemetry = tcpc.telemetry();
    assert_eq!((telemetry.disconnect_count, telemetry.source_stuck_count), (1, 1));
    tcpc.hw().faults.source_disable = Fault::Ok;
}

/// Verifies that `handle_vbus_fault` while the port is `Disabled` with VBUS sourcing stuck on
/// counts `vbus_fault_count`, retries cutting VBUS, and arms residual VBUS discharge once the cut
/// succeeds without re-emitting `on_port_disabled`, and is a no-op once VBUS sourcing is off.
#[fuchsia::test(logging = false)]
async fn test_vbus_fault_while_disabled_with_stuck_source_cuts_and_discharges() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);
    tcpc.sync_initial_state(None).await.unwrap();
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    // Detach with `faults.source_disable = Fault::Always` so the port self-disables with VBUS
    // stuck on.
    tcpc.set_vsafe0v(false);
    tcpc.hw().faults.source_disable = Fault::Always;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.telemetry().vbus_fault_count, 0);

    // While VBUS still cannot be cut, `handle_vbus_fault` and `handle_source_supply_lost` return
    // `Err` while keeping the port disabled.
    assert!(tcpc.handle_vbus_fault(None).await.is_err());
    assert!(tcpc.handle_source_supply_lost(None).await.is_err());
    assert_eq!(tcpc.telemetry().vbus_fault_count, 1);

    // Once the supply can be cut, `handle_vbus_fault` cuts VBUS, arms discharge, and counts 1 fault
    // without re-running `on_port_disabled`.
    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.clear_events();
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_discharge_armed());
    assert!(tcpc.events().is_empty());
    let telemetry = tcpc.telemetry();
    assert_eq!((telemetry.vbus_fault_count, telemetry.source_stuck_count), (2, 1));

    // With VBUS sourcing now off, another fault alert while disabled is a no-op.
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.telemetry().vbus_fault_count, 2);
}

/// Verifies that losing the VBUS supply in `Attached.SRC` cuts VBUS, runs `on_partner_detached`,
/// and holds the partner in `AttachWait.SRC` as a retryable failed attach that
/// `retry_source_attach` re-qualifies, and that it is a no-op while not sourcing.
#[fuchsia::test(logging = false)]
async fn test_source_supply_lost_holds_partner_for_retry() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    tcpc.handle_source_supply_lost(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.telemetry().source_supply_lost_count, 0);

    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.clear_events();
    tcpc.handle_source_supply_lost(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.hw().source_enabled_at_detach, Some(false));
    assert_eq!(tcpc.events(), vec![CallbackEvent::Detached { lease: false }]);
    assert_eq!(tcpc.hold_reason(), Some(HoldReason::SupplyLost));
    let telemetry = tcpc.telemetry();
    assert_eq!(telemetry.source_supply_lost_count, 1);
    // The attach itself succeeded, so it counts neither as a failure nor against `attach_count`.
    assert_eq!((telemetry.source_attach_failure_count, telemetry.attach_count), (0, 2));

    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());
}

/// Verifies that (1) a failed `write_vbus_discharge(false)` during an `AttachWait.SRC` discharge
/// timeout re-arms one follow-up timeout bound so `Unattached.SNK` does not stay blocked in
/// `DisarmFailed` forever, and (2) a second consecutive `AttachWait.SRC` timeout holds the Sink
/// partner (`HoldReason::DischargeTimeout`) without disabling and releases its wake lease.
#[fuchsia::test(logging = false)]
fn test_attach_wait_src_disarm_retry_and_second_timeout_hold() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.sync(None).unwrap();

    // 1. Fail both disarm attempts on the first `AttachWait.SRC` timeout: `ErrorRecovery` enters
    // `Unattached.SNK` while the failed disarm keeps a single retry bound alive, which then
    // disarms discharge on expiry.
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.hw().faults.discharge = Fault::Always;
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");

    h.tcpc.hw().faults.discharge = Fault::Ok;
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(h.tcpc.hw().toggling);
    assert_eq!(h.tcpc.pending_timer(), "none");

    // 2. Trigger the second consecutive `AttachWait.SRC` timeout with a wake lease: the Sink
    // partner stays held (`HoldReason::DischargeTimeout`), no recovery timer is armed, and the
    // wake lease is released cleanly.
    let (lease, peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::DischargeTimeout));
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(is_lease_closed(&peer));
}

/// Verifies that a partner held after a failed `FORCE_OPEN` disable is tagged
/// `HoldReason::DisableFailed` (`"disable_failed"`), cannot be restarted by
/// `retry_source_attach()`, and ignores VBUS faults until unplugged.
#[fuchsia::test(logging = false)]
async fn test_retry_source_attach_ignores_failed_disable_hold() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.hold_reason(), Some(HoldReason::DisableFailed));

    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.hold_reason(), Some(HoldReason::DisableFailed));

    let faults_before = tcpc.telemetry().vbus_fault_count;
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.telemetry().vbus_fault_count, faults_before);
    assert_eq!(tcpc.hold_reason(), Some(HoldReason::DisableFailed));

    // Unplugging clears the hold and allows the next Sink partner to attach cleanly.
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that negative `RecoveryConfig` delays clamp cleanly to `0ms`.
#[test]
fn test_recovery_config_clamps_negative_delays() {
    let clamped = RecoveryConfig::new(
        zx::BootDuration::from_millis(-10),
        zx::BootDuration::from_millis(-20),
        2,
    );
    assert_eq!(clamped.delay_for_attempt(1), Some(zx::BootDuration::ZERO));
    assert_eq!(clamped.delay_for_attempt(2), Some(zx::BootDuration::ZERO));
    assert_eq!(clamped.delay_for_attempt(3), None);
}

/// Verifies that client `set_enabled(false)` failing both `FORCE_OPEN` and VBUS cut leaves
/// `ROLE_CONTROL` unsynced, and a follow-up VBUS alert cuts stuck VBUS, arms discharge, and
/// resyncs `FORCE_OPEN` while staying `Disabled`.
#[fuchsia::test(logging = false)]
fn test_client_disable_force_open_and_cut_failure_recovers_on_vbus_alert() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.hw().faults.role_write = Fault::Always;
    h.tcpc.hw().faults.source_disable = Fault::Always;
    h.tcpc.set_vsafe0v(false);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert!(!h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), None);
    assert_eq!(h.tcpc.telemetry().disable_failure_count, 1);
    assert_eq!(h.tcpc.pending_timer(), "none");

    h.tcpc.hw().faults.source_disable = Fault::Ok;
    h.tcpc.hw().faults.role_write = Fault::Ok;
    h.tcpc.clear_events();
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    h.tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 0);

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 0);
    assert!(h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
}

/// Verifies that when disarming VBUS discharge fails at an `AttachWait.SRC` discharge timeout,
/// (a) completing the follow-up `Unattached` disarm retry does not double-count
/// `discharge_timeout_count`, and (b) re-entering `AttachWait.SRC` before that retry fires clears
/// the retry timer and receives a full `discharge_timeout` window with wake lease.
#[fuchsia::test(logging = false)]
fn test_attach_wait_src_disarm_retry_reentry_full_window_and_single_count() {
    const HALF_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(150);

    // (a) Follow-up disarm retry finishing in `Unattached.SNK` keeps `discharge_timeout_count == 1`.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_cc_debounce(zx::BootDuration::ZERO)
                .with_pd_debounce(zx::BootDuration::ZERO)
                .with_error_recovery(zx::BootDuration::ZERO)
                .with_discharge_timeout(DISCHARGE_TIMEOUT)
        });
        h.sync(None).unwrap();
        h.tcpc.set_vsafe0v(false);
        h.cc_alert(SRC_CC1, None).unwrap();
        h.tcpc.hw().faults.discharge = Fault::Always;
        h.advance_to_expiry(DISCHARGE_TIMEOUT);
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 1);
        assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");

        h.tcpc.hw().faults.discharge = Fault::Ok;
        h.advance_to_expiry(DISCHARGE_TIMEOUT);
        assert!(!h.tcpc.is_vbus_discharge_armed());
        assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 1);
    }

    // (b) Re-entering `AttachWait.SRC` mid-retry grants a full `DISCHARGE_TIMEOUT` window.
    let mut h2 = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h2.sync(None).unwrap();
    h2.tcpc.set_vsafe0v(false);
    h2.cc_alert(SRC_CC1, None).unwrap();
    h2.tcpc.hw().faults.discharge = Fault::Always;
    h2.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h2.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h2.tcpc.pending_timer(), "discharge_timeout");

    h2.tcpc.hw().faults.discharge = Fault::Ok;
    assert!(!h2.advance(HALF_TIMEOUT));
    let (lease, peer) = zx::EventPair::create();
    h2.cc_alert(SRC_CC1, Some(lease)).unwrap();
    assert_eq!(h2.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!is_lease_closed(&peer));

    // Must not trip at `DISCHARGE_TIMEOUT - HALF_TIMEOUT`, only after the full `DISCHARGE_TIMEOUT`.
    assert!(!h2.advance(HALF_TIMEOUT));
    assert_eq!(h2.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!is_lease_closed(&peer));
    h2.advance_to_expiry(DISCHARGE_TIMEOUT - HALF_TIMEOUT);
    assert!(!h2.tcpc.is_disabled());
    assert_eq!(h2.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h2.tcpc.hold_reason(), Some(HoldReason::DischargeTimeout));
    assert!(is_lease_closed(&peer));
}

/// Verifies that `recover_from_reset` while already `Disabled` with stuck VBUS (not confirmed off
/// before reset) avoids double-counting `source_stuck_count`, keeps the port disabled, and
/// recovers on a later alert or `set_enabled(true)`.
#[fuchsia::test(logging = false)]
fn test_recover_from_reset_while_disabled_with_stuck_source_retries_cut_on_alert() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.sync(None).unwrap();

    // 1. Client `set_enabled(false)` leaves VBUS stuck (`Enabled`); a controller reset retries the
    // cut without double-counting `source_stuck_count`, and a later VBUS alert stops it
    // while keeping the port disabled.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.hw().faults.source_disable = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    assert_eq!(h.tcpc.telemetry().source_stuck_count, 1);

    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.telemetry().source_stuck_count, 1);

    h.tcpc.hw().faults.source_disable = Fault::Ok;
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.pending_timer(), "none");

    // 2. `SourceStuck` self-disable preserves `source_stuck_count` across a reset and
    // recovers cleanly on `set_enabled(true)`.
    h.tcpc.set_cc(OPEN);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.hw().faults.source_disable = Fault::Always;
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.telemetry().source_stuck_count, 2);

    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.telemetry().source_stuck_count, 2);

    h.tcpc.hw().faults.source_disable = Fault::Ok;
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(!h.tcpc.is_disabled());
}

/// Verifies that an unplug (`Open` CC) or `vSafe0V` alert observed in `Unattached.SNK` after a
/// first `AttachWait.SRC` discharge timeout resets the consecutive-timeout counter so a later
/// unrelated partner enters `ErrorRecovery` instead of holding on its first timeout.
#[fuchsia::test(logging = false)]
fn test_unattached_open_cc_and_vsafe0v_reset_consecutive_discharge_timeouts() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.sync(None).unwrap();

    // Case 1: 1st timeout -> `ErrorRecovery` -> `Unattached.SNK`, then `Open` CC alert resets the
    // consecutive timeout count.
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.cc_alert(OPEN, None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_disabled());

    // Case 2: After `ErrorRecovery` -> `Unattached.SNK`, `vSafe0V` arriving on `handle_vbus_change`
    // also resets the consecutive timeout count even though discharge was already stopped.
    h.cc_alert(OPEN, None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_vbus_discharge_armed());

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_disabled());
}

/// Verifies `pending_timer == "error_recovery"`, `ErrorRecovery` `ROLE_CONTROL` entry/exit write
/// failures recovering via `handle_vbus_change` (even while CC is `FORCE_OPEN`), and
/// `recover_from_source_qualify_error` write failure recovery.
#[fuchsia::test(logging = false)]
fn test_error_recovery_inspect_timer_and_role_write_failures() {
    const T_ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_error_recovery(T_ERROR_RECOVERY).with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    h.sync(None).unwrap();

    // Case 1: Fail `ROLE_CONTROL` on both `ErrorRecovery` entry (`FORCE_OPEN`) and exit (`DRP_RD`),
    // then recover via `vbus_alert`.
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.hw().faults.role_write = Fault::Always;
    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert_eq!(h.tcpc.telemetry().disable_failure_count, 1);
    assert!(!h.tcpc.is_role_control_synced());

    h.advance_to_expiry(T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.telemetry().enable_failure_count, 1);

    h.tcpc.hw().faults.role_write = Fault::Ok;
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_role_control_synced());
    assert!(!h.tcpc.is_detection_pending());
    assert!(h.tcpc.hw().toggling);

    // Case 2: `FORCE_OPEN` succeeds on entry, only exit `DRP_RD` fails: `on_unattached()` runs on
    // `Unattached.SNK` entry, `FORCE_OPEN` stays in hardware, and a VBUS alert restores `DRP_RD`.
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(h.tcpc.is_role_control_synced());

    let unattached_before = h.tcpc.hw().unattached_count;
    h.tcpc.hw().faults.role_write = Fault::Always;
    h.advance_to_expiry(T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(h.tcpc.is_role_control_synced());
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.hw().unattached_count, unattached_before + 1);
    assert_eq!(h.tcpc.telemetry().enable_failure_count, 2);

    h.tcpc.hw().faults.role_write = Fault::Ok;
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(!h.tcpc.is_detection_pending());
    assert!(h.tcpc.hw().toggling);
    assert_eq!(h.tcpc.hw().unattached_count, unattached_before + 1);

    // Case 3: `recover_from_source_qualify_error` hitting a `ROLE_CONTROL` write failure while
    // switching back from `Unattached.SRC` (`DRP_RP`) to `Unattached.SNK` (`DRP_RD`).
    h.tcpc.set_vbus_present(false);
    h.cc_alert(SNK_CC1, None).unwrap();
    h.cc_alert(OPEN, None).unwrap();
    h.tcpc.set_vbus_present(true);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSrc);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RP));

    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.tcpc.set_vsafe0v(true);
    h.tcpc.hw().faults.cc_read = Fault::Once;
    h.tcpc.hw().faults.role_write = Fault::Always;
    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.telemetry().enable_failure_count, 3);

    h.tcpc.hw().faults.role_write = Fault::Ok;
    h.tcpc.set_cc(OPEN);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
}

/// Verifies that `set_enabled(false)` and `recover_from_reset()` preempt an active non-blocking
/// `TimerKind::ErrorRecovery` immediately without waiting for `tErrorRecovery`.
#[fuchsia::test(logging = false)]
fn test_error_recovery_preempted_by_disable_and_reset() {
    const T_ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(50);

    // 1. `set_enabled(false)` during `ErrorRecovery` enters `Disabled` immediately.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_error_recovery(T_ERROR_RECOVERY).with_discharge_timeout(DISCHARGE_TIMEOUT)
        });
        h.sync(None).unwrap();
        h.tcpc.set_vsafe0v(false);
        h.cc_alert(SRC_CC1, None).unwrap();
        h.advance_to_expiry(DISCHARGE_TIMEOUT);
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        assert_eq!(h.tcpc.pending_timer(), "error_recovery");

        let (lease, observer) = zx::EventPair::create();
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, Some(lease)).await }).unwrap();
        assert!(h.tcpc.is_disabled());
        assert_eq!(h.tcpc.pending_timer(), "none");
        assert!(is_lease_closed(&observer));
        assert!(!h.advance(T_ERROR_RECOVERY));
        assert!(h.tcpc.is_disabled());
        h.cancel_scope();
    }

    // 2. `recover_from_reset()` during `ErrorRecovery` exits to `Unattached.SNK` immediately.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_error_recovery(T_ERROR_RECOVERY).with_discharge_timeout(DISCHARGE_TIMEOUT)
        });
        h.sync(None).unwrap();
        h.tcpc.set_vsafe0v(false);
        h.cc_alert(SRC_CC1, None).unwrap();
        h.advance_to_expiry(DISCHARGE_TIMEOUT);
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);

        h.tcpc.set_cc(OPEN);
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert_eq!(h.tcpc.pending_timer(), "none");
        assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
        assert!(!h.advance(T_ERROR_RECOVERY));
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        h.cancel_scope();
    }
}

/// Verifies that an `AttachWait.SRC` partner held for `VbusFault` transitions into
/// `Held(UnsupportedAccessory)` on `SRC.Ra/SRC.Ra` rather than keeping `VbusFault` across CC swaps.
#[fuchsia::test(logging = false)]
fn test_held_vbus_fault_transitions_to_unsupported_accessory_on_ra_ra() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port);
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_vbus_fault(None).await }).unwrap();
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::VbusFault));

    h.cc_alert(SRC_RA_RA, None).unwrap();
    assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::UnsupportedAccessory));
    assert_eq!(h.tcpc.cc_status(), SRC_RA_RA);
    h.cancel_scope();
}

/// Verifies `tBulkDischarge` (275ms default) bounding `Held(SupplyLost)`: expiry exits via
/// `ErrorRecovery` to `Unattached.SNK`, while `retry_source_attach` and unplug cancel the timer.
#[fuchsia::test(logging = false)]
fn test_supply_lost_bulk_discharge_timeout_and_cancellation() {
    const T_ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(50);

    // 1. Default 275ms `tBulkDischarge` expiry enters `ErrorRecovery`, then exits to `Unattached.SNK`.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(T_ERROR_RECOVERY));
        h.sync(None).unwrap();
        h.cc_alert(SRC_CC1, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.handle_source_supply_lost(None).await }).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
        assert_eq!(h.tcpc.hold_reason(), Some(HoldReason::SupplyLost));
        assert_eq!(h.tcpc.pending_timer(), "bulk_discharge");
        assert_eq!(h.tcpc.active_debounce_direction(), None);

        h.advance_to_expiry(crate::port::DEFAULT_T_BULK_DISCHARGE);
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        assert_eq!(h.tcpc.pending_timer(), "error_recovery");

        h.advance_to_expiry(T_ERROR_RECOVERY);
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert_eq!(h.tcpc.pending_timer(), "none");
        h.cancel_scope();
    }

    // 2. `retry_source_attach` before `tBulkDischarge` cancels the timer and re-attaches.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(T_ERROR_RECOVERY));
        h.sync(None).unwrap();
        h.cc_alert(SRC_CC1, None).unwrap();

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.handle_source_supply_lost(None).await }).unwrap();
        assert_eq!(h.tcpc.pending_timer(), "bulk_discharge");

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.retry_source_attach(None).await }).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
        assert_eq!(h.tcpc.pending_timer(), "none");
        h.cancel_scope();
    }

    // 3. Unplugging before `tBulkDischarge` cancels the timer and exits to `Unattached.SNK`.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(T_ERROR_RECOVERY));
        h.sync(None).unwrap();
        h.cc_alert(SRC_CC1, None).unwrap();

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.handle_source_supply_lost(None).await }).unwrap();
        assert_eq!(h.tcpc.pending_timer(), "bulk_discharge");

        h.cc_alert(OPEN, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert_eq!(h.tcpc.pending_timer(), "none");
        h.cancel_scope();
    }
}

/// Verifies that `set_enabled(true)` cuts a stuck VBUS source *before* entering `EnableHold`:
/// while VBUS cannot be stopped it fails immediately without entering `EnableHold`, once VBUS stops
/// it cuts VBUS and bleeds residual rail immediately before holding for `tErrorRecovery`, and
/// cancelling `EnableHold` via `set_enabled(false)` or scope cancellation releases the wake lease.
#[fuchsia::test(logging = false)]
fn test_client_enable_cuts_stuck_vbus_before_enable_hold() {
    const REMAINING_HOLD: zx::BootDuration = zx::BootDuration::from_nanos(
        T_ERROR_RECOVERY.into_nanos() - PARTIAL_HOLD_DELAY.into_nanos(),
    );

    // 1. Stuck VBUS rejects `set_enabled(true)` immediately without entering `EnableHold`;
    // clearing the fault cuts VBUS before entering `EnableHold` and completes after `tErrorRecovery`.
    let mut h = hold_harness();
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.hw().faults.source_disable = Fault::Always;
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.telemetry().enable_failure_count, 0);

    h.advance(PARTIAL_HOLD_DELAY);
    let tcpc = Arc::clone(&h.tcpc);
    assert_matches!(
        h.run(async move { tcpc.set_enabled(true, None).await }),
        Err(crate::Error::SourceStuck)
    );
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert_eq!(h.tcpc.telemetry().enable_failure_count, 1);

    h.tcpc.hw().faults.source_disable = Fault::Ok;
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    let (lease, peer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    let mut enable_fut = std::pin::pin!(tcpc.set_enabled(true, Some(lease)));
    assert!(h.exec.run_until_stalled(&mut enable_fut).is_pending());
    h.flush();
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&peer));

    h.advance_to_expiry(REMAINING_HOLD);
    assert!(matches!(h.exec.run_until_stalled(&mut enable_fut), Poll::Ready(Ok(()))));
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!is_lease_closed(&peer));

    // Reaching `vSafe0V` disarms the residual discharge timer and releases the forwarded lease.
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(is_lease_closed(&peer));

    // 2. Cancelling `EnableHold` via `set_enabled(false)` after cutting VBUS drops the caller
    // wake lease immediately.
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.hw().faults.source_disable = Fault::Always;
    h.cc_alert(OPEN, None).unwrap();

    h.tcpc.hw().faults.source_disable = Fault::Ok;
    let (lease2, peer2) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    let mut enable_fut = std::pin::pin!(tcpc.set_enabled(true, Some(lease2)));
    assert!(h.exec.run_until_stalled(&mut enable_fut).is_pending());
    h.flush();
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&peer2));

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert_matches!(
        h.exec.run_until_stalled(&mut enable_fut),
        Poll::Ready(Err(crate::Error::EnableCancelled))
    );
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(is_lease_closed(&peer2));

    // 3. Cancelling the actor scope while idle during `EnableHold` releases its wake lease.
    let (lease3, peer3) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    let mut enable_fut = std::pin::pin!(tcpc.set_enabled(true, Some(lease3)));
    assert!(h.exec.run_until_stalled(&mut enable_fut).is_pending());
    h.flush();
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&peer3));

    h.cancel_scope();
    assert!(is_lease_closed(&peer3));
}

/// Verifies that a lease-less `set_enabled(true, None)` arriving mid-`EnableHold` preserves the
/// earlier caller's wake lease on `enable_hold_timer`, and completes with that rescued lease if
/// executed right as `tErrorRecovery` elapses.
#[fuchsia::test(logging = false)]
fn test_enable_hold_keeps_client_lease_mid_hold() {
    let mut h = hold_harness();
    h.sync(None).unwrap();

    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.set_vsafe0v(false);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    let (client_lease, client_peer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    let mut enable_hold = std::pin::pin!(tcpc.set_enabled(true, Some(client_lease)));
    assert!(h.exec.run_until_stalled(&mut enable_hold).is_pending());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&client_peer));

    // A lease-less `set_enabled(true, None)` while `EnableHold` is active must not overwrite
    // `client_lease` on `enable_hold_timer`.
    let tcpc = Arc::clone(&h.tcpc);
    let mut second_hold = std::pin::pin!(tcpc.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut second_hold).is_pending());
    assert!(!is_lease_closed(&client_peer));

    // Pause a VBUS alert while `EnableHold` is still pending, queue `set_enabled(true, None)`
    // before `tErrorRecovery` elapses, then advance fake time past `tErrorRecovery` so
    // `set_enabled(true, None)` executes first and completes with the rescued client lease.
    h.tcpc.set_vsafe0v(true);
    let tcpc = Arc::clone(&h.tcpc);
    let (vbus_hold, vbus_started) = h.run(tcpc.vsafe0v_read_gate().arm());
    let mut paused_vbus = std::pin::pin!(h.tcpc.handle_vbus_change(None));
    assert!(h.exec.run_until_stalled(&mut paused_vbus).is_pending());
    assert!(h.exec.run_until_stalled(&mut std::pin::pin!(vbus_started)).is_ready());

    h.tcpc.clear_events();
    let mut second_enable = std::pin::pin!(h.tcpc.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut second_enable).is_pending());

    h.exec.set_fake_time(
        h.exec.now() + fasync::MonotonicDuration::from_nanos(T_ERROR_RECOVERY.into_nanos()),
    );
    drop(vbus_hold);
    assert_matches!(h.exec.run_until_stalled(&mut paused_vbus), Poll::Ready(Ok(())));
    assert_matches!(h.exec.run_until_stalled(&mut second_enable), Poll::Ready(Ok(())));
    assert!(matches!(h.exec.run_until_stalled(&mut enable_hold), Poll::Ready(Ok(()))));
    assert!(matches!(h.exec.run_until_stalled(&mut second_hold), Poll::Ready(Ok(()))));
    assert!(!h.tcpc.is_disabled());
    assert!(h.tcpc.events().contains(&CallbackEvent::PortEnabling { lease: true }));
    assert!(is_lease_closed(&client_peer));
    h.cancel_scope();
}

/// Verifies that a pre-sync boot-source cut failure (triggered via `set_enabled(false)`,
/// `set_enabled(true)`, `handle_vbus_change`, `sync_initial_state`, or `recover_from_reset`)
/// rejects `EnableHold`, updates stuck-source Inspect/telemetry state, and recovers cleanly via
/// `set_enabled(false)` once the fault clears.
#[fuchsia::test(logging = false)]
fn test_pre_sync_boot_source_cut_failure_blocks_enable_hold() {
    #[derive(Clone, Copy)]
    enum BootCutTrigger {
        DisablePort,
        EnablePort,
        VbusAlert,
        InitialSync,
        RecoverFromReset,
    }

    for trigger in [
        BootCutTrigger::DisablePort,
        BootCutTrigger::EnablePort,
        BootCutTrigger::VbusAlert,
        BootCutTrigger::InitialSync,
        BootCutTrigger::RecoverFromReset,
    ] {
        let mut h = hold_harness();
        if !matches!(trigger, BootCutTrigger::DisablePort) {
            let tcpc = Arc::clone(&h.tcpc);
            h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
            // Cold-boot `set_enabled(false)` already confirmed boot VBUS off, so restore `Unknown`
            // here to exercise the pre-sync disabled triggers.
            h.test_mutate(|s| s.runner.hw.vbus_source = crate::power::SourceState::Unknown);
        }

        h.tcpc.hw().faults.source_disable = Fault::Always;
        match trigger {
            BootCutTrigger::DisablePort => {
                let tcpc = Arc::clone(&h.tcpc);
                assert_matches!(
                    h.run(async move { tcpc.set_enabled(false, None).await }),
                    Err(crate::Error::SourceStuck)
                );
            }
            BootCutTrigger::EnablePort => {
                let tcpc = Arc::clone(&h.tcpc);
                assert_matches!(
                    h.run(async move { tcpc.set_enabled(true, None).await }),
                    Err(crate::Error::Driver(_))
                );
                assert_eq!(h.tcpc.telemetry().enable_failure_count, 1);
            }
            BootCutTrigger::VbusAlert => {
                assert_matches!(h.vbus_alert(None), Err(crate::Error::Driver(_)));
            }
            BootCutTrigger::InitialSync => {
                assert_matches!(h.sync(None), Err(crate::Error::Driver(_)));
            }
            BootCutTrigger::RecoverFromReset => {
                let tcpc = Arc::clone(&h.tcpc);
                assert_matches!(
                    h.run(async move { tcpc.recover_from_reset(None).await }),
                    Err(crate::Error::SourceStuck)
                );
            }
        }
        assert!(h.tcpc.is_disabled());
        assert!(h.tcpc.is_vbus_source_enabled());
        assert_eq!(h.tcpc.telemetry().source_stuck_count, 1);
        let inspector = fuchsia_inspect::Inspector::default();
        h.tcpc.record_typec_inspect(inspector.root());
        h.run(async {
            assert_data_tree!(inspector, root: contains {
                disabled_reason: "source_stuck",
            });
        });
        assert_eq!(h.tcpc.pending_timer(), "none");

        h.tcpc.hw().faults.source_disable = Fault::Ok;
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
        assert!(h.tcpc.is_disabled());
        assert!(!h.tcpc.is_vbus_source_enabled());
        assert_eq!(h.tcpc.pending_timer(), "none");
        h.cancel_scope();
    }
}

/// Verifies that `recover_from_reset(None)` during `EnableHold` with VBUS confirmed off refreshes
/// `EnableHold` for a full `tErrorRecovery` window while preserving `enable_hold_timer`'s wake
/// lease, then completes re-enabling cleanly once refreshed `tErrorRecovery` elapses.
#[fuchsia::test(logging = false)]
fn test_reset_during_enable_hold_refreshes_hold_and_preserves_lease() {
    let mut h = hold_harness();
    h.sync(None).unwrap();

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();

    let (lease, peer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    let mut enable_fut = std::pin::pin!(tcpc.set_enabled(true, Some(lease)));
    assert!(h.exec.run_until_stalled(&mut enable_fut).is_pending());
    h.flush();
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&peer));

    // `recover_from_reset(None)` with VBUS confirmed off refreshes `EnableHold` and keeps `lease`.
    assert!(!h.advance(PARTIAL_HOLD_DELAY));
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&peer));

    // `EnableHold` waits the full refreshed `T_ERROR_RECOVERY`, then finishes enabling cleanly.
    assert!(!h.advance(T_ERROR_RECOVERY - PARTIAL_HOLD_DELAY));
    assert!(h.exec.run_until_stalled(&mut enable_fut).is_pending());
    h.advance_to_expiry(PARTIAL_HOLD_DELAY);
    assert!(matches!(h.exec.run_until_stalled(&mut enable_fut), Poll::Ready(Ok(()))));
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(is_lease_closed(&peer));
    h.cancel_scope();
}

/// Verifies that calling `set_enabled(true)` while enabled-but-unsynced with a failing boot
/// VBUS-source cut self-disables (`SourceStuck`) and increments `enable_failure_count` and
/// `source_stuck_count`, and that retrying `set_enabled(true)` once the fault clears cuts
/// VBUS before entering `EnableHold` and completes after `tErrorRecovery`.
#[fuchsia::test(logging = false)]
fn test_enabled_unsynced_enable_boot_source_cut_failure_self_disables() {
    let mut h = hold_harness();
    // Fail `Look4Connection` on an early `set_port_type` so the enabled port enters
    // `RoleSync::DetectionPending` while `vbus_source` is still `SourceState::Unknown`.
    h.tcpc.hw().faults.look_for_connection = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(
        h.run(async move { tcpc.set_port_type(PortType::Drp(TryRole::Sink), None).await }).is_err()
    );
    assert!(h.tcpc.is_detection_pending());
    assert!(!h.tcpc.is_disabled());
    let enable_failures_before = h.tcpc.telemetry().enable_failure_count;

    h.tcpc.hw().faults.look_for_connection = Fault::Ok;
    h.tcpc.hw().faults.source_disable = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(true, None).await }).is_err());

    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.telemetry().enable_failure_count, enable_failures_before + 1);
    assert_eq!(h.tcpc.telemetry().source_stuck_count, 1);
    let inspector = fuchsia_inspect::Inspector::default();
    h.tcpc.record_typec_inspect(inspector.root());
    h.run(async {
        assert_data_tree!(inspector, root: contains {
            disabled_reason: "source_stuck",
        });
    });
    assert!(matches!(
        h.tcpc.events().last(),
        Some(CallbackEvent::PortDisabled {
            reason: DisableReason::SourceStuck {
                detached_partner: false,
                vbus_source_enabled: true,
                vconn_enabled: false,
            },
            ..
        })
    ));
    assert_eq!(h.tcpc.pending_timer(), "none");

    h.tcpc.hw().faults.source_disable = Fault::Ok;
    let (lease, peer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    let mut enable_fut = std::pin::pin!(tcpc.set_enabled(true, Some(lease)));
    assert!(h.exec.run_until_stalled(&mut enable_fut).is_pending());
    h.flush();
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&peer));

    h.advance_to_expiry(T_ERROR_RECOVERY);
    assert!(matches!(h.exec.run_until_stalled(&mut enable_fut), Poll::Ready(Ok(()))));
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(is_lease_closed(&peer));
    h.cancel_scope();
}
