# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for the Android diagnostics collected by fuchsia_base_test."""

import pathlib
import tempfile
import typing
import unittest
from unittest import mock

import fuchsia_base_test
from honeydew import errors
from honeydew.affordances.android_diagnostics import (
    android_diagnostics,
)
from honeydew.affordances.android_diagnostics import (
    errors as android_diagnostics_errors,
)
from honeydew.affordances.ui.screenshot import screenshot
from honeydew.affordances.ui.screenshot.types import ScreenshotImage
from honeydew.affordances.ui.user_input import types as ui_types
from honeydew.affordances.ui_navigation import errors as ui_navigation_errors
from honeydew.affordances.ui_navigation import ui_navigation
from honeydew.device_classes import android_device
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.adb import adb as adb_transport
from honeydew.transports.adb import errors as adb_errors
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_transport
from mobly import config_parser, records, signals

# pylint: disable=protected-access

_TIME: str = "12-00-00"

_BLACK_IMAGE: ScreenshotImage = ScreenshotImage(
    size=ui_types.Size(width=2, height=2), data=b"\x00\x00\x00\xff" * 4
)

_NON_BLACK_IMAGE: ScreenshotImage = ScreenshotImage(
    size=ui_types.Size(width=2, height=2), data=b"\x11\x22\x33\xff" * 4
)


class _TestWithOwnTimestampHelpers(fuchsia_base_test.FuchsiaBaseTest):
    """Overrides the timestamp and screenshot helpers like product-specific base
    test classes do. Type-checked, so that the base signatures stay compatible
    with them."""

    def _local_time_str(self) -> str:
        return "13-00-00"

    def timestamped_output_file_path(self, name: str, ext: str) -> pathlib.Path:
        assert "/" not in name
        return self.output_file_path(f"{self._local_time_str()}_{name}.{ext}")

    def screenshot_file_path(self, screenshot_name: str) -> pathlib.Path:
        return self.timestamped_output_file_path(screenshot_name, "png")

    def take_screenshot(
        self,
        name: str,
        standardize: bool = True,
        check_black_screen: bool = True,
    ) -> ScreenshotImage:
        return super().take_screenshot(name, standardize)


def _failure_record(exception: Exception) -> records.TestResultRecord:
    """Returns the record of a test case that failed with `exception`."""
    record = records.TestResultRecord("test_case")
    record.termination_signal = records.ExceptionRecord(exception)
    return record


class AndroidDiagnosticsTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for the Android diagnostics of FuchsiaBaseTest."""

    def setUp(self) -> None:
        super().setUp()
        self.output_dir = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        )
        config = config_parser.TestRunConfig()
        config.testbed_name = "FakeTestbed"
        config.log_path = str(self.output_dir)
        self.test_obj = fuchsia_base_test.FuchsiaBaseTest(config)
        self.test_obj.android_diagnostics_on = (
            fuchsia_base_test.AndroidDiagnosticsOn.TEARDOWN_TEST_ON_FAIL
        )
        self.test_obj.test_case_path = str(self.output_dir / "test_case")
        self.fuchsia_dev = mock.create_autospec(
            fuchsia_device.FuchsiaDevice, instance=True
        )
        self.fuchsia_dev.screenshot = mock.create_autospec(
            screenshot.Screenshot, instance=True
        )
        self.android_devs = [
            self._mock_android_device(f"android-{i}") for i in range(2)
        ]
        self.test_obj.fuchsia_devices = [self.fuchsia_dev, *self.android_devs]
        self.enterContext(
            mock.patch.object(
                self.test_obj,
                "_local_time_str",
                autospec=True,
                return_value=_TIME,
            )
        )

    def _mock_android_device(self, name: str) -> mock.Mock:
        """Returns a mock Android device with autospecced affordances."""
        device = mock.create_autospec(
            android_device.AndroidDevice, instance=True
        )
        device.device_name = name
        device.screenshot = mock.create_autospec(
            screenshot.Screenshot, instance=True
        )
        device.screenshot.take.return_value = _NON_BLACK_IMAGE
        device.ffx = mock.create_autospec(ffx_transport.FFX, instance=True)
        device.adb = mock.create_autospec(adb_transport.Adb, instance=True)
        device.diagnostics = mock.create_autospec(
            android_diagnostics.AndroidDiagnostics, instance=True
        )
        device.ui_navigation = mock.create_autospec(
            ui_navigation.UiNavigation, instance=True
        )
        return typing.cast(mock.Mock, device)

    def _test_case_file(self, name: str) -> pathlib.Path:
        return pathlib.Path(self.test_obj.test_case_path) / name

    def test_timestamped_output_file_path(self) -> None:
        """Test timestamped_output_file_path() and screenshot_file_path()
        prefix the name with the local time."""
        self.assertEqual(
            self.test_obj.timestamped_output_file_path("logcat", "txt"),
            self._test_case_file(f"{_TIME}_logcat.txt"),
        )
        self.assertEqual(
            self.test_obj.screenshot_file_path("home"),
            self._test_case_file(f"{_TIME}_home.png"),
        )

    def test_timestamped_output_file_path_rejects_directories(self) -> None:
        """Test timestamped_output_file_path() rejects names with a path
        separator."""
        with self.assertRaises(ValueError):
            self.test_obj.timestamped_output_file_path("dir/logcat", "txt")

    def test_timestamped_output_file_path_uses_real_local_time_str(
        self,
    ) -> None:
        """Test the unmocked _local_time_str() formats as HH-MM-SS."""
        config = config_parser.TestRunConfig()
        config.testbed_name = "FakeTestbed"
        config.log_path = str(self.output_dir)
        test_obj = fuchsia_base_test.FuchsiaBaseTest(config)
        test_obj.test_case_path = self.test_obj.test_case_path

        path = test_obj.timestamped_output_file_path("logcat", "txt")

        self.assertEqual(path.parent, pathlib.Path(test_obj.test_case_path))
        self.assertRegex(path.name, r"^\d{2}-\d{2}-\d{2}_logcat\.txt$")

    def test_fuchsia_test_cases_timestamp_helpers(self) -> None:
        """Test FuchsiaTestCases delegates timestamped_output_file_path() and
        screenshot_file_path() to its parent FuchsiaBaseTest."""
        test_cases = fuchsia_base_test.FuchsiaTestCases()
        test_cases._mobly_test = self.test_obj

        self.assertEqual(
            test_cases.timestamped_output_file_path("logcat", "txt"),
            self._test_case_file(f"{_TIME}_logcat.txt"),
        )
        self.assertEqual(
            test_cases.screenshot_file_path("home"),
            self._test_case_file(f"{_TIME}_home.png"),
        )

    def test_take_screenshot(self) -> None:
        """Test take_screenshot() saves and returns a screenshot of the DUT,
        standardized if the caller or the DUT asks for it."""
        android_dev = self.android_devs[0]
        for dut_standardizes, standardize, expected in (
            (False, False, False),
            (False, True, True),
            (True, False, True),
        ):
            with self.subTest(
                dut_standardizes=dut_standardizes, standardize=standardize
            ):
                android_dev.standardize_screenshots = dut_standardizes
                android_dev.screenshot.take.reset_mock()
                self.test_obj.dut = android_dev

                with self.assertNoLogs(level="WARNING"):
                    image = self.test_obj.take_screenshot("home", standardize)

                self.assertIs(image, _NON_BLACK_IMAGE)
                android_dev.screenshot.take.assert_called_once_with(
                    standardize=expected
                )
                path = self._test_case_file(f"{_TIME}_home.png")
                self.assertEqual(
                    ScreenshotImage.load_from_path(str(path)), _NON_BLACK_IMAGE
                )
                path.unlink()

    def test_take_screenshot_warns_if_all_black(self) -> None:
        """Test take_screenshot() saves an all black screenshot of a device that
        isn't an AndroidDevice, with a warning."""
        self.fuchsia_dev.screenshot.take.return_value = _BLACK_IMAGE
        self.test_obj.dut = self.fuchsia_dev

        with self.assertLogs(level="WARNING") as logs:
            image = self.test_obj.take_screenshot("home")

        self.assertIs(image, _BLACK_IMAGE)
        self.assertIn("home is all black", logs.output[0])
        self.fuchsia_dev.screenshot.take.assert_called_once_with(
            standardize=False
        )
        self.assertTrue(self._test_case_file(f"{_TIME}_home.png").exists())

    def test_take_screenshot_propagates_errors(self) -> None:
        """Test take_screenshot() propagates a failure to take the screenshot."""
        self.fuchsia_dev.screenshot.take.side_effect = (
            ffx_errors.FfxCommandError("no display")
        )
        self.test_obj.dut = self.fuchsia_dev

        with self.assertRaises(ffx_errors.FfxCommandError):
            self.test_obj.take_screenshot("home")

    def test_fuchsia_test_cases_take_screenshot(self) -> None:
        """Test FuchsiaTestCases delegates take_screenshot() to its parent
        FuchsiaBaseTest."""
        self.fuchsia_dev.screenshot.take.return_value = _NON_BLACK_IMAGE
        self.test_obj.dut = self.fuchsia_dev
        test_cases = fuchsia_base_test.FuchsiaTestCases()
        test_cases._mobly_test = self.test_obj

        image = test_cases.take_screenshot("home", standardize=True)

        self.assertIs(image, _NON_BLACK_IMAGE)
        self.fuchsia_dev.screenshot.take.assert_called_once_with(
            standardize=True
        )

    def test_collect_android_diagnostics_uses_overridden_helpers(
        self,
    ) -> None:
        """Test that diagnostics are named by the overrides of the timestamp
        helpers in a subclass."""
        config = config_parser.TestRunConfig()
        config.testbed_name = "FakeTestbed"
        config.log_path = str(self.output_dir)
        test_obj = _TestWithOwnTimestampHelpers(config)
        test_obj.test_case_path = self.test_obj.test_case_path
        test_obj.fuchsia_devices = [self.android_devs[0]]
        self.android_devs[0].screenshot.take.return_value = _BLACK_IMAGE

        test_obj._collect_android_diagnostics(
            _failure_record(RuntimeError("generic failure"))
        )

        name = self.android_devs[0].device_name
        self.assertTrue(
            self._test_case_file(f"13-00-00_failure_{name}.png").is_file()
        )
        self.android_devs[
            0
        ].diagnostics.save_logcat_dump.assert_called_once_with(
            directory=pathlib.Path(self.test_obj.test_case_path),
            file=f"13-00-00_logcat_{name}.txt",
            timeout=fuchsia_base_test._ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS,
            attempts=1,
        )
        self.android_devs[0].diagnostics.run_ui_dumpsys.assert_called_once_with(
            directory=self._test_case_file(f"13-00-00_ui_dumpsys_{name}"),
            timeout=fuchsia_base_test._ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS,
            attempts=1,
        )

    def test_collect_android_diagnostics_skips_adb_steps_if_adb_is_down(
        self,
    ) -> None:
        """Test that a device whose ADB connection does not respond still gets
        a screenshot, but no ADB commands without a timeout."""
        down, up = self.android_devs
        down.adb.check_connection.side_effect = adb_errors.AdbConnectionError(
            "device offline"
        )
        record = _failure_record(
            ui_navigation_errors.UnknownStateUiAutomatorError("unknown")
        )

        self.test_obj._collect_android_diagnostics(record)

        for device in (down, up):
            device.screenshot.take.assert_called_once()
            device.adb.check_connection.assert_called_once_with(
                timeout=fuchsia_base_test._ANDROID_DIAGNOSTICS_ADB_CHECK_TIMEOUT_SECS,
                attempts=1,
            )
        down.diagnostics.save_logcat_dump.assert_not_called()
        down.diagnostics.run_ui_dumpsys.assert_not_called()
        up.diagnostics.save_logcat_dump.assert_called_once()
        up.diagnostics.run_ui_dumpsys.assert_called_once()

    def test_collect_android_diagnostics(self) -> None:
        """Test _collect_android_diagnostics() saves a screenshot and a logcat
        dump of every Android device, and skips other devices."""
        self.test_obj._collect_android_diagnostics(
            _failure_record(RuntimeError("generic failure"))
        )

        for device in self.android_devs:
            name = device.device_name
            self.assertTrue(
                self._test_case_file(f"{_TIME}_failure_{name}.png").is_file()
            )
            device.screenshot.take.assert_called_once_with(
                timeout=fuchsia_base_test._ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS
            )
            device.diagnostics.save_logcat_dump.assert_called_once_with(
                directory=pathlib.Path(self.test_obj.test_case_path),
                file=f"{_TIME}_logcat_{name}.txt",
                timeout=fuchsia_base_test._ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS,
                attempts=1,
            )
            device.diagnostics.run_ui_dumpsys.assert_not_called()
            device.diagnostics.save_bugreport.assert_not_called()
        self.fuchsia_dev.screenshot.take.assert_not_called()

    def test_collect_android_diagnostics_on_unknown_ui_state(self) -> None:
        """Test _collect_android_diagnostics() also captures a UI dumpsys when
        the failure was caused by an unknown UI state."""
        try:
            try:
                raise ui_navigation_errors.UnknownStateUiAutomatorError(
                    "unknown screen"
                )
            except ui_navigation_errors.UnknownStateUiAutomatorError as e:
                raise errors.HoneydewError("navigation failed") from e
        except errors.HoneydewError as e:
            record = _failure_record(e)

        self.test_obj._collect_android_diagnostics(record)

        for device in self.android_devs:
            device.diagnostics.save_logcat_dump.assert_called_once()
            device.diagnostics.run_ui_dumpsys.assert_called_once_with(
                directory=self._test_case_file(
                    f"{_TIME}_ui_dumpsys_{device.device_name}"
                ),
                timeout=fuchsia_base_test._ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS,
                attempts=1,
            )

    def test_collect_android_diagnostics_skips_screenshot_if_unreachable(
        self,
    ) -> None:
        """Test that no screenshot is taken of a device that does not respond,
        since `ffx target screenshot` has no timeout of its own."""
        down, up = self.android_devs
        down.ffx.check_connection.side_effect = ffx_errors.FfxConnectionError(
            "unreachable"
        )

        self.test_obj._collect_android_diagnostics(
            _failure_record(RuntimeError("generic failure"))
        )

        for device in (down, up):
            device.ffx.check_connection.assert_called_once_with(
                timeout=fuchsia_base_test._DEVICE_REACHABLE_TIMEOUT_SEC
            )
            device.diagnostics.save_logcat_dump.assert_called_once()
        down.screenshot.take.assert_not_called()
        up.screenshot.take.assert_called_once()

    def test_black_screen_check_does_not_use_ui_navigation(self) -> None:
        """Test the black screen check is a host-side check that does not need
        the ADB-backed `ui_navigation` affordance."""
        device = self.android_devs[0]
        device.screenshot.take.return_value = _BLACK_IMAGE
        type(device).ui_navigation = mock.PropertyMock(
            side_effect=errors.NotEnabledError("ADB is not enabled")
        )
        self.addCleanup(delattr, type(device), "ui_navigation")

        self.assertTrue(self.test_obj._save_failure_screenshot(device))

    def test_collect_android_diagnostics_on_black_screen(self) -> None:
        """Test _collect_android_diagnostics() also captures a UI dumpsys of a
        device whose screenshot is all black."""
        self.android_devs[0].screenshot.take.return_value = _BLACK_IMAGE

        self.test_obj._collect_android_diagnostics(
            _failure_record(RuntimeError("generic failure"))
        )

        self.android_devs[0].diagnostics.run_ui_dumpsys.assert_called_once()
        self.android_devs[1].diagnostics.run_ui_dumpsys.assert_not_called()

    def test_collect_android_diagnostics_ignores_invalid_screenshot(
        self,
    ) -> None:
        """Test _collect_android_diagnostics() returns False from
        _save_failure_screenshot and still collects logcat when screenshot.save()
        raises ValueError (e.g. empty ScreenshotImage)."""
        device = self.android_devs[0]
        device.screenshot.take.return_value = ScreenshotImage(
            size=ui_types.Size(0, 0), data=b""
        )

        self.test_obj._collect_android_diagnostics(
            _failure_record(RuntimeError("generic failure"))
        )

        device.diagnostics.save_logcat_dump.assert_called_once()
        device.diagnostics.run_ui_dumpsys.assert_not_called()
        self.assertFalse(
            self._test_case_file(
                f"{_TIME}_failure_{device.device_name}.png"
            ).exists()
        )

    def test_collect_android_diagnostics_ignores_device_errors(self) -> None:
        """Test _collect_android_diagnostics() still collects the remaining
        diagnostics when collecting some of them fails."""
        self.android_devs[
            0
        ].screenshot.take.side_effect = ffx_errors.FfxCommandError("ffx failed")
        self.android_devs[
            0
        ].diagnostics.save_logcat_dump.side_effect = android_diagnostics_errors.AndroidDiagnosticsError(
            "adb failed"
        )
        self.android_devs[
            0
        ].diagnostics.run_ui_dumpsys.side_effect = android_diagnostics_errors.AndroidDiagnosticsError(
            "adb failed"
        )

        self.test_obj._collect_android_diagnostics(
            _failure_record(
                ui_navigation_errors.UnknownStateUiAutomatorError("unknown")
            )
        )

        for device in self.android_devs:
            device.screenshot.take.assert_called_once()
            device.diagnostics.save_logcat_dump.assert_called_once()
            device.diagnostics.run_ui_dumpsys.assert_called_once()
        self.assertTrue(
            self._test_case_file(f"{_TIME}_failure_android-1.png").is_file()
        )

    def test_collect_android_diagnostics_propagates_unexpected_exceptions(
        self,
    ) -> None:
        """Test _collect_android_diagnostics() propagates unexpected exceptions
        (e.g. Mobly signals) raised while collecting diagnostics."""
        self.android_devs[
            0
        ].diagnostics.save_logcat_dump.side_effect = signals.TestAbortAll(
            "abort"
        )

        with self.assertRaises(signals.TestAbortAll):
            self.test_obj._collect_android_diagnostics(
                _failure_record(RuntimeError("generic failure"))
            )

        self.android_devs[1].screenshot.take.assert_not_called()

    async def test_on_fail_collects_android_diagnostics(self) -> None:
        """Test on_fail() collects Android diagnostics when
        `android_diagnostics_on` is "teardown_test_on_fail"."""
        await self.test_obj.on_fail(
            _failure_record(RuntimeError("generic failure"))
        )

        for device in self.android_devs:
            device.screenshot.take.assert_called_once()
            device.diagnostics.save_logcat_dump.assert_called_once()

    async def test_on_fail_collects_android_diagnostics_before_snapshot(
        self,
    ) -> None:
        """Test on_fail() collects Android diagnostics before collecting a
        device snapshot."""
        self.test_obj.snapshot_on = (
            fuchsia_base_test.SnapshotOn.TEARDOWN_TEST_ON_FAIL
        )
        call_order: list[str] = []

        def record_diagnostics(_record: records.TestResultRecord) -> None:
            call_order.append("android_diagnostics")

        async def record_snapshot(*, directory: str) -> None:
            del directory
            call_order.append("snapshot")

        with (
            mock.patch.object(
                self.test_obj,
                "_collect_android_diagnostics",
                autospec=True,
                side_effect=record_diagnostics,
            ),
            mock.patch.object(
                self.test_obj,
                "_collect_snapshot",
                autospec=True,
                side_effect=record_snapshot,
            ),
        ):
            await self.test_obj.on_fail(
                _failure_record(RuntimeError("generic failure"))
            )

        self.assertEqual(call_order, ["android_diagnostics", "snapshot"])

    def test_is_unknown_ui_state_failure_none_termination_signal(
        self,
    ) -> None:
        """Test _is_unknown_ui_state_failure() returns False when
        termination_signal is None."""
        record = records.TestResultRecord("test_case")
        self.assertIsNone(record.termination_signal)
        self.assertFalse(fuchsia_base_test._is_unknown_ui_state_failure(record))

    async def test_on_fail_skips_android_diagnostics_when_never(self) -> None:
        """Test on_fail() does not collect Android diagnostics when
        `android_diagnostics_on` is "never"."""
        self.test_obj.android_diagnostics_on = (
            fuchsia_base_test.AndroidDiagnosticsOn.NEVER
        )

        await self.test_obj.on_fail(
            _failure_record(RuntimeError("generic failure"))
        )

        for device in self.android_devs:
            device.screenshot.take.assert_not_called()
            device.diagnostics.save_logcat_dump.assert_not_called()

    def test_android_diagnostics_off_by_default(self) -> None:
        """Test Android diagnostics are not collected by default."""
        config = config_parser.TestRunConfig()
        config.testbed_name = "FakeTestbed"
        config.log_path = str(self.output_dir)
        test_obj = fuchsia_base_test.FuchsiaBaseTest(config)
        test_obj.user_params = {}
        test_obj._process_metric_user_params()

        self.assertEqual(
            test_obj.android_diagnostics_on,
            fuchsia_base_test.AndroidDiagnosticsOn.NEVER,
        )

    def test_process_metric_user_params_android_diagnostics_on(self) -> None:
        """Test the android_diagnostics_on user param is parsed into
        AndroidDiagnosticsOn."""
        for user_params, expected in [
            (
                dict[str, str](),
                fuchsia_base_test.AndroidDiagnosticsOn.TEARDOWN_TEST_ON_FAIL,
            ),
            (
                {"android_diagnostics_on": "never"},
                fuchsia_base_test.AndroidDiagnosticsOn.NEVER,
            ),
            (
                {"android_diagnostics_on": "TEARDOWN_TEST_ON_FAIL"},
                fuchsia_base_test.AndroidDiagnosticsOn.TEARDOWN_TEST_ON_FAIL,
            ),
        ]:
            with self.subTest(user_params=user_params):
                self.test_obj.android_diagnostics_on = (
                    fuchsia_base_test.AndroidDiagnosticsOn.TEARDOWN_TEST_ON_FAIL
                )
                self.test_obj.user_params = user_params
                self.test_obj._process_metric_user_params()
                self.assertEqual(self.test_obj.android_diagnostics_on, expected)

    def test_process_metric_user_params_invalid_android_diagnostics_on(
        self,
    ) -> None:
        """Test an invalid android_diagnostics_on user param aborts the test
        class."""
        self.test_obj.user_params = {"android_diagnostics_on": "sometimes"}
        with self.assertRaises(signals.TestAbortClass):
            self.test_obj._process_metric_user_params()


if __name__ == "__main__":
    unittest.main()
