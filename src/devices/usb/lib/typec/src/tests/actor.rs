// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

fn stall_via_cc_read<'a, C: 'static, E: Send + 'static>(
    exec: &mut fasync::TestExecutor,
    cc_gate: &'a Gate,
    handle: &'a PortHandle<C, E>,
) -> (AsyncMutexGuard<'a, ()>, Pin<Box<dyn std::future::Future<Output = crate::Result<()>> + 'a>>) {
    let (cc_hold, mut cc_started) = arm_gate_now(exec, cc_gate);
    let mut cmd = Box::pin(handle.handle_cc_status(None));
    assert!(exec.run_until_stalled(&mut cmd).is_pending());
    assert_matches!(cc_started.try_recv(), Ok(Some(())));
    (cc_hold, cmd)
}

fn stall_with_controller<'a, C: Send + 'static, E: Send + 'static, R: Send + 'static>(
    exec: &mut fasync::TestExecutor,
    handle: &'a PortHandle<C, E>,
    output: R,
) -> (oneshot::Sender<()>, Pin<Box<dyn std::future::Future<Output = crate::Result<R>> + 'a>>) {
    let (started_tx, mut started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut ctrl_fut = Box::pin(handle.with_controller(move |_| {
        Box::pin(async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
            output
        })
    }));
    assert!(exec.run_until_stalled(&mut ctrl_fut).is_pending());
    assert_matches!(started_rx.try_recv(), Ok(Some(())));
    (release_tx, ctrl_fut)
}

/// Verifies that `spawn_port`, `spawn_port_with`, `PortStatusReader`, and
/// `PortHandle::with_controller` drive the actor cleanly without a custom `IrqHandler`.
#[fuchsia::test]
async fn test_spawn_port_with_reader_and_with_controller() {
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config().with_port_type(PortType::Drp(TryRole::None));
    let hw = FakeTcpcHw::new(&config, SNK_CC1);
    let reader_slot = Arc::new(Mutex::new(None::<PortStatusReader>));
    let reader_cb = Arc::clone(&reader_slot);
    let plain = spawn_port(&scope.to_handle(), config, FakeTcpcDriver(Arc::clone(&hw)));
    plain.sync_initial_state(None).await.unwrap();
    assert_eq!(plain.status().state, TypecState::AttachedSnk);
    drop(plain);

    let unspawned_reader_slot = Arc::new(Mutex::new(None));
    let unspawned_reader_cb = Arc::clone(&unspawned_reader_slot);
    let setup = PortActorSetup::new(config, move |reader| {
        *unspawned_reader_cb.lock() = Some(reader);
        FakeTcpcDriver(Arc::clone(&hw))
    });
    let unspawned_reader = unspawned_reader_slot.lock().take().expect("reader passed on setup");
    assert_eq!(setup.status_reader().status().state, TypecState::UnattachedSnk);
    assert!(format!("{setup:?}").contains("PortActorSetup"));
    let pre_spawn_inspector = fuchsia_inspect::Inspector::default();
    unspawned_reader.record_typec_inspect(pre_spawn_inspector.root());
    assert_data_tree!(pre_spawn_inspector, root: contains {
        actor: contains {
            actor_running: false,
        },
    });
    drop(setup);

    let hw2 = FakeTcpcHw::new(&config, OPEN);
    let hw2_cb = Arc::clone(&hw2);
    let observed_states = Arc::new(Mutex::new(Vec::new()));
    let observed_states_cb = Arc::clone(&observed_states);
    hw2.on_partner_attached({
        let reader_slot = Arc::clone(&reader_slot);
        move || {
            let status =
                reader_slot.lock().as_ref().expect("reader initialized before attach").status();
            observed_states_cb.lock().push(status.state);
        }
    });
    let handle = spawn_port_with(&scope.to_handle(), config, move |reader| {
        *reader_cb.lock() = Some(reader);
        FakeTcpcDriver(hw2_cb)
    });
    let reader = reader_slot.lock().clone().expect("reader passed before actor spawn");
    assert_eq!(reader.status().state, TypecState::UnattachedSnk);
    handle.sync_initial_state(None).await.unwrap();
    hw2.hw().raw_cc = SNK_CC1;
    handle.handle_cc_status(None).await.unwrap();
    handle.wait_for_debounce().await;
    assert_eq!(reader.status().state, TypecState::AttachedSnk);
    assert_eq!(*observed_states.lock(), vec![TypecState::AttachedSnk]);

    let sink_state =
        handle.with_controller(|drv| Box::pin(async move { drv.0.hw().hw_sink })).await.unwrap();
    assert_eq!(sink_state, Some(true));

    drop(handle);
    scope.on_no_tasks().await;
}

