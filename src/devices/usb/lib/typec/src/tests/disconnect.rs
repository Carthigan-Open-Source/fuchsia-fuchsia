// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

/// Verifies that `Typec` debounces Sink and Source attach/disconnect, role switches, wake leases,
/// and Inspect properties.
#[fuchsia::test]
fn test_sink_and_source_debounce() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const PD_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const SRC_DISC: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |p| {
        p.with_cc_debounce(CC_DEB).with_pd_debounce(PD_DEB).with_src_disconnect(SRC_DISC)
    });
    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            is_connected: false,
            typec_state: "Unattached.SNK",
            attach_count: 0u64,
            disconnect_count: 0u64,
            debounce_cancelled_count: 0u64,
        });
    });

    // 1. Start Sink attach, then bounce to Open (`tPDDebounce` exit from `AttachWait.SNK`) before
    // attach debounce expires (`on_unattached` runs).
    let before_unattached = h.tcpc.hw().unattached_count;
    h.cc_alert(SNK_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.active_debounce_direction(), Some(DebounceDirection::Attach));
    assert!(h.tcpc.is_busy());

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.active_debounce_direction(), Some(DebounceDirection::Disconnect));
    h.advance_to_expiry(PD_DEB);
    assert!(!h.tcpc.is_busy());
    assert!(!h.tcpc.is_connected());
    assert!(h.tcpc.typec_state().is_unattached());
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached + 1);

    // 2. Stable Sink attach with wake lease -> Attached.SNK.
    let (lease, _peer) = zx::EventPair::create();
    h.cc_alert(SNK_CC1, Some(lease)).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert!(h.tcpc.is_connected());
    assert!(!h.tcpc.typec_state().is_sourcing_vbus());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.attached_power_role(), Some(PowerRole::Sink));
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Normal));

    // 3. `Attached.SNK` ignores CC `Open` while VBUS stays present (R2.5 §4.5.2.2.5.2).
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.active_debounce_direction(), None);
    assert!(!h.tcpc.is_busy());
    assert!(h.tcpc.is_connected());
    h.tcpc.set_cc(SNK_CC1);

    // 4. Role reversal from `Attached.SNK` to Source (`SrcRa` on CC1, `SrcRd` on CC2): VBUS loss
    // detaches `Attached.SNK` to `Unattached` (R2.5 §4.5.2.2.5.2), after which `CC_STATUS`
    // attaches `Attached.SRC`.
    h.tcpc.set_vbus_present(false);
    h.tcpc.set_cc(SRC_RD_RA_CC2);
    h.vbus_alert(None).unwrap();
    h.cc_alert(SRC_RD_RA_CC2, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert!(h.tcpc.is_connected());
    assert!(h.tcpc.typec_state().is_sourcing_vbus());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.attached_power_role(), Some(PowerRole::Source));
    assert_eq!(h.tcpc.accessory(), None);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Reverse));

    // Transient disconnect bounce in `Attached.SRC` that recovers during `tSRCDisconnect`.
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.active_debounce_direction(), Some(DebounceDirection::Disconnect));
    h.cc_alert(SRC_RD_RA_CC2, None).unwrap();
    assert!(!h.tcpc.is_busy());
    assert!(h.tcpc.is_connected());

    let snap = inspect_snapshot(h.tcpc.as_ref());
    h.run(async move {
        assert_data_tree!(snap, root: contains {
            is_connected: true,
            cc1_state: "SRC.Ra",
            cc2_state: "SRC.Rd",
            typec_state: "Attached.SRC",
            active_debounce_direction: "none",
            attach_count: 2u64,
            disconnect_count: 1u64,
            debounce_cancelled_count: 2u64,
        });
    });

    // 5. Confirmed disconnect -> Unattached.
    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(SRC_DISC);
    assert!(!h.tcpc.is_connected());
    assert!(!h.tcpc.typec_state().is_sourcing_vbus());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.attached_power_role(), None);
    assert_eq!(
        h.tcpc.events(),
        vec![
            CallbackEvent::Attached { role: PowerRole::Sink, lease: true },
            CallbackEvent::Detached { lease: false },
            CallbackEvent::Attached { role: PowerRole::Source, lease: false },
            CallbackEvent::Detached { lease: false },
        ]
    );
}

