// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, format_err};
use detachable_map::DetachableMap;
use fidl_fuchsia_bluetooth_bredr as bredr;
use fidl_fuchsia_bluetooth_bredr_test as bredr_test;
use fuchsia_bluetooth::profile::{Psm, ServiceDefinition};
use fuchsia_bluetooth::types::{Channel, PeerId};
use fuchsia_sync::RwLock;
use futures::Future;
use futures::stream::StreamExt;
use log::{info, warn};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod search;
pub mod service;

use self::search::SearchSet;
use self::service::{RegistrationHandle, ServiceSet};
use crate::profile::{build_l2cap_descriptor, parse_local_service_definitions};
use crate::types::ServiceRecord;

/// Default SDU size the peer is capable of accepting. This is chosen as the default
/// max size of the underlying fuchsia_bluetooth::Channel, as this is sufficient for
/// audio streaming.
const DEFAULT_TX_SDU_SIZE: usize = Channel::DEFAULT_MAX_TX;

/// Wrapper around either a `ConnectionReceiver2Proxy` or the deprecated `ConnectionReceiverProxy`.
#[derive(Clone, Debug)]
pub enum ConnectionReceiverClient {
    V2(bredr::ConnectionReceiver2Proxy),
    V1(bredr::ConnectionReceiverProxy),
}

impl ConnectionReceiverClient {
    pub fn connected(
        &self,
        peer_id: PeerId,
        channel: bredr::Channel,
        protocol: &[bredr::ProtocolDescriptor],
    ) -> Result<(), fidl::Error> {
        match self {
            Self::V2(proxy) => {
                let _ = proxy
                    .connected(bredr::ConnectionReceiver2ConnectedRequest {
                        peer_id: Some(peer_id.into()),
                        channel: Some(channel),
                        protocol: Some(protocol.to_vec()),
                        ..Default::default()
                    })
                    .check()?;
                Ok(())
            }
            Self::V1(proxy) => proxy.connected(&peer_id.into(), channel, protocol),
        }
    }

