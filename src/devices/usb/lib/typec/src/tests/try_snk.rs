// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake-time tests for `Try.SNK` and `TryWait.SRC` (USB Type-C R2.5 §4.5.2.2.12-13).

use super::*;

/// `ROLE_CONTROL` in `TryWait.SRC` and once attached as a Source: `Rp/Rp` with toggling off.
const STATIC_RP: RoleControl = RoleControl {
    drp: false,
    rp_value: RpValue::Default,
    cc1: CcTermination::Rp,
    cc2: CcTermination::Rp,
};
const ASYMMETRIC_RD_OPEN: RoleControl = RoleControl {
    drp: false,
    rp_value: RpValue::Default,
    cc1: CcTermination::Rd,
    cc2: CcTermination::Open,
};
const JUST_BEFORE: zx::BootDuration = zx::BootDuration::from_millis(1);
const NEAR_DEADLINE: zx::BootDuration = zx::BootDuration::from_millis(2);
const LONG_WAIT: zx::BootDuration = zx::BootDuration::from_seconds(1);
const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(200);
const UNSETTLED_TICKS: i64 = 3;
const VBUS_WAIT_FULL_TICKS: i64 =
    DEFAULT_T_DRP_TRY.into_nanos() / DEFAULT_T_TRY_CC_DEBOUNCE.into_nanos();
const FINAL_CLAMPED_TICK: zx::BootDuration = zx::BootDuration::from_nanos(
    DEFAULT_T_DRP_TRY.into_nanos() % DEFAULT_T_TRY_CC_DEBOUNCE.into_nanos(),
);
const _: () = assert!(FINAL_CLAMPED_TICK.into_nanos() > 0);

/// Builds a [`FakeTimeHarness`] configured with default `tErrorRecovery` / `tRpValueChange`, zero
/// attach/exit debounce for fast setup, and `PortType::Drp(try_role)`.
fn try_snk_harness(
    try_role: TryRole,
    configure: impl FnOnce(TypecPort) -> TypecPort,
) -> FakeTimeHarness {
    FakeTimeHarness::new(OPEN, |port| {
        configure(
            port.with_port_type(PortType::Drp(try_role))
                .with_sink_debug_accessory_mode(false)
                .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
                .with_rp_value_change(DEFAULT_T_RP_VALUE_CHANGE),
        )
    })
}

/// Presents a Sink-capable partner (`SRC.Rd`) with VBUS at `vSafe0V` so a `Try.SNK`-enabled DRP
/// enters `Try.SNK` instead of `Attached.SRC`.
fn attach_sink_partner(h: &mut FakeTimeHarness) {
    h.cc_alert(SRC_CC1, None).unwrap();
}

/// Drives a `Try.SNK`-enabled port through `Try.SNK` with no `SNK.Rp` into `TryWait.SRC`.
fn enter_try_wait_src(h: &mut FakeTimeHarness) {
    attach_sink_partner(h);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
}

fn pending_timer(h: &FakeTimeHarness) -> &'static str {
    h.tcpc.port.state.lock().pending_timer()
}

#[derive(Debug, PartialEq, Eq)]
struct TryTelemetry {
    entries: u64,
    sinks: u64,
}

fn try_telemetry(h: &FakeTimeHarness) -> TryTelemetry {
    let telemetry = &h.tcpc.port.state.lock().machine.telemetry;
    TryTelemetry { entries: telemetry.try_snk_count, sinks: telemetry.try_snk_sink_count }
}

/// Verifies that a Sink-only partner sends a Sink-preferring DRP through `Try.SNK` (`Rd/Rd`, VBUS
/// off, discharge stopped) and `TryWait.SRC` into `Attached.SRC` with VBUS, and that
/// `TryWait.SRC` re-samples CC every `tTryCCDebounce` (for controllers whose `CC_STATUS` settles
/// after a `ROLE_CONTROL` `Rd -> Rp` switch without raising a fresh CC alert) so a passive UFP
/// still attaches before `tDRPTry` (R2.5 §4.5.2.2.12-13).
#[fuchsia::test]
fn test_try_snk_sink_only_partner_attaches_as_source() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::STATIC_RD));
    assert_eq!(h.tcpc.discharge_writes.lock().last(), Some(&false));
    assert!(!h.tcpc.is_vbus_discharge_armed());

    // With our `Rd`, a passive Sink shows `Open`; no `SNK.Rp` for `tTryCCDebounce` after `tDRPTry`.
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.advance_to_expiry(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&STATIC_RP));
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false], "no VBUS before Attached.SRC");

    // The partner's `Rd` settles after a few ticks, without a CC alert.
    for _ in 0..UNSETTLED_TICKS {
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    }
    h.tcpc.set_cc(SRC_CC1);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(pending_timer(&h), "try_wait_src_debounce");
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false, true]);
    assert_eq!(*h.tcpc.source_enabled_at_attach.lock(), Some(true));
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });
}

/// Verifies that a DRP partner that answers `Try.SNK`'s `Rd/Rd` with `Rp` and VBUS attaches the
/// port as a Sink, and that `Rp` seen before `tDRPTry` has elapsed is not acted on (R2.5
/// §4.5.2.2.12.2).
#[fuchsia::test]
fn test_try_snk_drp_partner_becomes_source() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance_to_expiry(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.advance_to_expiry(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(*h.tcpc.sink_writes.lock(), vec![false, true]);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 1 });
    let inspector = fuchsia_inspect::Inspector::default();
    h.tcpc.record_typec_inspect(inspector.root());
    h.run(async move {
        assert_data_tree!(inspector, root: contains {
            typec_state: "Attached.SNK",
            port_type: "drp",
            try_role: "sink",
            try_snk_count: 1u64,
            try_snk_sink_count: 1u64,
        });
    });
}

/// Verifies that `Rp` without VBUS keeps the port in `Try.SNK` without a time bound until VBUS
/// appears, then commits `Attached.SNK` (R2.5 §4.5.2.2.12.2).
#[fuchsia::test]
fn test_try_snk_rp_without_vbus_waits_and_attaches_on_vbus() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(SNK_CC1);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    h.advance(LONG_WAIT);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(!h.tcpc.is_busy());

    h.tcpc.set_vbus_present(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 1 });
}

/// Verifies that losing `Rp` while waiting for VBUS in `Try.SNK` transitions to `TryWait.SRC`
/// after `tTryCCDebounce` (R2.5 §4.5.2.2.12.2).
#[fuchsia::test]
fn test_try_snk_rp_loss_without_vbus_enters_try_wait_src() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(SNK_CC1);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
}

/// Verifies that unplugging during `Try.SNK` returns to `Unattached.SNK` once `tDRPTry` passes in
/// `TryWait.SRC` without `Rd`, without ever sourcing VBUS (R2.5 §4.5.2.2.13.2).
#[fuchsia::test]
fn test_try_snk_unplug_returns_to_unattached() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.advance(DEFAULT_T_DRP_TRY - JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::DRP_RD));
}

/// Verifies that unplugging during `TryWait.SRC` after `Rd` briefly appeared returns to
/// `Unattached.SNK` at `tDRPTry` without sourcing VBUS (R2.5 §4.5.2.2.13.2).
#[fuchsia::test]
fn test_try_wait_src_unplug_after_brief_rd_returns_to_unattached() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.cc_alert(OPEN, None).unwrap();
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });
}

/// Verifies that with `Try.SNK` disabled a DRP attaches a Sink partner straight to `Attached.SRC`.
#[fuchsia::test]
fn test_try_snk_disabled_attaches_as_source() {
    let mut h = try_snk_harness(TryRole::None, |port| port);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!h.tcpc.role_writes.lock().contains(&RoleControl::STATIC_RD));
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false, true]);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 0, sinks: 0 });
}

/// Verifies that a Source attach reached through `TryWait.SRC` fails, is held, retried, and torn
/// down on a lost supply like any Source attach, and that retries do not repeat `Try.SNK`, which
/// a port uses only once per connection (R2.5 §4.5.1.4.1).
#[fuchsia::test(logging = false)]
fn test_try_wait_src_attach_failure_and_supply_loss() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);

    h.tcpc.fail_source_write.store(true, Ordering::SeqCst);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "attach_failed");

    h.tcpc.fail_source_write.store(false, Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.retry_source_attach(None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    // Initial boot-unknown cleanup `false`, failed `write_vbus_source(true)` cleanup `false`,
    // then `true` once retry succeeds.
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false, false, true]);

    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.handle_source_supply_lost(None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "supply_lost");
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.retry_source_attach(None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false, false, true, false, true]);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });
}

