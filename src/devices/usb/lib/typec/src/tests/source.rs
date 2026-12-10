// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

/// Verifies that a DRP port presents `DRP_RD` and toggles in `Unattached`, enables VBUS sourcing
/// before `on_partner_attached(Source)`, refuses VBUS discharge while sourcing, and cuts VBUS
/// before `on_partner_detached` on a physical detach.
#[fuchsia::test(logging = false)]
async fn test_drp_source_session_drives_vbus_source() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    assert_eq!(*tcpc.role_writes.lock(), vec![RoleControl::DRP_RD]);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), 1);

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(*tcpc.source_writes.lock(), vec![false, true]);
    assert_eq!(*tcpc.source_enabled_at_attach.lock(), Some(true));
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));

    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());

    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(*tcpc.source_writes.lock(), vec![false, true, false]);
    assert_eq!(*tcpc.source_enabled_at_detach.lock(), Some(false));
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), 2);
    // `Unattached` restores `DRP_RD`, `Attached.SRC` commits `Rp/Rp` with toggling off (TCPCI
    // Figure 4-24), and detach restores `DRP_RD`.
    assert_eq!(
        *tcpc.role_writes.lock(),
        vec![RoleControl::DRP_RD, RESOLVED_SRC, RoleControl::DRP_RD]
    );
}

/// Verifies that a Source attach whose VBUS enable or `on_partner_attached` fails cuts VBUS (even
/// when `write_vbus_source(true)` partially energized hardware before returning `Err`), marks the
/// source stuck if the recovery cut also fails, and holds the partner in `AttachWait.SRC`
/// (keeping `PortType::Drp`) until unplugged.
#[fuchsia::test(logging = false)]
async fn test_failed_source_attach_holds_partner_until_unplug() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    tcpc.source_writes.lock().clear();

    // 1. VBUS enable fails without energizing hardware; the recovery cut writes `false` to ensure
    // local sourcing stays off.
    tcpc.fail_source_write.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(*tcpc.source_writes.lock(), vec![false]);
    assert!(!tcpc.events.lock().iter().any(|e| e.starts_with("attached")));
    tcpc.fail_source_write.store(false, Ordering::SeqCst);

    // An unchanged sample does not retry the attach.
    tcpc.source_writes.lock().clear();
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.source_writes.lock().is_empty());

    // Unplugging resumes DRP toggling.
    let toggles = tcpc.toggle_count.load(Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles + 1);

    // 2. Partial enable failure that energized VBUS before returning `Err` cuts VBUS at once,
    // bleeds residual VBUS, and stops local sourcing; if the recovery cut also fails, the port
    // self-disables (`Disabled(VbusSourceStuck)`) with `is_vbus_source_enabled() == true` until
    // cleared and re-enabled.
    tcpc.source_writes.lock().clear();
    tcpc.fail_source_write.store(true, Ordering::SeqCst);
    tcpc.fail_source_write_energizes_vbus.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(*tcpc.source_writes.lock(), vec![false]);
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.set_vsafe0v(true);
    settle_cc(&tcpc, OPEN).await;
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);
    tcpc.fail_source_write.store(false, Ordering::SeqCst);
    tcpc.fail_source_write_energizes_vbus.store(false, Ordering::SeqCst);
    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_discharge_armed());
    tcpc.set_vsafe0v(true);
    tcpc.set_cc(OPEN);
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_discharge_armed());

    // 3. `on_partner_attached(Source)` fails after VBUS was enabled.
    tcpc.source_writes.lock().clear();
    tcpc.fail_attach.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(*tcpc.source_writes.lock(), vec![true, false]);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    tcpc.fail_attach.store(false, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    // 4. VBUS enable fails without energizing and the recovery cut also fails (`Disabled`).
    tcpc.source_writes.lock().clear();
    tcpc.fail_source_write.store(true, Ordering::SeqCst);
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_source_stuck_count, 2);
    tcpc.fail_source_write.store(false, Ordering::SeqCst);
    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.set_cc(OPEN);
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    // A new partner then attaches normally.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());
}

