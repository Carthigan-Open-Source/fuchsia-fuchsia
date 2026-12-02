// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

const SNK_CC1: CcStatus = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
const SRC_CC1: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
const OPEN: CcStatus = CcStatus::new(CcPinState::Open, CcPinState::Open);

/// Creates a zero-debounce [`FakeTcpc`] entered into `Unattached`.
async fn unattached_tcpc(scope: &fasync::Scope) -> Arc<FakeTcpc> {
    let tcpc = FakeTcpc::new(scope, OPEN);
    tcpc.sync_initial_state(None).await.unwrap();
    tcpc
}

/// Drives a CC change to `cc` and waits for any debounce to finish.
async fn settle_cc(tcpc: &Arc<FakeTcpc>, cc: CcStatus) {
    tcpc.set_cc(cc);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
}

/// Returns the number of recorded events starting with `prefix`.
fn count_events(tcpc: &FakeTcpc, prefix: &str) -> usize {
    tcpc.events.lock().iter().filter(|e| e.starts_with(prefix)).count()
}

/// Verifies that disabling a port attached as a Sink drops the data role and closes the sink path,
/// forces `ROLE_CONTROL` open before `on_port_disabled`, reports `Disabled`, and is idempotent.
#[fuchsia::test]
async fn test_disable_tears_down_sink_session() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    let (lease, _lease_peer) = zx::EventPair::create();
    tcpc.set_enabled(false, Some(lease)).await.unwrap();
    assert!(tcpc.is_disabled());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(*tcpc.sink_writes.lock(), vec![false, true, false]);
    assert_eq!(tcpc.role_writes.lock().last(), Some(&RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disconnect_count, 1);
    let events = tcpc.events.lock().clone();
    let detached = events.iter().position(|e| e == "detached:lease=true").unwrap();
    let disabled = events
        .iter()
        .position(|e| {
            e == &format!(
                "port_disabled:{:?}:{:?}:lease=true",
                DisableReason::Requested { detached_partner: true },
                Some(RoleControl::FORCE_OPEN)
            )
        })
        .unwrap();
    assert!(detached < disabled);

    // Disabling again does not rewrite `ROLE_CONTROL` or re-run the hook.
    let role_writes = tcpc.role_writes.lock().len();
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(tcpc.role_writes.lock().len(), role_writes);
    assert_eq!(count_events(&tcpc, "port_disabled"), 1);
}

/// Verifies that CC changes are ignored while disabled, and that re-enabling invokes
/// `on_port_enabling`, restores static `Rd`, stops VBUS discharge, invokes `on_unattached`, and
/// re-samples `CC_STATUS` to detect the still-present partner.
#[fuchsia::test]
async fn test_enable_restores_role_control_and_redetects() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(
        *tcpc.events.lock(),
        vec![format!(
            "port_disabled:{:?}:{:?}:lease=false",
            DisableReason::Requested { detached_partner: false },
            Some(RoleControl::FORCE_OPEN)
        )]
    );

    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(count_events(&tcpc, "attach"), 0);
    let unattached = tcpc.unattached_count.load(Ordering::SeqCst);

    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_disabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(count_events(&tcpc, "port_enabling"), 1);
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached + 1);
    assert_eq!(tcpc.discharge_writes.lock().last(), Some(&false));
    assert_eq!(tcpc.role_writes.lock().last(), Some(&RoleControl::STATIC_RD));
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    // Enabling an enabled port is a no-op.
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(count_events(&tcpc, "port_enabling"), 1);
}

/// Verifies that a failed `FORCE_OPEN` write while disabling a non-Source session leaves the Sink
/// session uninterrupted in place (no detach, `on_unattached`, `on_port_enabling`, or sink-path
/// rewrite), increments `disable_failure_count`, and returns the error.
#[fuchsia::test(logging = false)]
async fn test_disable_failure_preserves_sink_session() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(*tcpc.sink_writes.lock(), vec![false, true]);
    let unattached = tcpc.unattached_count.load(Ordering::SeqCst);

    let (lease, _lease_peer) = zx::EventPair::create();
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(false, Some(lease)).await.is_err());
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.wait_for_debounce().await;

    assert!(!tcpc.is_disabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached);
    assert_eq!(*tcpc.sink_writes.lock(), vec![false, true]);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disconnect_count, 0);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);
    assert_eq!(count_events(&tcpc, "detached"), 0);
    assert_eq!(count_events(&tcpc, "attached:Sink"), 1);
    assert_eq!(count_events(&tcpc, "port_disabled"), 0);
    assert_eq!(count_events(&tcpc, "port_enabling"), 0);
}

/// Verifies that when `FORCE_OPEN` fails during `Attached.SRC`, `on_partner_detached` stops VBUS
/// and holds the partner in `AttachWait.SRC` without resampling or re-sourcing VBUS.
#[fuchsia::test(logging = false)]
async fn test_source_disable_failure_holds_partner_without_cc_resample() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    let unattached = tcpc.unattached_count.load(Ordering::SeqCst);
    let cc_reads = tcpc.cc_read_count.load(Ordering::SeqCst);

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    tcpc.set_cc_err_once("simulated CC_STATUS read failure");
    assert!(tcpc.set_enabled(false, None).await.is_err());
    tcpc.fail_role_write.store(false, Ordering::SeqCst);

    assert!(!tcpc.is_disabled());
    assert!(!tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached);
    assert_eq!(tcpc.cc_read_count.load(Ordering::SeqCst), cc_reads);
    assert_eq!(count_events(&tcpc, "detached"), 1);
    assert_eq!(count_events(&tcpc, "port_enabling"), 0);

    // Confirm the one-shot CC error went unread; moving through Open -> SRC_CC1 re-attaches cleanly.
    assert!(tcpc.cc_err_once.lock().take().is_some());
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that a failed `ROLE_CONTROL` write while enabling re-quiesces via `on_port_disabled`
/// without cancelling an active residual VBUS discharge, increments `enable_failure_count`, and
/// leaves the port disabled so the request can be retried.
#[fuchsia::test(logging = false)]
async fn test_enable_failure_stays_disabled() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.set_cc(OPEN);
    tcpc.set_vsafe0v(false);
    tcpc.events.lock().clear();
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(
        *tcpc.events.lock(),
        vec![
            "detached:lease=false".to_string(),
            format!(
                "port_disabled:{:?}:{:?}:lease=false",
                DisableReason::Requested { detached_partner: true },
                Some(RoleControl::FORCE_OPEN)
            ),
        ]
    );

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_role_control_synced());
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(
        *tcpc.events.lock(),
        vec![
            "detached:lease=false".to_string(),
            format!(
                "port_disabled:{:?}:{:?}:lease=false",
                DisableReason::Requested { detached_partner: true },
                Some(RoleControl::FORCE_OPEN)
            ),
            "port_enabling:lease=false".to_string(),
            format!(
                "port_disabled:{:?}:{:?}:lease=false",
                DisableReason::EnableFailed,
                Some(RoleControl::FORCE_OPEN)
            ),
        ]
    );
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_disabled());
    assert!(tcpc.is_role_control_synced());
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.role_writes.lock().last(), Some(&RoleControl::STATIC_RD));
}

