// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_kernel::PerCpuStats;
use fuchsia_rcu::RcuReadScope;
use starnix_core::task::{CurrentTask, Kernel, TaskStateCode};
use starnix_core::vfs::FsNodeOps;
use starnix_core::vfs::pseudo::dynamic_file::{DynamicFile, DynamicFileBuf, DynamicFileSource};
use starnix_logging::log_error;
use starnix_sync::{LoadavgStateLock, LockDepMutex};
use starnix_uapi::errno;
use starnix_uapi::errors::Errno;

use std::sync::{Arc, Weak};

/// Time constants of the three load averages, as in Linux (1, 5 and 15 minutes).
const LOADAVG_PERIODS_SECS: [f64; 3] = [60.0, 300.0, 900.0];

/// Minimum time between two samples, as in Linux, which samples every 5 seconds (`LOAD_FREQ`).
///
/// Reads inside the interval return the previous averages without querying the CPU stats. Over a
/// shorter interval the latency of the query is a significant part of the elapsed time, and
/// because the busy fraction of each CPU is clamped to `[0, 1]` that jitter would only ever push
/// the load up.
const MIN_SAMPLE_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CpuSample {
    online: bool,
    /// Cumulative idle time of the CPU. Never negative.
    idle: zx::MonotonicDuration,
}

impl CpuSample {
    fn from_fidl(stats: &PerCpuStats) -> Self {
        Self {
            online: stats
                .flags
                .is_none_or(|flags| (flags & zx::sys::ZX_INFO_CPU_STATS_FLAG_ONLINE) != 0),
            idle: zx::MonotonicDuration::from_nanos(stats.idle_time.unwrap_or(0).max(0)),
        }
    }
}

#[derive(Debug)]
struct LoadavgSample {
    last_uptime: zx::MonotonicDuration,
    last_cpus: Vec<CpuSample>,
    averages: [f64; 3],
}

/// Returns the fraction of `elapsed_secs` during which a CPU that was idle for `idle` was busy.
///
/// The fraction is clamped per CPU: the idle times and the elapsed time are not read at the same
/// instant, so an idle CPU can report slightly more idle time than the elapsed time, and that
/// excess must not cancel the busy time of another CPU.
fn busy_fraction(idle: zx::MonotonicDuration, elapsed_secs: f64) -> f64 {
    if elapsed_secs <= 0.0 {
        return 0.0;
    }
    (1.0 - idle.into_seconds_f64() / elapsed_secs).clamp(0.0, 1.0)
}

/// Kernel-wide load-average state, updated lazily when `/proc/loadavg` is read, at most once
/// every `MIN_SAMPLE_INTERVAL`.
///
/// Linux samples the run queue every 5 seconds from a timer. Zircon monotonic timers pause during
/// system suspend, so lazy sampling avoids active-idle wakeups instead. A read that takes a sample
/// measures the average number of busy online CPUs since the previous sample from Zircon's per-CPU
/// idle times and folds it into exponentially weighted moving averages with continuous-time decay.
///
/// This is an approximation of Linux `proc(5)` load averages in two respects:
/// 1. It measures host-wide busy CPUs (bounded by online CPU count) rather than runnable plus
///    uninterruptible Linux tasks, so heavy overcommit does not push load above the CPU count.
/// 2. Because sampling occurs only on reads rather than every 5 seconds, a short burst across an
///    otherwise idle unread gap is averaged uniformly over the entire interval.
#[derive(Debug, Default)]
struct LoadavgState {
    sample: LockDepMutex<Option<LoadavgSample>, LoadavgStateLock>,
}

impl LoadavgState {
    /// Returns the current averages if the last sample was taken less than `MIN_SAMPLE_INTERVAL`
    /// before `uptime`, in which case the caller does not need to query the CPU stats.
    fn recent_averages(&self, uptime: zx::MonotonicDuration) -> Option<[f64; 3]> {
        let guard = self.sample.lock();
        let prev = guard.as_ref()?;
        (uptime - prev.last_uptime < MIN_SAMPLE_INTERVAL).then_some(prev.averages)
    }

