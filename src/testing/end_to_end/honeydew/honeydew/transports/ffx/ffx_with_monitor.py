# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""FFX transport using `ffx monitor` for Host-Target status interactions."""

import json
import logging
import time
from dataclasses import asdict
from datetime import timedelta
from typing import Any

from honeydew import errors
from honeydew.affordances_capable import FuchsiaDeviceAddressChange
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_interface
from honeydew.transports.ffx import ffx_impl
from honeydew.transports.ffx.types import (
    MonitorTargetInfo,
)
from honeydew.typing import custom_types
from honeydew.utils.deadline import deadline_from_timeout, step_timeout

_FFX_MONITOR_CMDS: dict[str, list[str]] = {
    "MONITOR_STATUS": ["monitor", "status"],
}

_LOGGER: logging.Logger = logging.getLogger(__name__)

# Maximum time to wait for `ffx monitor` to observe a disconnection that has
# already been confirmed by querying the target directly.
_MONITOR_DISCONNECTION_TIMEOUT_SECS: float = 30.0
# Delay between `ffx monitor status` polls while waiting for the monitor to
# observe a change in connection state.
_MONITOR_CONNECTION_POLL_INTERVAL_SECS: float = 0.5


class FFXWithMonitor(ffx_impl.FfxImpl):
    """Provides methods for Host-(Fuchsia)Target interactions via FFX with `ffx monitor`.

    # FFX monitor session management:
    # For infra runs, ffx monitor session is started and managed by botanist.
    # Currently it is not started by default and is only started on a
    # specific builder basis. But once ffx monitor is thoroughly tested, it
    # will be started by default on all infra builders.
    #
    # For local runs, ffx monitor eventually will be started and managed by
    # `fx test`. Until this support is added (b/455924189), local users would
    # have to manually start monitors through `ffx monitor start`.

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
        FfxMonitorNotRunningError: If no running monitor is detected.
        FfxConnectionError: In case of failed to check FFX connection,
            including when `DEFAULT_INIT_TIMEOUT_SECS` expires.
        FfxCommandError: In case of failure.
    """

    def __init__(
        self,
        target_name: str,
        config_data: ffx_config.FfxConfigData,
        target_addr: custom_types.TargetAddr | None = None,
        device_address_change: FuchsiaDeviceAddressChange | None = None,
    ) -> None:
        _LOGGER.info("Using FFXWithMonitor for target %s", target_name)
        super().__init__(
            target_name=target_name,
            config_data=config_data,
            target_addr=target_addr,
            device_address_change=device_address_change,
        )

    def check_connection(self, timeout: float | None = None) -> None:
        """Checks the FFX connection from host to Fuchsia device.

        Args:
            timeout: Maximum time in seconds budgeted across verifying the
                running monitor and waiting for RCS connection. Must be
                positive and not NaN. If None (default) or positive infinity,
                waits indefinitely.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            FfxMonitorNotRunningError: If no running monitor is detected.
            FfxConnectionError: If FFX connection check fails, including when
                `timeout` expires while checking for a running monitor.
        """
        deadline = deadline_from_timeout(timeout)
        timeout_message = (
            f"Timed out after {timeout}s checking for a running FFX monitor "
            f"for {self._target_name}"
        )
        monitor_running = self._check_running_monitor(
            timeout=step_timeout(
                deadline,
                message=timeout_message,
                exception_type=ffx_errors.FfxConnectionError,
            )
        )
        remaining_timeout = step_timeout(
            deadline,
            message=timeout_message,
            exception_type=ffx_errors.FfxConnectionError,
        )
        if not monitor_running:
            raise ffx_errors.FfxMonitorNotRunningError(
                "No running monitor detected."
            )
        super().check_connection(timeout=remaining_timeout)

    def get_target_info_from_target_list(
        self, timeout: float | None = None
    ) -> dict[str, Any]:
        """Executed and returns the target status from `ffx monitor status`.

        For monitor, the "targets" field of `ffx monitor status`
        response is identical with `ffx target list`, so they can share
        the same format.

        Args:
            timeout: Maximum time in seconds to wait for `ffx monitor status`
                to finish. If None (default), no time limit is applied.

        Returns:
            Target status dictionary from `ffx monitor status`.

        Raises:
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of FFX command failure.
        """
        return asdict(self._get_target_status_from_monitor(timeout=timeout))

    def get_target_name(self, timeout: float | None = None) -> str:
        """Returns the target name.

        Args:
            timeout: Maximum time in seconds to wait for `ffx monitor status`
                to finish. If None (default), no time limit is applied.

        Returns:
            Target name.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        target = self._get_target_status_from_monitor(timeout=timeout)
        return target.nodename

    def get_target_address(
        self,
        refresh: bool = False,
        timeout: float
        | None = (ffx_interface.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS),
    ) -> custom_types.TargetAddr:
        """Returns the target's address from `ffx monitor status`.

        Args:
            refresh: Unused in FFXWithMonitor (monitor status is queried directly).
            timeout: Maximum time in seconds to wait for `ffx monitor status`
                to finish. Defaults to `DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS`.
                If None, no time limit is applied.

        Returns:
            TargetAddr from `ffx monitor status`.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        monitor_target = self._get_target_status_from_monitor(timeout=timeout)
        if not monitor_target.addresses:
            raise ffx_errors.FfxCommandError(
                f"No addresses found for target '{self._target_name}' in monitor status"
            )
        return monitor_target.addresses[0]

    def get_target_board(self, timeout: float | None = None) -> str:
        """Returns the target's board.

        Args:
            timeout: Maximum time in seconds to wait for `ffx monitor status`
                to finish. If None (default), no time limit is applied.

        Returns:
            Target's board.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        target = self._get_target_status_from_monitor(timeout=timeout)
        if target.rcs_state != "Y":
            raise errors.DeviceNotConnectedError(
                f"{self._target_name} is not connected to host"
            )
        return target.target_type.split(".")[1]

    def get_target_product(self, timeout: float | None = None) -> str:
        """Returns the target's product.

        Args:
            timeout: Maximum time in seconds to wait for `ffx monitor status`
                to finish. If None (default), no time limit is applied.

        Returns:
            Target's product.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: In case of other FFX command failure.
        """
        target = self._get_target_status_from_monitor(timeout=timeout)
        if target.rcs_state != "Y":
            raise errors.DeviceNotConnectedError(
                f"{self._target_name} is not connected to host"
            )
        return target.target_type.split(".", maxsplit=1)[0]

    def wait_for_rcs_connection(
        self,
        include_target_name: bool = False,
        timeout: float | None = None,
    ) -> None:
        """Wait until FFX is able to establish a RCS connection to the target.

        Args:
            include_target_name: Unused in FFXWithMonitor (monitor always queries by target name).
            timeout: Maximum time in seconds to wait for the RCS connection.
                Must be positive and not NaN. If None (default) or positive
                infinity, waits indefinitely.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            FfxTimeoutError: If the target does not connect within the
                timeout.
            FfxCommandError: In case of other FFX command failure.
        """
        deadline = deadline_from_timeout(timeout)
        timeout_message = (
            f"{self._target_name} did not connect to host within {timeout} "
            f"seconds."
        )
        _LOGGER.info("Waiting for %s to connect to host...", self._target_name)
        while True:
            poll_timeout = step_timeout(
                deadline,
                message=timeout_message,
                exception_type=ffx_errors.FfxTimeoutError,
            )
            try:
                target = self._get_target_status_from_monitor(
                    timeout=poll_timeout
                )
            except ffx_errors.FfxTimeoutError as err:
                # The poll only gets the time left, so it timing out means the
                # wait did.
                raise ffx_errors.FfxTimeoutError(timeout_message) from err
            if target.target_state == "Product" and target.rcs_state == "Y":
                _LOGGER.info("%s is connected to host", self._target_name)
                return
            sleep_secs = step_timeout(
                deadline,
                _MONITOR_CONNECTION_POLL_INTERVAL_SECS,
                message=timeout_message,
                exception_type=ffx_errors.FfxTimeoutError,
            )
            assert sleep_secs is not None  # Set because step_cap is.
            time.sleep(sleep_secs)

    def wait_for_rcs_disconnection(
        self,
        timeout: float | None = None,
    ) -> None:
        """Wait until FFX observes that the RCS connection to the target has been disconnected.

        In addition to confirming the disconnection by querying the target
        directly, this waits for `ffx monitor` to observe the disconnection.
        Otherwise, a subsequent `wait_for_rcs_connection()` may observe stale
        monitor state from before the disconnection and return immediately,
        e.g. while the target is still rebooting.

        If the monitor does not observe the disconnection within
        `_MONITOR_DISCONNECTION_TIMEOUT_SECS` (or the remaining `timeout`), a
        warning is logged and this method returns.

        Args:
            timeout: Maximum time in seconds to wait for the RCS disconnection.
                Must be positive and not NaN. If None (default) or positive
                infinity, waits indefinitely for the target to disconnect and
                up to `_MONITOR_DISCONNECTION_TIMEOUT_SECS` for `ffx monitor`
                to observe it.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If the target does not disconnect within the
                timeout.
            FfxCommandError: In case of other FFX command failure.
        """
        deadline = deadline_from_timeout(timeout)
        super().wait_for_rcs_disconnection(timeout=timeout)

        _LOGGER.info(
            "Waiting for ffx monitor to observe that %s disconnected...",
            self._target_name,
        )
        monitor_deadline = deadline.subdeadline_with_timeout(
            timedelta(seconds=_MONITOR_DISCONNECTION_TIMEOUT_SECS)
        )

        def _give_up() -> None:
            _LOGGER.warning(
                "ffx monitor did not observe that %s disconnected within "
                "%s seconds or the remaining timeout.",
                self._target_name,
                _MONITOR_DISCONNECTION_TIMEOUT_SECS,
            )

        while True:
            # Best effort: give up with a warning, not an error, once the
            # time is used up.
            poll_timeout = monitor_deadline.remaining_seconds()
            if poll_timeout is not None and poll_timeout <= 0:
                _give_up()
                return
            try:
                target = self._get_target_status_from_monitor(
                    timeout=poll_timeout
                )
            except ffx_errors.FfxTimeoutError as err:
                _LOGGER.debug("Error polling monitor status: %s", err)
                _give_up()
                return
            if not (
                target.target_state == "Product" and target.rcs_state == "Y"
            ):
                _LOGGER.info(
                    "ffx monitor observed that %s disconnected",
                    self._target_name,
                )
                return
            remaining = monitor_deadline.remaining_seconds()
            if remaining is not None and remaining <= 0:
                _give_up()
                return
            time.sleep(
                _MONITOR_CONNECTION_POLL_INTERVAL_SECS
                if remaining is None
                else min(_MONITOR_CONNECTION_POLL_INTERVAL_SECS, remaining)
            )

    def _get_target_status_from_monitor(
        self, timeout: float | None = None
    ) -> MonitorTargetInfo:
        """Gets the status information of the target node from 'ffx monitor status'.

        This method is valid only when 'ffx monitor start` session was running
        for this target. It parses the output of `ffx --machine json monitor status`
        to find the dictionary corresponding to the current target node.

        This method will only provide status information when the Ffx object
        node name is provided.

        Args:
            timeout: Maximum time in seconds to wait for `ffx monitor status`
                to finish. If None (default), no time limit is applied.

        Returns:
            A MonitorTargetInfo containing the status information of the target
            node, an empty MonitorTargetInfo if the target is not found in the
            monitor output.
        """
        cmd = _FFX_MONITOR_CMDS["MONITOR_STATUS"]
        # Skip `ffx target status` triage on failure: `FfxImpl.get_target_status()`
        # calls `generate_ffx_cmd(include_target=True)` -> `get_target_address()`,
        # which in `FFXWithMonitor` calls back into this method and would recurse
        # indefinitely.
        statuses = self.run(
            cmd=cmd,
            include_target=False,
            log_status_on_failure=False,
            timeout=timeout,
        )
        targets = json.loads(statuses).get("targets", [])
        for target in targets:
            if target["nodename"] == self._target_name:
                addresses = []
                for addr in target.get("addresses", []):
                    ssh_port = addr["ssh_port"]
                    if ssh_port == 0:
                        ssh_port = None

                    addresses.append(
                        custom_types.IpPort(ip=addr["ip"], port=ssh_port)
                    )
                target["addresses"] = addresses
                return MonitorTargetInfo(
                    **target
                )  # pytype: disable=wrong-arg-types
        return MonitorTargetInfo()
