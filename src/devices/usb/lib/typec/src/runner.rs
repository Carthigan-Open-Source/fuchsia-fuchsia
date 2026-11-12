// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Async transition runner and port state synchronization for [`crate::state::Machine`].

use crate::actor::{CcSampleMode, Command, PortActor, TimerSlot};
use crate::cc::{CcStatus, PowerRole};
use crate::port::DebounceDirection;
use crate::state::{DebounceTimer, Event, Machine, Transition};
use crate::typec::{Typec, TypecExt};
use anyhow::Result;
use fuchsia_async as fasync;
use futures::channel::oneshot;
use std::collections::VecDeque;

impl<T: Typec> PortActor<'_, T> {
    pub(crate) async fn handle_cc_status(
        self,
        mut wake_lease: Option<zx::EventPair>,
        mode: CcSampleMode,
    ) -> Result<()> {
        if self.state().machine.is_disabled() {
            return Ok(());
        }
        let initial_sync = mode == CcSampleMode::InitialSync;

        let cc = self.read_cc_status().await?;
        let (vbus_ready, vbus_err) = if initial_sync {
            let role = {
                let state = self.state();
                if state.machine.is_disabled() {
                    return Ok(());
                }
                state.machine.initial_vbus_role(cc)
            };
            match self.is_vbus_ready(role).await {
                Ok(ready) => (ready, None),
                // Fall back to `vbus_ready = false` so a static partner still enters `AttachWait`
                // (`tCCDebounce`) instead of staying stranded in `Unattached`.
                Err(e) => {
                    log::warn!(
                        "Failed to read VBUS status during initial sync; debouncing attach: {e:?}"
                    );
                    (false, Some(e))
                }
            }
        } else {
            (false, None)
        };

        let transition = {
            let mut state = self.state();
            if state.machine.is_disabled() {
                return Ok(());
            }
            if initial_sync {
                state.transition_initial(cc, vbus_ready)
            } else {
                state.transition(Event::CcChanged(cc))
            }
        };
        let res = self.execute_transition(transition, &mut wake_lease, true).await;
        match vbus_err {
            Some(e) => Err(e),
            None => res,
        }
    }

    pub(crate) async fn handle_vbus_change(
        self,
        mut wake_lease: Option<zx::EventPair>,
    ) -> Result<()> {
        let target = {
            let state = self.state();
            if state.machine.is_disabled() {
                return Ok(());
            }
            state.machine.vbus_change_target()
        };

        // Qualify a pending attach or detect Sink VBUS loss.
        if let Some(target) = target
            && self.is_vbus_ready(Some(target.role)).await? == target.expect_ready
        {
            let (cc, cc_err) = match self.read_cc_status().await {
                Ok(cc) => (cc, None),
                // VBUS loss detaches a Sink whatever CC reads (R2.5 §4.5.2.2.5.2), so an
                // unreadable CC must not keep it attached.
                Err(e) if !target.expect_ready => {
                    log::warn!("Failed to read CC status on Sink VBUS loss; detaching: {e:?}");
                    (CcStatus::default(), Some(e))
                }
                Err(e) => return Err(e),
            };
            let transition = {
                let mut state = self.state();
                if state.machine.is_disabled() {
                    return Ok(());
                }
                state.transition(Event::VbusChanged { cc, vbus_ready: target.expect_ready })
            };
            let res = self.execute_transition(transition, &mut wake_lease, true).await;
            return match cc_err {
                Some(e) => Err(e),
                None => res,
            };
        }
        Ok(())
    }

    pub(crate) async fn handle_timer_expired(self, id: u64, allow_recovery: bool) {
        let (mut lease, timer_kind) = {
            let mut state = self.state();
            let Some(lease) = state.runner.timer.take_if_id(id) else {
                return;
            };
            if state.machine.is_disabled() {
                return;
            }
            (lease, state.machine.debounce_timer())
        };

        let cc_res = if timer_kind == Some(DebounceTimer::RpValueChange) {
            retry_once("read CC status after Sink Rp debounce", || self.read_cc_status()).await
        } else {
            self.read_cc_status().await
        };
        let cc = match cc_res {
            Ok(cc) => cc,
            Err(e) if timer_kind == Some(DebounceTimer::CcAttach) => {
                self.handle_attach_debounce_read_error(allow_recovery, &mut lease, "CC", e).await;
                return;
            }
            Err(e) if timer_kind == Some(DebounceTimer::RpValueChange) => {
                log::warn!("Failed to read CC status after Sink Rp debounce retry: {e:?}");
                let transition = self.state().settle_rp_debounce_read_error();
                // Settling a Sink `Rp` window only yields `Absorbed`, `Uncommitted`, or
                // `SinkRpChanged`.
                let _ = self.execute_transition(transition, &mut lease, true).await;
                return;
            }
            Err(e) => {
                log::warn!(
                    "Failed to read CC status after disconnect debounce; treating as Open: {e:?}"
                );
                CcStatus::default()
            }
        };

        let vbus_role = {
            let state = self.state();
            if state.machine.is_disabled() {
                return;
            }
            state.machine.attach_debounce_vbus_role(cc)
        };
        let vbus_ready = match self.is_vbus_ready(vbus_role).await {
            Ok(v) => v,
            Err(e) => {
                self.handle_attach_debounce_read_error(allow_recovery, &mut lease, "VBUS", e).await;
                return;
            }
        };

        let transition = {
            let mut state = self.state();
            if state.machine.is_disabled() {
                return;
            }
            state.transition(Event::DebounceExpired { cc, vbus_ready })
        };
        // Background timer callbacks log and roll back errors inside `execute_transition`.
        let _ = self.execute_transition(transition, &mut lease, true).await;
    }

    /// Recovers from a transient I2C/SPMI read error at the end of `tCCDebounce` by returning to
    /// `Unattached` (`on_unattached`) and, when `allow_recovery` is `true`, performing at most one
    /// follow-up `read_cc_status()` check so a still-asserted static partner re-enters
    /// `AttachWait`.
    async fn handle_attach_debounce_read_error(
        self,
        allow_recovery: bool,
        lease: &mut Option<zx::EventPair>,
        what: &str,
        err: anyhow::Error,
    ) {
        {
            let mut state = self.state();
            if state.machine.is_disabled() {
                return;
            }
            log::error!("Failed to check {what} status after attach debounce: {err:?}");
            state.cancel_debounce();
        }
        // Resampling from `Unattached` only enters `AttachWait`, so no partner callback can fail.
        let _ = self
            .execute_transition(
                Transition::Unattached { detached: false, resample_cc: allow_recovery },
                lease,
                false,
            )
            .await;
    }

    /// Re-samples `CC_STATUS` once after `Unattached` handling so a partner still presenting its
    /// termination re-enters `AttachWait`.
    async fn resample_cc_in_unattached(self) -> Option<Transition> {
        if self.is_disabled() {
            return None;
        }
        match self.read_cc_status().await {
            Ok(cc) => {
                let transition = {
                    let mut state = self.state();
                    if state.machine.is_disabled() {
                        return None;
                    }
                    state.transition(Event::CcChanged(cc))
                };
                // `Unattached` handling already ran; only follow up when a partner entered
                // `AttachWait`.
                (!matches!(transition, Transition::Absorbed | Transition::Unattached { .. }))
                    .then_some(transition)
            }
            Err(e) => {
                log::warn!("Failed to re-sample CC status in Unattached: {e:?}");
                None
            }
        }
    }

    /// Samples the driver VBUS predicate required to qualify an attach in `role` (`is_vbus_safe0v`
    /// for [`PowerRole::Source`], `is_vbus_present` for [`PowerRole::Sink`]).
    async fn is_vbus_ready(self, role: Option<PowerRole>) -> Result<bool> {
        match role {
            Some(PowerRole::Source) => self.is_vbus_safe0v().await,
            Some(PowerRole::Sink) => self.is_vbus_present().await,
            None => Ok(false),
        }
    }

    /// Applies `transition` on the actor: dispatches hardware callbacks and arms any debounce
    /// timer requested by [`crate::state::Machine::debounce_timer`].
    ///
    /// On the background timer path, callback errors are logged and rolled back internally; caller
    /// paths receive the error through [`Result`].
    async fn execute_transition(
        self,
        mut transition: Transition,
        wake_lease: &mut Option<zx::EventPair>,
        allow_recovery: bool,
    ) -> Result<()> {
        if transition == Transition::Absorbed {
            return Ok(());
        }
        let mut attach_res = Ok(());

        loop {
            match transition {
                Transition::Absorbed | Transition::Uncommitted => {}
                Transition::Unattached { detached, resample_cc } => {
                    if detached {
                        self.on_partner_detached(wake_lease.as_ref()).await;
                        let mut state = self.state();
                        state.runner.committed_callback = None;
                        if state.machine.is_disabled() {
                            return attach_res;
                        }
                    }
                    if !self.is_disabled() {
                        self.on_unattached().await;
                    }
                    if resample_cc
                        && let Some(next_transition) = self.resample_cc_in_unattached().await
                    {
                        transition = next_transition;
                        continue;
                    }
                }
                Transition::Attached(role) => {
                    if let Err(e) = self.on_partner_attached(role, wake_lease.as_ref()).await {
                        log::error!("{role:?} attach failed: {e:?}");
                        attach_res = Err(e);
                        // Hold the partner in `AttachWait` instead of retrying a failing attach
                        // callback, keeping the port idle until CC terminations change (R2.5
                        // §4.5.2.2.4.2, §4.5.2.2.8.2).
                        self.state().hold_failed_attach(role);
                    } else {
                        let mut state = self.state();
                        state.with_machine(|m| m.record_attached());
                        state.runner.committed_callback = None;
                    }
                }
                Transition::SinkRpChanged(rp) => {
                    self.on_sink_rp_changed(rp, wake_lease.as_ref()).await;
                }
            }
            self.arm_debounce_timer(wake_lease, allow_recovery);
            return attach_res;
        }
    }
}

