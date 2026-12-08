// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

/// Verifies that a DRP port presents `DRP_RD` and toggles in `Unattached`, commits `RESOLVED_SRC`
/// on Source attach, and restores `DRP_RD` + toggling on detach.
#[fuchsia::test]
async fn test_drp_source_session_controls_toggling_and_roles() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;
    assert_eq!(*tcpc.role_writes.lock(), vec![RoleControl::DRP_RD]);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), 1);

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));

    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), 2);
    // `Unattached` restores `DRP_RD`, `Attached.SRC` commits `Rp/Rp` with toggling off (TCPCI
    // Figure 4-24), and detach restores `DRP_RD`.
    assert_eq!(
        *tcpc.role_writes.lock(),
        vec![RoleControl::DRP_RD, RESOLVED_SRC, RoleControl::DRP_RD]
    );
}

/// Verifies that a Source attach whose `on_partner_attached` fails holds the partner in
/// `AttachWait.SRC` (keeping `PortType::Drp`) until it is unplugged, without retrying on an
/// unchanged `CC_STATUS` sample.
#[fuchsia::test(logging = false)]
async fn test_failed_source_attach_holds_partner_until_unplug() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;

    tcpc.fail_attach.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.port_type(), PortType::Drp);
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(!tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert!(!tcpc.events.lock().iter().any(|e| e.starts_with("attached")));
    tcpc.fail_attach.store(false, Ordering::SeqCst);

    // An unchanged sample does not retry the attach.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.vbus_sourced.load(Ordering::SeqCst));

    // Unplugging resumes DRP toggling.
    let toggles = tcpc.toggle_count.load(Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles + 1);

    // A new partner then attaches normally.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.vbus_sourced.load(Ordering::SeqCst));
}

/// Verifies that a `PortType::Sink` port presents `STATIC_RD` on entering `Unattached`, restarts
/// fixed-role connection detection via `Look4Connection` when ignoring a Sink partner, and still
/// attaches a Source partner as a Sink (TCPCI §4.4.8).
#[fuchsia::test(logging = false)]
async fn test_sink_port_presents_static_rd_and_restarts_detection() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Sink).await;
    assert_eq!(*tcpc.role_writes.lock(), vec![RoleControl::STATIC_RD]);

    // Ignoring a partner returns to `Unattached.SNK` with `ROLE_CONTROL` unchanged, which TCPCI
    // §4.4.8 restarts with another `Look4Connection`.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), 2);

    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
}

/// Verifies that a still-asserted `Rp` across a Sink VBUS dip re-attaches via `Unattached` and
/// `Look4Connection`, whereas a Sink-to-Source role reversal hides `SRC.Rd` behind `SINK_CC1_RD`
/// until VBUS loss detaches, restores `DRP_RD` and DRP toggling, and re-samples `SRC.Rd` (R2.5
/// §4.5.2.2.5.2, TCPCI Table 4-22).
#[fuchsia::test(logging = false)]
async fn test_sink_vbus_dip_and_role_reversal_toggle_behavior() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    let toggles = tcpc.toggle_count.load(Ordering::SeqCst);

    // 1. VBUS dip with `Rp` still visible enters `Unattached`, toggles once, and re-enters
    // `AttachWait.SNK` on re-sample.
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles + 1);
    tcpc.set_vbus_present(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    // 2. Sink-to-Source role swap: while `SINK_CC1_RD` is presented, `SRC_CC1` reads `Open` until
    // VBUS loss detaches, restores `DRP_RD`, starts DRP toggling, and re-samples `SRC_CC1`.
    tcpc.set_vbus_present(false);
    tcpc.set_cc(SRC_CC1);
    assert_eq!(tcpc.read_cc_status().await.unwrap(), OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles + 2);

    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.vbus_sourced.load(Ordering::SeqCst));
}

