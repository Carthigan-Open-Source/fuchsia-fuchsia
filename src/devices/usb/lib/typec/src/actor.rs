// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single-task actor driving [`TypecPort`] policy, timers, and serialized controller access.

use crate::cc::PowerRole;
use crate::error::{Error, Result};
use crate::port::{PortType, TypecConfig, TypecInspectSnapshot, TypecStatus};
use crate::timer::{EnableStatus, TimerOutcome};
use crate::{PendingTimer, PortController, Typec, TypecPort};
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use futures::channel::{mpsc, oneshot};
use futures::{FutureExt, StreamExt};
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

enum CommandKind {
    CcStatus(Option<zx::EventPair>, oneshot::Sender<Result<()>>),
    SyncInitialState(Option<zx::EventPair>, oneshot::Sender<Result<()>>),
    VbusChange(Option<zx::EventPair>, oneshot::Sender<Result<()>>),
    RefreshRoleControl(oneshot::Sender<Result<()>>),
    SetPortType(PortType, Option<zx::EventPair>, oneshot::Sender<Result<()>>),
    VbusFault(Option<zx::EventPair>, oneshot::Sender<Result<()>>),
    VconnFault(Option<zx::EventPair>, oneshot::Sender<Result<()>>),
    SourceSupplyLost(Option<zx::EventPair>, oneshot::Sender<Result<()>>),
    RetrySourceAttach(Option<zx::EventPair>, oneshot::Sender<Result<()>>),
    SetEnabled {
        enabled: bool,
        wake_lease: Option<zx::EventPair>,
        reply: oneshot::Sender<Result<()>>,
    },
    RecoverFromReset(Option<zx::EventPair>, oneshot::Sender<Result<()>>),
    SampleAttachableRole(oneshot::Sender<Result<Option<PowerRole>>>),
}

struct Command {
    kind: CommandKind,
    enqueued_at: fasync::BootInstant,
}

#[cfg(test)]
type MutateFn = Box<dyn FnOnce(&mut crate::runner::PortState) + Send>;

enum PortMessage {
    Command(Command),
    WaitIdle(oneshot::Sender<()>),
    #[cfg(test)]
    Mutate(MutateFn, oneshot::Sender<()>),
}

struct SharedState {
    inspect: TypecInspectSnapshot,
    turn_active: bool,
    queued_messages: usize,
}

impl SharedState {
    fn status(&self) -> TypecStatus {
        let mut status = self.inspect.status();
        status.busy |= self.turn_active || self.queued_messages > 0;
        status
    }
}

struct ActiveTurn<'a> {
    shared: &'a Mutex<SharedState>,
}

impl<'a> ActiveTurn<'a> {
    fn start(shared: &'a Mutex<SharedState>, dequeued: usize) -> Self {
        {
            let mut s = shared.lock();
            s.queued_messages = s.queued_messages.saturating_sub(dequeued);
            s.turn_active = true;
        }
        Self { shared }
    }
}

impl Drop for ActiveTurn<'_> {
    fn drop(&mut self) {
        self.shared.lock().turn_active = false;
    }
}

fn spawn_actor_inner<C: PortController + Typec + 'static>(
    scope: &fasync::ScopeHandle,
    typec: TypecPort,
    controller: C,
    #[cfg(test)] timer_gate: crate::tests::fixture::TimerGate,
) -> PortHandle<C> {
    let shared = Arc::new(Mutex::new(SharedState {
        inspect: typec.inspect_snapshot(),
        turn_active: false,
        queued_messages: 0,
    }));
    let shared_for_publish = Arc::clone(&shared);
    let typec = typec.with_snapshot_observer(move |inspect| {
        shared_for_publish.lock().inspect = inspect;
    });
    let (tx, rx) = mpsc::unbounded();
    let actor = PortActor {
        typec,
        controller,
        shared: Arc::clone(&shared),
        rx,
        cmds: VecDeque::new(),
        #[cfg(test)]
        mutates: VecDeque::new(),
        idle_waiters: Vec::new(),
        enable_waiters: Vec::new(),
        rx_closed: false,
        #[cfg(test)]
        timer_gate,
    };
    scope.spawn(actor.run());

    PortHandle { tx, shared, _controller: PhantomData }
}

