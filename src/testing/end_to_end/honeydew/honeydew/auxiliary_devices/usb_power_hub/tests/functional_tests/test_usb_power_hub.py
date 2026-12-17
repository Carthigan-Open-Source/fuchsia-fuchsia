# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly tests for UsbPowerHub auxiliary device implementations."""

import concurrent.futures
import contextlib
import time
from collections.abc import Iterator

import fuchsia_base_test
from honeydew import errors
from honeydew.auxiliary_devices.usb_power_hub import (
    usb_power_hub,
    usb_power_hub_using_cable_breaker,
)
from mobly import asserts, test_runner

# Needs >= 8s margin (10s recommended) on IP/CDC-Ether FFX so concurrent
# wait_for_offline() observes the disconnect before the wake alarm reconnects.
_POWER_OFF_FOR_DURATION_SEC: float = 10.0
_POWER_OFF_FOR_TOLERANCE_SEC: float = 0.5
_FALLBACK_RECONNECT_DURATION_SEC: int = 10


class UsbPowerHubTests(fuchsia_base_test.FuchsiaBaseTest):
    """Mobly tests for UsbPowerHub implementations."""

    def _get_power_hub(self) -> usb_power_hub.UsbPowerHub:
        power_hub = self.dut.usb.power_hub
        if power_hub is None:
            asserts.skip("USB power hub is not configured.")
        assert power_hub is not None
        return power_hub

    @contextlib.contextmanager
    def _force_cable_breaker_over_ffx(self) -> Iterator[None]:
        """Temporarily swaps in an FFX-only cable-breaker hub to exercise FFX."""
        power_hub = self._get_power_hub()
        if not isinstance(
            power_hub,
            usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker,
        ):
            asserts.skip("USB power hub is not UsbPowerHubUsingCableBreaker.")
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

    def _verify_power_off_and_power_on(self) -> None:
        power_hub = self._get_power_hub()
        self.dut.usb.before_disconnect()
        try:
            power_hub.power_off()
            self.dut.wait_for_offline()
        finally:
            power_hub.power_on()
            self.dut.usb.after_connect()

    def _verify_power_off_for(self, duration: float) -> None:
        power_hub = self._get_power_hub()
        self.dut.usb.before_disconnect()
        start: float = time.monotonic()
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
            offline_future = executor.submit(
                self.dut.wait_for_offline, timeout=duration
            )
            try:
                power_hub.power_off_for(duration=duration)
                elapsed: float = time.monotonic() - start
                offline_future.result()
            finally:
                # Wait for the background call to finish so it doesn't race
                # with after_connect() if power_off_for() raises early.
                concurrent.futures.wait([offline_future])
                self.dut.usb.after_connect()
        asserts.assert_greater_equal(
            elapsed,
            duration - _POWER_OFF_FOR_TOLERANCE_SEC,
            f"Expected power_off_for({duration}) to block for at least "
            f"{duration - _POWER_OFF_FOR_TOLERANCE_SEC}s, but took "
            f"{elapsed:.2f}s.",
        )

    def _verify_power_off_on(self) -> None:
        power_hub = self._get_power_hub()
        self.dut.usb.before_disconnect()
        try:
            with power_hub.power_off_on():
                self.dut.wait_for_offline()
        finally:
            self.dut.usb.after_connect()

    def test_power_off_and_power_on(self) -> None:
        """Test case for UsbPowerHub.power_off() and UsbPowerHub.power_on()."""
        self._verify_power_off_and_power_on()

    def test_power_off_for(self) -> None:
        """Test case for UsbPowerHub.power_off_for()."""
        self._verify_power_off_for(duration=_POWER_OFF_FOR_DURATION_SEC)

    def test_power_off_on(self) -> None:
        """Test case for UsbPowerHub.power_off_on() context manager."""
        self._verify_power_off_on()

    def test_power_off_and_power_on_using_cable_breaker_over_ffx(self) -> None:
        """Test case for power_off()/power_on() with cable-breaker FFX fallback."""
        with self._force_cable_breaker_over_ffx():
            self._verify_power_off_and_power_on()

    def test_power_off_for_using_cable_breaker_over_ffx(self) -> None:
        """Test case for power_off_for() with cable-breaker FFX fallback."""
        with self._force_cable_breaker_over_ffx():
            self._verify_power_off_for(duration=_POWER_OFF_FOR_DURATION_SEC)

    def test_power_off_on_using_cable_breaker_over_ffx(self) -> None:
        """Test case for power_off_on() with cable-breaker FFX fallback."""
        with self._force_cable_breaker_over_ffx():
            self._verify_power_off_on()

    def test_set_usb_role(self) -> None:
        """Test case for UsbPowerHub.set_usb_role()."""
        power_hub = self._get_power_hub()
        try:
            power_hub.set_usb_role(usb_power_hub.UsbRole.DEBUG)
        except errors.NotSupportedError as err:
            asserts.skip(str(err))

        self.dut.usb.before_disconnect()
        try:
            power_hub.set_usb_role(usb_power_hub.UsbRole.OPEN)
            self.dut.wait_for_offline()
        finally:
            power_hub.set_usb_role(usb_power_hub.UsbRole.DEBUG)
            self.dut.usb.after_connect()


if __name__ == "__main__":
    test_runner.main()
