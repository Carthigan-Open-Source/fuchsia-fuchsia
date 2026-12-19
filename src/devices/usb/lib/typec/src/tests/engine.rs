// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use futures::{FutureExt as _, StreamExt as _};

fn advance_to_next_timer(
    exec: &mut fasync::TestExecutor,
    port: &mut TypecPort,
    delta: zx::BootDuration,
) -> crate::PendingTimer {
    let mut fut = pin!(port.wait_next_timer());
    assert_matches!(exec.run_until_stalled(&mut fut), Poll::Pending);
    let new_time = exec.now() + fasync::MonotonicDuration::from_nanos(delta.into_nanos());
    exec.set_fake_time(new_time);
    assert!(exec.wake_expired_timers());
    match exec.run_until_stalled(&mut fut) {
        Poll::Ready(timer) => timer,
        Poll::Pending => panic!("expected PendingTimer after advancing fake time"),
    }
}

/// Verifies that a direct [`TypecPort`] caller can borrow a non-`'static` driver, drive timers
/// via [`TypecPort::wait_next_timer`] / [`TypecPort::next_due_timer`] and [`TypecPort::run_timer`],
/// and safely run a stale [`PendingTimer`] as a no-op after an intervening CC change supersedes it.
#[fuchsia::test]
fn test_typec_port_direct_loop_drives_timers_and_discards_stale_timer() {
    struct BorrowedDriver<'a> {
        cc: CcStatus,
        events: &'a Mutex<Vec<CallbackEvent>>,
        vbus_present: bool,
    }

    impl PortController for BorrowedDriver<'_> {
        async fn read_cc_status(&mut self) -> Result<CcStatus> {
            Ok(self.cc)
        }
        async fn is_vbus_safe0v(&mut self) -> Result<bool> {
            Ok(!self.vbus_present)
        }
        async fn is_vbus_present(&mut self) -> Result<bool> {
            Ok(self.vbus_present)
        }
        async fn write_role_control(&mut self, _role: RoleControl) -> Result<()> {
            Ok(())
        }
    }

    impl Typec for BorrowedDriver<'_> {
        async fn on_partner_attached(
            &mut self,
            partner: AttachInfo,
            lease: Option<&zx::EventPair>,
        ) -> Result<()> {
            self.events
                .lock()
                .push(CallbackEvent::Attached { role: partner.role, lease: lease.is_some() });
            Ok(())
        }
        async fn on_partner_detached(&mut self, lease: Option<&zx::EventPair>) {
            self.events.lock().push(CallbackEvent::Detached { lease: lease.is_some() });
        }
    }

    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

    let open = CcStatus::default();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_cc_debounce(CC_DEBOUNCE);
    let events = Mutex::new(Vec::new());
    let mut driver = BorrowedDriver { cc: open, events: &events, vbus_present: true };
    let mut port = TypecPort::new(config);

    // 1. Sync initial state, then arm `tCCDebounce` and wait for it to become ready.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.sync_initial_state(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(port.status().state, TypecState::UnattachedSnk);

    driver.cc = snk_cc1;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(port.status().state, TypecState::AttachWaitSnk);

    let later = fasync::BootInstant::from_nanos(
        fasync::BootInstant::now().into_nanos() + CC_DEBOUNCE.into_nanos(),
    );
    assert!(
        port.next_due_timer(later).is_none(),
        "next_due_timer must clamp callers passing a future timestamp to BootInstant::now()"
    );

    let stale_timer = advance_to_next_timer(&mut exec, &mut port, CC_DEBOUNCE);

    // 2. An intervening CC open supersedes `tCCDebounce` with `tPDDebounce`; running the
    //    previously captured `stale_timer` is a no-op.
    driver.cc = open;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(port.status().state, TypecState::AttachWaitSnk);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, stale_timer))),
        Poll::Ready(None)
    );
    assert_eq!(port.status().state, TypecState::AttachWaitSnk);
    assert!(events.lock().is_empty());

    // Fire the active zero-delay `tPDDebounce` timer via `next_due_timer` -> `UnattachedSrc`.
    let pd_timer = port.next_due_timer(fasync::BootInstant::now()).expect("expected tPDDebounce");
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, pd_timer))),
        Poll::Ready(None)
    );
    assert_eq!(port.status().state, TypecState::UnattachedSrc);
    assert!(events.lock().is_empty());

    // 3. Re-attach and let `tCCDebounce` complete to `Attached.SNK`.
    driver.cc = snk_cc1;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let attach_timer = advance_to_next_timer(&mut exec, &mut port, CC_DEBOUNCE);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, attach_timer))),
        Poll::Ready(None)
    );
    assert_eq!(port.status().state, TypecState::AttachedSnk);
    assert_eq!(
        *events.lock(),
        vec![CallbackEvent::Attached { role: PowerRole::Sink, lease: false }]
    );
}