/// Verifies that queued `service_irq` calls coalesce into one `handle_irq` turn holding all wake
/// leases, fan out cloned errors to all waiters, and yield fairly after one IRQ turn when other
/// commands, due timers, or `with_controller` requests are queued.
#[fuchsia::test(logging = false)]
fn test_irq_coalescing_and_starvation_fairness() {
    const TEST_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    #[derive(Debug, thiserror::Error)]
    #[error("test irq error ({tag})")]
    struct TestIrqErr {
        tag: &'static str,
        is_cloned: bool,
    }

    impl From<crate::Error> for TestIrqErr {
        fn from(err: crate::Error) -> Self {
            Self {
                tag: match err {
                    crate::Error::ActorClosed => "actor_closed",
                    _ => "other",
                },
                is_cloned: false,
            }
        }
    }

    struct CoalescingIrq {
        gate: Gate,
        log: Arc<Mutex<Vec<String>>>,
        fail_next: Arc<AtomicBool>,
    }

    impl IrqHandler<FakeTcpcDriver> for CoalescingIrq {
        type Error = TestIrqErr;

        fn clone_error(err: &Self::Error) -> Self::Error {
            Self::Error { tag: err.tag, is_cloned: true }
        }

        async fn handle_irq(
            &mut self,
            _controller: &mut FakeTcpcDriver,
            _port: &mut TypecPort,
            wake_lease: Option<&zx::EventPair>,
        ) -> std::result::Result<(), Self::Error> {
            self.log.lock().push(format!("irq(lease={})", wake_lease.is_some()));
            self.gate.pass().await;
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(Self::Error { tag: "boom", is_cloned: false });
            }
            Ok(())
        }
    }

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config =
        FakeTcpc::default_config().with_port_type(PortType::Sink).with_cc_debounce(TEST_DEBOUNCE);
    let hw = FakeTcpcHw::new(&config, OPEN);
    let irq_gate = Gate::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let fail_next = Arc::new(AtomicBool::new(false));
    let handle = PortActorSetup::new(config, |_| FakeTcpcDriver(Arc::clone(&hw))).spawn_with_irq(
        &scope.to_handle(),
        CoalescingIrq {
            gate: irq_gate.clone(),
            log: Arc::clone(&log),
            fail_next: Arc::clone(&fail_next),
        },
    );

    // 1. Stall `handle_cc_status`, queue two `service_irq(Some(lease))` requests, and verify they
    // coalesce into one turn keeping both wake leases alive until completion.
    let (cc_hold, mut stall_cmd) = stall_via_cc_read(&mut exec, &hw.cc_read, &handle);

    let (lease1, peer1) = zx::EventPair::create();
    let (lease2, peer2) = zx::EventPair::create();
    let (irq_hold, mut irq_started) = arm_gate_now(&mut exec, &irq_gate);
    let mut irq1 = pin!(handle.service_irq(Some(lease1)));
    let mut irq2 = pin!(handle.service_irq(Some(lease2)));
    assert!(exec.run_until_stalled(&mut irq1).is_pending());
    assert!(exec.run_until_stalled(&mut irq2).is_pending());

    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut stall_cmd), Poll::Ready(Ok(())));
    assert_matches!(irq_started.try_recv(), Ok(Some(())));
    assert!(!is_lease_closed(&peer1));
    assert!(!is_lease_closed(&peer2));

    drop(irq_hold);
    assert_matches!(exec.run_until_stalled(&mut irq1), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut irq2), Poll::Ready(Ok(())));
    assert!(is_lease_closed(&peer1));
    assert!(is_lease_closed(&peer2));
    assert_eq!(*log.lock(), vec!["irq(lease=true)"]);
    assert!(!handle.status().busy);
    log.lock().clear();

    // 1b. Mixed-lease coalescing: `service_irq(Some(lease))` followed by `service_irq(None)` keeps
    // `lease` alive for the coalesced turn and still passes `Some` to `handle_irq`.
    let (cc_hold, mut stall_cmd) = stall_via_cc_read(&mut exec, &hw.cc_read, &handle);

    let (mixed_lease, mixed_peer) = zx::EventPair::create();
    let (irq_hold, mut irq_started) = arm_gate_now(&mut exec, &irq_gate);
    let mut mixed_irq1 = pin!(handle.service_irq(Some(mixed_lease)));
    let mut mixed_irq2 = pin!(handle.service_irq(None));
    assert!(exec.run_until_stalled(&mut mixed_irq1).is_pending());
    assert!(exec.run_until_stalled(&mut mixed_irq2).is_pending());

    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut stall_cmd), Poll::Ready(Ok(())));
    assert_matches!(irq_started.try_recv(), Ok(Some(())));
    assert!(!is_lease_closed(&mixed_peer));

    drop(irq_hold);
    assert_matches!(exec.run_until_stalled(&mut mixed_irq1), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut mixed_irq2), Poll::Ready(Ok(())));
    assert!(is_lease_closed(&mixed_peer));
    assert_eq!(*log.lock(), vec!["irq(lease=true)"]);
    assert!(!handle.status().busy);
    log.lock().clear();

    // 2. Coalesced failure calls `clone_error` for earlier callers and moves the original to last.
    let (cc_hold, mut stall_cmd) = stall_via_cc_read(&mut exec, &hw.cc_read, &handle);
    fail_next.store(true, Ordering::SeqCst);
    let mut err_irq1 = pin!(handle.service_irq(None));
    let mut err_irq2 = pin!(handle.service_irq(None));
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut stall_cmd), Poll::Ready(Ok(())));
    assert_matches!(
        exec.run_until_stalled(&mut err_irq1),
        Poll::Ready(Err(TestIrqErr { tag: "boom", is_cloned: true }))
    );
    assert_matches!(
        exec.run_until_stalled(&mut err_irq2),
        Poll::Ready(Err(TestIrqErr { tag: "boom", is_cloned: false }))
    );
    assert_eq!(*log.lock(), vec!["irq(lease=false)"]);
    assert!(!handle.status().busy);
    log.lock().clear();

    // 3a. Anti-starvation fairness against queued command: after an IRQ turn runs, if another IRQ
    // and a command are ready together, one command executes before the second IRQ turn.
    let (irq_hold, mut irq_started) = arm_gate_now(&mut exec, &irq_gate);
    let mut irq_a = pin!(handle.service_irq(None));
    assert!(exec.run_until_stalled(&mut irq_a).is_pending());
    assert_matches!(irq_started.try_recv(), Ok(Some(())));

    let (cc_hold, mut cc_started) = arm_gate_now(&mut exec, &hw.cc_read);
    let mut cc_cmd = pin!(handle.handle_cc_status(None));
    assert!(exec.run_until_stalled(&mut cc_cmd).is_pending());
    drop(irq_hold);
    // Re-queue an IRQ before draining so the actor sees both `irqs` and `cmds` ready together.
    let mut irq_b = pin!(handle.service_irq(None));
    assert_matches!(exec.run_until_stalled(&mut irq_a), Poll::Ready(Ok(())));
    // `cc_cmd` runs first (stalled at `cc_hold`) while `irq_b` waits until `cc_cmd` finishes.
    assert_matches!(cc_started.try_recv(), Ok(Some(())));
    assert_eq!(*log.lock(), vec!["irq(lease=false)"]);
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut cc_cmd), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut irq_b), Poll::Ready(Ok(())));
    assert_eq!(*log.lock(), vec!["irq(lease=false)", "irq(lease=false)"]);
    log.lock().clear();

    // 3b. Anti-starvation fairness against a due debounce timer.
    hw.hw().raw_cc = SNK_CC1;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.handle_cc_status(None))),
        Poll::Ready(Ok(()))
    );
    let (irq_hold, mut irq_started) = arm_gate_now(&mut exec, &irq_gate);
    let mut irq_a = pin!(handle.service_irq(None));
    assert!(exec.run_until_stalled(&mut irq_a).is_pending());
    assert_matches!(irq_started.try_recv(), Ok(Some(())));

    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(TEST_DEBOUNCE.into_nanos()),
    );
    let (cc_hold, mut cc_started) = arm_gate_now(&mut exec, &hw.cc_read);
    drop(irq_hold);
    let mut irq_b = pin!(handle.service_irq(None));
    assert_matches!(exec.run_until_stalled(&mut irq_a), Poll::Ready(Ok(())));
    assert_matches!(cc_started.try_recv(), Ok(Some(())));
    assert_eq!(*log.lock(), vec!["irq(lease=false)"]);
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut irq_b), Poll::Ready(Ok(())));
    assert_eq!(*log.lock(), vec!["irq(lease=false)", "irq(lease=false)"]);
    assert_eq!(handle.status().state, TypecState::AttachedSnk);
    log.lock().clear();

    // 3c. Anti-starvation fairness against a queued `with_controller` task.
    let (irq_hold, mut irq_started) = arm_gate_now(&mut exec, &irq_gate);
    let mut irq_a = pin!(handle.service_irq(None));
    assert!(exec.run_until_stalled(&mut irq_a).is_pending());
    assert_matches!(irq_started.try_recv(), Ok(Some(())));

    let (ctrl_started_tx, mut ctrl_started_rx) = oneshot::channel();
    let (ctrl_release_tx, ctrl_release_rx) = oneshot::channel();
    let mut ctrl_fut = pin!(handle.with_controller(move |_| {
        Box::pin(async move {
            let _ = ctrl_started_tx.send(());
            let _ = ctrl_release_rx.await;
        })
    }));
    assert!(exec.run_until_stalled(&mut ctrl_fut).is_pending());
    drop(irq_hold);
    let mut irq_b = pin!(handle.service_irq(None));
    assert_matches!(exec.run_until_stalled(&mut irq_a), Poll::Ready(Ok(())));
    assert_matches!(ctrl_started_rx.try_recv(), Ok(Some(())));
    assert_eq!(*log.lock(), vec!["irq(lease=false)"]);
    ctrl_release_tx.send(()).unwrap();
    assert_matches!(exec.run_until_stalled(&mut ctrl_fut), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut irq_b), Poll::Ready(Ok(())));
    assert_eq!(*log.lock(), vec!["irq(lease=false)", "irq(lease=false)"]);
}

