// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Discovery, connection management, and cached residency querying for
//! `fuchsia.hardware.power.stats.Service` providers.
//!
//! # Service Model
//!
//! Multiple independent Fuchsia Driver Framework drivers may publish instances of
//! `fuchsia.hardware.power.stats.Service` concurrently, each serving a distinct set of named power
//! entities over its `Device` protocol. All registrations on a [`Kernel`] share a single
//! [`ServiceWatcher`] subscription: each discovered service instance is connected and queried once
//! via `Device.GetEntities` (bounded by a short RPC timeout), and the resulting
//! [`PowerStatsProvider`] (both its `Device` channel and its `GetStats` cache) is shared across
//! all Starnix subscribers. Providers are assumed to report their complete, static entity set as
//! soon as they publish, and failed or timed-out queries are not retried unless the instance is
//! re-published.
//!
//! # Querying and Caching
//!
//! `Device.GetStats` fetches residency snapshots for all entities served by a provider in one RPC.
//! [`PowerStatsProvider::entity_stats`] reuses the most recent `GetStats` outcome for a short TTL
//! on the boot timeline, rejects entity names absent from the provider's advertised entity set
//! immediately with `EIO` without issuing an RPC, and performs blocking synchronous FIDL IPC
//! (bounded by the RPC timeout), so it must only be called from blocking syscall or worker
//! threads, never on the kernel's main async executor.
//!
//! Timeouts and disconnections are handled differently:
//!
//! * **Transient timeout (`ZX_ERR_TIMED_OUT`):** A timed-out `DeviceSynchronousProxy` is never
//!   reused (otherwise late replies remain unread on the Zircon channel). The channel is discarded
//!   rather than reused (released once any monitor and in-flight callers drop their clones), `EIO`
//!   is cached for the cache TTL, and the next read after the cache TTL opens a fresh `Device`
//!   channel lazily from the retained `ServiceProxy` without tearing down subscribers.
//! * **Fatal disconnect (`ZX_CHANNEL_PEER_CLOSED` or service removal):** Peer closure on the
//!   active `Device` channel or removal of the driver's service directory entry tears down all
//!   subscribers and releases the retained `ServiceProxy` permanently for that provider instance.

use fidl::endpoints::{Proxy as _, SynchronousProxy as _};
use fidl_fuchsia_hardware_power_stats as fpowerstats;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use futures::StreamExt as _;
use futures::channel::mpsc;
use futures::future::{Either, select};
use starnix_core::device::service_watcher::{
    ScopedSubscriber, ServiceBindingScope, ServiceWatcher,
};
use starnix_core::task::{CurrentTask, Kernel};
use starnix_logging::log_warn;
use starnix_sync::{
    LockDepMutex, LockGuarded, PowerStatsRegistryLock, PowerStatsSnapshotCacheLock,
    PowerStatsSubscriberLock,
};
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use std::collections::HashMap;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// How long to wait for a power stats provider to respond to a FIDL request before failing.
const PROVIDER_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(1);

/// How long to reuse a `GetStats` snapshot across back-to-back per-entity sysfs reads.
///
/// Uses the boot timeline so system suspend advances cache age alongside hardware residency
/// counters.
const STATS_CACHE_TTL: zx::BootDuration = zx::BootDuration::from_millis(50);

/// Result of one `GetStats` call.
#[derive(Debug)]
struct CachedStats {
    /// Order in which the `GetStats` call was issued.
    generation: u64,
    /// Boot instant at which the reply arrived, minus any time the system spent suspended during
    /// the call.
    fetched_at: zx::BootInstant,
    /// Stats by entity name, or `None` if the `GetStats` call failed.
    by_entity: Option<HashMap<String, fpowerstats::Stats>>,
}

type ProxyMonitorSender = mpsc::UnboundedSender<Option<Arc<fpowerstats::DeviceSynchronousProxy>>>;

/// Reconnect handles retained by a discovered [`PowerStatsProvider`] so it can lazily reopen
/// `Device` after a transient `GetStats` timeout, notifying `monitor_tx` whenever the active
/// `Device` proxy is cleared or swapped.
struct ReconnectState {
    service_proxy: Arc<fpowerstats::ServiceProxy>,
    monitor_tx: ProxyMonitorSender,
}

/// Connection state and most recent `GetStats` result of a [`PowerStatsProvider`].
///
/// The four `(proxy.is_some(), reconnect.is_some())` states map cleanly to:
/// - `(true, false)`: fixed `Device` channel (e.g. injected by tests) with no reconnect path.
/// - `(true, true)`: managed service instance with an active `Device` channel.
/// - `(false, true)`: managed service instance paused after a transient `GetStats` timeout.
/// - `(false, false)`: permanently disconnected (fatal teardown or timeout on a fixed channel).
struct StatsCache {
    proxy: Option<Arc<fpowerstats::DeviceSynchronousProxy>>,
    reconnect: Option<ReconnectState>,
    /// Generation of the most recently issued `GetStats` call.
    last_generation: u64,
    cached: Option<CachedStats>,
}

impl StatsCache {
    fn new(
        proxy: Option<Arc<fpowerstats::DeviceSynchronousProxy>>,
        reconnect: Option<ReconnectState>,
    ) -> Self {
        Self { proxy, reconnect, last_generation: 0, cached: None }
    }
}

impl std::fmt::Debug for StatsCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatsCache")
            .field("has_proxy", &self.proxy.is_some())
            .field("has_service_proxy", &self.reconnect.is_some())
            .field("last_generation", &self.last_generation)
            .field("cached", &self.cached)
            .finish()
    }
}

enum StatsConnection {
    Connected(Arc<fpowerstats::DeviceSynchronousProxy>),
    Reconnect(Arc<fpowerstats::ServiceProxy>),
}

struct PreparedProvider {
    provider: Arc<PowerStatsProvider>,
    proxy_monitor_rx: mpsc::UnboundedReceiver<Option<Arc<fpowerstats::DeviceSynchronousProxy>>>,
}

/// Clock readings and RPC timeout configuration for `GetStats` caching.
trait CacheClock {
    /// Current boot instant.
    fn now(&self) -> zx::BootInstant;
    /// Total time the system has spent suspended since boot.
    fn suspended_time(&self) -> zx::BootDuration;
    /// Timeout applied to `Device.GetStats` calls.
    fn provider_timeout(&self) -> zx::MonotonicDuration {
        PROVIDER_TIMEOUT
    }
}

/// [`CacheClock`] that reads the system clocks.
struct SystemClock;

impl CacheClock for SystemClock {
    fn now(&self) -> zx::BootInstant {
        zx::BootInstant::get()
    }

    fn suspended_time(&self) -> zx::BootDuration {
        starnix_core::power::suspended_time()
    }
}

/// Connected `fuchsia.hardware.power.stats.Service` provider instance with its discovered entity
/// metadata and short-lived `GetStats` snapshot cache.
#[derive(Debug)]
pub struct PowerStatsProvider {
    instance_name: String,
    entities: HashMap<String, fpowerstats::Entity>,
    cache: LockDepMutex<StatsCache, PowerStatsSnapshotCacheLock>,
}

impl PowerStatsProvider {
    /// Creates a [`PowerStatsProvider`] backed by `proxy` for `instance_name` advertising
    /// `entity_names` with empty state lists.
    ///
    /// Commonly used by tests injecting a fake `Device` channel without going through
    /// [`ServiceWatcher`]. Queries for entity names absent from `entity_names` fail immediately
    /// with `EIO` without issuing `GetStats`.
    pub fn new(
        instance_name: impl Into<String>,
        entity_names: impl IntoIterator<Item = impl Into<String>>,
        proxy: fpowerstats::DeviceSynchronousProxy,
    ) -> Self {
        Self::from_parts(
            instance_name,
            entity_names
                .into_iter()
                .map(|name| fpowerstats::Entity { name: name.into(), states: Vec::new() }),
            Some(Arc::new(proxy)),
            /* reconnect = */ None,
        )
    }

    fn from_service_instance(
        instance_name: impl Into<String>,
        entities: impl IntoIterator<Item = fpowerstats::Entity>,
        proxy: fpowerstats::DeviceSynchronousProxy,
        service_proxy: Arc<fpowerstats::ServiceProxy>,
    ) -> PreparedProvider {
        let initial_proxy = Arc::new(proxy);
        let (monitor_tx, proxy_monitor_rx) = mpsc::unbounded();
        monitor_tx
            .unbounded_send(Some(initial_proxy.clone()))
            .expect("new unbounded monitor channel is open");
        let provider = Arc::new(Self::from_parts(
            instance_name,
            entities,
            Some(initial_proxy),
            Some(ReconnectState { service_proxy, monitor_tx }),
        ));
        PreparedProvider { provider, proxy_monitor_rx }
    }

    fn from_parts(
        instance_name: impl Into<String>,
        entities: impl IntoIterator<Item = fpowerstats::Entity>,
        proxy: Option<Arc<fpowerstats::DeviceSynchronousProxy>>,
        reconnect: Option<ReconnectState>,
    ) -> Self {
        let instance_name = instance_name.into();
        let mut entity_map = HashMap::new();
        for entity in entities {
            if let Some(prev) = entity_map.insert(entity.name.clone(), entity) {
                log_warn!(
                    "Power stats provider {instance_name} reported duplicate entity {}",
                    prev.name
                );
            }
        }
        Self {
            instance_name,
            entities: entity_map,
            cache: LockDepMutex::new(StatsCache::new(proxy, reconnect)),
        }
    }

    /// Returns `true` if the currently active `Device` channel has already observed peer closure.
    ///
    /// Returns `false` while paused after a transient timeout or after fatal disconnect.
    fn is_channel_closed(&self) -> bool {
        self.cache.lock().proxy.as_ref().is_some_and(|proxy| proxy.is_closed().unwrap_or(true))
    }

    /// Permanently tears down this provider's `Device` and `Service` handles on fatal disconnect
    /// so later reads do not attempt to reconnect.
    fn disconnect(&self) {
        let _disconnected = {
            let mut cache = self.cache.lock();
            (cache.proxy.take(), cache.reconnect.take())
        };
    }