/// Verifies that a transient `ROLE_CONTROL` commit failure on Source attach recovers via retry without
/// aborting the attach.
#[fuchsia::test(logging = false)]
async fn test_attach_wait_commit_role_failure_does_not_abort_source_attach() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;
    tcpc.fail_role_write_once.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
}

/// Verifies that a transient `ROLE_CONTROL` write failure on Source detach recovers via retry
/// without counting an enable failure.
#[fuchsia::test(logging = false)]
async fn test_source_detach_role_write_retries_once_without_counting_enable_failure() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.fail_role_write_once.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(tcpc.toggling.load(Ordering::SeqCst));
    assert!(!tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 0);
}

/// Verifies that a persistent `ROLE_CONTROL` failure on detach sets `detection_pending` and counts
/// `enable_failure_count` once per transition, allows partner attach under stale terminations, and
/// recovers automatically on `handle_vbus_change` without inflating `enable_failure_count` on
/// alert retries.
#[fuchsia::test(logging = false)]
async fn test_detach_role_write_failure_sets_pending_detection_and_recovers_on_alerts() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;
    let inspect = |tcpc: &FakeTcpc| {
        let inspector = fuchsia_inspect::Inspector::default();
        tcpc.record_typec_inspect(inspector.root());
        inspector
    };

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    let unattached = tcpc.unattached_count.load(Ordering::SeqCst);
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached + 1);
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(!tcpc.toggling.load(Ordering::SeqCst));
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert_data_tree!(inspect(&tcpc), root: contains {
        detection_pending: true,
        enable_failure_count: 1u64,
    });

    // Even if alert-driven `retry_pending_detection` fails inside `handle_cc_status`, it does not
    // inflate `enable_failure_count`, and the partner still attaches under stale `RESOLVED_SRC`.
    tcpc.set_cc(SRC_CC1);
    assert!(tcpc.handle_cc_status(None).await.is_err());
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 2);

    // Once hardware writes recover, `handle_vbus_change` retries pending detection automatically so
    // a Source partner (`SNK_CC1`) is detected and `detection_pending` clears.
    tcpc.role_writes.lock().clear();
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(*tcpc.role_writes.lock(), vec![RoleControl::DRP_RD, SINK_CC1_RD]);
    assert_eq!(tcpc.role_control(), Some(SINK_CC1_RD));
    assert!(!tcpc.is_detection_pending());
    assert_data_tree!(inspect(&tcpc), root: contains {
        detection_pending: false,
    });
}

/// Verifies that a failed `Look4Connection` on detach sets `detection_pending`, does not inflate
/// `enable_failure_count` during alert retries, and resumes toggling automatically on
/// `handle_cc_status`.
#[fuchsia::test(logging = false)]
async fn test_look_for_connection_failure_on_detach_sets_pending_and_recovers_on_alerts() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.toggling.load(Ordering::SeqCst));
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    assert!(tcpc.handle_cc_status(None).await.is_err());
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    let toggles = tcpc.toggle_count.load(Ordering::SeqCst);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(!tcpc.is_detection_pending());
    assert!(tcpc.toggling.load(Ordering::SeqCst));
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles + 1);
}

/// Verifies that calling `set_enabled(true)` clears `detection_pending` and restores toggling
/// after a failed `Unattached` `ROLE_CONTROL` write on detach.
#[fuchsia::test(logging = false)]
async fn test_set_enabled_true_recovers_pending_detection() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    let toggles_before_retry = tcpc.toggle_count.load(Ordering::SeqCst);
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(tcpc.toggling.load(Ordering::SeqCst));
    assert!(!tcpc.is_detection_pending());
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles_before_retry + 1);

    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
}

