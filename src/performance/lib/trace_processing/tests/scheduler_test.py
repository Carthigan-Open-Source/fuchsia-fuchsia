#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for scheduler.py."""

import unittest
from collections.abc import Mapping, Sequence

from reporting import metrics
from trace_processing import trace_model, trace_time, trace_utils
from trace_processing.metrics import scheduler


def _tp_ms(ms: float) -> trace_time.TimePoint:
    return trace_time.TimePoint.from_epoch_delta(
        trace_time.TimeDelta.from_milliseconds(ms)
    )


def _counter(
    name: str,
    ms: float,
    id: int | None,
    args: Mapping[str, float],
) -> trace_model.CounterEvent:
    return trace_model.CounterEvent(
        id,
        category="kernel",
        name=name,
        start=_tp_ms(ms),
        pid=0,
        tid=0,
        args=args,
    )


def _cpu_counter(
    name: str, ms: float, cpu: int | None, val: float
) -> trace_model.CounterEvent:
    return _counter(name, ms, cpu, {"CPU": val})


def _process_counters(
    events: Sequence[trace_model.Event],
) -> Sequence[metrics.TestCaseResult]:
    """Runs SchedulerMetricsProcessor on a model containing only `events`."""
    model = trace_model.Model.from_events(events)
    return scheduler.SchedulerMetricsProcessor().process_metrics(model)


def _feasibility_results(
    aggregate: float, per_cpu: Mapping[int, float]
) -> list[metrics.TestCaseResult]:
    """Returns the expected aggregate result followed by one result per CPU."""
    return [
        metrics.TestCaseResult(
            label="SchedFeasibilityRate",
            unit=metrics.Unit.percent,
            values=[aggregate],
            doc="Aggregate percentage of measured CPU-time where EDF schedule demand is feasible (Demand:Constant <= Rate)",
            direction=metrics.Direction.biggerIsBetter,
        ),
        *(
            metrics.TestCaseResult(
                label=f"SchedFeasibilityRate_cpu{cpu}",
                unit=metrics.Unit.percent,
                values=[percent],
                doc=f"Percentage of time EDF schedule demand is feasible (Demand:Constant <= Rate) on CPU {cpu}",
                direction=metrics.Direction.biggerIsBetter,
            )
            for cpu, percent in per_cpu.items()
        ),
    ]


