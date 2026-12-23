// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod health;
mod hooks;
mod power;

use crate::conversion::{convert_health_check_request, convert_start_args};
use crate::loader::LoaderService;
use crate::modules::ModulesAndSymbols;
use crate::utils::{
    DispatcherOpts, basename, get_file_vmo, get_program_string, get_program_strvec,
};
use fdf::{AutoReleaseDispatcher, OnDispatcher};
use fdf_component::Incoming;
use fidl::endpoints::{RequestStream, ServerEnd};
use fidl_fuchsia_driver_framework as fidl_fdf;
use fidl_fuchsia_driver_host as fdh;
use fidl_next::ClientDispatcher;
use fidl_next_fuchsia_driver_framework as fidl_next_fdf;
use fuchsia_sync::Mutex;
use futures::channel::{mpsc, oneshot};
use futures::future::FusedFuture;
use futures::{FutureExt, StreamExt, TryStreamExt};
use health::*;
use hooks::*;
use log::warn;
use namespace::Namespace;
use power::*;
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use zx::Status;

type DriverClient = fidl_next::Client<
    fidl_next_fuchsia_driver_framework::Driver,
    fdf_fidl::DriverChannel<fdf::AsyncDispatcher>,
>;

#[derive(Debug)]
struct DriverInner {
    #[allow(unused)]
    legacy_state: Option<LegacyDynamicallyLinkedState>,

    // The hooks to initialize and destroy the driver. Backed by the registration symbol.
    hooks: Hooks,

    // The initial dispatcher of the driver.
    // This is where the initialize hook is called for the driver.
    dispatcher: Option<AutoReleaseDispatcher>,

    // The always-on interface to |dispatcher|.
    always_on_dispatcher: Option<AutoReleaseDispatcher>,

    // This is set through the initialize hook and passed into destroy.
    token: Option<Token>,

    // This signals to the driver_host that the driver has been shutdown.
    shutdown_signaler: Option<oneshot::Sender<Weak<Driver>>>,

    // This is the token representing the node of this driver in the driver manager.
    node_token: Option<fidl::Event>,

    // The power element configuration and state for this driver.
    power_element: PowerElementState,

    // The lease token that we give to the driver's resume hook to hold the
    // power element in an active/fully powered state.
    active_lease: Option<zx::EventPair>,

    // Keeps the power lease active during the stop sequence so the device doesn't
    // lose power until stopping completes.
    stop_lease: Option<zx::EventPair>,

    // The current power state/transition state of the driver.
    power_state: DriverPowerState,

    // Whether the driver has been asked to stop. Once set, the driver isn't suspended anymore.
    stop_requested: bool,

    // A sender used to unblock the termination watcher when a pending resume
    // operation completes or is bypassed.
    resume_sender: Option<oneshot::Sender<()>>,

    // A sender used to signal an internal stop to the termination watcher
    // (e.g. if a power transition fails).
    internal_stop_tx: Option<oneshot::Sender<()>>,

    // Set once `signal_shutdown_fallbacks` fires after a power transition or lease failure so a
    // concurrent `Stop` winning selection over `internal_stop_rx` does not wait on a dead runner.
    internal_stop_signaled: bool,

    // Whether a `Driver.Suspend` or `Driver.Resume` call is in flight or draining for stop.
    power_hook_state: PowerHookState,

    // The handle to the task running the power element runner for this driver.
    power_element_runner_task: Option<fuchsia_async::Task<()>>,

    resume_requester: Option<fdf_env::ResumeRequesterRegistration>,
}

impl Drop for DriverInner {
    fn drop(&mut self) {
        self.destroy();
    }
}

impl DriverInner {
    fn new(
        hooks: Hooks,
        legacy_state: Option<LegacyDynamicallyLinkedState>,
        node_token: Option<fidl::Event>,
        power_element: PowerElementState,
    ) -> Self {
        Self {
            legacy_state,
            hooks,
            dispatcher: None,
            always_on_dispatcher: None,
            token: None,
            shutdown_signaler: None,
            node_token,
            power_element,
            active_lease: None,
            stop_lease: None,
            power_state: DriverPowerState::Resumed,
            stop_requested: false,
            resume_sender: None,
            internal_stop_tx: None,
            internal_stop_signaled: false,
            power_hook_state: PowerHookState::Idle,
            power_element_runner_task: None,
            resume_requester: None,
        }
    }

    fn destroy(&mut self) {
        if let Some(token) = self.token.take() {
            self.hooks.destroy(token);
        }
    }
}

#[derive(Debug)]
pub(crate) struct Driver {
    url: String,
    node_name: String,
    // This is the handle we use to represent the driver to the driver runtime.
    runtime_handle: Mutex<Option<fdf_env::Driver<Driver>>>,
    inner: Mutex<DriverInner>,
}

