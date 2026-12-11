// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `fuchsia.hardware.power.stats/Device` server reporting software UniPro Hibern8 residency.

use fidl_fuchsia_hardware_power_stats as fpowerstats;
use fuchsia_sync::Mutex;
use futures::TryStreamExt;
use log::warn;
use std::fmt;
use std::sync::Arc;

/// Power entity name reported on `fuchsia.hardware.power.stats/Device`.
pub const ENTITY_NAME: &str = "ufs";

/// Power state ID for UniPro Hibern8 within [`ENTITY_NAME`].
pub const HIBERNATE_STATE_ID: i32 = 0;

/// Power state name for UniPro Hibern8 within [`ENTITY_NAME`].
pub const HIBERNATE_STATE_NAME: &str = "HIBERN8";

/// Point-in-time copy of [`HibernateStats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HibernateSnapshot {
    /// Cumulative duration in software Hibern8, including the period in progress, if any.
    pub total_time: zx::BootDuration,
    /// Number of software Hibern8 entries, including the period in progress, if any.
    pub entry_count: u64,
    /// Boot timestamp of the most recent `DME_HIBERNATE_ENTER`, or `ZERO` before the first entry.
    pub last_enter_time: zx::BootInstant,
}

#[derive(Debug)]
struct HibernateStatsInner {
    in_hibernate: bool,
    completed_time: zx::BootDuration,
    entry_count: u64,
    last_enter_time: zx::BootInstant,
}

/// Accounts software UniPro Hibern8 residency on the boot timeline.
///
/// Follows `fuchsia.hardware.power.stats` semantics: `entry_count` increments on entry and
/// `total_time` includes any period in progress up to the snapshot time. Only explicit
/// `DME_HIBERNATE_ENTER` and `DME_HIBERNATE_EXIT` transitions (and controller resets that end an
/// active Hibern8 period) are counted; autonomous Auto-Hibernate (`AHIT`) is excluded because
/// UFSHCI exposes no hardware residency counter and enabling `UHES`/`UHXS` interrupts would wake
/// the CPU on every idle period.
///
/// Timestamps use the boot timeline so a Hibern8 period spanning system suspend preserves its
/// suspended duration. The clock is read under the stats mutex so entries, exits, and snapshots
/// stay temporally ordered and `total_time` never moves backwards.
pub struct HibernateStats {
    clock: Box<dyn Fn() -> zx::BootInstant + Send + Sync>,
    /// Leaf sync lock over software Hibern8 residency counters; never held while acquiring
    /// `UfsController::state` or any async lock.
    inner: Mutex<HibernateStatsInner>,
}

impl fmt::Debug for HibernateStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HibernateStats").field("inner", &self.inner).finish_non_exhaustive()
    }
}

impl Default for HibernateStats {
    fn default() -> Self {
        Self::new()
    }
}

impl HibernateStats {
    /// Creates zeroed [`HibernateStats`] using `zx::BootInstant::get`.
    pub fn new() -> Self {
        Self::with_clock(zx::BootInstant::get)
    }

    /// Creates zeroed [`HibernateStats`] using an injectable boot-timeline `clock`.
    ///
    /// `clock` is called while holding [`Self::inner`], so it must not call back into `self`.
    pub fn with_clock(clock: impl Fn() -> zx::BootInstant + Send + Sync + 'static) -> Self {
        Self {
            clock: Box::new(clock),
            inner: Mutex::new(HibernateStatsInner {
                in_hibernate: false,
                completed_time: zx::BootDuration::ZERO,
                entry_count: 0,
                last_enter_time: zx::BootInstant::ZERO,
            }),
        }
    }

    /// Starts a software Hibern8 period if not already in Hibern8.
    ///
    /// Repeated calls while already in Hibern8 are ignored so the period in progress is neither
    /// counted twice nor restarted.
    pub fn record_enter(&self) {
        let mut inner = self.inner.lock();
        if inner.in_hibernate {
            return;
        }
        inner.last_enter_time = (self.clock)();
        inner.entry_count = inner.entry_count.saturating_add(1);
        inner.in_hibernate = true;
    }

    /// Ends an open software Hibern8 period, accumulating its elapsed time.
    ///
    /// No-op when no period is open so controller power-off, disable, and reset paths can
    /// unconditionally close any active Hibern8 period without double-counting.
    pub fn record_exit(&self) {
        let mut inner = self.inner.lock();
        if !inner.in_hibernate {
            return;
        }
        let now = (self.clock)();
        if now > inner.last_enter_time {
            let elapsed = now - inner.last_enter_time;
            inner.completed_time += elapsed;
        }
        inner.in_hibernate = false;
    }

    /// Returns a snapshot of accumulated Hibern8 residency, including any period in progress.
    pub fn snapshot(&self) -> HibernateSnapshot {
        let inner = self.inner.lock();
        let mut total_time = inner.completed_time;
        if inner.in_hibernate {
            let now = (self.clock)();
            if now > inner.last_enter_time {
                total_time += now - inner.last_enter_time;
            }
        }
        HibernateSnapshot {
            total_time,
            entry_count: inner.entry_count,
            last_enter_time: inner.last_enter_time,
        }
    }

