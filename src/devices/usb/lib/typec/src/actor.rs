// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Per-port sequential FIFO actor loop and debounce timer scheduling.

use crate::port::TypecPort;
use crate::runner::PortState;
use crate::state::DebounceTimer;
use crate::typec::Typec;
use anyhow::Result;
use fuchsia_async as fasync;
use fuchsia_sync::MutexGuard;
use futures::FutureExt;
use futures::channel::oneshot;
use futures::future::AbortHandle;
use std::ops::Deref;
use std::sync::{Arc, Weak};

/// Whether a `CC_STATUS` sample came from a runtime alert or cold-boot initial sync.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CcSampleMode {
    /// Sample `CC_STATUS` on an interrupt alert.
    Alert,
    /// Synchronize port state with initial hardware `CC_STATUS`, skipping `tCCDebounce` when a
    /// Source partner already supplies VBUS.
    InitialSync,
}

/// Sequential execution context for a [`TypecPort`], constructed only by [`run_actor`].
///
/// Dereferences to `T` so [`crate::PortController`], [`Typec`], and `&self`
/// [`crate::TypecExt`] queries run directly on `self`, while actor-enqueueing
/// `self: &Arc<Self>` [`crate::TypecExt`] methods remain uncallable from inside an actor turn.
pub(crate) struct PortActor<'a, T: Typec> {
    driver: &'a Arc<T>,
}

impl<T: Typec> Copy for PortActor<'_, T> {}

impl<T: Typec> Clone for PortActor<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Typec> Deref for PortActor<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.driver
    }
}

impl<'a, T: Typec> PortActor<'a, T> {
    fn port(self) -> &'a TypecPort {
        self.driver.typec()
    }

    pub(crate) fn state(self) -> MutexGuard<'a, PortState> {
        self.driver.typec().state.lock()
    }

    /// Executes a single queued [`Command`] on this actor turn, returning the caller's reply
    /// channel and result when `cmd` came from [`run_command`].
    async fn execute(self, cmd: Command) -> Option<(oneshot::Sender<Result<()>>, Result<()>)> {
        match cmd {
            Command::Action { action, wake_lease, reply } => {
                let res = match action {
                    Action::CcStatus(mode) => self.handle_cc_status(wake_lease, mode).await,
                    Action::VbusChange => self.handle_vbus_change(wake_lease).await,
                };
                Some((reply, res))
            }
            Command::TimerExpired { id, allow_recovery } => {
                self.handle_timer_expired(id, allow_recovery).await;
                None
            }
        }
    }

    /// Arms or clears the port's `fasync::Timer` task on `port.scope` for the debounce window
    /// requested by [`crate::state::Machine::debounce_timer`] (`Machine` itself is synchronous
    /// and holds no timer).
    pub(crate) fn arm_debounce_timer(
        self,
        wake_lease: &mut Option<zx::EventPair>,
        allow_recovery: bool,
    ) {
        let port = self.port();
        let (id, abort_reg, duration) = {
            let mut state = self.state();
            if state.machine.is_disabled() {
                state.cancel_timer();
                return;
            }
            let Some(kind) = state.machine.debounce_timer() else {
                state.cancel_timer();
                return;
            };
            let duration = match kind {
                DebounceTimer::CcAttach => port.config.cc_debounce,
                DebounceTimer::SnkExit => port.config.pd_debounce,
                DebounceTimer::SrcDisconnect => port.config.src_disconnect,
                DebounceTimer::RpValueChange => port.config.rp_value_change,
            };
            let (abort, abort_reg) = AbortHandle::new_pair();
            let id = state.runner.timer.replace(abort, wake_lease.take());
            (id, abort_reg, duration)
        };

        let weak = Arc::downgrade(self.driver);
        let guard_weak = weak.clone();
        let debounce_gate = capture_debounce_gate(port);
        let guard = Defer::new(move || {
            if let Some(driver) = guard_weak.upgrade() {
                driver.typec().state.lock().clear_timer_if_id(id);
            }
        });
        let timer_fut = async move {
            if duration > zx::BootDuration::ZERO {
                fasync::Timer::new(fasync::BootInstant::after(duration)).await;
            }
            await_debounce_gate(debounce_gate).await;
            let Some(driver) = weak.upgrade() else { return };
            if enqueue_command(&driver, Command::TimerExpired { id, allow_recovery }) {
                guard.defuse();
            }
        };

        port.scope.spawn(futures::future::Abortable::new(timer_fut, abort_reg).map(|_| ()));
    }
}

/// Action dispatched to the per-port actor loop on `port.scope`.
pub(crate) enum Action {
    /// Sample `CC_STATUS` for an alert or initial hardware sync.
    CcStatus(CcSampleMode),
    /// Sample VBUS to qualify a pending attach or detect Sink VBUS loss.
    VbusChange,
}

/// Pending work item in [`crate::runner::RunnerState::queue`], executed in FIFO order on
/// `port.scope`.
pub(crate) enum Command {
    Action { action: Action, wake_lease: Option<zx::EventPair>, reply: oneshot::Sender<Result<()>> },
    TimerExpired { id: u64, allow_recovery: bool },
}

