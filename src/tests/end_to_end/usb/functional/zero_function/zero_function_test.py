# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Mobly E2E functional test suite for USB Zero Function (usb-zero-function).

Verifies functional correctness of USB test cases across control, bulk, and
interrupt endpoints in Source/Sink and Loopback modes.
"""

import collections.abc
import errno
import logging
import os
import threading
from collections.abc import Callable

import zero_function
from mobly import asserts, test_runner
from testusb import (
    TestParams,
    TestResult,
    TestStatus,
    USBTestIoctlBackend,
    UsbTestModeSelector,
)
from testusb.ioctl import reset_usb_device

_LOGGER: logging.Logger = logging.getLogger(__name__)

_BUS_RESET_ITERATIONS: int = 5
_BUS_RESET_BULK_LEN: int = 16384
_BUS_RESET_STREAM_START_TIMEOUT_SEC: float = 5.0
_BUS_RESET_WORKER_JOIN_TIMEOUT_SEC: float = 10.0
_BUS_RESET_ABORT_ERRNOS = frozenset(
    {
        errno.ECONNRESET,
        errno.ESHUTDOWN,
        errno.ENODEV,
        errno.ENOENT,
        errno.EPROTO,
        errno.EPIPE,
        errno.EIO,
    }
)


class ZeroFunctionTest(zero_function.ZeroFunctionBaseTest):
    """Functional test suite running USB Zero Function in Source/Sink mode."""

    def test_enumeration(self) -> None:
        """Verifies target switches to USB Zero Function mode and enumerates.

        Ensures the device node appears on the host filesystem.
        """
        dev_node = self.require_dev_node()
        asserts.assert_true(
            os.path.exists(dev_node), f"{dev_node} does not exist on host"
        )
        _LOGGER.info("Target successfully enumerated as: %s", dev_node)

    def test_control_nop(self) -> None:
        """Verifies EP0 Control NOP (Test 0) executes in Source/Sink mode."""
        dev_node = self.require_dev_node()
        _LOGGER.info("Executing Control NOP (Test 0) on %s...", dev_node)

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[0],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(results, "Control NOP (Test 0) failed")

    def test_bulk_fixed_length(self) -> None:
        """Verifies fixed-length bulk OUT (Test 1) and bulk IN (Test 2)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Fixed Bulk OUT & IN (Tests 1 & 2) on %s...", dev_node
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[1, 2],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Fixed-length bulk transfers (Tests 1 & 2) failed"
        )

    def test_bulk_varying_length(self) -> None:
        """Verifies varying-length bulk OUT (Test 3) and bulk IN (Test 4)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Varying Bulk OUT & IN (Tests 3 & 4) on %s...", dev_node
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[3, 4],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Varying-length bulk transfers (Tests 3 & 4) failed"
        )

    def test_bulk_scatter_gather(self) -> None:
        """Verifies scatter/gather bulk OUT (Test 5) and bulk IN (Test 6)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Scatter/Gather Bulk OUT & IN (Tests 5 & 6) on %s...",
            dev_node,
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[5, 6],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Scatter/Gather bulk transfers (Tests 5 & 6) failed"
        )

    def test_bulk_varying_scatter_gather(self) -> None:
        """Verifies varying SG bulk OUT (Test 7) and bulk IN (Test 8)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Varying SG Bulk OUT & IN (Tests 7 & 8) on %s...",
            dev_node,
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[7, 8],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results,
            "Varying Scatter/Gather bulk transfers (Tests 7 & 8) failed",
        )

    def test_chapter9_control_tests(self) -> None:
        """Verifies Chapter 9 control validation and queue control calls.

        Executes Tests 9 and 10 in Source/Sink mode.
        """
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Chapter 9 Control Tests (Tests 9 & 10) on %s...",
            dev_node,
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[9, 10],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Chapter 9 Control Tests (Tests 9 & 10) failed"
        )

    def test_bulk_unlink_transfers(self) -> None:
        """Verifies Bulk IN unlink (Test 11) and Bulk OUT unlink (Test 12)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Bulk Unlink Transfers (Tests 11 & 12) on %s...",
            dev_node,
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[11, 12],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Bulk Unlink Transfers (Tests 11 & 12) failed"
        )

    def test_endpoint_halt_and_clear(self) -> None:
        """Verifies standard USB 2.0 Chapter 9 Endpoint Set/Clear Halt.

        Executes Test 13 in Source/Sink mode.
        """
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Endpoint Halt/Clear (Test 13) on %s...", dev_node
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[13],
            mode="sourcesink",
            iterations=1,
        )
        self.assert_testusb_success(
            results, "Endpoint Set/Clear Halt (Test 13) failed"
        )

    def test_control_queue_permutations(self) -> None:
        """Verifies 24 queued control transfer subcases (Test 14)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Queued Control Transfers (Test 14) on %s...", dev_node
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[14],
            mode="sourcesink",
            iterations=1,
        )
        self.assert_testusb_success(
            results, "Queued Control Transfers (Test 14) failed"
        )

    def test_unaligned_memory_transfers(self) -> None:
        """Verifies unaligned address bulk OUT (Test 17) and IN (Test 18)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Unaligned Bulk OUT & IN (Tests 17 & 18) on %s...",
            dev_node,
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[17, 18],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Unaligned memory bulk transfers (Tests 17 & 18) failed"
        )

    def test_premapped_coherent_dma(self) -> None:
        """Verifies coherent DMA bulk OUT (Test 19) and bulk IN (Test 20)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Coherent DMA OUT & IN (Tests 19 & 20) on %s...",
            dev_node,
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[19, 20],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Pre-mapped coherent DMA transfers (Tests 19 & 20) failed"
        )

    def test_vendor_control(self) -> None:
        """Verifies vendor control OUT transfer (Test 21)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Vendor Control OUT (Test 21) on %s...", dev_node
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[21],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Vendor Control OUT (Test 21) failed"
        )

    def test_transfer_unlink_cancellation(self) -> None:
        """Verifies queued bulk OUT transfer unlink/cancellation (Test 24)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Queued Bulk OUT Unlink (Test 24) on %s...",
            dev_node,
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[24],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Queued Bulk OUT Unlink (Test 24) failed"
        )

    def test_high_throughput_streaming(self) -> None:
        """Verifies 31MB continuous bulk OUT (Test 27) and bulk IN (Test 28)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing 31MB Streaming (Tests 27 & 28) on %s...", dev_node
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[27, 28],
            mode="sourcesink",
            iterations=1,
        )
        self.assert_testusb_success(
            results, "31MB streaming (Tests 27 & 28) failed"
        )

    def test_data_toggle_sync(self) -> None:
        """Verifies DATA0/DATA1 toggle reset between bulk writes (Test 29)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Data Toggle Clearing (Test 29) on %s...", dev_node
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[29],
            mode="sourcesink",
            iterations=1,
        )
        self.assert_testusb_success(
            results, "Data Toggle Clearing (Test 29) failed"
        )

    def test_queued_scatter_gather(self) -> None:
        """Verifies queued scatter/gather bulk OUT and IN (Tests 30 & 31)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Queued SG Bulk OUT & IN (Tests 30 & 31) on %s...",
            dev_node,
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[30, 31],
            mode="sourcesink",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Queued Scatter/Gather (Tests 30 & 31) failed"
        )

    def test_loopback_ep0_control(self) -> None:
        """Verifies EP0 generic control tests (0, 9, 10, 14, 21) in Loopback mode."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Loopback EP0 Generic Control Tests on %s...",
            dev_node,
        )
        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[0, 9, 10, 14, 21],
            mode="loopback",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Loopback EP0 generic control tests failed"
        )

    def test_loopback_control_roundtrip(self) -> None:
        """Verifies userspace EP0 control loopback round-trips (Test 36)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Userspace EP0 Control Loopback Round-trips on %s...",
            dev_node,
        )
        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[36],
            mode="loopback",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Userspace EP0 Control Loopback Round-trips failed"
        )

    def test_loopback_bulk_roundtrip(self) -> None:
        """Verifies userspace bulk loopback fixed and varying round-trips."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Userspace Bulk Loopback Round-trips on %s...",
            dev_node,
        )
        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=[32, 33, 34, 35],
            mode="loopback",
            iterations=5,
        )
        self.assert_testusb_success(
            results, "Userspace Bulk Loopback Round-trips failed"
        )

    def test_bus_reset_during_active_bulk_transfers(self) -> None:
        """Verifies EP0 stays armed and recovers across bus resets under bulk I/O.

        Regression test for DWC3 HandleResetEvent()/HandleConnectionDoneEvent()
        keeping EP0 enabled and armed (and updating EP0 MPS immediately) while
        active user bulk endpoints are canceling.
        """
        aborted_inflight_count = 0
        try:
            for iteration in range(1, _BUS_RESET_ITERATIONS + 1):
                dev_node = self.require_dev_node()
                _LOGGER.info(
                    "Bus-reset-under-bulk-I/O iteration %d/%d on %s...",
                    iteration,
                    _BUS_RESET_ITERATIONS,
                    dev_node,
                )

                stop_event = threading.Event()
                reset_initiated = threading.Event()
                aborted_by_reset = threading.Event()
                worker_error: list[BaseException] = []
                payload = bytes(
                    ((iteration * 31 + idx) & 0xFF)
                    for idx in range(_BUS_RESET_BULK_LEN)
                )

                with self.open_loopback_device() as dev:
                    ep_out = dev.ep_out.bEndpointAddress
                    ep_in = dev.ep_in.bEndpointAddress

                    # Verify an initial loopback round-trip before starting
                    # continuous full-duplex bulk OUT + IN streaming.
                    dev.bulk(ep_out, payload, timeout=5000)
                    initial_rx = dev.bulk(
                        ep_in, _BUS_RESET_BULK_LEN, timeout=5000
                    )
                    asserts.assert_equal(
                        initial_rx,
                        payload,
                        "Pre-reset bulk loopback mismatch on iteration "
                        f"{iteration}",
                    )

                    out_started = threading.Event()
                    in_started = threading.Event()
                    out_aborted = threading.Event()

                    def _stream_bulk(
                        started_event: threading.Event,
                        transfer_fn: Callable[[], object],
                        worker_aborted: threading.Event | None = None,
                    ) -> None:
                        try:
                            while (
                                not stop_event.is_set()
                                and not reset_initiated.is_set()
                            ):
                                started_event.set()
                                transfer_fn()
                        except OSError as err:
                            if (
                                reset_initiated.is_set()
                                and err.errno in _BUS_RESET_ABORT_ERRNOS
                            ):
                                if worker_aborted is not None:
                                    worker_aborted.set()
                                aborted_by_reset.set()
                            elif reset_initiated.is_set() and err.errno in (
                                errno.ETIMEDOUT,
                                errno.EBUSY,
                            ):
                                # Linux usbdevfs serializes ioctl(USBDEVFS_BULK)
                                # behind USBDEVFS_RESET via usb_lock_device().
                                # If the peer worker was aborted by the reset, a
                                # serialized worker may time out waiting for it.
                                # A worker that runs after the reset may instead
                                # get EBUSY, because the reset unbinds usbfs
                                # from the interface and drops its claim. The
                                # post-reset checks below reopen and reclaim the
                                # device.
                                pass
                            else:
                                worker_error.append(err)
                        except Exception as err:  # pylint: disable=broad-except
                            worker_error.append(err)
                        finally:
                            started_event.set()

                    out_worker = threading.Thread(
                        target=_stream_bulk,
                        args=(
                            out_started,
                            lambda: dev.bulk(ep_out, payload, timeout=2000),
                            out_aborted,
                        ),
                        name=f"zero-fn-bulk-out-reset-{iteration}",
                        daemon=True,
                    )
                    in_worker = threading.Thread(
                        target=_stream_bulk,
                        args=(
                            in_started,
                            lambda: dev.bulk(
                                ep_in, _BUS_RESET_BULK_LEN, timeout=2000
                            ),
                        ),
                        name=f"zero-fn-bulk-in-reset-{iteration}",
                        daemon=True,
                    )
                    out_worker.start()
                    in_worker.start()
                    try:
                        asserts.assert_true(
                            out_started.wait(
                                timeout=_BUS_RESET_STREAM_START_TIMEOUT_SEC
                            )
                            and in_started.wait(
                                timeout=_BUS_RESET_STREAM_START_TIMEOUT_SEC
                            ),
                            "Bulk loopback workers did not start streaming "
                            f"before reset (errors={worker_error})",
                        )
                        asserts.assert_equal(
                            worker_error,
                            [],
                            f"Bulk loopback worker failed before reset: {worker_error}",
                        )
                        # Drive an in-band USB bus reset while both bulk OUT and
                        # bulk IN URBs are actively streaming on DWC3 endpoints.
                        reset_initiated.set()
                        reenumerated = reset_usb_device(dev_node)
                        _LOGGER.info(
                            "USBDEVFS_RESET iteration %d completed "
                            "(reenumerated=%s)",
                            iteration,
                            reenumerated,
                        )
                    finally:
                        stop_event.set()
                        out_worker.join(
                            timeout=_BUS_RESET_WORKER_JOIN_TIMEOUT_SEC
                        )
                        in_worker.join(
                            timeout=_BUS_RESET_WORKER_JOIN_TIMEOUT_SEC
                        )

                    asserts.assert_false(
                        out_worker.is_alive() or in_worker.is_alive(),
                        "Bulk loopback worker threads did not exit after "
                        "bus reset",
                    )

                asserts.assert_equal(
                    worker_error,
                    [],
                    f"Bulk loopback worker failed: {worker_error}",
                )
                if aborted_by_reset.is_set():
                    aborted_inflight_count += 1

                if reenumerated or not os.path.exists(dev_node):
                    dev_node = zero_function.wait_for_zero_function(
                        dut=self.dut,
                        target_serial=self.target_serial,
                    )
                    self.dev_node = dev_node

                # Immediately verify both EP0 control loopback (Test 36:
                # bidirectional 63/64/65/512B control OUT/IN via usbdevfs) and
                # bulk loopback data integrity recover cleanly after the reset.
                ctrl_results = self.execute_testusb(
                    dev_node=dev_node,
                    test_ids=[36],
                    mode="loopback",
                    iterations=2,
                )
                self.assert_testusb_success(
                    ctrl_results,
                    f"Post-reset EP0 control tests failed on iteration {iteration}",
                )

                with self.open_loopback_device() as dev:
                    post_payload = bytes(
                        ((iteration * 73 + idx) & 0xFF)
                        for idx in range(_BUS_RESET_BULK_LEN)
                    )
                    dev.bulk(
                        dev.ep_out.bEndpointAddress, post_payload, timeout=5000
                    )
                    rx = dev.bulk(
                        dev.ep_in.bEndpointAddress,
                        _BUS_RESET_BULK_LEN,
                        timeout=5000,
                    )
                    if rx == payload and not out_aborted.is_set():
                        # Linux usbdevfs serializes ioctl(USBDEVFS_BULK) behind
                        # USBDEVFS_RESET via usb_lock_device(), so an out_worker
                        # call that entered the kernel right as reset began can
                        # deliver one streaming payload after reset completes
                        # while in_worker was already aborted. Read the next
                        # chunk to verify post_payload.
                        _LOGGER.info(
                            "Drained 1 post-reset serialized streaming payload "
                            "on iteration %d",
                            iteration,
                        )
                        rx = dev.bulk(
                            dev.ep_in.bEndpointAddress,
                            _BUS_RESET_BULK_LEN,
                            timeout=5000,
                        )
                    asserts.assert_equal(
                        rx,
                        post_payload,
                        f"Post-reset bulk loopback mismatch on iteration {iteration}",
                    )
        finally:
            if not self.dev_node or not os.path.exists(self.dev_node):
                try:
                    self.dev_node = zero_function.wait_for_zero_function(
                        dut=self.dut,
                        target_serial=self.target_serial,
                    )
                except Exception as err:  # pylint: disable=broad-except
                    _LOGGER.warning(
                        "Failed to refresh Zero Function dev_node in finally: %s",
                        err,
                    )

        _LOGGER.info(
            "Completed %d bus-reset-under-bulk-I/O iterations "
            "(in-flight bulk URBs aborted by reset: %d/%d).",
            _BUS_RESET_ITERATIONS,
            aborted_inflight_count,
            _BUS_RESET_ITERATIONS,
        )
        asserts.assert_greater(
            aborted_inflight_count,
            0,
            "Expected USBDEVFS_RESET to interrupt at least one in-flight bulk "
            "transfer across all iterations",
        )

    def _assert_interrupt_testusb_success(
        self,
        results: list[TestResult],
        expected_ids: collections.abc.Sequence[int],
        msg: str,
    ) -> None:
        """Asserts userspace interrupt testusb results all passed without skipping."""
        if not results or any(
            r.status in (TestStatus.FAIL, TestStatus.ERROR) for r in results
        ):
            self.assert_testusb_success(results, msg)
        skipped = [r for r in results if r.status == TestStatus.SKIP]
        if skipped:
            details = "\n".join(
                f"Test {r.test_id} ({r.test_name}): SKIP - "
                f"{r.error_message or 'Unknown reason'}"
                for r in skipped
            )
            asserts.fail(f"{msg} (unexpectedly skipped):\n{details}")
        asserts.assert_equal(
            tuple(r.test_id for r in results),
            tuple(expected_ids),
            f"{msg}: unexpected test result IDs",
        )

    def test_interrupt_queued_source_sink(self) -> None:
        """Verifies queued async Interrupt OUT and IN URBs (Test 41)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Queued Interrupt Source/Sink (Test 41) on %s...",
            dev_node,
        )
        expected_ids = (41,)
        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=expected_ids,
            mode="sourcesink",
            iterations=5,
            sglen=8,
        )
        self._assert_interrupt_testusb_success(
            results,
            expected_ids,
            "Queued Interrupt Source/Sink (Test 41) failed",
        )

    def test_interrupt_unlink_transfers(self) -> None:
        """Verifies async Interrupt IN/OUT URB unlink and recovery (Test 42)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Interrupt Unlink Transfers (Test 42) on %s...",
            dev_node,
        )
        expected_ids = (42,)
        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=expected_ids,
            mode="sourcesink",
            iterations=5,
            sglen=4,
        )
        self._assert_interrupt_testusb_success(
            results,
            expected_ids,
            "Interrupt Unlink Transfers (Test 42) failed",
        )

    def test_interrupt_endpoint_halt_and_toggle_sync(self) -> None:
        """Verifies Interrupt OUT/IN halt, EPIPE, and toggle sync (Test 43)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Interrupt Halt/Toggle Sync (Test 43) on %s...",
            dev_node,
        )
        expected_ids = (43,)
        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=expected_ids,
            mode="sourcesink",
            iterations=3,
        )
        self._assert_interrupt_testusb_success(
            results,
            expected_ids,
            "Interrupt Halt/Toggle Sync (Test 43) failed",
        )

    def test_loopback_interrupt_roundtrip(self) -> None:
        """Verifies userspace interrupt loopback round-trips (Tests 37-40)."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Userspace Interrupt Loopback Round-trips on %s...",
            dev_node,
        )
        expected_ids = (37, 38, 39, 40)
        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=expected_ids,
            mode="loopback",
            iterations=5,
        )
        self._assert_interrupt_testusb_success(
            results,
            expected_ids,
            "Userspace Interrupt Loopback Round-trips failed",
        )

    def test_interrupt_source_sink(self) -> None:
        """Verifies Interrupt OUT sink and zero-filled Interrupt IN source data.

        The kernel usbtest interrupt tests (25 and 26) skip when usbtest binds
        the device with generic_info, so this exercises the Configuration 1
        interrupt pipe from userspace and checks the IN bytes.
        """
        _LOGGER.info("Executing Interrupt Source/Sink on target...")
        with self.open_sourcesink_device() as dev:
            ep_out, ep_in = dev.require_interrupt_endpoints()
            mps = ep_in.wMaxPacketSize

            # The sink accepts short, full, and multi-packet transfers.
            for idx, length in enumerate((1, mps - 1, mps, 2 * mps + 1)):
                tx_data = bytes(((idx * 31 + j) & 0xFF) for j in range(length))
                dev.interrupt(ep_out.bEndpointAddress, tx_data)

            # The source streams zero-filled max-packet-size packets. Reads
            # are whole packets so a full packet never overflows the buffer.
            for packets in (1, 2, 8):
                length = packets * mps
                rx_data = dev.interrupt(
                    ep_in.bEndpointAddress, length, timeout=5000
                )
                asserts.assert_equal(
                    len(rx_data),
                    length,
                    f"Short Interrupt IN read: expected {length} bytes",
                )
                asserts.assert_equal(
                    rx_data,
                    bytes(length),
                    "Interrupt IN source data is not zero-filled",
                )

    def test_loopback_interrupt_scatter_gather(self) -> None:
        """Verifies multi-region scatter-gather and IN ZLP on interrupt endpoints."""
        _LOGGER.info("Executing Loopback Interrupt Scatter/Gather on target...")
        with self.open_loopback_device() as dev:
            ep_out, ep_in = dev.require_interrupt_endpoints()
            mps = ep_out.wMaxPacketSize
            half = max(1, mps // 2)
            quarter = max(1, mps // 4)

            out_regions = (
                (0, half),
                (4096, mps - half),
                (8192, quarter),
                (12288, mps - quarter),
            )
            in_regions = (
                (16384, quarter),
                (20480, half),
                (24576, mps - quarter - half),
                (28672, mps),
            )
            transfer_lengths = (2 * mps, mps + quarter - 1, half, 1)

            dev.configure_scatter_gather(
                out_regions,
                in_regions,
                in_short_zlp=True,
                interrupt=True,
            )
            completed_ok = False
            try:
                for batch in range(2):
                    for idx, length in enumerate(transfer_lengths):
                        seed = (batch * 37 + idx * 13) & 0xFF
                        tx_data = bytes(
                            ((seed + j * 7) & 0xFF) for j in range(length)
                        )
                        dev.interrupt(ep_out.bEndpointAddress, tx_data)
                        rx_data = dev.interrupt(
                            ep_in.bEndpointAddress, 3 * mps, timeout=5000
                        )
                        asserts.assert_equal(
                            len(rx_data),
                            length,
                            "Interrupt SG length mismatch "
                            f"(batch={batch}, idx={idx}, length={length}): "
                            f"got {len(rx_data)} bytes",
                        )
                        asserts.assert_equal(
                            rx_data,
                            tx_data,
                            "Interrupt SG data mismatch "
                            f"(batch={batch}, idx={idx}, length={length})",
                        )
                completed_ok = True
            finally:
                try:
                    dev.reset_scatter_gather(interrupt=True)
                except OSError as err:
                    if not completed_ok:
                        _LOGGER.warning(
                            "Failed to reset interrupt scatter-gather after "
                            "test failure: %s",
                            err,
                        )
                    else:
                        raise

    def test_full_suite_sweep(self) -> None:
        """Sweeps all 27 supported tests in Source/Sink mode in one pass."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing Full Suite Sweep (All Source/Sink Tests) on %s...",
            dev_node,
        )

        results = self.execute_testusb(
            dev_node=dev_node,
            test_ids=zero_function.ALL_SUPPORTED_TEST_IDS,
            mode="sourcesink",
            iterations=1,
        )
        self.assert_testusb_success(
            results, "Full Suite Sweep (All Tests) failed"
        )
        _LOGGER.info(
            "Successfully verified all test cases in Source/Sink mode."
        )

    def test_ep0_test_mode_negative(self) -> None:
        """Verifies EP0 stalls on invalid USB 2.0 test mode requests."""
        dev_node = self.require_dev_node()
        _LOGGER.info(
            "Executing EP0 Test Mode Negative Checks on %s...",
            dev_node,
        )
        with USBTestIoctlBackend(device_path=dev_node) as backend:
            result = backend.run_test_mode_negative(
                params=TestParams(iterations=5)
            )
        self.assert_testusb_success(
            [result], "EP0 Test Mode negative checks failed"
        )

    def test_ep0_test_mode(self) -> None:
        """Verifies opt-in USB 2.0 SET_FEATURE(TEST_MODE) and port power-cycle."""
        if not self.user_params.get("enable_usb_test_mode", False):
            asserts.skip(
                "Positive USB_DEVICE_TEST_MODE check is opt-in; set "
                "enable_usb_test_mode=true in user_params to run."
            )
            return

        power_hub = self.dut.usb.power_hub
        if power_hub is None:
            asserts.skip(
                "Positive USB_DEVICE_TEST_MODE check requires a configured "
                "usb_power_hub to power-cycle the USB port after entering "
                "test mode."
            )
            return

        dev_node = self.require_dev_node()
        selector = int(
            self.user_params.get(
                "usb_test_mode_selector", UsbTestModeSelector.TEST_SE0_NAK
            )
        )

        def _power_cycle_port() -> None:
            power_hub.power_off()
            power_hub.power_on()

        _LOGGER.info(
            "Executing EP0 Test Mode (selector=%#x) on %s...",
            selector,
            dev_node,
        )
        try:
            with USBTestIoctlBackend(device_path=dev_node) as backend:
                result = backend.run_test_mode(
                    selector=selector,
                    reset_after=False,
                    reset_callback=_power_cycle_port,
                )
            self.assert_testusb_success(
                [result], f"EP0 Test Mode (selector={selector:#x}) failed"
            )
        finally:
            self.dev_node = zero_function.wait_for_zero_function(
                dut=self.dut, target_serial=self.target_serial
            )


if __name__ == "__main__":
    test_runner.main()
