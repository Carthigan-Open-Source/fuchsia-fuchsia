// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

/// Verifies that `status().busy` becomes `true` as soon as a turn is enqueued, stays `true`
/// while turns or `EnableHold` are active, clears before waking callers, and that dropping a
/// returned command future does not cancel already-enqueued work.
#[fuchsia::test]
fn test_busy_cleared_before_wake_and_dropped_command_runs() {
    const TEST_ENABLE_HOLD: zx::BootDuration = zx::BootDuration::from_millis(100);

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Sink)
        .with_error_recovery(TEST_ENABLE_HOLD);
    let tcpc = FakeTcpc::new_with_config(&scope, config, OPEN);
    assert!(!tcpc.is_busy());

    // Dropped policy command future still runs on the actor.
    let dropped_cmd = tcpc.set_port_type(PortType::Drp(TryRole::None), None);
    assert!(tcpc.is_busy());
    drop(dropped_cmd);
    assert_matches!(exec.run_until_stalled(&mut pin!(tcpc.wait_for_debounce())), Poll::Ready(()));
    assert_eq!(tcpc.role_control(), Some(RoleControl::DRP_RD));
    assert!(!tcpc.is_busy());

    // Re-enabling after advancing past `error_recovery` completes immediately with `busy == false`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(tcpc.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(TEST_ENABLE_HOLD.into_nanos()),
    );
    let mut immediate_enable = pin!(tcpc.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut immediate_enable), Poll::Ready(Ok(())));
    assert!(!tcpc.is_busy());

    // Re-enabling immediately after disable hits `EnableHold`, then wakes with `busy == false`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(tcpc.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut held_enable = pin!(tcpc.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut held_enable), Poll::Pending);
    assert!(tcpc.is_busy());

    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(TEST_ENABLE_HOLD.into_nanos()),
    );
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut held_enable), Poll::Ready(Ok(())));
    assert!(!tcpc.is_busy());
}

/// Verifies that an in-flight `set_enabled(true)` across `EnableHold` keeps the actor alive even
/// if all `PortHandle` clones are dropped, and retires cleanly once the hold completes.
#[fuchsia::test]
fn test_set_enabled_keeps_actor_alive_across_enable_hold_after_last_handle_drop() {
    const TEST_ENABLE_HOLD: zx::BootDuration = zx::BootDuration::from_millis(100);

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Sink)
        .with_error_recovery(TEST_ENABLE_HOLD);
    let hw = FakeTcpcHw::new(&config, OPEN);
    let handle = spawn_port(&scope.to_handle(), config, FakeTcpcDriver(hw));
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );

    let mut held_enable = pin!(handle.set_enabled(true, None));
    drop(handle);

    assert_matches!(exec.run_until_stalled(&mut held_enable), Poll::Pending);
    let mut done = pin!(scope.on_no_tasks());
    assert_matches!(exec.run_until_stalled(&mut done), Poll::Pending);

    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(TEST_ENABLE_HOLD.into_nanos()),
    );
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut held_enable), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut done), Poll::Ready(()));
}

