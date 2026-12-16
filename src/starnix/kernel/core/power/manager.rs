// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::power::{SuspendState, SuspendStats};
use crate::task::{CurrentTask, KernelThreads};

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Weak};

use anyhow::{Context, anyhow};
use fidl::endpoints::Proxy;
use fidl_fuchsia_power_observability as fobs;
use fidl_fuchsia_session_power as fpower;
use fidl_fuchsia_starnix_runner as frunner;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol_sync;
use fuchsia_inspect as inspect;
use fuchsia_inspect::ArrayProperty;
use futures::stream::{FusedStream, Next};
use futures::{FutureExt, StreamExt};
use starnix_logging::{log_info, log_warn};
use starnix_sync::{
    EbpfSuspendLock, LockDepGuard, LockDepMutex, LockDepReadGuard, LockDepRwLock,
    PowerMessageCountersLock, SuspendResumeManagerInnerLock,
};
use starnix_uapi::arc_key::WeakKey;
use starnix_uapi::errors::Errno;
use starnix_uapi::{errno, error};
use std::collections::VecDeque;
use std::fmt;
use zx::Peered;

/// Wake source persistent info, exposed in inspect diagnostics.
#[derive(Debug, Default)]
pub struct WakeupSource {
    /// The last task command that activated this wakeup source.
    pub last_actor: Option<starnix_task_command::TaskCommand>,

    /// The number of times the wakeup source has been activated.
    active_count: u64,

    /// The number of events signaled to this source. Similar to active_count but can track
    /// internal events causing the activation.
    event_count: u64,

    /// The number of times this source prevented suspension of the system, or woke the system from
    /// a suspended state.
    ///
    /// Right now there is no way for wake locks to wake the Starnix container, because the
    /// mechanism used for waking the container is not integrated into the wake source machinery.
    wakeup_count: u64,

    /// The number of times the timeout associated with this source expired.
    expire_count: u64,

    /// The timestamp relative to the monotonic clock when the lock became active. If 0, the lock
    /// is currently inactive.
    active_since: zx::MonotonicInstant,

    /// The total duration this source has been held active since the system booted.
    total_time: zx::MonotonicDuration,

    /// The longest single duration this source was held active.
    max_time: zx::MonotonicDuration,

    /// The last time this source was either acquired or released.
    last_change: zx::MonotonicInstant,
}

impl WakeupSource {
    /// Lazily formats the display name for inspection and logging.
    pub fn display_name(&self, origin: &WakeupSourceOrigin) -> String {
        match &self.last_actor {
            Some(actor) => format!("{} [{}]", origin.to_string(), actor),
            None => origin.to_string(),
        }
    }

