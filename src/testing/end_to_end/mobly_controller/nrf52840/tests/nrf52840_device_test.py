# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for the nRF52840 OpenThread CLI Mobly controller."""

from __future__ import annotations

import ipaddress
import termios
import time
import unittest
from typing import Any, cast
from unittest import mock

import nrf52840
import serial
from honeydew.affordances.connectivity.thread.errors import (
    ThreadCommandError,
    ThreadError,
)
from honeydew.affordances.connectivity.thread.types import ThreadRole
from honeydew.utils import serial_utils
from nrf52840 import nrf52840_device
from nrf52840.nrf52840_device import Nrf52840Device, ThreadDeviceMode


class _FakeAbortSignal(Exception):
    """Simulates Mobly's TestAbortAll signal (an Exception subclass)."""


def _make_serial_mock() -> mock.MagicMock:
    serial_mock = cast(
        mock.MagicMock, mock.create_autospec(serial.Serial, instance=True)
    )
    serial_mock.is_open = True
    return serial_mock


class Nrf52840ControllerTests(unittest.TestCase):
    """Unit tests for Mobly controller lifecycle hooks."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_serial = _make_serial_mock()
        time_patcher = mock.patch.object(
            nrf52840_device, "time", autospec=True, spec_set=True
        )
        open_serial_patcher = mock.patch.object(
            serial_utils, "open_serial", autospec=True, spec_set=True
        )
        self.mock_time = time_patcher.start()
        self.mock_open_serial = open_serial_patcher.start()
        self.addCleanup(time_patcher.stop)
        self.addCleanup(open_serial_patcher.stop)
        self.mock_time.monotonic.side_effect = time.monotonic

    def test_create_destroy_get_info(self) -> None:
        self.mock_open_serial.return_value = self.mock_serial
        self.mock_serial.readline.side_effect = [
            # create(): pre-reset state probe + post-reset disabled probe
            b"child\r\n",
            b"Done\r\n",
            b"disabled\r\n",
            b"Done\r\n",
            # destroy(): prefix already detected -> only post-reset probe
            b"disabled\r\n",
            b"Done\r\n",
        ]
        devices = nrf52840.create(
            [{"serial_port": "/dev/ttyACM0", "baudrate": 115200}]
        )
        self.assertEqual(len(devices), 1)
        written_on_create = [
            call.args[0].decode("utf-8").strip()
            for call in self.mock_serial.write.call_args_list
        ]
        self.assertSequenceEqual(
            written_on_create, ("state", "factoryreset", "state")
        )
        info = nrf52840.get_info(devices)
        self.assertSequenceEqual(
            info, ({"serial_port": "/dev/ttyACM0", "baudrate": 115200},)
        )

        self.mock_serial.write.reset_mock()
        nrf52840.destroy(devices)
        written_on_destroy = [
            call.args[0].decode("utf-8").strip()
            for call in self.mock_serial.write.call_args_list
        ]
        self.assertSequenceEqual(written_on_destroy, ("factoryreset", "state"))
        # Closed during create's reset, destroy's reset, and destroy's final close.
        self.assertEqual(self.mock_serial.close.call_count, 3)

    def test_create_rejects_invalid_configs(self) -> None:
        invalid_configs: tuple[object, ...] = (
            "not-a-mapping",
            {},
            {"serial_port": None},
            {"serial_port": ""},
            {"serial_port": "   "},
            {"serial_port": 123},
        )
        for bad_cfg in invalid_configs:
            with self.subTest(bad_cfg=bad_cfg):
                with self.assertRaises(ValueError):
                    nrf52840.create(cast(Any, [bad_cfg]))

    def test_create_closes_devices_on_failure(self) -> None:
        now = 0.0

        def fake_monotonic() -> float:
            return now

        def fake_readline() -> bytes:
            nonlocal now
            now += 0.2
            return b""

        self.mock_time.monotonic.side_effect = fake_monotonic
        self.mock_open_serial.return_value = self.mock_serial
        self.mock_serial.readline.side_effect = fake_readline

        with self.assertRaises(ThreadError):
            nrf52840.create(
                [
                    {
                        "serial_port": "/dev/ttyACM0",
                        "baudrate": 115200,
                        "timeout": 0.05,
                    }
                ]
            )
        self.mock_serial.close.assert_called_once()

    def test_create_closes_all_devices_on_second_device_failure(self) -> None:
        first_serial = _make_serial_mock()
        first_reopened = _make_serial_mock()
        second_serial = _make_serial_mock()
        first_serial.readline.side_effect = [b"child\r\n", b"Done\r\n"]
        first_reopened.readline.side_effect = [b"disabled\r\n", b"Done\r\n"]
        second_serial.write.side_effect = serial.SerialException("write failed")
        second_serial.readline.side_effect = [b"child\r\n", b"Done\r\n"]

        self.mock_open_serial.side_effect = [
            first_serial,
            first_reopened,
            second_serial,
        ]

        with self.assertRaises(ThreadError):
            nrf52840.create(
                [
                    {"serial_port": "/dev/ttyACM0"},
                    {"serial_port": "/dev/ttyACM1"},
                ]
            )
        first_serial.close.assert_called_once()
        first_reopened.close.assert_called_once()
        second_serial.close.assert_called_once()

    def test_create_closes_devices_on_keyboard_interrupt(self) -> None:
        self.mock_open_serial.return_value = self.mock_serial
        self.mock_serial.readline.side_effect = KeyboardInterrupt

        with self.assertRaises(KeyboardInterrupt):
            nrf52840.create([{"serial_port": "/dev/ttyACM0"}])
        self.mock_serial.close.assert_called_once()

    def test_destroy_continues_on_reset_error_and_closes_all(self) -> None:
        dev1 = mock.create_autospec(Nrf52840Device, instance=True)
        dev1.serial_port = "/dev/ttyACM0"
        dev1.factory_reset.side_effect = ThreadError("reset failed")
        dev2 = mock.create_autospec(Nrf52840Device, instance=True)
        dev2.serial_port = "/dev/ttyACM1"

        nrf52840.destroy((dev1, dev2))

        dev1.factory_reset.assert_called_once_with()
        dev2.factory_reset.assert_called_once_with()
        dev1.close.assert_called_once_with()
        dev2.close.assert_called_once_with()

    def test_destroy_propagates_abort_and_closes_all(self) -> None:
        dev1 = mock.create_autospec(Nrf52840Device, instance=True)
        dev1.serial_port = "/dev/ttyACM0"
        dev1.factory_reset.side_effect = _FakeAbortSignal("SIGTERM")
        dev2 = mock.create_autospec(Nrf52840Device, instance=True)
        dev2.serial_port = "/dev/ttyACM1"

        with self.assertRaises(_FakeAbortSignal):
            nrf52840.destroy((dev1, dev2))

        dev1.factory_reset.assert_called_once_with()
        dev2.factory_reset.assert_not_called()
        dev1.close.assert_called_once_with()
        dev2.close.assert_called_once_with()


class Nrf52840FactoryResetTests(unittest.TestCase):
    """Unit tests for Nrf52840Device.factory_reset()."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_serial = _make_serial_mock()
        self.device = Nrf52840Device(
            serial_port="/dev/ttyACM0",
            baudrate=115200,
            timeout=1.0,
            serial_conn=self.mock_serial,
        )
        time_patcher = mock.patch.object(
            nrf52840_device, "time", autospec=True, spec_set=True
        )
        open_serial_patcher = mock.patch.object(
            serial_utils,
            "open_serial",
            autospec=True,
            spec_set=True,
        )
        self.mock_time = time_patcher.start()
        self.mock_open_serial = open_serial_patcher.start()
        self.addCleanup(time_patcher.stop)
        self.addCleanup(open_serial_patcher.stop)
        self.mock_time.monotonic.side_effect = time.monotonic

    @staticmethod
    def _serial_with(readline_side_effect: object) -> mock.MagicMock:
        conn = _make_serial_mock()
        conn.readline.side_effect = readline_side_effect
        return conn

    @staticmethod
    def _written(conn: mock.MagicMock) -> tuple[str, ...]:
        return tuple(
            call.args[0].decode("utf-8").strip()
            for call in conn.write.call_args_list
        )

    def test_zephyr_probe_and_usb_reenumeration(self) -> None:
        self.mock_serial.readline.side_effect = [
            b"state: command not found\r\n",
            b"router\r\n",
            b"Done\r\n",
        ]
        self.mock_serial.flush.side_effect = [
            None,
            None,
            termios.error(5, "Input/output error"),
        ]
        stale = self._serial_with([b"child\r\n", b"Done\r\n"])
        flaky = self._serial_with(serial.SerialException("read glitch"))
        ready = self._serial_with([b"disabled\r\n", b"Done\r\n"])
        self.mock_open_serial.side_effect = [
            serial.SerialException("Port missing"),
            termios.error(5, "Input/output error"),
            stale,
            flaky,
            ready,
        ]

        self.device.factory_reset(timeout=5.0)

        self.assertIs(self.device._use_ot_prefix, True)
        self.assertEqual(
            self._written(self.mock_serial),
            ("state", "ot state", "ot factoryreset"),
        )
        self.mock_serial.close.assert_called_once()
        stale.close.assert_called_once()
        flaky.close.assert_called_once()
        ready.close.assert_not_called()
        ready.write.assert_called_once_with(b"ot state\r\n")
        self.assertIs(self.device._serial, ready)

    def test_recovers_from_command_error_on_probe(self) -> None:
        ready = self._serial_with([b"disabled\r\n", b"Done\r\n"])
        self.mock_serial.readline.side_effect = [
            b"state: command not found\r\n",
            b"Error 13: InvalidState\r\n",
        ]
        self.mock_open_serial.return_value = ready

        self.device.factory_reset(timeout=5.0)

        self.assertIs(self.device._use_ot_prefix, True)
        self.assertEqual(
            self._written(self.mock_serial),
            ("state", "ot state", "ot factoryreset"),
        )
        self.assertIs(self.device._serial, ready)

    def test_skips_probe_after_unprefixed_cmd_and_reopens_closed_port(
        self,
    ) -> None:
        self.mock_serial.readline.side_effect = [b"child\r\n", b"Done\r\n"]
        self.assertEqual(self.device.get_role(), ThreadRole.CHILD)
        self.assertIs(self.device._use_ot_prefix, False)

        self.mock_serial.is_open = False
        reopened_for_reset = _make_serial_mock()
        ready = self._serial_with([b"disabled\r\n", b"Done\r\n"])
        self.mock_open_serial.side_effect = [reopened_for_reset, ready]

        self.device.factory_reset(timeout=5.0)

        self.assertEqual(self._written(reopened_for_reset), ("factoryreset",))
        reopened_for_reset.close.assert_called_once()
        ready.write.assert_called_once_with(b"state\r\n")
        self.assertIs(self.device._serial, ready)

    def test_manual_ot_prefix_command_does_not_skip_probe(self) -> None:
        ready = self._serial_with([b"disabled\r\n", b"Done\r\n"])
        self.mock_serial.readline.side_effect = [
            b"disabled\r\n",
            b"Done\r\n",
            b"state: command not found\r\n",
            b"disabled\r\n",
            b"Done\r\n",
        ]
        self.mock_open_serial.return_value = ready

        self.device.send_ot_cli_command("ot state")
        self.assertIsNone(self.device._use_ot_prefix)

        self.device.factory_reset(timeout=5.0)

        self.assertIs(self.device._use_ot_prefix, True)
        self.assertEqual(
            self._written(self.mock_serial),
            ("ot state", "state", "ot state", "ot factoryreset"),
        )

    def test_timeout_clamps_sleep_to_deadline(self) -> None:
        now = 0.0

        def fake_sleep(seconds: float) -> None:
            nonlocal now
            now += seconds

        self.mock_time.monotonic.side_effect = lambda: now
        self.mock_time.sleep.side_effect = fake_sleep
        self.mock_open_serial.side_effect = serial.SerialException(
            "Port never returned"
        )
        self.mock_serial.readline.side_effect = [b"disabled\r\n", b"Done\r\n"]

        with self.assertRaises(ThreadError):
            self.device.factory_reset(timeout=0.9)

        # Sleeps must clamp strictly to deadline (0.5 settle + 0.25 + 0.15).
        self.assertAlmostEqual(now, 0.9)

    def test_expired_deadline_does_not_write_factoryreset(self) -> None:
        self.device._use_ot_prefix = False
        with self.assertRaises(ThreadError):
            self.device.factory_reset(timeout=0.0)
        self.mock_serial.write.assert_not_called()

        # Also verify when _open_serial() consumes the remaining budget.
        now = 0.0
        reopened = _make_serial_mock()

        def fake_open(*_args: object, **_kwargs: object) -> mock.MagicMock:
            nonlocal now
            now = 1.0
            return reopened

        self.mock_time.monotonic.side_effect = lambda: now
        self.mock_serial.is_open = False
        self.mock_open_serial.side_effect = fake_open

        with self.assertRaises(ThreadError):
            self.device.factory_reset(timeout=1.0)
        reopened.write.assert_not_called()

    def test_closes_port_on_write_error(self) -> None:
        self.device._use_ot_prefix = False
        self.mock_serial.write.side_effect = termios.error(
            5, "Input/output error"
        )
        with self.assertRaises(ThreadError):
            self.device.factory_reset(timeout=5.0)
        self.mock_serial.close.assert_called_once()

    def test_propagates_non_serial_exception_and_closes_reopened_port(
        self,
    ) -> None:
        self.device._use_ot_prefix = False
        reopened = self._serial_with(_FakeAbortSignal("SIGTERM"))
        self.mock_open_serial.return_value = reopened

        with self.assertRaises(_FakeAbortSignal):
            self.device.factory_reset(timeout=5.0)
        reopened.close.assert_called_once()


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
        with self.assertRaises(ThreadError):
            self.device.send_ot_cli_command("state")

        self.mock_serial.flush.side_effect = None
        self.mock_serial.readline.side_effect = termios.error(
            5, "Input/output error"
        )
        with self.assertRaises(ThreadError):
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

        with self.assertRaises(ThreadError):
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

        with self.assertRaises(ThreadError) as ctx:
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
        with self.assertRaises(ThreadError):
            self.device.send_ot_cli_command("state", timeout=0.05)

    def test_join_and_leave_network(self) -> None:
        self.mock_serial.readline.side_effect = [b"Done\r\n"] * 7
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
                "mode rn",
                "ifconfig up",
                "thread start",
                "thread stop",
                "ifconfig down",
                "dataset clear",
            ],
        )

    def test_join_network_explicit_modes(self) -> None:
        for mode, expected_cmd in (
            (ThreadDeviceMode.SED, "mode -"),
            (ThreadDeviceMode.FTD, "mode rdn"),
        ):
            with self.subTest(mode=mode):
                self.mock_serial.write.reset_mock()
                self.mock_serial.readline.side_effect = [b"Done\r\n"] * 4
                self.device.join_network("0e080000000000010000", mode=mode)
                written_cmds = [
                    call.args[0].decode("utf-8").strip()
                    for call in self.mock_serial.write.call_args_list
                ]
                self.assertEqual(
                    written_cmds,
                    [
                        "dataset set active 0e080000000000010000",
                        expected_cmd,
                        "ifconfig up",
                        "thread start",
                    ],
                )

    def test_get_ipaddrs(self) -> None:
        self.mock_serial.readline.side_effect = [
            b"fd11:22::1234\r\n",
            b"SRP client callback: status=OK\r\n",
            b"host: ot-host\r\n",
            b"fe80:0:0:0:1011:2233:4455:6677\r\n",
            b"not:an:ipv6:addr\r\n",
            b"Done\r\n",
        ]
        addrs = self.device.get_ipaddrs()
        self.assertSequenceEqual(
            addrs,
            (
                ipaddress.IPv6Address("fd11:22::1234"),
                ipaddress.IPv6Address("fe80::1011:2233:4455:6677"),
            ),
        )
        self.mock_serial.write.assert_called_once_with(b"ipaddr\r\n")

    def test_get_omr_addresses(self) -> None:
        self.mock_serial.readline.side_effect = [
            b"fd11:22::1234\r\n",
            b"fd22:33::5678\r\n",
            b"fdde:ad00:beef:0:0:ff:fe00:fc10\r\n",
            b"fdde:ad00:beef:0:0:ff:fe00:fc00\r\n",
            b"fdde:ad00:beef:0:1122:3344:5566:7788\r\n",
            b"fe80:0:0:0:1011:2233:4455:6677\r\n",
            b"Done\r\n",
            b"fdde:ad00:beef:0:1122:3344:5566:7788\r\n",
            b"Done\r\n",
            b"fdde:ad00:beef:0:0:ff:fe00:fc00\r\n",
            b"Done\r\n",
        ]
        omr = self.device.get_omr_addresses()
        self.assertSequenceEqual(
            omr,
            (
                ipaddress.IPv6Address("fd11:22::1234"),
                ipaddress.IPv6Address("fd22:33::5678"),
            ),
        )
        written = tuple(
            call.args[0].decode("utf-8").strip()
            for call in self.mock_serial.write.call_args_list
        )
        self.assertSequenceEqual(
            written, ("ipaddr", "ipaddr mleid", "ipaddr rloc")
        )

    def test_get_omr_addresses_prefix_filter_and_errors(self) -> None:
        # Prefix filter returns only addresses in the requested prefix.
        self.mock_serial.readline.side_effect = [
            b"fd11:22::1234\r\n",
            b"fd22:33::5678\r\n",
            b"Done\r\n",
            b"Error 13: InvalidState\r\n",
            b"Error 13: InvalidState\r\n",
        ]
        filtered = self.device.get_omr_addresses(
            omr_prefix=ipaddress.IPv6Network("fd22:33::/64")
        )
        self.assertSequenceEqual(
            filtered, (ipaddress.IPv6Address("fd22:33::5678"),)
        )

        # Without omr_prefix or a known Mesh-Local /64 (both mleid and rloc
        # unavailable), return empty instead of leaking Mesh-Local ULAs.
        self.mock_serial.readline.side_effect = [
            b"fdde:ad00:beef:0:1122:3344:5566:7788\r\n",
            b"Done\r\n",
            b"Error 13: InvalidState\r\n",
            b"Error 13: InvalidState\r\n",
        ]
        self.assertSequenceEqual(self.device.get_omr_addresses(), ())

        # Malformed ML-EID raises ThreadError instead of crashing later.
        self.mock_serial.readline.side_effect = [
            b"fd11:22::1234\r\n",
            b"Done\r\n",
            b"not-an-ipv6\r\n",
            b"Done\r\n",
        ]
        with self.assertRaises(ThreadError):
            self.device.get_omr_addresses()

        # Multiple addresses from a single-address query raise ThreadError.
        self.mock_serial.readline.side_effect = [
            b"fd11:22::1234\r\n",
            b"Done\r\n",
            b"fdde:ad00:beef:0:1122:3344:5566:7788\r\n",
            b"fdde:ad00:beef:0:99aa:bbcc:ddee:ff00\r\n",
            b"Done\r\n",
        ]
        with self.assertRaises(ThreadError):
            self.device.get_omr_addresses()

        # Mobly abort signals must propagate instead of being swallowed.
        self.mock_serial.readline.side_effect = [
            b"fd11:22::1234\r\n",
            b"Done\r\n",
            _FakeAbortSignal("SIGTERM"),
        ]
        with self.assertRaises(_FakeAbortSignal):
            self.device.get_omr_addresses()

    def test_ping_success_loss_timeout_and_validation(self) -> None:
        target_ip = ipaddress.IPv6Address("fd00::1")
        with mock.patch.object(
            self.device,
            "send_ot_cli_command",
            return_value=(
                "16 bytes from fd00::1: icmp_seq=1 hlim=64 time=12ms\r\n"
                "10 packets transmitted, 10 packets received. Packet loss = 0.0%. "
                "Round-trip min/avg/max = 10/12.500/15 ms.\r\n"
                "Done\r\n"
            ),
        ) as mock_send:
            res = self.device.ping(
                target_ip, size=32, count=10, interval=0.5, timeout=3.0
            )
            self.assertEqual(
                res,
                nrf52840_device.PingResult(transmitted=10, received=10),
            )
            # (10 - 1) * 0.5 + 3.0 + 5.0 = 12.5s
            mock_send.assert_called_once_with(
                "ping fd00::1 32 10 0.5 64 3.0", timeout=12.5
            )

        with mock.patch.object(
            self.device,
            "send_ot_cli_command",
            return_value=(
                "1 packets transmitted, 0 packets received. Packet loss = 100.0%.\r\n"
                "Done\r\n"
            ),
        ):
            loss_res = self.device.ping(target_ip)
            self.assertEqual(
                loss_res,
                nrf52840_device.PingResult(transmitted=1, received=0),
            )

        # Multicast or duplicate replies omit packet loss and can have rx > tx.
        with mock.patch.object(
            self.device,
            "send_ot_cli_command",
            return_value=(
                "1 packets transmitted, 2 packets received. "
                "Round-trip min/avg/max = 5/7.500/10 ms.\r\n"
                "Done\r\n"
            ),
        ):
            multicast_res = self.device.ping(ipaddress.IPv6Address("ff03::1"))
            self.assertEqual(
                multicast_res,
                nrf52840_device.PingResult(transmitted=1, received=2),
            )

        with mock.patch.object(
            self.device,
            "send_ot_cli_command",
            return_value="unexpected output\r\nDone\r\n",
        ):
            with self.assertRaises(ThreadError):
                self.device.ping(target_ip)

        with mock.patch.object(
            self.device,
            "send_ot_cli_command",
            side_effect=ThreadCommandError("ping", "Error 7: InvalidArgs"),
        ):
            with self.assertRaises(ThreadCommandError):
                self.device.ping(target_ip)

        with self.assertRaises(ValueError):
            self.device.ping(ipaddress.IPv6Address("fe80::1%eth0"))
        with self.assertRaises(ValueError):
            self.device.ping(target_ip, size=-1)
        with self.assertRaises(ValueError):
            self.device.ping(target_ip, count=0)
        with self.assertRaises(ValueError):
            self.device.ping(target_ip, interval=0.0)
        with self.assertRaises(ValueError):
            self.device.ping(target_ip, timeout=0.0)


if __name__ == "__main__":
    unittest.main()
