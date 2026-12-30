// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! One Thread node: a netemul realm running `lowpan-ot-driver` on top of `ot-rcp-fuchsia`, and the
//! handle tests use to control it.

use crate::medium::MediumConnector;
use crate::test_services::{self, TestServices};
use crate::{realm, utilities};
use anyhow::{Context as _, format_err};
use async_utils::hanging_get::client::HangingGetStream;
use fidl::endpoints::{ClientEnd, DiscoverableProtocolMarker};
use fidl_fuchsia_component_decl as fdecl;
use fidl_fuchsia_device as fdevice;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_lowpan as flowpan;
use fidl_fuchsia_lowpan_device as flowpan_device;
use fidl_fuchsia_lowpan_experimental as flowpan_experimental;
use fidl_fuchsia_lowpan_test as flowpan_test;
use fidl_fuchsia_lowpan_thread as flowpan_thread;
use fidl_fuchsia_net as fnet;
use fidl_fuchsia_net_ext::TryIntoExt as _;
use fidl_fuchsia_net_filter as fnet_filter;
use fidl_fuchsia_net_interfaces_admin as fnet_interfaces_admin;
use fidl_fuchsia_net_resources as fnet_resources;
use fidl_fuchsia_net_root as fnet_root;
use fidl_fuchsia_net_routes_admin as fnet_routes_admin;
use fidl_fuchsia_net_routes_ext as fnet_routes_ext;
use fidl_fuchsia_netemul as fnetemul;
use fidl_test_lowpan_rfsim as rfsim;
use fuchsia_async as fasync;
use futures::{Stream, StreamExt as _};
use net_declare::net_subnet_v6;
use net_types::ip::{Ipv6, Subnet};
use std::net::{Ipv4Addr, Ipv6Addr};

/// Name of the LoWPAN interface `lowpan-ot-driver` registers (its default).
pub const LOWPAN_INTERFACE_NAME: &str = "lowpan0";

/// The default route's subnet, which every non-BR Thread node routes to its LoWPAN interface: see
/// [`ThreadNodeKind::ThreadOnly`] and [`ThreadNodeKind::EndDevice`].
const DEFAULT_ROUTE: Subnet<net_types::ip::Ipv6Addr> = net_subnet_v6!("::/0");

/// Child names inside a node realm.
mod child {
    pub(super) const MDNS: &str = "mdns";
    pub(super) const LOWPANSERVICE: &str = "lowpanservice";
    pub(super) const OT_RCP: &str = "ot-rcp";
    pub(super) const LOWPAN_OT_DRIVER: &str = "lowpan-ot-driver";
}

/// Subpackage component URLs, relative to the test package.
mod url {
    pub(super) const MDNS: &str = "mdns#meta/mdns.cm";
    pub(super) const LOWPANSERVICE: &str = "lowpanservice#meta/lowpanservice.cm";
    pub(super) const OT_RCP: &str = "ot-rcp-fuchsia#meta/ot-rcp-fuchsia.cm";
    pub(super) const LOWPAN_OT_DRIVER: &str = "lowpan-ot-driver#meta/lowpan-ot-driver.cm";
}

/// What lowpanservice exposes to the realm, for the driver and for tests.
const LOWPANSERVICE_PROTOCOLS: &[&str] = &[
    "fuchsia.factory.lowpan.FactoryLookup",
    "fuchsia.factory.lowpan.FactoryRegister",
    "fuchsia.lowpan.DeviceWatcher",
    "fuchsia.lowpan.device.CountersConnector",
    "fuchsia.lowpan.device.DeviceConnector",
    "fuchsia.lowpan.device.DeviceExtraConnector",
    "fuchsia.lowpan.device.EnergyScanConnector",
    "fuchsia.lowpan.driver.Register",
    "fuchsia.lowpan.experimental.DeviceConnector",
    "fuchsia.lowpan.experimental.DeviceExtraConnector",
    "fuchsia.lowpan.experimental.DeviceRouteConnector",
    "fuchsia.lowpan.experimental.DeviceRouteExtraConnector",
    "fuchsia.lowpan.experimental.LegacyJoiningConnector",
    "fuchsia.lowpan.experimental.TelemetryProviderConnector",
    "fuchsia.lowpan.test.DeviceTestConnector",
    "fuchsia.lowpan.thread.CapabilitiesConnector",
    "fuchsia.lowpan.thread.DatasetConnector",
    "fuchsia.lowpan.thread.EpskcConnector",
    "fuchsia.lowpan.thread.FeatureConnector",
    "fuchsia.lowpan.thread.MeshcopConnector",
];