impl Driver {
    pub async fn load(
        env: &fdf_env::Environment,
        mut start_args: fidl_fdf::DriverStartArgs,
    ) -> Result<(Arc<Driver>, fidl_fdf::DriverStartArgs), Status> {
        // Parse out important
        let url = start_args.url.clone().ok_or(Status::INVALID_ARGS)?;
        let node_name = start_args.node_name.clone().unwrap_or_else(|| "unknown".to_string());
        let program = start_args.program.as_ref().ok_or(Status::INVALID_ARGS)?;
        let binary = get_program_string(program, "binary")?;
        let default_dispatcher_opts = DispatcherOpts::from(program);
        let scheduler_role = get_program_string(program, "default_dispatcher_scheduler_role")
            .unwrap_or("")
            .to_string();
        let allowed_scheduler_roles =
            get_program_strvec(program, "allowed_scheduler_roles")?.cloned();
        let memory_priority_role =
            get_program_string(program, "memory_priority_role").unwrap_or("");

        // Read binary from incoming namespace into vmo.
        let incoming = start_args.incoming.take().ok_or(Status::INVALID_ARGS)?;
        let incoming: Namespace = incoming.try_into().map_err(|_| Status::INVALID_ARGS)?;
        start_args.incoming = Some(incoming.clone().into());
        let incoming: Incoming = incoming.into();
        let vmo = get_file_vmo(&incoming, binary).await?;
        vmo.set_name(&zx::Name::new_lossy(basename(binary)))?;

        if binary != "driver/compat.so" {
            let symbols = driver_symbols::find_restricted_symbols(&vmo, &url)?;
            if !symbols.is_empty() {
                log::error!("Driver '{binary}' referenced restricted symbols: {symbols:?}");
                return Err(Status::NOT_SUPPORTED);
            }
        }
        let vmar = if !memory_priority_role.is_empty() {
            let flags = zx::VmarFlags::CAN_MAP_READ
                | zx::VmarFlags::CAN_MAP_WRITE
                | zx::VmarFlags::CAN_MAP_EXECUTE
                | zx::VmarFlags::CAN_MAP_SPECIFIC;
            // We choose 1GiB as the vmar size fairly arbitrarily. We aren't aware of any drivers
            // that would be larger than that.
            let vmar = fuchsia_runtime::vmar_root_self().allocate(0, 2_usize.pow(30), flags)?.0;
            if let Err(e) = fuchsia_scheduler::set_role_for_vmar(&vmar, memory_priority_role) {
                warn!("Failed to set vmar to priority role {memory_priority_role}: {e:?}");
            }
            Some(vmar)
        } else {
            None
        };

        let power_config = PowerConfiguration::from(program);

        let library = LoaderService::try_load(vmo, &vmar).await?;
        start_args.vmar = vmar;
        let hooks = Hooks::new_from_library(&library)?;
        let modules_and_symbols = ModulesAndSymbols::load(program, &incoming).await?;
        modules_and_symbols.copy_to_start_args(&mut start_args);
        let legacy_state = Some(LegacyDynamicallyLinkedState { library, modules_and_symbols });
        let dispatcher_name = basename(&url);
        let node_token = start_args.node_token.as_ref().map(|t| {
            t.duplicate_handle(fidl::Rights::SAME_RIGHTS)
                .expect("Failed to duplicate node token handle.")
        });

        // All or nothing, either we get all the power element-related handles or we get none.
        let (power_element, for_driver) =
            process_power_elements(start_args.power_element_args.take(), power_config, &incoming);
        start_args.power_element_args = for_driver;

        let driver = Arc::new(Driver {
            url: url.clone(),
            node_name,
            runtime_handle: Mutex::new(None),
            inner: Mutex::new(DriverInner::new(hooks, legacy_state, node_token, power_element)),
        });
        let driver_runtime_handle = env.new_driver(Arc::into_raw(driver.clone()));

        if !scheduler_role.is_empty() {
            driver_runtime_handle.add_allowed_scheduler_role(&scheduler_role);
        }
        if let Some(roles) = allowed_scheduler_roles {
            for role in roles {
                driver_runtime_handle.add_allowed_scheduler_role(&role);
            }
        }

        // The dispatcher must be shutdown before the dispatcher is destroyed.
        // Usually we will wait for the callback from |fdf_env::DriverShutdown| before destroying
        // the driver object (and hence the dispatcher).
        // In the case where we fail to start the driver, the driver object would be destructed
        // immediately, so here we hold an extra reference to the driver object to ensure the
        // dispatcher will not be destructed until shutdown completes.
        //
        // We do not destroy the dispatcher in the shutdown callback, to prevent crashes that
        // would happen if the driver attempts to access the dispatcher in its Stop hook.
        //
        // Currently we only support synchronized dispatchers for the default dispatcher.
        let driver_clone = driver.clone();
        let dispatcher = fdf::DispatcherBuilder::new()
            .name(&format!("{dispatcher_name}-default-{driver:p}"))
            .scheduler_role(&scheduler_role)
            .shutdown_observer(move |_| {
                let _ = driver_clone;
            });
        let dispatcher = match default_dispatcher_opts {
            DispatcherOpts::AllowSyncCalls => dispatcher.allow_thread_blocking(),
            DispatcherOpts::Default => dispatcher,
        };
        let dispatcher =
            AutoReleaseDispatcher::from(driver_runtime_handle.new_dispatcher(dispatcher)?);
        let always_on_dispatcher = dispatcher.always_on_dispatcher();
        driver.inner.lock().dispatcher = Some(dispatcher);
        driver.inner.lock().always_on_dispatcher = Some(always_on_dispatcher);
        *driver.runtime_handle.lock() = Some(driver_runtime_handle);

        Ok((driver, start_args))
    }

    pub async fn initialize(
        env: &fdf_env::Environment,
        mut start_args: fidl_fdf::DriverStartArgs,
        dynamic_linking_abi: u64,
    ) -> Result<(Arc<Driver>, fidl_fdf::DriverStartArgs), Status> {
        // Parse out important fields.
        let url = start_args.url.clone().ok_or(Status::INVALID_ARGS)?;
        let node_name = start_args.node_name.clone().unwrap_or_else(|| "unknown".to_string());
        let program = start_args.program.as_ref().ok_or(Status::INVALID_ARGS)?;
        let binary = get_program_string(program, "binary")?;
        let default_dispatcher_opts = DispatcherOpts::from(program);
        let scheduler_role =
            get_program_string(program, "default_dispatcher_scheduler_role").unwrap_or("");
        let allowed_scheduler_roles = get_program_strvec(program, "allowed_scheduler_roles")?;

        let power_config = PowerConfiguration::from(program);

        let incoming = start_args.incoming.take().ok_or(Status::INVALID_ARGS)?;
        let incoming: Namespace = incoming.try_into().map_err(|_| Status::INVALID_ARGS)?;
        start_args.incoming = Some(incoming.clone().into());
        let incoming: Incoming = incoming.into();

        let loaded_driver = LoadedDriver(dynamic_linking_abi);
        let hooks = loaded_driver.get_hooks(basename(binary))?;
        let mut symbols = loaded_driver.get_symbols(program)?;
        start_args.symbols.get_or_insert_default().append(&mut symbols);
        let dispatcher_name = basename(&url);
        let node_token = start_args.node_token.as_ref().map(|t| {
            t.duplicate_handle(fidl::Rights::SAME_RIGHTS)
                .expect("Failed to duplicate node token handle.")
        });

        // All or nothing, either we get all the power element-related handles or we get none.
        let (power_element, for_driver) =
            process_power_elements(start_args.power_element_args.take(), power_config, &incoming);
        start_args.power_element_args = for_driver;

        let driver = Arc::new(Driver {
            url: url.clone(),
            node_name,
            runtime_handle: Mutex::new(None),
            inner: Mutex::new(DriverInner::new(hooks, None, node_token, power_element)),
        });
        let driver_runtime_handle = env.new_driver(Arc::into_raw(driver.clone()));

        if !scheduler_role.is_empty() {
            driver_runtime_handle.add_allowed_scheduler_role(scheduler_role);
        }
        if let Some(roles) = allowed_scheduler_roles {
            for role in roles {
                driver_runtime_handle.add_allowed_scheduler_role(role.as_str());
            }
        }

        // The dispatcher must be shutdown before the dispatcher is destroyed.
        // Usually we will wait for the callback from |fdf_env::DriverShutdown| before destroying
        // the driver object (and hence the dispatcher).
        // In the case where we fail to start the driver, the driver object would be destructed
        // immediately, so here we hold an extra reference to the driver object to ensure the
        // dispatcher will not be destructed until shutdown completes.
        //
        // We do not destroy the dispatcher in the shutdown callback, to prevent crashes that
        // would happen if the driver attempts to access the dispatcher in its Stop hook.
        //
        // Currently we only support synchronized dispatchers for the default dispatcher.
        let driver_clone = driver.clone();
        let dispatcher = fdf::DispatcherBuilder::new()
            .name(&format!("{dispatcher_name}-default-{driver:p}"))
            .scheduler_role(scheduler_role)
            .shutdown_observer(move |_| {
                let _ = driver_clone;
            });
        let dispatcher = match default_dispatcher_opts {
            DispatcherOpts::AllowSyncCalls => dispatcher.allow_thread_blocking(),
            DispatcherOpts::Default => dispatcher,
        };
        let dispatcher =
            AutoReleaseDispatcher::from(driver_runtime_handle.new_dispatcher(dispatcher)?);
        let always_on_dispatcher = dispatcher.always_on_dispatcher();
        driver.inner.lock().dispatcher = Some(dispatcher);
        driver.inner.lock().always_on_dispatcher = Some(always_on_dispatcher);
        *driver.runtime_handle.lock() = Some(driver_runtime_handle);

        Ok((driver, start_args))
    }

