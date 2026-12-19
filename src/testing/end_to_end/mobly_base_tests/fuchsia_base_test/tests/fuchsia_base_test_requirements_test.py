# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for the requirements lifecycle of fuchsia_base_test."""

import dataclasses
import pathlib
import tempfile
import types
import typing
import unittest
from typing import Any
from unittest import mock

import fuchsia_base_test
from fuchsia_base_test import requirements
from fuchsia_base_test.requirements import Requirement, Scope, requires
from honeydew import errors
from honeydew.affordances.android_diagnostics import android_diagnostics
from honeydew.affordances.android_session import android_session
from honeydew.affordances.ui.screenshot import screenshot
from honeydew.affordances.ui.screenshot.types import ScreenshotImage
from honeydew.auxiliary_devices.power_switch import power_switch
from honeydew.device_classes import android_device
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.adb import adb as adb_transport
from honeydew.transports.adb import errors as adb_errors
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_transport
from mobly import base_test, config_parser, signals

# pylint: disable=protected-access

_EVENTS: list[str] = []
_TestT = typing.TypeVar("_TestT", bound=fuchsia_base_test.FuchsiaBaseTest)


@dataclasses.dataclass(frozen=True)
class _Req(Requirement):
    """Records `ensure` and `release` calls in `_EVENTS`."""

    name: str

    async def ensure(self, test: Any) -> str:
        _EVENTS.append(f"ensure:{self.name}")
        return f"value:{self.name}"

    async def release(self, test: Any) -> None:
        _EVENTS.append(f"release:{self.name}")


_CLASS_VOLATILE = _Req("class_volatile", survives_reboot=False)
_CLASS_PERSISTENT = _Req("class_persistent")
_PER_TEST = _Req("per_test", scope=Scope.TEST)
_METHOD = _Req("method")


@requires(_CLASS_VOLATILE, _CLASS_PERSISTENT, _PER_TEST)
class _TestWithRequirements(fuchsia_base_test.FuchsiaBaseTest):
    @requires(_METHOD)
    async def test_with_method_requirement(self) -> None:
        pass

    async def test_without_method_requirement(self) -> None:
        pass


_TEST_CASE_METHOD = _Req("test_case_method")


class _TestCases(fuchsia_base_test.FuchsiaTestCases):
    @requires(_TEST_CASE_METHOD)
    async def test_case_with_requirement(self) -> None:
        pass

    async def test_case_without_requirement(self) -> None:
        pass


class _TestWithTestCases(fuchsia_base_test.FuchsiaBaseTest):
    TEST_CASES = [_TestCases]


