# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for Nrf52840Device."""

from __future__ import annotations

import termios
import unittest
from typing import cast
from unittest import mock

import serial
from honeydew.affordances.connectivity.thread.errors import (
    HoneydewThreadError,
    ThreadCommandError,
)
from honeydew.affordances.connectivity.thread.types import ThreadRole
from nrf52840 import nrf52840_device
from nrf52840.nrf52840_device import Nrf52840Device


class _FakeAbortSignal(Exception):
    """Simulates Mobly's TestAbortAll signal (an Exception subclass)."""


def _make_serial_mock() -> mock.MagicMock:
    serial_mock = cast(
        mock.MagicMock, mock.create_autospec(serial.Serial, instance=True)
    )
    serial_mock.is_open = True
    return serial_mock


class Nrf52840DeviceTests(unittest.TestCase):
    """Unit tests for Nrf52840Device."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_serial = _make_serial_mock()
        self.device = Nrf52840Device(
            serial_port="/dev/ttyACM0",
            baudrate=115200,
            timeout=1.0,
            serial_conn=self.mock_serial,
        )

    def test_send_ot_cli_command_wraps_termios_error(self) -> None:
        self.mock_serial.flush.side_effect = termios.error(
            5, "Input/output error"
        )
        with self.assertRaises(HoneydewThreadError):
            self.device.send_ot_cli_command("state")

        self.mock_serial.flush.side_effect = None
        self.mock_serial.readline.side_effect = termios.error(
            5, "Input/output error"
        )
        with self.assertRaises(HoneydewThreadError):
            self.device.send_ot_cli_command("state")

    def test_send_ot_cli_command_propagates_non_serial_exception(self) -> None:
        self.mock_serial.readline.side_effect = _FakeAbortSignal("SIGTERM")
        with self.assertRaises(_FakeAbortSignal):
            self.device.send_ot_cli_command("state")

    @mock.patch.object(nrf52840_device, "time", autospec=True, spec_set=True)
    def test_send_ot_cli_command_clamps_zephyr_retry_deadline(
        self, mock_time: mock.MagicMock
    ) -> None:
        now = 0.0

        def fake_monotonic() -> float:
            return now

        def fake_readline() -> bytes:
            nonlocal now
            if now == 0.0:
                now = 0.6
                return b"state: command not found\r\n"
            now += 0.2
            return b""

        mock_time.monotonic.side_effect = fake_monotonic
        self.mock_serial.readline.side_effect = fake_readline

        with self.assertRaises(HoneydewThreadError):
            self.device.send_ot_cli_command("state", timeout=1.0)

        # Total elapsed time must respect the original 1.0s budget (0.6 + 0.2 + 0.2).
        self.assertAlmostEqual(now, 1.0)
        written = [
            call.args[0].decode("utf-8").strip()
            for call in self.mock_serial.write.call_args_list
        ]
        self.assertSequenceEqual(written, ("state", "ot state"))

    @mock.patch.object(nrf52840_device, "time", autospec=True, spec_set=True)
    def test_send_ot_cli_command_skips_zephyr_retry_when_deadline_expired(
        self, mock_time: mock.MagicMock
    ) -> None:
        now = 0.0

        def fake_monotonic() -> float:
            return now

        def fake_readline() -> bytes:
            nonlocal now
            now = 1.0
            return b"state: command not found\r\n"

        mock_time.monotonic.side_effect = fake_monotonic
        self.mock_serial.readline.side_effect = fake_readline

        with self.assertRaises(HoneydewThreadError) as ctx:
            self.device.send_ot_cli_command("state", timeout=1.0)

        self.assertIn("1.0s", str(ctx.exception))
        self.assertIn("state: command not found", str(ctx.exception))
        self.assertTrue(self.device._use_ot_prefix)
        self.mock_serial.write.assert_called_once_with(b"state\r\n")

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
