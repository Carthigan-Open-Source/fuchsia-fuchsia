// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! SRP service registration tests (test plan sections 2.1.2 and 2.1.3).

use crate::helpers::{setup_srp_network, srp_server_services, wait_for_srp_server_service};
use fidl_fuchsia_lowpan_device as flowpan_device;
use fidl_fuchsia_lowpan_experimental as flowpan_experimental;
use fidl_fuchsia_lowpan_test as flowpan_test;
use fidl_fuchsia_net as fnet;
use hickory_proto::rr::{Name, RecordType};
use log::info;
use std::collections::HashSet;
use std::net::Ipv6Addr;
use std::ops::RangeInclusive;
use thread_testing_common::dnssd::{
    aaaa_records, has_mdns_endpoint, ptr_records, query_mdns_ptr, srv_records,
    wait_for_dns_answers, wait_for_mdns_instances, wait_for_mdns_ptr,
};
use thread_testing_common::srp::{
    register_srp_service, wait_for_srp_client_service_state, wait_for_srp_server_state,
};
use thread_testing_common::utilities::{poll_until, provisioning_params};
use thread_testing_common::{Node, ThreadTestNetwork};

/// TC2.1.2.5: An SRP service registered with subtypes is discoverable via unicast DNS and mDNS
/// on both its main service type and its subtypes.
///
/// Uses a non-sleepy `EndDevice` in place of a SED and a `WifiNode` running Fuchsia's `mdns`
/// component in place of a NUC with Avahi.
#[fuchsia::test]
async fn service_with_subtypes_is_discoverable_via_dns_and_mdns() {
    const SERVICE_PORT: u16 = 1287;
    const UNKNOWN_SUBTYPE_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(500);

    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (network, [ed_omr]) = setup_srp_network(&sandbox, ["ed-1"], Some("wifi-1")).await;
    let tbr = network.node("tbr-1");
    let ed = network.node("ed-1");
    let wifi = network.wifi_node("wifi-1");
    let tbr_omr = tbr.wait_for_off_mesh_routable_address().await;
    info!("tbr OMR={tbr_omr}, ed OMR={ed_omr}");

    register_srp_service(ed, "ed", ed_omr, "ed", "_ed._udp", &["_sub1", "_sub2"], SERVICE_PORT)
        .await;
    wait_for_srp_client_service_state(ed, "ed", flowpan_test::SrpClientItemState::Registered).await;

    let client_services = ed
        .connect_device_test()
        .get_srp_client_state()
        .await
        .expect("DeviceTest.GetSrpClientState FIDL call succeeds")
        .services
        .expect("SrpClientState.services present");
    let client_ed = client_services
        .iter()
        .find(|svc| {
            svc.instance_name.as_deref().expect("SrpClientServiceInfo.instance_name present")
                == "ed"
        })
        .expect("SRP client service `ed` present");
    assert_eq!(client_ed.service_name.as_deref(), Some("_ed._udp"));
    assert_eq!(
        client_ed.subtypes.as_deref(),
        Some(["_sub1".to_string(), "_sub2".to_string()].as_slice()),
    );

    let entry = wait_for_srp_server_service(
        tbr,
        "ed._ed._udp.default.service.arpa.",
        "initial registration with subtypes",
        |svc| svc.deleted == Some(false),
    )
    .await;
    assert_eq!(entry.port, Some(SERVICE_PORT));
    assert_eq!(
        entry.subtypes.as_deref(),
        Some(["_sub1".to_string(), "_sub2".to_string()].as_slice()),
    );

    // Resolve host AAAA record via unicast DNS to the Border Router's DNS-SD server.
    let aaaa_resp =
        wait_for_dns_answers(ed, tbr_omr, "ed.default.service.arpa.", RecordType::AAAA).await;
    assert_eq!(
        aaaa_records(&aaaa_resp.answers),
        vec![ed_omr],
        "unexpected AAAA answer: {aaaa_resp:?}",
    );

    // Browse main service and both subtypes via PTR.
    let expected_ptr =
        Name::from_ascii("ed._ed._udp.default.service.arpa.").expect("valid PTR name");
    for qname in [
        "_ed._udp.default.service.arpa.",
        "_sub1._sub._ed._udp.default.service.arpa.",
        "_sub2._sub._ed._udp.default.service.arpa.",
    ] {
        let resp = wait_for_dns_answers(ed, tbr_omr, qname, RecordType::PTR).await;
        assert_eq!(
            ptr_records(&resp.answers),
            vec![expected_ptr.clone()],
            "unexpected PTR answer for {qname}: {resp:?}",
        );
    }

    // Resolve the service SRV record (port and target host) and verify the host's AAAA record in
    // the additional section.
    let srv_resp =
        wait_for_dns_answers(ed, tbr_omr, "ed._ed._udp.default.service.arpa.", RecordType::SRV)
            .await;
    let expected_host = Name::from_ascii("ed.default.service.arpa.").expect("valid host name");
    assert_eq!(
        srv_records(&srv_resp.answers),
        vec![(SERVICE_PORT, expected_host)],
        "unexpected SRV answer: {srv_resp:?}",
    );
    assert!(
        aaaa_records(&srv_resp.additionals).contains(&ed_omr),
        "expected {ed_omr} in SRV additional section: {srv_resp:?}",
    );

    let mdns_instances = wait_for_mdns_instances(wifi, "_ed._udp.", &["ed"]).await;
    let mdns_ed = mdns_instances.get("ed").expect("mDNS instance `ed` present");
    assert!(
        has_mdns_endpoint(mdns_ed, ed_omr, SERVICE_PORT),
        "expected [{ed_omr}]:{SERVICE_PORT} in mDNS instance addresses: {mdns_ed:?}",
    );

    let expected_mdns_ptr = Name::from_ascii("ed._ed._udp.local.").expect("valid mDNS PTR name");
    for qname in ["_sub1._sub._ed._udp.local.", "_sub2._sub._ed._udp.local."] {
        let targets = wait_for_mdns_ptr(wifi.realm(), wifi.wlan_interface(), qname).await;
        assert_eq!(
            targets,
            vec![expected_mdns_ptr.clone()],
            "unexpected mDNS PTR answer for {qname}",
        );
    }

    let unknown_sub = query_mdns_ptr(
        wifi.realm(),
        wifi.wlan_interface(),
        "_unknown._sub._ed._udp.local.",
        UNKNOWN_SUBTYPE_TIMEOUT,
    )
    .await;
    assert!(
        unknown_sub.is_empty(),
        "unexpected PTR answer for unregistered subtype: {unknown_sub:?}",
    );

    network.shutdown().await;
}

