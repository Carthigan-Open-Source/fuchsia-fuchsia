// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared per-[`Kernel`] discovery and lifecycle binding between Fuchsia FIDL services
//! (`/svc/<ServiceName>`) and Starnix modules.
//!
//! # Intended Mode of Operation
//!
//! Starnix modules expose hardware backed by Fuchsia Driver Framework drivers to Linux userspace
//! via [`DeviceRegistry`](starnix_core::device::DeviceRegistry). Because Fuchsia driver startup and
//! teardown are asynchronous relative to Starnix container boot, modules use [`ServiceWatcher`] to
//! watch a FIDL service directory once per `(Kernel, ServiceMarker)` and fan out discovered
//! instances to registered subscribers.
//!
//! Modules typically follow one of two lifecycle patterns:
//!
//! 1. **Dynamic Linux devices:** The module registers Linux devices with
//!    [`DeviceRegistry`](starnix_core::device::DeviceRegistry) in its `bind` callback once a matching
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

#![recursion_limit = "256"]

use anyhow::Context as _;
use fidl::endpoints::{MemberOpener, Proxy, ServiceMarker, ServiceProxy as _, SynchronousProxy};
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use fuchsia_component::client as fclient;
use fuchsia_fs::directory::{WatchEvent, WatchMessage, Watcher, WatcherStreamError};
use futures::channel::oneshot;
use futures::future::{Either, Shared, join_all, select, select_all};
use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use starnix_core::device::kobject::Device;
use starnix_core::task::{CurrentTask, Kernel};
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
/// [`KernelThreads::system_task`](starnix_core::task::KernelThreads::system_task). If `bind` returns
/// `Ok(())` without registering any hooks or scoped devices, the scope (and any monitored
/// channels) is dropped immediately.
///
/// Reverse registration order ensures child [`Device`]s registered after their parent [`Device`]
/// are removed child-before-parent, as required by
/// [`DeviceRegistry::remove_device`](starnix_core::device::DeviceRegistry::remove_device).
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
    /// [`DeviceRegistry::remove_device`](starnix_core::device::DeviceRegistry::remove_device) when the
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

#[cfg(test)]
mod tests {
    use super::*;
    use fidl_fuchsia_examples as fexamples;
    use futures::channel::mpsc;
    use starnix_core::device::mem::DevNull;
    use starnix_core::device::{DeviceMode, simple_device_ops};
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_sync::Mutex;
    use starnix_uapi::{errno, error};
    use std::collections::HashSet;
    use vfs::directory::helper::DirectlyMutable as _;

    fn start_test_service_dir(kernel: &Kernel) -> Arc<Simple> {
        let dir = vfs::directory::immutable::simple();
        ServiceWatcher::watch_dir_for_testing(kernel, fexamples::EchoServiceMarker, dir.clone());
        dir
    }

    fn add_instance(
        dir: &Arc<Simple>,
        name: &str,
        on_open: impl Fn(zx::Channel) + Send + Sync + 'static,
    ) {
        let instance_dir = vfs::pseudo_directory! {
            "regular_echo" => vfs::service::endpoint(move |_scope, channel| {
                on_open(channel.into_zx_channel());
            }),
        };
        dir.add_entry_may_overwrite(name, instance_dir, /* overwrite = */ true)
            .expect("add service instance");
    }

    /// Adds a service instance whose `regular_echo` endpoint forwards each opened server channel to
    /// the returned receiver.
    fn add_instance_with_channels(
        dir: &Arc<Simple>,
        name: &str,
    ) -> mpsc::UnboundedReceiver<zx::Channel> {
        let (tx, rx) = mpsc::unbounded();
        add_instance(dir, name, move |ch| {
            let _ = tx.unbounded_send(ch);
        });
        rx
    }

    /// Opaque token whose drop notifies [`PrepareGate::wait_dropped`].
    ///
    /// Holds an unsent [`oneshot::Sender`]; dropping it cancels the paired receiver so tests can
    /// observe either cancellation of a paused `prepare` future or discard of the value it
    /// returned.
    struct DropToken {
        _signal: oneshot::Sender<()>,
    }

    /// Test-side synchronization handle for pausing a single `prepare` invocation and observing
    /// when either the paused future is cancelled or its returned [`DropToken`] is discarded.
    struct PrepareGate {
        entered_rx: Option<oneshot::Receiver<()>>,
        release_tx: Option<oneshot::Sender<()>>,
        dropped_rx: Option<oneshot::Receiver<()>>,
    }

