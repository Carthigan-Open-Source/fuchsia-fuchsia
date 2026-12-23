// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The WLAN router of a [`crate::ThreadTestNetwork`]: the home Wi-Fi router the other hosts on the
//! WLAN get their addresses and default routes from, standing for the internet behind it too.

use crate::realm::{self, WLAN_INTERFACE_NAME};
use anyhow::Context as _;
use fidl_fuchsia_net as fnet;
use fidl_fuchsia_net_ext::IntoExt as _;
use fidl_fuchsia_posix_socket as fposix_socket;
use fidl_fuchsia_posix_socket_raw as fposix_socket_raw;
use fuchsia_async as fasync;
use futures::future::{Either, select};
use log::info;
use net_declare::{net_subnet_v4, net_subnet_v6, std_ip_v4, std_ip_v6};
use net_types::Witness as _;
use net_types::ip::{self, AddrSubnet, Ip as _, IpAddress as _, Ipv6, Subnet};
use packet::{
    InnerPacketBuilder as _, NestableSerializer as _, NoOpSerializationContext, Serializer,
};
use packet_formats::icmp::ndp::options::{NdpOptionBuilder, PrefixInformation};
use packet_formats::icmp::ndp::{OptionSequenceBuilder, RouterAdvertisement};
use packet_formats::icmp::{IcmpPacketBuilder, IcmpZeroCode, Icmpv6MessageType};
use packet_formats::ip::Ipv6Proto;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV6, UdpSocket};
use std::pin::pin;

/// An IPv6 host on the internet behind the router. It is one of the router's own addresses.
pub const INTERNET_HOST_V6: Ipv6Addr = std_ip_v6!("2001:4860:4860::8888");

/// An IPv4 host on the internet behind the router. It is one of the router's own addresses.
pub const INTERNET_HOST_V4: Ipv4Addr = std_ip_v4!("8.8.8.8");

/// The IPv6 prefix the router advertises on the WLAN, which the other hosts form addresses from: a
/// global one, as an internet service provider would delegate to a home network, from the range
/// reserved for documentation (RFC 3849).
///
/// It is a /64, the only prefix length hosts form addresses from on the WLAN (RFC 4862, section
/// 5.5.3(d), and RFC 2464, section 4), and the only one OpenThread adopts as the WLAN's on-link
/// prefix. OpenThread adopts an on-link prefix it discovers on the WLAN before it advertises one of
/// its own. Once it advertises its own (`fd` followed by bytes of the network's extended PAN ID),
/// it only switches to a numerically smaller one, which any global prefix is. A global prefix also
/// makes it publish the default route in the network data, rather than `fc00::/7`.
pub const WLAN_ROUTER_PREFIX: Subnet<ip::Ipv6Addr> = net_subnet_v6!("2001:db8:0:1::/64");

/// The WLAN's IPv4 subnet. The router holds the address of host [`ROUTER_IPV4_HOST`], and leases
/// the ones after it.
const WLAN_IPV4_SUBNET: Subnet<ip::Ipv4Addr> = net_subnet_v4!("192.168.1.0/24");

/// The host number of the router's own address in [`WLAN_IPV4_SUBNET`].
const ROUTER_IPV4_HOST: u8 = 1;

/// The host number of the first address [`Ipv4Dhcp`] leases in [`WLAN_IPV4_SUBNET`].
pub(crate) const FIRST_LEASED_IPV4_HOST: u8 = ROUTER_IPV4_HOST + 1;

/// Name of the router's realm.
pub(crate) const NAME: &str = "wlan-router";

/// How long the router waits between two unsolicited Router Advertisements.
///
/// Hosts solicit an advertisement when they join the WLAN, and the router answers at once. The
/// unsolicited advertisements reach hosts that join without being answered.
const ADVERTISEMENT_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(4);

/// The hop limit of NDP messages. Hosts drop Router Advertisements with any other (RFC 4861,
/// section 6.1.2).
const NDP_HOP_LIMIT: u32 = 255;

