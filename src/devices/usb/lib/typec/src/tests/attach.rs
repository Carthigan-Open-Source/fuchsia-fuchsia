// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

fn assert_write_order(writes: &[HwWrite], matchers: &[&dyn Fn(&HwWrite) -> bool]) {
    assert_in_order_by(writes, matchers);
}

/// Verifies that attach debounce handles cancellation, role/pin swaps during `tCCDebounce`, and
/// `on_partner_attached` failure rollback.
#[fuchsia::test(logging = false)]
fn test_attach_debounce_cancellation_and_pin_swap() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let open_looking = CcStatus::LOOKING4CONNECTION;
    let open = CcStatus::default();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let snk_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let src = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRd);

    let mut h = FakeTimeHarness::new(open_looking, |p| p.with_cc_debounce(CC_DEB));

    // `Looking4Connection == 1` in `Unattached` is a no-op; `Looking4Connection == 0` invokes
    // `on_unattached()` to re-arm `COMMAND.Look4Connection`.
    let before_ts = h.tcpc.telemetry().last_updated_time;
    let before_unattached = h.tcpc.hw().unattached_count;
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_cc_status(None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached);
    assert_eq!(h.tcpc.telemetry().last_updated_time, before_ts);
    assert!(!h.tcpc.is_busy());

    h.tcpc.hw().toggling = false;
    h.cc_alert(open, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached + 1);
    assert!(h.tcpc.hw().toggling);
    assert_eq!(h.tcpc.telemetry().last_updated_time, before_ts);
    assert!(!h.tcpc.is_busy());

    // 1. Source attach debounce aborted via `Open` while in flight returns immediately to
    // `Unattached`, without extending handle strong counts across the sleeping timer.
    let before_unattached = h.tcpc.hw().unattached_count;
    h.cc_alert(src, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(Arc::strong_count(&h.tcpc), 1);
    h.cc_alert(open, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.cc_status(), CcStatus::default());
    assert_eq!(h.tcpc.orientation(), None);
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached + 1);
    assert!(!h.advance(CC_DEB));
    assert!(!h.tcpc.is_connected());

    // 2. Attach debounce aborted when CC drops to Open during `tCCDebounce` without an IRQ.
    let before_unattached = h.tcpc.hw().unattached_count;
    h.cc_alert(snk_cc1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    h.tcpc.set_cc(open);
    h.advance_to_expiry(CC_DEB);
    assert!(!h.tcpc.is_connected());
    assert!(h.tcpc.typec_state().is_unattached());
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached + 1);

    // 3. Active CC pin change (`CC1 -> CC2`) during `tCCDebounce` without an IRQ restarts
    // `AttachWait.SRC` in-place without going through `Unattached`.
    h.tcpc.clear_events();
    let before_unattached = h.tcpc.hw().unattached_count;
    h.cc_alert(src_cc1, None).unwrap();
    h.tcpc.set_cc(src);
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached);
    assert!(h.tcpc.is_connected());
    assert!(h.tcpc.typec_state().is_sourcing_vbus());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Source, lease: false }]
    );
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move {
        assert_data_tree!(inspect_snapshot(tcpc.as_ref()), root: contains {
            is_connected: true,
            cc1_state: "SRC.Ra",
            cc2_state: "SRC.Rd",
            typec_state: "Attached.SRC",
            attach_count: 1u64,
            disconnect_count: 0u64,
            debounce_cancelled_count: 3u64,
        });
    });

    // 4. Active CC pin swap (`CC1 -> CC2`) during `tCCDebounce` restarts `tCCDebounce` for the
    // new pin and attaches on `CC2`.
    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(open, |p| p.with_cc_debounce(CC_DEB));
    h.cc_alert(snk_cc1, None).unwrap();
    h.tcpc.set_cc(snk_cc2);
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    h.advance_to_expiry(CC_DEB);
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Reverse));

    // 5. An `on_partner_attached` error holds the partner, whose `Rp` is still present, in
    // `AttachWait.SNK` (USB Type-C R2.5 §4.5.2.2.4.2) rather than retrying or returning to
    // `Unattached`.
    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(open, |p| p.with_cc_debounce(CC_DEB));
    h.tcpc.hw().faults.attach = Fault::Always;
    let before_unattached = h.tcpc.hw().unattached_count;
    h.cc_alert(snk_cc1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(h.tcpc.hold_reason().is_some());
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached);

    // The superseded attach task releases its wake lease; the replacement task holds the new one.
    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(open, |p| p.with_cc_debounce(CC_DEB));
    let (lease1, lease1_peer) = zx::EventPair::create();
    let (lease2, lease2_peer) = zx::EventPair::create();
    h.cc_alert(snk_cc1, Some(lease1)).unwrap();
    h.cc_alert(snk_cc2, Some(lease2)).unwrap();
    assert!(h.tcpc.events().is_empty());
    assert!(is_lease_closed(&lease1_peer));
    assert!(!is_lease_closed(&lease2_peer));
    h.advance_to_expiry(CC_DEB);
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Reverse));
    h.cancel_scope();
}