/// Verifies that `TryWait.SRC` with `SRC.Rd` present and VBUS above `vSafe0V` arms VBUS
/// discharge, and on timeout exits through `ErrorRecovery` (R2.5 §4.5.2.2.2) to `Unattached.SNK`
/// with no timer pending and its wake lease released.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_without_vsafe0v_ends_through_error_recovery() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    let (lease, lease_peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    // `SRC.Rd` keeps the port waiting past `tDRPTry` into `WaitingForVbus`.
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.advance(DISCHARGE_TIMEOUT - DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    h.advance_to_expiry(DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::DRP_RD));
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
    assert!(!h.tcpc.is_busy());
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);
    assert!(is_lease_closed(&lease_peer));
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 1);
}

/// Verifies that when stopping the `AttachWait.SRC` discharge fails on `Try.SNK` entry, the
/// surviving discharge timer retries the disarm without restarting connection detection, so
/// `Rd/Rd` stays presented.
#[fuchsia::test(logging = false)]
fn test_try_snk_failed_disarm_keeps_rd_rd() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.tcpc.set_vsafe0v(false);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.set_vsafe0v(true);
    h.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    h.vbus_alert(None).unwrap();
    h.tcpc.fail_discharge_write.store(false, Ordering::SeqCst);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(h.tcpc.is_vbus_discharge_armed());
    let toggles = h.tcpc.toggle_count.load(Ordering::SeqCst);

    // The partner answers with `Rp` but no VBUS, so the port stays in `Try.SNK` past the timeout.
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(SNK_CC1);
    h.advance(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::STATIC_RD));
    assert_eq!(h.tcpc.toggle_count.load(Ordering::SeqCst), toggles);
}

/// Verifies that Inspect names the `Try.SNK` timers, disabling leaves `Try.SNK` for `Disabled`
/// with no timer pending, and re-enabling resets `try_snk_state` so the next `SRC.Rd` enters
/// `Try.SNK` again.
#[fuchsia::test]
fn test_try_snk_interrupted_by_disable() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    assert_eq!(pending_timer(&h), "drp_try");
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(pending_timer(&h), "try_cc_debounce");
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_enabled(false, None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(pending_timer(&h), "none");
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::FORCE_OPEN));

    h.advance(DEFAULT_T_ERROR_RECOVERY);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_enabled(true, None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 2, sinks: 0 });
}

/// Verifies that register-reset recovery leaves `Try.SNK` cleanly for `Unattached.SNK` with no
/// timer pending and resets `try_snk_state` so the next `SRC.Rd` enters `Try.SNK`.
#[fuchsia::test]
fn test_try_snk_interrupted_by_reset() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(pending_timer(&h), "drp_try");
    h.tcpc.set_cc(OPEN);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.recover_from_reset(None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::DRP_RD));

    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 2, sinks: 0 });
}

/// Verifies that register-reset recovery leaves `TryWait.SRC` cleanly for `Unattached.SNK` with no
/// timer pending and resets `try_snk_state` so the next `SRC.Rd` enters `Try.SNK`.
#[fuchsia::test]
fn test_try_wait_src_interrupted_by_reset() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);
    assert_eq!(pending_timer(&h), "try_cc_debounce");
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.recover_from_reset(None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::DRP_RD));

    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 2, sinks: 0 });
}

/// Verifies that switching `PortType` to `Sink` tears down `Try.SNK` through `ErrorRecovery`
/// before entering `Unattached.SNK` with no timer pending and without sourcing VBUS.
#[fuchsia::test]
fn test_try_snk_interrupted_by_port_type_change() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_port_type(PortType::Sink, None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.port_type(), PortType::Sink);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::FORCE_OPEN));
    h.advance(DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);
}

/// Verifies that VBUS rising after `TryWait.SRC` was entered at `vSafe0V` (e.g. a partner driving
/// it) with `SRC.Rd` stable starts VBUS discharge, so the wait still ends through `ErrorRecovery`
/// with no timer pending.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_vbus_rising_after_entry_ends_through_error_recovery() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    enter_try_wait_src(&mut h);
    assert!(!h.tcpc.is_vbus_discharge_armed());

    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.advance(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    h.advance(DEFAULT_T_ERROR_RECOVERY - JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::FORCE_OPEN));
    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
    assert!(!h.tcpc.is_busy());
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);
}

/// Verifies that `SRC.Rd` appearing just before `tDRPTry` expires in `TryWait.SRC` still requires a
/// full `try_wait_src_debounce` (`170ms` library extension) before committing `Attached.SRC`.
#[fuchsia::test]
fn test_try_wait_src_rd_near_deadline_gets_full_try_wait_src_debounce() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);

    h.advance(DEFAULT_T_DRP_TRY - NEAR_DEADLINE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.cc_alert(SRC_CC1, None).unwrap();

    h.advance(NEAR_DEADLINE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);

    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE - NEAR_DEADLINE - JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false, true]);
}

/// Verifies that losing `SRC.Rd` via `handle_cc_status` while debouncing past `tDRPTry` in
/// `TryWait.SRC` exits immediately to `Unattached.SNK` without waiting another `tTryCCDebounce`
/// (R2.5 §4.5.2.2.13.2).
#[fuchsia::test]
fn test_try_wait_src_rd_loss_past_drp_try_debouncing_exits_immediately() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);
    h.advance(DEFAULT_T_DRP_TRY - NEAR_DEADLINE);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(NEAR_DEADLINE + JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
}

/// Verifies that losing `SRC.Rd` observed during `handle_vbus_change` while `WaitingForVbus` past
/// `tDRPTry` in `TryWait.SRC` exits immediately to `Unattached.SNK` without waiting another
/// `tTryCCDebounce` (R2.5 §4.5.2.2.13.2).
#[fuchsia::test]
fn test_try_wait_src_rd_loss_past_drp_try_waiting_for_vbus_exits_immediately() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(pending_timer(&h), "none");
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
}

/// Verifies that `TryWait.SRC` still exits through `ErrorRecovery` with no pending timer and its
/// wake lease released when VBUS stays above `vSafe0V` and discharge writes fail.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_failed_discharge_write_still_times_out() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());

    let (lease, lease_peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.advance(DISCHARGE_TIMEOUT - DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    h.advance(DEFAULT_T_ERROR_RECOVERY - JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::FORCE_OPEN));
    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
    assert!(!h.tcpc.is_busy());
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that a brief `SNK.Open` shorter than `tTryCCDebounce` while `Try.SNK` waits for VBUS
/// restarts `tTryCCDebounce` without entering `TryWait.SRC` (R2.5 §4.5.2.2.12.2).
#[fuchsia::test]
fn test_try_snk_waiting_for_vbus_tolerates_brief_open() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(SNK_CC1);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    // Brief PD traffic pulse to `SNK.Open` shorter than `tTryCCDebounce`.
    h.cc_alert(OPEN, None).unwrap();
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE - JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.tcpc.set_vbus_present(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 1 });
}

/// Verifies that a failed Sink attach from `Try.SNK` holds the partner in `AttachWait.SNK`
/// without incrementing `try_snk_sink_count`.
#[fuchsia::test(logging = false)]
fn test_try_snk_failed_sink_attach_keeps_try_snk_sink_count_zero() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    h.tcpc.fail_attach.store(true, Ordering::SeqCst);
    attach_sink_partner(&mut h);
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });
}