    /// Must be called from the driver host main thread.
    pub async fn start(
        self: &Arc<Self>,
        start_args: fidl_fdf::DriverStartArgs,
        driver_request: ServerEnd<fdh::DriverMarker>,
        shutdown_signaler: oneshot::Sender<Weak<Driver>>,
        scope: &fuchsia_async::Scope,
    ) -> Result<(), Status> {
        self.inner.lock().shutdown_signaler = Some(shutdown_signaler);

        let weak_always_on = self
            .inner
            .lock()
            .always_on_dispatcher
            .as_ref()
            .expect("always on dispatcher not set")
            .as_async_dispatcher();
        let (client, server) = fdf_fidl::create_channel_with_dispatchers::<fidl_next_fdf::Driver, _>(
            weak_always_on.clone(),
            weak_always_on.clone(),
        );
        let client_dispatcher = ClientDispatcher::new(client);
        let client = client_dispatcher.client();
        // A futures mpsc channel holds `buffer + number of senders` messages, and there is a
        // single sender.
        let (alert_tx, alert_rx) = mpsc::channel(HEALTH_ALERT_QUEUE_CAPACITY - 1);

        let client_dispatcher_task = {
            let self_clone = self.clone();
            weak_always_on.compute(async move {
                {
                    let mut inner = self_clone.inner.lock();
                    let hooks = &inner.hooks;

                    inner.token =
                        Some(hooks.initialize(server.into_untyped().into_driver_handle()));
                };

                client_dispatcher.run(DriverEventHandler { alert_tx, dropped: 0 }).await.map(|_| ())
            })
        };

        let start_args_next = convert_start_args(start_args);
        let start_result = client.start(start_args_next).await;
        match start_result {
            Ok(Ok(())) => {}
            Ok(Err(status)) => {
                warn!("Driver failed to start: {status:?}");
                client.close();
                if let Err(e) = client_dispatcher_task.await {
                    log::error!("Client dispatcher failed: {e:?}");
                }
                self.shutdown(driver_request);
                return Err(status);
            }
            Err(e) => {
                warn!("Driver start FIDL error: {:?}", e);
                client.close();
                if let Err(e) = client_dispatcher_task.await {
                    log::error!("Client dispatcher failed: {e:?}");
                }
                self.shutdown(driver_request);
                return Err(Status::INTERNAL);
            }
        }

        let (internal_stop_tx, internal_stop_rx) = oneshot::channel::<()>();
        {
            self.inner.lock().internal_stop_tx = Some(internal_stop_tx);
        }

        start_power_element_runner(self, client.clone(), scope);

        let weak_self = Arc::downgrade(self);
        scope.spawn_local(async move {
            Driver::run_termination_watcher(
                weak_self,
                driver_request,
                client_dispatcher_task,
                internal_stop_rx,
                alert_rx,
                client,
            )
            .await;
        });

        Ok(())
    }