/// Verifies that `CC_STATUS` read errors propagate while enabled and recover via a follow-up
/// `CC_STATUS` check on transient post-`tCCDebounce` failure.
#[fuchsia::test(logging = false)]
fn test_cc_read_errors_propagate_and_recover() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let mut h = FakeTimeHarness::new(CcStatus::default(), |p| p.with_cc_debounce(CC_DEB));

    h.tcpc.hw().faults.cc_read = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.handle_cc_status(None).await }).is_err());
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.sample_attachable_role().await }).is_err());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    // A single `CC_STATUS` read error during `handle_cc_status` propagates directly.
    h.tcpc.set_cc(CcStatus::default());
    h.tcpc.hw().faults.cc_read = Fault::Once;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.handle_cc_status(None).await }).is_err());
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_cc_status(None).await }).unwrap();

    // While disabled, `handle_cc_status` and `sample_attachable_role` return early without
    // reading `CC_STATUS` even when a read would return a partner or error.
    h.set_enabled(false, None).unwrap();
    let cc_reads_before = h.tcpc.hw().cc_read_count;
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.handle_cc_status(None).await }).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);

    h.tcpc.set_cc(snk_cc1);
    let tcpc = Arc::clone(&h.tcpc);
    assert_eq!(h.run(async move { tcpc.sample_attachable_role().await }).unwrap(), None);

    h.tcpc.hw().faults.cc_read = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert_eq!(h.run(async move { tcpc.sample_attachable_role().await }).unwrap(), None);
    assert_eq!(h.tcpc.hw().cc_read_count, cc_reads_before);

    // Clear injected CC faults and partner terminations before re-enabling so `LIFECYCLE`
    // detection cleanly returns to `Unattached.SNK` before debouncing `snk_cc1` below.
    h.tcpc.hw().faults.cc_read = Fault::Ok;
    h.tcpc.set_cc(CcStatus::default());

    // A transient post-`tCCDebounce` `CC_STATUS` read error runs `on_unattached` and schedules
    // a one-shot recovery `CC_STATUS` recheck preserving the caller's wake lease, so a static
    // partner still plugged in attaches with that wake lease without needing a new IRQ edge.
    h.set_enabled(true, None).unwrap();
    h.tcpc.clear_events();
    let (lease, _lease_peer) = zx::EventPair::create();
    h.cc_alert(snk_cc1, Some(lease)).unwrap();
    let before_unattached = h.tcpc.hw().unattached_count;
    h.tcpc.hw().faults.cc_read = Fault::Once;
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached + 1);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    h.advance_to_expiry(CC_DEB);
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::Attached { role: PowerRole::Sink, lease: true }]);

    // A persistent `CC_STATUS` read error terminates cleanly in `Unattached` with `Open`
    // `cc_status` without looping.
    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(CcStatus::default(), |p| p.with_cc_debounce(CC_DEB));
    h.cc_alert(snk_cc1, None).unwrap();
    h.tcpc.hw().faults.cc_read = Fault::Always;
    h.advance_to_expiry(CC_DEB);
    assert!(!h.tcpc.is_busy());
    assert!(!h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.cc_status(), CcStatus::default());
    h.cancel_scope();
}

/// Verifies that a brief `< tPDDebounce` `SNK.Open` glitch in `AttachWait.SNK` stays in
/// `AttachWait.SNK` and restarts a fresh `tCCDebounce` when `SNK.Rp` returns (from either
/// `DebouncingCc` or `WaitingForVbus`), while `>= tPDDebounce` exits to `Unattached` (R2.5
/// §4.5.2.2.4.2).
#[fuchsia::test]
fn test_sink_open_glitch_restarts_cc_debounce() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(150);
    const PD_DEB: zx::BootDuration = zx::BootDuration::from_millis(15);
    const ELAPSED_BEFORE_GLITCH: zx::BootDuration = zx::BootDuration::from_millis(100);
    const GLITCH_DURATION: zx::BootDuration = zx::BootDuration::from_millis(10);
    const REMAINING_FROM_FIRST_WINDOW: zx::BootDuration = zx::BootDuration::from_nanos(
        CC_DEB.into_nanos() - ELAPSED_BEFORE_GLITCH.into_nanos() - GLITCH_DURATION.into_nanos(),
    );
    const REMAINING_IN_FRESH_WINDOW: zx::BootDuration = zx::BootDuration::from_nanos(
        CC_DEB.into_nanos() - REMAINING_FROM_FIRST_WINDOW.into_nanos(),
    );
    let new_drp =
        || FakeTimeHarness::new(OPEN, |p| p.with_cc_debounce(CC_DEB).with_pd_debounce(PD_DEB));

    // 1. Glitch shorter than `tPDDebounce` during `tCCDebounce` restarts a fresh `tCCDebounce`.
    {
        let mut h = new_drp();
        h.tcpc.set_vbus_present(true);
        h.cc_alert(SNK_CC1, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        assert!(!h.advance(ELAPSED_BEFORE_GLITCH));
        h.cc_alert(OPEN, None).unwrap();
        assert!(!h.advance(GLITCH_DURATION));
        h.cc_alert(SNK_CC1, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        assert!(!h.advance(REMAINING_FROM_FIRST_WINDOW));
        assert!(!h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        h.advance_to_expiry(REMAINING_IN_FRESH_WINDOW);
        assert!(h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        assert_eq!(h.tcpc.orientation(), Some(Orientation::Normal));
        h.cancel_scope();
    }

    // 2. Returning on the opposite CC pin within `tPDDebounce` restarts a fresh `tCCDebounce`.
    {
        let mut h = new_drp();
        h.tcpc.set_vbus_present(true);
        h.cc_alert(SNK_CC1, None).unwrap();
        assert!(!h.advance(ELAPSED_BEFORE_GLITCH));
        h.cc_alert(OPEN, None).unwrap();
        assert!(!h.advance(GLITCH_DURATION));
        h.cc_alert(SNK_CC2, None).unwrap();
        h.advance_to_expiry(CC_DEB);
        assert!(h.tcpc.is_connected());
        assert_eq!(h.tcpc.orientation(), Some(Orientation::Reverse));
        h.cancel_scope();
    }

    // 3. Glitch shorter than `tPDDebounce` during `WaitingForVbus` restarts a fresh `tCCDebounce`
    // when `SNK.Rp` returns, even if VBUS becomes present during the glitch.
    {
        let mut h = new_drp();
        h.tcpc.set_vbus_present(false);
        h.cc_alert(SNK_CC1, None).unwrap();
        h.advance_to_expiry(CC_DEB);
        assert!(!h.tcpc.is_connected());
        assert!(!h.tcpc.is_busy());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);

        h.cc_alert(OPEN, None).unwrap();
        assert!(!h.advance(GLITCH_DURATION));
        h.tcpc.set_vbus_present(true);
        h.vbus_alert(None).unwrap();
        assert!(!h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        h.cc_alert(SNK_CC1, None).unwrap();
        assert!(!h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
        h.advance_to_expiry(CC_DEB);
        assert!(h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
        h.cancel_scope();
    }

    // 4. Sustained `SNK.Open` for the full `tPDDebounce` exits `AttachWait.SNK` to
    // `Unattached.SRC` (DRP) or `Unattached.SNK` (Sink).
    {
        let mut h = new_drp();
        h.cc_alert(SNK_CC1, None).unwrap();
        h.cc_alert(OPEN, None).unwrap();
        h.advance_to_expiry(PD_DEB);
        assert!(!h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSrc);
        h.cancel_scope();
    }
    {
        let mut h = FakeTimeHarness::new(OPEN, |p| {
            p.with_port_type(PortType::Sink).with_cc_debounce(CC_DEB).with_pd_debounce(PD_DEB)
        });
        h.cc_alert(SNK_CC1, None).unwrap();
        h.cc_alert(OPEN, None).unwrap();
        h.advance_to_expiry(PD_DEB);
        assert!(!h.tcpc.is_connected());
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        h.cancel_scope();
    }
}

/// Verifies that `clear_attached` runs before `FORCE_OPEN`, `DRP = 1`, and `look_for_connection`,
/// and that failures abort those writes until clearing succeeds.
#[fuchsia::test(logging = false)]
async fn test_clear_attached_blocks_force_open_drp_and_look4connection() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_vsafe0v(true);

    // 1. Sink detach clears attached state before DRP / L4C.
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.hw().clear_attached_attempts = 0;
    tcpc.clear_hw_writes();
    let toggles_before = tcpc.hw().toggle_count;
    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.hw().clear_attached_attempts, 1);
    assert_eq!(tcpc.hw().toggle_count, toggles_before + 1);
    assert!(tcpc.is_role_control_synced());
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::Sink(false), &|op| *op == HwWrite::ClearAttached, &|op| {
            *op == HwWrite::Role(PortType::Drp(TryRole::None).role_control())
        }],
    );

    // 2. Persistent `clear_attached` failure on `set_enabled(false)` aborts before `FORCE_OPEN`.
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, SNK_CC1).await;
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.hw().faults.clear_attached = Fault::Always;
    tcpc.hw().clear_attached_attempts = 0;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.telemetry().disable_failure_count, 1);
    assert_eq!(tcpc.hw().clear_attached_attempts, 1);
    assert!(!tcpc.is_disabled());
    assert!(tcpc.hw().hw_attached_configured);
    assert_ne!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));

    tcpc.hw().faults.clear_attached = Fault::Ok;
    tcpc.clear_hw_writes();
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
    assert_write_order(
        &tcpc.hw_writes(),
        &[
            &|op| *op == HwWrite::ClearAttached,
            &|op| *op == HwWrite::Role(RoleControl::FORCE_OPEN),
            &|op| *op == HwWrite::Sink(false),
        ],
    );
    tcpc.set_cc(OPEN);
    tcpc.set_vbus_present(false);
    tcpc.set_enabled(true, None).await.unwrap();

    // 3. Persistent `clear_attached` failure on Sink detach holds off DRP / L4C and recovers on alert.
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, SNK_CC1).await;
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.hw().faults.clear_attached = Fault::Always;
    let toggles_before = tcpc.hw().toggle_count;
    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(tcpc.hw().hw_attached_configured);
    assert!(!tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().hw_role, Some(SINK_CC1_RD));
    assert_eq!(tcpc.hw().toggle_count, toggles_before);

    tcpc.hw().faults.clear_attached = Fault::Ok;
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(tcpc.is_role_control_synced());
    assert_eq!(tcpc.hw().toggle_count, toggles_before + 1);
    assert_eq!(tcpc.hw().hw_role, Some(PortType::Drp(TryRole::None).role_control()));
}