/// Registers two SRP services per host for each index in `range`, clearing SRP client state
/// between hosts so a single end device can populate many distinct SRP hosts.
async fn register_batch(node: &Node<'_>, omr: Ipv6Addr, range: RangeInclusive<usize>) {
    let device_test = node.connect_device_test();
    device_test
        .set_srp_client_auto_start_mode(true)
        .await
        .expect("DeviceTest.SetSrpClientAutoStartMode FIDL call succeeds");
    let fidl_omr = fnet::Ipv6Address { addr: omr.octets() };
    for idx in range {
        let host = format!("host{idx}");
        let inst1 = format!("host{idx}");
        let inst2 = format!("host{idx}-2");
        device_test
            .set_srp_client_host(&host, &[fidl_omr])
            .await
            .expect("DeviceTest.SetSrpClientHost FIDL call succeeds")
            .map_err(zx::Status::err_from_raw)
            .expect("SetSrpClientHost succeeds");
        device_test
            .add_srp_client_service(&flowpan_test::DeviceTestAddSrpClientServiceRequest {
                instance_name: Some(inst1.clone()),
                service_name: Some("_ed1._tcp".to_string()),
                port: Some(12001),
                ..Default::default()
            })
            .await
            .expect("DeviceTest.AddSrpClientService FIDL call succeeds")
            .map_err(zx::Status::err_from_raw)
            .expect("AddSrpClientService succeeds");
        device_test
            .add_srp_client_service(&flowpan_test::DeviceTestAddSrpClientServiceRequest {
                instance_name: Some(inst2.clone()),
                service_name: Some("_ed2._tcp".to_string()),
                port: Some(12002),
                ..Default::default()
            })
            .await
            .expect("DeviceTest.AddSrpClientService FIDL call succeeds")
            .map_err(zx::Status::err_from_raw)
            .expect("AddSrpClientService succeeds");
        wait_for_srp_client_service_state(
            node,
            &inst1,
            flowpan_test::SrpClientItemState::Registered,
        )
        .await;
        wait_for_srp_client_service_state(
            node,
            &inst2,
            flowpan_test::SrpClientItemState::Registered,
        )
        .await;
        device_test
            .clear_srp_client_host_and_services()
            .await
            .expect("DeviceTest.ClearSrpClientHostAndServices FIDL call succeeds");
    }
}