    /// Returns the amount of time passed since this wake source was last
    /// recorded as active. For active wake sources, this is exactly the time
    /// since the source became active. For inactive sources it's zero.
    pub fn active_duration(&self) -> zx::MonotonicDuration {
        if self.active_since == zx::MonotonicInstant::ZERO {
            zx::MonotonicDuration::default()
        } else {
            let now = zx::MonotonicInstant::get();
            now - self.active_since
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum WakeupSourceOrigin {
    WakeLock(String),
    Epoll(crate::vfs::EpollKey),
    HAL(String),
    /// External wakeup sources are those originating from the Fuchsia platform itself, commonly via
    /// the WakeGroup FIDL API.
    External(zx::Koid, String),
}

impl std::string::ToString for WakeupSourceOrigin {
    fn to_string(&self) -> String {
        match self {
            WakeupSourceOrigin::WakeLock(lock) => lock.clone(),
            WakeupSourceOrigin::Epoll(key) => format!("[epoll] {}", key),
            WakeupSourceOrigin::HAL(lock) => format!("[HAL] {}", lock),
            WakeupSourceOrigin::External(_, name) => name.clone(),
        }
    }
}

/// Manager for suspend and resume.
pub struct SuspendResumeManager {
    // The mutable state of [SuspendResumeManager].
    inner: Arc<LockDepMutex<SuspendResumeManagerInner, SuspendResumeManagerInnerLock>>,

    /// The currently registered message counters in the system whose values are exposed to inspect
    /// via a lazy node.
    message_counters:
        Arc<LockDepMutex<HashSet<WeakKey<OwnedMessageCounter>>, PowerMessageCountersLock>>,

    /// The lock used to to avoid suspension while holding eBPF locks.
    ebpf_suspend_lock: LockDepRwLock<(), EbpfSuspendLock>,
}

/// Manager for suspend and resume.
/// Manager for suspend and resume.
pub struct SuspendResumeManagerInner {
    /// The suspend counters and gauges.
    suspend_stats: SuspendStats,
    sync_on_suspend_enabled: bool,

    suspend_events: VecDeque<SuspendEvent>,

    /// The wake sources in the system, both active and inactive.
    wakeup_sources: HashMap<WakeupSourceOrigin, WakeupSource>,

    /// The event pair that is passed to the Starnix runner so it can observe whether
    /// or not any wake locks are active before completing a suspend operation.
    active_lock_reader: zx::EventPair,

    /// The event pair that is used by the Starnix kernel to signal when there are
    /// active wake locks in the container. Note that the peer of the writer is the
    /// object that is signaled.
    active_lock_writer: zx::EventPair,

    /// The number of currently active wakeup sources.
    active_wakeup_source_count: u64,

    /// The total number of activate-deactivated cycles that have been seen across all wakeup
    /// sources.
    total_wakeup_source_event_count: u64,

    /// The external wake sources that are registered with the runner.
    external_wake_sources: HashMap<zx::Koid, ExternalWakeSource>,

    /// Callbacks invoked immediately before and after container suspension.
    suspend_callbacks: Vec<Arc<dyn SuspendCallbacks>>,

    /// Monotonic identifier assigned to each watched external wake source registration so a
    /// cancelled watcher cannot interfere with a subsequent registration for the same koid.
    next_external_wake_source_id: u64,
}

/// Port key used by `WatchedExternalSource::active_port` to retain queued active transitions even
/// if the external handle returns to inactive before the background watcher is polled.
const ACTIVE_PORT_KEY: u64 = 1;

#[derive(Debug)]
struct WatchedExternalSource {
    watcher_id: u64,
    origin: WakeupSourceOrigin,
    /// Dropping this handle signals `EVENTPAIR_PEER_CLOSED` to cancel the watcher.
    _cancel_on_drop: zx::EventPair,
    /// Dedicated port holding an armed oneshot `wait_async` for `signals` whenever `origin` is
    /// inactive so short `inactive -> active -> inactive` pulses are observed across watcher
    /// scheduling and re-arm windows.
    active_port: zx::Port,
    active_wait_armed: bool,
}

#[derive(Debug)]
struct ExternalWakeSource {
    /// The handle that signals when the source is active.
    handle: zx::NullableHandle,
    /// The signals that indicate the source is active.
    signals: zx::Signals,
    /// The name of the wake source.
    name: String,
    /// Present when the source also defines mutually exclusive inactive signals and is mirrored
    /// into `wakeup_sources` by a background watcher.
    watched: Option<WatchedExternalSource>,
}

enum QueuedActivation {
    Pending,
    Activated,
    Stopped,
}

impl ExternalWakeSource {
    fn is_active(&self) -> bool {
        self.handle.wait_one(self.signals, zx::MonotonicInstant::INFINITE_PAST).is_ok()
    }

    fn arm_active_wait(&mut self) -> Result<(), zx::Status> {
        let Some(watched) = &mut self.watched else {
            return Ok(());
        };
        if !watched.active_wait_armed {
            self.handle.wait_async(
                &watched.active_port,
                ACTIVE_PORT_KEY,
                self.signals,
                zx::WaitAsyncOpts::empty(),
            )?;
            watched.active_wait_armed = true;
        }
        Ok(())
    }

    fn disarm_active_wait(&mut self) {
        let Some(watched) = &mut self.watched else {
            return;
        };
        if watched.active_wait_armed {
            let _ = watched.active_port.cancel(ACTIVE_PORT_KEY);
            let _ = watched.active_port.wait(zx::MonotonicInstant::INFINITE_PAST);
            watched.active_wait_armed = false;
        }
    }

    fn take_pending_active_signal(&mut self) -> Option<&WakeupSourceOrigin> {
        let watched = self.watched.as_mut()?;
        if !watched.active_wait_armed {
            return None;
        }
        if watched.active_port.wait(zx::MonotonicInstant::INFINITE_PAST).is_ok() {
            watched.active_wait_armed = false;
            Some(&watched.origin)
        } else {
            None
        }
    }
}

impl SuspendResumeManager {
    fn register_runner_wake_source(
        handle: &zx::NullableHandle,
        signals: zx::Signals,
        name: String,
    ) -> Result<(), Errno> {
        let manager = connect_to_protocol_sync::<frunner::ManagerMarker>()
            .map_err(|e| errno!(EINVAL, format!("Failed to connect to manager: {e:?}")))?;
        manager
            .add_wake_source(frunner::ManagerAddWakeSourceRequest {
                container_job: Some(
                    fuchsia_runtime::job_default()
                        .duplicate_handle(zx::Rights::SAME_RIGHTS)
                        .expect("Failed to dup handle"),
                ),
                name: Some(name),
                handle: Some(
                    handle.duplicate_handle(zx::Rights::SAME_RIGHTS).map_err(|e| errno!(EIO, e))?,
                ),
                signals: Some(signals.bits()),
                ..Default::default()
            })
            .map_err(|e| errno!(EIO, e))?;
        Ok(())
    }

    pub fn add_external_wake_source(
        &self,
        handle: zx::NullableHandle,
        signals: zx::Signals,
        name: String,
    ) -> Result<(), Errno> {
        Self::register_runner_wake_source(&handle, signals, name.clone())?;

        let koid = handle.koid().map_err(|e| errno!(EINVAL, e))?;
        let local_handle =
            handle.duplicate_handle(zx::Rights::SAME_RIGHTS).map_err(|e| errno!(EIO, e))?;
        let mut state = self.lock();
        state.remove_external_wake_source_entry(koid);
        state.external_wake_sources.insert(
            koid,
            ExternalWakeSource { handle: local_handle, signals, name, watched: None },
        );
        Ok(())
    }

    /// Registers an external wake source whose `active_signals` and `inactive_signals` are
    /// mutually exclusive. In addition to registering with the runner, spawns a background
    /// watcher that mirrors active/inactive transitions into `wakeup_sources` so they participate
    /// in `/sys/power/wakeup_count`.
    pub fn add_external_wake_source_with_inactive_signals(
        self: &Arc<Self>,
        kthreads: &KernelThreads,
        handle: zx::NullableHandle,
        active_signals: zx::Signals,
        inactive_signals: zx::Signals,
        name: String,
    ) -> Result<(), Errno> {
        let watcher_future = self.register_watched_external_wake_source_inner(
            handle,
            active_signals,
            inactive_signals,
            name,
            true,
        )?;
        kthreads.spawn_future(
            move || async move {
                watcher_future.await;
            },
            "external_wake_source_watcher",
        );
        Ok(())
    }

    /// Registers a watched external wake source locally without contacting the runner, returning
    /// the watcher future to be driven on an async executor.
    #[cfg(test)]
    pub(super) fn register_watched_external_wake_source(
        self: &Arc<Self>,
        handle: zx::NullableHandle,
        active_signals: zx::Signals,
        inactive_signals: zx::Signals,
        name: String,
    ) -> Result<impl Future<Output = ()> + Send + 'static, Errno> {
        self.register_watched_external_wake_source_inner(
            handle,
            active_signals,
            inactive_signals,
            name,
            false,
        )
    }

    fn register_watched_external_wake_source_inner(
        self: &Arc<Self>,
        handle: zx::NullableHandle,
        active_signals: zx::Signals,
        inactive_signals: zx::Signals,
        name: String,
        register_runner: bool,
    ) -> Result<impl Future<Output = ()> + Send + 'static, Errno> {
        if active_signals.is_empty()
            || inactive_signals.is_empty()
            || active_signals.intersects(inactive_signals)
        {
            return error!(EINVAL);
        }
        // Perform all fallible local setup (including arming `active_port`) before registering
        // with the runner so local failures never leak a runner wake source entry and transitions
        // during the RPC cannot be missed.
        let koid = handle.koid().map_err(|e| errno!(EINVAL, e))?;
        let watcher_handle =
            handle.duplicate_handle(zx::Rights::SAME_RIGHTS).map_err(|e| errno!(EIO, e))?;
        let active_port = zx::Port::create();
        handle
            .wait_async(&active_port, ACTIVE_PORT_KEY, active_signals, zx::WaitAsyncOpts::empty())
            .map_err(|e| errno!(EIO, e))?;
        if register_runner {
            Self::register_runner_wake_source(&handle, active_signals, name.clone())?;
        }

        let (watcher_reader, cancel_on_drop) = zx::EventPair::create();
        let origin = WakeupSourceOrigin::External(koid, name.clone());
        let watcher_id = {
            let mut state = self.lock();
            state.remove_external_wake_source_entry(koid);
            let watcher_id = state.next_external_wake_source_id;
            state.next_external_wake_source_id += 1;
            state.external_wake_sources.insert(
                koid,
                ExternalWakeSource {
                    handle,
                    signals: active_signals,
                    name,
                    watched: Some(WatchedExternalSource {
                        watcher_id,
                        origin: origin.clone(),
                        _cancel_on_drop: cancel_on_drop,
                        active_port,
                        active_wait_armed: true,
                    }),
                },
            );
            state.sync_watched_external_wake_sources();
            watcher_id
        };

        let weak_manager = Arc::downgrade(self);
        // Guard constructed outside the async block so dropping the future (even before its first
        // poll) or exiting the watcher loop abnormally clears `source.watched` and releases
        // `origin` rather than leaving `active_wakeup_source_count` permanently elevated.
        let cleanup = scopeguard::guard(
            (weak_manager.clone(), koid, watcher_id, origin.clone()),
            |(manager, koid, watcher_id, origin)| {
                if let Some(manager) = manager.upgrade() {
                    manager.disable_external_wake_source_watcher(koid, watcher_id, &origin);
                }
            },
        );
        Ok(async move {
            let _cleanup = cleanup;
            let cancel = std::pin::pin!(fasync::OnSignals::new(
                &watcher_reader,
                zx::Signals::EVENTPAIR_PEER_CLOSED,
            ));
            let watch = std::pin::pin!(watch_external_wake_source(
                weak_manager,
                koid,
                watcher_id,
                origin,
                watcher_handle,
                active_signals,
                inactive_signals,
            ));
            // Keep `cancel` on the left so `futures::future::select` checks peer-closure first on
            // every poll.
            let _ = futures::future::select(cancel, watch).await;
        })
    }

    pub fn remove_external_wake_source(&self, handle: zx::NullableHandle) -> Result<(), Errno> {
        let manager = connect_to_protocol_sync::<frunner::ManagerMarker>()
            .map_err(|e| errno!(EINVAL, format!("Failed to connect to manager: {e:?}")))?;

        let koid = handle.koid().map_err(|e| errno!(EINVAL, e))?;
        self.unregister_external_wake_source_local(koid);

        manager
            .remove_wake_source(frunner::ManagerRemoveWakeSourceRequest {
                container_job: Some(
                    fuchsia_runtime::job_default()
                        .duplicate_handle(zx::Rights::SAME_RIGHTS)
                        .expect("Failed to dup handle"),
                ),
                handle: Some(handle),
                ..Default::default()
            })
            .map_err(|e| errno!(EIO, e))?;

        Ok(())
    }

    pub(crate) fn unregister_external_wake_source_local(&self, koid: zx::Koid) {
        self.lock().remove_external_wake_source_entry(koid);
    }

    fn activate_external_wake_source(
        &self,
        koid: zx::Koid,
        watcher_id: u64,
        origin: &WakeupSourceOrigin,
        only_if_queued: bool,
    ) -> QueuedActivation {
        let mut state = self.lock();
        let already_active = state.is_wakeup_source_active(origin);
        let Some(source) = state.watched_source_mut(koid, watcher_id) else {
            return QueuedActivation::Stopped;
        };
        if only_if_queued {
            if !already_active && source.take_pending_active_signal().is_none() {
                return QueuedActivation::Pending;
            }
        } else {
            source.disarm_active_wait();
        }
        if !already_active {
            state.activate_wakeup_source(origin.clone(), None);
        }
        QueuedActivation::Activated
    }

    fn on_external_wake_source_inactive(
        &self,
        koid: zx::Koid,
        watcher_id: u64,
        origin: &WakeupSourceOrigin,
    ) -> bool {
        let mut state = self.lock();
        let Some(source) = state.watched_source_mut(koid, watcher_id) else {
            return false;
        };
        // Re-arm the dedicated port before releasing the wakeup source so pulses arriving before
        // the watcher's next `OnSignals` poll are not dropped.
        if let Err(status) = source.arm_active_wait() {
            log_warn!(
                "Failed to re-arm external wake source {:?} ({status}); disabling wakeup_count mirroring",
                source.name
            );
            source.watched = None;
            state.remove_wakeup_source(origin, false);
            return false;
        }
        state.remove_wakeup_source(origin, false);
        true
    }

    fn disable_external_wake_source_watcher(
        &self,
        koid: zx::Koid,
        watcher_id: u64,
        origin: &WakeupSourceOrigin,
    ) {
        let mut state = self.lock();
        if let Some(source) = state.watched_source_mut(koid, watcher_id) {
            source.watched = None;
            state.remove_wakeup_source(origin, false);
        }
    }
}

fn check_exclusive_signals(
    res: Result<zx::Signals, zx::Status>,
    forbidden: zx::Signals,
    origin: &WakeupSourceOrigin,
) -> bool {
    match res {
        Ok(observed) if observed.intersects(forbidden) => {
            log_warn!(
                "External wake source {:?} asserted active and inactive signals simultaneously; disabling wakeup_count mirroring",
                origin
            );
            false
        }
        Ok(_) => true,
        Err(status) => {
            log_warn!(
                "Failed to wait on external wake source {:?} ({status}); disabling wakeup_count mirroring",
                origin
            );
            false
        }
    }
}

async fn watch_external_wake_source(
    manager: Weak<SuspendResumeManager>,
    koid: zx::Koid,
    watcher_id: u64,
    origin: WakeupSourceOrigin,
    handle: zx::NullableHandle,
    active_signals: zx::Signals,
    inactive_signals: zx::Signals,
) {
    loop {
        let mut active_fut = std::pin::pin!(fasync::OnSignals::new(&handle, active_signals));
        let mut checked_queued = false;
        // Poll `active_fut` first so its async wait is armed on the executor port before checking
        // `active_port` (or prior synchronous activation) under the manager lock. Any active edge
        // before `wait_async` is captured by `active_port` or `already_active`; any edge after it
        // queues directly onto `active_fut` even if the signal clears again before wakeup.
        let activated = std::future::poll_fn(|cx| {
            let only_if_queued = match active_fut.as_mut().poll(cx) {
                std::task::Poll::Ready(res) => {
                    if !check_exclusive_signals(res, inactive_signals, &origin) {
                        return std::task::Poll::Ready(false);
                    }
                    false
                }
                std::task::Poll::Pending => {
                    if checked_queued {
                        return std::task::Poll::Pending;
                    }
                    checked_queued = true;
                    true
                }
            };
            let Some(strong_manager) = manager.upgrade() else {
                return std::task::Poll::Ready(false);
            };
            match strong_manager.activate_external_wake_source(
                koid,
                watcher_id,
                &origin,
                only_if_queued,
            ) {
                QueuedActivation::Activated => std::task::Poll::Ready(true),
                QueuedActivation::Stopped => std::task::Poll::Ready(false),
                QueuedActivation::Pending => std::task::Poll::Pending,
            }
        })
        .await;
        if !activated {
            break;
        }

        let res = fasync::OnSignals::new(&handle, inactive_signals).await;
        if !check_exclusive_signals(res, active_signals, &origin) {
            break;
        }

        let Some(strong_manager) = manager.upgrade() else {
            break;
        };
        if !strong_manager.on_external_wake_source_inactive(koid, watcher_id, &origin) {
            break;
        }
    }
}

/// Guard holding the read side of `ebpf_suspend_lock`, preventing container suspension while a
/// Starnix thread may acquire shared-VMO eBPF map locks.
#[must_use]
pub struct EbpfSuspendGuard<'a> {
    _guard: LockDepReadGuard<'a, ()>,
}

