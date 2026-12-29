// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The API for spawning dynamic kernel threads.
//!
//! If you want to run a closure on a kernel thread, check out [SpawnRequestBuilder] on
//! how to start and configure tasks that run closures.

use crate::execution::create_kernel_thread;
use crate::task::{
    CurrentTask, DelayedReleaser, Task, TaskFlags, ThreadLockupDetector, WrappedFuture,
    with_new_current_task,
};
use futures::TryFutureExt;
use futures::channel::oneshot;
use smallvec::SmallVec;
use starnix_logging::{CATEGORY_STARNIX, log_debug, log_error};
use starnix_sync::{DynamicThreadSpawnerLock, LockDepMutex};
use starnix_task_command::TaskCommand;
use starnix_types::ownership::release_after;
use starnix_uapi::errno;
use starnix_uapi::errors::Errno;
use std::future::Future;
use std::sync::mpsc::{SendError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;

type BoxedClosure = Box<dyn FnOnce(&CurrentTask) -> () + Send + 'static>;

const DEFAULT_THREAD_ROLE: &str = "fuchsia.starnix.fair.16";

/// A builder for configuring new tasks to spawn.
///
/// The builder allows us to set up several different flavors of possible
/// tasks to spawn, with a menu of options as follows:
///
/// - A task may or may not have a name.
/// - A task may or may not have an assigned scheduler role.
/// - A task may be a sync, or an async closure.
/// - A task may return a result, or may not return a result.
/// - The task's result can be collected synchronously, asynchronously, or not collected at all.
///
/// Note that these parameters are not perfectly orthogonal. For example, a task spawned from an
/// async closure can not return a value asynchronously. (This is not a limitation of the approach,
/// rather it's the API that we explicitly use today.) Also, some parameter combinations do not
/// make sense, for example a spawn request can not have both a sync and an async closure to run.
///
/// The builder API is designed in a way that only allows chaining the configuration options which
/// are valid at that point in the configuration process. Invalid option combinations are
/// compile-time(!) errors. It will only allow creating a [SpawnRequest] if enough parameters have
/// been passed such that there is enough information to create a request. It will not allow
/// passing conflicting parameters: for example, if you already passed one synchronous closure, it
/// is impossible to pass another closure and have the code compile without errors.
///
/// ## Usage
///
/// Call [SpawnRequestBuilder::new()] to start building. Refer to the unit tests in this module for
/// usage examples.
pub struct SpawnRequestBuilder<C: ClosureKind> {
    debug_name: &'static str,
    role: Option<&'static str>,
    closure_kind: C,
}

/// You can only create an empty request builder.
impl SpawnRequestBuilder<ClosureNone> {
    /// Creates a new spawn request builder.
    pub fn new() -> Self {
        Self { role: None, closure_kind: ClosureNone {}, debug_name: "kthreadd" }
    }
}

/// You can call these at any point in the builder's lifecycle.
impl<C: ClosureKind> SpawnRequestBuilder<C> {
    /// Set a role to apply to the thread that will run your closure.
    pub fn with_role(self, role: &'static str) -> Self {
        Self { role: Some(role), ..self }
    }

    /// Set a task name to apply to the thread that will run your closure.
    pub fn with_debug_name(self, debug_name: &'static str) -> Self {
        Self { debug_name, ..self }
    }
}

/// You can call these only if you have not provided a closure yet.
impl SpawnRequestBuilder<ClosureNone> {
    /// Provides the closure that the spawner will run.
    pub fn with_sync_closure<F, T>(
        self,
        f: F,
    ) -> SpawnRequestBuilder<impl FnOnce(&CurrentTask) -> T + Send + 'static>
    where
        T: Send + 'static,
        F: FnOnce(&CurrentTask) -> T + Send + 'static,
    {
        let SpawnRequestBuilder { role, closure_kind: _, debug_name } = self;
        SpawnRequestBuilder { role, closure_kind: f, debug_name }
    }

    /// Provides the closure that the spawner will run.
    pub fn with_async_closure<F, T>(
        self,
        f: F,
    ) -> SpawnRequestBuilder<impl FnOnce(&CurrentTask) -> T + Send + 'static>
    where
        T: Send + 'static,
        F: AsyncFnOnce(&CurrentTask) -> T + Send + 'static,
    {
        let sync_fn = async_to_sync(f, self.debug_name);
        self.with_sync_closure(sync_fn)
    }
}

/// A fully configured spawn request.
pub struct SpawnRequest {
    /// The closure to run.
    closure: BoxedClosure,
    /// A name to give to the task.
    debug_name: &'static str,
}

impl<T, F> SpawnRequestBuilder<F>
where
    T: Send + 'static,
    F: FnOnce(&CurrentTask) -> T + Send + 'static,
{
    /// Build a spawn request.
    pub fn build(self) -> SpawnRequest {
        let Self { role, closure_kind, debug_name } = self;
        let closure = closure_kind;
        let closure = maybe_apply_role(role, closure);
        let closure = Box::new(move |current_task: &CurrentTask| {
            fuchsia_trace::duration!(CATEGORY_STARNIX, debug_name);
            let _ = closure(current_task);
        });
        SpawnRequest { closure, debug_name }
    }

    /// Like [build], but allows receiving a result synchronously.
    /// Do not forget to submit the spawn request to a spawner.
    ///
    /// Example:
    ///
    /// ```
    /// let (result_fn, request) = /*...*/ .build_with_sync_result();
    /// // spawn `request`
    /// let result = result_fn();
    /// ```
    pub fn build_with_sync_result(self) -> (impl FnOnce() -> Result<T, Errno>, SpawnRequest) {
        let Self { role, closure_kind, debug_name } = self;
        let closure = closure_kind;
        let (sender, receiver) = fuchsia_sync::oneshot::channel::<T>();
        let result_fn = move || {
            receiver.recv().map_err(|err| errno!(EINTR, format!("while receiving: {err:?}")))
        };
        let closure = maybe_apply_role(role, move |current_task| {
            let sender = sender.claim();
            let _ = sender.send(closure(current_task));
        });
        let closure = Box::new(move |current_task: &CurrentTask| {
            fuchsia_trace::duration!(CATEGORY_STARNIX, debug_name);
            closure(current_task);
        });
        (result_fn, SpawnRequest { closure, debug_name })
    }

    /// Like [build], but allows receiving a result as a future.
    /// Do not forget to submit the spawn request to a spawner.
    ///
    /// Example:
    ///
    /// ```
    /// let (result_fut, request) = /*...*/ .build_with_async_result();
    /// // spawn `request`
    /// let result = result_fut.await;
    /// ```
    pub fn build_with_async_result(self) -> (impl Future<Output = Result<T, Errno>>, SpawnRequest) {
        let Self { role, closure_kind, debug_name } = self;
        let closure = closure_kind;
        let (sender_async, result_fut) = oneshot::channel::<T>();
        let maybe_with_role = maybe_apply_role(role, closure);
        let repackaged = Box::new(move |current_task: &CurrentTask| {
            fuchsia_trace::duration!(CATEGORY_STARNIX, debug_name);
            let result = maybe_with_role(current_task);
            let _ = sender_async.send(result);
        });
        let result_fut =
            result_fut.map_err(|err| errno!(EINTR, format!("while receiving async: {err:?}")));
        (result_fut, SpawnRequest { closure: repackaged, debug_name })
    }
}

/// A thread pool that immediately execute any new work sent to it and keep a maximum number of
/// idle threads.
#[derive(Debug)]
pub struct DynamicThreadSpawner {
    state: Arc<LockDepMutex<DynamicThreadSpawnerState, DynamicThreadSpawnerLock>>,
    /// The weak system task to create the kernel thread associated with each thread.
    system_task: Weak<Task>,
    /// A persistent thread that is used to create new thread. This ensures that threads are
    /// created from the initial starnix process and are not tied to a specific task.
    persistent_thread: RunningThread,
}

/// Wrap a closure with a thread role assignment, if one is available.
fn maybe_apply_role<R, F>(
    role: Option<&'static str>,
    f: F,
) -> impl FnOnce(&CurrentTask) -> R + Send + 'static
where
    F: FnOnce(&CurrentTask) -> R + Send + 'static,
{
    move |current_task| {
        if let Some(role) = role {
            if let Err(e) = fuchsia_scheduler::set_role_for_this_thread(role) {
                log_debug!(e:%; "failed to set kthread role");
            }
            let result = f(current_task);
            if let Err(e) = fuchsia_scheduler::set_role_for_this_thread(DEFAULT_THREAD_ROLE) {
                log_debug!(e:%; "failed to reset kthread role to default priority");
            }
            result
        } else {
            f(current_task)
        }
    }
}

/// Convert async closure to sync closure that can be submitted to the spawner.
fn async_to_sync<T, F>(f: F, name: &'static str) -> impl FnOnce(&CurrentTask) -> T + Send + 'static
where
    T: Send + 'static,
    F: AsyncFnOnce(&CurrentTask) -> T + Send + 'static,
{
    move |current_task| {
        let mut exec = fuchsia_async::LocalExecutor::default();

        let wrapped_future = WrappedSpawnedFuture::new(
            current_task,
            ThreadLockupDetector::track_future(f(current_task)),
            name,
        );
        let _waiting_guard = ThreadLockupDetector::pause_tracking();
        exec.run_singlethreaded(wrapped_future)
    }
}

/// Denotes whether a closure has been provided. A request can not be
/// built at all without a closure.
///
/// See [SpawnRequestBuilder] for usage details.
pub trait ClosureKind {}

/// A builder type state where no closure has been provided yet.
///
/// See [SpawnRequestBuilder] for usage details.
pub struct ClosureNone {}
impl ClosureKind for ClosureNone {}

/// A builder type state where a closure has been provided.
/// See [SpawnRequestBuilder] for usage details.
impl<T: Send + 'static, FN: FnOnce(&CurrentTask) -> T + Send + 'static> ClosureKind for FN {}

#[derive(Debug)]
struct DynamicThreadSpawnerState {
    threads: Vec<RunningThread>,
    idle_threads: u8,
    max_idle_threads: u8,
    // Exited threads still in `threads` waiting to be joined and removed on a later dispatch.
    unreaped_threads: usize,
}

impl DynamicThreadSpawner {
    pub fn new(
        max_idle_threads: u8,
        system_task: Weak<Task>,
        debug_name: impl Into<String>,
    ) -> Self {
        let persistent_thread =
            RunningThread::new_persistent(system_task.clone(), debug_name.into());
        Self {
            state: Arc::new(
                DynamicThreadSpawnerState {
                    max_idle_threads,
                    idle_threads: 0,
                    unreaped_threads: 0,
                    threads: vec![],
                }
                .into(),
            ),
            system_task,
            persistent_thread,
        }
    }

    /// Run a given closure on a thread based on the provided [SpawnRequest].
    ///
    /// Use [SpawnRequestBuilder::new()] to start configuring a [SpawnRequest].
    ///
    /// This method will use an idle thread in the pool if one is available, otherwise it will
    /// start a new thread. When this method returns, it is guaranteed that a thread is
    /// responsible to start running the closure.
    pub fn spawn_from_request(&self, spawn_request: SpawnRequest) {
        // Check whether a thread already exists to handle the request, and reap any exited threads.
        let mut function: BoxedClosure = spawn_request.closure;
        // Reaped threads are joined when `reaped` is dropped. It is declared before `state` so that
        // it is dropped after `state`, and never joins a thread while the spawner lock is held.
        let mut reaped: SmallVec<[RunningThread; 4]> = SmallVec::new();
        let mut state = self.state.lock();
        for i in (0..state.threads.len()).rev() {
            if state.unreaped_threads == 0 {
                break;
            }
            if state.threads[i].is_finished() {
                state.unreaped_threads -= 1;
                reaped.push(state.threads.swap_remove(i));
            }
        }
        if state.idle_threads > 0 {
            let mut i = 0;
            while i < state.threads.len() {
                match state.threads[i].try_dispatch(function) {
                    Ok(_) => {
                        // The dispatch succeeded.
                        state.idle_threads -= 1;
                        return;
                    }
                    Err(TrySendError::Full(f)) => {
                        // The thread is busy.
                        function = f;
                        i += 1;
                    }
                    Err(TrySendError::Disconnected(f)) => {
                        // The receiver is disconnected, meaning the thread has terminated.
                        // Collect it in `reaped` so it is dropped/joined after releasing `state`.
                        state.unreaped_threads -= 1;
                        reaped.push(state.threads.swap_remove(i));
                        function = f;
                    }
                }
            }
        }

        // A new thread must be created. It needs to be done from the persistent thread.
        let mut channel = std::pin::pin!(fuchsia_sync::oneshot::Oneshot::<RunningThread>::new());
        let (sender, receiver) = channel.as_mut().split();
        let dispatch_function: BoxedClosure = Box::new({
            let state = self.state.clone();
            let system_task = self.system_task.clone();
            move |_| {
                let sender = sender.claim();
                sender
                    .send(RunningThread::new(
                        state,
                        system_task,
                        spawn_request.debug_name.to_string(),
                        function,
                    ))
                    .expect("receiver must not be dropped");
            }
        });
        self.persistent_thread
            .dispatch(dispatch_function)
            .expect("persistent thread should not have ended.");
        state.threads.push(receiver.recv().expect("persistent thread should not have ended."));
    }
}

type WrappedSpawnedFuture<'a, F> = WrappedFuture<F, &'a CurrentTask>;

impl<'a, F: 'a> WrappedSpawnedFuture<'a, F> {
    fn new(current_task: &'a CurrentTask, fut: F, name: &'static str) -> Self {
        Self::new_with_cleaner(current_task, trigger_delayed_releaser, fut, name)
    }
}

fn trigger_delayed_releaser(current_task: &CurrentTask) {
    current_task.trigger_delayed_releaser();
}

fn run_spawner_closure(current_task: &CurrentTask, f: BoxedClosure) {
    let _guard = ThreadLockupDetector::track();
    debug_assert!(!current_task.flags().contains(TaskFlags::WORK_CANCELLED));
    // Clear any task-specific signal state before running `f` in case a signal was queued while
    // this worker sat idle.
    current_task.reset_signal_state_if_flagged();
    f(current_task);
    debug_assert!(!current_task.flags().contains(TaskFlags::WORK_CANCELLED));
    // Reset per-task signal state if flagged before running delayed releasers and returning to the
    // idle pool, staying lock-free when no signal state was modified. Kernel threads never return
    // to userspace to dequeue signals, so leaving pending signals or modified signal state set
    // would affect delayed release or subsequent dispatches on this worker.
    current_task.reset_signal_state_if_flagged();
    // Apply any delayed releasers, then ensure no signal raised during release lingers while the
    // worker is idle.
    current_task.trigger_delayed_releaser();
    current_task.reset_signal_state_if_flagged();
}

#[derive(Debug)]
struct RunningThread {
    thread: Option<JoinHandle<()>>,
    sender: Option<SyncSender<BoxedClosure>>,
}

impl RunningThread {
    fn new(
        state: Arc<LockDepMutex<DynamicThreadSpawnerState, DynamicThreadSpawnerLock>>,
        system_task: Weak<Task>,
        debug_task_name: String,
        f: BoxedClosure,
    ) -> Self {
        let (sender, receiver) = sync_channel::<BoxedClosure>(0);
        let thread = Some(
            std::thread::Builder::new()
                .name("kthread-dynamic-worker".to_string())
                .spawn(move || {
                    let _rcu_registration = fuchsia_rcu::register_thread();

                    let result =
                        with_new_current_task(&system_task, debug_task_name, |current_task| {
                            while let Ok(f) = receiver.recv() {
                                run_spawner_closure(current_task, f);
                                let mut state = state.lock();
                                if state.idle_threads >= state.max_idle_threads {
                                    // Enough threads are already idle, so terminate this one.
                                    // Dropping `receiver` disconnects it and lets a future
                                    // dispatch join and remove it from `threads`.
                                    state.unreaped_threads += 1;
                                    return;
                                }
                                state.idle_threads += 1;
                            }
                        });
                    if let Err(e) = result {
                        log_error!("Unable to create a kernel thread: {e:?}");
                    }
                })
                .expect("able to create threads"),
        );
        let result = Self { thread, sender: Some(sender) };
        // The dispatch cannot fail because the thread can only finish after having executed at
        // least one task, and this is the first task ever dispatched to it.
        result
            .sender
            .as_ref()
            .expect("sender should never be None")
            .send(f)
            .expect("Dispatch cannot fail");
        result
    }

    fn new_persistent(system_task: Weak<Task>, task_name: String) -> Self {
        // The persistent thread doesn't need to do any rendez-vous when received task.
        let (sender, receiver) = sync_channel::<BoxedClosure>(20);
        let thread = Some(
            std::thread::Builder::new()
                .name("kthread-persistent-worker".to_string())
                .spawn(move || {
                    let _rcu_registration = fuchsia_rcu::register_thread();
                    let current_task = {
                        let Some(system_task) = system_task.upgrade() else {
                            return;
                        };
                        match create_kernel_thread(
                            &system_task,
                            TaskCommand::new(task_name.as_bytes()),
                        ) {
                            Ok(task) => task,
                            Err(e) => {
                                log_error!("Unable to create a kernel thread: {e:?}");
                                return;
                            }
                        }
                    };
                    release_after!(current_task, {
                        while let Ok(f) = receiver.recv() {
                            run_spawner_closure(&current_task, f);
                        }
                    });

                    // Ensure that no releasables are registered after this point as we unwind the stack.
                    DelayedReleaser::finalize();
                })
                .expect("able to create threads"),
        );
        Self { thread, sender: Some(sender) }
    }

    fn is_finished(&self) -> bool {
        self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }

    fn try_dispatch(&self, f: BoxedClosure) -> Result<(), TrySendError<BoxedClosure>> {
        self.sender.as_ref().expect("sender should never be None").try_send(f)
    }

    fn dispatch(&self, f: BoxedClosure) -> Result<(), SendError<BoxedClosure>> {
        self.sender.as_ref().expect("sender should never be None").send(f)
    }
}

impl Drop for RunningThread {
    fn drop(&mut self) {
        self.sender = None;
        match self.thread.take() {
            Some(thread) => thread.join().expect("Thread should join."),
            _ => panic!("Thread should never be None"),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signals::{SignalInfo, send_standard_signal};
    use crate::task::TaskStateCode;
    use crate::testing::spawn_kernel_and_run;
    use crate::vfs::buffers::VecInputBuffer;
    use crate::vfs::pipe::new_pipe;
    use starnix_sync::InterruptibleEvent;
    use starnix_uapi::sigaltstack;
    use starnix_uapi::signals::{SIGPIPE, SIGUSR1, SIGUSR2, SigSet};

    #[fuchsia::test]
    async fn run_simple_task() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(2, current_task.weak_task(), "kthreadd");
            // Type decorations are needed sometimes to avoid "closure type is
            // not general enough" error.
            let closure = move |_: &CurrentTask| {};
            let req = SpawnRequestBuilder::new().with_sync_closure(closure).build();
            spawner.spawn_from_request(req);
        })
        .await;
    }

    #[fuchsia::test]
    async fn blocked_kernel_thread_reports_sleeping() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(1, current_task.weak_task(), "kthreadd");
            let (task_sender, task_receiver) = std::sync::mpsc::channel();
            let (release_sender, release_receiver) = std::sync::mpsc::channel::<()>();
            let closure = move |current_task: &CurrentTask| {
                assert_eq!(current_task.state_code(), TaskStateCode::Running);
                task_sender.send(current_task.weak_task()).unwrap();
                // Blocks on a Zircon futex, not on a Starnix waiter.
                let _ = release_receiver.recv();
            };
            spawner
                .spawn_from_request(SpawnRequestBuilder::new().with_sync_closure(closure).build());
            let task = task_receiver.recv().unwrap().upgrade().expect("kernel thread is alive");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut observed_state = task.state_code();
            while observed_state != TaskStateCode::Sleeping && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
                observed_state = task.state_code();
            }
            release_sender.send(()).unwrap();
            assert_eq!(
                observed_state,
                TaskStateCode::Sleeping,
                "blocked kernel thread should report Sleeping while waiting on channel"
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn run_10_tasks() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(2, current_task.weak_task(), "kthreadd");
            for _ in 0..10 {
                let closure = move |_: &CurrentTask| {};
                let opts = SpawnRequestBuilder::new().with_sync_closure(closure).build();
                spawner.spawn_from_request(opts);
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn many_threads_finishing_together_do_not_overflow_idle_count() {
        spawn_kernel_and_run(async |current_task| {
            const MAX_IDLE: u8 = 2;
            const TASKS: usize = (u8::MAX as usize) + 5;
            const EXPECTED_UNREAPED: usize = TASKS - MAX_IDLE as usize;
            let spawner = DynamicThreadSpawner::new(MAX_IDLE, current_task.weak_task(), "kthreadd");
            let blocked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let all_blocked = Arc::new(fuchsia_sync::Completion::new());
            let release = Arc::new(fuchsia_sync::Completion::new());
            // Keep TASKS threads busy at once, then let them all finish.
            for _ in 0..TASKS {
                let blocked2 = Arc::clone(&blocked);
                let all_blocked2 = Arc::clone(&all_blocked);
                let release2 = Arc::clone(&release);
                let closure = move |_: &CurrentTask| {
                    if blocked2.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1 == TASKS {
                        all_blocked2.signal();
                    }
                    release2.wait();
                };
                spawner.spawn_from_request(
                    SpawnRequestBuilder::new().with_sync_closure(closure).build(),
                );
            }
            assert!(
                all_blocked.wait_for(std::time::Duration::from_secs(30)),
                "timed out waiting for {TASKS} threads to block (blocked={})",
                blocked.load(std::sync::atomic::Ordering::Acquire)
            );
            release.signal();
            // Up to `MAX_IDLE` threads remain idle; the rest exit as `unreaped_threads` without
            // overflowing `idle_threads: u8`.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let (idle, unreaped) = {
                    let state = spawner.state.lock();
                    (state.idle_threads, state.unreaped_threads)
                };
                assert!(
                    idle <= MAX_IDLE,
                    "idle_threads ({idle}) exceeded max_idle_threads ({MAX_IDLE})"
                );
                if idle == MAX_IDLE && unreaped == EXPECTED_UNREAPED {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for idle={MAX_IDLE}, unreaped={EXPECTED_UNREAPED} \
                     (idle={idle}, unreaped={unreaped})"
                );
                fuchsia_async::Timer::new(std::time::Duration::from_millis(10)).await;
            }
            // Poll until all exited workers finish teardown and are reaped, dispatching a reap
            // trigger only when MAX_IDLE workers are idle and unreaped_threads > 0 so prior dispatches
            // return to idle first and any transient extra worker exits and gets reaped.
            let reap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let (threads_len, idle_threads, unreaped_threads) = {
                    let state = spawner.state.lock();
                    (state.threads.len(), state.idle_threads, state.unreaped_threads)
                };
                if threads_len == usize::from(MAX_IDLE)
                    && unreaped_threads == 0
                    && idle_threads == MAX_IDLE
                {
                    break;
                }
                if idle_threads == MAX_IDLE && unreaped_threads > 0 {
                    let (result, req) = SpawnRequestBuilder::new()
                        .with_sync_closure(|_| 7)
                        .build_with_sync_result();
                    spawner.spawn_from_request(req);
                    assert_eq!(result(), Ok(7));
                }
                assert!(
                    std::time::Instant::now() < reap_deadline,
                    "timed out reaping exited threads \
                     (threads_len={threads_len}, idle_threads={idle_threads}, \
                     unreaped_threads={unreaped_threads})"
                );
                fuchsia_async::Timer::new(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn blocking_task_do_not_prevent_further_processing() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(1, current_task.weak_task(), "kthreadd");

            let pair = Arc::new((fuchsia_sync::Mutex::new(false), fuchsia_sync::Condvar::new()));
            for _ in 0..10 {
                let pair2 = Arc::clone(&pair);
                let closure = move |_: &CurrentTask| {
                    let (lock, cvar) = &*pair2;
                    let mut cont = lock.lock();
                    while !*cont {
                        cvar.wait(&mut cont);
                    }
                };
                let req = SpawnRequestBuilder::new().with_sync_closure(closure).build();
                spawner.spawn_from_request(req);
            }

            let closure = move |_: &CurrentTask| {
                let (lock, cvar) = &*pair;
                let mut cont = lock.lock();
                *cont = true;
                cvar.notify_all();
            };

            let (result, req) =
                SpawnRequestBuilder::new().with_sync_closure(closure).build_with_sync_result();
            spawner.spawn_from_request(req);

            assert_eq!(result(), Ok(()));
        })
        .await;
    }

    #[fuchsia::test]
    async fn run_spawn_and_get_result() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(2, current_task.weak_task(), "kthreadd");

            let (result, req) =
                SpawnRequestBuilder::new().with_sync_closure(|_| 3).build_with_sync_result();
            spawner.spawn_from_request(req);
            assert_eq!(result(), Ok(3));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_spawn_async() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(2, current_task.weak_task(), "kthreadd");

            // The closure free variables must be decorated with their respective types,
            // the rust compiler gets confused otherwise and is unable to infer the correct
            // lifetimes. Interestingly, adding your own lifetimes here does *not* help.
            let closure = move |current_task: &CurrentTask| {
                let mut exec = fuchsia_async::LocalExecutor::default();
                let fut = async {};
                let wrapped_future = WrappedSpawnedFuture::new(current_task, fut, "test-async");
                exec.run_singlethreaded(wrapped_future);
            };
            let req = SpawnRequestBuilder::new().with_sync_closure(closure).build();
            spawner.spawn_from_request(req);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_spawn_async_closure() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(2, current_task.weak_task(), "kthreadd");
            let fut = async |_: &CurrentTask| 42;
            let (result, req) =
                SpawnRequestBuilder::new().with_async_closure(fut).build_with_sync_result();
            spawner.spawn_from_request(req);
            assert_eq!(result(), Ok(42));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_spawn_sync_to_async_result() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(2, current_task.weak_task(), "kthreadd");
            let fut = async |_: &CurrentTask| 42;
            let (result, req) =
                SpawnRequestBuilder::new().with_async_closure(fut).build_with_sync_result();

            let fut2 = async move |_: &CurrentTask| result().unwrap();
            let (result2, req2) =
                SpawnRequestBuilder::new().with_async_closure(fut2).build_with_sync_result();
            spawner.spawn_from_request(req2);
            spawner.spawn_from_request(req);
            assert_eq!(result2(), Ok(42));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_spawn_async_to_async_result() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(2, current_task.weak_task(), "kthreadd");
            let fut = async |_: &CurrentTask| 42;
            let (result_fut, req) =
                SpawnRequestBuilder::new().with_async_closure(fut).build_with_async_result();

            let fut2 = async move |_: &CurrentTask| result_fut.await.unwrap();
            let (result2, req2) =
                SpawnRequestBuilder::new().with_async_closure(fut2).build_with_sync_result();
            spawner.spawn_from_request(req2);
            spawner.spawn_from_request(req);
            assert_eq!(result2(), Ok(42));
        })
        .await;
    }

    async fn wait_for_single_idle_worker(spawner: &DynamicThreadSpawner, worker: &Task) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let idle = spawner.state.lock().idle_threads;
            if idle == 1 && worker.state_code() == TaskStateCode::Sleeping {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for worker to park in idle pool (idle={idle}, state={:?})",
                worker.state_code()
            );
            fuchsia_async::Timer::new(std::time::Duration::from_millis(10)).await;
        }
    }

    fn assert_task_signal_state_clean(task: &Task) {
        assert!(!task.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS));
        assert!(!task.is_interrupt_pending());
        let state = task.read();
        assert_eq!(state.signal_mask(), SigSet::default());
        assert_eq!(state.task_specific_pending_signals(), SigSet::default());
        assert!(state.sigaltstack().is_none());
        assert!(state.saved_signal_mask().is_none());
    }

    fn assert_reused_worker_clean_and_blockable(
        spawner: &DynamicThreadSpawner,
        expected_tid: starnix_uapi::pid_t,
    ) {
        let (probe_result, probe_req) = SpawnRequestBuilder::new()
            .with_sync_closure(move |worker_task: &CurrentTask| {
                let tid = worker_task.get_tid();
                let flags = worker_task.flags();
                let interrupt_pending = worker_task.is_interrupt_pending();
                let (mask, pending, alt_stack, saved_mask) = {
                    let state = worker_task.read();
                    (
                        state.signal_mask(),
                        state.task_specific_pending_signals(),
                        state.sigaltstack(),
                        state.saved_signal_mask(),
                    )
                };
                let event = InterruptibleEvent::new();
                let guard = event.begin_wait();
                event.notify();
                let block_result = worker_task.block_until(
                    guard,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(30)),
                );
                (tid, flags, interrupt_pending, mask, pending, alt_stack, saved_mask, block_result)
            })
            .build_with_sync_result();
        spawner.spawn_from_request(probe_req);

        let (tid, flags, interrupt_pending, mask, pending, alt_stack, saved_mask, block_result) =
            probe_result().expect("probe closure");
        assert_eq!(tid, expected_tid);
        assert!(!flags.intersects(TaskFlags::SIGNAL_STATE_FLAGS));
        assert!(!interrupt_pending);
        assert_eq!(mask, SigSet::default());
        assert_eq!(pending, SigSet::default());
        assert!(alt_stack.is_none());
        assert!(saved_mask.is_none());
        assert_eq!(block_result, Ok(()));
    }

    #[fuchsia::test]
    async fn reused_worker_resets_sigpipe_before_subsequent_block_until() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(1, current_task.weak_task(), "kthreadd");
            let (pipe_read, pipe_write) = new_pipe(current_task).expect("new_pipe");
            drop(pipe_read);
            current_task.trigger_delayed_releaser();

            let (first_result, first_req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |worker_task: &CurrentTask| {
                    let err = pipe_write
                        .write(worker_task, &mut VecInputBuffer::new(b"x"))
                        .expect_err("broken pipe write should fail with EPIPE");
                    assert_eq!(err, errno!(EPIPE));
                    // Signals remain observable for the duration of the closure.
                    assert!(worker_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));
                    assert!(worker_task.is_interrupt_pending());
                    assert!(worker_task.read().task_specific_pending_signals().has_signal(SIGPIPE));
                    (worker_task.get_tid(), worker_task.weak_task())
                })
                .build_with_sync_result();
            spawner.spawn_from_request(first_req);
            let (first_tid, worker_weak) = first_result().expect("first closure");
            let worker_task = worker_weak.upgrade().expect("pooled worker alive");
            wait_for_single_idle_worker(&spawner, &worker_task).await;

            assert_task_signal_state_clean(&worker_task);
            assert_reused_worker_clean_and_blockable(&spawner, first_tid);
        })
        .await;
    }

    #[fuchsia::test]
    async fn reused_worker_resets_signal_masks_altstack_and_idle_signals() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(1, current_task.weak_task(), "kthreadd");

            let (first_result, first_req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |worker_task: &CurrentTask| {
                    {
                        let mut state = worker_task.write();
                        state.set_signal_mask(SigSet::from(SIGUSR1));
                        state.set_temporary_signal_mask(SigSet::from(SIGUSR2));
                        state.set_sigaltstack(Some(sigaltstack {
                            ss_size: 4096,
                            ..Default::default()
                        }));
                        state.enqueue_signal(SignalInfo::kernel(SIGUSR1));
                    }
                    assert!(worker_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));
                    assert!(worker_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK));
                    assert!(worker_task.flags().contains(TaskFlags::SIGNAL_STATE_MODIFIED));
                    assert!(worker_task.is_interrupt_pending());
                    (worker_task.get_tid(), worker_task.weak_task())
                })
                .build_with_sync_result();
            spawner.spawn_from_request(first_req);
            let (first_tid, worker_weak) = first_result().expect("first closure");
            let worker_task = worker_weak.upgrade().expect("pooled worker alive");
            wait_for_single_idle_worker(&spawner, &worker_task).await;

            // Signal mask, temporary mask, altstack, pending queue, and flags must all be reset
            // when the worker returns to the idle pool.
            assert_task_signal_state_clean(&worker_task);

            // A signal queued while the worker sits idle must also be cleared before the next
            // closure runs.
            send_standard_signal(&worker_task, SignalInfo::kernel(SIGPIPE));
            assert!(worker_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));
            assert!(worker_task.is_interrupt_pending());

            assert_reused_worker_clean_and_blockable(&spawner, first_tid);
        })
        .await;
    }

    #[fuchsia::test]
    async fn reused_worker_resets_mask_and_altstack_without_pending_signal() {
        spawn_kernel_and_run(async |current_task| {
            let spawner = DynamicThreadSpawner::new(1, current_task.weak_task(), "kthreadd");

            let (first_result, first_req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |worker_task: &CurrentTask| {
                    {
                        let mut state = worker_task.write();
                        state.set_signal_mask(SigSet::from(SIGUSR1));
                        state.set_sigaltstack(Some(sigaltstack {
                            ss_size: 4096,
                            ..Default::default()
                        }));
                    }
                    assert!(!worker_task.flags().intersects(
                        TaskFlags::SIGNALS_AVAILABLE | TaskFlags::TEMPORARY_SIGNAL_MASK
                    ));
                    assert!(worker_task.flags().contains(TaskFlags::SIGNAL_STATE_MODIFIED));
                    (worker_task.get_tid(), worker_task.weak_task())
                })
                .build_with_sync_result();
            spawner.spawn_from_request(first_req);
            let (first_tid, worker_weak) = first_result().expect("first closure");
            let worker_task = worker_weak.upgrade().expect("pooled worker alive");
            wait_for_single_idle_worker(&spawner, &worker_task).await;

            assert_task_signal_state_clean(&worker_task);
            assert_reused_worker_clean_and_blockable(&spawner, first_tid);
        })
        .await;
    }
}
