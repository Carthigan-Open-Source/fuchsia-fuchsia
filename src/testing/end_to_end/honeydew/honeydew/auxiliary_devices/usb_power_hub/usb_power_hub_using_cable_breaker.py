# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""UsbPowerHub auxiliary device implementation using device-side cable-breaker."""

import logging
import os
import signal
import subprocess
import time
from typing import Any

from honeydew import errors
from honeydew.auxiliary_devices.usb_power_hub import (
    errors as usb_power_hub_errors,
)
from honeydew.auxiliary_devices.usb_power_hub import (
    usb_power_hub,
)
from honeydew.transports.ffx import ffx as ffx_transport
from honeydew.transports.serial import serial as serial_transport
from honeydew.typing import custom_types

_LOGGER: logging.Logger = logging.getLogger(__name__)

_USB_CLI_CABLE_BREAKER_OFF_CMD: str = "usb-cli cable-breaker"
_USB_CLI_CABLE_BREAKER_ON_CMD: str = "usb-cli cable-breaker --reconnect"
# LINT.IfChange(usb_cli_done_token)
_USB_CLI_DONE_TOKEN: str = "[usb-cli:DONE]"
# LINT.ThenChange(//src/devices/usb/bin/usb-cli/src/main.rs:usb_cli_done_token)
# LINT.IfChange(usb_cli_breaking_banner)
_USB_CLI_BREAKING_BANNER: str = "Breaking Type-C cable connection"
# LINT.ThenChange(//src/devices/usb/bin/usb-cli/src/main.rs:usb_cli_breaking_banner)
# LINT.IfChange(fdomain_connection_lost_token)
_FFX_CONNECTION_LOST_TOKEN: str = "Connection to the device has been lost"
# LINT.ThenChange(//src/lib/fdomain/client/src/lib.rs:fdomain_connection_lost_token)
_USB_CLI_ERROR_TOKENS: tuple[str, ...] = (
    "usb-cli error:",
    "Unrecognized argument:",
    "not found",
)
_USB_CLI_STOP_TOKENS: tuple[str, ...] = (
    _USB_CLI_DONE_TOKEN,
    *_USB_CLI_ERROR_TOKENS,
)
_USB_CLI_TIMEOUT_SECS: float = 10.0

# Over IP / CDC Ethernet, breaking USB severs the link without sending a TCP
# FIN/RST, so `ffx target shell` stays blocked on the half-open socket until
# killed. Wait up to `_FFX_ERROR_WINDOW_SECS` to catch fast `usb-cli` startup
# errors, then kill/reap the hung process group within
# `_FFX_CLEANUP_TIMEOUT_SECS`.
_FFX_ERROR_WINDOW_SECS: float = 3.0
_FFX_CLEANUP_TIMEOUT_SECS: float = 1.0
# Disable SSH ControlMaster when running `cable-breaker` over FFX:
# (1) a prior USB disconnect may leave a stale/half-open ControlMaster socket
# that blocks `ffx target shell` for ~20s until OpenSSH keepalives expire,
# preventing `usb-cli` from ever running within `_FFX_ERROR_WINDOW_SECS`;
# (2) severing USB over a shared ControlMaster would poison that socket for
# subsequent FFX commands. Short connect timeout / single attempt ensure an
# unreachable target fails fast with an explicit SSH error.
_FFX_CABLE_BREAKER_CONFIG_OVERRIDES: dict[str, Any] = {
    "ssh.controlmaster.mode": "none",
    "ssh.connect_timeout": 2,
    "ssh.connection_attempts": 1,
}
# Minimum `power_off_for()` duration enforced for IP / CDC-Ether FFX targets:
# `power_off_for()` only returns after restoring USB power, so callers never
# run `wait_for_offline()` while it is disconnected. It therefore only needs
# `_FFX_ERROR_WINDOW_SECS + _FFX_CLEANUP_TIMEOUT_SECS` (4.0s) so FFX half-open
# socket handling finishes before the device wakes up.
_MIN_CDC_ETHER_POWER_OFF_FOR_DURATION_SECS: float = (
    _FFX_ERROR_WINDOW_SECS + _FFX_CLEANUP_TIMEOUT_SECS
)

