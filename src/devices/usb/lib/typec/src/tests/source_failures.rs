// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Source VBUS failure, `AttachWait.SRC` discharge bound, `ErrorRecovery`, stuck-source
//! self-disable, `retry_source_attach`, and bounded self-disable recovery tests.

use super::*;

/// `SRC.Ra` on both pins: a powered cable with no Sink, which never attaches.
const SRC_RA_RA: CcStatus = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa);
/// Discharge bound used across the fake-time timeout tests.
const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(300);
const RECOVERY_INITIAL_DELAY: zx::BootDuration = zx::BootDuration::from_millis(25);
const RECOVERY_MID_DELAY: zx::BootDuration = zx::BootDuration::from_millis(50);
const RECOVERY_MAX_DELAY: zx::BootDuration = zx::BootDuration::from_millis(100);
const RECOVERY_MAX_ATTEMPTS: u8 = 3;

/// Short 3-attempt bounded recovery schedule used across the fake-time recovery tests.
fn recovery_config() -> RecoveryConfig {
    RecoveryConfig::new(RECOVERY_INITIAL_DELAY, RECOVERY_MAX_DELAY, RECOVERY_MAX_ATTEMPTS)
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
    h.tcpc.role_writes.lock().clear();
    let toggles = h.tcpc.toggle_count.load(Ordering::SeqCst);

    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(*h.tcpc.role_writes.lock(), vec![RoleControl::FORCE_OPEN, RoleControl::DRP_RD]);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.toggle_count.load(Ordering::SeqCst), toggles + 1);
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
    assert!(!h.tcpc.port.state.lock().runner.discharge_timer.is_active());

    // VBUS rises before `tCCDebounce` ends.
    h.tcpc.set_vsafe0v(false);
    h.advance_to_expiry(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());
    assert!(!is_lease_closed(&lease_peer));
    h.tcpc.role_writes.lock().clear();

    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(*h.tcpc.role_writes.lock(), vec![RoleControl::FORCE_OPEN, RoleControl::DRP_RD]);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 1);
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
    h.tcpc.role_writes.lock().clear();
    h.tcpc.events.lock().clear();
    let toggles = h.tcpc.toggle_count.load(Ordering::SeqCst);

    // Second consecutive timeout holds the partner in `AttachWait.SRC` without disabling.
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(
        h.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::DischargeTimeout)
    );
    assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "discharge_timeout");
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(h.tcpc.role_writes.lock().is_empty());
    assert_eq!(h.tcpc.toggle_count.load(Ordering::SeqCst), toggles);
    assert!(h.tcpc.events.lock().is_empty());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 3);

    // `retry_source_attach` and VBUS faults do not restart or override the discharge-timeout hold.
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.retry_source_attach(None).await }).unwrap();
    assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "discharge_timeout");
    let faults_before = h.tcpc.port.state.lock().machine.telemetry.vbus_fault_count;
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_vbus_fault(None).await }).unwrap();
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.vbus_fault_count, faults_before);
    assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "discharge_timeout");

    // Once the partner unplugs (`OPEN`), `Unattached.SNK` resumes and a subsequent replug at
    // `vSafe0V` attaches normally.
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.port.state.lock().machine.is_partner_held());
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
    h.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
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

    tcpc.fail_discharge_write_once.store(true, Ordering::SeqCst);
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

    tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    tcpc.set_vsafe0v(true);
    assert!(tcpc.handle_vbus_change(None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert!(tcpc.is_vbus_discharge_armed());
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.source_attach_failure_count, 1);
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
    assert!(h.tcpc.port.state.lock().machine.is_partner_held());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 0);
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
    assert!(h.tcpc.port.state.lock().machine.is_partner_held());
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.role_writes.lock().clear();

    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.port.state.lock().machine.is_partner_held());
    assert!(h.tcpc.role_writes.lock().is_empty());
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
    h.tcpc.role_writes.lock().clear();

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_port_type(PortType::Sink, None).await }).unwrap();
    assert!(h.tcpc.role_writes.lock().is_empty());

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

    tcpc.fail_attach.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert!(!tcpc.is_vbus_source_enabled());

    // Residual VBUS is loaded down first; the attach completes only at `vSafe0V`.
    tcpc.fail_attach.store(false, Ordering::SeqCst);
    tcpc.set_vsafe0v(false);
    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.port.state.lock().machine.is_partner_held());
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
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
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
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.events.lock().clear();
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert!(tcpc.events.lock().is_empty());

    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;

    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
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
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "disconnect");

    h.tcpc.set_cc(SRC_CC1);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_vbus_fault(None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::VbusFault));
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.debounce_cancelled_count, 1);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(!h.tcpc.is_vbus_source_enabled());

    h.cc_alert(SRC_CC1, None).unwrap();
    assert!(h.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::VbusFault));
    assert!(!h.tcpc.is_vbus_source_enabled());

    // 2. Supply loss during `tSRCDisconnect` retries a transient CC read failure and exits `Held`
    // to `Unattached.SNK` when CC stays `Open`.
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "disconnect");

    h.tcpc.set_cc_err_once("transient CC read failure");
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_source_supply_lost(None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.debounce_cancelled_count, 2);

    // 3. A VBUS fault reported while held for `UnsupportedAccessory` (`SRC.Ra/SRC.Ra`) leaves that
    // hold reason and `vbus_fault_count` untouched.
    let faults_before = h.tcpc.port.state.lock().machine.telemetry.vbus_fault_count;
    h.cc_alert(SRC_RA_RA, None).unwrap();
    assert!(
        h.tcpc
            .port
            .state
            .lock()
            .machine
            .is_held_for(crate::state::HoldReason::UnsupportedAccessory)
    );

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_vbus_fault(None).await }).unwrap();
    assert!(
        h.tcpc
            .port
            .state
            .lock()
            .machine
            .is_held_for(crate::state::HoldReason::UnsupportedAccessory)
    );
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.vbus_fault_count, faults_before);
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
    assert!(!h.tcpc.port.state.lock().machine.is_partner_held());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(!is_lease_closed(&lease_peer));
    h.tcpc.events.lock().clear();

    // VBUS reaches `vSafe0V` silently before the bound expires.
    h.tcpc.set_vsafe0v(true);
    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 0);
    assert_eq!(*h.tcpc.events.lock(), vec!["attached:Source:lease=true"]);
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that `retry_source_attach` loads VBUS and starts the `discharge_timeout` bound when
/// VBUS rises above `vSafe0V` between `is_vbus_safe0v` and `handle_vbus_change`.
#[fuchsia::test(logging = false)]
fn test_retry_source_attach_bounds_late_vbus_rise() {
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();

    h.tcpc.fail_attach.store(true, Ordering::SeqCst);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert!(h.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::AttachFailed));
    h.tcpc.fail_attach.store(false, Ordering::SeqCst);

    let vsafe0v_read = h.tcpc.vsafe0v_read.clone();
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
    assert!(!h.tcpc.port.state.lock().machine.is_partner_held());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "discharge_timeout");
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
    assert!(h.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::SupplyLost));

    h.tcpc.set_cc_err_once("transient CC read failure");
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.retry_source_attach(None).await }).is_err());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::SupplyLost));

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
    h.tcpc.set_cc_err_once("transient CC read failure at discharge timeout");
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
    tcpc.source_writes.lock().clear();
    settle_cc(&tcpc, SRC_CC1).await;

    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(*tcpc.source_enabled_at_detach.lock(), Some(false));
    assert_eq!(*tcpc.source_writes.lock(), vec![true, false]);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disconnect_count, 1);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_fault_count, 1);
    assert_eq!(tcpc.port.state.lock().machine.partner_held_reason(), "vbus_fault");

    // A repeated fault while already held for `vbus_fault` does not re-count or re-write VBUS.
    let discharge_writes = tcpc.discharge_writes.lock().len();
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_fault_count, 1);
    assert_eq!(tcpc.port.state.lock().machine.partner_held_reason(), "vbus_fault");
    assert_eq!(*tcpc.source_writes.lock(), vec![true, false]);
    assert_eq!(tcpc.discharge_writes.lock().len(), discharge_writes);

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
    tcpc.discharge_writes.lock().clear();
    tcpc.source_writes.lock().clear();

    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(*tcpc.discharge_writes.lock(), vec![true, false]);
    assert_eq!(*tcpc.source_writes.lock(), vec![true]);
}

