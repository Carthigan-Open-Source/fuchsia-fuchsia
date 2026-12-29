// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single-task actor driving [`TypecPort`] policy, timers, and serialized controller access.

use crate::cc::PowerRole;
use crate::engine::{CcSampleMode, UnitAction};
use crate::error::{Error, Result};
use crate::inspect::{ActiveTurn, ActorTelemetry, record_actor};
use crate::port::{PortType, TypecConfig, TypecInspectSnapshot, TypecStatus};
use crate::timer::{EnableStatus, wait_deadline};
use crate::{PendingTimer, PortController, Typec, TypecPort};
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use futures::channel::{mpsc, oneshot};
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use log::{error, warn};
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

// Exceeds USB Type-C debounce windows (tPDDebounce 10-20ms, tErrorRecovery 25ms) while
// tolerating normal synchronous bus transactions.
const SLOW_TURN_WARN_THRESHOLD: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(50);

#[derive(Clone, Copy)]
enum TurnKind {
    Irq,
    Command,
    Timer,
    Aux,
    Controller,
}

impl TurnKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Irq => "irq",
            Self::Command => "command",
            Self::Timer => "timer",
            Self::Aux => "aux",
            Self::Controller => "controller",
        }
    }
}

enum CommandKind {
    Unit {
        action: UnitAction,
        wake_lease: Option<zx::EventPair>,
        reply: oneshot::Sender<Result<()>>,
    },
    SetEnabled {
        enabled: bool,
        wake_lease: Option<zx::EventPair>,
        reply: oneshot::Sender<Result<()>>,
    },
    SampleAttachableRole(oneshot::Sender<Result<Option<PowerRole>>>),
}

struct Command {
    kind: CommandKind,
    enqueued_at: fasync::BootInstant,
}

/// Interrupt and auxiliary timer handler run on the single-task port actor ([`PortHandle`]).
///
/// IRQ turns run ahead of queued policy commands, due timers, and [`PortHandle::with_controller`]
/// tasks; auxiliary timer turns share the timer lane with [`TypecPort`] debounce timers.
pub trait IrqHandler<C>: Send + 'static {
    /// Error returned by [`Self::handle_irq`].
    type Error: fmt::Debug + Send + 'static;

    /// Clones `err` when multiple queued [`PortHandle::service_irq`] calls coalesce into a single
    /// failed [`Self::handle_irq`] turn.
    fn clone_error(err: &Self::Error) -> Self::Error;

    /// Services one hardware interrupt turn against `controller` and `port`.
    ///
    /// Implementations run on the single-task port actor and must finish in bounded time, must not
    /// await [`PortHandle`] commands on the same port (doing so deadlocks the actor), must await
    /// any mutating [`TypecPort`] turn to completion (dropping a mutating turn mid-await poisons
    /// [`TypecStatus::turn_aborted`]), and must not directly mutate hardware state tracked by
    /// [`TypecPort`] (`ROLE_CONTROL`, VBUS source/sink, VCONN, or discharge) outside
    /// [`TypecPort`] turns so cached port state stays consistent.
    fn handle_irq(
        &mut self,
        controller: &mut C,
        port: &mut TypecPort,
        wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send;

    /// Returns the earliest deadline of any driver-owned auxiliary timer (such as backoff, retry,
    /// wake-lease expiry, or a co-located protocol timer) that should run on the single-task port
    /// actor, or `None` when idle.
    ///
    /// Implementations must be cheap, side-effect-free reads of stored state (the actor queries
    /// this multiple times per loop pass). The actor re-reads this only after actor turns finish
    /// and before sleeping idle, so callers must only arm or advance-earlier deadlines
    /// synchronously inside actor turns (`handle_irq`, `handle_aux_timer`,
    /// [`Typec`] / [`PortController`] callbacks, or [`PortHandle::with_controller`]). On equal
    /// deadlines with an armed [`TypecPort`] timer, the [`TypecPort`] timer runs first. Unlike
    /// [`TypecPort`] timers, auxiliary deadlines carry no actor-managed wake lease and are
    /// excluded from [`TypecStatus::busy`] and [`testing::PortTestExt::wait_for_debounce`]; retain
    /// any required wake lease yourself from arming through [`Self::handle_aux_timer`].
    fn next_aux_deadline(&self, _controller: &C) -> Option<fasync::BootInstant> {
        None
    }

    /// Services expired auxiliary timers returned by [`Self::next_aux_deadline`] with exclusive
    /// access to `controller` and `port`.
    ///
    /// Implementations **must** clear or strictly advance [`Self::next_aux_deadline`] past the
    /// serviced `due` deadline (`next > due`); if the returned deadline stays at or before `due`,
    /// the actor logs an error and parks all auxiliary deadlines until another non-aux actor turn
    /// runs. No wake lease is passed here—hold your own lease and forward it into any
    /// [`TypecPort`] turn you invoke.
    ///
    /// Like [`Self::handle_irq`], implementations run on the single-task port actor and must
    /// finish in bounded time, must not await [`PortHandle`] commands on the same port, must await
    /// any mutating [`TypecPort`] turn to completion, and must not directly mutate hardware state
    /// tracked by [`TypecPort`] outside [`TypecPort`] turns.
    fn handle_aux_timer(
        &mut self,
        _controller: &mut C,
        _port: &mut TypecPort,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }
}