    /// Folds the CPU stats returned by a query into the averages and returns them.
    ///
    /// `before_uptime` and `uptime` are the uptimes read right before the query was sent and right
    /// after it returned.
    fn update(
        &self,
        before_uptime: zx::MonotonicDuration,
        uptime: zx::MonotonicDuration,
        per_cpu_stats: &[PerCpuStats],
    ) -> [f64; 3] {
        let mut guard = self.sample.lock();
        // A transient empty reply must not seed or replace the baseline.
        if per_cpu_stats.is_empty() {
            return guard.as_ref().map_or([0.0; 3], |prev| prev.averages);
        }
        let Some(prev) = &mut *guard else {
            // First sample: start from the average since boot so that the values are meaningful
            // immediately instead of ramping up from zero.
            let last_cpus: Vec<CpuSample> =
                per_cpu_stats.iter().map(CpuSample::from_fidl).collect();
            let uptime_secs = uptime.into_seconds_f64();
            let load: f64 = last_cpus
                .iter()
                .filter(|cpu| cpu.online)
                .map(|cpu| busy_fraction(cpu.idle, uptime_secs))
                .sum();
            let averages = [load; 3];
            *guard = Some(LoadavgSample { last_uptime: uptime, last_cpus, averages });
            return averages;
        };

        // Ignore reads whose query started less than `MIN_SAMPLE_INTERVAL` after the previous
        // sample (or whose clock went backwards): another reader updated the baseline while this
        // query was in flight, so comparing its idle times against the new baseline would measure a
        // shorter or overlapping interval.
        if before_uptime - prev.last_uptime < MIN_SAMPLE_INTERVAL || uptime < before_uptime {
            return prev.averages;
        }
        // The reply is newer than the baseline (see above), so an idle time cannot be lower than
        // in the baseline because of an out-of-order reply. If the number of reported CPUs
        // changed, skip the interval and start again from a new baseline.
        if prev.last_cpus.len() != per_cpu_stats.len() {
            prev.last_uptime = uptime;
            prev.last_cpus.clear();
            prev.last_cpus.extend(per_cpu_stats.iter().map(CpuSample::from_fidl));
            return prev.averages;
        }

        let elapsed_secs = (uptime - prev.last_uptime).into_seconds_f64();
        let mut num_online_cpus = 0usize;
        let mut load = 0.0;
        let mut idle_went_backwards = false;
        for (prev_cpu, stats) in prev.last_cpus.iter_mut().zip(per_cpu_stats) {
            let cur_cpu = CpuSample::from_fidl(stats);
            // Only CPUs that were online at both ends of the interval are measured.
            if prev_cpu.online && cur_cpu.online {
                if cur_cpu.idle < prev_cpu.idle {
                    idle_went_backwards = true;
                } else if !idle_went_backwards {
                    num_online_cpus += 1;
                    load += busy_fraction(cur_cpu.idle - prev_cpu.idle, elapsed_secs);
                }
            }
            *prev_cpu = cur_cpu;
        }
        // Always advance the baseline even when an online CPU's idle time went backwards: keeping
        // the old baseline would leave every subsequent read failing the check until idle caught up.
        prev.last_uptime = uptime;
        if !idle_went_backwards && num_online_cpus > 0 {
            for (average, period) in prev.averages.iter_mut().zip(LOADAVG_PERIODS_SECS) {
                let decay = (-elapsed_secs / period).exp();
                *average = *average * decay + load * (1.0 - decay);
            }
        }
        prev.averages
    }
}

fn uptime() -> zx::MonotonicDuration {
    zx::MonotonicInstant::get() - zx::MonotonicInstant::ZERO
}

#[derive(Clone)]
pub struct LoadavgFile {
    kernel: Weak<Kernel>,
    state: Arc<LoadavgState>,
}

impl LoadavgFile {
    pub fn new_node(kernel: &Kernel) -> impl FsNodeOps {
        DynamicFile::new_node(Self {
            kernel: kernel.weak_self.clone(),
            state: kernel.expando.get::<LoadavgState>(),
        })
    }
}