/// Verifies that a `PortType::Drp` port rejects default [`PortController::write_role_control`]
/// during `sync_initial_state`, marking `detection_pending` and incrementing
/// `enable_failure_count`.
#[fuchsia::test(logging = false)]
async fn test_minimal_drp_default_write_role_control_marks_detection_pending() {
    let scope = fasync::Scope::new();
    let minimal_drp = Arc::new(MinimalTcpc {
        port: TypecPort::new(scope.to_handle())
            .with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
            .with_detection_retry(RecoveryConfig::DISABLED)
            .with_port_type(PortType::Drp),
        cc: Mutex::new(OPEN),
        vsafe0v: AtomicBool::new(true),
    });
    assert!(minimal_drp.sync_initial_state(None).await.is_err());
    assert!(minimal_drp.is_detection_pending());
    assert_eq!(minimal_drp.port.state.lock().machine.telemetry.enable_failure_count, 1);
}

/// Verifies that `Unattached.SRC` (entered when a DRP leaves `AttachWait.SNK` on `SNK.Open`)
/// presents `DRP_RP` with toggling active and attaches both a Sink (`SRC_CC1 -> Attached.SRC`)
/// and a Source (`SNK_CC1 -> Attached.SNK`) partner.
#[fuchsia::test]
async fn test_unattached_src_attaches_sink_and_source_partners() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;

    // Leave `AttachWait.SNK` on `SNK.Open` under `debounce_gate` to enter `Unattached.SRC`.
    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSrc);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RP));
    assert!(tcpc.toggling.load(Ordering::SeqCst));

    // Attach a Sink partner from `Unattached.SRC`, then unplug back to `Unattached.SNK`.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(tcpc.vbus_sourced.load(Ordering::SeqCst));

    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));

    // Re-enter `Unattached.SRC` and attach a Source partner.
    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSrc);

    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.role_control(), Some(SINK_CC1_RD));
}

/// Verifies that a persistent `ROLE_CONTROL` commit failure on a DRP Source attach blocks
/// attaching (`Attached.SRC` is never entered while `ROLE_CONTROL.DRP == 1`), increments
/// `source_attach_failure_count`, holds the partner until unplug, and attaches normally once
/// `ROLE_CONTROL` writes succeed again.
#[fuchsia::test(logging = false)]
async fn test_persistent_role_commit_failure_blocks_sourcing_vbus_with_drp() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(!tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert_eq!(tcpc.port.state.lock().machine.telemetry.source_attach_failure_count, 1);

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(tcpc.vbus_sourced.load(Ordering::SeqCst));
}

/// Verifies that a DRP Sink attach whose `ROLE_CONTROL` commit (`DRP = 0`) fails still
/// attaches, increments `sink_role_commit_failure_count` (and exports it in Inspect), and retries
/// committing `SINK_CC1_RD` once on the next settled CC alert.
#[fuchsia::test(logging = false)]
async fn test_sink_role_commit_failure_counts_and_retries_on_alert() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.port.state.lock().machine.telemetry.sink_role_commit_failure_count, 1);
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        sink_role_commit_failure_count: 1u64,
    });

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.role_writes.lock().clear();
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.role_control(), Some(SINK_CC1_RD));
    assert_eq!(*tcpc.role_writes.lock(), vec![SINK_CC1_RD]);
}

