// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::ptr::{NonNull, null};
use core::sync::atomic::{self, AtomicBool};
use fuchsia_async::{EHandle, MonotonicInstant, Scope, Timer, WakeupTime};
use fuchsia_sync::Mutex;
use futures::task::AtomicWaker;
use libasync_dispatcher::{AsAsyncDispatcherRef, AsyncDispatcherRef};
use libasync_sys::async_dispatcher_t;
use pin_project_lite::pin_project;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use zx::Status;
use zx::sys::{zx_packet_interrupt_t, zx_packet_signal_t};

use crate::ops;
use crate::ops::v1::{PendingWaits, Task, TaskQueue, Wait};
use crate::ops::v2::{Irq, PendingIrqs};

#[derive(Debug)]
pub(crate) enum ReadyEvent {
    Wait { wait: Wait, token: u64, signal: zx_packet_signal_t },
    Irq { irq: Irq, token: u64, packet: zx_packet_interrupt_t },
}

#[derive(Default, Debug)]
pub(crate) struct ServiceQueue {
    tasks: TaskQueue,
    ready_events: VecDeque<ReadyEvent>,
}

impl ServiceQueue {
    pub(crate) fn push_ready_event(&mut self, event: ReadyEvent) {
        self.ready_events.push_back(event);
    }

    pub(crate) fn remove_ready_wait(&mut self, wait: &Wait, token: u64) {
        if let Some(idx) = self.ready_events.iter().position(|event| {
            matches!(
                event,
                ReadyEvent::Wait { wait: w, token: t, .. } if w == wait && *t == token
            )
        }) {
            self.ready_events.remove(idx);
        }
    }

    pub(crate) fn remove_ready_irq(&mut self, irq: &Irq, token: u64) {
        self.ready_events.retain(|event| {
            !matches!(
                event,
                ReadyEvent::Irq { irq: i, token: t, .. } if i == irq && *t == token
            )
        });
    }
}

enum WorkItem {
    Task(Task),
    Event(ReadyEvent),
}

/// Builder for configuring a [`ScopeDispatcher`].
#[derive(Debug, Default)]
pub struct ScopeDispatcherBuilder {
    executor: Option<EHandle>,
    serialize_callbacks: bool,
}

impl ScopeDispatcherBuilder {
    /// Creates a new builder with default settings (current executor, unserialized callbacks).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the [`EHandle`] of the executor on which the dispatcher's scope will run.
    ///
    /// If not set, [`EHandle::local`] is used when [`Self::build`] is called.
    pub fn executor(mut self, executor: EHandle) -> Self {
        self.executor = Some(executor);
        self
    }

    /// Configures whether all callbacks (tasks, waits, and IRQs) are serialized so at most one
    /// callback runs at a time, even on a multi-threaded executor.
    ///
    /// Defaults to `false`, allowing wait and IRQ callbacks to execute concurrently on
    /// multi-threaded executor threads. When enabled, wait and IRQ callbacks are dispatched
    /// through the dispatcher's single service loop alongside tasks.
    pub fn serialize_callbacks(mut self, serialize: bool) -> Self {
        self.serialize_callbacks = serialize;
        self
    }

    /// Builds the [`ScopeDispatcher`] and spawns its service loop on the configured executor.
    ///
    /// # Panics
    ///
    /// Panics if [`Self::executor`] was not called and this is not run on a fuchsia-async
    /// executor context.
    pub fn build(self) -> Arc<ScopeDispatcher> {
        let executor = self.executor.unwrap_or_else(EHandle::local);
        ScopeDispatcher::new_inner(executor, self.serialize_callbacks)
    }
}

/// Implements a C++-compatible [`async_dispatcher_t`] around a [`fuchsia_async::Scope`].
#[derive(Debug)]
#[repr(C)]
pub struct ScopeDispatcher {
    // Safety Note: this must go first in this struct for the callbacks to work correctly.
    dispatcher: async_dispatcher_t,
    pub(crate) service_queue: Mutex<ServiceQueue>,
    pub(crate) pending_waits: Mutex<PendingWaits>,
    pub(crate) pending_irqs: Mutex<PendingIrqs>,
    shutting_down: AtomicBool,
    shutdown_complete_waker: AtomicWaker,
    pub(crate) service_waker: AtomicWaker,
    shutdown_guard: AtomicBool,
    serialize_callbacks: bool,
    executor: EHandle,
    scope: Scope,
}

// SAFETY: The API of async_dispatcher_t is expected to be thread safe.
unsafe impl Send for ScopeDispatcher {}
// SAFETY: The API of async_dispatcher_t is expected to be thread safe.
unsafe impl Sync for ScopeDispatcher {}

impl ScopeDispatcher {
    /// Returns a [`ScopeDispatcherBuilder`] for configuring a new [`ScopeDispatcher`].
    pub fn builder() -> ScopeDispatcherBuilder {
        ScopeDispatcherBuilder::new()
    }

    /// Creates a new [`ScopeDispatcher`] on the currently running fuchsia-async executor.
    ///
    /// # Panics
    ///
    /// Panics if this is not run on a fuchsia-async executor context.
    pub fn new() -> Arc<Self> {
        Self::builder().build()
    }

    /// Creates a new [`ScopeDispatcher`] with a new [`Scope`] on the given `executor`.
    pub fn new_on_executor(executor: EHandle) -> Arc<Self> {
        Self::builder().executor(executor).build()
    }

