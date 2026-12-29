# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly test for AndroidSettings affordance."""

import contextlib
import typing
from collections.abc import Iterator

import fuchsia_base_test
from honeydew.affordances.android_settings import android_settings
from honeydew.device_classes import android_device
from mobly import asserts, test_runner


class AndroidSettingsAffordanceTests(fuchsia_base_test.FuchsiaBaseTest):
    """AndroidSettings affordance tests.

    Each test restores the settings it changes.
    """

    async def setup_class(self) -> None:
        """setup_class is called once before running tests."""
        await super().setup_class()
        asserts.assert_is_instance(self.dut, android_device.AndroidDevice)
        self.settings: android_settings.AndroidSettings = typing.cast(
            android_device.AndroidDevice, self.dut
        ).android_settings
        asserts.assert_is_instance(
            self.settings, android_settings.AndroidSettings
        )

    @contextlib.contextmanager
    def _restore(self, name: str) -> Iterator[None]:
        previous = self.settings.get_global_setting(name)
        try:
            yield
        finally:
            if previous is None:
                self.settings.delete_global_setting(name)
            else:
                self.settings.put_global_setting(name, previous)

    def test_verify_supported(self) -> None:
        """Test case for AndroidSettings.verify_supported()."""
        self.settings.verify_supported()

    def test_put_get_and_delete_global_setting(self) -> None:
        """Test case for put_global_setting(), get_global_setting() and
        delete_global_setting()."""
        name = android_settings.HEADS_UP_NOTIFICATIONS_ENABLED
        with self._restore(name):
            self.settings.put_global_setting(name, "1")
            asserts.assert_equal(self.settings.get_global_setting(name), "1")
            self.settings.put_global_setting(name, "0")
            asserts.assert_equal(self.settings.get_global_setting(name), "0")
            self.settings.delete_global_setting(name)
            asserts.assert_is_none(self.settings.get_global_setting(name))

    def test_stay_on_while_plugged_in(self) -> None:
        """Test case for enable_stay_on_while_plugged_in() and
        disable_stay_on_while_plugged_in()."""
        name = android_settings.STAY_ON_WHILE_PLUGGED_IN
        with self._restore(name):
            self.settings.disable_stay_on_while_plugged_in()
            asserts.assert_equal(self.settings.get_global_setting(name), "0")
            self.settings.enable_stay_on_while_plugged_in()
            asserts.assert_equal(
                self.settings.get_global_setting(name),
                android_settings.STAY_ON_WHILE_PLUGGED_IN_ALL,
            )

    def test_heads_up_notifications(self) -> None:
        """Test case for enable_heads_up_notifications() and
        disable_heads_up_notifications()."""
        name = android_settings.HEADS_UP_NOTIFICATIONS_ENABLED
        with self._restore(name):
            self.settings.disable_heads_up_notifications()
            asserts.assert_equal(self.settings.get_global_setting(name), "0")
            self.settings.enable_heads_up_notifications()
            asserts.assert_equal(self.settings.get_global_setting(name), "1")


if __name__ == "__main__":
    test_runner.main()