/// Verifies that a VBUS fault during `AttachWait.SRC` (before callbacks committed) holds the
/// partner without invoking `on_partner_detached`.
#[fuchsia::test(logging = false)]
async fn test_vbus_fault_during_attach_wait_src_holds_without_detach() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    tcpc.source_writes.lock().clear();

    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert!(!tcpc.events.lock().iter().any(|e| e.starts_with("detached")));
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert!(tcpc.source_writes.lock().is_empty());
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

    tcpc.fail_attach.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.fail_attach.store(false, Ordering::SeqCst);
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

    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    let toggles = tcpc.toggle_count.load(Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles);
    assert!(tcpc.events.lock().iter().any(|e| e.starts_with("detached")));
    assert!(tcpc.events.lock().contains(&format!(
        "port_disabled:{:?}:{:?}:lease=false",
        DisableReason::VbusSourceStuck { detached_partner: true },
        Some(RoleControl::FORCE_OPEN)
    )));
    {
        let telemetry = &tcpc.port.state.lock().machine.telemetry;
        assert_eq!((telemetry.disconnect_count, telemetry.vbus_source_stuck_count), (1, 1));
    }

    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.typec_state().is_unattached());
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles + 1);

    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), None);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
}

/// Verifies that a VBUS fault whose cut keeps failing disables the port after
/// `on_partner_detached` instead of holding the partner, so no Sink attach can follow while VBUS
/// may still be sourced, and counts the detach once.
#[fuchsia::test(logging = false)]
async fn test_vbus_fault_with_stuck_source_disables_port() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);
    tcpc.sync_initial_state(None).await.unwrap();
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    tcpc.sink_writes.lock().clear();
    assert!(tcpc.handle_vbus_fault(None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    let events = tcpc.events.lock().clone();
    let detached = events.iter().position(|e| e.starts_with("detached")).unwrap();
    let disabled = events.iter().position(|e| e.starts_with("port_disabled")).unwrap();
    assert!(detached < disabled, "{events:?}");

    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.sink_writes.lock().is_empty());
    {
        let telemetry = &tcpc.port.state.lock().machine.telemetry;
        assert_eq!((telemetry.disconnect_count, telemetry.vbus_source_stuck_count), (1, 1));
    }
    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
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

    // Detach with `fail_source_disable` so the port self-disables with VBUS stuck on.
    tcpc.set_vsafe0v(false);
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_fault_count, 0);

    // While VBUS still cannot be cut, `handle_vbus_fault` and `handle_source_supply_lost` return
    // `Err` while keeping the port disabled.
    assert!(tcpc.handle_vbus_fault(None).await.is_err());
    assert!(tcpc.handle_source_supply_lost(None).await.is_err());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_fault_count, 1);

    // Once the supply can be cut, `handle_vbus_fault` cuts VBUS, arms discharge, and counts 1 fault
    // without re-running `on_port_disabled`.
    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.events.lock().clear();
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_discharge_armed());
    assert!(tcpc.events.lock().is_empty());
    {
        let telemetry = &tcpc.port.state.lock().machine.telemetry;
        assert_eq!((telemetry.vbus_fault_count, telemetry.vbus_source_stuck_count), (2, 1));
    }

    // With VBUS sourcing now off, another fault alert while disabled is a no-op.
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_fault_count, 2);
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
    assert_eq!(tcpc.port.state.lock().machine.telemetry.source_supply_lost_count, 0);

    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.events.lock().clear();
    tcpc.handle_source_supply_lost(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(*tcpc.source_enabled_at_detach.lock(), Some(false));
    assert_eq!(*tcpc.events.lock(), vec!["detached:lease=false"]);
    assert_eq!(tcpc.port.state.lock().machine.partner_held_reason(), "supply_lost");
    {
        let telemetry = &tcpc.port.state.lock().machine.telemetry;
        assert_eq!(telemetry.source_supply_lost_count, 1);
        // The attach itself succeeded, so it counts neither as a failure nor against `attach_count`.
        assert_eq!((telemetry.source_attach_failure_count, telemetry.attach_count), (0, 2));
    }

    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());
}