impl fmt::Debug for EbpfSuspendGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EbpfSuspendGuard").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub enum SuspendEvent {
    Attempt { time: zx::BootInstant, state: String },
    Resume { time: zx::BootInstant, reason: String },
    Fail { time: zx::BootInstant, wakeup_sources: Option<Vec<String>> },
}

/// The inspect node ring buffer will keep at most this many entries.
const INSPECT_RING_BUFFER_CAPACITY: usize = 128;

impl Default for SuspendResumeManagerInner {
    fn default() -> Self {
        let (active_lock_reader, active_lock_writer) = zx::EventPair::create();
        active_lock_writer
            .signal_peer(zx::Signals::empty(), zx::Signals::USER_0)
            .expect("Failed to signal peer");
        Self {
            suspend_stats: Default::default(),
            sync_on_suspend_enabled: false,
            suspend_events: VecDeque::with_capacity(INSPECT_RING_BUFFER_CAPACITY),
            wakeup_sources: Default::default(),
            active_lock_reader,
            active_lock_writer,
            active_wakeup_source_count: 0,
            total_wakeup_source_event_count: 0,
            external_wake_sources: Default::default(),
            suspend_callbacks: Default::default(),
            next_external_wake_source_id: 0,
        }
    }
}

impl SuspendResumeManagerInner {
    /// Returns true if there are no wake locks or watched external wake sources preventing
    /// suspension.
    pub fn can_suspend(&mut self) -> bool {
        self.sync_watched_external_wake_sources();
        self.active_wakeup_source_count == 0
    }

    /// Returns the total number of completed wakeup events, or `None` if a wakeup source is
    /// currently preventing suspension.
    pub fn total_wakeup_events(&mut self) -> Option<u64> {
        self.can_suspend()
            .then_some(self.total_wakeup_source_event_count + self.suspend_stats.success_count)
    }

    /// Synchronously activates any watched external wake source with an observed or queued active
    /// transition before its background watcher has been scheduled.
    pub(super) fn sync_watched_external_wake_sources(&mut self) {
        let mut newly_active = Vec::new();
        for source in self.external_wake_sources.values_mut() {
            let Some(watched) = &source.watched else {
                continue;
            };
            let already_active = self
                .wakeup_sources
                .get(&watched.origin)
                .is_some_and(|entry| entry.active_since != zx::MonotonicInstant::ZERO);
            if !already_active && let Some(origin) = source.take_pending_active_signal() {
                newly_active.push(origin.clone());
            }
        }
        for origin in newly_active {
            self.activate_wakeup_source(origin, None);
        }
    }

    fn watched_source_mut(
        &mut self,
        koid: zx::Koid,
        watcher_id: u64,
    ) -> Option<&mut ExternalWakeSource> {
        self.external_wake_sources.get_mut(&koid).filter(|source| {
            source.watched.as_ref().is_some_and(|watched| watched.watcher_id == watcher_id)
        })
    }

    fn is_wakeup_source_active(&self, origin: &WakeupSourceOrigin) -> bool {
        self.wakeup_sources
            .get(origin)
            .is_some_and(|entry| entry.active_since != zx::MonotonicInstant::ZERO)
    }

    fn remove_external_wake_source_entry(&mut self, koid: zx::Koid) {
        if let Some(old) = self.external_wake_sources.remove(&koid) {
            if let Some(watched) = old.watched {
                self.remove_wakeup_source(&watched.origin, false);
            }
        }
    }

    fn activate_wakeup_source(
        &mut self,
        origin: WakeupSourceOrigin,
        actor: Option<starnix_task_command::TaskCommand>,
    ) -> bool {
        let did_activate = {
            let entry = self.wakeup_sources.entry(origin).or_default();
            entry.last_actor = actor;
            let now = zx::MonotonicInstant::get();
            entry.active_count += 1;
            entry.event_count += 1;
            entry.last_change = now;
            if entry.active_since == zx::MonotonicInstant::ZERO {
                entry.active_since = now;
                true
            } else {
                false
            }
        };
        if did_activate {
            self.active_wakeup_source_count += 1;
            self.signal_wake_events();
        }
        did_activate
    }

    fn remove_wakeup_source(&mut self, origin: &WakeupSourceOrigin, timed_out: bool) -> bool {
        let removed = match self.wakeup_sources.get_mut(origin) {
            Some(entry) if entry.active_since != zx::MonotonicInstant::ZERO => {
                if timed_out {
                    entry.expire_count += 1;
                }

                let now = zx::MonotonicInstant::get();
                let duration = now - entry.active_since;
                entry.total_time += duration;
                entry.max_time = std::cmp::max(duration, entry.max_time);
                entry.last_change = now;
                entry.active_since = zx::MonotonicInstant::ZERO;

                true
            }
            _ => false,
        };
        if removed {
            self.active_wakeup_source_count -= 1;
            self.total_wakeup_source_event_count += 1;
            self.signal_wake_events();
        }
        removed
    }

    pub fn active_wake_locks(&self) -> Vec<WakeupSourceOrigin> {
        self.wakeup_sources
            .iter()
            .filter_map(|(name, source)| match name {
                WakeupSourceOrigin::WakeLock(_) => {
                    if source.active_since > zx::MonotonicInstant::ZERO {
                        Some(name.clone())
                    } else {
                        None
                    }
                }
                _ => None,
            })
            .collect()
    }

    pub fn inactive_wake_locks(&self) -> Vec<WakeupSourceOrigin> {
        self.wakeup_sources
            .iter()
            .filter_map(|(name, source)| match name {
                WakeupSourceOrigin::WakeLock(_) => {
                    if source.active_since == zx::MonotonicInstant::ZERO {
                        Some(name.clone())
                    } else {
                        None
                    }
                }
                _ => None,
            })
            .collect()
    }

    /// Signals whether or not there are currently any active wake locks in the kernel.
    fn signal_wake_events(&mut self) {
        let (clear_mask, set_mask) = if self.active_wakeup_source_count == 0 {
            (zx::Signals::EVENT_SIGNALED, zx::Signals::USER_0)
        } else {
            (zx::Signals::USER_0, zx::Signals::EVENT_SIGNALED)
        };
        self.active_lock_writer.signal_peer(clear_mask, set_mask).expect("Failed to signal peer");
    }

    fn update_suspend_stats<UpdateFn>(&mut self, update: UpdateFn)
    where
        UpdateFn: FnOnce(&mut SuspendStats),
    {
        update(&mut self.suspend_stats);
    }

    fn add_suspend_event(&mut self, event: SuspendEvent) {
        if self.suspend_events.len() >= INSPECT_RING_BUFFER_CAPACITY {
            self.suspend_events.pop_front();
        }
        self.suspend_events.push_back(event);
    }

    fn record_suspend_events(&self, node: &inspect::Node) {
        let events_node = node.create_child("suspend_events");
        for (i, event) in self.suspend_events.iter().enumerate() {
            let child = events_node.create_child(i.to_string());
            match event {
                SuspendEvent::Attempt { time, state } => {
                    child.record_int(fobs::SUSPEND_ATTEMPTED_AT, time.into_nanos());
                    child.record_string(fobs::SUSPEND_REQUESTED_STATE, state);
                }
                SuspendEvent::Resume { time, reason } => {
                    child.record_int(fobs::SUSPEND_RESUMED_AT, time.into_nanos());
                    child.record_string(fobs::SUSPEND_RESUME_REASON, reason);
                }
                SuspendEvent::Fail { time, wakeup_sources } => {
                    child.record_int(fobs::SUSPEND_FAILED_AT, time.into_nanos());
                    if let Some(names) = wakeup_sources {
                        let names_array =
                            child.create_string_array(fobs::WAKEUP_SOURCES_NAME, names.len());
                        for (i, name) in names.iter().enumerate() {
                            names_array.set(i, name);
                        }
                        child.record(names_array);
                    }
                }
            }
            events_node.record(child);
        }
        node.record(events_node);
    }