/// Verifies that [`TypecPort::set_enabled`]`(true)` returns [`EnableStatus::Holding`] while
/// `tErrorRecovery` remains active, returns [`Some(TimerOutcome::EnableCompleted)`] when
/// `EnableHold` fires, cancels cleanly if `set_enabled(false)` runs mid-hold, and releases its
/// timer wake lease if [`TypecPort`] drops mid-hold.
#[fuchsia::test(logging = false)]
fn test_typec_port_direct_set_enabled_holding_and_timer_outcome() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(100);
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_error_recovery(ERROR_RECOVERY);
    let hw = FakeTcpcHw::new(&config, CcStatus::default());
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let mut port = TypecPort::new(config);

    // 1. Disable then re-enable: returns `Holding` and completes once `EnableHold` fires.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.sync_initial_state(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, false, None))),
        Poll::Ready(Ok(EnableStatus::Complete))
    );
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, true, None))),
        Poll::Ready(Ok(EnableStatus::Holding))
    );
    assert_eq!(port.status().state, TypecState::Disabled);
    assert!(port.status().busy);

    let timer = advance_to_next_timer(&mut exec, &mut port, ERROR_RECOVERY);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, timer))),
        Poll::Ready(Some(TimerOutcome::EnableCompleted(Ok(()))))
    );
    assert_eq!(port.status().state, TypecState::UnattachedSnk);
    assert!(!port.status().busy);

    // 2. Cancelling with `set_enabled(false)` mid-hold clears `EnableHold` cleanly and invalidates
    // any due hold timer token.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, false, None))),
        Poll::Ready(Ok(EnableStatus::Complete))
    );
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, true, None))),
        Poll::Ready(Ok(EnableStatus::Holding))
    );
    let stale_hold_token = advance_to_next_timer(&mut exec, &mut port, ERROR_RECOVERY);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, false, None))),
        Poll::Ready(Ok(EnableStatus::Complete))
    );
    assert_eq!(port.status().state, TypecState::Disabled);
    assert!(!port.status().busy);
    assert!(port.next_due_timer(fasync::BootInstant::now()).is_none());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, stale_hold_token))),
        Poll::Ready(None)
    );

    // 3. Re-enabling past an elapsed hold deadline finishes inline (`Complete`) and makes any
    // previously due hold timer token stale (`run_timer` returns `None`).
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, true, None))),
        Poll::Ready(Ok(EnableStatus::Complete))
    );
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, false, None))),
        Poll::Ready(Ok(EnableStatus::Complete))
    );
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, true, None))),
        Poll::Ready(Ok(EnableStatus::Holding))
    );
    let stale_timer = advance_to_next_timer(&mut exec, &mut port, ERROR_RECOVERY);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, true, None))),
        Poll::Ready(Ok(EnableStatus::Complete))
    );
    assert_eq!(port.status().state, TypecState::UnattachedSnk);
    assert!(!port.status().busy);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, stale_timer))),
        Poll::Ready(None)
    );

    // 4. Dropping [`TypecPort`] mid-hold releases any wake lease held on `EnableHold`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, false, None))),
        Poll::Ready(Ok(EnableStatus::Complete))
    );
    let (lease, lease_peer) = zx::EventPair::create();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, true, Some(&lease)))),
        Poll::Ready(Ok(EnableStatus::Holding))
    );
    drop(lease);
    assert!(!is_lease_closed(&lease_peer));
    drop(port);
    assert!(is_lease_closed(&lease_peer));
}

