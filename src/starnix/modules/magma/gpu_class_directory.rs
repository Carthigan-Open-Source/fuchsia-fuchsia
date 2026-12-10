// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::anyhow;
use fidl::endpoints::Proxy as _;
use fidl_fuchsia_gpu_magma as fmagma;
use fidl_fuchsia_power_broker as fpbroker;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use fuchsia_component::client::connect_to_protocol;
use futures::channel::mpsc;
use futures::{FutureExt as _, StreamExt as _};
use itertools::Itertools;
use starnix_core::device::service_watcher::ServiceWatcher;
use starnix_core::fs::sysfs::build_device_directory;
use starnix_core::task::{CurrentTask, Kernel, ThreadLockupDetector};
use starnix_core::vfs::FsNodeOps;
use starnix_core::vfs::pseudo::simple_directory::SimpleDirectoryMutator;
use starnix_core::vfs::pseudo::simple_file::{BytesFile, BytesFileOps, parse_unsigned_file};
use starnix_logging::log_warn;
use starnix_sync::{LockDepMutex, MagmaPowerDomainLock};
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::mode;
use starnix_uapi::{errno, error};
use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self as sync_mpsc, RecvTimeoutError, SyncSender};
use zx::Peered as _;

/// Sysfs name of the PowerVR GPU device (`0x34f00000`).
const DEFAULT_GPU_DEVICE_NAME: &str = "34f00000.gpu0";

/// Sysfs name of the GPU runtime PM genpd device (`GPUPowerOn`).
const DEFAULT_GPU_GENPD_DEVICE_NAME: &str = "genpd:0:34f00000.gpu0";

/// Deadline in seconds applied by [`GpuPowerWorker`] to each sysfs command and its backend RPCs.
const FIDL_CALL_TIMEOUT_SECS: u64 = 5;

/// Deadline applied by [`GpuPowerWorker`] to each sysfs command and its backend FIDL RPCs.
const FIDL_CALL_TIMEOUT: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(FIDL_CALL_TIMEOUT_SECS as i64);

/// Defensive bound for syscall threads waiting on a worker reply (strictly greater than
/// `2 * FIDL_CALL_TIMEOUT` in case a writer queues behind an active RPC and joins a coalesced batch).
const COMMAND_REPLY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(FIDL_CALL_TIMEOUT_SECS * 2 + 1);

// TODO(https://fxbug.dev/564595867): Query the operating point frequency table from
// `fuchsia.gpu.magma.PowerElementProvider` once a frequency-table FIDL method is added.
/// 15-state GPU operating point frequency table sorted ascending in Hz (`PF14` .. `PF0`).
const DEFAULT_GPU_AVAILABLE_FREQUENCIES_HZ: &[u64] = &[
    198_000_000,   // PF14
    253_000_000,   // PF13
    300_000_000,   // PF12
    396_000_000,   // PF11 (boot default)
    448_000_000,   // PF10
    512_000_000,   // PF9
    576_000_000,   // PF8  (LAUNCH / EXPENSIVE_RENDERING)
    633_000_000,   // PF7
    691_000_000,   // PF6
    748_000_000,   // PF5
    806_000_000,   // PF4
    864_000_000,   // PF3
    921_000_000,   // PF2
    998_000_000,   // PF1
    1_094_000_000, // PF0
];

const DEFAULT_GPU_FREQ_HZ: u64 = 396_000_000;
const DEFAULT_POLLING_INTERVAL_MS: u64 = 20;

/// Power Broker level when the GPU is powered on and ready for work (`ON_READY_FOR_WORK`).
const GPU_POWER_LEVEL_ON: fpbroker::PowerLevel = 1;

/// Container-provided configuration for GPU sysfs device registration and operating point
/// frequencies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuDeviceConfig {
    /// Linux platform/devfreq sysfs device name (e.g. `"34f00000.gpu0"`).
    pub device_name: String,

    /// Linux runtime PM genpd sysfs device name (e.g. `"genpd:0:34f00000.gpu0"`).
    pub genpd_device_name: String,

    // TODO(https://fxbug.dev/564595867): Query `available_frequencies_hz` from
    // `fuchsia.gpu.magma.PowerElementProvider` once a frequency-table FIDL method is added.
    /// Operating point frequencies sorted ascending in Hz.
    pub available_frequencies_hz: Vec<u64>,

    /// Default / baseline GPU clock frequency in Hz when no floor vote exceeds it.
    pub default_freq_hz: u64,
}

impl Default for GpuDeviceConfig {
    fn default() -> Self {
        Self {
            device_name: DEFAULT_GPU_DEVICE_NAME.to_string(),
            genpd_device_name: DEFAULT_GPU_GENPD_DEVICE_NAME.to_string(),
            available_frequencies_hz: DEFAULT_GPU_AVAILABLE_FREQUENCIES_HZ.to_vec(),
            default_freq_hz: DEFAULT_GPU_FREQ_HZ,
        }
    }
}

impl GpuDeviceConfig {
    fn min_freq_hz(&self) -> u64 {
        self.available_frequencies_hz.first().copied().unwrap_or(self.default_freq_hz)
    }

    fn max_freq_hz(&self) -> u64 {
        self.available_frequencies_hz.last().copied().unwrap_or(self.default_freq_hz)
    }

    /// Snaps a floor vote in Hz up to the smallest GPU operating point `>= hz` (clamped to the
    /// maximum operating point).
    fn snap_min_freq_hz(&self, hz: u64) -> Option<u64> {
        if hz == 0 {
            return None;
        }
        Some(
            self.available_frequencies_hz
                .iter()
                .copied()
                .find(|&opp_hz| opp_hz >= hz)
                .unwrap_or_else(|| self.max_freq_hz()),
        )
    }

    /// Snaps a ceiling vote in Hz down to the highest GPU operating point `<= hz` (or `None` when
    /// `hz == 0` or unconstrained at or above the maximum operating point).
    fn snap_max_freq_hz(&self, hz: u64) -> Option<u64> {
        let max_hz = self.max_freq_hz();
        if hz == 0 || hz >= max_hz {
            return None;
        }
        Some(
            self.available_frequencies_hz
                .iter()
                .rev()
                .copied()
                .find(|&opp_hz| opp_hz <= hz)
                .unwrap_or_else(|| self.min_freq_hz()),
        )
    }
}

/// Threshold separating kHz values (e.g. `396000` / `576000` in kHz-based `powerhint.json`) from
/// Hz values (e.g. `396000000` / `576000000` in Linux `devfreq` and Hz-based `powerhint.json`).
const KHZ_TO_HZ_THRESHOLD: u64 = 10_000_000;

const VOTE_MANAGER_MIN_FREQ_NODES: &[&str] =
    &["powerhint_min_freq", "soft_min_freq", "debug_min_freq"];

const VOTE_MANAGER_MAX_FREQ_NODES: &[&str] =
    &["powerhint_max_freq", "thermal_max_freq", "soft_max_freq", "debug_max_freq"];

fn spawn_power_service_watcher(kernel: &Kernel, domain: &Arc<GpuPowerDomain>) {
    let weak_domain = Arc::downgrade(domain);
    let mut next_provider_id = 1u64;
    let bound = Arc::new(AtomicBool::new(false));
    ServiceWatcher::register_with_prepare(
        kernel,
        fmagma::PowerServiceMarker,
        |service_instance| async move {
            let provider = match service_instance.connect_to_power_element_provider() {
                Ok(provider) => provider,
                Err(err) => {
                    log_warn!("Failed to connect to GPU PowerElementProvider: {err:#}");
                    return None;
                }
            };
            let goals = match call_with_deadline(
                fasync::MonotonicInstant::after(FIDL_CALL_TIMEOUT),
                provider.get_power_goals(),
            )
            .await
            {
                Some(Ok(goals)) => goals,
                Some(Err(err)) => {
                    log_warn!("PowerElementProvider::GetPowerGoals failed: {err:?}");
                    return None;
                }
                None => {
                    log_warn!("PowerElementProvider::GetPowerGoals timed out");
                    return None;
                }
            };
            let power_on_token = goals
                .into_iter()
                .find(|g| g.type_ == Some(fmagma::PowerGoalType::OnReadyForWork))
                .and_then(|g| g.token);
            Some((provider, power_on_token))
        },
        move |_current_task, (provider, power_on_token), scope| {
            // `ServiceWatcher` never re-offers a rejected instance, so any instance published while
            // another is bound remains ignored until a new instance appears after disconnect.
            if bound.load(Ordering::Acquire) {
                return Err(anyhow!("GPU PowerService already bound"));
            }
            let Some(domain) = weak_domain.upgrade() else {
                return Ok(());
            };
            bound.store(true, Ordering::Release);
            let id = next_provider_id;
            next_provider_id += 1;
            scope.monitor_async_channel(provider.clone());
            let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
                id,
                provider,
                power_on_token,
            });
            let weak_for_disconnect = weak_domain.clone();
            let bound_for_disconnect = bound.clone();
            scope.on_disconnect(move |_| {
                if let Some(domain) = weak_for_disconnect.upgrade() {
                    let _ =
                        domain.commands.unbounded_send(WorkerMessage::DisconnectProvider { id });
                }
                bound_for_disconnect.store(false, Ordering::Release);
            });
            Ok(())
        },
    );
}

/// Registers GPU devfreq (`/sys/class/devfreq/<device_name>` and
/// `/sys/devices/platform/<device_name>/devfreq/<device_name>`) and genpd runtime PM
/// (`/sys/devices/<genpd_device_name>/power/control`) sysfs nodes.
pub(crate) fn register_gpu_devices(kernel: &Kernel, config: GpuDeviceConfig) -> Result<(), Errno> {
    let device_name = config.device_name.clone();
    let genpd_device_name = config.genpd_device_name.clone();
    let (domain, worker) = GpuPowerDomain::new(config);
    let registry = &kernel.device_registry;
    let objects = &registry.objects;

    // 1. `/sys/devices/<genpd_device_name>/power/control` (`GPUPowerOn`)
    let domain_for_genpd = domain.clone();
    registry.add_subsystemless_device(
        genpd_device_name.as_str().into(),
        /* parent = */ None,
        move |device, dir| {
            build_device_directory(device, dir);
            build_gpu_power_directory(dir, &domain_for_genpd);
        },
    )?;

    // 2. `/sys/devices/platform/<device_name>` + `/sys/class/devfreq/<device_name>` (`GPUMinFreq`)
    let domain_for_platform = domain.clone();
    let gpu_platform_device = registry.add_bus_device(
        device_name.as_str().into(),
        Some(objects.platform_device()),
        objects.platform_bus(),
        move |device, dir| {
            build_device_directory(device, dir);
            build_gpu_power_directory(dir, &domain_for_platform);
        },
    )?;

    let devfreq_class = objects.get_or_create_class("devfreq".into());
    let domain_for_devfreq = domain.clone();
    registry.add_numberless_device(
        device_name.as_str().into(),
        Some(gpu_platform_device),
        devfreq_class,
        move |device, dir| {
            build_device_directory(device, dir);
            build_gpu_devfreq_directory(dir, &domain_for_devfreq);
        },
    )?;

    kernel.kthreads.spawn_future(move || worker, "gpu_power_worker");
    spawn_power_service_watcher(kernel, &domain);
    Ok(())
}

fn build_gpu_power_directory(dir: &SimpleDirectoryMutator, domain: &Arc<GpuPowerDomain>) {
    dir.subdir("power", 0o755, |dir| {
        dir.entry("control", GpuPowerControlFile::new_node(domain.clone()), mode!(IFREG, 0o644));
        dir.entry(
            "runtime_status",
            GpuRuntimeStatusFile::new_node(domain.clone()),
            mode!(IFREG, 0o444),
        );
    });
}

fn build_gpu_devfreq_directory(dir: &SimpleDirectoryMutator, domain: &Arc<GpuPowerDomain>) {
    dir.entry(
        "available_frequencies",
        BytesFile::new_node(
            (domain.config.available_frequencies_hz.iter().join(" ") + "\n").into_bytes(),
        ),
        mode!(IFREG, 0o444),
    );
    dir.entry("cur_freq", GpuCurFreqFile::new_node(domain.clone()), mode!(IFREG, 0o444));
    dir.entry(
        "min_freq",
        GpuFreqVoteFile::new_node(domain.clone(), FreqBound::Min, "min_freq"),
        mode!(IFREG, 0o644),
    );
    dir.entry(
        "max_freq",
        GpuFreqVoteFile::new_node(domain.clone(), FreqBound::Max, "max_freq"),
        mode!(IFREG, 0o644),
    );
    dir.entry(
        "polling_interval",
        GpuPollingIntervalFile::new_node(domain.clone()),
        mode!(IFREG, 0o644),
    );
    dir.entry("governor", BytesFile::new_node(b"simple_ondemand\n".to_vec()), mode!(IFREG, 0o444));

    dir.subdir("vote_manager", 0o755, |dir| {
        for &voter in VOTE_MANAGER_MIN_FREQ_NODES {
            dir.entry(
                voter,
                GpuFreqVoteFile::new_node(domain.clone(), FreqBound::Min, voter),
                mode!(IFREG, 0o644),
            );
        }
        for &voter in VOTE_MANAGER_MAX_FREQ_NODES {
            dir.entry(
                voter,
                GpuFreqVoteFile::new_node(domain.clone(), FreqBound::Max, voter),
                mode!(IFREG, 0o644),
            );
        }
    });
}

/// Normalizes a GPU frequency input written in either Hz (`>= 10_000_000`, e.g. `396000000`) or
/// kHz (`< 10_000_000`, e.g. `396000` / `576000`) to Hz.
fn normalize_gpu_freq_to_hz(raw_value: u64) -> u64 {
    if raw_value == 0 {
        0
    } else if raw_value < KHZ_TO_HZ_THRESHOLD {
        raw_value.saturating_mul(1_000)
    } else {
        raw_value
    }
}

/// Direction of a GPU frequency constraint, used to share aggregation and FIDL sync logic
/// between floor (`Min`) and ceiling (`Max`) voters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FreqBound {
    /// Minimum GPU frequency floor (`GetClockSpeedLevel` + Power Broker lease).
    Min,
    /// Maximum GPU frequency ceiling (`SetClockLimit` handle).
    Max,
}

impl FreqBound {
    /// Aggregates a set of voter frequencies in Hz according to the bound direction (`max` for
    /// floor, `min` for ceiling), or returns `None` when no votes are present.
    fn aggregate(self, iter: impl Iterator<Item = u64>) -> Option<u64> {
        match self {
            Self::Min => iter.max(),
            Self::Max => iter.min(),
        }
    }

