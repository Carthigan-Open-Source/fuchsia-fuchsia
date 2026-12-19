# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for fuchsia_base_test."""

import pathlib
import tempfile
import threading
import typing
import unittest
from unittest import mock

import fuchsia_base_test
from fuchsia_controller_py import ZxStatus
from honeydew import errors
from honeydew.affordances.android_diagnostics import android_diagnostics
from honeydew.auxiliary_devices.power_switch import (
    errors as power_switch_errors,
)
from honeydew.auxiliary_devices.power_switch import (
    power_switch,
)
from honeydew.auxiliary_devices.usb_power_hub import (
    errors as usb_power_hub_errors,
)
from honeydew.auxiliary_devices.usb_power_hub import (
    usb_power_hub,
)
from honeydew.device_classes import android_device
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.adb import adb as adb_transport
from honeydew.transports.adb import errors as adb_errors
from honeydew.typing import custom_types
from mobly import config_parser, records, signals

# pylint: disable=protected-access


class FuchsiaBaseTestTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for fuchsia_base_test.FuchsiaBaseTest."""

    def setUp(self) -> None:
        config = config_parser.TestRunConfig()
        config.testbed_name = "FakeTestbed"
        config.log_path = "/tmp"
        self.test_obj = fuchsia_base_test.FuchsiaBaseTest(config)
        self.devices = [
            mock.create_autospec(fuchsia_device.FuchsiaDevice, instance=True)
            for _ in range(2)
        ]
        self.test_obj.fuchsia_devices = self.devices

    async def test_log_message_to_devices_ignores_device_errors(self) -> None:
        """Test _log_message_to_devices() still logs to the other devices when
        logging to one of them fails."""
        self.devices[0].log_message_to_device.side_effect = ZxStatus(
            ZxStatus.ZX_ERR_PEER_CLOSED
        )

        await self.test_obj._log_message_to_devices(
            message="message", level=custom_types.LEVEL.INFO
        )

        for device in self.devices:
            device.log_message_to_device.assert_called_once_with(
                "message", custom_types.LEVEL.INFO
            )

    async def test_log_message_to_devices_propagates_unexpected_exceptions(
        self,
    ) -> None:
        """Test _log_message_to_devices() propagates unexpected exceptions
        (e.g. Mobly signals) raised while logging to a device."""
        self.devices[
            0
        ].log_message_to_device.side_effect = signals.TestAbortAll("abort")

        with self.assertRaises(signals.TestAbortAll):
            await self.test_obj._log_message_to_devices(
                message="message", level=custom_types.LEVEL.INFO
            )

        self.devices[0].log_message_to_device.assert_called_once()
        self.devices[1].log_message_to_device.assert_not_called()

    async def test_collect_snapshot_ignores_device_errors(self) -> None:
        """Test _collect_snapshot() still collects snapshots from the other
        devices when collecting from one of them fails."""
        self.devices[0].snapshot.side_effect = OSError("No space left")

        await self.test_obj._collect_snapshot(directory="/tmp/snapshots")

        for device in self.devices:
            device.snapshot.assert_called_once_with(directory="/tmp/snapshots")

    async def test_collect_snapshot_propagates_unexpected_exceptions(
        self,
    ) -> None:
        """Test _collect_snapshot() propagates unexpected exceptions (e.g.
        Mobly signals) raised while collecting a snapshot."""
        self.devices[0].snapshot.side_effect = signals.TestAbortAll("abort")

        with self.assertRaises(signals.TestAbortAll):
            await self.test_obj._collect_snapshot(directory="/tmp/snapshots")

        self.devices[0].snapshot.assert_called_once()
        self.devices[1].snapshot.assert_not_called()

    def _mock_android_device(self) -> mock.Mock:
        """Returns a mock Android device with autospecced ADB and
        diagnostics."""
        device = mock.create_autospec(
            android_device.AndroidDevice, instance=True
        )
        device.adb = mock.create_autospec(adb_transport.Adb, instance=True)
        device.diagnostics = mock.create_autospec(
            android_diagnostics.AndroidDiagnostics, instance=True
        )
        return typing.cast(mock.Mock, device)

    def _mock_android_devices(self) -> list[mock.Mock]:
        """Replaces the devices with two Android devices, and returns them."""
        android_devices = [self._mock_android_device() for _ in range(2)]
        self.devices = android_devices
        self.test_obj.fuchsia_devices = list(android_devices)
        return android_devices

    async def test_collect_adb_bugreports_skips_non_android_devices(
        self,
    ) -> None:
        """Test _collect_adb_bugreports() only collects bugreports from
        Android devices."""
        android_dev = self._mock_android_device()
        self.test_obj.fuchsia_devices = [self.devices[0], android_dev]

        await self.test_obj._collect_adb_bugreports(directory="/tmp/bugreports")

        android_dev.diagnostics.save_bugreport.assert_called_once_with(
            directory="/tmp/bugreports"
        )

    async def test_collect_adb_bugreports_ignores_device_errors(
        self,
    ) -> None:
        """Test _collect_adb_bugreports() still collects bugreports from the
        other devices when collecting from one of them fails."""
        devices = self._mock_android_devices()
        save_bugreport = devices[0].diagnostics.save_bugreport
        save_bugreport.side_effect = errors.HoneydewError("adb failed")

        await self.test_obj._collect_adb_bugreports(directory="/tmp/bugreports")

        for device in devices:
            device.diagnostics.save_bugreport.assert_called_once_with(
                directory="/tmp/bugreports"
            )

    async def test_collect_adb_bugreports_skips_unresponsive_adb(
        self,
    ) -> None:
        """Test _collect_adb_bugreports() skips a device whose ADB connection
        does not respond, since `adb bugreport` has no timeout."""
        down, up = self._mock_android_devices()
        down.adb.check_connection.side_effect = adb_errors.AdbConnectionError(
            "device offline"
        )

        await self.test_obj._collect_adb_bugreports(directory="/tmp/bugreports")

        for device in (down, up):
            device.adb.check_connection.assert_called_once_with(
                timeout=fuchsia_base_test._ADB_BUGREPORT_CHECK_TIMEOUT_SECS,
                attempts=1,
            )
        down.diagnostics.save_bugreport.assert_not_called()
        up.diagnostics.save_bugreport.assert_called_once_with(
            directory="/tmp/bugreports"
        )

    async def test_collect_adb_bugreports_collects_concurrently(
        self,
    ) -> None:
        """Test _collect_adb_bugreports() collects the bugreports of all the
        devices at the same time, off the event loop thread."""
        devices = self._mock_android_devices()
        # Each bugreport only finishes once both are running.
        both_running = threading.Barrier(len(devices), timeout=10)
        event_loop_thread = threading.get_ident()
        threads: list[int] = []

        def _save_bugreport(**_: object) -> None:
            threads.append(threading.get_ident())
            both_running.wait()

        for device in devices:
            device.diagnostics.save_bugreport.side_effect = _save_bugreport

        await self.test_obj._collect_adb_bugreports(directory="/tmp/bugreports")

        self.assertEqual(len(threads), len(devices))
        self.assertNotIn(event_loop_thread, threads)

    async def test_collect_adb_bugreports_propagates_unexpected_exceptions(
        self,
    ) -> None:
        """Test _collect_adb_bugreports() propagates unexpected exceptions
        (e.g. Mobly signals) raised while collecting a bugreport."""
        devices = self._mock_android_devices()
        save_bugreport = devices[0].diagnostics.save_bugreport
        save_bugreport.side_effect = signals.TestAbortAll("abort")

        with self.assertRaises(signals.TestAbortAll):
            await self.test_obj._collect_adb_bugreports(
                directory="/tmp/bugreports"
            )

        devices[0].diagnostics.save_bugreport.assert_called_once()

    def test_process_metric_user_params_adb_bugreport_on(self) -> None:
        """Test the adb_bugreport_on user param is parsed into
        AdbBugreportOn."""
        self.assertEqual(
            self.test_obj.adb_bugreport_on,
            fuchsia_base_test.AdbBugreportOn.NEVER,
        )
        for user_params, expected in [
            (dict[str, str](), fuchsia_base_test.AdbBugreportOn.NEVER),
            (
                {"adb_bugreport_on": "teardown_test"},
                fuchsia_base_test.AdbBugreportOn.TEARDOWN_TEST,
            ),
            (
                {"adb_bugreport_on": "teardown_test_on_fail"},
                fuchsia_base_test.AdbBugreportOn.TEARDOWN_TEST_ON_FAIL,
            ),
            (
                {"adb_bugreport_on": "teardown_class"},
                fuchsia_base_test.AdbBugreportOn.TEARDOWN_CLASS,
            ),
            (
                {"adb_bugreport_on": "teardown_class_on_fail"},
                fuchsia_base_test.AdbBugreportOn.TEARDOWN_CLASS_ON_FAIL,
            ),
            (
                {"adb_bugreport_on": "never"},
                fuchsia_base_test.AdbBugreportOn.NEVER,
            ),
            (
                {"adb_bugreport_on": "TEARDOWN_TEST"},
                fuchsia_base_test.AdbBugreportOn.TEARDOWN_TEST,
            ),
        ]:
            with self.subTest(user_params=user_params):
                self.test_obj.adb_bugreport_on = (
                    fuchsia_base_test.AdbBugreportOn.NEVER
                )
                self.test_obj.user_params = user_params
                self.test_obj._process_metric_user_params()
                self.assertEqual(self.test_obj.adb_bugreport_on, expected)

    def test_process_metric_user_params_invalid_adb_bugreport_on(self) -> None:
        """Test an invalid adb_bugreport_on user param aborts the test
        class."""
        self.test_obj.user_params = {"adb_bugreport_on": "sometimes"}
        with self.assertRaises(signals.TestAbortClass):
            self.test_obj._process_metric_user_params()

    async def _run_teardown_test(self) -> None:
        """Runs teardown_test() with the device interactions mocked out."""
        self.test_obj.current_test_info = mock.MagicMock()
        self.test_obj.test_case_path = "/tmp/test_case"
        with (
            mock.patch.object(
                self.test_obj, "_health_check_and_recover", autospec=True
            ),
            mock.patch.object(
                self.test_obj, "_log_message_to_devices", autospec=True
            ),
            # Keeps teardown_test() from removing the test case directory.
            mock.patch("os.listdir", return_value=["artifact"]),
        ):
            await self.test_obj.teardown_test()

    async def _run_lifecycle_hook(self, hook: str) -> None:
        """Runs the given FuchsiaBaseTest lifecycle hook."""
        if hook == "teardown_test":
            await self._run_teardown_test()
        elif hook == "on_fail":
            self.test_obj.test_case_path = "/tmp/test_case"
            await self.test_obj.on_fail(records.TestResultRecord("test_foo"))
        elif hook == "teardown_class":
            await self.test_obj.teardown_class()
        else:
            raise ValueError(f"Unknown hook: {hook}")

    async def test_lifecycle_hooks_collect_adb_bugreports(self) -> None:
        """Test each lifecycle hook collects bugreports only for its own
        adb_bugreport_on values.

        On a failed test both teardown_test() and on_fail() run, so this also
        checks that a failed test does not get a bugreport from both.
        """
        modes = fuchsia_base_test.AdbBugreportOn
        # (hook, any_test_failed) -> adb_bugreport_on values that collect.
        collecting_modes: dict[
            tuple[str, bool], set[fuchsia_base_test.AdbBugreportOn]
        ] = {
            ("teardown_test", False): {modes.TEARDOWN_TEST},
            ("on_fail", True): {modes.TEARDOWN_TEST_ON_FAIL},
            ("teardown_class", False): {modes.TEARDOWN_CLASS},
            ("teardown_class", True): {
                modes.TEARDOWN_CLASS,
                modes.TEARDOWN_CLASS_ON_FAIL,
            },
        }
        self.test_obj.snapshot_on = fuchsia_base_test.SnapshotOn.NEVER
        devices = self._mock_android_devices()
        self._mock_power_switch_and_usb_power_hub()

        for (hook, any_test_failed), collecting in collecting_modes.items():
            expected_directory = (
                self.test_obj._teardown_class_artifacts
                if hook == "teardown_class"
                else "/tmp/test_case"
            )
            for adb_bugreport_on in modes:
                with self.subTest(
                    hook=hook,
                    any_test_failed=any_test_failed,
                    adb_bugreport_on=adb_bugreport_on,
                ):
                    for device in devices:
                        device.diagnostics.save_bugreport.reset_mock()
                    self.test_obj.adb_bugreport_on = adb_bugreport_on
                    self.test_obj._any_test_failed = any_test_failed

                    await self._run_lifecycle_hook(hook)

                    for device in devices:
                        save_bugreport = device.diagnostics.save_bugreport
                        if adb_bugreport_on in collecting:
                            save_bugreport.assert_called_once_with(
                                directory=expected_directory
                            )
                        else:
                            save_bugreport.assert_not_called()

    def test_class_artifact_path(self) -> None:
        """Test class_artifact_path() returns the teardown_class artifacts
        directory, or a file in it, and creates the directory."""
        with tempfile.TemporaryDirectory() as log_path:
            config = config_parser.TestRunConfig()
            config.testbed_name = "FakeTestbed"
            config.log_path = log_path
            test_obj = fuchsia_base_test.FuchsiaBaseTest(config)
            class_dir = pathlib.Path(test_obj.log_path) / "teardown_class"

            self.assertFalse(class_dir.exists())
            self.assertEqual(test_obj.class_artifact_path(), class_dir)
            self.assertTrue(class_dir.is_dir())
            self.assertEqual(
                test_obj.class_artifact_path("summary.json"),
                class_dir / "summary.json",
            )

    def test_suite_description(self) -> None:
        """Test suite_description() describes the test class."""
        desc = fuchsia_base_test.FuchsiaBaseTest.suite_description(
            "fuchsia.example"
        )

        self.assertEqual(desc["test_suite"], "fuchsia.example")
        self.assertEqual(desc["test_class"], "FuchsiaBaseTest")
        self.assertEqual(desc["code_path"], fuchsia_base_test.__file__)
        self.assertIn("Fuchsia-specific base test class", desc["doc"])

    def _mock_power_switch_and_usb_power_hub(
        self,
    ) -> tuple[mock.Mock, mock.Mock]:
        """Makes all devices use the same mocked power switch and USB power
        hub, and returns them."""
        switch = mock.create_autospec(power_switch.PowerSwitch, instance=True)
        hub = mock.create_autospec(usb_power_hub.UsbPowerHub, instance=True)
        for device in self.devices:
            # Auxiliary devices are only powered on for unreachable devices.
            device.ffx = mock.MagicMock()
            device.ffx.check_connection.side_effect = errors.HoneydewError(
                "unreachable"
            )
            device.power_switch = switch
            device.usb.power_hub = hub
        return switch, hub

    async def test_teardown_class_ignores_power_on_failures(self) -> None:
        """Test teardown_class() still powers on all devices when powering on
        fails."""
        switch, hub = self._mock_power_switch_and_usb_power_hub()
        switch.power_on.side_effect = power_switch_errors.PowerSwitchError(
            "error"
        )
        hub.power_on.side_effect = usb_power_hub_errors.UsbPowerHubError(
            "error"
        )

        await self.test_obj.teardown_class()

        self.assertEqual(switch.power_on.call_count, len(self.devices))
        self.assertEqual(hub.power_on.call_count, len(self.devices))

    async def test_teardown_class_propagates_unexpected_exceptions_from_power_switch(
        self,
    ) -> None:
        """Test teardown_class() propagates unexpected exceptions (e.g. Mobly
        signals) raised while powering on the power switch."""
        switch, hub = self._mock_power_switch_and_usb_power_hub()
        switch.power_on.side_effect = signals.TestAbortAll("abort")

        with self.assertRaises(signals.TestAbortAll):
            await self.test_obj.teardown_class()

        switch.power_on.assert_called_once_with()
        hub.power_on.assert_not_called()

    async def test_teardown_class_propagates_unexpected_exceptions_from_usb_power_hub(
        self,
    ) -> None:
        """Test teardown_class() propagates unexpected exceptions (e.g. Mobly
        signals) raised while powering on the USB power hub."""
        switch, hub = self._mock_power_switch_and_usb_power_hub()
        hub.power_on.side_effect = signals.TestAbortAll("abort")

        with self.assertRaises(signals.TestAbortAll):
            await self.test_obj.teardown_class()

        switch.power_on.assert_called_once_with()
        hub.power_on.assert_called_once_with()


if __name__ == "__main__":
    unittest.main()
