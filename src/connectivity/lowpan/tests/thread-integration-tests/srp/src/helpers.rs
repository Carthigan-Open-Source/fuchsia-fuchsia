// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Suite-local SRP helpers for the `srp` integration test suite.

use fidl::endpoints::{create_endpoints, create_proxy};
use fidl_fuchsia_lowpan_device as flowpan_device;
use fidl_fuchsia_lowpan_experimental as flowpan_experimental;
use fidl_fuchsia_lowpan_test as flowpan_test;
use fidl_fuchsia_net as fnet;
use fidl_fuchsia_net_mdns as fmdns;
use fuchsia_async as fasync;
use futures::StreamExt as _;
use log::info;
use std::net::{IpAddr, Ipv6Addr};
use thread_testing_common::srp::wait_for_srp_server_state;
use thread_testing_common::utilities::{poll_until, provisioning_params};
use thread_testing_common::{Node, ThreadTestNetwork, WifiNode};

/// Builds a 1-BR (`tbr-1`) + 2-ED (`ed-1`, `ed-2`) network where `tbr-1`'s SRP server is already
/// running before the end devices attach, avoiding OpenThread's 10s server-start TX jitter.
pub async fn setup_tbr_and_two_eds<'a>(
    sandbox: &'a netemul::TestSandbox,
) -> (ThreadTestNetwork<'a>, Ipv6Addr, Ipv6Addr) {
    let network = ThreadTestNetwork::builder()
        .add_border_router_node("tbr-1")
        .add_end_device_node("ed-1")
        .add_end_device_node("ed-2")
        .build(sandbox)
        .await;
    let tbr = network.node("tbr-1");
    let ed1 = network.node("ed-1");
    let ed2 = network.node("ed-2");

    tbr.wait_for_lowpan_device().await;
    ed1.wait_for_lowpan_device().await;
    ed2.wait_for_lowpan_device().await;

    info!("forming Thread network on tbr-1");
    tbr.form_network(&provisioning_params()).await;
    tbr.wait_for_role(flowpan_device::Role::Leader).await;
    wait_for_srp_server_state(tbr, flowpan_experimental::SrpServerState::Running).await;

    let dataset = tbr.active_dataset().await;
    info!("joining ed-1 and ed-2 to tbr-1's network");
    ed1.join_network(&dataset).await;
    ed2.join_network(&dataset).await;
    let ((), (), ed1_omr, ed2_omr) = futures::join!(
        ed1.wait_for_role(flowpan_device::Role::EndDevice),
        ed2.wait_for_role(flowpan_device::Role::EndDevice),
        ed1.wait_for_off_mesh_routable_address(),
        ed2.wait_for_off_mesh_routable_address(),
    );
    (network, ed1_omr, ed2_omr)
}

/// Builds a 1-BR (`tbr-1`) + 1-ED (`ed-1`) + 1 mDNS-enabled Wi-Fi node (`wifi-1`) network where
/// `tbr-1`'s SRP server is already running before `ed-1` attaches.
pub async fn setup_tbr_ed_and_wifi<'a>(
    sandbox: &'a netemul::TestSandbox,
) -> (ThreadTestNetwork<'a>, Ipv6Addr) {
    let network = ThreadTestNetwork::builder()
        .add_border_router_node("tbr-1")
        .add_end_device_node("ed-1")
        .add_wifi_node_with_mdns("wifi-1")
        .build(sandbox)
        .await;
    let tbr = network.node("tbr-1");
    let ed = network.node("ed-1");
    let wifi = network.wifi_node("wifi-1");

    tbr.wait_for_lowpan_device().await;
    ed.wait_for_lowpan_device().await;

    info!("forming Thread network on tbr-1");
    tbr.form_network(&provisioning_params()).await;
    tbr.wait_for_role(flowpan_device::Role::Leader).await;
    let ((), _wifi_addr) = futures::join!(
        wait_for_srp_server_state(tbr, flowpan_experimental::SrpServerState::Running),
        wifi.wait_for_routable_address(),
    );

    let dataset = tbr.active_dataset().await;
    info!("joining ed-1 to tbr-1's network");
    ed.join_network(&dataset).await;
    let ((), ed_omr) = futures::join!(
        ed.wait_for_role(flowpan_device::Role::EndDevice),
        ed.wait_for_off_mesh_routable_address(),
    );
    (network, ed_omr)
}

