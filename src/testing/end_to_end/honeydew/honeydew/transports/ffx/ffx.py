# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""ABC with methods for Host-(Fuchsia)Target interactions via FFX."""

import abc
import subprocess
from typing import Any

from honeydew.transports import transport
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.ffx.types import (
    MachineFormat,
    TargetInfoData,
)
from honeydew.typing import custom_types
from honeydew.utils import properties

# Default timeout for `FfxImpl.__init__()` / `FFXWithMonitor.__init__()`,
# bounding initial USB address refresh and RCS connectivity check so an
# unreachable target does not hang indefinitely with `ffx target wait --timeout 0`.
DEFAULT_INIT_TIMEOUT_SECS = 30.0

# Default timeout for `get_target_address()`, bounding target address
# resolution and polling when waiting for a specific address family (IP or USB)
# to appear in `ffx target list`.
DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS = 30.0

# Default timeout for `get_target_status()` (`ffx target status`).
# 30 seconds provides sufficient headroom for FFX discovery and SSH connection
# attempts when the target is reachable, while preventing unbounded hangs when
# the target is offline.
DEFAULT_TARGET_STATUS_TIMEOUT_SECS = 30.0

# Default timeout for `notify_intentional_disconnect()`
# (`ffx monitor intentional-disconnect`). Since notifying ffx monitor is
# best-effort (ffx monitor may not even be running), cap execution time so it
# cannot hang the test workflow.
DEFAULT_NOTIFY_INTENTIONAL_DISCONNECT_TIMEOUT_SECS = 15.0


class FFX(transport.Transport):
    """ABC with methods for Host-(Fuchsia)Target interactions via FFX."""

    @properties.PersistentProperty
    @abc.abstractmethod
    def config(self) -> ffx_config.FfxConfigData:
        """Returns the FFX configuration associated with this instance of FFX
        object.

        Returns:
            FfxConfigData
        """

    @properties.PersistentProperty
    @abc.abstractmethod
    def serial_number(self) -> str | None:
        """Returns the device serial number from FFX target show.

        Returns:
            Serial number if available, else None.
        """

    @abc.abstractmethod
    def check_connection(self, timeout: float | None = None) -> None:
        """Checks the FFX connection from host to Fuchsia device.

        Args:
            timeout: Maximum time in seconds to wait for the connection. Must
                be positive and not NaN. If None (default) or positive
                infinity, waits indefinitely.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            FfxConnectionError: If FFX connection check fails, including when
                `timeout` expires.
        """

    @abc.abstractmethod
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

    @abc.abstractmethod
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

    @abc.abstractmethod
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

    @abc.abstractmethod
    def get_target_address(
        self,
        refresh: bool = False,
        timeout: float | None = DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS,
    ) -> custom_types.TargetAddr:
        """Returns the target's address, resolving and caching it if needed.

        Args:
            refresh: Pass True after operations that may change the target's
                address (such as reboots or USB disconnects) to bypass any
                cached address, re-query FFX, and wait for the target and its
                expected address family to reappear if transiently absent. If
                False (default), returns the cached address when available or
                performs a one-shot initial lookup.
            timeout: Maximum time in seconds to wait for target address
                resolution to finish (including retries when `refresh=True`).
                Defaults to `DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS`. If None, no
                time limit is applied.

        Returns:
            The resolved TargetAddr.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
            FfxCommandError: If the target address cannot be resolved or parsed.
        """

    @abc.abstractmethod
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

    @abc.abstractmethod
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

    @abc.abstractmethod
    def get_target_status(
        self, timeout: float | None = DEFAULT_TARGET_STATUS_TIMEOUT_SECS
    ) -> str:
        """Returns FFX target status.

        Args:
            timeout: Maximum time in seconds to wait for the FFX command to
                finish. Defaults to `DEFAULT_TARGET_STATUS_TIMEOUT_SECS`. Must
                be positive and not NaN. If None, no time limit is applied.

        Returns:
            Output of FFX command when capture_output is set to True, otherwise
            an empty string.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            FfxTargetStatusError: In case of HostCmdError.
            FfxTimeoutError: If timeout is set and the FFX command does not
                finish in time.
        """

    @abc.abstractmethod
    def notify_intentional_disconnect(
        self,
        timeout: float
        | None = DEFAULT_NOTIFY_INTENTIONAL_DISCONNECT_TIMEOUT_SECS,
    ) -> None:
        """Best-effort notification to the FFX monitor of an upcoming intentional disconnect.

        Timeouts and other `HoneydewError` failures are logged and suppressed
        rather than raised.

        Args:
            timeout: Maximum time in seconds to wait for the monitor check and
                `ffx monitor intentional-disconnect` command to finish.
                Defaults to `DEFAULT_NOTIFY_INTENTIONAL_DISCONNECT_TIMEOUT_SECS`.
                Must be positive and not NaN. If None, no time limit is
                applied.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
        """

    @abc.abstractmethod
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
            timeout: Timeout to wait for the ffx command to return. Must be
                positive and not NaN. By default, timeout is not set.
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
                if the command fails or times out. Defaults to True.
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

    @abc.abstractmethod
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

    @abc.abstractmethod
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

    @abc.abstractmethod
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

    @abc.abstractmethod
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

    @abc.abstractmethod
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

    @abc.abstractmethod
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