/// How long hosts keep the router as their default router after an advertisement. Like the prefix
/// lifetimes, far longer than any test, so that hosts never time out the router or the prefix
/// between two advertisements.
const ROUTER_LIFETIME: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(30 * 60);

/// Valid lifetime of [`WLAN_ROUTER_PREFIX`] in the router's advertisements.
const PREFIX_VALID_LIFETIME: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(2 * 24 * 60 * 60);

/// Preferred lifetime of [`WLAN_ROUTER_PREFIX`] in the router's advertisements. Well above the one
/// OpenThread requires of an on-link prefix another router advertises to adopt it
/// (`kFavoredMinPreferredLifetime` in OpenThread's `src/core/border_router/br_types.hpp`).
const PREFIX_PREFERRED_LIFETIME: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(24 * 60 * 60);

/// Options for the WLAN router, for [`crate::ThreadTestNetworkBuilder::add_wlan_router_with`].
///
/// The default is a home Wi-Fi router's configuration, with both IPv4 and IPv6.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WlanRouterOptions {
    /// Whether the router runs IPv4: it has an IPv4 address, leases one to each other host on the
    /// WLAN, and holds [`INTERNET_HOST_V4`].
    ///
    /// If false, the hosts on the WLAN have no IPv4 addresses and nothing answers at
    /// [`INTERNET_HOST_V4`]. Unlike most IPv6-only networks, the router provides no NAT64 either
    /// (no PREF64 option in its advertisements, no DNS64): the only NAT64 the Thread nodes get is a
    /// Thread Border Router's own.
    pub ipv4_enabled: bool,
}

impl Default for WlanRouterOptions {
    fn default() -> Self {
        Self { ipv4_enabled: true }
    }
}

/// The DHCP server of a [`WlanRouter`] with IPv4 enabled, as far as the fixture needs one: it
/// leases the addresses after the router's own in [`WLAN_IPV4_SUBNET`], in order.
#[derive(Debug)]
pub(crate) struct Ipv4Dhcp {
    /// The host number of the next address [`Ipv4Dhcp::lease`] leases.
    next_host: u8,
}

impl Ipv4Dhcp {
    /// Configures `interface`, the WLAN interface of another host, as a DHCP lease would: with the
    /// next free address in [`WLAN_IPV4_SUBNET`], and a default route through the router.
    pub(crate) async fn lease(
        &mut self,
        interface: &netemul::TestInterface<'_>,
    ) -> Result<(), anyhow::Error> {
        let host = self.next_host;
        self.next_host = host.checked_add(1).context("out of IPv4 addresses to lease")?;
        interface
            .add_address_and_subnet_route(wlan_ipv4_address(host))
            .await
            .context("assigning the leased IPv4 address")?;
        let fnet::Subnet { addr: router, prefix_len: _ } = wlan_ipv4_address(ROUTER_IPV4_HOST);
        interface.add_default_route(router).await.context("adding the IPv4 default route")
    }
}

/// The WLAN router: a netemul realm with just a netstack, on the WLAN network.
///
/// It configures the other hosts on the WLAN as a home router does. Over IPv4, its DHCP server
/// leases each an address and a default route through itself (see [`WlanRouter::dhcp_server`]),
/// unless [`WlanRouterOptions::ipv4_enabled`] is false. Over IPv6, it advertises
/// [`WLAN_ROUTER_PREFIX`] as on-link and for stateless address autoconfiguration, and itself as the
/// default router, in Router Advertisements it sends periodically and in answer to Router
/// Solicitations.
///
/// [`INTERNET_HOST_V6`] and, with IPv4 enabled, [`INTERNET_HOST_V4`] are its own addresses, so its
/// netstack answers pings to them, standing for the internet. Its replies follow its routes: to the
/// hosts on the WLAN directly, and to Thread nodes through the routes to their prefixes that Thread
/// Border Routers advertise. Must be used on a local executor.
pub(crate) struct WlanRouter<'a> {
    // Dropped first: it sends through the netstack of `realm`.
    _advertisements: fasync::Task<()>,
    // Keeps the router's interface in the all-routers group while it advertises.
    _all_routers_membership: UdpSocket,
    // Dropped before `realm`: it holds a clone of it.
    _wlan_interface: netemul::TestInterface<'a>,
    realm: netemul::TestRealm<'a>,
    /// Its DHCP server, or `None` if IPv4 is disabled.
    dhcp: Option<Ipv4Dhcp>,
}