    /// Returns the immutable voter map for this bound from `snapshot`.
    fn votes(self, snapshot: &GpuPowerSnapshot) -> &HashMap<&'static str, u64> {
        match self {
            Self::Min => &snapshot.min_votes,
            Self::Max => &snapshot.max_votes,
        }
    }

    /// Returns the mutable voter map for this bound from `snapshot`.
    fn votes_mut(self, snapshot: &mut GpuPowerSnapshot) -> &mut HashMap<&'static str, u64> {
        match self {
            Self::Min => &mut snapshot.min_votes,
            Self::Max => &mut snapshot.max_votes,
        }
    }

    /// Snaps `hz` to the device's supported OPP table according to the bound direction, returning
    /// `None` when `hz == 0` (clearing the vote), or for `FreqBound::Max` when
    /// `hz >= config.max_freq_hz()`.
    fn snap(self, config: &GpuDeviceConfig, hz: u64) -> Option<u64> {
        match self {
            Self::Min => config.snap_min_freq_hz(hz),
            Self::Max => config.snap_max_freq_hz(hz),
        }
    }

    /// Returns the sysfs readback value in Hz when no voters are active (`0` for `min_freq`,
    /// `max_freq_hz()` for `max_freq`).
    fn default_freq_hz(self, config: &GpuDeviceConfig) -> u64 {
        match self {
            Self::Min => 0,
            Self::Max => config.max_freq_hz(),
        }
    }

    /// Returns the sysfs aggregate node name (`"min_freq"` or `"max_freq"`).
    fn sysfs_node_name(self) -> &'static str {
        match self {
            Self::Min => "min_freq",
            Self::Max => "max_freq",
        }
    }
}

struct PendingWrite<T> {
    value: T,
    reply: SyncSender<Result<(), Errno>>,
    deadline: fasync::MonotonicInstant,
}

type PendingWaiters<T> = Vec<PendingWrite<T>>;

fn reply_waiters<T>(waiters: PendingWaiters<T>, result: Result<(), Errno>) {
    for waiter in waiters {
        let _ = waiter.reply.send(result.clone());
    }
}

fn expire_waiters<T>(waiters: &mut PendingWaiters<T>, now: fasync::MonotonicInstant) {
    waiters.retain(|waiter| {
        if waiter.deadline <= now {
            let _ = waiter.reply.send(error!(ETIMEDOUT));
            false
        } else {
            true
        }
    });
}

type PendingFreqVotes = HashMap<&'static str, PendingWaiters<Option<u64>>>;

enum GpuCommand {
    SetPowerControl(bool),
    UpdateFreqVote { bound: FreqBound, voter: &'static str, snapped_hz: Option<u64> },
}

enum WorkerMessage {
    ConnectProvider {
        id: u64,
        provider: fmagma::PowerElementProviderProxy,
        power_on_token: Option<zx::Event>,
    },
    DisconnectProvider {
        id: u64,
    },
    SysfsWrite {
        command: GpuCommand,
        reply: SyncSender<Result<(), Errno>>,
        deadline: fasync::MonotonicInstant,
    },
}

/// Committed GPU power and frequency votes published for non-blocking sysfs reads.
#[derive(Debug)]
struct GpuPowerSnapshot {
    power_control_on: bool,
    polling_interval_ms: u64,
    min_votes: HashMap<&'static str, u64>,
    max_votes: HashMap<&'static str, u64>,
}

impl Default for GpuPowerSnapshot {
    fn default() -> Self {
        Self {
            power_control_on: false,
            polling_interval_ms: DEFAULT_POLLING_INTERVAL_MS,
            min_votes: HashMap::new(),
            max_votes: HashMap::new(),
        }
    }
}

/// Error returned when requesting a frequency floor lease or ceiling handle from the backend.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum FreqRpcError {
    NotSupported,
    Failed { err: Errno, reset_provider: bool },
}

async fn call_with_deadline<T, F: Future<Output = Result<T, fidl::Error>>>(
    deadline: fasync::MonotonicInstant,
    fut: F,
) -> Option<Result<T, fidl::Error>> {
    fut.map(Some).on_timeout(deadline, || None).await
}

fn map_freq_rpc_result<T>(
    op_name: &str,
    target_hz: u64,
    result: Option<Result<Result<T, i32>, fidl::Error>>,
) -> Result<T, FreqRpcError> {
    match result {
        Some(Ok(Ok(resp))) => Ok(resp),
        Some(Ok(Err(status))) => {
            let zx_status = zx::Status::err_from_raw(status);
            if zx_status == zx::Status::NOT_SUPPORTED {
                Err(FreqRpcError::NotSupported)
            } else {
                log_warn!("{op_name}({target_hz}) returned status {zx_status}");
                // Only timeouts are distinguished (`ETIMEDOUT`) so callers can retry; every other
                // driver failure is reported as `EIO` rather than the fdio mapping, whose
                // `EINVAL`/`ENOTSUP` would blame the written value.
                let err = if zx_status == zx::Status::TIMED_OUT {
                    errno!(ETIMEDOUT)
                } else {
                    errno!(EIO)
                };
                Err(FreqRpcError::Failed { err, reset_provider: false })
            }
        }
        Some(Err(fidl::Error::UnsupportedMethod { .. })) => Err(FreqRpcError::NotSupported),
        Some(Err(err)) => {
            log_warn!("{op_name} transport error: {err:?}");
            Err(FreqRpcError::Failed { err: errno!(EIO), reset_provider: err.is_closed() })
        }
        None => {
            log_warn!("{op_name}({target_hz}) timed out");
            Err(FreqRpcError::Failed { err: errno!(ETIMEDOUT), reset_provider: false })
        }
    }
}

/// Worker-owned state for one frequency bound (`FreqBound::Min` or `FreqBound::Max`).
struct WorkerFreqState {
    applied: Option<(u64, zx::EventPair)>,
    supported: bool,
    sync_on_connect: bool,
}

impl Default for WorkerFreqState {
    fn default() -> Self {
        Self { applied: None, supported: true, sync_on_connect: true }
    }
}

impl WorkerFreqState {
    fn applied_hz(&self) -> Option<u64> {
        self.applied.as_ref().map(|(hz, _)| *hz)
    }

    fn is_live(&self) -> bool {
        self.applied.as_ref().is_some_and(|(_, h)| !h.is_closed().unwrap_or(true))
    }
}

type TopologyConnector = Box<dyn FnMut() -> Option<fpbroker::TopologyProxy> + Send>;

/// Worker state scoped to the currently bound `PowerElementProvider` instance.
struct ConnectedProvider {
    id: u64,
    proxy: fmagma::PowerElementProviderProxy,
    events: fmagma::PowerElementProviderEventStream,
    power_on_token: Option<zx::Event>,
    active_power_lease: Option<zx::EventPair>,
    min_freq: WorkerFreqState,
    max_freq: WorkerFreqState,
    sync_power_on_connect: bool,
}

impl ConnectedProvider {
    fn new(
        id: u64,
        proxy: fmagma::PowerElementProviderProxy,
        power_on_token: Option<zx::Event>,
    ) -> Self {
        Self {
            id,
            events: proxy.take_event_stream(),
            proxy,
            power_on_token,
            active_power_lease: None,
            min_freq: WorkerFreqState::default(),
            max_freq: WorkerFreqState::default(),
            sync_power_on_connect: true,
        }
    }

    fn is_closed(&self) -> bool {
        self.proxy.is_closed()
    }

    fn freq_state(&self, bound: FreqBound) -> &WorkerFreqState {
        match bound {
            FreqBound::Min => &self.min_freq,
            FreqBound::Max => &self.max_freq,
        }
    }

    fn freq_state_mut(&mut self, bound: FreqBound) -> &mut WorkerFreqState {
        match bound {
            FreqBound::Min => &mut self.min_freq,
            FreqBound::Max => &mut self.max_freq,
        }
    }

    fn is_bound_satisfied(&self, bound: FreqBound, effective_hz: Option<u64>) -> bool {
        let state = self.freq_state(bound);
        !state.supported
            || (state.applied_hz() == effective_hz && (effective_hz.is_none() || state.is_live()))
    }
}

/// Single-owner async actor task that serializes all `PowerElementProvider` and Power Broker
/// `Topology` FIDL calls and owns all Zircon lease and clock-limit handles.
struct GpuPowerWorker {
    snapshot: Arc<LockDepMutex<GpuPowerSnapshot, MagmaPowerDomainLock>>,
    provider: Option<ConnectedProvider>,
    topology: Option<fpbroker::TopologyProxy>,
    topology_connector: Option<TopologyConnector>,
    pending_power: PendingWaiters<bool>,
    pending_min: PendingFreqVotes,
    pending_max: PendingFreqVotes,
}

impl GpuPowerWorker {
    fn pending_freq_mut(&mut self, bound: FreqBound) -> &mut PendingFreqVotes {
        match bound {
            FreqBound::Min => &mut self.pending_min,
            FreqBound::Max => &mut self.pending_max,
        }
    }

    fn clear_provider(&mut self) {
        self.provider = None;
    }

    fn ensure_topology(&mut self) -> Option<fpbroker::TopologyProxy> {
        if let Some(ref topology) = self.topology {
            if !topology.is_closed() {
                return Some(topology.clone());
            }
            self.topology = None;
        }
        let connector = self.topology_connector.as_mut()?;
        let proxy = connector()?;
        self.topology = Some(proxy.clone());
        Some(proxy)
    }

    fn handle_message(&mut self, msg: WorkerMessage) {
        match msg {
            WorkerMessage::ConnectProvider { id, provider, power_on_token } => {
                self.provider = Some(ConnectedProvider::new(id, provider, power_on_token));
            }
            WorkerMessage::DisconnectProvider { id } => {
                if self.provider.as_ref().is_some_and(|p| p.id == id) {
                    self.clear_provider();
                }
            }
            WorkerMessage::SysfsWrite { command, reply, deadline } => match command {
                GpuCommand::SetPowerControl(on) => {
                    self.pending_power.push(PendingWrite { value: on, reply, deadline });
                }
                GpuCommand::UpdateFreqVote { bound, voter, snapped_hz } => {
                    self.pending_freq_mut(bound).entry(voter).or_default().push(PendingWrite {
                        value: snapped_hz,
                        reply,
                        deadline,
                    });
                }
            },
        }
    }

    fn expire_all_waiters(&mut self, now: fasync::MonotonicInstant) {
        expire_waiters(&mut self.pending_power, now);
        for pending in [&mut self.pending_max, &mut self.pending_min] {
            pending.retain(|_, waiters| {
                expire_waiters(waiters, now);
                !waiters.is_empty()
            });
        }
    }

