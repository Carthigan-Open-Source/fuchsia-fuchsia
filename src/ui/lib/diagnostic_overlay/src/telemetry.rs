// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use debug_telemetry::{
    CachePolicy, ChargeSource, ChargeStatus, DiagnosticSnapshot, DiagnosticsCollector,
};
use fuchsia_async as fasync;
use futures::channel::mpsc::UnboundedSender;
use futures::future::LocalBoxFuture;
use futures::{FutureExt, StreamExt};
use std::cell::Cell;
use std::fmt::Write as _;
use std::rc::Rc;

use crate::OverlayEvent;
use crate::overlay::{DIAGNOSTIC_LINE_COUNT, HudLine};

/// Interval (1000ms / 1 Hz) between live telemetry refreshes while the diagnostic HUD is visible.
pub(crate) const TELEMETRY_REFRESH_INTERVAL_NS: i64 = 1_000_000_000;

/// Factory closure used in tests to inject a [`DebugTelemetryWorker`] backed by a fake collector.
#[cfg(test)]
pub(crate) type TelemetryWorkerFactory =
    Box<dyn FnMut(UnboundedSender<OverlayEvent>) -> DebugTelemetryWorker>;

/// Maximum number of per-core CPU percentages rendered on the `CPU Cores` row so the line stays
/// within [`crate::overlay::MAX_DIAGNOSTIC_LINE_CHARS`].
const MAX_DISPLAYED_CPU_CORES: usize = 8;

/// Internal seam allowing [`DebugTelemetryWorker`] to be unit-tested deterministically without
/// connecting to live component namespace FIDL protocols.
pub(crate) trait TelemetryCollector {
    fn prime_baseline(&mut self) -> LocalBoxFuture<'_, ()>;
    fn snapshot(&mut self, policy: CachePolicy) -> LocalBoxFuture<'_, &DiagnosticSnapshot>;
}

impl TelemetryCollector for DiagnosticsCollector {
    fn prime_baseline(&mut self) -> LocalBoxFuture<'_, ()> {
        Box::pin(DiagnosticsCollector::prime_baseline(self))
    }

    fn snapshot(&mut self, policy: CachePolicy) -> LocalBoxFuture<'_, &DiagnosticSnapshot> {
        Box::pin(DiagnosticsCollector::snapshot(self, policy))
    }
}

/// Commands processed asynchronously by [`DebugTelemetryWorker`] so diagnostic IPC never blocks
/// Flatland presentation or touch input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DebugTelemetryCommand {
    /// Captures baseline CPU, GPU, and Scenic counters on shortcut press 2.
    PrimeBaseline,
    /// Collects a fresh snapshot, formats HUD rows in-place, emits
    /// [`OverlayEvent::TelemetryUpdated`], and enables steady-state 1 Hz polling.
    Collect,
    /// Pauses steady-state 1 Hz refreshes without triggering an immediate collection.
    PausePolling,
}

/// Owns the local background task and [`DiagnosticsCollector`] for an active overlay session.
/// Dropping `DebugTelemetryWorker` when the overlay is dismissed cancels any in-flight query and
/// closes all telemetry FIDL channels.
pub(crate) struct DebugTelemetryWorker {
    sender: UnboundedSender<DebugTelemetryCommand>,
    latest_hud: Rc<Cell<(u64, [HudLine; DIAGNOSTIC_LINE_COUNT])>>,
    _task: fasync::Task<()>,
}

impl DebugTelemetryWorker {
    /// Spawns a local background worker on the current single-threaded `fuchsia_async::LocalExecutor`
    /// that owns [`DiagnosticsCollector`], formats `[HudLine; 8]` into a reusable single-threaded
    /// slot without cloning [`DiagnosticSnapshot`], and drives 1 Hz refreshes while polling is
    /// active.
    pub(crate) fn spawn(event_sender: UnboundedSender<OverlayEvent>) -> Self {
        Self::spawn_with_collector(event_sender, DiagnosticsCollector::from_namespace())
    }