/// The capabilities `lowpan-ot-driver`'s manifest uses that the realm provides, by provider.
///
/// The rest are left unrouted, so connecting to them fails on first use. `lowpan-ot-driver` only
/// logs a warning for each of them:
///  * fuchsia.buildinfo.Provider, fuchsia.hwinfo.Product: default vendor/version are used.
///  * fuchsia.location.namedplace.RegulatoryRegionWatcher: the region is not updated.
///  * fuchsia.feedback.CrashReporter: only used when the DHCPv6-PD stream ends.
///  * fuchsia.net.name.DnsServerWatcher, fuchsia.net.name.Lookup: no upstream DNS.
///  * config-data: `lowpan-ot-driver` uses its default config.
///
/// If a missing capability ever makes the driver fail, serve a fake from `test-services` instead.
const DRIVER_PROTOCOLS_FROM_NETSTACK: &[&str] = &[
    "fuchsia.net.interfaces.State",
    "fuchsia.net.interfaces.admin.Installer",
    "fuchsia.net.multicast.admin.Ipv6RoutingTableController",
    "fuchsia.net.routes.admin.RouteTableV4",
    "fuchsia.net.routes.admin.RouteTableV6",
    "fuchsia.posix.socket.Provider",
    "fuchsia.posix.socket.raw.Provider",
];
const DRIVER_PROTOCOLS_FROM_LOWPANSERVICE: &[&str] = &[
    "fuchsia.factory.lowpan.FactoryRegister",
    "fuchsia.lowpan.driver.Register",
    "fuchsia.lowpan.experimental.DeviceRouteConnector",
    "fuchsia.lowpan.experimental.DeviceRouteExtraConnector",
];
const DRIVER_PROTOCOLS_FROM_MDNS: &[&str] = &[
    "fuchsia.net.mdns.HostNameResolver",
    "fuchsia.net.mdns.HostNameSubscriber",
    "fuchsia.net.mdns.ProxyHostPublisher",
    "fuchsia.net.mdns.Publisher",
    "fuchsia.net.mdns.Resolver",
    "fuchsia.net.mdns.ServiceInstancePublisher",
    "fuchsia.net.mdns.ServiceSubscriber2",
];
const DRIVER_PROTOCOLS_FROM_TEST_SERVICES: &[&str] =
    &["fuchsia.net.dhcpv6.PrefixProvider", "fuchsia.net.masquerade.Factory"];

/// The service `ot-rcp-fuchsia` exposes and `lowpan-ot-driver` uses.
const SPINEL_SERVICE: &str = "fuchsia.lowpan.spinel.Service";

/// `ot-rcp-fuchsia`'s node id config capability.
const OT_RCP_NODE_ID_CONFIG: &str = "fuchsia.openthread.rcp.NodeId";

/// `lowpan-ot-driver`'s channel monitor config capability.
const LOWPAN_OT_DRIVER_CHANNEL_MONITOR_CONFIG: &str = "fuchsia.lowpan.driver.ChannelMonitor";

/// `lowpan-ot-driver`'s MLE link mode config capability.
const LOWPAN_OT_DRIVER_LINK_MODE_CONFIG: &str = "fuchsia.lowpan.driver.LinkMode";

/// The link mode of a router-capable Full Thread Device, in `ot-ctl mode` notation.
const ROUTER_LINK_MODE: &str = "rdn";

/// The link mode of a non-router Minimal End Device, in `ot-ctl mode` notation.
const END_DEVICE_LINK_MODE: &str = "rn";

/// The kind of a Thread node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadNodeKind {
    /// Thread Border Router: its netstack has a WLAN client interface on the network's LAN, which
    /// `lowpan-ot-driver` picks as the backbone interface.
    BorderRouter,
    /// Thread-only node (router-capable Full Thread Device): no interface besides the LoWPAN one,
    /// so no backbone. The fixture gives it a default route through its LoWPAN interface, so that
    /// its netstack hands OpenThread the packets to off-mesh hosts.
    ThreadOnly,
    /// Thread end device (Minimal End Device, link mode `"rn"`): no WLAN interface, stays a child
    /// of its parent router/BR and never upgrades to router or forms its own partition. Like
    /// [`ThreadNodeKind::ThreadOnly`], the fixture gives it a default route through its LoWPAN
    /// interface.
    EndDevice,
}

fn protocol_dep(child: &str, protocol: &str) -> fnetemul::Capability {
    fnetemul::Capability::ChildDep(fnetemul::ChildDep {
        name: Some(child.to_string()),
        capability: Some(fnetemul::ExposedCapability::Protocol(protocol.to_string())),
        ..Default::default()
    })
}

fn protocol_deps<'a>(
    child: &'a str,
    protocols: &'a [&'a str],
) -> impl Iterator<Item = fnetemul::Capability> + 'a {
    protocols.iter().map(move |protocol| protocol_dep(child, protocol))
}