    #[cfg(test)]
    pub fn set_entry_count_for_test(&self, count: u64) {
        self.inner.lock().entry_count = count;
    }
}

/// Serves `fuchsia.hardware.power.stats/Device` backed by [`HibernateStats`].
#[derive(Clone, Debug)]
pub struct UfsPowerStatsServer {
    stats: Arc<HibernateStats>,
}

impl UfsPowerStatsServer {
    /// Wraps `stats` in a FIDL server.
    pub fn new(stats: Arc<HibernateStats>) -> Self {
        Self { stats }
    }

    /// Serves requests from `stream` until the client closes the channel or an error occurs.
    pub async fn serve(&self, mut stream: fpowerstats::DeviceRequestStream) {
        while let Ok(Some(request)) = stream.try_next().await {
            match request {
                fpowerstats::DeviceRequest::GetStats { responder } => {
                    let snap = self.stats.snapshot();
                    let total_time_ms = u64::try_from(snap.total_time.into_millis()).unwrap_or(0);
                    let entry_count = u32::try_from(snap.entry_count).unwrap_or(u32::MAX);
                    let last_entry_timestamp_ms =
                        u64::try_from((snap.last_enter_time - zx::BootInstant::ZERO).into_millis())
                            .unwrap_or(0);
                    let reports = [fpowerstats::Stats {
                        entity: ENTITY_NAME.to_string(),
                        state_residency_data: vec![fpowerstats::StateResidency {
                            id: HIBERNATE_STATE_ID,
                            name: HIBERNATE_STATE_NAME.to_string(),
                            total_time_ms,
                            entry_count,
                            last_entry_timestamp_ms,
                        }],
                    }];
                    if let Err(err) = responder.send(&reports) {
                        warn!(err:%; "Failed to send UFS power stats response");
                        break;
                    }
                }
                fpowerstats::DeviceRequest::GetEntities { responder } => {
                    let entities = [fpowerstats::Entity {
                        name: ENTITY_NAME.to_string(),
                        states: vec![fpowerstats::State {
                            id: HIBERNATE_STATE_ID,
                            name: HIBERNATE_STATE_NAME.to_string(),
                        }],
                    }];
                    if let Err(err) = responder.send(&entities) {
                        warn!(err:%; "Failed to send UFS power entities response");
                        break;
                    }
                }
                fpowerstats::DeviceRequest::_UnknownMethod { ordinal, .. } => {
                    warn!(ordinal; "Unknown fuchsia.hardware.power.stats/Device ordinal");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_proxy_and_stream;
    use fuchsia_async as fasync;
    use std::sync::atomic::{AtomicI64, Ordering};

    struct FakeClock {
        now_ns: Arc<AtomicI64>,
    }

    impl FakeClock {
        fn new(initial_ms: i64) -> Self {
            Self { now_ns: Arc::new(AtomicI64::new(initial_ms * 1_000_000)) }
        }

        fn reader(&self) -> impl Fn() -> zx::BootInstant + Send + Sync + 'static {
            let now_ns = Arc::clone(&self.now_ns);
            move || zx::BootInstant::from_nanos(now_ns.load(Ordering::SeqCst))
        }

        fn advance_ms(&self, delta_ms: i64) {
            self.now_ns.fetch_add(delta_ms * 1_000_000, Ordering::SeqCst);
        }

        fn set_ms(&self, ms: i64) {
            self.now_ns.store(ms * 1_000_000, Ordering::SeqCst);
        }
    }

    fn boot_ms(ms: i64) -> zx::BootInstant {
        zx::BootInstant::from_nanos(ms * 1_000_000)
    }

    #[fuchsia::test]
    fn test_hibernate_stats_initially_empty() {
        let clock = FakeClock::new(100_000);
        let stats = HibernateStats::with_clock(clock.reader());
        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::ZERO,
                entry_count: 0,
                last_enter_time: zx::BootInstant::ZERO,
            }
        );
    }

    #[fuchsia::test]
    fn test_hibernate_stats_period_in_progress_is_counted_and_timed() {
        let clock = FakeClock::new(100_000);
        let stats = HibernateStats::with_clock(clock.reader());

        stats.record_enter();
        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::ZERO,
                entry_count: 1,
                last_enter_time: boot_ms(100_000),
            }
        );

