// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use fidl_fuchsia_net_power as fnet_power;
use fidl_fuchsia_net_resources as fnet_resources;
use fuchsia_async as fasync;
use futures::channel::{mpsc, oneshot};
use futures::future::FutureExt as _;
use futures::{Stream, StreamExt as _, TryStreamExt as _};
use log::{debug, info, trace, warn};
use netdevice_client::RxLease;
use netstack3_core::CounterContext;
use netstack3_core::inspect::{Inspectable, Inspector};

use crate::bindings::BindingsCtx;
use crate::bindings::counters::{PowerCounters, WakeGroupCounters};
use crate::bindings::sync::CoreMutex;
use crate::bindings::util::{DataNotifier, DataWatcher, ResultExt as _};

/// The signal we raise to signal the other side to resume when data is available.
const GROUP_WAKEUP_SIGNAL: zx::Signals =
    zx::Signals::from_bits(fnet_power::GROUP_WAKEUP_SIGNAL).unwrap();

/// The signal we raise whenever [`GROUP_WAKEUP_SIGNAL`] is not asserted.
const GROUP_IDLE_SIGNAL: zx::Signals =
    zx::Signals::from_bits(fnet_power::GROUP_IDLE_SIGNAL).unwrap();

/// The signal the client raises to indicate that it's awake.
const WAITER_AWAKE_SIGNAL: zx::Signals =
    zx::Signals::from_bits(fnet_power::WAITER_AWAKE_SIGNAL).unwrap();

/// The signal the client raises to indicate that it's asleep.
const WAITER_ASLEEP_SIGNAL: zx::Signals =
    zx::Signals::from_bits(fnet_power::WAITER_ASLEEP_SIGNAL).unwrap();

/// Interval at which to warn when a wake group stays in Waking without the
/// client acknowledging wakeup.
const WAKE_WARN_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);

pub(crate) struct WakeGroups<C: CounterContext<PowerCounters>>(Arc<CoreMutex<WakeGroupsInner<C>>>);

impl<C: CounterContext<PowerCounters>> Default for WakeGroups<C> {
    fn default() -> Self {
        Self(Arc::new(CoreMutex::new(WakeGroupsInner { wake_groups: HashMap::new() })))
    }
}

impl<C: CounterContext<PowerCounters>> Clone for WakeGroups<C> {
    fn clone(&self) -> Self {
        let Self(inner) = self;
        Self(Arc::clone(inner))
    }
}

struct WakeGroupsInner<C: CounterContext<PowerCounters>> {
    wake_groups: HashMap<zx::Koid, WakeGroupInputs<C>>,
}

struct WakeGroupInputs<C: CounterContext<PowerCounters>> {
    data_notifier: DataNotifier,
    rx_leases: mpsc::UnboundedSender<Arc<DelegatedRxLease<C>>>,
    suspend_events: mpsc::UnboundedSender<SuspendEvent>,
    metrics: Arc<WakeGroupMetrics>,
}

#[derive(Debug, Clone, Copy)]
enum LiveWakeGroupState {
    Awake,
    Asleep,
    Waking { holding_rx_lease: bool },
    SystemSuspended,
}

impl LiveWakeGroupState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Awake => "Awake",
            Self::Asleep => "Asleep",
            Self::Waking { holding_rx_lease: true } => "WakingWithLease",
            Self::Waking { holding_rx_lease: false } => "WakingWithoutLease",
            Self::SystemSuspended => "SystemSuspended",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct WakeGroupSnapshot {
    state: LiveWakeGroupState,
    last_transition_boot_nanos: i64,
}

#[derive(Debug)]
struct WakeGroupMetrics {
    name: String,
    koid: zx::Koid,
    live: CoreMutex<WakeGroupSnapshot>,
    counters: WakeGroupCounters,
}

impl WakeGroupMetrics {
    fn new(name: String, koid: zx::Koid) -> Self {
        Self {
            name,
            koid,
            live: CoreMutex::new(WakeGroupSnapshot {
                state: LiveWakeGroupState::Awake,
                last_transition_boot_nanos: fasync::BootInstant::now().into_nanos(),
            }),
            counters: WakeGroupCounters::default(),
        }
    }

    fn set_state(&self, state: LiveWakeGroupState) {
        let Self { name: _, koid: _, live, counters: _ } = self;

        *live.lock() = WakeGroupSnapshot {
            state,
            last_transition_boot_nanos: fasync::BootInstant::now().into_nanos(),
        };
    }

    fn update_counters(
        &self,
        ctx: &impl CounterContext<PowerCounters>,
        update: impl Fn(&WakeGroupCounters),
    ) {
        let Self { name: _, koid: _, live: _, counters } = self;

        for counters in [counters, &ctx.counters().wake_groups] {
            update(counters);
        }
    }

    fn record_rx_lease_retained(&self, ctx: &impl CounterContext<PowerCounters>) {
        let Self { name: _, koid: _, live, counters: _ } = self;

        {
            let mut live = live.lock();
            match &mut live.state {
                LiveWakeGroupState::Waking { holding_rx_lease } => {
                    *holding_rx_lease = true;
                }
                state @ (LiveWakeGroupState::Awake
                | LiveWakeGroupState::Asleep
                | LiveWakeGroupState::SystemSuspended) => {
                    unreachable!("retained rx lease in unexpected wake group state: {state:?}");
                }
            }
        }
        self.update_counters(ctx, |c| c.rx_leases_retained.increment());
    }
}

impl Inspectable for WakeGroupMetrics {
    fn record<I: Inspector>(&self, inspector: &mut I) {
        let Self { name, koid: _, live, counters } = self;
        let WakeGroupSnapshot { state, last_transition_boot_nanos } = *live.lock();

        inspector.record_str("Name", name);
        inspector.record_str("State", state.as_str());
        inspector.record_int("LastTransitionBootNanos", last_transition_boot_nanos);
        inspector.record_inspectable("Counters", counters);
    }
}

enum SuspendEvent {
    /// The system is about to suspend. The group completes the sender once it
    /// has handled the notice.
    Suspending(oneshot::Sender<()>),
    Resumed,
}

impl<C: CounterContext<PowerCounters>> Inspectable for WakeGroups<C> {
    fn record<I: Inspector>(&self, inspector: &mut I) {
        let Self(inner) = self;

        let groups = inner
            .lock()
            .wake_groups
            .values()
            .map(
                |WakeGroupInputs { data_notifier: _, rx_leases: _, suspend_events: _, metrics }| {
                    Arc::clone(metrics)
                },
            )
            .collect::<Vec<_>>();
        for metrics in groups {
            inspector.record_inspectable(&metrics.koid.raw_koid().to_string(), &*metrics);
        }
    }
}