/// Verifies that a single-task `futures::select_biased!` loop driving [`TypecPort`] directly with
/// [`TypecPort::with_snapshot_observer`], [`TypecInspectSnapshot::record`], and clean
/// teardown snapshot rollback preserves armed timers when dropping `wait_next_timer` across
/// intervening commands and attaches through its IRQ and timer branches.
#[fuchsia::test]
fn test_typec_port_direct_select_biased_loop_with_snapshot_observer() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);

    enum LoopMsg {
        Irq(oneshot::Sender<()>),
        RefreshRole(oneshot::Sender<crate::Result<()>>),
        SetPortType(PortType, oneshot::Sender<crate::Result<()>>),
    }

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_cc_debounce(CC_DEBOUNCE);
    let hw = FakeTcpcHw::new(&config, CcStatus::default());
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let published = Arc::new(Mutex::new(TypecPort::new(config).inspect_snapshot()));
    let (attached_tx, mut attached_rx) = oneshot::channel::<()>();
    let attached_tx = Mutex::new(Some(attached_tx));
    let published_for_obs = Arc::clone(&published);
    let mut port = TypecPort::new(config).with_snapshot_observer(move |snap| {
        *published_for_obs.lock() = snap;
        if snap.status().state == TypecState::AttachedSnk
            && !snap.status().busy
            && let Some(tx) = attached_tx.lock().take()
        {
            let _ = tx.send(());
        }
    });

    let (init_done_tx, mut init_done_rx) = oneshot::channel::<()>();
    let (msg_tx, mut msg_rx) = futures::channel::mpsc::unbounded::<LoopMsg>();
    let mut loop_task = pin!(scope.spawn(async move {
        port.sync_initial_state(&mut driver, None).await.unwrap();
        let _ = init_done_tx.send(());
        loop {
            futures::select_biased! {
                msg = msg_rx.next() => match msg {
                    Some(LoopMsg::Irq(ack)) => {
                        port.handle_cc_status(&mut driver, None).await.unwrap();
                        let _ = ack.send(());
                    }
                    Some(LoopMsg::RefreshRole(reply)) => {
                        let _ = reply.send(port.refresh_role_control(&mut driver).await);
                    }
                    Some(LoopMsg::SetPortType(pt, reply)) => {
                        let _ = reply.send(port.set_port_type(&mut driver, pt, None).await);
                    }
                    None => break,
                },
                timer = port.wait_next_timer().fuse() => {
                    let _ = port.run_timer(&mut driver, timer).await;
                }
            }
        }
    }));

    // Wait for initial sync in `Unattached.SNK`, then enter `AttachWait.SNK` with an armed 100 ms
    // `tCCDebounce` timer and drop `wait_next_timer` across an intervening command.
    assert_matches!(exec.run_until_stalled(&mut init_done_rx), Poll::Ready(Ok(())));
    assert_eq!(published.lock().status().state, TypecState::UnattachedSnk);
    hw.hw().raw_cc = snk_cc1;
    let (ack_tx, mut ack_rx) = oneshot::channel();
    msg_tx.unbounded_send(LoopMsg::Irq(ack_tx)).unwrap();
    assert_matches!(exec.run_until_stalled(&mut ack_rx), Poll::Ready(Ok(())));
    assert_eq!(published.lock().status().state, TypecState::AttachWaitSnk);
    assert!(published.lock().status().busy);

    // Selecting `RefreshRole` drops the pending `wait_next_timer()` future mid-wait without
    // losing the armed `tCCDebounce` slot.
    let (refresh_tx, mut refresh_rx) = oneshot::channel();
    msg_tx.unbounded_send(LoopMsg::RefreshRole(refresh_tx)).unwrap();
    assert_matches!(exec.run_until_stalled(&mut refresh_rx), Poll::Ready(Ok(Ok(()))));
    assert_eq!(published.lock().status().state, TypecState::AttachWaitSnk);
    assert!(published.lock().status().busy);
    assert_matches!(exec.run_until_stalled(&mut attached_rx), Poll::Pending);

    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(CC_DEBOUNCE.into_nanos()),
    );
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut attached_rx), Poll::Ready(Ok(())));
    let snap = *published.lock();
    assert_eq!(snap.status().state, TypecState::AttachedSnk);
    let inspector = fuchsia_inspect::Inspector::default();
    snap.record(inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            diagnostics_assertions::assert_data_tree!(inspector, root: contains {
                is_connected: true,
                typec_state: "Attached.SNK",
            });
        })),
        Poll::Ready(())
    );

    // Send a deferred `SetPortType(Sink)` across the Sink session, then stop the loop.
    let (pt_tx, mut pt_rx) = oneshot::channel();
    msg_tx.unbounded_send(LoopMsg::SetPortType(PortType::Sink, pt_tx)).unwrap();
    assert_matches!(exec.run_until_stalled(&mut pt_rx), Poll::Ready(Ok(Ok(()))));
    assert_eq!(published.lock().status().port_type, PortType::Sink);

    drop(msg_tx);
    assert_matches!(exec.run_until_stalled(&mut loop_task), Poll::Ready(()));
    assert!(!published.lock().status().busy);
}