/// Verifies that a failed `ROLE_CONTROL` write during `set_enabled(true)` clears
/// `is_role_control_synced()` so neither a disabled `set_enabled(false)` no-op nor
/// `handle_cc_status` skips rewriting `FORCE_OPEN`.
#[fuchsia::test(logging = false)]
async fn test_enable_failure_clears_role_control_synced_and_resyncs() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_role_control_synced());

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_role_control_synced());

    // A subsequent `set_enabled(false)` resynchronizes `FORCE_OPEN` instead of returning early.
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.role_writes.lock().clear();
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_role_control_synced());
    assert_eq!(*tcpc.role_writes.lock(), vec![RoleControl::FORCE_OPEN]);

    // A CC alert after another failed `set_enabled(true)` queues instead of fast-path skipping,
    // rewrites `FORCE_OPEN`, and skips `read_cc_status()` while remaining `Disabled`.
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(!tcpc.is_role_control_synced());

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.role_writes.lock().clear();
    let cc_reads = tcpc.cc_read_count.load(Ordering::SeqCst);
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_role_control_synced());
    assert_eq!(*tcpc.role_writes.lock(), vec![RoleControl::FORCE_OPEN]);
    assert_eq!(tcpc.cc_read_count.load(Ordering::SeqCst), cc_reads);
}

/// Verifies that register-reset recovery on a disabled port forces `ROLE_CONTROL` open again,
/// refreshes the `tErrorRecovery` hold, and propagates `ROLE_CONTROL` write failures while counting
/// them in `disable_failure_count` / `enable_failure_count`.
#[fuchsia::test(logging = false)]
fn test_recover_from_reset_while_disabled_forces_open() {
    const STALE_ELAPSED: zx::BootDuration = zx::BootDuration::from_millis(120);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(DEFAULT_T_ERROR_RECOVERY));
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    h.advance(STALE_ELAPSED);

    let role_writes = h.tcpc.role_writes.lock().len();
    let sink_writes = h.tcpc.sink_writes.lock().len();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Disabled);
    assert_eq!(h.tcpc.sink_writes.lock().len(), sink_writes + 1);
    assert_eq!(h.tcpc.sink_writes.lock().last(), Some(&false));
    assert_eq!(count_events(&h.tcpc, "port_reset"), 1);
    assert!(
        h.tcpc.events.lock().contains(&format!("port_reset:role_writes={role_writes}:lease=false"))
    );
    assert_eq!(h.tcpc.role_writes.lock().len(), role_writes + 1);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::FORCE_OPEN));
    assert_eq!(count_events(&h.tcpc, "detached"), 0);

    // After a stale `120ms` idle window, `recover_from_reset` refreshed the `tErrorRecovery` hold
    // so `set_enabled(true)` still waits the full `tErrorRecovery` (`100ms`).
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(!h.advance(DEFAULT_T_ERROR_RECOVERY - ONE_MS));
    assert!(h.tcpc.is_disabled());
    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());

    // A failed `FORCE_OPEN` rewrite on a disabled port returns `Err` and increments
    // `disable_failure_count`.
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);

    // On an enabled port, a failed `ROLE_CONTROL` rewrite returns `Err` and increments
    // `enable_failure_count`.
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.advance(DEFAULT_T_ERROR_RECOVERY);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
}

/// Verifies that re-enabling right after a disable keeps CC open until `tErrorRecovery` has
/// elapsed, and that `handle_cc_status` calls while disabled (including during `tErrorRecovery`)
/// return immediately and release their wake lease rather than queueing behind `enable_port`.
#[fuchsia::test]
fn test_enable_holds_cc_open_for_error_recovery() {
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let one_ms = fasync::MonotonicDuration::from_millis(1);
    let error_recovery =
        fasync::MonotonicDuration::from_nanos(DEFAULT_T_ERROR_RECOVERY.into_nanos());
    let tcpc = FakeTcpc::new_with_port(
        TypecPort::new(scope.to_handle())
            .with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_discharge_timeout(zx::BootDuration::INFINITE),
        OPEN,
    );
    tcpc.set_vsafe0v(false);

    let mut disable = pin!(tcpc.set_enabled(false, None));
    assert_matches!(exec.run_until_stalled(&mut disable), Poll::Ready(Ok(())));
    let role_writes = tcpc.role_writes.lock().len();
    let unattached = tcpc.unattached_count.load(Ordering::SeqCst);
    tcpc.discharge_writes.lock().clear();

    let mut enable = pin!(tcpc.set_enabled(true, None));
    assert!(exec.run_until_stalled(&mut enable).is_pending());

    // A `CC_STATUS` alert while `enable_port` is sleeping in `tErrorRecovery` returns immediately
    // without queueing behind `enable_port`.
    let (cc_lease, cc_observer) = zx::EventPair::create();
    {
        let mut cc_during_hold = pin!(tcpc.handle_cc_status(Some(cc_lease)));
        assert_matches!(exec.run_until_stalled(&mut cc_during_hold), Poll::Ready(Ok(())));
    }
    assert!(is_lease_closed(&cc_observer));

    let _ = exec.run_until_stalled(&mut pin!(futures::future::pending::<()>()));
    exec.set_fake_time(exec.now() + error_recovery - one_ms);
    assert!(!exec.wake_expired_timers());
    assert!(exec.run_until_stalled(&mut enable).is_pending());
    assert!(tcpc.is_disabled());
    assert_eq!(tcpc.role_writes.lock().len(), role_writes);

    exec.set_fake_time(exec.now() + one_ms);
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!tcpc.is_disabled());
    assert_eq!(tcpc.role_writes.lock().last(), Some(&RoleControl::STATIC_RD));
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached + 1);
    assert_eq!(*tcpc.discharge_writes.lock(), vec![false]);
}

