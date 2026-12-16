// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{DriverPowerState, PowerElementHandles, PowerElementState};
use crate::driver::{Driver, DriverClient};
use crate::utils::basename;
use fdf::OnDispatcher;
use fidl::endpoints::ServerEnd;
use fidl_fuchsia_power_broker::{
    ElementRunnerMarker, ElementRunnerRequest, LeaseDependency, LeaseSchema,
};
use futures::TryStreamExt;
use futures::channel::oneshot;
use std::sync::Arc;

const MAX_LEASE_NAME_LEN: usize = 64;

pub fn prepare_stop(driver: &Arc<Driver>, resume_sender: oneshot::Sender<()>) {
    // Note: We first have to completely resume the driver
    // (if its suspended) before we can stop the driver.
    let state = {
        let mut inner = driver.inner.lock();
        inner.stop_requested = true;
        inner.power_state
    };
    match state {
        DriverPowerState::Suspended | DriverPowerState::SuspendRequested => {
            driver.inner.lock().resume_sender = Some(resume_sender);
            driver.request_power_lease();
            {
                let mut inner = driver.inner.lock();
                inner.stop_lease = inner.active_lease.take();
            }
        }
        DriverPowerState::ResumeRequested => {
            driver.inner.lock().resume_sender = Some(resume_sender);
        }
        DriverPowerState::Resumed => {
            // Nothing to do here if the driver is already in a Resumed state.
        }
    };
}

pub fn start_power_element_runner(
    driver: &Arc<Driver>,
    client: DriverClient,
    scope: &fuchsia_async::Scope,
) {
    let mut inner = driver.inner.lock();
    if let PowerElementState::RuntimeControlled(PowerElementHandles { runner, .. }) =
        &mut inner.power_element
    {
        // Runtime-controlled power element: Deeply integrated with the driver and the
        // driver runtime. Element changes propagate through to the driver runtime to
        // manage task dispatching, and call a lifecycle hook on the driver to manage
        // the state of the hardware.
        inner.power_element_runner_task =
            Some(driver.spawn_power_element_runner(runner.take().expect("runner"), client, scope));
        drop(inner);

        let weak_self = Arc::downgrade(driver);
        let resume_requester = fdf_env::ResumeRequester::new(move || {
            if let Some(driver) = weak_self.upgrade() {
                driver.request_power_lease();
                Ok(())
            } else {
                Err(zx::Status::PEER_CLOSED)
            }
        });

        let registration = driver
            .runtime_handle
            .lock()
            .as_ref()
            .expect("driver must have a runtime handle")
            .register_resume_requester(resume_requester);
        driver.inner.lock().resume_requester = Some(registration);
    }
}

impl Driver {
    /// This function is called when the driver needs to be taken out of the suspended state.
    /// This is only supported when the power element is in `RuntimeControlled` state. This
    /// returns immediately and the work is done asynchronously. Eventually a `SetLevel(1)`
    /// request will arrive via the `ElementRunner` protocol where the driver will resume.
    ///
    /// If the power element is not in `RuntimeControlled` state, or the driver is already resuming
    /// or resumed, this function will do nothing.
    fn request_power_lease(self: &Arc<Self>) {
        let self_clone = self.clone();
        let remote_token;
        let dispatcher;
        {
            let mut inner = self.inner.lock();
            let PowerElementState::RuntimeControlled(..) = &inner.power_element else {
                return;
            };

            // The driver runtime calls this for every wake vector that fires while the driver's
            // dispatchers are suspended, and they stay suspended until the driver's resume hook
            // has returned. The lease is handed to that hook, so one taken after the hook was
            // called would never be dropped and would keep the power element on for good.
            match inner.power_state {
                DriverPowerState::SuspendRequested | DriverPowerState::Suspended => {}
                // The driver is already on its way up (or, if this call raced with the end of
                // the resume, already there) and runs its pending wake vector callbacks as soon
                // as its dispatchers resume.
                DriverPowerState::ResumeRequested | DriverPowerState::Resumed => return,
            }

            let (local_token, remote) = zx::EventPair::create();
            inner.active_lease = Some(local_token);
            remote_token = remote;
            dispatcher = inner
                .always_on_dispatcher
                .as_ref()
                .expect("dispatcher should always be valid")
                .as_async_dispatcher();
        }

        // This spawns the request to acquire a power lease to run under the driver dispatcher
        // asynchronously.
        dispatcher.spawn(async move {
            self_clone.acquire_power_lease(remote_token).await;
        });
    }

