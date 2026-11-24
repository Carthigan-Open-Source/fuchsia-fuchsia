// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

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
use fuchsia_fs::directory::{WatchEvent, WatchMessage, Watcher};
use futures::channel::oneshot;
use futures::future::{Either, Shared, join_all, select, select_all};
use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use starnix_logging::{log_info, log_warn};
use starnix_sync::{LockDepMutex, ServiceWatcherDriverStateLock, ServiceWatcherInnerLock};
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
#[cfg(test)]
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
    /// synchronously on the kernel's main async executor with `system_task` while holding
    /// `ServiceWatcherDriverStateLock`. `hook` must not block and must respect lock ordering.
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

    fn teardown(&mut self, current_task: &CurrentTask) {
        self.binding.teardown(current_task);
    }

    fn into_active_binding(
        mut self,
        instance_active: Arc<AtomicBool>,
    ) -> Option<(ActiveBinding, Option<(Vec<Arc<dyn MonitoredChannel>>, oneshot::Receiver<()>)>)>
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
        let active = ActiveBinding {
            instance_active,
            binding: std::mem::take(&mut self.binding),
            _cancel_monitor: cancel_tx,
        };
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

struct InstanceEntry<P> {
    name: String,
    proxy: Arc<P>,
    active: Arc<AtomicBool>,
}

impl<P> Clone for InstanceEntry<P> {
    fn clone(&self) -> Self {
        Self { name: self.name.clone(), proxy: self.proxy.clone(), active: self.active.clone() }
    }
}

struct ActiveBinding {
    instance_active: Arc<AtomicBool>,
    binding: ServiceBinding,
    _cancel_monitor: Option<oneshot::Sender<()>>,
}

impl ActiveBinding {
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

struct DriverState<Bind> {
    bind: Bind,
    active_bindings: Vec<ActiveBinding>,
}

trait ServiceDriver<S: ServiceMarker>: Send + Sync {
    fn handle_instance<'a>(
        self: Arc<Self>,
        weak_kernel: &'a Weak<Kernel>,
        instance: InstanceEntry<S::Proxy>,
    ) -> BoxFuture<'a, ()>;

    fn cleanup_stale_bindings(&self, weak_kernel: &Weak<Kernel>);
}