/// Verifies that a second consecutive `TryWait.SRC` discharge timeout holds an attachable Sink
/// partner in `AttachWait.SRC` (`discharge_timeout`) until unplug rather than disabling the port or
/// cycling through `ErrorRecovery` indefinitely.
#[fuchsia::test(logging = false)]
fn test_repeated_try_wait_src_discharge_timeout_holds_partner() {
    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_discharge_timeout(DISCHARGE_TIMEOUT).with_error_recovery(zx::BootDuration::ZERO)
    });
    // First cycle: `Try.SNK` -> `TryWait.SRC` with residual VBUS -> `ErrorRecovery` ->
    // `Unattached.SNK`.
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    // Second cycle: re-entering `AttachWait.SRC` while VBUS stays above `vSafe0V` holds the Sink
    // partner in `AttachWait.SRC` (`discharge_timeout`) until unplug.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "discharge_timeout");
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that `TypecPort::with_drp_try` and `TypecPort::with_try_cc_debounce` govern the
/// `Try.SNK` -> `TryWait.SRC` and `TryWait.SRC` -> `Unattached.SNK` timer boundaries.
#[fuchsia::test]
fn test_custom_try_snk_and_try_cc_debounce_durations() {
    const CUSTOM_DRP_TRY: zx::BootDuration = zx::BootDuration::from_millis(75);
    const CUSTOM_TRY_CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_drp_try(CUSTOM_DRP_TRY).with_try_cc_debounce(CUSTOM_TRY_CC_DEBOUNCE)
    });
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.advance_to_expiry(CUSTOM_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.advance_to_expiry(CUSTOM_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.advance(CUSTOM_DRP_TRY - JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that `SRC.Rd/SRC.Rd` keeps `TryWait.SRC` parked past `tDRPTry` with no timer pending
/// and the wake lease released, and attaches on a subsequent single-pin `SRC.Rd` after
/// `try_wait_src_debounce`.
#[fuchsia::test]
fn test_try_wait_src_rd_rd_parks_past_drp_try_and_attaches_on_single_rd() {
    let rd_rd = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRd);
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);

    // `SRC.Rd` restarts the tick on the caller's lease; `SRC.Rd/SRC.Rd` follows before it ends.
    let (lease, lease_peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    h.cc_alert(rd_rd, None).unwrap();
    h.advance(DEFAULT_T_DRP_TRY + DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(pending_timer(&h), "none");
    assert!(!h.tcpc.is_busy());
    assert_eq!(h.tcpc.active_debounce_direction(), None);
    assert!(is_lease_closed(&lease_peer));
    h.advance(LONG_WAIT);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(pending_timer(&h), "try_wait_src_debounce");
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that a parked `SRC.Rd/SRC.Rd` `TryWait.SRC` state exits to `Unattached.SNK`
/// immediately once neither pin has `SRC.Rd` (R2.5 §4.5.2.2.13.2).
#[fuchsia::test]
fn test_try_wait_src_rd_rd_parked_exits_to_unattached_when_unplugged() {
    let rd_rd = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRd);
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);
    h.cc_alert(rd_rd, None).unwrap();
    h.advance(DEFAULT_T_DRP_TRY + DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(pending_timer(&h), "none");
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that an `SNK.Rp` level rise mid-`tTryCCDebounce` in `Try.SNK` commits the lower base
/// `Rp` level at `Attached.SNK` and debounces the rise for `tRpValueChange` (R2.5 §4.5.2.3.1.2).
#[fuchsia::test]
fn test_try_snk_rp_rise_during_try_cc_debounce_debounces_rp_value_change() {
    let snk_cc1_3a0 = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(SNK_CC1);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.advance(JUST_BEFORE);
    h.cc_alert(snk_cc1_3a0, None).unwrap();
    h.tcpc.events.lock().clear();
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE - JUST_BEFORE);

    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.sink_rp_level(), Some(RpValue::Default));
    assert_eq!(pending_timer(&h), "rp_value_change");
    assert_eq!(*h.tcpc.events.lock(), vec!["attached:Sink:lease=false"]);

    h.advance_to_expiry(DEFAULT_T_RP_VALUE_CHANGE);
    assert_eq!(h.tcpc.sink_rp_level(), Some(RpValue::Rp3_0A));
    assert_eq!(
        *h.tcpc.events.lock(),
        vec!["attached:Sink:lease=false", "sink_rp:Rp3_0A:lease=false"]
    );
}

/// Verifies that an `SNK.Rp` level rise while waiting for VBUS in `Try.SNK` commits the lower
/// base `Rp` level and debounces the rise for `tRpValueChange`.
#[fuchsia::test]
fn test_try_snk_rp_rise_while_waiting_for_vbus_debounces_rp_value_change() {
    let snk_cc1_3a0 = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(SNK_CC1);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(pending_timer(&h), "none");

    h.cc_alert(snk_cc1_3a0, None).unwrap();
    h.tcpc.events.lock().clear();
    h.tcpc.set_vbus_present(true);
    h.vbus_alert(None).unwrap();

    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.sink_rp_level(), Some(RpValue::Default));
    assert_eq!(pending_timer(&h), "rp_value_change");

    h.advance(DEFAULT_T_RP_VALUE_CHANGE);
    assert_eq!(h.tcpc.sink_rp_level(), Some(RpValue::Rp3_0A));
    assert_eq!(
        *h.tcpc.events.lock(),
        vec!["attached:Sink:lease=false", "sink_rp:Rp3_0A:lease=false"]
    );
}

/// Verifies that an `SNK.Rp` level rise sampled only when `tTryCCDebounce` expires still commits
/// the lower base `Rp` level and debounces `tRpValueChange`.
#[fuchsia::test]
fn test_try_snk_rp_rise_at_try_cc_debounce_expiry_debounces_rp_value_change() {
    let snk_cc1_3a0 = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(SNK_CC1);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.tcpc.set_cc(snk_cc1_3a0);
    h.tcpc.events.lock().clear();
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.sink_rp_level(), Some(RpValue::Default));
    assert_eq!(pending_timer(&h), "rp_value_change");

    h.advance(DEFAULT_T_RP_VALUE_CHANGE);
    assert_eq!(h.tcpc.sink_rp_level(), Some(RpValue::Rp3_0A));
}

/// Verifies that a `CC_STATUS` read error when `Try.SNK` `tDRPTry` expires recovers to
/// `Unattached.SNK`, leaving no timer pending and releasing the wake lease.
#[fuchsia::test(logging = false)]
fn test_try_snk_drp_try_expiry_read_error_cleans_up_timer_and_lease() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    let (lease, lease_peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.tcpc.set_cc_err("cc read failed on drp_try expiry");
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that an `is_vbus_safe0v` read error on `TryWait.SRC` expiry clears the phase-owned
/// deadline through `Unattached` and allows a subsequent cycle to attach as Source.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_vsafe0v_read_error_clears_deadline_and_recovers() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    enter_try_wait_src(&mut h);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.set_vsafe0v_err_once("vsafe0v read failed on try_wait_src tick");
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.port.state.lock().machine.try_deadline(), None);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that a `read_cc_status` failure on `TryWait.SRC` expiry with an unarmed
/// `discharge_timer` (and failing `resample_cc`) still clears `discharge_timer`, the phase
/// deadline, and the duplicated wake lease via `PortState::cancel_debounce`.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_cc_read_error_clears_unarmed_discharge_timer_and_lease() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    let (lease, lease_peer) = zx::EventPair::create();
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    h.tcpc.set_vsafe0v(false);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());
    assert!(h.tcpc.port.state.lock().machine.try_deadline().is_some());
    assert!(!is_lease_closed(&lease_peer));

    h.tcpc.set_cc_err("cc read failed on try_wait_src tick");
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
    assert!(!h.tcpc.port.state.lock().runner.discharge_timer.is_active());
    assert_eq!(h.tcpc.port.state.lock().machine.try_deadline(), None);
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that a `read_cc_status` failure on `AttachWait.SRC` `tCCDebounce` expiry with an
/// unarmed `discharge_timer` (and failing `resample_cc`) also clears `discharge_timer` and its
/// wake lease via `PortState::cancel_debounce`.
#[fuchsia::test(logging = false)]
fn test_attach_wait_src_cc_read_error_clears_unarmed_discharge_timer_and_lease() {
    let mut h = try_snk_harness(TryRole::None, |port| {
        port.with_cc_debounce(DEFAULT_T_CC_DEBOUNCE).with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    let (lease, lease_peer) = zx::EventPair::create();
    h.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, Some(lease)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());
    assert!(!is_lease_closed(&lease_peer));

    h.tcpc.set_cc_err("cc read failed on attach_wait_src tCCDebounce expiry");
    h.advance(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(pending_timer(&h), "none");
    assert!(!h.tcpc.port.state.lock().runner.discharge_timer.is_active());
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that once `SRC.Rd` has held for `try_wait_src_debounce` in `TryWait.SRC` while VBUS
/// is still above `vSafe0V`, the port stops debouncing (`!is_busy()`) and commits `Attached.SRC`
/// immediately when `handle_vbus_change` observes `vSafe0V` (R2.5 §4.5.2.2.13.2).
#[fuchsia::test]
fn test_try_wait_src_waiting_for_vbus_attaches_on_vbus_change() {
    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_discharge_timeout(DEFAULT_DISCHARGE_TIMEOUT)
    });
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(pending_timer(&h), "discharge_timeout");
    assert!(!h.tcpc.is_busy());

    *h.tcpc.cc_err_once.lock() = Some("unexpected CC poll while waiting for vSafe0V");
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE * UNSETTLED_TICKS);
    assert!(h.tcpc.cc_err_once.lock().is_some());
    *h.tcpc.cc_err_once.lock() = None;
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false, true]);
}

