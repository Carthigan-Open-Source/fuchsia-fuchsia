# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Utility module for POSIX serial port communication via pyserial."""

import termios

import serial

# On POSIX (Windows is not supported yet), pyserial invokes
# termios.tcdrain/tcflush/tcsetattr directly without wrapping failures, and
# termios.error does not inherit from OSError.
SERIAL_ERRORS = (
    serial.SerialException,
    OSError,
    termios.error,
)

DEFAULT_BAUDRATE = 115200
# Per-read timeout for pyserial's select()-backed reads. Data returns
# immediately when available; when idle, reads unblock after 200ms so callers
# can re-check their per-operation deadline without busy-waiting.
DEFAULT_READ_TIMEOUT_SEC = 0.2


def open_serial(
    port: str,
    baudrate: int = DEFAULT_BAUDRATE,
    timeout: float | None = DEFAULT_READ_TIMEOUT_SEC,
    write_timeout: float | None = None,
) -> serial.Serial:
    """Opens a pyserial connection to a POSIX serial device node.

    Args:
        port: Non-empty path to the serial device node (e.g. `"/dev/ttyACM0"` or
            `"/dev/serial/by-id/..."`).
        baudrate: Positive UART baud rate in bits per second.
        timeout: Per-read timeout in seconds, or `None` for blocking reads.
        write_timeout: Per-write timeout in seconds, or `None` for blocking
            writes.

    Returns:
        An open `serial.Serial` instance.

    Raises:
        SERIAL_ERRORS: If opening or configuring the serial port fails.
    """
    if not port.strip():
        raise ValueError("Serial port path must be a non-empty string.")
    if baudrate <= 0:
        raise ValueError(f"Serial baudrate must be positive, got {baudrate}.")
    return serial.Serial(
        port=port,
        baudrate=baudrate,
        timeout=timeout,
        write_timeout=write_timeout,
    )