/// Verifies that same-pin `Rp` updates keep `tCCDebounce` running, `Attached.SNK` preserves its
/// committed orientation across CC noise while VBUS stays present, and VBUS loss re-debounces on a
/// swapped pin or DTS `Rp` pair.
#[fuchsia::test]
fn test_attached_sink_same_pin_and_pin_swap_debounce() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const RP_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let open = CcStatus::default();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let snk_cc1_3a0 = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);
    let snk_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);
    let mut h =
        FakeTimeHarness::new(open, |p| p.with_cc_debounce(CC_DEB).with_rp_value_change(RP_DEB));

    // 1. Same-pin interrupt (`SnkDefault -> SnkPower3_0` on `CC1`) during `tCCDebounce` keeps the
    // existing attach debounce running; the rise commits after `tCCDebounce`.
    h.tcpc.clear_events();
    h.cc_alert(snk_cc1, None).unwrap();
    h.cc_alert(snk_cc1_3a0, None).unwrap();
    assert!(h.tcpc.events().is_empty());
    h.advance_to_expiry(CC_DEB);
    assert!(h.tcpc.is_connected());
    h.advance_to_expiry(RP_DEB);
    assert_eq!(h.tcpc.cc_status(), snk_cc1_3a0);

    // Same-pin dynamic Rp update while attached as Sink emits `on_sink_rp_changed` once the new
    // level survives `tRpValueChange`.
    h.tcpc.clear_events();
    h.cc_alert(snk_cc1, None).unwrap();
    h.advance_to_expiry(RP_DEB);
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::SinkRp { rp: RpValue::Default, lease: false }]);
    assert_eq!(h.tcpc.active_debounce_direction(), None);
    assert_eq!(h.tcpc.cc_status(), snk_cc1);

    // 2. While VBUS stays present, noisy `Ra/Ra` or opposite-pin `snk_cc2` samples keep
    // `Attached.SNK` at its committed `Normal` orientation (R2.5 §4.5.2.2.5.1-2).
    let ra_ra = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa);
    h.cc_alert(ra_ra, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Normal));
    h.cc_alert(snk_cc2, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Normal));

    // 3. VBUS loss detaches `CC1` and re-debounces attach on `CC2` once VBUS returns.
    h.tcpc.set_vbus_present(false);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    h.tcpc.set_vbus_present(true);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Reverse));

    // 4. Dynamic `Rp` change on an attached Sink Debug Accessory
    // (`SnkPower3_0/SnkDefault -> SnkPower1_5/SnkDefault`) emits `on_sink_rp_changed(Rp1_5A)`.
    let snk_dbg_3a0 = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let snk_dbg_1a5 = CcStatus::new(CcPinState::SnkPower1_5, CcPinState::SnkDefault);
    h.tcpc.set_cc(snk_dbg_3a0);
    h.tcpc.set_vbus_present(false);
    h.vbus_alert(None).unwrap();
    h.advance_to_expiry(CC_DEB);
    h.tcpc.set_vbus_present(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.accessory(), Some(Accessory::DebugAccessorySnk));
    h.tcpc.clear_events();
    h.cc_alert(snk_dbg_1a5, None).unwrap();
    h.advance_to_expiry(RP_DEB);
    assert_eq!(h.tcpc.events(), vec![CallbackEvent::SinkRp { rp: RpValue::Rp1_5A, lease: false }]);
}

/// Verifies that single-sample CC glitches in `Attached.SRC` debounce without restarting the timer
/// and stay attached when the original pin recovers.
#[fuchsia::test]
fn test_disconnect_debounce_ignores_intermediate_glitches() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const SRC_DISC: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h =
        FakeTimeHarness::new(SRC_CC2, |p| p.with_cc_debounce(CC_DEB).with_src_disconnect(SRC_DISC));
    h.cc_alert(SRC_CC2, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    h.tcpc.clear_events();

    h.cc_alert(SNK_CC1, None).unwrap();
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.active_debounce_direction(), Some(DebounceDirection::Disconnect));
    let timer_id = h.tcpc.test_state().timer_id.unwrap();
    // Noisy sample on `SRC_CC1` during disconnect window keeps the same timer running.
    h.cc_alert(SRC_CC1, None).unwrap();
    assert_eq!(h.tcpc.test_state().timer_id, Some(timer_id));
    // Original `SRC_CC2` recovers before disconnect timer expires.
    h.tcpc.set_cc(SRC_CC2);
    h.advance_to_expiry(SRC_DISC);
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.events().is_empty());
}

