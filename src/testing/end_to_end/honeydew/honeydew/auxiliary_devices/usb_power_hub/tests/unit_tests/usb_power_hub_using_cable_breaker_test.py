# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for usb_power_hub_using_cable_breaker.py."""

import ipaddress
import signal
import subprocess
import unittest
from unittest import mock

from honeydew import errors
from honeydew.auxiliary_devices.usb_power_hub import (
    errors as usb_power_hub_errors,
)
from honeydew.auxiliary_devices.usb_power_hub import (
    usb_power_hub,
    usb_power_hub_using_cable_breaker,
)
from honeydew.transports.ffx import ffx as ffx_transport
from honeydew.transports.serial import errors as serial_errors
from honeydew.transports.serial import serial as serial_transport
from honeydew.typing import custom_types
from parameterized import parameterized


class UsbPowerHubUsingCableBreakerTests(unittest.TestCase):
    """Unit tests for usb_power_hub_using_cable_breaker.py."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_serial = mock.create_autospec(
            serial_transport.Serial, instance=True
        )
        self.mock_ffx = mock.create_autospec(ffx_transport.FFX, instance=True)
        self.usb_power_hub_obj = (
            usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
                device_name="fx-device",
                serial=self.mock_serial,
            )
        )
        self.usb_power_hub_ffx_obj = (
            usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
                device_name="fx-device",
                ffx=self.mock_ffx,
                reconnect_duration_sec=10,
            )
        )

    def test_is_usb_power_hub(self) -> None:
        """Verifies UsbPowerHubUsingCableBreaker is a UsbPowerHub."""
        self.assertIsInstance(self.usb_power_hub_obj, usb_power_hub.UsbPowerHub)

    def test_power_off_success(self) -> None:
        """Verifies power_off() runs `usb-cli cable-breaker` over serial."""
        self.mock_serial.send_and_recv.return_value = (
            "Breaking Type-C cable connection (opening CC1/CC2)...\n"
            "Type-C cable connection broken.\n"
            "[usb-cli:DONE]\n"
        )

        self.usb_power_hub_obj.power_off()

        self.mock_serial.send_and_recv.assert_called_once_with(
            cmd=usb_power_hub_using_cable_breaker._USB_CLI_CABLE_BREAKER_OFF_CMD,  # pylint: disable=protected-access
            stop_tokens=usb_power_hub_using_cable_breaker._USB_CLI_STOP_TOKENS,  # pylint: disable=protected-access
            timeout_sec=usb_power_hub_using_cable_breaker._USB_CLI_TIMEOUT_SECS,  # pylint: disable=protected-access
            inactivity_timeout_sec=usb_power_hub_using_cable_breaker._USB_CLI_TIMEOUT_SECS,  # pylint: disable=protected-access
        )

    def test_power_on_success(self) -> None:
        """Verifies power_on() runs `usb-cli cable-breaker --reconnect` over serial."""
        self.mock_serial.send_and_recv.return_value = (
            "Restoring Type-C cable connection (closing CC1/CC2)...\n"
            "Type-C cable connection restored.\n"
            "[usb-cli:DONE]\n"
        )

        self.usb_power_hub_obj.power_on()

        self.mock_serial.send_and_recv.assert_called_once_with(
            cmd=usb_power_hub_using_cable_breaker._USB_CLI_CABLE_BREAKER_ON_CMD,  # pylint: disable=protected-access
            stop_tokens=usb_power_hub_using_cable_breaker._USB_CLI_STOP_TOKENS,  # pylint: disable=protected-access
            timeout_sec=usb_power_hub_using_cable_breaker._USB_CLI_TIMEOUT_SECS,  # pylint: disable=protected-access
            inactivity_timeout_sec=usb_power_hub_using_cable_breaker._USB_CLI_TIMEOUT_SECS,  # pylint: disable=protected-access
        )

    def test_power_off_serial_error_raises_usb_power_hub_error(self) -> None:
        """Verifies power_off() wraps SerialError in UsbPowerHubError."""
        self.mock_serial.send_and_recv.side_effect = serial_errors.SerialError(
            "serial failed"
        )

        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            self.usb_power_hub_obj.power_off()

    def test_power_on_serial_error_raises_usb_power_hub_error(self) -> None:
        """Verifies power_on() wraps SerialError in UsbPowerHubError."""
        self.mock_serial.send_and_recv.side_effect = serial_errors.SerialError(
            "serial failed"
        )

        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            self.usb_power_hub_obj.power_on()

    @parameterized.expand(
        [
            ("usb_cli_error", "usb-cli error: Failed FIDL call"),
            ("command_not_found", "/bin/sh: usb-cli: not found"),
            ("missing_done_token", "Breaking Type-C cable connection..."),
        ]
    )
    def test_power_off_invalid_output_raises_usb_power_hub_error(
        self,
        unused_name: str,
        output: str,
    ) -> None:
        """Verifies power_off() raises UsbPowerHubError on error or incomplete output."""
        self.mock_serial.send_and_recv.return_value = output

        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            self.usb_power_hub_obj.power_off()

    @parameterized.expand(
        [
            ("usb_cli_error", "usb-cli error: ConnectCable returned error"),
            ("command_not_found", "/bin/sh: usb-cli: not found"),
            ("missing_done_token", "Restoring Type-C cable connection..."),
        ]
    )
    def test_power_on_invalid_output_raises_usb_power_hub_error(
        self,
        unused_name: str,
        output: str,
    ) -> None:
        """Verifies power_on() raises UsbPowerHubError on error or incomplete output."""
        self.mock_serial.send_and_recv.return_value = output

        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            self.usb_power_hub_obj.power_on()

    def test_init_no_transport_raises(self) -> None:
        """Verifies init fails when neither serial nor ffx is provided."""
        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
                device_name="fx-device",
            )

    def test_ffx_without_reconnect_duration_allows_power_off_for_but_rejects_power_off(
        self,
    ) -> None:
        """Verifies FFX hub without reconnect_duration_sec allows init/power_off_for but rejects power_off."""
        hub = usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
            device_name="fx-device",
            ffx=self.mock_ffx,
        )
        with self.assertRaisesRegex(
            usb_power_hub_errors.UsbPowerHubError,
            "reconnect_duration_sec",
        ):
            hub.power_off()

        mock_proc = mock.MagicMock()
        mock_proc.communicate.side_effect = [
            subprocess.TimeoutExpired(
                cmd=["ffx"],
                timeout=3.0,
                output=b"Breaking Type-C cable connection...\r\n",
            ),
            ("Breaking Type-C cable connection...\n", None),
        ]
        mock_proc.returncode = 0
        mock_proc.stdout = mock.MagicMock()
        self.mock_ffx.popen.return_value = mock_proc
        with (
            mock.patch.object(
                usb_power_hub_using_cable_breaker.time,
                "monotonic",
                side_effect=[100.0, 103.0],
            ),
            mock.patch.object(
                usb_power_hub_using_cable_breaker.time, "sleep"
            ) as mock_sleep,
        ):
            hub.power_off_for(duration=5.0)
        mock_sleep.assert_called_once_with(2.0)

    @parameterized.expand(
        [
            ("zero", 0),
            ("negative", -5),
            ("bool_true", True),
        ]
    )
    def test_init_invalid_reconnect_duration_raises(
        self,
        unused_name: str,
        duration: int,
    ) -> None:
        """Verifies init fails for invalid reconnect_duration_sec values."""
        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
                device_name="fx-device",
                ffx=self.mock_ffx,
                reconnect_duration_sec=duration,
            )

    def test_serial_takes_precedence_over_ffx(self) -> None:
        """Verifies serial transport is preferred when both serial and ffx exist."""
        hub = usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
            device_name="fx-device",
            serial=self.mock_serial,
            ffx=self.mock_ffx,
            reconnect_duration_sec=10,
        )
        self.mock_serial.send_and_recv.return_value = (
            "Breaking Type-C cable connection (opening CC1/CC2)...\n"
            "Type-C cable connection broken.\n"
            "[usb-cli:DONE]\n"
        )

        hub.power_off()

        self.mock_serial.send_and_recv.assert_called_once()
        self.mock_ffx.popen.assert_not_called()

    def test_init_ffx_cdc_ether_small_reconnect_duration_raises(self) -> None:
        """Verifies init rejects <8s reconnect_duration_sec for IpPort targets."""
        self.mock_ffx.get_target_address.return_value = custom_types.IpPort(
            ip=ipaddress.ip_address("192.168.231.10"),
            port=None,
        )

        with self.assertRaisesRegex(
            usb_power_hub_errors.UsbPowerHubError,
            "at least 8 seconds",
        ):
            usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
                device_name="fx-device",
                ffx=self.mock_ffx,
                reconnect_duration_sec=7,
            )

        self.mock_ffx.get_target_address.reset_mock()
        hub = usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
            device_name="fx-device",
            ffx=self.mock_ffx,
            reconnect_duration_sec=8,
        )
        self.assertIsNotNone(hub)
        self.mock_ffx.get_target_address.assert_not_called()

    def test_init_ffx_usb_cid_small_reconnect_duration_succeeds(self) -> None:
        """Verifies UsbAddress targets are exempt from CDC-Ether min duration."""
        self.mock_ffx.get_target_address.return_value = custom_types.UsbAddress(
            target_id=1234
        )

        hub = usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
            device_name="fx-device",
            ffx=self.mock_ffx,
            reconnect_duration_sec=5,
        )
        self.assertIsNotNone(hub)

    def test_power_off_ffx_cdc_ether_small_reconnect_duration_raises(
        self,
    ) -> None:
        """Verifies _power_off_over_ffx() enforces min duration on IpPort targets."""
        self.mock_ffx.get_target_address.return_value = custom_types.IpPort(
            ip=ipaddress.ip_address("192.168.231.10"),
            port=None,
        )
        self.usb_power_hub_ffx_obj._reconnect_duration_sec = (
            5  # pylint: disable=protected-access
        )

        with self.assertRaisesRegex(
            usb_power_hub_errors.UsbPowerHubError,
            "at least 8 seconds",
        ):
            self.usb_power_hub_ffx_obj.power_off()

        self.mock_ffx.popen.assert_not_called()

    def test_power_off_ffx_timeout_succeeds(self) -> None:
        """Verifies power_off() kills/reaps hung FFX CDC socket and succeeds."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.pid = 4321
        mock_proc.returncode = None
        mock_proc.stdout = mock.MagicMock()
        mock_proc.communicate.side_effect = [
            subprocess.TimeoutExpired(
                cmd=["ffx"],
                timeout=3.0,
                output=b"Breaking Type-C cable connection...\r\n",
            ),
            ("Breaking Type-C cable connection...\n", None),
        ]
        self.mock_ffx.popen.return_value = mock_proc

        with (
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.monotonic",
                return_value=100.0,
            ),
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.os.killpg",
            ) as mock_killpg,
        ):
            self.usb_power_hub_ffx_obj.power_off()

        self.mock_ffx.popen.assert_called_once_with(
            cmd=[
                "target",
                "shell",
                "usb-cli",
                "cable-breaker",
                "--duration",
                "10s",
            ],
            config_overrides=usb_power_hub_using_cable_breaker._FFX_CABLE_BREAKER_CONFIG_OVERRIDES,  # pylint: disable=protected-access
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            text=True,
            errors="replace",
        )
        mock_killpg.assert_called_once_with(4321, signal.SIGKILL)
        mock_proc.poll.assert_not_called()
        mock_proc.stdout.close.assert_called_once()
        self.assertEqual(
            mock_proc.communicate.call_args_list,
            [
                mock.call(
                    timeout=usb_power_hub_using_cable_breaker._FFX_ERROR_WINDOW_SECS  # pylint: disable=protected-access
                ),
                mock.call(
                    timeout=usb_power_hub_using_cable_breaker._FFX_CLEANUP_TIMEOUT_SECS  # pylint: disable=protected-access
                ),
            ],
        )
        self.assertEqual(
            self.usb_power_hub_ffx_obj._reconnect_deadline,  # pylint: disable=protected-access
            110.0,
        )

    def test_power_off_ffx_interrupt_cleans_up_process_and_reraises(
        self,
    ) -> None:
        """Verifies BaseException during communicate() kills/reaps ffx and re-raises."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.pid = 4321
        mock_proc.returncode = None
        mock_proc.stdout = mock.MagicMock()
        mock_proc.communicate.side_effect = [
            KeyboardInterrupt("cancelled"),
            ("", None),
        ]
        self.mock_ffx.popen.return_value = mock_proc

        with mock.patch(
            "honeydew.auxiliary_devices.usb_power_hub."
            "usb_power_hub_using_cable_breaker.os.killpg",
        ) as mock_killpg:
            with self.assertRaises(KeyboardInterrupt):
                self.usb_power_hub_ffx_obj.power_off()

        mock_killpg.assert_called_once_with(4321, signal.SIGKILL)
        mock_proc.poll.assert_not_called()
        mock_proc.stdout.close.assert_called_once()

    @parameterized.expand(
        [
            ("empty", ""),
            ("whitespace_only", "  \r\n\t "),
            (
                "ssh_warning_without_banner",
                "Warning: Permanently added '192.168.1.2' to known hosts.\n",
            ),
        ]
    )
    def test_power_off_ffx_timeout_without_banner_raises(
        self,
        unused_name: str,
        output: str,
    ) -> None:
        """Verifies TimeoutExpired without usb-cli startup banner raises UsbPowerHubError."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.pid = 4321
        mock_proc.returncode = None
        mock_proc.stdout = mock.MagicMock()
        mock_proc.communicate.side_effect = [
            subprocess.TimeoutExpired(
                cmd=["ffx"],
                timeout=3.0,
                output=output,
            ),
            (output, None),
        ]
        self.mock_ffx.popen.return_value = mock_proc

        with (
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.os.killpg",
            ) as mock_killpg,
            self.assertRaisesRegex(
                usb_power_hub_errors.UsbPowerHubError,
                "timed out.*without usb-cli startup banner",
            ),
        ):
            self.usb_power_hub_ffx_obj.power_off()

        mock_killpg.assert_called_once_with(4321, signal.SIGKILL)
        mock_proc.poll.assert_not_called()
        mock_proc.stdout.close.assert_called_once()
        self.assertIsNone(
            self.usb_power_hub_ffx_obj._reconnect_deadline  # pylint: disable=protected-access
        )

    def test_power_off_ffx_cleanup_timeout_uses_fallback_output(self) -> None:
        """Verifies fallback output is preserved if post-kill reap times out."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.pid = 4321
        mock_proc.returncode = None
        mock_proc.stdout = mock.MagicMock()
        mock_proc.communicate.side_effect = [
            subprocess.TimeoutExpired(
                cmd=["ffx"],
                timeout=3.0,
                output=b"Breaking Type-C cable connection...\r\n",
            ),
            subprocess.TimeoutExpired(
                cmd=["ffx"],
                timeout=1.0,
                output=None,
            ),
        ]
        self.mock_ffx.popen.return_value = mock_proc

        with (
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.monotonic",
                return_value=100.0,
            ),
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.os.killpg",
            ),
        ):
            self.usb_power_hub_ffx_obj.power_off()

        mock_proc.poll.assert_called_once()
        mock_proc.stdout.close.assert_called_once()
        self.assertEqual(
            self.usb_power_hub_ffx_obj._reconnect_deadline,  # pylint: disable=protected-access
            110.0,
        )

    def test_power_off_ffx_timeout_with_error_output_raises(self) -> None:
        """Verifies TimeoutExpired output containing usb-cli errors still raises."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.pid = 4321
        mock_proc.returncode = None
        mock_proc.stdout = mock.MagicMock()
        mock_proc.communicate.side_effect = [
            subprocess.TimeoutExpired(
                cmd=["ffx"],
                timeout=3.0,
                output=b"/bin/sh: usb-cli: ",
            ),
            ("/bin/sh: usb-cli: not found\n", None),
        ]
        self.mock_ffx.popen.return_value = mock_proc

        with (
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.os.killpg",
            ),
            self.assertRaises(usb_power_hub_errors.UsbPowerHubError),
        ):
            self.usb_power_hub_ffx_obj.power_off()

    def test_power_off_ffx_expected_disconnect_succeeds(self) -> None:
        """Verifies power_off() over FFX accepts FDomain connection-loss on exit."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.returncode = 1
        mock_proc.communicate.return_value = (
            "Error: A FIDL client encountered an IO error reading a response "
            "from a channel: Transport error: Connection to the device has "
            "been lost\n",
            None,
        )
        self.mock_ffx.popen.return_value = mock_proc

        with mock.patch(
            "honeydew.auxiliary_devices.usb_power_hub."
            "usb_power_hub_using_cable_breaker.time.monotonic",
            return_value=100.0,
        ):
            self.usb_power_hub_ffx_obj.power_off()

        self.assertEqual(
            self.usb_power_hub_ffx_obj._reconnect_deadline,  # pylint: disable=protected-access
            110.0,
        )

    def test_power_off_ffx_clean_return_succeeds(self) -> None:
        """Verifies power_off() over FFX handles clean zero-exit responses."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.returncode = 0
        mock_proc.communicate.return_value = (
            "Breaking Type-C cable connection (opening CC1/CC2) and "
            "scheduling wake alarm reconnect (10s)...\n"
            "Type-C cable connection broken.\n",
            None,
        )
        self.mock_ffx.popen.return_value = mock_proc

        with mock.patch(
            "honeydew.auxiliary_devices.usb_power_hub."
            "usb_power_hub_using_cable_breaker.time.monotonic",
            return_value=50.0,
        ):
            self.usb_power_hub_ffx_obj.power_off()

        self.assertEqual(
            self.usb_power_hub_ffx_obj._reconnect_deadline,  # pylint: disable=protected-access
            60.0,
        )

    @parameterized.expand(
        [
            ("usb_cli_error", 0, "usb-cli error: Failed FIDL call"),
            ("unrecognized_arg", 0, "Unrecognized argument: --duration"),
            ("not_found", 127, "/bin/sh: usb-cli: not found"),
            (
                "not_found_with_connection_lost",
                1,
                "/bin/sh: usb-cli: not found\n"
                "Transport error: Connection to the device has been lost\n",
            ),
        ]
    )
    def test_power_off_ffx_error_output_raises(
        self,
        unused_name: str,
        returncode: int,
        output: str,
    ) -> None:
        """Verifies power_off() over FFX raises on error tokens in output."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.returncode = returncode
        mock_proc.communicate.return_value = (output, None)
        self.mock_ffx.popen.return_value = mock_proc

        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            self.usb_power_hub_ffx_obj.power_off()

    def test_power_off_ffx_nonzero_without_connection_lost_raises(self) -> None:
        """Verifies non-zero FFX exits without disconnect token raise."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.returncode = 1
        mock_proc.communicate.return_value = (
            "Error: Timeout attempting to reach target",
            None,
        )
        self.mock_ffx.popen.return_value = mock_proc

        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            self.usb_power_hub_ffx_obj.power_off()

    @parameterized.expand(
        [
            ("os_error", OSError("ffx binary not found")),
            ("device_not_connected", errors.DeviceNotConnectedError("offline")),
        ]
    )
    def test_power_off_ffx_popen_failure_raises_usb_power_hub_error(
        self,
        unused_name: str,
        exc: Exception,
    ) -> None:
        """Verifies popen startup failures raise UsbPowerHubError."""
        self.mock_ffx.popen.side_effect = exc

        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            self.usb_power_hub_ffx_obj.power_off()

    def test_power_on_ffx_waits_until_reconnect_deadline(self) -> None:
        """Verifies power_on() over FFX sleeps for remaining reconnect time."""
        self.usb_power_hub_ffx_obj._reconnect_deadline = (
            110.0  # pylint: disable=protected-access
        )

        with (
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.monotonic",
                return_value=103.5,
            ),
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.sleep",
            ) as mock_sleep,
        ):
            self.usb_power_hub_ffx_obj.power_on()

        mock_sleep.assert_called_once_with(6.5)
        self.assertIsNone(
            self.usb_power_hub_ffx_obj._reconnect_deadline
        )  # pylint: disable=protected-access

    def test_power_on_ffx_sleep_interrupt_preserves_deadline_for_retry(
        self,
    ) -> None:
        """Verifies interrupted power_on() keeps deadline so a retry finishes waiting."""
        self.usb_power_hub_ffx_obj._reconnect_deadline = (
            110.0  # pylint: disable=protected-access
        )

        with (
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.monotonic",
                side_effect=[103.5, 106.0],
            ),
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.sleep",
                side_effect=[KeyboardInterrupt("cancelled"), None],
            ) as mock_sleep,
        ):
            with self.assertRaises(KeyboardInterrupt):
                self.usb_power_hub_ffx_obj.power_on()

            # Deadline is preserved so teardown retry can finish waiting.
            self.assertEqual(
                self.usb_power_hub_ffx_obj._reconnect_deadline,  # pylint: disable=protected-access
                110.0,
            )
            self.usb_power_hub_ffx_obj.power_on()

        self.assertEqual(
            mock_sleep.call_args_list,
            [mock.call(6.5), mock.call(4.0)],
        )
        self.assertIsNone(
            self.usb_power_hub_ffx_obj._reconnect_deadline
        )  # pylint: disable=protected-access

    def test_power_on_ffx_after_deadline_does_not_sleep(self) -> None:
        """Verifies power_on() over FFX skips sleeping once deadline passed."""
        self.usb_power_hub_ffx_obj._reconnect_deadline = (
            110.0  # pylint: disable=protected-access
        )

        with (
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.monotonic",
                return_value=112.0,
            ),
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.sleep",
            ) as mock_sleep,
        ):
            self.usb_power_hub_ffx_obj.power_on()

        mock_sleep.assert_not_called()
        self.assertIsNone(
            self.usb_power_hub_ffx_obj._reconnect_deadline
        )  # pylint: disable=protected-access

    def test_power_on_ffx_without_power_off_does_not_sleep(self) -> None:
        """Verifies standalone power_on() over FFX is a no-op without deadline."""
        with mock.patch(
            "honeydew.auxiliary_devices.usb_power_hub."
            "usb_power_hub_using_cable_breaker.time.sleep",
        ) as mock_sleep:
            self.usb_power_hub_ffx_obj.power_on()

        mock_sleep.assert_not_called()

    def test_power_off_for_serial_uses_wait(self) -> None:
        """Verifies power_off_for() over serial uses `--duration ... --wait`."""
        self.mock_serial.send_and_recv.return_value = (
            "Breaking Type-C cable connection (opening CC1/CC2) and waiting for "
            "wake alarm reconnect (5s)...\n"
            "Type-C cable connection restored.\n"
            "[usb-cli:DONE]\n"
        )

        self.usb_power_hub_obj.power_off_for(duration=5.0)

        self.mock_serial.send_and_recv.assert_called_once_with(
            cmd="usb-cli cable-breaker --duration 5s --wait",
            stop_tokens=usb_power_hub_using_cable_breaker._USB_CLI_STOP_TOKENS,  # pylint: disable=protected-access
            timeout_sec=5.0
            + usb_power_hub_using_cable_breaker._USB_CLI_TIMEOUT_SECS,  # pylint: disable=protected-access
            inactivity_timeout_sec=5.0
            + usb_power_hub_using_cable_breaker._USB_CLI_TIMEOUT_SECS,  # pylint: disable=protected-access
        )

    def test_power_off_for_serial_fractional_duration_formats_ms(self) -> None:
        """Verifies power_off_for() formats fractional seconds cleanly for usb-cli."""
        self.mock_serial.send_and_recv.return_value = (
            "Type-C cable connection restored.\n[usb-cli:DONE]\n"
        )

        self.usb_power_hub_obj.power_off_for(duration=2.5)

        self.mock_serial.send_and_recv.assert_called_once_with(
            cmd="usb-cli cable-breaker --duration 2500ms --wait",
            stop_tokens=usb_power_hub_using_cable_breaker._USB_CLI_STOP_TOKENS,  # pylint: disable=protected-access
            timeout_sec=2.5
            + usb_power_hub_using_cable_breaker._USB_CLI_TIMEOUT_SECS,  # pylint: disable=protected-access
            inactivity_timeout_sec=2.5
            + usb_power_hub_using_cable_breaker._USB_CLI_TIMEOUT_SECS,  # pylint: disable=protected-access
        )

    def test_power_off_for_ffx_uses_requested_duration_and_waits(self) -> None:
        """Verifies power_off_for() over FFX triggers --duration and waits on host."""
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.returncode = 1
        mock_proc.communicate.return_value = (
            "Transport error: Connection to the device has been lost\n",
            None,
        )
        self.mock_ffx.popen.return_value = mock_proc

        with (
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.monotonic",
                side_effect=[100.0, 100.5],
            ),
            mock.patch(
                "honeydew.auxiliary_devices.usb_power_hub."
                "usb_power_hub_using_cable_breaker.time.sleep",
            ) as mock_sleep,
        ):
            self.usb_power_hub_ffx_obj.power_off_for(duration=4.0)

        self.mock_ffx.popen.assert_called_once_with(
            cmd=[
                "target",
                "shell",
                "usb-cli",
                "cable-breaker",
                "--duration",
                "4s",
            ],
            config_overrides=usb_power_hub_using_cable_breaker._FFX_CABLE_BREAKER_CONFIG_OVERRIDES,  # pylint: disable=protected-access
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            text=True,
            errors="replace",
        )
        mock_sleep.assert_called_once_with(3.5)

    def test_power_off_for_ffx_cdc_ether_small_duration_raises(self) -> None:
        """Verifies power_off_for() enforces >=4s on IpPort FFX targets."""
        self.mock_ffx.get_target_address.return_value = custom_types.IpPort(
            ip=ipaddress.ip_address("192.168.231.10"),
            port=None,
        )

        with self.assertRaisesRegex(
            usb_power_hub_errors.UsbPowerHubError,
            "at least 4 seconds",
        ):
            self.usb_power_hub_ffx_obj.power_off_for(duration=3.5)

        self.mock_ffx.popen.assert_not_called()

        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.returncode = 1
        mock_proc.communicate.return_value = (
            "Transport error: Connection to the device has been lost\n",
            None,
        )
        self.mock_ffx.popen.return_value = mock_proc
        with mock.patch(
            "honeydew.auxiliary_devices.usb_power_hub."
            "usb_power_hub_using_cable_breaker.time.sleep",
        ):
            self.usb_power_hub_ffx_obj.power_off_for(duration=4.0)

        self.mock_ffx.popen.assert_called_once()

    def test_power_off_for_ffx_usb_cid_small_duration_succeeds(self) -> None:
        """Verifies power_off_for() allows <4s on UsbAddress FFX targets."""
        self.mock_ffx.get_target_address.return_value = custom_types.UsbAddress(
            target_id=1234
        )
        mock_proc = mock.MagicMock(spec=subprocess.Popen)
        mock_proc.returncode = 1
        mock_proc.communicate.return_value = (
            "Transport error: Connection to the device has been lost\n",
            None,
        )
        self.mock_ffx.popen.return_value = mock_proc

        with mock.patch(
            "honeydew.auxiliary_devices.usb_power_hub."
            "usb_power_hub_using_cable_breaker.time.sleep",
        ):
            self.usb_power_hub_ffx_obj.power_off_for(duration=2.0)

        self.mock_ffx.popen.assert_called_once()

    @parameterized.expand(
        [
            ("zero", 0.0),
            ("negative", -1.0),
            ("bool_true", True),
            ("nan", float("nan")),
        ]
    )
    def test_power_off_for_invalid_duration_raises(
        self,
        unused_name: str,
        duration: float,
    ) -> None:
        """Verifies power_off_for() raises UsbPowerHubError for invalid durations."""
        with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
            self.usb_power_hub_obj.power_off_for(duration=duration)
        self.mock_serial.send_and_recv.assert_not_called()


if __name__ == "__main__":
    unittest.main()