/// Not in the test plan: exercises registering many SRP services across multiple hosts and
/// verifying storage on the SRP server and discovery over mDNS.
///
/// Adapted from test plan case 2.1.3.5 (which registers 500 services across two nodes, 125 hosts
/// x 2 services per node), but scales down to 10 hosts x 2 services per node (20 hosts / 40
/// services total) because mDNS probing takes ~2s per host (~4+ min at full scale), which exceeds
/// CQ runtime budgets.
#[fuchsia::test]
async fn many_services_across_multiple_hosts_are_discoverable() {
    const HOSTS_PER_NODE: usize = 10;
    const TOTAL_HOSTS: usize = HOSTS_PER_NODE * 2;

    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (network, [ed1_omr, ed2_omr]) =
        setup_srp_network(&sandbox, ["ed-1", "ed-2"], Some("wifi-1")).await;
    let tbr = network.node("tbr-1");
    let ed1 = network.node("ed-1");
    let ed2 = network.node("ed-2");
    let wifi = network.wifi_node("wifi-1");

    // Register 2 services per host concurrently across `ed-1` and `ed-2`.
    futures::join!(
        register_batch(ed1, ed1_omr, 1..=HOSTS_PER_NODE),
        register_batch(ed2, ed2_omr, (HOSTS_PER_NODE + 1)..=TOTAL_HOSTS),
    );

    let active_names: HashSet<String> = srp_server_services(tbr)
        .await
        .into_iter()
        .filter(|svc| svc.deleted == Some(false))
        .filter_map(|svc| svc.instance_name.map(|name| name.to_ascii_lowercase()))
        .collect();
    assert_eq!(active_names.len(), TOTAL_HOSTS * 2);

    let mut expected_ed1 = Vec::with_capacity(TOTAL_HOSTS);
    let mut expected_ed2 = Vec::with_capacity(TOTAL_HOSTS);
    for idx in 1..=TOTAL_HOSTS {
        let name1 = format!("host{idx}._ed1._tcp.default.service.arpa.");
        let name2 = format!("host{idx}-2._ed2._tcp.default.service.arpa.");
        assert!(active_names.contains(&name1), "missing service {name1} on SRP server");
        assert!(active_names.contains(&name2), "missing service {name2} on SRP server");
        expected_ed1.push(format!("host{idx}"));
        expected_ed2.push(format!("host{idx}-2"));
    }

    let (mdns_ed1, mdns_ed2) = futures::join!(
        wait_for_mdns_instances(wifi, "_ed1._tcp.", &expected_ed1),
        wait_for_mdns_instances(wifi, "_ed2._tcp.", &expected_ed2),
    );
    assert_eq!(mdns_ed1.len(), TOTAL_HOSTS);
    assert_eq!(mdns_ed2.len(), TOTAL_HOSTS);

    network.shutdown().await;
}