/// Runs `op`, logging at `warn!` and retrying once if the first attempt fails.
async fn retry_once<T, Fut>(action: &str, mut op: impl FnMut() -> Fut) -> Result<T>
where
    Fut: std::future::Future<Output = Result<T>> + Send,
{
    match op().await {
        Ok(val) => Ok(val),
        Err(err) => {
            log::warn!("Failed to {action}; retrying once: {err:?}");
            op().await
        }
    }
}

/// Async runner and debounce state paired with [`crate::state::Machine`] inside [`PortState`].
pub(crate) struct RunnerState {
    /// Sleeping debounce timer slot on `port.scope`.
    pub(crate) timer: TimerSlot,
    /// Direction of an in-flight committed `on_partner_attached` or `on_partner_detached` callback.
    pub(crate) committed_callback: Option<DebounceDirection>,
    /// Whether the sequential actor task is currently running on `port.scope`.
    pub(crate) actor_running: bool,
    /// Pending actor commands executed in FIFO order on `port.scope`.
    pub(crate) queue: VecDeque<Command>,
    /// Test-only [`TypecExt::wait_for_debounce`] waiters woken once [`PortState::is_busy`] becomes
    /// `false`; kept un-gated so downstream driver unit tests can link the standard crate target.
    idle_waiters: Vec<oneshot::Sender<()>>,
}

