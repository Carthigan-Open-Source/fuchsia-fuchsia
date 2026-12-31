# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for the cpu diagnostic analysis plugin."""

import pathlib
import tempfile
import unittest
from typing import Any
from unittest.mock import MagicMock, patch

from cpu import (
    CpuPlugin,
    _analyze_binder_overhead,
    _analyze_core_utilization_and_rate,
    _analyze_core_utilization_from_average,
    _analyze_core_utilization_from_counters,
    _parse_cpu_mask_rate_track,
)
from plugins import PluginArgumentError
from tp_shell import PerfettoTraceProcessor
from trace_writing import fxt


class CpuPluginTest(unittest.TestCase):
    """Tests for the cpu analysis plugin using mock trace processor queries."""

    def setUp(self) -> None:
        self.all_tables = {
            "trace_bounds",
            "thread_state",
            "thread",
            "process",
            "slice",
            "thread_track",
            "counter",
            "process_counter_track",
            "flow",
        }

    def test_analyze_success_flow(self) -> None:
        """Tests that all 6 diagnostic sections are executed in prioritized order with expected outputs."""
        plugin = CpuPlugin()
        mock_tp = MagicMock()
        mock_tp.get_tables.return_value = self.all_tables

        def run_query_mock(sql: str) -> list[dict[str, Any]]:
            if "wakeup_count" in sql:
                return [
                    {
                        "thread_name": "idle",
                        "tid": 0,
                        "process_name": "idle",
                        "pid": 0,
                        "wakeup_count": 5000,
                        "avg_duration_ms": 0.85,
                    },
                    {
                        "thread_name": "worker_thread",
                        "tid": 101,
                        "process_name": "app.cm",
                        "pid": 42,
                        "wakeup_count": 1200,
                        "avg_duration_ms": 0.05,
                    },
                ]
            elif "Rate:CPU" in sql or "effective_load_pct" in sql:
                return [
                    {
                        "cpu": 0,
                        "running_ms": 150.0,
                        "running_pct": 1.5,
                        "avg_rate_pct": 52.4,
                        "min_rate_pct": 40.0,
                        "max_rate_pct": 100.0,
                        "effective_load_pct": 0.79,
                    }
                ]
            elif "total_cpu_ms" in sql and "thread_state" in sql:
                return [
                    {
                        "thread_name": "heavy_worker",
                        "tid": 201,
                        "process_name": "service.cm",
                        "pid": 50,
                        "total_cpu_ms": 320.5,
                    }
                ]
            elif "slice_count" in sql:
                return [
                    {
                        "thread_name": "async_executor",
                        "tid": 301,
                        "slice_count": 450,
                        "total_duration_ms": 42.1,
                    }
                ]
            elif "binder transaction" in sql:
                return [
                    {
                        "thread_name": "binder:401",
                        "tid": 401,
                        "process_name": "android.service",
                        "pid": 80,
                        "transaction_count": 85,
                        "total_duration_ms": 15.4,
                        "max_duration_ms": 2.1,
                    }
                ]
            elif "wake_lease" in sql or "suspend" in sql:
                return [
                    {
                        "event_name": "acquire_wake_lease:power",
                        "thread_name": "sag_thread",
                        "process_name": "system-activity-governor.cm",
                        "occurrences": 12,
                        "total_duration_ms": 55.0,
                        "max_duration_ms": 10.0,
                    }
                ]
            return []

        mock_tp.run_query.side_effect = run_query_mock

        with patch("cpu.PerfettoTraceProcessor") as mock_tp_class:
            mock_tp_class.return_value.__enter__.return_value = mock_tp
            results = plugin.analyze(["--limit", "10"], "dummy_trace")

        self.assertEqual(len(results), 6)

        # 1. Restless Sleepers (Wakeups)
        self.assertEqual(results[0].name, "Restless Sleepers (Wakeup Counts)")
        res0 = results[0].results
        assert res0 is not None
        self.assertEqual(len(res0), 2)
        self.assertEqual(res0[0]["thread_name"], "idle")
        self.assertEqual(res0[1]["wakeup_count"], 1200)

        # 2. Per-Core Utilization & Processing Rate
        self.assertEqual(
            results[1].name, "Per-Core Utilization & Processing Rate"
        )
        res1 = results[1].results
        assert res1 is not None
        self.assertEqual(len(res1), 1)
        self.assertEqual(res1[0]["cpu"], 0)
        self.assertEqual(res1[0]["avg_rate_pct"], 52.4)

        # 3. Top CPU Consumers
        self.assertEqual(results[2].name, "Top CPU Consumers (Usual Suspects)")
        res2 = results[2].results
        assert res2 is not None
        self.assertEqual(len(res2), 1)
        self.assertEqual(res2[0]["total_cpu_ms"], 320.5)

        # 4. Fuchsia Async Executor Overhead
        self.assertEqual(results[3].name, "Fuchsia Async Executor Overhead")
        res3 = results[3].results
        assert res3 is not None
        self.assertEqual(len(res3), 1)
        self.assertEqual(res3[0]["slice_count"], 450)

        # 5. Binder IPC Breakdown
        self.assertEqual(results[4].name, "Binder IPC Breakdown")
        res4 = results[4].results
        assert res4 is not None
        self.assertEqual(len(res4), 1)
        self.assertEqual(res4[0]["transaction_count"], 85)

        # 6. Suspend and Wake Lease Tracking
        self.assertEqual(results[5].name, "Suspend and Wake Lease Tracking")
        res5 = results[5].results
        assert res5 is not None
        self.assertEqual(len(res5), 1)
        self.assertEqual(res5[0]["event_name"], "acquire_wake_lease:power")

    def test_binder_breakdown_counts_starnix_transactions(self) -> None:
        """Tests that Starnix binder transactions come from the enqueue/dequeue flow chain."""
        mock_tp = MagicMock()
        captured: list[str] = []

        def run_query_mock(sql: str) -> list[dict[str, Any]]:
            captured.append(sql)
            return []

        mock_tp.run_query.side_effect = run_query_mock
        _analyze_binder_overhead(mock_tp, self.all_tables, 10)
        query = captured[0]
        # Round trip from the client's enqueue_transaction to its dequeue_reply.
        for step in [
            "e.name = 'enqueue_transaction'",
            "d.name = 'dequeue_transaction'",
            "r.name = 'enqueue_reply'",
            "c.name = 'dequeue_reply'",
        ]:
            with self.subTest(step=step):
                self.assertIn(step, query)
        self.assertIn("(c.ts - e.ts) AS dur", query)
        self.assertIn("e.name = 'enqueue_oneway'", query)
        self.assertIn("AS oneway_count", query)
        # Linux ftrace slices still count.
        self.assertIn("s.name LIKE 'binder transaction%'", query)

    def test_analyze_empty_results(self) -> None:
        """Tests that empty query results format as empty lists across all 6 sections."""
        plugin = CpuPlugin()
        mock_tp = MagicMock()
        mock_tp.get_tables.return_value = self.all_tables
        mock_tp.run_query.return_value = []

        with patch("cpu.PerfettoTraceProcessor") as mock_tp_class:
            mock_tp_class.return_value.__enter__.return_value = mock_tp
            results = plugin.analyze([], "dummy_trace")

        self.assertEqual(len(results), 6)
        for section in results:
            self.assertTrue(section.name)
            self.assertEqual(section.results, [])

    def test_analyze_missing_schema(self) -> None:
        """Tests that missing schema tables are handled gracefully with section error messages."""
        plugin = CpuPlugin()
        mock_tp = MagicMock()
        mock_tp.get_tables.return_value = set()
        mock_tp.run_query.return_value = []

        with patch("cpu.PerfettoTraceProcessor") as mock_tp_class:
            mock_tp_class.return_value.__enter__.return_value = mock_tp
            results = plugin.analyze([], "dummy_trace")

        self.assertEqual(len(results), 6)
        for section in results:
            assert section.error is not None
            self.assertIn("Required schema tables/views missing", section.error)

    def test_analyze_without_frequency_counters(self) -> None:
        """Tests that Query 2 falls back to core utilization when frequency counters are absent."""
        plugin = CpuPlugin()
        mock_tp = MagicMock()
        # All required tables except counter and process_counter_track
        tables_no_counters = {
            "trace_bounds",
            "thread_state",
            "thread",
            "process",
            "slice",
            "thread_track",
        }
        mock_tp.get_tables.return_value = tables_no_counters

        def run_query_mock(sql: str) -> list[dict[str, Any]]:
            if "running_pct" in sql:
                self.assertNotIn("process_counter_track", sql)
                return [
                    {
                        "cpu": 0,
                        "running_ms": 100.0,
                        "running_pct": 2.0,
                        "avg_rate_pct": None,
                        "min_rate_pct": None,
                        "max_rate_pct": None,
                        "effective_load_pct": 2.0,
                    }
                ]
            return []

        mock_tp.run_query.side_effect = run_query_mock

        with patch("cpu.PerfettoTraceProcessor") as mock_tp_class:
            mock_tp_class.return_value.__enter__.return_value = mock_tp
            results = plugin.analyze([], "dummy_trace")

        self.assertEqual(len(results), 6)
        core_util_section = results[1]
        self.assertEqual(
            core_util_section.name, "Per-Core Utilization & Processing Rate"
        )
        core_results = core_util_section.results
        assert core_results is not None
        self.assertEqual(len(core_results), 1)
        self.assertIsNone(core_results[0]["avg_rate_pct"])

    def test_analyze_query_failure(self) -> None:
        """Tests that runtime SQL query failures return formatted error dicts without crashing."""
        plugin = CpuPlugin()
        mock_tp = MagicMock()
        mock_tp.get_tables.return_value = self.all_tables
        mock_tp.run_query.side_effect = RuntimeError(
            "database disk image is malformed"
        )

        with patch("cpu.PerfettoTraceProcessor") as mock_tp_class:
            mock_tp_class.return_value.__enter__.return_value = mock_tp
            results = plugin.analyze([], "dummy_trace")

        self.assertEqual(len(results), 6)
        for section in results:
            assert section.error is not None
            self.assertIn(
                "Query execution failed: database disk image is malformed",
                section.error,
            )

    def test_analyze_core_utilization_variants_directly(self) -> None:
        """Tests calling from_counters and from_average variants directly."""
        mock_tp = MagicMock()
        mock_tp.run_query.return_value = [
            {
                "cpu": 0,
                "running_ms": 100.0,
                "running_pct": 2.0,
                "avg_rate_pct": 50.0,
                "min_rate_pct": 40.0,
                "max_rate_pct": 60.0,
                "effective_load_pct": 1.0,
            }
        ]
        res_counters = _analyze_core_utilization_from_counters(
            mock_tp, self.all_tables
        )
        self.assertEqual(
            res_counters.name, "Per-Core Utilization & Processing Rate"
        )
        assert res_counters.results is not None
        self.assertEqual(len(res_counters.results), 1)

        res_average = _analyze_core_utilization_from_average(
            mock_tp, self.all_tables
        )
        self.assertEqual(
            res_average.name, "Per-Core Utilization & Processing Rate"
        )
        assert res_average.results is not None
        self.assertEqual(len(res_average.results), 1)

    def test_analyze_with_counter_tables_but_no_power_tracks(self) -> None:
        """Tests that from_average is used when counter tables exist but no kernel:power tracks exist."""
        plugin = CpuPlugin()
        mock_tp = MagicMock()
        mock_tp.get_tables.return_value = self.all_tables

        def run_query_mock(sql: str) -> list[dict[str, Any]]:
            if "LIMIT 1" in sql and "Rate:CPU:%" in sql:
                # Probe query finds no kernel:power tracks
                return []
            if "running_pct" in sql:
                self.assertNotIn("process_counter_track", sql)
                return [
                    {
                        "cpu": 0,
                        "running_ms": 100.0,
                        "running_pct": 2.0,
                        "avg_rate_pct": None,
                        "min_rate_pct": None,
                        "max_rate_pct": None,
                        "effective_load_pct": 2.0,
                    }
                ]
            return []

        mock_tp.run_query.side_effect = run_query_mock

        with patch("cpu.PerfettoTraceProcessor") as mock_tp_class:
            mock_tp_class.return_value.__enter__.return_value = mock_tp
            results = plugin.analyze([], "dummy_trace")

        self.assertEqual(len(results), 6)
        core_util_section = results[1]
        self.assertEqual(
            core_util_section.name, "Per-Core Utilization & Processing Rate"
        )
        core_results = core_util_section.results
        assert core_results is not None
        self.assertEqual(len(core_results), 1)
        self.assertIsNone(core_results[0]["avg_rate_pct"])

    def test_analyze_invalid_limit(self) -> None:
        """Tests that invalid, non-positive, or non-integer limits raise PluginArgumentError."""
        plugin = CpuPlugin()
        for invalid_limit in ["0", "-5"]:
            with self.subTest(limit=invalid_limit):
                with self.assertRaisesRegex(
                    PluginArgumentError, "Limit must be a positive integer"
                ):
                    plugin.analyze(["--limit", invalid_limit], "dummy_trace")

        with self.assertRaisesRegex(PluginArgumentError, "invalid int value"):
            plugin.analyze(["--limit", "abc"], "dummy_trace")

    def test_parse_cpu_mask_rate_track(self) -> None:
        """Tests parsing 64-bit unsigned CPU bitmasks (including bit 63) from track names."""
        self.assertEqual(_parse_cpu_mask_rate_track("CpuMask:Rate:15"), 0b1111)
        self.assertEqual(
            _parse_cpu_mask_rate_track(f"CpuMask:Rate:{1 << 63}"),
            1 << 63,
        )
        self.assertEqual(
            _parse_cpu_mask_rate_track(f"CpuMask:Rate:{(1 << 64) - 1}"),
            (1 << 64) - 1,
        )
        for invalid in (
            "CpuMask:Rate:0",
            f"CpuMask:Rate:{1 << 64}",
            "CpuMask:Rate:-1",
            "CpuMask:Rate:abc",
            "CpuMask:Freq:15",
            "Rate:CPU:0",
        ):
            with self.subTest(track_name=invalid):
                self.assertIsNone(_parse_cpu_mask_rate_track(invalid))

    def test_analyze_core_utilization_from_cpu_mask_counters_e2e(self) -> None:
        """Runs CpuMask + legacy fallback SQL against a real Perfetto trace processor."""
        builder = fxt.Builder()
        builder.add_process(0, "kernel")
        builder.add_thread(0, 1, "cpu-0")
        builder.add_process(100, "app.cm")
        builder.add_thread(100, 101, "worker0")
        builder.add_thread(100, 102, "worker1")
        builder.add_thread(100, 103, "worker2")
        builder.add_thread(100, 104, "worker63")

        # Trace window: [0ms, 100ms].
        # CPUs 0, 1, 2, and 63 each run a worker for 50ms (50% utilization).
        for cpu_idx, tid in ((0, 101), (1, 102), (2, 103), (63, 104)):
            builder.add_context_switch(0, cpu_idx, 3, 0, tid, 0, 20)
            builder.add_context_switch(50_000_000, cpu_idx, 3, tid, 0, 20, 0)
        builder.add_instant("app", "end", 100_000_000, 100, 101)

        # CpuMask 0b11 (3) covers CPUs 0 and 1 at t=0 (rate=500). At t=50ms,
        # CPU 1 transitions to 1000 on 0b10 while CPU 0 moves to a separate
        # overlapping CpuMask 0b01 (1) at rate=800 (verifying overlapping masks
        # merge chronologically per CPU rather than dropping the second track).
        # CpuMask (1 << 63) covers CPU 63 at t=0 (rate=900), verifying unsigned
        # 64-bit counter_id formatting through fxt.Builder and Perfetto.
        #   CPU 0: 500 for [0, 50ms], 800 for [50ms, 100ms] -> avg=65.0%, min=50.0%, max=80.0%
        #   CPU 1: 500 for [0, 50ms], 1000 for [50ms, 100ms] -> avg=75.0%, min=50.0%, max=100.0%
        #   CPU 63: 900 for [0, 100ms] -> avg=90.0%, min=90.0%, max=90.0%
        # Each CPU runs during [0, 50ms], so active_rate is the rate in that
        # interval and effective_load = 50% * active_rate.
        builder.add_counter(
            "kernel:power",
            "CpuMask",
            0,
            0,
            1,
            args={"Rate": 500, "Freq": 1_000_000, "OPP": 1},
            counter_id=0b11,
        )
        builder.add_counter(
            "kernel:power",
            "CpuMask",
            50_000_000,
            0,
            1,
            args={"Rate": 1000, "Freq": 2_000_000, "OPP": 3},
            counter_id=0b10,
        )
        builder.add_counter(
            "kernel:power",
            "CpuMask",
            50_000_000,
            0,
            1,
            args={"Rate": 800, "Freq": 1_600_000, "OPP": 2},
            counter_id=0b01,
        )
        builder.add_counter(
            "kernel:power",
            "CpuMask",
            0,
            0,
            1,
            args={"Rate": 900, "Freq": 2_400_000, "OPP": 3},
            counter_id=1 << 63,
        )
        # Conflicting legacy Rate on CPU 0 must be ignored when CpuMask:Rate covers CPU 0.
        builder.add_counter(
            "kernel:power",
            "Rate",
            0,
            0,
            1,
            args={"CPU": 100},
            counter_id=0,
        )
        # Uncovered CPU 2 falls back to legacy Rate=400 -> avg=40.0%, effective_load=20.0%.
        builder.add_counter(
            "kernel:power",
            "Rate",
            0,
            0,
            1,
            args={"CPU": 400},
            counter_id=2,
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            trace_path = pathlib.Path(tmpdir) / "cpu_mask_cpu.fxt"
            trace_path.write_bytes(builder.to_bytes())

            with PerfettoTraceProcessor(str(trace_path), cache=False) as tp:
                db_objects = tp.get_tables()
                section = _analyze_core_utilization_and_rate(tp, db_objects)

        self.assertIsNone(section.error)
        self.assertEqual(
            section.results,
            [
                {
                    "cpu": 0,
                    "running_ms": 50.0,
                    "running_pct": 50.0,
                    "avg_rate_pct": 65.0,
                    "active_rate_pct": 50.0,
                    "min_rate_pct": 50.0,
                    "max_rate_pct": 80.0,
                    "effective_load_pct": 25.0,
                },
                {
                    "cpu": 1,
                    "running_ms": 50.0,
                    "running_pct": 50.0,
                    "avg_rate_pct": 75.0,
                    "active_rate_pct": 50.0,
                    "min_rate_pct": 50.0,
                    "max_rate_pct": 100.0,
                    "effective_load_pct": 25.0,
                },
                {
                    "cpu": 2,
                    "running_ms": 50.0,
                    "running_pct": 50.0,
                    "avg_rate_pct": 40.0,
                    "active_rate_pct": 40.0,
                    "min_rate_pct": 40.0,
                    "max_rate_pct": 40.0,
                    "effective_load_pct": 20.0,
                },
                {
                    "cpu": 63,
                    "running_ms": 50.0,
                    "running_pct": 50.0,
                    "avg_rate_pct": 90.0,
                    "active_rate_pct": 90.0,
                    "min_rate_pct": 90.0,
                    "max_rate_pct": 90.0,
                    "effective_load_pct": 45.0,
                },
            ],
        )

    def test_analyze_core_utilization_cpu_mask_same_timestamp_tiebreaker(
        self,
    ) -> None:
        """Verifies same-timestamp CpuMask samples break ties by counter row order (c.id ASC)."""
        builder = fxt.Builder()
        builder.add_process(0, "kernel")
        builder.add_thread(0, 1, "cpu-0")
        builder.add_process(100, "app.cm")
        builder.add_thread(100, 101, "worker0")

        # Trace window: [0ms, 100ms], CPU 0 active for 50ms.
        builder.add_context_switch(0, 0, 3, 0, 101, 0, 20)
        builder.add_context_switch(50_000_000, 0, 3, 101, 0, 20, 0)
        builder.add_instant("app", "end", 100_000_000, 100, 101)

        # Starting sample at t=0 (rate=500). At t=50ms, emit two overlapping
        # CpuMask samples covering CPU 0 at the exact same timestamp; the later
        # counter row (rate=900) must deterministically win over the earlier row
        # (rate=200) via `ORDER BY c.ts, c.id ASC`.
        builder.add_counter(
            "kernel:power",
            "CpuMask",
            0,
            0,
            1,
            args={"Rate": 500, "Freq": 1_000_000, "OPP": 1},
            counter_id=0b11,
        )
        builder.add_counter(
            "kernel:power",
            "CpuMask",
            50_000_000,
            0,
            1,
            args={"Rate": 200, "Freq": 400_000, "OPP": 0},
            counter_id=0b11,
        )
        builder.add_counter(
            "kernel:power",
            "CpuMask",
            50_000_000,
            0,
            1,
            args={"Rate": 900, "Freq": 1_800_000, "OPP": 3},
            counter_id=0b01,
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            trace_path = pathlib.Path(tmpdir) / "cpu_mask_tie.fxt"
            trace_path.write_bytes(builder.to_bytes())

            with PerfettoTraceProcessor(str(trace_path), cache=False) as tp:
                db_objects = tp.get_tables()
                section = _analyze_core_utilization_and_rate(tp, db_objects)

        self.assertIsNone(section.error)
        # CPU 0: 500 for [0, 50ms], 900 for [50ms, 100ms] -> avg=70.0%, min=50.0%, max=90.0%.
        # It runs during [0, 50ms] at 500 -> active=50.0%, effective_load=25.0%.
        self.assertEqual(
            section.results,
            [
                {
                    "cpu": 0,
                    "running_ms": 50.0,
                    "running_pct": 50.0,
                    "avg_rate_pct": 70.0,
                    "active_rate_pct": 50.0,
                    "min_rate_pct": 50.0,
                    "max_rate_pct": 90.0,
                    "effective_load_pct": 25.0,
                }
            ],
        )

    def test_analyze_core_utilization_weights_running_time_by_current_rate(
        self,
    ) -> None:
        """Verifies effective_load_pct uses the rate while running, not the rate over idle time."""
        builder = fxt.Builder()
        builder.add_process(0, "kernel")
        builder.add_thread(0, 1, "cpu-0")
        # Name tid 0 "idle" so its Running slices between workers count as idle.
        builder.add_thread(0, 0, "idle")
        builder.add_process(100, "app.cm")
        builder.add_thread(100, 101, "worker0")
        builder.add_thread(100, 102, "worker1")
        builder.add_thread(100, 103, "worker2")

        # Trace window: [0ms, 100ms].
        # CPU 0 runs during [50ms, 80ms]. CPU 1 runs during [0ms, 10ms].
        # CPU 2 runs during [20ms, 30ms] and has no rate counters.
        builder.add_context_switch(50_000_000, 0, 3, 0, 101, 0, 20)
        builder.add_context_switch(80_000_000, 0, 3, 101, 0, 20, 0)
        builder.add_context_switch(0, 1, 3, 0, 102, 0, 20)
        builder.add_context_switch(10_000_000, 1, 3, 102, 0, 20, 0)
        builder.add_context_switch(20_000_000, 2, 3, 0, 103, 0, 20)
        builder.add_context_switch(30_000_000, 2, 3, 103, 0, 20, 0)
        builder.add_instant("app", "end", 100_000_000, 100, 101)

        # CPU 0 idles at 200 and ramps to 1000 after it starts running, so its
        # running slice straddles a rate step:
        #   200 for [0, 60ms], 1000 for [60ms, 80ms], 200 for [80ms, 100ms]
        #   -> avg=36.0%, active=(10ms * 200 + 20ms * 1000) / 30ms = 73.3%,
        #      effective_load=22ms / 100ms = 22.0%.
        # The time-averaged formula would report 30% * 36% = 10.8%, and taking
        # the rate at the slice start would report 30% * 20% = 6.0%.
        for ts, rate in ((0, 200), (60_000_000, 1000), (80_000_000, 200)):
            builder.add_counter(
                "kernel:power",
                "CpuMask",
                ts,
                0,
                1,
                args={"Rate": rate, "Freq": rate * 1000, "OPP": 0},
                counter_id=0b01,
            )
        # CPU 1's first (legacy) rate sample arrives at 20ms, after it ran.
        # Running time before the first sample counts at that first rate:
        #   -> avg=60.0% over [20ms, 100ms], active=60.0%, effective_load=6.0%.
        builder.add_counter(
            "kernel:power",
            "Rate",
            20_000_000,
            0,
            1,
            args={"CPU": 600},
            counter_id=1,
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            trace_path = pathlib.Path(tmpdir) / "cpu_busy_rate.fxt"
            trace_path.write_bytes(builder.to_bytes())

            with PerfettoTraceProcessor(str(trace_path), cache=False) as tp:
                db_objects = tp.get_tables()
                section = _analyze_core_utilization_and_rate(tp, db_objects)

        self.assertIsNone(section.error)
        self.assertEqual(
            section.results,
            [
                {
                    "cpu": 0,
                    "running_ms": 30.0,
                    "running_pct": 30.0,
                    "avg_rate_pct": 36.0,
                    "active_rate_pct": 73.3,
                    "min_rate_pct": 20.0,
                    "max_rate_pct": 100.0,
                    "effective_load_pct": 22.0,
                },
                {
                    "cpu": 1,
                    "running_ms": 10.0,
                    "running_pct": 10.0,
                    "avg_rate_pct": 60.0,
                    "active_rate_pct": 60.0,
                    "min_rate_pct": 60.0,
                    "max_rate_pct": 60.0,
                    "effective_load_pct": 6.0,
                },
                # Without rate counters, effective_load_pct falls back to running_pct.
                {
                    "cpu": 2,
                    "running_ms": 10.0,
                    "running_pct": 10.0,
                    "avg_rate_pct": None,
                    "active_rate_pct": None,
                    "min_rate_pct": None,
                    "max_rate_pct": None,
                    "effective_load_pct": 10.0,
                },
            ],
        )


if __name__ == "__main__":
    unittest.main()