    struct PrepareGateChannels {
        entered_tx: oneshot::Sender<()>,
        release_rx: oneshot::Receiver<()>,
        dropped_tx: oneshot::Sender<()>,
    }

    /// Callback-side counterpart to [`PrepareGate`], cloneable into `Fn` prepare closures.
    #[derive(Clone)]
    struct PrepareGateHandle(Arc<Mutex<Option<PrepareGateChannels>>>);

    impl PrepareGate {
        fn new() -> (Self, PrepareGateHandle) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            let (dropped_tx, dropped_rx) = oneshot::channel();
            (
                Self {
                    entered_rx: Some(entered_rx),
                    release_tx: Some(release_tx),
                    dropped_rx: Some(dropped_rx),
                },
                PrepareGateHandle(Arc::new(Mutex::new(Some(PrepareGateChannels {
                    entered_tx,
                    release_rx,
                    dropped_tx,
                })))),
            )
        }

        /// Waits until the gated `prepare` invocation enters [`PrepareGateHandle::pause`].
        async fn wait_entered(&mut self) {
            self.entered_rx
                .take()
                .expect("wait_entered called once")
                .await
                .expect("gated prepare entered");
        }

        /// Unblocks the paused `prepare` invocation so it can finish and return its [`DropToken`].
        fn release(&mut self) {
            let _ = self.release_tx.take().expect("release called once").send(());
        }

