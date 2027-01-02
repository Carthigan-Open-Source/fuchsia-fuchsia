# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""ADB/Fastboot Transition Stress Test."""

import logging

import fuchsia_base_test
from honeydew.device_classes import android_device
from honeydew.transports.fastboot import types as fastboot_types
from mobly import test_runner

_LOGGER: logging.Logger = logging.getLogger(__name__)


class AdbFastbootStressTest(fuchsia_base_test.FuchsiaBaseTest):
    """Mobly test for loop/stress testing ADB reboot-bootloader and fastboot continue.

    Required Mobly Test Params:
        num_iterations (int): Number of times to execute the transition.
    """

    async def pre_run(self) -> None:
        test_arg_tuple_list: list[tuple[int]] = []
        num_iterations = int(self.user_params.get("num_iterations", 10))
        for iteration in range(1, num_iterations + 1):
            test_arg_tuple_list.append((iteration,))

        self.generate_tests(
            test_logic=self._test_logic,
            name_func=self._name_func,
            arg_sets=test_arg_tuple_list,
        )

    async def setup_class(self) -> None:
        await super().setup_class()
        assert isinstance(self.dut, android_device.AndroidDevice)
        self._android_dut: android_device.AndroidDevice = self.dut
        # Ensure ADB is supported and enabled on this device before starting the test
        # (raises NotSupportedError or NotEnabledError otherwise).
        _ = self._android_dut.adb

    async def _test_logic(self, iteration: int) -> None:
        _LOGGER.info(
            "Starting the ADB/Fastboot transition test iteration# %s", iteration
        )

        # Ensure device is online in Fuchsia
        await self._android_dut.wait_for_online()

        _LOGGER.info("Rebooting to bootloader via ADB...")
        self._android_dut.ffx.notify_intentional_disconnect()
        # adb reboot-bootloader usually returns immediately or quickly
        self._android_dut.adb.run(["reboot-bootloader"])

        _LOGGER.info("Waiting for device to enter fastboot mode...")
        self._android_dut.fastboot.wait_for_fastboot_mode()

        _LOGGER.info("Booting back to Fuchsia via fastboot continue...")
        await self._android_dut.fastboot.boot_to_fuchsia_mode(
            method=fastboot_types.BootToFuchsiaMethod.CONTINUE
        )
        await self._android_dut.wait_for_online()

        _LOGGER.info(
            "Successfully ended the ADB/Fastboot transition test iteration# %s",
            iteration,
        )

    def _name_func(self, iteration: int) -> str:
        return f"test_adb_fastboot_transition_{iteration}"


if __name__ == "__main__":
    test_runner.main()
