// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use crate::timer::{DeadlineSlot, DetectionRetrySlot, TimerKind};

/// Verifies that disabling a port attached as a Sink drops the data role and closes the sink path,
/// forces `ROLE_CONTROL` open before `on_port_disabled`, reports `Disabled`, and is idempotent.
#[fuchsia::test]
async fn test_disable_tears_down_sink_session() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    let (lease, _lease_peer) = zx::EventPair::create();
    tcpc.set_enabled(false, Some(lease)).await.unwrap();
    assert!(tcpc.is_disabled());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.sink_writes(), vec![false, true, false]);
    assert_eq!(tcpc.role_writes().last(), Some(&RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.telemetry().disconnect_count, 1);
    let events = tcpc.events();
    let detached =
        events.iter().position(|e| *e == CallbackEvent::Detached { lease: true }).unwrap();
    let disabled = events
        .iter()
        .position(|e| {
            *e == CallbackEvent::PortDisabled {
                reason: DisableReason::Requested { detached_partner: true },
                role: Some(RoleControl::FORCE_OPEN),
                lease: true,
            }
        })
        .unwrap();
    assert!(detached < disabled);

    // Disabling again does not rewrite `ROLE_CONTROL` or re-run the hook.
    let role_writes = tcpc.role_writes().len();
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(tcpc.role_writes().len(), role_writes);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortDisabled { .. }), 1);
}

/// Verifies that disabling a port attached as a Source cuts VBUS before dropping the data role
/// (USB Type-C R2.5 §4.5.2.2.9.2), forces `ROLE_CONTROL` open before `on_port_disabled`, reports
/// `Disabled`, and is idempotent.
#[fuchsia::test]
async fn test_disable_tears_down_source_session() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    let (lease, _lease_peer) = zx::EventPair::create();
    tcpc.set_enabled(false, Some(lease)).await.unwrap();
    assert!(tcpc.is_disabled());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.hw().source_enabled_at_detach, Some(false));
    assert_eq!(tcpc.source_writes(), vec![false, true, false]);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.telemetry().disconnect_count, 1);
    let events = tcpc.events();
    let detached =
        events.iter().position(|e| *e == CallbackEvent::Detached { lease: true }).unwrap();
    let disabled = events
        .iter()
        .position(|e| {
            *e == CallbackEvent::PortDisabled {
                reason: DisableReason::Requested { detached_partner: true },
                role: Some(RoleControl::FORCE_OPEN),
                lease: true,
            }
        })
        .unwrap();
    assert!(detached < disabled);

    // Disabling again does not rewrite `ROLE_CONTROL` or re-run the hook.
    let role_writes = tcpc.role_writes().len();
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(tcpc.role_writes().len(), role_writes);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortDisabled { .. }), 1);
}

/// Verifies that CC changes are ignored while disabled, and that re-enabling invokes
/// `on_port_enabling`, restores the `PortType`'s `ROLE_CONTROL`, stops VBUS discharge, invokes
/// `on_unattached`, resumes DRP toggling, and re-samples `CC_STATUS` to detect a still-present
/// partner.
#[fuchsia::test]
async fn test_enable_restores_role_control_and_redetects() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(
        tcpc.events(),
        vec![CallbackEvent::PortDisabled {
            reason: DisableReason::Requested { detached_partner: false },
            role: Some(RoleControl::FORCE_OPEN),
            lease: false,
        }]
    );

    // Re-enabling with `Open` CC restores `DRP_RD` and starts toggling.
    let unattached = tcpc.hw().unattached_count;
    let toggles = tcpc.hw().toggle_count;
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_disabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 1);
    assert_eq!(tcpc.hw().unattached_count, unattached + 1);
    assert_eq!(tcpc.discharge_writes().last(), Some(&false));
    assert_eq!(tcpc.role_writes().last(), Some(&RoleControl::DRP_RD));
    assert_eq!(tcpc.hw().toggle_count, toggles + 1);

    // Re-enabling with a partner asserted while disabled re-samples `CC_STATUS` and attaches.
    tcpc.set_enabled(false, None).await.unwrap();
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Attached { .. }), 0);

    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.role_control(), Some(SINK_CC1_RD));

    // Enabling an enabled port is a no-op.
    tcpc.clear_events();
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(tcpc.events().is_empty());
}

/// Verifies that a failed `FORCE_OPEN` write while disabling a non-Source session leaves the Sink
/// session uninterrupted in place (no detach, `on_unattached`, `on_port_enabling`, or sink-path
/// rewrite), increments `disable_failure_count`, and returns the error.
#[fuchsia::test(logging = false)]
async fn test_disable_failure_preserves_sink_session() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.sink_writes(), vec![false, true]);
    let unattached = tcpc.hw().unattached_count;

    let (lease, _lease_peer) = zx::EventPair::create();
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(false, Some(lease)).await.is_err());
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.wait_for_debounce().await;

    assert!(!tcpc.is_disabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.hw().unattached_count, unattached);
    assert_eq!(tcpc.sink_writes(), vec![false, true]);
    assert_eq!(tcpc.telemetry().disconnect_count, 0);
    assert_eq!(tcpc.telemetry().disable_failure_count, 1);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Detached { .. }), 0);
    tcpc.assert_event_count(
        |e| matches!(e, CallbackEvent::Attached { role: PowerRole::Sink, .. }),
        1,
    );
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortDisabled { .. }), 0);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 0);
}

/// Verifies that when `FORCE_OPEN` fails during `Attached.SRC`, `cut_sourced_power` and
/// `on_partner_detached` stop VBUS and hold the partner in `AttachWait.SRC` without resampling,
/// re-sourcing VBUS, or issuing `Look4Connection` against stale terminations.
#[fuchsia::test(logging = false)]
async fn test_source_disable_failure_holds_partner_without_cc_resample() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    let unattached = tcpc.hw().unattached_count;
    let cc_reads = tcpc.hw().cc_read_count;
    let toggles = tcpc.hw().toggle_count;

    tcpc.hw().faults.role_write = Fault::Once;
    tcpc.hw().faults.cc_read = Fault::Once;
    assert!(tcpc.set_enabled(false, None).await.is_err());

    assert!(!tcpc.is_disabled());
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert_eq!(tcpc.role_control(), Some(RESOLVED_SRC));
    assert_eq!(tcpc.hw().unattached_count, unattached);
    assert_eq!(tcpc.hw().cc_read_count, cc_reads);
    assert_eq!(tcpc.hw().toggle_count, toggles);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Detached { .. }), 1);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 0);

    // Confirm the one-shot CC error went unread; moving through Open -> SRC_CC1 resumes DRP
    // toggling and re-attaches cleanly.
    assert_eq!(std::mem::take(&mut tcpc.hw().faults.cc_read), Fault::Once);
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.hw().unattached_count, unattached + 1);
    assert_eq!(tcpc.hw().toggle_count, toggles + 1);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 0);

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that a failed `ROLE_CONTROL` write while enabling re-quiesces via `on_port_disabled`
/// without cancelling an active residual VBUS discharge, increments `enable_failure_count`, leaves
/// the port disabled so the request can be retried, and propagates a `Look4Connection` failure.
#[fuchsia::test(logging = false)]
async fn test_enable_failure_stays_disabled() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.set_cc(OPEN);
    tcpc.set_vsafe0v(false);
    tcpc.clear_events();
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(
        tcpc.events(),
        vec![
            CallbackEvent::Detached { lease: false },
            CallbackEvent::PortDisabled {
                reason: DisableReason::Requested { detached_partner: true },
                role: Some(RoleControl::FORCE_OPEN),
                lease: false,
            },
        ]
    );

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_role_control_synced());
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(
        tcpc.events(),
        vec![
            CallbackEvent::Detached { lease: false },
            CallbackEvent::PortDisabled {
                reason: DisableReason::Requested { detached_partner: true },
                role: Some(RoleControl::FORCE_OPEN),
                lease: false,
            },
            CallbackEvent::PortEnabling { lease: false },
            CallbackEvent::PortDisabled {
                reason: DisableReason::EnableFailed,
                role: Some(RoleControl::FORCE_OPEN),
                lease: false,
            },
        ]
    );
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_disabled());
    assert!(tcpc.is_role_control_synced());
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));

    // A `Look4Connection` failure during re-enable propagates `Err` after restoring `DRP_RD`,
    // counts in `enable_failure_count`, and is retried by a follow-up `set_enabled(true)`.
    tcpc.set_enabled(false, None).await.unwrap();
    tcpc.hw().faults.look_for_connection = Fault::Always;
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(!tcpc.is_disabled());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(!tcpc.hw().toggling);
    assert_eq!(tcpc.telemetry().enable_failure_count, 2);
    tcpc.hw().faults.look_for_connection = Fault::Ok;

    let toggles_before_retry = tcpc.hw().toggle_count;
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(tcpc.hw().toggling);
    assert_eq!(tcpc.hw().toggle_count, toggles_before_retry + 1);
}

