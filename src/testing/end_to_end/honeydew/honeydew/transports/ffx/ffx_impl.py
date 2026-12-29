# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""FFX transport ABC implementation."""

import ipaddress
import json
import logging
import math
import subprocess
import time
from pathlib import Path
from typing import Any

from honeydew import errors
from honeydew.affordances_capable import FuchsiaDeviceAddressChange
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_interface
from honeydew.transports.ffx.types import (
    MachineFormat,
    TargetInfoData,
)
from honeydew.typing import custom_types
from honeydew.utils import common, host_shell, properties
from honeydew.utils.deadline import (
    Deadline,
    deadline_from_timeout,
    step_timeout,
)

_FFX_BINARY: str = "ffx"

_FFX_CMDS: dict[str, list[str]] = {
    "TARGET_SHOW": ["target", "show"],
    "TARGET_ADDRESS": [
        "target",
        "list",
        "--no-probe",  # do not connect to targets
    ],
    "TARGET_LIST": ["target", "list"],
    "TARGET_WAIT": ["target", "wait", "--timeout"],
    "TARGET_WAIT_DOWN": ["target", "wait", "--down", "--timeout"],
    "TEST_RUN": ["test", "run"],
    "TARGET_SHELL": ["target", "shell"],
    "TARGET_STATUS": ["target", "status"],
    "MONITOR_INTENTIONAL_DISCONNECT": ["monitor", "intentional-disconnect"],
    "MONITOR_CONFIG_GET": [
        "config",
        "get",
        "monitor.pid_file",
    ],
}

_LOGGER: logging.Logger = logging.getLogger(__name__)

# LINT.IfChange(timeout_reaching_target)
_DEVICE_NOT_CONNECTED: str = "Timeout attempting to reach target"
# LINT.ThenChange(
#     //src/developer/ffx/lib/target/src/lib.rs:timeout_reaching_target,
#     //tools/lib/ffxutil/constants/constants.go:timeout_reaching_target,
#     //tools/testing/tefmocheck/check-configs.yaml:timeout_reaching_target
# )

# Extra host-side time allowed for `ffx target wait --timeout N` to exit on
# its own before the process is killed. Some slack is needed because ffx only
# takes whole seconds (N is rounded up) and needs a moment to start and exit.
# It is kept small because it is time spent past the caller's `timeout`. On
# failure `ffx target wait` also runs its own diagnostics for up to N seconds;
# the slack doesn't cover those, so a timed-out wait may end with the process
# killed, and `run()` collects `ffx target status` instead.
_TARGET_WAIT_HOST_SLACK_SEC: float = 2.0

# Polling interval for `ffx target list` while waiting for RCS by target name.
_TARGET_LIST_POLL_INTERVAL_SECS: float = 2.0

# Limit for the diagnostic `ffx target status` that `run()` collects after a
# failed command whose caller set a `timeout`, so the diagnostics don't add up
# to `DEFAULT_TARGET_STATUS_TIMEOUT_SECS` to a call that already failed or
# timed out.
_FAILURE_TRIAGE_TARGET_STATUS_TIMEOUT_SECS: float = 5.0

# Polling interval when waiting for a specific target address family (IP or USB)
# to appear in `ffx target list` (e.g. when USB enumerates before mDNS/IP is
# ready after a reboot).
_RESOLVE_TARGET_ADDRESS_POLL_INTERVAL_SECS: float = 2.0

# Timeout for verifying RCS connectivity in `_on_device_address_change()` after
# updating the cached target address. Bounding this check prevents an unbounded
# hang (`ffx target wait --timeout 0`) if a newly resolved ephemeral address
# (such as a pre-reboot or pre-re-enumeration `usb:cid:<id>`) disconnects before
# the connection check runs, allowing callers to retry address resolution.
_ADDRESS_CHANGE_CHECK_CONNECTION_TIMEOUT_SECS = 30.0


