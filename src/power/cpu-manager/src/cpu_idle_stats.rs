// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::node::Node;
use anyhow::{Context, Error, format_err};
use async_trait::async_trait;
use cpu_manager_node_config::CpuIdleStatsConfig;
use fidl::endpoints::create_request_stream;
use fidl_fuchsia_hardware_power_stats as fpowerstats;
use fidl_fuchsia_kernel as fstats;
use fidl_fuchsia_power_cpu as fcpu;
use fidl_fuchsia_power_system as fsystem;
use fuchsia_async::{self as fasync, DurationExt, TimeoutExt};
use fuchsia_component::server::{ServiceFs, ServiceObjLocal};
use futures::{TryFutureExt, TryStreamExt};
use log::{error, info, warn};
use serde_derive::Deserialize;
use serde_json as json;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Node: CpuIdleStats
///
/// Summary: Serves the residency of each CPU's idle states:
///   - C2 (per-core power collapse): reported by firmware, read from the
///     `fuchsia.hardware.power.stats` entity named by `config.c2_entity`, whose states are
///     identified by CPU ID.
///   - C1 (WFI): Zircon's per-CPU idle time, minus the C2 residency accrued while the system was
///     awake. Zircon's idle time is measured on the monotonic timeline, which excludes system
///     suspend, whereas firmware may or may not count suspend as C2 residency, so the node
///     samples C2 residency right before and after each suspend to tell them apart.
///
/// IdleStats requests fail while C2 residency can't be read, rather than report all idle time
/// as C1 residency.
///
/// Handles Messages: N/A
///
/// Sends Messages: N/A
///
/// FIDL dependencies:
///     - fuchsia.kernel.Stats: the node queries Zircon's per-CPU idle time and reschedule count.
///     - fuchsia.hardware.power.stats.Service: the node queries firmware C2 residency.
///     - fuchsia.power.system.ActivityGovernor: the node registers a SuspendBlocker to sample C2
///       residency around system suspend.
///
/// FIDL implementations:
///     - fuchsia.power.cpu.IdleStats: the node implements this service to report CPU idle state
///       residency.

const C1_STATE_NAME: &str = "C1";
const C2_STATE_NAME: &str = "C2";

/// Maximum time to wait for a `fuchsia.hardware.power.stats.Device` call. Calls made from the
/// SuspendBlocker block system suspend until they complete.
const POWER_STATS_FIDL_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(2);

/// Maximum difference between back-to-back suspended time reads attributed to reading the boot
/// and monotonic clocks non-atomically, rather than to an intervening system suspend.
const CLOCK_READ_JITTER_TOLERANCE: zx::BootDuration = zx::BootDuration::from_millis(1);

/// Returns the total time the system has spent suspended since boot.
fn suspended_time() -> zx::BootDuration {
    let boot = zx::BootInstant::get().into_nanos();
    let monotonic = zx::MonotonicInstant::get().into_nanos();
    zx::BootDuration::from_nanos(boot - monotonic)
}

/// Per-core firmware C2 residency, with the portion accrued while the system was awake.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CoreC2Residency {
    total_time: zx::BootDuration,
    entry_count: u64,
    awake_time: zx::MonotonicDuration,
}

/// Per-core accounting state for [`C2SuspendAccounting`].
#[derive(Clone, Copy, Default)]
struct CoreC2Accounting {
    /// Total suspended time at the previous sample for this core.
    last_suspended: zx::BootDuration,
    /// Firmware C2 residency at the previous sample for this core.
    last_c2: zx::BootDuration,
    /// C2 residency accrued while the system was awake.
    awake_c2: zx::MonotonicDuration,
    /// Highest firmware C2 residency reported for this core.
    reported_c2: zx::BootDuration,
    /// Highest firmware C2 entry count reported for this core.
    reported_entry_count: u64,
}

/// Tracks the per-core firmware C2 residency accrued while the system was awake.
///
/// Between two samples of a core, C2 growth up to the suspended time that elapsed between them
/// is attributed to suspend, and the rest to awake time. Cores whose firmware counts suspend as
/// C2 thus have the suspend excluded from their awake C2, whereas cores whose firmware doesn't
/// keep their awake C2 growth. Sampling right before and after each suspend keeps the window
/// around each suspend tight, so little awake C2 is lost on cores that don't count suspend as C2.
#[derive(Default)]
struct C2SuspendAccounting {
    cores: HashMap<i32, CoreC2Accounting>,
}

impl C2SuspendAccounting {
    fn duration_from_ms(ms: u64) -> zx::BootDuration {
        zx::BootDuration::from_millis(i64::try_from(ms).unwrap_or(i64::MAX))
    }

    /// Records a sample of the total suspended time and the per-core C2 residencies. Samples
    /// older than a previously recorded one contribute no additional awake residency.
    fn record(&mut self, suspended: zx::BootDuration, residencies: &[fpowerstats::StateResidency]) {
        // Quantize to milliseconds to match the granularity of firmware C2 residency.
        let suspended = zx::BootDuration::from_millis(suspended.into_millis().max(0));
        for residency in residencies {
            let total_c2 = Self::duration_from_ms(residency.total_time_ms);
            let core = self.cores.entry(residency.id).or_default();
            let suspended_delta = (suspended - core.last_suspended).max(zx::BootDuration::ZERO);
            let c2_delta = (total_c2 - core.last_c2).max(zx::BootDuration::ZERO);
            core.awake_c2 +=
                zx::MonotonicDuration::from_nanos((c2_delta - suspended_delta).into_nanos().max(0));
            core.last_suspended = core.last_suspended.max(suspended);
            core.last_c2 = core.last_c2.max(total_c2);
        }
    }

