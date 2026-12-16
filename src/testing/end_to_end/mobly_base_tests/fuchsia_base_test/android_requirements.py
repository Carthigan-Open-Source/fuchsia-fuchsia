# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Generic Android requirements for tests using FuchsiaBaseTest.

These requirements need the DUT (`test.dut`) to be a honeydew
`AndroidDevice`, e.g. an Android-on-Fuchsia (Starnix) device. They fail with a
clear error otherwise.

Example:

    @requires(
        BootComplete(),
        StayAwake(),
        InstalledApk("app_apk", "com.example.app"),
        Permissions("com.example.app", ["android.permission.CAMERA"]),
        IdleScreen(),
    )
    class MyTest(fuchsia_base_test.FuchsiaBaseTest):
        ...
"""

import dataclasses
import os
import pathlib
import weakref
from collections.abc import Sequence
from datetime import timedelta

import fuchsia_base_test
from fuchsia_base_test.requirements import Requirement, Scope
from honeydew import errors
from honeydew.affordances.android_settings import android_settings
from honeydew.device_classes import android_device
from honeydew.transports.adb import adb as adb_transport

# Timeout for restarting adbd with `adb.root()` / `adb.unroot()`.
_ROOT_TIMEOUT_SECS = adb_transport.DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS

# Timeout for ADB cleanup commands run during teardown (`release()`).
_TEARDOWN_COMMAND_TIMEOUT_SECS = 15.0

# Per-test-run tracking of whether `Rooted.ensure()` attempted to restart ADB as
# root, tracked in a WeakSet so separate `Scope.TEST` instances share cleanup
# state while frozen `Requirement` instances remain immutable.
_ROOTED_BY_TEST: weakref.WeakSet[
    fuchsia_base_test.FuchsiaBaseTest
] = weakref.WeakSet()

# Per-test-run tracking of the prior `heads_up_notifications_enabled` setting,
# keyed by `test` so captured values are isolated per test class run.
_PREVIOUS_HEADS_UP_BY_TEST: weakref.WeakKeyDictionary[
    fuchsia_base_test.FuchsiaBaseTest, str | None
] = weakref.WeakKeyDictionary()


def android_dut(
    test: fuchsia_base_test.FuchsiaBaseTest,
) -> android_device.AndroidDevice:
    """Returns `test.dut` as an `AndroidDevice`.

    Args:
        test: The test whose DUT is returned.

    Returns:
        The test's DUT as an `AndroidDevice`.

    Raises:
        errors.NotSupportedError: If the DUT is not an `AndroidDevice`.
    """
    dut = test.dut
    if not isinstance(dut, android_device.AndroidDevice):
        raise errors.NotSupportedError(
            "This requirement needs the DUT to be a honeydew AndroidDevice, "
            f"got {type(dut).__name__}"
        )
    return dut


@dataclasses.dataclass(frozen=True)
class BootComplete(Requirement):
    """Waits for Android to boot, then idles so post-boot load settles.

    Use `BootComplete()` to wait for boot and idle, or
    `BootComplete(skip_idle_after_boot=True)` to only wait for boot.

    Attributes:
        skip_idle_after_boot: Whether to skip the post-boot idle. Defaults to
            False (idle).
        idle_duration: How long to idle after boot. Defaults to the device's
            after-boot duration. Time already idled since boot is skipped.
    """

    skip_idle_after_boot: bool = False
    idle_duration: timedelta | None = None
    survives_reboot: bool = dataclasses.field(
        default=False, repr=False, compare=False, kw_only=True
    )

    async def ensure(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Waits for the Android DUT to come online and optionally idle.

        Args:
            test: The test whose DUT must finish booting.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`
                or ADB is not supported.
            errors.NotEnabledError: If ADB is disabled.
            errors.HoneydewError: If waiting for boot or idling fails.
        """
        dut = android_dut(test)
        await dut.wait_for_online()
        if not self.skip_idle_after_boot:
            await dut.android_idle.idle_after_boot(self.idle_duration)
        else:
            # `wait_for_online()` ignores disabled/unsupported ADB, so probe
            # `dut.adb` here to fail consistently with the default path.
            _ = dut.adb


