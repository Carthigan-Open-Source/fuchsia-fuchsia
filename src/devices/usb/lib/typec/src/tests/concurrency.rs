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

/// Verifies that cancelling an active timer while an in-flight actor command cancels it clears
/// the deadline slot before the actor services the timer.
#[fuchsia::test]
fn test_cancelled_timer_is_discarded_by_actor() {
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    let scope = fasync::Scope::new();
    let open = CcStatus::default();
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let tcpc = FakeTcpc::new(&scope, src_cc1);

    let (debounce_gate, cc_hold, cc_started_rx) = {
        let mut setup_fut = pin!(async {
            let debounce_gate = tcpc.debounce_gate().lock().await;
            tcpc.handle_cc_status(None).await.unwrap();
            assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);

            tcpc.set_cc(open);
            let (cc_hold, cc_started_rx) = tcpc.cc_read_gate().arm().await;
            (debounce_gate, cc_hold, cc_started_rx)
        });
        let Poll::Ready(triple) = exec.run_until_stalled(&mut setup_fut) else {
            panic!("setup should arm cc_read synchronously");
        };
        triple
    };
    let mut abort_fut = pin!(tcpc.handle_cc_status(None));
    assert!(exec.run_until_stalled(&mut abort_fut).is_pending());
    let mut rx_fut = pin!(cc_started_rx);
    assert!(exec.run_until_stalled(&mut rx_fut).is_ready());
    // Release `debounce_gate` while `abort_fut` is already in flight on the actor.
    drop(debounce_gate);
    let _ = exec.run_until_stalled(&mut pin!(futures::future::pending::<()>()));
    assert!(tcpc.test_state().turn_busy);

    // Put `src_cc1` back on the wire before releasing `cc_hold`: `abort_fut` already sampled
    // `open` and clears the deadline slot, so the timer branch must not re-read `src_cc1` or
    // attach.
    tcpc.set_cc(src_cc1);
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut abort_fut), Poll::Ready(Ok(())));
    let mut wait_fut = pin!(tcpc.wait_for_debounce());
    assert_matches!(exec.run_until_stalled(&mut wait_fut), Poll::Ready(()));
    assert!(!tcpc.is_busy());
    assert!(!tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that active cable `Ra -> Open` transitions after enabling `VCONN` keep `Attached.SRC`
/// connected without a false disconnect debounce.
#[fuchsia::test]
async fn test_active_cable_ra_to_open_stays_attached_src() {
    let scope = fasync::Scope::new();
    let open = CcStatus::default();
    let src_with_ra = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRd);
    let src_after_vconn_enabled = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);

    let tcpc = FakeTcpc::new(&scope, open);
    tcpc.set_vsafe0v(true);

    let gate = tcpc.debounce_gate().lock().await;
    tcpc.set_cc(src_with_ra);
    tcpc.handle_cc_status(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    drop(gate);
    tcpc.wait_for_debounce().await;
    assert!(tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.orientation(), Some(fconnector::Orientation::Reverse));

    // When `EnableVconn = 1` disconnects the `CC1` (`Ra`) comparator (`CC1 = Open, CC2 = SrcRd`),
    // `shares_connected_cc_pin` keeps `Attached.SRC` connected without false disconnect debounce.
    tcpc.set_cc(src_after_vconn_enabled);
    tcpc.handle_cc_status(None).await.unwrap();
    assert!(tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);

    // Detaching returns to `Unattached.SNK`.
    tcpc.set_cc(open);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_connected());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
}