/// Verifies that normal `AttachWait.SRC` leaves `DRP_RD` untouched and exits promptly on
/// `Looking4Connection == 1`, while committing `RESOLVED_SRC` (`Apply_Rp`) on `Attached.SRC`
/// debounces any transient `Looking4Connection == 1` alert for `APPLY_RC_SETTLE_FLOOR` before
/// either cancelling on a settled Sink sample or detaching if `Looking4Connection == 1` persists.
#[fuchsia::test(logging = false)]
fn test_attach_wait_and_attached_src_handle_apply_rc_looking4connection_window() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const HALF_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_cc_debounce(CC_DEBOUNCE));
    h.sync(None).unwrap();

    // 1. Entering `AttachWait.SRC` leaves `DRP_RD` untouched, so a mid-debounce
    // `Looking4Connection == 1` sample exits to `Unattached.SNK` without waiting for `tCCDebounce`.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    h.advance(HALF_DEBOUNCE);
    h.cc_alert(CcStatus::LOOKING4CONNECTION, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));

    // 2a. Committing `RESOLVED_SRC` inside `attach_partner(Source)` debounces a transient `Apply_Rp`
    // `Looking4Connection == 1` alert in `Attached.SRC` for `APPLY_RC_SETTLE_FLOOR` even when
    // `tSRCDisconnect == 0`, and stays attached once `SRC_CC1` settles.
    let disconnects = h.tcpc.port.state.lock().machine.telemetry.disconnect_count;
    h.tcpc.apply_rc_looking_reads.store(1, Ordering::SeqCst);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(h.tcpc.vbus_sourced.load(Ordering::SeqCst));

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "disconnect");
    assert!(h.tcpc.vbus_sourced.load(Ordering::SeqCst));
    h.advance_to_expiry(crate::port::APPLY_RC_SETTLE_FLOOR);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(h.tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disconnect_count, disconnects);

    h.cc_alert(OPEN, None).unwrap();
    h.advance(zx::BootDuration::ZERO);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    // 2b. If the Sink unplugs during that `Apply_Rp` window so `Looking4Connection == 1` persists
    // past `APPLY_RC_SETTLE_FLOOR`, `Attached.SRC` detaches cleanly instead of stalling.
    h.tcpc.apply_rc_looking_reads.store(2, Ordering::SeqCst);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "disconnect");
    assert!(h.tcpc.vbus_sourced.load(Ordering::SeqCst));
    h.advance_to_expiry(crate::port::APPLY_RC_SETTLE_FLOOR);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disconnect_count, disconnects + 2);
    h.cancel_scope();
}

/// Verifies that when `detection_pending` is set after a `Look4Connection` failure, a CC alert
/// seeing an already-present partner skips `Look4Connection` and attaches cleanly, while an `OPEN`
/// alert retries `Look4Connection` once.
#[fuchsia::test(logging = false)]
async fn test_detection_pending_skips_look_for_connection_when_partner_present_on_cc_alert() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(tcpc.is_detection_pending());

    // Clear the fault while a Source partner (`SNK_CC1`) is already present: the next CC alert
    // reads `SNK_CC1` without calling `Look4Connection` first, enters `AttachWait.SNK`, clears
    // `detection_pending`, and attaches to `Attached.SNK`.
    tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    tcpc.set_vbus_present(true);
    let toggles = tcpc.toggle_count.load(Ordering::SeqCst);
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(!tcpc.is_detection_pending());
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles);

    // Repeating with `OPEN` retries `Look4Connection`.
    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(tcpc.is_detection_pending());
    tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(!tcpc.is_detection_pending());
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles + 1);
}

/// Verifies that a `Look4Connection` failure during `sync_initial_state` sets `detection_pending`
/// and recovers cleanly on a subsequent CC alert or a second `sync_initial_state` call without
/// double-notifying `on_unattached`.
#[fuchsia::test(logging = false)]
async fn test_initial_sync_look_for_connection_failure_sets_detection_pending_and_recovers() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);
    tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(tcpc.sync_initial_state(None).await.is_err());
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    let unattached_before = tcpc.unattached_count.load(Ordering::SeqCst);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(!tcpc.is_detection_pending());
    assert!(tcpc.toggling.load(Ordering::SeqCst));
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached_before);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    // A second `sync_initial_state` also recovers cleanly from `DetectionPending`.
    let scope2 = fasync::Scope::new();
    let tcpc2 = FakeTcpc::new(&scope2, OPEN);
    tcpc2.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(tcpc2.sync_initial_state(None).await.is_err());
    assert!(tcpc2.is_detection_pending());
    tcpc2.fail_look_for_connection.store(false, Ordering::SeqCst);
    let unattached2 = tcpc2.unattached_count.load(Ordering::SeqCst);
    tcpc2.sync_initial_state(None).await.unwrap();
    assert!(!tcpc2.is_detection_pending());
    assert!(tcpc2.toggling.load(Ordering::SeqCst));
    assert_eq!(tcpc2.unattached_count.load(Ordering::SeqCst), unattached2 + 1);
}