        clock.advance_ms(5);
        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::from_millis(5),
                entry_count: 1,
                last_enter_time: boot_ms(100_000),
            }
        );

        // Exiting completes the period; advancing time afterwards leaves total_time frozen.
        stats.record_exit();
        clock.advance_ms(5);
        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::from_millis(5),
                entry_count: 1,
                last_enter_time: boot_ms(100_000),
            }
        );
    }

    #[fuchsia::test]
    fn test_hibernate_stats_periods_accumulate() {
        let clock = FakeClock::new(1_000);
        let stats = HibernateStats::with_clock(clock.reader());

        stats.record_enter();
        clock.advance_ms(3);
        stats.record_exit();
        clock.advance_ms(7);
        stats.record_enter();
        clock.advance_ms(7);
        stats.record_exit();

        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::from_millis(10),
                entry_count: 2,
                last_enter_time: boot_ms(1_010),
            }
        );
    }

    #[fuchsia::test]
    fn test_hibernate_stats_unpaired_exit_is_ignored() {
        let clock = FakeClock::new(50);
        let stats = HibernateStats::with_clock(clock.reader());

        stats.record_exit();
        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::ZERO,
                entry_count: 0,
                last_enter_time: zx::BootInstant::ZERO,
            }
        );

        clock.advance_ms(1);
        stats.record_enter();
        clock.advance_ms(4);
        stats.record_exit();
        clock.advance_ms(10);
        stats.record_exit();

        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::from_millis(4),
                entry_count: 1,
                last_enter_time: boot_ms(51),
            }
        );
    }

    #[fuchsia::test]
    fn test_hibernate_stats_repeated_enter_continues_period() {
        let clock = FakeClock::new(200);
        let stats = HibernateStats::with_clock(clock.reader());

        stats.record_enter();
        clock.advance_ms(4);
        stats.record_enter();
        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::from_millis(4),
                entry_count: 1,
                last_enter_time: boot_ms(200),
            }
        );

        clock.advance_ms(2);
        stats.record_exit();
        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::from_millis(6),
                entry_count: 1,
                last_enter_time: boot_ms(200),
            }
        );
    }

    #[fuchsia::test]
    fn test_hibernate_stats_non_advancing_clock_does_not_underflow() {
        let clock = FakeClock::new(300);
        let stats = HibernateStats::with_clock(clock.reader());

        stats.record_enter();
        clock.set_ms(290);
        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::ZERO,
                entry_count: 1,
                last_enter_time: boot_ms(300),
            }
        );
        stats.record_exit();
        assert_eq!(
            stats.snapshot(),
            HibernateSnapshot {
                total_time: zx::BootDuration::ZERO,
                entry_count: 1,
                last_enter_time: boot_ms(300),
            }
        );
    }

    #[fuchsia::test]
    async fn test_power_stats_fidl_server_and_saturation() {
        let clock = FakeClock::new(0);
        let stats = Arc::new(HibernateStats::with_clock(clock.reader()));
        let server = UfsPowerStatsServer::new(Arc::clone(&stats));
        let (proxy, stream) = create_proxy_and_stream::<fpowerstats::DeviceMarker>();
        let scope = fasync::Scope::new();
        scope.spawn(async move {
            server.serve(stream).await;
        });

        let entities = proxy.get_entities().await.expect("GetEntities FIDL call");
        assert_eq!(
            entities,
            vec![fpowerstats::Entity {
                name: "ufs".to_string(),
                states: vec![fpowerstats::State { id: 0, name: "HIBERN8".to_string() }],
            }]
        );

        let initial = proxy.get_stats().await.expect("GetStats initial");
        assert_eq!(
            initial,
            vec![fpowerstats::Stats {
                entity: "ufs".to_string(),
                state_residency_data: vec![fpowerstats::StateResidency {
                    id: 0,
                    name: "HIBERN8".to_string(),
                    total_time_ms: 0,
                    entry_count: 0,
                    last_entry_timestamp_ms: 0,
                }],
            }]
        );

        clock.now_ns.store(12_900_000, Ordering::SeqCst);
        stats.record_enter();
        clock.now_ns.store(30_400_000, Ordering::SeqCst);
        let in_progress = proxy.get_stats().await.expect("GetStats while in Hibern8");
        assert_eq!(
            in_progress[0].state_residency_data,
            vec![fpowerstats::StateResidency {
                id: 0,
                name: "HIBERN8".to_string(),
                total_time_ms: 17,
                entry_count: 1,
                last_entry_timestamp_ms: 12,
            }]
        );

        clock.now_ns.store(48_400_000, Ordering::SeqCst);
        stats.record_exit();
        clock.now_ns.store(90_000_000, Ordering::SeqCst);
        let after_exit = proxy.get_stats().await.expect("GetStats after exit");
        assert_eq!(
            after_exit[0].state_residency_data,
            vec![fpowerstats::StateResidency {
                id: 0,
                name: "HIBERN8".to_string(),
                total_time_ms: 35,
                entry_count: 1,
                last_entry_timestamp_ms: 12,
            }]
        );

        // `entry_count` saturates cleanly at `u32::MAX` instead of wrapping.
        stats.set_entry_count_for_test(u64::from(u32::MAX) + 99);
        let saturated = proxy.get_stats().await.expect("GetStats saturated");
        assert_eq!(saturated[0].state_residency_data[0].entry_count, u32::MAX);

        drop(proxy);
        scope.cancel().await;
    }
}
