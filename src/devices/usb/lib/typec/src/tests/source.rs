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
    assert_eq!(tcpc.role_writes(), vec![RoleControl::DRP_RD]);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.hw().toggle_count, 1);

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.source_writes(), vec![false, true]);
    assert_eq!(tcpc.hw().source_enabled_at_attach, Some(true));
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));

    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());

    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.source_writes(), vec![false, true, false]);
    assert_eq!(tcpc.hw().source_enabled_at_detach, Some(false));
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.hw().toggle_count, 2);
    // `Unattached` restores `DRP_RD`, `Attached.SRC` commits `Rp/Rp` with toggling off (TCPCI
    // Figure 4-24), and detach restores `DRP_RD`.
    assert_eq!(tcpc.role_writes(), vec![RoleControl::DRP_RD, RESOLVED_SRC, RoleControl::DRP_RD]);
}

/// Verifies that a Source attach whose VBUS enable or `on_partner_attached` fails cuts VBUS (even
/// when `write_vbus_source(true)` partially energized hardware before returning `Err`), marks the
/// source stuck if the recovery cut also fails, and holds the partner in `AttachWait.SRC`
/// (keeping `PortType::Drp`) until unplugged.
#[fuchsia::test(logging = false)]
async fn test_failed_source_attach_holds_partner_until_unplug() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    tcpc.clear_source_writes();

    // 1. VBUS enable fails without energizing hardware; the recovery cut writes `false` to ensure
    // local sourcing stays off.
    tcpc.hw().faults.source_enable = Fault::Always;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.source_writes(), vec![false]);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Attached { .. }), 0);
    tcpc.hw().faults.source_enable = Fault::Ok;

    // An unchanged sample does not retry the attach.
    tcpc.clear_source_writes();
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.source_writes().is_empty());

    // Unplugging resumes DRP toggling.
    let toggles = tcpc.hw().toggle_count;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.hw().toggle_count, toggles + 1);

    // 2. Partial enable failure that energized VBUS before returning `Err` cuts VBUS at once,
    // bleeds residual VBUS, and stops local sourcing; if the recovery cut also fails, the port
    // self-disables (`Disabled(SourceStuck)`) with `is_vbus_source_enabled() == true` until
    // cleared and re-enabled.
    tcpc.clear_source_writes();
    tcpc.on_write_vbus_source(|enable, hw| {
        if enable {
            hw.vbus.local_sourced = true;
            hw.vbus.residual_gap = true;
            Some(Err(anyhow::anyhow!("simulated VBUS source enable failure")))
        } else {
            None
        }
    });
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.source_writes(), vec![false]);
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.set_vsafe0v(true);
    settle_cc(&tcpc, OPEN).await;
    tcpc.hw().faults.source_disable = Fault::Always;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().source_stuck_count, 1);
    tcpc.clear_hooks();
    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_discharge_armed());
    tcpc.set_vsafe0v(true);
    tcpc.set_cc(OPEN);
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_discharge_armed());

    // 3. `on_partner_attached(Source)` fails after VBUS was enabled.
    tcpc.clear_source_writes();
    tcpc.hw().faults.attach = Fault::Always;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.source_writes(), vec![true, false]);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    tcpc.hw().faults.attach = Fault::Ok;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    // 4. VBUS enable fails without energizing and the recovery cut also fails (`Disabled`).
    tcpc.clear_source_writes();
    tcpc.hw().faults.source_enable = Fault::Always;
    tcpc.hw().faults.source_disable = Fault::Always;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().source_stuck_count, 2);
    tcpc.hw().faults.source_enable = Fault::Ok;
    tcpc.hw().faults.source_disable = Fault::Ok;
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
fn test_set_port_type_tears_down_source_sessions() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_cc_debounce(CC_DEB));

    // 1. Leaving DRP while attached as a Source forwards the caller's wake lease to
    // `on_partner_detached` and drops it on completion.
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    h.tcpc.clear_events();
    let (lease, observer) = zx::EventPair::create();
    h.set_port_type(PortType::Sink, Some(lease)).unwrap();
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.hw().source_enabled_at_detach, Some(false));
    assert_eq!(h.tcpc.source_writes(), vec![false, true, false]);
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Detached { lease: true }]);
    assert!(is_lease_closed(&observer));
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert_eq!(h.tcpc.telemetry().disconnect_count, 1);

    // 2. Leaving DRP during `AttachWait.SRC` cancels the attach without running detach callbacks.
    h.tcpc.set_cc(OPEN);
    h.set_port_type(PortType::Drp(TryRole::None), None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.set_port_type(PortType::Sink, None).unwrap();
    assert!(!h.advance(CC_DEB));
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert_eq!(h.tcpc.telemetry().disconnect_count, 1);
}

