// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared DNS-SD and mDNS query helpers for Thread integration tests.

use crate::utilities::poll_until;
use crate::{Node, WifiNode};
use fidl::endpoints::create_endpoints;
use fidl_fuchsia_net as fnet;
use fidl_fuchsia_net_mdns as fmdns;
use fidl_fuchsia_posix_socket as fposix_socket;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use futures::{FutureExt as _, TryStreamExt as _};
use hickory_proto::op::{Message, MessageType, Query};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use log::info;
use std::collections::HashMap;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};

/// Standard unicast DNS UDP port.
const DNS_PORT: u16 = 53;

/// Per-query timeout for [`query_dns`], chosen above OpenThread's 6s DNS-SD Discovery Proxy
/// upstream mDNS query timeout so a proxied query completes before retrying.
const DNS_QUERY_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(7);

/// Link-local IPv6 mDNS multicast address (`ff02::fb`).
const MDNS_MULTICAST_V6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);

/// Standard mDNS UDP port.
const MDNS_PORT: u16 = 5353;

/// UDP receive buffer size for DNS and mDNS replies.
const DNS_UDP_BUF_SIZE: usize = 4096;

/// Per-attempt timeout for [`wait_for_mdns_ptr`].
const MDNS_QUERY_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(1);

/// Sends a unicast DNS query from `node` to `[server_addr]:53` and returns the decoded response,
/// or `None` if no reply arrives before [`DNS_QUERY_TIMEOUT`].
pub async fn query_dns(
    node: &Node<'_>,
    server_addr: Ipv6Addr,
    qname: &str,
    qtype: RecordType,
) -> Option<Message> {
    let node_name = node.name();
    let socket = node
        .realm()
        .datagram_socket(fposix_socket::Domain::Ipv6, fposix_socket::DatagramSocketProtocol::Udp)
        .await
        .unwrap_or_else(|err| panic!("creating IPv6 UDP socket on {node_name:?}: {err:?}"));
    socket
        .bind(&SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)).into())
        .unwrap_or_else(|err| panic!("binding ephemeral UDP socket on {node_name:?}: {err:?}"));
    let socket = fasync::net::DatagramSocket::new_from_socket(socket)
        .unwrap_or_else(|err| panic!("wrapping UDP socket on {node_name:?}: {err:?}"));

    let mut name = Name::from_ascii(qname)
        .unwrap_or_else(|err| panic!("invalid DNS query name {qname:?}: {err:?}"));
    name.set_fqdn(true);
    let mut query = Message::query();
    let _query = query.add_query(Query::query(name, qtype));
    let wire = query.to_vec().expect("DNS query encodes to wire format");

    let dst = SocketAddr::V6(SocketAddrV6::new(server_addr, DNS_PORT, 0, 0));
    let sent = socket
        .send_to(&wire, dst.into())
        .await
        .unwrap_or_else(|err| panic!("{node_name:?} sending DNS query to {dst}: {err:?}"));
    assert_eq!(sent, wire.len(), "short send for DNS query on {node_name:?}");

    let mut buf = [0u8; DNS_UDP_BUF_SIZE];
    let recv = socket
        .recv_from(&mut buf)
        .map(Some)
        .on_timeout(fasync::MonotonicInstant::after(DNS_QUERY_TIMEOUT), || None)
        .await?;
    let (len, _src) =
        recv.unwrap_or_else(|err| panic!("{node_name:?} receiving DNS reply from {dst}: {err:?}"));
    let response = Message::from_vec(&buf[..len])
        .unwrap_or_else(|err| panic!("{node_name:?} decoding DNS reply from {dst}: {err:?}"));
    assert_eq!(response.metadata.id, query.metadata.id, "DNS response ID mismatch");
    assert_eq!(response.metadata.message_type, MessageType::Response);
    Some(response)
}

/// Repeats [`query_dns`] until a reply arrives with at least one answer record.
pub async fn wait_for_dns_answers(
    node: &Node<'_>,
    server_addr: Ipv6Addr,
    qname: &str,
    qtype: RecordType,
) -> Message {
    info!("waiting for DNS {qtype} answers for {qname:?} on {:?} from {server_addr}", node.name());
    poll_until(|| async {
        query_dns(node, server_addr, qname, qtype).await.filter(|resp| !resp.answers.is_empty())
    })
    .await
}

