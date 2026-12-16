// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error};
use fidl::endpoints::create_request_stream;
use fidl_fuchsia_ui_input::MediaButtonsEvent;
use fidl_fuchsia_ui_policy::{
    DeviceListenerRegistryMarker, DeviceListenerRegistryProxy, MediaButtonsListenerMarker,
    MediaButtonsListenerRequest,
};
use fuchsia_async as fasync;
use futures::channel::mpsc::UnboundedSender;
use futures::future::FusedFuture;
use futures::{FutureExt, StreamExt};
use settings_common::call_async;
use settings_common::inspect::event::ExternalEventPublisher;
use settings_common::service_context::{ExternalServiceProxy, ServiceContext};
use settings_media_buttons::{self as media_buttons, MediaButtons};
use std::pin::pin;
use std::rc::Rc;

/// Initial backoff delay before reconnecting after a failed registration or short-lived session.
const INITIAL_RECONNECT_DELAY: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(100);
/// Maximum backoff delay between reconnect attempts.
const MAX_RECONNECT_DELAY: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(60);
/// Minimum duration a registered session must stay open before reconnect backoff resets.
const HEALTHY_SESSION_DURATION: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(60);

struct ReconnectBackoff {
    next_delay: zx::MonotonicDuration,
}

impl ReconnectBackoff {
    fn new() -> Self {
        Self { next_delay: zx::MonotonicDuration::ZERO }
    }

    fn record_session_end(&mut self, registered_since: Option<fasync::MonotonicInstant>) {
        if let Some(since) = registered_since
            && fasync::MonotonicInstant::now() - since >= HEALTHY_SESSION_DURATION
        {
            self.next_delay = zx::MonotonicDuration::ZERO;
        } else if registered_since.is_none() && self.next_delay == zx::MonotonicDuration::ZERO {
            // Avoid a zero-delay retry when registration itself never succeeded.
            self.next_delay = INITIAL_RECONNECT_DELAY;
        }
    }

    async fn wait(&mut self) {
        let delay = self.next_delay;
        self.next_delay = if delay == zx::MonotonicDuration::ZERO {
            INITIAL_RECONNECT_DELAY
        } else {
            std::cmp::min(delay * 2, MAX_RECONNECT_DELAY)
        };

        if delay > zx::MonotonicDuration::ZERO {
            fasync::Timer::new(fasync::MonotonicInstant::after(delay)).await;
        }
    }
}

enum SessionOutcome {
    Reconnect { registered_since: Option<fasync::MonotonicInstant> },
    Stop,
}

fn is_registry_unavailable_error(error: &fidl::Error) -> bool {
    matches!(
        error,
        fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::NOT_FOUND | zx::Status::UNAVAILABLE)),
            ..
        }
    )
}

fn handle_register_error(error: fidl::Error, reconnecting: bool) -> SessionOutcome {
    // Only treat NOT_FOUND/UNAVAILABLE as permanent on the initial session before any reconnect.
    // Once a connection has been established, Component Manager can transiently send NOT_FOUND
    // while reloading or restarting the provider component.
    if !reconnecting && is_registry_unavailable_error(&error) {
        log::warn!(
            "DeviceListenerRegistry unavailable ({error:?}); stopping media buttons listener"
        );
        SessionOutcome::Stop
    } else {
        log::warn!(
            "Registering media button listener with presenter service failed ({error:?}); \
             reconnecting"
        );
        SessionOutcome::Reconnect { registered_since: None }
    }
}

