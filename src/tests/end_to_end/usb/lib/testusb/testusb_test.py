#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for testusb."""

import argparse
import collections
import collections.abc
import contextlib
import ctypes
import errno
import io
import json
import os
import runpy
import select
import sys
import tempfile
import unittest
import unittest.mock
from typing import Any
from unittest.mock import MagicMock, patch

from testusb import backend, cli, ioctl
from testusb.cli import main, parse_test_selection
from testusb.models import (
    TestParams,
    TestResult,
    TestStatus,
)
from testusb.runner import (
    JSONReporter,
    TestRunner,
    TextReporter,
)


class TestParseTestSelection(unittest.TestCase):
    """Tests for parse_test_selection parsing ranges, lists, keywords."""

    def test_parse_test_selection_single_id(self) -> None:
        self.assertEqual(parse_test_selection("0"), [0])
        self.assertEqual(parse_test_selection("31"), [31])

    def test_parse_test_selection_comma_separated_ids(self) -> None:
        self.assertEqual(parse_test_selection("0,1,2"), [0, 1, 2])
        self.assertEqual(parse_test_selection("5, 2, 10"), [2, 5, 10])

    def test_range_of_tests(self) -> None:
        self.assertEqual(parse_test_selection("0-5"), [0, 1, 2, 3, 4, 5])
        self.assertEqual(parse_test_selection("0-31"), list(range(32)))

    def test_all_keyword(self) -> None:
        self.assertEqual(parse_test_selection("all"), list(range(44)))
        self.assertEqual(parse_test_selection("ALL"), list(range(44)))

    def test_none_keyword(self) -> None:
        self.assertEqual(parse_test_selection("none"), [])
        self.assertEqual(parse_test_selection("NONE"), [])

    def test_complex_selection(self) -> None:
        self.assertEqual(
            parse_test_selection("1,2,5-10, 15"),
            [1, 2, 5, 6, 7, 8, 9, 10, 15],
        )

    def test_parse_test_selection_invalid_raises_value_error(self) -> None:
        invalid_inputs = [
            "foo",
            "1-",
            "-5",
            "5-2",  # start > end
            "-1",
            "44",  # out of range 0..43
            "1,2,44",
            "",
            "   ",
        ]
        for invalid in invalid_inputs:
            with self.subTest(invalid=invalid):
                with self.assertRaises(ValueError):
                    parse_test_selection(invalid)


class TestTestParams(unittest.TestCase):
    """Tests for TestParams dataclass validation and default values."""

    def test_params_default_values(self) -> None:
        params = TestParams()
        self.assertEqual(params.iterations, 1000)
        self.assertEqual(params.length, 1024)
        self.assertEqual(params.buffer_size, 1024)
        self.assertEqual(params.vary, 1024)
        self.assertEqual(params.sglen, 32)
        self.assertEqual(params.timeout_ms, 5000)

    def test_buffer_size_property_sync(self) -> None:
        params = TestParams(length=1024)
        self.assertEqual(params.buffer_size, 1024)
        params.buffer_size = 2048
        self.assertEqual(params.length, 2048)
        self.assertEqual(params.buffer_size, 2048)
        with self.assertRaises(ValueError):
            params.buffer_size = 0
        with self.assertRaises(ValueError):
            params.buffer_size = -1

    def test_invalid_parameters(self) -> None:
        with self.assertRaises(ValueError):
            TestParams(iterations=0)
        with self.assertRaises(ValueError):
            TestParams(iterations=-1)
        with self.assertRaises(ValueError):
            TestParams(length=0)
        with self.assertRaises(ValueError):
            TestParams(length=-1)
        with self.assertRaises(ValueError):
            TestParams(vary=-1)
        with self.assertRaises(ValueError):
            TestParams(sglen=0)
        with self.assertRaises(ValueError):
            TestParams(sglen=-1)
        with self.assertRaises(ValueError):
            TestParams(timeout_ms=0)


class TestEndpointParsing(unittest.TestCase):
    """Tests for USB configuration descriptor endpoint parsing."""

    def test_single_interface_both_endpoints(self) -> None:
        # Config (9 bytes) + Interface 0 (9 bytes) + EP1 OUT (7 bytes) +
        # EP1 IN (7 bytes)
        # fmt: off
        raw = bytes([
            # Config descriptor (9 bytes)
            0x09, 0x02, 0x20, 0x00, 0x01, 0x01, 0x00, 0xC0, 0x64,
            # Interface 0 descriptor (9 bytes)
            0x09, 0x04, 0x00, 0x00, 0x02, 0xFF, 0x00, 0x00, 0x00,
            # EP1 OUT descriptor (7 bytes)
            0x07, 0x05, 0x01, 0x02, 0x40, 0x00, 0x00,
            # EP1 IN descriptor (7 bytes)
            0x07, 0x05, 0x81, 0x02, 0x40, 0x00, 0x00,
        ])
        # fmt: on
        out_ep, in_ep, ifnum = ioctl.parse_endpoints_from_config_descriptor(raw)
        self.assertEqual(out_ep, 0x01)
        self.assertEqual(in_ep, 0x81)
        self.assertEqual(ifnum, 0)

    def test_fallback_does_not_cross_interfaces(self) -> None:
        # Config with 2 interfaces: IF0 has only EP1 OUT; IF1 has only EP2 IN.
        # Fallback must return from one interface only, never mixing IF0
        # OUT with IF1 IN.
        # fmt: off
        raw = bytes([
            # Config descriptor (9 bytes)
            0x09, 0x02, 0x29, 0x00, 0x02, 0x01, 0x00, 0xC0, 0x64,
            # Interface 0: EP1 OUT
            0x09, 0x04, 0x00, 0x00, 0x01, 0xFF, 0x00, 0x00, 0x00,
            0x07, 0x05, 0x01, 0x02, 0x40, 0x00, 0x00,
            # Interface 1: EP2 IN
            0x09, 0x04, 0x01, 0x00, 0x01, 0xFF, 0x00, 0x00, 0x00,
            0x07, 0x05, 0x82, 0x02, 0x40, 0x00, 0x00,
        ])
        # fmt: on
        out_ep, in_ep, ifnum = ioctl.parse_endpoints_from_config_descriptor(raw)
        self.assertEqual(ifnum, 0)
        self.assertEqual(out_ep, 0x01)
        self.assertIsNone(in_ep)

    def test_no_endpoints_returns_none(self) -> None:
        # fmt: off
        raw = bytes([
            # Config descriptor (9 bytes)
            0x09, 0x02, 0x12, 0x00, 0x01, 0x01, 0x00, 0xC0, 0x64,
            # Interface descriptor (9 bytes)
            0x09, 0x04, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00,
        ])
        # fmt: on
        out_ep, in_ep, ifnum = ioctl.parse_endpoints_from_config_descriptor(raw)
        self.assertIsNone(out_ep)
        self.assertIsNone(in_ep)
        self.assertIsNone(ifnum)


class MockUSBTestBackend(backend.USBTestBackend):
    """Mock USB backend for testing TestRunner without hardware."""

    def __init__(
        self,
        device_path: str | None = "/dev/bus/usb/001/002",
        fail_tests: collections.abc.Sequence[int] | None = None,
    ) -> None:
        super().__init__(device_path)
        self.fail_tests = list(fail_tests) if fail_tests else []
        self.executed_tests: list[int] = []
        self.configs_set: list[int] = []
        self.custom_run_test: (
            collections.abc.Callable[[int, TestParams], TestResult] | None
        ) = None

    def open(self) -> None:
        """Sets mock device state to open."""
        self.is_open = True
        self.speed_name = "high"

    def close(self) -> None:
        """Sets mock device state to closed."""
        self.is_open = False

    def get_speed(self) -> str:
        """Returns mock connection speed."""
        return "high"

    def set_configuration(self, config_val: int) -> bool:
        """Sets mock device configuration."""
        self.current_config = config_val
        self.configs_set.append(config_val)
        return True

    def run_bulk_loopback(
        self,
        params: TestParams,
        length_vary: bool = False,
        is_short: bool = False,
        is_zlp: bool = False,
        test_id: int = 0,
        test_name: str = "Loopback: BULK_ROUNDTRIP",
        ep_out: int | None = None,
        ep_in: int | None = None,
    ) -> TestResult:
        """Executes mock bulk loopback transfer."""
        self.executed_tests.append(test_id)
        if test_id in self.fail_tests:
            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=TestStatus.FAIL,
                duration_secs=0.01,
                error_message="Mock loopback failure",
            )
        return TestResult(
            test_id=test_id,
            test_name=test_name,
            status=TestStatus.PASS,
            duration_secs=0.005,
            iterations_completed=params.iterations,
            bytes_transferred=params.iterations * params.length,
            throughput_mbps=120.0,
        )

    @contextlib.contextmanager
    def claimed_interface(self, ifnum: int) -> collections.abc.Iterator[None]:
        """Context manager for claiming mock interface."""
        yield

    def run_test(self, test_id: int, params: TestParams) -> TestResult:
        """Executes mock test case by ID."""
        self.executed_tests.append(test_id)
        if self.custom_run_test is not None:
            return self.custom_run_test(test_id, params)
        if test_id in self.fail_tests:
            return TestResult(
                test_id=test_id,
                test_name=f"Test {test_id}",
                status=TestStatus.FAIL,
                duration_secs=0.01,
                error_message="Mock failure",
            )
        return TestResult(
            test_id=test_id,
            test_name=f"Test {test_id}",
            status=TestStatus.PASS,
            duration_secs=0.005,
            iterations_completed=params.iterations,
            bytes_transferred=params.iterations * params.length,
            throughput_mbps=100.0,
        )


class TestTestRunner(unittest.TestCase):
    """Tests for TestRunner orchestration, loops, modes, configurations."""

    def test_single_loop_execution(self) -> None:
        backend = MockUSBTestBackend()
        params = TestParams(iterations=10, length=512)
        runner = TestRunner(backend, params, loop_count=1, quiet=True)

        results = runner.run([0, 1, 2])
        self.assertEqual(len(results), 3)
        self.assertEqual(backend.executed_tests, [0, 1, 2])
        self.assertEqual(
            [r.status for r in results],
            [TestStatus.PASS] * len(results),
        )

    def test_multiple_loops(self) -> None:
        backend = MockUSBTestBackend()
        params = TestParams()
        runner = TestRunner(backend, params, loop_count=3, quiet=True)

        results = runner.run([0, 1])
        self.assertEqual(len(results), 6)
        self.assertEqual(backend.executed_tests, [0, 1, 0, 1, 0, 1])

    def test_random_order(self) -> None:
        backend = MockUSBTestBackend()
        params = TestParams()
        runner = TestRunner(
            backend, params, loop_count=10, random_order=True, quiet=True
        )

        results = runner.run(list(range(10)))
        self.assertEqual(len(results), 100)
        # Check that it wasn't strictly sequential all 10 times
        self.assertNotEqual(backend.executed_tests, list(range(10)) * 10)

    def test_sourcesink_mode(self) -> None:
        backend = MockUSBTestBackend()
        params = TestParams()
        runner = TestRunner(backend, params, mode="sourcesink", quiet=True)

        runner.run([1, 2, 3])
        self.assertEqual(backend.configs_set, [1])
        self.assertEqual(backend.executed_tests, [1, 2, 3])

    def test_loopback_mode(self) -> None:
        backend = MockUSBTestBackend()
        params = TestParams()
        runner = TestRunner(backend, params, mode="loopback", quiet=True)

        runner.run([9, 10])
        self.assertEqual(backend.configs_set, [2])
        self.assertEqual(backend.executed_tests, [9, 10])

    def test_both_mode_dual_phase(self) -> None:
        backend = MockUSBTestBackend()
        params = TestParams()
        runner = TestRunner(backend, params, mode="both", quiet=True)

        # Test selection: 1 (source/sink), 9 (control)
        results = runner.run([1, 9])
        self.assertEqual(backend.configs_set, [1, 2])
        self.assertIn(1, backend.executed_tests)
        # Phase 1 runs [1, 9] (2) on Config 1 + Phase 2 runs [9] (1) on
        # Config 2 = 3 total
        self.assertEqual(len(results), 3)

    def test_explicit_config_override(self) -> None:
        backend = MockUSBTestBackend()
        params = TestParams()
        runner = TestRunner(backend, params, config=2, quiet=True)

        runner.run([0])
        self.assertEqual(backend.configs_set, [2])


class TestReporters(unittest.TestCase):
    """Tests for TextReporter and JSONReporter formatted report output."""

    def setUp(self) -> None:
        self.results = [
            TestResult(
                test_id=0,
                test_name="Test 0: NOP",
                status=TestStatus.PASS,
                duration_secs=0.001,
                iterations_completed=1000,
                bytes_transferred=1024000,
                throughput_mbps=8192.0,
            ),
            TestResult(
                test_id=1,
                test_name="Test 1: OUT4K",
                status=TestStatus.FAIL,
                duration_secs=0.05,
                error_message="Timeout",
            ),
            TestResult(
                test_id=5,
                test_name="Test 5: OUT_SG",
                status=TestStatus.SKIP,
                duration_secs=0.0,
                error_message="Not supported",
            ),
        ]
        self.params = TestParams()

    def test_text_reporter(self) -> None:
        report = TextReporter.report(
            results=self.results,
            device_path="/dev/bus/usb/001/002",
            speed="high",
            backend_name="ioctl",
            total_duration=0.1,
        )
        self.assertIn("USB Test Results", report)
        self.assertIn("/dev/bus/usb/001/002", report)
        self.assertIn("high", report)
        self.assertIn("ioctl", report)
        self.assertIn("PASS", report)
        self.assertIn("FAIL", report)
        self.assertIn("SKIP", report)
        self.assertIn(
            "Summary: 3 executed, 1 passed, 1 failed, 1 skipped, 0 errors",
            report,
        )

    def test_json_reporter(self) -> None:
        report_dict = JSONReporter.report(
            results=self.results,
            device_path="/dev/bus/usb/001/002",
            speed="high",
            backend_name="ioctl",
            total_duration=0.1,
            params=self.params,
        )
        self.assertEqual(
            report_dict["metadata"]["device_path"], "/dev/bus/usb/001/002"
        )
        self.assertEqual(report_dict["metadata"]["speed"], "high")
        self.assertEqual(report_dict["metadata"]["backend"], "ioctl")
        self.assertEqual(report_dict["summary"]["total_executed"], 3)
        self.assertEqual(report_dict["summary"]["passed"], 1)
        self.assertEqual(report_dict["summary"]["failed"], 1)
        self.assertEqual(report_dict["summary"]["skipped"], 1)
        self.assertEqual(report_dict["summary"]["success_rate"], 50.0)
        self.assertEqual(len(report_dict["results"]), 3)

        # Check result structure
        res0 = report_dict["results"][0]
        self.assertEqual(res0["test_id"], 0)
        self.assertEqual(res0["test_name"], "NOP")
        self.assertEqual(res0["status"], "PASS")


