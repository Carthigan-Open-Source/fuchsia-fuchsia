// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! IP reachability between Thread nodes, and between them and other hosts.

use fidl_test_lowpan_rfsim as rfsim;
use futures::StreamExt as _;
use log::info;
use std::pin::pin;
use thread_testing_common::ThreadTestNetwork;
use thread_testing_common::utilities::{RealmExt as _, form_and_join};

/// Whether `node_id` acknowledged `transmission`.
fn acked_by(transmission: &rfsim::Transmission, node_id: rfsim::NodeId) -> bool {
    transmission
        .destinations
        .iter()
        .any(|destination| destination.node_id == node_id && destination.acked)
}

/// A Thread-only node given the network's dataset ends up on one Thread network with the Thread
/// Border Router that formed it: unicast frames flow both ways over the medium and are
/// acknowledged, and the Thread Border Router reaches the node at its off-mesh routable address.
#[fuchsia::test]
async fn thread_node_joins_border_router_network() {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let network = ThreadTestNetwork::builder()
        .add_border_router_node("tbr-1")
        .add_thread_node("node-1")
        .build(&sandbox)
        .await;
    let tbr = network.node("tbr-1");
    let joiner = network.node("node-1");
    tbr.wait_for_lowpan_device().await;
    joiner.wait_for_lowpan_device().await;

    // Capture everything transmitted on the network from here on.
    let transmissions = network.watch_transmissions().await;

    // Attaching takes unicast frames both ways (e.g. Child ID Request and Response), each
    // acknowledged by its receiver. The transmissions are read while the nodes attach, so that
    // the medium's queue for the watcher does not overflow if attaching takes long. The watcher
    // is dropped once both are seen, so the medium stops queueing transmissions for it.
    let (tbr_id, joiner_id) = (tbr.node_id(), joiner.node_id());
    let acks = async move {
        let mut transmissions = pin!(transmissions);
        let (mut tbr_acked, mut joiner_acked) = (false, false);
        while !(tbr_acked && joiner_acked) {
            let transmission = transmissions.next().await.expect("transmission stream ended");
            tbr_acked |= transmission.node_id == joiner_id && acked_by(&transmission, tbr_id);
            joiner_acked |= transmission.node_id == tbr_id && acked_by(&transmission, joiner_id);
        }
    };
    let ((), ()) = futures::join!(form_and_join(tbr, joiner), acks);

    // The Thread Border Router reaches the node at its off-mesh routable address. Both nodes form
    // an OMR address once the Thread Border Router publishes its OMR prefix; waiting for both
    // ensures the TBR also has a source address and route (even if partitions merged with the
    // joiner as leader and the TBR re-attached).
    let (tbr_omr, omr) = futures::join!(
        tbr.wait_for_off_mesh_routable_address(),
        joiner.wait_for_off_mesh_routable_address(),
    );
    info!("{:?} OMR address: {tbr_omr}, {:?} OMR address: {omr}", tbr.name(), joiner.name());
    tbr.realm().ping_until_answered(omr).await;

    network.shutdown().await;
}

/// A Wi-Fi node on the Thread Border Router's WLAN reaches a Thread-only node at its off-mesh
/// routable address, through the Thread Border Router.
///
/// The Thread Border Router advertises on the WLAN an on-link prefix, from which the Wi-Fi node
/// forms an address, and a route to the OMR prefix through itself. It publishes in the Thread
/// network data a route back to the WLAN, and forwards between the two.
#[fuchsia::test]
async fn wifi_node_reaches_thread_node() {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let network = ThreadTestNetwork::builder()
        .add_border_router_node("tbr-1")
        .add_thread_node("node-1")
        .add_wifi_node("wifi-1")
        .build(&sandbox)
        .await;
    let tbr = network.node("tbr-1");
    let joiner = network.node("node-1");
    let wifi_node = network.wifi_node("wifi-1");
    tbr.wait_for_lowpan_device().await;
    joiner.wait_for_lowpan_device().await;

    form_and_join(tbr, joiner).await;

    let omr = joiner.wait_for_off_mesh_routable_address().await;
    info!("{:?} OMR address: {omr}", joiner.name());
    let wifi_addr = wifi_node.wait_for_routable_address().await;
    info!("{:?} address: {wifi_addr}", wifi_node.name());
    // The Thread-only node replies through the Thread network: see `ThreadNodeKind::ThreadOnly`.
    assert!(
        wifi_addr.is_unique_local(),
        "{:?}'s address {wifi_addr} is not covered by {:?}'s fc00::/7 route",
        wifi_node.name(),
        joiner.name(),
    );
    wifi_node.realm().ping_until_answered(omr).await;

    network.shutdown().await;
}
