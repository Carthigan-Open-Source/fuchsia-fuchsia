# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""AndroidSettings affordance implementation using ADB."""

import shlex
from collections.abc import Sequence

from honeydew.affordances import affordance
from honeydew.affordances.android_settings import errors as settings_errors
from honeydew.transports.adb import adb as adb_transport
from honeydew.transports.adb import errors as adb_errors

# What `settings get` prints for a setting that is not set.
_UNSET_SETTING = "null"
_ADB_BANNER_PREFIXES = ("* daemon ",)
_SETTINGS_ERROR_PREFIXES = (
    "* failed ",
    "Can't find service:",
    "Failure calling service ",
    "cmd: Can't find service:",
    "cmd: Failure calling service ",
    "cmd: Unable to get default service manager!",
)

STAY_ON_WHILE_PLUGGED_IN = "stay_on_while_plugged_in"
HEADS_UP_NOTIFICATIONS_ENABLED = "heads_up_notifications_enabled"

# Bitmask for Settings.Global.STAY_ON_WHILE_PLUGGED_IN:
# BATTERY_PLUGGED_AC (1) | BATTERY_PLUGGED_USB (2) | BATTERY_PLUGGED_WIRELESS (4).
STAY_ON_WHILE_PLUGGED_IN_ALL = "7"


def _validate_setting_name(name: str) -> None:
    """Validates that a global setting name is non-empty."""
    if not name.strip():
        raise ValueError("Setting name must not be empty or whitespace-only.")