class FuchsiaBaseTestRequirementsTests(unittest.IsolatedAsyncioTestCase):
    """Tests requirement handling in FuchsiaBaseTest's lifecycle."""

    def setUp(self) -> None:
        super().setUp()
        _EVENTS.clear()
        self.log_path = self.enterContext(tempfile.TemporaryDirectory())
        self.boot_callbacks: list[Any] = []
        self.session_callbacks: list[Any] = []

        self.fuchsia_dut = mock.create_autospec(
            fuchsia_device.FuchsiaDevice, instance=True
        )
        self.android_dut = mock.create_autospec(
            android_device.AndroidDevice, instance=True
        )
        for device in (self.fuchsia_dut, self.android_dut):
            device.register_for_on_device_boot.side_effect = (
                self.boot_callbacks.append
            )
            device.ffx = mock.create_autospec(ffx_transport.FFX, instance=True)
            device.screenshot = mock.create_autospec(
                screenshot.Screenshot, instance=True
            )
            device.screenshot.take.return_value = mock.create_autospec(
                ScreenshotImage, instance=True
            )
        self.fuchsia_dut.device_name = "fuchsia-dut"
        self.android_dut.device_name = "android-dut"
        self.android_dut.adb = mock.create_autospec(
            adb_transport.Adb, instance=True
        )
        self.android_dut.diagnostics = mock.create_autospec(
            android_diagnostics.AndroidDiagnostics, instance=True
        )
        session = mock.create_autospec(
            android_session.AndroidSession, instance=True
        )
        session.register_session_change_callback.side_effect = (
            self.session_callbacks.append
        )
        self.android_dut.android_session = session

    def _make_test(self, cls: type[_TestT]) -> _TestT:
        config = config_parser.TestRunConfig()
        config.testbed_name = "FakeTestbed"
        config.log_path = self.log_path
        test = cls(config)
        devices = [self.fuchsia_dut, self.android_dut]
        self.enterContext(
            mock.patch.object(
                test, "register_controller", autospec=True, return_value=devices
            )
        )
        for device in devices:
            # No auxiliary devices to power on in teardown_class().
            device.power_switch = None
            device.usb.power_hub = None
        self.enterContext(
            mock.patch.object(test, "_log_message_to_devices", autospec=True)
        )
        return test

    async def _setup_test(
        self, test: fuchsia_base_test.FuchsiaBaseTest, name: str
    ) -> None:
        test.current_test_info = types.SimpleNamespace(name=name)
        await test.setup_test()
        await test.teardown_test()

    async def test_no_requirements_is_a_no_op(self) -> None:
        test = self._make_test(fuchsia_base_test.FuchsiaBaseTest)
        await test.setup_class()
        await self._setup_test(test, "test_something")
        await test.teardown_class()

        self.fuchsia_dut.register_for_on_device_boot.assert_not_called()
        self.android_dut.register_for_on_device_boot.assert_not_called()
        self.assertEqual(self.session_callbacks, [])
        self.assertEqual(_EVENTS, [])

    async def test_setup_class_satisfies_class_requirements(self) -> None:
        test = self._make_test(_TestWithRequirements)
        await test.setup_class()

        self.assertEqual(
            _EVENTS, ["ensure:class_volatile", "ensure:class_persistent"]
        )
        self.assertEqual(
            test.requirement_value(_CLASS_VOLATILE), "value:class_volatile"
        )
        self.assertEqual(len(self.boot_callbacks), 2)
        self.assertEqual(len(self.session_callbacks), 1)

        # Device boots and Android session changes invalidate requirements
        # that do not survive a reboot.
        for callback in (self.boot_callbacks[0], self.session_callbacks[0]):
            callback()
            with self.assertRaises(KeyError):
                test.requirement_value(_CLASS_VOLATILE)
            self.assertEqual(
                test.requirement_value(_CLASS_PERSISTENT),
                "value:class_persistent",
            )
            await test.ensure(_CLASS_VOLATILE)

        # Callbacks are only registered once per device.
        await test.ensure(_Req("other"))
        self.assertEqual(len(self.boot_callbacks), 2)

    async def test_setup_test_satisfies_test_requirements(self) -> None:
        test = self._make_test(_TestWithRequirements)
        await test.setup_class()
        _EVENTS.clear()

        await self._setup_test(test, "test_with_method_requirement")
        self.assertEqual(_EVENTS, ["ensure:per_test", "ensure:method"])
        _EVENTS.clear()

        self.boot_callbacks[0]()
        await self._setup_test(test, "test_without_method_requirement")
        self.assertEqual(_EVENTS, ["ensure:class_volatile", "ensure:per_test"])

    async def test_teardown_class_releases_requirements(self) -> None:
        test = self._make_test(_TestWithRequirements)
        await test.setup_class()
        await test.ensure(_Req("imperative"))
        _EVENTS.clear()

        await test.teardown_class()

        self.assertEqual(
            _EVENTS,
            [
                "release:imperative",
                "release:class_persistent",
                "release:class_volatile",
            ],
        )

    async def test_teardown_class_releases_after_snapshot(self) -> None:
        test = self._make_test(_TestWithRequirements)
        await test.setup_class()
        _EVENTS.clear()
        test.snapshot_on = fuchsia_base_test.SnapshotOn.TEARDOWN_CLASS

        def _record_snapshot(**_: object):
            _EVENTS.append("snapshot")

        for device in (self.fuchsia_dut, self.android_dut):
            device.snapshot.side_effect = _record_snapshot

        await test.teardown_class()

        self.assertEqual(
            _EVENTS,
            [
                "snapshot",
                "snapshot",
                "release:class_persistent",
                "release:class_volatile",
            ],
        )

    async def test_setup_test_satisfies_invalidated_ensured_requirements(
        self,
    ) -> None:
        test = self._make_test(_TestWithRequirements)
        await test.setup_class()
        imperative = _Req("imperative", survives_reboot=False)
        await test.ensure(imperative)
        _EVENTS.clear()

        self.boot_callbacks[0]()
        await self._setup_test(test, "test_without_method_requirement")

        self.assertEqual(
            _EVENTS,
            ["ensure:class_volatile", "ensure:imperative", "ensure:per_test"],
        )
        self.assertEqual(test.requirement_value(imperative), "value:imperative")

    async def test_requirements_of_test_cases_methods(self) -> None:
        test = self._make_test(_TestWithTestCases)
        await test.pre_run()
        await test.setup_class()
        _EVENTS.clear()

        await self._setup_test(test, "test_case_with_requirement")
        self.assertEqual(_EVENTS, ["ensure:test_case_method"])
        self.assertEqual(
            test.requirement_value(_TEST_CASE_METHOD),
            "value:test_case_method",
        )

        _EVENTS.clear()
        await self._setup_test(test, "test_case_without_requirement")
        self.assertEqual(_EVENTS, [])

    async def test_requirements_without_android_session(self) -> None:
        """Requirements work on an AndroidDevice without the Android session
        affordance (e.g. ADB disabled), invalidated on device boots only."""
        type(self.android_dut).android_session = mock.PropertyMock(
            side_effect=errors.NotEnabledError("ADB is not enabled")
        )
        test = self._make_test(_TestWithRequirements)

        await test.setup_class()

        self.assertEqual(len(self.boot_callbacks), 2)
        self.assertEqual(self.session_callbacks, [])
        self.assertEqual(
            test.requirement_value(_CLASS_VOLATILE), "value:class_volatile"
        )

    async def test_test_cases_proxy_requirement_methods(self) -> None:
        test = self._make_test(_TestWithTestCases)
        test_cases = _TestCases()
        test_cases._mobly_test = test

        await test_cases.ensure(_Req("a"))
        self.assertEqual(test_cases.requirement_value(_Req("a")), "value:a")
        test_cases.invalidate_requirement(_Req("a"))
        with self.assertRaises(KeyError):
            test_cases.requirement_value(_Req("a"))
        await test_cases.ensure(_Req("a"))

        self.assertEqual(_EVENTS, ["ensure:a", "ensure:a"])

    async def test_ensure_and_invalidate_requirement(self) -> None:
        test = self._make_test(fuchsia_base_test.FuchsiaBaseTest)
        await test.ensure(_Req("a"), _Req("b"))
        await test.ensure(_Req("a"))
        test.invalidate_requirement(_Req("a"))
        await test.ensure(_Req("a"), _Req("b"))

        self.assertEqual(_EVENTS, ["ensure:a", "ensure:b", "ensure:a"])
        self.assertEqual(test.requirement_value(_Req("a")), "value:a")
        # The most recently first-satisfied match wins for name targets.
        self.assertEqual(test.requirement_value("_Req"), "value:b")

    async def test_teardown_class_powers_on_aux_devices_when_release_all_raises(
        self,
    ) -> None:
        @dataclasses.dataclass(frozen=True)
        class _FatalReleaseReq(_Req):
            async def release(self, test: Any) -> None:
                raise errors.FatalDeviceError("device powered off")

        test = self._make_test(fuchsia_base_test.FuchsiaBaseTest)
        await test.setup_class()
        await test.ensure(_FatalReleaseReq("fatal"))
        switch = mock.create_autospec(power_switch.PowerSwitch, instance=True)
        self.fuchsia_dut.power_switch = switch
        self.fuchsia_dut.ffx.check_connection.side_effect = (
            ffx_errors.FfxConnectionError("unreachable")
        )

        with self.assertRaises(errors.FatalDeviceError):
            await test.teardown_class()
        switch.power_on.assert_called_once_with()

    async def test_requirement_failure_captures_diagnostics_across_devices(
        self,
    ) -> None:
        @dataclasses.dataclass(frozen=True)
        class _FailingReq(Requirement):
            name: str

            async def ensure(self, test: Any) -> None:
                raise RuntimeError("boom")

        test = self._make_test(fuchsia_base_test.FuchsiaBaseTest)
        await test.setup_class()

        with mock.patch.object(
            test, "_local_time_str", return_value="13-00-00", autospec=True
        ):
            with self.assertRaises(signals.TestError):
                await test.ensure(_FailingReq("a"))

        self.fuchsia_dut.ffx.check_connection.assert_called_once_with(
            timeout=fuchsia_base_test._DEVICE_REACHABLE_TIMEOUT_SEC
        )
        self.fuchsia_dut.screenshot.take.assert_called_once_with(
            timeout=fuchsia_base_test._ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS
        )
        self.fuchsia_dut.screenshot.take.return_value.save.assert_called_once_with(
            f"{test.log_path}/13-00-00_requirement_FailingReq_a_failed_fuchsia-dut.png"
        )
        self.android_dut.screenshot.take.return_value.save.assert_called_once_with(
            f"{test.log_path}/13-00-00_requirement_FailingReq_a_failed_android-dut.png"
        )
        self.android_dut.adb.check_connection.assert_called_once_with(
            timeout=fuchsia_base_test._ANDROID_DIAGNOSTICS_ADB_CHECK_TIMEOUT_SECS,
            attempts=1,
        )
        self.android_dut.diagnostics.save_logcat_dump.assert_called_once_with(
            directory=pathlib.Path(test.log_path),
            file="13-00-00_requirement_FailingReq_a_failed_android-dut_logcat.txt",
            timeout=fuchsia_base_test._ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS,
            attempts=1,
        )

        # Screenshot failure still allows logcat dump and surfaces TestError.
        self.android_dut.diagnostics.save_logcat_dump.reset_mock()
        self.android_dut.screenshot.take.side_effect = errors.HoneydewError(
            "screencap failed"
        )
        with self.assertRaises(signals.TestError):
            await test.ensure(_FailingReq("diag_partial"))
        self.android_dut.diagnostics.save_logcat_dump.assert_called_once()
        self.android_dut.screenshot.take.side_effect = None

        # Logcat failure still surfaces TestError cleanly.
        self.android_dut.diagnostics.save_logcat_dump.side_effect = (
            errors.HoneydewError("logcat failed")
        )
        with self.assertRaises(signals.TestError):
            await test.ensure(_FailingReq("logcat_fail"))
        self.android_dut.diagnostics.save_logcat_dump.side_effect = None

        # Disabled ADB logs at DEBUG without warning, skips logcat, and surfaces TestError.
        self.android_dut.diagnostics.save_logcat_dump.reset_mock()
        self.android_dut.adb.check_connection.side_effect = (
            errors.NotEnabledError("adb disabled")
        )
        with (
            self.assertLogs(fuchsia_base_test._LOGGER, level="DEBUG") as logs,
            self.assertRaises(signals.TestError),
        ):
            await test.ensure(_FailingReq("adb_disabled"))
        self.assertTrue(
            any(
                "DEBUG:" in m and "ADB disabled/unsupported" in m
                for m in logs.output
            )
        )
        self.assertFalse(
            any("WARNING:" in m and "logcat" in m for m in logs.output)
        )
        self.android_dut.diagnostics.save_logcat_dump.assert_not_called()

        # Unreachable transports skip slow screenshot / logcat calls cleanly.
        self.fuchsia_dut.screenshot.take.reset_mock()
        self.android_dut.diagnostics.save_logcat_dump.reset_mock()
        self.fuchsia_dut.ffx.check_connection.side_effect = (
            ffx_errors.FfxConnectionError("offline")
        )
        self.android_dut.adb.check_connection.side_effect = (
            adb_errors.AdbConnectionError("offline")
        )
        with self.assertRaises(signals.TestError):
            await test.ensure(_FailingReq("b"))
        self.fuchsia_dut.screenshot.take.assert_not_called()
        self.android_dut.diagnostics.save_logcat_dump.assert_not_called()

        # Missing log_path/test_case_path does not mask TestError.
        self.fuchsia_dut.ffx.check_connection.side_effect = None
        test.log_path = ""
        test.test_case_path = ""
        with self.assertRaises(signals.TestError):
            await test.ensure(_FailingReq("no_output_dir"))

    async def test_invalid_skip_requirements_param_aborts_class(self) -> None:
        test = self._make_test(fuchsia_base_test.FuchsiaBaseTest)
        test.user_params = {requirements.SKIP_REQUIREMENTS_PARAM: 123}
        with self.assertRaises(signals.TestAbortClass):
            await test.setup_class()

    async def test_skip_requirements_param_skips_class_and_test_requirements(
        self,
    ) -> None:
        cls_skip = _Req("skip_cls")
        cls_keep = _Req("keep_cls")
        tst_skip = _Req("skip_tst", scope=Scope.TEST)
        tst_keep = _Req("keep_tst", scope=Scope.TEST)

        @requires(cls_skip, cls_keep)
        class _SkipTest(fuchsia_base_test.FuchsiaBaseTest):
            pass

        @requires(tst_skip, tst_keep)
        async def test_case() -> None:
            pass

        test = self._make_test(_SkipTest)
        test.user_params = {
            requirements.SKIP_REQUIREMENTS_PARAM: f"{cls_skip.key}, {tst_skip.key}"
        }
        test._current_test_method = test_case
        test.current_test_info = types.SimpleNamespace(name="test_case")

        with mock.patch(
            "honeydew.utils.common.is_infra",
            return_value=False,
            autospec=True,
        ):
            await test.setup_class()
            await test.setup_test()

        self.assertEqual(
            test.skip_requirements, frozenset({cls_skip.key, tst_skip.key})
        )
        self.assertEqual(_EVENTS, ["ensure:keep_cls", "ensure:keep_tst"])

    async def test_capture_requirement_failure_diagnostics_propagates_fatal_device_error(
        self,
    ) -> None:
        test = self._make_test(fuchsia_base_test.FuchsiaBaseTest)
        await test.setup_class()
        self.fuchsia_dut.ffx.check_connection.side_effect = (
            errors.FatalDeviceError("device gone")
        )
        with self.assertRaises(errors.FatalDeviceError):
            test._capture_requirement_failure_diagnostics(_Req("failing"))

    async def test_long_requirement_key_truncates_failure_diagnostic_filename(
        self,
    ) -> None:
        @dataclasses.dataclass(frozen=True)
        class _LongReq(Requirement):
            payload: str

            async def ensure(self, test: Any) -> None:
                raise RuntimeError("boom")

        test = self._make_test(fuchsia_base_test.FuchsiaBaseTest)
        await test.setup_class()
        long_payload = "a" * 300

        with mock.patch.object(
            test, "_local_time_str", return_value="13-00-00", autospec=True
        ):
            with self.assertRaises(signals.TestError):
                await test.ensure(_LongReq(long_payload))

        saved_path = pathlib.Path(
            self.android_dut.screenshot.take.return_value.save.call_args.args[0]
        )
        self.assertLessEqual(len(saved_path.name), 255)
        logcat_name = (
            self.android_dut.diagnostics.save_logcat_dump.call_args.kwargs[
                "file"
            ]
        )
        self.assertLessEqual(len(logcat_name), 255)

    def test_exec_one_test_preserves_method_requirements_on_retry_and_repeat(
        self,
    ) -> None:
        @requires(_Req("cls"))
        class _RetryTest(fuchsia_base_test.FuchsiaBaseTest):
            @requires(_Req("method", scope=Scope.TEST))
            async def test_flaky(self) -> None:
                pass

        test = self._make_test(_RetryTest)
        bound = test.test_flaky
        test.current_test_info = types.SimpleNamespace(
            name="test_flaky_retry_1"
        )
        with mock.patch.object(
            base_test.BaseTestClass,
            "exec_one_test",
            autospec=True,
        ) as mock_super_exec:

            def capture(_self: Any, _name: str, _method: Any, _rec: Any) -> Any:
                return _self._requirement_runner.collect_test_requirements(
                    test_method=_self._current_test_method
                )

            mock_super_exec.side_effect = capture
            collected = test.exec_one_test("test_flaky_retry_1", bound)

        self.assertEqual(
            collected,
            [_Req("method", scope=Scope.TEST)],
        )
        self.assertIsNone(test._current_test_method)


if __name__ == "__main__":
    unittest.main()
