// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_obex::profile::{goep_l2cap_psm_attribute, parse_obex_search_result};
use bt_rfcomm::ServerChannel;
use bt_rfcomm::profile::{rfcomm_connect_parameters, server_channel_from_protocol};
use fidl_fuchsia_bluetooth as fidl_bt;
use fidl_fuchsia_bluetooth_bredr as bredr;
use fuchsia_async::{DurationExt, TimeoutExt};
use fuchsia_bluetooth::profile::{
    Attribute, ProtocolDescriptor, Psm, ServiceDefinition, l2cap_connect_parameters,
    psm_from_protocol,
};
use fuchsia_bluetooth::types::{Channel, PeerId, Uuid};
use fuchsia_component_test::{Capability, RealmInstance};
use futures::SinkExt;
use futures::stream::StreamExt;
use mock_piconet_client::{BtProfileComponent, PiconetHarness, PiconetMember};
use profile_client::{ProfileClient, ProfileEvent};
use std::pin::pin;
use zx::MonotonicDuration;

/// RFCOMM component URL.
/// The RFCOMM component is a unique component in that it functions as a proxy for the
/// `fuchsia.bluetooth.bredr.Profile` protocol. Consequently, it both connects to and provides the
/// `fuchsia.bluetooth.bredr.Profile` protocol.
/// It only manages Profile requests that require RFCOMM - any non-RFCOMM requests
/// are relayed to the upstream `fuchsia.bluetooth.bredr.Profile` provider.
const RFCOMM_URL: &str = "fuchsia-pkg://fuchsia.com/bt-rfcomm-integration-tests#meta/bt-rfcomm.cm";

/// The moniker for the RFCOMM component under test.
const RFCOMM_MONIKER: &str = "bt-rfcomm";
/// The moniker for a mock piconet member.
const MOCK_PICONET_MEMBER_MONIKER: &str = "mock-peer";

/// Timeout for data received over an RFCOMM channel.
///
/// This time is expected to be:
///   a) sufficient to avoid flakes due to infra or resource contention
///   b) short enough to still provide useful feedback in those cases where asynchronous operations
///      fail
///   c) short enough to fail before the overall infra-imposed test timeout (currently 5 minutes)
const RFCOMM_CHANNEL_TIMEOUT: MonotonicDuration = MonotonicDuration::from_seconds(2 * 60);

/// Returns a valid SPP Service Definition.
/// See SPP V12 Table 6.1.
pub fn spp_service_definition() -> bredr::ServiceDefinition {
    bredr::ServiceDefinition {
        service_class_uuids: Some(vec![
            Uuid::new16(bredr::ServiceClassProfileIdentifier::SerialPort.into_primitive()).into(),
        ]),
        protocol_descriptor_list: Some(vec![
            bredr::ProtocolDescriptor {
                protocol: Some(bredr::ProtocolIdentifier::L2Cap),
                params: Some(vec![]), // Ignored for RFCOMM.
                ..Default::default()
            },
            bredr::ProtocolDescriptor {
                protocol: Some(bredr::ProtocolIdentifier::Rfcomm),
                params: Some(vec![]), // This will be populated by the RFCOMM component.
                ..Default::default()
            },
        ]),
        profile_descriptors: Some(vec![bredr::ProfileDescriptor {
            profile_id: Some(bredr::ServiceClassProfileIdentifier::SerialPort),
            major_version: Some(1),
            minor_version: Some(2),
            ..Default::default()
        }]),
        ..Default::default()
    }
}

