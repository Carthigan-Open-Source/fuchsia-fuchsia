// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A manual reproduction of a deadline executor thread spinning on the fuchsia-async run queue
//! while the fair thread it waits on is queued behind it (b/584763583).
//!
//! The arrangement mirrors fxfs on a heterogeneous device, narrowed to make the race likely:
//!   * one `SendExecutor` worker with a deadline profile, pinned to CPU 1;
//!   * two fair pool threads: one pinned to CPU 1 with the worker, the other on CPU 2.
//!
//! Each pool thread wakes executor tasks, which pushes onto the executor's run queue from a fair
//! thread. A wake from the CPU 2 thread makes the worker runnable, which preempts the CPU 1 pool
//! thread. If that lands in the middle of the pool thread's push, the worker's pop spins on
//! `yield_now` until the pool thread runs again, which it cannot do while the worker holds the
//! CPU.
//!
//! This is not a pass/fail test of the kernel. It prints each stall of the CPU 1 pool thread as
//! it happens, with its uptime, and the longest stall at the end.
//!
//! Run it with the kernel's fair starvation check enabled
//! (`kernel.lockup-detector.fair-starvation-threshold-ms`) together with relief
//! (`fair-starvation-relief-ms`) or the exception (`fair-starvation-exception=true`), which gives
//! the worker's backtrace. Something has to end each stall: with the check off, or with reports
//! only, the worker spins for good. The test then gives up after `GIVE_UP_AFTER` of continuous
//! stall and fails.
//!
//! During a stall the executor prints "Tasks might be stalled!" every 250 ms. That is expected
//! here. With the exception enabled, `fx test` also prints "fatal exception, thread N" and the
//! worker's backtrace for each report; the worker is resumed and the test carries on.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use fidl_fuchsia_kernel as fkernel;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol_sync;
use fuchsia_sync::{Condvar, Mutex};
use futures::channel::oneshot;
use zx::sys;

const BUSY_CPU: u64 = 1;
const OTHER_CPU: u64 = 2;
const TASKS: usize = 8;
const RUN_TIME: Duration = Duration::from_secs(20);
/// Stalls of the busy pool thread at least this long are printed as they happen.
const STALL_REPORT_THRESHOLD: Duration = Duration::from_millis(100);
/// A stall this long is taken to mean that nothing is going to end it.
const GIVE_UP_AFTER: Duration = Duration::from_secs(60);

/// Operations completed by the pool thread that shares a CPU with the worker.
static BUSY_POOL_OPS: AtomicU64 = AtomicU64::new(0);
/// Operations completed by the other pool thread.
static OTHER_POOL_OPS: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicBool = AtomicBool::new(false);

fn create_profile(resource: &zx::Resource, deadline: bool, cpu: u64) -> u32 {
    let mut info = sys::zx_profile_info_t::default();
    info.cpu_affinity_mask.mask[0] = 1 << cpu;
    if deadline {
        info.flags = sys::ZX_PROFILE_INFO_FLAG_DEADLINE | sys::ZX_PROFILE_INFO_FLAG_CPU_MASK;
        info.zx_profile_info_union.deadline_params = sys::zx_sched_deadline_params_t {
            capacity: 2_000_000,
            relative_deadline: 2_000_000,
            period: 2_000_000,
        };
    } else {
        info.flags = sys::ZX_PROFILE_INFO_FLAG_PRIORITY | sys::ZX_PROFILE_INFO_FLAG_CPU_MASK;
        info.zx_profile_info_union.priority_params.priority = sys::ZX_PRIORITY_DEFAULT;
    }
    let mut out = 0;
    // SAFETY: `info` and `out` are valid for the duration of the call.
    let status = unsafe { sys::zx_profile_create(resource.raw_handle(), 0, &info, &mut out) };
    assert_eq!(status, sys::ZX_OK);
    out
}

fn apply_profile_to_this_thread(profile: u32) {
    fuchsia_runtime::with_thread_self(|thread| {
        // SAFETY: Both handles are valid for the duration of the call.
        let status = unsafe { sys::zx_object_set_profile(thread.raw_handle(), profile, 0) };
        assert_eq!(status, sys::ZX_OK);
    });
}

struct FairPoolQueue {
    items: VecDeque<oneshot::Sender<()>>,
    closed: bool,
}

struct FairPoolState {
    queue: Mutex<FairPoolQueue>,
    cvar: Condvar,
}