/// Verifies that opt-in `RecoveryConfig` retries a `VbusSourceStuck` self-disable with bounded
/// exponential backoff (`25ms -> 50ms -> 100ms`), cuts VBUS, bleeds residual VBUS, and
/// re-enables the port when cutting succeeds, and stops retrying after `max_attempts`.
#[fuchsia::test(logging = false)]
fn test_self_disable_recovery_vbus_source_stuck_backoff_and_exhaustion() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
            .with_self_disable_recovery(recovery_config())
    });
    h.sync(None).unwrap();

    // 1. Stuck VBUS on detach enters `Disabled` (`VbusSourceStuck`), backs off 25ms -> 50ms ->
    // 100ms, then cuts VBUS, bleeds residual VBUS, and re-enables once cutting succeeds.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");

    // Attempts 1 (25ms) and 2 (50ms) still fail to cut VBUS.
    h.advance_to_expiry(RECOVERY_INITIAL_DELAY);
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");

    h.advance_to_expiry(RECOVERY_MID_DELAY);
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");

    // Attempt 3 (100ms) succeeds: cuts VBUS, arms discharge, and re-enables into `Unattached.SNK`.
    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.advance_to_expiry(RECOVERY_MAX_DELAY);
    assert!(!h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));

    // 2. If cutting keeps failing through `max_attempts` (3), retries stop without looping.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);

    h.advance_to_expiry(RECOVERY_INITIAL_DELAY);
    h.advance_to_expiry(RECOVERY_MID_DELAY);
    h.advance_to_expiry(RECOVERY_MAX_DELAY);
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(!h.advance(RECOVERY_MAX_DELAY));

    // Explicit `set_enabled(true)` still recovers after automatic retries are exhausted.
    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    assert!(!h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
}

