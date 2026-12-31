// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A hermetic Thread network for integration tests.
//!
//! [`ThreadTestNetwork`] runs any number of Thread nodes, each `lowpan-ot-driver` on top of
//! `ot-rcp-fuchsia` in its own netemul realm (with its own netstack, mdns and lowpanservice):
//!
//! * Thread Border Routers ([`ThreadNodeKind::BorderRouter`]) also have a WLAN client interface.
//!   All of them are on one netemul network, standing for the home WLAN, and route between it and
//!   the Thread network.
//! * Thread-only nodes ([`ThreadNodeKind::ThreadOnly`]) have no interface besides the LoWPAN one
//!   and operate as router-capable Full Thread Devices.
//! * Thread end devices ([`ThreadNodeKind::EndDevice`]) likewise have no WLAN interface, and run
//!   in non-router `"rn"` mode so they stay children of a router or border router.
//!
//! It can also run Wi-Fi nodes ([`WifiNode`]): a netstack (and optionally `mdns`), with a WLAN
//! client interface on that same network.
//!
//! The WLAN can have a router ([`ThreadTestNetworkBuilder::add_wlan_router`]), a netstack alone
//! too, standing for the home Wi-Fi router and the internet behind it ([`INTERNET_HOST_V6`]). It
//! configures the other hosts on the WLAN as a home router does: their IPv4 addresses and default
//! routes as if its DHCP server had leased them, and their IPv6 ones through stateless address
//! autoconfiguration from the prefix it advertises ([`WLAN_ROUTER_PREFIX`]). [`WlanRouterOptions`]
//! changes what it runs ([`ThreadTestNetworkBuilder::add_wlan_router_with`]). Without it, the WLAN
//! has no router but the Thread Border Routers, and no IPv4 addresses.
//!
//! All the Thread nodes of a network join the same `rf-medium-dispatcher` (the simulated IEEE
//! 802.15.4 medium, in a netemul realm of its own), which determines which nodes can hear each
//! other. Each [`ThreadTestNetwork`] spawns its own medium.
//!
//! Must be used on a local (single-threaded) executor, which is what `#[fuchsia::test]` provides by
//! default. Packages of tests using the fixture must list `thread_test_subpackages` from
//! `thread_test_package.gni` as their `subpackages`; `expect_includes` automatically adds
//! `client.shard.cml` to generated test manifests (`fuchsia_unittest_package`).
//! Tests end with [`ThreadTestNetwork::shutdown`]; dropping the network without it panics.

pub mod dnssd;
mod medium;
mod node;
mod realm;
pub mod srp;
mod test_services;
pub mod utilities;
mod wifi_node;
mod wlan_router;

pub use node::{
    FavoredPrefix, FavoredPrefixes, LOWPAN_INTERFACE_NAME, Nat64Prefix, Node, OperationalDataset,
    ThreadNodeKind, parse_ipv6_prefix,
};
pub use realm::{
    RouteKind, WLAN_INTERFACE_NAME, wait_for_ipv6_address, wait_for_ipv6_route,
    wait_for_preferred_ipv6_addresses,
};
pub use test_services::{MasqueradeInstance, TestServices};
pub use wifi_node::WifiNode;
pub use wlan_router::{INTERNET_HOST_V4, INTERNET_HOST_V6, WLAN_ROUTER_PREFIX, WlanRouterOptions};

use fidl_test_lowpan_rfsim as rfsim;
use futures::{Stream, StreamExt as _, stream};
use medium::MediumRealm;
use std::collections::HashSet;
use wlan_router::WlanRouter;

/// Name of the netemul network the WLAN client interfaces of the Thread Border Routers, Wi-Fi
/// nodes and WLAN router are on.
///
/// A sandbox holds at most one [`ThreadTestNetwork`], since network names are unique in a sandbox.
pub const WLAN_NETWORK_NAME: &str = "wlan";

/// What [`ThreadTestNetworkBuilder`] creates for a name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NodeSpec {
    /// A Thread node, built into a [`Node`].
    Thread(ThreadNodeKind),
    /// A Wi-Fi node, built into a [`WifiNode`]: it runs no Thread stack, so it is not a [`Node`].
    Wifi { mdns: bool },
}

/// Describes a [`ThreadTestNetwork`] to build. The Thread nodes' `node_id`s follow the order they
/// were added in.
#[derive(Debug, Default)]
pub struct ThreadTestNetworkBuilder {
    nodes: Vec<(String, NodeSpec)>,
    /// The options of the network's WLAN router, or `None` if it has no router.
    wlan_router: Option<WlanRouterOptions>,
}

impl ThreadTestNetworkBuilder {
    /// Adds a Thread Border Router named `name`.
    pub fn add_border_router_node(self, name: impl Into<String>) -> Self {
        self.add_node(name, ThreadNodeKind::BorderRouter)
    }

