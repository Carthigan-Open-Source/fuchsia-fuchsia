# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for Mobly driver's api_ffx.py."""

import ipaddress
import subprocess
import unittest
from typing import Any
from unittest.mock import patch

from mobly_driver.api import api_ffx
from parameterized import parameterized


def _target(
    nodename: str,
    serial: str | None = None,
    ssh_address: api_ffx.TargetSshAddress | None = None,
    usb_address: api_ffx.TargetUsbAddress | None = None,
    is_default: bool = False,
) -> api_ffx.TargetInfo:
    """Returns the TargetInfo that target_list() should produce."""
    return api_ffx.TargetInfo(
        nodename=nodename,
        serial=serial,
        ssh_address=ssh_address,
        usb_address=usb_address,
        is_default=is_default,
    )


class FfxClientTest(unittest.TestCase):
    """Tests for api_ffx.FfxClient"""

    def setUp(self) -> None:
        super().setUp()
        self.client = api_ffx.FfxClient("some_ffx_path")

    @parameterized.expand(
        [
            (
                "No default nodes",
                b'[{"nodename": "dut", "is_default": false}]',
                [_target("dut")],
            ),
            (
                "1 default node",
                b'[{"nodename": "dut", "is_default": true}]',
                [_target("dut", is_default=True)],
            ),
            (
                "Unknown serial",
                b'[{"nodename": "dut", "serial": "<unknown>", "is_default": false}]',
                [_target("dut")],
            ),
            (
                "Serial and addresses",
                b"""[{"nodename": "dut", "serial": "0123ABC", "is_default": false,
                      "addresses": [
                        {"type": "VSock", "cid": 3},
                        {"type": "Usb", "cid": 42},
                        {"type": "Ip", "ip": "fe80::1%qemu", "ssh_port": 0},
                        {"type": "Ip", "ip": "192.168.1.2", "ssh_port": 22},
                        {"type": "Usb", "cid": 43}
                      ]}]""",
                [
                    _target(
                        "dut",
                        serial="0123ABC",
                        # The first address of each type wins; port 0 means
                        # the default SSH port.
                        ssh_address=api_ffx.TargetSshAddress(
                            ip=ipaddress.ip_address("fe80::1%qemu"), port=22
                        ),
                        usb_address=api_ffx.TargetUsbAddress(target_id=42),
                    )
                ],
            ),
        ]
    )
    @patch("subprocess.check_output", autospec=True)
    def test_target_list_success(
        self,
        unused_name: str,
        target_list_output: bytes,
        want_targets: list[api_ffx.TargetInfo],
        mock_check_output: Any,
    ) -> None:
        """Test case for target_list() returning expected results"""
        mock_check_output.return_value = target_list_output
        res = self.client.target_list()
        self.assertEqual(res.all_targets, want_targets)
        self.assertEqual(
            res.default_targets, [t for t in want_targets if t.is_default]
        )

    @parameterized.expand(
        [
            (
                "timeout",
                subprocess.TimeoutExpired(cmd="", timeout=-1),
            ),
            (
                "failure",
                subprocess.CalledProcessError(returncode=1, cmd=[], stderr=""),
            ),
        ]
    )
    @patch("subprocess.check_output", autospec=True)
    def test_target_list_command_failure_raises_exception(
        self, unused_name: str, mock_exception: Any, mock_check_output: Any
    ) -> None:
        """Test case for exception being raised from subprocess failure"""
        mock_check_output.side_effect = mock_exception
        with self.assertRaises(api_ffx.CommandException):
            self.client.target_list()

    @patch(
        "subprocess.check_output",
        autospec=True,
        return_value=b'[{"nodename": "dut", "is_default": false}]',
    )
    def test_target_list_with_ssh_auth_sock(
        self, mock_check_output: Any
    ) -> None:
        """Test case for ssh_auth_sock being included in ffx command"""
        client = api_ffx.FfxClient("some_ffx_path", ssh_auth_sock="/tmp/sock")
        client.target_list()
        check_output_args = mock_check_output.call_args.args[0]
        self.assertIn("-c", check_output_args)
        self.assertIn("ssh.auth-sock=/tmp/sock", check_output_args)

    @patch(
        "subprocess.check_output",
        autospec=True,
        return_value=b'[{"nodename": "dut", "is_default": false}]',
    )
    def test_target_list_with_identities_only(
        self, mock_check_output: Any
    ) -> None:
        """Test case for identities_only being included in ffx command"""
        client = api_ffx.FfxClient("some_ffx_path", identities_only=True)
        client.target_list()
        check_output_args = mock_check_output.call_args.args[0]
        self.assertIn("-c", check_output_args)
        self.assertIn("ssh.identities-only=true", check_output_args)

    @parameterized.expand(
        [
            ("Invalid JSON str", b""),
            ("Empty device JSON str", b"[{}]"),
            (
                "Invalid IP address",
                b'[{"nodename": "dut", "is_default": false,'
                b' "addresses": [{"type": "Ip", "ip": "bogus", "ssh_port": 22}]}]',
            ),
            (
                "Negative USB cid",
                b'[{"nodename": "dut", "is_default": false,'
                b' "addresses": [{"type": "Usb", "cid": -1}]}]',
            ),
        ]
    )
    @patch("subprocess.check_output", autospec=True)
    def test_target_list_invalid_output_raises_exception(
        self,
        unused_name: str,
        target_list_output: bytes,
        mock_check_output: Any,
    ) -> None:
        """Test case for exception being raised from invalid discovery output"""
        mock_check_output.return_value = target_list_output
        with self.assertRaises(api_ffx.OutputFormatException):
            self.client.target_list()

    @parameterized.expand(
        [
            (
                "::1",
                api_ffx._REMOTE_TARGET_SSH_PORT,
                True,
            ),
            (
                "fe80::6f01:a7e5:3e79:ceec",
                api_ffx._REMOTE_TARGET_SSH_PORT,
                False,
            ),
            (
                "::1",
                80,
                False,
            ),
            (
                "127.0.0.1",
                api_ffx._REMOTE_TARGET_SSH_PORT,
                True,
            ),
            (
                "192.168.1.1",
                api_ffx._REMOTE_TARGET_SSH_PORT,
                False,
            ),
            (
                "127.0.0.1",
                80,
                False,
            ),
        ]
    )
    def test_target_ssh_address(
        self, ip: str, port: int, is_remote: bool
    ) -> None:
        """Test case for TargetSshAddress dataclass"""
        target_ssh_address = api_ffx.TargetSshAddress(
            ip=ipaddress.ip_address(ip), port=port
        )
        self.assertEqual(target_ssh_address.is_remote(), is_remote)