    /// Watches for Fuchsia drivers serving `fuchsia.hardware.power.stats.Service` on `kernel`,
    /// invoking `bind` with a shared [`PowerStatsProvider`] for each active driver instance.
    ///
    /// All subscribers on `kernel` share a single [`ServiceWatcher`] registration: each discovered
    /// Fuchsia driver is connected and queried via `Device.GetEntities` once per [`Kernel`], and
    /// its `Device` channel and cached `GetStats` snapshot are shared across subscribers.
    /// Already-live providers are replayed asynchronously to new subscribers without re-querying
    /// `GetEntities`.
    ///
    /// Callbacks run synchronously on the kernel's main async executor with `system_task` under
    /// `PowerStatsSubscriberLock` (ordered after `ServiceWatcherDriverStateLock` and before
    /// `DeviceRegistryListenersLock`, `FsRename`, and `SimpleDirectoryEntriesLock`):
    ///
    /// * Entity stats must not be requested directly from within `bind` or `on_disconnect`,
    ///   because querying stats performs blocking synchronous FIDL IPC.
    /// * Returning `Err` from `bind` logs a warning and rolls back only that subscriber's `scope`
    ///   in reverse registration order without affecting other subscribers.
    /// * Peer closure on the shared `Device` channel or removal of the driver's service directory
    ///   entry tears down each subscriber's `scope` (running its hooks and removing its scoped
    ///   devices in reverse registration order). If `bind` returns `Ok(())` without attaching any
    ///   disconnect hooks or scoped devices (for example, when the provider reports no entities of
    ///   interest), that subscriber's `scope` is discarded immediately.
    /// * Registrations live for the lifetime of `kernel` and should be established during
    ///   container or module initialization rather than per open or read.
    pub fn watch<F>(kernel: &Kernel, bind: F)
    where
        F: FnMut(
                &CurrentTask,
                &Arc<PowerStatsProvider>,
                &mut ServiceBindingScope,
            ) -> Result<(), anyhow::Error>
            + Send
            + 'static,
    {
        kernel.expando.get::<PowerStatsRegistry>().watch(kernel, bind);
    }

    /// Ephemeral, framework-generated name for this provider instance, unique to a single driver
    /// lifetime (intended for diagnostics only, not stable identity).
    pub fn instance_name(&self) -> &str {
        &self.instance_name
    }

    /// Names of the power entities advertised by this provider's initial `GetEntities` response.
    pub fn entity_names(&self) -> impl Iterator<Item = &str> {
        self.entities.keys().map(String::as_str)
    }

    /// [`fpowerstats::Entity`] metadata (including its states) for `entity_name`, or `None` if
    /// this provider did not advertise `entity_name`.
    pub fn entity(&self, entity_name: &str) -> Option<&fpowerstats::Entity> {
        self.entities.get(entity_name)
    }

    /// Iterator over all [`fpowerstats::Entity`] descriptions advertised by this provider.
    pub fn entities(&self) -> impl Iterator<Item = &fpowerstats::Entity> {
        self.entities.values()
    }

    fn lookup_entity(
        &self,
        cached: &CachedStats,
        entity_name: &str,
    ) -> Result<fpowerstats::Stats, Errno> {
        let Some(by_entity) = &cached.by_entity else {
            return error!(EIO);
        };
        let Some(stats) = by_entity.get(entity_name).cloned() else {
            log_warn!(
                "Power stats provider {} no longer reports {entity_name}",
                self.instance_name
            );
            return error!(EIO);
        };
        Ok(stats)
    }

    /// Queries this provider for the current residency [`fpowerstats::Stats`] of `entity_name`.
    ///
    /// Reuses the provider's `GetStats` report for a short TTL on the boot timeline after it is
    /// received. A failed `GetStats` call is reused in the same way, so that a sweep over a hung
    /// provider incurs at most one RPC timeout rather than one per entity.
    ///
    /// When `GetStats` times out (`ZX_ERR_TIMED_OUT`), the timed-out `Device` channel is discarded
    /// rather than reused; the next read after the cache TTL lazily opens a fresh `Device` channel
    /// from the retained `ServiceProxy` without tearing down subscribers.
    ///
    /// Performs blocking synchronous FIDL IPC and must **not** be called on the kernel's main
    /// async executor (including inside [`Self::watch`] or [`ServiceBindingScope::on_disconnect`]
    /// callbacks).
    ///
    /// Returns `Err(EIO)` immediately without issuing an RPC if `entity_name` was not advertised
    /// by this provider's initial `GetEntities` response. Also returns `Err(EIO)` if the provider
    /// is disconnected (after the cache TTL elapses), times out, or omits `entity_name` from its
    /// report.
    pub fn entity_stats(&self, entity_name: &str) -> Result<fpowerstats::Stats, Errno> {
        self.entity_stats_with_clock(entity_name, &SystemClock)
    }

    fn entity_stats_with_clock(
        &self,
        entity_name: &str,
        clock: &impl CacheClock,
    ) -> Result<fpowerstats::Stats, Errno> {
        if !self.entities.contains_key(entity_name) {
            return error!(EIO);
        }
        // `GetStats` runs with `cache` unlocked, so that readers never wait on the lock for a slow
        // or hung provider. Readers that find the report expired at the same time each call
        // `GetStats`.
        let (generation, connection) = {
            let mut cache = self.cache.lock();
            if let Some(cached) = &cache.cached
                && clock.now() < cached.fetched_at + STATS_CACHE_TTL
            {
                return self.lookup_entity(cached, entity_name);
            }
            let connection = if let Some(proxy) = &cache.proxy {
                StatsConnection::Connected(proxy.clone())
            } else if let Some(reconnect) = &cache.reconnect {
                StatsConnection::Reconnect(reconnect.service_proxy.clone())
            } else {
                return error!(EIO);
            };
            cache.last_generation += 1;
            (cache.last_generation, connection)
        };
        let (fetched, timed_out_proxy) = self.fetch_stats(clock, generation, connection);
        let result = self.lookup_entity(&fetched, entity_name);
        let _disconnected_reconnect = {
            let mut cache = self.cache.lock();
            // A reply to an earlier call does not replace the reply to a later call.
            if cache.cached.as_ref().is_none_or(|cached| cached.generation < generation) {
                cache.cached = Some(fetched);
            }
            timed_out_proxy
                .as_ref()
                .and_then(|proxy| Self::drop_timed_out_proxy_locked(&mut cache, proxy))
        };
        drop(timed_out_proxy);
        result
    }

    /// Opens a fresh `Device` channel after a transient timeout and installs it unless another
    /// reader reconnected first or the provider disconnected in the meantime.
    fn reconnect_proxy(
        &self,
        service_proxy: &fpowerstats::ServiceProxy,
    ) -> Option<Arc<fpowerstats::DeviceSynchronousProxy>> {
        let new_proxy = match service_proxy.connect_to_device_sync() {
            Ok(proxy) => Arc::new(proxy),
            Err(e) => {
                log_warn!(
                    "Failed to reconnect to power stats provider {}: {e}",
                    self.instance_name
                );
                return None;
            }
        };
        let mut disconnected_reconnect = None;
        let reconnected = {
            let mut cache = self.cache.lock();
            if let Some(existing) = &cache.proxy {
                Some(existing.clone())
            } else {
                let send_res = cache
                    .reconnect
                    .as_ref()
                    .map(|reconnect| reconnect.monitor_tx.unbounded_send(Some(new_proxy.clone())));
                match send_res {
                    Some(Ok(())) => {
                        cache.proxy = Some(new_proxy.clone());
                        Some(new_proxy)
                    }
                    Some(Err(_)) => {
                        disconnected_reconnect = cache.reconnect.take();
                        None
                    }
                    None => None,
                }
            }
        };
        drop(disconnected_reconnect);
        reconnected
    }

    /// Discards `timed_out_proxy` from `cache` and notifies the channel monitor to drop its clone
    /// so the Zircon channel closes instead of accumulating unread late replies.
    #[must_use]
    fn drop_timed_out_proxy_locked(
        cache: &mut StatsCache,
        timed_out_proxy: &Arc<fpowerstats::DeviceSynchronousProxy>,
    ) -> Option<ReconnectState> {
        if cache.proxy.as_ref().is_some_and(|current| Arc::ptr_eq(current, timed_out_proxy)) {
            cache.proxy = None;
            if cache
                .reconnect
                .as_ref()
                .is_some_and(|reconnect| reconnect.monitor_tx.unbounded_send(None).is_err())
            {
                return cache.reconnect.take();
            }
        }
        None
    }

    /// Calls `GetStats`, timestamping the result when the call returns so that a failure after
    /// [`PROVIDER_TIMEOUT`] is still reused for [`STATS_CACHE_TTL`].
    ///
    /// The provider may read its counters before a system suspend that ends before the reply
    /// arrives, so the timestamp of a report excludes time spent suspended during the call. A
    /// failure has no counters, so its timestamp is not adjusted.
    fn fetch_stats(
        &self,
        clock: &impl CacheClock,
        generation: u64,
        connection: StatsConnection,
    ) -> (CachedStats, Option<Arc<fpowerstats::DeviceSynchronousProxy>>) {
        let suspended_before = clock.suspended_time();
        let proxy = match connection {
            StatsConnection::Connected(proxy) => Some(proxy),
            StatsConnection::Reconnect(service_proxy) => self.reconnect_proxy(&service_proxy),
        };
        let mut timed_out_proxy = None;
        let by_entity = proxy.and_then(|proxy| {
            let deadline = zx::MonotonicInstant::after(clock.provider_timeout());
            match proxy.get_stats(deadline) {
                Ok(reports) => {
                    Some(reports.into_iter().map(|stats| (stats.entity.clone(), stats)).collect())
                }
                Err(e) => {
                    log_warn!("Failed to read power stats from {}: {e}", self.instance_name);
                    if matches!(e, fidl::Error::ClientCall(zx::Status::TIMED_OUT)) {
                        timed_out_proxy = Some(proxy);
                    }
                    None
                }
            }
        });
        // `now` is read before `suspended_time()`, so that a suspend between the two reads makes
        // the report older rather than newer.
        let now = clock.now();
        let fetched_at = if by_entity.is_some() {
            // Clock-read jitter in `suspended_time()` can make the difference slightly negative.
            now - (clock.suspended_time() - suspended_before).max(zx::BootDuration::ZERO)
        } else {
            now
        };
        (CachedStats { generation, fetched_at, by_entity }, timed_out_proxy)
    }

