// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::ffi::c_void;
use core::ptr::NonNull;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::num::NonZero;
use std::rc::Rc;
use std::sync::OnceLock;

use futures::StreamExt;
use futures::channel::mpsc;
use futures::future::LocalBoxFuture;

use log::{debug, error, warn};
use zx::Status;

use fdf::{
    AsAsyncDispatcherRef, AsyncDispatcher, Channel, DispatcherBuilder, DriverDispatcherRef,
    DriverHandle, fdf_handle_t,
};
use fdf_fidl::DriverChannel;
use fidl_fuchsia_logger::LogSinkMarker;
use fidl_next::{FromWire, Request, Responder, Server, ServerDispatcher, ServerEnd};
use fidl_next_fuchsia_component_runner as fcr_next;
use fidl_next_fuchsia_driver_framework::{
    self as df_next, Driver as DriverProtocol, DriverLocalServerHandler, HealthCheckError, driver,
};

use crate::context::{StartArgs, into_legacy_client_end};
use crate::health::{HealthAlertReporter, run_health_check};
use crate::{Driver, DriverContext, DriverError};
use fdf_sys::fdf_dispatcher_get_current_dispatcher;
use fuchsia_async::LocalExecutorBuilder;

/// Extracts only the fields of `fuchsia.driver.framework/DriverStartArgs` consumed by
/// [`DriverContext`] directly from the decoded wire table, avoiding natural-type conversion of
/// unused fields (`symbols`, `url`, `program`, `node_offers`, and
/// `PowerElementArgs.control_client`). Dropping the remaining wire tables closes any untaken
/// handles.
fn extract_start_args(
    mut wire: df_next::wire::DriverStartArgs<'_>,
) -> (
    Option<Vec<fcr_next::ComponentNamespaceEntry>>,
    Option<fidl::endpoints::ClientEnd<LogSinkMarker>>,
    StartArgs,
) {
    let node = wire.take_node().map(FromWire::from_wire);
    let incoming = wire.take_incoming().map(FromWire::from_wire);
    let outgoing_dir = wire.take_outgoing_dir().map(FromWire::from_wire);
    let config = wire.take_config().map(FromWire::from_wire);
    let node_name = wire.take_node_name().map(FromWire::from_wire);
    let node_token = wire.take_node_token().map(FromWire::from_wire);
    let node_properties_2 = wire.take_node_properties_2().map(FromWire::from_wire);
    let vmar = wire.take_vmar().map(FromWire::from_wire);
    let (has_power_element_args, power_element_runner, power_element_token) =
        match wire.take_power_element_args() {
            Some(mut args) => (
                true,
                args.take_runner_server().map(FromWire::from_wire),
                args.take_token().map(FromWire::from_wire),
            ),
            None => (false, None, None),
        };
    let log_sink = wire
        .take_log_sink()
        .map(|client_end| into_legacy_client_end(FromWire::from_wire(client_end)));
    (
        incoming,
        log_sink,
        StartArgs {
            node,
            outgoing_dir,
            config,
            node_name,
            node_token,
            node_properties_2,
            vmar,
            has_power_element_args,
            power_element_token,
            power_element_runner,
        },
    )
}

/// The driver transport the lifecycle server reads on. Reads are registered against the root
/// dispatcher's always-on interface so that requests (notably `Resume`) keep being delivered
/// while the driver's dispatchers are suspended.
pub(crate) type Transport = DriverChannel<AsyncDispatcher>;

/// Implements the lifecycle management of a rust driver, including starting and stopping it
/// and setting up the rust async dispatcher and logging for the driver to use, and running a
/// message loop for the driver start and stop messages.
///
/// Lifecycle requests are handled in order. Health checks are the one exception: they are
/// spawned as tasks on the same thread so that a slow or hung check can never delay `Stop`,
/// `Suspend` or `Resume`.
///
/// The driver itself is deliberately not stored here: `DriverServer` is moved onto the
/// fuchsia-async thread, so anything it holds must be `Send`, and sharing the driver with health
/// check tasks (`Arc<T>`) would then require `T: Sync`.
pub struct DriverServer<T> {
    /// Holds the lifecycle channel until [`Self::message_loop`] hands it to the fidl_next server.
    server_handle: OnceLock<Channel<[fidl_next::Chunk]>>,
    root_dispatcher: DriverDispatcherRef<'static>,
    /// The server is generic over the driver type, but only the [`LifecycleHandler`] holds a
    /// driver. `fn() -> T` keeps `DriverServer` `Send` whatever `T` is.
    _driver: PhantomData<fn() -> T>,
}

/// A task sent from a test to run against the driver on the driver's fuchsia-async thread. The
/// closure is `Send` so that it can be sent from the test's thread, but the future it returns
/// need not be.
pub(crate) type TestTask<T> = Box<dyn FnOnce(Rc<T>) -> LocalBoxFuture<'static, ()> + Send>;

/// The running driver, shared between the [`LifecycleHandler`] and the runner of
/// [`TestTask`]s. Both live on the fuchsia-async thread.
type DriverSlot<T> = Rc<RefCell<Option<Rc<T>>>>;

impl<T: Driver> DriverServer<T> {
    /// Called by the driver host to start the driver.
    ///
    /// # Safety
    ///
    /// The caller must provide a valid non-zero driver transport channel handle for
    /// `server_handle`.
    pub unsafe extern "C" fn initialize(server_handle: fdf_handle_t) -> *mut c_void {
        // SAFETY: The caller upholds the requirements of `initialize_inner`.
        unsafe { Self::initialize_inner(server_handle, None) }
    }

    /// Like [`Self::initialize`], but also runs the [`TestTask`]s received on `test_tasks_rx`
    /// against the driver once it has started. Only used by the test harness.
    ///
    /// # Safety
    ///
    /// The same as [`Self::initialize`].
    pub(crate) unsafe fn initialize_for_testing(
        server_handle: fdf_handle_t,
        test_tasks_rx: mpsc::UnboundedReceiver<TestTask<T>>,
    ) -> *mut c_void {
        // SAFETY: The caller upholds the requirements of `initialize_inner`.
        unsafe { Self::initialize_inner(server_handle, Some(test_tasks_rx)) }
    }

    /// # Safety
    ///
    /// The same as [`Self::initialize`].
    unsafe fn initialize_inner(
        server_handle: fdf_handle_t,
        test_tasks_rx: Option<mpsc::UnboundedReceiver<TestTask<T>>>,
    ) -> *mut c_void {
        // SAFETY: We verify that the pointer returned is non-null, ensuring that this was
        // called from within a driver context.
        let root_dispatcher = NonNull::new(unsafe { fdf_dispatcher_get_current_dispatcher() })
            .expect("Non-null current dispatcher");
        // SAFETY: We use NonZero::new to verify that we've been given a non-zero
        // driver handle, and expect that the caller (which is the driver runtime) has given us
        // a valid driver transport fidl channel.
        let server_handle = OnceLock::from(unsafe {
            Channel::from_driver_handle(DriverHandle::new_unchecked(
                NonZero::new(server_handle).expect("valid driver handle"),
            ))
        });

        // SAFETY: the root dispatcher is expected to live as long as this driver is loaded.
        let root_dispatcher = unsafe { DriverDispatcherRef::from_raw(root_dispatcher) };
        // We leak the box holding the server so that the driver runtime can take control over the
        // lifetime of the server object.
        let server_ptr = Box::into_raw(Box::new(Self {
            server_handle,
            root_dispatcher: root_dispatcher.clone(),
            _driver: PhantomData,
        }));

        // Reconstitute the pointer to the `DriverServer` as a mut reference to use it in the main
        // loop.
        // SAFETY: We are the exclusive owner of the object until we drop the server handle,
        // triggering the driver host to call `destroy`.
        let server = unsafe { &mut *server_ptr };

        let root_dispatcher_always_on = root_dispatcher.always_on_dispatcher();
        server.start_rust_async_dispatcher(root_dispatcher_always_on, test_tasks_rx);

        // Take the pointer of the server object to use as the identifier for the server to the
        // driver runtime. It uses this as an opaque identifier and expects no particular layout of
        // the object pointed to, and we use it to free the box at unload in `Self::destroy`.
        server_ptr.cast()
    }

