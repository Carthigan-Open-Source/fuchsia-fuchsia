# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""UsbPower auxiliary device implementation using DMC."""

import enum
import logging
import os
import platform
import typing

from honeydew import errors
from honeydew.auxiliary_devices.usb_power_hub import (
    errors as usb_power_hub_errors,
)
from honeydew.auxiliary_devices.usb_power_hub import (
    usb_power_hub,
)
from honeydew.utils import host_shell

_LOGGER: logging.Logger = logging.getLogger(__name__)

DMC_PATH_KEY: str = "DMC_PATH"

_UNSUPPORTED_USB_ROLE_ERROR_MARKERS = (
    "usb role control is not supported",
    "unsupported usb role",
    "code = unimplemented",
    "unknown command `set-usb-role`",
)


def _dmc_role_arg(role: usb_power_hub.UsbRole) -> str:
    # Temporary translation to the current `dmc set-usb-role` CLI flags until
    # dmc adopts the hardware-agnostic role names.
    match role:
        case usb_power_hub.UsbRole.OPEN:
            return "open"
        case usb_power_hub.UsbRole.DEBUG:
            return "debug1"
        case usb_power_hub.UsbRole.HOST:
            return "host-rd"
        case usb_power_hub.UsbRole.SINK:
            return "sink-rp3a"
        case usb_power_hub.UsbRole.VBUSLESS_SINK:
            return "vbusless-rp"
    typing.assert_never(role)


def _is_unsupported_usb_role_error(err: errors.HostCmdError) -> bool:
    err_lower = str(err).lower()
    return any(
        marker in err_lower for marker in _UNSUPPORTED_USB_ROLE_ERROR_MARKERS
    )


class UsbPowerState(enum.StrEnum):
    """Different power states supported by `dmc set-usb-power-state`."""

    ON = "on"
    OFF = "off"


class UsbPowerHubUsingDmc(usb_power_hub.UsbPowerHub):
    """UsbPowerHub auxiliary device implementation using DMC.

    Note: `UsbPowerHubUsingDmc` is implemented to do power off/on the usb for a
    Fuchsia device that is hosted in Fuchsia Infra labs and Fuchsia Infra
    workflows are different from local workflows. As a result,
    `UsbPowerHubUsingDmc` will only work for FuchsiaInfra labs and will not work
    for local set ups or any other setups for that matter.

    Args:
        device_name: Device name returned by `ffx target list`.

    Raises:
        errors.NotSupportedError: If `DMC_PATH` is not set in the environment.
    """

    def __init__(self, device_name: str) -> None:
        super().__init__()
        self._name: str = device_name

        try:
            self._dmc_path: str = os.environ[DMC_PATH_KEY]
        except KeyError as error:
            raise errors.NotSupportedError(
                f"{DMC_PATH_KEY} environmental variable is not set on "
                f"{platform.node()}"
            ) from error

    # List all the public methods
    def power_off(self) -> None:
        """Turns off the usb power to the Fuchsia device.

        Raises:
            UsbPowerHubError: In case of failure.
        """
        _LOGGER.info("Powering off usb for %s...", self._name)
        self._run(
            command=self._generate_dmc_usb_power_state_cmd(
                power_state=UsbPowerState.OFF
            )
        )
        _LOGGER.info("Successfully powered off usb for %s...", self._name)

    def power_on(self) -> None:
        """Turns on the usb power to the Fuchsia device.

        Raises:
            UsbPowerHubError: In case of failure.
        """
        _LOGGER.info("Powering on usb for %s...", self._name)
        self._run(
            command=self._generate_dmc_usb_power_state_cmd(
                power_state=UsbPowerState.ON
            )
        )
        _LOGGER.info("Successfully powered on usb for %s...", self._name)

    def set_usb_role(self, role: usb_power_hub.UsbRole) -> None:
        """Sets the USB role for the Fuchsia device via DMC.

        Args:
            role: Target USB port role.

        Raises:
            errors.NotSupportedError: If DMC or the target hub does not support
                USB role switching or the requested role.
            UsbPowerHubError: In case of failure.
        """
        _LOGGER.info("Setting usb role to %s for %s...", role, self._name)
        try:
            host_shell.run(cmd=self._generate_dmc_usb_role_cmd(role=role))
        except errors.HostCmdError as err:
            if _is_unsupported_usb_role_error(err):
                raise errors.NotSupportedError(
                    f"USB role '{role}' is not supported for "
                    f"'{self._name}': {err}"
                ) from err
            raise usb_power_hub_errors.UsbPowerHubError(err) from err
        _LOGGER.info(
            "Successfully set usb role to %s for %s...", role, self._name
        )

    def _generate_dmc_usb_role_cmd(
        self, role: usb_power_hub.UsbRole
    ) -> list[str]:
        """Generates the DMC `set-usb-role` command for `host_shell.run()`."""
        return [
            self._dmc_path,
            "set-usb-role",
            "-nodename",
            self._name,
            "-role",
            _dmc_role_arg(role),
        ]

    def _generate_dmc_usb_power_state_cmd(
        self, power_state: UsbPowerState
    ) -> list[str]:
        """Helper method that takes the UsbPowerState and generates the DMC
        power_state command in the format accepted by `_run()` method.

        Args:
            power_state: UsbPowerState

        Returns:
            DMC power_state command
        """
        return (
            f"{self._dmc_path} set-usb-power-state "
            f"-nodename {self._name} "
            f"-state {power_state}"
        ).split()

    def _run(self, command: list[str]) -> None:
        """Helper method to run a command and returns the output.

        Args:
            command: Command to run.

        Raises:
            UsbPowerHubError: In case of failure.
        """
        try:
            host_shell.run(cmd=command)
        except errors.HostCmdError as err:
            raise usb_power_hub_errors.UsbPowerHubError(err) from err
