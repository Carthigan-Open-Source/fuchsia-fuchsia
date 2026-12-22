# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly test for USB affordance."""

import contextlib
from collections.abc import Iterator

import fuchsia_base_test
from honeydew import errors
from honeydew.auxiliary_devices.usb_power_hub import (
    usb_power_hub,
    usb_power_hub_using_cable_breaker,
)
from mobly import asserts, test_runner

_FALLBACK_RECONNECT_DURATION_SEC: int = 10


class UsbAffordanceTests(fuchsia_base_test.FuchsiaBaseTest):
    """USB affordance functional tests."""

    @contextlib.contextmanager
    def _force_cable_breaker_over_ffx(self) -> Iterator[None]:
        """Temporarily swaps in an FFX-only cable-breaker hub to exercise FFX."""
        power_hub = self.dut.usb.power_hub
        if not isinstance(
            power_hub,
            usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker,
        ):
            asserts.skip("USB power hub is not UsbPowerHubUsingCableBreaker.")
        assert power_hub is not None
        try:
            _ = self.dut.serial
        except errors.FuchsiaDeviceError:
            asserts.skip(
                "Serial is not configured; FFX cable-breaker path already "
                "exercised."
            )
        if not self.dut.ffx.is_available:
            asserts.skip("FFX transport is not available.")

        ffx_hub = (
            usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker(
                device_name=self.dut.device_name,
                serial=None,
                ffx=self.dut.ffx,
                reconnect_duration_sec=_FALLBACK_RECONNECT_DURATION_SEC,
            )
        )
        self.dut.usb.set_power_hub(ffx_hub)
        try:
            yield
        finally:
            self.dut.usb.set_power_hub(power_hub)

    def _verify_usb_disconnect_and_connect(self) -> None:
        events: list[str] = []
        self.dut.usb.register_for_before_disconnect(
            lambda: events.append("before_disconnect")
        )
        self.dut.usb.register_for_after_connect(
            lambda: events.append("after_connect")
        )

        try:
            self.dut.usb.disconnect()
            asserts.assert_equal(events, ["before_disconnect"])
        finally:
            self.dut.usb.connect()
        asserts.assert_equal(events, ["before_disconnect", "after_connect"])

    def _verify_usb_disconnect_connect(self) -> None:
        events: list[str] = []
        self.dut.usb.register_for_before_disconnect(
            lambda: events.append("before_disconnect")
        )
        self.dut.usb.register_for_after_connect(
            lambda: events.append("after_connect")
        )

        with self.dut.usb.disconnect_connect():
            asserts.assert_equal(events, ["before_disconnect"])
        asserts.assert_equal(events, ["before_disconnect", "after_connect"])

    def test_get_diagnostic_info(self) -> None:
        """Test case for USB.get_diagnostic_info()."""
        try:
            output: str = self.dut.usb.get_diagnostic_info()
        except errors.NotSupportedError as err:
            asserts.skip(str(err))
        else:
            asserts.assert_true(
                bool(output),
                "Expected non-empty USB diagnostic info over serial.",
            )

    def test_set_role(self) -> None:
        """Test case for USB.set_role()."""
        try:
            self.dut.usb.set_role(usb_power_hub.UsbRole.DEBUG)
        except errors.NotSupportedError as err:
            asserts.skip(str(err))

        self.dut.usb.before_disconnect()
        try:
            self.dut.usb.set_role(usb_power_hub.UsbRole.OPEN)
            self.dut.wait_for_offline()
        finally:
            self.dut.usb.set_role(usb_power_hub.UsbRole.DEBUG)
            self.dut.usb.after_connect()

    def test_usb_disconnect_and_connect(self) -> None:
        """Test case for USB.disconnect(), USB.connect(), and callback registration."""
        self._verify_usb_disconnect_and_connect()

    def test_usb_disconnect_connect(self) -> None:
        """Test case for USB.disconnect_connect() context manager."""
        self._verify_usb_disconnect_connect()

    def test_usb_disconnect_and_connect_using_cable_breaker_over_ffx(
        self,
    ) -> None:
        """Test case for USB.disconnect()/connect() with cable-breaker FFX fallback."""
        with self._force_cable_breaker_over_ffx():
            self._verify_usb_disconnect_and_connect()

    def test_usb_disconnect_connect_using_cable_breaker_over_ffx(
        self,
    ) -> None:
        """Test case for USB.disconnect_connect() with cable-breaker FFX fallback."""
        with self._force_cable_breaker_over_ffx():
            self._verify_usb_disconnect_connect()


if __name__ == "__main__":
    test_runner.main()