fn example_obex_service_definition() -> bredr::ServiceDefinition {
    // MAP MNS-like definition which relies on OBEX over L2CAP (dynamic PSM) and RFCOMM.
    bredr::ServiceDefinition {
        service_class_uuids: Some(vec![
            Uuid::new16(
                bredr::ServiceClassProfileIdentifier::MessageNotificationServer.into_primitive(),
            )
            .into(),
        ]),
        protocol_descriptor_list: Some(vec![
            bredr::ProtocolDescriptor {
                protocol: Some(bredr::ProtocolIdentifier::L2Cap),
                params: Some(vec![]),
                ..Default::default()
            },
            bredr::ProtocolDescriptor {
                protocol: Some(bredr::ProtocolIdentifier::Rfcomm),
                params: Some(vec![]), // Assigned automatically.
                ..Default::default()
            },
            bredr::ProtocolDescriptor {
                protocol: Some(bredr::ProtocolIdentifier::Obex),
                params: Some(vec![]),
                ..Default::default()
            },
        ]),
        profile_descriptors: Some(vec![bredr::ProfileDescriptor {
            profile_id: Some(bredr::ServiceClassProfileIdentifier::MessageAccessProfile),
            major_version: Some(1),
            minor_version: Some(0),
            ..Default::default()
        }]),
        additional_attributes: Some(vec![(&goep_l2cap_psm_attribute(Psm::DYNAMIC)).into()]),
        ..Default::default()
    }
}

fn is_valid_dynamic_bredr_psm(psm: Psm) -> bool {
    let raw: u16 = psm.into();
    // Dynamic BR/EDR L2CAP PSMs must be in [0x1001, 0xFEFF] with upper-octet LSB 0 and
    // lower-octet LSB 1 (Core Spec v6.2, Vol 3, Part A, Sec 4.2).
    (0x1001..=0xFEFF).contains(&raw) && (raw & 0x0001) == 0x0001 && (raw & 0x0100) == 0x0000
}

async fn add_rfcomm_component(
    test_harness: &mut PiconetHarness,
    name: String,
) -> BtProfileComponent {
    let expose = vec![Capability::protocol::<bredr::ProfileMarker>().into()];
    test_harness
        .add_profile_with_capabilities(name, RFCOMM_URL.to_string(), None, vec![], expose)
        .await
        .expect("failed to add RFCOMM profile")
}

/// Builds the test topology for the RFCOMM integration tests. Returns the test realm, an observer
/// for bt-rfcomm, and a piconet member which can be driven by the test.
async fn setup_test_topology() -> (RealmInstance, BtProfileComponent, PiconetMember) {
    let mut test_harness = PiconetHarness::new().await;

    // Add a mock piconet member.
    let spec = test_harness
        .add_mock_piconet_member(MOCK_PICONET_MEMBER_MONIKER.to_string(), None)
        .await
        .expect("failed to add mock piconet member");
    // Add bt-rfcomm which is under test.
    let rfcomm = add_rfcomm_component(&mut test_harness, RFCOMM_MONIKER.to_string()).await;

    let test_topology = test_harness.build().await.unwrap();

    // Once the test realm has been built, we can grab the piconet member to be driven
    // by this test.
    let test_driven_peer = PiconetMember::new_from_spec(spec, &test_topology)
        .expect("failed to create piconet member from spec");

    (test_topology, rfcomm, test_driven_peer)
}

/// Returns a `ProfileClient` that uses the `Profile` capability exposed by `rfcomm_component` in
/// `topology` to advertise `service`.
async fn setup_profile_client(
    topology: &RealmInstance,
    rfcomm_component: &BtProfileComponent,
    service: bredr::ServiceDefinition,
) -> ProfileClient {
    let profile = rfcomm_component
        .connect_to_protocol::<bredr::ProfileMarker>(topology)
        .expect("Profile should be available");
    ProfileClient::advertise(profile, vec![service], fidl_bt::ChannelParameters::default()).unwrap()
}

fn parse_protocol_descriptors(protocol: &[bredr::ProtocolDescriptor]) -> Vec<ProtocolDescriptor> {
    protocol.iter().map(|p| ProtocolDescriptor::try_from(p).unwrap()).collect()
}

