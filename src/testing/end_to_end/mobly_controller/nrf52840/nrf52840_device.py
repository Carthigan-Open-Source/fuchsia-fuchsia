# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""nRF52840 OpenThread CLI device controller over USB serial."""

from __future__ import annotations

import dataclasses
import enum
import ipaddress
import logging
import re
import time
from collections.abc import Sequence

import serial
from honeydew.affordances.connectivity.thread.errors import (
    ThreadCommandError,
    ThreadError,
)
from honeydew.affordances.connectivity.thread.types import ThreadRole
from honeydew.affordances.connectivity.thread.utils import ot_cli
from honeydew.utils import serial_utils

_FACTORY_RESET_POLL_ERRORS: tuple[type[Exception], ...] = (
    ThreadError,
    *serial_utils.SERIAL_ERRORS,
)

_LOGGER: logging.Logger = logging.getLogger(__name__)

DEFAULT_BAUDRATE: int = serial_utils.DEFAULT_BAUDRATE
DEFAULT_TIMEOUT_SEC: float = 10.0
_FACTORY_RESET_TIMEOUT_SEC = 15.0
_FACTORY_RESET_SETTLE_SEC = 0.5
_FACTORY_RESET_RETRY_DELAY_SEC = 0.25
_FACTORY_RESET_PROBE_TIMEOUT_SEC = 2.0
# Strips VT100/ANSI escape sequences (e.g. color codes and line-erase codes)
# that Zephyr/nRF Connect SDK shells emit on the raw serial wire. Terminal
# emulators such as picocom hide these automatically, while pyserial returns
# the raw bytes.
_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-9;?]*[a-zA-Z]")
_PING_STATS_RE = re.compile(
    r"(?P<tx>\d+)\s+packets\s+transmitted,\s+(?P<rx>\d+)\s+packets\s+received\."
)


class ThreadDeviceMode(enum.StrEnum):
    """OpenThread CLI `mode` flags for `Nrf52840Device`."""

    MED = "rn"  # Rx-on-when-idle Minimal End Device (full netdata; CHILD).
    SED = "-"  # Sleepy End Device (rx-off-when-idle, stable netdata; CHILD).
    FTD = "rdn"  # Full Thread Device / REED (may upgrade to ROUTER).
    # FED (`mode rdn` + `routereligible disable`) and SSED (`mode -` + `csl
    # period`) require extra CLI commands beyond `mode`; add them later if a
    # test actually needs them.


@dataclasses.dataclass(frozen=True)
class PingResult:
    """Parsed packet counts from the OpenThread `ping` command.

    Only `transmitted` and `received` are exposed today; other OpenThread
    summary fields (such as packet loss percentage and min/avg/max RTT in ms)
    can be parsed and added here if future tests need them.
    """

    transmitted: int
    received: int


def _parse_ipaddrs(
    command: str, raw_output: str
) -> Sequence[ipaddress.IPv6Address]:
    """Parses `ipaddr` output into IPv6 addresses."""
    lines = ot_cli.parse_response(command, raw_output)
    addrs: list[ipaddress.IPv6Address] = []
    for line in lines:
        token = line.strip().split()[0]
        try:
            addr = ipaddress.IPv6Address(token)
        except ValueError:
            continue
        addrs.append(addr)
    return tuple(addrs)


def _parse_ping(command: str, raw_output: str) -> PingResult:
    """Parses `ping` output into a `PingResult` structure."""
    lines = ot_cli.parse_response(command, raw_output)
    for line in reversed(lines):
        if (match := _PING_STATS_RE.search(line)) is not None:
            return PingResult(
                transmitted=int(match.group("tx")),
                received=int(match.group("rx")),
            )

    raise ThreadError(
        f"Failed to parse ping statistics from '{command}': {raw_output!r}"
    )