struct DriverEntry<S: ServiceMarker, P, Prepare, PrepareFut, Bind> {
    prepare: Prepare,
    /// Protects `bind` and `active_bindings`, serializing all `teardown` and `bind` calls for
    /// this driver so an old binding's teardown always completes before a replacement or
    /// restarted instance's `bind` closure runs.
    ///
    /// To prevent lock inversion with [`ServiceWatcherState::inner`], code holding `state` must
    /// never lock `ServiceWatcherState::inner`; instance liveness and channel closure are checked
    /// via lock-free atomics (`InstanceEntry::active`) and kernel handle signals.
    state: LockDepMutex<DriverState<Bind>, ServiceWatcherDriverStateLock>,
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
        Arc::new(Self {
            prepare,
            state: LockDepMutex::new(DriverState { bind, active_bindings: Vec::new() }),
            _marker: PhantomData,
        })
    }

    fn cleanup_stale_bindings_locked(state: &mut DriverState<Bind>, current_task: &CurrentTask) {
        let mut i = 0;
        while i < state.active_bindings.len() {
            if state.active_bindings[i].is_stale() {
                // Do not clear `binding.instance_active` here: a binding may be stale only
                // because this driver's monitored channel closed, which must not poison other
                // drivers sharing the same directory entry.
                let binding = state.active_bindings.swap_remove(i);
                binding.teardown(current_task);
            } else {
                i += 1;
            }
        }
    }

    fn cleanup_stale_bindings(&self, weak_kernel: &Weak<Kernel>) {
        let Some(kernel) = weak_kernel.upgrade() else {
            return;
        };
        let system_task = kernel.kthreads.system_task();
        let mut state = self.state.lock();
        Self::cleanup_stale_bindings_locked(&mut state, system_task);
    }

    async fn prepare_and_bind_instance(
        self: Arc<Self>,
        weak_kernel: &Weak<Kernel>,
        instance: InstanceEntry<S::Proxy>,
    ) {
        let Some(prepared) = (self.prepare)(instance.proxy.clone()).await else {
            return;
        };
        if let Some(kernel) = weak_kernel.upgrade()
            && instance.active.load(Ordering::Acquire)
        {
            self.bind_prepared(kernel.kthreads.system_task(), &instance, prepared);
        }
    }

    fn bind_prepared(
        self: &Arc<Self>,
        system_task: &CurrentTask,
        instance: &InstanceEntry<S::Proxy>,
        prepared: P,
    ) {
        let monitored = {
            let mut state = self.state.lock();

            // Synchronously tear down any bindings whose channels have already closed or whose
            // service directory entries have been removed or replaced so a restarted provider
            // instance never races against a pending `OnSignals` or `REMOVE_FILE` wakeup.
            Self::cleanup_stale_bindings_locked(&mut state, system_task);

            if !instance.active.load(Ordering::Acquire)
                || state
                    .active_bindings
                    .iter()
                    .any(|binding| Arc::ptr_eq(&binding.instance_active, &instance.active))
            {
                None
            } else {
                let mut scope = ServiceBindingScope::default();
                match (state.bind)(system_task, prepared, &mut scope) {
                    Ok(()) => {
                        if !instance.active.load(Ordering::Acquire) {
                            scope.teardown(system_task);
                            None
                        } else if let Some((active, monitored)) =
                            scope.into_active_binding(instance.active.clone())
                        {
                            state.active_bindings.push(active);
                            monitored
                        } else {
                            None
                        }
                    }
                    Err(e) => {
                        log_warn!(
                            "{}: failed to bind instance {}: {e:#}",
                            S::SERVICE_NAME,
                            instance.name
                        );
                        scope.teardown(system_task);
                        None
                    }
                }
            }
        };

        if let Some((monitored_channels, cancel_rx)) = monitored {
            let kernel = system_task.kernel();
            let weak_kernel = kernel.weak_self.clone();
            let weak_driver = Arc::downgrade(self);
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
                    if peer_closed && let Some(driver) = weak_driver.upgrade() {
                        driver.cleanup_stale_bindings(&weak_kernel);
                    }
                },
                "service_watcher_disconnect_monitor",
            );
        }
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
        instance: InstanceEntry<S::Proxy>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.prepare_and_bind_instance(weak_kernel, instance).await;
        })
    }

    fn cleanup_stale_bindings(&self, weak_kernel: &Weak<Kernel>) {
        DriverEntry::cleanup_stale_bindings(self, weak_kernel);
    }
}

struct ServiceWatcherInner<S: ServiceMarker> {
    instances: Vec<InstanceEntry<S::Proxy>>,
    drivers: Vec<Arc<dyn ServiceDriver<S>>>,
}

impl<S: ServiceMarker> Default for ServiceWatcherInner<S> {
    fn default() -> Self {
        Self { instances: Vec::new(), drivers: Vec::new() }
    }
}

struct ServiceWatcherState<S: ServiceMarker> {
    watch_started: AtomicBool,
    shutdown: Shared<oneshot::Receiver<()>>,
    inner: LockDepMutex<ServiceWatcherInner<S>, ServiceWatcherInnerLock>,
}

impl<S: ServiceMarker> ServiceWatcherState<S> {
    fn new(shutdown: Shared<oneshot::Receiver<()>>) -> Self {
        Self {
            watch_started: AtomicBool::new(false),
            shutdown,
            inner: LockDepMutex::new(ServiceWatcherInner::default()),
        }
    }
}