async fn expect_service_found(
    search_results: &mut bredr::SearchResultsRequestStream,
    expected_id: PeerId,
) -> (Vec<ProtocolDescriptor>, Vec<Attribute>) {
    let request = search_results.select_next_some().await.unwrap();
    let bredr::SearchResultsRequest::ServiceFound { peer_id, protocol, attributes, responder } =
        request
    else {
        panic!("unknown method")
    };
    assert_eq!(expected_id, peer_id.into());
    log::info!("Discovered service with protocol: {:?}", protocol);
    responder.send().unwrap();
    let protocol = parse_protocol_descriptors(&protocol.unwrap());
    let attributes = attributes.iter().map(|a| Attribute::try_from(a).unwrap()).collect();
    (protocol, attributes)
}

async fn expect_obex_peer_advertising(
    search_results: &mut bredr::SearchResultsRequestStream,
    expected_id: PeerId,
) -> (ServerChannel, Psm) {
    let (protocol, attributes) = expect_service_found(search_results, expected_id).await;
    let server_channel = server_channel_from_protocol(&protocol).expect("is rfcomm");
    let l2cap_psm = match parse_obex_search_result(&protocol, &attributes) {
        Some(bredr::ConnectParameters::L2cap(bredr::L2capParameters {
            psm: Some(psm), ..
        })) => Psm::new(psm),
        other => panic!("Expected L2CAP ConnectParameters from OBEX service, got: {other:?}"),
    };
    assert!(is_valid_dynamic_bredr_psm(l2cap_psm), "Invalid dynamic PSM: {l2cap_psm:?}");
    (server_channel, l2cap_psm)
}

async fn expect_peer_advertising(
    search_results: &mut bredr::SearchResultsRequestStream,
    expected_id: PeerId,
) -> ServerChannel {
    let (protocol, _) = expect_service_found(search_results, expected_id).await;
    server_channel_from_protocol(&protocol).expect("is rfcomm")
}

/// Tests that an RFCOMM-requesting client can register a service advertisement
/// which is discoverable by others in the piconet. If the client re-connects and
/// decides to re-advertise, the service should be discoverable.
#[fuchsia::test]
async fn register_rfcomm_service_advertisement_is_discovered() {
    let (test_topology, rfcomm_under_test, test_driven_peer) = setup_test_topology().await;

    // Poke at `bt-rfcomm` by registering a fake SPP client that uses the Profile protocol
    // provided by it.
    let spp_client =
        setup_profile_client(&test_topology, &rfcomm_under_test, spp_service_definition()).await;

    // Test driven member searches for SPP services.
    let mut search_results = test_driven_peer
        .register_service_search(bredr::ServiceClassProfileIdentifier::SerialPort, vec![])
        .unwrap();
    // We expect it to discover `spp_client's` service advertisement.
    let _ = expect_peer_advertising(&mut search_results, rfcomm_under_test.peer_id()).await;

    // For some reason, the SPP client disconnects (component termination, error, etc..).
    drop(spp_client);

    // Client coming back should be OK.
    let _spp_client2 =
        setup_profile_client(&test_topology, &rfcomm_under_test, spp_service_definition()).await;

    // We expect test driven member to discover `spp_client2s` service advertisement.
    let _ = expect_peer_advertising(&mut search_results, rfcomm_under_test.peer_id()).await;
}

#[fuchsia::test]
async fn multiple_rfcomm_clients_can_register_advertisements() {
    let (test_topology, rfcomm_under_test, test_driven_peer) = setup_test_topology().await;

    // Test driven member searches for SPP services.
    let mut search_results = test_driven_peer
        .register_service_search(bredr::ServiceClassProfileIdentifier::SerialPort, vec![])
        .unwrap();

    let _spp_client1 =
        setup_profile_client(&test_topology, &rfcomm_under_test, spp_service_definition()).await;
    // `spp_client1`'s advertisement should be discovered.
    let _ = expect_peer_advertising(&mut search_results, rfcomm_under_test.peer_id()).await;

    let _spp_client2 =
        setup_profile_client(&test_topology, &rfcomm_under_test, spp_service_definition()).await;
    // Because `bt-rfcomm` manages multiple RFCOMM service advertisements, we expect _2_ search
    // result events. This is because `bt-rfcomm` unregisters `_spp_client1`'s advertisement, groups
    // `_spp_client2`'s advertisement with it, and re-registers them together. As such, the new
    // "unified" advertisement consists of two services.
    let _ = expect_peer_advertising(&mut search_results, rfcomm_under_test.peer_id()).await;
    let _ = expect_peer_advertising(&mut search_results, rfcomm_under_test.peer_id()).await;

    // There should be no more search result events.
    assert!(futures::poll!(&mut search_results.next()).is_pending());
}