/// Spawns a single-task actor driving [`TypecPort`] and `controller` on `scope`, returning a
/// [`PortHandle`].
///
/// # Lifecycle Rules
///
/// - **No reentrant actor calls:** `PortController` and `Typec` callbacks execute sequentially on
///   this task. Awaiting any [`PortHandle`] command method from inside a callback on the same port
///   deadlocks the actor, and holding a cloned [`PortHandle`] inside `controller` keeps the command
///   channel open so the actor never exits on its own.
/// - **Shutdown & hardware power paths:** Dropping all [`PortHandle`] clones drains already-queued
///   commands and exits the actor without waiting for armed timers (closing the channel drops
///   abandoned timer wake leases), while cancelling `scope` stops the task mid-await. Neither turns
///   off VBUS/VCONN or forces CC open; await `handle.set_enabled(false, lease)` before dropping the
///   last handle for a clean hardware shutdown.
pub fn spawn_port<C: PortController + Typec + 'static>(
    scope: &fasync::ScopeHandle,
    config: TypecConfig,
    controller: C,
) -> PortHandle<C> {
    let typec = TypecPort::new(config);
    spawn_actor_inner(
        scope,
        typec,
        controller,
        #[cfg(test)]
        crate::tests::fixture::TimerGate::default(),
    )
}

#[cfg(test)]
pub(crate) fn spawn_test_port_actor<C: PortController + Typec + 'static>(
    scope: &fasync::ScopeHandle,
    config: TypecConfig,
    controller: C,
    timer_gate: crate::tests::fixture::TimerGate,
    make_observer: impl FnOnce(
        &crate::runner::PortState,
    ) -> Box<dyn FnMut(&crate::runner::PortState) + Send>,
) -> PortHandle<C> {
    let mut typec = TypecPort::new(config);
    let observer = make_observer(&typec.state);
    typec.set_test_observer(observer);
    spawn_actor_inner(scope, typec, controller, timer_gate)
}

/// Handle to a single-task Type-C port actor started by [`spawn_port`].
///
/// Command methods enqueue eagerly on the synchronous call before the returned future is polled
/// (dropping the future does not cancel execution) and run sequentially in FIFO order, with due
/// timers prioritized ahead of commands enqueued after a timer's deadline. Calls after the actor
/// stops drop any passed `wake_lease` synchronously and resolve to [`Error::ActorClosed`].
pub struct PortHandle<C> {
    tx: mpsc::UnboundedSender<PortMessage>,
    shared: Arc<Mutex<SharedState>>,
    _controller: PhantomData<fn() -> C>,
}

impl<C> Clone for PortHandle<C> {
    fn clone(&self) -> Self {
        Self { tx: self.tx.clone(), shared: Arc::clone(&self.shared), _controller: PhantomData }
    }
}

impl<C> fmt::Debug for PortHandle<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortHandle").field("status", &self.status()).finish_non_exhaustive()
    }
}

impl<C> PortHandle<C> {
    /// Returns an immutable [`TypecStatus`] snapshot of the port's operational state.
    ///
    /// `status().busy` reflects in-flight actor turns and pending queue depth and is cleared
    /// before waking callers on completed commands.
    pub fn status(&self) -> TypecStatus {
        self.shared.lock().status()
    }

    /// Records the port's last published Type-C state and telemetry properties onto `node`.
    pub fn record_typec_inspect(&self, node: &fuchsia_inspect::Node) {
        let snapshot = self.shared.lock().inspect;
        snapshot.record(node);
    }
}