    async fn prepare_service_instance(
        instance: Arc<fpowerstats::ServiceProxy>,
    ) -> Option<PreparedProvider> {
        let instance_name = instance.instance_name().to_string();
        let device_proxy = match instance.connect_to_device() {
            Ok(proxy) => proxy,
            Err(e) => {
                log_warn!("Failed to connect to power stats provider {instance_name}: {e:#}");
                return None;
            }
        };
        let entities = match async { Some(device_proxy.get_entities().await) }
            .on_timeout(PROVIDER_TIMEOUT, || None)
            .await
        {
            Some(Ok(entities)) => entities,
            Some(Err(e)) => {
                log_warn!("Failed to get power entities from {instance_name}: {e:#}");
                return None;
            }
            None => {
                log_warn!("Timed out getting power entities from {instance_name}");
                return None;
            }
        };
        let client_end = match device_proxy.into_client_end() {
            Ok(client_end) => client_end,
            Err(_) => {
                log_warn!("Failed to unwrap device proxy channel for {instance_name}");
                return None;
            }
        };
        let sync_proxy = fpowerstats::DeviceSynchronousProxy::new(client_end.into_channel());
        Some(PowerStatsProvider::from_service_instance(
            instance_name,
            entities,
            sync_proxy,
            instance,
        ))
    }
}

#[derive(Clone)]
struct ActiveProvider {
    provider: Arc<PowerStatsProvider>,
    active: Arc<LockGuarded<AtomicBool, PowerStatsRegistryInner>>,
}

type PowerStatsBindFn = Box<
    dyn FnMut(
            &CurrentTask,
            &Arc<PowerStatsProvider>,
            &mut ServiceBindingScope,
        ) -> Result<(), anyhow::Error>
        + Send,
>;

type PowerStatsSubscriber =
    ScopedSubscriber<PowerStatsBindFn, PowerStatsSubscriberLock, PowerStatsRegistryInner>;

#[derive(Default, PartialEq, Eq)]
enum WatcherState {
    #[default]
    Unregistered,
    Active,
    Exited,
}

#[derive(Default)]
struct PowerStatsRegistryInner {
    watcher_state: WatcherState,
    providers: Vec<ActiveProvider>,
    subscribers: Vec<Arc<PowerStatsSubscriber>>,
}

/// Per-[`Kernel`] registry owning the single [`ServiceWatcher`] registration for
/// `fuchsia.hardware.power.stats.Service` and fanning out prepared [`PowerStatsProvider`]
/// instances to all subscribers.
#[derive(Default)]
struct PowerStatsRegistry {
    inner: LockDepMutex<PowerStatsRegistryInner, PowerStatsRegistryLock>,
}

impl PowerStatsRegistry {
    fn watch<F>(self: &Arc<Self>, kernel: &Kernel, bind: F)
    where
        F: FnMut(
                &CurrentTask,
                &Arc<PowerStatsProvider>,
                &mut ServiceBindingScope,
            ) -> Result<(), anyhow::Error>
            + Send
            + 'static,
    {
        let subscriber = ScopedSubscriber::new(Box::new(bind) as PowerStatsBindFn);
        let (start_watcher, existing_providers) = {
            let mut inner = self.inner.lock();
            let start_watcher = match inner.watcher_state {
                WatcherState::Exited => return,
                WatcherState::Unregistered => {
                    inner.watcher_state = WatcherState::Active;
                    true
                }
                WatcherState::Active => false,
            };
            let providers = if start_watcher { Vec::new() } else { inner.providers.clone() };
            inner.subscribers.push(subscriber.clone());
            (start_watcher, providers)
        };
        if start_watcher {
            let registry = self.clone();
            let exit_guard = scopeguard::guard(self.clone(), |registry| {
                registry.on_watcher_exited();
            });
            ServiceWatcher::register_with_prepare(
                kernel,
                fpowerstats::ServiceMarker,
                PowerStatsProvider::prepare_service_instance,
                move |current_task, provider, scope| {
                    let _keep_exit_guard = &exit_guard;
                    registry.on_provider_discovered(current_task, provider, scope);
                    Ok(())
                },
            );
        } else if !existing_providers.is_empty() {
            let weak_kernel = kernel.weak_self.clone();
            kernel.kthreads.spawn_future(
                move || async move {
                    let Some(kernel) = weak_kernel.upgrade() else {
                        return;
                    };
                    let system_task = kernel.kthreads.system_task();
                    for active_provider in existing_providers {
                        Self::bind_subscriber(&subscriber, system_task, &active_provider);
                    }
                },
                "power_stats_replay",
            );
        }
    }

    fn on_watcher_exited(&self) {
        let subscribers = {
            let mut inner = self.inner.lock();
            inner.watcher_state = WatcherState::Exited;
            std::mem::take(&mut inner.subscribers)
        };
        drop(subscribers);
    }

    fn bind_subscriber(
        subscriber: &Arc<PowerStatsSubscriber>,
        current_task: &CurrentTask,
        active_provider: &ActiveProvider,
    ) {
        let instance_name = active_provider.provider.instance_name();
        subscriber.bind(current_task, &active_provider.active, &active_provider.provider, |e| {
            log_warn!("Power stats subscriber failed to bind {instance_name}: {e:#}");
        });
    }

    fn spawn_channel_monitor(
        self: &Arc<Self>,
        kernel: &Kernel,
        active_provider: &ActiveProvider,
        mut updates: mpsc::UnboundedReceiver<Option<Arc<fpowerstats::DeviceSynchronousProxy>>>,
    ) {
        let weak_kernel = kernel.weak_self.clone();
        let weak_registry = Arc::downgrade(self);
        let weak_provider = Arc::downgrade(&active_provider.provider);
        let active = active_provider.active.clone();
        kernel.kthreads.spawn_future(
            move || async move {
                let mut current_proxy: Option<Arc<fpowerstats::DeviceSynchronousProxy>> = None;
                loop {
                    let update = match current_proxy.take() {
                        Some(proxy) => {
                            let update = {
                                let peer_closed_fut = pin!(fasync::OnSignals::new(
                                    proxy.as_channel(),
                                    zx::Signals::CHANNEL_PEER_CLOSED,
                                ));
                                // Keep `updates.next()` as the left branch: `futures::future::select`
                                // polls its first argument first, so a queued `None`/replacement update
                                // takes precedence over `CHANNEL_PEER_CLOSED` on a discarded channel.
                                match select(updates.next(), peer_closed_fut).await {
                                    Either::Left((update, _)) => Some(update),
                                    Either::Right(_) => None,
                                }
                            };
                            drop(proxy);
                            let Some(update) = update else {
                                if let (Some(kernel), Some(registry), Some(provider)) = (
                                    weak_kernel.upgrade(),
                                    weak_registry.upgrade(),
                                    weak_provider.upgrade(),
                                ) {
                                    registry.on_provider_disconnected(
                                        kernel.kthreads.system_task(),
                                        &ActiveProvider { provider, active },
                                    );
                                }
                                return;
                            };
                            update
                        }
                        None => updates.next().await,
                    };
                    match update {
                        Some(next_proxy) => current_proxy = next_proxy,
                        None => return,
                    }
                }
            },
            "power_stats_disconnect_monitor",
        );
    }

    fn on_provider_discovered(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        prepared: PreparedProvider,
        scope: &mut ServiceBindingScope,
    ) {
        // Synchronously tear down any already-closed providers before binding the replacement so
        // a crashed channel never races against a pending `OnSignals` or `REMOVE_FILE` wakeup.
        let existing_providers = self.inner.lock().providers.clone();
        for existing in existing_providers {
            if existing.provider.is_channel_closed() {
                self.on_provider_disconnected(current_task, &existing);
            }
        }

        let PreparedProvider { provider, proxy_monitor_rx } = prepared;
        let active_provider =
            ActiveProvider { provider, active: Arc::new(LockGuarded::new(AtomicBool::new(true))) };
        self.spawn_channel_monitor(current_task.kernel(), &active_provider, proxy_monitor_rx);
        let registry_for_disconnect = self.clone();
        let active_for_disconnect = active_provider.clone();
        scope.on_disconnect(move |current_task| {
            registry_for_disconnect.on_provider_disconnected(current_task, &active_for_disconnect);
        });

        let subscribers = {
            let mut inner = self.inner.lock();
            inner.providers.push(active_provider.clone());
            inner.subscribers.clone()
        };
        for subscriber in subscribers {
            Self::bind_subscriber(&subscriber, current_task, &active_provider);
        }
    }

