// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Inspect diagnostic, port configuration, and `ROLE_CONTROL` refresh tests.

use super::*;

/// Verifies that Inspect records the `Rp` level the attached Source advertises only while attached
/// as a Sink (including `DebugAccessory.SNK`).
#[fuchsia::test]
async fn test_inspect_sink_rp_level() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);

    tcpc.set_cc(SNK_CC1_1A5);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.sink_rp_level(), Some(RpValue::Rp1_5A));
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "Attached.SNK",
        attach_count: 1u64,
        source_attach_count: 0u64,
        sink_rp_level: "1.5A",
        orientation: "normal",
    });

    tcpc.set_cc(SNK_DBG);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    tcpc.set_vbus_present(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.sink_rp_level(), Some(RpValue::Rp3_0A));
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "DebugAccessory.SNK",
        attach_count: 2u64,
        source_attach_count: 0u64,
        sink_rp_level: "3.0A",
        orientation: "normal",
    });

    tcpc.set_cc(SRC_CC1);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.sink_rp_level(), None);
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        is_connected: true,
        typec_state: "Attached.SRC",
        attach_count: 3u64,
        source_attach_count: 1u64,
        disconnect_count: 2u64,
        orientation: "normal",
        vbus_source_enabled: true,
        role_control: "Rp/Rp",
    });
    // `contains` tolerates other keys, so check separately that a Source session records no `Rp`.
    assert_no_inspect_property(tcpc.as_ref(), "sink_rp_level").await;
}

/// Verifies that Inspect reports a Sink session's open sink path, its committed `Rp` level, a
/// pending `tRpValueChange` debounce, and the reported `Rp` change.
#[fuchsia::test]
fn test_inspect_sink_session() {
    const RP_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(CcStatus::default(), |p| p.with_rp_value_change(RP_DEB));
    h.cc_alert(CcStatus::new(CcPinState::SnkDefault, CcPinState::Open), None).unwrap();

    h.cc_alert(SNK_CC1_3A0, None).unwrap();
    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            typec_state: "Attached.SNK",
            sink_rp_level: "Default",
            vbus_sink_enabled: true,
            pending_timer: "rp_value_change",
            rp_change_count: 0u64,
        });
    });

    h.advance_to_expiry(RP_DEB);
    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            sink_rp_level: "3.0A",
            pending_timer: "none",
            rp_change_count: 1u64,
        });
    });
}

/// Verifies that Inspect exports `port_type: "sink"`, `pending_timer` `"cc_attach"` and
/// `"disconnect"`, and `role_control: "open"`, and that a non-duplicable wake lease does not abort
/// command execution.
#[fuchsia::test(logging = false)]
fn test_inspect_pending_timers_port_types_and_non_duplicable_lease() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const SRC_DISC: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| p);
    h.set_port_type(PortType::Sink, None).unwrap();
    let snap = inspect_snapshot(h.tcpc.as_ref());
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            port_type: "sink",
            role_control: "Rd/Rd",
        });
        assert_no_inspect_property(tcpc.as_ref(), "try_role").await;
    });
    h.cancel_scope();
    drop(h);

    let mut h =
        FakeTimeHarness::new(OPEN, |p| p.with_cc_debounce(CC_DEB).with_src_disconnect(SRC_DISC));
    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            port_type: "drp",
            try_role: "none",
        });
    });
    h.set_port_type(PortType::Drp(TryRole::Sink), None).unwrap();
    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            port_type: "drp",
            try_role: "sink",
        });
    });
    h.set_port_type(PortType::Drp(TryRole::None), None).unwrap();
    let (lease, _peer) = zx::EventPair::create();
    let no_dup = lease.replace_handle(zx::Rights::TRANSFER).unwrap();
    h.cc_alert(SNK_CC1, Some(no_dup)).unwrap();
    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            typec_state: "AttachWait.SNK",
            active_debounce_direction: "attach",
            pending_timer: "cc_attach",
        });
    });
    h.advance_to_expiry(CC_DEB);

    h.tcpc.set_cc(OPEN);
    h.vbus_alert(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);

    h.cc_alert(OPEN, None).unwrap();
    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            typec_state: "Attached.SRC",
            active_debounce_direction: "disconnect",
            pending_timer: "disconnect",
        });
    });
    h.advance_to_expiry(SRC_DISC);

    h.cc_alert(SRC_RA_RA, None).unwrap();
    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            typec_state: "AttachWait.SRC",
            partner_held: true,
            partner_held_reason: "unsupported_accessory",
        });
    });

    h.set_enabled(false, None).unwrap();
    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            typec_state: "Disabled",
            role_control: "open",
            needs_clear_attached: false,
        });
    });
}