impl<C: 'static> PortHandle<C> {
    fn enqueue(&self, msg: PortMessage) -> Result<()> {
        let res = {
            // Hold `shared` across `unbounded_send` so `queued_messages` increments before the
            // actor's `ActiveTurn::start` can decrement it.
            let mut shared = self.shared.lock();
            let res = self.tx.unbounded_send(msg);
            if res.is_ok() {
                shared.queued_messages += 1;
            }
            res
        };
        // Drop any failed `TrySendError` (and its wake lease) after releasing `shared`.
        res.map_err(|_| Error::ActorClosed)
    }

    fn send_cmd<R: Send + 'static>(
        &self,
        make_kind: impl FnOnce(oneshot::Sender<Result<R>>) -> CommandKind,
    ) -> impl Future<Output = Result<R>> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let queued = self.enqueue(PortMessage::Command(Command {
            kind: make_kind(tx),
            enqueued_at: fasync::BootInstant::now(),
        }));
        async move {
            queued?;
            rx.await.unwrap_or(Err(Error::ActorClosed))
        }
    }

    #[cfg(test)]
    pub(crate) fn test_mutate(
        &self,
        f: impl FnOnce(&mut crate::runner::PortState) + Send + 'static,
    ) -> impl Future<Output = ()> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let queued = self.enqueue(PortMessage::Mutate(Box::new(f), tx));
        async move {
            assert!(queued.is_ok(), "TypecPort test actor stopped before test_mutate");
            assert!(rx.await.is_ok(), "TypecPort test actor stopped during test_mutate");
        }
    }

    /// Processes a hardware CC-status change; see [`TypecPort::handle_cc_status`].
    pub fn handle_cc_status(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::CcStatus(wake_lease, reply))
    }

    /// Synchronizes initial port state at startup; see [`TypecPort::sync_initial_state`].
    pub fn sync_initial_state(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::SyncInitialState(wake_lease, reply))
    }

    /// Processes a VBUS status change; see [`TypecPort::handle_vbus_change`].
    pub fn handle_vbus_change(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::VbusChange(wake_lease, reply))
    }

    /// Reads `ROLE_CONTROL` from hardware on the actor; see [`TypecPort::refresh_role_control`].
    pub fn refresh_role_control(&self) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(CommandKind::RefreshRoleControl)
    }

    /// Updates [`PortType`] on the port actor; see [`TypecPort::set_port_type`].
    pub fn set_port_type(
        &self,
        port_type: PortType,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::SetPortType(port_type, wake_lease, reply))
    }

    /// Handles a VBUS fault; see [`TypecPort::handle_vbus_fault`].
    pub fn handle_vbus_fault(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::VbusFault(wake_lease, reply))
    }

    /// Handles a VCONN fault; see [`TypecPort::handle_vconn_fault`].
    pub fn handle_vconn_fault(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::VconnFault(wake_lease, reply))
    }

    /// Enables (`true`) or disables (`false`) port CC terminations on the port actor; see
    /// [`TypecPort::set_enabled`].
    ///
    /// Unlike [`TypecPort::set_enabled`], `set_enabled(true, ..)` waits for any remaining
    /// `tErrorRecovery` hold to elapse before completing (`Ok(())`), or resolves with
    /// [`Error::EnableCancelled`] if `set_enabled(false, ..)` intervenes, [`Error::ActorClosed`] if
    /// the actor shuts down first, or [`Error::Driver`] / [`Error::SourceStuck`] if enabling fails.
    pub fn set_enabled(
        &self,
        enabled: bool,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let queued = self.enqueue(PortMessage::Command(Command {
            kind: CommandKind::SetEnabled { enabled, wake_lease, reply: tx },
            enqueued_at: fasync::BootInstant::now(),
        }));
        // Keep the command channel open while enabling so a caller waiting on `EnableHold` does
        // not let the actor exit early when it holds the last `PortHandle`.
        let keep_alive = (enabled && queued.is_ok()).then(|| self.clone());
        async move {
            queued?;
            let res = rx.await.unwrap_or(Err(Error::ActorClosed));
            drop(keep_alive);
            res
        }
    }

    /// Recovers from a controller reset; see [`TypecPort::recover_from_reset`].
    pub fn recover_from_reset(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::RecoverFromReset(wake_lease, reply))
    }

    /// Handles loss of the external Source VBUS supply; see [`TypecPort::handle_source_supply_lost`].
    pub fn handle_source_supply_lost(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::SourceSupplyLost(wake_lease, reply))
    }

    /// Retries a held Source attach once supply is available; see [`TypecPort::retry_source_attach`].
    pub fn retry_source_attach(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::RetrySourceAttach(wake_lease, reply))
    }

    /// Samples instantaneous attachable [`PowerRole`]; see [`TypecPort::sample_attachable_role`].
    pub fn sample_attachable_role(
        &self,
    ) -> impl Future<Output = Result<Option<PowerRole>>> + Send + 'static {
        self.send_cmd(CommandKind::SampleAttachableRole)
    }
}

/// Test synchronization helpers for [`PortHandle`].
pub mod testing {
    use super::{PortHandle, PortMessage, oneshot};
    use std::future::Future;

    /// Synchronization helpers for tests driving [`PortHandle`].
    pub trait PortTestExt {
        /// Waits until the port has no queued messages, active turn, or active debounce timer.
        fn wait_for_debounce(&self) -> impl Future<Output = ()> + Send;
    }