/// Verifies that `set_port_type` tears down `Attached.SRC` (cutting VBUS before forwarding the
/// wake lease to `on_partner_detached`) and cancels `AttachWait.SRC` without detach callbacks.
#[fuchsia::test(logging = false)]
async fn test_set_port_type_tears_down_source_sessions() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    // 1. Leaving DRP while attached as a Source forwards the caller's wake lease to
    // `on_partner_detached` and drops it on completion.
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.events.lock().clear();
    let (lease, observer) = zx::EventPair::create();
    tcpc.set_port_type(PortType::Sink, Some(lease)).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(*tcpc.source_enabled_at_detach.lock(), Some(false));
    assert_eq!(*tcpc.source_writes.lock(), vec![false, true, false]);
    assert_eq!(*tcpc.events.lock(), vec!["detached:lease=true"]);
    assert!(is_lease_closed(&observer));
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disconnect_count, 1);

    // 2. Leaving DRP during `AttachWait.SRC` cancels the attach without running detach callbacks.
    tcpc.set_cc(OPEN);
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(SRC_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disconnect_count, 1);
}

/// Verifies that `set_port_type` defers `ROLE_CONTROL` during a Sink session, applies
/// immediately in `Unattached` (skipping redundant writes), and maps `Unattached.SRC` to
/// `Unattached.SNK` when switching to `PortType::Sink`.
#[fuchsia::test(logging = false)]
async fn test_set_port_type_defers_during_sink_and_applies_in_unattached() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Sink).await;

    // 1. Entering DRP while attached as a Sink defers `ROLE_CONTROL` until VBUS-loss detach.
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    let writes_before = tcpc.role_writes.lock().len();
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    assert_eq!(tcpc.role_writes.lock().len(), writes_before);
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    tcpc.set_cc(OPEN);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    tcpc.set_vbus_present(true);

    // 2. In `Unattached` the change applies immediately; re-applying the same type is a no-op.
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));
    let writes = tcpc.role_writes.lock().len();
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert_eq!(tcpc.role_writes.lock().len(), writes);

    // 3. A DRP in `Unattached.SRC` that becomes Sink-only reports `Unattached.SNK`.
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSrc);
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that Source attach refuses to enable VBUS sourcing (`source_attach_failure_count`) and
/// holds the partner in `AttachWait.SRC` if closing the Sink path left the sink path stuck open.
#[fuchsia::test(logging = false)]
async fn test_source_attach_refuses_to_enable_while_sink_path_stuck_open() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    // Open the sink path during a Sink session, then detach with `sink_stuck_open` so closing
    // the sink path reports it still open (`PowerPathState::Enabled { confirmed: true }`).
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    tcpc.sink_stuck_open.store(true, Ordering::SeqCst);
    tcpc.set_cc(OPEN);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    tcpc.set_vsafe0v(true);

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.source_attach_failure_count, 1);
    assert!(tcpc.source_writes.lock().iter().all(|&enable| !enable));

    tcpc.sink_stuck_open.store(false, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());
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
    assert_eq!(*tcpc.source_writes.lock(), vec![false]);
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
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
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
    assert!(tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_present().await.unwrap());
    assert!(!tcpc.is_vbus_safe0v().await.unwrap());
}

/// Verifies that a transient `ROLE_CONTROL` commit failure on Source attach recovers via retry without
/// aborting the attach.
#[fuchsia::test(logging = false)]
async fn test_attach_wait_commit_role_failure_does_not_abort_source_attach() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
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
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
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
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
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
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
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
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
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

/// Verifies that `set_port_type` returns `Err` when its `ROLE_CONTROL` write or `Look4Connection`
/// command fails, keeping the requested `port_type()` with `is_detection_pending()` set (skipping
/// `on_unattached()` on `Err`) so repeating the same `set_port_type` or alerts retry cleanly.
#[fuchsia::test(logging = false)]
async fn test_set_port_type_propagates_hardware_errors() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    // Enter `Unattached.SRC` (`DRP_RP`) via an `AttachWait.SNK` exit without VBUS so a failed
    // `set_port_type(PortType::Sink)` keeps `PortType::Sink` with `is_detection_pending()` and
    // skips `on_unattached`.
    tcpc.set_vbus_present(false);
    settle_cc(&tcpc, SNK_CC1).await;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSrc);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RP));
    let unattached_before = tcpc.unattached_count.load(Ordering::SeqCst);

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Sink);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RP));
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached_before);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    tcpc.fail_role_write.store(false, Ordering::SeqCst);

    tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached_before + 1);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 2);
    tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);

    // Retrying `set_port_type` with the same `PortType::Sink` re-issues `Look4Connection` instead
    // of short-circuiting and invokes `on_unattached`.
    let toggles_before_same = tcpc.toggle_count.load(Ordering::SeqCst);
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert!(!tcpc.is_detection_pending());
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles_before_same + 1);
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached_before + 2);

    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));

    // When a reset left `role_control_synced == false` while `port_type` is already `Drp`,
    // `set_port_type(PortType::Drp)` still rewrites `DRP_RD` and restarts toggling.
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    let writes_before = tcpc.role_writes.lock().len();
    let toggles_before = tcpc.toggle_count.load(Ordering::SeqCst);
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    assert_eq!(tcpc.role_writes.lock().len(), writes_before + 1);
    assert_eq!(tcpc.toggle_count.load(Ordering::SeqCst), toggles_before + 1);
}