/// Verifies that unsettled `Open` in `TryWait.SRC` with positive `tDRPTry` and zero
/// `tTryCCDebounce` sleeps `tDRPTry` cleanly without spinning before exiting to `Unattached.SNK`.
#[fuchsia::test]
fn test_try_wait_src_open_with_zero_try_cc_debounce_sleeps_drp_try() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_try_cc_debounce(zx::BootDuration::ZERO));
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(pending_timer(&h), "try_cc_debounce");
    h.advance_to_expiry(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that zero `tDRPTry` and zero `tTryCCDebounce` progress through `Try.SNK` and
/// `TryWait.SRC` without spinning, both exiting on `Open` and settling on `WaitingForVbus` when
/// VBUS is above `vSafe0V`.
#[fuchsia::test]
fn test_try_snk_and_try_wait_src_zero_timers_settle_without_spinning() {
    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_cc_debounce(JUST_BEFORE)
            .with_drp_try(zx::BootDuration::ZERO)
            .with_try_cc_debounce(zx::BootDuration::ZERO)
            .with_try_wait_src_debounce(zx::BootDuration::ZERO)
            .with_try_snk_cooldown(zx::BootDuration::ZERO)
    });
    let tcpc = Arc::clone(&h.tcpc);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    let (guard, rx) = h.run(tcpc.vsafe0v_read.arm());
    h.advance(JUST_BEFORE);
    h.run(rx).unwrap();
    tcpc.set_cc(OPEN);
    drop(guard);
    h.run(tcpc.wait_for_debounce());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });

    h.cc_alert(SRC_CC1, None).unwrap();
    let (guard, rx) = h.run(tcpc.vsafe0v_read.arm());
    h.advance(JUST_BEFORE);
    h.run(rx).unwrap();
    tcpc.set_vsafe0v(false);
    drop(guard);
    h.run(tcpc.wait_for_debounce());
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!tcpc.is_busy());
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 2, sinks: 0 });
    tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that positive `tDRPTry` and zero `tTryCCDebounce` settle in `WaitingForVbus` when
/// `SRC.Rd` is presented while VBUS is above `vSafe0V` and attach on `handle_vbus_change`.
#[fuchsia::test]
fn test_try_wait_src_rd_above_vsafe0v_with_zero_try_cc_debounce_settles() {
    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_try_cc_debounce(zx::BootDuration::ZERO)
            .with_try_wait_src_debounce(zx::BootDuration::ZERO)
    });
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.cc_alert(SRC_CC1, None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.wait_for_debounce());
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.is_busy());
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that a persistent `ROLE_CONTROL` failure on entering `Try.SNK` counts in
/// `enable_failure_count` and falls through after `tDRPTry` + `tTryCCDebounce` to `TryWait.SRC`,
/// where writing `STATIC_RP` succeeds once bus writes recover.
#[fuchsia::test(logging = false)]
fn test_try_snk_failed_role_write_counts_and_falls_through() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port.with_cc_debounce(JUST_BEFORE));
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(*h.tcpc.presented_role.lock(), RoleControl::DRP_RD);

    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert_eq!(*h.tcpc.presented_role.lock(), RoleControl::DRP_RD);

    // Hardware latched presenting `Rp/Rp` (`DRP_RP` without toggling) cannot sense `SNK.Rp`, so
    // `Try.SNK` falls through to `TryWait.SRC` after `tDRPTry` + `tTryCCDebounce`.
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    *h.tcpc.presented_role.lock() = RoleControl::DRP_RP;
    h.tcpc.toggling.store(false, Ordering::SeqCst);
    h.tcpc.set_cc(SNK_CC1);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(*h.tcpc.presented_role.lock(), STATIC_RP);
}

/// Verifies that when a failed `Try.SNK` `ROLE_CONTROL` write leaves cached `role_control` at
/// `DRP_RD` while the wire still surfaces `SNK.Rp`, `Attached.SNK` commits single-pin `Rd/Open`
/// before opening the Sink path once bus writes recover.
#[fuchsia::test(logging = false)]
fn test_try_snk_stale_role_cache_commits_rd_on_sink_attach() {
    let single_pin_rd_cc1 =
        RoleControl::STATIC_RD.resolved(PowerRole::Sink, Some(fconnector::Orientation::Normal));
    let mut h = try_snk_harness(TryRole::Sink, |port| port.with_cc_debounce(JUST_BEFORE));
    h.sync(None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::DRP_RD));

    // Model an ACK error where the chip switched terminations on the wire while cached
    // `role_control` remained `DRP_RD` (`drp = true`).
    *h.tcpc.presented_role.lock() = RoleControl::STATIC_RD;
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.tcpc.role_writes.lock().clear();
    h.tcpc.set_cc(SNK_CC1);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(*h.tcpc.role_writes.lock(), vec![single_pin_rd_cc1]);
    assert_eq!(h.tcpc.role_control(), Some(single_pin_rd_cc1));
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 1 });
}

/// Verifies that a persistent `ROLE_CONTROL` failure on entering `TryWait.SRC` counts in
/// `enable_failure_count`, never sources VBUS when `Rd/Rd` stays on the pins, and exits to
/// `Unattached.SNK` after `tDRPTry`.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_failed_role_write_exits_at_drp_try_without_vbus() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert_eq!(*h.tcpc.presented_role.lock(), RoleControl::STATIC_RD);

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);
}

/// Verifies that when a failed `TryWait.SRC` `ROLE_CONTROL` write leaves cached `role_control` at
/// `STATIC_RD` while `SRC.Rd` is sampled, `attach_partner` blocks 5V VBUS sourcing
/// (`attach_failed`) until `STATIC_RP` is written on retry.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_stale_role_cache_blocks_5v_and_recovers_on_retry() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));

    // Model an ACK error where `Rp/Rp` took effect on the wire while cached `role_control` stayed
    // `STATIC_RD` (`drp = false`): while writes still fail, 5V sourcing must be refused.
    *h.tcpc.presented_role.lock() = STATIC_RP;
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "attach_failed");
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);

    // Keep wire terminations at `STATIC_RP` so CC sampling still sees `SRC.Rd`, allow writes, and
    // verify `retry_source_attach` writes `STATIC_RP` before enabling 5V VBUS.
    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    h.tcpc.role_writes.lock().clear();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.retry_source_attach(None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(*h.tcpc.role_writes.lock(), vec![STATIC_RP]);
    assert_eq!(h.tcpc.role_control(), Some(STATIC_RP));
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false, true]);
}

/// Verifies that `handle_vbus_fault` holds a `SRC.Rd` partner in `AttachWait.SRC` (`vbus_fault`)
/// during `TryWait.SRC`, while leaving an `Open` `TryWait.SRC` port untouched until `tDRPTry`.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_vbus_fault_holds_single_rd_and_ignores_open() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);

    // No partner termination on CC: `handle_vbus_fault` does not invent a held partner.
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.handle_vbus_fault(None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.vbus_fault_count, 0);

    // With `SRC.Rd` on one pin, `handle_vbus_fault` moves the partner to held (`vbus_fault`).
    h.cc_alert(SRC_CC1, None).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.handle_vbus_fault(None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "vbus_fault");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.vbus_fault_count, 1);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);
}

