# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Abstract base class for controlling usb power hub hardware."""

import abc
import contextlib
import enum
import logging
import math
import time
from collections.abc import Iterator, Mapping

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

    def power_off_for(self, duration: float) -> None:
        """Turns off USB power for `duration` seconds and then turns it on.

        Args:
            duration: Positive duration in seconds to keep USB power off.

        Raises:
            UsbPowerHubError: If `duration` is invalid, or if powering off/on
                fails.
        """
        validate_power_off_duration(duration)
        with self.power_off_on():
            time.sleep(duration)

    @contextlib.contextmanager
    def power_off_on(self) -> Iterator[None]:
        """Context manager that turns off USB power on entry and back on at exit.

        Calls `power_off()` on entry and guarantees `power_on()` is called on
        exit in a `finally` block.

        Raises:
            UsbPowerHubError: If powering off or powering on fails.
        """
        try:
            self.power_off()
            yield
        finally:
            self.power_on()


def validate_power_off_duration(duration: float) -> None:
    """Validates a `power_off_for()` duration in seconds.

    Args:
        duration: Duration in seconds. Must be a positive finite number.

    Raises:
        UsbPowerHubError: If `duration` is invalid.
    """
    if (
        isinstance(duration, bool)
        or not isinstance(duration, (int, float))
        or not math.isfinite(duration)
        or duration <= 0
    ):
        raise UsbPowerHubError(
            f"Invalid power-off duration '{duration}': expected a positive "
            "finite number of seconds."
        )
