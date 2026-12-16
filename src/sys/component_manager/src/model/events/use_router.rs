// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::model::component::{ComponentInstance, WeakComponentInstance};
use crate::model::events::hook_observer::HookObserver;
use crate::model::events::{capability_requested_events, names_from_filter};
use async_trait::async_trait;
use capability_source::CapabilitySource;
use cm_logger::klog;
use cm_rust::FidlIntoNative;
use fidl::endpoints::{ClientEnd, ControlHandle, DiscoverableProtocolMarker, RequestStream};
use fidl_fuchsia_component as fcomponent;
use fidl_fuchsia_component_internal as finternal;
use fidl_fuchsia_component_runtime::RouteRequest;
use fidl_fuchsia_inspect::InspectSinkMarker;
use fidl_fuchsia_logger::LogSinkMarker;
use fuchsia_inspect::Inspector;
use futures::channel::mpsc;
use futures::future::{self, Either, FutureExt};
use futures::stream::{self, BoxStream, FuturesUnordered, Peekable, StreamExt};
use hooks::EventType;
use inspect_runtime::{PublishOptions, publish};
use measure_tape_for_events::Measurable;
use moniker::ExtendedMoniker;
use router_error::RouterError;
use routing::bedrock::sandbox_construction::{EventStreamFilter, EventStreamSourceRouter};
use routing::component_instance::ComponentInstanceInterface;
use routing::error::RoutingError;
use runtime_capabilities::{
    Capability, Connector, Data, Dictionary, Receiver, Routable, Router, WeakInstanceToken,
};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::Poll;
use vfs::ExecutionScope;
use zx::sys::{ZX_CHANNEL_MAX_MSG_BYTES, ZX_CHANNEL_MAX_MSG_HANDLES};

/// Event stream routes return dictionaries of data, detailing which event streams the client may
/// connect to and the scopes of those streams that was discovered during routing. An
/// `EventStreamUseRouter` is a connector router, which will route all of the backing dictionaries
/// and then present a single unified event stream over the connector it returns based on the data
/// found in the routed dictionaries.
pub struct EventStreamUseRouter {
    component: WeakComponentInstance,
    sources: Vec<EventStreamSourceRouter>,
}

#[async_trait]
impl Routable<Connector> for EventStreamUseRouter {
    async fn route(
        &self,
        request: RouteRequest,
        target: Arc<WeakInstanceToken>,
    ) -> Result<Option<Arc<Connector>>, RouterError> {
        let mut routing_tasks = FuturesUnordered::new();
        for source_route in self.sources.iter() {
            let filter = source_route.filter.clone();
            let fut1 = source_route.router.route(request.clone(), target.clone());
            let fut2 = source_route.router.route_debug(request.clone(), target.clone());
            routing_tasks.push(
                futures::future::join(fut1, fut2).map(move |(res1, res2)| (res1, res2, filter)),
            );
        }
        let mut routed_dictionaries = vec![];
        while let Some((result1, result2, filter)) = routing_tasks.next().await {
            if !matches!(result2?, CapabilitySource::Builtin(_)) {
                // Ignore any results that don't come from component manager, as only component
                // manager can create new event stream capabilities. This is important to enforce
                // the event stream routing semantics (see https://fxbug.dev/521638569 for more
                // context).
                //
                // Also note that it's currently impossible to forge capability sources because
                // debug routing never leaves component manager, and we also rely on this property
                // to enforce capability access allowlists.
                continue;
            }
            if let Some(dictionary) = result1? {
                routed_dictionaries.push((dictionary, filter))
            }
        }
        let target_component = self.component.upgrade().map_err(RoutingError::from)?;
        let (connector, use_receiver) =
            EventStreamUseReceiver::new(routed_dictionaries, target_component.clone());
        target_component.execution_scope.spawn(use_receiver.run());
        Ok(Some(connector))
    }

    async fn route_debug(
        &self,
        request: RouteRequest,
        target: Arc<WeakInstanceToken>,
    ) -> Result<CapabilitySource, RouterError> {
        let mut routing_tasks = FuturesUnordered::new();
        for source_route in self.sources.iter() {
            routing_tasks.push(source_route.router.route_debug(request.clone(), target.clone()));
        }
        // Our router might route multiple capabilities to perform its job. In this case the
        // current API isn't a great fit, because we'll get multiple capability sources, but we can
        // only return one. Let's ensure that all of our routes complete successfully, and then
        // return the result from one of them. The only possible source for an event stream is a
        // built-in capability anyway.
        let mut any_result = None;
        while let Some(result) = routing_tasks.next().await {
            match result {
                Ok(result) => any_result = Some(result),
                Err(e) => return Err(e),
            }
        }
        match any_result {
            Some(data) => Ok(data),
            None => panic!("no result produced, is sources empty?"),
        }
    }
}