/// Verifies that register-reset recovery during a Sink session preserves live VBUS (skipping
/// `DisableSinkVbus` and clearing any prior unconfirmed-enabled discharge without arming
/// discharge), re-opens the sink path on re-attach, and that `set_enabled(false)` clears Sink
/// unconfirmed-enabled discharge too.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_during_sink_session() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    let role_writes = tcpc.role_writes.lock().len();

    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.recover_from_reset(None).await.unwrap();
    assert_eq!(count_events(&tcpc, "detached"), 1);
    assert_eq!(tcpc.discharge_writes.lock().last(), Some(&false));
    assert_eq!(*tcpc.sink_writes.lock(), vec![false, true]);
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Unknown);
    assert_eq!(tcpc.role_writes.lock().len(), role_writes + 1);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.reset_recovery_count, 1);

    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(*tcpc.sink_writes.lock(), vec![false, true, true]);
    assert_eq!(
        tcpc.port.state.lock().runner.hw.vbus_sink,
        PowerPathState::Enabled { confirmed: true }
    );

    // A prior unconfirmed-enabled discharge held into `Attached.SNK` must disarm (never arm
    // `ForceDischarge` against live 5 V partner VBUS) across both `recover_from_reset` and
    // `set_enabled(false)`.
    let enter_attached_snk_with_disarm_failed = async |tcpc: &Arc<FakeTcpc>| {
        tcpc.set_vbus_level(VbusLevel::Gap);
        tcpc.set_cc(OPEN);
        tcpc.handle_vbus_change(None).await.unwrap();
        assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
        assert!(tcpc.is_vbus_discharge_armed());

        tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
        tcpc.set_vbus_level(VbusLevel::Present);
        settle_cc(tcpc, SNK_CC1).await;
        tcpc.fail_discharge_write.store(false, Ordering::SeqCst);
        assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
        assert!(tcpc.is_vbus_discharge_armed());
        tcpc.discharge_writes.lock().clear();
    };

    enter_attached_snk_with_disarm_failed(&tcpc).await;
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(*tcpc.discharge_writes.lock(), vec![false]);

    enter_attached_snk_with_disarm_failed(&tcpc).await;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(*tcpc.discharge_writes.lock(), vec![false]);
}

/// Verifies that `set_enabled(false)` reports `Disabled` with `Open` CC and no orientation or
/// accessory, ignores `CC_STATUS` and VBUS changes, exports `Disabled` to Inspect, and that
/// `set_enabled(true)` re-detects the partner.
#[fuchsia::test]
async fn test_disabled_state_and_reenable() {
    let scope = fasync::Scope::new();
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);

    let tcpc = FakeTcpc::new(&scope, snk_dbg);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::DebugAccessorySnk);
    assert_eq!(tcpc.accessory(), Some(Accessory::DebugAccessorySnk));

    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.cc_status(), CcStatus::default());
    assert_eq!(tcpc.orientation(), None);
    assert_eq!(tcpc.accessory(), None);
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), None);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);

    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        is_connected: false,
        last_updated_time_ns: AnyProperty,
        cc1_state: "Open",
        cc2_state: "Open",
        typec_state: "Disabled",
        active_debounce_direction: "none",
        attach_count: 1u64,
        disconnect_count: 1u64,
        debounce_cancelled_count: 0u64,
        vbus_discharge_armed: false,
        vbus_sink_enabled: false,
        role_control_synced: true,
        pending_timer: "none",
        rp_change_count: 0u64,
        sink_attach_failure_count: 0u64,
        source_attach_failure_count: 0u64,
        disable_failure_count: 0u64,
        enable_failure_count: 0u64,
        reset_recovery_count: 0u64,
    });

    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_disabled());
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::DebugAccessorySnk);
}

/// Verifies that a failed disable during `AttachWait.SNK` preserves the running debounce timer so
/// the partner's attach still completes without another CC interrupt.
#[fuchsia::test(logging = false)]
async fn test_disable_failure_in_attach_wait_preserves_debounce() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;

    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);

    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);
}

/// Verifies that VBUS discharge armed before disable still disarms and notifies `on_vsafe0v` when
/// `handle_vbus_change` observes `vSafe0V` while the port is `Disabled` (or immediately from
/// `set_enabled(false)` when VBUS is already at `vSafe0V`).
#[fuchsia::test]
async fn test_disable_allows_armed_discharge_to_finish_at_vsafe0v() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, OPEN).await;
    assert!(tcpc.is_vbus_discharge_armed());
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.events.lock().clear();
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(*tcpc.events.lock(), vec!["vsafe0v:lease=false"]);

    // Disabling with discharge already armed and VBUS already at `vSafe0V` spawns the `vSafe0V`
    // timer directly without needing a separate VBUS alert.
    tcpc.set_enabled(true, None).await.unwrap();
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, OPEN).await;
    assert!(tcpc.is_vbus_discharge_armed());
    tcpc.set_vsafe0v(true);
    tcpc.events.lock().clear();
    tcpc.set_enabled(false, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_discharge_armed());
    assert!(tcpc.events.lock().contains(&"vsafe0v:lease=false".to_string()));
}

/// Verifies that when `set_enabled(false)` fails `FORCE_OPEN` during a `vSafe0V` debounce in
/// `Unattached`, rollback preserves the remaining countdown and upgrades to the caller's wake
/// lease until `on_vsafe0v` runs.
#[fuchsia::test(logging = false)]
fn test_disable_failure_preserves_vsafe0v_timer_when_discharge_armed() {
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(15);
    const ELAPSED: zx::BootDuration = zx::BootDuration::from_millis(5);
    const REMAINING: zx::BootDuration =
        zx::BootDuration::from_nanos(VSAFE0V_DEBOUNCE.into_nanos() - ELAPSED.into_nanos());

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_vsafe0v_debounce(VSAFE0V_DEBOUNCE));
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "vsafe0v");
    h.tcpc.events.lock().clear();

    assert!(!h.advance(ELAPSED));
    let (lease, observer) = zx::EventPair::create();
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, Some(lease)).await }).is_err());
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    assert!(!h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "vsafe0v");
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(REMAINING);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.events.lock().contains(&"vsafe0v:lease=true".to_string()));
    assert!(is_lease_closed(&observer));
}

