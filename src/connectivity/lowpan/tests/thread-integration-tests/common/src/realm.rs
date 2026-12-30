// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Building blocks of the netemul realms of a [`crate::ThreadTestNetwork`], shared by its Thread
//! nodes, Wi-Fi nodes and WLAN router: the netstack child, the WLAN client interface, and waits on
//! the netstack's interfaces and routes.

use anyhow::Context as _;
use fidl_fuchsia_hardware_network as fhwnet;
use fidl_fuchsia_net as fnet;
use fidl_fuchsia_net_interfaces as fnet_interfaces;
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

/// Name of the mDNS child of a realm that runs `mdns`.
pub(crate) const MDNS_CHILD: &str = "mdns";

/// The netstack subpackage's component URL, relative to the test package.
const NETSTACK_URL: &str = "netstack-debug#meta/netstack3-debug.cm";

/// The mDNS subpackage's component URL, relative to the test package.
const MDNS_URL: &str = "mdns#meta/mdns.cm";

/// Protocols `mdns` exposes to a realm when tests connect to it directly.
const MDNS_PROTOCOLS: &[&str] =
    &["fuchsia.net.mdns.ProxyHostPublisher", "fuchsia.net.mdns.ServiceSubscriber2"];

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

pub(crate) fn protocol_dep(child: &str, protocol: &str) -> fnetemul::Capability {
    fnetemul::Capability::ChildDep(fnetemul::ChildDep {
        name: Some(child.to_string()),
        capability: Some(fnetemul::ExposedCapability::Protocol(protocol.to_string())),
        ..Default::default()
    })
}

/// The mDNS child of a realm, named [`MDNS_CHILD`], obtaining its host name from
/// `name_provider_child`.
pub(crate) fn mdns_child(name_provider_child: &str) -> fnetemul::ChildDef {
    fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Component(MDNS_URL.to_string())),
        name: Some(MDNS_CHILD.to_string()),
        exposes: Some(to_strings(MDNS_PROTOCOLS)),
        uses: Some(fnetemul::ChildUses::Capabilities(vec![
            log_sink(),
            protocol_dep(NETSTACK_CHILD, "fuchsia.net.interfaces.State"),
            protocol_dep(NETSTACK_CHILD, "fuchsia.posix.socket.Provider"),
            protocol_dep(name_provider_child, "fuchsia.device.NameProvider"),
        ])),
        ..Default::default()
    }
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

/// An IPv6 address on an interface, with what the waits below tell addresses apart by.
struct Ipv6AddressStatus {
    addr: Ipv6Addr,
    assignment_state: fnet_interfaces::AddressAssignmentState,
    /// Whether the netstack prefers the address, rather than having deprecated it.
    preferred: bool,
}