    fn take_closed_fut(&self) -> impl Future<Output = ()> + use<> {
        enum EventStream {
            V2(bredr::ConnectionReceiver2EventStream),
            V1(bredr::ConnectionReceiverEventStream),
        }
        let stream = match self {
            Self::V2(proxy) => EventStream::V2(proxy.take_event_stream()),
            Self::V1(proxy) => EventStream::V1(proxy.take_event_stream()),
        };
        async move {
            match stream {
                EventStream::V2(mut s) => {
                    while let Some(event) = s.next().await {
                        if let Ok(bredr::ConnectionReceiver2Event::OnRevoke {}) = event {
                            break;
                        }
                    }
                }
                EventStream::V1(mut s) => {
                    while let Some(event) = s.next().await {
                        if let Ok(bredr::ConnectionReceiverEvent::OnRevoke {}) = event {
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// The primary object that represents a peer in the piconet.
/// `MockPeer` facilitates the registering, advertising, and connecting of services
/// for a peer.
/// Each `MockPeer` contains it's own NestedEnvironment, allowing for the sandboxed
/// starting of profiles.
pub struct MockPeer {
    /// The unique identifier for this peer.
    id: PeerId,

    /// The PeerObserver relay for this peer. This is used to send updates about this peer.
    /// If not set, no updates will be relayed.
    observer: Option<bredr_test::PeerObserverProxy>,

    /// Manages the active searches for this peer.
    search_mgr: Arc<RwLock<SearchSet>>,

    /// The ServiceSet handles the registration and unregistration of services
    /// that this peer provides.
    service_mgr: Arc<RwLock<ServiceSet>>,

    /// Outstanding advertised services and their connection receivers.
    services: DetachableMap<RegistrationHandle, ConnectionReceiverClient>,

    /// Optional handler to receive `AudioOffloadExt` server ends for channels created for this
    /// peer.
    audio_offload_handler: Option<bredr_test::AudioOffloadHandlerProxy>,
}

impl MockPeer {
    pub fn new(id: PeerId, observer: Option<bredr_test::PeerObserverProxy>) -> Self {
        // TODO(https://fxbug.dev/42133093): If provided, take event stream of `observer` and listen for close.
        Self {
            id,
            observer,
            search_mgr: Arc::new(RwLock::new(SearchSet::new())),
            service_mgr: Arc::new(RwLock::new(ServiceSet::new(id))),
            services: DetachableMap::new(),
            audio_offload_handler: None,
        }
    }

    pub fn set_audio_offload_handler(&mut self, handler: bredr_test::AudioOffloadHandlerProxy) {
        self.audio_offload_handler = Some(handler);
    }

    /// Attaches an `AudioOffloadExt` endpoint to `channel` if an offload handler is registered for
    /// this peer.
    pub fn maybe_attach_audio_offload(&self, remote_peer: PeerId, channel: &mut bredr::Channel) {
        let Some(handler) = self.audio_offload_handler.as_ref() else {
            return;
        };
        let (client, server) = fidl::endpoints::create_endpoints::<bredr::AudioOffloadExtMarker>();
        let request = bredr_test::AudioOffloadHandlerNewChannelRequest {
            peer_id: Some(remote_peer.into()),
            offload: Some(server),
            ..Default::default()
        };
        if let Err(e) = handler.new_channel(request) {
            warn!(
                peer_id:% = self.id,
                remote_peer:%,
                e:?;
                "Failed to notify AudioOffloadHandler"
            );
            return;
        }
        channel.ext_audio_offload = Some(client);
    }

    pub fn peer_id(&self) -> PeerId {
        self.id
    }

    /// Returns the set of active searches, identified by their Service Class ID.
    pub fn get_active_searches(&self) -> HashSet<bredr::ServiceClassProfileIdentifier> {
        self.search_mgr.read().get_active_searches()
    }

    /// Returns the advertised services of this peer that conform to the provided `ids`.
    pub fn get_advertised_services(
        &self,
        ids: &HashSet<bredr::ServiceClassProfileIdentifier>,
    ) -> HashMap<bredr::ServiceClassProfileIdentifier, Vec<ServiceRecord>> {
        self.service_mgr.read().get_service_records(ids)
    }

    /// Notifies the `observer` with the ServiceFound update from the ServiceRecord.
    fn relay_service_found(observer: &bredr_test::PeerObserverProxy, record: ServiceRecord) {
        let response = record.to_service_found_response().unwrap();
        let _ = observer.service_found(
            &response.id.into(),
            response.protocol.as_deref(),
            &response.attributes,
        );
    }

    /// Notifies the `observer` with the connection on `psm` established by peer `other`.
    fn relay_connected(
        observer: &bredr_test::PeerObserverProxy,
        other: PeerId,
        protocol: Vec<bredr::ProtocolDescriptor>,
    ) {
        let _ = observer.peer_connected(&other.into(), &protocol);
    }

    /// Notifies all the searches for service class `id` with the published
    /// services in `services`.
    /// The relevant services of a peer are provided in `services`.
    /// If the ServiceFound response was successful, relays the data to the PeerObserver.
    pub fn notify_searches(
        &mut self,
        id: &bredr::ServiceClassProfileIdentifier,
        services: Vec<ServiceRecord>,
    ) {
        let proxy = self.observer.clone();
        let mut w_search_mgr = self.search_mgr.write();
        for service in &services {
            let notifs = w_search_mgr.notify_searches(id, service.clone());
            // Relay the number of searches notified to the observer.
            if let Some(proxy) = proxy.as_ref() {
                for _ in 0..notifs {
                    Self::relay_service_found(proxy, service.clone());
                }
            }
        }
    }

    /// Attempts to register the services, as a group, specified by `services`.
    ///
    /// Returns the registered service definitions Service Class identifiers for
    /// the services. Returns a Future that should be polled to clean up the advertisement on
    /// termination.
    /// Returns an Error if any service in the provided `services` are invalid, or if
    /// registration with the ServiceSet failed.
    pub fn new_advertisement(
        &mut self,
        services: Vec<bredr::ServiceDefinition>,
        proxy: ConnectionReceiverClient,
    ) -> Result<
        (
            Vec<bredr::ServiceDefinition>,
            HashSet<bredr::ServiceClassProfileIdentifier>,
            impl Future<Output = ()> + use<>,
        ),
        Error,
    > {
        let mut local_defs = ServiceDefinition::try_from_fidl(&services)?;
        let (registration_handle, ids) = {
            let mut service_mgr = self.service_mgr.write();
            service_mgr.assign_dynamic_psms(&mut local_defs)?;
            let service_records = parse_local_service_definitions(&local_defs)?;
            let registration_handle = service_mgr
                .register_service(service_records)
                .ok_or_else(|| format_err!("Registration of services failed"))?;
            let ids = service_mgr
                .get_service_ids_for_registration_handle(&registration_handle)
                .cloned()
                .unwrap_or_default();
            (registration_handle, ids)
        };
        let registered_services = ServiceDefinition::try_into_fidl(&local_defs)?;
        let event_closed_fut = proxy.take_closed_fut();

        if let Some(s) = self.services.insert(registration_handle, proxy) {
            warn!("Replaced a service at {}: {:?}", registration_handle, s);
        }
        let closed_fut = {
            let peer_id = self.id.clone();
            let reg_handle_clone = registration_handle.clone();
            let detached_service = self.services.get(&registration_handle).expect("just added");
            let service_mgr_clone = self.service_mgr.clone();
            async move {
                event_closed_fut.await;
                detached_service.detach();
                let removed = service_mgr_clone.write().unregister_service(&reg_handle_clone);
                info!(peer_id:%, removed:?; "Unregistered service advertisement");
            }
        };
        Ok((registered_services, ids, closed_fut))
    }

    /// Creates a new connection between this peer and the `other` peer.
    ///
    /// `other` specifies the PeerId of the peer initiating the connection.
    /// `psm` is the L2CAP PSM number of the connection.
    ///
    /// Returns the created Channel if the provided `psm` is valid.
    pub fn new_connection(&self, other: PeerId, psm: Psm) -> Result<bredr::Channel, Error> {
        let reg_handle = self
            .service_mgr
            .read()
            .psm_registered(psm)
            .ok_or_else(|| format_err!("PSM {:?} not registered", psm))?;
        let proxy = self
            .services
            .get(&reg_handle)
            .and_then(|p| p.upgrade())
            .ok_or_else(|| format_err!("Connection receiver doesn't exist"))?;

        // Build the L2CAP descriptor and notify the receiver.
        let protocol = build_l2cap_descriptor(psm);
        let (local, remote) = Channel::create_socket_pair_with_max_tx(DEFAULT_TX_SDU_SIZE);
        let mut remote: bredr::Channel = remote.try_into()?;
        self.maybe_attach_audio_offload(other, &mut remote);
        proxy.connected(other, remote, &protocol)?;

        // Notify observer relay of the connection.
        let _ = self.observer.as_ref().map(|o| Self::relay_connected(o, other, protocol));

        local.try_into().map_err(|e| format_err!("{e:?}"))
    }

    /// Registers a new search for the provided `service_uuid`.
    /// Returns a future that should be polled in order to remove the search
    /// when `proxy` is closed.
    pub fn new_search(
        &mut self,
        service_uuid: bredr::ServiceClassProfileIdentifier,
        attr_ids: Vec<u16>,
        proxy: bredr::SearchResultsProxy,
    ) -> impl Future<Output = ()> + use<> {
        let search_stream = proxy.take_event_stream();

        let search_handle = {
            let mut w_search_mgr = self.search_mgr.write();
            w_search_mgr.add(service_uuid, attr_ids, proxy)
        };

        let peer_id = self.id.clone();
        let uuid = service_uuid.clone();
        let search_mgr_clone = self.search_mgr.clone();
        let closed_fut = async move {
            let _ = search_stream.map(|_| ()).collect::<()>().await;
            if search_mgr_clone.write().remove(search_handle) {
                info!(peer_id:%, uuid:?; "Unregistering service search");
            }
        };

        closed_fut
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use bt_rfcomm::ServerChannel;
    use bt_rfcomm::profile::{is_rfcomm_protocol, server_channel_from_protocol};
    use fidl::endpoints::{RequestStream, create_proxy_and_stream};
    use fidl_fuchsia_bluetooth as fidl_bt;
    use fuchsia_async as fasync;
    use fuchsia_bluetooth::profile::{GOEP_L2CAP_PSM_ATTRIBUTE, ProtocolDescriptor};
    use futures::task::Poll;
    use std::pin::pin;

    use crate::profile::tests::{
        a2dp_service_definition, obex_rfcomm_service_definition, rfcomm_service_definition,
    };
    use crate::types::RegisteredServiceId;

    fn create_mock_peer(
        id: PeerId,
    ) -> Result<(MockPeer, bredr_test::PeerObserverRequestStream), Error> {
        let (proxy, stream) = create_proxy_and_stream::<bredr_test::PeerObserverMarker>();
        Ok((MockPeer::new(id, Some(proxy)), stream))
    }

    /// Builds and registers a search for an `id` with no attributes.
    /// Returns 1) The RequestStream used to process search results and 2) A future
    /// that signals the termination of the service search.
    fn build_and_register_search(
        mock_peer: &mut MockPeer,
        id: bredr::ServiceClassProfileIdentifier,
    ) -> (bredr::SearchResultsRequestStream, impl Future<Output = ()> + use<>) {
        let (client, stream) = create_proxy_and_stream::<bredr::SearchResultsMarker>();
        let search_fut = mock_peer.new_search(id, vec![], client);
        (stream, search_fut)
    }

    /// Builds and registers an A2DP Sink service advertisement.
    /// Returns a receiver for incoming L2CAP connections, the registered service definitions and
    /// IDs, and Future to clean up the advertisement on termination.
    fn build_and_register_service(
        mock_peer: &mut MockPeer,
    ) -> (
        bredr::ConnectionReceiver2RequestStream,
        Vec<bredr::ServiceDefinition>,
        HashSet<bredr::ServiceClassProfileIdentifier>,
        impl Future<Output = ()> + use<>,
    ) {
        // Build the A2DP Sink Service Definition.
        let (a2dp_def, expected_record) = a2dp_service_definition(Psm::new(bredr::PSM_AVDTP));

        // Register the service.
        let (receiver, stream) = create_proxy_and_stream::<bredr::ConnectionReceiver2Marker>();
        let (registered, svc_ids, closed_fut) = mock_peer
            .new_advertisement(vec![a2dp_def], ConnectionReceiverClient::V2(receiver))
            .expect("advertisement is ok");
        assert_eq!(expected_record.service_ids().clone(), svc_ids);

        (stream, registered, svc_ids, closed_fut)
    }

    /// Expects a ServiceFound call to the `stream` for the `other_peer`. Returns the primary
    /// protocol associated with the service.
    ///
    /// Panics if the call doesn't happen.
    fn expect_search_service_found(
        exec: &mut fasync::TestExecutor,
        stream: &mut bredr::SearchResultsRequestStream,
        other_peer: PeerId,
    ) -> Option<Vec<ProtocolDescriptor>> {
        let service_found_fut = stream.select_next_some();
        let mut service_found_fut = pin!(service_found_fut);

        match exec.run_until_stalled(&mut service_found_fut) {
            Poll::Ready(Ok(bredr::SearchResultsRequest::ServiceFound {
                peer_id,
                protocol,
                responder,
                ..
            })) => {
                let _ = responder.send();
                assert_eq!(other_peer, peer_id.into());
                protocol
                    .map(|p| p.iter().map(|p| ProtocolDescriptor::try_from(p).unwrap()).collect())
            }
            x => panic!("Expected ServiceFound request but got: {:?}", x),
        }
    }

    /// Expects a ServiceFound event on the observer `stream` for the `other_peer`.
    /// Panics if the call doesn't happen.
    fn expect_observer_service_found(
        exec: &mut fasync::TestExecutor,
        stream: &mut bredr_test::PeerObserverRequestStream,
        other_peer: PeerId,
    ) {
        let observer_fut = stream.select_next_some();
        let mut observer_fut = pin!(observer_fut);

        match exec.run_until_stalled(&mut observer_fut) {
            Poll::Ready(Ok(bredr_test::PeerObserverRequest::ServiceFound {
                peer_id,
                responder,
                ..
            })) => {
                let _ = responder.send();
                assert_eq!(other_peer, peer_id.into());
            }
            x => panic!("Expected ServiceFound request but got: {:?}", x),
        }
    }

    /// Tests registration of a new service followed by unregistration when the
    /// client drops the ConnectionReceiver.
    #[test]
    fn registered_service_is_unregistered_when_receiver_disconnects() {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(234);
        let (mut mock_peer, _observer_stream) = create_mock_peer(id).unwrap();

        let (stream, _registered, svc_ids, closed_fut) = build_and_register_service(&mut mock_peer);
        let mut closed_fut = pin!(closed_fut);
        assert!(exec.run_until_stalled(&mut closed_fut).is_pending());

        // Services should be advertised.
        let advertised_service_records = mock_peer.get_advertised_services(&svc_ids);
        assert_eq!(svc_ids, advertised_service_records.keys().cloned().collect());

        // Client decides to not advertise its service anymore by revoking the receiver stream.
        stream.control_handle().send_on_revoke().expect("valid fidl event");
        drop(stream);
        // This should signal termination to the `closed_fut`.
        assert!(exec.run_until_stalled(&mut closed_fut).is_ready());

        // Advertised services for the previously registered ServiceClassProfileIds should be gone.
        let advertised_service_records = mock_peer.get_advertised_services(&svc_ids);
        assert_eq!(HashSet::new(), advertised_service_records.keys().cloned().collect());
    }

    /// Tests the registration of a new service and establishing a connection
    /// over potentially registered PSMs.
    #[test]
    fn register_l2cap_service_with_connection_success() {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(2392);
        let (mut mock_peer, mut observer_stream) = create_mock_peer(id).unwrap();

        // Build the A2DP Sink Service Definition.
        let (mut stream, _registered, _svc_ids, _closed_fut) =
            build_and_register_service(&mut mock_peer);

        // There should be no connection updates yet.
        assert_matches!(exec.run_until_stalled(&mut stream.next()), Poll::Pending);

        // An incoming connection request for PSM_AVCTP is invalid because PSM_AVCTP has not
        // been registered as a service.
        let remote_peer = PeerId(987);
        assert_matches!(mock_peer.new_connection(remote_peer, Psm::AVCTP), Err(_));

        // An incoming connection request for PSM_AVDTP is valid, since it was registered
        // in `a2dp_def`. There should be a new connection request on the stream.
        assert_matches!(mock_peer.new_connection(remote_peer, Psm::AVDTP), Ok(_));
        match exec.run_until_stalled(&mut stream.next()) {
            Poll::Ready(Some(Ok(bredr::ConnectionReceiver2Request::Connected {
                payload,
                responder,
                ..
            }))) => {
                let _ = responder.send();
                assert_eq!(remote_peer, payload.peer_id.unwrap().into());
                let channel = payload.channel.unwrap();
                assert_eq!(channel.channel_mode, Some(fidl_bt::ChannelMode::Basic));
                assert_eq!(channel.max_tx_sdu_size, Some(DEFAULT_TX_SDU_SIZE as u16));
                assert_eq!(payload.protocol, Some(build_l2cap_descriptor(Psm::AVDTP)));
            }
            x => panic!("Expected Ready but got: {:?}", x),
        }
        // This should also be echo'ed on the observer.
        match exec.run_until_stalled(&mut observer_stream.next()) {
            Poll::Ready(Some(Ok(bredr_test::PeerObserverRequest::PeerConnected {
                peer_id,
                responder,
                ..
            }))) => {
                assert_eq!(remote_peer, peer_id.into());
                let _ = responder.send();
            }
            x => panic!("Expected Ready but got: {:?}", x),
        }
    }

    /// Tests the registration of new searches. There can be multiple searches for the
    /// same ServiceClassProfileIdentifier.
    /// Tests notifying the outstanding searches with an advertised service.
    #[test]
    fn register_multiple_searches_success() -> Result<(), Error> {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(2824);
        let (mut mock_peer, mut observer_stream) = create_mock_peer(id)?;

        // The new search should be stored.
        let (mut stream1, search1) = build_and_register_search(
            &mut mock_peer,
            bredr::ServiceClassProfileIdentifier::AudioSink,
        );
        let mut search1 = pin!(search1);
        let mut expected_searches: HashSet<_> =
            vec![bredr::ServiceClassProfileIdentifier::AudioSink].into_iter().collect();
        assert_eq!(expected_searches, mock_peer.get_active_searches());

        // Adding a search for the same Service Class ID is OK.
        let (mut stream2, search2) = build_and_register_search(
            &mut mock_peer,
            bredr::ServiceClassProfileIdentifier::AudioSink,
        );
        let mut search2 = pin!(search2);
        assert_eq!(expected_searches, mock_peer.get_active_searches());

        // Adding different search is OK.
        let (mut stream3, search3) = build_and_register_search(
            &mut mock_peer,
            bredr::ServiceClassProfileIdentifier::AvRemoteControl,
        );
        let mut search3 = pin!(search3);
        let _ = expected_searches.insert(bredr::ServiceClassProfileIdentifier::AvRemoteControl);
        assert_eq!(expected_searches, mock_peer.get_active_searches());

        // All three futures that listen for search termination should still be active.
        assert!(exec.run_until_stalled(&mut search1).is_pending());
        assert!(exec.run_until_stalled(&mut search2).is_pending());
        assert!(exec.run_until_stalled(&mut search3).is_pending());

        // Build a fake service as a registered record and notify any A2DP Sink searches.
        let other_peer = PeerId(999);
        let (_, mut record) = a2dp_service_definition(Psm::new(19));
        record.register_service_record(RegisteredServiceId::new(other_peer, 789)); // random
        let services = vec![record];
        mock_peer.notify_searches(&bredr::ServiceClassProfileIdentifier::AudioSink, services);

        // Only `stream1` and `stream2` correspond to searches for AudioSink.
        let _ = expect_search_service_found(&mut exec, &mut stream1, other_peer);
        let _ = expect_search_service_found(&mut exec, &mut stream2, other_peer);
        match exec.run_until_stalled(&mut stream3.next()) {
            Poll::Pending => {}
            x => panic!("Expected Pending but got: {:?}", x),
        }

        // Validate that the search results were observed by the PeerObserver for this MockPeer.
        // We expect the observer to be updated twice, since two different searches were notified.
        expect_observer_service_found(&mut exec, &mut observer_stream, other_peer);
        expect_observer_service_found(&mut exec, &mut observer_stream, other_peer);

        Ok(())
    }

    /// Tests that a service search is correctly terminated when the the client drops
    /// the ServerEnd of the SearchResults channel.
    #[test]
    fn service_search_terminates_when_client_disconnects() -> Result<(), Error> {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(5604);
        let (mut mock_peer, _observer_stream) = create_mock_peer(id)?;

        // The new search should be stored.
        let (stream1, search1) = build_and_register_search(
            &mut mock_peer,
            bredr::ServiceClassProfileIdentifier::AvRemoteControlTarget,
        );
        let mut search1 = pin!(search1);

        let expected_searches: HashSet<_> =
            vec![bredr::ServiceClassProfileIdentifier::AvRemoteControlTarget].into_iter().collect();
        assert_eq!(expected_searches, mock_peer.get_active_searches());
        assert!(exec.run_until_stalled(&mut search1).is_pending());

        // Client decides it doesn't want to search for AudioSink anymore.
        drop(stream1);
        assert!(exec.run_until_stalled(&mut search1).is_ready());
        assert_eq!(HashSet::new(), mock_peer.get_active_searches());

        Ok(())
    }

    /// Validates that a service search gets notified again when a client disconnects,
    /// reconnects, and re-advertises an identical service.
    #[test]
    fn service_search_gets_notified_when_service_re_registers() -> Result<(), Error> {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(9999);
        let (mut mock_peer, _observer_stream) = create_mock_peer(id)?;

        // Peer searches for A2DP Sink in the piconet.
        let (mut stream, _search) = build_and_register_search(
            &mut mock_peer,
            bredr::ServiceClassProfileIdentifier::AudioSink,
        );

        // Build a fake A2DP Sink service for some remote.
        let remote_peer = PeerId(2324);
        let random_handle = 889;
        let (_, mut record) = a2dp_service_definition(Psm::new(19));
        let mut record_clone = record.clone();

        // Register the record and notify the mock peer who's searching for it.
        record.register_service_record(RegisteredServiceId::new(remote_peer, random_handle));
        mock_peer.notify_searches(&bredr::ServiceClassProfileIdentifier::AudioSink, vec![record]);

        // Should be notified on the peer's search stream.
        let _ = expect_search_service_found(&mut exec, &mut stream, remote_peer);

        // The remote peer associated with the A2DP Sink service reconnects with an identical service.
        record_clone.register_service_record(RegisteredServiceId::new(remote_peer, random_handle));
        mock_peer
            .notify_searches(&bredr::ServiceClassProfileIdentifier::AudioSink, vec![record_clone]);

        // Even though it's an identical service, it should still be relayed to the `mock_peer`
        // because the `remote_peer` re-advertised it (e.g re-registered it).
        let _ = expect_search_service_found(&mut exec, &mut stream, remote_peer);

        Ok(())
    }

    #[test]
    fn rfcomm_connection_with_no_advertisement_returns_error() {
        let _exec = fasync::TestExecutor::new();

        // New mock peer with no RFCOMM advertisement.
        let id = PeerId(71);
        let (mock_peer, _observer_stream) = create_mock_peer(id).expect("valid mock peer");

        let other = PeerId(72);
        assert_matches!(mock_peer.new_connection(other, Psm::RFCOMM), Err(_));
    }

    #[test]
    fn rfcomm_connection_relayed_to_peer() {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(80);
        let (mut mock_peer, mut observer_stream) = create_mock_peer(id).expect("valid mock peer");

        // Register some RFCOMM service with a random channel number.
        let (rfcomm_def, _) =
            rfcomm_service_definition(ServerChannel::try_from(4).expect("valid channel"));
        let (receiver, mut stream) = create_proxy_and_stream::<bredr::ConnectionReceiver2Marker>();
        let _adv_args = mock_peer
            .new_advertisement(vec![rfcomm_def], ConnectionReceiverClient::V2(receiver))
            .expect("valid advertisement");

        // Some other peer wants to connect to the RFCOMM service.
        let other_peer = PeerId(81);
        let _other_channel =
            mock_peer.new_connection(other_peer, Psm::RFCOMM).expect("connection should work");

        // `mock_peer` should receive connection request.
        let _mock_peer_channel = match exec.run_until_stalled(&mut stream.next()) {
            Poll::Ready(Some(Ok(bredr::ConnectionReceiver2Request::Connected {
                payload,
                responder,
                ..
            }))) => {
                let _ = responder.send();
                assert_eq!(other_peer, payload.peer_id.unwrap().into());
                assert_eq!(payload.protocol, Some(build_l2cap_descriptor(Psm::RFCOMM)));
                payload.channel.unwrap()
            }
            x => panic!("Expected Connected but got: {:?}", x),
        };

        // Should be echoed on the observer.
        match exec.run_until_stalled(&mut observer_stream.next()) {
            Poll::Ready(Some(Ok(bredr_test::PeerObserverRequest::PeerConnected {
                peer_id,
                responder,
                ..
            }))) => {
                assert_eq!(other_peer, peer_id.into());
                let _ = responder.send();
            }
            x => panic!("Expected PeerConnected but got: {:?}", x),
        }
    }

    fn expect_l2cap_connected(
        exec: &mut fasync::TestExecutor,
        stream: &mut bredr::ConnectionReceiver2RequestStream,
        expected_peer: PeerId,
        expected_psm: Psm,
    ) {
        match exec.run_until_stalled(&mut stream.next()) {
            Poll::Ready(Some(Ok(bredr::ConnectionReceiver2Request::Connected {
                payload,
                responder,
                ..
            }))) => {
                let _ = responder.send();
                assert_eq!(expected_peer, payload.peer_id.unwrap().into());
                assert_eq!(payload.protocol, Some(build_l2cap_descriptor(expected_psm)));
            }
            x => panic!("Expected Connected but got: {:?}", x),
        }
    }

    fn expect_observer_connected(
        exec: &mut fasync::TestExecutor,
        observer_stream: &mut bredr_test::PeerObserverRequestStream,
        expected_peer: PeerId,
    ) {
        match exec.run_until_stalled(&mut observer_stream.next()) {
            Poll::Ready(Some(Ok(bredr_test::PeerObserverRequest::PeerConnected {
                peer_id,
                responder,
                ..
            }))) => {
                assert_eq!(expected_peer, peer_id.into());
                let _ = responder.send();
            }
            x => panic!("Expected PeerConnected but got: {:?}", x),
        }
    }

    #[test]
    fn goep_l2cap_psm_connection_relayed_to_peer() {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(80);
        let (mut mock_peer, mut observer_stream) = create_mock_peer(id).expect("valid mock peer");

        let goep_psm = Psm::new(0x1041);
        let obex_def = obex_rfcomm_service_definition(
            ServerChannel::try_from(4).expect("valid channel"),
            goep_psm,
        );
        let (receiver, mut stream) = create_proxy_and_stream::<bredr::ConnectionReceiver2Marker>();
        let (_registered, _svc_ids, closed_fut) = mock_peer
            .new_advertisement(vec![obex_def], ConnectionReceiverClient::V2(receiver))
            .expect("valid advertisement");
        let mut closed_fut = pin!(closed_fut);
        assert!(exec.run_until_stalled(&mut closed_fut).is_pending());

        // Connecting over the GOEP L2CAP PSM succeeds and relays the L2CAP descriptor.
        let other_peer = PeerId(81);
        let _other_channel =
            mock_peer.new_connection(other_peer, goep_psm).expect("connection should work");

        expect_l2cap_connected(&mut exec, &mut stream, other_peer, goep_psm);
        expect_observer_connected(&mut exec, &mut observer_stream, other_peer);

        // Revoking the advertisement unregisters the GOEP L2CAP PSM.
        stream.control_handle().send_on_revoke().expect("valid fidl event");
        drop(stream);
        assert!(exec.run_until_stalled(&mut closed_fut).is_ready());
        assert_matches!(mock_peer.new_connection(other_peer, goep_psm), Err(_));
    }

    #[test]
    fn dynamic_psm_obex_advertisement_assigns_psm_and_relays_connection() {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(80);
        let (mut mock_peer, mut observer_stream) = create_mock_peer(id).expect("valid mock peer");

        let obex_def = obex_rfcomm_service_definition(
            ServerChannel::try_from(4).expect("valid channel"),
            Psm::DYNAMIC,
        );
        let (receiver, mut stream) = create_proxy_and_stream::<bredr::ConnectionReceiver2Marker>();
        let (registered, svc_ids, closed_fut) = mock_peer
            .new_advertisement(vec![obex_def], ConnectionReceiverClient::V2(receiver))
            .expect("valid advertisement");
        let mut closed_fut = pin!(closed_fut);
        assert!(exec.run_until_stalled(&mut closed_fut).is_pending());

        let registered_local = ServiceDefinition::try_from(&registered[0]).expect("valid");
        let assigned_psm = registered_local.goep_l2cap_psm().expect("GOEP PSM assigned");
        assert_ne!(assigned_psm, Psm::DYNAMIC);

        let advertised = mock_peer.get_advertised_services(&svc_ids);
        let found = advertised[&bredr::ServiceClassProfileIdentifier::MessageAccessServer][0]
            .to_service_found_response()
            .expect("valid response");
        assert!(found.attributes.contains(&bredr::Attribute {
            id: Some(GOEP_L2CAP_PSM_ATTRIBUTE),
            element: Some(bredr::DataElement::Uint16(assigned_psm.into())),
            ..Default::default()
        }));

        let other_peer = PeerId(81);
        assert_matches!(mock_peer.new_connection(other_peer, Psm::DYNAMIC), Err(_));
        let _other_channel =
            mock_peer.new_connection(other_peer, assigned_psm).expect("connection should work");

        expect_l2cap_connected(&mut exec, &mut stream, other_peer, assigned_psm);
        expect_observer_connected(&mut exec, &mut observer_stream, other_peer);

        stream.control_handle().send_on_revoke().expect("valid fidl event");
        drop(stream);
        assert!(exec.run_until_stalled(&mut closed_fut).is_ready());
        assert_matches!(mock_peer.new_connection(other_peer, assigned_psm), Err(_));
    }

    #[test]
    fn dynamic_psm_primary_l2cap_advertisement_assigns_psm_and_relays_connection() {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(82);
        let (mut mock_peer, _observer_stream) = create_mock_peer(id).expect("valid mock peer");

        let (a2dp_def, _) = a2dp_service_definition(Psm::DYNAMIC);
        let (receiver, mut stream) = create_proxy_and_stream::<bredr::ConnectionReceiver2Marker>();
        let (registered, svc_ids, _closed_fut) = mock_peer
            .new_advertisement(vec![a2dp_def], ConnectionReceiverClient::V2(receiver))
            .expect("valid advertisement");

        let registered_local = ServiceDefinition::try_from(&registered[0]).expect("valid");
        let assigned_psm = registered_local.primary_psm().expect("primary PSM assigned");
        assert_ne!(assigned_psm, Psm::DYNAMIC);

        let advertised = mock_peer.get_advertised_services(&svc_ids);
        let found = advertised[&bredr::ServiceClassProfileIdentifier::AudioSink][0]
            .to_service_found_response()
            .expect("valid response");
        let found_protocols: Vec<ProtocolDescriptor> = found
            .protocol
            .unwrap()
            .iter()
            .map(|p| ProtocolDescriptor::try_from(p).unwrap())
            .collect();
        assert_eq!(
            fuchsia_bluetooth::profile::psm_from_protocol(&found_protocols),
            Some(assigned_psm)
        );

        let other_peer = PeerId(83);
        let _other_channel =
            mock_peer.new_connection(other_peer, assigned_psm).expect("connection should work");

        expect_l2cap_connected(&mut exec, &mut stream, other_peer, assigned_psm);
    }

    #[test]
    fn multiple_dynamic_psm_advertisements_assign_distinct_psms() {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(84);
        let (mut mock_peer, _observer_stream) = create_mock_peer(id).expect("valid mock peer");

        let (a2dp_def1, _) = a2dp_service_definition(Psm::DYNAMIC);
        let (receiver1, mut stream1) =
            create_proxy_and_stream::<bredr::ConnectionReceiver2Marker>();
        let (registered1, _svc_ids1, _closed1) = mock_peer
            .new_advertisement(vec![a2dp_def1], ConnectionReceiverClient::V2(receiver1))
            .expect("first advertisement");
        let psm1 = ServiceDefinition::try_from(&registered1[0]).unwrap().primary_psm().unwrap();

        let (a2dp_def2, _) = a2dp_service_definition(Psm::DYNAMIC);
        let (receiver2, mut stream2) =
            create_proxy_and_stream::<bredr::ConnectionReceiver2Marker>();
        let (registered2, _svc_ids2, _closed2) = mock_peer
            .new_advertisement(vec![a2dp_def2], ConnectionReceiverClient::V2(receiver2))
            .expect("second advertisement");
        let psm2 = ServiceDefinition::try_from(&registered2[0]).unwrap().primary_psm().unwrap();

        assert_ne!(psm1, psm2);

        let remote = PeerId(85);
        let _ch1 = mock_peer.new_connection(remote, psm1).expect("connect psm1");
        expect_l2cap_connected(&mut exec, &mut stream1, remote, psm1);
        assert_matches!(exec.run_until_stalled(&mut stream2.next()), Poll::Pending);

        let _ch2 = mock_peer.new_connection(remote, psm2).expect("connect psm2");
        expect_l2cap_connected(&mut exec, &mut stream2, remote, psm2);
    }

    #[test]
    fn rfcomm_advertisement_relayed_to_peer_search() {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(81);
        let (mut mock_peer, mut observer_stream) = create_mock_peer(id).expect("valid mock peer");

        // Peer searches for SPP services in the piconet.
        let (mut search_results, _search_fut) = build_and_register_search(
            &mut mock_peer,
            bredr::ServiceClassProfileIdentifier::SerialPort,
        );

        // Some random SPP service is discovered.
        let other_peer = PeerId(82);
        let random_handle = 1234;
        let random_rfcomm_channel = ServerChannel::try_from(5).expect("valid channel");
        let (_, mut spp_record) = rfcomm_service_definition(random_rfcomm_channel);
        spp_record.register_service_record(RegisteredServiceId::new(other_peer, random_handle));

        // Since the `mock_peer` is searching for SPP services, it should be notified of the service.
        mock_peer
            .notify_searches(&bredr::ServiceClassProfileIdentifier::SerialPort, vec![spp_record]);
        let discovered_protocol =
            expect_search_service_found(&mut exec, &mut search_results, other_peer)
                .expect("Should have protocol");
        assert!(is_rfcomm_protocol(&discovered_protocol));
        assert_eq!(server_channel_from_protocol(&discovered_protocol), Some(random_rfcomm_channel));

        // Should be echoed on the observer.
        expect_observer_service_found(&mut exec, &mut observer_stream, other_peer);
    }

    #[fuchsia::test]
    fn audio_offload_ext_attached_when_handler_registered() {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(90);
        let (mut mock_peer, _observer_stream) = create_mock_peer(id).expect("valid mock peer");
        let (mut conn_stream, _registered, _svc_ids, _closed_fut) =
            build_and_register_service(&mut mock_peer);

        let remote_peer = PeerId(91);

        // Without an AudioOffloadHandler, ext_audio_offload should be None.
        let _local = mock_peer.new_connection(remote_peer, Psm::AVDTP).expect("valid connection");
        match exec.run_until_stalled(&mut conn_stream.next()) {
            Poll::Ready(Some(Ok(bredr::ConnectionReceiver2Request::Connected {
                payload,
                responder,
                ..
            }))) => {
                let _ = responder.send();
                assert!(payload.channel.unwrap().ext_audio_offload.is_none());
            }
            x => panic!("Expected Connected but got: {:?}", x),
        }

        // Register an AudioOffloadHandler and connect again.
        let (handler_proxy, mut handler_stream) =
            create_proxy_and_stream::<bredr_test::AudioOffloadHandlerMarker>();
        mock_peer.set_audio_offload_handler(handler_proxy);

        let _local = mock_peer.new_connection(remote_peer, Psm::AVDTP).expect("valid connection");
        let offload_client = match exec.run_until_stalled(&mut conn_stream.next()) {
            Poll::Ready(Some(Ok(bredr::ConnectionReceiver2Request::Connected {
                payload,
                responder,
                ..
            }))) => {
                let _ = responder.send();
                payload
                    .channel
                    .unwrap()
                    .ext_audio_offload
                    .expect("ext_audio_offload should be present")
                    .into_proxy()
            }
            x => panic!("Expected Connected but got: {:?}", x),
        };

        let mut offload_server = match exec.run_until_stalled(&mut handler_stream.next()) {
            Poll::Ready(Some(Ok(bredr_test::AudioOffloadHandlerRequest::NewChannel {
                payload,
                ..
            }))) => {
                assert_eq!(payload.peer_id, Some(remote_peer.into()));
                payload.offload.expect("offload server_end present").into_stream()
            }
            x => panic!("Expected NewChannel but got: {:?}", x),
        };

        // Verify the client and server ends are wired together.
        let mut features_fut = offload_client.get_supported_features();
        assert!(exec.run_until_stalled(&mut features_fut).is_pending());
        match exec.run_until_stalled(&mut offload_server.next()) {
            Poll::Ready(Some(Ok(bredr::AudioOffloadExtRequest::GetSupportedFeatures {
                responder,
            }))) => {
                responder
                    .send(&bredr::AudioOffloadExtGetSupportedFeaturesResponse {
                        audio_offload_features: Some(vec![bredr::AudioOffloadFeatures::Sbc(
                            bredr::AudioSbcSupport::default(),
                        )]),
                        ..Default::default()
                    })
                    .unwrap();
            }
            x => panic!("Expected GetSupportedFeatures but got: {:?}", x),
        }
        let resp = match exec.run_until_stalled(&mut features_fut) {
            Poll::Ready(Ok(resp)) => resp,
            x => panic!("Expected GetSupportedFeatures response but got: {:?}", x),
        };
        assert_eq!(
            resp.audio_offload_features,
            Some(vec![bredr::AudioOffloadFeatures::Sbc(bredr::AudioSbcSupport::default())])
        );
    }
}