/// Verifies that the `actor` Inspect child tracks active turn start timestamp, queued message
/// count, peak turn duration, and slow-turn counter, and can record while a turn is active from
/// a non-executor thread.
#[fuchsia::test(logging = false)]
fn test_actor_turn_latency_inspect_and_slow_turn_count() {
    const TEST_TURN_START: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(10);
    const TEST_SLOW_TURN: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(60);
    let start_ns = TEST_TURN_START.into_nanos();
    let slow_ns = u64::try_from(TEST_SLOW_TURN.into_nanos()).unwrap();

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(start_ns));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config().with_port_type(PortType::Sink);
    let hw = FakeTcpcHw::new(&config, OPEN);
    let handle = spawn_port(&scope.to_handle(), config, FakeTcpcDriver(hw));

    let (release_tx, mut ctrl_fut) = stall_with_controller(&mut exec, &handle, ());
    assert!(handle.status().busy);

    let mut queued_cmd = pin!(handle.refresh_role_control());
    let delta = fasync::MonotonicDuration::from_nanos(TEST_SLOW_TURN.into_nanos());
    exec.set_fake_time(exec.now() + delta);

    let mid_inspector = fuchsia_inspect::Inspector::default();
    handle.record_typec_inspect(mid_inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            assert_data_tree!(mid_inspector, root: contains {
                actor: {
                    actor_running: true,
                    active_turn: "controller",
                    active_turn_started_ns: start_ns,
                    queued_messages: 1u64,
                    max_turn_duration_ns: 0u64,
                    slow_turn_count: 0u64,
                    irq_count: 0u64,
                },
            });
        })),
        Poll::Ready(())
    );

    // Inspect reads may happen on an arbitrary thread outside the `fuchsia-async` executor even
    // while a turn is active; verify `record_typec_inspect` touches no thread-local executor clock.
    let reader = handle.status_reader();
    let off_thread_inspector = std::thread::spawn(move || {
        let inspector = fuchsia_inspect::Inspector::default();
        reader.record_typec_inspect(inspector.root());
        inspector
    })
    .join()
    .expect("off-executor Inspect recording should not panic");
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            assert_data_tree!(off_thread_inspector, root: contains {
                actor: contains {
                    active_turn: "controller",
                    active_turn_started_ns: start_ns,
                },
            });
        })),
        Poll::Ready(())
    );

    release_tx.send(()).unwrap();
    assert_matches!(exec.run_until_stalled(&mut ctrl_fut), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut queued_cmd), Poll::Ready(Ok(())));
    assert!(!handle.status().busy);

    let done_inspector = fuchsia_inspect::Inspector::default();
    handle.record_typec_inspect(done_inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            assert_data_tree!(done_inspector, root: contains {
                actor: {
                    actor_running: true,
                    active_turn: "none",
                    queued_messages: 0u64,
                    max_turn_duration_ns: slow_ns,
                    slow_turn_count: 1u64,
                    irq_count: 0u64,
                },
            });
        })),
        Poll::Ready(())
    );
}

/// Verifies that `IrqHandler::clone_error` preserves structured error variants across coalesced
/// waiters and dropping all coalesced `service_irq` waiters before a failing turn finishes behaves
/// safely and leaves the actor healthy for subsequent IRQs.
#[fuchsia::test(logging = false)]
fn test_irq_dropped_waiters_and_clone_error_paths() {
    struct SourceStuckIrq(Arc<AtomicBool>);

    impl IrqHandler<FakeTcpcDriver> for SourceStuckIrq {
        type Error = Error;

        fn clone_error(err: &Self::Error) -> Self::Error {
            err.clone_error()
        }

        async fn handle_irq(
            &mut self,
            _controller: &mut FakeTcpcDriver,
            _port: &mut TypecPort,
            _wake_lease: Option<&zx::EventPair>,
        ) -> crate::Result<()> {
            if self.0.swap(false, Ordering::SeqCst) {
                return Err(Error::SourceStuck);
            }
            Ok(())
        }
    }

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config().with_port_type(PortType::Sink);
    let hw = FakeTcpcHw::new(&config, OPEN);
    let fail_next = Arc::new(AtomicBool::new(false));
    let handle = PortActorSetup::new(config, |_| FakeTcpcDriver(Arc::clone(&hw)))
        .spawn_with_irq(&scope.to_handle(), SourceStuckIrq(Arc::clone(&fail_next)));

    // 1. `clone_error` preserves structured `Error::SourceStuck` across two coalesced waiters.
    let (cc_hold, mut stall) = stall_via_cc_read(&mut exec, &hw.cc_read, &handle);
    fail_next.store(true, Ordering::SeqCst);
    let mut irq1 = pin!(handle.service_irq(None));
    let mut irq2 = pin!(handle.service_irq(None));
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut stall), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut irq1), Poll::Ready(Err(Error::SourceStuck)));
    assert_matches!(exec.run_until_stalled(&mut irq2), Poll::Ready(Err(Error::SourceStuck)));

    // 2. Coalesce two waiters behind a stalled turn and drop BOTH before releasing so all
    // sends fail (`!any_sent`), then verify the actor keeps running for the next IRQ.
    let (cc_hold, mut stall) = stall_via_cc_read(&mut exec, &hw.cc_read, &handle);
    fail_next.store(true, Ordering::SeqCst);
    {
        let _dropped1 = handle.service_irq(None);
        let _dropped2 = handle.service_irq(None);
    }
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut stall), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );

    // 3. Coalesce two waiters where only the second (`last`) drops before release, verifying
    // `any_sent == true` delivers the cloned error to the surviving first waiter cleanly.
    let (cc_hold, mut stall) = stall_via_cc_read(&mut exec, &hw.cc_read, &handle);
    fail_next.store(true, Ordering::SeqCst);
    let mut surviving1 = pin!(handle.service_irq(None));
    drop(handle.service_irq(None));
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut stall), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut surviving1), Poll::Ready(Err(Error::SourceStuck)));

    let inspector = fuchsia_inspect::Inspector::default();
    handle.record_typec_inspect(inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            assert_data_tree!(inspector, root: contains {
                actor: contains {
                    // 4 direct `service_irq` turns ran (3 coalesced pairs + 1 single).
                    irq_count: 4u64,
                },
            });
        })),
        Poll::Ready(())
    );
}

/// Verifies that dropping a failed-enqueue message payload (such as a `with_controller` closure
/// whose `Drop` calls `PortHandle::status()`) happens outside the shared mutex without
/// self-deadlocking.
#[fuchsia::test]
fn test_failed_enqueue_drop_does_not_deadlock_on_status() {
    struct DropChecksStatus<C>(PortHandle<C>);
    impl<C> Drop for DropChecksStatus<C> {
        fn drop(&mut self) {
            let _ = self.0.status();
        }
    }

    let mut exec = fasync::TestExecutor::new();
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config();
    let hw = FakeTcpcHw::new(&config, OPEN);
    let handle = spawn_port(&scope.to_handle(), config, FakeTcpcDriver(hw));

    assert_matches!(exec.run_until_stalled(&mut pin!(scope.cancel())), Poll::Ready(()));

    let guard = DropChecksStatus(handle.clone());
    let fut = handle.with_controller(move |_| {
        Box::pin(async move {
            let _keep = guard;
        })
    });
    assert_matches!(exec.run_until_stalled(&mut pin!(fut)), Poll::Ready(Err(Error::ActorClosed)));
}