/// Verifies that the `send` RFCOMM channel can be written to and that the `data` is received by the
/// `receive` RFCOMM channel.
async fn send_and_expect_data(send: &mut Channel, receive: &mut Channel, data: Vec<u8>) {
    let write_fut = send.send(data.clone());
    let read_fut = receive
        .next()
        .on_timeout(RFCOMM_CHANNEL_TIMEOUT.after_now(), || Some(Err(fidl::Status::TIMED_OUT)));

    let (write_res, read_res) = futures::future::join(write_fut, read_fut).await;
    assert!(write_res.is_ok());
    let actual_bytes = read_res.expect("not closed").expect("is ok");
    assert_eq!(actual_bytes, data);
}

/// Tests the connection flow between two Fuchsia RFCOMM components. Each RFCOMM component is driven
/// by an example SPP client. Validates that data can be exchanged between the two clients after
/// establishment.
#[fuchsia::test]
async fn rfcomm_component_connecting_to_another_rfcomm_component() {
    let mut test_harness = PiconetHarness::new().await;

    // Define two RFCOMM components to be tested against each other.
    let rfcomm_name1 = "this-bt-rfcomm";
    let rfcomm_name2 = "other-bt-rfcomm";
    let mut this_rfcomm = add_rfcomm_component(&mut test_harness, rfcomm_name1.to_string()).await;
    let mut other_rfcomm = add_rfcomm_component(&mut test_harness, rfcomm_name2.to_string()).await;

    let test_topology = test_harness.build().await.expect("topology should build");

    // Client for RFCOMM #1 is SPP (both advertisement and search).
    let mut client1 =
        setup_profile_client(&test_topology, &this_rfcomm, spp_service_definition()).await;

    // Client for RFCOMM #2 searches for SPP peers - it should discover client #1.
    let other_rfcomm_proxy = other_rfcomm
        .connect_to_protocol::<bredr::ProfileMarker>(&test_topology)
        .expect("can connect to Profile");
    let (search_client, mut search_results) = fidl::endpoints::create_request_stream();
    other_rfcomm_proxy
        .search(bredr::ProfileSearchRequest {
            service_uuid: Some(bredr::ServiceClassProfileIdentifier::SerialPort),
            results: Some(search_client),
            ..Default::default()
        })
        .expect("can register search");

    // Client #1's advertisement should be discovered - should also be echoed on observer.
    let rfcomm_channel_number =
        expect_peer_advertising(&mut search_results, this_rfcomm.peer_id()).await;
    other_rfcomm
        .expect_observer_service_found_request(this_rfcomm.peer_id())
        .await
        .expect("observer event");

    // Client #2 can now connect via RFCOMM to Client #1.
    let params = rfcomm_connect_parameters(rfcomm_channel_number);
    let connect_fut = other_rfcomm_proxy.connect(&this_rfcomm.peer_id().into(), &params);
    let connect_fut = pin!(connect_fut);

    // Each client should be delivered one end of the RFCOMM channel.
    let (mut channel1, mut channel2): (Channel, Channel) =
        match futures::future::join(client1.next(), connect_fut).await {
            (Some(Ok(ProfileEvent::PeerConnected { id, channel, .. })), Ok(Ok(channel2))) => {
                assert_eq!(id, other_rfcomm.peer_id());
                (channel.try_into().unwrap(), channel2.try_into().unwrap())
            }
            x => panic!("Expected two channels, but got: {:?}", x),
        };
    // The connection request should be echoed on RFCOMM #1's observer since RFCOMM #2 initiated.
    this_rfcomm
        .expect_observer_connection_request(other_rfcomm.peer_id())
        .await
        .expect("should observe connection request");

    // Data can be exchanged in both directions.
    let data1 = vec![0x05, 0x06, 0x07, 0x08, 0x09];
    send_and_expect_data(&mut channel1, &mut channel2, data1).await;
    let data2 = vec![0x98, 0x97, 0x96, 0x95];
    send_and_expect_data(&mut channel2, &mut channel1, data2).await;
}