/// The children of a node realm.
fn realm_children(
    node_id: rfsim::NodeId,
    kind: ThreadNodeKind,
    test_services_dir: ClientEnd<fio::DirectoryMarker>,
) -> Vec<fnetemul::ChildDef> {
    let link_mode = match kind {
        ThreadNodeKind::BorderRouter | ThreadNodeKind::ThreadOnly => ROUTER_LINK_MODE,
        ThreadNodeKind::EndDevice => END_DEVICE_LINK_MODE,
    };
    vec![
        fnetemul::ChildDef {
            source: Some(fnetemul::ChildSource::Mock(test_services_dir)),
            name: Some(test_services::COMPONENT_NAME.to_string()),
            exposes: Some(realm::to_strings(test_services::PROTOCOLS)),
            ..Default::default()
        },
        realm::netstack_child(),
        fnetemul::ChildDef {
            source: Some(fnetemul::ChildSource::Component(url::MDNS.to_string())),
            name: Some(child::MDNS.to_string()),
            uses: Some(fnetemul::ChildUses::Capabilities(
                [
                    realm::log_sink(),
                    protocol_dep(realm::NETSTACK_CHILD, "fuchsia.net.interfaces.State"),
                    protocol_dep(realm::NETSTACK_CHILD, "fuchsia.posix.socket.Provider"),
                    protocol_dep(
                        test_services::COMPONENT_NAME,
                        fdevice::NameProviderMarker::PROTOCOL_NAME,
                    ),
                ]
                .into(),
            )),
            ..Default::default()
        },
        fnetemul::ChildDef {
            source: Some(fnetemul::ChildSource::Component(url::LOWPANSERVICE.to_string())),
            name: Some(child::LOWPANSERVICE.to_string()),
            exposes: Some(realm::to_strings(LOWPANSERVICE_PROTOCOLS)),
            uses: Some(fnetemul::ChildUses::Capabilities(vec![realm::log_sink()])),
            ..Default::default()
        },
        fnetemul::ChildDef {
            source: Some(fnetemul::ChildSource::Component(url::OT_RCP.to_string())),
            name: Some(child::OT_RCP.to_string()),
            uses: Some(fnetemul::ChildUses::Capabilities(vec![
                realm::log_sink(),
                protocol_dep(test_services::COMPONENT_NAME, rfsim::MediumMarker::PROTOCOL_NAME),
            ])),
            config_values: Some(vec![fnetemul::ChildConfigValue {
                capability: OT_RCP_NODE_ID_CONFIG.to_string(),
                value: fdecl::ConfigValue::Single(fdecl::ConfigSingleValue::Uint32(node_id)),
            }]),
            ..Default::default()
        },
        fnetemul::ChildDef {
            source: Some(fnetemul::ChildSource::Component(url::LOWPAN_OT_DRIVER.to_string())),
            name: Some(child::LOWPAN_OT_DRIVER.to_string()),
            uses: Some(fnetemul::ChildUses::Capabilities(
                [
                    realm::log_sink(),
                    realm::data_storage(),
                    // The sandbox's network-tun, shared by every node.
                    fnetemul::Capability::NetemulNetworkTun(fnetemul::Empty),
                ]
                .into_iter()
                .chain(std::iter::once(fnetemul::Capability::ChildDep(fnetemul::ChildDep {
                    name: Some(child::OT_RCP.to_string()),
                    capability: Some(fnetemul::ExposedCapability::Service(
                        SPINEL_SERVICE.to_string(),
                    )),
                    ..Default::default()
                })))
                .chain(protocol_deps(realm::NETSTACK_CHILD, DRIVER_PROTOCOLS_FROM_NETSTACK))
                .chain(protocol_deps(child::LOWPANSERVICE, DRIVER_PROTOCOLS_FROM_LOWPANSERVICE))
                .chain(protocol_deps(child::MDNS, DRIVER_PROTOCOLS_FROM_MDNS))
                .chain(protocol_deps(
                    test_services::COMPONENT_NAME,
                    DRIVER_PROTOCOLS_FROM_TEST_SERVICES,
                ))
                .collect(),
            )),
            // Started by the fixture once the node's interfaces are in place, see `Node::new`.
            eager: Some(false),
            config_values: Some(vec![
                // Disable OpenThread's periodic channel monitor: its energy scans tune the
                // simulated radio off-channel across every channel, creating a window where
                // unicast frames are dropped.
                fnetemul::ChildConfigValue {
                    capability: LOWPAN_OT_DRIVER_CHANNEL_MONITOR_CONFIG.to_string(),
                    value: fdecl::ConfigValue::Single(fdecl::ConfigSingleValue::Bool(false)),
                },
                // netemul routes only the config capabilities listed here, and the driver fails
                // to start if its link mode isn't routed, so every node gets one.
                fnetemul::ChildConfigValue {
                    capability: LOWPAN_OT_DRIVER_LINK_MODE_CONFIG.to_string(),
                    value: fdecl::ConfigValue::Single(fdecl::ConfigSingleValue::String(
                        link_mode.to_string(),
                    )),
                },
            ]),
            ..Default::default()
        },
    ]
}

/// One Thread node of a [`crate::ThreadTestNetwork`].
pub struct Node<'a> {
    name: String,
    kind: ThreadNodeKind,
    node_id: rfsim::NodeId,
    // Dropped first: the interface holds a clone of `realm`.
    wlan_interface: Option<netemul::TestInterface<'a>>,
    // Held to keep a non-BR node's default route installed: see `ThreadNodeKind::ThreadOnly` and
    // `ThreadNodeKind::EndDevice`.
    _off_mesh_route: Option<fnet_routes_admin::RouteSetV6Proxy>,
    realm: netemul::TestRealm<'a>,
    // Dropped after `realm`, so the realm's mock child is served until the realm is shut down.
    test_services: TestServices,
}

impl<'a> Node<'a> {
    /// Creates the node's realm and starts `lowpan-ot-driver` in it.
    pub(crate) async fn new(
        sandbox: &'a netemul::TestSandbox,
        wlan: &netemul::TestNetwork<'a>,
        medium: MediumConnector,
        name: &str,
        kind: ThreadNodeKind,
        node_id: rfsim::NodeId,
    ) -> Result<Node<'a>, anyhow::Error> {
        // The fake masquerade service configures the node's netstack, which only exists once the
        // realm does.
        let (filter_control, filter_control_server) =
            fidl::endpoints::create_proxy::<fnet_filter::ControlMarker>();
        let (test_services, test_services_dir) =
            TestServices::serve(name.to_string(), medium, filter_control)
                .context("serving test-services")?;
        let realm = sandbox
            .create_realm(name.to_string(), realm_children(node_id, kind, test_services_dir))
            .context("creating realm")?;
        realm
            .connect_to_protocol_with_server_end(filter_control_server)
            .context("connecting to fuchsia.net.filter.Control")?;

