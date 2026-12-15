# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Network interface operations on OpenWrt."""

import ipaddress
import logging
import shlex
import time
from collections.abc import Sequence

from libs.ssh import connection
from openwrt_access_point.lib.network_config import NetworkConfig

_LOGGER: logging.Logger = logging.getLogger(__name__)

_IPV6_PREFIX_SETTLE_TIMEOUT_SEC = 5.0
_IPV6_PREFIX_POLL_INTERVAL_SEC = 0.2


class NetworkController:
    """Handles declarative OpenWrt network configuration."""

    def __init__(self, ssh: connection.SshConnection) -> None:
        self.ssh = ssh

    def _get_configured_ipv6_prefixes(
        self,
    ) -> tuple[tuple[str, ...], tuple[ipaddress.IPv6Interface, ...]]:
        """Reads raw tokens and IPv6 interfaces from `network.lan.ip6addr`.

        Returns:
            A `(raw_tokens, parsed_interfaces)` tuple where `raw_tokens` is the
            exact whitespace-split UCI output (used to detect any UCI drift,
            including stale or malformed entries) and `parsed_interfaces`
            contains only valid, non-scoped `IPv6Interface` values (used to
            wait for removed addresses to clear from `br-lan`).

            For example:
            - Empty UCI output returns `((), ())`.
            - `"fd00:1122:3344:1::1/64 fd00:1122:3344:2::1/64"` returns:

                (
                    ("fd00:1122:3344:1::1/64", "fd00:1122:3344:2::1/64"),
                    (
                        ipaddress.IPv6Interface("fd00:1122:3344:1::1/64"),
                        ipaddress.IPv6Interface("fd00:1122:3344:2::1/64"),
                    ),
                )
        """
        result = self.ssh.run(
            "uci -q get network.lan.ip6addr", ignore_status=True
        )
        raw_tokens = tuple(
            token
            for token in result.stdout.decode("utf-8", errors="replace").split()
            if token
        )
        parsed: list[ipaddress.IPv6Interface] = []
        for token in raw_tokens:
            try:
                iface = ipaddress.IPv6Interface(token)
            except ValueError:
                continue
            if iface.scope_id is None:
                parsed.append(iface)
        return raw_tokens, tuple(parsed)

    def _wait_for_ipv6_prefixes(
        self,
        *,
        expected_present: Sequence[ipaddress.IPv6Interface],
        expected_absent: Sequence[ipaddress.IPv6Interface],
    ) -> None:
        """Polls `br-lan` until expected prefixes are present and removed ones are absent.

        Args:
            expected_present: IPv6 interface addresses that must appear on `br-lan`.
            expected_absent: IPv6 interface addresses that must disappear from `br-lan`.

        Raises:
            TimeoutError: If `br-lan` does not settle within
                `_IPV6_PREFIX_SETTLE_TIMEOUT_SEC`.
        """
        present_set = frozenset(expected_present)
        absent_set = frozenset(expected_absent)
        if not present_set and not absent_set:
            return
        deadline = time.monotonic() + _IPV6_PREFIX_SETTLE_TIMEOUT_SEC
        while True:
            addr_process = self.ssh.run("ip -6 addr show dev br-lan")
            stdout = addr_process.stdout.decode("utf-8", errors="replace")
            br_lan_addrs: set[ipaddress.IPv6Interface] = set()
            for line in stdout.splitlines():
                tokens = line.strip().split()
                if len(tokens) >= 2 and tokens[0] == "inet6":
                    try:
                        br_lan_addrs.add(ipaddress.IPv6Interface(tokens[1]))
                    except ValueError:
                        continue
            missing = present_set - br_lan_addrs
            lingering = absent_set & br_lan_addrs
            if not missing and not lingering:
                return
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(
                    f"Timed out after {_IPV6_PREFIX_SETTLE_TIMEOUT_SEC}s "
                    f"waiting for br-lan IPv6 addresses to settle "
                    f"(missing={[str(p) for p in sorted(missing)]}, "
                    f"lingering={[str(p) for p in sorted(lingering)]}). "
                    f"Output:\n{stdout}"
                )
            time.sleep(min(_IPV6_PREFIX_POLL_INTERVAL_SEC, remaining))

    def _apply_ipv6_prefixes(
        self, desired_prefixes: Sequence[ipaddress.IPv6Interface]
    ) -> bool:
        """Applies `desired_prefixes` to `network.lan.ip6addr` if changed.

        Returns:
            True if UCI network config was updated and reloaded, False if
            `network.lan.ip6addr` already matched `desired_prefixes`.
        """
        desired = tuple(dict.fromkeys(desired_prefixes))
        desired_tokens = tuple(str(prefix) for prefix in desired)
        raw_tokens, current = self._get_configured_ipv6_prefixes()
        if raw_tokens == desired_tokens:
            return False

        _LOGGER.info(
            "Configuring OpenWrt LAN IPv6 prefixes: %s (previous: %s)",
            desired_tokens,
            raw_tokens,
        )
        commands: list[str] = ["(uci -q delete network.lan.ip6addr || true)"]
        commands.extend(
            f"uci add_list network.lan.ip6addr={shlex.quote(token)}"
            for token in desired_tokens
        )
        commands.append("uci commit network")
        commands.append("/etc/init.d/network reload")
        self.ssh.run(" && ".join(commands))

        desired_set = frozenset(desired)
        removed = tuple(p for p in current if p not in desired_set)
        self._wait_for_ipv6_prefixes(
            expected_present=desired, expected_absent=removed
        )
        self.ssh.run("/etc/init.d/odhcpd restart")
        return True

    def configure(self, config: NetworkConfig) -> None:
        """Applies the complete declarative `NetworkConfig` to OpenWrt."""
        self._apply_ipv6_prefixes(config.lan_ipv6_addresses)

    def reset(self) -> None:
        """Resets OpenWrt network configuration to clean defaults."""
        self.ssh.run("uci revert network")
        self.configure(NetworkConfig())
