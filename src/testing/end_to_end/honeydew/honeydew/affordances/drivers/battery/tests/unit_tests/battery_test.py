# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for Battery affordance."""

import asyncio
import contextlib
import datetime
import unittest
from collections.abc import Iterator
from unittest import mock

import fidl_fuchsia_hardware_power_battery as f_battery
from fidl import GlobalHandleWaker
from honeydew import affordances_capable, errors
from honeydew.affordances.component import component as component_affordance
from honeydew.affordances.component import errors as component_errors
from honeydew.affordances.drivers.battery import battery as battery_affordance
from honeydew.affordances.drivers.battery.battery import (
    BATTERY_SERVICE,
    Battery,
    BatteryStatus,
)
from honeydew.affordances.drivers.battery.errors import (
    BatteryChargeError,
    BatteryDeviceNotFoundError,
    BatteryDrainError,
    BatteryRequestError,
)
from honeydew.affordances.drivers.charger import charger as charger_affordance
from honeydew.affordances.drivers.charger import errors as charger_errors
from honeydew.affordances.drivers.charger import types as charger_types
from honeydew.transports.fuchsia_controller import errors as fc_errors
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing.custom_types import FidlEndpoint
from honeydew.utils import control_flows, deadline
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


class _FakeClock:
    """Fake wall clock patching Honeydew deadlines and async sleeps."""

    def __init__(self, start: datetime.datetime) -> None:
        self.now = start
        self.sleeps: list[datetime.timedelta] = []

    def current_time(
        self, tz: datetime.tzinfo | None = None
    ) -> datetime.datetime:
        if tz is None:
            return self.now.replace(tzinfo=None)
        return self.now.astimezone(tz)

    async def sleep_until(self, target_deadline: deadline.Deadline) -> None:
        remaining = target_deadline.remaining_duration()
        assert remaining is not None
        duration = max(datetime.timedelta(0), remaining)
        self.sleeps.append(duration)
        self.now += duration


@contextlib.contextmanager
def _fake_clock() -> Iterator[_FakeClock]:
    clock = _FakeClock(
        datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc)
    )
    with (
        mock.patch.object(
            deadline, "datetime", wraps=datetime.datetime
        ) as mock_datetime,
        mock.patch.object(
            control_flows,
            "sleep_until_deadline",
            side_effect=clock.sleep_until,
            autospec=True,
        ),
    ):
        mock_datetime.now.side_effect = clock.current_time
        yield clock


def _battery_status(
    level_percent: float | None,
    *,
    present: bool | None = None,
) -> BatteryStatus:
    return BatteryStatus(level_percent=level_percent, present=present)


class BatteryDrainChargeTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for `Battery.drain` and `Battery.charge`."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_charger = mock.create_autospec(
            charger_affordance.Charger, instance=True, spec_set=True
        )
        self.mock_charger.get_status.return_value = charger_types.ChargerStatus(
            online=True
        )
        self.battery = self._make_battery(charger=lambda: self.mock_charger)
        self.get_status_mock = mock.AsyncMock()
        setattr(self.battery, "get_status", self.get_status_mock)

    def _make_battery(
        self,
        *,
        charger: mock.Mock | object = None,
    ) -> Battery:
        return Battery(
            device_name="fuchsia-test-device",
            component=mock.create_autospec(
                component_affordance.Component, instance=True
            ),
            fuchsia_controller=mock.create_autospec(
                fc_transport.FuchsiaController, instance=True
            ),
            reboot_affordance=mock.create_autospec(
                affordances_capable.RebootCapableDevice, instance=True
            ),
            fuchsia_device_close=mock.create_autospec(
                affordances_capable.FuchsiaDeviceClose, instance=True
            ),
            moniker=_BATTERY_MONIKER,
            charger=charger,  # type: ignore[arg-type]
        )

    async def test_drain_to_target(self) -> None:
        """Verifies `drain` sets DISCHARGING, logs INFO, skips None, clears override."""
        self.get_status_mock.side_effect = (
            _battery_status(80.0),
            _battery_status(None),
            _battery_status(65.4),
            _battery_status(50.2),
        )
        observed: list[int] = []
        poll_interval = datetime.timedelta(seconds=10)

        with (
            _fake_clock() as clock,
            self.assertLogs(battery_affordance._LOGGER, level="INFO") as logs,
        ):
            final_soc = await self.battery.drain(
                target_soc_percent=50,
                poll_interval=poll_interval,
                timeout=datetime.timedelta(minutes=5),
                on_progress=observed.append,
            )

        self.assertEqual(final_soc, 50)
        self.assertSequenceEqual(observed, (65, 50))
        self.assertSequenceEqual(clock.sleeps, (poll_interval,) * 3)
        self.assertEqual(len(logs.output), 3)
        self.mock_charger.set_override.assert_awaited_once_with(
            battery_affordance._DISCHARGING_CONTROL
        )
        self.mock_charger.clear_overrides.assert_awaited_once_with(
            battery_affordance._DISCHARGING_CONTROL
        )

    async def test_drain_already_at_target(self) -> None:
        """Verifies `drain` returns immediately without touching `charger`."""
        self.get_status_mock.return_value = _battery_status(40.0)

        final_soc = await self.battery.drain(target_soc_percent=50)

        self.assertEqual(final_soc, 40)
        self.mock_charger.set_override.assert_not_called()
        self.mock_charger.clear_overrides.assert_not_called()

    async def test_drain_requires_supported_charger(self) -> None:
        """Verifies `drain` raises `NotSupportedError` when `charger` is unset."""
        battery_only = self._make_battery(charger=None)
        status_mock = mock.AsyncMock(return_value=_battery_status(80.0))
        setattr(battery_only, "get_status", status_mock)

        with self.assertRaises(errors.NotSupportedError):
            await battery_only.drain(target_soc_percent=50)

    async def test_drain_clears_override_on_timeout(self) -> None:
        """Verifies `drain` raises `BatteryDrainError` and clears override."""
        self.get_status_mock.return_value = _battery_status(80.0)

        with _fake_clock():
            with self.assertRaisesRegex(BatteryDrainError, "80%"):
                await self.battery.drain(
                    target_soc_percent=50,
                    poll_interval=datetime.timedelta(seconds=30),
                    timeout=datetime.timedelta(seconds=60),
                )

        self.mock_charger.set_override.assert_awaited_once_with(
            battery_affordance._DISCHARGING_CONTROL
        )
        self.mock_charger.clear_overrides.assert_awaited_once_with(
            battery_affordance._DISCHARGING_CONTROL
        )

    async def test_drain_clears_override_on_failure(self) -> None:
        """Verifies `drain` clears override when reading battery status fails."""
        self.get_status_mock.side_effect = (
            _battery_status(80.0),
            RuntimeError("battery read failed"),
        )

        with _fake_clock():
            with self.assertRaisesRegex(RuntimeError, "battery read failed"):
                await self.battery.drain(
                    target_soc_percent=50,
                    poll_interval=datetime.timedelta(seconds=10),
                    timeout=datetime.timedelta(minutes=5),
                )

        self.mock_charger.clear_overrides.assert_awaited_once_with(
            battery_affordance._DISCHARGING_CONTROL
        )

    async def test_drain_rejects_out_of_range_target(self) -> None:
        """Verifies `drain` rejects targets outside `[MIN_DRAIN_SOC_PERCENT, 100]`."""
        for bad_target in (battery_affordance.MIN_DRAIN_SOC_PERCENT - 1, 101):
            with self.subTest(target=bad_target):
                with self.assertRaises(ValueError):
                    await self.battery.drain(target_soc_percent=bad_target)

    async def test_drain_unknown_soc(self) -> None:
        """Verifies `drain` raises `BatteryDrainError` when SoC is None."""
        self.get_status_mock.return_value = _battery_status(None)

        with self.assertRaisesRegex(BatteryDrainError, "unknown"):
            await self.battery.drain(target_soc_percent=50)

        self.mock_charger.set_override.assert_not_called()

    async def test_drain_battery_not_present(self) -> None:
        """Verifies `drain` raises `BatteryDrainError` when battery missing."""
        self.get_status_mock.return_value = _battery_status(80.0, present=False)

        with self.assertRaisesRegex(BatteryDrainError, "present"):
            await self.battery.drain(target_soc_percent=50)

        self.mock_charger.set_override.assert_not_called()

    async def test_charge_to_target(self) -> None:
        """Verifies `charge` clears discharge override and polls SoC."""
        self.get_status_mock.side_effect = (
            _battery_status(40.0),
            _battery_status(55.0),
            _battery_status(80.4),
        )
        observed: list[int] = []
        poll_interval = datetime.timedelta(seconds=15)

        with _fake_clock() as clock:
            final_soc = await self.battery.charge(
                target_soc_percent=80,
                poll_interval=poll_interval,
                timeout=datetime.timedelta(minutes=5),
                on_progress=observed.append,
            )

        self.assertEqual(final_soc, 80)
        self.assertSequenceEqual(observed, (55, 80))
        self.assertSequenceEqual(clock.sleeps, (poll_interval,) * 2)
        self.mock_charger.clear_overrides.assert_awaited_once_with(
            battery_affordance._DISCHARGING_CONTROL
        )
        self.mock_charger.get_status.assert_awaited_once_with()
        self.mock_charger.set_override.assert_not_called()

    async def test_charge_already_at_target(self) -> None:
        """Verifies `charge` returns immediately without touching `charger`."""
        self.get_status_mock.return_value = _battery_status(85.0)

        final_soc = await self.battery.charge(target_soc_percent=80)

        self.assertEqual(final_soc, 85)
        self.mock_charger.clear_overrides.assert_not_called()
        self.mock_charger.get_status.assert_not_called()

    async def test_charge_ignores_not_supported_charger(self) -> None:
        """Verifies `charge` tolerates unsupported `DebugService` or charger."""
        with self.subTest(scenario="no_debug_service_and_online_none"):
            self.mock_charger.clear_overrides.side_effect = (
                errors.NotSupportedError("no debug service")
            )
            self.mock_charger.get_status.return_value = (
                charger_types.ChargerStatus(online=None)
            )
            self.get_status_mock.side_effect = (
                _battery_status(40.0),
                _battery_status(60.0),
            )
            with _fake_clock():
                final_soc = await self.battery.charge(
                    target_soc_percent=60,
                    poll_interval=datetime.timedelta(seconds=10),
                    timeout=datetime.timedelta(minutes=1),
                )
            self.assertEqual(final_soc, 60)

        with self.subTest(scenario="no_charger_getter"):
            battery_only = self._make_battery(charger=None)
            status_mock = mock.AsyncMock(
                side_effect=(_battery_status(40.0), _battery_status(60.0))
            )
            setattr(battery_only, "get_status", status_mock)
            with _fake_clock():
                final_soc = await battery_only.charge(
                    target_soc_percent=60,
                    poll_interval=datetime.timedelta(seconds=10),
                    timeout=datetime.timedelta(minutes=1),
                )
            self.assertEqual(final_soc, 60)

        with self.subTest(scenario="lazy_charger_raises_not_supported"):
            charger_getter = mock.Mock(
                side_effect=errors.NotSupportedError("no charger")
            )
            battery_only = self._make_battery(charger=charger_getter)
            status_mock = mock.AsyncMock(
                side_effect=(_battery_status(40.0), _battery_status(60.0))
            )
            setattr(battery_only, "get_status", status_mock)
            with _fake_clock():
                final_soc = await battery_only.charge(
                    target_soc_percent=60,
                    poll_interval=datetime.timedelta(seconds=10),
                    timeout=datetime.timedelta(minutes=1),
                )
            self.assertEqual(final_soc, 60)
            charger_getter.assert_called_once_with()

    async def test_charge_raises_when_charger_offline(self) -> None:
        """Verifies `charge` raises `BatteryChargeError` if charger offline."""
        self.get_status_mock.return_value = _battery_status(40.0)
        self.mock_charger.get_status.return_value = charger_types.ChargerStatus(
            online=False
        )

        with self.assertRaisesRegex(BatteryChargeError, "offline"):
            await self.battery.charge(target_soc_percent=80)

    async def test_charge_timeout(self) -> None:
        """Verifies `charge` raises `BatteryChargeError` on timeout."""
        self.get_status_mock.return_value = _battery_status(40.0)

        with _fake_clock():
            with self.assertRaisesRegex(BatteryChargeError, "40%"):
                await self.battery.charge(
                    target_soc_percent=80,
                    poll_interval=datetime.timedelta(seconds=30),
                    timeout=datetime.timedelta(seconds=60),
                )

    async def test_charge_rejects_out_of_range_target(self) -> None:
        """Verifies `charge` rejects targets outside `[0, 100]`."""
        for bad_target in (-1, 101):
            with self.subTest(target=bad_target):
                with self.assertRaises(ValueError):
                    await self.battery.charge(target_soc_percent=bad_target)

    async def test_charge_unknown_soc(self) -> None:
        """Verifies `charge` raises `BatteryChargeError` when SoC is None."""
        self.get_status_mock.return_value = _battery_status(None)

        with self.assertRaisesRegex(BatteryChargeError, "unknown"):
            await self.battery.charge(target_soc_percent=80)

        self.mock_charger.clear_overrides.assert_not_called()

    async def test_charge_battery_not_present(self) -> None:
        """Verifies `charge` raises `BatteryChargeError` when battery missing."""
        self.get_status_mock.return_value = _battery_status(40.0, present=False)

        with self.assertRaisesRegex(BatteryChargeError, "present"):
            await self.battery.charge(target_soc_percent=80)

        self.mock_charger.clear_overrides.assert_not_called()
        self.mock_charger.get_status.assert_not_called()

    def test_next_poll_delay_adaptive_bounds(self) -> None:
        """Verifies adaptive poll delay clamps to [30s, 5m]."""
        self.assertEqual(
            battery_affordance._next_poll_delay(50, 50, None),
            battery_affordance._BATTERY_POLL_PER_PERCENT,
        )
        self.assertEqual(
            battery_affordance._next_poll_delay(51, 50, None),
            battery_affordance._BATTERY_POLL_PER_PERCENT,
        )
        self.assertEqual(
            battery_affordance._next_poll_delay(55, 50, None),
            datetime.timedelta(seconds=150),
        )
        self.assertEqual(
            battery_affordance._next_poll_delay(80, 50, None),
            battery_affordance._BATTERY_MAX_POLL_INTERVAL,
        )
        self.assertEqual(
            battery_affordance._next_poll_delay(
                80, 50, datetime.timedelta(seconds=7)
            ),
            datetime.timedelta(seconds=7),
        )

    async def test_drain_adaptive_polling(self) -> None:
        """Verifies `drain` scales default polling by distance to target."""
        self.get_status_mock.side_effect = (
            _battery_status(80.0),
            _battery_status(58.0),
            _battery_status(51.0),
            _battery_status(50.0),
        )

        with _fake_clock() as clock:
            final_soc = await self.battery.drain(
                target_soc_percent=50,
                timeout=datetime.timedelta(hours=1),
            )

        self.assertEqual(final_soc, 50)
        self.assertSequenceEqual(
            clock.sleeps,
            (
                datetime.timedelta(minutes=5),
                datetime.timedelta(seconds=240),
                datetime.timedelta(seconds=30),
            ),
        )

    async def test_charge_adaptive_polling(self) -> None:
        """Verifies `charge` scales default polling by distance to target."""
        self.get_status_mock.side_effect = (
            _battery_status(40.0),
            _battery_status(72.0),
            _battery_status(78.0),
            _battery_status(80.0),
        )

        with _fake_clock() as clock:
            final_soc = await self.battery.charge(
                target_soc_percent=80,
                timeout=datetime.timedelta(hours=1),
            )

        self.assertEqual(final_soc, 80)
        self.assertSequenceEqual(
            clock.sleeps,
            (
                datetime.timedelta(minutes=5),
                datetime.timedelta(seconds=240),
                datetime.timedelta(seconds=60),
            ),
        )

    async def test_adaptive_polling_caps_sleep_to_remaining_timeout(
        self,
    ) -> None:
        """Verifies adaptive sleeps clamp to remaining deadline before timeout."""
        self.get_status_mock.side_effect = (
            _battery_status(80.0),
            _battery_status(79.0),
            _battery_status(79.0),
        )
        with _fake_clock() as drain_clock:
            with self.assertRaisesRegex(BatteryDrainError, "79%"):
                await self.battery.drain(
                    target_soc_percent=50,
                    timeout=datetime.timedelta(minutes=6),
                )
        self.assertSequenceEqual(
            drain_clock.sleeps,
            (datetime.timedelta(minutes=5), datetime.timedelta(minutes=1)),
        )

        self.get_status_mock.side_effect = (
            _battery_status(40.0),
            _battery_status(75.0),
            _battery_status(75.0),
        )
        with _fake_clock() as charge_clock:
            with self.assertRaisesRegex(BatteryChargeError, "75%"):
                await self.battery.charge(
                    target_soc_percent=80,
                    timeout=datetime.timedelta(minutes=6),
                )
        self.assertSequenceEqual(
            charge_clock.sleeps,
            (datetime.timedelta(minutes=5), datetime.timedelta(minutes=1)),
        )

    async def test_rejects_non_positive_poll_interval(self) -> None:
        """Verifies `drain` and `charge` reject non-positive durations."""
        for bad_duration in (
            datetime.timedelta(0),
            datetime.timedelta(seconds=-5),
        ):
            with self.subTest(poll_interval=bad_duration):
                with self.assertRaisesRegex(ValueError, "poll_interval"):
                    await self.battery.drain(
                        target_soc_percent=50,
                        poll_interval=bad_duration,
                    )
                with self.assertRaisesRegex(ValueError, "poll_interval"):
                    await self.battery.charge(
                        target_soc_percent=80,
                        poll_interval=bad_duration,
                    )
            with self.subTest(timeout=bad_duration):
                with self.assertRaisesRegex(ValueError, "timeout"):
                    await self.battery.drain(
                        target_soc_percent=50,
                        timeout=bad_duration,
                    )
                with self.assertRaisesRegex(ValueError, "timeout"):
                    await self.battery.charge(
                        target_soc_percent=80,
                        timeout=bad_duration,
                    )
        self.get_status_mock.assert_not_called()

    async def test_drain_clears_override_on_cancellation(self) -> None:
        """Verifies `drain` clears `DISCHARGING` when cancelled mid-poll."""
        self.get_status_mock.return_value = _battery_status(80.0)

        with (
            _fake_clock(),
            mock.patch.object(
                control_flows,
                "sleep_until_deadline",
                side_effect=asyncio.CancelledError,
            ),
        ):
            with self.assertRaises(asyncio.CancelledError):
                await self.battery.drain(target_soc_percent=50)

        self.mock_charger.clear_overrides.assert_awaited_once_with(
            charger_types.ControlOptions(
                operating_mode=charger_types.OperatingMode.DISCHARGING
            )
        )

    async def test_drain_set_override_error_cleanup(self) -> None:
        """Verifies `drain` cleanup policy when `set_override` fails."""
        self.get_status_mock.return_value = _battery_status(80.0)
        expected_control = charger_types.ControlOptions(
            operating_mode=charger_types.OperatingMode.DISCHARGING
        )

        with self.subTest(scenario="transport_error"):
            self.mock_charger.clear_overrides.reset_mock()
            self.mock_charger.set_override.side_effect = (
                charger_errors.HoneydewChargerError("reply lost")
            )
            with self.assertRaises(charger_errors.HoneydewChargerError):
                await self.battery.drain(target_soc_percent=50)
            self.mock_charger.clear_overrides.assert_awaited_once_with(
                expected_control
            )

        with self.subTest(scenario="not_supported"):
            self.mock_charger.clear_overrides.reset_mock()
            self.mock_charger.set_override.side_effect = (
                errors.NotSupportedError("no debug")
            )
            with self.assertRaises(errors.NotSupportedError):
                await self.battery.drain(target_soc_percent=50)
            self.mock_charger.clear_overrides.assert_not_called()

    async def test_drain_clear_overrides_retries_and_preserves_original_error(
        self,
    ) -> None:
        """Verifies `clear_overrides` retries and preserves unwinding errors."""
        with self.subTest(scenario="transient_retry_succeeds"):
            self.mock_charger.clear_overrides.reset_mock()
            self.mock_charger.clear_overrides.side_effect = (
                charger_errors.HoneydewChargerError("io"),
                None,
            )
            self.get_status_mock.side_effect = (
                _battery_status(60.0),
                _battery_status(50.0),
            )
            with _fake_clock():
                soc = await self.battery.drain(
                    target_soc_percent=50,
                    poll_interval=datetime.timedelta(seconds=10),
                )
            self.assertEqual(soc, 50)
            self.assertEqual(self.mock_charger.clear_overrides.call_count, 2)

        with self.subTest(scenario="persistent_error_on_normal_return"):
            self.mock_charger.clear_overrides.reset_mock()
            self.mock_charger.clear_overrides.side_effect = (
                charger_errors.HoneydewChargerError("io")
            )
            self.get_status_mock.side_effect = (
                _battery_status(60.0),
                _battery_status(50.0),
            )
            with _fake_clock():
                with self.assertRaises(charger_errors.HoneydewChargerError):
                    await self.battery.drain(
                        target_soc_percent=50,
                        poll_interval=datetime.timedelta(seconds=10),
                    )
            self.assertEqual(
                self.mock_charger.clear_overrides.call_count,
                battery_affordance._CLEAR_OVERRIDE_ATTEMPTS,
            )

        with self.subTest(scenario="persistent_error_while_unwinding"):
            self.mock_charger.clear_overrides.reset_mock()
            self.mock_charger.clear_overrides.side_effect = (
                charger_errors.HoneydewChargerError("io")
            )
            self.get_status_mock.side_effect = (
                _battery_status(60.0),
                RuntimeError("boom"),
            )
            with _fake_clock():
                with self.assertRaisesRegex(RuntimeError, "boom"):
                    await self.battery.drain(
                        target_soc_percent=50,
                        poll_interval=datetime.timedelta(seconds=10),
                    )
            self.assertEqual(
                self.mock_charger.clear_overrides.call_count,
                battery_affordance._CLEAR_OVERRIDE_ATTEMPTS,
            )


if __name__ == "__main__":
    unittest.main()