/// Verifies that `service_irq` runs ahead of due timers, timers due on or before a queued
/// policy command's enqueue time run before that command, and `with_controller` runs last.
#[fuchsia::test]
fn test_service_irq_beats_due_timer_which_beats_command_and_with_controller() {
    const TEST_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    struct RecordingCcIrq {
        hw: Arc<FakeTcpcHw>,
        log: Arc<Mutex<Vec<(&'static str, Vec<HwWrite>)>>>,
    }

    impl IrqHandler<FakeTcpcDriver> for RecordingCcIrq {
        type Error = Error;

        fn clone_error(err: &Self::Error) -> Self::Error {
            err.clone_error()
        }

        async fn handle_irq(
            &mut self,
            controller: &mut FakeTcpcDriver,
            port: &mut TypecPort,
            wake_lease: Option<&zx::EventPair>,
        ) -> crate::Result<()> {
            self.log.lock().push(("irq", self.hw.hw_writes()));
            port.handle_cc_status(controller, wake_lease).await
        }
    }

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_cc_debounce(TEST_DEBOUNCE);
    let hw = FakeTcpcHw::new(&config, CcStatus::new(CcPinState::Open, CcPinState::Open));
    let log = Arc::new(Mutex::new(Vec::new()));
    let handle = PortActorSetup::new(config, |_| FakeTcpcDriver(Arc::clone(&hw))).spawn_with_irq(
        &scope.to_handle(),
        RecordingCcIrq { hw: Arc::clone(&hw), log: Arc::clone(&log) },
    );
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.sync_initial_state(None))),
        Poll::Ready(Ok(()))
    );

    // Arm `tCCDebounce` on a Source candidate.
    hw.hw().raw_cc = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.handle_cc_status(None))),
        Poll::Ready(Ok(()))
    );

    // Stall the actor on `with_controller`, advance fake time past `tCCDebounce` so the timer is
    // already due before `set_port_type` is enqueued, then queue `with_controller`,
    // `set_port_type`, and `service_irq` together.
    let (release_tx, mut stall) = stall_with_controller(&mut exec, &handle, ());

    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(TEST_DEBOUNCE.into_nanos()),
    );
    let hw_ctrl = Arc::clone(&hw);
    let log_ctrl = Arc::clone(&log);
    let mut ctrl_fut = pin!(handle.with_controller(move |_| {
        Box::pin(async move {
            log_ctrl.lock().push(("with_controller", hw_ctrl.hw_writes()));
        })
    }));
    let mut cmd_fut = pin!(handle.set_port_type(PortType::Sink, None));
    let mut irq_fut = pin!(handle.service_irq(None));
    hw.clear_hw_writes();

    release_tx.send(()).unwrap();
    assert_matches!(exec.run_until_stalled(&mut stall), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut irq_fut), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut cmd_fut), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut ctrl_fut), Poll::Ready(Ok(())));

    let recorded = log.lock();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0], ("irq", vec![]));
    assert_eq!(recorded[1].0, "with_controller");
    let writes = &recorded[1].1;
    let src_on = writes
        .iter()
        .position(|w| matches!(w, HwWrite::Source(true)))
        .expect("due tCCDebounce timer should enable VBUS source");
    let src_off = writes
        .iter()
        .position(|w| matches!(w, HwWrite::Source(false)))
        .expect("queued set_port_type(Sink) should disable VBUS source");
    assert!(
        src_on < src_off,
        "expected due timer Source(true) before cmd Source(false): {writes:?}"
    );
}

/// Verifies that `status().busy` becomes `true` as soon as a turn is enqueued, stays `true`
/// while turns or `EnableHold` are active, clears before waking callers, and that dropping a
/// returned command or `with_controller` future does not cancel already-enqueued work.
#[fuchsia::test]
fn test_busy_cleared_before_wake_and_dropped_future_runs() {
    const TEST_ENABLE_HOLD: zx::BootDuration = zx::BootDuration::from_millis(100);

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Sink)
        .with_error_recovery(TEST_ENABLE_HOLD);
    let tcpc = FakeTcpc::new_with_config(&scope, config, OPEN);
    assert!(!tcpc.is_busy());

    // Dropping the future still leaves enqueued work running on the actor.
    let ran = Arc::new(Mutex::new(false));
    let ran_cb = Arc::clone(&ran);
    let ctrl_fut = tcpc.with_controller(move |_| {
        Box::pin(async move {
            *ran_cb.lock() = true;
        })
    });
    assert!(tcpc.is_busy());
    drop(ctrl_fut);
    assert_matches!(exec.run_until_stalled(&mut pin!(tcpc.wait_for_debounce())), Poll::Ready(()));
    assert!(*ran.lock());
    assert!(!tcpc.is_busy());

    // `with_controller` reports `busy == true` while running and clears `busy` before waking.
    let (release_tx, mut ctrl_fut) = stall_with_controller(&mut exec, &tcpc, 42usize);
    assert!(tcpc.is_busy());
    release_tx.send(()).unwrap();
    assert_matches!(exec.run_until_stalled(&mut ctrl_fut), Poll::Ready(Ok(42)));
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
    let reader = handle.status_reader();
    drop(handle);

    assert_matches!(exec.run_until_stalled(&mut held_enable), Poll::Pending);
    assert!(reader.status().busy);

    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(TEST_ENABLE_HOLD.into_nanos()),
    );
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut held_enable), Poll::Ready(Ok(())));
    assert!(!reader.status().busy);

    let mut done = pin!(scope.on_no_tasks());
    assert_matches!(exec.run_until_stalled(&mut done), Poll::Ready(()));
}

/// Verifies that dropping the final `PortHandle` drains queued work without waiting for future
/// timers, canceling the scope mid-turn rolls back uncommitted state, clears `queued_messages`, and
/// wakes `wait_for_debounce`, and requests on a closed actor drop `wake_lease` synchronously and
/// return `Error::ActorClosed`.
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
    let driver_ran = Arc::new(Mutex::new(false));
    let driver_ran_cb = Arc::clone(&driver_ran);
    let mut driver_fut = pin!(handle.with_controller(move |_| {
        Box::pin(async move {
            *driver_ran_cb.lock() = true;
        })
    }));
    drop(handle);

    assert_matches!(exec.run_until_stalled(&mut drain_cmd), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut driver_fut), Poll::Ready(Ok(())));
    assert!(*driver_ran.lock());
    assert!(!hw.hw().vbus.local_sourced);
    let mut done = pin!(scope.on_no_tasks());
    assert_matches!(exec.run_until_stalled(&mut done), Poll::Ready(()));

    // Part 2: scope cancellation mid-attach callback rolls back uncommitted state, sets
    // `turn_aborted`, clears `queued_messages`, wakes waiters, and drops leases.
    let cancel_scope = fasync::Scope::new();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let canceled = FakeTcpc::new(&cancel_scope, snk_cc1);
    let reader = canceled.status_reader();
    let (_attach_hold, mut attach_started) = arm_gate_now(&mut exec, canceled.attach_gate());

    let mut sync_fut = pin!(canceled.sync_initial_state(None));
    assert!(exec.run_until_stalled(&mut sync_fut).is_pending());
    assert_matches!(attach_started.try_recv(), Ok(Some(())));
    assert_eq!(canceled.typec_state(), TypecState::AttachedSnk);
    // Queue another message alongside `wait_for_debounce` so cancellation exercises queue reset.
    let queued_cmd = canceled.set_port_type(PortType::Drp(TryRole::None), None);
    let mut wait_idle = pin!(canceled.wait_for_debounce());
    assert!(exec.run_until_stalled(&mut wait_idle).is_pending());
    assert!(reader.status().busy);

    let mut cancelled = pin!(cancel_scope.cancel());
    assert_matches!(exec.run_until_stalled(&mut cancelled), Poll::Ready(()));
    assert!(!reader.status().busy);
    assert!(reader.status().turn_aborted);
    assert_eq!(canceled.typec_state(), TypecState::UnattachedSnk);
    assert_matches!(exec.run_until_stalled(&mut sync_fut), Poll::Ready(Err(Error::ActorClosed)));
    let inspector = fuchsia_inspect::Inspector::default();
    reader.record_typec_inspect(inspector.root());
    assert_matches!(
        exec.run_until_stalled(&mut pin!(async {
            assert_data_tree!(inspector, root: contains {
                actor: contains {
                    actor_running: false,
                    active_turn: "none",
                    queued_messages: 0u64,
                },
            });
        })),
        Poll::Ready(())
    );
    assert_matches!(exec.run_until_stalled(&mut wait_idle), Poll::Ready(()));
    assert_matches!(
        exec.run_until_stalled(&mut pin!(queued_cmd)),
        Poll::Ready(Err(Error::ActorClosed))
    );

    // Closed actor drops `wake_lease` synchronously (before awaiting) and returns `ActorClosed`.
    let (lease, peer) = zx::EventPair::create();
    let closed_irq = canceled.service_irq(Some(lease));
    assert_eq!(
        peer.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
            .to_result(),
        Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
    );
    assert_matches!(
        exec.run_until_stalled(&mut pin!(closed_irq)),
        Poll::Ready(Err(Error::ActorClosed))
    );

    let (lease2, peer2) = zx::EventPair::create();
    let closed_cmd = canceled.set_port_type(PortType::Drp(TryRole::None), Some(lease2));
    assert_eq!(
        peer2
            .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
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

    let (cc_hold, mut in_flight) = stall_via_cc_read(&mut exec, tcpc.cc_read_gate(), &tcpc);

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

        let (release_tx, mut stall_cmd) = stall_with_controller(&mut exec, &tcpc, ());

        let mut cmd_wait2 = pin!(tcpc.set_enabled(true, None));
        if fail_write {
            tcpc.hw().faults.role_write = Fault::Always;
        }
        exec.set_fake_time(exec.now() + delta);
        release_tx.send(()).unwrap();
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
    let reader = tcpc.status_reader();
    let mut scope_wait = pin!(tcpc.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut scope_wait), Poll::Pending);
    assert_matches!(exec.run_until_stalled(&mut pin!(scope.cancel())), Poll::Ready(()));
    assert_matches!(exec.run_until_stalled(&mut scope_wait), Poll::Ready(Err(Error::ActorClosed)));
    assert!(!reader.status().busy);
}