struct NoIrq;

impl<C: Send + 'static> IrqHandler<C> for NoIrq {
    type Error = std::convert::Infallible;

    fn clone_error(err: &Self::Error) -> Self::Error {
        match *err {}
    }

    async fn handle_irq(
        &mut self,
        _controller: &mut C,
        _typec: &mut TypecPort,
        _wake_lease: Option<&zx::EventPair>,
    ) -> std::result::Result<(), Self::Error> {
        Ok(())
    }
}

struct IrqRequest<E> {
    wake_lease: Option<zx::EventPair>,
    reply: oneshot::Sender<std::result::Result<(), E>>,
}

struct ControllerRequest<C> {
    f: Box<dyn for<'a> FnOnce(&'a mut C, TurnTracker<'a>) -> BoxFuture<'a, ()> + Send>,
}

#[cfg(test)]
type MutateFn = Box<dyn FnOnce(&mut crate::runner::PortState) + Send>;

enum PortMessage<C, E> {
    Irq(IrqRequest<E>),
    Command(Command),
    Controller(ControllerRequest<C>),
    WaitIdle(oneshot::Sender<()>),
    #[cfg(test)]
    Mutate(MutateFn, oneshot::Sender<()>),
}

struct SharedState {
    inspect: TypecInspectSnapshot,
    telemetry: ActorTelemetry,
}

impl SharedState {
    fn status(&self) -> TypecStatus {
        let mut status = self.inspect.status();
        status.busy |= self.telemetry.active_turn.is_some() || self.telemetry.queued_messages > 0;
        status
    }
}

struct TurnTracker<'a> {
    shared: &'a Mutex<SharedState>,
    kind: TurnKind,
    started_at: fasync::MonotonicInstant,
}

impl<'a> TurnTracker<'a> {
    fn start(shared: &'a Mutex<SharedState>, kind: TurnKind, dequeued: usize) -> Self {
        let started_at = fasync::MonotonicInstant::now();
        {
            let mut s = shared.lock();
            s.telemetry.queued_messages = s.telemetry.queued_messages.saturating_sub(dequeued);
            if matches!(kind, TurnKind::Irq) {
                s.telemetry.irq_count += 1;
            }
            s.telemetry.active_turn = Some(ActiveTurn { kind: kind.as_str(), started_at });
        }
        Self { shared, kind, started_at }
    }
}

impl Drop for TurnTracker<'_> {
    fn drop(&mut self) {
        let elapsed = fasync::MonotonicInstant::now() - self.started_at;
        let warn_ms = {
            let mut shared = self.shared.lock();
            shared.telemetry.active_turn = None;
            let is_new_max = elapsed > shared.telemetry.max_turn_duration;
            if is_new_max {
                shared.telemetry.max_turn_duration = elapsed;
            }
            if elapsed >= SLOW_TURN_WARN_THRESHOLD {
                shared.telemetry.slow_turn_count += 1;
                (shared.telemetry.slow_turn_count == 1 || is_new_max)
                    .then_some(elapsed.into_millis())
            } else {
                None
            }
        };
        if let Some(elapsed_ms) = warn_ms {
            warn!(
                "Type-C port actor {} turn took {}ms (threshold {}ms)",
                self.kind.as_str(),
                elapsed_ms,
                SLOW_TURN_WARN_THRESHOLD.into_millis(),
            );
        }
    }
}

/// Cloneable read-only snapshot reader for [`PortHandle`] that does not keep the port actor alive.
///
/// Drivers or outer layers can store this via [`PortActorSetup::new`], [`spawn_port_with`], or
/// [`PortHandle::status_reader`] to read live port state or export Inspect properties without
/// creating a handle reference cycle.
#[derive(Clone)]
pub struct PortStatusReader {
    shared: Arc<Mutex<SharedState>>,
}

impl fmt::Debug for PortStatusReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortStatusReader").field("status", &self.status()).finish_non_exhaustive()
    }
}

impl PortStatusReader {
    /// Returns an immutable [`TypecStatus`] snapshot of the port's operational state.
    ///
    /// `status().busy` reflects in-flight actor turns, pending queue depth, and armed timers. Its
    /// turn and queue contribution clears before waking callers on completed commands, while
    /// `busy` stays `true` while debounce, hold, `ErrorRecovery`, or `vSafe0V` timers are armed.
    pub fn status(&self) -> TypecStatus {
        self.shared.lock().status()
    }