fn a2dp_service_definition(psm: Psm) -> bredr::ServiceDefinition {
    // Minimal Sink definition. Note: This is not a complete definition, but enough to register.
    bredr::ServiceDefinition {
        service_class_uuids: Some(vec![Uuid::new16(0x110B).into()]), // Audio Sink UUID
        protocol_descriptor_list: Some(vec![bredr::ProtocolDescriptor {
            protocol: Some(bredr::ProtocolIdentifier::L2Cap),
            params: Some(vec![bredr::DataElement::Uint16(psm.into())]),
            ..Default::default()
        }]),
        ..Default::default()
    }
}

/// Tests that a non-RFCOMM service advertisement can still be discovered when using the RFCOMM
/// component as an intermediary.
#[fuchsia::test]
async fn passthrough_advertisement_is_discovered() {
    let (test_topology, rfcomm_under_test, test_driven_peer) = setup_test_topology().await;

    // RFCOMM client advertises A2DP Sink - no RFCOMM needed.
    let profile = rfcomm_under_test
        .connect_to_protocol::<bredr::ProfileMarker>(&test_topology)
        .expect("Profile should be available");
    let a2dp = a2dp_service_definition(Psm::AVDTP);
    let _client = ProfileClient::advertise(
        profile.clone(),
        vec![a2dp],
        fidl_bt::ChannelParameters::default(),
    )
    .unwrap();

    // Test driven peer searches for A2DP Sink.
    let mut search_results = test_driven_peer
        .register_service_search(bredr::ServiceClassProfileIdentifier::AudioSink, vec![])
        .expect("can register search");
    // We expect it to discover `client's` service advertisement.
    let request = search_results.select_next_some().await.unwrap();
    let bredr::SearchResultsRequest::ServiceFound { peer_id, responder, .. } = request else {
        panic!("unknown method")
    };
    assert_eq!(rfcomm_under_test.peer_id(), peer_id.into());
    // Ack the response so that the `search_results` channel doesn't get full.
    responder.send().unwrap();
}

/// Tests that a non-RFCOMM service search can still discover an advertisement when using the RFCOMM
/// component as an intermediary.
#[fuchsia::test]
async fn passthrough_search_discovers_advertisement() {
    let (test_topology, rfcomm_under_test, test_driven_peer) = setup_test_topology().await;

    // Test-driven peer advertises A2DP Sink.
    let a2dp = a2dp_service_definition(Psm::AVDTP);
    let mut connect_requests = test_driven_peer
        .register_service_advertisement(vec![a2dp])
        .expect("can register advertisement");

    // RFCOMM client searches for A2DP Sink.
    let profile = rfcomm_under_test
        .connect_to_protocol::<bredr::ProfileMarker>(&test_topology)
        .expect("Profile should be available");
    let mut client = ProfileClient::new(profile.clone());
    let _ = client
        .add_search(bredr::ServiceClassProfileIdentifier::AudioSink, None)
        .expect("can register search");
    // We expect it to discover `test_driven_peer`s service advertisement.
    match client.next().await.unwrap() {
        Ok(ProfileEvent::SearchResult { id, .. }) => {
            assert_eq!(test_driven_peer.peer_id(), id);
        }
        x => panic!("Expected search result but got: {:?}", x),
    }

    // Passthrough L2CAP connection is OK - the channel endpoints should be delivered to the
    // `client` and `test_driven_peer`.
    let _client_channel = profile
        .connect(
            &test_driven_peer.peer_id().into(),
            &l2cap_connect_parameters(Psm::AVDTP, fidl_bt::ChannelMode::Basic),
        )
        .await;

    let (payload, responder) = connect_requests
        .select_next_some()
        .await
        .expect("connection request")
        .into_connected()
        .unwrap();
    responder.send().unwrap();
    assert_eq!(payload.peer_id, Some(rfcomm_under_test.peer_id().into()));
}