impl<C: CounterContext<PowerCounters> + Send + Sync + 'static> WakeGroups<C> {
    /// Notifies every wake group that the system is about to suspend. The
    /// returned future completes once every group has acknowledged.
    ///
    /// NOTE: Must be followed by [`WakeGroups::resume`] once the system
    /// resumes.
    pub(crate) fn suspend(&self) -> impl Future<Output = ()> + use<C> {
        let Self(inner) = self;
        let acks = inner
            .lock()
            .wake_groups
            .values()
            .map(
                |WakeGroupInputs { data_notifier: _, rx_leases: _, suspend_events, metrics: _ }| {
                    let (sender, receiver) = oneshot::channel();
                    // The group's task may have been dropped before it started
                    // serving, in which case the dropped sender resolves the ack as
                    // canceled.
                    let _: Result<(), mpsc::TrySendError<SuspendEvent>> =
                        suspend_events.unbounded_send(SuspendEvent::Suspending(sender));
                    receiver
                },
            )
            .collect::<Vec<_>>();
        // A group that shuts down before acknowledging no longer cares about
        // suspension.
        futures::future::join_all(acks).map(|_: Vec<Result<(), oneshot::Canceled>>| ())
    }

    pub(crate) fn resume(&self) {
        let Self(inner) = self;
        for WakeGroupInputs { data_notifier: _, rx_leases: _, suspend_events, metrics: _ } in
            inner.lock().wake_groups.values()
        {
            // The group's task may have been dropped before it started
            // serving, in which case it no longer cares about resumption.
            let _: Result<(), mpsc::TrySendError<SuspendEvent>> =
                suspend_events.unbounded_send(SuspendEvent::Resumed);
        }
    }

    fn register_wake_group(
        &self,
        debug_name: String,
        wake_watcher: zx::EventPair,
    ) -> (WakeGroup<C>, WakeGroupId) {
        let WakeGroups(inner) = self;

        let (data_watcher, data_notifier) = DataWatcher::new();
        let (rx_leases_sender, rx_leases_receiver) = mpsc::unbounded();
        let (suspend_events_sender, suspend_events_receiver) = mpsc::unbounded();
        let wake_group = WakeGroup::new(
            debug_name,
            data_watcher,
            wake_watcher,
            rx_leases_receiver,
            suspend_events_receiver,
        );
        let id = wake_group.id.duplicate_for_client();

        let inputs = WakeGroupInputs {
            data_notifier,
            rx_leases: rx_leases_sender,
            suspend_events: suspend_events_sender,
            metrics: Arc::clone(&wake_group.metrics),
        };
        assert!(
            inner.lock().wake_groups.insert(id.koid, inputs).is_none(),
            "koid of new wake group should be unique",
        );

        (wake_group, id)
    }

    fn remove_wake_group(&self, koid: zx::Koid) {
        let WakeGroups(inner) = self;
        assert!(inner.lock().wake_groups.remove(&koid).is_some());
    }

    pub(crate) fn data_notifier(&self, wake_group: &WakeGroupId) -> Option<DataNotifier> {
        let Self(inner) = self;
        let wake_groups = &inner.lock().wake_groups;
        let Some(WakeGroupInputs { data_notifier, rx_leases: _, suspend_events: _, metrics: _ }) =
            wake_groups.get(&wake_group.koid)
        else {
            warn!("could not attach socket to nonexistent wake group {wake_group:?}");
            return None;
        };
        Some(data_notifier.clone())
    }

    /// Delegates an RX wake lease to every wake group.
    ///
    /// A group that has seen a data notification but whose client has not woken
    /// holds the first delegated lease it sees. A group that had not observed
    /// its client asleep when the system suspended holds every lease until the
    /// system resumes. The lease is relinquished once every group has dropped
    /// it.
    ///
    /// Callers must only delegate a lease once every frame it covers has been
    /// processed to avoid lost wakeups (see [`wait_for_data`]).
    pub(crate) fn delegate_rx_lease(&self, lease: RxLease, ctx: C) {
        let Self(inner) = self;
        let lease = Arc::new(DelegatedRxLease::new(lease, ctx));
        for WakeGroupInputs { data_notifier: _, rx_leases, suspend_events: _, metrics: _ } in
            inner.lock().wake_groups.values()
        {
            // The group's task may have been dropped before it started
            // serving.
            let _: Result<(), mpsc::TrySendError<Arc<DelegatedRxLease<C>>>> =
                rx_leases.unbounded_send(Arc::clone(&lease));
        }
    }
}

impl WakeGroups<BindingsCtx> {
    pub(crate) async fn serve_provider(
        ctx: BindingsCtx,
        mut stream: fnet_power::WakeGroupProviderRequestStream,
    ) -> Result<(), fidl::Error> {
        while let Some(request) = stream.try_next().await? {
            let fnet_power::WakeGroupProviderRequest::CreateWakeGroup {
                options,
                wake_watcher,
                responder,
            } = request;
            let fnet_power::WakeGroupOptions { debug_name, __source_breaking } = options;

            let debug_name = debug_name.unwrap_or_else(|| {
                static COUNTER: AtomicUsize = AtomicUsize::new(0);
                format!("wake-group-{}", COUNTER.fetch_add(1, Ordering::Relaxed))
            });
            let id = ctx.wake_groups.create_wake_group(ctx.clone(), debug_name, wake_watcher);

            responder
                .send(fnet_power::CreateWakeGroupResponse {
                    token: Some(fnet_resources::WakeGroupToken { token: id.token }),
                    __source_breaking: fidl::marker::SourceBreaking,
                })
                .unwrap_or_log("failed to respond to CreateWakeGroup");
        }
        Ok(())
    }

    fn create_wake_group(
        &self,
        ctx: BindingsCtx,
        debug_name: String,
        wake_watcher: zx::EventPair,
    ) -> WakeGroupId {
        let (wake_group, id) = self.register_wake_group(debug_name, wake_watcher);

        info!("creating wake group '{}' {id:?}", wake_group.metrics.name);

        let wake_groups = self.clone();
        let _: fasync::JoinHandle<()> = fasync::Scope::current().spawn(async move {
            let metrics = Arc::clone(&wake_group.metrics);
            let Err(reason) = wake_group.serve(wake_groups, ctx).await;
            let name = &metrics.name;
            match reason {
                WakeGroupShutdownReason::WakeWatcherClosed => {
                    info!(
                        "wake group '{name}' koid={:?} closing because of client closure",
                        metrics.koid
                    );
                }
                WakeGroupShutdownReason::AwakeAndAsleepAsserted => {
                    warn!(
                        "closing wake group '{name}' koid={:?} because both AWAKE and ASLEEP \
                         signals set",
                        metrics.koid
                    );
                }
            }
        });

        id
    }
}

pub(crate) struct WakeGroupId {
    token: zx::Event,
    koid: zx::Koid,
}

impl fmt::Debug for WakeGroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { token: _, koid } = self;

        write!(f, "WakeGroupId(koid={koid:?})")
    }
}