# fmt: off
MOCK_CONFIG2_DESC = bytes([
    # Config descriptor (9 bytes)
    0x09, 0x02, 0x20, 0x00, 0x01, 0x02, 0x00, 0xC0, 0xFA,
    # Interface descriptor (9 bytes)
    0x09, 0x04, 0x00, 0x00, 0x02, 0xFF, 0x00, 0x00, 0x00,
    # Endpoint OUT (7 bytes): EP2 OUT
    0x07, 0x05, 0x02, 0x02, 0x00, 0x02, 0x00,
    # Endpoint IN (7 bytes): EP2 IN (0x82)
    0x07, 0x05, 0x82, 0x02, 0x00, 0x02, 0x00,
])
# fmt: on


def _fake_async_bulk_ioctl(
    corrupt_in_data: bool = False,
    urb_status: int = 0,
    short_by: int = 0,
    complete_urbs: bool = True,
    return_discarded_urbs: bool = True,
) -> collections.abc.Callable[[int, int, Any], int]:
    """Returns a fake libc ioctl for testing the pipelined bulk transfers.

    The fake answers configuration descriptor requests with MOCK_CONFIG2_DESC
    and completes every URB as soon as it is submitted, with `urb_status` and
    `short_by` bytes short. IN URBs are filled with the loopback pattern, or
    with zeros if `corrupt_in_data` is True. If `complete_urbs` is False, URBs
    only complete once they are discarded, and only if `return_discarded_urbs`
    is True. Like the kernel, reaping with nothing completed fails with EAGAIN.
    """
    completed_urbs: collections.deque[Any] = collections.deque()
    pending_urbs: dict[int, Any] = {}

    def fake_ioctl(fd: int, request: int, arg_ptr: Any) -> int:
        if request == ioctl.USBDEVFS_CONTROL:
            ctrl = arg_ptr._obj
            if ctrl.bRequestType & 0x80 and ctrl.bRequest == 0x06:
                desc_type = (ctrl.wValue >> 8) & 0xFF
                if desc_type == 0x02:
                    to_copy = min(int(ctrl.wLength), len(MOCK_CONFIG2_DESC))
                    buf = ctypes.cast(
                        ctrl.data, ctypes.POINTER(ctypes.c_char * to_copy)
                    )
                    buf.contents.raw = MOCK_CONFIG2_DESC[:to_copy]
                    return to_copy
            return 0
        if request == ioctl.USBDEVFS_SUBMITURB:
            urb = arg_ptr._obj
            if not complete_urbs:
                pending_urbs[ctypes.addressof(urb)] = urb
                return 0
            urb.status = urb_status
            urb.actual_length = urb.buffer_length - short_by
            if urb.endpoint & 0x80:
                in_buf = ctypes.cast(
                    urb.buffer,
                    ctypes.POINTER(ctypes.c_char * urb.buffer_length),
                )
                in_buf.contents.raw = (
                    bytes(urb.buffer_length)
                    if corrupt_in_data
                    else bytes(
                        j % ioctl._LOOPBACK_PATTERN_PERIOD
                        for j in range(urb.buffer_length)
                    )
                )
            completed_urbs.append(urb)
            return 0
        if request == ioctl.USBDEVFS_DISCARDURB:
            urb = pending_urbs.pop(ctypes.addressof(arg_ptr._obj), None)
            if urb is None:
                ctypes.set_errno(errno.EINVAL)
                return -1
            if return_discarded_urbs:
                urb.status = -errno.ECONNRESET
                completed_urbs.append(urb)
            return 0
        if request == ioctl.USBDEVFS_REAPURBNDELAY:
            if not completed_urbs:
                ctypes.set_errno(errno.EAGAIN)
                return -1
            arg_ptr._obj.value = ctypes.addressof(completed_urbs.popleft())
            return 0
        return 0

    return fake_ioctl


def _timing_out_poller() -> MagicMock:
    """Returns a stand-in for select.poll() whose poll() always times out."""
    poller = MagicMock()
    no_events: list[tuple[int, int]] = []
    poller.poll.return_value = no_events
    return poller