/// Verifies that dropping a mutating [`TypecPort`] turn future mid-`on_partner_attached(Source)`
/// rolls back the state machine immediately, exposes `turn_aborted` in status and Inspect, poisons
/// every other turn with zero side effects until [`TypecPort::recover_from_reset`], and cuts sourced
/// VBUS before clearing attached state and restoring `Unattached` terminations during recovery.
#[fuchsia::test(logging = false)]
fn test_dropped_direct_source_attach_turn_poisons_until_recover_from_reset() {
    let mut exec = fasync::TestExecutor::new();
    let config = FakeTcpc::default_config().with_port_type(PortType::Drp(TryRole::None));
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let hw = FakeTcpcHw::new(&config, src_cc1);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let published = Arc::new(Mutex::new((TypecPort::new(config).inspect_snapshot(), 0usize)));
    let published_obs = Arc::clone(&published);
    let mut port = TypecPort::new(config).with_snapshot_observer(move |snap| {
        let mut guard = published_obs.lock();
        guard.0 = snap;
        guard.1 += 1;
    });

    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.sync_initial_state(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let timer = port.next_due_timer(fasync::BootInstant::now()).expect("zero-delay tCCDebounce");
    let pre_abort_timer = timer;

    let (attach_gate, mut attach_started) = arm_gate_now(&mut exec, &hw.attach);
    {
        let mut attach_turn = pin!(port.run_timer(&mut driver, timer));
        assert_matches!(exec.run_until_stalled(&mut attach_turn), Poll::Pending);
        assert_matches!(attach_started.try_recv(), Ok(Some(())));
        assert!(hw.hw().vbus.local_sourced);
        assert!(published.lock().0.status().busy);
    }
    assert!(!published.lock().0.status().busy);
    assert!(!port.status().busy);
    assert!(published.lock().0.status().turn_aborted);
    assert!(port.status().turn_aborted);
    assert_eq!(port.status().state, TypecState::UnattachedSnk);
    assert!(hw.hw().vbus.local_sourced);
    let aborted_inspector = fuchsia_inspect::Inspector::default();
    port.record_typec_inspect(aborted_inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            diagnostics_assertions::assert_data_tree!(aborted_inspector, root: contains {
                turn_aborted: true,
                pending_timer: "none",
            });
        })),
        Poll::Ready(())
    );
    drop(attach_gate);

    // Subsequent turns (all 11 entry points, read-only calls, pre-abort `PendingTimer`, and timer
    // helpers) refuse to run with zero hardware writes or snapshot publishes until
    // `recover_from_reset` clears `turn_aborted`.
    let before_poison_writes = hw.hw_writes().len();
    let publishes_before = published.lock().1;
    macro_rules! assert_aborted {
        ($fut:expr) => {
            assert_matches!(
                exec.run_until_stalled(&mut pin!($fut)),
                Poll::Ready(Err(crate::Error::TurnAborted))
            );
        };
    }
    assert_aborted!(port.sync_initial_state(&mut driver, None));
    assert_aborted!(port.handle_cc_status(&mut driver, None));
    assert_aborted!(port.handle_vbus_change(&mut driver, None));
    assert_aborted!(port.set_enabled(&mut driver, false, None));
    assert_aborted!(port.set_enabled(&mut driver, true, None));
    assert_aborted!(port.set_port_type(&mut driver, PortType::Sink, None));
    assert_aborted!(port.handle_vbus_fault(&mut driver, None));
    assert_aborted!(port.handle_vconn_fault(&mut driver, None));
    assert_aborted!(port.handle_source_supply_lost(&mut driver, None));
    assert_aborted!(port.retry_source_attach(&mut driver, None));
    assert_aborted!(port.refresh_role_control(&mut driver));
    assert_aborted!(port.sample_attachable_role(&mut driver));
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, pre_abort_timer))),
        Poll::Ready(None)
    );
    assert!(port.next_due_timer(fasync::BootInstant::now()).is_none());
    assert_matches!(exec.run_until_stalled(&mut pin!(port.wait_next_timer())), Poll::Pending);
    assert_eq!(hw.hw_writes().len(), before_poison_writes);
    assert_eq!(published.lock().1, publishes_before);
    assert!(hw.hw().vbus.local_sourced);

    hw.hw().raw_cc = CcStatus::default();
    let before_recovery = hw.hw_writes().len();
    let events_before_recovery = hw.events().len();
    assert!(
        !hw.events().iter().any(|e| matches!(e, CallbackEvent::Detached { .. })),
        "on_partner_detached must not have run before recover_from_reset"
    );
    hw.hw().toggle_count = 0;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let recovery_writes = hw.hw_writes()[before_recovery..].to_vec();
    let recovery_events = hw.events()[events_before_recovery..].to_vec();
    assert_eq!(
        recovery_events.iter().filter(|e| matches!(e, CallbackEvent::Detached { .. })).count(),
        1
    );
    let detached =
        recovery_events.iter().position(|e| matches!(e, CallbackEvent::Detached { .. })).unwrap();
    let reset =
        recovery_events.iter().position(|e| matches!(e, CallbackEvent::PortReset { .. })).unwrap();
    assert!(detached < reset, "expected Detached before PortReset: {recovery_events:?}");
    assert!(!hw.hw().vbus.local_sourced);
    assert!(!port.status().vbus_source_enabled);
    assert!(!port.status().turn_aborted);
    let recovered_inspector = fuchsia_inspect::Inspector::default();
    port.record_typec_inspect(recovered_inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            diagnostics_assertions::assert_data_tree!(recovered_inspector, root: contains {
                turn_aborted: false,
                reset_recovery_count: 0u64,
            });
        })),
        Poll::Ready(())
    );
    assert_eq!(port.status().state, TypecState::UnattachedSnk);
    assert!(hw.hw().toggle_count >= 1);
    let source_off = recovery_writes.iter().position(|op| *op == HwWrite::Source(false)).unwrap();
    let clear_attached =
        recovery_writes.iter().position(|op| *op == HwWrite::ClearAttached).unwrap();
    let role_reset =
        recovery_writes.iter().position(|op| *op == HwWrite::Role(RoleControl::DRP_RD)).unwrap();
    assert!(source_off < clear_attached && clear_attached < role_reset, "{recovery_writes:?}");

    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
}

/// Verifies that dropping a mutating [`TypecPort`] turn mid-await immediately clears all armed
/// timers, releases their duplicated wake leases, and clears `busy`.
#[fuchsia::test(logging = false)]
fn test_dropped_turn_clears_armed_timers_and_releases_wake_leases() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let config = FakeTcpc::default_config().with_cc_debounce(CC_DEBOUNCE);
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let hw = FakeTcpcHw::new(&config, snk_cc1);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let mut port = TypecPort::new(config);

    let (lease, lease_peer) = zx::EventPair::create();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, Some(&lease)))),
        Poll::Ready(Ok(()))
    );
    drop(lease);
    assert_eq!(port.status().state, TypecState::AttachWaitSnk);
    assert!(port.status().busy);
    assert!(!is_lease_closed(&lease_peer));

    let (cc_gate, mut cc_started) = arm_gate_now(&mut exec, &hw.cc_read);
    {
        let mut cc_fut = pin!(port.handle_cc_status(&mut driver, None));
        assert_matches!(exec.run_until_stalled(&mut cc_fut), Poll::Pending);
        assert_matches!(cc_started.try_recv(), Ok(Some(())));
    }
    assert!(port.status().turn_aborted);
    assert!(!port.status().busy);
    assert!(is_lease_closed(&lease_peer), "aborted turn must drop frozen timer wake leases");
    let inspector = fuchsia_inspect::Inspector::default();
    port.record_typec_inspect(inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            diagnostics_assertions::assert_data_tree!(inspector, root: contains {
                turn_aborted: true,
                pending_timer: "none",
            });
        })),
        Poll::Ready(())
    );
    drop(cc_gate);

    hw.hw().raw_cc = CcStatus::default();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert!(!port.status().turn_aborted);
    assert!(!port.status().busy);
}

