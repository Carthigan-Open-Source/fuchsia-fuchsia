# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Provides methods for Host-(Fuchsia)Target interactions via Fastboot."""

import atexit
import logging
import os
import shutil
import stat
import tempfile
import time
from importlib import resources

from honeydew import affordances_capable, errors
from honeydew.auxiliary_devices.power_switch import (
    power_switch as power_switch_interface,
)
from honeydew.transports import transport
from honeydew.transports.fastboot import errors as fastboot_errors
from honeydew.transports.fastboot import types as fastboot_types
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx
from honeydew.transports.serial import serial as serial_interface
from honeydew.utils import common, host_shell, properties

_FASTBOOT_PATH_ENV_VAR = "HONEYDEW_FASTBOOT_OVERRIDE"
# Hold power off long enough for power rails and supply capacitors to discharge
# so the target performs a clean cold reset before serial fastboot entry.
_POWER_OFF_SLEEP_SECS = 15.0
# Duration to keep sending the serial fastboot keystroke ("f") after powering
# on the target so the bootloader catches it during early boot.
_SERIAL_BOOT_KEYSTROKE_DURATION_SECS = 10.0

_FASTBOOT_CMDS: dict[str, list[str]] = {
    "REBOOT_TO_FUCHSIA_MODE": ["reboot"],
    "CONTINUE_TO_FUCHSIA_MODE": ["continue"],
    "IS_IN_FASTBOOT_MODE": ["getvar", "serialno"],
}

_FFX_CMDS: dict[str, list[str]] = {
    "BOOT_TO_FASTBOOT_MODE": ["target", "reboot", "--bootloader"],
}

_LOGGER: logging.Logger = logging.getLogger(__name__)


# List all the private methods
def _get_fastboot_binary() -> str:
    """Returns the path to the `fastboot` binary.

    Prefers resolving from environment variable if provided; otherwise, extract
    from Python resource, set permissions to executable, and store on disk.

    Returns:
        Absolute path to `fastboot` binary.
    """
    bin_path: str | None = os.getenv(_FASTBOOT_PATH_ENV_VAR)
    if bin_path is not None:
        return bin_path
    try:
        # Import resources via the data package name specified in this library's
        # build definition.
        # If Honeydew is run outside of the build system, this package will not
        # be present so we wrap the import in a try-except block.
        # A py_data_package() subpackage, which Pyrefly doesn't see.
        # pylint: disable-next=import-outside-toplevel
        import honeydew.data as data  # pyrefly: ignore[missing-import]

        bin_fd = tempfile.NamedTemporaryFile(suffix="fastboot", delete=False)
        bin_path = bin_fd.name
        with resources.as_file(resources.files(data).joinpath("fastboot")) as f:
            shutil.copy2(f, bin_path)
            os.chmod(bin_path, os.stat(bin_path).st_mode | stat.S_IEXEC)
        atexit.register(lambda: os.unlink(bin_path))
    except ImportError as e:
        raise errors.HoneydewDataResourceError(
            "Failed to import data resource. If running outside of build system,"
            f" supply the `{_FASTBOOT_PATH_ENV_VAR}` environment variable.",
        ) from e
    return bin_path


def _remaining_timeout(
    deadline: float | None, timeout_message: str
) -> float | None:
    if deadline is None:
        return None
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise errors.HoneydewTimeoutError(timeout_message)
    return remaining