impl WakeGroupId {
    fn new() -> Self {
        let token = zx::Event::create();
        token.signal(zx::Signals::NONE, GROUP_IDLE_SIGNAL).expect("signal doesn't fail");
        let koid = token.koid().expect("get koid of wake group token");
        Self { token, koid }
    }

    fn duplicate_for_client(&self) -> Self {
        let Self { token, koid } = self;
        let token = token
            .duplicate_handle(zx::Rights::TRANSFER | zx::Rights::DUPLICATE | zx::Rights::WAIT)
            .expect("must be able to duplicate wake group token");

        Self { token, koid: *koid }
    }
}

impl From<fnet_resources::WakeGroupToken> for WakeGroupId {
    fn from(token: fnet_resources::WakeGroupToken) -> Self {
        let fnet_resources::WakeGroupToken { token } = token;
        let koid = token.koid().expect("get koid of wake group token");
        Self { token, koid }
    }
}

/// An [`RxLease`] delegated to the netstack, which counts itself as
/// delegated on creation and dropped once relinquished.
struct DelegatedRxLease<C: CounterContext<PowerCounters>> {
    _lease: RxLease,
    ctx: C,
}

impl<C: CounterContext<PowerCounters>> DelegatedRxLease<C> {
    fn new(lease: RxLease, ctx: C) -> Self {
        ctx.counters().delegated_rx_leases.increment();

        Self { _lease: lease, ctx }
    }
}

impl<C: CounterContext<PowerCounters>> Drop for DelegatedRxLease<C> {
    fn drop(&mut self) {
        let Self { _lease: _, ctx } = self;

        // Increment the counter before _lease closes its handle so that
        // observers of the handle's PEER_CLOSED (e.g. tests) always read the
        // updated count.
        trace!("dropping delegated rx power lease");
        ctx.counters().dropped_rx_leases.increment();
    }
}

/// Asserts [`GROUP_WAKEUP_SIGNAL`] (and clears [`GROUP_IDLE_SIGNAL`]) on a wake
/// group's token for as long as it is held.
struct WakeSignalGuard<'a>(&'a zx::Event);

impl<'a> WakeSignalGuard<'a> {
    fn raise(token: &'a zx::Event) -> Self {
        token.signal(GROUP_IDLE_SIGNAL, GROUP_WAKEUP_SIGNAL).expect("signal doesn't fail");
        Self(token)
    }
}

impl Drop for WakeSignalGuard<'_> {
    fn drop(&mut self) {
        let Self(token) = self;
        token.signal(GROUP_WAKEUP_SIGNAL, GROUP_IDLE_SIGNAL).expect("signal doesn't fail");
    }
}

#[derive(Debug)]
struct WakeGroup<C: CounterContext<PowerCounters>> {
    metrics: Arc<WakeGroupMetrics>,
    id: WakeGroupId,
    data_watcher: DataWatcher,
    wake_watcher: zx::EventPair,
    rx_leases: mpsc::UnboundedReceiver<Arc<DelegatedRxLease<C>>>,
    suspend_events: mpsc::UnboundedReceiver<SuspendEvent>,
}