/// Verifies that register-reset recovery rewrites `ROLE_CONTROL` even when the recorded value
/// already matches `DRP_RD`, detaches a Source partner, stops VBUS sourcing before `on_port_reset`,
/// and resumes DRP toggling.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_rewrites_role_control() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;

    // Even in `Unattached` where `role_control()` is already `DRP_RD`, reset recovery rewrites
    // `DRP_RD`.
    let writes_before = tcpc.role_writes().len();
    tcpc.recover_from_reset(None).await.unwrap();
    assert_eq!(&tcpc.role_writes()[writes_before..], &[RoleControl::DRP_RD]);
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.clear_events();

    let role_writes = tcpc.role_writes().len();
    let toggles = tcpc.hw().toggle_count;
    let unattached = tcpc.hw().unattached_count;
    tcpc.set_cc(OPEN);
    tcpc.set_vsafe0v(true);
    let (lease, _lease_peer) = zx::EventPair::create();
    tcpc.recover_from_reset(Some(lease)).await.unwrap();
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.discharge_writes().last(), Some(&false));
    assert_eq!(tcpc.hw().toggle_count, toggles + 1);
    assert_eq!(tcpc.hw().unattached_count, unattached + 1);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.source_writes(), vec![false, false, true, false]);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Detached { lease: true }), 1);
    tcpc.assert_has_event(|e| {
        *e == CallbackEvent::PortReset { source: false, role_writes, lease: true }
    });
    assert_eq!(&tcpc.role_writes()[role_writes..], &[RoleControl::DRP_RD]);
    assert_eq!(tcpc.telemetry().disconnect_count, 1);

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that register-reset recovery when VBUS sourcing cannot be stopped runs
/// `on_partner_detached`, then `on_port_reset`, then disables the port (`on_port_disabled` with
/// `FORCE_OPEN` and no `on_unattached`).
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_with_stuck_source_disables_port() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    let role_writes = tcpc.role_writes().len();
    let unattached = tcpc.hw().unattached_count;
    tcpc.clear_events();
    tcpc.hw().faults.source_disable = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());

    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.hw().unattached_count, unattached);
    assert_eq!(
        tcpc.events(),
        vec![
            CallbackEvent::Detached { lease: false },
            CallbackEvent::PortReset { source: true, role_writes, lease: false },
            CallbackEvent::PortDisabled {
                reason: DisableReason::SourceStuck {
                    detached_partner: true,
                    vbus_source_enabled: true,
                    vconn_enabled: false,
                },
                role: Some(RoleControl::FORCE_OPEN),
                lease: false,
            },
        ]
    );
}

/// Verifies that a failed `ROLE_CONTROL` write during `set_enabled(true)` clears
/// `is_role_control_synced()` so neither a disabled `set_enabled(false)` no-op nor
/// `handle_cc_status` skips rewriting `FORCE_OPEN`.
#[fuchsia::test(logging = false)]
async fn test_enable_failure_clears_role_control_synced_and_resyncs() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_role_control_synced());

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_role_control_synced());

    // A subsequent `set_enabled(false)` resynchronizes `FORCE_OPEN` instead of returning early.
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.clear_role_writes();
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_writes(), vec![RoleControl::FORCE_OPEN]);

    // A CC alert after another failed `set_enabled(true)` avoids the disabled skip,
    // rewrites `FORCE_OPEN`, and skips `read_cc_status()` while remaining `Disabled`.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(!tcpc.is_role_control_synced());

    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.clear_role_writes();
    let cc_reads = tcpc.hw().cc_read_count;
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_writes(), vec![RoleControl::FORCE_OPEN]);
    assert_eq!(tcpc.hw().cc_read_count, cc_reads);
}

/// Verifies that register-reset recovery on a disabled port forces `ROLE_CONTROL` open again,
/// refreshes the `tErrorRecovery` hold, and propagates `ROLE_CONTROL` and `Look4Connection` write
/// failures while counting them in `disable_failure_count` / `enable_failure_count`.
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

    let role_writes = h.tcpc.role_writes().len();
    let sink_writes = h.tcpc.sink_writes().len();
    h.tcpc.clear_hw_writes();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert_eq!(
        h.tcpc.hw_writes(),
        vec![
            HwWrite::Source(false),
            HwWrite::Role(RoleControl::FORCE_OPEN),
            HwWrite::Sink(false),
            HwWrite::Discharge(false),
        ]
    );
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.test_state().disabled_at_set);
    assert_eq!(h.tcpc.cached_sink(), PowerPathState::Disabled);
    assert_eq!(h.tcpc.sink_writes().len(), sink_writes + 1);
    assert_eq!(h.tcpc.sink_writes().last(), Some(&false));
    h.tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortReset { .. }), 1);
    h.tcpc.assert_has_event(|e| {
        *e == CallbackEvent::PortReset { source: false, role_writes, lease: false }
    });
    assert_eq!(h.tcpc.role_writes().len(), role_writes + 1);
    assert_eq!(h.tcpc.role_writes().last(), Some(&RoleControl::FORCE_OPEN));
    h.tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Detached { .. }), 0);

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
    h.tcpc.hw().faults.role_write = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.telemetry().disable_failure_count, 1);

    // On an enabled port, a failed `ROLE_CONTROL` rewrite returns `Err` (without issuing
    // `Look4Connection`) and increments `enable_failure_count`, and a `Look4Connection` failure
    // also propagates `Err`.
    h.tcpc.hw().faults.role_write = Fault::Ok;
    h.advance(DEFAULT_T_ERROR_RECOVERY);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    let toggles = h.tcpc.hw().toggle_count;
    h.tcpc.hw().faults.role_write = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert_eq!(h.tcpc.telemetry().enable_failure_count, 1);
    assert_eq!(h.tcpc.hw().toggle_count, toggles);
    h.tcpc.hw().faults.role_write = Fault::Ok;

    h.tcpc.hw().faults.look_for_connection = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    assert_eq!(h.tcpc.telemetry().enable_failure_count, 2);
    h.tcpc.hw().faults.look_for_connection = Fault::Ok;
    h.cancel_scope();
}

/// Verifies that `recover_from_reset` retries `write_vbus_source(false)` after `on_port_reset`
/// when the pre-reset cut failed, and refuses to count `reset_recovery_count`, arm VBUS discharge,
/// or succeed when `write_vbus_source(false)` fails persistently on either an enabled or disabled
/// port.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_retries_vbus_source_cut_and_surfaces_persistent_failure() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;

    // 1. Pre-reset `write_vbus_source(false)` fails until `on_port_reset` restores controller
    // config; the post-hook retry succeeds and increments `reset_recovery_count`.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.set_cc(OPEN);
    tcpc.set_vsafe0v(true);
    tcpc.clear_events();
    tcpc.hw().faults.source_disable = Fault::UntilReset;
    tcpc.recover_from_reset(None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.telemetry().reset_recovery_count, 1);
    tcpc.assert_has_event(|e| matches!(e, CallbackEvent::PortReset { source: true, .. }));

    // 2. Persistent `write_vbus_source(false)` failure while enabled forces the port into
    // `Disabled(SourceStuck)` with `FORCE_OPEN` so `Rp` is removed from CC.
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.set_cc(OPEN);
    tcpc.set_vsafe0v(false);
    tcpc.clear_discharge_writes();
    tcpc.hw().faults.source_disable = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert!(!tcpc.discharge_writes().contains(&true));
    assert_eq!(tcpc.telemetry().reset_recovery_count, 1);
    assert_eq!(tcpc.telemetry().source_stuck_count, 1);

    // 3. Persistent `write_vbus_source(false)` failure on an already-disabled port with a stuck
    // VBUS source also returns `Err` and skips `reset_recovery_count`.
    tcpc.set_vsafe0v(true);
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().reset_recovery_count, 1);

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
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
    let tcpc = FakeTcpc::new_drp_with_config(
        &scope,
        TypecConfig::new()
            .with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_discharge_timeout(zx::BootDuration::INFINITE),
        OPEN,
    );
    tcpc.set_vsafe0v(false);

    let mut disable = pin!(tcpc.set_enabled(false, None));
    assert_matches!(exec.run_until_stalled(&mut disable), Poll::Ready(Ok(())));
    let role_writes = tcpc.role_writes().len();
    let unattached = tcpc.hw().unattached_count;
    tcpc.clear_discharge_writes();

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
    assert_eq!(tcpc.role_writes().len(), role_writes);

    exec.set_fake_time(exec.now() + one_ms);
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!tcpc.is_disabled());
    assert_eq!(tcpc.role_writes().last(), Some(&RoleControl::DRP_RD));
    assert_eq!(tcpc.hw().unattached_count, unattached + 1);
    assert_eq!(tcpc.discharge_writes(), vec![false]);
}