/// Verifies that aborting a mutating direct [`TypecPort`] turn while `Disabled` with an active
/// `EnableHold` clears `EnableHold`, clears attached state before rewriting `FORCE_OPEN` on
/// [`TypecPort::recover_from_reset`], keeps the port `Disabled`, and does not re-arm `EnableHold`.
#[fuchsia::test(logging = false)]
fn test_dropped_direct_turn_while_disabled_cancels_enable_hold_and_recovers() {
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(100);
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_error_recovery(ERROR_RECOVERY);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let hw = FakeTcpcHw::new(&config, src_cc1);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let mut port = TypecPort::new(config);

    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.sync_initial_state(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let attach_timer =
        port.next_due_timer(fasync::BootInstant::now()).expect("zero-delay tCCDebounce");
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, attach_timer))),
        Poll::Ready(None)
    );
    assert_eq!(port.status().state, TypecState::AttachedSrc);

    hw.hw().vbus.override_level = Some(VbusLevel::Gap);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, false, None))),
        Poll::Ready(Ok(EnableStatus::Complete))
    );
    assert!(port.status().is_disabled());
    assert!(port.status().vbus_discharge_armed);

    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.set_enabled(&mut driver, true, None))),
        Poll::Ready(Ok(EnableStatus::Holding))
    );
    assert!(port.status().is_disabled());
    assert!(port.status().busy);

    let (vsafe0v_hold, mut vsafe0v_started) = arm_gate_now(&mut exec, &hw.vsafe0v_read);
    hw.clear_hw_writes();
    {
        let mut vbus_fut = pin!(port.handle_vbus_change(&mut driver, None));
        assert_matches!(exec.run_until_stalled(&mut vbus_fut), Poll::Pending);
        assert_matches!(vsafe0v_started.try_recv(), Ok(Some(())));
    }
    assert!(port.status().turn_aborted);
    assert!(port.status().is_disabled());
    assert!(!port.status().busy);

    drop(vsafe0v_hold);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let writes = hw.hw_writes();
    let clear_attached = writes.iter().position(|op| *op == HwWrite::ClearAttached).unwrap();
    let force_open =
        writes.iter().position(|op| *op == HwWrite::Role(RoleControl::FORCE_OPEN)).unwrap();
    assert!(clear_attached < force_open, "{writes:?}");
    assert!(port.status().is_disabled());
    assert!(!port.status().turn_aborted);
    assert!(!port.status().busy);

    let new_time = exec.now() + fasync::MonotonicDuration::from_nanos(ERROR_RECOVERY.into_nanos());
    exec.set_fake_time(new_time);
    let _ = exec.wake_expired_timers();
    assert!(port.next_due_timer(fasync::BootInstant::now()).is_none());
    assert!(port.status().is_disabled());
}

/// Verifies that dropping a read-only turn (`sample_attachable_role`) mid-read clears `busy`
/// without poisoning the port or detaching a healthy attached session.
#[fuchsia::test]
fn test_dropped_read_only_turn_does_not_poison_attached_session() {
    let mut exec = fasync::TestExecutor::new();
    let config = FakeTcpc::default_config();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let hw = FakeTcpcHw::new(&config, snk_cc1);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let published = Arc::new(Mutex::new(TypecPort::new(config).inspect_snapshot()));
    let published_obs = Arc::clone(&published);
    let mut port = TypecPort::new(config).with_snapshot_observer(move |snap| {
        *published_obs.lock() = snap;
    });

    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.sync_initial_state(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(port.status().state, TypecState::AttachedSnk);
    let events_before = hw.events().len();

    let (cc_gate, mut cc_started) = arm_gate_now(&mut exec, &hw.cc_read);
    {
        let mut sample_fut = pin!(port.sample_attachable_role(&mut driver));
        assert_matches!(exec.run_until_stalled(&mut sample_fut), Poll::Pending);
        assert_matches!(cc_started.try_recv(), Ok(Some(())));
        assert!(published.lock().status().busy);
    }
    assert!(!published.lock().status().busy);
    assert!(!port.status().busy);
    assert_eq!(port.status().state, TypecState::AttachedSnk);
    drop(cc_gate);

    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(port.status().state, TypecState::AttachedSnk);
    assert!(
        !hw.events()[events_before..].iter().any(|e| matches!(e, CallbackEvent::Detached { .. }))
    );
}

fn attach_direct_source_port(
    exec: &mut fasync::TestExecutor,
) -> (TypecPort, Arc<FakeTcpcHw>, FakeTcpcDriver) {
    let config = FakeTcpc::default_config().with_port_type(PortType::Drp(TryRole::None));
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let hw = FakeTcpcHw::new(&config, src_cc1);
    hw.hw().vbus.residual_gap = false;
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let mut port = TypecPort::new(config);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.sync_initial_state(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let attach_timer =
        port.next_due_timer(fasync::BootInstant::now()).expect("zero-delay tCCDebounce");
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, attach_timer))),
        Poll::Ready(None)
    );
    assert_eq!(port.status().state, TypecState::AttachedSrc);
    (port, hw, driver)
}