impl<'a> WlanRouter<'a> {
    /// Creates the router's realm and its interface on `wlan`, assigns its addresses (IPv4 ones
    /// only if `options` enables IPv4), and starts advertising.
    pub(crate) async fn new(
        sandbox: &'a netemul::TestSandbox,
        wlan: &netemul::TestNetwork<'a>,
        options: WlanRouterOptions,
    ) -> Result<WlanRouter<'a>, anyhow::Error> {
        let WlanRouterOptions { ipv4_enabled } = options;
        let realm =
            sandbox.create_realm(NAME, [realm::netstack_child()]).context("creating realm")?;
        let wlan_interface = realm::join_wlan(&realm, wlan, NAME).await?;
        let dhcp = if ipv4_enabled {
            wlan_interface
                .add_address_and_subnet_route(wlan_ipv4_address(ROUTER_IPV4_HOST))
                .await
                .context("assigning the router's IPv4 address")?;
            wlan_interface
                .add_address(host_subnet(IpAddr::V4(INTERNET_HOST_V4)))
                .await
                .with_context(|| format!("assigning {INTERNET_HOST_V4}"))?;
            Some(Ipv4Dhcp { next_host: FIRST_LEASED_IPV4_HOST })
        } else {
            None
        };
        wlan_interface
            .add_address(host_subnet(IpAddr::V6(INTERNET_HOST_V6)))
            .await
            .with_context(|| format!("assigning {INTERNET_HOST_V6}"))?;
        // The router reaches the addresses hosts form from its prefix on the link.
        wlan_interface
            .add_subnet_route(WLAN_ROUTER_PREFIX.into_ext())
            .await
            .context("adding the route to the router's prefix")?;
        // Router Solicitations go to the all-routers group (RFC 4861, section 6.3.7), and the
        // netstack drops multicast for groups its interface hasn't joined before raw sockets see
        // it. Raw sockets can't join groups, so a UDP socket joins it on the interface, which
        // makes the advertisement task's raw socket receive the solicitations. It carries no
        // traffic.
        let all_routers_membership = join_all_routers(&realm, &wlan_interface).await?;
        // The netstack sends the Router Advertisements from the link-local address, the only
        // source hosts accept them from (RFC 4861, section 6.1.2), once duplicate address
        // detection has assigned it.
        let _: Ipv6Addr = realm::wait_for_ipv6_address(
            &realm,
            WLAN_INTERFACE_NAME,
            Ipv6Addr::is_unicast_link_local,
        )
        .await;
        let advertisements = advertisement_task(&realm, &wlan_interface).await?;
        info!("WLAN router ({options:?}) advertising {WLAN_ROUTER_PREFIX}");
        Ok(WlanRouter {
            _advertisements: advertisements,
            _all_routers_membership: all_routers_membership,
            _wlan_interface: wlan_interface,
            realm,
            dhcp,
        })
    }

    /// Its DHCP server, which leases the other hosts their IPv4 addresses, or `None` if IPv4 is
    /// disabled: the hosts then have no IPv4 addresses.
    pub(crate) fn dhcp_server(&mut self) -> Option<&mut Ipv4Dhcp> {
        self.dhcp.as_mut()
    }
}

impl std::fmt::Debug for WlanRouter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            _advertisements: _,
            _all_routers_membership: _,
            _wlan_interface: _,
            realm,
            dhcp,
        } = self;
        f.debug_struct("WlanRouter")
            .field("name", &realm.name())
            .field("dhcp", dhcp)
            .finish_non_exhaustive()
    }
}

