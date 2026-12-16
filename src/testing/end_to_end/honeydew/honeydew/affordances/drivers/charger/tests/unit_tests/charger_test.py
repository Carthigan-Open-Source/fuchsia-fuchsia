# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for the Honeydew charger affordance."""

import datetime
import types
import unittest
from unittest import mock

import fidl
import fidl_fuchsia_hardware_power_charger as f_charger
import fuchsia_controller_py as fcp
from honeydew import affordances_capable, errors
from honeydew.affordances.component import component as component_affordance
from honeydew.affordances.component import errors as component_errors
from honeydew.affordances.drivers.charger import charger
from honeydew.affordances.drivers.charger import errors as charger_errors
from honeydew.affordances.drivers.charger import types as charger_types
from honeydew.transports.fuchsia_controller import errors as fc_errors
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing import custom_types
from mobly import signals

_TEST_DEVICE_NAME = "fuchsia-test-device"
_CHARGER_MONIKER = "bootstrap/boot-drivers:charger"
_CHARGER_DEBUG_MONIKER = "bootstrap/boot-drivers:charger"
_ALT_MONIKER = "bootstrap/boot-drivers:alt-charger"
_DEVFS_MONIKER = "bootstrap/boot-drivers:devfs_driver"
_CHARGER_ENDPOINT = custom_types.FidlEndpoint(
    _CHARGER_MONIKER, f"{charger.CHARGER_SERVICE}/default/charger"
)
_CHARGER_DEBUG_ENDPOINT = custom_types.FidlEndpoint(
    _CHARGER_DEBUG_MONIKER, f"{charger.CHARGER_DEBUG_SERVICE}/default/debug"
)

_MAX_CHARGE_CURRENT_UA = 3_000_000
_MAX_CHARGE_VOLTAGE_UV = 4_450_000
_MAX_INPUT_CURRENT_UA = 3_000_000
_PRECHARGE_CURRENT_UA = 300_000
_CHARGE_TERM_CURRENT_UA = 200_000
_RECHARGE_VOLTAGE_UV = 4_300_000
_MIN_INPUT_VOLTAGE_UV = 4_200_000
_MAX_INPUT_VOLTAGE_UV = 12_000_000
_INPUT_VOLTAGE_UV = 5_000_000
_INPUT_CURRENT_UA = 1_500_000
_INPUT_CURRENT_LIMIT_UA = 2_000_000
_CHARGE_CURRENT_LIMIT_UA = 2_500_000
_FLOAT_VOLTAGE_UV = 4_400_000
_INPUT_VOLTAGE_LIMIT_UV = 4_500_000
_MODEL_NAME = "max77779"
_TOP_OFF_SECONDS = 600
_TOP_OFF_NS = _TOP_OFF_SECONDS * 1_000_000_000
_WATCH_INTERVAL_SECONDS = 30
_WATCH_INTERVAL_NS = _WATCH_INTERVAL_SECONDS * 1_000_000_000
_LEASE_HANDLE = 42
_UNKNOWN_ERROR_CODE = 99


def _fidl_ok(**kwargs: object) -> types.SimpleNamespace:
    return types.SimpleNamespace(
        err=None, response=types.SimpleNamespace(**kwargs)
    )


def _fidl_err(err: f_charger.Error | int) -> types.SimpleNamespace:
    return types.SimpleNamespace(err=err, response=None)


def _mock_charger_proxy() -> mock.MagicMock:
    proxy = mock.MagicMock(spec=f_charger.ChargerClient)
    proxy.get_spec = mock.AsyncMock()
    proxy.get_status = mock.AsyncMock()
    proxy.configure_watch = mock.AsyncMock()
    proxy.watch = mock.AsyncMock()
    return proxy


def _mock_debug_proxy() -> mock.MagicMock:
    proxy = mock.MagicMock(spec=f_charger.DebugClient)
    proxy.set_control = mock.AsyncMock()
    proxy.clear_control = mock.AsyncMock()
    return proxy


