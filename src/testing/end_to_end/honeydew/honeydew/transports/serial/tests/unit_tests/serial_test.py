# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.transports.serial.serial."""

import time
import typing
import unittest
from collections.abc import Mapping, Sequence
from typing import Any
from unittest import mock

from honeydew import errors as honeydew_errors
from honeydew.transports.serial import errors as serial_errors
from honeydew.transports.serial import serial
from honeydew.utils import decorators
from parameterized import parameterized


def _configure_socket_mock(mock_socket: mock.Mock) -> mock.Mock:
    socket_instance = typing.cast(mock.Mock, mock_socket.socket.return_value)
    socket_instance.__enter__.return_value = socket_instance
    return socket_instance


class SerialTests(unittest.TestCase):
    """Unit tests for honeydew.transports.serial.serial."""

    def setUp(self) -> None:
        super().setUp()

        self.serial_obj: serial.Serial = serial.Serial(
            device_name="device_name",
            socket_path="socket_path",
        )

    @parameterized.expand(
        (
            (
                "default_timeout",
                {},
                (
                    mock.call(serial._DEFAULT_READ_TIMEOUT_SECS),
                    mock.call(serial._DEFAULT_READ_TIMEOUT_SECS - 0.25),
                ),
                2,
            ),
            (
                "custom_timeout",
                {"size": 128, "timeout": 5.5},
                (mock.call(5.5), mock.call(5.25)),
                2,
            ),
            ("unbounded_timeout", {"timeout": None}, (mock.call(None),), 0),
        )
    )
    @mock.patch.object(serial, "time", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_read(
        self,
        _name: str,
        kwargs: Mapping[str, Any],
        expected_settimeout_calls: Sequence[Any],
        expected_monotonic_calls: int,
        mock_socket: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for serial.Serial.read() across timeout modes."""
        mock_time.monotonic.side_effect = (100.0, 100.25)
        mock_ctx = _configure_socket_mock(mock_socket)
        mock_ctx.recv.return_value = b"test_data"

        read_data = self.serial_obj.read(**kwargs)

        self.assertEqual(read_data, "test_data")
        mock_socket.socket.assert_called_once()
        self.assertSequenceEqual(
            mock_ctx.settimeout.call_args_list, expected_settimeout_calls
        )
        mock_ctx.connect.assert_called_once_with("socket_path")
        mock_ctx.recv.assert_called_once_with(kwargs.get("size", 512))
        self.assertEqual(
            mock_time.monotonic.call_count, expected_monotonic_calls
        )

    @mock.patch.object(decorators, "multiprocessing", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_read_non_positive_timeout_fails_fast(
        self, mock_socket: mock.Mock, mock_multiprocessing: mock.Mock
    ) -> None:
        """Test case for serial.Serial.read() failing fast before liveness check."""
        with self.assertRaises(ValueError):
            self.serial_obj.read(timeout=0)

        mock_socket.socket.assert_not_called()
        mock_multiprocessing.Process.assert_not_called()

    @mock.patch.object(serial, "time", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_read_deadline_expired_after_connect(
        self, mock_socket: mock.Mock, mock_time: mock.Mock
    ) -> None:
        """Test case for serial.Serial.read() when connect exhausts timeout."""
        mock_time.monotonic.side_effect = (10.0, 12.0)
        mock_ctx = _configure_socket_mock(mock_socket)

        with self.assertRaises(honeydew_errors.HoneydewTimeoutError):
            self.serial_obj.read(timeout=2.0)

        mock_ctx.connect.assert_called_once_with("socket_path")
        mock_ctx.recv.assert_not_called()

    @parameterized.expand(
        (
            (
                "default_connect",
                "connect",
                {},
                f"after {serial._DEFAULT_READ_TIMEOUT_SECS} seconds",
            ),
            ("custom_recv", "recv", {"timeout": 2.0}, "after 2.0 seconds"),
            (
                "unbounded_connect",
                "connect",
                {"timeout": None},
                "Timed out while reading",
            ),
        )
    )
    @mock.patch.object(serial, "time", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_read_timeout_error(
        self,
        _name: str,
        failing_method: str,
        kwargs: Mapping[str, Any],
        expected_msg_fragment: str,
        mock_socket: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for serial.Serial.read() raising HoneydewTimeoutError."""
        mock_time.monotonic.side_effect = (10.0, 10.5)
        mock_ctx = _configure_socket_mock(mock_socket)
        getattr(mock_ctx, failing_method).side_effect = TimeoutError(
            "timed out"
        )

        with self.assertRaises(honeydew_errors.HoneydewTimeoutError) as ctx:
            self.serial_obj.read(**kwargs)

        self.assertIsInstance(ctx.exception.__cause__, TimeoutError)
        self.assertIn(expected_msg_fragment, str(ctx.exception))

    @mock.patch.object(
        serial,
        "socket",
        autospec=True,
    )
    def test_read_error(self, mock_socket: mock.Mock) -> None:
        """Test case for serial.Serial.read() raising exception"""
        mock_socket.socket.side_effect = OSError
        with self.assertRaises(serial_errors.SerialError):
            self.serial_obj.read()
        mock_socket.socket.assert_called()

    @parameterized.expand(
        (
            ("default_timeout", {}, (mock.call(None),), 0),
            (
                "custom_timeout",
                {"timeout": 5.5},
                (mock.call(5.5), mock.call(4.5)),
                2,
            ),
        )
    )
    @mock.patch.object(serial, "time", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_send(
        self,
        _name: str,
        kwargs: Mapping[str, Any],
        expected_settimeout_calls: Sequence[Any],
        expected_monotonic_calls: int,
        mock_socket: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for serial.Serial.send() across timeout modes."""
        mock_time.monotonic.side_effect = (50.0, 51.0)
        mock_ctx = _configure_socket_mock(mock_socket)

        self.serial_obj.send(cmd="echo hello", **kwargs)

        mock_socket.socket.assert_called_once()
        self.assertSequenceEqual(
            mock_ctx.settimeout.call_args_list, expected_settimeout_calls
        )
        mock_ctx.connect.assert_called_once_with("socket_path")
        mock_ctx.sendall.assert_called_once()
        self.assertEqual(
            mock_time.monotonic.call_count, expected_monotonic_calls
        )

    @mock.patch.object(decorators, "multiprocessing", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_send_non_positive_timeout_fails_fast(
        self, mock_socket: mock.Mock, mock_multiprocessing: mock.Mock
    ) -> None:
        """Test case for serial.Serial.send() failing fast before liveness check."""
        with self.assertRaises(ValueError):
            self.serial_obj.send(cmd="echo hello", timeout=0)

        mock_socket.socket.assert_not_called()
        mock_multiprocessing.Process.assert_not_called()

    @mock.patch.object(serial, "time", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_send_deadline_expired_after_connect(
        self, mock_socket: mock.Mock, mock_time: mock.Mock
    ) -> None:
        """Test case for serial.Serial.send() when connect exhausts timeout."""
        mock_time.monotonic.side_effect = (10.0, 13.0)
        mock_ctx = _configure_socket_mock(mock_socket)

        with self.assertRaises(honeydew_errors.HoneydewTimeoutError) as ctx:
            self.serial_obj.send(cmd="echo hello", timeout=3.0)

        self.assertIn("after 3.0 seconds", str(ctx.exception))
        mock_ctx.settimeout.assert_called_once_with(3.0)
        mock_ctx.connect.assert_called_once_with("socket_path")
        mock_ctx.sendall.assert_not_called()

    @parameterized.expand(
        (
            ("default_connect", "connect", {}, "Timed out while sending"),
            (
                "custom_sendall",
                "sendall",
                {"timeout": 3.0},
                "after 3.0 seconds",
            ),
        )
    )
    @mock.patch.object(serial, "time", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_send_timeout_error(
        self,
        _name: str,
        failing_method: str,
        kwargs: Mapping[str, Any],
        expected_msg_fragment: str,
        mock_socket: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for serial.Serial.send() raising HoneydewTimeoutError."""
        mock_time.monotonic.side_effect = (10.0, 10.5)
        mock_ctx = _configure_socket_mock(mock_socket)
        getattr(mock_ctx, failing_method).side_effect = TimeoutError(
            "timed out"
        )

        with self.assertRaises(honeydew_errors.HoneydewTimeoutError) as ctx:
            self.serial_obj.send(cmd="echo hello", **kwargs)

        self.assertIsInstance(ctx.exception.__cause__, TimeoutError)
        self.assertIn(expected_msg_fragment, str(ctx.exception))

    @mock.patch.object(
        serial,
        "socket",
        autospec=True,
    )
    def test_send_error(self, mock_socket: mock.Mock) -> None:
        """Test case for serial.Serial.send() raising exception"""
        mock_socket.socket.side_effect = OSError
        with self.assertRaises(serial_errors.SerialError):
            self.serial_obj.send(cmd="echo hello")
        mock_socket.socket.assert_called()

    @mock.patch.object(
        serial,
        "socket",
        autospec=True,
    )
    def test_send_and_recv(self, mock_socket: mock.Mock) -> None:
        """Test case for serial.Serial.send_and_recv()."""
        mock_ctx = mock_socket.socket.return_value.__enter__.return_value
        mock_ctx.recv.side_effect = [
            b"$ echo hello\r\n",
            b"hello\r\n[DONE]\r\n",
        ]

        output = self.serial_obj.send_and_recv(
            cmd="echo hello",
            stop_tokens=("[DONE]",),
            inactivity_timeout_sec=5.0,
        )
        self.assertEqual(output, "$ echo hello\r\nhello\r\n[DONE]\r\n")
        mock_socket.socket.assert_called_once()
        mock_ctx.settimeout.assert_any_call(5.0)
        mock_ctx.connect.assert_called_once_with("socket_path")
        mock_ctx.sendall.assert_called_once()
        self.assertEqual(mock_ctx.recv.call_count, 2)

    @mock.patch.object(
        serial,
        "socket",
        autospec=True,
    )
    def test_send_and_recv_split_utf8_and_timeout(
        self, mock_socket: mock.Mock
    ) -> None:
        """Test case for send_and_recv() handling split UTF-8 and timeout."""
        mock_ctx = mock_socket.socket.return_value.__enter__.return_value
        mock_ctx.recv.side_effect = [
            b"$ echo caf\xc3",
            b"\xa9\r\n",
            TimeoutError,
        ]

        output = self.serial_obj.send_and_recv(
            cmd="echo café",
            stop_tokens=("[DONE]",),
            inactivity_timeout_sec=5.0,
        )
        self.assertEqual(output, "$ echo café\r\n")
        self.assertEqual(mock_ctx.recv.call_count, 3)

    @mock.patch.object(time, "monotonic")
    @mock.patch.object(
        serial,
        "socket",
        autospec=True,
    )
    def test_send_and_recv_timeout_exceeded(
        self, mock_socket: mock.Mock, mock_monotonic: mock.Mock
    ) -> None:
        """Test case for send_and_recv() stopping on timeout."""
        mock_ctx = mock_socket.socket.return_value.__enter__.return_value
        # Continuously return data so inactivity timeout doesn't fire.
        mock_ctx.recv.return_value = b"streaming continuous data\r\n"

        # Simulate monotonic time advancing past timeout_sec (10.0s):
        # 1. start: overall_deadline = 0.0 + 10.0 = 10.0
        # 2. post-connect send check: time = 0.5 (remaining = 9.5)
        # 3. iteration 1: time = 1.0 (remaining = 9.0) -> reads chunk 1
        # 4. iteration 2: time = 6.0 (remaining = 4.0) -> reads chunk 2
        # 5. iteration 3: time = 10.0 (remaining <= 0) -> breaks
        mock_monotonic.side_effect = (0.0, 0.5, 1.0, 6.0, 10.0)

        output = self.serial_obj.send_and_recv(
            cmd="echo hello",
            stop_tokens=("[DONE]",),
            timeout_sec=10.0,
            inactivity_timeout_sec=5.0,
        )
        self.assertEqual(
            output,
            "streaming continuous data\r\nstreaming continuous data\r\n",
        )
        self.assertEqual(mock_ctx.recv.call_count, 2)

    @parameterized.expand(
        (
            (
                "default",
                {},
                (
                    serial._DEFAULT_SEND_AND_RECV_TIMEOUT_SECS,
                    serial._DEFAULT_SEND_AND_RECV_TIMEOUT_SECS - 0.25,
                    serial._DEFAULT_SEND_AND_RECV_INACTIVITY_TIMEOUT_SECS,
                    serial._DEFAULT_SEND_AND_RECV_INACTIVITY_TIMEOUT_SECS,
                ),
                4,
            ),
            (
                "overall_shorter_than_inactivity",
                {"timeout_sec": 2.0, "inactivity_timeout_sec": 5.0},
                (2.0, 1.75, 1.5, 1.25),
                4,
            ),
            (
                "overall_none",
                {"timeout_sec": None, "inactivity_timeout_sec": 5.0},
                (None, 5.0),
                0,
            ),
            (
                "default_overall_inactivity_none",
                {"inactivity_timeout_sec": None},
                (
                    serial._DEFAULT_SEND_AND_RECV_TIMEOUT_SECS,
                    serial._DEFAULT_SEND_AND_RECV_TIMEOUT_SECS - 0.25,
                    serial._DEFAULT_SEND_AND_RECV_TIMEOUT_SECS - 0.5,
                    serial._DEFAULT_SEND_AND_RECV_TIMEOUT_SECS - 0.75,
                ),
                4,
            ),
            (
                "both_none",
                {"timeout_sec": None, "inactivity_timeout_sec": None},
                (None,),
                0,
            ),
        )
    )
    @mock.patch.object(serial, "time", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_send_and_recv_timeout_modes(
        self,
        _name: str,
        kwargs: Mapping[str, Any],
        expected_timeouts: Sequence[float | None],
        expected_monotonic_calls: int,
        mock_socket: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for send_and_recv() across overall/inactivity timeout modes."""
        mock_time.monotonic.side_effect = (10.0, 10.25, 10.5, 10.75)
        mock_ctx = _configure_socket_mock(mock_socket)
        mock_ctx.recv.side_effect = (b"hello\r\n", b"[DONE]\r\n")

        output = self.serial_obj.send_and_recv(
            cmd="echo hello",
            stop_tokens=("[DONE]",),
            **kwargs,
        )

        self.assertEqual(output, "hello\r\n[DONE]\r\n")
        self.assertSequenceEqual(
            mock_ctx.settimeout.call_args_list,
            tuple(mock.call(t) for t in expected_timeouts),
        )
        self.assertEqual(
            mock_time.monotonic.call_count, expected_monotonic_calls
        )

    @mock.patch.object(serial, "time", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_send_and_recv_deadline_expired_after_connect(
        self, mock_socket: mock.Mock, mock_time: mock.Mock
    ) -> None:
        """Test case for send_and_recv() when connect exhausts timeout_sec."""
        mock_time.monotonic.side_effect = (10.0, 12.0)
        mock_ctx = _configure_socket_mock(mock_socket)

        with self.assertRaises(honeydew_errors.HoneydewTimeoutError) as ctx:
            self.serial_obj.send_and_recv(
                cmd="echo hello", timeout_sec=2.0, inactivity_timeout_sec=5.0
            )

        self.assertIn("after 2.0 seconds", str(ctx.exception))
        mock_ctx.settimeout.assert_called_once_with(2.0)
        mock_ctx.connect.assert_called_once_with("socket_path")
        mock_ctx.sendall.assert_not_called()
        mock_ctx.recv.assert_not_called()

    @parameterized.expand(
        (
            ("overall", {"timeout_sec": 0.0}),
            ("inactivity", {"inactivity_timeout_sec": 0.0}),
        )
    )
    @mock.patch.object(decorators, "multiprocessing", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_send_and_recv_non_positive_timeout_fails_fast(
        self,
        _name: str,
        kwargs: Mapping[str, Any],
        mock_socket: mock.Mock,
        mock_multiprocessing: mock.Mock,
    ) -> None:
        """Test case for send_and_recv() failing fast before liveness check."""
        with self.assertRaises(ValueError):
            self.serial_obj.send_and_recv(cmd="echo hello", **kwargs)

        mock_socket.socket.assert_not_called()
        mock_multiprocessing.Process.assert_not_called()

    @parameterized.expand(
        (
            (
                "default_connect",
                "connect",
                {},
                f"after {serial._DEFAULT_SEND_AND_RECV_TIMEOUT_SECS} seconds",
            ),
            (
                "custom_sendall",
                "sendall",
                {"timeout_sec": 3.0},
                "after 3.0 seconds",
            ),
            (
                "unbounded_connect",
                "connect",
                {"timeout_sec": None},
                "Timed out while sending",
            ),
        )
    )
    @mock.patch.object(serial, "time", autospec=True)
    @mock.patch.object(serial, "socket", autospec=True)
    def test_send_and_recv_timeout_error(
        self,
        _name: str,
        failing_method: str,
        kwargs: Mapping[str, Any],
        expected_msg_fragment: str,
        mock_socket: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for send_and_recv() raising HoneydewTimeoutError."""
        mock_time.monotonic.side_effect = (10.0, 10.5)
        mock_ctx = _configure_socket_mock(mock_socket)
        getattr(mock_ctx, failing_method).side_effect = TimeoutError(
            "timed out"
        )

        with self.assertRaises(honeydew_errors.HoneydewTimeoutError) as ctx:
            self.serial_obj.send_and_recv(cmd="echo hello", **kwargs)

        self.assertIsInstance(ctx.exception.__cause__, TimeoutError)
        self.assertIn(expected_msg_fragment, str(ctx.exception))

    @mock.patch.object(
        serial,
        "socket",
        autospec=True,
    )
    def test_send_and_recv_error(self, mock_socket: mock.Mock) -> None:
        """Test case for send_and_recv() raising exception on socket error."""
        mock_socket.socket.side_effect = OSError
        with self.assertRaises(serial_errors.SerialError):
            self.serial_obj.send_and_recv(cmd="echo hello")
        mock_socket.socket.assert_called()

    @mock.patch.object(
        serial,
        "socket",
        autospec=True,
    )
    def test_send_and_recv_recv_error(self, mock_socket: mock.Mock) -> None:
        """Test case for send_and_recv() raising SerialError on recv error."""
        mock_ctx = mock_socket.socket.return_value.__enter__.return_value
        mock_ctx.recv.side_effect = [
            b"partial output",
            OSError("Connection reset"),
        ]

        with self.assertRaises(serial_errors.SerialError):
            self.serial_obj.send_and_recv(cmd="echo hello")
        self.assertEqual(mock_ctx.recv.call_count, 2)

    @mock.patch.object(
        serial._LOGGER,  # pylint: disable=protected-access
        "debug",
        autospec=True,
    )
    @mock.patch.object(
        serial,
        "socket",
        autospec=True,
    )
    def test_send_and_recv_log_output(
        self, mock_socket: mock.Mock, mock_logger_debug: mock.Mock
    ) -> None:
        """Test case for send_and_recv() log_output parameter."""
        mock_ctx = mock_socket.socket.return_value.__enter__.return_value
        mock_ctx.recv.side_effect = [
            b"$ echo hello\r\n",
            b"hello\r\n[DONE]\r\n",
        ]

        # By default log_output is True, so debug log should be emitted.
        output = self.serial_obj.send_and_recv(
            cmd="echo hello",
            stop_tokens=("[DONE]",),
        )
        self.assertEqual(output, "$ echo hello\r\nhello\r\n[DONE]\r\n")
        mock_logger_debug.assert_called_once_with(
            "Received output from serial: %s",
            "$ echo hello\r\nhello\r\n[DONE]\r\n",
        )

        mock_logger_debug.reset_mock()
        mock_ctx.recv.side_effect = [
            b"$ echo hello\r\n",
            b"hello\r\n[DONE]\r\n",
        ]
        # When log_output is False, debug log should not be emitted.
        output = self.serial_obj.send_and_recv(
            cmd="echo hello",
            stop_tokens=("[DONE]",),
            log_output=False,
        )
        self.assertEqual(output, "$ echo hello\r\nhello\r\n[DONE]\r\n")
        mock_logger_debug.assert_not_called()

    def test_set_available_not_supported(self) -> None:
        """Verifies Serial.is_available is always True and set_available raises NotSupportedError."""
        self.assertTrue(self.serial_obj.is_available)
        with self.assertRaises(honeydew_errors.NotSupportedError):
            self.serial_obj.set_available(False)
        with self.assertRaises(honeydew_errors.NotSupportedError):
            self.serial_obj.set_available(True)
        self.assertTrue(self.serial_obj.is_available)