    impl<C: 'static> PortTestExt for PortHandle<C> {
        fn wait_for_debounce(&self) -> impl Future<Output = ()> + Send {
            let (tx, rx) = oneshot::channel();
            // Bypass `enqueue` intentionally so test synchronization does not inflate
            // `queued_messages` or `status().busy`.
            let queued = self.tx.unbounded_send(PortMessage::WaitIdle(tx)).is_ok();
            async move {
                if queued {
                    let _ = rx.await;
                }
            }
        }
    }
}

struct PortActor<C> {
    typec: TypecPort,
    controller: C,
    shared: Arc<Mutex<SharedState>>,
    rx: mpsc::UnboundedReceiver<PortMessage>,
    cmds: VecDeque<Command>,
    #[cfg(test)]
    mutates: VecDeque<(MutateFn, oneshot::Sender<()>)>,
    idle_waiters: Vec<oneshot::Sender<()>>,
    enable_waiters: Vec<oneshot::Sender<Result<()>>>,
    rx_closed: bool,
    #[cfg(test)]
    timer_gate: crate::tests::fixture::TimerGate,
}

impl<C> Drop for PortActor<C> {
    fn drop(&mut self) {
        let mut shared = self.shared.lock();
        self.rx.close();
        shared.queued_messages = 0;
    }
}

fn finish_command<T>(turn: ActiveTurn<'_>, reply: oneshot::Sender<T>, res: T) {
    drop(turn);
    let _ = reply.send(res);
}