/// Verifies that `TypecConfig` defaults match specification constants, propagate to `PortState`,
/// and populate the initial Inspect schema, and that read-only status queries work without
/// mutating state.
#[fuchsia::test(logging = false)]
async fn test_port_config_and_initial_inspect_schema() {
    let default_cfg = TypecConfig::new();
    assert_eq!(TypecConfig::default(), default_cfg);
    assert_eq!(default_cfg.port_type, PortType::Sink);
    assert_eq!(default_cfg.drp_try, DEFAULT_T_DRP_TRY);
    assert_eq!(default_cfg.try_snk_cooldown, DEFAULT_TRY_SNK_COOLDOWN);
    assert_eq!(default_cfg.timing.cc_debounce, DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(default_cfg.timing.pd_debounce, DEFAULT_T_PD_DEBOUNCE);
    assert_eq!(default_cfg.timing.src_disconnect, DEFAULT_T_SRC_DISCONNECT);
    assert_eq!(default_cfg.timing.rp_value_change, DEFAULT_T_RP_VALUE_CHANGE);
    assert_eq!(default_cfg.timing.vsafe0v_debounce, DEFAULT_VSAFE0V_DEBOUNCE);
    assert_eq!(default_cfg.timing.error_recovery, DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(default_cfg.timing.role_control_settle, crate::port::DEFAULT_ROLE_CONTROL_SETTLE);
    assert_eq!(default_cfg.timing.discharge_timeout, DEFAULT_DISCHARGE_TIMEOUT);
    assert_eq!(default_cfg.timing.bulk_discharge_timeout, crate::port::DEFAULT_T_BULK_DISCHARGE);
    assert_eq!(default_cfg.timing.try_cc_debounce, DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(default_cfg.timing.try_wait_src_debounce, DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert!(!default_cfg.sink_debug_accessory_mode);
    assert!(!default_cfg.vconn_source);

    let default_state = crate::runner::PortState::new(&default_cfg);
    assert_eq!(default_state.machine.port_type, PortType::Sink);
    assert_eq!(default_state.machine.drp_try, DEFAULT_T_DRP_TRY);
    assert_eq!(default_state.machine.try_snk_cooldown, DEFAULT_TRY_SNK_COOLDOWN);
    assert!(!default_state.machine.sink_debug_accessory_mode);
    assert!(!default_state.machine.vconn_source);

    const CUSTOM_CFG: TypecConfig = TypecConfig::new()
        .with_port_type(PortType::Drp(TryRole::Sink))
        .with_drp_try(zx::BootDuration::from_millis(120))
        .with_try_snk_cooldown(zx::BootDuration::from_millis(300))
        .with_sink_debug_accessory_mode(true)
        .with_vconn_source(true);
    let custom_state = crate::runner::PortState::new(&CUSTOM_CFG);
    assert_eq!(custom_state.machine.port_type, PortType::Drp(TryRole::Sink));
    assert_eq!(custom_state.machine.drp_try, zx::BootDuration::from_millis(120));
    assert_eq!(custom_state.machine.try_snk_cooldown, zx::BootDuration::from_millis(300));
    assert!(custom_state.machine.sink_debug_accessory_mode);
    assert!(custom_state.machine.vconn_source);

    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, SNK_DBG);
    let inspector = inspect_snapshot(tcpc.as_ref());
    assert_data_tree!(inspector, root: {
        is_connected: false,
        last_updated_time_ns: 0i64,
        cc1_state: "Open",
        cc2_state: "Open",
        typec_state: "Unattached.SNK",
        active_debounce_direction: "none",
        attach_count: 0u64,
        source_attach_count: 0u64,
        disconnect_count: 0u64,
        debounce_cancelled_count: 0u64,
        port_type: "drp",
        try_role: "none",
        vbus_source_enabled: false,
        vconn_enabled: false,
        vbus_discharge_armed: false,
        vbus_sink_enabled: false,
        role_control_synced: true,
        needs_clear_attached: true,
        pending_timer: "none",
        partner_held: false,
        partner_held_reason: "none",
        role_control: "unknown",
        turn_aborted: false,
        rp_change_count: 0u64,
        sink_attach_failure_count: 0u64,
        sink_role_commit_failure_count: 0u64,
        source_attach_failure_count: 0u64,
        vbus_fault_count: 0u64,
        vconn_fault_count: 0u64,
        source_supply_lost_count: 0u64,
        source_stuck_count: 0u64,
        disable_failure_count: 0u64,
        enable_failure_count: 0u64,
        reset_recovery_count: 0u64,
        discharge_timeout_count: 0u64,
        vsafe0v_count: 0u64,
        try_snk_count: 0u64,
        try_snk_sink_count: 0u64,
        actor: {
            actor_running: true,
            active_turn: "none",
            queued_messages: 0u64,
            max_turn_duration_ns: 0u64,
            slow_turn_count: 0u64,
            irq_count: 0u64,
        },
    });

    assert_eq!(tcpc.role_control(), None);
    tcpc.hw().hw_role = Some(RoleControl::DRP_RD);
    tcpc.refresh_role_control().await.unwrap();
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));

    tcpc.set_cc(OPEN);
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    tcpc.clear_role_writes();
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert_eq!(tcpc.role_writes(), vec![RoleControl::DRP_RD, RoleControl::STATIC_RD]);
    // A failed write keeps the previously recorded `ROLE_CONTROL`.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));
    tcpc.hw().faults.role_write = Fault::Ok;

    tcpc.set_cc(SNK_DBG);
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), Some(PowerRole::Sink));
    assert_eq!(tcpc.cc_status(), OPEN);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    tcpc.set_cc(OPEN);
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    tcpc.set_cc(SRC_CC1);
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), Some(PowerRole::Source));
    tcpc.set_cc(CcStatus::LOOKING4CONNECTION);
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), None);
}