    /// Records the port's last published Type-C state, debounce telemetry, and actor latency metrics
    /// onto `node`.
    pub fn record_typec_inspect(&self, node: &fuchsia_inspect::Node) {
        let (inspect, telemetry) = {
            let s = self.shared.lock();
            (s.inspect, s.telemetry)
        };
        inspect.record(node);
        record_actor(telemetry, node);
    }
}

/// Pre-spawn builder pairing [`TypecPort`] and controller `C` for synchronous or async startup
/// initialization before handing ownership to [`Self::spawn`].
pub struct PortActorSetup<C> {
    typec: TypecPort,
    controller: C,
    shared: Arc<Mutex<SharedState>>,
}

impl<C> fmt::Debug for PortActorSetup<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortActorSetup")
            .field("status", &self.typec.status())
            .finish_non_exhaustive()
    }
}

impl<C: PortController + Typec + 'static> PortActorSetup<C> {
    /// Constructs a pre-spawn `(TypecPort, C)` pair wired to live snapshot publishing and returns
    /// a [`PortStatusReader`] to `make_controller` before spawning the actor.
    pub fn new(config: TypecConfig, make_controller: impl FnOnce(PortStatusReader) -> C) -> Self {
        let typec = TypecPort::new(config);
        let shared = Arc::new(Mutex::new(SharedState {
            inspect: typec.inspect_snapshot(),
            telemetry: ActorTelemetry::new(),
        }));
        let shared_for_publish = Arc::clone(&shared);
        let typec = typec.with_snapshot_observer(move |inspect| {
            shared_for_publish.lock().inspect = inspect;
        });

        let controller = make_controller(PortStatusReader { shared: Arc::clone(&shared) });
        Self { typec, controller, shared }
    }

    /// Returns a cloneable read-only [`PortStatusReader`] snapshot handle before spawning.
    pub fn status_reader(&self) -> PortStatusReader {
        PortStatusReader { shared: Arc::clone(&self.shared) }
    }

    /// Returns mutable references to both the [`TypecPort`] and controller for pre-spawn sync.
    pub fn parts_mut(&mut self) -> (&mut TypecPort, &mut C) {
        (&mut self.typec, &mut self.controller)
    }

    /// Spawns the single-task port actor onto `scope` and returns a [`PortHandle`].
    pub fn spawn(self, scope: &fasync::ScopeHandle) -> PortHandle<C> {
        self.spawn_actor(scope, NoIrq)
    }

    /// Spawns the single-task port actor onto `scope` with high-priority interrupt handler `irq`,
    /// returning a [`PortHandle`] exposing [`PortHandle::service_irq`].
    pub fn spawn_with_irq<I: IrqHandler<C>>(
        self,
        scope: &fasync::ScopeHandle,
        irq: I,
    ) -> PortHandle<C, I::Error> {
        self.spawn_actor(scope, irq)
    }

    fn spawn_actor<I: IrqHandler<C>>(
        self,
        scope: &fasync::ScopeHandle,
        irq: I,
    ) -> PortHandle<C, I::Error> {
        let Self { mut typec, controller, shared } = self;
        let _ = typec.take_enable_outcome();
        shared.lock().telemetry.actor_running = true;
        let (tx, rx) = mpsc::unbounded();
        let actor = PortActor {
            typec,
            controller,
            irq,
            shared: Arc::clone(&shared),
            rx,
            irqs: VecDeque::new(),
            cmds: VecDeque::new(),
            controllers: VecDeque::new(),
            #[cfg(test)]
            mutates: VecDeque::new(),
            idle_waiters: Vec::new(),
            enable_waiters: Vec::new(),
            aux_parked: None,
            rx_closed: false,
        };
        scope.spawn(actor.run());

        PortHandle { tx, reader: PortStatusReader { shared } }
    }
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
/// - **Shutdown & hardware power paths:** Dropping all [`PortHandle`] clones (including any
///   keep-alive clone held by an active `set_enabled(true)` call waiting on `tErrorRecovery`)
///   drains already-queued commands and exits the actor without waiting for armed timers (closing
///   the channel drops abandoned timer wake leases), while cancelling `scope` stops the task
///   mid-await. Neither turns off VBUS/VCONN or forces CC open; await `handle.set_enabled(false,
///   lease)` before dropping the last handle for a clean hardware shutdown.
pub fn spawn_port<C: PortController + Typec + 'static>(
    scope: &fasync::ScopeHandle,
    config: TypecConfig,
    controller: C,
) -> PortHandle<C> {
    spawn_port_with(scope, config, |_| controller)
}