        // `lowpan-ot-driver` picks the backbone interface when it starts, and restarts itself if a
        // WLAN client interface shows up later. Installing the interface first keeps startup
        // deterministic.
        let wlan_interface = match kind {
            ThreadNodeKind::BorderRouter => {
                let interface = realm::join_wlan(&realm, wlan, name).await?;
                // A Thread Border Router routes between the WLAN and the Thread network. The
                // netstack forwards what arrives on an interface with forwarding enabled:
                // `lowpan-ot-driver` enables it on the LoWPAN interface, and netcfg on interfaces
                // of the device classes in its `forwarded_device_classes` config, which on a
                // Thread Border Router product lists WLAN client for both IPv4 and IPv6. Only
                // unicast forwarding is enabled here. IPv4 forwarding carries the replies to NAT64
                // traffic from the WLAN to the LoWPAN interface.
                interface
                    .set_ipv6_forwarding_enabled(true)
                    .await
                    .context("enabling IPv6 forwarding on the WLAN interface")?;
                interface
                    .set_ipv4_forwarding_enabled(true)
                    .await
                    .context("enabling IPv4 forwarding on the WLAN interface")?;
                Some(interface)
            }
            ThreadNodeKind::ThreadOnly | ThreadNodeKind::EndDevice => None,
        };

        realm
            .start_child_component(child::LOWPAN_OT_DRIVER)
            .await
            .context("starting lowpan-ot-driver")?;

        let off_mesh_route = match kind {
            ThreadNodeKind::BorderRouter => None,
            ThreadNodeKind::ThreadOnly | ThreadNodeKind::EndDevice => Some(
                route_off_mesh_through_thread(&realm)
                    .await
                    .context("routing off-mesh traffic through the Thread network")?,
            ),
        };

