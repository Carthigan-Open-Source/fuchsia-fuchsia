// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://fxbug.dev/595322266): Temporary soft-transition compatibility copy for
// callers still importing `starnix_core::device::service_watcher`. Unit tests moved to
// `//src/starnix/kernel/service_watcher`. Remove this file once all callers migrate.
// Intentionally omits `#[deprecated]` because downstream crates compile with `-Dwarnings`.
//
//! Shared per-[`Kernel`] discovery and lifecycle binding between Fuchsia FIDL services
//! (`/svc/<ServiceName>`) and Starnix modules.
//!
//! # Intended Mode of Operation
//!
//! Starnix modules expose hardware backed by Fuchsia Driver Framework drivers to Linux userspace
//! via [`DeviceRegistry`](crate::device::DeviceRegistry). Because Fuchsia driver startup and
//! teardown are asynchronous relative to Starnix container boot, modules use [`ServiceWatcher`] to
//! watch a FIDL service directory once per `(Kernel, ServiceMarker)` and fan out discovered
//! instances to registered subscribers.
//!
//! Modules typically follow one of two lifecycle patterns:
//!
//! 1. **Dynamic Linux devices:** The module registers Linux devices with
//!    [`DeviceRegistry`](crate::device::DeviceRegistry) in its `bind` callback once a matching
//!    Fuchsia service instance is discovered (and, if needed, asynchronously prepared), attaching
//!    them via [`ServiceBindingScope::add_scoped_device`]. When the Fuchsia driver disconnects,
//!    the scope removes those devices in reverse registration order (children before parents) so a
//!    restarted driver can recreate them cleanly.
//! 2. **Static Linux devices with dynamic backends:** The module registers its Linux devices
//!    synchronously during container initialization to be immediately available, then uses
//!    `ServiceWatcher` to attach, detach, and re-attach the backing Fuchsia service proxy as the
//!    driver starts, stops, or restarts.
//!
//! # Driver Framework Assumptions
//!
//! `ServiceWatcher` assumes the following service-directory semantics from the Fuchsia Driver
//! Framework and Component Manager:
//!
//! * **Ephemeral, aggregated instances:** Multiple independent Fuchsia drivers exposing the same
//!   FIDL service share a single `/svc/<ServiceName>` directory under ephemeral,
//!   framework-generated names with no semantic meaning (restarted drivers receive fresh names).
//!   Modules that need async FIDL setup or filtering before binding run that work in `prepare`.
//! * **Asynchronous, ready-on-publish arrival:** Instances may appear before container startup,
//!   arbitrarily late, or never, and are assumed ready to serve once published. Failed or timed-out
//!   `prepare` calls are not retried unless the instance is removed and re-published.
//! * **Stop-before-start on driver restart:** When a Fuchsia driver restarts, its old directory
//!   entry is removed before the replacement entry is added, so the old binding always tears down
//!   before the replacement binds.
//! * **Disconnect detection:** Bindings tear down when their directory entry is removed or
//!   replaced, when the service directory closes or the watcher exits, or when any channel
//!   registered via [`ServiceBindingScope::monitor_channel`] or
//!   [`ServiceBindingScope::monitor_async_channel`] observes peer closure (detecting crashes
//!   promptly while isolating teardown to the affected binding). If the service directory closes
//!   or the watcher exits, all active bindings tear down and discovery ends permanently for that
//!   [`Kernel`].
//!
//! # Callbacks and Concurrency
//!
//! * **`prepare` (optional, async):** Runs concurrently across instances with no locks held so a
//!   slow provider cannot stall healthy ones. Callers **must** bound FIDL calls with finite
//!   timeouts; returning `None` skips `bind`.
//! * **`bind` and `on_disconnect` (sync, serialized per registration):** Run on the kernel's main
//!   async executor with `system_task` while holding `ServiceWatcherDriverStateLock`. Callbacks
//!   **must not block** and may only acquire locks ordered after `ServiceWatcherDriverStateLock`.
//!   Returning `Err` from `bind` rolls back `scope` in reverse order; returning `Ok(())` without
//!   attaching any hooks or scoped devices releases `scope` immediately.
//! * **Lifetime & threading:** Registrations live for the lifetime of the [`Kernel`]. The service
//!   proxy passed to `prepare` or `bind` may be cloned to open synchronous protocol connections
//!   from blocking syscall threads.