@dataclasses.dataclass(frozen=True)
class IdleScreen(Requirement):
    """Sends the device to the idle (home) screen before each test.

    Delegates to `ui_navigation.return_to_idle_screen()`, which fires the
    Android `HOME` intent without waking the screen, dismissing blocking
    dialogs, or waiting for/verifying the launcher workspace (unlike
    `wait_for_idle_screen()`, which requires product-specific launcher metadata).
    """

    scope: Scope = dataclasses.field(
        default=Scope.TEST, repr=False, compare=False, kw_only=True
    )
    survives_reboot: bool = dataclasses.field(
        default=False, repr=False, compare=False, kw_only=True
    )

    async def ensure(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Sends the `HOME` intent to return the DUT UI to the home screen.

        Args:
            test: The test whose DUT UI should return to the home screen.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If navigating to the idle screen fails.
        """
        android_dut(test).ui_navigation.return_to_idle_screen()


@dataclasses.dataclass(frozen=True)
class StayAwake(Requirement):
    """Keeps the display awake while the device is plugged in.

    Not restored on release: honeydew's `AndroidDevice` already turns this on
    after every boot (unless `configure_on_boot` is False), so it is the
    device's normal state for tests.
    """

    survives_reboot: bool = dataclasses.field(
        default=False, repr=False, compare=False, kw_only=True
    )

    async def ensure(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Configures Android to stay awake while plugged in.

        Args:
            test: The test whose DUT display should stay awake.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If configuring the setting fails.
        """
        android_dut(test).android_settings.enable_stay_on_while_plugged_in()


@dataclasses.dataclass(frozen=True)
class Rooted(Requirement):
    """Runs ADB with root privileges.

    Checked before each test, but ADB is only restarted as root when it is
    not running as root already (e.g. after a reboot). On release, ADB is
    unrooted only if this requirement rooted it and it still runs as root, so
    that a device whose ADB was already root keeps running as root.
    """

    scope: Scope = dataclasses.field(
        default=Scope.TEST, repr=False, compare=False, kw_only=True
    )
    survives_reboot: bool = dataclasses.field(
        default=False, repr=False, compare=False, kw_only=True
    )

    async def ensure(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Ensures ADB is running with root privileges.

        Args:
            test: The test requiring root ADB access.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If accessing ADB or verifying/restarting ADB
                as root fails.
        """
        adb = android_dut(test).adb
        # `adb.root()` restarts adbd and re-runs the host transport hooks even
        # when adbd already runs as root, so skip it then. Mark before calling
        # `adb.root()` so `release()` still unroots if a post-root hook fails.
        if not adb.verify_root():
            _ROOTED_BY_TEST.add(test)
            adb.root(timeout=_ROOT_TIMEOUT_SECS)

    async def release(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Restores non-root ADB if this requirement restarted `adbd` as root.

        Args:
            test: The test releasing root ADB access.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If accessing ADB or verifying/unrooting ADB
                fails.
        """
        if test in _ROOTED_BY_TEST:
            adb = android_dut(test).adb
            # Skip it if e.g. a reboot already unrooted ADB, since `unroot()`
            # restarts adbd even then.
            if adb.verify_root():
                adb.unroot(timeout=_ROOT_TIMEOUT_SECS)
            _ROOTED_BY_TEST.discard(test)


@dataclasses.dataclass(frozen=True)
class NoHeadsUpNotifications(Requirement):
    """Disables heads-up notifications, restoring the setting on release.

    The setting's value before the first `ensure()` is restored, including
    deleting it if it was not set.
    """

    async def ensure(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Disables heads-up notifications after saving the initial value.

        Args:
            test: The test requiring heads-up notifications to be disabled.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If reading or updating the global setting
                fails.
        """
        settings = android_dut(test).android_settings
        if test not in _PREVIOUS_HEADS_UP_BY_TEST:
            _PREVIOUS_HEADS_UP_BY_TEST[test] = settings.get_global_setting(
                android_settings.HEADS_UP_NOTIFICATIONS_ENABLED
            )
        settings.disable_heads_up_notifications()

    async def release(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Restores the prior heads-up notifications setting, if captured.

        Args:
            test: The test restoring the global setting.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If restoring or deleting the setting fails.
        """
        if test not in _PREVIOUS_HEADS_UP_BY_TEST:
            return
        previous_value = _PREVIOUS_HEADS_UP_BY_TEST[test]
        settings = android_dut(test).android_settings
        if previous_value is None:
            settings.delete_global_setting(
                android_settings.HEADS_UP_NOTIFICATIONS_ENABLED,
                timeout=_TEARDOWN_COMMAND_TIMEOUT_SECS,
                attempts=1,
            )
        else:
            settings.put_global_setting(
                android_settings.HEADS_UP_NOTIFICATIONS_ENABLED,
                previous_value,
                timeout=_TEARDOWN_COMMAND_TIMEOUT_SECS,
                attempts=1,
            )
        _PREVIOUS_HEADS_UP_BY_TEST.pop(test, None)


@dataclasses.dataclass(frozen=True)
class Permissions(Requirement):
    """Grants runtime permissions to an Android package.

    Attributes:
        package: Name of the package.
        permissions: Runtime permissions to grant.
    """

    package: str
    permissions: Sequence[str]

    def __post_init__(self) -> None:
        if isinstance(self.permissions, (str, bytes)):
            raise TypeError(
                "permissions must be a sequence of strings, not a single str/bytes"
            )
        # Keep the requirement hashable and its key stable.
        object.__setattr__(self, "permissions", tuple(self.permissions))

    async def ensure(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Grants the configured runtime permissions to `package`.

        Args:
            test: The test requiring runtime permissions.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If granting permissions fails.
        """
        android_dut(test).android_package.grant_permissions(
            self.package, self.permissions
        )


@dataclasses.dataclass(frozen=True)
class InstalledApk(Requirement):
    """Installs an APK, optionally uninstalling its package on release.

    Attributes:
        apk_param_key: Mobly user param key holding the host path of the APK (a
            string or a non-empty list whose first item is used).
        package: Package name of the APK. If set, the package is uninstalled
            on release.
        apk_path: Host path of the APK, used when `apk_param_key` is unset or
            absent from `test.user_params`.
    """

    apk_param_key: str | None = None
    package: str | None = None
    apk_path: pathlib.Path | str | None = dataclasses.field(
        default=None, kw_only=True
    )

    def __post_init__(self) -> None:
        if isinstance(self.apk_path, os.PathLike):
            object.__setattr__(self, "apk_path", os.fspath(self.apk_path))
        has_param_key = self.apk_param_key is not None and bool(
            self.apk_param_key.strip()
        )
        if self.apk_param_key is not None and not has_param_key:
            raise ValueError(
                "InstalledApk apk_param_key must not be empty or whitespace-only"
            )
        has_apk_path = self.apk_path is not None and bool(
            str(self.apk_path).strip()
        )
        if not has_param_key and not has_apk_path:
            raise ValueError(
                "InstalledApk requires at least one of apk_param_key or apk_path"
            )

    def _resolve_apk_path(self, test: fuchsia_base_test.FuchsiaBaseTest) -> str:
        """Resolves the host APK path from `user_params` or requirement fields.

        Args:
            test: The test whose `user_params` are inspected.

        Returns:
            Resolved non-empty host path string to the APK.

        Raises:
            errors.ConfigError: If the configured `user_params` entry is empty
                or no APK path can be resolved.
        """
        user_params = test.user_params or {}
        if self.apk_param_key and self.apk_param_key in user_params:
            val = user_params[self.apk_param_key]
            if isinstance(val, (list, tuple)) and val:
                val = val[0]
            if isinstance(val, str) and val.strip():
                return val.strip()
            raise errors.ConfigError(
                f"Empty APK path for user_params[{self.apk_param_key!r}]"
            )
        if self.apk_path and str(self.apk_path).strip():
            return str(self.apk_path).strip()
        raise errors.ConfigError(
            f"Missing APK path for user_params key {self.apk_param_key!r}"
        )

    async def ensure(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Installs the resolved APK on the DUT.

        Args:
            test: The test requiring the APK.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.ConfigError: If the APK path cannot be resolved, is empty,
                or does not exist on the host.
            errors.HoneydewError: If APK installation fails.
        """
        try:
            android_dut(test).android_package.install_apk(
                self._resolve_apk_path(test)
            )
        except errors.HoneydewError as err:
            if isinstance(err.__cause__, FileNotFoundError):
                raise errors.ConfigError(str(err)) from err
            raise

    async def release(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Uninstalls `package` if one was provided.

        Args:
            test: The test releasing the installed APK.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If uninstalling the package fails.
        """
        if self.package:
            android_dut(test).android_package.uninstall_package(
                self.package,
                timeout=_TEARDOWN_COMMAND_TIMEOUT_SECS,
                attempts=1,
            )


@dataclasses.dataclass(frozen=True)
class PristinePackage(Requirement):
    """Force-stops a package and clears its data before each test.

    The package is also reset on release. Clearing a package's data also
    revokes its runtime permissions, so before each test this invalidates
    satisfied `Permissions` requirements for `package`, which are then
    granted again before the test.

    Attributes:
        package: Name of the package.
    """

    package: str
    scope: Scope = dataclasses.field(
        default=Scope.TEST, repr=False, compare=False, kw_only=True
    )

    async def ensure(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Resets `package` data and invalidates its cached `Permissions`.

        Args:
            test: The test requiring a pristine package state.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If stopping or clearing the package fails.
        """
        self._reset(test)
        # `pm clear` revokes the package's runtime permissions.
        test.invalidate_requirement(
            lambda r: isinstance(r, Permissions) and r.package == self.package
        )

    async def release(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Force-stops and clears `package` data on teardown.

        Args:
            test: The test releasing the package.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If stopping or clearing the package fails.
        """
        # Nothing is satisfied again after release, so there is no need to
        # invalidate `Permissions` here.
        self._reset(test, timeout=_TEARDOWN_COMMAND_TIMEOUT_SECS, attempts=1)

    def _reset(
        self,
        test: fuchsia_base_test.FuchsiaBaseTest,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Force-stops and clears `package` data.

        Args:
            test: The test whose package is reset.
            timeout: Optional timeout in seconds for each ADB command.
            attempts: Optional maximum number of attempts for each ADB command.

        Raises:
            errors.NotSupportedError: If `test.dut` is not an `AndroidDevice`.
            errors.HoneydewError: If stopping or clearing the package fails.
        """
        package_affordance = android_dut(test).android_package
        package_affordance.force_stop(
            self.package, timeout=timeout, attempts=attempts
        )
        package_affordance.clear_package_data(
            self.package, timeout=timeout, attempts=attempts
        )