    /// Adds a Thread-only node named `name`.
    pub fn add_thread_node(self, name: impl Into<String>) -> Self {
        self.add_node(name, ThreadNodeKind::ThreadOnly)
    }

    /// Adds a Thread end device (Minimal End Device, link mode `"rn"`) named `name`.
    pub fn add_end_device_node(self, name: impl Into<String>) -> Self {
        self.add_node(name, ThreadNodeKind::EndDevice)
    }

    /// Adds a node of `kind` named `name`. Names must be unique.
    pub fn add_node(self, name: impl Into<String>, kind: ThreadNodeKind) -> Self {
        self.add(name, NodeSpec::Thread(kind))
    }

    /// Adds a Wi-Fi node named `name`. Names must be unique.
    pub fn add_wifi_node(self, name: impl Into<String>) -> Self {
        self.add(name, NodeSpec::Wifi { mdns: false })
    }

    /// Adds a Wi-Fi node named `name` that also runs Fuchsia's `mdns` component.
    pub fn add_wifi_node_with_mdns(self, name: impl Into<String>) -> Self {
        self.add(name, NodeSpec::Wifi { mdns: true })
    }

    fn add(mut self, name: impl Into<String>, spec: NodeSpec) -> Self {
        self.nodes.push((name.into(), spec));
        self
    }

    /// Adds a WLAN router with the default [`WlanRouterOptions`]: see
    /// [`ThreadTestNetworkBuilder::add_wlan_router_with`].
    #[track_caller]
    pub fn add_wlan_router(self) -> Self {
        self.add_wlan_router_with(WlanRouterOptions::default())
    }

    /// Makes [`ThreadTestNetworkBuilder::build`] create the WLAN router (see the crate
    /// documentation), configured by `options`, before the nodes, so that it leases each host an
    /// IPv4 address as it joins. The router's realm is named `wlan-router`, which no node may then
    /// be named.
    ///
    /// Panics if a WLAN router was already added: a WLAN has one router.
    #[track_caller]
    pub fn add_wlan_router_with(mut self, options: WlanRouterOptions) -> Self {
        let previous = self.wlan_router.replace(options);
        assert_eq!(previous, None, "the network already has a WLAN router");
        self
    }

    /// Spawns the network's `rf-medium-dispatcher`, creates the network, its WLAN router, its nodes
    /// and its Wi-Fi nodes in `sandbox`, and starts every node's `lowpan-ot-driver`.
    ///
    /// With a WLAN router that has IPv4 enabled, the other hosts on the WLAN have their IPv4
    /// addresses and default routes once this returns. Their IPv6 addresses and routes follow from
    /// the router's advertisements later: see [`wait_for_ipv6_route`].
    ///
    /// Panics if `sandbox` already has a `ThreadTestNetwork`, on duplicate names, or with more than
    /// `test.lowpan.rfsim/MAX_NODES` Thread nodes. Does not wait for the drivers to be ready: see
    /// [`Node::wait_for_lowpan_device`].
    pub async fn build<'a>(self, sandbox: &'a netemul::TestSandbox) -> ThreadTestNetwork<'a> {
        let Self { nodes: specs, wlan_router } = self;
        let medium = MediumRealm::new().expect("spawning rf-medium-dispatcher");
        let wlan =
            sandbox.create_network(WLAN_NETWORK_NAME).await.expect("creating the WLAN network");
        // Created first, so that it leases addresses to the hosts as they join.
        let mut wlan_router = if let Some(options) = wlan_router {
            Some(
                WlanRouter::new(sandbox, &wlan, options)
                    .await
                    .unwrap_or_else(|e| panic!("creating the WLAN router: {e:?}")),
            )
        } else {
            None
        };
        // The router's realm name is taken: see `add_wlan_router_with`.
        let mut names: HashSet<String> =
            wlan_router.as_ref().map(|_| wlan_router::NAME.to_string()).into_iter().collect();
        let mut nodes = Vec::new();
        let mut wifi_nodes = Vec::new();
        for (name, spec) in specs {
            assert!(names.insert(name.clone()), "duplicate name {name:?}");
            let interface = match spec {
                NodeSpec::Thread(kind) => {
                    // Ids start at 1, unique on the medium.
                    let node_id = rfsim::NodeId::try_from(nodes.len() + 1)
                        .expect("node count fits in a NodeId");
                    assert!(
                        node_id <= rfsim::MAX_NODES,
                        "more Thread nodes than the medium holds ({})",
                        rfsim::MAX_NODES
                    );
                    let node = Node::new(sandbox, &wlan, medium.connector(), &name, kind, node_id)
                        .await
                        .unwrap_or_else(|e| panic!("creating node {name:?}: {e:?}"));
                    nodes.push(node);
                    nodes.last().expect("just pushed").wlan_interface()
                }
                NodeSpec::Wifi { mdns } => {
                    let node = if mdns {
                        WifiNode::new_with_mdns(sandbox, &wlan, &name).await
                    } else {
                        WifiNode::new(sandbox, &wlan, &name).await
                    }
                    .unwrap_or_else(|e| panic!("creating Wi-Fi node {name:?}: {e:?}"));
                    wifi_nodes.push(node);
                    Some(wifi_nodes.last().expect("just pushed").wlan_interface())
                }
            };
            if let (Some(dhcp), Some(interface)) =
                (wlan_router.as_mut().and_then(WlanRouter::dhcp_server), interface)
            {
                dhcp.lease(interface)
                    .await
                    .unwrap_or_else(|e| panic!("leasing an IPv4 address to {name:?}: {e:?}"));
            }
        }
        ThreadTestNetwork { nodes, wifi_nodes, wlan_router, wlan, medium, shutdown_called: false }
    }
}