/// Builds a 1-BR (`tbr-1`) Thread network with `end_devices` and an optional mDNS-enabled Wi-Fi
/// node where `tbr-1`'s SRP server is already running before the end devices attach, avoiding
/// OpenThread's 10s server-start TX jitter.
///
/// Returns the network and each end device's OMR address in the same order as `end_devices`.
pub async fn setup_srp_network<'a, const N: usize>(
    sandbox: &'a netemul::TestSandbox,
    end_devices: [&str; N],
    wifi_mdns: Option<&str>,
) -> (ThreadTestNetwork<'a>, [Ipv6Addr; N]) {
    let mut builder = ThreadTestNetwork::builder().add_border_router_node("tbr-1");
    for name in end_devices {
        builder = builder.add_end_device_node(name);
    }
    if let Some(wifi_name) = wifi_mdns {
        builder = builder.add_wifi_node_with_mdns(wifi_name);
    }
    let network = builder.build(sandbox).await;
    let tbr = network.node("tbr-1");

    tbr.wait_for_lowpan_device().await;
    for name in end_devices {
        network.node(name).wait_for_lowpan_device().await;
    }

    info!("forming Thread network on tbr-1");
    tbr.form_network(&provisioning_params()).await;
    tbr.wait_for_role(flowpan_device::Role::Leader).await;
    if let Some(wifi_name) = wifi_mdns {
        let ((), _wifi_addr) = futures::join!(
            wait_for_srp_server_state(tbr, flowpan_experimental::SrpServerState::Running),
            network.wifi_node(wifi_name).wait_for_routable_address(),
        );
    } else {
        wait_for_srp_server_state(tbr, flowpan_experimental::SrpServerState::Running).await;
    }

    let dataset = tbr.active_dataset().await;
    if !end_devices.is_empty() {
        info!("joining {end_devices:?} to tbr-1's network");
        for name in end_devices {
            network.node(name).join_network(&dataset).await;
        }
    }
    let omrs_vec = futures::future::join_all(end_devices.iter().map(|&name| async {
        let ed = network.node(name);
        let ((), omr) = futures::join!(
            ed.wait_for_role(flowpan_device::Role::EndDevice),
            ed.wait_for_off_mesh_routable_address(),
        );
        omr
    }))
    .await;
    let omrs: [Ipv6Addr; N] =
        omrs_vec.try_into().expect("OMR address count matches end device count");
    (network, omrs)
}

/// Waits until `node`'s SRP client host reaches `expected_state`.
pub async fn wait_for_srp_client_host_state(
    node: &Node<'_>,
    expected_state: flowpan_test::SrpClientItemState,
) {
    info!("waiting for {:?} SRP client host state {expected_state:?}", node.name());
    let device_test = node.connect_device_test();
    poll_until(|| async {
        let state = device_test.get_srp_client_state().await.unwrap_or_else(|err| {
            panic!("DeviceTest.GetSrpClientState on {:?}: {err:?}", node.name())
        });
        let host_state = state
            .host_state
            .unwrap_or_else(|| panic!("SrpClientState.host_state missing on {:?}", node.name()));
        (host_state == expected_state).then_some(())
    })
    .await;
}

/// Returns the SRP client counters snapshot for `node`.
pub async fn srp_client_counters(node: &Node<'_>) -> flowpan_test::SrpClientCounters {
    node.connect_device_test()
        .get_srp_client_state()
        .await
        .unwrap_or_else(|err| panic!("DeviceTest.GetSrpClientState on {:?}: {err:?}", node.name()))
        .counters
        .unwrap_or_else(|| panic!("SrpClientState.counters missing on {:?}", node.name()))
}

/// Waits until the counter selected by `get_counter` exceeds `previous`.
pub async fn wait_for_srp_client_counter_gt(
    node: &Node<'_>,
    counter_name: &str,
    get_counter: impl Fn(&flowpan_test::SrpClientCounters) -> Option<u32>,
    previous: u32,
) -> u32 {
    info!("waiting for {:?} SRP client counter {counter_name} > {previous}", node.name());
    let device_test = node.connect_device_test();
    poll_until(|| async {
        let state = device_test.get_srp_client_state().await.unwrap_or_else(|err| {
            panic!("DeviceTest.GetSrpClientState on {:?}: {err:?}", node.name())
        });
        let counters = state
            .counters
            .unwrap_or_else(|| panic!("SrpClientState.counters missing on {:?}", node.name()));
        let current = get_counter(&counters).unwrap_or_else(|| {
            panic!("SrpClientCounters.{counter_name} missing on {:?}", node.name())
        });
        (current > previous).then_some(current)
    })
    .await
}

