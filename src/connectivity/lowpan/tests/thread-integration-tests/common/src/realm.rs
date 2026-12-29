// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Building blocks of the netemul realms of a [`crate::ThreadTestNetwork`], shared by its Thread
//! nodes, Wi-Fi nodes and WLAN router: the netstack child, the WLAN client interface, and waits on
//! the netstack's interfaces and routes.

use anyhow::Context as _;
use fidl_fuchsia_hardware_network as fhwnet;
use fidl_fuchsia_net as fnet;
use fidl_fuchsia_net_interfaces_ext as fnet_interfaces_ext;
use fidl_fuchsia_net_routes as fnet_routes;
use fidl_fuchsia_net_routes_ext as fnet_routes_ext;
use fidl_fuchsia_netemul as fnetemul;
use fidl_fuchsia_netemul_network as fnetemul_network;
use net_types::ip::{Ipv6, Subnet};
use std::collections::{HashMap, HashSet};
use std::net::Ipv6Addr;
use std::pin::pin;

/// Name of the WLAN client interface installed in the netstack of a Thread Border Router, a Wi-Fi
/// node or the WLAN router.
pub const WLAN_INTERFACE_NAME: &str = "wlan0";

/// Name of the netstack child of a realm.
pub(crate) const NETSTACK_CHILD: &str = "netstack";

/// The netstack subpackage's component URL, relative to the test package.
const NETSTACK_URL: &str = "netstack-debug#meta/netstack3-debug.cm";

/// What netstack exposes to the realm. A subset of what it serves: the protocols the node
/// components and the fixture use.
const NETSTACK_PROTOCOLS: &[&str] = &[
    "fuchsia.net.filter.Control",
    "fuchsia.net.interfaces.State",
    "fuchsia.net.interfaces.admin.Installer",
    "fuchsia.net.multicast.admin.Ipv6RoutingTableController",
    "fuchsia.net.root.Interfaces",
    "fuchsia.net.root.RoutesV4",
    "fuchsia.net.root.RoutesV6",
    "fuchsia.net.routes.State",
    "fuchsia.net.routes.StateV6",
    "fuchsia.net.routes.admin.RouteTableV4",
    "fuchsia.net.routes.admin.RouteTableV6",
    "fuchsia.posix.socket.Provider",
    "fuchsia.posix.socket.raw.Provider",
];

pub(crate) fn log_sink() -> fnetemul::Capability {
    fnetemul::Capability::LogSink(fnetemul::Empty {})
}

pub(crate) fn data_storage() -> fnetemul::Capability {
    fnetemul::Capability::StorageDep(fnetemul::StorageDep {
        variant: Some(fnetemul::StorageVariant::Data),
        path: Some("/data".to_string()),
        ..Default::default()
    })
}

pub(crate) fn to_strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// The netstack child of a realm, named [`NETSTACK_CHILD`].
pub(crate) fn netstack_child() -> fnetemul::ChildDef {
    fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Component(NETSTACK_URL.to_string())),
        name: Some(NETSTACK_CHILD.to_string()),
        exposes: Some(to_strings(NETSTACK_PROTOCOLS)),
        uses: Some(fnetemul::ChildUses::Capabilities(vec![
            log_sink(),
            fnetemul::Capability::TracingProvider(fnetemul::Empty),
            data_storage(),
        ])),
        ..Default::default()
    }
}

/// Installs a WLAN client interface named [`WLAN_INTERFACE_NAME`] in the netstack of `realm`, on
/// the `wlan` network.
pub(crate) async fn join_wlan<'a>(
    realm: &netemul::TestRealm<'a>,
    wlan: &netemul::TestNetwork<'a>,
    name: &str,
) -> Result<netemul::TestInterface<'a>, anyhow::Error> {
    realm
        .join_network_with(
            wlan,
            format!("{name}-wlan"),
            fnetemul_network::EndpointConfig {
                port_class: fhwnet::PortClass::WlanClient,
                ..netemul::new_endpoint_config(netemul::DEFAULT_MTU, None)
            },
            netemul::InterfaceConfig {
                name: Some(WLAN_INTERFACE_NAME.into()),
                ..Default::default()
            },
        )
        .await
        .context("joining the WLAN network")
}

/// Waits until the netstack of `realm` has an interface named `interface_name`, and returns its id.
pub(crate) async fn wait_for_interface_id(
    realm: &netemul::TestRealm<'_>,
    interface_name: &str,
) -> Result<u64, anyhow::Error> {
    let mut interfaces = HashMap::<
        u64,
        fnet_interfaces_ext::PropertiesAndState<(), fnet_interfaces_ext::DefaultInterest>,
    >::new();
    fnet_interfaces_ext::wait_interface(
        realm.get_interface_event_stream()?,
        &mut interfaces,
        |interfaces| {
            interfaces
                .values()
                .find(|interface| interface.properties.name == interface_name)
                .map(|interface| interface.properties.id.get())
        },
    )
    .await
    .context("watching interfaces")
}

