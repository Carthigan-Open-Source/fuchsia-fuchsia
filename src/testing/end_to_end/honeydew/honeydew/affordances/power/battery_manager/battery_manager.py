# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""BatteryManager affordance implementation using Fuchsia Controller."""

from typing import Any

import fidl_fuchsia_hardware_power_charger as f_charger
import fidl_fuchsia_power_battery_test as spower
import fuchsia_controller_py as fcp
from honeydew import affordances_capable, errors
from honeydew.affordances import affordance
from honeydew.affordances.component import component as component_affordance
from honeydew.affordances.drivers.charger import types as charger_types
from honeydew.affordances.power.battery_manager import errors as bm_errors
from honeydew.affordances.power.battery_manager import types as bm_types
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing import custom_types

GOVERNOR_DEBUG_PROTOCOL = "fuchsia.power.battery.test.GovernorDebug"
BATTERY_MANAGER_MONIKER = "core/battery_manager"


def _check_framework_err(method: str, result: Any) -> None:
    if result.framework_err is not None:
        raise bm_errors.HoneydewBatteryManagerError(
            f"{method} failed with framework error {result.framework_err}"
        )


def _check_charger_debug_result(method: str, result: Any) -> None:
    _check_framework_err(method, result)
    if result.err is not None:
        try:
            charger_err: f_charger.Error | int = f_charger.Error(result.err)
        except ValueError:
            charger_err = result.err
        raise bm_errors.BatteryManagerRequestError(method, charger_err)