use crate::device::kobject::Device;
use crate::task::{CurrentTask, Kernel};
use anyhow::Context as _;
use fidl::endpoints::{MemberOpener, Proxy, ServiceMarker, ServiceProxy as _, SynchronousProxy};
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use fuchsia_component::client as fclient;
use fuchsia_fs::directory::{WatchEvent, WatchMessage, Watcher, WatcherStreamError};
use futures::channel::oneshot;
use futures::future::{Either, Shared, join_all, select, select_all};
use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use starnix_logging::{log_info, log_warn};
use starnix_sync::{
    LockDepMutex, LockGuarded, LockLevel, ServiceWatcherDriverStateLock, ServiceWatcherInnerLock,
};
use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use vfs::directory::immutable::Simple;
use zx::Peered as _;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

trait MonitoredChannel: Send + Sync + 'static {
    fn as_channel(&self) -> &zx::Channel;
}

impl<P: SynchronousProxy + Send + Sync + 'static> MonitoredChannel for P {
    fn as_channel(&self) -> &zx::Channel {
        SynchronousProxy::as_channel(self)
    }
}

struct AsyncProxyChannel<P>(P);

impl<P: Proxy + Send + Sync + 'static> MonitoredChannel for AsyncProxyChannel<P> {
    fn as_channel(&self) -> &zx::Channel {
        self.0.as_channel().as_ref()
    }
}

#[derive(Default)]
struct ServiceBinding {
    monitored_channels: Vec<Arc<dyn MonitoredChannel>>,
    teardown_hooks: Vec<Box<dyn FnOnce(&CurrentTask) + Send>>,
}

impl ServiceBinding {
    fn teardown(&mut self, current_task: &CurrentTask) {
        self.monitored_channels.clear();
        for hook in self.teardown_hooks.drain(..).rev() {
            hook(current_task);
        }
    }
}

/// Lifetime scope for a Starnix module's binding to a discovered FIDL service instance.
///
/// Passed to a module's `bind` callback to associate Linux devices, cleanup callbacks, and
/// optional channel liveness monitors with that binding.
///
/// If `bind` returns `Err(...)`, all hooks and scoped devices registered so far run immediately
/// in reverse registration order and nothing is retained. If `bind` returns `Ok(())` with at least
/// one registered disconnect hook or scoped device, the binding remains active until the service
/// instance is removed/replaced, the service directory closes, or any monitored channel observes
/// `ZX_CHANNEL_PEER_CLOSED`, at which point all hooks run once in reverse registration order on
/// the kernel's main async executor with
/// [`KernelThreads::system_task`](crate::task::KernelThreads::system_task). If `bind` returns
/// `Ok(())` without registering any hooks or scoped devices, the scope (and any monitored
/// channels) is dropped immediately.
///
/// Reverse registration order ensures child [`Device`]s registered after their parent [`Device`]
/// are removed child-before-parent, as required by
/// [`DeviceRegistry::remove_device`](crate::device::DeviceRegistry::remove_device).
#[derive(Default)]
pub struct ServiceBindingScope {
    binding: ServiceBinding,
}

impl ServiceBindingScope {
    /// Retains synchronous FIDL `proxy` for the lifetime of this binding and monitors its
    /// underlying Zircon channel for `ZX_CHANNEL_PEER_CLOSED`.
    ///
    /// Multiple channels may be monitored on the same scope; peer closure on any monitored
    /// channel tears down this binding (without affecting other subscribers watching the same
    /// service) even before `REMOVE_FILE` arrives from Component Manager.
    pub fn monitor_channel<P: SynchronousProxy + Send + Sync + 'static>(&mut self, proxy: Arc<P>) {
        self.binding.monitored_channels.push(proxy);
    }

    /// Retains async FIDL `proxy` for the lifetime of this binding and monitors its underlying
    /// Zircon channel for `ZX_CHANNEL_PEER_CLOSED`.
    ///
    /// Multiple channels may be monitored on the same scope; see [`Self::monitor_channel`].
    pub fn monitor_async_channel<P: Proxy + Send + Sync + 'static>(&mut self, proxy: P) {
        self.binding.monitored_channels.push(Arc::new(AsyncProxyChannel(proxy)));
    }

    /// Registers `hook` to run when this binding tears down (or rolls back if `bind` returns
    /// `Err`).
    ///
    /// Hooks run once in reverse registration order relative to other hooks and scoped devices,
    /// synchronously on the kernel's main async executor with `system_task` while holding the
    /// registering watcher's subscriber lock (for example, `ServiceWatcherDriverStateLock` for
    /// [`ServiceWatcher`] or `PowerStatsSubscriberLock` for `PowerStatsProvider::watch`).
    /// `hook` must not block and must respect lock ordering.
    pub fn on_disconnect(&mut self, hook: impl FnOnce(&CurrentTask) + Send + 'static) {
        self.binding.teardown_hooks.push(Box::new(hook));
    }

    /// Associates `device` with this binding so it is removed via
    /// [`DeviceRegistry::remove_device`](crate::device::DeviceRegistry::remove_device) when the
    /// binding tears down (or rolls back if `bind` returns `Err`), returning `device`.
    ///
    /// Register parent devices before child devices so reverse-order teardown removes children
    /// first.
    pub fn add_scoped_device(&mut self, device: Device) -> Device {
        let device_to_remove = device.clone();
        self.on_disconnect(move |current_task| {
            current_task.kernel().device_registry.remove_device(current_task, device_to_remove);
        });
        device
    }

    fn teardown(mut self, current_task: &CurrentTask) {
        self.binding.teardown(current_task);
    }

    fn into_active_binding<W>(
        self,
        instance_active: Arc<LockGuarded<AtomicBool, W>>,
    ) -> Option<(ActiveBinding<W>, Option<(Vec<Arc<dyn MonitoredChannel>>, oneshot::Receiver<()>)>)>
    {
        if self.binding.teardown_hooks.is_empty() {
            // Drop any monitored channels immediately when the driver attached nothing to tear
            // down so ignored instances retain no open channels or monitor tasks.
            return None;
        }
        let (cancel_tx, monitored) = if self.binding.monitored_channels.is_empty() {
            (None, None)
        } else {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some((self.binding.monitored_channels.clone(), rx)))
        };
        let active =
            ActiveBinding { instance_active, binding: self.binding, _cancel_monitor: cancel_tx };
        Some((active, monitored))
    }
}