/// Verifies that `set_port_type` defers `ROLE_CONTROL` during a Sink session, applies
/// immediately in `Unattached` (skipping redundant writes), and maps `Unattached.SRC` to
/// `Unattached.SNK` when switching to `PortType::Sink`.
#[fuchsia::test(logging = false)]
fn test_set_port_type_defers_during_sink_and_applies_in_unattached() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const PD_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_cc_debounce(CC_DEB).with_pd_debounce(PD_DEB));
    h.set_port_type(PortType::Sink, None).unwrap();

    // 1. Entering DRP while attached as a Sink defers `ROLE_CONTROL` until VBUS-loss detach.
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    let writes_before = h.tcpc.role_writes().len();
    h.set_port_type(PortType::Drp(TryRole::None), None).unwrap();
    assert_eq!(h.tcpc.role_writes().len(), writes_before);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vbus_present(false);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    h.tcpc.set_vbus_present(true);

    // 2. In `Unattached` the change applies immediately; re-applying the same type is a no-op.
    h.set_port_type(PortType::Sink, None).unwrap();
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    let writes = h.tcpc.role_writes().len();
    h.set_port_type(PortType::Sink, None).unwrap();
    assert_eq!(h.tcpc.role_writes().len(), writes);

    // 3. A DRP in `Unattached.SRC` that becomes Sink-only reports `Unattached.SNK`.
    h.set_port_type(PortType::Drp(TryRole::None), None).unwrap();
    h.cc_alert(SNK_CC1, None).unwrap();
    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(PD_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSrc);
    h.set_port_type(PortType::Sink, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    h.set_port_type(PortType::Drp(TryRole::None), None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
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
    tcpc.hw().sink_mode = PowerRailMode::StuckEnabled;
    tcpc.set_cc(OPEN);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    tcpc.set_vsafe0v(true);

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.hold_reason().is_some());
    assert_eq!(tcpc.telemetry().source_attach_failure_count, 1);
    assert!(tcpc.source_writes().iter().all(|&enable| !enable));

    tcpc.hw().sink_mode = PowerRailMode::Normal;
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
    assert_eq!(tcpc.role_writes(), vec![RoleControl::STATIC_RD]);

    // Ignoring a partner returns to `Unattached.SNK` with `ROLE_CONTROL` unchanged, which TCPCI
    // §4.4.8 restarts with another `Look4Connection`.
    tcpc.set_cc(SRC_CC1);
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), None);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.source_writes(), vec![false]);
    assert_eq!(tcpc.hw().toggle_count, 2);

    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
}

/// Verifies that a still-asserted `Rp` across a Sink VBUS dip re-attaches via `Unattached` and
/// `Look4Connection`, whereas a Sink-to-Source role reversal hides `SRC.Rd` behind `SINK_CC1_RD`
/// until VBUS loss detaches, restores `DRP_RD` and DRP toggling, and re-samples `SRC.Rd` (R2.5
/// §4.5.2.2.5.2, TCPCI Table 4-22).
#[fuchsia::test(logging = false)]
fn test_sink_vbus_dip_and_role_reversal_toggle_behavior() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_cc_debounce(CC_DEB));
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    let toggles = h.tcpc.hw().toggle_count;

    // 1. VBUS dip with `Rp` still visible enters `Unattached`, toggles once, and re-enters
    // `AttachWait.SNK` on re-sample.
    h.tcpc.set_vbus_present(false);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.hw().toggle_count, toggles + 1);
    h.tcpc.set_vbus_present(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);

    // 2. Sink-to-Source role swap: while `SINK_CC1_RD` is presented, `SRC_CC1` reads `Open` until
    // VBUS loss detaches, restores `DRP_RD`, starts DRP toggling, and re-samples `SRC_CC1`.
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(SRC_CC1);
    let tcpc = Arc::clone(&h.tcpc);
    assert_eq!(h.run(async move { tcpc.driver().read_cc_status().await }).unwrap(), OPEN);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(h.tcpc.hw().toggle_count, toggles + 2);

    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.is_vbus_source_enabled());
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.driver().is_vbus_present().await }).unwrap());
    let tcpc = Arc::clone(&h.tcpc);
    assert!(!h.run(async move { tcpc.driver().is_vbus_safe0v().await }).unwrap());
}

/// Verifies that a persistent `ROLE_CONTROL` failure on detach clears `role_control_synced` and
/// counts `enable_failure_count` once per transition, holds off CC decode while `ROLE_CONTROL`
/// fails, and recovers automatically on `handle_vbus_change` without inflating
/// `enable_failure_count` on alert retries.
#[fuchsia::test(logging = false)]
async fn test_detach_role_write_failure_clears_role_synced_and_recovers_on_alerts() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    let inspect = |tcpc: &FakeTcpc| {
        let inspector = fuchsia_inspect::Inspector::default();
        tcpc.record_typec_inspect(inspector.root());
        inspector
    };

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    let unattached = tcpc.hw().unattached_count;
    tcpc.hw().faults.role_write = Fault::Always;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.hw().unattached_count, unattached);
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(!tcpc.hw().toggling);
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);
    assert_data_tree!(inspect(&tcpc), root: contains {
        role_control_synced: false,
        enable_failure_count: 1u64,
    });

    // While `role_write` still fails, alert resync inside `handle_cc_status` fails before CC
    // decode without inflating `enable_failure_count` or leaving `Unattached.SNK`.
    tcpc.set_cc(SRC_CC1);
    assert!(tcpc.handle_cc_status(None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    // Once hardware writes recover, `handle_vbus_change` resyncs `DRP_RD` + `Look4Connection` so
    // `on_unattached` runs, a Source partner (`SNK_CC1`) is detected, and `role_control_synced`
    // becomes `true`.
    tcpc.clear_role_writes();
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.hw().unattached_count, unattached + 1);
    assert_eq!(tcpc.role_writes(), vec![RoleControl::DRP_RD, SINK_CC1_RD]);
    assert_eq!(tcpc.role_control(), Some(SINK_CC1_RD));
    assert!(tcpc.is_role_control_synced());
    assert_data_tree!(inspect(&tcpc), root: contains {
        role_control_synced: true,
    });
}