impl<C: PortController + Typec + 'static> PortActor<C> {
    fn push_message(&mut self, msg: PortMessage) {
        match msg {
            PortMessage::Command(cmd) => self.cmds.push_back(cmd),
            PortMessage::WaitIdle(tx) => {
                self.idle_waiters.retain(|w| !w.is_canceled());
                self.idle_waiters.push(tx);
            }
            #[cfg(test)]
            PortMessage::Mutate(f, tx) => self.mutates.push_back((f, tx)),
        }
    }

    fn drain_channel(&mut self) {
        if self.rx_closed {
            return;
        }
        loop {
            match self.rx.try_recv() {
                Ok(msg) => self.push_message(msg),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Closed) => {
                    self.rx_closed = true;
                    break;
                }
            }
        }
    }

    #[cfg(test)]
    fn run_mutate(&mut self, mutate: MutateFn, reply: oneshot::Sender<()>) {
        let turn = ActiveTurn::start(&self.shared, 1);
        self.typec.begin_turn();
        mutate(&mut self.typec.state);
        self.typec.finish_turn();
        finish_command(turn, reply, ());
    }

    async fn run_command(&mut self, cmd: Command) {
        let turn = ActiveTurn::start(&self.shared, 1);
        match cmd.kind {
            CommandKind::CcStatus(lease, reply) => {
                let res = self.typec.handle_cc_status(&mut self.controller, lease.as_ref()).await;
                finish_command(turn, reply, res);
            }
            CommandKind::SyncInitialState(lease, reply) => {
                let res = self.typec.sync_initial_state(&mut self.controller, lease.as_ref()).await;
                finish_command(turn, reply, res);
            }
            CommandKind::VbusChange(lease, reply) => {
                let res = self.typec.handle_vbus_change(&mut self.controller, lease.as_ref()).await;
                finish_command(turn, reply, res);
            }
            CommandKind::RefreshRoleControl(reply) => {
                let res = self.typec.refresh_role_control(&mut self.controller).await;
                finish_command(turn, reply, res);
            }
            CommandKind::SetPortType(pt, lease, reply) => {
                let res = self.typec.set_port_type(&mut self.controller, pt, lease.as_ref()).await;
                finish_command(turn, reply, res);
            }
            CommandKind::VbusFault(lease, reply) => {
                let res = self.typec.handle_vbus_fault(&mut self.controller, lease.as_ref()).await;
                finish_command(turn, reply, res);
            }
            CommandKind::VconnFault(lease, reply) => {
                let res = self.typec.handle_vconn_fault(&mut self.controller, lease.as_ref()).await;
                finish_command(turn, reply, res);
            }
            CommandKind::SourceSupplyLost(lease, reply) => {
                let res = self
                    .typec
                    .handle_source_supply_lost(&mut self.controller, lease.as_ref())
                    .await;
                finish_command(turn, reply, res);
            }
            CommandKind::RetrySourceAttach(lease, reply) => {
                let res =
                    self.typec.retry_source_attach(&mut self.controller, lease.as_ref()).await;
                finish_command(turn, reply, res);
            }
            CommandKind::SetEnabled { enabled, wake_lease, reply } => {
                let res = self
                    .typec
                    .set_enabled(&mut self.controller, enabled, wake_lease.as_ref())
                    .await;
                drop(turn);
                if enabled {
                    match res {
                        Ok(EnableStatus::Holding) => {
                            self.enable_waiters.retain(|w| !w.is_canceled());
                            self.enable_waiters.push(reply);
                        }
                        Ok(EnableStatus::Complete) => {
                            self.finish_enable_waiters(Ok(()), Some(reply));
                        }
                        Err(err) => {
                            self.finish_enable_waiters(Err(err), Some(reply));
                        }
                    }
                } else {
                    self.finish_enable_waiters(Err(Error::EnableCancelled), None);
                    let _ = reply.send(res.map(|_| ()));
                }
            }
            CommandKind::RecoverFromReset(lease, reply) => {
                let res = self.typec.recover_from_reset(&mut self.controller, lease.as_ref()).await;
                finish_command(turn, reply, res);
            }
            CommandKind::SampleAttachableRole(reply) => {
                let res = self.typec.sample_attachable_role(&mut self.controller).await;
                finish_command(turn, reply, res);
            }
        }
    }

    fn finish_enable_waiters(
        &mut self,
        res: Result<()>,
        extra: Option<oneshot::Sender<Result<()>>>,
    ) {
        match res {
            Ok(()) => {
                for tx in self.enable_waiters.drain(..).chain(extra) {
                    let _ = tx.send(Ok(()));
                }
            }
            Err(err) => {
                let last = match extra {
                    Some(tx) => tx,
                    None => match self.enable_waiters.pop() {
                        Some(tx) => tx,
                        None => return,
                    },
                };
                for tx in self.enable_waiters.drain(..) {
                    let _ = tx.send(Err(err.clone_error()));
                }
                let _ = last.send(Err(err));
            }
        }
    }

    async fn run_timer(&mut self, timer: PendingTimer) {
        let outcome = {
            let _turn = ActiveTurn::start(&self.shared, 0);
            self.typec.run_timer(&mut self.controller, timer).await
        };
        if let Some(TimerOutcome::EnableCompleted(res)) = outcome {
            self.finish_enable_waiters(res, None);
        }
    }

    fn next_due_timer(&mut self, at: fasync::BootInstant) -> Option<PendingTimer> {
        #[cfg(test)]
        {
            self.timer_gate.next_due_timer(&mut self.typec, at)
        }
        #[cfg(not(test))]
        {
            self.typec.next_due_timer(at)
        }
    }

    async fn run(mut self) {
        loop {
            self.drain_channel();
            #[cfg(test)]
            if let Some((mutate, reply)) = self.mutates.pop_front() {
                self.run_mutate(mutate, reply);
                continue;
            }
            if let Some(cmd) = self.cmds.front() {
                if let Some(timer) = self.next_due_timer(cmd.enqueued_at) {
                    self.run_timer(timer).await;
                } else if let Some(cmd) = self.cmds.pop_front() {
                    self.run_command(cmd).await;
                }
                continue;
            }
            if let Some(timer) = self.next_due_timer(fasync::BootInstant::now()) {
                self.run_timer(timer).await;
                continue;
            }
            if !self.idle_waiters.is_empty() && !self.typec.status().busy {
                for tx in self.idle_waiters.drain(..) {
                    let _ = tx.send(());
                }
            }
            if self.rx_closed {
                break;
            }
            futures::select_biased! {
                msg = self.rx.next() => match msg {
                    Some(msg) => self.push_message(msg),
                    None => self.rx_closed = true,
                },
                timer = wait_next_actor_timer(
                    &mut self.typec,
                    #[cfg(test)]
                    &self.timer_gate,
                ).fuse() => {
                    self.run_timer(timer).await;
                }
            }
        }
    }
}

async fn wait_next_actor_timer(
    typec: &mut TypecPort,
    #[cfg(test)] timer_gate: &crate::tests::fixture::TimerGate,
) -> PendingTimer {
    #[cfg(test)]
    {
        timer_gate.wait_next_timer(typec).await
    }
    #[cfg(not(test))]
    {
        typec.wait_next_timer().await
    }
}