/// Verifies that dropping the final `PortHandle` drains queued work without waiting for future
/// timers, canceling the scope mid-turn rolls back uncommitted state and wakes
/// `wait_for_debounce`, and requests on a closed actor drop `wake_lease` synchronously and return
/// `Error::ActorClosed`.
#[fuchsia::test(logging = false)]
fn test_drop_drains_and_scope_cancel_rolls_back_and_drops_lease_synchronously() {
    const TEST_LONG_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_seconds(10);

    // Part 1: dropping final handle drains queued requests without waiting for a 10 s timer.
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_cc_debounce(TEST_LONG_DEBOUNCE);
    let hw = FakeTcpcHw::new(&config, OPEN);
    let handle = spawn_port(&scope.to_handle(), config, FakeTcpcDriver(Arc::clone(&hw)));
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.sync_initial_state(None))),
        Poll::Ready(Ok(()))
    );

    // Arm 10 s `tCCDebounce` timer.
    hw.hw().raw_cc = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.handle_cc_status(None))),
        Poll::Ready(Ok(()))
    );

    assert_eq!(handle.status().state, TypecState::AttachWaitSrc);
    assert!(handle.status().busy);
    assert_eq!(handle.status().active_debounce_direction, Some(DebounceDirection::Attach));
    let mut drain_cmd = pin!(handle.refresh_role_control());
    drop(handle);

    assert_matches!(exec.run_until_stalled(&mut drain_cmd), Poll::Ready(Ok(())));
    assert!(!hw.hw().vbus.local_sourced);
    let mut done = pin!(scope.on_no_tasks());
    assert_matches!(exec.run_until_stalled(&mut done), Poll::Ready(()));

    // Part 2: scope cancellation mid-attach callback rolls back uncommitted state, sets
    // `turn_aborted`, wakes waiters, and drops leases synchronously.
    let cancel_scope = fasync::Scope::new();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let canceled = FakeTcpc::new(&cancel_scope, snk_cc1);
    let (_attach_hold, mut attach_started) = arm_gate_now(&mut exec, canceled.attach_gate());

    let mut sync_fut = pin!(canceled.sync_initial_state(None));
    assert!(exec.run_until_stalled(&mut sync_fut).is_pending());
    assert_matches!(attach_started.try_recv(), Ok(Some(())));
    assert_eq!(canceled.typec_state(), TypecState::AttachedSnk);
    let queued_cmd = canceled.set_port_type(PortType::Drp(TryRole::None), None);
    let mut wait_idle = pin!(canceled.wait_for_debounce());
    assert!(exec.run_until_stalled(&mut wait_idle).is_pending());
    assert!(canceled.is_busy());

    let mut cancelled = pin!(cancel_scope.cancel());
    assert_matches!(exec.run_until_stalled(&mut cancelled), Poll::Ready(()));
    assert!(!canceled.is_busy());
    assert!(canceled.status().turn_aborted);
    assert_eq!(canceled.typec_state(), TypecState::UnattachedSnk);
    assert_matches!(exec.run_until_stalled(&mut sync_fut), Poll::Ready(Err(Error::ActorClosed)));
    assert_matches!(exec.run_until_stalled(&mut wait_idle), Poll::Ready(()));
    assert_matches!(
        exec.run_until_stalled(&mut pin!(queued_cmd)),
        Poll::Ready(Err(Error::ActorClosed))
    );

    // Closed actor drops `wake_lease` synchronously (before awaiting) and returns `ActorClosed`.
    let (lease, peer) = zx::EventPair::create();
    let closed_cmd = canceled.set_port_type(PortType::Drp(TryRole::None), Some(lease));
    assert_eq!(
        peer.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
            .to_result(),
        Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
    );
    assert_matches!(
        exec.run_until_stalled(&mut pin!(closed_cmd)),
        Poll::Ready(Err(Error::ActorClosed))
    );
}

/// Verifies that queued policy commands execute sequentially in FIFO order and release their wake
/// leases once each command completes.
#[fuchsia::test]
fn test_fifo_policy_commands_and_wake_lease_release() {
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    let scope = fasync::Scope::new();
    let tcpc = FakeTcpc::new(&scope, OPEN);

    let (cc_hold, mut cc_started) = arm_gate_now(&mut exec, tcpc.cc_read_gate());
    let mut in_flight = pin!(tcpc.handle_cc_status(None));
    assert!(exec.run_until_stalled(&mut in_flight).is_pending());
    assert_matches!(cc_started.try_recv(), Ok(Some(())));

    let (lease1, peer1) = zx::EventPair::create();
    let (lease2, peer2) = zx::EventPair::create();
    let (lease3, peer3) = zx::EventPair::create();
    let mut cmd1 = pin!(tcpc.set_port_type(PortType::Drp(TryRole::Sink), Some(lease1)));
    let mut cmd2 = pin!(tcpc.set_port_type(PortType::Sink, Some(lease2)));
    let mut cmd3 = pin!(tcpc.set_port_type(PortType::Drp(TryRole::None), Some(lease3)));

    for peer in [&peer1, &peer2, &peer3] {
        assert!(!is_lease_closed(peer));
    }

    tcpc.clear_role_writes();
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut in_flight), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut cmd1), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut cmd2), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut cmd3), Poll::Ready(Ok(())));

    assert_eq!(
        tcpc.role_writes(),
        vec![RoleControl::DRP_RD, RoleControl::STATIC_RD, RoleControl::DRP_RD]
    );
    assert_eq!(tcpc.status().port_type, PortType::Drp(TryRole::None));
    for peer in [&peer1, &peer2, &peer3] {
        assert!(is_lease_closed(peer));
    }
}

