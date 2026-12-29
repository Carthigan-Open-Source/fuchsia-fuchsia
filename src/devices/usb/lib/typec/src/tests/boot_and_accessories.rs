// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

/// Verifies that cold-boot `sync_initial_state` refreshes `cc_status`, handles idempotent
/// already-attached calls, and re-arms `on_unattached()` on unplug.
#[fuchsia::test]
fn test_boot_sync_initial_state() {
    const DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    let open = CcStatus::default();
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let mut h =
        FakeTimeHarness::new(snk_dbg, |p| p.with_cc_debounce(DEBOUNCE).with_pd_debounce(DEBOUNCE));

    // Calling `sync_initial_state` refreshes `cc_status` from hardware so orientation and
    // Sink Debug Accessory detection are populated.
    let _ = h.advance(zx::BootDuration::from_millis(1));
    h.sync(None).unwrap();
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::DebugAccessorySnk);
    assert_eq!(h.tcpc.cc_status(), snk_dbg);
    assert_eq!(h.tcpc.accessory(), Some(Accessory::DebugAccessorySnk));
    assert!(h.tcpc.telemetry().last_updated_time > zx::BootInstant::ZERO);

    // Calling `sync_initial_state` while already attached to the same partner is an
    // idempotent no-op and preserves the existing attachment without duplicate callbacks.
    h.tcpc.clear_events();
    h.sync(None).unwrap();
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::DebugAccessorySnk);
    assert!(h.tcpc.events().is_empty());

    // If the partner unplugs (`Open`, `Looking4Connection == 0`) before `sync_initial_state`
    // runs, `sync_initial_state` re-arms DRP toggling.
    h.cancel_scope();
    drop(h);
    let mut h =
        FakeTimeHarness::new(snk_dbg, |p| p.with_cc_debounce(DEBOUNCE).with_pd_debounce(DEBOUNCE));
    h.tcpc.hw().toggling = false;
    let tcpc = Arc::clone(&h.tcpc);
    assert_eq!(
        h.run(async move { tcpc.sample_attachable_role().await }).unwrap(),
        Some(PowerRole::Sink)
    );
    assert!(!h.tcpc.hw().toggling);
    h.tcpc.set_cc(open);
    let before_unplug_boot = h.tcpc.hw().unattached_count;
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.hw().unattached_count, before_unplug_boot + 1);
    assert!(h.tcpc.hw().toggling);

    // Calling `sync_initial_state` in `AttachWait.SNK` when CC has gone `Open` debounces
    // `tPDDebounce` exit to `Unattached` and invokes `on_unattached()`.
    h.cc_alert(snk_dbg, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    h.tcpc.set_cc(open);
    let before_unattached = h.tcpc.hw().unattached_count;
    h.sync(None).unwrap();
    h.advance_to_expiry(DEBOUNCE);
    assert!(h.tcpc.typec_state().is_unattached());
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached + 1);
    assert!(!h.tcpc.is_busy());
    h.cancel_scope();
}

/// Verifies that cold-boot `sync_initial_state` defers Source attachment in `AttachWait.SRC`
/// until `vSafe0V`, qualifies an existing `WaitingForVbus` Sink or Source phase on a second
/// `sync_initial_state` once VBUS is ready, and supersedes active `tCCDebounce` timers.
#[fuchsia::test]
fn test_boot_attach_vsafe0v_deferral_and_supersede() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let mut h = FakeTimeHarness::new(src_cc1, |p| p.with_cc_debounce(CC_DEB));

    // When `is_vbus_safe0v() == false` at the end of `tCCDebounce`, the port waits in
    // `AttachWait.SRC` (`WaitingForVbus`, no timer) until `handle_vbus_change` observes `vSafe0V`.
    h.tcpc.set_vsafe0v(false);
    h.tcpc.clear_events();
    h.sync(None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.pending_timer(), "none");
    assert!(!h.tcpc.is_connected());
    assert!(h.tcpc.events().is_empty());
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Source, lease: false }]
    );

    // A second `sync_initial_state` while already in `AttachWait.SRC (WaitingForVbus)` or
    // `AttachWait.SNK (WaitingForVbus)` qualifies the attach directly once VBUS is ready.
    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(src_cc1, |p| p.with_cc_debounce(CC_DEB));
    h.tcpc.set_vsafe0v(false);
    h.sync(None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.tcpc.set_vsafe0v(true);
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(snk_cc1, |p| p.with_cc_debounce(CC_DEB));
    h.tcpc.set_vbus_present(false);
    h.sync(None).unwrap();
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.pending_timer(), "none");
    h.tcpc.set_vbus_present(true);
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);

    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(snk_dbg, |p| p.with_cc_debounce(CC_DEB));

    // Calling `sync_initial_state` while an uncommitted `tCCDebounce` timer is running in
    // `AttachWait.SNK` supersedes the timer and commits `Attached.SNK` immediately.
    h.cc_alert(snk_dbg, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(h.tcpc.is_busy());
    h.sync(None).unwrap();
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::DebugAccessorySnk);
    assert!(!h.tcpc.is_busy());
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Sink, lease: false }]
    );
    h.cancel_scope();
}

