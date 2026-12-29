#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for cpu.py."""

import unittest
from collections.abc import Mapping, Sequence
from typing import cast

from trace_processing import trace_model, trace_time
from trace_processing.metrics import cpu

_IDLE_TID = 70


def _cs(ms: int, incoming: int, outgoing: int) -> trace_model.ContextSwitch:
    """A context switch at `ms`. TID `_IDLE_TID` is the idle thread."""

    def prio(tid: int) -> int:
        return trace_model.INT32_MIN if tid == _IDLE_TID else 612

    return trace_model.ContextSwitch(
        trace_time.TimePoint(ms * 1000000),
        incoming,
        outgoing,
        prio(incoming),
        prio(outgoing),
        trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
        {},
    )


def _rate(cpu_id: int, ms: int, rate: float) -> trace_model.Event:
    return trace_model.CounterEvent.consume_dict(
        {
            "cat": "kernel:power",
            "name": f"Rate:{cpu_id}",
            "id": str(cpu_id),
            "pid": 0,
            "tid": 0,
            "ts": ms * 1000,
            "args": {"CPU": rate},
        }
    )


def _usage(ms: int) -> trace_model.Event:
    return trace_model.CounterEvent(
        id=None,
        category="system_metrics",
        name="cpu_usage",
        start=trace_time.TimePoint(ms * 1000000),
        pid=9999,
        tid=9999,
        args={"average_cpu_percentage": 10.0},
    )


def _sched_model(
    records: Mapping[int, Sequence[trace_model.SchedulingRecord]],
    events: list[trace_model.Event],
) -> trace_model.Model:
    """A model with worker threads 1 and 2, `records`, and `events`."""
    return trace_model.Model(
        [
            trace_model.Process(
                1000,
                "process",
                [trace_model.Thread(1, "worker"), trace_model.Thread(2, "w2")],
            ),
            trace_model.Process(
                9999,
                "KernelPower",
                [trace_model.Thread(9999, "DVFS", events)],
            ),
        ],
        records,
    )


def _normalized_load(model: trace_model.Model) -> Sequence[float]:
    results = cpu.CpuMetricsProcessor(aggregates_only=False).process_metrics(
        model
    )
    by_label = {r.label: r.values for r in results}
    return by_label["CpuNormalizedLoad"]