/// Variant of [`spawn_port`] that passes a cycle-free [`PortStatusReader`] into `make_controller`
/// before spawning the actor so [`Typec`] callbacks can read live status on the very first turn.
pub fn spawn_port_with<C: PortController + Typec + 'static>(
    scope: &fasync::ScopeHandle,
    config: TypecConfig,
    make_controller: impl FnOnce(PortStatusReader) -> C,
) -> PortHandle<C> {
    PortActorSetup::new(config, make_controller).spawn(scope)
}

#[cfg(test)]
struct TestNoIrq;

#[cfg(test)]
impl<C: Send + 'static> IrqHandler<C> for TestNoIrq {
    type Error = Error;

    fn clone_error(err: &Self::Error) -> Self::Error {
        err.clone_error()
    }

    async fn handle_irq(
        &mut self,
        _controller: &mut C,
        _typec: &mut TypecPort,
        _wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn spawn_test_port_actor<C: PortController + Typec + 'static>(
    scope: &fasync::ScopeHandle,
    config: TypecConfig,
    controller: C,
    make_observer: impl FnOnce(
        &crate::runner::PortState,
    ) -> Box<dyn FnMut(&crate::runner::PortState) + Send>,
) -> PortHandle<C, Error> {
    let mut setup = PortActorSetup::new(config, |_| controller);
    let (port, _) = setup.parts_mut();
    let observer = make_observer(&port.state);
    port.set_test_observer(observer);
    setup.spawn_actor(scope, TestNoIrq)
}

/// Handle to a single-task Type-C port actor started by [`spawn_port`], [`PortActorSetup::spawn`],
/// or [`PortActorSetup::spawn_with_irq`].
///
/// Command methods enqueue eagerly on the synchronous call before the returned future is polled
/// (dropping the future does not cancel execution). [`PortHandle::service_irq`] coalesces queued
/// IRQ requests into one turn ahead of queued policy commands, due timers, and
/// [`PortHandle::with_controller`] tasks (yielding after one IRQ turn when other work is queued);
/// policy commands and timers honor command arrival order against timer deadlines;
/// [`PortHandle::with_controller`] runs at lowest priority on the same actor task. Calls after the
/// actor stops drop any passed `wake_lease` synchronously and resolve to [`Error::ActorClosed`].
pub struct PortHandle<C, E = std::convert::Infallible> {
    tx: mpsc::UnboundedSender<PortMessage<C, E>>,
    reader: PortStatusReader,
}

impl<C, E> Clone for PortHandle<C, E> {
    fn clone(&self) -> Self {
        Self { tx: self.tx.clone(), reader: self.reader.clone() }
    }
}

impl<C, E> fmt::Debug for PortHandle<C, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortHandle").field("status", &self.status()).finish_non_exhaustive()
    }
}

impl<C, E> PortHandle<C, E> {
    /// Returns a cloneable read-only [`PortStatusReader`] snapshot handle that does not keep the
    /// actor channel alive.
    pub fn status_reader(&self) -> PortStatusReader {
        self.reader.clone()
    }

    /// Returns an immutable [`TypecStatus`] snapshot of the port's operational state.
    ///
    /// `status().busy` reflects in-flight actor turns, pending queue depth, and armed timers. Its
    /// turn and queue contribution clears before waking callers on completed commands, while
    /// `busy` stays `true` while debounce, hold, `ErrorRecovery`, or `vSafe0V` timers are armed.
    pub fn status(&self) -> TypecStatus {
        self.reader.status()
    }

    /// Records the port's last published Type-C state, debounce telemetry, and actor latency metrics
    /// onto `node`.
    pub fn record_typec_inspect(&self, node: &fuchsia_inspect::Node) {
        self.reader.record_typec_inspect(node);
    }
}