/// Verifies that Source attach configures attached controller state before enabling Source VBUS
/// (TCPCI Figure 4-24) and holds the partner without pulsing VBUS on `configure_attached` error.
#[fuchsia::test(logging = false)]
async fn test_source_attach_configures_attached_before_vbus_and_avoids_pulse_on_error() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_vsafe0v(true);

    // 1. Normal Source attach configures strictly before enabling Source VBUS.
    tcpc.hw().configure_attached_attempts = 0;
    tcpc.clear_hw_writes();
    settle_cc(&tcpc, SRC_CC1).await;

    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vbus_source_enabled());
    assert!(tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.hw().configure_attached_attempts, 1);
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| matches!(op, HwWrite::ConfigureAttached(..)), &|op| *op == HwWrite::Source(true)],
    );

    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    // 2. `configure_attached` failure aborts before sourcing VBUS and clears state.
    tcpc.hw().faults.configure_attached = Fault::Always;
    tcpc.hw().configure_attached_attempts = 0;
    tcpc.hw().clear_attached_attempts = 0;
    tcpc.clear_hw_writes();
    settle_cc(&tcpc, SRC_CC1).await;

    assert!(tcpc.hold_reason().is_some());
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.hw().configure_attached_attempts, 1);
    assert_eq!(tcpc.hw().clear_attached_attempts, 1);
    assert!(!tcpc.hw_writes().contains(&HwWrite::Source(true)));
}

/// Verifies that Source unplug (`EnterUnattached`), `handle_vbus_fault`, and `set_enabled(false)`
/// all cut Source VBUS strictly before clearing attached controller state, and clear attached state
/// before returning `ROLE_CONTROL` to `DRP` / `look_for_connection` or `FORCE_OPEN` (TCPCI Figure
/// 4-25).
#[fuchsia::test(logging = false)]
async fn test_source_detach_and_fault_cut_vbus_before_clear_attached() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_vsafe0v(true);

    // 1. Natural Source detach cuts VBUS before `clear_attached`, then sets DRP + Look4Connection.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.clear_hw_writes();
    let toggles_before = tcpc.hw().toggle_count;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.hw().toggle_count, toggles_before + 1);
    assert_write_order(
        &tcpc.hw_writes(),
        &[
            &|op| *op == HwWrite::Source(false),
            &|op| *op == HwWrite::ClearAttached,
            &|op| matches!(op, HwWrite::Role(rc) if rc.drp),
        ],
    );

    // 2. VBUS fault while sourcing cuts VBUS strictly before `clear_attached` while holding partner.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.clear_hw_writes();
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert!(tcpc.hold_reason().is_some());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::Source(false), &|op| *op == HwWrite::ClearAttached],
    );
}

/// Verifies that Sink `configure_attached` logs and continues on error without blocking charging,
/// while keeping cleanup tracking active for detach.
#[fuchsia::test(logging = false)]
async fn test_sink_configure_attached_warns_without_blocking_charge() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_vsafe0v(true);

    tcpc.hw().faults.configure_attached = Fault::Always;
    tcpc.hw().configure_attached_attempts = 0;
    tcpc.hw().clear_attached_attempts = 0;
    tcpc.clear_events();
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, SNK_CC1).await;

    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.hw().configure_attached_attempts, 1);
    assert_eq!(
        tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Sink, lease: false }]
    );
    assert!(tcpc.needs_clear_attached());

    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.hw().clear_attached_attempts, 1);
    assert!(!tcpc.needs_clear_attached());
}