class Nrf52840Device:
    """Controller for an nRF52840 OpenThread CLI dongle over USB serial."""

    def __init__(
        self,
        serial_port: str,
        baudrate: int = DEFAULT_BAUDRATE,
        timeout: float = DEFAULT_TIMEOUT_SEC,
        serial_conn: serial.Serial | None = None,
    ) -> None:
        """Initializes an nRF52840 OpenThread CLI serial controller.

        Args:
            serial_port: Path to the USB serial device node (e.g.
                `"/dev/ttyACM0"` or `"/dev/serial/by-id/..."`).
            baudrate: UART baud rate in bits per second. Defaults to
                `DEFAULT_BAUDRATE` (115200).
            timeout: Default command and write timeout in seconds.
                Defaults to `DEFAULT_TIMEOUT_SEC` (10.0s).
            serial_conn: Optional pre-opened `serial.Serial` connection
                (primarily for injecting a mock in unit tests). When `None`,
                opens a `serial.Serial` connection to `serial_port`.
        """
        self.serial_port: str = serial_port
        self.baudrate: int = baudrate
        self.timeout: float = timeout
        # None until the first unprefixed CLI round-trip determines whether
        # this firmware is a Zephyr shell (True, requiring an `ot ` prefix) or
        # bare OpenThread CLI (False).
        self._use_ot_prefix: bool | None = None
        self._serial: serial.Serial = (
            serial_conn if serial_conn is not None else self._open_serial()
        )

    def _open_serial(self) -> serial.Serial:
        """Opens a new `serial.Serial` connection to `self.serial_port`."""
        return serial_utils.open_serial(
            port=self.serial_port,
            baudrate=self.baudrate,
            timeout=serial_utils.DEFAULT_READ_TIMEOUT_SEC,
            write_timeout=self.timeout,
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
            if self._use_ot_prefix is True
            and not cmd_stripped.startswith("ot ")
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
            raise ThreadError(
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
                raise ThreadError(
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

            if self._use_ot_prefix is not True and line.endswith(
                ": command not found"
            ):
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
                if self._use_ot_prefix is None and not cmd_stripped.startswith(
                    "ot "
                ):
                    self._use_ot_prefix = False
                return "\n".join(
                    ot_cli.parse_response(cmd_stripped, "\n".join(lines))
                )

        raise ThreadError(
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

    def join_network(
        self,
        dataset_tlvs_hex: str,
        *,
        mode: ThreadDeviceMode = ThreadDeviceMode.MED,
    ) -> None:
        """Configures the active dataset, device mode, and starts Thread.

        Args:
            dataset_tlvs_hex: Hex-encoded active Operational Dataset TLVs.
            mode: OpenThread device mode flags passed to `mode <flags>`.
                Defaults to `ThreadDeviceMode.MED` (`rn`), which stays a
                `CHILD` on both FTD and MTD firmware. Use
                `ThreadDeviceMode.SED` (`-`) for a Sleepy End Device (also stays
                `CHILD`), or `ThreadDeviceMode.FTD` (`rdn`) to allow router
                promotion on FTD firmware (raises `ThreadCommandError` on
                MTD-only firmware).
        """
        self.set_active_dataset_tlvs(dataset_tlvs_hex)
        self.send_ot_cli_command(f"mode {mode.value}")
        self.send_ot_cli_command("ifconfig up")
        self.send_ot_cli_command("thread start")

    def leave_network(self) -> None:
        """Stops Thread operation, brings down interface, and clears dataset."""
        for cmd in ("thread stop", "ifconfig down", "dataset clear"):
            try:
                self.send_ot_cli_command(cmd)
            except ThreadCommandError:
                pass

    def factory_reset(
        self, timeout: float = _FACTORY_RESET_TIMEOUT_SEC
    ) -> None:
        """Wipes all persistent OpenThread settings and reboots the nRF52840.

        Sends `factoryreset` (or `ot factoryreset` on Zephyr shells), which
        clears all non-volatile flash settings (active/pending datasets, keys,
        network info) and triggers a full MCU reboot (`otPlatReset`), resetting
        all RAM state (UDP sockets, SRP client, mode, filters, addresses).
        Closes and reopens the serial port to handle USB CDC-ACM re-enumeration
        and waits until the CLI responds in the `disabled` state.

        Args:
            timeout: Maximum time in seconds to wait for the device to reboot
                and return to the `disabled` state. Defaults to
                `_FACTORY_RESET_TIMEOUT_SEC` (15.0s).

        Raises:
            ThreadError: If the device cannot be contacted before reset
                or fails to reconnect in the `disabled` state before `timeout`.
        """
        deadline = time.monotonic() + timeout
        if deadline - time.monotonic() <= 0:
            raise ThreadError(
                f"Timed out after {timeout}s before starting factoryreset on {self.serial_port}"
            )
        if not self._serial.is_open:
            try:
                self._serial = self._open_serial()
            except serial_utils.SERIAL_ERRORS as err:
                raise ThreadError(
                    f"Failed to reopen {self.serial_port} before factoryreset: {err}"
                ) from err

        # On first contact (`_use_ot_prefix is None`), probe `state` to detect
        # whether the firmware requires the Zephyr shell `ot ` prefix before
        # sending `factoryreset` directly below (otherwise a Zephyr shell would
        # reject bare `factoryreset` with "command not found" and skip the
        # reset). Ignore `ThreadCommandError` (e.g. `Error 13: InvalidState` if
        # left in `diag` mode), since prefix detection has already completed.
        # Once detected, skip the probe on subsequent resets so `factoryreset`
        # can still preempt a pending async CLI command (such as `ping` or
        # `scan`).
        if self._use_ot_prefix is None:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise ThreadError(
                    f"Timed out after {timeout}s before probing {self.serial_port} "
                    f"for factoryreset"
                )
            try:
                self.send_ot_cli_command(
                    "state", timeout=min(self.timeout, remaining)
                )
            except ThreadCommandError:
                pass

        if deadline - time.monotonic() <= 0:
            raise ThreadError(
                f"Timed out after {timeout}s before writing factoryreset on {self.serial_port}"
            )

        # Write directly instead of calling send_ot_cli_command(): `factoryreset`
        # reboots the MCU immediately without printing `Done` and drops the USB
        # CDC-ACM link, so waiting for a CLI terminator would always fail.
        wire_cmd = (
            "ot factoryreset" if self._use_ot_prefix is True else "factoryreset"
        )
        _LOGGER.info(
            "Factory-resetting nRF52840 on %s via '%s'",
            self.serial_port,
            wire_cmd,
        )
        try:
            self._serial.reset_input_buffer()
            self._serial.write(f"{wire_cmd}\r\n".encode("utf-8"))
        except serial_utils.SERIAL_ERRORS as err:
            self.close()
            raise ThreadError(
                f"Failed to write '{wire_cmd}' on {self.serial_port}: {err}"
            ) from err
        try:
            self._serial.flush()
        except serial_utils.SERIAL_ERRORS as err:
            # On native USB CDC-ACM dongles, the MCU can reset and drop the USB
            # link while flushing; proceed to close and wait for re-enumeration.
            _LOGGER.debug(
                "Serial error while flushing '%s' on %s (expected on USB reset): %s",
                wire_cmd,
                self.serial_port,
                err,
            )

        self.close()
        # Allow USB CDC-ACM disconnect/reboot to begin before polling so we do
        # not accidentally reopen the pre-reset port handle.
        settle = min(
            _FACTORY_RESET_SETTLE_SEC, max(0.0, deadline - time.monotonic())
        )
        if settle > 0:
            time.sleep(settle)

        last_err: Exception | None = None
        while (remaining := deadline - time.monotonic()) > 0:
            opened = False
            ready = False
            try:
                self._serial = self._open_serial()
                opened = True
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                output = self.send_ot_cli_command(
                    "state",
                    timeout=min(_FACTORY_RESET_PROBE_TIMEOUT_SEC, remaining),
                )
                role = ot_cli.parse_role("state", output)
                # After a factory reset wipes the persistent dataset and reboots
                # the MCU, OpenThread boots into `disabled` (network interface
                # down, no active Thread role). Requiring `DISABLED` confirms we
                # are talking to the freshly reset stack rather than a stale
                # pre-reset handle or a node that failed to clear its dataset.
                if role == ThreadRole.DISABLED:
                    ready = True
                    return
                last_err = ThreadError(
                    f"Expected 'disabled' role after factoryreset on "
                    f"{self.serial_port}, got {role}"
                )
            except _FACTORY_RESET_POLL_ERRORS as err:
                last_err = err
            finally:
                if opened and not ready:
                    self.close()

            sleep_sec = min(
                _FACTORY_RESET_RETRY_DELAY_SEC,
                deadline - time.monotonic(),
            )
            if sleep_sec <= 0:
                break
            time.sleep(sleep_sec)

        raise ThreadError(
            f"Timed out after {timeout}s waiting for {self.serial_port} to "
            f"reconnect in 'disabled' state after factoryreset"
        ) from last_err

    def get_ipaddrs(self) -> Sequence[ipaddress.IPv6Address]:
        """Returns all IPv6 addresses assigned to the nRF52840 Thread interface."""
        output = self.send_ot_cli_command("ipaddr")
        return _parse_ipaddrs("ipaddr", output)

    def _query_single_ipv6(self, command: str) -> ipaddress.IPv6Address | None:
        """Queries a single IPv6 address CLI command, returning None on CLI error."""
        try:
            output = self.send_ot_cli_command(command)
        except ThreadCommandError:
            return None
        addrs = _parse_ipaddrs(command, output)
        if len(addrs) == 1:
            return addrs[0]
        if len(addrs) > 1:
            raise ThreadError(
                f"Expected a single IPv6 address from '{command}' on "
                f"{self.serial_port}, got {len(addrs)}: {addrs!r}"
            )
        if output.strip():
            raise ThreadError(
                f"Malformed IPv6 address output from '{command}' on "
                f"{self.serial_port}: {output!r}"
            )
        return None

    def get_omr_addresses(
        self, omr_prefix: ipaddress.IPv6Network | None = None
    ) -> Sequence[ipaddress.IPv6Address]:
        """Returns global/ULA Off-Mesh-Routable (OMR) IPv6 addresses on the node."""
        addrs = self.get_ipaddrs()
        mleid = self._query_single_ipv6("ipaddr mleid")
        mesh_local_net = (
            ipaddress.IPv6Network(f"{mleid}/64", strict=False)
            if mleid is not None
            else None
        )
        rloc = self._query_single_ipv6("ipaddr rloc")
        if mesh_local_net is None and rloc is not None:
            mesh_local_net = ipaddress.IPv6Network(f"{rloc}/64", strict=False)
        if omr_prefix is None and mesh_local_net is None:
            # Without an explicit OMR prefix or a known Mesh-Local /64, we
            # cannot reliably distinguish Mesh-Local ULAs from OMR addresses.
            return ()

        omr_addrs: list[ipaddress.IPv6Address] = []
        for addr in addrs:
            if addr.is_link_local or addr.is_multicast or addr.is_loopback:
                continue
            if mesh_local_net is not None and addr in mesh_local_net:
                continue
            if rloc is not None and addr == rloc:
                continue
            if omr_prefix is not None and addr not in omr_prefix:
                continue
            omr_addrs.append(addr)
        return tuple(omr_addrs)

    def ping(
        self,
        target_ip: ipaddress.IPv6Address,
        size: int = 64,
        count: int = 1,
        interval: float = 1.0,
        timeout: float = 3.0,
    ) -> PingResult:
        """Sends ICMPv6 Echo Requests from the nRF52840 using OpenThread CLI `ping`.

        Args:
            target_ip: Destination IPv6 address.
            size: Non-negative ICMPv6 payload size in bytes.
            count: Number of echo requests to send (must be >= 1).
            interval: Positive interval between requests in seconds.
            timeout: Positive reply timeout in seconds.

        Returns:
            Parsed `PingResult` statistics.

        Raises:
            ValueError: If `target_ip` has a scope ID or numeric parameters are
                out of range.
            ThreadCommandError: If the CLI reports a command error.
            ThreadError: If the CLI output cannot be parsed or times out.
        """
        if target_ip.scope_id is not None:
            raise ValueError(
                f"ping target_ip must not include a scope ID: {target_ip!r}"
            )
        if size < 0:
            raise ValueError(f"ping size must be non-negative, got {size}")
        if count < 1:
            raise ValueError(f"ping count must be >= 1, got {count}")
        if interval <= 0:
            raise ValueError(f"ping interval must be > 0, got {interval}")
        if timeout <= 0:
            raise ValueError(f"ping timeout must be > 0, got {timeout}")
        cmd = f"ping {target_ip} {size} {count} {interval} 64 {timeout}"
        wait_timeout = max(self.timeout, (count - 1) * interval + timeout + 5.0)
        output = self.send_ot_cli_command(cmd, timeout=wait_timeout)
        return _parse_ping(cmd, output)