        Ok(Node {
            name: name.to_string(),
            kind,
            node_id,
            wlan_interface,
            _off_mesh_route: off_mesh_route,
            realm,
            test_services,
        })
    }

    /// The node's name, also the name of its realm.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the node is a Thread Border Router, Thread-only router, or Thread end device.
    pub fn kind(&self) -> ThreadNodeKind {
        self.kind
    }

    /// The node's id on the medium, also its RCP's EUI-64 seed.
    pub fn node_id(&self) -> rfsim::NodeId {
        self.node_id
    }

    /// The node's realm.
    pub fn realm(&self) -> &netemul::TestRealm<'a> {
        &self.realm
    }

    /// The WLAN client interface of a Thread Border Router, `None` for non-BR Thread nodes.
    pub fn wlan_interface(&self) -> Option<&netemul::TestInterface<'a>> {
        self.wlan_interface.as_ref()
    }

    /// The capabilities the test serves into the node's realm, to observe what the node asked of
    /// them.
    pub fn test_services(&self) -> &TestServices {
        &self.test_services
    }

    /// Connects to a protocol lowpanservice exposes.
    #[track_caller]
    pub fn connect_to_lowpanservice<P: DiscoverableProtocolMarker>(&self) -> P::Proxy {
        self.realm.connect_to_protocol_from_child::<P>(child::LOWPANSERVICE).unwrap_or_else(|e| {
            panic!("connecting to {} on node {:?}: {e:?}", P::PROTOCOL_NAME, self.name)
        })
    }

    /// Waits until `lowpan-ot-driver` has registered the node's LoWPAN interface.
    ///
    /// Only waits for the registration: if `lowpan-ot-driver` restarts afterwards, the interface
    /// goes away and comes back, and connections made in between fail.
    pub async fn wait_for_lowpan_device(&self) {
        let watcher = self.connect_to_lowpanservice::<flowpan::DeviceWatcherMarker>();
        loop {
            let (added, _removed) = watcher
                .watch_devices()
                .await
                .unwrap_or_else(|e| panic!("DeviceWatcher.WatchDevices on {:?}: {e:?}", self.name));
            if added.iter().any(|name| name == LOWPAN_INTERFACE_NAME) {
                return;
            }
        }
    }

    /// Stops the node's `lowpan-ot-driver`.
    pub(crate) async fn stop_driver(&self) -> Result<(), anyhow::Error> {
        self.realm
            .stop_child_component(child::LOWPAN_OT_DRIVER)
            .await
            .context("stopping lowpan-ot-driver")
    }

    /// Stops the node's `mdns`.
    pub(crate) async fn stop_mdns(&self) -> Result<(), anyhow::Error> {
        self.realm.stop_child_component(child::MDNS).await.context("stopping mdns")
    }

    /// Connects to `fuchsia.lowpan.test.DeviceTest` on the node's LoWPAN interface.
    #[track_caller]
    pub fn connect_device_test(&self) -> flowpan_test::DeviceTestProxy {
        let connector = self.connect_to_lowpanservice::<flowpan_test::DeviceTestConnectorMarker>();
        let (proxy, server) = fidl::endpoints::create_proxy::<flowpan_test::DeviceTestMarker>();
        connector
            .connect(LOWPAN_INTERFACE_NAME, server)
            .unwrap_or_else(|e| panic!("DeviceTestConnector.Connect on {:?}: {e:?}", self.name));
        proxy
    }

    /// Connects to `fuchsia.lowpan.experimental.TelemetryProvider` on the node's LoWPAN interface.
    #[track_caller]
    pub fn connect_telemetry_provider(&self) -> flowpan_experimental::TelemetryProviderProxy {
        let connector = self
            .connect_to_lowpanservice::<flowpan_experimental::TelemetryProviderConnectorMarker>();
        let (proxy, server) =
            fidl::endpoints::create_proxy::<flowpan_experimental::TelemetryProviderMarker>();
        connector.connect(LOWPAN_INTERFACE_NAME, server).unwrap_or_else(|e| {
            panic!("TelemetryProviderConnector.Connect on {:?}: {e:?}", self.name)
        });
        proxy
    }

    /// Snapshot of the Thread Border Router's favored OMR, on-link, and NAT64 prefixes.
    ///
    /// A field is `None` when the driver doesn't report it, such as before border routing runs (see
    /// `fuchsia.lowpan.experimental/BorderRoutingFavoredPrefixes`). Panics if `lowpan-ot-driver`
    /// reports a non-canonical or zero-length subnet.
    ///
    /// Panics if the node is not a [`ThreadNodeKind::BorderRouter`]: a Thread-only node has no
    /// backbone interface, so border routing never runs on it and a caller waiting for a favored
    /// prefix would hang.
    pub async fn favored_prefixes(&self) -> FavoredPrefixes {
        let name = &self.name;
        assert_eq!(
            self.kind,
            ThreadNodeKind::BorderRouter,
            "favored prefixes requested from {name:?}, which is not a Thread Border Router"
        );
        let connector = self
            .connect_to_lowpanservice::<flowpan_experimental::DeviceRouteExtraConnectorMarker>();
        let (route_extra, server) =
            fidl::endpoints::create_proxy::<flowpan_experimental::DeviceRouteExtraMarker>();
        connector
            .connect(LOWPAN_INTERFACE_NAME, server)
            .unwrap_or_else(|e| panic!("DeviceRouteExtraConnector.Connect on {name:?}: {e:?}"));
        let flowpan_experimental::BorderRoutingFavoredPrefixes { omr, on_link, nat64, .. } =
            route_extra.get_border_routing_favored_prefixes().await.unwrap_or_else(|e| {
                panic!("DeviceRouteExtra.GetBorderRoutingFavoredPrefixes on {name:?}: {e:?}")
            });
        let parse_non_zero = |label: &str, subnet: fnet::Ipv6AddressWithPrefix| {
            let parsed: Subnet<net_types::ip::Ipv6Addr> =
                subnet.try_into_ext().unwrap_or_else(|e| {
                    panic!("invalid favored {label} prefix {subnet:?} on {name:?}: {e:?}")
                });
            assert_ne!(
                parsed.prefix(),
                0,
                "favored {label} prefix on {name:?} has zero prefix length: {parsed}"
            );
            parsed
        };
        let parse_favored = |label: &str, favored: flowpan_experimental::FavoredPrefix| {
            let flowpan_experimental::FavoredPrefix { subnet, preference } = favored;
            FavoredPrefix { subnet: parse_non_zero(label, subnet), preference }
        };
        FavoredPrefixes {
            omr: omr.map(|favored| parse_favored("OMR", favored)),
            on_link: on_link.map(|subnet| parse_non_zero("on-link", subnet)),
            nat64: nat64.map(|favored| parse_favored("NAT64", favored)),
        }
    }
    /// Connects to `fuchsia.lowpan.device.Device` on the node's LoWPAN interface.
    #[track_caller]
    pub fn connect_lowpan_device(&self) -> flowpan_device::DeviceProxy {
        let connector = self.connect_to_lowpanservice::<flowpan_device::DeviceConnectorMarker>();
        let (proxy, server) = fidl::endpoints::create_proxy::<flowpan_device::DeviceMarker>();
        connector
            .connect(LOWPAN_INTERFACE_NAME, server)
            .unwrap_or_else(|e| panic!("DeviceConnector.Connect on {:?}: {e:?}", self.name));
        proxy
    }

    /// Connects to `fuchsia.lowpan.thread.Dataset` on the node's LoWPAN interface.
    #[track_caller]
    fn connect_dataset(&self) -> flowpan_thread::DatasetProxy {
        let connector = self.connect_to_lowpanservice::<flowpan_thread::DatasetConnectorMarker>();
        let (proxy, server) = fidl::endpoints::create_proxy::<flowpan_thread::DatasetMarker>();
        connector
            .connect(LOWPAN_INTERFACE_NAME, server)
            .unwrap_or_else(|e| panic!("DatasetConnector.Connect on {:?}: {e:?}", self.name));
        proxy
    }

    /// Provisions the node for a new Thread network described by `params` and makes it active.
    /// The node becomes leader of that network once it finds no other node of it.
    pub async fn form_network(&self, params: &flowpan_device::ProvisioningParams) {
        let device = self.connect_lowpan_device();
        device
            .provision_network(params)
            .await
            .unwrap_or_else(|e| panic!("Device.ProvisionNetwork on {:?}: {e:?}", self.name));
        device
            .set_active(true)
            .await
            .unwrap_or_else(|e| panic!("Device.SetActive on {:?}: {e:?}", self.name));
    }

    /// Waits until the node's role on its Thread network is `role`.
    pub async fn wait_for_role(&self, role: flowpan_device::Role) {
        let mut roles = self.role_changes();
        while roles.next().await.expect("role streams are endless") != role {}
    }

    /// The roles the node takes on its Thread network: its current role, then each new one.
    pub fn role_changes(&self) -> impl Stream<Item = flowpan_device::Role> + Unpin + use<> {
        let name = self.name.clone();
        HangingGetStream::new_with_fn_ptr(
            self.connect_lowpan_device(),
            flowpan_device::DeviceProxy::watch_device_state,
        )
        .filter_map(move |state| {
            let flowpan_device::DeviceState { role, .. } =
                state.unwrap_or_else(|e| panic!("Device.WatchDeviceState on {name:?}: {e:?}"));
            // After the first state, each one holds only what changed: no role if it did not.
            futures::future::ready(role)
        })
    }

    /// The node's active Thread operational dataset.
    pub async fn active_dataset(&self) -> OperationalDataset {
        let tlvs = self
            .connect_dataset()
            .get_active_tlvs()
            .await
            .unwrap_or_else(|e| panic!("Dataset.GetActiveTlvs on {:?}: {e:?}", self.name))
            .filter(|tlvs| !tlvs.is_empty())
            .unwrap_or_else(|| panic!("{:?} has no active dataset", self.name));
        OperationalDataset(tlvs)
    }

    /// Joins the Thread network `dataset` describes, e.g. another node's `active_dataset()`, and
    /// makes the node active. The node then attaches to that network if a node of it is in range.
    pub async fn join_network(&self, dataset: &OperationalDataset) {
        let OperationalDataset(tlvs) = dataset;
        self.connect_dataset()
            .set_active_tlvs(tlvs)
            .await
            .unwrap_or_else(|e| panic!("Dataset.SetActiveTlvs on {:?}: {e:?}", self.name));
        self.connect_lowpan_device()
            .set_active(true)
            .await
            .unwrap_or_else(|e| panic!("Device.SetActive on {:?}: {e:?}", self.name));
    }

    /// Waits until the node's netstack has an off-mesh routable (OMR) address on its LoWPAN
    /// interface, and returns it.
    ///
    /// An OMR address is formed from an OMR prefix a Thread Border Router publishes in the network
    /// data. It is told apart from the node's other unicast addresses on the interface by being
    /// neither link-local nor in the network's mesh-local prefix.
    pub async fn wait_for_off_mesh_routable_address(&self) -> Ipv6Addr {
        let mesh_local_prefix = self.mesh_local_prefix().await;
        let is_omr = |addr: &Ipv6Addr| {
            !addr.is_multicast()
                && !addr.is_unicast_link_local()
                && !mesh_local_prefix.contains(&net_types::ip::Ipv6Addr::from(*addr))
        };
        realm::wait_for_ipv6_address(&self.realm, LOWPAN_INTERFACE_NAME, is_omr).await
    }

    /// Waits until the node has a network identity with a mesh-local prefix, e.g. once it has
    /// formed or joined a network, and returns that prefix.
    async fn mesh_local_prefix(&self) -> Subnet<net_types::ip::Ipv6Addr> {
        let name = &self.name;
        let connector =
            self.connect_to_lowpanservice::<flowpan_device::DeviceExtraConnectorMarker>();
        let (device_extra, server) =
            fidl::endpoints::create_proxy::<flowpan_device::DeviceExtraMarker>();
        connector
            .connect(LOWPAN_INTERFACE_NAME, server)
            .unwrap_or_else(|e| panic!("DeviceExtraConnector.Connect on {name:?}: {e:?}"));
        // The first call returns the current identity, and each next one the whole identity once
        // it changes.
        let prefix = loop {
            let flowpan_device::Identity { mesh_local_prefix, .. } = device_extra
                .watch_identity()
                .await
                .unwrap_or_else(|e| panic!("DeviceExtra.WatchIdentity on {name:?}: {e:?}"));
            if let Some(prefix) = mesh_local_prefix {
                break prefix;
            }
        };
        prefix.try_into_ext().unwrap_or_else(|e| panic!("mesh-local prefix on {name:?}: {e:?}"))
    }

    /// Enables or disables NAT64 on the node. A Thread Border Router with NAT64 enabled publishes
    /// a NAT64 prefix in the network data, and translates the packets to it from the Thread network
    /// into IPv4 packets to its infrastructure network.
    pub async fn set_nat64_enabled(&self, enabled: bool) {
        let connector = self.connect_to_lowpanservice::<flowpan_thread::FeatureConnectorMarker>();
        let (feature, server) = fidl::endpoints::create_proxy::<flowpan_thread::FeatureMarker>();
        connector
            .connect(LOWPAN_INTERFACE_NAME, server)
            .unwrap_or_else(|e| panic!("FeatureConnector.Connect on {:?}: {e:?}", self.name));
        feature
            .update_feature_config(&flowpan_thread::FeatureConfig {
                nat64_enabled: Some(enabled),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| panic!("Feature.UpdateFeatureConfig on {:?}: {e:?}", self.name));
    }

    /// Polls the network data the node has until `matches` maps it to a value, and returns that.
    ///
    /// `TelemetryProvider.GetTelemetry` has no hanging-get or watcher protocol for Thread network
    /// data, hence the polling.
    pub async fn wait_for_network_data<T>(
        &self,
        mut matches: impl FnMut(flowpan_experimental::NetworkData) -> Option<T>,
    ) -> T {
        let provider = self.connect_telemetry_provider();
        loop {
            let flowpan_experimental::Telemetry { network_data, .. } =
                provider.get_telemetry().await.unwrap_or_else(|e| {
                    panic!("TelemetryProvider.GetTelemetry on {:?}: {e:?}", self.name)
                });
            let network_data = network_data
                .unwrap_or_else(|| panic!("Telemetry.network_data missing on {:?}", self.name));
            if let Some(value) = matches(network_data) {
                return value;
            }
            fasync::Timer::new(fasync::MonotonicInstant::after(utilities::POLL_INTERVAL)).await;
        }
    }

    /// Waits until the network data the node has holds a NAT64 prefix, and returns it.
    pub async fn wait_for_nat64_prefix(&self) -> Nat64Prefix {
        let prefix = self
            .wait_for_network_data(|network_data| {
                let flowpan_experimental::NetworkData { external_routes, .. } = network_data;
                let external_routes = external_routes.unwrap_or_else(|| {
                    panic!("NetworkData.external_routes missing on {:?}", self.name)
                });
                external_routes.into_iter().find_map(|route| {
                    let flowpan_experimental::ExternalRouteConfig { prefix, nat64, .. } = route;
                    let nat64 = nat64.unwrap_or_else(|| {
                        panic!("ExternalRouteConfig.nat64 missing on {:?}", self.name)
                    });
                    let prefix = prefix.unwrap_or_else(|| {
                        panic!("ExternalRouteConfig.prefix missing on {:?}", self.name)
                    });
                    nat64.then_some(prefix)
                })
            })
            .await;
        Nat64Prefix::parse(&prefix)
            .unwrap_or_else(|e| panic!("parsing NAT64 prefix {prefix:?} on {:?}: {e:?}", self.name))
    }
}

