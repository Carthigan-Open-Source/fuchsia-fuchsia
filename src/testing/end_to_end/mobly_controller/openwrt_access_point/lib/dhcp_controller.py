# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
import logging

from libs.ssh import connection
from openwrt_access_point.lib import syslog
from openwrt_access_point.lib.dhcp_config import DhcpConfig
from openwrt_access_point.lib.uci_commands import (
    build_custom_uci_commands,
    format_uci_value,
)

_LOGGER: logging.Logger = logging.getLogger(__name__)

# Commands to restore `/etc/config/dhcp` to OpenWrt's post-first-boot defaults:
# - `uci revert dhcp` clears uncommitted staged deltas under `/tmp/.uci/dhcp`
#   (which `15_odhcpd`'s `uci commit dhcp` would otherwise commit).
# - Copying `/rom/etc/config/dhcp` resets `/etc/config/dhcp` on disk, but on
#   OpenWrt 24.10+/25.12+ that raw SquashFS template predates first-boot
#   `uci-defaults`, stripping the `odhcpd` section and `dhcp.lan` IPv6 defaults.
# - `sh /rom/etc/uci-defaults/15_odhcpd` re-applies those post-first-boot
#   defaults.
_RESET_DHCP_CONFIG_COMMANDS: tuple[str, ...] = (
    "uci revert dhcp",
    "cp /rom/etc/config/dhcp /etc/config/dhcp",
    "sh /rom/etc/uci-defaults/15_odhcpd",
)


class DhcpController:
    """Handles DHCP (`dnsmasq`) and IPv6 RA (`odhcpd`) operations on OpenWRT.

    OpenWrt configures both `dnsmasq` (DHCPv4) and `odhcpd` (DHCPv6 + IPv6
    Router Advertisements) inside `/etc/config/dhcp`, so this controller owns
    both daemons via `DhcpConfig` and `start_dhcp()`.
    """

    def __init__(self, ssh: connection.SshConnection):
        self.ssh = ssh
        self._test_start_marker = "dnsmasq-dhcp: TEST_START"

    def start_dhcp(self, config: DhcpConfig | None = None) -> None:
        """Start DHCP and IPv6 RA services for this AP object."""
        if config is None:
            config = DhcpConfig()
        _LOGGER.info("Starting DHCP and IPv6 RA services on OpenWrt")
        commands: list[str] = [
            *_RESET_DHCP_CONFIG_COMMANDS,
            f"uci set dhcp.lan.dynamicdhcp='{format_uci_value(config.lan.dynamic_dhcp)}'",
            f"uci set dhcp.lan.leasetime='{config.lan.lease_time}'",
        ]
        if config.lan.start is not None:
            commands.append(f"uci set dhcp.lan.start='{config.lan.start}'")
        if config.lan.limit is not None:
            commands.append(f"uci set dhcp.lan.limit='{config.lan.limit}'")
        if config.lan.ipv6_ra_enabled is not None:
            ra_mode = "server" if config.lan.ipv6_ra_enabled else "disabled"
            ra_slaac = format_uci_value(config.lan.ipv6_ra_enabled)
            commands.append(f"uci set dhcp.lan.ra='{ra_mode}'")
            commands.append(f"uci set dhcp.lan.ra_slaac='{ra_slaac}'")
        if config.lan.preferred_lifetime is not None:
            commands.append(
                f"uci set dhcp.lan.preferred_lifetime='{config.lan.preferred_lifetime}'"
            )
        commands.extend(
            build_custom_uci_commands(
                "dhcp", "lan", config.lan.custom_uci_options
            )
        )
        commands.extend(
            build_custom_uci_commands(
                "dhcp", "@dnsmasq[0]", config.dnsmasq.custom_uci_options
            )
        )
        for section_name, section in config.custom_uci_sections.items():
            commands.append(
                f"uci set dhcp.{section_name}='{section.section_type}'"
            )
            commands.extend(
                build_custom_uci_commands("dhcp", section_name, section.options)
            )
        commands.append("uci commit dhcp")
        commands.append("/etc/init.d/dnsmasq restart")
        commands.append("/etc/init.d/odhcpd restart")
        self.ssh.run(" && ".join(commands))
        self.mark_test_start()

    def stop_dhcp(self) -> None:
        """Stop DHCP and IPv6 RA services for this AP object."""
        _LOGGER.info("Stopping DHCP and IPv6 RA services on OpenWrt")
        self.ssh.run("/etc/init.d/dnsmasq stop && /etc/init.d/odhcpd stop")

    def mark_test_start(self) -> None:
        """Mark the start of a test"""
        self.ssh.run(f"logger '{self._test_start_marker}'")

    def get_dhcp_logs_since_last_dhcp_start(self) -> str:
        """Get DHCP logs for this AP object since the last DHCP start."""
        syslog_output = syslog.read_syslog(self.ssh)
        if self._test_start_marker in syslog_output:
            # Extract only the logs following the custom start marker.
            relevant_logs = syslog_output.rsplit(
                self._test_start_marker, maxsplit=1
            )[-1]
        else:
            relevant_logs = syslog_output

        dhcp_lines = tuple(
            line
            for line in relevant_logs.splitlines()
            if "dnsmasq-dhcp" in line
        )
        return "\n".join(dhcp_lines)

    def reset_dhcp_config(self) -> None:
        """Resets DHCP and IPv6 RA configuration to system defaults if modified or stopped."""
        reset_cmds = " && ".join(_RESET_DHCP_CONFIG_COMMANDS)
        self.ssh.run(
            "prev=$(mktemp) && trap 'rm -f \"$prev\"' EXIT && "
            'cp /etc/config/dhcp "$prev" && '
            f"{reset_cmds} && "
            'if ! cmp -s "$prev" /etc/config/dhcp '
            "|| ! pidof dnsmasq >/dev/null "
            "|| ! pidof odhcpd >/dev/null; then "
            "/etc/init.d/dnsmasq restart && "
            "/etc/init.d/odhcpd restart; "
            "fi"
        )