/// Verifies that the default [`PortController`] methods follow fixed-Sink contracts.
#[fuchsia::test]
async fn test_port_controller_default_methods() {
    let scope = fasync::Scope::new();
    let (minimal, minimal_cc, minimal_vsafe0v) = MinimalTcpc::spawn(
        &scope,
        FakeTcpc::default_config().with_sink_debug_accessory_mode(false),
        SNK_DBG,
        false,
    );
    let mut minimal_driver = MinimalTcpc::new(SNK_DBG, false);
    assert_eq!(minimal.sample_attachable_role().await.unwrap(), None);
    assert_eq!(minimal.status().role_control, None);
    minimal_driver.write_role_control(RoleControl::STATIC_RD).await.unwrap();
    assert!(minimal_driver.write_role_control(RoleControl::FORCE_OPEN).await.is_err());
    minimal_driver.look_for_connection().await.unwrap();
    assert!(minimal_driver.write_vbus_source(true).await.is_err());
    minimal_driver.write_vbus_source(false).await.unwrap();
    assert!(!minimal_driver.write_vbus_discharge(true).await.unwrap());
    assert!(!minimal_driver.write_vbus_sink(true).await.unwrap());
    assert_eq!(minimal.status().port_type, PortType::Sink);
    assert_data_tree!(inspect_snapshot(&minimal), root: contains { port_type: "sink" });

    // Entering `AttachWait.SNK` on `SNK_DBG` keeps VBUS discharge disarmed.
    minimal.sync_initial_state(None).await.unwrap();
    assert!(!minimal.status().vbus_discharge_armed);
    *minimal_cc.lock() = OPEN;
    let (minimal_lease, minimal_lease_peer) = zx::EventPair::create();
    minimal.handle_cc_status(Some(minimal_lease)).await.unwrap();
    minimal.wait_for_debounce().await;
    assert!(!minimal.status().vbus_discharge_armed);
    assert_eq!(minimal.test_state().pending_timer, "none");
    assert!(is_lease_closed(&minimal_lease_peer));
    minimal_vsafe0v.store(true, Ordering::SeqCst);
    minimal.handle_vbus_change(None).await.unwrap();
    minimal.wait_for_debounce().await;
    assert!(!minimal.status().vbus_discharge_armed);
    assert_eq!(minimal.status().state, TypecState::UnattachedSnk);
}

