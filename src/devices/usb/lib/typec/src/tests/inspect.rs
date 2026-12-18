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
    let tcpc = FakeTcpc::new(&scope, CcStatus::default());
    let snk_cc1_1a5 = CcStatus::new(CcPinState::SnkPower1_5, CcPinState::Open);
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);

    tcpc.set_cc(snk_cc1_1a5);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.sink_rp_level(), Some(RpValue::Rp1_5A));
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        typec_state: "Attached.SNK",
        attach_count: 1u64,
        source_attach_count: 0u64,
        sink_rp_level: "1.5A",
        orientation: "normal",
    });

    tcpc.set_cc(snk_dbg);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    tcpc.set_vbus_present(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.sink_rp_level(), Some(RpValue::Rp3_0A));
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        typec_state: "DebugAccessory.SNK",
        attach_count: 2u64,
        source_attach_count: 0u64,
        sink_rp_level: "3.0A",
        orientation: "normal",
    });

    tcpc.set_cc(src_cc1);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.sink_rp_level(), None);
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        is_connected: true,
        last_updated_time_ns: AnyProperty,
        cc1_state: "SRC.Rd",
        cc2_state: "Open",
        typec_state: "Attached.SRC",
        active_debounce_direction: "none",
        attach_count: 3u64,
        source_attach_count: 1u64,
        disconnect_count: 2u64,
        debounce_cancelled_count: 0u64,
        orientation: "normal",
        port_type: "drp",
        vbus_source_enabled: true,
        vbus_discharge_armed: false,
        vbus_sink_enabled: false,
        role_control_synced: true,
        needs_clear_attached: true,
        role_control: "Rp/Rp",
        pending_timer: "none",
        detection_pending: false,
        rp_change_count: 0u64,
        sink_attach_failure_count: 0u64,
        sink_role_commit_failure_count: 0u64,
        source_attach_failure_count: 0u64,
        source_stuck_count: 0u64,
        disable_failure_count: 0u64,
        enable_failure_count: 0u64,
        reset_recovery_count: 0u64,
    });
    // `contains` tolerates the other keys, so check separately that a Source session records no
    // `Rp` level.
    let hierarchy = fuchsia_inspect::reader::read(&inspector).await.expect("read Inspect");
    assert!(hierarchy.get_property("sink_rp_level").is_none());
}

/// Verifies that Inspect reports a Sink session's open sink path, its committed `Rp` level, a
/// pending `tRpValueChange` debounce, and the reported `Rp` change.
#[fuchsia::test]
async fn test_inspect_sink_session() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, CcStatus::default());
    tcpc.set_cc(CcStatus::new(CcPinState::SnkDefault, CcPinState::Open));
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;

    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open));
    tcpc.handle_cc_status(None).await.unwrap();
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        typec_state: "Attached.SNK",
        sink_rp_level: "Default",
        vbus_sink_enabled: true,
        pending_timer: "rp_value_change",
        rp_change_count: 0u64,
    });

    drop(gate);
    tcpc.wait_for_debounce().await;
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        sink_rp_level: "3.0A",
        pending_timer: "none",
        rp_change_count: 1u64,
    });
}

/// Verifies that Inspect exports `port_type: "sink"`, `pending_timer` `"cc_attach"` and
/// `"disconnect"`, and `role_control: "open"`, and that a non-duplicable wake lease does not abort
/// command execution.
#[fuchsia::test(logging = false)]
async fn test_inspect_pending_timers_port_types_and_non_duplicable_lease() {
    let scope = fasync::Scope::new();

    let sink_tcpc = unattached_tcpc(&scope, PortType::Sink).await;
    let sink_snap = inspect_snapshot(sink_tcpc.as_ref());
    assert_data_tree!(sink_snap, root: contains {
        port_type: "sink",
        role_control: "Rd/Rd",
    });
    let sink_hierarchy = fuchsia_inspect::reader::read(&sink_snap).await.expect("read Inspect");
    assert!(sink_hierarchy.get_property("try_role").is_none());

    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        port_type: "drp",
        try_role: "none",
    });
    tcpc.set_port_type(PortType::Drp(TryRole::Sink), None).await.unwrap();
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        port_type: "drp",
        try_role: "sink",
    });
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();
    let gate = tcpc.port.debounce_gate().lock().await;
    let (lease, _peer) = zx::EventPair::create();
    let no_dup = lease.replace_handle(zx::Rights::TRANSFER).unwrap();
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(Some(no_dup)).await.unwrap();
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "AttachWait.SNK",
        active_debounce_direction: "attach",
        pending_timer: "cc_attach",
    });
    drop(gate);
    tcpc.wait_for_debounce().await;

    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    settle_cc(&tcpc, SRC_CC1).await;

    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "Attached.SRC",
        active_debounce_direction: "disconnect",
        pending_timer: "disconnect",
    });
    drop(gate);
    tcpc.wait_for_debounce().await;

    settle_cc(&tcpc, CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa)).await;
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "AttachWait.SRC",
        partner_held: true,
        partner_held_reason: "unsupported_accessory",
    });

    tcpc.set_enabled(false, None).await.unwrap();
    assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
        typec_state: "Disabled",
        role_control: "open",
        needs_clear_attached: false,
    });
}