/// Verifies that `set_port_type` re-samples `CC_STATUS` after switching in `Unattached` (so an
/// already-present Sink attaches without another CC alert) and counts failed `ROLE_CONTROL` or
/// `Look4Connection` writes in `enable_failure_count` with `detection_pending` set.
#[fuchsia::test(logging = false)]
async fn test_set_port_type_resamples_cc_and_counts_enable_failure() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Sink).await;

    // A Sink partner was ignored under `PortType::Sink`; switching to `Drp` re-samples `CC_STATUS`
    // immediately and attaches without another `handle_cc_status`.
    tcpc.set_cc(SRC_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    // Leaving `Drp` while attached as Source counts a failed `ROLE_CONTROL` write and sets
    // `detection_pending`; repeating `set_port_type(Sink)` recovers once writes succeed.
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Sink);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.set_cc(OPEN);
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert!(!tcpc.is_detection_pending());
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));

    // In `Unattached`, a transient `ROLE_CONTROL` failure retries once without counting an error;
    // a persistent failure keeps the requested `port_type()`, sets `is_detection_pending()`, and
    // increments `enable_failure_count`.
    tcpc.fail_role_write_once.store(true, Ordering::SeqCst);
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 2);
    tcpc.fail_role_write.store(false, Ordering::SeqCst);

    tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert!(tcpc.is_detection_pending());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 3);

    tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    assert!(!tcpc.is_detection_pending());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
}

/// Verifies that switching from `PortType::Drp` to `PortType::Sink` while `AttachWait.SNK` is
/// debouncing `tPDDebounce` exits to `Unattached.SNK` with `STATIC_RD` rather than
/// `Unattached.SRC`.
#[fuchsia::test]
async fn test_set_port_type_sink_during_attach_wait_snk_exits_to_unattached_snk() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    let gate = tcpc.port.debounce_gate().lock().await;

    tcpc.set_vbus_present(false);
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);

    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert_eq!(tcpc.port_type(), PortType::Sink);

    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));
}

/// Verifies that a `PortType::Drp` port rejects the default
/// [`PortController::write_role_control`] during `sync_initial_state`, marking `detection_pending`
/// and incrementing `enable_failure_count`.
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
            .with_port_type(PortType::Drp(TryRole::None)),
        cc: Mutex::new(OPEN),
        vsafe0v: AtomicBool::new(true),
    });
    assert!(minimal_drp.sync_initial_state(None).await.is_err());
    assert!(minimal_drp.is_detection_pending());
    assert_eq!(minimal_drp.port.state.lock().machine.telemetry.enable_failure_count, 1);
}

/// Verifies that the default [`PortController::write_vbus_source`] holds Source attach in
/// `AttachWait.SRC` and increments `source_attach_failure_count`.
#[fuchsia::test(logging = false)]
async fn test_default_write_vbus_source_holds_source_attach() {
    struct DrpNoSourceTcpc {
        port: TypecPort,
        cc: Mutex<CcStatus>,
    }

    impl PortController for DrpNoSourceTcpc {
        async fn read_cc_status(&self) -> Result<CcStatus> {
            Ok(*self.cc.lock())
        }
        async fn is_vbus_safe0v(&self) -> Result<bool> {
            Ok(true)
        }
        async fn is_vbus_present(&self) -> Result<bool> {
            Ok(false)
        }
        async fn write_role_control(&self, _role: RoleControl) -> Result<()> {
            Ok(())
        }
    }

    impl Typec for DrpNoSourceTcpc {
        fn typec(&self) -> &TypecPort {
            &self.port
        }
    }

    let scope = fasync::Scope::new();
    let tcpc = Arc::new(DrpNoSourceTcpc {
        port: TypecPort::new(scope.to_handle())
            .with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
            .with_port_type(PortType::Drp(TryRole::None)),
        cc: Mutex::new(OPEN),
    });
    tcpc.sync_initial_state(None).await.unwrap();
    assert!(!tcpc.is_detection_pending());

    *tcpc.cc.lock() = SRC_CC1;
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;

    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.source_attach_failure_count, 1);
}