/// Waits until the netstack of `realm` has an IPv6 address `matches` accepts on the interface named
/// `interface_name`, and returns it.
///
/// Panics if the netstack's interface watcher fails.
pub(crate) async fn wait_for_ipv6_address(
    realm: &netemul::TestRealm<'_>,
    interface_name: &str,
    matches: impl Fn(&Ipv6Addr) -> bool,
) -> Ipv6Addr {
    let mut interfaces = HashMap::<
        u64,
        fnet_interfaces_ext::PropertiesAndState<(), fnet_interfaces_ext::DefaultInterest>,
    >::new();
    let stream = realm.get_interface_event_stream().unwrap_or_else(|e| {
        panic!("opening interface watcher on {:?} ({interface_name:?}): {e:?}", realm.name())
    });
    fnet_interfaces_ext::wait_interface(stream, &mut interfaces, |interfaces| {
        interfaces
            .values()
            .filter(|interface| interface.properties.name == interface_name)
            .flat_map(|interface| interface.properties.addresses.iter())
            .find_map(|address| match address.addr.addr {
                fnet::IpAddress::Ipv6(fnet::Ipv6Address { addr }) => {
                    Some(Ipv6Addr::from(addr)).filter(|addr| matches(addr))
                }
                fnet::IpAddress::Ipv4(_) => None,
            })
    })
    .await
    .unwrap_or_else(|e| {
        panic!("waiting for IPv6 address on {:?} ({interface_name:?}): {e:?}", realm.name())
    })
}

/// Waits until the netstack of `realm` has an IPv6 address beyond link-local on the interface named
/// `interface_name`, and returns it: one it formed from a prefix a router advertised, such as the
/// on-link prefix a Thread Border Router advertises on the WLAN when no other router does.
///
/// Panics if the netstack's interface watcher fails.
pub(crate) async fn wait_for_routable_address(
    realm: &netemul::TestRealm<'_>,
    interface_name: &str,
) -> Ipv6Addr {
    wait_for_ipv6_address(realm, interface_name, |addr| {
        !addr.is_multicast() && !addr.is_unicast_link_local()
    })
    .await
}

/// The IPv4 addresses of `interface`, assigned or not.
///
/// Panics if the netstack fails to report them.
#[cfg(test)]
pub(crate) async fn ipv4_addresses(
    interface: &netemul::TestInterface<'_>,
) -> HashSet<fnet::Subnet> {
    interface
        .get_addrs(fnet_interfaces_ext::IncludedAddresses::All)
        .await
        .expect("getting the interface's addresses")
        .into_iter()
        .map(|address| address.addr)
        .filter(|subnet| match subnet.addr {
            fnet::IpAddress::Ipv4(_) => true,
            fnet::IpAddress::Ipv6(_) => false,
        })
        .collect()
}

/// Whether a route sends packets to their destination on the link, or through a router.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteKind {
    /// The destination is on the link: the route has no next hop. The netstack installs such a
    /// route for each prefix a Router Advertisement says is on-link.
    OnLink,
    /// The destination is off the link: the route's next hop is a router. The netstack installs
    /// such a route for each Router Advertisement's default route and Route Information option.
    OffLink,
}

/// Waits until the netstack of `realm` has an IPv6 forwarding route of `kind` for `destination`
/// over the interface named `interface_name`.
///
/// The netstack installs the routes a Router Advertisement carries apart from the addresses it
/// forms from it: an address does not show that the routes are in place.
///
/// Panics if the netstack's interface or route watcher fails.
pub async fn wait_for_ipv6_route(
    realm: &netemul::TestRealm<'_>,
    interface_name: &str,
    destination: Subnet<net_types::ip::Ipv6Addr>,
    kind: RouteKind,
) {
    let interface_id = wait_for_interface_id(realm, interface_name).await.unwrap_or_else(|e| {
        panic!("waiting for interface {interface_name:?} on {:?}: {e:?}", realm.name())
    });
    let state = realm.connect_to_protocol::<fnet_routes::StateV6Marker>().unwrap_or_else(|e| {
        panic!("connecting to fuchsia.net.routes.StateV6 on {:?}: {e:?}", realm.name())
    });
    let stream = pin!(
        fnet_routes_ext::event_stream_from_state::<Ipv6>(&state)
            .unwrap_or_else(|e| panic!("opening IPv6 route watcher on {:?}: {e:?}", realm.name()))
    );
    let has_route = |routes: &HashSet<fnet_routes_ext::InstalledRoute<Ipv6>>| {
        routes.iter().any(|installed| {
            let fnet_routes_ext::RouteAction::Forward(fnet_routes_ext::RouteTarget {
                outbound_interface,
                next_hop,
            }) = installed.route.action
            else {
                return false;
            };
            let next_hop_matches = match kind {
                RouteKind::OnLink => next_hop.is_none(),
                RouteKind::OffLink => next_hop.is_some(),
            };
            installed.route.destination == destination
                && outbound_interface == interface_id
                && next_hop_matches
        })
    };
    fnet_routes_ext::wait_for_routes(stream, &mut HashSet::new(), has_route).await.unwrap_or_else(
        |e| {
            panic!(
                "waiting for {kind:?} IPv6 route {destination} on {:?} ({interface_name:?}): {e:?}",
                realm.name()
            )
        },
    );
}
