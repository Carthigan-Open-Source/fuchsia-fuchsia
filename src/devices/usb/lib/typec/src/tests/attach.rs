// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

/// Verifies that attach debounce handles cancellation, role/pin swaps during `tCCDebounce`, and
/// `on_partner_attached` failure rollback.
#[fuchsia::test(logging = false)]
async fn test_attach_debounce_cancellation_and_pin_swap() {
    let scope = fasync::Scope::new();
    let open_looking = CcStatus::LOOKING4CONNECTION;
    let open = CcStatus::default();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let snk_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let src = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRd);

    let tcpc = FakeTcpc::new(&scope, open_looking);

    // `Looking4Connection == 1` in `Unattached` is a no-op; `Looking4Connection == 0` invokes
    // `on_unattached()` to re-arm `COMMAND.Look4Connection`.
    let before_ts = tcpc.telemetry().last_updated_time;
    let before_unattached = tcpc.hw().unattached_count;
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.hw().unattached_count, before_unattached);
    assert_eq!(tcpc.telemetry().last_updated_time, before_ts);
    assert!(!tcpc.is_busy());

    tcpc.hw().toggling = false;
    tcpc.set_cc(open);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.hw().unattached_count, before_unattached + 1);
    assert!(tcpc.hw().toggling);
    assert_eq!(tcpc.telemetry().last_updated_time, before_ts);
    assert!(!tcpc.is_busy());

    // 1. Source attach debounce aborted via `Open` while in flight returns immediately to
    // `Unattached`, and the sleeping debounce task holds only `Weak<T>` (no `Arc` reference cycle).
    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(src);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(Arc::strong_count(&tcpc), 1);
    tcpc.set_cc(open);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.cc_status(), CcStatus::default());
    assert_eq!(tcpc.orientation(), None);
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_connected());

    // 2. Attach debounce aborted when CC drops to Open during `tCCDebounce` without an IRQ.
    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(snk_cc1);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    tcpc.set_cc(open);
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_connected());
    assert!(tcpc.typec_state().is_unattached());

    // 3. Active CC pin change (`CC1 -> CC2`) during `tCCDebounce` without an IRQ restarts
    // `AttachWait.SRC` in-place without going through `Unattached`.
    tcpc.clear_events();
    let before_unattached = tcpc.hw().unattached_count;
    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(src_cc1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.set_cc(src);
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.hw().unattached_count, before_unattached);
    assert!(tcpc.is_connected());
    assert!(tcpc.typec_state().is_sourcing_vbus());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(
        tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Source, lease: false }]
    );
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        is_connected: true,
        last_updated_time_ns: AnyProperty,
        cc1_state: "SRC.Ra",
        cc2_state: "SRC.Rd",
        typec_state: "Attached.SRC",
        active_debounce_direction: "none",
        attach_count: 1u64,
        disconnect_count: 0u64,
        debounce_cancelled_count: 3u64,
        vbus_discharge_armed: false,
        vbus_sink_enabled: false,
        pending_timer: "none",
        rp_change_count: 0u64,
        sink_attach_failure_count: 0u64,
        source_attach_failure_count: 0u64,
        disable_failure_count: 0u64,
        enable_failure_count: 0u64,
        reset_recovery_count: 0u64,
    });
    tcpc.reset_to_disconnected();

    // 4. Active CC pin swap (`CC1 -> CC2`) during `tCCDebounce` restarts `tCCDebounce` for the
    // new pin and attaches on `CC2`.
    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(snk_cc1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.set_cc(snk_cc2);
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.orientation(), Some(fconnector::Orientation::Reverse));
    tcpc.reset_to_disconnected();

    // 5. An `on_partner_attached` error holds the partner, whose `Rp` is still present, in
    // `AttachWait.SNK` (USB Type-C R2.5 §4.5.2.2.4.2) rather than retrying or returning to
    // `Unattached`.
    tcpc.hw().faults.attach = Fault::Always;
    let before_unattached = tcpc.hw().unattached_count;
    tcpc.set_cc(snk_cc1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(tcpc.hold_reason().is_some());
    assert_eq!(tcpc.hw().unattached_count, before_unattached);
    tcpc.hw().faults.attach = Fault::Ok;
    tcpc.reset_to_disconnected();

    // The superseded attach task releases its wake lease; the replacement task holds the new one.
    let gate = tcpc.port.debounce_gate().lock().await;
    let (lease1, lease1_peer) = zx::EventPair::create();
    let (lease2, lease2_peer) = zx::EventPair::create();
    tcpc.set_cc(snk_cc1);
    tcpc.handle_cc_status(Some(lease1)).await.unwrap();
    tcpc.set_cc(snk_cc2);
    tcpc.handle_cc_status(Some(lease2)).await.unwrap();
    assert!(tcpc.events().is_empty());
    fasync::OnSignals::new(&lease1_peer, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
    assert_eq!(
        lease2_peer
            .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
        zx::WaitResult::TimedOut(zx::Signals::empty())
    );
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.orientation(), Some(fconnector::Orientation::Reverse));
    tcpc.reset_to_disconnected();
}