/// Verifies that disabling a Sink session does not discharge VBUS that the partner may still be
/// driving (e.g. an always-on charger), while disabling a Source session discharges its own VBUS.
#[fuchsia::test]
async fn test_disable_discharges_only_vbus_it_was_sourcing() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    tcpc.set_vsafe0v(false);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(!tcpc.is_vbus_discharge_armed());

    tcpc.set_cc(OPEN);
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.set_vsafe0v(false);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_vbus_discharge_armed());
}

/// Verifies that a disable whose OTG-off write keeps failing returns the error but leaves the port
/// disabled with CC open, since an unattached port must not drive VBUS, that both a repeated
/// `set_enabled(false)` and `set_enabled(true)` retry the cut until it succeeds, and that a cut
/// recovered by `set_enabled(false)` discharges the VBUS the port was sourcing.
#[fuchsia::test(logging = false)]
async fn test_disable_failure_when_vbus_source_stays_on() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.hw().faults.source_disable = Fault::Always;
    // Pin that stuck-source `set_enabled(false)` enters `Disabled` and writes `FORCE_OPEN`
    // before `on_partner_detached` runs.
    let (detach_hold, detach_started) = tcpc.detach_gate().arm().await;
    let mut disable_fut = pin!(tcpc.set_enabled(false, None));
    poll_until_oneshot(disable_fut.as_mut(), detach_started).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    drop(detach_hold);
    assert!(disable_fut.await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 0);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortDisabled { .. }), 1);
    let telemetry = tcpc.telemetry();
    assert_eq!((telemetry.disconnect_count, telemetry.source_stuck_count), (1, 1));
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(tcpc.is_disabled());

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_vsafe0v(false);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_discharge_armed());
    tcpc.set_vsafe0v(true);
    let gate = tcpc.debounce_gate().lock().await;
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    drop(gate);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);
}

/// Verifies that a `PortType` change made while disabled takes effect when the port is enabled.
#[fuchsia::test]
async fn test_port_type_change_while_disabled_applies_on_enable() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_enabled(false, None).await.unwrap();
    let toggles = tcpc.hw().toggle_count;

    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert_eq!(tcpc.role_writes().last(), Some(&RoleControl::FORCE_OPEN));
    tcpc.set_enabled(true, None).await.unwrap();
    assert_eq!(tcpc.role_writes().last(), Some(&RoleControl::STATIC_RD));
    // A fixed-role port restarts detection with `Look4Connection` too (TCPCI §4.4.8).
    assert_eq!(tcpc.hw().toggle_count, toggles + 1);
}

/// Verifies that register-reset recovery during a Sink session preserves live VBUS (skipping
/// `DisableSinkVbus` and clearing any prior unconfirmed-enabled discharge without arming
/// discharge), re-opens the sink path on re-attach, and that `set_enabled(false)` clears Sink
/// unconfirmed-enabled discharge too.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_during_sink_session() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    let role_writes = tcpc.role_writes().len();

    let gate = tcpc.debounce_gate().lock().await;
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Detached { .. }), 1);
    assert_eq!(tcpc.discharge_writes().last(), Some(&false));
    assert_eq!(tcpc.sink_writes(), vec![false, true]);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Unknown);
    assert_eq!(&tcpc.role_writes()[role_writes..], &[RoleControl::DRP_RD]);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(tcpc.telemetry().reset_recovery_count, 1);

    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.role_control(), Some(SINK_CC1_RD));
    assert_eq!(tcpc.sink_writes(), vec![false, true, true]);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: true });

    // A prior unconfirmed-enabled discharge held into `Attached.SNK` must disarm (never arm
    // `ForceDischarge` against live 5 V partner VBUS) across both `recover_from_reset` and
    // `set_enabled(false)`.
    let enter_attached_snk_with_disarm_failed = async |tcpc: &Arc<FakeTcpc>| {
        tcpc.set_vbus_level(VbusLevel::Gap);
        tcpc.set_cc(OPEN);
        tcpc.handle_vbus_change(None).await.unwrap();
        assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
        assert!(tcpc.is_vbus_discharge_armed());

        tcpc.hw().faults.discharge = Fault::Always;
        tcpc.set_vbus_level(VbusLevel::Present);
        settle_cc(tcpc, SNK_CC1).await;
        tcpc.hw().faults.discharge = Fault::Ok;
        assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
        assert!(tcpc.is_vbus_discharge_armed());
        tcpc.clear_discharge_writes();
    };

    enter_attached_snk_with_disarm_failed(&tcpc).await;
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.discharge_writes(), vec![false]);

    enter_attached_snk_with_disarm_failed(&tcpc).await;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.discharge_writes(), vec![false]);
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
        port_type: "drp",
        vbus_source_enabled: false,
        vbus_discharge_armed: false,
        vbus_sink_enabled: false,
        role_control_synced: true,
        pending_timer: "none",
        role_control: "open",
        rp_change_count: 0u64,
        sink_attach_failure_count: 0u64,
        source_attach_failure_count: 0u64,
        source_stuck_count: 0u64,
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
    let tcpc = unattached_drp(&scope).await;

    let gate = tcpc.debounce_gate().lock().await;
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    tcpc.hw().faults.role_write = Fault::Ok;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);

    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.telemetry().disable_failure_count, 1);
}

/// Verifies that VBUS discharge armed before or during disable still disarms and notifies
/// `on_vsafe0v` when `handle_vbus_change` observes `vSafe0V` while the port is `Disabled` (or
/// immediately from `set_enabled(false)` when VBUS is already at `vSafe0V`), and that VBUS-fault /
/// supply-loss notifications while disabled are ignored.
#[fuchsia::test]
async fn test_disable_allows_armed_discharge_to_finish_at_vsafe0v() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.set_cc(OPEN);
    tcpc.set_vsafe0v(false);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.handle_vbus_fault(None).await.unwrap();
    tcpc.handle_source_supply_lost(None).await.unwrap();
    assert_eq!(tcpc.telemetry().vbus_fault_count, 0);
    assert_eq!(tcpc.telemetry().source_supply_lost_count, 0);

    tcpc.clear_events();
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.events(), vec![CallbackEvent::Vsafe0v { lease: false }]);

    // Disabling with discharge already armed (from a Source attach/detach cycle) and VBUS
    // already at `vSafe0V` spawns the `vSafe0V` timer directly without needing a separate VBUS
    // alert.
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.set_vsafe0v(false);
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.set_cc(OPEN);
    settle_cc(&tcpc, OPEN).await;
    assert!(tcpc.is_vbus_discharge_armed());
    tcpc.clear_events();
    tcpc.set_vsafe0v(true);
    tcpc.set_enabled(false, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_vbus_discharge_armed());
    tcpc.assert_has_event(|e| *e == CallbackEvent::Vsafe0v { lease: false });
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
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    h.tcpc.clear_events();

    assert!(!h.advance(ELAPSED));
    let (lease, observer) = zx::EventPair::create();
    h.tcpc.hw().faults.role_write = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, Some(lease)).await }).is_err());
    h.tcpc.hw().faults.role_write = Fault::Ok;
    assert!(!h.tcpc.is_disabled());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(REMAINING);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.assert_has_event(|e| *e == CallbackEvent::Vsafe0v { lease: true });
    assert!(is_lease_closed(&observer));
}

/// Verifies that when `set_enabled(false)` fails `FORCE_OPEN` in `Attached.SNK` right as the Source
/// partner unplugs, the port remains in `Attached.SNK` until `handle_vbus_change` detaches on VBUS
/// loss (closing the sink path and arming residual discharge).
#[fuchsia::test(logging = false)]
async fn test_disable_failure_on_sink_unplug_waits_for_vbus_loss_detach() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Sink).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: true });

    tcpc.set_cc(OPEN);
    tcpc.set_vbus_present(false);
    tcpc.set_vsafe0v(false);
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    tcpc.hw().faults.role_write = Fault::Ok;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Disabled);
    assert_eq!(tcpc.sink_writes(), vec![false, true, false]);
    assert!(tcpc.is_vbus_discharge_armed());
}

/// Verifies that a failed `set_enabled(false)` on a held Sink (`AttachWait.SNK`) leaves the held
/// Sink state and its open sink path untouched without arming VBUS discharge.
#[fuchsia::test(logging = false)]
async fn test_disable_failure_preserves_held_sink_open_path_on_live_vbus() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.hw().faults.attach = Fault::Always;
    settle_cc(&tcpc, SNK_CC1).await;
    tcpc.hw().faults.attach = Fault::Ok;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: true });

    tcpc.set_vbus_level(VbusLevel::Present);
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    tcpc.hw().faults.role_write = Fault::Ok;

    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(tcpc.hold_reason().is_some());
    assert_eq!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: true });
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
    h.tcpc.clear_discharge_writes();

    // Residual VBUS remains above `vSafe0V` right after `on_partner_detached` stops sourcing.
    h.tcpc.set_vsafe0v(false);
    h.test_mutate(|s| s.runner.hw.vbus_sink = PowerPathState::Unknown);
    h.tcpc.clear_hw_writes();
    let (lease, observer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, Some(lease)).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);
    assert_eq!(
        h.tcpc.hw_writes(),
        vec![
            HwWrite::Source(false),
            HwWrite::ClearAttached,
            HwWrite::Role(RoleControl::FORCE_OPEN),
            HwWrite::Discharge(true),
            HwWrite::Sink(false),
        ]
    );
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(DISCHARGE_TIMEOUT);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true, false]);
    assert_eq!(h.tcpc.telemetry().discharge_timeout_count, 1);
    assert!(is_lease_closed(&observer));
}