/// Verifies that a failed `Look4Connection` on detach clears `role_control_synced`, does not inflate
/// `enable_failure_count` during alert retries, and resumes toggling automatically on
/// `handle_cc_status`.
#[fuchsia::test(logging = false)]
async fn test_look_for_connection_failure_on_detach_clears_role_synced_and_recovers_on_alerts() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.hw().faults.look_for_connection = Fault::Always;
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.hw().toggling);
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    assert!(tcpc.handle_cc_status(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    tcpc.hw().faults.look_for_connection = Fault::Ok;
    let toggles = tcpc.hw().toggle_count;
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert!(tcpc.hw().toggling);
    assert_eq!(tcpc.hw().toggle_count, toggles + 1);
}

/// Verifies that calling `set_enabled(true)` resyncs `role_control_synced` and restores toggling
/// after a failed `Unattached` `ROLE_CONTROL` write on detach.
#[fuchsia::test(logging = false)]
async fn test_set_enabled_true_recovers_unsynced_role() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.hw().faults.role_write = Fault::Always;
    settle_cc(&tcpc, OPEN).await;
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    tcpc.hw().faults.role_write = Fault::Ok;
    let toggles_before_retry = tcpc.hw().toggle_count;
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(tcpc.hw().toggling);
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().toggle_count, toggles_before_retry + 1);

    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
}

/// Verifies that `set_port_type` returns `Err` when its `ROLE_CONTROL` write or `Look4Connection`
/// command fails, keeping the requested `port_type()` with `!is_role_control_synced()` (skipping
/// `on_unattached()` on `Err`) so repeating the same `set_port_type` or alerts retry cleanly.
#[fuchsia::test(logging = false)]
async fn test_set_port_type_propagates_hardware_errors() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    // Enter `Unattached.SRC` (`DRP_RP`) via an `AttachWait.SNK` exit without VBUS so a failed
    // `set_port_type(PortType::Sink)` keeps `PortType::Sink` with `!is_role_control_synced()` and
    // skips `on_unattached`.
    tcpc.set_vbus_present(false);
    settle_cc(&tcpc, SNK_CC1).await;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSrc);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RP));
    let unattached_before = tcpc.hw().unattached_count;

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Sink);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RP));
    assert_eq!(tcpc.hw().unattached_count, unattached_before);
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);
    tcpc.hw().faults.role_write = Fault::Ok;

    tcpc.hw().faults.look_for_connection = Fault::Always;
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().unattached_count, unattached_before + 1);
    assert_eq!(tcpc.telemetry().enable_failure_count, 2);
    tcpc.hw().faults.look_for_connection = Fault::Ok;

    // Retrying `set_port_type` with the same `PortType::Sink` re-issues `Look4Connection` instead
    // of short-circuiting and invokes `on_unattached`.
    let toggles_before_same = tcpc.hw().toggle_count;
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().toggle_count, toggles_before_same + 1);
    assert_eq!(tcpc.hw().unattached_count, unattached_before + 2);

    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));

    // When a reset left `role_control_synced == false` while `port_type` is already `Drp`,
    // `set_port_type(PortType::Drp)` still rewrites `DRP_RD` and restarts toggling.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    tcpc.hw().faults.role_write = Fault::Ok;
    let writes_before = tcpc.role_writes().len();
    let toggles_before = tcpc.hw().toggle_count;
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    assert_eq!(tcpc.role_writes().len(), writes_before + 1);
    assert_eq!(tcpc.hw().toggle_count, toggles_before + 1);
}

/// Verifies that `set_port_type` re-samples `CC_STATUS` after switching in `Unattached` (so an
/// already-present Sink attaches without another CC alert) and counts failed `ROLE_CONTROL` or
/// `Look4Connection` writes in `enable_failure_count` with `role_control_synced` cleared.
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

    // Leaving `Drp` while attached as Source counts a failed `ROLE_CONTROL` write and clears
    // `role_control_synced`; repeating `set_port_type(Sink)` recovers once writes succeed.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Sink);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.set_cc(OPEN);
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));

    // Persistent `ROLE_CONTROL` or `Look4Connection` failures keep the requested `port_type()`,
    // clear `role_control_synced`, and increment `enable_failure_count`.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 2);
    tcpc.hw().faults.role_write = Fault::Ok;

    tcpc.hw().faults.look_for_connection = Fault::Always;
    assert!(tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Drp(TryRole::None));
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 3);

    tcpc.hw().faults.look_for_connection = Fault::Ok;
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
}

/// Verifies that switching from `PortType::Drp` to `PortType::Sink` while `AttachWait.SNK` is
/// debouncing `tPDDebounce` exits to `Unattached.SNK` with `STATIC_RD` rather than
/// `Unattached.SRC`.
#[fuchsia::test]
fn test_set_port_type_sink_during_attach_wait_snk_exits_to_unattached_snk() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const PD_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| p.with_cc_debounce(CC_DEB).with_pd_debounce(PD_DEB));

    h.tcpc.set_vbus_present(false);
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);

    h.cc_alert(OPEN, None).unwrap();
    h.set_port_type(PortType::Sink, None).unwrap();
    assert_eq!(h.tcpc.port_type(), PortType::Sink);

    h.advance_to_expiry(PD_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
}

/// Verifies that a `PortType::Drp` port rejects the default
/// [`PortController::write_role_control`] during `sync_initial_state`, clearing `role_control_synced`
/// and incrementing `enable_failure_count`.
#[fuchsia::test(logging = false)]
async fn test_minimal_drp_default_write_role_control_clears_role_synced() {
    let scope = fasync::Scope::new();
    let (minimal_drp, _, _) = MinimalTcpc::spawn(
        &scope,
        FakeTcpc::default_config()
            .with_port_type(PortType::Drp(TryRole::None))
            .with_sink_debug_accessory_mode(false),
        OPEN,
        true,
    );
    assert!(minimal_drp.sync_initial_state(None).await.is_err());
    assert!(!minimal_drp.status().role_control_synced);
    assert_eq!(minimal_drp.test_state().telemetry.enable_failure_count, 1);
}