/// Verifies that when `set_enabled(false)` fails `FORCE_OPEN` in `Attached.SNK` right as the Source
/// partner unplugs, the port remains in `Attached.SNK` until `handle_vbus_change` detaches on VBUS
/// loss (closing the sink path and arming residual discharge).
#[fuchsia::test(logging = false)]
async fn test_disable_failure_on_sink_unplug_waits_for_vbus_loss_detach() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(
        tcpc.port.state.lock().runner.hw.vbus_sink,
        PowerPathState::Enabled { confirmed: true }
    );

    tcpc.set_cc(OPEN);
    tcpc.set_vbus_present(false);
    tcpc.set_vsafe0v(false);
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Disabled);
    assert_eq!(*tcpc.sink_writes.lock(), vec![false, true, false]);
    assert!(tcpc.is_vbus_discharge_armed());
}

/// Verifies that a failed `set_enabled(false)` on a held Sink (`AttachWait.SNK`) leaves the held
/// Sink state and its open sink path untouched without arming VBUS discharge.
#[fuchsia::test(logging = false)]
async fn test_disable_failure_preserves_held_sink_open_path_on_live_vbus() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    tcpc.fail_attach.store(true, Ordering::SeqCst);
    settle_cc(&tcpc, SNK_CC1).await;
    tcpc.fail_attach.store(false, Ordering::SeqCst);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(
        tcpc.port.state.lock().runner.hw.vbus_sink,
        PowerPathState::Enabled { confirmed: true }
    );

    tcpc.set_vbus_level(VbusLevel::Present);
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    tcpc.fail_role_write.store(false, Ordering::SeqCst);

    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert_eq!(
        tcpc.port.state.lock().runner.hw.vbus_sink,
        PowerPathState::Enabled { confirmed: true }
    );
    assert!(!tcpc.is_vbus_discharge_armed());
}

/// Verifies that disabling an `Attached.SRC` session detaches the partner, arms bounded residual
/// VBUS discharge when VBUS has not yet decayed to `vSafe0V`, and stops discharge on timeout.
#[fuchsia::test(logging = false)]
fn test_disable_from_attached_source_discharges_residual_vbus() {
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(80);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.discharge_writes.lock().clear();

    // Residual VBUS remains above `vSafe0V` right after `on_partner_detached` stops sourcing.
    h.tcpc.set_vsafe0v(false);
    let (lease, observer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, Some(lease)).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(*h.tcpc.discharge_writes.lock(), vec![true]);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "discharge_timeout");
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(*h.tcpc.discharge_writes.lock(), vec![true, false]);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 1);
    assert!(is_lease_closed(&observer));
}

/// Verifies that a failed `set_enabled(false)` from `Attached.SRC` detaches to stop VBUS, holds
/// the Sink in `AttachWait.SRC` without re-sourcing once `vSafe0V` arrives, and requires a CC
/// change (or retried disable) before re-attaching.
#[fuchsia::test(logging = false)]
async fn test_disable_failure_from_attached_source_holds_partner_without_resourcing() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.discharge_writes.lock().clear();
    let unattached = tcpc.unattached_count.load(Ordering::SeqCst);

    // Residual VBUS remains above `vSafe0V` after `on_partner_detached` stops our Source supply.
    tcpc.set_vsafe0v(false);
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.wait_for_debounce().await;

    assert!(!tcpc.is_disabled());
    assert!(!tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert_eq!(count_events(&tcpc, "port_enabling"), 0);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(*tcpc.discharge_writes.lock(), vec![true]);

    // Once VBUS bleeds to `vSafe0V`, discharge stops cleanly while the Sink stays held so Source
    // VBUS never turns back on.
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.port.state.lock().machine.is_partner_held());
    assert!(!tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(*tcpc.discharge_writes.lock(), vec![true, false]);

    // Duplicate `SRC_CC1` alerts stay held; replugging (`OPEN -> SRC_CC1`) attaches again.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that `recover_from_reset` from `Attached.SRC` (and while `Disabled` with an armed
/// residual discharge) re-arms VBUS discharge across the register reset so a still-present Sink
/// partner re-attaches once VBUS bleeds to `vSafe0V`.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_from_attached_source_discharges_residual_vbus() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.discharge_writes.lock().clear();

    tcpc.set_vsafe0v(false);
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(count_events(&tcpc, "detached"), 1);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.reset_recovery_count, 1);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(*tcpc.discharge_writes.lock(), vec![true]);

    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(*tcpc.discharge_writes.lock(), vec![true, false]);

    // If disabled from `Attached.SRC` with discharge armed and a register reset occurs before
    // `vSafe0V`, `recover_from_reset` re-arms discharge while keeping `FORCE_OPEN`.
    tcpc.set_vsafe0v(false);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_vbus_discharge_armed());
    tcpc.discharge_writes.lock().clear();
    tcpc.recover_from_reset(None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(*tcpc.discharge_writes.lock(), vec![true]);
}

/// Verifies that `set_enabled`, `recover_from_reset`, and VBUS alerts queued behind an in-flight
/// callback execute sequentially in FIFO order on the port actor.
#[fuchsia::test(logging = false)]
async fn test_queued_lifecycle_and_vbus_commands_run_in_fifo_order() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, SNK_CC1);

    let (attach_hold, attach_started_rx) = tcpc.attach.arm().await;
    let mut attach_fut = pin!(tcpc.sync_initial_state(None));
    poll_until_oneshot(attach_fut.as_mut(), attach_started_rx).await;

    // Queue `Vbus -> SetEnabled(false) -> Vbus -> SetEnabled(true) -> Vbus -> RecoverFromReset ->
    // Vbus` behind the in-flight `on_partner_attached` callback.
    let mut vbus0 = pin!(tcpc.handle_vbus_change(None));
    let mut disable = pin!(tcpc.set_enabled(false, None));
    let mut vbus1 = pin!(tcpc.handle_vbus_change(None));
    let mut enable = pin!(tcpc.set_enabled(true, None));
    let mut vbus2 = pin!(tcpc.handle_vbus_change(None));
    let mut reset = pin!(tcpc.recover_from_reset(None));
    let mut vbus3 = pin!(tcpc.handle_vbus_change(None));
    assert!(poll!(&mut vbus0).is_pending());
    assert!(poll!(&mut disable).is_pending());
    assert!(poll!(&mut vbus1).is_pending());
    assert!(poll!(&mut enable).is_pending());
    assert!(poll!(&mut vbus2).is_pending());
    assert!(poll!(&mut reset).is_pending());
    assert!(poll!(&mut vbus3).is_pending());
    assert_eq!(tcpc.port.state.lock().runner.queue.len(), 7);

    drop(attach_hold);
    let (r0, r1, r2, r3, r4, r5, r6, r7) =
        futures::join!(attach_fut, vbus0, disable, vbus1, enable, vbus2, reset, vbus3);
    r0.unwrap();
    r1.unwrap();
    r2.unwrap();
    r3.unwrap();
    r4.unwrap();
    r5.unwrap();
    r6.unwrap();
    r7.unwrap();
    tcpc.wait_for_debounce().await;

    assert!(!tcpc.is_disabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(
        *tcpc.role_writes.lock(),
        vec![RoleControl::FORCE_OPEN, RoleControl::STATIC_RD, RoleControl::STATIC_RD]
    );
}

