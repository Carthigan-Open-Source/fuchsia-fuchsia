// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A manual reproduction of a deadline executor thread spinning on the fuchsia-async run queue
//! while the fair thread it waits on is queued behind it (b/584763583).
//!
//! The arrangement mirrors fxfs on a heterogeneous device, narrowed to make the race likely:
//!   * one `SendExecutor` worker with a deadline profile, pinned to CPU 1;
//!   * the two fair pool threads of `vfs::temp_clone::unblock`: one pinned to CPU 1 with the
//!     worker, the other on CPU 2.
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

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fidl_fuchsia_kernel as fkernel;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol_sync;
use zx::sys;

const BUSY_CPU: u64 = 1;
const OTHER_CPU: u64 = 2;
const TASKS: usize = 8;
const RUN_TIME: Duration = Duration::from_secs(20);
/// Stalls of the busy pool thread at least this long are printed as they happen.
const STALL_REPORT_THRESHOLD: Duration = Duration::from_millis(100);
/// A stall this long is taken to mean that nothing is going to end it.
const GIVE_UP_AFTER: Duration = Duration::from_secs(60);

static WORKER_PROFILE: AtomicU32 = AtomicU32::new(0);
static BUSY_POOL_PROFILE: AtomicU32 = AtomicU32::new(0);
static OTHER_POOL_PROFILE: AtomicU32 = AtomicU32::new(0);

/// How many pool threads have picked a profile so far.
static POOL_THREADS: AtomicU32 = AtomicU32::new(0);
/// Operations completed by the pool thread that shares a CPU with the worker.
static BUSY_POOL_OPS: AtomicU64 = AtomicU64::new(0);
/// Operations completed by the other pool thread.
static OTHER_POOL_OPS: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// 0: not a pool thread yet, 1: shares the worker's CPU, 2: the other pool thread.
    static POOL_ROLE: Cell<u32> = const { Cell::new(0) };
}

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

fn apply_profile_to_this_thread(profile: &AtomicU32) {
    fuchsia_runtime::with_thread_self(|thread| {
        // SAFETY: Both handles are valid for the duration of the call.
        let status = unsafe {
            sys::zx_object_set_profile(thread.raw_handle(), profile.load(Ordering::Relaxed), 0)
        };
        assert_eq!(status, sys::ZX_OK);
    });
}

/// Runs on a `vfs::temp_clone::unblock` pool thread.
fn pool_operation() {
    let role = POOL_ROLE.with(|role| {
        if role.get() == 0 {
            if POOL_THREADS.fetch_add(1, Ordering::Relaxed) == 0 {
                apply_profile_to_this_thread(&BUSY_POOL_PROFILE);
                role.set(1);
            } else {
                apply_profile_to_this_thread(&OTHER_POOL_PROFILE);
                role.set(2);
            }
        }
        role.get()
    });
    if role == 1 {
        BUSY_POOL_OPS.fetch_add(1, Ordering::Relaxed);
    } else {
        // Leave the worker idle between wakes, so that the busy pool thread gets to run and each
        // wake from this thread preempts it.
        std::thread::sleep(Duration::from_micros(20));
        OTHER_POOL_OPS.fetch_add(1, Ordering::Relaxed);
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
    WORKER_PROFILE.store(create_profile(&resource, true, BUSY_CPU), Ordering::Relaxed);
    BUSY_POOL_PROFILE.store(create_profile(&resource, false, BUSY_CPU), Ordering::Relaxed);
    OTHER_POOL_PROFILE.store(create_profile(&resource, false, OTHER_CPU), Ordering::Relaxed);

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

    let mut executor = fasync::SendExecutorBuilder::new()
        .num_threads(1)
        .worker_init(|| apply_profile_to_this_thread(&WORKER_PROFILE))
        .build();
    executor.run(async {
        let deadline = Instant::now() + RUN_TIME;
        let tasks: Vec<_> = (0..TASKS)
            .map(|_| {
                fasync::Task::spawn(async move {
                    while Instant::now() < deadline {
                        vfs::temp_clone::unblock(pool_operation).await;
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
    println!(
        "busy pool thread: {} operations, longest stall {} ms; other pool thread: {} operations",
        BUSY_POOL_OPS.load(Ordering::Relaxed),
        longest_stall.as_millis(),
        OTHER_POOL_OPS.load(Ordering::Relaxed),
    );
}
