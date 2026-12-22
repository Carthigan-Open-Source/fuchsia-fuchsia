# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Host unit tests for the zero_function test harness library."""

import contextlib
import ctypes
import errno
import functools
import operator
import time
import unittest
from typing import Any
from unittest import mock

import fuchsia_base_test
from honeydew.transports.ffx import errors as ffx_errors
from mobly import records, signals
from testusb import TestResult, TestStatus, USBTestIoctlBackend, ioctl
from zero_function import (
    ALL_SUPPORTED_TEST_IDS,
    KNOWN_TEST_DEVICES,
    USB_ZERO_FUNCTION_DRIVER_URL,
    USB_ZERO_PID,
    USB_ZERO_VID,
    ZeroFunctionBaseTest,
)
from zero_function import zero_function as zf_mod
from zero_function.usbtest_controller import UsbTestController


class ZeroFunctionConstantsTest(unittest.TestCase):
    """Verifies Zero Function identifiers and test catalog constants."""

    def test_vendor_and_product_ids(self) -> None:
        self.assertEqual(USB_ZERO_VID, 0x18D1)
        self.assertEqual(USB_ZERO_PID, 0xA022)
        self.assertIn((USB_ZERO_VID, USB_ZERO_PID), KNOWN_TEST_DEVICES)

    def test_supported_test_ids(self) -> None:
        self.assertEqual(len(ALL_SUPPORTED_TEST_IDS), 27)
        # Excludes isochronous test IDs
        for iso_id in (15, 16, 22, 23, 26):
            self.assertNotIn(iso_id, ALL_SUPPORTED_TEST_IDS)
        # Includes key control and bulk transfer test IDs
        for tid in (0, 1, 2, 3, 5, 7, 9, 10, 14, 19, 21, 27, 31):
            self.assertIn(tid, ALL_SUPPORTED_TEST_IDS)


class UsbTestControllerTest(unittest.TestCase):
    """Tests host usbtest driver controller behavior and execution modes."""

    def test_initialization_defaults(self) -> None:
        controller = UsbTestController()
        self.assertEqual(controller.vendor, 0x18D1)
        self.assertEqual(controller.product, 0xA022)
        self.assertEqual(controller.alt, 0)

    @mock.patch("os.path.exists")
    def test_load_driver_already_loaded(
        self, mock_exists: mock.MagicMock
    ) -> None:
        mock_exists.side_effect = functools.partial(
            operator.eq, "/sys/module/usbtest"
        )
        controller = UsbTestController()
        # Should return without attempting execution
        controller.load_driver()

    @mock.patch("subprocess.run")
    @mock.patch("os.path.exists")
    def test_load_driver_via_dmc(
        self, mock_exists: mock.MagicMock, mock_run: mock.MagicMock
    ) -> None:
        mock_exists.side_effect = functools.partial(
            operator.ne, "/sys/module/usbtest"
        )
        controller = UsbTestController(vendor=0x18D1, product=0xA022, alt=0)
        controller._dmc_path = "/usr/bin/dmc"
        controller.load_driver()
        mock_run.assert_called_once_with(
            [
                "/usr/bin/dmc",
                "load-usbtest-driver",
                "-vendor",
                "0x18d1",
                "-product",
                "0xa022",
                "-alt",
                "0",
            ],
            check=True,
            capture_output=True,
            text=True,
        )

    @mock.patch("os.path.exists", return_value=False)
    def test_load_driver_without_dmc_raises(
        self, mock_exists: mock.MagicMock
    ) -> None:
        controller = UsbTestController()
        controller._dmc_path = None
        with self.assertRaisesRegex(
            RuntimeError, "usbtest kernel module is not loaded on host"
        ):
            controller.load_driver()

    @mock.patch("subprocess.run")
    def test_unload_driver_via_dmc(self, mock_run: mock.MagicMock) -> None:
        controller = UsbTestController()
        controller._dmc_path = "/usr/bin/dmc"
        with mock.patch("os.path.exists", return_value=True):
            controller.unload_driver()
        mock_run.assert_called_once_with(
            ["/usr/bin/dmc", "unload-usbtest-driver"],
            check=False,
            capture_output=True,
            text=True,
        )