/// Verifies that a failed `set_enabled(false)` from `Attached.SRC` detaches to stop VBUS, holds
/// the Sink in `AttachWait.SRC` without re-sourcing once `vSafe0V` arrives, and requires a CC
/// change (or retried disable) before re-attaching.
#[fuchsia::test(logging = false)]
async fn test_disable_failure_from_attached_source_holds_partner_without_resourcing() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.clear_discharge_writes();
    let unattached = tcpc.hw().unattached_count;

    // Residual VBUS remains above `vSafe0V` after `on_partner_detached` stops our Source supply.
    tcpc.set_vsafe0v(false);
    tcpc.hw().faults.role_write = Fault::Once;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    tcpc.wait_for_debounce().await;

    assert!(!tcpc.is_disabled());
    assert!(!tcpc.is_vbus_source_enabled());
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortEnabling { .. }), 0);
    assert_eq!(tcpc.telemetry().disable_failure_count, 1);
    assert_eq!(tcpc.hw().unattached_count, unattached);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.discharge_writes(), vec![true]);

    // Once VBUS bleeds to `vSafe0V`, discharge stops cleanly while the Sink stays held so Source
    // VBUS never turns back on.
    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.hold_reason().is_some());
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.discharge_writes(), vec![true, false]);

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
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.clear_discharge_writes();

    tcpc.set_vsafe0v(false);
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Detached { .. }), 1);
    assert_eq!(tcpc.telemetry().reset_recovery_count, 1);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.discharge_writes(), vec![true]);

    tcpc.set_vsafe0v(true);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.discharge_writes(), vec![true, false]);

    // If disabled from `Attached.SRC` with discharge armed and a register reset occurs before
    // `vSafe0V`, `recover_from_reset` re-arms discharge while keeping `FORCE_OPEN`.
    tcpc.set_vsafe0v(false);
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_vbus_discharge_armed());
    tcpc.clear_discharge_writes();
    tcpc.recover_from_reset(None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_discharge_armed());
    assert_eq!(tcpc.discharge_writes(), vec![true]);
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
    h.tcpc.clear_discharge_writes();

    h.tcpc.set_vsafe0v(false);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);

    let tcpc = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    h.advance_to_expiry(ERROR_RECOVERY);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    h.advance(zx::BootDuration::ZERO);

    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true]);

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.discharge_writes(), vec![true, false]);
}

/// Verifies that when `set_enabled(true)` fails `ROLE_CONTROL` during a `vSafe0V` debounce while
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
    let disabled_updated_at = h.tcpc.telemetry().last_updated_time;

    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    h.tcpc.clear_events();

    assert!(!h.advance(ELAPSED));
    let (lease, observer) = zx::EventPair::create();
    h.tcpc.hw().faults.role_write = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(true, Some(lease)).await }).is_err());
    h.tcpc.hw().faults.role_write = Fault::Ok;
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.telemetry().last_updated_time, disabled_updated_at);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(REMAINING);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.assert_has_event(|e| *e == CallbackEvent::Vsafe0v { lease: true });
    assert!(is_lease_closed(&observer));
}

/// Verifies that a controller relying on the default [`PortController::write_role_control`]
/// implementation rejects `set_enabled(false)` and stays enabled instead of silently reporting
/// `Disabled` while hardware still presents fixed `Rd`.
#[fuchsia::test(logging = false)]
async fn test_default_write_role_control_rejects_disable() {
    let scope = fasync::Scope::new();
    let (minimal, _, _) = MinimalTcpc::spawn(&scope, TypecConfig::new(), OPEN, true);
    minimal.sync_initial_state(None).await.unwrap();
    assert!(minimal.set_enabled(false, None).await.is_err());
    assert!(!minimal.status().is_disabled());
    assert_eq!(minimal.status().state, TypecState::UnattachedSnk);
    assert_eq!(minimal.test_state().telemetry.disable_failure_count, 1);

    // `recover_from_reset` while enabled writes `STATIC_RD`, which succeeds on fixed-`Rd` hardware.
    minimal.recover_from_reset(None).await.unwrap();
    assert_eq!(minimal.test_state().telemetry.reset_recovery_count, 1);
}

/// Verifies that a `handle_vbus_change` alert arriving while `set_enabled(true)` sleeps in
/// `TimerKind::EnableHold` runs concurrently without blocking behind `tErrorRecovery`, handing its
/// wake lease to `vsafe0v_timer` and disarming discharge on `VSAFE0V_DEBOUNCE` while `EnableHold`
/// still holds CC open for the full `tErrorRecovery`.
#[fuchsia::test]
fn test_vbus_alert_queued_during_error_recovery_runs_after_hold() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);
    const REMAINING_HOLD: zx::BootDuration = zx::BootDuration::from_millis(15);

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
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");

    h.tcpc.set_vsafe0v(true);
    h.tcpc.clear_events();
    let (vbus_lease, vbus_observer) = zx::EventPair::create();
    let tcpc_vbus = Arc::clone(&h.tcpc);
    let mut vbus = pin!(tcpc_vbus.handle_vbus_change(Some(vbus_lease)));
    assert_matches!(h.exec.run_until_stalled(&mut vbus), Poll::Ready(Ok(())));
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&vbus_observer));

    h.advance_to_expiry(VSAFE0V_DEBOUNCE);
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.assert_has_event(|e| *e == CallbackEvent::Vsafe0v { lease: true });
    assert!(is_lease_closed(&vbus_observer));
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");

    h.advance_to_expiry(REMAINING_HOLD);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.pending_timer(), "none");
}

/// Verifies that `recover_from_reset` retries `write_role_control` once on a transient bus error,
/// and that if both writes fail it leaves the port in `Unattached.SNK` without resampling against
/// reset defaults until a caller retry succeeds.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_retries_transient_role_write_and_caller_retry() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    // A single transient `write_role_control` error succeeds on the internal retry.
    tcpc.hw().faults.role_write = Fault::Once;
    tcpc.recover_from_reset(None).await.unwrap();
    assert_eq!(tcpc.telemetry().reset_recovery_count, 1);
    assert_eq!(tcpc.telemetry().enable_failure_count, 0);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    // Persistent `write_role_control` failure returns `Err` without resampling `CC_STATUS`, and a
    // subsequent caller retry restores `DRP_RD` and re-attaches the partner.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);
    assert_eq!(tcpc.telemetry().reset_recovery_count, 1);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.recover_from_reset(None).await.unwrap();
    assert_eq!(tcpc.telemetry().reset_recovery_count, 2);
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

    h.tcpc.hw().faults.role_write = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    h.tcpc.hw().faults.role_write = Fault::Ok;
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.telemetry().disable_failure_count, 1);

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
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.hw().faults.sink = Fault::Once;
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(tcpc.cached_sink(), PowerPathState::Disabled);

    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.clear_events();
    tcpc.hw().faults.sink = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortDisabled { .. }), 1);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: false });

    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: false });
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert_eq!(tcpc.cached_sink(), PowerPathState::Unknown);
    assert!(tcpc.handle_vbus_change(None).await.is_err());
    assert_eq!(tcpc.cached_sink(), PowerPathState::Unknown);

    tcpc.hw().faults.sink = Fault::Ok;
    tcpc.set_enabled(false, None).await.unwrap();
    assert_eq!(tcpc.cached_sink(), PowerPathState::Disabled);

    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.hw().faults.sink = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: false });

    tcpc.hw().faults.sink = Fault::Ok;
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.cached_sink(), PowerPathState::Disabled);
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
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");

    h.advance(ELAPSED_BEFORE_DISABLE);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(!is_lease_closed(&vbus_observer));

    h.advance(ELAPSED_BEFORE_ENABLE);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(true, None).await }).unwrap();
    assert!(!is_lease_closed(&vbus_observer));

    h.tcpc.clear_events();
    h.advance(REMAINING - ONE_MS);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(!is_lease_closed(&vbus_observer));

    h.advance_to_expiry(ONE_MS);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.assert_has_event(|e| *e == CallbackEvent::Vsafe0v { lease: true });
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
    h.tcpc.hw().faults.vsafe0v = Fault::Once;
    h.tcpc.clear_events();

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "vsafe0v");
    assert!(!is_lease_closed(&reset_observer));

    h.advance_to_expiry(VSAFE0V_DEBOUNCE);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.assert_has_event(|e| *e == CallbackEvent::Vsafe0v { lease: true });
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
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    assert!(!is_lease_closed(&discharge_observer));

    h.tcpc.clear_events();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.pending_timer(), "discharge_timeout");
    h.tcpc.assert_has_event(|e| matches!(e, CallbackEvent::PortReset { lease: true, .. }));
    assert!(!is_lease_closed(&discharge_observer));

    h.tcpc.clear_events();
    h.tcpc.set_vbus_level(VbusLevel::Safe0V);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(VSAFE0V_DEBOUNCE);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    h.tcpc.assert_has_event(|e| *e == CallbackEvent::Vsafe0v { lease: true });
    assert!(is_lease_closed(&discharge_observer));
}