/// Waits until `node`'s SRP client `rejected_duplicate` counter exceeds `previous`, panicking
/// immediately if `instance` becomes `Registered` instead of being rejected.
pub async fn wait_for_srp_client_rejection(node: &Node<'_>, instance: &str, previous: u32) -> u32 {
    info!(
        "waiting for {:?} SRP client rejection of {instance:?} (rejected_duplicate > {previous})",
        node.name()
    );
    let device_test = node.connect_device_test();
    poll_until(|| async {
        let state = device_test.get_srp_client_state().await.unwrap_or_else(|err| {
            panic!("DeviceTest.GetSrpClientState on {:?}: {err:?}", node.name())
        });
        let services = state
            .services
            .unwrap_or_else(|| panic!("SrpClientState.services missing on {:?}", node.name()));
        if services.iter().any(|svc| {
            let name = svc.instance_name.as_deref().unwrap_or_else(|| {
                panic!("SrpClientServiceInfo.instance_name missing on {:?}", node.name())
            });
            let item_state = svc.state.unwrap_or_else(|| {
                panic!("SrpClientServiceInfo.state missing on {:?}", node.name())
            });
            name == instance && item_state == flowpan_test::SrpClientItemState::Registered
        }) {
            panic!(
                "SRP client service {instance:?} on {:?} became Registered instead of being \
                 rejected",
                node.name()
            );
        }
        let counters = state
            .counters
            .unwrap_or_else(|| panic!("SrpClientState.counters missing on {:?}", node.name()));
        let current = counters.rejected_duplicate.unwrap_or_else(|| {
            panic!("SrpClientCounters.rejected_duplicate missing on {:?}", node.name())
        });
        (current > previous).then_some(current)
    })
    .await
}

async fn srp_server_services_on(
    provider: &flowpan_experimental::TelemetryProviderProxy,
    br_name: &str,
) -> Vec<flowpan_experimental::SrpServerService> {
    let telemetry = provider
        .get_telemetry()
        .await
        .unwrap_or_else(|err| panic!("TelemetryProvider.GetTelemetry on {br_name:?}: {err:?}"));
    let srp_server_info = telemetry
        .srp_server_info
        .unwrap_or_else(|| panic!("Telemetry.srp_server_info missing on {br_name:?}"));
    srp_server_info
        .services
        .unwrap_or_else(|| panic!("SrpServerInfo.services missing on {br_name:?}"))
}

async fn find_srp_server_service_on(
    provider: &flowpan_experimental::TelemetryProviderProxy,
    br_name: &str,
    full_name: &str,
) -> Option<flowpan_experimental::SrpServerService> {
    srp_server_services_on(provider, br_name).await.into_iter().find(|entry| {
        let name = entry
            .instance_name
            .as_deref()
            .unwrap_or_else(|| panic!("SrpServerService.instance_name missing on {br_name:?}"));
        name.eq_ignore_ascii_case(full_name)
    })
}

/// Returns all services currently reported by `br`'s SRP server telemetry.
pub async fn srp_server_services(br: &Node<'_>) -> Vec<flowpan_experimental::SrpServerService> {
    let provider = br.connect_telemetry_provider();
    srp_server_services_on(&provider, br.name()).await
}

/// Finds a service entry in `br`'s SRP server telemetry matching `full_name` (case-insensitive).
pub async fn find_srp_server_service(
    br: &Node<'_>,
    full_name: &str,
) -> Option<flowpan_experimental::SrpServerService> {
    let provider = br.connect_telemetry_provider();
    find_srp_server_service_on(&provider, br.name(), full_name).await
}

/// Waits until `br`'s SRP server telemetry reports a service matching `full_name` and `predicate`.
pub async fn wait_for_srp_server_service(
    br: &Node<'_>,
    full_name: &str,
    description: &str,
    predicate: impl Fn(&flowpan_experimental::SrpServerService) -> bool,
) -> flowpan_experimental::SrpServerService {
    info!("waiting for {:?} SRP server service {full_name:?} ({description})", br.name());
    let provider = br.connect_telemetry_provider();
    poll_until(|| async {
        find_srp_server_service_on(&provider, br.name(), full_name)
            .await
            .filter(|entry| predicate(entry))
    })
    .await
}

/// Waits until `br`'s SRP server telemetry no longer lists `full_name` (key-lease expired or
/// removed with key lease).
pub async fn wait_for_srp_server_service_absent(br: &Node<'_>, full_name: &str) {
    info!("waiting for {:?} SRP server service {full_name:?} to disappear", br.name());
    let provider = br.connect_telemetry_provider();
    poll_until(|| async {
        find_srp_server_service_on(&provider, br.name(), full_name).await.is_none().then_some(())
    })
    .await;
}