impl std::fmt::Debug for ServiceBindingScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceBindingScope")
            .field("monitored_channels_len", &self.binding.monitored_channels.len())
            .field("teardown_hooks_len", &self.binding.teardown_hooks.len())
            .finish()
    }
}

struct InstanceEntry<S: ServiceMarker> {
    name: String,
    proxy: Arc<S::Proxy>,
    active: Arc<LockGuarded<AtomicBool, ServiceWatcherInner<S>>>,
}

impl<S: ServiceMarker> Clone for InstanceEntry<S> {
    fn clone(&self) -> Self {
        Self { name: self.name.clone(), proxy: self.proxy.clone(), active: self.active.clone() }
    }
}

struct ActiveBinding<W> {
    instance_active: Arc<LockGuarded<AtomicBool, W>>,
    binding: ServiceBinding,
    _cancel_monitor: Option<oneshot::Sender<()>>,
}

impl<W> ActiveBinding<W> {
    fn is_stale(&self) -> bool {
        !self.instance_active.load(Ordering::Acquire)
            || self
                .binding
                .monitored_channels
                .iter()
                .any(|ch| ch.as_channel().is_closed().unwrap_or(true))
    }

    fn teardown(mut self, current_task: &CurrentTask) {
        self.binding.teardown(current_task);
    }
}

struct SubscriberState<Bind, W> {
    bind: Bind,
    active_bindings: Vec<ActiveBinding<W>>,
}

/// Manages per-subscriber [`ServiceBindingScope`] bindings under lock level `L`, serializing
/// `teardown` and `bind` calls, checking instance liveness, rolling back failed binds, and
/// monitoring channels for peer closure.
pub struct ScopedSubscriber<Bind, L, W> {
    /// Protects `bind` and `active_bindings`, serializing all `teardown` and `bind` calls for
    /// this subscriber so an old binding's teardown always completes before a replacement or
    /// restarted instance's `bind` closure runs.
    ///
    /// To prevent lock inversion with registry/watcher state locks, code holding `state` must
    /// never lock the parent registry; instance liveness and channel closure are checked via
    /// lock-free atomics (`instance_active`) and kernel handle signals.
    state: LockDepMutex<SubscriberState<Bind, W>, L>,
}

