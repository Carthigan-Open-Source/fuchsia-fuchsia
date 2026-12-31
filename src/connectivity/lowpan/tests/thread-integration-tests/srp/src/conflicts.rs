// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! SRP host and service name conflict tests (test plan section 2.1.4).

use crate::helpers::{
    PublishedMdnsHost, find_srp_server_host, find_srp_server_service, setup_tbr_and_two_eds,
    setup_tbr_ed_and_wifi, srp_client_counters, wait_for_srp_client_host_state,
    wait_for_srp_client_rejection, wait_for_srp_server_host_absent, wait_for_srp_server_service,
};
use assert_matches::assert_matches;
use fidl_fuchsia_lowpan_experimental as flowpan_experimental;
use fidl_fuchsia_lowpan_test as flowpan_test;
use std::net::Ipv6Addr;
use test_case::test_case;
use thread_testing_common::srp::{register_srp_service, wait_for_srp_client_service_state};

const INFRA_HOST_ADDR: Ipv6Addr = Ipv6Addr::new(0xfd91, 0x83ed, 0xd6f4, 0x0a81, 0, 0, 0, 0x1234);

/// TC2.1.4.1: A second Thread node registering a duplicate SRP host name is rejected while the
/// first node's registration stays active.
#[fuchsia::test]
async fn duplicate_host_name_from_second_thread_node_is_rejected() {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (network, ed1_omr, ed2_omr) = setup_tbr_and_two_eds(&sandbox).await;
    let tbr = network.node("tbr-1");
    let ed1 = network.node("ed-1");
    let ed2 = network.node("ed-2");
    let ed2_test = ed2.connect_device_test();

    register_srp_service(ed1, "ot-ed", ed1_omr, "ed1", "_ed._tcp", &[], 12345).await;
    wait_for_srp_client_service_state(ed1, "ed1", flowpan_test::SrpClientItemState::Registered)
        .await;
    let _svc1 = wait_for_srp_server_service(
        tbr,
        "ed1._ed._tcp.default.service.arpa.",
        "initial registration",
        |svc| svc.deleted == Some(false),
    )
    .await;

    let prev_dup = srp_client_counters(ed2)
        .await
        .rejected_duplicate
        .expect("SrpClientCounters.rejected_duplicate present");
    register_srp_service(ed2, "ot-ed", ed2_omr, "ed2", "_ed._tcp", &[], 12331).await;
    let _dup = wait_for_srp_client_rejection(ed2, "ed2", prev_dup).await;

    assert_matches!(find_srp_server_service(tbr, "ed2._ed._tcp.default.service.arpa.").await, None);
    assert_matches!(
        find_srp_server_service(tbr, "ed1._ed._tcp.default.service.arpa.").await,
        Some(flowpan_experimental::SrpServerService { deleted: Some(false), .. })
    );

    ed2_test
        .clear_srp_client_host_and_services()
        .await
        .expect("DeviceTest.ClearSrpClientHostAndServices FIDL call succeeds");
    network.shutdown().await;
}