/// Not in the test plan: verifies that removing registered SRP services without calling clear
/// returns entries to OpenThread's `otSrpClientBuffers` pool via `openthread_rust`'s removal
/// callback, which only receives `kRemoved` entries after a live SRP server acknowledges
/// unregistration.
#[fuchsia::test]
async fn srp_client_removal_reuses_service_buffer_pool() {
    const MAX_PROBE_ENTRIES: usize = 128;
    const SERVICE_TYPE: &str = "_pool._udp";
    const HOST_NAME: &str = "pool-ed";

    let sandbox = netemul::TestSandbox::new().expect("create netemul sandbox");
    let network = ThreadTestNetwork::builder()
        .add_border_router_node("tbr-1")
        .add_end_device_node("ed-1")
        .build(&sandbox)
        .await;
    let tbr = network.node("tbr-1");
    let ed = network.node("ed-1");

    tbr.wait_for_lowpan_device().await;
    ed.wait_for_lowpan_device().await;

    // Probe pool capacity while the end device is offline and stopped so no probe updates are sent.
    let device_test = ed.connect_device_test();
    device_test.stop_srp_client().await.expect("DeviceTest.StopSrpClient FIDL call succeeds");
    let probe_addr =
        fnet::Ipv6Address { addr: Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1).octets() };
    device_test
        .set_srp_client_host(HOST_NAME, &[probe_addr])
        .await
        .expect("DeviceTest.SetSrpClientHost FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("SetSrpClientHost succeeds");
    let mut capacity = None;
    for idx in 0..MAX_PROBE_ENTRIES {
        let port = 12000 + u16::try_from(idx).expect("service index fits in u16");
        let res = device_test
            .add_srp_client_service(&flowpan_test::DeviceTestAddSrpClientServiceRequest {
                instance_name: Some(format!("probe-{idx}")),
                service_name: Some(SERVICE_TYPE.to_string()),
                port: Some(port),
                ..Default::default()
            })
            .await
            .expect("DeviceTest.AddSrpClientService FIDL call succeeds")
            .map_err(zx::Status::err_from_raw);
        match res {
            Ok(()) => {}
            Err(zx::Status::NO_MEMORY) => {
                capacity = Some(idx);
                break;
            }
            Err(err) => panic!("unexpected error probing SRP service pool at index {idx}: {err}"),
        }
    }
    let capacity = capacity.expect("SRP client service pool exhausts within probe limit");
    assert!(capacity > 0, "SRP client service pool has at least one entry");
    info!("detected SRP client service buffer pool capacity = {capacity}");
    device_test
        .clear_srp_client_host_and_services()
        .await
        .expect("DeviceTest.ClearSrpClientHostAndServices FIDL call succeeds");
    let cleared_services = device_test
        .get_srp_client_state()
        .await
        .expect("DeviceTest.GetSrpClientState FIDL call succeeds")
        .services
        .expect("SrpClientState.services present");
    assert_eq!(cleared_services, vec![]);

    info!("forming Thread network on tbr-1");
    tbr.form_network(&provisioning_params()).await;
    tbr.wait_for_role(flowpan_device::Role::Leader).await;
    wait_for_srp_server_state(tbr, flowpan_experimental::SrpServerState::Running).await;

    let dataset = tbr.active_dataset().await;
    info!("joining ed-1 to tbr-1's network");
    ed.join_network(&dataset).await;
    let ((), ed_omr) = futures::join!(
        ed.wait_for_role(flowpan_device::Role::EndDevice),
        ed.wait_for_off_mesh_routable_address(),
    );

    device_test
        .set_srp_client_auto_start_mode(true)
        .await
        .expect("DeviceTest.SetSrpClientAutoStartMode FIDL call succeeds");
    let fidl_ed_omr = fnet::Ipv6Address { addr: ed_omr.octets() };
    device_test
        .set_srp_client_host(HOST_NAME, &[fidl_ed_omr])
        .await
        .expect("DeviceTest.SetSrpClientHost FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("SetSrpClientHost succeeds");

    // Register and remove more services than the pool holds without clearing in between.
    let iterations = capacity + 2;
    for idx in 0..iterations {
        let instance = format!("svc-{idx}");
        let port = 13000 + u16::try_from(idx).expect("service index fits in u16");
        info!("registering SRP service {instance} ({}/{iterations})", idx + 1);
        device_test
            .add_srp_client_service(&flowpan_test::DeviceTestAddSrpClientServiceRequest {
                instance_name: Some(instance.clone()),
                service_name: Some(SERVICE_TYPE.to_string()),
                port: Some(port),
                ..Default::default()
            })
            .await
            .expect("DeviceTest.AddSrpClientService FIDL call succeeds")
            .map_err(zx::Status::err_from_raw)
            .expect("AddSrpClientService succeeds");
        wait_for_srp_client_service_state(
            ed,
            &instance,
            flowpan_test::SrpClientItemState::Registered,
        )
        .await;

        info!("removing SRP service {instance} and waiting for callback cleanup");
        device_test
            .remove_srp_client_service(&instance, SERVICE_TYPE)
            .await
            .expect("DeviceTest.RemoveSrpClientService FIDL call succeeds")
            .map_err(zx::Status::err_from_raw)
            .expect("RemoveSrpClientService succeeds");
        poll_until(|| async {
            let services = device_test
                .get_srp_client_state()
                .await
                .expect("DeviceTest.GetSrpClientState FIDL call succeeds")
                .services
                .expect("SrpClientState.services present");
            services
                .iter()
                .all(|svc| {
                    svc.instance_name
                        .as_deref()
                        .expect("SrpClientServiceInfo.instance_name present")
                        != instance
                })
                .then_some(())
        })
        .await;
    }
    let final_services = device_test
        .get_srp_client_state()
        .await
        .expect("DeviceTest.GetSrpClientState FIDL call succeeds")
        .services
        .expect("SrpClientState.services present");
    assert_eq!(final_services, vec![]);

    network.shutdown().await;
}
