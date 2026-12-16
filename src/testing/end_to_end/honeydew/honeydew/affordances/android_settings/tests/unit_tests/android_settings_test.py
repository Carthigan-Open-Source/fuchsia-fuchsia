# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.affordances.android_settings.android_settings.py."""

import unittest
from typing import Any
from unittest import mock

from honeydew import errors
from honeydew.affordances.android_settings import android_settings
from honeydew.affordances.android_settings import errors as settings_errors
from honeydew.transports.adb import adb as adb_transport
from honeydew.transports.adb import errors as adb_errors

_SETTING = "some_setting"


class AndroidSettingsTests(unittest.TestCase):
    """Unit tests for AndroidSettings."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_adb: Any = mock.create_autospec(
            adb_transport.Adb, instance=True, spec_set=True
        )
        self.mock_adb.run.return_value = ""
        self.settings = android_settings.AndroidSettings(
            device_name="fuchsia-emulator", adb=self.mock_adb
        )

    def test_verify_supported_called_in_init(self) -> None:
        """Verifies that __init__ calls verify_supported() and delegates to adb."""
        self.mock_adb.verify_supported.assert_called_once_with()
        with mock.patch.object(
            android_settings.AndroidSettings,
            "verify_supported",
            autospec=True,
            spec_set=True,
        ) as mock_verify_supported:
            android_settings.AndroidSettings(
                device_name="fuchsia-emulator", adb=self.mock_adb
            )
        mock_verify_supported.assert_called_once()

    def test_verify_supported_not_supported(self) -> None:
        """Verifies __init__ propagates NotSupportedError from adb."""
        self.mock_adb.verify_supported.side_effect = errors.NotSupportedError(
            "adb not supported"
        )
        with self.assertRaises(errors.NotSupportedError):
            android_settings.AndroidSettings(
                device_name="fuchsia-emulator", adb=self.mock_adb
            )

    def test_get_global_setting(self) -> None:
        """Verifies get_global_setting() runs `settings get global`."""
        self.mock_adb.run.return_value = "1\n"
        self.assertEqual(self.settings.get_global_setting(_SETTING), "1")
        self.mock_adb.run.assert_called_once_with(
            ["shell", "settings", "get", "global", _SETTING],
            timeout=None,
            attempts=None,
        )

    def test_get_global_setting_not_set(self) -> None:
        """Verifies get_global_setting() returns None for an unset setting."""
        self.mock_adb.run.return_value = "null\n"
        self.assertIsNone(self.settings.get_global_setting(_SETTING))

    def test_get_global_setting_strips_adb_daemon_banners(self) -> None:
        """Verifies get_global_setting() ignores ADB daemon banners only."""
        self.mock_adb.run.return_value = (
            "* daemon not running; starting now at tcp:5037\n"
            "* daemon started successfully\n"
            "1\n"
        )
        self.assertEqual(self.settings.get_global_setting(_SETTING), "1")

        self.mock_adb.run.return_value = "* daemon started successfully\nnull\n"
        self.assertIsNone(self.settings.get_global_setting(_SETTING))

        self.mock_adb.run.return_value = (
            "* daemon started successfully\n*#*#4636#*#*\n"
        )
        self.assertEqual(
            self.settings.get_global_setting(_SETTING), "*#*#4636#*#*"
        )

    def test_put_global_setting(self) -> None:
        """Verifies put_global_setting() runs `settings put global`."""
        self.settings.put_global_setting(
            _SETTING, "value", timeout=5.0, attempts=1
        )
        self.mock_adb.run.assert_called_once_with(
            ["shell", "settings", "put", "global", _SETTING, "value"],
            timeout=5.0,
            attempts=1,
        )

    def test_put_global_setting_quotes_shell_arguments(self) -> None:
        """Verifies put_global_setting() quotes empty and multi-word values."""
        for value, expected_arg in (("", "''"), ("a b", "'a b'")):
            with self.subTest(value=value):
                self.mock_adb.run.reset_mock()
                self.settings.put_global_setting(_SETTING, value)
                self.mock_adb.run.assert_called_once_with(
                    [
                        "shell",
                        "settings",
                        "put",
                        "global",
                        _SETTING,
                        expected_arg,
                    ],
                    timeout=None,
                    attempts=None,
                )

    def test_delete_global_setting(self) -> None:
        """Verifies delete_global_setting() runs `settings delete global`."""
        self.settings.delete_global_setting(_SETTING)
        self.mock_adb.run.assert_called_once_with(
            ["shell", "settings", "delete", "global", _SETTING],
            timeout=None,
            attempts=None,
        )

    def test_setting_helpers(self) -> None:
        """Verifies setting helpers forward expected settings and options."""
        helpers = (
            (
                self.settings.enable_stay_on_while_plugged_in,
                "stay_on_while_plugged_in",
                "7",
            ),
            (
                self.settings.disable_stay_on_while_plugged_in,
                "stay_on_while_plugged_in",
                "0",
            ),
            (
                self.settings.enable_heads_up_notifications,
                "heads_up_notifications_enabled",
                "1",
            ),
            (
                self.settings.disable_heads_up_notifications,
                "heads_up_notifications_enabled",
                "0",
            ),
        )
        for method, setting, value in helpers:
            with self.subTest(method=method.__name__, args="default"):
                self.mock_adb.run.reset_mock()
                method()
                self.mock_adb.run.assert_called_once_with(
                    ["shell", "settings", "put", "global", setting, value],
                    timeout=None,
                    attempts=None,
                )
            with self.subTest(method=method.__name__, args="explicit"):
                self.mock_adb.run.reset_mock()
                method(timeout=10.0, attempts=1)
                self.mock_adb.run.assert_called_once_with(
                    ["shell", "settings", "put", "global", setting, value],
                    timeout=10.0,
                    attempts=1,
                )

    def test_empty_setting_name_raises_value_error(self) -> None:
        """Verifies get/put/delete_global_setting reject empty setting names."""
        for bad_name in ("", "   "):
            for call in (
                lambda n=bad_name: self.settings.get_global_setting(n),
                lambda n=bad_name: self.settings.put_global_setting(n, "1"),
                lambda n=bad_name: self.settings.delete_global_setting(n),
            ):
                with self.subTest(bad_name=bad_name, call=call):
                    with self.assertRaises(ValueError):
                        call()
        self.mock_adb.run.assert_not_called()

    def test_errors_are_wrapped(self) -> None:
        """Verifies ADB command errors are raised as AndroidSettingsError."""
        self.mock_adb.run.side_effect = adb_errors.AdbCommandError("failed")
        for call in (
            lambda: self.settings.get_global_setting(_SETTING),
            lambda: self.settings.put_global_setting(_SETTING, "1"),
            lambda: self.settings.delete_global_setting(_SETTING),
            self.settings.enable_stay_on_while_plugged_in,
            self.settings.disable_stay_on_while_plugged_in,
            self.settings.enable_heads_up_notifications,
            self.settings.disable_heads_up_notifications,
        ):
            with self.subTest(call=call):
                with self.assertRaisesRegex(
                    settings_errors.AndroidSettingsError, "failed"
                ):
                    call()

    def test_service_error_output_raises(self) -> None:
        """Verifies service and ADB failure outputs exited 0 raise AndroidSettingsError."""
        for output in (
            "* failed to start daemon\n",
            "Can't find service: settings\n",
            "* daemon started successfully\nFailure calling service settings: failed\n",
            "cmd: Can't find service: settings\n",
            "* daemon started successfully\ncmd: Failure calling service settings: failed\n",
            "cmd: Unable to get default service manager!\n",
        ):
            self.mock_adb.run.return_value = output
            for call in (
                lambda: self.settings.get_global_setting(_SETTING),
                lambda: self.settings.put_global_setting(_SETTING, "1"),
                lambda: self.settings.delete_global_setting(_SETTING),
            ):
                with self.subTest(output=output, call=call):
                    with self.assertRaises(
                        settings_errors.AndroidSettingsError
                    ):
                        call()

    def test_connection_and_capability_errors_propagate(self) -> None:
        """Verifies connection and non-ADB errors are not wrapped."""
        for err in (
            adb_errors.AdbConnectionError("offline"),
            adb_errors.AdbUnauthorizedError("unauthorized"),
            errors.NotSupportedError("unsupported"),
        ):
            with self.subTest(err=type(err).__name__):
                self.mock_adb.run.side_effect = err
                with self.assertRaises(type(err)):
                    self.settings.get_global_setting(_SETTING)


if __name__ == "__main__":
    unittest.main()