    fn new_inner(executor: EHandle, serialize_callbacks: bool) -> Arc<Self> {
        let scope = executor.global_scope().new_child();
        let scope_handle = scope.as_handle().clone();
        let dispatcher = async_dispatcher_t { ops: &ops::ASYNC_OPS };
        let service_queue = Mutex::new(ServiceQueue::default());
        let pending_waits = Mutex::new(PendingWaits::default());
        let pending_irqs = Mutex::new(PendingIrqs::default());
        let shutting_down = AtomicBool::new(false);
        let service_waker = AtomicWaker::new();
        let shutdown_complete_waker = AtomicWaker::new();
        let shutdown_guard = AtomicBool::new(false);
        let this = Arc::new(Self {
            dispatcher,
            service_queue,
            pending_waits,
            pending_irqs,
            shutting_down,
            shutdown_complete_waker,
            service_waker,
            shutdown_guard,
            serialize_callbacks,
            executor,
            scope,
        });

        scope_handle.spawn(this.clone().service_loop());

        this
    }

    /// Get the pointer to the dispatcher callback struct for passing through FFI layers.
    pub fn as_ptr(&self) -> *const async_dispatcher_t {
        (self as *const Self).cast()
    }

    /// Gets the global executor handle for this dispatcher.
    pub fn global_handle(&self) -> &EHandle {
        &self.executor
    }

    /// Gets the [`fuchsia_async::Scope`] of this dispatcher.
    pub fn as_scope(&self) -> &Scope {
        &self.scope
    }

    /// Returns `true` if this dispatcher serializes all callbacks.
    pub fn is_serialized(&self) -> bool {
        self.serialize_callbacks
    }

    /// Returns true if the dispatcher is currently shutting down.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(atomic::Ordering::Acquire)
    }

    /// Starts the dispatcher shutdown. Resolves when all outstanding tasks have been completed or
    /// canceled.
    pub fn shutdown(&self) -> ShutdownCompletionFuture<'_> {
        // note: we might want to do more to prevent multiple attempts to shut the dispatcher down.
        // Synchronize with `NextWorkFuture::poll` and `post_task` under `service_queue` so
        // `service_loop` cannot miss the shutdown transition and park indefinitely.
        {
            let _queue = self.service_queue.lock();
            self.shutting_down.store(true, atomic::Ordering::Release);
        }
        self.service_waker.wake();
        ShutdownCompletionFuture(self)
    }

    /// Gets the Scope from a dispatcher pointer. Used in the callbacks.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the dispatcher pointer is a valid pointer originally obtained
    /// through [`ScopeDispatcher::as_ptr`], and is still alive.
    pub(crate) unsafe fn from_ptr<'a>(dispatcher_ptr: *mut async_dispatcher_t) -> &'a Self {
        let this = dispatcher_ptr.cast::<ScopeDispatcher>();
        // Safety: the caller promises that this is a valid pointer to what was originally a
        // ScopeDispatcher object.
        unsafe { this.as_ref() }.expect("null dispatcher pointer")
    }

    /// Gets the Scope from a dispatcher pointer. Used in the callbacks.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the dispatcher pointer is a valid pointer originally obtained
    /// through [`ScopeDispatcher::as_ptr`].
    pub(crate) unsafe fn arc_from_ptr(dispatcher_ptr: *mut async_dispatcher_t) -> Arc<Self> {
        let this = dispatcher_ptr.cast::<ScopeDispatcher>();
        // Safety: the caller promises that this is a valid pointer to what was originally a
        // ScopeDispatcher object.
        unsafe {
            Arc::increment_strong_count(this);
            Arc::from_raw(this)
        }
    }

    /// Posts a task to the dispatcher
    pub(crate) fn post_task(&self, task: Task) -> Result<(), Status> {
        let mut queue = self.service_queue.lock();
        // don't queue new tasks if we're shutting down.
        if self.is_shutting_down() {
            return Err(Status::BAD_STATE);
        }
        queue.tasks.queue_task(task);
        drop(queue);
        self.service_waker.wake();
        Ok(())
    }

    /// Cancels a task queued on the dispatcher
    pub(crate) fn cancel_task(&self, task: Task) -> Result<(), Status> {
        // If we succeed at cancelling, we won't call the callback so this can be fairly simple.
        if self.service_queue.lock().tasks.take_pending_task(&task).is_some() {
            self.service_waker.wake();
            Ok(())
        } else {
            Err(Status::NOT_FOUND)
        }
    }

    async fn service_loop(self: Arc<Self>) {
        // Alternate priority between `ready_events` (waits/IRQs) and due `tasks` so continuous
        // wait/IRQ traffic cannot starve posted tasks or timers (and vice versa).
        let mut prefer_tasks = false;
        while let Some(work) = NextWorkFuture::new(&self, prefer_tasks).await {
            match work {
                WorkItem::Task(next_task) => {
                    prefer_tasks = false;
                    next_task.run(self.clone(), Ok(()));
                }
                WorkItem::Event(ReadyEvent::Wait { wait, token, signal }) => {
                    prefer_tasks = true;
                    let should_run = {
                        let mut pending = self.pending_waits.lock();
                        !self.is_shutting_down() && pending.claim_ready_wait(&wait, token)
                    };
                    if should_run {
                        wait.run(self.clone(), &signal, Ok(()));
                    }
                }
                WorkItem::Event(ReadyEvent::Irq { irq, token, packet }) => {
                    prefer_tasks = true;
                    let should_run = {
                        let pending = self.pending_irqs.lock();
                        !self.is_shutting_down() && pending.contains(&irq, token)
                    };
                    if should_run {
                        irq.run(self.clone(), &packet, Ok(()));
                    }
                }
            }
        }
        // we're shutting down, so drain the queues of all outstanding tasks with
        // a status of CANCELED. Note that we don't really care about fanning these out to all
        // threads, so we just run them directly here.
        // Note also that we will not allow any new items to be added to the queues after the
        // shutdown flag has been set, so we don't have to worry about new things being added at
        // this point.
        let (waits_to_cancel, registrations) = self.pending_waits.lock().drain_all();
        drop(registrations);
        for next_wait in waits_to_cancel {
            next_wait.run(self.clone(), null(), Err(Status::CANCELED));
        }
        let irqs_to_cancel = self.pending_irqs.lock().drain_all();
        for irq in irqs_to_cancel {
            irq.run(self.clone(), null(), Err(Status::CANCELED));
        }
        self.service_queue.lock().ready_events.clear();
        loop {
            let Some(next_task) =
                self.service_queue.lock().tasks.next_task(MonotonicInstant::INFINITE)
            else {
                break;
            };
            next_task.run(self.clone(), Err(Status::CANCELED));
        }
        self.shutdown_guard.store(true, atomic::Ordering::Release);
        self.shutdown_complete_waker.wake();
    }
}