/// Verifies that multi-waiter `set_enabled(true)` callers resolve together across `EnableHold`
/// expiry and inline command-path completion (both success and error), and cancel cleanly on
/// `set_enabled(false)` or scope cancellation.
#[fuchsia::test(logging = false)]
fn test_enable_hold_multi_waiter_and_cancel() {
    const TEST_ENABLE_HOLD: zx::BootDuration = zx::BootDuration::from_millis(100);

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Sink)
        .with_error_recovery(TEST_ENABLE_HOLD);
    let tcpc = FakeTcpc::new_with_config(&scope, config, OPEN);
    let delta = fasync::MonotonicDuration::from_nanos(TEST_ENABLE_HOLD.into_nanos());

    // 1. Two concurrent `set_enabled(true)` callers during `EnableHold` both wake with `Ok(())`
    // and trigger `on_port_enabling` once.
    let events_before = tcpc.events().len();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(tcpc.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait1 = pin!(tcpc.set_enabled(true, None));
    let mut wait2 = pin!(tcpc.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait1), Poll::Pending);
    assert_matches!(exec.run_until_stalled(&mut wait2), Poll::Pending);

    exec.set_fake_time(exec.now() + delta);
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut wait1), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut wait2), Poll::Ready(Ok(())));
    assert!(!tcpc.is_busy());
    assert_eq!(
        tcpc.events()[events_before..]
            .iter()
            .filter(|e| matches!(e, CallbackEvent::PortEnabling { .. }))
            .count(),
        1
    );

    // 2. Two concurrent `set_enabled(true)` callers both receive `Err(Error::Driver(..))` when
    // restoring `ROLE_CONTROL` fails on hold expiry.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(tcpc.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut err_wait1 = pin!(tcpc.set_enabled(true, None));
    let mut err_wait2 = pin!(tcpc.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut err_wait1), Poll::Pending);
    assert_matches!(exec.run_until_stalled(&mut err_wait2), Poll::Pending);

    tcpc.hw().faults.role_write = Fault::Always;
    exec.set_fake_time(exec.now() + delta);
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut err_wait1), Poll::Ready(Err(Error::Driver(_))));
    assert_matches!(exec.run_until_stalled(&mut err_wait2), Poll::Ready(Err(Error::Driver(_))));
    assert!(!tcpc.is_busy());
    tcpc.hw().faults.role_write = Fault::Ok;

    // 3. `set_enabled(false)` cancels a pending `set_enabled(true)` hold with `EnableCancelled`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(tcpc.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut cancelled_wait = pin!(tcpc.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut cancelled_wait), Poll::Pending);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(tcpc.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(
        exec.run_until_stalled(&mut cancelled_wait),
        Poll::Ready(Err(Error::EnableCancelled))
    );

    // 4. Command-path resolution: a queued second `set_enabled(true)` enqueued before the hold
    // deadline and executed after it finishes inline and wakes both waiters (Ok and Err paths).
    for fail_write in [false, true] {
        tcpc.hw().faults.role_write = Fault::Ok;
        assert_matches!(
            exec.run_until_stalled(&mut pin!(tcpc.set_enabled(false, None))),
            Poll::Ready(Ok(()))
        );
        let mut cmd_wait1 = pin!(tcpc.set_enabled(true, None));
        assert_matches!(exec.run_until_stalled(&mut cmd_wait1), Poll::Pending);

        tcpc.set_vsafe0v(false);
        assert_matches!(
            exec.run_until_stalled(&mut pin!(tcpc.test_mutate(|s| {
                s.runner.hw.vbus_discharge = PowerPathState::Enabled { confirmed: true };
            }))),
            Poll::Ready(())
        );
        let (vsafe0v_hold, mut vsafe0v_started) = arm_gate_now(&mut exec, tcpc.vsafe0v_read_gate());
        let mut stall_cmd = pin!(tcpc.handle_vbus_change(None));
        assert!(exec.run_until_stalled(&mut stall_cmd).is_pending());
        assert_matches!(vsafe0v_started.try_recv(), Ok(Some(())));

        let mut cmd_wait2 = pin!(tcpc.set_enabled(true, None));
        if fail_write {
            tcpc.hw().faults.role_write = Fault::Always;
        }
        exec.set_fake_time(exec.now() + delta);
        drop(vsafe0v_hold);
        assert_matches!(exec.run_until_stalled(&mut stall_cmd), Poll::Ready(Ok(())));
        if fail_write {
            assert_matches!(
                exec.run_until_stalled(&mut cmd_wait1),
                Poll::Ready(Err(Error::Driver(_)))
            );
            assert_matches!(
                exec.run_until_stalled(&mut cmd_wait2),
                Poll::Ready(Err(Error::Driver(_)))
            );
        } else {
            assert_matches!(exec.run_until_stalled(&mut cmd_wait1), Poll::Ready(Ok(())));
            assert_matches!(exec.run_until_stalled(&mut cmd_wait2), Poll::Ready(Ok(())));
        }
        assert!(!tcpc.is_busy());
    }
    tcpc.hw().faults.role_write = Fault::Ok;

    // 5. Canceling the actor scope during `EnableHold` wakes the waiter with `ActorClosed`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(tcpc.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut scope_wait = pin!(tcpc.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut scope_wait), Poll::Pending);
    assert!(tcpc.status().busy);
    assert_matches!(exec.run_until_stalled(&mut pin!(scope.cancel())), Poll::Ready(()));
    assert_matches!(exec.run_until_stalled(&mut scope_wait), Poll::Ready(Err(Error::ActorClosed)));
}