    pub(crate) fn spawn_with_collector<C: TelemetryCollector + 'static>(
        event_sender: UnboundedSender<OverlayEvent>,
        mut collector: C,
    ) -> Self {
        let (sender, mut rx) = futures::channel::mpsc::unbounded::<DebugTelemetryCommand>();
        let latest_hud =
            Rc::new(Cell::new((0, format_diagnostic_lines(&DiagnosticSnapshot::default()))));
        let worker_hud = Rc::clone(&latest_hud);
        let task = fasync::Task::local(async move {
            let mut polling = false;
            loop {
                let first_cmd = if polling {
                    let mut timer = std::pin::pin!(
                        fasync::Timer::new(fasync::MonotonicInstant::after(
                            zx::MonotonicDuration::from_nanos(TELEMETRY_REFRESH_INTERVAL_NS),
                        ))
                        .fuse()
                    );
                    futures::select! {
                        maybe_cmd = rx.next() => match maybe_cmd {
                            Some(cmd) => cmd,
                            None => break,
                        },
                        () = timer => DebugTelemetryCommand::Collect,
                    }
                } else {
                    let Some(cmd) = rx.next().await else {
                        break;
                    };
                    cmd
                };

                let mut should_prime = false;
                let mut should_collect = false;
                let mut apply_cmd = |cmd: DebugTelemetryCommand, polling: &mut bool| match cmd {
                    DebugTelemetryCommand::PrimeBaseline => should_prime = true,
                    DebugTelemetryCommand::Collect => {
                        should_collect = true;
                        *polling = true;
                    }
                    DebugTelemetryCommand::PausePolling => *polling = false,
                };
                apply_cmd(first_cmd, &mut polling);
                while let Ok(next_cmd) = rx.try_recv() {
                    apply_cmd(next_cmd, &mut polling);
                }

                // Skip `prime_baseline()` when `should_collect` is true: `snapshot(ForceRefresh)`
                // initializes missing baselines itself, and calling `prime_baseline()` immediately
                // beforehand would reset CPU baselines, collapse the sample window to near zero,
                // and hit `ScenicCollector`'s 100ms cache window.
                if should_collect {
                    let snapshot = collector.snapshot(CachePolicy::ForceRefresh).await;
                    worker_hud.set((snapshot.generation, format_diagnostic_lines(snapshot)));
                    if event_sender.unbounded_send(OverlayEvent::TelemetryUpdated).is_err() {
                        break;
                    }
                } else if should_prime {
                    collector.prime_baseline().await;
                }
            }
        });
        Self { sender, latest_hud, _task: task }
    }

    /// Enqueues a [`DebugTelemetryCommand`] without blocking the UI loop.
    pub(crate) fn send(&mut self, command: DebugTelemetryCommand) {
        let _ = self.sender.unbounded_send(command);
    }

    /// Returns the most recently formatted `(generation, [HudLine; 8])` HUD rows.
    pub(crate) fn latest_hud(&self) -> (u64, [HudLine; DIAGNOSTIC_LINE_COUNT]) {
        self.latest_hud.get()
    }
}

fn write_opt_pct(line: &mut HudLine, value: Option<f32>, na: &str) {
    if let Some(p) = value.filter(|p| p.is_finite()) {
        let _ = write!(line, "{:4.1}%", p.clamp(0.0, 100.0));
    } else {
        let _ = line.write_str(na);
    }
}

fn write_compact_duration(line: &mut HudLine, secs: u64) {
    const SECS_PER_HOUR: u64 = 3600;
    const SECS_PER_DAY: u64 = 86_400;
    if secs >= SECS_PER_DAY {
        let days = secs / SECS_PER_DAY;
        let hours = (secs % SECS_PER_DAY) / SECS_PER_HOUR;
        let _ = write!(line, "{days}d{hours}h");
    } else if secs >= SECS_PER_HOUR {
        let hours = secs / SECS_PER_HOUR;
        let mins = (secs % SECS_PER_HOUR) / 60;
        let _ = write!(line, "{hours}h{mins}m");
    } else {
        let _ = write!(line, "{secs}s");
    }
}