/// Verifies that disabling from `Attached.SRC` with residual VBUS and re-enabling right away keeps
/// VBUS discharge armed across `tErrorRecovery` and `AttachWait.SRC` so a still-present Sink
/// partner re-attaches once `vSafe0V` arrives without waiting on passive decay.
#[fuchsia::test]
fn test_disable_and_reenable_from_attached_source_keeps_discharge_until_vsafe0v() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(ERROR_RECOVERY));
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.tcpc.discharge_writes.lock().clear();

    h.tcpc.set_vsafe0v(false);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(*h.tcpc.discharge_writes.lock(), vec![true]);

    let tcpc = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    h.advance_to_expiry(ERROR_RECOVERY);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    h.advance(zx::BootDuration::ZERO);

    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(*h.tcpc.discharge_writes.lock(), vec![true]);

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(*h.tcpc.discharge_writes.lock(), vec![true, false]);
}

/// Verifies that when `set_enabled(true)` fails `STATIC_RD` during a `vSafe0V` debounce while
/// `Disabled`, error rollback preserves the remaining countdown and upgrades to the caller's wake
/// lease until `on_vsafe0v` runs.
#[fuchsia::test(logging = false)]
fn test_enable_failure_preserves_vsafe0v_timer_when_discharge_armed() {
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(15);
    const ELAPSED: zx::BootDuration = zx::BootDuration::from_millis(5);
    const REMAINING: zx::BootDuration =
        zx::BootDuration::from_nanos(VSAFE0V_DEBOUNCE.into_nanos() - ELAPSED.into_nanos());

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_vsafe0v_debounce(VSAFE0V_DEBOUNCE));
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    let disabled_updated_at = h.tcpc.port.state.lock().machine.telemetry.last_updated_time;

    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "vsafe0v");
    h.tcpc.events.lock().clear();

    assert!(!h.advance(ELAPSED));
    let (lease, observer) = zx::EventPair::create();
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(true, Some(lease)).await }).is_err());
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.last_updated_time, disabled_updated_at);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "vsafe0v");
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(REMAINING);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.events.lock().contains(&"vsafe0v:lease=true".to_string()));
    assert!(is_lease_closed(&observer));
}

/// Verifies that a controller relying on the default [`PortController::write_role_control`]
/// implementation rejects `set_enabled(false)` and stays enabled instead of silently reporting
/// `Disabled` while hardware still presents fixed `Rd`.
#[fuchsia::test(logging = false)]
async fn test_default_write_role_control_rejects_disable() {
    let scope = fasync::Scope::new();
    let minimal = Arc::new(MinimalTcpc {
        port: TypecPort::new(scope.to_handle()),
        cc: Mutex::new(OPEN),
        vsafe0v: AtomicBool::new(true),
    });
    minimal.sync_initial_state(None).await.unwrap();
    assert!(minimal.set_enabled(false, None).await.is_err());
    assert!(!minimal.is_disabled());
    assert_eq!(minimal.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(minimal.port.state.lock().machine.telemetry.disable_failure_count, 1);

    // `recover_from_reset` while enabled writes `STATIC_RD`, which succeeds on fixed-`Rd` hardware.
    minimal.recover_from_reset(None).await.unwrap();
    assert_eq!(minimal.port.state.lock().machine.telemetry.reset_recovery_count, 1);
}

/// Verifies that a `handle_vbus_change` alert arriving while `set_enabled(true)` sleeps in the
/// inline `tErrorRecovery` hold queues behind the hold, runs immediately once `tErrorRecovery`
/// expires, and hands its wake lease to the `vSafe0V` debounce timer.
#[fuchsia::test]
fn test_vbus_alert_queued_during_error_recovery_runs_after_hold() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_error_recovery(ERROR_RECOVERY).with_vsafe0v_debounce(VSAFE0V_DEBOUNCE)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());

    h.tcpc.set_vsafe0v(true);
    h.tcpc.events.lock().clear();
    let (vbus_lease, vbus_observer) = zx::EventPair::create();
    let tcpc_vbus = Arc::clone(&h.tcpc);
    let mut vbus = pin!(tcpc_vbus.handle_vbus_change(Some(vbus_lease)));
    assert!(h.exec.run_until_stalled(&mut vbus).is_pending());
    assert!(!is_lease_closed(&vbus_observer));

    h.advance(ERROR_RECOVERY - ONE_MS);
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(h.exec.run_until_stalled(&mut vbus).is_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&vbus_observer));

    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert_matches!(h.exec.run_until_stalled(&mut vbus), Poll::Ready(Ok(())));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "vsafe0v");
    assert!(!is_lease_closed(&vbus_observer));

    h.advance_to_expiry(VSAFE0V_DEBOUNCE);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.events.lock().contains(&"vsafe0v:lease=true".to_string()));
    assert!(is_lease_closed(&vbus_observer));
}

/// Verifies that `recover_from_reset` retries `write_role_control` once on a transient bus error,
/// and that if both writes fail it leaves the port in `Unattached.SNK` without resampling against
/// reset defaults until a caller retry succeeds.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_retries_transient_role_write_and_caller_retry() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    // A single transient `write_role_control` error succeeds on the internal retry.
    tcpc.fail_role_write_once.store(true, Ordering::SeqCst);
    tcpc.recover_from_reset(None).await.unwrap();
    assert_eq!(tcpc.port.state.lock().machine.telemetry.reset_recovery_count, 1);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 0);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    // Persistent `write_role_control` failure returns `Err` without resampling `CC_STATUS`, and a
    // subsequent caller retry restores `STATIC_RD` and re-attaches the partner.
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.reset_recovery_count, 1);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.recover_from_reset(None).await.unwrap();
    assert_eq!(tcpc.port.state.lock().machine.telemetry.reset_recovery_count, 2);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
}

