# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Async Fuchsia base test class."""

import asyncio
import enum
import hashlib
import inspect
import logging
import os
import pathlib
import re
import time
import typing
from collections.abc import Callable
from typing import Any, ParamSpec, TypeVar

import fuchsia_async_extension
import mobly_logger_extension  # noqa: F401  # Patches the Mobly logger on import.
from fuchsia_base_test import requirements
from honeydew import errors
from honeydew.affordances.ui.screenshot import types as screenshot_types
from honeydew.affordances.ui_navigation import errors as ui_navigation_errors
from honeydew.device_classes import android_device
from honeydew.fuchsia_device import fuchsia_device
from honeydew.typing import custom_types
from mobly import config_parser as mobly_config_parser
from mobly import signals
from mobly.records import TestResultRecord
from mobly_controller import fuchsia_device as fuchsia_device_mobly_controller
from reporting import metrics

_LOGGER: logging.Logger = logging.getLogger(__name__)

P = ParamSpec("P")
T = TypeVar("T")


HEALTH_CHECK_FAILURE_MESSAGE = (
    "One or more FuchsiaDevice's health check failed in "
    "teardown_test. So failing the test case..."
)

# How long to wait for FFX to reach a device before considering it unreachable
# in teardown_class. A reachable device responds well within a second; this
# bound only matters for devices that are actually powered off or wedged.
_DEVICE_REACHABLE_TIMEOUT_SEC: int = 10
# Timeout of the ADB connection check before collecting an adb bugreport.
_ADB_BUGREPORT_CHECK_TIMEOUT_SECS: float = 10.0
# Timeout of the ADB connection check before collecting Android diagnostics.
_ANDROID_DIAGNOSTICS_ADB_CHECK_TIMEOUT_SECS: float = 10.0
# Per-command timeout for Android failure diagnostics and requirement failure
# diagnostics (screenshot, logcat, dumpsys) so a wedged binder service or
# compositor cannot stall `on_fail()` or test setup.
_ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS: float = 15.0
# Maximum character length of the sanitized requirement key segment in failure
# diagnostic filenames so timestamps and suffixes never exceed 255 bytes.
_MAX_REQUIREMENT_DIAGNOSTIC_KEY_LEN: int = 80


def _is_unknown_ui_state_failure(record: TestResultRecord) -> bool:
    """Returns whether a test failure was caused by an unknown UI state.

    Checks the exception that terminated the test case, and the exceptions it
    was raised from or while handling, for an `UnknownStateUiAutomatorError`.

    Args:
        record: Record of the failed test case.

    Returns:
        True if the failure was caused by `UnknownStateUiAutomatorError`,
        False otherwise.
    """
    if record.termination_signal is None:
        return False
    exc: BaseException | None = record.termination_signal.exception
    seen: set[int] = set()
    while exc is not None and id(exc) not in seen:
        seen.add(id(exc))
        if isinstance(exc, ui_navigation_errors.UnknownStateUiAutomatorError):
            return True
        exc = exc.__cause__ or exc.__context__
    return False


class SnapshotOn(enum.StrEnum):
    """How often we need to collect the snapshot"""

    # Once per test case.
    TEARDOWN_TEST = "teardown_test"

    # Once per test case on failure only.
    TEARDOWN_TEST_ON_FAIL = "teardown_test_on_fail"

    # Once per test class.
    TEARDOWN_CLASS = "teardown_class"

    # Once per test class on failure only.
    TEARDOWN_CLASS_ON_FAIL = "teardown_class_on_fail"

    # Do not collect snapshot
    NEVER = "never"


class AdbBugreportOn(enum.StrEnum):
    """How often we need to collect an adb bugreport from Android devices.

    Only applies to devices in `fuchsia_devices` that are honeydew
    `AndroidDevice`s. Collecting a bugreport takes several minutes, so
    collecting one per test case can significantly increase test runtime.
    """

    # Once per test case.
    TEARDOWN_TEST = "teardown_test"

    # Once per test case on failure only.
    TEARDOWN_TEST_ON_FAIL = "teardown_test_on_fail"

    # Once per test class.
    TEARDOWN_CLASS = "teardown_class"

    # Once per test class on failure only.
    TEARDOWN_CLASS_ON_FAIL = "teardown_class_on_fail"

    # Do not collect bugreports.
    NEVER = "never"


class AndroidDiagnosticsOn(enum.StrEnum):
    """When to collect diagnostics from Android devices.

    Only applies to devices in `fuchsia_devices` that are honeydew
    `AndroidDevice`s. Diagnostics are a screenshot and a logcat dump of each
    Android device, plus a UI dumpsys when the failure looks like an unknown
    UI state.
    """

    # Once per test case on failure only.
    TEARDOWN_TEST_ON_FAIL = "teardown_test_on_fail"

    # Do not collect diagnostics.
    NEVER = "never"


