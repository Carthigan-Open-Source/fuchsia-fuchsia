// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Exposes power residency entities from [`PowerStatsProvider`] instances under platform devices in
//! `/sys/devices/platform`, such as `powerdashboard` and `cap_sysfs`.
//!
//! These devices are not generic Linux sysfs interfaces. They emulate the SoC-specific vendor
//! devices that the Android PowerStats HAL reads residency from: the CPM power dashboard and the
//! CAP (CPU Auxiliary Processor) stats device. The DSU's devfreq device is also emulated, as the
//! HAL reads the DSU's frequencies from it to label the DSU's DVFS residency, along with the
//! `gs_domain_idle` device exposing the fixed cluster idle `min-residency-us` attributes.

#![recursion_limit = "256"]

use fidl_fuchsia_hardware_power_stats as fpowerstats;
use starnix_core::device::power_stats::PowerStatsProvider;
use starnix_core::device::service_watcher::ServiceBindingScope;
use starnix_core::fs::sysfs::build_device_directory;
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::vfs::pseudo::simple_file::{BytesFile, BytesFileOps};
use starnix_logging::log_warn;
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::mode;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

/// Power entities whose names start with this prefix are served as performance state residency
/// files of the same name.
const PERF_STATE_FILE_PREFIX: &str = "lpcm_";

/// Power entities whose names start with this prefix are served as power domain residency files
/// of the same name.
const POWER_DOMAIN_FILE_PREFIX: &str = "pwrblk_";

/// Power entities whose names start with this prefix, followed by the name of a platform power
/// state, are served as power state blocker files of the same name.
const POWER_STATE_BLOCKERS_FILE_PREFIX: &str = "blockers_";

/// Power entity served as the platform power state residency file.
const PLATFORM_POWER_ENTITY: &str = "soc_power_state";

/// Name of the file [`PLATFORM_POWER_ENTITY`] is served as.
const PLATFORM_POWER_FILE: &str = "platform_power_residency";

/// Name of the platform device under which the residency files are served, emulating the
/// SoC-specific CPM power dashboard device read by the PowerStats HAL.
const RESIDENCY_DEVICE_NAME: &str = "powerdashboard";

/// Power entity served as the power state stats file.
const POWER_STATE_STATS_ENTITY: &str = "cap_power_state";

/// Name of the file [`POWER_STATE_STATS_ENTITY`] is served as.
const POWER_STATE_STATS_FILE: &str = "power_state_stats";

/// Name of the platform device under which [`POWER_STATE_STATS_FILE`] and the DVFS stats files are
/// served, emulating the SoC-specific CAP stats device read by the PowerStats HAL.
const CAP_SYSFS_DEVICE_NAME: &str = "cap_sysfs";

/// Power entities whose names start with this prefix, followed by the name of a clock domain, are
/// served as DVFS stats files. Like [`POWER_STATE_STATS_ENTITY`], the prefix names CAP, so that
/// DVFS entities of other components are not served under [`CAP_SYSFS_DEVICE_NAME`].
const DVFS_STATS_ENTITY_PREFIX: &str = "cap_dvfs_";

/// Prefix of the name of the DVFS stats file of each clock domain, which is followed by the name of
/// the clock domain.
const DVFS_STATS_FILE_PREFIX: &str = "dvfs_stats_";

/// Power entity reporting the DSU's DVFS residency. When a provider reports it, the DSU's devfreq
/// device and [`GS_DOMAIN_IDLE_DEVICE_NAME`] are also served.
const DSU_DVFS_ENTITY: &str = "cap_dvfs_clk_dsu";

/// Name of the DSU's platform device, and of its devfreq device.
const DSU_DEVFREQ_DEVICE_NAME: &str = "200c0780.dsufreq";

/// Frequencies of the DSU's operating points in Hz, from slowest to fastest.
///
/// The DSU has no frequency driver, so the frequencies are those its devfreq device lists on
/// Linux. The fastest one is CAP operating level 3 and the slowest is level 23.
// TODO(b/578170862): Get the frequencies from the power stats provider.
const DSU_AVAILABLE_FREQUENCIES_HZ: [u64; 21] = [
    115_000_000,
    268_000_000,
    400_000_000,
    537_000_000,
    691_000_000,
    768_000_000,
    844_000_000,
    960_000_000,
    1_056_000_000,
    1_132_000_000,
    1_228_000_000,
    1_324_000_000,
    1_420_000_000,
    1_516_000_000,
    1_612_000_000,
    1_728_000_000,
    1_843_000_000,
    1_920_000_000,
    1_996_000_000,
    2_092_000_000,
    2_188_000_000,
];

/// Name of the platform device exposing cluster idle state minimum residency attributes.
const GS_DOMAIN_IDLE_DEVICE_NAME: &str = "gs_domain_idle";

/// Cluster power-domain idle state subdirectories exposed under [`GS_DOMAIN_IDLE_DEVICE_NAME`].
const GS_DOMAIN_IDLE_STATES: [&str; 3] = [
    "power-domain-cluster-1-state-0",
    "power-domain-cluster-2-state-0",
    "power-domain-top-cluster-state-0",
];

/// Name of the minimum residency attribute file (in microseconds) under each state subdirectory of
/// [`GS_DOMAIN_IDLE_DEVICE_NAME`].
const MIN_RESIDENCY_US_FILE: &str = "min-residency-us";

/// Fixed cluster idle minimum residency in microseconds configured in the platform PSCI idle-state
/// table (10 ms). Zircon does not support runtime reconfiguration of PSCI domain idle thresholds,
/// so writes of this value succeed as a no-op and writes of any other value fail with `EINVAL`.
const CLUSTER_MIN_RESIDENCY_US: u64 = 10_000;

/// Formatted contents returned when reading [`MIN_RESIDENCY_US_FILE`].
const CLUSTER_MIN_RESIDENCY_CONTENTS: &[u8] = b"10000\n";

/// Ticks per millisecond of the counter that some residency files report timestamps in.
///
/// Those files report raw values of the platform timer counter, which is expected to run at
/// 38.4 MHz, so the provider's millisecond timestamps are converted at 38,400 ticks per
/// millisecond.
const TIMESTAMP_TICKS_PER_MS: u64 = 38_400;

/// Formats the residency of a power entity as the contents of its residency file.
type FormatResidency = fn(&fpowerstats::Stats) -> String;

/// Where and how a power entity is served.
struct ResidencyFileSpec {
    /// Name of the platform device under which the file is served.
    device: &'static str,
    /// Name of the file within the device directory.
    file: String,
    /// Name of the power entity whose residency the file serves.
    entity: String,
    format: FormatResidency,
}