/// Verifies that `Attached.SRC` disconnect bounce recovery on the same pin stays attached and
/// recovery on a different pin (`CC1 -> Open -> CC2`) detaches `CC1` before attaching `CC2`.
#[fuchsia::test]
fn test_disconnect_debounce_recovery_and_pin_swap() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);
    const SRC_DISC: zx::BootDuration = zx::BootDuration::from_millis(10);

    let open = CcStatus::default();
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let src_cc1_ra = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa);
    let src_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);

    let mut h =
        FakeTimeHarness::new(src_cc1, |p| p.with_cc_debounce(CC_DEB).with_src_disconnect(SRC_DISC));
    h.cc_alert(src_cc1, None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    // 1. Disconnect bounce recovery (`SrcRd/Open -> Open -> SrcRd/SrcRa`) via interrupt cancels the
    // disconnect debounce and keeps the port connected in `Attached.SRC`.
    h.tcpc.clear_events();
    h.cc_alert(open, None).unwrap();
    assert_eq!(h.tcpc.active_debounce_direction(), Some(DebounceDirection::Disconnect));
    h.cc_alert(src_cc1_ra, None).unwrap();
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.active_debounce_direction(), None);
    assert!(h.tcpc.events().is_empty());
    assert!(!h.advance(SRC_DISC));
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.cc_status(), src_cc1_ra);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Normal));

    // 2. Disconnect bounce recovery (`SrcRd/Open -> Open -> SrcRd/Open`) detected at timer
    // re-sample (without an intermediate IRQ) keeps the port attached in `Attached.SRC`.
    h.cc_alert(open, None).unwrap();
    h.tcpc.set_cc(src_cc1);
    h.advance_to_expiry(SRC_DISC);
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.events().is_empty());

    // 3. Disconnect bounce where CC recovers on a different pin (`CC1 -> Open -> CC2`) at timer
    // re-sample detaches `CC1` and debounces attach on `CC2` once VBUS is at `vSafe0V`.
    h.cc_alert(open, None).unwrap();
    h.tcpc.set_cc(src_cc2);
    h.advance_to_expiry(SRC_DISC);
    h.advance_to_expiry(CC_DEB);
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Reverse));

    // 4. Disconnect bounce interrupted by a pin-swap IRQ (`CC2 -> Open -> CC1`) forces full
    // detach teardown before attaching on `CC1`.
    h.cc_alert(open, None).unwrap();
    h.cc_alert(src_cc1, None).unwrap();
    h.advance_to_expiry(SRC_DISC);
    h.advance_to_expiry(CC_DEB);
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Normal));
}

/// Verifies that an active-pin swap (`Attached.SRC` CC1 -> CC2) and a Sink-to-Source role switch
/// pass through `Unattached` (`on_unattached`), and wake leases stay alive across `handle_cc_status`
/// and across Source detach -> re-attach.
#[fuchsia::test]
async fn test_on_unattached_hook_on_role_switch_and_detach() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);

    // 1a. Active CC pin swap (`SRC_CC1 -> SRC_CC2`) runs `on_partner_detached` and `on_unattached`,
    // then re-enters `AttachWait.SRC` with the detach lease carried through into `on_partner_attached`.
    tcpc.set_cc(SRC_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    tcpc.clear_events();
    let before = tcpc.hw().unattached_count;

    let (swap_lease, _swap_peer) = zx::EventPair::create();
    tcpc.set_cc(SRC_CC2);
    tcpc.handle_cc_status(Some(swap_lease)).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.orientation(), Some(fconnector::Orientation::Reverse));
    assert_eq!(tcpc.hw().unattached_count, before + 1);
    assert_eq!(
        tcpc.events(),
        vec![
            CallbackEvent::Detached { lease: true },
            CallbackEvent::Attached { role: PowerRole::Source, lease: true }
        ]
    );
    tcpc.clear_events();

    // Detach Source, attach `SNK_CC1`, then test Sink-to-Source role switch via VBUS loss.
    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.hw().unattached_count, before + 2);
    tcpc.set_cc(SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    tcpc.clear_events();

    // 1b. Sink-to-Source role switch: VBUS loss detaches `Attached.SNK` to `Unattached`
    // (`on_unattached`), after which `SRC_CC2` enters `AttachWait.SRC -> Attached.SRC`.
    tcpc.set_vbus_present(false);
    tcpc.set_cc(SRC_CC2);
    tcpc.handle_vbus_change(None).await.unwrap();
    assert_eq!(tcpc.hw().unattached_count, before + 3);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(
        tcpc.events(),
        vec![
            CallbackEvent::Detached { lease: false },
            CallbackEvent::Attached { role: PowerRole::Source, lease: false }
        ]
    );
    tcpc.clear_events();

    tcpc.set_cc(OPEN);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(tcpc.events(), vec![CallbackEvent::Detached { lease: false }]);
    assert_eq!(tcpc.hw().unattached_count, before + 4);

    // 2. When `Ra/Ra` enters `AttachWait.SRC` (held without `tCCDebounce` timer), `wake_lease` is
    // held across `handle_cc_status` and dropped upon completion.
    let audio_tcpc = FakeTcpc::new_drp_with_config(
        &scope,
        FakeTcpc::default_config(),
        CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa),
    );
    let (cc_hold, cc_started_rx) = audio_tcpc.cc_read_gate().arm().await;
    let (lease, lease_peer) = zx::EventPair::create();
    let mut cc_fut = pin!(audio_tcpc.handle_cc_status(Some(lease)));
    poll_until_oneshot(cc_fut.as_mut(), cc_started_rx).await;
    assert!(!is_lease_closed(&lease_peer));
    drop(cc_hold);
    cc_fut.await.unwrap();
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that the wake lease from a Sink disconnect event reaches `on_partner_detached`.
#[fuchsia::test]
async fn test_disconnect_wake_lease_handoff() {
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, SNK_CC1);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_connected());

    // Sink unplug (VBUS loss): the VBUS interrupt's lease is handed to `on_partner_detached`.
    tcpc.clear_events();
    let (lease, _lease_peer) = zx::EventPair::create();
    tcpc.set_cc(OPEN);
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(Some(lease)).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.events(), vec![CallbackEvent::Detached { lease: true }]);
}
