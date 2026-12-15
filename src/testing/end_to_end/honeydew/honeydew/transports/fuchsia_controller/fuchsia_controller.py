# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Provides Host-(Fuchsia)Target interactions via Fuchsia-Controller."""

import logging
import math

import fuchsia_controller_py as fuchsia_controller
from honeydew import errors
from honeydew.affordances_capable import FuchsiaDeviceAddressChange
from honeydew.transports import transport
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.fuchsia_controller import errors as fc_errors
from honeydew.typing import custom_types
from honeydew.utils import common, decorators

_LOGGER: logging.Logger = logging.getLogger(__name__)

# Timeout for verifying connectivity during `__init__()`. Bounding this check
# prevents an unbounded `target_wait(timeout=0)` from blocking
# `fuchsia_controller_py`'s single-worker executor thread indefinitely if an
# outer `SIGALRM` (e.g. `health_check()`) interrupts initialization.
_INIT_CHECK_CONNECTION_TIMEOUT_SECS = 30.0

# Timeout for verifying connectivity in `_on_device_address_change()` after
# updating the target address and recreating the context. Bounding this check
# prevents an unbounded hang (`target_wait(timeout=0)`) if a newly resolved
# ephemeral address (such as a pre-reboot or pre-re-enumeration
# `usb:cid:<id>`) disconnects before the connection check runs, allowing
# callers to retry address resolution.
_ADDRESS_CHANGE_CHECK_CONNECTION_TIMEOUT_SECS = 30.0

# Upper bound on finite timeouts forwarded to `Context.target_wait()`.
# Keeps values well below both `uint64_t` wraparound in CPython's `"K"`
# parser (`PyLong_AsUnsignedLongLongMask`) and `MonotonicInstant` overflow
# in `fuchsia_async::Timer`.
_MAX_TARGET_WAIT_TIMEOUT_SECS = 2**31 - 1

# Exceptions raised by the native Fuchsia-Controller bindings on failure. Most
# failures raise `FcTransportStatus`, but internal failures (e.g. target not
# ready in `Context.target_wait()`) raise `RuntimeError`. See:
# - `mod::set_python_exception()` in
#   //src/developer/fuchsia-controller/cpp/fuchsia_controller_internal/mod.cc,
#   which maps `FC_ERR_INTERNAL` to `RuntimeError` and most other statuses to
#   `FcTransportStatus`.
# - `LibraryCommand::TargetWait` in
#   //src/developer/fuchsia-controller/src/commands.rs, which returns
#   `FC_ERR_INTERNAL` when the target wait fails.
_CONTROLLER_ERRORS: tuple[type[Exception], ...] = errors.FIDL_ERRORS + (
    RuntimeError,
    errors.HoneydewError,
)