    async fn run_termination_watcher<F, O, E>(
        weak_self: Weak<Self>,
        driver_request: ServerEnd<fdh::DriverMarker>,
        client_dispatcher_task: F,
        internal_stop_rx: oneshot::Receiver<()>,
        mut alert_rx: mpsc::Receiver<fidl_fdf::HealthAlert>,
        client: DriverClient,
    ) where
        F: std::future::Future<Output = Result<O, E>> + Send + Unpin + 'static,
        O: std::fmt::Debug,
        E: std::fmt::Debug,
    {
        // Wait for driver manager to issue stop or the driver to have dropped its end of the
        // driver channel.
        let mut driver_request_stream = driver_request.into_stream();
        let mut client_dispatcher_done = client_dispatcher_task.fuse();
        let mut internal_stop_receiver = internal_stop_rx.fuse();

        let (resume_sender, resume_receiver) = oneshot::channel();
        // In-flight health checks are polled concurrently with the request stream and dropped
        // when the loop exits, so a hung check never blocks Stop. An empty `FuturesUnordered`
        // reports itself as terminated, which `select!` skips. The responders are kept out of
        // the futures so that every check still in flight when the loop exits can be answered
        // before the channel is closed (see below).
        let mut health_checks = futures::stream::FuturesUnordered::new();
        let mut health_check_responders: HashMap<u64, fdh::DriverHealthCheckResponder> =
            HashMap::new();
        let mut next_health_check_id: u64 = 0;

        let should_stop = loop {
            futures::select! {
                res = driver_request_stream.try_next().fuse() => {
                    match res {
                        Ok(Some(request)) => match request {
                            fdh::DriverRequest::Stop { control_handle: _ } => {
                                break Driver::handle_stop_request(weak_self.clone(), resume_sender);
                            }
                            fdh::DriverRequest::HealthCheck { request, responder } => {
                                let req_next = convert_health_check_request(request);
                                // A suspended driver's dispatchers are stopped by the runtime,
                                // so forwarding the check to the driver's `fdf::Health` server
                                // (via `client` below) would only time out and misreport a
                                // correctly suspended driver as wedged. `driver-host` is the
                                // sole enforcement point for the protocol invariant that
                                // `fdf::Health.HealthCheck` is never sent between `Suspend` and
                                // the completion of `Resume`; the C++ and Rust SDK servers rely
                                // on this and do not track suspend state themselves. The same
                                // gate is applied again when an in-flight check completes (see
                                // the `health_checks` arm below): a check that was forwarded
                                // while resumed but whose deadline ran out while the driver was
                                // suspending is answered INVALID_STATE rather than TIMEOUT.
                                let power_state =
                                    weak_self.upgrade().map(|driver| power::power_state(&driver));
                                if power_state != Some(DriverPowerState::Resumed) {
                                    log::warn!(
                                        "HealthCheck received while driver is not resumed \
                                         (state: {power_state:?}); answering INVALID_STATE"
                                    );
                                    let _ = responder
                                        .send(Err(fidl_fdf::HealthCheckError::InvalidState));
                                    continue;
                                }
                                let id = next_health_check_id;
                                next_health_check_id += 1;
                                health_check_responders.insert(id, responder);
                                let client_clone = client.clone();
                                health_checks.push(async move {
                                    (id, forward_health_check(client_clone, req_next).await)
                                });
                            }
                        },
                        Ok(None) => {
                            log::warn!("Driver request stream closed unexpectedly");
                            break false;
                        }
                        Err(e) => {
                            log::warn!("Error in driver request stream: {e:?}");
                            break false;
                        }
                    }
                }
                (id, res) = health_checks.select_next_some() => {
                    if let Some(responder) = health_check_responders.remove(&id) {
                        // Re-check the gate from the request arm: if the driver left the
                        // resumed state while this check was in flight, its result (typically
                        // a TIMEOUT from stopped dispatchers) says nothing about its health.
                        let resumed = weak_self.upgrade().is_some_and(|driver| {
                            power::power_state(&driver) == DriverPowerState::Resumed
                        });
                        let res = if resumed {
                            res
                        } else {
                            Err(fidl_fdf::HealthCheckError::InvalidState)
                        };
                        // Generated Rust FIDL table responders take
                        // `Result<&HealthCheckResponse, HealthCheckError>`.
                        let _ = responder.send(res.as_ref().map_err(|e| *e));
                    }
                }
                alert = alert_rx.select_next_some() => {
                    // A send error means the channel is closed, which the request-stream arm
                    // above already handles by exiting the loop.
                    let _ = driver_request_stream
                        .control_handle()
                        .send_on_health_alert(&alert);
                }
                res = &mut internal_stop_receiver => {
                    log::warn!("Power transition failed, stopping driver internally {:?}", res);
                    if let Some(driver) = weak_self.upgrade() {
                        driver.inner.lock().stop_requested = true;
                    }
                    // Unblock the resume_receiver.
                    resume_sender.send(()).ok();
                    break true;
                }
                res = &mut client_dispatcher_done => {
                    log::warn!("Client dispatcher finished unexpectedly: {:?}", res);
                    break false;
                }
            }
        };

        // Abandon the in-flight checks, then answer each of them with INVALID_STATE: the driver
        // is no longer running. Every HealthCheck must be answered before the channel is closed
        // below, because the C++ client bindings in driver_manager cannot represent a two-way
        // call that is cut short by a ZX_OK epitaph. This also releases the responders'
        // references before `driver_request_stream` is unwrapped.
        drop(health_checks);
        for (_, responder) in health_check_responders.drain() {
            let _ = responder.send(Err(fidl_fdf::HealthCheckError::InvalidState));
        }
        // Dropping the receiver makes stop-time `try_send` in the event handler fail as
        // disconnected (silently) rather than filling the queue and logging drops.
        drop(alert_rx);

        if should_stop {
            // Ignore the result as its possible we dropped the sender by not assigning it
            // if we did not need to wait for a resume (ie. the driver was already resumed).
            resume_receiver.await.ok();
            // Wait for any in-flight power hook, stop a stale runner, and ensure runtime
            // dispatchers are resumed before invoking `Driver.Stop`.
            if let Some(driver) = weak_self.upgrade() {
                stop_stale_power_runner(&driver).await;
                driver.resume_runtime_dispatchers();
            }
            if let Err(e) = client.stop().await {
                log::warn!("Failed to send stop request: {e:?}");
                client.close();
            }
            if let Err(e) = client_dispatcher_done.await {
                log::error!("Client dispatcher failed: {e:?}");
            }
        } else if !client_dispatcher_done.is_terminated() {
            client.close();
            if let Err(e) = client_dispatcher_done.await {
                log::error!("Client dispatcher failed: {e:?}");
            }
        }

        if let Some(driver) = weak_self.upgrade() {
            release_stop_lease(&driver);
        }

        let server_end = ServerEnd::new(
            Arc::into_inner(driver_request_stream.into_inner().0)
                .expect("outstanding references to channel, possibly unhandeled messages?")
                .into_channel()
                .into(),
        );

        if let Some(strong_self) = weak_self.upgrade() {
            strong_self.shutdown(server_end);
        } else {
            log::error!("Failed to upgrade weak pointer to driver");
        }
    }

    // Called by the driver manager when it wants to stop the driver.
    // Returns true if the Stop lifecycle hook should be called on the driver server.
    fn handle_stop_request(weak_self: Weak<Self>, resume_sender: oneshot::Sender<()>) -> bool {
        let Some(driver) = weak_self.upgrade() else {
            log::warn!("Driver no longer exists");
            return false;
        };
        prepare_stop(&driver, resume_sender);
        true
    }

    pub fn get_url(&self) -> &str {
        self.url.as_str()
    }

    pub fn duplicate_node_token(&self) -> Option<fidl::Event> {
        self.inner.lock().node_token.as_ref().map(|token| {
            token
                .duplicate_handle(fidl::Rights::SAME_RIGHTS)
                .expect("Failed to duplicate node token handle.")
        })
    }

    fn resume_runtime_dispatchers(&self) {
        if let Some(runtime_handle) = self.runtime_handle.lock().as_ref() {
            runtime_handle.driver_resume();
        }
    }

    /// Shutdown the driver. The process is asynchronous. All references to the driver should be
    /// dropped prior to invoking this method.
    /// This method will do nothing if invoked multiple times or if runtime_handle was never
    /// initialized.
    fn shutdown(&self, driver_request: ServerEnd<fdh::DriverMarker>) {
        stop_power_runner(self);

        let runtime_handle = self.runtime_handle.lock().take();
        let shutdown_signaler = self.inner.lock().shutdown_signaler.take();

        drop_power_element(self);

        if let Some(runtime_handle) = runtime_handle {
            runtime_handle.shutdown(move |runtime_handle| {
                // SAFETY: This is safe because we previously leaked the arc when creating the
                // driver. Recovering through the shutdown callback is the expected flow.
                let this = unsafe { Arc::from_raw(runtime_handle.0) };
                if let Some(shutdown_signaler) = shutdown_signaler {
                    // This can fail if start fails.
                    shutdown_signaler.send(Arc::downgrade(&this)).ok();
                }

                // Trigger destroy hook.
                // In theory this should be the last reference to the driver, however if shutdown
                // is invoked from the main driver_host thread, it's not guaranteed.
                this.inner.lock().destroy();

                let _ = driver_request.close_with_epitaph(Ok(()));
            });
        };
    }
}

impl PartialEq<fdf_env::UnownedDriver> for Driver {
    fn eq(&self, other: &fdf_env::UnownedDriver) -> bool {
        self.runtime_handle.lock().as_ref().map(|h| h == other).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fdf::DispatcherBuilder;
    use fidl_fuchsia_power_broker::{
        ElementRunnerMarker, ElementRunnerProxy, LeaseError, LeaseSchema, TopologyMarker,
        TopologyRequest, TopologyRequestStream,
    };
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, Ordering};