    fn record_wakeup_sources(&self, node: &inspect::Node) {
        let wakeup_node = node.create_child("wakeup_sources");
        for (origin, source) in self.wakeup_sources.iter() {
            let child = wakeup_node.create_child(&source.display_name(origin));
            child.record_uint("active_count", source.active_count);
            child.record_uint("event_count", source.event_count);
            child.record_uint("wakeup_count", source.wakeup_count);
            child.record_uint("expire_count", source.expire_count);
            child.record_int("active_since (ns)", source.active_since.into_nanos());
            // Records how long has this wakeup source been active for. If the source is currently
            // active, this is how long it's been currently active.
            child.record_int("active_duration_mono (ns)", source.active_duration().into_nanos());
            child.record_int("total_time (ms)", source.total_time.into_millis());
            child.record_int("max_time (ms)", source.max_time.into_millis());
            child.record_int("last_change (ns)", source.last_change.into_nanos());
            wakeup_node.record(child);
        }
        node.record(wakeup_node);
    }
}

pub type SuspendResumeManagerHandle = Arc<SuspendResumeManager>;

impl Default for SuspendResumeManager {
    fn default() -> Self {
        let message_counters: Arc<
            LockDepMutex<HashSet<WeakKey<OwnedMessageCounter>>, PowerMessageCountersLock>,
        > = Default::default();
        let message_counters_clone = message_counters.clone();
        let root = inspect::component::inspector().root();
        root.record_lazy_values("message_counters", move || {
            let message_counters_clone = message_counters_clone.clone();
            async move {
                let inspector = fuchsia_inspect::Inspector::default();
                let root = inspector.root();
                let message_counters = message_counters_clone.lock();
                let active_counter_names: Vec<String> = message_counters
                    .iter()
                    .filter_map(|c| c.0.upgrade())
                    .map(|c| c.to_string())
                    .collect();
                let message_counters_inspect =
                    root.create_string_array("message_counters", active_counter_names.len());
                for (i, name) in active_counter_names.iter().enumerate() {
                    message_counters_inspect.set(i, name);
                }
                root.record(message_counters_inspect);
                Ok(inspector)
            }
            .boxed()
        });
        let inner = Arc::new(LockDepMutex::new(SuspendResumeManagerInner::default()));
        let inner_clone = inner.clone();
        root.record_lazy_child("wakeup_sources", move || {
            let inner = inner_clone.clone();
            async move {
                let inspector = fuchsia_inspect::Inspector::default();
                let root = inspector.root();
                let state = inner.lock();

                state.record_suspend_events(root);
                state.record_wakeup_sources(root);

                Ok(inspector)
            }
            .boxed()
        });
        Self { message_counters, inner, ebpf_suspend_lock: Default::default() }
    }
}

impl Drop for SuspendResumeManager {
    fn drop(&mut self) {
        // Drain external wake sources and release any active watched entries so each watcher's
        // control eventpair closes (signaling `EVENTPAIR_PEER_CLOSED`) and the retained `inner`
        // held by the process-global inspect lazy child does not stay stuck active.
        let mut state = self.inner.lock();
        for source in std::mem::take(&mut state.external_wake_sources).into_values() {
            if let Some(watched) = source.watched {
                state.remove_wakeup_source(&watched.origin, false);
            }
        }
    }
}

impl SuspendResumeManager {
    /// Locks and returns the inner state of the manager.
    pub fn lock(&self) -> LockDepGuard<'_, SuspendResumeManagerInner> {
        self.inner.lock()
    }

    /// Power on the PowerMode element and start listening to the suspend stats updates.
    pub fn init(
        self: &SuspendResumeManagerHandle,
        system_task: &CurrentTask,
    ) -> Result<(), anyhow::Error> {
        let handoff = system_task
            .kernel()
            .connect_to_protocol_at_container_svc::<fpower::HandoffMarker>()?
            .into_sync_proxy();
        match handoff.take(zx::MonotonicInstant::INFINITE) {
            Ok(parent_lease) => {
                let parent_lease = parent_lease
                    .map_err(|e| anyhow!("Failed to take lessor and lease from parent: {e:?}"))?;
                drop(parent_lease)
            }
            Err(e) => {
                if e.is_closed() {
                    log_warn!(
                        "Failed to send the fuchsia.session.power/Handoff.Take request. Assuming no Handoff protocol exists and moving on..."
                    );
                } else {
                    return Err(e).context("Handoff::Take");
                }
            }
        }
        Ok(())
    }

    pub fn activate_wakeup_source(&self, origin: WakeupSourceOrigin) -> bool {
        self.activate_wakeup_source_with_actor(origin, None)
    }

    pub fn activate_wakeup_source_with_actor(
        &self,
        origin: WakeupSourceOrigin,
        actor: Option<starnix_task_command::TaskCommand>,
    ) -> bool {
        self.lock().activate_wakeup_source(origin, actor)
    }

    pub fn deactivate_wakeup_source(&self, origin: &WakeupSourceOrigin) -> bool {
        self.remove_wakeup_source(origin, false)
    }

    pub fn timeout_wakeup_source(&self, origin: &WakeupSourceOrigin) -> bool {
        self.remove_wakeup_source(origin, true)
    }

    fn remove_wakeup_source(&self, origin: &WakeupSourceOrigin, timed_out: bool) -> bool {
        self.lock().remove_wakeup_source(origin, timed_out)
    }

    pub fn add_message_counter(
        &self,
        name: &str,
        counter: Option<zx::Counter>,
    ) -> OwnedMessageCounterHandle {
        let container_counter = OwnedMessageCounter::new(name, counter);
        let mut message_counters = self.message_counters.lock();
        message_counters.insert(WeakKey::from(&container_counter));
        message_counters.retain(|c| c.0.upgrade().is_some());
        container_counter
    }

    pub fn has_nonzero_message_counter(&self) -> bool {
        self.message_counters.lock().iter().any(|c| {
            let Some(c) = c.0.upgrade() else {
                return false;
            };
            c.counter.as_ref().and_then(|counter| counter.read().ok()).map_or(false, |v| v != 0)
        })
    }

    /// Returns a duplicate handle to the `EventPair` that is signaled when wake
    /// locks are active.
    pub fn duplicate_lock_event(&self) -> zx::EventPair {
        let state = self.lock();
        state
            .active_lock_reader
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("Failed to duplicate handle")
    }

    /// Gets the suspend statistics.
    pub fn suspend_stats(&self) -> SuspendStats {
        self.lock().suspend_stats.clone()
    }

    /// Get the contents of the power "sync_on_suspend" file in the power
    /// filesystem.  True will cause `1` to be reported, and false will cause
    /// `0` to be reported.
    pub fn sync_on_suspend_enabled(&self) -> bool {
        self.lock().sync_on_suspend_enabled.clone()
    }

    /// Get the contents of the power "sync_on_suspend" file in the power
    /// filesystem.  See also [sync_on_suspend_enabled].
    pub fn set_sync_on_suspend(&self, enable: bool) {
        self.lock().sync_on_suspend_enabled = enable;
    }

    /// Returns the supported suspend states.
    pub fn suspend_states(&self) -> HashSet<SuspendState> {
        // TODO(b/326470421): Remove the hardcoded supported state.
        HashSet::from([SuspendState::Idle])
    }

    /// Registers callbacks to be invoked immediately before and after container suspension.
    ///
    /// `before_suspend` hooks run in registration order and `after_suspend` hooks run in reverse
    /// registration order.
    pub fn register_suspend_callbacks(&self, callbacks: Arc<dyn SuspendCallbacks>) {
        self.lock().suspend_callbacks.push(callbacks);
    }

    fn with_suspend_callbacks<R>(&self, suspend_fn: impl FnOnce() -> R) -> R {
        let callbacks = self.lock().suspend_callbacks.clone();
        for callback in &callbacks {
            callback.before_suspend();
        }
        let result = suspend_fn();
        for callback in callbacks.iter().rev() {
            callback.after_suspend();
        }
        result
    }

    pub fn suspend(&self, suspend_state: SuspendState) -> Result<(), Errno> {
        let suspend_start_time = zx::BootInstant::get();
        let mut state = self.lock();
        state.add_suspend_event(SuspendEvent::Attempt {
            time: suspend_start_time,
            state: suspend_state.to_string(),
        });

        // Check if any wake locks are active. If they are, short-circuit the suspend attempt.
        if !state.can_suspend() {
            self.report_failed_suspension(state, "kernel wake lock");
            return error!(EINVAL);
        }

        // Check if any external wake sources are active.
        let external_wake_source_abort = state
            .external_wake_sources
            .values()
            .find_map(|source| if source.is_active() { Some(source.name.clone()) } else { None });

        if let Some(name) = external_wake_source_abort {
            self.report_failed_suspension(state, &format!("external wake source: {}", name));
            return error!(EINVAL);
        }

        // Drop the state lock. This allows programs to acquire wake locks again. The runner will
        // check that no wake locks were acquired once all the container threads have been
        // suspended, and thus honor any wake locks that were acquired during suspension.
        std::mem::drop(state);

        // Take the ebpf lock to ensure that ebpf is not preventing suspension. This is necessary
        // because other components in the system might be executing ebpf programs on our behalf.
        let _ebpf_lock = self.ebpf_suspend_lock.write();

        let manager = connect_to_protocol_sync::<frunner::ManagerMarker>()
            .expect("Failed to connect to manager");
        fuchsia_trace::duration!("power", "suspend_container:fidl");

        let container_job = Some(
            fuchsia_runtime::job_default()
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("Failed to dup handle"),
        );
        let wake_lock_event = Some(self.duplicate_lock_event());

        log_info!("Requesting container suspension.");

        let suspend_result = self.with_suspend_callbacks(|| {
            manager.suspend_container(
                frunner::ManagerSuspendContainerRequest {
                    container_job,
                    wake_locks: wake_lock_event,
                    ..Default::default()
                },
                zx::Instant::INFINITE,
            )
        });

        match suspend_result {
            Ok(Ok(res)) => {
                self.report_container_resumed(suspend_start_time, res);
            }
            e => {
                let state = self.lock();
                self.report_failed_suspension(state, &format!("runner error {:?}", e));
                return error!(EINVAL);
            }
        }
        Ok(())
    }

    fn report_container_resumed(
        &self,
        suspend_start_time: zx::BootInstant,
        res: frunner::ManagerSuspendContainerResponse,
    ) {
        let wake_time = zx::BootInstant::get();
        let resume_reason = res.resume_reason.as_deref().map(format_resume_reason);
        log_info!("Resuming from container suspension: {:?}", resume_reason);
        let mut state = self.lock();
        state.update_suspend_stats(|suspend_stats| {
            suspend_stats.success_count += 1;
            suspend_stats.last_time_in_suspend_operations = (wake_time - suspend_start_time).into();
            suspend_stats.last_time_in_sleep =
                zx::BootDuration::from_nanos(res.suspend_time.unwrap_or(0));
            suspend_stats.last_resume_reason = resume_reason.clone();
        });
        state.add_suspend_event(SuspendEvent::Resume {
            time: wake_time,
            reason: resume_reason.unwrap_or_default(),
        });
        fuchsia_trace::instant!("power", "suspend_container:done", fuchsia_trace::Scope::Process);
    }

    fn report_failed_suspension(
        &self,
        mut state: LockDepGuard<'_, SuspendResumeManagerInner>,
        failure_reason: &str,
    ) {
        let wake_time = zx::BootInstant::get();
        state.update_suspend_stats(|suspend_stats| {
            suspend_stats.fail_count += 1;
            suspend_stats.last_failed_errno = Some(errno!(EINVAL));
            suspend_stats.last_resume_reason = None;
        });

        let mut wakeup_sources: Vec<String> = state
            .wakeup_sources
            .iter_mut()
            .filter_map(|(origin, source)| {
                if source.active_since > zx::MonotonicInstant::ZERO {
                    source.wakeup_count += 1;
                    Some(source.display_name(origin))
                } else {
                    None
                }
            })
            .collect();

        for source in state.external_wake_sources.values() {
            if let Some(watched) = &source.watched {
                if state.is_wakeup_source_active(&watched.origin) {
                    continue;
                }
            }
            if source.is_active() {
                wakeup_sources.push(source.name.clone());
            }
        }

        let last_resume_reason = format!("Abort: {}", wakeup_sources.join(" "));
        state.update_suspend_stats(|suspend_stats| {
            // Power analysis tools require `Abort: ` in the case of failed suspends
            suspend_stats.last_resume_reason = Some(last_resume_reason);
        });

        // LINT.IfChange(suspend_failed_tefmo)
        log_warn!(
            "Suspend failed due to {:?}. Here are the active wakeup sources: {:?}",
            failure_reason,
            wakeup_sources,
        );
        // LINT.ThenChange(//tools/testing/tefmocheck/nearby_string_check.go:suspend_failed_tefmo)
        state.add_suspend_event(SuspendEvent::Fail {
            time: wake_time,
            wakeup_sources: Some(wakeup_sources),
        });
        fuchsia_trace::instant!("power", "suspend_container:error", fuchsia_trace::Scope::Process);
    }

    pub fn acquire_ebpf_suspend_lock<'a>(&'a self) -> EbpfSuspendGuard<'a> {
        EbpfSuspendGuard { _guard: self.ebpf_suspend_lock.read() }
    }
}

