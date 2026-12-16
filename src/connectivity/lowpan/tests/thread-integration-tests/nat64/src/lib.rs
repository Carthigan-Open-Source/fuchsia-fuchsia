// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! NAT64 tests: Thread nodes reaching IPv4 hosts through a Thread Border Router's NAT64
//! translator.

use fidl_fuchsia_net as fnet;
use fidl_fuchsia_net_masquerade as fnet_masquerade;
use log::info;
use net_declare::fidl_subnet;
use thread_testing_common::utilities::{RealmExt as _, form_and_join};
use thread_testing_common::{INTERNET_HOST_V4, MasqueradeInstance, ThreadTestNetwork};

/// `lowpan-ot-driver`'s default NAT64 IPv4 CIDR, which OpenThread's translator uses as the source
/// of translated packets (see `Nat64::get_default_nat64_cidr`).
const NAT64_IPV4_POOL: fnet::Subnet = fidl_subnet!("240.16.0.0/24");

/// A Thread-only node reaches an IPv4 host on the internet, behind the WLAN router, through NAT64.
///
/// The Thread Border Router publishes a NAT64 prefix in the Thread network data. It translates the
/// node's IPv6 packets to that prefix into IPv4 packets from its NAT64 pool, and sends those
/// through the default route the WLAN router leased it, masqueraded behind the IPv4 address the
/// router leased it too, so that the host's replies come back to it.
#[fuchsia::test]
async fn thread_node_reaches_ipv4_host_via_nat64() {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let network = ThreadTestNetwork::builder()
        .add_wlan_router()
        .add_border_router_node("tbr-1")
        .add_thread_node("node-1")
        .build(&sandbox)
        .await;
    let tbr = network.node("tbr-1");
    let thread_node = network.node("node-1");
    let tbr_wlan = tbr.wlan_interface().expect("a Thread Border Router has a WLAN interface");
    tbr.wait_for_lowpan_device().await;
    thread_node.wait_for_lowpan_device().await;

    form_and_join(tbr, thread_node).await;
    info!("enabling NAT64 on {:?}", tbr.name());
    tbr.set_nat64_enabled(true).await;

    info!("waiting for {:?}'s NAT64 prefix", thread_node.name());
    let nat64_prefix = thread_node.wait_for_nat64_prefix().await;
    info!("{:?} NAT64 prefix: {nat64_prefix}", thread_node.name());
    let dst = nat64_prefix.embed(INTERNET_HOST_V4);
    // OpenThread derives its NAT64 prefix from the Thread Border Router's unique local prefix, so
    // the Thread-only node routes it through the Thread network: see `ThreadNodeKind::ThreadOnly`.
    assert!(dst.is_unique_local(), "NAT64 address {dst} is not a unique local address");

    let masquerade = tbr
        .test_services()
        .wait_for_masquerade_instances(|instances| instances.iter().any(|i| i.enabled))
        .await;
    assert_eq!(
        masquerade,
        [MasqueradeInstance {
            config: fnet_masquerade::ControlConfig {
                src_subnet: NAT64_IPV4_POOL,
                output_interface: tbr_wlan.id(),
            },
            enabled: true,
        }]
    );

    // The Thread Border Router doesn't forward packets from mesh-local addresses off the mesh, so
    // the ping must come from the node's OMR address. Once the node has one, its netstack picks it
    // for the NAT64 address, with which it shares the Thread Border Router's unique local prefix.
    let omr = thread_node.wait_for_off_mesh_routable_address().await;
    info!("{:?} OMR address: {omr}", thread_node.name());
    thread_node.realm().ping_until_answered(dst).await;

    network.shutdown().await;
}