/// Verifies that dropping a detach turn after leaving `Attached.*` (while awaiting VBUS discharge
/// readiness) latches the missed disconnect and delivers `on_partner_detached` strictly before
/// `on_port_reset` during `recover_from_reset`.
#[fuchsia::test(logging = false)]
fn test_dropped_detach_turn_delivers_on_partner_detached_on_recover_from_reset() {
    let mut exec = fasync::TestExecutor::new();
    let (mut port, hw, mut driver) = attach_direct_source_port(&mut exec);
    let events_before = hw.events().len();

    let (vsafe0v_hold, mut vsafe0v_started) = arm_gate_now(&mut exec, &hw.vsafe0v_read);
    hw.hw().raw_cc = CcStatus::default();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let disconnect_timer =
        port.next_due_timer(fasync::BootInstant::now()).expect("zero-delay tSRCDisconnect");
    {
        let mut detach_fut = pin!(port.run_timer(&mut driver, disconnect_timer));
        assert_matches!(exec.run_until_stalled(&mut detach_fut), Poll::Pending);
        assert_matches!(vsafe0v_started.try_recv(), Ok(Some(())));
    }
    assert!(port.status().turn_aborted);
    assert!(!port.status().is_connected());
    assert!(!hw.hw().vbus.local_sourced);
    assert!(
        !hw.events()[events_before..].iter().any(|e| matches!(e, CallbackEvent::Detached { .. })),
        "on_partner_detached had not run before abort"
    );

    drop(vsafe0v_hold);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert!(!port.status().turn_aborted);
    let all_events = hw.events();
    let events = &all_events[events_before..];
    assert_eq!(events.iter().filter(|e| matches!(e, CallbackEvent::Detached { .. })).count(), 1);
    let detached = events.iter().position(|e| matches!(e, CallbackEvent::Detached { .. })).unwrap();
    let reset = events.iter().position(|e| matches!(e, CallbackEvent::PortReset { .. })).unwrap();
    assert!(detached < reset, "expected Detached before PortReset: {events:?}");
}

/// Verifies that dropping `recover_from_reset` itself mid-`on_partner_detached` re-poisons
/// `turn_aborted` and still delivers `on_partner_detached` strictly before `on_port_reset` on
/// the subsequent `recover_from_reset`.
#[fuchsia::test(logging = false)]
fn test_dropped_recover_from_reset_repoisons_and_delivers_pending_detach() {
    let mut exec = fasync::TestExecutor::new();
    let (mut port, hw, mut driver) = attach_direct_source_port(&mut exec);
    let events_before = hw.events().len();

    let (vsafe0v_hold, mut vsafe0v_started) = arm_gate_now(&mut exec, &hw.vsafe0v_read);
    hw.hw().raw_cc = CcStatus::default();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let disconnect_timer =
        port.next_due_timer(fasync::BootInstant::now()).expect("zero-delay tSRCDisconnect");
    {
        let mut detach_fut = pin!(port.run_timer(&mut driver, disconnect_timer));
        assert_matches!(exec.run_until_stalled(&mut detach_fut), Poll::Pending);
        assert_matches!(vsafe0v_started.try_recv(), Ok(Some(())));
    }
    drop(vsafe0v_hold);

    let (detach_hold, mut detach_started) = arm_gate_now(&mut exec, &hw.detach);
    {
        let mut recover_fut = pin!(port.recover_from_reset(&mut driver, None));
        assert_matches!(exec.run_until_stalled(&mut recover_fut), Poll::Pending);
        assert_matches!(detach_started.try_recv(), Ok(Some(())));
    }
    assert!(port.status().turn_aborted);
    assert!(
        !hw.events()[events_before..].iter().any(|e| matches!(e, CallbackEvent::PortReset { .. })),
        "PortReset must not run before aborted recover_from_reset finishes"
    );

    drop(detach_hold);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert!(!port.status().turn_aborted);
    let all_events = hw.events();
    let events = &all_events[events_before..];
    assert_eq!(events.iter().filter(|e| matches!(e, CallbackEvent::Detached { .. })).count(), 1);
    let detached = events.iter().position(|e| matches!(e, CallbackEvent::Detached { .. })).unwrap();
    let reset = events.iter().position(|e| matches!(e, CallbackEvent::PortReset { .. })).unwrap();
    assert!(detached < reset, "expected Detached before PortReset: {events:?}");
}

/// Verifies that aborting a Source detach turn after stopping VBUS sourcing (before discharge is
/// armed) and even aborting the first `recover_from_reset` mid-`on_partner_detached` preserves
/// `pending_residual_bleed` and still arms VBUS discharge on the completing `recover_from_reset`.
#[fuchsia::test(logging = false)]
fn test_dropped_detach_and_recover_with_residual_vbus_arms_discharge() {
    let mut exec = fasync::TestExecutor::new();
    let (mut port, hw, mut driver) = attach_direct_source_port(&mut exec);
    hw.hw().vbus.residual_gap = true;

    let (vsafe0v_hold, mut vsafe0v_started) = arm_gate_now(&mut exec, &hw.vsafe0v_read);
    hw.hw().raw_cc = CcStatus::default();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let disconnect_timer =
        port.next_due_timer(fasync::BootInstant::now()).expect("zero-delay tSRCDisconnect");
    {
        let mut detach_fut = pin!(port.run_timer(&mut driver, disconnect_timer));
        assert_matches!(exec.run_until_stalled(&mut detach_fut), Poll::Pending);
        assert_matches!(vsafe0v_started.try_recv(), Ok(Some(())));
    }
    assert!(port.status().turn_aborted);
    assert!(!hw.hw().vbus.local_sourced);
    assert_ne!(hw.hw().hw_discharge, Some(true));
    drop(vsafe0v_hold);

    let (detach_hold, mut detach_started) = arm_gate_now(&mut exec, &hw.detach);
    {
        let mut recover_fut = pin!(port.recover_from_reset(&mut driver, None));
        assert_matches!(exec.run_until_stalled(&mut recover_fut), Poll::Pending);
        assert_matches!(detach_started.try_recv(), Ok(Some(())));
    }
    assert!(port.status().turn_aborted);
    assert_ne!(hw.hw().hw_discharge, Some(true));
    drop(detach_hold);

    hw.clear_hw_writes();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert!(!port.status().turn_aborted);
    assert!(port.status().vbus_discharge_armed);
    assert_eq!(hw.hw().hw_discharge, Some(true));
    assert!(hw.hw_writes().contains(&HwWrite::Discharge(true)));
}