/// Verifies that `AttachWait` keeps `DRP = 1`, standard Sink attach locks to single-pin
/// `Rd/Open` or `Open/Rd`, `DebugAccessory.SNK` keeps `Rd/Rd`, and fixed `PortType::Sink` keeps
/// `STATIC_RD`.
#[fuchsia::test]
fn test_drp_sink_attach_commits_single_pin_rd_and_defers_drp_clear() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(100);
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| port.with_cc_debounce(CC_DEB));
        h.sync(None).unwrap();

        // 1. Standard CC1 Sink keeps `DRP_RD` during `AttachWait.SNK` and commits `SINK_CC1_RD` on
        // attach (preserving `RpValue` from `ROLE_CONTROL`).
        h.cc_alert(SNK_CC1, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
        h.advance_to_expiry(CC_DEB);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        assert_eq!(h.tcpc.role_control(), Some(SINK_CC1_RD));
        h.tcpc.set_vbus_present(false);
        h.tcpc.set_cc(OPEN);
        h.vbus_alert(None).unwrap();
        h.tcpc.set_vbus_present(true);

        // 2. Standard CC2 Sink commits `SINK_CC2_RD` (`Open/Rd`) on attach.
        h.cc_alert(SNK_CC2, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
        h.advance_to_expiry(CC_DEB);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        assert_eq!(h.tcpc.role_control(), Some(SINK_CC2_RD));
        h.tcpc.set_vbus_present(false);
        h.tcpc.set_cc(OPEN);
        h.vbus_alert(None).unwrap();
        h.tcpc.set_vbus_present(true);

        // 3. `DebugAccessory.SNK` commits `Rd/Rd` (`RoleControl::STATIC_RD`).
        let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
        h.cc_alert(snk_dbg, None).unwrap();
        h.advance_to_expiry(CC_DEB);
        assert_eq!(h.tcpc.typec_state(), TypecState::DebugAccessorySnk);
        assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
        h.tcpc.set_vbus_present(false);
        h.tcpc.set_cc(OPEN);
        h.vbus_alert(None).unwrap();
        h.tcpc.set_vbus_present(true);
        h.cancel_scope();
    }

    // 4. Fixed `PortType::Sink` keeps `STATIC_RD` (`Rd/Rd`) across attach.
    let mut h_sink = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Sink).with_cc_debounce(CC_DEB)
    });
    h_sink.sync(None).unwrap();
    h_sink.cc_alert(SNK_CC1, None).unwrap();
    h_sink.advance_to_expiry(CC_DEB);
    assert_eq!(h_sink.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h_sink.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    h_sink.cancel_scope();
}

/// Verifies that a transient `Look4Connection` failure recovers via `retry_once` for both
/// `PortType::Drp` and `PortType::Sink` without marking `detection_pending` or counting an
/// enable failure.
#[fuchsia::test(logging = false)]
async fn test_transient_look_for_connection_failure_retries_once() {
    for port_type in [PortType::Drp, PortType::Sink] {
        let scope = fasync::Scope::new();
        let tcpc = FakeTcpc::new_with_port_type(
            TypecPort::new(scope.to_handle())
                .with_port_type(port_type)
                .with_cc_debounce(zx::BootDuration::ZERO)
                .with_pd_debounce(zx::BootDuration::ZERO)
                .with_error_recovery(zx::BootDuration::ZERO)
                .with_discharge_timeout(zx::BootDuration::INFINITE),
            OPEN,
        );
        tcpc.fail_look_for_connection_once.store(true, Ordering::SeqCst);
        tcpc.sync_initial_state(None).await.unwrap();
        assert!(!tcpc.is_detection_pending());
        assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 0);
        assert_eq!(tcpc.toggling.load(Ordering::SeqCst), port_type == PortType::Drp);
        assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), 1);
    }
}