/// Verifies that `refresh_role_control` adopts a `ROLE_CONTROL` read from hardware and reports
/// it in Inspect, and that a failed read preserves the cached value (or `None` / `"unknown"`
/// before sync).
#[fuchsia::test(logging = false)]
async fn test_refresh_role_control_adopts_hardware_value() {
    const BOOTLOADER_ROLE: RoleControl = RoleControl::DRP_RP;
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, CcStatus::default());
    tcpc.hw().hw_role = Some(BOOTLOADER_ROLE);

    // A failed read before any sync keeps `None` and Inspect's `unknown`.
    tcpc.hw().faults.role_read = Fault::Once;
    assert!(tcpc.refresh_role_control().await.is_err());
    assert_eq!(tcpc.role_control(), None);
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains { role_control: "unknown" });

    tcpc.refresh_role_control().await.unwrap();
    assert_eq!(tcpc.role_control(), Some(BOOTLOADER_ROLE));
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains { role_control: "DRP Rp" });

    // A failed read after a sync keeps the adopted value without issuing writes.
    tcpc.hw().hw_role = Some(RoleControl::FORCE_OPEN);
    tcpc.hw().faults.role_read = Fault::Once;
    assert!(tcpc.refresh_role_control().await.is_err());
    assert_eq!(tcpc.role_control(), Some(BOOTLOADER_ROLE));
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains { role_control: "DRP Rp" });
    assert!(tcpc.role_writes().is_empty());
}

/// Verifies that `role_control` and Inspect track `set_enabled` and `recover_from_reset`
/// transitions (including failed writes and post-reset readback without clearing
/// `!is_role_control_synced()`).
#[fuchsia::test(logging = false)]
async fn test_role_control_tracks_enable_and_reset_recovery() {
    const BOOTLOADER_ROLE: RoleControl = RoleControl::DRP_RP;
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, CcStatus::default());

    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    tcpc.refresh_role_control().await.unwrap();
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    // When `read_role_control` returns `Ok(None)`, the previously recorded value is preserved.
    tcpc.hw().hw_role = None;
    tcpc.refresh_role_control().await.unwrap();
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    tcpc.hw().hw_role = Some(RoleControl::FORCE_OPEN);
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains { role_control: "open" });

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        role_control: "open",
        role_control_synced: false,
    });

    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains { role_control: "DRP Rd" });
    assert_no_inspect_property(tcpc.as_ref(), "disabled_reason").await;

    // A read-only refresh after a failed reset recovery adopts hardware ROLE_CONTROL without
    // clearing `!is_role_control_synced()`.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), None);
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        role_control: "unknown",
        role_control_synced: false,
    });

    tcpc.hw().hw_role = Some(BOOTLOADER_ROLE);
    tcpc.refresh_role_control().await.unwrap();
    assert_eq!(tcpc.role_control(), Some(BOOTLOADER_ROLE));
    assert!(!tcpc.is_role_control_synced());
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        role_control: "DRP Rp",
        role_control_synced: false,
    });
}

