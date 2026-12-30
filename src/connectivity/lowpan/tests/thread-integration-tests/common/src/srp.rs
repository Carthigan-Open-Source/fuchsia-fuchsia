// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared Service Registration Protocol (SRP) helpers for Thread integration tests.

use crate::Node;
use crate::utilities::poll_until;
use fidl_fuchsia_lowpan_experimental as flowpan_experimental;
use fidl_fuchsia_lowpan_test as flowpan_test;
use fidl_fuchsia_net as fnet;
use log::info;
use std::net::Ipv6Addr;

/// Waits until `node`'s SRP server reaches `expected` state.
pub async fn wait_for_srp_server_state(
    node: &Node<'_>,
    expected: flowpan_experimental::SrpServerState,
) {
    info!("waiting for {:?} SRP server state {expected:?}", node.name());
    let provider = node.connect_telemetry_provider();
    poll_until(|| async {
        let telemetry = provider.get_telemetry().await.unwrap_or_else(|err| {
            panic!("TelemetryProvider.GetTelemetry on {:?}: {err:?}", node.name())
        });
        let srp_server_info = telemetry
            .srp_server_info
            .unwrap_or_else(|| panic!("Telemetry.srp_server_info missing on {:?}", node.name()));
        let state = srp_server_info
            .state
            .unwrap_or_else(|| panic!("SrpServerInfo.state missing on {:?}", node.name()));
        (state == expected).then_some(())
    })
    .await;
}

/// Enables SRP client auto-start, configures the host name and IPv6 address, and adds a service.
pub async fn register_srp_service(
    node: &Node<'_>,
    host_name: &str,
    host_addr: Ipv6Addr,
    instance: &str,
    service_name: &str,
    subtypes: &[&str],
    port: u16,
) {
    let device_test = node.connect_device_test();
    device_test.set_srp_client_auto_start_mode(true).await.unwrap_or_else(|err| {
        panic!("DeviceTest.SetSrpClientAutoStartMode on {:?}: {err:?}", node.name())
    });
    let fidl_addr = fnet::Ipv6Address { addr: host_addr.octets() };
    device_test
        .set_srp_client_host(host_name, &[fidl_addr])
        .await
        .unwrap_or_else(|err| panic!("DeviceTest.SetSrpClientHost on {:?}: {err:?}", node.name()))
        .map_err(zx::Status::err_from_raw)
        .unwrap_or_else(|status| {
            panic!("DeviceTest.SetSrpClientHost({host_name:?}) on {:?}: {status}", node.name())
        });
    let config = flowpan_test::DeviceTestAddSrpClientServiceRequest {
        instance_name: Some(instance.to_string()),
        service_name: Some(service_name.to_string()),
        subtypes: (!subtypes.is_empty())
            .then(|| subtypes.iter().map(|s| (*s).to_string()).collect()),
        port: Some(port),
        ..Default::default()
    };
    device_test
        .add_srp_client_service(&config)
        .await
        .unwrap_or_else(|err| {
            panic!("DeviceTest.AddSrpClientService on {:?}: {err:?}", node.name())
        })
        .map_err(zx::Status::err_from_raw)
        .unwrap_or_else(|status| {
            panic!(
                "DeviceTest.AddSrpClientService({instance:?}, {service_name:?}) on {:?}: {status}",
                node.name()
            )
        });
}

/// Waits until `node`'s SRP client reports service `instance` in `expected_state`.
pub async fn wait_for_srp_client_service_state(
    node: &Node<'_>,
    instance: &str,
    expected_state: flowpan_test::SrpClientItemState,
) {
    info!(
        "waiting for {:?} SRP client service {instance:?} to reach {expected_state:?}",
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
        services
            .iter()
            .any(|svc| {
                let name = svc.instance_name.as_deref().unwrap_or_else(|| {
                    panic!("SrpClientServiceInfo.instance_name missing on {:?}", node.name())
                });
                let item_state = svc.state.unwrap_or_else(|| {
                    panic!("SrpClientServiceInfo.state missing on {:?}", node.name())
                });
                name == instance && item_state == expected_state
            })
            .then_some(())
    })
    .await;
}