    unsafe extern "C" fn fake_initialize(
        _server_handle: fdf_sys::fdf_handle_t,
    ) -> *mut std::ffi::c_void {
        std::ptr::null_mut()
    }

    unsafe extern "C" fn fake_destroy(_token: *mut std::ffi::c_void) {}

    // The tests never initialize the driver, so these hooks are never called.
    static FAKE_REGISTRATION: fdf_sys::DriverRegistration = fdf_sys::DriverRegistration {
        version: fdf_sys::DRIVER_REGISTRATION_VERSION_MAX,
        v1: fdf_sys::DriverRegistration_driver_registration_v1 {
            initialize: Some(fake_initialize),
            destroy: Some(fake_destroy),
        },
    };

    /// The power broker that the power element of a test driver is connected to.
    pub struct FakePowerBroker {
        topology: TopologyRequestStream,
        pub runner: ElementRunnerProxy,
    }

    impl FakePowerBroker {
        /// Waits for the driver host to lease the driver's power element and grants the lease.
        pub async fn expect_lease(&mut self) -> LeaseSchema {
            match self.topology.try_next().await {
                Ok(Some(TopologyRequest::Lease { payload, responder })) => {
                    responder.send(Ok(())).expect("failed to respond to lease request");
                    payload
                }
                other => panic!("expected a lease request, got {other:?}"),
            }
        }

        /// Waits for the driver host to lease the driver's power element and rejects it with `err`.
        pub async fn expect_lease_err(&mut self, err: LeaseError) -> LeaseSchema {
            match self.topology.try_next().await {
                Ok(Some(TopologyRequest::Lease { payload, responder })) => {
                    responder.send(Err(err)).expect("failed to respond to lease request");
                    payload
                }
                other => panic!("expected a lease request, got {other:?}"),
            }
        }
    }

    /// Creates a driver with a runtime controlled power element and registers it with the driver
    /// runtime the way `Driver::load` does, without loading a driver library.
    pub fn create_test_driver(env: &fdf_env::Environment) -> (Arc<Driver>, FakePowerBroker) {
        let (runner_client, runner_server) =
            fidl::endpoints::create_endpoints::<ElementRunnerMarker>();
        let (topology, topology_stream) =
            fidl::endpoints::create_proxy_and_stream::<TopologyMarker>();
        let hooks = Hooks::new(std::ptr::addr_of!(FAKE_REGISTRATION).cast_mut()).unwrap();
        let driver = Arc::new(Driver {
            url: "fuchsia-boot:///#meta/test-driver.cm".to_string(),
            node_name: "test-node".to_string(),
            runtime_handle: Mutex::new(None),
            inner: Mutex::new(DriverInner {
                legacy_state: None,
                hooks,
                dispatcher: None,
                always_on_dispatcher: None,
                token: None,
                shutdown_signaler: None,
                node_token: None,
                power_element: PowerElementState::RuntimeControlled(PowerElementHandles {
                    control: None,
                    runner: Some(runner_server),
                    element_token: zx::Event::create(),
                    topology: Some(topology),
                }),
                active_lease: None,
                stop_lease: None,
                power_state: DriverPowerState::Resumed,
                stop_requested: false,
                resume_sender: None,
                internal_stop_tx: None,
                internal_stop_signaled: false,
                power_hook_state: PowerHookState::Idle,
                power_element_runner_task: None,
                resume_requester: None,
            }),
        });
        let runtime_handle = env.new_driver(Arc::into_raw(driver.clone()));
        // The wake vector callbacks in these tests block, so the dispatcher has to allow that.
        let dispatcher = runtime_handle
            .new_dispatcher(
                DispatcherBuilder::new().name("test-driver-default").allow_thread_blocking(),
            )
            .unwrap();
        let dispatcher = AutoReleaseDispatcher::from(dispatcher);
        {
            let mut inner = driver.inner.lock();
            inner.always_on_dispatcher = Some(dispatcher.always_on_dispatcher());
            inner.dispatcher = Some(dispatcher);
        }
        *driver.runtime_handle.lock() = Some(runtime_handle);
        let power_broker =
            FakePowerBroker { topology: topology_stream, runner: runner_client.into_proxy() };
        (driver, power_broker)
    }

    /// Creates a client for the driver's `fuchsia.driver.framework/Driver` protocol. Nothing serves
    /// the protocol because the tests never get to the point of calling into the driver.
    pub fn create_driver_client(driver: &Driver) -> DriverClient {
        create_unanswered_driver_client(driver).0
    }

    /// Like `create_driver_client`, but calls into the driver stay pending instead of failing for
    /// as long as the second return value is kept alive.
    pub fn create_unanswered_driver_client(driver: &Driver) -> (DriverClient, impl Sized + use<>) {
        let always_on =
            driver.inner.lock().always_on_dispatcher.as_ref().unwrap().as_async_dispatcher();
        let (client_end, server_end) = fdf_fidl::create_channel_with_dispatchers::<
            fidl_next_fdf::Driver,
            _,
        >(always_on.clone(), always_on);
        let client_dispatcher = ClientDispatcher::new(client_end);
        (client_dispatcher.client(), (client_dispatcher, server_end))
    }

    /// Shuts down a driver created by `create_test_driver` and waits until it is gone.
    pub async fn shutdown_test_driver(driver: Arc<Driver>, scope: fuchsia_async::Scope) {
        // The driver runtime doesn't shut down suspended dispatchers, so resume them first, like
        // the driver host does before it stops a driver.
        driver.runtime_handle.lock().as_ref().unwrap().driver_resume();
        let (shutdown_sender, shutdown_receiver) = oneshot::channel();
        driver.inner.lock().shutdown_signaler = Some(shutdown_sender);
        let (_driver_client, driver_server) =
            fidl::endpoints::create_endpoints::<fdh::DriverMarker>();
        driver.shutdown(driver_server);
        shutdown_receiver.await.expect("driver shutdown did not complete");
        // The tasks and channels of the driver are registered with the test's executor, so they
        // must be dropped on this thread before the executor goes away. The shutdown only aborted
        // the power element runner task, and the driver runtime threads release their references
        // to the driver asynchronously.
        scope.abort().await;
        while Arc::strong_count(&driver) > 1 {
            fuchsia_async::Timer::new(fuchsia_async::MonotonicDuration::from_millis(1)).await;
        }
    }

    /// The transport of the lifecycle server of the fake driver below.
    type FailingStartTransport = fdf_fidl::DriverChannel<fdf::AsyncDispatcher>;

    /// A `fuchsia.driver.framework/Driver` server that fails `Start`. Nothing else is ever
    /// called on it because the driver host doesn't talk to a driver that failed to start.
    struct FailingStartHandler;