/// Verifies that a failed `FORCE_OPEN` rewrite during `recover_from_reset` on a disabled port still
/// refreshes `disabled_at`, so a subsequent `set_enabled(true)` waits the full `tErrorRecovery`
/// hold after the controller reset briefly presented default terminations.
#[fuchsia::test(logging = false)]
fn test_recover_from_reset_failed_force_open_refreshes_error_recovery_hold() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);
    const STALE_ELAPSED: zx::BootDuration = zx::BootDuration::from_millis(40);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(ERROR_RECOVERY));
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    h.advance(STALE_ELAPSED);

    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);

    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());

    h.advance(ERROR_RECOVERY - ONE_MS);
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(h.tcpc.is_disabled());

    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
}

/// Verifies that `set_enabled(false)` retries `write_vbus_sink(false)` once on a transient error,
/// finishes `on_port_disabled` and propagates `Err` if both writes fail, and recovers `vbus_sink`
/// on a retried `set_enabled(false)`, `recover_from_reset`, or `handle_vbus_change`.
#[fuchsia::test(logging = false)]
async fn test_disable_sink_close_retries_and_recovers_on_vbus_alert() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.fail_sink_write_once.store(true, Ordering::SeqCst);
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Disabled);

    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.events.lock().clear();
    tcpc.fail_sink_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(count_events(&tcpc, "port_disabled"), 1);
    assert_eq!(
        tcpc.port.state.lock().runner.hw.vbus_sink,
        PowerPathState::Enabled { confirmed: false }
    );

    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(
        tcpc.port.state.lock().runner.hw.vbus_sink,
        PowerPathState::Enabled { confirmed: false }
    );
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Unknown);
    assert!(tcpc.handle_vbus_change(None).await.is_err());
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Unknown);

    tcpc.fail_sink_write.store(false, Ordering::SeqCst);
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Disabled);

    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.fail_sink_write.store(true, Ordering::SeqCst);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(
        tcpc.port.state.lock().runner.hw.vbus_sink,
        PowerPathState::Enabled { confirmed: false }
    );

    tcpc.fail_sink_write.store(false, Ordering::SeqCst);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Disabled);
}

/// Verifies that `set_enabled(false)` and `set_enabled(true)` called with `None` wake leases
/// preserve both the remaining countdown and the wake lease of an already-running `vSafe0V`
/// debounce timer, and that `recover_from_reset(None)` rescues a cancelled `vSafe0V` or
/// `discharge_timeout` timer's wake lease when discharge stays armed across the reset.
#[fuchsia::test(logging = false)]
fn test_lifecycle_transitions_preserve_active_vsafe0v_countdown_and_wake_lease() {
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(20);
    const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(80);
    const ELAPSED_BEFORE_DISABLE: zx::BootDuration = zx::BootDuration::from_millis(8);
    const ELAPSED_BEFORE_ENABLE: zx::BootDuration = zx::BootDuration::from_millis(7);
    const REMAINING: zx::BootDuration = zx::BootDuration::from_millis(5);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_vsafe0v_debounce(VSAFE0V_DEBOUNCE));
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    let (vbus_lease, vbus_observer) = zx::EventPair::create();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(Some(vbus_lease)).unwrap();
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "vsafe0v");

    h.advance(ELAPSED_BEFORE_DISABLE);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(!is_lease_closed(&vbus_observer));

    h.advance(ELAPSED_BEFORE_ENABLE);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    assert!(!is_lease_closed(&vbus_observer));

    h.tcpc.events.lock().clear();
    h.advance(REMAINING - ONE_MS);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(!is_lease_closed(&vbus_observer));

    h.advance_to_expiry(ONE_MS);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.events.lock().contains(&"vsafe0v:lease=true".to_string()));
    assert!(is_lease_closed(&vbus_observer));

    // Re-arm discharge and verify `recover_from_reset(None)` rescues the running `vSafe0V` timer's
    // wake lease when a transient `vSafe0V` read error during reset keeps discharge armed.
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());

    let (reset_lease, reset_observer) = zx::EventPair::create();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(Some(reset_lease)).unwrap();
    h.advance(ELAPSED_BEFORE_DISABLE);
    h.tcpc.set_vsafe0v_err_once("simulated reset-time vSafe0V read glitch");
    h.tcpc.events.lock().clear();

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "vsafe0v");
    assert!(!is_lease_closed(&reset_observer));

    h.advance_to_expiry(VSAFE0V_DEBOUNCE);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.events.lock().contains(&"vsafe0v:lease=true".to_string()));
    assert!(is_lease_closed(&reset_observer));
    drop(h);

    // Also verify `recover_from_reset(None)` rescues an active `discharge_timeout` timer's wake
    // lease when VBUS remains in `VbusLevel::Gap` across the reset.
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_vsafe0v_debounce(VSAFE0V_DEBOUNCE).with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    let (discharge_lease, discharge_observer) = zx::EventPair::create();
    h.tcpc.set_vbus_level(VbusLevel::Gap);
    h.sync(Some(discharge_lease)).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "discharge_timeout");
    assert!(!is_lease_closed(&discharge_observer));

    h.tcpc.events.lock().clear();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "discharge_timeout");
    assert!(
        h.tcpc
            .events
            .lock()
            .iter()
            .any(|e| e.starts_with("port_reset:") && e.ends_with(":lease=true"))
    );
    assert!(!is_lease_closed(&discharge_observer));

    h.tcpc.events.lock().clear();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(VSAFE0V_DEBOUNCE);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.events.lock().contains(&"vsafe0v:lease=true".to_string()));
    assert!(is_lease_closed(&discharge_observer));
}

/// Verifies that disabling a Sink under an external 5 V supply that ignores CC open closes the sink
/// path via `write_vbus_sink(false)` without arming `write_vbus_discharge(true)`.
#[fuchsia::test]
async fn test_disable_sink_under_external_supply_closes_sink_without_force_discharge() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.sink_writes.lock().clear();
    tcpc.discharge_writes.lock().clear();
    tcpc.set_vbus_level(VbusLevel::Present);
    tcpc.set_enabled(false, None).await.unwrap();

    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(*tcpc.sink_writes.lock(), vec![false]);
    assert_eq!(*tcpc.hw_sink.lock(), Some(false));
    assert!(!tcpc.discharge_writes.lock().contains(&true));
    assert!(!tcpc.is_vbus_discharge_armed());
}