/// Verifies that `DisableOrigin::Client` takes precedence over `VbusSourceStuck` recovery:
/// (a) a client `set_enabled(false)` whose VBUS cut fails retries cutting VBUS and arms discharge
/// without re-enabling the port, and (b) an active recovery timer does not make `is_busy()` true
/// or block `wait_for_debounce()`.
#[fuchsia::test(logging = false)]
fn test_self_disable_recovery_client_disable_precedence_and_non_blocking_wait() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
            .with_self_disable_recovery(RecoveryConfig::DEFAULT)
    });
    h.sync(None).unwrap();

    // (a) `set_enabled(false)` with stuck VBUS cuts VBUS via recovery without re-enabling.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    h.tcpc.set_vsafe0v(false);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");

    // (b) `recovery_timer` does not mark `is_busy()` or block `wait_for_debounce()`.
    assert!(!h.tcpc.is_busy());
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.wait_for_debounce().await });

    h.advance_to_expiry(RecoveryConfig::DEFAULT.initial_delay);
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());

    h.tcpc.events.lock().clear();
    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.advance_to_expiry(RecoveryConfig::DEFAULT.initial_delay * 2);
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "discharge_timeout");
    assert!(!h.tcpc.events.lock().iter().any(|e| e.starts_with("port_enabling")));
}

/// Verifies that `RecoveryConfig::DEFAULT` clamps backoff at `max_delay` (`25 -> 50 -> 100 -> 200
/// -> 200ms`), retains wake leases across `VbusSourceStuck` recovery retries until completion,
/// and reschedules recovery when `enable_port`'s `ROLE_CONTROL` restore fails.
#[fuchsia::test(logging = false)]
fn test_self_disable_recovery_max_delay_clamp_wake_lease_and_enable_retry() {
    const STEP_1: zx::BootDuration = zx::BootDuration::from_millis(25);
    const STEP_2: zx::BootDuration = zx::BootDuration::from_millis(50);
    const STEP_3: zx::BootDuration = zx::BootDuration::from_millis(100);
    const CLAMPED_MAX: zx::BootDuration = zx::BootDuration::from_millis(200);

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
            .with_self_disable_recovery(RecoveryConfig::DEFAULT)
    });
    h.sync(None).unwrap();

    // Stuck VBUS holds a duplicated wake lease across all 5 backoff steps (clamping attempts 4
    // and 5 at `200ms`), reschedules when `enable_port` fails `ROLE_CONTROL` after VBUS cuts on
    // attempt 4, and releases the lease once attempt 5 finishes re-enabling.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    let (lease, peer) = zx::EventPair::create();
    h.cc_alert(OPEN, Some(lease)).unwrap();
    assert!(h.tcpc.is_disabled());
    assert!(!is_lease_closed(&peer));

    h.advance_to_expiry(STEP_1);
    h.advance_to_expiry(STEP_2);
    h.advance_to_expiry(STEP_3);
    assert!(h.tcpc.is_disabled());

    // Attempt 4 clamps `25ms << 3 = 200ms` to `max_delay` (200ms); VBUS cuts, but `enable_port`
    // fails `ROLE_CONTROL`, rescheduling attempt 5 (also clamped to `200ms` instead of `400ms`).
    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance_to_expiry(CLAMPED_MAX);
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");
    assert!(!is_lease_closed(&peer));

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.advance_to_expiry(CLAMPED_MAX);
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(is_lease_closed(&peer));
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

    h.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "discharge_timeout");

    h.tcpc.fail_discharge_write.store(false, Ordering::SeqCst);
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");

    // 2. Trigger the second consecutive `AttachWait.SRC` timeout with a wake lease: the Sink
    // partner stays held (`HoldReason::DischargeTimeout`), no recovery timer is armed, and the
    // wake lease is released cleanly.
    let (lease, peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(
        h.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::DischargeTimeout)
    );
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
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

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::DisableFailed));
    assert_eq!(tcpc.port.state.lock().machine.partner_held_reason(), "disable_failed");

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.retry_source_attach(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.port.state.lock().machine.partner_held_reason(), "disable_failed");

    let faults_before = tcpc.port.state.lock().machine.telemetry.vbus_fault_count;
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_fault_count, faults_before);
    assert_eq!(tcpc.port.state.lock().machine.partner_held_reason(), "disable_failed");

    // Unplugging clears the hold and allows the next Sink partner to attach cleanly.
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that negative `RecoveryConfig` delays clamp cleanly to `0ms`.
#[test]
fn test_self_disable_recovery_clamps_negative_delays() {
    let clamped = RecoveryConfig::new(
        zx::BootDuration::from_millis(-10),
        zx::BootDuration::from_millis(-20),
        2,
    );
    assert_eq!(clamped.delay_for_attempt(1), Some(zx::BootDuration::ZERO));
    assert_eq!(clamped.delay_for_attempt(2), Some(zx::BootDuration::ZERO));
    assert_eq!(clamped.delay_for_attempt(3), None);
}