/// TC2.1.4.4: Removing an SRP host (including its key lease) allows the same node or another
/// Thread node to register that host name again.
#[fuchsia::test]
async fn removed_host_can_be_re_registered_by_same_or_another_node() {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (network, ed1_omr, ed2_omr) = setup_tbr_and_two_eds(&sandbox).await;
    let tbr = network.node("tbr-1");
    let ed1 = network.node("ed-1");
    let ed2 = network.node("ed-2");
    let ed1_test = ed1.connect_device_test();

    register_srp_service(ed1, "ot-host", ed1_omr, "ot-service", "_ipps._tcp", &[], 12345).await;
    wait_for_srp_client_service_state(
        ed1,
        "ot-service",
        flowpan_test::SrpClientItemState::Registered,
    )
    .await;

    // Remove host including its key lease, then re-register from the same node.
    ed1_test
        .remove_srp_client_host_and_services(/*remove_key_lease=*/ true)
        .await
        .expect("DeviceTest.RemoveSrpClientHostAndServices FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("RemoveSrpClientHostAndServices succeeds");
    wait_for_srp_client_host_state(ed1, flowpan_test::SrpClientItemState::Removed).await;
    wait_for_srp_server_host_absent(tbr, "ot-host.default.service.arpa.").await;

    register_srp_service(ed1, "ot-host", ed1_omr, "ot-service", "_ipps._tcp", &[], 12345).await;
    wait_for_srp_client_service_state(
        ed1,
        "ot-service",
        flowpan_test::SrpClientItemState::Registered,
    )
    .await;
    let _svc = wait_for_srp_server_service(
        tbr,
        "ot-service._ipps._tcp.default.service.arpa.",
        "re-registered by same node",
        |svc| svc.deleted == Some(false),
    )
    .await;

    // Remove host including its key lease again, then register the same host from another node.
    ed1_test
        .remove_srp_client_host_and_services(/*remove_key_lease=*/ true)
        .await
        .expect("DeviceTest.RemoveSrpClientHostAndServices FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("RemoveSrpClientHostAndServices succeeds");
    wait_for_srp_client_host_state(ed1, flowpan_test::SrpClientItemState::Removed).await;
    wait_for_srp_server_host_absent(tbr, "ot-host.default.service.arpa.").await;

    register_srp_service(ed2, "ot-host", ed2_omr, "ot-service-2", "_ipps._tcp", &[], 12346).await;
    wait_for_srp_client_service_state(
        ed2,
        "ot-service-2",
        flowpan_test::SrpClientItemState::Registered,
    )
    .await;
    let entry = wait_for_srp_server_service(
        tbr,
        "ot-service-2._ipps._tcp.default.service.arpa.",
        "registered by second node",
        |svc| svc.deleted == Some(false),
    )
    .await;
    assert_eq!(
        entry.host.and_then(|host| host.name).as_deref(),
        Some("ot-host.default.service.arpa.")
    );

    network.shutdown().await;
}

/// TC2.1.4.5: An SRP registration whose host name conflicts with a host already advertised over
/// mDNS on the infrastructure link is rejected.
///
/// Uses an mDNS-enabled `WifiNode` in place of a NUC running `avahi-publish`.
#[fuchsia::test]
async fn host_name_conflicting_with_infra_mdns_is_rejected() {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (network, ed_omr) = setup_tbr_ed_and_wifi(&sandbox).await;
    let tbr = network.node("tbr-1");
    let ed = network.node("ed-1");
    let wifi = network.wifi_node("wifi-1");
    let ed_test = ed.connect_device_test();

    let published_host = PublishedMdnsHost::publish(wifi, "nuchost", INFRA_HOST_ADDR).await;

    let prev_dup = srp_client_counters(ed)
        .await
        .rejected_duplicate
        .expect("SrpClientCounters.rejected_duplicate present");
    register_srp_service(ed, "nuchost", ed_omr, "ed", "_ed._tcp", &[], 12345).await;
    let _dup = wait_for_srp_client_rejection(ed, "ed", prev_dup).await;

    assert_matches!(find_srp_server_service(tbr, "ed._ed._tcp.default.service.arpa.").await, None);
    assert_matches!(find_srp_server_host(tbr, "nuchost.default.service.arpa.").await, None);

    ed_test
        .clear_srp_client_host_and_services()
        .await
        .expect("DeviceTest.ClearSrpClientHostAndServices FIDL call succeeds");
    drop(published_host);
    network.shutdown().await;
}

/// TC2.1.4.6: An SRP registration whose service instance conflicts with a service already
/// advertised over mDNS on the infrastructure link is rejected across host/port combinations.
///
/// Uses an mDNS-enabled `WifiNode` in place of a NUC running `avahi-publish`.
#[test_case("nuchost", 11111; "same_host_different_port")]
#[test_case("ed-node", 12345; "different_host_same_port")]
#[test_case("ed-node", 11111; "different_host_different_port")]
#[fuchsia::test]
async fn service_name_conflicting_with_infra_mdns_is_rejected(client_host: &str, client_port: u16) {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (network, ed_omr) = setup_tbr_ed_and_wifi(&sandbox).await;
    let tbr = network.node("tbr-1");
    let ed = network.node("ed-1");
    let wifi = network.wifi_node("wifi-1");
    let ed_test = ed.connect_device_test();

    let published = PublishedMdnsHost::publish(wifi, "nuchost", INFRA_HOST_ADDR).await;
    published.publish_service("_nuc._tcp.", "nuc-service", 12345).await;

    let prev_dup = srp_client_counters(ed)
        .await
        .rejected_duplicate
        .expect("SrpClientCounters.rejected_duplicate present");
    register_srp_service(ed, client_host, ed_omr, "nuc-service", "_nuc._tcp", &[], client_port)
        .await;
    let _dup = wait_for_srp_client_rejection(ed, "nuc-service", prev_dup).await;

    assert_matches!(
        find_srp_server_service(tbr, "nuc-service._nuc._tcp.default.service.arpa.").await,
        None
    );
    assert_matches!(
        find_srp_server_host(tbr, &format!("{client_host}.default.service.arpa.")).await,
        None
    );

    ed_test
        .clear_srp_client_host_and_services()
        .await
        .expect("DeviceTest.ClearSrpClientHostAndServices FIDL call succeeds");
    drop(published);
    network.shutdown().await;
}