impl<C: 'static, E: Send + 'static> PortHandle<C, E> {
    fn enqueue(&self, msg: PortMessage<C, E>) -> Result<()> {
        let res = {
            // Hold `shared` across `unbounded_send` so `queued_messages` increments before the
            // actor's `TurnTracker::start` can decrement it.
            let mut shared = self.reader.shared.lock();
            let res = self.tx.unbounded_send(msg);
            if res.is_ok() {
                shared.telemetry.queued_messages += 1;
            }
            res
        };
        // Drop any failed `TrySendError` (and its wake lease) after releasing `shared` so user
        // `Drop` impls calling `status()` cannot self-deadlock.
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

    /// Enqueues a high-priority hardware interrupt turn via the actor's [`IrqHandler`] ahead of
    /// queued policy commands, due timers, and [`Self::with_controller`] tasks.
    ///
    /// Multiple queued [`Self::service_irq`] calls coalesce into a single [`IrqHandler::handle_irq`]
    /// turn, keeping all passed wake leases alive until the turn finishes and fanning the result
    /// out to all waiters.
    pub fn service_irq(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = std::result::Result<(), E>> + Send + 'static
    where
        E: From<Error>,
    {
        let (tx, rx) = oneshot::channel();
        let queued = self.enqueue(PortMessage::Irq(IrqRequest { wake_lease, reply: tx }));
        async move {
            queued?;
            rx.await.unwrap_or_else(|_| Err(Error::ActorClosed.into()))
        }
    }

    fn send_unit(
        &self,
        action: UnitAction,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_cmd(move |reply| CommandKind::Unit { action, wake_lease, reply })
    }

    /// Processes a hardware CC-status change; see [`TypecPort::handle_cc_status`].
    pub fn handle_cc_status(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_unit(UnitAction::CcStatus(CcSampleMode::Alert), wake_lease)
    }

    /// Synchronizes initial port state at startup; see [`TypecPort::sync_initial_state`].
    pub fn sync_initial_state(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_unit(UnitAction::CcStatus(CcSampleMode::InitialSync), wake_lease)
    }

    /// Processes a VBUS status change; see [`TypecPort::handle_vbus_change`].
    pub fn handle_vbus_change(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_unit(UnitAction::VbusChange, wake_lease)
    }

    /// Reads `ROLE_CONTROL` from hardware on the actor; see [`TypecPort::refresh_role_control`].
    pub fn refresh_role_control(&self) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_unit(UnitAction::RefreshRoleControl, None)
    }

    /// Updates [`PortType`] on the port actor; see [`TypecPort::set_port_type`].
    pub fn set_port_type(
        &self,
        port_type: PortType,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_unit(UnitAction::SetPortType(port_type), wake_lease)
    }

    /// Handles a VBUS fault; see [`TypecPort::handle_vbus_fault`].
    pub fn handle_vbus_fault(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_unit(UnitAction::VbusFault, wake_lease)
    }

    /// Handles a VCONN fault; see [`TypecPort::handle_vconn_fault`].
    pub fn handle_vconn_fault(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_unit(UnitAction::VconnFault, wake_lease)
    }

    /// Enables (`true`) or disables (`false`) port CC terminations on the port actor; see
    /// [`TypecPort::set_enabled`].
    ///
    /// Unlike [`TypecPort::set_enabled`], `set_enabled(true, ..)` holds a cloned [`PortHandle`] so
    /// the actor keeps running until any remaining `tErrorRecovery` hold elapses (at which point
    /// dropping that keep-alive may let the actor exit right after re-enabling CC if no other
    /// handle remains). Resolves with `Ok(())`, [`Error::EnableCancelled`] if
    /// `set_enabled(false, ..)` intervenes, [`Error::TurnAborted`] if a concurrent turn aborts
    /// during the hold, [`Error::ActorClosed`] if the actor shuts down first, or
    /// [`Error::Driver`] / [`Error::SourceStuck`] if enabling fails.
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
        self.send_unit(UnitAction::RecoverFromReset, wake_lease)
    }

    /// Handles loss of the external Source VBUS supply; see [`TypecPort::handle_source_supply_lost`].
    pub fn handle_source_supply_lost(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_unit(UnitAction::SourceSupplyLost, wake_lease)
    }

    /// Retries a held Source attach once supply is available; see [`TypecPort::retry_source_attach`].
    pub fn retry_source_attach(
        &self,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        self.send_unit(UnitAction::RetrySourceAttach, wake_lease)
    }

    /// Samples instantaneous attachable [`PowerRole`]; see [`TypecPort::sample_attachable_role`].
    pub fn sample_attachable_role(
        &self,
    ) -> impl Future<Output = Result<Option<PowerRole>>> + Send + 'static {
        self.send_cmd(CommandKind::SampleAttachableRole)
    }

    /// Runs `f` sequentially against `&mut C` on the port actor at lowest priority and awaits its
    /// result.
    ///
    /// `f` must finish in bounded time, must not await [`PortHandle`] commands on the same port
    /// (doing so deadlocks the single-task actor), and must not directly mutate hardware state
    /// tracked by [`TypecPort`] (`ROLE_CONTROL`, VBUS source/sink, VCONN, or discharge) or call
    /// [`PortController`] methods directly so cached port state stays consistent.
    ///
    /// Enqueues at call time and runs after queued [`Self::service_irq`] turns, queued policy
    /// commands, and expired timers. Dropping the returned future does not cancel an already-
    /// enqueued task, and an already-enqueued task runs to completion before the actor retires if
    /// the last [`PortHandle`] drops.
    pub fn with_controller<R, F>(&self, f: F) -> impl Future<Output = Result<R>> + Send + 'static
    where
        C: Send,
        R: Send + 'static,
        F: for<'a> FnOnce(&'a mut C) -> BoxFuture<'a, R> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let queued = self.enqueue(PortMessage::Controller(ControllerRequest {
            f: Box::new(move |controller, turn| {
                Box::pin(async move {
                    let result = f(controller).await;
                    drop(turn);
                    let _ = tx.send(result);
                })
            }),
        }));
        async move {
            queued?;
            rx.await.map_err(|_| Error::ActorClosed)
        }
    }
}

