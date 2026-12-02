# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Charger affordance implementation using Fuchsia Controller."""

import datetime

import fidl_fuchsia_hardware_power_charger as f_charger
import fuchsia_controller_py as fcp
from honeydew import affordances_capable, errors
from honeydew.affordances import affordance
from honeydew.affordances.component import component as component_affordance
from honeydew.affordances.drivers.charger import errors as charger_errors
from honeydew.affordances.drivers.charger import types as charger_types
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing import custom_types

CHARGER_SERVICE = "fuchsia.hardware.power.charger.Service"
CHARGER_DEBUG_SERVICE = "fuchsia.hardware.power.charger.DebugService"
_CHARGER_CAPABILITY = f"{CHARGER_SERVICE}/default/charger"
_CHARGER_DEBUG_CAPABILITY = f"{CHARGER_DEBUG_SERVICE}/default/debug"


def _first_capability_moniker(
    component: component_affordance.Component, service: str
) -> str | None:
    for moniker in component.find_capability_monikers(service):
        if "devfs_driver" not in moniker:
            return moniker
    return None


class Charger(affordance.Affordance, affordance.AsyncLazyReady):
    """Charger affordance implemented with Fuchsia Controller."""

    def __init__(
        self,
        device_name: str,
        component: component_affordance.Component,
        fuchsia_controller: fc_transport.FuchsiaController,
        reboot_affordance: affordances_capable.RebootCapableDevice,
        fuchsia_device_close: affordances_capable.FuchsiaDeviceClose,
        moniker: str | None = None,
    ) -> None:
        """Initializes the Charger affordance.

        Args:
            device_name: Target device name.
            component: Component affordance instance used to discover capability
                monikers.
            fuchsia_controller: Fuchsia Controller transport instance.
            reboot_affordance: Callback registry for device boot events.
            fuchsia_device_close: Callback registry for device close events.
            moniker: Optional explicit component moniker serving
                `CHARGER_SERVICE`. Leave as `None` (the default used by
                `FuchsiaDevice.charger`) to auto-discover the first non-devfs
                provider via `Component.find_capability_monikers()`, or pass an
                explicit moniker to target a specific component instance (for
                example, in a test realm or multi-charger topology).

        Raises:
            errors.NotSupportedError: If `CHARGER_SERVICE` is not available on
                the target device.
        """
        super().__init__()
        self._device_name = device_name
        self._component = component
        self._fc_transport = fuchsia_controller
        self._reboot_affordance = reboot_affordance
        self._fuchsia_device_close = fuchsia_device_close
        self._moniker = moniker
        self._proxy: f_charger.ChargerClient | None = None
        self._debug_proxy: f_charger.DebugClient | None = None

        self.verify_supported()

        self._reboot_affordance.register_for_on_device_boot(self.make_ready)
        self._fuchsia_device_close.register_for_on_device_close(self._close)

    def verify_supported(self) -> None:
        """Verifies `CHARGER_SERVICE` support and caches its moniker.

        When `moniker` was not passed to `__init__()`, discovers and caches the
        first non-devfs component moniker providing `CHARGER_SERVICE`. When an
        explicit `moniker` was provided, skips capability discovery and uses it
        directly.

        Raises:
            errors.NotSupportedError: If querying `CHARGER_SERVICE` fails or no
                non-devfs provider component is found.
        """
        if self._moniker is not None:
            return
        try:
            resolved_moniker = _first_capability_moniker(
                self._component, CHARGER_SERVICE
            )
        except errors.HoneydewError as err:
            raise errors.NotSupportedError(
                f"Failed to query capability '{CHARGER_SERVICE}' on {self._device_name}"
            ) from err
        if resolved_moniker is None:
            raise errors.NotSupportedError(
                f"Capability '{CHARGER_SERVICE}' not supported on {self._device_name}"
            )
        self._moniker = resolved_moniker

    def is_debug_supported(self) -> bool:
        """Checks whether `CHARGER_DEBUG_SERVICE` is available on the device.

        Returns:
            `True` if a non-devfs component provides `CHARGER_DEBUG_SERVICE`, or
            `False` if absent or capability discovery fails.
        """
        try:
            return (
                _first_capability_moniker(
                    self._component, CHARGER_DEBUG_SERVICE
                )
                is not None
            )
        except errors.HoneydewError:
            return False

    async def make_ready(self) -> None:
        """Connects the `Charger` FIDL proxy using the resolved moniker.

        Also resets any cached `Debug` proxy so post-reboot operations reconnect
        cleanly.

        Raises:
            charger_errors.ChargerDeviceNotFoundError: If connecting to
                `_CHARGER_CAPABILITY` on the resolved moniker fails.
        """
        await super().make_ready()
        self._debug_proxy = None
        assert self._moniker is not None
        try:
            endpoint = custom_types.FidlEndpoint(
                self._moniker, _CHARGER_CAPABILITY
            )
            channel = self._fc_transport.connect_device_proxy(endpoint)
            self._proxy = f_charger.ChargerClient(channel)
        except errors.HoneydewError as err:
            raise charger_errors.ChargerDeviceNotFoundError(
                f"Failed to connect to Charger proxy at {_CHARGER_CAPABILITY}"
            ) from err

    def _get_debug_proxy(self) -> f_charger.DebugClient:
        """Lazily discovers and connects the optional `Debug` FIDL proxy.

        `CHARGER_DEBUG_SERVICE` is only routed on eng/debug builds, so discovery
        and proxy setup stay deferred until `set_override()` or
        `clear_overrides()` is called; telemetry-only callers avoid an extra
        capability query and an unused `Debug` channel.
        """
        if self._debug_proxy is not None:
            return self._debug_proxy
        try:
            debug_moniker = _first_capability_moniker(
                self._component, CHARGER_DEBUG_SERVICE
            )
        except errors.HoneydewError as err:
            raise charger_errors.ChargerDeviceNotFoundError(
                f"Failed to discover '{CHARGER_DEBUG_SERVICE}' on {self._device_name}"
            ) from err
        if debug_moniker is None:
            raise errors.NotSupportedError(
                f"Capability '{CHARGER_DEBUG_SERVICE}' not supported on {self._device_name}"
            )
        try:
            endpoint = custom_types.FidlEndpoint(
                debug_moniker, _CHARGER_DEBUG_CAPABILITY
            )
            channel = self._fc_transport.connect_device_proxy(endpoint)
        except errors.HoneydewError as err:
            raise charger_errors.ChargerDeviceNotFoundError(
                f"Failed to connect to Charger Debug proxy at {_CHARGER_DEBUG_CAPABILITY}"
            ) from err
        self._debug_proxy = f_charger.DebugClient(channel)
        return self._debug_proxy

    async def _close(self) -> None:
        self._proxy = None
        self._debug_proxy = None

    @affordance.ensure_ready
    async def get_spec(self) -> charger_types.ChargerSpec:
        """Retrieves static hardware characteristics of the charger.

        Returns:
            `charger_types.ChargerSpec` containing static charger limits and
            watch capabilities.

        Raises:
            charger_errors.ChargerDeviceNotFoundError: If connecting the
                `Charger` proxy fails.
            charger_errors.ChargerRequestError: If the charger driver returns a
                FIDL error.
            charger_errors.HoneydewChargerError: If a Fuchsia Controller
                transport error occurs.
        """
        assert self._proxy is not None
        try:
            spec_response = await self._proxy.get_spec()
            if spec_response.err is not None:
                raise charger_errors.ChargerRequestError(
                    "get_spec", spec_response.err
                )
            assert spec_response.response is not None
            return charger_types.ChargerSpec.from_fidl(
                spec_response.response.spec
            )
        except (fcp.FcTransportStatus, fcp.ZxStatus) as err:
            raise charger_errors.HoneydewChargerError(
                "Transport error during get_spec"
            ) from err

    @affordance.ensure_ready
    async def get_status(self) -> charger_types.ChargerStatus:
        """Retrieves dynamic telemetry and state of the charger.

        Returns:
            `charger_types.ChargerStatus` containing current charger telemetry
            and state.

        Raises:
            charger_errors.ChargerDeviceNotFoundError: If connecting the
                `Charger` proxy fails.
            charger_errors.ChargerRequestError: If the charger driver returns a
                FIDL error.
            charger_errors.HoneydewChargerError: If a Fuchsia Controller
                transport error occurs.
        """
        assert self._proxy is not None
        try:
            status_response = await self._proxy.get_status()
            if status_response.err is not None:
                raise charger_errors.ChargerRequestError(
                    "get_status", status_response.err
                )
            assert status_response.response is not None
            return charger_types.ChargerStatus.from_fidl(
                status_response.response.status
            )
        except (fcp.FcTransportStatus, fcp.ZxStatus) as err:
            raise charger_errors.HoneydewChargerError(
                "Transport error during get_status"
            ) from err

    @affordance.ensure_ready
    async def configure_watch(
        self,
        interest: charger_types.ChargerStatus | None = None,
        wake_on: charger_types.ChargerStatus | None = None,
        max_interval: datetime.timedelta | None = None,
        wake_on_max_interval: bool | None = None,
    ) -> charger_types.WatchOptions:
        """Configures fields of interest, wake triggers, and max watch interval.

        Args:
            interest: `charger_types.ChargerStatus` mask specifying fields whose
                changes complete `watch()` calls, `ChargerStatus()` for no
                fields, or `None` for the driver default.
            wake_on: `charger_types.ChargerStatus` mask specifying fields that
                should wake the system from suspend, `ChargerStatus()` for
                none, or `None` for the driver default.
            max_interval: Maximum period between `watch()` responses, or `None`
                to notify only on changes.
            wake_on_max_interval: Whether `max_interval` sampling wakes the
                system from suspend, or `None` for the driver default.

        Returns:
            `charger_types.WatchOptions` accepted and applied by the charger
            driver.

        Raises:
            charger_errors.ChargerDeviceNotFoundError: If connecting the
                `Charger` proxy fails.
            charger_errors.ChargerRequestError: If the charger driver returns a
                FIDL error (for example, `NOT_SUPPORTED` or `INVALID_ARGS`).
            charger_errors.HoneydewChargerError: If a Fuchsia Controller
                transport error occurs.
        """
        assert self._proxy is not None
        fidl_options = charger_types.WatchOptions(
            interest=interest,
            wake_on=wake_on,
            max_interval=max_interval,
            wake_on_max_interval=wake_on_max_interval,
        ).to_fidl()
        try:
            options_response = await self._proxy.configure_watch(
                options=fidl_options
            )
            if options_response.err is not None:
                raise charger_errors.ChargerRequestError(
                    "configure_watch", options_response.err
                )
            assert options_response.response is not None
            return charger_types.WatchOptions.from_fidl(
                options_response.response.effective_options
            )
        except (fcp.FcTransportStatus, fcp.ZxStatus) as err:
            raise charger_errors.HoneydewChargerError(
                "Transport error during configure_watch"
            ) from err

    @affordance.ensure_ready
    async def watch(
        self,
        interest: charger_types.ChargerStatus | None = None,
        wake_on: charger_types.ChargerStatus | None = None,
        lease: int | None = None,
    ) -> charger_types.ChargerStatus:
        """Hanging get for charger status updates.

        Args:
            interest: Optional `charger_types.ChargerStatus` interest mask to
                apply via `configure_watch()` before calling `watch()`.
            wake_on: Optional `charger_types.ChargerStatus` wake mask to apply
                via `configure_watch()` before calling `watch()`.
            lease: Optional Zircon wake lease handle passed to the server.

        Returns:
            `charger_types.ChargerStatus` snapshot once the first call returns
            immediately or a subsequent watched change or interval fires.

        Raises:
            charger_errors.ChargerDeviceNotFoundError: If connecting the
                `Charger` proxy fails.
            charger_errors.ChargerRequestError: If the charger driver returns a
                FIDL error.
            charger_errors.HoneydewChargerError: If a Fuchsia Controller
                transport error occurs.
        """
        assert self._proxy is not None
        if interest is not None or wake_on is not None:
            await self.configure_watch(interest=interest, wake_on=wake_on)
        try:
            watch_response = await self._proxy.watch(lease=lease)
            if watch_response.err is not None:
                raise charger_errors.ChargerRequestError(
                    "watch", watch_response.err
                )
            assert watch_response.response is not None
            return charger_types.ChargerStatus.from_fidl(
                watch_response.response.status
            )
        except (fcp.FcTransportStatus, fcp.ZxStatus) as err:
            raise charger_errors.HoneydewChargerError(
                "Transport error during watch"
            ) from err

    @affordance.ensure_ready
    async def set_override(self, options: charger_types.ControlOptions) -> None:
        """Applies sticky overrides via `fuchsia.hardware.power.charger.Debug`.

        Args:
            options: Partial `charger_types.ControlOptions` table whose
                populated fields override normal controller votes until cleared.

        Raises:
            errors.NotSupportedError: If `CHARGER_DEBUG_SERVICE` is not
                available on the device.
            charger_errors.ChargerDeviceNotFoundError: If connecting the
                `Charger` proxy or discovering/connecting
                `_CHARGER_DEBUG_CAPABILITY` fails.
            charger_errors.ChargerRequestError: If the driver rejects the
                override (for example, `INVALID_ARGS` or `NOT_SUPPORTED`).
            charger_errors.HoneydewChargerError: If a Fuchsia Controller
                transport error occurs.
        """
        debug_proxy = self._get_debug_proxy()
        try:
            override_response = await debug_proxy.set_control(
                options=options.to_fidl()
            )
            if override_response.err is not None:
                raise charger_errors.ChargerRequestError(
                    "set_override", override_response.err
                )
        except (fcp.FcTransportStatus, fcp.ZxStatus) as err:
            raise charger_errors.HoneydewChargerError(
                "Transport error during set_override"
            ) from err

    @affordance.ensure_ready
    async def clear_overrides(
        self, options: charger_types.ControlOptions | None = None
    ) -> None:
        """Withdraws sticky overrides matching `options`, or all if omitted.

        Args:
            options: Optional `charger_types.ControlOptions` mask whose
                populated fields specify which debug overrides to clear. Pass
                `None` (default) to clear all active debug overrides.

        Raises:
            errors.NotSupportedError: If `CHARGER_DEBUG_SERVICE` is not
                available on the device.
            charger_errors.ChargerDeviceNotFoundError: If connecting the
                `Charger` proxy or discovering/connecting
                `_CHARGER_DEBUG_CAPABILITY` fails.
            charger_errors.ChargerRequestError: If the driver returns a FIDL
                error while clearing overrides.
            charger_errors.HoneydewChargerError: If a Fuchsia Controller
                transport error occurs.
        """
        debug_proxy = self._get_debug_proxy()
        effective_options = (
            options if options is not None else charger_types.ControlOptions()
        )
        try:
            clear_response = await debug_proxy.clear_control(
                options=effective_options.to_fidl()
            )
            if clear_response.err is not None:
                raise charger_errors.ChargerRequestError(
                    "clear_overrides", clear_response.err
                )
        except (fcp.FcTransportStatus, fcp.ZxStatus) as err:
            raise charger_errors.HoneydewChargerError(
                "Transport error during clear_overrides"
            ) from err