impl RunnerState {
    pub(crate) const fn new() -> Self {
        Self {
            timer: TimerSlot::new(),
            committed_callback: None,
            actor_running: false,
            queue: VecDeque::new(),
            idle_waiters: Vec::new(),
        }
    }
}

/// Synchronized state of a [`crate::TypecPort`]: [`Machine`] paired with its async [`RunnerState`].
pub(crate) struct PortState {
    pub(crate) machine: Machine,
    pub(crate) runner: RunnerState,
}

impl PortState {
    pub(crate) const fn new() -> Self {
        Self { machine: Machine::new(), runner: RunnerState::new() }
    }

    /// Mutates [`Self::machine`] and stamps `telemetry.last_updated_time` from the executor's boot
    /// clock whenever [`crate::TypecState`] changes.
    fn with_machine<R>(&mut self, f: impl FnOnce(&mut Machine) -> R) -> R {
        let prev = self.machine.typec_state();
        let out = f(&mut self.machine);
        if self.machine.typec_state() != prev {
            self.machine.telemetry.last_updated_time = fasync::BootInstant::now().into_zx();
        }
        out
    }

    /// Returns whether a debounce timer or async operation is currently in flight.
    pub(crate) fn is_busy(&self) -> bool {
        self.runner.timer.is_active() || self.runner.actor_running
    }