/// Verifies that disabling a Sink under an external 5 V supply that ignores CC open closes the sink
/// path via `write_vbus_sink(false)` without arming `write_vbus_discharge(true)`.
#[fuchsia::test]
async fn test_disable_sink_under_external_supply_closes_sink_without_force_discharge() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.clear_sink_writes();
    tcpc.clear_discharge_writes();
    tcpc.set_vbus_level(VbusLevel::Present);
    tcpc.set_enabled(false, None).await.unwrap();

    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(tcpc.sink_writes(), vec![false]);
    assert_eq!(tcpc.hw().hw_sink, Some(false));
    assert!(!tcpc.discharge_writes().contains(&true));
    assert!(!tcpc.is_vbus_discharge_armed());
}

/// Verifies that `recover_from_reset` invokes `on_port_reset` before `write_vbus_discharge` or
/// `write_role_control`, so a driver reset handler clears bus/fault gates first.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_runs_on_port_reset_before_power_writes() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;

    tcpc.hw().faults.discharge = Fault::UntilReset;
    tcpc.clear_discharge_writes();
    tcpc.clear_events();
    let gate = tcpc.debounce_gate().lock().await;
    tcpc.recover_from_reset(None).await.unwrap();

    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::PortReset { .. }), 1);
    assert_eq!(tcpc.hw().faults.discharge, Fault::Ok);
    assert_eq!(tcpc.cached_discharge(), PowerPathState::Disabled);
    assert_eq!(tcpc.discharge_writes(), vec![false]);
    assert_eq!(tcpc.role_writes().last(), Some(&RoleControl::DRP_RD));

    // When VBUS discharge must re-arm for residual VBUS, `on_port_reset` also clears the gate first.
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.role_control(), Some(SINK_CC1_RD));
    settle_cc(&tcpc, OPEN).await;
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.set_vsafe0v(false);
    tcpc.hw().faults.discharge = Fault::UntilReset;
    tcpc.clear_discharge_writes();
    tcpc.recover_from_reset(None).await.unwrap();

    assert_eq!(tcpc.cached_discharge(), PowerPathState::Enabled { confirmed: true });
    assert_eq!(tcpc.discharge_writes(), vec![true]);
}

/// Verifies that [`TypecPort`] restores `RoleControl::DRP_RD` across `set_enabled(true)` and
/// `recover_from_reset` before committing `RESOLVED_SRC` when a Sink partner attaches.
#[fuchsia::test]
async fn test_drp_restores_toggle_role_across_enable_and_reset() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;

    // 1. `set_enabled(true)` restores `DRP_RD`, then commits `RESOLVED_SRC` on Sink partner attach.
    tcpc.set_enabled(false, None).await.unwrap();
    tcpc.clear_role_writes();
    tcpc.set_cc(SRC_CC1);
    tcpc.set_vsafe0v(true);
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.role_writes(), vec![RoleControl::DRP_RD, RESOLVED_SRC]);
    assert_eq!(tcpc.hw().hw_role, Some(RESOLVED_SRC));
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    // 2. `recover_from_reset` restores `DRP_RD`, then commits `RESOLVED_SRC` on Sink partner attach.
    tcpc.clear_role_writes();
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.role_writes(), vec![RoleControl::DRP_RD, RESOLVED_SRC]);
    assert_eq!(tcpc.hw().hw_role, Some(RESOLVED_SRC));
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that a failed `ROLE_CONTROL` rewrite on `recover_from_reset` leaves
/// `is_role_control_synced() == false`, blocks CC decoding in `sample_attachable_role` and
/// `handle_cc_status`, records `role_control_synced: false` in Inspect, and self-heals on a
/// subsequent CC alert, VBUS alert, or lifecycle retry.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_unsynced_role_blocks_cc_decode_and_self_heals() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, None);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        role_control_synced: false,
    });

    // Neither `sample_attachable_role` nor `handle_cc_status` decodes `CC_STATUS` against unknown
    // power-on terminations while rewriting `ROLE_CONTROL` still fails.
    let cc_reads = tcpc.hw().cc_read_count;
    assert_eq!(tcpc.sample_attachable_role().await.unwrap(), None);
    assert_eq!(tcpc.hw().cc_read_count, cc_reads);
    assert!(tcpc.handle_cc_status(None).await.is_err());
    assert_eq!(tcpc.hw().cc_read_count, cc_reads);
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    // Once `ROLE_CONTROL` writes succeed again, a VBUS alert self-heals `ROLE_CONTROL`, flips
    // `is_role_control_synced()` back to `true`, and detects the Sink partner.
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, Some(RESOLVED_SRC));
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    // Also verify disabled reset failure avoids the disabled `handle_cc_status` skip and
    // self-heals `FORCE_OPEN` on the next `handle_cc_status`.
    tcpc.set_enabled(false, None).await.unwrap();
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, None);

    let cc_reads = tcpc.hw().cc_read_count;
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.hw().cc_read_count, cc_reads);
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);

    // Disabled `set_enabled(false)` no-op self-heals `FORCE_OPEN`.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, None);
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);

    // Re-enable and verify enabled `handle_cc_status` self-heals `DRP_RD`, invokes
    // `on_unattached`, and decodes CC to re-attach the Sink partner.
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    let unattached_before = tcpc.hw().unattached_count;
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, Some(RESOLVED_SRC));
    assert_eq!(tcpc.hw().unattached_count, unattached_before + 1);
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    // Residual discharge stays armed across a failed `ROLE_CONTROL` reset recovery and
    // `set_enabled(true)` disarms it at `vSafe0V`.
    tcpc.set_vbus_level(VbusLevel::Gap);
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert!(tcpc.is_vbus_discharge_armed());

    tcpc.clear_events();
    let unattached_before = tcpc.hw().unattached_count;
    tcpc.set_cc(OPEN);
    tcpc.set_vbus_level(VbusLevel::Safe0V);
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.hw().unattached_count, unattached_before + 1);
    assert!(!tcpc.is_vbus_discharge_armed());
    tcpc.assert_event_count(|e| matches!(e, CallbackEvent::Vsafe0v { .. }), 1);
}

/// Verifies that calling `set_enabled(false)` while `set_enabled(true)` holds `tErrorRecovery`
/// preempts `EnableHold` immediately, failing the pending enable without invoking `on_port_enabling`,
/// leaving the port disabled with `FORCE_OPEN`, and clearing `pending_timer` to `"none"`.
#[fuchsia::test]
fn test_disable_queued_during_error_recovery_pairs_enabling_and_disabled() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);

    let mut h = FakeTimeHarness::new(SNK_CC1, |port| port.with_error_recovery(ERROR_RECOVERY));
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    h.tcpc.clear_events();

    let (lease, observer) = zx::EventPair::create();
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, Some(lease)));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&observer));

    let tcpc_disable = Arc::clone(&h.tcpc);
    let mut disable = pin!(tcpc_disable.set_enabled(false, None));
    assert_matches!(h.exec.run_until_stalled(&mut disable), Poll::Ready(Ok(())));
    assert_matches!(
        h.exec.run_until_stalled(&mut enable),
        Poll::Ready(Err(crate::Error::EnableCancelled))
    );

    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_busy());
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert_eq!(h.tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
    assert!(h.tcpc.events().is_empty());
    assert!(is_lease_closed(&observer));
    assert!(!h.advance(ERROR_RECOVERY));
    assert!(h.tcpc.is_disabled());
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
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");

    h.cancel_scope();
    assert_matches!(
        h.exec.run_until_stalled(&mut enable),
        Poll::Ready(Err(crate::Error::ActorClosed))
    );
    assert_matches!(h.exec.run_until_stalled(&mut idle), Poll::Ready(()));
    assert_eq!(h.tcpc.pending_timer(), "none");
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
    assert_eq!(h.tcpc.pending_timer(), "disconnect");
    h.tcpc.clear_events();
    let unattached = h.tcpc.hw().unattached_count;

    h.tcpc.hw().faults.role_write = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    h.tcpc.hw().faults.role_write = Fault::Ok;

    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.role_control(), Some(RESOLVED_SRC));
    assert_eq!(h.tcpc.hold_reason(), None);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert_eq!(h.tcpc.hw().unattached_count, unattached + 1);
    assert_eq!(h.tcpc.telemetry().disable_failure_count, 1);
    assert_eq!(h.tcpc.telemetry().disconnect_count, 1);
    assert_eq!(h.tcpc.telemetry().debounce_cancelled_count, 1);
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Detached { lease: false }]);

    // Same-orientation replug without an intervening `OPEN` alert re-attaches cleanly.
    h.tcpc.clear_events();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(zx::BootDuration::ZERO);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Source, lease: false }]
    );

    // A subsequent `OPEN` alert after failing `set_enabled(false)` during `tSRCDisconnect` also
    // clears `detection_pending` and restores `DRP_RD` + `Look4Connection`.
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.pending_timer(), "disconnect");
    h.tcpc.hw().faults.role_write = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    h.tcpc.hw().faults.role_write = Fault::Ok;
    assert!(h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.role_control(), Some(RESOLVED_SRC));
    assert!(!h.tcpc.hw().toggling);

    h.cc_alert(OPEN, None).unwrap();
    assert!(!h.tcpc.is_detection_pending());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(h.tcpc.hw().toggling);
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
    h.tcpc.clear_events();

    let (lease, observer) = zx::EventPair::create();
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, Some(lease)));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&observer));

    assert!(!h.advance(DEFAULT_T_ERROR_RECOVERY - ONE_MS));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.pending_timer(), "cc_attach");
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::PortEnabling { lease: true }]);
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(
        h.tcpc.events(),
        vec![
            CallbackEvent::PortEnabling { lease: true },
            CallbackEvent::Attached { role: PowerRole::Sink, lease: true }
        ]
    );
    assert!(is_lease_closed(&observer));
}