/// Owned by `Kernel::expando`; dropping it cancels the background directory watcher immediately
/// even while the watched service directory is idle.
struct ServiceWatcherGuard<S: ServiceMarker> {
    state: Arc<ServiceWatcherState<S>>,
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
    ) -> (InstanceEntry<S::Proxy>, Vec<Arc<dyn ServiceDriver<S>>>, bool) {
        let mut inner = self.inner.lock();
        let mut replaced = false;
        inner.instances.retain(|entry| {
            if entry.name == instance_name {
                entry.active.store(false, Ordering::Release);
                replaced = true;
                false
            } else {
                true
            }
        });
        let entry =
            InstanceEntry { name: instance_name, proxy, active: Arc::new(AtomicBool::new(true)) };
        inner.instances.push(entry.clone());
        let drivers = inner.drivers.clone();
        (entry, drivers, replaced)
    }

    fn remove_instance(&self, instance_name: &str) -> Vec<Arc<dyn ServiceDriver<S>>> {
        let mut inner = self.inner.lock();
        inner.instances.retain(|entry| {
            if entry.name == instance_name {
                entry.active.store(false, Ordering::Release);
                false
            } else {
                true
            }
        });
        inner.drivers.clone()
    }

    fn deactivate_all_instances(&self, weak_kernel: &Weak<Kernel>) {
        let drivers = {
            let mut inner = self.inner.lock();
            for entry in inner.instances.drain(..) {
                entry.active.store(false, Ordering::Release);
            }
            inner.drivers.clone()
        };
        for driver in drivers {
            driver.cleanup_stale_bindings(weak_kernel);
        }
    }

    async fn watch_service_dir(
        self: &Arc<Self>,
        weak_kernel: &Weak<Kernel>,
        service_dir: fio::DirectoryProxy,
    ) -> Result<(), anyhow::Error> {
        let mut shutdown = self.shutdown.clone();
        let watch_fut = std::pin::pin!(async {
            let watcher = Watcher::new(&service_dir)
                .await
                .with_context(|| format!("failed to watch {} service", S::SERVICE_NAME))?;
            let sync_dir = Arc::new(fio::DirectorySynchronousProxy::new(
                service_dir
                    .into_channel()
                    .map_err(|_| anyhow::anyhow!("service directory proxy still in use"))?
                    .into_zx_channel(),
            ));
            watcher
                .take_while(|msg| {
                    let keep_going = match msg {
                        Ok(WatchMessage { event: WatchEvent::DELETED, .. }) => {
                            self.deactivate_all_instances(weak_kernel);
                            false
                        }
                        _ => weak_kernel.strong_count() > 0,
                    };
                    std::future::ready(keep_going)
                })
                .try_for_each_concurrent(/* limit = */ None, |msg| {
                    let dispatch =
                        msg.filename.to_str().filter(|&name| name != ".").and_then(|filename| {
                            match msg.event {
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
                            }
                        });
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
                .await
                .with_context(|| format!("error watching {} service", S::SERVICE_NAME))
        });

        let result = match select(&mut shutdown, watch_fut).await {
            Either::Left((_, _)) => Ok(()),
            Either::Right((res, _)) => res,
        };
        self.deactivate_all_instances(weak_kernel);
        result
    }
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
        let existing_instances = {
            let mut inner = state.inner.lock();
            let instances = inner.instances.clone();
            inner.drivers.push(driver.clone());
            instances
        };
        if !existing_instances.is_empty() {
            let weak_kernel = kernel.weak_self.clone();
            let shutdown = state.shutdown.clone();
            kernel.kthreads.spawn_future(
                move || async move {
                    let replay_fut =
                        std::pin::pin!(join_all(existing_instances.into_iter().map(|instance| {
                            driver.clone().handle_instance(&weak_kernel, instance)
                        }),));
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
                            if let Err(e) =
                                state_for_task.watch_service_dir(&weak_kernel, service_dir).await
                            {
                                log_warn!("{}: service watcher exited: {e:#}", S::SERVICE_NAME);
                            }
                        }
                        Err(e) => {
                            log_info!("{}: service unavailable: {e:#}", S::SERVICE_NAME);
                        }
                    }
                },
                S::SERVICE_NAME,
            );
        }
        state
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
fn watch_service_dir_with_scope_for_testing<S>(
    kernel: &Kernel,
    service_dir: Arc<Simple>,
    exec_scope: vfs::ExecutionScope,
) -> oneshot::Receiver<Result<(), anyhow::Error>>
where
    S: ServiceMarker<Proxy: Send + Sync + 'static>,
{
    let state = kernel.expando.get::<ServiceWatcherGuard<S>>().state.clone();
    assert!(
        !state.watch_started.swap(true, Ordering::AcqRel),
        "watch_service_dir_for_testing must be called before registering drivers for {}",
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
            if let Err(ref e) = res {
                log_warn!("{}: test service watcher failed: {e:#}", S::SERVICE_NAME);
            }
            let _ = exited_tx.send(res);
        },
        "service_watcher_test_dir",
    );
    exited_rx
}