/// Verifies that a transient VBUS-source cut failure retrying from `SourceState::Unknown` inside
/// an aborted `recover_from_reset` of a live Sink session does not latch `pending_residual_bleed`
/// or discharge live partner VBUS on the completing recovery.
#[fuchsia::test(logging = false)]
fn test_aborted_sink_recover_retry_cut_does_not_bleed_live_vbus() {
    let mut exec = fasync::TestExecutor::new();
    let config = FakeTcpc::default_config();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let hw = FakeTcpcHw::new(&config, snk_cc1);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let mut port = TypecPort::new(config);

    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.sync_initial_state(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(port.status().state, TypecState::AttachedSnk);

    hw.hw().faults.source_disable = Fault::Once;
    hw.clear_hw_writes();
    let (detach_hold, mut detach_started) = arm_gate_now(&mut exec, &hw.detach);
    {
        let mut recover_fut = pin!(port.recover_from_reset(&mut driver, None));
        assert_matches!(exec.run_until_stalled(&mut recover_fut), Poll::Pending);
        assert_matches!(detach_started.try_recv(), Ok(Some(())));
    }
    assert!(port.status().turn_aborted);
    assert!(matches!(hw.hw().faults.source_disable, Fault::Ok));
    assert!(hw.hw_writes().contains(&HwWrite::Source(false)), "{:?}", hw.hw_writes());
    drop(detach_hold);

    hw.clear_hw_writes();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert!(!port.status().turn_aborted);
    assert!(!port.status().vbus_discharge_armed);
    assert!(!hw.hw_writes().contains(&HwWrite::Discharge(true)), "{:?}", hw.hw_writes());
}

/// Verifies that dropping a mutating [`TypecPort`] turn mid-`on_partner_attached(Sink)` rolls back
/// the state machine while keeping the opened sink path active across enabled
/// [`TypecPort::recover_from_reset`], delivers `on_partner_detached` strictly before
/// `on_port_reset`, and does not increment `reset_recovery_count`.
#[fuchsia::test(logging = false)]
fn test_dropped_direct_sink_attach_turn_delivers_detach_and_keeps_sink_open_on_recover() {
    let mut exec = fasync::TestExecutor::new();
    let config = FakeTcpc::default_config();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let hw = FakeTcpcHw::new(&config, snk_cc1);
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let published = Arc::new(Mutex::new(TypecPort::new(config).inspect_snapshot()));
    let published_obs = Arc::clone(&published);
    let mut port = TypecPort::new(config).with_snapshot_observer(move |snap| {
        *published_obs.lock() = snap;
    });

    let (attach_gate, mut attach_started) = arm_gate_now(&mut exec, &hw.attach);
    {
        let mut attach_turn = pin!(port.sync_initial_state(&mut driver, None));
        assert_matches!(exec.run_until_stalled(&mut attach_turn), Poll::Pending);
        assert_matches!(attach_started.try_recv(), Ok(Some(())));
        assert_eq!(hw.hw().hw_sink, Some(true));
        assert_eq!(published.lock().status().state, TypecState::AttachedSnk);
        assert!(published.lock().status().busy);
    }
    assert!(!published.lock().status().busy);
    assert!(port.status().turn_aborted);
    assert_eq!(port.status().state, TypecState::UnattachedSnk);
    assert_eq!(hw.hw().hw_sink, Some(true));
    assert!(
        !hw.events().iter().any(|e| matches!(e, CallbackEvent::Detached { .. })),
        "on_partner_detached must not run synchronously on abort"
    );
    drop(attach_gate);

    let writes_before_recovery = hw.hw_writes().len();
    let events_before_recovery = hw.events().len();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    let recovery_writes = hw.hw_writes()[writes_before_recovery..].to_vec();
    assert!(
        !recovery_writes.contains(&HwWrite::Sink(false)),
        "enabled recovery must not close sink path on live VBUS: {recovery_writes:?}"
    );
    let clear_attached =
        recovery_writes.iter().position(|op| *op == HwWrite::ClearAttached).unwrap();
    let role_reset =
        recovery_writes.iter().position(|op| *op == HwWrite::Role(RoleControl::STATIC_RD)).unwrap();
    assert!(clear_attached < role_reset, "{recovery_writes:?}");

    let recovery_events = hw.events()[events_before_recovery..].to_vec();
    assert_eq!(
        recovery_events.iter().filter(|e| matches!(e, CallbackEvent::Detached { .. })).count(),
        1
    );
    let detached =
        recovery_events.iter().position(|e| matches!(e, CallbackEvent::Detached { .. })).unwrap();
    let reset =
        recovery_events.iter().position(|e| matches!(e, CallbackEvent::PortReset { .. })).unwrap();
    assert!(detached < reset, "expected Detached before PortReset: {recovery_events:?}");
    assert!(!port.status().turn_aborted);
    assert_eq!(port.status().state, TypecState::AttachWaitSnk);

    let inspector = fuchsia_inspect::Inspector::default();
    port.record_typec_inspect(inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            diagnostics_assertions::assert_data_tree!(inspector, root: contains {
                turn_aborted: false,
                reset_recovery_count: 0u64,
            });
        })),
        Poll::Ready(())
    );

    let attach_timer =
        port.next_due_timer(fasync::BootInstant::now()).expect("zero-delay tCCDebounce");
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, attach_timer))),
        Poll::Ready(None)
    );
    assert_eq!(port.status().state, TypecState::AttachedSnk);
    assert_eq!(hw.hw().hw_sink, Some(true));
}