/// Verifies that cold-boot `sync_initial_state` serializes with concurrent `handle_vbus_change`
/// calls, rolls back failed `on_partner_attached` callbacks, and ignores calls while disabled.
#[fuchsia::test(logging = false)]
async fn test_boot_attach_cancellation_guards() {
    let scope = fasync::Scope::new();
    let open = CcStatus::default();
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let tcpc = FakeTcpc::new(&scope, snk_dbg);

    // A `handle_vbus_change` queued while `sync_initial_state` is in `on_partner_attached`
    // waits for the cold-boot attach to finish before detaching on the actor.
    tcpc.clear_events();
    let (attach_hold, attach_started_rx) = tcpc.attach_gate().arm().await;
    let mut boot_fut = pin!(tcpc.sync_initial_state(None));
    poll_until_oneshot(boot_fut.as_mut(), attach_started_rx).await;
    tcpc.set_cc(open);
    tcpc.set_vbus_present(false);
    let mut unplug_fut = pin!(tcpc.handle_vbus_change(None));
    assert!(poll!(&mut unplug_fut).is_pending());
    drop(attach_hold);
    boot_fut.await.unwrap();
    unplug_fut.await.unwrap();
    assert!(!tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(
        tcpc.events(),
        vec![
            CallbackEvent::Attached { role: PowerRole::Sink, lease: false },
            CallbackEvent::Detached { lease: false }
        ]
    );
    tcpc.set_vbus_present(true);

    // If `on_partner_attached` fails during `sync_initial_state`, the attach rolls back
    // (`attach_count` is unchanged) and the partner, whose `Rp` is still present, is held in
    // `AttachWait.SNK` (USB Type-C R2.5 §4.5.2.2.4.2).
    let attach_count = tcpc.telemetry().attach_count;
    tcpc.set_cc(snk_dbg);
    tcpc.hw().faults.attach = Fault::Always;
    assert!(tcpc.sync_initial_state(None).await.is_err());
    assert!(!tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(tcpc.cc_status(), snk_dbg);
    assert_eq!(tcpc.telemetry().attach_count, attach_count);
    assert_eq!(tcpc.telemetry().sink_attach_failure_count, 1);
    tcpc.hw().faults.attach = Fault::Ok;

    // Calling `sync_initial_state` while `is_disabled()` is a no-op and leaves the port in
    // `Disabled`.
    let tcpc = FakeTcpc::new(&scope, snk_dbg);
    tcpc.test_mutate(|s| s.set_disabled(true)).await;
    tcpc.sync_initial_state(None).await.unwrap();
    assert!(!tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.events().is_empty());
}

/// Verifies that `FakeTcpc::default_config` timing boundaries vs. custom `tCCDebounce`,
/// `tPDDebounce`, `tSRCDisconnect`, and `tRpValueChange` durations fire at exact fake-time
/// instants and select the matching duration per phase.
#[fuchsia::test]
fn test_debounce_durations_select_by_phase() {
    const CUSTOM_ATTACH: zx::BootDuration = zx::BootDuration::from_millis(150);
    const CUSTOM_SNK_EXIT: zx::BootDuration = zx::BootDuration::from_millis(15);
    const CUSTOM_SOURCE_DISCONNECT: zx::BootDuration = zx::BootDuration::from_millis(10);
    const CUSTOM_RP_CHANGE: zx::BootDuration = zx::BootDuration::from_millis(12);
    const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

    for (name, attach, snk_exit, src_disconnect, rp_change, cfg) in [
        (
            "default",
            DEFAULT_T_CC_DEBOUNCE,
            DEFAULT_T_PD_DEBOUNCE,
            DEFAULT_T_SRC_DISCONNECT,
            DEFAULT_T_RP_VALUE_CHANGE,
            TypecConfig::new()
                .with_port_type(PortType::Drp(TryRole::None))
                .with_discharge_timeout(zx::BootDuration::INFINITE)
                .with_bulk_discharge_timeout(zx::BootDuration::INFINITE),
        ),
        (
            "custom",
            CUSTOM_ATTACH,
            CUSTOM_SNK_EXIT,
            CUSTOM_SOURCE_DISCONNECT,
            CUSTOM_RP_CHANGE,
            TypecConfig::new()
                .with_port_type(PortType::Drp(TryRole::None))
                .with_cc_debounce(CUSTOM_ATTACH)
                .with_pd_debounce(CUSTOM_SNK_EXIT)
                .with_src_disconnect(CUSTOM_SOURCE_DISCONNECT)
                .with_rp_value_change(CUSTOM_RP_CHANGE)
                .with_discharge_timeout(zx::BootDuration::INFINITE)
                .with_bulk_discharge_timeout(zx::BootDuration::INFINITE),
        ),
    ] {
        let mut h = FakeTimeHarness::new(OPEN, |_| cfg);
        let step = |h: &mut FakeTimeHarness,
                    cc: CcStatus,
                    duration: zx::BootDuration,
                    before: TypecState,
                    after: TypecState| {
            h.cc_alert(cc, None).unwrap();
            if duration == zx::BootDuration::ZERO {
                assert_eq!(h.tcpc.typec_state(), after, "{name} zero-duration step");
            } else {
                assert_eq!(h.tcpc.typec_state(), before, "{name} before-expiry step");
                assert!(!h.advance(duration - ONE_MS), "{name} timer fired 1ms early");
                assert_eq!(h.tcpc.typec_state(), before, "{name} before-expiry state");
                h.advance_to_expiry(ONE_MS);
                assert_eq!(h.tcpc.typec_state(), after, "{name} after-expiry state");
            }
        };

        // Enter `AttachWait.SNK`, abort to `Open` (`tPDDebounce` -> `Unattached.SRC`), attach Sink,
        // update `Rp` (`tRpValueChange`), detach via VBUS loss, and verify Source detach (`tSRCDisconnect`).
        h.cc_alert(SNK_CC1, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk, "{name}");
        step(&mut h, OPEN, snk_exit, TypecState::AttachWaitSnk, TypecState::UnattachedSrc);
        step(&mut h, SNK_CC1, attach, TypecState::AttachWaitSnk, TypecState::AttachedSnk);
        step(&mut h, SNK_CC1_3A0, rp_change, TypecState::AttachedSnk, TypecState::AttachedSnk);
        assert_eq!(
            h.tcpc.events().last().unwrap(),
            &CallbackEvent::SinkRp { rp: RpValue::Rp3_0A, lease: false },
            "{name}"
        );

        // CC `Open` in `Attached.SNK` stays attached until VBUS drops (`tSRCDisconnect`/VBUS loss).
        h.tcpc.set_vbus_level(VbusLevel::Present);
        h.cc_alert(OPEN, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk, "{name}");
        h.tcpc.set_vbus_present(false);
        h.vbus_alert(None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk, "{name}");
        h.tcpc.set_vbus_present(true);

        step(&mut h, SRC_CC1, attach, TypecState::AttachWaitSrc, TypecState::AttachedSrc);
        step(&mut h, OPEN, src_disconnect, TypecState::AttachedSrc, TypecState::UnattachedSnk);
        h.cancel_scope();
    }

    // Even at cold boot, a Sink partner is debounced for `DEFAULT_T_CC_DEBOUNCE` before sourcing VBUS.
    let mut h = FakeTimeHarness::new(SRC_CC1, |_| {
        TypecConfig::new()
            .with_port_type(PortType::Drp(TryRole::None))
            .with_discharge_timeout(zx::BootDuration::INFINITE)
            .with_bulk_discharge_timeout(zx::BootDuration::INFINITE)
    });
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance_to_expiry(DEFAULT_T_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.cancel_scope();
}

/// Verifies that Sink Debug Accessory Mode is opt-in (`false` by default) and unsupported `Rd/Rd`
/// or `Ra/Ra` accessory terminations hold `AttachWait.SRC` without sourcing VBUS.
#[fuchsia::test]
fn test_opt_in_sink_debug_and_unsupported_accessories() {
    const DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    let new_default = || {
        FakeTimeHarness::new(OPEN, |p| {
            p.with_sink_debug_accessory_mode(false)
                .with_cc_debounce(DEBOUNCE)
                .with_pd_debounce(DEBOUNCE)
        })
    };
    let mut h = new_default();
    h.tcpc.set_cc(SNK_DBG);
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(h.tcpc.events().is_empty());

    h.cancel_scope();
    drop(h);
    let mut h = new_default();
    h.cc_alert(SNK_DBG, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert!(!h.tcpc.is_connected());
    assert_eq!(h.tcpc.accessory(), None);
    assert_eq!(h.tcpc.orientation(), None);
    assert!(h.tcpc.events().is_empty());

    // Transition during `tCCDebounce` in `AttachWait.SRC` from `SRC_CC1` to `SRC_RA_RA` cancels
    // the attach debounce and holds `AttachWait.SRC` without going through `Unattached`.
    h.cc_alert(OPEN, None).unwrap();
    h.advance_to_expiry(DEBOUNCE);
    h.tcpc.clear_events();
    let before_unattached = h.tcpc.hw().unattached_count;
    h.cc_alert(SRC_CC1, None).unwrap();
    h.tcpc.set_cc(SRC_RA_RA);
    h.advance_to_expiry(DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached);
    assert!(h.tcpc.events().is_empty());

    // `AttachWait.SNK` exit (`tPDDebounce`) that re-samples `SNK_CC1` at timer expiry keeps
    // `AttachWait.SNK` and resumes `tCCDebounce`.
    h.cancel_scope();
    drop(h);
    let mut h = new_default();
    h.cc_alert(SNK_CC1, None).unwrap();
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.active_debounce_direction(), Some(DebounceDirection::Disconnect));
    h.tcpc.set_cc(SNK_CC1);
    h.advance_to_expiry(DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    h.advance_to_expiry(DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Sink, lease: false }]
    );

    // `SRC_DBG` (`Rd/Rd`) and `SRC_RA_RA` (`Ra/Ra`) hold `AttachWait.SRC` without sourcing VBUS.
    h.cancel_scope();
    drop(h);
    let mut h = new_default();
    h.cc_alert(SRC_DBG, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.tcpc.set_vsafe0v(true);
    h.vbus_alert(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!h.tcpc.is_connected());
    assert!(!h.tcpc.typec_state().is_sourcing_vbus());
    assert!(h.tcpc.events().is_empty());

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

    h.tcpc.clear_events();
    h.cc_alert(SRC_RA_RA, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!h.tcpc.is_connected());
    assert!(!h.tcpc.typec_state().is_sourcing_vbus());
    assert!(h.tcpc.events().is_empty());
    h.cancel_scope();
}

/// Verifies that `CC_STATUS` read errors during `sync_initial_state` return `Err` in `Unattached`,
/// Sink VBUS read errors return `Err` while falling back to `tCCDebounce` in `AttachWait.SNK`
/// (recovering on transient failure and settling in `Unattached.SNK` on persistent failure), and
/// `AttachWait.SRC` conservatively arms discharge on a `vSafe0V` read error before a later read
/// error at `tCCDebounce` expiry runs `on_unattached` and re-detects the partner.
#[fuchsia::test(logging = false)]
fn test_boot_attach_read_errors_fail_cleanly() {
    const CC_DEB: zx::BootDuration = zx::BootDuration::from_millis(10);

    let src_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let mut h = FakeTimeHarness::new(src_cc2, |p| p.with_cc_debounce(CC_DEB));

    h.tcpc.hw().faults.cc_read = Fault::Always;
    assert!(h.sync(None).is_err());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!h.tcpc.typec_state().is_sourcing_vbus());

    // A transient Sink VBUS read error during `sync_initial_state` returns `Err` to the caller
    // while arming `tCCDebounce` with the caller's wake lease, recovering to `Attached.SNK`.
    h.tcpc.clear_events();
    h.tcpc.set_cc(snk_cc1);
    h.tcpc.set_vbus_present(true);
    h.tcpc.hw().faults.vbus_present = Fault::Once;
    let (lease, _peer) = zx::EventPair::create();
    assert!(h.sync(Some(lease)).is_err());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(h.tcpc.pending_timer(), "cc_attach");
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(
        h.tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Sink, lease: true }]
    );

    // A persistent Sink VBUS read error returns `Err`, enters `AttachWait.SNK`, and settles in
    // `Unattached.SNK` once `tCCDebounce` recovery ends.
    h.cancel_scope();
    drop(h);
    let mut h = FakeTimeHarness::new(snk_cc1, |p| p.with_cc_debounce(CC_DEB));
    h.tcpc.hw().faults.vbus_present = Fault::Always;
    assert!(h.sync(None).is_err());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSnk);
    h.advance_to_expiry(CC_DEB);
    h.advance_to_expiry(CC_DEB);
    assert!(!h.tcpc.is_busy());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    h.tcpc.set_vbus_present(true);

    h.tcpc.set_cc(src_cc2);
    h.tcpc.hw().faults.vsafe0v = Fault::Always;
    let before_unattached = h.tcpc.hw().unattached_count;
    h.sync(None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(h.tcpc.is_vbus_discharge_armed());
    h.tcpc.set_vsafe0v(true);
    h.tcpc.hw().faults.vsafe0v = Fault::Once;
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.hw().unattached_count, before_unattached + 1);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance_to_expiry(CC_DEB);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    h.cancel_scope();
}

