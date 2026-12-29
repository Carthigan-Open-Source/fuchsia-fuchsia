# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Contains Abstract Base Classes for all affordances capable devices."""

import abc
from collections.abc import Awaitable, Callable

import fuchsia_inspect
from honeydew.typing import custom_types


class RebootCapableDevice(abc.ABC):
    """Abstract base class to be implemented by a device which supports the
    reboot operation."""

    @property
    @abc.abstractmethod
    def is_static_address(self) -> bool:
        """Returns True if the device was created with a statically provided address."""

    @abc.abstractmethod
    async def reboot(self) -> None:
        """Soft reboot the device."""

    @abc.abstractmethod
    async def on_device_boot(self) -> None:
        """Take actions after the device is rebooted."""

    @abc.abstractmethod
    def register_for_on_device_boot(
        self, fn: Callable[[], None] | Callable[[], Awaitable[None]]
    ) -> None:
        """Register a function that will be called in `on_device_boot()`.

        Args:
            fn: Function that need to be called after FuchsiaDevice boot up.
        """

    @abc.abstractmethod
    def wait_for_offline(self, timeout: float | None = None) -> None:
        """Wait for Fuchsia device to go offline.

        Args:
            timeout: Maximum time in seconds to wait for the device to go
                offline. If None (default), waits indefinitely.
        """

    @abc.abstractmethod
    async def wait_for_online(self, timeout: float | None = None) -> None:
        """Wait for Fuchsia device to go online.

        Args:
            timeout: Maximum time in seconds to wait for the device to go
                online. If None (default), waits indefinitely. Callers should
                pass ``timeout`` here rather than relying solely on
                ``asyncio.wait_for()``, whose cancellation cannot terminate the
                underlying worker thread or ``ffx --timeout 0`` process.

        Raises:
            errors.FuchsiaDeviceError: If device fails to go online or times
                out.
        """


class SuspendResumeCapableDevice(abc.ABC):
    """Abstract base class to be implemented by a device which supports the
    suspend and resume operations."""

    @abc.abstractmethod
    async def suspend(self) -> None:
        """Suspend the device."""

    @abc.abstractmethod
    async def resume(self) -> None:
        """Resume the device."""

    @abc.abstractmethod
    def register_on_device_suspend_fn(
        self, fn: Callable[[], None] | Callable[[], Awaitable[None]]
    ) -> None:
        """Register a function to be called when device is suspended.

        Args:
            fn: Function to be called when device is suspended.
        """

    @abc.abstractmethod
    def register_on_device_resume_fn(
        self, fn: Callable[[], None] | Callable[[], Awaitable[None]]
    ) -> None:
        """Register a function to be called when device is resumed.

        Args:
            fn: Function to be called when device is resumed.
        """


class FuchsiaDeviceLogger(abc.ABC):
    """Abstract base class which contains methods for logging message to fuchsia
    device."""

    @abc.abstractmethod
    async def log_message_to_device(
        self, message: str, level: custom_types.LEVEL
    ) -> None:
        """Log message to fuchsia device at specified level.

        Args:
            message: Message that need to logged.
            level: Log message level.
        """


class FuchsiaDeviceClose(abc.ABC):
    """Abstract base class which contains methods that let you register to run any custom logic
    during device cleanup."""

    @abc.abstractmethod
    def register_for_on_device_close(
        self, fn: Callable[[], None] | Callable[[], Awaitable[None]]
    ) -> None:
        """Register a function that will be called during device clean up in `close()`.

        Args:
            fn: Function that need to be called during FuchsiaDevice cleanup.
        """


class FuchsiaDeviceAddressChange(abc.ABC):
    """Abstract base class which contains methods that let you register to run any custom logic
    when device address is changed."""

    # TODO(b/582408121): Kept synchronous so `USB.after_connect()` can call
    # `resolve_device_address()` synchronously (required while `Adb` is
    # synchronous and calls `USB` methods from `Adb.__init__()`). All registered
    # callbacks (`FFX.update_target_address` and
    # `FuchsiaController.update_target_address`) are synchronous. If `Adb` and
    # `USB` are later converted to async, revisit whether this should also
    # support async callbacks.
    @abc.abstractmethod
    def resolve_device_address(self) -> None:
        """Resolves the target address of Fuchsia device."""

    @abc.abstractmethod
    def register_for_on_device_address_change(
        self,
        fn: Callable[[custom_types.TargetAddr], None],
    ) -> None:
        """Register a function that will be called when a device address is changed.

        Args:
            fn: Function that need to be called when a device address is changed.
        """


# Default total timeout budget for `HealthCheckCapable.health_check()`:
# 30s (ffx) + 30s (fc) + 3 * 30s (adb retries) + 10s buffer.
DEFAULT_HEALTH_CHECK_TIMEOUT_SECS = 160.0


class HealthCheckCapable(abc.ABC):
    """Abstract base class to be implemented by a device which supports the
    health check operation."""

    @abc.abstractmethod
    def health_check(
        self, timeout: float | None = DEFAULT_HEALTH_CHECK_TIMEOUT_SECS
    ) -> None:
        """Ensure device is healthy.

        Args:
            timeout: Maximum total time in seconds budgeted across transport
                connection checks. Must be positive and not NaN. Defaults to
                `DEFAULT_HEALTH_CHECK_TIMEOUT_SECS`. If None or positive
                infinity, total health check time is unbounded (individual
                transport probes may still apply their own per-leg cap).

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            errors.HealthCheckError: If any transport health check fails or
                the budget expires.
        """


class InspectCapableDevice(abc.ABC):
    """Abstract base class to be implemented by a device which supports the
    inspect operation."""

    @abc.abstractmethod
    def get_inspect_data(
        self,
        selectors: list[str] | None = None,
        monikers: list[str] | None = None,
        timeout: float | None = None,
    ) -> fuchsia_inspect.InspectDataCollection:
        """Return the inspect data associated with the given selectors and
        monikers.

        Args:
            selectors: selectors to be queried.
            monikers: component monikers.
            timeout: Maximum time in seconds to wait for the inspect command to
                finish. If None (default), waits indefinitely. On failure or
                timeout, diagnostic status triage may add up to
                `DEFAULT_TARGET_STATUS_TIMEOUT_SECS`.

        Note: If both `selectors` and `monikers` lists are empty, inspect data
        for the whole system will be returned.

        Returns:
            Inspect data collection

        Raises:
            InspectError: Failed to return inspect data.
            errors.HoneydewTimeoutError: Timed out waiting for inspect data.
        """