class FuchsiaTestCases(fuchsia_async_extension.TestCases):
    TAG: str
    tests: list[str]
    root_output_path: str
    log_path: str
    user_params: dict[str, Any]
    controller_configs: dict[str, Any]
    current_test_info: Any

    fuchsia_devices: list[fuchsia_device.FuchsiaDevice]
    dut: fuchsia_device.FuchsiaDevice
    test_case_path: str
    snapshot_on: SnapshotOn
    adb_bugreport_on: AdbBugreportOn
    android_diagnostics_on: AndroidDiagnosticsOn

    @property
    def test(self) -> FuchsiaBaseTest:
        # Downcast super().test to FuchsiaBaseTest. This avoids the
        # complexity of making FuchsiaTestCases a generic type which
        # leads to a paradox where we want FuchsiaTestCases to be
        # covariant but including the generic in any method makes
        # FuchsiaTestCases contravariant.
        test = super().test
        assert isinstance(test, FuchsiaBaseTest)
        return test

    async def setup_test(self) -> None:
        await super().setup_test()

        # Copy public fields from BaseTestClass
        self.TAG = self.test.TAG
        self.tests = self.test.tests
        self.root_output_path = self.test.root_output_path
        self.log_path = self.test.log_path
        self.user_params = self.test.user_params
        self.controller_configs = self.test.controller_configs
        self.current_test_info = self.test.current_test_info

        # Copy public fields from FuchsiaBaseTest
        self.fuchsia_devices = self.test.fuchsia_devices
        self.test_case_path = self.test.test_case_path
        self.snapshot_on = self.test.snapshot_on
        self.adb_bugreport_on = self.test.adb_bugreport_on
        self.android_diagnostics_on = self.test.android_diagnostics_on
        self.dut = self.fuchsia_devices[0]

    # Copy public methods from FuchsiaBaseTest
    def output_file_path(self, file_name: str) -> pathlib.Path:
        return self.test.output_file_path(file_name)

    def timestamped_output_file_path(self, name: str, ext: str) -> pathlib.Path:
        return self.test.timestamped_output_file_path(name, ext)

    def screenshot_file_path(self, screenshot_name: str) -> pathlib.Path:
        return self.test.screenshot_file_path(screenshot_name)

    def take_screenshot(
        self, name: str, standardize: bool = False
    ) -> screenshot_types.ScreenshotImage:
        """Takes and saves a screenshot; see `FuchsiaBaseTest.take_screenshot()`."""
        return self.test.take_screenshot(name, standardize)

    async def ensure(self, *reqs: requirements.Requirement) -> None:
        """Satisfies requirements imperatively; see `FuchsiaBaseTest.ensure()`."""
        await self.test.ensure(*reqs)

    def requirement_value(self, target: requirements.RequirementTarget) -> Any:
        """Returns a satisfied requirement value; see `FuchsiaBaseTest.requirement_value()`."""
        return self.test.requirement_value(target)

    def invalidate_requirement(
        self, target: requirements.RequirementTarget
    ) -> None:
        """Marks satisfied requirements as unsatisfied; see `FuchsiaBaseTest.invalidate_requirement()`."""
        self.test.invalidate_requirement(target)