impl EventStreamUseRouter {
    pub fn new(
        component: &Arc<ComponentInstance>,
        sources: Vec<EventStreamSourceRouter>,
    ) -> Arc<Router<Connector>> {
        Router::new(Self { component: component.as_weak(), sources })
    }
}

/// An `EventStreamUseReceiver` implements the server side of an event stream. Given the routed
/// dictionaries of data found by an `EventStreamUseRouter`, it will implement the server end of
/// `fuchsia.component.EventStream` on any channels that are delivered to its `receiver`.
struct EventStreamUseReceiver {
    routed_dictionaries: Vec<(Arc<Dictionary>, EventStreamFilter)>,
    weak_target_component: WeakComponentInstance,
    receiver: Receiver,
}

impl EventStreamUseReceiver {
    fn new(
        routed_dictionaries: Vec<(Arc<Dictionary>, EventStreamFilter)>,
        target_component: Arc<ComponentInstance>,
    ) -> (Arc<Connector>, Self) {
        let (receiver, connector) = Connector::new();
        let weak_target_component = target_component.as_weak();
        (connector, Self { routed_dictionaries, weak_target_component, receiver })
    }

    async fn run(self) {
        while let Some(channel) = self.receiver.receive().await {
            let Ok(target_component) = self.weak_target_component.upgrade() else {
                return;
            };
            let (hooks, events) = self.set_up_hooks(&target_component).await;
            target_component.execution_scope.spawn(Self::handle_stream(channel, events, hooks));
        }
    }

    /// Creates and registers the necessary hooks for us to observe the events that the client
    /// wants to see. Returns the hooks, which must be kept alive while the client is connected,
    /// and the stream of events to deliver to the client.
    async fn set_up_hooks(
        &self,
        target_component: &Arc<ComponentInstance>,
    ) -> (Vec<Arc<HookObserver>>, BoxStream<'static, fcomponent::Event>) {
        let mut hooks = vec![];
        let mut capability_requested_streams = vec![];
        let (mpsc_sender, mpsc_receiver) = mpsc::unbounded();
        for (dictionary, filter) in &self.routed_dictionaries {
            let cap = dictionary.get("event_stream_route_metadata").expect("missing metadata");
            let bytes = match cap {
                Capability::Data(data) => match &data {
                    Data::Bytes(bytes) => bytes.clone(),
                    _ => panic!("invalid event route metadata"),
                },
                _ => panic!("invalid event route metadata"),
            };
            let route_metadata: finternal::EventStreamRouteMetadata =
                fidl::unpersist(&bytes).expect("invalid event stream route metadata");
            let capability_name = match dictionary.get("event_stream_name") {
                Some(Capability::Data(data)) => match &data {
                    Data::String(name) => name.clone(),
                    other_value => {
                        panic!(
                            "missing or unexpected value for event_stream_name: {:?}",
                            other_value
                        )
                    }
                },
                other_value => {
                    panic!("missing or unexpected value for event_stream_name: {:?}", other_value)
                }
            };
            let event_type =
                EventType::try_from(capability_name.to_string()).expect("invalid event type");
            if event_type == EventType::CapabilityRequested {
                let Ok(resolved_state) = target_component.lock_resolved_state().await else {
                    // The component must have been shut down between when we got this connection
                    // and this moment. Since we're in a task group tied to the component, we'll
                    // surely stop execution any moment now. Let's just ignore this event, as
                    // that's the easiest thing to do here.
                    continue;
                };
                let Some(names) = names_from_filter(filter) else {
                    panic!("missing filter?");
                };
                let (_hook, capability_requested_receiver_lock) = resolved_state
                    .capability_requested_receivers
                    .get(&names)
                    .expect("missing capability requested receiver")
                    .clone();
                Self::maybe_send_component_manager_inspect_event(
                    target_component.execution_scope.clone(),
                    &mpsc_sender,
                    target_component.context.inspector(),
                    &route_metadata.scope_moniker,
                    filter,
                );
                if let Some(log_sink) = Self::maybe_send_component_manager_log_sink_event(
                    &mpsc_sender,
                    target_component.context.runtime_config().log_destination,
                    &route_metadata.scope_moniker,
                    filter,
                ) {
                    target_component.execution_scope.spawn(klog::use_log_sink(log_sink));
                }
                capability_requested_streams
                    .push(capability_requested_events(capability_requested_receiver_lock));
            } else {
                let native_scope = route_metadata.scope.as_ref().map(|s| {
                    let native_box: Box<[cm_rust::EventScope]> = s.clone().fidl_into_native();
                    native_box.into_vec()
                });

                let parsed_scope_moniker = route_metadata
                    .scope_moniker
                    .as_ref()
                    .map(|s| s.parse().expect("valid moniker"))
                    .unwrap_or(ExtendedMoniker::ComponentManager);

                let hook_observer = Arc::new(HookObserver {
                    event_type,
                    subscriber: target_component.moniker.clone(),
                    sender: mpsc_sender.clone(),
                    weak_scope: target_component.execution_scope.as_weak(),
                    filter: filter.clone(),
                    native_scope,
                    parsed_scope_moniker,
                });
                target_component.hooks.install(hook_observer.hooks());
                hooks.push(hook_observer);
            }
        }
        // Events are only taken from the component's capability requested receivers when they're
        // needed to answer the client, so the events that this connection doesn't deliver are left
        // in the receivers for the next connection.
        let events =
            stream::select(mpsc_receiver, stream::select_all(capability_requested_streams));
        (hooks, events.boxed())
    }