/// Verifies that `SNK.Rp` on both pins during `Try.SNK` is treated as absent, falling through to
/// `TryWait.SRC` after `tDRPTry` + `tTryCCDebounce` and exiting to `Unattached.SNK` at `tDRPTry`
/// (R2.5 §4.5.2.2.12.2).
#[fuchsia::test]
fn test_try_snk_rp_rp_falls_through_to_try_wait_src_and_unattached() {
    let rp_rp = CcStatus::new(CcPinState::SnkDefault, CcPinState::SnkDefault);
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    h.tcpc.set_cc(rp_rp);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());

    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });
}

/// Verifies that switching `PortType` to `Sink` during `TryWait.SRC` clears the `tDRPTry`
/// deadline and `try_cc_debounce` timer cleanly and exits through `ErrorRecovery` while preserving
/// active residual VBUS discharge until `vSafe0V`.
#[fuchsia::test]
fn test_try_wait_src_port_type_change_cleans_deadline_and_discharge() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.port.state.lock().machine.try_deadline().is_some());

    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_port_type(PortType::Sink, None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.port_type(), PortType::Sink);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::FORCE_OPEN));
    assert_eq!(h.tcpc.port.state.lock().machine.try_deadline(), None);
    assert_eq!(pending_timer(&h), "error_recovery");
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.advance(DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_writes.lock().last(), Some(&RoleControl::STATIC_RD));
    assert_eq!(pending_timer(&h), "discharge_timeout");
    assert!(!h.tcpc.is_busy());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);

    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert_eq!(pending_timer(&h), "none");
}

/// Verifies that two consecutive `TryWait.SRC` discharge timeouts hold an attachable Sink partner
/// (`discharge_timeout`) even when `AttachWait.SRC` saw `vSafe0V` on re-entry and stepped through
/// `Try.SNK`, then release to `Unattached.SNK` when unplugged.
#[fuchsia::test(logging = false)]
fn test_repeated_try_wait_src_discharge_timeout_via_try_snk_holds_and_recovers() {
    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_discharge_timeout(DISCHARGE_TIMEOUT).with_error_recovery(zx::BootDuration::ZERO)
    });
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    // Re-enter `AttachWait.SRC` with `vSafe0V` so the port returns through `Try.SNK` before VBUS
    // lingers above `vSafe0V` again in `TryWait.SRC`.
    h.tcpc.set_vsafe0v(true);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DISCHARGE_TIMEOUT);

    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!h.tcpc.is_disabled());
    assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "discharge_timeout");
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 2);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that `Try.SNK` switches once to single-pin `Rd` and polls `tTryCCDebounce` up to
/// `tDRPTry` while live VBUS is present with `Looking4Connection` or `Open`, then attaches as
/// `Attached.SNK` once `SNK.Rp` appears.
#[fuchsia::test]
fn test_try_snk_polls_while_vbus_present_with_open_or_looking4conn_then_attaches_sink() {
    let single_pin_rd_cc1 =
        RoleControl::STATIC_RD.resolved(PowerRole::Sink, Some(fconnector::Orientation::Normal));
    for unsettled_cc in [CcStatus::LOOKING4CONNECTION, OPEN] {
        let mut h = try_snk_harness(TryRole::Sink, |port| port);
        attach_sink_partner(&mut h);
        h.tcpc.role_writes.lock().clear();
        h.tcpc.set_vbus_level(VbusLevel::Present);
        h.tcpc.set_cc(unsettled_cc);

        h.advance(DEFAULT_T_DRP_TRY);
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
        assert_eq!(h.tcpc.role_control(), Some(single_pin_rd_cc1));
        assert_eq!(*h.tcpc.role_writes.lock(), vec![single_pin_rd_cc1]);
        assert!(!h.tcpc.is_vbus_discharge_armed());
        assert_eq!(pending_timer(&h), "try_cc_debounce");

        for _ in 0..UNSETTLED_TICKS {
            h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
            assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
            assert!(!h.tcpc.role_writes.lock().contains(&STATIC_RP));
            assert_eq!(h.tcpc.role_writes.lock().len(), 1);
        }

        h.tcpc.set_cc(SNK_CC1);
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 1 });
        h.cancel_scope();
    }
}

/// Verifies that exceeding the `tDRPTry` VBUS-wait bound in `Try.SNK` enters `TryWait.SRC`
/// without arming hardware discharge on live VBUS and exits to `Unattached.SNK` at `tDRPTry`
/// when CC stays `Open`.
#[fuchsia::test(logging = false)]
fn test_try_snk_vbus_wait_expiry_enters_try_wait_src_without_clamping_live_vbus() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    attach_sink_partner(&mut h);
    h.tcpc.discharge_writes.lock().clear();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(h.tcpc.port.state.lock().machine.try_deadline().is_some());

    for _ in 0..VBUS_WAIT_FULL_TICKS {
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    }
    h.advance_to_expiry(FINAL_CLAMPED_TICK);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.discharge_writes.lock().contains(&true));
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());

    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.discharge_writes.lock().contains(&true));
    assert_eq!(pending_timer(&h), "none");
}

/// Verifies that losing VBUS mid-wait in `Try.SNK` falls through on the next tick rather than
/// waiting for `tDRPTry`.
#[fuchsia::test]
fn test_try_snk_vbus_loss_during_vbus_wait_enters_try_wait_src_early() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.tcpc.set_vsafe0v(true);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
}

/// Verifies that a rogue `Rd` partner driving live 5 V VBUS in `TryWait.SRC` trips
/// `ErrorRecovery` once and then holds (`HoldReason::DischargeTimeout`) via unarmed
/// `DischargeTimeout` without clamping VBUS.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_rogue_live_vbus_with_rd_trips_discharge_timeout_without_clamping() {
    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_discharge_timeout(DISCHARGE_TIMEOUT).with_error_recovery(zx::BootDuration::ZERO)
    });
    for cycle in 1..=2 {
        h.tcpc.set_vsafe0v(true);
        attach_sink_partner(&mut h);
        h.tcpc.discharge_writes.lock().clear();
        h.tcpc.set_vbus_level(VbusLevel::Present);
        h.tcpc.set_cc(OPEN);
        h.advance(DEFAULT_T_DRP_TRY);
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        for _ in 0..VBUS_WAIT_FULL_TICKS {
            h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        }
        h.advance(FINAL_CLAMPED_TICK);
        assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
        assert!(!h.tcpc.is_vbus_discharge_armed());
        assert!(!h.tcpc.discharge_writes.lock().contains(&true));
        h.cc_alert(SRC_CC1, None).unwrap();
        assert_eq!(pending_timer(&h), "try_wait_src_debounce");
        h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
        assert_eq!(pending_timer(&h), "discharge_timeout");
        h.advance(DISCHARGE_TIMEOUT - DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
        assert!(!h.tcpc.discharge_writes.lock().contains(&true));
        assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, cycle);
        if cycle == 1 {
            assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        } else {
            assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
            assert_eq!(h.tcpc.port.state.lock().machine.partner_held_reason(), "discharge_timeout");
        }
    }
}

/// Verifies that a late live 5 V VBUS rise in `TryWait.SRC` arms an unarmed `DischargeTimeout`
/// bound without enabling hardware discharge.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_late_live_vbus_rise_bounds_without_hardware_discharge() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    enter_try_wait_src(&mut h);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.port.state.lock().runner.discharge_timer.is_active());

    h.tcpc.discharge_writes.lock().clear();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(SRC_CC1);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.discharge_writes.lock().contains(&true));
    assert_eq!(pending_timer(&h), "discharge_timeout");

    h.advance(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    h.advance(DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 1);
    assert!(!h.tcpc.discharge_writes.lock().contains(&true));
}

/// Verifies that `is_vbus_present` read errors proceed safely from `Try.SNK` to `TryWait.SRC`,
/// and fail safe on `TryWait.SRC` entry by skipping hardware discharge while keeping
/// `DischargeTimeout`.
#[fuchsia::test(logging = false)]
fn test_try_snk_and_try_wait_src_vbus_present_read_errors() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    attach_sink_partner(&mut h);
    h.tcpc.discharge_writes.lock().clear();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);

    // First error aborts `Try.SNK` VBUS wait cleanly into `TryWait.SRC` instead of entering
    // `Unattached`; second error during `EnterTryWaitSrc` skips hardware discharge while arming
    // `DischargeTimeout`.
    h.tcpc.set_vbus_present_err("simulated VBUS read error");
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.discharge_writes.lock().contains(&true));
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());

    h.tcpc.set_vbus_present(false);
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    h.advance(DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 1);
}