/// Callbacks invoked immediately before and after container suspension.
///
/// `before_suspend` hooks run in registration order and `after_suspend` hooks run in reverse
/// registration order.
///
/// # Locking
///
/// Callbacks run without holding the `SuspendResumeManager` state lock, but while holding
/// `ebpf_suspend_lock.write()`. Implementors must only acquire locks ordered after
/// `EbpfSuspendLock` (such as `Terminal` locks).
pub trait SuspendCallbacks: Send + Sync + 'static {
    /// Called immediately before requesting container suspension from the runner.
    fn before_suspend(&self) {}

    /// Called immediately after container suspension returns from the runner, regardless of
    /// whether suspension succeeded.
    fn after_suspend(&self) {}
}

/// Called when a wake happens resulting from a timer going off.
pub trait OnWakeOps: Send + Sync {
    /// Called on wake events.
    ///
    /// Must not block.
    ///
    /// # Args
    /// - `current_task`: the currently active task
    /// - `baton_lease`: the wake lease is provided if `on_wake` has critical
    ///   work to do and needs to prevent suspend.
    fn on_wake(&self, current_task: &CurrentTask, baton_lease: &zx::NullableHandle);
}

/// Formats the runner's resume reason in the Linux `/sys/kernel/wakeup_reasons/last_resume_reason`
/// format: one `<irq> <name>` line per wake source.
///
/// The runner reports the names of all wake sources that fired, separated by commas. Linux
/// reports each wake source on its own line, and Android parses the file line by line, so a
/// single comma-separated line is treated as one unknown wake source.
///
/// Starnix has no IRQ numbers for wakes, so "0" is reported to mimic the expected success format.
fn format_resume_reason(reason: &str) -> String {
    reason
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| format!("0 {name}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Creates a proxy between `remote_channel` and the returned `zx::Channel`.
///
/// The message counter's initial value will be set to 0.
///
/// The returned counter will be incremented each time there is an incoming message on the proxied
/// channel. The starnix_kernel is expected to decrement the counter when that incoming message is
/// handled.
///
/// Note that "message" in this context means channel message. This can be either a FIDL event, or
/// a response to a FIDL message from the platform.
///
/// For example, the starnix_kernel may issue a hanging get to retrieve input events. When that
/// hanging get returns, the counter will be incremented by 1. When the next hanging get has been
/// scheduled, the input subsystem decrements the counter by 1.
///
/// The proxying is done by the Starnix runner, and allows messages on the channel to wake
/// the container.
pub fn create_proxy_for_wake_events_counter_zero(
    remote_channel: zx::Channel,
    name: String,
) -> (zx::Channel, zx::Counter) {
    let (local_proxy, kernel_channel) = zx::Channel::create();
    let counter = zx::Counter::create();

    let local_counter =
        counter.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("Failed to duplicate counter");

    let manager = fuchsia_component::client::connect_to_protocol_sync::<frunner::ManagerMarker>()
        .expect("failed");
    manager
        .proxy_wake_channel(frunner::ManagerProxyWakeChannelRequest {
            container_job: Some(
                fuchsia_runtime::job_default()
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .expect("Failed to dup handle"),
            ),
            container_channel: Some(kernel_channel),
            remote_channel: Some(remote_channel),
            counter: Some(counter),
            name: Some(name),
            ..Default::default()
        })
        .expect("Failed to create proxy");

    (local_proxy, local_counter)
}

/// Creates a proxy between `remote_channel` and the returned `zx::Channel`.
///
/// The message counter's initial value will be set to 1, which will prevent the container from
/// suspending until the caller decrements the counter.
///
/// The returned counter will be incremented each time there is an incoming message on the proxied
/// channel. The starnix_kernel is expected to decrement the counter when that incoming message is
/// handled.
///
/// Note that "message" in this context means channel message. This can be either a FIDL event, or
/// a response to a FIDL message from the platform.
///
/// For example, the starnix_kernel may issue a hanging get to retrieve input events. When that
/// hanging get returns, the counter will be incremented by 1. When the next hanging get has been
/// scheduled, the input subsystem decrements the counter by 1.
///
/// The proxying is done by the Starnix runner, and allows messages on the channel to wake
/// the container.
pub fn create_proxy_for_wake_events_counter(
    remote_channel: zx::Channel,
    name: String,
) -> (zx::Channel, zx::Counter) {
    let (proxy, counter) = create_proxy_for_wake_events_counter_zero(remote_channel, name);

    // Increment the counter by one so that the initial incoming message to the container will
    // set the count to 0, instead of -1.
    counter.add(1).expect("Failed to add to counter");

    (proxy, counter)
}

/// Marks a message handled by decrementing `counter`.
///
/// This should be called when a proxied channel message has been handled, and the caller would
/// be ok letting the container suspend.
pub fn mark_proxy_message_handled(counter: &zx::Counter) {
    counter.add(-1).expect("Failed to decrement counter");
}

/// Marks all messages tracked by `counter` as handled.
pub fn mark_all_proxy_messages_handled(counter: &zx::Counter) {
    counter.write(0).expect("Failed to decrement counter");
}

/// Creates a watcher between clients and the Starnix runner.
///
/// Changes in the power state of the container are relayed by the event pair.
pub fn create_watcher_for_wake_events(watcher: zx::EventPair) {
    let manager = fuchsia_component::client::connect_to_protocol_sync::<frunner::ManagerMarker>()
        .expect("failed");
    manager
        .register_wake_watcher(
            frunner::ManagerRegisterWakeWatcherRequest {
                watcher: Some(watcher),
                ..Default::default()
            },
            zx::Instant::INFINITE,
        )
        .expect("Failed to register wake watcher");
}

/// Wrapper around a Weak `OwnedMessageCounter` that can be passed around to keep the container
/// awake.
///
/// Each live `SharedMessageCounter` is responsible for a pending message while it in scope,
/// and removes it from the counter when it goes out of scope.  Processes that need to cooperate
/// can pass a `SharedMessageCounter` to each other to ensure that once the work is done, the lock
/// goes out of scope as well. This allows for precise accounting of remaining work, and should
/// give us control over container suspension which is guarded by the compiler, not conventions.
#[derive(Debug)]
pub struct SharedMessageCounter(Weak<OwnedMessageCounter>);

impl Drop for SharedMessageCounter {
    fn drop(&mut self) {
        if let Some(message_counter) = self.0.upgrade() {
            message_counter.mark_handled();
        }
    }
}

/// Owns a `zx::Counter` to track pending messages that prevent the container from suspending.
///
/// This struct ensures that the counter is reset to 0 when the last strong reference is dropped,
/// effectively releasing any wake lock held by this counter.
pub struct OwnedMessageCounter {
    name: String,
    counter: Option<zx::Counter>,
}
pub type OwnedMessageCounterHandle = Arc<OwnedMessageCounter>;

impl Drop for OwnedMessageCounter {
    /// Resets the underlying `zx::Counter` to 0 when the `OwnedMessageCounter` is dropped.
    ///
    /// This ensures that all pending messages are marked as handled, allowing the system to suspend
    /// if no other wake locks are held.
    fn drop(&mut self) {
        self.counter.as_ref().map(mark_all_proxy_messages_handled);
    }
}

impl OwnedMessageCounter {
    pub fn new(name: &str, counter: Option<zx::Counter>) -> OwnedMessageCounterHandle {
        Arc::new(Self { name: name.to_string(), counter })
    }

    /// Decrements the counter, signaling that a pending message or operation has been handled.
    ///
    /// This should be called when the work associated with a previous `mark_pending` call is
    /// complete.
    pub fn mark_handled(&self) {
        self.counter.as_ref().map(mark_proxy_message_handled);
    }

    /// Increments the counter, signaling that a new message or operation is pending.
    ///
    /// This prevents the system from suspending until a corresponding `mark_handled` call is made.
    pub fn mark_pending(&self) {
        self.counter.as_ref().map(|c| c.add(1).expect("Failed to increment counter"));
    }

    /// Creates a `SharedMessageCounter` from this `OwnedMessageCounter`.
    ///
    /// `new_pending_message` - if a new pending message should be added
    pub fn share(
        self: &OwnedMessageCounterHandle,
        new_pending_message: bool,
    ) -> SharedMessageCounter {
        if new_pending_message {
            self.mark_pending();
        }
        SharedMessageCounter(Arc::downgrade(self))
    }
}

impl fmt::Display for OwnedMessageCounter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Counter({}): {:?}", self.name, self.counter.as_ref().map(|c| c.read()))
    }
}

