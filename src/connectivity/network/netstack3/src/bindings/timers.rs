// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::cmp;
use std::collections::BinaryHeap;
use std::fmt::Debug;
use std::pin::pin;
use std::sync::atomic::{self, AtomicI64, AtomicUsize};
use std::sync::{Arc, Weak};

use async_utils::futures::YieldToExecutorOnce;
use fidl_fuchsia_power_system as fpower_system;
use fidl_fuchsia_time_alarms as falarms;
use fuchsia_async as fasync;
use futures::channel::{mpsc, oneshot};
use futures::future::{FusedFuture as _, OptionFuture};
use futures::{FutureExt, StreamExt as _};
use log::{trace, warn};
use netstack3_core::{TimerType, WakeTimer};
use static_assertions::const_assert_eq;

use crate::bindings::BindingsCtx;
use crate::bindings::sync::CoreMutex;
use crate::bindings::time::{BootStackTime, StackTime};
use crate::bindings::util::{NeedsDataNotifier, NeedsDataWatcher, ScopeExt as _};

pub(crate) use scheduled_instant::ScheduledInstant;

/// A special time (in nanoseconds) that is used as a marker for an unscheduled
/// timer.
const UNSCHEDULED_SENTINEL_NANOS: i64 = i64::MAX;

const_assert_eq!(fasync::MonotonicInstant::INFINITE.into_nanos(), UNSCHEDULED_SENTINEL_NANOS);
const_assert_eq!(fasync::BootInstant::INFINITE.into_nanos(), UNSCHEDULED_SENTINEL_NANOS);

/// The alarm ID used with `fuchsia.time.alarms.WakeAlarms` for Netstack3's
/// wake timer dispatcher.
const WAKE_ALARM_ID: &str = "netstack3-wake-timer";

/// The maximum number of timers that will fire without yielding to the
/// executor.
///
/// This allows us to yield time to other tasks if there's a thundering herd of
/// timers firing at the same time.
const YIELD_TIMER_COUNT: usize = 10;

/// Abstraction over instant types supported by [`TimerDispatcher`].
pub(crate) trait TimerInstant:
    Copy + Clone + Ord + Eq + Debug + Send + Sync + 'static
{
    /// A special sentinel value used as a marker for an unscheduled timer.
    const UNSCHEDULED_SENTINEL: Self;

    fn now() -> Self;
    fn from_nanos(nanos: i64) -> Self;
    fn into_nanos(self) -> i64;
    fn new_timer(self) -> fasync::Timer;
    fn reset_timer(timer: &mut std::pin::Pin<Box<fasync::Timer>>, time: Self);
}

impl TimerInstant for StackTime {
    const UNSCHEDULED_SENTINEL: Self = StackTime::new(fasync::MonotonicInstant::INFINITE);

    fn now() -> Self {
        StackTime::now()
    }

    fn from_nanos(nanos: i64) -> Self {
        StackTime::new(fasync::MonotonicInstant::from_nanos(nanos))
    }

    fn into_nanos(self) -> i64 {
        self.into_fuchsia_time().into_nanos()
    }

    fn new_timer(self) -> fasync::Timer {
        fasync::Timer::new(self.into_fuchsia_time())
    }

    fn reset_timer(timer: &mut std::pin::Pin<Box<fasync::Timer>>, time: Self) {
        timer.as_mut().reset(time.into_fuchsia_time());
    }
}

impl TimerInstant for BootStackTime {
    const UNSCHEDULED_SENTINEL: Self = BootStackTime::new(fasync::BootInstant::INFINITE);

    fn now() -> Self {
        BootStackTime::now()
    }

    fn from_nanos(nanos: i64) -> Self {
        BootStackTime::new(fasync::BootInstant::from_nanos(nanos))
    }

    fn into_nanos(self) -> i64 {
        self.into_fuchsia_time().into_nanos()
    }

    fn new_timer(self) -> fasync::Timer {
        fasync::Timer::new(self.into_fuchsia_time())
    }

    fn reset_timer(timer: &mut std::pin::Pin<Box<fasync::Timer>>, time: Self) {
        *timer = Box::pin(fasync::Timer::new(time.into_fuchsia_time()));
    }
}

pub(crate) struct TimerDispatcher<T, TT: TimerType> {
    inner: Arc<TimerDispatcherInner<T, TT>>,
}

impl<T, TT: TimerType> Default for TimerDispatcher<T, TT> {
    fn default() -> Self {
        let notifier = NeedsDataNotifier::default();
        let watcher = notifier.watcher();
        Self {
            inner: Arc::new(TimerDispatcherInner {
                timer_count: AtomicUsize::new(0),
                state: CoreMutex::new(TimerDispatcherState {
                    heap: BinaryHeap::new(),
                    notifier: Some(notifier),
                    watcher: Some(watcher),
                }),
            }),
        }
    }
}