/// Returns a future that completes once `data_watcher` is notified, dropping
/// any delegated RX wake leases it dequeues before then.
///
/// Returns a delegated RX wake lease if one won the race with the data
/// notification. We'd rather not do that and avoid it if the data notification
/// won the race. This is to say: It's possible there's a lease in rx_leases on
/// a return value of `None`.
fn wait_for_data<L>(
    data_watcher: &DataWatcher,
    rx_leases: &mut (impl Stream<Item = L> + Unpin),
) -> impl Future<Output = Option<L>> {
    let mut data_fut = data_watcher.wait();

    futures::future::poll_fn(move |cx| {
        if data_fut.poll_unpin(cx).is_ready() {
            return Poll::Ready(None);
        }

        loop {
            let lease = futures::ready!(rx_leases.poll_next_unpin(cx))
                .expect("rx lease channel outlives wake group task");

            if data_fut.poll_unpin(cx).is_ready() {
                return Poll::Ready(Some(lease));
            }
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientState {
    Awake,
    Asleep,
}

impl ClientState {
    fn target_signal(self) -> zx::Signals {
        match self {
            ClientState::Awake => WAITER_AWAKE_SIGNAL,
            ClientState::Asleep => WAITER_ASLEEP_SIGNAL,
        }
    }

    fn conflicting_signal(self) -> zx::Signals {
        match self {
            ClientState::Awake => WAITER_ASLEEP_SIGNAL,
            ClientState::Asleep => WAITER_AWAKE_SIGNAL,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WakeGroupShutdownReason {
    WakeWatcherClosed,
    AwakeAndAsleepAsserted,
}

async fn wait_for_client_state(
    wake_watcher: &zx::EventPair,
    state: ClientState,
) -> Result<(), WakeGroupShutdownReason> {
    let signals = fasync::OnSignals::new(
        wake_watcher,
        state.target_signal() | zx::Signals::EVENTPAIR_PEER_CLOSED,
    )
    .await
    .expect("OnSignals doesn't fail");

    if signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED) {
        Err(WakeGroupShutdownReason::WakeWatcherClosed)
    } else if signals.contains(state.conflicting_signal()) {
        Err(WakeGroupShutdownReason::AwakeAndAsleepAsserted)
    } else {
        Ok(())
    }
}

impl<C: CounterContext<PowerCounters> + Send + Sync + 'static> WakeGroup<C> {
    fn new(
        name: String,
        data_watcher: DataWatcher,
        wake_watcher: zx::EventPair,
        rx_leases: mpsc::UnboundedReceiver<Arc<DelegatedRxLease<C>>>,
        suspend_events: mpsc::UnboundedReceiver<SuspendEvent>,
    ) -> Self {
        let id = WakeGroupId::new();
        let metrics = Arc::new(WakeGroupMetrics::new(name, id.koid));

        Self { metrics, id, data_watcher, wake_watcher, rx_leases, suspend_events }
    }

    async fn serve(
        self,
        wake_groups: WakeGroups<C>,
        ctx: impl CounterContext<PowerCounters>,
    ) -> Result<!, WakeGroupShutdownReason> {
        let Self { metrics, id, data_watcher, wake_watcher, mut rx_leases, mut suspend_events } =
            self;
        let name = &metrics.name;
        let WakeGroupId { token, koid: _ } = &id;

        struct WakingState<'a, L> {
            // NOTE: Drop signal before held_lease so GROUP_WAKEUP_SIGNAL is
            // cleared and GROUP_IDLE_SIGNAL is raised before releasing the
            // RX wake lease.
            signal: WakeSignalGuard<'a>,
            held_lease: Option<L>,
            waking_since: fasync::MonotonicInstant,
            warn_timer: fasync::Interval,
        }

        enum WakeGroupState<'a, L> {
            Awake,
            Asleep,
            Waking(WakingState<'a, L>),
            SystemSuspended,
        }

        // Start by assuming the client is awake. If they're asleep we'll catch
        // it immediately during the loop.
        let mut state = WakeGroupState::Awake;

        let _cleanup = scopeguard::guard((wake_groups, &id), |(wake_groups, id)| {
            // Note that sockets that were attached to this wake group still
            // hold onto their DataNotifiers, but without a data watcher, those
            // notifications are no-ops.
            wake_groups.remove_wake_group(id.koid);
            debug!("removed wake group '{name}' {id:?}");
        });

        let mut next_suspend_event = async || {
            suspend_events.next().await.expect("suspend event channel outlives wake group task")
        };

        loop {
            state = match state {
                WakeGroupState::Awake => {
                    // Other side is (probably) running. There's nothing for us
                    // to do except wait for them to suspend.
                    futures::select_biased! {
                        res = wait_for_client_state(&wake_watcher, ClientState::Asleep).fuse() => {
                            res?;

                            data_watcher.reset();
                            debug!("wake group '{name}' {id:?} client fell asleep");
                            metrics.set_state(LiveWakeGroupState::Asleep);

                            WakeGroupState::Asleep
                        }
                        event = next_suspend_event().fuse() => {
                            match event {
                                SuspendEvent::Suspending(ack) => {
                                    // NOTE: Data that arrives after this reset
                                    // but before the client falls asleep causes
                                    // a spurious wakeup on resume. The
                                    // alternative is missing data notifications
                                    // on resume if we haven't seen the client
                                    // suspend yet.
                                    data_watcher.reset();
                                    debug!("wake group '{name}' {id:?} system suspended");
                                    metrics.set_state(LiveWakeGroupState::SystemSuspended);
                                    // Completing the sender may fail on
                                    // shutdown because the power worker
                                    // teardown isn't synchronized with us.
                                    let _: Result<(), ()> = ack.send(());

                                    WakeGroupState::SystemSuspended
                                }
                                SuspendEvent::Resumed => WakeGroupState::Awake,
                            }
                        }
                        lease = rx_leases.next() => {
                            let _: Arc<DelegatedRxLease<C>> =
                                lease.expect("rx lease channel outlives wake group task");

                            WakeGroupState::Awake
                        }
                    }
                }
                WakeGroupState::Asleep => {
                    // Bias in favor of client wakeup. In that case, raising the
                    // wake signal is pointless.
                    futures::select_biased! {
                        res = wait_for_client_state(&wake_watcher, ClientState::Awake).fuse() => {
                            res?;

                            // The other side woke up without us. Nothing left to do here.
                            debug!("wake group '{name}' {id:?} client woke spontaneously");
                            metrics.set_state(LiveWakeGroupState::Awake);
                            metrics.update_counters(&ctx, |c| c.spontaneous_wakeups.increment());

                            WakeGroupState::Awake
                        }
                        lease = wait_for_data(&data_watcher, &mut rx_leases).fuse() => {
                            let holding_rx_lease = lease.is_some();
                            metrics.set_state(LiveWakeGroupState::Waking { holding_rx_lease });
                            metrics.update_counters(&ctx, |c| {
                                c.data_wakeups.increment();
                                if holding_rx_lease {
                                    c.rx_leases_retained.increment();
                                }
                            });
                            // Assert the wake signal to wake up the other side.
                            let signal = WakeSignalGuard::raise(token);
                            debug!(
                                "notified wake group '{name}' {id:?} of incoming data; \
                                 has_lease={holding_rx_lease}",
                            );

                            WakeGroupState::Waking(WakingState {
                                signal,
                                held_lease: lease,
                                waking_since: fasync::MonotonicInstant::now(),
                                warn_timer: fasync::Interval::new(WAKE_WARN_INTERVAL),
                            })
                        }
                        event = next_suspend_event().fuse() => {
                            if let SuspendEvent::Suspending(ack) = event {
                                let _: Result<(), ()> = ack.send(());
                            }

                            WakeGroupState::Asleep
                        }
                    }
                }
                WakeGroupState::Waking(mut waking) => {
                    futures::select_biased! {
                        res = wait_for_client_state(&wake_watcher, ClientState::Awake).fuse() => {
                            res?;

                            let WakingState {
                                signal,
                                held_lease,
                                waking_since: _,
                                warn_timer: _,
                            } = waking;

                            metrics.set_state(LiveWakeGroupState::Awake);
                            // Deassert wake signal. When the other side is awake, we
                            // assume they're capable of staying awake until they're
                            // done processing the incoming data.
                            drop(signal);
                            let had_lease = held_lease.is_some();
                            drop(held_lease);
                            debug!(
                                "wake group '{name}' {id:?} client awake; \
                                 deasserted wake signal; had_lease={had_lease}",
                            );

                            WakeGroupState::Awake
                        }
                        () = waking.warn_timer.select_next_some() => {
                            let elapsed_secs = (fasync::MonotonicInstant::now()
                                - waking.waking_since)
                                .into_seconds();
                            let has_lease = waking.held_lease.is_some();
                            warn!(
                                "wake group '{name}' {id:?} still waking after {elapsed_secs}s; \
                                 has_lease={has_lease}",
                            );

                            WakeGroupState::Waking(waking)
                        }
                        // The client is being woken, and the wake signal is
                        // cleared only once the client is awake.
                        event = next_suspend_event().fuse() => {
                            if let SuspendEvent::Suspending(ack) = event {
                                let _: Result<(), ()> = ack.send(());
                            }

                            WakeGroupState::Waking(waking)
                        }
                        // Hold just the first lease and drop the rest.
                        lease = rx_leases.next() => {
                            let lease = lease.expect("rx lease channel outlives wake group task");
                            if waking.held_lease.is_none() {
                                debug!("wake group '{name}' {id:?} retained rx wake lease");
                                metrics.record_rx_lease_retained(&ctx);
                                waking.held_lease = Some(lease);
                            }

                            WakeGroupState::Waking(waking)
                        }
                    }
                }
                WakeGroupState::SystemSuspended => {
                    match next_suspend_event().await {
                        SuspendEvent::Suspending(ack) => {
                            warn!(
                                "wake group '{name}' {id:?} told to suspend while already suspended"
                            );
                            let _: Result<(), ()> = ack.send(());

                            WakeGroupState::SystemSuspended
                        }
                        // The Asleep state checks for an awake client before
                        // acting on pending data, so an awake client moves
                        // on to Awake without raising the wake signal.
                        SuspendEvent::Resumed => {
                            debug!("wake group '{name}' {id:?} system resumed");
                            metrics.set_state(LiveWakeGroupState::Asleep);

                            WakeGroupState::Asleep
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod testutils {
    use super::*;

    use futures::task::Poll;
    use zx::Peered as _;

    impl CounterContext<PowerCounters> for Arc<PowerCounters> {
        fn counters(&self) -> &PowerCounters {
            self
        }
    }

    pub(crate) fn assert_wake_signal_clear(token: &zx::Event) {
        let observed = token
            .wait_one(GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL, zx::MonotonicInstant::INFINITE_PAST)
            .unwrap();
        assert_eq!(observed & (GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL), GROUP_IDLE_SIGNAL);
    }

    pub(crate) fn assert_wake_signal_set(token: &zx::Event) {
        let observed = token
            .wait_one(GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL, zx::MonotonicInstant::INFINITE_PAST)
            .unwrap();
        assert_eq!(observed & (GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL), GROUP_WAKEUP_SIGNAL);
    }

    /// A wake group registered with a [`WakeGroups`], along with everything a
    /// test needs to drive it.
    pub(crate) struct TestWakeGroup {
        /// Stands in for the client, signaling its power state to the group.
        /// `None` once the client has gone away.
        signaller: Option<zx::EventPair>,
        id: WakeGroupId,
        pub(crate) notifier: DataNotifier,
        /// Boxed rather than spawned as an [`fasync::Task`] so the executor
        /// only polls the group when [`Self::run_until_stalled`] or
        /// [`Self::run_until_shutdown`] is called.
        serve_fut: futures::future::LocalBoxFuture<'static, Result<!, WakeGroupShutdownReason>>,
    }

    impl TestWakeGroup {
        pub(crate) fn new<C: CounterContext<PowerCounters> + Send + Sync + 'static>(
            wake_groups: &WakeGroups<C>,
            name: &str,
        ) -> Self {
            Self::new_with_counters(wake_groups, name, Arc::<PowerCounters>::default())
        }

        pub(super) fn new_with_counters<
            C: CounterContext<PowerCounters> + Send + Sync + 'static,
            CC: CounterContext<PowerCounters> + 'static,
        >(
            wake_groups: &WakeGroups<C>,
            name: &str,
            ctx: CC,
        ) -> Self {
            let (wake_watcher_observer, signaller) = zx::EventPair::create();
            // Clients start out awake.
            signaller.signal_peer(zx::Signals::NONE, WAITER_AWAKE_SIGNAL).unwrap();

            let (wake_group, id) =
                wake_groups.register_wake_group(name.to_string(), wake_watcher_observer);
            let notifier = wake_groups.data_notifier(&id).expect("newly registered wake group");

            Self {
                signaller: Some(signaller),
                id,
                notifier,
                serve_fut: wake_group.serve(wake_groups.clone(), ctx).boxed_local(),
            }
        }

        pub(crate) fn token(&self) -> &zx::Event {
            &self.id.token
        }

        fn signaller(&self) -> &zx::EventPair {
            self.signaller.as_ref().expect("client has gone away")
        }

        pub(crate) fn suspend_client(&self) {
            self.signaller().signal_peer(WAITER_AWAKE_SIGNAL, WAITER_ASLEEP_SIGNAL).unwrap();
        }

        pub(super) fn wake_client(&self) {
            self.signaller().signal_peer(WAITER_ASLEEP_SIGNAL, WAITER_AWAKE_SIGNAL).unwrap();
        }

        /// Closes the client end of the wake watcher, which the group observes
        /// as the client going away for good.
        pub(super) fn close_client(&mut self) {
            drop(self.signaller.take().expect("client has already gone away"));
        }

        /// Violates the protocol by claiming to be awake and asleep at once.
        pub(super) fn raise_conflicting_client_states(&self) {
            self.signaller()
                .signal_peer(zx::Signals::NONE, WAITER_AWAKE_SIGNAL | WAITER_ASLEEP_SIGNAL)
                .unwrap();
        }

        pub(super) fn koid(&self) -> zx::Koid {
            self.id.koid
        }

        pub(super) fn is_registered(&self, wake_groups: &WakeGroups<Arc<PowerCounters>>) -> bool {
            wake_groups.0.lock().wake_groups.contains_key(&self.id.koid)
        }

        /// Lets the group's serving task observe everything that has happened
        /// to it, asserting that it stays alive.
        pub(crate) fn run_until_stalled(&mut self, exec: &mut fasync::TestExecutor) {
            assert_eq!(exec.run_until_stalled(&mut self.serve_fut), Poll::Pending);
        }

        /// Lets the group's serving task observe everything that has happened
        /// to it, asserting that it shuts down for `reason`.
        pub(super) fn run_until_shutdown(
            &mut self,
            exec: &mut fasync::TestExecutor,
            reason: WakeGroupShutdownReason,
        ) {
            assert_eq!(exec.run_until_stalled(&mut self.serve_fut), Poll::Ready(Err(reason)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use fidl_fuchsia_hardware_network as fhardware_network;
    use test_case::{test_case, test_matrix};

    use crate::bindings::waker::testutils::{
        TestWakeGroup, assert_wake_signal_clear, assert_wake_signal_set,
    };

    type WakeGroups = super::WakeGroups<Arc<PowerCounters>>;

    /// Delegates a newly created lease to `wake_groups` and returns the peer
    /// handle.
    fn delegate_rx_lease(wake_groups: &WakeGroups, counters: &Arc<PowerCounters>) -> zx::EventPair {
        let (lease, peer) = zx::EventPair::create();
        let lease = RxLease::new(fhardware_network::DelegatedRxLeaseHandle::Eventpair(lease));
        wake_groups.delegate_rx_lease(lease, Arc::clone(counters));
        peer
    }

    fn assert_lease_held(peer: &zx::EventPair) {
        assert_matches!(
            peer.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
    }

    fn assert_lease_relinquished(peer: &zx::EventPair) {
        let observed = peer
            .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
            .unwrap();
        assert!(observed.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TriggerShutdownWhen {
        BeforeSuspend,
        DuringSuspend,
        AfterData,
        WhileSystemSuspended,
    }

    enum ShutdownTrigger {
        DropWaker,
        RaiseInvalidSignals,
    }

    #[test_matrix(
        [
            TriggerShutdownWhen::BeforeSuspend,
            TriggerShutdownWhen::DuringSuspend,
            TriggerShutdownWhen::AfterData,
            TriggerShutdownWhen::WhileSystemSuspended,
        ],
        [
            ShutdownTrigger::DropWaker,
            ShutdownTrigger::RaiseInvalidSignals,
        ]
    )]
    fn wake_group_shutdown_triggers(
        shutdown_when: TriggerShutdownWhen,
        shutdown_trigger: ShutdownTrigger,
    ) {
        let mut exec = fasync::TestExecutor::new();

        let wake_groups = WakeGroups::default();
        let mut group = TestWakeGroup::new(&wake_groups, "test-group");

        // State machine is waiting for the client to signal it's asleep.
        group.run_until_stalled(&mut exec);

        let mut held_lease_peer = None;
        match shutdown_when {
            TriggerShutdownWhen::BeforeSuspend => {}
            TriggerShutdownWhen::WhileSystemSuspended => {
                // Suspend the system while the client is still awake, so the
                // group stops watching the client until the system resumes.
                let suspend_fut = wake_groups.suspend();
                group.run_until_stalled(&mut exec);
                assert_eq!(suspend_fut.now_or_never(), Some(()));
            }
            TriggerShutdownWhen::DuringSuspend | TriggerShutdownWhen::AfterData => {
                group.suspend_client();
                // State machine is waiting for data to come in or the client to
                // wake.
                group.run_until_stalled(&mut exec);

                if shutdown_when == TriggerShutdownWhen::AfterData {
                    group.notifier.notify();
                    let peer = delegate_rx_lease(&wake_groups, &Arc::default());
                    // State machine is waiting for the client to wake up after
                    // we assert the wake signal.
                    group.run_until_stalled(&mut exec);
                    assert_wake_signal_set(group.token());
                    assert_lease_held(&peer);
                    held_lease_peer = Some(peer);
                }
            }
        }

        let expected_reason = match shutdown_trigger {
            ShutdownTrigger::DropWaker => {
                group.close_client();
                WakeGroupShutdownReason::WakeWatcherClosed
            }
            ShutdownTrigger::RaiseInvalidSignals => {
                group.raise_conflicting_client_states();
                WakeGroupShutdownReason::AwakeAndAsleepAsserted
            }
        };

        if shutdown_when == TriggerShutdownWhen::WhileSystemSuspended {
            // Not observed until the system resumes.
            group.run_until_stalled(&mut exec);
            wake_groups.resume();
        }
        // A group that shuts down with a suspend notice outstanding must not
        // keep blocking system suspension.
        let suspend_fut = wake_groups.suspend();

        group.run_until_shutdown(&mut exec, expected_reason);
        assert!(!group.is_registered(&wake_groups));
        assert_wake_signal_clear(group.token());
        if let Some(peer) = &held_lease_peer {
            assert_lease_relinquished(peer);
        }
        assert_eq!(suspend_fut.now_or_never(), Some(()));
    }

    #[test_case(false; "without_pre_suspend_notification")]
    #[test_case(true; "with_pre_suspend_notification")]
    fn wake_group_happy_path_signals(notify_before_suspend: bool) {
        let mut exec = fasync::TestExecutor::new();

        let wake_groups = WakeGroups::default();
        let mut group = TestWakeGroup::new(&wake_groups, "test-group");
        assert_wake_signal_clear(group.token());

        group.run_until_stalled(&mut exec);
        assert_wake_signal_clear(group.token());

        // If a notification comes in before the client suspends, the netstack
        // shouldn't assert the wake signal, either immediately or after the
        // client does suspend.
        if notify_before_suspend {
            group.notifier.notify();
            group.run_until_stalled(&mut exec);
            assert_wake_signal_clear(group.token());
        }

        group.suspend_client();
        group.run_until_stalled(&mut exec);
        assert_wake_signal_clear(group.token());

        group.notifier.notify();
        group.run_until_stalled(&mut exec);
        assert_wake_signal_set(group.token());

        group.wake_client();
        group.run_until_stalled(&mut exec);
        assert_wake_signal_clear(group.token());
    }

    #[test]
    fn waking_group_holds_first_rx_lease_across_system_suspend() {
        let mut exec = fasync::TestExecutor::new();

        let wake_groups = WakeGroups::default();
        let mut group = TestWakeGroup::new(&wake_groups, "test-group");
        group.run_until_stalled(&mut exec);

        group.suspend_client();
        group.run_until_stalled(&mut exec);
        group.notifier.notify();
        let first = delegate_rx_lease(&wake_groups, &Arc::default());
        group.run_until_stalled(&mut exec);

        // A system suspend/resume cycle while the client is waking doesn't
        // release the held lease.
        let suspend_fut = wake_groups.suspend();
        group.run_until_stalled(&mut exec);
        assert_eq!(suspend_fut.now_or_never(), Some(()));
        wake_groups.resume();

        // A waking group holds only the first lease it gets.
        let second = delegate_rx_lease(&wake_groups, &Arc::default());
        group.run_until_stalled(&mut exec);
        assert_lease_held(&first);
        assert_lease_relinquished(&second);
    }

    #[test_case(false, false, true, false; "client_awake_with_data")]
    #[test_case(false, true, false, false; "client_asleep_without_data")]
    #[test_case(false, true, true, true; "client_asleep_with_data")]
    #[test_case(true, true, false, false; "client_asleep_with_stale_data")]
    fn system_suspend_before_client_observed_asleep(
        notify_before_suspend: bool,
        client_asleep: bool,
        notify_while_suspended: bool,
        expect_wake: bool,
    ) {
        let mut exec = fasync::TestExecutor::new();

        let wake_groups = WakeGroups::default();
        let mut group = TestWakeGroup::new(&wake_groups, "test-group");
        group.run_until_stalled(&mut exec);

        if notify_before_suspend {
            group.notifier.notify();
            group.run_until_stalled(&mut exec);
        }

        let suspend_fut = wake_groups.suspend();
        group.run_until_stalled(&mut exec);
        assert_eq!(suspend_fut.now_or_never(), Some(()));

        if client_asleep {
            group.suspend_client();
        }
        if notify_while_suspended {
            group.notifier.notify();
        }
        let peer = delegate_rx_lease(&wake_groups, &Arc::default());
        group.run_until_stalled(&mut exec);
        // Nothing happens until the group learns that the system resumed.
        assert_wake_signal_clear(group.token());
        assert_lease_held(&peer);

        wake_groups.resume();
        group.run_until_stalled(&mut exec);
        if expect_wake {
            assert_wake_signal_set(group.token());
            assert_lease_held(&peer);
        } else {
            assert_wake_signal_clear(group.token());
            assert_lease_relinquished(&peer);
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SuspendWhile {
        /// The group has observed the client asleep.
        Asleep,
        /// The client is asleep, but the group hasn't run since.
        AsleepUnobserved,
        /// The group has raised the wake signal for the asleep client.
        Waking,
    }

    #[test_matrix(
        [SuspendWhile::Asleep, SuspendWhile::AsleepUnobserved, SuspendWhile::Waking],
        [false, true]
    )]
    fn system_suspend_after_client_observed_asleep(
        suspend_while: SuspendWhile,
        resume_before_data: bool,
    ) {
        let mut exec = fasync::TestExecutor::new();

        let wake_groups = WakeGroups::default();
        let mut group = TestWakeGroup::new(&wake_groups, "test-group");
        group.run_until_stalled(&mut exec);

        group.suspend_client();
        match suspend_while {
            SuspendWhile::Asleep => group.run_until_stalled(&mut exec),
            SuspendWhile::AsleepUnobserved => {}
            SuspendWhile::Waking => {
                group.run_until_stalled(&mut exec);
                group.notifier.notify();
                group.run_until_stalled(&mut exec);
                assert_wake_signal_set(group.token());
            }
        }

        // Only the group's serving task acknowledges the suspend notice.
        let mut suspend_fut = wake_groups.suspend();
        assert_eq!((&mut suspend_fut).now_or_never(), None);
        group.run_until_stalled(&mut exec);
        assert_eq!(suspend_fut.now_or_never(), Some(()));

        if resume_before_data {
            wake_groups.resume();
            group.run_until_stalled(&mut exec);
            match suspend_while {
                SuspendWhile::Asleep | SuspendWhile::AsleepUnobserved => {
                    assert_wake_signal_clear(group.token())
                }
                SuspendWhile::Waking => assert_wake_signal_set(group.token()),
            }
        }

        // Data wakes the client whether or not the system has resumed.
        group.notifier.notify();
        group.run_until_stalled(&mut exec);
        assert_wake_signal_set(group.token());

        if !resume_before_data {
            wake_groups.resume();
            group.run_until_stalled(&mut exec);
            assert_wake_signal_set(group.token());
        }

        group.wake_client();
        group.run_until_stalled(&mut exec);
        assert_wake_signal_clear(group.token());
    }

    #[test]
    fn rx_lease_shared_by_all_waking_groups() {
        let mut exec = fasync::TestExecutor::new();

        let counters = Arc::<PowerCounters>::default();
        let wake_groups = WakeGroups::default();
        let mut first = TestWakeGroup::new(&wake_groups, "first");
        let mut second = TestWakeGroup::new(&wake_groups, "second");

        for group in [&mut first, &mut second] {
            group.suspend_client();
            group.run_until_stalled(&mut exec);
            group.notifier.notify();
            group.run_until_stalled(&mut exec);
            assert_wake_signal_set(group.token());
        }

        let peer = delegate_rx_lease(&wake_groups, &counters);
        for group in [&mut first, &mut second] {
            group.run_until_stalled(&mut exec);
        }

        first.wake_client();
        first.run_until_stalled(&mut exec);
        assert_wake_signal_clear(first.token());
        assert_lease_held(&peer);

        second.wake_client();
        second.run_until_stalled(&mut exec);
        assert_wake_signal_clear(second.token());
        assert_lease_relinquished(&peer);
        assert_eq!(counters.dropped_rx_leases.get(), 1);
    }

    #[test]
    fn wait_for_data_keeps_lease_that_raced_with_notification() {
        let mut exec = fasync::TestExecutor::new();

        let (watcher, notifier) = DataWatcher::new();
        let (lease, _peer) = zx::EventPair::create();

        // Deliver the notification while the lease is being dequeued, i.e.
        // after the data future was found pending but before it is polled
        // again.
        let mut leases = futures::stream::iter([lease]).inspect(|_| notifier.notify());
        assert_matches!(
            exec.run_until_stalled(&mut wait_for_data(&watcher, &mut leases)),
            Poll::Ready(Some(_))
        );
    }

    #[test]
    fn wake_group_inspect_counters_and_live_state() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_boot_to_mono_offset(zx::BootDuration::from_seconds(10));
        let created_nanos = fasync::BootInstant::now().into_nanos();

        let counters = Arc::<PowerCounters>::default();
        let wake_groups = WakeGroups::default();
        let mut group1 =
            TestWakeGroup::new_with_counters(&wake_groups, "dup", Arc::clone(&counters));
        let mut group2 =
            TestWakeGroup::new_with_counters(&wake_groups, "dup", Arc::clone(&counters));
        group1.run_until_stalled(&mut exec);
        group2.run_until_stalled(&mut exec);

        let inspect_tree = |wake_groups: &WakeGroups, counters: &PowerCounters| {
            let inspector = fuchsia_inspect::Inspector::default();
            let mut fuchsia_inspector =
                diagnostics_traits::FuchsiaInspector::<()>::new(inspector.root());
            fuchsia_inspector.record_inspectable("Counters", counters);
            fuchsia_inspector.record_inspectable("WakeGroups", wake_groups);

            inspector
        };

        let koid1 = group1.koid().raw_koid();
        let koid2 = group2.koid().raw_koid();
        assert_ne!(koid1, koid2);

        // Self-loops do not advance LastTransitionBootNanos.
        let step = zx::MonotonicDuration::from_seconds(1);
        exec.set_fake_time(exec.now() + step);
        let dropped_while_awake = delegate_rx_lease(&wake_groups, &counters);
        group1.run_until_stalled(&mut exec);
        group2.run_until_stalled(&mut exec);
        assert_lease_relinquished(&dropped_while_awake);

        let inspector = inspect_tree(&wake_groups, &counters);
        let koid1_str = koid1.to_string();
        let koid2_str = koid2.to_string();
        diagnostics_assertions::assert_data_tree!(@executor exec, inspector, "root": {
            "Counters": {
                DelegatedRxLeases: 1u64,
                DroppedRxLeases: 1u64,
                "WakeGroups": {
                    RxLeasesRetained: 0u64,
                    DataWakeups: 0u64,
                    SpontaneousWakeups: 0u64,
                },
            },
            "WakeGroups": {
                koid1_str.clone() => {
                    Name: "dup",
                    State: "Awake",
                    LastTransitionBootNanos: created_nanos,
                    "Counters": {
                        RxLeasesRetained: 0u64,
                        DataWakeups: 0u64,
                        SpontaneousWakeups: 0u64,
                    },
                },
                koid2_str.clone() => {
                    Name: "dup",
                    State: "Awake",
                    LastTransitionBootNanos: created_nanos,
                    "Counters": {
                        RxLeasesRetained: 0u64,
                        DataWakeups: 0u64,
                        SpontaneousWakeups: 0u64,
                    },
                },
            },
        });

        // Awake -> Asleep -> Awake (spontaneous wakeup).
        exec.set_fake_time(exec.now() + step);
        group1.suspend_client();
        group1.run_until_stalled(&mut exec);
        let asleep_nanos = fasync::BootInstant::now().into_nanos();
        let inspector = inspect_tree(&wake_groups, &counters);
        diagnostics_assertions::assert_data_tree!(@executor exec, inspector, "root": contains {
            "WakeGroups": contains {
                koid1_str.clone() => contains {
                    State: "Asleep",
                    LastTransitionBootNanos: asleep_nanos,
                },
            },
        });

        exec.set_fake_time(exec.now() + step);
        group1.wake_client();
        group1.run_until_stalled(&mut exec);
        let spontaneous_nanos = fasync::BootInstant::now().into_nanos();
        let inspector = inspect_tree(&wake_groups, &counters);
        diagnostics_assertions::assert_data_tree!(@executor exec, inspector, "root": contains {
            "WakeGroups": contains {
                koid1_str.clone() => contains {
                    State: "Awake",
                    LastTransitionBootNanos: spontaneous_nanos,
                    "Counters": contains {
                        SpontaneousWakeups: 1u64,
                    },
                },
            },
        });

        // Awake -> SystemSuspended -> Asleep.
        let suspend_fut = wake_groups.suspend();
        group1.run_until_stalled(&mut exec);
        group2.run_until_stalled(&mut exec);
        assert_eq!(suspend_fut.now_or_never(), Some(()));

        let inspector = inspect_tree(&wake_groups, &counters);
        diagnostics_assertions::assert_data_tree!(@executor exec, inspector, "root": contains {
            "WakeGroups": contains {
                koid1_str.clone() => contains {
                    State: "SystemSuspended",
                },
            },
        });

        exec.set_fake_time(exec.now() + step);
        wake_groups.resume();
        group1.suspend_client();
        group1.run_until_stalled(&mut exec);
        group2.run_until_stalled(&mut exec);
        let resumed_nanos = fasync::BootInstant::now().into_nanos();

        let inspector = inspect_tree(&wake_groups, &counters);
        diagnostics_assertions::assert_data_tree!(@executor exec, inspector, "root": contains {
            "WakeGroups": contains {
                koid1_str.clone() => contains {
                    State: "Asleep",
                    LastTransitionBootNanos: resumed_nanos,
                },
            },
        });

        // Asleep -> Waking without a lease.
        exec.set_fake_time(exec.now() + step);
        group1.notifier.notify();
        group1.run_until_stalled(&mut exec);
        let waking_nanos = fasync::BootInstant::now().into_nanos();
        let inspector = inspect_tree(&wake_groups, &counters);
        diagnostics_assertions::assert_data_tree!(@executor exec, inspector, "root": contains {
            "WakeGroups": contains {
                koid1_str.clone() => contains {
                    State: "WakingWithoutLease",
                    LastTransitionBootNanos: waking_nanos,
                    "Counters": {
                        RxLeasesRetained: 0u64,
                        DataWakeups: 1u64,
                        SpontaneousWakeups: 1u64,
                    },
                },
            },
        });

        // Latch first lease while Waking, then ignore second lease without
        // advancing LastTransitionBootNanos.
        exec.set_fake_time(exec.now() + step);
        let first_lease = delegate_rx_lease(&wake_groups, &counters);
        let second_lease = delegate_rx_lease(&wake_groups, &counters);
        group1.run_until_stalled(&mut exec);
        group2.run_until_stalled(&mut exec);
        assert_lease_held(&first_lease);
        assert_lease_relinquished(&second_lease);

        let inspector = inspect_tree(&wake_groups, &counters);
        diagnostics_assertions::assert_data_tree!(@executor exec, inspector, "root": contains {
            "Counters": contains {
                DelegatedRxLeases: 3u64,
                DroppedRxLeases: 2u64,
            },
            "WakeGroups": contains {
                koid1_str.clone() => contains {
                    State: "WakingWithLease",
                    LastTransitionBootNanos: waking_nanos,
                    "Counters": {
                        RxLeasesRetained: 1u64,
                        DataWakeups: 1u64,
                        SpontaneousWakeups: 1u64,
                    },
                },
            },
        });

        // Waking -> Awake drops the lease and returns to Awake.
        exec.set_fake_time(exec.now() + step);
        group1.wake_client();
        group1.run_until_stalled(&mut exec);
        let awake_nanos = fasync::BootInstant::now().into_nanos();
        assert_lease_relinquished(&first_lease);
        let inspector = inspect_tree(&wake_groups, &counters);
        diagnostics_assertions::assert_data_tree!(@executor exec, inspector, "root": contains {
            "Counters": contains {
                DelegatedRxLeases: 3u64,
                DroppedRxLeases: 3u64,
            },
            "WakeGroups": contains {
                koid1_str => contains {
                    State: "Awake",
                    LastTransitionBootNanos: awake_nanos,
                },
            },
        });

        // Close group1: live node disappears while aggregate counters persist.
        group1.close_client();
        group1.run_until_shutdown(&mut exec, WakeGroupShutdownReason::WakeWatcherClosed);

        let inspector = inspect_tree(&wake_groups, &counters);
        diagnostics_assertions::assert_data_tree!(@executor exec, inspector, "root": {
            "Counters": {
                DelegatedRxLeases: 3u64,
                DroppedRxLeases: 3u64,
                "WakeGroups": {
                    RxLeasesRetained: 1u64,
                    DataWakeups: 1u64,
                    SpontaneousWakeups: 2u64,
                },
            },
            "WakeGroups": {
                koid2_str => {
                    Name: "dup",
                    State: "Awake",
                    LastTransitionBootNanos: resumed_nanos,
                    "Counters": {
                        RxLeasesRetained: 0u64,
                        DataWakeups: 0u64,
                        SpontaneousWakeups: 1u64,
                    },
                },
            },
        });
    }

    #[test]
    fn waking_watchdog_timer() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let start = fasync::MonotonicInstant::from_nanos(1_000_000_000);
        exec.set_fake_time(start);

        let counters = Arc::new(PowerCounters::default());
        let wake_groups = WakeGroups::default();
        let mut group = TestWakeGroup::new(&wake_groups, "watchdog");

        group.suspend_client();
        group.run_until_stalled(&mut exec);
        assert_eq!(fasync::TestExecutor::next_timer(), None);

        // Entering Waking arms the 10-second periodic watchdog.
        group.notifier.notify();
        group.run_until_stalled(&mut exec);
        assert_eq!(fasync::TestExecutor::next_timer(), Some(start + WAKE_WARN_INTERVAL));

        // Retaining an RX lease while Waking preserves the original interval
        // deadline instead of resetting the watchdog.
        let five_secs = zx::MonotonicDuration::from_seconds(5);
        exec.set_fake_time(start + five_secs);
        let lease = delegate_rx_lease(&wake_groups, &counters);
        group.run_until_stalled(&mut exec);
        assert_eq!(fasync::TestExecutor::next_timer(), Some(start + WAKE_WARN_INTERVAL));

        // Firing at +10s stays Waking and schedules the next tick at +20s.
        exec.set_fake_time(start + WAKE_WARN_INTERVAL);
        assert!(exec.wake_expired_timers());
        group.run_until_stalled(&mut exec);
        assert_wake_signal_set(group.token());
        assert_lease_held(&lease);
        assert_eq!(
            fasync::TestExecutor::next_timer(),
            Some(start + WAKE_WARN_INTERVAL + WAKE_WARN_INTERVAL)
        );

        // Waking -> Awake drops the interval timer.
        group.wake_client();
        group.run_until_stalled(&mut exec);
        assert_eq!(fasync::TestExecutor::next_timer(), None);
    }
}
