# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for usb_lib.fastboot_utils."""

import asyncio
import typing
import unittest
from unittest import mock

from honeydew import errors
from honeydew.auxiliary_devices.usb_power_hub import usb_power_hub
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.fastboot import fastboot as fastboot_transport
from honeydew.transports.fastboot import types as fastboot_types
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_transport
from usb_lib import fastboot_utils


def _make_mock_dut() -> mock.MagicMock:
    dut = typing.cast(
        mock.MagicMock,
        mock.create_autospec(
            fuchsia_device.FuchsiaDevice, instance=True, spec_set=True
        ),
    )
    dut.fastboot = mock.create_autospec(
        fastboot_transport.Fastboot, instance=True, spec_set=True
    )
    dut.ffx = mock.create_autospec(
        ffx_transport.FFX, instance=True, spec_set=True
    )
    return dut


def _make_mock_power_hub() -> mock.MagicMock:
    return typing.cast(
        mock.MagicMock,
        mock.create_autospec(
            usb_power_hub.UsbPowerHub, instance=True, spec_set=True
        ),
    )


def _configure_mock_asyncio(mock_asyncio: mock.MagicMock) -> mock.AsyncMock:
    mock_sleep: mock.AsyncMock = mock.create_autospec(
        asyncio.sleep, spec_set=True
    )
    mock_asyncio.sleep = mock_sleep
    mock_asyncio.TimeoutError = asyncio.TimeoutError
    return mock_sleep


