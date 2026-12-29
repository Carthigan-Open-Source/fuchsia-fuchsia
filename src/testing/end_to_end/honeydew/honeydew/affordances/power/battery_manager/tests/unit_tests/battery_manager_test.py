# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for the Honeydew battery_manager affordance."""

import datetime
import typing
import unittest
from unittest import mock

import fidl
import fidl_fuchsia_hardware_power_charger as f_charger
import fidl_fuchsia_power_battery_test as spower
import fuchsia_controller_py as fcp
from honeydew import affordances_capable, errors
from honeydew.affordances.component import component as component_affordance
from honeydew.affordances.component import errors as component_errors
from honeydew.affordances.drivers.charger import types as charger_types
from honeydew.affordances.power.battery_manager import battery_manager
from honeydew.affordances.power.battery_manager import errors as bm_errors
from honeydew.affordances.power.battery_manager import types as bm_types
from honeydew.transports.fuchsia_controller import errors as fc_errors
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing import custom_types
from mobly import signals

_TEST_DEVICE_NAME = "fuchsia-test-device"
_ALT_MONIKER = "bootstrap/alt_battery_manager"
_GOVERNOR = "fake_governor"
_GOVERNOR_URL = "fuchsia-pkg://fuchsia.com/fake_governor#meta/fake_governor.cm"
_SAMPLE_INTERVAL = datetime.timedelta(seconds=30)
_NS_PER_MICROSECOND = 1_000
_ONE_MICROSECOND = datetime.timedelta(microseconds=1)
_VOTES = charger_types.ControlOptions(
    operating_mode=charger_types.OperatingMode.CHARGING,
    charge_current_limit_ua=1_000_000,
    float_voltage_uv=4_400_000,
)
_TOP_OFF_DURATION = datetime.timedelta(seconds=30)
_CHARGE_CURRENT_LIMIT_UA = 500_000
_TEST_HANDLE = 42
_UNKNOWN_ERROR_CODE = 99