    async fn replay_freq_bound(&mut self, bound: FreqBound) -> bool {
        let effective_hz = {
            let snapshot = self.snapshot.lock();
            bound.aggregate(bound.votes(&snapshot).values().copied())
        };
        if effective_hz.is_none() {
            return false;
        }
        let _ = self
            .apply_freq_bound(
                bound,
                effective_hz,
                fasync::MonotonicInstant::after(FIDL_CALL_TIMEOUT),
            )
            .await;
        true
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<WorkerMessage>) {
        loop {
            loop {
                match rx.try_recv() {
                    Ok(msg) => self.handle_message(msg),
                    Err(e) if e.is_closed() => return,
                    Err(_) => break,
                }
            }

            if self.provider.as_ref().is_some_and(ConnectedProvider::is_closed) {
                self.clear_provider();
            }

            self.expire_all_waiters(fasync::MonotonicInstant::now());

            // Apply power-off immediately (local handle drop, no RPC), then apply any pending or
            // offline ceiling before powering on or raising `min_freq` so thermal caps apply first.
            if self.pending_power.last().is_some_and(|w| !w.value) {
                let waiters = std::mem::take(&mut self.pending_power);
                let res = self
                    .handle_set_power_control(
                        /* on = */ false,
                        fasync::MonotonicInstant::after(FIDL_CALL_TIMEOUT),
                    )
                    .await;
                reply_waiters(waiters, res);
                continue;
            }
            if !self.pending_max.is_empty() {
                let pending = std::mem::take(&mut self.pending_max);
                self.process_pending_freq_bound(FreqBound::Max, pending).await;
                continue;
            }
            if let Some(connected) = self.provider.as_mut()
                && connected.max_freq.sync_on_connect
            {
                connected.max_freq.sync_on_connect = false;
                if self.replay_freq_bound(FreqBound::Max).await {
                    continue;
                }
            }
            if !self.pending_power.is_empty() {
                let waiters = std::mem::take(&mut self.pending_power);
                let deadline = waiters
                    .iter()
                    .map(|w| w.deadline)
                    .max()
                    .unwrap_or_else(|| fasync::MonotonicInstant::after(FIDL_CALL_TIMEOUT));
                let res = self.handle_set_power_control(/* on = */ true, deadline).await;
                reply_waiters(waiters, res);
                continue;
            }
            if !self.pending_min.is_empty() {
                let pending = std::mem::take(&mut self.pending_min);
                self.process_pending_freq_bound(FreqBound::Min, pending).await;
                continue;
            }

            // Replay remaining offline votes on provider connect.
            if let Some(connected) = self.provider.as_mut()
                && connected.sync_power_on_connect
            {
                connected.sync_power_on_connect = false;
                if self.snapshot.lock().power_control_on {
                    let _ = self
                        .handle_set_power_control(
                            /* on = */ true,
                            fasync::MonotonicInstant::after(FIDL_CALL_TIMEOUT),
                        )
                        .await;
                    continue;
                }
            }
            if let Some(connected) = self.provider.as_mut()
                && connected.min_freq.sync_on_connect
            {
                connected.min_freq.sync_on_connect = false;
                if self.replay_freq_bound(FreqBound::Min).await {
                    continue;
                }
            }

            let mut next_event = pin!(match self.provider.as_mut() {
                Some(connected) => connected.events.next().fuse(),
                None => futures::future::Fuse::terminated(),
            });

            futures::select_biased! {
                event = next_event => match event {
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        log_warn!("PowerElementProvider event stream error: {err:?}");
                        self.clear_provider();
                    }
                    None => self.clear_provider(),
                },
                msg = rx.next() => match msg {
                    None => break,
                    Some(msg) => self.handle_message(msg),
                },
            }
        }
    }

    async fn process_pending_freq_bound(&mut self, bound: FreqBound, pending: PendingFreqVotes) {
        let (offline_effective_hz, effective_hz) = {
            let snapshot = self.snapshot.lock();
            let votes = bound.votes(&snapshot);
            (
                bound.aggregate(votes.values().copied()),
                bound.aggregate(
                    votes
                        .iter()
                        .filter(|&(&k, _)| !pending.contains_key(k))
                        .map(|(_, &v)| v)
                        .chain(
                            pending
                                .values()
                                .filter_map(|waiters| waiters.last().and_then(|w| w.value)),
                        ),
                ),
            )
        };
        let deadline = pending
            .values()
            .flat_map(|waiters| waiters.iter().map(|w| w.deadline))
            .max()
            .unwrap_or_else(|| fasync::MonotonicInstant::after(FIDL_CALL_TIMEOUT));
        let res = self.apply_freq_bound(bound, effective_hz, deadline).await;
        if let Some(connected) = self.provider.as_mut()
            && (res.is_ok() || effective_hz == offline_effective_hz)
        {
            connected.freq_state_mut(bound).sync_on_connect = false;
        }
        if res.is_ok() {
            let mut snapshot = self.snapshot.lock();
            let votes = bound.votes_mut(&mut snapshot);
            for (&voter, waiters) in &pending {
                match waiters.last().and_then(|w| w.value) {
                    Some(freq_hz) => {
                        votes.insert(voter, freq_hz);
                    }
                    None => {
                        votes.remove(voter);
                    }
                }
            }
        }
        for (_, waiters) in pending {
            reply_waiters(waiters, res.clone());
        }
    }

    async fn acquire_lease(
        &mut self,
        token: zx::Event,
        level: fpbroker::PowerLevel,
        lease_name: &str,
        deadline: fasync::MonotonicInstant,
    ) -> Result<zx::EventPair, Errno> {
        if fasync::MonotonicInstant::now() >= deadline {
            log_warn!("Skipping {} lease: deadline already elapsed", lease_name);
            return error!(ETIMEDOUT);
        }
        let Some(topology) = self.ensure_topology() else {
            return error!(EIO);
        };
        let (client_token, broker_token) = zx::EventPair::create();
        let schema = fpbroker::LeaseSchema {
            lease_token: Some(broker_token),
            lease_name: Some(lease_name.to_string()),
            dependencies: Some(vec![fpbroker::LeaseDependency {
                requires_token: Some(token),
                requires_level: Some(level),
                ..Default::default()
            }]),
            // Return the pending lease immediately so Android Power HAL hints (e.g.
            // DISPLAY_UPDATE_IMMINENT -> GPUPowerOn) do not block NodeLooperThread on
            // cross-process Power Broker -> GPU driver -> google-cpm transitions.
            should_return_pending_lease: Some(true),
            ..Default::default()
        };
        match call_with_deadline(deadline, topology.lease(schema)).await {
            Some(Ok(Ok(()))) => Ok(client_token),
            Some(Ok(Err(err))) => {
                log_warn!("Power Broker rejected GPU lease {}: {:?}", lease_name, err);
                error!(EIO)
            }
            Some(Err(err)) => {
                log_warn!("Transport error leasing {}: {:?}", lease_name, err);
                self.topology = None;
                error!(EIO)
            }
            None => {
                log_warn!("Timed out leasing {}", lease_name);
                self.topology = None;
                error!(ETIMEDOUT)
            }
        }
    }

    async fn handle_set_power_control(
        &mut self,
        on: bool,
        deadline: fasync::MonotonicInstant,
    ) -> Result<(), Errno> {
        let Some(connected) = self.provider.as_mut() else {
            self.snapshot.lock().power_control_on = on;
            return Ok(());
        };
        connected.sync_power_on_connect = false;
        if !on {
            self.snapshot.lock().power_control_on = false;
            connected.active_power_lease = None;
            return Ok(());
        }
        if self.snapshot.lock().power_control_on
            && connected.active_power_lease.as_ref().is_some_and(|h| !h.is_closed().unwrap_or(true))
        {
            return Ok(());
        }
        let dup_token = connected
            .power_on_token
            .as_ref()
            .map(|token| token.duplicate_handle(zx::Rights::SAME_RIGHTS).map_err(|_| errno!(EIO)))
            .transpose()?;
        let lease_result = match dup_token {
            Some(token) => self
                .acquire_lease(token, GPU_POWER_LEVEL_ON, "starnix-gpu-power-on", deadline)
                .await
                .map(Some),
            None => Ok(None),
        };
        match lease_result {
            Ok(maybe_lease) => {
                self.snapshot.lock().power_control_on = true;
                if let Some(connected) = self.provider.as_mut() {
                    connected.active_power_lease = maybe_lease;
                }
                Ok(())
            }
            Err(err) => {
                if let Some(connected) = self.provider.as_mut() {
                    connected.active_power_lease = None;
                }
                Err(err)
            }
        }
    }

    async fn apply_freq_bound(
        &mut self,
        bound: FreqBound,
        effective_hz: Option<u64>,
        deadline: fasync::MonotonicInstant,
    ) -> Result<(), Errno> {
        let Some(connected) = self.provider.as_mut() else {
            return Ok(());
        };
        if connected.is_bound_satisfied(bound, effective_hz) {
            return Ok(());
        }
        let Some(target_hz) = effective_hz else {
            connected.freq_state_mut(bound).applied = None;
            return Ok(());
        };
        let provider = connected.proxy.clone();

        // Acquire the replacement handle before dropping any previous handle so Power Broker
        // transitions directly without a transient off/unthrottled dip.
        match self.request_freq_bound_handle(bound, &provider, target_hz, deadline).await {
            Ok(new_handle) => {
                if let Some(connected) = self.provider.as_mut() {
                    connected.freq_state_mut(bound).applied = Some((target_hz, new_handle));
                }
                Ok(())
            }
            Err(FreqRpcError::NotSupported) => {
                if let Some(connected) = self.provider.as_mut() {
                    let state = connected.freq_state_mut(bound);
                    state.supported = false;
                    state.applied = None;
                }
                Ok(())
            }
            Err(FreqRpcError::Failed { err, reset_provider }) => {
                if reset_provider {
                    self.clear_provider();
                }
                Err(err)
            }
        }
    }

    async fn request_freq_bound_handle(
        &mut self,
        bound: FreqBound,
        provider: &fmagma::PowerElementProviderProxy,
        target_hz: u64,
        deadline: fasync::MonotonicInstant,
    ) -> Result<zx::EventPair, FreqRpcError> {
        match bound {
            FreqBound::Min => {
                let req = fmagma::PowerElementProviderGetClockSpeedLevelRequest {
                    hz: Some(target_hz),
                    allow_max: Some(true),
                    ..Default::default()
                };
                let raw = call_with_deadline(deadline, provider.get_clock_speed_level(&req)).await;
                let resp = map_freq_rpc_result("GetClockSpeedLevel", target_hz, raw)?;
                let (Some(token), Some(level)) = (resp.token, resp.level) else {
                    return Err(FreqRpcError::Failed { err: errno!(EIO), reset_provider: false });
                };
                self.acquire_lease(token, level, "starnix-gpu-min-freq", deadline)
                    .await
                    .map_err(|err| FreqRpcError::Failed { err, reset_provider: false })
            }
            FreqBound::Max => {
                let req = fmagma::PowerElementProviderSetClockLimitRequest {
                    hz: Some(target_hz),
                    ..Default::default()
                };
                let raw = call_with_deadline(deadline, provider.set_clock_limit(&req)).await;
                let resp = map_freq_rpc_result("SetClockLimit", target_hz, raw)?;
                resp.handle
                    .ok_or_else(|| FreqRpcError::Failed { err: errno!(EIO), reset_provider: false })
            }
        }
    }
}

/// Bridges Linux GPU `genpd` runtime PM and `devfreq` sysfs files to Magma's
/// `fuchsia.gpu.magma.PowerElementProvider` and Fuchsia Power Broker
/// (`fuchsia.power.broker.Topology`).
///
/// # Synchronization
///
/// - **Single-owner async worker ([`GpuPowerWorker`])**: After `ServiceWatcher` prepares each
///   `PowerElementProvider` (`GetPowerGoals`) and monitors a cloned proxy for disconnect, a single
///   background `kthreads.spawn_future` task serializes all runtime `PowerElementProvider` and
///   Power Broker `Topology` calls and exclusively owns all goal tokens and active lease /
///   `SetClockLimit` handles, coalescing burst writes via `try_recv()` and clearing provider
///   handles promptly once the provider channel closes (or after any in-flight Power Broker RPC
///   completes or times out).
/// - **Non-blocking read snapshot (`self.snapshot`)**: Sysfs readers (`power/control`,
///   `power/runtime_status`, `min_freq`, `max_freq`, `cur_freq`, `vote_manager/*`) read the last
///   committed votes under `MagmaPowerDomainLock`, which is never held across an `.await` or handle
///   drop.
/// - **Bounded writers**: Sysfs writers enqueue a command with a `sync_channel(1)` reply and wait
///   under `ThreadLockupDetector::pause_tracking()`. Each command's deadline is `FIDL_CALL_TIMEOUT`
///   from enqueue (time spent queued counts); a coalesced batch runs until its latest waiter's
///   deadline, and reconnect replay steps use their own `FIDL_CALL_TIMEOUT`, so a writer waits at
///   most `COMMAND_REPLY_TIMEOUT` (~2 * `FIDL_CALL_TIMEOUT`).
#[derive(Debug)]
struct GpuPowerDomain {
    config: GpuDeviceConfig,
    commands: mpsc::UnboundedSender<WorkerMessage>,
    snapshot: Arc<LockDepMutex<GpuPowerSnapshot, MagmaPowerDomainLock>>,
    now: fn() -> fasync::MonotonicInstant,
}

impl GpuPowerDomain {
    fn new(config: GpuDeviceConfig) -> (Arc<Self>, impl Future<Output = ()> + Send + 'static) {
        // Defer `connect_to_protocol` until `GpuPowerWorker::ensure_topology` runs on the kernel's
        // async executor, since `register_gpu_devices` may be called from a non-executor thread.
        let connector: TopologyConnector = Box::new(|| {
            connect_to_protocol::<fpbroker::TopologyMarker>()
                .inspect_err(|err| log_warn!("Failed to connect to Power Broker Topology: {err:#}"))
                .ok()
        });
        // Use `zx::MonotonicInstant::get()` directly because `enqueue_command` runs on Starnix
        // syscall threads where `fasync::MonotonicInstant::now()` would panic without an executor.
        Self::new_with_parts_and_clock(config, Some(connector), || {
            fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get())
        })
    }

    #[cfg(test)]
    fn new_with_parts(
        config: GpuDeviceConfig,
        topology_connector: Option<TopologyConnector>,
    ) -> (Arc<Self>, impl Future<Output = ()> + Send + 'static) {
        Self::new_with_parts_and_clock(config, topology_connector, fasync::MonotonicInstant::now)
    }

    fn new_with_parts_and_clock(
        config: GpuDeviceConfig,
        topology_connector: Option<TopologyConnector>,
        now: fn() -> fasync::MonotonicInstant,
    ) -> (Arc<Self>, impl Future<Output = ()> + Send + 'static) {
        let (commands, rx) = mpsc::unbounded();
        let snapshot = Arc::new(GpuPowerSnapshot::default().into());
        let domain = Arc::new(Self { config, commands, snapshot: Arc::clone(&snapshot), now });
        let worker = GpuPowerWorker {
            snapshot,
            provider: None,
            topology: None,
            topology_connector,
            pending_power: Vec::new(),
            pending_min: HashMap::new(),
            pending_max: HashMap::new(),
        };
        (domain, worker.run(rx))
    }

    fn enqueue_command(
        &self,
        command: GpuCommand,
    ) -> Result<sync_mpsc::Receiver<Result<(), Errno>>, Errno> {
        let (reply, rx) = sync_mpsc::sync_channel(1);
        let deadline = (self.now)() + FIDL_CALL_TIMEOUT;
        self.commands
            .unbounded_send(WorkerMessage::SysfsWrite { command, reply, deadline })
            .map_err(|_| errno!(EIO))?;
        Ok(rx)
    }

    fn execute_command(&self, command: GpuCommand) -> Result<(), Errno> {
        let rx = self.enqueue_command(command)?;
        // Bounded uninterruptible wait (matching FccCoolingOps); stalled backend calls unblock at
        // `COMMAND_REPLY_TIMEOUT`.
        let _waiting_guard = ThreadLockupDetector::pause_tracking();
        match rx.recv_timeout(COMMAND_REPLY_TIMEOUT) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => error!(ETIMEDOUT),
            Err(RecvTimeoutError::Disconnected) => error!(EIO),
        }
    }

    fn set_power_control(&self, on: bool) -> Result<(), Errno> {
        self.execute_command(GpuCommand::SetPowerControl(on))
    }

    /// Returns whether runtime PM `power/control` is currently `"on"`.
    fn power_control_is_on(&self) -> bool {
        self.snapshot.lock().power_control_on
    }

    /// Records a voter's frequency write (in Hz or kHz, snapped to the OPP table) and synchronizes
    /// the effective bound with the driver / Power Broker.
    fn update_freq_vote(
        &self,
        bound: FreqBound,
        voter: &'static str,
        raw_value: u64,
    ) -> Result<(), Errno> {
        let snapped_hz = bound.snap(&self.config, normalize_gpu_freq_to_hz(raw_value));
        self.execute_command(GpuCommand::UpdateFreqVote { bound, voter, snapped_hz })
    }

    /// Returns the frequency in Hz reported by `voter` (either the aggregated bound for
    /// `min_freq`/`max_freq` or an individual `vote_manager/*` voter's value).
    fn voter_freq_hz(&self, bound: FreqBound, voter: &'static str) -> u64 {
        let default_hz = bound.default_freq_hz(&self.config);
        let snapshot = self.snapshot.lock();
        let votes = bound.votes(&snapshot);
        if voter == bound.sysfs_node_name() {
            bound.aggregate(votes.values().copied()).unwrap_or(default_hz)
        } else {
            votes.get(voter).copied().unwrap_or(default_hz)
        }
    }

    /// Returns the effective current GPU frequency in Hz (`max(min_votes, default)` clamped by
    /// `min(max_votes, max_opp)`).
    fn cur_freq_hz(&self) -> u64 {
        let default_hz = self.config.default_freq_hz;
        let max_hz = self.config.max_freq_hz();
        let snapshot = self.snapshot.lock();
        let floor = snapshot.min_votes.values().copied().max().unwrap_or(default_hz);
        let ceil = snapshot.max_votes.values().copied().min().unwrap_or(max_hz);
        floor.max(default_hz).min(ceil)
    }

    /// Updates the cached `polling_interval` value reported in sysfs.
    fn set_polling_interval_ms(&self, ms: u64) {
        self.snapshot.lock().polling_interval_ms = ms;
    }

    /// Returns the cached `polling_interval` value in milliseconds.
    fn polling_interval_ms(&self) -> u64 {
        self.snapshot.lock().polling_interval_ms
    }
}

struct GpuPowerControlFile {
    domain: Arc<GpuPowerDomain>,
}

impl GpuPowerControlFile {
    fn new_node(domain: Arc<GpuPowerDomain>) -> impl FsNodeOps {
        BytesFile::new_node(Self { domain })
    }
}