class SchedulerMetricsTest(unittest.TestCase):
    """Scheduler metrics tests."""

    def test_empty_model(self) -> None:
        model = trace_model.Model(
            processes=[],
            scheduling_records={},
        )
        processor = scheduler.SchedulerMetricsProcessor()
        self.assertEqual(processor.process_metrics(model), [])

    def test_wakeup_and_preemption_raw_and_aggregates(self) -> None:
        records_cpu0: list[trace_model.SchedulingRecord] = [
            # Thread 10 wakes at 10ms on CPU 0, switches in at 12ms on CPU 0.
            trace_model.Waking(_tp_ms(10.0), tid=10, prio=20, args={}),
            trace_model.ContextSwitch(
                start=_tp_ms(12.0),
                incoming_tid=10,
                outgoing_tid=1000,
                incoming_prio=20,
                outgoing_prio=trace_model.INT32_MIN,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_NEW,
                args={},
            ),
            # Priority-inheritance self-switch (should be ignored).
            trace_model.ContextSwitch(
                start=_tp_ms(15.0),
                incoming_tid=10,
                outgoing_tid=10,
                incoming_prio=25,
                outgoing_prio=20,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_RUNNING,
                args={},
            ),
            trace_model.Waking(_tp_ms(19.0), tid=20, prio=30, args={}),
            # Thread 10 preempted by Thread 20 at 20ms.
            trace_model.ContextSwitch(
                start=_tp_ms(20.0),
                incoming_tid=20,
                outgoing_tid=10,
                incoming_prio=30,
                outgoing_prio=25,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_NEW,
                args={},
            ),
            # Thread 20 preempted at 22ms (with ZX_THREAD_STATE_RUNNING, as emitted by FXT importer).
            trace_model.ContextSwitch(
                start=_tp_ms(22.0),
                incoming_tid=30,
                outgoing_tid=20,
                incoming_prio=31,
                outgoing_prio=30,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_RUNNING,
                args={},
            ),
            # Thread 20 switches back in at 24ms (preemption delay = 2ms).
            trace_model.ContextSwitch(
                start=_tp_ms(24.0),
                incoming_tid=20,
                outgoing_tid=30,
                incoming_prio=30,
                outgoing_prio=31,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                args={},
            ),
        ]

        records_cpu1: list[trace_model.SchedulingRecord] = [
            # Thread 10 (preempted at 20ms on CPU 0) switches in at 25ms on CPU 1 (preemption delay = 5ms).
            trace_model.ContextSwitch(
                start=_tp_ms(25.0),
                incoming_tid=10,
                outgoing_tid=1001,
                incoming_prio=25,
                outgoing_prio=trace_model.INT32_MIN,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_NEW,
                args={},
            ),
            # Thread 10 blocks at 30ms; idle thread 1001 switches in (idle thread should not be tracked).
            trace_model.ContextSwitch(
                start=_tp_ms(30.0),
                incoming_tid=1001,
                outgoing_tid=10,
                incoming_prio=trace_model.INT32_MIN,
                outgoing_prio=25,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                args={},
            ),
            # Thread 10 switches in later at 40ms without a Waking record (e.g. dropped wakeup);
            # should not use stale preemption state since it blocked at 30ms.
            trace_model.ContextSwitch(
                start=_tp_ms(40.0),
                incoming_tid=10,
                outgoing_tid=1001,
                incoming_prio=25,
                outgoing_prio=trace_model.INT32_MIN,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_NEW,
                args={},
            ),
        ]

        model = trace_model.Model(
            processes=[],
            scheduling_records={0: records_cpu0, 1: records_cpu1},
        )

        raw_processor = scheduler.SchedulerMetricsProcessor()
        raw_results = list(raw_processor.process_metrics(model))
        self.assertEqual(
            raw_results,
            [
                metrics.TestCaseResult(
                    label="SchedWakeupLatency",
                    unit=metrics.Unit.milliseconds,
                    values=[2.0, 1.0],
                    doc="Time from thread wakeup until scheduled on a CPU",
                ),
                metrics.TestCaseResult(
                    label="SchedPreemptionDelay",
                    unit=metrics.Unit.milliseconds,
                    values=[2.0, 5.0],
                    doc="Time a preempted runnable thread waits until next scheduled on a CPU",
                ),
                metrics.TestCaseResult(
                    label="SchedTaskWaitTime",
                    unit=metrics.Unit.milliseconds,
                    values=[2.0, 1.0, 2.0, 5.0],
                    doc="Total runnable wait time (wakeup latency and preemption delay) before being scheduled on a CPU",
                ),
            ],
        )

        agg_processor = scheduler.SchedulerMetricsProcessor(
            aggregates_only=True
        )
        agg_results = list(agg_processor.process_metrics(model))
        expected_agg = (
            trace_utils.standard_metrics_set(
                values=[2.0, 1.0],
                label_prefix="SchedWakeupLatency",
                unit=metrics.Unit.milliseconds,
                doc_prefix="Time from thread wakeup until scheduled on a CPU",
            )
            + trace_utils.standard_metrics_set(
                values=[2.0, 5.0],
                label_prefix="SchedPreemptionDelay",
                unit=metrics.Unit.milliseconds,
                doc_prefix="Time a preempted runnable thread waits until next scheduled on a CPU",
            )
            + trace_utils.standard_metrics_set(
                values=[2.0, 1.0, 2.0, 5.0],
                label_prefix="SchedTaskWaitTime",
                unit=metrics.Unit.milliseconds,
                doc_prefix="Total runnable wait time (wakeup latency and preemption delay) before being scheduled on a CPU",
            )
        )
        self.assertEqual(agg_results, expected_agg)

    def test_same_timestamp_wakeup_and_switch(self) -> None:
        # Even if ContextSwitch appears before Waking in the input list at the same timestamp,
        # Waking is ordered first so a 0.0ms wakeup latency is recorded.
        records: list[trace_model.SchedulingRecord] = [
            trace_model.ContextSwitch(
                start=_tp_ms(5.0),
                incoming_tid=10,
                outgoing_tid=0,
                incoming_prio=20,
                outgoing_prio=trace_model.INT32_MIN,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_NEW,
                args={},
            ),
            trace_model.Waking(_tp_ms(5.0), tid=10, prio=20, args={}),
        ]
        model = trace_model.Model(processes=[], scheduling_records={0: records})
        processor = scheduler.SchedulerMetricsProcessor(aggregates_only=False)
        results = list(processor.process_metrics(model))
        self.assertEqual(
            results,
            [
                metrics.TestCaseResult(
                    label="SchedWakeupLatency",
                    unit=metrics.Unit.milliseconds,
                    values=[0.0],
                    doc="Time from thread wakeup until scheduled on a CPU",
                ),
                metrics.TestCaseResult(
                    label="SchedTaskWaitTime",
                    unit=metrics.Unit.milliseconds,
                    values=[0.0],
                    doc="Total runnable wait time (wakeup latency and preemption delay) before being scheduled on a CPU",
                ),
            ],
        )

    def test_dropped_switch_in_clears_stale_pending_wait(self) -> None:
        # Thread 10 wakes at 10ms, its switch-in record is dropped, and it blocks at 20ms.
        # Blocking at 20ms must clear the stale 10ms pending wait so a subsequent switch-in
        # at 30ms (with a dropped Waking record) does not emit a bogus 20ms wakeup latency.
        records: list[trace_model.SchedulingRecord] = [
            trace_model.Waking(_tp_ms(10.0), tid=10, prio=20, args={}),
            trace_model.ContextSwitch(
                start=_tp_ms(20.0),
                incoming_tid=0,
                outgoing_tid=10,
                incoming_prio=trace_model.INT32_MIN,
                outgoing_prio=20,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                args={},
            ),
            trace_model.ContextSwitch(
                start=_tp_ms(30.0),
                incoming_tid=10,
                outgoing_tid=0,
                incoming_prio=20,
                outgoing_prio=trace_model.INT32_MIN,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_NEW,
                args={},
            ),
        ]
        model = trace_model.Model(processes=[], scheduling_records={0: records})
        processor = scheduler.SchedulerMetricsProcessor(aggregates_only=False)
        self.assertEqual(processor.process_metrics(model), [])

    def test_non_runnable_outgoing_states_not_preempted(self) -> None:
        # Outgoing threads in SUSPENDED, DYING, or DEAD states are not runnable and
        # must not be recorded as preempted.
        records: list[trace_model.SchedulingRecord] = [
            trace_model.ContextSwitch(
                start=_tp_ms(10.0),
                incoming_tid=20,
                outgoing_tid=10,
                incoming_prio=20,
                outgoing_prio=20,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_SUSPENDED,
                args={},
            ),
            trace_model.ContextSwitch(
                start=_tp_ms(20.0),
                incoming_tid=30,
                outgoing_tid=20,
                incoming_prio=20,
                outgoing_prio=20,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_DYING,
                args={},
            ),
            trace_model.ContextSwitch(
                start=_tp_ms(30.0),
                incoming_tid=10,
                outgoing_tid=30,
                incoming_prio=20,
                outgoing_prio=20,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_DEAD,
                args={},
            ),
        ]
        model = trace_model.Model(processes=[], scheduling_records={0: records})
        processor = scheduler.SchedulerMetricsProcessor(aggregates_only=False)
        self.assertEqual(processor.process_metrics(model), [])

    def test_idle_thread_waking_ignored(self) -> None:
        # Waking and preemption records for idle threads (synthetic tid 0 with prio=None,
        # or a CPU idle thread with INT32_MIN priority) must not be added to pending_waits.
        records: list[trace_model.SchedulingRecord] = [
            trace_model.Waking(_tp_ms(5.0), tid=0, prio=None, args={}),
            trace_model.Waking(
                _tp_ms(6.0), tid=1000, prio=trace_model.INT32_MIN, args={}
            ),
            trace_model.ContextSwitch(
                start=_tp_ms(10.0),
                incoming_tid=1000,
                outgoing_tid=0,
                incoming_prio=trace_model.INT32_MIN,
                outgoing_prio=None,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_RUNNING,
                args={},
            ),
            trace_model.ContextSwitch(
                start=_tp_ms(15.0),
                incoming_tid=0,
                outgoing_tid=1000,
                incoming_prio=None,
                outgoing_prio=trace_model.INT32_MIN,
                outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_RUNNING,
                args={},
            ),
        ]
        model = trace_model.Model(processes=[], scheduling_records={0: records})
        processor = scheduler.SchedulerMetricsProcessor(aggregates_only=False)
        self.assertEqual(processor.process_metrics(model), [])

    def test_schedule_feasibility_rate(self) -> None:
        # Each CPU is measured from the point where both its demand and its rate are known
        # (the later of its first Demand:Constant and first Rate samples) to its last sample
        # of either kind. Nothing is assumed before or extrapolated after that span.
        # CPU 0 (using id=None as produced by JSON trace importer for CPU 0):
        #   [10ms, 20ms]: Demand:Constant=400, Rate unknown        -> not counted
        #   [20ms, 30ms]: Demand:Constant=400, Rate=300            -> oversubscribed (10ms)
        #   [30ms, 50ms]: Demand:Constant=300, Rate=300            -> feasible (20ms)
        #   CPU 0 feasibility = 20ms / 30ms = 66.67%
        # CPU 1:
        #   [5ms, 30ms]:  Rate=500, Demand:Constant unknown        -> not counted
        #   [30ms, 50ms]: Demand:Constant=200, Rate=500            -> feasible (20ms)
        #   CPU 1 feasibility = 20ms / 20ms = 100.0%
        # CPU 2: only a Demand:Constant sample (no Rate), so it reports no metric.
        # CPU 3: only a Rate sample (no Demand:Constant), so it reports no metric.
        # CPU 4: both counters, but only at its last sample, so the span where both are
        #   known covers no time and it reports no metric.
        # Aggregate across CPUs = (20ms + 20ms) / (30ms + 20ms) = 80.0%
        results = _process_counters(
            [
                _cpu_counter("Rate", 5.0, 1, 500.0),
                _cpu_counter("Demand:Constant", 10.0, None, 400.0),
                _cpu_counter("Rate", 15.0, 3, 800.0),
                # Demand:Total and power-domain Demand:Constant should be ignored.
                _cpu_counter("Demand:Total", 10.0, None, 2000.0),
                _counter("Demand:Constant", 10.0, 0, {"Domain": 2000.0}),
                _cpu_counter("Rate", 20.0, 0, 300.0),
                _cpu_counter("Demand:Constant", 30.0, 0, 300.0),
                _cpu_counter("Demand:Constant", 30.0, 1, 200.0),
                _cpu_counter("Demand:Constant", 40.0, 2, 900.0),
                _cpu_counter("Rate", 50.0, 0, 300.0),
                _cpu_counter("Rate", 50.0, 1, 500.0),
                _cpu_counter("Rate", 50.0, 4, 500.0),
                _cpu_counter("Demand:Constant", 50.0, 4, 100.0),
            ]
        )
        self.assertEqual(
            results,
            _feasibility_results(80.0, {0: (20.0 / 30.0) * 100.0, 1: 100.0}),
        )
        for result in results:
            self.assertEqual(
                result.to_json("suite")["unit"], "percent_biggerIsBetter"
            )

    def test_schedule_feasibility_rate_changes(self) -> None:
        # Demand:Constant stays at 400 while the rate changes, so the CPU flips between
        # feasible and infeasible because of the rate alone.
        #   [0ms, 10ms]:  Rate=500 -> feasible (10ms)
        #   [10ms, 30ms]: Rate=300 -> oversubscribed (20ms)
        #   [30ms, 40ms]: Rate=800 -> feasible (10ms)
        #   CPU 0 feasibility = 20ms / 40ms = 50.0%
        results = _process_counters(
            [
                _cpu_counter("Demand:Constant", 0.0, 0, 400.0),
                _cpu_counter("Rate", 0.0, 0, 500.0),
                _cpu_counter("Rate", 10.0, 0, 300.0),
                _cpu_counter("Rate", 30.0, 0, 800.0),
                _cpu_counter("Demand:Constant", 40.0, 0, 400.0),
            ]
        )
        self.assertEqual(results, _feasibility_results(50.0, {0: 50.0}))

    def test_schedule_feasibility_simultaneous_updates(self) -> None:
        # Multiple updates at the same timestamp (10ms) should apply the latest sample at 10ms
        # for the [10ms, 20ms] interval.
        results = _process_counters(
            [
                _cpu_counter("Rate", 10.0, 0, 500.0),
                _cpu_counter("Demand:Constant", 10.0, 0, 800.0),
                _cpu_counter("Demand:Constant", 10.0, 0, 200.0),
                _cpu_counter("Demand:Constant", 20.0, 0, 200.0),
            ]
        )
        self.assertEqual(results, _feasibility_results(100.0, {0: 100.0}))

    def test_schedule_feasibility_cpu_mask_rates_and_fallback(self) -> None:
        # CpuMask 0b11 covers CPUs 0 and 1 via CpuMask(Rate, Freq, OPP).
        # CPU 0 also has a conflicting legacy Rate=1000 that must be ignored in
        # favor of CpuMask's Rate. CPU 2 is not in any mask and falls back to
        # its legacy Rate counter.
        #   CPU 0: [0, 10] Demand=400 <= CpuMask Rate=500 -> feasible (10ms)
        #          [10, 30] Demand=400 > CpuMask Rate=300 -> oversubscribed (20ms)
        #          -> 33.333...%
        #   CPU 1: [0, 10] Demand=600 > CpuMask Rate=500 -> oversubscribed (10ms)
        #          [10, 30] Demand=200 <= CpuMask Rate=300 -> feasible (20ms)
        #          -> 66.666...%
        #   CPU 2: [0, 20] Demand=500 <= Legacy Rate=800 -> feasible (20ms)
        #          -> 100.0%
        # Aggregate: (10 + 20 + 20) / (30 + 30 + 20) = 50 / 80 = 62.5%
        results = _process_counters(
            [
                _counter(
                    "CpuMask",
                    0.0,
                    0b11,
                    {"Rate": 500.0, "Freq": 1_000_000.0, "OPP": 1.0},
                ),
                _counter(
                    "CpuMask",
                    10.0,
                    0b11,
                    {"Rate": 300.0, "Freq": 600_000.0, "OPP": 0.0},
                ),
                # Conflicting legacy Rate on CPU 0 must be ignored.
                _cpu_counter("Rate", 0.0, 0, 1000.0),
                _cpu_counter("Demand:Constant", 0.0, 0, 400.0),
                _cpu_counter("Demand:Constant", 30.0, 0, 400.0),
                _cpu_counter("Demand:Constant", 0.0, 1, 600.0),
                _cpu_counter("Demand:Constant", 10.0, 1, 200.0),
                _cpu_counter("Demand:Constant", 30.0, 1, 200.0),
                # Uncovered CPU 2 falls back to legacy Rate.
                _cpu_counter("Rate", 0.0, 2, 800.0),
                _cpu_counter("Demand:Constant", 0.0, 2, 500.0),
                _cpu_counter("Demand:Constant", 20.0, 2, 500.0),
            ]
        )
        self.assertEqual(
            results,
            _feasibility_results(
                62.5,
                {
                    0: (10.0 / 30.0) * 100.0,
                    1: (20.0 / 30.0) * 100.0,
                    2: 100.0,
                },
            ),
        )


if __name__ == "__main__":
    unittest.main()