/// Verifies that the default [`PortController::write_vbus_source`] holds Source attach in
/// `AttachWait.SRC` and increments `source_attach_failure_count`.
#[fuchsia::test(logging = false)]
async fn test_default_write_vbus_source_holds_source_attach() {
    struct DrpNoSourceTcpc {
        cc: Arc<Mutex<CcStatus>>,
    }

    impl PortController for DrpNoSourceTcpc {
        async fn read_cc_status(&mut self) -> Result<CcStatus> {
            Ok(*self.cc.lock())
        }
        async fn is_vbus_safe0v(&mut self) -> Result<bool> {
            Ok(true)
        }
        async fn is_vbus_present(&mut self) -> Result<bool> {
            Ok(false)
        }
        async fn write_role_control(&mut self, _role: RoleControl) -> Result<()> {
            Ok(())
        }
    }

    impl Typec for DrpNoSourceTcpc {}

    let scope = fasync::Scope::new();
    let cc = Arc::new(Mutex::new(OPEN));
    let tcpc = spawn_test_port(
        &scope.to_handle(),
        FakeTcpc::default_config()
            .with_port_type(PortType::Drp(TryRole::None))
            .with_sink_debug_accessory_mode(false),
        DrpNoSourceTcpc { cc: Arc::clone(&cc) },
    );
    tcpc.sync_initial_state(None).await.unwrap();
    assert!(tcpc.status().role_control_synced);

    *cc.lock() = SRC_CC1;
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;

    assert_eq!(tcpc.status().state, TypecState::AttachWaitSrc);
    assert!(!tcpc.status().vbus_source_enabled);
    assert!(tcpc.test_state().hold_reason.is_some());
    assert_eq!(tcpc.test_state().telemetry.source_attach_failure_count, 1);
}

/// Verifies that `Unattached.SRC` (entered when a DRP leaves `AttachWait.SNK` on `SNK.Open`)
/// presents `DRP_RP` with toggling active and attaches both a Sink (`SRC_CC1 -> Attached.SRC`)
/// and a Source (`SNK_CC1 -> Attached.SNK`) partner.
#[fuchsia::test]
fn test_unattached_src_attaches_sink_and_source_partners() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const PD_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const SRC_DISC: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEB).with_pd_debounce(PD_DEB).with_src_disconnect(SRC_DISC)
    });

    // Leave `AttachWait.SNK` on `SNK.Open` after `tPDDebounce` to enter `Unattached.SRC`.
    h.cc_alert(SNK_CC1, None).unwrap();
    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(PD_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSrc);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RP));
    assert!(h.tcpc.hw().toggling);

    // Attach a Sink partner from `Unattached.SRC`, then unplug back to `Unattached.SNK`.
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(h.tcpc.is_vbus_source_enabled());

    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(SRC_DISC);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));

    // Re-enter `Unattached.SRC` and attach a Source partner.
    h.cc_alert(SNK_CC1, None).unwrap();
    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(PD_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSrc);

    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(SINK_CC1_RD));
}

/// Verifies that `sync_initial_state` writes `write_vbus_source(false)` before sampling VBUS, and
/// marks `is_vbus_source_enabled()` when that initial cut fails so stuck-source guards engage.
#[fuchsia::test(logging = false)]
async fn test_sync_initial_state_cuts_bootloader_vbus_source() {
    let scope = fasync::Scope::new();

    // 1. Bootloader left local VBUS sourced with no partner VBUS present: `sync_initial_state`
    // turns sourcing off before checking `is_vbus_present()`, entering `AttachWait.SNK`.
    let boot_sourced = FakeTcpc::new(&scope, SNK_CC1);
    boot_sourced.hw().vbus.local_sourced = true;
    boot_sourced.set_vbus_present(false);
    boot_sourced.sync_initial_state(None).await.unwrap();
    boot_sourced.wait_for_debounce().await;
    assert!(!boot_sourced.is_vbus_source_enabled());
    assert_eq!(boot_sourced.source_writes(), vec![false]);
    assert_eq!(boot_sourced.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(boot_sourced.hold_reason(), None);
    assert_ne!(boot_sourced.hw().hw_sink, Some(true));

    // 2. If cutting bootloader VBUS fails during `sync_initial_state`, the call returns `Err`,
    // records `is_vbus_source_enabled() == true`, and self-disables (`Disabled(SourceStuck)`)
    // without opening the sink path, then clears cleanly on `set_enabled(false)`.
    let boot_stuck = FakeTcpc::new(&scope, SNK_CC1);
    boot_stuck.hw().vbus.local_sourced = true;
    boot_stuck.set_vbus_present(false);
    boot_stuck.hw().faults.source_disable = Fault::Always;
    assert!(boot_stuck.sync_initial_state(None).await.is_err());
    boot_stuck.wait_for_debounce().await;
    assert!(boot_stuck.is_vbus_source_enabled());
    assert_eq!(boot_stuck.typec_state(), TypecState::Disabled);
    assert_eq!(boot_stuck.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(boot_stuck.telemetry().source_stuck_count, 1);
    assert_ne!(boot_stuck.hw().hw_sink, Some(true));

    boot_stuck.hw().faults.source_disable = Fault::Ok;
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

    tcpc.hw().faults.role_write = Fault::Always;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.source_writes(), vec![false]);
    assert_eq!(tcpc.telemetry().source_attach_failure_count, 1);

    tcpc.hw().faults.role_write = Fault::Ok;
    settle_cc(&tcpc, OPEN).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(tcpc.is_vbus_source_enabled());
}

/// Verifies that a DRP Sink attach whose `ROLE_CONTROL` commit (`DRP = 0`) fails still
/// attaches and increments `sink_role_commit_failure_count` (and exports it in Inspect) without
/// retrying on subsequent settled CC alerts.
#[fuchsia::test(logging = false)]
async fn test_sink_role_commit_failure_counts_and_still_attaches() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    tcpc.hw().faults.role_write = Fault::Always;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.telemetry().sink_role_commit_failure_count, 1);
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        sink_role_commit_failure_count: 1u64,
    });
}

