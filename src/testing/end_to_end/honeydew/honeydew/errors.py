# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Contains errors raised by Honeydew."""

import logging
import typing

import fuchsia_controller_py as fcp

_LOGGER: logging.Logger = logging.getLogger(__name__)

# Exceptions raised by Fuchsia-Controller and FIDL calls on failure to talk to
# the device. See:
# - `FcTransportStatus`: raised by the native Fuchsia-Controller bindings
#   (`set_python_exception()` in
#   //src/developer/fuchsia-controller/cpp/fuchsia_controller_internal/mod.cc).
# - `ZxStatus`: raised by FIDL calls when the channel is closed with an epitaph
#   (`EpitaphError` in
#   //src/developer/fuchsia-controller/python/fidl/_fidl_common.py).
FIDL_ERRORS: tuple[type[Exception], type[Exception]] = (
    fcp.FcTransportStatus,
    fcp.ZxStatus,
)

# Exception types that the retry helpers in `honeydew.utils.common` and
# `honeydew.utils.control_flows` re-raise instead of retrying. Test frameworks
# register their control-flow signals here (e.g. `mobly_controller` registers
# `mobly.signals.TestSignal`) so that a test abort or timeout stops a retry
# loop, without Honeydew depending on the framework.
_non_retriable_errors: tuple[type[BaseException], ...] = ()


def register_non_retriable_errors(*error_types: type[BaseException]) -> None:
    """Makes Honeydew's retry helpers re-raise error_types without retrying."""
    global _non_retriable_errors
    _non_retriable_errors = tuple(
        dict.fromkeys(_non_retriable_errors + error_types)
    )


def non_retriable_errors() -> tuple[type[BaseException], ...]:
    """Returns the registered error types that must not be retried."""
    return _non_retriable_errors


class HoneydewError(Exception):
    """Base exception for Honeydew module.

    More specific exceptions will be created by inheriting from this exception.
    """

    def __init__(self, msg: str | Exception, *args: typing.Any) -> None:
        """Inits HoneydewError with 'msg' (an error message string).

        Args:
            msg: an error message string or an Exception instance.
            args: positional arguments formatted into msg.

        Note: Additionally, logs the error to debug log level file.
        """
        super().__init__(msg, *args)
        _LOGGER.debug(repr(self), exc_info=True)


class ConfigError(HoneydewError):
    """Exception for reporting invalid config passed to Honeydew."""


class HostCmdError(HoneydewError):
    """Exception for reporting host command failures."""


class HoneydewTimeoutError(HoneydewError):
    """Exception for timeout based raised by Honeydew.

    Every Honeydew timeout error (e.g. `AdbTimeoutError`, `FfxTimeoutError`,
    `HttpTimeoutError`) inherits from this class, so callers can catch all of
    them with `except HoneydewTimeoutError`.

    Note: Honeydew timeout errors intentionally do not inherit from the
    built-in `TimeoutError`, which is a subclass of `OSError`. Otherwise any
    `except OSError:` block around a Honeydew call would also catch, and could
    silently swallow, Honeydew timeouts.
    """


class TransportError(HoneydewError):
    """Exception for errors raised by Honeydew transports."""


class HttpRequestError(TransportError):
    """Exception for errors raised by HTTP requests running on host machine."""


class HttpTimeoutError(HttpRequestError, HoneydewTimeoutError):
    """Exception for errors raised by HTTP requests timing out on host machine."""


class HealthCheckError(HoneydewError):
    """Raised when health_check fails."""


class TransportConnectionError(TransportError):
    """Raised when transport's check_connection fails."""


class HoneydewDataResourceError(HoneydewError):
    """Raised when Honeydew fails to fetch its data resources."""


class FuchsiaStateError(HoneydewError):
    """Exception for state errors."""


class FuchsiaDeviceError(HoneydewError):
    """Base exception for errors raised by fuchsia device."""


class FatalDeviceError(HoneydewError):
    """Exception to be raised when the device is in an unrecoverable state."""


class DeviceNotConnectedError(HoneydewError):
    """Exception to be raised when device is not connected to host."""


class NotSupportedError(HoneydewError):
    """Exception to be raised if an operation is not yet supported by
    underlying Fuchsia platform."""


class NotEnabledError(HoneydewError):
    """Exception to be raised if an entity is not enabled."""


class InspectError(HoneydewError):
    """Exception to be raised for Inspect affordance related failures."""


class AffordanceError(HoneydewError):
    """Exception to be raised for an error in an affordance."""


class AuxiliaryDeviceError(HoneydewError):
    """Exception to be raised for an error in an auxiliary device."""
