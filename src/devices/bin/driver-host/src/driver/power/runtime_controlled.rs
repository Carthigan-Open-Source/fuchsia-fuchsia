// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{DriverPowerState, PowerElementHandles, PowerElementState, PowerHookState};
use crate::driver::{Driver, DriverClient, DriverInner};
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

struct PendingPowerLease {
    local_token: zx::EventPair,
    remote_token: zx::EventPair,
    dispatcher: fdf::AsyncDispatcher,
}

struct PowerHookGuard<'a>(&'a Driver);

impl Drop for PowerHookGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.0.inner.lock();
        if inner.power_hook_state == PowerHookState::InFlight {
            inner.power_hook_state = PowerHookState::Idle;
        }
    }
}

pub fn prepare_stop(driver: &Arc<Driver>, resume_sender: oneshot::Sender<()>) {
    // Note: We first have to completely resume the driver
    // (if its suspended) before we can stop the driver.
    let mut inner = driver.inner.lock();
    inner.stop_requested = true;
    if inner.internal_stop_signaled {
        // A power transition or lease request already failed and signaled an internal
        // stop; drop `resume_sender` so the termination watcher proceeds directly to
        // resuming dispatchers and stopping the driver instead of waiting on an exited
        // runner.
        return;
    }
    match inner.power_state {
        DriverPowerState::Resumed => return,
        DriverPowerState::ResumeRequested => {
            inner.resume_sender = Some(resume_sender);
            return;
        }
        DriverPowerState::Suspended | DriverPowerState::SuspendRequested => {}
    }

    let Some(lease) = Driver::take_power_lease_locked(&mut inner) else {
        return;
    };
    inner.resume_sender = Some(resume_sender);
    inner.stop_lease = Some(lease.local_token);
    drop(inner);

    driver.spawn_power_lease(lease.dispatcher, lease.remote_token);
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
    /// Creates a power lease token pair and grabs the always-on dispatcher while `inner` is
    /// already locked, returning `None` if the driver does not use a runtime-controlled power
    /// element or is already resuming/resumed.
    fn take_power_lease_locked(inner: &mut DriverInner) -> Option<PendingPowerLease> {
        let PowerElementState::RuntimeControlled(..) = &inner.power_element else {
            return None;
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
            DriverPowerState::ResumeRequested | DriverPowerState::Resumed => return None,
        }

        let (local_token, remote_token) = zx::EventPair::create();
        let dispatcher = inner
            .always_on_dispatcher
            .as_ref()
            .expect("dispatcher should always be valid")
            .as_async_dispatcher();
        Some(PendingPowerLease { local_token, remote_token, dispatcher })
    }

    fn spawn_power_lease(
        self: &Arc<Self>,
        dispatcher: fdf::AsyncDispatcher,
        remote_token: zx::EventPair,
    ) {
        let self_clone = self.clone();
        // This spawns the request to acquire a power lease to run under the driver dispatcher
        // asynchronously.
        dispatcher.spawn(async move {
            self_clone.acquire_power_lease(remote_token).await;
        });
    }

    /// This function is called when the driver needs to be taken out of the suspended state.
    /// This is only supported when the power element is in `RuntimeControlled` state. This
    /// returns immediately and the work is done asynchronously. Eventually a `SetLevel(1)`
    /// request will arrive via the `ElementRunner` protocol where the driver will resume.
    ///
    /// If the power element is not in `RuntimeControlled` state, or the driver is already resuming
    /// or resumed, this function will do nothing.
    fn request_power_lease(self: &Arc<Self>) {
        let Some((remote_token, dispatcher)) = ({
            let mut inner = self.inner.lock();
            if inner.stop_requested {
                return;
            }
            Self::take_power_lease_locked(&mut inner).map(|lease| {
                inner.active_lease = Some(lease.local_token);
                (lease.remote_token, lease.dispatcher)
            })
        }) else {
            return;
        };

        self.spawn_power_lease(dispatcher, remote_token);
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
        Self::signal_shutdown_fallbacks_locked(&mut inner);
    }

    fn signal_shutdown_fallbacks_locked(inner: &mut DriverInner) {
        inner.stop_requested = true;
        inner.internal_stop_signaled = true;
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
        self.suspend_driver(client).await?;
        self.inner.lock().power_state = DriverPowerState::Suspended;
        Ok(())
    }

    async fn handle_resume_transition(self: &Arc<Self>, client: &DriverClient) -> Result<(), ()> {
        let lease = {
            let mut inner = self.inner.lock();
            if inner.power_hook_state == PowerHookState::Draining {
                return Err(());
            }

            // Skip resume transition if the driver is already resumed or resume requested.
            if inner.power_state == DriverPowerState::Resumed
                || inner.power_state == DriverPowerState::ResumeRequested
            {
                return Ok(());
            }

            inner.power_state = DriverPowerState::ResumeRequested;
            inner.power_hook_state = PowerHookState::InFlight;
            inner.active_lease.take()
        };

        let _hook_guard = PowerHookGuard(self);
        self.resume_driver(client, lease).await?;

        let mut inner = self.inner.lock();
        if inner.power_hook_state == PowerHookState::Draining {
            return Err(());
        }
        inner.power_hook_state = PowerHookState::Idle;
        inner.power_state = DriverPowerState::Resumed;
        if let Some(sender) = inner.resume_sender.take() {
            sender.send(()).ok();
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

                // Any exit of the runner while not `Resumed` (failed suspend/resume, `SetLevel(0)`
                // rejected after `Stop`, peer-closed stream, FIDL error, or unknown method) leaves
                // nothing to drive the driver back to `Resumed`, so unblock shutdown.
                if let Some(driver) = weak_self.upgrade() {
                    let mut inner = driver.inner.lock();
                    if inner.power_state != DriverPowerState::Resumed {
                        Self::signal_shutdown_fallbacks_locked(&mut inner);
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

        completer_receiver.await.map_err(|_| {
            log::error!("Failed to receive suspend completion for {}", self.url);
        })?;

        {
            let mut inner = self.inner.lock();
            if inner.stop_requested || inner.power_hook_state == PowerHookState::Draining {
                log::info!(
                    "Not calling suspend hook for {} because it was asked to stop",
                    self.url
                );
                return Err(());
            }
            inner.power_hook_state = PowerHookState::InFlight;
        }
        let hook_guard = PowerHookGuard(self);
        let result = match client.suspend().await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                log::error!("Driver suspend application error for {}: {:?}", self.url, e,);
                Err(())
            }
            Err(e) => {
                log::error!("Driver suspend FIDL error for {}: {:?}", self.url, e);
                Err(())
            }
        };
        drop(hook_guard);
        if self.inner.lock().power_hook_state == PowerHookState::Draining {
            return Err(());
        }
        result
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
        if self.inner.lock().power_hook_state == PowerHookState::Draining {
            return Err(());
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
    use crate::driver::hooks::Hooks;
    use crate::driver::tests::{
        create_driver_client, create_test_driver, create_unanswered_driver_client,
        shutdown_test_driver,
    };
    use fdf::{OnDriverDispatcher, WakeVectorRegistration};
    use fidl_fuchsia_driver_framework as fidl_fdf;
    use fidl_fuchsia_driver_host as fdh;
    use fidl_fuchsia_power_broker::LeaseError;
    use fidl_next::{Request, Responder, ServerDispatcher, ServerEnd as NextServerEnd};
    use fidl_next_fuchsia_driver_framework as fidl_next_fdf;
    use fidl_next_fuchsia_driver_framework::{DriverServerHandler, driver};
    use fuchsia_sync::Mutex;
    use futures::FutureExt;
    use libasync::OnSignals;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::num::NonZero;
    use std::pin::Pin;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{LazyLock, Weak, mpsc};
    use std::task::{Context, Wake, Waker};
    use zx::Status;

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

        // Once stop has been requested, the runtime resume requester must not take a lease even
        // while power_state remains SuspendRequested or Suspended on failure-teardown paths.
        driver.inner.lock().stop_requested = true;
        for state in [DriverPowerState::SuspendRequested, DriverPowerState::Suspended] {
            driver.inner.lock().power_state = state;
            driver.request_power_lease();
            assert!(driver.inner.lock().active_lease.is_none(), "took a lease after stop");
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

    type StopTestTransport = fdf_fidl::DriverChannel<fdf::AsyncDispatcher>;

    #[derive(Clone, Copy)]
    enum StopTestFailure {
        Suspend,
        Resume,
        Lease,
        NeverSuspend,
    }

    #[derive(Default)]
    struct StopTestControl {
        stop_called: AtomicBool,
        hook_in_flight: AtomicBool,
        hook_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    }

    static STOP_TEST_CONTROLS: LazyLock<Mutex<HashMap<String, Arc<StopTestControl>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static NEXT_STOP_TEST_ID: AtomicUsize = AtomicUsize::new(0);

    /// A mock `fuchsia.driver.framework/Driver` server whose `Stop` handler requires the regular
    /// (power-managed) dispatcher to execute a task before closing the server channel, mirroring
    /// drivers that tear down async resources on their default dispatcher during `Stop`.
    struct StopNeedsDispatcherHandler {
        root_dispatcher: fdf::AsyncDispatcher,
        always_on: fdf::AsyncDispatcher,
        fidl_server: fidl_next::Server<fidl_next_fdf::Driver, StopTestTransport>,
        failure: StopTestFailure,
        control: Arc<StopTestControl>,
    }

    impl StopNeedsDispatcherHandler {
        fn spawn_gated_hook(
            &self,
            (entered, release): (oneshot::Sender<()>, oneshot::Receiver<()>),
            respond: impl std::future::Future<Output = ()> + Send + 'static,
        ) {
            let control = self.control.clone();
            self.always_on.spawn(async move {
                control.hook_in_flight.store(true, Ordering::SeqCst);
                let _ = entered.send(());
                let _ = release.await;
                control.hook_in_flight.store(false, Ordering::SeqCst);
                respond.await;
            });
        }
    }

    impl DriverServerHandler<StopTestTransport> for StopNeedsDispatcherHandler {
        async fn start(
            &mut self,
            request: Request<driver::Start, StopTestTransport>,
            responder: Responder<driver::Start, StopTestTransport>,
        ) {
            let payload = request.payload();
            let url = payload.start_args.url.as_deref().expect("test driver url");
            self.control = STOP_TEST_CONTROLS.lock().remove(url).expect("test control");
            let mode = url.split_once(':').map_or(url, |(m, _)| m);
            self.failure = match mode {
                "fail-suspend" => StopTestFailure::Suspend,
                "fail-resume" => StopTestFailure::Resume,
                "fail-lease" => StopTestFailure::Lease,
                "never-suspend" => StopTestFailure::NeverSuspend,
                other => panic!("unexpected test driver url: {other:?}"),
            };
            let _ = responder.respond(()).await;
        }

        async fn stop(&mut self) {
            assert!(
                !self.control.hook_in_flight.load(Ordering::SeqCst),
                "Driver.Stop overlapped with in-flight Suspend/Resume hook"
            );
            self.control.stop_called.store(true, Ordering::SeqCst);
            let (ran_tx, ran_rx) = oneshot::channel();
            self.root_dispatcher.spawn(async move {
                let _ = ran_tx.send(());
            });
            ran_rx.await.expect("regular dispatcher did not run task during Stop");
            self.fidl_server.close();
        }

        async fn suspend(&mut self, responder: Responder<driver::Suspend, StopTestTransport>) {
            if let Some(gate) = self.control.hook_gate.lock().take() {
                self.spawn_gated_hook(gate, async move {
                    let _ = responder.respond(()).await;
                });
                return;
            }
            match self.failure {
                StopTestFailure::Suspend => {
                    let _ = responder.respond_err(Status::INTERNAL).await;
                }
                StopTestFailure::Resume | StopTestFailure::Lease => {
                    let _ = responder.respond(()).await;
                }
                StopTestFailure::NeverSuspend => {
                    unreachable!("suspend hook must not be called after Stop during driver_suspend")
                }
            }
        }

        async fn resume(
            &mut self,
            _request: Request<driver::Resume, StopTestTransport>,
            responder: Responder<driver::Resume, StopTestTransport>,
        ) {
            if let Some(gate) = self.control.hook_gate.lock().take() {
                self.spawn_gated_hook(gate, async move {
                    let _ = responder.respond(()).await;
                });
                return;
            }
            match self.failure {
                StopTestFailure::Resume => {
                    let _ = responder.respond_err(Status::INTERNAL).await;
                }
                StopTestFailure::Suspend
                | StopTestFailure::Lease
                | StopTestFailure::NeverSuspend => {
                    unreachable!("resume hook must not be called on failed suspend/lease teardown");
                }
            }
        }

        async fn health_check(
            &mut self,
            _request: Request<driver::HealthCheck, StopTestTransport>,
            responder: Responder<driver::HealthCheck, StopTestTransport>,
        ) {
            let _ = responder.respond_err(fidl_next_fdf::HealthCheckError::NotSupported).await;
        }
    }

    unsafe extern "C" fn stop_test_initialize(server_handle: fdf_sys::fdf_handle_t) -> *mut c_void {
        // SAFETY: Called on a driver runtime dispatcher with a valid driver channel handle.
        let root_dispatcher =
            NonNull::new(unsafe { fdf_sys::fdf_dispatcher_get_current_dispatcher() })
                .expect("Non-null current dispatcher");
        // SAFETY: `server_handle` is a valid non-zero driver transport handle passed by the host.
        let channel = unsafe {
            fdf::Channel::<[fidl_next::Chunk]>::from_driver_handle(
                fdf::DriverHandle::new_unchecked(
                    NonZero::new(server_handle).expect("valid driver handle"),
                ),
            )
        };
        // SAFETY: `root_dispatcher` remains valid for the lifetime of this mock driver.
        let root_dispatcher = unsafe { fdf::DriverDispatcherRef::from_raw(root_dispatcher) };
        let regular = fdf::AsyncDispatcher::new(&root_dispatcher);
        let always_on = fdf::AsyncDispatcher::new(&root_dispatcher.always_on_dispatcher());
        let server_end: NextServerEnd<fidl_next_fdf::Driver, StopTestTransport> =
            NextServerEnd::from_untyped(fdf_fidl::DriverChannel::new_with_dispatcher(
                always_on.clone(),
                channel,
            ));
        let dispatcher = ServerDispatcher::new(server_end);
        let handler = StopNeedsDispatcherHandler {
            root_dispatcher: regular,
            always_on: always_on.clone(),
            fidl_server: dispatcher.server(),
            failure: StopTestFailure::Suspend,
            control: Arc::new(StopTestControl::default()),
        };
        always_on.spawn(async move {
            let _ = dispatcher.run(handler).await;
        });
        std::ptr::dangling_mut()
    }

    unsafe extern "C" fn stop_test_destroy(_token: *mut c_void) {}

    static STOP_TEST_REGISTRATION: fdf_sys::DriverRegistration = fdf_sys::DriverRegistration {
        version: fdf_sys::DRIVER_REGISTRATION_VERSION_MAX,
        v1: fdf_sys::DriverRegistration_driver_registration_v1 {
            initialize: Some(stop_test_initialize),
            destroy: Some(stop_test_destroy),
        },
    };

    struct StopTestDriver {
        driver: Arc<Driver>,
        power_broker: crate::driver::tests::FakePowerBroker,
        proxy: fdh::DriverProxy,
        shutdown_rx: oneshot::Receiver<Weak<Driver>>,
        control: Arc<StopTestControl>,
        scope: fuchsia_async::Scope,
    }

    impl StopTestDriver {
        async fn start(env: &fdf_env::Environment, mode: &str) -> Self {
            let scope = fuchsia_async::Scope::new();
            let (driver, power_broker) = create_test_driver(env);
            // `Hooks::new` only reads through the registration pointer, so casting away const is
            // sound.
            driver.inner.lock().hooks =
                Hooks::new((&raw const STOP_TEST_REGISTRATION) as *mut _).unwrap();
            let (proxy, driver_server_end) = fidl::endpoints::create_proxy::<fdh::DriverMarker>();
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let control = Arc::new(StopTestControl::default());
            let url = format!("{mode}:{}", NEXT_STOP_TEST_ID.fetch_add(1, Ordering::Relaxed));
            STOP_TEST_CONTROLS.lock().insert(url.clone(), control.clone());
            driver
                .start(
                    fidl_fdf::DriverStartArgs { url: Some(url), ..Default::default() },
                    driver_server_end,
                    shutdown_tx,
                    &scope,
                )
                .await
                .unwrap();
            Self { driver, power_broker, proxy, shutdown_rx, control, scope }
        }

        async fn finish(self, env: fdf_env::Environment) {
            let weak_driver = self
                .shutdown_rx
                .await
                .expect("driver shutdown hung waiting for Stop on suspended dispatcher");
            assert!(self.control.stop_called.load(Ordering::SeqCst), "Driver.Stop was not invoked");
            self.scope.abort().await;
            drop(self.power_broker);
            drop(self.driver);
            while weak_driver.strong_count() > 0 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicDuration::from_millis(1)).await;
            }
            env.destroy_all_dispatchers();
        }

        async fn assert_lease_failure_waits_for_hook(
            mut self,
            level: u8,
            env: fdf_env::Environment,
            hook: &str,
            send_stop: bool,
        ) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            *self.control.hook_gate.lock() = Some((entered_tx, release_rx));
            let mut set_level = self.power_broker.runner.set_level(level);
            entered_rx.await.unwrap_or_else(|_| panic!("{hook} hook did not start"));

            let dispatcher =
                self.driver.inner.lock().dispatcher.as_ref().unwrap().as_async_dispatcher();
            let (probe_tx, mut probe_rx) = oneshot::channel();
            dispatcher.spawn(async move {
                let _ = probe_tx.send(());
            });

            if send_stop {
                self.proxy.stop().unwrap();
            }
            self.power_broker.expect_lease_err(LeaseError::Internal).await;
            fuchsia_async::Timer::new(fuchsia_async::MonotonicDuration::from_millis(20)).await;
            assert!(probe_rx.try_recv().unwrap().is_none(), "dispatchers resumed during {hook}");
            assert!(!self.control.stop_called.load(Ordering::SeqCst), "Stop ran during {hook}");
            assert!((&mut set_level).now_or_never().is_none(), "runner closed during {hook}");

            release_tx.send(()).unwrap();
            assert!(set_level.await.is_err());
            probe_rx.await.unwrap_or_else(|_| panic!("dispatchers did not resume after {hook}"));
            self.finish(env).await;
        }
    }

    // When `Driver.Suspend` fails after the driver runtime has already suspended dispatchers,
    // `driver-host` must resume the runtime dispatchers before calling `Driver.Stop` (without
    // invoking `Driver.Resume`).
    #[fuchsia::test]
    async fn failed_suspend_resumes_dispatchers_before_stop() {
        let env = fdf_env::Environment::start(0).unwrap();
        let test = StopTestDriver::start(&env, "fail-suspend").await;
        assert!(test.power_broker.runner.set_level(0).await.is_err());
        test.finish(env).await;
    }

    // When `Driver.Resume` fails, the runtime dispatchers are still suspended and must be resumed
    // before `Driver.Stop` is called.
    #[fuchsia::test]
    async fn failed_resume_resumes_dispatchers_before_stop() {
        let env = fdf_env::Environment::start(0).unwrap();
        let test = StopTestDriver::start(&env, "fail-resume").await;
        test.power_broker.runner.set_level(0).await.expect("suspend should succeed");
        assert!(test.power_broker.runner.set_level(1).await.is_err());
        test.finish(env).await;
    }

    // When `Stop` arrives while suspended and acquiring the resume lease fails, `driver-host` must
    // still resume runtime dispatchers before calling `Driver.Stop` (without invoking
    // `Driver.Resume`).
    #[fuchsia::test]
    async fn stop_with_failed_lease_resumes_dispatchers_before_stop() {
        let env = fdf_env::Environment::start(0).unwrap();
        let mut test = StopTestDriver::start(&env, "fail-lease").await;
        test.power_broker.runner.set_level(0).await.expect("suspend should succeed");
        test.proxy.stop().unwrap();
        test.power_broker.expect_lease_err(LeaseError::Internal).await;
        test.finish(env).await;
    }

    // A lease failure arriving while `Driver.Suspend` is in flight must wait for `Suspend` to
    // return before closing `ElementRunner`, resuming dispatchers, or sending `Driver.Stop`.
    #[fuchsia::test]
    async fn lease_failure_mid_suspend_waits_for_suspend_hook_before_stop() {
        let env = fdf_env::Environment::start(0).unwrap();
        let test = StopTestDriver::start(&env, "fail-lease").await;
        test.assert_lease_failure_waits_for_hook(0, env, "Suspend", true).await;
    }

    // A lease failure arriving while `Driver.Resume` is in flight must wait for `Resume` to
    // return before closing `ElementRunner`, resuming dispatchers, or sending `Driver.Stop`.
    #[fuchsia::test]
    async fn lease_failure_mid_resume_waits_for_resume_hook_before_stop() {
        let env = fdf_env::Environment::start(0).unwrap();
        let test = StopTestDriver::start(&env, "fail-lease").await;
        test.power_broker.runner.set_level(0).await.expect("suspend should succeed");
        test.driver.request_power_lease();
        test.assert_lease_failure_waits_for_hook(1, env, "Resume", false).await;
    }

    // When `Stop` arrives while `driver_suspend` is waiting on an in-flight dispatcher task,
    // `suspend_driver` must abort before invoking `Driver.Suspend`.
    #[fuchsia::test]
    async fn stop_during_driver_suspend_skips_suspend_hook() {
        let env = fdf_env::Environment::start(0).unwrap();
        let test = StopTestDriver::start(&env, "never-suspend").await;
        let dispatcher =
            test.driver.inner.lock().dispatcher.as_ref().unwrap().as_async_dispatcher();
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        dispatcher.spawn(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        entered_rx.await.expect("dispatcher task did not start");

        let set_level_0 = test.power_broker.runner.set_level(0);
        while test.driver.inner.lock().power_state != DriverPowerState::SuspendRequested {
            fuchsia_async::Timer::new(fuchsia_async::MonotonicDuration::from_millis(1)).await;
        }
        test.proxy.stop().unwrap();
        while !test.driver.inner.lock().stop_requested {
            fuchsia_async::Timer::new(fuchsia_async::MonotonicDuration::from_millis(1)).await;
        }

        release_tx.send(()).unwrap();
        assert!(set_level_0.await.is_err());
        test.finish(env).await;
    }

    // `handle_stop_request` must hold `inner` across reading `power_state`, installing
    // `resume_sender`, and storing `stop_lease`, so taking `stop_lease` cannot clobber an
    // existing `active_lease`.
    #[fuchsia::test]
    async fn handle_stop_request_atomic_with_resume_and_stop_lease() {
        let env = fdf_env::Environment::start(0).unwrap();
        let (driver, mut power_broker) = create_test_driver(&env);
        let (wake_local, wake_peer) = zx::EventPair::create();
        {
            let mut inner = driver.inner.lock();
            inner.power_state = DriverPowerState::Suspended;
            inner.active_lease = Some(wake_local);
        }

        let (resume_sender, _resume_receiver) = oneshot::channel();
        assert!(Driver::handle_stop_request(Arc::downgrade(&driver), resume_sender));
        power_broker.expect_lease().await;

        {
            let inner = driver.inner.lock();
            assert!(inner.resume_sender.is_some());
            assert!(inner.stop_lease.is_some());
            assert!(inner.active_lease.is_some());
        }
        assert_eq!(
            wake_peer
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(Status::TIMED_OUT)
        );

        shutdown_test_driver(driver, fuchsia_async::Scope::new()).await;
    }

    // When the power element runner exits while non-`Resumed` (failed suspend/resume,
    // `SetLevel(0)` after `Stop`, or closed `ElementRunner` stream) or a lease request fails,
    // shutdown fallbacks must unblock both an already-parked `Stop` and a subsequent `Stop`.
    #[fuchsia::test]
    async fn stop_after_failed_power_transition_does_not_hang() {
        let env = fdf_env::Environment::start(0).unwrap();

        let start_runner = |initial_state| {
            let (driver, power_broker) = create_test_driver(&env);
            let client = create_driver_client(&driver);
            let scope = fuchsia_async::Scope::new();
            let (internal_stop_tx, internal_stop_rx) = oneshot::channel();
            {
                let mut inner = driver.inner.lock();
                inner.internal_stop_tx = Some(internal_stop_tx);
                inner.power_state = initial_state;
            }
            start_power_element_runner(&driver, client, &scope);
            let runner_task = driver.inner.lock().power_element_runner_task.take().unwrap();
            (driver, power_broker, scope, internal_stop_rx, runner_task)
        };

        let assert_immediate_stop = |driver: &Arc<Driver>, msg: &str| {
            let (resume_sender, resume_receiver) = oneshot::channel();
            assert!(Driver::handle_stop_request(Arc::downgrade(driver), resume_sender));
            assert!(resume_receiver.now_or_never().is_some(), "{msg}");
            let inner = driver.inner.lock();
            assert!(inner.resume_sender.is_none());
            assert!(inner.stop_lease.is_none());
        };

        // 1. Failed suspend in the runner leaves `power_state == SuspendRequested`.
        {
            let (driver, pb, scope, stop_rx, runner_task) = start_runner(DriverPowerState::Resumed);
            assert!(pb.runner.set_level(0).await.is_err());
            runner_task.await;
            assert!(stop_rx.now_or_never().is_some());
            assert_eq!(driver.inner.lock().power_state, DriverPowerState::SuspendRequested);
            assert_immediate_stop(
                &driver,
                "Stop hung waiting on exited runner after failed suspend",
            );
            shutdown_test_driver(driver, scope).await;
        }

        // 2. Failed resume in the runner leaves `power_state == ResumeRequested`.
        {
            let (driver, pb, scope, stop_rx, runner_task) =
                start_runner(DriverPowerState::Suspended);
            assert!(pb.runner.set_level(1).await.is_err());
            runner_task.await;
            assert!(stop_rx.now_or_never().is_some());
            assert_eq!(driver.inner.lock().power_state, DriverPowerState::ResumeRequested);
            assert_immediate_stop(
                &driver,
                "Stop hung waiting on exited runner after failed resume",
            );
            shutdown_test_driver(driver, scope).await;
        }

        // 3. Failed `acquire_power_lease` leaves `power_state == Suspended`. Before
        // `run_termination_watcher` wakes on `stop_rx`, `stop_requested` must already be set so
        // concurrent `request_power_lease()` calls and `SetLevel(0)` transitions are rejected.
        {
            let (driver, mut pb, scope, stop_rx, runner_task) =
                start_runner(DriverPowerState::Suspended);
            driver.request_power_lease();
            pb.expect_lease_err(LeaseError::Internal).await;
            stop_rx.await.expect("internal stop not signaled after lease failure");

            assert!(driver.inner.lock().stop_requested);
            driver.inner.lock().active_lease = None;
            driver.request_power_lease();
            assert!(driver.inner.lock().active_lease.is_none());
            assert!(pb.runner.set_level(0).await.is_err());
            runner_task.await;

            assert_immediate_stop(&driver, "Stop hung waiting after failed lease request");
            shutdown_test_driver(driver, scope).await;
        }

        // 4a & 5. While `Suspended` with a parked `Stop` waiting on `resume_receiver`, both
        // closing `ElementRunner` and sending `SetLevel(0)` exit the runner and unblock `Stop`.
        for (send_suspend, msg) in [
            (false, "Stop hung waiting after ElementRunner stream closed while suspended"),
            (true, "Stop hung waiting after SetLevel(0) exited runner while suspended"),
        ] {
            let (driver, mut pb, scope, stop_rx, runner_task) =
                start_runner(DriverPowerState::Suspended);
            let (resume_sender, mut resume_receiver) = oneshot::channel();
            assert!(Driver::handle_stop_request(Arc::downgrade(&driver), resume_sender));
            pb.expect_lease().await;
            assert!((&mut resume_receiver).now_or_never().is_none());

            if send_suspend {
                assert!(pb.runner.set_level(0).await.is_err());
            } else {
                drop(pb.runner);
            }
            runner_task.await;
            assert!(resume_receiver.now_or_never().is_some(), "{msg}");
            assert!(stop_rx.now_or_never().is_some());
            assert!(driver.inner.lock().internal_stop_signaled);
            shutdown_test_driver(driver, scope).await;
        }

        // 4b. `ElementRunner` closes while `Suspended` before `Stop` arrives.
        {
            let (driver, pb, scope, stop_rx, runner_task) =
                start_runner(DriverPowerState::Suspended);
            drop(pb.runner);
            runner_task.await;
            assert!(stop_rx.now_or_never().is_some());
            assert_immediate_stop(
                &driver,
                "Stop hung waiting after ElementRunner stream closed before Stop",
            );
            shutdown_test_driver(driver, scope).await;
        }
    }
}