/// Test synchronization helpers for [`PortHandle`].
pub mod testing {
    use super::{PortHandle, PortMessage, oneshot};
    use std::future::Future;

    /// Synchronization helpers for tests driving [`PortHandle`].
    pub trait PortTestExt {
        /// Waits until the port has no queued messages, active turn, or armed
        /// [`crate::TypecPort`] debounce, enable-hold, `ErrorRecovery`, or `vSafe0V` timer (driver
        /// auxiliary timers from [`super::IrqHandler::next_aux_deadline`] do not contribute to
        /// [`crate::TypecStatus::busy`] or block quiescence).
        fn wait_for_debounce(&self) -> impl Future<Output = ()> + Send;
    }

    impl<C: 'static, E: Send + 'static> PortTestExt for PortHandle<C, E> {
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

struct PortActor<C, I: IrqHandler<C>> {
    typec: TypecPort,
    controller: C,
    irq: I,
    shared: Arc<Mutex<SharedState>>,
    rx: mpsc::UnboundedReceiver<PortMessage<C, I::Error>>,
    irqs: VecDeque<IrqRequest<I::Error>>,
    cmds: VecDeque<Command>,
    controllers: VecDeque<ControllerRequest<C>>,
    #[cfg(test)]
    mutates: VecDeque<(MutateFn, oneshot::Sender<()>)>,
    idle_waiters: Vec<oneshot::Sender<()>>,
    enable_waiters: Vec<oneshot::Sender<Result<()>>>,
    aux_parked: Option<fasync::BootInstant>,
    rx_closed: bool,
}

impl<C, I: IrqHandler<C>> Drop for PortActor<C, I> {
    fn drop(&mut self) {
        let mut shared = self.shared.lock();
        self.rx.close();
        shared.telemetry.queued_messages = 0;
        shared.telemetry.actor_running = false;
    }
}

fn finish_command<T>(turn: TurnTracker<'_>, reply: oneshot::Sender<T>, res: T) {
    drop(turn);
    let _ = reply.send(res);
}

/// Fans out `res` across `waiters` (cloning errors for earlier waiters and moving the original
/// error into the last send). Returns `Some(err)` if `res` was `Err` and every receiver had already
/// dropped.
fn send_cloned_result<E>(
    waiters: impl IntoIterator<Item = oneshot::Sender<std::result::Result<(), E>>>,
    res: std::result::Result<(), E>,
    clone_err: impl Fn(&E) -> E,
) -> Option<E> {
    match res {
        Ok(()) => {
            for tx in waiters {
                let _ = tx.send(Ok(()));
            }
            None
        }
        Err(err) => {
            let mut iter = waiters.into_iter().peekable();
            let mut any_sent = false;
            while let Some(tx) = iter.next() {
                if iter.peek().is_none() {
                    return match tx.send(Err(err)) {
                        Ok(()) => None,
                        Err(Err(err)) => (!any_sent).then_some(err),
                        Err(Ok(())) => unreachable!(),
                    };
                }
                any_sent |= tx.send(Err(clone_err(&err))).is_ok();
            }
            Some(err)
        }
    }
}

impl<C: PortController + Typec + 'static, I: IrqHandler<C>> PortActor<C, I> {
    fn push_message(&mut self, msg: PortMessage<C, I::Error>) {
        match msg {
            PortMessage::Irq(req) => self.irqs.push_back(req),
            PortMessage::Command(cmd) => self.cmds.push_back(cmd),
            PortMessage::Controller(req) => self.controllers.push_back(req),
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
        let turn = TurnTracker::start(&self.shared, TurnKind::Command, 1);
        self.typec.begin_turn();
        mutate(&mut self.typec.state);
        self.typec.finish_turn();
        finish_command(turn, reply, ());
    }

    async fn run_irq(&mut self, mut reqs: VecDeque<IrqRequest<I::Error>>) {
        let count = reqs.len();
        let res = {
            let _turn = TurnTracker::start(&self.shared, TurnKind::Irq, count);
            let lease = reqs.iter().rev().find_map(|req| req.wake_lease.as_ref());
            self.irq.handle_irq(&mut self.controller, &mut self.typec, lease).await
        };
        for req in &mut reqs {
            req.wake_lease = None;
        }
        self.aux_parked = None;
        self.reconcile_enable_waiters();
        if let Some(err) =
            send_cloned_result(reqs.into_iter().map(|req| req.reply), res, I::clone_error)
        {
            error!("Type-C IRQ turn failed after caller dropped: {err:?}");
        }
    }

    async fn run_command(&mut self, cmd: Command) {
        let turn = TurnTracker::start(&self.shared, TurnKind::Command, 1);
        match cmd.kind {
            CommandKind::Unit { action, wake_lease, reply } => {
                let res = self
                    .typec
                    .run_unit_turn(&mut self.controller, wake_lease.as_ref(), action)
                    .await;
                self.aux_parked = None;
                finish_command(turn, reply, res);
            }
            CommandKind::SetEnabled { enabled, wake_lease, reply } => {
                let res = self
                    .typec
                    .set_enabled(&mut self.controller, enabled, wake_lease.as_ref())
                    .await;
                self.aux_parked = None;
                drop(turn);
                if enabled && matches!(res, Ok(EnableStatus::Holding)) {
                    self.enable_waiters.retain(|w| !w.is_canceled());
                    self.enable_waiters.push(reply);
                    return;
                }
                let _ = self.typec.take_enable_outcome();
                if enabled {
                    self.finish_enable_waiters(res.map(|_| ()), Some(reply));
                } else {
                    self.finish_enable_waiters(Err(Error::EnableCancelled), None);
                    let _ = reply.send(res.map(|_| ()));
                }
            }
            CommandKind::SampleAttachableRole(reply) => {
                let res = self.typec.sample_attachable_role(&mut self.controller).await;
                self.aux_parked = None;
                finish_command(turn, reply, res);
            }
        }
    }

    fn finish_enable_waiters(
        &mut self,
        res: Result<()>,
        extra: Option<oneshot::Sender<Result<()>>>,
    ) {
        let _ =
            send_cloned_result(self.enable_waiters.drain(..).chain(extra), res, Error::clone_error);
    }

    fn reconcile_enable_waiters(&mut self) {
        if let Some(res) = self.typec.take_enable_outcome() {
            self.finish_enable_waiters(res, None);
        }
        debug_assert!(
            self.enable_waiters.is_empty() || self.typec.state.runner.enable_hold_timer.is_active(),
            "enable_waiters left stranded without an active EnableHold"
        );
    }

    async fn run_timer(&mut self, timer: PendingTimer) {
        {
            let _turn = TurnTracker::start(&self.shared, TurnKind::Timer, 0);
            let _ = self.typec.run_timer(&mut self.controller, timer).await;
        }
        self.aux_parked = None;
        self.reconcile_enable_waiters();
    }

    fn next_unparked_aux_deadline(&self) -> Option<fasync::BootInstant> {
        self.irq
            .next_aux_deadline(&self.controller)
            .filter(|&d| self.aux_parked.is_none_or(|parked| d > parked))
    }

    async fn run_aux_timer(&mut self, due: fasync::BootInstant) {
        {
            let _turn = TurnTracker::start(&self.shared, TurnKind::Aux, 0);
            self.irq.handle_aux_timer(&mut self.controller, &mut self.typec).await;
        }
        if self.irq.next_aux_deadline(&self.controller).is_some_and(|next| next <= due) {
            error!(
                "IrqHandler left aux deadline {due:?} armed after servicing it; \
                 parking until state changes"
            );
            self.aux_parked = Some(due);
        } else {
            self.aux_parked = None;
        }
        self.reconcile_enable_waiters();
    }

    async fn dispatch_due_timer(
        &mut self,
        typec_due: Option<PendingTimer>,
        aux_due: Option<fasync::BootInstant>,
    ) -> bool {
        match (typec_due, aux_due) {
            (Some(timer), Some(aux)) if aux < timer.deadline => self.run_aux_timer(aux).await,
            (Some(timer), _) => self.run_timer(timer).await,
            (None, Some(aux)) => self.run_aux_timer(aux).await,
            (None, None) => return false,
        }
        true
    }

    fn due_aux_deadline(&self, at: fasync::BootInstant) -> Option<fasync::BootInstant> {
        let cutoff = at.min(fasync::BootInstant::now());
        self.next_unparked_aux_deadline().filter(|&d| d <= cutoff)
    }

    async fn run_controller(&mut self, req: ControllerRequest<C>) {
        let turn = TurnTracker::start(&self.shared, TurnKind::Controller, 1);
        (req.f)(&mut self.controller, turn).await;
        self.aux_parked = None;
    }

    async fn run(mut self) {
        let mut ran_irq_last = false;
        loop {
            self.drain_channel();
            #[cfg(test)]
            if let Some((mutate, reply)) = self.mutates.pop_front() {
                self.run_mutate(mutate, reply);
                continue;
            }
            // Queued IRQs preempt already-due timers so fresh hardware fault or CC state runs ahead
            // of stale debounce expiry; yielding 1-for-1 after an IRQ turn keeps timers, commands,
            // and controller tasks from starving.
            let mut due_timer = None;
            let mut due_aux = None;
            let yield_irq = if ran_irq_last && !self.irqs.is_empty() {
                if !self.cmds.is_empty() || !self.controllers.is_empty() {
                    true
                } else {
                    due_timer = self.typec.next_due_timer(fasync::BootInstant::INFINITE);
                    due_aux = self.due_aux_deadline(fasync::BootInstant::INFINITE);
                    due_timer.is_some() || due_aux.is_some()
                }
            } else {
                false
            };
            if !self.irqs.is_empty() && !yield_irq {
                let reqs = std::mem::take(&mut self.irqs);
                self.run_irq(reqs).await;
                ran_irq_last = true;
                continue;
            }
            ran_irq_last = false;
            if let Some(cmd) = self.cmds.front() {
                let typec_due = self.typec.next_due_timer(cmd.enqueued_at);
                let aux_due = self.due_aux_deadline(cmd.enqueued_at);
                if !self.dispatch_due_timer(typec_due, aux_due).await
                    && let Some(cmd) = self.cmds.pop_front()
                {
                    self.run_command(cmd).await;
                }
                continue;
            }
            let typec_due =
                due_timer.or_else(|| self.typec.next_due_timer(fasync::BootInstant::INFINITE));
            let aux_due = due_aux.or_else(|| self.due_aux_deadline(fasync::BootInstant::INFINITE));
            if self.dispatch_due_timer(typec_due, aux_due).await {
                continue;
            }
            if let Some(req) = self.controllers.pop_front() {
                self.run_controller(req).await;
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
            let aux_deadline = self.next_unparked_aux_deadline();
            let aux_wait = async move {
                match aux_deadline {
                    Some(deadline) => wait_deadline(deadline).await,
                    None => std::future::pending().await,
                }
            };
            futures::select_biased! {
                msg = self.rx.next() => match msg {
                    Some(msg) => self.push_message(msg),
                    None => self.rx_closed = true,
                },
                // Wake on whichever timer fires first and let the loop head drain arrived messages
                // and dispatch the earliest due deadline (`aux < timer.deadline`).
                _timer = self.typec.wait_next_timer().fuse() => {},
                () = aux_wait.fuse() => {},
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::send_cloned_result;
    use futures::channel::oneshot;

    #[derive(Debug, PartialEq, Eq)]
    struct TestErr(&'static str, bool);

    fn clone_test_err(err: &TestErr) -> TestErr {
        TestErr(err.0, true)
    }

    /// Verifies `send_cloned_result`'s error cloning, last-waiter move optimization, and
    /// all-dropped `Option<E>` return contract.
    #[fuchsia::test]
    fn test_send_cloned_result_delivery_and_dropped_waiters() {
        // 1. `Ok(())` delivers `Ok(())` to live receivers and returns `None`.
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        assert_eq!(send_cloned_result([tx1, tx2], Ok(()), clone_test_err), None);
        assert_eq!(rx1.try_recv(), Ok(Some(Ok(()))));
        assert_eq!(rx2.try_recv(), Ok(Some(Ok(()))));

        // 2. Empty iterator on `Err` returns `Some(err)`.
        assert_eq!(
            send_cloned_result(
                std::iter::empty::<oneshot::Sender<Result<(), TestErr>>>(),
                Err(TestErr("empty", false)),
                clone_test_err,
            ),
            Some(TestErr("empty", false))
        );

        // 3. All receivers dropped returns `Some(err)`.
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        drop(rx1);
        drop(rx2);
        assert_eq!(
            send_cloned_result([tx1, tx2], Err(TestErr("all_dropped", false)), clone_test_err),
            Some(TestErr("all_dropped", false))
        );

        // 4. Last receiver dropped with surviving first receiver returns `None` and delivers the
        // cloned error to the surviving waiter.
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        drop(rx2);
        assert_eq!(
            send_cloned_result([tx1, tx2], Err(TestErr("last_dropped", false)), clone_test_err),
            None
        );
        assert_eq!(rx1.try_recv(), Ok(Some(Err(TestErr("last_dropped", true)))));

        // 5. First receiver dropped with surviving last receiver returns `None` and moves the
        // original (uncloned) error to the surviving waiter.
        let (tx1, rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        drop(rx1);
        assert_eq!(
            send_cloned_result([tx1, tx2], Err(TestErr("first_dropped", false)), clone_test_err),
            None
        );
        assert_eq!(rx2.try_recv(), Ok(Some(Err(TestErr("first_dropped", false)))));
    }
}
