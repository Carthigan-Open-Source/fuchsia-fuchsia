#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""End-to-end host tests for standalone trace_processing CLI tools."""

import json
import os
import pathlib
import subprocess
import tempfile
import unittest

import test_utils
from trace_processing import (
    run_cpu_breakdown,
    run_odpm_power_metrics,
    run_power_metrics,
    run_suspend_metrics,
    run_wakeup_metrics,
)
from trace_writing import fxt


class RunCliToolsTest(unittest.TestCase):
    """Tests direct .fxt and .fxt.zst ingestion across the standalone CLIs."""

    def setUp(self) -> None:
        self._tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmpdir.cleanup)

        builder = fxt.Builder()
        builder.add_process(10, "starnix")
        builder.add_thread(10, 11, "starnix-main")
        builder.add_process(20, "load_generator")
        builder.add_thread(20, 21, "load_generator-main")
        # Context switches: load_generator sync pulse followed by starnix work,
        # providing scheduling records for both cpu_breakdown and power_metrics.
        builder.add_context_switch(
            timestamp_ns=1_000_000,
            cpu_number=0,
            outgoing_thread_state=2,
            outgoing_tid=99,
            incoming_tid=21,
            incoming_priority=10,
        )
        builder.add_context_switch(
            timestamp_ns=2_000_000,
            cpu_number=0,
            outgoing_thread_state=5,  # ZX_THREAD_STATE_DEAD
            outgoing_tid=21,
            incoming_tid=11,
            outgoing_priority=10,
            incoming_priority=10,
        )
        builder.add_context_switch(
            timestamp_ns=6_000_000,
            cpu_number=0,
            outgoing_thread_state=3,
            outgoing_tid=11,
            incoming_tid=99,
            outgoing_priority=10,
        )
        # Suspend window for suspend_metrics and power_metrics.
        builder.add_duration_complete(
            "power", "starnix-sysfs:suspend", 2_500_000, 2_500_000, 10, 11
        )
        # Power counter samples after load_generator for power_metrics.
        builder.add_counter(
            "power",
            "Metrics",
            3_000_000,
            10,
            11,
            {"Voltage": 4.0, "Current": 500.0},
        )
        builder.add_counter(
            "power",
            "Metrics",
            4_000_000,
            10,
            11,
            {"Voltage": 4.0, "Current": 600.0},
        )
        # ODPM rail counter samples for odpm_power_metrics.
        builder.add_counter(
            "power", "cpu_big_odpm_rail", 3_000_000, 10, 11, {"mW": 100.0}
        )
        builder.add_counter(
            "power", "cpu_big_odpm_rail", 4_000_000, 10, 11, {"mW": 200.0}
        )
        # Ordered wakeup duration events for wakeup_metrics.
        builder.add_duration_complete(
            "power", "wakeup_start", 2_100_000, 100_000, 10, 11
        )
        builder.add_duration_complete(
            "power", "wakeup_end", 3_100_000, 100_000, 10, 11
        )

        self.fxt_path = os.path.join(self._tmpdir.name, "trace.fxt")
        self.zst_path = os.path.join(self._tmpdir.name, "trace.fxt.zst")
        pathlib.Path(self.fxt_path).write_bytes(builder.to_bytes())
        # Fuchsia's vendored Python 3.14 is built without the native `_zstd`
        # extension, so shell out to the in-tree `zstd` binary to compress the
        # synthetic `.fxt` fixture.
        subprocess.run(
            (
                test_utils.runtime_dep_path("zstd"),
                "-q",
                "-f",
                "-o",
                self.zst_path,
                self.fxt_path,
            ),
            check=True,
        )

    def test_run_cpu_breakdown_fxt_and_fxt_zst_match(self) -> None:
        fxt_out = os.path.join(self._tmpdir.name, "cpu_fxt.json")
        zst_out = os.path.join(self._tmpdir.name, "cpu_zst.json")

        run_cpu_breakdown.main(("by_cpu", self.fxt_path, fxt_out))
        run_cpu_breakdown.main(("by_cpu", self.zst_path, zst_out))

        with (
            open(fxt_out, encoding="utf-8") as f_fxt,
            open(zst_out, encoding="utf-8") as f_zst,
        ):
            fxt_payload = json.load(f_fxt)
            zst_payload = json.load(f_zst)

        self.assertTrue(fxt_payload)
        self.assertEqual(fxt_payload, zst_payload)

    def test_run_odpm_power_metrics_fxt_and_fxt_zst_match(self) -> None:
        fxt_out = os.path.join(self._tmpdir.name, "odpm_fxt.fuchsiaperf.json")
        zst_out = os.path.join(self._tmpdir.name, "odpm_zst.fuchsiaperf.json")

        run_odpm_power_metrics.main(("--all-rails", self.fxt_path, fxt_out))
        run_odpm_power_metrics.main(("--all-rails", self.zst_path, zst_out))

        with (
            open(fxt_out, encoding="utf-8") as f_fxt,
            open(zst_out, encoding="utf-8") as f_zst,
        ):
            fxt_payload = json.load(f_fxt)
            zst_payload = json.load(f_zst)

        self.assertTrue(fxt_payload)
        self.assertEqual(fxt_payload, zst_payload)

    def test_run_suspend_metrics_fxt_and_fxt_zst_match(self) -> None:
        fxt_out = os.path.join(
            self._tmpdir.name, "suspend_fxt.fuchsiaperf.json"
        )
        zst_out = os.path.join(
            self._tmpdir.name, "suspend_zst.fuchsiaperf.json"
        )

        run_suspend_metrics.main((self.fxt_path, fxt_out))
        run_suspend_metrics.main((self.zst_path, zst_out))

        with (
            open(fxt_out, encoding="utf-8") as f_fxt,
            open(zst_out, encoding="utf-8") as f_zst,
        ):
            fxt_payload = json.load(f_fxt)
            zst_payload = json.load(f_zst)

        self.assertTrue(fxt_payload)
        self.assertEqual(fxt_payload, zst_payload)

    def test_run_wakeup_metrics_fxt_and_fxt_zst_match(self) -> None:
        config_path = os.path.join(self._tmpdir.name, "wakeup_config.json")
        with open(config_path, "w", encoding="utf-8") as f:
            json.dump(
                {
                    "label": "TestWakeup",
                    "events": [
                        {"name": "wakeup_start"},
                        {"name": "wakeup_end"},
                    ],
                },
                f,
            )

        fxt_out = os.path.join(self._tmpdir.name, "wakeup_fxt.fuchsiaperf.json")
        zst_out = os.path.join(self._tmpdir.name, "wakeup_zst.fuchsiaperf.json")

        run_wakeup_metrics.main((config_path, self.fxt_path, fxt_out))
        run_wakeup_metrics.main((config_path, self.zst_path, zst_out))

        with (
            open(fxt_out, encoding="utf-8") as f_fxt,
            open(zst_out, encoding="utf-8") as f_zst,
        ):
            fxt_payload = json.load(f_fxt)
            zst_payload = json.load(f_zst)

        self.assertTrue(fxt_payload)
        self.assertEqual(fxt_payload, zst_payload)

    def test_run_power_metrics_fxt_and_fxt_zst_match(self) -> None:
        fxt_out = os.path.join(self._tmpdir.name, "power_fxt.fuchsiaperf.json")
        zst_out = os.path.join(self._tmpdir.name, "power_zst.fuchsiaperf.json")

        run_power_metrics.main((self.fxt_path, fxt_out))
        run_power_metrics.main((self.zst_path, zst_out))

        with (
            open(fxt_out, encoding="utf-8") as f_fxt,
            open(zst_out, encoding="utf-8") as f_zst,
        ):
            fxt_payload = json.load(f_fxt)
            zst_payload = json.load(f_zst)

        self.assertTrue(fxt_payload)
        self.assertEqual(fxt_payload, zst_payload)

    def test_invalid_trace_extension_rejected(self) -> None:
        bad_path = os.path.join(self._tmpdir.name, "trace.json")
        out_path = os.path.join(self._tmpdir.name, "out.fuchsiaperf.json")
        with self.assertRaises(SystemExit) as ctx:
            run_cpu_breakdown.main(("by_cpu", bad_path, out_path))
        self.assertNotEqual(ctx.exception.code, 0)
        with self.assertRaises(ValueError):
            run_odpm_power_metrics.main(("--all-rails", bad_path, out_path))
        with self.assertRaises(ValueError):
            run_power_metrics.main((bad_path, out_path))
        with self.assertRaises(ValueError):
            run_suspend_metrics.main((bad_path, out_path))


if __name__ == "__main__":
    unittest.main()