/// A Thread Border Router's favored prefix and its route preference, as [`Node::favored_prefixes`]
/// returns it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FavoredPrefix {
    /// The favored IPv6 prefix.
    pub subnet: Subnet<net_types::ip::Ipv6Addr>,
    /// Route preference advertised for the prefix.
    pub preference: flowpan_experimental::RoutePreference,
}

/// Snapshot of a Thread Border Router's favored prefixes returned by [`Node::favored_prefixes`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FavoredPrefixes {
    /// Favored off-mesh routable (OMR) prefix, if border routing has picked one.
    pub omr: Option<FavoredPrefix>,
    /// Favored infrastructure link on-link prefix, if border routing has picked one.
    pub on_link: Option<Subnet<net_types::ip::Ipv6Addr>>,
    /// Favored NAT64 prefix, if border routing has picked one.
    pub nat64: Option<FavoredPrefix>,
}

/// A NAT64 prefix of length 96, the length OpenThread publishes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Nat64Prefix(Subnet<net_types::ip::Ipv6Addr>);

impl Nat64Prefix {
    /// The underlying `/96` subnet.
    pub fn subnet(&self) -> Subnet<net_types::ip::Ipv6Addr> {
        let Self(subnet) = *self;
        subnet
    }

    /// The IPv4-embedded IPv6 address of `addr` in this prefix: the prefix followed by `addr`
    /// (RFC 6052, section 2.2).
    pub fn embed(&self, addr: Ipv4Addr) -> Ipv6Addr {
        let Self(subnet) = self;
        // The host bits of a `Subnet` are zero, and those of a /96 are exactly the 32 bits of
        // `addr`.
        Ipv6Addr::from_bits(Ipv6Addr::from(subnet.network()).to_bits() | u128::from(addr.to_bits()))
    }

