// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_sync::Mutex;
use futures::channel::oneshot;
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;

/// A closure that an [`InspectOffloadWorker`] runs on its thread.
pub(crate) type OffloadJob = Box<dyn FnOnce() + Send>;

/// Runs Inspect filtering and serialization off the executor, on one thread.
///
/// `ArchiveAccessorServer` owns one worker and gives a clone of it to every Inspect reader that it
/// serves. Clones share a queue and the thread that drains it, so the jobs of all those readers
/// run one at a time, in the order in which they were queued. The thread is started when the first
/// job is queued and exits when the last clone is dropped.
#[derive(Clone, Default)]
pub(crate) struct InspectOffloadWorker {
    /// Where jobs are queued. Set, and its thread started, when the first job is queued.
    queue: Arc<OnceLock<mpsc::Sender<OffloadJob>>>,
}

impl InspectOffloadWorker {
    /// Runs `f` as a job and returns its result.
    ///
    /// Dropping the returned future cancels a job that has not started yet. The canceled job
    /// never runs `f`. Instead, `f` and everything it captured are freed right away, on the
    /// thread that dropped the future. The job itself stays in the queue as an empty entry until
    /// the worker's thread reaches it. A job that has started `f` finishes it.
    async fn run<T, F>(&self, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        // The future owns the slot with `f`, and the job has a weak reference to it, from which
        // it takes `f` when it starts. Dropping the future therefore drops `f`, and what `f`
        // captured, while the job is still queued.
        let slot = Arc::new(Mutex::new(Some(f)));
        let job_slot = Arc::downgrade(&slot);
        let job: OffloadJob = Box::new(move || {
            let f = job_slot.upgrade().and_then(|slot| slot.lock().take());
            if let Some(f) = f {
                let _ = sender.send(f());
            }
        });
        let queue = self.queue.get_or_init(start_thread);
        queue.send(job).expect("the thread takes jobs for as long as a worker exists");
        receiver.await.expect("a job sends its result unless its caller is gone")
    }
}

/// Starts the thread that runs queued jobs in order, and returns the sending end of its queue.
/// The thread exits when every clone of that sender has been dropped.
fn start_thread() -> mpsc::Sender<OffloadJob> {
    let (sender, receiver) = mpsc::channel::<OffloadJob>();
    thread::Builder::new()
        .name("inspect_offload".to_string())
        .spawn(move || {
            for job in receiver {
                job();
            }
        })
        .expect("must be able to spawn threads");
    sender
}

/// Runs `f` as a job of `worker`, or inline when `worker` is `None`.
pub(crate) async fn run_maybe_offloaded<T, F>(worker: Option<InspectOffloadWorker>, f: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match worker {
        Some(worker) => worker.run(f).await,
        None => f(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use fuchsia_async as fasync;
    use futures::future::join_all;
    use std::pin::pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Poll;

    impl InspectOffloadWorker {
        /// Returns a worker without a thread. Its jobs go to the returned receiver, so that a test
        /// runs them itself.
        pub(crate) fn manual() -> (Self, mpsc::Receiver<OffloadJob>) {
            let (sender, receiver) = mpsc::channel();
            (Self { queue: Arc::new(OnceLock::from(sender)) }, receiver)
        }
    }

    /// Runs `fut` to completion on `executor`. Whenever the executor stalls, runs the next job
    /// queued on a manual worker. Returns the output of `fut` and the number of jobs run.
    pub(crate) fn run_with_jobs<F>(
        executor: &mut fasync::TestExecutor,
        jobs: &mpsc::Receiver<OffloadJob>,
        fut: &mut F,
    ) -> (F::Output, usize)
    where
        F: Future + Unpin,
    {
        let mut jobs_run = 0;
        loop {
            if let Poll::Ready(output) = executor.run_until_stalled(fut) {
                return (output, jobs_run);
            }
            let job = jobs.try_recv().expect("stalled with no job queued on the worker");
            job();
            jobs_run += 1;
        }
    }

    #[fuchsia::test]
    fn manual_worker_queues_jobs_in_call_order() {
        let mut executor = fasync::TestExecutor::new();
        let (worker, jobs) = InspectOffloadWorker::manual();
        let mut first = pin!(run_maybe_offloaded(Some(worker.clone()), || 1));
        let mut second = pin!(run_maybe_offloaded(Some(worker), || 2));

        // Each caller queues its job when it is first polled, and then waits for the result.
        assert!(executor.run_until_stalled(&mut first).is_pending());
        assert!(executor.run_until_stalled(&mut second).is_pending());
        let first_job = jobs.try_recv().expect("first job queued");
        let second_job = jobs.try_recv().expect("second job queued");
        assert!(jobs.try_recv().is_err());

        first_job();
        assert_eq!(executor.run_until_stalled(&mut first), Poll::Ready(1));
        assert!(executor.run_until_stalled(&mut second).is_pending());
        second_job();
        assert_eq!(executor.run_until_stalled(&mut second), Poll::Ready(2));
    }

    #[fuchsia::test]
    fn closure_is_dropped_and_does_not_run_when_caller_is_dropped() {
        let mut executor = fasync::TestExecutor::new();
        let (worker, jobs) = InspectOffloadWorker::manual();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_job = Arc::clone(&ran);
        let mut caller = Box::pin(run_maybe_offloaded(Some(worker), move || {
            ran_in_job.store(true, Ordering::Relaxed);
        }));
        assert!(executor.run_until_stalled(&mut caller).is_pending());
        let job = jobs.try_recv().expect("job queued");

        // When the caller is dropped it takes `f` with it, and with `f` the clone of `ran` that
        // `f` captured. The job, which has not started, is left with nothing to run.
        drop(caller);
        assert_eq!(Arc::strong_count(&ran), 1);
        job();
        assert!(!ran.load(Ordering::Relaxed));
    }

    #[fuchsia::test]
    async fn default_worker_runs_jobs_in_order_on_one_other_thread() {
        let worker = InspectOffloadWorker::default();
        assert!(worker.queue.get().is_none(), "the thread is started with the first job");

        let (ran_sender, ran) = mpsc::channel();
        let callers = (0..8).map(|index| {
            let ran_sender = ran_sender.clone();
            run_maybe_offloaded(Some(worker.clone()), move || {
                ran_sender.send(index).expect("the test keeps the receiver");
                thread::current().id()
            })
        });
        let job_threads = join_all(callers).await;

        assert_ne!(job_threads[0], thread::current().id());
        assert!(job_threads.iter().all(|id| *id == job_threads[0]));
        assert_eq!(ran.try_iter().collect::<Vec<_>>(), (0..8).collect::<Vec<_>>());
    }
}