impl<Bind, L, W> ScopedSubscriber<Bind, L, W>
where
    Bind: Send + 'static,
    L: LockLevel + Send + Sync + 'static,
    W: 'static,
{
    pub fn new(bind: Bind) -> Arc<Self> {
        Arc::new(Self {
            state: LockDepMutex::new(SubscriberState { bind, active_bindings: Vec::new() }),
        })
    }

    fn cleanup_stale_bindings_locked(
        state: &mut SubscriberState<Bind, W>,
        current_task: &CurrentTask,
    ) {
        let mut i = 0;
        while i < state.active_bindings.len() {
            if state.active_bindings[i].is_stale() {
                // Do not clear `binding.instance_active` here: a binding may be stale only
                // because this subscriber's monitored channel closed, which must not poison other
                // subscribers sharing the same instance entry.
                let binding = state.active_bindings.swap_remove(i);
                binding.teardown(current_task);
            } else {
                i += 1;
            }
        }
    }

    pub fn cleanup_stale_bindings(&self, current_task: &CurrentTask) {
        {
            let mut state = self.state.lock();
            Self::cleanup_stale_bindings_locked(&mut state, current_task);
        }
        // Service tasks run inside `fasync::Task::local` on `kthreads`, whose outer
        // `WrappedMainFuture` only cleans up when the loop exits, so flush any
        // `FsNode`/`FileObject` drops queued by teardown hooks now.
        current_task.trigger_delayed_releaser();
    }

    fn bind_locked<P>(
        state: &mut SubscriberState<Bind, W>,
        current_task: &CurrentTask,
        instance_active: &Arc<LockGuarded<AtomicBool, W>>,
        payload: P,
        on_err: impl FnOnce(anyhow::Error),
    ) -> Option<(Vec<Arc<dyn MonitoredChannel>>, oneshot::Receiver<()>)>
    where
        Bind: FnMut(&CurrentTask, P, &mut ServiceBindingScope) -> Result<(), anyhow::Error>,
    {
        // Synchronously tear down any bindings whose channels have already closed or whose backing
        // entries have been removed or replaced so a restarted instance never races against a
        // pending `OnSignals` or `REMOVE_FILE` wakeup.
        Self::cleanup_stale_bindings_locked(state, current_task);

        if !instance_active.load(Ordering::Acquire)
            || state
                .active_bindings
                .iter()
                .any(|binding| Arc::ptr_eq(&binding.instance_active, instance_active))
        {
            return None;
        }

        let mut scope = ServiceBindingScope::default();
        if let Err(e) = (state.bind)(current_task, payload, &mut scope) {
            on_err(e);
            scope.teardown(current_task);
            return None;
        }
        if !instance_active.load(Ordering::Acquire) {
            scope.teardown(current_task);
            return None;
        }
        let (active, monitored) = scope.into_active_binding(instance_active.clone())?;
        state.active_bindings.push(active);
        monitored
    }

    pub fn bind<P>(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        instance_active: &Arc<LockGuarded<AtomicBool, W>>,
        payload: P,
        on_err: impl FnOnce(anyhow::Error),
    ) where
        Bind: FnMut(&CurrentTask, P, &mut ServiceBindingScope) -> Result<(), anyhow::Error>,
    {
        let monitored_channels = {
            let mut state = self.state.lock();
            Self::bind_locked(&mut state, current_task, instance_active, payload, on_err)
        };
        current_task.trigger_delayed_releaser();
        let Some((monitored_channels, cancel_rx)) = monitored_channels else {
            return;
        };

        let kernel = current_task.kernel();
        let weak_kernel = kernel.weak_self.clone();
        let weak_subscriber = Arc::downgrade(self);
        kernel.kthreads.spawn_future(
            move || async move {
                let peer_closed = {
                    let signal_futs: Vec<_> = monitored_channels
                        .iter()
                        .map(|ch| {
                            Box::pin(fasync::OnSignals::new(
                                ch.as_channel(),
                                zx::Signals::CHANNEL_PEER_CLOSED,
                            ))
                        })
                        .collect();
                    let any_closed = select_all(signal_futs);
                    matches!(select(cancel_rx, any_closed).await, Either::Right(_))
                };
                drop(monitored_channels);
                if peer_closed
                    && let (Some(kernel), Some(subscriber)) =
                        (weak_kernel.upgrade(), weak_subscriber.upgrade())
                {
                    subscriber.cleanup_stale_bindings(kernel.kthreads.system_task());
                }
            },
            "service_watcher_disconnect_monitor",
        );
    }
}

trait ServiceDriver<S: ServiceMarker>: Send + Sync {
    fn handle_instance<'a>(
        self: Arc<Self>,
        weak_kernel: &'a Weak<Kernel>,
        instance: InstanceEntry<S>,
    ) -> BoxFuture<'a, ()>;

    fn cleanup_stale_bindings(&self, weak_kernel: &Weak<Kernel>);
}

struct DriverEntry<S: ServiceMarker, P, Prepare, PrepareFut, Bind> {
    prepare: Prepare,
    subscriber: Arc<ScopedSubscriber<Bind, ServiceWatcherDriverStateLock, ServiceWatcherInner<S>>>,
    _marker: PhantomData<fn(S, P, PrepareFut)>,
}