/// `addr` alone, as a FIDL subnet as long as the address.
fn host_subnet(addr: IpAddr) -> fnet::Subnet {
    let prefix_len = match addr {
        IpAddr::V4(_) => ip::Ipv4Addr::BYTES * 8,
        IpAddr::V6(_) => ip::Ipv6Addr::BYTES * 8,
    };
    fnet::Subnet { addr: fidl_fuchsia_net_ext::IpAddress(addr).into(), prefix_len }
}

/// The address of host number `host` in [`WLAN_IPV4_SUBNET`], with the subnet's prefix length.
///
/// Panics if that is not a host address of the subnet.
pub(crate) fn wlan_ipv4_address(host: u8) -> fnet::Subnet {
    let network = u32::from_be_bytes(WLAN_IPV4_SUBNET.network().ipv4_bytes());
    let addr = ip::Ipv4Addr::new((network + u32::from(host)).to_be_bytes());
    let subnet = AddrSubnet::new(addr, WLAN_IPV4_SUBNET.prefix())
        .unwrap_or_else(|e| panic!("{addr} is not a host address in {WLAN_IPV4_SUBNET}: {e:?}"));
    assert_eq!(subnet.subnet(), WLAN_IPV4_SUBNET, "host {host} is outside {WLAN_IPV4_SUBNET}");
    subnet.into_ext()
}

/// Joins `interface`, in the netstack of `realm`, to the all-routers link-local multicast group
/// for as long as the returned socket is open.
async fn join_all_routers(
    realm: &netemul::TestRealm<'_>,
    interface: &netemul::TestInterface<'_>,
) -> Result<UdpSocket, anyhow::Error> {
    let socket: UdpSocket = realm
        .datagram_socket(fposix_socket::Domain::Ipv6, fposix_socket::DatagramSocketProtocol::Udp)
        .await
        .context("creating a UDP socket")?
        .into();
    let interface_id = u32::try_from(interface.id()).context("interface id as an index")?;
    socket
        .join_multicast_v6(
            &Ipv6::ALL_ROUTERS_LINK_LOCAL_MULTICAST_ADDRESS.get().into(),
            interface_id,
        )
        .context("joining the all-routers group")?;
    Ok(socket)
}

/// Starts sending Router Advertisements from a raw ICMPv6 socket in the netstack of `realm` over
/// `interface`: one at once, one in answer to each Router Solicitation, and otherwise one
/// [`ADVERTISEMENT_INTERVAL`] after the last.
async fn advertisement_task(
    realm: &netemul::TestRealm<'_>,
    interface: &netemul::TestInterface<'_>,
) -> Result<fasync::Task<()>, anyhow::Error> {
    let socket = realm
        .raw_socket(
            fposix_socket::Domain::Ipv6,
            fposix_socket_raw::ProtocolAssociation::Associated(Ipv6Proto::Icmpv6.into()),
        )
        .await
        .context("creating an ICMPv6 socket")?;
    socket.set_multicast_hops_v6(NDP_HOP_LIMIT).context("setting IPV6_MULTICAST_HOPS")?;
    // Otherwise the router's netstack would process its own advertisements, as the hosts on the
    // WLAN do.
    socket.set_multicast_loop_v6(false).context("clearing IPV6_MULTICAST_LOOP")?;
    let socket = fasync::net::DatagramSocket::new_from_socket(socket)
        .context("making the ICMPv6 socket async")?;
    let scope_id = u32::try_from(interface.id()).context("interface id as a scope id")?;
    let all_nodes = SocketAddrV6::new(
        Ipv6::ALL_NODES_LINK_LOCAL_MULTICAST_ADDRESS.get().into(),
        0,
        0,
        scope_id,
    );
    let advertisement = router_advertisement();
    let router_solicitation = u8::from(Icmpv6MessageType::RouterSolicitation);
    Ok(fasync::Task::local(async move {
        // The socket receives every ICMPv6 message the router does, from the type on: only the type
        // matters, and the rest of each message is dropped.
        let mut message_type = [0u8; 1];
        loop {
            let sent = socket
                .send_to(&advertisement, all_nodes.into())
                .await
                .unwrap_or_else(|e| panic!("WLAN router sending a Router Advertisement: {e:?}"));
            assert_eq!(sent, advertisement.len(), "Router Advertisement sent in part");
            let mut next_advertisement = pin!(fasync::Timer::new(ADVERTISEMENT_INTERVAL));
            loop {
                match select(next_advertisement.as_mut(), socket.recv_from(&mut message_type)).await
                {
                    Either::Left(((), _)) => break,
                    Either::Right((received, _)) => {
                        let (_, src) = received.unwrap_or_else(|e| {
                            panic!("WLAN router receiving an ICMPv6 message: {e:?}")
                        });
                        if message_type == [router_solicitation] {
                            info!("WLAN router answering a Router Solicitation from {src:?}");
                            break;
                        }
                    }
                }
            }
        }
    }))
}