# Minimum `reconnect_duration_sec` enforced for `power_off()` on IP / CDC-Ether
# FFX targets: unlike `power_off_for()`, `power_off()` returns while USB is
# still off so callers (such as `USB.disconnect()`) can run
# `wait_for_offline()` before restoring power:
#   3.0s (_FFX_ERROR_WINDOW_SECS)
# + 1.0s (_FFX_CLEANUP_TIMEOUT_SECS worst-case reap)
# + ~2.0s (`wait_for_offline()`, e.g. `ffx target wait --down`)
# + 2.0s (safety margin)
# = 8s so the wake alarm does not reconnect USB before `wait_for_offline()`
# observes the target go down.
#
# USB CID targets (`UsbAddress`) are excluded from both minimums because
# tearing down USB causes the host USB driver to close the vsock stream within
# milliseconds instead of hanging on a half-open TCP socket.
_MIN_CDC_ETHER_RECONNECT_DURATION_SECS: int = 8


def _decode_output(output: str | bytes | None) -> str:
    """Normalizes Popen or TimeoutExpired output to a string."""
    if output is None:
        return ""
    if isinstance(output, bytes):
        return output.decode("utf-8", errors="replace")
    return output


def _format_duration_arg(duration: float) -> str:
    """Formats a positive duration in seconds for `usb-cli --duration`."""
    nanos: int = round(duration * 1_000_000_000)
    if nanos <= 0:
        raise usb_power_hub_errors.UsbPowerHubError(
            f"Invalid disconnect duration '{duration}': too small for usb-cli."
        )
    if nanos % 1_000_000_000 == 0:
        return f"{nanos // 1_000_000_000}s"
    if nanos % 1_000_000 == 0:
        return f"{nanos // 1_000_000}ms"
    if nanos % 1_000 == 0:
        return f"{nanos // 1_000}us"
    return f"{nanos}ns"