/// Verifies that `Unattached.SRC` (entered when a DRP leaves `AttachWait.SNK` on `SNK.Open`)
/// presents `DRP_RP` with toggling active and attaches both a Sink (`SRC_CC1 -> Attached.SRC`)
/// and a Source (`SNK_CC1 -> Attached.SNK`) partner.
#[fuchsia::test]
async fn test_unattached_src_attaches_sink_and_source_partners() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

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
    assert!(tcpc.is_vbus_source_enabled());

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

/// Verifies that `sync_initial_state` writes `write_vbus_source(false)` before sampling VBUS, and
/// marks `is_vbus_source_enabled()` when that initial cut fails so stuck-source guards engage.
#[fuchsia::test(logging = false)]
async fn test_sync_initial_state_cuts_bootloader_vbus_source() {
    let scope = fasync::Scope::new();

    // 1. Bootloader left local VBUS sourced with no partner VBUS present: `sync_initial_state`
    // turns sourcing off before checking `is_vbus_present()`, entering `AttachWait.SNK`.
    let boot_sourced = FakeTcpc::new(&scope, SNK_CC1);
    boot_sourced.set_local_vbus_sourced(true);
    boot_sourced.set_vbus_present(false);
    boot_sourced.sync_initial_state(None).await.unwrap();
    boot_sourced.wait_for_debounce().await;
    assert!(!boot_sourced.is_vbus_source_enabled());
    assert_eq!(*boot_sourced.source_writes.lock(), vec![false]);
    assert_eq!(boot_sourced.typec_state(), TypecState::AttachWaitSnk);
    assert!(!boot_sourced.port.state.lock().machine.is_partner_held());
    assert_ne!(*boot_sourced.hw_sink.lock(), Some(true));

    // 2. If cutting bootloader VBUS fails during `sync_initial_state`, the call returns `Err`,
    // records `is_vbus_source_enabled() == true`, and self-disables (`Disabled(VbusSourceStuck)`)
    // without opening the sink path, then clears cleanly on `set_enabled(false)`.
    let boot_stuck = FakeTcpc::new(&scope, SNK_CC1);
    boot_stuck.set_local_vbus_sourced(true);
    boot_stuck.set_vbus_present(false);
    boot_stuck.fail_source_disable.store(true, Ordering::SeqCst);
    assert!(boot_stuck.sync_initial_state(None).await.is_err());
    boot_stuck.wait_for_debounce().await;
    assert!(boot_stuck.is_vbus_source_enabled());
    assert_eq!(boot_stuck.typec_state(), TypecState::Disabled);
    assert_eq!(boot_stuck.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(boot_stuck.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);
    assert_ne!(*boot_stuck.hw_sink.lock(), Some(true));

    boot_stuck.fail_source_disable.store(false, Ordering::SeqCst);
    boot_stuck.set_enabled(false, None).await.unwrap();
    assert!(!boot_stuck.is_vbus_source_enabled());
    assert!(boot_stuck.is_disabled());
    boot_stuck.set_enabled(true, None).await.unwrap();
    assert_eq!(boot_stuck.typec_state(), TypecState::AttachWaitSnk);
}

/// Verifies that a persistent `ROLE_CONTROL` commit failure on a DRP Source attach blocks
/// enabling VBUS (`Attached.SRC` is never entered while `ROLE_CONTROL.DRP == 1`), increments
/// `source_attach_failure_count`, holds the partner until unplug, and attaches normally once
/// `ROLE_CONTROL` writes succeed again.
#[fuchsia::test(logging = false)]
async fn test_persistent_role_commit_failure_blocks_sourcing_vbus_with_drp() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(*tcpc.source_writes.lock(), vec![false]);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.source_attach_failure_count, 1);

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(tcpc.is_vbus_source_enabled());
}