/// Verifies that when `set_enabled(false)` fails to write `RoleControl::FORCE_OPEN` while attached
/// as a Sink, `disable_port` clears attached controller state before `FORCE_OPEN` without
/// re-invoking `configure_attached`.
#[fuchsia::test(logging = false)]
async fn test_sink_disable_force_open_failure_clears_attached_without_restore() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_vsafe0v(true);

    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.hw().faults.role_write = Fault::Always;
    tcpc.hw().configure_attached_attempts = 0;
    tcpc.clear_hw_writes();
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(!tcpc.is_disabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(!tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().configure_attached_attempts, 0);
    assert_eq!(tcpc.hw_writes(), vec![HwWrite::ClearAttached]);
}

/// Verifies that when `set_enabled(false)` fails `FORCE_OPEN` from `Attached.SRC` and cutting
/// VBUS or VCONN also fails, `disable_port` still invokes `on_partner_detached`, arms residual
/// discharge if VBUS stopped while VCONN stayed stuck, and self-disables with `SourceStuck`.
#[fuchsia::test(logging = false)]
async fn test_disable_from_attached_source_cuts_and_detaches_when_force_open_and_cut_fail() {
    const SRC_RD_RA_CC1: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa);

    // VBUS cut succeeds while VCONN cut and `FORCE_OPEN` fail: residual discharge arms before
    // detaching and self-disabling.
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config().with_vconn_source(true);
    let tcpc = FakeTcpc::new_drp_with_config(&scope, config, OPEN);
    tcpc.sync_initial_state(None).await.unwrap();
    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vconn_enabled());

    tcpc.clear_events();
    tcpc.clear_hw_writes();
    tcpc.set_vsafe0v(false);
    tcpc.hw().faults.vconn_disable = Fault::Always;
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vconn_enabled());
    assert!(tcpc.is_vbus_discharge_armed());
    assert!(tcpc.hw_writes().contains(&HwWrite::Source(false)));
    assert!(tcpc.hw_writes().contains(&HwWrite::Discharge(true)));
    assert_eq!(tcpc.events().len(), 2, "{:?}", tcpc.events());
    assert_eq!(tcpc.events()[0], CallbackEvent::Detached { lease: false });
    assert!(source_stuck(true, false, true)(&tcpc.events()[1]));
    assert!(matches!(
        tcpc.events()[1],
        CallbackEvent::PortDisabled { role: Some(RESOLVED_SRC), lease: false, .. }
    ));
}

/// Verifies that cold-boot `sync_initial_state` and cold-boot `set_enabled(false)` both run
/// `clear_attached` before presenting `Unattached` `ROLE_CONTROL` / `Look4Connection` or
/// `FORCE_OPEN`, with cold-boot `set_enabled(false)` cutting unknown bootloader VCONN (when
/// `with_vconn_source(true)`) and Source VBUS beforehand.
#[fuchsia::test]
async fn test_cold_boot_clear_attached_runs_before_unattached_and_disable() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);
    tcpc.hw().hw_attached_configured = true;
    tcpc.sync_initial_state(None).await.unwrap();
    assert!(!tcpc.hw().hw_attached_configured);
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::ClearAttached, &|op| matches!(op, HwWrite::Role(rc) if rc.drp)],
    );

    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config().with_vconn_source(true);
    let tcpc = FakeTcpc::new_drp_with_config(&scope, config, OPEN);
    tcpc.hw().hw_attached_configured = true;
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_write_order(
        &tcpc.hw_writes(),
        &[
            &|op| *op == HwWrite::Vconn(None),
            &|op| *op == HwWrite::Source(false),
            &|op| *op == HwWrite::ClearAttached,
            &|op| *op == HwWrite::Role(RoleControl::FORCE_OPEN),
        ],
    );
}

/// Verifies that `set_port_type` `ErrorRecovery` teardown clears attached state before
/// `FORCE_OPEN` without nested 4x retries on persistent `clear_attached` failure.
#[fuchsia::test(logging = false)]
fn test_port_type_error_recovery_clears_attached_without_nested_retry() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(100);
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(25);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEB).with_error_recovery(ERROR_RECOVERY)
    });
    h.sync(None).unwrap();

    // 1. From `Attached.SRC`, `ClearAttached` runs strictly after `Source(false)` and before
    // `FORCE_OPEN`.
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.tcpc.clear_hw_writes();
    h.set_port_type(PortType::Sink, None).unwrap();
    assert_write_order(
        &h.tcpc.hw_writes(),
        &[&|op| *op == HwWrite::Source(false), &|op| *op == HwWrite::ClearAttached, &|op| {
            *op == HwWrite::Role(RoleControl::FORCE_OPEN)
        }],
    );
    assert!(!h.tcpc.hw().hw_attached_configured);
    h.advance_to_expiry(ERROR_RECOVERY);

    // 2. From `Attached.SRC`, a persistent `clear_attached` error fails after 1 attempt.
    h.set_port_type(PortType::Drp(TryRole::None), None).unwrap();
    h.cc_alert(SRC_CC1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.hw().hw_attached_configured);

    h.tcpc.hw().faults.clear_attached = Fault::Always;
    h.tcpc.hw().clear_attached_attempts = 0;
    assert!(h.set_port_type(PortType::Sink, None).is_err());
    assert_eq!(h.tcpc.hw().clear_attached_attempts, 1);
    assert!(h.tcpc.hw().hw_attached_configured);
    h.cancel_scope();
}

/// Verifies that entering `Try.SNK` (`STATIC_RD`) directly from cold-boot `AttachWait.SRC` clears
/// any lingering attached controller state before writing static `ROLE_CONTROL`.
#[fuchsia::test]
fn test_cold_boot_try_snk_clears_attached_before_static_role_write() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(100);

    let mut h = FakeTimeHarness::new(SRC_CC1, |p| {
        p.with_port_type(PortType::Drp(TryRole::Sink)).with_cc_debounce(CC_DEB)
    });
    h.tcpc.set_vsafe0v(true);
    h.tcpc.hw().hw_attached_configured = true;
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.hw().hw_attached_configured);

    h.tcpc.clear_hw_writes();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(!h.tcpc.hw().hw_attached_configured);
    assert_eq!(
        h.tcpc.hw_writes(),
        vec![
            HwWrite::ClearAttached,
            HwWrite::Role(RoleControl::STATIC_RD),
            HwWrite::Discharge(false),
        ]
    );
    h.cancel_scope();
}