fn detection_retry_delay(attempt: u8) -> zx::BootDuration {
    DEFAULT_DETECTION_RETRY.delay_for_attempt(attempt).expect("valid detection_retry attempt")
}

/// Verifies that `RecoveryConfig::delay_for_attempt` handles disabled policies, 1-indexed bounds,
/// and `max_delay` clamping.
#[fuchsia::test]
fn test_recovery_config_delay_for_attempt() {
    assert_eq!(RecoveryConfig::DISABLED.delay_for_attempt(1), None);
    assert_eq!(DEFAULT_DETECTION_RETRY.delay_for_attempt(0), None);
    assert_eq!(
        DEFAULT_DETECTION_RETRY.delay_for_attempt(1),
        Some(zx::BootDuration::from_millis(250))
    );
    assert_eq!(
        DEFAULT_DETECTION_RETRY.delay_for_attempt(2),
        Some(zx::BootDuration::from_millis(500))
    );
    assert_eq!(
        DEFAULT_DETECTION_RETRY.delay_for_attempt(3),
        Some(zx::BootDuration::from_seconds(1))
    );
    assert_eq!(DEFAULT_DETECTION_RETRY.delay_for_attempt(4), None);

    const CLAMPED: RecoveryConfig = RecoveryConfig::new(
        zx::BootDuration::from_millis(25),
        zx::BootDuration::from_millis(60),
        4,
    );
    assert_eq!(CLAMPED.delay_for_attempt(1), Some(zx::BootDuration::from_millis(25)));
    assert_eq!(CLAMPED.delay_for_attempt(2), Some(zx::BootDuration::from_millis(50)));
    assert_eq!(CLAMPED.delay_for_attempt(3), Some(zx::BootDuration::from_millis(60)));
    assert_eq!(CLAMPED.delay_for_attempt(4), Some(zx::BootDuration::from_millis(60)));
}

/// Verifies that a timer-driven DRP Source detach whose `ROLE_CONTROL` write fails automatically
/// schedules bounded `detection_retry` backoff and recovers without incoming alerts or inflating
/// `enable_failure_count`.
#[fuchsia::test(logging = false)]
fn test_detection_retry_recovers_timer_driven_source_detach_without_alerts() {
    const SRC_DISCONNECT: zx::BootDuration = zx::BootDuration::from_millis(15);

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_src_disconnect(SRC_DISCONNECT).with_detection_retry(DEFAULT_DETECTION_RETRY)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "disconnect");

    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance_to_expiry(SRC_DISCONNECT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(!h.tcpc.is_busy());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    // Attempt 1 still fails: stays pending, does not inflate `enable_failure_count`, arms 500ms.
    h.advance_to_expiry(detection_retry_delay(1));
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    // Attempt 2 succeeds without any alert: restores `DRP_RD` + `Look4Connection`.
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    let toggles = h.tcpc.toggle_count.load(Ordering::SeqCst);
    h.advance_to_expiry(detection_retry_delay(2));
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));
    assert_eq!(h.tcpc.toggle_count.load(Ordering::SeqCst), toggles + 1);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    // A second failure episode after automatic recovery gets a fresh 3-attempt budget starting at 250ms.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.cc_alert(OPEN, None).unwrap();
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance_to_expiry(SRC_DISCONNECT);
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");

    h.advance_to_expiry(detection_retry_delay(1));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    h.advance_to_expiry(detection_retry_delay(2));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    h.advance_to_expiry(detection_retry_delay(3));
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    h.cancel_scope();
}