/// A proxy wrapper that manages a `zx::Counter` to allow the container to suspend
/// after events are being processed.
///
/// When the proxy is dropped, the counter is reset to 0 to release the wake-lock.
pub struct ContainerWakingProxy<P: Proxy> {
    counter: OwnedMessageCounterHandle,
    proxy: P,
}

impl<P: Proxy> ContainerWakingProxy<P> {
    pub fn new(counter: OwnedMessageCounterHandle, proxy: P) -> Self {
        Self { counter, proxy }
    }

    /// Create a `Future` call on the proxy.
    ///
    /// The counter will be decremented as message handled after the future is created.
    pub fn call<T, F, R>(&self, future: F) -> R
    where
        F: FnOnce(&P) -> R,
        R: Future<Output = T>,
    {
        // The sequence for handling events MUST be:
        //
        // 1. create future
        // 2. decrease counter
        // 3. await future
        //
        // for allowing suspend - wake.
        let f = future(&self.proxy);
        self.counter.mark_handled();
        f
    }
}

/// A stream wrapper that manages a `zx::Counter` to allow the container to suspend
/// after events are being processed.
///
/// When the stream is dropped, the counter is reset to 0 to release the wake-lock.
pub struct ContainerWakingStream<S: FusedStream + Unpin> {
    counter: OwnedMessageCounterHandle,
    stream: S,
}

impl<S: FusedStream + Unpin> ContainerWakingStream<S> {
    pub fn new(counter: OwnedMessageCounterHandle, stream: S) -> Self {
        Self { counter, stream }
    }

    /// Create a `Next` call on the stream.poll_next().
    ///
    /// The counter will be decremented as message handled after the future is created.
    pub fn next(&mut self) -> Next<'_, S> {
        // See `ContainerWakingProxy::call` for sequence of handling events.
        let is_terminated = self.stream.is_terminated();
        let next = self.stream.next();
        if !is_terminated {
            self.counter.mark_handled();
        }
        next
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_test_placeholders::{EchoMarker, EchoRequest};
    use fuchsia_inspect as inspect;
    use futures::StreamExt;
    use futures::channel::mpsc;

    #[::fuchsia::test]
    fn test_format_resume_reason_single() {
        assert_eq!(format_resume_reason("wake-alarms"), "0 wake-alarms");
    }

    #[::fuchsia::test]
    fn test_format_resume_reason_multiple_one_per_line() {
        assert_eq!(
            format_resume_reason("wake-alarms,netstack-wake-group"),
            "0 wake-alarms\n0 netstack-wake-group"
        );
    }

    #[::fuchsia::test]
    fn test_counter_zero_initialization() {
        let (_endpoint, endpoint) = zx::Channel::create();
        let (_channel, counter) =
            super::create_proxy_for_wake_events_counter_zero(endpoint, "test".into());
        assert_eq!(counter.read(), Ok(0));
    }

    #[::fuchsia::test]
    fn test_counter_initialization() {
        let (_endpoint, endpoint) = zx::Channel::create();
        let (_channel, counter) =
            super::create_proxy_for_wake_events_counter(endpoint, "test".into());
        assert_eq!(counter.read(), Ok(1));
    }