/// Verifies that normal `AttachWait.SRC` leaves `DRP_RD` untouched and exits promptly on
/// `Looking4Connection == 1`, while committing `RESOLVED_SRC` (`Apply_Rp`) on `Attached.SRC`
/// debounces any transient `Looking4Connection == 1` alert for `APPLY_RC_SETTLE_FLOOR` before
/// either cancelling on a settled Sink sample or detaching if `Looking4Connection == 1` persists.
#[fuchsia::test(logging = false)]
fn test_attach_wait_and_attached_src_handle_apply_rc_looking4connection_window() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const HALF_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(50);

    // Note: `pending_apply_rc` lives inside the hook closures and is not reset on `on_port_reset`
    // (not exercised in this test).
    fn install_apply_rc_quirk(tcpc: &FakeTcpc) -> Arc<AtomicUsize> {
        let apply_rc_reads = Arc::new(AtomicUsize::new(0));
        let pending_apply_rc = Arc::new(AtomicUsize::new(0));
        let writes_pending = Arc::clone(&pending_apply_rc);
        let configured = Arc::clone(&apply_rc_reads);
        tcpc.on_write_role_control(move |role, _hw| {
            let count = if !role.drp
                && role.cc1 == role.cc2
                && matches!(role.cc1, CcTermination::Rp | CcTermination::Rd)
            {
                configured.load(Ordering::SeqCst)
            } else {
                0
            };
            writes_pending.store(count, Ordering::SeqCst);
            None
        });
        let reads_pending = Arc::clone(&pending_apply_rc);
        tcpc.on_read_cc_status(move |_hw| {
            reads_pending
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .ok()
                .map(|_| Ok(CcStatus::LOOKING4CONNECTION))
        });
        apply_rc_reads
    }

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
    assert!(h.tcpc.hw().toggling);

    // 2a. Committing `RESOLVED_SRC` inside `attach_partner(Source)` debounces a transient `Apply_Rp`
    // `Looking4Connection == 1` alert in `Attached.SRC` for `APPLY_RC_SETTLE_FLOOR` even when
    // `tSRCDisconnect == 0`, and stays attached once `SRC_CC1` settles.
    let disconnects = h.tcpc.telemetry().disconnect_count;
    let apply_rc_reads = install_apply_rc_quirk(&h.tcpc);
    apply_rc_reads.store(1, Ordering::SeqCst);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(h.tcpc.is_vbus_source_enabled());

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.pending_timer(), "disconnect");
    assert!(h.tcpc.is_vbus_source_enabled());
    h.advance_to_expiry(crate::port::APPLY_RC_SETTLE_FLOOR);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.telemetry().disconnect_count, disconnects);

    h.cc_alert(OPEN, None).unwrap();
    h.advance(zx::BootDuration::ZERO);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    // 2b. If the Sink unplugs during that `Apply_Rp` window so `Looking4Connection == 1` persists
    // past `APPLY_RC_SETTLE_FLOOR`, `Attached.SRC` detaches cleanly instead of stalling.
    apply_rc_reads.store(2, Ordering::SeqCst);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.pending_timer(), "disconnect");
    assert!(h.tcpc.is_vbus_source_enabled());
    h.advance_to_expiry(crate::port::APPLY_RC_SETTLE_FLOOR);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.hw().toggling);
    assert_eq!(h.tcpc.telemetry().disconnect_count, disconnects + 2);
    h.cancel_scope();
}

/// Verifies that when `!role_control_synced` after a `Look4Connection` failure, a CC alert
/// seeing an already-present partner skips `Look4Connection` and attaches cleanly, while an `OPEN`
/// alert retries `Look4Connection` once.
#[fuchsia::test(logging = false)]
async fn test_unsynced_role_skips_look_for_connection_when_partner_present_on_cc_alert() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.hw().faults.look_for_connection = Fault::Always;
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(!tcpc.is_role_control_synced());

    // Clear the fault while a Source partner (`SNK_CC1`) is already present: the next CC alert
    // reads `SNK_CC1` without calling `Look4Connection` first, enters `AttachWait.SNK`, restores
    // `role_control_synced`, and attaches to `Attached.SNK`.
    tcpc.hw().faults.look_for_connection = Fault::Ok;
    tcpc.set_vbus_present(true);
    let toggles = tcpc.hw().toggle_count;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().toggle_count, toggles);

    // Repeating with `OPEN` retries `Look4Connection`.
    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.hw().faults.look_for_connection = Fault::Always;
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(!tcpc.is_role_control_synced());
    tcpc.hw().faults.look_for_connection = Fault::Ok;
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().toggle_count, toggles + 1);
}

