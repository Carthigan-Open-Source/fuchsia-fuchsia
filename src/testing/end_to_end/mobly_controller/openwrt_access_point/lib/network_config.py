# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Network configuration dataclasses for OpenWrt Access Point."""

import dataclasses
import ipaddress


@dataclasses.dataclass(frozen=True)
class NetworkConfig:
    """Declarative network configuration for OpenWrt.

    Attributes:
        lan_ipv6_addresses: IPv6 interface addresses with prefix length (e.g.
            `ipaddress.IPv6Interface("fd00:1122:3344:1::1/64")`) to configure on
            OpenWrt's `network.lan.ip6addr` (whose prefixes `odhcpd` advertises
            via IPv6 RA).
    """

    lan_ipv6_addresses: tuple[ipaddress.IPv6Interface, ...] = ()

    def __post_init__(self) -> None:
        for addr in self.lan_ipv6_addresses:
            if addr.scope_id is not None:
                raise ValueError(
                    f"LAN IPv6 address must not include a scope ID: {addr!r}"
                )