/// Extracts all IPv6 `AAAA` addresses from `records`.
pub fn aaaa_records(records: &[Record]) -> Vec<Ipv6Addr> {
    records
        .iter()
        .filter_map(|record| match record.data {
            RData::AAAA(aaaa) => Some(aaaa.0),
            _ => None,
        })
        .collect()
}

/// Extracts all `PTR` target names from `records`.
pub fn ptr_records(records: &[Record]) -> Vec<Name> {
    records
        .iter()
        .filter_map(|record| match &record.data {
            RData::PTR(ptr) => Some(ptr.0.clone()),
            _ => None,
        })
        .collect()
}

/// Extracts all `(port, target)` pairs from `SRV` records in `records`.
pub fn srv_records(records: &[Record]) -> Vec<(u16, Name)> {
    records
        .iter()
        .filter_map(|record| match &record.data {
            RData::SRV(srv) => Some((srv.port, srv.target.clone())),
            _ => None,
        })
        .collect()
}

/// Subscribes to `service_type` (e.g. `"_ed._udp."`) on `wifi_node`'s mDNS service until all
/// `expected_instances` have been discovered, returning the discovered `ServiceInstance` map.
pub async fn wait_for_mdns_instances(
    wifi_node: &WifiNode<'_>,
    service_type: &str,
    expected_instances: &[impl AsRef<str> + std::fmt::Debug],
) -> HashMap<String, fmdns::ServiceInstance> {
    let wifi_name = wifi_node.name();
    info!(
        "waiting for {wifi_name:?} to discover mDNS instances {expected_instances:?} of \
         {service_type:?}"
    );
    let subscriber = wifi_node.connect_to_mdns::<fmdns::ServiceSubscriber2Marker>();
    let (client, server) = create_endpoints::<fmdns::ServiceSubscriptionListenerMarker>();
    subscriber
        .subscribe_to_service(
            service_type,
            &fmdns::ServiceSubscriptionOptions {
                exclude_local: Some(false),
                exclude_local_proxies: Some(false),
                ..Default::default()
            },
            client,
        )
        .unwrap_or_else(|err| {
            panic!(
                "ServiceSubscriber2.SubscribeToService({service_type:?}) on {wifi_name:?}: {err:?}"
            )
        });

    let mut discovered: HashMap<String, fmdns::ServiceInstance> = HashMap::new();
    let mut stream = server.into_stream();
    while let Some(request) = stream.try_next().await.unwrap_or_else(|err| {
        panic!("ServiceSubscriptionListener stream on {wifi_name:?}: {err:?}")
    }) {
        let updated = match request {
            fmdns::ServiceSubscriptionListenerRequest::OnInstanceDiscovered {
                instance,
                responder,
            } => {
                responder.send().expect("ServiceSubscriptionListener ack succeeds");
                Some(instance)
            }
            fmdns::ServiceSubscriptionListenerRequest::OnInstanceChanged {
                instance,
                responder,
            } => {
                responder.send().expect("ServiceSubscriptionListener ack succeeds");
                Some(instance)
            }
            fmdns::ServiceSubscriptionListenerRequest::OnInstanceLost {
                instance,
                responder,
                ..
            } => {
                responder.send().expect("ServiceSubscriptionListener ack succeeds");
                let _removed = discovered.remove(&instance);
                None
            }
            fmdns::ServiceSubscriptionListenerRequest::OnQuery { responder, .. } => {
                responder.send().expect("ServiceSubscriptionListener ack succeeds");
                None
            }
        };
        if let Some(instance) = updated {
            if let Some(name) = instance.instance.clone() {
                let _prev = discovered.insert(name, instance);
            }
            if expected_instances.iter().all(|name| discovered.contains_key(name.as_ref())) {
                // Keep `subscriber` alive until the loop finishes (https://fxbug.dev/42182233).
                drop(subscriber);
                return discovered;
            }
        }
    }
    panic!(
        "mDNS subscription for {service_type:?} on {wifi_name:?} ended before discovering all \
         {expected_instances:?}"
    );
}

/// Returns whether an mDNS `ServiceInstance` advertises `[expected_addr]:expected_port`.
pub fn has_mdns_endpoint(
    instance: &fmdns::ServiceInstance,
    expected_addr: Ipv6Addr,
    expected_port: u16,
) -> bool {
    instance.addresses.as_deref().unwrap_or_default().iter().any(|addr| {
        matches!(
            addr,
            fnet::SocketAddress::Ipv6(fnet::Ipv6SocketAddress {
                address: fnet::Ipv6Address { addr },
                port,
                ..
            }) if *port == expected_port && Ipv6Addr::from(*addr) == expected_addr
        )
    })
}