/// Verifies that repeated fault/disable calls during stuck-source backoff keep the remaining
/// attempt budget, and a `Look4Connection` failure after `enable_port` does not reschedule.
#[fuchsia::test(logging = false)]
fn test_self_disable_recovery_retries_keep_budget_and_look4connection_failure_stays_enabled() {
    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_self_disable_recovery(recovery_config()));
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());

    // Advance attempt 1 (25ms); attempt 2 (50ms) is now armed. Repeating `handle_vbus_fault` and
    // `set_enabled(false)` must leave attempt 2 at 50ms intact rather than resetting to 25ms.
    h.advance_to_expiry(RECOVERY_INITIAL_DELAY);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.handle_vbus_fault(None).await }).is_err());
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    h.advance_to_expiry(RECOVERY_MID_DELAY);
    h.advance_to_expiry(RECOVERY_MAX_DELAY);
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");

    // Further fault or disable calls while exhausted remain bounded and do not re-arm timers.
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.handle_vbus_fault(None).await }).is_err());
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");

    // Re-trigger stuck source, allow VBUS cut + `ROLE_CONTROL` on attempt 1, fail only
    // `Look4Connection`: port must stay enabled with `is_detection_pending() == true` and no
    // recovery timer.
    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    h.cc_alert(OPEN, None).unwrap();
    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    h.advance_to_expiry(RECOVERY_INITIAL_DELAY);
    assert!(!h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
}

/// Verifies that client `set_enabled(false)` failing both `FORCE_OPEN` and VBUS cut keeps
/// `DisableOrigin::Client` so recovery stops stuck VBUS without auto-re-enabling the port, and
/// marks `ROLE_CONTROL` unsynced until the follow-up alert/recovery resyncs `FORCE_OPEN`.
#[fuchsia::test(logging = false)]
fn test_client_disable_force_open_and_cut_failure_preserves_client_origin() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_discharge_timeout(DISCHARGE_TIMEOUT).with_self_disable_recovery(recovery_config())
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    h.tcpc.set_vsafe0v(false);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert!(!h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), None);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disable_failure_count, 2);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");

    h.advance_to_expiry(RECOVERY_INITIAL_DELAY);
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());

    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.tcpc.events.lock().clear();
    h.advance_to_expiry(RECOVERY_MID_DELAY);
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "discharge_timeout");
    assert!(!h.tcpc.events.lock().iter().any(|e| e.starts_with("port_enabling")));

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.events.lock().iter().any(|e| e.starts_with("port_enabling")));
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
        h.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
        h.advance_to_expiry(DISCHARGE_TIMEOUT);
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 1);
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "discharge_timeout");

        h.tcpc.fail_discharge_write.store(false, Ordering::SeqCst);
        h.advance_to_expiry(DISCHARGE_TIMEOUT);
        assert!(!h.tcpc.is_vbus_discharge_armed());
        assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 1);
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
    h2.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    h2.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h2.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h2.tcpc.port.state.lock().pending_timer(), "discharge_timeout");

    h2.tcpc.fail_discharge_write.store(false, Ordering::SeqCst);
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
    assert!(
        h2.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::DischargeTimeout)
    );
    assert!(is_lease_closed(&peer));
}