/// Verifies that when cold-boot `set_enabled(false)` fails to cut unknown VCONN and fails
/// `FORCE_OPEN` outside a Source session, the port self-disables with `SourceStuck`.
#[fuchsia::test(logging = false)]
async fn test_cold_boot_disable_stuck_vconn_and_force_open_failure_self_disables() {
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config().with_vconn_source(true);
    let tcpc = FakeTcpc::new_drp_with_config(&scope, config, OPEN);

    tcpc.hw().faults.vconn_disable = Fault::Always;
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vconn_enabled());
    assert_eq!(tcpc.events().len(), 1);
    assert!(source_stuck(false, false, true)(&tcpc.events()[0]));
    assert!(matches!(
        tcpc.events()[0],
        CallbackEvent::PortDisabled { role: None, lease: false, .. }
    ));
}

/// Verifies that when cold-boot `set_enabled(false)` fails to cut unknown Source VBUS, it
/// self-disables via `SourceStuck` with `FORCE_OPEN` after attempting `clear_attached`
/// best-effort, and a subsequent `set_enabled(false)` cuts Source VBUS and finishes any pending
/// cleanup.
#[fuchsia::test(logging = false)]
async fn test_cold_boot_disable_stuck_source_self_disables_and_recovers() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);
    tcpc.set_vsafe0v(false);
    tcpc.hw().hw_attached_configured = true;
    tcpc.hw().faults.source_disable = Fault::Always;

    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    assert!(!tcpc.needs_clear_attached());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
    assert_in_order_by(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::ClearAttached, &|op| *op == HwWrite::Role(RoleControl::FORCE_OPEN)],
    );
    assert_eq!(tcpc.events().len(), 1);
    assert!(source_stuck(false, true, false)(&tcpc.events()[0]));
    assert!(matches!(
        tcpc.events()[0],
        CallbackEvent::PortDisabled { role: Some(RoleControl::FORCE_OPEN), lease: false, .. }
    ));

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.clear_hw_writes();
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_vbus_discharge_armed());
    assert!(!tcpc.needs_clear_attached());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.hw_writes(), vec![HwWrite::Source(false), HwWrite::Discharge(true)]);
}

/// Verifies that a failed Sink `on_partner_attached` callback clears `configure_attached` state
/// and leaves the partner held in `AttachWait.SNK`.
#[fuchsia::test(logging = false)]
async fn test_failed_sink_attach_callback_clears_attached_config() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_vsafe0v(true);

    tcpc.hw().faults.attach = Fault::Always;
    tcpc.hw().clear_attached_attempts = 0;
    tcpc.clear_hw_writes();
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, SNK_CC1).await;

    assert!(tcpc.hold_reason().is_some());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(!tcpc.needs_clear_attached());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.hw().clear_attached_attempts, 1);
    assert!(tcpc.hw_writes().contains(&HwWrite::ClearAttached));
}

/// Verifies that `recover_from_reset` clears `needs_clear_attached` without issuing
/// `clear_attached` because the controller register reset already returned hardware to defaults.
#[fuchsia::test]
async fn test_recover_from_reset_clears_needs_clear_attached_without_clear_attached() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_vsafe0v(true);

    // 1. Reset during `Attached.SNK` emits no `ClearAttached`.
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(tcpc.needs_clear_attached());

    tcpc.clear_hw_writes();
    tcpc.hw().clear_attached_attempts = 0;
    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.recover_from_reset(None).await.unwrap();
    assert!(!tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().clear_attached_attempts, 0);
    assert!(!tcpc.hw_writes().contains(&HwWrite::ClearAttached));

    // 2. Reset during `Attached.SRC` cuts VBUS and emits no `ClearAttached`.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.needs_clear_attached());

    tcpc.clear_hw_writes();
    tcpc.hw().clear_attached_attempts = 0;
    tcpc.set_cc(OPEN);
    tcpc.recover_from_reset(None).await.unwrap();
    assert!(!tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().clear_attached_attempts, 0);
    assert!(!tcpc.hw_writes().contains(&HwWrite::ClearAttached));
}

/// Verifies that cold-boot Sink attach still opens the Sink power path and skips
/// `configure_attached` when `clear_attached` fails before committing static `Rd`, keeping
/// `needs_clear_attached` set until detach.
#[fuchsia::test(logging = false)]
async fn test_cold_boot_sink_attach_clear_attached_failure_opens_sink_and_skips_config() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, SNK_CC1);
    tcpc.set_vbus_present(true);
    tcpc.set_vsafe0v(true);
    tcpc.hw().faults.clear_attached = Fault::Always;
    tcpc.hw().clear_attached_attempts = 0;
    tcpc.hw().configure_attached_attempts = 0;

    tcpc.sync_initial_state(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.telemetry().sink_role_commit_failure_count, 1);
    assert_eq!(tcpc.hw().hw_sink, Some(true));
    assert_eq!(tcpc.hw().configure_attached_attempts, 0);
    assert_eq!(tcpc.hw().clear_attached_attempts, 1);
    assert!(tcpc.needs_clear_attached());

    tcpc.hw().faults.clear_attached = Fault::Ok;
    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.needs_clear_attached());
}

/// Verifies that cold-boot Source attach aborts without invoking `configure_attached` or pulsing
/// Source VBUS when `clear_attached` fails before committing static `Rp`.
#[fuchsia::test(logging = false)]
fn test_cold_boot_source_attach_clear_attached_failure_aborts_without_vbus() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(100);

    let mut h = FakeTimeHarness::new(SRC_CC1, |p| p.with_cc_debounce(CC_DEB));
    h.tcpc.set_vsafe0v(true);
    h.tcpc.hw().faults.clear_attached = Fault::Always;
    h.tcpc.clear_hw_writes();

    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance_to_expiry(CC_DEB);

    assert!(h.tcpc.hold_reason().is_some());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(!h.tcpc.hw_writes().contains(&HwWrite::Source(true)));
    assert_eq!(h.tcpc.hw().configure_attached_attempts, 0);
    h.cancel_scope();
}