impl AsAsyncDispatcherRef for ScopeDispatcher {
    fn as_async_dispatcher_ref(&self) -> AsyncDispatcherRef<'_> {
        // SAFETY: We know this pointer is valid because it is a member of `&self`, which is a valid
        // reference.
        let ptr = unsafe { NonNull::new_unchecked(self.as_ptr().cast_mut()) };
        // SAFETY: The dispatcher ref's lifetime is tied to `self`, of which the dispatcher
        // structure and callbacks are members, so will not outlive them.
        unsafe { AsyncDispatcherRef::from_raw(ptr) }
    }
}

impl Drop for ScopeDispatcher {
    fn drop(&mut self) {
        assert!(
            self.shutdown_guard.load(atomic::Ordering::Acquire),
            "Dispatcher not properly shut down before dropping. Call ScopeDispatcher::shutdown()."
        );
    }
}

/// A future which resolves when the dispatcher has been shut down by [`ScopeDispatcher::shutdown`].
#[must_use = "a future that is never awaited on will never run"]
pub struct ShutdownCompletionFuture<'a>(&'a ScopeDispatcher);

impl<'a> Future for ShutdownCompletionFuture<'a> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.shutdown_complete_waker.register(ctx.waker());
        if self.0.shutdown_guard.load(atomic::Ordering::Acquire) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

pin_project! {
    #[must_use = "a future that is never awaited on will never run"]
    struct NextWorkFuture<'a> {
        dispatcher: &'a Arc<ScopeDispatcher>,
        prefer_tasks: bool,
        #[pin]
        next_timeout: Timer,
    }
}

impl<'a> NextWorkFuture<'a> {
    fn new(dispatcher: &'a Arc<ScopeDispatcher>, prefer_tasks: bool) -> Self {
        let next_timeout = MonotonicInstant::INFINITE.into_timer();
        Self { dispatcher, prefer_tasks, next_timeout }
    }
}

impl<'a> Future for NextWorkFuture<'a> {
    type Output = Option<WorkItem>;