/// A running hermetic Thread network. See the crate documentation.
///
/// Must be ended with [`ThreadTestNetwork::shutdown`]; dropping it otherwise panics.
pub struct ThreadTestNetwork<'a> {
    // Dropped first: shutting down the node realms while the medium they use is still running.
    nodes: Vec<Node<'a>>,
    // Dropped before the WLAN network their interfaces are on.
    wifi_nodes: Vec<WifiNode<'a>>,
    // Dropped before the WLAN network its interface is on.
    wlan_router: Option<WlanRouter<'a>>,
    wlan: netemul::TestNetwork<'a>,
    medium: MediumRealm,
    // Set by `shutdown`, checked on drop.
    shutdown_called: bool,
}

impl<'a> ThreadTestNetwork<'a> {
    /// Starts describing a network.
    pub fn builder() -> ThreadTestNetworkBuilder {
        ThreadTestNetworkBuilder::default()
    }

    /// Available nodes, in the order they were added.
    pub fn nodes(&self) -> &[Node<'a>] {
        &self.nodes
    }

    /// The node named `name`.
    #[track_caller]
    pub fn node(&self, name: &str) -> &Node<'a> {
        self.nodes
            .iter()
            .find(|node| node.name() == name)
            .unwrap_or_else(|| panic!("no node named {name:?}"))
    }

    /// The Wi-Fi node named `name`.
    #[track_caller]
    pub fn wifi_node(&self, name: &str) -> &WifiNode<'a> {
        self.wifi_nodes
            .iter()
            .find(|node| node.name() == name)
            .unwrap_or_else(|| panic!("no Wi-Fi node named {name:?}"))
    }

    /// The netemul network the WLAN client interfaces of the Thread Border Routers, Wi-Fi nodes and
    /// WLAN router are on.
    pub fn wlan_network(&self) -> &netemul::TestNetwork<'a> {
        &self.wlan
    }

    /// Stops every node's `lowpan-ot-driver` and `mdns`, then tears the network down.
    ///
    /// Tests call this at the end; dropping the network without it panics. A plain drop would drop
    /// the Thread Border Routers' `netemul::TestInterface`s before their realms shut down (each
    /// `TestInterface` holds a clone of its `TestRealm`), removing the backbone interface while
    /// `lowpan-ot-driver` and `mdns` are still running. Both log at `ERROR` if the interface
    /// disappears underneath them (`lowpan-ot-driver` treats backbone interface removal as an
    /// unexpected shutdown, and `mdns` fails `sendto` with `EADDRNOTAVAIL`), which fails the test.
    pub async fn shutdown(mut self) {
        for node in &self.nodes {
            node.stop_driver()
                .await
                .unwrap_or_else(|e| panic!("stopping node {:?}: {e:?}", node.name()));
            node.stop_mdns()
                .await
                .unwrap_or_else(|e| panic!("stopping node {:?}: {e:?}", node.name()));
        }
        for wifi_node in &self.wifi_nodes {
            wifi_node
                .stop_mdns()
                .await
                .unwrap_or_else(|e| panic!("stopping Wi-Fi node {:?}: {e:?}", wifi_node.name()));
        }
        self.shutdown_called = true;
    }

    /// Connects to the medium's `test.lowpan.rfsim.Monitor`.
    #[track_caller]
    pub fn monitor(&self) -> rfsim::MonitorProxy {
        self.medium.monitor().expect("connecting to test.lowpan.rfsim.Monitor")
    }

    /// Installs a `test.lowpan.rfsim.TransmissionWatcher` on the medium and returns the stream of
    /// transmissions captured from that point on.
    ///
    /// Panics if the medium drops any transmission because the stream was not polled fast enough.
    pub async fn watch_transmissions(&self) -> impl Stream<Item = rfsim::Transmission> + use<> {
        let monitor = self.monitor();
        let (watcher, server_end) =
            fidl::endpoints::create_proxy::<rfsim::TransmissionWatcherMarker>();
        monitor.get_transmission_watcher(server_end).await.expect("Monitor.GetTransmissionWatcher");
        stream::unfold(watcher, |watcher| async move {
            let (transmissions, dropped) =
                watcher.watch().await.expect("TransmissionWatcher.Watch");
            assert_eq!(dropped, 0, "TransmissionWatcher dropped {dropped} transmissions");
            Some((stream::iter(transmissions), watcher))
        })
        .flatten()
    }

    /// Ids of the nodes attached to the medium right now, in attachment order.
    pub async fn attached_node_ids(&self) -> Vec<rfsim::NodeId> {
        let monitor = self.monitor();
        let (watcher, server_end) =
            fidl::endpoints::create_proxy::<rfsim::NodeEventWatcherMarker>();
        monitor.get_node_event_watcher(server_end).expect("Monitor.GetNodeEventWatcher");
        // The watcher reports the attached nodes as `existing`, then `idle`.
        let mut node_ids = Vec::new();
        loop {
            for event in watcher.watch().await.expect("NodeEventWatcher.Watch") {
                match event {
                    rfsim::NodeEvent::Existing(rfsim::Node { node_id, .. }) => {
                        node_ids.push(node_id)
                    }
                    rfsim::NodeEvent::Idle(_) => return node_ids,
                    event @ (rfsim::NodeEvent::Added(_) | rfsim::NodeEvent::Removed(_)) => {
                        panic!("unexpected event before idle: {event:?}");
                    }
                }
            }
        }
    }
}