/// Formats a [`DiagnosticSnapshot`] directly into 8 stack-allocated [`HudLine`] rows (`<= 56`
/// bytes each) with zero heap allocations.
pub(crate) fn format_diagnostic_lines(
    snapshot: &DiagnosticSnapshot,
) -> [HudLine; DIAGNOSTIC_LINE_COUNT] {
    let mut lines = [HudLine::new(); DIAGNOSTIC_LINE_COUNT];

    let _ = lines[0].write_str("CPU Load : ");
    write_opt_pct(&mut lines[0], snapshot.cpu.avg_load_pct, " N/A ");
    let _ = lines[0].write_str(" | GPU Load: ");
    write_opt_pct(&mut lines[0], snapshot.gpu.load_pct, "N/A");
    if let Some(mw) = snapshot.cpu.power_mw {
        let _ = write!(&mut lines[0], " | {mw} mW");
    }

    if snapshot.cpu.per_core_load_pct.is_empty() {
        let _ = lines[1].write_str("CPU Cores: [sampling...]");
    } else {
        let _ = lines[1].write_str("CPU Cores: [");
        for (idx, &core) in
            snapshot.cpu.per_core_load_pct.iter().take(MAX_DISPLAYED_CPU_CORES).enumerate()
        {
            if idx > 0 {
                let _ = lines[1].write_str(" ");
            }
            let _ = write!(&mut lines[1], "{:2}%", core.min(100));
        }
        let _ = lines[1].write_str("]");
    }

    match (snapshot.memory.used_mb, snapshot.memory.total_mb, snapshot.memory.free_mb) {
        (Some(used), Some(total), Some(free)) => {
            let pct = if total > 0 {
                ((used as f64 / total as f64) * 100.0).clamp(0.0, 999.0)
            } else {
                0.0
            };
            let _ =
                write!(&mut lines[2], "Memory   : {used}/{total} MB ({pct:.0}%) | Free: {free} MB");
        }
        _ => {
            let _ = lines[2].write_str("Memory   : N/A");
        }
    }

    match (snapshot.memory.zram_compressed_mb, snapshot.memory.zram_uncompressed_mb) {
        (Some(c), Some(u)) => {
            let _ = write!(&mut lines[3], "ZRAM: {c} MB (from {u} MB)");
        }
        _ => {
            let _ = lines[3].write_str("ZRAM: N/A");
        }
    }
    if let Some(v) = snapshot.memory.vmo_mb {
        let _ = write!(&mut lines[3], " | VMO: {v} MB");
    }

    let status = snapshot.power.charge_status.map_or("Unknown", ChargeStatus::as_str);
    let source = snapshot.power.charge_source.map_or("Unknown", ChargeSource::as_str);
    let _ = lines[4].write_str("Battery  : ");
    if let Some(p) = snapshot.power.battery_percent.filter(|p| p.is_finite()) {
        let _ = write!(&mut lines[4], "{:.0}%", p.clamp(0.0, 100.0));
    } else {
        let _ = lines[4].write_str("N/A");
    }
    let _ = write!(&mut lines[4], " ({status}/{source})");
    if let Some(t) = snapshot.power.battery_temp_c.filter(|t| t.is_finite()) {
        let _ = write!(&mut lines[4], " | {t:.1} C");
    }

    match (snapshot.power.power_mw, snapshot.power.current_ma, snapshot.power.voltage_mv) {
        (Some(mw), Some(ma), Some(mv)) => {
            let _ = write!(&mut lines[5], "Pwr Draw : {mw:+} mW | {ma:+}mA");
            if let Some(avg) = snapshot.power.avg_current_ma {
                let _ = write!(&mut lines[5], " (avg {avg:+}mA)");
            }
            let _ = write!(&mut lines[5], " @ {mv}mV");
        }
        _ => {
            let _ = lines[5].write_str("Pwr Draw : N/A (no fuel gauge telemetry)");
        }
    }

    let suspend_pct = if snapshot.power.suspend_residency_pct.is_finite() {
        snapshot.power.suspend_residency_pct.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let _ = lines[6].write_str("Uptime   : ");
    write_compact_duration(&mut lines[6], snapshot.power.mono_uptime_secs);
    let _ = lines[6].write_str(" act / ");
    write_compact_duration(&mut lines[6], snapshot.power.boot_uptime_secs);
    let _ = write!(&mut lines[6], " boot (Susp: {suspend_pct:.1}%)");

    match snapshot.scenic.frame_count {
        Some(c) => {
            let _ = write!(&mut lines[7], "Scenic   : Frame #{c}");
        }
        None => {
            let _ = lines[7].write_str("Scenic   : Frame N/A");
        }
    }
    match snapshot.scenic.fps {
        Some(f) => {
            let _ = write!(&mut lines[7], " | {f} fps (last 1s)");
        }
        None => {
            let _ = lines[7].write_str(" | N/A fps (last 1s)");
        }
    }

    lines
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::overlay::MAX_DIAGNOSTIC_LINE_CHARS;
    use futures::channel::mpsc::unbounded;
    use std::cell::RefCell;
    use std::task::Poll;

    #[derive(Default)]
    pub(crate) struct FakeCollectorState {
        pub(crate) spawn_calls: usize,
        pub(crate) prime_calls: usize,
        pub(crate) snapshot_calls: usize,
        pub(crate) active_workers: usize,
        pub(crate) drop_calls: usize,
        pub(crate) last_policy: Option<CachePolicy>,
    }

    pub(crate) struct FakeTelemetryCollector {
        state: Rc<RefCell<FakeCollectorState>>,
        snapshot: DiagnosticSnapshot,
    }

    impl Drop for FakeTelemetryCollector {
        fn drop(&mut self) {
            let mut st = self.state.borrow_mut();
            st.active_workers = st.active_workers.saturating_sub(1);
            st.drop_calls += 1;
        }
    }

    impl TelemetryCollector for FakeTelemetryCollector {
        fn prime_baseline(&mut self) -> LocalBoxFuture<'_, ()> {
            Box::pin(async move {
                self.state.borrow_mut().prime_calls += 1;
            })
        }

        fn snapshot(&mut self, policy: CachePolicy) -> LocalBoxFuture<'_, &DiagnosticSnapshot> {
            Box::pin(async move {
                {
                    let mut st = self.state.borrow_mut();
                    st.snapshot_calls += 1;
                    st.last_policy = Some(policy);
                }
                self.snapshot.generation += 1;
                self.snapshot.cpu.avg_load_pct = Some(10.0 * self.snapshot.generation as f32);
                &self.snapshot
            })
        }
    }

    pub(crate) fn make_fake_telemetry_factory(
        state: Rc<RefCell<FakeCollectorState>>,
    ) -> TelemetryWorkerFactory {
        Box::new(move |event_sender| {
            {
                let mut st = state.borrow_mut();
                st.spawn_calls += 1;
                st.active_workers += 1;
            }
            DebugTelemetryWorker::spawn_with_collector(
                event_sender,
                FakeTelemetryCollector {
                    state: Rc::clone(&state),
                    snapshot: DiagnosticSnapshot::default(),
                },
            )
        })
    }

    fn sample_snapshot() -> DiagnosticSnapshot {
        let mut snap = DiagnosticSnapshot::default();
        snap.generation = 1;
        snap.cpu.avg_load_pct = Some(32.4);
        snap.cpu.per_core_load_pct = vec![10, 20, 40, 60];
        snap.cpu.power_mw = Some(520);
        snap.gpu.load_pct = Some(18.5);
        snap.memory.used_mb = Some(2800);
        snap.memory.total_mb = Some(4096);
        snap.memory.free_mb = Some(1296);
        snap.memory.vmo_mb = Some(2100);
        snap.memory.zram_compressed_mb = Some(128);
        snap.memory.zram_uncompressed_mb = Some(384);
        snap.power.battery_percent = Some(78.0);
        snap.power.charge_status = Some(ChargeStatus::Discharging);
        snap.power.charge_source = Some(ChargeSource::None);
        snap.power.battery_temp_c = Some(29.5);
        snap.power.voltage_mv = Some(3850);
        snap.power.current_ma = Some(-420);
        snap.power.avg_current_ma = Some(-400);
        snap.power.power_mw = Some(-1617);
        snap.power.mono_uptime_secs = 600;
        snap.power.boot_uptime_secs = 1000;
        snap.power.suspend_residency_pct = 40.0;
        snap.scenic.frame_count = Some(3483);
        snap.scenic.fps = Some(60);
        snap
    }

    #[fuchsia::test]
    fn test_diagnostic_snapshot_format_lines() {
        let lines = format_diagnostic_lines(&sample_snapshot());
        assert_eq!(lines[0], "CPU Load : 32.4% | GPU Load: 18.5% | 520 mW");
        assert_eq!(lines[1], "CPU Cores: [10% 20% 40% 60%]");
        assert_eq!(lines[2], "Memory   : 2800/4096 MB (68%) | Free: 1296 MB");
        assert_eq!(lines[3], "ZRAM: 128 MB (from 384 MB) | VMO: 2100 MB");
        assert_eq!(lines[4], "Battery  : 78% (Discharging/None) | 29.5 C");
        assert_eq!(lines[5], "Pwr Draw : -1617 mW | -420mA (avg -400mA) @ 3850mV");
        assert_eq!(lines[6], "Uptime   : 600s act / 1000s boot (Susp: 40.0%)");
        assert_eq!(lines[7], "Scenic   : Frame #3483 | 60 fps (last 1s)");
        assert!(lines.iter().all(|line| line.as_str().len() <= MAX_DIAGNOSTIC_LINE_CHARS));

        let default_lines = format_diagnostic_lines(&DiagnosticSnapshot::default());
        assert_eq!(default_lines[0], "CPU Load :  N/A  | GPU Load: N/A");
        assert_eq!(default_lines[1], "CPU Cores: [sampling...]");
        assert_eq!(default_lines[2], "Memory   : N/A");
        assert_eq!(default_lines[3], "ZRAM: N/A");
        assert_eq!(default_lines[4], "Battery  : N/A (Unknown/Unknown)");
        assert_eq!(default_lines[5], "Pwr Draw : N/A (no fuel gauge telemetry)");
        assert_eq!(default_lines[6], "Uptime   : 0s act / 0s boot (Susp: 0.0%)");
        assert_eq!(default_lines[7], "Scenic   : Frame N/A | N/A fps (last 1s)");

        let mut extreme = DiagnosticSnapshot::default();
        extreme.cpu.avg_load_pct = Some(f32::NAN);
        extreme.cpu.per_core_load_pct = vec![255; 16];
        extreme.cpu.power_mw = Some(u32::MAX);
        extreme.gpu.load_pct = Some(f32::INFINITY);
        extreme.memory.used_mb = Some(u64::MAX);
        extreme.memory.total_mb = Some(u64::MAX);
        extreme.memory.free_mb = Some(u64::MAX);
        extreme.memory.vmo_mb = Some(u64::MAX);
        extreme.memory.zram_compressed_mb = Some(u64::MAX);
        extreme.memory.zram_uncompressed_mb = Some(u64::MAX);
        extreme.power.battery_percent = Some(f32::NEG_INFINITY);
        extreme.power.battery_temp_c = Some(f32::NAN);
        extreme.power.voltage_mv = Some(u32::MAX);
        extreme.power.current_ma = Some(i32::MIN);
        extreme.power.avg_current_ma = Some(i32::MIN);
        extreme.power.power_mw = Some(i32::MIN);
        extreme.power.mono_uptime_secs = u64::MAX;
        extreme.power.boot_uptime_secs = u64::MAX;
        extreme.power.suspend_residency_pct = f32::NAN;
        extreme.scenic.frame_count = Some(u64::MAX);
        extreme.scenic.fps = Some(u64::MAX);

        let extreme_lines = format_diagnostic_lines(&extreme);
        assert_eq!(extreme_lines[0], "CPU Load :  N/A  | GPU Load: N/A | 4294967295 mW");
        assert_eq!(extreme_lines[1], "CPU Cores: [100% 100% 100% 100% 100% 100% 100% 100%]");
        assert_eq!(extreme_lines[2], "Memory   : 18446744073709551615/18446744073709551615 MB ");
        assert_eq!(extreme_lines[3], "ZRAM: 18446744073709551615 MB (from 18446744073709551615");
        assert_eq!(extreme_lines[4], "Battery  : N/A (Unknown/Unknown)");
        assert_eq!(extreme_lines[5], "Pwr Draw : -2147483648 mW | -2147483648mA (avg -21474836");
        assert_eq!(extreme_lines[6], "Uptime   : 213503982334601d7h act / 213503982334601d7h b");
        assert_eq!(extreme_lines[7], "Scenic   : Frame #18446744073709551615 | 184467440737095");
        for line in &extreme_lines {
            assert!(
                line.as_str().len() <= MAX_DIAGNOSTIC_LINE_CHARS,
                "line exceeded 56 chars: {line}"
            );
            assert!(
                !line.as_str().contains("NaN") && !line.as_str().contains("inf"),
                "unsanitized float: {line}"
            );
        }

        // Finite out-of-range floats clamp to `[0.0, 100.0]`; `total_mb = Some(0)` formats `0%`;
        // `avg_current_ma = None` omits `(avg ...)` while keeping fuel-gauge fields; multi-week
        // uptime compacts to `XdYh` without truncating the suspend suffix.
        let mut edge = DiagnosticSnapshot::default();
        edge.cpu.avg_load_pct = Some(-5.0);
        edge.gpu.load_pct = Some(150.0);
        edge.memory.used_mb = Some(512);
        edge.memory.total_mb = Some(0);
        edge.memory.free_mb = Some(0);
        edge.power.battery_percent = Some(150.0);
        edge.power.power_mw = Some(-900);
        edge.power.current_ma = Some(-250);
        edge.power.voltage_mv = Some(3900);
        edge.power.avg_current_ma = None;
        edge.power.mono_uptime_secs = 10_000_000;
        edge.power.boot_uptime_secs = 10_000_000;
        edge.power.suspend_residency_pct = 150.0;
        let edge_lines = format_diagnostic_lines(&edge);
        assert_eq!(edge_lines[0], "CPU Load :  0.0% | GPU Load: 100.0%");
        assert_eq!(edge_lines[2], "Memory   : 512/0 MB (0%) | Free: 0 MB");
        assert_eq!(edge_lines[4], "Battery  : 100% (Unknown/Unknown)");
        assert_eq!(edge_lines[5], "Pwr Draw : -900 mW | -250mA @ 3900mV");
        assert_eq!(edge_lines[6], "Uptime   : 115d17h act / 115d17h boot (Susp: 100.0%)");
        assert!(edge_lines[6].as_str().len() <= MAX_DIAGNOSTIC_LINE_CHARS);

        // `used_mb > total_mb` clamps memory percentage to `999%`, negative `suspend_residency_pct`
        // clamps to `0.0%`, and hour-scale uptimes use `XhYm`.
        edge.memory.used_mb = Some(50_000);
        edge.memory.total_mb = Some(100);
        edge.power.battery_percent = Some(-5.0);
        edge.power.mono_uptime_secs = 7_500;
        edge.power.boot_uptime_secs = 14_700;
        edge.power.suspend_residency_pct = -5.0;
        let clamped_lines = format_diagnostic_lines(&edge);
        assert_eq!(clamped_lines[2], "Memory   : 50000/100 MB (999%) | Free: 0 MB");
        assert_eq!(clamped_lines[4], "Battery  : 0% (Unknown/Unknown)");
        assert_eq!(clamped_lines[6], "Uptime   : 2h5m act / 4h5m boot (Susp: 0.0%)");
    }

    #[fuchsia::test]
    fn test_debug_telemetry_worker_commands_polling_and_drop() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));
        let advance = |exec: &mut fasync::TestExecutor, dt_ns: i64| -> bool {
            let next = exec.now() + zx::MonotonicDuration::from_nanos(dt_ns);
            exec.set_fake_time(next);
            let woke = exec.wake_expired_timers();
            let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
            woke
        };

        let state = Rc::new(RefCell::new(FakeCollectorState::default()));
        let (event_tx, mut event_rx) = unbounded::<OverlayEvent>();
        let mut worker = (make_fake_telemetry_factory(Rc::clone(&state)))(event_tx);

        // 1. `PrimeBaseline` primes without emitting `TelemetryUpdated` or arming 1 Hz polling.
        worker.send(DebugTelemetryCommand::PrimeBaseline);
        let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
        assert_eq!(state.borrow().prime_calls, 1);
        assert_eq!(state.borrow().snapshot_calls, 0);
        assert!(matches!(exec.run_until_stalled(&mut event_rx.next()), Poll::Pending));
        assert_eq!(worker.latest_hud().0, 0);
        assert!(!advance(&mut exec, TELEMETRY_REFRESH_INTERVAL_NS * 2));
        assert_eq!(state.borrow().snapshot_calls, 0);

        // 2. Queuing `PrimeBaseline` + `Collect` coalesces into one `ForceRefresh` and arms 1 Hz
        // polling.
        worker.send(DebugTelemetryCommand::PrimeBaseline);
        worker.send(DebugTelemetryCommand::Collect);
        worker.send(DebugTelemetryCommand::Collect);
        let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
        assert_eq!(state.borrow().prime_calls, 1);
        assert_eq!(state.borrow().snapshot_calls, 1);
        assert_eq!(state.borrow().last_policy, Some(CachePolicy::ForceRefresh));
        assert_eq!(
            exec.run_until_stalled(&mut event_rx.next()),
            Poll::Ready(Some(OverlayEvent::TelemetryUpdated))
        );
        let (gen1, lines1) = worker.latest_hud();
        assert_eq!(gen1, 1);
        assert!(lines1[0].as_str().contains("10.0%"));

        // 3. Advancing fake time by 1s drives a steady-state 1 Hz refresh.
        assert!(advance(&mut exec, TELEMETRY_REFRESH_INTERVAL_NS));
        assert_eq!(state.borrow().snapshot_calls, 2);
        assert_eq!(
            exec.run_until_stalled(&mut event_rx.next()),
            Poll::Ready(Some(OverlayEvent::TelemetryUpdated))
        );
        assert_eq!(worker.latest_hud().0, 2);

        // 4. `PausePolling` stops 1 Hz ticks; `Collect` resumes them immediately.
        worker.send(DebugTelemetryCommand::PausePolling);
        let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
        let _ = advance(&mut exec, TELEMETRY_REFRESH_INTERVAL_NS * 2);
        assert_eq!(state.borrow().snapshot_calls, 2);
        assert!(matches!(exec.run_until_stalled(&mut event_rx.next()), Poll::Pending));

        worker.send(DebugTelemetryCommand::Collect);
        let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
        assert_eq!(state.borrow().snapshot_calls, 3);
        assert_eq!(
            exec.run_until_stalled(&mut event_rx.next()),
            Poll::Ready(Some(OverlayEvent::TelemetryUpdated))
        );
        assert!(advance(&mut exec, TELEMETRY_REFRESH_INTERVAL_NS));
        assert_eq!(state.borrow().snapshot_calls, 4);

        // 5. Dropping `DebugTelemetryWorker` cancels its background task and drops the collector.
        assert_eq!(state.borrow().drop_calls, 0);
        drop(worker);
        let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
        assert_eq!(state.borrow().drop_calls, 1);

        // 6. Dropping `event_rx` before `worker` causes the task to exit on `Collect` and drop the
        // collector when `event_sender.unbounded_send` fails.
        let (event_tx2, event_rx2) = unbounded::<OverlayEvent>();
        let mut worker2 = (make_fake_telemetry_factory(Rc::clone(&state)))(event_tx2);
        drop(event_rx2);
        worker2.send(DebugTelemetryCommand::Collect);
        let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
        assert_eq!(state.borrow().drop_calls, 2);
        assert_eq!(state.borrow().active_workers, 0);
        drop(worker2);
    }
}
