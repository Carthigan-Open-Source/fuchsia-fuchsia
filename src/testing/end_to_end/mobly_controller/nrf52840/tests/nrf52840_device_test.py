# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for Nrf52840Device."""

from __future__ import annotations

import unittest
from unittest import mock

import serial
from honeydew.affordances.connectivity.thread.errors import (
    HoneydewThreadError,
    ThreadCommandError,
)
from honeydew.affordances.connectivity.thread.types import ThreadRole
from nrf52840.nrf52840_device import Nrf52840Device


class Nrf52840DeviceTests(unittest.TestCase):
    """Unit tests for Nrf52840Device."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_serial = mock.MagicMock(spec=serial.Serial)
        self.mock_serial.is_open = True
        self.device = Nrf52840Device(
            serial_port="/dev/ttyACM0",
            baudrate=115200,
            timeout=1.0,
            serial_conn=self.mock_serial,
        )

    def test_send_ot_cli_command_strips_echo_and_done(self) -> None:
        self.mock_serial.readline.side_effect = [
            b"> state\r\n",
            b"child\r\n",
            b"Done\r\n",
        ]
        role = self.device.get_role()
        self.assertEqual(role, ThreadRole.CHILD)
        self.mock_serial.write.assert_called_once_with(b"state\r\n")

    def test_send_ot_cli_command_error_raises(self) -> None:
        self.mock_serial.readline.side_effect = [
            b"Error 7: InvalidArgs\r\n",
        ]
        with self.assertRaises(ThreadCommandError) as ctx:
            self.device.send_ot_cli_command("dataset set active badhex")
        self.assertEqual(ctx.exception.error_line, "Error 7: InvalidArgs")

    def test_send_ot_cli_command_timeout_raises(self) -> None:
        self.mock_serial.readline.return_value = b""
        with self.assertRaises(HoneydewThreadError):
            self.device.send_ot_cli_command("state", timeout=0.05)

    def test_join_and_leave_network(self) -> None:
        self.mock_serial.readline.side_effect = [b"Done\r\n"] * 6
        self.device.join_network("0e080000000000010000")
        self.device.leave_network()
        written_cmds = [
            call.args[0].decode("utf-8").strip()
            for call in self.mock_serial.write.call_args_list
        ]
        self.assertEqual(
            written_cmds,
            [
                "dataset set active 0e080000000000010000",
                "ifconfig up",
                "thread start",
                "thread stop",
                "ifconfig down",
                "dataset clear",
            ],
        )


if __name__ == "__main__":
    unittest.main()