    fn poll(self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let mut queue = this.dispatcher.service_queue.lock();
        loop {
            // if we are shutting down, the service handler will do the work of canceling the
            // remaining tasks, so return None to indicate that it should start doing that.
            if this.dispatcher.is_shutting_down() {
                return Poll::Ready(None);
            }
            let next_work = if *this.prefer_tasks {
                queue
                    .tasks
                    .next_task(this.dispatcher.executor.now())
                    .map(WorkItem::Task)
                    .or_else(|| queue.ready_events.pop_front().map(WorkItem::Event))
            } else {
                queue.ready_events.pop_front().map(WorkItem::Event).or_else(|| {
                    queue.tasks.next_task(this.dispatcher.executor.now()).map(WorkItem::Task)
                })
            };
            if let Some(work) = next_work {
                return Poll::Ready(Some(work));
            }
            let next_deadline = if let Some(task) = queue.tasks.peek_next_task() {
                task.deadline().unwrap_or(MonotonicInstant::INFINITE)
            } else {
                MonotonicInstant::INFINITE
            };
            this.dispatcher.service_waker.register(ctx.waker());
            this.next_timeout.as_mut().reset(next_deadline);
            if next_deadline == MonotonicInstant::INFINITE {
                return Poll::Pending;
            }
            // Note that we don't really care about resolving the timer, we just want to use its
            // waker to re-awaken this future when we're ready. However, if `next_deadline` elapsed
            // between `executor.now()` above and `Timer::poll`, `Timer::poll` returns
            // `Poll::Ready(())` without registering a wakeup; loop to re-check `queue.tasks`
            // rather than returning `Poll::Pending` and parking indefinitely.
            if this.next_timeout.as_mut().poll(ctx).is_pending() {
                return Poll::Pending;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use futures::StreamExt;
    use futures::channel::mpsc;
    use libasync::DispatcherTimerExt;
    use libasync_sys::{
        async_begin_wait, async_bind_irq, async_cancel_wait, async_irq_t, async_post_task,
        async_state_t, async_task_t, async_unbind_irq, async_wait_t,
    };
    use std::sync::Barrier;
    use zx::sys::{ZX_ERR_BAD_STATE, ZX_ERR_CANCELED, ZX_OK, zx_status_t};
    use zx::{BootInstant, Signals, VirtualInterrupt};

    #[fuchsia::test(threads = 2)]
    async fn unserialized_waits_can_run_concurrently() {
        let dispatcher = ScopeDispatcher::new();
        assert!(!dispatcher.is_serialized());

        #[repr(C)]
        struct BarrierWait {
            wait: async_wait_t,
            barrier: Arc<Barrier>,
            done_tx: mpsc::UnboundedSender<()>,
        }

        unsafe extern "C" fn on_wait(
            _dispatcher: *mut async_dispatcher_t,
            wait: *mut async_wait_t,
            status: zx_status_t,
            _signal: *const zx_packet_signal_t,
        ) {
            assert_eq!(status, ZX_OK);
            // SAFETY: `wait` is the first field of a `#[repr(C)]` `BarrierWait` boxed below.
            let ctx = unsafe { &*wait.cast::<BarrierWait>() };
            // Both wait callbacks must run concurrently on separate worker threads to pass this
            // barrier; if callbacks were serialized, this would deadlock.
            ctx.barrier.wait();
            ctx.done_tx.unbounded_send(()).unwrap();
        }

        let barrier = Arc::new(Barrier::new(2));
        let (done_tx, mut done_rx) = mpsc::unbounded();
        let event1 = zx::Event::create();
        let event2 = zx::Event::create();

        let mut w1 = Box::new(BarrierWait {
            wait: async_wait_t {
                state: async_state_t::default(),
                handler: Some(on_wait),
                object: event1.raw_handle(),
                trigger: Signals::EVENT_SIGNALED.bits(),
                options: 0,
            },
            barrier: barrier.clone(),
            done_tx: done_tx.clone(),
        });
        let mut w2 = Box::new(BarrierWait {
            wait: async_wait_t {
                state: async_state_t::default(),
                handler: Some(on_wait),
                object: event2.raw_handle(),
                trigger: Signals::EVENT_SIGNALED.bits(),
                options: 0,
            },
            barrier,
            done_tx,
        });

        // SAFETY: `dispatcher` and `w1`/`w2` stay alive until after both callbacks complete.
        unsafe {
            assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut w1.wait), ZX_OK);
            assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut w2.wait), ZX_OK);
        }

        event1.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();
        event2.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();

        for _ in 0..2 {
            done_rx.next().await.unwrap();
        }