class ChargerTypesTests(unittest.TestCase):
    """Unit tests for charger dataclass and FIDL conversions."""

    def test_status_fidl_round_trip(self) -> None:
        """Verifies that `ChargerStatus` preserves all 13 fields across FIDL conversion."""
        status = charger_types.ChargerStatus(
            online=True,
            input_voltage_uv=_INPUT_VOLTAGE_UV,
            input_current_ua=_INPUT_CURRENT_UA,
            operating_mode=charger_types.OperatingMode.CHARGING,
            charge_phase=charger_types.ChargePhase.FAST,
            input_current_limit_ua=_INPUT_CURRENT_LIMIT_UA,
            charge_current_limit_ua=_CHARGE_CURRENT_LIMIT_UA,
            float_voltage_uv=_FLOAT_VOLTAGE_UV,
            source_type=charger_types.SourceType.USB,
            health=charger_types.Health.GOOD,
            charge_term_current_ua=_CHARGE_TERM_CURRENT_UA,
            input_voltage_limit_uv=_INPUT_VOLTAGE_LIMIT_UV,
            top_off_duration=datetime.timedelta(seconds=_TOP_OFF_SECONDS),
        )

        fidl_status = status.to_fidl()
        self.assertEqual(fidl_status.top_off_duration, _TOP_OFF_NS)
        self.assertEqual(
            charger_types.ChargerStatus.from_fidl(fidl_status), status
        )

    def test_watch_options_distinguishes_absent_from_empty_mask(self) -> None:
        """Verifies that empty `ChargerStatus()` masks convert to empty FIDL tables."""
        empty_interest = charger_types.WatchOptions(
            interest=charger_types.ChargerStatus(),
            wake_on=None,
            max_interval=datetime.timedelta(seconds=_WATCH_INTERVAL_SECONDS),
            wake_on_max_interval=False,
        )

        fidl_options = empty_interest.to_fidl()
        self.assertIsNotNone(fidl_options.interest)
        self.assertEqual(fidl_options.interest, f_charger.Status())
        self.assertIsNone(fidl_options.wake_on)
        self.assertEqual(fidl_options.max_interval, _WATCH_INTERVAL_NS)
        self.assertEqual(
            charger_types.WatchOptions.from_fidl(fidl_options), empty_interest
        )

    def test_spec_and_control_options_fidl_round_trip(self) -> None:
        """Verifies that `ChargerSpec` and `ControlOptions` convert cleanly."""
        spec = charger_types.ChargerSpec(
            max_charge_current_ua=_MAX_CHARGE_CURRENT_UA,
            max_charge_voltage_uv=_MAX_CHARGE_VOLTAGE_UV,
            max_input_current_ua=_MAX_INPUT_CURRENT_UA,
            model=_MODEL_NAME,
            supported_modes=(
                charger_types.OperatingMode.CHARGING,
                charger_types.OperatingMode.DISCHARGING,
            ),
            supported_options=charger_types.WatchOptions(
                interest=charger_types.ChargerStatus(online=True),
                max_interval=datetime.timedelta(
                    seconds=_WATCH_INTERVAL_SECONDS
                ),
                wake_on_max_interval=True,
            ),
            precharge_current_ua=_PRECHARGE_CURRENT_UA,
            charge_term_current_ua=_CHARGE_TERM_CURRENT_UA,
            recharge_voltage_uv=_RECHARGE_VOLTAGE_UV,
            min_input_voltage_uv=_MIN_INPUT_VOLTAGE_UV,
            max_input_voltage_uv=_MAX_INPUT_VOLTAGE_UV,
        )
        self.assertEqual(
            charger_types.ChargerSpec.from_fidl(spec.to_fidl()), spec
        )

        control = charger_types.ControlOptions(
            operating_mode=charger_types.OperatingMode.PASSTHROUGH,
            input_current_limit_ua=_INPUT_CURRENT_LIMIT_UA,
            charge_current_limit_ua=_CHARGE_CURRENT_LIMIT_UA,
            float_voltage_uv=_FLOAT_VOLTAGE_UV,
            charge_term_current_ua=_CHARGE_TERM_CURRENT_UA,
            input_voltage_limit_uv=_INPUT_VOLTAGE_LIMIT_UV,
            top_off_duration=datetime.timedelta(seconds=_TOP_OFF_SECONDS),
        )
        self.assertEqual(
            charger_types.ControlOptions.from_fidl(control.to_fidl()), control
        )

    def test_control_options_set_fields(self) -> None:
        """Verifies that `ControlOptions.set_fields` returns only populated fields."""
        self.assertEqual(charger_types.ControlOptions().set_fields(), {})
        options = charger_types.ControlOptions(
            operating_mode=charger_types.OperatingMode.CHARGING,
            charge_current_limit_ua=_CHARGE_CURRENT_LIMIT_UA,
            top_off_duration=datetime.timedelta(seconds=_TOP_OFF_SECONDS),
        )
        self.assertEqual(
            options.set_fields(),
            {
                "operating_mode": charger_types.OperatingMode.CHARGING,
                "charge_current_limit_ua": _CHARGE_CURRENT_LIMIT_UA,
                "top_off_duration": datetime.timedelta(
                    seconds=_TOP_OFF_SECONDS
                ),
            },
        )


class ChargerTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for the `Charger` affordance."""

    async def asyncSetUp(self) -> None:
        await super().asyncSetUp()
        fidl.GlobalHandleWaker()._reset_for_testing()

        self.component_obj = mock.MagicMock(
            spec=component_affordance.Component, autospec=True
        )
        self.component_obj.find_capability_monikers.return_value = (
            _CHARGER_MONIKER,
        )
        self.reboot_affordance_obj = mock.MagicMock(
            spec=affordances_capable.RebootCapableDevice, autospec=True
        )
        self.fuchsia_device_close_obj = mock.MagicMock(
            spec=affordances_capable.FuchsiaDeviceClose, autospec=True
        )
        self.fc_transport_obj = mock.MagicMock(
            spec=fc_transport.FuchsiaController, autospec=True
        )

        self.charger_obj = charger.Charger(
            device_name=_TEST_DEVICE_NAME,
            component=self.component_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            fuchsia_device_close=self.fuchsia_device_close_obj,
        )

    async def test_verify_supported_picks_first_moniker(
        self,
    ) -> None:
        """Verifies that `verify_supported` caches the first real moniker for `make_ready`."""
        self.component_obj.find_capability_monikers.reset_mock()
        self.component_obj.find_capability_monikers.return_value = (
            _DEVFS_MONIKER,
            _ALT_MONIKER,
            _CHARGER_MONIKER,
        )

        affordance_obj = charger.Charger(
            device_name=_TEST_DEVICE_NAME,
            component=self.component_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            fuchsia_device_close=self.fuchsia_device_close_obj,
        )
        await affordance_obj.make_ready()

        self.component_obj.find_capability_monikers.assert_called_once_with(
            charger.CHARGER_SERVICE
        )
        self.fc_transport_obj.connect_device_proxy.assert_called_once_with(
            custom_types.FidlEndpoint(
                _ALT_MONIKER, f"{charger.CHARGER_SERVICE}/default/charger"
            )
        )

    async def test_verify_supported_raises_when_missing_or_component_fails(
        self,
    ) -> None:
        """Verifies that `verify_supported` raises `NotSupportedError` if absent."""
        self.component_obj.find_capability_monikers.return_value = ()
        with self.assertRaises(errors.NotSupportedError):
            charger.Charger(
                device_name=_TEST_DEVICE_NAME,
                component=self.component_obj,
                fuchsia_controller=self.fc_transport_obj,
                reboot_affordance=self.reboot_affordance_obj,
                fuchsia_device_close=self.fuchsia_device_close_obj,
            )

        self.component_obj.find_capability_monikers.return_value = (
            _DEVFS_MONIKER,
        )
        with self.assertRaises(errors.NotSupportedError):
            charger.Charger(
                device_name=_TEST_DEVICE_NAME,
                component=self.component_obj,
                fuchsia_controller=self.fc_transport_obj,
                reboot_affordance=self.reboot_affordance_obj,
                fuchsia_device_close=self.fuchsia_device_close_obj,
            )

        self.component_obj.find_capability_monikers.side_effect = (
            component_errors.ComponentError("component failed")
        )
        with self.assertRaises(errors.NotSupportedError):
            charger.Charger(
                device_name=_TEST_DEVICE_NAME,
                component=self.component_obj,
                fuchsia_controller=self.fc_transport_obj,
                reboot_affordance=self.reboot_affordance_obj,
                fuchsia_device_close=self.fuchsia_device_close_obj,
            )

    async def test_explicit_moniker_skips_capability_lookup(self) -> None:
        """Verifies that an explicit moniker avoids calling `find_capability_monikers`."""
        self.component_obj.find_capability_monikers.reset_mock()

        affordance_obj = charger.Charger(
            device_name=_TEST_DEVICE_NAME,
            component=self.component_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            fuchsia_device_close=self.fuchsia_device_close_obj,
            moniker=_ALT_MONIKER,
        )
        await affordance_obj.make_ready()

        self.component_obj.find_capability_monikers.assert_not_called()
        self.fc_transport_obj.connect_device_proxy.assert_called_once_with(
            custom_types.FidlEndpoint(
                _ALT_MONIKER, f"{charger.CHARGER_SERVICE}/default/charger"
            )
        )

    async def test_make_ready_errors_and_mobly_signal_propagation(self) -> None:
        """Verifies that `make_ready` wraps `HoneydewError` but propagates `TestSignal`."""
        self.fc_transport_obj.connect_device_proxy.side_effect = (
            fc_errors.FuchsiaControllerError("fc error")
        )
        with self.assertRaises(charger_errors.ChargerDeviceNotFoundError):
            await self.charger_obj.make_ready()

        self.fc_transport_obj.connect_device_proxy.side_effect = (
            signals.TestAbortAll("abort")
        )
        with self.assertRaises(signals.TestAbortAll):
            await self.charger_obj.make_ready()

    async def test_close_resets_proxies(self) -> None:
        """Verifies that `_close` clears both `Charger` and `Debug` proxies."""
        self.charger_obj._proxy = _mock_charger_proxy()
        self.charger_obj._debug_proxy = _mock_debug_proxy()

        await self.charger_obj._close()

        self.assertIsNone(self.charger_obj._proxy)
        self.assertIsNone(self.charger_obj._debug_proxy)

    async def test_get_spec_success_and_errors(self) -> None:
        """Verifies that `get_spec` converts specs and surfaces FIDL/transport errors."""
        mock_proxy = _mock_charger_proxy()
        mock_proxy.get_spec.return_value = _fidl_ok(
            spec=f_charger.Spec(
                max_charge_current_ua=_MAX_CHARGE_CURRENT_UA,
                model=_MODEL_NAME,
                supported_modes=[f_charger.OperatingMode.CHARGING],
            )
        )
        self.charger_obj._proxy = mock_proxy
        self.charger_obj._ready = True

        spec = await self.charger_obj.get_spec()
        self.assertEqual(spec.max_charge_current_ua, _MAX_CHARGE_CURRENT_UA)
        self.assertEqual(spec.model, _MODEL_NAME)
        self.assertEqual(
            spec.supported_modes, (charger_types.OperatingMode.CHARGING,)
        )

        mock_proxy.get_spec.return_value = _fidl_err(
            f_charger.Error.NOT_SUPPORTED
        )
        with self.assertRaises(charger_errors.ChargerRequestError) as error_ctx:
            await self.charger_obj.get_spec()
        self.assertEqual(
            error_ctx.exception.error, f_charger.Error.NOT_SUPPORTED
        )

        mock_proxy.get_spec.side_effect = fcp.ZxStatus(
            fcp.ZxStatus.ZX_ERR_PEER_CLOSED
        )
        with self.assertRaises(charger_errors.HoneydewChargerError):
            await self.charger_obj.get_spec()

    async def test_get_status_success_and_errors(self) -> None:
        """Verifies that `get_status` returns telemetry and raises on FIDL/transport failures."""
        mock_proxy = _mock_charger_proxy()
        mock_proxy.get_status.return_value = _fidl_ok(
            status=f_charger.Status(
                online=True,
                operating_mode=f_charger.OperatingMode.CHARGING,
                charge_phase=f_charger.ChargePhase.TAPER,
                float_voltage_uv=_FLOAT_VOLTAGE_UV,
            )
        )
        self.charger_obj._proxy = mock_proxy
        self.charger_obj._ready = True

        status = await self.charger_obj.get_status()
        self.assertTrue(status.online)
        self.assertEqual(
            status.operating_mode, charger_types.OperatingMode.CHARGING
        )
        self.assertEqual(status.charge_phase, charger_types.ChargePhase.TAPER)
        self.assertEqual(status.float_voltage_uv, _FLOAT_VOLTAGE_UV)

        mock_proxy.get_status.return_value = _fidl_err(_UNKNOWN_ERROR_CODE)
        with self.assertRaises(charger_errors.ChargerRequestError) as error_ctx:
            await self.charger_obj.get_status()
        self.assertEqual(error_ctx.exception.error, _UNKNOWN_ERROR_CODE)

        mock_proxy.get_status.side_effect = fcp.FcTransportStatus(
            fcp.FcTransportStatus.FC_ERR_TRANSPORT
        )
        with self.assertRaises(charger_errors.HoneydewChargerError):
            await self.charger_obj.get_status()

    async def test_configure_watch_and_watch(self) -> None:
        """Verifies that `configure_watch` and `watch` forward masks, lease, and intervals."""
        mock_proxy = _mock_charger_proxy()
        mock_proxy.configure_watch.return_value = _fidl_ok(
            effective_options=f_charger.WatchOptions(
                interest=f_charger.Status(online=True),
                max_interval=_WATCH_INTERVAL_NS,
            )
        )
        mock_proxy.watch.return_value = _fidl_ok(
            status=f_charger.Status(online=False)
        )
        self.charger_obj._proxy = mock_proxy
        self.charger_obj._ready = True

        effective = await self.charger_obj.configure_watch(
            interest=charger_types.ChargerStatus(online=True),
            wake_on=charger_types.ChargerStatus(),
            max_interval=datetime.timedelta(seconds=_WATCH_INTERVAL_SECONDS),
            wake_on_max_interval=False,
        )
        self.assertEqual(
            effective.interest, charger_types.ChargerStatus(online=True)
        )
        mock_proxy.configure_watch.assert_awaited_once_with(
            options=f_charger.WatchOptions(
                interest=f_charger.Status(online=True),
                wake_on=f_charger.Status(),
                max_interval=_WATCH_INTERVAL_NS,
                wake_on_max_interval=False,
            )
        )

        mock_proxy.configure_watch.reset_mock()
        watched_without_masks = await self.charger_obj.watch(
            lease=_LEASE_HANDLE
        )
        self.assertFalse(watched_without_masks.online)
        mock_proxy.configure_watch.assert_not_awaited()
        mock_proxy.watch.assert_awaited_once_with(lease=_LEASE_HANDLE)

        mock_proxy.watch.reset_mock()
        await self.charger_obj.watch(
            interest=charger_types.ChargerStatus(online=True)
        )
        mock_proxy.configure_watch.assert_awaited_once()
        mock_proxy.watch.assert_awaited_once_with(lease=None)

        mock_proxy.watch.return_value = _fidl_err(f_charger.Error.NOT_SUPPORTED)
        with self.assertRaises(charger_errors.ChargerRequestError):
            await self.charger_obj.watch()

        mock_proxy.watch.side_effect = fcp.ZxStatus(
            fcp.ZxStatus.ZX_ERR_TIMED_OUT
        )
        with self.assertRaises(charger_errors.HoneydewChargerError):
            await self.charger_obj.watch()

        mock_proxy.configure_watch.return_value = _fidl_err(
            f_charger.Error.INVALID_ARGS
        )
        with self.assertRaises(charger_errors.ChargerRequestError):
            await self.charger_obj.configure_watch()

        mock_proxy.configure_watch.side_effect = fcp.FcTransportStatus(
            fcp.FcTransportStatus.FC_ERR_TRANSPORT
        )
        with self.assertRaises(charger_errors.HoneydewChargerError):
            await self.charger_obj.configure_watch()

    async def test_is_debug_supported(self) -> None:
        """Verifies that `is_debug_supported` reflects `DebugService` availability."""
        self.component_obj.find_capability_monikers.return_value = (
            _DEVFS_MONIKER,
            _CHARGER_DEBUG_MONIKER,
        )
        self.assertTrue(self.charger_obj.is_debug_supported())
        self.component_obj.find_capability_monikers.assert_called_with(
            charger.CHARGER_DEBUG_SERVICE
        )

        self.component_obj.find_capability_monikers.return_value = (
            _DEVFS_MONIKER,
        )
        self.assertFalse(self.charger_obj.is_debug_supported())

        self.component_obj.find_capability_monikers.return_value = ()
        self.assertFalse(self.charger_obj.is_debug_supported())

        self.component_obj.find_capability_monikers.side_effect = (
            component_errors.ComponentError("component failed")
        )
        self.assertFalse(self.charger_obj.is_debug_supported())

    async def test_set_override_and_clear_overrides(self) -> None:
        """Verifies lazy `Debug` connection caching, overrides, clearing, and error mapping."""
        self.component_obj.find_capability_monikers.reset_mock()
        self.component_obj.find_capability_monikers.return_value = (
            _CHARGER_DEBUG_MONIKER,
        )
        mock_channel = mock.MagicMock()
        self.fc_transport_obj.connect_device_proxy.return_value = mock_channel

        mock_debug_proxy = _mock_debug_proxy()
        mock_debug_proxy.set_control.return_value = _fidl_ok()
        mock_debug_proxy.clear_control.return_value = _fidl_ok()

        with mock.patch.object(
            f_charger,
            "DebugClient",
            return_value=mock_debug_proxy,
            autospec=True,
        ):
            options = charger_types.ControlOptions(
                operating_mode=charger_types.OperatingMode.DISCHARGING,
                charge_current_limit_ua=_CHARGE_CURRENT_LIMIT_UA,
            )
            await self.charger_obj.set_override(options)
            await self.charger_obj.clear_overrides()
            await self.charger_obj.clear_overrides(
                charger_types.ControlOptions(
                    operating_mode=charger_types.OperatingMode.DISCHARGING
                )
            )

        self.assertTrue(self.charger_obj._ready)
        self.assertEqual(
            self.fc_transport_obj.connect_device_proxy.call_args_list,
            [
                mock.call(_CHARGER_ENDPOINT),
                mock.call(_CHARGER_DEBUG_ENDPOINT),
            ],
        )
        mock_debug_proxy.set_control.assert_awaited_once_with(
            options=options.to_fidl()
        )
        mock_debug_proxy.clear_control.assert_has_awaits(
            [
                mock.call(options=f_charger.ControlOptions()),
                mock.call(
                    options=f_charger.ControlOptions(
                        operating_mode=f_charger.OperatingMode.DISCHARGING
                    )
                ),
            ]
        )

        # `make_ready()` resets the cached debug proxy after a reboot.
        await self.charger_obj.make_ready()
        self.assertIsNone(self.charger_obj._debug_proxy)
        self.component_obj.find_capability_monikers.assert_called_once_with(
            charger.CHARGER_DEBUG_SERVICE
        )
        self.assertEqual(
            self.fc_transport_obj.connect_device_proxy.call_count, 3
        )
        self.fc_transport_obj.connect_device_proxy.assert_any_call(
            _CHARGER_ENDPOINT
        )

    async def test_debug_override_errors(self) -> None:
        """Verifies `Debug` error handling for missing capability, FIDL errors, and transport."""
        self.component_obj.find_capability_monikers.return_value = ()
        with self.assertRaises(errors.NotSupportedError):
            await self.charger_obj.clear_overrides()

        self.component_obj.find_capability_monikers.side_effect = (
            component_errors.ComponentError("component failed")
        )
        with self.assertRaises(charger_errors.ChargerDeviceNotFoundError):
            await self.charger_obj.set_override(charger_types.ControlOptions())

        self.component_obj.find_capability_monikers.side_effect = None
        self.component_obj.find_capability_monikers.return_value = (
            _CHARGER_DEBUG_MONIKER,
        )
        mock_debug_proxy = _mock_debug_proxy()
        self.charger_obj._debug_proxy = mock_debug_proxy

        mock_debug_proxy.set_control.return_value = _fidl_err(
            f_charger.Error.INVALID_ARGS
        )
        with self.assertRaises(charger_errors.ChargerRequestError) as error_ctx:
            await self.charger_obj.set_override(charger_types.ControlOptions())
        self.assertEqual(
            error_ctx.exception.error, f_charger.Error.INVALID_ARGS
        )

        mock_debug_proxy.clear_control.side_effect = fcp.ZxStatus(
            fcp.ZxStatus.ZX_ERR_IO
        )
        with self.assertRaises(charger_errors.HoneydewChargerError):
            await self.charger_obj.clear_overrides()