/// Verifies that a DRP Sink attach whose `ROLE_CONTROL` commit (`DRP = 0`) fails still
/// attaches, increments `sink_role_commit_failure_count` (and exports it in Inspect), and retries
/// committing `SINK_CC1_RD` once on the next settled CC alert.
#[fuchsia::test(logging = false)]
async fn test_sink_role_commit_failure_counts_and_retries_on_alert() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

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
    assert!(!h.tcpc.is_vbus_source_enabled());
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
    assert!(h.tcpc.is_vbus_source_enabled());

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "disconnect");
    assert!(h.tcpc.is_vbus_source_enabled());
    h.advance_to_expiry(crate::port::APPLY_RC_SETTLE_FLOOR);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(h.tcpc.is_vbus_source_enabled());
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
    assert!(h.tcpc.is_vbus_source_enabled());
    h.advance_to_expiry(crate::port::APPLY_RC_SETTLE_FLOOR);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_vbus_source_enabled());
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
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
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
    for port_type in [PortType::Drp(TryRole::None), PortType::Sink] {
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
        assert_eq!(tcpc.toggling.load(Ordering::SeqCst), port_type == PortType::Drp(TryRole::None));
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

/// Verifies that an explicit `set_port_type` restarts an exhausted `detection_retry` budget.
#[fuchsia::test(logging = false)]
fn test_detection_retry_exhaustion_resets_on_set_port_type() {
    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_detection_retry(DEFAULT_DETECTION_RETRY));
    h.tcpc.fail_look_for_connection.store(true, Ordering::SeqCst);
    assert!(h.sync(None).is_err());
    h.advance_to_expiry(detection_retry_delay(1));
    h.advance_to_expiry(detection_retry_delay(2));
    h.advance_to_expiry(detection_retry_delay(3));
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");

    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_port_type(PortType::Sink, None).await }).is_err());
    assert_eq!(h.tcpc.port_type(), PortType::Sink);
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "detection_retry");

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.tcpc.fail_look_for_connection.store(false, Ordering::SeqCst);
    h.advance_to_expiry(detection_retry_delay(1));
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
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
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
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
        vec![
            HwWrite::Role(RESOLVED_SRC),
            HwWrite::Sink(false),
            HwWrite::Discharge(false),
            HwWrite::Source(true),
        ]
    );
    h.cancel_scope();
}

/// Verifies that a stuck VBUS source self-disables (`Disabled(VbusSourceStuck)`) with
/// `FORCE_OPEN` and never opens the sink path (even across `SNK_CC1` alerts or while lingering
/// local ~5 V remains after the cut), attaching a Source partner once `vSafe0V` clears, partner
/// VBUS arrives, and `set_enabled(true)` succeeds.
#[fuchsia::test(logging = false)]
async fn test_stuck_vbus_source_self_disables_and_blocks_sink_path() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    tcpc.hold_local_vbus_after_cut.store(true, Ordering::SeqCst);

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);

    // Source partner CC alerts while stuck disabled keep the port `Disabled` and never open sink.
    tcpc.sink_writes.lock().clear();
    tcpc.events.lock().clear();
    tcpc.set_vbus_present(false);
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.sink_writes.lock().contains(&true));
    assert_ne!(*tcpc.hw_sink.lock(), Some(true));
    assert_eq!(tcpc.port.state.lock().machine.telemetry.sink_attach_failure_count, 0);

    // Clearing the stuck supply via `handle_vbus_change` while lingering local ~5 V remains cuts
    // VBUS and arms residual discharge without leaving `Disabled`.
    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.current_vbus_level(), VbusLevel::Present);
    assert_ne!(*tcpc.hw_sink.lock(), Some(true));

    // Once local VBUS reaches `vSafe0V`, partner VBUS arrives, and `set_enabled(true)` restores DRP
    // terminations, the Sink attaches cleanly.
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_discharge_armed());

    tcpc.set_vbus_present(true);
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(*tcpc.hw_sink.lock(), Some(true));
}