/// Sleeping timer handle; aborted and any held wake lease released when dropped.
struct TimerHandle {
    id: u64,
    abort: AbortHandle,
    wake_lease: Option<zx::EventPair>,
}

impl Drop for TimerHandle {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// Slot holding at most one active [`TimerHandle`]; replacing or clearing aborts the previous
/// timer and advances the per-slot generation ID.
pub(crate) struct TimerSlot {
    active: Option<TimerHandle>,
    next_id: u64,
}

impl TimerSlot {
    pub(crate) const fn new() -> Self {
        Self { active: None, next_id: 0 }
    }

    pub(crate) const fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.active = None;
    }

    fn has_id(&self, id: u64) -> bool {
        self.active.as_ref().is_some_and(|h| h.id == id)
    }

    fn replace(&mut self, abort: AbortHandle, wake_lease: Option<zx::EventPair>) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.active = Some(TimerHandle { id, abort, wake_lease });
        id
    }

    /// Clears the active timer if its ID matches `id`, returning `Some(wake_lease)` on match
    /// (`Some(None)` when it held no lease) or `None` if already cancelled or superseded.
    pub(crate) fn take_if_id(&mut self, id: u64) -> Option<Option<zx::EventPair>> {
        self.active.take_if(|h| h.id == id).map(|mut h| h.wake_lease.take())
    }
}

/// Enqueues `action` onto the per-port sequential actor and awaits its result.
pub(crate) async fn run_command<T: Typec>(
    driver: Arc<T>,
    wake_lease: Option<zx::EventPair>,
    action: Action,
) -> Result<()> {
    let (reply, rx) = oneshot::channel();
    if !enqueue_command(&driver, Command::Action { action, wake_lease, reply }) {
        return Err(anyhow::anyhow!("port async scope is closed"));
    }
    // Keep `driver` alive across `rx.await` so `run_actor`'s `Weak<T>` upgrades even when the
    // caller dropped its own `Arc<T>` after creating this `+ use<Self>` future.
    let res = rx.await.unwrap_or_else(|_| Err(anyhow::anyhow!("port async scope was closed")));
    drop(driver);
    res
}

/// Sequential actor loop running on `port.scope`.
async fn run_actor<T: Typec>(weak: Weak<T>, scope_guard: Defer<impl FnOnce()>) {
    let mut next_cmd = None;
    loop {
        let Some(driver) = weak.upgrade() else {
            scope_guard.defuse();
            return;
        };
        let actor = PortActor { driver: &driver };
        let Some(cmd) = next_cmd.take().or_else(|| actor.state().pop_or_retire_actor()) else {
            scope_guard.defuse();
            return;
        };
        let reply = actor.execute(cmd).await;
        // Pop the next queued command, or retire `actor_running` and wake idle waiters before
        // replying so `wait_for_debounce()` observes an idle port as soon as a caller resolves.
        next_cmd = actor.state().pop_or_retire_actor();
        drop(driver);
        if let Some((reply, res)) = reply {
            // Receiver dropped if the caller cancelled its `run_command` future.
            let _ = reply.send(res);
        }
        if next_cmd.is_none() {
            scope_guard.defuse();
            return;
        }
    }
}

/// Enqueues `cmd` onto the port actor in FIFO order, lazily spawning the actor on `port.scope`
/// when idle.
fn enqueue_command<T: Typec>(driver: &Arc<T>, cmd: Command) -> bool {
    let port = driver.typec();
    if port.scope.is_cancelled() {
        return false;
    }
    let mut state = port.state.lock();
    if let Command::TimerExpired { id, .. } = &cmd
        && (!state.runner.timer.has_id(*id) || state.machine.is_disabled())
    {
        return false;
    }
    if state.runner.actor_running {
        state.runner.queue.push_back(cmd);
        return true;
    }
    state.runner.queue.push_back(cmd);
    state.runner.actor_running = true;
    drop(state);

    let weak = Arc::downgrade(driver);
    let scope_weak = weak.clone();
    let scope_guard = Defer::new(move || {
        if let Some(driver) = scope_weak.upgrade() {
            driver.typec().state.lock().reset_on_scope_drop();
        }
    });
    port.scope.spawn(run_actor(weak, scope_guard));
    true
}

/// Runs a cleanup closure on drop unless [`Self::defuse`] is called.
struct Defer<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Defer<F> {
    fn new(f: F) -> Self {
        Self(Some(f))
    }

    fn defuse(mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for Defer<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

#[cfg(not(test))]
fn capture_debounce_gate(_port: &TypecPort) {}

#[cfg(not(test))]
async fn await_debounce_gate((): ()) {}

#[cfg(test)]
impl TimerSlot {
    pub(crate) fn id(&self) -> Option<u64> {
        self.active.as_ref().map(|h| h.id)
    }
}

#[cfg(test)]
fn capture_debounce_gate(port: &TypecPort) -> Option<Arc<futures::lock::Mutex<()>>> {
    port.debounce_gate.get().cloned()
}

#[cfg(test)]
async fn await_debounce_gate(gate: Option<Arc<futures::lock::Mutex<()>>>) {
    if let Some(gate) = gate {
        drop(gate.lock().await);
    }
}