    /// Names the sleeping timer, for Inspect: an attach, `AttachWait.SNK` exit, disconnect, or
    /// Sink `Rp` change debounce.
    pub(crate) fn pending_timer(&self) -> &'static str {
        if self.runner.timer.is_active() {
            self.machine.debounce_timer().map_or("none", DebounceTimer::as_str)
        } else {
            "none"
        }
    }

    /// Returns the [`DebounceDirection`] of an attach or disconnect debounce in flight: a sleeping
    /// timer, pending uncommitted work, or a committed callback (`None` during a Sink
    /// `tRpValueChange` window).
    pub(crate) fn active_direction(&self) -> Option<DebounceDirection> {
        if !self.is_busy() {
            return None;
        }
        self.runner.committed_callback.or_else(|| self.machine.uncommitted_debounce_direction())
    }

    /// Cancels any uncommitted attach, disconnect, or Sink `Rp` change debounce.
    fn cancel_debounce(&mut self) {
        self.with_machine(|m| m.cancel_debounce());
        self.cancel_timer();
    }

    /// Enables or disables the port and cancels any uncommitted debounce timer.
    #[cfg(test)]
    pub(crate) fn set_disabled(&mut self, disabled: bool) {
        if self.with_machine(|m| m.set_disabled(disabled)) {
            self.cancel_timer();
        }
    }

    /// Resets the port to disconnected (`disabled` flag preserved) and cancels any uncommitted
    /// debounce timer.
    #[cfg(test)]
    pub(crate) fn reset_to_disconnected(&mut self) {
        self.with_machine(|m| m.reset_to_disconnected());
        self.cancel_timer();
    }

    /// Registers a waiter woken once [`Self::is_busy`] becomes `false`.
    pub(crate) fn register_idle_waiter(&mut self) -> Option<oneshot::Receiver<()>> {
        if self.is_busy() {
            self.runner.idle_waiters.retain(|tx| !tx.is_canceled());
            let (tx, rx) = oneshot::channel();
            self.runner.idle_waiters.push(tx);
            Some(rx)
        } else {
            None
        }
    }

    fn wake_if_idle(&mut self) {
        if !self.is_busy() {
            for waiter in self.runner.idle_waiters.drain(..) {
                let _ = waiter.send(());
            }
        }
    }

    /// Cancels and drops any sleeping debounce timer.
    pub(crate) fn cancel_timer(&mut self) {
        self.runner.timer.clear();
        self.wake_if_idle();
    }

    /// Pops the next pending [`Command`], or retires `actor_running` and wakes idle waiters when
    /// the queue has drained.
    pub(crate) fn pop_or_retire_actor(&mut self) -> Option<Command> {
        let next = self.runner.queue.pop_front();
        if next.is_none() {
            self.runner.actor_running = false;
            self.runner.committed_callback = None;
            self.wake_if_idle();
        }
        next
    }

    /// Resets runner state (rolling back any uncommitted attach callback) and wakes idle waiters
    /// when `port.scope` drops the actor task.
    pub(crate) fn reset_on_scope_drop(&mut self) {
        if self.runner.committed_callback == Some(DebounceDirection::Attach) {
            self.machine.reset_to_disconnected();
        }
        self.runner.actor_running = false;
        self.runner.queue.clear();
        self.runner.timer.clear();
        self.runner.committed_callback = None;
        self.wake_if_idle();
    }

    /// Clears `RunnerState::timer` and wakes idle waiters if `port.scope` drops or aborts the
    /// sleeping timer future before it enqueues [`Command::TimerExpired`].
    pub(crate) fn clear_timer_if_id(&mut self, id: u64) {
        if self.runner.timer.take_if_id(id).is_some() {
            self.wake_if_idle();
        }
    }

    /// Applies the timer cancellation and committed-callback state changes for `transition` under
    /// the same lock acquisition as the state machine transition.
    fn apply_transition(&mut self, transition: Transition) -> Transition {
        if transition == Transition::Absorbed {
            return Transition::Absorbed;
        }
        self.cancel_timer();
        match transition {
            Transition::Attached(_) => {
                self.runner.committed_callback = Some(DebounceDirection::Attach);
            }
            Transition::Unattached { detached: true, .. } => {
                self.runner.committed_callback = Some(DebounceDirection::Disconnect);
            }
            Transition::Absorbed
            | Transition::Uncommitted
            | Transition::SinkRpChanged(_)
            | Transition::Unattached { detached: false, .. } => {}
        }
        transition
    }

    /// Transitions [`Self::machine`] on `event` and atomically prepares [`Self::runner`].
    fn transition(&mut self, event: Event) -> Transition {
        let outcome = self.with_machine(|m| m.transition(event));
        self.apply_transition(outcome)
    }

    /// Runs [`crate::state::Machine::transition_initial`] and atomically prepares [`Self::runner`].
    fn transition_initial(&mut self, cc: CcStatus, vbus_ready: bool) -> Transition {
        let outcome = self.with_machine(|m| m.transition_initial(cc, vbus_ready));
        self.apply_transition(outcome)
    }

    /// Settles a persistent `tRpValueChange` expiry read error in [`Self::machine`] and atomically
    /// updates [`Self::runner`].
    fn settle_rp_debounce_read_error(&mut self) -> Transition {
        let outcome = self.with_machine(|m| m.settle_rp_debounce_read_error());
        self.apply_transition(outcome)
    }

    /// Holds a partner whose attach callbacks failed in `AttachWait` until its CC terminations
    /// change.
    fn hold_failed_attach(&mut self, role: PowerRole) {
        self.runner.committed_callback = None;
        if self.with_machine(|m| m.hold_failed_attach(role)) {
            self.cancel_timer();
        }
    }
}