/// Verifies that a `Look4Connection` failure during `sync_initial_state` clears
/// `role_control_synced` and recovers cleanly on a subsequent CC alert or a second
/// `sync_initial_state` call without double-notifying `on_unattached`.
#[fuchsia::test(logging = false)]
async fn test_initial_sync_look_for_connection_failure_clears_role_synced_and_recovers() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);
    tcpc.hw().faults.look_for_connection = Fault::Always;
    assert!(tcpc.sync_initial_state(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    tcpc.hw().faults.look_for_connection = Fault::Ok;
    let unattached_before = tcpc.hw().unattached_count;
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert!(tcpc.hw().toggling);
    assert_eq!(tcpc.hw().unattached_count, unattached_before);
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    // A second `sync_initial_state` also recovers cleanly from `!role_control_synced`.
    let scope2 = fasync::Scope::new();
    let tcpc2 = FakeTcpc::new(&scope2, OPEN);
    tcpc2.hw().faults.look_for_connection = Fault::Always;
    assert!(tcpc2.sync_initial_state(None).await.is_err());
    assert!(!tcpc2.is_role_control_synced());
    tcpc2.hw().faults.look_for_connection = Fault::Ok;
    let unattached2 = tcpc2.hw().unattached_count;
    tcpc2.sync_initial_state(None).await.unwrap();
    assert!(tcpc2.is_role_control_synced());
    assert!(tcpc2.hw().toggling);
    assert_eq!(tcpc2.hw().unattached_count, unattached2);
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

/// Verifies that the `reconcile_hw` write order on `AttachWait.SRC` and `Attached.SRC`.
#[fuchsia::test]
fn test_source_attach_wait_and_attach_hw_write_order() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(100);
    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_cc_debounce(CC_DEB));
    h.sync(None).unwrap();

    h.tcpc.set_vsafe0v(false);
    h.test_mutate(|s| s.runner.hw.vbus_sink = PowerPathState::Unknown);
    h.tcpc.clear_hw_writes();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.hw_writes(), vec![HwWrite::Sink(false), HwWrite::Discharge(true)]);

    h.test_mutate(|s| s.runner.hw.vbus_sink = PowerPathState::Unknown);
    h.tcpc.clear_hw_writes();
    h.tcpc.set_vsafe0v(true);
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(
        h.tcpc.hw_writes(),
        vec![
            HwWrite::Role(RESOLVED_SRC),
            HwWrite::Sink(false),
            HwWrite::Discharge(false),
            HwWrite::ConfigureAttached(PowerRole::Source, Orientation::Normal),
            HwWrite::Source(true),
        ]
    );
    h.cancel_scope();
}

/// Verifies that a stuck VBUS source self-disables (`Disabled(SourceStuck)`) with
/// `FORCE_OPEN` and never opens the sink path (even across `SNK_CC1` alerts or while lingering
/// local ~5 V remains after the cut), attaching a Source partner once `vSafe0V` clears, partner
/// VBUS arrives, and `set_enabled(true)` succeeds.
#[fuchsia::test(logging = false)]
async fn test_stuck_vbus_source_self_disables_and_blocks_sink_path() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    tcpc.on_write_vbus_source(|enable, hw| {
        if !enable && hw.vbus.local_sourced {
            hw.vbus.lingering_local_vbus = true;
        }
        None
    });

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.hw().faults.source_disable = Fault::Always;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().source_stuck_count, 1);

    // Source partner CC alerts while stuck disabled keep the port `Disabled` and never open sink.
    tcpc.clear_sink_writes();
    tcpc.clear_events();
    tcpc.set_vbus_present(false);
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.sink_writes().contains(&true));
    assert_ne!(tcpc.hw().hw_sink, Some(true));
    assert_eq!(tcpc.telemetry().sink_attach_failure_count, 0);

    // Clearing the stuck supply via `handle_vbus_change` while lingering local ~5 V remains cuts
    // VBUS and arms residual discharge without leaving `Disabled`.
    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.current_vbus_level(), VbusLevel::Present);
    assert_ne!(tcpc.hw().hw_sink, Some(true));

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
    assert_eq!(tcpc.hw().hw_sink, Some(true));
}

/// Verifies that a stuck VBUS source in `Disabled(SourceStuck)` is automatically retried on
/// both VBUS alerts (arming residual discharge until `vSafe0V`) and CC alerts.
#[fuchsia::test(logging = false)]
async fn test_stuck_vbus_source_retried_on_vbus_and_cc_alerts() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    // 1. `handle_vbus_change` retries the cut while `Disabled`, arms residual discharge, and
    // disarms once `vSafe0V` arrives.
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());

    tcpc.hw().faults.source_disable = Fault::Ok;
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
    tcpc.hw().faults.source_disable = Fault::Always;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that a stuck VBUS source on `set_port_type(PortType::Sink)` or `set_enabled(false)`