impl<T, TT> TimerDispatcher<T, TT>
where
    T: Clone + Send + Sync + Debug + 'static,
    TT: TimerType + 'static,
    TT::Instant<BindingsCtx>: TimerInstant,
{
    /// Spawns a local-timer worker for this `TimerDispatcher`.
    ///
    /// The worker task will only end when `stop` is called on this
    /// `TimerDispatcher`.
    ///
    /// `handler` is called whenever a timer is fired.
    ///
    /// # Panics
    ///
    /// Panics if this `TimerDispatcher` has already been spawned. Panics if
    /// `scope` is already cancelled when `spawn` is called.
    pub(crate) fn spawn<H: FnMut(T, UniqueTimerId<T>) + Send + Sync + 'static>(
        &self,
        scope: &fasync::ScopeHandle,
        handler: H,
    ) -> fasync::JoinHandle<()> {
        let guard = scope.active_guard().expect("scope cancelled");
        let watcher =
            self.inner.state.lock().watcher.take().expect("timer dispatcher already spawned");
        scope.spawn_guarded_assert_cancelled(
            guard,
            Self::worker(handler, watcher, Arc::clone(&self.inner)),
        )
    }

    /// Creates a new timer with identifier `dispatch` on this `dispatcher`.
    pub(crate) fn new_timer(&self, dispatch: T) -> Timer<T, TT> {
        let _: usize = self.inner.timer_count.fetch_add(1, atomic::Ordering::SeqCst);
        Timer {
            heap: Arc::clone(&self.inner),
            state: Arc::new(TimerState {
                dispatch,
                scheduled: AtomicI64::new(
                    TT::Instant::<BindingsCtx>::UNSCHEDULED_SENTINEL.into_nanos(),
                ),
                gc_generation: AtomicUsize::new(0),
            }),
            _no_clone: NoCloneGuard,
        }
    }

    /// Stops this timer dispatcher.
    ///
    /// This causes a task previously returned by [`TimerDispatcher::spawn`] or
    /// [`TimerDispatcher::spawn_wake`] to complete.
    ///
    /// # Panics
    ///
    /// If `stop` was already called.
    pub(crate) fn stop(&self) {
        assert!(self.inner.state.lock().notifier.take().is_some(), "dispatcher already closed");
    }

    async fn worker<H: FnMut(T, UniqueTimerId<T>)>(
        mut handler: H,
        mut watcher: NeedsDataWatcher,
        inner: Arc<TimerDispatcherInner<T, TT>>,
    ) {
        let mut timer_scheduled_instant = None;
        let mut timer = futures::future::pending().left_future();
        let mut gc_generation = 0;
        loop {
            let mut watcher_next = watcher.next().fuse();
            futures::select! {
                () = timer => {
                    timer_scheduled_instant = None;
                }
                w = watcher_next => {
                    match w {
                        Some(()) => (),
                        // Dispatcher is closed, break the loop.
                        None => break,
                    }
                }
            }

            let (next_wakeup, heap_len) = Self::check_timer_heap(&mut handler, &inner.state).await;
            trace!("next wakeup = {:?}, heap_len = {heap_len}", next_wakeup);
            // Update our timer to wake at the next wake up time according to
            // the heap.
            if std::mem::replace(&mut timer_scheduled_instant, next_wakeup) != next_wakeup {
                if let Some(next_wakeup) = next_wakeup {
                    let next_wakeup: TT::Instant<BindingsCtx> = next_wakeup.into_inner();
                    match &mut timer {
                        futures::future::Either::Left(futures::future::Pending { .. }) => {
                            timer = Box::pin(next_wakeup.new_timer()).right_future();
                        }
                        futures::future::Either::Right(timer) => {
                            TT::Instant::<BindingsCtx>::reset_timer(timer, next_wakeup);
                        }
                    }
                } else {
                    // If we don't have a next wakeup time, it means we don't
                    // need a timer scheduled. We run this loop whenever a) The
                    // fuchsia-async timer fires or b) the watcher notifier gets
                    // pinged. For case (a) we don't need to touch the
                    // fuchsia-async timer. For case (b), from Timer::schedule
                    // we know that the notifier doesn't get pinged when
                    // _descheduling_, meaning some valid timers should be in
                    // the heap. We can't quite fully assert on the conditions
                    // here because timers could've been cancelled before we got
                    // enough time to service the ping. In that case the cheaper
                    // thing to do is to just allow the fuchsia-async timer to
                    // fire spuriously in the future in the worst case. This
                    // should cause less thrash with the global fuchsia-async
                    // timer heap.
                    //
                    // Note that the fuchsia-async timer is simply a wake up
                    // source, it merely acts as a trigger for us to re-evaluate
                    // the next timer to fire in the heap.
                }
            }

            Self::maybe_gc_timer_heap(&inner, heap_len, &mut gc_generation);
        }
        // Cleanup everything on the heap before returning.
        inner.state.lock().heap.clear();
    }

    /// Triggers a heap GC sweep if `heap_len` exceeds twice the target heap
    /// size.
    fn maybe_gc_timer_heap(
        inner: &TimerDispatcherInner<T, TT>,
        heap_len: usize,
        gc_generation: &mut usize,
    ) {
        // Our target heap size is the number of timers we have alive, capped
        // to a minimum size to avoid too much GC thrash.
        //
        // We'll run a GC on the heap whenever we hit twice the target size, at
        // which point we expect the GC to bring the number of entries down to
        // around the target size.
        let target_heap_len =
            inner.timer_count.load(atomic::Ordering::SeqCst).max(MIN_TARGET_HEAP_SIZE);
        if heap_len > target_heap_len * 2 {
            *gc_generation += 1;
            let after = Self::gc_timer_heap(&inner.state, *gc_generation);
            trace!(
                "timer gc gen({}) triggered with heap_len={}, target={}, after={}",
                *gc_generation, heap_len, target_heap_len, after
            );
        }
    }

    /// Walks the timer heap, removing any stale entries that might have
    /// accumulated due to timer scheduling/cancelation thrash.
    ///
    /// Returns the heap length after GC.
    fn gc_timer_heap(
        inner: &CoreMutex<TimerDispatcherState<T, TT::Instant<BindingsCtx>>>,
        generation: usize,
    ) -> usize {
        let mut guard = inner.lock();
        let TimerDispatcherState { heap, notifier: _, watcher: _ } = &mut *guard;
        heap.retain(|TimeAndValue { time, value }| {
            let current = TT::Instant::<BindingsCtx>::from_nanos(
                value.scheduled.load(atomic::Ordering::SeqCst),
            );
            // Retain all the entries that are still valid.
            match ScheduledEntryValidity::new(current, *time) {
                ScheduledEntryValidity::Valid | ScheduledEntryValidity::ValidForLaterTime => {
                    // Only keep entries that we haven't seen yet on this GC
                    // sweep. It is possible to observe many `ValidForLaterTime`
                    // entries for a single timer and we want to keep only one
                    // of them.
                    value.gc_generation.swap(generation, atomic::Ordering::SeqCst) != generation
                }
                ScheduledEntryValidity::Invalid => false,
            }
        });
        heap.len()
    }

    /// Checks the timer heap, firing any elapsed timers.
    ///
    /// When `TT::WAKES_SYSTEM` is `true`, stale or rescheduled-later entries at
    /// the front of the heap are discarded or re-heaped immediately so the
    /// returned next wakeup always reflects a currently scheduled timer and we
    /// avoid spurious system wakes. For non-wake timers, stale entries are left
    /// in place to avoid extra timer reschedules.
    ///
    /// Returns the next wakeup time for the worker task and the total number of
    /// entries in the internal heap.
    async fn check_timer_heap<H: FnMut(T, UniqueTimerId<T>)>(
        handler: &mut H,
        inner: &CoreMutex<TimerDispatcherState<T, TT::Instant<BindingsCtx>>>,
    ) -> (Option<ScheduledInstant<TT::Instant<BindingsCtx>>>, usize) {
        let mut fired_count = 0;
        loop {
            let (dispatch, unique_id) = {
                let mut guard = inner.lock();
                let TimerDispatcherState { heap, notifier: _, watcher: _ } = &mut *guard;
                let heap_len = heap.len();
                let Some(mut front) = heap.peek_mut() else {
                    // Nothing to wait for.
                    return (None, heap_len);
                };
                if !front.should_fire_at(TT::Instant::<BindingsCtx>::now()) {
                    if TT::WAKES_SYSTEM {
                        let current = TT::Instant::<BindingsCtx>::from_nanos(
                            front.value.scheduled.load(atomic::Ordering::SeqCst),
                        );
                        match ScheduledEntryValidity::new(current, front.time) {
                            ScheduledEntryValidity::Valid => {
                                return (ScheduledInstant::new(front.time), heap_len);
                            }
                            ScheduledEntryValidity::Invalid => {
                                let _: TimerScheduledEntry<T, TT::Instant<BindingsCtx>> =
                                    std::collections::binary_heap::PeekMut::pop(front);
                                continue;
                            }
                            ScheduledEntryValidity::ValidForLaterTime => {
                                front.time = current;
                                drop(front);
                                continue;
                            }
                        }
                    }
                    // Wait until the time at the front of the heap to fire.
                    return (ScheduledInstant::new(front.time), heap_len);
                }
                // NB: This is an associated function, probably because
                // PeekMut implements Deref.
                let front = std::collections::binary_heap::PeekMut::pop(front);
                match front.try_fire() {
                    TryFireResult::Fire(d, u) => (d, u),
                    TryFireResult::Ignore => continue,
                    TryFireResult::Reschedule(r) => {
                        heap.push(r);
                        continue;
                    }
                }
            };
            trace!("firing timer {dispatch:?}");
            handler(dispatch, unique_id);
            fired_count += 1;
            if fired_count % YIELD_TIMER_COUNT == 0 {
                YieldToExecutorOnce::new().await;
            }
        }
    }
}

/// A handle used to wait until any pending `WakeAlarms` setup has been
/// confirmed by the server before suspending the system.
pub(crate) struct WakeTimerSuspendHandle {
    sender: mpsc::UnboundedSender<oneshot::Sender<()>>,
}

impl WakeTimerSuspendHandle {
    #[cfg(test)]
    pub(crate) fn new_closed_for_test() -> Self {
        let (sender, _receiver) = mpsc::unbounded();
        Self { sender }
    }

    /// Flushes any pending wake timer updates and waits until the latest
    /// `WakeAlarms::SetAndWait` call's `NotifySetupDone` event has been
    /// signaled (or no wake alarm setup is in flight).
    pub(crate) fn suspend(&self) -> impl futures::Future<Output = ()> + use<> {
        let (done_tx, done_rx) = oneshot::channel();
        let rx = match self.sender.unbounded_send(done_tx) {
            Ok(()) => Some(done_rx),
            Err(mpsc::TrySendError { .. }) => None,
        };
        async move {
            if let Some(done_rx) = rx {
                let _: Result<(), oneshot::Canceled> = done_rx.await;
            }
        }
    }
}