/// Verifies that a timer whose deadline elapses before a later policy command is enqueued runs on
/// the actor before that later command.
#[fuchsia::test]
fn test_timer_due_before_later_command_runs_first() {
    const TEST_CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    const PAST_DEADLINE: zx::BootDuration = zx::BootDuration::from_millis(150);

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_cc_debounce(TEST_CC_DEBOUNCE);
    let tcpc = FakeTcpc::new_with_config(&scope, config, OPEN);

    tcpc.set_cc(CcStatus::new(CcPinState::SrcRd, CcPinState::Open));
    assert_matches!(
        exec.run_until_stalled(&mut pin!(tcpc.handle_cc_status(None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);

    let (cc_hold, mut cc_started) = arm_gate_now(&mut exec, tcpc.cc_read_gate());
    let mut cmd_a = pin!(tcpc.handle_cc_status(None));
    assert!(exec.run_until_stalled(&mut cmd_a).is_pending());
    assert_matches!(cc_started.try_recv(), Ok(Some(())));

    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(PAST_DEADLINE.into_nanos()),
    );

    let mut cmd_b = pin!(tcpc.set_port_type(PortType::Sink, None));
    drop(cc_hold);

    assert_matches!(exec.run_until_stalled(&mut cmd_a), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut cmd_b), Poll::Ready(Ok(())));

    let events = tcpc.events();
    let attached = events
        .iter()
        .position(|e| matches!(e, CallbackEvent::Attached { role: PowerRole::Source, .. }))
        .expect("tCCDebounce attach should fire before SetPortType(Sink)");
    let detached = events
        .iter()
        .position(|e| matches!(e, CallbackEvent::Detached { .. }))
        .expect("SetPortType(Sink) should tear down Attached.SRC");
    assert!(attached < detached, "expected Attached before Detached: {events:?}");
    assert_eq!(tcpc.port_type(), PortType::Sink);
}