/// Verifies that a timer-driven `detection_retry` resamples a partner plugged in while
/// `Look4Connection` was stuck off and attaches cleanly after `tCCDebounce` without alerts.
#[fuchsia::test(logging = false)]
fn test_detection_retry_resamples_plugged_partner_and_attaches() {
    const SRC_DISCONNECT: zx::BootDuration = zx::BootDuration::from_millis(15);
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_src_disconnect(SRC_DISCONNECT)
            .with_cc_debounce(CC_DEBOUNCE)
            .with_detection_retry(DEFAULT_DETECTION_RETRY)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.cc_alert(OPEN, None).unwrap();
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance_to_expiry(SRC_DISCONNECT);
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");

    // Partner plugs in while detection is stuck on `RESOLVED_SRC` with no alert.
    h.tcpc.set_cc(SNK_CC1);
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.advance_to_expiry(detection_retry_delay(1));
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "cc_attach");

    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    h.cancel_scope();
}

/// Verifies that `detection_retry` recovers a port left in `RoleSync::ResetUnsynced` after a
/// failed `recover_from_reset` `ROLE_CONTROL` write, calling `on_unattached` and clearing
/// `detection_pending` / `!role_control_synced`.
#[fuchsia::test(logging = false)]
fn test_detection_retry_recovers_from_reset_unsynced() {
    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_detection_retry(DEFAULT_DETECTION_RETRY));
    h.sync(None).unwrap();
    let unattached_before = h.tcpc.unattached_count.load(Ordering::SeqCst);

    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert!(!h.tcpc.is_role_control_synced());
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    let toggles = h.tcpc.toggle_count.load(Ordering::SeqCst);
    h.advance_to_expiry(detection_retry_delay(1));
    assert!(h.tcpc.is_role_control_synced());
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));
    assert_eq!(h.tcpc.toggle_count.load(Ordering::SeqCst), toggles + 1);
    assert_eq!(h.tcpc.unattached_count.load(Ordering::SeqCst), unattached_before + 1);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    h.cancel_scope();
}

/// Verifies that `detection_retry` does not hold wake leases across backoff, exhausts after the
/// configured 3 attempts (`250ms -> 500ms -> 1s`), does not re-arm on incoming alerts once
/// exhausted, and resets its retry budget on an explicit `set_enabled(true)` or `sync_initial_state`.
#[fuchsia::test(logging = false)]
fn test_detection_retry_exhausts_bounded_attempts_and_resets_on_explicit_enable() {
    const IDLE_WINDOW: zx::BootDuration = zx::BootDuration::from_seconds(10);

    // Verify bounded detection retries run 3 attempts (`250ms, 500ms, 1s`) without holding a wake
    // lease.
    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_detection_retry(DEFAULT_DETECTION_RETRY));
    let (lease, observer) = zx::EventPair::create();
    h.tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(h.sync(Some(lease)).is_err());
    assert!(is_lease_closed(&observer));
    assert!(h.tcpc.is_detection_pending());
    assert!(!h.tcpc.is_busy());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    h.advance_to_expiry(detection_retry_delay(1));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    h.advance_to_expiry(detection_retry_delay(2));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    h.advance_to_expiry(detection_retry_delay(3));
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert!(!h.advance(IDLE_WINDOW));

    // Spurious alerts after exhaustion still retry inline once, without restarting timer backoff.
    assert!(h.cc_alert(OPEN, None).is_err());
    assert!(h.vbus_alert(None).is_err());
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");

    // A second `sync_initial_state` restarts the retry budget.
    assert!(h.sync(None).is_err());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 2);
    h.advance_to_expiry(detection_retry_delay(1));
    h.advance_to_expiry(detection_retry_delay(2));
    h.advance_to_expiry(detection_retry_delay(3));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");

    // Explicit `set_enabled(true)` starts a fresh retry budget.
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(true, None).await }).is_err());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 3);

    h.tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    h.advance_to_expiry(detection_retry_delay(1));
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));
    h.cancel_scope();
}

