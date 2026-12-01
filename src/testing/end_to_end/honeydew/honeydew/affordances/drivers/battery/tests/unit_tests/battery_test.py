# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for Battery affordance."""

import unittest
from unittest import mock

import fidl_fuchsia_hardware_power_battery as f_battery
from fidl import GlobalHandleWaker
from honeydew import affordances_capable, errors
from honeydew.affordances.component import component as component_affordance
from honeydew.affordances.component import errors as component_errors
from honeydew.affordances.drivers.battery.battery import (
    BATTERY_SERVICE,
    Battery,
    BatteryStatus,
)
from honeydew.affordances.drivers.battery.errors import (
    BatteryDeviceNotFoundError,
    BatteryRequestError,
)
from honeydew.transports.fuchsia_controller import errors as fc_errors
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing.custom_types import FidlEndpoint
from mobly import signals

_BATTERY_MONIKER = "bootstrap/base-drivers:fake-battery"
_CUSTOM_BATTERY_MONIKER = "core/custom-battery"
_DEVFS_MONIKER = "bootstrap/boot-drivers:devfs_driver"
_BATTERY_ENDPOINT = FidlEndpoint(
    _BATTERY_MONIKER, f"{BATTERY_SERVICE}/default/battery"
)
_CUSTOM_BATTERY_ENDPOINT = FidlEndpoint(
    _CUSTOM_BATTERY_MONIKER, f"{BATTERY_SERVICE}/default/battery"
)
_UNKNOWN_ERROR_CODE = 20


class BatteryTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for Battery affordance."""

    async def asyncSetUp(self) -> None:
        await super().asyncSetUp()
        GlobalHandleWaker()._reset_for_testing()

        self.component_obj = mock.create_autospec(
            component_affordance.Component, instance=True
        )
        self.component_obj.find_capability_monikers.return_value = (
            _BATTERY_MONIKER,
        )

        self.reboot_affordance_obj = mock.create_autospec(
            affordances_capable.RebootCapableDevice,
            instance=True,
        )
        self.fuchsia_device_close_obj = mock.create_autospec(
            affordances_capable.FuchsiaDeviceClose,
            instance=True,
        )
        self.fc_transport_obj = mock.create_autospec(
            fc_transport.FuchsiaController,
            instance=True,
        )

        self.battery = Battery(
            device_name="fuchsia-test-device",
            component=self.component_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            fuchsia_device_close=self.fuchsia_device_close_obj,
        )

    async def test_verify_supported_failure(self) -> None:
        """Verifies `verify_supported` raises `NotSupportedError` when capability is missing or querying fails."""
        self.component_obj.find_capability_monikers.return_value = ()
        with self.assertRaises(errors.NotSupportedError):
            Battery(
                device_name="fuchsia-test-device",
                component=self.component_obj,
                fuchsia_controller=self.fc_transport_obj,
                reboot_affordance=self.reboot_affordance_obj,
                fuchsia_device_close=self.fuchsia_device_close_obj,
            )

        self.component_obj.find_capability_monikers.return_value = (
            _DEVFS_MONIKER,
        )
        with self.assertRaises(errors.NotSupportedError):
            Battery(
                device_name="fuchsia-test-device",
                component=self.component_obj,
                fuchsia_controller=self.fc_transport_obj,
                reboot_affordance=self.reboot_affordance_obj,
                fuchsia_device_close=self.fuchsia_device_close_obj,
            )

        self.component_obj.find_capability_monikers.side_effect = (
            component_errors.ComponentError("component error")
        )
        with self.assertRaises(errors.NotSupportedError):
            Battery(
                device_name="fuchsia-test-device",
                component=self.component_obj,
                fuchsia_controller=self.fc_transport_obj,
                reboot_affordance=self.reboot_affordance_obj,
                fuchsia_device_close=self.fuchsia_device_close_obj,
            )

    async def test_moniker_override_bypasses_capability_lookup(self) -> None:
        """Verifies explicit `moniker` skips capability discovery in init and make_ready."""
        self.component_obj.find_capability_monikers.reset_mock()
        custom_battery = Battery(
            device_name="fuchsia-test-device",
            component=self.component_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            fuchsia_device_close=self.fuchsia_device_close_obj,
            moniker=_CUSTOM_BATTERY_MONIKER,
        )
        self.component_obj.find_capability_monikers.assert_not_called()

        await custom_battery.make_ready()

        self.component_obj.find_capability_monikers.assert_not_called()
        self.fc_transport_obj.connect_device_proxy.assert_called_once_with(
            _CUSTOM_BATTERY_ENDPOINT
        )

    async def test_make_ready_raises_when_capability_disappears(self) -> None:
        """Verifies `make_ready` raises `BatteryDeviceNotFoundError` when capability lookup returns empty."""
        self.component_obj.find_capability_monikers.return_value = ()

        with self.assertRaises(BatteryDeviceNotFoundError):
            await self.battery.make_ready()

    async def test_make_ready_connects_to_discovered_moniker_skipping_devfs(
        self,
    ) -> None:
        """Verifies `make_ready` skips devfs_driver and connects to the first non-devfs moniker."""
        self.component_obj.find_capability_monikers.return_value = (
            _DEVFS_MONIKER,
            _BATTERY_MONIKER,
        )
        await self.battery.make_ready()

        self.component_obj.find_capability_monikers.assert_called_with(
            BATTERY_SERVICE
        )
        self.fc_transport_obj.connect_device_proxy.assert_called_once_with(
            _BATTERY_ENDPOINT
        )

    async def test_make_ready_raises_on_connection_error(self) -> None:
        """Test make_ready raises BatteryDeviceNotFoundError on connection or component error."""
        self.component_obj.find_capability_monikers.side_effect = (
            component_errors.ComponentError("component error")
        )
        with self.assertRaises(BatteryDeviceNotFoundError):
            await self.battery.make_ready()

        self.component_obj.find_capability_monikers.side_effect = None
        self.component_obj.find_capability_monikers.return_value = (
            _BATTERY_MONIKER,
        )
        self.fc_transport_obj.connect_device_proxy.side_effect = (
            fc_errors.FuchsiaControllerError("error")
        )

        with self.assertRaises(BatteryDeviceNotFoundError):
            await self.battery.make_ready()

    async def test_make_ready_propagates_unexpected_exceptions(self) -> None:
        """Test make_ready propagates unexpected exceptions (e.g. Mobly
        signals) raised while connecting to the Battery proxy."""
        self.fc_transport_obj.connect_device_proxy.side_effect = (
            signals.TestAbortAll("abort")
        )

        with self.assertRaises(signals.TestAbortAll):
            await self.battery.make_ready()

    async def test_get_spec_success(self) -> None:
        """Test get_spec successfully returns BatterySpec."""
        mock_proxy = mock.AsyncMock()
        mock_fidl_spec = f_battery.Spec(
            design_capacity_uah=4000000,
            design_voltage_uv=3800000,
            chemistry="Li-ion",
        )
        mock_res = mock.MagicMock()
        mock_res.err = None
        mock_res.response = mock.MagicMock()
        mock_res.response.spec = mock_fidl_spec
        mock_proxy.get_spec.return_value = mock_res

        self.battery._proxy = mock_proxy
        self.battery._ready = True

        spec = await self.battery.get_spec()
        self.assertEqual(spec.design_capacity_uah, 4000000)
        self.assertEqual(spec.chemistry, "Li-ion")

    async def test_get_status_success(self) -> None:
        """Test get_status successfully returns BatteryStatus."""
        mock_proxy = mock.AsyncMock()
        mock_fidl_status = f_battery.Status(
            level_percent=85.5,
            remaining_capacity_uah=3400000,
        )
        mock_res = mock.MagicMock()
        mock_res.err = None
        mock_res.response = mock.MagicMock()
        mock_res.response.status = mock_fidl_status
        mock_proxy.get_status.return_value = mock_res

        self.battery._proxy = mock_proxy
        self.battery._ready = True

        status = await self.battery.get_status()
        self.assertEqual(status.level_percent, 85.5)
        self.assertEqual(status.soc_percent, 86)
        self.assertEqual(status.remaining_capacity_uah, 3400000)

    async def test_get_status_error(self) -> None:
        """Verifies `BatteryRequestError` decodes `f_battery.Error` and unknown codes."""
        mock_proxy = mock.AsyncMock()
        self.battery._proxy = mock_proxy
        self.battery._ready = True

        mock_proxy.get_status.return_value = mock.MagicMock(
            err=f_battery.Error.IO
        )
        with self.assertRaises(BatteryRequestError) as io_ctx:
            await self.battery.get_status()
        self.assertEqual(io_ctx.exception.error, f_battery.Error.IO)
        self.assertIn("IO", str(io_ctx.exception))

        mock_proxy.watch.return_value = mock.MagicMock(
            err=f_battery.Error.ALREADY_WATCHING
        )
        with self.assertRaises(BatteryRequestError) as watch_ctx:
            await self.battery.watch()
        self.assertEqual(
            watch_ctx.exception.error, f_battery.Error.ALREADY_WATCHING
        )
        self.assertIn("ALREADY_WATCHING", str(watch_ctx.exception))

        mock_proxy.get_status.return_value = mock.MagicMock(
            err=_UNKNOWN_ERROR_CODE
        )
        with self.assertRaises(BatteryRequestError) as unknown_ctx:
            await self.battery.get_status()
        self.assertEqual(unknown_ctx.exception.error, _UNKNOWN_ERROR_CODE)

    async def test_configure_watch_success(self) -> None:
        """Test configure_watch successfully returns WatchOptions."""
        mock_proxy = mock.AsyncMock()
        mock_fidl_effective = f_battery.WatchOptions(
            interest=f_battery.Status(level_percent=0.0),
        )
        mock_res = mock.MagicMock()
        mock_res.err = None
        mock_res.response = mock.MagicMock()
        mock_res.response.effective_options = mock_fidl_effective
        mock_proxy.configure_watch.return_value = mock_res

        self.battery._proxy = mock_proxy
        self.battery._ready = True

        options = await self.battery.configure_watch(
            interest=BatteryStatus(level_percent=0.0)
        )
        self.assertIsNotNone(options.interest)
        mock_proxy.configure_watch.assert_awaited_once()

    async def test_watch_success(self) -> None:
        """Test watch successfully returns BatteryStatus."""
        mock_proxy = mock.AsyncMock()
        mock_fidl_status = f_battery.Status(
            level_percent=100.0,
            present=True,
        )
        mock_res = mock.MagicMock()
        mock_res.err = None
        mock_res.response = mock.MagicMock()
        mock_res.response.status = mock_fidl_status
        mock_proxy.watch.return_value = mock_res

        self.battery._proxy = mock_proxy
        self.battery._ready = True

        status = await self.battery.watch()
        self.assertEqual(status.level_percent, 100.0)
        self.assertTrue(status.present)
        mock_proxy.watch.assert_awaited_once_with(lease=None)

    def test_battery_status_soc_percent(self) -> None:
        """Verifies `BatteryStatus.soc_percent` rounds percentages and preserves `None`."""
        self.assertIsNone(BatteryStatus(level_percent=None).soc_percent)
        self.assertEqual(BatteryStatus(level_percent=49.6).soc_percent, 50)
        self.assertEqual(BatteryStatus(level_percent=50.4).soc_percent, 50)
        self.assertEqual(BatteryStatus(level_percent=0.0).soc_percent, 0)
        self.assertEqual(BatteryStatus(level_percent=100.0).soc_percent, 100)


if __name__ == "__main__":
    unittest.main()
