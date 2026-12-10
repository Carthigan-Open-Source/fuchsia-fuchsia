# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Abstract base class for controlling usb power hub hardware."""

import abc
import enum
import logging
from collections.abc import Mapping

from honeydew import errors
from honeydew.auxiliary_devices import config as aux_config

_LOGGER: logging.Logger = logging.getLogger(__name__)


@enum.unique
class UsbRole(enum.StrEnum):
    """Hardware-agnostic USB port roles supported by compatible hubs."""

    # Unplugged / open port state (CC, VBUS, and data lines disconnected).
    OPEN = "open"
    # Lab debug role with host debug connectivity attached.
    DEBUG = "debug"
    # Present a peripheral on the hub so the DUT enters USB Host mode.
    HOST = "host"
    # Standard USB Sink role (DUT acts as a USB peripheral with VBUS present).
    SINK = "sink"
    # USB Sink role presentation with VBUS disconnected (CC-only attach).
    VBUSLESS_SINK = "vbusless-sink"


class UsbPowerHubError(Exception):
    """Exception class for UsbPowerHub relates error."""

    def __init__(self, msg: str | Exception) -> None:
        """Inits UsbPowerHubError with 'msg' (an error message string).

        Args:
            msg: an error message string or an Exception instance.

        Note: Additionally, logs 'msg' to debug log level file.
        """
        super().__init__(msg)
        _LOGGER.debug(repr(self), exc_info=True)


class UsbPowerHub(abc.ABC):
    """Abstract base class for usb power hub hardware."""

    @classmethod
    def from_config(
        cls,
        device_config: Mapping[str, object] | None = None,
    ) -> UsbPowerHub | None:
        """Returns the USB power hub configured in `device_config`, if any.

        Resolves `device_config["auxiliary_devices"]["usb_power_hub"]`
        (`hardware`, `implementation`) in the testbed config, when present.

        Args:
            device_config: Honeydew or Mobly controller config dictionary for
                the device.

        Returns:
            The configured `UsbPowerHub` instance, or `None` if none is
            configured.

        Raises:
            UsbPowerHubError: If the configuration is invalid, or the
                configured implementation cannot be loaded or is not a concrete
                subclass of `UsbPowerHub`.
        """
        return aux_config.create_device_from_config(
            device_config=device_config,
            device_key="usb_power_hub",
            expected_type=cls,
            error_cls=UsbPowerHubError,
        )

    # List all the public methods
    @abc.abstractmethod
    def power_off(self) -> None:
        """Turns off USB power to the device.

        Raises:
            UsbPowerHubError: In case of failure.
        """

    @abc.abstractmethod
    def power_on(self) -> None:
        """Turns on USB power to the device.

        Raises:
            UsbPowerHubError: In case of failure.
        """

    def set_usb_role(self, role: UsbRole) -> None:
        """Sets the USB port role for the device.

        Args:
            role: Target USB port role.

        Raises:
            errors.NotSupportedError: If this hub implementation does not
                support USB role switching or the requested role.
            UsbPowerHubError: In case of failure.
        """
        raise errors.NotSupportedError(
            f"{type(self).__name__} does not support setting USB role "
            f"(requested: {role})"
        )