/// Verifies that `CC_STATUS` read errors propagate while enabled, discard mid-read when disabled,
/// and recover via a follow-up `CC_STATUS` check on transient post-`tCCDebounce` failure.
#[fuchsia::test(logging = false)]
async fn test_cc_read_errors_propagate_and_recover() {
    let scope = fasync::Scope::new();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let tcpc = FakeTcpc::new(&scope, CcStatus::default());

    tcpc.hw().faults.cc_read = Fault::Always;
    assert!(tcpc.handle_cc_status(None).await.is_err());
    assert!(tcpc.sample_attachable_role().await.is_err());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);

    // A single transient `CC_STATUS` read error during `handle_cc_status` is retried once.
    tcpc.set_cc(CcStatus::default());
    tcpc.hw().faults.cc_read = Fault::Once;
    tcpc.handle_cc_status(None).await.unwrap();

    // A `handle_cc_status` call while disabled returns `Ok(())` without reading `CC_STATUS`.
    tcpc.port.state.lock().set_disabled(true);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);

    // Both successful and failing `sample_attachable_role` reads that complete after
    // `set_disabled(true)` return `Ok(None)`.
    tcpc.port.state.lock().set_disabled(false);
    tcpc.set_cc(snk_cc1);
    let (hold, started_rx) = tcpc.cc_read_gate().arm().await;
    let mut query = pin!(tcpc.sample_attachable_role());
    poll_until_oneshot(query.as_mut(), started_rx).await;
    tcpc.port.state.lock().set_disabled(true);
    drop(hold);
    assert_eq!(query.await.unwrap(), None);

    tcpc.port.state.lock().set_disabled(false);
    tcpc.hw().faults.cc_read = Fault::Always;
    let (hold, started_rx) = tcpc.cc_read_gate().arm().await;
    let mut query = pin!(tcpc.sample_attachable_role());
    poll_until_oneshot(query.as_mut(), started_rx).await;
    tcpc.port.state.lock().set_disabled(true);
    drop(hold);
    assert_eq!(query.await.unwrap(), None);

    // A transient post-`tCCDebounce` `CC_STATUS` read error runs `on_unattached` and schedules
    // a one-shot recovery `CC_STATUS` recheck preserving the caller's wake lease, so a static
    // partner still plugged in attaches with that wake lease without needing a new IRQ edge.
    tcpc.port.state.lock().set_disabled(false);
    tcpc.clear_events();
    tcpc.set_cc(snk_cc1);
    let gate = tcpc.port.debounce_gate().lock().await;
    let (lease, _lease_peer) = zx::EventPair::create();
    tcpc.handle_cc_status(Some(lease)).await.unwrap();
    let before_unattached = tcpc.hw().unattached_count;
    tcpc.hw().faults.cc_read = Fault::Once;
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.hw().unattached_count, before_unattached + 1);
    assert!(tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.events(), vec![CallbackEvent::Attached { role: PowerRole::Sink, lease: true }]);
    tcpc.reset_to_disconnected();

    // A persistent `CC_STATUS` read error terminates cleanly in `Unattached` with `Open`
    // `cc_status` without looping.
    let gate = tcpc.port.debounce_gate().lock().await;
    tcpc.set_cc(snk_cc1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.hw().faults.cc_read = Fault::Always;
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_busy());
    assert!(!tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.cc_status(), CcStatus::default());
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