impl BytesFileOps for GpuPowerControlFile {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        let s: &[u8] = if self.domain.power_control_is_on() { b"on\n" } else { b"auto\n" };
        Ok(s.into())
    }

    fn write(&self, _current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        let s = std::str::from_utf8(&data).map_err(|_| errno!(EINVAL))?.trim();
        match s {
            "on" => self.domain.set_power_control(true),
            "auto" => self.domain.set_power_control(false),
            _ => error!(EINVAL),
        }
    }
}

struct GpuRuntimeStatusFile {
    domain: Arc<GpuPowerDomain>,
}

impl GpuRuntimeStatusFile {
    fn new_node(domain: Arc<GpuPowerDomain>) -> impl FsNodeOps {
        BytesFile::new_node(Self { domain })
    }
}

impl BytesFileOps for GpuRuntimeStatusFile {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        let s: &[u8] = if self.domain.power_control_is_on() { b"active\n" } else { b"suspended\n" };
        Ok(s.into())
    }
}

/// Sysfs file backing `min_freq`, `max_freq`, and `vote_manager/*` frequency voter nodes.
struct GpuFreqVoteFile {
    domain: Arc<GpuPowerDomain>,
    bound: FreqBound,
    voter: &'static str,
}

impl GpuFreqVoteFile {
    fn new_node(
        domain: Arc<GpuPowerDomain>,
        bound: FreqBound,
        voter: &'static str,
    ) -> impl FsNodeOps {
        BytesFile::new_node(Self { domain, bound, voter })
    }
}

impl BytesFileOps for GpuFreqVoteFile {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        let freq_hz = self.domain.voter_freq_hz(self.bound, self.voter);
        Ok(format!("{freq_hz}\n").into_bytes().into())
    }

    fn write(&self, _current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        let val = parse_unsigned_file::<u64>(&data)?;
        self.domain.update_freq_vote(self.bound, self.voter, val)
    }
}

struct GpuCurFreqFile {
    domain: Arc<GpuPowerDomain>,
}

impl GpuCurFreqFile {
    fn new_node(domain: Arc<GpuPowerDomain>) -> impl FsNodeOps {
        BytesFile::new_node(Self { domain })
    }
}

impl BytesFileOps for GpuCurFreqFile {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(format!("{}\n", self.domain.cur_freq_hz()).into_bytes().into())
    }
}

struct GpuPollingIntervalFile {
    domain: Arc<GpuPowerDomain>,
}

impl GpuPollingIntervalFile {
    fn new_node(domain: Arc<GpuPowerDomain>) -> impl FsNodeOps {
        BytesFile::new_node(Self { domain })
    }
}

impl BytesFileOps for GpuPollingIntervalFile {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(format!("{}\n", self.domain.polling_interval_ms()).into_bytes().into())
    }

    fn write(&self, _current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        let ms = parse_unsigned_file::<u64>(&data)?;
        self.domain.set_polling_interval_ms(ms);
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_types)]
mod tests {
    use super::*;
    use fidl::endpoints::{ClientEnd, ServerEnd, create_endpoints};
    use futures::channel::oneshot;
    use futures::task::Poll;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_sync::Mutex as NonLockDepMutex;
    use std::future::pending;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use vfs::directory::helper::DirectlyMutable as _;

    #[::fuchsia::test]
    async fn sysfs_registers_gpu_devfreq_and_genpd_nodes() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = vfs::directory::immutable::simple();
            ServiceWatcher::watch_dir_for_testing(kernel, fmagma::PowerServiceMarker, dir);
            register_gpu_devices(kernel, GpuDeviceConfig::default())
                .expect("register_gpu_devices");
            let root = &kernel.device_registry.objects.root;