        dispatcher.shutdown().await;
    }

    #[fuchsia::test(threads = 4, allow_interrupts = true)]
    async fn serialized_callbacks_never_overlap() {
        let dispatcher = ScopeDispatcher::builder().serialize_callbacks(true).build();
        assert!(dispatcher.is_serialized());

        struct SharedState {
            in_flight: AtomicUsize,
            max_in_flight: AtomicUsize,
            done_tx: mpsc::UnboundedSender<()>,
        }

        fn record_callback(state: &SharedState) {
            let prev = state.in_flight.fetch_add(1, Ordering::SeqCst);
            state.max_in_flight.fetch_max(prev + 1, Ordering::SeqCst);
            assert_eq!(prev, 0, "serialized callbacks overlapped!");

            // Yield briefly so any concurrent callback on another thread would overlap here.
            for _ in 0..8 {
                std::thread::yield_now();
            }

            state.in_flight.fetch_sub(1, Ordering::SeqCst);
            state.done_tx.unbounded_send(()).unwrap();
        }

        #[repr(C)]
        struct WaitCtx {
            wait: async_wait_t,
            state: Arc<SharedState>,
        }

        #[repr(C)]
        struct TaskCtx {
            task: async_task_t,
            state: Arc<SharedState>,
        }

        #[repr(C)]
        struct IrqCtx {
            irq: async_irq_t,
            state: Arc<SharedState>,
        }

        unsafe extern "C" fn on_wait(
            _dispatcher: *mut async_dispatcher_t,
            wait: *mut async_wait_t,
            status: zx_status_t,
            _signal: *const zx_packet_signal_t,
        ) {
            assert_eq!(status, ZX_OK);
            // SAFETY: `wait` is the first field of `#[repr(C)]` `WaitCtx`.
            let ctx = unsafe { &*wait.cast::<WaitCtx>() };
            record_callback(&ctx.state);
        }

        unsafe extern "C" fn on_task(
            _dispatcher: *mut async_dispatcher_t,
            task: *mut async_task_t,
            status: zx_status_t,
        ) {
            assert_eq!(status, ZX_OK);
            // SAFETY: `task` is the first field of `#[repr(C)]` `TaskCtx`.
            let ctx = unsafe { &*task.cast::<TaskCtx>() };
            record_callback(&ctx.state);
        }

        unsafe extern "C" fn on_irq(
            _dispatcher: *mut async_dispatcher_t,
            irq: *mut async_irq_t,
            status: zx_status_t,
            _packet: *const zx_packet_interrupt_t,
        ) {
            if status == ZX_OK {
                // SAFETY: `irq` is the first field of `#[repr(C)]` `IrqCtx`.
                let ctx = unsafe { &*irq.cast::<IrqCtx>() };
                record_callback(&ctx.state);
            }
        }

        let (done_tx, mut done_rx) = mpsc::unbounded();
        let state = Arc::new(SharedState {
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            done_tx,
        });

        const NUM_WAITS: usize = 16;
        const NUM_TASKS: usize = 16;

        let events: Vec<zx::Event> = (0..NUM_WAITS).map(|_| zx::Event::create()).collect();
        let mut waits: Vec<Box<WaitCtx>> = events
            .iter()
            .map(|event| {
                Box::new(WaitCtx {
                    wait: async_wait_t {
                        state: async_state_t::default(),
                        handler: Some(on_wait),
                        object: event.raw_handle(),
                        trigger: Signals::EVENT_SIGNALED.bits(),
                        options: 0,
                    },
                    state: state.clone(),
                })
            })
            .collect();

        let mut tasks: Vec<Box<TaskCtx>> = (0..NUM_TASKS)
            .map(|_| {
                Box::new(TaskCtx {
                    task: async_task_t {
                        state: async_state_t::default(),
                        handler: Some(on_task),
                        deadline: MonotonicInstant::INFINITE_PAST.into_nanos(),
                    },
                    state: state.clone(),
                })
            })
            .collect();

        let v_irq = VirtualInterrupt::create_virtual().unwrap();
        let mut irq = Box::new(IrqCtx {
            irq: async_irq_t {
                state: async_state_t::default(),
                handler: Some(on_irq),
                object: v_irq.raw_handle(),
            },
            state: state.clone(),
        });

        // SAFETY: All contexts remain pinned in heap boxes until after `shutdown().await`.
        unsafe {
            assert_eq!(async_bind_irq(dispatcher.as_ptr().cast_mut(), &mut irq.irq), ZX_OK);
            for w in &mut waits {
                assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut w.wait), ZX_OK);
            }
        }

        // Trigger all events, the IRQ, and all tasks as close together as possible.
        for event in &events {
            event.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();
        }
        v_irq.trigger(BootInstant::from_nanos(42)).unwrap();
        for t in &mut tasks {
            // SAFETY: `t.task` stays alive until after all callbacks complete.
            assert_eq!(
                unsafe { async_post_task(dispatcher.as_ptr().cast_mut(), &mut t.task) },
                ZX_OK
            );
        }

        let expected_total = NUM_WAITS + NUM_TASKS + 1;
        for _ in 0..expected_total {
            done_rx.next().await.unwrap();
        }

        assert_eq!(state.max_in_flight.load(Ordering::Acquire), 1);

        // SAFETY: `irq.irq` was bound above and is still valid.
        assert_eq!(
            unsafe { async_unbind_irq(dispatcher.as_ptr().cast_mut(), &mut irq.irq) },
            ZX_OK
        );
        dispatcher.shutdown().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn serialized_cancel_ready_wait_prevents_callback() {
        let dispatcher = ScopeDispatcher::builder().serialize_callbacks(true).build();

        #[repr(C)]
        struct CancelerWait {
            wait: async_wait_t,
            dispatcher_arc: Arc<ScopeDispatcher>,
            event2: zx::Event,
            target_wait: *mut async_wait_t,
            done_tx: mpsc::UnboundedSender<zx_status_t>,
        }

        // SAFETY: `target_wait` points to a heap-boxed `async_wait_t` kept alive until after
        // `dispatcher.shutdown().await`.
        unsafe impl Send for CancelerWait {}

        unsafe extern "C" fn canceler_cb(
            dispatcher: *mut async_dispatcher_t,
            wait: *mut async_wait_t,
            status: zx_status_t,
            _signal: *const zx_packet_signal_t,
        ) {
            assert_eq!(status, ZX_OK);
            // SAFETY: `wait` is the first field of `#[repr(C)]` `CancelerWait`.
            let ctx = unsafe { &*wait.cast::<CancelerWait>() };

            // Signal `event2` while this callback occupies `service_loop` and wait until another
            // executor worker thread transitions `target_wait` to `WaitEntry::Ready` and queues it
            // in `ready_events`.
            ctx.event2.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();
            while ctx.dispatcher_arc.service_queue.lock().ready_events.is_empty() {
                std::thread::yield_now();
            }

            // SAFETY: `ctx.target_wait` is a valid ready wait on `dispatcher`.
            let cancel_res = unsafe { async_cancel_wait(dispatcher, ctx.target_wait) };
            assert!(ctx.dispatcher_arc.service_queue.lock().ready_events.is_empty());
            ctx.done_tx.unbounded_send(cancel_res).unwrap();
        }

        unsafe extern "C" fn panic_cb(
            _dispatcher: *mut async_dispatcher_t,
            _wait: *mut async_wait_t,
            _status: zx_status_t,
            _signal: *const zx_packet_signal_t,
        ) {
            panic!("canceled ready wait callback must not run");
        }

        let event1 = zx::Event::create();
        let event2 = zx::Event::create();
        let (done_tx, mut done_rx) = mpsc::unbounded();

        let mut target_wait = Box::new(async_wait_t {
            state: async_state_t::default(),
            handler: Some(panic_cb),
            object: event2.raw_handle(),
            trigger: Signals::EVENT_SIGNALED.bits(),
            options: 0,
        });

        let mut canceler = Box::new(CancelerWait {
            wait: async_wait_t {
                state: async_state_t::default(),
                handler: Some(canceler_cb),
                object: event1.raw_handle(),
                trigger: Signals::EVENT_SIGNALED.bits(),
                options: 0,
            },
            dispatcher_arc: dispatcher.clone(),
            event2,
            target_wait: &mut *target_wait,
            done_tx,
        });

        // SAFETY: Both waits stay alive until after `shutdown().await`.
        unsafe {
            assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut canceler.wait), ZX_OK);
            assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut *target_wait), ZX_OK);
        }

        event1.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();

        assert_eq!(done_rx.next().await.unwrap(), ZX_OK);
        dispatcher.shutdown().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn serialized_shutdown_cancels_queued_ready_wait() {
        let dispatcher = ScopeDispatcher::builder().serialize_callbacks(true).build();

        #[repr(C)]
        struct ShutdownTriggerWait {
            wait: async_wait_t,
            dispatcher: Arc<ScopeDispatcher>,
            event2: zx::Event,
            done_tx: mpsc::UnboundedSender<()>,
        }

        #[repr(C)]
        struct ObservedWait {
            wait: async_wait_t,
            calls: AtomicUsize,
            last_status: AtomicUsize,
        }

        unsafe extern "C" fn trigger_shutdown_cb(
            _dispatcher: *mut async_dispatcher_t,
            wait: *mut async_wait_t,
            status: zx_status_t,
            _signal: *const zx_packet_signal_t,
        ) {
            assert_eq!(status, ZX_OK);
            // SAFETY: `wait` is the first field of `#[repr(C)]` `ShutdownTriggerWait`.
            let ctx = unsafe { &*wait.cast::<ShutdownTriggerWait>() };

            // Signal `event2` while this callback occupies `service_loop` and wait until another
            // executor worker thread queues `observed` in `ready_events`.
            ctx.event2.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();
            while ctx.dispatcher.service_queue.lock().ready_events.is_empty() {
                std::thread::yield_now();
            }

            // Initiate shutdown while `observed` is queued in `ready_events`.
            drop(ctx.dispatcher.shutdown());
            ctx.done_tx.unbounded_send(()).unwrap();
        }

        unsafe extern "C" fn observe_cb(
            _dispatcher: *mut async_dispatcher_t,
            wait: *mut async_wait_t,
            status: zx_status_t,
            _signal: *const zx_packet_signal_t,
        ) {
            // SAFETY: `wait` is the first field of `#[repr(C)]` `ObservedWait`.
            let ctx = unsafe { &*wait.cast::<ObservedWait>() };
            ctx.calls.fetch_add(1, Ordering::AcqRel);
            ctx.last_status.store(status as usize, Ordering::Release);
        }

        let event1 = zx::Event::create();
        let event2 = zx::Event::create();
        let (done_tx, mut done_rx) = mpsc::unbounded();

        let mut observed = Box::new(ObservedWait {
            wait: async_wait_t {
                state: async_state_t::default(),
                handler: Some(observe_cb),
                object: event2.raw_handle(),
                trigger: Signals::EVENT_SIGNALED.bits(),
                options: 0,
            },
            calls: AtomicUsize::new(0),
            last_status: AtomicUsize::new(0),
        });

        let mut trigger = Box::new(ShutdownTriggerWait {
            wait: async_wait_t {
                state: async_state_t::default(),
                handler: Some(trigger_shutdown_cb),
                object: event1.raw_handle(),
                trigger: Signals::EVENT_SIGNALED.bits(),
                options: 0,
            },
            dispatcher: dispatcher.clone(),
            event2,
            done_tx,
        });

        // SAFETY: Both waits remain alive until after shutdown completes.
        unsafe {
            assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut trigger.wait), ZX_OK);
            assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut observed.wait), ZX_OK);
        }

        event1.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();

        done_rx.next().await.unwrap();
        dispatcher.shutdown().await;
        assert_eq!(observed.calls.load(Ordering::Acquire), 1);
        assert_eq!(observed.last_status.load(Ordering::Acquire), ZX_ERR_CANCELED as usize);
    }

    #[fuchsia::test(threads = 3, allow_interrupts = true)]
    async fn serialized_unbind_ready_irq_prevents_callback() {
        let dispatcher = ScopeDispatcher::builder().serialize_callbacks(true).build();

        #[repr(C)]
        struct UnbinderIrq {
            irq: async_irq_t,
            dispatcher_arc: Arc<ScopeDispatcher>,
            v_irq2: VirtualInterrupt,
            target_irq: *mut async_irq_t,
            done_tx: mpsc::UnboundedSender<zx_status_t>,
        }

        // SAFETY: `target_irq` points to a heap-boxed `async_irq_t` kept alive until after
        // `dispatcher.shutdown().await`.
        unsafe impl Send for UnbinderIrq {}

        unsafe extern "C" fn unbinder_cb(
            dispatcher: *mut async_dispatcher_t,
            irq: *mut async_irq_t,
            status: zx_status_t,
            _packet: *const zx_packet_interrupt_t,
        ) {
            if status != ZX_OK {
                return;
            }
            // SAFETY: `irq` is the first field of `#[repr(C)]` `UnbinderIrq`.
            let ctx = unsafe { &*irq.cast::<UnbinderIrq>() };

            // Trigger `v_irq2` while this callback occupies `service_loop` and wait until another
            // executor worker thread queues `target_irq` in `ready_events`.
            ctx.v_irq2.trigger(BootInstant::from_nanos(2)).unwrap();
            while ctx.dispatcher_arc.service_queue.lock().ready_events.is_empty() {
                std::thread::yield_now();
            }

            // SAFETY: `ctx.target_irq` is a bound IRQ on `dispatcher`.
            let res = unsafe { async_unbind_irq(dispatcher, ctx.target_irq) };
            assert!(ctx.dispatcher_arc.service_queue.lock().ready_events.is_empty());
            ctx.done_tx.unbounded_send(res).unwrap();
        }

        unsafe extern "C" fn panic_irq_cb(
            _dispatcher: *mut async_dispatcher_t,
            _irq: *mut async_irq_t,
            _status: zx_status_t,
            _packet: *const zx_packet_interrupt_t,
        ) {
            panic!("unbound queued IRQ callback must not run");
        }

        let v_irq1 = VirtualInterrupt::create_virtual().unwrap();
        let v_irq2 = VirtualInterrupt::create_virtual().unwrap();
        let (done_tx, mut done_rx) = mpsc::unbounded();

        let mut target_irq = Box::new(async_irq_t {
            state: async_state_t::default(),
            handler: Some(panic_irq_cb),
            object: v_irq2.raw_handle(),
        });

        let mut unbinder = Box::new(UnbinderIrq {
            irq: async_irq_t {
                state: async_state_t::default(),
                handler: Some(unbinder_cb),
                object: v_irq1.raw_handle(),
            },
            dispatcher_arc: dispatcher.clone(),
            v_irq2,
            target_irq: &mut *target_irq,
            done_tx,
        });

        // SAFETY: Both structs remain alive until after `shutdown().await`.
        unsafe {
            assert_eq!(async_bind_irq(dispatcher.as_ptr().cast_mut(), &mut unbinder.irq), ZX_OK);
            assert_eq!(async_bind_irq(dispatcher.as_ptr().cast_mut(), &mut *target_irq), ZX_OK);
        }

        v_irq1.trigger(BootInstant::from_nanos(1)).unwrap();

        assert_eq!(done_rx.next().await.unwrap(), ZX_OK);
        dispatcher.shutdown().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn serialized_ready_events_interleave_with_tasks() {
        let dispatcher = ScopeDispatcher::builder().serialize_callbacks(true).build();
        let (order_tx, mut order_rx) = mpsc::unbounded::<&'static str>();

        #[repr(C)]
        struct SeedWait {
            wait: async_wait_t,
            dispatcher_arc: Arc<ScopeDispatcher>,
            event2: zx::Event,
            event3: zx::Event,
            order_tx: mpsc::UnboundedSender<&'static str>,
            tasks_to_post: [*mut async_task_t; 2],
        }

        // SAFETY: `tasks_to_post` points to heap-boxed `RecordedTask`s owned by the test future
        // until after `dispatcher.shutdown().await`.
        unsafe impl Send for SeedWait {}

        #[repr(C)]
        struct RecordedWait {
            wait: async_wait_t,
            label: &'static str,
            order_tx: mpsc::UnboundedSender<&'static str>,
        }

        #[repr(C)]
        struct RecordedTask {
            task: async_task_t,
            label: &'static str,
            order_tx: mpsc::UnboundedSender<&'static str>,
        }

        unsafe extern "C" fn on_seed_wait(
            dispatcher: *mut async_dispatcher_t,
            wait: *mut async_wait_t,
            status: zx_status_t,
            _signal: *const zx_packet_signal_t,
        ) {
            assert_eq!(status, ZX_OK);
            // SAFETY: `wait` is the first field of `#[repr(C)]` `SeedWait`.
            let ctx = unsafe { &*wait.cast::<SeedWait>() };
            ctx.order_tx.unbounded_send("wait1").unwrap();

            // Signal `event2` and `event3` while this callback occupies `service_loop`, and wait
            // until another executor worker thread has queued both into `ready_events`.
            ctx.event2.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();
            ctx.event3.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();
            while ctx.dispatcher_arc.service_queue.lock().ready_events.len() < 2 {
                std::thread::yield_now();
            }

            // Now post `task1` and `task2` so both `ready_events` (`[wait2, wait3]`) and `tasks`
            // (`[task1, task2]`) are populated before `service_loop` chooses the next item.
            for task_ptr in ctx.tasks_to_post {
                // SAFETY: `task_ptr` points to a boxed `RecordedTask` kept alive until shutdown.
                assert_eq!(unsafe { async_post_task(dispatcher, task_ptr) }, ZX_OK);
            }
        }

        unsafe extern "C" fn on_wait(
            _dispatcher: *mut async_dispatcher_t,
            wait: *mut async_wait_t,
            status: zx_status_t,
            _signal: *const zx_packet_signal_t,
        ) {
            assert_eq!(status, ZX_OK);
            // SAFETY: `wait` is the first field of `#[repr(C)]` `RecordedWait`.
            let ctx = unsafe { &*wait.cast::<RecordedWait>() };
            ctx.order_tx.unbounded_send(ctx.label).unwrap();
        }

        unsafe extern "C" fn on_task(
            _dispatcher: *mut async_dispatcher_t,
            task: *mut async_task_t,
            status: zx_status_t,
        ) {
            assert_eq!(status, ZX_OK);
            // SAFETY: `task` is the first field of `#[repr(C)]` `RecordedTask`.
            let ctx = unsafe { &*task.cast::<RecordedTask>() };
            ctx.order_tx.unbounded_send(ctx.label).unwrap();
        }

        let event1 = zx::Event::create();
        let event2 = zx::Event::create();
        let event3 = zx::Event::create();

        let mut t1 = Box::new(RecordedTask {
            task: async_task_t {
                state: async_state_t::default(),
                handler: Some(on_task),
                deadline: MonotonicInstant::INFINITE_PAST.into_nanos(),
            },
            label: "task1",
            order_tx: order_tx.clone(),
        });
        let mut t2 = Box::new(RecordedTask {
            task: async_task_t {
                state: async_state_t::default(),
                handler: Some(on_task),
                deadline: MonotonicInstant::INFINITE_PAST.into_nanos(),
            },
            label: "task2",
            order_tx: order_tx.clone(),
        });

        let mut w2 = Box::new(RecordedWait {
            wait: async_wait_t {
                state: async_state_t::default(),
                handler: Some(on_wait),
                object: event2.raw_handle(),
                trigger: Signals::EVENT_SIGNALED.bits(),
                options: 0,
            },
            label: "wait2",
            order_tx: order_tx.clone(),
        });
        let mut w3 = Box::new(RecordedWait {
            wait: async_wait_t {
                state: async_state_t::default(),
                handler: Some(on_wait),
                object: event3.raw_handle(),
                trigger: Signals::EVENT_SIGNALED.bits(),
                options: 0,
            },
            label: "wait3",
            order_tx: order_tx.clone(),
        });
        let mut w1 = Box::new(SeedWait {
            wait: async_wait_t {
                state: async_state_t::default(),
                handler: Some(on_seed_wait),
                object: event1.raw_handle(),
                trigger: Signals::EVENT_SIGNALED.bits(),
                options: 0,
            },
            dispatcher_arc: dispatcher.clone(),
            event2,
            event3,
            order_tx,
            tasks_to_post: [&mut t1.task, &mut t2.task],
        });

        // SAFETY: All boxed structs remain alive until after `shutdown().await`.
        unsafe {
            assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut w1.wait), ZX_OK);
            assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut w2.wait), ZX_OK);
            assert_eq!(async_begin_wait(dispatcher.as_ptr().cast_mut(), &mut w3.wait), ZX_OK);
        }
        event1.signal(Signals::NONE, Signals::EVENT_SIGNALED).unwrap();

        let mut recorded = Vec::with_capacity(5);
        for _ in 0..5 {
            recorded.push(order_rx.next().await.unwrap());
        }

        // `wait1` runs first, then `task1` and `task2` must interleave with `wait2` and `wait3`
        // rather than being starved behind both waits.
        assert_eq!(recorded[0], "wait1");
        assert_eq!(recorded[1], "task1");
        assert!(recorded[2] == "wait2" || recorded[2] == "wait3");
        assert_eq!(recorded[3], "task2");
        assert!(recorded[4] == "wait2" || recorded[4] == "wait3");
        assert_ne!(recorded[2], recorded[4]);

        dispatcher.shutdown().await;
    }

    #[fuchsia::test]
    async fn shutdown_cancel_task_can_call_post_task() {
        let dispatcher = ScopeDispatcher::new();

        #[repr(C)]
        struct RepostTask {
            task: async_task_t,
            followup: async_task_t,
            repost_status: AtomicUsize,
        }

        unsafe extern "C" fn on_task(
            dispatcher: *mut async_dispatcher_t,
            task: *mut async_task_t,
            status: zx_status_t,
        ) {
            assert_eq!(status, ZX_ERR_CANCELED);
            // SAFETY: `task` is the first field of `#[repr(C)]` `RepostTask`, boxed below and
            // kept alive until after `shutdown().await`.
            let ctx = unsafe { &mut *task.cast::<RepostTask>() };
            // Posting from a canceled task callback must not re-enter `service_queue`'s mutex.
            // SAFETY: `dispatcher` is valid and `ctx.followup` is a valid `async_task_t`.
            let res = unsafe { async_post_task(dispatcher, &mut ctx.followup) };
            ctx.repost_status.store(res as usize, Ordering::Release);
        }

        let mut task = Box::new(RepostTask {
            task: async_task_t {
                state: async_state_t::default(),
                handler: Some(on_task),
                deadline: MonotonicInstant::INFINITE.into_nanos(),
            },
            followup: async_task_t {
                state: async_state_t::default(),
                handler: Some(on_task),
                deadline: MonotonicInstant::INFINITE_PAST.into_nanos(),
            },
            repost_status: AtomicUsize::new(0),
        });

        // SAFETY: `task` stays pinned in a heap box until after `shutdown().await`.
        assert_eq!(
            unsafe { async_post_task(dispatcher.as_ptr().cast_mut(), &mut task.task) },
            ZX_OK
        );

        dispatcher.shutdown().await;
        assert_eq!(task.repost_status.load(Ordering::Acquire), ZX_ERR_BAD_STATE as usize);
    }

    #[fuchsia::test(threads = 2)]
    async fn short_deadline_tasks_never_lose_wakeup() {
        let dispatcher = ScopeDispatcher::builder().serialize_callbacks(true).build();
        // Exercise tight short-deadline tasks so a deadline can elapse between `executor.now()`
        // and `Timer::poll` inside `NextWorkFuture::poll`. Without looping on `Poll::Ready(())`,
        // `service_loop` drops the wakeup and hangs indefinitely.
        for delay_us in 0..200 {
            let deadline = zx::MonotonicInstant::after(zx::MonotonicDuration::from_micros(
                (delay_us % 20) as i64,
            ));
            dispatcher.after_deadline(deadline).await.unwrap();
        }
        dispatcher.shutdown().await;
    }
}