/// Verifies that `recover_from_reset` invokes `on_port_reset` before `write_vbus_discharge` or
/// `write_role_control`, so a driver reset handler clears bus/fault gates first.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_runs_on_port_reset_before_power_writes() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;

    tcpc.fail_discharge_until_port_reset.store(true, Ordering::SeqCst);
    tcpc.discharge_writes.lock().clear();
    tcpc.events.lock().clear();
    tcpc.recover_from_reset(None).await.unwrap();

    assert_eq!(count_events(&tcpc, "port_reset"), 1);
    assert!(!tcpc.fail_discharge_until_port_reset.load(Ordering::SeqCst));
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_discharge, PowerPathState::Disabled);
    assert_eq!(*tcpc.discharge_writes.lock(), vec![false]);
    assert_eq!(tcpc.role_writes.lock().last(), Some(&RoleControl::STATIC_RD));

    // When VBUS discharge must re-arm for residual VBUS, `on_port_reset` also clears the gate first.
    tcpc.wait_for_debounce().await;
    settle_cc(&tcpc, OPEN).await;
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.set_vsafe0v(false);
    tcpc.fail_discharge_until_port_reset.store(true, Ordering::SeqCst);
    tcpc.discharge_writes.lock().clear();
    tcpc.recover_from_reset(None).await.unwrap();

    assert_eq!(
        tcpc.port.state.lock().runner.hw.vbus_discharge,
        PowerPathState::Enabled { confirmed: true }
    );
    assert_eq!(*tcpc.discharge_writes.lock(), vec![true]);
}

/// Verifies that a DRP controller that re-applies `RoleControl::DRP_RD` inside `on_unattached`
/// preserves autonomous toggling across `set_enabled(true)` and `recover_from_reset`.
#[fuchsia::test]
async fn test_drp_reapplies_toggle_role_in_on_unattached_across_enable_and_reset() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    tcpc.reapply_drp_in_unattached.store(true, Ordering::SeqCst);

    // 1. `set_enabled(true)` writes `STATIC_RD`, then `on_unattached` restores `DRP_RD`, and a
    //    Sink partner (`SRC_CC1`) attaches.
    tcpc.set_enabled(false, None).await.unwrap();
    tcpc.role_writes.lock().clear();
    tcpc.set_cc(SRC_CC1);
    tcpc.set_vsafe0v(true);
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(*tcpc.role_writes.lock(), vec![RoleControl::STATIC_RD, RoleControl::DRP_RD]);
    assert_eq!(*tcpc.hw_role.lock(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    // 2. `recover_from_reset` writes `STATIC_RD`, then `on_unattached` restores `DRP_RD`, and the
    //    Sink partner still re-attaches.
    tcpc.role_writes.lock().clear();
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(*tcpc.role_writes.lock(), vec![RoleControl::STATIC_RD, RoleControl::DRP_RD]);
    assert_eq!(*tcpc.hw_role.lock(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that a failed `ROLE_CONTROL` rewrite on `recover_from_reset` leaves
/// `is_role_control_synced() == false`, blocks CC decoding in `sample_attachable_role` and
/// `handle_cc_status`, records `role_control_synced: false` in Inspect, and self-heals on a
/// subsequent CC alert, VBUS alert, or lifecycle retry.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_unsynced_role_blocks_cc_decode_and_self_heals() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(*tcpc.hw_role.lock(), None);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        role_control_synced: false,
    });

    // Neither `sample_attachable_role` nor `handle_cc_status` decodes `CC_STATUS` against unknown
    // power-on terminations while rewriting `ROLE_CONTROL` still fails.
    let cc_reads = tcpc.cc_read_count.load(Ordering::SeqCst);
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), None);
    assert_eq!(tcpc.cc_read_count.load(Ordering::SeqCst), cc_reads);
    assert!(tcpc.handle_cc_status(None).await.is_err());
    assert_eq!(tcpc.cc_read_count.load(Ordering::SeqCst), cc_reads);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    // Once `ROLE_CONTROL` writes succeed again, a VBUS alert self-heals `ROLE_CONTROL`, flips
    // `is_role_control_synced()` back to `true`, and detects the Sink partner.
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_role_control_synced());
    assert_eq!(*tcpc.hw_role.lock(), Some(RoleControl::STATIC_RD));
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    // Also verify disabled reset failure rejects `handle_cc_status` fast-path skip and self-heals
    // `FORCE_OPEN` on the next `handle_cc_status`.
    tcpc.set_enabled(false, None).await.unwrap();
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(*tcpc.hw_role.lock(), None);

    let cc_reads = tcpc.cc_read_count.load(Ordering::SeqCst);
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(*tcpc.hw_role.lock(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.cc_read_count.load(Ordering::SeqCst), cc_reads);
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);

    // Disabled `set_enabled(false)` no-op self-heals `FORCE_OPEN`.
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(*tcpc.hw_role.lock(), None);
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(*tcpc.hw_role.lock(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);

    // Re-enable and verify enabled `handle_cc_status` self-heals `STATIC_RD`, invokes
    // `on_unattached`, and decodes CC to re-attach the Sink partner.
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    let unattached_before = tcpc.unattached_count.load(Ordering::SeqCst);
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_role_control_synced());
    assert_eq!(*tcpc.hw_role.lock(), Some(RoleControl::STATIC_RD));
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached_before + 1);
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    // Enabled `set_enabled(true)` no-op self-heals `STATIC_RD` after an unsynced reset with
    // residual VBUS, enters `Unattached`, and preserves `vSafe0V` disarm.
    tcpc.set_vbus_level(VbusLevel::Gap);
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.events.lock().clear();
    let unattached_before = tcpc.unattached_count.load(Ordering::SeqCst);
    tcpc.set_cc(OPEN);
    tcpc.set_vbus_level(VbusLevel::Safe0V);
    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_role_control_synced());
    assert_eq!(*tcpc.hw_role.lock(), Some(RoleControl::STATIC_RD));
    assert_eq!(tcpc.unattached_count.load(Ordering::SeqCst), unattached_before + 1);
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(count_events(&tcpc, "vsafe0v"), 1);
}