/// Serves `service_dir` and connects it to the per-[`Kernel`] [`ServiceWatcher`] for `S` on the
/// kernel's main async executor while suppressing the default `/svc/<S::SERVICE_NAME>` lookup.
///
/// Must be called before any [`ServiceWatcher::register`] or
/// [`ServiceWatcher::register_with_prepare`] call for `S` on `kernel`.
#[cfg(test)]
pub(crate) fn watch_service_dir_for_testing<S>(kernel: &Kernel, service_dir: Arc<Simple>)
where
    S: ServiceMarker<Proxy: Send + Sync + 'static>,
{
    let _ = watch_service_dir_with_scope_for_testing::<S>(
        kernel,
        service_dir,
        vfs::ExecutionScope::new(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::mem::DevNull;
    use crate::device::{DeviceMode, simple_device_ops};
    use crate::testing::spawn_kernel_and_run;
    use fidl_fuchsia_hardware_power_stats as fpowerstats;
    use futures::channel::mpsc;
    use starnix_sync::Mutex;
    use starnix_uapi::{errno, error};
    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;
    use vfs::directory::helper::DirectlyMutable as _;

    fn start_test_service_dir(kernel: &Kernel) -> Arc<Simple> {
        let dir = vfs::directory::immutable::simple();
        watch_service_dir_for_testing::<fpowerstats::ServiceMarker>(kernel, dir.clone());
        dir
    }

    fn add_instance(
        dir: &Arc<Simple>,
        name: &str,
        on_open: impl Fn(zx::Channel) + Send + Sync + 'static,
    ) {
        let instance_dir = vfs::pseudo_directory! {
            "device" => vfs::service::endpoint(move |_scope, channel| {
                on_open(channel.into_zx_channel());
            }),
        };
        dir.add_entry_may_overwrite(name, instance_dir, /* overwrite = */ true)
            .expect("add service instance");
    }

    /// Adds a service instance whose `device` endpoint forwards each opened server channel to the
    /// returned receiver.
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
            fpowerstats::ServiceMarker,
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
            // Populate `dir` before starting the watcher so startup `WatchEvent::EXISTING`
            // discovery is exercised concurrently across both entries.
            let dir = vfs::directory::immutable::simple();
            add_instance(&dir, "first", |_| {});
            add_instance(&dir, "second", |_| {});
            watch_service_dir_for_testing::<fpowerstats::ServiceMarker>(kernel, dir);

            let (second_tx, second_rx) = oneshot::channel();
            let second_tx = Arc::new(Mutex::new(Some(second_tx)));
            let second_rx = Arc::new(Mutex::new(Some(second_rx)));
            let (done_tx, done_rx) = oneshot::channel();
            let done_tx = Arc::new(Mutex::new(Some(done_tx)));
            let seen = Arc::new(Mutex::new(HashSet::new()));

            ServiceWatcher::register_with_prepare(
                kernel,
                fpowerstats::ServiceMarker,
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
                fpowerstats::ServiceMarker,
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
                fpowerstats::ServiceMarker,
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
            fpowerstats::ServiceMarker,
            move |current_task, instance, scope| {
                let name = instance.instance_name().to_string();
                let proxy = Arc::new(instance.connect_to_device_sync()?);
                scope.monitor_channel(proxy);

                for hook in ["hook1", "hook2"] {
                    let tx = event_tx.clone();
                    let label = format!("{hook}:{name}");
                    scope.on_disconnect(move |_| {
                        let _ = tx.unbounded_send(label);
                    });
                }

                let kernel = current_task.kernel();
                let misc_dev = scope.add_scoped_device(kernel.device_registry.add_misc_device(
                    kernel,
                    device_name.into(),
                    simple_device_ops::<DevNull>,
                )?);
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
                fpowerstats::ServiceMarker,
                move |current_task, _instance, scope| {
                    generation += 1;
                    let current_gen = generation;
                    let tx_disconnect = event_tx.clone();
                    scope.on_disconnect(move |_| {
                        let _ = tx_disconnect.unbounded_send(format!("disconnect:{current_gen}"));
                    });
                    let kernel = current_task.kernel();
                    scope.add_scoped_device(kernel.device_registry.add_misc_device(
                        kernel,
                        "watcher_replace_misc".into(),
                        simple_device_ops::<DevNull>,
                    )?);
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
            let prepare_calls = Arc::new(AtomicUsize::new(0));
            let (mut replacement_gate, replacement_handle) = PrepareGate::new();

            let prepare_calls_for_prepare = prepare_calls.clone();
            ServiceWatcher::register_with_prepare(
                kernel,
                fpowerstats::ServiceMarker,
                move |instance| {
                    let prepare_calls = prepare_calls_for_prepare.clone();
                    let replacement_handle = replacement_handle.clone();
                    async move {
                        let name = instance.instance_name().to_string();
                        let call = prepare_calls.fetch_add(1, Ordering::SeqCst);
                        if name == "first" && call > 0 {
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

            // A subsequent sentinel instance binds next, proving the replacement returning `None`
            // did not re-bind `"first"`.
            add_instance(&dir, "sentinel", |_| {});
            assert_eq!(event_rx.next().await.as_deref(), Some("bind:sentinel"));
            assert_eq!(prepare_calls.load(Ordering::SeqCst), 3);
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
            let (event_tx, mut event_rx) = mpsc::unbounded();
            let (mut gate, handle) = PrepareGate::new();

            ServiceWatcher::register_with_prepare(
                kernel,
                fpowerstats::ServiceMarker,
                move |instance| {
                    let handle = handle.clone();
                    async move {
                        let name = instance.instance_name().to_string();
                        if name == "removed_mid_prepare" {
                            Some((name, Some(handle.pause().await)))
                        } else {
                            Some((name, None))
                        }
                    }
                },
                move |_current_task, (name, _token), _scope| {
                    let _ = event_tx.unbounded_send(name);
                    Ok(())
                },
            );

            add_instance(&dir, "removed_mid_prepare", |_| {});
            gate.wait_entered().await;

            // Remove the directory entry before `prepare` resolves, then unblock `prepare` and
            // confirm the returned token is discarded without invoking `bind`.
            dir.remove_entry("removed_mid_prepare", /* must_be_directory = */ false)
                .expect("remove instance mid-prepare");
            gate.release();
            gate.wait_dropped().await;

            add_instance(&dir, "sentinel", |_| {});
            assert_eq!(event_rx.next().await.as_deref(), Some("sentinel"));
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
            let healthy_server = healthy_srv_rx.next().await.expect("healthy server channel");
            let recorded_devts = devts.lock().clone();
            assert_eq!(recorded_devts[1], recorded_devts[0]);
            assert!(
                registry.objects.root.lookup("devices/virtual/misc/rollback_misc".into()).is_some()
            );

            drop(healthy_server);
            assert_eq!(event_rx.next().await.as_deref(), Some("hook2:healthy"));
            assert_eq!(event_rx.next().await.as_deref(), Some("hook1:healthy"));
            assert!(
                registry.objects.root.lookup("devices/virtual/misc/rollback_misc".into()).is_none()
            );
            assert!(event_rx.try_recv().is_err());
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
                fpowerstats::ServiceMarker,
                move |_current_task, instance, scope| {
                    let proxy = Arc::new(instance.connect_to_device_sync()?);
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
                    fpowerstats::ServiceMarker,
                    move |_current_task, instance, scope| {
                        let proxy = Arc::new(instance.connect_to_device_sync()?);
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
                fpowerstats::ServiceMarker,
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
                fpowerstats::ServiceMarker,
                move |_current_task, instance, scope| {
                    let name = instance.instance_name().to_string();
                    let sync_proxy = Arc::new(instance.connect_to_device_sync()?);
                    let async_proxy = instance.connect_to_device()?;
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
    /// channel-less bindings, clears tracked instances, and causes any in-flight late-subscriber
    /// replay `prepare` that finishes afterward to discard its result without calling `bind`.
    #[::fuchsia::test]
    async fn watcher_exit_tears_down_channelless_bindings() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = vfs::directory::immutable::simple();
            let exec_scope = vfs::ExecutionScope::new();
            let state = kernel
                .expando
                .get::<ServiceWatcherGuard<fpowerstats::ServiceMarker>>()
                .state
                .clone();
            let watch_exited_rx = watch_service_dir_with_scope_for_testing::<
                fpowerstats::ServiceMarker,
            >(kernel, dir.clone(), exec_scope.clone());

            let (event_tx, mut event_rx) = mpsc::unbounded();
            ServiceWatcher::register(
                kernel,
                fpowerstats::ServiceMarker,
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

            add_instance(&dir, "first", |_| {});
            assert_eq!(event_rx.next().await, Some("bind"));
            let root = &kernel.device_registry.objects.root;
            assert!(root.lookup("devices/virtual/misc/watcher_exit_misc".into()).is_some());

            // Start a late-subscriber replay `prepare` that remains paused across watcher exit.
            let (mut replay_gate, replay_bound) = register_gated_prepare_driver(kernel);
            replay_gate.wait_entered().await;

            // Shutting down the service directory server on `kthreads` exits the watcher, tears
            // down active channel-less bindings, and clears tracked instances.
            kernel.kthreads.spawn_future(
                move || async move {
                    exec_scope.shutdown();
                },
                "service_watcher_exit_test_shutdown",
            );
            assert_eq!(event_rx.next().await, Some("disconnect"));
            let _ = watch_exited_rx.await.expect("watcher exited");
            assert!(root.lookup("devices/virtual/misc/watcher_exit_misc".into()).is_none());
            assert!(state.inner.lock().instances.is_empty());

            // Releasing the paused replay `prepare` after watcher exit must discard its result
            // without invoking `bind`.
            replay_gate.release();
            replay_gate.wait_dropped().await;
            assert!(!replay_bound.load(Ordering::SeqCst));
        })
        .await;
    }

    /// Verifies that dropping [`ServiceWatcherGuard`] (as when `Kernel` drops) while the service
    /// directory is idle immediately exits the watcher, tears down active bindings, cancels
    /// in-flight replay `prepare` futures, and releases [`ServiceWatcherState`].
    #[::fuchsia::test]
    async fn stops_watching_immediately_on_guard_drop_with_idle_dir() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = vfs::directory::immutable::simple();
            let state_weak = Arc::downgrade(
                &kernel.expando.get::<ServiceWatcherGuard<fpowerstats::ServiceMarker>>().state,
            );
            let watch_exited_rx = watch_service_dir_with_scope_for_testing::<
                fpowerstats::ServiceMarker,
            >(kernel, dir.clone(), vfs::ExecutionScope::new());

            // Keep `"sync"` bound while the directory is idle so guard drop exercises both active
            // binding teardown and in-flight replay cancellation.
            let (event_tx, mut event_rx) = mpsc::unbounded();
            ServiceWatcher::register(
                kernel,
                fpowerstats::ServiceMarker,
                move |_current_task, _instance, scope| {
                    let tx = event_tx.clone();
                    scope.on_disconnect(move |_| {
                        let _ = tx.unbounded_send("disconnect");
                    });
                    let _ = event_tx.unbounded_send("bind");
                    Ok(())
                },
            );
            add_instance(&dir, "sync", |_| {});
            assert_eq!(event_rx.next().await, Some("bind"));

            // Start a late-subscriber replay `prepare` and leave it paused (never calling
            // `release`) so `wait_dropped` only resolves if guard drop cancels the replay future.
            let (mut replay_gate, replay_bound) = register_gated_prepare_driver(kernel);
            replay_gate.wait_entered().await;

            // Removing and dropping the expando guard must cancel the idle watcher and pending
            // replay immediately without waiting for another directory event.
            drop(kernel.expando.remove::<ServiceWatcherGuard<fpowerstats::ServiceMarker>>());
            watch_exited_rx
                .await
                .expect("watcher exited promptly on guard drop")
                .expect("watcher should exit cleanly on guard drop");
            assert_eq!(event_rx.next().await, Some("disconnect"));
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
        let guard = ServiceWatcherGuard::<fpowerstats::ServiceMarker>::default();
        let called = Arc::new(AtomicBool::new(false));
        let called_for_bind = called.clone();
        guard.state.inner.lock().drivers.push(DriverEntry::new(
            async |_| Some(()),
            move |_, (), _| {
                called_for_bind.store(true, Ordering::SeqCst);
                Ok(())
            },
        ));

        guard
            .state
            .watch_service_dir(&Weak::new(), service_dir)
            .await
            .expect("service watcher should exit cleanly when kernel is dropped");

        assert!(!called.load(Ordering::SeqCst));
    }
}