async fn run_media_buttons_session(
    presenter_service: ExternalServiceProxy<DeviceListenerRegistryProxy, ExternalEventPublisher>,
    sender: &UnboundedSender<MediaButtonsEvent>,
    reconnecting: bool,
) -> SessionOutcome {
    let (client_end, mut stream) = create_request_stream::<MediaButtonsListenerMarker>();
    // Poll registration concurrently with the listener stream so that a server sending an initial
    // `OnEvent` before acknowledging `RegisterListener` cannot deadlock (https://fxbug.dev/42058092).
    // Moving `presenter_service` into this future also drops the registry proxy as soon as
    // registration completes.
    let mut register_fut = pin!(
        async move { call_async!(presenter_service => register_listener(client_end)).await }.fuse()
    );
    let mut registered_since = None;

    let stream_error = loop {
        futures::select_biased! {
            register_result = register_fut => {
                match register_result {
                    Ok(()) => {
                        registered_since = Some(fasync::MonotonicInstant::now());
                        if reconnecting {
                            log::info!(
                                "Re-registered media button listener with presenter service"
                            );
                        }
                    }
                    Err(error) => return handle_register_error(error, reconnecting),
                }
            }
            media_request = stream.next() => {
                match media_request {
                    Some(Ok(MediaButtonsListenerRequest::OnEvent { event, responder })) => {
                        if sender.unbounded_send(event).is_err() {
                            log::info!(
                                "Media buttons receiver closed; stopping media buttons listener"
                            );
                            return SessionOutcome::Stop;
                        }
                        // Acknowledge the event.
                        responder.send().unwrap_or_else(|error| {
                            log::warn!("Failed to ack media buttons event: {error:?}")
                        });
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break Some(error),
                    None => break None,
                }
            }
        }
    };

    // Close the listener channel before awaiting pending registration so a server waiting on a
    // pre-ack listener call unblocks with PEER_CLOSED instead of deadlocking.
    drop(stream);

    if !register_fut.is_terminated()
        && let Err(error) = register_fut.await
    {
        return handle_register_error(error, reconnecting);
    }

    match stream_error {
        Some(error) => log::warn!("Media buttons listener stream error ({error:?}); reconnecting"),
        None => log::warn!("Media buttons listener stream closed; reconnecting"),
    }
    SessionOutcome::Reconnect { registered_since }
}

/// Method for listening to media button changes. Changes will be reported back
/// on the supplied sender.
pub(crate) async fn monitor_media_buttons(
    service_context: Rc<ServiceContext>,
    sender: UnboundedSender<MediaButtonsEvent>,
    external_publisher: ExternalEventPublisher,
) -> Result<(), Error> {
    let mut presenter_service = service_context
        .connect_with_publisher::<DeviceListenerRegistryMarker, _>(external_publisher.clone())
        .await?;

    // Register the listener inside the background task so agent startup stays non-blocking:
    // `setui_service` spawns agents before serving its outgoing directory, while `scene_manager`
    // may call into `setui_service` before serving `DeviceListenerRegistry`
    // (https://fxbug.dev/42058092).
    fasync::Task::local(async move {
        let mut backoff = ReconnectBackoff::new();
        let mut reconnecting = false;

        loop {
            let registered_since =
                match run_media_buttons_session(presenter_service, &sender, reconnecting).await {
                    SessionOutcome::Reconnect { registered_since } => registered_since,
                    SessionOutcome::Stop => break,
                };

            reconnecting = true;
            backoff.record_session_end(registered_since);

            presenter_service = loop {
                if sender.is_closed() {
                    return;
                }

                backoff.wait().await;

                if sender.is_closed() {
                    return;
                }

                match service_context
                    .connect_with_publisher::<DeviceListenerRegistryMarker, _>(
                        external_publisher.clone(),
                    )
                    .await
                {
                    Ok(service) => break service,
                    Err(error) => {
                        log::warn!(
                            "Failed to reconnect to DeviceListenerRegistry ({error:?}); retrying"
                        );
                    }
                }
            };
        }
    })
    .detach();

    Ok(())
}

pub struct MediaButtonsAgent {
    event_txs: Vec<UnboundedSender<media_buttons::Event>>,
    external_publisher: ExternalEventPublisher,
}

impl MediaButtonsAgent {
    pub fn new(
        event_txs: Vec<UnboundedSender<media_buttons::Event>>,
        external_publisher: ExternalEventPublisher,
    ) -> Self {
        Self { event_txs, external_publisher }
    }

    pub async fn spawn(self, service_context: Rc<ServiceContext>) -> Result<(), Error> {
        let (input_tx, mut input_rx) = futures::channel::mpsc::unbounded::<MediaButtonsEvent>();
        monitor_media_buttons(service_context, input_tx, self.external_publisher.clone())
            .await
            .context("monitoring media buttons")?;

        let event_handler = EventHandler { event_txs: self.event_txs.clone() };
        fasync::Task::local(async move {
            while let Some(event) = input_rx.next().await {
                event_handler.handle_event(event);
            }
        })
        .detach();

        Ok(())
    }
}

struct EventHandler {
    event_txs: Vec<UnboundedSender<media_buttons::Event>>,
}

impl EventHandler {
    fn handle_event(&self, event: MediaButtonsEvent) {
        if event.mic_mute.is_some() || event.camera_disable.is_some() {
            let media_buttons: MediaButtons = event.into();
            self.send_event(media_buttons);
        }
    }

    fn send_event(&self, event: MediaButtons) {
        for tx in &self.event_txs {
            let _ = tx.unbounded_send(media_buttons::Event::from(event));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl_fuchsia_ui_input::MediaButtonsEvent;
    use fuchsia_async::{MonotonicInstant, TestExecutor};
    use futures::channel::mpsc;
    use futures::future::pending;
    use futures::lock::Mutex;
    use settings_media_buttons::{Event, MediaButtonsEventBuilder};
    use settings_test_common::fakes::input_device_registry_service::{
        ConnectionBehavior, InputDeviceRegistryService,
    };
    use settings_test_common::fakes::service::ServiceRegistry;
    use settings_test_common::helpers::clone_media_buttons_event_without_wake_lease;
    use std::rc::Rc;

    // Tests that the agent cannot start without a media buttons service.
    #[fuchsia::test(allow_stalls = false)]
    async fn when_media_buttons_inaccessible_returns_err() {
        // Setup messengers needed to construct the agent.
        let (event_tx, _) = mpsc::unbounded();
        let external_publisher = ExternalEventPublisher::new(event_tx);

        // Construct the agent.
        let agent = MediaButtonsAgent { event_txs: vec![], external_publisher };
        let service_context = Rc::new(ServiceContext::new(
            // Create a service registry without a media buttons interface.
            Some(ServiceRegistry::serve(ServiceRegistry::create())),
        ));

        // Try to spawn the agent without a media buttons interface.
        let result = agent.spawn(service_context).await;
        assert!(matches!(result, Err(_)));
    }

    // Tests that events can be sent to the intended recipients.
    #[fuchsia::test(allow_stalls = false)]
    async fn event_handler_proxies_event() {
        let (tx1, rx1) = mpsc::unbounded();
        let (tx2, rx2) = mpsc::unbounded();

        // Make all setting types available.
        let event_handler = EventHandler { event_txs: vec![tx1, tx2] };

        // Send the events.
        event_handler.handle_event(
            MediaButtonsEventBuilder::new().set_mic_mute(true).set_camera_disable(true).build(),
        );

        let mut received_channel_events: usize = 0;

        let fused_rx1 = rx1.fuse();
        let fused_rx2 = rx2.fuse();
        futures::pin_mut!(fused_rx1, fused_rx2);

        drop(event_handler);
        // Loop over the select so we can handle the messages as they come in. When all messages
        // have been handled, due to the messengers being deleted above, the complete branch should
        // be hit to break out of the loop.
        loop {
            futures::select! {
                message = fused_rx1.select_next_some() => {
                    match message {
                        settings_media_buttons::Event::OnButton(
                            MediaButtons{..}
                        ) => {
                            received_channel_events += 1;
                        }
                    }
                }
                message = fused_rx2.select_next_some() => {
                    match message {
                        settings_media_buttons::Event::OnButton(
                            MediaButtons{..}
                        ) => {
                            received_channel_events += 1;
                        }
                    }
                }
                complete => break,
            }
        }

        // channels should have received one event each for both mic and camera.
        assert_eq!(received_channel_events, 2);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_media_buttons() {
        let service_registry = ServiceRegistry::create();
        let input_device_registry_service = Rc::new(Mutex::new(InputDeviceRegistryService::new()));

        let initial_event = MediaButtonsEventBuilder::new().set_mic_mute(true).build();
        input_device_registry_service
            .lock()
            .await
            .send_media_button_event(clone_media_buttons_event_without_wake_lease(&initial_event))
            .await;

        service_registry.lock().await.register_service(input_device_registry_service.clone());

        let service_context =
            Rc::new(ServiceContext::new(Some(ServiceRegistry::serve(service_registry.clone()))));
        let (event_tx, _) = mpsc::unbounded();
        let external_publisher = ExternalEventPublisher::new(event_tx);

        let (input_tx, mut input_rx) = futures::channel::mpsc::unbounded::<MediaButtonsEvent>();
        assert!(monitor_media_buttons(service_context, input_tx, external_publisher).await.is_ok());

        // Listener receives an event immediately upon listening.
        if let Some(event) = input_rx.next().await {
            assert_eq!(initial_event, event);
        }

        // Disable the camera.
        let second_event = MediaButtonsEventBuilder::new().set_camera_disable(true).build();
        input_device_registry_service
            .lock()
            .await
            .send_media_button_event(clone_media_buttons_event_without_wake_lease(&second_event))
            .await;

        // Listener receives the camera disable event.
        if let Some(event) = input_rx.next().await {
            assert_eq!(second_event, event);
        }
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_device_listener_failure() {
        let service_registry = ServiceRegistry::create();
        let input_device_registry_service = Rc::new(Mutex::new(InputDeviceRegistryService::new()));
        input_device_registry_service
            .lock()
            .await
            .set_connection_behavior(ConnectionBehavior::Fail);

        let initial_event = MediaButtonsEventBuilder::new().set_mic_mute(true).build();

        input_device_registry_service
            .lock()
            .await
            .send_media_button_event(clone_media_buttons_event_without_wake_lease(&initial_event))
            .await;

        service_registry.lock().await.register_service(input_device_registry_service.clone());

        let service_context =
            Rc::new(ServiceContext::new(Some(ServiceRegistry::serve(service_registry.clone()))));
        let (event_tx, _) = mpsc::unbounded();
        let external_publisher = ExternalEventPublisher::new(event_tx);

        let (input_tx, _input_rx) = futures::channel::mpsc::unbounded::<MediaButtonsEvent>();
        #[allow(clippy::bool_assert_comparison)]
        {
            assert_eq!(
                monitor_media_buttons(service_context, input_tx, external_publisher).await.is_ok(),
                false
            );
        }
    }

    struct FakeServices {
        input_device_registry: Rc<Mutex<InputDeviceRegistryService>>,
    }

    // Returns a registry and input related services with which it is populated.
    async fn create_services() -> (Rc<Mutex<ServiceRegistry>>, FakeServices) {
        let service_registry = ServiceRegistry::create();

        let input_device_registry_service_handle =
            Rc::new(Mutex::new(InputDeviceRegistryService::new()));
        service_registry
            .lock()
            .await
            .register_service(input_device_registry_service_handle.clone());

        (
            service_registry,
            FakeServices { input_device_registry: input_device_registry_service_handle },
        )
    }

    struct MediaButtonsTestHarness {
        registry: Rc<Mutex<InputDeviceRegistryService>>,
        service_context: Rc<ServiceContext>,
        external_publisher: ExternalEventPublisher,
    }

    impl MediaButtonsTestHarness {
        async fn new() -> Self {
            let (service_registry, fake_services) = create_services().await;
            let service_context =
                Rc::new(ServiceContext::new(Some(ServiceRegistry::serve(service_registry))));
            let (event_tx, _) = mpsc::unbounded();
            let external_publisher = ExternalEventPublisher::new(event_tx);
            Self {
                registry: fake_services.input_device_registry,
                service_context,
                external_publisher,
            }
        }

        async fn spawn_agent(&self) -> mpsc::UnboundedReceiver<Event> {
            let (tx, rx) = mpsc::unbounded();
            let agent = MediaButtonsAgent::new(vec![tx], self.external_publisher.clone());
            agent.spawn(Rc::clone(&self.service_context)).await.expect("spawn failed");
            Self::drain_tasks().await;
            rx
        }

        async fn monitor(&self) -> mpsc::UnboundedReceiver<MediaButtonsEvent> {
            let (input_tx, input_rx) = mpsc::unbounded();
            monitor_media_buttons(
                Rc::clone(&self.service_context),
                input_tx,
                self.external_publisher.clone(),
            )
            .await
            .expect("monitor failed");
            Self::drain_tasks().await;
            input_rx
        }

        async fn counts(&self) -> (usize, usize) {
            let registry = self.registry.lock().await;
            (registry.connect_count(), registry.register_count())
        }

        async fn send_event(&self, event: MediaButtonsEvent) {
            self.registry.lock().await.send_media_button_event(event).await;
        }

        async fn drain_tasks() {
            let _ = TestExecutor::poll_until_stalled(pending::<()>()).await;
        }

        async fn advance_time(duration: zx::MonotonicDuration) {
            TestExecutor::advance_to(MonotonicInstant::now() + duration).await;
        }

        async fn assert_reconnect_after(
            &self,
            delay: zx::MonotonicDuration,
            before: (usize, usize),
            after: (usize, usize),
        ) {
            let one_ms = zx::MonotonicDuration::from_millis(1);
            Self::advance_time(delay - one_ms).await;
            assert_eq!(self.counts().await, before);
            Self::advance_time(one_ms).await;
            assert_eq!(self.counts().await, after);
        }
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_media_buttons_proxied() {
        let (event_tx, _) = mpsc::unbounded();
        let external_publisher = ExternalEventPublisher::new(event_tx);
        let (tx, mut rx) = mpsc::unbounded();
        let agent = MediaButtonsAgent::new(vec![tx], external_publisher);

        // Setup the fake services.
        let (service_registry, fake_services) = create_services().await;
        let service_context =
            Rc::new(ServiceContext::new(Some(ServiceRegistry::serve(service_registry))));

        let res = agent.spawn(service_context).await;
        // Validate that the setup is complete.
        assert!(matches!(res, Ok(())), "spawn failed");

        // The agent should now be initialized. Send a media button event.
        fake_services
            .input_device_registry
            .lock()
            .await
            .send_media_button_event(MediaButtonsEvent {
                volume: Some(1),
                mic_mute: Some(true),
                pause: None,
                camera_disable: None,
                ..Default::default()
            })
            .await;

        let mic_mute = rx.next().await;
        assert_eq!(
            mic_mute,
            Some(Event::OnButton(MediaButtons { mic_mute: Some(true), camera_disable: None }))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_reconnects_after_peer_closed() {
        let harness = MediaButtonsTestHarness::new().await;
        let mut rx = harness.spawn_agent().await;
        assert_eq!(harness.counts().await, (1, 1));

        harness.send_event(MediaButtonsEvent { mic_mute: Some(true), ..Default::default() }).await;
        assert_eq!(
            rx.next().await,
            Some(Event::OnButton(MediaButtons { mic_mute: Some(true), camera_disable: None }))
        );

        // Simulate scene_manager crashing and restarting with an empty listeners map.
        {
            let registry = harness.registry.lock().await;
            registry.close_all_listeners();
            registry.clear_last_event();
        }
        MediaButtonsTestHarness::drain_tasks().await;

        assert_eq!(harness.counts().await, (2, 2));
        assert_eq!(harness.registry.lock().await.listener_count(), 1);
        // Downstream EventHandler channel must remain open across reconnects.
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        // Events sent after restart are received through the re-registered listener.
        harness
            .send_event(MediaButtonsEvent {
                mic_mute: Some(false),
                camera_disable: Some(true),
                ..Default::default()
            })
            .await;
        assert_eq!(
            rx.next().await,
            Some(Event::OnButton(MediaButtons {
                mic_mute: Some(false),
                camera_disable: Some(true),
            }))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_on_event_before_register_ack_does_not_deadlock() {
        let harness = MediaButtonsTestHarness::new().await;
        {
            let mut registry = harness.registry.lock().await;
            registry.set_send_event_before_register_ack(true);
            registry
                .send_media_button_event(MediaButtonsEvent {
                    mic_mute: Some(true),
                    ..Default::default()
                })
                .await;
        }

        let mut rx = harness.spawn_agent().await;
        assert_eq!(
            rx.next().await,
            Some(Event::OnButton(MediaButtons { mic_mute: Some(true), camera_disable: None }))
        );
        assert_eq!(harness.counts().await, (1, 1));

        harness
            .send_event(MediaButtonsEvent { camera_disable: Some(true), ..Default::default() })
            .await;
        assert_eq!(
            rx.next().await,
            Some(Event::OnButton(MediaButtons { mic_mute: None, camera_disable: Some(true) }))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_transient_initial_registration_failure_retries_with_backoff() {
        let harness = MediaButtonsTestHarness::new().await;
        harness.registry.lock().await.set_connection_behavior(ConnectionBehavior::CloseOnConnect);
        let mut rx = harness.spawn_agent().await;

        assert_eq!(harness.counts().await, (1, 0));
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        // Initial registration never succeeded, so the first retry waits INITIAL_RECONNECT_DELAY.
        harness.registry.lock().await.set_connection_behavior(ConnectionBehavior::Serve);
        harness.assert_reconnect_after(INITIAL_RECONNECT_DELAY, (1, 0), (2, 1)).await;

        harness.send_event(MediaButtonsEvent { mic_mute: Some(true), ..Default::default() }).await;
        assert_eq!(
            rx.next().await,
            Some(Event::OnButton(MediaButtons { mic_mute: Some(true), camera_disable: None }))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_exponential_backoff_and_healthy_session_reset() {
        let harness = MediaButtonsTestHarness::new().await;
        let mut rx = harness.spawn_agent().await;
        assert_eq!(harness.counts().await, (1, 1));

        // First disconnect reconnects immediately.
        harness.registry.lock().await.close_all_listeners();
        MediaButtonsTestHarness::drain_tasks().await;
        assert_eq!(harness.counts().await, (2, 2));

        // Second immediate disconnect waits INITIAL_RECONNECT_DELAY (100ms).
        harness.registry.lock().await.close_all_listeners();
        MediaButtonsTestHarness::drain_tasks().await;
        assert_eq!(harness.counts().await, (2, 2));
        harness.assert_reconnect_after(INITIAL_RECONNECT_DELAY, (2, 2), (3, 3)).await;

        // Third immediate disconnect waits 2 * INITIAL_RECONNECT_DELAY (200ms); fail that
        // registration transiently with PEER_CLOSED, then recover after 400ms.
        {
            let mut registry = harness.registry.lock().await;
            registry.set_connection_behavior(ConnectionBehavior::CloseOnConnect);
            registry.close_all_listeners();
        }
        MediaButtonsTestHarness::drain_tasks().await;
        assert_eq!(harness.counts().await, (3, 3));
        harness.assert_reconnect_after(INITIAL_RECONNECT_DELAY * 2, (3, 3), (4, 3)).await;

        harness.registry.lock().await.set_connection_behavior(ConnectionBehavior::Serve);
        harness.assert_reconnect_after(INITIAL_RECONNECT_DELAY * 4, (4, 3), (5, 4)).await;

        // Repeated failures cap at MAX_RECONNECT_DELAY.
        {
            let mut registry = harness.registry.lock().await;
            registry.set_connection_behavior(ConnectionBehavior::CloseOnConnect);
            registry.close_all_listeners();
        }
        MediaButtonsTestHarness::drain_tasks().await;
        let mut expected_connects = 5;
        let mut expected_delay = INITIAL_RECONNECT_DELAY * 8;
        for _ in 0..8 {
            harness
                .assert_reconnect_after(
                    expected_delay,
                    (expected_connects, 4),
                    (expected_connects + 1, 4),
                )
                .await;
            expected_connects += 1;
            expected_delay = std::cmp::min(expected_delay * 2, MAX_RECONNECT_DELAY);
        }
        assert_eq!(expected_delay, MAX_RECONNECT_DELAY);
        harness.registry.lock().await.set_connection_behavior(ConnectionBehavior::Serve);
        harness
            .assert_reconnect_after(
                MAX_RECONNECT_DELAY,
                (expected_connects, 4),
                (expected_connects + 1, 5),
            )
            .await;
        expected_connects += 1;

        // After staying registered for HEALTHY_SESSION_DURATION, backoff resets to immediate retry.
        MediaButtonsTestHarness::advance_time(HEALTHY_SESSION_DURATION).await;
        harness.registry.lock().await.close_all_listeners();
        MediaButtonsTestHarness::drain_tasks().await;
        assert_eq!(harness.counts().await, (expected_connects + 1, 6));

        harness.send_event(MediaButtonsEvent { mic_mute: Some(true), ..Default::default() }).await;
        assert_eq!(
            rx.next().await,
            Some(Event::OnButton(MediaButtons { mic_mute: Some(true), camera_disable: None }))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_stops_on_permanent_registry_unavailability() {
        for status in [zx::Status::NOT_FOUND, zx::Status::UNAVAILABLE] {
            let harness = MediaButtonsTestHarness::new().await;
            harness
                .registry
                .lock()
                .await
                .set_connection_behavior(ConnectionBehavior::CloseWithEpitaph(status));
            let mut rx = harness.spawn_agent().await;

            // Both the monitor task and EventHandler exit cleanly without retrying.
            assert_eq!(rx.next().await, None);

            MediaButtonsTestHarness::advance_time(MAX_RECONNECT_DELAY * 2).await;
            assert_eq!(harness.counts().await, (1, 0));
        }
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_reconnect_recovers_after_transient_unavailable_epitaph() {
        for status in [zx::Status::NOT_FOUND, zx::Status::UNAVAILABLE] {
            let harness = MediaButtonsTestHarness::new().await;
            let mut rx = harness.spawn_agent().await;
            assert_eq!(harness.counts().await, (1, 1));

            // Inject a transient NOT_FOUND/UNAVAILABLE epitaph during reconnect (for example,
            // while Component Manager reloads or restarts the provider component).
            {
                let mut registry = harness.registry.lock().await;
                registry.set_connection_behavior(ConnectionBehavior::CloseWithEpitaph(status));
                registry.close_all_listeners();
            }
            MediaButtonsTestHarness::drain_tasks().await;
            assert_eq!(harness.counts().await, (2, 1));
            assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));

            // Restore the provider and verify backoff retry recovers event delivery.
            harness.registry.lock().await.set_connection_behavior(ConnectionBehavior::Serve);
            harness.assert_reconnect_after(INITIAL_RECONNECT_DELAY, (2, 1), (3, 2)).await;

            harness
                .send_event(MediaButtonsEvent { mic_mute: Some(true), ..Default::default() })
                .await;
            assert_eq!(
                rx.next().await,
                Some(Event::OnButton(MediaButtons { mic_mute: Some(true), camera_disable: None }))
            );
        }
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_transient_connect_failure_recovers_with_backoff() {
        let harness = MediaButtonsTestHarness::new().await;
        let mut rx = harness.spawn_agent().await;

        // Fail the immediate reconnect attempt at connect_with_publisher.
        {
            let mut registry = harness.registry.lock().await;
            registry.set_connection_behavior(ConnectionBehavior::Fail);
            registry.close_all_listeners();
        }
        MediaButtonsTestHarness::drain_tasks().await;
        assert_eq!(harness.counts().await, (2, 1));

        // Restore the service and advance past INITIAL_RECONNECT_DELAY.
        harness.registry.lock().await.set_connection_behavior(ConnectionBehavior::Serve);
        MediaButtonsTestHarness::advance_time(INITIAL_RECONNECT_DELAY).await;
        assert_eq!(harness.counts().await, (3, 2));

        harness
            .send_event(MediaButtonsEvent { camera_disable: Some(true), ..Default::default() })
            .await;
        assert_eq!(
            rx.next().await,
            Some(Event::OnButton(MediaButtons { mic_mute: None, camera_disable: Some(true) }))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_stops_cleanly_when_receiver_dropped() {
        let harness = MediaButtonsTestHarness::new().await;
        let input_rx = harness.monitor().await;
        assert!(!harness.registry.lock().await.all_listeners_closed());

        drop(input_rx);

        // Sending an event after the receiver is dropped closes the listener channel and exits
        // cleanly without panicking or reconnecting.
        harness.send_event(MediaButtonsEvent { mic_mute: Some(true), ..Default::default() }).await;
        MediaButtonsTestHarness::drain_tasks().await;
        assert!(harness.registry.lock().await.all_listeners_closed());
        MediaButtonsTestHarness::advance_time(MAX_RECONNECT_DELAY).await;
        assert_eq!(harness.counts().await, (1, 1));
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_stops_before_reconnect_when_receiver_dropped_before_disconnect() {
        let harness = MediaButtonsTestHarness::new().await;
        let input_rx = harness.monitor().await;
        assert_eq!(harness.counts().await, (1, 1));

        drop(input_rx);

        // Closing the listener after the receiver is dropped exits before reconnecting.
        harness.registry.lock().await.close_all_listeners();
        MediaButtonsTestHarness::drain_tasks().await;
        MediaButtonsTestHarness::advance_time(MAX_RECONNECT_DELAY).await;
        assert_eq!(harness.counts().await, (1, 1));
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_stops_during_backoff_when_receiver_dropped() {
        let harness = MediaButtonsTestHarness::new().await;
        let input_rx = harness.monitor().await;
        assert_eq!(harness.counts().await, (1, 1));

        // Fail the immediate reconnect so the task enters the backoff wait.
        {
            let mut registry = harness.registry.lock().await;
            registry.set_connection_behavior(ConnectionBehavior::CloseOnConnect);
            registry.close_all_listeners();
        }
        MediaButtonsTestHarness::drain_tasks().await;
        assert_eq!(harness.counts().await, (2, 1));

        // Drop the receiver while waiting in backoff; waking up exits without reconnecting.
        harness.registry.lock().await.set_connection_behavior(ConnectionBehavior::Serve);
        drop(input_rx);
        MediaButtonsTestHarness::advance_time(MAX_RECONNECT_DELAY).await;
        assert_eq!(harness.counts().await, (2, 1));
    }
}