/// Verifies that `recover_from_reset` while already `Disabled` with stuck VBUS (not confirmed off
/// before reset) increments `vbus_source_stuck_count` and schedules `VbusSourceStuck` recovery
/// while preserving `Client` disable intent.
#[fuchsia::test(logging = false)]
fn test_recover_from_reset_while_disabled_with_stuck_source_schedules_recovery() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
            .with_self_disable_recovery(recovery_config())
    });
    h.sync(None).unwrap();

    // 1. Client `set_enabled(false)` leaves VBUS stuck (`Enabled`), recovery exhausts, and a later
    // controller reset still retries cutting VBUS without re-enabling the port (`Client` origin).
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);
    h.advance_to_expiry(RECOVERY_INITIAL_DELAY);
    h.advance_to_expiry(RECOVERY_MID_DELAY);
    h.advance_to_expiry(RECOVERY_MAX_DELAY);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");

    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);

    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");

    // 2. `VbusSourceStuck` self-disable keeps pending recovery across a controller reset and
    // auto-re-enables once VBUS cuts.
    h.tcpc.set_cc(OPEN);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");

    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");

    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.advance_to_expiry(RECOVERY_INITIAL_DELAY);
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
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);
    assert!(!h.tcpc.is_role_control_synced());

    h.advance_to_expiry(T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_role_control_synced());
    assert!(!h.tcpc.is_detection_pending());
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));

    // Case 2: `FORCE_OPEN` succeeds on entry, only exit `DRP_RD` fails: `on_unattached()` runs on
    // `Unattached.SNK` entry, `FORCE_OPEN` stays in hardware, and a VBUS alert restores `DRP_RD`.
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(h.tcpc.is_role_control_synced());

    let unattached_before = h.tcpc.unattached_count.load(Ordering::SeqCst);
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance_to_expiry(T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(h.tcpc.is_role_control_synced());
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.unattached_count.load(Ordering::SeqCst), unattached_before + 1);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 2);

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(!h.tcpc.is_detection_pending());
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));
    assert_eq!(h.tcpc.unattached_count.load(Ordering::SeqCst), unattached_before + 1);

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
    h.tcpc.set_cc_err_once("transient CC read failure at qualify");
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance_to_expiry(DISCHARGE_TIMEOUT);

    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 3);

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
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
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");

        let (lease, observer) = zx::EventPair::create();
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, Some(lease)).await }).unwrap();
        assert!(h.tcpc.is_disabled());
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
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
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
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
    assert!(h.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::VbusFault));

    h.cc_alert(SRC_RA_RA, None).unwrap();
    assert!(
        h.tcpc
            .port
            .state
            .lock()
            .machine
            .is_held_for(crate::state::HoldReason::UnsupportedAccessory)
    );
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
        assert!(h.tcpc.port.state.lock().machine.is_held_for(crate::state::HoldReason::SupplyLost));
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "bulk_discharge");
        assert_eq!(h.tcpc.active_debounce_direction(), None);

        h.advance_to_expiry(crate::port::DEFAULT_T_BULK_DISCHARGE);
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");

        h.advance_to_expiry(T_ERROR_RECOVERY);
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
        h.cancel_scope();
    }

    // 2. `retry_source_attach` before `tBulkDischarge` cancels the timer and re-attaches.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(T_ERROR_RECOVERY));
        h.sync(None).unwrap();
        h.cc_alert(SRC_CC1, None).unwrap();

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.handle_source_supply_lost(None).await }).unwrap();
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "bulk_discharge");

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.retry_source_attach(None).await }).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
        h.cancel_scope();
    }

    // 3. Unplugging before `tBulkDischarge` cancels the timer and exits to `Unattached.SNK`.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(T_ERROR_RECOVERY));
        h.sync(None).unwrap();
        h.cc_alert(SRC_CC1, None).unwrap();

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.handle_source_supply_lost(None).await }).unwrap();
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "bulk_discharge");

        h.cc_alert(OPEN, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
        h.cancel_scope();
    }
}