/// self-disables (`Disabled(SourceStuck)`), refuses `set_enabled(true)` while sourcing remains
/// stuck, and retries on `set_enabled(false)` before re-enabling with the requested `port_type`.
#[fuchsia::test(logging = false)]
async fn test_stuck_vbus_source_on_set_port_type_and_enable() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    // 1. `set_port_type(PortType::Sink)` during `Attached.SRC` self-disables when stopping VBUS
    // sourcing fails, keeping `PortType::Sink` and `is_vbus_source_enabled() == true`.
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.clear_events();
    tcpc.hw().faults.source_disable = Fault::Always;
    assert!(tcpc.set_port_type(PortType::Sink, None).await.is_err());
    assert_eq!(tcpc.port_type(), PortType::Sink);
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().source_stuck_count, 1);
    tcpc.assert_has_event(source_stuck(true, true, false));

    // `set_enabled(false)` while already `Disabled` and still stuck returns `Err`.
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());

    // `set_enabled(true)` refuses to re-enable while sourcing remains stuck and skips
    // `on_port_enabling`.
    tcpc.clear_events();
    let enable_failures_before = tcpc.telemetry().enable_failure_count;
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().enable_failure_count, enable_failures_before + 1);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 0);

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));

    // 2. `set_enabled(false)` also returns `Err` when stuck (with `detached_partner: true`) and
    // retries on repeated `set_enabled(false)`.
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.clear_events();
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.set_cc(OPEN);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().source_stuck_count, 2);
    tcpc.assert_has_event(source_stuck(true, true, false));

    tcpc.clear_events();
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().enable_failure_count, enable_failures_before + 2);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 0);

    tcpc.hw().faults.source_disable = Fault::Ok;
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
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.clear_events();
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    tcpc.assert_has_event(source_stuck(true, true, false));

    let reset_stuck = FakeTcpc::new(&scope, OPEN);
    reset_stuck.hw().vbus.local_sourced = true;
    reset_stuck.hw().faults.source_disable = Fault::Always;
    assert!(reset_stuck.handle_cc_status(None).await.is_err());
    assert_eq!(reset_stuck.typec_state(), TypecState::Disabled);
    reset_stuck.assert_has_event(source_stuck(false, true, false));
}

/// Verifies that when self-disabling on a stuck VBUS source (`Disabled(SourceStuck)`) fails to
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
    h.tcpc.hw().faults.source_disable = Fault::Always;
    h.tcpc.hw().faults.role_write = Fault::Always;
    h.tcpc.set_cc(OPEN);
    assert!(h.set_enabled(false, None).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_source_enabled());
    assert!(!h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), None);

    h.advance(STALE_ELAPSED);
    h.tcpc.hw().faults.source_disable = Fault::Ok;
    h.tcpc.hw().faults.role_write = Fault::Ok;
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));

    let mut enable = h.start_enable(None);
    h.advance(ERROR_RECOVERY - ONE_MS);
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(h.tcpc.is_disabled());

    h.finish_enable_at(&mut enable, ONE_MS);
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    h.cancel_scope();
}