/// Verifies that Source attach with `SRC.Ra` runs `configure_attached` strictly before enabling
/// VCONN and sourcing VBUS (TCPCI Figure 4-24).
#[fuchsia::test]
async fn test_source_attach_configures_attached_before_vconn_and_vbus() {
    const SRC_RD_RA_CC1: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa);

    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config().with_vconn_source(true);
    let tcpc = FakeTcpc::new_drp_with_config(&scope, config, OPEN);
    tcpc.set_vsafe0v(true);
    tcpc.sync_initial_state(None).await.unwrap();

    tcpc.clear_hw_writes();
    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vconn_enabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert_write_order(
        &tcpc.hw_writes(),
        &[
            &|op| {
                *op == HwWrite::ConfigureAttached(
                    PowerRole::Source,
                    fconnector::Orientation::Normal,
                )
            },
            &|op| *op == HwWrite::Vconn(Some(fconnector::Orientation::Normal)),
            &|op| *op == HwWrite::Source(true),
        ],
    );
}

/// Verifies that when Source VBUS cannot be stopped on `set_enabled(false)` or
/// `handle_vbus_fault`, `FORCE_OPEN` attempts `clear_attached` best-effort before writing
/// `FORCE_OPEN` (clearing `AutoDischargeDisconnect` when the bus responds, and still writing
/// `FORCE_OPEN` with `needs_clear_attached` preserved for later retry if `clear_attached` fails).
#[fuchsia::test(logging = false)]
async fn test_stuck_source_force_open_clears_attached_best_effort() {
    // 1. `set_enabled(false)` with failing `write_vbus_source(false)` clears attached state before
    // writing `FORCE_OPEN` when `clear_attached` succeeds, and recovers cleanly once sourcing
    // stops.
    let scope = fasync::Scope::new();
    let tcpc = attached_drp(&scope, SRC_CC1).await;
    assert!(tcpc.is_vbus_source_enabled());
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.clear_hw_writes();
    tcpc.hw().faults.source_disable = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(!tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::ClearAttached, &|op| *op == HwWrite::Role(RoleControl::FORCE_OPEN)],
    );

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_cc(OPEN);
    tcpc.clear_hw_writes();
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_disabled());
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(!tcpc.needs_clear_attached());
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::Source(false), &|op| matches!(op, HwWrite::Role(rc) if rc.drp)],
    );

    // 2. `handle_vbus_fault` -> `disable_while_sourcing` clears attached state before `FORCE_OPEN`
    // when `clear_attached` succeeds.
    let scope = fasync::Scope::new();
    let tcpc = attached_drp(&scope, SRC_CC1).await;
    tcpc.clear_hw_writes();
    tcpc.hw().faults.source_disable = Fault::Always;
    assert!(tcpc.handle_vbus_fault(None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(!tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::ClearAttached, &|op| *op == HwWrite::Role(RoleControl::FORCE_OPEN)],
    );

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_cc(OPEN);
    tcpc.clear_hw_writes();
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(!tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));

    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_disabled());

    // 3. When both `write_vbus_source(false)` and `clear_attached` fail, `FORCE_OPEN` still writes
    // and `needs_clear_attached` clears on a later alert even if sourcing remains stuck.
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.clear_hw_writes();
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.hw().faults.clear_attached = Fault::Always;
    assert!(tcpc.handle_vbus_fault(None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(tcpc.hw().hw_attached_configured);
    assert!(tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));

    tcpc.hw().faults.clear_attached = Fault::Ok;
    tcpc.clear_hw_writes();
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(!tcpc.needs_clear_attached());
    assert!(tcpc.hw_writes().contains(&HwWrite::ClearAttached));

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_cc(OPEN);
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_disabled());
}

/// Verifies that when a disabled port's `clear_attached` fails (leaving
/// `needs_clear_attached == true` and `role_control_synced == true`), `handle_cc_status`,
/// `set_enabled(false)`, and `set_enabled(true)` each retry `clear_attached` rather than skipping
/// or silently masking it (`set_enabled(true)` reports `EnableFailed` while keeping cleanup
/// pending).
#[fuchsia::test(logging = false)]
async fn test_disabled_pending_clear_attached_retries_across_cc_alert_disable_and_enable() {
    // 1. `handle_cc_status` does not fast-skip while `needs_clear_attached` is set.
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.hw().faults.clear_attached = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_role_control_synced());
    assert!(tcpc.needs_clear_attached());

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.is_role_control_synced());
    assert!(tcpc.needs_clear_attached());
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.hw().faults.clear_attached = Fault::Ok;
    tcpc.clear_hw_writes();
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(!tcpc.needs_clear_attached());
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(tcpc.hw_writes().contains(&HwWrite::ClearAttached));

    // 2. Retrying `set_enabled(false)` retries `clear_attached`, and `set_enabled(true)` reports
    // `EnableFailed` while keeping `needs_clear_attached` armed for a later retry.
    tcpc.set_enabled(true, None).await.unwrap();
    settle_cc(&tcpc, SRC_CC1).await;
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.hw().faults.clear_attached = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());

    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(tcpc.needs_clear_attached());
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.clear_hw_writes();
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.needs_clear_attached());
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.clear_events();
    tcpc.clear_hw_writes();
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(tcpc.needs_clear_attached());
    assert!(tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);
    let pending_inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(pending_inspector.root());
    assert_data_tree!(pending_inspector, root: contains {
        typec_state: "Disabled",
        needs_clear_attached: true,
    });
    assert_eq!(
        tcpc.events(),
        vec![
            CallbackEvent::PortEnabling { lease: false },
            CallbackEvent::PortDisabled {
                reason: DisableReason::EnableFailed,
                role: Some(RoleControl::FORCE_OPEN),
                lease: false,
            },
        ]
    );

    tcpc.hw().faults.clear_attached = Fault::Ok;
    tcpc.clear_hw_writes();
    assert!(tcpc.set_enabled(false, None).await.is_ok());
    assert!(!tcpc.needs_clear_attached());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_eq!(
        tcpc.hw_writes(),
        vec![HwWrite::ClearAttached, HwWrite::Role(RoleControl::FORCE_OPEN)]
    );
    let cleared_inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(cleared_inspector.root());
    assert_data_tree!(cleared_inspector, root: contains {
        typec_state: "Disabled",
        needs_clear_attached: false,
    });

    assert!(tcpc.set_enabled(true, None).await.is_ok());
    assert!(!tcpc.is_disabled());
}