/// Verifies that `PortActor` wakes queued `set_enabled(true)` waiters with the exact outcome when
/// an `IrqHandler` turn cancels, finishes inline, fails, runs the due timer, or aborts an active
/// `EnableHold`.
#[fuchsia::test(logging = false)]
fn test_irq_handler_ending_enable_hold_wakes_set_enabled_waiters() {
    const TEST_ENABLE_HOLD: zx::BootDuration = zx::BootDuration::from_millis(100);
    const HALF_ENABLE_HOLD: fasync::MonotonicDuration =
        fasync::MonotonicDuration::from_nanos(TEST_ENABLE_HOLD.into_nanos() / 2);

    #[derive(Clone, Copy)]
    enum IrqAction {
        Disable,
        DisableThenEnable,
        Enable,
        RunDueTimer,
        AbortDueEnableHold,
        AbortVbus,
        Recover,
        AbortRecover,
    }

    struct ControlIrq(Arc<Mutex<IrqAction>>);

    impl IrqHandler<FakeTcpcDriver> for ControlIrq {
        type Error = Error;

        fn clone_error(err: &Self::Error) -> Self::Error {
            err.clone_error()
        }

        async fn handle_irq(
            &mut self,
            controller: &mut FakeTcpcDriver,
            port: &mut TypecPort,
            _wake_lease: Option<&zx::EventPair>,
        ) -> crate::Result<()> {
            let action = *self.0.lock();
            match action {
                IrqAction::Disable => port.set_enabled(controller, false, None).await.map(|_| ()),
                IrqAction::DisableThenEnable => {
                    port.set_enabled(controller, false, None).await?;
                    port.set_enabled(controller, true, None).await.map(|_| ())
                }
                IrqAction::Enable => port.set_enabled(controller, true, None).await.map(|_| ()),
                IrqAction::RunDueTimer => {
                    if let Some(timer) = port.next_due_timer(fasync::BootInstant::now()) {
                        let _ = port.run_timer(controller, timer).await;
                    }
                    Ok(())
                }
                IrqAction::AbortDueEnableHold => {
                    let timer =
                        port.next_due_timer(fasync::BootInstant::now()).expect("due EnableHold");
                    let mut fut = Box::pin(port.run_timer(controller, timer));
                    let waker = futures::task::noop_waker();
                    let mut cx = std::task::Context::from_waker(&waker);
                    assert!(fut.as_mut().poll(&mut cx).is_pending());
                    drop(fut);
                    Ok(())
                }
                IrqAction::AbortVbus => {
                    let mut fut = Box::pin(port.handle_vbus_change(controller, None));
                    let waker = futures::task::noop_waker();
                    let mut cx = std::task::Context::from_waker(&waker);
                    assert!(fut.as_mut().poll(&mut cx).is_pending());
                    drop(fut);
                    Ok(())
                }
                IrqAction::Recover => port.recover_from_reset(controller, None).await,
                IrqAction::AbortRecover => {
                    let mut fut = Box::pin(port.recover_from_reset(controller, None));
                    let waker = futures::task::noop_waker();
                    let mut cx = std::task::Context::from_waker(&waker);
                    assert!(fut.as_mut().poll(&mut cx).is_pending());
                    drop(fut);
                    Ok(())
                }
            }
        }
    }

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_error_recovery(TEST_ENABLE_HOLD);
    let hw = FakeTcpcHw::new(&config, OPEN);
    let action = Arc::new(Mutex::new(IrqAction::Disable));
    let handle = PortActorSetup::new(config, |_| FakeTcpcDriver(Arc::clone(&hw)))
        .spawn_with_irq(&scope.to_handle(), ControlIrq(Arc::clone(&action)));
    let reader = handle.status_reader();
    let delta = fasync::MonotonicDuration::from_nanos(TEST_ENABLE_HOLD.into_nanos());

    // 1. `IrqHandler` calling `set_enabled(false)` wakes pending `set_enabled(true)` with
    // `Error::EnableCancelled`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait_disable = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_disable), Poll::Pending);

    *action.lock() = IrqAction::Disable;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(
        exec.run_until_stalled(&mut wait_disable),
        Poll::Ready(Err(Error::EnableCancelled))
    );
    assert!(!reader.status().busy);

    // 2. `IrqHandler` calling `set_enabled(true)` after `tErrorRecovery` finishes inline and
    // wakes the pending `set_enabled(true)` waiter with `Ok(())`.
    let mut wait_enable = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_enable), Poll::Pending);

    exec.set_fake_time(exec.now() + delta);
    *action.lock() = IrqAction::Enable;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(exec.run_until_stalled(&mut wait_enable), Poll::Ready(Ok(())));
    assert!(!reader.status().is_disabled());
    assert!(!reader.status().busy);

    // 3. `IrqHandler` dropping a mutating turn mid-await poisons `turn_aborted` and wakes the
    // pending `set_enabled(true)` waiter with `Error::TurnAborted`.
    hw.hw().raw_cc = SRC_CC1;
    hw.hw().vbus.override_level = Some(VbusLevel::Safe0V);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.handle_cc_status(None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert_eq!(reader.status().state, TypecState::AttachedSrc);

    // Disabling with VBUS above `vSafe0V` arms residual VBUS discharge so `handle_vbus_change`
    // probes `is_vbus_safe0v()` while `Disabled`.
    hw.hw().vbus.override_level = Some(VbusLevel::Gap);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait_abort = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_abort), Poll::Pending);

    let (vsafe0v_hold, vsafe0v_started) = arm_gate_now(&mut exec, &hw.vsafe0v_read);
    *action.lock() = IrqAction::AbortVbus;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    let mut vsafe0v_started = pin!(vsafe0v_started);
    assert_matches!(exec.run_until_stalled(&mut vsafe0v_started), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut wait_abort), Poll::Ready(Err(Error::TurnAborted)));
    assert!(reader.status().turn_aborted);
    assert!(!reader.status().busy);

    drop(vsafe0v_hold);
    *action.lock() = IrqAction::Recover;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert!(!reader.status().turn_aborted);

    // 4. `IrqHandler` ending `EnableHold` via failing inline `set_enabled(true)` wakes the
    // waiting `set_enabled(true)` with `Err(Error::Driver(_))`, not `EnableCancelled`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait_inline_err = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_inline_err), Poll::Pending);

    exec.set_fake_time(exec.now() + delta);
    hw.hw().faults.role_write = Fault::Always;
    *action.lock() = IrqAction::Enable;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Err(Error::Driver(_)))
    );
    assert_matches!(
        exec.run_until_stalled(&mut wait_inline_err),
        Poll::Ready(Err(Error::Driver(_)))
    );
    assert!(!reader.status().busy);
    hw.hw().faults.role_write = Fault::Ok;

    // 5. `IrqHandler` running the due `EnableHold` timer when `ROLE_CONTROL` write fails wakes
    // the waiting `set_enabled(true)` with `Err(Error::Driver(_))`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait_timer_err = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_timer_err), Poll::Pending);

    exec.set_fake_time(exec.now() + delta);
    hw.hw().faults.role_write = Fault::Always;
    *action.lock() = IrqAction::RunDueTimer;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(
        exec.run_until_stalled(&mut wait_timer_err),
        Poll::Ready(Err(Error::Driver(_)))
    );
    assert!(!reader.status().busy);
    hw.hw().faults.role_write = Fault::Ok;

    // 6. Completed `recover_from_reset` during `EnableHold` keeps the `set_enabled(true)` waiter
    // pending and restarts `tErrorRecovery` from the reset.
    hw.hw().raw_cc = OPEN;
    hw.hw().vbus.override_level = Some(VbusLevel::Safe0V);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(true, None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    hw.hw().raw_cc = SRC_CC1;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.handle_cc_status(None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert_eq!(reader.status().state, TypecState::AttachedSrc);

    hw.hw().vbus.override_level = Some(VbusLevel::Gap);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait_recover_ok = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_recover_ok), Poll::Pending);

    exec.set_fake_time(exec.now() + HALF_ENABLE_HOLD);
    *action.lock() = IrqAction::Recover;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert!(exec.run_until_stalled(&mut wait_recover_ok).is_pending());

    exec.set_fake_time(exec.now() + HALF_ENABLE_HOLD);
    let _ = exec.wake_expired_timers();
    assert!(exec.run_until_stalled(&mut wait_recover_ok).is_pending());

    hw.hw().raw_cc = OPEN;
    hw.hw().vbus.override_level = Some(VbusLevel::Safe0V);
    exec.set_fake_time(exec.now() + HALF_ENABLE_HOLD);
    let _ = exec.wake_expired_timers();
    assert_matches!(exec.run_until_stalled(&mut wait_recover_ok), Poll::Ready(Ok(())));
    assert!(!reader.status().is_disabled());
    assert_eq!(reader.status().state, TypecState::UnattachedSnk);
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));

    // 7. `IrqHandler` dropping `recover_from_reset` mid-await during `EnableHold` wakes the
    // pending `set_enabled(true)` waiter with `Error::TurnAborted`.
    hw.hw().raw_cc = SRC_CC1;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.handle_cc_status(None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert_eq!(reader.status().state, TypecState::AttachedSrc);

    hw.hw().vbus.override_level = Some(VbusLevel::Gap);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait_recover_abort = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_recover_abort), Poll::Pending);

    let (vsafe0v_hold, vsafe0v_started) = arm_gate_now(&mut exec, &hw.vsafe0v_read);
    *action.lock() = IrqAction::AbortRecover;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    let mut vsafe0v_started = pin!(vsafe0v_started);
    assert_matches!(exec.run_until_stalled(&mut vsafe0v_started), Poll::Ready(Ok(())));
    assert_matches!(
        exec.run_until_stalled(&mut wait_recover_abort),
        Poll::Ready(Err(Error::TurnAborted))
    );
    assert!(reader.status().turn_aborted);
    assert!(!reader.status().busy);

    drop(vsafe0v_hold);
    *action.lock() = IrqAction::Recover;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert!(!reader.status().turn_aborted);

    // 8. `IrqHandler` calling `set_enabled(false)` and then `set_enabled(true)` in one turn while
    // `tErrorRecovery` has not elapsed still wakes prior `EnableHold` waiters with
    // `Error::EnableCancelled`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait_cancelled = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_cancelled), Poll::Pending);

    *action.lock() = IrqAction::DisableThenEnable;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert_matches!(
        exec.run_until_stalled(&mut wait_cancelled),
        Poll::Ready(Err(Error::EnableCancelled))
    );
    assert!(reader.status().is_disabled());
    assert!(reader.status().busy);

    exec.set_fake_time(exec.now() + delta);
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert!(!reader.status().is_disabled());
    assert!(!reader.status().busy);

    // 9. `IrqHandler` dropping `port.run_timer` on a due `EnableHold` mid-await wakes the pending
    // `set_enabled(true)` waiter with `Error::TurnAborted`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait_due_abort = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_due_abort), Poll::Pending);

    exec.set_fake_time(exec.now() + delta);
    let (cc_hold, cc_started) = arm_gate_now(&mut exec, &hw.cc_read);
    *action.lock() = IrqAction::AbortDueEnableHold;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    let mut cc_started = pin!(cc_started);
    assert_matches!(exec.run_until_stalled(&mut cc_started), Poll::Ready(Ok(())));
    assert_matches!(
        exec.run_until_stalled(&mut wait_due_abort),
        Poll::Ready(Err(Error::TurnAborted))
    );
    assert!(reader.status().turn_aborted);
    assert!(!reader.status().busy);

    drop(cc_hold);
    *action.lock() = IrqAction::Recover;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert!(!reader.status().turn_aborted);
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

    let (cc_hold, mut cmd_a) = stall_via_cc_read(&mut exec, tcpc.cc_read_gate(), &tcpc);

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