impl<T: Clone + Send + Sync + Debug + 'static> TimerDispatcher<T, WakeTimer> {
    /// Spawns a wake-alarm worker for this `TimerDispatcher`.
    ///
    /// When `wake_alarms` is `Some`, uses `fuchsia.time.alarms.WakeAlarms` so
    /// the system wakes from suspension when a timer expires. If `wake_alarms`
    /// is `None` or the protocol fails (for example, because the optional
    /// capability is not routed), falls back to local boot-timeline
    /// `fuchsia_async::Timer`s.
    ///
    /// Returns the worker's [`fasync::JoinHandle`] and a
    /// [`WakeTimerSuspendHandle`] that can be awaited during `BeforeSuspend`
    /// to ensure any pending wake alarm setup completes before suspension.
    ///
    /// # Panics
    ///
    /// Panics if this `TimerDispatcher` has already been spawned. Panics if
    /// `scope` is already cancelled when `spawn_wake` is called.
    pub(crate) fn spawn_wake<H: FnMut(T, UniqueTimerId<T>) + Send + Sync + 'static>(
        &self,
        scope: &fasync::ScopeHandle,
        wake_alarms: Option<falarms::WakeAlarmsProxy>,
        handler: H,
    ) -> (fasync::JoinHandle<()>, WakeTimerSuspendHandle) {
        let guard = scope.active_guard().expect("scope cancelled");
        let watcher =
            self.inner.state.lock().watcher.take().expect("timer dispatcher already spawned");
        let (suspend_tx, suspend_rx) = mpsc::unbounded();
        let handle = scope.spawn_guarded_assert_cancelled(
            guard,
            Self::wake_worker(handler, watcher, Arc::clone(&self.inner), wake_alarms, suspend_rx),
        );
        (handle, WakeTimerSuspendHandle { sender: suspend_tx })
    }

    async fn wake_worker<H: FnMut(T, UniqueTimerId<T>)>(
        mut handler: H,
        mut watcher: NeedsDataWatcher,
        inner: Arc<TimerDispatcherInner<T, WakeTimer>>,
        mut wake_alarms: Option<falarms::WakeAlarmsProxy>,
        suspend_rx: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    ) {
        let mut timer_scheduled_instant: Option<ScheduledInstant<BootStackTime>> = None;
        let mut local_timer = pin!(OptionFuture::default());
        let mut wake_alarm_fut = pin!(OptionFuture::default());
        // Resolves when the `WakeAlarms` server signals the `NotifySetupDone`
        // event for the most recently sent `SetAndWait` request, confirming
        // that the wake alarm has been programmed. Holds any `keep_alive` lease
        // from a previously fired alarm until setup completes, and is cleared
        // once signaled, superseded, cancelled, or when `wake_alarm_fut`
        // completes.
        let mut alarm_scheduled_fut = pin!(OptionFuture::default());
        let mut suspend_rx = suspend_rx.fuse();
        // Active `BeforeSuspend` barriers waiting for all pending wake-timer
        // updates to be processed and confirmed via `alarm_scheduled_fut`
        // before the system is allowed to suspend.
        let mut pending_suspend_waiters: Vec<oneshot::Sender<()>> = Vec::new();
        let mut gc_generation = 0;
        loop {
            let mut watcher_next = watcher.next().fuse();
            let mut keep_alive: Option<fpower_system::LeaseToken> = None;
            futures::select! {
                res = local_timer => {
                    let () = res.expect("OptionFuture never yields None in select!");
                    timer_scheduled_instant = None;
                    local_timer.set(None.into());
                }
                res = wake_alarm_fut => {
                    let res = res.expect("OptionFuture never yields None in select!");
                    timer_scheduled_instant = None;
                    wake_alarm_fut.set(None.into());
                    alarm_scheduled_fut.set(None.into());
                    match res {
                        Ok(Ok(lease)) => {
                            keep_alive = Some(lease);
                        }
                        Ok(Err(falarms::WakeAlarmsError::Dropped)) => {
                            trace!("wake alarm dropped");
                        }
                        Ok(Err(err)) => {
                            warn!(
                                "WakeAlarms::SetAndWait returned error {err:?}; \
                                falling back to non-wake boot timers"
                            );
                            wake_alarms = None;
                        }
                        Err(err) => {
                            warn!(
                                "WakeAlarms::SetAndWait FIDL error {err}; \
                                falling back to non-wake boot timers"
                            );
                            wake_alarms = None;
                        }
                    }
                }
                signal_res = alarm_scheduled_fut => {
                    let signal_res =
                        signal_res.expect("OptionFuture never yields None in select!");
                    alarm_scheduled_fut.set(None.into());
                    if let Err(err) = signal_res {
                        warn!("error waiting for WakeAlarms NotifySetupDone signal: {err}");
                    }
                }
                waiter = suspend_rx.select_next_some() => {
                    pending_suspend_waiters.push(waiter);
                }
                w = watcher_next => {
                    match w {
                        Some(()) => (),
                        // Dispatcher is closed, break the loop.
                        None => break,
                    }
                }
            }

            let (next_wakeup, heap_len) = Self::check_timer_heap(&mut handler, &inner.state).await;
            trace!("wake timer next wakeup = {:?}, heap_len = {heap_len}", next_wakeup);
            if std::mem::replace(&mut timer_scheduled_instant, next_wakeup) != next_wakeup {
                match next_wakeup {
                    Some(next_wakeup) => {
                        let deadline = next_wakeup.into_inner().into_fuchsia_time();
                        if let Some(proxy) = wake_alarms.as_ref() {
                            let event = zx::Event::create();
                            let server_event = event
                                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                .expect("failed to duplicate NotifySetupDone event");
                            let setup_keep_alive = keep_alive.take();
                            let on_signal_fut = async move {
                                let res =
                                    fasync::OnSignals::new(event, zx::Signals::EVENT_SIGNALED)
                                        .await;
                                drop(setup_keep_alive);
                                res
                            };
                            alarm_scheduled_fut.set(Some(on_signal_fut.fuse()).into());
                            let mode = falarms::SetMode::NotifySetupDone(server_event);
                            let set_and_wait_fut =
                                proxy.set_and_wait(deadline.into_zx(), mode, WAKE_ALARM_ID).fuse();
                            wake_alarm_fut.set(Some(set_and_wait_fut).into());
                        } else {
                            local_timer.set(Some(fasync::Timer::new(deadline).fuse()).into());
                        }
                    }
                    None => {
                        alarm_scheduled_fut.set(None.into());
                        if let Some(proxy) = wake_alarms.as_ref() {
                            if let Err(err) = proxy.cancel(WAKE_ALARM_ID) {
                                warn!(
                                    "WakeAlarms::Cancel FIDL error {err}; \
                                    falling back to non-wake boot timers"
                                );
                                wake_alarms = None;
                                wake_alarm_fut.set(None.into());
                            }
                            // Keep polling `wake_alarm_fut` when `cancel` succeeds so we
                            // drain the `Dropped` error or immediately drop any keep-alive
                            // lease if the alarm fired concurrently with cancellation.
                        }
                        local_timer.set(None.into());
                    }
                }
            }

            // Drop any remaining keep_alive lease after expired timers have
            // been handled and the next wake alarm has been armed or cancelled.
            drop(keep_alive);

            // Unblock any pending `BeforeSuspend` waiters only after the heap
            // has been reconciled above and no `NotifySetupDone` signal is
            // still pending. This single check handles idle suspends, newly
            // armed alarms that raced with `BeforeSuspend`, cancellations, and
            // `SetAndWait` completions/errors.
            if alarm_scheduled_fut.is_terminated() {
                for waiter in pending_suspend_waiters.drain(..) {
                    let _: Result<(), ()> = waiter.send(());
                }
            }

            Self::maybe_gc_timer_heap(&inner, heap_len, &mut gc_generation);
        }
        if let Some(proxy) = wake_alarms.as_ref() {
            let _: Result<(), fidl::Error> = proxy.cancel(WAKE_ALARM_ID);
        }
        // Cleanup everything on the heap before returning.
        inner.state.lock().heap.clear();
    }
}

struct TimerDispatcherState<T, I> {
    heap: BinaryHeap<TimerScheduledEntry<T, I>>,
    // Notifier is removed on close.
    notifier: Option<NeedsDataNotifier>,
    // Watcher is taken on spawn.
    watcher: Option<NeedsDataWatcher>,
}

struct TimerDispatcherInner<T, TT: TimerType> {
    timer_count: AtomicUsize,
    state: CoreMutex<TimerDispatcherState<T, TT::Instant<BindingsCtx>>>,
}

/// A reusable struct to place a value and a timestamp in a [`BinaryHeap`].
///
/// Its `Ord` implementation is tuned to make [`BinaryHeap`] a min heap.
struct TimeAndValue<I, T> {
    time: I,
    value: T,
}

// Boilerplate to implement a heap entry.
impl<I: PartialEq, T> PartialEq for TimeAndValue<I, T> {
    fn eq(&self, other: &Self) -> bool {
        self.time == other.time
    }
}

impl<I: Eq, T> Eq for TimeAndValue<I, T> {}

impl<I: Ord, T> Ord for TimeAndValue<I, T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Note that we flip the argument order here to make the `BinaryHeap` a
        // min heap.
        Ord::cmp(&other.time, &self.time)
    }
}