/// The ICMPv6 message of a Router Advertisement to all nodes, with [`WLAN_ROUTER_PREFIX`] as
/// on-link and for stateless address autoconfiguration, and the router as the default router.
///
/// The checksum covers the source address, which the netstack picks when it sends the message from
/// a raw ICMPv6 socket. The netstack then computes the checksum itself (RFC 3542, section 3.1), so
/// the one computed here, from the unspecified address, doesn't matter.
fn router_advertisement() -> Vec<u8> {
    let router_lifetime_secs = u16::try_from(ROUTER_LIFETIME.into_seconds())
        .expect("router lifetime fits the Router Advertisement field");
    let [prefix_valid_lifetime_secs, prefix_preferred_lifetime_secs] =
        [PREFIX_VALID_LIFETIME, PREFIX_PREFERRED_LIFETIME].map(|lifetime| {
            u32::try_from(lifetime.into_seconds())
                .expect("prefix lifetime fits the Prefix Information field")
        });
    let options = [NdpOptionBuilder::PrefixInformation(PrefixInformation::new(
        WLAN_ROUTER_PREFIX.prefix(),
        /* on_link_flag */ true,
        /* autonomous_address_configuration_flag */ true,
        prefix_valid_lifetime_secs,
        prefix_preferred_lifetime_secs,
        WLAN_ROUTER_PREFIX.network(),
    ))];
    let advertisement = RouterAdvertisement::new(
        /* current_hop_limit */ 0,
        /* managed_flag */ false,
        /* other_config_flag */ false,
        router_lifetime_secs,
        /* reachable_time */ 0,
        /* retransmit_timer */ 0,
    );
    OptionSequenceBuilder::new(options.iter())
        .into_serializer()
        .wrap_in(IcmpPacketBuilder::<Ipv6, _>::new(
            Ipv6::UNSPECIFIED_ADDRESS,
            Ipv6::ALL_NODES_LINK_LOCAL_MULTICAST_ADDRESS.get(),
            IcmpZeroCode,
            advertisement,
        ))
        .serialize_vec_outer(&mut NoOpSerializationContext)
        .unwrap_or_else(|(e, _serializer)| panic!("serializing Router Advertisement: {e:?}"))
        .unwrap_b()
        .into_inner()
}

#[cfg(test)]
mod tests {
    use super::{
        FIRST_LEASED_IPV4_HOST, INTERNET_HOST_V4, INTERNET_HOST_V6, ROUTER_IPV4_HOST,
        WLAN_ROUTER_PREFIX, WlanRouter, WlanRouterOptions, host_subnet, wlan_ipv4_address,
    };
    use crate::WLAN_NETWORK_NAME;
    use crate::realm::{RouteKind, WLAN_INTERFACE_NAME, ipv4_addresses, wait_for_ipv6_route};
    use crate::utilities::RealmExt as _;
    use crate::wifi_node::WifiNode;
    use net_declare::net_subnet_v6;
    use net_types::ip;
    use std::collections::HashSet;
    use std::net::IpAddr;
    use test_case::test_case;

