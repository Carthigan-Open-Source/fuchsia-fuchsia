// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::macros::{DriverRegistration, make_driver_registration};
use crate::server::{DriverServer, TestTask};
use crate::testing::get_driver_from_token;
use crate::testing::harness::TestHarness;
use crate::testing::node::NodeHandle;
use crate::{Driver, Incoming};
use fdf::{AsAsyncDispatcherRef, AsyncDispatcher, DispatcherBuilder, OnDispatcher};
use fdf_env::Environment;
use fdf_fidl::DriverChannel;
use fidl_next::{Client as NextClient, ClientDispatcher, ClientEnd as NextClientEnd};
use fidl_next_fuchsia_driver_framework::{
    Driver as NextDriver, DriverClientHandler, DriverStartArgs, HealthAlert, HealthCheckError,
    HealthCheckRequest, HealthCheckResponse, driver,
};
use fuchsia_async as fasync;
use futures::channel::oneshot;
use std::marker::PhantomData;
use std::sync::{Arc, mpsc};
use zx::Status;

/// This manages the driver under test's lifecycle.
pub struct DriverUnderTest<'a, D> {
    driver_outgoing: Incoming,
    driver: Option<fdf_env::Driver<u32>>,
    dispatcher: AsyncDispatcher,
    registration: DriverRegistration,
    token: usize,
    /// Sends [`TestTask`]s to the driver's lifecycle server, see [`Self::run_on_driver`].
    test_tasks_tx: futures::channel::mpsc::UnboundedSender<TestTask<D>>,
    client: NextClient<NextDriver, DriverChannel>,
    alert_rx: futures::channel::mpsc::Receiver<HealthAlert>,
    client_exit_rx: Option<mpsc::Receiver<()>>,
    started: bool,
    harness: &'a mut TestHarness<D>,
    node_id: usize,
    _d: PhantomData<D>,
}

/// Collects the `OnHealthAlert` events the driver under test emits.
#[derive(Debug)]
struct DutClientHandler {
    alert_tx: futures::channel::mpsc::Sender<HealthAlert>,
}

impl DriverClientHandler for DutClientHandler {
    async fn on_health_alert(
        &mut self,
        request: fidl_next::Request<driver::OnHealthAlert, DriverChannel>,
    ) {
        // Tests that never read alerts must not stall the driver; drop on overflow.
        let _ = self.alert_tx.try_send(request.payload().alert);
    }
}

impl<D> Drop for DriverUnderTest<'_, D> {
    fn drop(&mut self) {
        if !self.started {
            self.client_exit_rx.take().expect("exit rx").recv().unwrap();
        }
        assert!(
            self.client_exit_rx.is_none(),
            "DriverUnderTest's stop_driver must be called before letting it go out of scope."
        );

        let (shutdown_tx, shutdown_rx) = mpsc::channel();
        let destroy_fn = self.registration.v1.destroy.unwrap();
        let driver_token = self.token;
        self.driver.take().expect("driver").shutdown(move |driver_ref| {
            // SAFETY: we created this through Box::into_raw below inside of new.
            let driver_value = unsafe { Box::from_raw(driver_ref.0 as *mut u32) };
            assert_eq!(*driver_value, 0x1337);

            // SAFETY: We ensures that the client_exit_rx has been called, which means that
            // the handle from initialize is dropped.
            unsafe {
                destroy_fn(driver_token as *mut _);
            }

            shutdown_tx.send(()).unwrap();
        });

        shutdown_rx.recv().unwrap();
    }
}