/// Verifies that a stuck VBUS source in `Disabled(VbusSourceStuck)` is automatically retried on
/// both VBUS alerts (arming residual discharge until `vSafe0V`) and CC alerts.
#[fuchsia::test(logging = false)]
async fn test_stuck_vbus_source_retried_on_vbus_and_cc_alerts() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    // 1. `handle_vbus_change` retries the cut while `Disabled`, arms residual discharge, and
    // disarms once `vSafe0V` arrives.
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());

    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);

    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_discharge_armed());
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    // 2. `handle_cc_status` retries the stuck cut (not skipped while `is_vbus_source_enabled()`).
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());

    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that a stuck VBUS source on `set_port_type(PortType::Sink)` or `set_enabled(false)`
/// self-disables (`Disabled(VbusSourceStuck)`), refuses `set_enabled(true)` while sourcing remains
/// stuck, and retries on `set_enabled(false)` before re-enabling with the requested `port_type`.
#[fuchsia::test(logging = false)]
async fn test_stuck_vbus_source_on_set_port_type_and_enable() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    // 1. `set_port_type(PortType::Sink)` during `Attached.SRC` self-disables when stopping VBUS
    // sourcing fails, keeping `PortType::Sink` and `is_vbus_source_enabled() == true`.
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.events.lock().clear();
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Sink);
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);
    assert!(
        tcpc.events.lock().iter().any(|e| e.contains("VbusSourceStuck { detached_partner: true }"))
    );

    // `set_enabled(false)` while already `Disabled` and still stuck returns `Err`.
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());

    // `set_enabled(true)` refuses to re-enable while sourcing remains stuck and skips
    // `on_port_enabling`.
    tcpc.events.lock().clear();
    let enable_failures_before = tcpc.port.state.lock().machine.telemetry.enable_failure_count;
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(
        tcpc.port.state.lock().machine.telemetry.enable_failure_count,
        enable_failures_before + 1
    );
    assert!(!tcpc.events.lock().iter().any(|e| e.starts_with("port_enabling:")));

    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));

    // 2. `set_enabled(false)` also returns `Err` when stuck (with `detached_partner: true`) and
    // retries on repeated `set_enabled(false)`.
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.events.lock().clear();
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    tcpc.set_cc(OPEN);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_source_stuck_count, 2);
    assert!(
        tcpc.events.lock().iter().any(|e| e.contains("VbusSourceStuck { detached_partner: true }"))
    );

    tcpc.events.lock().clear();
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(
        tcpc.port.state.lock().machine.telemetry.enable_failure_count,
        enable_failures_before + 2
    );
    assert!(!tcpc.events.lock().iter().any(|e| e.starts_with("port_enabling:")));

    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(!tcpc.is_vbus_source_enabled());

    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.is_vbus_source_enabled());

    // 3. Disabling when an already-stuck VBUS source had no attached partner emits
    // `detached_partner: false`.
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.set_cc(OPEN);
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    tcpc.events.lock().clear();
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(
        tcpc.events.lock().iter().any(|e| e.contains("VbusSourceStuck { detached_partner: true }"))
    );

    let reset_stuck = FakeTcpc::new(&scope, OPEN);
    reset_stuck.set_local_vbus_sourced(true);
    reset_stuck.fail_source_disable.store(true, Ordering::SeqCst);
    assert!(reset_stuck.handle_cc_status(None).await.is_err());
    assert_eq!(reset_stuck.typec_state(), TypecState::Disabled);
    assert!(
        reset_stuck
            .events
            .lock()
            .iter()
            .any(|e| e.contains("VbusSourceStuck { detached_partner: false }"))
    );
}