/// Verifies that transitioning from `BackoffKind::SelfDisable` to `BackoffKind::Detection` when
/// re-enabling hits a `Look4Connection` failure resets the attempt budget (starting `Detection`
/// at attempt 1's initial delay instead of carrying over `SelfDisable`'s attempts) and releases
/// the `SelfDisable` wake lease at the handoff.
#[fuchsia::test(logging = false)]
fn test_self_disable_to_detection_retry_handoff_resets_budget_and_releases_lease() {
    const DET_INITIAL_DELAY: zx::BootDuration = zx::BootDuration::from_millis(10);
    const DET_MAX_DELAY: zx::BootDuration = zx::BootDuration::from_millis(40);
    const DET_MAX_ATTEMPTS: u8 = 2;

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
            .with_self_disable_recovery(recovery_config())
            .with_detection_retry(RecoveryConfig::new(
                DET_INITIAL_DELAY,
                DET_MAX_DELAY,
                DET_MAX_ATTEMPTS,
            ))
    });
    h.sync(None).unwrap();

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    // Attempt 1 fails to cut VBUS, advancing `SelfDisable` to attempt 2 while holding `lease`.
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    let (lease, peer) = zx::EventPair::create();
    h.cc_alert(OPEN, Some(lease)).unwrap();
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");
    assert!(!is_lease_closed(&peer));

    h.advance_to_expiry(RECOVERY_INITIAL_DELAY);
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");
    assert!(!is_lease_closed(&peer));

    // Attempt 2 cuts VBUS and writes `ROLE_CONTROL`, but `Look4Connection` fails: the port exits
    // `Disabled`, releases the `SelfDisable` wake lease, and arms `Detection` at attempt 1's
    // `DET_INITIAL_DELAY` (not a carried-over attempt 3 delay).
    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    h.advance_to_expiry(RECOVERY_MID_DELAY);
    assert!(!h.tcpc.is_disabled());
    assert!(h.tcpc.is_detection_pending());
    assert!(is_lease_closed(&peer));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");

    // Advancing `DET_INITIAL_DELAY` fires attempt 1 of `Detection`, clearing detection pending.
    h.tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    h.advance_to_expiry(DET_INITIAL_DELAY);
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    h.cancel_scope();
}

/// Verifies that when stuck-source self-disable recovery succeeds in cutting VBUS before
/// `tErrorRecovery` elapses, `SelfDisable` backoff pauses without firing during `EnableHold`
/// (keeping the wake lease and preserving attempt count) and resumes at attempt 2 if the enable
/// after the hold fails.
#[fuchsia::test(logging = false)]
fn test_self_disable_recovery_pauses_during_enable_hold() {
    const STEP_REMAINING: zx::BootDuration = zx::BootDuration::from_nanos(
        crate::port::DEFAULT_T_ERROR_RECOVERY.into_nanos() - RECOVERY_INITIAL_DELAY.into_nanos(),
    );

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(crate::port::DEFAULT_T_ERROR_RECOVERY)
            .with_discharge_timeout(DISCHARGE_TIMEOUT)
            .with_self_disable_recovery(recovery_config())
    });
    h.sync(None).unwrap();

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    let (lease, peer) = zx::EventPair::create();
    h.cc_alert(OPEN, Some(lease)).unwrap();
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");
    assert!(!is_lease_closed(&peer));

    // Attempt 1 cuts VBUS while `tErrorRecovery` still remains, parking in `EnableHold`
    // (`"error_recovery"`) with `SelfDisable` backoff disarmed and `lease` retained.
    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance_to_expiry(RECOVERY_INITIAL_DELAY);
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");
    assert!(h.tcpc.port.state.lock().runner.backoff.active_kind().is_none());
    assert!(!is_lease_closed(&peer));

    // When `EnableHold` expires and `ROLE_CONTROL` fails, backoff resumes at attempt 2's
    // `RECOVERY_MID_DELAY` (50ms) rather than restarting at attempt 1 (25ms), still holding `lease`.
    h.advance_to_expiry(STEP_REMAINING);
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "self_disable_recovery");
    assert!(!is_lease_closed(&peer));

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.advance_to_expiry(RECOVERY_MID_DELAY);
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(is_lease_closed(&peer));
    h.cancel_scope();
}