/// Verifies that a cold-boot static-`Rp` `PortType::Drp` attach with no `ROLE_CONTROL` write
/// still clears lingering attached state before invoking `configure_attached` and sourcing VBUS.
#[fuchsia::test]
fn test_cold_boot_static_rp_source_attach_clears_attached_before_configure() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(100);

    let mut h = FakeTimeHarness::new(SRC_CC1, |p| {
        p.with_port_type(PortType::Drp(TryRole::None)).with_cc_debounce(CC_DEB)
    });
    let static_rp = RoleControl::DRP_RP.resolved(PowerRole::Source, None);
    h.tcpc.hw().hw_role = Some(static_rp);
    h.tcpc.hw().presented_role = static_rp;
    h.tcpc.hw().hw_attached_configured = true;
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.hw().hw_attached_configured);

    h.tcpc.clear_hw_writes();
    h.tcpc.set_vsafe0v(true);
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!h.tcpc.hw_writes().iter().any(|op| matches!(op, HwWrite::Role(..))));
    assert_write_order(
        &h.tcpc.hw_writes(),
        &[
            &|op| *op == HwWrite::ClearAttached,
            &|op| {
                *op == HwWrite::ConfigureAttached(
                    PowerRole::Source,
                    fconnector::Orientation::Normal,
                )
            },
            &|op| *op == HwWrite::Source(true),
        ],
    );
    h.cancel_scope();
}

/// Verifies that persistent `clear_attached` failure in `teardown_source_session` leaves
/// `needs_clear_attached` set so the next `ROLE_CONTROL` write retries clearing first.
#[fuchsia::test(logging = false)]
async fn test_source_teardown_clear_attached_failure_retries_before_next_role_write() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.hw().faults.clear_attached = Fault::Always;
    tcpc.hw().clear_attached_attempts = 0;
    tcpc.clear_hw_writes();
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert!(tcpc.hold_reason().is_some());
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.hw().clear_attached_attempts, 1);
    assert!(tcpc.needs_clear_attached());
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.hw().faults.clear_attached = Fault::Ok;
    tcpc.hw().clear_attached_attempts = 0;
    tcpc.clear_hw_writes();
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.hw().clear_attached_attempts, 1);
    assert!(!tcpc.needs_clear_attached());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::ClearAttached, &|op| matches!(op, HwWrite::Role(rc) if rc.drp)],
    );
}

/// Verifies that when a Source attach callback fails and cutting Source VBUS also fails, the
/// rollback self-disables via `SourceStuck`, clearing attached state best-effort before `FORCE_OPEN`
/// when reachable and still forcing `FORCE_OPEN` if `clear_attached` also fails.
#[fuchsia::test(logging = false)]
async fn test_failed_source_attach_with_stuck_vbus_clears_attached_best_effort() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_vsafe0v(true);

    tcpc.hw().faults.attach = Fault::Always;
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.clear_hw_writes();
    settle_cc(&tcpc, SRC_CC1).await;

    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(!tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::ClearAttached, &|op| *op == HwWrite::Role(RoleControl::FORCE_OPEN)],
    );

    tcpc.hw().faults.attach = Fault::Ok;
    tcpc.hw().faults.source_disable = Fault::Ok;
    tcpc.set_cc(OPEN);
    tcpc.set_enabled(true, None).await.unwrap();
    tcpc.set_vsafe0v(true);

    tcpc.hw().faults.attach = Fault::Always;
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.hw().faults.clear_attached = Fault::Always;
    settle_cc(&tcpc, SRC_CC1).await;
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(tcpc.hw().hw_attached_configured);
    assert!(tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
}

/// Verifies that unoriented `DebugAccessory.SNK` skips `configure_attached` (both on attach and
/// after deferred `ROLE_CONTROL` commit), while oriented `DebugAccessory.SNK` invokes it.
#[fuchsia::test(logging = false)]
async fn test_unoriented_debug_accessory_snk_skips_configure_attached() {
    const DAM_SNK_UNORIENTED: CcStatus =
        CcStatus::new(CcPinState::SnkDefault, CcPinState::SnkDefault);
    const DAM_SNK_ORIENTED: CcStatus =
        CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);

    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    tcpc.set_vsafe0v(true);
    tcpc.set_vbus_present(true);

    // 1. Direct attach when unoriented skips `configure_attached`.
    tcpc.clear_hw_writes();
    settle_cc(&tcpc, DAM_SNK_UNORIENTED).await;
    assert_eq!(tcpc.typec_state(), TypecState::DebugAccessorySnk);
    assert_eq!(tcpc.orientation(), None);
    assert_eq!(tcpc.hw().configure_attached_attempts, 0);
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(!tcpc.needs_clear_attached());
    assert!(!tcpc.hw_writes().iter().any(|op| matches!(op, HwWrite::ConfigureAttached(..))));

    tcpc.set_vbus_present(false);
    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    // 2. Oriented `DebugAccessory.SNK` invokes `configure_attached`.
    tcpc.set_vbus_present(true);
    tcpc.clear_hw_writes();
    settle_cc(&tcpc, DAM_SNK_ORIENTED).await;
    assert_eq!(tcpc.typec_state(), TypecState::DebugAccessorySnk);
    assert_eq!(tcpc.orientation(), Some(fconnector::Orientation::Normal));
    assert_eq!(tcpc.hw().configure_attached_attempts, 1);
    assert!(tcpc.hw().hw_attached_configured);
    assert!(tcpc.needs_clear_attached());
    assert!(
        tcpc.hw_writes().contains(&HwWrite::ConfigureAttached(
            PowerRole::Sink,
            fconnector::Orientation::Normal
        ))
    );
}

/// Verifies that when `set_enabled(false)` fails to cut Source VBUS, to clear attached state, and
/// to write `FORCE_OPEN`, it increments `disable_failure_count` once and a subsequent alert clears
/// attached state and resynchronizes `FORCE_OPEN` via `reconcile_disabled_hw` even while VBUS stays
/// stuck.
#[fuchsia::test(logging = false)]
async fn test_reconcile_disabled_hw_clears_attached_and_resyncs_while_source_stuck() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_drp(&scope).await;
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.hw().hw_attached_configured);

    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.hw().faults.clear_attached = Fault::Always;
    tcpc.hw().faults.role_write = Fault::Always;
    tcpc.clear_hw_writes();
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert!(!tcpc.is_role_control_synced());
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().disable_failure_count, 1);
    assert!(tcpc.hw().hw_attached_configured);
    assert!(tcpc.needs_clear_attached());
    assert!(!tcpc.hw_writes().contains(&HwWrite::ClearAttached));

    tcpc.hw().faults.clear_attached = Fault::Ok;
    tcpc.hw().faults.role_write = Fault::Ok;
    tcpc.clear_hw_writes();
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_disabled());
    assert!(tcpc.is_role_control_synced());
    assert!(tcpc.is_vbus_source_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert!(!tcpc.needs_clear_attached());
    assert_eq!(tcpc.hw().hw_role, Some(RoleControl::FORCE_OPEN));
    assert_write_order(
        &tcpc.hw_writes(),
        &[&|op| *op == HwWrite::ClearAttached, &|op| *op == HwWrite::Role(RoleControl::FORCE_OPEN)],
    );
}