/// Verifies that a Source attach at cold boot runs `tCCDebounce` (R2.5 §4.5.2.2.8.2), so
/// `sync_initial_state` returns in `AttachWait.SRC` and `on_partner_attached` runs when the
/// debounce timer expires, sourcing VBUS.
#[fuchsia::test]
async fn test_sync_initial_state_source_runs_cc_debounce() {
    let scope = fasync::Scope::new();
    let src_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);
    let tcpc = FakeTcpc::new(&scope, CcStatus::default());
    tcpc.set_vsafe0v(true);
    tcpc.set_cc(src_cc2);
    let (attach_hold, attach_started_rx) = tcpc.attach_gate().arm().await;
    tcpc.sync_initial_state(None).await.unwrap();
    attach_started_rx.await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.active_debounce_direction(), Some(DebounceDirection::Attach));
    drop(attach_hold);
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_connected());
    assert!(tcpc.typec_state().is_sourcing_vbus());
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.active_debounce_direction(), None);
    assert_eq!(
        tcpc.events(),
        vec![CallbackEvent::Attached { role: PowerRole::Source, lease: false }]
    );
}

/// Verifies that a cold-boot `sync_initial_state` while the TCPC is DRP-toggling still runs
/// `on_unattached`, and that a cold-boot Sink attach (which skips `AttachWait`) stops VBUS
/// discharge before `on_partner_attached`.
#[fuchsia::test]
async fn test_cold_boot_unattached_and_sink_attach_disarm_discharge() {
    let scope = fasync::Scope::new();

    let toggling = FakeTcpc::new(&scope, CcStatus::LOOKING4CONNECTION);
    toggling.sync_initial_state(None).await.unwrap();
    assert_eq!(toggling.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(toggling.hw().unattached_count, 1);

    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let unsynced = FakeTcpc::new(&scope, snk_cc1);
    unsynced.sync_initial_state(None).await.unwrap();
    assert_eq!(unsynced.typec_state(), TypecState::AttachedSnk);
    assert!(!unsynced.is_vbus_discharge_armed());
    assert_eq!(unsynced.discharge_writes(), vec![false]);

    let attached = FakeTcpc::new(&scope, CcStatus::default());
    attached.set_vsafe0v(false);
    attached.sync_initial_state(None).await.unwrap();
    assert!(attached.is_vbus_discharge_armed());
    attached.set_cc(snk_cc1);
    attached.sync_initial_state(None).await.unwrap();
    assert_eq!(attached.typec_state(), TypecState::AttachedSnk);
    assert!(!attached.is_vbus_discharge_armed());
    assert_eq!(attached.discharge_writes(), vec![true, false]);
}