impl<S, P, Prepare, PrepareFut, Bind> DriverEntry<S, P, Prepare, PrepareFut, Bind>
where
    S: ServiceMarker<Proxy: Send + Sync + 'static>,
    P: Send + 'static,
    Prepare: Fn(Arc<S::Proxy>) -> PrepareFut + Send + Sync + 'static,
    PrepareFut: Future<Output = Option<P>> + Send + 'static,
    Bind: FnMut(&CurrentTask, P, &mut ServiceBindingScope) -> Result<(), anyhow::Error>
        + Send
        + 'static,
{
    fn new(prepare: Prepare, bind: Bind) -> Arc<Self> {
        Arc::new(Self { prepare, subscriber: ScopedSubscriber::new(bind), _marker: PhantomData })
    }
}

impl<S, P, Prepare, PrepareFut, Bind> ServiceDriver<S>
    for DriverEntry<S, P, Prepare, PrepareFut, Bind>
where
    S: ServiceMarker<Proxy: Send + Sync + 'static>,
    P: Send + 'static,
    Prepare: Fn(Arc<S::Proxy>) -> PrepareFut + Send + Sync + 'static,
    PrepareFut: Future<Output = Option<P>> + Send + 'static,
    Bind: FnMut(&CurrentTask, P, &mut ServiceBindingScope) -> Result<(), anyhow::Error>
        + Send
        + 'static,
{
    fn handle_instance<'a>(
        self: Arc<Self>,
        weak_kernel: &'a Weak<Kernel>,
        instance: InstanceEntry<S>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if !instance.active.load(Ordering::Acquire) || weak_kernel.strong_count() == 0 {
                return;
            }
            let Some(prepared) = (self.prepare)(instance.proxy.clone()).await else {
                return;
            };
            if let Some(kernel) = weak_kernel.upgrade()
                && instance.active.load(Ordering::Acquire)
            {
                self.subscriber.bind(
                    kernel.kthreads.system_task(),
                    &instance.active,
                    prepared,
                    |e| {
                        log_warn!(
                            "{}: failed to bind instance {}: {e:#}",
                            S::SERVICE_NAME,
                            instance.name
                        );
                    },
                );
            }
        })
    }

    fn cleanup_stale_bindings(&self, weak_kernel: &Weak<Kernel>) {
        if let Some(kernel) = weak_kernel.upgrade() {
            self.subscriber.cleanup_stale_bindings(kernel.kthreads.system_task());
        }
    }
}

struct ServiceWatcherInner<S: ServiceMarker> {
    instances: HashMap<String, InstanceEntry<S>>,
    drivers: Vec<Arc<dyn ServiceDriver<S>>>,
    /// Kept alive until the watcher exits so dropping it cancels any in-flight late-subscriber
    /// replay futures and signals subsequent registrations to be discarded.
    exit_tx: Option<oneshot::Sender<()>>,
}

struct ServiceWatcherState<S: ServiceMarker> {
    watch_started: AtomicBool,
    guard_shutdown: Shared<oneshot::Receiver<()>>,
    exit_shutdown: Shared<oneshot::Receiver<()>>,
    inner: LockDepMutex<ServiceWatcherInner<S>, ServiceWatcherInnerLock>,
}

impl<S: ServiceMarker> ServiceWatcherState<S> {
    fn new(guard_shutdown: Shared<oneshot::Receiver<()>>) -> Self {
        let (exit_tx, exit_rx) = oneshot::channel();
        Self {
            watch_started: AtomicBool::new(false),
            guard_shutdown,
            exit_shutdown: exit_rx.shared(),
            inner: LockDepMutex::new(ServiceWatcherInner {
                instances: HashMap::new(),
                drivers: Vec::new(),
                exit_tx: Some(exit_tx),
            }),
        }
    }
}

/// Owned by `Kernel::expando`; dropping it cancels the background directory watcher and any
/// in-flight replay futures immediately even while the watched service directory is idle.
struct ServiceWatcherGuard<S: ServiceMarker> {
    state: Arc<ServiceWatcherState<S>>,
    /// Dropped directly on guard drop so tearing down or losing an `Expando::get` race never
    /// acquires `ServiceWatcherInnerLock` while `ExpandoLock` is held.
    _shutdown_tx: oneshot::Sender<()>,
}

impl<S: ServiceMarker> Default for ServiceWatcherGuard<S> {
    fn default() -> Self {
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        Self {
            state: Arc::new(ServiceWatcherState::new(shutdown_rx.shared())),
            _shutdown_tx: shutdown_tx,
        }
    }
}