class Fastboot(transport.Transport):
    """Provides methods for Host-(Fuchsia)Target interactions via Fastboot.

    Args:
        device_name: Fuchsia device name.
        reboot_affordance: Object to RebootCapableDevice implementation.
        ffx_transport: Object to FFX transport interface implementation.
        fastboot_node_id: Fastboot Node ID.
    """

    def __init__(
        self,
        device_name: str,
        reboot_affordance: affordances_capable.RebootCapableDevice,
        ffx_transport: ffx.FFX,
        fastboot_node_id: str,
    ) -> None:
        self._device_name: str = device_name
        self._reboot_affordance: affordances_capable.RebootCapableDevice = (
            reboot_affordance
        )
        self.ffx: ffx.FFX = ffx_transport
        self._fastboot_binary: str = _get_fastboot_binary()
        self.verify_supported()
        self._fastboot_node_id: str = fastboot_node_id

    def verify_supported(self) -> None:
        """Verifies that fastboot is supported by the device.

        All Fuchsia devices support fastboot transport.
        """
        return

    # List all the public properties
    @properties.PersistentProperty
    def node_id(self) -> str:
        """Fastboot node id.

        Returns:
            Fastboot node value.
        """
        return self._fastboot_node_id

    # List all the public methods
    def boot_to_fastboot_mode(
        self,
        use_serial: bool = False,
        serial_transport: serial_interface.Serial | None = None,
        power_switch: power_switch_interface.PowerSwitch | None = None,
        timeout: float | None = None,
    ) -> None:
        """Boot the device to fastboot mode from fuchsia mode.

        Args:
            use_serial: Use serial port on the device to boot into Fastboot mode.
                If set to True, user need to also pass serial_transport and
                power_switch args so that device can be power cycled.
            serial_transport: Implementation of Serial interface.
            power_switch: Implementation of PowerSwitch interface.
            timeout: Maximum time in seconds for the whole operation. Must be
                positive and not NaN. If None (default) or positive infinity,
                no time limit is applied. Note that when `use_serial` is True,
                `power_switch` calls are not individually bounded by this
                timeout, and power cycling waits 15s between power_off and
                power_on (so positive timeouts <= 15s fail immediately with
                `HoneydewTimeoutError`).

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`, or required serial args
                are missing when `use_serial` is True.
            FuchsiaStateError: Invalid state to perform this operation.
            FuchsiaDeviceError: Failed to boot the device to fastboot mode.
            HoneydewTimeoutError: If timeout is set and the operation does not
                finish in time.
        """
        validated_timeout = common.validate_timeout_arg(timeout=timeout)
        timeout_message = (
            f"Timed out after {validated_timeout} seconds while booting "
            f"'{self._device_name}' into fastboot mode"
        )

        deadline: float | None = (
            None
            if validated_timeout is None
            else time.monotonic() + validated_timeout
        )

        # Note: Rebooting the device into fastboot mode using serial is mostly used when device is
        # in bad state. So Do not check if device is in Fuchsia mode and directly perform the
        # operation.
        if use_serial is False:
            try:
                self.wait_for_fuchsia_mode(timeout=validated_timeout)
            except errors.FuchsiaDeviceError as err:
                raise errors.FuchsiaStateError(
                    f"'{self._device_name}' is not in fuchsia mode to perform "
                    f"this operation."
                ) from err

        try:
            if use_serial:
                self._boot_to_fastboot_mode_using_serial(
                    serial_transport,
                    power_switch,
                    timeout=validated_timeout,
                )
            else:
                self._boot_to_fastboot_mode_using_ffx(
                    timeout=_remaining_timeout(deadline, timeout_message)
                )
        except errors.HoneydewTimeoutError:
            raise
        except errors.HoneydewError as err:
            raise errors.FuchsiaDeviceError(
                f"Failed to boot {self._device_name} into fastboot mode"
            ) from err

        self.wait_for_fastboot_mode(
            timeout=_remaining_timeout(deadline, timeout_message)
        )

    async def boot_to_fuchsia_mode(
        self,
        method: fastboot_types.BootToFuchsiaMethod = fastboot_types.BootToFuchsiaMethod.REBOOT,
    ) -> None:
        """Boot the device to fuchsia mode from fastboot mode.

        Args:
            method: Method to use to boot the device into Fuchsia mode. Defaults
                to BootToFuchsiaMethod.REBOOT.

        Raises:
            FuchsiaStateError: Invalid state to perform this operation.
            FuchsiaDeviceError: Failed to boot the device to fuchsia mode.
        """
        if not self.is_in_fastboot_mode():
            raise errors.FuchsiaStateError(
                f"'{self._device_name}' is not in fastboot mode to perform "
                f"this operation."
            )

        cmd = (
            _FASTBOOT_CMDS["CONTINUE_TO_FUCHSIA_MODE"]
            if method == fastboot_types.BootToFuchsiaMethod.CONTINUE
            else _FASTBOOT_CMDS["REBOOT_TO_FUCHSIA_MODE"]
        )

        try:
            self.ffx.notify_intentional_disconnect()
            self.run(cmd=cmd)
            self.wait_for_fuchsia_mode()
            await self._reboot_affordance.wait_for_online()
            await self._reboot_affordance.on_device_boot()
        except errors.HoneydewError as err:
            raise errors.FuchsiaDeviceError(
                f"Failed to reboot {self._device_name} to fuchsia mode from "
                f"fastboot mode"
            ) from err

    def is_in_fastboot_mode(self, timeout: float | None = None) -> bool:
        """Checks if device is in fastboot mode or not.

        Args:
            timeout: Maximum time in seconds to wait for `fastboot devices` to
                finish. Must be positive and not NaN. If None (default) or
                positive infinity, no time limit is applied.

        Returns:
            True if in fastboot mode, False otherwise.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            FastbootCommandError: Failed to check if device is in fastboot mode or not.
            HoneydewTimeoutError: If timeout is set and `fastboot devices`
                does not finish in time.
        """
        validated_timeout = common.validate_timeout_arg(timeout=timeout)
        _LOGGER.debug(
            "Checking if '%s' is in fastboot mode or not", self._device_name
        )
        try:
            output: str = (
                host_shell.run(
                    cmd=[
                        self._fastboot_binary,
                        "devices",
                    ],
                    timeout=validated_timeout,
                )
                or ""
            )
        except errors.HostCmdError as err:
            raise fastboot_errors.FastbootCommandError(
                f"Failed to check if {self._device_name} is in fastboot mode or not"
            ) from err

        fastboot_devices: list[str] = output.strip().split("\n")
        for fastboot_device in fastboot_devices:
            if self._fastboot_node_id.lower() in fastboot_device.lower():
                _LOGGER.info("'%s' is in fastboot mode", self._device_name)
                return True

        _LOGGER.info("'%s' is not in fastboot mode", self._device_name)
        return False

    def run(
        self,
        cmd: list[str],
        timeout: float | None = None,
    ) -> list[str]:
        """Executes and returns the output of `fastboot -s {node} {cmd}`.

        Args:
            cmd: Fastboot command to run.
            timeout: Maximum time in seconds for the whole operation, which
                first checks that the device is in fastboot mode and then runs
                the command. Must be positive and not NaN. If None (default) or
                positive infinity, no time limit is applied.

        Returns:
            Output of `fastboot -s {node} {cmd}`.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            FuchsiaStateError: Invalid state to perform this operation.
            FastbootCommandError: In case of failure.
            HoneydewTimeoutError: If timeout is set and the operation does not
                finish in time.
        """
        validated_timeout = common.validate_timeout_arg(timeout=timeout)
        deadline: float | None = (
            None
            if validated_timeout is None
            else time.monotonic() + validated_timeout
        )
        if not self.is_in_fastboot_mode(timeout=validated_timeout):
            raise errors.FuchsiaStateError(
                f"'{self._device_name}' is not in fastboot mode to perform "
                f"this operation."
            )

        cmd_timeout: float | None
        if deadline is None:
            cmd_timeout = None
        else:
            # Give the command only the time left after the fastboot mode
            # check, and do not start it if there is none.
            cmd_timeout = deadline - time.monotonic()
            if cmd_timeout <= 0:
                raise errors.HoneydewTimeoutError(
                    f"Timed out after {validated_timeout} seconds before running "
                    f"fastboot command {cmd} on '{self._device_name}'"
                )

        fastboot_cmd: list[str] = [
            self._fastboot_binary,
            "-s",
            self.node_id,
        ] + cmd

        try:
            output: str = (
                host_shell.run(
                    cmd=fastboot_cmd,
                    # fastboot cmd output is coming in stderr instead of stdout
                    capture_error_in_output=True,
                    timeout=cmd_timeout,
                )
                or ""
            )
            # Remove the last entry which will contain command execution time
            # 'Finished. Total time: 0.001s'
            return output.strip().split("\n")[:-1]

        except errors.HostCmdError as err:
            raise fastboot_errors.FastbootCommandError(err) from err

    def wait_for_fastboot_mode(self, timeout: float | None = None) -> None:
        """Wait for Fuchsia device to go to fastboot mode.

        Args:
            timeout: How long in sec to wait. Must be positive and not NaN. If
                None (default) or positive infinity, no timeout is set.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            errors.HoneydewTimeoutError: If device does not go to fastboot mode
                within specified timeout.
        """
        validated_timeout = common.validate_timeout_arg(timeout=timeout)
        _LOGGER.info("Waiting for %s to go fastboot mode...", self._device_name)
        if validated_timeout is None:
            common.wait_for_state_sync(
                state_fn=self.is_in_fastboot_mode,
                expected_state=True,
                timeout=None,
            )
            return

        deadline = time.monotonic() + validated_timeout

        def is_in_fastboot_mode() -> bool:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return False
            return self.is_in_fastboot_mode(timeout=remaining)

        common.wait_for_state_sync(
            state_fn=is_in_fastboot_mode,
            expected_state=True,
            timeout=validated_timeout,
        )

    def wait_for_fuchsia_mode(self, timeout: float | None = None) -> None:
        """Wait for Fuchsia device to go to fuchsia mode.

        Args:
            timeout: How long in sec to wait. Must be positive and not NaN. If
                None (default) or positive infinity, no timeout is set.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            errors.HoneydewTimeoutError: If device does not go to fuchsia mode
                within specified timeout.
            errors.DeviceNotConnectedError: If timeout is None or positive
                infinity and FFX fails to reach the target.
            ffx_errors.FfxCommandError: In case of other FFX command failure.
        """
        validated_timeout = common.validate_timeout_arg(timeout=timeout)
        _LOGGER.info("Waiting for %s to go fuchsia mode...", self._device_name)
        timeout_message = (
            f"Timeout occurred while waiting for '{self._device_name}' to go "
            f"to fuchsia mode"
        )

        include_target_name = not self._reboot_affordance.is_static_address
        try:
            self.ffx.wait_for_rcs_connection(
                include_target_name=include_target_name,
                timeout=validated_timeout,
            )
        except errors.DeviceNotConnectedError as err:
            # wait_for_rcs_connection() reports an expired timeout as
            # DeviceNotConnectedError; keep raising HoneydewTimeoutError as
            # documented above.
            if validated_timeout is None:
                raise
            raise errors.HoneydewTimeoutError(timeout_message) from err
        _LOGGER.info("%s is in fuchsia mode...", self._device_name)

    # List all the private methods
    def _boot_to_fastboot_mode_using_ffx(
        self, timeout: float | None = None
    ) -> None:
        """Boot the device to fastboot mode using FFX.

        Args:
            timeout: Maximum time in seconds to wait for the FFX command. If
                None (default), no time limit is applied.
        """
        _LOGGER.info(
            "Lacewing is booting the following device to fastboot mode: %s",
            self._device_name,
        )
        self.ffx.notify_intentional_disconnect()
        try:
            self.ffx.run(
                cmd=_FFX_CMDS["BOOT_TO_FASTBOOT_MODE"], timeout=timeout
            )
        except ffx_errors.FfxCommandError:
            # Command is expected to fail as device reboots immediately
            pass

    # TODO(b/359261703): Once issue is resolved, remove `| None` from type hint for `serial_transport` and `power_switch`
    def _boot_to_fastboot_mode_using_serial(
        self,
        serial_transport: serial_interface.Serial | None,
        power_switch: power_switch_interface.PowerSwitch | None,
        timeout: float | None = None,
    ) -> None:
        """Boot the device to fastboot mode using serial.

        Args:
            serial_transport: Implementation of Serial interface.
            power_switch: Implementation of PowerSwitch interface.
            timeout: Maximum time in seconds for booting into fastboot mode
                using serial. Must be positive and not NaN. If None (default)
                or positive infinity, no time limit is applied.

        Raises:
            ValueError: Invalid args sent (including NaN or `timeout <= 0`).
            HoneydewTimeoutError: If timeout is set and expires before or while
                sending the serial boot keystrokes.
        """
        if power_switch is None or serial_transport is None:
            raise ValueError(
                f"'power_switch' and 'serial_transport' args need to be provided to reboot "
                f"'{self._device_name}' into Fastboot using Serial"
            )

        validated_timeout = common.validate_timeout_arg(timeout=timeout)
        timeout_message = (
            f"Timed out after {validated_timeout} seconds while booting "
            f"'{self._device_name}' into fastboot mode using serial"
        )
        if (
            validated_timeout is not None
            and validated_timeout <= _POWER_OFF_SLEEP_SECS
        ):
            raise errors.HoneydewTimeoutError(timeout_message)

        deadline: float | None = (
            None
            if validated_timeout is None
            else time.monotonic() + validated_timeout
        )

        # Note: Rebooting the device into fastboot mode using serial is mostly used when device is
        # in bad state. So Do not check if device is in Fuchsia mode and directly perform the operation

        self.ffx.notify_intentional_disconnect()

        _LOGGER.info("Powering off %s...", self._device_name)
        power_switch.power_off()

        # Wait between power off and power on so power rails and supply
        # capacitors fully discharge; without this delay, infra/DMC runs have
        # left targets powered on and missed serial fastboot keystrokes.
        _LOGGER.info(
            "Waiting %.1fs after powering off %s so power rails discharge "
            "before powering on...",
            _POWER_OFF_SLEEP_SECS,
            self._device_name,
        )
        time.sleep(_POWER_OFF_SLEEP_SECS)

        _LOGGER.info("Powering on %s...", self._device_name)
        power_switch.power_on()

        _LOGGER.info(
            "Lacewing is booting the following device to fastboot mode: %s",
            self._device_name,
        )

        now = time.monotonic()
        if deadline is not None:
            if deadline <= now:
                raise errors.HoneydewTimeoutError(timeout_message)
            send_end_time = min(
                now + _SERIAL_BOOT_KEYSTROKE_DURATION_SECS, deadline
            )
        else:
            send_end_time = now + _SERIAL_BOOT_KEYSTROKE_DURATION_SECS

        while (now := time.monotonic()) < send_end_time:
            serial_transport.send(
                cmd="f",
                timeout=None if deadline is None else deadline - now,
            )
            # Do not send continuously, it will fill buffers very quickly
            time.sleep(0.2)