    async fn handle_stream(
        channel: zx::Channel,
        receiver: BoxStream<'static, fcomponent::Event>,
        _hooks: Vec<Arc<HookObserver>>,
    ) {
        let mut stream = fcomponent::EventStreamRequestStream::from_channel(
            fidl::AsyncChannel::from_channel(channel),
        );
        let control_handle = stream.control_handle();
        let mut receiver = pin!(receiver.peekable());
        while let Some(result) = stream.next().await {
            match result {
                Err(_err) => return,
                Ok(fcomponent::EventStreamRequest::WaitForReady { responder, .. }) => {
                    let _ = responder.send();
                }
                Ok(fcomponent::EventStreamRequest::GetNext { responder, .. }) => {
                    // Stop waiting for events if the client closes the channel. Otherwise we
                    // would take the next events that arrive and drop them, and until then the
                    // component's capability requested receivers would stay locked by this
                    // connection, so a new connection couldn't take any events from them.
                    let next_events = pin!(Self::get_next_events(&mut receiver));
                    let events =
                        match future::select(pin!(control_handle.on_closed()), next_events).await {
                            Either::Left(_) => return,
                            Either::Right((Some(events), _)) => events,
                            Either::Right((None, _)) => {
                                // If we fail to get more events, then all of our senders have
                                // been closed. This is likely due to the target component
                                // shutting down.
                                return;
                            }
                        };
                    let _ = responder.send(events);
                }
            }
        }
    }

    /// Returns the next set of events from `receiver`. The returned vector will have at least one
    /// event, and not be too large to fit into a channel message. Once the first event is found,
    /// it will keep pulling events from `receiver` until it is empty (or our vector is full) and
    /// then return.
    ///
    /// Returns `None` if `receiver` is closed.
    async fn get_next_events(
        receiver: &mut Pin<&mut Peekable<BoxStream<'static, fcomponent::Event>>>,
    ) -> Option<Vec<fcomponent::Event>> {
        let mut bytes_used = 0;
        let mut handles_used = 0;
        let mut events = vec![];
        loop {
            let next_event = receiver.as_mut().peek().await?;
            let measure_tape = next_event.measure();
            bytes_used += measure_tape.num_bytes;
            handles_used += measure_tape.num_handles;
            if bytes_used > ZX_CHANNEL_MAX_MSG_BYTES as usize
                || handles_used > ZX_CHANNEL_MAX_MSG_HANDLES as usize
            {
                return Some(events);
            }
            events.push(receiver.next().await.expect("peek() said that the next item exists"));
            match futures::poll!(receiver.as_mut().peek()) {
                Poll::Pending => {
                    // There are no more events queued up in our receiver right now, and it's
                    // better to get events to the client quickly than to wait for us to fill our
                    // buffer. Let's return what we have.
                    return Some(events);
                }
                Poll::Ready(_) => {
                    // There's another event ready for us! Let's loop so we can process it.
                }
            }
        }
    }

    /// When a component is connecting to a capability requested event stream that has the inspect
    /// sink within its filter, we want to provide that component with component manager's inspect
    /// sink. This function will check to see if these conditions apply, and then generate that
    /// event if so.
    fn maybe_send_component_manager_inspect_event(
        scope: ExecutionScope,
        sender: &mpsc::UnboundedSender<fcomponent::Event>,
        inspector: &Inspector,
        event_stream_scope_moniker: &Option<String>,
        filter: &EventStreamFilter,
    ) {
        if !Self::receives_component_manager_event(
            event_stream_scope_moniker,
            filter,
            InspectSinkMarker::PROTOCOL_NAME,
        ) {
            return;
        }
        let (client, server) = fidl::endpoints::create_endpoints();
        let Some(server_task) =
            publish(inspector, PublishOptions::default().on_inspect_sink_client(client))
        else {
            log::warn!("failed to publish component manager inspect tree");
            return;
        };
        scope.spawn(server_task);

        let event =
            Self::component_manager_event(InspectSinkMarker::PROTOCOL_NAME, server.into_channel());
        let _ = sender.unbounded_send(event);
    }