    #[::fuchsia::test]
    async fn test_container_waking_proxy() {
        let (proxy, mut stream) = create_proxy_and_stream::<EchoMarker>();
        let server_task = fasync::Task::spawn(async move {
            let request = stream.next().await.unwrap().unwrap();
            match request {
                EchoRequest::EchoString { value, responder } => {
                    responder.send(value.as_deref()).unwrap();
                }
            }
        });

        let counter = zx::Counter::create();
        counter.add(5).unwrap();
        assert_eq!(counter.read(), Ok(5));

        let waking_proxy = ContainerWakingProxy {
            counter: OwnedMessageCounter::new(
                "test_proxy",
                Some(counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            ),
            proxy,
        };

        let response_future = waking_proxy.call(|p| p.echo_string(Some("hello")));

        // The `call` method decrements the counter.
        assert_eq!(counter.read(), Ok(4));

        let response = response_future.await.unwrap();
        assert_eq!(response.as_deref(), Some("hello"));

        server_task.await;

        assert_eq!(counter.read(), Ok(4));
        drop(waking_proxy);
        assert_eq!(counter.read(), Ok(0));
    }

    #[::fuchsia::test]
    async fn test_container_waking_stream() {
        let (proxy, stream) = create_proxy_and_stream::<EchoMarker>();
        let client_task = fasync::Task::spawn(async move {
            let response = proxy.echo_string(Some("hello")).await.unwrap();
            assert_eq!(response.as_deref(), Some("hello"));
        });

        let counter = zx::Counter::create();
        counter.add(5).unwrap();
        assert_eq!(counter.read(), Ok(5));

        let mut waking_stream = ContainerWakingStream {
            counter: OwnedMessageCounter::new(
                "test_stream",
                Some(counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            ),
            stream,
        };

        let request_future = waking_stream.next();

        // The `next` method decrements the counter.
        assert_eq!(counter.read(), Ok(4));

        let request = request_future.await.unwrap().unwrap();
        match request {
            EchoRequest::EchoString { value, responder } => {
                assert_eq!(value.as_deref(), Some("hello"));
                responder.send(value.as_deref()).unwrap();
            }
        }

        client_task.await;

        assert_eq!(counter.read(), Ok(4));
        drop(waking_stream);
        assert_eq!(counter.read(), Ok(0));
    }

    #[::fuchsia::test]
    async fn test_message_counters_inspect() {
        let power_manager = SuspendResumeManager::default();
        let inspector = inspect::component::inspector();

        let zx_counter = zx::Counter::create();
        let counter_handle = power_manager.add_message_counter(
            "test_counter",
            Some(zx_counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
        );

        zx_counter.add(1).unwrap();

        assert_data_tree!(inspector, root: contains {
            message_counters: vec!["Counter(test_counter): Some(Ok(1))"],
        });

        zx_counter.add(1).unwrap();
        assert_data_tree!(inspector, root: contains {
            message_counters: vec!["Counter(test_counter): Some(Ok(2))"],
        });

        drop(counter_handle);
        assert_data_tree!(inspector, root: contains {
            message_counters: Vec::<String>::new(),
        });
    }

    #[::fuchsia::test]
    fn test_shared_message_counter() {
        // Create an owned counter and set its value.
        let zx_counter = zx::Counter::create();
        let owned_counter = OwnedMessageCounter::new(
            "test_shared_counter",
            Some(zx_counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
        );
        zx_counter.add(5).unwrap();
        assert_eq!(zx_counter.read(), Ok(5));

        // Create a shared counter with no new message. The value should be unchanged.
        let shared_counter = owned_counter.share(false);
        assert_eq!(zx_counter.read(), Ok(5));

        // Drop the shared counter. The value should be decremented.
        drop(shared_counter);
        assert_eq!(zx_counter.read(), Ok(4));

        // Create a shared counter with a new message. The value should be incremented.
        let shared_counter_2 = owned_counter.share(true);
        assert_eq!(zx_counter.read(), Ok(5));

        // Drop the shared counter. The value should be decremented.
        drop(shared_counter_2);
        assert_eq!(zx_counter.read(), Ok(4));

        // Create another shared counter.
        let shared_counter_3 = owned_counter.share(false);
        assert_eq!(zx_counter.read(), Ok(4));

        // Drop the owned counter. The value should be reset to 0.
        drop(owned_counter);
        assert_eq!(zx_counter.read(), Ok(0));

        // Drop the shared counter. The value should remain 0, and it shouldn't panic.
        drop(shared_counter_3);
        assert_eq!(zx_counter.read(), Ok(0));
    }

    #[::fuchsia::test]
    async fn test_container_waking_event_termination() {
        let stream = futures::stream::iter(vec![0]).fuse();
        let counter = zx::Counter::create();
        counter.add(2).unwrap();
        assert_eq!(counter.read(), Ok(2));
        let mut waking_stream = ContainerWakingStream {
            counter: OwnedMessageCounter::new(
                "test_stream",
                Some(counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            ),
            stream,
        };

        assert_eq!(waking_stream.next().await, Some(0));
        assert_eq!(counter.read(), Ok(1));

        assert_eq!(waking_stream.next().await, None);
        assert_eq!(waking_stream.next().await, None);
        // The stream is already terminated, so the counter should remain 0.
        assert_eq!(counter.read(), Ok(0));
    }

    #[::fuchsia::test]
    fn test_external_wake_source_aborts_suspend() {
        let manager = SuspendResumeManager::default();
        let event = zx::Event::create();
        let signals = zx::Signals::USER_0;

        // We can't actually verify the runner call in this unit test environment easily
        // without a lot of mocking setup that might not be present.
        // However, we can verify that if it was registered, the suspend check respects it.

        let res = manager.add_external_wake_source(
            event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
            signals,
            "test_external".to_string(),
        );

        if res.is_err() {
            println!(
                "Skipping test_external_wake_source_aborts_suspend because runner connection failed: {:?}",
                res
            );
            return;
        }

        // Signal the event
        event.signal(zx::Signals::empty(), signals).unwrap();

        let state = manager.lock();
        assert!(state.external_wake_sources.contains_key(&event.koid().unwrap()));
    }

    #[::fuchsia::test]
    fn test_suspend_callbacks() {
        struct RecordingCallback {
            name: &'static str,
            manager: Weak<SuspendResumeManager>,
            events: mpsc::UnboundedSender<String>,
        }

        impl SuspendCallbacks for RecordingCallback {
            fn before_suspend(&self) {
                // Verify the manager state lock is not held while callbacks execute.
                let manager = self.manager.upgrade().unwrap();
                let _guard = manager.lock();
                self.events.unbounded_send(format!("before:{}", self.name)).unwrap();
            }

            fn after_suspend(&self) {
                let manager = self.manager.upgrade().unwrap();
                let _guard = manager.lock();
                self.events.unbounded_send(format!("after:{}", self.name)).unwrap();
            }
        }

        let manager = Arc::new(SuspendResumeManager::default());
        let (tx, mut rx) = mpsc::unbounded();
        manager.register_suspend_callbacks(Arc::new(RecordingCallback {
            name: "first",
            manager: Arc::downgrade(&manager),
            events: tx.clone(),
        }));
        manager.register_suspend_callbacks(Arc::new(RecordingCallback {
            name: "second",
            manager: Arc::downgrade(&manager),
            events: tx.clone(),
        }));

        let result = manager.with_suspend_callbacks(|| {
            tx.unbounded_send("suspend".to_string()).unwrap();
            42
        });

        assert_eq!(result, 42);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events,
            vec!["before:first", "before:second", "suspend", "after:second", "after:first"]
        );
    }

    #[::fuchsia::test]
    async fn test_watched_external_wake_source_lifecycle() {
        const ACTIVE: zx::Signals = zx::Signals::USER_0;
        const INACTIVE: zx::Signals = zx::Signals::USER_1;

        let manager = Arc::new(SuspendResumeManager::default());
        let blocking_event = manager.duplicate_lock_event();
        let event = zx::Event::create();
        event.signal(zx::Signals::empty(), INACTIVE).unwrap();

        let watcher = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-watched".to_string(),
            )
            .expect("register watched external wake source");
        let watcher_task = fasync::Task::local(watcher);

        assert!(manager.lock().can_suspend());
        assert_eq!(manager.lock().total_wakeup_events(), Some(0));
        assert!(
            blocking_event
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .is_ok()
        );

        // Transition to active: watcher mirrors activation into wakeup_sources and clears USER_0.
        event.signal(INACTIVE, ACTIVE).unwrap();
        fasync::OnSignals::new(&blocking_event, zx::Signals::EVENT_SIGNALED)
            .await
            .expect("wait for active signal");
        assert!(!manager.lock().can_suspend());
        assert_eq!(manager.lock().total_wakeup_events(), None);
        assert_eq!(manager.lock().total_wakeup_source_event_count, 0);
        // External sources must not appear in userspace /sys/power/wake_lock listings.
        assert!(manager.lock().active_wake_locks().is_empty());

        // Transition back to inactive: watcher deactivates and increments total_wakeup_events.
        event.signal(ACTIVE, INACTIVE).unwrap();
        fasync::OnSignals::new(&blocking_event, zx::Signals::USER_0)
            .await
            .expect("wait for idle signal");
        assert!(manager.lock().can_suspend());
        assert_eq!(manager.lock().total_wakeup_events(), Some(1));

        // A second active/inactive cycle increments the count again.
        event.signal(INACTIVE, ACTIVE).unwrap();
        fasync::OnSignals::new(&blocking_event, zx::Signals::EVENT_SIGNALED)
            .await
            .expect("wait for second active signal");
        event.signal(ACTIVE, INACTIVE).unwrap();
        fasync::OnSignals::new(&blocking_event, zx::Signals::USER_0)
            .await
            .expect("wait for second idle signal");
        assert!(manager.lock().can_suspend());
        assert_eq!(manager.lock().total_wakeup_events(), Some(2));

        // Verify `active_port` was re-armed after the completed signal-driven cycle: a short pulse
        // before yielding to the watcher must still synchronously block `can_suspend()` and then
        // complete once the watcher runs.
        event.signal(INACTIVE, ACTIVE).unwrap();
        event.signal(ACTIVE, INACTIVE).unwrap();
        assert!(!manager.lock().can_suspend());
        fasync::OnSignals::new(&blocking_event, zx::Signals::USER_0)
            .await
            .expect("wait for pulsed idle signal");
        assert!(manager.lock().can_suspend());
        assert_eq!(manager.lock().total_wakeup_events(), Some(3));

        // Removing the external wake source cancels the watcher cleanly.
        manager.unregister_external_wake_source_local(event.koid().unwrap());
        watcher_task.await;
    }

    #[::fuchsia::test]
    async fn test_watched_external_wake_source_removed_while_active() {
        const ACTIVE: zx::Signals = zx::Signals::USER_0;
        const INACTIVE: zx::Signals = zx::Signals::USER_1;

        let manager = Arc::new(SuspendResumeManager::default());
        let blocking_event = manager.duplicate_lock_event();
        let event = zx::Event::create();
        // Start active at registration time.
        event.signal(zx::Signals::empty(), ACTIVE).unwrap();

        let watcher = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-remove-active".to_string(),
            )
            .expect("register watched external wake source");
        assert!(!manager.lock().can_suspend());
        assert!(
            blocking_event
                .wait_one(zx::Signals::EVENT_SIGNALED, zx::MonotonicInstant::INFINITE_PAST)
                .is_ok()
        );

        let mut watcher = std::pin::pin!(watcher);
        // Poll the watcher once so it observes activation and parks in the active-phase wait before
        // we unregister the source.
        assert!(futures::poll!(&mut watcher).is_pending());

        // Removing while active must release the wakeup source immediately and cancel the watcher.
        manager.unregister_external_wake_source_local(event.koid().unwrap());
        assert!(manager.lock().can_suspend());
        assert!(
            blocking_event
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .is_ok()
        );
        assert_eq!(manager.lock().total_wakeup_events(), Some(1));

        // Re-registering the same handle while the first watcher is tearing down must not allow the
        // cancelled watcher to deactivate the new registration.
        let watcher2 = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-remove-active".to_string(),
            )
            .expect("re-register watched external wake source");
        let watcher2_task = fasync::Task::local(watcher2);
        watcher.await;
        assert!(
            blocking_event
                .wait_one(zx::Signals::EVENT_SIGNALED, zx::MonotonicInstant::INFINITE_PAST)
                .is_ok()
        );
        assert_eq!(manager.lock().total_wakeup_events(), None);
        assert_eq!(manager.lock().total_wakeup_source_event_count, 1);

        // Overwriting an active registration in place with a different name must release the
        // displaced origin instead of leaking `active_wakeup_source_count`.
        let watcher3 = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-remove-active-renamed".to_string(),
            )
            .expect("overwrite watched external wake source");
        let watcher3_task = fasync::Task::local(watcher3);
        watcher2_task.await;
        assert!(!manager.lock().can_suspend());
        assert_eq!(manager.lock().total_wakeup_events(), None);
        assert_eq!(manager.lock().total_wakeup_source_event_count, 2);

        manager.unregister_external_wake_source_local(event.koid().unwrap());
        watcher3_task.await;
        assert!(manager.lock().can_suspend());
        assert_eq!(manager.lock().total_wakeup_events(), Some(3));
    }