    async fn acquire_power_lease(&self, remote_token: zx::EventPair) {
        let (element_token, topology) = {
            let inner = self.inner.lock();
            let PowerElementState::RuntimeControlled(PowerElementHandles {
                element_token,
                topology,
                ..
            }) = &inner.power_element
            else {
                return;
            };
            let element_token = element_token
                .duplicate_handle(fidl::Rights::SAME_RIGHTS)
                .expect("Failed to duplicate token");
            let topology = topology.clone();
            (element_token, topology)
        };

        // Lease name limit is 64.
        let mut lease_name = format!("{}:{}", self.node_name, basename(&self.url));
        if lease_name.len() > MAX_LEASE_NAME_LEN {
            let cut = lease_name.floor_char_boundary(MAX_LEASE_NAME_LEN);
            lease_name.truncate(cut);
        }

        let lease_schema = LeaseSchema {
            lease_token: Some(remote_token),
            lease_name: Some(lease_name),
            dependencies: Some(vec![LeaseDependency {
                requires_token: Some(element_token),
                requires_level: Some(1),
                ..Default::default()
            }]),
            should_return_pending_lease: Some(true),
            ..Default::default()
        };

        if let Some(topology) = topology {
            match topology.lease(lease_schema).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    log::error!("Failed to request lease: {e:?}");
                    self.signal_shutdown_fallbacks();
                }
                Err(e) => {
                    log::error!("FIDL error requesting lease: {e:?}");
                    self.signal_shutdown_fallbacks();
                }
            }
        } else {
            log::error!("Topology proxy not available");
            self.signal_shutdown_fallbacks();
        }
    }

    // Signals our local oneshots in case of a failure communicating
    // with the power broker to unblock driver shutdown.
    fn signal_shutdown_fallbacks(&self) {
        let mut inner = self.inner.lock();
        if let Some(sender) = inner.resume_sender.take() {
            sender.send(()).ok();
        }
        if let Some(sender) = inner.internal_stop_tx.take() {
            sender.send(()).ok();
        }
    }

    async fn handle_suspend_transition(self: &Arc<Self>, client: &DriverClient) -> Result<(), ()> {
        {
            let mut inner = self.inner.lock();

            // Fail the transition, which closes the runner instead of answering, once the driver
            // has been asked to stop. The driver may need its dispatchers to stop, and nothing
            // would resume it again. Not answering leaves the power element, and so what it
            // depends on, at its current level until the element goes away with the driver.
            if inner.stop_requested {
                log::info!("Not suspending {} because it was asked to stop", self.url);
                return Err(());
            }

            inner.power_state = DriverPowerState::SuspendRequested;
        }
        if self.suspend_driver(client).await.is_err() {
            self.signal_shutdown_fallbacks();
            return Err(());
        }
        {
            let mut inner = self.inner.lock();
            inner.power_state = DriverPowerState::Suspended;
        }
        Ok(())
    }

    async fn handle_resume_transition(self: &Arc<Self>, client: &DriverClient) -> Result<(), ()> {
        let lease = {
            let mut inner = self.inner.lock();

            // Skip resume transition if the driver is already resumed or resume requested.
            if inner.power_state == DriverPowerState::Resumed
                || inner.power_state == DriverPowerState::ResumeRequested
            {
                return Ok(());
            }

            inner.power_state = DriverPowerState::ResumeRequested;
            inner.active_lease.take()
        };

        if self.resume_driver(client, lease).await.is_err() {
            self.signal_shutdown_fallbacks();
            return Err(());
        }

        {
            let mut inner = self.inner.lock();
            inner.power_state = DriverPowerState::Resumed;
            if let Some(sender) = inner.resume_sender.take() {
                sender.send(()).ok();
            }
        }
        Ok(())
    }

    fn spawn_power_element_runner(
        self: &Arc<Self>,
        runner_channel: ServerEnd<ElementRunnerMarker>,
        client: DriverClient,
        scope: &fuchsia_async::Scope,
    ) -> fuchsia_async::Task<()> {
        let mut element_runner_req_stream = runner_channel.into_stream();
        let weak_self = Arc::downgrade(self);
        scope
            .spawn_local(async move {
                while let Ok(Some(ElementRunnerRequest::SetLevel { level, responder })) =
                    element_runner_req_stream.try_next().await
                {
                    let Some(driver) = weak_self.upgrade() else {
                        log::warn!("spawn_power_element_runner: driver was freed");
                        break;
                    };

                    // TODO(https://fxbug.dev/515015623): Use enums instead of 0/1.
                    if level == 0 {
                        if driver.handle_suspend_transition(&client).await.is_err() {
                            break;
                        }
                        if let Err(e) = responder.send() {
                            log::warn!(
                                "spawn_power_element_runner: failed to send SetLevel(0) response: \
                                 {:?}",
                                e
                            );
                        }
                    } else {
                        if level != 1 {
                            log::error!(
                                "Invalid power element level (treating as resume): {}",
                                level
                            );
                        }
                        if driver.handle_resume_transition(&client).await.is_err() {
                            break;
                        }
                        if let Err(e) = responder.send() {
                            log::warn!(
                                "spawn_power_element_runner: failed to send SetLevel({}) response: \
                                 {:?}",
                                level,
                                e
                            );
                        }
                    }
                }
            })
            .into()
    }

    async fn suspend_driver(self: &Arc<Self>, client: &DriverClient) -> Result<(), ()> {
        // Suspending a driver involves two steps:
        // 1: Suspend the driver from the perspective of the driver runtime. This will put the
        // dispatchers into the suspended state ensuring no more work will be performed for them.
        // 2: Send the suspend call to the driver via the Driver protocol. This will give the
        // driver the opportunity to suspend its hardware. This runs on the always-on dispatcher
        // so it bypasses the suspend we do in step 1.

        let (completer_sender, completer_receiver) = oneshot::channel();
        let completer = fdf_env::SuspendCompleter::new(move || {
            completer_sender.send(()).ok();
        });

        self.runtime_handle
            .lock()
            .as_ref()
            .expect("driver must have a runtime handle")
            .driver_suspend(completer);

        match completer_receiver.await {
            Ok(()) => match client.suspend().await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => {
                    log::error!("Driver suspend application error for {}: {:?}", self.url, e,);
                    Err(())
                }
                Err(e) => {
                    log::error!("Driver suspend FIDL error for {}: {:?}", self.url, e);
                    Err(())
                }
            },
            Err(_) => {
                log::error!("Failed to receive suspend completion for {}", self.url);
                Err(())
            }
        }
    }

    async fn resume_driver(
        self: &Arc<Self>,
        client: &DriverClient,
        lease: Option<zx::EventPair>,
    ) -> Result<(), ()> {
        // Resuming a driver involves two steps:
        // 1: Send the resume call to the driver via the Driver protocol. This will give the
        // driver the opportunity to resume its hardware. This runs on the always-on dispatcher
        // so it bypasses the suspend we do in step 1 of suspend_driver.
        // 2: Resume the driver from the perspective of the driver runtime. This will put the
        // dispatchers into the running state ensuring that work is once again processed.
        match client.resume(lease).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                log::error!("Driver resume application error for {}: {:?}", self.url, e);
                return Err(());
            }
            Err(e) => {
                log::error!("Driver resume FIDL error for {}: {:?}", self.url, e);
                return Err(());
            }
        }

        self.runtime_handle
            .lock()
            .as_ref()
            .expect("driver must have a runtime handle")
            .driver_resume();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::tests::{
        create_driver_client, create_test_driver, create_unanswered_driver_client,
        shutdown_test_driver,
    };
    use fdf::{OnDriverDispatcher, WakeVectorRegistration};
    use fuchsia_sync::Mutex;
    use futures::FutureExt;
    use libasync::OnSignals;
    use std::pin::Pin;
    use std::sync::mpsc;
    use std::task::{Context, Wake, Waker};

    /// A waker that blocks the thread that wakes it until it is released.
    struct BlockingWaker {
        entered: Mutex<Option<oneshot::Sender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl Wake for BlockingWaker {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let Some(entered) = self.entered.lock().take() else {
                return;
            };
            let _ = entered.send(());
            // This returns once the waker is released or the release sender is dropped.
            let _ = self.release.lock().recv();
        }
    }

    /// A wake vector callback that keeps executing on a driver dispatcher until it is released.
    struct InFlightWakeVector<'a> {
        release: mpsc::Sender<()>,
        _wait: OnSignals<&'a zx::Event>,
        _registration: WakeVectorRegistration,
    }

    impl InFlightWakeVector<'_> {
        /// Lets the wake vector callback return.
        fn release(self) {
            self.release.send(()).expect("wake vector callback is gone");
        }
    }

    /// Registers `event` as a wake vector of `dispatcher`, waits on it on `dispatcher` and
    /// signals it. Returns once the callback of the wait is executing, which it keeps doing until
    /// it is released.
    async fn start_wake_vector_callback<'a>(
        dispatcher: &fdf::AsyncDispatcher,
        event: &'a zx::Event,
    ) -> InFlightWakeVector<'a> {
        let registration = dispatcher.register_wake_vector(event, zx::Signals::USER_0).unwrap();
        let (entered_sender, entered_receiver) = oneshot::channel();
        let (release, release_receiver) = mpsc::channel();
        let waker = Waker::from(Arc::new(BlockingWaker {
            entered: Mutex::new(Some(entered_sender)),
            release: Mutex::new(release_receiver),
        }));
        // The callback of the wait wakes `waker`, which blocks it.
        let mut wait = OnSignals::new_on(dispatcher.clone(), event, zx::Signals::USER_0);
        assert!(Pin::new(&mut wait).poll(&mut Context::from_waker(&waker)).is_pending());
        event.signal(zx::Signals::empty(), zx::Signals::USER_0).unwrap();
        entered_receiver.await.expect("wake vector callback did not run");
        InFlightWakeVector { release, _wait: wait, _registration: registration }
    }

    // When a driver is suspended while one of its wake vector callbacks is executing, the driver
    // runtime calls the resume requester from within `fdf_env_driver_suspend`. That must neither
    // deadlock nor be lost.
    #[fuchsia::test]
    async fn suspend_with_wake_vector_in_flight_requests_power_lease() {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, mut power_broker) = create_test_driver(&env);
        let client = create_driver_client(&driver);
        let scope = fuchsia_async::Scope::new();
        start_power_element_runner(&driver, client.clone(), &scope);

        let dispatcher = driver.inner.lock().dispatcher.as_ref().unwrap().as_async_dispatcher();
        let event = zx::Event::create();
        let wake_vector = start_wake_vector_callback(&dispatcher, &event).await;

        // Suspending the runtime only completes once the wake vector callback returns, so this
        // stays pending. It is dropped there since nothing serves the driver protocol, which is
        // what it would use next.
        assert!(driver.handle_suspend_transition(&client).now_or_never().is_none());

        wake_vector.release();
        let lease = power_broker.expect_lease().await;
        assert_eq!(lease.lease_name.as_deref(), Some("test-node:test-driver.cm"));
        assert!(driver.inner.lock().active_lease.is_some());

        shutdown_test_driver(driver, scope).await;
    }

    // When the resume requester is registered while the driver is suspended and one of its wake
    // vector callbacks is executing, the driver runtime calls the requester from within
    // `fdf_env_register_resume_requester`. That must neither deadlock nor be lost.
    #[fuchsia::test]
    async fn start_power_element_runner_while_suspended_with_wake_vector_in_flight() {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, mut power_broker) = create_test_driver(&env);
        let client = create_driver_client(&driver);

        let dispatcher = driver.inner.lock().dispatcher.as_ref().unwrap().as_async_dispatcher();
        let event = zx::Event::create();
        let wake_vector = start_wake_vector_callback(&dispatcher, &event).await;

        // No resume requester is registered yet, so the driver runtime can't request a resume.
        assert!(driver.handle_suspend_transition(&client).now_or_never().is_none());

        let scope = fuchsia_async::Scope::new();
        start_power_element_runner(&driver, client, &scope);

        wake_vector.release();
        power_broker.expect_lease().await;
        assert!(driver.inner.lock().active_lease.is_some());

        shutdown_test_driver(driver, scope).await;
    }

    // The driver runtime keeps the dispatchers of a driver suspended until its resume hook has
    // returned, so a wake vector that fires while the hook runs makes the runtime request another
    // resume. The lease is only ever handed to the resume hook, so one taken for such a request
    // would never be dropped.
    #[fuchsia::test]
    async fn wake_vector_during_resume_does_not_take_power_lease() {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, _power_broker) = create_test_driver(&env);
        let (client, _unanswered) = create_unanswered_driver_client(&driver);

        let dispatcher = driver.inner.lock().dispatcher.as_ref().unwrap().as_async_dispatcher();
        let event = zx::Event::create();
        let wake_vector = start_wake_vector_callback(&dispatcher, &event).await;

        // No resume requester is registered yet, so the driver runtime can't request a resume.
        assert!(driver.handle_suspend_transition(&client).now_or_never().is_none());

        // The resume hook never returns, so the runtime stays suspended.
        assert!(driver.handle_resume_transition(&client).now_or_never().is_none());
        assert_eq!(driver.inner.lock().power_state, DriverPowerState::ResumeRequested);

        // The driver runtime calls the requester from within `fdf_env_register_resume_requester`
        // because of the wake vector callback that is still executing.
        let scope = fuchsia_async::Scope::new();
        start_power_element_runner(&driver, client, &scope);
        assert!(driver.inner.lock().active_lease.is_none());

        wake_vector.release();
        shutdown_test_driver(driver, scope).await;
    }

    // `request_power_lease` can also be called after the driver has resumed, since the driver
    // runtime doesn't hold its lock while it requests a resume.
    #[fuchsia::test]
    async fn request_power_lease_only_takes_lease_before_resume_starts() {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, mut power_broker) = create_test_driver(&env);

        for state in [DriverPowerState::ResumeRequested, DriverPowerState::Resumed] {
            driver.inner.lock().power_state = state;
            driver.request_power_lease();
            assert!(driver.inner.lock().active_lease.is_none(), "took a lease while {state:?}");
        }

        // Before the resume hook is called, the lease is what resumes the driver.
        for state in [DriverPowerState::SuspendRequested, DriverPowerState::Suspended] {
            driver.inner.lock().power_state = state;
            driver.request_power_lease();
            power_broker.expect_lease().await;
            // Clear the lease so that the next state can't pass on this one.
            let lease = driver.inner.lock().active_lease.take();
            assert!(lease.is_some(), "took no lease while {state:?}");
        }

        shutdown_test_driver(driver, fuchsia_async::Scope::new()).await;
    }

    // A driver that was asked to stop may need its dispatchers to do so, so it must not be
    // suspended anymore.
    #[fuchsia::test]
    async fn driver_is_not_suspended_after_stop_request() {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, power_broker) = create_test_driver(&env);
        let client = create_driver_client(&driver);
        let scope = fuchsia_async::Scope::new();
        start_power_element_runner(&driver, client, &scope);

        let (resume_sender, _resume_receiver) = oneshot::channel();
        assert!(Driver::handle_stop_request(Arc::downgrade(&driver), resume_sender));

        // The runner closes its channel instead of answering, which leaves the power element at
        // its current level.
        assert!(power_broker.runner.set_level(0).await.is_err());
        assert_eq!(driver.inner.lock().power_state, DriverPowerState::Resumed);

        // The dispatchers of the driver still run.
        let dispatcher = driver.inner.lock().dispatcher.as_ref().unwrap().as_async_dispatcher();
        let (ran_sender, ran_receiver) = oneshot::channel();
        dispatcher.spawn(async move {
            let _ = ran_sender.send(());
        });
        ran_receiver.await.expect("task did not run");

        shutdown_test_driver(driver, scope).await;
    }
}
