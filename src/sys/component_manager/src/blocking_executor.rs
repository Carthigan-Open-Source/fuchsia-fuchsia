// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! An executor for work that may block on storage.
//!
//! component_manager's main executor serves capability routing for the whole system, and the
//! storage stack depends on capability routing to make progress. For example, a block driver may
//! need a route to `fuchsia.scheduler.RoleManager` before a new thread can service I/O. If every
//! thread of the main executor were blocked on storage, such as on a page request for a VMO backed
//! by blobfs, neither side could make progress until the kernel timed out the page request.
//!
//! Work that may block on storage, such as reading from a VMO whose pages may not be resident, must
//! therefore not run on the main executor. [`BlockingExecutor`] runs such work on a small pool of
//! dedicated threads instead.

use fuchsia_async as fasync;
use futures::channel::oneshot;
use std::future::Future;
use std::sync::{Arc, mpsc};
use std::thread;

/// The number of worker threads that run tasks on the blocking executor.
const NUM_WORKER_THREADS: u8 = 2;

/// The name given to the blocking executor's threads, to make them stand out in thread dumps.
const THREAD_NAME: &str = "cm-blocking";

/// An executor whose tasks may block on storage without stalling component_manager's main
/// executor.
///
/// Cloning a `BlockingExecutor` produces another handle to the same executor. The executor stops
/// once every handle to it has been dropped.
#[derive(Clone, Debug)]
pub struct BlockingExecutor {
    inner: Arc<Inner>,
}

#[derive(Debug)]
enum Inner {
    /// Runs tasks on dedicated threads.
    Dedicated {
        scope: fasync::ScopeHandle,
        /// Stops the executor when dropped.
        _shutdown: oneshot::Sender<()>,
    },
    /// Runs tasks on the executor of the task that submits them.
    #[cfg(test)]
    Inline,
}

impl BlockingExecutor {
    /// Starts a new blocking executor on dedicated threads.
    ///
    /// # Panics
    ///
    /// Panics if the executor's threads cannot be spawned.
    pub fn new() -> Self {
        let (scope_sender, scope_receiver) = mpsc::sync_channel(1);
        let (shutdown_sender, shutdown_receiver) = oneshot::channel::<()>();
        thread::Builder::new()
            .name(THREAD_NAME.to_string())
            .spawn(move || {
                // The executor must be built on the thread that runs it, because building an
                // executor makes it the current thread's executor.
                let mut executor = fasync::SendExecutorBuilder::new()
                    .num_threads(NUM_WORKER_THREADS)
                    .worker_init(name_current_thread)
                    .build();
                if scope_sender.send(executor.root_scope().clone()).is_err() {
                    // `new` panicked before receiving the scope, so nothing can use the executor.
                    return;
                }
                executor.run(async move {
                    // Resolves once the last handle to the executor is dropped.
                    let _ = shutdown_receiver.await;
                });
            })
            .expect("failed to spawn the blocking executor's thread");
        let scope = scope_receiver.recv().expect("the blocking executor's thread exited early");
        Self { inner: Arc::new(Inner::Dedicated { scope, _shutdown: shutdown_sender }) }
    }

    /// Returns a `BlockingExecutor` that runs tasks on the executor of the task that submits
    /// them, rather than on dedicated threads.
    ///
    /// Unit tests use this so that tests which run their executor until it stalls observe all of
    /// the work that the code under test does.
    #[cfg(test)]
    pub fn new_inline() -> Self {
        Self { inner: Arc::new(Inner::Inline) }
    }

    /// Returns the scope of the blocking executor. Tasks spawned on it may block on storage.
    pub fn scope(&self) -> fasync::ScopeHandle {
        match &*self.inner {
            Inner::Dedicated { scope, .. } => scope.clone(),
            #[cfg(test)]
            Inner::Inline => fasync::EHandle::local().global_scope().clone(),
        }
    }

    /// Runs `future` to completion on the blocking executor and returns its output.
    pub async fn run<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> T {
        match &*self.inner {
            Inner::Dedicated { scope, .. } => scope.compute(future).await,
            #[cfg(test)]
            Inner::Inline => future.await,
        }
    }
}

/// Names the current thread after the blocking executor.
fn name_current_thread() {
    // The name only aids debugging, so failing to set it is harmless.
    let _ = fuchsia_runtime::with_thread_self(|thread| {
        thread.set_name(&zx::Name::new_lossy(THREAD_NAME))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    async fn tasks_run_on_other_threads() {
        let blocking_executor = BlockingExecutor::new();
        let current_thread = thread::current().id();
        let task_thread = blocking_executor.run(async { thread::current().id() }).await;
        assert_ne!(task_thread, current_thread);
    }

    #[fuchsia::test]
    async fn blocked_task_does_not_block_caller() {
        let blocking_executor = BlockingExecutor::new();
        let event = zx::Event::create();
        let task_event = event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        // The task signals USER_0 and then blocks its thread until USER_1 is signaled.
        let task = blocking_executor.run(async move {
            task_event.signal(zx::Signals::NONE, zx::Signals::USER_0).unwrap();
            task_event.wait_one(zx::Signals::USER_1, zx::MonotonicInstant::INFINITE).to_result()
        });

        // This test's single-threaded executor can only observe USER_0 and then signal USER_1 if
        // the blocked task isn't running on it.
        let release = async {
            fasync::OnSignals::new(&event, zx::Signals::USER_0).await.unwrap();
            event.signal(zx::Signals::NONE, zx::Signals::USER_1).unwrap();
        };
        let (signals, ()) = futures::join!(task, release);
        assert!(signals.unwrap().contains(zx::Signals::USER_1));
    }

    #[fuchsia::test]
    async fn inline_tasks_run_on_current_thread() {
        let blocking_executor = BlockingExecutor::new_inline();
        let current_thread = thread::current().id();
        let task_thread = blocking_executor.run(async { thread::current().id() }).await;
        assert_eq!(task_thread, current_thread);
    }
}
