# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for openwrt_access_point.lib.dhcp_controller."""

import subprocess
import unittest
from unittest import mock

from libs.ssh import connection
from openwrt_access_point import DhcpConfig, Dnsmasq, Lan
from openwrt_access_point.lib.dhcp_controller import DhcpController
from openwrt_access_point.lib.uci_dhcp_options import UciSection

_EXPECTED_RESET_CONFIG_CMDS = (
    "uci revert dhcp",
    "cp /rom/etc/config/dhcp /etc/config/dhcp",
    "sh /rom/etc/uci-defaults/15_odhcpd",
)

_EXPECTED_RESET_CMD = (
    "prev=$(mktemp) && trap 'rm -f \"$prev\"' EXIT && "
    'cp /etc/config/dhcp "$prev" && '
    f"{' && '.join(_EXPECTED_RESET_CONFIG_CMDS)} && "
    'if ! cmp -s "$prev" /etc/config/dhcp '
    "|| ! pidof dnsmasq >/dev/null "
    "|| ! pidof odhcpd >/dev/null; then "
    "/etc/init.d/dnsmasq restart && "
    "/etc/init.d/odhcpd restart; "
    "fi"
)


class DhcpControllerTest(unittest.TestCase):
    """Unit tests for DhcpController."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_ssh = mock.MagicMock()
        self.controller = DhcpController(self.mock_ssh)

    def test_start_dhcp_defaults(self) -> None:
        self.controller.start_dhcp()

        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (
                mock.call(
                    " && ".join(
                        (
                            *_EXPECTED_RESET_CONFIG_CMDS,
                            "uci set dhcp.lan.dynamicdhcp='1'",
                            "uci set dhcp.lan.leasetime='12h'",
                            "uci commit dhcp",
                            "/etc/init.d/dnsmasq restart",
                            "/etc/init.d/odhcpd restart",
                        )
                    )
                ),
                mock.call("logger 'dnsmasq-dhcp: TEST_START'"),
            ),
        )

    def test_start_dhcp_with_custom_options_and_sections(self) -> None:
        self.controller.start_dhcp(
            config=DhcpConfig(
                lan=Lan(
                    dynamic_dhcp=False,
                    lease_time="120s",
                    start=100,
                    limit=5,
                    ipv6_ra_enabled=True,
                    preferred_lifetime="5m",
                    custom_uci_options={"dhcp_option_force": ["58,3"]},
                ),
                dnsmasq=Dnsmasq(custom_uci_options={"noping": True}),
                custom_uci_sections={
                    "broadcast_all": UciSection(
                        section_type="mac",
                        options={
                            "networkid": "needs-broadcast",
                            "mac": "*:*:*:*:*:*",
                        },
                    ),
                },
            )
        )

        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (
                mock.call(
                    " && ".join(
                        (
                            *_EXPECTED_RESET_CONFIG_CMDS,
                            "uci set dhcp.lan.dynamicdhcp='0'",
                            "uci set dhcp.lan.leasetime='120s'",
                            "uci set dhcp.lan.start='100'",
                            "uci set dhcp.lan.limit='5'",
                            "uci set dhcp.lan.ra='server'",
                            "uci set dhcp.lan.ra_slaac='1'",
                            "uci set dhcp.lan.preferred_lifetime='5m'",
                            "uci add_list dhcp.lan.dhcp_option_force='58,3'",
                            "uci set dhcp.@dnsmasq[0].noping='1'",
                            "uci set dhcp.broadcast_all='mac'",
                            "uci set dhcp.broadcast_all.networkid='needs-broadcast'",
                            "uci set dhcp.broadcast_all.mac='*:*:*:*:*:*'",
                            "uci commit dhcp",
                            "/etc/init.d/dnsmasq restart",
                            "/etc/init.d/odhcpd restart",
                        )
                    )
                ),
                mock.call("logger 'dnsmasq-dhcp: TEST_START'"),
            ),
        )

    def test_start_dhcp_with_ipv6_ra_disabled(self) -> None:
        self.controller.start_dhcp(
            config=DhcpConfig(lan=Lan(ipv6_ra_enabled=False))
        )

        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (
                mock.call(
                    " && ".join(
                        (
                            *_EXPECTED_RESET_CONFIG_CMDS,
                            "uci set dhcp.lan.dynamicdhcp='1'",
                            "uci set dhcp.lan.leasetime='12h'",
                            "uci set dhcp.lan.ra='disabled'",
                            "uci set dhcp.lan.ra_slaac='0'",
                            "uci commit dhcp",
                            "/etc/init.d/dnsmasq restart",
                            "/etc/init.d/odhcpd restart",
                        )
                    )
                ),
                mock.call("logger 'dnsmasq-dhcp: TEST_START'"),
            ),
        )

    def test_lan_rejects_preferred_lifetime_when_ra_disabled(self) -> None:
        with self.assertRaises(ValueError):
            Lan(ipv6_ra_enabled=False, preferred_lifetime="10m")

    def test_stop_dhcp(self) -> None:
        self.controller.stop_dhcp()

        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (mock.call("/etc/init.d/dnsmasq stop && /etc/init.d/odhcpd stop"),),
        )

    def test_reset_dhcp_config(self) -> None:
        self.controller.reset_dhcp_config()

        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (mock.call(_EXPECTED_RESET_CMD),),
        )

    def test_get_dhcp_logs_filters_after_last_test_start_marker(self) -> None:
        ssh = mock.create_autospec(connection.SshConnection, instance=True)
        ssh.run.return_value = subprocess.CompletedProcess(
            args=("logread",),
            returncode=0,
            stdout=(
                b"12:40:50 dnsmasq-dhcp[1]: DHCPDISCOVER old\n"
                b"12:40:51 root: dnsmasq-dhcp: TEST_START\n"
                b"12:40:54 dnsmasq-dhcp[1]: DHCPDISCOVER first_run\n"
                b"12:40:58 root: dnsmasq-dhcp: TEST_START\n"
                b"12:41:01 hostapd: phy0-ap0: STA associated\n"
                b"12:41:05 dnsmasq-dhcp[1]: DHCPDISCOVER(br-lan) aa:bb\n"
                b"12:41:05 dnsmasq-dhcp[1]: DHCPOFFER(br-lan) 192.168.1.100\n"
            ),
            stderr=b"",
        )
        controller = DhcpController(ssh)

        dhcp_logs = controller.get_dhcp_logs_since_last_dhcp_start()

        self.assertSequenceEqual(
            ssh.run.call_args_list, (mock.call("logread", log_output=False),)
        )
        self.assertEqual(
            dhcp_logs,
            "12:41:05 dnsmasq-dhcp[1]: DHCPDISCOVER(br-lan) aa:bb\n"
            "12:41:05 dnsmasq-dhcp[1]: DHCPOFFER(br-lan) 192.168.1.100",
        )

    def test_get_dhcp_logs_handles_missing_marker_and_no_matches(self) -> None:
        ssh = mock.create_autospec(connection.SshConnection, instance=True)
        ssh.run.side_effect = (
            subprocess.CompletedProcess(
                args=("logread",),
                returncode=0,
                stdout=(
                    b"12:41:01 hostapd: unrelated\n"
                    b"12:41:05 dnsmasq-dhcp[1]: DHCPACK(br-lan) 192.168.1.100\n"
                ),
                stderr=b"",
            ),
            subprocess.CompletedProcess(
                args=("logread",),
                returncode=0,
                stdout=b"12:41:01 hostapd: unrelated\n",
                stderr=b"",
            ),
        )
        controller = DhcpController(ssh)

        self.assertEqual(
            controller.get_dhcp_logs_since_last_dhcp_start(),
            "12:41:05 dnsmasq-dhcp[1]: DHCPACK(br-lan) 192.168.1.100",
        )
        self.assertEqual(controller.get_dhcp_logs_since_last_dhcp_start(), "")


if __name__ == "__main__":
    unittest.main()
