# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.utils.serial_utils."""

import termios
import unittest
from unittest import mock

import serial
from honeydew.utils import serial_utils


class SerialUtilsTests(unittest.TestCase):
    """Unit tests for serial_utils."""

    def test_serial_errors_catches_expected_exceptions(self) -> None:
        self.assertIn(serial.SerialException, serial_utils.SERIAL_ERRORS)
        self.assertIn(OSError, serial_utils.SERIAL_ERRORS)
        self.assertIn(termios.error, serial_utils.SERIAL_ERRORS)

        for err in (
            serial.SerialException("port error"),
            OSError("io error"),
            termios.error(5, "Input/output error"),
        ):
            with self.assertRaises(serial_utils.SERIAL_ERRORS):
                raise err

    @mock.patch.object(serial_utils, "serial", autospec=True, spec_set=True)
    def test_open_serial_uses_defaults(
        self, mock_serial: mock.NonCallableMagicMock
    ) -> None:
        conn = serial_utils.open_serial("/dev/ttyACM0")

        self.assertIs(conn, mock_serial.Serial.return_value)
        mock_serial.Serial.assert_called_once_with(
            port="/dev/ttyACM0",
            baudrate=serial_utils.DEFAULT_BAUDRATE,
            timeout=serial_utils.DEFAULT_READ_TIMEOUT_SEC,
            write_timeout=None,
        )

    @mock.patch.object(serial_utils, "serial", autospec=True, spec_set=True)
    def test_open_serial_forwards_custom_args(
        self, mock_serial: mock.NonCallableMagicMock
    ) -> None:
        conn = serial_utils.open_serial(
            port="/dev/serial/by-id/usb-test-if00",
            baudrate=921600,
            timeout=0.5,
            write_timeout=2.0,
        )

        self.assertIs(conn, mock_serial.Serial.return_value)
        mock_serial.Serial.assert_called_once_with(
            port="/dev/serial/by-id/usb-test-if00",
            baudrate=921600,
            timeout=0.5,
            write_timeout=2.0,
        )

    @mock.patch.object(serial_utils, "serial", autospec=True, spec_set=True)
    def test_open_serial_rejects_invalid_args(
        self, mock_serial: mock.NonCallableMagicMock
    ) -> None:
        with self.assertRaises(ValueError):
            serial_utils.open_serial("")
        with self.assertRaises(ValueError):
            serial_utils.open_serial("   ")
        with self.assertRaises(ValueError):
            serial_utils.open_serial("/dev/ttyACM0", baudrate=0)
        with self.assertRaises(ValueError):
            serial_utils.open_serial("/dev/ttyACM0", baudrate=-115200)
        mock_serial.Serial.assert_not_called()

    @mock.patch.object(serial_utils, "serial", autospec=True, spec_set=True)
    def test_open_serial_propagates_serial_errors(
        self, mock_serial: mock.NonCallableMagicMock
    ) -> None:
        mock_serial.Serial.side_effect = termios.error(5, "Input/output error")
        with self.assertRaises(termios.error):
            serial_utils.open_serial("/dev/ttyACM0")


if __name__ == "__main__":
    unittest.main()