async fn find_srp_server_host_on(
    provider: &flowpan_experimental::TelemetryProviderProxy,
    br_name: &str,
    host_full_name: &str,
) -> Option<flowpan_experimental::SrpServerHost> {
    let telemetry = provider
        .get_telemetry()
        .await
        .unwrap_or_else(|err| panic!("TelemetryProvider.GetTelemetry on {br_name:?}: {err:?}"));
    let srp_server_info = telemetry
        .srp_server_info
        .unwrap_or_else(|| panic!("Telemetry.srp_server_info missing on {br_name:?}"));
    let hosts = srp_server_info
        .hosts
        .unwrap_or_else(|| panic!("SrpServerInfo.hosts missing on {br_name:?}"));
    hosts.into_iter().find(|host| {
        let name = host
            .name
            .as_deref()
            .unwrap_or_else(|| panic!("SrpServerHost.name missing on {br_name:?}"));
        name.eq_ignore_ascii_case(host_full_name)
    })
}

/// Finds a host entry in `br`'s SRP server telemetry matching `host_full_name` (case-insensitive).
pub async fn find_srp_server_host(
    br: &Node<'_>,
    host_full_name: &str,
) -> Option<flowpan_experimental::SrpServerHost> {
    let provider = br.connect_telemetry_provider();
    find_srp_server_host_on(&provider, br.name(), host_full_name).await
}

/// Waits until `br`'s SRP server telemetry no longer lists `host_full_name`.
pub async fn wait_for_srp_server_host_absent(br: &Node<'_>, host_full_name: &str) {
    info!("waiting for {:?} SRP server host {host_full_name:?} to disappear", br.name());
    let provider = br.connect_telemetry_provider();
    poll_until(|| async {
        find_srp_server_host_on(&provider, br.name(), host_full_name).await.is_none().then_some(())
    })
    .await;
}

/// Keeps an mDNS proxy host (and any services published on it) alive until dropped.
#[derive(Debug)]
pub struct PublishedMdnsHost {
    publisher: fmdns::ServiceInstancePublisherProxy,
    scope: fasync::Scope,
}

impl PublishedMdnsHost {
    /// Publishes a proxy host named `host_name` (without `.local.`) with `addr` on `wifi_node`.
    pub async fn publish(wifi_node: &WifiNode<'_>, host_name: &str, addr: Ipv6Addr) -> Self {
        let proxy_host_publisher = wifi_node.connect_to_mdns::<fmdns::ProxyHostPublisherMarker>();
        let (publisher, server_end) = create_proxy::<fmdns::ServiceInstancePublisherMarker>();
        let fidl_addr: fnet::IpAddress = fidl_fuchsia_net_ext::IpAddress(IpAddr::V6(addr)).into();
        proxy_host_publisher
            .publish_proxy_host(
                host_name,
                &[fidl_addr],
                &fmdns::ProxyHostPublicationOptions {
                    perform_probe: Some(true),
                    ..Default::default()
                },
                server_end,
            )
            .await
            .expect("ProxyHostPublisher.PublishProxyHost FIDL error")
            .unwrap_or_else(|err| panic!("PublishProxyHost({host_name:?}) failed: {err:?}"));
        Self {
            publisher,
            scope: fasync::Scope::new_with_name(format!("mdns-proxy-host-{host_name}")),
        }
    }

    /// Publishes a service instance on this proxy host and spawns a responder serving `port`.
    pub async fn publish_service(&self, service_type: &str, instance_name: &str, port: u16) {
        let (client, server) =
            create_endpoints::<fmdns::ServiceInstancePublicationResponder_Marker>();
        let _: fasync::JoinHandle<()> = self.scope.spawn(async move {
            let mut stream = server.into_stream();
            while let Some(request) = stream.next().await {
                match request {
                    Ok(fmdns::ServiceInstancePublicationResponder_Request::OnPublication {
                        responder,
                        ..
                    }) => {
                        let publication = fmdns::ServiceInstancePublication {
                            port: Some(port),
                            ..Default::default()
                        };
                        match responder.send(Ok(&publication)) {
                            Ok(()) => {}
                            Err(err) if err.is_closed() => break,
                            Err(err) => panic!("mDNS OnPublication reply failed: {err:?}"),
                        }
                    }
                    Err(err) => panic!("mDNS publication responder stream error: {err:?}"),
                }
            }
        });
        self.publisher
            .publish_service_instance(
                service_type,
                instance_name,
                &fmdns::ServiceInstancePublicationOptions {
                    perform_probe: Some(true),
                    ..Default::default()
                },
                client,
            )
            .await
            .expect("ServiceInstancePublisher.PublishServiceInstance FIDL error")
            .unwrap_or_else(|err| {
                panic!(
                    "PublishServiceInstance({instance_name:?}, {service_type:?}) failed: {err:?}"
                )
            });
    }
}