        /// Waits until the [`DropToken`] drops (either because the paused `prepare` future was
        /// cancelled or because [`ServiceWatcher`] discarded the returned value without binding).
        async fn wait_dropped(&mut self) {
            // `DropToken` never sends, so `Err(oneshot::Canceled)` confirms it was dropped.
            assert!(
                self.dropped_rx.take().expect("wait_dropped called once").await.is_err(),
                "DropToken should never send"
            );
        }
    }

    impl PrepareGateHandle {
        /// Signals [`PrepareGate::wait_entered`] and suspends until [`PrepareGate::release`] is
        /// called or the future is cancelled.
        ///
        /// Holds the [`DropToken`] across the `.await` so cancelling the paused future drops it
        /// immediately, and returning the token lets [`PrepareGate::wait_dropped`] observe when
        /// [`ServiceWatcher`] discards it.
        async fn pause(&self) -> DropToken {
            let PrepareGateChannels { entered_tx, release_rx, dropped_tx } =
                self.0.lock().take().expect("pause called once");
            let token = DropToken { _signal: dropped_tx };
            let _ = entered_tx.send(());
            let _ = release_rx.await;
            token
        }
    }

    /// Registers a `register_with_prepare` subscriber whose first `prepare` pauses on the returned
    /// [`PrepareGate`] and returns its [`DropToken`], recording in the returned flag whether
    /// `bind` was ever invoked.
    fn register_gated_prepare_driver(kernel: &Kernel) -> (PrepareGate, Arc<AtomicBool>) {
        let (gate, handle) = PrepareGate::new();
        let bound = Arc::new(AtomicBool::new(false));
        let bound_for_bind = bound.clone();
        ServiceWatcher::register_with_prepare(
            kernel,
            fexamples::EchoServiceMarker,
            move |_instance| {
                let handle = handle.clone();
                async move { Some(handle.pause().await) }
            },
            move |_current_task, _token, _scope| {
                bound_for_bind.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        (gate, bound)
    }

    #[::fuchsia::test]
    async fn watches_multiple_instances_concurrently() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            // Start with an empty directory and add both instances after registering so
            // `watch_service_dir`'s `try_for_each_concurrent` (rather than `service_watcher_replay`)
            // deterministically dispatches both entries concurrently.
            let dir = start_test_service_dir(kernel);

            let (second_tx, second_rx) = oneshot::channel();
            let second_tx = Arc::new(Mutex::new(Some(second_tx)));
            let second_rx = Arc::new(Mutex::new(Some(second_rx)));
            let (done_tx, done_rx) = oneshot::channel();
            let done_tx = Arc::new(Mutex::new(Some(done_tx)));
            let seen = Arc::new(Mutex::new(HashSet::new()));

            ServiceWatcher::register_with_prepare(
                kernel,
                fexamples::EchoServiceMarker,
                move |instance| {
                    let second_tx = second_tx.clone();
                    let second_rx = second_rx.clone();
                    async move {
                        let name = instance.instance_name().to_string();
                        if name == "first" {
                            // Wait for `"second"` to enter `prepare` before completing `"first"`,
                            // verifying that `prepare` runs concurrently across instances.
                            let rx = second_rx.lock().take().expect("second_rx taken once");
                            let _ = rx.await;
                        } else if name == "second" {
                            if let Some(tx) = second_tx.lock().take() {
                                let _ = tx.send(());
                            }
                        }
                        Some(name)
                    }
                },
                move |_current_task, name, _scope| {
                    let mut seen = seen.lock();
                    seen.insert(name);
                    if seen.len() == 2
                        && let Some(tx) = done_tx.lock().take()
                    {
                        let _ = tx.send(std::mem::take(&mut *seen));
                    }
                    Ok(())
                },
            );

            add_instance(&dir, "first", |_| {});
            add_instance(&dir, "second", |_| {});

            let seen = done_rx.await.expect("both instances discovered concurrently");
            assert_eq!(seen, HashSet::from(["first".to_string(), "second".to_string()]));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn fans_out_to_multiple_drivers_and_replays_to_late_subscribers() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);

            let (early_tx, mut early_rx) = mpsc::unbounded();
            ServiceWatcher::register(
                kernel,
                fexamples::EchoServiceMarker,
                move |_current_task, instance, _scope| {
                    let _ = early_tx.unbounded_send(instance.instance_name().to_string());
                    Ok(())
                },
            );

            add_instance(&dir, "first", |_| {});
            assert_eq!(early_rx.next().await.as_deref(), Some("first"));

            // Register a second subscriber after `"first"` has already been discovered.
            let (late_tx, mut late_rx) = mpsc::unbounded();
            ServiceWatcher::register(
                kernel,
                fexamples::EchoServiceMarker,
                move |_current_task, instance, _scope| {
                    let _ = late_tx.unbounded_send(instance.instance_name().to_string());
                    Ok(())
                },
            );
            assert_eq!(late_rx.next().await.as_deref(), Some("first"));

            // Subsequent instances fan out to both early and late subscribers.
            add_instance(&dir, "second", |_| {});
            assert_eq!(early_rx.next().await.as_deref(), Some("second"));
            assert_eq!(late_rx.next().await.as_deref(), Some("second"));
        })
        .await;
    }

    fn register_recording_driver(
        kernel: &Arc<Kernel>,
        device_name: &'static str,
        fail_instance: Option<&'static str>,
    ) -> (mpsc::UnboundedReceiver<String>, Arc<Mutex<Vec<starnix_uapi::device_id::DeviceId>>>) {
        let (event_tx, event_rx) = mpsc::unbounded();
        let devts = Arc::new(Mutex::new(Vec::new()));
        let devts_for_bind = devts.clone();
        ServiceWatcher::register(
            kernel,
            fexamples::EchoServiceMarker,
            move |current_task, instance, scope| {
                let name = instance.instance_name().to_string();
                let proxy = Arc::new(
                    instance.connect_to_regular_echo_sync().expect("connect_to_regular_echo_sync"),
                );
                scope.monitor_channel(proxy);

                for hook in ["hook1", "hook2"] {
                    let tx = event_tx.clone();
                    let label = format!("{hook}:{name}");
                    scope.on_disconnect(move |_| {
                        let _ = tx.unbounded_send(label);
                    });
                }

                let kernel = current_task.kernel();
                let misc_dev = scope.add_scoped_device(
                    kernel
                        .device_registry
                        .add_misc_device(kernel, device_name.into(), simple_device_ops::<DevNull>)
                        .expect("add_misc_device"),
                );
                devts_for_bind.lock().push(misc_dev.metadata().expect("metadata").devt);

                if fail_instance == Some(name.as_str()) {
                    return Err(errno!(EIO).into());
                }
                let _ = event_tx.unbounded_send(format!("bind:{name}"));
                Ok(())
            },
        );
        (event_rx, devts)
    }

    #[::fuchsia::test]
    async fn tears_down_scoped_devices_and_hooks_on_peer_close() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (mut event_rx, devts) =
                register_recording_driver(kernel, "watcher_misc", /* fail_instance = */ None);

            let mut first_srv_rx = add_instance_with_channels(&dir, "first");
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:first"));
            let first_server = first_srv_rx.next().await.expect("first server channel");

            let registry = &kernel.device_registry;
            let first_devt = devts.lock()[0];
            assert!(
                registry.objects.root.lookup("devices/virtual/misc/watcher_misc".into()).is_some()
            );
            assert!(registry.get_device(first_devt, DeviceMode::Char).is_ok());

            // Closing `"first"` runs teardown hooks in reverse registration order and frees the
            // misc device ID so a restarted instance can bind cleanly.
            drop(first_server);
            assert_eq!(event_rx.next().await.as_deref(), Some("hook2:first"));
            assert_eq!(event_rx.next().await.as_deref(), Some("hook1:first"));
            assert!(
                registry.objects.root.lookup("devices/virtual/misc/watcher_misc".into()).is_none()
            );
            assert_eq!(
                registry.get_device(first_devt, DeviceMode::Char).map(|_| ()),
                error!(ENODEV)
            );

            let mut second_srv_rx = add_instance_with_channels(&dir, "second");
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:second"));
            let second_server = second_srv_rx.next().await.expect("second server channel");
            assert_eq!(devts.lock()[1], first_devt);

            drop(second_server);
            assert_eq!(event_rx.next().await.as_deref(), Some("hook2:second"));
            assert_eq!(event_rx.next().await.as_deref(), Some("hook1:second"));
            assert!(
                registry.objects.root.lookup("devices/virtual/misc/watcher_misc".into()).is_none()
            );
            assert_eq!(
                registry.get_device(first_devt, DeviceMode::Char).map(|_| ()),
                error!(ENODEV)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn tears_down_binding_on_directory_remove_or_replace() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (event_tx, mut event_rx) = mpsc::unbounded();
            let mut generation = 0u32;

            ServiceWatcher::register(
                kernel,
                fexamples::EchoServiceMarker,
                move |current_task, _instance, scope| {
                    generation += 1;
                    let current_gen = generation;
                    let tx_disconnect = event_tx.clone();
                    scope.on_disconnect(move |_| {
                        let _ = tx_disconnect.unbounded_send(format!("disconnect:{current_gen}"));
                    });
                    let kernel = current_task.kernel();
                    scope.add_scoped_device(
                        kernel
                            .device_registry
                            .add_misc_device(
                                kernel,
                                "watcher_replace_misc".into(),
                                simple_device_ops::<DevNull>,
                            )
                            .expect("add_misc_device"),
                    );
                    let _ = event_tx.unbounded_send(format!("bind:{current_gen}"));
                    Ok(())
                },
            );

            add_instance(&dir, "first", |_| {});
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:1"));
            let root = &kernel.device_registry.objects.root;
            assert!(root.lookup("devices/virtual/misc/watcher_replace_misc".into()).is_some());

            // Replacing `"first"` in the watched directory tears down the existing binding (even
            // without a monitored channel) before binding the replacement.
            add_instance(&dir, "first", |_| {});
            assert_eq!(event_rx.next().await.as_deref(), Some("disconnect:1"));
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:2"));
            assert!(root.lookup("devices/virtual/misc/watcher_replace_misc".into()).is_some());

            // Removing `"first"` from the directory tears down the active binding.
            dir.remove_entry("first", /* must_be_directory = */ false)
                .expect("remove service instance");
            assert_eq!(event_rx.next().await.as_deref(), Some("disconnect:2"));
            assert!(root.lookup("devices/virtual/misc/watcher_replace_misc".into()).is_none());
        })
        .await;
    }

    /// Verifies that replacing an existing directory entry tears down its binding immediately while
    /// the replacement's `prepare` is still suspended, and does not re-bind if that `prepare`
    /// returns `None`.
    #[::fuchsia::test]
    async fn tears_down_replaced_binding_when_replacement_prepare_returns_none() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (event_tx, mut event_rx) = mpsc::unbounded();
            let seen_first = Arc::new(AtomicBool::new(false));
            let (mut replacement_gate, replacement_handle) = PrepareGate::new();

            ServiceWatcher::register_with_prepare(
                kernel,
                fexamples::EchoServiceMarker,
                move |instance| {
                    let seen_first = seen_first.clone();
                    let replacement_handle = replacement_handle.clone();
                    async move {
                        let name = instance.instance_name().to_string();
                        if name == "first" && seen_first.swap(true, Ordering::SeqCst) {
                            let _token = replacement_handle.pause().await;
                            None
                        } else {
                            Some(name)
                        }
                    }
                },
                move |current_task, name, scope| {
                    let tx_disconnect = event_tx.clone();
                    let disconnect_label = format!("disconnect:{name}");
                    scope.on_disconnect(move |_| {
                        let _ = tx_disconnect.unbounded_send(disconnect_label);
                    });
                    let kernel = current_task.kernel();
                    scope.add_scoped_device(kernel.device_registry.add_misc_device(
                        kernel,
                        "watcher_prepare_replace_misc".into(),
                        simple_device_ops::<DevNull>,
                    )?);
                    let _ = event_tx.unbounded_send(format!("bind:{name}"));
                    Ok(())
                },
            );

            add_instance(&dir, "first", |_| {});
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:first"));
            let root = &kernel.device_registry.objects.root;
            assert!(
                root.lookup("devices/virtual/misc/watcher_prepare_replace_misc".into()).is_some()
            );

            // Replacing `"first"` must tear down the original binding immediately even while the
            // replacement's `prepare` is still suspended.
            add_instance(&dir, "first", |_| {});
            assert_eq!(event_rx.next().await.as_deref(), Some("disconnect:first"));
            assert!(
                root.lookup("devices/virtual/misc/watcher_prepare_replace_misc".into()).is_none()
            );
            replacement_gate.wait_entered().await;
            replacement_gate.release();
            replacement_gate.wait_dropped().await;

            // A subsequent sentinel instance binds next, proving the replacement returning `None`
            // did not re-bind `"first"`.
            add_instance(&dir, "sentinel", |_| {});
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:sentinel"));
        })
        .await;
    }

    /// Verifies that if a service directory entry is removed while its `prepare` is in flight,
    /// completing `prepare` with `Some(...)` discards the result without invoking `bind`.
    #[::fuchsia::test]
    async fn pending_prepare_removed_before_completion_skips_bind() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (observer_tx, mut observer_rx) = mpsc::unbounded();
            ServiceWatcher::register(
                kernel,
                fexamples::EchoServiceMarker,
                move |_current_task, _instance, scope| {
                    let tx = observer_tx.clone();
                    scope.on_disconnect(move |_| {
                        let _ = tx.unbounded_send("disconnect");
                    });
                    let _ = observer_tx.unbounded_send("bind");
                    Ok(())
                },
            );
            let (mut gate, bound) = register_gated_prepare_driver(kernel);

            add_instance(&dir, "removed_mid_prepare", |_| {});
            assert_eq!(observer_rx.next().await, Some("bind"));
            gate.wait_entered().await;

            // Remove the directory entry and wait for `REMOVE_FILE` to be processed before
            // unblocking `prepare`, confirming the returned token is discarded without calling
            // `bind`.
            dir.remove_entry("removed_mid_prepare", /* must_be_directory = */ false)
                .expect("remove instance mid-prepare");
            assert_eq!(observer_rx.next().await, Some("disconnect"));
            gate.release();
            gate.wait_dropped().await;
            assert!(!bound.load(Ordering::SeqCst));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn rolls_back_scope_when_bind_returns_err() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (mut event_rx, devts) = register_recording_driver(
                kernel,
                "rollback_misc",
                /* fail_instance = */ Some("failing"),
            );

            let mut failing_srv_rx = add_instance_with_channels(&dir, "failing");
            assert_eq!(event_rx.next().await.as_deref(), Some("hook2:failing"));
            assert_eq!(event_rx.next().await.as_deref(), Some("hook1:failing"));
            let failing_server = failing_srv_rx.next().await.expect("failing server channel");
            fasync::OnSignals::new(&failing_server, zx::Signals::CHANNEL_PEER_CLOSED)
                .await
                .expect("monitored channel closed on rollback");

            let registry = &kernel.device_registry;
            assert!(
                registry.objects.root.lookup("devices/virtual/misc/rollback_misc".into()).is_none()
            );

            // Adding `"healthy"` while `"failing"` is still in `/svc` must bind cleanly and reuse
            // the freed misc minor number.
            let mut healthy_srv_rx = add_instance_with_channels(&dir, "healthy");
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:healthy"));
            let _healthy_server = healthy_srv_rx.next().await.expect("healthy server channel");
            let recorded_devts = devts.lock().clone();
            assert_eq!(recorded_devts[1], recorded_devts[0]);
            assert!(
                registry.objects.root.lookup("devices/virtual/misc/rollback_misc".into()).is_some()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn empty_scope_is_released_immediately() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (bound_tx, mut bound_rx) = mpsc::unbounded();

            ServiceWatcher::register(
                kernel,
                fexamples::EchoServiceMarker,
                move |_current_task, instance, scope| {
                    let proxy = Arc::new(
                        instance
                            .connect_to_regular_echo_sync()
                            .expect("connect_to_regular_echo_sync"),
                    );
                    scope.monitor_channel(proxy);
                    let _ = bound_tx.unbounded_send(());
                    // Register no disconnect hooks or scoped devices; `scope` must drop
                    // immediately and close the monitored channel.
                    Ok(())
                },
            );

            let mut srv_rx = add_instance_with_channels(&dir, "ignored");
            bound_rx.next().await.expect("bind ran");
            let server_ch = srv_rx.next().await.expect("server channel opened");
            fasync::OnSignals::new(&server_ch, zx::Signals::CHANNEL_PEER_CLOSED)
                .await
                .expect("empty scope should drop monitored channel immediately");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn monitored_channel_close_isolates_affected_driver() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);

            let register_monitored = |tag: &'static str| {
                let (tx, rx) = mpsc::unbounded();
                ServiceWatcher::register(
                    kernel,
                    fexamples::EchoServiceMarker,
                    move |_current_task, instance, scope| {
                        let proxy = Arc::new(instance.connect_to_regular_echo_sync()?);
                        scope.monitor_channel(proxy);
                        let disconnect_tx = tx.clone();
                        scope.on_disconnect(move |_| {
                            let _ = disconnect_tx.unbounded_send(format!("disconnect:{tag}"));
                        });
                        let _ = tx.unbounded_send(format!("bind:{tag}"));
                        Ok(())
                    },
                );
                rx
            };

            let mut a_rx = register_monitored("a");
            let mut srv_rx = add_instance_with_channels(&dir, "shared");
            assert_eq!(a_rx.next().await.as_deref(), Some("bind:a"));
            let srv_a = srv_rx.next().await.expect("driver A server channel");

            let mut b_rx = register_monitored("b");
            assert_eq!(b_rx.next().await.as_deref(), Some("bind:b"));
            let srv_b = srv_rx.next().await.expect("driver B server channel");

            // Closing driver A's channel tears down only driver A without affecting driver B or
            // deactivating the shared directory entry for late subscribers.
            drop(srv_a);
            assert_eq!(a_rx.next().await.as_deref(), Some("disconnect:a"));
            assert!(b_rx.try_recv().is_err());

            let (c_tx, mut c_rx) = mpsc::unbounded();
            ServiceWatcher::register(
                kernel,
                fexamples::EchoServiceMarker,
                move |_current_task, instance, scope| {
                    let name = instance.instance_name().to_string();
                    let tx = c_tx.clone();
                    let disconnect_label = format!("disconnect:c:{name}");
                    scope.on_disconnect(move |_| {
                        let _ = tx.unbounded_send(disconnect_label);
                    });
                    let _ = c_tx.unbounded_send(format!("bind:c:{name}"));
                    Ok(())
                },
            );
            assert_eq!(c_rx.next().await.as_deref(), Some("bind:c:shared"));
            assert!(b_rx.try_recv().is_err());

            // Removing the directory entry tears down both remaining drivers and drops driver B's
            // monitored channel when its monitor task is cancelled.
            dir.remove_entry("shared", /* must_be_directory = */ false)
                .expect("remove shared instance");
            assert_eq!(b_rx.next().await.as_deref(), Some("disconnect:b"));
            fasync::OnSignals::new(&srv_b, zx::Signals::CHANNEL_PEER_CLOSED)
                .await
                .expect("driver B monitored channel closed on REMOVE_FILE teardown");
            assert_eq!(c_rx.next().await.as_deref(), Some("disconnect:c:shared"));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn monitors_multiple_channels_on_one_scope() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = start_test_service_dir(kernel);
            let (event_tx, mut event_rx) = mpsc::unbounded();

            ServiceWatcher::register(
                kernel,
                fexamples::EchoServiceMarker,
                move |_current_task, instance, scope| {
                    let name = instance.instance_name().to_string();
                    let sync_proxy = Arc::new(instance.connect_to_regular_echo_sync()?);
                    let async_proxy = instance.connect_to_regular_echo()?;
                    scope.monitor_channel(sync_proxy);
                    scope.monitor_async_channel(async_proxy);
                    let tx = event_tx.clone();
                    let disconnect_label = format!("disconnect:{name}");
                    scope.on_disconnect(move |_| {
                        let _ = tx.unbounded_send(disconnect_label);
                    });
                    let _ = event_tx.unbounded_send(format!("bind:{name}"));
                    Ok(())
                },
            );

            // Closing the first monitored channel tears down the binding and drops the second.
            let mut first_srv_rx = add_instance_with_channels(&dir, "first");
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:first"));
            let first_ch1 = first_srv_rx.next().await.expect("first sync channel");
            let first_ch2 = first_srv_rx.next().await.expect("first async channel");
            drop(first_ch1);
            assert_eq!(event_rx.next().await.as_deref(), Some("disconnect:first"));
            fasync::OnSignals::new(&first_ch2, zx::Signals::CHANNEL_PEER_CLOSED)
                .await
                .expect("second monitored channel closed on teardown");

            // Closing the second monitored channel likewise tears down the binding and drops the
            // first.
            let mut second_srv_rx = add_instance_with_channels(&dir, "second");
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:second"));
            let second_ch1 = second_srv_rx.next().await.expect("second sync channel");
            let second_ch2 = second_srv_rx.next().await.expect("second async channel");
            drop(second_ch2);
            assert_eq!(event_rx.next().await.as_deref(), Some("disconnect:second"));
            fasync::OnSignals::new(&second_ch1, zx::Signals::CHANNEL_PEER_CLOSED)
                .await
                .expect("first monitored channel closed on teardown");
        })
        .await;
    }

    /// Verifies that watcher exit (when the service directory server shuts down) tears down
    /// channel-less bindings, clears tracked instances and drivers, cancels both in-flight
    /// watch-loop and late-subscriber replay `prepare` futures, and ignores subsequent
    /// registrations.
    #[::fuchsia::test]
    async fn watcher_exit_tears_down_channelless_bindings() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = vfs::directory::immutable::simple();
            let exec_scope = vfs::ExecutionScope::new();
            let state = kernel
                .expando
                .get::<ServiceWatcherGuard<fexamples::EchoServiceMarker>>()
                .state
                .clone();
            let watch_exited_rx =
                ServiceWatcher::<fexamples::EchoServiceMarker>::watch_dir_with_scope_for_testing(
                    kernel,
                    dir.clone(),
                    exec_scope.clone(),
                );

            let (event_tx, mut event_rx) = mpsc::unbounded();
            ServiceWatcher::register(
                kernel,
                fexamples::EchoServiceMarker,
                move |current_task, _instance, scope| {
                    let kernel = current_task.kernel();
                    scope.add_scoped_device(kernel.device_registry.add_misc_device(
                        kernel,
                        "watcher_exit_misc".into(),
                        simple_device_ops::<DevNull>,
                    )?);
                    let tx = event_tx.clone();
                    scope.on_disconnect(move |_| {
                        let _ = tx.unbounded_send("disconnect");
                    });
                    let _ = event_tx.unbounded_send("bind");
                    Ok(())
                },
            );
            // Register an early `prepare` subscriber so its watch-loop `prepare` future stays
            // paused across directory shutdown (without ever calling `release`).
            let (mut watch_gate, watch_bound) = register_gated_prepare_driver(kernel);

            add_instance(&dir, "first", |_| {});
            assert_eq!(event_rx.next().await, Some("bind"));
            watch_gate.wait_entered().await;
            let root = &kernel.device_registry.objects.root;
            assert!(root.lookup("devices/virtual/misc/watcher_exit_misc".into()).is_some());

            // Start a late-subscriber replay `prepare` that also remains paused across watcher
            // exit (without calling `release`).
            let (mut replay_gate, replay_bound) = register_gated_prepare_driver(kernel);
            replay_gate.wait_entered().await;

            // Shutting down the service directory server on `kthreads` exits the watcher, tears
            // down active channel-less bindings, cancels in-flight watch and replay `prepare`
            // futures, and clears tracked instances and drivers.
            kernel.kthreads.spawn_future(
                move || async move {
                    exec_scope.shutdown();
                },
                "service_watcher_exit_test_shutdown",
            );
            assert_eq!(event_rx.next().await, Some("disconnect"));
            assert!(matches!(watch_exited_rx.await, Ok(Err(WatchDirError::Failed(_)))));
            assert!(root.lookup("devices/virtual/misc/watcher_exit_misc".into()).is_none());
            assert!(state.inner.lock().instances.is_empty());
            assert!(state.inner.lock().drivers.is_empty());

            watch_gate.wait_dropped().await;
            assert!(!watch_bound.load(Ordering::SeqCst));
            replay_gate.wait_dropped().await;
            assert!(!replay_bound.load(Ordering::SeqCst));

            // Subsequent registrations after watcher exit are discarded without retaining drivers.
            ServiceWatcher::register(kernel, fexamples::EchoServiceMarker, |_, _, _| Ok(()));
            assert!(state.inner.lock().drivers.is_empty());
        })
        .await;
    }

    /// Verifies that dropping [`ServiceWatcherGuard`] (as when `Kernel` drops) while the service
    /// directory is idle immediately exits the watcher, tears down active bindings, cancels
    /// in-flight watch-loop and replay `prepare` futures, and releases [`ServiceWatcherState`].
    #[::fuchsia::test]
    async fn stops_watching_immediately_on_guard_drop_with_idle_dir() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = vfs::directory::immutable::simple();
            let state_weak = Arc::downgrade(
                &kernel.expando.get::<ServiceWatcherGuard<fexamples::EchoServiceMarker>>().state,
            );
            let watch_exited_rx =
                ServiceWatcher::<fexamples::EchoServiceMarker>::watch_dir_with_scope_for_testing(
                    kernel,
                    dir.clone(),
                    vfs::ExecutionScope::new(),
                );

            // Keep `"sync"` bound while the directory is idle so guard drop exercises active
            // binding teardown alongside watch-loop and replay `prepare` cancellation.
            let (event_tx, mut event_rx) = mpsc::unbounded();
            ServiceWatcher::register(
                kernel,
                fexamples::EchoServiceMarker,
                move |_current_task, _instance, scope| {
                    let tx = event_tx.clone();
                    scope.on_disconnect(move |_| {
                        let _ = tx.unbounded_send("disconnect");
                    });
                    let _ = event_tx.unbounded_send("bind");
                    Ok(())
                },
            );
            let (mut watch_gate, watch_bound) = register_gated_prepare_driver(kernel);

            add_instance(&dir, "sync", |_| {});
            assert_eq!(event_rx.next().await, Some("bind"));
            watch_gate.wait_entered().await;

            // Start a late-subscriber replay `prepare` and leave both gates paused (never calling
            // `release`) so `wait_dropped` only resolves if guard drop cancels both futures.
            let (mut replay_gate, replay_bound) = register_gated_prepare_driver(kernel);
            replay_gate.wait_entered().await;

            // Removing and dropping the expando guard must cancel the idle watcher and pending
            // `prepare` futures immediately without waiting for another directory event.
            drop(kernel.expando.remove::<ServiceWatcherGuard<fexamples::EchoServiceMarker>>());
            watch_exited_rx
                .await
                .expect("watcher exited promptly on guard drop")
                .expect("watcher should exit cleanly on guard drop");
            assert_eq!(event_rx.next().await, Some("disconnect"));
            watch_gate.wait_dropped().await;
            assert!(!watch_bound.load(Ordering::SeqCst));
            replay_gate.wait_dropped().await;
            assert!(!replay_bound.load(Ordering::SeqCst));
            assert_eq!(state_weak.strong_count(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn stops_watching_when_kernel_is_dropped() {
        let dir = vfs::directory::immutable::simple();
        add_instance(&dir, "first", |_| {});
        let service_dir = vfs::directory::serve_read_only(dir, vfs::ExecutionScope::new());
        let guard = ServiceWatcherGuard::<fexamples::EchoServiceMarker>::default();
        let called = Arc::new(AtomicBool::new(false));
        let called_for_prepare = called.clone();
        guard.state.inner.lock().drivers.push(DriverEntry::new(
            move |_| {
                called_for_prepare.store(true, Ordering::SeqCst);
                async { Some(()) }
            },
            |_, (), _| Ok(()),
        ));

        guard
            .state
            .watch_service_dir(&Weak::new(), service_dir)
            .await
            .expect("service watcher should exit cleanly when kernel is dropped");

        assert!(!called.load(Ordering::SeqCst));
    }

    #[::fuchsia::test]
    fn dropping_guard_under_expando_lock_does_not_panic() {
        let guard = ServiceWatcherGuard::<fexamples::EchoServiceMarker>::default();
        // Simulates losing a concurrent `Expando::get()` race, which drops the unused
        // `ServiceWatcherGuard` while `ExpandoLock` (a terminal lock) is held.
        let expando_lock: LockDepMutex<(), starnix_sync::ExpandoLock> = LockDepMutex::new(());
        let _lock_guard = expando_lock.lock();
        drop(guard);
    }
}
