# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""nRF52840 OpenThread CLI device controller over USB serial."""

from __future__ import annotations

import logging
import re
import time

import serial
from honeydew.affordances.connectivity.thread.errors import (
    HoneydewThreadError,
    ThreadCommandError,
)
from honeydew.affordances.connectivity.thread.types import ThreadRole
from honeydew.affordances.connectivity.thread.utils import ot_cli
from honeydew.utils import serial_utils

_LOGGER: logging.Logger = logging.getLogger(__name__)

_DEFAULT_BAUDRATE = serial_utils.DEFAULT_BAUDRATE
_DEFAULT_TIMEOUT_SEC = 10.0
# Strips VT100/ANSI escape sequences (e.g. color codes and line-erase codes)
# that Zephyr/nRF Connect SDK shells emit on the raw serial wire. Terminal
# emulators such as picocom hide these automatically, while pyserial returns
# the raw bytes.
_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-9;?]*[a-zA-Z]")


class Nrf52840Device:
    """Controller for an nRF52840 OpenThread CLI dongle over USB serial."""

    def __init__(
        self,
        serial_port: str,
        baudrate: int = _DEFAULT_BAUDRATE,
        timeout: float = _DEFAULT_TIMEOUT_SEC,
        serial_conn: serial.Serial | None = None,
    ) -> None:
        """Initializes an nRF52840 OpenThread CLI serial controller.

        Args:
            serial_port: Path to the USB serial device node (e.g.
                `"/dev/ttyACM0"` or `"/dev/serial/by-id/..."`).
            baudrate: UART baud rate in bits per second. Defaults to
                `_DEFAULT_BAUDRATE` (115200).
            timeout: Default command and write timeout in seconds.
                Defaults to `_DEFAULT_TIMEOUT_SEC` (10.0s).
            serial_conn: Optional pre-opened `serial.Serial` connection
                (primarily for injecting a mock in unit tests). When `None`,
                opens a `serial.Serial` connection to `serial_port`.
        """
        self.serial_port: str = serial_port
        self.baudrate: int = baudrate
        self.timeout: float = timeout
        self._use_ot_prefix: bool = False
        self._serial: serial.Serial = (
            serial_conn
            if serial_conn is not None
            else serial_utils.open_serial(
                port=serial_port,
                baudrate=baudrate,
                timeout=serial_utils.DEFAULT_READ_TIMEOUT_SEC,
                write_timeout=timeout,
            )
        )

    def close(self) -> None:
        """Closes the underlying serial connection."""
        if self._serial.is_open:
            self._serial.close()

    def send_ot_cli_command(
        self, command: str, timeout: float | None = None
    ) -> str:
        """Executes an OpenThread CLI command over serial and returns parsed output."""
        cmd_stripped = command.strip()
        wire_cmd = (
            f"ot {cmd_stripped}"
            if self._use_ot_prefix and not cmd_stripped.startswith("ot ")
            else cmd_stripped
        )
        cmd_timeout = timeout if timeout is not None else self.timeout
        _LOGGER.debug(
            "Sending OT CLI command on %s: %s", self.serial_port, wire_cmd
        )

        try:
            self._serial.reset_input_buffer()
            self._serial.write(f"{wire_cmd}\r\n".encode("utf-8"))
            self._serial.flush()
        except serial_utils.SERIAL_ERRORS as err:
            raise HoneydewThreadError(
                f"Failed to write OT CLI command '{wire_cmd}' on {self.serial_port}: {err}"
            ) from err

        lines: list[str] = []
        deadline = time.monotonic() + cmd_timeout
        while time.monotonic() < deadline:
            try:
                # Unblocks immediately on '\n', or returns b"" after
                # DEFAULT_READ_TIMEOUT_SEC (0.2s) when idle so the loop can
                # re-check `deadline` without busy-waiting.
                raw_line = self._serial.readline()
            except serial_utils.SERIAL_ERRORS as err:
                raise HoneydewThreadError(
                    f"Failed reading serial output for '{wire_cmd}' on {self.serial_port}: {err}"
                ) from err

            if not raw_line:
                continue

            line = (
                _ANSI_ESCAPE_RE.sub(
                    "", raw_line.decode("utf-8", errors="replace")
                )
                .strip("\r\n")
                .strip()
            )
            if not line:
                continue

            # Strip shell prompts across supported nRF52840 firmware builds:
            # stock Zephyr/nRF Connect SDK uses `uart:~$` by default (though
            # some builds configure an empty prompt), while bare upstream
            # OpenThread `ot-cli-ftd` firmware emits `>`.
            if line.startswith("uart:~$"):
                line = line[len("uart:~$") :].strip()
            while line.startswith(">"):
                line = line[1:].strip()
            if not line:
                continue

            if not lines and line in (cmd_stripped, wire_cmd):
                continue

            if not self._use_ot_prefix and line.endswith(": command not found"):
                _LOGGER.info(
                    "Detected Zephyr shell on %s; switching to 'ot ' command prefix",
                    self.serial_port,
                )
                self._use_ot_prefix = True
                # Reuse the caller's remaining timeout budget instead of
                # starting a fresh full timeout, and avoid transmitting a retry
                # once the deadline has already expired.
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    lines.append(line)
                    break
                return self.send_ot_cli_command(command, timeout=remaining)

            lines.append(line)
            if line == "Done" or line.startswith("Error "):
                return "\n".join(
                    ot_cli.parse_response(cmd_stripped, "\n".join(lines))
                )

        raise HoneydewThreadError(
            f"Timed out after {cmd_timeout}s waiting for 'Done' on {self.serial_port} "
            f"for command '{wire_cmd}'. Partial output:\n" + "\n".join(lines)
        )

    def get_role(self) -> ThreadRole:
        """Returns the current Thread role of the nRF52840 node."""
        output = self.send_ot_cli_command("state")
        return ot_cli.parse_role("state", output)

    def set_active_dataset_tlvs(self, dataset_tlvs_hex: str) -> None:
        """Sets the active Operational Dataset from hex-encoded TLVs."""
        self.send_ot_cli_command(
            f"dataset set active {dataset_tlvs_hex.strip()}"
        )

    def join_network(self, dataset_tlvs_hex: str) -> None:
        """Configures the active dataset and starts Thread operation."""
        self.set_active_dataset_tlvs(dataset_tlvs_hex)
        self.send_ot_cli_command("ifconfig up")
        self.send_ot_cli_command("thread start")

    def leave_network(self) -> None:
        """Stops Thread operation, brings down interface, and clears dataset."""
        for cmd in ("thread stop", "ifconfig down", "dataset clear"):
            try:
                self.send_ot_cli_command(cmd)
            except ThreadCommandError:
                pass