impl<'a, D: Driver> DriverUnderTest<'a, D> {
    pub(crate) async fn new(
        harness: &'a mut TestHarness<D>,
        fdf_env_environment: Arc<Environment>,
        driver_outgoing: Incoming,
        node_id: usize,
    ) -> Self {
        // Leak this to a raw, we will reconstitue a Box inside drop.
        let driver_value_ptr = Box::into_raw(Box::new(0x1337_u32));

        let driver = fdf_env_environment.new_driver(driver_value_ptr);
        let dispatcher_builder = DispatcherBuilder::new()
            .name("driver_under_test")
            .shutdown_observer(move |dispatcher| {
                // We verify that the dispatcher has no tasks left queued in it,
                // just because this is testing code.
                assert!(
                    !fdf_env_environment
                        .dispatcher_has_queued_tasks(dispatcher.as_dispatcher_ref())
                );
            });

        let registration = make_driver_registration::<D>();
        let dispatcher =
            AsyncDispatcher::new(&driver.new_dispatcher(dispatcher_builder).unwrap().release());
        let (server_chan, client_chan) = fdf::Channel::<[fidl_next::Chunk]>::create();
        let channel_handle = server_chan.into_driver_handle().into_raw().get();
        let (client_exit_tx, client_exit_rx) = mpsc::channel();
        let (alert_tx, alert_rx) = futures::channel::mpsc::channel(64);
        let (token_tx, token_rx) = oneshot::channel();
        let (test_tasks_tx, test_tasks_rx) = futures::channel::mpsc::unbounded();
        dispatcher
            .post_task_sync(move |status| {
                assert_eq!(status, Ok(()));
                // SAFETY: We know it's safe to call initialize from the initial dispatcher and we
                // know channel_handle is non-zero.
                let token = unsafe {
                    DriverServer::<D>::initialize_for_testing(channel_handle, test_tasks_rx)
                };
                token_tx.send(token.addr()).unwrap();
            })
            .unwrap();
        let token = token_rx.await.unwrap();

        let client_end: NextClientEnd<NextDriver, DriverChannel> =
            NextClientEnd::from_untyped(DriverChannel::new(client_chan));
        let client_dispatcher = ClientDispatcher::new(client_end);
        let client = client_dispatcher.client();
        dispatcher.spawn(async move {
            // We have to manually run the client indefinitely until it returns a PEER_CLOSED.
            // At that point the driver has closed its server which signifies it has
            // completed its stop or has failed to start.
            client_dispatcher.run(DutClientHandler { alert_tx }).await.unwrap_err();
            client_exit_tx.send(()).unwrap();
        });

        Self {
            driver_outgoing,
            driver: Some(driver),
            dispatcher,
            registration,
            token,
            test_tasks_tx,
            client,
            alert_rx,
            client_exit_rx: Some(client_exit_rx),
            started: false,
            harness,
            node_id,
            _d: PhantomData,
        }
    }

    pub(crate) async fn start_driver(&mut self, start_args: DriverStartArgs) -> Result<(), Status> {
        self.client.start(start_args).await.expect("start call success")?;
        self.started = true;
        Ok(())
    }

    /// Allows the test to connect to capabilities that are provided by the driver through its
    /// outgoing namespace.
    pub fn driver_outgoing(&self) -> &Incoming {
        &self.driver_outgoing
    }

    /// Returns a reference to the driver instance.
    ///
    /// The driver runs on its own thread, so this requires `D: Sync`. Prefer
    /// [`Self::run_on_driver`], which does not.
    pub fn get_driver(&self) -> Option<&'_ D>
    where
        D: Sync,
    {
        unsafe {
            // SAFETY: We know that the driver_token is valid and that the driver is of type T.
            get_driver_from_token(self.token)
        }
    }