class CpuBreakdownTest(unittest.TestCase):
    """CPU breakdown tests."""

    def assertBreakdownAlmostEqual[
        B: (cpu.ProcessBreakdown, cpu.ThreadBreakdown)
    ](self, first: B, second: B, places: int,) -> None:
        self.assertEqual(len(first), len(second))
        for first_breakdown_metric, second_breakdown_metric in zip(
            first, second, strict=True
        ):
            self.assertEqual(
                first_breakdown_metric.keys(), second_breakdown_metric.keys()
            )
            for key in first_breakdown_metric:
                if key in {"percent", "normalized_percent"}:
                    self.assertAlmostEqual(
                        first_breakdown_metric[key],  # type: ignore
                        second_breakdown_metric[key],  # type: ignore
                        places=places,
                    )
                else:
                    self.assertEqual(
                        first_breakdown_metric[key],  # type: ignore
                        second_breakdown_metric[key],  # type: ignore
                    )

    def construct_trace_model(self) -> trace_model.Model:
        threads = [trace_model.Thread(i, f"thread-{i}") for i in range(1, 5)]
        processes = [
            # Process with PID 1000 and threads with TIDs 1, 2, 3, 4.
            trace_model.Process(1000, "big_process", threads),
            # Process with PID 2000 and thread with TID 100.
            trace_model.Process(
                2000, "small_process", [trace_model.Thread(100, "small-thread")]
            ),
        ]

        # CPU 2.
        # Total time: 0 to 8000000000 = 8000 ms.
        records_2: list[trace_model.SchedulingRecord] = [
            # "thread-1" is active from 0 - 1500 ms, 1500 total duration.
            trace_model.ContextSwitch(
                trace_time.TimePoint(0),
                1,
                100,
                612,
                612,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            trace_model.ContextSwitch(
                trace_time.TimePoint(1500000000),
                100,
                1,
                612,
                612,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            # "small-thread" is active from 1500 to 2000 ms, 500 total duration.
            trace_model.ContextSwitch(
                trace_time.TimePoint(2000000000),
                1,
                100,
                612,
                612,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            # "thread-2" is active from 3000-8000 ms, 5000 total duration.
            # Switch the order of adding to records - shouldn't change behavior.
            trace_model.ContextSwitch(
                trace_time.TimePoint(8000000000),
                100,
                2,
                612,
                612,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            trace_model.ContextSwitch(
                trace_time.TimePoint(3000000000),
                2,
                70,
                612,
                612,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            trace_model.Waking(trace_time.TimePoint(3000000000), 2, 612, {}),
        ]

        # CPU 3.
        # Total time: 3000000000 to 6000000000 = 3000 ms.
        records_3: list[trace_model.SchedulingRecord] = [
            # "thread-3" (incoming) is idle; don't log it in breakdown,
            # but do log it in the total CPU duration for CPU 3.
            trace_model.ContextSwitch(
                trace_time.TimePoint(3000000000),
                3,
                70,
                trace_model.INT32_MIN,
                612,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            # "thread-3" (outgoing) is idle; don't log it.
            trace_model.ContextSwitch(
                trace_time.TimePoint(4000000000),
                70,
                3,
                trace_model.INT32_MIN,
                trace_model.INT32_MIN,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            # TID 70 (outgoing) is idle; don't log it in breakdown,
            # but do log it in the total CPU duration for CPU 3.
            # "thread-2" (incoming) is not idle.
            trace_model.ContextSwitch(
                trace_time.TimePoint(5000000000),
                2,
                70,
                612,
                trace_model.INT32_MIN,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            # "thread-2" (outgoing) is not idle; log it.
            trace_model.ContextSwitch(
                trace_time.TimePoint(6000000000),
                3,
                2,
                trace_model.INT32_MIN,
                612,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
        ]

        # CPU 5.
        # Total time: 500000000 to 6000000000 = 5500
        records_5: list[trace_model.SchedulingRecord] = []
        # Add 5 Waking and ContextSwitch events for "thread-1" where the incoming_tid
        # is 1 and the outgoing_tid (70) is not mapped to a Thread in our Process.
        for i in range(1, 7):
            records_5.append(
                trace_model.Waking(
                    trace_time.TimePoint(i * 1000000000 - 500000000),
                    1,
                    3122,
                    {},
                )
            )
            records_5.append(
                trace_model.ContextSwitch(
                    trace_time.TimePoint(i * 1000000000 - 500000000),
                    1,
                    70,
                    3122,
                    3122,
                    trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    {},
                )
            )

            # Add 5 Waking events for the tid = 70 Thread.
            records_5.append(
                trace_model.Waking(
                    trace_time.TimePoint(i * 1000000000), 70, 3122, {}
                )
            )
            # Add 5 ContextSwitch events for "thread-1" where the outgoing_tid is 1.
            # "thread-1" is active from i*500 to i*1000, i.e. 500 ms increments. This happens 5 times = 2500 ms.
            records_5.append(
                trace_model.ContextSwitch(
                    trace_time.TimePoint(i * 1000000000),
                    70,
                    1,
                    3122,
                    3122,
                    trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    {},
                )
            )

        scheduling_records = {2: records_2, 3: records_3, 5: records_5}

        # Simulate processing rate shifts on CPU 2
        power_configs = [
            # "thread-1" is active from 0 - 1500 ms.
            (0, 1000),
            (400000, 798),
            (800000, 506),
            (1200000, 360),
            # "small-thread" is active from 1500 - 2000 ms.
            (1500000, 1000),
            (1600000, 798),
            (1700000, 506),
            (1800000, 360),
            # Idle/Skipped from 2000 - 3000 ms.
            (2000000, 506),
            # "thread-2" is active from 3000 - 8000 ms.
            (3000000, 798),
            (4000000, 1000),
            (5000000, 798),
            (6000000, 506),
            (7000000, 360),
        ]
        power_events = [
            trace_model.CounterEvent.consume_dict(
                {
                    "cat": "kernel:power",
                    "name": "Rate:2",
                    "id": "2",
                    "pid": 0,
                    "tid": 0,
                    "ts": ts,
                    "args": {"CPU": rate},
                }
            )
            for ts, rate in power_configs
        ]

        dvfs_process = trace_model.Process(
            9999,
            "KernelPower",
            [
                trace_model.Thread(
                    9999, "DVFS", cast(list[trace_model.Event], power_events)
                )
            ],
        )
        processes.append(dvfs_process)

        return trace_model.Model(processes, scheduling_records)

    def construct_trace_model_with_skips(self) -> trace_model.Model:
        processes = [
            trace_model.Process(
                1000,
                "process",
                [
                    trace_model.Thread(1, "thread-1"),
                    trace_model.Thread(2, "thread-2"),
                    trace_model.Thread(3, "thread-3"),
                ],
            )
        ]
        scheduling_records = {
            2: [
                # "thread-1" is active from 0 - 1500 ms, 1500 total duration.
                trace_model.ContextSwitch(
                    trace_time.TimePoint(0),
                    1,
                    100,
                    612,
                    612,
                    trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    {},
                ),
                trace_model.ContextSwitch(
                    trace_time.TimePoint(1500000000),
                    100,
                    1,
                    612,
                    612,
                    trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    {},
                ),
                trace_model.Waking(
                    trace_time.TimePoint(3000000000), 2, 612, {}
                ),
                # Missing transition from thread 1 to 2. Log this skip of 1500 ms.
                trace_model.ContextSwitch(
                    trace_time.TimePoint(3000000000),
                    1,
                    2,
                    612,
                    612,
                    trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    {},
                ),
                trace_model.Waking(
                    trace_time.TimePoint(4000000000), 3, 612, {}
                ),
                # Missing transition from thread 3 to 2. Log this skip of 1000 ms.
                trace_model.ContextSwitch(
                    trace_time.TimePoint(4000000000),
                    3,
                    2,
                    612,
                    612,
                    trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    {},
                ),
                # Correct transition from thread 2 to 3, 1000 total duration.
                trace_model.ContextSwitch(
                    trace_time.TimePoint(5000000000),
                    70,
                    3,
                    612,
                    612,
                    trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    {},
                ),
            ]
        }
        return trace_model.Model(processes, scheduling_records)

    def test_process_metrics(self) -> None:
        model = self.construct_trace_model()

        self.assertEqual(model.processes[0].name, "big_process")
        self.assertEqual(len(model.processes[0].threads), 4)
        self.assertEqual(model.processes[1].name, "small_process")
        self.assertEqual(len(model.processes[1].threads), 1)

        processor = cpu.CpuMetricsProcessor()
        name, breakdown = processor.process_freeform_metrics(model)
        # TODO(https://github.com/python/mypy/issues/18176): eliminate this
        # cast and local field; the type-checker ought understand that a
        # ThreadBreakdown is suitable to use where a metrics.JSON is needed.
        thread_breakdown = cast(cpu.ThreadBreakdown, breakdown)
        self.assertEqual(name, processor.FREEFORM_METRICS_FILENAME)

        self.assertEqual(len(thread_breakdown), 5)

        # Each process: thread has the correct numbers for each CPU.
        # Sorted by descending cpu and descending percent.
        # Note that neither thread-3 nor thread-4 are logged because
        # they are idle or there is no duration.
        self.assertBreakdownAlmostEqual(
            thread_breakdown,
            (
                cpu.ThreadBreakdownMetric(
                    {
                        "process_name": "big_process",
                        "thread_name": "thread-1",
                        "tid": 1,
                        "cpu": 5,
                        "percent": 54.545,
                        "duration": 3000.0,
                        "normalized_percent": 54.545,
                        "normalized_duration": 3000.0,
                        "duration_per_rate": {"1000": 3000.0},
                    }
                ),
                cpu.ThreadBreakdownMetric(
                    {
                        "process_name": "big_process",
                        "thread_name": "thread-2",
                        "tid": 2,
                        "cpu": 3,
                        "percent": 33.333,
                        "duration": 1000.0,
                        "normalized_percent": 33.333,
                        "normalized_duration": 1000.0,
                        "duration_per_rate": {"1000": 1000.0},
                    }
                ),
                cpu.ThreadBreakdownMetric(
                    {
                        "process_name": "big_process",
                        "thread_name": "thread-2",
                        "tid": 2,
                        "cpu": 2,
                        "percent": 62.5,
                        "duration": 5000.0,
                        "normalized_percent": 43.275,
                        "normalized_duration": 3462.0,
                        "duration_per_rate": {
                            "1000": 1000.0,
                            "798": 2000.0,
                            "506": 1000.0,
                            "360": 1000.0,
                        },
                    }
                ),
                cpu.ThreadBreakdownMetric(
                    {
                        "process_name": "big_process",
                        "thread_name": "thread-1",
                        "tid": 1,
                        "cpu": 2,
                        "percent": 18.75,
                        "duration": 1500.0,
                        "normalized_percent": 12.87,
                        "normalized_duration": 1029.6,
                        "duration_per_rate": {
                            "1000": 400.0,
                            "798": 400.0,
                            "506": 400.0,
                            "360": 300.0,
                        },
                    }
                ),
                cpu.ThreadBreakdownMetric(
                    {
                        "process_name": "small_process",
                        "thread_name": "small-thread",
                        "tid": 100,
                        "cpu": 2,
                        "percent": 6.25,
                        "duration": 500.0,
                        "normalized_percent": 3.78,
                        "normalized_duration": 302.4,
                        "duration_per_rate": {
                            "1000": 100.0,
                            "798": 100.0,
                            "506": 100.0,
                            "360": 200.0,
                        },
                    }
                ),
            ),
            places=3,
        )

    def test_group_by_process_name(self) -> None:
        model = self.construct_trace_model()

        processor = cpu.CpuMetricsProcessor()
        name, breakdown = processor.process_freeform_metrics(model)
        # TODO(https://github.com/python/mypy/issues/18176): eliminate this
        # cast and local field; the type-checker ought understand that a
        # ProcessBreakdown is suitable to use where a metrics.JSON is needed.
        thread_breakdown = cast(cpu.ThreadBreakdown, breakdown)
        self.assertEqual(name, processor.FREEFORM_METRICS_FILENAME)
        consolidated_breakdown = cpu.group_by_process_name(
            thread_breakdown,
        )
        self.assertEqual(len(consolidated_breakdown), 4)

        # Each process has been consolidated.
        # Sorted by descending cpu and descending percent.
        self.assertBreakdownAlmostEqual(
            consolidated_breakdown,  # type: ignore
            [
                {
                    "process_name": "big_process",
                    "cpu": 5,
                    "percent": 54.545,
                    "duration": 3000.0,
                    "normalized_percent": 54.545,
                    "normalized_duration": 3000.0,
                    "duration_per_rate": {"1000": 3000.0},
                },
                {
                    "process_name": "big_process",
                    "cpu": 3,
                    "percent": 33.333,
                    "duration": 1000.0,
                    "normalized_percent": 33.333,
                    "normalized_duration": 1000.0,
                    "duration_per_rate": {"1000": 1000.0},
                },
                {
                    "process_name": "big_process",
                    "cpu": 2,
                    "percent": 81.25,
                    "duration": 6500.0,
                    "normalized_percent": 56.145,
                    "normalized_duration": 4491.6,
                    "duration_per_rate": {
                        "1000": 1400.0,
                        "798": 2400.0,
                        "506": 1400.0,
                        "360": 1300.0,
                    },
                },
                {
                    "process_name": "small_process",
                    "cpu": 2,
                    "percent": 6.25,
                    "duration": 500.0,
                    "normalized_percent": 3.78,
                    "normalized_duration": 302.4,
                    "duration_per_rate": {
                        "1000": 100.0,
                        "798": 100.0,
                        "506": 100.0,
                        "360": 200.0,
                    },
                },
            ],
            places=3,
        )

    def test_process_metrics_with_skips(self) -> None:
        model = self.construct_trace_model_with_skips()

        self.assertEqual(model.processes[0].name, "process")
        self.assertEqual(len(model.processes[0].threads), 3)

        # Keep logs for skipped records logging.
        with self.assertLogs(cpu._LOGGER, level="WARNING") as context_manager:
            processor = cpu.CpuMetricsProcessor()
            name, breakdown = processor.process_freeform_metrics(model)
            # TODO(https://github.com/python/mypy/issues/18176): eliminate
            # this cast and local field; the type-checker ought understand
            # that a ThreadBreakdown is suitable to use where a metrics.JSON
            # is needed.
            thread_breakdown = cast(cpu.ThreadBreakdown, breakdown)
            self.assertEqual(name, processor.FREEFORM_METRICS_FILENAME)

        self.assertEqual(len(thread_breakdown), 2)

        # Each process: thread has the correct numbers for each CPU.
        self.assertBreakdownAlmostEqual(
            thread_breakdown,
            (
                cpu.ThreadBreakdownMetric(
                    {
                        "process_name": "process",
                        "thread_name": "thread-1",
                        "tid": 1,
                        "cpu": 2,
                        "percent": 30.0,
                        "duration": 1500.0,
                        "normalized_percent": 30.0,
                        "normalized_duration": 1500.0,
                        "duration_per_rate": {"1000": 1500.0},
                    }
                ),
                cpu.ThreadBreakdownMetric(
                    {
                        "process_name": "process",
                        "thread_name": "thread-3",
                        "tid": 3,
                        "cpu": 2,
                        "percent": 20.0,
                        "duration": 1000.0,
                        "normalized_percent": 20.0,
                        "normalized_duration": 1000.0,
                        "duration_per_rate": {"1000": 1000.0},
                    }
                ),
            ),
            places=3,
        )

        # Skipped records are logged.
        self.assertRegex(
            context_manager.output[0],
            r"Possibly missing ContextSwitch "
            r"record\(s\) in trace for these CPUs and durations: {2: 2500.0}",
        )

    def _single_thread_model(
        self,
        idle_rate: float,
        usage_sample_ms: Sequence[int] = (),
        with_sched: bool = True,
    ) -> trace_model.Model:
        """One thread busy at rate 500 for 1000 ms on CPU 0, then idle.

        The CPU covers 0 to 4000 ms. Only the rate during the idle part
        (1000 to 4000 ms) depends on `idle_rate`. `usage_sample_ms` adds
        `cpu_usage` counter samples at those times.
        """
        thread = trace_model.Thread(1, "worker")
        processes = [trace_model.Process(1000, "process", [thread])]
        records: list[trace_model.SchedulingRecord] = [
            # "worker" switches in at 0 ms.
            trace_model.ContextSwitch(
                trace_time.TimePoint(0),
                1,
                70,
                612,
                trace_model.INT32_MIN,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            # "worker" switches out at 1000 ms; the idle thread (TID 70) runs.
            trace_model.ContextSwitch(
                trace_time.TimePoint(1000000000),
                70,
                1,
                trace_model.INT32_MIN,
                612,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
            # The idle thread switches out at 4000 ms.
            trace_model.ContextSwitch(
                trace_time.TimePoint(4000000000),
                1,
                70,
                612,
                trace_model.INT32_MIN,
                trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                {},
            ),
        ]
        power_events = [
            trace_model.CounterEvent.consume_dict(
                {
                    "cat": "kernel:power",
                    "name": "Rate:0",
                    "id": "0",
                    "pid": 0,
                    "tid": 0,
                    "ts": ts,
                    "args": {"CPU": rate},
                }
            )
            for ts, rate in [(0, 500.0), (1000000, idle_rate)]
        ]
        usage_events = [
            trace_model.CounterEvent(
                id=None,
                category="system_metrics",
                name="cpu_usage",
                start=trace_time.TimePoint(ms * 1000000),
                pid=9999,
                tid=9999,
                args={"average_cpu_percentage": 10.0},
            )
            for ms in usage_sample_ms
        ]
        processes.append(
            trace_model.Process(
                9999,
                "KernelPower",
                [
                    trace_model.Thread(
                        9999,
                        "DVFS",
                        cast(
                            list[trace_model.Event],
                            power_events + usage_events,
                        ),
                    )
                ],
            )
        )
        return trace_model.Model(processes, {0: records} if with_sched else {})

    def test_normalized_percent_ignores_idle_rate(self) -> None:
        # The thread's work is the same in both models; only the rate the
        # idle CPU sits at differs. normalized_percent must not move.
        for idle_rate in (100.0, 1000.0):
            with self.subTest(idle_rate=idle_rate):
                model = self._single_thread_model(idle_rate)
                processor = cpu.CpuMetricsProcessor()
                _, breakdown = processor.process_freeform_metrics(model)
                thread_breakdown = cast(cpu.ThreadBreakdown, breakdown)
                self.assertEqual(len(thread_breakdown), 1)
                metric = thread_breakdown[0]
                self.assertAlmostEqual(metric["percent"], 25.0)
                self.assertAlmostEqual(metric["normalized_duration"], 500.0)
                # 500 ms of top-rate work over a 4000 ms window.
                self.assertAlmostEqual(metric["normalized_percent"], 12.5)

    def test_normalized_load_ignores_idle_rate(self) -> None:
        # Samples at 1000 and 3000 ms cover [0, 1000] (busy at rate 500) and
        # [1000, 3000] (idle). The idle rate must not change either window.
        for idle_rate in (100.0, 1000.0):
            with self.subTest(idle_rate=idle_rate):
                model = self._single_thread_model(
                    idle_rate, usage_sample_ms=(1000, 3000)
                )
                load = _normalized_load(model)
                self.assertEqual(len(load), 2)
                self.assertAlmostEqual(load[0], 50.0)
                self.assertAlmostEqual(load[1], 0.0)

    def test_normalized_load_splits_slices_at_window_edges(self) -> None:
        # Samples at 500 and 1500 ms. The first window, [-500, 500], is only
        # covered from 0 ms: 500 ms busy at rate 500 over 500 ms covered is
        # 50%. The second window, [500, 1500], gets the rest of the busy
        # slice (500 ms at rate 500) plus 500 ms idle: 25%.
        model = self._single_thread_model(1000.0, usage_sample_ms=(500, 1500))
        load = _normalized_load(model)
        self.assertEqual(len(load), 2)
        self.assertAlmostEqual(load[0], 50.0)
        self.assertAlmostEqual(load[1], 25.0)

    def test_normalized_load_skips_window_without_context_switches(
        self,
    ) -> None:
        # The window ending at 6000 ms, [4000, 6000], is past the last
        # context switch, so it is dropped rather than reported as 0%.
        model = self._single_thread_model(
            1000.0, usage_sample_ms=(1000, 4000, 6000)
        )
        load = _normalized_load(model)
        self.assertEqual(len(load), 2)
        self.assertAlmostEqual(load[0], 50.0)
        self.assertAlmostEqual(load[1], 0.0)

    def test_normalized_metrics_skipped_without_covered_windows(
        self,
    ) -> None:
        cases = {
            # Rate events but no context switches.
            "no_context_switches": ((1000, 3000), False),
            # Context switches cover 0 to 4000 ms, and both windows are later.
            "windows_past_context_switches": ((10000, 20000), True),
        }
        for name, (usage_sample_ms, with_sched) in cases.items():
            with self.subTest(name):
                model = self._single_thread_model(
                    1000.0,
                    usage_sample_ms=usage_sample_ms,
                    with_sched=with_sched,
                )
                with self.assertLogs(cpu._LOGGER, level="INFO") as logs:
                    results = cpu.CpuMetricsProcessor().process_metrics(model)
                labels = {r.label for r in results}
                self.assertIn("CpuAverage", labels)
                self.assertFalse(
                    any(label.startswith("CpuNormalized") for label in labels)
                )
                self.assertTrue(
                    any(
                        "skipping normalized cpu metrics" in o
                        for o in logs.output
                    )
                )

    def test_normalized_aggregates_on_multiple_cpus(self) -> None:
        # CPU 0: "worker" (TID 1) runs 0 to 1000 ms, with the rate dropping
        # from 1000 to 250 at 500 ms. The switches at 1000 and 2000 ms don't
        # chain (missing records), so 1000 to 2000 ms is not covered. Idle
        # from 2000 to 4000 ms.
        # CPU 1: Rate events but no context switches, so idle from 0 to
        # 4000 ms (the span of context switches on any CPU).
        model = _sched_model(
            {
                0: (
                    _cs(0, 1, _IDLE_TID),
                    _cs(1000, _IDLE_TID, 1),
                    _cs(2000, _IDLE_TID, 2),
                    _cs(4000, 1, _IDLE_TID),
                )
            },
            [
                _rate(0, 0, 1000.0),
                _rate(0, 500, 250.0),
                _rate(1, 0, 1000.0),
                _usage(1000),
                _usage(4000),
            ],
        )

        results = cpu.CpuMetricsProcessor().process_metrics(model)
        by_label = {r.label: r.values for r in results}
        # Window [0, 1000]: CPU 0 does 500 + 500 * 0.25 = 625 ms of top-rate
        # work, and both CPUs cover 1000 ms: 625 / 2000 = 31.25%.
        # Window [1000, 4000]: CPU 0 covers only 2000 to 4000 ms (idle), and
        # CPU 1 covers all 3000 ms: 0%.
        self.assertAlmostEqual(by_label["CpuNormalizedMax"][0], 31.25)
        self.assertAlmostEqual(by_label["CpuNormalizedMin"][0], 0.0)
        # The average weighs each window by covered CPU time, so it equals
        # total work over total covered time: 625 / (2000 + 5000).
        self.assertAlmostEqual(
            by_label["CpuNormalizedAverage"][0], 625 / 7000 * 100
        )

    def test_normalized_load_counts_cpus_without_switches_as_idle(
        self,
    ) -> None:
        # CPU 0: "worker" runs 0 to 1000 ms at the top rate, then idle to
        # 2000 ms. CPU 1 has no context switches of its own, so it is idle
        # from 0 to 2000 ms in every case: 1000 ms of work over 2000 ms of
        # covered time is 50% in the window [0, 1000].
        cpu0 = (
            _cs(0, 1, _IDLE_TID),
            _cs(1000, _IDLE_TID, 1),
            _cs(2000, 1, _IDLE_TID),
        )
        events = [_rate(0, 0, 1000.0), _usage(1000), _usage(2000)]
        waking = trace_model.Waking(trace_time.TimePoint(500 * 1000000), 1, 0)
        cases: Mapping[
            str, tuple[Sequence[trace_model.SchedulingRecord], bool]
        ] = {
            "rate_events_only": ((), True),
            "waking_only": ((waking,), False),
            # A single idle switch, as a caller adds when it slices a trace,
            # stays idle until the end of the span.
            "single_idle_switch": ((_cs(0, _IDLE_TID, _IDLE_TID),), False),
        }
        for name, (cpu1, cpu1_rate) in cases.items():
            with self.subTest(name):
                records = {0: cpu0, 1: cpu1} if cpu1 else {0: cpu0}
                cpu1_events = [_rate(1, 0, 1000.0)] if cpu1_rate else []
                model = _sched_model(records, events + cpu1_events)
                load = _normalized_load(model)
                self.assertEqual(len(load), 2)
                self.assertAlmostEqual(load[0], 50.0)
                self.assertAlmostEqual(load[1], 0.0)

    def test_normalized_load_extends_final_idle_to_span_end(self) -> None:
        # CPU 0: "worker" runs 0 to 1000 ms, and its last switch is to idle,
        # so it stays idle until 4000 ms, the last switch on any CPU.
        # CPU 1: "w2" runs 0 to 4000 ms. CPU 1 has no Rate events, so it
        # counts at the top rate.
        model = _sched_model(
            {
                0: (_cs(0, 1, _IDLE_TID), _cs(1000, _IDLE_TID, 1)),
                1: (_cs(0, 2, _IDLE_TID), _cs(4000, _IDLE_TID, 2)),
            },
            [_rate(0, 0, 500.0), _usage(2000), _usage(4000)],
        )
        # Both windows, [1000, 2000] and [2000, 4000], have CPU 1 busy and
        # CPU 0 idle: 50%.
        load = _normalized_load(model)
        self.assertEqual(len(load), 2)
        self.assertAlmostEqual(load[0], 50.0)
        self.assertAlmostEqual(load[1], 50.0)

    def test_normalized_load_sorts_and_skips_bad_records(self) -> None:
        # Records are out of order and include a Waking record and a
        # zero-length slice. After sorting, "worker" runs 0 to 1000 ms at
        # rate 500, then idle to 2000 ms.
        model = _sched_model(
            {
                0: (
                    _cs(2000, 1, _IDLE_TID),
                    _cs(1000, _IDLE_TID, 1),
                    trace_model.Waking(
                        trace_time.TimePoint(500 * 1000000), 1, 0
                    ),
                    _cs(0, 1, 1),
                    _cs(0, 1, _IDLE_TID),
                )
            },
            [_rate(0, 0, 500.0), _usage(1000), _usage(2000)],
        )
        load = _normalized_load(model)
        self.assertEqual(len(load), 2)
        self.assertAlmostEqual(load[0], 50.0)
        self.assertAlmostEqual(load[1], 0.0)

    def test_normalized_load_extends_first_idle_to_span_start(self) -> None:
        # CPU 0: "worker" runs 0 to 2000 ms at the top rate.
        # CPU 1: its first switch, at 1000 ms, is from the idle thread, so it
        # was idle since 0 ms, the first switch on any CPU. Then "w2" runs to
        # 2000 ms. CPU 1 has no Rate events, so it counts at the top rate.
        model = _sched_model(
            {
                0: (_cs(0, 1, _IDLE_TID), _cs(2000, _IDLE_TID, 1)),
                1: (_cs(1000, 2, _IDLE_TID), _cs(2000, _IDLE_TID, 2)),
            },
            [_rate(0, 0, 1000.0), _usage(1000), _usage(2000)],
        )
        # Window [0, 1000]: CPU 0 busy, CPU 1 idle: 50%.
        # Window [1000, 2000]: both busy: 100%.
        load = _normalized_load(model)
        self.assertEqual(len(load), 2)
        self.assertAlmostEqual(load[0], 50.0)
        self.assertAlmostEqual(load[1], 100.0)

    def test_cpu_processing_rate_timeline_with_rates(self) -> None:
        rates = [
            cpu.ProcessingRateSample(timestamp_ms=100.0, rate=1000.0),
            cpu.ProcessingRateSample(timestamp_ms=200.0, rate=798.0),
            cpu.ProcessingRateSample(timestamp_ms=300.0, rate=506.0),
            cpu.ProcessingRateSample(timestamp_ms=400.0, rate=360.0),
        ]
        timeline = cpu.CpuProcessingRateTimeline(rates)

        slices = timeline.get_virtual_slices(0.0, 500.0)
        self.assertEqual(len(slices), 5)

        # 0.0 -> 100.0: rate=1000.0 (default before first change)
        self.assertEqual(
            slices[0],
            cpu.VirtualProcessingSlice(duration=100.0, rate=1000.0),
        )
        self.assertEqual(
            slices[1], cpu.VirtualProcessingSlice(duration=100.0, rate=1000.0)
        )
        self.assertEqual(
            slices[2], cpu.VirtualProcessingSlice(duration=100.0, rate=798.0)
        )
        self.assertEqual(
            slices[3], cpu.VirtualProcessingSlice(duration=100.0, rate=506.0)
        )
        self.assertEqual(
            slices[4], cpu.VirtualProcessingSlice(duration=100.0, rate=360.0)
        )

    def test_process_metrics_with_cpu_mask_power_counters(self) -> None:
        # Build a model with the same scheduling records as construct_trace_model(),
        # but drive CPU 2's processing rates from CpuMask counters (counter_id =
        # 1 << 2) alongside a conflicting legacy Rate:2 counter to verify precedence.
        base_model = self.construct_trace_model()
        processes = [p for p in base_model.processes if p.name != "KernelPower"]
        legacy_events = [
            e
            for p in base_model.processes
            if p.name == "KernelPower"
            for t in p.threads
            for e in t.events
            if isinstance(e, trace_model.CounterEvent)
        ]

        power_events: list[trace_model.Event] = [
            # Conflicting legacy Rate counter on CPU 2 must be ignored when
            # CpuMask:Rate covers CPU 2.
            trace_model.CounterEvent(
                id=2,
                category="",
                name="Rate",
                start=trace_time.TimePoint(0),
                pid=0,
                tid=0,
                args={"CPU": 100.0},
            ),
        ]
        for idx, ev in enumerate(legacy_events):
            rate = float(ev.args["CPU"])
            power_events.append(
                trace_model.CounterEvent(
                    id=1 << 2,
                    category="",
                    name="CpuMask",
                    start=ev.start,
                    pid=0,
                    tid=0,
                    args={
                        "Rate": rate,
                        "Freq": rate * 2_000.0,
                        "OPP": float(idx % 4),
                    },
                )
            )
        processes.append(
            trace_model.Process(
                0, "kernel", [trace_model.Thread(0, "cpu-0", power_events)]
            )
        )
        cpu_mask_model = trace_model.Model(
            processes, base_model.scheduling_records
        )

        processor = cpu.CpuMetricsProcessor()
        _, legacy_breakdown = processor.process_freeform_metrics(base_model)
        _, cpu_mask_breakdown = processor.process_freeform_metrics(
            cpu_mask_model
        )
        self.assertBreakdownAlmostEqual(
            cast(cpu.ThreadBreakdown, cpu_mask_breakdown),
            cast(cpu.ThreadBreakdown, legacy_breakdown),
            places=3,
        )