    /// Parses a prefix in the form `lowpan-ot-driver` reports it in, e.g. `fd00:0:0:2::/96`.
    fn parse(s: &str) -> Result<Self, anyhow::Error> {
        // `embed` relies on it: only in a /96 is the IPv4 address the last 32 bits.
        const PREFIX_LEN: u8 = 96;
        let subnet = parse_ipv6_prefix(s)?;
        let len = subnet.prefix();
        if len != PREFIX_LEN {
            return Err(format_err!("prefix length is {len}, not {PREFIX_LEN}"));
        }
        Ok(Self(subnet))
    }
}

/// Parses an IPv6 prefix in the form `lowpan-ot-driver` reports Thread network data prefixes in,
/// e.g. `fd00:0:0:1::/64`. Fails if the host bits beyond the prefix length aren't zero.
pub fn parse_ipv6_prefix(s: &str) -> Result<Subnet<net_types::ip::Ipv6Addr>, anyhow::Error> {
    let (addr, len) = s.split_once('/').ok_or_else(|| format_err!("no prefix length"))?;
    let addr: Ipv6Addr = addr.parse().context("parsing the address")?;
    let len: u8 = len.parse().context("parsing the prefix length")?;
    Subnet::new(net_types::ip::Ipv6Addr::from(addr), len)
        .map_err(|e| format_err!("invalid prefix: {e:?}"))
}

impl std::fmt::Display for Nat64Prefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(subnet) = self;
        write!(f, "{subnet}")
    }
}

/// A Thread operational dataset, in the TLV form `lowpan-ot-driver` exchanges it in. Tests only
/// pass it from one node to another, or compare it, so its content stays opaque.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationalDataset(Vec<u8>);