    fn start_rust_async_dispatcher(
        &'static mut self,
        read_dispatcher: DriverDispatcherRef<'static>,
        test_tasks_rx: Option<mpsc::UnboundedReceiver<TestTask<T>>>,
    ) {
        // Build a new dispatcher that we can have spin on a fuchsia-async executor main loop
        // to act as a reactor for non-driver events. Use the always_on_dispatcher on it because
        // this thread is always running and we don't want to hold up the driver's dispatcher
        // suspension operation.
        let rust_async_dispatcher = DispatcherBuilder::new()
            .name("fuchsia-async")
            .allow_thread_blocking()
            .scheduler_role(&self.root_dispatcher.scheduler_role())
            .create_released()
            .expect("failure creating blocking dispatcher for rust async")
            .always_on_dispatcher();
        // Post the task to the dispatcher that will run the fuchsia-async loop, and have it run
        // the server's message loop waiting for start and stop messages from the driver host.
        rust_async_dispatcher
            .post_task_sync(move |status| {
                // bail immediately if we were somehow cancelled before we started
                if status.is_ok() {
                    self.run_executor_loop(read_dispatcher, test_tasks_rx);
                } else {
                    self.server_handle.take();
                }
            })
            .expect("failure spawning main event loop for rust async dispatch");
    }

    fn run_executor_loop(
        &'static mut self,
        read_dispatcher: DriverDispatcherRef<'static>,
        test_tasks_rx: Option<mpsc::UnboundedReceiver<TestTask<T>>>,
    ) {
        fdf_core::override_current_dispatcher(self.root_dispatcher.clone(), || {
            // create and run a fuchsia-async executor, giving it the "root" dispatcher to
            // actually execute driver tasks on, as this thread will be effectively blocked
            // by the reactor loop.
            let port = zx::Port::create_with_opts(zx::PortOptions::BIND_TO_INTERRUPT);
            let mut executor = LocalExecutorBuilder::new().port(port).build();
            executor.run_singlethreaded(async move {
                self.message_loop(read_dispatcher, test_tasks_rx).await;
            });
        });
    }

    /// Called by the driver host after shutting down a driver and once the handle passed to
    /// [`Self::initialize`] is dropped.
    ///
    /// # Safety
    ///
    /// This must only be called after the handle provided to [`Self::initialize`] has been
    /// dropped, which indicates that the main event loop of the driver lifecycle has ended.
    pub unsafe extern "C" fn destroy(obj: *mut c_void) {
        let obj: *mut Self = obj.cast();
        // SAFETY: We built this object in `initialize` and gave ownership of its
        // lifetime to the driver framework, which is now giving it to us to free.
        unsafe { drop(Box::from_raw(obj)) }
    }

    /// Implements the main message loop for handling start and stop messages from rust
    /// driver host and passing them on to the implementation of [`Driver`] we contain.
    ///
    /// If `test_tasks_rx` is set, the [`TestTask`]s received on it are run against the driver.
    async fn message_loop(
        &mut self,
        dispatcher: DriverDispatcherRef<'_>,
        test_tasks_rx: Option<mpsc::UnboundedReceiver<TestTask<T>>>,
    ) {
        let server_handle = self.server_handle.take().expect("driver server handle already taken");
        let server_end: ServerEnd<DriverProtocol, Transport> = ServerEnd::from_untyped(
            DriverChannel::new_with_dispatcher(AsyncDispatcher::new(&dispatcher), server_handle),
        );
        let server = ServerDispatcher::new(server_end);
        let fidl_server = server.server();
        let driver: DriverSlot<T> = Default::default();
        let driver_tasks = fuchsia_async::Scope::new_with_name("driver-tasks");
        let _test_task_runner = test_tasks_rx.map(|test_tasks_rx| {
            fuchsia_async::Task::local(run_test_tasks(
                test_tasks_rx,
                driver.clone(),
                driver_tasks.to_handle(),
            ))
        });
        let handler = LifecycleHandler {
            server: Some(self),
            driver,
            health_alert_reporter: HealthAlertReporter::new(fidl_server.clone()),
            fidl_server,
            driver_tasks: Some(driver_tasks),
        };
        match server.run_local(handler).await {
            // The driver host closed the channel without sending `Stop`.
            Ok(mut handler) if handler.server.is_some() => {
                warn!(
                    "Driver server channel closed before a stop message; \
                     stop() will not be called."
                );
                handler.finish().await;
            }
            Ok(_) => {}
            Err(e) => error!("Driver server channel failed: {e}, exiting main loop."),
        }
    }

    /// Handles the start message by initializing logging and calling the [`Driver::start`] with
    /// a constructed [`DriverContext`].
    async fn handle_start(
        &self,
        incoming: Option<Vec<fcr_next::ComponentNamespaceEntry>>,
        log_sink: Option<fidl::endpoints::ClientEnd<LogSinkMarker>>,
        start_args: StartArgs,
        health_alert_reporter: HealthAlertReporter,
    ) -> Result<T, Status> {
        let context = DriverContext::new(
            AsyncDispatcher::new(&self.root_dispatcher),
            incoming,
            start_args,
            health_alert_reporter,
        )?;
        context.start_logging(T::NAME, log_sink)?;

        log::debug!("driver starting");

        T::start(context).await.map_err(DriverError::log_to_status)
    }
}

/// Runs [`TestTask`]s against the running driver on `driver_tasks`, which is cancelled before the
/// driver is stopped. Tasks that arrive while no driver is running are dropped.
async fn run_test_tasks<T>(
    mut tasks: mpsc::UnboundedReceiver<TestTask<T>>,
    driver: DriverSlot<T>,
    driver_tasks: fuchsia_async::ScopeHandle,
) {
    while let Some(task) = tasks.next().await {
        let driver = driver.borrow().clone();
        if let Some(driver) = driver {
            driver_tasks.spawn_local(task(driver));
        }
    }
}

/// The `fidl_next` server handler for the driver lifecycle protocol. It borrows the
/// [`DriverServer`] for the duration of [`DriverServer::message_loop`] only.
struct LifecycleHandler<'a, T> {
    /// `None` once the driver has stopped or failed to start, after which the server must not be
    /// touched: the driver host is free to destroy it as soon as the channel closes.
    server: Option<&'a mut DriverServer<T>>,
    /// The running driver. The handler only ever lives on the fuchsia-async thread (it is run
    /// with `run_local`), so the driver is shared with health check and test tasks through an
    /// [`Rc`], which requires neither `T: Send` nor `T: Sync`. The driver task scope is
    /// cancelled before the driver is taken out of here to be stopped or dropped, so
    /// [`Driver::stop`] never runs concurrently with those tasks.
    driver: DriverSlot<T>,
    fidl_server: Server<DriverProtocol, Transport>,
    /// The reporter handed to the driver through its [`DriverContext`].
    health_alert_reporter: HealthAlertReporter,
    /// Owns the in-flight health checks and test tasks. Cancelled before the driver stops, so
    /// they never run concurrently with [`Driver::stop`] or outlive the driver. `None`
    /// afterwards.
    driver_tasks: Option<fuchsia_async::Scope>,
}

impl<T: Driver> LifecycleHandler<'_, T> {
    /// Cancels all in-flight health checks and test tasks and waits for them to finish.
    async fn cancel_driver_tasks(&mut self) {
        if let Some(driver_tasks) = self.driver_tasks.take() {
            driver_tasks.cancel().await;
        }
    }

    /// Takes the running driver out of the handler.
    fn take_driver(&mut self) -> Option<Rc<T>> {
        self.driver.borrow_mut().take()
    }

    /// Returns the running driver, if any.
    fn running_driver(&self) -> Option<Rc<T>> {
        self.driver.borrow().clone()
    }

    /// Tears down the driver and closes the channel. This is the last thing the handler does
    /// with the server: the driver host treats the channel closing as the signal that the driver
    /// is fully stopped.
    async fn finish(&mut self) {
        self.health_alert_reporter.close();
        self.cancel_driver_tasks().await;
        // The driver is dropped here, on the fuchsia-async thread and inside its executor,
        // so that it can release any async resources it holds.
        drop(self.take_driver());
        self.server = None;
        self.fidl_server.close();
    }
}

fn log_reply<E: std::fmt::Display>(method: &str, reply: Result<(), E>) {
    if let Err(e) = reply {
        warn!("Failed to reply to {method}: {e}");
    }
}