/// Verifies that `recover_from_reset(None)` rescues an active `tCCDebounce` timer's wake lease
/// across recovery (`on_port_reset` and the re-armed `tCCDebounce` timer) until attach completes,
/// and that a wake lease passed to `recover_from_reset(Some(lease))` reaches `on_partner_detached`,
/// `on_port_reset`, and post-reset re-attach timers on an enabled port, as well as `on_port_reset`
/// on a disabled port.
#[fuchsia::test]
fn test_recover_from_reset_forwards_wake_lease_to_callbacks() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_cc_debounce(CC_DEBOUNCE));
    h.sync(None).unwrap();
    h.tcpc.set_vbus_level(VbusLevel::Present);

    let (rescued_lease, rescued_observer) = zx::EventPair::create();
    h.cc_alert(SNK_CC1, Some(rescued_lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.pending_timer(), "cc_attach");
    assert!(!is_lease_closed(&rescued_observer));
    h.tcpc.clear_events();

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.pending_timer(), "cc_attach");
    assert!(!is_lease_closed(&rescued_observer));
    assert_matches!(h.tcpc.events().as_slice(), [CallbackEvent::PortReset { lease: true, .. }]);

    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    h.tcpc
        .assert_has_event(|e| *e == CallbackEvent::Attached { role: PowerRole::Sink, lease: true });
    assert!(is_lease_closed(&rescued_observer));
    h.tcpc.clear_events();

    let (lease, observer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(Some(lease)).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.pending_timer(), "cc_attach");
    assert!(!is_lease_closed(&observer));
    assert_matches!(
        h.tcpc.events().as_slice(),
        [CallbackEvent::Detached { lease: true }, CallbackEvent::PortReset { lease: true, .. }]
    );

    h.advance_to_expiry(CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    h.tcpc
        .assert_has_event(|e| *e == CallbackEvent::Attached { role: PowerRole::Sink, lease: true });
    assert!(is_lease_closed(&observer));

    // Also verify `recover_from_reset(Some(lease))` forwards its lease to `on_port_reset` while
    // disabled and drops it once recovery completes.
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    h.tcpc.clear_events();

    let (disabled_lease, disabled_observer) = zx::EventPair::create();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(Some(disabled_lease)).await }).unwrap();
    assert!(h.tcpc.is_disabled());
    h.tcpc.assert_has_event(|e| matches!(e, CallbackEvent::PortReset { lease: true, .. }));
    assert!(is_lease_closed(&disabled_observer));
}

/// Verifies that an already-disabled `set_enabled(false)` retry still closes an unconfirmed sink
/// path even if resynchronizing `ROLE_CONTROL::FORCE_OPEN` fails.
#[fuchsia::test(logging = false)]
async fn test_disabled_retry_closes_sink_even_when_role_sync_fails() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    tcpc.set_enabled(false, None).await.unwrap();

    // Simulate a disabled controller reset where both `FORCE_OPEN` and `DisableSinkVbus` fail.
    tcpc.hw().faults.role_write = Fault::Always;
    tcpc.hw().faults.sink = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.cached_sink(), PowerPathState::Unknown);
    assert_eq!(tcpc.telemetry().disable_failure_count, 1);

    // Even while `FORCE_OPEN` continues failing, retrying `set_enabled(false)` closes `vbus_sink`.
    tcpc.hw().faults.sink = Fault::Ok;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().disable_failure_count, 2);
    assert_eq!(tcpc.cached_sink(), PowerPathState::Disabled);
    assert_eq!(tcpc.hw().hw_sink, Some(false));

    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
}

/// Verifies that `sync_initial_state` resynchronizes `ROLE_CONTROL` before reading `CC_STATUS`
/// when `recover_from_reset` left `is_role_control_synced() == false`, failing without decoding CC
/// while writes fail and restoring attach and `Rp` tracking once writes recover.
#[fuchsia::test(logging = false)]
async fn test_sync_initial_state_resyncs_unsynced_role_before_cc_decode() {
    const SNK_CC1_RP1_5: CcStatus = CcStatus::new(CcPinState::SnkPower1_5, CcPinState::Open);

    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    let cc_reads = tcpc.hw().cc_read_count;
    assert!(tcpc.sync_initial_state(None).await.is_err());
    assert_eq!(tcpc.hw().cc_read_count, cc_reads);
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 2);

    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.sync_initial_state(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.hw().hw_role, Some(SINK_CC1_RD));
    assert_eq!(tcpc.sink_rp_level(), Some(RpValue::Default));

    tcpc.set_cc(SNK_CC1_RP1_5);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.sink_rp_level(), Some(RpValue::Rp1_5A));
}

/// Verifies that resetting an unsynced `ROLE_CONTROL` via `handle_cc_status` or `set_enabled(true)`
/// retries once on a transient write failure without incrementing `enable_failure_count`.
#[fuchsia::test(logging = false)]
async fn test_unsynced_role_resync_retries_once_on_transient_error() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_tcpc(&scope, PortType::Drp(TryRole::None)).await;

    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    // `handle_cc_status` retries once and clears `ResetUnsynced` on transient write failure.
    tcpc.hw().faults.role_write = Fault::Once;
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    // `set_enabled(true)` while enabled with `ResetUnsynced` also retries once transiently.
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.telemetry().enable_failure_count, 2);

    tcpc.hw().faults.role_write = Fault::Once;
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert_eq!(tcpc.telemetry().enable_failure_count, 2);
}

/// Verifies that `recover_from_reset` running while `set_enabled(true)` waits in
/// `TimerKind::EnableHold` executes immediately, refreshes the `tErrorRecovery` hold deadline
/// from the reset, preserves the enable waiter and wake lease, and enables once the refreshed hold
/// elapses.
#[fuchsia::test]
fn test_recover_from_reset_during_error_recovery_hold_refreshes_deadline() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);
    const PARTIAL_WAIT: zx::BootDuration = zx::BootDuration::from_millis(10);
    const PAST_ORIGINAL: zx::BootDuration = zx::BootDuration::from_millis(15);
    const REMAINING_REFRESHED: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(ERROR_RECOVERY));
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();

    let (lease, observer) = zx::EventPair::create();
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, Some(lease)));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");

    assert!(!h.advance(PARTIAL_WAIT));
    let tcpc_reset = Arc::clone(&h.tcpc);
    h.run(async move { tcpc_reset.recover_from_reset(None).await }).unwrap();
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");
    assert!(!is_lease_closed(&observer));

    // Past the original `ERROR_RECOVERY` deadline (10ms + 15ms = 25ms), the refreshed hold from
    // `t = 10ms` still has 10ms left.
    assert!(!h.advance(PAST_ORIGINAL));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(h.tcpc.is_disabled());
    assert!(!is_lease_closed(&observer));

    h.advance_to_expiry(REMAINING_REFRESHED);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    h.tcpc.assert_has_event(|e| *e == CallbackEvent::PortEnabling { lease: true });
    assert!(is_lease_closed(&observer));
    h.cancel_scope();
}