impl<I: Ord, T> PartialOrd for TimeAndValue<I, T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(Ord::cmp(self, other))
    }
}

/// An entry in the [`TimerDispatcher`] heap.
type TimerScheduledEntry<T, I> = TimeAndValue<I, Arc<TimerState<T>>>;

/// The validity state of a [`TimerScheduledEntry`].
enum ScheduledEntryValidity {
    /// This entry is valid and can cause a timer to fire.
    Valid,
    /// This entry is valid at a later time, loaded from the timer state.
    ValidForLaterTime,
    /// This entry is invalid and can be discarded.
    Invalid,
}

impl ScheduledEntryValidity {
    /// Evaluates the validity of a scheduled entry with `current_value` and
    /// cached `scheduled_entry`.
    fn new<I: TimerInstant>(current_value: I, scheduled_entry: I) -> Self {
        if current_value == I::UNSCHEDULED_SENTINEL {
            return Self::Invalid;
        }
        match current_value.cmp(&scheduled_entry) {
            // If the timer state is holding a time before the one originally
            // scheduled, this is a stale timer entry. We should ignore it.
            cmp::Ordering::Less => Self::Invalid,
            cmp::Ordering::Equal => Self::Valid,
            // If the timer state is holding a time later than the originally
            // scheduled, it needs to be replaced in the heap to be fired later.
            cmp::Ordering::Greater => Self::ValidForLaterTime,
        }
    }
}

impl<T: Clone, I: TimerInstant> TimerScheduledEntry<T, I> {
    /// Consumes the entry in an attempt to fire the timer.
    fn try_fire(self) -> TryFireResult<T, I> {
        let Self { value: timer_state, time: scheduled_for } = self;
        match timer_state.scheduled.compare_exchange(
            scheduled_for.into_nanos(),
            I::UNSCHEDULED_SENTINEL.into_nanos(),
            atomic::Ordering::SeqCst,
            atomic::Ordering::SeqCst,
        ) {
            // We may only fire the timer if the timer state is holding the same
            // value that it had when it was put into the heap.
            Ok(_) => TryFireResult::Fire(
                timer_state.dispatch.clone(),
                UniqueTimerId(Arc::downgrade(&timer_state)),
            ),
            Err(next) => {
                let next = I::from_nanos(next);
                match ScheduledEntryValidity::new(next, scheduled_for) {
                    // If the timer state is valid for a later time, we need to
                    // put it back into the heap to be fired later.
                    ScheduledEntryValidity::ValidForLaterTime => {
                        TryFireResult::Reschedule(Self { value: timer_state, time: next })
                    }
                    // Ignore stale and invalid entries.
                    ScheduledEntryValidity::Invalid => TryFireResult::Ignore,
                    // The valid case, when the current and scheduled_for times
                    // are the same is covered by the Ok arm above.
                    ScheduledEntryValidity::Valid => unreachable!(),
                }
            }
        }
    }

    /// Returns whether this entry should fire for the current time.
    fn should_fire_at(&self, now: I) -> bool {
        self.time <= now
    }
}

/// The result of operating a valid timer entry.
enum TryFireResult<T, I> {
    /// Fire this timer with the provided dispatch id.
    Fire(T, UniqueTimerId<T>),
    /// Timer entry is stale, ignore it.
    Ignore,
    /// Reschedule with this new entry.
    Reschedule(TimerScheduledEntry<T, I>),
}

/// The state kept in each timer.
struct TimerState<T> {
    /// Schedule holds the most up to date desired wake up time for a timer.
    ///
    /// This value is atomically read and compared to the cached time in
    /// [`TimeAndValue`] to validate the desired wake up time hasn't changed.
    scheduled: AtomicI64,
    dispatch: T,
    // State kept with each timer to help GC.
    gc_generation: AtomicUsize,
}

/// This type is preventing [`Timer`] from evolving poorly and deriving `Clone`.
struct NoCloneGuard;

/// A timer handle created by [`TimerDispatcher`].
///
/// `T` is the dispatch ID yielded when the timer fires, and `TT` is the
/// [`TimerType`](netstack3_core::TimerType) marker identifying the timer's
/// timeline and wake behavior.
pub(crate) struct Timer<T, TT: TimerType> {
    state: Arc<TimerState<T>>,
    heap: Arc<TimerDispatcherInner<T, TT>>,
    /// This type must not become Clone, see explanation in [`Timer::schedule`].
    _no_clone: NoCloneGuard,
}

pub(crate) struct UniqueTimerId<T>(Weak<TimerState<T>>);

impl<T> PartialEq for UniqueTimerId<T> {
    fn eq(&self, other: &Self) -> bool {
        let Self(this) = self;
        let Self(other) = other;
        Weak::ptr_eq(this, other)
    }
}

impl<T> Eq for UniqueTimerId<T> {}

impl<T, TT: TimerType> Debug for Timer<T, TT> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Many structs in core that use timers are self-referential so we need
        // to be careful in the Debug impl here, especially around the opaque
        // type T.
        let Self { state, heap: _, _no_clone: _ } = self;
        let TimerState { scheduled, dispatch: _, gc_generation: _ } = &**state;
        let scheduled = scheduled.load(atomic::Ordering::Relaxed);
        let scheduled = (scheduled != UNSCHEDULED_SENTINEL_NANOS).then_some(scheduled);
        f.debug_struct("Timer").field("scheduled", &scheduled).finish_non_exhaustive()
    }
}

impl<T, TT: TimerType> Drop for Timer<T, TT> {
    fn drop(&mut self) {
        let _: i64 = self.cancel_raw();
        let _: usize = self.heap.timer_count.fetch_sub(1, atomic::Ordering::SeqCst);
    }
}

impl<T, TT: TimerType> Timer<T, TT> {
    /// Cancels the timer and returns the previously scheduled timestamp in
    /// nanoseconds, or [`UNSCHEDULED_SENTINEL_NANOS`] if it was not scheduled.
    ///
    /// This is separated from [`Timer::cancel`] so [`Drop::drop`] can cancel
    /// the timer without requiring a [`TimerInstant`] bound.
    fn cancel_raw(&mut self) -> i64 {
        let prev = self.state.scheduled.swap(UNSCHEDULED_SENTINEL_NANOS, atomic::Ordering::SeqCst);
        if TT::WAKES_SYSTEM && prev != UNSCHEDULED_SENTINEL_NANOS {
            // For wake timers, notify the worker if we cancelled the timer at
            // the front of the heap so the underlying WakeAlarm can be
            // cancelled or rescheduled instead of waking the system spuriously.
            let guard = self.heap.state.lock();
            let TimerDispatcherState { heap, notifier, watcher: _ } = &*guard;
            if let Some(notifier) = notifier.as_ref()
                && heap.peek().is_some_and(|c| Arc::ptr_eq(&c.value, &self.state))
            {
                notifier.schedule();
            }
        }
        prev
    }

    pub(crate) fn unique_id(&self) -> UniqueTimerId<T> {
        UniqueTimerId(Arc::downgrade(&self.state))
    }
}