impl Drop for ThreadTestNetwork<'_> {
    fn drop(&mut self) {
        assert!(self.shutdown_called, "ThreadTestNetwork dropped without calling shutdown()");
    }
}

impl std::fmt::Debug for ThreadTestNetwork<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { nodes, wifi_nodes, wlan_router, wlan, medium: _, shutdown_called: _ } = self;
        f.debug_struct("ThreadTestNetwork")
            .field("nodes", nodes)
            .field("wifi_nodes", wifi_nodes)
            .field("wlan_router", wlan_router)
            .field("wlan", wlan)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ThreadTestNetwork, ThreadTestNetworkBuilder, WLAN_ROUTER_PREFIX, WlanRouterOptions,
    };
    use crate::realm::ipv4_addresses;
    use crate::wlan_router::{FIRST_LEASED_IPV4_HOST, wlan_ipv4_address};
    use net_types::ip;
    use std::collections::HashSet;
    use test_case::test_case;

    /// [`ThreadTestNetworkBuilder::build`] applies the options given to
    /// [`ThreadTestNetworkBuilder::add_wlan_router_with`]: a Wi-Fi node gets an IPv6 address in
    /// [`WLAN_ROUTER_PREFIX`], and an IPv4 address only if the router has IPv4 enabled.
    #[test_case(WlanRouterOptions::default() ; "default_options")]
    #[test_case(WlanRouterOptions { ipv4_enabled: false } ; "ipv4_disabled")]
    #[fuchsia::test]
    async fn wifi_node_addresses_follow_wlan_router_options(options: WlanRouterOptions) {
        let sandbox = netemul::TestSandbox::new().expect("create sandbox");
        let network = ThreadTestNetwork::builder()
            .add_wifi_node("wifi-1")
            .add_wlan_router_with(options)
            .build(&sandbox)
            .await;
        let wifi_node = network.wifi_node("wifi-1");

        let addr = wifi_node.wait_for_routable_address().await;
        assert!(
            WLAN_ROUTER_PREFIX.contains(&ip::Ipv6Addr::from(addr)),
            "{:?}'s address {addr} is not in {WLAN_ROUTER_PREFIX}",
            wifi_node.name(),
        );
        let expected_ipv4 = if options.ipv4_enabled {
            HashSet::from([wlan_ipv4_address(FIRST_LEASED_IPV4_HOST)])
        } else {
            HashSet::new()
        };
        assert_eq!(ipv4_addresses(wifi_node.wlan_interface()).await, expected_ipv4);

        network.shutdown().await;
    }

    /// A WLAN has one router: adding a second, whatever its options, panics.
    // Not `#[fuchsia::test]`: its panic hook logs the expected panic at ERROR, which fails the test
    // under the package's default maximum log severity.
    #[test]
    #[should_panic(expected = "the network already has a WLAN router")]
    fn adding_second_wlan_router_panics() {
        let _: ThreadTestNetworkBuilder = ThreadTestNetwork::builder()
            .add_wlan_router()
            .add_wlan_router_with(WlanRouterOptions { ipv4_enabled: false });
    }
}