class FuchsiaController(transport.Transport):
    """Provides Host-(Fuchsia)Target interactions via Fuchsia-Controller.

    Args:
        target_name: Fuchsia device name.
        ffx_config_data: Configuration associated with FuchsiaController, FFX.
        target_addr: Fuchsia device target address (IP or USB).
        device_address_change: Object that implements FuchsiaDeviceAddressChange to handle Fuchsia
            device address changes.

    Raises:
        ValueError: If target_addr is provided and device_address_change is not provided.
        FuchsiaControllerConnectionError: If target is not ready.
        FuchsiaControllerError: Failed to instantiate.
    """

    def __init__(
        self,
        target_name: str,
        ffx_config_data: ffx_config.FfxConfigData,
        target_addr: custom_types.TargetAddr | None = None,
        device_address_change: FuchsiaDeviceAddressChange | None = None,
    ) -> None:
        self._target_name: str = target_name

        self._ffx_config_data: ffx_config.FfxConfigData = ffx_config_data

        self._target_addr: custom_types.TargetAddr | None = target_addr
        if self._target_addr is not None and device_address_change is None:
            raise ValueError(
                "Pass 'device_address_change' argument also when 'target_addr' is passed"
            )
        self._device_address_change: FuchsiaDeviceAddressChange | None = (
            device_address_change
        )
        self._context_stale: bool = False
        if self._device_address_change:
            self._device_address_change.register_for_on_device_address_change(
                fn=self._on_device_address_change
            )

        self._target: str
        if self._target_addr:
            self._target = str(self._target_addr)
        else:
            self._target = self._target_name

        self._ctx: fuchsia_controller.Context

        self.verify_supported()
        self.create_context()
        self.check_connection(timeout=_INIT_CHECK_CONNECTION_TIMEOUT_SECS)

    def verify_supported(self) -> None:
        """Verifies that Fuchsia-Controller transport is supported by the Fuchsia device."""
        # All Fuchsia devices support Fuchsia-Controller transport.

    def set_available(self, available: bool) -> None:
        """Sets whether Fuchsia-Controller is currently expected to be available."""
        was_available: bool = self.is_available
        super().set_available(available)
        if available and not was_available:
            self._context_stale = True

    @property
    def ctx(self) -> fuchsia_controller.Context:
        """Returns a fresh Fuchsia-Controller Context, recreating it if stale."""
        self._ensure_fresh_context()
        return self._ctx

    @ctx.setter
    def ctx(self, value: fuchsia_controller.Context) -> None:
        self._ctx = value
        self._context_stale = False

    def create_context(self) -> None:
        """Creates the fuchsia-controller context in ffx strict mode.

        Raises:
            FuchsiaControllerError: Failed to create FuchsiaController Context.
            FuchsiaControllerConnectionError: If target is not ready.
        """
        try:
            config = self._ffx_config_data.get_config_dict()
            _LOGGER.debug(
                "Creating strict Fuchsia-Controller Context with "
                "target='%s', config='%s'",
                self._target,
                config,
            )
            self._ctx = fuchsia_controller.Context(
                config=config, target=self._target
            )
            self._context_stale = False
        except _CONTROLLER_ERRORS as err:
            raise fc_errors.FuchsiaControllerError(
                "Failed to create Fuchsia-Controller context"
            ) from err

    def _ensure_fresh_context(self) -> None:
        """Recreates the Fuchsia-Controller context if an address change or reconnect was deferred."""
        if self._context_stale:
            self.create_context()

    def check_connection(self, timeout: float | None = None) -> None:
        """Checks the Fuchsia-Controller connection from host to Fuchsia device.

        Args:
            timeout: Maximum time in seconds to wait for the connection. Must
                not be NaN. If None (default) or positive infinity, waits
                indefinitely. Non-positive values fail immediately.

        Raises:
            HoneydewTimeoutError: If `timeout` is `<= 0`.
            FuchsiaControllerConnectionError: If the connection check fails or
                times out.
        """
        validated_timeout = common.validate_timeout_arg(
            timeout=timeout, max_timeout=_MAX_TARGET_WAIT_TIMEOUT_SECS
        )
        self._wait_for_target(timeout=validated_timeout)

    @decorators.liveness_check
    def _wait_for_target(self, timeout: float | None) -> None:
        """Waits for the target to become reachable via Fuchsia-Controller.

        Args:
            timeout: Validated positive finite timeout in seconds, or `None` to
                wait indefinitely.

        Raises:
            FuchsiaControllerConnectionError: If the connection check fails or
                times out.
        """
        try:
            ctx = self.ctx
            _LOGGER.info(
                "Waiting for Fuchsia-Controller to check the "
                "connection from host to %s...",
                self._target_name,
            )
            # `Context.target_wait()` takes `uint64_t` seconds where `0` means
            # wait indefinitely.
            ctx.target_wait(
                timeout=(0 if timeout is None else math.ceil(timeout))
            )
            _LOGGER.info(
                "Fuchsia-Controller completed the connection check from host "
                "to %s...",
                self._target_name,
            )
        except _CONTROLLER_ERRORS as err:
            raise fc_errors.FuchsiaControllerConnectionError(
                f"Fuchsia-Controller connection check failed for "
                f"{self._target_name} with error: {err}"
            ) from err

    def connect_device_proxy(
        self, fidl_end_point: custom_types.FidlEndpoint
    ) -> fuchsia_controller.Channel:
        """Opens a proxy to the specified FIDL end point.

        The underlying `Context.connect_device_proxy()` does not accept a
        per-call timeout; to bound proxy connection duration, set
        `FfxConfigData.proxy_timeout_secs` (`proxy.timeout_secs`).

        Args:
            fidl_end_point: FIDL end point tuple containing moniker and protocol
              name.

        Raises:
            FuchsiaControllerError: On FIDL communication failure.
            RuntimeError: On internal Fuchsia-Controller failure, including
                proxy connection timeout (`proxy.timeout_secs`).

        Returns:
            FIDL channel to proxy.
        """
        try:
            return self.ctx.connect_device_proxy(
                fidl_end_point.moniker, fidl_end_point.protocol
            )
        except fuchsia_controller.FcTransportStatus as status:
            raise fc_errors.FuchsiaControllerError(
                "Fuchsia Controller FIDL Error"
            ) from status

    def _on_device_address_change(
        self, target_addr: custom_types.TargetAddr
    ) -> None:
        """Callback method that gets invoked when device address changes.

        Args:
            target_addr: New target address of the device.
        """
        self._target_addr = target_addr
        self._target = str(self._target_addr)

        if not self.is_available:
            self._context_stale = True
            _LOGGER.info(
                "FuchsiaController is marked unavailable on %s, so skipping "
                "FC context creation and connection check on address change.",
                self._target_name,
            )
            return

        self.create_context()
        self.check_connection(
            timeout=_ADDRESS_CHANGE_CHECK_CONNECTION_TIMEOUT_SECS
        )

    def channel_create(
        self,
    ) -> tuple[fuchsia_controller.Channel, fuchsia_controller.Channel]:
        """Opens a pair of connected channels, usef for FIDL endpoints.

        Raises:
            FuchsiaControllerError: On failure to create the channels.
        """
        try:
            return self.ctx.channel_create()
        except fuchsia_controller.FcTransportStatus as status:
            raise fc_errors.FuchsiaControllerError(
                "Fuchsia Controller Channel Create Error"
            ) from status

    def socket_create(
        self,
    ) -> tuple[fuchsia_controller.Socket, fuchsia_controller.Socket]:
        """Opens a pair of connected sockets, used for FIDL endpoints.

        Raises:
            FuchsiaControllerError: On failure to create the sockets.
        """
        try:
            return self.ctx.socket_create()
        except fuchsia_controller.FcTransportStatus as status:
            raise fc_errors.FuchsiaControllerError(
                "Fuchsia Controller Socket Create Error"
            ) from status
