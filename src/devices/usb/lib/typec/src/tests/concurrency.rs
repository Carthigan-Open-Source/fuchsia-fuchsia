// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

const RANDOM_CONFIG_COMBINATIONS: usize = 32;
const RANDOM_STEPS_PER_CONFIG: usize = 32;
const RANDOM_OVERLAP_WINDOW: usize = 4;
const RANDOM_CHOICE_COUNT: u64 = 14;
const RANDOM_VBUS_CHOICE_COUNT: u64 = 5;
const RANDOM_CC_ERR_PERIOD: u64 = 8;
const RANDOM_FAIL_ATTACH_PERIOD: u64 = 11;
const RANDOM_FAIL_ROLE_PERIOD: u64 = 9;
const RANDOM_FAIL_POWER_WRITE_PERIOD: u64 = 13;
const RANDOM_FAIL_SOURCE_DISABLE_PERIOD: u64 = 7;
const RANDOM_SEED: u64 = 0x5eed_cafe_d00d_beef;

/// Verifies that cancelling an active attach or disconnect timer clears the deadline slot while
/// an in-flight command is active, so a stale timer never attaches or detaches afterwards.
#[fuchsia::test]
fn test_cancelled_timer_is_discarded_by_actor() {
    const DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    for is_disconnect in [false, true] {
        let mut h = FakeTimeHarness::new(SRC_CC1, |p| {
            p.with_cc_debounce(DEBOUNCE).with_src_disconnect(DEBOUNCE)
        });

        let (cc_hold, cc_started_rx) = {
            if is_disconnect {
                h.cc_alert(SRC_CC1, None).unwrap();
                h.advance_to_expiry(DEBOUNCE);
                assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
                h.tcpc.clear_events();

                h.cc_alert(OPEN, None).unwrap();
                assert_eq!(h.tcpc.active_debounce_direction(), Some(DebounceDirection::Disconnect));
                h.tcpc.set_cc(SRC_CC1);
            } else {
                h.cc_alert(SRC_CC1, None).unwrap();
                assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
                h.tcpc.set_cc(OPEN);
            }
            arm_gate_now(&mut h.exec, h.tcpc.cc_read_gate())
        };
        let tcpc = Arc::clone(&h.tcpc);
        let mut cancel_fut = pin!(tcpc.handle_cc_status(None));
        assert!(h.exec.run_until_stalled(&mut cancel_fut).is_pending());
        let mut rx_fut = pin!(cc_started_rx);
        assert!(h.exec.run_until_stalled(&mut rx_fut).is_ready());
        // Advance past `DEBOUNCE` while `cancel_fut` is in flight on the actor so the old timer
        // has already expired and queues behind `cancel_fut`.
        let delta = fasync::MonotonicDuration::from_nanos(DEBOUNCE.into_nanos());
        h.exec.set_fake_time(h.exec.now() + delta);
        let _ = h.exec.wake_expired_timers();
        let _ = h.exec.run_until_stalled(&mut pin!(futures::future::pending::<()>()));
        assert!(h.tcpc.test_state().turn_busy);

        // Restore the pre-cancel CC on the wire before releasing `cc_hold` so any uncancelled
        // stale timer expiry would mistakenly finish the old transition.
        h.tcpc.set_cc(if is_disconnect { OPEN } else { SRC_CC1 });
        drop(cc_hold);
        assert_matches!(h.exec.run_until_stalled(&mut cancel_fut), Poll::Ready(Ok(())));
        h.flush();
        assert!(!h.tcpc.is_busy());
        if is_disconnect {
            assert!(h.tcpc.is_connected());
            assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
            assert!(h.tcpc.events().is_empty(), "a cancelled disconnect timer must not detach");
        } else {
            assert!(!h.tcpc.is_connected());
            assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        }
        h.cancel_scope();
    }
}

/// Verifies that active cable `Ra -> Open` transitions after enabling `VCONN` keep `Attached.SRC`
/// connected without a false disconnect debounce.
#[fuchsia::test]
fn test_active_cable_ra_to_open_stays_attached_src() {
    const DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    let open = CcStatus::default();
    let src_with_ra = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRd);
    let src_after_vconn_enabled = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);

    let mut h =
        FakeTimeHarness::new(open, |p| p.with_cc_debounce(DEBOUNCE).with_src_disconnect(DEBOUNCE));
    h.tcpc.set_vsafe0v(true);

    h.cc_alert(src_with_ra, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
    h.advance_to_expiry(DEBOUNCE);
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.orientation(), Some(fconnector::Orientation::Reverse));

    // When `EnableVconn = 1` disconnects the `CC1` (`Ra`) comparator (`CC1 = Open, CC2 = SrcRd`),
    // `shares_connected_cc_pin` keeps `Attached.SRC` connected without false disconnect debounce.
    h.cc_alert(src_after_vconn_enabled, None).unwrap();
    assert!(h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);

    // Detaching returns to `Unattached.SNK`.
    h.cc_alert(open, None).unwrap();
    h.advance_to_expiry(DEBOUNCE);
    assert!(!h.tcpc.is_connected());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    h.cancel_scope();
}