/// Verifies that `with_role_control_settle` delays `CC_STATUS` re-sampling in `Unattached` after
/// a static (`DRP = 0`) `ROLE_CONTROL` write while skipping the settle wait when `DRP = 1`.
#[fuchsia::test]
fn test_static_role_control_settle_before_cc_resample() {
    const SETTLE: zx::BootDuration = zx::BootDuration::from_millis(5);
    const ONE_NS: zx::BootDuration = zx::BootDuration::from_nanos(1);

    // 1. Static `PortType::Sink` waits `SETTLE` after writing `STATIC_RD` before reading `CC_STATUS`.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Sink).with_role_control_settle(SETTLE)
        });
        h.sync(None).unwrap();
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
        h.tcpc.set_cc(SNK_CC1);
        h.tcpc.set_vbus_present(true);
        let reads_before_enable = h.tcpc.hw().cc_read_count;

        let tcpc_enable = Arc::clone(&h.tcpc);
        let mut enable = pin!(tcpc_enable.set_enabled(true, None));
        assert!(h.exec.run_until_stalled(&mut enable).is_pending());
        assert_eq!(h.tcpc.hw().cc_read_count, reads_before_enable);

        assert!(!h.advance(SETTLE - ONE_NS));
        assert!(h.exec.run_until_stalled(&mut enable).is_pending());
        assert_eq!(h.tcpc.hw().cc_read_count, reads_before_enable);

        assert!(h.advance(ONE_NS));
        assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        h.cancel_scope();
    }

    // 2. `PortType::Drp` uses `Look4Connection` (`DRP = 1`) and skips the static settle wait.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None)).with_role_control_settle(SETTLE)
        });
        h.sync(None).unwrap();
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
        let tcpc_enable = Arc::clone(&h.tcpc);
        let mut enable = pin!(tcpc_enable.set_enabled(true, None));
        assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
        h.cancel_scope();
    }
}

/// Verifies that initial sync on a controller whose bootloader left `ROLE_CONTROL` without `Rd`
/// (`FORCE_OPEN` or static `Rp`) fixes `ROLE_CONTROL` to `STATIC_RD` for `AttachWait.SNK`, debounces
/// the full `tCCDebounce` even when VBUS is already present, and commits `SINK_CC1_RD` on
/// attach, while a controller already presenting `Rd` or `DRP_RP` attaches immediately.
#[fuchsia::test]
fn test_cold_boot_non_rd_role_runs_full_cc_debounce() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(150);

    // 1. `FORCE_OPEN` at startup fixes to `STATIC_RD` and requires a full `tCCDebounce` before
    // committing single-pin `SINK_CC1_RD` on attach.
    {
        let mut h = FakeTimeHarness::new(SNK_CC1, |port| port.with_cc_debounce(CC_DEB));
        h.tcpc.hw().hw_role = Some(RoleControl::FORCE_OPEN);
        h.tcpc.set_vbus_present(true);

        h.sync(None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        assert!(!h.tcpc.is_connected());
        assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));

        h.advance_to_expiry(CC_DEB);
        assert!(h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        assert_eq!(h.tcpc.role_control(), Some(SINK_CC1_RD));
        h.cancel_scope();
    }

    // 2. Static `Rp/Rp` at startup fixes to `STATIC_RD` and debounces full `tCCDebounce`.
    {
        let mut h = FakeTimeHarness::new(SNK_CC1, |port| port.with_cc_debounce(CC_DEB));
        h.tcpc.hw().hw_role = Some(RoleControl {
            drp: false,
            rp_value: RpValue::Default,
            cc1: CcTermination::Rp,
            cc2: CcTermination::Rp,
        });
        h.tcpc.set_vbus_present(true);

        h.sync(None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        assert!(!h.tcpc.is_connected());
        assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));

        h.advance_to_expiry(CC_DEB);
        assert!(h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        assert_eq!(h.tcpc.role_control(), Some(SINK_CC1_RD));
        h.cancel_scope();
    }

    // 3. `STATIC_RD` already presented at startup attaches immediately, keeping `STATIC_RD` on
    // fixed `PortType::Sink` and locking to `SINK_CC1_RD` on `PortType::Drp`.
    {
        let mut h = FakeTimeHarness::new(SNK_CC1, |port| {
            port.with_port_type(PortType::Sink).with_cc_debounce(CC_DEB)
        });
        h.tcpc.hw().hw_role = Some(RoleControl::STATIC_RD);
        h.tcpc.set_vbus_present(true);

        h.sync(None).unwrap();
        assert!(h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
        h.cancel_scope();
    }

    // 4. Autonomous DRP toggling (`DRP_RP`) already presented at startup attaches immediately.
    {
        let mut h = FakeTimeHarness::new(SNK_CC1, |port| port.with_cc_debounce(CC_DEB));
        h.tcpc.hw().hw_role = Some(RoleControl::DRP_RP);
        h.tcpc.set_vbus_present(true);

        h.sync(None).unwrap();
        assert!(h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        assert_eq!(h.tcpc.role_control(), Some(SINK_CC1_RD));
        h.cancel_scope();
    }
}

/// Verifies that resynchronizing an unsynchronized disabled port via
/// `set_enabled(false, None)` refreshes `disabled_at`, so a subsequent `set_enabled(true)` still
/// waits the full `tErrorRecovery` hold.
#[fuchsia::test(logging = false)]
fn test_disable_force_open_resync_refreshes_error_recovery_hold() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);
    const STALE_ELAPSED: zx::BootDuration = zx::BootDuration::from_millis(40);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(ERROR_RECOVERY));
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();

    h.tcpc.hw().faults.role_write = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    h.tcpc.hw().faults.role_write = Fault::Ok;
    assert!(!h.tcpc.is_role_control_synced());

    h.advance(STALE_ELAPSED);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(h.tcpc.is_role_control_synced());

    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());

    h.advance(ERROR_RECOVERY - ONE_MS);
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(h.tcpc.is_disabled());

    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    h.cancel_scope();
}

/// Verifies that `TypecConfig::with_reset_error_recovery(true)` pulses `ErrorRecovery`
/// (`FORCE_OPEN` for `tErrorRecovery`) on enabled register resets (covering DRP, Sink-only,
/// 240 ms post-VCONN holds, residual VBUS discharge, wake-lease forwarding, and `FORCE_OPEN` write
/// errors) before restoring `Unattached` and re-sampling CC.
#[fuchsia::test(logging = false)]
fn test_recover_from_reset_with_reset_error_recovery_pulses_force_open() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(100);
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(20);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);
    const SRC_RD_RA_CC1: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa);

    // 1. DRP port: detaches, enters `ErrorRecovery` with `FORCE_OPEN`, forwards the reset wake
    // lease through `ErrorRecovery` and `tCCDebounce` to re-attach, absorbs mid-recovery CC
    // alerts, and re-samples CC upon exiting to `Unattached`.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_cc_debounce(CC_DEB)
                .with_error_recovery(ERROR_RECOVERY)
                .with_reset_error_recovery(true)
        });
        h.sync(None).unwrap();
        h.tcpc.set_vbus_present(true);
        h.cc_alert(SNK_CC1, None).unwrap();
        h.advance_to_expiry(CC_DEB);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);

        h.tcpc.clear_events();
        h.tcpc.clear_role_writes();
        let toggles = h.tcpc.hw().toggle_count;
        let unattached = h.tcpc.hw().unattached_count;
        let (lease, lease_observer) = zx::EventPair::create();
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.recover_from_reset(Some(lease)).await }).unwrap();

        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        assert_eq!(h.tcpc.role_writes(), vec![RoleControl::FORCE_OPEN]);
        assert_eq!(h.tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
        assert!(h.tcpc.is_role_control_synced());
        assert!(!h.tcpc.is_detection_pending());
        assert_eq!(h.tcpc.hw().toggle_count, toggles);
        assert_eq!(h.tcpc.hw().unattached_count, unattached);
        assert_eq!(h.tcpc.telemetry().reset_recovery_count, 1);
        assert!(!is_lease_closed(&lease_observer));

        // Mid-recovery CC alerts are absorbed without leaving `ErrorRecovery`.
        h.cc_alert(SNK_CC1, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        assert_eq!(h.tcpc.hw().toggle_count, toggles);

        h.advance_to_expiry(ERROR_RECOVERY);
        assert_eq!(h.tcpc.hw().toggle_count, toggles + 1);
        assert_eq!(h.tcpc.hw().unattached_count, unattached + 1);
        assert_eq!(h.tcpc.role_writes(), vec![RoleControl::FORCE_OPEN, RoleControl::DRP_RD]);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        assert!(!is_lease_closed(&lease_observer));

        h.advance_to_expiry(CC_DEB);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        h.tcpc.assert_has_event(|e| {
            *e == CallbackEvent::Attached { role: PowerRole::Sink, lease: true }
        });
        assert!(is_lease_closed(&lease_observer));
        h.cancel_scope();
    }

    // 2. Sink-only port: pulses `FORCE_OPEN` for `tErrorRecovery`, then restores `STATIC_RD` and
    // re-attaches a still-present Source.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Sink)
                .with_cc_debounce(CC_DEB)
                .with_error_recovery(ERROR_RECOVERY)
                .with_reset_error_recovery(true)
        });
        h.sync(None).unwrap();
        h.tcpc.set_vbus_present(true);
        h.cc_alert(SNK_CC1, None).unwrap();
        h.advance_to_expiry(CC_DEB);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);

        h.tcpc.clear_role_writes();
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        assert_eq!(h.tcpc.role_writes(), vec![RoleControl::FORCE_OPEN]);

        h.advance_to_expiry(ERROR_RECOVERY);
        assert_eq!(h.tcpc.role_writes(), vec![RoleControl::FORCE_OPEN, RoleControl::STATIC_RD]);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        h.advance_to_expiry(CC_DEB);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        h.cancel_scope();
    }

    // 3. Post-VCONN reset: honors the 240ms R2.5 Table 4-34 floor during `ErrorRecovery`, clears
    // `was_sourcing_vconn`, and keeps residual VBUS discharge armed until `vSafe0V`.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_vconn_source(true)
                .with_cc_debounce(CC_DEB)
                .with_error_recovery(ERROR_RECOVERY)
                .with_reset_error_recovery(true)
                .with_discharge_timeout(zx::BootDuration::INFINITE)
        });
        h.sync(None).unwrap();
        h.tcpc.set_vsafe0v(true);
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        h.advance_to_expiry(CC_DEB);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
        assert!(h.tcpc.is_vconn_enabled());
        assert!(h.tcpc.is_vbus_source_enabled());

        // Simulate VBUS still lingering above `vSafe0V` after reset cuts the rails.
        h.tcpc.set_vbus_level(VbusLevel::Gap);
        h.tcpc.set_cc(OPEN);
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        assert!(h.tcpc.is_vbus_discharge_armed());
        assert!(h.tcpc.test_state().was_sourcing_vconn);

        assert!(!h.advance(ERROR_RECOVERY));
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        h.advance_to_expiry(crate::port::T_ERROR_RECOVERY_VCONN_MIN - ERROR_RECOVERY);
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert!(!h.tcpc.test_state().was_sourcing_vconn);
        assert!(h.tcpc.is_vbus_discharge_armed());

        h.tcpc.set_vsafe0v(true);
        h.vbus_alert(None).unwrap();
        assert!(!h.tcpc.is_vbus_discharge_armed());
        h.cancel_scope();
    }

    // 4. Failed `FORCE_OPEN` during reset `ErrorRecovery`: leaves `is_role_control_synced()` false
    // without incrementing `reset_recovery_count`, arms `ErrorRecovery`, and recovers to
    // `Unattached` once writes succeed and `tErrorRecovery` elapses.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_cc_debounce(CC_DEB)
                .with_error_recovery(ERROR_RECOVERY)
                .with_reset_error_recovery(true)
        });
        h.sync(None).unwrap();
        h.tcpc.hw().faults.role_write = Fault::Always;
        let tcpc = Arc::clone(&h.tcpc);
        assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        assert!(!h.tcpc.is_role_control_synced());
        assert_eq!(h.tcpc.telemetry().reset_recovery_count, 0);

        h.tcpc.hw().faults.role_write = Fault::Ok;
        assert!(!h.advance(ERROR_RECOVERY - ONE_MS));
        h.advance_to_expiry(ONE_MS);
        assert!(h.tcpc.is_role_control_synced());
        assert!(!h.tcpc.is_detection_pending());
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));
        h.cancel_scope();
    }
}