class RecoverToFuchsiaModeTest(unittest.IsolatedAsyncioTestCase):
    """Tests fastboot_utils.recover_to_fuchsia_mode state detection and rescue."""

    async def test_already_online_skips_vbus_and_returns_immediately(
        self,
    ) -> None:
        dut = _make_mock_dut()
        power_hub = _make_mock_power_hub()
        dut.fastboot.is_in_fastboot_mode.return_value = False
        dut.ffx.check_connection.return_value = None

        await fastboot_utils.recover_to_fuchsia_mode(
            dut, usb_power_hub=power_hub, timeout_sec=60
        )

        dut.ffx.check_connection.assert_called_once_with(timeout=2.0)
        power_hub.power_on.assert_not_called()
        power_hub.power_off.assert_not_called()
        dut.ffx.notify_intentional_disconnect.assert_not_called()
        dut.fastboot.wait_for_fastboot_mode.assert_not_called()
        dut.fastboot.boot_to_fuchsia_mode.assert_not_awaited()
        dut.wait_for_online.assert_not_awaited()
        dut.on_device_boot.assert_not_awaited()

    @mock.patch.object(fastboot_utils, "asyncio", wraps=asyncio, spec_set=True)
    async def test_already_online_without_power_hub_returns_immediately(
        self, mock_asyncio: mock.MagicMock
    ) -> None:
        mock_sleep = _configure_mock_asyncio(mock_asyncio)
        dut = _make_mock_dut()
        dut.fastboot.is_in_fastboot_mode.return_value = False
        dut.ffx.check_connection.return_value = None

        await fastboot_utils.recover_to_fuchsia_mode(
            dut, usb_power_hub=None, timeout_sec=60
        )

        dut.ffx.check_connection.assert_called_once_with(timeout=2.0)
        mock_sleep.assert_not_awaited()
        dut.wait_for_online.assert_not_awaited()
        dut.on_device_boot.assert_not_awaited()

    @mock.patch.object(fastboot_utils, "asyncio", wraps=asyncio, spec_set=True)
    async def test_unreachable_without_power_hub_sleeps_and_waits_for_online(
        self, mock_asyncio: mock.MagicMock
    ) -> None:
        mock_sleep = _configure_mock_asyncio(mock_asyncio)
        dut = _make_mock_dut()
        dut.fastboot.is_in_fastboot_mode.return_value = False
        dut.ffx.check_connection.side_effect = ffx_errors.FfxConnectionError(
            "offline"
        )

        await fastboot_utils.recover_to_fuchsia_mode(
            dut, usb_power_hub=None, timeout_sec=60
        )

        mock_sleep.assert_awaited_once_with(2)
        dut.ffx.notify_intentional_disconnect.assert_not_called()
        dut.wait_for_online.assert_awaited_once_with()
        dut.on_device_boot.assert_awaited_once_with()

    async def test_fastboot_appears_during_initial_wait_skips_vbus_cycle(
        self,
    ) -> None:
        dut = _make_mock_dut()
        power_hub = _make_mock_power_hub()
        dut.fastboot.is_in_fastboot_mode.side_effect = (False, True)
        dut.ffx.check_connection.side_effect = ffx_errors.FfxConnectionError(
            "offline"
        )
        dut.fastboot.wait_for_fastboot_mode.return_value = None

        await fastboot_utils.recover_to_fuchsia_mode(
            dut, usb_power_hub=power_hub, timeout_sec=60
        )

        power_hub.power_on.assert_called_once_with()
        power_hub.power_off.assert_not_called()
        dut.ffx.notify_intentional_disconnect.assert_not_called()
        dut.fastboot.wait_for_fastboot_mode.assert_called_once_with(timeout=2.0)
        dut.fastboot.boot_to_fuchsia_mode.assert_awaited_once_with(
            method=fastboot_types.BootToFuchsiaMethod.CONTINUE
        )

    @mock.patch.object(fastboot_utils, "asyncio", wraps=asyncio, spec_set=True)
    async def test_unreachable_dut_cycles_vbus_and_boots_from_fastboot(
        self, mock_asyncio: mock.MagicMock
    ) -> None:
        _configure_mock_asyncio(mock_asyncio)
        dut = _make_mock_dut()
        power_hub = _make_mock_power_hub()
        call_order: list[str] = []
        dut.ffx.notify_intentional_disconnect.side_effect = (
            lambda: call_order.append("notify")
        )
        power_hub.power_off.side_effect = lambda: call_order.append("power_off")
        power_hub.power_on.side_effect = lambda: call_order.append("power_on")
        dut.fastboot.is_in_fastboot_mode.side_effect = (False, True)
        dut.ffx.check_connection.side_effect = ffx_errors.FfxConnectionError(
            "offline"
        )
        dut.fastboot.wait_for_fastboot_mode.side_effect = (
            errors.HoneydewTimeoutError("not in fastboot"),
            None,
        )

        await fastboot_utils.recover_to_fuchsia_mode(
            dut, usb_power_hub=power_hub, timeout_sec=60
        )

        self.assertSequenceEqual(
            call_order, ("power_on", "notify", "power_off", "power_on")
        )
        dut.fastboot.boot_to_fuchsia_mode.assert_awaited_once_with(
            method=fastboot_types.BootToFuchsiaMethod.CONTINUE
        )

    async def test_in_fastboot_skips_ffx_online_check(self) -> None:
        dut = _make_mock_dut()
        power_hub = _make_mock_power_hub()
        dut.fastboot.is_in_fastboot_mode.return_value = True

        await fastboot_utils.recover_to_fuchsia_mode(
            dut, usb_power_hub=power_hub, timeout_sec=60
        )

        dut.fastboot.is_in_fastboot_mode.assert_called_once_with()
        dut.ffx.check_connection.assert_not_called()
        power_hub.power_on.assert_called_once_with()
        power_hub.power_off.assert_not_called()
        dut.fastboot.boot_to_fuchsia_mode.assert_awaited_once_with(
            method=fastboot_types.BootToFuchsiaMethod.CONTINUE
        )

    @mock.patch.object(fastboot_utils, "asyncio", wraps=asyncio, spec_set=True)
    async def test_unreachable_without_fastboot_after_vbus_waits_for_online(
        self, mock_asyncio: mock.MagicMock
    ) -> None:
        _configure_mock_asyncio(mock_asyncio)
        dut = _make_mock_dut()
        power_hub = _make_mock_power_hub()
        dut.fastboot.is_in_fastboot_mode.return_value = False
        dut.ffx.check_connection.side_effect = ffx_errors.FfxConnectionError(
            "offline"
        )
        dut.fastboot.wait_for_fastboot_mode.side_effect = (
            errors.HoneydewTimeoutError("not in fastboot")
        )

        await fastboot_utils.recover_to_fuchsia_mode(
            dut, usb_power_hub=power_hub, timeout_sec=60
        )

        dut.ffx.notify_intentional_disconnect.assert_called_once_with()
        power_hub.power_off.assert_called_once_with()
        self.assertEqual(power_hub.power_on.call_count, 2)
        dut.wait_for_online.assert_awaited_once_with()
        dut.on_device_boot.assert_awaited_once_with()

    @mock.patch.object(fastboot_utils, "asyncio", wraps=asyncio, spec_set=True)
    async def test_fallback_reboot_notifies_before_vbus_cycle(
        self, mock_asyncio: mock.MagicMock
    ) -> None:
        _configure_mock_asyncio(mock_asyncio)
        dut = _make_mock_dut()
        power_hub = _make_mock_power_hub()
        call_order: list[str] = []
        dut.ffx.notify_intentional_disconnect.side_effect = (
            lambda: call_order.append("notify")
        )
        power_hub.power_off.side_effect = lambda: call_order.append("power_off")
        power_hub.power_on.side_effect = lambda: call_order.append("power_on")
        dut.fastboot.is_in_fastboot_mode.return_value = True
        dut.fastboot.boot_to_fuchsia_mode.side_effect = (
            errors.HoneydewTimeoutError("continue timed out"),
            None,
        )

        await fastboot_utils.recover_to_fuchsia_mode(
            dut, usb_power_hub=power_hub, timeout_sec=60
        )

        self.assertSequenceEqual(
            call_order, ("power_on", "notify", "power_off", "power_on")
        )
        self.assertSequenceEqual(
            dut.fastboot.boot_to_fuchsia_mode.await_args_list,
            (
                mock.call(method=fastboot_types.BootToFuchsiaMethod.CONTINUE),
                mock.call(method=fastboot_types.BootToFuchsiaMethod.REBOOT),
            ),
        )

    @mock.patch.object(fastboot_utils, "asyncio", wraps=asyncio, spec_set=True)
    async def test_vbus_cycle_restores_power_on_cancellation(
        self, mock_asyncio: mock.MagicMock
    ) -> None:
        mock_sleep = _configure_mock_asyncio(mock_asyncio)
        mock_sleep.side_effect = asyncio.CancelledError()
        dut = _make_mock_dut()
        power_hub = _make_mock_power_hub()
        dut.fastboot.is_in_fastboot_mode.return_value = False
        dut.ffx.check_connection.side_effect = ffx_errors.FfxConnectionError(
            "offline"
        )
        dut.fastboot.wait_for_fastboot_mode.side_effect = (
            errors.HoneydewTimeoutError("not in fastboot")
        )

        with self.assertRaises(asyncio.CancelledError):
            await fastboot_utils.recover_to_fuchsia_mode(
                dut, usb_power_hub=power_hub, timeout_sec=60
            )

        power_hub.power_off.assert_called_once_with()
        self.assertEqual(power_hub.power_on.call_count, 2)


if __name__ == "__main__":
    unittest.main()