    /// Pairs the given firmware residencies with the current awake C2 accounting, by CPU ID.
    /// The firmware residencies are clamped to the highest ones reported so far, so that
    /// concurrent samples completing out of order don't make them regress.
    fn snapshot(
        &mut self,
        residencies: &[fpowerstats::StateResidency],
    ) -> HashMap<i32, CoreC2Residency> {
        residencies
            .iter()
            .map(|r| {
                let core = self.cores.entry(r.id).or_default();
                core.reported_c2 = core.reported_c2.max(Self::duration_from_ms(r.total_time_ms));
                core.reported_entry_count = core.reported_entry_count.max(r.entry_count.into());
                (
                    r.id,
                    CoreC2Residency {
                        total_time: core.reported_c2,
                        entry_count: core.reported_entry_count,
                        awake_time: core.awake_c2,
                    },
                )
            })
            .collect()
    }
}

/// Computes per-CPU idle state stats from Zircon's per-CPU stats and the C2 residencies.
/// `last_c1` holds the highest C1 residency reported so far for each CPU: Zircon idle time and
/// firmware C2 residency are sampled at slightly different instants (and C2 at millisecond
/// granularity), so the computed C1 residency may transiently regress, and it is reported as a
/// monotonic counter instead. Fails without updating `last_c1` if a CPU has no C2 residency.
fn compute_idle_stats(
    per_cpu_stats: &[fstats::PerCpuStats],
    c2: &HashMap<i32, CoreC2Residency>,
    last_c1: &mut HashMap<u64, zx::MonotonicDuration>,
) -> Result<Vec<fcpu::CoreIdleStats>, Error> {
    let cpus = per_cpu_stats
        .iter()
        .enumerate()
        .map(|(index, stats)| {
            let cpu_id = stats.cpu_number.map_or(index as u64, u64::from);
            let idle_time = zx::MonotonicDuration::from_nanos(
                stats.idle_time.ok_or_else(|| format_err!("Missing idle_time for CPU {cpu_id}"))?,
            );
            let core_c2 = i32::try_from(cpu_id)
                .ok()
                .and_then(|id| c2.get(&id))
                .ok_or_else(|| format_err!("Missing C2 residency for CPU {cpu_id}"))?;
            let c1 = (idle_time - core_c2.awake_time).max(zx::MonotonicDuration::ZERO);
            // Zircon's reschedule count approximates the number of C1 entries, as in Starnix.
            Ok((cpu_id, c1, stats.reschedules.unwrap_or(0), *core_c2))
        })
        .collect::<Result<Vec<_>, Error>>()?;

    Ok(cpus
        .into_iter()
        .map(|(cpu_id, c1, c1_entry_count, core_c2)| {
            let last = last_c1.entry(cpu_id).or_default();
            *last = (*last).max(c1);
            fcpu::CoreIdleStats {
                id: Some(cpu_id),
                states: Some(vec![
                    fcpu::IdleStateStats {
                        name: Some(C1_STATE_NAME.to_string()),
                        total_time: Some(last.into_nanos()),
                        entry_count: Some(c1_entry_count),
                        ..Default::default()
                    },
                    fcpu::IdleStateStats {
                        name: Some(C2_STATE_NAME.to_string()),
                        total_time: Some(core_c2.total_time.into_nanos()),
                        entry_count: Some(core_c2.entry_count),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }
        })
        .collect())
}

/// A builder for constructing the CpuIdleStats node.
pub struct CpuIdleStatsBuilder<'a, 'b> {
    config: CpuIdleStatsConfig,
    kernel_stats: Option<fstats::StatsProxy>,
    c2_device: Option<fpowerstats::DeviceProxy>,
    activity_governor: Option<fsystem::ActivityGovernorProxy>,
    service_fs: Option<&'a mut ServiceFs<ServiceObjLocal<'b, ()>>>,
}

impl<'a, 'b> CpuIdleStatsBuilder<'a, 'b> {
    pub fn new_from_json(
        json_data: json::Value,
        service_fs: &'a mut ServiceFs<ServiceObjLocal<'b, ()>>,
    ) -> Self {
        #[derive(Deserialize)]
        struct JsonData {
            config: CpuIdleStatsConfig,
        }

        let data: JsonData = json::from_value(json_data).unwrap();
        Self {
            config: data.config,
            kernel_stats: None,
            c2_device: None,
            activity_governor: None,
            service_fs: Some(service_fs),
        }
    }

    #[cfg(test)]
    fn new(c2_entity: &str) -> Self {
        Self {
            config: CpuIdleStatsConfig { c2_entity: c2_entity.to_string() },
            kernel_stats: None,
            c2_device: None,
            activity_governor: None,
            service_fs: None,
        }
    }

    #[cfg(test)]
    fn with_kernel_stats(mut self, proxy: fstats::StatsProxy) -> Self {
        self.kernel_stats = Some(proxy);
        self
    }

    #[cfg(test)]
    fn with_c2_device(mut self, proxy: fpowerstats::DeviceProxy) -> Self {
        self.c2_device = Some(proxy);
        self
    }

    #[cfg(test)]
    fn with_activity_governor(mut self, proxy: fsystem::ActivityGovernorProxy) -> Self {
        self.activity_governor = Some(proxy);
        self
    }

    pub fn build(self) -> Result<Rc<CpuIdleStats>, Error> {
        let kernel_stats = match self.kernel_stats {
            Some(proxy) => proxy,
            None => fuchsia_component::client::connect_to_protocol::<fstats::StatsMarker>()?,
        };
        let node = Rc::new(CpuIdleStats {
            inner: Rc::new(CpuIdleStatsInner {
                kernel_stats,
                c2_entity: self.config.c2_entity,
                c2_device: RefCell::new(self.c2_device.map(Rc::new)),
                accounting: RefCell::new(C2SuspendAccounting::default()),
                last_c1: RefCell::new(HashMap::new()),
            }),
            scope: fasync::Scope::new_with_name("cpu_idle_stats"),
        });
        if let Some(service_fs) = self.service_fs {
            node.publish_service(service_fs);
        }
        node.start_suspend_sampling(self.activity_governor);
        Ok(node)
    }
}

pub struct CpuIdleStats {
    /// State shared with the tasks spawned on `scope`, which must not hold a reference to the
    /// node itself, so that dropping the node drops `scope` and cancels them.
    inner: Rc<CpuIdleStatsInner>,
    scope: fasync::Scope,
}

impl CpuIdleStats {
    fn publish_service(&self, service_fs: &mut ServiceFs<ServiceObjLocal<'_, ()>>) {
        info!("Starting cpu_idle_stats service");
        let inner = self.inner.clone();
        let scope = self.scope.to_handle();
        service_fs.dir("svc").add_fidl_service(move |stream: fcpu::IdleStatsRequestStream| {
            scope.spawn_local(
                inner
                    .clone()
                    .handle_idle_stats_stream(stream)
                    .unwrap_or_else(|e: Error| error!("IdleStats stream failed: {e:?}")),
            );
        });
    }

    /// Starts suspend-aware C2 sampling in the background, so that a missing System Activity
    /// Governor doesn't fail CPU Manager startup.
    fn start_suspend_sampling(&self, governor: Option<fsystem::ActivityGovernorProxy>) {
        let inner = self.inner.clone();
        self.scope.spawn_local(async move {
            if let Err(e) = inner.run_suspend_blocker(governor).await {
                warn!("C2 residency won't be sampled around suspend: {e:?}");
            }
        });
    }
}

struct CpuIdleStatsInner {
    kernel_stats: fstats::StatsProxy,
    /// Name of the `fuchsia.hardware.power.stats` entity reporting C2 residency.
    c2_entity: String,
    /// The `fuchsia.hardware.power.stats` device reporting `c2_entity`, once found.
    c2_device: RefCell<Option<Rc<fpowerstats::DeviceProxy>>>,
    accounting: RefCell<C2SuspendAccounting>,
    last_c1: RefCell<HashMap<u64, zx::MonotonicDuration>>,
}

impl CpuIdleStatsInner {
    async fn handle_idle_stats_stream(
        self: Rc<Self>,
        mut stream: fcpu::IdleStatsRequestStream,
    ) -> Result<(), Error> {
        while let Some(request) = stream.try_next().await? {
            match request {
                fcpu::IdleStatsRequest::Get { responder } => {
                    let result = self
                        .get_idle_stats()
                        .await
                        .map(|cores| fcpu::IdleStatsGetResponse {
                            cores: Some(cores),
                            ..Default::default()
                        })
                        .map_err(|e| {
                            warn!("Failed to get CPU idle stats: {e:?}");
                            fcpu::IdleStatsError::Internal
                        });
                    responder.send(result.as_ref().map_err(|e| *e))?;
                }
                fcpu::IdleStatsRequest::_UnknownMethod { ordinal, .. } => {
                    warn!("Unknown IdleStats method {ordinal}");
                }
            }
        }
        Ok(())
    }

    /// Returns the idle state stats of each CPU. Fails without reporting anything if C2
    /// residency can't be read, rather than reporting all idle time as C1 residency, which
    /// would then be held as the minimum C1 residency.
    async fn get_idle_stats(&self) -> Result<Vec<fcpu::CoreIdleStats>, Error> {
        // Read idle time before C2 residency, so that C2 residency accrued in between makes C1
        // residency transiently low, which `last_c1` hides, rather than transiently high, which
        // `last_c1` would hold.
        let cpu_stats =
            self.kernel_stats.get_cpu_stats().await.context("fuchsia.kernel.Stats failed")?;
        let per_cpu_stats =
            cpu_stats.per_cpu_stats.ok_or_else(|| format_err!("Missing per-CPU stats"))?;
        let c2 = self.sample_c2().await?;
        compute_idle_stats(&per_cpu_stats, &c2, &mut self.last_c1.borrow_mut())
    }

    /// Returns the `fuchsia.hardware.power.stats` device that reports the C2 entity, finding it
    /// if it isn't known yet.
    async fn c2_device(&self) -> Result<Rc<fpowerstats::DeviceProxy>, Error> {
        if let Some(device) = self.c2_device.borrow().clone() {
            return Ok(device);
        }
        let device = Rc::new(self.find_c2_device().await?);
        *self.c2_device.borrow_mut() = Some(device.clone());
        Ok(device)
    }

    /// Forgets `device` as the device reporting the C2 entity, so that the next sample finds it
    /// again, unless a concurrent sample has already replaced it.
    fn forget_c2_device(&self, device: &Rc<fpowerstats::DeviceProxy>) {
        let mut c2_device = self.c2_device.borrow_mut();
        if c2_device.as_ref().is_some_and(|cached| Rc::ptr_eq(cached, device)) {
            *c2_device = None;
        }
    }

    /// Finds the `fuchsia.hardware.power.stats` device that reports the C2 entity.
    async fn find_c2_device(&self) -> Result<fpowerstats::DeviceProxy, Error> {
        let instances = fuchsia_component::client::Service::open(fpowerstats::ServiceMarker)?
            .enumerate()
            .await?;
        for instance in instances {
            let Ok(device) = instance.connect_to_device() else {
                continue;
            };
            let entities = device
                .get_entities()
                .map_err(Error::from)
                .on_timeout(POWER_STATS_FIDL_TIMEOUT.after_now(), || {
                    Err(format_err!("GetEntities timed out"))
                })
                .await;
            match entities {
                Ok(entities) if entities.iter().any(|entity| entity.name == self.c2_entity) => {
                    return Ok(device);
                }
                Ok(_) => {}
                Err(e) => warn!("Failed to get power stats entities: {e:?}"),
            }
        }
        Err(format_err!("No fuchsia.hardware.power.stats device reports {}", self.c2_entity))
    }

    /// Reads the per-core C2 residencies and records them in the suspend accounting.
    async fn sample_c2(&self) -> Result<HashMap<i32, CoreC2Residency>, Error> {
        let device = self.c2_device().await?;
        let suspended_before = suspended_time();
        let reports = match device
            .get_stats()
            .map_err(Error::from)
            .on_timeout(POWER_STATS_FIDL_TIMEOUT.after_now(), || {
                Err(format_err!("GetStats timed out"))
            })
            .await
        {
            Ok(reports) => reports,
            Err(e) => {
                // Reconnect on the next sample, e.g. if the driver restarted.
                self.forget_c2_device(&device);
                return Err(e.context(format!("Failed to read {}", self.c2_entity)));
            }
        };
        let suspended_after = suspended_time();
        let Some(residencies) = reports
            .into_iter()
            .find(|stats| stats.entity == self.c2_entity)
            .map(|stats| stats.state_residency_data)
        else {
            // Look for the entity again on the next sample, e.g. if another device reports it now.
            self.forget_c2_device(&device);
            return Err(format_err!("{} missing from power stats", self.c2_entity));
        };

        let mut accounting = self.accounting.borrow_mut();
        // If the system suspended while the stats were being read, it's unknown whether they
        // include that suspend, so don't use them for attribution.
        if suspended_after - suspended_before <= CLOCK_READ_JITTER_TOLERANCE {
            accounting.record(suspended_after, &residencies);
        }
        Ok(accounting.snapshot(&residencies))
    }

    /// Samples C2 residency around a system suspend. Failures only lose the attribution of C2
    /// residency to the suspend, so they are logged rather than returned.
    async fn sample_c2_around_suspend(&self, when: &str) {
        if let Err(e) = self.sample_c2().await {
            warn!("Failed to sample C2 residency {when}: {e:?}");
        }
    }

    /// Registers a SuspendBlocker with the System Activity Governor, then samples C2 residency
    /// right before and after each system suspend, until the System Activity Governor closes
    /// the SuspendBlocker channel.
    async fn run_suspend_blocker(
        &self,
        governor: Option<fsystem::ActivityGovernorProxy>,
    ) -> Result<(), Error> {
        let governor = match governor {
            Some(governor) => governor,
            None => {
                fuchsia_component::client::connect_to_protocol::<fsystem::ActivityGovernorMarker>()?
            }
        };
        let (client, mut stream) = create_request_stream::<fsystem::SuspendBlockerMarker>();
        let token = governor
            .register_suspend_blocker(fsystem::ActivityGovernorRegisterSuspendBlockerRequest {
                suspend_blocker: Some(client),
                name: Some("cpu_idle_stats".to_string()),
                ..Default::default()
            })
            .await?
            .map_err(|e| format_err!("RegisterSuspendBlocker failed: {e:?}"))?;

        // No initialization is needed: the first sample attributes the C2 residency since boot,
        // which the power stats driver may not even report yet at this point.
        drop(token);

        while let Ok(Some(request)) = stream.try_next().await {
            match request {
                fsystem::SuspendBlockerRequest::BeforeSuspend { responder } => {
                    self.sample_c2_around_suspend("before suspend").await;
                    let _ = responder.send();
                }
                fsystem::SuspendBlockerRequest::AfterResume { responder } => {
                    self.sample_c2_around_suspend("after resume").await;
                    let _ = responder.send();
                }
                fsystem::SuspendBlockerRequest::_UnknownMethod { .. } => {}
            }
        }
        warn!("SuspendBlocker stream closed");
        Ok(())
    }
}

#[async_trait(?Send)]
impl Node for CpuIdleStats {
    fn name(&self) -> String {
        "CpuIdleStats".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::{Proxy, create_proxy_and_stream};
    use futures::{FutureExt, StreamExt};
    use std::cell::Cell;
    use std::task::Poll;

    fn residency(id: i32, total_time_ms: u64, entry_count: u32) -> fpowerstats::StateResidency {
        fpowerstats::StateResidency {
            id,
            name: format!("C2_CPU{id}"),
            total_time_ms,
            entry_count,
            last_entry_timestamp_ms: 0,
        }
    }

    fn per_cpu(cpu_number: u32, idle_ms: i64, reschedules: u64) -> fstats::PerCpuStats {
        fstats::PerCpuStats {
            cpu_number: Some(cpu_number),
            idle_time: Some(zx::MonotonicDuration::from_millis(idle_ms).into_nanos()),
            reschedules: Some(reschedules),
            ..Default::default()
        }
    }

    fn summary(stats: &[fcpu::CoreIdleStats]) -> Vec<(u64, Vec<(String, i64, u64)>)> {
        stats
            .iter()
            .map(|cpu| {
                (
                    cpu.id.unwrap(),
                    cpu.states
                        .as_ref()
                        .unwrap()
                        .iter()
                        .map(|s| {
                            (
                                s.name.clone().unwrap(),
                                s.total_time.unwrap() / 1_000_000,
                                s.entry_count.unwrap(),
                            )
                        })
                        .collect(),
                )
            })
            .collect()
    }

    /// Serves fuchsia.kernel.Stats with the per-CPU stats returned by `get_stats`.
    fn fake_kernel_stats(
        scope: &fasync::Scope,
        get_stats: impl Fn() -> Vec<fstats::PerCpuStats> + 'static,
    ) -> fstats::StatsProxy {
        let (proxy, mut stream) = create_proxy_and_stream::<fstats::StatsMarker>();
        scope.spawn_local(async move {
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fstats::StatsRequest::GetCpuStats { responder } => {
                        let per_cpu_stats = get_stats();
                        let _ = responder.send(&fstats::CpuStats {
                            actual_num_cpus: per_cpu_stats.len() as u64,
                            per_cpu_stats: Some(per_cpu_stats),
                        });
                    }
                    request => panic!("Unexpected request {request:?}"),
                }
            }
        });
        proxy
    }

    /// Serves fuchsia.hardware.power.stats.Device with the stats returned by `get_stats`.
    fn fake_power_stats(
        scope: &fasync::Scope,
        get_stats: impl Fn() -> Vec<fpowerstats::Stats> + 'static,
    ) -> fpowerstats::DeviceProxy {
        let (proxy, mut stream) = create_proxy_and_stream::<fpowerstats::DeviceMarker>();
        scope.spawn_local(async move {
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fpowerstats::DeviceRequest::GetStats { responder } => {
                        let _ = responder.send(&get_stats());
                    }
                    request => panic!("Unexpected request {request:?}"),
                }
            }
        });
        proxy
    }

    fn c2_stats(residencies: Vec<fpowerstats::StateResidency>) -> Vec<fpowerstats::Stats> {
        vec![fpowerstats::Stats { entity: "cpu_c2".to_string(), state_residency_data: residencies }]
    }

    /// Returns a System Activity Governor proxy that never responds, so that the node doesn't
    /// sample C2 residency on its own.
    fn idle_activity_governor(scope: &fasync::Scope) -> fsystem::ActivityGovernorProxy {
        let (proxy, mut stream) = create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        scope.spawn_local(async move {
            let mut pending = vec![];
            while let Some(Ok(request)) = stream.next().await {
                pending.push(request);
            }
        });
        proxy
    }

    /// Tests that well-formed configuration JSON does not panic the `new_from_json` function.
    #[fuchsia::test]
    fn test_new_from_json() {
        let json_data = json::json!({
            "type": "CpuIdleStats",
            "name": "cpu_idle_stats",
            "config": {
                "c2_entity": "cpu_c2",
            }
        });
        let _ = CpuIdleStatsBuilder::new_from_json(json_data, &mut ServiceFs::new_local());
    }

    #[fuchsia::test]
    fn awake_c2_excludes_suspend() {
        let mut accounting = C2SuspendAccounting::default();
        accounting.record(zx::BootDuration::ZERO, &[residency(0, 100, 1), residency(1, 100, 1)]);

        // Across 1 s of suspend, CPU 0's firmware counts the suspend as C2, and CPU 1's doesn't.
        accounting.record(
            zx::BootDuration::from_millis(1000),
            &[residency(0, 1150, 2), residency(1, 150, 2)],
        );

        let snapshot = accounting.snapshot(&[residency(0, 1150, 2), residency(1, 150, 2)]);
        // CPU 0's growth beyond the suspended time is awake C2.
        assert_eq!(snapshot[&0].awake_time, zx::MonotonicDuration::from_millis(150));
        assert_eq!(snapshot[&0].total_time, zx::BootDuration::from_millis(1150));
        // CPU 1's growth doesn't exceed the suspended time, so it's attributed to the suspend.
        // Sampling right before and after each suspend keeps this loss small.
        assert_eq!(snapshot[&1].awake_time, zx::MonotonicDuration::from_millis(100));
    }

    #[fuchsia::test]
    fn stale_sample_adds_no_awake_c2() {
        let mut accounting = C2SuspendAccounting::default();
        accounting.record(zx::BootDuration::ZERO, &[residency(0, 500, 1)]);
        accounting.record(zx::BootDuration::ZERO, &[residency(0, 400, 1)]);

        let snapshot = accounting.snapshot(&[residency(0, 500, 1)]);
        assert_eq!(snapshot[&0].awake_time, zx::MonotonicDuration::from_millis(500));
    }

    /// Tests that firmware C2 residency read before a previously reported one, e.g. by a
    /// concurrent sample that completed later, doesn't make the reported residency regress.
    #[fuchsia::test]
    fn stale_snapshot_does_not_regress_c2() {
        let mut accounting = C2SuspendAccounting::default();
        accounting.snapshot(&[residency(0, 500, 5)]);

        let snapshot = accounting.snapshot(&[residency(0, 400, 4)]);
        assert_eq!(snapshot[&0].total_time, zx::BootDuration::from_millis(500));
        assert_eq!(snapshot[&0].entry_count, 5);

        let snapshot = accounting.snapshot(&[residency(0, 600, 6)]);
        assert_eq!(snapshot[&0].total_time, zx::BootDuration::from_millis(600));
        assert_eq!(snapshot[&0].entry_count, 6);
    }

    #[fuchsia::test]
    fn c1_is_idle_time_minus_awake_c2() {
        let mut accounting = C2SuspendAccounting::default();
        accounting.record(zx::BootDuration::ZERO, &[residency(0, 300, 4), residency(1, 0, 0)]);
        let c2 = accounting.snapshot(&[residency(0, 300, 4), residency(1, 0, 0)]);
        let mut last_c1 = HashMap::new();

        let stats =
            compute_idle_stats(&[per_cpu(0, 1000, 7), per_cpu(1, 800, 9)], &c2, &mut last_c1)
                .unwrap();

        assert_eq!(
            summary(&stats),
            vec![
                (0, vec![("C1".to_string(), 700, 7), ("C2".to_string(), 300, 4)]),
                (1, vec![("C1".to_string(), 800, 9), ("C2".to_string(), 0, 0)]),
            ]
        );
    }

    #[fuchsia::test]
    fn c1_never_decreases() {
        let mut accounting = C2SuspendAccounting::default();
        let mut last_c1 = HashMap::new();
        accounting.record(zx::BootDuration::ZERO, &[residency(0, 100, 1)]);
        let c2 = accounting.snapshot(&[residency(0, 100, 1)]);
        compute_idle_stats(&[per_cpu(0, 1000, 1)], &c2, &mut last_c1).unwrap();

        // C2 sampled after the idle time grew less than C2 did.
        accounting.record(zx::BootDuration::ZERO, &[residency(0, 200, 2)]);
        let c2 = accounting.snapshot(&[residency(0, 200, 2)]);
        let stats = compute_idle_stats(&[per_cpu(0, 1050, 2)], &c2, &mut last_c1).unwrap();

        assert_eq!(summary(&stats)[0].1[0], ("C1".to_string(), 900, 2));
    }

    #[fuchsia::test]
    fn missing_c2_for_a_cpu_fails_without_updating_c1() {
        let mut accounting = C2SuspendAccounting::default();
        accounting.record(zx::BootDuration::ZERO, &[residency(0, 300, 4)]);
        let c2 = accounting.snapshot(&[residency(0, 300, 4)]);
        let mut last_c1 = HashMap::new();

        assert!(
            compute_idle_stats(&[per_cpu(0, 1000, 7), per_cpu(1, 800, 9)], &c2, &mut last_c1)
                .is_err()
        );
        assert!(last_c1.is_empty());
    }

    /// Tests that IdleStats.Get fails while C2 residency is unavailable, rather than report all
    /// idle time as C1 residency and then keep reporting it as the minimum.
    #[fuchsia::test]
    async fn get_idle_stats_fails_while_c2_is_unavailable() {
        let scope = fasync::Scope::new();
        let idle_ms = Rc::new(Cell::new(500));
        // The first sample attributes C2 residency to the time the system was suspended before
        // the test, so start from no C2 residency.
        let c2_ms = Rc::new(Cell::new(Some(0)));
        let kernel_stats = fake_kernel_stats(&scope, {
            let idle_ms = idle_ms.clone();
            move || vec![per_cpu(0, idle_ms.get(), 7)]
        });
        // While C2 residency is unavailable, the entity reports no residency for CPU 0.
        let c2_device = fake_power_stats(&scope, {
            let c2_ms = c2_ms.clone();
            move || c2_stats(c2_ms.get().map_or_else(Vec::new, |ms| vec![residency(0, ms, 4)]))
        });
        let node = CpuIdleStatsBuilder::new("cpu_c2")
            .with_kernel_stats(kernel_stats)
            .with_c2_device(c2_device)
            .with_activity_governor(idle_activity_governor(&scope))
            .build()
            .unwrap();
        assert_eq!(summary(&node.inner.get_idle_stats().await.unwrap())[0].1[0].1, 500);

        idle_ms.set(1000);
        c2_ms.set(Some(300));
        assert_eq!(
            summary(&node.inner.get_idle_stats().await.unwrap()),
            vec![(0, vec![("C1".to_string(), 700, 7), ("C2".to_string(), 300, 4)])]
        );

        idle_ms.set(1100);
        c2_ms.set(None);
        assert!(node.inner.get_idle_stats().await.is_err());

        c2_ms.set(Some(300));
        assert_eq!(
            summary(&node.inner.get_idle_stats().await.unwrap()),
            vec![(0, vec![("C1".to_string(), 800, 7), ("C2".to_string(), 300, 4)])]
        );
    }

    /// Tests that the node looks for the C2 entity again once its device stops reporting it.
    #[fuchsia::test]
    async fn missing_c2_entity_forgets_device() {
        let scope = fasync::Scope::new();
        let kernel_stats = fake_kernel_stats(&scope, || vec![per_cpu(0, 1000, 7)]);
        let c2_device = fake_power_stats(&scope, Vec::new);
        let node = CpuIdleStatsBuilder::new("cpu_c2")
            .with_kernel_stats(kernel_stats)
            .with_c2_device(c2_device)
            .with_activity_governor(idle_activity_governor(&scope))
            .build()
            .unwrap();

        assert!(node.inner.get_idle_stats().await.is_err());
        assert!(node.inner.c2_device.borrow().is_none());
    }

    /// Tests that a failed sample doesn't forget a device that a concurrent sample has already
    /// found in place of the failed one.
    #[fuchsia::test]
    async fn failed_sample_keeps_newer_device() {
        let scope = fasync::Scope::new();
        let kernel_stats = fake_kernel_stats(&scope, || vec![per_cpu(0, 1000, 7)]);
        let node = CpuIdleStatsBuilder::new("cpu_c2")
            .with_kernel_stats(kernel_stats)
            .with_activity_governor(idle_activity_governor(&scope))
            .build()
            .unwrap();
        let failed = Rc::new(fake_power_stats(&scope, Vec::new));
        let newer = Rc::new(fake_power_stats(&scope, Vec::new));

        *node.inner.c2_device.borrow_mut() = Some(newer.clone());
        node.inner.forget_c2_device(&failed);
        assert!(node.inner.c2_device.borrow().as_ref().is_some_and(|d| Rc::ptr_eq(d, &newer)));

        node.inner.forget_c2_device(&newer);
        assert!(node.inner.c2_device.borrow().is_none());
    }

    /// Tests that dropping the node cancels its tasks and releases the state they share.
    #[fuchsia::test]
    async fn drop_cancels_tasks() {
        let scope = fasync::Scope::new();
        let kernel_stats = fake_kernel_stats(&scope, || vec![per_cpu(0, 1000, 7)]);
        let (governor, mut governor_stream) =
            create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        let node = CpuIdleStatsBuilder::new("cpu_c2")
            .with_kernel_stats(kernel_stats)
            .with_activity_governor(governor)
            .build()
            .unwrap();
        let Some(Ok(fsystem::ActivityGovernorRequest::RegisterSuspendBlocker {
            payload,
            responder,
        })) = governor_stream.next().await
        else {
            panic!("Expected RegisterSuspendBlocker");
        };
        let blocker = payload.suspend_blocker.unwrap().into_proxy();
        let (_server_token, client_token) = fsystem::LeaseToken::create();
        responder.send(Ok(client_token)).unwrap();

        let inner = Rc::downgrade(&node.inner);
        drop(node);
        // The SuspendBlocker task closes its channel once it's dropped.
        blocker.on_closed().await.unwrap();
        assert!(inner.upgrade().is_none());
    }

    /// Tests that IdleStats clients get the idle stats, and `IdleStatsError::Internal` while C2
    /// residency is unavailable.
    #[fuchsia::test]
    async fn serves_idle_stats_protocol() {
        let scope = fasync::Scope::new();
        let c2_ms = Rc::new(Cell::new(Some(0)));
        let kernel_stats = fake_kernel_stats(&scope, || vec![per_cpu(0, 1000, 7)]);
        let c2_device = fake_power_stats(&scope, {
            let c2_ms = c2_ms.clone();
            move || c2_stats(c2_ms.get().map_or_else(Vec::new, |ms| vec![residency(0, ms, 4)]))
        });
        let node = CpuIdleStatsBuilder::new("cpu_c2")
            .with_kernel_stats(kernel_stats)
            .with_c2_device(c2_device)
            .with_activity_governor(idle_activity_governor(&scope))
            .build()
            .unwrap();
        let (proxy, stream) = create_proxy_and_stream::<fcpu::IdleStatsMarker>();
        scope.spawn_local(node.inner.clone().handle_idle_stats_stream(stream).map(|r| r.unwrap()));

        let response = proxy.get().await.unwrap().unwrap();
        assert_eq!(
            summary(response.cores.as_ref().expect("cores must be set")),
            vec![(0, vec![("C1".to_string(), 1000, 7), ("C2".to_string(), 0, 4)])]
        );

        c2_ms.set(None);
        assert_eq!(proxy.get().await.unwrap(), Err(fcpu::IdleStatsError::Internal));
    }

    /// Tests that the node releases the SuspendBlocker registration lease, and samples C2
    /// residency around each suspend before replying to SAG.
    #[fuchsia::test]
    async fn samples_c2_around_suspend() {
        let scope = fasync::Scope::new();
        let get_stats_count = Rc::new(Cell::new(0));
        // The first sample attributes C2 residency to the time the system was suspended before
        // the test, so start from no C2 residency.
        let c2_ms = Rc::new(Cell::new(0));
        let kernel_stats = fake_kernel_stats(&scope, || vec![per_cpu(0, 1000, 7)]);
        let c2_device = fake_power_stats(&scope, {
            let get_stats_count = get_stats_count.clone();
            let c2_ms = c2_ms.clone();
            move || {
                get_stats_count.set(get_stats_count.get() + 1);
                c2_stats(vec![residency(0, c2_ms.get(), 4)])
            }
        });
        let (governor, mut governor_stream) =
            create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        let node = CpuIdleStatsBuilder::new("cpu_c2")
            .with_kernel_stats(kernel_stats)
            .with_c2_device(c2_device)
            .with_activity_governor(governor)
            .build()
            .unwrap();

        let Some(Ok(fsystem::ActivityGovernorRequest::RegisterSuspendBlocker {
            payload,
            responder,
        })) = governor_stream.next().await
        else {
            panic!("Expected RegisterSuspendBlocker");
        };
        let blocker = payload.suspend_blocker.unwrap().into_proxy();
        let (server_token, client_token) = fsystem::LeaseToken::create();
        responder.send(Ok(client_token)).unwrap();

        // The node releases the lease without sampling.
        fasync::OnSignals::new(&server_token, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
        assert_eq!(get_stats_count.get(), 0);

        blocker.before_suspend().await.unwrap();
        assert_eq!(get_stats_count.get(), 1);
        // The system doesn't actually suspend, so C2 residency accrued until the resume sample
        // is attributed to awake time.
        c2_ms.set(400);
        blocker.after_resume().await.unwrap();
        assert_eq!(get_stats_count.get(), 2);

        assert_eq!(
            summary(&node.inner.get_idle_stats().await.unwrap()),
            vec![(0, vec![("C1".to_string(), 600, 7), ("C2".to_string(), 400, 4)])]
        );
        assert_eq!(get_stats_count.get(), 3);
    }

    /// Tests that a GetStats call that never completes times out after
    /// `POWER_STATS_FIDL_TIMEOUT`, so that it doesn't block system suspend, and that the node
    /// then looks for the C2 device again.
    #[fuchsia::test]
    fn hung_get_stats_times_out() {
        let mut executor = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let kernel_stats = fake_kernel_stats(&scope, || vec![per_cpu(0, 1000, 7)]);
        let (c2_device, mut c2_device_stream) =
            create_proxy_and_stream::<fpowerstats::DeviceMarker>();
        let (governor, mut governor_stream) =
            create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        let node = CpuIdleStatsBuilder::new("cpu_c2")
            .with_kernel_stats(kernel_stats)
            .with_c2_device(c2_device)
            .with_activity_governor(governor)
            .build()
            .unwrap();

        let Poll::Ready(Some(Ok(fsystem::ActivityGovernorRequest::RegisterSuspendBlocker {
            payload,
            responder,
        }))) = executor.run_until_stalled(&mut governor_stream.next())
        else {
            panic!("Expected RegisterSuspendBlocker");
        };
        let blocker = payload.suspend_blocker.unwrap().into_proxy();
        let (_server_token, client_token) = fsystem::LeaseToken::create();
        responder.send(Ok(client_token)).unwrap();

        let start = executor.now();
        let mut before_suspend = blocker.before_suspend();
        assert!(executor.run_until_stalled(&mut before_suspend).is_pending());
        // Hold the GetStats responder, so that the call never completes.
        let Poll::Ready(Some(Ok(fpowerstats::DeviceRequest::GetStats { responder: _responder }))) =
            executor.run_until_stalled(&mut c2_device_stream.next())
        else {
            panic!("Expected GetStats");
        };

        executor.set_fake_time(
            start + (POWER_STATS_FIDL_TIMEOUT - zx::MonotonicDuration::from_nanos(1)),
        );
        executor.wake_expired_timers();
        assert!(executor.run_until_stalled(&mut before_suspend).is_pending());
        assert!(node.inner.c2_device.borrow().is_some());

        executor.set_fake_time(start + POWER_STATS_FIDL_TIMEOUT);
        executor.wake_expired_timers();
        assert!(matches!(executor.run_until_stalled(&mut before_suspend), Poll::Ready(Ok(()))));
        assert!(node.inner.c2_device.borrow().is_none());
    }
}