class FuchsiaBaseTest(fuchsia_async_extension.AsyncBaseTestClass):
    """Async Fuchsia-specific base test class

    Attributes:
        fuchsia_devices: List of FuchsiaDevice objects.
        dut: The first FuchsiaDevice object in `fuchsia_devices`.
        test_case_path: Directory pointing to a specific test case artifacts.
        snapshot_on: `snapshot_on` test param value converted into SnapshotOn Enum.
        adb_bugreport_on: `adb_bugreport_on` test param value converted into
            AdbBugreportOn Enum.
        android_diagnostics_on: `android_diagnostics_on` test param value
            converted into AndroidDiagnosticsOn Enum.

    Requirements declared with `requirements.requires()` on the test class are
    satisfied in `setup_class`, test-scoped and test method requirements in
    `setup_test`, and all of them are released in `teardown_class`. A
    class-scoped requirement holds until `teardown_class` however it was first
    satisfied (declared or with `ensure()`): if it is invalidated, e.g. because
    a device booted and it does not survive a reboot, it is satisfied again in
    the next `setup_test`. Tests without requirements are unaffected.

    Optional Mobly Test Params:
        snapshot_on (str): One of "teardown_class", "teardown_class_on_fail",
            "teardown_test", "on_fail".
            Default value is "teardown_class_on_fail".
        adb_bugreport_on (str): One of "teardown_class",
            "teardown_class_on_fail", "teardown_test", "teardown_test_on_fail",
            "never". Only applies to Android devices.
            Default value is "never".
        android_diagnostics_on (str): One of "teardown_test_on_fail", "never".
            Only applies to Android devices.
            Default value is "never".
        skip_requirements (str | list[str]): Requirements to skip in local
            runs, by class name or key (e.g. "SettingEnabled('foo')"), or
            "*" / "all" to skip all of them. Either a comma-separated string
            or a list; keys with more than one identity field need the list
            form. Ignored in infra. Default is to skip none.
    """

    fuchsia_devices: list[fuchsia_device.FuchsiaDevice] = []
    dut: fuchsia_device.FuchsiaDevice
    test_case_path: str = ""
    snapshot_on: SnapshotOn = SnapshotOn.TEARDOWN_CLASS_ON_FAIL
    adb_bugreport_on: AdbBugreportOn = AdbBugreportOn.NEVER
    # Off by default for now: product-specific base test classes already
    # collect these diagnostics on failure. Enable once tests move to
    # FuchsiaBaseTest.
    android_diagnostics_on: AndroidDiagnosticsOn = AndroidDiagnosticsOn.NEVER
    skip_requirements: frozenset[str] = frozenset()

    def __init__(
        self, mobly_configs: mobly_config_parser.TestRunConfig
    ) -> None:
        super().__init__(configs=mobly_configs)
        # We define teardown_class artifacts path here so it can be used by
        # child test classes in teardown_class before calling the super() teardown
        self._teardown_class_artifacts: str = f"{self.log_path}/teardown_class"
        self._any_test_failed: bool = False
        self._devices_not_healthy: bool = False
        self._requirement_runner = requirements.RequirementRunner(
            self, on_failure=self._capture_requirement_failure_diagnostics
        )
        self._requirement_hooked_devices: set[int] = set()
        self._current_test_method: Callable[..., Any] | None = None

    # Mobly's BaseTestClass.exec_one_test returns TestResultRecord at runtime
    # but lacks type annotations, so Pyrefly infers `-> None`.
    def exec_one_test(  # pyrefly: ignore[bad-override]
        self,
        test_name: str,
        test_method: Callable[..., Any],
        record: TestResultRecord | None = None,
    ) -> TestResultRecord:
        """Executes one test while remembering its bound test method.

        Storing `_current_test_method` allows `setup_test()` to collect
        method-level `@requires(...)` even when Mobly rewrites
        `current_test_info.name` for retry or repeat iterations.

        Args:
            test_name: Name of the test case being executed.
            test_method: Bound test method for the test case.
            record: Optional existing Mobly `TestResultRecord` to populate.

        Returns:
            The Mobly `TestResultRecord` returned by `super().exec_one_test()`.
        """
        previous = self._current_test_method
        self._current_test_method = test_method
        try:
            result: Any = super().exec_one_test(test_name, test_method, record)
            return typing.cast(TestResultRecord, result)
        finally:
            self._current_test_method = previous

    async def setup_class(self) -> None:
        """setup_class is called once before running tests.

        It does the following things:
            * Reads user params passed to the test
            * Instantiates all fuchsia devices into self.fuchsia_devices (as async devices)
            * Satisfies class-scoped requirements
        """

        self._process_metric_user_params()

        self.fuchsia_devices = await self.register_controller(
            fuchsia_device_mobly_controller,
        )
        self.dut = self.fuchsia_devices[0]

        await self._satisfy_requirements(
            self._requirement_runner.collect_class_requirements()
        )

    async def setup_test(self) -> None:
        """setup_test is called once before running each test.

        It does the following things:
            * Stores the current test case path into self.test_case_path
            * Logs a info message onto device that test case has started.
            * Satisfies test-scoped, test method and invalidated requirements
        """
        self._devices_not_healthy = False

        self.test_case_path = f"{self.log_path}/{self.current_test_info.name}"
        os.mkdir(self.test_case_path)

        await self._log_message_to_devices(
            message=f"Started executing '{self.current_test_info.name}' "
            f"Lacewing test case...",
            level=custom_types.LEVEL.INFO,
        )

        self._requirement_runner.invalidate_test_scoped()
        await self._satisfy_requirements(
            self._requirement_runner.collect_test_requirements(
                test_method=self._current_test_method
            )
        )

    async def teardown_test(self) -> None:
        """teardown_test is called once after running each test.

        It does the following things:
            * Takes snapshot of all the fuchsia devices and stores it under
              test case directory if `snapshot_on` test param is set to
              "teardown_test"
            * Collects an adb bugreport from all the Android devices and stores
              it under test case directory if `adb_bugreport_on` test param is
              set to "teardown_test".
            * Logs a info message onto device that test case has ended.
        """
        await self._health_check_and_recover()

        if self.snapshot_on == SnapshotOn.TEARDOWN_TEST:
            await self._collect_snapshot(directory=self.test_case_path)

        if self.adb_bugreport_on == AdbBugreportOn.TEARDOWN_TEST:
            await self._collect_adb_bugreports(directory=self.test_case_path)

        await self._log_message_to_devices(
            message=f"Finished executing '{self.current_test_info.name}' "
            f"Lacewing test case...",
            level=custom_types.LEVEL.INFO,
        )
        if len(os.listdir(self.test_case_path)) == 0:
            os.rmdir(self.test_case_path)

        if self._devices_not_healthy:
            _LOGGER.warning(HEALTH_CHECK_FAILURE_MESSAGE)
            raise signals.TestFailure(HEALTH_CHECK_FAILURE_MESSAGE)

    async def teardown_class(self) -> None:
        """teardown_class is called once after running all tests.

        It does the following things:
            * Takes snapshot of all the fuchsia devices and stores it under
              "<log_path>/teardown_class<_on_fail>" directory if `snapshot_on`
              test param is set to "teardown_class" or "teardown_class_on_fail".
            * Collects an adb bugreport from all the Android devices and stores
              it under "<log_path>/teardown_class" directory if
              `adb_bugreport_on` test param is set to "teardown_class" or
              "teardown_class_on_fail".
            * Releases all satisfied requirements in reverse order.
            * Powers on the configured power switch outlet and USB power hub
              port of any Fuchsia device that is no longer reachable, so that
              a test which leaves a device powered off does not poison the
              rest of the shard.
        """
        if self.snapshot_on == SnapshotOn.TEARDOWN_CLASS:
            await self._collect_snapshot(
                directory=self._teardown_class_artifacts
            )
        elif (
            self.snapshot_on == SnapshotOn.TEARDOWN_CLASS_ON_FAIL
            and self._any_test_failed
        ):
            await self._collect_snapshot(
                directory=self._teardown_class_artifacts
            )

        if self.adb_bugreport_on == AdbBugreportOn.TEARDOWN_CLASS or (
            self.adb_bugreport_on == AdbBugreportOn.TEARDOWN_CLASS_ON_FAIL
            and self._any_test_failed
        ):
            await self._collect_adb_bugreports(
                directory=self._teardown_class_artifacts
            )

        # Released after the artifacts above are collected, so that they show
        # the state the tests ran in rather than the state after cleanup.
        try:
            await self._requirement_runner.release_all()
        finally:
            for device in self.fuchsia_devices:
                await self._power_on_aux_devices_if_unreachable(device)

    async def ensure(self, *reqs: requirements.Requirement) -> None:
        """Satisfies requirements imperatively, e.g. from a test method.

        Already satisfied requirements are skipped. Requirements satisfied this
        way are released in `teardown_class`.

        Args:
            *reqs: Requirements to satisfy.

        Raises:
            errors.FatalDeviceError: If a requirement raises one.
            signals.TestSignal: If a requirement raises a Mobly signal.
            signals.TestError: If a requirement cannot be satisfied.
        """
        await self._satisfy_requirements(list(reqs))

    def invalidate_requirement(
        self, target: requirements.RequirementTarget
    ) -> None:
        """Marks satisfied requirements as unsatisfied.

        Use this after a test undoes a requirement's state. Class-scoped
        requirements are satisfied again in the next `setup_test`, and
        test-scoped ones before the next test that declares them.

        Args:
            target: Requirement instance, class, key/class name string, or
                predicate.
        """
        self._requirement_runner.invalidate(target)

    def requirement_value(self, target: requirements.RequirementTarget) -> Any:
        """Returns the value returned by a satisfied requirement's `ensure()`.

        Args:
            target: Requirement instance, class, key/class name string, or
                predicate. If several satisfied requirements match, see
                `requirements.RequirementRunner.value()` for which one wins.

        Returns:
            The value returned by the matching requirement's `ensure()`.

        Raises:
            KeyError: If no matching requirement is currently satisfied.
        """
        return self._requirement_runner.value(target)

    def _capture_requirement_failure_diagnostics(
        self, req: requirements.Requirement
    ) -> None:
        """Best-effort screenshot and logcat dump across devices on failure."""
        if not getattr(self, "fuchsia_devices", None):
            return
        safe_key = re.sub(r"[^A-Za-z0-9_.-]+", "_", req.key).strip("_")
        if len(safe_key) > _MAX_REQUIREMENT_DIAGNOSTIC_KEY_LEN:
            key_hash = hashlib.sha256(req.key.encode()).hexdigest()[:8]
            stem = safe_key[: _MAX_REQUIREMENT_DIAGNOSTIC_KEY_LEN - 9].rstrip(
                "_"
            )
            safe_key = f"{stem}_{key_hash}" if stem else key_hash
        for device in self.fuchsia_devices:
            prefix = f"requirement_{safe_key}_failed_{device.device_name}"
            try:
                screenshot_path = self.screenshot_file_path(prefix)
            except RuntimeError as err:
                _LOGGER.warning(
                    "Skipping requirement failure diagnostics: %s", err
                )
                return
            self._capture_device_screenshot(
                device, screenshot_path, context=req.key
            )
            if isinstance(device, android_device.AndroidDevice):
                logcat_path = self.timestamped_output_file_path(
                    f"{prefix}_logcat", "txt"
                )
                self._capture_android_logcat_dump(
                    device, logcat_path, context=req.key
                )

    async def _satisfy_requirements(
        self, reqs: list[requirements.Requirement]
    ) -> None:
        """Satisfies requirements, invalidating them on device boot."""
        if not reqs:
            return
        for device in self.fuchsia_devices:
            if id(device) in self._requirement_hooked_devices:
                continue
            self._requirement_hooked_devices.add(id(device))
            invalidate = self._requirement_runner.invalidate_volatile
            device.register_for_on_device_boot(invalidate)
            if isinstance(device, android_device.AndroidDevice):
                try:
                    session = device.android_session
                except (errors.NotSupportedError, errors.NotEnabledError) as e:
                    # E.g. ADB is disabled. Device boots still invalidate.
                    _LOGGER.debug(
                        "Not invalidating requirements on Android session "
                        "changes of %s: %s",
                        device.device_name,
                        e,
                    )
                else:
                    session.register_session_change_callback(invalidate)
        await self._requirement_runner.satisfy(reqs)

    async def _power_on_aux_devices_if_unreachable(
        self, device: fuchsia_device.FuchsiaDevice
    ) -> None:
        """Power on the device's power switch outlet and USB power hub port
        if, and only if, the device is not reachable from the host.

        Power commands are deliberately skipped for reachable devices: the
        lab PDUs are single threaded and shared across host controllers, so
        every redundant `power_on()` adds contention that makes concurrent
        power commands from other tests fail with "load is not in idle state"
        (see b/576068519).

        Args:
            device: FuchsiaDevice object.
        """
        switch = device.power_switch
        hub = device.usb.power_hub
        if switch is None and hub is None:
            return

        # Host-side check only; does not touch any auxiliary device.
        try:
            device.ffx.check_connection(timeout=_DEVICE_REACHABLE_TIMEOUT_SEC)
            _LOGGER.debug(
                "%s is reachable, skipping power on of auxiliary devices.",
                device.device_name,
            )
            return
        except errors.HoneydewError as err:
            _LOGGER.warning(
                "%s is not reachable (%s), powering on its auxiliary devices...",
                device.device_name,
                err,
            )

        if switch is not None:
            try:
                switch.power_on()
            except errors.HoneydewError as err:
                # Covers both `PowerSwitchError` (via `AuxiliaryDeviceError`)
                # and `HoneydewTimeoutError` from `host_shell.run()`.
                _LOGGER.warning(
                    "Failed to power on power switch for %s with error: %s",
                    device.device_name,
                    err,
                )
        if hub is not None:
            try:
                hub.power_on()
            except errors.HoneydewError as err:
                # Covers both `UsbPowerHubError` (via `AuxiliaryDeviceError`)
                # and `HoneydewTimeoutError` from `host_shell.run()`.
                _LOGGER.warning(
                    "Failed to power on USB power hub for %s with error: %s",
                    device.device_name,
                    err,
                )

    async def on_fail(self, record: TestResultRecord) -> None:
        """on_fail is called once when a test case fails.

        It does the following things:
            * Aborts all remaining tests if the failure was caused by a
              FatalDeviceError.
            * Collects a screenshot and a logcat dump of all the Android
              devices, plus a UI dumpsys if the failure looks like an unknown
              UI state, and stores them under test case directory if
              `android_diagnostics_on` test param is set to
              "teardown_test_on_fail".
            * Takes snapshot of all the fuchsia devices and stores it under
              test case directory if `snapshot_on` test param is set to
              "on_fail"
            * Collects an adb bugreport from all the Android devices and stores
              it under test case directory if `adb_bugreport_on` test param is
              set to "teardown_test_on_fail".
        """
        self._any_test_failed = True

        if record.termination_signal is not None and isinstance(
            record.termination_signal.exception, errors.FatalDeviceError
        ):
            _LOGGER.error(
                "Aborting all remaining tests due to fatal device error: %s",
                record.termination_signal.exception,
            )
            raise signals.TestAbortAll(
                "Aborting all remaining tests due to fatal device error: "
                f"{record.termination_signal.exception}"
            )

        # Collected first, so that the screenshot is as close as possible to
        # the UI state at the time of the failure.
        if (
            self.android_diagnostics_on
            == AndroidDiagnosticsOn.TEARDOWN_TEST_ON_FAIL
        ):
            self._collect_android_diagnostics(record)

        if self.snapshot_on == SnapshotOn.TEARDOWN_TEST_ON_FAIL:
            await self._collect_snapshot(directory=self.test_case_path)

        if self.adb_bugreport_on == AdbBugreportOn.TEARDOWN_TEST_ON_FAIL:
            await self._collect_adb_bugreports(directory=self.test_case_path)

    def class_artifact_path(self, file_name: str = "") -> pathlib.Path:
        """Returns `file_name` in the directory in which `teardown_class()`
        saves artifacts, or the directory itself, creating it.

        For artifacts of the whole test class, rather than of the current test
        case (`output_file_path()`).
        """
        class_dir = pathlib.Path(self._teardown_class_artifacts)
        class_dir.mkdir(parents=True, exist_ok=True)
        return class_dir / file_name

    def output_dir(self) -> pathlib.Path:
        if getattr(self, "test_case_path", None):
            return pathlib.Path(self.test_case_path)
        elif getattr(self, "log_path", None):
            return pathlib.Path(self.log_path)
        else:
            raise RuntimeError(
                "Neither self.test_case_path nor self.log_path exist: Has setup_class or setup_test been called yet?"
            )

    def output_file_path(self, file_name: str) -> pathlib.Path:
        return self.output_dir().joinpath(file_name)

    @classmethod
    def suite_description(cls, test_suite: str) -> metrics.SuiteDescription:
        """Describes this test class in metrics docs."""
        return metrics.SuiteDescription(
            test_suite=test_suite,
            test_class=cls.__name__,
            doc=inspect.getdoc(cls) or "",
            code_path=inspect.getfile(cls),
            line_no=inspect.getsourcelines(cls)[1],
        )

    def timestamped_output_file_path(self, name: str, ext: str) -> pathlib.Path:
        """Returns the path of a timestamped artifact file in `output_dir()`.

        The file is named "<HH-MM-SS>_<name>.<ext>" in local time, so that the
        artifacts of a test case sort in the order they were collected. For
        example, `name="logcat_dut"` and `ext="txt"` give
        "<output_dir>/12-34-56_logcat_dut.txt".

        Args:
            name: Base name of the file: a single path component, without
                directories or the extension.
            ext: File extension, without the leading dot.

        Returns:
            Path of the file.

        Raises:
            ValueError: If `name` contains a path separator.
        """
        # The time is prepended to `name`, so a `name` with directories would
        # give a timestamped directory instead of a timestamped file.
        if os.sep in name:
            raise ValueError(f"name must not contain '{os.sep}': {name}")
        return self.output_file_path(f"{self._local_time_str()}_{name}.{ext}")

    def screenshot_file_path(self, screenshot_name: str) -> pathlib.Path:
        """Returns the path of a timestamped PNG screenshot file.

        Args:
            screenshot_name: Name of the screenshot, without directories.

        Returns:
            Path of the screenshot file.

        Raises:
            ValueError: If `screenshot_name` contains a path separator.
        """
        return self.timestamped_output_file_path(screenshot_name, "png")

    def take_screenshot(
        self, name: str, standardize: bool = False
    ) -> screenshot_types.ScreenshotImage:
        """Takes a screenshot of `self.dut` and saves it in `output_dir()`.

        An all black screenshot is only logged as a warning, since it may be
        expected, e.g. if the display is off.

        Args:
            name: Name of the screenshot, without directories. The file is
                named by `screenshot_file_path()`.
            standardize: Whether to standardize the image even if the DUT's
                `standardize_screenshots` doesn't ask for it.

        Returns:
            The screenshot.

        Raises:
            errors.HoneydewError: If taking the screenshot fails.
            OSError: If saving the screenshot fails.
            ValueError: If `name` contains a path separator, or if the image
                can't be decoded or encoded.
        """
        path = self.screenshot_file_path(name)
        screenshot = self.dut.screenshot.take(
            standardize=standardize
            or getattr(self.dut, "standardize_screenshots", False)
        )
        if screenshot.is_black():
            _LOGGER.warning(
                "Screenshot %s is all black, which may be expected.", name
            )
        _LOGGER.info("Saving screenshot to %s", path)
        path.parent.mkdir(parents=True, exist_ok=True)
        screenshot.save(str(path))
        return screenshot

    def _local_time_str(self) -> str:
        return time.strftime("%H-%M-%S", time.localtime())

    async def on_pass(self, record: TestResultRecord) -> None:
        pass

    async def on_skip(self, record: TestResultRecord) -> None:
        pass

    async def _collect_snapshot(self, directory: str) -> None:
        """Collects snapshots for all the FuchsiaDevice objects and stores them
        in the directory specified.

        Args:
            directory: Absolute path on the host where snapshot file need to be
                saved.
        """
        if not hasattr(self, "fuchsia_devices"):
            return

        _LOGGER.info(
            "Collecting snapshots of all the FuchsiaDevice objects in '%s'...",
            self.snapshot_on.value,
        )
        for fx_device in self.fuchsia_devices:
            try:
                await fx_device.snapshot(directory=directory)
            except errors.FIDL_ERRORS + (
                RuntimeError,
                OSError,
                errors.HoneydewError,
            ) as err:
                # Errors raised by `FuchsiaDevice.snapshot()` on failure to
                # talk to the device (`RuntimeError` is raised by the native
                # Fuchsia-Controller bindings for internal errors), and
                # `OSError` on failure to save the snapshot file.
                _LOGGER.exception(
                    "Unable to take snapshot of %s. Failed with error: %s",
                    fx_device.device_name,
                    err,
                )

    async def _collect_adb_bugreports(self, directory: str) -> None:
        """Collects an adb bugreport from all the Android devices in
        `fuchsia_devices` and stores them in the directory specified.

        The bugreports are collected concurrently, each in a thread, since
        `adb bugreport` takes several minutes and would otherwise block the
        event loop. Devices that are not honeydew `AndroidDevice`s are
        skipped, as are devices whose ADB connection does not respond within
        `_ADB_BUGREPORT_CHECK_TIMEOUT_SECS`, since `adb bugreport` has no
        timeout of its own.

        Args:
            directory: Absolute path on the host where the bugreport files need
                to be saved.
        """
        if not hasattr(self, "fuchsia_devices"):
            return

        android_devices: list[android_device.AndroidDevice] = [
            fx_device
            for fx_device in self.fuchsia_devices
            if isinstance(fx_device, android_device.AndroidDevice)
        ]
        if not android_devices:
            return
        _LOGGER.info(
            "Collecting adb bugreports of all the Android devices in '%s'...",
            self.adb_bugreport_on.value,
        )
        await asyncio.gather(
            *(
                self._collect_adb_bugreport(fx_device, directory)
                for fx_device in android_devices
            )
        )

    async def _collect_adb_bugreport(
        self, fx_device: android_device.AndroidDevice, directory: str
    ) -> None:
        """Collects an adb bugreport from an Android device, best-effort.

        Args:
            fx_device: Android device to collect the bugreport from.
            directory: Absolute path on the host where the bugreport file
                needs to be saved.
        """
        try:
            # Run on the event loop thread: ADB recovery (e.g. on first access
            # of `fx_device.adb`) can run a health check, which needs the main
            # thread for its time limit.
            fx_device.adb.check_connection(
                timeout=_ADB_BUGREPORT_CHECK_TIMEOUT_SECS, attempts=1
            )
            diagnostics = fx_device.diagnostics
            # `save_bugreport()` runs a single ADB command attempt, without
            # ADB recovery, so it can run in a thread.
            await asyncio.to_thread(
                diagnostics.save_bugreport, directory=directory
            )
        except (OSError, errors.HoneydewError) as err:
            _LOGGER.exception(
                "Unable to collect adb bugreport of %s. Failed with error: %s",
                fx_device.device_name,
                err,
            )

    def _collect_android_diagnostics(self, record: TestResultRecord) -> None:
        """Collects diagnostics from all the Android devices in
        `fuchsia_devices` and stores them in `output_dir()`.

        For each device, collects a screenshot and a logcat dump. Also collects
        a UI dumpsys when the failure was caused by an unknown UI state, or when
        the screenshot is all black. Devices that are not honeydew
        `AndroidDevice`s are skipped. The logcat dump and UI dumpsys are also
        skipped for a device whose ADB connection does not respond within
        `_ANDROID_DIAGNOSTICS_ADB_CHECK_TIMEOUT_SECS`, and each command runs
        with `_ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS` and `attempts=1` so
        hung services or ADB recovery retries cannot stall or mutate device
        state before snapshot collection.

        Args:
            record: Record of the failed test case.
        """
        if not hasattr(self, "fuchsia_devices"):
            return

        unknown_ui_state: bool = _is_unknown_ui_state_failure(record)
        for fx_device in self.fuchsia_devices:
            if not isinstance(fx_device, android_device.AndroidDevice):
                continue
            _LOGGER.info(
                "Collecting Android diagnostics of %s...", fx_device.device_name
            )
            black_screen: bool = self._save_failure_screenshot(fx_device)
            logcat_path: pathlib.Path = self.timestamped_output_file_path(
                f"logcat_{fx_device.device_name}", "txt"
            )
            if not self._capture_android_logcat_dump(fx_device, logcat_path):
                continue
            if not (unknown_ui_state or black_screen):
                continue
            try:
                fx_device.diagnostics.run_ui_dumpsys(
                    directory=self.output_file_path(
                        f"{self._local_time_str()}_ui_dumpsys_"
                        f"{fx_device.device_name}"
                    ),
                    timeout=_ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS,
                    attempts=1,
                )
            except (OSError, errors.HoneydewError) as err:
                _LOGGER.exception(
                    "Unable to capture UI dumpsys of %s. Failed with error: %s",
                    fx_device.device_name,
                    err,
                )

    def _capture_android_logcat_dump(
        self,
        fx_device: android_device.AndroidDevice,
        logcat_path: pathlib.Path,
        *,
        context: str | None = None,
    ) -> bool:
        """Checks ADB reachability and saves a logcat dump, best-effort.

        Args:
            fx_device: Android device to capture the logcat dump from.
            logcat_path: Destination logcat file path.
            context: Optional failure context label for log messages.

        Returns:
            True if ADB was reachable and a logcat dump was attempted, False if
            ADB is unavailable or unresponsive.

        Raises:
            errors.FatalDeviceError: If a fatal device error occurs.
        """
        try:
            fx_device.adb.check_connection(
                timeout=_ANDROID_DIAGNOSTICS_ADB_CHECK_TIMEOUT_SECS,
                attempts=1,
            )
        except (errors.NotSupportedError, errors.NotEnabledError) as err:
            _LOGGER.debug(
                "Skipping the logcat dump of %s (ADB disabled/unsupported): %s",
                fx_device.device_name,
                err,
            )
            return False
        except errors.FatalDeviceError:
            raise
        except errors.HoneydewError as err:
            _LOGGER.warning(
                "Skipping the logcat dump%s of %s, since its ADB connection "
                "is not responding: %s",
                f" for {context}" if context else " and UI dumpsys",
                fx_device.device_name,
                err,
            )
            return False
        try:
            logcat_path.parent.mkdir(parents=True, exist_ok=True)
            fx_device.diagnostics.save_logcat_dump(
                directory=logcat_path.parent,
                file=logcat_path.name,
                timeout=_ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS,
                attempts=1,
            )
        except errors.FatalDeviceError:
            raise
        except (OSError, errors.HoneydewError) as err:
            _LOGGER.exception(
                "Unable to save logcat dump of %s%s. Failed with error: %s",
                fx_device.device_name,
                f" for {context}" if context else "",
                err,
            )
        return True

    def _capture_device_screenshot(
        self,
        fx_device: fuchsia_device.FuchsiaDevice,
        screenshot_path: pathlib.Path,
        *,
        context: str | None = None,
    ) -> bool:
        """Captures and saves a screenshot of a Fuchsia device, best-effort.

        Args:
            fx_device: Device to take the screenshot of.
            screenshot_path: Destination PNG path.
            context: Optional failure context label for log messages.

        Returns:
            True if the screenshot was taken and is all black, False otherwise.

        Raises:
            errors.FatalDeviceError: If a fatal device error occurs.
        """
        # Skip immediately if RCS is unreachable; bound the screenshot command
        # itself in case the compositor is wedged.
        try:
            fx_device.ffx.check_connection(
                timeout=_DEVICE_REACHABLE_TIMEOUT_SEC
            )
        except errors.FatalDeviceError:
            raise
        except errors.HoneydewError as err:
            _LOGGER.warning(
                "Skipping the screenshot of %s%s, since it is not responding: %s",
                fx_device.device_name,
                f" for {context}" if context else "",
                err,
            )
            return False
        try:
            screenshot = fx_device.screenshot.take(
                timeout=_ANDROID_DIAGNOSTICS_COMMAND_TIMEOUT_SECS
            )
            # teardown_test() removes the test case directory if it is empty.
            screenshot_path.parent.mkdir(parents=True, exist_ok=True)
            screenshot.save(str(screenshot_path))
        except errors.FatalDeviceError:
            raise
        except errors.FIDL_ERRORS + (
            errors.HoneydewError,
            OSError,
            RuntimeError,
            ValueError,
        ) as err:
            # `ValueError` is raised on failure to decode or encode the image.
            _LOGGER.exception(
                "Unable to save screenshot of %s%s. Failed with error: %s",
                fx_device.device_name,
                f" for {context}" if context else "",
                err,
            )
            return False

        black_screen: bool = screenshot.is_black()
        if black_screen:
            _LOGGER.warning(
                "Screenshot of %s at the time of the failure is all black.",
                fx_device.device_name,
            )
        return black_screen

    def _save_failure_screenshot(
        self, fx_device: android_device.AndroidDevice
    ) -> bool:
        """Saves a screenshot of an Android device on test failure.

        Args:
            fx_device: Android device to take the screenshot of.

        Returns:
            True if the screenshot was taken and is all black, False otherwise.

        Raises:
            errors.FatalDeviceError: If a fatal device error occurs.
        """
        screenshot_path: pathlib.Path = self.screenshot_file_path(
            f"failure_{fx_device.device_name}"
        )
        return self._capture_device_screenshot(fx_device, screenshot_path)

    def _get_controller_configs(
        self, controller_type: str
    ) -> list[dict[str, object]]:
        for (
            controller_name,
            controller_configs,
        ) in self.controller_configs.items():
            if controller_name == controller_type:
                return typing.cast(list[dict[str, object]], controller_configs)
        return []

    def _get_device_config(
        self, controller_type: str, identifier_key: str, identifier_value: str
    ) -> dict[str, object]:
        for controller_config in self._get_controller_configs(controller_type):
            if controller_config[identifier_key] == identifier_value:
                _LOGGER.info(
                    "Device configuration associated with %s is %s",
                    identifier_value,
                    controller_config,
                )
                return controller_config
        return {}

    def _get_device_config_value(
        self,
        key: str,
        identifier_key: str,
        identifier_value: str,
        controller_type: str = "FuchsiaDevice",
    ) -> Any | None:
        config: dict[str, Any] = self._get_device_config(
            controller_type=controller_type,
            identifier_key=identifier_key,
            identifier_value=identifier_value,
        )

        return config.get(key) if config else None

    async def _health_check_and_recover(self) -> None:
        """Ensure all FuchsiaDevice objects are healthy and if unhealthy perform
        a power_cycle in an attempt to recover.
        """
        _LOGGER.info(
            "Performing health checks on all the FuchsiaDevice objects..."
        )

        for fx_device in self.fuchsia_devices:
            try:
                fx_device.health_check()
            except errors.HealthCheckError as err:
                self._devices_not_healthy = True
                _LOGGER.warning(
                    "Health check on %s failed with error '%s', will try to recover the device",
                    fx_device.device_name,
                    err,
                )
                await self._recover_device(fx_device)

        _LOGGER.info(
            "Successfully performed health checks and/or recoveries on all the "
            "FuchsiaDevice objects..."
        )

    async def _recover_device(
        self, fx_device: fuchsia_device.FuchsiaDevice
    ) -> None:
        """Try to recover the fuchsia device by power cycling it if the test has
        access to a power switch.

        Args:
            fx_device: FuchsiaDevice object
        """
        try:
            await fx_device.power_cycle()
        except errors.NotSupportedError as err:
            _LOGGER.warning(
                "Unable to power cycle %s as power switch is not configured.",
                fx_device.device_name,
            )
            raise errors.FatalDeviceError(
                f"{fx_device.device_name} is unhealthy and unable to recover it"
            ) from err
        except errors.HoneydewError as err:
            _LOGGER.warning(
                "Power cycling %s failed with error '%s'.",
                fx_device.device_name,
                err,
            )
            raise errors.FatalDeviceError(
                f"{fx_device.device_name} is unhealthy and failed to recover it"
            ) from err

    async def _log_message_to_devices(
        self, message: str, level: custom_types.LEVEL
    ) -> None:
        """Log message in all the Fuchsia devices.

        Args:
            message: Message that need to logged.
            level: Log message level.
        """
        for fx_device in self.fuchsia_devices:
            try:
                await fx_device.log_message_to_device(message, level)
            except errors.FIDL_ERRORS + (
                RuntimeError,
                errors.HoneydewError,
            ) as err:
                # Errors raised by `FuchsiaDevice.log_message_to_device()` on
                # failure to talk to the device. `RuntimeError` is raised by the
                # native Fuchsia-Controller bindings for internal errors.
                _LOGGER.exception(
                    "Unable to log message '%s' on '%s'. Failed with error: %s",
                    message,
                    fx_device.device_name,
                    err,
                )

    def _process_metric_user_params(self) -> None:
        _LOGGER.info(
            "user_params associated with the test: %s", self.user_params
        )

        try:
            if "snapshot_on" in self.user_params:
                self.snapshot_on = SnapshotOn(
                    self.user_params["snapshot_on"].lower()
                )
            if "adb_bugreport_on" in self.user_params:
                self.adb_bugreport_on = AdbBugreportOn(
                    self.user_params["adb_bugreport_on"].lower()
                )
            if "android_diagnostics_on" in self.user_params:
                self.android_diagnostics_on = AndroidDiagnosticsOn(
                    self.user_params["android_diagnostics_on"].lower()
                )
        except ValueError as e:
            raise signals.TestAbortClass("invalid metric user_param") from e

        skip_entries: frozenset[str] = frozenset()
        if requirements.SKIP_REQUIREMENTS_PARAM in self.user_params:
            try:
                skip_entries = requirements.parse_skip_requirements(
                    self.user_params[requirements.SKIP_REQUIREMENTS_PARAM]
                )
            except ValueError as e:
                raise signals.TestAbortClass(
                    f"invalid {requirements.SKIP_REQUIREMENTS_PARAM} user_param"
                ) from e
        self.skip_requirements = skip_entries
        self._requirement_runner.set_skip_requirements(skip_entries)