class FfxImpl(ffx_interface.FFX):
    """Provides methods for Host-(Fuchsia)Target interactions via FFX.

    Args:
        target_name: Human-readable name of the target.
        config_data: Configuration associated with FFX.
        target_addr: Fuchsia device target address (IP or USB).
        device_address_change: Object that implements FuchsiaDeviceAddressChange to handle Fuchsia
            device address changes.

    Raises:
        ValueError: If target_addr is provided and device_address_change is not provided.
        FfxTimeoutError: If `DEFAULT_INIT_TIMEOUT_SECS` expires during initial
            USB address refresh.
        FfxConnectionError: In case of failed to check FFX connection.
        FfxCommandError: In case of failure.
    """

    def __init__(
        self,
        target_name: str,
        config_data: ffx_config.FfxConfigData,
        target_addr: custom_types.TargetAddr | None = None,
        device_address_change: FuchsiaDeviceAddressChange | None = None,
    ) -> None:
        self._config_data: ffx_config.FfxConfigData = config_data
        self._target_name: str = target_name
        self._target_addr: custom_types.TargetAddr | None = target_addr

        if self._target_addr is not None and device_address_change is None:
            raise ValueError(
                "Pass 'device_address_change' argument also when 'target_addr' is passed"
            )

        self._device_address_change: FuchsiaDeviceAddressChange | None = (
            device_address_change
        )
        if self._device_address_change:
            self._device_address_change.register_for_on_device_address_change(
                fn=self._on_device_address_change
            )

        self.verify_supported()
        init_timeout = ffx_interface.DEFAULT_INIT_TIMEOUT_SECS
        if isinstance(self._target_addr, custom_types.UsbAddress):
            deadline = deadline_from_timeout(init_timeout)
            timeout_message = (
                f"Timed out after {init_timeout}s refreshing USB target "
                f"address during FFX initialization for {self._target_name}"
            )
            # USB CIDs are ephemeral across reboots, so a UsbAddress supplied
            # from a static testbed config (e.g. FUCHSIA_TESTBED_CONFIG after an
            # earlier test binary rebooted the target) may hold a stale CID.
            # Refresh by target_name before checking connectivity while
            # preserving the expected Usb address type.
            try:
                self.get_target_address(refresh=True, timeout=init_timeout)
            except ffx_errors.FfxCommandError as err:
                if deadline.is_due():
                    raise ffx_errors.FfxTimeoutError(
                        f"{timeout_message}: {err}"
                    ) from err
                raise
            check_timeout: float | None = step_timeout(
                deadline,
                message=timeout_message,
                exception_type=ffx_errors.FfxTimeoutError,
            )
        else:
            check_timeout = init_timeout
        self.check_connection(timeout=check_timeout)

    def verify_supported(self) -> None:
        """Verifies that FFX transport is supported by the Fuchsia device."""
        # All Fuchsia devices support FFX transport.

    @properties.PersistentProperty
    def config(self) -> ffx_config.FfxConfigData:
        """Returns the FFX configuration associated with this instance of FFX
        object.

        Returns:
            FFXConfig
        """
        return self._config_data

    @properties.PersistentProperty
    def serial_number(self) -> str | None:
        """Returns the device serial number from FFX target show.

        Returns:
            Serial number if available, else None.
        """
        target_info = self.get_target_info_from_target_show()
        return target_info.device.serial_number

    def check_connection(self, timeout: float | None = None) -> None:
        """Checks the FFX connection from host to Fuchsia device.

        Args:
            timeout: Maximum time in seconds to wait for the connection. Must
                be positive and not NaN. If None (default) or positive
                infinity, waits indefinitely.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            FfxConnectionError: If FFX connection check fails.
        """
        resolved_timeout = common.validate_timeout_arg(timeout=timeout)
        try:
            self.wait_for_rcs_connection(timeout=resolved_timeout)
        except errors.HoneydewError as err:
            raise ffx_errors.FfxConnectionError(
                f"FFX connection check failed for {self._target_name} with err: {err}"
            ) from err

    def get_target_info_from_target_show(
        self, timeout: float | None = None
    ) -> TargetInfoData:
        """Executed and returns the output of `ffx -t {target} target show`.

        Args:
            timeout: Maximum time in seconds to wait for the FFX command to
                finish. If None (default), no time limit is applied.

        Returns:
            Output of `ffx -t {target} target show`.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        cmd: list[str] = _FFX_CMDS["TARGET_SHOW"]
        output: str = self.run(cmd=cmd, timeout=timeout)

        target_info = TargetInfoData(**json.loads(output))
        _LOGGER.debug("`%s` returned: %s", " ".join(cmd), target_info)

        return target_info

    def get_target_info_from_target_list(
        self, timeout: float | None = None
    ) -> dict[str, Any]:
        """Executed and returns the output of
        `ffx --machine json target list <target>`.

        Args:
            timeout: Maximum time in seconds to wait for the FFX command to
                finish. If None (default), no time limit is applied.

        Returns:
            Output of `ffx --machine json target list <target>`.

        Raises:
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of FFX command failure.
        """
        if self._target_addr is not None:
            target = str(self._target_addr)
        else:
            target = self._target_name

        cmd: list[str] = _FFX_CMDS["TARGET_LIST"] + [target]
        output: str = self.run(
            cmd=cmd,
            include_target=False,
            timeout=timeout,
        )

        target_info_from_target_list: list[dict[str, Any]] = json.loads(output)
        _LOGGER.debug(
            "`%s` returned: %s", " ".join(cmd), target_info_from_target_list
        )

        if len(target_info_from_target_list) == 1:
            return target_info_from_target_list[0]
        else:
            raise ffx_errors.FfxCommandError(
                f"'{target}' is not connected to host"
            )

    def get_target_name(self, timeout: float | None = None) -> str:
        """Returns the target name.

        Args:
            timeout: Maximum time in seconds to wait for the FFX command to
                finish. If None (default), no time limit is applied.

        Returns:
            Target name.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        ffx_target_show_info: TargetInfoData = (
            self.get_target_info_from_target_show(timeout=timeout)
        )
        return ffx_target_show_info.target.name

    def _resolve_target_address(
        self,
        wait_for_target: bool,
        timeout: float
        | None = (ffx_interface.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS),
    ) -> None:
        """Resolves the target using 'ffx target list' and caches it.

        Args:
            wait_for_target: If True, polls up to `timeout` when the target or
                its addresses are transiently missing from `ffx target list`
                (e.g. while composite USB re-enumerates during a refresh). If
                False (initial uncached lookup), fails immediately when the
                target is not present so callers do not stall on an
                offline/unknown target.
            timeout: Maximum time in seconds to wait for target address
                resolution (including retries). Defaults to
                `DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS`. Must be positive and
                not NaN. If None, no time limit is applied.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
        """
        cmd: list[str] = _FFX_CMDS["TARGET_ADDRESS"] + [self._target_name]
        expected_type: str | None = None
        if isinstance(self._target_addr, custom_types.IpPort):
            expected_type = "Ip"
        elif isinstance(self._target_addr, custom_types.UsbAddress):
            expected_type = "Usb"

        deadline = deadline_from_timeout(timeout)
        run_timeout: float | None = timeout
        address_obj: dict[str, Any] | None = None
        not_found_msg = f"Device {self._target_name} not found."

        def _can_retry() -> bool:
            nonlocal run_timeout
            remaining = deadline.remaining_seconds()
            if remaining is not None and remaining <= 0:
                return False
            run_timeout = remaining
            return True

        def _sleep_before_retry() -> None:
            sleep_secs = (
                min(_RESOLVE_TARGET_ADDRESS_POLL_INTERVAL_SECS, run_timeout)
                if run_timeout is not None
                else _RESOLVE_TARGET_ADDRESS_POLL_INTERVAL_SECS
            )
            time.sleep(sleep_secs)

        while True:
            # Skip the `ffx target status` triage on failure: it needs the target
            # address that is being resolved here, so running it would call back
            # into this method and recurse indefinitely.
            try:
                output = self.run(
                    cmd=cmd,
                    include_target=False,
                    log_status_on_failure=False,
                    timeout=run_timeout,
                )
            except ffx_errors.FfxCommandError as err:
                if (
                    not wait_for_target
                    or not_found_msg not in str(err)
                    or not _can_retry()
                ):
                    raise
                _LOGGER.debug(
                    "Target '%s' not yet found in 'ffx target list'; retrying...",
                    self._target_name,
                )
                _sleep_before_retry()
                continue

            targets = json.loads(output)
            if not targets:
                if not wait_for_target or not _can_retry():
                    raise ffx_errors.FfxCommandError(
                        f"Target '{self._target_name}' not found in 'ffx target list'"
                    )
                _LOGGER.debug(
                    "Target '%s' not yet found in 'ffx target list'; retrying...",
                    self._target_name,
                )
                _sleep_before_retry()
                continue

            target = targets[0]
            if not target.get("addresses"):
                if not wait_for_target or not _can_retry():
                    raise ffx_errors.FfxCommandError(
                        f"No addresses found for target '{self._target_name}'"
                    )
                _LOGGER.debug(
                    "No addresses found yet for target '%s'; retrying...",
                    self._target_name,
                )
                _sleep_before_retry()
                continue
            addresses: list[dict[str, Any]] = target["addresses"]

            if expected_type is None:
                address_obj = addresses[0]
                break

            address_obj = next(
                (
                    addr
                    for addr in addresses
                    if addr.get("type") == expected_type
                ),
                None,
            )
            if address_obj is not None:
                break

            if not _can_retry():
                raise ffx_errors.FfxCommandError(
                    f"No '{expected_type}' address found for target "
                    f"'{self._target_name}' in {addresses}"
                )

            _LOGGER.debug(
                "Target '%s' does not yet have a '%s' address in %s; retrying...",
                self._target_name,
                expected_type,
                addresses,
            )
            _sleep_before_retry()

        try:
            if address_obj.get("type") == "Ip":
                ssh_ip = address_obj.get("ip")
                if ssh_ip is None:
                    raise ValueError(f"Missing ip address in {address_obj}")
                ssh_port = address_obj.get("ssh_port")
                if ssh_port == 0:
                    ssh_port = None
                self._target_addr = custom_types.IpPort(
                    ip=ipaddress.ip_address(ssh_ip), port=ssh_port
                )
            elif address_obj.get("type") == "Usb":
                cid = address_obj.get("cid")
                if not isinstance(cid, int) or isinstance(cid, bool):
                    raise ValueError(
                        f"USB address has invalid or missing 'cid': {address_obj}"
                    )
                self._target_addr = custom_types.UsbAddress(target_id=cid)
            else:
                raise ValueError(
                    f"Unable to create TargetAddr for {address_obj}"
                )
        except ValueError as e:
            raise ffx_errors.FfxCommandError(
                f"Failed to parse target address from FFX: {e}"
            ) from e

    def get_target_address(
        self,
        refresh: bool = False,
        timeout: float
        | None = (ffx_interface.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS),
    ) -> custom_types.TargetAddr:
        """Returns the target's address, resolving and caching it if needed.

        Args:
            refresh: Pass True after operations that may change the target's
                address (such as reboots or USB disconnects) to bypass any
                cached address, re-query `ffx target list`, and poll up to
                `timeout` if the target or its expected address family is
                transiently absent during re-enumeration. If False (default),
                returns the cached address when available or performs a one-shot
                initial lookup.
            timeout: Maximum time in seconds to wait for target address
                resolution to finish (including retries when `refresh=True`).
                Defaults to `DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS`. If None,
                no time limit is applied.

        Returns:
            The resolved TargetAddr.

        Raises:
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: If the target address cannot be resolved or parsed.
        """
        if self._target_addr is None or refresh:
            self._resolve_target_address(
                wait_for_target=refresh, timeout=timeout
            )
        assert self._target_addr is not None
        return self._target_addr

    def get_target_board(self, timeout: float | None = None) -> str:
        """Returns the target's board.

        Args:
            timeout: Maximum time in seconds to wait for the FFX command to
                finish. If None (default), no time limit is applied.

        Returns:
            Target's board.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        target_show_info: TargetInfoData = (
            self.get_target_info_from_target_show(timeout=timeout)
        )
        return (
            target_show_info.build.board if target_show_info.build.board else ""
        )

    def get_target_product(self, timeout: float | None = None) -> str:
        """Returns the target's product.

        Args:
            timeout: Maximum time in seconds to wait for the FFX command to
                finish. If None (default), no time limit is applied.

        Returns:
            Target's product.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        target_show_info: TargetInfoData = (
            self.get_target_info_from_target_show(timeout=timeout)
        )
        return (
            target_show_info.build.product
            if target_show_info.build.product
            else ""
        )

    def get_target_status(
        self,
        timeout: float
        | None = (ffx_interface.DEFAULT_TARGET_STATUS_TIMEOUT_SECS),
    ) -> str:
        """Returns FFX target status.

        Args:
            timeout: Maximum time in seconds to wait for the FFX command to
                finish, including the target address lookup when the address
                isn't cached. Defaults to `DEFAULT_TARGET_STATUS_TIMEOUT_SECS`.
                Must be positive and not NaN. If None, no time limit is
                applied.

        Returns:
            Output of FFX command when capture_output is set to True, otherwise
            an empty string.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            FfxTargetStatusError: In case of HostCmdError.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
        """
        cmd: list[str] = _FFX_CMDS["TARGET_STATUS"]
        deadline = deadline_from_timeout(timeout)
        timeout_message = (
            f"No time left of the {timeout}s timeout to run `ffx target "
            f"status` on {self._target_name}"
        )
        ffx_cmd = self._generate_ffx_cmd(
            cmd=cmd,
            include_target=True,
            target_address_timeout=step_timeout(
                deadline,
                ffx_interface.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS,
                message=timeout_message,
                exception_type=ffx_errors.FfxTimeoutError,
            ),
        )
        cmd_timeout = step_timeout(
            deadline,
            message=timeout_message,
            exception_type=ffx_errors.FfxTimeoutError,
        )
        # Use host_shell.run() directly instead of self.run() because
        # get_target_status() is invoked inside self.run()'s exception handler
        # for diagnostic triage, and needs to raise FfxTargetStatusError rather
        # than triggering recursive triage or target connection error translation.
        try:
            return (
                host_shell.run(
                    cmd=ffx_cmd,
                    capture_output=True,
                    log_output=False,
                    timeout=cmd_timeout,
                )
                or ""
            )
        except errors.HostCmdError as err:
            raise ffx_errors.FfxTargetStatusError(err) from err
        except errors.HoneydewTimeoutError as err:
            raise ffx_errors.FfxTimeoutError(err) from err

    def notify_intentional_disconnect(
        self,
        timeout: float
        | None = (
            ffx_interface.DEFAULT_NOTIFY_INTENTIONAL_DISCONNECT_TIMEOUT_SECS
        ),
    ) -> None:
        """Best-effort notification to the FFX monitor of an upcoming intentional disconnect.

        Since `ffx monitor` may be running in infra even when `FFXWithMonitor` is not used,
        this method lives on the base `FFX` class. Any `HoneydewError` (including timeout or
        command failure when monitor is not running) is logged at DEBUG level and suppressed.

        Args:
            timeout: Maximum time in seconds to wait for the monitor check and
                `ffx monitor intentional-disconnect` command to finish.
                Defaults to `DEFAULT_NOTIFY_INTENTIONAL_DISCONNECT_TIMEOUT_SECS`.
                Must be positive and not NaN. If None, no time limit is
                applied.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
        """
        deadline = deadline_from_timeout(timeout)
        if not self._check_running_monitor(timeout=timeout):
            _LOGGER.debug(
                "FFX monitor is not running; skipping intentional disconnect notification."
            )
            return

        # Best effort: skip the notification instead of raising when the
        # monitor check used up the timeout.
        remaining_timeout = deadline.remaining_seconds()
        if remaining_timeout is not None and remaining_timeout <= 0:
            _LOGGER.debug(
                "Timed out checking for running FFX monitor; skipping "
                "intentional disconnect notification."
            )
            return

        cmd = _FFX_CMDS["MONITOR_INTENTIONAL_DISCONNECT"][:]
        cmd.extend(["--nodename", self._target_name])

        try:
            self.run(
                cmd=cmd,
                include_target=False,
                log_status_on_failure=False,
                timeout=remaining_timeout,
            )
        except errors.HoneydewError as err:
            _LOGGER.debug(
                "Failed to notify intentional disconnect to FFX monitor: %s",
                err,
            )

    def _check_running_monitor(self, timeout: float | None = None) -> bool:
        """Best-effort check for whether there is a running FFX monitor.

        Args:
            timeout: Maximum time in seconds to wait for `ffx config get` to
                finish. If None (default), no time limit is applied.

        Returns:
            True if a monitor is running, False otherwise (including if the command fails).
        """
        cmd: list[str] = _FFX_CMDS["MONITOR_CONFIG_GET"]
        # "ffx config get" does not support JSON.
        # `include_target=False` is used because `monitor.pid_file` is a host-level
        # configuration resolved via `shared_data` for the single host monitor process
        # that tracks all connected targets, and omitting `-t <target>` avoids
        # unnecessary target address resolution.
        ffx_cmd: list[str] = self.generate_ffx_cmd(
            cmd=cmd,
            include_target=False,
            machine=MachineFormat.RAW,
        )
        # Use host_shell.run() directly instead of self.run() because this is a
        # best-effort, host-local config check that does not interact with the
        # target and should bypass self.run()'s target error handling and failure
        # triage.
        try:
            output: str = (
                (host_shell.run(cmd=ffx_cmd, timeout=timeout) or "")
                .strip()
                .strip('"')
            )
        except errors.HoneydewError as err:
            _LOGGER.debug(
                "Failed to check if FFX monitor is running: %s",
                err,
            )
            return False

        if not output:
            return False

        pid_file_exists: bool = Path(output).exists()
        _LOGGER.debug(
            "Fetched config: `%s` returned: %s path exists: `%s`",
            " ".join(cmd),
            output,
            pid_file_exists,
        )

        # If the pid_path exists, it means there is a running monitor.
        return pid_file_exists

    def run(
        self,
        cmd: list[str],
        timeout: float | None = None,
        capture_output: bool = True,
        log_output: bool = True,
        include_target: bool = True,
        machine: MachineFormat = MachineFormat.JSON,
        log_status_on_failure: bool = True,
        disable_controlmaster: bool = True,
        config_overrides: dict[str, Any] | None = None,
    ) -> str:
        """Runs an FFX command.

        Args:
            cmd: FFX command to run.
            timeout: Timeout to wait for the ffx command to return, including
                the target address lookup when the address isn't cached. Must
                be positive and not NaN. By default, timeout is not set.
            capture_output: When True, the stdout/err from the command will be
                captured and returned. When False, the output of the command
                will be streamed to stdout/err accordingly and it won't be
                returned. Defaults to True.
            log_output: When True, logs the output in DEBUG level. Callers
                may set this to False when expecting particularly large
                or spammy output.
            include_target: If set to True, `ffx -t {target} {cmd}` will be run.
                Otherwise, `ffx {cmd}` will be run.
            machine: Specifies the machine format used for the ffx command (defaults
                to "json")
            log_status_on_failure: Whether to run diagnostic triage ('ffx target status')
                if the command fails or times out. Defaults to True. When
                `timeout` is set, the triage gets at most
                `_FAILURE_TRIAGE_TARGET_STATUS_TIMEOUT_SECS`.
            disable_controlmaster: When True (default), sets
                `ssh.controlmaster.mode` to `"none"` so `ffx --strict` does not
                spawn or reuse persistent ffx-managed ControlMaster sockets
                (untracked by Honeydew). When False, omits that setting so
                `ffx`'s default or `config_overrides` applies. Ignored if
                `config_overrides` sets `ssh.controlmaster.mode`.
            config_overrides: Per-command FFX configuration overrides keyed by
                dotted config paths (e.g., `{"ssh.controlmaster.mode": "explicit"}`)
                or nested dicts. Takes precedence over both base config and
                `disable_controlmaster`.

        Returns:
            Output of FFX command when capture_output is set to True, otherwise
            an empty string.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: In case of FFX command timeout.
            FfxCommandError: In case of other FFX command failure.
        """
        # The target address lookup (when the address isn't cached) counts
        # against `timeout` too, so the whole call finishes within it.
        deadline = deadline_from_timeout(timeout)
        timeout_message = (
            f"No time left of the {timeout}s timeout to run FFX command {cmd} "
            f"on {self._target_name}"
        )
        target_address_timeout = (
            step_timeout(
                deadline,
                ffx_interface.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS,
                message=timeout_message,
                exception_type=ffx_errors.FfxTimeoutError,
            )
            if include_target
            else None
        )
        ffx_cmd: list[str] = self._generate_ffx_cmd(
            cmd=cmd,
            include_target=include_target,
            machine=machine,
            disable_controlmaster=disable_controlmaster,
            config_overrides=config_overrides,
            target_address_timeout=target_address_timeout,
        )
        cmd_timeout = step_timeout(
            deadline,
            message=timeout_message,
            exception_type=ffx_errors.FfxTimeoutError,
        )
        try:
            # TODO(b/484362368): when machine == `JSON`, we should parse the output
            # with json.loads() before returning
            return (
                host_shell.run(
                    cmd=ffx_cmd,
                    capture_output=capture_output,
                    log_output=log_output,
                    timeout=cmd_timeout,
                )
                or ""
            )
        except (errors.HostCmdError, errors.HoneydewTimeoutError) as err:
            if log_status_on_failure:
                _LOGGER.info(
                    "FFX command %s failed with error: %s. Calling "
                    "get_target_status() to collect FFX diagnostic information.",
                    cmd,
                    err,
                )
                # When the caller set a timeout, keep the diagnostics short so
                # they don't add much to a call that already failed.
                status_timeout = (
                    ffx_interface.DEFAULT_TARGET_STATUS_TIMEOUT_SECS
                    if deadline == Deadline.infinite()
                    else _FAILURE_TRIAGE_TARGET_STATUS_TIMEOUT_SECS
                )
                try:
                    output: str = self.get_target_status(timeout=status_timeout)
                    _LOGGER.info(
                        "FFX Triage: State captured after command failure (ffx target status):\n%s",
                        output,
                    )
                except errors.HoneydewError as e:
                    _LOGGER.debug(
                        "Failed to execute diagnostic 'ffx target status' on target %s: %s",
                        self._target_name,
                        e,
                    )

            if isinstance(err, errors.HostCmdError):
                if _DEVICE_NOT_CONNECTED in str(err):
                    raise errors.DeviceNotConnectedError(
                        f"{self._target_name} is not connected to host"
                    ) from err
                raise ffx_errors.FfxCommandError(err) from err
            else:
                # TODO(b/520414073): It's worth treating the ffx internal
                # command error i.e. "BUG: An internal command error occurred."
                # differently and retry the command.
                raise ffx_errors.FfxTimeoutError(err) from err

    def popen(
        self,
        cmd: list[str],
        config_overrides: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> subprocess.Popen[custom_types.AnyString]:
        """Starts a new process to run the FFX cmd and returns the corresponding
        process.

        Intended for executing daemons or processing streamed output. Given
        the raw nature of this API, it is up to callers to detect and handle
        potential errors, and make sure to close this process eventually
        (e.g. with `popen.terminate` method). Otherwise, use the simpler `run`
        method instead.

        To bound execution with a timeout, pass `timeout` to
        `proc.communicate()` on the returned `subprocess.Popen` object:

        ```
        proc = popen(...)
        proc.communicate(timeout=...)
        ```

        Sets `ssh.controlmaster.mode` to `"none"` by default (matching `run()`
        and `generate_ffx_cmd()`); pass `config_overrides` to override it.

        Args:
            cmd: FFX command to run.
            config_overrides: Per-command FFX configuration overrides keyed by
                dotted config paths (e.g., `{"ssh.controlmaster.mode": "explicit"}`)
                or nested dicts. Takes precedence over both base config and the
                default `ssh.controlmaster.mode="none"`.
            kwargs: Forwarded as-is to subprocess.Popen.

        Returns:
            The Popen object of `ffx -t {target} {cmd}`.
            If text arg of subprocess.Popen is set to True,
            subprocess.Popen[str] will be returned. Otherwise,
            subprocess.Popen[bytes] will be returned.
        """
        return host_shell.popen(
            cmd=self.generate_ffx_cmd(
                cmd=cmd,
                machine=MachineFormat.RAW,
                config_overrides=config_overrides,
            ),
            **kwargs,
        )

    def run_test_component(
        self,
        component_url: str,
        ffx_test_args: list[str] | None = None,
        test_component_args: list[str] | None = None,
        capture_output: bool = True,
        timeout: float | None = None,
    ) -> str:
        """Executes and returns the output of
        `ffx -t {target} test run {component_url}` with the given options.

        This results in an invocation:
        ```
        ffx -t {target} test {component_url} {ffx_test_args} -- {test_component_args}`.
        ```

        For example:

        ```
        ffx -t fuchsia-emulator test \
            fuchsia-pkg://fuchsia.com/my_benchmark#test.cm \
            --output_directory /tmp \
            -- /custom_artifacts/results.fuchsiaperf.json
        ```

        Args:
            component_url: The URL of the test to run.
            ffx_test_args: args to pass to `ffx test run`.
            test_component_args: args to pass to the test component.
            capture_output: When True, the stdout/err from the command will be captured and
                returned. When False, the output of the command will be streamed to stdout/err
                accordingly and it won't be returned. Defaults to True.
            timeout: Maximum time in seconds to wait for the FFX command to
                finish. If None (default), no time limit is applied.

        Returns:
            Output of `ffx -t {target} {cmd}` when capture_output is set to True, otherwise an
            empty string.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        cmd: list[str] = _FFX_CMDS["TEST_RUN"][:]
        cmd.append(component_url)
        if ffx_test_args:
            cmd += ffx_test_args
        if test_component_args:
            cmd.append("--")
            cmd += test_component_args
        return self.run(cmd, timeout=timeout, capture_output=capture_output)

    def run_shell_cmd(
        self,
        cmd: str,
        capture_output: bool = True,
        timeout: float | None = None,
        log_status_on_failure: bool = True,
    ) -> str:
        """Executes and returns the output of `ffx -t target shell <cmd>`.

        Args:
            cmd: Shell command to run on target.
            capture_output: When True, the stdout/err from the command will be
                captured and returned. When False, the output of the command
                will be streamed to stdout/err accordingly and it won't be
                returned. Defaults to True.
            timeout: Maximum time in seconds to wait for the FFX command to
                finish. If None (default), no time limit is applied.
            log_status_on_failure: Whether to run diagnostic triage
                ('ffx target status') if the command fails or times out.
                Defaults to True.

        Returns:
            Output of `ffx -t target shell <cmd>` when capture_output is set to
            True, otherwise an empty string.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        ffx_cmd: list[str] = _FFX_CMDS["TARGET_SHELL"][:]
        ffx_cmd.append(cmd)
        return self.run(
            ffx_cmd,
            timeout=timeout,
            capture_output=capture_output,
            machine=MachineFormat.RAW,
            log_status_on_failure=log_status_on_failure,
        )

    def wait_for_rcs_connection(
        self,
        include_target_name: bool = False,
        timeout: float | None = None,
    ) -> None:
        """Wait until FFX is able to establish a RCS connection to the target.

        Args:
            include_target_name: If set to True, target will be specified by query.
                Otherwise, target will be specified by address.
            timeout: Maximum time in seconds to wait for the RCS connection.
                Must be positive and not NaN. If None (default) or positive
                infinity, waits indefinitely.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            FfxTimeoutError: If the target does not connect within the
                timeout. The last FFX error, if any, is chained.
            DeviceNotConnectedError: If FFX fails to reach target before the
                timeout expires (or `timeout` is None).
            FfxCommandError: In case of other FFX command failure.
        """
        deadline = deadline_from_timeout(timeout)
        timeout_message = (
            f"{self._target_name} did not connect to host within {timeout} "
            f"seconds."
        )
        _LOGGER.info("Waiting for %s to connect to host...", self._target_name)

        if include_target_name:
            # In strict mode, we cannot use nodename with `-t` for `target wait`.
            # Instead, poll `target list` until RCS is connected.

            _LOGGER.info(
                "Waiting for RCS connection via target list polling..."
            )
            last_err: Exception | None = None

            # Like step_timeout(), but chains the last polling error so
            # callers can see why RCS never connected.
            def _time_left(step_cap: float | None = None) -> float | None:
                try:
                    return step_timeout(
                        deadline,
                        step_cap,
                        message=timeout_message,
                        exception_type=ffx_errors.FfxTimeoutError,
                    )
                except ffx_errors.FfxTimeoutError as err:
                    raise err from last_err

            while True:
                poll_timeout = _time_left()
                try:
                    # Run target list without `-t` but with nodename filter as positional arg
                    cmd = ["target", "list", self._target_name]
                    output = self.run(
                        cmd=cmd,
                        include_target=False,
                        log_status_on_failure=False,
                        timeout=poll_timeout,
                    )
                    targets = json.loads(output)
                    if targets and targets[0].get("rcs_state") == "Y":
                        _LOGGER.info("RCS connected!")
                        break
                    # The poll worked, so an earlier error no longer explains
                    # why RCS isn't connected.
                    last_err = None
                except (
                    errors.DeviceNotConnectedError,
                    ffx_errors.FfxCommandError,
                    ffx_errors.FfxTimeoutError,
                    json.JSONDecodeError,
                ) as e:
                    _LOGGER.debug("Error polling target list: %s", e)
                    last_err = e
                sleep_secs = _time_left(_TARGET_LIST_POLL_INTERVAL_SECS)
                assert sleep_secs is not None  # Set because step_cap is.
                time.sleep(sleep_secs)
        else:
            # Let ffx enforce the timeout itself, and bound the host-side
            # process slightly beyond it in case ffx stalls. A value of "0"
            # tells ffx target wait not to time out, so never pass 0 for a
            # finite timeout.
            wait_timeout = step_timeout(
                deadline,
                message=timeout_message,
                exception_type=ffx_errors.FfxTimeoutError,
            )
            cmd = _FFX_CMDS["TARGET_WAIT"] + [
                "0"
                if wait_timeout is None
                else str(max(1, math.ceil(wait_timeout)))
            ]
            host_timeout: float | None = (
                None
                if wait_timeout is None
                else wait_timeout + _TARGET_WAIT_HOST_SLACK_SEC
            )
            try:
                self.run(
                    cmd=cmd,
                    timeout=host_timeout,
                    disable_controlmaster=True,
                )
            except (
                errors.DeviceNotConnectedError,
                ffx_errors.FfxCommandError,
                ffx_errors.FfxTimeoutError,
            ) as err:
                # Waiting is this method's job, so running out of time is a
                # timeout even when ffx reports it as a connection failure.
                if deadline.is_due():
                    raise ffx_errors.FfxTimeoutError(timeout_message) from err
                raise

        _LOGGER.info("%s is connected to host", self._target_name)
        return

    def wait_for_rcs_disconnection(
        self,
        timeout: float | None = None,
    ) -> None:
        """Wait until FFX observes that the RCS connection to the target has been disconnected.

        Args:
            timeout: Maximum time in seconds to wait for the RCS disconnection.
                Must be positive and not NaN. If None (default) or positive
                infinity, waits indefinitely.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If the target does not disconnect within the
                timeout.
            FfxCommandError: In case of other FFX command failure.
        """
        deadline = deadline_from_timeout(timeout)
        timeout_message = (
            f"{self._target_name} did not disconnect from host within "
            f"{timeout} seconds."
        )
        _LOGGER.info(
            "Waiting for %s to disconnect from host...",
            self._target_name,
        )
        wait_timeout = step_timeout(
            deadline,
            message=timeout_message,
            exception_type=ffx_errors.FfxTimeoutError,
        )
        cmd = _FFX_CMDS["TARGET_WAIT_DOWN"] + [
            "0"
            if wait_timeout is None
            else str(max(1, math.ceil(wait_timeout)))
        ]
        host_timeout: float | None = (
            None
            if wait_timeout is None
            else wait_timeout + _TARGET_WAIT_HOST_SLACK_SEC
        )
        try:
            self.run(
                cmd=cmd,
                timeout=host_timeout,
                disable_controlmaster=True,
                config_overrides={
                    "ssh.connect_timeout": 2,
                    "ssh.connection_attempts": 1,
                },
            )
        except (
            errors.DeviceNotConnectedError,
            ffx_errors.FfxCommandError,
            ffx_errors.FfxTimeoutError,
        ) as err:
            if deadline.is_due():
                raise ffx_errors.FfxTimeoutError(timeout_message) from err
            raise
        _LOGGER.info("%s is not connected to host", self._target_name)
        return

    def generate_ffx_cmd(
        self,
        cmd: list[str],
        include_target: bool = True,
        machine: MachineFormat = MachineFormat.JSON,
        disable_controlmaster: bool = True,
        config_overrides: dict[str, Any] | None = None,
    ) -> list[str]:
        """Generates the FFX command that need to be run.

        Args:
            cmd: FFX command.
            include_target: True to include "-t <target>", False otherwise.
            machine: Specifies the machine format used for the ffx command (defaults
                to "json")
            disable_controlmaster: When True (default), sets
                `ssh.controlmaster.mode` to `"none"` so `ffx --strict` does not
                spawn or reuse persistent ffx-managed ControlMaster sockets
                (untracked by Honeydew). When False, omits that setting so
                `ffx`'s default or `config_overrides` applies. Ignored if
                `config_overrides` sets `ssh.controlmaster.mode`.
            config_overrides: Per-command FFX configuration overrides keyed by
                dotted config paths (e.g., `{"ssh.controlmaster.mode": "explicit"}`)
                or nested dicts. Takes precedence over both base config and
                `disable_controlmaster`.

        Returns:
            FFX command to be run as list of string.
        """
        return self._generate_ffx_cmd(
            cmd=cmd,
            include_target=include_target,
            machine=machine,
            disable_controlmaster=disable_controlmaster,
            config_overrides=config_overrides,
            target_address_timeout=(
                ffx_interface.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS
            ),
        )

    def _generate_ffx_cmd(
        self,
        cmd: list[str],
        include_target: bool = True,
        machine: MachineFormat = MachineFormat.JSON,
        disable_controlmaster: bool = True,
        config_overrides: dict[str, Any] | None = None,
        target_address_timeout: float | None = None,
    ) -> list[str]:
        """Like `generate_ffx_cmd()`, with a limit for the target address lookup.

        Args:
            cmd: See `generate_ffx_cmd()`.
            include_target: See `generate_ffx_cmd()`.
            machine: See `generate_ffx_cmd()`.
            disable_controlmaster: See `generate_ffx_cmd()`.
            config_overrides: See `generate_ffx_cmd()`.
            target_address_timeout: Maximum time in seconds for
                `get_target_address()` when `include_target` is True. Callers
                with a deadline pass the time they have left so the lookup
                counts against it. If None, no time limit is applied.

        Returns:
            FFX command to be run as list of string.
        """
        ffx_args: list[str] = []

        # Specifying strict mode and isolate dir are mutually exclusive in ffx.
        # Since we use strict mode, we do not pass isolate_dir.
        ffx_args.extend(["--strict"])

        if include_target:
            target = self.get_target_address(timeout=target_address_timeout)
            ffx_args.extend(["-t", str(target)])

        # Don't add "--machine" if the machine type is already specified
        if "--machine" not in cmd:
            ffx_args.extend(["--machine", str(machine)])

        # Add log file path
        ffx_args.extend(["-o", str(Path(self.config.logs_dir) / "ffx.log")])

        # Inject base configuration before per-command overrides so later `-c`
        # flags take precedence.
        ffx_args.extend(self.config.get_config_args())

        overrides_dict: dict[str, Any] = {}
        if disable_controlmaster:
            ffx_config.set_nested_config(
                overrides_dict, "ssh.controlmaster.mode", "none"
            )
        if config_overrides:
            for k, v in config_overrides.items():
                ffx_config.set_nested_config(overrides_dict, k, v)
        if overrides_dict:
            ffx_args.extend(["-c", json.dumps(overrides_dict)])

        return [self.config.binary_path] + ffx_args + cmd

    def _on_device_address_change(
        self, target_addr: custom_types.TargetAddr
    ) -> None:
        """Callback method that gets invoked when device address changes.

        Args:
            target_addr: New target address of the device.
        """
        self._target_addr = target_addr

        if not self.is_available:
            _LOGGER.info(
                "FFX is marked unavailable on %s, so skipping FFX connection check on address change.",
                self._target_name,
            )
            return

        self.check_connection(
            timeout=_ADDRESS_CHANGE_CHECK_CONNECTION_TIMEOUT_SECS
        )
