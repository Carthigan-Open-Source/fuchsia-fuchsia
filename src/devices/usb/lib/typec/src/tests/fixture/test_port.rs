// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Test-only [`PortHandle`] wrapper adding state inspection, mutation, and debounce gating.

use crate::power::PowerPathState;
use crate::runner::PortState;
use crate::state::{DebounceTimer, HoldReason, Telemetry};
use crate::timer::{TimerKind, wait_timer};
use crate::{PendingTimer, PortController, PortHandle, Typec, TypecConfig, TypecPort};
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use futures::FutureExt;
use futures::lock::Mutex as AsyncMutex;
use std::fmt;
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug)]
pub(in crate::tests) struct TestPortView {
    pub(in crate::tests) debounce_timer: Option<DebounceTimer>,
    pub(in crate::tests) hold_reason: Option<HoldReason>,
    pub(in crate::tests) try_deadline: Option<zx::BootInstant>,
    pub(in crate::tests) pending_timer: &'static str,
    pub(in crate::tests) turn_busy: bool,
    pub(in crate::tests) disabled_at_set: bool,
    pub(in crate::tests) timer_id: Option<u64>,
    pub(in crate::tests) vsafe0v_timer_active: bool,
    pub(in crate::tests) discharge_timer_active: bool,
    pub(in crate::tests) vbus_discharge: PowerPathState,
    pub(in crate::tests) vbus_seen_below_present: bool,
    pub(in crate::tests) vbus_sink: PowerPathState,
    pub(in crate::tests) needs_clear_attached: bool,
    pub(in crate::tests) was_sourcing_vconn: bool,
    pub(in crate::tests) sink_debug_accessory_mode: bool,
    pub(in crate::tests) telemetry: Telemetry,
}

impl TestPortView {
    fn from_state(state: &PortState) -> Self {
        Self {
            debounce_timer: state.machine.debounce_timer(),
            hold_reason: state.machine.hold_reason(),
            try_deadline: state.machine.try_deadline(),
            pending_timer: state.pending_timer(),
            turn_busy: state.runner.turn_busy,
            disabled_at_set: state.runner.disabled_at.is_some(),
            timer_id: state.runner.timer.id(),
            vsafe0v_timer_active: state.runner.vsafe0v_timer.is_active(),
            discharge_timer_active: state.runner.discharge_timer.is_active(),
            vbus_discharge: state.runner.hw.vbus_discharge,
            vbus_seen_below_present: state.runner.hw.vbus_seen_below_present,
            vbus_sink: state.runner.hw.vbus_sink,
            needs_clear_attached: state.runner.hw.needs_clear_attached,
            was_sourcing_vconn: state.runner.was_sourcing_vconn,
            sink_debug_accessory_mode: state.machine.sink_debug_accessory_mode,
            telemetry: state.machine.telemetry,
        }
    }
}

/// Optional test-only gate holding `Debounce` and `Vsafe0v` timers on a [`TestPort`] actor.
#[derive(Clone, Default)]
pub(crate) struct TimerGate(Arc<OnceLock<Arc<AsyncMutex<()>>>>);

impl TimerGate {
    const fn uses_debounce_gate(kind: TimerKind) -> bool {
        matches!(kind, TimerKind::Debounce { .. } | TimerKind::Vsafe0v)
    }

    pub(in crate::tests) fn lock_handle(&self) -> &Arc<AsyncMutex<()>> {
        self.0.get_or_init(|| Arc::new(AsyncMutex::new(())))
    }

    pub(in crate::tests) fn get(&self) -> Option<&Arc<AsyncMutex<()>>> {
        self.0.get()
    }

    pub(crate) fn next_due_timer(
        &self,
        typec: &mut TypecPort,
        at: fasync::BootInstant,
    ) -> Option<PendingTimer> {
        if self.0.get().is_some_and(|gate| gate.try_lock().is_none()) {
            if typec.state.runner.turn_aborted {
                return None;
            }
            let at = at.min(fasync::BootInstant::now());
            let (timer, pruned) = typec.state.next_valid_deadline_matching(|t| {
                !Self::uses_debounce_gate(t.kind) && t.deadline <= at
            });
            if pruned {
                typec.publish_snapshot();
            }
            return timer;
        }
        typec.next_due_timer(at)
    }

    pub(crate) async fn wait_next_timer(&self, typec: &mut TypecPort) -> PendingTimer {
        if let Some(gate) = self.0.get().filter(|gate| gate.try_lock().is_none()).cloned() {
            if typec.state.runner.turn_aborted {
                return std::future::pending().await;
            }
            let (ungated, pruned_ungated) =
                typec.state.next_valid_deadline_matching(|t| !Self::uses_debounce_gate(t.kind));
            let (gated, pruned_gated) =
                typec.state.next_valid_deadline_matching(|t| Self::uses_debounce_gate(t.kind));
            if pruned_ungated || pruned_gated {
                typec.publish_snapshot();
            }
            let wait_gated = async {
                match gated {
                    Some(t) => {
                        wait_timer(t).await;
                        drop(gate.lock().await);
                        t
                    }
                    None => std::future::pending().await,
                }
            };
            return futures::select_biased! {
                t = match ungated {
                    Some(t) => wait_timer(t).left_future(),
                    None => std::future::pending().right_future(),
                }.fuse() => t,
                t = wait_gated.fuse() => t,
            };
        }
        typec.wait_next_timer().await
    }
}

/// Test handle wrapping [`PortHandle`] with private state inspection, direct state mutation, and
/// optional debounce-timer gating.
pub(in crate::tests) struct TestPort<C> {
    handle: PortHandle<C>,
    test_state: Arc<Mutex<TestPortView>>,
    pub(in crate::tests) debounce_gate: TimerGate,
}

impl<C> Clone for TestPort<C> {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            test_state: Arc::clone(&self.test_state),
            debounce_gate: self.debounce_gate.clone(),
        }
    }
}

impl<C> fmt::Debug for TestPort<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.handle.fmt(f)
    }
}

impl<C> std::ops::Deref for TestPort<C> {
    type Target = PortHandle<C>;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl<C: 'static> TestPort<C> {
    pub(in crate::tests) fn debounce_gate(&self) -> &Arc<AsyncMutex<()>> {
        self.debounce_gate.lock_handle()
    }

    pub(in crate::tests) fn test_state(&self) -> TestPortView {
        *self.test_state.lock()
    }

    pub(in crate::tests) async fn test_mutate(
        &self,
        f: impl FnOnce(&mut PortState) + Send + 'static,
    ) {
        self.handle.test_mutate(f).await;
    }
}

pub(in crate::tests) fn spawn_test_port<C: PortController + Typec + 'static>(
    scope: &fasync::ScopeHandle,
    config: TypecConfig,
    controller: C,
) -> TestPort<C> {
    let debounce_gate = TimerGate::default();
    let mut test_state = None;
    let handle = crate::actor::spawn_test_port_actor(
        scope,
        config,
        controller,
        debounce_gate.clone(),
        |state| {
            let view = Arc::new(Mutex::new(TestPortView::from_state(state)));
            test_state = Some(Arc::clone(&view));
            Box::new(move |state| {
                *view.lock() = TestPortView::from_state(state);
            })
        },
    );
    TestPort {
        handle,
        test_state: test_state.expect("spawn_test_port_actor must invoke make_observer"),
        debounce_gate,
    }
}