impl DynamicFileSource for LoadavgFile {
    fn generate(
        &self,
        _current_task: &CurrentTask,
        sink: &mut DynamicFileBuf,
    ) -> Result<(), Errno> {
        let kernel = self.kernel.upgrade().ok_or_else(|| errno!(EIO))?;
        let (runnable_tasks, existing_tasks, last_pid) = {
            let pid_table = &kernel.pids;

            let scope = RcuReadScope::new();
            let mut running_tasks_count = 0;
            let mut runnable_tasks = 0;
            for pid in pid_table.running_task_ids(&scope) {
                running_tasks_count += 1;
                if let Ok(task) = pid.get_task() {
                    if task.state_code() == TaskStateCode::Running {
                        runnable_tasks += 1;
                    }
                }
            }

            let existing_tasks = pid_table.num_tasks().max(running_tasks_count);
            (runnable_tasks, existing_tasks, pid_table.last_pid())
        };

        let before_uptime = uptime();
        let [avg1, avg5, avg15] = match self.state.recent_averages(before_uptime) {
            Some(averages) => averages,
            None => {
                let cpu_stats =
                    kernel.stats.get().get_cpu_stats(zx::MonotonicInstant::INFINITE).map_err(
                        |e| {
                            log_error!("FIDL error getting cpu stats: {e}");
                            errno!(EIO)
                        },
                    )?;
                let per_cpu_stats = cpu_stats.per_cpu_stats.unwrap_or_default();
                self.state.update(before_uptime, uptime(), &per_cpu_stats)
            }
        };

        writeln!(
            sink,
            "{:.2} {:.2} {:.2} {}/{} {}",
            avg1, avg5, avg15, runnable_tasks, existing_tasks, last_pid
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::mm::PAGE_SIZE;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::buffers::VecOutputBuffer;
    use starnix_core::vfs::{FileSystemOptions, LookupContext, Namespace, OpenAccessCheck};
    use starnix_uapi::open_flags::OpenFlags;

    fn secs(s: i64) -> zx::MonotonicDuration {
        zx::MonotonicDuration::from_seconds(s)
    }

    fn cpu(online: bool, idle_secs: i64) -> PerCpuStats {
        PerCpuStats {
            flags: Some(if online { zx::sys::ZX_INFO_CPU_STATS_FLAG_ONLINE } else { 0 }),
            idle_time: Some(secs(idle_secs).into_nanos()),
            ..Default::default()
        }
    }

    fn online_cpus(idle_secs: &[i64]) -> Vec<PerCpuStats> {
        idle_secs.iter().map(|&s| cpu(true, s)).collect()
    }

    fn offline_cpu(idle_secs: i64) -> PerCpuStats {
        cpu(false, idle_secs)
    }

    /// Feeds `state` the reply of a query that was sent and returned at `uptime_secs`.
    fn sample(state: &LoadavgState, uptime_secs: i64, stats: &[PerCpuStats]) -> [f64; 3] {
        let uptime = secs(uptime_secs);
        state.update(uptime, uptime, stats)
    }

    /// Returns `averages` after one more interval of `elapsed_secs` at `load` busy CPUs.
    fn folded(averages: [f64; 3], load: f64, elapsed_secs: f64) -> [f64; 3] {
        let mut next = averages;
        for (average, period) in next.iter_mut().zip(LOADAVG_PERIODS_SECS) {
            let decay = (-elapsed_secs / period).exp();
            *average = *average * decay + load * (1.0 - decay);
        }
        next
    }

    fn assert_averages_eq(actual: [f64; 3], expected: [f64; 3]) {
        for (a, e) in actual.iter().zip(expected) {
            assert!((a - e).abs() < 1e-9, "{actual:?} != {expected:?}");
        }
    }

    #[::fuchsia::test]
    fn test_loadavg_state_handles_omitted_fields_and_zero_uptime() {
        let state = LoadavgState::default();
        // Omitted optional `flags` defaults to online and omitted `idle_time` defaults to zero;
        // `uptime == 0` uses the `elapsed_secs <= 0.0` guard instead of dividing by zero.
        assert_eq!(sample(&state, 0, &[PerCpuStats::default()]), [0.0, 0.0, 0.0]);
        let averages = sample(
            &state,
            60,
            &[PerCpuStats { idle_time: Some(secs(30).into_nanos()), ..Default::default() }],
        );
        assert_averages_eq(averages, folded([0.0; 3], 0.5, 60.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_first_sample_uses_average_since_boot() {
        let state = LoadavgState::default();
        // 4 CPUs for 100 s with 300 s idle in total: one CPU busy on average.
        let averages = sample(&state, 100, &online_cpus(&[75, 75, 75, 75]));
        assert_eq!(averages, [1.0, 1.0, 1.0]);
    }

    #[::fuchsia::test]
    fn test_loadavg_state_empty_cpu_stats_returns_zero() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &[]), [0.0, 0.0, 0.0]);
        // The empty reply did not become the baseline: the next reply is a first sample.
        assert_eq!(sample(&state, 200, &online_cpus(&[100, 100])), [1.0, 1.0, 1.0]);
    }

    #[::fuchsia::test]
    fn test_loadavg_state_empty_cpu_stats_keeps_baseline() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &online_cpus(&[100, 100])), [0.0, 0.0, 0.0]);
        let baseline = sample(&state, 160, &online_cpus(&[100, 160]));