    /// A Wi-Fi node forms an address from the prefix the router advertises, routes that prefix on
    /// the link and everything else through the router, and reaches [`INTERNET_HOST_V6`] behind it,
    /// whether or not the router has IPv4 enabled.
    #[test_case(WlanRouterOptions::default() ; "default_options")]
    #[test_case(WlanRouterOptions { ipv4_enabled: false } ; "ipv4_disabled")]
    #[fuchsia::test]
    async fn wifi_node_reaches_internet(options: WlanRouterOptions) {
        let sandbox = netemul::TestSandbox::new().expect("create sandbox");
        let wlan =
            sandbox.create_network(WLAN_NETWORK_NAME).await.expect("creating the WLAN network");
        let _router =
            WlanRouter::new(&sandbox, &wlan, options).await.expect("creating the WLAN router");
        let wifi_node =
            WifiNode::new(&sandbox, &wlan, "wifi-1").await.expect("creating the Wi-Fi node");

        let addr = wifi_node.wait_for_routable_address().await;
        assert!(
            WLAN_ROUTER_PREFIX.contains(&ip::Ipv6Addr::from(addr)),
            "{:?}'s address {addr} is not in {WLAN_ROUTER_PREFIX}",
            wifi_node.name(),
        );
        let realm = wifi_node.realm();
        wait_for_ipv6_route(realm, WLAN_INTERFACE_NAME, WLAN_ROUTER_PREFIX, RouteKind::OnLink)
            .await;
        wait_for_ipv6_route(realm, WLAN_INTERFACE_NAME, net_subnet_v6!("::/0"), RouteKind::OffLink)
            .await;
        realm.ping_until_answered(INTERNET_HOST_V6).await;
    }

    /// By default, a router holds its address in the WLAN's IPv4 subnet and [`INTERNET_HOST_V4`],
    /// and its DHCP server leases a Wi-Fi node the next address. With IPv4 disabled, it has no IPv4
    /// address and no DHCP server, so the node has no IPv4 address either.
    #[test_case(WlanRouterOptions::default() ; "default_options")]
    #[test_case(WlanRouterOptions { ipv4_enabled: false } ; "ipv4_disabled")]
    #[fuchsia::test]
    async fn ipv4_addresses_follow_router_options(options: WlanRouterOptions) {
        let sandbox = netemul::TestSandbox::new().expect("create sandbox");
        let wlan =
            sandbox.create_network(WLAN_NETWORK_NAME).await.expect("creating the WLAN network");
        let mut router =
            WlanRouter::new(&sandbox, &wlan, options).await.expect("creating the WLAN router");
        let wifi_node =
            WifiNode::new(&sandbox, &wlan, "wifi-1").await.expect("creating the Wi-Fi node");
        let (router_addresses, wifi_node_addresses) = if options.ipv4_enabled {
            router
                .dhcp_server()
                .expect("router with IPv4 enabled has a DHCP server")
                .lease(wifi_node.wlan_interface())
                .await
                .expect("leasing an IPv4 address");
            (
                HashSet::from([
                    wlan_ipv4_address(ROUTER_IPV4_HOST),
                    host_subnet(IpAddr::V4(INTERNET_HOST_V4)),
                ]),
                HashSet::from([wlan_ipv4_address(FIRST_LEASED_IPV4_HOST)]),
            )
        } else {
            if let Some(dhcp) = router.dhcp_server() {
                panic!("router with IPv4 disabled has a DHCP server: {dhcp:?}");
            }
            (HashSet::new(), HashSet::new())
        };
        // The router only holds its interface open otherwise; the test reads its addresses.
        assert_eq!(ipv4_addresses(&router._wlan_interface).await, router_addresses);
        assert_eq!(ipv4_addresses(wifi_node.wlan_interface()).await, wifi_node_addresses);
    }
}