class ZeroFunctionBaseTestLifecycleTest(unittest.IsolatedAsyncioTestCase):
    """Tests ZeroFunctionBaseTest lifecycle and execution."""

    def setUp(self) -> None:
        super().setUp()
        self.mock_set_usb_config = mock.MagicMock()
        self._patchers = [
            mock.patch.object(
                fuchsia_base_test.FuchsiaBaseTest,
                "setup_class",
                new_callable=mock.AsyncMock,
            ),
            mock.patch.object(
                fuchsia_base_test.FuchsiaBaseTest,
                "teardown_class",
                new_callable=mock.AsyncMock,
            ),
            mock.patch.object(
                zf_mod, "get_dut_serial", return_value="test_serial"
            ),
            mock.patch.object(
                zf_mod,
                "read_usb_functions_over_serial",
                return_value=("sourcesink", ["sourcesink"]),
            ),
            mock.patch.object(
                zf_mod, "set_usb_config", self.mock_set_usb_config
            ),
            mock.patch.object(
                zf_mod,
                "find_usb_device_node",
                return_value="/dev/bus/usb/001/002",
            ),
            mock.patch.object(
                zf_mod,
                "wait_for_zero_function",
                return_value="/dev/bus/usb/001/002",
            ),
        ]
        for patcher in self._patchers:
            patcher.start()

    def tearDown(self) -> None:
        for patcher in reversed(self._patchers):
            patcher.stop()
        super().tearDown()

    def _create_test_instance(
        self, user_params: dict[str, Any] | None = None
    ) -> ZeroFunctionBaseTest:
        configs = mock.MagicMock()
        test_instance = ZeroFunctionBaseTest(configs)
        test_instance.user_params = user_params or {}
        test_instance.log_path = "/tmp"
        dut = mock.MagicMock()
        # serial_number() is an async Honeydew API awaited by setup_class.
        dut.serial_number = mock.AsyncMock(return_value="test_serial")
        test_instance.dut = dut
        test_instance.current_test_info = mock.MagicMock()
        test_instance.current_test_info.name = "test_mock"
        return test_instance

    def _mock_configure_zero_function(
        self,
        test_instance: ZeroFunctionBaseTest,
        dev_node: str = "/dev/bus/usb/001/002",
    ) -> Any:
        def _side_effect(config_name: str = "sourcesink;loopback") -> str:
            test_instance._usb_config_modified = True
            test_instance.dev_node = dev_node
            return dev_node

        return mock.patch.object(
            test_instance,
            "configure_zero_function",
            side_effect=_side_effect,
        )

    async def test_teardown_class_without_setup_does_not_crash(self) -> None:
        """Verifies teardown_class skips USB restore when setup_class never switched."""
        test_instance = self._create_test_instance()
        with mock.patch.object(
            test_instance, "teardown_class", wraps=test_instance.teardown_class
        ):
            await test_instance.teardown_class()
        await ZeroFunctionBaseTest(mock.MagicMock()).teardown_class()
        self.mock_set_usb_config.assert_not_called()

    async def test_teardown_class_restores_initial_functions(self) -> None:
        """Verifies teardown_class restores initial functions without reboot flag."""
        test_instance = self._create_test_instance()
        test_instance._initial_functions = ["cdc", "adb"]
        test_instance._usb_config_modified = True
        mock_controller = mock.MagicMock()
        test_instance.driver_controller = mock_controller

        await test_instance.teardown_class()

        self.mock_set_usb_config.assert_called_once_with(
            test_instance.dut, "cdc,adb"
        )
        dut: Any = test_instance.dut
        dut.ffx.run.assert_called_once_with(
            ["target", "wait", "--timeout", "60"],
            timeout=65,
            log_status_on_failure=False,
            disable_controlmaster=True,
        )
        dut.usb.after_connect.assert_called_once()
        mock_controller.unload_driver.assert_called_once()

    async def test_teardown_class_raises_if_restore_fails(self) -> None:
        """Verifies teardown_class propagates error if set_usb_config fails."""
        test_instance = self._create_test_instance()
        test_instance._initial_functions = ["cdc", "adb"]
        test_instance._usb_config_modified = True
        mock_controller = mock.MagicMock()
        test_instance.driver_controller = mock_controller

        self.mock_set_usb_config.side_effect = RuntimeError("Dispatch failed")
        try:
            with self.assertRaises(RuntimeError):
                await test_instance.teardown_class()
            mock_controller.unload_driver.assert_called_once()
        finally:
            self.mock_set_usb_config.side_effect = None

    async def test_on_fail_delegates_to_super(self) -> None:
        """Verifies on_fail sets failure flag and delegates to super."""
        test_instance = self._create_test_instance()
        record = mock.MagicMock(spec=records.TestResultRecord)
        with mock.patch.object(
            fuchsia_base_test.FuchsiaBaseTest,
            "on_fail",
            new_callable=mock.AsyncMock,
        ) as mock_super_on_fail:
            await test_instance.on_fail(record)
            self.assertTrue(test_instance._any_test_failed)
            mock_super_on_fail.assert_awaited_once_with(record)

    @mock.patch.object(zf_mod, "TestRunner")
    @mock.patch.object(zf_mod, "USBTestIoctlBackend")
    def test_execute_testusb(
        self,
        mock_backend_cls: mock.MagicMock,
        mock_runner_cls: mock.MagicMock,
    ) -> None:
        """Verifies execute_testusb instantiates backend and runner.

        Ensures runner.run() is called with test IDs.
        """
        mock_backend = mock.MagicMock()
        mock_backend_cls.return_value.__enter__.return_value = mock_backend

        expected_results = [
            TestResult(
                test_id=0,
                test_name="Control NOP",
                status=TestStatus.PASS,
                duration_secs=0.01,
            )
        ]
        mock_runner = mock.MagicMock()
        mock_runner.run.return_value = expected_results
        mock_runner_cls.return_value = mock_runner

        test_instance = self._create_test_instance()
        results = test_instance.execute_testusb(
            dev_node="/dev/bus/usb/001/002",
            test_ids=[0],
            mode="sourcesink",
            iterations=5,
        )
        self.assertEqual(results, expected_results)
        mock_backend_cls.assert_called_once_with(
            device_path="/dev/bus/usb/001/002"
        )
        mock_runner.run.assert_called_once_with([0])

    @mock.patch.object(zf_mod, "TestRunner")
    @mock.patch.object(zf_mod, "USBTestIoctlBackend")
    def test_execute_testusb_with_existing_backend(
        self,
        mock_backend_cls: mock.MagicMock,
        mock_runner_cls: mock.MagicMock,
    ) -> None:
        """Verifies execute_testusb reuses existing backend if provided."""
        existing_backend = mock.MagicMock()
        mock_runner = mock.MagicMock()
        mock_runner.run.return_value = list[TestResult]()
        mock_runner_cls.return_value = mock_runner

        test_instance = self._create_test_instance()
        results = test_instance.execute_testusb(
            dev_node="/dev/bus/usb/001/002",
            test_ids=[0],
            backend=existing_backend,
        )
        self.assertEqual(results, [])
        mock_backend_cls.assert_not_called()
        mock_runner_cls.assert_called_once()
        self.assertEqual(
            mock_runner_cls.call_args[1]["backend"], existing_backend
        )

    def test_assert_testusb_success_all_pass(self) -> None:
        """Verifies assert_testusb_success succeeds when all results passed."""
        test_instance = self._create_test_instance()
        results = [
            TestResult(
                test_id=0,
                test_name="Control NOP",
                status=TestStatus.PASS,
                duration_secs=0.01,
            ),
            TestResult(
                test_id=1,
                test_name="Bulk OUT",
                status=TestStatus.PASS,
                duration_secs=0.02,
            ),
        ]
        test_instance.assert_testusb_success(results)

    def test_assert_testusb_success_all_skipped(self) -> None:
        """Verifies assert_testusb_success skips when all tests are skipped."""
        test_instance = self._create_test_instance()
        results = [
            TestResult(
                test_id=15,
                test_name="ISO OUT",
                status=TestStatus.SKIP,
                duration_secs=0.0,
                error_message="not supported",
            )
        ]
        with mock.patch("mobly.asserts.skip") as mock_skip:
            test_instance.assert_testusb_success(results)
            mock_skip.assert_called_once()

    def test_assert_testusb_success_failure_raises(self) -> None:
        """Verifies assert_testusb_success fails on test execution errors."""
        test_instance = self._create_test_instance()
        results = [
            TestResult(
                test_id=1,
                test_name="Bulk OUT",
                status=TestStatus.FAIL,
                duration_secs=0.05,
                error_message="I/O error",
            )
        ]
        with mock.patch("mobly.asserts.fail") as mock_fail:
            test_instance.assert_testusb_success(results)
            mock_fail.assert_called_once()

    @mock.patch.object(time, "sleep")
    @mock.patch.object(time, "monotonic")
    @mock.patch.object(zf_mod, "USBTestIoctlBackend")
    @mock.patch.object(ZeroFunctionBaseTest, "execute_testusb")
    @mock.patch.object(ZeroFunctionBaseTest, "assert_testusb_success")
    def test_execute_testusb_timed(
        self,
        mock_assert: mock.MagicMock,
        mock_exec: mock.MagicMock,
        mock_backend_cls: mock.MagicMock,
        mock_monotonic: mock.MagicMock,
        mock_sleep: mock.MagicMock,
    ) -> None:
        """Verifies execute_testusb_timed runs batches until completion."""
        current_time = 0.0

        def fake_monotonic() -> float:
            nonlocal current_time
            t = current_time
            current_time += 10.0
            return t

        mock_monotonic.side_effect = fake_monotonic
        test_instance = self._create_test_instance()
        mock_exec.return_value = list[TestResult]()
        test_instance.execute_testusb_timed(
            dev_node="/dev/bus/usb/001/002",
            test_ids=[0],
            mode="sourcesink",
            duration_sec=5.0,
            iterations_per_batch=1,
        )
        self.assertGreaterEqual(mock_exec.call_count, 1)
        self.assertGreaterEqual(mock_assert.call_count, 1)
        mock_backend_cls.assert_called_once_with(
            device_path="/dev/bus/usb/001/002"
        )

    @mock.patch("zero_function.UsbTestController")
    async def test_setup_class_skips_usbtest_driver_when_disabled(
        self, mock_controller: mock.MagicMock
    ) -> None:
        """Verifies setup_class skips loading usbtest when LOAD_USBTEST_DRIVER is False."""
        test_instance = self._create_test_instance()
        test_instance.LOAD_USBTEST_DRIVER = False
        dut: Any = test_instance.dut
        dut.ffx.run.return_value = f"Registered: {USB_ZERO_FUNCTION_DRIVER_URL}"
        with self._mock_configure_zero_function(test_instance):
            await test_instance.setup_class()

        mock_controller.assert_not_called()
        self.assertIsNone(test_instance.driver_controller)

    @mock.patch("zero_function.UsbTestController")
    async def test_setup_class_registers_driver_successfully(
        self, _mock_controller: mock.MagicMock
    ) -> None:
        """Verifies setup_class registers the driver if not already present."""
        test_instance = self._create_test_instance()
        dut: Any = test_instance.dut

        def _ffx_run(cmd: list[str], **_kwargs: object) -> str:
            return "" if cmd[:2] == ["driver", "list"] else "Registered"

        dut.ffx.run.side_effect = _ffx_run
        with self._mock_configure_zero_function(test_instance):
            await test_instance.setup_class()

        calls = [call[0][0] for call in dut.ffx.run.call_args_list]
        self.assertIn(["driver", "list"], calls)
        self.assertIn(
            ["driver", "register", USB_ZERO_FUNCTION_DRIVER_URL],
            calls,
        )

    @mock.patch("zero_function.UsbTestController")
    async def test_setup_class_skips_registration_when_already_in_driver_list(
        self, _mock_controller: mock.MagicMock
    ) -> None:
        """Verifies setup_class skips registration if URL is already present."""
        test_instance = self._create_test_instance()
        dut: Any = test_instance.dut
        dut.ffx.run.return_value = f"Registered: {USB_ZERO_FUNCTION_DRIVER_URL}"
        with self._mock_configure_zero_function(test_instance):
            await test_instance.setup_class()

        calls = [call[0][0] for call in dut.ffx.run.call_args_list]
        self.assertIn(["driver", "list"], calls)
        register_calls = [c for c in calls if c[:2] == ["driver", "register"]]
        self.assertEqual(register_calls, [])

    @mock.patch("zero_function.UsbTestController")
    async def test_setup_class_handles_already_exists_error(
        self, _mock_controller: mock.MagicMock
    ) -> None:
        """Verifies setup_class restarts driver when registration exists."""
        test_instance = self._create_test_instance()
        dut: Any = test_instance.dut

        def ffx_run(cmd: list[str], **kwargs: Any) -> str:
            if cmd[:2] == ["driver", "list"]:
                return ""
            if cmd[:2] == ["driver", "register"]:
                raise ffx_errors.FfxCommandError(
                    "ALREADY_EXISTS: driver is already registered"
                )
            return "Restarted"

        dut.ffx.run.side_effect = ffx_run
        with self._mock_configure_zero_function(test_instance):
            await test_instance.setup_class()

        calls = [call[0][0] for call in dut.ffx.run.call_args_list]
        self.assertIn(
            ["driver", "restart", USB_ZERO_FUNCTION_DRIVER_URL],
            calls,
        )

    @mock.patch("zero_function.UsbTestController")
    async def test_setup_class_raises_on_invalid_driver_url(
        self, _mock_controller: mock.MagicMock
    ) -> None:
        """Verifies setup_class raises ValueError on invalid driver URL."""
        test_instance = self._create_test_instance(
            user_params={"driver_url": "http://invalid-driver-url"}
        )
        with self.assertRaisesRegex(
            ValueError, "must start with 'fuchsia-pkg://'"
        ):
            await test_instance.setup_class()

    @mock.patch("zero_function.UsbTestController")
    async def test_setup_class_propagates_unexpected_registration_error(
        self, _mock_controller: mock.MagicMock
    ) -> None:
        """Verifies setup_class propagates unexpected FfxCommandError."""
        test_instance = self._create_test_instance()
        dut: Any = test_instance.dut

        def ffx_run(cmd: list[str], **kwargs: Any) -> str:
            if cmd[:2] == ["driver", "list"]:
                return ""
            if cmd[:2] == ["driver", "register"]:
                raise ffx_errors.FfxCommandError(
                    "DEVICE_UNREACHABLE: failed to communicate"
                )
            return ""

        dut.ffx.run.side_effect = ffx_run
        with self._mock_configure_zero_function(test_instance):
            with self.assertRaisesRegex(
                ffx_errors.FfxCommandError, "DEVICE_UNREACHABLE"
            ):
                await test_instance.setup_class()

    @mock.patch.object(zf_mod, "UsbTestController")
    async def test_setup_class_aborts_before_switching_when_config_unresolvable(
        self,
        _mock_controller: mock.MagicMock,
    ) -> None:
        """Verifies setup_class aborts before switching and skips teardown restore."""
        test_instance = self._create_test_instance()
        with (
            mock.patch.object(
                zf_mod,
                "read_usb_functions_over_serial",
                return_value=("", []),
            ),
            mock.patch.object(
                test_instance,
                "configure_zero_function",
                return_value="/dev/bus/usb/001/002",
            ) as mock_configure,
        ):
            with self.assertRaisesRegex(
                RuntimeError, "refusing to switch USB mode"
            ):
                await test_instance.setup_class()

        mock_configure.assert_not_called()
        await test_instance.teardown_class()
        self.mock_set_usb_config.assert_not_called()

    @mock.patch.object(zf_mod, "UsbTestController")
    async def test_setup_class_restores_when_configure_zero_function_fails(
        self,
        _mock_controller: mock.MagicMock,
    ) -> None:
        """Verifies teardown restores initial config if configure_zero_function fails."""
        test_instance = self._create_test_instance()
        dut: Any = test_instance.dut
        dut.ffx.run.return_value = f"Registered: {USB_ZERO_FUNCTION_DRIVER_URL}"
        with (
            mock.patch.object(
                zf_mod,
                "read_usb_functions_over_serial",
                return_value=(
                    '{"functions": ["cdc", "adb", "vsock"]}',
                    ["cdc", "adb", "vsock"],
                ),
            ),
            mock.patch.object(
                zf_mod,
                "wait_for_zero_function",
                side_effect=TimeoutError("Timed out waiting for zero function"),
            ),
        ):
            with self.assertRaises(TimeoutError):
                await test_instance.setup_class()
        self.mock_set_usb_config.reset_mock()
        await test_instance.teardown_class()
        self.mock_set_usb_config.assert_called_once_with(dut, "cdc,adb,vsock")


