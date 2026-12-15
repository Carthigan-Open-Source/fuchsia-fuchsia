# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Network configuration dataclasses for OpenWrt Access Point."""

import dataclasses
import ipaddress


@dataclasses.dataclass(frozen=True)
class Ipv6Route:
    """An IPv6 kernel route installed on OpenWrt's `br-lan` interface.

    Attributes:
        destination: Destination IPv6 network prefix (e.g.
            `ipaddress.IPv6Network("fd11:22::/64")`).
        via: Next-hop IPv6 address reachable via `br-lan` (e.g. a LAN client's
            link-local address `ipaddress.IPv6Address("fe80::1")`).
    """

    destination: ipaddress.IPv6Network
    via: ipaddress.IPv6Address

    def __post_init__(self) -> None:
        if self.destination.network_address.scope_id is not None:
            raise ValueError(
                "IPv6 route destination must not include a scope ID: "
                f"{self.destination!r}"
            )
        if self.via.scope_id is not None:
            raise ValueError(
                f"IPv6 route next-hop must not include a scope ID: {self.via!r}"
            )


@dataclasses.dataclass(frozen=True)
class NetworkConfig:
    """Declarative network and routing configuration for OpenWrt.

    Attributes:
        lan_ipv6_addresses: IPv6 interface addresses with prefix length (e.g.
            `ipaddress.IPv6Interface("fd00:1122:3344:1::1/64")`) to configure on
            OpenWrt's `network.lan.ip6addr` (whose prefixes `odhcpd` advertises
            via IPv6 RA).
        ipv6_routes: IPv6 kernel routes (e.g. for a Thread Border Router OMR
            prefix) to maintain on OpenWrt. Destinations must be unique.
    """

    lan_ipv6_addresses: tuple[ipaddress.IPv6Interface, ...] = ()
    ipv6_routes: tuple[Ipv6Route, ...] = ()

    def __post_init__(self) -> None:
        for addr in self.lan_ipv6_addresses:
            if addr.scope_id is not None:
                raise ValueError(
                    f"LAN IPv6 address must not include a scope ID: {addr!r}"
                )
        seen_destinations: set[ipaddress.IPv6Network] = set()
        for route in self.ipv6_routes:
            if route.destination in seen_destinations:
                raise ValueError(
                    f"Duplicate IPv6 route destination: {route.destination}"
                )
            seen_destinations.add(route.destination)