/// Verifies that `channel1` and `channel2` can exchange data in both directions.
async fn send_and_expect_bidirectional_data(
    channel1: &mut Channel,
    channel2: &mut Channel,
    data_from_channel1: Vec<u8>,
    data_from_channel2: Vec<u8>,
) {
    send_and_expect_data(channel1, channel2, data_from_channel1).await;
    send_and_expect_data(channel2, channel1, data_from_channel2).await;
}

async fn advertise_service(
    topology: &RealmInstance,
    rfcomm_component: &BtProfileComponent,
    service: bredr::ServiceDefinition,
) -> (ServiceDefinition, bredr::ConnectionReceiver2RequestStream) {
    let profile = rfcomm_component
        .connect_to_protocol::<bredr::ProfileMarker>(topology)
        .expect("Profile should be available");
    let (connect_client, connect_requests) =
        fidl::endpoints::create_request_stream::<bredr::ConnectionReceiver2Marker>();
    let adv_response = profile
        .advertise(bredr::ProfileAdvertiseRequest {
            services: Some(vec![service]),
            parameters: Some(fidl_bt::ChannelParameters::default()),
            connection_receiver: Some(connect_client),
            ..Default::default()
        })
        .await
        .expect("FIDL advertise")
        .expect("advertise succeeds");
    let advertised_services = adv_response.services.expect("services returned");
    assert_eq!(advertised_services.len(), 1);
    let advertised_service = ServiceDefinition::try_from(&advertised_services[0]).unwrap();
    (advertised_service, connect_requests)
}

async fn connect_via_proxy(
    proxy: &bredr::ProfileProxy,
    peer_id: PeerId,
    params: &bredr::ConnectParameters,
) -> Result<bredr::Channel, fidl_bt::ErrorCode> {
    proxy.connect(&peer_id.into(), params).await.expect("FIDL connect")
}

async fn accept_connected_channel<E: std::fmt::Debug>(
    connect_requests: &mut bredr::ConnectionReceiver2RequestStream,
    connect_fut: impl std::future::Future<Output = Result<bredr::Channel, E>>,
    expected_peer: PeerId,
) -> (Channel, Channel, Vec<ProtocolDescriptor>) {
    let connect_fut = pin!(connect_fut);
    match futures::future::join(connect_requests.select_next_some(), connect_fut).await {
        (Ok(bredr::ConnectionReceiver2Request::Connected { payload, responder }), Ok(ch2)) => {
            responder.send().unwrap();
            assert_eq!(payload.peer_id, Some(expected_peer.into()));
            let protocol = parse_protocol_descriptors(&payload.protocol.unwrap());
            (payload.channel.unwrap().try_into().unwrap(), ch2.try_into().unwrap(), protocol)
        }
        x => panic!("Expected two connected channels, but got: {x:?}"),
    }
}