/// Sends a legacy unicast mDNS PTR query for `qname` (e.g. `"_sub1._sub._ed._udp.local."`) from
/// `realm` over `wlan_interface` to `[ff02::fb]:5353` and returns the PTR target names from the
/// first matching reply packet received before `timeout` (or an empty `Vec` on timeout).
///
/// Must be called from a peer realm distinct from the mDNS publisher: Fuchsia's `mdns` drops
/// inbound packets whose source address matches its own interface address.
pub async fn query_mdns_ptr(
    realm: &netemul::TestRealm<'_>,
    wlan_interface: &netemul::TestInterface<'_>,
    qname: &str,
    timeout: zx::MonotonicDuration,
) -> Vec<Name> {
    let realm_name = realm.name();
    let socket = realm
        .datagram_socket(fposix_socket::Domain::Ipv6, fposix_socket::DatagramSocketProtocol::Udp)
        .await
        .unwrap_or_else(|err| panic!("creating IPv6 UDP socket on {realm_name:?}: {err:?}"));
    let scope_id = u32::try_from(wlan_interface.id()).expect("WLAN interface ID fits in u32");
    socket
        .set_multicast_if_v6(scope_id)
        .unwrap_or_else(|err| panic!("setting IPV6_MULTICAST_IF on {realm_name:?}: {err:?}"));
    socket
        .bind(&SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)).into())
        .unwrap_or_else(|err| panic!("binding ephemeral UDP socket on {realm_name:?}: {err:?}"));
    let socket = fasync::net::DatagramSocket::new_from_socket(socket)
        .unwrap_or_else(|err| panic!("wrapping UDP socket on {realm_name:?}: {err:?}"));

    let mut expected_owner = Name::from_ascii(qname)
        .unwrap_or_else(|err| panic!("invalid mDNS query name {qname:?}: {err:?}"));
    expected_owner.set_fqdn(true);
    let mut query = Message::query();
    let _query = query.add_query(Query::query(expected_owner.clone(), RecordType::PTR));
    let wire = query.to_vec().expect("mDNS PTR query encodes to wire format");

    let dst = SocketAddr::V6(SocketAddrV6::new(MDNS_MULTICAST_V6, MDNS_PORT, 0, scope_id));
    let sent = socket
        .send_to(&wire, dst.into())
        .await
        .unwrap_or_else(|err| panic!("{realm_name:?} sending mDNS PTR query: {err:?}"));
    assert_eq!(sent, wire.len(), "short send for mDNS PTR query on {realm_name:?}");

    let mut buf = [0u8; DNS_UDP_BUF_SIZE];
    let deadline = fasync::MonotonicInstant::after(timeout);
    loop {
        let recv = socket.recv_from(&mut buf).map(Some).on_timeout(deadline, || None).await;
        let Some(result) = recv else {
            return Vec::new();
        };
        let (len, _src) =
            result.unwrap_or_else(|err| panic!("{realm_name:?} receiving mDNS PTR reply: {err:?}"));
        let Ok(msg) = Message::from_vec(&buf[..len]) else {
            continue;
        };
        if msg.metadata.message_type != MessageType::Response {
            continue;
        }
        let targets: Vec<Name> = msg
            .answers
            .into_iter()
            .filter(|record| record.name == expected_owner)
            .filter_map(|record| match record.data {
                RData::PTR(ptr) => Some(ptr.0),
                _ => None,
            })
            .collect();
        if !targets.is_empty() {
            return targets;
        }
    }
}

/// Polls [`query_mdns_ptr`] until a non-empty PTR response arrives and returns its target names.
pub async fn wait_for_mdns_ptr(
    realm: &netemul::TestRealm<'_>,
    wlan_interface: &netemul::TestInterface<'_>,
    qname: &str,
) -> Vec<Name> {
    info!("waiting for mDNS PTR {qname:?} from {:?}", realm.name());
    poll_until(|| async {
        let targets = query_mdns_ptr(realm, wlan_interface, qname, MDNS_QUERY_TIMEOUT).await;
        info!("mDNS PTR query {qname:?} returned {targets:?}");
        (!targets.is_empty()).then_some(targets)
    })
    .await
}