    impl fidl_next_fdf::DriverServerHandler<FailingStartTransport> for FailingStartHandler {
        async fn start(
            &mut self,
            _request: fidl_next::Request<fidl_next_fdf::driver::Start, FailingStartTransport>,
            responder: fidl_next::Responder<fidl_next_fdf::driver::Start, FailingStartTransport>,
        ) {
            let _ = responder.respond_err(Status::INTERNAL).await;
        }

        async fn stop(&mut self) {
            unreachable!("stop is not sent to a driver that failed to start");
        }

        async fn suspend(
            &mut self,
            _responder: fidl_next::Responder<fidl_next_fdf::driver::Suspend, FailingStartTransport>,
        ) {
            unreachable!("suspend is not sent to a driver that failed to start");
        }

        async fn resume(
            &mut self,
            _request: fidl_next::Request<fidl_next_fdf::driver::Resume, FailingStartTransport>,
            _responder: fidl_next::Responder<fidl_next_fdf::driver::Resume, FailingStartTransport>,
        ) {
            unreachable!("resume is not sent to a driver that failed to start");
        }

        async fn health_check(
            &mut self,
            _request: fidl_next::Request<fidl_next_fdf::driver::HealthCheck, FailingStartTransport>,
            _responder: fidl_next::Responder<
                fidl_next_fdf::driver::HealthCheck,
                FailingStartTransport,
            >,
        ) {
            unreachable!("health check is not sent to a driver that failed to start");
        }
    }

    unsafe extern "C" fn failing_start_initialize(
        server_handle: fdf_sys::fdf_handle_t,
    ) -> *mut std::ffi::c_void {
        // SAFETY: Called on a driver runtime dispatcher with a valid driver channel handle.
        let root_dispatcher = unsafe {
            fdf::DriverDispatcherRef::from_raw(
                NonNull::new(fdf_sys::fdf_dispatcher_get_current_dispatcher())
                    .expect("Non-null current dispatcher"),
            )
        };
        // SAFETY: `server_handle` is a valid non-zero driver transport handle passed by the host.
        let server_channel = unsafe {
            fdf::Channel::<[fidl_next::Chunk]>::from_driver_handle(
                fdf::DriverHandle::new_unchecked(
                    std::num::NonZero::new(server_handle).expect("valid driver handle"),
                ),
            )
        };
        let always_on = root_dispatcher.always_on_dispatcher();
        let server_end: fidl_next::ServerEnd<fidl_next_fdf::Driver, FailingStartTransport> =
            fidl_next::ServerEnd::from_untyped(fdf_fidl::DriverChannel::new_with_dispatcher(
                fdf::AsyncDispatcher::new(&always_on),
                server_channel,
            ));
        // The server task owns the channel and keeps it open after the failed `Start` reply until
        // the driver host closes its end or shuts the driver down, matching C++ `DriverServer2`
        // where the server binding outlives a failed `Start` reply.
        always_on.spawn(async move {
            let _ = fidl_next::ServerDispatcher::new(server_end).run(FailingStartHandler).await;
        });
        std::ptr::null_mut()
    }

    unsafe extern "C" fn failing_start_destroy(_token: *mut std::ffi::c_void) {}

    static FAILING_START_REGISTRATION: fdf_sys::DriverRegistration = fdf_sys::DriverRegistration {
        version: fdf_sys::DRIVER_REGISTRATION_VERSION_MAX,
        v1: fdf_sys::DriverRegistration_driver_registration_v1 {
            initialize: Some(failing_start_initialize),
            destroy: Some(failing_start_destroy),
        },
    };

    #[fuchsia::test]
    async fn start_failure_closes_client_before_shutdown() {
        let env = fdf_env::Environment::start(0).unwrap();
        let scope = fuchsia_async::Scope::new();
        for _ in 0..20 {
            let (driver, _power_broker) = create_test_driver(&env);
            driver.inner.lock().hooks =
                Hooks::new(std::ptr::addr_of!(FAILING_START_REGISTRATION).cast_mut()).unwrap();
            let (shutdown_sender, shutdown_receiver) = oneshot::channel();
            let (_driver_client, driver_server) =
                fidl::endpoints::create_endpoints::<fdh::DriverMarker>();
            let status = driver
                .start(fidl_fdf::DriverStartArgs::default(), driver_server, shutdown_sender, &scope)
                .await
                .expect_err("expected Driver::start to fail");
            assert_eq!(status, Status::INTERNAL);
            shutdown_receiver.await.expect("driver shutdown did not complete");
            while Arc::strong_count(&driver) > 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicDuration::from_millis(1)).await;
            }
        }
        scope.abort().await;
    }

    // `Driver::shutdown` must release `Driver::inner` before calling
    // `ResumeRequesterRegistration::unregister`, because the runtime's unregister drain can wait
    // on an in-flight resume requester callback that acquires `Driver::inner`.
    #[fuchsia::test]
    async fn shutdown_unregisters_resume_requester_without_holding_inner_lock() {
        struct LockOrderProbe {
            driver: Weak<Driver>,
            unlocked_on_unregister: Arc<AtomicBool>,
        }

        impl Drop for LockOrderProbe {
            fn drop(&mut self) {
                if let Some(driver) = self.driver.upgrade()
                    && driver.inner.try_lock().is_some()
                {
                    self.unlocked_on_unregister.store(true, Ordering::SeqCst);
                }
            }
        }

        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, _power_broker) = create_test_driver(&env);
        let unlocked_on_unregister = Arc::new(AtomicBool::new(false));
        let probe = LockOrderProbe {
            driver: Arc::downgrade(&driver),
            unlocked_on_unregister: unlocked_on_unregister.clone(),
        };
        let resume_requester = fdf_env::ResumeRequester::new(move || {
            let _ = &probe;
            Ok(())
        });
        let registration = driver
            .runtime_handle
            .lock()
            .as_ref()
            .unwrap()
            .register_resume_requester(resume_requester);
        driver.inner.lock().resume_requester = Some(registration);

        shutdown_test_driver(driver, fuchsia_async::Scope::new()).await;
        assert!(
            unlocked_on_unregister.load(Ordering::SeqCst),
            "Driver::inner was still locked during ResumeRequesterRegistration::unregister"
        );
    }
}

#[cfg(test)]
mod health_check_tests {
    use super::*;
    use fdf::OnDispatcher;
    use fidl_next::{Request, Responder, ServerDispatcher, ServerEnd as NextServerEnd};
    use fidl_next_fuchsia_driver_framework::{DriverServerHandler, driver};
    use std::ffi::c_void;
    use std::num::NonZero;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    static SUSPEND_TEST_HEALTH_CHECK_CALLS: AtomicUsize = AtomicUsize::new(0);

    type Transport = fdf_fidl::DriverChannel<fdf::AsyncDispatcher>;