/// Verifies that state machine invariants hold across seeded randomized CC, `vSafe0V`, error,
/// disable/enable, port-type, VBUS fault, supply-loss, failed VBUS cut, and register-reset
/// sequences.
#[fuchsia::test(logging = false)]
fn test_randomized_state_machine_invariants() {
    let cc_samples = [
        CcStatus::default(),
        CcStatus::LOOKING4CONNECTION,
        CcStatus::new(CcPinState::SnkDefault, CcPinState::Open),
        CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open),
        CcStatus::new(CcPinState::Open, CcPinState::SnkPower1_5),
        CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault),
        CcStatus::new(CcPinState::SrcRd, CcPinState::Open),
        CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRd),
        CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRd),
        CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa),
        CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa),
    ];

    let mut rng = RANDOM_SEED;
    let mut next_u64 = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let drain_timers = |h: &mut FakeTimeHarness| {
        h.flush();
        while h.tcpc.is_busy() {
            assert!(
                h.advance(crate::port::APPLY_RC_SETTLE_FLOOR),
                "expected pending timer to expire within APPLY_RC_SETTLE_FLOOR (state={:?}, pending_timer={})",
                h.tcpc.typec_state(),
                h.tcpc.pending_timer()
            );
        }
    };

    for cfg_idx in 0..RANDOM_CONFIG_COMBINATIONS {
        let mut h = FakeTimeHarness::new(CcStatus::LOOKING4CONNECTION, |p| {
            p.with_port_type(if cfg_idx & 2 != 0 {
                PortType::Drp(TryRole::Sink)
            } else {
                PortType::Drp(TryRole::None)
            })
            .with_sink_debug_accessory_mode(cfg_idx & 1 != 0)
            .with_drp_try(zx::BootDuration::ZERO)
            .with_try_cc_debounce(zx::BootDuration::ZERO)
            .with_try_wait_src_debounce(zx::BootDuration::ZERO)
            .with_try_snk_cooldown(if cfg_idx & 1 != 0 {
                zx::BootDuration::ZERO
            } else {
                zx::BootDuration::INFINITE
            })
        });
        h.tcpc.hw().yield_in_callbacks = true;

        for step in 0..RANDOM_STEPS_PER_CONFIG {
            let choice = next_u64() % RANDOM_CHOICE_COUNT;
            let cc_choice = cc_samples[(next_u64() as usize) % cc_samples.len()];
            if next_u64() % RANDOM_CC_ERR_PERIOD == 0 {
                h.tcpc.hw().faults.cc_read = Fault::Always;
            } else {
                h.tcpc.set_cc(cc_choice);
            }
            match next_u64() % RANDOM_VBUS_CHOICE_COUNT {
                0 => {
                    h.tcpc.set_vsafe0v(true);
                    h.tcpc.set_vbus_present(true);
                }
                1 => h.tcpc.set_vsafe0v(false),
                2 => h.tcpc.set_vbus_present(false),
                3 => h.tcpc.hw().faults.vsafe0v = Fault::Always,
                _ => h.tcpc.hw().faults.vbus_present = Fault::Always,
            }
            h.tcpc.hw().faults.attach =
                Fault::always_if(next_u64() % RANDOM_FAIL_ATTACH_PERIOD == 0);
            h.tcpc.hw().faults.role_write =
                Fault::always_if(next_u64() % RANDOM_FAIL_ROLE_PERIOD == 0);
            h.tcpc.hw().faults.sink =
                Fault::always_if(next_u64() % RANDOM_FAIL_POWER_WRITE_PERIOD == 0);
            h.tcpc.hw().faults.source_enable =
                Fault::always_if(next_u64() % RANDOM_FAIL_POWER_WRITE_PERIOD == 0);
            h.tcpc.hw().faults.source_disable =
                Fault::always_if(next_u64() % RANDOM_FAIL_SOURCE_DISABLE_PERIOD == 0);
            h.tcpc.hw().faults.discharge =
                Fault::always_if(next_u64() % RANDOM_FAIL_POWER_WRITE_PERIOD == 0);

            match choice {
                0..=3 => {
                    let tcpc = Arc::clone(&h.tcpc);
                    let _ = h.run(async move { tcpc.handle_cc_status(None).await });
                }
                4..=5 => {
                    let _ = h.vbus_alert(None);
                }
                6 => {
                    if h.tcpc.typec_state().is_unattached() && !h.tcpc.is_busy() {
                        let _ = h.sync(None);
                    } else {
                        let tcpc = Arc::clone(&h.tcpc);
                        let _ = h.run(async move { tcpc.handle_cc_status(None).await });
                    }
                }
                7 => {
                    drain_timers(&mut h);
                    let _ = h.sync(None);
                }
                8 => {
                    let _ = h.set_enabled(next_u64() & 1 == 0, None);
                }
                9 => {
                    let port_type = match next_u64() % 3 {
                        0 => PortType::Sink,
                        1 => PortType::Drp(TryRole::None),
                        _ => PortType::Drp(TryRole::Sink),
                    };
                    let _ = h.set_port_type(port_type, None);
                }
                10 => {
                    let tcpc = Arc::clone(&h.tcpc);
                    let _ = h.run(async move { tcpc.handle_vbus_fault(None).await });
                }
                11 => {
                    let tcpc = Arc::clone(&h.tcpc);
                    let _ = h.run(async move { tcpc.handle_source_supply_lost(None).await });
                }
                12 => {
                    let tcpc = Arc::clone(&h.tcpc);
                    let _ = h.run(async move { tcpc.retry_source_attach(None).await });
                }
                _ => {
                    let _ = h.recover_from_reset(None);
                }
            }

            h.tcpc.assert_tcpci_invariants();
            let state = h.tcpc.typec_state();
            if h.tcpc.is_connected() {
                assert!(h.tcpc.attached_power_role().is_some());
                assert!(h.tcpc.orientation().is_some());
            } else {
                assert_eq!(h.tcpc.attached_power_role(), None);
                if state.is_unattached() || state == TypecState::Disabled {
                    assert_eq!(h.tcpc.orientation(), None);
                    assert_eq!(h.tcpc.accessory(), None);
                }
            }

            let check_power_invariants = |tcpc: &FakeTcpc| {
                let state = tcpc.typec_state();
                let sourcing = tcpc.is_vbus_source_enabled();
                if sourcing {
                    assert!(
                        matches!(state, TypecState::AttachedSrc | TypecState::Disabled),
                        "{state:?}"
                    );
                    assert!(!tcpc.is_vbus_discharge_armed());
                    assert!(!tcpc.cached_sink().is_enabled());
                }
                if state == TypecState::AttachedSrc {
                    assert!(sourcing);
                }
                if matches!(state, TypecState::AttachedSnk | TypecState::DebugAccessorySnk) {
                    assert_eq!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: true });
                    assert_ne!(
                        tcpc.cached_discharge(),
                        PowerPathState::Enabled { confirmed: true }
                    );
                }
                if state == TypecState::AttachedSrc {
                    assert_eq!(tcpc.cached_sink(), PowerPathState::Disabled);
                    assert!(!tcpc.is_vbus_discharge_armed());
                }
                if state == TypecState::Disabled {
                    assert_ne!(tcpc.cached_sink(), PowerPathState::Enabled { confirmed: true });
                }
            };
            if !h.tcpc.is_busy() {
                check_power_invariants(h.tcpc.as_ref());
            }

            if step % RANDOM_OVERLAP_WINDOW == RANDOM_OVERLAP_WINDOW - 1
                || step == RANDOM_STEPS_PER_CONFIG - 1
            {
                drain_timers(&mut h);
                assert!(!h.tcpc.is_busy());
                assert_eq!(h.tcpc.active_debounce_direction(), None);
                check_power_invariants(h.tcpc.as_ref());
            }
        }

        h.tcpc.hw().faults.attach = Fault::Ok;
        h.tcpc.hw().faults.role_write = Fault::Ok;
        h.tcpc.hw().faults.sink = Fault::Ok;
        h.tcpc.hw().faults.source_enable = Fault::Ok;
        h.tcpc.hw().faults.source_disable = Fault::Ok;
        h.tcpc.hw().faults.discharge = Fault::Ok;
        if h.tcpc.is_disabled() && h.tcpc.is_vbus_source_enabled() {
            h.set_enabled(false, None).unwrap();
        }
        assert_eq!(
            h.tcpc.is_vbus_source_enabled(),
            h.tcpc.typec_state() == TypecState::AttachedSrc
        );
        h.cancel_scope();
        drop(h);
    }
}