impl<T, TT: TimerType> Timer<T, TT>
where
    TT::Instant<BindingsCtx>: TimerInstant,
{
    pub(crate) fn schedule(
        &mut self,
        when: TT::Instant<BindingsCtx>,
    ) -> Option<ScheduledInstant<TT::Instant<BindingsCtx>>> {
        let prev = TT::Instant::<BindingsCtx>::from_nanos(
            self.state.scheduled.swap(when.into_nanos(), atomic::Ordering::SeqCst),
        );

        // CRITICAL SECTION HERE.
        //
        // A timer *cannot* be cloned because there must be only one instance of
        // it that can schedule; the cloned state may only be used by the heap
        // to invalidate, by setting the scheduled time to infinite future.
        //
        // If we raced with a different scheduling operation here the simple
        // check to see if the previous value is in the future could cause
        // problems.
        //
        // Given no cloning, the race here is prevented because the timer heap
        // only writes infinite future and always checks it against the expected
        // scheduled time. So if this timer was in the heap and it just fired,
        // then the heap will take care of rescheduling it for the future if it
        // was pushed later in time or drop it if it was pushed earlier in time.
        // Those actions are compatible with what we do below: do nothing if
        // we're re-scheduling for a later moment in time and push back to the
        // heap otherwise.
        //
        // Note that cancelation will never hit this branch because it's the
        // maximum value.
        if prev > when {
            // If the new timer is for an earlier moment in time, then we need
            // to put this in the heap; the old entry will eventually be a
            // no-op.
            let mut guard = self.heap.state.lock();
            let wake_notifier = {
                let TimerDispatcherState { heap, notifier, watcher: _ } = &mut *guard;
                if let Some(notifier) = notifier.as_ref() {
                    let front = heap.peek().map(|c| c.time);
                    heap.push(TimerScheduledEntry { time: when, value: Arc::clone(&self.state) });
                    // Wake the timer task whenever the front of the heap changes.
                    (front != heap.peek().map(|c| c.time)).then_some(notifier)
                } else {
                    // Avoid doing any work if the notifier is gone, that means
                    // the timer is going away.
                    warn!("TimerDispatcher is closed, timer will not fire");
                    None
                }
            };
            if let Some(notifier) = wake_notifier {
                notifier.schedule();
            }
        } else if TT::WAKES_SYSTEM && prev < when {
            // For wake timers, notify the worker if we postponed the timer at
            // the front of the heap so the underlying WakeAlarm can be
            // rescheduled instead of waking the system spuriously.
            let guard = self.heap.state.lock();
            let TimerDispatcherState { heap, notifier, watcher: _ } = &*guard;
            if let Some(notifier) = notifier.as_ref()
                && heap.peek().is_some_and(|c| Arc::ptr_eq(&c.value, &self.state))
            {
                notifier.schedule();
            }
        }
        ScheduledInstant::new(prev)
    }

    pub(crate) fn cancel(&mut self) -> Option<ScheduledInstant<TT::Instant<BindingsCtx>>> {
        ScheduledInstant::new(TT::Instant::<BindingsCtx>::from_nanos(self.cancel_raw()))
    }

    pub(crate) fn scheduled_time(&self) -> Option<ScheduledInstant<TT::Instant<BindingsCtx>>> {
        ScheduledInstant::new(TT::Instant::<BindingsCtx>::from_nanos(
            self.state.scheduled.load(atomic::Ordering::SeqCst),
        ))
    }
}

const MIN_TARGET_HEAP_SIZE: usize = 10;

/// A separate module for [`ScheduledInstant`] so it can't be constructed
/// violating its invariants.
mod scheduled_instant {
    use crate::bindings::time::{BootStackTime, StackTime};

    use super::TimerInstant;

    /// A time that stands as a witness for a valid schedule time.
    ///
    /// It can only be constructed with a [`TimerInstant`] that is not
    /// [`TimerInstant::UNSCHEDULED_SENTINEL`].
    #[derive(Eq, PartialEq, Copy, Clone)]
    pub(crate) struct ScheduledInstant<I>(I);