/// Verifies that state machine invariants hold across seeded randomized CC, `vSafe0V`, error,
/// disable/enable, port-type, VBUS fault, supply-loss, failed VBUS cut, and register-reset
/// sequences.
#[fuchsia::test(logging = false)]
async fn test_randomized_state_machine_invariants() {
    let scope = fasync::Scope::new();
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

    for cfg_idx in 0..RANDOM_CONFIG_COMBINATIONS {
        let config = FakeTcpc::default_config()
            .with_port_type(if cfg_idx & 2 != 0 {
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
            });
        let tcpc = FakeTcpc::new_with_config(&scope, config, CcStatus::LOOKING4CONNECTION);
        tcpc.hw().yield_in_callbacks = true;

        for step in 0..RANDOM_STEPS_PER_CONFIG {
            let choice = next_u64() % RANDOM_CHOICE_COUNT;
            let cc_choice = cc_samples[(next_u64() as usize) % cc_samples.len()];
            if next_u64() % RANDOM_CC_ERR_PERIOD == 0 {
                tcpc.hw().faults.cc_read = Fault::Always;
            } else {
                tcpc.set_cc(cc_choice);
            }
            match next_u64() % RANDOM_VBUS_CHOICE_COUNT {
                0 => {
                    tcpc.set_vsafe0v(true);
                    tcpc.set_vbus_present(true);
                }
                1 => tcpc.set_vsafe0v(false),
                2 => tcpc.set_vbus_present(false),
                3 => tcpc.hw().faults.vsafe0v = Fault::Always,
                _ => tcpc.hw().faults.vbus_present = Fault::Always,
            }
            tcpc.hw().faults.attach = Fault::always_if(next_u64() % RANDOM_FAIL_ATTACH_PERIOD == 0);
            tcpc.hw().faults.role_write =
                Fault::always_if(next_u64() % RANDOM_FAIL_ROLE_PERIOD == 0);
            tcpc.hw().faults.sink =
                Fault::always_if(next_u64() % RANDOM_FAIL_POWER_WRITE_PERIOD == 0);
            tcpc.hw().faults.source_enable =
                Fault::always_if(next_u64() % RANDOM_FAIL_POWER_WRITE_PERIOD == 0);
            tcpc.hw().faults.source_disable =
                Fault::always_if(next_u64() % RANDOM_FAIL_SOURCE_DISABLE_PERIOD == 0);
            tcpc.hw().faults.discharge =
                Fault::always_if(next_u64() % RANDOM_FAIL_POWER_WRITE_PERIOD == 0);

            match choice {
                0..=3 => {
                    let _ = tcpc.handle_cc_status(None).await;
                }
                4..=5 => {
                    let _ = tcpc.handle_vbus_change(None).await;
                }
                6 => {
                    if tcpc.typec_state().is_unattached() && !tcpc.is_busy() {
                        let _ = tcpc.sync_initial_state(None).await;
                    } else {
                        let _ = tcpc.handle_cc_status(None).await;
                    }
                }
                7 => {
                    tcpc.wait_for_debounce().await;
                    let _ = tcpc.sync_initial_state(None).await;
                }
                8 => {
                    let _ = tcpc.set_enabled(next_u64() & 1 == 0, None).await;
                }
                9 => {
                    let port_type = match next_u64() % 3 {
                        0 => PortType::Sink,
                        1 => PortType::Drp(TryRole::None),
                        _ => PortType::Drp(TryRole::Sink),
                    };
                    let _ = tcpc.set_port_type(port_type, None).await;
                }
                10 => {
                    let _ = tcpc.handle_vbus_fault(None).await;
                }
                11 => {
                    let _ = tcpc.handle_source_supply_lost(None).await;
                }
                12 => {
                    let _ = tcpc.retry_source_attach(None).await;
                }
                _ => {
                    let _ = tcpc.recover_from_reset(None).await;
                }
            }

            tcpc.assert_tcpci_invariants();
            let state = tcpc.typec_state();
            if tcpc.is_connected() {
                assert!(tcpc.attached_power_role().is_some());
                assert!(tcpc.orientation().is_some());
            } else {
                assert_eq!(tcpc.attached_power_role(), None);
                if state.is_unattached() || state == TypecState::Disabled {
                    assert_eq!(tcpc.orientation(), None);
                    assert_eq!(tcpc.accessory(), None);
                }
            }

            let check_power_invariants = || {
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
            if !tcpc.is_busy() {
                check_power_invariants();
            }

            if step % RANDOM_OVERLAP_WINDOW == RANDOM_OVERLAP_WINDOW - 1
                || step == RANDOM_STEPS_PER_CONFIG - 1
            {
                tcpc.wait_for_debounce().await;
                assert!(!tcpc.is_busy());
                assert_eq!(tcpc.active_debounce_direction(), None);
                check_power_invariants();
            }
        }

        tcpc.hw().faults.attach = Fault::Ok;
        tcpc.hw().faults.role_write = Fault::Ok;
        tcpc.hw().faults.sink = Fault::Ok;
        tcpc.hw().faults.source_enable = Fault::Ok;
        tcpc.hw().faults.source_disable = Fault::Ok;
        tcpc.hw().faults.discharge = Fault::Ok;
        if tcpc.is_disabled() && tcpc.is_vbus_source_enabled() {
            tcpc.set_enabled(false, None).await.unwrap();
        }
        assert_eq!(tcpc.is_vbus_source_enabled(), tcpc.typec_state() == TypecState::AttachedSrc);
    }
}