impl<T: Driver> DriverLocalServerHandler<Transport> for LifecycleHandler<'_, T> {
    async fn start(
        &mut self,
        request: Request<driver::Start, Transport>,
        responder: Responder<driver::Start, Transport>,
    ) {
        let Some(server) = self.server.as_deref() else {
            return;
        };
        // A second start is rejected without disturbing the running driver. It must not go
        // through `handle_start`, whose failure closes the channel below.
        if self.driver.borrow().is_some() {
            error!("Driver received start message twice");
            // Drop the decoded request before replying so its handles are closed before the
            // client observes `BAD_STATE`.
            drop(request);
            log_reply("Start", responder.respond_err(Status::BAD_STATE).send_immediately());
            return;
        }
        let (incoming, log_sink, start_args) =
            request.wire_payload().take_with(|wire| extract_start_args(wire.start_args));
        let res = server
            .handle_start(incoming, log_sink, start_args, self.health_alert_reporter.clone())
            .await
            .map(|driver| {
                *self.driver.borrow_mut() = Some(Rc::new(driver));
            });
        let reply = responder.respond_with(res).send_immediately();
        if let Err(e) = reply {
            error!("Failed to reply to Start: {e}, exiting main loop.");
            self.finish().await;
        } else if res.is_err() {
            debug!("driver failed to start, exiting main loop");
            self.finish().await;
        }
    }

    async fn stop(&mut self) {
        // Stop accepting health alerts and abandon any health checks and test tasks still in
        // flight before calling `Driver::stop`.
        self.health_alert_reporter.close();
        self.cancel_driver_tasks().await;
        if self.server.is_some() {
            log::debug!("driver stopping");
            match self.take_driver() {
                Some(driver) => {
                    // Health checks and test tasks were cancelled above, and they hold the only
                    // other references to the driver, so it can be handed to `stop` by value.
                    let driver = Rc::into_inner(driver)
                        .expect("no other references to the driver remain when it is stopped");
                    driver.stop().await;
                }
                None => warn!("received stop message without a running driver"),
            }
        }
        self.finish().await;
    }

    async fn suspend(&mut self, responder: Responder<driver::Suspend, Transport>) {
        if self.server.is_none() {
            return;
        }
        log::debug!("driver suspending");
        let res = match self.running_driver() {
            Some(driver) => driver.system_suspend().await.map_err(DriverError::log_to_status),
            None => Err(Status::BAD_STATE),
        };
        log_reply("Suspend", responder.respond_with(res).send_immediately());
    }

    async fn resume(
        &mut self,
        request: Request<driver::Resume, Transport>,
        responder: Responder<driver::Resume, Transport>,
    ) {
        if self.server.is_none() {
            return;
        }
        log::debug!("driver resuming");
        let lease = request.payload().power_element_lease;
        let res = match self.running_driver() {
            Some(driver) => driver.system_resume(lease).await.map_err(DriverError::log_to_status),
            None => Err(Status::BAD_STATE),
        };
        log_reply("Resume", responder.respond_with(res).send_immediately());
    }

    async fn health_check(
        &mut self,
        request: Request<driver::HealthCheck, Transport>,
        responder: Responder<driver::HealthCheck, Transport>,
    ) {
        let request = request.payload().request;
        let (Some(server), Some(driver), Some(driver_tasks)) =
            (self.server.as_deref(), self.running_driver(), &self.driver_tasks)
        else {
            if let Err(e) = responder.respond_err(HealthCheckError::InvalidState).send_immediately()
            {
                debug!("Failed to reply to HealthCheck: {e}");
            }
            return;
        };
        let root_dispatcher = server.root_dispatcher.clone();
        // Run the check as its own task so that it cannot hold up the requests that follow it,
        // including `Stop`. The task owns the responder and replies when the check completes.
        driver_tasks.spawn_local(async move {
            let result = run_health_check(driver.as_ref(), root_dispatcher, request).await;
            // Unlike Start/Suspend/Resume, whose replies the host always waits for, a health
            // check reply can legitimately arrive after the host has given up and closed the
            // channel (the server's deadline is deliberately later than the host's), so a failed
            // reply is not a bug and must not panic.
            if let Err(e) = responder.respond_with(result).await {
                debug!("Failed to reply to HealthCheck: {e}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DriverError, HealthAlert, HealthAlertLatch, HealthAlertReporter, HealthCheckRequest,
        HealthCheckResponse, HealthCheckResult, HealthCondition, HealthDiagnosticItem,
        HealthDiagnosticValue, HealthStatus,
    };

    use fdf::{CurrentDispatcher, OnDispatcher, OnDriverDispatcher};
    use fdf_env::test::spawn_in_driver;
    use fidl::endpoints::{ControlHandle as _, RequestStream as _};
    use fidl_fuchsia_logger::{LogSinkOnInitRequest, LogSinkRequest, LogSinkRequestStream};
    use fidl_next_fuchsia_component_decl as decl_next;
    use fidl_next_fuchsia_data as fdata_next;
    use fidl_next_fuchsia_driver_framework::{DriverClientHandler, DriverStartArgs};
    use fidl_next_fuchsia_power_broker::ElementRunner;
    use fuchsia_component::directory::Directory as _;
    use fuchsia_component::server::ServiceFs;
    use fuchsia_sync::Mutex;
    use futures::StreamExt;
    use futures::channel::{mpsc, oneshot};
    use zx::Status;

    use fdf::Channel;
    use fidl_next::{ClientDispatcher, ClientEnd, ServerEnd};

    #[derive(Default)]
    struct TestDriver {
        _not_empty: bool,
    }

    impl Driver for TestDriver {
        const NAME: &str = "test_driver";

        async fn start(context: DriverContext) -> Result<Self, DriverError> {
            let DriverContext { root_dispatcher, .. } = context;
            println!("created new test driver on dispatcher: {root_dispatcher:?}");
            Ok(Self::default())
        }
        async fn stop(self) {
            println!("driver stop message");
        }
        async fn system_suspend(&self) -> Result<(), DriverError> {
            println!("driver suspend message");
            Ok(())
        }
        async fn system_resume(&self, _lease: Option<zx::EventPair>) -> Result<(), DriverError> {
            println!("driver resume message");
            Ok(())
        }
    }

    crate::driver_register!(TestDriver);

    #[derive(Debug)]
    struct DriverClient;
    impl<T: fidl_next::Transport> DriverClientHandler<T> for DriverClient {
        async fn on_health_alert(
            &mut self,
            _request: fidl_next::Request<
                fidl_next_fuchsia_driver_framework::driver::OnHealthAlert,
                T,
            >,
        ) {
        }
    }

    #[test]
    fn register_driver() {
        assert_eq!(__fuchsia_driver_registration__.version, 1);
        let initialize_func = __fuchsia_driver_registration__.v1.initialize.expect("initializer");
        let destroy_func = __fuchsia_driver_registration__.v1.destroy.expect("destroy function");

        let (server_chan, client_chan) = Channel::<[fidl_next::Chunk]>::create();

        spawn_in_driver("driver registration", async move {
            let client_end: ClientEnd<fidl_next_fuchsia_driver_framework::Driver, _> =
                ClientEnd::from_untyped(fdf_fidl::DriverChannel::new(client_chan));
            let dispatcher = ClientDispatcher::new(client_end);
            let client = dispatcher.client();

            let client_task = CurrentDispatcher.spawn(async move {
                dispatcher.run(DriverClient).await.unwrap_err();
            });

            let channel_handle = server_chan.into_driver_handle().into_raw().get();
            let driver_server = unsafe { initialize_func(channel_handle) } as usize;
            assert_ne!(driver_server, 0);

            assert_eq!(client.suspend().await.unwrap(), Err(Status::BAD_STATE));
            assert_eq!(client.resume(None::<zx::EventPair>).await.unwrap(), Err(Status::BAD_STATE));

            client
                .start(fidl_next_fuchsia_driver_framework::DriverStartArgs::default())
                .await
                .unwrap()
                .unwrap();

            assert_eq!(
                client.start(DriverStartArgs::default()).await.unwrap(),
                Err(Status::BAD_STATE)
            );

            client.suspend().await.unwrap().unwrap();
            client.resume(None::<zx::EventPair>).await.unwrap().unwrap();

            client.stop().await.unwrap();
            client_task.await.unwrap();

            unsafe {
                destroy_func(driver_server as *mut c_void);
            }
        })
    }

    struct TestDriverAnyhowSuccess;

    impl Driver for TestDriverAnyhowSuccess {
        const NAME: &str = "test_driver_anyhow_success";

        async fn start(_context: DriverContext) -> Result<Self, DriverError> {
            Ok(Self)
        }
        async fn stop(self) {}
    }

    #[test]
    fn test_anyhow_success() {
        let registration = crate::macros::make_driver_registration::<TestDriverAnyhowSuccess>();
        let initialize_func = registration.v1.initialize.expect("initializer");
        let destroy_func = registration.v1.destroy.expect("destroy function");

        let (server_chan, client_chan) = Channel::<[fidl_next::Chunk]>::create();

        spawn_in_driver("driver anyhow success", async move {
            let client_end: ClientEnd<fidl_next_fuchsia_driver_framework::Driver, _> =
                ClientEnd::from_untyped(fdf_fidl::DriverChannel::new(client_chan));
            let dispatcher = ClientDispatcher::new(client_end);
            let client = dispatcher.client();

            let client_task = CurrentDispatcher.spawn(async move {
                dispatcher.run(DriverClient).await.unwrap_err();
            });

            let channel_handle = server_chan.into_driver_handle().into_raw().get();
            let driver_server = unsafe { initialize_func(channel_handle) } as usize;
            assert_ne!(driver_server, 0);

            client
                .start(fidl_next_fuchsia_driver_framework::DriverStartArgs::default())
                .await
                .unwrap()
                .unwrap();

            client.stop().await.unwrap();
            client_task.await.unwrap();

            unsafe {
                destroy_func(driver_server as *mut c_void);
            }
        })
    }

    struct TestDriverAnyhowFailure;

    impl Driver for TestDriverAnyhowFailure {
        const NAME: &str = "test_driver_anyhow_failure";

        async fn start(_context: DriverContext) -> Result<Self, DriverError> {
            Err(anyhow::anyhow!(Status::INVALID_ARGS).into())
        }
        async fn stop(self) {}
    }

    #[test]
    fn test_anyhow_failure() {
        let registration = crate::macros::make_driver_registration::<TestDriverAnyhowFailure>();
        let initialize_func = registration.v1.initialize.expect("initializer");
        let destroy_func = registration.v1.destroy.expect("destroy function");

        let (server_chan, client_chan) = Channel::<[fidl_next::Chunk]>::create();

        spawn_in_driver("driver anyhow failure", async move {
            let client_end: ClientEnd<fidl_next_fuchsia_driver_framework::Driver, _> =
                ClientEnd::from_untyped(fdf_fidl::DriverChannel::new(client_chan));
            let dispatcher = ClientDispatcher::new(client_end);
            let client = dispatcher.client();

            let client_task = CurrentDispatcher.spawn(async move {
                dispatcher.run(DriverClient).await.unwrap_err();
            });

            let channel_handle = server_chan.into_driver_handle().into_raw().get();
            let driver_server = unsafe { initialize_func(channel_handle) } as usize;
            assert_ne!(driver_server, 0);

            let res = client
                .start(fidl_next_fuchsia_driver_framework::DriverStartArgs::default())
                .await
                .unwrap();

            assert_eq!(res.unwrap_err(), Status::INVALID_ARGS);

            client_task.await.unwrap();

            unsafe {
                destroy_func(driver_server as *mut c_void);
            }
        })
    }

    struct TestDriverAnyhowFailureDefault;

    impl Driver for TestDriverAnyhowFailureDefault {
        const NAME: &str = "test_driver_anyhow_failure_default";

        async fn start(_context: DriverContext) -> Result<Self, DriverError> {
            Err(anyhow::anyhow!("some generic error").into())
        }
        async fn stop(self) {}
    }

    #[test]
    fn test_anyhow_failure_default() {
        let registration =
            crate::macros::make_driver_registration::<TestDriverAnyhowFailureDefault>();
        let initialize_func = registration.v1.initialize.expect("initializer");
        let destroy_func = registration.v1.destroy.expect("destroy function");

        let (server_chan, client_chan) = Channel::<[fidl_next::Chunk]>::create();

        spawn_in_driver("driver anyhow failure default", async move {
            let client_end: ClientEnd<fidl_next_fuchsia_driver_framework::Driver, _> =
                ClientEnd::from_untyped(fdf_fidl::DriverChannel::new(client_chan));
            let dispatcher = ClientDispatcher::new(client_end);
            let client = dispatcher.client();

            let client_task = CurrentDispatcher.spawn(async move {
                dispatcher.run(DriverClient).await.unwrap_err();
            });

            let channel_handle = server_chan.into_driver_handle().into_raw().get();
            let driver_server = unsafe { initialize_func(channel_handle) } as usize;
            assert_ne!(driver_server, 0);

            let res = client
                .start(fidl_next_fuchsia_driver_framework::DriverStartArgs::default())
                .await
                .unwrap();

            assert_eq!(res.unwrap_err(), Status::INTERNAL);

            client_task.await.unwrap();

            unsafe {
                destroy_func(driver_server as *mut c_void);
            }
        })
    }

    type TestClient = fidl_next::Client<DriverProtocol, DriverChannel>;
    type AlertReceiver = mpsc::UnboundedReceiver<HealthAlert>;

    /// Collects `OnHealthAlert` events sent by the server.
    #[derive(Debug)]
    struct AlertCollector(mpsc::UnboundedSender<HealthAlert>);

    impl DriverClientHandler for AlertCollector {
        async fn on_health_alert(
            &mut self,
            request: Request<driver::OnHealthAlert, DriverChannel>,
        ) {
            let _ = self.0.unbounded_send(request.payload().alert);
        }
    }

    /// Initializes a `DriverServer` for `D` over a fresh driver channel, runs `body` against a
    /// client of it, then waits for the server to release the channel and destroys it. `body` is
    /// responsible for stopping the driver if it started it. `body` also receives the stream of
    /// `OnHealthAlert` events the server sends.
    fn with_driver_server<D, F, Fut>(name: &str, body: F)
    where
        D: Driver,
        F: FnOnce(TestClient, AlertReceiver) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let registration = crate::macros::make_driver_registration::<D>();
        let initialize_func = registration.v1.initialize.expect("initializer");
        let destroy_func = registration.v1.destroy.expect("destroy function");
        let (server_chan, client_chan) = Channel::<[fidl_next::Chunk]>::create();

        spawn_in_driver(name, async move {
            let client_end: ClientEnd<DriverProtocol, _> =
                ClientEnd::from_untyped(DriverChannel::new(client_chan));
            let dispatcher = ClientDispatcher::new(client_end);
            let client = dispatcher.client();
            // Dropping the last `Client` stops the client dispatcher, so keep one alive until the
            // server has closed the channel regardless of what `body` does with its copy.
            let keepalive = client.clone();
            let (alert_tx, alert_rx) = mpsc::unbounded();

            let client_task = CurrentDispatcher.spawn(async move {
                // The dispatcher exits with `PeerClosed` once the server releases its end of the
                // channel, which is when the driver has finished stopping (or failed to start).
                dispatcher.run(AlertCollector(alert_tx)).await.unwrap_err();
            });

            let channel_handle = server_chan.into_driver_handle().into_raw().get();
            // SAFETY: `channel_handle` is a valid, non-zero FDF channel handle created above.
            // Ownership of the handle is given to `initialize_func`.
            let driver_server = unsafe { initialize_func(channel_handle) } as usize;
            assert_ne!(driver_server, 0);

            body(client, alert_rx).await;

            client_task.await.unwrap();
            drop(keepalive);
            // SAFETY: `driver_server` was returned by `initialize_func` and the server has
            // released its channel, so it is idle and safe to destroy.
            unsafe {
                destroy_func(driver_server as *mut c_void);
            }
        })
    }

    #[test]
    fn test_stop_before_start() {
        with_driver_server::<TestDriver, _, _>("stop before start", |client, _alerts| async move {
            client.stop().await.unwrap();
        });
    }

    /// A driver that is neither `Send` nor `Sync`. `Driver` must not require either.
    struct NotSendSyncDriver {
        state: std::rc::Rc<std::cell::Cell<u32>>,
    }

    impl Driver for NotSendSyncDriver {
        const NAME: &str = "not_send_sync_driver";

        async fn start(_context: DriverContext) -> Result<Self, DriverError> {
            let state = std::rc::Rc::new(std::cell::Cell::new(0));
            // Hold `!Send` state across an await point.
            futures::future::ready(()).await;
            Ok(Self { state })
        }
        async fn stop(self) {
            futures::future::ready(()).await;
            self.state.set(self.state.get() + 1);
        }
    }

    #[test]
    fn test_not_send_sync_driver() {
        with_driver_server::<NotSendSyncDriver, _, _>(
            "not send/sync driver",
            |client, _alerts| async move {
                client.start(DriverStartArgs::default()).await.unwrap().unwrap();
                client.suspend().await.unwrap().unwrap();
                client.resume(None::<zx::EventPair>).await.unwrap().unwrap();
                assert_eq!(
                    client.health_check(HealthCheckRequest::Ping).await.unwrap(),
                    Ok(HealthCheckResponse::default())
                );
                client.stop().await.unwrap();
            },
        );
    }

    #[test]
    fn test_requests_queued_behind_start() {
        with_driver_server::<TestDriver, _, _>(
            "requests queued behind start",
            |client, _alerts| async move {
                let start = client.start(DriverStartArgs::default());
                let suspend = client.suspend();
                let resume = client.resume(None::<zx::EventPair>);
                let stop = client.stop();
                let (start, suspend, resume, stop) = futures::join!(start, suspend, resume, stop);
                start.unwrap().unwrap();
                suspend.unwrap().unwrap();
                resume.unwrap().unwrap();
                stop.unwrap();
            },
        );
    }

    #[test]
    fn test_health_check_before_start_is_rejected() {
        with_driver_server::<TestDriver, _, _>(
            "health check before start",
            |client, _alerts| async move {
                assert_eq!(
                    client.health_check(HealthCheckRequest::Ping).await.unwrap(),
                    Err(HealthCheckError::InvalidState)
                );
                client.start(DriverStartArgs::default()).await.unwrap().unwrap();
                client.stop().await.unwrap();
            },
        );
    }

    #[test]
    fn test_health_check_default() {
        with_driver_server::<TestDriver, _, _>(
            "health check default",
            |client, _alerts| async move {
                client.start(DriverStartArgs::default()).await.unwrap().unwrap();

                // With the default `health_check`, PING answers OK (an empty response) after the
                // root dispatcher liveness check, and deeper levels are not supported. None of them
                // disturb the lifecycle requests that follow.
                let ping = client.health_check(HealthCheckRequest::Ping).await.unwrap();
                assert_eq!(ping, Ok(HealthCheckResponse::default()));
                for level in [HealthCheckRequest::Fast, HealthCheckRequest::Deep] {
                    let res = client.health_check(level).await.unwrap();
                    assert_eq!(res, Err(HealthCheckError::NotSupported));
                }
                client.suspend().await.unwrap().unwrap();
                client.stop().await.unwrap();
            },
        );
    }

    /// Overrides `health_check` to answer with structured diagnostics.
    struct CustomHealthCheckDriver;

    impl Driver for CustomHealthCheckDriver {
        const NAME: &str = "custom_health_check_driver";

        async fn start(_context: DriverContext) -> Result<Self, DriverError> {
            Ok(Self)
        }
        async fn stop(self) {}

        async fn health_check(&self, request: HealthCheckRequest) -> HealthCheckResult {
            if request == HealthCheckRequest::Deep {
                return Err(HealthCheckError::NotSupported);
            }
            Ok(HealthCheckResponse {
                conditions: Some(vec![HealthCondition {
                    status: Some(HealthStatus::Degraded),
                    reason_code: Some("FIFO_UNDERRUN".to_string()),
                    message: Some("Recovered from underrun".to_string()),
                    ..Default::default()
                }]),
                diagnostics: Some(vec![HealthDiagnosticItem {
                    key: "underruns".to_string(),
                    value: HealthDiagnosticValue::UintValue(2),
                }]),
            })
        }
    }

    #[test]
    fn test_health_check_custom() {
        with_driver_server::<CustomHealthCheckDriver, _, _>(
            "health check custom",
            |client, _alerts| async move {
                client.start(DriverStartArgs::default()).await.unwrap().unwrap();

                let res = client.health_check(HealthCheckRequest::Fast).await.unwrap().unwrap();
                let conditions = res.conditions.as_ref().expect("conditions");
                assert_eq!(conditions.len(), 1);
                assert_eq!(conditions[0].status, Some(HealthStatus::Degraded));
                assert_eq!(conditions[0].reason_code.as_deref(), Some("FIFO_UNDERRUN"));
                assert_eq!(res.diagnostics.as_ref().map(|d| d.len()), Some(1));

                let err = client.health_check(HealthCheckRequest::Deep).await.unwrap();
                assert_eq!(err, Err(HealthCheckError::NotSupported));

                client.stop().await.unwrap();
            },
        );
    }

    /// Signals `test_stop_with_hung_health_check` once the hung check has been entered. Only
    /// that test's driver type touches it, so a concurrently running test cannot consume the
    /// sender.
    static HUNG_HEALTH_CHECK_STARTED: Mutex<Option<oneshot::Sender<()>>> = Mutex::new(None);

    /// Never answers a health check and signals `HUNG_HEALTH_CHECK_STARTED` on entry.
    struct SignallingHungHealthCheckDriver;

    impl Driver for SignallingHungHealthCheckDriver {
        const NAME: &str = "signalling_hung_health_check_driver";

        async fn start(_context: DriverContext) -> Result<Self, DriverError> {
            Ok(Self)
        }
        async fn stop(self) {}

        async fn health_check(&self, _request: HealthCheckRequest) -> HealthCheckResult {
            if let Some(tx) = HUNG_HEALTH_CHECK_STARTED.lock().take() {
                let _ = tx.send(());
            }
            futures::future::pending().await
        }
    }

    #[test]
    fn test_stop_with_hung_health_check() {
        with_driver_server::<SignallingHungHealthCheckDriver, _, _>(
            "stop with hung health check",
            |client, _alerts| async move {
                client.start(DriverStartArgs::default()).await.unwrap().unwrap();

                let (started_tx, started_rx) = oneshot::channel();
                *HUNG_HEALTH_CHECK_STARTED.lock() = Some(started_tx);
                let hc_client = client.clone();
                let hc_task = CurrentDispatcher
                    .compute(async move { hc_client.health_check(HealthCheckRequest::Fast).await });
                started_rx.await.unwrap();

                // Stop must complete even though the health check never does; the pending call
                // then fails because the server closes the channel once the driver has stopped.
                client.stop().await.unwrap();
                assert!(hc_task.await.unwrap().is_err());
            },
        );
    }

    /// Never answers a health check.
    struct HungHealthCheckDriver;

    impl Driver for HungHealthCheckDriver {
        const NAME: &str = "hung_health_check_driver";

        async fn start(_context: DriverContext) -> Result<Self, DriverError> {
            Ok(Self)
        }
        async fn stop(self) {}

        async fn health_check(&self, _request: HealthCheckRequest) -> HealthCheckResult {
            futures::future::pending().await
        }
    }

    #[test]
    fn test_health_check_times_out() {
        with_driver_server::<HungHealthCheckDriver, _, _>(
            "health check times out",
            |client, _alerts| async move {
                client.start(DriverStartArgs::default()).await.unwrap().unwrap();

                // The driver never answers, so the server's own PING deadline (real time,
                // ~350ms) must produce the reply.
                let res = client.health_check(HealthCheckRequest::Ping).await.unwrap();
                assert_eq!(res, Err(HealthCheckError::Timeout));

                client.stop().await.unwrap();
            },
        );
    }

    /// Lets `test_forwards_health_alerts` report an alert from outside the driver after it has
    /// started, the way a driver's own background task would.
    static ALERTING_DRIVER_REPORTER: Mutex<Option<HealthAlertReporter>> = Mutex::new(None);
    static ALERTING_DRIVER_LATCH: Mutex<Option<HealthAlertLatch>> = Mutex::new(None);

    /// Reports an alert from inside `start` and publishes its reporter and shared latch for the
    /// test to use later.
    struct AlertingDriver;

    impl Driver for AlertingDriver {
        const NAME: &str = "alerting_driver";

        async fn start(context: DriverContext) -> Result<Self, DriverError> {
            context.report_health_alert(HealthAlert::UpstreamNeighborFault(
                HealthCheckResponse::default(),
            ));
            *ALERTING_DRIVER_REPORTER.lock() = Some(context.health_alert_reporter());
            // Every call returns a handle onto the same per-driver latch.
            let latch = context.health_alert_latch();
            latch.raise_degraded("BUS_RETRIES", "retrying bus transfer");
            *ALERTING_DRIVER_LATCH.lock() = Some(context.health_alert_latch());
            Ok(Self)
        }
        async fn stop(self) {}
    }

    #[test]
    fn test_forwards_health_alerts() {
        with_driver_server::<AlertingDriver, _, _>(
            "forwards health alerts",
            |client, mut alerts| async move {
                client.start(DriverStartArgs::default()).await.unwrap().unwrap();
                // The alert reported during `start` is sent over the `Driver` channel.
                assert!(matches!(alerts.next().await, Some(HealthAlert::UpstreamNeighborFault(_))));
                // So is the latch's first raise.
                let Some(HealthAlert::SelfFault(latched)) = alerts.next().await else {
                    panic!("expected latched SelfFault");
                };
                assert_eq!(
                    latched.conditions.unwrap()[0].reason_code.as_deref(),
                    Some("BUS_RETRIES")
                );

                let reporter = ALERTING_DRIVER_REPORTER.lock().take().expect("driver started");
                reporter.report_health_alert(HealthAlert::SelfFault(HealthCheckResponse {
                    conditions: Some(vec![HealthCondition {
                        status: Some(HealthStatus::Unhealthy),
                        reason_code: Some("DMA_STALLED".to_string()),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }));
                let Some(HealthAlert::SelfFault(details)) = alerts.next().await else {
                    panic!("expected SelfFault");
                };
                assert_eq!(
                    details.conditions.unwrap()[0].reason_code.as_deref(),
                    Some("DMA_STALLED")
                );

                // The second handle shares state with the one used in `start`: a duplicate raise
                // is deduplicated (no alert), and clearing the only condition emits a recovery.
                let latch = ALERTING_DRIVER_LATCH.lock().take().expect("driver started");
                latch.raise_degraded("BUS_RETRIES", "retrying bus transfer");
                assert_eq!(latch.snapshot()[0].occurrence_count, Some(2));
                latch.clear("BUS_RETRIES");
                let Some(HealthAlert::SelfFault(recovered)) = alerts.next().await else {
                    panic!("expected recovery SelfFault");
                };
                assert!(recovered.conditions.is_none());

                client.stop().await.unwrap();
            },
        );
    }

    struct RawConfig(Vec<u8>);

    impl fuchsia_component_config::Config for RawConfig {
        fn from_bytes(bytes: &[u8]) -> Result<Self, fuchsia_component_config::Error> {
            Ok(Self(bytes.to_vec()))
        }

        fn to_bytes(&self) -> Result<Vec<u8>, fuchsia_component_config::Error> {
            Ok(self.0.clone())
        }

        fn record_inspect(&self, _inspector_node: &fuchsia_inspect::Node) {}
    }

    struct RecordedStartArgs {
        node: Option<crate::Node>,
        config_bytes: Option<Vec<u8>>,
        outgoing_served: bool,
        incoming_open_ok: bool,
        node_name: Option<String>,
        node_token_koid: Option<zx::Koid>,
        properties: Vec<(String, String, crate::PropertyValue)>,
        vmar_koid: zx::Koid,
        has_power_element_args: bool,
        power_element_token_koid: Option<zx::Koid>,
        power_element_runner: Option<ServerEnd<ElementRunner, zx::Channel>>,
    }

    static RECORDED_START_ARGS: Mutex<Option<RecordedStartArgs>> = Mutex::new(None);
    static RECORDED_EMPTY_POWER_ARGS: Mutex<Option<RecordedStartArgs>> = Mutex::new(None);

    fn record_start_args(mut context: DriverContext) -> RecordedStartArgs {
        let node = context.take_node().ok();
        let config_bytes = context.take_config::<RawConfig>().ok().map(|c| c.0);
        let mut outgoing = fuchsia_component::server::ServiceFs::<
            fuchsia_component::server::ServiceObjLocal<'_, ()>,
        >::new_local();
        let outgoing_served = context.serve_outgoing(&mut outgoing).is_ok();
        let (_incoming_client, incoming_server) = zx::Channel::create();
        let incoming_open_ok =
            context.incoming.open("test", fidl_fuchsia_io::Flags::empty(), incoming_server).is_ok();
        let node_name = context.node_name().map(str::to_string);
        let node_token_koid = context.take_node_token().map(|e| e.koid().unwrap());
        let properties = context
            .node_properties()
            .map(|p| (p.parent.to_string(), p.key.to_string(), p.value))
            .collect();
        let vmar_koid = context.vmar().koid().unwrap();
        let has_power_element_args = context.has_power_element_args();
        let power_element_token_koid =
            context.take_power_element_token().map(|e| e.koid().unwrap());
        let power_element_runner = context.take_power_element_runner();
        RecordedStartArgs {
            node,
            config_bytes,
            outgoing_served,
            incoming_open_ok,
            node_name,
            node_token_koid,
            properties,
            vmar_koid,
            has_power_element_args,
            power_element_token_koid,
            power_element_runner,
        }
    }

    struct FullStartArgsDriver;

    impl Driver for FullStartArgsDriver {
        const NAME: &str = "full_start_args_driver";

        async fn start(context: DriverContext) -> Result<Self, DriverError> {
            *RECORDED_START_ARGS.lock() = Some(record_start_args(context));
            Ok(Self)
        }

        async fn stop(self) {}
    }

    struct EmptyPowerArgsDriver;

    impl Driver for EmptyPowerArgsDriver {
        const NAME: &str = "empty_power_args_driver";

        async fn start(context: DriverContext) -> Result<Self, DriverError> {
            *RECORDED_EMPTY_POWER_ARGS.lock() = Some(record_start_args(context));
            Ok(Self)
        }

        async fn stop(self) {}
    }

    fn is_peer_closed(channel: &zx::Channel) -> bool {
        channel
            .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
            .to_result()
            == Ok(zx::Signals::CHANNEL_PEER_CLOSED)
    }

    fn assert_peer_closed(channel: &zx::Channel, label: &str) {
        assert!(is_peer_closed(channel), "{label} peer should be closed");
    }

    #[fuchsia::test(logging = false)]
    async fn test_start_args_wire_extraction_and_handle_drops() {
        // Queue `LogSink.OnInit` before entering `with_driver_server` so
        // `driver_diagnostics_log::initialize` does not block waiting for the server.
        let (log_sink_client, log_sink_server) =
            fidl::endpoints::create_endpoints::<LogSinkMarker>();
        let log_sink_stream = accept_log_sink(log_sink_server);
        let log_sink_client = log_sink_client.into_channel();

        with_driver_server::<FullStartArgsDriver, _, _>(
            "start args wire extraction and handle drops",
            |client, _alerts| async move {
                let (node_client, node_server) = zx::Channel::create();
                let (incoming_client, _incoming_server) = zx::Channel::create();
                let (_outgoing_client, outgoing_server) = zx::Channel::create();
                let config_vmo = zx::Vmo::create(64).unwrap();
                config_vmo.write(b"hello-config", 0).unwrap();
                config_vmo.set_content_size(&12).unwrap();
                let node_token = zx::Event::create();
                let node_token_koid = node_token.koid().unwrap();
                let vmar = fuchsia_runtime::vmar_root_self()
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .unwrap();
                let vmar_koid = vmar.koid().unwrap();

                let (ctrl_client, ctrl_server) = zx::Channel::create();
                let (_runner_client, runner_server) = zx::Channel::create();
                let runner_koid = runner_server.koid().unwrap();
                let power_token = zx::Event::create();
                let power_token_koid = power_token.koid().unwrap();

                let full_args = DriverStartArgs {
                    node: Some(ClientEnd::from_untyped(node_client)),
                    symbols: Some(vec![df_next::NodeSymbol {
                        name: Some("sym".to_string()),
                        address: Some(0x1234),
                        module_name: Some("mod".to_string()),
                    }]),
                    url: Some("fuchsia-pkg://fuchsia.com/test#meta/driver.cm".to_string()),
                    program: Some(fdata_next::Dictionary {
                        entries: Some(vec![fdata_next::DictionaryEntry {
                            key: "binary".to_string(),
                            value: Some(Box::new(fdata_next::DictionaryValue::Str(
                                "driver/test.so".to_string(),
                            ))),
                        }]),
                    }),
                    incoming: Some(vec![fcr_next::ComponentNamespaceEntry {
                        path: Some("/test".to_string()),
                        directory: Some(ClientEnd::from_untyped(incoming_client)),
                    }]),
                    outgoing_dir: Some(ServerEnd::from_untyped(outgoing_server)),
                    config: Some(config_vmo),
                    node_name: Some("full-node".to_string()),
                    node_offers: Some(vec![df_next::Offer::ZirconTransport(
                        decl_next::Offer::Protocol(decl_next::OfferProtocol {
                            source_name: Some("fuchsia.example.Protocol".to_string()),
                            target_name: Some("fuchsia.example.Protocol".to_string()),
                            ..Default::default()
                        }),
                    )]),
                    node_token: Some(node_token),
                    node_properties_2: Some(vec![df_next::NodePropertyEntry2 {
                        name: "default".to_string(),
                        properties: vec![df_next::NodeProperty2 {
                            key: "prop".to_string(),
                            value: df_next::NodePropertyValue::IntValue(42),
                        }],
                    }]),
                    vmar: Some(vmar),
                    power_element_args: Some(df_next::PowerElementArgs {
                        control_client: Some(ClientEnd::from_untyped(ctrl_client)),
                        runner_server: Some(ServerEnd::from_untyped(runner_server)),
                        token: Some(power_token),
                    }),
                    log_sink: Some(ClientEnd::from_untyped(log_sink_client)),
                };

                client.start(full_args).await.unwrap().unwrap();

                // `log_sink` is extracted for driver logging and remains open while running.
                assert!(
                    !log_sink_stream.control_handle().is_closed(),
                    "log_sink peer should stay open while driver is running"
                );
                // Untaken handles must be closed when the wire table is dropped.
                assert_peer_closed(&ctrl_server, "power_element_args.control_client");

                // All kept fields must arrive intact.
                let mut recorded = RECORDED_START_ARGS.lock().take().expect("start recorded");
                assert!(!is_peer_closed(&node_server), "node peer should be open while held");
                assert!(recorded.node.take().is_some());
                assert_peer_closed(&node_server, "node after drop");
                assert_eq!(recorded.config_bytes.as_deref(), Some(b"hello-config".as_slice()));
                assert!(recorded.outgoing_served);
                assert!(recorded.incoming_open_ok);
                assert_eq!(recorded.node_name.as_deref(), Some("full-node"));
                assert_eq!(recorded.node_token_koid, Some(node_token_koid));
                assert_eq!(recorded.properties.len(), 1);
                assert_eq!(recorded.properties[0].0, "default");
                assert_eq!(recorded.properties[0].1, "prop");
                assert_eq!(recorded.properties[0].2.as_int(), Some(42));
                assert_eq!(recorded.vmar_koid, vmar_koid);
                assert!(recorded.has_power_element_args);
                assert_eq!(recorded.power_element_token_koid, Some(power_token_koid));
                assert_eq!(
                    recorded.power_element_runner.as_ref().map(|s| s
                        .as_ref()
                        .into_untyped()
                        .koid()
                        .unwrap()),
                    Some(runner_koid)
                );

                // A duplicate Start exercises `Drop` on every ordinal of the wire tables without
                // extracting fields: every handle must be closed before `BAD_STATE` is observed.
                let (dup_node_client, dup_node_server) = zx::Channel::create();
                let (dup_incoming_client, dup_incoming_server) = zx::Channel::create();
                let (dup_outgoing_client, dup_outgoing_server) = zx::Channel::create();
                let dup_config = zx::Vmo::create(64).unwrap();
                let dup_vmar = fuchsia_runtime::vmar_root_self()
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .unwrap();
                let (dup_ctrl_client, dup_ctrl_server) = zx::Channel::create();
                let (dup_runner_client, dup_runner_server) = zx::Channel::create();
                let (dup_log_client, dup_log_server) = zx::Channel::create();

                let dup_args = DriverStartArgs {
                    node: Some(ClientEnd::from_untyped(dup_node_client)),
                    symbols: Some(vec![df_next::NodeSymbol {
                        name: Some("dup_sym".to_string()),
                        address: Some(0x5678),
                        module_name: Some("dup_mod".to_string()),
                    }]),
                    url: Some("fuchsia-pkg://fuchsia.com/test#meta/dup.cm".to_string()),
                    program: Some(fdata_next::Dictionary {
                        entries: Some(vec![fdata_next::DictionaryEntry {
                            key: "binary".to_string(),
                            value: Some(Box::new(fdata_next::DictionaryValue::Str(
                                "driver/dup.so".to_string(),
                            ))),
                        }]),
                    }),
                    incoming: Some(vec![fcr_next::ComponentNamespaceEntry {
                        path: Some("/dup".to_string()),
                        directory: Some(ClientEnd::from_untyped(dup_incoming_client)),
                    }]),
                    outgoing_dir: Some(ServerEnd::from_untyped(dup_outgoing_server)),
                    config: Some(dup_config),
                    node_name: Some("dup-node".to_string()),
                    node_offers: Some(vec![df_next::Offer::ZirconTransport(
                        decl_next::Offer::Protocol(decl_next::OfferProtocol {
                            source_name: Some("fuchsia.example.Dup".to_string()),
                            target_name: Some("fuchsia.example.Dup".to_string()),
                            ..Default::default()
                        }),
                    )]),
                    node_token: Some(zx::Event::create()),
                    node_properties_2: Some(vec![df_next::NodePropertyEntry2 {
                        name: "default".to_string(),
                        properties: vec![df_next::NodeProperty2 {
                            key: "dup_prop".to_string(),
                            value: df_next::NodePropertyValue::BoolValue(true),
                        }],
                    }]),
                    vmar: Some(dup_vmar),
                    power_element_args: Some(df_next::PowerElementArgs {
                        control_client: Some(ClientEnd::from_untyped(dup_ctrl_client)),
                        runner_server: Some(ServerEnd::from_untyped(dup_runner_server)),
                        token: Some(zx::Event::create()),
                    }),
                    log_sink: Some(ClientEnd::from_untyped(dup_log_client)),
                };
                assert_eq!(client.start(dup_args).await.unwrap(), Err(Status::BAD_STATE));
                assert_peer_closed(&dup_node_server, "dup node");
                assert_peer_closed(&dup_incoming_server, "dup incoming");
                assert_peer_closed(&dup_outgoing_client, "dup outgoing_dir");
                assert_peer_closed(&dup_ctrl_server, "dup control_client");
                assert_peer_closed(&dup_runner_client, "dup runner_server");
                assert_peer_closed(&dup_log_server, "dup log_sink");

                client.stop().await.unwrap();
            },
        );
    }

    #[test]
    fn test_start_args_empty_power_element_args() {
        with_driver_server::<EmptyPowerArgsDriver, _, _>(
            "start args empty power element args",
            |client, _alerts| async move {
                // Present-but-empty `power_element_args` plus an unused non-handle field (`url`)
                // with zero handles in the entire message.
                let args = DriverStartArgs {
                    url: Some("fuchsia-pkg://fuchsia.com/test#meta/driver.cm".to_string()),
                    power_element_args: Some(df_next::PowerElementArgs::default()),
                    ..DriverStartArgs::default()
                };
                client.start(args).await.unwrap().unwrap();

                let recorded = RECORDED_EMPTY_POWER_ARGS.lock().take().expect("start recorded");
                assert!(!recorded.outgoing_served);
                assert!(recorded.has_power_element_args);
                assert!(recorded.power_element_token_koid.is_none());
                assert!(recorded.power_element_runner.is_none());

                client.stop().await.unwrap();
            },
        );
    }

    fn create_test_iob() -> zx::Iob {
        let region_size = u64::from(zx::system_get_page_size());
        let (ep0, _ep1) = zx::Iob::create(
            Default::default(),
            &[zx::IobRegion {
                region_type: zx::IobRegionType::Private {
                    size: region_size,
                    options: Default::default(),
                },
                access: zx::IobAccess::EP0_CAN_MAP_READ | zx::IobAccess::EP0_CAN_MAP_WRITE,
                discipline: zx::IobDiscipline::None,
            }],
        )
        .expect("create test IOBuffer");
        ep0
    }

    fn accept_log_sink(
        server_end: fidl::endpoints::ServerEnd<LogSinkMarker>,
    ) -> LogSinkRequestStream {
        let (stream, control_handle) = server_end.into_stream_and_control_handle();
        control_handle
            .send_on_init(LogSinkOnInitRequest {
                buffer: Some(create_test_iob()),
                ..Default::default()
            })
            .expect("send LogSink.OnInit");
        stream
    }

    /// Opens a sentinel entry on the incoming namespace so tests can synchronize on FIFO
    /// dispatch order after `DriverContext::start_logging` runs.
    struct LogSinkSentinelDriver;

    impl Driver for LogSinkSentinelDriver {
        const NAME: &str = "log_sink_sentinel_driver";

        async fn start(context: DriverContext) -> Result<Self, DriverError> {
            let (_client, server) = zx::Channel::create();
            context
                .incoming
                .open("/svc/sentinel", fidl_fuchsia_io::Flags::PROTOCOL_SERVICE, server)
                .map_err(|_| Status::INTERNAL)?;
            Ok(Self)
        }

        async fn stop(self) {}
    }

    struct StartedLogSinkDriver {
        incoming_log_sink_rx: mpsc::UnboundedReceiver<LogSinkRequestStream>,
        stop_tx: oneshot::Sender<()>,
        driver_thread: std::thread::JoinHandle<()>,
        fs_scope: fuchsia_async::Scope,
    }

    impl StartedLogSinkDriver {
        async fn stop(self) {
            let _ = self.stop_tx.send(());
            self.driver_thread.join().expect("driver thread exits cleanly");
            self.fs_scope.cancel().await;
        }
    }

    /// Starts [`LogSinkSentinelDriver`] on a dedicated thread so the local async executor keeps
    /// serving the incoming namespace while `driver_diagnostics_log::initialize` waits for
    /// `LogSink.OnInit`. Waits until both `Driver.Start` and the sentinel open complete.
    async fn start_log_sink_driver(
        name: &'static str,
        start_args_log_sink: Option<fidl::endpoints::ClientEnd<LogSinkMarker>>,
    ) -> StartedLogSinkDriver {
        let (incoming_log_sink_tx, incoming_log_sink_rx) = mpsc::unbounded();
        let (sentinel_tx, sentinel_rx) = oneshot::channel();
        let sentinel_tx = RefCell::new(Some(sentinel_tx));

        let mut incoming_fs = ServiceFs::new_local();
        incoming_fs.dir("svc").add_service_connector(
            move |server_end: fidl::endpoints::ServerEnd<LogSinkMarker>| {
                let stream = accept_log_sink(server_end);
                let _ = incoming_log_sink_tx.unbounded_send(stream);
            },
        );
        incoming_fs.dir("svc").add_service_at("sentinel", move |_channel| {
            if let Some(tx) = sentinel_tx.borrow_mut().take() {
                let _ = tx.send(());
            }
            None
        });
        let (incoming_client, incoming_server) = zx::Channel::create();
        incoming_fs.serve_connection(incoming_server.into()).unwrap();
        let fs_scope = fuchsia_async::Scope::new_with_name("incoming-log-sink-fs");
        fs_scope.spawn_local(incoming_fs.collect::<()>());

        let (started_tx, started_rx) = oneshot::channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let driver_thread = std::thread::spawn(move || {
            with_driver_server::<LogSinkSentinelDriver, _, _>(name, |client, _alerts| async move {
                let args = DriverStartArgs {
                    incoming: Some(vec![fcr_next::ComponentNamespaceEntry {
                        path: Some("/".to_string()),
                        directory: Some(ClientEnd::from_untyped(incoming_client)),
                    }]),
                    log_sink: start_args_log_sink
                        .map(|client_end| ClientEnd::from_untyped(client_end.into_channel())),
                    ..DriverStartArgs::default()
                };
                client.start(args).await.unwrap().unwrap();
                let _ = started_tx.send(());
                let _ = stop_rx.await;
                client.stop().await.unwrap();
            });
        });

        started_rx.await.expect("driver started");
        // Wait for the sentinel open sent in `Driver::start`, which follows any open issued by
        // `start_logging` on the same incoming directory channel.
        sentinel_rx.await.expect("sentinel opened");

        StartedLogSinkDriver { incoming_log_sink_rx, stop_tx, driver_thread, fs_scope }
    }

    #[fuchsia::test(logging = false)]
    async fn test_start_logging_uses_start_args_log_sink() {
        let (log_sink_client, log_sink_server) =
            fidl::endpoints::create_endpoints::<LogSinkMarker>();
        let mut log_sink_stream = accept_log_sink(log_sink_server);

        let mut started =
            start_log_sink_driver("start logging uses start args log_sink", Some(log_sink_client))
                .await;

        let interest_request = log_sink_stream.next().await;
        let incoming_connections =
            std::iter::from_fn(|| started.incoming_log_sink_rx.try_recv().ok()).count();

        let responder = match interest_request {
            Some(Ok(LogSinkRequest::WaitForInterestChange { responder })) => responder,
            other => {
                started.stop().await;
                panic!(
                    "expected WaitForInterestChange on start_args.log_sink (channel must stay open), \
                     got {other:?}; incoming LogSink connections = {incoming_connections}"
                );
            }
        };
        if incoming_connections != 0 {
            started.stop().await;
            panic!(
                "expected 0 incoming LogSink connections when start_args.log_sink is provided, \
                 got {incoming_connections}"
            );
        }

        started.stop().await;
        // Poll the stream while holding `responder` so we observe peer closure rather than
        // local `ServeInner::shutdown` triggered by dropping an unreplied responder.
        assert!(
            log_sink_stream.next().await.is_none(),
            "start_args.log_sink should close after driver stops"
        );
        drop(responder);
    }

    #[fuchsia::test(logging = false)]
    async fn test_start_logging_falls_back_to_incoming_log_sink() {
        let mut started =
            start_log_sink_driver("start logging falls back to incoming log_sink", None).await;

        let mut incoming_stream = match started.incoming_log_sink_rx.try_recv() {
            Ok(stream) => stream,
            Err(_) => {
                started.stop().await;
                panic!("expected an incoming LogSink connection");
            }
        };
        let responder = match incoming_stream.next().await {
            Some(Ok(LogSinkRequest::WaitForInterestChange { responder })) => responder,
            other => {
                started.stop().await;
                panic!("expected WaitForInterestChange on incoming LogSink, got {other:?}");
            }
        };
        if started.incoming_log_sink_rx.try_recv().is_ok() {
            started.stop().await;
            panic!("expected exactly one incoming LogSink connection");
        }

        started.stop().await;
        // Poll the stream while holding `responder` so we observe peer closure rather than
        // local `ServeInner::shutdown` triggered by dropping an unreplied responder.
        assert!(
            incoming_stream.next().await.is_none(),
            "incoming LogSink should close after driver stops"
        );
        drop(responder);
    }

    #[test]
    fn test_lifecycle_replies_do_not_deadlock_on_peer_close() {
        #[derive(Clone, Copy)]
        enum Case {
            StartOk,
            StartErr,
            DuplicateStart,
            SuspendOk,
            SuspendErr,
            ResumeOk,
            ResumeErr,
            HealthCheckBeforeStart,
        }

        fdf_env::test::with_driver_dispatcher(
            "lifecycle replies peer close",
            |_env, builder| builder,
            |_dut_driver, root_dispatcher| {
                let (raw_tx, raw_rx) = std::sync::mpsc::channel();
                root_dispatcher
                    .post_task_sync(move |_| {
                        // SAFETY: Running on `root_dispatcher`.
                        let ptr = unsafe { fdf_dispatcher_get_current_dispatcher() } as usize;
                        raw_tx.send(ptr).unwrap();
                    })
                    .unwrap();
                // SAFETY: `root_dispatcher` outlives every `DriverServer` created in this closure.
                let root_ref = unsafe {
                    DriverDispatcherRef::from_raw(
                        NonNull::new(raw_rx.recv().unwrap() as *mut _).unwrap(),
                    )
                };
                let always_on_ref = root_ref.always_on_dispatcher();

                // Share one LocalExecutor so the client synchronously queues each request and
                // closes its end before `server_task` reads the request and attempts to reply.
                for case in [
                    Case::StartOk,
                    Case::StartErr,
                    Case::DuplicateStart,
                    Case::SuspendOk,
                    Case::SuspendErr,
                    Case::ResumeOk,
                    Case::ResumeErr,
                    Case::HealthCheckBeforeStart,
                ] {
                    let (server_chan, client_chan) = Channel::<[fidl_next::Chunk]>::create();
                    let root_dispatcher_ref = root_ref.clone();
                    let always_on_loop = always_on_ref.clone();
                    let always_on_async = root_dispatcher.always_on_dispatcher();
                    let mut executor = fuchsia_async::LocalExecutor::default();
                    executor.run_singlethreaded(async move {
                        let server_task = match case {
                            Case::StartErr => {
                                let mut driver_server = DriverServer::<TestDriverAnyhowFailure> {
                                    server_handle: OnceLock::from(server_chan),
                                    root_dispatcher: root_dispatcher_ref,
                                    _driver: PhantomData,
                                };
                                fuchsia_async::Task::local(async move {
                                    driver_server.message_loop(always_on_loop, None).await;
                                })
                            }
                            _ => {
                                let mut driver_server = DriverServer::<TestDriverAnyhowSuccess> {
                                    server_handle: OnceLock::from(server_chan),
                                    root_dispatcher: root_dispatcher_ref,
                                    _driver: PhantomData,
                                };
                                fuchsia_async::Task::local(async move {
                                    driver_server.message_loop(always_on_loop, None).await;
                                })
                            }
                        };
                        let client_end: ClientEnd<DriverProtocol, Transport> =
                            ClientEnd::from_untyped(DriverChannel::new_with_dispatcher(
                                always_on_async.clone(),
                                client_chan,
                            ));
                        let client_dispatcher = ClientDispatcher::new(client_end);
                        let client = client_dispatcher.client();
                        let mut client_run = Box::pin(client_dispatcher.run(DriverClient));

                        if matches!(case, Case::DuplicateStart | Case::SuspendOk | Case::ResumeOk) {
                            let futures::future::Either::Left((start_res, _)) =
                                futures::future::select(
                                    std::pin::pin!(client.start(DriverStartArgs::default())),
                                    &mut client_run,
                                )
                                .await
                            else {
                                panic!("client exited before Start completed");
                            };
                            start_res.unwrap().unwrap();
                        }

                        match case {
                            Case::StartOk | Case::StartErr | Case::DuplicateStart => {
                                drop(
                                    client
                                        .start(DriverStartArgs::default())
                                        .send()
                                        .send_immediately()
                                        .unwrap(),
                                );
                            }
                            Case::SuspendOk | Case::SuspendErr => {
                                drop(client.suspend().send().send_immediately().unwrap());
                            }
                            Case::ResumeOk | Case::ResumeErr => {
                                drop(
                                    client
                                        .resume(None::<zx::EventPair>)
                                        .send()
                                        .send_immediately()
                                        .unwrap(),
                                );
                            }
                            Case::HealthCheckBeforeStart => {
                                drop(
                                    client
                                        .health_check(HealthCheckRequest::Ping)
                                        .send()
                                        .send_immediately()
                                        .unwrap(),
                                );
                            }
                        }
                        drop(client);
                        drop(client_run);

                        // Drain async read-wait cancellation so `client_chan` is closed before
                        // `server_task` runs and attempts to reply.
                        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
                        always_on_async.post_task_sync(move |_| _ = closed_tx.send(())).unwrap();
                        closed_rx.recv().unwrap();

                        server_task.await;
                    });
                }
            },
        );
    }
}
