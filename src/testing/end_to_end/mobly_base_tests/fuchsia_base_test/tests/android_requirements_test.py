# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for fuchsia_base_test.android_requirements."""

import dataclasses
import pathlib
import unittest
from datetime import timedelta
from typing import Any
from unittest import mock

import fuchsia_base_test
from fuchsia_base_test import android_requirements, requirements
from honeydew import errors
from honeydew.affordances.android_idle import android_idle
from honeydew.affordances.android_package import android_package
from honeydew.affordances.android_package import errors as package_errors
from honeydew.affordances.android_settings import android_settings
from honeydew.affordances.android_settings import errors as settings_errors
from honeydew.affordances.ui_navigation import ui_navigation
from honeydew.device_classes import android_device
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.adb import adb as adb_transport
from honeydew.transports.adb import errors as adb_errors

_PACKAGE = "com.example.app"


class AndroidRequirementsTest(unittest.IsolatedAsyncioTestCase):
    """Tests for the generic Android requirements."""

    def setUp(self) -> None:
        super().setUp()
        self.dut = mock.create_autospec(
            android_device.AndroidDevice, instance=True, spec_set=True
        )
        self.dut.adb = mock.create_autospec(
            adb_transport.Adb, instance=True, spec_set=True
        )
        self.dut.adb.verify_root.return_value = False
        self.dut.android_idle = mock.create_autospec(
            android_idle.AndroidIdle, instance=True, spec_set=True
        )
        self.dut.android_package = mock.create_autospec(
            android_package.AndroidPackage, instance=True, spec_set=True
        )
        self.dut.android_settings = mock.create_autospec(
            android_settings.AndroidSettings, instance=True, spec_set=True
        )
        self.dut.ui_navigation = mock.create_autospec(
            ui_navigation.UiNavigation, instance=True, spec_set=True
        )
        self.test: Any = mock.create_autospec(
            fuchsia_base_test.FuchsiaBaseTest, instance=True
        )
        self.test.dut = self.dut
        self.test.user_params = {"app_apk": "/path/to/app.apk"}

    async def test_requires_android_dut(self) -> None:
        self.test.dut = mock.create_autospec(
            fuchsia_device.FuchsiaDevice, instance=True, spec_set=True
        )
        with self.assertRaisesRegex(errors.NotSupportedError, "AndroidDevice"):
            await android_requirements.IdleScreen().ensure(self.test)

    async def test_boot_complete_idles_by_default(self) -> None:
        req = android_requirements.BootComplete()
        self.assertEqual(req.key, "BootComplete(False, None)")
        self.assertEqual(req.scope, requirements.Scope.CLASS)
        self.assertFalse(req.survives_reboot)
        await req.ensure(self.test)
        self.dut.wait_for_online.assert_awaited_once_with()
        self.dut.android_idle.idle_after_boot.assert_awaited_once_with(None)
        self.dut.on_device_boot.assert_not_called()

    async def test_boot_complete_passes_idle_duration(self) -> None:
        req = android_requirements.BootComplete(
            idle_duration=timedelta(seconds=5)
        )
        self.assertNotEqual(req, android_requirements.BootComplete())
        await req.ensure(self.test)
        self.dut.wait_for_online.assert_awaited_once_with()
        self.dut.android_idle.idle_after_boot.assert_awaited_once_with(
            timedelta(seconds=5)
        )

    async def test_boot_complete_skip_idle_after_boot(self) -> None:
        req = android_requirements.BootComplete(skip_idle_after_boot=True)
        self.assertEqual(req.key, "BootComplete(True, None)")
        await req.ensure(self.test)
        self.dut.wait_for_online.assert_awaited_once_with()
        self.dut.android_idle.idle_after_boot.assert_not_called()

    async def test_boot_complete_skip_idle_requires_enabled_adb(self) -> None:
        def _make_failing_adb_dut(err: Exception) -> Any:
            class _FailingAdbDut(mock.NonCallableMagicMock):
                @property
                def adb(self) -> adb_transport.Adb:
                    raise err

            return _FailingAdbDut(spec_set=android_device.AndroidDevice)

        for exc in (
            errors.NotEnabledError("ADB disabled"),
            errors.NotSupportedError("ADB not supported"),
        ):
            dut: Any = _make_failing_adb_dut(exc)
            dut.wait_for_online = mock.AsyncMock()
            self.test.dut = dut
            with (
                self.subTest(exc=type(exc).__name__),
                self.assertRaises(type(exc)),
            ):
                await android_requirements.BootComplete(
                    skip_idle_after_boot=True
                ).ensure(self.test)

    async def test_idle_screen(self) -> None:
        req = android_requirements.IdleScreen()
        self.assertEqual(req.scope, requirements.Scope.TEST)
        self.assertFalse(req.survives_reboot)
        await req.ensure(self.test)
        self.dut.ui_navigation.return_to_idle_screen.assert_called_once_with()

    async def test_stay_awake(self) -> None:
        req = android_requirements.StayAwake()
        self.assertEqual(req.scope, requirements.Scope.CLASS)
        self.assertFalse(req.survives_reboot)
        await req.ensure(self.test)
        self.dut.android_settings.enable_stay_on_while_plugged_in.assert_called_once_with()

    async def test_rooted(self) -> None:
        req = android_requirements.Rooted()
        self.assertEqual(req.scope, requirements.Scope.TEST)
        self.assertFalse(req.survives_reboot)
        self.assertEqual(req, android_requirements.Rooted())
        self.assertEqual(req.key, "Rooted()")
        self.dut.adb.verify_root.return_value = False
        await req.ensure(self.test)
        self.dut.adb.root.assert_called_once_with(
            timeout=android_requirements._ROOT_TIMEOUT_SECS
        )
        self.dut.adb.verify_root.return_value = True
        # Checked again before the next test, without rooting again.
        await req.ensure(self.test)
        self.dut.adb.root.assert_called_once_with(
            timeout=android_requirements._ROOT_TIMEOUT_SECS
        )
        await req.release(self.test)
        self.dut.adb.unroot.assert_called_once_with(
            timeout=android_requirements._ROOT_TIMEOUT_SECS
        )

        # A second release does not unroot again.
        await req.release(self.test)
        self.dut.adb.unroot.assert_called_once_with(
            timeout=android_requirements._ROOT_TIMEOUT_SECS
        )

    async def test_rooted_keeps_root_it_did_not_enable(self) -> None:
        req = android_requirements.Rooted()
        self.dut.adb.verify_root.return_value = True
        await req.ensure(self.test)
        self.dut.adb.root.assert_not_called()
        await req.release(self.test)
        self.dut.adb.unroot.assert_not_called()

    async def test_rooted_release_skips_unroot_if_no_longer_root(
        self,
    ) -> None:
        req = android_requirements.Rooted()
        await req.ensure(self.test)
        self.dut.adb.root.assert_called_once_with(
            timeout=android_requirements._ROOT_TIMEOUT_SECS
        )
        # E.g. a reboot unrooted ADB.
        self.dut.adb.verify_root.return_value = False
        await req.release(self.test)
        self.dut.adb.unroot.assert_not_called()

    async def test_rooted_release_preserves_state_on_error_for_retry(
        self,
    ) -> None:
        req = android_requirements.Rooted()
        await req.ensure(self.test)
        self.dut.adb.verify_root.return_value = True
        self.dut.adb.unroot.side_effect = [
            adb_errors.AdbTimeoutError("t"),
            None,
        ]
        with self.assertRaises(adb_errors.AdbTimeoutError):
            await req.release(self.test)
        await req.release(self.test)
        await req.release(self.test)
        self.assertEqual(self.dut.adb.unroot.call_count, 2)

    async def test_rooted_ensure_error_unroots_only_if_device_became_root(
        self,
    ) -> None:
        req = android_requirements.Rooted()
        self.dut.adb.root.side_effect = adb_errors.AdbTimeoutError("t")
        with self.assertRaises(adb_errors.AdbTimeoutError):
            await req.ensure(self.test)
        # ADB was not rooted, so release() does not unroot.
        await req.release(self.test)
        self.dut.adb.unroot.assert_not_called()

        # If adb.root() rooted the device before failing a post-root hook,
        # release() unroots it.
        self.dut.adb.verify_root.side_effect = [False, True]
        with self.assertRaises(adb_errors.AdbTimeoutError):
            await req.ensure(self.test)
        await req.release(self.test)
        self.dut.adb.unroot.assert_called_once_with(
            timeout=android_requirements._ROOT_TIMEOUT_SECS
        )

    async def test_rooted_shares_per_test_state_across_instances(
        self,
    ) -> None:
        req1, req2 = (
            android_requirements.Rooted(),
            android_requirements.Rooted(),
        )
        self.dut.adb.verify_root.return_value = True
        await req1.ensure(self.test)
        # Reboot/unroot between tests, then a second Rooted() instance re-roots.
        self.dut.adb.verify_root.return_value = False
        await req2.ensure(self.test)
        # Releasing the first instance still unroots because state is keyed by `test`.
        self.dut.adb.verify_root.return_value = True
        await req1.release(self.test)
        self.dut.adb.unroot.assert_called_once_with(
            timeout=android_requirements._ROOT_TIMEOUT_SECS
        )

    async def test_no_heads_up_notifications_restores_setting(self) -> None:
        setting = android_settings.HEADS_UP_NOTIFICATIONS_ENABLED
        get = mock.call.get_global_setting(setting)
        disable = mock.call.disable_heads_up_notifications()
        teardown_kwargs = {
            "timeout": android_requirements._TEARDOWN_COMMAND_TIMEOUT_SECS,
            "attempts": 1,
        }
        for previous, restore in (
            (
                "1",
                mock.call.put_global_setting(setting, "1", **teardown_kwargs),
            ),
            (
                "0",
                mock.call.put_global_setting(setting, "0", **teardown_kwargs),
            ),
            (None, mock.call.delete_global_setting(setting, **teardown_kwargs)),
        ):
            with self.subTest(previous=previous):
                self.dut.android_settings.reset_mock()
                self.dut.android_settings.get_global_setting.return_value = (
                    previous
                )
                req = android_requirements.NoHeadsUpNotifications()
                self.assertEqual(req.scope, requirements.Scope.CLASS)
                self.assertTrue(req.survives_reboot)
                self.assertEqual(
                    req, android_requirements.NoHeadsUpNotifications()
                )
                self.assertEqual(req.key, "NoHeadsUpNotifications()")

                await req.ensure(self.test)
                # Satisfying it again keeps the value from before the first
                # ensure().
                self.dut.android_settings.get_global_setting.return_value = "0"
                await req.ensure(self.test)
                await req.release(self.test)
                # A second release does not restore it again.
                await req.release(self.test)

                self.assertSequenceEqual(
                    self.dut.android_settings.mock_calls,
                    (get, disable, disable, restore),
                )

    async def test_no_heads_up_notifications_release_without_ensure(
        self,
    ) -> None:
        await android_requirements.NoHeadsUpNotifications().release(self.test)
        self.dut.android_settings.assert_not_called()

    async def test_no_heads_up_notifications_exception_safety(self) -> None:
        req = android_requirements.NoHeadsUpNotifications()
        self.dut.android_settings.get_global_setting.side_effect = [
            settings_errors.AndroidSettingsError("get failed"),
            "1",
            "0",
        ]
        with self.assertRaises(settings_errors.AndroidSettingsError):
            await req.ensure(self.test)
        # If reading failed before saving state, release() is a no-op.
        await req.release(self.test)
        self.dut.android_settings.put_global_setting.assert_not_called()
        self.dut.android_settings.delete_global_setting.assert_not_called()

        self.dut.android_settings.disable_heads_up_notifications.side_effect = [
            settings_errors.AndroidSettingsError("put failed"),
            None,
        ]
        with self.assertRaises(settings_errors.AndroidSettingsError):
            await req.ensure(self.test)

        # Even if the failed disable took effect on-device, retrying ensure()
        # does not re-read and overwrite the saved original value ("1").
        await req.ensure(self.test)
        self.assertEqual(
            self.dut.android_settings.get_global_setting.call_count, 2
        )

        self.dut.android_settings.put_global_setting.side_effect = [
            adb_errors.AdbTimeoutError("restore failed"),
            None,
        ]
        with self.assertRaises(adb_errors.AdbTimeoutError):
            await req.release(self.test)
        await req.release(self.test)
        await req.release(self.test)
        self.assertEqual(
            self.dut.android_settings.put_global_setting.call_count, 2
        )
        self.dut.android_settings.put_global_setting.assert_called_with(
            android_settings.HEADS_UP_NOTIFICATIONS_ENABLED,
            "1",
            timeout=android_requirements._TEARDOWN_COMMAND_TIMEOUT_SECS,
            attempts=1,
        )

    async def test_permissions(self) -> None:
        perms = ("android.permission.CAMERA", "android.permission.RECORD_AUDIO")
        req = android_requirements.Permissions(_PACKAGE, perms)
        from_list = android_requirements.Permissions(_PACKAGE, list(perms))
        self.assertEqual(req.scope, requirements.Scope.CLASS)
        self.assertTrue(req.survives_reboot)
        self.assertEqual(req, android_requirements.Permissions(_PACKAGE, perms))
        self.assertEqual(req, from_list)
        self.assertEqual(req.key, from_list.key)
        self.assertEqual(hash(req), hash(from_list))
        self.assertEqual(req.key, f"Permissions({_PACKAGE!r}, {perms!r})")
        hash(req)
        await req.ensure(self.test)
        self.dut.android_package.grant_permissions.assert_called_once_with(
            _PACKAGE, perms
        )
        with self.assertRaises(TypeError):
            android_requirements.Permissions(
                _PACKAGE, "android.permission.CAMERA"
            )
        with self.assertRaises(TypeError):
            android_requirements.Permissions(
                _PACKAGE,
                # Deliberately invalid, to test validation.
                # pyrefly: ignore[bad-argument-type]
                b"android.permission.CAMERA",
            )

    async def test_installed_apk_from_user_param(self) -> None:
        req = android_requirements.InstalledApk("app_apk", _PACKAGE)
        self.assertEqual(req.scope, requirements.Scope.CLASS)
        self.assertEqual(
            req.key, f"InstalledApk('app_apk', {_PACKAGE!r}, None)"
        )
        self.assertTrue(req.survives_reboot)
        await req.ensure(self.test)
        self.dut.android_package.install_apk.assert_called_once_with(
            "/path/to/app.apk"
        )
        await req.release(self.test)
        self.dut.android_package.uninstall_package.assert_called_once_with(
            _PACKAGE,
            timeout=android_requirements._TEARDOWN_COMMAND_TIMEOUT_SECS,
            attempts=1,
        )

    async def test_installed_apk_missing_file_raises_config_error(self) -> None:
        missing_err = package_errors.AndroidPackageError("missing apk")
        missing_err.__cause__ = FileNotFoundError("no such file")
        self.dut.android_package.install_apk.side_effect = missing_err
        with self.assertRaises(errors.ConfigError):
            await android_requirements.InstalledApk(
                apk_path="/nonexistent.apk"
            ).ensure(self.test)

        install_err = package_errors.AndroidPackageError("install failed")
        self.dut.android_package.install_apk.side_effect = install_err
        with self.assertRaises(package_errors.AndroidPackageError) as cm:
            await android_requirements.InstalledApk(
                apk_path="/path/to/app.apk"
            ).ensure(self.test)
        self.assertIs(cm.exception, install_err)
        self.assertNotIsInstance(cm.exception, errors.ConfigError)

    async def test_installed_apk_path_resolution(self) -> None:
        self.test.user_params = {"apks": ["/path/to/first.apk"], "empty": ""}
        cases = (
            (android_requirements.InstalledApk("apks"), "/path/to/first.apk"),
            (
                android_requirements.InstalledApk(apk_path="/path/to/app.apk"),
                "/path/to/app.apk",
            ),
            (
                android_requirements.InstalledApk(
                    "unknown_key", apk_path="/path/to/fallback.apk"
                ),
                "/path/to/fallback.apk",
            ),
            (
                android_requirements.InstalledApk(
                    apk_path=pathlib.Path("/path/to/path_obj.apk")
                ),
                "/path/to/path_obj.apk",
            ),
            (
                android_requirements.InstalledApk(
                    "apks", apk_path="/path/to/fallback.apk"
                ),
                "/path/to/first.apk",
            ),
        )
        for req, path in cases:
            with self.subTest(req=req):
                self.dut.android_package.install_apk.reset_mock()
                await req.ensure(self.test)
                self.dut.android_package.install_apk.assert_called_once_with(
                    path
                )
                # Without a package, release does not uninstall anything.
                await req.release(self.test)
                self.dut.android_package.uninstall_package.assert_not_called()

        with self.assertRaisesRegex(errors.ConfigError, "Empty APK path"):
            await android_requirements.InstalledApk("empty").ensure(self.test)
        for empty_list in ([""], [" "], [None], ()):
            with self.subTest(empty_list=empty_list):
                self.test.user_params = {"apks": empty_list}
                with self.assertRaisesRegex(
                    errors.ConfigError, "Empty APK path"
                ):
                    await android_requirements.InstalledApk("apks").ensure(
                        self.test
                    )
        with self.assertRaisesRegex(errors.ConfigError, "Missing APK path"):
            await android_requirements.InstalledApk("unknown_key").ensure(
                self.test
            )
        self.test.user_params = None
        await android_requirements.InstalledApk(
            apk_path="/path/to/when_none.apk"
        ).ensure(self.test)
        self.dut.android_package.install_apk.assert_called_with(
            "/path/to/when_none.apk"
        )
        with self.assertRaisesRegex(ValueError, "at least one"):
            android_requirements.InstalledApk()
        for empty_apk_path in ("", " "):
            with self.subTest(apk_path=empty_apk_path):
                with self.assertRaisesRegex(ValueError, "at least one"):
                    android_requirements.InstalledApk(apk_path=empty_apk_path)
        with self.assertRaisesRegex(ValueError, "empty"):
            android_requirements.InstalledApk("", apk_path="/path/to/app.apk")
        with self.assertRaisesRegex(ValueError, "empty"):
            android_requirements.InstalledApk(" ", apk_path=" ")

    def test_installed_apk_key_includes_fallback_apk_path(self) -> None:
        from_kw = android_requirements.InstalledApk(apk_path="/path/to/app.apk")
        self.assertEqual(
            from_kw.key,
            "InstalledApk(None, None, '/path/to/app.apk')",
        )
        with_fallback = android_requirements.InstalledApk(
            "app_apk", _PACKAGE, apk_path="/path/to/a.apk"
        )
        self.assertEqual(
            with_fallback.key,
            f"InstalledApk('app_apk', {_PACKAGE!r}, '/path/to/a.apk')",
        )
        other_fallback = android_requirements.InstalledApk(
            "app_apk", _PACKAGE, apk_path="/path/to/b.apk"
        )
        self.assertNotEqual(with_fallback.key, other_fallback.key)
        self.assertNotEqual(with_fallback, other_fallback)
        self.assertNotEqual(
            with_fallback.key,
            android_requirements.InstalledApk("app_apk", _PACKAGE).key,
        )

    async def test_pristine_package_grants_permissions_again(self) -> None:
        runner = requirements.RequirementRunner(self.test)
        self.test.invalidate_requirement.side_effect = runner.invalidate
        self.test.user_params = dict[str, str]()
        perms = android_requirements.Permissions(
            _PACKAGE, ("android.permission.CAMERA",)
        )
        other_perms = android_requirements.Permissions(
            "com.other.app", ("android.permission.CAMERA",)
        )
        await runner.satisfy((perms, other_perms))

        await runner.satisfy((android_requirements.PristinePackage(_PACKAGE),))

        grant = mock.call.grant_permissions(
            _PACKAGE, ("android.permission.CAMERA",)
        )
        other_grant = mock.call.grant_permissions(
            "com.other.app", ("android.permission.CAMERA",)
        )
        self.assertSequenceEqual(
            self.dut.android_package.mock_calls,
            (
                grant,
                other_grant,
                mock.call.force_stop(_PACKAGE, timeout=None, attempts=None),
                mock.call.clear_package_data(
                    _PACKAGE, timeout=None, attempts=None
                ),
                grant,
            ),
        )

    async def test_pristine_package(self) -> None:
        req = android_requirements.PristinePackage(_PACKAGE)
        self.assertEqual(req.scope, requirements.Scope.TEST)
        self.assertTrue(req.survives_reboot)
        self.assertEqual(
            req,
            android_requirements.PristinePackage(
                _PACKAGE, scope=requirements.Scope.CLASS
            ),
        )
        with self.assertRaises(dataclasses.FrozenInstanceError):
            # Deliberately mutating frozen dataclass, to test immutability.
            # pyrefly: ignore[read-only]
            req.package = "other"

        await req.ensure(self.test)
        await req.release(self.test)
        package = self.dut.android_package
        self.assertSequenceEqual(
            package.mock_calls,
            (
                mock.call.force_stop(_PACKAGE, timeout=None, attempts=None),
                mock.call.clear_package_data(
                    _PACKAGE, timeout=None, attempts=None
                ),
                mock.call.force_stop(
                    _PACKAGE,
                    timeout=android_requirements._TEARDOWN_COMMAND_TIMEOUT_SECS,
                    attempts=1,
                ),
                mock.call.clear_package_data(
                    _PACKAGE,
                    timeout=android_requirements._TEARDOWN_COMMAND_TIMEOUT_SECS,
                    attempts=1,
                ),
            ),
        )
        # Only `ensure()` invalidates `Permissions` for `req.package`.
        self.test.invalidate_requirement.assert_called_once()
        predicate = self.test.invalidate_requirement.call_args.args[0]
        self.assertTrue(callable(predicate))
        self.assertTrue(
            predicate(android_requirements.Permissions(_PACKAGE, ("p",)))
        )
        self.assertFalse(
            predicate(android_requirements.Permissions("com.other.app", ("p",)))
        )
        self.assertFalse(predicate(android_requirements.BootComplete()))


if __name__ == "__main__":
    unittest.main()