    /// Runs `task` against the driver on the driver's own thread and returns its result.
    ///
    /// The driver lives on a single-threaded executor of its own, so tests cannot reach into it
    /// directly. Instead, `task` is sent to that executor and called with a reference to the
    /// driver, and its output is sent back. Neither the driver nor the future returned by `task`
    /// need to be `Send` or `Sync`; only `task` itself and its output cross threads.
    ///
    /// `task` runs as its own task on the driver's executor, interleaved with the driver's other
    /// tasks: it does not get exclusive access to the driver while it awaits. Like health checks,
    /// it is cancelled before [`Driver::stop`] is called, so it never runs concurrently with or
    /// after `stop`.
    ///
    /// To inspect driver state from the test, either make assertions inside `task` or return
    /// `Send` values from it, such as plain data, `Arc` clones, or an `Inspector` clone.
    ///
    /// To exercise the driver's lifecycle hooks, prefer [`Self::suspend_driver`],
    /// [`Self::resume_driver`] and [`Self::health_check`], which go through the driver framework
    /// protocol the way the driver host does, over calling the [`Driver`] methods directly.
    ///
    /// # Panics
    ///
    /// Panics if the driver has not been started, or if it is stopped before `task` completes.
    /// A panic inside `task` happens on the driver's thread.
    pub async fn run_on_driver<R, F>(&self, task: F) -> R
    where
        F: AsyncFnOnce(&D) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (result_tx, result_rx) = oneshot::channel();
        let task: TestTask<D> = Box::new(move |driver| {
            Box::pin(async move {
                let _ = result_tx.send(task(&driver).await);
            })
        });
        assert!(self.started, "run_on_driver called before the driver was started");
        // If the driver's message loop has exited, the task is dropped and `result_rx` fails.
        let _ = self.test_tasks_tx.unbounded_send(task);
        result_rx.await.expect("the driver stopped before the task completed")
    }

    /// Gets the driver's initial dispatcher.
    pub fn dispatcher(&self) -> AsyncDispatcher {
        self.dispatcher.clone()
    }

    /// Gets the TestNode that the driver-under-test is bound to.
    pub fn node(&self) -> NodeHandle {
        NodeHandle::new(self.harness.node_manager(), self.node_id)
    }

    /// Get a reference to the harness that started the driver.
    pub fn harness(&self) -> &'_ TestHarness<D> {
        self.harness
    }

    /// Sends a `Suspend` request over the driver channel to the driver under test, as the driver
    /// host would, and returns the driver's reply.
    ///
    /// This calls [`Driver::system_suspend`] through the lifecycle server. Unlike the driver host,
    /// it does not suspend the driver's dispatchers.
    pub async fn suspend_driver(&self) -> Result<(), Status> {
        self.client.suspend().await.expect("suspend FIDL call success")
    }

    /// Sends a `Resume` request over the driver channel to the driver under test, as the driver
    /// host would, and returns the driver's reply.
    ///
    /// This calls [`Driver::system_resume`] through the lifecycle server with `lease` as the wake
    /// lease.
    pub async fn resume_driver(&self, lease: Option<zx::EventPair>) -> Result<(), Status> {
        self.client.resume(lease).await.expect("resume FIDL call success")
    }

    /// Sends a `HealthCheck` request over the driver channel to the driver under test, as the
    /// driver host would, and returns the driver's reply.
    pub async fn health_check(
        &self,
        request: HealthCheckRequest,
    ) -> Result<HealthCheckResponse, HealthCheckError> {
        self.client.health_check(request).await.expect("health_check FIDL call success")
    }

    /// Waits for the next `OnHealthAlert` event emitted by the driver under test. Returns `None`
    /// once the driver has closed its channel.
    pub async fn next_health_alert(&mut self) -> Option<HealthAlert> {
        futures::StreamExt::next(&mut self.alert_rx).await
    }

    /// Polls for an already-queued `OnHealthAlert` event without waiting. Returns `None` if no
    /// alert is currently queued or if the channel has closed.
    pub fn try_next_health_alert(&mut self) -> Option<HealthAlert> {
        self.alert_rx.try_recv().ok()
    }

    /// Stop the driver.
    pub async fn stop_driver(mut self) {
        // We should only send a stop request if the driver started successfully.
        if self.started {
            // Sometimes the channel closes earlier than we get the stop result.
            let _stop_res = self.client.stop().await;
            let client_exit_rx = self.client_exit_rx.take().expect("exit rx");
            fasync::unblock(move || client_exit_rx.recv().unwrap()).await;
        }
    }
}