/// Verifies that `IrqHandler::next_aux_deadline` and `IrqHandler::handle_aux_timer` schedule
/// driver-owned auxiliary timers on the single-task actor, interleave IRQ yields, queued commands
/// (`enqueued_at` cutoff), and `TypecPort` timers in deadline order, and stay excluded from
/// `wait_for_debounce`.
#[fuchsia::test]
fn test_irq_handler_aux_timer_scheduling_and_ordering() {
    const AUX_DELAY: zx::BootDuration = zx::BootDuration::from_millis(30);
    const LATE_AUX_DELAY: zx::BootDuration = zx::BootDuration::from_millis(50);
    const CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(100);

    struct AuxIrqHandler {
        deadline: Arc<Mutex<Option<fasync::BootInstant>>>,
        arm_in_irq: Arc<Mutex<Option<zx::BootDuration>>>,
        irq_gate: Gate,
        log: Arc<Mutex<Vec<&'static str>>>,
    }

    impl IrqHandler<FakeTcpcDriver> for AuxIrqHandler {
        type Error = Error;

        fn clone_error(err: &Self::Error) -> Self::Error {
            err.clone_error()
        }

        async fn handle_irq(
            &mut self,
            controller: &mut FakeTcpcDriver,
            port: &mut TypecPort,
            wake_lease: Option<&zx::EventPair>,
        ) -> crate::Result<()> {
            if let Some(delay) = self.arm_in_irq.lock().take() {
                *self.deadline.lock() = Some(fasync::BootInstant::after(delay));
            }
            self.irq_gate.pass().await;
            self.log.lock().push("irq");
            port.handle_cc_status(controller, wake_lease).await
        }

        fn next_aux_deadline(&self, _controller: &FakeTcpcDriver) -> Option<fasync::BootInstant> {
            *self.deadline.lock()
        }

        async fn handle_aux_timer(
            &mut self,
            _controller: &mut FakeTcpcDriver,
            port: &mut TypecPort,
        ) {
            *self.deadline.lock() = None;
            let status = port.status();
            let tag = match (status.state, status.port_type) {
                (TypecState::AttachWaitSnk, _) => "aux_saw_attach_wait",
                (TypecState::AttachedSnk, PortType::Drp(_)) => "aux_saw_attached_drp",
                (_, PortType::Sink) => "aux_saw_sink_type",
                _ => "aux_timer",
            };
            self.log.lock().push(tag);
        }
    }

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config =
        FakeTcpc::default_config().with_port_type(PortType::Sink).with_cc_debounce(CC_DEBOUNCE);
    let hw = FakeTcpcHw::new(&config, SNK_CC1);
    let deadline = Arc::new(Mutex::new(None));
    let arm_in_irq = Arc::new(Mutex::new(None));
    let irq_gate = Gate::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let irq = AuxIrqHandler {
        deadline: Arc::clone(&deadline),
        arm_in_irq: Arc::clone(&arm_in_irq),
        irq_gate: irq_gate.clone(),
        log: Arc::clone(&log),
    };
    let handle = PortActorSetup::new(config, |_| FakeTcpcDriver(Arc::clone(&hw)))
        .spawn_with_irq(&scope.to_handle(), irq);

    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.sync_initial_state(None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(handle.status().state, TypecState::AttachedSnk);
    log.lock().clear();

    // Arm an aux timer from `handle_irq` and confirm `wait_for_debounce()` completes immediately
    // without blocking on the armed aux deadline.
    *arm_in_irq.lock() = Some(AUX_DELAY);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    log.lock().clear();
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert!(log.lock().is_empty());

    // Advance past `AUX_DELAY`; `select_biased!` wakes the idle loop and dispatches `handle_aux_timer`.
    exec.set_fake_time(exec.now() + fasync::MonotonicDuration::from_nanos(AUX_DELAY.into_nanos()));
    assert!(exec.wake_expired_timers());
    let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
    assert_eq!(*log.lock(), vec!["aux_saw_sink_type"]);

    // 1a. Arm an aux timer due BEFORE a later-enqueued policy command (`set_port_type`) while the
    //     actor is stalled mid-turn on `cc_read` (modeling a `PortController` callback updating the
    //     deadline before the turn ends), and verify the aux timer runs ahead of `set_port_type`
    //     (observing `PortType::Sink`, before `set_port_type(Drp)` changes it).
    log.lock().clear();
    let (cc_hold, mut cmd_a) = stall_via_cc_read(&mut exec, &hw.cc_read, &handle);
    *deadline.lock() = Some(fasync::BootInstant::after(AUX_DELAY));
    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos((AUX_DELAY * 2).into_nanos()),
    );
    let mut cmd_b = pin!(handle.set_port_type(PortType::Drp(TryRole::None), None));
    assert!(exec.run_until_stalled(&mut cmd_b).is_pending());
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut cmd_a), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut cmd_b), Poll::Ready(Ok(())));
    assert_eq!(*log.lock(), vec!["aux_saw_sink_type"]);
    assert_eq!(handle.status().port_type, PortType::Drp(TryRole::None));

    // 1b. Arm an aux timer due AFTER `cmd_d` (`set_port_type(Sink)`) was enqueued (`LATE_AUX_DELAY`
    //     after `cmd_d.enqueued_at`) while `cmd_c` stalls mid-turn on `cc_read` (modeling a
    //     callback setting the deadline before the turn finishes), then advance past both; verify
    //     `cmd_d` runs ahead of the aux timer (aux observes `PortType::Sink`, not `PortType::Drp`).
    log.lock().clear();
    let (cc_hold, mut cmd_c) = stall_via_cc_read(&mut exec, &hw.cc_read, &handle);
    let mut cmd_d = pin!(handle.set_port_type(PortType::Sink, None));
    assert!(exec.run_until_stalled(&mut cmd_d).is_pending());
    *deadline.lock() = Some(fasync::BootInstant::after(LATE_AUX_DELAY));
    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos((LATE_AUX_DELAY * 2).into_nanos()),
    );
    drop(cc_hold);
    assert_matches!(exec.run_until_stalled(&mut cmd_c), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut cmd_d), Poll::Ready(Ok(())));
    let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
    assert_eq!(*log.lock(), vec!["aux_saw_sink_type"]);

    // 2. Anti-starvation IRQ yield to a due aux timer: while `irq_a` holds `irq_gate`, arm an
    //    aux timer on `handle_irq` entry, advance fake time past it before releasing `irq_gate`,
    //    and queue `irq_b` together with the completion of `irq_a`. The actor must yield between
    //    `irq_a` and `irq_b` to service `handle_aux_timer`.
    log.lock().clear();
    let (irq_hold, mut irq_started) = arm_gate_now(&mut exec, &irq_gate);
    *arm_in_irq.lock() = Some(AUX_DELAY);
    let mut irq_a = pin!(handle.service_irq(None));
    assert!(exec.run_until_stalled(&mut irq_a).is_pending());
    assert_matches!(irq_started.try_recv(), Ok(Some(())));
    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos((AUX_DELAY * 2).into_nanos()),
    );
    drop(irq_hold);
    let mut irq_b = pin!(handle.service_irq(None));
    assert_matches!(exec.run_until_stalled(&mut irq_a), Poll::Ready(Ok(())));
    assert_matches!(exec.run_until_stalled(&mut irq_b), Poll::Ready(Ok(())));
    assert_eq!(*log.lock(), vec!["irq", "aux_saw_sink_type", "irq"]);

    // 3. Arm an aux timer (`30 ms`) due BEFORE a later `TypecPort` `tCCDebounce` timer (`100 ms`)
    //    via `handle_irq`, jump past both deadlines at once (simulating suspend/resume wake), and
    //    verify the earlier aux timer runs ahead of the later `TypecPort` debounce timer.
    log.lock().clear();
    hw.hw().raw_cc = OPEN;
    hw.hw().vbus.partner_drives_vbus = false;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.handle_vbus_change(None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(handle.status().state, TypecState::UnattachedSnk);

    hw.hw().raw_cc = SNK_CC1;
    hw.hw().vbus.partner_drives_vbus = true;
    *arm_in_irq.lock() = Some(AUX_DELAY);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(handle.status().state, TypecState::AttachWaitSnk);
    log.lock().clear();
    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(CC_DEBOUNCE.into_nanos()),
    );
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert_eq!(*log.lock(), vec!["aux_saw_attach_wait"]);
    assert_eq!(handle.status().state, TypecState::AttachedSnk);
    log.lock().clear();

    // 4a. Arm an aux timer (`CC_DEBOUNCE + AUX_DELAY`) due AFTER `TypecPort`'s `tCCDebounce` timer
    //     (`CC_DEBOUNCE`) via `handle_irq`, jump past both deadlines at once, and verify the earlier
    //     `TypecPort` debounce timer runs first (aux observes `Attached.SNK`).
    hw.hw().raw_cc = OPEN;
    hw.hw().vbus.partner_drives_vbus = false;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.handle_vbus_change(None))),
        Poll::Ready(Ok(()))
    );
    hw.hw().raw_cc = SNK_CC1;
    hw.hw().vbus.partner_drives_vbus = true;
    *arm_in_irq.lock() = Some(CC_DEBOUNCE + AUX_DELAY);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(handle.status().state, TypecState::AttachWaitSnk);
    log.lock().clear();
    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos((CC_DEBOUNCE + AUX_DELAY).into_nanos()),
    );
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert_eq!(*log.lock(), vec!["aux_saw_sink_type"]);
    assert_eq!(handle.status().state, TypecState::AttachedSnk);

    // 4b. Equal deadlines: when an aux deadline matches `TypecPort`'s `tCCDebounce` (`CC_DEBOUNCE`),
    //     `TypecPort`'s timer runs first (aux observes `Attached.SNK`).
    log.lock().clear();
    hw.hw().raw_cc = OPEN;
    hw.hw().vbus.partner_drives_vbus = false;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.handle_vbus_change(None))),
        Poll::Ready(Ok(()))
    );
    hw.hw().raw_cc = SNK_CC1;
    hw.hw().vbus.partner_drives_vbus = true;
    *arm_in_irq.lock() = Some(CC_DEBOUNCE);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.service_irq(None))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(handle.status().state, TypecState::AttachWaitSnk);
    log.lock().clear();
    exec.set_fake_time(
        exec.now() + fasync::MonotonicDuration::from_nanos(CC_DEBOUNCE.into_nanos()),
    );
    assert!(exec.wake_expired_timers());
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert_eq!(*log.lock(), vec!["aux_saw_sink_type"]);
    assert_eq!(handle.status().state, TypecState::AttachedSnk);
    log.lock().clear();

    drop(cmd_a);
    drop(cmd_c);
    drop(handle);
    assert_matches!(exec.run_until_stalled(&mut pin!(scope.on_no_tasks())), Poll::Ready(()));
}

