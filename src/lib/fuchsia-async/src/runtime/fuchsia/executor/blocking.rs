// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_sync::{Condvar, Mutex};
use std::collections::VecDeque;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_KEEP_ALIVE: Duration = Duration::from_secs(10);

pub type WorkerInit = Arc<dyn Fn() + Send + Sync + 'static>;
type BlockingTask = Box<dyn FnOnce() + Send + 'static>;

struct BlockingPoolState {
    queue: VecDeque<BlockingTask>,
    /// Number of threads currently parked inside `cvar.wait_for`.
    idle_threads: usize,
    /// Number of newly spawned threads that have not yet entered the work loop.
    spawning_threads: usize,
    /// Total live worker threads in this pool.
    live_threads: usize,
    /// Set when the owning executor is torn down so idle threads exit promptly.
    shutdown: bool,
}

struct BlockingPoolInner {
    state: Mutex<BlockingPoolState>,
    cvar: Condvar,
    worker_init: Option<WorkerInit>,
    keep_alive: Duration,
}

impl BlockingPoolInner {
    fn worker_loop(&self) {
        let mut state = self.state.lock();
        state.spawning_threads -= 1;
        loop {
            if let Some(task) = state.queue.pop_front() {
                drop(state);
                task();
                state = self.state.lock();
                continue;
            }
            if state.shutdown {
                state.live_threads -= 1;
                return;
            }
            let deadline = Instant::now() + self.keep_alive;
            loop {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    state.live_threads -= 1;
                    return;
                };
                state.idle_threads += 1;
                let result = self.cvar.wait_for(&mut state, remaining);
                state.idle_threads -= 1;
                if !state.queue.is_empty() || state.shutdown {
                    break;
                }
                if result.timed_out() {
                    state.live_threads -= 1;
                    return;
                }
            }
        }
    }
}

/// A dedicated thread pool for [`crate::unblock`] work attached to an executor.
///
/// Threads are spawned lazily on demand so executors that never call `unblock`
/// pay no thread overhead. Each worker invokes the executor's `worker_init`
/// callback (e.g. applying the executor's scheduler role profile) and exits
/// after remaining idle for `keep_alive` or when the executor shuts down.
pub struct BlockingPool {
    inner: Arc<BlockingPoolInner>,
}

impl BlockingPool {
    pub fn new(worker_init: Option<WorkerInit>) -> Self {
        Self::with_keep_alive(worker_init, DEFAULT_KEEP_ALIVE)
    }

    fn with_keep_alive(worker_init: Option<WorkerInit>, keep_alive: Duration) -> Self {
        Self {
            inner: Arc::new(BlockingPoolInner {
                state: Mutex::new(BlockingPoolState {
                    queue: VecDeque::new(),
                    idle_threads: 0,
                    spawning_threads: 0,
                    live_threads: 0,
                    shutdown: false,
                }),
                cvar: Condvar::new(),
                worker_init,
                keep_alive,
            }),
        }
    }

    pub fn worker_init(&self) -> Option<&WorkerInit> {
        self.inner.worker_init.as_ref()
    }

    pub fn spawn(&self, task: impl FnOnce() + Send + 'static) {
        let mut state = self.inner.state.lock();
        state.queue.push_back(Box::new(task));
        if state.idle_threads + state.spawning_threads >= state.queue.len() {
            let should_notify = state.idle_threads > 0;
            drop(state);
            if should_notify {
                self.inner.cvar.notify_one();
            }
        } else {
            state.spawning_threads += 1;
            state.live_threads += 1;
            drop(state);
            self.spawn_worker();
        }
    }

    fn spawn_worker(&self) {
        let inner = self.inner.clone();
        thread::Builder::new()
            .name("unblock_worker".to_string())
            .spawn(move || {
                if let Some(init) = inner.worker_init.as_ref() {
                    init();
                }
                inner.worker_loop();
            })
            .expect("must be able to spawn threads");
    }

    pub fn shutdown(&self) {
        let mut state = self.inner.state.lock();
        state.shutdown = true;
        drop(state);
        self.inner.cvar.notify_all();
    }
}

