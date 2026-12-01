# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Battery affordance implementation using Fuchsia Controller."""

import logging

import fidl_fuchsia_hardware_power_battery as f_battery
from fuchsia_controller_py import FcTransportStatus, ZxStatus
from honeydew import affordances_capable, errors
from honeydew.affordances.affordance import (
    Affordance,
    AsyncLazyReady,
    ensure_ready,
)
from honeydew.affordances.component import component as component_affordance
from honeydew.affordances.drivers.battery.errors import (
    BatteryDeviceNotFoundError,
    BatteryRequestError,
    HoneydewBatteryError,
)
from honeydew.affordances.drivers.battery.types import (
    BatterySpec,
    BatteryStatus,
    HealthStatus,
    PowerSourceSpec,
    PowerSourceStatus,
    PowerSourceType,
    WatchOptions,
)
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing.custom_types import FidlEndpoint

_LOGGER: logging.Logger = logging.getLogger(__name__)

BATTERY_SERVICE = "fuchsia.hardware.power.battery.Service"
_BATTERY_CAPABILITY = f"{BATTERY_SERVICE}/default/battery"

__all__ = [
    "BATTERY_SERVICE",
    "Battery",
    "BatteryDeviceNotFoundError",
    "BatteryRequestError",
    "BatterySpec",
    "BatteryStatus",
    "HealthStatus",
    "HoneydewBatteryError",
    "PowerSourceSpec",
    "PowerSourceStatus",
    "PowerSourceType",
    "WatchOptions",
]


def _first_capability_moniker(
    component: component_affordance.Component, capability: str
) -> str | None:
    for moniker in component.find_capability_monikers(capability):
        if "devfs_driver" not in moniker:
            return moniker
    return None