impl<S: ServiceMarker<Proxy: Send + Sync + 'static>> ServiceWatcherState<S> {
    fn record_instance(
        &self,
        instance_name: String,
        proxy: Arc<S::Proxy>,
    ) -> (InstanceEntry<S>, Vec<Arc<dyn ServiceDriver<S>>>, bool) {
        let mut inner = self.inner.lock();
        let entry = InstanceEntry {
            name: instance_name.clone(),
            proxy,
            active: Arc::new(LockGuarded::new(AtomicBool::new(true))),
        };
        let replaced = inner
            .instances
            .insert(instance_name, entry.clone())
            .inspect(|old| old.active.write(&inner).store(false, Ordering::Release))
            .is_some();
        let drivers = inner.drivers.clone();
        (entry, drivers, replaced)
    }

    fn remove_instance(&self, instance_name: &str) -> Vec<Arc<dyn ServiceDriver<S>>> {
        let mut inner = self.inner.lock();
        let removed = inner
            .instances
            .remove(instance_name)
            .inspect(|old| old.active.write(&inner).store(false, Ordering::Release))
            .is_some();
        if removed { inner.drivers.clone() } else { Vec::new() }
    }

    fn deactivate_all_instances(&self, weak_kernel: &Weak<Kernel>) {
        let (drivers, exit_tx) = {
            let mut inner = self.inner.lock();
            for entry in inner.instances.values() {
                entry.active.write(&inner).store(false, Ordering::Release);
            }
            inner.instances.clear();
            let drivers = std::mem::take(&mut inner.drivers);
            let exit_tx = inner.exit_tx.take();
            (drivers, exit_tx)
        };
        drop(exit_tx);
        for driver in drivers {
            driver.cleanup_stale_bindings(weak_kernel);
        }
    }

    async fn watch_service_dir(
        self: &Arc<Self>,
        weak_kernel: &Weak<Kernel>,
        service_dir: fio::DirectoryProxy,
    ) -> Result<(), WatchDirError> {
        let result = {
            let watch_fut = std::pin::pin!(async {
                let watcher = Watcher::new(&service_dir)
                    .await
                    .with_context(|| format!("failed to watch {} service", S::SERVICE_NAME))
                    .map_err(WatchDirError::Unavailable)?;
                let sync_dir = Arc::new(fio::DirectorySynchronousProxy::new(
                    service_dir
                        .into_channel()
                        .map_err(|_| {
                            WatchDirError::Failed(anyhow::anyhow!(
                                "service directory proxy still in use"
                            ))
                        })?
                        .into_zx_channel(),
                ));
                let watch_result = watcher
                    .map(|msg| match msg {
                        // Check `weak_kernel.strong_count()` before stream errors and `DELETED` so
                        // `Kernel` drop exits cleanly even if the directory closes concurrently.
                        _ if weak_kernel.strong_count() == 0 => Err(WatchLoopError::Stop),
                        Err(e) => Err(WatchLoopError::Stream(e)),
                        Ok(WatchMessage { event: WatchEvent::DELETED, .. }) => {
                            Err(WatchLoopError::Stop)
                        }
                        Ok(msg) => Ok(msg),
                    })
                    .try_for_each_concurrent(/* limit = */ None, |msg| {
                        let dispatch = msg.filename.to_str().filter(|&name| name != ".").and_then(
                            |filename| match msg.event {
                                WatchEvent::ADD_FILE | WatchEvent::EXISTING => {
                                    let instance_name = filename.to_owned();
                                    let proxy = Arc::new(S::Proxy::from_member_opener(Box::new(
                                        SyncServiceInstanceOpener {
                                            service_dir: sync_dir.clone(),
                                            instance_name: instance_name.clone(),
                                        },
                                    )));
                                    let (entry, drivers, replaced) =
                                        self.record_instance(instance_name, proxy);
                                    if replaced {
                                        // Tear down bindings for the replaced entry immediately so
                                        // a slow or failing `prepare` on the replacement cannot
                                        // leave the old binding alive.
                                        for driver in &drivers {
                                            driver.cleanup_stale_bindings(weak_kernel);
                                        }
                                    }
                                    Some((entry, drivers))
                                }
                                WatchEvent::REMOVE_FILE => {
                                    // Run stale-binding teardown synchronously here rather than
                                    // deferring it into `FuturesUnordered`, so a subsequent stream
                                    // error or shutdown cannot drop an unpolled cleanup future.
                                    for driver in self.remove_instance(filename) {
                                        driver.cleanup_stale_bindings(weak_kernel);
                                    }
                                    None
                                }
                                _ => None,
                            },
                        );
                        async move {
                            if let Some((entry, drivers)) = dispatch {
                                let futures = drivers.into_iter().map(|driver| {
                                    let entry = entry.clone();
                                    driver.handle_instance(weak_kernel, entry)
                                });
                                join_all(futures).await;
                            }
                            Ok(())
                        }
                    })
                    .await;
                match watch_result {
                    Ok(()) | Err(WatchLoopError::Stop) => Ok(()),
                    Err(WatchLoopError::Stream(e)) => Err(WatchDirError::Failed(
                        anyhow::Error::from(e)
                            .context(format!("error watching {} service", S::SERVICE_NAME)),
                    )),
                }
            });

            match select(self.guard_shutdown.clone(), watch_fut).await {
                Either::Left((_, _)) => Ok(()),
                Either::Right((res, _)) => res,
            }
        };
        self.deactivate_all_instances(weak_kernel);
        result
    }
}