impl Drop for BlockingPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EHandle, LocalExecutorBuilder, SendExecutorBuilder, unblock};
    use futures::channel::oneshot;
    use std::collections::HashSet;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::ThreadId;

    fn wait_for_live_threads(pool: &BlockingPool, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let live = pool.inner.state.lock().live_threads;
            if live == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for live_threads == {expected}, got {live}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_idle_threads(pool: &BlockingPool, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let idle = pool.inner.state.lock().idle_threads;
            if idle == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for idle_threads == {expected}, got {idle}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn reuses_idle_thread_and_runs_worker_init_once() {
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_count_clone = init_count.clone();
        let pool = BlockingPool::with_keep_alive(
            Some(Arc::new(move || {
                init_count_clone.fetch_add(1, Ordering::SeqCst);
            })),
            Duration::from_secs(60),
        );

        let run_and_get_tid = || -> ThreadId {
            let (tx, rx) = oneshot::channel();
            pool.spawn(move || {
                let _ = tx.send(thread::current().id());
            });
            let tid = futures::executor::block_on(rx).unwrap();
            wait_for_idle_threads(&pool, 1);
            tid
        };

        let tid1 = run_and_get_tid();
        let tid2 = run_and_get_tid();
        let tid3 = run_and_get_tid();

        assert_eq!(tid1, tid2);
        assert_eq!(tid2, tid3);
        assert_eq!(init_count.load(Ordering::SeqCst), 1);
        assert_eq!(pool.inner.state.lock().live_threads, 1);

        pool.shutdown();
        wait_for_live_threads(&pool, 0);
    }

    #[test]
    fn spawns_concurrent_threads_without_deadlock() {
        const CONCURRENCY: usize = 4;
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_count_clone = init_count.clone();
        let pool = BlockingPool::with_keep_alive(
            Some(Arc::new(move || {
                init_count_clone.fetch_add(1, Ordering::SeqCst);
            })),
            Duration::from_secs(60),
        );

        let barrier = Arc::new(Barrier::new(CONCURRENCY));
        let mut receivers = Vec::new();
        for _ in 0..CONCURRENCY {
            let barrier = barrier.clone();
            let (tx, rx) = oneshot::channel();
            pool.spawn(move || {
                barrier.wait();
                let _ = tx.send(thread::current().id());
            });
            receivers.push(rx);
        }

        let mut tids = HashSet::new();
        for rx in receivers {
            tids.insert(futures::executor::block_on(rx).unwrap());
        }
        assert_eq!(tids.len(), CONCURRENCY);
        assert_eq!(init_count.load(Ordering::SeqCst), CONCURRENCY);

        pool.shutdown();
        wait_for_live_threads(&pool, 0);
    }

    #[test]
    fn idle_threads_exit_after_keep_alive() {
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_count_clone = init_count.clone();
        let pool = BlockingPool::with_keep_alive(
            Some(Arc::new(move || {
                init_count_clone.fetch_add(1, Ordering::SeqCst);
            })),
            Duration::from_millis(50),
        );

        let (tx, rx) = oneshot::channel();
        pool.spawn(move || {
            let _ = tx.send(());
        });
        futures::executor::block_on(rx).unwrap();
        assert_eq!(init_count.load(Ordering::SeqCst), 1);

        wait_for_live_threads(&pool, 0);

        // Pool remains usable and spawns a fresh thread after reaping.
        let (tx, rx) = oneshot::channel();
        pool.spawn(move || {
            let _ = tx.send(());
        });
        futures::executor::block_on(rx).unwrap();
        assert_eq!(init_count.load(Ordering::SeqCst), 2);

        pool.shutdown();
        wait_for_live_threads(&pool, 0);
    }

    #[test]
    fn shutdown_allows_in_flight_task_to_finish() {
        let pool = BlockingPool::with_keep_alive(None, Duration::from_secs(60));
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let started_clone = started.clone();
        let release_clone = release.clone();

        let (tx, rx) = oneshot::channel();
        pool.spawn(move || {
            started_clone.wait();
            release_clone.wait();
            let _ = tx.send(42);
        });

        started.wait();
        pool.shutdown();
        release.wait();

        assert_eq!(futures::executor::block_on(rx).unwrap(), 42);
        wait_for_live_threads(&pool, 0);
    }

    #[test]
    fn send_executor_unblock_runs_worker_init_and_reuses_thread() {
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_count_clone = init_count.clone();

        let mut exec = SendExecutorBuilder::new()
            .num_threads(2)
            .worker_init(move || {
                init_count_clone.fetch_add(1, Ordering::SeqCst);
            })
            .build();

        exec.run(async {
            let tid1 = unblock(|| {
                assert_eq!(thread::current().name(), Some("unblock_worker"));
                thread::current().id()
            })
            .await;
            wait_for_idle_threads(EHandle::local().inner().blocking_pool(), 1);
            let tid2 = unblock(|| thread::current().id()).await;
            assert_eq!(tid1, tid2);
        });

        // 2 async executor workers + 1 reused unblock worker.
        assert_eq!(init_count.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn local_executor_unblock_runs_worker_init_and_reuses_thread() {
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_count_clone = init_count.clone();

        let mut exec = LocalExecutorBuilder::new()
            .worker_init(move || {
                init_count_clone.fetch_add(1, Ordering::SeqCst);
            })
            .build();

        exec.run_singlethreaded(async {
            let tid1 = unblock(|| thread::current().id()).await;
            wait_for_idle_threads(EHandle::local().inner().blocking_pool(), 1);
            let tid2 = unblock(|| thread::current().id()).await;
            assert_eq!(tid1, tid2);
        });

        assert_eq!(init_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unblock_works_outside_executor() {
        let value = futures::executor::block_on(unblock(|| 123));
        assert_eq!(value, 123);
    }
}