class UsbPowerHubUsingCableBreaker(usb_power_hub.UsbPowerHub):
    """UsbPowerHub implementation using on-device `usb-cli cable-breaker`.

    When `serial` is provided, runs `usb-cli cable-breaker` and
    `usb-cli cable-breaker --reconnect` over serial so USB stays disconnected
    deterministically until `power_on()` is called.

    When `serial` is `None`, falls back to FFX (`ffx target shell usb-cli
    cable-breaker --duration <N>s`). Because severing the USB connection also
    severs USB-backed FFX links, `power_off()` schedules an on-device wake alarm
    using `reconnect_duration_sec` and `power_on()` sleeps until that reconnect
    deadline has elapsed.

    Args:
        device_name: Device name returned by `ffx target list`.
        serial: Optional Serial transport used to run `usb-cli` on the device.
        ffx: Optional FFX transport used as fallback when `serial` is `None`.
        reconnect_duration_sec: Optional positive duration in seconds passed to
            `usb-cli cable-breaker --duration <N>s` when `power_off()` falls
            back to FFX. Required when calling `power_off()` with `serial=None`
            (must be at least 8 seconds on IP / CDC-Ether targets, with 10+
            recommended); optional when `serial` is provided or when only
            `power_off_for(duration)` is used.
    """

    def __init__(
        self,
        device_name: str,
        serial: serial_transport.Serial | None = None,
        ffx: ffx_transport.FFX | None = None,
        reconnect_duration_sec: int | None = None,
    ) -> None:
        super().__init__()
        if reconnect_duration_sec is not None and (
            isinstance(reconnect_duration_sec, bool)
            or not isinstance(reconnect_duration_sec, int)
            or reconnect_duration_sec <= 0
        ):
            raise usb_power_hub_errors.UsbPowerHubError(
                f"Invalid reconnect_duration_sec '{reconnect_duration_sec}': "
                "expected a positive integer."
            )
        if serial is None and ffx is None:
            raise usb_power_hub_errors.UsbPowerHubError(
                f"Cannot configure cable-breaker USB power hub for "
                f"'{device_name}': either serial or ffx transport must be "
                "provided."
            )

        self._name: str = device_name
        self._serial: serial_transport.Serial | None = serial
        self._ffx: ffx_transport.FFX | None = ffx
        self._reconnect_duration_sec: int | None = reconnect_duration_sec
        self._reconnect_deadline: float | None = None

        if self._serial is None and self._reconnect_duration_sec is not None:
            self._validate_ffx_reconnect_duration()

    def power_off(self) -> None:
        """Breaks the USB-C connection via `usb-cli cable-breaker`.

        Uses serial if available, otherwise falls back to FFX with
        `--duration <reconnect_duration_sec>s`.

        Raises:
            UsbPowerHubError: In case of failure.
        """
        _LOGGER.info(
            "Powering off usb for %s using cable-breaker...", self._name
        )
        if self._serial is not None:
            self._run_over_serial(command=_USB_CLI_CABLE_BREAKER_OFF_CMD)
        else:
            self._power_off_over_ffx()
        _LOGGER.info(
            "Successfully powered off usb for %s using cable-breaker...",
            self._name,
        )

    def power_on(self) -> None:
        """Restores the USB-C connection.

        Runs `usb-cli cable-breaker --reconnect` when serial is available.
        When using FFX fallback, waits until the `--duration` wake-alarm
        deadline scheduled by `power_off()` has elapsed.

        Raises:
            UsbPowerHubError: In case of failure.
        """
        _LOGGER.info(
            "Powering on usb for %s using cable-breaker...", self._name
        )
        if self._serial is not None:
            self._run_over_serial(command=_USB_CLI_CABLE_BREAKER_ON_CMD)
        else:
            self._power_on_over_ffx()
        _LOGGER.info(
            "Successfully powered on usb for %s using cable-breaker...",
            self._name,
        )

    def power_off_for(self, duration: float) -> None:
        """Breaks the USB-C connection for `duration` seconds and restores it.

        When `serial` is available, runs
        `usb-cli cable-breaker --duration <N> --wait` over serial so the device
        waits for the wake alarm to restore USB before returning. When `serial`
        is `None`, falls back to triggering `--duration <N>` over FFX and
        waiting on the host until the deadline elapses.

        Args:
            duration: Positive duration in seconds to keep USB disconnected.

        Raises:
            UsbPowerHubError: If `duration` is invalid or the command fails.
        """
        usb_power_hub.validate_power_off_duration(duration)
        duration_arg: str = _format_duration_arg(duration)
        _LOGGER.info(
            "Powering off usb for %s for %s using cable-breaker...",
            self._name,
            duration_arg,
        )
        if self._serial is not None:
            self._run_over_serial(
                command=(
                    f"{_USB_CLI_CABLE_BREAKER_OFF_CMD} "
                    f"--duration {duration_arg} --wait"
                ),
                timeout_sec=duration + _USB_CLI_TIMEOUT_SECS,
            )
        else:
            self._power_off_over_ffx(duration=duration)
            self._power_on_over_ffx()
        _LOGGER.info(
            "Successfully powered off and restored usb for %s...",
            self._name,
        )

    def _run_over_serial(
        self,
        command: str,
        timeout_sec: float = _USB_CLI_TIMEOUT_SECS,
    ) -> None:
        """Runs a `usb-cli` command over serial and validates its output.

        Args:
            command: Command string to execute over serial.
            timeout_sec: Maximum time in seconds to wait for `[usb-cli:DONE]`.

        Raises:
            UsbPowerHubError: If sending the command fails, times out, or
                `usb-cli` reports an error.
        """
        assert self._serial is not None
        try:
            output: str = self._serial.send_and_recv(
                cmd=command,
                stop_tokens=_USB_CLI_STOP_TOKENS,
                timeout_sec=timeout_sec,
                # Match overall timeout: send_and_recv() defaults inactivity
                # timeout to 5.0s, which would cut off quiet `power_off_for`
                # `--wait` runs (>= 5s) before `[usb-cli:DONE]` prints.
                inactivity_timeout_sec=timeout_sec,
            )
        except errors.HoneydewError as err:
            raise usb_power_hub_errors.UsbPowerHubError(
                f"Failed to execute '{command}' over serial on '{self._name}'"
            ) from err

        if (
            any(token in output for token in _USB_CLI_ERROR_TOKENS)
            or _USB_CLI_DONE_TOKEN not in output
        ):
            raise usb_power_hub_errors.UsbPowerHubError(
                f"Command '{command}' failed over serial on '{self._name}': "
                f"{output!r}"
            )

    def _validate_cdc_ether_duration(
        self,
        duration: float,
        min_duration_secs: float,
        duration_label: str,
        reason: str,
    ) -> None:
        """Validates minimum duration on IP / CDC-Ether FFX targets."""
        if duration >= min_duration_secs:
            return
        assert self._ffx is not None
        try:
            target_addr: custom_types.TargetAddr = (
                self._ffx.get_target_address()
            )
        except errors.HoneydewError:
            # Target address may not be cached/resolvable yet during __init__
            # if not configured by IP/CID; re-checked in _power_off_over_ffx().
            return

        # Enforce minimum duration only for IP-based (CDC-Ether) targets.
        # On USB CID targets (`UsbAddress`), USB teardown closes the host
        # vsock stream within milliseconds so FFX does not stall across
        # `_FFX_ERROR_WINDOW_SECS`.
        if isinstance(target_addr, custom_types.IpPort):
            raise usb_power_hub_errors.UsbPowerHubError(
                f"Invalid {duration_label} '{duration}' for IP/CDC-Ether FFX "
                f"target '{self._name}' ({target_addr}): must be at least "
                f"{min_duration_secs:g} seconds so {reason}."
            )

    def _validate_ffx_reconnect_duration(self) -> None:
        """Validates `reconnect_duration_sec` for IP/CDC-Ether FFX targets."""
        assert self._reconnect_duration_sec is not None
        self._validate_cdc_ether_duration(
            duration=self._reconnect_duration_sec,
            min_duration_secs=_MIN_CDC_ETHER_RECONNECT_DURATION_SECS,
            duration_label="reconnect_duration_sec",
            reason=(
                "FFX half-open socket handling (~"
                f"{_MIN_CDC_ETHER_POWER_OFF_FOR_DURATION_SECS:g}s worst case) "
                "and `wait_for_offline()` (~2s) complete before USB reconnects"
            ),
        )

    def _power_off_over_ffx(self, duration: float | None = None) -> None:
        """Runs timed `usb-cli cable-breaker` over FFX target shell."""
        assert self._ffx is not None
        if duration is None:
            if self._reconnect_duration_sec is None:
                raise usb_power_hub_errors.UsbPowerHubError(
                    f"Cannot power off cable-breaker USB power hub for "
                    f"'{self._name}' over FFX: serial transport is not "
                    "configured, so 'reconnect_duration_sec' (positive int "
                    "seconds) must be set under "
                    "'auxiliary_devices.usb_power_hub' in honeydew_config, e.g. "
                    '{"auxiliary_devices": {"usb_power_hub": '
                    '{"use_cable_breaker": true, "reconnect_duration_sec": 10}}}, '
                    "or call power_off_for(duration) instead."
                )
            self._validate_ffx_reconnect_duration()
            effective_duration: float = float(self._reconnect_duration_sec)
        else:
            self._validate_cdc_ether_duration(
                duration=duration,
                min_duration_secs=_MIN_CDC_ETHER_POWER_OFF_FOR_DURATION_SECS,
                duration_label="duration",
                reason=(
                    "FFX half-open socket handling (~"
                    f"{_MIN_CDC_ETHER_POWER_OFF_FOR_DURATION_SECS:g}s worst "
                    "case) completes before USB reconnects"
                ),
            )
            effective_duration = duration

        duration_arg: str = _format_duration_arg(effective_duration)
        cmd: list[str] = [
            "target",
            "shell",
            "usb-cli",
            "cable-breaker",
            "--duration",
            duration_arg,
        ]
        start_time: float = time.monotonic()
        try:
            # Use `popen()` instead of `run()`: over IP / CDC Ethernet, `run()`
            # blocks until timeout on the half-open TCP socket and raises
            # `FfxTimeoutError` while discarding stdout/stderr, hiding whether
            # `usb-cli` actually started or failed (e.g. `not found`). `popen()`
            # with `start_new_session=True` lets us wait for a short error
            # window, capture any partial output, and kill/reap the hung
            # process group early enough for `wait_for_offline()` to succeed.
            proc: subprocess.Popen[str] = self._ffx.popen(
                cmd=cmd,
                config_overrides=_FFX_CABLE_BREAKER_CONFIG_OVERRIDES,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                start_new_session=True,
                text=True,
                # Avoid UnicodeDecodeError if USB drops mid-UTF-8 sequence.
                errors="replace",
            )
        except (OSError, errors.HoneydewError) as err:
            raise usb_power_hub_errors.UsbPowerHubError(
                f"Failed to start '{' '.join(cmd)}' over FFX on '{self._name}'"
            ) from err

        error_window: float = min(_FFX_ERROR_WINDOW_SECS, effective_duration)
        timed_out: bool = False
        try:
            raw_output, _ = proc.communicate(timeout=error_window)
            output: str = _decode_output(raw_output)
        except subprocess.TimeoutExpired as err:
            timed_out = True
            output = self._cleanup_ffx_process(proc, fallback_output=err.stdout)
        except BaseException:
            # Clean up the detached process group on interrupts/runner timeouts
            # before propagating cancellation.
            self._cleanup_ffx_process(proc)
            raise

        if any(token in output for token in _USB_CLI_ERROR_TOKENS):
            raise usb_power_hub_errors.UsbPowerHubError(
                f"Command '{' '.join(cmd)}' failed over FFX on '{self._name}': "
                f"{output!r}"
            )

        if timed_out:
            # Verify usb-cli actually printed its startup banner before the
            # link dropped so a stalled ffx/ssh warning is not mistaken for a
            # successful disconnect.
            if _USB_CLI_BREAKING_BANNER not in output:
                raise usb_power_hub_errors.UsbPowerHubError(
                    f"Command '{' '.join(cmd)}' over FFX timed out after "
                    f"{error_window:.1f}s without usb-cli startup banner on "
                    f"'{self._name}' (output={output!r}); ffx likely stalled "
                    "before invoking usb-cli on the device."
                )
            # Dropping USB CDC severs FFX without closing the host TCP socket,
            # so `ffx target shell` stays blocked until killed.
            _LOGGER.info(
                "Cable-breaker disconnect over FFX timed out after %.1fs as "
                "expected for %s (output=%r)",
                error_window,
                self._name,
                output,
            )
        elif proc.returncode != 0:
            # TODO(https://fxbug.dev/597868414): Check a dedicated exit code
            # from `ffx target shell` (e.g., 255 for transport disconnect)
            # instead of matching FDomain stderr output once supported.
            if _FFX_CONNECTION_LOST_TOKEN in output:
                _LOGGER.info(
                    "Cable-breaker disconnect over FFX severed connection as "
                    "expected for %s",
                    self._name,
                )
            else:
                raise usb_power_hub_errors.UsbPowerHubError(
                    f"Command '{' '.join(cmd)}' failed over FFX on "
                    f"'{self._name}' with returncode={proc.returncode}: "
                    f"{output!r}"
                )

        self._reconnect_deadline = start_time + effective_duration

    @staticmethod
    def _cleanup_ffx_process(
        proc: subprocess.Popen[str],
        fallback_output: str | bytes | None = None,
    ) -> str:
        """Kills and reaps a hung `ffx target shell` process group."""
        # Check `returncode` without calling `poll()` first: if `ffx` already
        # exited while its `ssh` child still holds stdout open, `poll()` would
        # reap `ffx`, skip `killpg`, and leak `ssh`. Keeping `ffx` un-reaped
        # also pins `proc.pid` against PID reuse until `killpg` finishes.
        if proc.returncode is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except OSError as err:
                _LOGGER.warning(
                    "Failed to kill ffx process group %d: %s", proc.pid, err
                )
        try:
            # A follow-up `communicate()` returns all stdout buffered both
            # before and after the initial `TimeoutExpired`, so return it
            # directly rather than concatenating with `fallback_output`.
            output, _ = proc.communicate(timeout=_FFX_CLEANUP_TIMEOUT_SECS)
            return _decode_output(output)
        except subprocess.TimeoutExpired as err:
            _LOGGER.warning(
                "ffx process %d did not exit after SIGKILL", proc.pid
            )
            proc.poll()
            return _decode_output(err.stdout or fallback_output)
        finally:
            if proc.stdout is not None:
                proc.stdout.close()

    def _power_on_over_ffx(self) -> None:
        """Waits for the scheduled wake-alarm reconnect deadline when using FFX."""
        if self._reconnect_deadline is None:
            _LOGGER.warning(
                "power_on() over FFX called for %s with no pending "
                "cable-breaker reconnect deadline; nothing to wait for.",
                self._name,
            )
            return
        remaining: float = self._reconnect_deadline - time.monotonic()
        if remaining > 0:
            _LOGGER.info(
                "Waiting %.1fs for %s cable-breaker wake alarm to reconnect "
                "USB...",
                remaining,
                self._name,
            )
            time.sleep(remaining)
        else:
            _LOGGER.warning(
                "Cable-breaker reconnect deadline for %s already expired "
                "%.1fs ago; USB may have reconnected before power_on() was "
                "called.",
                self._name,
                -remaining,
            )
        # Clear only after sleeping so a teardown power_on() retry can finish
        # waiting if time.sleep() is interrupted.
        self._reconnect_deadline = None