/// Tests that an OBEX profile requesting RFCOMM and a dynamic GOEP L2CAP PSM receives concrete
/// assignments in `Profile.Advertise`, is discovered by peers, and exchanges data over both the
/// dynamic L2CAP PSM and RFCOMM.
#[fuchsia::test]
async fn obex_profile_dynamic_psm_advertisement_and_connection() {
    let mut test_harness = PiconetHarness::new().await;
    let mut this_rfcomm =
        add_rfcomm_component(&mut test_harness, "this-bt-rfcomm".to_string()).await;
    let mut other_rfcomm =
        add_rfcomm_component(&mut test_harness, "other-bt-rfcomm".to_string()).await;
    let test_topology = test_harness.build().await.expect("topology should build");

    let (advertised_local, mut connect_requests) =
        advertise_service(&test_topology, &this_rfcomm, example_obex_service_definition()).await;
    let assigned_sc = server_channel_from_protocol(&advertised_local.protocol_descriptor_list)
        .expect("assigned RFCOMM server channel");
    let assigned_psm = advertised_local.goep_l2cap_psm().expect("assigned GOEP L2CAP PSM");
    assert!(is_valid_dynamic_bredr_psm(assigned_psm));

    let other_rfcomm_proxy = other_rfcomm
        .connect_to_protocol::<bredr::ProfileMarker>(&test_topology)
        .expect("can connect to Profile");
    let (search_client, mut search_results) = fidl::endpoints::create_request_stream();
    other_rfcomm_proxy
        .search(bredr::ProfileSearchRequest {
            service_uuid: Some(bredr::ServiceClassProfileIdentifier::MessageNotificationServer),
            results: Some(search_client),
            ..Default::default()
        })
        .expect("can register search");

    let (discovered_sc, discovered_psm) =
        expect_obex_peer_advertising(&mut search_results, this_rfcomm.peer_id()).await;
    assert_eq!(discovered_sc, assigned_sc);
    assert_eq!(discovered_psm, assigned_psm);
    other_rfcomm
        .expect_observer_service_found_request(this_rfcomm.peer_id())
        .await
        .expect("observer event");

    // Connect over the assigned dynamic L2CAP PSM and exchange data.
    let l2cap_params =
        l2cap_connect_parameters(discovered_psm, fidl_bt::ChannelMode::EnhancedRetransmission);
    let (mut l2cap_ch1, mut l2cap_ch2, l2cap_protocol) = accept_connected_channel(
        &mut connect_requests,
        connect_via_proxy(&other_rfcomm_proxy, this_rfcomm.peer_id(), &l2cap_params),
        other_rfcomm.peer_id(),
    )
    .await;
    assert_eq!(psm_from_protocol(&l2cap_protocol), Some(discovered_psm));
    this_rfcomm
        .expect_observer_connection_request(other_rfcomm.peer_id())
        .await
        .expect("should observe L2CAP connection request");
    send_and_expect_bidirectional_data(
        &mut l2cap_ch1,
        &mut l2cap_ch2,
        vec![0x01, 0x02, 0x03],
        vec![0x04, 0x05, 0x06],
    )
    .await;

    // Connect over the assigned RFCOMM ServerChannel and exchange data.
    let rfcomm_params = rfcomm_connect_parameters(discovered_sc);
    let (mut rfcomm_ch1, mut rfcomm_ch2, rfcomm_protocol) = accept_connected_channel(
        &mut connect_requests,
        connect_via_proxy(&other_rfcomm_proxy, this_rfcomm.peer_id(), &rfcomm_params),
        other_rfcomm.peer_id(),
    )
    .await;
    assert_eq!(server_channel_from_protocol(&rfcomm_protocol), Some(discovered_sc));
    this_rfcomm
        .expect_observer_connection_request(other_rfcomm.peer_id())
        .await
        .expect("should observe RFCOMM connection request");
    send_and_expect_bidirectional_data(
        &mut rfcomm_ch1,
        &mut rfcomm_ch2,
        vec![0x11, 0x12, 0x13],
        vec![0x14, 0x15, 0x16],
    )
    .await;
}