/// Verifies that when self-disabling on a stuck VBUS source (`Disabled(VbusSourceStuck)`) fails to
/// write `RoleControl::FORCE_OPEN`, `role_control_synced()` becomes `false` so a subsequent VBUS
/// alert rewrites `FORCE_OPEN` and anchors the `tErrorRecovery` hold from that resync time.
#[fuchsia::test(logging = false)]
fn test_stuck_vbus_source_force_open_failure_marks_unsynced_and_resyncs() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);
    const STALE_ELAPSED: zx::BootDuration = zx::BootDuration::from_millis(40);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_error_recovery(ERROR_RECOVERY));
    h.sync(None).unwrap();

    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(zx::BootDuration::ZERO);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    // Fail both stopping VBUS and writing `FORCE_OPEN` when tearing down `Attached.SRC`.
    h.tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.tcpc.set_cc(OPEN);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert!(!h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), None);

    h.advance(STALE_ELAPSED);
    h.tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));

    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());

    h.advance(ERROR_RECOVERY - ONE_MS);
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(h.tcpc.is_disabled());

    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that a first runtime `handle_cc_status` or `handle_vbus_change` alert (without prior
/// `sync_initial_state`) cuts an `Unknown` bootloader VBUS source, and self-disables with
/// `VbusSourceStuck` before opening the sink path if the cut fails.
#[fuchsia::test(logging = false)]
async fn test_first_runtime_alert_cuts_unknown_boot_vbus_source() {
    let scope = fasync::Scope::new();

    // 1. First runtime `handle_cc_status` cuts unknown VBUS source before attaching a Sink.
    let cc_cut = FakeTcpc::new(&scope, SNK_CC1);
    cc_cut.set_local_vbus_sourced(true);
    cc_cut.set_vbus_present(false);
    cc_cut.handle_cc_status(None).await.unwrap();
    cc_cut.wait_for_debounce().await;
    assert!(!cc_cut.is_vbus_source_enabled());
    assert_eq!(*cc_cut.source_writes.lock(), vec![false]);
    assert_eq!(cc_cut.typec_state(), TypecState::AttachWaitSnk);
    assert_ne!(*cc_cut.hw_sink.lock(), Some(true));

    // 2. Failing the cut on a first `handle_cc_status` self-disables without opening the sink path.
    let cc_stuck = FakeTcpc::new(&scope, SNK_CC1);
    cc_stuck.set_local_vbus_sourced(true);
    cc_stuck.fail_source_disable.store(true, Ordering::SeqCst);
    assert!(cc_stuck.handle_cc_status(None).await.is_err());
    assert!(cc_stuck.is_vbus_source_enabled());
    assert_eq!(cc_stuck.typec_state(), TypecState::Disabled);
    assert_eq!(cc_stuck.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(cc_stuck.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);
    assert_ne!(*cc_stuck.hw_sink.lock(), Some(true));

    // 3. First runtime `handle_vbus_change` cuts unknown VBUS source, and self-disables if stuck.
    let vbus_cut = FakeTcpc::new(&scope, OPEN);
    vbus_cut.set_local_vbus_sourced(true);
    vbus_cut.handle_vbus_change(None).await.unwrap();
    assert!(!vbus_cut.is_vbus_source_enabled());
    assert_eq!(*vbus_cut.source_writes.lock(), vec![false]);
    assert_eq!(vbus_cut.typec_state(), TypecState::UnattachedSnk);

    let vbus_stuck = FakeTcpc::new(&scope, SNK_CC1);
    vbus_stuck.set_local_vbus_sourced(true);
    vbus_stuck.fail_source_disable.store(true, Ordering::SeqCst);
    assert!(vbus_stuck.handle_vbus_change(None).await.is_err());
    assert!(vbus_stuck.is_vbus_source_enabled());
    assert_eq!(vbus_stuck.typec_state(), TypecState::Disabled);
    assert_eq!(vbus_stuck.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(vbus_stuck.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);
    assert_ne!(*vbus_stuck.hw_sink.lock(), Some(true));
}

/// Verifies that `recover_from_reset` does not self-disable when `vbus_source` was already
/// confirmed `Off` before the reset even if the post-reset `write_vbus_source(false)` fails,
/// whereas it still self-disables (`VbusSourceStuck`) when sourcing was enabled or `Unknown`.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_preserves_confirmed_off_source_state() {
    let scope = fasync::Scope::new();

    // 1. Confirmed `Off` before reset: post-reset cut failure preserves `Off` and keeps Sink
    // operation working.
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_disabled());
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_source_stuck_count, 0);

    // 2. Actively sourcing before reset: post-reset cut failure self-disables with
    // `VbusSourceStuck`.
    tcpc.fail_source_disable.store(false, Ordering::SeqCst);
    tcpc.set_cc(OPEN);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.fail_source_disable.store(true, Ordering::SeqCst);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);

    // 3. `Unknown` before reset: post-reset cut failure also self-disables with `VbusSourceStuck`.
    let unknown = FakeTcpc::new(&scope, OPEN);
    unknown.fail_source_disable.store(true, Ordering::SeqCst);
    assert!(unknown.recover_from_reset(None).await.is_err());
    assert_eq!(unknown.typec_state(), TypecState::Disabled);
    assert!(unknown.is_vbus_source_enabled());
    assert_eq!(unknown.port.state.lock().machine.telemetry.vbus_source_stuck_count, 1);
}