class LoopbackDeviceInterruptTest(unittest.TestCase):
    """Tests LoopbackDevice interrupt endpoints, transfers, and scatter-gather."""

    def test_interrupt_transfer_and_scatter_gather_windex(self) -> None:
        mock_backend = mock.MagicMock(spec=USBTestIoctlBackend)
        mock_backend._fd = 42
        dev = zf_mod.LoopbackDevice(
            mock_backend,
            ep_out=0x01,
            ep_in=0x81,
            mps=1024,
            ep_intr_out=0x02,
            ep_intr_in=0x82,
            intr_mps=512,
        )
        ep_intr_out, ep_intr_in = dev.require_interrupt_endpoints()
        self.assertEqual(ep_intr_out.bEndpointAddress, 0x02)
        self.assertEqual(ep_intr_out.wMaxPacketSize, 512)
        self.assertEqual(ep_intr_in.bEndpointAddress, 0x82)
        self.assertEqual(ep_intr_in.wMaxPacketSize, 512)

        with mock.patch.object(
            dev, "_transfer", autospec=True, return_value=b"ping"
        ) as mock_transfer:
            self.assertEqual(dev.interrupt(0x82, 4, timeout=1234), b"ping")
            mock_transfer.assert_called_once_with(
                0x82, 4, timeout=1234, label="interrupt"
            )

        with mock.patch.object(
            dev, "control", autospec=True, return_value=0
        ) as mock_ctrl:
            # Default scatter-gather targets bulk (w_index = 0).
            dev.configure_scatter_gather(
                out_regions=((0, 256),),
                in_regions=((512, 256),),
            )
            mock_ctrl.assert_called_once()
            self.assertEqual(mock_ctrl.call_args.kwargs["b_request"], 0x5D)
            self.assertEqual(mock_ctrl.call_args.kwargs["w_value"], 0)
            self.assertEqual(mock_ctrl.call_args.kwargs["w_index"], 0)

            mock_ctrl.reset_mock()
            dev.reset_scatter_gather()
            mock_ctrl.assert_called_once_with(
                bm_request_type=0x40,
                b_request=0x5D,
                w_value=0,
                w_index=0,
                data=b"",
            )

            # interrupt=True targets interrupt endpoints (w_index = 1).
            mock_ctrl.reset_mock()
            dev.configure_scatter_gather(
                out_regions=((0, 256),),
                in_regions=((512, 256),),
                in_short_zlp=True,
                interrupt=True,
            )
            mock_ctrl.assert_called_once()
            self.assertEqual(mock_ctrl.call_args.kwargs["b_request"], 0x5D)
            self.assertEqual(mock_ctrl.call_args.kwargs["w_value"], 1)
            self.assertEqual(mock_ctrl.call_args.kwargs["w_index"], 1)

            mock_ctrl.reset_mock()
            dev.reset_scatter_gather(interrupt=True)
            mock_ctrl.assert_called_once_with(
                bm_request_type=0x40,
                b_request=0x5D,
                w_value=0,
                w_index=1,
                data=b"",
            )

    @mock.patch.object(ctypes, "get_errno", autospec=True)
    @mock.patch.object(zf_mod, "_get_libc", autospec=True)
    def test_interrupt_error_and_short_write_report_interrupt_label(
        self,
        mock_get_libc: mock.MagicMock,
        mock_get_errno: mock.MagicMock,
    ) -> None:
        mock_backend = mock.MagicMock(spec=USBTestIoctlBackend)
        mock_backend._fd = 42
        dev = zf_mod.LoopbackDevice(
            mock_backend,
            ep_out=0x01,
            ep_in=0x81,
            mps=1024,
            ep_intr_out=0x02,
            ep_intr_in=0x82,
            intr_mps=512,
        )
        mock_cdll = mock.MagicMock()
        mock_get_libc.return_value = mock_cdll
        mock_get_errno.return_value = errno.ETIMEDOUT

        mock_cdll.ioctl.return_value = -1
        with self.assertRaisesRegex(OSError, r"interrupt.*IN"):
            dev.interrupt(0x82, 64)
        with self.assertRaisesRegex(OSError, r"interrupt.*OUT"):
            dev.interrupt(0x02, b"abcd")

        mock_cdll.ioctl.return_value = 2
        with self.assertRaisesRegex(
            signals.TestFailure, r"Short interrupt OUT write"
        ):
            dev.interrupt(0x02, b"abcd")

    @mock.patch.object(USBTestIoctlBackend, "claimed_interface", autospec=True)
    @mock.patch.object(USBTestIoctlBackend, "_find_endpoints", autospec=True)
    @mock.patch.object(
        USBTestIoctlBackend,
        "set_configuration",
        autospec=True,
        return_value=True,
    )
    @mock.patch.object(USBTestIoctlBackend, "close", autospec=True)
    @mock.patch.object(USBTestIoctlBackend, "open", autospec=True)
    def test_open_loopback_device_bulk_only_fallback_and_non_512_intr_mps(
        self,
        _mock_open: mock.MagicMock,
        _mock_close: mock.MagicMock,
        _mock_set_config: mock.MagicMock,
        mock_find: mock.MagicMock,
        mock_claimed: mock.MagicMock,
    ) -> None:
        configs = mock.MagicMock()
        test_instance = ZeroFunctionBaseTest(configs)
        test_instance.dev_node = "/dev/bus/usb/001/002"
        mock_claimed.return_value = contextlib.nullcontext()

        # Bulk-only fallback: no interrupt endpoints discovered.
        def find_bulk_only(
            _self: USBTestIoctlBackend,
            config_val: int | None = None,
            xfer_type: int = 2,
        ) -> tuple[int | None, int | None, int | None]:
            if xfer_type == ioctl.USB_ENDPOINT_XFER_INT:
                return (None, None, None)
            return (0x01, 0x81, 0)

        mock_find.side_effect = find_bulk_only
        with test_instance.open_loopback_device() as dev:
            self.assertEqual(dev.ep_out.bEndpointAddress, 0x01)
            self.assertEqual(dev.ep_in.bEndpointAddress, 0x81)
            self.assertIsNone(dev.ep_intr_out)
            self.assertIsNone(dev.ep_intr_in)
            with self.assertRaises(signals.TestFailure):
                dev.require_interrupt_endpoints()

        # Non-512 interrupt max packet size (e.g. Full-Speed 64-byte interrupt).
        def find_with_64b_intr(
            backend_self: USBTestIoctlBackend,
            config_val: int | None = None,
            xfer_type: int = 2,
        ) -> tuple[int, int, int]:
            if xfer_type == ioctl.USB_ENDPOINT_XFER_INT:
                backend_self._intr_maxpacket = 64
                return (0x02, 0x82, 0)
            backend_self._maxpacket = 512
            return (0x01, 0x81, 0)

        mock_find.side_effect = find_with_64b_intr
        with test_instance.open_loopback_device() as dev:
            self.assertEqual(dev.ep_out.wMaxPacketSize, 512)
            ep_intr_out, ep_intr_in = dev.require_interrupt_endpoints()
            self.assertEqual(ep_intr_out.wMaxPacketSize, 64)
            self.assertEqual(ep_intr_in.wMaxPacketSize, 64)

    @mock.patch.object(USBTestIoctlBackend, "claimed_interface", autospec=True)
    @mock.patch.object(USBTestIoctlBackend, "_find_endpoints", autospec=True)
    @mock.patch.object(
        USBTestIoctlBackend,
        "set_configuration",
        autospec=True,
        return_value=True,
    )
    @mock.patch.object(USBTestIoctlBackend, "close", autospec=True)
    @mock.patch.object(USBTestIoctlBackend, "open", autospec=True)
    def test_open_loopback_device_populates_interrupt_endpoints(
        self,
        _mock_open: mock.MagicMock,
        _mock_close: mock.MagicMock,
        _mock_set_config: mock.MagicMock,
        mock_find: mock.MagicMock,
        mock_claimed: mock.MagicMock,
    ) -> None:
        configs = mock.MagicMock()
        test_instance = ZeroFunctionBaseTest(configs)
        test_instance.dev_node = "/dev/bus/usb/001/002"

        def find_eps(
            _self: USBTestIoctlBackend,
            config_val: int | None = None,
            xfer_type: int = 2,
        ) -> tuple[int, int, int]:
            if xfer_type == ioctl.USB_ENDPOINT_XFER_INT:
                return (0x02, 0x82, 0)
            return (0x01, 0x81, 0)

        mock_find.side_effect = find_eps
        mock_claimed.return_value = contextlib.nullcontext()
        with test_instance.open_loopback_device() as dev:
            self.assertEqual(dev.ep_out.bEndpointAddress, 0x01)
            self.assertEqual(dev.ep_in.bEndpointAddress, 0x81)
            assert dev.ep_intr_out is not None
            assert dev.ep_intr_in is not None
            self.assertEqual(dev.ep_intr_out.bEndpointAddress, 0x02)
            self.assertEqual(dev.ep_intr_in.bEndpointAddress, 0x82)
            self.assertEqual(dev.ep_intr_out.wMaxPacketSize, 512)

    @mock.patch.object(USBTestIoctlBackend, "claimed_interface", autospec=True)
    @mock.patch.object(USBTestIoctlBackend, "_find_endpoints", autospec=True)
    @mock.patch.object(
        USBTestIoctlBackend,
        "set_configuration",
        autospec=True,
        return_value=True,
    )
    @mock.patch.object(USBTestIoctlBackend, "close", autospec=True)
    @mock.patch.object(USBTestIoctlBackend, "open", autospec=True)
    def test_open_sourcesink_device_uses_configuration_1(
        self,
        _mock_open: mock.MagicMock,
        _mock_close: mock.MagicMock,
        mock_set_config: mock.MagicMock,
        mock_find: mock.MagicMock,
        mock_claimed: mock.MagicMock,
    ) -> None:
        configs = mock.MagicMock()
        test_instance = ZeroFunctionBaseTest(configs)
        test_instance.dev_node = "/dev/bus/usb/001/002"

        def find_eps(
            _self: USBTestIoctlBackend,
            config_val: int | None = None,
            xfer_type: int = 2,
        ) -> tuple[int, int, int]:
            if xfer_type == ioctl.USB_ENDPOINT_XFER_INT:
                return (0x03, 0x83, 0)
            return (0x01, 0x81, 0)

        mock_find.side_effect = find_eps
        mock_claimed.return_value = contextlib.nullcontext()
        with test_instance.open_sourcesink_device() as dev:
            mock_set_config.assert_called_once_with(mock.ANY, 1)
            self.assertSequenceEqual(
                tuple(call.kwargs for call in mock_find.call_args_list),
                (
                    {"config_val": 1},
                    {
                        "config_val": 1,
                        "xfer_type": ioctl.USB_ENDPOINT_XFER_INT,
                    },
                ),
            )
            self.assertEqual(dev.ep_out.bEndpointAddress, 0x01)
            assert dev.ep_intr_out is not None
            assert dev.ep_intr_in is not None
            self.assertEqual(dev.ep_intr_out.bEndpointAddress, 0x03)
            self.assertEqual(dev.ep_intr_in.bEndpointAddress, 0x83)

    def test_build_interrupt_sg_spec(self) -> None:
        out_regions, in_regions, lengths = zf_mod.build_interrupt_sg_spec(512)
        self.assertEqual(sum(size for _off, size in out_regions), 1024)
        self.assertEqual(sum(size for _off, size in in_regions), 1024)
        self.assertEqual(lengths, (1024, 639, 256, 1))

    def test_scatter_gather_session_success_and_reset_error(self) -> None:
        backend = mock.MagicMock(spec=USBTestIoctlBackend)
        dev = zf_mod.LoopbackDevice(
            backend,
            ep_out=0x01,
            ep_in=0x81,
            mps=512,
            ep_intr_out=0x02,
            ep_intr_in=0x82,
            intr_mps=512,
        )
        out_r, in_r, _lengths = zf_mod.build_interrupt_sg_spec(512)
        with (
            mock.patch.object(dev, "configure_scatter_gather") as mock_cfg,
            mock.patch.object(dev, "reset_scatter_gather") as mock_reset,
        ):
            with dev.scatter_gather_session(
                out_r, in_r, in_short_zlp=True, interrupt=True
            ):
                pass
            mock_cfg.assert_called_once_with(
                out_r, in_r, in_short_zlp=True, interrupt=True
            )
            mock_reset.assert_called_once_with(interrupt=True)
            backend._clear_halt.assert_not_called()

        # On a passing body, a reset OSError must still propagate.
        with (
            mock.patch.object(dev, "configure_scatter_gather"),
            mock.patch.object(
                dev,
                "reset_scatter_gather",
                side_effect=OSError(errno.EIO, "reset failed"),
            ),
        ):
            with self.assertRaises(OSError):
                with dev.scatter_gather_session(out_r, in_r, interrupt=True):
                    pass
            backend._clear_halt.assert_not_called()

    def test_scatter_gather_session_clears_halts_on_failure(self) -> None:
        backend = mock.MagicMock(spec=USBTestIoctlBackend)
        dev = zf_mod.LoopbackDevice(
            backend,
            ep_out=0x01,
            ep_in=0x81,
            mps=512,
            ep_intr_out=0x02,
            ep_intr_in=0x82,
            intr_mps=512,
        )
        out_r, in_r, _lengths = zf_mod.build_interrupt_sg_spec(512)
        with (
            mock.patch.object(dev, "configure_scatter_gather"),
            mock.patch.object(
                dev,
                "reset_scatter_gather",
                side_effect=OSError(errno.EIO, "reset failed"),
            ),
        ):
            with self.assertRaisesRegex(RuntimeError, "boom"):
                with dev.scatter_gather_session(out_r, in_r, interrupt=True):
                    raise RuntimeError("boom")
        self.assertEqual(
            backend._clear_halt.call_args_list,
            [mock.call(0x02), mock.call(0x82)],
        )

    def test_get_stress_duration_sec(self) -> None:
        configs = mock.MagicMock()
        configs.user_params = dict[str, Any]()
        test_instance = ZeroFunctionBaseTest(configs)
        self.assertEqual(test_instance.get_stress_duration_sec(), 120.0)
        self.assertEqual(test_instance.get_stress_duration_sec(45.0), 45.0)
        test_instance.user_params = {"stress_duration_sec": "30"}
        self.assertEqual(test_instance.get_stress_duration_sec(), 30.0)


if __name__ == "__main__":
    unittest.main()