class TestIoctlBackendLoopback(unittest.TestCase):
    """Tests for USBTestIoctlBackend loopback and descriptor parsing."""

    def test_ioctl_set_configuration_sysfs(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True

        with patch.object(
            backend, "_get_sysfs_device_path", return_value="/fake/sysfs"
        ):
            with (
                patch("os.path.exists", return_value=True),
                patch("os.access", return_value=True),
                patch("builtins.open", unittest.mock.mock_open()) as mock_file,
            ):
                ret = backend.set_configuration(2)
                self.assertTrue(ret)
                self.assertEqual(backend.current_config, 2)
                mock_file().write.assert_called_with("2")

    def test_ioctl_set_configuration_ioctl(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True

        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = 0
        with patch.object(backend, "_get_sysfs_device_path", return_value=None):
            with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
                ret = backend.set_configuration(2)
                self.assertTrue(ret)
                self.assertEqual(backend.current_config, 2)
                self.assertGreaterEqual(mock_cdll.ioctl.call_count, 1)

    def test_ioctl_run_bulk_loopback_success(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True
        backend.speed_name = "high"
        backend.current_config = 2

        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                if ctrl.bRequestType & 0x80 and ctrl.bRequest == 0x06:
                    desc_type = (ctrl.wValue >> 8) & 0xFF
                    if desc_type == 0x02:
                        to_copy = min(int(ctrl.wLength), len(MOCK_CONFIG2_DESC))
                        buf = ctypes.cast(
                            ctrl.data, ctypes.POINTER(ctypes.c_char * to_copy)
                        )
                        buf.contents.raw = MOCK_CONFIG2_DESC[:to_copy]
                        return to_copy
                return 0
            if request == ioctl.USBDEVFS_BULK:
                bulk = arg_ptr._obj
                if bulk.ep & 0x80:
                    # In endpoint: copy data back to in_buf
                    in_buf_ptr = ctypes.cast(
                        bulk.data, ctypes.POINTER(ctypes.c_char * bulk.len)
                    )
                    # For iteration 0 and 1, match payload
                    in_buf_ptr.contents.raw = bytes(
                        (j + 0) % 256 for j in range(bulk.len)
                    )
                return int(bulk.len)
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            params = TestParams(iterations=1, length=512)
            res = backend.run_bulk_loopback(
                params, length_vary=False, test_id=9
            )
            self.assertEqual(res.status, TestStatus.PASS)
            self.assertEqual(res.iterations_completed, 1)
            self.assertEqual(res.bytes_transferred, 512 * 2)

    def _run_fake_pipelined_bulk(
        self,
        fake_ioctl: collections.abc.Callable[[int, int, Any], int],
        params: TestParams,
        config_val: int,
        use_out: bool,
        use_in: bool,
        verify_loopback: bool = False,
        backend: ioctl.USBTestIoctlBackend | None = None,
    ) -> tuple[ioctl.USBTestIoctlBackend, TestResult]:
        """Runs run_pipelined_bulk on an open backend backed by `fake_ioctl`.

        Reuses `backend` if given. select.poll is replaced by a poller that
        always times out, so waiting for a URB that never completes returns
        at once.
        """
        if backend is None:
            backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
            backend._fd = 123
            backend.is_open = True
            backend.speed_name = "high"
            backend.current_config = config_val

        mock_cdll = MagicMock()
        mock_cdll.ioctl.side_effect = fake_ioctl
        mock_poller = MagicMock()
        mock_poller.poll.return_value = list[tuple[int, int]]()
        with (
            patch.object(backend, "get_configuration", return_value=config_val),
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch.object(select, "poll", return_value=mock_poller),
        ):
            res = backend.run_pipelined_bulk(
                params,
                config_val=config_val,
                use_out=use_out,
                use_in=use_in,
                verify_loopback=verify_loopback,
            )
        return backend, res

    def test_ioctl_run_pipelined_bulk_loopback_success(self) -> None:
        # More iterations than the pipeline depth, so URBs are reused.
        _, res = self._run_fake_pipelined_bulk(
            _fake_async_bulk_ioctl(),
            TestParams(iterations=20, length=512),
            config_val=2,
            use_out=True,
            use_in=True,
            verify_loopback=True,
        )
        self.assertEqual(res.status, TestStatus.PASS)
        self.assertEqual(res.iterations_completed, 20)
        self.assertEqual(res.bytes_transferred, 20 * 512 * 2)

    def test_ioctl_run_pipelined_bulk_detects_loopback_corruption(
        self,
    ) -> None:
        _, res = self._run_fake_pipelined_bulk(
            _fake_async_bulk_ioctl(corrupt_in_data=True),
            TestParams(iterations=20, length=512),
            config_val=2,
            use_out=True,
            use_in=True,
            verify_loopback=True,
        )
        self.assertEqual(res.status, TestStatus.FAIL)
        self.assertIn("Loopback data corruption", res.error_message or "")
        # The pattern starts with a zero byte, so the zeros differ at byte 1.
        self.assertIn("at byte 1:", res.error_message or "")

    def test_ioctl_run_pipelined_bulk_detects_reordered_packets(self) -> None:
        fake_ioctl = _fake_async_bulk_ioctl()

        def ioctl_swapping_packets(fd: int, request: int, arg_ptr: Any) -> int:
            res = fake_ioctl(fd, request, arg_ptr)
            if (
                request == ioctl.USBDEVFS_SUBMITURB
                and arg_ptr._obj.endpoint & 0x80
            ):
                # Swap the two 512-byte packets of each IN transfer.
                urb = arg_ptr._obj
                data = ctypes.string_at(urb.buffer, urb.buffer_length)
                ctypes.memmove(
                    urb.buffer, data[512:] + data[:512], urb.buffer_length
                )
            return res

        _, res = self._run_fake_pipelined_bulk(
            ioctl_swapping_packets,
            TestParams(iterations=20, length=1024),
            config_val=2,
            use_out=True,
            use_in=True,
            verify_loopback=True,
        )
        self.assertEqual(res.status, TestStatus.FAIL)
        self.assertIn("transfer 0 at byte 0:", res.error_message or "")

    def test_ioctl_run_pipelined_bulk_unidirectional(self) -> None:
        for use_out, use_in in ((True, False), (False, True)):
            with self.subTest(use_out=use_out, use_in=use_in):
                _, res = self._run_fake_pipelined_bulk(
                    _fake_async_bulk_ioctl(),
                    TestParams(iterations=20, length=512),
                    config_val=1,
                    use_out=use_out,
                    use_in=use_in,
                )
                self.assertEqual(res.status, TestStatus.PASS)
                self.assertEqual(res.iterations_completed, 20)
                self.assertEqual(res.bytes_transferred, 20 * 512)

    def test_ioctl_run_pipelined_bulk_reports_failed_and_short_urbs(
        self,
    ) -> None:
        for fake_ioctl, message in (
            (
                _fake_async_bulk_ioctl(urb_status=-errno.EPROTO),
                f"failed: status {-errno.EPROTO} "
                f"({os.strerror(errno.EPROTO)})",
            ),
            (_fake_async_bulk_ioctl(short_by=1), "was short"),
        ):
            with self.subTest(message=message):
                backend, res = self._run_fake_pipelined_bulk(
                    fake_ioctl,
                    TestParams(iterations=20, length=512),
                    config_val=1,
                    use_out=False,
                    use_in=True,
                )
                self.assertEqual(res.status, TestStatus.FAIL)
                self.assertIn(message, res.error_message or "")
                self.assertEqual(backend._orphaned_urbs, {})

    def test_ioctl_run_pipelined_bulk_clears_halt_before_release(
        self,
    ) -> None:
        requests: list[int] = []
        fake_ioctl = _fake_async_bulk_ioctl(urb_status=-errno.EPIPE)

        def recording_ioctl(fd: int, request: int, arg_ptr: Any) -> int:
            requests.append(request)
            return fake_ioctl(fd, request, arg_ptr)

        _, res = self._run_fake_pipelined_bulk(
            recording_ioctl,
            TestParams(iterations=20, length=512),
            config_val=1,
            use_out=False,
            use_in=True,
        )
        self.assertEqual(res.status, TestStatus.FAIL)
        # USBDEVFS_CLEAR_HALT only works while the interface is claimed.
        self.assertIn(ioctl.USBDEVFS_CLEAR_HALT, requests)
        self.assertLess(
            requests.index(ioctl.USBDEVFS_CLEAR_HALT),
            requests.index(ioctl.USBDEVFS_RELEASEINTERFACE),
        )

    def test_ioctl_run_pipelined_bulk_timeout_discards_in_flight_urbs(
        self,
    ) -> None:
        backend, res = self._run_fake_pipelined_bulk(
            _fake_async_bulk_ioctl(complete_urbs=False),
            TestParams(iterations=20, length=512, timeout_ms=10),
            config_val=1,
            use_out=True,
            use_in=False,
        )
        self.assertEqual(res.status, TestStatus.FAIL)
        self.assertIn("Timed out", res.error_message or "")
        self.assertEqual(res.iterations_completed, 0)
        # Every in-flight URB was discarded and reaped, so none is kept.
        self.assertEqual(backend._orphaned_urbs, {})

    def _run_fake_pipelined_bulk_with_unreturned_urbs(
        self,
    ) -> ioctl.USBTestIoctlBackend:
        """Runs a transfer that times out with 16 URBs that never come back."""
        with self.assertLogs(ioctl._LOGGER, level="WARNING") as logs:
            backend, res = self._run_fake_pipelined_bulk(
                _fake_async_bulk_ioctl(
                    complete_urbs=False, return_discarded_urbs=False
                ),
                TestParams(iterations=20, length=512, timeout_ms=10),
                config_val=1,
                use_out=True,
                use_in=False,
            )
        self.assertEqual(res.status, TestStatus.FAIL)
        self.assertIn("16 cancelled URBs were not returned", logs.output[0])
        self.assertEqual(len(backend._orphaned_urbs), 16)
        return backend

    def test_ioctl_run_pipelined_bulk_keeps_unreturned_urb_buffers(
        self,
    ) -> None:
        backend = self._run_fake_pipelined_bulk_with_unreturned_urbs()
        # Closing the fd frees the URBs in the kernel, so their buffers can
        # go too.
        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = 0
        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch("os.close"),
        ):
            backend.close()
        self.assertEqual(backend._orphaned_urbs, {})

    def test_ioctl_run_pipelined_bulk_ignores_late_cancelled_urbs(
        self,
    ) -> None:
        backend = self._run_fake_pipelined_bulk_with_unreturned_urbs()
        late_urbs = collections.deque(backend._orphaned_urbs)
        fake_ioctl = _fake_async_bulk_ioctl()

        def ioctl_with_late_urbs(fd: int, request: int, arg_ptr: Any) -> int:
            # The URBs cancelled by the first transfer come back during the
            # next one.
            if request == ioctl.USBDEVFS_REAPURBNDELAY and late_urbs:
                arg_ptr._obj.value = late_urbs.popleft()
                return 0
            return fake_ioctl(fd, request, arg_ptr)

        _, res = self._run_fake_pipelined_bulk(
            ioctl_with_late_urbs,
            TestParams(iterations=20, length=512),
            config_val=1,
            use_out=True,
            use_in=False,
            backend=backend,
        )
        self.assertEqual(res.status, TestStatus.PASS)
        self.assertEqual(res.iterations_completed, 20)
        self.assertFalse(late_urbs)
        self.assertEqual(backend._orphaned_urbs, {})

    def test_ioctl_reap_urb_waits_until_a_urb_completes(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        # Interrupted by a signal, then no URB has completed yet, then one has.
        errnos = collections.deque([errno.EINTR, errno.EAGAIN, 0])

        def fake_ioctl(fd: int, request: int, arg_ptr: Any) -> int:
            self.assertEqual(request, ioctl.USBDEVFS_REAPURBNDELAY)
            err = errnos.popleft()
            if err:
                ctypes.set_errno(err)
                return -1
            arg_ptr._obj.value = 0x1000
            return 0

        mock_cdll = MagicMock()
        mock_cdll.ioctl.side_effect = fake_ioctl
        mock_poller = MagicMock()
        mock_poller.poll.return_value = [(123, select.POLLOUT)]
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            addr = backend._reap_urb(ctypes.c_void_p(), mock_poller, 100)
        self.assertEqual(addr, 0x1000)
        self.assertFalse(errnos)
        # EINTR retries at once; only EAGAIN waits for a completion.
        mock_poller.poll.assert_called_once_with(100)

    def test_ioctl_run_pipelined_bulk_rejects_verify_without_loopback(
        self,
    ) -> None:
        with self.assertRaises(ValueError):
            self._run_fake_pipelined_bulk(
                _fake_async_bulk_ioctl(),
                TestParams(iterations=20, length=512),
                config_val=1,
                use_out=False,
                use_in=True,
                verify_loopback=True,
            )

    def test_ioctl_run_pipelined_bulk_rejects_no_direction(self) -> None:
        with self.assertRaisesRegex(ValueError, "use_out or use_in"):
            self._run_fake_pipelined_bulk(
                _fake_async_bulk_ioctl(),
                TestParams(iterations=20, length=512),
                config_val=1,
                use_out=False,
                use_in=False,
            )

    def test_ioctl_run_bulk_loopback_mismatch_failure(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True
        backend.speed_name = "high"
        backend.current_config = 2

        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                if ctrl.bRequestType & 0x80 and ctrl.bRequest == 0x06:
                    desc_type = (ctrl.wValue >> 8) & 0xFF
                    if desc_type == 0x02:
                        to_copy = min(int(ctrl.wLength), len(MOCK_CONFIG2_DESC))
                        buf = ctypes.cast(
                            ctrl.data, ctypes.POINTER(ctypes.c_char * to_copy)
                        )
                        buf.contents.raw = MOCK_CONFIG2_DESC[:to_copy]
                        return to_copy
                return 0
            if request == ioctl.USBDEVFS_BULK:
                bulk = arg_ptr._obj
                if bulk.ep & 0x80:
                    # In endpoint: corrupt data
                    in_buf_ptr = ctypes.cast(
                        bulk.data, ctypes.POINTER(ctypes.c_char * bulk.len)
                    )
                    in_buf_ptr.contents.raw = b"\x00" * bulk.len
                return int(bulk.len)
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            params = TestParams(iterations=1, length=512)
            res = backend.run_bulk_loopback(
                params, length_vary=False, test_id=9
            )
            self.assertEqual(res.status, TestStatus.FAIL)
            self.assertIsNotNone(res.error_message)
            self.assertIn("Loopback data corruption", res.error_message or "")

    def test_ioctl_run_bulk_loopback_zlp(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True
        backend.speed_name = "high"
        backend.current_config = 2

        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                if ctrl.bRequestType & 0x80 and ctrl.bRequest == 0x06:
                    desc_type = (ctrl.wValue >> 8) & 0xFF
                    if desc_type == 0x02:
                        to_copy = min(int(ctrl.wLength), len(MOCK_CONFIG2_DESC))
                        buf = ctypes.cast(
                            ctrl.data, ctypes.POINTER(ctypes.c_char * to_copy)
                        )
                        buf.contents.raw = MOCK_CONFIG2_DESC[:to_copy]
                        return to_copy
                return 0
            if request == ioctl.USBDEVFS_BULK:
                bulk = arg_ptr._obj
                if bulk.ep & 0x80:
                    if bulk.len > 0:
                        in_buf_ptr = ctypes.cast(
                            bulk.data, ctypes.POINTER(ctypes.c_char * bulk.len)
                        )
                        in_buf_ptr.contents.raw = bytes(
                            (j + 0) % 256 for j in range(bulk.len)
                        )
                return int(bulk.len)
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            params = TestParams(iterations=1, length=512)
            res = backend.run_bulk_loopback(
                params,
                is_zlp=True,
                test_id=35,
                test_name="Test 35: LOOPBACK_BULK_ZLP",
            )
            self.assertEqual(res.status, TestStatus.PASS)
            self.assertEqual(res.test_id, 35)

    def test_dynamic_endpoint_discovery(self) -> None:
        """Verify that _find_endpoints parses non-standard endpoints."""
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True

        # fmt: off
        custom_desc = bytes([
            # Config descriptor (9 bytes)
            0x09, 0x02, 0x20, 0x00, 0x01, 0x02, 0x00, 0xC0, 0xFA,
            # Interface descriptor (9 bytes)
            0x09, 0x04, 0x01, 0x00, 0x02, 0xFF, 0x00, 0x00, 0x00,
            # Endpoint OUT (7 bytes): 0x04
            0x07, 0x05, 0x04, 0x02, 0x00, 0x02, 0x00,
            # Endpoint IN (7 bytes): 0x85
            0x07, 0x05, 0x85, 0x02, 0x00, 0x02, 0x00,
        ])
        # fmt: on

        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                if ctrl.bRequestType & 0x80 and ctrl.bRequest == 0x06:
                    desc_type = (ctrl.wValue >> 8) & 0xFF
                    if desc_type == 0x02:
                        to_copy = min(int(ctrl.wLength), len(custom_desc))
                        buf = ctypes.cast(
                            ctrl.data, ctypes.POINTER(ctypes.c_char * to_copy)
                        )
                        buf.contents.raw = custom_desc[:to_copy]
                        return to_copy
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            ep_out, ep_in, ifnum = backend._find_endpoints(config_val=2)
            self.assertEqual(ep_out, 0x04)
            self.assertEqual(ep_in, 0x85)
            self.assertEqual(ifnum, 1)

    def test_ioctl_reconnect_drivers_on_close(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True

        mock_cdll = MagicMock()
        connected_interfaces = []

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_IOCTL:
                wrapper = (
                    arg_ptr.contents
                    if hasattr(arg_ptr, "contents")
                    else arg_ptr._obj
                )
                if wrapper.ioctl_code == ioctl.USBDEVFS_CONNECT:
                    connected_interfaces.append(wrapper.ifno)
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            with patch("os.close"):
                backend.close()

        self.assertFalse(backend.is_open)
        self.assertIsNone(backend._fd)
        self.assertEqual(connected_interfaces, list(range(8)))

    def test_ioctl_get_num_configurations_ep0(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True

        mock_cdll = MagicMock()

        def mock_ioctl(fd: int, req: int, arg: Any) -> int:
            if req == ioctl.USBDEVFS_CONTROL:
                ctrl = ctypes.cast(
                    arg, ctypes.POINTER(ioctl.UsbdevfsCtrltransfer)
                ).contents
                if (
                    ctrl.bRequest == 0x06 and ctrl.wValue == 0x0100
                ):  # GET_DESCRIPTOR Device
                    buf = (ctypes.c_char * 18).from_address(ctrl.data)
                    # Set bNumConfigurations at index 17
                    buf[17] = b"\x02"
                    return 18
            return 0

        mock_cdll.ioctl.side_effect = mock_ioctl
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            self.assertEqual(backend.get_num_configurations(), 2)

    def test_ioctl_get_num_configurations_sysfs(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True

        # EP0 fails, fallback to sysfs
        mock_cdll = MagicMock()
        mock_cdll.ioctl.side_effect = OSError("Control transfer failed")

        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            with patch.object(
                backend,
                "_get_sysfs_device_path",
                return_value="/sys/bus/usb/devices/1-2",
            ):
                with patch("os.path.exists", return_value=True):
                    with patch(
                        "builtins.open",
                        unittest.mock.mock_open(read_data="3\n"),
                    ):
                        self.assertEqual(backend.get_num_configurations(), 3)

    def test_parse_endpoints_from_sysfs_isolated_interfaces(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")

        # Interface 0 has only IN (0x81), Interface 1 has only OUT (0x02)
        # Verify it does NOT mix them into a single (0x02, 0x81, 1) pair!
        def mock_listdir(path: str) -> list[str]:
            if path == "/sys/bus/usb/devices/1-2":
                return ["1-2:2.0", "1-2:2.1"]
            elif path.endswith("1-2:2.0"):
                return ["ep_81"]
            elif path.endswith("1-2:2.1"):
                return ["ep_02"]
            return []

        def mock_open_impl(path: str, *args: Any, **kwargs: Any) -> Any:
            if "ep_81" in path and "type" in path:
                return unittest.mock.mock_open(read_data="Bulk\n")()
            elif "ep_81" in path and "bEndpointAddress" in path:
                return unittest.mock.mock_open(read_data="81\n")()
            elif "ep_02" in path and "type" in path:
                return unittest.mock.mock_open(read_data="Bulk\n")()
            elif "ep_02" in path and "bEndpointAddress" in path:
                return unittest.mock.mock_open(read_data="02\n")()
            return unittest.mock.mock_open(read_data="")()

        with patch("os.listdir", side_effect=mock_listdir):
            with patch("os.path.isdir", return_value=True):
                with patch("os.path.exists", return_value=True):
                    with patch("builtins.open", side_effect=mock_open_impl):
                        (
                            ep_out,
                            ep_in,
                            ifnum,
                        ) = backend._parse_endpoints_from_sysfs(
                            "/sys/bus/usb/devices/1-2", 2
                        )
                        # Neither interface has BOTH in and out, so
                        # fallback returns one interface's ep
                        self.assertTrue(ep_out is None or ep_in is None)

    def test_ioctl_run_test_enotty_fails(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True
        backend.current_config = 1

        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = -1

        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            with patch("ctypes.get_errno", return_value=errno.ENOTTY):
                params = TestParams(iterations=1, length=512)
                res = backend.run_test(1, params)
                self.assertEqual(res.status, TestStatus.FAIL)
                self.assertIn(
                    "usbtest driver is not bound", res.error_message or ""
                )

    def test_ioctl_run_test_eopnotsupp_skips(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True
        backend.current_config = 1

        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = -1

        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            with patch("ctypes.get_errno", return_value=errno.EOPNOTSUPP):
                params = TestParams(iterations=1, length=512)
                res = backend.run_test(1, params)
                self.assertEqual(res.status, TestStatus.SKIP)
                self.assertIn(
                    "Operation not supported", res.error_message or ""
                )

    def test_ioctl_short_read_detection(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True
        backend.speed_name = "high"
        backend.current_config = 2

        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                if ctrl.bRequestType & 0x80 and ctrl.bRequest == 0x06:
                    desc_type = (ctrl.wValue >> 8) & 0xFF
                    if desc_type == 0x02:
                        to_copy = min(int(ctrl.wLength), len(MOCK_CONFIG2_DESC))
                        buf = ctypes.cast(
                            ctrl.data, ctypes.POINTER(ctypes.c_char * to_copy)
                        )
                        buf.contents.raw = MOCK_CONFIG2_DESC[:to_copy]
                        return to_copy
                return 0
            if request == ioctl.USBDEVFS_BULK:
                bulk = arg_ptr._obj
                if bulk.ep & 0x80:
                    # Return short read: 256 instead of requested 512
                    return 256
                return int(bulk.len)
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            params = TestParams(iterations=1, length=512)
            res = backend.run_bulk_loopback(
                params, length_vary=False, test_id=9
            )
            self.assertEqual(res.status, TestStatus.FAIL)
            self.assertIn("Loopback short read", res.error_message or "")

    def test_ioctl_set_configuration_1_failure(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True
        backend.current_config = 2

        with patch.object(backend, "get_configuration", return_value=2):
            with patch.object(backend, "set_configuration", return_value=False):
                params = TestParams(iterations=1, length=512)
                res = backend.run_test(1, params)
                self.assertEqual(res.status, TestStatus.FAIL)
                self.assertIn(
                    "Failed to set Configuration 1 for test",
                    res.error_message or "",
                )

    def test_ioctl_non_bus_path_sysfs(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/usbtest")
        self.assertIsNone(backend._get_sysfs_device_path())

    def test_ioctl_run_control_loopback_success(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True
        backend.speed_name = "high"
        backend.current_config = 2

        mock_cdll = MagicMock()
        loopback_buf = b""

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            nonlocal loopback_buf
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                if ctrl.bRequest == ioctl._USB_ZERO_REQ_CTRL_LOOPBACK_OUT:
                    buf = ctypes.cast(
                        ctrl.data,
                        ctypes.POINTER(ctypes.c_char * ctrl.wLength),
                    )
                    loopback_buf = buf.contents.raw
                    return int(ctrl.wLength)
                if ctrl.bRequest == ioctl._USB_ZERO_REQ_CTRL_LOOPBACK_IN:
                    to_copy = min(int(ctrl.wLength), len(loopback_buf))
                    buf = ctypes.cast(
                        ctrl.data,
                        ctypes.POINTER(ctypes.c_char * to_copy),
                    )
                    buf.contents.raw = loopback_buf[:to_copy]
                    return to_copy
                if ctrl.bRequest == 0x06 and ctrl.wValue == 0x0100:
                    buf18 = (ctypes.c_char * 18).from_address(ctrl.data)
                    buf18[17] = b"\x02"
                    return 18
                if ctrl.bRequest == 0x08:
                    buf1 = (ctypes.c_char * 1).from_address(ctrl.data)
                    buf1[0] = b"\x02"
                    return 1
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            params = TestParams(iterations=2, length=512)
            res = backend.run_test(36, params)
            self.assertEqual(res.status, TestStatus.PASS)
            self.assertEqual(res.test_id, 36)
            self.assertEqual(res.iterations_completed, 2)
            expected_bytes = 2 * sum(ioctl._CTRL_LOOPBACK_LENGTHS) * 2
            self.assertEqual(res.bytes_transferred, expected_bytes)

    def test_ioctl_run_control_loopback_mismatch_failure(self) -> None:
        backend = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        backend._fd = 123
        backend.is_open = True
        backend.speed_name = "high"
        backend.current_config = 2

        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                if ctrl.bRequest == ioctl._USB_ZERO_REQ_CTRL_LOOPBACK_OUT:
                    return int(ctrl.wLength)
                if ctrl.bRequest == ioctl._USB_ZERO_REQ_CTRL_LOOPBACK_IN:
                    buf = ctypes.cast(
                        ctrl.data,
                        ctypes.POINTER(ctypes.c_char * ctrl.wLength),
                    )
                    buf.contents.raw = b"\xff" * ctrl.wLength
                    return int(ctrl.wLength)
                if ctrl.bRequest == 0x06 and ctrl.wValue == 0x0100:
                    buf18 = (ctypes.c_char * 18).from_address(ctrl.data)
                    buf18[17] = b"\x02"
                    return 18
                if ctrl.bRequest == 0x08:
                    buf1 = (ctypes.c_char * 1).from_address(ctrl.data)
                    buf1[0] = b"\x02"
                    return 1
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            params = TestParams(iterations=1, length=512)
            res = backend.run_test(36, params)
            self.assertEqual(res.status, TestStatus.FAIL)
            self.assertIn(
                "Control loopback data corruption (wLength=63)",
                res.error_message or "",
            )


class TestCLI(unittest.TestCase):
    """Tests for testusb CLI argument parsing, flags, and error codes."""

    @patch.object(cli, "_create_backend")
    def test_cli_basic_run(self, mock_backend_cls: MagicMock) -> None:
        mock_backend = MockUSBTestBackend()
        mock_backend_cls.return_value = mock_backend

        with patch("sys.stdout"):
            exit_code = main(["-t", "0,1", "-c", "100", "-b", "2048"])

        self.assertEqual(exit_code, 0)
        self.assertEqual(mock_backend.executed_tests, [0, 1])

    @patch.object(cli, "_create_backend")
    def test_cli_json_output(self, mock_backend_cls: MagicMock) -> None:
        mock_backend = MockUSBTestBackend()
        mock_backend_cls.return_value = mock_backend

        with tempfile.TemporaryDirectory() as tmpdir:
            tmp_path = os.path.join(tmpdir, "report.json")
            with patch("sys.stdout"):
                exit_code = main(["-t", "0", "--json-file", tmp_path])
            self.assertEqual(exit_code, 0)

            with open(tmp_path, "r", encoding="utf-8") as f:
                data = json.load(f)
            self.assertEqual(data["summary"]["passed"], 1)
            self.assertEqual(data["results"][0]["test_id"], 0)

    def test_cli_list_tests(self) -> None:
        with patch("sys.stdout") as mock_stdout:
            exit_code = main(["--list-tests"])
            self.assertEqual(exit_code, 0)
            mock_stdout.write.assert_called()

    @patch.object(cli, "_create_backend")
    def test_cli_loopback_flag(self, mock_backend_cls: MagicMock) -> None:
        mock_backend = MockUSBTestBackend()
        mock_backend_cls.return_value = mock_backend

        with patch("sys.stdout"):
            exit_code = main(["--loopback"])

        self.assertEqual(exit_code, 0)
        self.assertEqual(mock_backend.configs_set, [2])
        self.assertEqual(
            mock_backend.executed_tests,
            [0, 9, 10, 14, 21, 32, 33, 34, 35, 36, 37, 38, 39, 40],
        )

    @patch.object(cli, "_create_backend")
    def test_cli_mode_both(self, mock_backend_cls: MagicMock) -> None:
        mock_backend = MockUSBTestBackend()
        mock_backend_cls.return_value = mock_backend

        with patch("sys.stdout"):
            exit_code = main(["-m", "both", "-t", "0,1,9"])

        self.assertEqual(exit_code, 0)
        self.assertEqual(mock_backend.configs_set, [1, 2])
        self.assertIn(0, mock_backend.executed_tests)
        self.assertIn(1, mock_backend.executed_tests)
        self.assertIn(9, mock_backend.executed_tests)

    @patch.object(cli, "_create_backend")
    def test_cli_failure_exit_code(self, mock_backend_cls: MagicMock) -> None:
        mock_backend = MockUSBTestBackend()
        mock_backend.fail_tests = [1]
        mock_backend_cls.return_value = mock_backend

        with patch("sys.stdout"):
            exit_code = main(["-t", "1"])
        self.assertEqual(exit_code, 1)

    @patch.object(cli, "_create_backend")
    def test_cli_all_skipped_exit_code(
        self, mock_backend_cls: MagicMock
    ) -> None:
        mock_backend = MockUSBTestBackend()

        def run_skip(test_id: int, params: TestParams) -> TestResult:
            return TestResult(
                test_id=test_id,
                test_name=f"Test {test_id}",
                status=TestStatus.SKIP,
                duration_secs=0.01,
                error_message="Skipped test",
            )

        mock_backend.custom_run_test = run_skip
        mock_backend_cls.return_value = mock_backend

        with patch("sys.stdout"):
            exit_code = main(["-t", "1"])
        self.assertEqual(exit_code, 1)

    def test_cli_invalid_args(self) -> None:
        with patch("sys.stderr"):
            exit_code = main(["-t", "invalid"])
        self.assertEqual(exit_code, 1)

    @patch.object(cli, "_create_backend")
    def test_cli_json_stdout(self, mock_backend_cls: MagicMock) -> None:
        mock_backend = MockUSBTestBackend()
        mock_backend_cls.return_value = mock_backend

        f = io.StringIO()
        with patch("sys.stdout", f):
            exit_code = main(["-t", "0", "--json"])
        self.assertEqual(exit_code, 0)
        data = json.loads(f.getvalue())
        self.assertEqual(data["summary"]["passed"], 1)

    @patch.object(
        backend.USBTestBackend,
        "discover_devices",
        return_value=["/dev/bus/usb/001/002"],
    )
    def test_cli_list_devices(self, mock_discover: MagicMock) -> None:
        with patch("sys.stdout") as mock_stdout:
            exit_code = main(["--list-devices"])
        self.assertEqual(exit_code, 0)
        mock_stdout.write.assert_called()

    @patch.object(cli, "_create_backend")
    def test_cli_keyboard_interrupt(self, mock_backend_cls: MagicMock) -> None:
        mock_backend = MockUSBTestBackend()

        def raise_kb(test_id: int, params: TestParams) -> TestResult:
            raise KeyboardInterrupt()

        mock_backend.custom_run_test = raise_kb
        mock_backend_cls.return_value = mock_backend

        with patch("sys.stdout"), patch("sys.stderr"):
            exit_code = main(["-t", "0"])
        self.assertEqual(exit_code, 130)

    @patch.object(cli, "_create_backend")
    def test_cli_all_preserves_tests(self, mock_backend_cls: MagicMock) -> None:
        mock_backend = MockUSBTestBackend()
        mock_backend_cls.return_value = mock_backend

        with patch("sys.stdout"):
            exit_code = main(["-a", "-t", "1,2"])
        self.assertEqual(exit_code, 0)
        self.assertEqual(mock_backend.executed_tests, [1, 2])

    @patch.object(cli, "_create_backend")
    def test_cli_timeout_flag(self, mock_backend_cls: MagicMock) -> None:
        mock_backend = MockUSBTestBackend()
        received_params = []

        def record_params(test_id: int, params: TestParams) -> TestResult:
            received_params.append(params)
            return TestResult(
                test_id=test_id,
                test_name="T",
                status=TestStatus.PASS,
                duration_secs=0.01,
            )

        mock_backend.custom_run_test = record_params
        mock_backend_cls.return_value = mock_backend

        with patch("sys.stdout"):
            exit_code = main(["-t", "0", "--timeout", "12345"])
        self.assertEqual(exit_code, 0)
        self.assertEqual(len(received_params), 1)
        self.assertEqual(received_params[0].timeout_ms, 12345)

    @patch.object(cli, "_create_backend")
    def test_cli_keyboard_interrupt_after_pass_returns_130(
        self, mock_backend_cls: MagicMock
    ) -> None:
        mock_backend = MockUSBTestBackend()
        call_count = 0

        def interrupt_after_first(
            test_id: int, params: TestParams
        ) -> TestResult:
            nonlocal call_count
            call_count += 1
            if call_count > 1:
                raise KeyboardInterrupt()
            return TestResult(
                test_id=test_id,
                test_name="Test",
                status=TestStatus.PASS,
                duration_secs=0.01,
            )

        mock_backend.custom_run_test = interrupt_after_first
        mock_backend_cls.return_value = mock_backend

        with patch("sys.stdout"), patch("sys.stderr"):
            exit_code = main(["-t", "0,1"])
        # Must return 130 (POSIX SIGINT) even though test 0 passed!
        self.assertEqual(exit_code, 130)

    def test_cli_invalid_param_values(self) -> None:
        with patch("sys.stderr"):
            exit_code = main(["-c", "0"])
        self.assertEqual(exit_code, 1)

    def test_cli_direct_main_execution(self) -> None:
        with (
            patch.object(sys, "argv", [cli.__file__, "--help"]),
            patch("sys.stdout", new_callable=io.StringIO) as mock_stdout,
            self.assertRaises(SystemExit) as cm,
        ):
            runpy.run_path(cli.__file__, run_name="__main__")
        self.assertEqual(cm.exception.code, 0)
        self.assertIn("usage:", mock_stdout.getvalue())


class TestUSBTestBackend(unittest.TestCase):
    """Tests for USBTestBackend base class and device discovery."""

    def test_abstract_class_cannot_instantiate(self) -> None:
        with self.assertRaises(TypeError):
            # pyrefly: ignore[bad-instantiation]
            backend.USBTestBackend()

    def test_claimed_interface_is_abstract(self) -> None:
        class IncompleteBackend(backend.USBTestBackend):
            def open(self) -> None:
                pass

            def close(self) -> None:
                pass

            def get_speed(self) -> str:
                return "high"

            def set_configuration(self, config_val: int) -> bool:
                return True

            def run_test(self, test_id: int, params: TestParams) -> TestResult:
                return TestResult(
                    test_id=test_id,
                    test_name="min",
                    status=TestStatus.PASS,
                    duration_secs=0.001,
                )

        # Incomplete backend omitting claimed_interface cannot be instantiated
        with self.assertRaises(TypeError):
            # pyrefly: ignore[bad-instantiation]
            IncompleteBackend()

        # Implementing claimed_interface allows clean instantiation and usage
        class CompleteBackend(IncompleteBackend):
            @contextlib.contextmanager
            def claimed_interface(
                self, ifnum: int
            ) -> collections.abc.Iterator[None]:
                yield

        backend_inst = CompleteBackend()
        with backend_inst.claimed_interface(0):
            pass


class TestParseLoopCount(unittest.TestCase):
    """Tests for _parse_loop_count CLI argument parsing."""

    def test_parse_loop_count_valid_integers(self) -> None:
        self.assertEqual(cli._parse_loop_count("1"), 1)
        self.assertEqual(cli._parse_loop_count("100"), 100)
        self.assertEqual(cli._parse_loop_count("0"), 0)

    def test_forever_and_infinite(self) -> None:
        self.assertEqual(cli._parse_loop_count("forever"), 0)
        self.assertEqual(cli._parse_loop_count("FOREVER"), 0)
        self.assertEqual(cli._parse_loop_count("infinite"), 0)
        self.assertEqual(cli._parse_loop_count("Infinite"), 0)

    def test_invalid_values(self) -> None:
        with self.assertRaises(argparse.ArgumentTypeError):
            cli._parse_loop_count("-1")
        with self.assertRaises(argparse.ArgumentTypeError):
            cli._parse_loop_count("invalid")


class TestMaxPacketExtraction(unittest.TestCase):
    """Tests for wMaxPacketSize extraction from descriptors and sysfs."""

    def test_find_endpoints_extracts_maxpacket(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123

        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                if ctrl.bRequestType & 0x80 and ctrl.bRequest == 0x06:
                    desc_type = (ctrl.wValue >> 8) & 0xFF
                    if desc_type == 0x02:
                        to_copy = min(int(ctrl.wLength), len(MOCK_CONFIG2_DESC))
                        buf = ctypes.cast(
                            ctrl.data, ctypes.POINTER(ctypes.c_char * to_copy)
                        )
                        buf.contents.raw = MOCK_CONFIG2_DESC[:to_copy]
                        return to_copy
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            dev._find_endpoints(config_val=2)
            self.assertEqual(dev._maxpacket, 512)

    def test_sysfs_extracts_maxpacket(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        with tempfile.TemporaryDirectory() as tmpdir:
            # Create sysfs structure: 1-1:2.0/ep_01, 1-1:2.0/ep_81
            intf_dir = os.path.join(tmpdir, "1-1:2.0")
            ep_out = os.path.join(intf_dir, "ep_01")
            ep_in = os.path.join(intf_dir, "ep_81")
            os.makedirs(ep_out)
            os.makedirs(ep_in)

            with open(os.path.join(ep_out, "type"), "w", encoding="utf-8") as f:
                f.write("bulk\n")
            with open(
                os.path.join(ep_out, "bEndpointAddress"), "w", encoding="utf-8"
            ) as f:
                f.write("01\n")
            with open(
                os.path.join(ep_out, "wMaxPacketSize"), "w", encoding="utf-8"
            ) as f:
                f.write("0400\n")  # 1024 bytes (SuperSpeed)

            with open(os.path.join(ep_in, "type"), "w", encoding="utf-8") as f:
                f.write("bulk\n")
            with open(
                os.path.join(ep_in, "bEndpointAddress"), "w", encoding="utf-8"
            ) as f:
                f.write("81\n")
            with open(
                os.path.join(ep_in, "wMaxPacketSize"), "w", encoding="utf-8"
            ) as f:
                f.write("0400\n")

            out_ep, in_ep, ifnum = dev._parse_endpoints_from_sysfs(
                tmpdir, curr_cfg=2
            )
            self.assertEqual(out_ep, 1)
            self.assertEqual(in_ep, 0x81)
            self.assertEqual(ifnum, 0)
            self.assertEqual(dev._maxpacket, 1024)

    def test_run_bulk_loopback_honors_discovered_maxpacket(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        dev.speed_name = "unknown"
        dev._maxpacket = 512
        dev.current_config = 2

        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                return 0
            if request == ioctl.USBDEVFS_BULK:
                bulk = arg_ptr._obj
                if bulk.ep & 0x80:
                    in_buf_ptr = ctypes.cast(
                        bulk.data, ctypes.POINTER(ctypes.c_char * bulk.len)
                    )
                    in_buf_ptr.contents.raw = bytes(
                        (j + 0) % 256 for j in range(bulk.len)
                    )
                return int(bulk.len)
            return 0

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(dev, "_find_endpoints", return_value=(1, 0x81, 0)):
            with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
                params = TestParams(iterations=1, length=512)
                res = dev.run_bulk_loopback(
                    params, length_vary=False, test_id=9
                )
                self.assertEqual(res.status, TestStatus.PASS)


class TestResetUsbDevice(unittest.TestCase):
    """Tests for reset_usb_device issuing USBDEVFS_RESET."""

    def _reset(self, ioctl_ret: int, err: int = 0) -> tuple[bool, MagicMock]:
        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = ioctl_ret
        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch("os.open", return_value=42) as mock_open,
            patch("os.close") as mock_close,
            patch("ctypes.get_errno", return_value=err),
        ):
            try:
                return ioctl.reset_usb_device("/dev/bus/usb/003/005"), mock_cdll
            finally:
                mock_open.assert_called_once_with(
                    "/dev/bus/usb/003/005", os.O_RDWR
                )
                mock_close.assert_called_once_with(42)

    def test_reset_in_place(self) -> None:
        reenumerated, mock_cdll = self._reset(ioctl_ret=0)
        self.assertFalse(reenumerated)
        mock_cdll.ioctl.assert_called_once_with(42, ioctl.USBDEVFS_RESET, 0)

    def test_enodev_reports_reenumeration(self) -> None:
        reenumerated, _ = self._reset(ioctl_ret=-1, err=errno.ENODEV)
        self.assertTrue(reenumerated)

    def test_other_errors_raise(self) -> None:
        with self.assertRaises(OSError) as ctx:
            self._reset(ioctl_ret=-1, err=errno.EBUSY)
        self.assertEqual(ctx.exception.errno, errno.EBUSY)

    def test_usbdevfs_reset_request_number(self) -> None:
        # _IO('U', 20) from <linux/usbdevice_fs.h>.
        self.assertEqual(ioctl.USBDEVFS_RESET, 0x5514)


class TestIoctlBackendTestMode(unittest.TestCase):
    """Tests for USB 2.0 USB_DEVICE_TEST_MODE control transfer checks."""

    def test_reset_device_success_and_failure(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        with self.assertRaises(RuntimeError):
            dev.reset_device()

        dev._fd = 123
        dev.is_open = True
        dev._maxpacket = 512

        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = 0
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            self.assertTrue(dev.reset_device())
            self.assertIsNone(dev._maxpacket)
            mock_cdll.ioctl.assert_called_once_with(
                123, ioctl.USBDEVFS_RESET, 0
            )

        mock_cdll.reset_mock()
        dev._maxpacket = 512
        mock_cdll.ioctl.return_value = -1
        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch("ctypes.get_errno", return_value=errno.ENODEV),
        ):
            self.assertTrue(dev.reset_device())
            self.assertIsNone(dev._maxpacket)

        mock_cdll.reset_mock()
        mock_cdll.ioctl.return_value = -1
        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch("ctypes.get_errno", return_value=errno.EBUSY),
        ):
            self.assertFalse(dev.reset_device())

    def test_run_test_mode_negative_all_stall_and_recover(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        with self.assertRaises(RuntimeError):
            dev.run_test_mode_negative()

        dev._fd = 123
        dev.is_open = True

        mock_cdll = MagicMock()
        seen_requests: list[tuple[int, int, int, int, int]] = []

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            self.assertEqual(fd, 123)
            self.assertEqual(request, ioctl.USBDEVFS_CONTROL)
            ctrl = arg_ptr._obj
            seen_requests.append(
                (
                    ctrl.bRequestType,
                    ctrl.bRequest,
                    ctrl.wValue,
                    ctrl.wIndex,
                    ctrl.wLength,
                )
            )
            if ctrl.bRequest == 0x08:  # GET_CONFIGURATION
                buf = (ctypes.c_char * 1).from_address(ctrl.data)
                buf[0] = b"\x01"
                return 1
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch("ctypes.get_errno", return_value=errno.EPIPE),
        ):
            res = dev.run_test_mode_negative(params=TestParams(iterations=2))
            self.assertEqual(res.status, TestStatus.PASS)
            self.assertEqual(res.iterations_completed, 2)
            # 6 negative requests + 1 GET_CONFIGURATION recovery check per
            # iteration
            self.assertEqual(len(seen_requests), 14)
            expected_iter = [
                (0x00, 0x03, ioctl.USB_DEVICE_TEST_MODE, 0x0000, 0),
                (0x00, 0x03, ioctl.USB_DEVICE_TEST_MODE, 0x0600, 0),
                (0x00, 0x03, ioctl.USB_DEVICE_TEST_MODE, 0xC000, 0),
                (0x00, 0x03, ioctl.USB_DEVICE_TEST_MODE, 0x0101, 0),
                (0x00, 0x01, ioctl.USB_DEVICE_TEST_MODE, 0x0000, 0),
                (0x00, 0x01, ioctl.USB_DEVICE_TEST_MODE, 0x0100, 0),
                (0x80, 0x08, 0x0000, 0x0000, 1),
            ]
            self.assertEqual(seen_requests[:7], expected_iter)

    def test_run_test_mode_negative_unexpected_success_fails(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True

        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = 0

        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            res = dev.run_test_mode_negative()
            self.assertEqual(res.status, TestStatus.FAIL)
            self.assertIn("unexpectedly succeeded", res.error_message or "")

    def test_run_test_mode_negative_wrong_errno_fails(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True

        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = -1

        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch("ctypes.get_errno", return_value=errno.ETIMEDOUT),
        ):
            res = dev.run_test_mode_negative()
            self.assertEqual(res.status, TestStatus.FAIL)
            self.assertIn("expected errno", res.error_message or "")

    def test_run_test_mode_negative_recovery_failure(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True

        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = -1

        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch("ctypes.get_errno", return_value=errno.EPIPE),
        ):
            res = dev.run_test_mode_negative()
            self.assertEqual(res.status, TestStatus.FAIL)
            self.assertIn("EP0 unresponsive", res.error_message or "")

    def test_run_test_mode_valid_selectors_with_reset(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        with self.assertRaises(RuntimeError):
            dev.run_test_mode()

        dev._fd = 123
        dev.is_open = True

        for selector in ioctl.UsbTestModeSelector:
            with self.subTest(selector=selector):
                mock_cdll = MagicMock()
                calls: list[tuple[int, int, int, int]] = []

                def ioctl_side_effect(
                    fd: int,
                    request: int,
                    arg_ptr: Any,
                    calls_ref: list[tuple[int, int, int, int]] = calls,
                ) -> int:
                    if request == ioctl.USBDEVFS_CONTROL:
                        ctrl = arg_ptr._obj
                        calls_ref.append(
                            (
                                ctrl.bRequestType,
                                ctrl.bRequest,
                                ctrl.wValue,
                                ctrl.wIndex,
                            )
                        )
                        return 0
                    if request == ioctl.USBDEVFS_RESET:
                        calls_ref.append((request, 0, 0, 0))
                        return 0
                    return -1

                mock_cdll.ioctl.side_effect = ioctl_side_effect
                with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
                    res = dev.run_test_mode(selector=selector, reset_after=True)
                    self.assertEqual(res.status, TestStatus.PASS)
                    self.assertEqual(res.iterations_completed, 1)
                    self.assertEqual(
                        calls,
                        [
                            (
                                0x00,
                                0x03,
                                ioctl.USB_DEVICE_TEST_MODE,
                                int(selector) << 8,
                            ),
                            (ioctl.USBDEVFS_RESET, 0, 0, 0),
                        ],
                    )

    def test_context_manager_enter_and_exit(self) -> None:
        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = 0
        with (
            patch("os.open", return_value=123) as mock_open,
            patch("os.close") as mock_close,
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
        ):
            with ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002") as dev:
                self.assertTrue(dev.is_open)
                self.assertEqual(dev._fd, 123)
                mock_open.assert_called_once_with(
                    "/dev/bus/usb/001/002", os.O_RDWR
                )
            self.assertFalse(dev.is_open)
            self.assertIsNone(dev._fd)
            mock_close.assert_called_once_with(123)

    def test_run_test_mode_custom_reset_callback(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True

        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = 0
        callback_called = False

        def custom_reset() -> None:
            nonlocal callback_called
            callback_called = True

        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            res = dev.run_test_mode(
                selector=ioctl.UsbTestModeSelector.TEST_PACKET,
                reset_callback=custom_reset,
            )
            self.assertEqual(res.status, TestStatus.PASS)
            self.assertTrue(callback_called)
            # Only USBDEVFS_CONTROL should be called, not USBDEVFS_RESET
            self.assertEqual(mock_cdll.ioctl.call_count, 1)

        def failing_reset() -> None:
            raise RuntimeError("hub port power-cycle failed")

        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            res = dev.run_test_mode(
                selector=ioctl.UsbTestModeSelector.TEST_PACKET,
                reset_callback=failing_reset,
            )
            self.assertEqual(res.status, TestStatus.FAIL)
            self.assertIn(
                "Port reset callback failed after entering TEST_PACKET",
                res.error_message or "",
            )
            self.assertIn(
                "hub port power-cycle failed", res.error_message or ""
            )

    def test_run_test_mode_invalid_selector_raises_value_error(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True

        for invalid in (0, 6, 0x40, 0xC0, -1):
            with self.subTest(invalid=invalid):
                with self.assertRaises(ValueError):
                    dev.run_test_mode(selector=invalid)

    def test_run_test_mode_control_or_reset_failure(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True

        # 1. Control transfer failure
        mock_cdll = MagicMock()
        mock_cdll.ioctl.return_value = -1
        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch("ctypes.get_errno", return_value=errno.EPIPE),
        ):
            res = dev.run_test_mode(selector=ioctl.UsbTestModeSelector.TEST_J)
            self.assertEqual(res.status, TestStatus.FAIL)
            self.assertIn("SET_FEATURE", res.error_message or "")

        # 2. USBDEVFS_RESET failure after control transfer succeeds
        def ioctl_reset_fails(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                return 0
            return -1

        mock_cdll.ioctl.side_effect = ioctl_reset_fails
        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch("ctypes.get_errno", return_value=errno.EBUSY),
        ):
            res = dev.run_test_mode(
                selector=ioctl.UsbTestModeSelector.TEST_K,
                reset_after=True,
            )
            self.assertEqual(res.status, TestStatus.FAIL)
            self.assertIn("USBDEVFS_RESET failed", res.error_message or "")


class TestInterruptEndpointSupport(unittest.TestCase):
    """Tests interrupt endpoint discovery, routing, and userspace test cases 37-43."""

    def test_usbdevfs_urb_layout_and_ioctls(self) -> None:
        if ctypes.sizeof(ctypes.c_void_p) == 8:
            self.assertEqual(ctypes.sizeof(ioctl.UsbdevfsUrb), 56)
            self.assertEqual(ioctl.USBDEVFS_SUBMITURB, 0x8038550A)
            self.assertEqual(ioctl.USBDEVFS_REAPURBNDELAY, 0x4008550D)
        self.assertEqual(ioctl.USBDEVFS_DISCARDURB, 0x0000550B)

    def test_parse_interrupt_endpoints_descriptor_and_sysfs(self) -> None:
        # Config (9B) + Interface 0 (9B) + Bulk OUT/IN (14B) + Intr OUT/IN (14B) = 46B
        cfg_hdr = bytes([9, 2, 46, 0, 1, 1, 0, 0xC0, 0])
        intf_desc = bytes([9, 4, 0, 0, 4, 0xFF, 0, 0, 0])
        ep_bulk_out = bytes([7, 5, 0x01, 0x02, 0x00, 0x02, 0])
        ep_bulk_in = bytes([7, 5, 0x81, 0x02, 0x00, 0x02, 0])
        ep_intr_out = bytes([7, 5, 0x02, 0x03, 0x00, 0x02, 1])
        ep_intr_in = bytes([7, 5, 0x82, 0x03, 0x00, 0x02, 1])
        raw_cfg = (
            cfg_hdr
            + intf_desc
            + ep_bulk_out
            + ep_bulk_in
            + ep_intr_out
            + ep_intr_in
        )

        self.assertEqual(
            ioctl.parse_endpoints_from_config_descriptor(
                raw_cfg, xfer_type=ioctl.USB_ENDPOINT_XFER_BULK
            ),
            (0x01, 0x81, 0),
        )
        self.assertEqual(
            ioctl.parse_endpoints_from_config_descriptor(
                raw_cfg, xfer_type=ioctl.USB_ENDPOINT_XFER_INT
            ),
            (0x02, 0x82, 0),
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            intf_dir = os.path.join(tmpdir, "1-2:1.0")
            os.makedirs(intf_dir)
            for name, ep_type, addr, mps in (
                ("ep_01", "Bulk", "01", "0400"),
                ("ep_81", "Bulk", "81", "0400"),
                ("ep_02", "Interrupt", "02", "0200"),
                ("ep_82", "Interrupt", "82", "0200"),
            ):
                ep_dir = os.path.join(intf_dir, name)
                os.makedirs(ep_dir)
                with open(
                    os.path.join(ep_dir, "type"), "w", encoding="utf-8"
                ) as f:
                    f.write(f"{ep_type}\n")
                with open(
                    os.path.join(ep_dir, "bEndpointAddress"),
                    "w",
                    encoding="utf-8",
                ) as f:
                    f.write(f"{addr}\n")
                with open(
                    os.path.join(ep_dir, "wMaxPacketSize"),
                    "w",
                    encoding="utf-8",
                ) as f:
                    f.write(f"{mps}\n")

            dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
            out_ep, in_ep, ifnum = dev._parse_endpoints_from_sysfs(
                tmpdir, curr_cfg=1, xfer_type=ioctl.USB_ENDPOINT_XFER_INT
            )
            self.assertEqual((out_ep, in_ep, ifnum), (0x02, 0x82, 0))
            self.assertEqual(dev._intr_maxpacket, 512)
            self.assertIsNone(dev._maxpacket)

    def test_runner_both_mode_routes_interrupt_tests(self) -> None:
        mock_backend = MagicMock(spec=backend.USBTestBackend)
        mock_backend.is_open = True
        mock_backend.device_path = "/dev/bus/usb/001/002"
        mock_backend.speed_name = "super"
        mock_backend.get_num_configurations.return_value = 2
        mock_backend.set_configuration.return_value = True

        config_log: list[tuple[str, int]] = []

        def fake_set_config(cfg: int) -> bool:
            config_log.append(("cfg", cfg))
            return True

        def fake_run_test(tid: int, _params: TestParams) -> TestResult:
            config_log.append(("test", tid))
            return TestResult(
                test_id=tid,
                test_name=f"Test {tid}",
                status=TestStatus.PASS,
                duration_secs=0.01,
            )

        mock_backend.set_configuration.side_effect = fake_set_config
        mock_backend.run_test.side_effect = fake_run_test

        runner = TestRunner(
            backend=mock_backend,
            params=TestParams(iterations=1),
            mode="both",
            quiet=True,
        )
        results = runner.run([0, 1, 37, 38, 39, 40, 41, 42, 43])
        self.assertEqual(len(results), 10)
        self.assertEqual(
            config_log,
            [
                ("cfg", 1),
                ("test", 0),
                ("test", 1),
                ("test", 41),
                ("test", 42),
                ("test", 43),
                ("cfg", 2),
                ("test", 0),
                ("test", 37),
                ("test", 38),
                ("test", 39),
                ("test", 40),
            ],
        )

    def test_run_interrupt_loopback_dispatch(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        dev.speed_name = "super"
        dev._intr_maxpacket = 512

        out_sizes: list[int] = []
        last_out_payload = b""
        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            nonlocal last_out_payload
            if request in (
                ioctl.USBDEVFS_CLAIMINTERFACE,
                ioctl.USBDEVFS_RELEASEINTERFACE,
                ioctl.USBDEVFS_IOCTL,
            ):
                return 0
            if request == ioctl.USBDEVFS_BULK:
                xfer = arg_ptr._obj
                if xfer.ep == 0x02:
                    out_len: int = xfer.len
                    out_sizes.append(out_len)
                    last_out_payload = (
                        ctypes.string_at(xfer.data, out_len)
                        if out_len > 0
                        else b""
                    )
                    return out_len
                if xfer.ep == 0x82:
                    if last_out_payload:
                        ctypes.memmove(
                            xfer.data, last_out_payload, len(last_out_payload)
                        )
                    return len(last_out_payload)
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        # A length distinct from the 512-byte interrupt wMaxPacketSize
        # separates the fixed, short, and ZLP transfer sizes.
        params = TestParams(iterations=3, length=300, vary=128)
        expected_sizes = {
            37: [300, 300, 300],  # INT_FIXED: params.length
            38: [1, 129, 257],  # INT_VARY: (i * vary) % length + 1
            39: [511, 513, 511],  # INT_SHORT: maxpacket -/+ 1
            40: [512, 512, 512],  # INT_ZLP: exactly maxpacket
        }

        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch.object(dev, "get_num_configurations", return_value=2),
            patch.object(dev, "get_configuration", return_value=2),
            patch.object(
                dev, "_find_endpoints", return_value=(0x02, 0x82, 0)
            ) as mock_find,
        ):
            for tid, sizes in expected_sizes.items():
                with self.subTest(tid=tid):
                    out_sizes.clear()
                    mock_find.reset_mock()
                    res = dev.run_test(tid, params)
                    self.assertEqual(
                        res.status, TestStatus.PASS, res.error_message
                    )
                    self.assertEqual(res.iterations_completed, 3)
                    self.assertEqual(out_sizes, sizes)
                    mock_find.assert_called_once_with(
                        config_val=2, xfer_type=ioctl.USB_ENDPOINT_XFER_INT
                    )

    def test_missing_interrupt_endpoints_skip(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        dev.speed_name = "high"

        with (
            patch.object(dev, "get_num_configurations", return_value=2),
            patch.object(dev, "get_configuration", return_value=2),
            patch.object(dev, "set_configuration", return_value=True),
            patch.object(
                dev, "_find_endpoints", return_value=(None, None, None)
            ),
        ):
            # A bulk-only configuration skips the interrupt tests...
            for tid in (37, 38, 39, 40, 41, 42, 43):
                with self.subTest(tid=tid):
                    res = dev.run_test(tid, TestParams(iterations=1))
                    self.assertEqual(res.status, TestStatus.SKIP)
            # ...but missing bulk endpoints are still an error.
            res = dev.run_test(32, TestParams(iterations=1))
            self.assertEqual(res.status, TestStatus.ERROR)

    def test_find_endpoints_caches_maxpacket_per_type_and_reset_clears(
        self,
    ) -> None:
        # Bulk endpoints advertise 512 bytes and interrupt endpoints 64 bytes.
        cfg_hdr = bytes([9, 2, 46, 0, 1, 1, 0, 0xC0, 0])
        intf_desc = bytes([9, 4, 0, 0, 4, 0xFF, 0, 0, 0])
        ep_bulk_out = bytes([7, 5, 0x01, 0x02, 0x00, 0x02, 0])
        ep_bulk_in = bytes([7, 5, 0x81, 0x02, 0x00, 0x02, 0])
        ep_intr_out = bytes([7, 5, 0x02, 0x03, 0x40, 0x00, 1])
        ep_intr_in = bytes([7, 5, 0x82, 0x03, 0x40, 0x00, 1])
        raw_cfg = (
            cfg_hdr
            + intf_desc
            + ep_bulk_out
            + ep_bulk_in
            + ep_intr_out
            + ep_intr_in
        )

        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                to_copy = min(int(ctrl.wLength), len(raw_cfg))
                buf = ctypes.cast(
                    ctrl.data, ctypes.POINTER(ctypes.c_char * to_copy)
                )
                buf.contents.raw = raw_cfg[:to_copy]
                return to_copy
            if request == ioctl.USBDEVFS_RESET:
                return 0
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with patch.object(ioctl, "_get_libc", return_value=mock_cdll):
            self.assertEqual(
                dev._find_endpoints(
                    config_val=1, xfer_type=ioctl.USB_ENDPOINT_XFER_INT
                ),
                (0x02, 0x82, 0),
            )
            self.assertEqual(dev._intr_maxpacket, 64)
            self.assertIsNone(dev._maxpacket)

            self.assertEqual(dev._find_endpoints(config_val=1), (0x01, 0x81, 0))
            self.assertEqual(dev._maxpacket, 512)
            self.assertEqual(dev._intr_maxpacket, 64)

            self.assertTrue(dev.reset_device())
            self.assertIsNone(dev._maxpacket)
            self.assertIsNone(dev._intr_maxpacket)

    def test_find_endpoints_skips_maxpacket_for_incomplete_pair(self) -> None:
        # Only an Interrupt OUT endpoint: no complete pair, so nothing is cached
        # and the sysfs fallback is consulted.
        cfg_hdr = bytes([9, 2, 25, 0, 1, 1, 0, 0xC0, 0])
        intf_desc = bytes([9, 4, 0, 0, 1, 0xFF, 0, 0, 0])
        ep_intr_out = bytes([7, 5, 0x02, 0x03, 0x40, 0x00, 1])
        raw_cfg = cfg_hdr + intf_desc + ep_intr_out

        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                to_copy = min(int(ctrl.wLength), len(raw_cfg))
                buf = ctypes.cast(
                    ctrl.data, ctypes.POINTER(ctypes.c_char * to_copy)
                )
                buf.contents.raw = raw_cfg[:to_copy]
                return to_copy
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch.object(
                dev, "_get_sysfs_device_path", return_value=None
            ) as mock_sysfs,
        ):
            ep_out, ep_in, _ = dev._find_endpoints(
                config_val=1, xfer_type=ioctl.USB_ENDPOINT_XFER_INT
            )
        self.assertIsNone(ep_in)
        self.assertIsNone(dev._intr_maxpacket)
        mock_sysfs.assert_called_once()

    def test_default_maxpacket_speed_fallbacks(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        cases = (
            (ioctl.USB_ENDPOINT_XFER_INT, "low", 8),
            (ioctl.USB_ENDPOINT_XFER_INT, "full", 64),
            (ioctl.USB_ENDPOINT_XFER_INT, "high", 512),
            (ioctl.USB_ENDPOINT_XFER_INT, "super", 512),
            (ioctl.USB_ENDPOINT_XFER_INT, "super-plus", 512),
            (ioctl.USB_ENDPOINT_XFER_BULK, "full", 64),
            (ioctl.USB_ENDPOINT_XFER_BULK, "high", 512),
            (ioctl.USB_ENDPOINT_XFER_BULK, "super", 1024),
            (ioctl.USB_ENDPOINT_XFER_BULK, "super-plus", 1024),
        )
        for xfer_type, speed, expected in cases:
            with self.subTest(xfer_type=xfer_type, speed=speed):
                dev.speed_name = speed
                self.assertEqual(dev._default_maxpacket(xfer_type), expected)

        # Cached values take precedence over the speed-based defaults.
        dev.speed_name = "super"
        dev._intr_maxpacket = 16
        dev._maxpacket = 256
        self.assertEqual(
            dev._default_maxpacket(ioctl.USB_ENDPOINT_XFER_INT), 16
        )
        self.assertEqual(
            dev._default_maxpacket(ioctl.USB_ENDPOINT_XFER_BULK), 256
        )

    def test_run_interrupt_source_sink_queued(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        dev._intr_maxpacket = 512

        queued_urbs: collections.deque[int] = collections.deque()
        max_in_flight = 0
        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            nonlocal max_in_flight
            if request in (
                ioctl.USBDEVFS_CLAIMINTERFACE,
                ioctl.USBDEVFS_RELEASEINTERFACE,
                ioctl.USBDEVFS_IOCTL,
            ):
                return 0
            if request == ioctl.USBDEVFS_SUBMITURB:
                urb = arg_ptr._obj
                self.assertEqual(urb.type, ioctl.USBDEVFS_URB_TYPE_INTERRUPT)
                urb.status = 0
                urb.actual_length = urb.buffer_length
                queued_urbs.append(ctypes.addressof(urb))
                max_in_flight = max(max_in_flight, len(queued_urbs))
                return 0
            if request == ioctl.USBDEVFS_REAPURBNDELAY:
                if not queued_urbs:
                    ctypes.set_errno(errno.EAGAIN)
                    return -1
                arg_ptr._obj.value = queued_urbs.popleft()
                return 0
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        params = TestParams(iterations=2, length=1024, sglen=4)

        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch.object(select, "poll", return_value=_timing_out_poller()),
            patch.object(dev, "get_configuration", return_value=1),
            patch.object(dev, "_find_endpoints", return_value=(0x02, 0x82, 0)),
        ):
            res = dev.run_test(41, params)
            self.assertEqual(res.status, TestStatus.PASS, res.error_message)
            self.assertEqual(res.iterations_completed, 2)
            self.assertEqual(res.bytes_transferred, 2 * 2 * 4 * 1024)
        # Both IN and OUT pipes stay pipelined concurrently (4 IN + 4 OUT).
        self.assertEqual(max_in_flight, 8)
        self.assertEqual(dev._orphaned_urbs, {})

    def test_run_interrupt_source_sink_queued_failure_paths(self) -> None:
        cases = (
            ("urb_status", -errno.EPROTO, None, os.strerror(errno.EPROTO)),
            ("zero_in", 0, 0, "returned 0 bytes"),
            ("short_out", 0, 256, "was short"),
        )
        for case_name, urb_status, override_len, expected_substr in cases:
            with self.subTest(case=case_name):
                dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
                dev._fd = 123
                dev.is_open = True
                dev._intr_maxpacket = 512

                queued_urbs: collections.deque[int] = collections.deque()
                mock_cdll = MagicMock()

                def ioctl_side_effect(
                    fd: int,
                    request: int,
                    arg_ptr: Any,
                    *,
                    _case_name: str = case_name,
                    _urb_status: int = urb_status,
                    _override_len: int | None = override_len,
                    _queued: collections.deque[int] = queued_urbs,
                ) -> int:
                    if request in (
                        ioctl.USBDEVFS_CLAIMINTERFACE,
                        ioctl.USBDEVFS_RELEASEINTERFACE,
                        ioctl.USBDEVFS_IOCTL,
                        ioctl.USBDEVFS_CLEAR_HALT,
                        ioctl.USBDEVFS_DISCARDURB,
                    ):
                        return 0
                    if request == ioctl.USBDEVFS_SUBMITURB:
                        urb = arg_ptr._obj
                        urb.status = _urb_status
                        if _override_len is not None and (
                            (_case_name == "zero_in" and urb.endpoint == 0x82)
                            or (
                                _case_name == "short_out"
                                and urb.endpoint == 0x02
                            )
                        ):
                            urb.actual_length = _override_len
                        else:
                            urb.actual_length = urb.buffer_length
                        _queued.append(ctypes.addressof(urb))
                        return 0
                    if request == ioctl.USBDEVFS_REAPURBNDELAY:
                        if not _queued:
                            ctypes.set_errno(errno.EAGAIN)
                            return -1
                        arg_ptr._obj.value = _queued.popleft()
                        return 0
                    return -1

                mock_cdll.ioctl.side_effect = ioctl_side_effect
                params = TestParams(iterations=1, length=1024, sglen=2)

                with (
                    patch.object(ioctl, "_get_libc", return_value=mock_cdll),
                    patch.object(
                        select, "poll", return_value=_timing_out_poller()
                    ),
                    patch.object(dev, "get_configuration", return_value=1),
                    patch.object(
                        dev, "_find_endpoints", return_value=(0x02, 0x82, 0)
                    ),
                ):
                    res = dev.run_test(41, params)
                self.assertEqual(res.status, TestStatus.FAIL)
                assert res.error_message is not None
                self.assertIn(expected_substr, res.error_message)
                self.assertEqual(dev._orphaned_urbs, {})

    def test_run_interrupt_unlink(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        dev._intr_maxpacket = 512

        queued_urbs: collections.deque[int] = collections.deque()
        discard_count = 0
        recovery_eps: list[int] = []
        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            nonlocal discard_count
            if request in (
                ioctl.USBDEVFS_CLAIMINTERFACE,
                ioctl.USBDEVFS_RELEASEINTERFACE,
                ioctl.USBDEVFS_IOCTL,
            ):
                return 0
            if request == ioctl.USBDEVFS_SUBMITURB:
                urb = arg_ptr._obj
                self.assertEqual(urb.type, ioctl.USBDEVFS_URB_TYPE_INTERRUPT)
                queued_urbs.append(ctypes.addressof(urb))
                return 0
            if request == ioctl.USBDEVFS_DISCARDURB:
                discard_count += 1
                urb = arg_ptr._obj
                urb.status = -errno.ENOENT
                urb.actual_length = 0
                return 0
            if request == ioctl.USBDEVFS_REAPURBNDELAY:
                if not queued_urbs:
                    ctypes.set_errno(errno.EAGAIN)
                    return -1
                arg_ptr._obj.value = queued_urbs.popleft()
                return 0
            if request == ioctl.USBDEVFS_BULK:
                xfer = arg_ptr._obj
                recovery_eps.append(int(xfer.ep))
                bulk_len: int = xfer.len
                return bulk_len
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        params = TestParams(iterations=2, length=1024, sglen=4)

        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch.object(select, "poll", return_value=_timing_out_poller()),
            patch.object(dev, "get_configuration", return_value=1),
            patch.object(dev, "_find_endpoints", return_value=(0x02, 0x82, 0)),
        ):
            res = dev.run_test(42, params)
            self.assertEqual(res.status, TestStatus.PASS, res.error_message)
            self.assertEqual(res.iterations_completed, 2)
            self.assertEqual(res.bytes_transferred, 2 * 2 * 512)
        self.assertEqual(discard_count, 2 * 2 * 4)
        self.assertEqual(recovery_eps, [0x02, 0x82, 0x02, 0x82])
        self.assertEqual(dev._orphaned_urbs, {})

    def test_run_interrupt_unlink_drains_late_orphaned_urb(self) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        dev._intr_maxpacket = 512

        stale_addr = 0xDEADBEEF
        dev._orphaned_urbs[stale_addr] = object()
        reap_queue: collections.deque[int] = collections.deque([stale_addr])
        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request in (
                ioctl.USBDEVFS_CLAIMINTERFACE,
                ioctl.USBDEVFS_RELEASEINTERFACE,
                ioctl.USBDEVFS_IOCTL,
            ):
                return 0
            if request == ioctl.USBDEVFS_SUBMITURB:
                reap_queue.append(ctypes.addressof(arg_ptr._obj))
                return 0
            if request == ioctl.USBDEVFS_DISCARDURB:
                urb = arg_ptr._obj
                urb.status = -errno.ENOENT
                urb.actual_length = 0
                return 0
            if request == ioctl.USBDEVFS_REAPURBNDELAY:
                if not reap_queue:
                    ctypes.set_errno(errno.EAGAIN)
                    return -1
                arg_ptr._obj.value = reap_queue.popleft()
                return 0
            if request == ioctl.USBDEVFS_BULK:
                return int(arg_ptr._obj.len)
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        params = TestParams(iterations=1, length=1024, sglen=2)

        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch.object(select, "poll", return_value=_timing_out_poller()),
            patch.object(dev, "get_configuration", return_value=1),
            patch.object(dev, "_find_endpoints", return_value=(0x02, 0x82, 0)),
        ):
            res = dev.run_test(42, params)
        self.assertEqual(res.status, TestStatus.PASS, res.error_message)
        self.assertEqual(dev._orphaned_urbs, {})

    def test_run_interrupt_unlink_mid_batch_submit_failure_cancels_prior_urbs(
        self,
    ) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        dev._intr_maxpacket = 512

        submitted: list[int] = []
        discarded: list[int] = []
        reap_queue: collections.deque[int] = collections.deque()
        cleared_eps: list[int] = []
        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            if request in (
                ioctl.USBDEVFS_CLAIMINTERFACE,
                ioctl.USBDEVFS_RELEASEINTERFACE,
                ioctl.USBDEVFS_IOCTL,
            ):
                return 0
            if request == ioctl.USBDEVFS_CLEAR_HALT:
                cleared_eps.append(int(arg_ptr._obj.value))
                return 0
            if request == ioctl.USBDEVFS_SUBMITURB:
                if len(submitted) == 2:
                    ctypes.set_errno(errno.ENOMEM)
                    return -1
                addr = ctypes.addressof(arg_ptr._obj)
                submitted.append(addr)
                reap_queue.append(addr)
                return 0
            if request == ioctl.USBDEVFS_DISCARDURB:
                discarded.append(ctypes.addressof(arg_ptr._obj))
                return 0
            if request == ioctl.USBDEVFS_REAPURBNDELAY:
                if not reap_queue:
                    ctypes.set_errno(errno.EAGAIN)
                    return -1
                arg_ptr._obj.value = reap_queue.popleft()
                return 0
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        params = TestParams(iterations=1, length=1024, sglen=4)

        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch.object(select, "poll", return_value=_timing_out_poller()),
            patch.object(dev, "get_configuration", return_value=1),
            patch.object(dev, "_find_endpoints", return_value=(0x02, 0x82, 0)),
        ):
            res = dev.run_test(42, params)
        self.assertEqual(res.status, TestStatus.FAIL)
        assert res.error_message is not None
        self.assertIn("SUBMITURB (slot 2)", res.error_message)
        self.assertIn(os.strerror(errno.ENOMEM), res.error_message)
        self.assertEqual(sorted(discarded), sorted(submitted))
        self.assertEqual(cleared_eps, [0x02, 0x82])
        self.assertEqual(dev._orphaned_urbs, {})

    def test_run_interrupt_unlink_batch_failure_paths(self) -> None:
        cases = (
            (
                "unexpected_status",
                f"{-errno.EPROTO} ({os.strerror(errno.EPROTO)})",
            ),
            ("discard_error", "DISCARDURB failed"),
            ("reap_timeout", "unlink reap timed out"),
        )
        for case_name, expected_substr in cases:
            with self.subTest(case=case_name):
                dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
                dev._fd = 123
                dev.is_open = True
                dev._intr_maxpacket = 512

                queued_urbs: collections.deque[int] = collections.deque()
                mock_cdll = MagicMock()

                def ioctl_side_effect(
                    fd: int,
                    request: int,
                    arg_ptr: Any,
                    *,
                    _case_name: str = case_name,
                    _queued: collections.deque[int] = queued_urbs,
                ) -> int:
                    if request in (
                        ioctl.USBDEVFS_CLAIMINTERFACE,
                        ioctl.USBDEVFS_RELEASEINTERFACE,
                        ioctl.USBDEVFS_IOCTL,
                        ioctl.USBDEVFS_CLEAR_HALT,
                    ):
                        return 0
                    if request == ioctl.USBDEVFS_SUBMITURB:
                        _queued.append(ctypes.addressof(arg_ptr._obj))
                        return 0
                    if request == ioctl.USBDEVFS_DISCARDURB:
                        if _case_name == "discard_error":
                            ctypes.set_errno(errno.EIO)
                            return -1
                        urb = arg_ptr._obj
                        urb.status = (
                            -errno.EPROTO
                            if _case_name == "unexpected_status"
                            else -errno.ENOENT
                        )
                        urb.actual_length = 0
                        return 0
                    if request == ioctl.USBDEVFS_REAPURBNDELAY:
                        if _case_name == "reap_timeout" or not _queued:
                            ctypes.set_errno(errno.EAGAIN)
                            return -1
                        arg_ptr._obj.value = _queued.popleft()
                        return 0
                    return -1

                mock_cdll.ioctl.side_effect = ioctl_side_effect
                params = TestParams(iterations=1, length=1024, sglen=2)

                with (
                    patch.object(ioctl, "_get_libc", return_value=mock_cdll),
                    patch.object(
                        select, "poll", return_value=_timing_out_poller()
                    ),
                    patch.object(dev, "get_configuration", return_value=1),
                    patch.object(
                        dev, "_find_endpoints", return_value=(0x02, 0x82, 0)
                    ),
                ):
                    res = dev.run_test(42, params)
                self.assertEqual(res.status, TestStatus.FAIL)
                assert res.error_message is not None
                self.assertIn(expected_substr, res.error_message)

    def test_run_interrupt_unlink_recovery_failure_paths(self) -> None:
        cases = (
            ("out_short", 0x02, 256, 0, "recovery short write"),
            ("in_zero", 0x82, 0, 0, "recovery zero read"),
            ("bulk_error", 0x02, -1, errno.EPIPE, os.strerror(errno.EPIPE)),
        )
        for case_name, fail_ep, fail_ret, fail_errno, expected_substr in cases:
            with self.subTest(case=case_name):
                dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
                dev._fd = 123
                dev.is_open = True
                dev._intr_maxpacket = 512

                queued_urbs: collections.deque[int] = collections.deque()
                mock_cdll = MagicMock()

                def ioctl_side_effect(
                    fd: int,
                    request: int,
                    arg_ptr: Any,
                    *,
                    _fail_ep: int = fail_ep,
                    _fail_ret: int = fail_ret,
                    _fail_errno: int = fail_errno,
                    _queued: collections.deque[int] = queued_urbs,
                ) -> int:
                    if request in (
                        ioctl.USBDEVFS_CLAIMINTERFACE,
                        ioctl.USBDEVFS_RELEASEINTERFACE,
                        ioctl.USBDEVFS_IOCTL,
                        ioctl.USBDEVFS_CLEAR_HALT,
                    ):
                        return 0
                    if request == ioctl.USBDEVFS_SUBMITURB:
                        _queued.append(ctypes.addressof(arg_ptr._obj))
                        return 0
                    if request == ioctl.USBDEVFS_DISCARDURB:
                        urb = arg_ptr._obj
                        urb.status = -errno.ENOENT
                        urb.actual_length = 0
                        return 0
                    if request == ioctl.USBDEVFS_REAPURBNDELAY:
                        if not _queued:
                            ctypes.set_errno(errno.EAGAIN)
                            return -1
                        arg_ptr._obj.value = _queued.popleft()
                        return 0
                    if request == ioctl.USBDEVFS_BULK:
                        xfer = arg_ptr._obj
                        if int(xfer.ep) == _fail_ep:
                            if _fail_errno:
                                ctypes.set_errno(_fail_errno)
                            return _fail_ret
                        return int(xfer.len)
                    return -1

                mock_cdll.ioctl.side_effect = ioctl_side_effect
                params = TestParams(iterations=1, length=1024, sglen=2)

                with (
                    patch.object(ioctl, "_get_libc", return_value=mock_cdll),
                    patch.object(
                        select, "poll", return_value=_timing_out_poller()
                    ),
                    patch.object(dev, "get_configuration", return_value=1),
                    patch.object(
                        dev, "_find_endpoints", return_value=(0x02, 0x82, 0)
                    ),
                ):
                    res = dev.run_test(42, params)
                self.assertEqual(res.status, TestStatus.FAIL)
                assert res.error_message is not None
                self.assertIn(expected_substr, res.error_message)
                self.assertEqual(dev._orphaned_urbs, {})

    def test_run_interrupt_source_sink_queued_keeps_unreturned_urbs(
        self,
    ) -> None:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        dev._intr_maxpacket = 512

        submitted_urbs: list[int] = []
        discarded = False
        reaped_on_cancel: list[int] = []
        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            nonlocal discarded
            if request in (
                ioctl.USBDEVFS_CLAIMINTERFACE,
                ioctl.USBDEVFS_RELEASEINTERFACE,
                ioctl.USBDEVFS_IOCTL,
                ioctl.USBDEVFS_CLEAR_HALT,
            ):
                return 0
            if request == ioctl.USBDEVFS_DISCARDURB:
                discarded = True
                return 0
            if request == ioctl.USBDEVFS_SUBMITURB:
                submitted_urbs.append(ctypes.addressof(arg_ptr._obj))
                return 0
            if request == ioctl.USBDEVFS_REAPURBNDELAY:
                # Reap 2 URBs during cancellation; the remaining URBs stay stuck
                # in the kernel so only they should be kept in _orphaned_urbs.
                if discarded and len(reaped_on_cancel) < 2:
                    addr = submitted_urbs[len(reaped_on_cancel)]
                    reaped_on_cancel.append(addr)
                    arg_ptr._obj.value = addr
                    return 0
                ctypes.set_errno(errno.EAGAIN)
                return -1
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        params = TestParams(iterations=1, length=1024, sglen=4)

        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch.object(select, "poll", return_value=_timing_out_poller()),
            patch.object(dev, "get_configuration", return_value=1),
            patch.object(dev, "_find_endpoints", return_value=(0x02, 0x82, 0)),
        ):
            res = dev.run_test(41, params)
        self.assertEqual(res.status, TestStatus.FAIL)
        assert res.error_message is not None
        self.assertIn("Timed out", res.error_message)
        unreturned = [
            addr for addr in submitted_urbs if addr not in reaped_on_cancel
        ]
        self.assertEqual(len(unreturned), 6)
        self.assertEqual(sorted(dev._orphaned_urbs), sorted(unreturned))
        for addr, entry in dev._orphaned_urbs.items():
            assert isinstance(entry, tuple)
            self.assertEqual(len(entry), 2)
            urb, buf = entry
            self.assertEqual(ctypes.addressof(urb), addr)
            self.assertEqual(ctypes.addressof(buf), urb.buffer)

    def _run_interrupt_halt_toggle_sync_case(
        self,
        params: TestParams,
        *,
        fail_case: str | None = None,
    ) -> tuple[TestResult, list[tuple[str, int]]]:
        dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
        dev._fd = 123
        dev.is_open = True
        dev._intr_maxpacket = 512

        halted: set[int] = set()
        events: list[tuple[str, int]] = []
        set_halt_calls = 0
        clear_halt_calls = 0
        bulk_calls = 0
        mock_cdll = MagicMock()

        def ioctl_side_effect(fd: int, request: int, arg_ptr: Any) -> int:
            nonlocal set_halt_calls, clear_halt_calls, bulk_calls
            if request in (
                ioctl.USBDEVFS_CLAIMINTERFACE,
                ioctl.USBDEVFS_RELEASEINTERFACE,
                ioctl.USBDEVFS_IOCTL,
            ):
                return 0
            if request == ioctl.USBDEVFS_CONTROL:
                ctrl = arg_ptr._obj
                if ctrl.bRequest == 0x03:  # SET_FEATURE(ENDPOINT_HALT)
                    self.assertEqual(ctrl.bRequestType, 0x02)
                    self.assertEqual(ctrl.wValue, 0x00)
                    self.assertEqual(ctrl.wLength, 0)
                    ep = int(ctrl.wIndex)
                    self.assertIn(ep, (0x02, 0x82))
                    set_halt_calls += 1
                    events.append(("SET_HALT", ep))
                    if (
                        fail_case == "baseline_set_halt_error"
                        and set_halt_calls == 1
                    ):
                        ctypes.set_errno(errno.EIO)
                        return -1
                    if fail_case == "set_feature_error" and set_halt_calls == 3:
                        ctypes.set_errno(errno.EIO)
                        return -1
                    if (
                        fail_case == "in_ep_set_feature_error"
                        and set_halt_calls == 4
                    ):
                        ctypes.set_errno(errno.EIO)
                        return -1
                    halted.add(ep)
                    return 0
                if ctrl.bRequest == 0x00:  # GET_STATUS(ENDPOINT)
                    self.assertEqual(ctrl.bRequestType, 0x82)
                    self.assertEqual(ctrl.wValue, 0x00)
                    self.assertEqual(ctrl.wLength, 2)
                    ep = int(ctrl.wIndex)
                    self.assertIn(ep, (0x02, 0x82))
                    events.append(("GET_STATUS", ep))
                    is_halted = ep in halted
                    if is_halted and fail_case == "get_status_halted_error":
                        ctypes.set_errno(errno.ETIMEDOUT)
                        return -1
                    if (
                        not is_halted
                        and fail_case == "get_status_cleared_error"
                    ):
                        ctypes.set_errno(errno.EPIPE)
                        return -1
                    if (
                        not is_halted
                        and fail_case == "get_status_cleared_short_read"
                    ):
                        ctypes.memmove(ctrl.data, b"\x00", 1)
                        return 1
                    if (
                        is_halted
                        and fail_case == "get_status_halted_reserved_bits"
                    ):
                        raw = b"\x03\x00"
                    elif (
                        not is_halted
                        and fail_case == "get_status_cleared_reserved_bits"
                    ):
                        raw = b"\x00\x02"
                    else:
                        raw = b"\x01\x00" if is_halted else b"\x00\x00"
                    ctypes.memmove(ctrl.data, raw, 2)
                    return 2
            if request == ioctl.USBDEVFS_CLEAR_HALT:
                ep = int(arg_ptr._obj.value)
                clear_halt_calls += 1
                events.append(("CLEAR_HALT", ep))
                if (
                    fail_case == "baseline_clear_halt_error"
                    and clear_halt_calls == 1
                ):
                    ctypes.set_errno(errno.EIO)
                    return -1
                if fail_case == "clear_halt_error" and clear_halt_calls == 3:
                    ctypes.set_errno(errno.EIO)
                    return -1
                halted.discard(ep)
                return 0
            if request == ioctl.USBDEVFS_BULK:
                bulk_calls += 1
                xfer = arg_ptr._obj
                ep = int(xfer.ep)
                events.append(("BULK", ep))
                if bulk_calls == 1 and fail_case == "pre_halt_errno":
                    ctypes.set_errno(errno.ETIMEDOUT)
                    return -1
                if bulk_calls == 1 and fail_case == "pre_halt_short":
                    return 256
                if ep in halted:
                    if fail_case == "halted_transfer_unexpected_success":
                        return int(xfer.len)
                    ctypes.set_errno(
                        errno.EIO
                        if fail_case == "halted_transfer_wrong_errno"
                        else errno.EPIPE
                    )
                    return -1
                if bulk_calls >= 3 and fail_case == "recovery_errno":
                    ctypes.set_errno(errno.EIO)
                    return -1
                if bulk_calls >= 3 and fail_case == "recovery_short":
                    return 256
                return int(xfer.len)
            return -1

        mock_cdll.ioctl.side_effect = ioctl_side_effect
        with (
            patch.object(ioctl, "_get_libc", return_value=mock_cdll),
            patch.object(dev, "get_configuration", return_value=1),
            patch.object(dev, "_find_endpoints", return_value=(0x02, 0x82, 0)),
        ):
            res = dev.run_test(43, params)
        return res, events

    def test_run_interrupt_halt_toggle_sync(self) -> None:
        res, events = self._run_interrupt_halt_toggle_sync_case(
            TestParams(iterations=2)
        )
        self.assertEqual(res.status, TestStatus.PASS, res.error_message)
        self.assertEqual(res.iterations_completed, 2)
        self.assertEqual(res.bytes_transferred, 2 * 2 * 3 * 512)

        def ep_cycle(ep: int) -> list[tuple[str, int]]:
            return [
                ("BULK", ep),
                ("SET_HALT", ep),
                ("GET_STATUS", ep),
                ("BULK", ep),
                ("CLEAR_HALT", ep),
                ("GET_STATUS", ep),
                ("BULK", ep),
                ("BULK", ep),
            ]

        self.assertEqual(
            events,
            [
                ("SET_HALT", 0x02),
                ("CLEAR_HALT", 0x02),
                ("SET_HALT", 0x82),
                ("CLEAR_HALT", 0x82),
                *ep_cycle(0x02),
                *ep_cycle(0x82),
                *ep_cycle(0x02),
                *ep_cycle(0x82),
            ],
        )

    def test_run_interrupt_halt_toggle_sync_failure_paths(self) -> None:
        cases: tuple[tuple[str, tuple[str, ...]], ...] = (
            ("baseline_set_halt_error", ("during baseline reset",)),
            (
                "baseline_clear_halt_error",
                ("USBDEVFS_CLEAR_HALT failed during baseline reset",),
            ),
            (
                "pre_halt_errno",
                ("pre-halt transfer failed", os.strerror(errno.ETIMEDOUT)),
            ),
            ("pre_halt_short", ("pre-halt transfer short",)),
            (
                "set_feature_error",
                (
                    "Interrupt OUT SET_FEATURE(ENDPOINT_HALT)",
                    os.strerror(errno.EIO),
                ),
            ),
            ("get_status_halted_error", (os.strerror(errno.ETIMEDOUT),)),
            (
                "get_status_halted_reserved_bits",
                ("status=0x0003", "expected=0x0001"),
            ),
            (
                "halted_transfer_wrong_errno",
                ("expected EPIPE", os.strerror(errno.EIO)),
            ),
            ("halted_transfer_unexpected_success", ("expected EPIPE",)),
            ("clear_halt_error", ("USBDEVFS_CLEAR_HALT failed",)),
            ("get_status_cleared_error", (os.strerror(errno.EPIPE),)),
            (
                "get_status_cleared_short_read",
                ("unexpected length", "raw='00'", "expected=0x0000"),
            ),
            (
                "get_status_cleared_reserved_bits",
                ("status=0x0200", "expected=0x0000"),
            ),
            (
                "recovery_errno",
                ("post-halt recovery packet", os.strerror(errno.EIO)),
            ),
            ("recovery_short", ("post-halt recovery packet",)),
            (
                "in_ep_set_feature_error",
                (
                    "Interrupt IN SET_FEATURE(ENDPOINT_HALT) failed at iteration 0",
                ),
            ),
        )
        for case_name, expected_substrs in cases:
            with self.subTest(case=case_name):
                res, _events = self._run_interrupt_halt_toggle_sync_case(
                    TestParams(iterations=2), fail_case=case_name
                )
                self.assertEqual(res.status, TestStatus.FAIL)
                self.assertEqual(res.iterations_completed, 0)
                assert res.error_message is not None
                for substr in expected_substrs:
                    self.assertIn(substr, res.error_message)
                if case_name == "get_status_cleared_short_read":
                    self.assertNotIn("ff", res.error_message.lower())

    def test_clear_halt_runs_before_interface_release_on_failure(self) -> None:
        for tid in (32, 37, 41, 42, 43):
            with self.subTest(tid=tid):
                dev = ioctl.USBTestIoctlBackend("/dev/bus/usb/001/002")
                dev._fd = 123
                dev.is_open = True
                dev._intr_maxpacket = 512

                call_order: list[str] = []
                mock_cdll = MagicMock()

                def ioctl_side_effect(
                    fd: int, request: int, arg_ptr: Any
                ) -> int:
                    if request == ioctl.USBDEVFS_CLAIMINTERFACE:
                        call_order.append("CLAIM")
                        return 0
                    if request == ioctl.USBDEVFS_RELEASEINTERFACE:
                        call_order.append("RELEASE")
                        return 0
                    if request == ioctl.USBDEVFS_IOCTL:
                        ioctl_cmd = arg_ptr._obj.ioctl_code
                        if ioctl_cmd == ioctl.USBDEVFS_CONNECT:
                            call_order.append("CONNECT")
                        return 0
                    if request == ioctl.USBDEVFS_CLEAR_HALT:
                        call_order.append(f"CLEAR_HALT:{arg_ptr._obj.value:#x}")
                        return 0
                    # Fail the first transfer/URB submission to trigger cleanup.
                    return -1

                mock_cdll.ioctl.side_effect = ioctl_side_effect
                cfg = 2 if tid in (32, 37) else 1

                with (
                    patch.object(ioctl, "_get_libc", return_value=mock_cdll),
                    patch("ctypes.get_errno", return_value=errno.EIO),
                    patch.object(dev, "get_num_configurations", return_value=2),
                    patch.object(dev, "get_configuration", return_value=cfg),
                    patch.object(
                        dev, "_find_endpoints", return_value=(0x02, 0x82, 0)
                    ),
                ):
                    res = dev.run_test(
                        tid, TestParams(iterations=1, length=512, sglen=2)
                    )
                    self.assertEqual(res.status, TestStatus.FAIL)
                    self.assertEqual(
                        call_order,
                        [
                            "CLAIM",
                            "CLEAR_HALT:0x2",
                            "CLEAR_HALT:0x82",
                            "RELEASE",
                            "CONNECT",
                        ],
                    )


if __name__ == "__main__":
    unittest.main()