/// Verifies that Inspect exports `disabled_reason` (`requested`, `enable_failed`,
/// `source_stuck`), preserves `source_stuck` if an alert clears the stuck source while
/// disabled, updates it on an explicit `set_enabled(false)`, and omits it once enabled.
#[fuchsia::test(logging = false)]
async fn test_inspect_disabled_reason_tracks_disable_causes() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    assert_no_inspect_property(tcpc.as_ref(), "disabled_reason").await;

    // 1. Explicit `set_enabled(false)` reports `"requested"`.
    tcpc.set_enabled(false, None).await.unwrap();
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "Disabled",
        disabled_reason: "requested",
    });

    // 2. Failing `set_enabled(true)` updates `disabled_reason` to `"enable_failed"`.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "Disabled",
        disabled_reason: "enable_failed",
    });
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.set_enabled(true, None).await.unwrap();
    assert_no_inspect_property(tcpc.as_ref(), "disabled_reason").await;

    // 3. Stuck VBUS source reports `"source_stuck"` and keeps it across alert recovery while
    // disabled until an explicit `set_enabled(false)` or `set_enabled(true)` succeeds.
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.hw().faults.source_disable = Fault::Always;
    settle_cc(&tcpc, OPEN).await;
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "Disabled",
        disabled_reason: "source_stuck",
    });

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "Disabled",
        disabled_reason: "source_stuck",
    });

    tcpc.set_enabled(false, None).await.unwrap();
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "Disabled",
        disabled_reason: "requested",
    });

    tcpc.set_enabled(true, None).await.unwrap();
    assert_no_inspect_property(tcpc.as_ref(), "disabled_reason").await;
}

/// Verifies that `sync_initial_state` automatically reads `ROLE_CONTROL` once when still `None`,
/// propagates read errors before attaching, commits `DRP = 0` when adopting a DRP bootloader role
/// on boot attach, and skips re-reading once populated.
#[fuchsia::test(logging = false)]
async fn test_sync_initial_state_auto_refreshes_role_control() {
    const BOOTLOADER_ROLE: RoleControl = RoleControl::DRP_RP;
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, CcStatus::new(CcPinState::SnkDefault, CcPinState::Open));
    tcpc.hw().hw_role = Some(BOOTLOADER_ROLE);

    tcpc.hw().faults.role_read = Fault::Once;
    assert!(tcpc.sync_initial_state(None).await.is_err());
    assert_eq!(tcpc.role_control(), None);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    tcpc.sync_initial_state(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.role_control(), Some(SINK_CC1_RD));
    assert_eq!(tcpc.role_writes(), vec![SINK_CC1_RD]);
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains { role_control: "Rd/Open" });

    tcpc.hw().hw_role = Some(RoleControl::FORCE_OPEN);
    tcpc.hw().faults.role_read = Fault::Once;
    tcpc.sync_initial_state(None).await.unwrap();
    assert_eq!(tcpc.role_control(), Some(SINK_CC1_RD));
}

/// Verifies that Inspect records committed `orientation` (`"normal"` / `"reverse"`) and omits
/// it when unattached, in `AttachWait.SNK`, or attached in unoriented `DebugAccessory.SNK`.
#[fuchsia::test(logging = false)]
fn test_inspect_orientation() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(150);

    let dts_def_equal = CcStatus::new(CcPinState::SnkDefault, CcPinState::SnkDefault);
    let snk_cc2_def = CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);
    let has_orientation = |h: &mut FakeTimeHarness| {
        let inspector = inspect_snapshot(h.tcpc.as_ref());
        h.run(async {
            let hierarchy = fuchsia_inspect::reader::read(&inspector).await.expect("read Inspect");
            hierarchy.get_property("orientation").is_some()
        })
    };

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEB).with_sink_debug_accessory_mode(true)
    });

    // 1. Unoriented `DebugAccessory.SNK` omits `orientation`.
    h.tcpc.set_vbus_present(true);
    h.cc_alert(dts_def_equal, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::DebugAccessorySnk);
    assert_eq!(h.tcpc.orientation(), None);
    assert!(!has_orientation(&mut h));

    // 2. Detaching and uncommitted `AttachWait.SNK` omit `orientation`, and committing a reverse
    // attach records `"reverse"`.
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vbus_present(false);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!has_orientation(&mut h));

    h.cc_alert(snk_cc2_def, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.orientation(), Some(Orientation::Reverse));
    assert!(!has_orientation(&mut h));

    h.tcpc.set_vbus_present(true);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.orientation(), Some(Orientation::Reverse));
    let inspector = inspect_snapshot(h.tcpc.as_ref());
    h.run(async {
        assert_data_tree!(inspector, root: contains {
            typec_state: "Attached.SNK",
            orientation: "reverse",
        });
    });
    h.cancel_scope();
}