/// Verifies that [`crate::timer::DetectionRetrySlot::is_exhausted`] stays `false` while the final
/// allowed attempt's timer is still active, and flips to `true` only once that timer has been
/// taken.
#[fuchsia::test(logging = false)]
fn test_detection_retry_slot_is_exhausted_waits_for_active_final_timer() {
    const INITIAL_DELAY: zx::BootDuration = zx::BootDuration::from_millis(10);
    const MAX_DELAY: zx::BootDuration = zx::BootDuration::from_millis(20);
    const MAX_ATTEMPTS: u8 = 2;
    const DEADLINE_1: fasync::BootInstant = fasync::BootInstant::from_nanos(10);
    const DEADLINE_2: fasync::BootInstant = fasync::BootInstant::from_nanos(30);

    let cfg = RecoveryConfig::new(INITIAL_DELAY, MAX_DELAY, MAX_ATTEMPTS);
    let mut slot = DetectionRetrySlot::new();

    assert_eq!(slot.next_attempt(cfg), Some(1));
    let id1 = slot.timer.replace(TimerKind::DetectionRetry { attempt: 1 }, DEADLINE_1, None);
    assert!(!slot.is_exhausted(cfg));
    assert!(slot.timer.take_if_id(id1).is_some());
    assert!(!slot.is_exhausted(cfg));

    assert_eq!(slot.next_attempt(cfg), Some(2));
    let id2 = slot.timer.replace(TimerKind::DetectionRetry { attempt: 2 }, DEADLINE_2, None);
    assert!(!slot.is_exhausted(cfg));
    assert_eq!(slot.next_attempt(cfg), None);

    assert!(slot.timer.take_if_id(id2).is_some());
    assert!(slot.is_exhausted(cfg));
}

/// Verifies [`crate::timer::DeadlineSlot`] generation replacement, wake-lease retention across
/// `retain_active`, ID-checked `take_if_id`, and `clear`.
#[fuchsia::test(logging = false)]
fn test_deadline_slot_lifecycle() {
    const DEADLINE_1: fasync::BootInstant = fasync::BootInstant::from_nanos(10);
    const DEADLINE_2: fasync::BootInstant = fasync::BootInstant::from_nanos(20);

    let mut slot = DeadlineSlot::new();
    assert!(!slot.is_active());
    assert!(slot.deadline_info().is_none());

    let (lease, lease_peer) = zx::EventPair::create();
    let id1 = slot.replace(TimerKind::Debounce { allow_recovery: false }, DEADLINE_1, None);
    assert!(slot.is_active());
    assert_eq!(slot.deadline_info().map(|info| (info.id, info.deadline)), Some((id1, DEADLINE_1)));

    assert!(slot.retain_active(Some(&lease)));
    drop(lease);
    assert!(!is_lease_closed(&lease_peer));
    assert!(slot.take_if_id(id1.wrapping_add(1)).is_none());

    let id2 = slot.replace(TimerKind::Debounce { allow_recovery: false }, DEADLINE_2, None);
    assert_ne!(id1, id2);
    assert!(is_lease_closed(&lease_peer));
    assert_eq!(slot.deadline_info().map(|info| (info.id, info.deadline)), Some((id2, DEADLINE_2)));
    assert!(slot.take_if_id(id2).is_some());
    assert!(!slot.is_active());

    let _id3 = slot.replace(TimerKind::Debounce { allow_recovery: false }, DEADLINE_2, None);
    slot.clear();
    assert!(!slot.is_active());
    assert!(slot.deadline_info().is_none());
}

/// Verifies that retrying a failed `FORCE_OPEN` rewrite while disabled during an active
/// `EnableHold` refreshes `disabled_at` and pushes the `EnableHold` deadline forward so open
/// terminations remain applied for the full `tErrorRecovery` from the successful `FORCE_OPEN`,
/// preserving the held wake lease.
#[fuchsia::test(logging = false)]
fn test_enable_hold_rearms_when_force_open_resync_succeeds_during_hold() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);
    const PARTIAL_HOLD: zx::BootDuration = zx::BootDuration::from_millis(10);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    let mut h = FakeTimeHarness::new(OPEN, |port| port.with_error_recovery(ERROR_RECOVERY));
    h.sync(None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    h.advance(ERROR_RECOVERY);

    // Register reset clears ROLE_CONTROL; failing FORCE_OPEN leaves `role_control_synced = false`
    // while advancing `disabled_at` to t = ERROR_RECOVERY.
    h.tcpc.hw().faults.role_write = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.recover_from_reset(None).await }).is_err());
    h.tcpc.hw().faults.role_write = Fault::Ok;
    assert!(!h.tcpc.is_role_control_synced());

    // Start `set_enabled(true, Some(lease))`, which parks in `EnableHold` until t + 25 ms.
    let (lease, lease_observer) = zx::EventPair::create();
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, Some(lease)));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());

    // Advance partway through the hold, then let a subsequent CC alert retry `FORCE_OPEN`,
    // which succeeds and pushes `disabled_at` (and the active `EnableHold` deadline) forward.
    h.advance(PARTIAL_HOLD);
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_role_control_synced());
    assert!(!is_lease_closed(&lease_observer));

    // At the original hold deadline (ERROR_RECOVERY - PARTIAL_HOLD later), the hold must still
    // be active because open terminations were only restored `PARTIAL_HOLD` ago.
    h.advance(ERROR_RECOVERY - PARTIAL_HOLD);
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(h.tcpc.is_disabled());
    assert!(!is_lease_closed(&lease_observer));

    // Reaching `ERROR_RECOVERY` from the successful `FORCE_OPEN` write finishes the enable and
    // preserves/delivers the hold's wake lease.
    h.advance(PARTIAL_HOLD - ONE_MS);
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(h.tcpc.is_disabled());

    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    assert!(is_lease_closed(&lease_observer));
    h.cancel_scope();
}