/// Verifies that zero `drp_try` settles `Try.SNK` VBUS wait cleanly on live VBUS without spinning.
#[fuchsia::test]
fn test_try_snk_vbus_wait_zero_drp_try_settles_without_spinning() {
    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_cc_debounce(JUST_BEFORE).with_drp_try(zx::BootDuration::ZERO)
    });
    attach_sink_partner(&mut h);
    h.advance(JUST_BEFORE);
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(h.advance(DEFAULT_T_TRY_CC_DEBOUNCE));
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_busy());
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });
}

/// Verifies that zero `try_cc_debounce` settles `Try.SNK` VBUS wait cleanly on live VBUS without
/// spinning.
#[fuchsia::test]
fn test_try_snk_vbus_wait_zero_try_cc_debounce_settles_without_spinning() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_try_cc_debounce(zx::BootDuration::ZERO));
    attach_sink_partner(&mut h);
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(h.tcpc.port.state.lock().machine.try_deadline().is_some());
    h.advance_to_expiry(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
}

/// Verifies that immediate Sink boot attach preserves cached asymmetric `Rd/Open` `ROLE_CONTROL`
/// without rewriting it.
#[fuchsia::test]
fn test_boot_sink_attach_with_asymmetric_rd_open_preserves_role_control() {
    let mut h = FakeTimeHarness::new(SNK_CC1, |port| {
        port.with_port_type(PortType::Drp(TryRole::Sink))
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
    });
    *h.tcpc.hw_role.lock() = Some(ASYMMETRIC_RD_OPEN);
    *h.tcpc.presented_role.lock() = ASYMMETRIC_RD_OPEN;
    h.tcpc.toggling.store(false, Ordering::SeqCst);

    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(h.tcpc.role_writes.lock().is_empty());
    assert_eq!(h.tcpc.role_control(), Some(ASYMMETRIC_RD_OPEN));
}

/// Verifies that `Try.SNK` and `TryWait.SRC` still commit `STATIC_RD` and `STATIC_RP` even when
/// cached `role_control` holds asymmetric `Rd/Open`.
#[fuchsia::test]
fn test_try_snk_and_try_wait_src_commit_when_role_cache_mismatches() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port.with_cc_debounce(JUST_BEFORE));
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);

    h.tcpc.port.state.lock().runner.hw.role_control = Some(ASYMMETRIC_RD_OPEN);
    h.tcpc.role_writes.lock().clear();
    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(*h.tcpc.role_writes.lock(), vec![RoleControl::STATIC_RD]);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));

    h.tcpc.set_cc(OPEN);
    h.tcpc.port.state.lock().runner.hw.role_control = Some(ASYMMETRIC_RD_OPEN);
    h.tcpc.role_writes.lock().clear();
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(*h.tcpc.role_writes.lock(), vec![STATIC_RP]);
    assert_eq!(h.tcpc.role_control(), Some(STATIC_RP));
}

/// Verifies that a reverse-orientation Sink partner (`SRC_CC2`) switches `Try.SNK` once to
/// single-pin `Open/Rd` on live VBUS and attaches as `Attached.SNK` once `SNK.Rp` appears, and
/// that a failed single-pin `ROLE_CONTROL` write counts in `enable_failure_count` and keeps
/// bounded polling active.
#[fuchsia::test(logging = false)]
fn test_try_snk_reverse_pin_live_vbus_switches_once_and_recovers_failed_write() {
    let src_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);
    let single_pin_rd_cc2 =
        RoleControl::STATIC_RD.resolved(PowerRole::Sink, Some(fconnector::Orientation::Reverse));
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    h.cc_alert(src_cc2, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.tcpc.role_writes.lock().clear();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);

    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(*h.tcpc.role_writes.lock(), vec![single_pin_rd_cc2]);
    assert_eq!(h.tcpc.role_control(), Some(single_pin_rd_cc2));

    h.tcpc.set_cc(SNK_CC2);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Reverse));
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 1 });
    drop(h);

    // Failed single-pin probe write increments `enable_failure_count` and still polls up to
    // `tDRPTry` before falling through to `TryWait.SRC`.
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    h.cc_alert(src_cc2, None).unwrap();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert!(h.tcpc.port.state.lock().machine.try_deadline().is_some());

    h.tcpc.fail_role_write.store(false, Ordering::SeqCst);
    for _ in 0..VBUS_WAIT_FULL_TICKS {
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    }
    h.advance(FINAL_CLAMPED_TICK);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
}

/// Verifies that `TryWait.SRC` rejects a toggling DRP partner (`SRC.Rd` 40ms / `Open` 40ms) under
/// its `170ms` default debounce (`DEFAULT_TRY_WAIT_SRC_DEBOUNCE`) while attaching a steady Sink
/// after `170ms`, and respects `TypecPort::with_try_wait_src_debounce`.
#[fuchsia::test]
fn test_try_wait_src_debounce_default_rejects_drp_toggling_and_custom_duration() {
    const TOGGLE_HALF_PERIOD: zx::BootDuration = zx::BootDuration::from_millis(40);
    const CUSTOM_TRY_WAIT_SRC: zx::BootDuration = zx::BootDuration::from_millis(25);

    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(pending_timer(&h), "try_wait_src_debounce");
    h.advance(TOGGLE_HALF_PERIOD);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(pending_timer(&h), "try_cc_debounce");
    h.advance(TOGGLE_HALF_PERIOD);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_T_DRP_TRY - TOGGLE_HALF_PERIOD - TOGGLE_HALF_PERIOD);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(*h.tcpc.source_writes.lock(), vec![false]);
    drop(h);

    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_try_wait_src_debounce(CUSTOM_TRY_WAIT_SRC));
    enter_try_wait_src(&mut h);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(pending_timer(&h), "try_wait_src_debounce");
    h.advance(CUSTOM_TRY_WAIT_SRC - JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that when writing `Rp/Rp` fails on entering `TryWait.SRC`, residual VBUS does not arm
/// hardware discharge while `ROLE_CONTROL` stays `STATIC_RD`, whereas live partner VBUS still
/// disarms active discharge and arms the `DischargeTimeout` bound.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_failed_role_write_skips_residual_discharge_but_bounds_partner_vbus() {
    // Subcase 1: `Residual` VBUS -> `Rp/Rp` failure skips arming hardware discharge while still
    // arming `DischargeTimeout`, and a late VBUS rise still avoids arming discharge while
    // `ROLE_CONTROL` stays `STATIC_RD`.
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.tcpc.set_vbus_present(false);
    h.tcpc.discharge_writes.lock().clear();
    h.advance(DEFAULT_T_DRP_TRY);
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert!(!h.tcpc.discharge_writes.lock().contains(&true));
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());
    drop(h);

    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    enter_try_wait_src(&mut h);
    *h.tcpc.hw_role.lock() = Some(RoleControl::STATIC_RD);
    h.tcpc.port.state.lock().runner.hw.role_control = Some(RoleControl::STATIC_RD);
    h.tcpc.discharge_writes.lock().clear();
    h.tcpc.set_vsafe0v(false);
    h.tcpc.set_vbus_present(false);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.discharge_writes.lock().contains(&true));
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());
    drop(h);

    // Subcase 2: `PartnerLive` VBUS -> even with `Rp/Rp` failing, active discharge is disarmed and
    // `DischargeTimeout` is armed.
    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_cc_debounce(JUST_BEFORE).with_discharge_timeout(DEFAULT_DISCHARGE_TIMEOUT)
    });
    h.tcpc.set_vsafe0v(false);
    attach_sink_partner(&mut h);
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.set_vsafe0v(true);
    h.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    h.advance(JUST_BEFORE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.fail_discharge_write.store(false, Ordering::SeqCst);
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    for _ in 0..VBUS_WAIT_FULL_TICKS {
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    }
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.discharge_writes.lock().clear();
    h.tcpc.fail_role_write.store(true, Ordering::SeqCst);
    h.advance(FINAL_CLAMPED_TICK);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.enable_failure_count, 1);
    assert_eq!(*h.tcpc.discharge_writes.lock(), vec![false]);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());
}