class AndroidSettings(affordance.Affordance):
    """AndroidSettings affordance implementation using ADB.

    Reads and changes Android settings (`adb shell settings`) on an Android
    (Starnix) device.

    Args:
        device_name: Device name returned by `ffx target list`.
        adb: ADB transport.
    """

    def __init__(self, device_name: str, adb: adb_transport.Adb) -> None:
        self._device_name: str = device_name
        self._adb: adb_transport.Adb = adb

        self.verify_supported()

    def verify_supported(self) -> None:
        """Verifies that AndroidSettings affordance is supported by the device.

        Raises:
            NotSupportedError: If affordance is not supported.
        """
        self._adb.verify_supported()

    def _run_settings(
        self,
        args: Sequence[str],
        timeout: float | None,
        attempts: int | None,
    ) -> str:
        try:
            raw = self._adb.run(
                ["shell", "settings", *(shlex.quote(arg) for arg in args)],
                timeout=timeout,
                attempts=attempts,
            )
        except adb_errors.AdbConnectionError:
            raise
        except adb_errors.AdbError as e:
            raise settings_errors.AndroidSettingsError(
                f"Failed to run `settings {' '.join(args)}` on "
                f"{self._device_name}: {e}"
            ) from e
        lines = tuple(
            stripped
            for line in raw.splitlines()
            if (stripped := line.strip())
            and not stripped.startswith(_ADB_BANNER_PREFIXES)
        )
        if any(line.startswith(_SETTINGS_ERROR_PREFIXES) for line in lines):
            raise settings_errors.AndroidSettingsError(
                f"Failed to run `settings {' '.join(args)}` on "
                f"{self._device_name}: {' '.join(lines)}"
            )
        return "\n".join(lines)

    def get_global_setting(
        self,
        name: str,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> str | None:
        """Returns the value of an Android global setting.

        Args:
            name: Non-empty name of the global setting.
            timeout: Timeout in seconds of each ADB command attempt. Defaults
                to no timeout.
            attempts: Number of ADB command attempts. Defaults to the ADB
                transport's default.

        Returns:
            The value of the setting, or None if it is not set.

        Raises:
            ValueError: If `name` is empty or whitespace-only.
            adb_errors.AdbConnectionError: If connecting to the device over ADB
                fails.
            AndroidSettingsError: If reading the setting fails.
        """
        _validate_setting_name(name)
        value = self._run_settings(
            ("get", "global", name), timeout=timeout, attempts=attempts
        )
        return None if value == _UNSET_SETTING else value

    def put_global_setting(
        self,
        name: str,
        value: str,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Sets an Android global setting.

        Args:
            name: Non-empty name of the global setting.
            value: Value to set.
            timeout: Timeout in seconds of each ADB command attempt. Defaults
                to no timeout.
            attempts: Number of ADB command attempts. Defaults to the ADB
                transport's default.

        Raises:
            ValueError: If `name` is empty or whitespace-only.
            adb_errors.AdbConnectionError: If connecting to the device over ADB
                fails.
            AndroidSettingsError: If setting the setting fails.
        """
        _validate_setting_name(name)
        self._run_settings(
            ("put", "global", name, value), timeout=timeout, attempts=attempts
        )

    def delete_global_setting(
        self,
        name: str,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Deletes an Android global setting, so that it is not set.

        Args:
            name: Non-empty name of the global setting.
            timeout: Timeout in seconds of each ADB command attempt. Defaults
                to no timeout.
            attempts: Number of ADB command attempts. Defaults to the ADB
                transport's default.

        Raises:
            ValueError: If `name` is empty or whitespace-only.
            adb_errors.AdbConnectionError: If connecting to the device over ADB
                fails.
            AndroidSettingsError: If deleting the setting fails.
        """
        _validate_setting_name(name)
        self._run_settings(
            ("delete", "global", name), timeout=timeout, attempts=attempts
        )

    def enable_stay_on_while_plugged_in(
        self,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Keeps the screen on while the device is plugged in.

        The screen stays on while the device is charging from any power source
        (AC, USB or wireless).

        Args:
            timeout: Timeout in seconds of each ADB command attempt. Defaults
                to no timeout.
            attempts: Number of ADB command attempts. Defaults to the ADB
                transport's default.

        Raises:
            adb_errors.AdbConnectionError: If connecting to the device over ADB
                fails.
            AndroidSettingsError: If the setting could not be applied.
        """
        self.put_global_setting(
            STAY_ON_WHILE_PLUGGED_IN,
            STAY_ON_WHILE_PLUGGED_IN_ALL,
            timeout=timeout,
            attempts=attempts,
        )

    def disable_stay_on_while_plugged_in(
        self,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Lets the screen turn off as usual while the device is plugged in.

        Args:
            timeout: Timeout in seconds of each ADB command attempt. Defaults
                to no timeout.
            attempts: Number of ADB command attempts. Defaults to the ADB
                transport's default.

        Raises:
            adb_errors.AdbConnectionError: If connecting to the device over ADB
                fails.
            AndroidSettingsError: If the setting could not be applied.
        """
        self.put_global_setting(
            STAY_ON_WHILE_PLUGGED_IN,
            "0",
            timeout=timeout,
            attempts=attempts,
        )

    def enable_heads_up_notifications(
        self,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Enables heads-up notifications.

        Args:
            timeout: Timeout in seconds of each ADB command attempt. Defaults
                to no timeout.
            attempts: Number of ADB command attempts. Defaults to the ADB
                transport's default.

        Raises:
            adb_errors.AdbConnectionError: If connecting to the device over ADB
                fails.
            AndroidSettingsError: If the setting could not be applied.
        """
        self.put_global_setting(
            HEADS_UP_NOTIFICATIONS_ENABLED,
            "1",
            timeout=timeout,
            attempts=attempts,
        )

    def disable_heads_up_notifications(
        self,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Disables heads-up notifications.

        Heads-up notifications pop up over the current app and can cover UI
        elements, so callers may disable them while interacting with the screen.

        Args:
            timeout: Timeout in seconds of each ADB command attempt. Defaults
                to no timeout.
            attempts: Number of ADB command attempts. Defaults to the ADB
                transport's default.

        Raises:
            adb_errors.AdbConnectionError: If connecting to the device over ADB
                fails.
            AndroidSettingsError: If the setting could not be applied.
        """
        self.put_global_setting(
            HEADS_UP_NOTIFICATIONS_ENABLED,
            "0",
            timeout=timeout,
            attempts=attempts,
        )