    /// When component manager writes its own logs to the debuglog and a component is connecting
    /// to a capability requested event stream that has the log sink within its filter, we want
    /// that component to receive those logs instead. This function will check to see if these
    /// conditions apply, and then generate that event if so. It returns component manager's end
    /// of the log sink connection.
    fn maybe_send_component_manager_log_sink_event(
        sender: &mpsc::UnboundedSender<fcomponent::Event>,
        log_destination: finternal::LogDestination,
        event_stream_scope_moniker: &Option<String>,
        filter: &EventStreamFilter,
    ) -> Option<ClientEnd<LogSinkMarker>> {
        // With any other destination the logs already go to a log sink, the one in component
        // manager's namespace.
        if log_destination != finternal::LogDestination::Klog
            || !Self::receives_component_manager_event(
                event_stream_scope_moniker,
                filter,
                LogSinkMarker::PROTOCOL_NAME,
            )
        {
            return None;
        }
        let (client, server) = fidl::endpoints::create_endpoints();
        let event =
            Self::component_manager_event(LogSinkMarker::PROTOCOL_NAME, server.into_channel());
        let _ = sender.unbounded_send(event);
        Some(client)
    }

    /// Returns whether a capability requested event stream is given the event for component
    /// manager's own connection to `protocol`: it has to be scoped to the root and have
    /// `protocol` within its filter.
    fn receives_component_manager_event(
        event_stream_scope_moniker: &Option<String>,
        filter: &EventStreamFilter,
        protocol: &str,
    ) -> bool {
        event_stream_scope_moniker.is_none()
            && names_from_filter(filter)
                .is_some_and(|names| names.iter().any(|name| name.as_str() == protocol))
    }

    /// Returns the capability requested event for component manager's own connection to
    /// `protocol`, of which `capability` is the server end.
    fn component_manager_event(protocol: &str, capability: zx::Channel) -> fcomponent::Event {
        fcomponent::Event {
            header: Some(fcomponent::EventHeader {
                event_type: Some(EventType::CapabilityRequested.into()),
                moniker: Some(ExtendedMoniker::ComponentManager.to_string()),
                component_url: Some("file:///bin/component_manager".to_string()),
                timestamp: Some(zx::BootInstant::get()),
                ..Default::default()
            }),
            payload: Some(fcomponent::EventPayload::CapabilityRequested(
                fcomponent::CapabilityRequestedPayload {
                    name: Some(protocol.to_string()),
                    capability: Some(capability),
                    ..Default::default()
                },
            )),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use cm_rust::DictionaryValue;
    use std::collections::BTreeMap;
    use test_case::test_case;

    // Returns whether the event was sent. If it was, checks what it says.
    #[test_case(
        finternal::LogDestination::Klog, None, LogSinkMarker::PROTOCOL_NAME => true;
        "debuglog and root stream"
    )]
    #[test_case(
        finternal::LogDestination::Syslog, None, LogSinkMarker::PROTOCOL_NAME => false;
        "component manager has a log sink"
    )]
    #[test_case(
        finternal::LogDestination::Klog, Some("core"), LogSinkMarker::PROTOCOL_NAME => false;
        "stream is scoped below the root"
    )]
    #[test_case(
        finternal::LogDestination::Klog, None, InspectSinkMarker::PROTOCOL_NAME => false;
        "log sink is not in the filter"
    )]
    #[fuchsia::test(add_test_attr = false)]
    fn component_manager_log_sink_event(
        log_destination: finternal::LogDestination,
        scope_moniker: Option<&str>,
        protocol_in_filter: &str,
    ) -> bool {
        let (sender, mut receiver) = mpsc::unbounded();
        let filter = Some(BTreeMap::from([(
            "name".to_string(),
            DictionaryValue::Str(protocol_in_filter.to_string()),
        )]));

        let log_sink = EventStreamUseReceiver::maybe_send_component_manager_log_sink_event(
            &sender,
            log_destination,
            &scope_moniker.map(String::from),
            &filter,
        );

        let Some(log_sink) = log_sink else {
            assert_matches!(receiver.next().now_or_never(), None);
            return false;
        };
        let event = receiver.next().now_or_never().flatten().expect("event was sent");
        assert_eq!(event.header.unwrap().moniker.unwrap(), "<component_manager>");
        assert_matches!(
            event.payload,
            Some(fcomponent::EventPayload::CapabilityRequested(
                fcomponent::CapabilityRequestedPayload {
                    name: Some(name),
                    capability: Some(capability),
                    ..
                }
            )) if name == LogSinkMarker::PROTOCOL_NAME
                && capability.basic_info().unwrap().koid
                    == log_sink.channel().basic_info().unwrap().related_koid
        );
        true
    }
}