/// Verifies that `PortActor` wakes pending `set_enabled(true)` waiters with
/// `Error::EnableCancelled` when an `IrqHandler::handle_aux_timer` turn calls
/// `port.set_enabled(false)`.
#[fuchsia::test]
fn test_aux_timer_ending_enable_hold_wakes_set_enabled_waiters() {
    const AUX_DELAY: zx::BootDuration = zx::BootDuration::from_millis(5);
    const TEST_ENABLE_HOLD: zx::BootDuration = zx::BootDuration::from_millis(100);

    struct CancelHoldAuxHandler {
        deadline: Arc<Mutex<Option<fasync::BootInstant>>>,
    }

    impl IrqHandler<FakeTcpcDriver> for CancelHoldAuxHandler {
        type Error = Error;

        fn clone_error(err: &Self::Error) -> Self::Error {
            err.clone_error()
        }

        async fn handle_irq(
            &mut self,
            controller: &mut FakeTcpcDriver,
            port: &mut TypecPort,
            wake_lease: Option<&zx::EventPair>,
        ) -> crate::Result<()> {
            port.handle_cc_status(controller, wake_lease).await
        }

        fn next_aux_deadline(&self, _controller: &FakeTcpcDriver) -> Option<fasync::BootInstant> {
            *self.deadline.lock()
        }

        async fn handle_aux_timer(
            &mut self,
            controller: &mut FakeTcpcDriver,
            port: &mut TypecPort,
        ) {
            *self.deadline.lock() = None;
            let _ = port.set_enabled(controller, false, None).await;
        }
    }

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config()
        .with_port_type(PortType::Drp(TryRole::None))
        .with_error_recovery(TEST_ENABLE_HOLD);
    let hw = FakeTcpcHw::new(&config, OPEN);
    let deadline = Arc::new(Mutex::new(None));
    let handle = PortActorSetup::new(config, |_| FakeTcpcDriver(Arc::clone(&hw))).spawn_with_irq(
        &scope.to_handle(),
        CancelHoldAuxHandler { deadline: Arc::clone(&deadline) },
    );

    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.set_enabled(false, None))),
        Poll::Ready(Ok(()))
    );
    let mut wait_enable = pin!(handle.set_enabled(true, None));
    assert_matches!(exec.run_until_stalled(&mut wait_enable), Poll::Pending);

    // Arm aux deadline via `with_controller` and advance past `AUX_DELAY` before `tErrorRecovery`.
    let d = Arc::clone(&deadline);
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.with_controller(move |_| {
            Box::pin(async move {
                *d.lock() = Some(fasync::BootInstant::after(AUX_DELAY));
            })
        }))),
        Poll::Ready(Ok(()))
    );
    exec.set_fake_time(exec.now() + fasync::MonotonicDuration::from_nanos(AUX_DELAY.into_nanos()));
    assert!(exec.wake_expired_timers());
    assert_matches!(
        exec.run_until_stalled(&mut wait_enable),
        Poll::Ready(Err(Error::EnableCancelled))
    );
    assert!(handle.status().is_disabled());

    drop(handle);
    assert_matches!(exec.run_until_stalled(&mut pin!(scope.on_no_tasks())), Poll::Ready(()));
}