/// Serves a file for each power entity reported over `fuchsia.hardware.power.stats.Service` that
/// [`residency_file_spec`] maps to one, under its platform device.
///
/// The entities are only known once a provider has started, so each device is added asynchronously
/// via [`PowerStatsProvider::watch`], once a provider reports at least one entity served under it.
/// Providers reporting no served entities attach nothing to `scope`, so this subscriber's scope is
/// discarded immediately. All attributes for a platform device are populated atomically from that
/// single provider; entities for the same device from any concurrent providers are ignored. If
/// the provider disconnects, its platform devices are removed so a restarted provider can
/// re-create them.
///
/// The DSU's devfreq device and [`GS_DOMAIN_IDLE_DEVICE_NAME`] are added along with
/// [`DSU_DVFS_ENTITY`]'s file.
pub fn init_power_residency_device(kernel: &Kernel) {
    PowerStatsProvider::watch(kernel, |current_task, provider, scope| {
        add_power_residency_devices(current_task.kernel(), provider, scope);
        Ok(())
    });
}

/// Adds platform devices and sysfs residency files for the power entities reported by `provider`,
/// bound to `scope`.
fn add_power_residency_devices(
    kernel: &Kernel,
    provider: &Arc<PowerStatsProvider>,
    scope: &mut ServiceBindingScope,
) {
    let mut files_by_device: HashMap<&'static str, Vec<ResidencyFileSpec>> = HashMap::new();
    for spec in provider.entity_names().filter_map(residency_file_spec) {
        files_by_device.entry(spec.device).or_default().push(spec);
    }
    let registry = &kernel.device_registry;
    for (device_name, files) in files_by_device {
        let has_dsu = files.iter().any(|spec| spec.entity == DSU_DVFS_ENTITY);
        let provider_for_files = provider.clone();
        let Ok(device) = registry.add_bus_device(
            device_name.into(),
            Some(registry.objects.platform_device()),
            registry.objects.platform_bus(),
            |device, dir| {
                build_device_directory(device, dir);
                for spec in files {
                    let file = ResidencyFile {
                        entity: spec.entity,
                        format: spec.format,
                        provider: provider_for_files.clone(),
                    };
                    dir.entry(&spec.file, BytesFile::new_node(file), mode!(IFREG, 0o444));
                }
            },
        ) else {
            log_warn!(
                "Ignoring {device_name} power residency entities from additional provider {}",
                provider.instance_name()
            );
            continue;
        };
        scope.add_scoped_device(device);
        if has_dsu {
            if let Err(err) = add_dsu_devfreq_device(kernel, scope) {
                log_warn!("Failed to register DSU devfreq device: {:?}", err);
            }
            if let Err(err) = add_gs_domain_idle_device(kernel, scope) {
                log_warn!("Failed to register {GS_DOMAIN_IDLE_DEVICE_NAME} device: {:?}", err);
            }
        }
    }
}

/// Adds the DSU's platform device and its devfreq device, which lists the DSU's frequencies in
/// `available_frequencies`.
fn add_dsu_devfreq_device(kernel: &Kernel, scope: &mut ServiceBindingScope) -> Result<(), Errno> {
    let registry = &kernel.device_registry;
    let platform_device = registry.add_bus_device(
        DSU_DEVFREQ_DEVICE_NAME.into(),
        Some(registry.objects.platform_device()),
        registry.objects.platform_bus(),
        |device, dir| build_device_directory(device, dir),
    )?;
    let devfreq_class = registry.objects.get_or_create_class("devfreq".into());
    let devfreq_device = match registry.add_numberless_device(
        DSU_DEVFREQ_DEVICE_NAME.into(),
        Some(platform_device.clone()),
        devfreq_class,
        |device, dir| {
            build_device_directory(device, dir);
            dir.entry(
                "available_frequencies",
                BytesFile::new_node(dsu_available_frequencies().into_bytes()),
                mode!(IFREG, 0o444),
            );
        },
    ) {
        Ok(device) => device,
        Err(err) => {
            registry.remove_device_with_kernel(kernel, platform_device);
            return Err(err);
        }
    };
    scope.add_scoped_device(platform_device);
    scope.add_scoped_device(devfreq_device);
    Ok(())
}

/// Adds the [`GS_DOMAIN_IDLE_DEVICE_NAME`] platform device and its cluster state subdirectories,
/// each exposing a [`MIN_RESIDENCY_US_FILE`] attribute fixed to [`CLUSTER_MIN_RESIDENCY_US`].
fn add_gs_domain_idle_device(
    kernel: &Kernel,
    scope: &mut ServiceBindingScope,
) -> Result<(), Errno> {
    let registry = &kernel.device_registry;
    let device = registry.add_bus_device(
        GS_DOMAIN_IDLE_DEVICE_NAME.into(),
        Some(registry.objects.platform_device()),
        registry.objects.platform_bus(),
        |device, dir| {
            build_device_directory(device, dir);
            for state_dir in GS_DOMAIN_IDLE_STATES {
                dir.subdir(state_dir, 0o755, |subdir| {
                    subdir.entry(
                        MIN_RESIDENCY_US_FILE,
                        BytesFile::new_node(ClusterMinResidencyFile),
                        mode!(IFREG, 0o644),
                    );
                });
            }
        },
    )?;
    scope.add_scoped_device(device);
    Ok(())
}

/// Serves the fixed [`MIN_RESIDENCY_US_FILE`] attribute for a cluster idle state.
struct ClusterMinResidencyFile;

impl BytesFileOps for ClusterMinResidencyFile {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(Cow::Borrowed(CLUSTER_MIN_RESIDENCY_CONTENTS))
    }

    fn write(&self, _current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        // Match Linux's `sysfs_kf_write`, which returns 0 without calling `.store()` when
        // `count == 0` (`BytesFile::write` forwards empty buffers to `BytesFileOps::write`).
        if data.is_empty() {
            return Ok(());
        }
        if parse_kstrtoul_base0(&data)? != CLUSTER_MIN_RESIDENCY_US {
            return error!(EINVAL);
        }
        Ok(())
    }
}

/// Parses an unsigned 64-bit integer from a sysfs write buffer with the same semantics as Linux's
/// `kstrtoul(buf, 0, &val)` after `kernfs_fop_write_iter` NUL-terminates `buf`.
fn parse_kstrtoul_base0(data: &[u8]) -> Result<u64, Errno> {
    let nul_terminated = match data.iter().position(|&byte| byte == 0) {
        Some(nul) => &data[..nul],
        None => data,
    };
    let digits = nul_terminated.strip_prefix(b"+").unwrap_or(nul_terminated);
    let (radix, digits) = match digits {
        [b'0', b'x' | b'X', first_hex, ..] if first_hex.is_ascii_hexdigit() => {
            (16u64, &digits[2..])
        }
        [b'0', ..] => (8u64, digits),
        _ => (10u64, digits),
    };

    let mut value = 0u64;
    let mut consumed = 0usize;
    let mut overflow = false;
    for &byte in digits {
        let Some(digit) = (byte as char).to_digit(radix as u32) else {
            break;
        };
        match value.checked_mul(radix).and_then(|v| v.checked_add(u64::from(digit))) {
            Some(next) => value = next,
            None => overflow = true,
        }
        consumed += 1;
    }

    if overflow {
        return error!(ERANGE);
    }
    if consumed == 0 {
        return error!(EINVAL);
    }
    let rest = &digits[consumed..];
    if rest.is_empty() || rest == b"\n" { Ok(value) } else { error!(EINVAL) }
}