/// Verifies that `TypecConfig` defaults, `TypecPort` seeding, initial status queries, and default
/// `Typec` trait hooks match specification defaults.
#[fuchsia::test]
async fn test_port_config_and_minimal_trait_impl() {
    let default_cfg = TypecConfig::new();
    assert_eq!(TypecConfig::default(), default_cfg);

    let scope = fasync::Scope::new();
    let default_port = TypecPort::new(scope.to_handle(), default_cfg);
    assert_eq!(default_port.config.cc_debounce, DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(default_port.config.pd_debounce, DEFAULT_T_PD_DEBOUNCE);
    assert_eq!(default_port.config.src_disconnect, DEFAULT_T_SRC_DISCONNECT);
    assert_eq!(default_port.config.rp_value_change, DEFAULT_T_RP_VALUE_CHANGE);
    assert_eq!(default_port.config.vsafe0v_debounce, DEFAULT_VSAFE0V_DEBOUNCE);
    assert_eq!(default_port.config.error_recovery, DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(default_port.config.role_control_settle, crate::port::DEFAULT_ROLE_CONTROL_SETTLE);
    assert_eq!(default_port.config.discharge_timeout, DEFAULT_DISCHARGE_TIMEOUT);
    assert_eq!(default_port.config.bulk_discharge_timeout, crate::port::DEFAULT_T_BULK_DISCHARGE);
    assert_eq!(default_port.config.try_cc_debounce, DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(default_port.config.try_wait_src_debounce, DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(default_port.config.detection_retry, DEFAULT_DETECTION_RETRY);
    {
        let state = default_port.state.lock();
        assert_eq!(state.machine.port_type, PortType::Sink);
        assert_eq!(state.machine.drp_try, DEFAULT_T_DRP_TRY);
        assert_eq!(state.machine.try_snk_cooldown, DEFAULT_TRY_SNK_COOLDOWN);
        assert!(!state.machine.sink_debug_accessory_mode);
        assert!(!state.machine.vconn_source);
    }

    const CUSTOM_SRC_DISCONNECT_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(5);
    const CUSTOM_VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(15);
    const CUSTOM_DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(100);
    const CUSTOM_ROLE_SETTLE: zx::BootDuration = zx::BootDuration::from_millis(3);
    const CUSTOM_BULK_DISCHARGE: zx::BootDuration = zx::BootDuration::from_millis(200);
    const CUSTOM_DRP_TRY: zx::BootDuration = zx::BootDuration::from_millis(120);
    const CUSTOM_TRY_CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(12);
    const CUSTOM_TRY_WAIT_SRC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(160);
    const CUSTOM_TRY_SNK_COOLDOWN: zx::BootDuration = zx::BootDuration::from_millis(300);
    const CUSTOM_CFG: TypecConfig = TypecConfig::new()
        .with_port_type(PortType::Drp(TryRole::Sink))
        .with_cc_debounce(zx::BootDuration::ZERO)
        .with_pd_debounce(zx::BootDuration::ZERO)
        .with_src_disconnect(CUSTOM_SRC_DISCONNECT_DEBOUNCE)
        .with_rp_value_change(zx::BootDuration::ZERO)
        .with_vsafe0v_debounce(CUSTOM_VSAFE0V_DEBOUNCE)
        .with_error_recovery(zx::BootDuration::ZERO)
        .with_role_control_settle(CUSTOM_ROLE_SETTLE)
        .with_discharge_timeout(CUSTOM_DISCHARGE_TIMEOUT)
        .with_bulk_discharge_timeout(CUSTOM_BULK_DISCHARGE)
        .with_drp_try(CUSTOM_DRP_TRY)
        .with_try_cc_debounce(CUSTOM_TRY_CC_DEBOUNCE)
        .with_try_wait_src_debounce(CUSTOM_TRY_WAIT_SRC_DEBOUNCE)
        .with_try_snk_cooldown(CUSTOM_TRY_SNK_COOLDOWN)
        .with_detection_retry(RecoveryConfig::DISABLED)
        .with_sink_debug_accessory_mode(true)
        .with_vconn_source(true);
    let custom_port = TypecPort::new(scope.to_handle(), CUSTOM_CFG);
    assert_eq!(custom_port.config.cc_debounce, zx::BootDuration::ZERO);
    assert_eq!(custom_port.config.pd_debounce, zx::BootDuration::ZERO);
    assert_eq!(custom_port.config.src_disconnect, CUSTOM_SRC_DISCONNECT_DEBOUNCE);
    assert_eq!(custom_port.config.rp_value_change, zx::BootDuration::ZERO);
    assert_eq!(custom_port.config.vsafe0v_debounce, CUSTOM_VSAFE0V_DEBOUNCE);
    assert_eq!(custom_port.config.error_recovery, zx::BootDuration::ZERO);
    assert_eq!(custom_port.config.role_control_settle, CUSTOM_ROLE_SETTLE);
    assert_eq!(custom_port.config.discharge_timeout, CUSTOM_DISCHARGE_TIMEOUT);
    assert_eq!(custom_port.config.bulk_discharge_timeout, CUSTOM_BULK_DISCHARGE);
    assert_eq!(custom_port.config.try_cc_debounce, CUSTOM_TRY_CC_DEBOUNCE);
    assert_eq!(custom_port.config.try_wait_src_debounce, CUSTOM_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(custom_port.config.detection_retry, RecoveryConfig::DISABLED);
    {
        let state = custom_port.state.lock();
        assert_eq!(state.machine.port_type, PortType::Drp(TryRole::Sink));
        assert_eq!(state.machine.drp_try, CUSTOM_DRP_TRY);
        assert_eq!(state.machine.try_snk_cooldown, CUSTOM_TRY_SNK_COOLDOWN);
        assert!(state.machine.sink_debug_accessory_mode);
        assert!(state.machine.vconn_source);
    }
    assert!(format!("{default_port:?}").contains("TypecPort"));
    assert!(format!("{default_port:?}").contains("role_control_synced"));
    assert!(format!("{default_port:?}").contains("detection_pending: false"));
    assert!(format!("{default_port:?}").contains("detection_retry"));
    {
        // Format from another thread: a same-thread `try_lock` while holding the lock is reported
        // as a lock cycle when `fuchsia_sync` lock-cycle detection is enabled (debug builds).
        let _locked = default_port.state.lock();
        let formatted = std::thread::scope(|s| s.spawn(|| format!("{default_port:?}")).join());
        assert!(formatted.unwrap().contains("<locked>"));
    }

    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let searching = CcStatus::LOOKING4CONNECTION;
    let tcpc = FakeTcpc::new(&scope, snk_dbg);

    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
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
        detection_pending: false,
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
        try_snk_count: 0u64,
        try_snk_sink_count: 0u64,
    });

    assert_eq!(tcpc.cc_status(), CcStatus::default());
    assert_eq!(tcpc.role_control(), None);
    crate::actor::PortActor::new(&tcpc, None).commit_role_control(RoleControl::DRP_RD).await.unwrap();
    tcpc.refresh_role_control().await.unwrap();
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    crate::actor::PortActor::new(&tcpc, None)
        .commit_role_control(RoleControl::STATIC_RD)
        .await
        .unwrap();
    assert_eq!(tcpc.role_writes(), vec![RoleControl::DRP_RD, RoleControl::STATIC_RD]);
    // A failed write keeps the previously recorded `ROLE_CONTROL`.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(
        crate::actor::PortActor::new(&tcpc, None)
            .commit_role_control(RoleControl::FORCE_OPEN)
            .await
            .is_err()
    );
    assert_eq!(tcpc.role_control(), Some(RoleControl::STATIC_RD));
    tcpc.hw().faults.role_write = Fault::Ok;
    assert!(!tcpc.is_connected());
    assert!(!tcpc.typec_state().is_sourcing_vbus());
    assert_eq!(tcpc.attached_power_role(), None);
    assert_eq!(tcpc.orientation(), None);
    assert_eq!(tcpc.accessory(), None);
    assert_eq!(tcpc.sink_rp_level(), None);
    assert!(!tcpc.is_vbus_safe0v().await.unwrap());
    assert!(tcpc.is_vbus_present().await.unwrap());
    assert!(!tcpc.is_busy());
    assert!(!tcpc.is_detection_pending());
    assert_eq!(tcpc.active_debounce_direction(), None);
    assert_eq!(tcpc.telemetry().last_updated_time, zx::BootInstant::ZERO);
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), Some(PowerRole::Sink));
    assert_eq!(tcpc.cc_status(), CcStatus::default());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    crate::actor::PortActor::new(&tcpc, None).commit_role_control(RESOLVED_SRC).await.unwrap();
    tcpc.set_cc(CcStatus::new(CcPinState::SrcRd, CcPinState::Open));
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), Some(PowerRole::Source));
    tcpc.set_cc(searching);
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), None);

    let minimal = Arc::new(MinimalTcpc {
        port: TypecPort::new(
            scope.to_handle(),
            TypecConfig::new().with_vsafe0v_debounce(zx::BootDuration::ZERO),
        ),
        cc: Mutex::new(snk_dbg),
        vsafe0v: AtomicBool::new(false),
    });
    assert_eq!(minimal.sample_attachable_role().await.unwrap(), None);
    assert_eq!(minimal.role_control(), None);
    minimal.write_role_control(RoleControl::STATIC_RD).await.unwrap();
    assert!(minimal.write_role_control(RoleControl::FORCE_OPEN).await.is_err());
    minimal.refresh_role_control().await.unwrap();
    assert_eq!(minimal.role_control(), None);
    minimal.look_for_connection().await.unwrap();
    assert!(minimal.write_vbus_source(true).await.is_err());
    minimal.write_vbus_source(false).await.unwrap();
    assert!(!minimal.is_vbus_source_enabled());
    assert_eq!(minimal.port_type(), PortType::Sink);
    assert_eq!(PortType::Drp(TryRole::None).role_control(), RoleControl::DRP_RD);
    let minimal_inspector = fuchsia_inspect::Inspector::default();
    minimal.record_typec_inspect(minimal_inspector.root());
    assert_data_tree!(minimal_inspector, root: contains { port_type: "sink" });
    assert!(!minimal.write_vbus_discharge(true).await.unwrap());
    assert!(!minimal.write_vbus_sink(true).await.unwrap());
    assert!(!minimal.is_vbus_discharge_armed());
    // Entering `AttachWait.SNK` on `snk_dbg` keeps VBUS discharge disarmed.
    minimal.sync_initial_state(None).await.unwrap();
    assert!(!minimal.is_vbus_discharge_armed());
    *minimal.cc.lock() = CcStatus::default();
    let (minimal_lease, minimal_lease_peer) = zx::EventPair::create();
    minimal.handle_cc_status(Some(minimal_lease)).await.unwrap();
    minimal.wait_for_debounce().await;
    assert!(!minimal.is_vbus_discharge_armed());
    assert_eq!(minimal.port.state.lock().pending_timer(), "none");
    assert!(is_lease_closed(&minimal_lease_peer));
    minimal.vsafe0v.store(true, Ordering::SeqCst);
    minimal.handle_vbus_change(None).await.unwrap();
    minimal.wait_for_debounce().await;
    assert!(!minimal.is_vbus_discharge_armed());
    let minimal_status = minimal.status();
    assert_eq!(minimal_status.state, TypecState::UnattachedSnk);
    minimal.on_sink_rp_changed(RpValue::Default, None).await;
    minimal.on_unattached().await;
    minimal.on_port_disabled(DisableReason::Requested { detached_partner: false }, None).await;
    minimal.on_port_enabling(None).await;
    minimal.on_port_reset(false, None).await;
    minimal.on_vsafe0v(None).await;
    minimal.wait_for_debounce().await;
    assert!(!minimal.is_disabled());
    assert_eq!(minimal.typec_state(), TypecState::UnattachedSnk);
}

fn inspect_snapshot(tcpc: &impl Typec) -> fuchsia_inspect::Inspector {
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    inspector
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
    let enabled_snapshot = inspect_snapshot(tcpc.as_ref());
    assert_data_tree!(enabled_snapshot, root: contains { role_control: "DRP Rd" });
    let hierarchy = fuchsia_inspect::reader::read(&enabled_snapshot).await.expect("read Inspect");
    assert!(hierarchy.get_property("disabled_reason").is_none());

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

    let enabled = inspect_snapshot(tcpc.as_ref());
    let hierarchy = fuchsia_inspect::reader::read(&enabled).await.expect("read Inspect");
    assert!(hierarchy.get_property("disabled_reason").is_none());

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
    let reenabled = inspect_snapshot(tcpc.as_ref());
    let hierarchy = fuchsia_inspect::reader::read(&reenabled).await.expect("read Inspect");
    assert!(hierarchy.get_property("disabled_reason").is_none());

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
    let final_snap = inspect_snapshot(tcpc.as_ref());
    let hierarchy = fuchsia_inspect::reader::read(&final_snap).await.expect("read Inspect");
    assert!(hierarchy.get_property("disabled_reason").is_none());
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