/// Verifies that queueing `set_enabled(false)` while `set_enabled(true)` holds `tErrorRecovery`
/// preserves FIFO order, pairs `on_port_enabling` before `on_port_disabled`, leaves the port
/// disabled with `FORCE_OPEN`, and clears `pending_timer` from `"error_recovery"` to `"none"`.
#[fuchsia::test]
fn test_disable_queued_during_error_recovery_pairs_enabling_and_disabled() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    let mut h = FakeTimeHarness::new(SNK_CC1, |port| port.with_error_recovery(ERROR_RECOVERY));
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    h.tcpc.events.lock().clear();

    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");

    let tcpc_disable = Arc::clone(&h.tcpc);
    let mut disable = pin!(tcpc_disable.set_enabled(false, None));
    assert!(h.exec.run_until_stalled(&mut disable).is_pending());

    assert!(!h.advance(ERROR_RECOVERY - ONE_MS));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");
    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert_matches!(h.exec.run_until_stalled(&mut disable), Poll::Ready(Ok(())));

    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert_eq!(*h.tcpc.hw_role.lock(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(
        *h.tcpc.events.lock(),
        vec![
            "port_enabling:lease=false".to_string(),
            format!(
                "port_disabled:{:?}:{:?}:lease=false",
                DisableReason::Requested { detached_partner: false },
                Some(RoleControl::FORCE_OPEN)
            ),
        ]
    );
    h.cancel_scope();
}

/// Verifies that cancelling the port's scope mid-`tErrorRecovery` hold clears `pending_timer` from
/// `"error_recovery"` to `"none"`, wakes `wait_for_debounce`, fails `set_enabled(true)`, and keeps
/// the port disabled and idle.
#[fuchsia::test]
fn test_scope_cancel_during_error_recovery_hold_clears_state_and_wakes_idle() {
    let mut h =
        FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(DEFAULT_T_ERROR_RECOVERY));
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();

    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    let tcpc_idle = Arc::clone(&h.tcpc);
    let mut idle = pin!(tcpc_idle.wait_for_debounce());
    assert!(h.exec.run_until_stalled(&mut idle).is_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");

    h.cancel_scope();
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Err(_)));
    assert_matches!(h.exec.run_until_stalled(&mut idle), Poll::Ready(()));
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert!(!h.tcpc.is_busy());
    assert!(h.tcpc.is_disabled());
}

/// Verifies that a failed `set_enabled(false)` during an active `tSRCDisconnect` debounce resets
/// to `Unattached` rather than holding stale committed `Rd` in `AttachWait.SRC`, so a
/// same-orientation replug attaches cleanly instead of being absorbed.
#[fuchsia::test(logging = false)]
fn test_disable_failure_during_source_disconnect_debounce_allows_same_orientation_replug() {
    const SRC_DISCONNECT: zx::BootDuration = zx::BootDuration::from_millis(15);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_src_disconnect(SRC_DISCONNECT));
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "disconnect");
    h.tcpc.events.lock().clear();
    let unattached = h.tcpc.unattached_count.load(Ordering::SeqCst);

    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);

    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.port.state.lock().machine.is_partner_held());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "none");
    assert_eq!(h.tcpc.unattached_count.load(Ordering::SeqCst), unattached + 1);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.disconnect_count, 1);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.debounce_cancelled_count, 1);
    assert_eq!(*h.tcpc.events.lock(), vec!["detached:lease=false"]);

    // Same-orientation replug without an intervening `OPEN` alert re-attaches cleanly.
    h.tcpc.events.lock().clear();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(zx::BootDuration::ZERO);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(*h.tcpc.events.lock(), vec!["attached:Source:lease=false"]);
}

/// Verifies that a wake lease passed to `set_enabled(true, Some(lease))` stays open across the
/// `tErrorRecovery` hold and reaches `on_port_enabling` and re-sampled attach callbacks.
#[fuchsia::test]
fn test_enable_wake_lease_survives_error_recovery_hold_and_reaches_callbacks() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(50);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_cc_debounce(CC_DEBOUNCE).with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
    });
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();

    h.tcpc.set_cc(SNK_CC1);
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.events.lock().clear();

    let (lease, observer) = zx::EventPair::create();
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, Some(lease)));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&observer));

    assert!(!h.advance(DEFAULT_T_ERROR_RECOVERY - ONE_MS));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "cc_attach");
    assert_eq!(*h.tcpc.events.lock(), vec!["port_enabling:lease=true"]);
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(*h.tcpc.events.lock(), vec!["port_enabling:lease=true", "attached:Sink:lease=true"]);
    assert!(is_lease_closed(&observer));
}

/// Verifies that a wake lease passed to `recover_from_reset(Some(lease))` reaches `on_partner_detached`,
/// `on_port_reset`, and post-reset re-attach timers on an enabled port, as well as `on_port_reset`
/// on a disabled port.
#[fuchsia::test]
fn test_recover_from_reset_forwards_wake_lease_to_callbacks() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_cc_debounce(CC_DEBOUNCE));
    h.sync(None).unwrap();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    h.tcpc.events.lock().clear();

    let (lease, observer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(Some(lease)).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.port.state.lock().pending_timer(), "cc_attach");
    assert!(!is_lease_closed(&observer));
    {
        let events = h.tcpc.events.lock();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], "detached:lease=true");
        assert!(events[1].starts_with("port_reset:") && events[1].ends_with(":lease=true"));
    }

    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(h.tcpc.events.lock().contains(&"attached:Sink:lease=true".to_string()));
    assert!(is_lease_closed(&observer));

    // Also verify `recover_from_reset(Some(lease))` forwards its lease to `on_port_reset` while
    // disabled and drops it once recovery completes.
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    h.tcpc.events.lock().clear();

    let (disabled_lease, disabled_observer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(Some(disabled_lease)).await }).unwrap();
    assert!(h.tcpc.is_disabled());
    assert!(
        h.tcpc
            .events
            .lock()
            .iter()
            .any(|e| e.starts_with("port_reset:") && e.ends_with(":lease=true"))
    );
    assert!(is_lease_closed(&disabled_observer));
}

/// Verifies that an already-disabled `set_enabled(false)` retry still closes an unconfirmed sink
/// path even if resynchronizing `ROLE_CONTROL::FORCE_OPEN` fails.
#[fuchsia::test(logging = false)]
async fn test_disabled_retry_closes_sink_even_when_role_sync_fails() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    tcpc.set_enabled(false, None).await.unwrap();

    // Simulate a disabled controller reset where both `FORCE_OPEN` and `DisableSinkVbus` fail.
    tcpc.fail_role_write.store(true, Ordering::SeqCst);
    tcpc.fail_sink_write.store(true, Ordering::SeqCst);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Unknown);
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disable_failure_count, 1);

    // Even while `FORCE_OPEN` continues failing, retrying `set_enabled(false)` closes `vbus_sink`.
    tcpc.fail_sink_write.store(false, Ordering::SeqCst);
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.port.state.lock().machine.telemetry.disable_failure_count, 2);
    assert_eq!(tcpc.port.state.lock().runner.hw.vbus_sink, PowerPathState::Disabled);
    assert_eq!(*tcpc.hw_sink.lock(), Some(false));

    tcpc.fail_role_write.store(false, Ordering::SeqCst);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(*tcpc.hw_role.lock(), Some(RoleControl::FORCE_OPEN));
}