/// Verifies that a second consecutive `TryWait.SRC` discharge timeout without an attachable Sink
/// partner (`CC == Open` under live VBUS) falls back to `ErrorRecovery` instead of holding
/// `Open` in `AttachWait.SRC`.
#[fuchsia::test(logging = false)]
fn test_repeated_try_wait_src_timeout_without_rd_resets_via_error_recovery() {
    const SHORT_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_discharge_timeout(SHORT_TIMEOUT).with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
    });
    for _ in 0..2 {
        h.tcpc.set_vsafe0v(true);
        attach_sink_partner(&mut h);
        h.tcpc.set_cc(OPEN);
        h.tcpc.set_vbus_level(VbusLevel::Present);
        h.advance(DEFAULT_T_DRP_TRY);
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        for _ in 0..VBUS_WAIT_FULL_TICKS {
            h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
        }
        h.advance(FINAL_CLAMPED_TICK);
        assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
        h.advance(SHORT_TIMEOUT);
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        assert!(!h.tcpc.is_disabled());
        h.advance(DEFAULT_T_ERROR_RECOVERY);
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    }
    assert_eq!(h.tcpc.port.state.lock().machine.telemetry.discharge_timeout_count, 2);
}

/// Verifies that after `TryWait.SRC` exits to `Unattached.SNK`, a partner that re-presents `SRC.Rd`
/// within the default 500ms cooldown promotes into `AttachWait.SRC` and commits `Attached.SRC`
/// without repeating `Try.SNK` (even when `tCCDebounce` finishes past the 500ms mark), and that a
/// fresh plug-in after detaching runs `Try.SNK` again.
#[fuchsia::test]
fn test_try_snk_default_cooldown_skips_repeat_try_snk_on_reattach() {
    const REATTACH_WITHIN_COOLDOWN: zx::BootDuration = zx::BootDuration::from_millis(400);

    let mut h = try_snk_harness(TryRole::Sink, |port| port.with_cc_debounce(DEFAULT_T_CC_DEBOUNCE));
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });

    // Re-enter `AttachWait.SRC` at 400ms (< 500ms cooldown), while `tCCDebounce` finishes at 570ms
    // (> 500ms): suppressing `Try.SNK` was latched on `AttachWait.SRC` entry, so this attaches
    // straight to `Attached.SRC`.
    h.advance(REATTACH_WITHIN_COOLDOWN);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });

    // Unplugging and plugging in a fresh partner runs `Try.SNK` again.
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 2, sinks: 0 });
}

/// Verifies that once the default 500ms `Try.SNK` cooldown expires after `TryWait.SRC` exits to
/// `Unattached.SNK`, plugging in a new partner runs `Try.SNK` again instead of skipping it.
#[fuchsia::test]
fn test_try_snk_default_cooldown_expires_after_unplug() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });

    h.advance(DEFAULT_TRY_SNK_COOLDOWN);
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.cc_alert(SNK_CC1, None).unwrap();
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 2, sinks: 1 });
}

/// Verifies that a spurious `Open` CC alert while in `Unattached.SNK` does not clear an active
/// `Try.SNK` cooldown.
#[fuchsia::test]
fn test_try_snk_cooldown_survives_open_alert_in_unattached() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });
}

/// Verifies that `with_try_snk_cooldown` boundary modes behave as configured: `ZERO` resets
/// `Try.SNK` immediately on every `Unattached` entry, while `INFINITE` keeps it suppressed after a
/// long idle wait until cleared by `AttachWait.SNK`, `ErrorRecovery`, `set_enabled(false)`, or
/// `recover_from_reset`.
#[fuchsia::test]
fn test_try_snk_cooldown_zero_and_infinite() {
    const LONG_IDLE: zx::BootDuration = zx::BootDuration::from_seconds(10);

    // 1. `ZERO`: `Try.SNK` repeats immediately after `TryWait.SRC` exits to `Unattached.SNK`.
    let mut zero =
        try_snk_harness(TryRole::Sink, |port| port.with_try_snk_cooldown(zx::BootDuration::ZERO));
    enter_try_wait_src(&mut zero);
    zero.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(zero.tcpc.typec_state(), TypecState::UnattachedSnk);
    zero.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(zero.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&zero), TryTelemetry { entries: 2, sinks: 0 });
    drop(zero);

    // 2. `INFINITE`: cooldown survives a 10s idle gap, then clears after Sink attach/detach,
    // `set_enabled(false)`, and `recover_from_reset`.
    let mut inf = try_snk_harness(TryRole::Sink, |port| {
        port.with_try_snk_cooldown(zx::BootDuration::INFINITE)
    });
    enter_try_wait_src(&mut inf);
    inf.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(inf.tcpc.typec_state(), TypecState::UnattachedSnk);
    inf.advance(LONG_IDLE);
    inf.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(inf.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(try_telemetry(&inf), TryTelemetry { entries: 1, sinks: 0 });

    // Detaching after the Source attach clears suppression; a Sink attach clears another cooldown.
    inf.cc_alert(OPEN, None).unwrap();
    enter_try_wait_src(&mut inf);
    inf.advance(DEFAULT_T_DRP_TRY);
    inf.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(inf.tcpc.typec_state(), TypecState::AttachedSnk);
    inf.tcpc.set_cc(OPEN);
    inf.tcpc.set_vbus_present(false);
    inf.vbus_alert(None).unwrap();
    assert_eq!(inf.tcpc.typec_state(), TypecState::UnattachedSnk);
    inf.tcpc.set_vbus_present(true);
    inf.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(inf.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&inf), TryTelemetry { entries: 3, sinks: 0 });

    // Leaving `TryWait.SRC` with cooldown, then disabling and re-enabling clears it.
    inf.tcpc.set_cc(OPEN);
    inf.advance(DEFAULT_T_DRP_TRY);
    inf.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    inf.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(inf.tcpc.typec_state(), TypecState::UnattachedSnk);
    let tcpc = Arc::clone(&inf.tcpc);
    inf.run(tcpc.set_enabled(false, None)).unwrap();
    inf.advance(DEFAULT_T_ERROR_RECOVERY);
    let tcpc = Arc::clone(&inf.tcpc);
    inf.run(tcpc.set_enabled(true, None)).unwrap();
    inf.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(inf.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&inf), TryTelemetry { entries: 4, sinks: 0 });

    // Leaving `TryWait.SRC` with cooldown, then `recover_from_reset` clears it.
    inf.tcpc.set_cc(OPEN);
    inf.advance(DEFAULT_T_DRP_TRY);
    inf.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    inf.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(inf.tcpc.typec_state(), TypecState::UnattachedSnk);
    let tcpc = Arc::clone(&inf.tcpc);
    inf.run(tcpc.recover_from_reset(None)).unwrap();
    inf.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(inf.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&inf), TryTelemetry { entries: 5, sinks: 0 });
}

/// Verifies that switching [`TryRole`] between `PortType::Drp` variants in `Unattached` clears an
/// active `Try.SNK` cooldown without rewriting `ROLE_CONTROL` or invoking `on_unattached`, and
/// preserves an active `Attached.SRC` session without `ErrorRecovery`.
#[fuchsia::test]
fn test_set_port_type_drp_try_role_switch_preserves_session_and_clears_cooldown() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    enter_try_wait_src(&mut h);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.tcpc.role_writes.lock().clear();
    let unattached_before = h.tcpc.unattached_count.load(Ordering::SeqCst);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_port_type(PortType::Drp(TryRole::None), None)).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_port_type(PortType::Drp(TryRole::Sink), None)).unwrap();
    assert!(h.tcpc.role_writes.lock().is_empty());
    assert_eq!(h.tcpc.unattached_count.load(Ordering::SeqCst), unattached_before);

    // Cooldown was cleared by the preference change, so the next `SRC.Rd` enters `Try.SNK`.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 2, sinks: 0 });

    // Advance into `Attached.SRC`, then toggle preference to `TryRole::None`: session stays up.
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    // Toggling `TryRole` in `TryWait.SRC` preserves the in-progress session and suppression latch.
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_port_type(PortType::Drp(TryRole::None), None)).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_port_type(PortType::Drp(TryRole::Sink), None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);

    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.events.lock().clear();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_port_type(PortType::Drp(TryRole::None), None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.port_type(), PortType::Drp(TryRole::None));
    assert!(h.tcpc.events.lock().is_empty());
}