/// Verifies that on a cold-boot static-`Rd` Sink attach with no `ROLE_CONTROL` write, a
/// persistent `clear_attached` failure warns and skips `configure_attached` without retrying,
/// while keeping `needs_clear_attached` armed so the subsequent detach still clears it.
#[fuchsia::test(logging = false)]
fn test_cold_boot_static_rd_sink_attach_clear_attached_failure_skips_configure() {
    let mut h = FakeTimeHarness::new(SNK_CC1, |p| p.with_port_type(PortType::Sink));
    h.tcpc.hw().hw_role = Some(RoleControl::STATIC_RD);
    h.tcpc.hw().presented_role = RoleControl::STATIC_RD;
    h.tcpc.hw().hw_attached_configured = true;
    h.tcpc.set_vbus_present(true);
    h.tcpc.hw().faults.clear_attached = Fault::Always;

    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(!h.tcpc.hw_writes().iter().any(|op| matches!(op, HwWrite::Role(..))));
    assert!(h.tcpc.hw_writes().contains(&HwWrite::Sink(true)));
    assert_eq!(h.tcpc.hw().clear_attached_attempts, 1);
    assert_eq!(h.tcpc.hw().configure_attached_attempts, 0);
    assert!(h.tcpc.hw().hw_attached_configured);
    assert!(h.tcpc.needs_clear_attached());

    // Settled follow-up alert does not retry `configure_attached`; detach closes sink then clears.
    h.tcpc.hw().faults.clear_attached = Fault::Ok;
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.hw().configure_attached_attempts, 0);
    assert!(h.tcpc.needs_clear_attached());

    h.tcpc.clear_hw_writes();
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(OPEN);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.hw().hw_attached_configured);
    assert!(!h.tcpc.needs_clear_attached());
    assert_write_order(
        &h.tcpc.hw_writes(),
        &[&|op| *op == HwWrite::Sink(false), &|op| *op == HwWrite::ClearAttached],
    );
    h.cancel_scope();
}

/// Verifies that [`AttachInfo`] matches committed partner metadata on attach,
/// [`Typec::on_port_reset`] receives the disabled state, and [`TypecPort::status`] tracks attached,
/// unattached, and disabled transitions.
#[fuchsia::test]
async fn test_attach_info_on_port_reset_and_typec_status() {
    let scope = fasync::Scope::new();
    let snk_cc1_1a5 = CcStatus::new(CcPinState::SnkPower1_5, CcPinState::Open);
    let snk_dbg = CcStatus::new(CcPinState::SnkDefault, CcPinState::SnkDefault);
    let src_rd_ra = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa);

    let tcpc = FakeTcpc::new_drp_with_config(
        &scope,
        FakeTcpc::default_config().with_vconn_source(true),
        OPEN,
    );
    let initial_status = tcpc.status();
    assert_eq!(initial_status.state, TypecState::UnattachedSnk);
    assert!(!initial_status.is_connected());
    assert_eq!(initial_status.attached_power_role(), None);
    assert!(!initial_status.is_disabled());
    assert!(initial_status.role_control_synced);
    assert!(tcpc.needs_clear_attached());

    // 1. Standard Sink attach populates `role`, `orientation`, and `sink_rp_level`.
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, snk_cc1_1a5).await;
    let mut expected_snk = AttachInfo::new(PowerRole::Sink);
    expected_snk.orientation = Some(Orientation::Normal);
    expected_snk.sink_rp_level = Some(RpValue::Rp1_5A);
    assert_eq!(tcpc.hw().last_attach_info, Some(expected_snk));
    let snk_status = tcpc.status();
    assert_eq!(snk_status.state, TypecState::AttachedSnk);
    assert!(snk_status.is_connected());
    assert_eq!(snk_status.attached_power_role(), Some(PowerRole::Sink));
    assert_eq!(snk_status.orientation, Some(Orientation::Normal));
    assert_eq!(snk_status.sink_rp_level, Some(RpValue::Rp1_5A));

    // `on_port_reset(false)` when enabled.
    tcpc.set_vbus_present(false);
    tcpc.set_vsafe0v(true);
    tcpc.set_cc(OPEN);
    tcpc.recover_from_reset(None).await.unwrap();
    assert_eq!(tcpc.hw().last_reset_disabled, Some(false));
    assert!(!tcpc.needs_clear_attached());

    // 2. `DebugAccessory.SNK` clears `orientation` and sets `accessory`.
    tcpc.set_vbus_present(true);
    settle_cc(&tcpc, snk_dbg).await;
    assert_eq!(
        tcpc.hw().last_attach_info,
        Some(AttachInfo {
            role: PowerRole::Sink,
            orientation: None,
            accessory: Some(Accessory::DebugAccessorySnk),
            sink_rp_level: Some(RpValue::Default),
            vconn_enabled: false,
        })
    );

    // 3. `Attached.SRC` with `SRC.Ra` reports `vconn_enabled: true`.
    tcpc.set_vbus_present(false);
    tcpc.set_vsafe0v(true);
    tcpc.set_cc(OPEN);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    settle_cc(&tcpc, src_rd_ra).await;
    assert_eq!(
        tcpc.hw().last_attach_info,
        Some(AttachInfo {
            role: PowerRole::Source,
            orientation: Some(Orientation::Normal),
            accessory: None,
            sink_rp_level: None,
            vconn_enabled: true,
        })
    );

    // `on_port_reset(true)` and `TypecStatus::is_disabled()` while disabled.
    tcpc.set_enabled(false, None).await.unwrap();
    tcpc.set_vsafe0v(true);
    let disabled_status = tcpc.status();
    assert_eq!(disabled_status.state, TypecState::Disabled);
    assert!(disabled_status.is_disabled());
    assert!(!disabled_status.is_connected());
    tcpc.recover_from_reset(None).await.unwrap();
    assert_eq!(tcpc.hw().last_reset_disabled, Some(true));
}