/// Returns the contents of the DSU's `available_frequencies` file: its frequencies in Hz, from
/// slowest to fastest, separated by spaces.
fn dsu_available_frequencies() -> String {
    let frequencies: Vec<_> = DSU_AVAILABLE_FREQUENCIES_HZ.iter().map(u64::to_string).collect();
    frequencies.join(" ") + "\n"
}

/// Returns where and how to serve the power entity named `entity`, or [`None`] if it is not
/// served. Prefixed entities are only served if their names are safe to use as file names.
fn residency_file_spec(entity: &str) -> Option<ResidencyFileSpec> {
    let prefixed = |prefix: &str| {
        entity.len() > prefix.len()
            && entity.starts_with(prefix)
            && entity.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    let (device, file, format): (_, _, FormatResidency) = if prefixed(PERF_STATE_FILE_PREFIX) {
        (RESIDENCY_DEVICE_NAME, entity.to_string(), format_performance_states)
    } else if prefixed(POWER_DOMAIN_FILE_PREFIX) {
        (RESIDENCY_DEVICE_NAME, entity.to_string(), format_power_domain_states)
    } else if prefixed(POWER_STATE_BLOCKERS_FILE_PREFIX) {
        (RESIDENCY_DEVICE_NAME, entity.to_string(), format_power_state_blockers)
    } else if entity == PLATFORM_POWER_ENTITY {
        (RESIDENCY_DEVICE_NAME, PLATFORM_POWER_FILE.to_string(), format_platform_power_states)
    } else if prefixed(DVFS_STATS_ENTITY_PREFIX) {
        let file = format!("{DVFS_STATS_FILE_PREFIX}{}", &entity[DVFS_STATS_ENTITY_PREFIX.len()..]);
        (CAP_SYSFS_DEVICE_NAME, file, format_dvfs_stats)
    } else if entity == POWER_STATE_STATS_ENTITY {
        (CAP_SYSFS_DEVICE_NAME, POWER_STATE_STATS_FILE.to_string(), format_power_state_stats)
    } else {
        return None;
    };
    Some(ResidencyFileSpec { device, file, entity: entity.to_string(), format })
}

/// Serves the residency of a single power entity from `provider`, as formatted by `format`.
struct ResidencyFile {
    entity: String,
    format: FormatResidency,
    provider: Arc<PowerStatsProvider>,
}

impl BytesFileOps for ResidencyFile {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        let stats = self.provider.entity_stats(&self.entity)?;
        Ok((self.format)(&stats).into_bytes().into())
    }
}

/// Returns the states in `stats` whose names are safe to write to a line-based residency file,
/// logging a warning for any state left out.
///
/// States whose names contain control characters, such as newlines, are left out, as their names
/// would break the line-based layout.
fn safe_states(stats: &fpowerstats::Stats) -> impl Iterator<Item = &fpowerstats::StateResidency> {
    stats.state_residency_data.iter().filter(|state| {
        if state.name.chars().any(char::is_control) {
            log_warn!("Leaving out {} state {} with an unsafe name", stats.entity, state.id);
            return false;
        }
        true
    })
}

/// Formats `stats` as a `num_pf_states` line followed by `pf_*` lines for each performance level.
///
/// The power stats API does not report times with sub-millisecond precision, so times are whole
/// milliseconds converted to microseconds.
fn format_performance_states(stats: &fpowerstats::Stats) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "num_pf_states: {}", stats.state_residency_data.len());
    for state in &stats.state_residency_data {
        let time_in_state_us = state.total_time_ms.saturating_mul(1000);
        let _ = writeln!(out, "pf_state: {}", state.id);
        let _ = writeln!(out, "pf_entry_count: {}", state.entry_count);
        let _ = writeln!(out, "pf_time_in_state: {time_in_state_us} (us)\n");
    }
    out
}

/// Formats `stats` as an `SSWRP lpb` header followed by `power_state` lines for each power
/// state.
///
/// States whose names contain control characters, such as newlines, are left out, as their names
/// would break the line-based layout.
///
/// The power stats API does not report times with sub-millisecond precision or when a state was
/// last exited, so times are whole milliseconds converted to microseconds and last exit
/// timestamps are 0.
fn format_power_domain_states(stats: &fpowerstats::Stats) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\nSSWRP lpb\n");
    for state in safe_states(stats) {
        let time_in_state_us = state.total_time_ms.saturating_mul(1000);
        let last_entry_us = state.last_entry_timestamp_ms.saturating_mul(1000);
        let _ = writeln!(out, "power_state: {}", state.name);
        let _ = writeln!(out, "entry_count: {}", state.entry_count);
        let _ = writeln!(out, "time_in_state: {time_in_state_us} (us)");
        let _ = writeln!(out, "last_entry_timestamp: {last_entry_us}");
        let _ = writeln!(out, "last_exit_timestamp: 0");
    }
    out.push('\n');
    out
}

/// Formats `stats` as a `power_state` line followed by counts and timestamps for each power
/// state.
///
/// States whose names contain control characters, such as newlines, are left out, as their names
/// would break the line-based layout.
///
/// The power stats API does not report which state is current or when a state was last exited,
/// so there are no current state lines and last exit timestamps are 0.
fn format_platform_power_states(stats: &fpowerstats::Stats) -> String {
    let mut out = String::new();
    for state in safe_states(stats) {
        let last_entry_ticks = state.last_entry_timestamp_ms.saturating_mul(TIMESTAMP_TICKS_PER_MS);
        let _ = writeln!(out, "power_state: {}", state.name);
        let _ = writeln!(out, "entry_count: {}", state.entry_count);
        let _ = writeln!(out, "time_in_state_ms: {}", state.total_time_ms);
        let _ = writeln!(out, "last_entry_timestamp_ticks: {last_entry_ticks}");
        let _ = writeln!(out, "last_exit_timestamp_ticks: 0\n");
    }
    out
}

/// Formats `stats` as a header naming the blocked platform power state (the entity's name after
/// [`POWER_STATE_BLOCKERS_FILE_PREFIX`], in upper case), followed by a `Blocker` record for each
/// state of the entity, which is a blocker of that power state.
///
/// Each blocker's entry count, residency, and last entry timestamp are the number of times it
/// blocked the power state, the time it blocked it for, and when it last started blocking it.
///
/// States whose names contain control characters, such as newlines, are left out, as their names
/// would break the line-based layout.
fn format_power_state_blockers(stats: &fpowerstats::Stats) -> String {
    let power_state =
        stats.entity.strip_prefix(POWER_STATE_BLOCKERS_FILE_PREFIX).unwrap_or(&stats.entity);
    let mut out = String::new();
    // The power stats API does not report which blockers are currently blocking, so unlike the
    // Linux files, there is no current blockers list and no `Currently blocking` lines.
    let _ = writeln!(out, "\n[{}]\n", power_state.to_ascii_uppercase());
    for state in safe_states(stats) {
        let last_blocked_ticks =
            state.last_entry_timestamp_ms.saturating_mul(TIMESTAMP_TICKS_PER_MS);
        let _ = writeln!(out, "Blocker: {}", state.name);
        let _ = writeln!(out, "Blocked Count: {}", state.entry_count);
        let _ = writeln!(out, "Last Blocked Timestamp (ticks): {last_blocked_ticks}");
        // The power stats API reports a residency for every state, so every record has a
        // `Blocked Time (ms)` line, unlike the Linux files, where the records of blockers tracked
        // by the kernel have none.
        let _ = writeln!(out, "Blocked Time (ms): {}\n", state.total_time_ms);
    }
    out
}