/// Verifies that an aborted `AttachWait.SRC` bounce shorter than `tCCDebounce` restores any active
/// `Try.SNK` cooldown upon returning to `Unattached.SNK`, while committing `Attached.SRC` clears
/// suppression for the next plug-in.
#[fuchsia::test]
fn test_try_snk_cooldown_survives_aborted_attach_wait_src_bounce() {
    const BOUNCE_DURATION: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = try_snk_harness(TryRole::Sink, |port| port.with_cc_debounce(DEFAULT_T_CC_DEBOUNCE));
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    // An `SRC.Rd` glitch shorter than `tCCDebounce` returns to `Unattached.SNK` and preserves the
    // remaining cooldown window, so a second `SRC.Rd` within 500ms still commits `Attached.SRC`.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance(BOUNCE_DURATION);
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 1, sinks: 0 });

    // Once `Attached.SRC` detaches, a fresh plug-in enters `Try.SNK` again.
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 2, sinks: 0 });
}

/// Verifies that toggling `TryRole` via `set_port_type` while `TrySnkState::SuppressCurrent` is
/// preserving an active `TryWait.SRC` cooldown during `AttachWait.SRC` clears the saved cooldown,
/// so aborting back to `Unattached.SNK` runs `Try.SNK` on the next plug-in.
#[fuchsia::test]
fn test_try_snk_cooldown_cleared_while_suppressed_in_attach_wait_src() {
    const BOUNCE_DURATION: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = try_snk_harness(TryRole::Sink, |port| port.with_cc_debounce(DEFAULT_T_CC_DEBOUNCE));
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    // Re-enter `AttachWait.SRC` within cooldown (`SuppressCurrent { restore_cooldown: Some(_) }`),
    // toggle `TryRole` to clear the saved cooldown, then abort back to `Unattached.SNK`.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance(BOUNCE_DURATION);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_port_type(PortType::Drp(TryRole::None), None)).unwrap();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(tcpc.set_port_type(PortType::Drp(TryRole::Sink), None)).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(try_telemetry(&h), TryTelemetry { entries: 2, sinks: 0 });
}

/// Verifies that when `TryWait.SRC` armed residual discharge (`vbus_seen_below_present = true`) and
/// later exits to `Unattached.SNK` while a partner is driving 5 V VBUS, `plan_unattached_power`
/// re-checks `is_vbus_present()` and disarms discharge instead of clamping partner VBUS.
#[fuchsia::test]
fn test_try_wait_src_residual_discharge_disarms_on_live_vbus_exit_to_unattached() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.tcpc.set_vbus_present(false);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.advance(DEFAULT_T_DRP_TRY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.is_vbus_discharge_armed());
}

/// Verifies that when `EnterTrySnk` failed to disarm discharge and left unconfirmed-enabled
/// discharge, entering `TryWait.SRC` with VBUS at `vSafe0V` still disarms it cleanly.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_vsafe0v_disarms_unconfirmed_discharge_from_failed_try_snk_disarm() {
    let mut h =
        try_snk_harness(TryRole::Sink, |port| port.with_discharge_timeout(DISCHARGE_TIMEOUT));
    h.tcpc.set_vsafe0v(false);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.set_vsafe0v(true);
    h.tcpc.fail_discharge_write.store(true, Ordering::SeqCst);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.fail_discharge_write.store(false, Ordering::SeqCst);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
}

/// Verifies that a `vSafe0V` bounce to live 5 V VBUS during `TryWait.SRC` disarms hardware
/// discharge instead of clamping partner VBUS, while keeping `DischargeTimeout` bounded.
#[fuchsia::test(logging = false)]
fn test_try_wait_src_vsafe0v_bounce_to_live_vbus_disarms_and_rebounds_timeout() {
    const VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = try_snk_harness(TryRole::Sink, |port| {
        port.with_vsafe0v_debounce(VSAFE0V_DEBOUNCE).with_discharge_timeout(DISCHARGE_TIMEOUT)
    });
    attach_sink_partner(&mut h);
    h.tcpc.set_cc(OPEN);
    h.tcpc.set_vsafe0v(false);
    h.tcpc.set_vbus_present(false);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    // Brief `vSafe0V` dip starts `vsafe0v_timer`, then partner drives 5 V live VBUS before
    // `vsafe0v_debounce` expires: bounce handling disarms discharge and keeps `DischargeTimeout`.
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.port.state.lock().runner.discharge_timer.is_active());

    // Partner asserts `SRC.Rd` so `TryWait.SRC` stays past `tDRPTry` waiting for `vSafe0V`,
    // proving the re-armed `DischargeTimeout` still bounds it via `ErrorRecovery`.
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance(DISCHARGE_TIMEOUT);
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    h.advance(DEFAULT_T_ERROR_RECOVERY);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that the final clamped tick of `Try.SNK` live-VBUS polling does not issue an
/// unnecessary `is_vbus_present()` bus read before falling through to `TryWait.SRC`.
#[fuchsia::test]
fn test_try_snk_final_clamped_tick_skips_vbus_present_read() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    for _ in 0..VBUS_WAIT_FULL_TICKS {
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    }
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);

    // At `vbus_wait_deadline`, only `EnterTryWaitSrc` (`classify_try_wait_src_vbus`) reads
    // `is_vbus_present()`; `Try.SNK` skips its redundant read.
    h.tcpc.vbus_present_read_count.store(0, Ordering::SeqCst);
    h.advance(FINAL_CLAMPED_TICK);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert_eq!(h.tcpc.vbus_present_read_count.load(Ordering::SeqCst), 1);
}

/// Verifies that a single transient discharge disarm error on `EnterTrySnk` is retried once and
/// succeeds without leaving discharge armed.
#[fuchsia::test(logging = false)]
fn test_try_snk_retries_transient_discharge_disarm_failure() {
    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    h.tcpc.set_vsafe0v(false);
    attach_sink_partner(&mut h);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());

    h.tcpc.set_vsafe0v(true);
    h.tcpc.fail_discharge_write_once.store(true, Ordering::SeqCst);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(!h.tcpc.is_vbus_discharge_armed());
}

/// Verifies that `Try.SNK` preserves `probed_single_pin` across `WaitingForVbus` (never writing
/// single-pin `Rd` a second time) and preserves `vbus_wait_deadline` across `SNK.Rp` flaps while
/// granting a full `tTryCCDebounce` whenever `SNK.Rp` is present near the deadline.
#[fuchsia::test]
fn test_try_snk_preserves_probe_and_vbus_wait_deadline_across_flaps() {
    const FLAP_POLL_TICKS: usize = 5;

    let mut h = try_snk_harness(TryRole::Sink, |port| port);
    attach_sink_partner(&mut h);
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);

    // First `tTryCCDebounce` without `Rp` triggers one single-pin `Rd` probe and arms
    // `vbus_wait_deadline` (`t0 + tDRPTry`).
    h.tcpc.role_writes.lock().clear();
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(*h.tcpc.role_writes.lock(), vec![ASYMMETRIC_RD_OPEN]);
    let deadline = h.tcpc.port.state.lock().machine.try_deadline().unwrap();

    // Advance 5 full ticks (`75ms` of the `100ms` window), leaving `25ms`. A brief `SNK.Rp` ->
    // `Open` flap restarts `tTryCCDebounce` without resetting `vbus_wait_deadline` or repeating
    // the single-pin `Rd` write.
    for _ in 0..FLAP_POLL_TICKS {
        h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    }
    h.tcpc.role_writes.lock().clear();
    h.cc_alert(SNK_CC1, None).unwrap();
    h.tcpc.set_vbus_present(false);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert_eq!(h.tcpc.port.state.lock().machine.try_deadline(), Some(deadline));

    // Lose `SNK.Rp` while live VBUS returns: resumes debouncing `SNK.Rp` absence without
    // re-writing `Rd/Open`, and once past `deadline` enters `TryWait.SRC` cleanly.
    h.tcpc.set_vbus_level(VbusLevel::Present);
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.port.state.lock().machine.try_deadline(), Some(deadline));
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(h.tcpc.role_writes.lock().iter().all(|rc| *rc != ASYMMETRIC_RD_OPEN));
}