/// Verifies that `detection_retry` preserves an active countdown across failing CC and VBUS alerts.
#[fuchsia::test(logging = false)]
fn test_detection_retry_preserves_countdown_across_failed_alerts() {
    const PARTIAL_DELAY: zx::BootDuration = zx::BootDuration::from_millis(100);
    let remaining_delay = detection_retry_delay(1) - PARTIAL_DELAY;

    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_detection_retry(DEFAULT_DETECTION_RETRY));
    h.tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(h.sync(None).is_err());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    assert!(!h.advance(PARTIAL_DELAY));
    assert!(h.cc_alert(OPEN, None).is_err());
    assert!(h.vbus_alert(None).is_err());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");
    h.tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    h.advance_to_expiry(remaining_delay);
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    h.cancel_scope();
}

/// Verifies that successful alert recovery cancels any pending `detection_retry` timer.
#[fuchsia::test(logging = false)]
fn test_detection_retry_cancels_on_alert_recovery() {
    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_detection_retry(DEFAULT_DETECTION_RETRY));
    h.tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(h.sync(None).is_err());
    h.tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(!h.advance(detection_retry_delay(1)));
    h.cancel_scope();
}

/// Verifies that partner detection cancels any pending `detection_retry` timer.
#[fuchsia::test(logging = false)]
fn test_detection_retry_cancels_on_partner_attach() {
    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_detection_retry(DEFAULT_DETECTION_RETRY));
    h.tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(h.sync(None).is_err());
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(!h.advance(detection_retry_delay(1)));
    h.cancel_scope();
}

/// Verifies that `set_enabled(false)` cancels any pending `detection_retry` timer.
#[fuchsia::test(logging = false)]
fn test_detection_retry_cancels_on_disable() {
    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_detection_retry(DEFAULT_DETECTION_RETRY));
    h.tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(h.sync(None).is_err());
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(!h.advance(detection_retry_delay(1)));
    h.cancel_scope();
}

/// Verifies `PreAlertFaults`: a disarm fault newly incurred during a settled alert turn is not
/// retried in the same turn, and instead waits for the next alert turn to retry.
#[fuchsia::test(logging = false)]
async fn test_pre_alert_faults_defers_new_fault_to_next_alert() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, OPEN).await;
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.set_vbus_level(VbusLevel::Gap);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(tcpc.port.state.lock().runner.hw.vbus_seen_below_present);

    // The failed `disarm_vbus_discharge` retries once (2 attempts) and leaves `vbus_discharge`
    // unconfirmed-enabled, without triggering `reconcile_settled_faults` in the same turn.
    tcpc.set_vbus_level(VbusLevel::Present);
    tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    tcpc.discharge_write_attempts.store(0, Ordering::SeqCst);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.discharge_write_attempts.load(Ordering::SeqCst), 2);
    assert!(tcpc.port.state.lock().runner.hw.vbus_discharge.is_unconfirmed_enabled());

    // The next alert observes the pre-existing fault and disarms via `reconcile_settled_faults`.
    tcpc.fail_discharge_write.store(false, Ordering::SeqCst);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.discharge_write_attempts.load(Ordering::SeqCst), 3);
    assert!(!tcpc.is_vbus_discharge_armed());
}

/// Verifies the `reconcile_hw` write order on `AttachWait.SRC` and `Attached.SRC`.
#[fuchsia::test]
fn test_source_attach_wait_and_attach_hw_write_order() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(100);
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_cc_debounce(CC_DEB));
    h.sync(None).unwrap();

    h.tcpc.set_vsafe0v(false);
    h.tcpc.port.state.lock().runner.hw.vbus_sink = PowerPathState::Unknown;
    h.tcpc.hw_writes.lock().clear();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(*h.tcpc.hw_writes.lock(), vec![HwWrite::Sink(false), HwWrite::Discharge(true)]);

    h.tcpc.port.state.lock().runner.hw.vbus_sink = PowerPathState::Unknown;
    h.tcpc.hw_writes.lock().clear();
    h.tcpc.set_vsafe0v(true);
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(
        *h.tcpc.hw_writes.lock(),
        vec![HwWrite::Role(RESOLVED_SRC), HwWrite::Sink(false), HwWrite::Discharge(false)]
    );
    h.cancel_scope();
}