    fn on_provider_disconnected(
        &self,
        current_task: &CurrentTask,
        active_provider: &ActiveProvider,
    ) {
        active_provider.provider.disconnect();
        let subscribers = {
            let mut inner = self.inner.lock();
            if !active_provider.active.write(&inner).swap(false, Ordering::AcqRel) {
                return;
            }
            inner.providers.retain(|entry| !Arc::ptr_eq(&entry.active, &active_provider.active));
            inner.subscribers.clone()
        };
        for subscriber in subscribers {
            subscriber.cleanup_stale_bindings(current_task);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::{ServiceProxy as _, create_sync_proxy, create_sync_proxy_and_stream};
    use futures::FutureExt as _;
    use futures::channel::oneshot;
    use futures::future::join;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_sync::Mutex;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
    use vfs::directory::helper::DirectlyMutable as _;
    use vfs::directory::immutable::Simple;
    use zx::Peered as _;

    /// Short RPC timeout for tests inducing an intentional `GetStats` timeout without waiting for
    /// [`PROVIDER_TIMEOUT`]. Do not reuse for calls expected to complete over IPC or when a
    /// server-side side effect must run before the timeout expires.
    const TEST_FAST_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(20);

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

    async fn serve_provider_with_entities(
        mut stream: fpowerstats::DeviceRequestStream,
        entities: Vec<fpowerstats::Entity>,
        reports: Vec<fpowerstats::Stats>,
        get_entities_count: Option<Arc<AtomicU64>>,
        get_stats_count: Option<Arc<AtomicU64>>,
    ) {
        while let Some(Ok(request)) = stream.next().await {
            match request {
                fpowerstats::DeviceRequest::GetEntities { responder } => {
                    if let Some(count) = &get_entities_count {
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = responder.send(&entities);
                }
                fpowerstats::DeviceRequest::GetStats { responder } => {
                    if let Some(count) = &get_stats_count {
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = responder.send(&reports);
                }
                _ => {}
            }
        }
    }

    async fn serve_provider(
        stream: fpowerstats::DeviceRequestStream,
        reports: Vec<fpowerstats::Stats>,
    ) {
        let entities = reports
            .iter()
            .map(|report| fpowerstats::Entity { name: report.entity.clone(), states: vec![] })
            .collect();
        serve_provider_with_entities(
            stream, entities, reports, /* get_entities_count = */ None,
            /* get_stats_count = */ None,
        )
        .await;
    }

    fn start_test_service_dir(kernel: &Kernel) -> Arc<Simple> {
        let dir = vfs::directory::immutable::simple();
        ServiceWatcher::watch_dir_for_testing(kernel, fpowerstats::ServiceMarker, dir.clone());
        dir
    }

    fn add_service_instance(dir: &Simple, name: &str, service: Arc<vfs::service::Service>) {
        let instance_dir = vfs::pseudo_directory! {
            "device" => service,
        };
        dir.add_entry_may_overwrite(name, instance_dir, /* overwrite = */ true)
            .expect("add service instance");
    }

    fn add_provider_instance(dir: &Simple, name: &str, reports: Vec<fpowerstats::Stats>) {
        add_service_instance(
            dir,
            name,
            vfs::service::host(move |stream| serve_provider(stream, reports.clone())),
        );
    }

    fn add_stoppable_service_instance<F, Fut>(
        dir: &Simple,
        name: &str,
        serve: F,
    ) -> oneshot::Sender<()>
    where
        F: Fn(fpowerstats::DeviceRequestStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let stop_rx = stop_rx.shared();
        add_service_instance(
            dir,
            name,
            vfs::service::host(move |stream| {
                let serve_fut = serve(stream);
                let stop_rx = stop_rx.clone();
                async move {
                    let serve_fut = pin!(serve_fut);
                    let _ = select(serve_fut, stop_rx).await;
                }
            }),
        );
        stop_tx
    }

    fn add_stoppable_provider(
        dir: &Simple,
        name: &str,
        reports: Vec<fpowerstats::Stats>,
    ) -> oneshot::Sender<()> {
        add_stoppable_service_instance(dir, name, move |stream| {
            serve_provider(stream, reports.clone())
        })
    }

    fn watch_provider_events(
        kernel: &Kernel,
    ) -> (mpsc::UnboundedReceiver<Arc<PowerStatsProvider>>, mpsc::UnboundedReceiver<String>) {
        let (announced_tx, announced_rx) = mpsc::unbounded();
        let (disconnected_tx, disconnected_rx) = mpsc::unbounded();
        PowerStatsProvider::watch(kernel, move |_, provider, scope| {
            let _ = announced_tx.unbounded_send(provider.clone());
            let disconnected_tx = disconnected_tx.clone();
            let name = provider.instance_name().to_string();
            scope.on_disconnect(move |_| {
                let _ = disconnected_tx.unbounded_send(name);
            });
            Ok(())
        });
        (announced_rx, disconnected_rx)
    }

    #[::fuchsia::test]
    async fn discovers_entities_and_queries_stats() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);

            let (notified_tx, mut notified_rx) = mpsc::unbounded();
            PowerStatsProvider::watch(kernel, move |_, provider, _| {
                let _ = notified_tx.unbounded_send(provider.clone());
                Ok(())
            });

            add_provider_instance(
                &dir,
                "default",
                vec![stats("cpu_c2", vec![state(0, 5, 120)]), stats("lpcm_soc", vec![])],
            );

            let provider = notified_rx.next().await.expect("provider discovered");
            assert_eq!(provider.instance_name(), "default");
            assert_eq!(
                provider.entity_names().collect::<HashSet<_>>(),
                HashSet::from(["cpu_c2", "lpcm_soc"])
            );
            let cpu_c2 = provider.entity_stats("cpu_c2").expect("GetStats succeeded");
            assert_eq!(cpu_c2.state_residency_data.len(), 1);
            assert_eq!(cpu_c2.state_residency_data[0].entry_count, 5);
            assert_eq!(cpu_c2.state_residency_data[0].total_time_ms, 120);
            assert_eq!(provider.entity_stats("unknown"), error!(EIO));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn entity_stats_returns_eio_when_entity_omitted_from_stats_report() {
        let (proxy, stream) = create_sync_proxy_and_stream::<fpowerstats::DeviceMarker>();
        join(
            serve_provider(stream, vec![stats("b", vec![state(0, 1, 10)])]),
            fasync::unblock(move || {
                let provider = PowerStatsProvider::new("test", ["a", "b"], proxy);
                assert_eq!(
                    provider.entity_stats("b").expect("GetStats succeeded").state_residency_data[0]
                        .total_time_ms,
                    10
                );
                assert_eq!(provider.entity_stats("a"), error!(EIO));
            }),
        )
        .await;
    }

    #[::fuchsia::test]
    fn entity_stats_returns_eio_when_provider_times_out() {
        // Keep `server` open without servicing requests so `GetStats` times out.
        let (proxy, server) = create_sync_proxy::<fpowerstats::DeviceMarker>();
        let provider = PowerStatsProvider::new("hung", ["a"], proxy);
        let clock = FakeClock::with_timeout(zx::BootInstant::get(), TEST_FAST_TIMEOUT);

        assert!(!provider.is_channel_closed());
        assert_eq!(provider.entity_stats_with_clock("a", &*clock), error!(EIO));
        // The timed-out synchronous proxy must be discarded so late replies cannot remain unread
        // on the channel.
        assert_eq!(server.into_channel().is_closed(), Ok(true));
        assert!(!provider.is_channel_closed());
        // Without a `ServiceProxy` to reconnect through, expired reads continue returning `EIO`
        // immediately rather than blocking on a timed-out channel.
        clock.advance(STATS_CACHE_TTL);
        assert_eq!(provider.entity_stats_with_clock("a", &*clock), error!(EIO));
    }

    #[::fuchsia::test]
    async fn prepare_service_instance_skips_failing_provider_and_discovers_subsequent_instances() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);

            let (notified_tx, mut notified_rx) = mpsc::unbounded();
            PowerStatsProvider::watch(kernel, move |_, provider, _| {
                let _ = notified_tx.unbounded_send(provider.clone());
                Ok(())
            });

            add_service_instance(&dir, "broken_closed", vfs::service::endpoint(|_, _| {}));
            add_provider_instance(&dir, "healthy", vec![stats("cpu_c2", vec![state(0, 4, 80)])]);

            let provider = notified_rx.next().await.expect("healthy provider discovered");
            assert_eq!(provider.instance_name(), "healthy");
            let cpu_c2 = provider.entity_stats("cpu_c2").expect("GetStats succeeded");
            assert_eq!(cpu_c2.state_residency_data[0].total_time_ms, 80);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn providers_retain_complete_entity_names_and_query_own_instance() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);

            let (notified_tx, mut notified_rx) = mpsc::unbounded();
            PowerStatsProvider::watch(kernel, move |_, provider, _| {
                let _ = notified_tx.unbounded_send(provider.clone());
                Ok(())
            });

            add_provider_instance(
                &dir,
                "first",
                vec![
                    stats("shared", vec![state(0, 1, 10)]),
                    stats("only_first", vec![state(0, 2, 20)]),
                ],
            );
            let first = notified_rx.next().await.expect("first provider discovered");

            add_provider_instance(
                &dir,
                "second",
                vec![
                    stats("shared", vec![state(0, 9, 999)]),
                    stats("only_second", vec![state(0, 3, 30)]),
                ],
            );
            let second = notified_rx.next().await.expect("second provider discovered");

            assert_eq!(
                first.entity_names().collect::<HashSet<_>>(),
                HashSet::from(["shared", "only_first"])
            );
            assert_eq!(
                second.entity_names().collect::<HashSet<_>>(),
                HashSet::from(["shared", "only_second"])
            );

            assert_eq!(
                first.entity_stats("shared").unwrap().state_residency_data[0].total_time_ms,
                10
            );
            assert_eq!(
                first.entity_stats("only_first").unwrap().state_residency_data[0].total_time_ms,
                20
            );
            assert_eq!(
                second.entity_stats("shared").unwrap().state_residency_data[0].total_time_ms,
                999
            );
            assert_eq!(
                second.entity_stats("only_second").unwrap().state_residency_data[0].total_time_ms,
                30
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn watcher_disconnect_tears_down_provider_and_restarted_instance_rebinds() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (mut announced_rx, mut disconnected_rx) = watch_provider_events(kernel);

            let stop_tx = add_stoppable_provider(
                &dir,
                "first",
                vec![
                    stats("cpu_c2", vec![state(0, 5, 100)]),
                    stats("unrecovered_entity", vec![state(0, 1, 10)]),
                ],
            );

            let first = announced_rx.next().await.expect("first provider discovered");
            assert_eq!(first.instance_name(), "first");
            assert_eq!(
                first.entity_names().collect::<HashSet<_>>(),
                HashSet::from(["cpu_c2", "unrecovered_entity"])
            );
            let cpu_c2 = first.entity_stats("cpu_c2").unwrap();
            assert_eq!(cpu_c2.state_residency_data[0].total_time_ms, 100);

            // Stop `"first"`; its scope tears down and, once the cached report expires, queries on
            // the closed provider return `EIO`.
            let _ = stop_tx.send(());
            assert_eq!(disconnected_rx.next().await.as_deref(), Some("first"));
            let expired = FakeClock::at(zx::BootInstant::get() + STATS_CACHE_TTL);
            assert_eq!(first.entity_stats_with_clock("cpu_c2", &*expired), error!(EIO));
            assert_eq!(first.entity_stats_with_clock("unrecovered_entity", &*expired), error!(EIO));

            // Inject a restarted instance serving `cpu_c2`; listeners receive a new provider.
            add_provider_instance(
                &dir,
                "first_restarted",
                vec![stats("cpu_c2", vec![state(0, 7, 250)])],
            );

            let restarted = announced_rx.next().await.expect("restarted provider discovered");
            assert_eq!(restarted.instance_name(), "first_restarted");
            assert_eq!(restarted.entity_names().collect::<HashSet<_>>(), HashSet::from(["cpu_c2"]));
            let recovered = restarted.entity_stats("cpu_c2").unwrap();
            assert_eq!(recovered.state_residency_data[0].total_time_ms, 250);
            assert_eq!(restarted.entity_stats("unrecovered_entity"), error!(EIO));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn watch_rolls_back_failing_subscriber_without_affecting_other_subscribers() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);

            let (rolled_back_tx, mut rolled_back_rx) = mpsc::unbounded();
            PowerStatsProvider::watch(kernel, move |_, provider, scope| {
                let rolled_back_tx = rolled_back_tx.clone();
                let name = provider.instance_name().to_string();
                scope.on_disconnect(move |_| {
                    let _ = rolled_back_tx.unbounded_send(name);
                });
                Err(anyhow::anyhow!("simulated bind failure"))
            });

            let (mut healthy_rx, mut healthy_disc_rx) = watch_provider_events(kernel);

            add_provider_instance(&dir, "shared", vec![stats("cpu_c2", vec![state(0, 2, 40)])]);

            assert_eq!(rolled_back_rx.next().await.as_deref(), Some("shared"));
            let healthy = healthy_rx.next().await.expect("healthy subscriber bound");
            assert_eq!(
                healthy.entity_stats("cpu_c2").expect("healthy query").state_residency_data[0]
                    .total_time_ms,
                40
            );
            let shared_weak = Arc::downgrade(&healthy);
            drop(healthy);

            // Removing `"shared"` tears down the healthy subscriber, evicts the provider from the
            // registry (dropping its `Device` channel), and prevents replay to later subscribers.
            dir.remove_entry("shared", /* must_be_directory = */ false)
                .expect("remove shared instance");
            assert_eq!(healthy_disc_rx.next().await.as_deref(), Some("shared"));
            assert!(rolled_back_rx.try_recv().is_err());

            let (mut post_disc_rx, _) = watch_provider_events(kernel);
            add_provider_instance(&dir, "after", vec![stats("cpu_c2", vec![state(0, 3, 50)])]);
            let after = post_disc_rx.next().await.expect("post-disconnect subscriber bound");
            assert_eq!(after.instance_name(), "after");
            // `"after"` binds under `ServiceWatcherDriverStateLock` after `"shared"`'s
            // `on_disconnect` closure has returned and dropped its `ActiveProvider`.
            assert_eq!(shared_weak.strong_count(), 0);
        })
        .await;
    }

    /// [`CacheClock`] that tests set and advance by hand.
    struct FakeClock {
        now_nanos: AtomicI64,
        suspended_nanos: AtomicI64,
        timeout_nanos: AtomicI64,
    }

    impl FakeClock {
        fn at(now: zx::BootInstant) -> Arc<Self> {
            Self::with_timeout(now, PROVIDER_TIMEOUT)
        }

        fn with_timeout(now: zx::BootInstant, timeout: zx::MonotonicDuration) -> Arc<Self> {
            Arc::new(Self {
                now_nanos: AtomicI64::new(now.into_nanos()),
                suspended_nanos: AtomicI64::new(0),
                timeout_nanos: AtomicI64::new(timeout.into_nanos()),
            })
        }

        fn set(&self, now: zx::BootInstant) {
            self.now_nanos.store(now.into_nanos(), Ordering::Relaxed);
        }

        fn set_timeout(&self, timeout: zx::MonotonicDuration) {
            self.timeout_nanos.store(timeout.into_nanos(), Ordering::Relaxed);
        }

        fn advance(&self, duration: zx::BootDuration) {
            self.now_nanos.fetch_add(duration.into_nanos(), Ordering::Relaxed);
        }

        fn suspend(&self, duration: zx::BootDuration) {
            self.advance(duration);
            self.suspended_nanos.fetch_add(duration.into_nanos(), Ordering::Relaxed);
        }
    }

    impl CacheClock for FakeClock {
        fn now(&self) -> zx::BootInstant {
            zx::BootInstant::from_nanos(self.now_nanos.load(Ordering::Relaxed))
        }

        fn suspended_time(&self) -> zx::BootDuration {
            zx::BootDuration::from_nanos(self.suspended_nanos.load(Ordering::Relaxed))
        }

        fn provider_timeout(&self) -> zx::MonotonicDuration {
            zx::MonotonicDuration::from_nanos(self.timeout_nanos.load(Ordering::Relaxed))
        }
    }

    /// Serves `GetStats` on `stream`, replying to the `n`th call (counting from 1) with
    /// `reports(n)` and recording the number of calls served in `call_count`.
    async fn serve_stats(
        mut stream: fpowerstats::DeviceRequestStream,
        call_count: Arc<AtomicU64>,
        reports: impl Fn(u64) -> Vec<fpowerstats::Stats>,
    ) {
        while let Some(Ok(request)) = stream.next().await {
            if let fpowerstats::DeviceRequest::GetStats { responder } = request {
                let n = call_count.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = responder.send(&reports(n));
            }
        }
    }

    fn total_time_ms(
        provider: &PowerStatsProvider,
        entity: &str,
        clock: &FakeClock,
    ) -> Result<u64, Errno> {
        Ok(provider.entity_stats_with_clock(entity, clock)?.state_residency_data[0].total_time_ms)
    }

    fn read_total_time_ms(
        provider: &Arc<PowerStatsProvider>,
        entity: &'static str,
        clock: &Arc<FakeClock>,
    ) -> impl std::future::Future<Output = Result<u64, Errno>> + Send + 'static {
        let provider = provider.clone();
        let clock = clock.clone();
        fasync::unblock(move || total_time_ms(&provider, entity, &clock))
    }

    struct DummyMemberOpener;

    impl fidl::endpoints::MemberOpener for DummyMemberOpener {
        fn open_member(&self, _member: &str, _server_end: zx::Channel) -> Result<(), fidl::Error> {
            Ok(())
        }

        fn instance_name(&self) -> &str {
            "dummy"
        }
    }

    fn dummy_service_proxy() -> Arc<fpowerstats::ServiceProxy> {
        Arc::new(fpowerstats::ServiceProxy::from_member_opener(Box::new(DummyMemberOpener)))
    }

    #[::fuchsia::test]
    async fn entity_stats_reuses_snapshot_within_ttl_and_refreshes_after_expiry() {
        let (proxy, stream) = create_sync_proxy_and_stream::<fpowerstats::DeviceMarker>();
        let call_count = Arc::new(AtomicU64::new(0));
        join(
            serve_stats(stream, call_count.clone(), |n| {
                vec![stats("a", vec![state(0, 1, n * 10)]), stats("b", vec![state(0, 2, n * 100)])]
            }),
            fasync::unblock(move || {
                let provider = PowerStatsProvider::new("cached", ["a", "b"], proxy);
                let t0 = zx::BootInstant::get();
                let clock = FakeClock::at(t0);

                assert_eq!(total_time_ms(&provider, "a", &clock), Ok(10));
                clock.advance(zx::BootDuration::from_millis(10));
                assert_eq!(total_time_ms(&provider, "b", &clock), Ok(100));
                assert_eq!(call_count.load(Ordering::Relaxed), 1);

                clock.set(t0 + STATS_CACHE_TTL);
                assert_eq!(total_time_ms(&provider, "a", &clock), Ok(20));
                assert_eq!(call_count.load(Ordering::Relaxed), 2);
            }),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn entity_stats_ttl_starts_when_get_stats_reply_arrives() {
        let (proxy, stream) = create_sync_proxy_and_stream::<fpowerstats::DeviceMarker>();
        let t0 = zx::BootInstant::get();
        let clock = FakeClock::at(t0);
        let server_clock = clock.clone();
        let call_count = Arc::new(AtomicU64::new(0));
        join(
            serve_stats(stream, call_count.clone(), move |_| {
                // Each reply arrives 40 ms after its request.
                server_clock.advance(zx::BootDuration::from_millis(40));
                vec![stats("a", vec![state(0, 1, 10)])]
            }),
            fasync::unblock(move || {
                let provider = PowerStatsProvider::new("slow", ["a"], proxy);

                assert_eq!(total_time_ms(&provider, "a", &clock), Ok(10));
                assert_eq!(call_count.load(Ordering::Relaxed), 1);

                // 60 ms after the request but 20 ms after the reply, the report is still reused.
                clock.set(t0 + zx::BootDuration::from_millis(60));
                assert_eq!(total_time_ms(&provider, "a", &clock), Ok(10));
                assert_eq!(call_count.load(Ordering::Relaxed), 1);

                // 50 ms after the reply, the report has expired.
                clock.set(t0 + zx::BootDuration::from_millis(90));
                assert_eq!(total_time_ms(&provider, "a", &clock), Ok(10));
                assert_eq!(call_count.load(Ordering::Relaxed), 2);
            }),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn entity_stats_excludes_suspend_during_get_stats_from_report_age() {
        let (proxy, stream) = create_sync_proxy_and_stream::<fpowerstats::DeviceMarker>();
        let clock = FakeClock::at(zx::BootInstant::get());
        let server_clock = clock.clone();
        let call_count = Arc::new(AtomicU64::new(0));
        join(
            serve_stats(stream, call_count.clone(), move |n| {
                // The system suspends after the provider reads its counters and before the reply
                // arrives.
                let reports = vec![stats("a", vec![state(0, 1, n * 10)])];
                server_clock.suspend(STATS_CACHE_TTL * 2);
                reports
            }),
            fasync::unblock(move || {
                let provider = PowerStatsProvider::new("suspended", ["a"], proxy);

                assert_eq!(total_time_ms(&provider, "a", &clock), Ok(10));
                // The report predates the suspend, so it has already expired when the reply
                // arrives.
                assert_eq!(total_time_ms(&provider, "a", &clock), Ok(20));
                assert_eq!(call_count.load(Ordering::Relaxed), 2);
            }),
        )
        .await;
    }

    enum ReconnectBehavior {
        Serve(Vec<fpowerstats::Stats>, futures::future::Shared<oneshot::Receiver<()>>),
        CloseImmediately,
    }

    struct TimeoutProviderHandle {
        open_count: Arc<AtomicU64>,
        get_entities_count: Arc<AtomicU64>,
        get_stats_count: Arc<AtomicU64>,
        first_get_stats_rx: mpsc::UnboundedReceiver<()>,
        first_channel_closed_rx: mpsc::UnboundedReceiver<()>,
    }

    fn add_timeout_then_reconnect_provider(
        dir: &Simple,
        name: &str,
        timeout_count: u64,
        suspend_clock: Option<Arc<FakeClock>>,
        reconnect_behavior: ReconnectBehavior,
    ) -> TimeoutProviderHandle {
        let open_count = Arc::new(AtomicU64::new(0));
        let get_entities_count = Arc::new(AtomicU64::new(0));
        let get_stats_count = Arc::new(AtomicU64::new(0));
        let (first_get_stats_tx, first_get_stats_rx) = mpsc::unbounded();
        let (first_channel_closed_tx, first_channel_closed_rx) = mpsc::unbounded();
        let reconnect_behavior = Arc::new(reconnect_behavior);
        {
            let open_count = open_count.clone();
            let get_entities_count = get_entities_count.clone();
            let get_stats_count = get_stats_count.clone();
            add_service_instance(
                dir,
                name,
                vfs::service::host(move |mut stream: fpowerstats::DeviceRequestStream| {
                    let connection = open_count.fetch_add(1, Ordering::Relaxed) + 1;
                    let suspend_clock = suspend_clock.clone();
                    let get_entities_count = get_entities_count.clone();
                    let get_stats_count = get_stats_count.clone();
                    let first_get_stats_tx = first_get_stats_tx.clone();
                    let first_channel_closed_tx = first_channel_closed_tx.clone();
                    let reconnect_behavior = reconnect_behavior.clone();
                    async move {
                        if connection <= timeout_count {
                            // Keep unanswered responders alive so dropping a responder does not
                            // close the channel prematurely before the client times out.
                            let mut unanswered = Vec::new();
                            while let Some(Ok(request)) = stream.next().await {
                                match request {
                                    fpowerstats::DeviceRequest::GetEntities { responder } => {
                                        get_entities_count.fetch_add(1, Ordering::Relaxed);
                                        let _ = responder.send(&[fpowerstats::Entity {
                                            name: "a".to_string(),
                                            states: vec![],
                                        }]);
                                    }
                                    fpowerstats::DeviceRequest::GetStats { responder } => {
                                        get_stats_count.fetch_add(1, Ordering::Relaxed);
                                        if let Some(clock) = &suspend_clock {
                                            clock.suspend(STATS_CACHE_TTL * 2);
                                        }
                                        unanswered.push(responder);
                                        let _ = first_get_stats_tx.unbounded_send(());
                                    }
                                    _ => {}
                                }
                            }
                            let _ = first_channel_closed_tx.unbounded_send(());
                        } else if let ReconnectBehavior::Serve(reports, stop_rx) =
                            reconnect_behavior.as_ref()
                        {
                            let serve_fut = pin!(async move {
                                while let Some(Ok(request)) = stream.next().await {
                                    if let fpowerstats::DeviceRequest::GetStats { responder } =
                                        request
                                    {
                                        get_stats_count.fetch_add(1, Ordering::Relaxed);
                                        let _ = responder.send(reports);
                                    }
                                }
                            });
                            let _ = select(serve_fut, stop_rx.clone()).await;
                        }
                    }
                }),
            );
        }
        TimeoutProviderHandle {
            open_count,
            get_entities_count,
            get_stats_count,
            first_get_stats_rx,
            first_channel_closed_rx,
        }
    }

    #[::fuchsia::test]
    async fn entity_stats_drops_timed_out_channel_and_reconnects_after_ttl() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (mut announced_rx, mut disconnected_rx) = watch_provider_events(kernel);

            // Use `PROVIDER_TIMEOUT` so the server reliably receives `GetStats` and simulates
            // suspend before the first RPC times out, and so the post-TTL reconnect read is not
            // raced against a short deadline on slow emulators.
            let clock = FakeClock::at(zx::BootInstant::get());
            let (stop_reconnected_tx, stop_reconnected_rx) = oneshot::channel::<()>();
            let mut handle = add_timeout_then_reconnect_provider(
                &dir,
                "recovering",
                /* timeout_count = */ 1,
                Some(clock.clone()),
                ReconnectBehavior::Serve(
                    vec![stats("a", vec![state(0, 1, 10)])],
                    stop_reconnected_rx.shared(),
                ),
            );

            let provider = announced_rx.next().await.expect("provider discovered");
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 1);
            assert_eq!(handle.get_entities_count.load(Ordering::Relaxed), 1);
            assert!(!provider.is_channel_closed());

            assert_eq!(read_total_time_ms(&provider, "a", &clock).await, error!(EIO));
            // The timed-out `Device` channel must be dropped rather than reused, without tearing
            // down subscribers.
            handle.first_channel_closed_rx.next().await.expect("timed-out channel closed");
            assert!(!provider.is_channel_closed());
            assert!(disconnected_rx.try_recv().is_err());

            // The failure is reused despite the suspend, since it has no counters to age.
            let failed_at = clock.now();
            clock.advance(zx::BootDuration::from_millis(10));
            assert_eq!(total_time_ms(&provider, "a", &clock), error!(EIO));
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 1);
            assert_eq!(handle.get_stats_count.load(Ordering::Relaxed), 1);

            // Once `STATS_CACHE_TTL` elapses, the next read opens a fresh `Device` channel lazily
            // without re-querying `GetEntities` or re-announcing the provider.
            clock.set(failed_at + STATS_CACHE_TTL);
            assert_eq!(read_total_time_ms(&provider, "a", &clock).await, Ok(10));
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 2);
            assert_eq!(handle.get_entities_count.load(Ordering::Relaxed), 1);
            assert_eq!(handle.get_stats_count.load(Ordering::Relaxed), 2);
            assert!(announced_rx.try_recv().is_err());
            assert!(disconnected_rx.try_recv().is_err());

            // Server-side peer closure on the reconnected `Device` channel is still fatal and
            // tears down subscribers without reconnecting again.
            let _ = stop_reconnected_tx.send(());
            assert_eq!(disconnected_rx.next().await.as_deref(), Some("recovering"));
            assert!(!provider.is_channel_closed());
            clock.advance(STATS_CACHE_TTL);
            assert_eq!(total_time_ms(&provider, "a", &clock), error!(EIO));
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn consecutive_timeouts_reconnect_repeatedly_after_ttl() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (mut announced_rx, mut disconnected_rx) = watch_provider_events(kernel);

            let clock = FakeClock::with_timeout(zx::BootInstant::get(), TEST_FAST_TIMEOUT);
            let (stop_tx, stop_rx) = oneshot::channel::<()>();
            let mut handle = add_timeout_then_reconnect_provider(
                &dir,
                "multi_timeout",
                /* timeout_count = */ 2,
                /* suspend_clock = */ None,
                ReconnectBehavior::Serve(vec![stats("a", vec![state(0, 1, 30)])], stop_rx.shared()),
            );

            let provider = announced_rx.next().await.expect("provider discovered");

            // Connections 1 and 2 both time out and close cleanly without tearing down subscribers.
            assert_eq!(read_total_time_ms(&provider, "a", &clock).await, error!(EIO));
            handle.first_channel_closed_rx.next().await.expect("channel 1 closed");

            clock.advance(STATS_CACHE_TTL);
            assert_eq!(read_total_time_ms(&provider, "a", &clock).await, error!(EIO));
            handle.first_channel_closed_rx.next().await.expect("channel 2 closed");
            assert!(disconnected_rx.try_recv().is_err());

            // Connection 3 succeeds after the second backoff without re-querying `GetEntities`.
            clock.advance(STATS_CACHE_TTL);
            clock.set_timeout(PROVIDER_TIMEOUT);
            assert_eq!(read_total_time_ms(&provider, "a", &clock).await, Ok(30));
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 3);
            assert_eq!(handle.get_entities_count.load(Ordering::Relaxed), 1);
            assert_eq!(handle.get_stats_count.load(Ordering::Relaxed), 3);
            assert!(announced_rx.try_recv().is_err());
            assert!(disconnected_rx.try_recv().is_err());

            let _ = stop_tx.send(());
            assert_eq!(disconnected_rx.next().await.as_deref(), Some("multi_timeout"));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn remove_file_during_timeout_backoff_tears_down_without_reconnecting() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (mut announced_rx, mut disconnected_rx) = watch_provider_events(kernel);

            let clock = FakeClock::with_timeout(zx::BootInstant::get(), TEST_FAST_TIMEOUT);
            let mut handle = add_timeout_then_reconnect_provider(
                &dir,
                "removed_during_backoff",
                /* timeout_count = */ 1,
                /* suspend_clock = */ None,
                ReconnectBehavior::CloseImmediately,
            );

            let provider = announced_rx.next().await.expect("provider discovered");
            assert_eq!(read_total_time_ms(&provider, "a", &clock).await, error!(EIO));
            handle.first_channel_closed_rx.next().await.expect("timed-out channel closed");

            // Removing the service directory entry while paused for timeout backoff tears down
            // subscribers and prevents any subsequent reconnect attempt after `STATS_CACHE_TTL`.
            dir.remove_entry("removed_during_backoff", /* must_be_directory = */ false)
                .expect("remove service instance");
            assert_eq!(disconnected_rx.next().await.as_deref(), Some("removed_during_backoff"));

            clock.advance(STATS_CACHE_TTL);
            assert_eq!(total_time_ms(&provider, "a", &clock), error!(EIO));
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn reconnect_into_closed_server_triggers_fatal_disconnect() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (mut announced_rx, mut disconnected_rx) = watch_provider_events(kernel);

            let clock = FakeClock::with_timeout(zx::BootInstant::get(), TEST_FAST_TIMEOUT);
            let mut handle = add_timeout_then_reconnect_provider(
                &dir,
                "dying",
                /* timeout_count = */ 1,
                /* suspend_clock = */ None,
                ReconnectBehavior::CloseImmediately,
            );

            let provider = announced_rx.next().await.expect("provider discovered");
            assert_eq!(read_total_time_ms(&provider, "a", &clock).await, error!(EIO));
            handle.first_channel_closed_rx.next().await.expect("timed-out channel closed");

            // After `STATS_CACHE_TTL`, reconnecting opens a fresh channel which the server closes
            // immediately, returning `EIO` and triggering fatal teardown without reconnecting
            // again.
            clock.advance(STATS_CACHE_TTL);
            clock.set_timeout(PROVIDER_TIMEOUT);
            assert_eq!(read_total_time_ms(&provider, "a", &clock).await, error!(EIO));
            assert_eq!(disconnected_rx.next().await.as_deref(), Some("dying"));
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 2);

            clock.advance(STATS_CACHE_TTL);
            assert_eq!(total_time_ms(&provider, "a", &clock), error!(EIO));
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn slower_timeout_on_old_channel_does_not_discard_replacement_channel() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (mut announced_rx, mut disconnected_rx) = watch_provider_events(kernel);

            let (_stop_tx, stop_rx) = oneshot::channel::<()>();
            let mut handle = add_timeout_then_reconnect_provider(
                &dir,
                "stale_timeout",
                /* timeout_count = */ 1,
                /* suspend_clock = */ None,
                ReconnectBehavior::Serve(vec![stats("a", vec![state(0, 1, 20)])], stop_rx.shared()),
            );

            let provider = announced_rx.next().await.expect("provider discovered");
            let base_time = zx::BootInstant::get();

            // Start a slower-timeout reader on channel 1 first and wait until the server receives
            // its `GetStats` request so it definitely retains a clone of channel 1 across the
            // fast reader's timeout and the subsequent reconnect.
            let slow_clock = FakeClock::with_timeout(base_time, PROVIDER_TIMEOUT);
            let slow_reader = read_total_time_ms(&provider, "a", &slow_clock);
            handle.first_get_stats_rx.next().await.expect("slow reader request on channel 1");

            // Start a fast-timeout reader on channel 1; it times out first, clearing `proxy` to
            // `None` while the slow reader still holds channel 1 open.
            let fast_clock = FakeClock::with_timeout(base_time, TEST_FAST_TIMEOUT);
            assert_eq!(read_total_time_ms(&provider, "a", &fast_clock).await, error!(EIO));

            // Advance past `STATS_CACHE_TTL` so a third reader lazily opens and installs
            // replacement channel 2 while the slow reader is still blocked on channel 1.
            let reconnect_clock = FakeClock::at(base_time + STATS_CACHE_TTL);
            assert_eq!(read_total_time_ms(&provider, "a", &reconnect_clock).await, Ok(20));
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 2);

            // When the slow reader on channel 1 eventually times out, its `Arc::ptr_eq` check must
            // leave replacement channel 2 installed while dropping its last clone of channel 1.
            assert_eq!(slow_reader.await, error!(EIO));
            handle
                .first_channel_closed_rx
                .next()
                .await
                .expect("channel 1 closed after slow reader dropped its clone");

            // A subsequent read after `STATS_CACHE_TTL` must reuse channel 2 without opening a
            // third channel or tearing down subscribers.
            reconnect_clock.advance(STATS_CACHE_TTL);
            assert_eq!(read_total_time_ms(&provider, "a", &reconnect_clock).await, Ok(20));
            assert_eq!(handle.open_count.load(Ordering::Relaxed), 2);
            assert!(disconnected_rx.try_recv().is_err());
        })
        .await;
    }

    #[::fuchsia::test]
    fn drop_timed_out_proxy_locked_ignores_stale_proxy_after_reconnect() {
        let (stale_proxy, _stale_server) = create_sync_proxy::<fpowerstats::DeviceMarker>();
        let (replacement_proxy, _replacement_server) =
            create_sync_proxy::<fpowerstats::DeviceMarker>();
        let stale_proxy = Arc::new(stale_proxy);
        let replacement_proxy = Arc::new(replacement_proxy);
        let (monitor_tx, mut monitor_rx) = mpsc::unbounded();
        let mut cache = StatsCache::new(
            Some(replacement_proxy.clone()),
            Some(ReconnectState { service_proxy: dummy_service_proxy(), monitor_tx }),
        );

        assert!(
            PowerStatsProvider::drop_timed_out_proxy_locked(&mut cache, &stale_proxy).is_none()
        );

        assert!(cache.proxy.as_ref().is_some_and(|proxy| Arc::ptr_eq(proxy, &replacement_proxy)));
        assert!(cache.reconnect.is_some());
        assert!(monitor_rx.try_recv().is_err());

        assert!(
            PowerStatsProvider::drop_timed_out_proxy_locked(&mut cache, &replacement_proxy)
                .is_none()
        );

        assert!(cache.proxy.is_none());
        assert!(cache.reconnect.is_some());
        assert!(matches!(monitor_rx.try_recv(), Ok(None)));
    }

    #[::fuchsia::test]
    async fn monitor_prefers_queued_pause_update_over_closed_channel() {
        spawn_kernel_and_run(async |current_task| {
            let _dir = start_test_service_dir(current_task.kernel());
            let registry = Arc::new(PowerStatsRegistry::default());
            let (disconnected_tx, mut disconnected_rx) = mpsc::unbounded();
            registry.watch(current_task.kernel(), move |_, provider, scope| {
                let name = provider.instance_name().to_string();
                let disconnected_tx = disconnected_tx.clone();
                scope.on_disconnect(move |_| {
                    let _ = disconnected_tx.unbounded_send(name);
                });
                Ok(())
            });

            let (proxy1, server1) = create_sync_proxy::<fpowerstats::DeviceMarker>();
            let prepared1 = PowerStatsProvider::from_service_instance(
                "queued_pause",
                [fpowerstats::Entity { name: "a".to_string(), states: vec![] }],
                proxy1,
                dummy_service_proxy(),
            );
            let provider = prepared1.provider.clone();
            let mut scope1 = ServiceBindingScope::default();
            registry.on_provider_discovered(current_task, prepared1, &mut scope1);

            // Queue `None` and close `server1` before the monitor task polls `CHANNEL_PEER_CLOSED`,
            // then install a replacement channel; the left `updates.next()` branch must take
            // precedence over `CHANNEL_PEER_CLOSED` on the discarded channel.
            let (proxy2, stream2) = create_sync_proxy_and_stream::<fpowerstats::DeviceMarker>();
            let proxy2 = Arc::new(proxy2);
            {
                let mut cache = provider.cache.lock();
                let stale = cache.proxy.clone().expect("initial proxy installed");
                assert!(
                    PowerStatsProvider::drop_timed_out_proxy_locked(&mut cache, &stale).is_none()
                );
                drop(server1);
                cache
                    .reconnect
                    .as_ref()
                    .expect("reconnect retained")
                    .monitor_tx
                    .unbounded_send(Some(proxy2.clone()))
                    .expect("queue replacement proxy");
                cache.proxy = Some(proxy2);
            }

            let clock = FakeClock::at(zx::BootInstant::get());
            let (stop_server2_tx, stop_server2_rx) = oneshot::channel::<()>();
            let server2_task = fasync::Task::local(async move {
                let serve_fut =
                    pin!(serve_provider(stream2, vec![stats("a", vec![state(0, 1, 42)])]));
                let _ = select(serve_fut, stop_server2_rx).await;
            });
            assert_eq!(read_total_time_ms(&provider, "a", &clock).await, Ok(42));
            assert!(disconnected_rx.try_recv().is_err());

            // Dropping the replacement channel still triggers fatal teardown.
            let _ = stop_server2_tx.send(());
            server2_task.await;
            assert_eq!(disconnected_rx.next().await.as_deref(), Some("queued_pause"));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn crashed_provider_tears_down_before_replacement_instance_binds() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let _dir = start_test_service_dir(kernel);
            let events = Arc::new(Mutex::new(Vec::new()));
            let registry = Arc::new(PowerStatsRegistry::default());
            let events_for_watch = events.clone();
            registry.watch(kernel, move |_, provider, scope| {
                let name = provider.instance_name().to_string();
                events_for_watch.lock().push(format!("bind:{name}"));
                let events_for_disconnect = events_for_watch.clone();
                scope.on_disconnect(move |_| {
                    events_for_disconnect.lock().push(format!("disconnect:{name}"));
                });
                Ok(())
            });

            // Run both discoveries and the intermediate `drop(server1)` inside a single task on
            // `kthreads` so the disconnect monitor task (which also runs on `kthreads`) cannot
            // interleave between closing the first channel and discovering the replacement.
            let (done_tx, done_rx) = oneshot::channel();
            let kernel_for_task = kernel.clone();
            let registry_for_task = registry.clone();
            let events_for_task = events.clone();
            kernel.kthreads.spawn_future(
                move || async move {
                    let system_task = kernel_for_task.kthreads.system_task();
                    let (proxy1, server1) = create_sync_proxy::<fpowerstats::DeviceMarker>();
                    let prepared1 = PowerStatsProvider::from_service_instance(
                        "first",
                        [],
                        proxy1,
                        dummy_service_proxy(),
                    );
                    let mut scope1 = ServiceBindingScope::default();
                    registry_for_task.on_provider_discovered(system_task, prepared1, &mut scope1);
                    assert_eq!(*events_for_task.lock(), vec!["bind:first"]);

                    drop(server1);
                    let (proxy2, _server2) = create_sync_proxy::<fpowerstats::DeviceMarker>();
                    let prepared2 = PowerStatsProvider::from_service_instance(
                        "second",
                        [],
                        proxy2,
                        dummy_service_proxy(),
                    );
                    let mut scope2 = ServiceBindingScope::default();
                    registry_for_task.on_provider_discovered(system_task, prepared2, &mut scope2);
                    assert_eq!(
                        *events_for_task.lock(),
                        vec!["bind:first", "disconnect:first", "bind:second"]
                    );

                    let remaining = registry_for_task.inner.lock().providers.clone();
                    for active in remaining {
                        registry_for_task.on_provider_disconnected(system_task, &active);
                    }
                    let _ = done_tx.send(());
                },
                "crashed_provider_replacement_test",
            );
            done_rx.await.expect("kthreads task completed");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn entity_stats_slower_reply_does_not_replace_newer_report() {
        let (proxy, mut stream) = create_sync_proxy_and_stream::<fpowerstats::DeviceMarker>();
        let (first_received_tx, first_received_rx) = oneshot::channel::<()>();
        let (newer_cached_tx, newer_cached_rx) = oneshot::channel::<()>();
        let provider = Arc::new(PowerStatsProvider::new("racing", ["a"], proxy));
        let clock = FakeClock::at(zx::BootInstant::get());
        join(
            async move {
                let Some(Ok(fpowerstats::DeviceRequest::GetStats { responder: first })) =
                    stream.next().await
                else {
                    panic!("expected first GetStats");
                };
                first_received_tx.send(()).expect("send first_received");
                let Some(Ok(fpowerstats::DeviceRequest::GetStats { responder: second })) =
                    stream.next().await
                else {
                    panic!("expected second GetStats");
                };
                // Reply to the second call first, and to the first call only once the reply to the
                // second call is cached.
                let _ = second.send(&[stats("a", vec![state(0, 1, 20)])]);
                newer_cached_rx.await.expect("newer report cached");
                let _ = first.send(&[stats("a", vec![state(0, 1, 10)])]);
            },
            async move {
                let slow_reader = {
                    let provider = provider.clone();
                    let clock = clock.clone();
                    fasync::unblock(move || total_time_ms(&provider, "a", &clock))
                };
                first_received_rx.await.expect("first GetStats received");
                let fast_provider = provider.clone();
                let fast_clock = clock.clone();
                assert_eq!(
                    fasync::unblock(move || total_time_ms(&fast_provider, "a", &fast_clock)).await,
                    Ok(20)
                );
                newer_cached_tx.send(()).expect("signal newer report cached");
                assert_eq!(slow_reader.await, Ok(10));

                // The cached report is the reply to the second call.
                assert_eq!(total_time_ms(&provider, "a", &clock), Ok(20));
            },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn entity_stats_reuses_report_until_ttl_after_channel_closes() {
        let (proxy, mut stream) = create_sync_proxy_and_stream::<fpowerstats::DeviceMarker>();
        let server_task = fasync::Task::local(async move {
            if let Some(Ok(fpowerstats::DeviceRequest::GetStats { responder })) =
                stream.next().await
            {
                let _ = responder.send(&[stats("a", vec![state(0, 1, 10)])]);
            }
        });
        let provider = Arc::new(PowerStatsProvider::new("closed", ["a"], proxy));
        let clock = FakeClock::at(zx::BootInstant::get());
        assert!(!provider.is_channel_closed());

        let first_provider = provider.clone();
        let first_clock = clock.clone();
        assert_eq!(
            fasync::unblock(move || total_time_ms(&first_provider, "a", &first_clock)).await,
            Ok(10)
        );
        server_task.await;
        assert!(provider.is_channel_closed());
        assert_eq!(total_time_ms(&provider, "a", &clock), Ok(10));

        clock.advance(STATS_CACHE_TTL);
        assert_eq!(total_time_ms(&provider, "a", &clock), error!(EIO));
    }

    #[::fuchsia::test]
    async fn retains_full_entity_metadata_including_states() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);

            let (notified_tx, mut notified_rx) = mpsc::unbounded();
            PowerStatsProvider::watch(kernel, move |_, provider, _| {
                let _ = notified_tx.unbounded_send(provider.clone());
                Ok(())
            });

            let stale_duplicate = fpowerstats::Entity {
                name: "cap_dvfs_clk_dsu".to_string(),
                states: vec![fpowerstats::State { id: 0, name: "stale".to_string() }],
            };
            let expected_dsu = fpowerstats::Entity {
                name: "cap_dvfs_clk_dsu".to_string(),
                states: vec![
                    fpowerstats::State { id: 3, name: "2188000000".to_string() },
                    fpowerstats::State { id: 23, name: "115000000".to_string() },
                ],
            };
            let expected_soc =
                fpowerstats::Entity { name: "lpcm_soc".to_string(), states: Vec::new() };
            let entities = vec![stale_duplicate, expected_dsu.clone(), expected_soc.clone()];
            add_service_instance(
                &dir,
                "dsu",
                vfs::service::host(move |stream| {
                    serve_provider_with_entities(
                        stream,
                        entities.clone(),
                        vec![],
                        /* get_entities_count = */ None,
                        /* get_stats_count = */ None,
                    )
                }),
            );

            let provider = notified_rx.next().await.expect("provider discovered");
            assert_eq!(provider.entity("cap_dvfs_clk_dsu"), Some(&expected_dsu));
            assert_eq!(provider.entity("lpcm_soc"), Some(&expected_soc));
            assert_eq!(provider.entity("missing"), None);
            let mut reported: Vec<_> = provider.entities().collect();
            reported.sort_by(|a, b| a.name.cmp(&b.name));
            assert_eq!(reported, vec![&expected_dsu, &expected_soc]);
            assert_eq!(
                provider.entity_names().collect::<HashSet<_>>(),
                HashSet::from(["cap_dvfs_clk_dsu", "lpcm_soc"])
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn entity_stats_short_circuits_unknown_entity_without_rpc() {
        let (proxy, stream) = create_sync_proxy_and_stream::<fpowerstats::DeviceMarker>();
        let call_count = Arc::new(AtomicU64::new(0));
        join(
            serve_stats(stream, call_count.clone(), |_| {
                vec![
                    stats("known", vec![state(0, 1, 42)]),
                    stats("unadvertised", vec![state(0, 1, 99)]),
                ]
            }),
            fasync::unblock(move || {
                let provider = PowerStatsProvider::new("test", ["known"], proxy);
                let clock = FakeClock::at(zx::BootInstant::get());

                assert_eq!(total_time_ms(&provider, "unadvertised", &clock), error!(EIO));
                assert_eq!(call_count.load(Ordering::Relaxed), 0);

                assert_eq!(total_time_ms(&provider, "known", &clock), Ok(42));
                assert_eq!(call_count.load(Ordering::Relaxed), 1);

                // Even after the snapshot cache is populated with a report containing
                // `"unadvertised"`, unadvertised entities remain rejected with `EIO`.
                assert_eq!(total_time_ms(&provider, "unadvertised", &clock), error!(EIO));
                assert_eq!(call_count.load(Ordering::Relaxed), 1);
            }),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn single_get_entities_and_snapshot_cache_shared_across_subscribers() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);

            let (mut sub1_rx, _) = watch_provider_events(kernel);
            let (mut sub2_rx, _) = watch_provider_events(kernel);

            let get_entities_count = Arc::new(AtomicU64::new(0));
            let get_stats_count = Arc::new(AtomicU64::new(0));
            let entities = vec![
                fpowerstats::Entity { name: "gpu_dvfs".to_string(), states: vec![] },
                fpowerstats::Entity { name: "cpu_c2".to_string(), states: vec![] },
            ];
            let reports = vec![
                stats("gpu_dvfs", vec![state(0, 3, 90)]),
                stats("cpu_c2", vec![state(0, 5, 120)]),
            ];
            {
                let get_entities_count = get_entities_count.clone();
                let get_stats_count = get_stats_count.clone();
                add_service_instance(
                    &dir,
                    "shared_driver",
                    vfs::service::host(move |stream| {
                        serve_provider_with_entities(
                            stream,
                            entities.clone(),
                            reports.clone(),
                            Some(get_entities_count.clone()),
                            Some(get_stats_count.clone()),
                        )
                    }),
                );
            }

            let provider1 = sub1_rx.next().await.expect("sub1 discovered provider");
            let provider2 = sub2_rx.next().await.expect("sub2 discovered provider");
            assert!(Arc::ptr_eq(&provider1, &provider2));
            assert_eq!(get_entities_count.load(Ordering::Relaxed), 1);

            let clock = FakeClock::at(zx::BootInstant::get());
            assert_eq!(total_time_ms(&provider1, "cpu_c2", &clock), Ok(120));
            assert_eq!(total_time_ms(&provider2, "gpu_dvfs", &clock), Ok(90));
            assert_eq!(get_stats_count.load(Ordering::Relaxed), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn late_subscriber_replays_live_provider_without_requerying_and_tears_down_on_disconnect()
    {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (mut early_rx, mut early_disc_rx) = watch_provider_events(kernel);

            let get_entities_count = Arc::new(AtomicU64::new(0));
            let stop_tx = {
                let get_entities_count = get_entities_count.clone();
                add_stoppable_service_instance(&dir, "live", move |stream| {
                    serve_provider_with_entities(
                        stream,
                        vec![fpowerstats::Entity { name: "cpu_c2".to_string(), states: vec![] }],
                        vec![],
                        Some(get_entities_count.clone()),
                        /* get_stats_count = */ None,
                    )
                })
            };

            let early_provider = early_rx.next().await.expect("early subscriber bound");
            assert_eq!(get_entities_count.load(Ordering::Relaxed), 1);

            // Register a late subscriber after the provider is already live.
            let (mut late_rx, mut late_disc_rx) = watch_provider_events(kernel);

            let late_provider = late_rx.next().await.expect("late subscriber replayed");
            assert!(Arc::ptr_eq(&early_provider, &late_provider));
            assert_eq!(get_entities_count.load(Ordering::Relaxed), 1);

            // Disconnecting tears down both early and late subscribers.
            let _ = stop_tx.send(());
            assert_eq!(early_disc_rx.next().await.as_deref(), Some("live"));
            assert_eq!(late_disc_rx.next().await.as_deref(), Some("live"));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn ignored_provider_stays_open_for_late_subscriber_without_requerying() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);

            let (early_tx, mut early_rx) = mpsc::unbounded();
            // Return `Ok(())` without attaching hooks or scoped devices to ignore the provider.
            PowerStatsProvider::watch(kernel, move |_, provider, _| {
                let _ = early_tx.unbounded_send(Arc::downgrade(provider));
                Ok(())
            });

            let get_entities_count = Arc::new(AtomicU64::new(0));
            {
                let get_entities_count = get_entities_count.clone();
                add_service_instance(
                    &dir,
                    "ignored_by_early",
                    vfs::service::host(move |stream| {
                        serve_provider_with_entities(
                            stream,
                            vec![fpowerstats::Entity {
                                name: "cpu_c2".to_string(),
                                states: vec![],
                            }],
                            vec![],
                            Some(get_entities_count.clone()),
                            /* get_stats_count = */ None,
                        )
                    }),
                );
            }

            let weak_provider = early_rx.next().await.expect("early subscriber invoked");
            assert_eq!(get_entities_count.load(Ordering::Relaxed), 1);
            assert!(weak_provider.strong_count() > 0);

            let (mut late_rx, _) = watch_provider_events(kernel);
            let late_provider = late_rx.next().await.expect("late subscriber replayed");
            let early_provider = weak_provider.upgrade().expect("provider stayed open");
            assert!(Arc::ptr_eq(&early_provider, &late_provider));
            assert_eq!(get_entities_count.load(Ordering::Relaxed), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn watcher_exit_drains_subscribers_and_discards_late_watch() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let (early_dropped_tx, early_dropped_rx) = oneshot::channel::<()>();
            PowerStatsProvider::watch(kernel, move |_, _, _| {
                let _keep = &early_dropped_tx;
                Ok(())
            });

            let _ = early_dropped_rx.await;

            let (late_dropped_tx, mut late_dropped_rx) = oneshot::channel::<()>();
            PowerStatsProvider::watch(kernel, move |_, _, _| {
                let _keep = &late_dropped_tx;
                Ok(())
            });
            assert_eq!(late_dropped_rx.try_recv(), Err(oneshot::Canceled));
        })
        .await;
    }
}