#[derive(Debug)]
enum WatchDirError {
    /// Initial `Watcher::new` failed (e.g. an optional `/svc/<Service>` is not routed).
    Unavailable(anyhow::Error),
    /// Watch stream failed after watching started.
    Failed(anyhow::Error),
}

enum WatchLoopError {
    Stop,
    Stream(WatcherStreamError),
}

/// Per-[`Kernel`] fan-out manager watching `/svc/<S::SERVICE_NAME>` for Fuchsia FIDL service
/// instances on behalf of registered Starnix modules.
///
/// See the [module documentation](self) for lifecycle patterns, Driver Framework assumptions, and
/// callback contracts.
#[derive(Debug)]
pub struct ServiceWatcher<S: ServiceMarker>(PhantomData<S>);

impl<S: ServiceMarker<Proxy: Send + Sync + 'static>> ServiceWatcher<S> {
    /// Registers a subscriber whose synchronous `bind` callback is invoked for each discovered
    /// instance of service `S`.
    ///
    /// Equivalent to [`Self::register_with_prepare`] with a no-op `prepare` that forwards
    /// `Arc<S::Proxy>` directly to `bind`. Already-live instances are replayed asynchronously on
    /// the kernel's main async executor.
    ///
    /// `bind` runs synchronously on the kernel's main async executor with `system_task` under
    /// `ServiceWatcherDriverStateLock` after tearing down any stale bindings for this registration;
    /// it must not block. Returning `Err` logs the error and automatically rolls back any hooks or
    /// scoped devices already attached to `scope`.
    pub fn register<Bind>(kernel: &Kernel, marker: S, bind: Bind)
    where
        Bind: FnMut(
                &CurrentTask,
                Arc<S::Proxy>,
                &mut ServiceBindingScope,
            ) -> Result<(), anyhow::Error>
            + Send
            + 'static,
    {
        Self::register_with_prepare(kernel, marker, async |proxy| Some(proxy), bind);
    }

    /// Registers a subscriber that asynchronously prepares each discovered instance of service `S`
    /// before invoking `bind`.
    ///
    /// `prepare` runs concurrently across instances without holding locks so slow or hung
    /// providers do not stall discovery of healthy ones. `prepare` must apply finite timeouts to
    /// any FIDL calls; returning `None` skips `bind` for that instance.
    ///
    /// When `prepare` returns `Some(prepared)` and the instance is still active, `bind` runs
    /// synchronously on the kernel's main async executor with `system_task` under
    /// `ServiceWatcherDriverStateLock` after tearing down any stale bindings for this registration;
    /// it must not block. Returning `Err` logs the error and automatically rolls back `scope`.
    /// Already-live instances are replayed asynchronously.
    pub fn register_with_prepare<P, Prepare, PrepareFut, Bind>(
        kernel: &Kernel,
        _marker: S,
        prepare: Prepare,
        bind: Bind,
    ) where
        P: Send + 'static,
        Prepare: Fn(Arc<S::Proxy>) -> PrepareFut + Send + Sync + 'static,
        PrepareFut: Future<Output = Option<P>> + Send + 'static,
        Bind: FnMut(&CurrentTask, P, &mut ServiceBindingScope) -> Result<(), anyhow::Error>
            + Send
            + 'static,
    {
        let state = Self::ensure_watcher_started(kernel);
        let driver: Arc<dyn ServiceDriver<S>> = DriverEntry::new(prepare, bind);
        let existing_instances: Vec<_> = {
            let mut inner = state.inner.lock();
            if inner.exit_tx.is_none() {
                return;
            }
            let instances = inner.instances.values().cloned().collect();
            inner.drivers.push(driver.clone());
            instances
        };
        if !existing_instances.is_empty() {
            let weak_kernel = kernel.weak_self.clone();
            let guard_shutdown = state.guard_shutdown.clone();
            let exit_shutdown = state.exit_shutdown.clone();
            kernel.kthreads.spawn_future(
                move || async move {
                    let replay_fut =
                        std::pin::pin!(join_all(existing_instances.into_iter().map(|instance| {
                            driver.clone().handle_instance(&weak_kernel, instance)
                        })));
                    let shutdown = select(guard_shutdown, exit_shutdown);
                    let _ = select(shutdown, replay_fut).await;
                },
                "service_watcher_replay",
            );
        }
    }

    fn ensure_watcher_started(kernel: &Kernel) -> Arc<ServiceWatcherState<S>> {
        let state = kernel.expando.get::<ServiceWatcherGuard<S>>().state.clone();
        if !state.watch_started.swap(true, Ordering::AcqRel) {
            let weak_kernel = kernel.weak_self.clone();
            let state_for_task = state.clone();
            kernel.kthreads.spawn_future(
                move || async move {
                    // Open the service directory inside the future so its channel receiver is
                    // registered on the `kthreads` executor rather than the caller's thread-local
                    // executor.
                    match fclient::open_service::<S>() {
                        Ok(service_dir) => {
                            match state_for_task.watch_service_dir(&weak_kernel, service_dir).await
                            {
                                Ok(()) => {}
                                Err(WatchDirError::Unavailable(e)) => {
                                    log_info!("{}: service unavailable: {e:#}", S::SERVICE_NAME);
                                }
                                Err(WatchDirError::Failed(e)) => {
                                    log_warn!("{}: service watcher exited: {e:#}", S::SERVICE_NAME);
                                }
                            }
                        }
                        Err(e) => {
                            state_for_task.deactivate_all_instances(&weak_kernel);
                            log_info!("{}: service unavailable: {e:#}", S::SERVICE_NAME);
                        }
                    }
                },
                S::SERVICE_NAME,
            );
        }
        state
    }

    fn watch_dir_with_scope_for_testing(
        kernel: &Kernel,
        service_dir: Arc<Simple>,
        exec_scope: vfs::ExecutionScope,
    ) -> oneshot::Receiver<Result<(), WatchDirError>> {
        let state = kernel.expando.get::<ServiceWatcherGuard<S>>().state.clone();
        assert!(
            !state.watch_started.swap(true, Ordering::AcqRel),
            "ServiceWatcher::watch_dir_for_testing must be called before registering drivers for {}",
            S::SERVICE_NAME
        );
        let (exited_tx, exited_rx) = oneshot::channel();
        let weak_kernel = kernel.weak_self.clone();
        kernel.kthreads.spawn_future(
            move || async move {
                // Serve the test directory inside the future so its `ExecutionScope` and proxy
                // receiver bind to the `kthreads` executor rather than the caller's thread-local
                // executor.
                let proxy = vfs::directory::serve_read_only(service_dir, exec_scope);
                let res = state.watch_service_dir(&weak_kernel, proxy).await;
                // Drop `state` before signaling exit so tests asserting `strong_count() == 0` on
                // guard drop do not race with task cleanup.
                drop(state);
                if let Err(WatchDirError::Failed(ref e)) = res {
                    log_warn!("{}: test service watcher failed: {e:#}", S::SERVICE_NAME);
                }
                let _ = exited_tx.send(res);
            },
            "service_watcher_test_dir",
        );
        exited_rx
    }

    /// Serves `service_dir` and connects it to the per-[`Kernel`] [`ServiceWatcher`] for `S` on
    /// the kernel's main async executor while suppressing the default `/svc/<S::SERVICE_NAME>`
    /// lookup.
    ///
    /// # Panics
    ///
    /// Panics if called more than once or after any [`Self::register`] or
    /// [`Self::register_with_prepare`] call for `S` on `kernel`.
    pub fn watch_dir_for_testing(kernel: &Kernel, _marker: S, service_dir: Arc<Simple>) {
        let _ =
            Self::watch_dir_with_scope_for_testing(kernel, service_dir, vfs::ExecutionScope::new());
    }
}

struct SyncServiceInstanceOpener {
    service_dir: Arc<fio::DirectorySynchronousProxy>,
    instance_name: String,
}

impl MemberOpener for SyncServiceInstanceOpener {
    fn open_member(&self, member: &str, server_end: zx::Channel) -> Result<(), fidl::Error> {
        let path = format!("{}/{}", self.instance_name, member);
        self.service_dir.open(
            &path,
            fio::Flags::PROTOCOL_SERVICE,
            &fio::Options::default(),
            server_end,
        )
    }

    fn instance_name(&self) -> &str {
        &self.instance_name
    }
}