        assert_eq!(sample(&state, 190, &[]), baseline);

        // The next sample measures the 60 s since t = 160 s (one CPU busy), not since t = 190 s.
        let averages = sample(&state, 220, &online_cpus(&[160, 160]));
        assert_averages_eq(averages, folded(baseline, 1.0, 60.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_treats_negative_idle_time_as_zero() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &[cpu(true, -10)]), [1.0, 1.0, 1.0]);

        // The baseline is 0 s of idle time, not -10 s: the CPU was idle for 50 of the next 60 s.
        let averages = sample(&state, 160, &[cpu(true, 50)]);
        assert_averages_eq(averages, folded([1.0; 3], 1.0 - 50.0 / 60.0, 60.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_ignores_offline_cpus() {
        let state = LoadavgState::default();
        // Two online CPUs fully idle for 100 s and two offline slots with 0 idle time should
        // report 0.0 load rather than counting the offline slots as busy.
        let mut stats = online_cpus(&[100, 100]);
        stats.push(offline_cpu(0));
        stats.push(offline_cpu(0));
        assert_eq!(sample(&state, 100, &stats), [0.0, 0.0, 0.0]);

        // Over the next 60 s, one online CPU is fully busy and offline slots remain at 0 idle.
        let mut next = online_cpus(&[100, 160]);
        next.push(offline_cpu(0));
        next.push(offline_cpu(0));
        let averages = sample(&state, 160, &next);
        assert_averages_eq(averages, folded([0.0; 3], 1.0, 60.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_only_counts_cpus_online_at_both_ends() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &online_cpus(&[100, 100])), [0.0, 0.0, 0.0]);

        // CPU 1 goes offline during the interval. It made no idle progress, but it is not counted
        // as busy; CPU 0 was idle.
        let averages = sample(&state, 160, &[cpu(true, 160), cpu(false, 100)]);
        assert_eq!(averages, [0.0, 0.0, 0.0]);

        // CPU 1 comes back online during the next interval and is still not counted: CPU 0 alone
        // was busy for the whole interval.
        let averages = sample(&state, 220, &[cpu(true, 160), cpu(true, 100)]);
        let after_online = folded([0.0; 3], 1.0, 60.0);
        assert_averages_eq(averages, after_online);

        // Once CPU 1 is online at both ends it is counted again: both CPUs busy.
        let averages = sample(&state, 280, &[cpu(true, 160), cpu(true, 100)]);
        assert_averages_eq(averages, folded(after_online, 2.0, 60.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_keeps_averages_without_common_online_cpu() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &[cpu(true, 0), cpu(false, 0)]), [1.0, 1.0, 1.0]);

        // No CPU is online at both ends of this interval: the averages neither move nor decay.
        assert_eq!(sample(&state, 160, &[cpu(false, 0), cpu(true, 0)]), [1.0, 1.0, 1.0]);

        // The baseline still advanced: the next interval covers 60 s with CPU 1 idle.
        let averages = sample(&state, 220, &[cpu(false, 0), cpu(true, 60)]);
        assert_averages_eq(averages, folded([1.0; 3], 0.0, 60.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_restarts_baseline_when_cpu_count_changes() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &online_cpus(&[100, 100])), [0.0, 0.0, 0.0]);
        let baseline = sample(&state, 160, &online_cpus(&[100, 160]));

        // A reply with a different number of CPUs is not compared with the previous one.
        assert_eq!(sample(&state, 220, &online_cpus(&[100, 220, 220])), baseline);

        // The next interval starts from that reply: one of three CPUs busy for 60 s.
        let averages = sample(&state, 280, &online_cpus(&[100, 280, 280]));
        assert_averages_eq(averages, folded(baseline, 1.0, 60.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_clamps_each_cpu_before_summing() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &online_cpus(&[100; 8])), [0.0, 0.0, 0.0]);

        // Over 10 s, seven idle CPUs report 12 s of idle time each because of sampling skew, and
        // the eighth is fully busy. The excess idle time must not cancel the busy CPU.
        let averages = sample(&state, 110, &online_cpus(&[112, 112, 112, 112, 112, 112, 112, 100]));
        assert_averages_eq(averages, folded([0.0; 3], 1.0, 10.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_converges_with_period() {
        let state = LoadavgState::default();
        // Idle since boot.
        assert_eq!(sample(&state, 100, &online_cpus(&[100, 100, 100, 100])), [0.0, 0.0, 0.0]);
        // Two CPUs fully busy for one minute.
        let averages = sample(&state, 160, &online_cpus(&[100, 100, 160, 160]));
        let expected = [60.0f64, 300.0, 900.0].map(|period| 2.0 * (1.0 - (-60.0 / period).exp()));
        assert_averages_eq(averages, expected);
        // The longer averages move more slowly.
        assert!(averages[0] > averages[1] && averages[1] > averages[2], "{averages:?}");
        // Back to idle for 15 minutes: everything decays towards zero, the 1 minute average
        // fastest.
        let averages = sample(&state, 160 + 900, &online_cpus(&[1000, 1000, 1060, 1060]));
        assert!(averages[0] < 0.01, "{averages:?}");
        assert!(averages[0] < averages[1] && averages[1] < averages[2], "{averages:?}");
        assert!(averages[2] < 0.1, "{averages:?}");
    }

    #[::fuchsia::test]
    fn test_loadavg_state_samples_at_most_once_per_interval() {
        let state = LoadavgState::default();
        assert_eq!(state.recent_averages(secs(100)), None);
        assert_eq!(sample(&state, 100, &online_cpus(&[100, 100, 100, 100])), [0.0, 0.0, 0.0]);
        let baseline = sample(&state, 160, &online_cpus(&[100, 100, 160, 160]));

        // Reads inside the interval are served from the previous sample.
        assert_eq!(state.recent_averages(secs(160)), Some(baseline));
        assert_eq!(state.recent_averages(secs(164)), Some(baseline));
        assert_eq!(state.recent_averages(secs(165)), None);

        // A reply that arrives inside the interval, or with an earlier uptime, is dropped.
        assert_eq!(sample(&state, 160, &online_cpus(&[100, 100, 160, 160])), baseline);
        assert_eq!(sample(&state, 164, &online_cpus(&[100, 100, 100, 100])), baseline);
        assert_eq!(sample(&state, 130, &online_cpus(&[100, 100, 130, 130])), baseline);

        // The next sample measures the 60 s since t = 160 s (all idle): the dropped replies did
        // not move the baseline.
        let after_idle = sample(&state, 220, &online_cpus(&[160, 160, 220, 220]));
        assert_averages_eq(after_idle, folded(baseline, 0.0, 60.0));

        // A reply exactly one interval after the previous sample is folded.
        let averages = sample(&state, 225, &online_cpus(&[165, 165, 225, 225]));
        assert_averages_eq(averages, folded(after_idle, 0.0, 5.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_ignores_query_that_overlaps_previous_sample() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &online_cpus(&[100, 100, 100, 100])), [0.0, 0.0, 0.0]);
        let baseline = sample(&state, 160, &online_cpus(&[100, 100, 160, 160]));

        // A query sent at t = 150 s, before the previous sample was taken, returns at t = 170 s
        // with idle times equal to the baseline. Without the overlap guard every CPU would look
        // busy over the 10 s since t = 160 s.
        assert_eq!(
            state.update(secs(150), secs(170), &online_cpus(&[100, 100, 160, 160])),
            baseline
        );
        // The same holds when its idle times happen to be newer than the baseline.
        assert_eq!(
            state.update(secs(160), secs(170), &online_cpus(&[110, 110, 170, 170])),
            baseline
        );
        // A query started inside `MIN_SAMPLE_INTERVAL` after t = 160 s is also ignored even if a
        // stall delays completion past `165 s`, and calls with `uptime < before_uptime` are ignored.
        assert_eq!(
            state.update(secs(161), secs(170), &online_cpus(&[101, 101, 161, 161])),
            baseline
        );
        assert_eq!(
            state.update(secs(175), secs(170), &online_cpus(&[105, 105, 170, 170])),
            baseline
        );

        // The baseline was not moved backwards or forwards.
        let averages = sample(&state, 220, &online_cpus(&[160, 160, 220, 220]));
        assert_averages_eq(averages, folded(baseline, 0.0, 60.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_restarts_baseline_when_idle_time_goes_backwards() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &online_cpus(&[100, 100, 100, 100])), [0.0, 0.0, 0.0]);
        let baseline = sample(&state, 160, &online_cpus(&[100, 100, 160, 160]));

        // The idle time of one online CPU is lower than in the baseline: the interval is not
        // measured.
        assert_eq!(sample(&state, 190, &online_cpus(&[130, 130, 190, 159])), baseline);

        // That reply became the baseline, so reads inside the minimum interval are served from it
        // again and the next interval is measured from it: 30 s with every CPU idle.
        assert_eq!(state.recent_averages(secs(194)), Some(baseline));
        let averages = sample(&state, 220, &online_cpus(&[160, 160, 220, 189]));
        assert_averages_eq(averages, folded(baseline, 0.0, 30.0));
    }

    #[::fuchsia::test]
    fn test_loadavg_state_measures_interval_when_offline_cpu_idle_time_goes_backwards() {
        let state = LoadavgState::default();
        assert_eq!(sample(&state, 100, &[cpu(true, 100), cpu(false, 50)]), [0.0, 0.0, 0.0]);

        // The idle time of the offline CPU went backwards; the online CPU was busy for 60 s.
        let averages = sample(&state, 160, &[cpu(true, 100), cpu(false, 0)]);
        assert_averages_eq(averages, folded([0.0; 3], 1.0, 60.0));
    }

    #[::fuchsia::test]
    async fn test_loadavg_file_format() {
        spawn_kernel_and_run(async move |current_task| {
            let proc_fs =
                crate::proc_fs(current_task, FileSystemOptions::default()).expect("create procfs");
            let ns = Namespace::new(proc_fs);
            let node = ns
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "loadavg".into())
                .expect("lookup loadavg");
            // Checks the format of one read and returns the number of runnable tasks.
            let read_runnable = || {
                let file = node
                    .open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY))
                    .expect("open loadavg");
                let mut buffer = VecOutputBuffer::new(*PAGE_SIZE as usize);
                let bytes_read = file.read(current_task, &mut buffer).expect("read loadavg");
                let content = std::str::from_utf8(&buffer.data()[..bytes_read]).expect("utf8");
                assert!(content.ends_with('\n'), "{content:?}");
                let fields: Vec<&str> = content.trim_end().split(' ').collect();
                assert_eq!(fields.len(), 5, "{content:?}");
                for average in &fields[0..3] {
                    let value: f64 = average.parse().expect("load average is a number");
                    assert!(value >= 0.0, "{content:?}");
                    assert_eq!(average.split_once('.').map(|(_, d)| d.len()), Some(2));
                }
                let (runnable, total) = fields[3].split_once('/').expect("runnable/total");
                let runnable: usize = runnable.parse().expect("runnable");
                let total: usize = total.parse().expect("total");
                assert!((1..=total).contains(&runnable), "{content:?}");
                assert!(total > 1, "{content:?}");
                let last_pid: i32 = fields[4].parse().expect("last pid");
                assert!(last_pid > 0, "{content:?}");
                runnable
            };
            // Kernel threads started with the kernel may still be on their way to their first
            // wait; once they are idle only the reading task is runnable.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut runnable = read_runnable();
            while runnable != 1 && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
                runnable = read_runnable();
            }
            assert_eq!(runnable, 1);
            // The reads above queried the CPU stats and took a sample.
            assert!(current_task.kernel().expando.get::<LoadavgState>().sample.lock().is_some());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_loadavg_shares_state_across_procfs_mounts() {
        spawn_kernel_and_run(async move |current_task| {
            // Seed a far-future baseline so live reads from both mounts are served from the shared
            // kernel-wide sample and leave it unchanged.
            *current_task.kernel().expando.get::<LoadavgState>().sample.lock() =
                Some(LoadavgSample {
                    last_uptime: zx::MonotonicDuration::INFINITE,
                    last_cpus: vec![],
                    averages: [3.25, 2.50, 1.75],
                });

            for _ in 0..2 {
                let proc_fs = crate::proc_fs(current_task, FileSystemOptions::default())
                    .expect("create procfs");
                let ns = Namespace::new(proc_fs);
                let node = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "loadavg".into())
                    .expect("lookup loadavg");
                let file = node
                    .open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY))
                    .expect("open loadavg");
                let mut buffer = VecOutputBuffer::new(*PAGE_SIZE as usize);
                let bytes_read = file.read(current_task, &mut buffer).expect("read loadavg");
                let content = std::str::from_utf8(&buffer.data()[..bytes_read]).expect("utf8");
                assert!(content.starts_with("3.25 2.50 1.75 "), "{content:?}");
            }
        })
        .await;
    }
}