            assert!(root.lookup("devices/genpd:0:34f00000.gpu0/power/control".into()).is_some());
            assert!(
                root.lookup("devices/genpd:0:34f00000.gpu0/power/runtime_status".into()).is_some()
            );
            assert!(root.lookup("class/devfreq/34f00000.gpu0".into()).is_some());
            assert!(root.lookup("bus/platform/devices/34f00000.gpu0".into()).is_some());
            assert!(root.lookup("devices/platform/34f00000.gpu0/power/control".into()).is_some());
            assert!(
                root.lookup(
                    "devices/platform/34f00000.gpu0/devfreq/34f00000.gpu0/vote_manager/powerhint_min_freq"
                        .into()
                )
                .is_some()
            );
            assert!(
                root.lookup("devices/platform/34f00000.gpu0/devfreq/34f00000.gpu0/min_freq".into())
                    .is_some()
            );
            assert!(
                root.lookup("devices/platform/34f00000.gpu0/devfreq/34f00000.gpu0/max_freq".into())
                    .is_some()
            );
            assert!(
                root.lookup("devices/platform/34f00000.gpu0/devfreq/34f00000.gpu0/cur_freq".into())
                    .is_some()
            );
            assert!(
                root.lookup(
                    "devices/platform/34f00000.gpu0/devfreq/34f00000.gpu0/available_frequencies"
                        .into()
                )
                .is_some()
            );
            assert!(
                root.lookup(
                    "devices/platform/34f00000.gpu0/devfreq/34f00000.gpu0/polling_interval".into()
                )
                .is_some()
            );
        })
        .await;
    }

    fn once_topology_connector(client: ClientEnd<fpbroker::TopologyMarker>) -> TopologyConnector {
        let mut slot = Some(client);
        Box::new(move || slot.take().map(ClientEnd::into_proxy))
    }

    fn sequence_topology_connector(
        clients: Vec<ClientEnd<fpbroker::TopologyMarker>>,
    ) -> (TopologyConnector, Arc<AtomicUsize>) {
        let connect_count = Arc::new(AtomicUsize::new(0));
        let count_for_connector = Arc::clone(&connect_count);
        let mut iter = clients.into_iter();
        let connector = Box::new(move || {
            count_for_connector.fetch_add(1, Ordering::Relaxed);
            iter.next().map(ClientEnd::into_proxy)
        });
        (connector, connect_count)
    }

    fn capture_clock_limit_requests(
        scope: &fasync::Scope,
        mut stream: fmagma::PowerElementProviderRequestStream,
    ) -> Arc<NonLockDepMutex<Vec<(u64, fmagma::PowerElementProviderSetClockLimitResponder)>>> {
        let calls = Arc::new(NonLockDepMutex::new(Vec::new()));
        let calls_for_server = Arc::clone(&calls);
        scope.spawn(async move {
            while let Some(Ok(fmagma::PowerElementProviderRequest::SetClockLimit {
                payload,
                responder,
            })) = stream.next().await
            {
                calls_for_server.lock().push((payload.hz.unwrap_or(0), responder));
            }
        });
        calls
    }

    /// Enqueues a no-op `SetPowerControl(true)` write after `power_control_on` is already true to
    /// wait for the worker's currently in-flight RPC and already-queued messages to finish.
    /// Callers must first await the final replay RPC, because `pending_power` preempts unstarted
    /// `sync_*_on_connect` replay steps.
    ///
    /// Uses `enqueue_command` + `fasync::unblock` so calling from inside [`spawn_kernel_and_run`]
    /// never blocks the single-threaded inner executor if a test or regression triggers a backend
    /// RPC.
    async fn flush_worker(domain: &GpuPowerDomain) {
        let rx = domain
            .enqueue_command(GpuCommand::SetPowerControl(/* on = */ true))
            .expect("enqueue flush_worker");
        let res = fasync::unblock(move || rx.recv_timeout(COMMAND_REPLY_TIMEOUT))
            .await
            .expect("flush_worker recv");
        assert_eq!(res, Ok(()));
    }

    fn spawn_retaining_topology(
        scope: &fasync::Scope,
        topology_server: ServerEnd<fpbroker::TopologyMarker>,
    ) -> Arc<NonLockDepMutex<Vec<zx::EventPair>>> {
        let leases = Arc::new(NonLockDepMutex::new(Vec::new()));
        let leases_for_server = Arc::clone(&leases);
        scope.spawn(async move {
            let mut stream = topology_server.into_stream();
            while let Some(Ok(req)) = stream.next().await {
                if let fpbroker::TopologyRequest::Lease { payload, responder } = req {
                    if let Some(token) = payload.lease_token {
                        leases_for_server.lock().push(token);
                    }
                    let _ = responder.send(Ok(()));
                }
            }
        });
        leases
    }

    fn spawn_hold_first_lease_topology(
        scope: &fasync::Scope,
        topology_server: ServerEnd<fpbroker::TopologyMarker>,
    ) -> (
        Arc<NonLockDepMutex<Vec<zx::EventPair>>>,
        Arc<AtomicUsize>,
        Arc<NonLockDepMutex<Option<fpbroker::TopologyLeaseResponder>>>,
    ) {
        let leases = Arc::new(NonLockDepMutex::new(Vec::new()));
        let leases_for_topo = Arc::clone(&leases);
        let lease_calls = Arc::new(AtomicUsize::new(0));
        let lease_calls_for_topo = Arc::clone(&lease_calls);
        let held_lease = Arc::new(NonLockDepMutex::new(None));
        let held_for_topo = Arc::clone(&held_lease);
        scope.spawn(async move {
            let mut stream = topology_server.into_stream();
            while let Some(Ok(fpbroker::TopologyRequest::Lease { payload, responder })) =
                stream.next().await
            {
                let call = lease_calls_for_topo.fetch_add(1, Ordering::SeqCst);
                if let Some(token) = payload.lease_token {
                    leases_for_topo.lock().push(token);
                }
                if call == 0 {
                    *held_for_topo.lock() = Some(responder);
                } else {
                    let _ = responder.send(Ok(()));
                }
            }
        });
        (leases, lease_calls, held_lease)
    }

    fn setup_worker_with_provider(
        scope: &fasync::Scope,
    ) -> (
        Arc<GpuPowerDomain>,
        fmagma::PowerElementProviderRequestStream,
        Arc<NonLockDepMutex<Vec<zx::EventPair>>>,
    ) {
        let (provider_client, provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let leases = spawn_retaining_topology(scope, topology_server);
        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            Some(once_topology_connector(topology_client)),
        );
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: Some(zx::Event::create()),
        });
        (domain, provider_server.into_stream(), leases)
    }

    #[::fuchsia::test]
    fn queued_writes_coalesce_and_share_reply_on_failure() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let (domain, stream, leases) = setup_worker_with_provider(&scope);
        let power_reply =
            domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("power on");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(power_reply.try_recv(), Ok(Ok(())));
        assert_eq!(leases.lock().len(), 1);

        let calls = capture_clock_limit_requests(&scope, stream);

        // Start r0 (921 MHz) in flight, then queue two concurrent writes (r1 = 576 MHz, r2 = 633
        // MHz) on the same bound; r1 and r2 coalesce into one SetClockLimit(576 MHz) RPC.
        let r0 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "debug_max_freq",
                snapped_hz: Some(921_000_000),
            })
            .expect("enqueue r0");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(calls.lock().len(), 1);
        let (hz0, resp0) = calls.lock().remove(0);
        assert_eq!(hz0, 921_000_000);

        let r1 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue r1");
        let r2 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "soft_max_freq",
                snapped_hz: Some(633_000_000),
            })
            .expect("enqueue r2");

        // Complete r0 -> commits 921 MHz; coalesced r1+r2 then run a single RPC for
        // min(576 MHz, 633 MHz) = 576 MHz.
        let (limit_client, limit_server) = zx::EventPair::create();
        let _ = resp0.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
            handle: Some(limit_client),
            actual_hz: Some(921_000_000),
            ..Default::default()
        }));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r0.try_recv(), Ok(Ok(())));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "debug_max_freq"), 921_000_000);

        // Fail the coalesced r1+r2 batch with INTERNAL -> both r1 and r2 receive EIO without
        // committing either vote.
        assert_eq!(calls.lock().len(), 1);
        let (hz12, resp12) = calls.lock().remove(0);
        assert_eq!(hz12, 576_000_000);
        let _ = resp12.send(Err(zx::Status::INTERNAL.into_raw()));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r1.try_recv(), Ok(error!(EIO)));
        assert_eq!(r2.try_recv(), Ok(error!(EIO)));
        assert!(calls.lock().is_empty(), "failed coalesced batch must not be retried per voter");
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "max_freq"), 921_000_000);
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "powerhint_max_freq"), 1_094_000_000);
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "soft_max_freq"), 1_094_000_000);
        assert!(!limit_server.is_closed().unwrap_or(true));
        assert!(!leases.lock()[0].is_closed().unwrap_or(true));
    }

    #[::fuchsia::test]
    fn queued_power_control_and_freq_coalescing_succeed() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let (provider_client, provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();

        let (leases, lease_calls, held_lease_resp) =
            spawn_hold_first_lease_topology(&scope, topology_server);

        let limit_calls = capture_clock_limit_requests(&scope, provider_server.into_stream());
        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            Some(once_topology_connector(topology_client)),
        );
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: Some(zx::Event::create()),
        });

        // Hold the first power-on lease and queue `false` then `true` -> last writer (`true`) wins
        // without issuing a second `Topology::Lease` call, and both queued callers get `Ok(())`.
        let r_on0 = domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("on0");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(lease_calls.load(Ordering::SeqCst), 1);

        let r_off = domain.enqueue_command(GpuCommand::SetPowerControl(false)).expect("off");
        let r_on1 = domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("on1");
        let _ = held_lease_resp.lock().take().expect("held lease resp").send(Ok(()));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r_on0.try_recv(), Ok(Ok(())));
        assert_eq!(r_off.try_recv(), Ok(Ok(())));
        assert_eq!(r_on1.try_recv(), Ok(Ok(())));
        assert!(domain.power_control_is_on());
        assert_eq!(lease_calls.load(Ordering::SeqCst), 1);
        assert_eq!(leases.lock().len(), 1);
        assert!(!leases.lock()[0].is_closed().unwrap_or(true));

        // Next, hold an initial 921 MHz RPC, then queue two writes to `powerhint_max_freq` (448M
        // overwritten by 633M) plus `soft_max_freq` (576M) -> single RPC for min(633M, 576M)=576M,
        // committing each voter's final queued value and returning `Ok(())` to all three waiters.
        let f0 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "debug_max_freq",
                snapped_hz: Some(921_000_000),
            })
            .expect("enqueue f0");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        let (_, f0_resp) = limit_calls.lock().remove(0);

        let f1 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(448_000_000),
            })
            .expect("enqueue f1");
        let f2 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(633_000_000),
            })
            .expect("enqueue f2");
        let f3 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "soft_max_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue f3");

        let (lim0_client, lim0_server) = zx::EventPair::create();
        let _ = f0_resp.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
            handle: Some(lim0_client),
            actual_hz: Some(921_000_000),
            ..Default::default()
        }));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(f0.try_recv(), Ok(Ok(())));
        assert_eq!(limit_calls.lock().len(), 1);
        let (hz_batch, batch_resp) = limit_calls.lock().remove(0);
        assert_eq!(hz_batch, 576_000_000);
        assert!(!lim0_server.is_closed().unwrap_or(true));
        let (lim1_client, lim1_server) = zx::EventPair::create();
        let _ = batch_resp.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
            handle: Some(lim1_client),
            actual_hz: Some(576_000_000),
            ..Default::default()
        }));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(f1.try_recv(), Ok(Ok(())));
        assert_eq!(f2.try_recv(), Ok(Ok(())));
        assert_eq!(f3.try_recv(), Ok(Ok(())));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "powerhint_max_freq"), 633_000_000);
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "soft_max_freq"), 576_000_000);
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "max_freq"), 576_000_000);
        assert!(lim0_server.is_closed().unwrap_or(false));
        assert!(!lim1_server.is_closed().unwrap_or(true));
    }

    #[::fuchsia::test]
    fn out_of_order_expired_coalesced_write_does_not_apply_expired_value() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let (domain, stream, leases) = setup_worker_with_provider(&scope);
        let held_limits = capture_clock_limit_requests(&scope, stream);

        // Prime an active power-on lease so surviving `SetPowerControl(false)` visibly drops it.
        let pwr_init = domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("pwr on");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(pwr_init.try_recv(), Ok(Ok(())));
        assert_eq!(leases.lock().len(), 1);

        // Hold an initial frequency RPC while queueing two writes to the same voter with reversed
        // deadlines: `live` (576 MHz, later deadline) is queued before `expired` (448 MHz, earlier).
        let r0 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "debug_max_freq",
                snapped_hz: Some(921_000_000),
            })
            .expect("enqueue r0");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        let (_, resp0) = held_limits.lock().remove(0);

        let now = exec.now();
        let (live_tx, live_rx) = sync_mpsc::sync_channel(1);
        let (exp_tx, exp_rx) = sync_mpsc::sync_channel(1);
        let _ = domain.commands.unbounded_send(WorkerMessage::SysfsWrite {
            command: GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(576_000_000),
            },
            reply: live_tx,
            deadline: now + zx::MonotonicDuration::from_seconds(5),
        });
        let _ = domain.commands.unbounded_send(WorkerMessage::SysfsWrite {
            command: GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(448_000_000),
            },
            reply: exp_tx,
            deadline: now + zx::MonotonicDuration::from_seconds(1),
        });

        // Also queue out-of-order `SetPowerControl` writes behind `r0`: `false` (later deadline)
        // followed by `true` (earlier deadline).
        let (pwr_live_tx, pwr_live_rx) = sync_mpsc::sync_channel(1);
        let (pwr_exp_tx, pwr_exp_rx) = sync_mpsc::sync_channel(1);
        let _ = domain.commands.unbounded_send(WorkerMessage::SysfsWrite {
            command: GpuCommand::SetPowerControl(false),
            reply: pwr_live_tx,
            deadline: now + zx::MonotonicDuration::from_seconds(5),
        });
        let _ = domain.commands.unbounded_send(WorkerMessage::SysfsWrite {
            command: GpuCommand::SetPowerControl(true),
            reply: pwr_exp_tx,
            deadline: now + zx::MonotonicDuration::from_seconds(1),
        });

        // Advance past the 1s deadlines and complete `r0`: expired values must be discarded cleanly
        // so only `false` (no lease) and `576 MHz` are applied for the surviving waiters.
        exec.set_fake_time(now + zx::MonotonicDuration::from_seconds(2));
        let (lim0_client, _lim0_server) = zx::EventPair::create();
        let _ = resp0.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
            handle: Some(lim0_client),
            actual_hz: Some(921_000_000),
            ..Default::default()
        }));
        let _ = exec.run_until_stalled(&mut pending::<()>());

        assert_eq!(r0.try_recv(), Ok(Ok(())));
        assert_eq!(pwr_exp_rx.try_recv(), Ok(error!(ETIMEDOUT)));
        assert_eq!(pwr_live_rx.try_recv(), Ok(Ok(())));
        assert!(!domain.power_control_is_on());
        assert_eq!(leases.lock().len(), 1);
        assert!(leases.lock()[0].is_closed().unwrap_or(false));

        assert_eq!(exp_rx.try_recv(), Ok(error!(ETIMEDOUT)));
        assert_eq!(held_limits.lock().len(), 1);
        let (hz1, resp1) = held_limits.lock().remove(0);
        assert_eq!(hz1, 576_000_000);
        let (lim1_client, _lim1_server) = zx::EventPair::create();
        let _ = resp1.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
            handle: Some(lim1_client),
            actual_hz: Some(576_000_000),
            ..Default::default()
        }));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(live_rx.try_recv(), Ok(Ok(())));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "powerhint_max_freq"), 576_000_000);
    }

    #[::fuchsia::test]
    fn map_freq_rpc_result_maps_every_branch() {
        let mut exec = fasync::TestExecutor::new();
        let (closed_client, closed_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        drop(closed_server);
        let closed_err = exec
            .run_singlethreaded(closed_client.into_proxy().set_clock_limit(&Default::default()))
            .unwrap_err();
        let raw_err = |s: zx::Status| Some(Ok(Err::<(), i32>(s.into_raw())));

        let cases: Vec<(Option<Result<Result<(), i32>, fidl::Error>>, Result<(), FreqRpcError>)> = vec![
            (Some(Ok(Ok(()))), Ok(())),
            (raw_err(zx::Status::NOT_SUPPORTED), Err(FreqRpcError::NotSupported)),
            (
                raw_err(zx::Status::TIMED_OUT),
                Err(FreqRpcError::Failed { err: errno!(ETIMEDOUT), reset_provider: false }),
            ),
            (
                raw_err(zx::Status::INVALID_ARGS),
                Err(FreqRpcError::Failed { err: errno!(EIO), reset_provider: false }),
            ),
            (
                raw_err(zx::Status::INTERNAL),
                Err(FreqRpcError::Failed { err: errno!(EIO), reset_provider: false }),
            ),
            (
                Some(Err(fidl::Error::UnsupportedMethod {
                    method_name: "GetClockSpeedLevel",
                    protocol_name: "fuchsia.gpu.magma.PowerElementProvider",
                })),
                Err(FreqRpcError::NotSupported),
            ),
            (
                Some(Err(fidl::Error::InvalidHeader)),
                Err(FreqRpcError::Failed { err: errno!(EIO), reset_provider: false }),
            ),
            (
                Some(Err(closed_err)),
                Err(FreqRpcError::Failed { err: errno!(EIO), reset_provider: true }),
            ),
            (None, Err(FreqRpcError::Failed { err: errno!(ETIMEDOUT), reset_provider: false })),
        ];
        for (idx, (input, expected)) in cases.into_iter().enumerate() {
            assert_eq!(map_freq_rpc_result("Op", 1, input), expected, "case {idx}");
        }
    }

    #[::fuchsia::test]
    fn partial_waiter_expiration_does_not_commit_expired_voter() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let (domain, stream, _leases) = setup_worker_with_provider(&scope);
        let held_limits = capture_clock_limit_requests(&scope, stream);

        // Start a SetClockLimit(633 MHz) in flight at t=0 (deadline t=5s).
        let r0 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "debug_max_freq",
                snapped_hz: Some(633_000_000),
            })
            .expect("enqueue r0");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(held_limits.lock().len(), 1);
        let (_, resp0) = held_limits.lock().remove(0);

        // Queue voter A (448 MHz) with an earlier deadline (t+2s) and voter B (921 MHz, t+5s).
        let (exp_tx, r_expired) = sync_mpsc::sync_channel(1);
        let _ = domain.commands.unbounded_send(WorkerMessage::SysfsWrite {
            command: GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(448_000_000),
            },
            reply: exp_tx,
            deadline: exec.now() + zx::MonotonicDuration::from_seconds(2),
        });
        let r_live = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "soft_max_freq",
                snapped_hz: Some(921_000_000),
            })
            .expect("enqueue r_live");

        // Advance to t=3s (past r_expired's t+2s deadline, well before r0 and r_live at t+5s),
        // then complete r0 -> worker expires r_expired and applies only r_live.
        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(3));
        let (limit_client, _limit_server) = zx::EventPair::create();
        let _ = resp0.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
            handle: Some(limit_client),
            actual_hz: Some(633_000_000),
            ..Default::default()
        }));
        let _ = exec.run_until_stalled(&mut pending::<()>());

        assert_eq!(r0.try_recv(), Ok(Ok(())));
        assert_eq!(r_expired.try_recv(), Ok(error!(ETIMEDOUT)));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "powerhint_max_freq"), 1_094_000_000);

        // No RPC is sent because `min(debug_max=633M, soft_max=921M) = 633M` leaves
        // `is_bound_satisfied` true (and expired `powerhint_max_freq` at 448M was dropped).
        assert!(held_limits.lock().is_empty());
        assert_eq!(r_live.try_recv(), Ok(Ok(())));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "soft_max_freq"), 921_000_000);
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "max_freq"), 633_000_000);
    }

    #[::fuchsia::test]
    fn hung_set_clock_limit_times_out_drains_late_reply_and_preserves_provider() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let (domain, mut stream, leases) = setup_worker_with_provider(&scope);
        let power_reply =
            domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("power on");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(power_reply.try_recv(), Ok(Ok(())));
        assert_eq!(leases.lock().len(), 1);

        let held = Arc::new(NonLockDepMutex::new(Vec::new()));
        let held_for_server = Arc::clone(&held);
        let ok_calls = Arc::new(AtomicU64::new(0));
        let ok_for_server = Arc::clone(&ok_calls);
        scope.spawn(async move {
            while let Some(Ok(fmagma::PowerElementProviderRequest::SetClockLimit {
                payload,
                responder,
            })) = stream.next().await
            {
                if payload.hz == Some(921_000_000) {
                    held_for_server.lock().push(responder);
                } else {
                    ok_for_server.fetch_add(1, Ordering::SeqCst);
                    let (limit_client, _limit_server) = zx::EventPair::create();
                    let _ = responder.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
                        handle: Some(limit_client),
                        actual_hz: payload.hz,
                        ..Default::default()
                    }));
                }
            }
        });

        let reply1 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(921_000_000),
            })
            .expect("enqueue");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(held.lock().len(), 1);

        exec.set_fake_time(exec.now() + FIDL_CALL_TIMEOUT);
        exec.wake_expired_timers();
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(reply1.try_recv(), Ok(error!(ETIMEDOUT)));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "powerhint_max_freq"), 1_094_000_000);
        assert!(!leases.lock()[0].is_closed().unwrap_or(true));

        // Late reply is dropped immediately and the provider remains usable.
        let responder = held.lock().pop().expect("held responder");
        let (late_client, late_server) = zx::EventPair::create();
        let _ = responder.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
            handle: Some(late_client),
            actual_hz: Some(921_000_000),
            ..Default::default()
        }));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert!(late_server.is_closed().unwrap_or(false));

        let follow_up = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue follow-up");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(follow_up.try_recv(), Ok(Ok(())));
        assert_eq!(ok_calls.load(Ordering::SeqCst), 1);
    }

    #[::fuchsia::test]
    fn get_clock_speed_level_and_lease_share_single_fidl_timeout() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (provider_client, provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let scope = fasync::Scope::new();

        let held_lease = Arc::new(NonLockDepMutex::new(Vec::new()));
        let held_lease_for_server = Arc::clone(&held_lease);
        scope.spawn(async move {
            let mut stream = topology_server.into_stream();
            while let Some(Ok(fpbroker::TopologyRequest::Lease { responder, .. })) =
                stream.next().await
            {
                held_lease_for_server.lock().push(responder);
            }
        });

        let held_speed = Arc::new(NonLockDepMutex::new(Vec::new()));
        let held_speed_for_server = Arc::clone(&held_speed);
        scope.spawn(async move {
            let mut stream = provider_server.into_stream();
            while let Some(Ok(fmagma::PowerElementProviderRequest::GetClockSpeedLevel {
                responder,
                ..
            })) = stream.next().await
            {
                held_speed_for_server.lock().push(responder);
            }
        });

        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            Some(once_topology_connector(topology_client)),
        );
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: None,
        });

        let reply = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Min,
                voter: "powerhint_min_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(held_speed.lock().len(), 1);

        // Advance 3s during GetClockSpeedLevel, then reply; Topology::Lease only has 2s left
        // before the shared 5s FIDL_CALL_TIMEOUT expires.
        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(3));
        let speed_resp = held_speed.lock().pop().expect("speed resp");
        let _ = speed_resp.send(Ok(fmagma::PowerElementProviderGetClockSpeedLevelResponse {
            token: Some(zx::Event::create()),
            level: Some(2),
            ..Default::default()
        }));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(held_lease.lock().len(), 1);

        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(2));
        exec.wake_expired_timers();
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(reply.try_recv(), Ok(error!(ETIMEDOUT)));
        assert_eq!(domain.voter_freq_hz(FreqBound::Min, "powerhint_min_freq"), 0);
    }

    #[::fuchsia::test]
    fn expired_get_clock_speed_level_skips_topology_lease() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (provider_client, provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let scope = fasync::Scope::new();
        let (connector, connect_count) = sequence_topology_connector(vec![topology_client]);

        let leases = Arc::new(NonLockDepMutex::new(Vec::new()));
        let leases_for_server = Arc::clone(&leases);
        scope.spawn(async move {
            let mut stream = topology_server.into_stream();
            while let Some(Ok(fpbroker::TopologyRequest::Lease { payload, responder })) =
                stream.next().await
            {
                leases_for_server
                    .lock()
                    .push((payload.lease_name.unwrap_or_default(), payload.lease_token));
                let _ = responder.send(Ok(()));
            }
        });

        let held_speed = Arc::new(NonLockDepMutex::new(Vec::new()));
        let held_speed_for_server = Arc::clone(&held_speed);
        scope.spawn(async move {
            let mut stream = provider_server.into_stream();
            while let Some(Ok(fmagma::PowerElementProviderRequest::GetClockSpeedLevel {
                responder,
                ..
            })) = stream.next().await
            {
                held_speed_for_server.lock().push(responder);
            }
        });

        let (domain, worker) =
            GpuPowerDomain::new_with_parts(GpuDeviceConfig::default(), Some(connector));
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: Some(zx::Event::create()),
        });

        // Prime `self.topology` with an initial power-on lease so any unnecessary topology reset
        // is observable via `connect_count`.
        let power_reply =
            domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("power on");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(power_reply.try_recv(), Ok(Ok(())));
        assert_eq!(connect_count.load(Ordering::Relaxed), 1);
        leases.lock().clear();

        let min_reply = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Min,
                voter: "powerhint_min_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue min");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(held_speed.lock().len(), 1);

        // Advance past the full `FIDL_CALL_TIMEOUT` without waking the timer, then reply;
        // `acquire_lease` sees the elapsed deadline and returns ETIMEDOUT without calling `Lease`.
        exec.set_fake_time(exec.now() + FIDL_CALL_TIMEOUT);
        let speed_resp = held_speed.lock().pop().expect("speed resp");
        let _ = speed_resp.send(Ok(fmagma::PowerElementProviderGetClockSpeedLevelResponse {
            token: Some(zx::Event::create()),
            level: Some(2),
            ..Default::default()
        }));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(min_reply.try_recv(), Ok(error!(ETIMEDOUT)));
        assert!(leases.lock().is_empty());
        assert_eq!(domain.voter_freq_hz(FreqBound::Min, "powerhint_min_freq"), 0);
        // Issue a follow-up lease (the initial handle was cleared above) so an unnecessary
        // `self.topology = None` reset would invoke the 1-element connector again and fail.
        let retry_power =
            domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("retry power on");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(retry_power.try_recv(), Ok(Ok(())));
        assert_eq!(leases.lock().len(), 1);
        assert_eq!(connect_count.load(Ordering::Relaxed), 1);
    }

    #[::fuchsia::test]
    fn stale_freq_handles_reacquire_when_bound_unchanged() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (provider_client, provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let scope = fasync::Scope::new();
        let leases = spawn_retaining_topology(&scope, topology_server);
        let limits = Arc::new(NonLockDepMutex::new(Vec::new()));
        let limits_for_server = Arc::clone(&limits);
        let speed_calls = Arc::new(AtomicU64::new(0));
        let speed_for_server = Arc::clone(&speed_calls);
        let limit_calls = Arc::new(AtomicU64::new(0));
        let limit_for_server = Arc::clone(&limit_calls);

        scope.spawn(async move {
            let mut stream = provider_server.into_stream();
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    fmagma::PowerElementProviderRequest::GetClockSpeedLevel {
                        responder, ..
                    } => {
                        speed_for_server.fetch_add(1, Ordering::SeqCst);
                        let _ = responder.send(Ok(
                            fmagma::PowerElementProviderGetClockSpeedLevelResponse {
                                token: Some(zx::Event::create()),
                                level: Some(2),
                                ..Default::default()
                            },
                        ));
                    }
                    fmagma::PowerElementProviderRequest::SetClockLimit { payload, responder } => {
                        limit_for_server.fetch_add(1, Ordering::SeqCst);
                        let (limit_client, limit_server) = zx::EventPair::create();
                        limits_for_server.lock().push(limit_server);
                        let _ =
                            responder.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
                                handle: Some(limit_client),
                                actual_hz: payload.hz,
                                ..Default::default()
                            }));
                    }
                    _ => {}
                }
            }
        });

        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            Some(once_topology_connector(topology_client)),
        );
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: None,
        });

        let min_reply = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Min,
                voter: "powerhint_min_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue min");
        let max_reply = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(921_000_000),
            })
            .expect("enqueue max");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(min_reply.try_recv(), Ok(Ok(())));
        assert_eq!(max_reply.try_recv(), Ok(Ok(())));
        assert_eq!(leases.lock().len(), 1);
        assert_eq!(limits.lock().len(), 1);

        // Drop the server-side handles while keeping both `provider` and `topology` open; repeating
        // the same Min and Max votes must see `is_live() == false` and re-acquire live handles.
        leases.lock().clear();
        limits.lock().clear();

        let min_repeat = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Min,
                voter: "soft_min_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue min repeat");
        let max_repeat = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "soft_max_freq",
                snapped_hz: Some(921_000_000),
            })
            .expect("enqueue max repeat");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(min_repeat.try_recv(), Ok(Ok(())));
        assert_eq!(max_repeat.try_recv(), Ok(Ok(())));
        assert_eq!(speed_calls.load(Ordering::SeqCst), 2);
        assert_eq!(limit_calls.load(Ordering::SeqCst), 2);
        assert_eq!(leases.lock().len(), 1);
        assert_eq!(limits.lock().len(), 1);
        assert!(!leases.lock()[0].is_closed().unwrap_or(true));
        assert!(!limits.lock()[0].is_closed().unwrap_or(true));
    }

    #[::fuchsia::test]
    fn unsupported_method_latches_and_resets_on_new_provider() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let (unsupported_client, unsupported_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let leases = spawn_retaining_topology(&scope, topology_server);

        let unknown_calls = Arc::new(AtomicU64::new(0));
        let unknown_for_server = Arc::clone(&unknown_calls);
        scope.spawn(async move {
            // Serve `unsupported_server` intentionally as `TopologyMarker` so FIDL emits
            // `_UnknownMethod` framework replies on flexible `GetClockSpeedLevel` and
            // `SetClockLimit` calls.
            let mut stream =
                ServerEnd::<fpbroker::TopologyMarker>::new(unsupported_server.into_channel())
                    .into_stream();
            while let Some(Ok(req)) = stream.next().await {
                if matches!(req, fpbroker::TopologyRequest::_UnknownMethod { .. }) {
                    unknown_for_server.fetch_add(1, Ordering::SeqCst);
                }
            }
        });

        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            Some(once_topology_connector(topology_client)),
        );
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: unsupported_client.into_proxy(),
            power_on_token: None,
        });

        let r1 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(921_000_000),
            })
            .expect("enqueue r1");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r1.try_recv(), Ok(Ok(())));
        assert_eq!(unknown_calls.load(Ordering::SeqCst), 1);

        let r2 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(396_000_000),
            })
            .expect("enqueue r2");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r2.try_recv(), Ok(Ok(())));
        assert_eq!(unknown_calls.load(Ordering::SeqCst), 1);

        let r3 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Min,
                voter: "powerhint_min_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue r3");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r3.try_recv(), Ok(Ok(())));
        assert_eq!(unknown_calls.load(Ordering::SeqCst), 2);

        let r4 = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Min,
                voter: "powerhint_min_freq",
                snapped_hz: Some(633_000_000),
            })
            .expect("enqueue r4");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r4.try_recv(), Ok(Ok(())));
        assert_eq!(unknown_calls.load(Ordering::SeqCst), 2);

        // Connecting a new provider resets `supported = true` for both bounds and replays the
        // active votes.
        let (p2_client, p2_server) = create_endpoints::<fmagma::PowerElementProviderMarker>();
        let p2_limit_calls = Arc::new(NonLockDepMutex::new(Vec::new()));
        let p2_limit_for_server = Arc::clone(&p2_limit_calls);
        let p2_speed_calls = Arc::new(NonLockDepMutex::new(Vec::new()));
        let p2_speed_for_server = Arc::clone(&p2_speed_calls);
        scope.spawn(async move {
            let mut stream = p2_server.into_stream();
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    fmagma::PowerElementProviderRequest::SetClockLimit { payload, responder } => {
                        p2_limit_for_server.lock().push(payload.hz.unwrap_or(0));
                        let (limit_client, _limit_server) = zx::EventPair::create();
                        let _ =
                            responder.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
                                handle: Some(limit_client),
                                actual_hz: payload.hz,
                                ..Default::default()
                            }));
                    }
                    fmagma::PowerElementProviderRequest::GetClockSpeedLevel {
                        payload,
                        responder,
                    } => {
                        p2_speed_for_server.lock().push(payload.hz.unwrap_or(0));
                        let _ = responder.send(Ok(
                            fmagma::PowerElementProviderGetClockSpeedLevelResponse {
                                token: Some(zx::Event::create()),
                                level: Some(2),
                                ..Default::default()
                            },
                        ));
                    }
                    _ => {}
                }
            }
        });
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 2,
            provider: p2_client.into_proxy(),
            power_on_token: None,
        });
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(p2_limit_calls.lock().as_slice(), &[396_000_000]);
        assert_eq!(p2_speed_calls.lock().as_slice(), &[633_000_000]);
        assert_eq!(leases.lock().len(), 1);
    }

    #[::fuchsia::test]
    fn lease_rejection_returns_eio() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (provider_client, provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let (spare_client, _spare_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let (connector, connect_count) =
            sequence_topology_connector(vec![topology_client, spare_client]);
        let lease_calls = Arc::new(AtomicUsize::new(0));
        let lease_calls_for_server = Arc::clone(&lease_calls);
        let scope = fasync::Scope::new();

        scope.spawn(async move {
            let mut stream = topology_server.into_stream();
            while let Some(Ok(fpbroker::TopologyRequest::Lease { responder, .. })) =
                stream.next().await
            {
                lease_calls_for_server.fetch_add(1, Ordering::SeqCst);
                let _ = responder.send(Err(fpbroker::LeaseError::Internal));
            }
        });
        scope.spawn(async move {
            let mut stream = provider_server.into_stream();
            while let Some(Ok(fmagma::PowerElementProviderRequest::GetClockSpeedLevel {
                responder,
                ..
            })) = stream.next().await
            {
                let _ =
                    responder.send(Ok(fmagma::PowerElementProviderGetClockSpeedLevelResponse {
                        token: Some(zx::Event::create()),
                        level: Some(2),
                        ..Default::default()
                    }));
            }
        });

        let (domain, worker) =
            GpuPowerDomain::new_with_parts(GpuDeviceConfig::default(), Some(connector));
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: Some(zx::Event::create()),
        });

        let power_reply =
            domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("enqueue power_reply");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(power_reply.try_recv(), Ok(error!(EIO)));
        assert!(!domain.power_control_is_on());

        let min_reply = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Min,
                voter: "powerhint_min_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue min");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(min_reply.try_recv(), Ok(error!(EIO)));
        assert_eq!(domain.voter_freq_hz(FreqBound::Min, "powerhint_min_freq"), 0);
        // Rejections must keep the cached `Topology` proxy and still reach Power Broker.
        assert_eq!(lease_calls.load(Ordering::SeqCst), 2);
        assert_eq!(connect_count.load(Ordering::Relaxed), 1);
    }

    fn setup_provider_with_power_and_bounds(
        exec: &mut fasync::TestExecutor,
        scope: &fasync::Scope,
        server_scope: &fasync::Scope,
        held_hz: Option<u64>,
    ) -> (
        Arc<GpuPowerDomain>,
        Arc<NonLockDepMutex<Vec<zx::EventPair>>>,
        Arc<NonLockDepMutex<Vec<zx::EventPair>>>,
        Arc<NonLockDepMutex<Vec<fmagma::PowerElementProviderSetClockLimitResponder>>>,
    ) {
        let (provider_client, provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let leases = spawn_retaining_topology(scope, topology_server);
        let limits = Arc::new(NonLockDepMutex::new(Vec::new()));
        let limits_for_server = Arc::clone(&limits);
        let held = Arc::new(NonLockDepMutex::new(Vec::new()));
        let held_for_server = Arc::clone(&held);

        server_scope.spawn(async move {
            let mut stream = provider_server.into_stream();
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    fmagma::PowerElementProviderRequest::GetClockSpeedLevel {
                        responder, ..
                    } => {
                        let _ = responder.send(Ok(
                            fmagma::PowerElementProviderGetClockSpeedLevelResponse {
                                token: Some(zx::Event::create()),
                                level: Some(2),
                                ..Default::default()
                            },
                        ));
                    }
                    fmagma::PowerElementProviderRequest::SetClockLimit { payload, responder } => {
                        if held_hz.is_some() && payload.hz == held_hz {
                            held_for_server.lock().push(responder);
                        } else {
                            let (limit_client, limit_server) = zx::EventPair::create();
                            limits_for_server.lock().push(limit_server);
                            let _ = responder.send(Ok(
                                fmagma::PowerElementProviderSetClockLimitResponse {
                                    handle: Some(limit_client),
                                    actual_hz: payload.hz,
                                    ..Default::default()
                                },
                            ));
                        }
                    }
                    _ => {}
                }
            }
        });

        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            Some(once_topology_connector(topology_client)),
        );
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: Some(zx::Event::create()),
        });

        for command in [
            GpuCommand::SetPowerControl(true),
            GpuCommand::UpdateFreqVote {
                bound: FreqBound::Min,
                voter: "powerhint_min_freq",
                snapped_hz: Some(576_000_000),
            },
            GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(921_000_000),
            },
        ] {
            let reply = domain.enqueue_command(command).expect("enqueue");
            let _ = exec.run_until_stalled(&mut pending::<()>());
            assert_eq!(reply.try_recv(), Ok(Ok(())));
        }
        assert_eq!(leases.lock().len(), 2);
        assert_eq!(limits.lock().len(), 1);
        (domain, leases, limits, held)
    }

    #[::fuchsia::test]
    fn provider_peer_closed_mid_rpc_returns_eio_and_drops_handles() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let server_scope = fasync::Scope::new();
        let (domain, leases, limits, held) = setup_provider_with_power_and_bounds(
            &mut exec,
            &scope,
            &server_scope,
            Some(576_000_000),
        );

        let mid_rpc = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("enqueue mid_rpc");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(held.lock().len(), 1);
        held.lock().clear();

        let abort = server_scope.abort();
        let mut abort_pin = pin!(abort);
        assert_eq!(exec.run_until_stalled(&mut abort_pin), Poll::Ready(()));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(mid_rpc.try_recv(), Ok(error!(EIO)));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "powerhint_max_freq"), 921_000_000);
        for handle in leases.lock().iter().chain(limits.lock().iter()) {
            assert!(handle.is_closed().unwrap_or(false));
        }
    }

    #[::fuchsia::test]
    fn idle_provider_channel_closure_releases_all_handles() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let server_scope = fasync::Scope::new();
        let (_domain, leases, limits, _held) = setup_provider_with_power_and_bounds(
            &mut exec,
            &scope,
            &server_scope,
            /* held_hz = */ None,
        );

        for handle in leases.lock().iter().chain(limits.lock().iter()) {
            assert!(!handle.is_closed().unwrap_or(true));
        }

        // Abort the idle provider server; `GpuPowerWorker` detects closure and drops all handles.
        let abort = server_scope.abort();
        let mut abort_pin = pin!(abort);
        assert_eq!(exec.run_until_stalled(&mut abort_pin), Poll::Ready(()));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        for handle in leases.lock().iter().chain(limits.lock().iter()) {
            assert!(handle.is_closed().unwrap_or(false));
        }
    }

    #[::fuchsia::test]
    fn stale_disconnect_and_mid_lease_provider_closure() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let (p2_client, p2_server) = create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();

        let (leases, lease_calls, held_lease) =
            spawn_hold_first_lease_topology(&scope, topology_server);

        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            Some(once_topology_connector(topology_client)),
        );
        let _worker_task = scope.spawn(worker);

        // Bind provider id=2, then deliver a stale `DisconnectProvider { id: 1 }`.
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 2,
            provider: p2_client.into_proxy(),
            power_on_token: Some(zx::Event::create()),
        });
        let _ = domain.commands.unbounded_send(WorkerMessage::DisconnectProvider { id: 1 });
        let _ = exec.run_until_stalled(&mut pending::<()>());

        // Start a `SetPowerControl(true)` lease while id=2 is still live -> `Topology::Lease` runs.
        let power_reply =
            domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("power on");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(lease_calls.load(Ordering::SeqCst), 1);

        // Close provider id=2 while `Topology::Lease` is in flight, queue a frequency vote
        // behind it, and complete the lease RPC. Top-of-loop `ConnectedProvider::is_closed()` must
        // clear the provider and drop the new lease before `pending_max` runs, so the queued vote
        // records offline (`Ok(())`) instead of hitting the closed channel (`EIO`).
        drop(p2_server);
        let queued_max = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(921_000_000),
            })
            .expect("enqueue queued_max");
        let _ = held_lease.lock().take().expect("held lease").send(Ok(()));
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(power_reply.try_recv(), Ok(Ok(())));
        assert_eq!(queued_max.try_recv(), Ok(Ok(())));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "powerhint_max_freq"), 921_000_000);
        assert_eq!(leases.lock().len(), 1);
        assert!(leases.lock()[0].is_closed().unwrap_or(false));
    }

    #[::fuchsia::test]
    fn connect_replays_offline_ceiling_and_recovers_after_distinct_pending_failure() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let (provider_client, provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let _leases = spawn_retaining_topology(&scope, topology_server);

        let events = Arc::new(NonLockDepMutex::new(Vec::<String>::new()));
        let events_for_server = Arc::clone(&events);
        let fail_300m = Arc::new(AtomicBool::new(true));
        let fail_300m_server = Arc::clone(&fail_300m);
        let limits = Arc::new(NonLockDepMutex::new(Vec::new()));
        let limits_for_server = Arc::clone(&limits);
        scope.spawn(async move {
            let mut stream = provider_server.into_stream();
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    fmagma::PowerElementProviderRequest::SetClockLimit { payload, responder } => {
                        let hz = payload.hz.unwrap_or(0);
                        events_for_server.lock().push(format!("SetClockLimit({hz})"));
                        if hz == 300_000_000 && fail_300m_server.swap(false, Ordering::SeqCst) {
                            let _ = responder.send(Err(zx::Status::INTERNAL.into_raw()));
                        } else {
                            let (limit_client, limit_server) = zx::EventPair::create();
                            limits_for_server.lock().push(limit_server);
                            let _ = responder.send(Ok(
                                fmagma::PowerElementProviderSetClockLimitResponse {
                                    handle: Some(limit_client),
                                    actual_hz: Some(hz),
                                    ..Default::default()
                                },
                            ));
                        }
                    }
                    fmagma::PowerElementProviderRequest::GetClockSpeedLevel {
                        payload,
                        responder,
                    } => {
                        let hz = payload.hz.unwrap_or(0);
                        events_for_server.lock().push(format!("GetClockSpeedLevel({hz})"));
                        let _ = responder.send(Ok(
                            fmagma::PowerElementProviderGetClockSpeedLevelResponse {
                                token: Some(zx::Event::create()),
                                level: Some(2),
                                ..Default::default()
                            },
                        ));
                    }
                    _ => {}
                }
            }
        });

        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            Some(once_topology_connector(topology_client)),
        );
        let _worker_task = scope.spawn(worker);

        // Commit an offline thermal ceiling (448 MHz) before a provider connects.
        let offline_reply = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "thermal_max_freq",
                snapped_hz: Some(448_000_000),
            })
            .expect("offline max");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(offline_reply.try_recv(), Ok(Ok(())));

        // Deliver ConnectProvider together with a failing pending_max (300 MHz != 448 MHz) and
        // pending_min (576 MHz). Because 300 MHz fails with EIO and differs from offline 448 MHz,
        // `sync_max_on_connect` stays true so 448 MHz replays BEFORE GetClockSpeedLevel(576M).
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: None,
        });
        let r_max_fail = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(300_000_000),
            })
            .expect("pending 300M");
        let r_min = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Min,
                voter: "powerhint_min_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("pending min");
        let _ = exec.run_until_stalled(&mut pending::<()>());

        assert_eq!(r_max_fail.try_recv(), Ok(error!(EIO)));
        assert_eq!(r_min.try_recv(), Ok(Ok(())));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "max_freq"), 448_000_000);
        assert_eq!(
            events.lock().clone(),
            vec![
                "SetClockLimit(300000000)".to_string(),
                "SetClockLimit(448000000)".to_string(),
                "GetClockSpeedLevel(576000000)".to_string(),
            ]
        );
    }

    #[::fuchsia::test]
    fn connect_skips_ceiling_replay_after_matching_pending_failure() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = fasync::Scope::new();
        let (provider_client, provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let events = Arc::new(NonLockDepMutex::new(Vec::<String>::new()));
        let events_for_server = Arc::clone(&events);
        scope.spawn(async move {
            let mut stream = provider_server.into_stream();
            while let Some(Ok(fmagma::PowerElementProviderRequest::SetClockLimit {
                payload,
                responder,
            })) = stream.next().await
            {
                events_for_server
                    .lock()
                    .push(format!("SetClockLimit({})", payload.hz.unwrap_or(0)));
                let _ = responder.send(Err(zx::Status::INTERNAL.into_raw()));
            }
        });

        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            /* topology_connector = */ None,
        );
        let _worker_task = scope.spawn(worker);

        let offline_reply = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "thermal_max_freq",
                snapped_hz: Some(448_000_000),
            })
            .expect("offline max");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(offline_reply.try_recv(), Ok(Ok(())));

        // Pending vote aggregates to the same `offline_effective_hz` (448 MHz) and fails with
        // EIO: `sync_max_on_connect` must clear so `replay_freq_bound` does not retry 448 MHz.
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: None,
        });
        let r_same_fail = domain
            .enqueue_command(GpuCommand::UpdateFreqVote {
                bound: FreqBound::Max,
                voter: "powerhint_max_freq",
                snapped_hz: Some(576_000_000),
            })
            .expect("pending 576M");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r_same_fail.try_recv(), Ok(error!(EIO)));
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "max_freq"), 448_000_000);
        assert_eq!(events.lock().clone(), vec!["SetClockLimit(448000000)".to_string()]);
    }

    fn make_power_on_instance(
        scope: fasync::ScopeHandle,
        closed_tx: Option<oneshot::Sender<bool>>,
    ) -> Arc<vfs::directory::immutable::Simple> {
        let closed_slot = Arc::new(NonLockDepMutex::new(closed_tx));
        vfs::pseudo_directory! {
            "power_element_provider" => vfs::service::endpoint(move |_scope, channel| {
                let server_end =
                    ServerEnd::<fmagma::PowerElementProviderMarker>::new(channel.into_zx_channel());
                let closed_slot = Arc::clone(&closed_slot);
                scope.spawn(async move {
                    let mut stream = server_end.into_stream();
                    let mut served_goals = false;
                    while let Some(Ok(req)) = stream.next().await {
                        if let fmagma::PowerElementProviderRequest::GetPowerGoals { responder } = req
                        {
                            served_goals = true;
                            let _ = responder.send(vec![fmagma::PowerGoal {
                                type_: Some(fmagma::PowerGoalType::OnReadyForWork),
                                token: Some(zx::Event::create()),
                                ..Default::default()
                            }]);
                        }
                    }
                    if let Some(tx) = closed_slot.lock().take() {
                        let _ = tx.send(served_goals);
                    }
                });
            }),
        }
    }

    fn make_test_power_service_instance(
        scope: fasync::ScopeHandle,
        power_token: zx::Event,
        clock_token: zx::Event,
        limits: Arc<NonLockDepMutex<Vec<zx::EventPair>>>,
        events: Arc<NonLockDepMutex<Vec<String>>>,
    ) -> Arc<vfs::directory::immutable::Simple> {
        vfs::pseudo_directory! {
            "power_element_provider" => vfs::service::endpoint(move |_scope, channel| {
                let server_end =
                    ServerEnd::<fmagma::PowerElementProviderMarker>::new(channel.into_zx_channel());
                let power_dup = power_token.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup");
                let clock_dup = clock_token.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup");
                let limits = Arc::clone(&limits);
                let events = Arc::clone(&events);
                scope.spawn(async move {
                    let mut stream = server_end.into_stream();
                    while let Some(Ok(req)) = stream.next().await {
                        match req {
                            fmagma::PowerElementProviderRequest::GetPowerGoals { responder } => {
                                let dup =
                                    power_dup.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                                let _ = responder.send(vec![fmagma::PowerGoal {
                                    type_: Some(fmagma::PowerGoalType::OnReadyForWork),
                                    token: Some(dup),
                                    ..Default::default()
                                }]);
                            }
                            fmagma::PowerElementProviderRequest::GetClockSpeedLevel {
                                payload,
                                responder,
                            } => {
                                let hz = payload.hz.unwrap_or(0);
                                assert_eq!(hz, 576_000_000);
                                events.lock().push(format!("GetClockSpeedLevel({hz})"));
                                let dup =
                                    clock_dup.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                                let _ = responder.send(Ok(
                                    fmagma::PowerElementProviderGetClockSpeedLevelResponse {
                                        token: Some(dup),
                                        level: Some(2),
                                        ..Default::default()
                                    },
                                ));
                            }
                            fmagma::PowerElementProviderRequest::SetClockLimit {
                                payload,
                                responder,
                            } => {
                                let hz = payload.hz.unwrap_or(0);
                                assert_eq!(hz, 921_000_000);
                                events.lock().push(format!("SetClockLimit({hz})"));
                                let (limit_client, limit_server) = zx::EventPair::create();
                                limits.lock().push(limit_server);
                                let _ = responder.send(Ok(
                                    fmagma::PowerElementProviderSetClockLimitResponse {
                                        handle: Some(limit_client),
                                        actual_hz: Some(921_000_000),
                                        ..Default::default()
                                    },
                                ));
                            }
                            _ => {}
                        }
                    }
                });
            }),
        }
    }

    fn spawn_notifying_topology(
        scope: &fasync::Scope,
        topology_server: ServerEnd<fpbroker::TopologyMarker>,
        events: Option<&Arc<NonLockDepMutex<Vec<String>>>>,
    ) -> (
        Arc<NonLockDepMutex<Vec<zx::EventPair>>>,
        Arc<NonLockDepMutex<Vec<(String, zx::Koid, u8)>>>,
        mpsc::UnboundedReceiver<String>,
    ) {
        let active_leases = Arc::new(NonLockDepMutex::new(Vec::new()));
        let recorded_leases = Arc::new(NonLockDepMutex::new(Vec::new()));
        let (lease_tx, lease_rx) = mpsc::unbounded();
        let leases_for_topo = Arc::clone(&active_leases);
        let recorded_for_topo = Arc::clone(&recorded_leases);
        let events_for_topo = events.cloned();
        scope.spawn(async move {
            let mut stream = topology_server.into_stream();
            while let Some(Ok(fpbroker::TopologyRequest::Lease { payload, responder })) =
                stream.next().await
            {
                let name = payload.lease_name.clone().unwrap_or_default();
                if let Some(dep) = payload.dependencies.as_ref().and_then(|deps| deps.first())
                    && let Some(token) = dep.requires_token.as_ref()
                    && let Ok(koid) = token.koid()
                    && let Some(level) = dep.requires_level
                {
                    recorded_for_topo.lock().push((name.clone(), koid, level));
                }
                if let Some(ref events_log) = events_for_topo {
                    events_log.lock().push(format!("Lease({name})"));
                }
                if let Some(token) = payload.lease_token {
                    leases_for_topo.lock().push(token);
                }
                let _ = responder.send(Ok(()));
                let _ = lease_tx.unbounded_send(name);
            }
        });
        (active_leases, recorded_leases, lease_rx)
    }

    /// Runs a [`ServiceWatcher`] unit test inside [`spawn_kernel_and_run`].
    ///
    /// `kernel.kthreads` (`ServiceWatcher`, `GpuPowerWorker`, and the test VFS directory) runs on
    /// the outer `#[::fuchsia::test]` executor while `body` runs on `spawn_kernel_and_run`'s
    /// inner single-threaded `LocalExecutor`. Create fake-server [`fasync::Scope`] instances inside
    /// `body` so they abort and drop on `body`'s executor rather than deadlocking cross-executor
    /// teardown, and avoid blocking `body`'s thread synchronously across live backend RPCs (use
    /// `fasync::unblock` for blocking waits).
    async fn run_service_watcher_test<F, Fut>(body: F)
    where
        F: FnOnce(
                Arc<vfs::directory::immutable::Simple>,
                Arc<GpuPowerDomain>,
                ServerEnd<fpbroker::TopologyMarker>,
            ) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = ()> + Send,
    {
        spawn_kernel_and_run(async move |current_task| {
            let (topology_client, topology_server) = create_endpoints::<fpbroker::TopologyMarker>();
            let kernel = current_task.kernel();
            let dir = vfs::directory::immutable::simple();
            ServiceWatcher::watch_dir_for_testing(kernel, fmagma::PowerServiceMarker, dir.clone());
            let (domain, worker) = GpuPowerDomain::new_with_parts(
                GpuDeviceConfig::default(),
                Some(once_topology_connector(topology_client)),
            );
            kernel.kthreads.spawn_future(move || worker, "test_gpu_power_worker");
            spawn_power_service_watcher(kernel, &domain);
            body(dir, domain, topology_server).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn service_watcher_connects_replays_offline_votes_and_releases_on_disconnect() {
        run_service_watcher_test(move |dir, domain, topology_server| async move {
            let scope = fasync::Scope::new();
            let active_limits = Arc::new(NonLockDepMutex::new(Vec::<zx::EventPair>::new()));
            let replay_events = Arc::new(NonLockDepMutex::new(Vec::<String>::new()));
            let (active_leases, recorded_leases, mut lease_rx) =
                spawn_notifying_topology(&scope, topology_server, Some(&replay_events));

            let power_token = zx::Event::create();
            let power_koid = power_token.koid().unwrap();
            let clock_token = zx::Event::create();
            let clock_koid = clock_token.koid().unwrap();
            let provider_scope = fasync::Scope::new();
            let instance_dir = make_test_power_service_instance(
                provider_scope.to_handle(),
                power_token,
                clock_token,
                Arc::clone(&active_limits),
                Arc::clone(&replay_events),
            );

            assert_eq!(domain.set_power_control(/* on = */ true), Ok(()));
            assert_eq!(
                domain.update_freq_vote(FreqBound::Min, "powerhint_min_freq", 576_000),
                Ok(())
            );
            assert_eq!(
                domain.update_freq_vote(FreqBound::Max, "powerhint_max_freq", 921_000),
                Ok(())
            );

            dir.add_entry_may_overwrite("default", instance_dir, /* overwrite = */ true)
                .expect("add PowerService instance");

            while let Some(name) = lease_rx.next().await {
                if name == "starnix-gpu-min-freq" {
                    break;
                }
            }
            flush_worker(&domain).await;
            assert_eq!(active_leases.lock().len(), 2);
            assert_eq!(active_limits.lock().len(), 1);
            assert_eq!(
                replay_events.lock().clone(),
                vec![
                    "SetClockLimit(921000000)".to_string(),
                    "Lease(starnix-gpu-power-on)".to_string(),
                    "GetClockSpeedLevel(576000000)".to_string(),
                    "Lease(starnix-gpu-min-freq)".to_string(),
                ]
            );
            assert_eq!(
                recorded_leases.lock().clone(),
                vec![
                    ("starnix-gpu-power-on".to_string(), power_koid, 1),
                    ("starnix-gpu-min-freq".to_string(), clock_koid, 2),
                ]
            );
            for handle in active_leases.lock().iter().chain(active_limits.lock().iter()) {
                assert!(!handle.is_closed().unwrap_or(true));
            }

            dir.remove_entry("default", /* must_be_directory = */ false).expect("remove instance");
            let mut handles: Vec<zx::EventPair> = active_leases.lock().drain(..).collect();
            handles.extend(active_limits.lock().drain(..));
            for handle in handles {
                fasync::OnSignals::new(&handle, zx::Signals::EVENTPAIR_PEER_CLOSED)
                    .await
                    .expect("peer closed on disconnect");
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn service_watcher_ignores_second_instance_and_rebinds_after_disconnect() {
        run_service_watcher_test(move |dir, domain, topology_server| async move {
            let scope = fasync::Scope::new();
            let (active_leases, _recorded, mut lease_rx) =
                spawn_notifying_topology(&scope, topology_server, /* events = */ None);

            let provider_scope = fasync::Scope::new();
            let (closed_tx2, closed_rx2) = oneshot::channel();
            let inst1 =
                make_power_on_instance(provider_scope.to_handle(), /* closed_tx = */ None);
            let inst2 = make_power_on_instance(provider_scope.to_handle(), Some(closed_tx2));
            let inst3 =
                make_power_on_instance(provider_scope.to_handle(), /* closed_tx = */ None);

            assert_eq!(domain.set_power_control(/* on = */ true), Ok(()));
            dir.add_entry_may_overwrite("first", inst1, /* overwrite = */ true).expect("add first");
            lease_rx.next().await.expect("first lease replayed");
            flush_worker(&domain).await;
            assert_eq!(active_leases.lock().len(), 1);
            let first_lease = active_leases.lock().pop().unwrap();

            // Adding a second coexisting instance must be rejected by the singleton bind guard.
            dir.add_entry_may_overwrite("second", inst2, /* overwrite = */ true)
                .expect("add second");
            assert!(closed_rx2.await.expect("second provider dropped by singleton bind guard"));
            flush_worker(&domain).await;
            assert!(!first_lease.is_closed().unwrap_or(true));
            assert!(active_leases.lock().is_empty());

            // Removing "first" drops its lease; adding a new instance rebinds and replays.
            dir.remove_entry("first", /* must_be_directory = */ false).expect("remove first");
            fasync::OnSignals::new(&first_lease, zx::Signals::EVENTPAIR_PEER_CLOSED)
                .await
                .expect("first lease closed");

            dir.add_entry_may_overwrite("third", inst3, /* overwrite = */ true).expect("add third");
            lease_rx.next().await.expect("third lease replayed");
            flush_worker(&domain).await;
            assert_eq!(active_leases.lock().len(), 1);
            let third_lease = active_leases.lock().pop().unwrap();
            assert!(!third_lease.is_closed().unwrap_or(true));

            // Tear down the final binding before returning so no monitored `Channel` remains in
            // `Kernel::expando` if the user thread drops `Kernel` after `LocalExecutor` exits.
            dir.remove_entry("third", /* must_be_directory = */ false).expect("remove third");
            fasync::OnSignals::new(&third_lease, zx::Signals::EVENTPAIR_PEER_CLOSED)
                .await
                .expect("third lease closed");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn service_watcher_rebinds_after_provider_channel_closure() {
        run_service_watcher_test(move |dir, domain, topology_server| async move {
            let scope = fasync::Scope::new();
            let (active_leases, _recorded, mut lease_rx) =
                spawn_notifying_topology(&scope, topology_server, /* events = */ None);

            let provider1_scope = fasync::Scope::new();
            let provider2_scope = fasync::Scope::new();
            let inst1 =
                make_power_on_instance(provider1_scope.to_handle(), /* closed_tx = */ None);
            let inst2 =
                make_power_on_instance(provider2_scope.to_handle(), /* closed_tx = */ None);

            assert_eq!(domain.set_power_control(/* on = */ true), Ok(()));
            dir.add_entry_may_overwrite("first", inst1, /* overwrite = */ true).expect("add first");
            lease_rx.next().await.expect("first lease replayed");
            flush_worker(&domain).await;
            let first_lease = active_leases.lock().pop().expect("first lease");

            // Close the active provider's server channel without removing "first" from `dir`;
            // `scope.monitor_async_channel` tears down the stale binding so "second" can bind.
            provider1_scope.abort().await;
            fasync::OnSignals::new(&first_lease, zx::Signals::EVENTPAIR_PEER_CLOSED)
                .await
                .expect("first lease closed");

            dir.add_entry_may_overwrite("second", inst2, /* overwrite = */ true)
                .expect("add second");
            lease_rx.next().await.expect("second lease replayed");
            flush_worker(&domain).await;
            let second_lease = active_leases.lock().pop().expect("second lease");
            assert!(!second_lease.is_closed().unwrap_or(true));

            dir.remove_entry("second", /* must_be_directory = */ false).expect("remove second");
            fasync::OnSignals::new(&second_lease, zx::Signals::EVENTPAIR_PEER_CLOSED)
                .await
                .expect("second lease closed");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn service_watcher_prepare_error_does_not_block_healthy_instance() {
        run_service_watcher_test(move |dir, domain, topology_server| async move {
            let scope = fasync::Scope::new();
            let (active_leases, _recorded, mut lease_rx) =
                spawn_notifying_topology(&scope, topology_server, /* events = */ None);

            let provider_scope = fasync::Scope::new();
            let bad_scope = provider_scope.to_handle();
            let (bad_done_tx, bad_done_rx) = oneshot::channel();
            let bad_slot = Arc::new(NonLockDepMutex::new(Some(bad_done_tx)));
            let bad_inst = vfs::pseudo_directory! {
                "power_element_provider" => vfs::service::endpoint(move |_scope, channel| {
                    // Serve as `TopologyMarker` so the channel stays open and returns a FIDL
                    // `UnsupportedMethod` error on `GetPowerGoals`; `stream.next()` reaching `None`
                    // proves `prepare` consumed the error, returned `None`, and dropped `provider`.
                    let server_end =
                        ServerEnd::<fpbroker::TopologyMarker>::new(channel.into_zx_channel());
                    let bad_slot = Arc::clone(&bad_slot);
                    bad_scope.spawn(async move {
                        let mut stream = server_end.into_stream();
                        let mut saw_unknown = false;
                        while let Some(Ok(req)) = stream.next().await {
                            if matches!(req, fpbroker::TopologyRequest::_UnknownMethod { .. }) {
                                saw_unknown = true;
                            }
                        }
                        if let Some(tx) = bad_slot.lock().take() {
                            let _ = tx.send(saw_unknown);
                        }
                    });
                }),
            };
            let good_inst =
                make_power_on_instance(provider_scope.to_handle(), /* closed_tx = */ None);

            assert_eq!(domain.set_power_control(/* on = */ true), Ok(()));
            dir.add_entry_may_overwrite("bad", bad_inst, /* overwrite = */ true).expect("add bad");
            assert!(bad_done_rx.await.expect("bad provider dropped after prepare error"));
            flush_worker(&domain).await;
            assert!(active_leases.lock().is_empty());

            dir.add_entry_may_overwrite("good", good_inst, /* overwrite = */ true)
                .expect("add good");
            lease_rx.next().await.expect("good lease replayed");
            flush_worker(&domain).await;
            let good_lease = active_leases.lock().pop().expect("good lease");
            assert!(!good_lease.is_closed().unwrap_or(true));

            dir.remove_entry("good", /* must_be_directory = */ false).expect("remove good");
            fasync::OnSignals::new(&good_lease, zx::Signals::EVENTPAIR_PEER_CLOSED)
                .await
                .expect("good lease closed");
        })
        .await;
    }

    #[::fuchsia::test]
    fn topology_reconnects_after_channel_closure() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (provider_client, _provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (t1_client, t1_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let (t2_client, t2_server) = create_endpoints::<fpbroker::TopologyMarker>();

        let scope = fasync::Scope::new();
        let t1_scope = fasync::Scope::new();
        let t1_leases = spawn_retaining_topology(&t1_scope, t1_server);
        let t2_leases = spawn_retaining_topology(&scope, t2_server);

        let (connector, connect_count) = sequence_topology_connector(vec![t1_client, t2_client]);
        let (domain, worker) =
            GpuPowerDomain::new_with_parts(GpuDeviceConfig::default(), Some(connector));
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: Some(zx::Event::create()),
        });

        let r1 = domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("enqueue r1");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r1.try_recv(), Ok(Ok(())));
        assert_eq!(connect_count.load(Ordering::Relaxed), 1);
        assert_eq!(t1_leases.lock().len(), 1);

        let abort_fut = t1_scope.abort();
        let mut abort_pin = pin!(abort_fut);
        assert_eq!(exec.run_until_stalled(&mut abort_pin), Poll::Ready(()));
        t1_leases.lock().clear();

        let r2 = domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("enqueue r2");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r2.try_recv(), Ok(Ok(())));
        assert_eq!(connect_count.load(Ordering::Relaxed), 2);
        assert_eq!(t2_leases.lock().len(), 1);
    }

    #[::fuchsia::test]
    fn topology_lease_timeout_and_error_reconnect_via_connector() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (provider_client, _provider_server) =
            create_endpoints::<fmagma::PowerElementProviderMarker>();
        let (t1_client, t1_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let (t2_client, t2_server) = create_endpoints::<fpbroker::TopologyMarker>();
        let (t3_client, t3_server) = create_endpoints::<fpbroker::TopologyMarker>();

        let scope = fasync::Scope::new();
        let held_t1 = Arc::new(NonLockDepMutex::new(Vec::new()));
        let held_t1_server = Arc::clone(&held_t1);
        scope.spawn(async move {
            let mut stream = t1_server.into_stream();
            while let Some(Ok(fpbroker::TopologyRequest::Lease { responder, .. })) =
                stream.next().await
            {
                held_t1_server.lock().push(responder);
            }
        });
        let t2_scope = fasync::Scope::new();
        t2_scope.spawn(async move {
            let mut stream = t2_server.into_stream();
            if let Some(Ok(fpbroker::TopologyRequest::Lease { .. })) = stream.next().await {
                // Drop stream mid-call to trigger peer-closed transport error.
            }
        });
        let t3_leases = spawn_retaining_topology(&scope, t3_server);

        let (connector, connect_count) =
            sequence_topology_connector(vec![t1_client, t2_client, t3_client]);
        let (domain, worker) =
            GpuPowerDomain::new_with_parts(GpuDeviceConfig::default(), Some(connector));
        let _worker_task = scope.spawn(worker);
        let _ = domain.commands.unbounded_send(WorkerMessage::ConnectProvider {
            id: 1,
            provider: provider_client.into_proxy(),
            power_on_token: Some(zx::Event::create()),
        });

        // 1. Mid-call timeout clears `self.topology` and returns `ETIMEDOUT`.
        let r1 = domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("enqueue r1");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(held_t1.lock().len(), 1);
        exec.set_fake_time(exec.now() + FIDL_CALL_TIMEOUT);
        exec.wake_expired_timers();
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r1.try_recv(), Ok(error!(ETIMEDOUT)));
        assert!(!domain.power_control_is_on());
        assert_eq!(connect_count.load(Ordering::Relaxed), 1);

        // 2. Next call reconnects to t2; mid-call closure clears `self.topology` and returns `EIO`.
        let r2 = domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("enqueue r2");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r2.try_recv(), Ok(error!(EIO)));
        assert!(!domain.power_control_is_on());
        assert_eq!(connect_count.load(Ordering::Relaxed), 2);

        // 3. Third call reconnects to t3 and succeeds.
        let r3 = domain.enqueue_command(GpuCommand::SetPowerControl(true)).expect("enqueue r3");
        let _ = exec.run_until_stalled(&mut pending::<()>());
        assert_eq!(r3.try_recv(), Ok(Ok(())));
        assert_eq!(connect_count.load(Ordering::Relaxed), 3);
        assert_eq!(t3_leases.lock().len(), 1);
    }

    #[::fuchsia::test]
    async fn dropping_domain_terminates_worker_without_service_watcher_leak() {
        let (worker_done_tx, worker_done_rx) = oneshot::channel();
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let dir = vfs::directory::immutable::simple();
            ServiceWatcher::watch_dir_for_testing(kernel, fmagma::PowerServiceMarker, dir);
            let (domain, worker) = GpuPowerDomain::new_with_parts(
                GpuDeviceConfig::default(),
                /* topology_connector = */ None,
            );
            let weak_domain = Arc::downgrade(&domain);
            kernel.kthreads.spawn_future(
                move || async move {
                    worker.await;
                    let _ = worker_done_tx.send(());
                },
                "test_gpu_power_worker_teardown",
            );
            spawn_power_service_watcher(kernel, &domain);
            drop(domain);
            assert_eq!(weak_domain.strong_count(), 0);
            worker_done_rx.await.expect("worker should exit when domain drops");
        })
        .await;
    }

    #[::fuchsia::test]
    fn writes_return_eio_when_worker_is_gone() {
        let _exec = fasync::TestExecutor::new_with_fake_time();
        let (domain, worker) = GpuPowerDomain::new_with_parts(
            GpuDeviceConfig::default(),
            /* topology_connector = */ None,
        );
        drop(worker);
        assert_eq!(domain.set_power_control(/* on = */ true), error!(EIO));
        assert_eq!(
            domain.update_freq_vote(FreqBound::Max, "powerhint_max_freq", 576_000),
            error!(EIO)
        );
        assert!(!domain.power_control_is_on());
        assert_eq!(domain.voter_freq_hz(FreqBound::Max, "powerhint_max_freq"), 1_094_000_000);
    }
}