/// Verifies that if `IrqHandler::handle_aux_timer` leaves its expired aux deadline armed without
/// advancing it, `PortActor` parks that deadline after one servicing instead of spinning forever,
/// continues servicing `PortHandle` commands, and unparks after a non-aux turn.
#[fuchsia::test(logging = false)]
fn test_sticky_aux_deadline_parks_without_spinning_and_unparks_on_turn() {
    const AUX_DELAY: zx::BootDuration = zx::BootDuration::from_millis(10);

    struct StickyAuxHandler {
        deadline: Arc<Mutex<Option<fasync::BootInstant>>>,
        calls: Arc<AtomicUsize>,
    }

    impl IrqHandler<FakeTcpcDriver> for StickyAuxHandler {
        type Error = Error;

        fn clone_error(err: &Self::Error) -> Self::Error {
            err.clone_error()
        }

        async fn handle_irq(
            &mut self,
            controller: &mut FakeTcpcDriver,
            port: &mut TypecPort,
            wake_lease: Option<&zx::EventPair>,
        ) -> crate::Result<()> {
            port.handle_cc_status(controller, wake_lease).await
        }

        fn next_aux_deadline(&self, _controller: &FakeTcpcDriver) -> Option<fasync::BootInstant> {
            *self.deadline.lock()
        }

        async fn handle_aux_timer(
            &mut self,
            _controller: &mut FakeTcpcDriver,
            _port: &mut TypecPort,
        ) {
            // Deliberately leave `*self.deadline` unchanged without clearing or advancing it.
            let count = self.calls.fetch_add(1, Ordering::SeqCst);
            assert!(count < 2, "sticky aux deadline spun without parking ({count} calls)");
        }
    }

    let mut exec = fasync::TestExecutor::new_with_fake_time();
    exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
    let scope = fasync::Scope::new();
    let config = FakeTcpc::default_config().with_port_type(PortType::Sink);
    let hw = FakeTcpcHw::new(&config, OPEN);
    let deadline = Arc::new(Mutex::new(Some(fasync::BootInstant::after(AUX_DELAY))));
    let calls = Arc::new(AtomicUsize::new(0));
    let irq = StickyAuxHandler { deadline: Arc::clone(&deadline), calls: Arc::clone(&calls) };
    let handle = PortActorSetup::new(config, |_| FakeTcpcDriver(Arc::clone(&hw)))
        .spawn_with_irq(&scope.to_handle(), irq);

    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.sync_initial_state(None))),
        Poll::Ready(Ok(()))
    );

    // Advance past `AUX_DELAY`: `handle_aux_timer` runs once and parks instead of pinning the loop.
    exec.set_fake_time(exec.now() + fasync::MonotonicDuration::from_nanos(AUX_DELAY.into_nanos()));
    assert!(exec.wake_expired_timers());
    let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // `refresh_role_control()` clears `aux_parked`, so the still-past deadline fires once more on
    // the next loop pass and re-parks cleanly without starving `wait_for_debounce`.
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.refresh_role_control())),
        Poll::Ready(Ok(()))
    );
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Clear the deadline, run an unparking turn (`refresh_role_control`), and confirm no extra call.
    *deadline.lock() = None;
    assert_matches!(
        exec.run_until_stalled(&mut pin!(handle.refresh_role_control())),
        Poll::Ready(Ok(()))
    );
    assert_matches!(exec.run_until_stalled(&mut pin!(handle.wait_for_debounce())), Poll::Ready(()));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    drop(handle);
    assert_matches!(exec.run_until_stalled(&mut pin!(scope.on_no_tasks())), Poll::Ready(()));
}