/// Formats `stats` as `---`-delimited records of `state`, timestamps, residency, and entry count
/// for each power state.
///
/// States whose names contain control characters, such as newlines, are left out, as their names
/// would break the line-based layout.
///
/// The power stats API does not report when a state was last exited, so last exit timestamps are
/// 0.
fn format_power_state_stats(stats: &fpowerstats::Stats) -> String {
    let mut out = String::new();
    for state in safe_states(stats) {
        let last_entry_ticks = state.last_entry_timestamp_ms.saturating_mul(TIMESTAMP_TICKS_PER_MS);
        let _ = writeln!(out, "---");
        let _ = writeln!(out, "state: {}", state.name);
        let _ = writeln!(out, "last_entry_ts_ticks: {last_entry_ticks}");
        let _ = writeln!(out, "last_exit_ts_ticks: 0");
        let _ = writeln!(out, "total_state_residency_ms: {}", state.total_time_ms);
        let _ = writeln!(out, "last_state_entry_counts: {}", state.entry_count);
    }
    out
}

/// Formats `stats` as a record that starts with `---` and names the clock domain, followed by the
/// entry count, residency, and last entry timestamp of each operating level.
///
/// Operating levels are identified by their state IDs. The power stats API does not report the
/// level a clock domain is at or is moving to, so there are no current or target level lines.
fn format_dvfs_stats(stats: &fpowerstats::Stats) -> String {
    let clock_domain = stats.entity.strip_prefix(DVFS_STATS_ENTITY_PREFIX).unwrap_or(&stats.entity);
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "clock_domain: {clock_domain}");
    let _ = writeln!(out, "per_op_level_stats: ");
    for state in &stats.state_residency_data {
        let last_entry_ticks = state.last_entry_timestamp_ms.saturating_mul(TIMESTAMP_TICKS_PER_MS);
        let _ = writeln!(out, "  - oplevel: {}", state.id);
        let _ = writeln!(out, "    entry_count: {}", state.entry_count);
        let _ = writeln!(out, "    total_residency_ms: {}", state.total_time_ms);
        let _ = writeln!(out, "    last_entry_timestamp_ticks: {last_entry_ticks}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::{ServerEnd, create_sync_proxy};
    use futures::channel::{mpsc, oneshot};
    use futures::future::select;
    use futures::{FutureExt as _, StreamExt};
    use starnix_core::device::kobject::{Device, UEventAction};
    use starnix_core::device::service_watcher::ServiceWatcher;
    use starnix_core::testing::{spawn_kernel_and_run, spawn_kernel_and_run_sync};
    use std::pin::pin;
    use vfs::directory::helper::DirectlyMutable as _;
    use vfs::directory::immutable::Simple;

    fn state(id: i32, entry_count: u32, total_time_ms: u64) -> fpowerstats::StateResidency {
        fpowerstats::StateResidency {
            id,
            name: id.to_string(),
            total_time_ms,
            entry_count,
            last_entry_timestamp_ms: 0,
        }
    }

    fn stats(
        entity: &str,
        state_residency_data: Vec<fpowerstats::StateResidency>,
    ) -> fpowerstats::Stats {
        fpowerstats::Stats { entity: entity.to_string(), state_residency_data }
    }

    /// Spawns a fake provider serving `reports` on `kernel.kthreads`, returning a synchronous proxy
    /// to it.
    fn spawn_provider_server(
        kernel: &Kernel,
        reports: Vec<fpowerstats::Stats>,
    ) -> fpowerstats::DeviceSynchronousProxy {
        let (proxy, server) = create_sync_proxy::<fpowerstats::DeviceMarker>();
        kernel.kthreads.spawn_future(
            move || async move {
                // Convert `server` into a stream inside the future so its channel binds to the
                // `kthreads` executor (`into_stream` panics on a synchronous thread with no
                // executor, and would bind to the caller's thread-local executor on an async
                // thread).
                let mut stream = server.into_stream();
                while let Some(request) = stream.next().await {
                    if let Ok(fpowerstats::DeviceRequest::GetStats { responder }) = request {
                        let _ = responder.send(&reports);
                    }
                }
            },
            "fake_power_stats_provider",
        );
        proxy
    }

    /// Returns a [`PowerStatsProvider`] reporting `entity_names` for tests that only exercise
    /// device registration.
    fn provider_with_entities(
        instance_name: &str,
        entity_names: impl IntoIterator<Item = impl Into<String>>,
    ) -> PowerStatsProvider {
        let (proxy, _) = create_sync_proxy::<fpowerstats::DeviceMarker>();
        PowerStatsProvider::new(instance_name, entity_names, proxy)
    }

    /// Returns a performance state residency file serving `entity` from `provider`.
    fn perf_file(entity: &str, provider: Arc<PowerStatsProvider>) -> ResidencyFile {
        ResidencyFile { entity: entity.to_string(), format: format_performance_states, provider }
    }

    /// Adds residency devices for `provider` in `kernel`.
    fn bind_provider(kernel: &Kernel, provider: PowerStatsProvider) {
        let mut scope = ServiceBindingScope::default();
        add_power_residency_devices(kernel, &Arc::new(provider), &mut scope);
    }

    fn exists(kernel: &Kernel, path: &str) -> bool {
        kernel.device_registry.objects.root.lookup(path.into()).is_some()
    }

    #[::fuchsia::test]
    async fn device_is_added_with_served_entities() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            let prefix = PERF_STATE_FILE_PREFIX;
            bind_provider(
                kernel,
                provider_with_entities(
                    "default",
                    [
                        format!("{prefix}a"),
                        format!("{prefix}b"),
                        PLATFORM_POWER_ENTITY.to_string(),
                        "other".to_string(),
                    ],
                ),
            );

            let device = format!("devices/platform/{RESIDENCY_DEVICE_NAME}");
            assert!(exists(kernel, &device));
            assert!(exists(kernel, &format!("bus/platform/devices/{RESIDENCY_DEVICE_NAME}")));
            assert!(exists(kernel, &format!("{device}/uevent")));
            assert!(exists(kernel, &format!("{device}/{prefix}a")));
            assert!(exists(kernel, &format!("{device}/{prefix}b")));
            assert!(exists(kernel, &format!("{device}/{PLATFORM_POWER_FILE}")));
            assert!(!exists(kernel, &format!("{device}/other")));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn no_device_without_served_entities() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            bind_provider(kernel, provider_with_entities("default", ["other"]));

            assert!(!exists(kernel, &format!("devices/platform/{RESIDENCY_DEVICE_NAME}")));
            assert!(!exists(kernel, &format!("devices/platform/{CAP_SYSFS_DEVICE_NAME}")));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn device_is_added_when_later_provider_reports_served_entities() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            let prefix = PERF_STATE_FILE_PREFIX;
            let device = format!("devices/platform/{RESIDENCY_DEVICE_NAME}");
            assert!(!exists(kernel, &device));

            bind_provider(kernel, provider_with_entities("unserved", ["other"]));
            assert!(!exists(kernel, &device));

            bind_provider(
                kernel,
                provider_with_entities(
                    "served",
                    [format!("{prefix}a"), PLATFORM_POWER_ENTITY.to_string()],
                ),
            );
            assert!(exists(kernel, &device));
            assert!(exists(kernel, &format!("{device}/{prefix}a")));
            assert!(exists(kernel, &format!("{device}/{PLATFORM_POWER_FILE}")));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn only_first_provider_is_served() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            let prefix = PERF_STATE_FILE_PREFIX;
            bind_provider(kernel, provider_with_entities("first", [format!("{prefix}a")]));
            bind_provider(kernel, provider_with_entities("second", [format!("{prefix}b")]));

            let device = format!("devices/platform/{RESIDENCY_DEVICE_NAME}");
            assert!(exists(kernel, &format!("{device}/{prefix}a")));
            assert!(!exists(kernel, &format!("{device}/{prefix}b")));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn each_device_is_added_for_first_provider_serving_it() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            let prefix = PERF_STATE_FILE_PREFIX;
            bind_provider(kernel, provider_with_entities("first", [format!("{prefix}a")]));
            bind_provider(
                kernel,
                provider_with_entities(
                    "second",
                    [format!("{prefix}b"), POWER_STATE_STATS_ENTITY.to_string()],
                ),
            );

            let residency_device = format!("devices/platform/{RESIDENCY_DEVICE_NAME}");
            assert!(exists(kernel, &format!("{residency_device}/{prefix}a")));
            assert!(!exists(kernel, &format!("{residency_device}/{prefix}b")));
            let stats_device = format!("devices/platform/{CAP_SYSFS_DEVICE_NAME}");
            assert!(exists(kernel, &format!("bus/platform/devices/{CAP_SYSFS_DEVICE_NAME}")));
            assert!(exists(kernel, &format!("{stats_device}/{POWER_STATE_STATS_FILE}")));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn read_returns_formatted_residency() {
        spawn_kernel_and_run_sync(|current_task| {
            let entities = [
                stats(
                    "lpcm_a",
                    vec![state(
                        /* id = */ 0, /* entry_count = */ 11,
                        /* total_time_ms = */ 2200,
                    )],
                ),
                stats(
                    "pwrblk_a",
                    vec![state(
                        /* id = */ 0, /* entry_count = */ 5,
                        /* total_time_ms = */ 40,
                    )],
                ),
                stats(
                    PLATFORM_POWER_ENTITY,
                    vec![state(
                        /* id = */ 0, /* entry_count = */ 3,
                        /* total_time_ms = */ 100,
                    )],
                ),
                stats(
                    "blockers_a",
                    vec![state(
                        /* id = */ 0, /* entry_count = */ 2,
                        /* total_time_ms = */ 30,
                    )],
                ),
                stats(
                    POWER_STATE_STATS_ENTITY,
                    vec![state(
                        /* id = */ 0, /* entry_count = */ 6,
                        /* total_time_ms = */ 250,
                    )],
                ),
            ];
            let proxy = spawn_provider_server(current_task.kernel(), entities.to_vec());
            let provider = Arc::new(PowerStatsProvider::new(
                "test",
                entities.iter().map(|stats| stats.entity.as_str()),
                proxy,
            ));

            for entity in &entities {
                let spec = residency_file_spec(&entity.entity).expect("entity is served");
                let file = ResidencyFile {
                    entity: spec.entity,
                    format: spec.format,
                    provider: provider.clone(),
                };
                assert_eq!(
                    &*file.read(current_task).expect("read residency file"),
                    (spec.format)(entity).as_bytes(),
                    "{}",
                    entity.entity
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn read_fails_when_entity_is_no_longer_reported() {
        spawn_kernel_and_run_sync(|current_task| {
            let proxy = spawn_provider_server(current_task.kernel(), vec![stats("b", vec![])]);
            let provider = Arc::new(PowerStatsProvider::new("test", ["a", "b"], proxy));

            assert!(perf_file("b", provider.clone()).read(current_task).is_ok());
            assert_eq!(perf_file("a", provider).read(current_task).map(|_| ()), error!(EIO));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn read_fails_when_provider_is_gone() {
        spawn_kernel_and_run_sync(|current_task| {
            let (proxy, server) = create_sync_proxy::<fpowerstats::DeviceMarker>();
            drop::<ServerEnd<_>>(server);
            let provider = Arc::new(PowerStatsProvider::new("test", ["a"], proxy));
            let file = perf_file("a", provider);

            assert_eq!(file.read(current_task).map(|_| ()), error!(EIO));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn read_fails_when_provider_does_not_respond() {
        spawn_kernel_and_run_sync(|current_task| {
            // Keep `_server` open without servicing requests so `GetStats` times out.
            let (proxy, _server) = create_sync_proxy::<fpowerstats::DeviceMarker>();
            let provider = Arc::new(PowerStatsProvider::new("test", ["a"], proxy));
            let file = perf_file("a", provider);

            assert_eq!(file.read(current_task).map(|_| ()), error!(EIO));
        })
        .await;
    }

    #[::fuchsia::test]
    fn performance_states_are_formatted_per_state() {
        let stats = stats(
            "a",
            vec![
                state(
                    /* id = */ 0, /* entry_count = */ 11, /* total_time_ms = */ 2200,
                ),
                state(/* id = */ 1, /* entry_count = */ 4, /* total_time_ms = */ 7),
            ],
        );

        assert_eq!(
            format_performance_states(&stats),
            "num_pf_states: 2\n\
             pf_state: 0\npf_entry_count: 11\npf_time_in_state: 2200000 (us)\n\n\
             pf_state: 1\npf_entry_count: 4\npf_time_in_state: 7000 (us)\n\n"
        );
    }

    #[::fuchsia::test]
    fn power_domain_states_are_formatted_per_state() {
        let off = fpowerstats::StateResidency {
            name: "STATE_OFF".to_string(),
            last_entry_timestamp_ms: 5,
            ..state(/* id = */ 0, /* entry_count = */ 3, /* total_time_ms = */ 12)
        };
        let on = fpowerstats::StateResidency {
            name: "STATE_ON".to_string(),
            last_entry_timestamp_ms: 9,
            ..state(/* id = */ 1, /* entry_count = */ 4, /* total_time_ms = */ 7)
        };
        let stats = stats("a", vec![off, on]);

        assert_eq!(
            format_power_domain_states(&stats),
            "\nSSWRP lpb\n\n\
             power_state: STATE_OFF\nentry_count: 3\ntime_in_state: 12000 (us)\n\
             last_entry_timestamp: 5000\nlast_exit_timestamp: 0\n\
             power_state: STATE_ON\nentry_count: 4\ntime_in_state: 7000 (us)\n\
             last_entry_timestamp: 9000\nlast_exit_timestamp: 0\n\n"
        );
    }

    #[::fuchsia::test]
    fn platform_power_states_are_formatted_per_state() {
        let active = fpowerstats::StateResidency {
            name: "ACTIVE".to_string(),
            last_entry_timestamp_ms: 2,
            ..state(/* id = */ 0, /* entry_count = */ 3, /* total_time_ms = */ 100)
        };
        let stats = stats(
            "a",
            vec![active, state(/* id = */ 1, /* entry_count = */ 0, /* total_time_ms = */ 0)],
        );

        assert_eq!(
            format_platform_power_states(&stats),
            "power_state: ACTIVE\nentry_count: 3\ntime_in_state_ms: 100\n\
             last_entry_timestamp_ticks: 76800\nlast_exit_timestamp_ticks: 0\n\n\
             power_state: 1\nentry_count: 0\ntime_in_state_ms: 0\n\
             last_entry_timestamp_ticks: 0\nlast_exit_timestamp_ticks: 0\n\n"
        );
    }

    #[::fuchsia::test]
    fn power_state_blockers_are_formatted_per_blocker() {
        let kernel = fpowerstats::StateResidency {
            name: "Kernel blocker".to_string(),
            last_entry_timestamp_ms: 2,
            ..state(/* id = */ 0, /* entry_count = */ 5, /* total_time_ms = */ 0)
        };
        let hardware = fpowerstats::StateResidency {
            name: "Hardware blocker".to_string(),
            last_entry_timestamp_ms: 3,
            ..state(/* id = */ 1, /* entry_count = */ 4, /* total_time_ms = */ 120)
        };
        let stats = stats("blockers_deep_sleep", vec![kernel, hardware]);

        assert_eq!(
            format_power_state_blockers(&stats),
            "\n[DEEP_SLEEP]\n\n\
             Blocker: Kernel blocker\nBlocked Count: 5\n\
             Last Blocked Timestamp (ticks): 76800\nBlocked Time (ms): 0\n\n\
             Blocker: Hardware blocker\nBlocked Count: 4\n\
             Last Blocked Timestamp (ticks): 115200\nBlocked Time (ms): 120\n\n"
        );
    }

    #[::fuchsia::test]
    fn power_state_stats_are_formatted_per_state() {
        let cluster_off = fpowerstats::StateResidency {
            name: "Cluster 0 off".to_string(),
            last_entry_timestamp_ms: 2,
            ..state(/* id = */ 0, /* entry_count = */ 6, /* total_time_ms = */ 250)
        };
        let suspend = fpowerstats::StateResidency {
            name: "Suspend".to_string(),
            ..state(/* id = */ 1, /* entry_count = */ 1, /* total_time_ms = */ 10)
        };
        let stats = stats(POWER_STATE_STATS_ENTITY, vec![cluster_off, suspend]);

        assert_eq!(
            format_power_state_stats(&stats),
            "---\nstate: Cluster 0 off\nlast_entry_ts_ticks: 76800\nlast_exit_ts_ticks: 0\n\
             total_state_residency_ms: 250\nlast_state_entry_counts: 6\n\
             ---\nstate: Suspend\nlast_entry_ts_ticks: 0\nlast_exit_ts_ticks: 0\n\
             total_state_residency_ms: 10\nlast_state_entry_counts: 1\n"
        );
    }

    #[::fuchsia::test]
    fn dvfs_stats_are_formatted_per_level() {
        let fast = fpowerstats::StateResidency {
            last_entry_timestamp_ms: 3,
            ..state(/* id = */ 0, /* entry_count = */ 7, /* total_time_ms = */ 120)
        };
        let stats = stats(
            "cap_dvfs_clk_lit",
            vec![fast, state(/* id = */ 1, /* entry_count = */ 0, /* total_time_ms = */ 0)],
        );

        assert_eq!(
            format_dvfs_stats(&stats),
            "---\nclock_domain: clk_lit\nper_op_level_stats: \n\
             \x20 - oplevel: 0\n    entry_count: 7\n    total_residency_ms: 120\n\
             \x20   last_entry_timestamp_ticks: 115200\n\
             \x20 - oplevel: 1\n    entry_count: 0\n    total_residency_ms: 0\n\
             \x20   last_entry_timestamp_ticks: 0\n"
        );
    }

    #[::fuchsia::test]
    fn residency_with_no_states() {
        let stats = stats("a", vec![]);

        assert_eq!(format_performance_states(&stats), "num_pf_states: 0\n");
        assert_eq!(format_power_domain_states(&stats), "\nSSWRP lpb\n\n\n");
        assert_eq!(format_platform_power_states(&stats), "");
        assert_eq!(format_power_state_stats(&stats), "");
        assert_eq!(format_dvfs_stats(&stats), "---\nclock_domain: a\nper_op_level_stats: \n");
        assert_eq!(format_power_state_blockers(&stats), "\n[A]\n\n");
    }

    #[::fuchsia::test]
    fn states_with_unsafe_names_are_left_out() {
        let unsafe_state = fpowerstats::StateResidency {
            name: "A\nentry_count: 9".to_string(),
            ..state(/* id = */ 0, /* entry_count = */ 1, /* total_time_ms = */ 1)
        };
        let stats = stats(
            "a",
            vec![unsafe_state, state(/* id = */ 1, /* entry_count = */ 2, /* total_time_ms = */ 2)],
        );

        assert_eq!(
            format_power_domain_states(&stats),
            "\nSSWRP lpb\n\n\
             power_state: 1\nentry_count: 2\ntime_in_state: 2000 (us)\n\
             last_entry_timestamp: 0\nlast_exit_timestamp: 0\n\n"
        );
        assert_eq!(
            format_platform_power_states(&stats),
            "power_state: 1\nentry_count: 2\ntime_in_state_ms: 2\n\
             last_entry_timestamp_ticks: 0\nlast_exit_timestamp_ticks: 0\n\n"
        );
        assert_eq!(
            format_power_state_stats(&stats),
            "---\nstate: 1\nlast_entry_ts_ticks: 0\nlast_exit_ts_ticks: 0\n\
             total_state_residency_ms: 2\nlast_state_entry_counts: 2\n"
        );
        assert_eq!(
            format_power_state_blockers(&stats),
            "\n[A]\n\nBlocker: 1\nBlocked Count: 2\n\
             Last Blocked Timestamp (ticks): 0\nBlocked Time (ms): 2\n\n"
        );
    }

    #[::fuchsia::test]
    fn only_served_entities_with_safe_names_are_mapped_to_files() {
        for prefix in
            [PERF_STATE_FILE_PREFIX, POWER_DOMAIN_FILE_PREFIX, POWER_STATE_BLOCKERS_FILE_PREFIX]
        {
            let names = [
                format!("{prefix}a"),
                format!("{prefix}b_1"),
                PLATFORM_POWER_ENTITY.to_string(),
                POWER_STATE_STATS_ENTITY.to_string(),
                "other".to_string(),
                prefix.to_string(),
                format!("{prefix}../x"),
                format!("{prefix}a/b"),
                prefix.to_uppercase() + "A",
                format!("x{prefix}a"),
                format!("{PLATFORM_POWER_ENTITY}_x"),
                format!("{POWER_STATE_STATS_ENTITY}_x"),
            ];

            let served: Vec<_> = names
                .into_iter()
                .filter_map(|name| residency_file_spec(&name).map(|spec| (spec.device, spec.file)))
                .collect();
            assert_eq!(
                served,
                vec![
                    (RESIDENCY_DEVICE_NAME, format!("{prefix}a")),
                    (RESIDENCY_DEVICE_NAME, format!("{prefix}b_1")),
                    (RESIDENCY_DEVICE_NAME, PLATFORM_POWER_FILE.to_string()),
                    (CAP_SYSFS_DEVICE_NAME, POWER_STATE_STATS_FILE.to_string()),
                ]
            );
        }
    }

    #[::fuchsia::test]
    fn dvfs_entities_are_mapped_to_cap_sysfs_files() {
        let names = [
            "cap_dvfs_clk_lit",
            "cap_dvfs_clk_mid0",
            "cap_dvfs_",
            "cap_dvfs_../x",
            "cap_dvfs_a-b",
            "xcap_dvfs_a",
            // DVFS entities of other components are not served under cap_sysfs.
            "dvfs_gpu",
        ];

        let served: Vec<_> = names
            .into_iter()
            .filter_map(|name| residency_file_spec(name).map(|spec| (spec.device, spec.file)))
            .collect();
        assert_eq!(
            served,
            vec![
                (CAP_SYSFS_DEVICE_NAME, "dvfs_stats_clk_lit".to_string()),
                (CAP_SYSFS_DEVICE_NAME, "dvfs_stats_clk_mid0".to_string()),
            ]
        );
    }

    #[::fuchsia::test]
    async fn dsu_devfreq_device_is_added_with_dsu_entity() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            bind_provider(kernel, provider_with_entities("default", [DSU_DVFS_ENTITY]));

            let device = format!("devices/platform/{DSU_DEVFREQ_DEVICE_NAME}");
            assert!(exists(kernel, &format!("bus/platform/devices/{DSU_DEVFREQ_DEVICE_NAME}")));
            assert!(exists(kernel, &format!("{device}/uevent")));
            assert!(exists(
                kernel,
                &format!("{device}/devfreq/{DSU_DEVFREQ_DEVICE_NAME}/available_frequencies")
            ));
            assert!(exists(kernel, &format!("class/devfreq/{DSU_DEVFREQ_DEVICE_NAME}")));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn no_dsu_devfreq_device_without_dsu_entity() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            bind_provider(kernel, provider_with_entities("default", ["cap_dvfs_clk_lit"]));

            assert!(exists(kernel, &format!("devices/platform/{CAP_SYSFS_DEVICE_NAME}")));
            assert!(!exists(kernel, &format!("devices/platform/{DSU_DEVFREQ_DEVICE_NAME}")));

            bind_provider(kernel, provider_with_entities("second", [DSU_DVFS_ENTITY]));
            assert!(!exists(kernel, &format!("devices/platform/{DSU_DEVFREQ_DEVICE_NAME}")));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn dsu_devfreq_device_is_added_once() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            bind_provider(kernel, provider_with_entities("first", [DSU_DVFS_ENTITY]));
            bind_provider(kernel, provider_with_entities("second", [DSU_DVFS_ENTITY]));

            assert!(exists(kernel, &format!("devices/platform/{DSU_DEVFREQ_DEVICE_NAME}")));
        })
        .await;
    }

    #[::fuchsia::test]
    fn dsu_available_frequencies_are_listed_from_slowest() {
        assert!(DSU_AVAILABLE_FREQUENCIES_HZ.is_sorted_by(|a, b| a < b));
        assert_eq!(
            dsu_available_frequencies(),
            "115000000 268000000 400000000 537000000 691000000 768000000 844000000 960000000 \
             1056000000 1132000000 1228000000 1324000000 1420000000 1516000000 1612000000 \
             1728000000 1843000000 1920000000 1996000000 2092000000 2188000000\n"
        );
    }

    #[::fuchsia::test]
    async fn gs_domain_idle_device_is_added_with_dsu_entity() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            bind_provider(kernel, provider_with_entities("default", [DSU_DVFS_ENTITY]));

            let device = format!("devices/platform/{GS_DOMAIN_IDLE_DEVICE_NAME}");
            assert!(exists(kernel, &format!("bus/platform/devices/{GS_DOMAIN_IDLE_DEVICE_NAME}")));
            assert!(exists(kernel, &format!("{device}/uevent")));
            for state_dir in GS_DOMAIN_IDLE_STATES {
                assert!(
                    exists(kernel, &format!("{device}/{state_dir}/{MIN_RESIDENCY_US_FILE}")),
                    "{state_dir}"
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn no_gs_domain_idle_device_without_dsu_entity() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            bind_provider(kernel, provider_with_entities("default", ["cap_dvfs_clk_lit"]));

            assert!(exists(kernel, &format!("devices/platform/{CAP_SYSFS_DEVICE_NAME}")));
            assert!(!exists(kernel, &format!("devices/platform/{GS_DOMAIN_IDLE_DEVICE_NAME}")));

            bind_provider(kernel, provider_with_entities("second", [DSU_DVFS_ENTITY]));
            assert!(!exists(kernel, &format!("devices/platform/{GS_DOMAIN_IDLE_DEVICE_NAME}")));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn gs_domain_idle_device_is_added_once() {
        spawn_kernel_and_run_sync(|current_task| {
            let kernel = current_task.kernel();
            bind_provider(kernel, provider_with_entities("first", [DSU_DVFS_ENTITY]));
            bind_provider(kernel, provider_with_entities("second", [DSU_DVFS_ENTITY]));

            assert!(exists(kernel, &format!("devices/platform/{GS_DOMAIN_IDLE_DEVICE_NAME}")));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn cluster_min_residency_file_read_and_write() {
        assert_eq!(
            format!("{CLUSTER_MIN_RESIDENCY_US}\n").as_bytes(),
            CLUSTER_MIN_RESIDENCY_CONTENTS
        );
        spawn_kernel_and_run_sync(|current_task| {
            assert_eq!(
                &*ClusterMinResidencyFile.read(current_task).expect("read min-residency-us"),
                b"10000\n"
            );

            for valid in [
                b"".as_slice(),
                b"10000\n",
                b"10000",
                b"+10000\n",
                b"0x2710\n",
                b"0X2710\n",
                b"+0x2710\n",
                b"023420\n",
                b"+023420\n",
                b"10000\0",
                b"10000\n\0trailing",
            ] {
                assert_eq!(
                    ClusterMinResidencyFile.write(current_task, valid.to_vec()),
                    Ok(()),
                    "{valid:?}"
                );
            }

            for invalid in [
                b"\0".as_slice(),
                b"\n",
                b"0\n",
                b"010000\n",
                b"08\n",
                b"0x\n",
                b"9999\n",
                b"500000\n",
                b"-10000\n",
                b"++10000\n",
                b" 10000\n",
                b"10000 \n",
                b"10000abc\n",
                b"10000\n\n",
                b"18446744073709551615\n",
            ] {
                assert_eq!(
                    ClusterMinResidencyFile.write(current_task, invalid.to_vec()),
                    error!(EINVAL),
                    "{invalid:?}"
                );
            }

            for out_of_range in [
                b"18446744073709551616\n".as_slice(),
                b"0x10000000000000000\n",
                b"02000000000000000000000\n",
                b"999999999999999999999999999\n",
            ] {
                assert_eq!(
                    ClusterMinResidencyFile.write(current_task, out_of_range.to_vec()),
                    error!(ERANGE),
                    "{out_of_range:?}"
                );
            }

            assert_eq!(
                &*ClusterMinResidencyFile.read(current_task).expect("read min-residency-us"),
                b"10000\n"
            );
        })
        .await;
    }

    fn start_test_service_dir(kernel: &Kernel) -> Arc<Simple> {
        let dir = vfs::directory::immutable::simple();
        ServiceWatcher::watch_dir_for_testing(kernel, fpowerstats::ServiceMarker, dir.clone());
        dir
    }

    fn add_stoppable_provider(
        dir: &Simple,
        name: &str,
        entity_names: impl IntoIterator<Item = impl Into<String>>,
    ) -> oneshot::Sender<()> {
        let entities: Vec<_> = entity_names
            .into_iter()
            .map(|name| fpowerstats::Entity { name: name.into(), states: vec![] })
            .collect();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let stop_rx = stop_rx.shared();
        let instance_dir = vfs::pseudo_directory! {
            "device" => vfs::service::host(move |mut stream: fpowerstats::DeviceRequestStream| {
                let entities = entities.clone();
                let stop_rx = stop_rx.clone();
                async move {
                    let serve_fut = pin!(async move {
                        while let Some(Ok(request)) = stream.next().await {
                            if let fpowerstats::DeviceRequest::GetEntities { responder } = request {
                                let _ = responder.send(&entities);
                            }
                        }
                    });
                    let _ = select(serve_fut, stop_rx).await;
                }
            }),
        };
        dir.add_entry_may_overwrite(name, instance_dir, /* overwrite = */ true)
            .expect("add service instance");
        stop_tx
    }

    async fn collect_uevents(
        uevents: &mut mpsc::UnboundedReceiver<(UEventAction, String)>,
        expected_action: UEventAction,
        count: usize,
    ) -> Vec<String> {
        let mut paths = Vec::with_capacity(count);
        while paths.len() < count {
            let (action, path) = uevents.next().await.expect("device uevent");
            if action == expected_action {
                paths.push(path);
            }
        }
        paths
    }

    #[::fuchsia::test]
    async fn disconnect_removes_platform_and_dsu_devfreq_devices_and_restart_recreates_them() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (uevent_tx, mut uevent_rx) = mpsc::unbounded();
            let listener_key = kernel.device_registry.register_listener(
                move |action, device: Device, _context| {
                    let _ =
                        uevent_tx.unbounded_send((action, device.path_from_depth(0).to_string()));
                },
            );
            init_power_residency_device(kernel);

            let residency_device = format!("devices/platform/{RESIDENCY_DEVICE_NAME}");
            let cap_device = format!("devices/platform/{CAP_SYSFS_DEVICE_NAME}");
            let dsu_device = format!("devices/platform/{DSU_DEVFREQ_DEVICE_NAME}");
            let dsu_devfreq_child = format!("{dsu_device}/devfreq/{DSU_DEVFREQ_DEVICE_NAME}");
            let gs_domain_idle_device = format!("devices/platform/{GS_DOMAIN_IDLE_DEVICE_NAME}");

            let stop_first = add_stoppable_provider(
                &dir,
                "first",
                ["lpcm_a", PLATFORM_POWER_ENTITY, POWER_STATE_STATS_ENTITY, DSU_DVFS_ENTITY],
            );
            let _ = collect_uevents(&mut uevent_rx, UEventAction::Add, 5).await;

            assert!(exists(kernel, &format!("{residency_device}/lpcm_a")));
            assert!(exists(kernel, &format!("{residency_device}/{PLATFORM_POWER_FILE}")));
            assert!(exists(kernel, &format!("{cap_device}/{POWER_STATE_STATS_FILE}")));
            assert!(exists(kernel, &format!("{cap_device}/dvfs_stats_clk_dsu")));
            assert!(exists(kernel, &dsu_device));
            assert!(exists(kernel, &format!("{dsu_devfreq_child}/available_frequencies")));
            assert!(exists(kernel, &format!("class/devfreq/{DSU_DEVFREQ_DEVICE_NAME}")));
            assert!(exists(kernel, &gs_domain_idle_device));
            assert!(exists(kernel, &format!("bus/platform/devices/{GS_DOMAIN_IDLE_DEVICE_NAME}")));

            // Closing the provider channel tears down all 5 devices and removes the DSU devfreq
            // child before its platform parent.
            let _ = stop_first.send(());
            let removed = collect_uevents(&mut uevent_rx, UEventAction::Remove, 5).await;
            let child_idx = removed
                .iter()
                .position(|path| path == &dsu_devfreq_child)
                .expect("DSU devfreq child removed");
            let parent_idx = removed
                .iter()
                .position(|path| path == &dsu_device)
                .expect("DSU platform parent removed");
            assert!(
                child_idx < parent_idx,
                "expected DSU devfreq child to be removed before platform parent: {removed:?}"
            );

            assert!(!exists(kernel, &residency_device));
            assert!(!exists(kernel, &format!("bus/platform/devices/{RESIDENCY_DEVICE_NAME}")));
            assert!(!exists(kernel, &cap_device));
            assert!(!exists(kernel, &format!("bus/platform/devices/{CAP_SYSFS_DEVICE_NAME}")));
            assert!(!exists(kernel, &dsu_device));
            assert!(!exists(kernel, &format!("bus/platform/devices/{DSU_DEVFREQ_DEVICE_NAME}")));
            assert!(!exists(kernel, &format!("class/devfreq/{DSU_DEVFREQ_DEVICE_NAME}")));
            assert!(!exists(kernel, &gs_domain_idle_device));
            assert!(!exists(kernel, &format!("bus/platform/devices/{GS_DOMAIN_IDLE_DEVICE_NAME}")));

            // A restarted provider recreates all 5 devices cleanly.
            let _stop_restarted = add_stoppable_provider(
                &dir,
                "restarted",
                ["lpcm_b", POWER_STATE_STATS_ENTITY, DSU_DVFS_ENTITY],
            );
            let _ = collect_uevents(&mut uevent_rx, UEventAction::Add, 5).await;

            assert!(exists(kernel, &format!("{residency_device}/lpcm_b")));
            assert!(!exists(kernel, &format!("{residency_device}/lpcm_a")));
            assert!(exists(kernel, &format!("{cap_device}/{POWER_STATE_STATS_FILE}")));
            assert!(exists(kernel, &format!("{cap_device}/dvfs_stats_clk_dsu")));
            assert!(exists(kernel, &format!("{dsu_devfreq_child}/available_frequencies")));
            assert!(exists(kernel, &format!("class/devfreq/{DSU_DEVFREQ_DEVICE_NAME}")));
            assert!(exists(kernel, &gs_domain_idle_device));

            kernel.device_registry.unregister_listener(&listener_key);
        })
        .await;
    }
}