/// Verifies that a first runtime `handle_cc_status` or `handle_vbus_change` alert (without prior
/// `sync_initial_state`) cuts an `Unknown` bootloader VBUS source, and self-disables with
/// `SourceStuck` before opening the sink path if the cut fails.
#[fuchsia::test(logging = false)]
async fn test_first_runtime_alert_cuts_unknown_boot_vbus_source() {
    let scope = fasync::Scope::new();

    // 1. First runtime `handle_cc_status` cuts unknown VBUS source before attaching a Sink.
    let cc_cut = FakeTcpc::new(&scope, SNK_CC1);
    cc_cut.hw().vbus.local_sourced = true;
    cc_cut.set_vbus_present(false);
    cc_cut.handle_cc_status(None).await.unwrap();
    cc_cut.wait_for_debounce().await;
    assert!(!cc_cut.is_vbus_source_enabled());
    assert_eq!(cc_cut.source_writes(), vec![false]);
    assert_eq!(cc_cut.typec_state(), TypecState::AttachWaitSnk);
    assert_ne!(cc_cut.hw().hw_sink, Some(true));

    // 2. Failing the cut on a first `handle_cc_status` self-disables without opening the sink path.
    let cc_stuck = FakeTcpc::new(&scope, SNK_CC1);
    cc_stuck.hw().vbus.local_sourced = true;
    cc_stuck.hw().faults.source_disable = Fault::Always;
    assert!(cc_stuck.handle_cc_status(None).await.is_err());
    assert!(cc_stuck.is_vbus_source_enabled());
    assert_eq!(cc_stuck.typec_state(), TypecState::Disabled);
    assert_eq!(cc_stuck.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(cc_stuck.telemetry().source_stuck_count, 1);
    assert_ne!(cc_stuck.hw().hw_sink, Some(true));

    // 3. First runtime `handle_vbus_change` cuts unknown VBUS source, and self-disables if stuck.
    let vbus_cut = FakeTcpc::new(&scope, OPEN);
    vbus_cut.hw().vbus.local_sourced = true;
    vbus_cut.handle_vbus_change(None).await.unwrap();
    assert!(!vbus_cut.is_vbus_source_enabled());
    assert_eq!(vbus_cut.source_writes(), vec![false]);
    assert_eq!(vbus_cut.typec_state(), TypecState::UnattachedSnk);

    let vbus_stuck = FakeTcpc::new(&scope, SNK_CC1);
    vbus_stuck.hw().vbus.local_sourced = true;
    vbus_stuck.hw().faults.source_disable = Fault::Always;
    assert!(vbus_stuck.handle_vbus_change(None).await.is_err());
    assert!(vbus_stuck.is_vbus_source_enabled());
    assert_eq!(vbus_stuck.typec_state(), TypecState::Disabled);
    assert_eq!(vbus_stuck.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(vbus_stuck.telemetry().source_stuck_count, 1);
    assert_ne!(vbus_stuck.hw().hw_sink, Some(true));
}

/// Verifies that `recover_from_reset` does not self-disable when `vbus_source` was already
/// confirmed `Off` before the reset even if the post-reset `write_vbus_source(false)` fails,
/// whereas it still self-disables (`SourceStuck`) when sourcing was enabled or `Unknown`.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_preserves_confirmed_off_source_state() {
    let scope = fasync::Scope::new();

    // 1. Confirmed `Off` before reset: post-reset cut failure preserves `Off` and keeps Sink
    // operation working.
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_disabled());
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.telemetry().source_stuck_count, 0);

    // 2. Actively sourcing before reset: post-reset cut failure self-disables with
    // `SourceStuck`.
    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_cc(OPEN);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.hw().faults.source_disable = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().source_stuck_count, 1);

    // 3. `Unknown` before reset: post-reset cut failure also self-disables with `SourceStuck`.
    let unknown = FakeTcpc::new(&scope, OPEN);
    unknown.hw().faults.source_disable = Fault::Always;
    assert!(unknown.recover_from_reset(None).await.is_err());
    assert_eq!(unknown.typec_state(), TypecState::Disabled);
    assert!(unknown.is_vbus_source_enabled());
    assert_eq!(unknown.telemetry().source_stuck_count, 1);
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

    h.tcpc.clear_events();
    h.tcpc.clear_role_writes();
    let unattached_before = h.tcpc.hw().unattached_count;
    let (lease, observer) = zx::EventPair::create();
    h.set_port_type(PortType::Sink, Some(lease)).unwrap();

    assert!(!h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Detached { lease: true }]);
    assert_eq!(h.tcpc.telemetry().disconnect_count, 1);
    assert_eq!(h.tcpc.port_type(), PortType::Sink);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(h.tcpc.role_writes(), vec![RoleControl::FORCE_OPEN]);
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(h.tcpc.is_busy());
    assert_eq!(h.tcpc.hw().unattached_count, unattached_before);
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(ERROR_RECOVERY);
    assert!(is_lease_closed(&observer));
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert_eq!(h.tcpc.role_writes(), vec![RoleControl::FORCE_OPEN, RoleControl::STATIC_RD]);
    assert_eq!(h.tcpc.hw().unattached_count, unattached_before + 1);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(!h.tcpc.is_busy());

    // 2. Switching away during `AttachWait.SRC` cancels `tCCDebounce`, preserves residual VBUS
    // discharge across `ErrorRecovery`, and disarms discharge once `vSafe0V` arrives without
    // calling `on_vsafe0v` while still in `ErrorRecovery`.
    h.tcpc.set_cc(OPEN);
    h.set_port_type(PortType::Drp(TryRole::None), None).unwrap();
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.clear_events();

    h.set_port_type(PortType::Sink, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.telemetry().disconnect_count, 1);

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Vsafe0v { .. }), 0);

    // 3. Updating `set_port_type` again mid-`ErrorRecovery` retains the caller's wake lease and
    // applies the latest `PortType` when `ErrorRecovery` expires.
    let (lease2, observer2) = zx::EventPair::create();
    h.set_port_type(PortType::Drp(TryRole::None), Some(lease2)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.port_type(), PortType::Drp(TryRole::None));
    assert!(!is_lease_closed(&observer2));
    h.tcpc.set_cc(OPEN);
    h.advance_to_expiry(ERROR_RECOVERY);
    assert!(is_lease_closed(&observer2));
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(h.tcpc.hw().toggling);

    // 4. `set_enabled(false)` mid-`ErrorRecovery` cancels the hold and stays `Disabled`.
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    h.set_port_type(PortType::Sink, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);

    h.set_enabled(false, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert!(!h.advance(ERROR_RECOVERY * 2));
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);

    // 5. Failing `FORCE_OPEN` when entering `ErrorRecovery` records `disable_failure_count` and
    // marks `!is_role_control_synced()`, yet still holds `ErrorRecovery` and restores `Unattached`
    // once `ROLE_CONTROL` writes succeed again.
    h.tcpc.set_cc(OPEN);
    h.set_enabled(true, None).unwrap();
    h.set_port_type(PortType::Drp(TryRole::None), None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.hw().faults.role_write = Fault::Always;
    assert!(h.set_port_type(PortType::Sink, None).is_err());
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert!(!h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), None);
    assert_eq!(h.tcpc.telemetry().disable_failure_count, 1);

    h.tcpc.hw().faults.role_write = Fault::Ok;
    h.advance_to_expiry(ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    h.cancel_scope();
}

/// Verifies that on `PortType::Sink` (where cached `ROLE_CONTROL` remains `STATIC_RD`), a
/// transient `clear_attached` failure on VBUS-loss detach defers `on_unattached` until the next
/// alert resync, while a `Look4Connection`-only failure delivers `on_unattached` once without
/// double-notifying on alert resync.
#[fuchsia::test(logging = false)]
fn test_sink_clear_attached_failure_resyncs_on_unattached_without_double_notify() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(100);
    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_port_type(PortType::Sink).with_cc_debounce(CC_DEB)
    });
    h.sync(None).unwrap();

    // 1. Attach as a Sink, then fail `clear_attached` once during VBUS-loss detach.
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));

    let unattached_before = h.tcpc.hw().unattached_count;
    h.tcpc.hw().faults.clear_attached = Fault::Once;
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(OPEN);
    h.vbus_alert(None).unwrap();

    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert_eq!(h.tcpc.hw().unattached_count, unattached_before);

    // Alert resync succeeds and delivers the deferred `on_unattached` exactly once.
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.hw().unattached_count, unattached_before + 1);

    // 2. Re-attach as a Sink, then fail only `Look4Connection` on detach: `on_unattached` ran
    // before `Look4Connection`, so alert resync must not double-notify.
    h.tcpc.set_vbus_present(true);
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);

    let unattached_before_look = h.tcpc.hw().unattached_count;
    h.tcpc.hw().faults.look_for_connection = Fault::Once;
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(OPEN);
    h.vbus_alert(None).unwrap();

    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.hw().unattached_count, unattached_before_look + 1);

    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_role_control_synced());
    assert_eq!(h.tcpc.hw().unattached_count, unattached_before_look + 1);
    h.cancel_scope();
}