/// Tests that two concurrent OBEX clients requesting dynamic PSMs receive distinct PSMs and
/// incoming L2CAP connections on each PSM route to the corresponding client.
#[fuchsia::test]
async fn multiple_obex_dynamic_psm_clients_route_l2cap_connections() {
    let (test_topology, rfcomm_under_test, test_driven_peer) = setup_test_topology().await;

    let mut search_results = test_driven_peer
        .register_service_search(
            bredr::ServiceClassProfileIdentifier::MessageNotificationServer,
            vec![],
        )
        .unwrap();

    let mut obex_client1 =
        setup_profile_client(&test_topology, &rfcomm_under_test, example_obex_service_definition())
            .await;
    let (sc1, psm1) =
        expect_obex_peer_advertising(&mut search_results, rfcomm_under_test.peer_id()).await;

    let mut obex_client2 =
        setup_profile_client(&test_topology, &rfcomm_under_test, example_obex_service_definition())
            .await;
    let res_a =
        expect_obex_peer_advertising(&mut search_results, rfcomm_under_test.peer_id()).await;
    let res_b =
        expect_obex_peer_advertising(&mut search_results, rfcomm_under_test.peer_id()).await;
    let (sc2, psm2) = match (res_a, res_b) {
        (first, second) if first == (sc1, psm1) => second,
        (first, second) if second == (sc1, psm1) => first,
        (first, second) => panic!(
            "Expected existing service ({sc1:?}, {psm1:?}) in refresh, got {first:?}, {second:?}"
        ),
    };
    assert_ne!(sc1, sc2);
    assert_ne!(psm1, psm2);

    // Connect to each client's assigned dynamic L2CAP PSM in turn and verify that `bt-rfcomm`
    // routes each incoming connection to the matching client and relays data bidirectionally.
    for (client, psm, data_from_client, data_from_peer) in [
        (&mut obex_client1, psm1, vec![0x21, 0x22], vec![0x23, 0x24]),
        (&mut obex_client2, psm2, vec![0x31, 0x32], vec![0x33, 0x34]),
    ] {
        let connect_fut = test_driven_peer.make_connection(
            rfcomm_under_test.peer_id(),
            l2cap_connect_parameters(psm, fidl_bt::ChannelMode::EnhancedRetransmission),
        );
        let (mut ch_a, mut ch_b): (Channel, Channel) =
            match futures::future::join(client.next(), connect_fut).await {
                (
                    Some(Ok(ProfileEvent::PeerConnected { id, protocol, channel })),
                    Ok(ch_remote),
                ) => {
                    assert_eq!(id, test_driven_peer.peer_id());
                    let protocol = parse_protocol_descriptors(&protocol);
                    assert_eq!(psm_from_protocol(&protocol), Some(psm));
                    (channel, ch_remote.try_into().unwrap())
                }
                x => panic!("Expected connection for PSM {psm:?}, got: {x:?}"),
            };
        send_and_expect_bidirectional_data(&mut ch_a, &mut ch_b, data_from_client, data_from_peer)
            .await;
    }
}

/// Tests that a non-RFCOMM L2CAP service requesting `Psm::DYNAMIC` receives an assigned PSM when
/// advertised through `bt-rfcomm`, is discoverable by peers, and exchanges data over it.
#[fuchsia::test]
async fn passthrough_dynamic_psm_advertisement_and_connection() {
    let (test_topology, rfcomm_under_test, test_driven_peer) = setup_test_topology().await;

    let (advertised_local, mut connect_requests) = advertise_service(
        &test_topology,
        &rfcomm_under_test,
        a2dp_service_definition(Psm::DYNAMIC),
    )
    .await;
    let assigned_psm = advertised_local.primary_psm().expect("assigned dynamic PSM");
    assert!(is_valid_dynamic_bredr_psm(assigned_psm));

    let mut search_results = test_driven_peer
        .register_service_search(bredr::ServiceClassProfileIdentifier::AudioSink, vec![])
        .expect("can register search");
    let (discovered_protocol, _) =
        expect_service_found(&mut search_results, rfcomm_under_test.peer_id()).await;
    assert_eq!(psm_from_protocol(&discovered_protocol), Some(assigned_psm));

    let (mut ch1, mut ch2, connected_protocol) = accept_connected_channel(
        &mut connect_requests,
        test_driven_peer.make_connection(
            rfcomm_under_test.peer_id(),
            l2cap_connect_parameters(assigned_psm, fidl_bt::ChannelMode::Basic),
        ),
        test_driven_peer.peer_id(),
    )
    .await;
    assert_eq!(psm_from_protocol(&connected_protocol), Some(assigned_psm));
    send_and_expect_bidirectional_data(
        &mut ch1,
        &mut ch2,
        vec![0x41, 0x42, 0x43],
        vec![0x44, 0x45, 0x46],
    )
    .await;
}