/// Verifies that [`TypecPort::recover_from_reset`] on an aborted turn with
/// [`TypecConfig::with_reset_error_recovery`]`(true)` runs `clear_attached` strictly before
/// `FORCE_OPEN`, does not increment `reset_recovery_count`, and still exits `ErrorRecovery` via
/// its timer even if `clear_attached` fails during recovery.
#[fuchsia::test(logging = false)]
fn test_dropped_turn_with_reset_error_recovery_clears_attached_and_recovers() {
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(20);
    const ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(100);
    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_cc_debounce(CC_DEBOUNCE)
        .with_error_recovery(ERROR_RECOVERY)
        .with_reset_error_recovery(true);
    let hw = FakeTcpcHw::new(&config, CcStatus::default());
    let mut driver = FakeTcpcDriver(Arc::clone(&hw));
    let mut port = TypecPort::new(config);

    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.sync_initial_state(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    hw.hw().raw_cc = SNK_CC1;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.handle_cc_status(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(port.status().state, TypecState::AttachWaitSnk);

    // 1. Abort an attach turn, fail `clear_attached` on `recover_from_reset`, and verify the
    // `ErrorRecovery` timer still drives recovery back to `Unattached` -> `AttachWait.SNK`.
    let timer = advance_to_next_timer(&mut exec, &mut port, CC_DEBOUNCE);
    let (attach_gate, mut attach_started) = arm_gate_now(&mut exec, &hw.attach);
    {
        let mut attach_turn = pin!(port.run_timer(&mut driver, timer));
        assert_matches!(exec.run_until_stalled(&mut attach_turn), Poll::Pending);
        assert_matches!(attach_started.try_recv(), Ok(Some(())));
    }
    assert!(port.status().turn_aborted);
    drop(attach_gate);

    hw.hw().faults.clear_attached = Fault::Always;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Err(_))
    );
    assert!(!port.status().turn_aborted);
    assert_eq!(port.status().state, TypecState::ErrorRecovery);
    let inspector = fuchsia_inspect::Inspector::default();
    port.record_typec_inspect(inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            diagnostics_assertions::assert_data_tree!(inspector, root: contains {
                turn_aborted: false,
                reset_recovery_count: 0u64,
            });
        })),
        Poll::Ready(())
    );

    hw.hw().faults.clear_attached = Fault::Ok;
    let writes_before_exit = hw.hw_writes().len();
    let er_timer = advance_to_next_timer(&mut exec, &mut port, ERROR_RECOVERY);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.run_timer(&mut driver, er_timer))),
        Poll::Ready(None)
    );
    let exit_writes = hw.hw_writes()[writes_before_exit..].to_vec();
    let clear_pos = exit_writes.iter().position(|op| *op == HwWrite::ClearAttached).unwrap();
    let role_pos =
        exit_writes.iter().position(|op| *op == HwWrite::Role(RoleControl::DRP_RD)).unwrap();
    assert!(clear_pos < role_pos, "expected ClearAttached before DRP_RD: {exit_writes:?}");
    assert_eq!(port.status().state, TypecState::AttachWaitSnk);

    // 2. Abort a second attach turn with `clear_attached` succeeding and verify `ClearAttached`
    // runs strictly before `FORCE_OPEN` without incrementing `reset_recovery_count`.
    let timer = advance_to_next_timer(&mut exec, &mut port, CC_DEBOUNCE);
    let (attach_gate, mut attach_started) = arm_gate_now(&mut exec, &hw.attach);
    {
        let mut attach_turn = pin!(port.run_timer(&mut driver, timer));
        assert_matches!(exec.run_until_stalled(&mut attach_turn), Poll::Pending);
        assert_matches!(attach_started.try_recv(), Ok(Some(())));
    }
    assert!(port.status().turn_aborted);
    drop(attach_gate);

    let writes_before_recovery = hw.hw_writes().len();
    assert_matches!(
        exec.run_until_stalled(&mut pin!(port.recover_from_reset(&mut driver, None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(port.status().state, TypecState::ErrorRecovery);
    let recovery_writes = hw.hw_writes()[writes_before_recovery..].to_vec();
    let clear_pos = recovery_writes.iter().position(|op| *op == HwWrite::ClearAttached).unwrap();
    let role_pos = recovery_writes
        .iter()
        .position(|op| *op == HwWrite::Role(RoleControl::FORCE_OPEN))
        .unwrap();
    assert!(clear_pos < role_pos, "expected ClearAttached before FORCE_OPEN: {recovery_writes:?}");
    let inspector = fuchsia_inspect::Inspector::default();
    port.record_typec_inspect(inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            diagnostics_assertions::assert_data_tree!(inspector, root: contains {
                reset_recovery_count: 0u64,
            });
        })),
        Poll::Ready(())
    );
}
