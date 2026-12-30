// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Suite-local SRP helpers for the `srp` integration test suite.

use fidl_fuchsia_lowpan_device as flowpan_device;
use fidl_fuchsia_lowpan_experimental as flowpan_experimental;
use fidl_fuchsia_lowpan_test as flowpan_test;
use log::info;
use std::net::Ipv6Addr;
use thread_testing_common::srp::wait_for_srp_server_state;
use thread_testing_common::utilities::{poll_until, provisioning_params};
use thread_testing_common::{Node, ThreadTestNetwork};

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

async fn find_srp_server_service_on(
    provider: &flowpan_experimental::TelemetryProviderProxy,
    br_name: &str,
    full_name: &str,
) -> Option<flowpan_experimental::SrpServerService> {
    let telemetry = provider
        .get_telemetry()
        .await
        .unwrap_or_else(|err| panic!("TelemetryProvider.GetTelemetry on {br_name:?}: {err:?}"));
    let srp_server_info = telemetry
        .srp_server_info
        .unwrap_or_else(|| panic!("Telemetry.srp_server_info missing on {br_name:?}"));
    let services = srp_server_info
        .services
        .unwrap_or_else(|| panic!("SrpServerInfo.services missing on {br_name:?}"));
    services.into_iter().find(|entry| {
        let name = entry
            .instance_name
            .as_deref()
            .unwrap_or_else(|| panic!("SrpServerService.instance_name missing on {br_name:?}"));
        name.eq_ignore_ascii_case(full_name)
    })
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