/// Waits until `matches` maps the IPv6 addresses of the interface named `interface_name`, in the
/// netstack of `realm`, to a value, and returns it. `matches` sees every address, whatever its
/// state, in no particular order. It is not called while the netstack has no such interface.
///
/// Panics if the netstack's interface watcher fails.
async fn wait_for_ipv6_address_statuses<T>(
    realm: &netemul::TestRealm<'_>,
    interface_name: &str,
    mut matches: impl FnMut(&[Ipv6AddressStatus]) -> Option<T>,
) -> T {
    let mut interfaces = HashMap::<
        u64,
        fnet_interfaces_ext::PropertiesAndState<(), fnet_interfaces_ext::AllInterest>,
    >::new();
    let state = realm.connect_to_protocol::<fnet_interfaces::StateMarker>().unwrap_or_else(|e| {
        panic!("connecting to fuchsia.net.interfaces.State on {:?}: {e:?}", realm.name())
    });
    let stream = fnet_interfaces_ext::event_stream_from_state::<fnet_interfaces_ext::AllInterest>(
        &state,
        fnet_interfaces_ext::WatchOptions {
            included_addresses: fnet_interfaces_ext::IncludedAddresses::All,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| {
        panic!("opening interface watcher on {:?} ({interface_name:?}): {e:?}", realm.name())
    });
    fnet_interfaces_ext::wait_interface(stream, &mut interfaces, |interfaces| {
        // The watcher reports interfaces one at a time: `matches` must not see the addresses of an
        // interface it hasn't reported yet as none.
        let interface =
            interfaces.values().find(|interface| interface.properties.name == interface_name)?;
        let addresses = interface
            .properties
            .addresses
            .iter()
            .filter_map(|address| {
                let addr = match address.addr.addr {
                    fnet::IpAddress::Ipv6(fnet::Ipv6Address { addr }) => Ipv6Addr::from(addr),
                    fnet::IpAddress::Ipv4(_) => return None,
                };
                let preferred = match address.preferred_lifetime_info {
                    fnet_interfaces_ext::PreferredLifetimeInfo::PreferredUntil(_) => true,
                    fnet_interfaces_ext::PreferredLifetimeInfo::Deprecated => false,
                };
                Some(Ipv6AddressStatus {
                    addr,
                    assignment_state: address.assignment_state,
                    preferred,
                })
            })
            .collect::<Vec<_>>();
        matches(&addresses)
    })
    .await
    .unwrap_or_else(|e| {
        panic!("waiting for IPv6 addresses on {:?} ({interface_name:?}): {e:?}", realm.name())
    })
}

/// Waits until the netstack of `realm` has an IPv6 address `matches` accepts on the interface named
/// `interface_name`, and returns it.
///
/// Only addresses that can be used count: assigned ones, deprecated ones included, and optimistic
/// ones, which can be used while duplicate address detection still runs (RFC 4429), but not
/// tentative ones.
///
/// Panics if the netstack's interface watcher fails.
pub async fn wait_for_ipv6_address(
    realm: &netemul::TestRealm<'_>,
    interface_name: &str,
    mut matches: impl FnMut(&Ipv6Addr) -> bool,
) -> Ipv6Addr {
    wait_for_ipv6_address_statuses(realm, interface_name, |addresses| {
        addresses
            .iter()
            .filter(|address| match address.assignment_state {
                fnet_interfaces::AddressAssignmentState::Assigned
                | fnet_interfaces::AddressAssignmentState::Optimistic => true,
                fnet_interfaces::AddressAssignmentState::Tentative
                | fnet_interfaces::AddressAssignmentState::Unavailable => false,
            })
            .map(|address| address.addr)
            .find(|addr| matches(addr))
    })
    .await
}

/// Waits until the IPv6 addresses beyond link-local that the netstack of `realm` prefers on the
/// interface named `interface_name` are ones `matches` maps to a value, and returns it. `matches`
/// sees them in no particular order.
///
/// The netstack prefers an address it formed from a prefix a router advertises for stateless
/// address autoconfiguration while the prefix's preferred lifetime lasts, and deprecates it after
/// (RFC 4862, section 5.5.4). Assigned, optimistic and tentative addresses count: duplicate address
/// detection keeps an address it just formed tentative after the routes of the same Router
/// Advertisement are installed, so a wait that follows a route wait would otherwise miss it.
/// Tentative addresses can't be used as a source yet.
///
/// Panics if the netstack's interface watcher fails.
pub async fn wait_for_preferred_ipv6_addresses<T>(
    realm: &netemul::TestRealm<'_>,
    interface_name: &str,
    mut matches: impl FnMut(&[Ipv6Addr]) -> Option<T>,
) -> T {
    wait_for_ipv6_address_statuses(realm, interface_name, |addresses| {
        let preferred = addresses
            .iter()
            .filter(|address| match address.assignment_state {
                fnet_interfaces::AddressAssignmentState::Assigned
                | fnet_interfaces::AddressAssignmentState::Optimistic
                | fnet_interfaces::AddressAssignmentState::Tentative => true,
                fnet_interfaces::AddressAssignmentState::Unavailable => false,
            })
            .filter(|address| address.preferred)
            .map(|address| address.addr)
            .filter(|addr| !addr.is_unicast_link_local())
            .collect::<Vec<_>>();
        matches(&preferred)
    })
    .await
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

#[cfg(test)]
mod tests {
    use super::{WLAN_INTERFACE_NAME, wait_for_preferred_ipv6_addresses};
    use crate::WLAN_NETWORK_NAME;
    use crate::wifi_node::WifiNode;
    use crate::wlan_router::{WLAN_ROUTER_PREFIX, WlanRouter, WlanRouterOptions};
    use net_types::ip;
    use std::net::Ipv6Addr;

    /// A Wi-Fi node prefers the address it forms from the prefix the router advertises, and the
    /// addresses `matches` sees leave out its link-local one.
    #[fuchsia::test]
    async fn wait_for_preferred_ipv6_addresses_returns_router_prefix_address() {
        let sandbox = netemul::TestSandbox::new().expect("create sandbox");
        let wlan =
            sandbox.create_network(WLAN_NETWORK_NAME).await.expect("creating the WLAN network");
        let _router = WlanRouter::new(&sandbox, &wlan, WlanRouterOptions { ipv4_enabled: false })
            .await
            .expect("creating the WLAN router");
        let wifi_node =
            WifiNode::new(&sandbox, &wlan, "wifi-1").await.expect("creating the Wi-Fi node");

        let _: Ipv6Addr = wait_for_preferred_ipv6_addresses(
            wifi_node.realm(),
            WLAN_INTERFACE_NAME,
            |preferred| {
                assert!(
                    preferred.iter().all(|addr| !addr.is_unicast_link_local()),
                    "unexpected link-local address in {preferred:?}",
                );
                preferred
                    .iter()
                    .copied()
                    .find(|addr| WLAN_ROUTER_PREFIX.contains(&ip::Ipv6Addr::from(*addr)))
            },
        )
        .await;
    }
}
