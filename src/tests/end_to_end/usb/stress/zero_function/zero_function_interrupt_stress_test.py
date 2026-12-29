# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Mobly E2E interrupt stress test suite for USB Zero Function.

Runs sustained stress loops across periodic interrupt IN/OUT endpoints in
Source/Sink and Loopback modes: queued async URBs, mid-flight URB unlinking
and ring recovery, endpoint halt and toggle/sequence synchronization,
bidirectional interrupt loopback round-trips, multi-region interrupt
scatter-gather with IN ZLP, and concurrent bulk + interrupt contention.
"""

import collections.abc
import logging
import struct
import threading
import time

import zero_function
from mobly import asserts, test_runner
from testusb import TestResult, TestStatus

_LOGGER: logging.Logger = logging.getLogger(__name__)

_WORKER_JOIN_GRACE_SEC: float = 15.0  # > OUT (5s) + IN (5s) transfer timeouts
_PATTERN_PERIOD: int = 251  # prime period to avoid power-of-two packet aliasing


class ZeroFunctionInterruptStressTest(zero_function.ZeroFunctionBaseTest):
    """Stress test suite executing sustained interrupt endpoint loops."""

    # All six stress loops run purely via userspace usbdevfs, so skip loading
    # the host kernel usbtest driver to avoid unbind/rebind churn and b/559943380.
    LOAD_USBTEST_DRIVER: bool = False

    def assert_testusb_success(
        self,
        results: list[TestResult],
        msg: str | None = None,
    ) -> None:
        """Asserts userspace interrupt testusb results all passed without skipping."""
        if not results or any(
            r.status in (TestStatus.FAIL, TestStatus.ERROR) for r in results
        ):
            super().assert_testusb_success(results, msg)
        skipped = [r for r in results if r.status == TestStatus.SKIP]
        if skipped:
            details = "\n".join(
                f"Test {r.test_id} ({r.test_name}): SKIP - "
                f"{r.error_message or 'Unknown reason'}"
                for r in skipped
            )
            asserts.fail(
                f"{msg or 'Interrupt stress test failed'} "
                f"(unexpectedly skipped):\n{details}"
            )

    def test_stress_interrupt_periodic_streaming(self) -> None:
        """Stresses periodic Interrupt OUT and IN pipelines with queued async URBs (Test 41)."""
        dev_node = self.require_dev_node()
        duration = self.get_stress_duration_sec()
        _LOGGER.info(
            "Starting periodic interrupt streaming stress loop on %s for %.1fs...",
            dev_node,
            duration,
        )

        self.execute_testusb_timed(
            dev_node=dev_node,
            test_ids=(41,),
            mode="sourcesink",
            duration_sec=duration,
            iterations_per_batch=25,
            sglen=16,
        )
        _LOGGER.info(
            "Successfully completed periodic interrupt streaming stress loop."
        )

    def test_stress_interrupt_transfer_cancellation_unlink(self) -> None:
        """Stresses async Interrupt IN/OUT URB unlinking and ring recovery (Test 42)."""
        dev_node = self.require_dev_node()
        duration = self.get_stress_duration_sec()
        _LOGGER.info(
            "Starting interrupt URB cancellation/unlink stress loop on %s for %.1fs...",
            dev_node,
            duration,
        )

        self.execute_testusb_timed(
            dev_node=dev_node,
            test_ids=(42,),
            mode="sourcesink",
            duration_sec=duration,
            iterations_per_batch=20,
            sglen=8,
        )
        _LOGGER.info(
            "Successfully completed interrupt transfer cancellation stress loop."
        )

    def test_stress_interrupt_endpoint_halt_and_toggle_sync(self) -> None:
        """Stresses Interrupt OUT/IN STALL state and DATA0/sequence reset (Test 43)."""
        dev_node = self.require_dev_node()
        duration = self.get_stress_duration_sec()
        _LOGGER.info(
            "Starting interrupt endpoint halt & toggle sync stress loop on %s for %.1fs...",
            dev_node,
            duration,
        )

        self.execute_testusb_timed(
            dev_node=dev_node,
            test_ids=(43,),
            mode="sourcesink",
            duration_sec=duration,
            iterations_per_batch=20,
        )
        _LOGGER.info(
            "Successfully completed interrupt endpoint halt & toggle sync stress loop."
        )

    def test_stress_interrupt_loopback_roundtrips(self) -> None:
        """Stresses bidirectional interrupt loopback roundtrips (Tests 37-40) in Loopback mode."""
        dev_node = self.require_dev_node()
        duration = self.get_stress_duration_sec()
        _LOGGER.info(
            "Starting userspace interrupt loopback roundtrips stress loop on %s for %.1fs...",
            dev_node,
            duration,
        )

        self.execute_testusb_timed(
            dev_node=dev_node,
            test_ids=(37, 38, 39, 40),
            mode="loopback",
            duration_sec=duration,
            iterations_per_batch=20,
        )
        _LOGGER.info(
            "Successfully completed userspace interrupt loopback stress loop."
        )

    def test_stress_interrupt_scatter_gather_loopback(self) -> None:
        """Stresses multi-region scatter-gather, short-packet fast-forward, and IN ZLP on interrupt endpoints."""
        duration = self.get_stress_duration_sec()
        _LOGGER.info(
            "Starting interrupt scatter-gather loopback stress loop for %.1fs...",
            duration,
        )

        with self.open_loopback_device() as dev:
            ep_out, ep_in = dev.require_interrupt_endpoints()
            mps = ep_out.wMaxPacketSize
            (
                out_regions,
                in_regions,
                transfer_lengths,
            ) = zero_function.build_interrupt_sg_spec(mps)
            max_len = max(transfer_lengths)
            base_pattern = bytes(
                ((j * 7) & 0xFF) for j in range(_PATTERN_PERIOD)
            )
            pattern_buf = base_pattern * (
                (max_len + _PATTERN_PERIOD) // _PATTERN_PERIOD + 1
            )

            with dev.scatter_gather_session(
                out_regions,
                in_regions,
                in_short_zlp=True,
                interrupt=True,
            ):
                start_time = time.monotonic()
                batches = 0
                while True:
                    elapsed = time.monotonic() - start_time
                    if batches > 0 and elapsed >= duration:
                        break
                    for idx, length in enumerate(transfer_lengths):
                        offset = (batches * 37 + idx * 13) % _PATTERN_PERIOD
                        tx_data = pattern_buf[offset : offset + length]
                        dev.interrupt(ep_out.bEndpointAddress, tx_data)
                        rx_data = dev.interrupt(
                            ep_in.bEndpointAddress, 3 * mps, timeout=5000
                        )
                        asserts.assert_equal(
                            rx_data,
                            tx_data,
                            f"Interrupt SG loopback mismatch at batch {batches} "
                            f"(length={length}, got={len(rx_data)})",
                        )
                    batches += 1

        _LOGGER.info(
            "Successfully completed interrupt scatter-gather loopback stress loop (%d batches).",
            batches,
        )

    def test_stress_concurrent_bulk_and_interrupt_loopback(self) -> None:
        """Stresses simultaneous Bulk and Interrupt loopback pipes under shared DWC3 event-ring contention."""
        duration = self.get_stress_duration_sec()
        _LOGGER.info(
            "Starting concurrent bulk + interrupt loopback stress loop for %.1fs...",
            duration,
        )

        with self.open_loopback_device() as dev:
            ep_intr_out, ep_intr_in = dev.require_interrupt_endpoints()

            bulk_out = dev.ep_out.bEndpointAddress
            bulk_in = dev.ep_in.bEndpointAddress
            bulk_mps = dev.ep_out.wMaxPacketSize

            intr_out = ep_intr_out.bEndpointAddress
            intr_in = ep_intr_in.bEndpointAddress
            intr_mps = ep_intr_out.wMaxPacketSize

            bulk_lengths = (
                bulk_mps,
                bulk_mps * 4,
                bulk_mps + 137,
                max(16, bulk_mps // 2),
            )
            intr_lengths = (
                intr_mps,
                intr_mps * 2,
                max(16, intr_mps - 13),
                max(16, intr_mps // 2),
            )

            stop_event = threading.Event()
            err_lock = threading.Lock()
            errors: list[str] = []
            counts = {"bulk": 0, "intr": 0}
            deadline = time.monotonic() + duration

            def record_error(msg: str) -> None:
                with err_lock:
                    errors.append(msg)
                stop_event.set()

            def run_pipe_worker(
                label: str,
                tag: bytes,
                ep_out_addr: int,
                ep_in_addr: int,
                lengths: collections.abc.Sequence[int],
                use_interrupt: bool,
            ) -> None:
                seq = 0
                xfer_fn = dev.interrupt if use_interrupt else dev.bulk
                max_body_len = max(lengths) - (len(tag) + 4)
                base_pattern = bytes(
                    ((j * 11) & 0xFF) for j in range(_PATTERN_PERIOD)
                )
                pattern_buf = base_pattern * (
                    (max_body_len + _PATTERN_PERIOD) // _PATTERN_PERIOD + 1
                )
                try:
                    while not stop_event.is_set():
                        if seq > 0 and time.monotonic() >= deadline:
                            break
                        payload_len = lengths[seq % len(lengths)]
                        header = tag + struct.pack("<I", seq)
                        body_len = payload_len - len(header)
                        offset = seq % _PATTERN_PERIOD
                        tx_data = (
                            header + pattern_buf[offset : offset + body_len]
                        )
                        xfer_fn(ep_out_addr, tx_data, timeout=5000)
                        if stop_event.is_set():
                            break
                        rx_data = xfer_fn(ep_in_addr, payload_len, timeout=5000)
                        if rx_data != tx_data:
                            record_error(
                                f"{label} mismatch at seq {seq}: expected "
                                f"{len(tx_data)}B (head={tx_data[:12].hex()}), "
                                f"got {len(rx_data)}B (head={rx_data[:12].hex()})"
                            )
                            return
                        seq += 1
                except Exception as exc:  # pylint: disable=broad-except
                    record_error(f"{label} worker failed at seq {seq}: {exc}")
                finally:
                    with err_lock:
                        counts[label] = seq

            bulk_thread = threading.Thread(
                target=run_pipe_worker,
                args=("bulk", b"BULK", bulk_out, bulk_in, bulk_lengths, False),
                name="bulk-loopback",
                daemon=True,
            )
            intr_thread = threading.Thread(
                target=run_pipe_worker,
                args=("intr", b"INTR", intr_out, intr_in, intr_lengths, True),
                name="intr-loopback",
                daemon=True,
            )
            workers = (bulk_thread, intr_thread)
            join_deadline = deadline + _WORKER_JOIN_GRACE_SEC
            try:
                for worker in workers:
                    worker.start()
                for worker in workers:
                    remaining = max(0.0, join_deadline - time.monotonic())
                    worker.join(timeout=remaining)
            finally:
                stop_event.set()
                cleanup_deadline = min(
                    join_deadline, time.monotonic() + _WORKER_JOIN_GRACE_SEC
                )
                for worker in workers:
                    if worker.is_alive():
                        remaining = max(
                            0.0, cleanup_deadline - time.monotonic()
                        )
                        worker.join(timeout=remaining)

            with err_lock:
                recorded_errors = list(errors)
                bulk_count = counts["bulk"]
                intr_count = counts["intr"]

            counts_summary = f"counts=(bulk={bulk_count}, intr={intr_count})"
            stuck_workers = [w.name for w in workers if w.is_alive()]
            if stuck_workers:
                err_suffix = (
                    "\nRecorded worker errors:\n" + "\n".join(recorded_errors)
                    if recorded_errors
                    else ""
                )
                asserts.fail(
                    "Concurrent bulk + interrupt loopback workers did not "
                    f"exit within {_WORKER_JOIN_GRACE_SEC:.1f}s: "
                    f"{', '.join(stuck_workers)} ({counts_summary}){err_suffix}"
                )

            if recorded_errors:
                asserts.fail(
                    f"Concurrent bulk + interrupt loopback failed "
                    f"({counts_summary}):\n" + "\n".join(recorded_errors)
                )
            asserts.assert_greater(
                bulk_count, 0, "Bulk worker completed 0 roundtrips"
            )
            asserts.assert_greater(
                intr_count, 0, "Interrupt worker completed 0 roundtrips"
            )
            _LOGGER.info(
                "Successfully completed concurrent bulk (%d roundtrips) + "
                "interrupt (%d roundtrips) loopback stress loop.",
                bulk_count,
                intr_count,
            )


if __name__ == "__main__":
    test_runner.main()
