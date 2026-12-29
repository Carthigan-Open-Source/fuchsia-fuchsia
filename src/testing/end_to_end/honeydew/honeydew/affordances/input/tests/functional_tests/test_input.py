# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly test for input (Gestures, Buttons) affordances."""

import typing

import fuchsia_base_test
from honeydew.affordances.input import input as input_affordance
from honeydew.device_classes import android_device
from mobly import asserts, test_runner


class InputAffordanceTests(fuchsia_base_test.FuchsiaBaseTest):
    """Input affordance functional tests."""

    async def setup_class(self) -> None:
        """setup_class is called once before running tests."""
        await super().setup_class()
        asserts.assert_is_instance(self.dut, android_device.AndroidDevice)
        self._android_dut: android_device.AndroidDevice = typing.cast(
            android_device.AndroidDevice, self.dut
        )

    async def test_gestures_touch_and_swipes(self) -> None:
        """Verifies Gestures touch coordinate calculation, taps, and swipes."""
        asserts.assert_is_instance(
            self._android_dut.gestures, input_affordance.Gestures
        )
        self._android_dut.gestures.verify_supported()
        await self._android_dut.gestures.make_ready()

        center = self._android_dut.gestures.screen_coordinate(0.5, 0.5)
        asserts.assert_greater(center.x, 0)
        asserts.assert_greater(center.y, 0)

        await self._android_dut.gestures.tap(center.x, center.y)
        await self._android_dut.gestures.tap_bottom()
        await self._android_dut.gestures.swipe_left()
        await self._android_dut.gestures.swipe_right()
        await self._android_dut.gestures.swipe_up()
        await self._android_dut.gestures.swipe_down()
        await self._android_dut.gestures.drag(0.2, 0.5, 0.8, 0.5)
        dumpsys_out = self._android_dut.adb.run(["shell", "dumpsys", "input"])
        asserts.assert_in("InputDispatcher", dumpsys_out)

    def test_buttons_volume_and_power(self) -> None:
        """Verifies Buttons volume and power keyevents on device."""
        asserts.assert_is_instance(
            self._android_dut.buttons, input_affordance.Buttons
        )
        self._android_dut.buttons.verify_supported()

        self._android_dut.buttons.volume_up()
        self._android_dut.buttons.volume_down()
        self._android_dut.buttons.volume_mute()
        self._android_dut.buttons.power()
        self._android_dut.buttons.power()
        dumpsys_out = self._android_dut.adb.run(["shell", "dumpsys", "input"])
        asserts.assert_in("InputDispatcher", dumpsys_out)

    async def test_buttons_navigation(self) -> None:
        """Verifies Buttons home keyevent and rotary crown scrolling."""
        asserts.assert_is_instance(
            self._android_dut.buttons, input_affordance.Buttons
        )
        self._android_dut.buttons.verify_supported()

        self._android_dut.buttons.home()
        await self._android_dut.buttons.crown_scroll(scroll_v_detent=1)
        await self._android_dut.buttons.crown_scroll(delta=-1)
        self._android_dut.buttons.home()
        dumpsys_out = self._android_dut.adb.run(["shell", "dumpsys", "input"])
        asserts.assert_in("InputDispatcher", dumpsys_out)


if __name__ == "__main__":
    test_runner.main()