    impl<I: TimerInstant> std::fmt::Debug for ScheduledInstant<I> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let Self(time) = self;
            f.debug_tuple("ScheduledInstant").field(&time.into_nanos()).finish()
        }
    }

    impl<I: TimerInstant> ScheduledInstant<I> {
        /// Constructs a new `ScheduledInstant` if `time` is not
        /// [`TimerInstant::UNSCHEDULED_SENTINEL`].
        pub(super) fn new(time: I) -> Option<Self> {
            (time != I::UNSCHEDULED_SENTINEL).then_some(Self(time))
        }

        pub(super) fn into_inner(self) -> I {
            let Self(time) = self;
            time
        }
    }

    impl From<ScheduledInstant<StackTime>> for StackTime {
        fn from(ScheduledInstant(value): ScheduledInstant<StackTime>) -> Self {
            value
        }
    }

    impl From<ScheduledInstant<BootStackTime>> for BootStackTime {
        fn from(ScheduledInstant(value): ScheduledInstant<BootStackTime>) -> Self {
            value
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::Poll;
    use std::time::Duration;

    use crate::bindings::integration_tests::set_logger_for_test;

    use assert_matches::assert_matches;
    use futures::Future;
    use futures::channel::mpsc;
    use netstack3_core::{BootTimer, Instant as _, MonotonicTimer};
    use test_case::test_case;

    use super::*;

    fn new_test_executor() -> fasync::TestExecutor {
        let executor = fasync::TestExecutor::new_with_fake_time();
        // Set to zero to simplify logs in tests.
        executor.set_fake_time(T0.into_fuchsia_time());
        executor
    }

    #[track_caller]
    fn run_in_executor<R, Fut: Future<Output = R>>(
        executor: &mut fasync::TestExecutor,
        f: Fut,
    ) -> R {
        let mut f = pin!(f);
        match executor.run_until_stalled(&mut f) {
            Poll::Ready(r) => r,
            Poll::Pending => panic!("Executor stalled"),
        }
    }

    const T0: StackTime = StackTime::new(fasync::MonotonicInstant::from_nanos(0));
    const T1: StackTime = StackTime::new(fasync::MonotonicInstant::from_nanos(1));
    const T2: StackTime = StackTime::new(fasync::MonotonicInstant::from_nanos(2));
    const T3: StackTime = StackTime::new(fasync::MonotonicInstant::from_nanos(3));

    #[derive(Debug, Eq, PartialEq, Clone)]
    enum TimerId {
        A,
        B,
        C,
        Other(usize),
    }

    struct TestContext {
        dispatcher: TimerDispatcher<TimerId, MonotonicTimer>,
        fired: mpsc::UnboundedReceiver<TimerId>,
        scope: fasync::Scope,
    }

    impl TestContext {
        fn new() -> Self {
            let dispatcher = TimerDispatcher::default();
            let (sender, fired) = mpsc::unbounded();
            let scope = fasync::Scope::new_with_name("timer_test");
            let _: fasync::JoinHandle<()> =
                dispatcher.spawn(scope.as_handle(), move |dispatch, _timer_id| {
                    sender.unbounded_send(dispatch).expect("failed to send fired timer")
                });
            Self { dispatcher, fired, scope }
        }

        fn heap_len(&self) -> usize {
            self.dispatcher.inner.state.lock().heap.len()
        }

        fn schedule_notifier(&self) {
            self.dispatcher.inner.state.lock().notifier.as_ref().unwrap().schedule()
        }

        async fn shutdown(self) {
            let Self { dispatcher, fired, scope } = self;
            let scope = scope.cancel();
            dispatcher.stop();
            scope.await;
            assert_eq!(fired.collect::<Vec<_>>().await, vec![], "unacknowledged fired timers");
        }

        fn shutdown_in_executor((this, mut executor): (Self, fasync::TestExecutor)) {
            run_in_executor(&mut executor, this.shutdown());
            assert_eq!(executor.wake_next_timer(), None, "timer leak");
        }

        #[track_caller]
        fn assert_no_timers(&mut self, executor: &mut fasync::TestExecutor) {
            assert_eq!(executor.run_until_stalled(&mut self.fired.next()), Poll::Pending);
        }

        #[track_caller]
        fn next_timer(&mut self, executor: &mut fasync::TestExecutor) -> TimerId {
            run_in_executor(executor, &mut self.fired.next()).unwrap()
        }
    }

    #[fixture::teardown(TestContext::shutdown_in_executor)]
    #[test]
    fn create_timer_and_fire() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let mut t = TestContext::new();
        let mut timer_a = t.dispatcher.new_timer(TimerId::A);
        let mut timer_b = t.dispatcher.new_timer(TimerId::B);
        // Never scheduled should never be fired.
        let _timer_c = t.dispatcher.new_timer(TimerId::C);
        t.assert_no_timers(&mut executor);
        // No timers are scheduled.
        assert_eq!(executor.wake_next_timer(), None);
        assert_eq!(timer_a.schedule(T1), None);
        assert_eq!(timer_b.schedule(T3), None);

        executor.set_fake_time(T1.into_fuchsia_time());
        assert_eq!(t.next_timer(&mut executor), TimerId::A);

        executor.set_fake_time(T3.into_fuchsia_time());
        assert_eq!(t.next_timer(&mut executor), TimerId::B);

        // Reschedule for a time in the past should fire immediately.
        assert_eq!(timer_a.schedule(T2), None);
        assert_eq!(t.next_timer(&mut executor), TimerId::A);

        (t, executor)
    }

    #[fixture::teardown(TestContext::shutdown_in_executor)]
    #[test]
    fn reschedule_for_later() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let mut t = TestContext::new();
        let mut timer = t.dispatcher.new_timer(TimerId::A);
        assert_eq!(timer.schedule(T1), None);
        assert_eq!(t.heap_len(), 1);
        t.assert_no_timers(&mut executor);
        assert_eq!(timer.schedule(T2).map(Into::into), Some(T1));
        // Reschedule for later doesn't create a new heap entry.
        assert_eq!(t.heap_len(), 1);

        executor.set_fake_time(T1.into_fuchsia_time());
        t.assert_no_timers(&mut executor);

        executor.set_fake_time(T2.into_fuchsia_time());
        assert_eq!(t.next_timer(&mut executor), TimerId::A);

        (t, executor)
    }

    #[fixture::teardown(TestContext::shutdown_in_executor)]
    #[test]
    fn reschedule_for_earlier() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let mut t = TestContext::new();
        let mut timer = t.dispatcher.new_timer(TimerId::A);
        assert_eq!(timer.schedule(T2), None);
        assert_eq!(t.heap_len(), 1);
        t.assert_no_timers(&mut executor);
        assert_eq!(timer.schedule(T1).map(Into::into), Some(T2));
        // Rescheduling for earlier creates a new heap entry.
        assert_eq!(t.heap_len(), 2);

        executor.set_fake_time(T1.into_fuchsia_time());
        assert_eq!(t.next_timer(&mut executor), TimerId::A);

        executor.set_fake_time(T2.into_fuchsia_time());
        t.assert_no_timers(&mut executor);

        (t, executor)
    }

    #[fixture::teardown(TestContext::shutdown_in_executor)]
    #[test]
    fn cancel() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let mut t = TestContext::new();
        let mut timer = t.dispatcher.new_timer(TimerId::A);

        // Can cancel an unscheduled timer.
        assert_eq!(timer.cancel(), None);

        assert_eq!(timer.schedule(T1), None);
        t.assert_no_timers(&mut executor);
        assert_eq!(timer.cancel().map(Into::into), Some(T1));

        executor.set_fake_time(T1.into_fuchsia_time());
        t.assert_no_timers(&mut executor);

        // Can cancel an already canceled timer.
        assert_eq!(timer.cancel(), None);

        // Dropping the timer also cancels it.
        assert_eq!(timer.schedule(T2), None);
        std::mem::drop(timer);
        executor.set_fake_time(T2.into_fuchsia_time());
        t.assert_no_timers(&mut executor);

        (t, executor)
    }

    #[fixture::teardown(TestContext::shutdown_in_executor)]
    #[test]
    fn fire_in_order() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let mut t = TestContext::new();
        let mut timer_a = t.dispatcher.new_timer(TimerId::A);
        let mut timer_b = t.dispatcher.new_timer(TimerId::B);
        let mut timer_c = t.dispatcher.new_timer(TimerId::C);
        assert_eq!(timer_a.schedule(T1), None);
        assert_eq!(timer_b.schedule(T2), None);
        assert_eq!(timer_c.schedule(T3), None);

        executor.set_fake_time(T3.into_fuchsia_time());
        assert_eq!(
            executor.run_until_stalled(&mut futures::future::pending::<()>()),
            Poll::Pending
        );

        // All the timers should now be stashed in the receiver.
        assert_eq!(
            t.fired.by_ref().take(3).collect::<Vec<_>>().now_or_never(),
            Some(vec![TimerId::A, TimerId::B, TimerId::C])
        );

        (t, executor)
    }

    #[fixture::teardown(TestContext::shutdown_in_executor)]
    #[test_case(1; "min_target_size")]
    #[test_case(MIN_TARGET_HEAP_SIZE * 2; "timer_count")]
    fn heap_gc(timer_count: usize) {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let mut t = TestContext::new();
        assert_eq!(t.dispatcher.inner.timer_count.load(atomic::Ordering::SeqCst), 0);
        let mut timers =
            (0..timer_count).map(|i| t.dispatcher.new_timer(TimerId::Other(i))).collect::<Vec<_>>();
        let timer = &mut timers[0];
        assert_eq!(t.dispatcher.inner.timer_count.load(atomic::Ordering::SeqCst), timer_count);

        assert_eq!(timer.schedule(T1), None);
        assert_eq!(t.heap_len(), 1);

        let mut reschedule = || {
            let prev: StackTime = timer.cancel().unwrap().into();
            assert_eq!(timer.schedule(prev.saturating_add(Duration::from_secs(1))), None);
        };

        // Canceling and rescheduling creates a new heap entry.
        reschedule();
        assert_eq!(t.heap_len(), 2);
        // GC won't be triggered until we hit the gc threshold.
        t.assert_no_timers(&mut executor);
        assert_eq!(t.heap_len(), 2);
        let threshold = timer_count.max(MIN_TARGET_HEAP_SIZE) * 2;
        while t.heap_len() < threshold {
            reschedule();
        }

        // Kick the notifier and check to check that GC doesn't run yet.
        t.schedule_notifier();
        t.assert_no_timers(&mut executor);
        assert_eq!(t.heap_len(), threshold);

        // Do one more round to push over the threshold and check that GC runs.
        reschedule();
        t.schedule_notifier();
        t.assert_no_timers(&mut executor);
        assert_eq!(t.heap_len(), 1);

        // On drop the number of timers should decrease.
        drop(timers);
        assert_eq!(t.dispatcher.inner.timer_count.load(atomic::Ordering::SeqCst), 0);

        (t, executor)
    }

    const B1: BootStackTime = BootStackTime::new(fasync::BootInstant::from_nanos(1));
    const B2: BootStackTime = BootStackTime::new(fasync::BootInstant::from_nanos(2));
    const B3: BootStackTime = BootStackTime::new(fasync::BootInstant::from_nanos(3));

    #[test]
    fn boot_timer_advances_during_suspend() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let dispatcher = TimerDispatcher::<TimerId, BootTimer>::default();
        let (sender, mut fired) = mpsc::unbounded();
        let scope = fasync::Scope::new_with_name("boot_timer_test");
        let _: fasync::JoinHandle<()> =
            dispatcher.spawn(scope.as_handle(), move |dispatch, _timer_id| {
                sender.unbounded_send(dispatch).expect("failed to send fired timer")
            });

        let mut timer_a = dispatcher.new_timer(TimerId::A);
        let mut timer_b = dispatcher.new_timer(TimerId::B);
        assert_eq!(timer_a.schedule(B2), None);
        assert_eq!(executor.run_until_stalled(&mut fired.next()), Poll::Pending);

        // Scheduling an earlier boot timer exercises BootInstant::reset_timer.
        assert_eq!(timer_b.schedule(B1), None);
        assert_eq!(executor.run_until_stalled(&mut fired.next()), Poll::Pending);

        // Advance boot time without advancing monotonic time (simulating
        // suspension).
        executor.set_fake_boot_to_mono_offset(zx::BootDuration::from_nanos(1));
        assert_eq!(executor.now(), T0.into_fuchsia_time());
        assert_eq!(executor.boot_now(), B1.into_fuchsia_time());
        assert_eq!(run_in_executor(&mut executor, &mut fired.next()), Some(TimerId::B));

        executor.set_fake_boot_to_mono_offset(zx::BootDuration::from_nanos(2));
        assert_eq!(executor.now(), T0.into_fuchsia_time());
        assert_eq!(executor.boot_now(), B2.into_fuchsia_time());
        assert_eq!(run_in_executor(&mut executor, &mut fired.next()), Some(TimerId::A));

        let scope = scope.cancel();
        dispatcher.stop();
        run_in_executor(&mut executor, scope);
        assert_eq!(executor.wake_next_boot_timer(), None, "boot timer leak");
    }

    #[test]
    fn wake_timer_uses_wake_alarms() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<falarms::WakeAlarmsMarker>();
        let dispatcher = TimerDispatcher::<TimerId, WakeTimer>::default();
        let (sender, mut fired) = mpsc::unbounded();
        let scope = fasync::Scope::new_with_name("wake_timer_test");
        let (_handle, _suspend_handle) = dispatcher.spawn_wake(
            scope.as_handle(),
            Some(alarms_proxy),
            move |dispatch, _timer_id| {
                sender.unbounded_send(dispatch).expect("failed to send fired timer")
            },
        );

        let mut timer_a = dispatcher.new_timer(TimerId::A);
        let mut timer_b = dispatcher.new_timer(TimerId::B);

        // Scheduling timer A arms a wake alarm for B2.
        assert_eq!(timer_a.schedule(B2), None);
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let (deadline, mode, alarm_id, responder_a) = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::SetAndWait { deadline, mode, alarm_id, responder } => {
                (deadline, mode, alarm_id, responder)
            }
        );
        assert_eq!(deadline, B2.into_fuchsia_time().into_zx());
        assert_eq!(alarm_id, WAKE_ALARM_ID);
        assert_matches!(mode, falarms::SetMode::NotifySetupDone(_));

        // Scheduling earlier timer B reschedules the wake alarm to B1.
        assert_eq!(timer_b.schedule(B1), None);
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let (deadline, mode, alarm_id, responder_b) = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::SetAndWait { deadline, mode, alarm_id, responder } => {
                (deadline, mode, alarm_id, responder)
            }
        );
        assert_eq!(deadline, B1.into_fuchsia_time().into_zx());
        assert_eq!(alarm_id, WAKE_ALARM_ID);
        assert_matches!(mode, falarms::SetMode::NotifySetupDone(_));
        // The earlier SetAndWait was superseded by the new alarm with the same
        // ID, so the server responds with Dropped (without closing the channel).
        responder_a.send(Err(falarms::WakeAlarmsError::Dropped)).unwrap();

        // Advance boot time to B1 and fire the wake alarm with a keep_alive
        // lease.
        executor.set_fake_boot_to_mono_offset(zx::BootDuration::from_nanos(1));
        let (lease_client, lease_server) = zx::EventPair::create();
        responder_b.send(Ok(lease_client)).unwrap();

        // Timer B should fire, and the wake alarm should be re-armed for B2
        // with NotifySetupDone while holding the keep_alive lease until the
        // server signals setup done.
        assert_eq!(run_in_executor(&mut executor, &mut fired.next()), Some(TimerId::B));
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let (deadline, mode, alarm_id, responder_a2) = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::SetAndWait { deadline, mode, alarm_id, responder } => {
                (deadline, mode, alarm_id, responder)
            }
        );
        assert_eq!(deadline, B2.into_fuchsia_time().into_zx());
        assert_eq!(alarm_id, WAKE_ALARM_ID);
        let setup_event_a2 = assert_matches!(mode, falarms::SetMode::NotifySetupDone(e) => e);
        // The keep_alive lease must remain held until setup_event_a2 is signaled.
        assert_matches!(
            lease_server
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST,),
            zx::WaitResult::TimedOut(_)
        );
        setup_event_a2.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED).unwrap();
        assert_eq!(executor.run_until_stalled(&mut fired.next()), Poll::Pending);
        assert_matches!(
            lease_server
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST,),
            zx::WaitResult::Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );

        // Postponing the front wake timer re-arms the WakeAlarm for the later
        // deadline (B3).
        assert_eq!(timer_a.schedule(B3).map(Into::into), Some(B2));
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let (deadline, mode, alarm_id, responder_a3) = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::SetAndWait { deadline, mode, alarm_id, responder } => {
                (deadline, mode, alarm_id, responder)
            }
        );
        assert_eq!(deadline, B3.into_fuchsia_time().into_zx());
        assert_eq!(alarm_id, WAKE_ALARM_ID);
        assert_matches!(mode, falarms::SetMode::NotifySetupDone(_));
        responder_a2.send(Err(falarms::WakeAlarmsError::Dropped)).unwrap();

        // Cancelling the last remaining wake timer cancels the WakeAlarm.
        assert_eq!(timer_a.cancel().map(Into::into), Some(B3));
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let alarm_id = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::Cancel { alarm_id, .. } => alarm_id
        );
        assert_eq!(alarm_id, WAKE_ALARM_ID);
        responder_a3.send(Err(falarms::WakeAlarmsError::Dropped)).unwrap();

        let scope = scope.cancel();
        dispatcher.stop();
        run_in_executor(&mut executor, scope);
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        assert_matches!(
            req,
            falarms::WakeAlarmsRequest::Cancel { alarm_id, .. } if alarm_id == WAKE_ALARM_ID
        );
        assert_matches!(run_in_executor(&mut executor, alarms_stream.next()), None);
        assert_eq!(
            run_in_executor(&mut executor, fired.collect::<Vec<_>>()),
            vec![],
            "unacknowledged fired timers"
        );
        assert_eq!(executor.wake_next_boot_timer(), None, "boot timer leak");
    }

    enum WakeAlarmsFallbackMode {
        NoProxy,
        ChannelClosed,
        SetAndWaitError,
    }

    #[test_case(WakeAlarmsFallbackMode::NoProxy; "no_proxy")]
    #[test_case(WakeAlarmsFallbackMode::ChannelClosed; "channel_closed")]
    #[test_case(WakeAlarmsFallbackMode::SetAndWaitError; "set_and_wait_error")]
    fn wake_timer_fallback_to_boot_timer(mode: WakeAlarmsFallbackMode) {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let (alarms_proxy, mut alarms_stream) = match mode {
            WakeAlarmsFallbackMode::NoProxy => (None, None),
            WakeAlarmsFallbackMode::ChannelClosed => {
                let (proxy, stream) =
                    fidl::endpoints::create_proxy_and_stream::<falarms::WakeAlarmsMarker>();
                // Drop the server end to simulate an unavailable optional capability.
                drop(stream);
                (Some(proxy), None)
            }
            WakeAlarmsFallbackMode::SetAndWaitError => {
                let (proxy, stream) =
                    fidl::endpoints::create_proxy_and_stream::<falarms::WakeAlarmsMarker>();
                (Some(proxy), Some(stream))
            }
        };

        let dispatcher = TimerDispatcher::<TimerId, WakeTimer>::default();
        let (sender, mut fired) = mpsc::unbounded();
        let scope = fasync::Scope::new_with_name("wake_timer_fallback_test");
        let (_handle, _suspend_handle) =
            dispatcher.spawn_wake(scope.as_handle(), alarms_proxy, move |dispatch, _timer_id| {
                sender.unbounded_send(dispatch).expect("failed to send fired timer")
            });

        let mut timer = dispatcher.new_timer(TimerId::A);
        assert_eq!(timer.schedule(B2), None);

        if let Some(alarms_stream) = alarms_stream.as_mut() {
            let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
            let (deadline, set_mode, alarm_id, responder) = assert_matches!(
                req,
                falarms::WakeAlarmsRequest::SetAndWait { deadline, mode, alarm_id, responder } => {
                    (deadline, mode, alarm_id, responder)
                }
            );
            assert_eq!(deadline, B2.into_fuchsia_time().into_zx());
            assert_matches!(set_mode, falarms::SetMode::NotifySetupDone(_));
            assert_eq!(alarm_id, WAKE_ALARM_ID);
            responder.send(Err(falarms::WakeAlarmsError::Internal)).unwrap();
        }

        // Should fall back to a local boot timer without firing prematurely.
        assert_eq!(executor.run_until_stalled(&mut fired.next()), Poll::Pending);

        // Advancing boot time fires the timer via the fallback boot timer.
        executor.set_fake_boot_to_mono_offset(zx::BootDuration::from_nanos(2));
        assert_eq!(run_in_executor(&mut executor, &mut fired.next()), Some(TimerId::A));

        let scope = scope.cancel();
        dispatcher.stop();
        run_in_executor(&mut executor, scope);
        if let Some(alarms_stream) = alarms_stream.as_mut() {
            assert_matches!(run_in_executor(&mut executor, alarms_stream.next()), None);
        }
        assert_eq!(
            run_in_executor(&mut executor, fired.collect::<Vec<_>>()),
            vec![],
            "unacknowledged fired timers"
        );
        assert_eq!(executor.wake_next_boot_timer(), None, "boot timer leak");
    }

    #[test]
    fn wake_timer_cancel_race_drops_keep_alive_lease() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<falarms::WakeAlarmsMarker>();
        let dispatcher = TimerDispatcher::<TimerId, WakeTimer>::default();
        let (sender, mut fired) = mpsc::unbounded();
        let scope = fasync::Scope::new_with_name("wake_timer_cancel_race_test");
        let (_handle, _suspend_handle) = dispatcher.spawn_wake(
            scope.as_handle(),
            Some(alarms_proxy),
            move |dispatch, _timer_id| {
                sender.unbounded_send(dispatch).expect("failed to send fired timer")
            },
        );

        let mut timer = dispatcher.new_timer(TimerId::A);
        assert_eq!(timer.schedule(B2), None);
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let responder = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::SetAndWait { responder, .. } => responder
        );

        // Cancel the last wake timer; the worker sends Cancel but keeps
        // polling the in-flight SetAndWait future.
        assert_eq!(timer.cancel().map(Into::into), Some(B2));
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        assert_matches!(
            req,
            falarms::WakeAlarmsRequest::Cancel { alarm_id, .. } if alarm_id == WAKE_ALARM_ID
        );

        // Simulate the alarm firing concurrently with Cancel and returning a
        // keep_alive lease. The worker must drain the response and immediately
        // drop the lease rather than stranding it in the FIDL channel.
        let (lease_client, lease_server) = zx::EventPair::create();
        responder.send(Ok(lease_client)).unwrap();
        assert_eq!(executor.run_until_stalled(&mut fired.next()), Poll::Pending);
        let observed = lease_server
            .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
            .unwrap();
        assert!(observed.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
        // No additional Cancel or SetAndWait requests should be sent.
        assert_matches!(executor.run_until_stalled(&mut alarms_stream.next()), Poll::Pending);

        let scope = scope.cancel();
        dispatcher.stop();
        run_in_executor(&mut executor, scope);
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        assert_matches!(
            req,
            falarms::WakeAlarmsRequest::Cancel { alarm_id, .. } if alarm_id == WAKE_ALARM_ID
        );
        assert_matches!(run_in_executor(&mut executor, alarms_stream.next()), None);
        assert_eq!(
            run_in_executor(&mut executor, fired.collect::<Vec<_>>()),
            vec![],
            "unacknowledged fired timers"
        );
        assert_eq!(executor.wake_next_boot_timer(), None, "boot timer leak");
    }

    #[test]
    fn wake_timer_cancel_non_front_does_not_wake_worker() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<falarms::WakeAlarmsMarker>();
        let dispatcher = TimerDispatcher::<TimerId, WakeTimer>::default();
        let (sender, fired) = mpsc::unbounded();
        let scope = fasync::Scope::new_with_name("wake_timer_cancel_non_front_test");
        let (_handle, _suspend_handle) = dispatcher.spawn_wake(
            scope.as_handle(),
            Some(alarms_proxy),
            move |dispatch, _timer_id| {
                sender.unbounded_send(dispatch).expect("failed to send fired timer")
            },
        );

        let mut timer_a = dispatcher.new_timer(TimerId::A);
        let mut timer_b = dispatcher.new_timer(TimerId::B);
        assert_eq!(timer_a.schedule(B1), None);
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let (deadline, responder_a) = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::SetAndWait { deadline, responder, .. } => {
                (deadline, responder)
            }
        );
        assert_eq!(deadline, B1.into_fuchsia_time().into_zx());

        assert_eq!(timer_b.schedule(B2), None);
        assert_matches!(executor.run_until_stalled(&mut alarms_stream.next()), Poll::Pending);

        // Cancelling timer B (not at the front of the heap) does not change
        // the earliest deadline and should not send any WakeAlarms request.
        assert_eq!(timer_b.cancel().map(Into::into), Some(B2));
        assert_matches!(executor.run_until_stalled(&mut alarms_stream.next()), Poll::Pending);

        // Cancelling timer A (at the front of the heap) pops both A and the
        // stale B entry and cancels the WakeAlarm.
        assert_eq!(timer_a.cancel().map(Into::into), Some(B1));
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        assert_matches!(
            req,
            falarms::WakeAlarmsRequest::Cancel { alarm_id, .. } if alarm_id == WAKE_ALARM_ID
        );
        responder_a.send(Err(falarms::WakeAlarmsError::Dropped)).unwrap();

        let scope = scope.cancel();
        dispatcher.stop();
        run_in_executor(&mut executor, scope);
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        assert_matches!(
            req,
            falarms::WakeAlarmsRequest::Cancel { alarm_id, .. } if alarm_id == WAKE_ALARM_ID
        );
        assert_matches!(run_in_executor(&mut executor, alarms_stream.next()), None);
        assert_eq!(
            run_in_executor(&mut executor, fired.collect::<Vec<_>>()),
            vec![],
            "unacknowledged fired timers"
        );
        assert_eq!(executor.wake_next_boot_timer(), None, "boot timer leak");
    }

    #[test]
    fn wake_timer_suspend_waits_for_notify_setup_done() {
        set_logger_for_test();
        let mut executor = new_test_executor();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<falarms::WakeAlarmsMarker>();
        let dispatcher = TimerDispatcher::<TimerId, WakeTimer>::default();
        let (sender, fired) = mpsc::unbounded();
        let scope = fasync::Scope::new_with_name("wake_timer_suspend_test");
        let (_handle, suspend_handle) = dispatcher.spawn_wake(
            scope.as_handle(),
            Some(alarms_proxy),
            move |dispatch, _timer_id| {
                sender.unbounded_send(dispatch).expect("failed to send fired timer")
            },
        );

        let mut timer_a = dispatcher.new_timer(TimerId::A);
        let mut timer_b = dispatcher.new_timer(TimerId::B);

        // Schedule timer A and immediately start suspending before the worker
        // has processed the notification.
        assert_eq!(timer_a.schedule(B2), None);
        let mut suspend_fut = pin!(suspend_handle.suspend());
        assert_eq!(executor.run_until_stalled(&mut suspend_fut), Poll::Pending);

        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let (setup_event_a, responder_a) = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::SetAndWait {
                mode: falarms::SetMode::NotifySetupDone(event),
                responder,
                ..
            } => (event, responder)
        );
        assert_eq!(executor.run_until_stalled(&mut suspend_fut), Poll::Pending);

        // Rescheduling an earlier timer supersedes the pending setup event.
        assert_eq!(timer_b.schedule(B1), None);
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let (setup_event_b, responder_b) = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::SetAndWait {
                mode: falarms::SetMode::NotifySetupDone(event),
                responder,
                ..
            } => (event, responder)
        );
        responder_a.send(Err(falarms::WakeAlarmsError::Dropped)).unwrap();

        // Signaling the superseded event must not unblock suspend.
        setup_event_a.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED).unwrap();
        assert_eq!(executor.run_until_stalled(&mut suspend_fut), Poll::Pending);

        // Signaling the current alarm's NotifySetupDone event unblocks suspend.
        setup_event_b.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED).unwrap();
        assert_eq!(executor.run_until_stalled(&mut suspend_fut), Poll::Ready(()));

        // Subsequent suspend with no new setup in flight completes immediately.
        assert_eq!(run_in_executor(&mut executor, suspend_handle.suspend()), ());

        // Cancelling all timers while a new setup is pending also unblocks
        // suspend without waiting for NotifySetupDone.
        assert_eq!(timer_b.cancel().map(Into::into), Some(B1));
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        let responder_a2 = assert_matches!(
            req,
            falarms::WakeAlarmsRequest::SetAndWait {
                mode: falarms::SetMode::NotifySetupDone(_),
                responder,
                ..
            } => responder
        );
        responder_b.send(Err(falarms::WakeAlarmsError::Dropped)).unwrap();

        let mut suspend_fut = pin!(suspend_handle.suspend());
        assert_eq!(executor.run_until_stalled(&mut suspend_fut), Poll::Pending);
        assert_eq!(timer_a.cancel().map(Into::into), Some(B2));
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        assert_matches!(
            req,
            falarms::WakeAlarmsRequest::Cancel { alarm_id, .. } if alarm_id == WAKE_ALARM_ID
        );
        assert_eq!(executor.run_until_stalled(&mut suspend_fut), Poll::Ready(()));
        responder_a2.send(Err(falarms::WakeAlarmsError::Dropped)).unwrap();

        let scope = scope.cancel();
        dispatcher.stop();
        run_in_executor(&mut executor, scope);
        let req = run_in_executor(&mut executor, alarms_stream.next()).unwrap().unwrap();
        assert_matches!(
            req,
            falarms::WakeAlarmsRequest::Cancel { alarm_id, .. } if alarm_id == WAKE_ALARM_ID
        );
        assert_matches!(run_in_executor(&mut executor, alarms_stream.next()), None);
        assert_eq!(
            run_in_executor(&mut executor, fired.collect::<Vec<_>>()),
            vec![],
            "unacknowledged fired timers"
        );
        assert_eq!(executor.wake_next_boot_timer(), None, "boot timer leak");
    }
}
