# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Serial transport interface implementation using unix socket."""

import codecs
import logging
import socket
import time
from collections.abc import Sequence

from honeydew import errors
from honeydew.transports import transport
from honeydew.transports.serial import errors as serial_errors
from honeydew.utils import common, decorators

_LOGGER: logging.Logger = logging.getLogger(__name__)


_CARRIAGE_RETURN: bytes = b"\r\n\r\n"

# Default timeout for `Serial.read()`. Preserves the historical 1-second socket
# timeout while allowing callers to override or disable it.
_DEFAULT_READ_TIMEOUT_SECS = 1.0

# Default overall and inactivity timeouts for `Serial.send_and_recv()`.
_DEFAULT_SEND_AND_RECV_TIMEOUT_SECS = 60.0
_DEFAULT_SEND_AND_RECV_INACTIVITY_TIMEOUT_SECS = 5.0


def _format_timeout_message(action: str, timeout: float | None) -> str:
    if timeout is not None:
        return f"Timed out after {timeout} seconds while {action}"
    return f"Timed out while {action}"


def _remaining_timeout(deadline: float, timeout_message: str) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise errors.HoneydewTimeoutError(timeout_message)
    return remaining


class Serial(transport.Transport):
    """Serial transport interface implementation using unix socket.

    Serial communication with Fuchsia devices is done using Unix Socket in
    Fuchsia infra labs.

    Args:
        device_name: Fuchsia device name.
        socket_path: AF_UNIX socket path associated with the device.
    """

    def __init__(
        self,
        device_name: str,
        socket_path: str,
    ) -> None:
        self._device_name: str = device_name
        self._socket_path: str = socket_path
        self.verify_supported()

    def verify_supported(self) -> None:
        """Verifies that Serial transport is supported by the Fuchsia device."""
        # All Fuchsia devices support Serial transport.

    @property
    def is_available(self) -> bool:
        """Returns True because Serial transport is always available."""
        return True

    def set_available(self, available: bool) -> None:
        """Serial transport runtime availability cannot be changed.

        Serial is used to enable or disable other transports on the target, so
        changing Serial runtime availability is not supported.

        Args:
            available: Unused.

        Raises:
            errors.NotSupportedError: Always raised.
        """
        raise errors.NotSupportedError(
            f"Changing runtime availability of Serial transport on "
            f"'{self._device_name}' is not supported."
        )

    def read(
        self,
        size: int = 512,
        timeout: float | None = _DEFAULT_READ_TIMEOUT_SECS,
    ) -> str:
        """Reads bytes directly from the serial port and decodes them as a utf-8 string.

        This method makes no guarantees around timing of the serial output being read.
        For example, the output of a serial command from `send` is not guaranteed to be
        immediately available in the output of `read`.

        Args:
            size: The number of bytes to read.
            timeout: Maximum time in seconds to wait for the read (including
                connecting to the serial socket). Must be positive and not NaN.
                Defaults to 1.0 second. If None or positive infinity, no time
                limit is applied.

        Returns:
            The bytes decoded into a utf-8 string.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            HoneydewTimeoutError: If reading from the serial port times out.
            SerialError: In case of other failure.
        """
        validated_timeout = common.validate_timeout_arg(timeout=timeout)
        return self._read(size=size, timeout=validated_timeout)

    @decorators.liveness_check
    def _read(self, size: int, timeout: float | None) -> str:
        """Reads bytes from the serial port using a validated timeout."""
        timeout_message = _format_timeout_message(
            f"reading from the serial port of '{self._device_name}'",
            timeout,
        )
        deadline = None if timeout is None else time.monotonic() + timeout

        _LOGGER.debug(
            "Reading %d bytes from the serial port of '%s'",
            size,
            self._device_name,
        )

        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.settimeout(timeout)
                s.connect(self._socket_path)
                if deadline is not None:
                    s.settimeout(_remaining_timeout(deadline, timeout_message))
                return s.recv(size).decode("utf-8", errors="ignore")
        except TimeoutError as e:
            raise errors.HoneydewTimeoutError(timeout_message) from e
        except OSError as e:
            raise serial_errors.SerialError(
                f"Failed to read from the serial port of '{self._device_name}'"
            ) from e

    def send(
        self,
        cmd: str,
        timeout: float | None = None,
    ) -> None:
        """Send command over serial port and immediately returns without any
        further checking if it ran successfully or not.

        Args:
            cmd: Command to run over serial port.
            timeout: Maximum time in seconds to wait for the send (including
                connecting to the serial socket). Must be positive and not NaN.
                If None (default) or positive infinity, no time limit is
                applied.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            HoneydewTimeoutError: If sending over the serial port times out.
            SerialError: In case of other failure.
        """
        validated_timeout = common.validate_timeout_arg(timeout=timeout)
        self._send(cmd=cmd, timeout=validated_timeout)

    @decorators.liveness_check
    def _send(self, cmd: str, timeout: float | None) -> None:
        """Sends a command over the serial port using a validated timeout."""
        timeout_message = _format_timeout_message(
            f"sending '{cmd}' command over the serial port of "
            f"'{self._device_name}'",
            timeout,
        )
        deadline = None if timeout is None else time.monotonic() + timeout

        _LOGGER.info(
            "Sending '%s' command over the serial port of '%s'",
            cmd,
            self._device_name,
        )

        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.settimeout(timeout)
                s.connect(self._socket_path)
                if deadline is not None:
                    s.settimeout(_remaining_timeout(deadline, timeout_message))
                s.sendall(
                    _CARRIAGE_RETURN + cmd.encode("utf-8") + _CARRIAGE_RETURN
                )
        except TimeoutError as e:
            raise errors.HoneydewTimeoutError(timeout_message) from e
        except OSError as e:
            raise serial_errors.SerialError(
                f"Failed to send '{cmd}' command over the serial port of '{self._device_name}'"
            ) from e

    def send_and_recv(
        self,
        cmd: str,
        stop_tokens: Sequence[str] = (),
        timeout_sec: float | None = _DEFAULT_SEND_AND_RECV_TIMEOUT_SECS,
        inactivity_timeout_sec: float
        | None = _DEFAULT_SEND_AND_RECV_INACTIVITY_TIMEOUT_SECS,
        recv_size: int = 4096,
        log_output: bool = True,
    ) -> str:
        """Send command over serial port and read output on the same connection.

        Keeps the unix socket open only during the send and receive window so
        the serial server does not drop unread command bytes on disconnect or
        buffer unrelated console output outside the command window.

        Args:
            cmd: Command to run over serial port.
            stop_tokens: Optional tokens that terminate reading once any token
                appears in the accumulated output. Callers should choose tokens
                that do not appear in `cmd` itself, as the serial console echoes
                the command upon entry.
            timeout_sec: Maximum overall duration in seconds to wait for
                command output (including connecting and sending). Must be
                positive and not NaN. Defaults to 60.0 seconds. If None or
                positive infinity, no overall time limit is applied.
            inactivity_timeout_sec: Inactivity timeout in seconds; reading stops
                if no new data arrives for this duration. Must be positive and
                not NaN. Defaults to 5.0 seconds. If None or positive infinity,
                no inactivity time limit is applied.
            recv_size: Maximum number of bytes to read per recv call.
            log_output: When True, logs the output in DEBUG level. Callers
                may set this to False when expecting particularly large
                or spammy output.

        Returns:
            The accumulated output read from the serial port.

        Raises:
            ValueError: If `timeout_sec` or `inactivity_timeout_sec` is NaN or
                `<= 0`.
            HoneydewTimeoutError: If connecting or sending the command over the
                serial port times out.
            SerialError: In case of other failure.
        """
        overall_timeout = common.validate_timeout_arg(timeout=timeout_sec)
        inactivity_timeout = common.validate_timeout_arg(
            timeout=inactivity_timeout_sec
        )
        return self._send_and_recv(
            cmd=cmd,
            stop_tokens=stop_tokens,
            overall_timeout=overall_timeout,
            inactivity_timeout=inactivity_timeout,
            recv_size=recv_size,
            log_output=log_output,
        )

    @decorators.liveness_check
    def _send_and_recv(
        self,
        cmd: str,
        stop_tokens: Sequence[str],
        overall_timeout: float | None,
        inactivity_timeout: float | None,
        recv_size: int,
        log_output: bool,
    ) -> str:
        """Sends a command and reads serial output using validated timeouts."""
        timeout_message = _format_timeout_message(
            f"sending '{cmd}' command over the serial port of "
            f"'{self._device_name}'",
            overall_timeout,
        )
        overall_deadline = (
            None
            if overall_timeout is None
            else time.monotonic() + overall_timeout
        )

        _LOGGER.info(
            "Sending '%s' command and reading output over the serial port of '%s'",
            cmd,
            self._device_name,
        )

        output = ""
        decoder = codecs.getincrementaldecoder("utf-8")(errors="ignore")

        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.settimeout(overall_timeout)
                s.connect(self._socket_path)
                if overall_deadline is not None:
                    s.settimeout(
                        _remaining_timeout(overall_deadline, timeout_message)
                    )
                s.sendall(
                    _CARRIAGE_RETURN + cmd.encode("utf-8") + _CARRIAGE_RETURN
                )

                if overall_deadline is None and inactivity_timeout is not None:
                    s.settimeout(inactivity_timeout)
                while True:
                    if overall_deadline is not None:
                        remaining_overall = overall_deadline - time.monotonic()
                        if remaining_overall <= 0:
                            break
                        # Time out if inactive for inactivity_timeout_sec, or if
                        # overall deadline is reached.
                        s.settimeout(
                            remaining_overall
                            if inactivity_timeout is None
                            else min(inactivity_timeout, remaining_overall)
                        )
                    try:
                        chunk_bytes = s.recv(recv_size)
                    except TimeoutError:
                        break

                    if not chunk_bytes:
                        break

                    output += decoder.decode(chunk_bytes)
                    if stop_tokens and any(
                        token in output for token in stop_tokens
                    ):
                        break
                output += decoder.decode(b"", final=True)
        except TimeoutError as e:
            raise errors.HoneydewTimeoutError(timeout_message) from e
        except OSError as e:
            raise serial_errors.SerialError(
                f"Failed to send '{cmd}' command over the serial port of '{self._device_name}'"
            ) from e

        if log_output:
            _LOGGER.debug("Received output from serial: %s", output)

        return output