    struct MockDriverServer {
        count_calls: AtomicBool,
        fidl_server: fidl_next::Server<fidl_next_fdf::Driver, Transport>,
        hung_responders: Vec<Responder<driver::HealthCheck, Transport>>,
    }

    impl DriverServerHandler<Transport> for MockDriverServer {
        async fn start(
            &mut self,
            request: Request<driver::Start, Transport>,
            responder: Responder<driver::Start, Transport>,
        ) {
            let count_calls = request.payload().start_args.url.as_deref() == Some("suspend-test");
            self.count_calls.store(count_calls, Ordering::SeqCst);
            let _ = responder.respond(()).await;
        }

        async fn stop(&mut self) {
            self.fidl_server.close();
        }

        async fn suspend(&mut self, responder: Responder<driver::Suspend, Transport>) {
            let _ = responder.respond(()).await;
        }

        async fn resume(
            &mut self,
            _request: Request<driver::Resume, Transport>,
            responder: Responder<driver::Resume, Transport>,
        ) {
            let _ = responder.respond(()).await;
        }

        async fn health_check(
            &mut self,
            request: Request<driver::HealthCheck, Transport>,
            responder: Responder<driver::HealthCheck, Transport>,
        ) {
            if self.count_calls.load(Ordering::SeqCst) {
                SUSPEND_TEST_HEALTH_CHECK_CALLS.fetch_add(1, Ordering::SeqCst);
            }
            match request.payload().request {
                fidl_next_fdf::HealthCheckRequest::Ping => {
                    // Simulate a hung driver to exercise the Ping timeout in driver-host.
                    // Hold onto the responder without replying so `ServerDispatcher` can still
                    // process subsequent requests (such as `Stop`) and `Responder::drop` does not
                    // close the channel early.
                    self.hung_responders.push(responder);
                }
                fidl_next_fdf::HealthCheckRequest::Deep => {
                    let _ =
                        responder.respond_err(fidl_next_fdf::HealthCheckError::NotSupported).await;
                }
                _ => {
                    let _ = self
                        .fidl_server
                        .on_health_alert(fidl_next_fdf::HealthAlert::UpstreamNeighborFault(
                            fidl_next_fdf::HealthCheckResponse {
                                conditions: Some(vec![fidl_next_fdf::HealthCondition {
                                    status: Some(fidl_next_fdf::HealthStatus::Degraded),
                                    reason_code: Some("LINK_TIMEOUT".to_string()),
                                    message: Some("neighbor link timed out".to_string()),
                                    ..Default::default()
                                }]),
                                ..Default::default()
                            },
                        ))
                        .await;
                    let _ = responder
                        .respond(fidl_next_fdf::HealthCheckResponse {
                            conditions: Some(vec![fidl_next_fdf::HealthCondition {
                                status: Some(fidl_next_fdf::HealthStatus::Degraded),
                                reason_code: Some("HOST_FORWARD_OK".to_string()),
                                last_observed: Some(7),
                                ..Default::default()
                            }]),
                            ..Default::default()
                        })
                        .await;
                }
            }
        }
    }

    unsafe extern "C" fn mock_initialize(server_handle: fdf_sys::fdf_handle_t) -> *mut c_void {
        let root_dispatcher =
            NonNull::new(unsafe { fdf_sys::fdf_dispatcher_get_current_dispatcher() })
                .expect("Non-null current dispatcher");
        let channel = unsafe {
            fdf::Channel::<[fidl_next::Chunk]>::from_driver_handle(
                fdf::DriverHandle::new_unchecked(
                    NonZero::new(server_handle).expect("valid driver handle"),
                ),
            )
        };
        let root_dispatcher = unsafe { fdf::DriverDispatcherRef::from_raw(root_dispatcher) };
        let always_on = fdf::AsyncDispatcher::new(&root_dispatcher.always_on_dispatcher());
        let server_end: NextServerEnd<fidl_next_fdf::Driver, Transport> =
            NextServerEnd::from_untyped(fdf_fidl::DriverChannel::new_with_dispatcher(
                always_on.clone(),
                channel,
            ));
        let dispatcher = ServerDispatcher::new(server_end);
        let handler = MockDriverServer {
            count_calls: AtomicBool::new(false),
            fidl_server: dispatcher.server(),
            hung_responders: Vec::new(),
        };
        always_on.spawn(async move {
            let _ = dispatcher.run(handler).await;
        });
        std::ptr::dangling_mut()
    }

    unsafe extern "C" fn mock_destroy(_token: *mut c_void) {}

    static MOCK_REGISTRATION: fdf_sys::DriverRegistration = fdf_sys::DriverRegistration {
        version: fdf_sys::DRIVER_REGISTRATION_VERSION_MAX,
        v1: fdf_sys::DriverRegistration_driver_registration_v1 {
            initialize: Some(mock_initialize),
            destroy: Some(mock_destroy),
        },
    };

    fn create_test_driver(env: &fdf_env::Environment) -> Arc<Driver> {
        // Hooks::new only reads through the pointer, so casting away const is sound here.
        let hooks = Hooks::new((&raw const MOCK_REGISTRATION) as *mut _).unwrap();
        let driver = Arc::new(Driver {
            url: "fuchsia-boot:///#meta/mock.cm".to_string(),
            node_name: "mock".to_string(),
            runtime_handle: Mutex::new(None),
            inner: Mutex::new(DriverInner::new(hooks, None, None, PowerElementState::NoElement)),
        });
        let driver_runtime_handle = env.new_driver(Arc::into_raw(driver.clone()));
        let driver_clone = driver.clone();
        let dispatcher = AutoReleaseDispatcher::from(
            driver_runtime_handle
                .new_dispatcher(
                    fdf::DispatcherBuilder::new().name("mock-default").shutdown_observer(
                        move |_| {
                            let _ = driver_clone;
                        },
                    ),
                )
                .unwrap(),
        );
        let always_on_dispatcher = dispatcher.always_on_dispatcher();
        driver.inner.lock().dispatcher = Some(dispatcher);
        driver.inner.lock().always_on_dispatcher = Some(always_on_dispatcher);
        *driver.runtime_handle.lock() = Some(driver_runtime_handle);
        driver
    }

    /// Creates a mock driver and starts it, returning the handles a test needs to drive it and
    /// observe its shutdown. The returned `Scope` must stay alive for the duration of the test.
    async fn start_test_driver(
        env: &fdf_env::Environment,
    ) -> (Arc<Driver>, fdh::DriverProxy, oneshot::Receiver<Weak<Driver>>, fuchsia_async::Scope)
    {
        start_test_driver_with_args(env, fidl_fdf::DriverStartArgs::default()).await
    }