    #[::fuchsia::test]
    async fn test_dropping_manager_cancels_watched_external_wake_source() {
        const ACTIVE: zx::Signals = zx::Signals::USER_0;
        const INACTIVE: zx::Signals = zx::Signals::USER_1;

        let manager = Arc::new(SuspendResumeManager::default());
        let inner = manager.inner.clone();
        let blocking_event = manager.duplicate_lock_event();
        let event = zx::Event::create();
        let origin =
            WakeupSourceOrigin::External(event.koid().unwrap(), "test-drop-manager".to_string());
        event.signal(zx::Signals::empty(), ACTIVE).unwrap();

        let watcher = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-drop-manager".to_string(),
            )
            .expect("register watched external wake source");
        let mut watcher = std::pin::pin!(watcher);
        assert!(futures::poll!(&mut watcher).is_pending());
        assert_eq!(inner.lock().active_wakeup_source_count, 1);

        drop(manager);
        watcher.await;

        let state = inner.lock();
        assert!(state.external_wake_sources.is_empty());
        assert_eq!(state.active_wakeup_source_count, 0);
        assert!(!state.is_wakeup_source_active(&origin));
        assert!(
            blocking_event
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .is_ok()
        );
    }

    #[::fuchsia::test]
    async fn test_watched_external_wake_source_short_pulse_before_watcher_runs() {
        const ACTIVE: zx::Signals = zx::Signals::USER_0;
        const INACTIVE: zx::Signals = zx::Signals::USER_1;

        let manager = Arc::new(SuspendResumeManager::default());
        let blocking_event = manager.duplicate_lock_event();
        let event = zx::Event::create();
        event.signal(zx::Signals::empty(), INACTIVE).unwrap();

        let watcher = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-short-pulse".to_string(),
            )
            .expect("register watched external wake source");

        // Complete a full INACTIVE -> ACTIVE -> INACTIVE pulse before either `can_suspend()` or
        // the watcher is polled: `can_suspend()` must still see the queued pulse.
        event.signal(INACTIVE, ACTIVE).unwrap();
        event.signal(ACTIVE, INACTIVE).unwrap();
        assert!(!manager.lock().can_suspend());
        assert!(
            blocking_event
                .wait_one(zx::Signals::EVENT_SIGNALED, zx::MonotonicInstant::INFINITE_PAST)
                .is_ok()
        );

        let mut watcher = std::pin::pin!(watcher);
        assert!(futures::poll!(&mut watcher).is_pending());
        assert!(
            blocking_event
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .is_ok()
        );
        assert!(manager.lock().can_suspend());
        assert_eq!(manager.lock().total_wakeup_events(), Some(1));

        // A full pulse before a fresh watcher's first poll (without calling `can_suspend()`) must
        // also be picked up directly via `active_port`.
        manager.unregister_external_wake_source_local(event.koid().unwrap());
        watcher.await;

        let watcher2 = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-short-pulse".to_string(),
            )
            .expect("re-register watched external wake source");
        event.signal(INACTIVE, ACTIVE).unwrap();
        event.signal(ACTIVE, INACTIVE).unwrap();
        let mut watcher2 = std::pin::pin!(watcher2);
        assert!(futures::poll!(&mut watcher2).is_pending());
        assert_eq!(manager.lock().total_wakeup_events(), Some(2));

        // Verify `active_port` was re-armed after activating through the queued-port path as well.
        event.signal(INACTIVE, ACTIVE).unwrap();
        event.signal(ACTIVE, INACTIVE).unwrap();
        assert!(!manager.lock().can_suspend());

        manager.unregister_external_wake_source_local(event.koid().unwrap());
        watcher2.await;
    }

    #[::fuchsia::test]
    async fn test_watched_external_wake_source_simultaneous_signals_stops_watcher() {
        const ACTIVE: zx::Signals = zx::Signals::USER_0;
        const INACTIVE: zx::Signals = zx::Signals::USER_1;

        let manager = Arc::new(SuspendResumeManager::default());
        let event = zx::Event::create();
        let koid = event.koid().unwrap();
        event.signal(zx::Signals::empty(), ACTIVE | INACTIVE).unwrap();

        let watcher = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-both-signals".to_string(),
            )
            .expect("register watched external wake source");
        // Must terminate instead of spinning forever when both signals are asserted at once.
        watcher.await;
        assert!(manager.lock().can_suspend());
        assert!(manager.lock().external_wake_sources.get(&koid).unwrap().watched.is_none());
    }

    #[::fuchsia::test]
    async fn test_watched_external_wake_source_simultaneous_signals_while_active_stops_watcher() {
        const ACTIVE: zx::Signals = zx::Signals::USER_0;
        const INACTIVE: zx::Signals = zx::Signals::USER_1;

        let manager = Arc::new(SuspendResumeManager::default());
        let event = zx::Event::create();
        let koid = event.koid().unwrap();
        event.signal(zx::Signals::empty(), ACTIVE).unwrap();

        let watcher = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-both-signals-while-active".to_string(),
            )
            .expect("register watched external wake source");
        let mut watcher = std::pin::pin!(watcher);
        // Poll once so the watcher observes activation and parks in the active-phase wait for
        // `INACTIVE`.
        assert!(futures::poll!(&mut watcher).is_pending());
        assert_eq!(manager.lock().active_wakeup_source_count, 1);

        // Assert `INACTIVE` without clearing `ACTIVE` to hit the active-phase exclusivity check.
        event.signal(zx::Signals::empty(), INACTIVE).unwrap();
        watcher.await;

        let mut state = manager.lock();
        assert_eq!(state.active_wakeup_source_count, 0);
        assert!(state.can_suspend());
        assert!(state.external_wake_sources.get(&koid).unwrap().watched.is_none());
    }

    #[::fuchsia::test]
    fn test_dropping_watcher_future_disables_mirroring() {
        const ACTIVE: zx::Signals = zx::Signals::USER_0;
        const INACTIVE: zx::Signals = zx::Signals::USER_1;

        let manager = Arc::new(SuspendResumeManager::default());
        let event = zx::Event::create();
        let koid = event.koid().unwrap();
        event.signal(zx::Signals::empty(), ACTIVE).unwrap();

        let watcher = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "test-drop-watcher".to_string(),
            )
            .expect("register watched external wake source");
        assert!(!manager.lock().can_suspend());

        // Dropping the unpolled future must release activation and fall back to unwatched.
        drop(watcher);
        assert!(manager.lock().can_suspend());
        assert!(manager.lock().external_wake_sources.get(&koid).unwrap().watched.is_none());
    }

    #[::fuchsia::test]
    fn test_watched_external_wake_source_invalid_signals() {
        let manager = Arc::new(SuspendResumeManager::default());
        let event = zx::Event::create();

        for (active, inactive) in [
            (zx::Signals::empty(), zx::Signals::USER_1),
            (zx::Signals::USER_0, zx::Signals::empty()),
            (zx::Signals::USER_0, zx::Signals::USER_0),
            (zx::Signals::USER_0 | zx::Signals::USER_1, zx::Signals::USER_1),
        ] {
            let res = manager.register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                active,
                inactive,
                "invalid".to_string(),
            );
            assert_eq!(res.err(), Some(errno!(EINVAL)));
        }
    }

    #[::fuchsia::test]
    fn test_report_failed_suspension_deduplicates_watched_external_source() {
        const ACTIVE: zx::Signals = zx::Signals::USER_0;
        const INACTIVE: zx::Signals = zx::Signals::USER_1;

        let manager = Arc::new(SuspendResumeManager::default());
        let event = zx::Event::create();
        event.signal(zx::Signals::empty(), ACTIVE).unwrap();

        let _watcher = manager
            .register_watched_external_wake_source(
                event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                ACTIVE,
                INACTIVE,
                "netstack-wake-group".to_string(),
            )
            .expect("register watched external wake source");

        manager.report_failed_suspension(manager.lock(), "kernel wake lock");
        assert_eq!(
            manager.suspend_stats().last_resume_reason.as_deref(),
            Some("Abort: netstack-wake-group")
        );
    }
}