class Battery(Affordance, AsyncLazyReady):
    """Battery affordance implemented with Fuchsia Controller."""

    def __init__(
        self,
        device_name: str,
        component: component_affordance.Component,
        fuchsia_controller: fc_transport.FuchsiaController,
        reboot_affordance: affordances_capable.RebootCapableDevice,
        fuchsia_device_close: affordances_capable.FuchsiaDeviceClose,
        moniker: str | None = None,
    ) -> None:
        """Initialize Battery affordance.

        Args:
            device_name: Target device name.
            component: Component affordance instance.
            fuchsia_controller: Fuchsia Controller transport instance.
            reboot_affordance: Callback registry for reboot events.
            fuchsia_device_close: Callback registry for close events.
            moniker: Optional explicit component moniker serving `BATTERY_SERVICE`.
        """
        super().__init__()
        self._device_name: str = device_name
        self._component: component_affordance.Component = component
        self._fc_transport: fc_transport.FuchsiaController = fuchsia_controller
        self._reboot_affordance = reboot_affordance
        self._fuchsia_device_close = fuchsia_device_close
        self._moniker: str | None = moniker
        self._proxy: f_battery.BatteryClient | None = None

        self.verify_supported()

        self._reboot_affordance.register_for_on_device_boot(self.make_ready)
        self._fuchsia_device_close.register_for_on_device_close(self._close)

    def verify_supported(self) -> None:
        """Verifies that the Battery affordance is supported on the target device."""
        if self._moniker is not None:
            return
        try:
            resolved_moniker = _first_capability_moniker(
                self._component, BATTERY_SERVICE
            )
        except errors.HoneydewError as err:
            raise errors.NotSupportedError(
                f"Failed to query capability '{BATTERY_SERVICE}' on {self._device_name}"
            ) from err
        if resolved_moniker is None:
            raise errors.NotSupportedError(
                f"Capability '{BATTERY_SERVICE}' not supported on {self._device_name}"
            )

    async def make_ready(self) -> None:
        """Establishes connection to the Battery FIDL service."""
        await super().make_ready()
        try:
            moniker = (
                self._moniker
                if self._moniker is not None
                else _first_capability_moniker(self._component, BATTERY_SERVICE)
            )
            if moniker is None:
                raise BatteryDeviceNotFoundError(
                    f"No component providing '{BATTERY_SERVICE}' found on {self._device_name}"
                )
            endpoint = FidlEndpoint(moniker, _BATTERY_CAPABILITY)
            channel = self._fc_transport.connect_device_proxy(endpoint)
            self._proxy = f_battery.BatteryClient(channel)
        except errors.HoneydewError as err:
            if isinstance(err, BatteryDeviceNotFoundError):
                raise
            # Errors from `component` while looking up the moniker, or
            # `FuchsiaControllerError` from `connect_device_proxy()`.
            raise BatteryDeviceNotFoundError(
                f"Failed to connect to Battery proxy at {_BATTERY_CAPABILITY}"
            ) from err

    async def _close(self) -> None:
        """Releases the client connection."""
        self._proxy = None

    @ensure_ready
    async def get_spec(self) -> BatterySpec:
        """Retrieves static hardware characteristics of the battery.

        Returns:
            BatterySpec containing battery hardware metadata.

        Raises:
            BatteryRequestError: If driver returns an error.
            HoneydewBatteryError: If transport fails.
        """
        assert self._proxy is not None
        try:
            res = await self._proxy.get_spec()
            if res.err is not None:
                raise BatteryRequestError("get_spec", res.err)
            assert res.response is not None
            return BatterySpec.from_fidl(res.response.spec)
        except (FcTransportStatus, ZxStatus) as err:
            raise HoneydewBatteryError(
                "Transport error during get_spec"
            ) from err

    @ensure_ready
    async def get_status(self) -> BatteryStatus:
        """Retrieves dynamic telemetry and charge status of the battery.

        Returns:
            BatteryStatus containing current battery metrics.

        Raises:
            BatteryRequestError: If driver returns an error.
            HoneydewBatteryError: If transport fails.
        """
        assert self._proxy is not None
        try:
            res = await self._proxy.get_status()
            if res.err is not None:
                raise BatteryRequestError("get_status", res.err)
            assert res.response is not None
            return BatteryStatus.from_fidl(res.response.status)
        except (FcTransportStatus, ZxStatus) as err:
            raise HoneydewBatteryError(
                "Transport error during get_status"
            ) from err

    @ensure_ready
    async def configure_watch(
        self,
        interest: BatteryStatus | None = None,
        wake_on: BatteryStatus | None = None,
    ) -> WatchOptions:
        """Configures fields of interest and wake triggers for watching battery state.

        Args:
            interest: BatteryStatus mask specifying fields to be notified about.
            wake_on: BatteryStatus mask specifying fields that should trigger system wake.

        Returns:
            WatchOptions containing effective options enabled by the driver.

        Raises:
            BatteryRequestError: If driver returns an error.
            HoneydewBatteryError: If transport fails.
        """
        assert self._proxy is not None
        fidl_options = f_battery.WatchOptions(
            interest=interest.to_fidl() if interest else None,
            wake_on=wake_on.to_fidl() if wake_on else None,
        )
        try:
            res = await self._proxy.configure_watch(options=fidl_options)
            if res.err is not None:
                raise BatteryRequestError("configure_watch", res.err)
            assert res.response is not None
            return WatchOptions.from_fidl(res.response.effective_options)
        except (FcTransportStatus, ZxStatus) as err:
            raise HoneydewBatteryError(
                "Transport error during configure_watch"
            ) from err

    @ensure_ready
    async def watch(
        self,
        interest: BatteryStatus | None = None,
        wake_on: BatteryStatus | None = None,
        lease: int | None = None,
    ) -> BatteryStatus:
        """Hanging get for battery status updates.

        Args:
            interest: BatteryStatus mask specifying fields to be notified about.
            wake_on: BatteryStatus mask specifying fields that should trigger system wake.
            lease: Optional wake lease token handle for suspend coordination.

        Returns:
            BatteryStatus containing the updated fields.

        Raises:
            BatteryRequestError: If driver returns an error.
            HoneydewBatteryError: If transport fails.
        """
        assert self._proxy is not None
        if interest is not None or wake_on is not None:
            await self.configure_watch(interest=interest, wake_on=wake_on)
        try:
            res = await self._proxy.watch(lease=lease)
            if res.err is not None:
                raise BatteryRequestError("watch", res.err)
            assert res.response is not None
            return BatteryStatus.from_fidl(res.response.status)
        except (FcTransportStatus, ZxStatus) as err:
            raise HoneydewBatteryError("Transport error during watch") from err