class BatteryManager(affordance.Affordance, affordance.AsyncLazyReady):
    """BatteryManager affordance implemented with Fuchsia Controller."""

    def __init__(
        self,
        device_name: str,
        component: component_affordance.Component,
        fuchsia_controller: fc_transport.FuchsiaController,
        reboot_affordance: affordances_capable.RebootCapableDevice,
        fuchsia_device_close: affordances_capable.FuchsiaDeviceClose,
        moniker: str | None = None,
    ) -> None:
        """Initializes the BatteryManager affordance.

        Args:
            device_name: Target device name.
            component: Component affordance used to discover `GovernorDebug`.
            fuchsia_controller: Fuchsia Controller transport instance.
            reboot_affordance: Callback registry for device boot events.
            fuchsia_device_close: Callback registry for device close events.
            moniker: Optional explicit component moniker exposing
                `GOVERNOR_DEBUG_PROTOCOL`. When `None`, `verify_supported()`
                auto-discovers it via `Component.find_capability_monikers()`.

        Raises:
            errors.NotSupportedError: If `GOVERNOR_DEBUG_PROTOCOL` is not
                available on the target device.
        """
        super().__init__()
        self._device_name = device_name
        self._component = component
        self._fc_transport = fuchsia_controller
        self._reboot_affordance = reboot_affordance
        self._fuchsia_device_close = fuchsia_device_close
        self._moniker = moniker
        self._proxy: spower.GovernorDebugClient | None = None
        self._governors: dict[str, spower.GovernorClient] = {}

        self.verify_supported()

        self._reboot_affordance.register_for_on_device_boot(self.make_ready)
        self._fuchsia_device_close.register_for_on_device_close(self._close)

    @property
    def moniker(self) -> str:
        """Returns the component moniker providing `GovernorDebug`."""
        assert self._moniker is not None
        return self._moniker

    def verify_supported(self) -> None:
        """Verifies `GOVERNOR_DEBUG_PROTOCOL` support and caches its moniker.

        Raises:
            errors.NotSupportedError: If querying `GOVERNOR_DEBUG_PROTOCOL`
                fails or no provider component is found.
        """
        if self._moniker is not None:
            return
        try:
            monikers = self._component.find_capability_monikers(
                GOVERNOR_DEBUG_PROTOCOL
            )
        except errors.HoneydewError as err:
            raise errors.NotSupportedError(
                f"Failed to query capability '{GOVERNOR_DEBUG_PROTOCOL}' on "
                f"{self._device_name}"
            ) from err
        if not monikers:
            raise errors.NotSupportedError(
                f"Capability '{GOVERNOR_DEBUG_PROTOCOL}' not supported on "
                f"{self._device_name}"
            )
        self._moniker = (
            BATTERY_MANAGER_MONIKER
            if BATTERY_MANAGER_MONIKER in monikers
            else monikers[0]
        )

    async def make_ready(self) -> None:
        """Connects the `GovernorDebug` FIDL proxy using the resolved moniker.

        Resets any cached per-governor clients so post-reboot calls open fresh
        channels.

        Raises:
            bm_errors.BatteryManagerNotFoundError: If connecting to
                `GovernorDebug` on the resolved moniker fails.
        """
        await super().make_ready()
        self._governors.clear()
        assert self._moniker is not None
        try:
            endpoint = custom_types.FidlEndpoint(
                self._moniker, spower.GovernorDebugMarker
            )
            channel = self._fc_transport.connect_device_proxy(endpoint)
            self._proxy = spower.GovernorDebugClient(channel)
        except errors.HoneydewError as err:
            raise bm_errors.BatteryManagerNotFoundError(
                f"Failed to connect to GovernorDebug proxy at {self._moniker}"
            ) from err

    async def _close(self) -> None:
        self._reset_connection()

    def _reset_connection(self) -> None:
        self._proxy = None
        self._governors.clear()
        self._ready = False

    async def _governor(self, name: str) -> spower.GovernorClient:
        if (cached := self._governors.get(name)) is not None:
            return cached
        assert self._proxy is not None
        server, governor_client = self._fc_transport.channel_create()
        try:
            result = await self._proxy.open_governor(
                name=name, governor=server.take()
            )
        except errors.FIDL_ERRORS as err:
            self._reset_connection()
            raise bm_errors.HoneydewBatteryManagerError(
                f"Transport error during open_governor({name!r})"
            ) from err
        _check_framework_err("open_governor", result)
        if result.err is not None:
            if result.err == fcp.ZxStatus.ZX_ERR_NOT_FOUND:
                raise bm_errors.GovernorNotFoundError(
                    f"No governor named {name!r}"
                )
            try:
                zx_text: str | None = (
                    f"{fcp.ZxStatus(result.err)} ({result.err})"
                )
            except ValueError:
                zx_text = None
            raise bm_errors.BatteryManagerRequestError(
                "open_governor", result.err, error_text=zx_text
            )
        governor = spower.GovernorClient(governor_client)
        self._governors[name] = governor
        return governor

    @affordance.ensure_ready
    async def get_state(self) -> bm_types.BatteryManagerState:
        """Returns battery-manager's combined charge-control state.

        Raises:
            bm_errors.BatteryManagerNotFoundError: If connecting the
                `GovernorDebug` proxy fails.
            bm_errors.HoneydewBatteryManagerError: If a framework, transport,
                or state-parsing error occurs.
        """
        assert self._proxy is not None
        try:
            result = await self._proxy.get_state()
        except errors.FIDL_ERRORS as err:
            self._reset_connection()
            raise bm_errors.HoneydewBatteryManagerError(
                "Transport error during get_state"
            ) from err
        _check_framework_err("get_state", result)
        assert result.response is not None
        try:
            return bm_types.BatteryManagerState.from_fidl(result.response)
        except ValueError as err:
            raise bm_errors.HoneydewBatteryManagerError(
                f"Malformed charge-control state in get_state: {err}"
            ) from err

    @affordance.ensure_ready
    async def get_governor_state(self, governor: str) -> bm_types.GovernorState:
        """Returns `governor`'s current lifecycle, votes, and overrides.

        Raises:
            bm_errors.GovernorNotFoundError: If no governor is named `governor`.
            bm_errors.BatteryManagerRequestError: If opening `governor` fails.
            bm_errors.HoneydewBatteryManagerError: If a framework, transport,
                or state-parsing error occurs.
        """
        client = await self._governor(governor)
        try:
            result = await client.get_state()
        except errors.FIDL_ERRORS as err:
            self._governors.pop(governor, None)
            raise bm_errors.HoneydewBatteryManagerError(
                f"Transport error during get_governor_state({governor!r})"
            ) from err
        _check_framework_err("get_governor_state", result)
        assert result.response is not None
        try:
            return bm_types.GovernorState.from_fidl(result.response)
        except ValueError as err:
            raise bm_errors.HoneydewBatteryManagerError(
                f"Malformed governor state for {governor!r}: {err}"
            ) from err

    @affordance.ensure_ready
    async def pause(self, governor: str) -> None:
        """Stops `governor` and withdraws its votes until `resume()` is called.

        Raises:
            bm_errors.GovernorNotFoundError: If no governor is named `governor`.
            bm_errors.BatteryManagerRequestError: If opening `governor` fails.
            bm_errors.HoneydewBatteryManagerError: If a framework or transport
                error occurs.
        """
        client = await self._governor(governor)
        try:
            result = await client.pause()
        except errors.FIDL_ERRORS as err:
            self._governors.pop(governor, None)
            raise bm_errors.HoneydewBatteryManagerError(
                f"Transport error during pause({governor!r})"
            ) from err
        _check_framework_err("pause", result)

    @affordance.ensure_ready
    async def resume(self, governor: str) -> None:
        """Restarts `governor` if it was paused.

        Raises:
            bm_errors.GovernorNotFoundError: If no governor is named `governor`.
            bm_errors.BatteryManagerRequestError: If opening `governor` fails.
            bm_errors.HoneydewBatteryManagerError: If a framework or transport
                error occurs.
        """
        client = await self._governor(governor)
        try:
            result = await client.resume()
        except errors.FIDL_ERRORS as err:
            self._governors.pop(governor, None)
            raise bm_errors.HoneydewBatteryManagerError(
                f"Transport error during resume({governor!r})"
            ) from err
        _check_framework_err("resume", result)

    @affordance.ensure_ready
    async def set_override(self, options: charger_types.ControlOptions) -> None:
        """Sets global sticky overrides winning over all governor votes.

        Raises:
            bm_errors.BatteryManagerRequestError: If `GovernorDebug.SetControl`
                returns an error.
            bm_errors.HoneydewBatteryManagerError: If a framework or transport
                error occurs.
        """
        assert self._proxy is not None
        try:
            result = await self._proxy.set_control(options=options.to_fidl())
        except errors.FIDL_ERRORS as err:
            self._reset_connection()
            raise bm_errors.HoneydewBatteryManagerError(
                "Transport error during set_override"
            ) from err
        _check_charger_debug_result("set_override", result)

    @affordance.ensure_ready
    async def clear_overrides(
        self, options: charger_types.ControlOptions | None = None
    ) -> None:
        """Clears global overrides on the fields in `options`, or all fields.

        Raises:
            bm_errors.BatteryManagerRequestError: If
                `GovernorDebug.ClearControl` returns an error.
            bm_errors.HoneydewBatteryManagerError: If a framework or transport
                error occurs.
        """
        assert self._proxy is not None
        effective = (
            options if options is not None else charger_types.ControlOptions()
        )
        try:
            result = await self._proxy.clear_control(
                options=effective.to_fidl()
            )
        except errors.FIDL_ERRORS as err:
            self._reset_connection()
            raise bm_errors.HoneydewBatteryManagerError(
                "Transport error during clear_overrides"
            ) from err
        _check_charger_debug_result("clear_overrides", result)

    @affordance.ensure_ready
    async def set_governor_override(
        self, governor: str, options: charger_types.ControlOptions
    ) -> None:
        """Sets overrides winning over `governor`'s votes on those fields.

        Raises:
            bm_errors.GovernorNotFoundError: If no governor is named `governor`.
            bm_errors.BatteryManagerRequestError: If opening `governor` or
                `Governor.SetControl` returns an error.
            bm_errors.HoneydewBatteryManagerError: If a framework or transport
                error occurs.
        """
        client = await self._governor(governor)
        try:
            result = await client.set_control(options=options.to_fidl())
        except errors.FIDL_ERRORS as err:
            self._governors.pop(governor, None)
            raise bm_errors.HoneydewBatteryManagerError(
                f"Transport error during set_governor_override({governor!r})"
            ) from err
        _check_charger_debug_result("set_governor_override", result)

    @affordance.ensure_ready
    async def clear_governor_overrides(
        self,
        governor: str,
        options: charger_types.ControlOptions | None = None,
    ) -> None:
        """Clears `governor`'s overrides on `options` fields, or all fields.

        Raises:
            bm_errors.GovernorNotFoundError: If no governor is named `governor`.
            bm_errors.BatteryManagerRequestError: If opening `governor` or
                `Governor.ClearControl` returns an error.
            bm_errors.HoneydewBatteryManagerError: If a framework or transport
                error occurs.
        """
        client = await self._governor(governor)
        effective = (
            options if options is not None else charger_types.ControlOptions()
        )
        try:
            result = await client.clear_control(options=effective.to_fidl())
        except errors.FIDL_ERRORS as err:
            self._governors.pop(governor, None)
            raise bm_errors.HoneydewBatteryManagerError(
                f"Transport error during clear_governor_overrides({governor!r})"
            ) from err
        _check_charger_debug_result("clear_governor_overrides", result)