/// Verifies that a second `sync_initial_state` while already in `Attached.SRC` returns `None` from
/// `initial_vbus_role` instead of sampling `is_vbus_safe0v` while sourcing VBUS.
#[fuchsia::test]
async fn test_second_sync_initial_state_in_attached_src_skips_vbus_sample() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());

    tcpc.sync_initial_state(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());
}

/// Verifies that `set_port_type` Source-session teardown enters `ErrorRecovery` (`FORCE_OPEN` for
/// `tErrorRecovery`) before presenting the new `PortType`, preserves residual VBUS discharge across
/// the hold, applies a subsequent `set_port_type` at expiry, and yields cleanly to
/// `set_enabled(false)`.
#[fuchsia::test(logging = false)]
fn test_set_port_type_source_teardown_holds_error_recovery_for_t_error_recovery() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(100);
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(170);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_error_recovery(ERROR_RECOVERY).with_cc_debounce(CC_DEB)
    });
    h.sync(None).unwrap();

    // 1. Leaving `PortType::Drp` during `Attached.SRC` cuts VBUS, detaches, and holds
    // `ErrorRecovery` (`FORCE_OPEN`) for `ERROR_RECOVERY` under the caller's wake lease before
    // entering `Unattached.SNK`.
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.events.lock().clear();
    h.tcpc.role_writes.lock().clear();
    let unattached_before = h.tcpc.unattached_count.load(Ordering::SeqCst);
    let (lease, observer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_port_type(PortType::Sink, Some(lease)).await }).unwrap();

    assert!(!h.tcpc.is_vbus_source_enabled());
    assert_eq!(*h.tcpc.events.lock(), vec!["detached:lease=true"]);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disconnect_count, 1);
    assert_eq!(h.tcpc.port_type(), PortType::Sink);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(*h.tcpc.role_writes.lock(), vec![RoleControl::FORCE_OPEN]);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");
    assert!(h.tcpc.is_busy());
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.unattached_count.load(Ordering::SeqCst), unattached_before);
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(ERROR_RECOVERY);
    assert!(is_lease_closed(&observer));
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert_eq!(*h.tcpc.role_writes.lock(), vec![RoleControl::FORCE_OPEN, RoleControl::STATIC_RD]);
    assert_eq!(h.tcpc.unattached_count.load(Ordering::SeqCst), unattached_before + 1);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(!h.tcpc.is_busy());

    // 2. Switching away during `AttachWait.SRC` cancels `tCCDebounce`, preserves residual VBUS
    // discharge across `ErrorRecovery`, and disarms discharge once `vSafe0V` arrives without
    // calling `on_vsafe0v` while still in `ErrorRecovery`.
    h.tcpc.set_cc(OPEN);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_port_type(PortType::Drp(TryRole::None), None).await }).unwrap();
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.events.lock().clear();

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_port_type(PortType::Sink, None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disconnect_count, 1);

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.events.lock().iter().any(|e| e.starts_with("vsafe0v:")));

    // 3. Updating `set_port_type` again mid-`ErrorRecovery` applies the latest `PortType` when
    // `ErrorRecovery` expires.
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_port_type(PortType::Drp(TryRole::None), None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.port_type(), PortType::Drp(TryRole::None));
    h.tcpc.set_cc(OPEN);
    h.advance_to_expiry(ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(h.tcpc.toggling.load(Ordering::SeqCst));

    // 4. `set_enabled(false)` mid-`ErrorRecovery` cancels the hold and stays `Disabled`.
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_port_type(PortType::Sink, None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert!(!h.advance(ERROR_RECOVERY * 2));
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);

    // 5. Failing `FORCE_OPEN` when entering `ErrorRecovery` records `disable_failure_count` and
    // marks `!is_role_control_synced()`, yet still holds `ErrorRecovery` and restores `Unattached`
    // once `ROLE_CONTROL` writes succeed again.
    h.tcpc.set_cc(OPEN);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_port_type(PortType::Drp(TryRole::None), None).await }).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_port_type(PortType::Sink, None).await }).is_err());
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert!(!h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), None);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.advance_to_expiry(ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    h.cancel_scope();
}
