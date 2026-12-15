# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for openwrt_access_point.lib.network_controller."""

import ipaddress
import subprocess
import unittest
from unittest import mock

from libs.ssh import connection
from openwrt_access_point.lib import network_controller
from openwrt_access_point.lib.network_config import NetworkConfig
from openwrt_access_point.lib.network_controller import NetworkController


class NetworkControllerTest(unittest.TestCase):
    """Unit tests for NetworkController."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_ssh = mock.create_autospec(
            connection.SshConnection, instance=True, spec_set=True
        )
        self._br_lan_addrs: set[str] = set()
        self._uci_ip6addr: list[str] = []

        def _default_ssh_run(
            command: str | list[str],
            stdin: bytes | None = None,
            timeout_sec: float | None = 60.0,
            log_output: bool = True,
            ignore_status: bool = False,
            attempts: int = 2,
        ) -> subprocess.CompletedProcess[bytes]:
            del stdin, timeout_sec, log_output, ignore_status, attempts
            if command == "ip -6 addr show dev br-lan":
                lines = [
                    f"    inet6 {addr} scope global"
                    for addr in sorted(self._br_lan_addrs)
                ]
                stdout = "\n".join(lines).encode("utf-8")
                return subprocess.CompletedProcess(
                    args=command, returncode=0, stdout=stdout, stderr=b""
                )
            if command == "uci -q get network.lan.ip6addr":
                if self._uci_ip6addr:
                    return subprocess.CompletedProcess(
                        args=command,
                        returncode=0,
                        stdout=(" ".join(self._uci_ip6addr) + "\n").encode(
                            "utf-8"
                        ),
                        stderr=b"",
                    )
                return subprocess.CompletedProcess(
                    args=command, returncode=1, stdout=b"", stderr=b""
                )
            if isinstance(command, str):
                for part in command.split(" && "):
                    if part == "(uci -q delete network.lan.ip6addr || true)":
                        self._uci_ip6addr.clear()
                    elif part.startswith("uci add_list network.lan.ip6addr="):
                        self._uci_ip6addr.append(
                            part.split("=", maxsplit=1)[1].strip("'")
                        )
            return subprocess.CompletedProcess(
                args=command, returncode=0, stdout=b"", stderr=b""
            )

        self.mock_ssh.run.side_effect = _default_ssh_run
        self.controller = NetworkController(self.mock_ssh)

    def test_configure_and_reset_ipv6_prefixes(self) -> None:
        p1 = ipaddress.IPv6Interface("fd00:aaaa:bbbb:1::1/64")
        p2 = ipaddress.IPv6Interface("fd00:cccc:dddd:2::1/64")

        # Initial configure sets p1 and p2 (deduplicating duplicates) in one reload.
        self._br_lan_addrs.update({str(p1), str(p2)})
        self.controller.configure(
            NetworkConfig(lan_ipv6_addresses=(p1, p2, p1))
        )
        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (
                mock.call("uci -q get network.lan.ip6addr", ignore_status=True),
                mock.call(
                    " && ".join(
                        (
                            "(uci -q delete network.lan.ip6addr || true)",
                            f"uci add_list network.lan.ip6addr={p1}",
                            f"uci add_list network.lan.ip6addr={p2}",
                            "uci commit network",
                            "/etc/init.d/network reload",
                        )
                    )
                ),
                mock.call("ip -6 addr show dev br-lan"),
                mock.call("/etc/init.d/odhcpd restart"),
            ),
        )

        # Re-applying identical config is a no-op (no reload or odhcpd restart).
        self.mock_ssh.run.reset_mock()
        self.controller.configure(NetworkConfig(lan_ipv6_addresses=(p1, p2)))
        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (mock.call("uci -q get network.lan.ip6addr", ignore_status=True),),
        )

        # Pushing a narrowed config removes p1 and keeps p2.
        self.mock_ssh.run.reset_mock()
        self._br_lan_addrs.remove(str(p1))
        self.controller.configure(NetworkConfig(lan_ipv6_addresses=(p2,)))
        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (
                mock.call("uci -q get network.lan.ip6addr", ignore_status=True),
                mock.call(
                    " && ".join(
                        (
                            "(uci -q delete network.lan.ip6addr || true)",
                            f"uci add_list network.lan.ip6addr={p2}",
                            "uci commit network",
                            "/etc/init.d/network reload",
                        )
                    )
                ),
                mock.call("ip -6 addr show dev br-lan"),
                mock.call("/etc/init.d/odhcpd restart"),
            ),
        )

        # Reset reverts staged UCI deltas, clears remaining p2, reloads, and restarts odhcpd.
        self.mock_ssh.run.reset_mock()
        self._br_lan_addrs.remove(str(p2))
        self.controller.reset()
        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (
                mock.call("uci revert network"),
                mock.call("uci -q get network.lan.ip6addr", ignore_status=True),
                mock.call(
                    " && ".join(
                        (
                            "(uci -q delete network.lan.ip6addr || true)",
                            "uci commit network",
                            "/etc/init.d/network reload",
                        )
                    )
                ),
                mock.call("ip -6 addr show dev br-lan"),
                mock.call("/etc/init.d/odhcpd restart"),
            ),
        )

        # Second reset when UCI is already clean skips reload and odhcpd restart.
        self.mock_ssh.run.reset_mock()
        self.controller.reset()
        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (
                mock.call("uci revert network"),
                mock.call("uci -q get network.lan.ip6addr", ignore_status=True),
            ),
        )

    def test_reset_clears_persisted_prefixes_from_prior_run(self) -> None:
        self._uci_ip6addr = ["fd00:1122:3344:1::1/64"]
        self.controller.reset()
        self.assertSequenceEqual(
            self.mock_ssh.run.call_args_list,
            (
                mock.call("uci revert network"),
                mock.call("uci -q get network.lan.ip6addr", ignore_status=True),
                mock.call(
                    " && ".join(
                        (
                            "(uci -q delete network.lan.ip6addr || true)",
                            "uci commit network",
                            "/etc/init.d/network reload",
                        )
                    )
                ),
                mock.call("ip -6 addr show dev br-lan"),
                mock.call("/etc/init.d/odhcpd restart"),
            ),
        )

    def test_network_config_rejects_scope_id_in_ipv6_prefix(self) -> None:
        with self.assertRaises(ValueError):
            NetworkConfig(
                lan_ipv6_addresses=(ipaddress.IPv6Interface("fe80::1%eth0/64"),)
            )
        self.assertSequenceEqual(self.mock_ssh.run.call_args_list, ())

    @mock.patch.object(network_controller, "time", autospec=True, spec_set=True)
    def test_wait_for_ipv6_prefixes_timeout_raises(
        self, mock_time: mock.MagicMock
    ) -> None:
        now = 0.0

        def fake_monotonic() -> float:
            return now

        def fake_sleep(seconds: float) -> None:
            nonlocal now
            now += seconds

        mock_time.monotonic.side_effect = fake_monotonic
        mock_time.sleep.side_effect = fake_sleep

        with self.assertRaises(TimeoutError):
            self.controller.configure(
                NetworkConfig(
                    lan_ipv6_addresses=(
                        ipaddress.IPv6Interface("fd00:aaaa:bbbb:1::1/64"),
                    )
                )
            )


if __name__ == "__main__":
    unittest.main()