/// Adds a default route through the LoWPAN interface to the netstack of `realm`, once
/// `lowpan-ot-driver` has installed the interface. Returns the route set holding the route: the
/// route stays installed while it is held.
///
/// Stands in for the off-mesh routes a Thread Border Router publishes in the network data, which
/// `lowpan-ot-driver` does not install in the netstack. A default route covers them whether the
/// Thread Border Router's prefixes are unique local or global, e.g. an OMR prefix from DHCPv6-PD.
// TODO(https://fxbug.dev/581061782): remove once lowpan-ot-driver installs network-data routes
// on Thread-only nodes.
async fn route_off_mesh_through_thread(
    realm: &netemul::TestRealm<'_>,
) -> Result<fnet_routes_admin::RouteSetV6Proxy, anyhow::Error> {
    let interface_id = realm::wait_for_interface_id(realm, LOWPAN_INTERFACE_NAME)
        .await
        .context("waiting for the LoWPAN interface")?;
    let (control, server_end) =
        fidl::endpoints::create_proxy::<fnet_interfaces_admin::ControlMarker>();
    realm
        .connect_to_protocol::<fnet_root::InterfacesMarker>()?
        .get_admin(interface_id, server_end)
        .context("Interfaces.GetAdmin")?;
    let fnet_resources::GrantForInterfaceAuthorization { interface_id, token } = control
        .get_authorization_for_interface()
        .await
        .context("Control.GetAuthorizationForInterface")?;

    let route_set = fnet_routes_ext::admin::new_route_set::<Ipv6>(
        &realm.connect_to_protocol::<fnet_routes_admin::RouteTableV6Marker>()?,
    )
    .context("RouteTableV6.NewRouteSet")?;
    fnet_routes_ext::admin::authenticate_for_interface::<Ipv6>(
        &route_set,
        fnet_resources::ProofOfInterfaceAuthorization { interface_id, token },
    )
    .await
    .context("RouteSetV6.AuthenticateForInterface")?
    .map_err(|e| format_err!("RouteSetV6.AuthenticateForInterface: {e:?}"))?;
    let route = fnet_routes_ext::Route::<Ipv6>::new_forward_with_inherited_metric(
        DEFAULT_ROUTE,
        interface_id,
        None,
    );
    let newly_added = fnet_routes_ext::admin::add_route::<Ipv6>(&route_set, &route.try_into()?)
        .await
        .context("RouteSetV6.AddRoute")?
        .map_err(|e| format_err!("RouteSetV6.AddRoute: {e:?}"))?;
    // The route set is new, so the route cannot already be in it.
    assert!(newly_added, "route of {DEFAULT_ROUTE} already in a new route set");
    Ok(route_set)
}

impl std::fmt::Debug for Node<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            name,
            kind,
            node_id,
            wlan_interface: _,
            _off_mesh_route: _,
            realm: _,
            test_services: _,
        } = self;
        f.debug_struct("Node")
            .field("name", name)
            .field("kind", kind)
            .field("node_id", node_id)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{Nat64Prefix, parse_ipv6_prefix};
    use net_declare::net_subnet_v6;
    use net_types::ip::{Ipv6Addr, Subnet};
    use test_case::test_case;

    /// Prefixes of any length, in the form `lowpan-ot-driver` reports them, parse to their subnet.
    #[test_case("fd00:0:0:1::/64", net_subnet_v6!("fd00:0:0:1::/64") ; "slash_64")]
    #[test_case("::/0", net_subnet_v6!("::/0") ; "default_route")]
    #[test_case("2001:db8::1/128", net_subnet_v6!("2001:db8::1/128") ; "host_prefix")]
    #[fuchsia::test]
    fn parse_ipv6_prefix_accepts_valid_prefixes(input: &str, expected: Subnet<Ipv6Addr>) {
        assert_eq!(parse_ipv6_prefix(input).expect("valid prefix"), expected);
    }

    /// Each malformed prefix fails for its own reason.
    #[test_case("fd00:0:0:1::", "no prefix length" ; "missing_slash")]
    #[test_case("not-an-addr/64", "parsing the address" ; "invalid_address")]
    #[test_case("fd00:0:0:1::/not-a-len", "parsing the prefix length" ; "non_numeric_length")]
    #[test_case("fd00:0:0:1::/129", "PrefixTooLong" ; "length_above_128")]
    #[test_case("fd00:0:0:1::1/64", "HostBitsSet" ; "non_zero_host_bits")]
    #[fuchsia::test]
    fn parse_ipv6_prefix_rejects_invalid_prefixes(input: &str, cause: &str) {
        let err = parse_ipv6_prefix(input).expect_err("expected invalid prefix");
        assert!(format!("{err:#}").contains(cause), "{err:#}");
    }

    /// A /96 NAT64 prefix parses to its subnet.
    #[fuchsia::test]
    fn nat64_prefix_accepts_96() {
        let prefix = Nat64Prefix::parse("fd00:0:0:2::/96").expect("valid /96 NAT64 prefix");
        assert_eq!(prefix.subnet(), net_subnet_v6!("fd00:0:0:2::/96"));
    }

    /// A NAT64 prefix of any length other than 96 is rejected: only in a /96 is the IPv4 address
    /// the last 32 bits.
    #[fuchsia::test]
    fn nat64_prefix_rejects_non_96() {
        let err = Nat64Prefix::parse("fd00:0:0:1::/64").expect_err("non-/96 NAT64 prefix");
        assert!(format!("{err:#}").contains("prefix length is 64, not 96"), "{err:#}");
    }
}