/// Fixed 2-thread fair pool whose threads wake executor tasks from CPU 1 and CPU 2.
struct FairPool {
    state: Arc<FairPoolState>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl FairPool {
    fn new(busy_profile: u32, other_profile: u32) -> Self {
        let state = Arc::new(FairPoolState {
            queue: Mutex::new(FairPoolQueue { items: VecDeque::new(), closed: false }),
            cvar: Condvar::new(),
        });
        let spawn_thread = |profile: u32, is_busy: bool| {
            let state = Arc::clone(&state);
            let (ready_tx, ready_rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                apply_profile_to_this_thread(profile);
                ready_tx.send(()).unwrap();
                drop(ready_tx);
                loop {
                    let tx = {
                        let mut queue = state.queue.lock();
                        loop {
                            if let Some(item) = queue.items.pop_front() {
                                break item;
                            }
                            if queue.closed {
                                return;
                            }
                            state.cvar.wait(&mut queue);
                        }
                    };
                    if is_busy {
                        BUSY_POOL_OPS.fetch_add(1, Ordering::Relaxed);
                    } else {
                        // Leave the worker idle between wakes, so that the busy pool thread gets to
                        // run and each wake from this thread preempts it.
                        std::thread::sleep(Duration::from_micros(20));
                        OTHER_POOL_OPS.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = tx.send(());
                }
            });
            (handle, ready_rx)
        };
        let (busy_thread, busy_ready) = spawn_thread(busy_profile, true);
        let (other_thread, other_ready) = spawn_thread(other_profile, false);
        busy_ready.recv().expect("busy pool thread panicked during profile setup");
        other_ready.recv().expect("other pool thread panicked during profile setup");
        Self { state, threads: vec![busy_thread, other_thread] }
    }

    /// Submits a unit of work to one of the two fair pool threads and awaits its completion.
    async fn run(&self) {
        let (tx, rx) = oneshot::channel();
        self.state.queue.lock().items.push_back(tx);
        self.state.cvar.notify_one();
        rx.await.unwrap();
    }
}

impl Drop for FairPool {
    fn drop(&mut self) {
        self.state.queue.lock().closed = true;
        self.state.cvar.notify_all();
        for thread in self.threads.drain(..) {
            thread.join().unwrap();
        }
    }
}

#[test]
fn executor_run_queue_spin() {
    // The profiles' CPU masks are soft affinity. Without CPU 2 the mask for the other pool thread
    // is ignored, and that thread may share CPU 1 with the worker.
    assert!(
        zx::system_get_num_cpus() as u64 > OTHER_CPU,
        "this test needs CPUs {BUSY_CPU} and {OTHER_CPU}"
    );
    let resource = connect_to_protocol_sync::<fkernel::ProfileResourceMarker>()
        .expect("connect to ProfileResource")
        .get(zx::MonotonicInstant::INFINITE)
        .expect("get profile resource");
    let worker_profile = create_profile(&resource, true, BUSY_CPU);
    let busy_pool_profile = create_profile(&resource, false, BUSY_CPU);
    let other_pool_profile = create_profile(&resource, false, OTHER_CPU);

    // Watch the busy pool thread's progress from this thread, which is not pinned.
    let monitor = std::thread::spawn(|| {
        let mut longest_stall = Duration::ZERO;
        let mut last_ops = 0;
        let mut last_progress = Instant::now();
        // The kernel log is stamped with boot time, which is not monotonic time once the device
        // has been suspended.
        let uptime_ms = || zx::BootInstant::get().into_nanos() / 1_000_000;
        let mut last_progress_uptime_ms = uptime_ms();
        let mut next_ongoing_report = STALL_REPORT_THRESHOLD;
        while !STOP.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            let ops = BUSY_POOL_OPS.load(Ordering::Relaxed);
            if ops != last_ops {
                // Print stalls with their uptime, to line them up with the kernel's reports.
                let stall = last_progress.elapsed();
                if last_ops != 0 && stall >= STALL_REPORT_THRESHOLD {
                    println!(
                        "busy pool thread stalled from {} ms to {} ms uptime ({} ms)",
                        last_progress_uptime_ms,
                        uptime_ms(),
                        stall.as_millis()
                    );
                }
                last_ops = ops;
                last_progress = Instant::now();
                last_progress_uptime_ms = uptime_ms();
                next_ongoing_report = STALL_REPORT_THRESHOLD;
            } else if ops != 0 {
                let stall = last_progress.elapsed();
                longest_stall = longest_stall.max(stall);
                if stall >= next_ongoing_report {
                    println!(
                        "busy pool thread stalled since {} ms uptime ({} ms so far)",
                        last_progress_uptime_ms,
                        stall.as_millis()
                    );
                    next_ongoing_report += Duration::from_secs(1);
                }
                if stall >= GIVE_UP_AFTER {
                    // The executor never returns from here, so end the test from this thread.
                    println!(
                        "giving up: the busy pool thread has not run for {} s. The worker is \
                         spinning and nothing is ending the stall. Boot with \
                         kernel.lockup-detector.fair-starvation-threshold-ms and \
                         fair-starvation-relief-ms or fair-starvation-exception=true.",
                        stall.as_secs()
                    );
                    std::process::exit(1);
                }
            }
        }
        longest_stall
    });

    let pool = Arc::new(FairPool::new(busy_pool_profile, other_pool_profile));
    let mut executor = fasync::SendExecutorBuilder::new()
        .num_threads(1)
        .worker_init(move || apply_profile_to_this_thread(worker_profile))
        .build();
    let executor_pool = Arc::clone(&pool);
    executor.run(async move {
        let deadline = Instant::now() + RUN_TIME;
        let tasks: Vec<_> = (0..TASKS)
            .map(|_| {
                let pool = Arc::clone(&executor_pool);
                fasync::Task::spawn(async move {
                    while Instant::now() < deadline {
                        pool.run().await;
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await;
        }
    });

    STOP.store(true, Ordering::Relaxed);
    let longest_stall = monitor.join().unwrap();
    drop(pool);
    println!(
        "busy pool thread: {} operations, longest stall {} ms; other pool thread: {} operations",
        BUSY_POOL_OPS.load(Ordering::Relaxed),
        longest_stall.as_millis(),
        OTHER_POOL_OPS.load(Ordering::Relaxed),
    );
}