def _charge_control() -> spower.ChargeControlState:
    return spower.ChargeControlState(
        governors=[
            spower.GovernorState(
                name=_GOVERNOR,
                url=_GOVERNOR_URL,
                lifecycle=spower.GovernorLifecycle.RUNNING,
                restarts=0,
                sample_interval=(_SAMPLE_INTERVAL // _ONE_MICROSECOND)
                * _NS_PER_MICROSECOND,
                votes=_VOTES.to_fidl(),
                overrides=f_charger.ControlOptions(),
            )
        ],
        overrides=f_charger.ControlOptions(),
        effective=_VOTES.to_fidl(),
    )


def _mock_debug_proxy() -> mock.MagicMock:
    proxy = typing.cast(
        mock.MagicMock,
        mock.create_autospec(spower.GovernorDebugClient, instance=True),
    )
    proxy.get_state = mock.AsyncMock()
    proxy.open_governor = mock.AsyncMock()
    proxy.set_control = mock.AsyncMock()
    proxy.clear_control = mock.AsyncMock()
    return proxy


def _mock_governor_proxy() -> mock.MagicMock:
    proxy = typing.cast(
        mock.MagicMock,
        mock.create_autospec(spower.GovernorClient, instance=True),
    )
    proxy.get_state = mock.AsyncMock()
    proxy.pause = mock.AsyncMock()
    proxy.resume = mock.AsyncMock()
    proxy.set_control = mock.AsyncMock()
    proxy.clear_control = mock.AsyncMock()
    return proxy


class BatteryManagerTypesTests(unittest.TestCase):
    """Unit tests for `battery_manager` dataclasses and FIDL conversions."""

    def test_state_fidl_round_trip(self) -> None:
        """Verifies `BatteryManagerState` and `GovernorState` round-trip cleanly."""
        charge_control = _charge_control()
        parsed = bm_types.BatteryManagerState.from_fidl(charge_control)
        self.assertEqual(set(parsed.governors), {_GOVERNOR})
        governor = parsed.governors[_GOVERNOR]
        self.assertEqual(governor.name, _GOVERNOR)
        self.assertEqual(governor.url, _GOVERNOR_URL)
        self.assertEqual(governor.lifecycle, bm_types.GovernorLifecycle.RUNNING)
        self.assertEqual(governor.restarts, 0)
        self.assertEqual(governor.sample_interval, _SAMPLE_INTERVAL)
        self.assertEqual(governor.votes, _VOTES)
        self.assertEqual(governor.overrides, charger_types.ControlOptions())
        self.assertEqual(parsed.overrides, charger_types.ControlOptions())
        self.assertEqual(parsed.effective, _VOTES)
        self.assertEqual(
            bm_types.BatteryManagerState.from_fidl(parsed.to_fidl()), parsed
        )

    def test_optional_none_fields(self) -> None:
        """Verifies absent optional `GovernorState` FIDL fields parse as `None`."""
        charge_control = _charge_control()
        assert charge_control.governors is not None
        charge_control.governors[0].url = None
        charge_control.governors[0].sample_interval = None

        parsed = bm_types.BatteryManagerState.from_fidl(
            charge_control
        ).governors[_GOVERNOR]
        self.assertIsNone(parsed.url)
        self.assertIsNone(parsed.sample_interval)
        self.assertEqual(
            bm_types.GovernorState.from_fidl(parsed.to_fidl()), parsed
        )

    def test_missing_required_fields_raise_value_error(self) -> None:
        """Verifies missing required FIDL fields raise `ValueError`."""
        with self.assertRaises(ValueError):
            bm_types.BatteryManagerState.from_fidl(spower.ChargeControlState())

        charge_control = _charge_control()
        assert charge_control.governors is not None
        charge_control.governors[0].restarts = None
        with self.assertRaises(ValueError):
            bm_types.BatteryManagerState.from_fidl(charge_control)


class BatteryManagerTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for the `BatteryManager` affordance."""

    async def asyncSetUp(self) -> None:
        await super().asyncSetUp()
        fidl.GlobalHandleWaker()._reset_for_testing()

        self.component_obj = mock.create_autospec(
            component_affordance.Component, instance=True
        )
        self.component_obj.find_capability_monikers.return_value = (
            battery_manager.BATTERY_MANAGER_MONIKER,
        )
        self.reboot_affordance_obj = mock.create_autospec(
            affordances_capable.RebootCapableDevice, instance=True
        )
        self.fuchsia_device_close_obj = mock.create_autospec(
            affordances_capable.FuchsiaDeviceClose, instance=True
        )
        self.fc_transport_obj = mock.create_autospec(
            fc_transport.FuchsiaController, instance=True
        )

        self.bm_obj = battery_manager.BatteryManager(
            device_name=_TEST_DEVICE_NAME,
            component=self.component_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            fuchsia_device_close=self.fuchsia_device_close_obj,
        )

    async def test_verify_supported_moniker_selection(self) -> None:
        """Verifies `verify_supported` prefers default moniker or falls back to first."""
        self.component_obj.find_capability_monikers.reset_mock()
        self.component_obj.find_capability_monikers.return_value = (
            _ALT_MONIKER,
            battery_manager.BATTERY_MANAGER_MONIKER,
        )
        obj = battery_manager.BatteryManager(
            device_name=_TEST_DEVICE_NAME,
            component=self.component_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            fuchsia_device_close=self.fuchsia_device_close_obj,
        )
        self.assertEqual(obj.moniker, battery_manager.BATTERY_MANAGER_MONIKER)
        self.component_obj.find_capability_monikers.assert_called_once_with(
            battery_manager.GOVERNOR_DEBUG_PROTOCOL
        )

        self.component_obj.find_capability_monikers.return_value = (
            _ALT_MONIKER,
        )
        alt_obj = battery_manager.BatteryManager(
            device_name=_TEST_DEVICE_NAME,
            component=self.component_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            fuchsia_device_close=self.fuchsia_device_close_obj,
        )
        self.assertEqual(alt_obj.moniker, _ALT_MONIKER)

    async def test_verify_supported_errors(self) -> None:
        """Verifies `verify_supported` raises `NotSupportedError` when absent or failing."""
        self.component_obj.find_capability_monikers.return_value = ()
        with self.assertRaises(errors.NotSupportedError):
            battery_manager.BatteryManager(
                device_name=_TEST_DEVICE_NAME,
                component=self.component_obj,
                fuchsia_controller=self.fc_transport_obj,
                reboot_affordance=self.reboot_affordance_obj,
                fuchsia_device_close=self.fuchsia_device_close_obj,
            )

        self.component_obj.find_capability_monikers.side_effect = (
            component_errors.ComponentError("component query failed")
        )
        with self.assertRaises(errors.NotSupportedError):
            battery_manager.BatteryManager(
                device_name=_TEST_DEVICE_NAME,
                component=self.component_obj,
                fuchsia_controller=self.fc_transport_obj,
                reboot_affordance=self.reboot_affordance_obj,
                fuchsia_device_close=self.fuchsia_device_close_obj,
            )

    async def test_explicit_moniker_skips_capability_lookup(self) -> None:
        """Verifies an explicit moniker skips `find_capability_monikers`."""
        self.component_obj.find_capability_monikers.reset_mock()
        obj = battery_manager.BatteryManager(
            device_name=_TEST_DEVICE_NAME,
            component=self.component_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            fuchsia_device_close=self.fuchsia_device_close_obj,
            moniker=_ALT_MONIKER,
        )
        await obj.make_ready()
        self.component_obj.find_capability_monikers.assert_not_called()
        self.fc_transport_obj.connect_device_proxy.assert_called_once_with(
            custom_types.FidlEndpoint(_ALT_MONIKER, spower.GovernorDebugMarker)
        )

    async def test_make_ready_and_close(self) -> None:
        """Verifies `make_ready` clears governor cache, maps errors, and `_close` resets."""
        self.bm_obj._governors[_GOVERNOR] = _mock_governor_proxy()
        await self.bm_obj.make_ready()
        self.assertEqual(self.bm_obj._governors, {})
        self.fc_transport_obj.connect_device_proxy.assert_called_once_with(
            custom_types.FidlEndpoint(
                battery_manager.BATTERY_MANAGER_MONIKER,
                spower.GovernorDebugMarker,
            )
        )

        self.bm_obj._governors[_GOVERNOR] = _mock_governor_proxy()
        await self.bm_obj._close()
        self.assertIsNone(self.bm_obj._proxy)
        self.assertEqual(self.bm_obj._governors, {})
        self.assertFalse(self.bm_obj._ready)

        self.fc_transport_obj.connect_device_proxy.side_effect = (
            fc_errors.FuchsiaControllerError("connect failed")
        )
        with self.assertRaises(bm_errors.BatteryManagerNotFoundError):
            await self.bm_obj.make_ready()

        self.fc_transport_obj.connect_device_proxy.side_effect = (
            signals.TestAbortAll("abort")
        )
        with self.assertRaises(signals.TestAbortAll):
            await self.bm_obj.make_ready()

    async def test_get_state_and_errors(self) -> None:
        """Verifies `get_state` parses FIDL state and surfaces framework, transport, and parse errors."""
        proxy = _mock_debug_proxy()
        charge_control = _charge_control()
        proxy.get_state.return_value = spower.GovernorDebugGetStateResult(
            response=charge_control
        )
        self.bm_obj._proxy = proxy
        self.bm_obj._ready = True

        state = await self.bm_obj.get_state()
        self.assertEqual(
            state, bm_types.BatteryManagerState.from_fidl(charge_control)
        )

        proxy.get_state.return_value = spower.GovernorDebugGetStateResult(
            response=spower.ChargeControlState()
        )
        with self.assertRaises(bm_errors.BatteryManagerError):
            await self.bm_obj.get_state()

        proxy.get_state.return_value = spower.GovernorDebugGetStateResult(
            framework_err=fidl.FrameworkError.UNKNOWN_METHOD
        )
        with self.assertRaises(bm_errors.BatteryManagerError):
            await self.bm_obj.get_state()

        proxy.get_state.side_effect = fcp.ZxStatus(
            fcp.ZxStatus.ZX_ERR_PEER_CLOSED
        )
        with self.assertRaises(bm_errors.BatteryManagerError):
            await self.bm_obj.get_state()
        self.assertIsNone(self.bm_obj._proxy)
        self.assertFalse(self.bm_obj._ready)

    async def test_governor_lifecycle_and_caching(self) -> None:
        """Verifies `open_governor` caching, `get_governor_state`, `pause`, `resume`, and error handling."""
        server_end = mock.MagicMock(spec=fcp.Channel)
        server_end.take.return_value = _TEST_HANDLE
        client_end = mock.MagicMock(spec=fcp.Channel)
        self.fc_transport_obj.channel_create.return_value = (
            server_end,
            client_end,
        )

        debug_proxy = _mock_debug_proxy()
        debug_proxy.open_governor.return_value = (
            spower.GovernorDebugOpenGovernorResult(response=None)
        )
        gov_proxy = _mock_governor_proxy()
        charge_control = _charge_control()
        assert charge_control.governors is not None
        gov_proxy.get_state.return_value = spower.GovernorGetStateResult(
            response=charge_control.governors[0]
        )
        gov_proxy.pause.return_value = spower.GovernorPauseResult(response=None)
        gov_proxy.resume.return_value = spower.GovernorResumeResult(
            response=None
        )

        self.bm_obj._proxy = debug_proxy
        self.bm_obj._ready = True

        with mock.patch.object(
            spower, "GovernorClient", return_value=gov_proxy, autospec=True
        ) as mock_gov_cls:
            gov_state = await self.bm_obj.get_governor_state(_GOVERNOR)
            await self.bm_obj.pause(_GOVERNOR)
            await self.bm_obj.resume(_GOVERNOR)

        debug_proxy.open_governor.assert_awaited_once_with(
            name=_GOVERNOR, governor=_TEST_HANDLE
        )
        mock_gov_cls.assert_called_once_with(client_end)
        self.assertEqual(gov_state.name, _GOVERNOR)
        gov_proxy.get_state.assert_awaited_once_with()
        gov_proxy.pause.assert_awaited_once_with()
        gov_proxy.resume.assert_awaited_once_with()

        # Generated framework_err union triggers BatteryManagerError on Pause.
        gov_proxy.pause.return_value = spower.GovernorPauseResult(
            framework_err=fidl.FrameworkError.UNKNOWN_METHOD
        )
        with self.assertRaises(bm_errors.BatteryManagerError):
            await self.bm_obj.pause(_GOVERNOR)

        # Transport error on a cached governor call evicts the cached handle.
        gov_proxy.pause.side_effect = fcp.ZxStatus(
            fcp.ZxStatus.ZX_ERR_PEER_CLOSED
        )
        with self.assertRaises(bm_errors.BatteryManagerError):
            await self.bm_obj.pause(_GOVERNOR)
        self.assertNotIn(_GOVERNOR, self.bm_obj._governors)

        # Malformed governor state and remaining governor transport errors.
        gov_proxy.get_state.return_value = spower.GovernorGetStateResult(
            response=spower.GovernorState()
        )
        self.bm_obj._governors[_GOVERNOR] = gov_proxy
        with self.assertRaises(bm_errors.BatteryManagerError):
            await self.bm_obj.get_governor_state(_GOVERNOR)

        transport_err = fcp.ZxStatus(fcp.ZxStatus.ZX_ERR_IO)
        gov_proxy.get_state.side_effect = transport_err
        gov_proxy.resume.side_effect = transport_err
        gov_proxy.set_control.side_effect = transport_err
        gov_proxy.clear_control.side_effect = transport_err
        limit = charger_types.ControlOptions(
            charge_current_limit_ua=_CHARGE_CURRENT_LIMIT_UA
        )
        for method_name, call in (
            (
                "get_governor_state",
                lambda: self.bm_obj.get_governor_state(_GOVERNOR),
            ),
            ("resume", lambda: self.bm_obj.resume(_GOVERNOR)),
            (
                "set_governor_override",
                lambda: self.bm_obj.set_governor_override(_GOVERNOR, limit),
            ),
            (
                "clear_governor_overrides",
                lambda: self.bm_obj.clear_governor_overrides(_GOVERNOR),
            ),
        ):
            with self.subTest(method=method_name):
                self.bm_obj._governors[_GOVERNOR] = gov_proxy
                with self.assertRaises(bm_errors.BatteryManagerError):
                    await call()
                self.assertNotIn(_GOVERNOR, self.bm_obj._governors)

    async def test_open_governor_errors(self) -> None:
        """Verifies `open_governor` error mapping for not found, internal, and transport."""
        server_end = mock.MagicMock(spec=fcp.Channel)
        server_end.take.return_value = _TEST_HANDLE
        self.fc_transport_obj.channel_create.return_value = (
            server_end,
            mock.MagicMock(spec=fcp.Channel),
        )
        debug_proxy = _mock_debug_proxy()
        self.bm_obj._proxy = debug_proxy
        self.bm_obj._ready = True

        debug_proxy.open_governor.return_value = (
            spower.GovernorDebugOpenGovernorResult(
                err=fcp.ZxStatus.ZX_ERR_NOT_FOUND
            )
        )
        with self.assertRaisesRegex(bm_errors.GovernorNotFoundError, "missing"):
            await self.bm_obj.get_governor_state("missing")
        with self.assertRaisesRegex(bm_errors.GovernorNotFoundError, "missing"):
            await self.bm_obj.pause("missing")

        debug_proxy.open_governor.return_value = (
            spower.GovernorDebugOpenGovernorResult(
                err=fcp.ZxStatus.ZX_ERR_INTERNAL
            )
        )
        with self.assertRaises(bm_errors.BatteryManagerRequestError) as err_ctx:
            await self.bm_obj.get_governor_state("broken")
        self.assertEqual(err_ctx.exception.error, fcp.ZxStatus.ZX_ERR_INTERNAL)

        debug_proxy.open_governor.return_value = (
            spower.GovernorDebugOpenGovernorResult(
                framework_err=fidl.FrameworkError.UNKNOWN_METHOD
            )
        )
        with self.assertRaises(bm_errors.BatteryManagerError):
            await self.bm_obj.get_governor_state("broken")

        debug_proxy.open_governor.side_effect = fcp.FcTransportStatus(
            fcp.FcTransportStatus.FC_ERR_INVALID_ARGS
        )
        with self.assertRaises(bm_errors.BatteryManagerError):
            await self.bm_obj.resume("broken")
        self.assertIsNone(self.bm_obj._proxy)
        self.assertFalse(self.bm_obj._ready)

    async def test_global_and_governor_overrides(self) -> None:
        """Verifies set/clear overrides on battery-manager and individual governors."""
        debug_proxy = _mock_debug_proxy()
        debug_proxy.set_control.return_value = (
            f_charger.ControllerSetControlResult(response=None)
        )
        debug_proxy.clear_control.return_value = (
            f_charger.ControllerClearControlResult(response=None)
        )
        gov_proxy = _mock_governor_proxy()
        gov_proxy.set_control.return_value = (
            f_charger.ControllerSetControlResult(response=None)
        )
        gov_proxy.clear_control.return_value = (
            f_charger.ControllerClearControlResult(response=None)
        )

        self.bm_obj._proxy = debug_proxy
        self.bm_obj._governors[_GOVERNOR] = gov_proxy
        self.bm_obj._ready = True

        limit = charger_types.ControlOptions(
            charge_current_limit_ua=_CHARGE_CURRENT_LIMIT_UA,
            top_off_duration=_TOP_OFF_DURATION,
        )
        await self.bm_obj.set_override(limit)
        await self.bm_obj.clear_overrides()
        await self.bm_obj.clear_overrides(limit)
        await self.bm_obj.set_governor_override(_GOVERNOR, limit)
        await self.bm_obj.clear_governor_overrides(_GOVERNOR)
        await self.bm_obj.clear_governor_overrides(_GOVERNOR, limit)

        debug_proxy.set_control.assert_awaited_once_with(
            options=limit.to_fidl()
        )
        debug_proxy.clear_control.assert_has_awaits(
            [
                mock.call(options=f_charger.ControlOptions()),
                mock.call(options=limit.to_fidl()),
            ]
        )
        gov_proxy.set_control.assert_awaited_once_with(options=limit.to_fidl())
        gov_proxy.clear_control.assert_has_awaits(
            [
                mock.call(options=f_charger.ControlOptions()),
                mock.call(options=limit.to_fidl()),
            ]
        )

        # Error mapping on debug and governor override RPCs.
        debug_proxy.clear_control.return_value = (
            f_charger.ControllerClearControlResult(
                err=f_charger.Error.NOT_SUPPORTED
            )
        )
        with self.assertRaises(bm_errors.BatteryManagerRequestError) as err_ctx:
            await self.bm_obj.clear_overrides()
        self.assertEqual(err_ctx.exception.error, f_charger.Error.NOT_SUPPORTED)

        gov_proxy.set_control.return_value = (
            f_charger.ControllerSetControlResult(err=_UNKNOWN_ERROR_CODE)
        )
        with self.assertRaises(bm_errors.BatteryManagerRequestError) as err_ctx:
            await self.bm_obj.set_governor_override(_GOVERNOR, limit)
        self.assertEqual(err_ctx.exception.error, _UNKNOWN_ERROR_CODE)

        # Transport error on global proxy resets proxy and readiness.
        for method_name, call in (
            ("set_override", lambda: self.bm_obj.set_override(limit)),
            ("clear_overrides", lambda: self.bm_obj.clear_overrides()),
        ):
            with self.subTest(method=method_name):
                self.bm_obj._proxy = debug_proxy
                self.bm_obj._ready = True
                debug_proxy.set_control.side_effect = fcp.ZxStatus(
                    fcp.ZxStatus.ZX_ERR_IO
                )
                debug_proxy.clear_control.side_effect = fcp.ZxStatus(
                    fcp.ZxStatus.ZX_ERR_IO
                )
                with self.assertRaises(bm_errors.BatteryManagerError):
                    await call()
                self.assertIsNone(self.bm_obj._proxy)
                self.assertFalse(self.bm_obj._ready)


if __name__ == "__main__":
    unittest.main()