    async fn start_test_driver_with_args(
        env: &fdf_env::Environment,
        start_args: fidl_fdf::DriverStartArgs,
    ) -> (Arc<Driver>, fdh::DriverProxy, oneshot::Receiver<Weak<Driver>>, fuchsia_async::Scope)
    {
        let scope = fuchsia_async::Scope::new();
        let driver = create_test_driver(env);
        let (driver_proxy, driver_server_end) =
            fidl::endpoints::create_proxy::<fdh::DriverMarker>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        driver.start(start_args, driver_server_end, shutdown_tx, &scope).await.unwrap();
        (driver, driver_proxy, shutdown_rx, scope)
    }

    #[fuchsia::test]
    async fn test_run_termination_watcher_forwards_health_check() {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, driver_proxy, shutdown_rx, _scope) = start_test_driver(&env).await;

        let fast_res =
            driver_proxy.health_check(fidl_fdf::HealthCheckRequest::Fast).await.unwrap().unwrap();
        let conditions = fast_res.conditions.expect("conditions");
        assert_eq!(conditions.len(), 1);
        assert_eq!(conditions[0].status, Some(fidl_fdf::HealthStatus::Degraded));
        assert_eq!(conditions[0].reason_code.as_deref(), Some("HOST_FORWARD_OK"));
        assert_eq!(conditions[0].last_observed, Some(fidl::BootInstant::from_nanos(7)));

        let deep_res = driver_proxy.health_check(fidl_fdf::HealthCheckRequest::Deep).await.unwrap();
        assert_eq!(deep_res.unwrap_err(), fidl_fdf::HealthCheckError::NotSupported);

        driver_proxy.stop().unwrap();
        drop(driver);
        shutdown_rx.await.unwrap();
        env.destroy_all_dispatchers();
    }

    #[fuchsia::test]
    async fn test_run_termination_watcher_rejects_health_check_while_suspended() {
        SUSPEND_TEST_HEALTH_CHECK_CALLS.store(0, Ordering::SeqCst);
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, driver_proxy, shutdown_rx, _scope) = start_test_driver_with_args(
            &env,
            fidl_fdf::DriverStartArgs {
                url: Some("suspend-test".to_string()),
                ..Default::default()
            },
        )
        .await;

        for state in [
            DriverPowerState::SuspendRequested,
            DriverPowerState::Suspended,
            DriverPowerState::ResumeRequested,
        ] {
            driver.inner.lock().power_state = state;
            let res = driver_proxy.health_check(fidl_fdf::HealthCheckRequest::Fast).await.unwrap();
            assert_eq!(res.unwrap_err(), fidl_fdf::HealthCheckError::InvalidState);
            assert_eq!(SUSPEND_TEST_HEALTH_CHECK_CALLS.load(Ordering::SeqCst), 0);
        }

        driver.inner.lock().power_state = DriverPowerState::Resumed;
        let fast_res =
            driver_proxy.health_check(fidl_fdf::HealthCheckRequest::Fast).await.unwrap().unwrap();
        let conditions = fast_res.conditions.expect("conditions");
        assert_eq!(conditions.len(), 1);
        assert_eq!(conditions[0].reason_code.as_deref(), Some("HOST_FORWARD_OK"));
        assert_eq!(SUSPEND_TEST_HEALTH_CHECK_CALLS.load(Ordering::SeqCst), 1);

        driver_proxy.stop().unwrap();
        drop(driver);
        shutdown_rx.await.unwrap();
        env.destroy_all_dispatchers();
    }

    #[fuchsia::test]
    async fn test_run_termination_watcher_health_check_timeout_and_concurrent_stop() {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, driver_proxy, shutdown_rx, _scope) = start_test_driver(&env).await;

        // Ping level hangs in MockDriverServer and must time out after 250ms in driver-host.
        let ping_res = driver_proxy.health_check(fidl_fdf::HealthCheckRequest::Ping).await.unwrap();
        assert_eq!(ping_res.unwrap_err(), fidl_fdf::HealthCheckError::Timeout);

        // Start another hanging health check and immediately issue Stop to verify Stop is not
        // blocked by an in-flight HealthCheck.
        let inflight_fut = driver_proxy.health_check(fidl_fdf::HealthCheckRequest::Ping);
        driver_proxy.stop().unwrap();
        drop(driver);
        shutdown_rx.await.unwrap();
        // The in-flight check is answered with INVALID_STATE, not cut short by the channel
        // closing, so driver_manager never sees a two-way call end in a ZX_OK epitaph.
        let inflight_res = inflight_fut.await.unwrap();
        assert_eq!(inflight_res.unwrap_err(), fidl_fdf::HealthCheckError::InvalidState);
        env.destroy_all_dispatchers();
    }

    #[fuchsia::test]
    async fn test_run_termination_watcher_in_flight_health_check_answers_invalid_state_on_suspend()
    {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, driver_proxy, shutdown_rx, _scope) = start_test_driver(&env).await;

        // Ping level hangs in MockDriverServer. Forward it while resumed, then suspend the driver
        // while the check is in flight: when its 250ms deadline runs out, the completion must be
        // answered INVALID_STATE (the driver is not resumed) rather than TIMEOUT.
        let inflight_fut = driver_proxy.health_check(fidl_fdf::HealthCheckRequest::Ping);
        fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
            zx::MonotonicDuration::from_millis(50),
        ))
        .await;
        driver.inner.lock().power_state = DriverPowerState::Suspended;
        let inflight_res = inflight_fut.await.unwrap();
        assert_eq!(inflight_res.unwrap_err(), fidl_fdf::HealthCheckError::InvalidState);

        driver.inner.lock().power_state = DriverPowerState::Resumed;
        driver_proxy.stop().unwrap();
        drop(driver);
        shutdown_rx.await.unwrap();
        env.destroy_all_dispatchers();
    }

    #[fuchsia::test]
    async fn test_run_termination_watcher_forwards_on_health_alert() {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, driver_proxy, shutdown_rx, _scope) = start_test_driver(&env).await;

        let mut event_stream = driver_proxy.take_event_stream();
        let _ =
            driver_proxy.health_check(fidl_fdf::HealthCheckRequest::Fast).await.unwrap().unwrap();

        let event = event_stream.try_next().await.unwrap().expect("expected OnHealthAlert event");
        let fdh::DriverEvent::OnHealthAlert { alert } = event;
        let fidl_fdf::HealthAlert::UpstreamNeighborFault(details) = alert else {
            panic!("expected UpstreamNeighborFault, got {alert:?}");
        };
        let conditions = details.conditions.expect("expected alert conditions");
        assert_eq!(conditions.len(), 1);
        assert_eq!(conditions[0].status, Some(fidl_fdf::HealthStatus::Degraded));
        assert_eq!(conditions[0].reason_code.as_deref(), Some("LINK_TIMEOUT"));
        assert_eq!(conditions[0].message.as_deref(), Some("neighbor link timed out"));

        driver_proxy.stop().unwrap();
        drop(driver);
        shutdown_rx.await.unwrap();
        env.destroy_all_dispatchers();
    }
}
