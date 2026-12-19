#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Scheduler trace metrics."""

import collections
import dataclasses
import enum
import logging
import typing
from collections.abc import Mapping, MutableSequence, Sequence

from reporting import metrics
from trace_processing import trace_metrics, trace_model, trace_time, trace_utils

_LOGGER: logging.Logger = logging.getLogger("SchedulerMetricsProcessor")

_CPU_MASK_EVENT_NAME = "CpuMask"
_RATE_EVENT_NAME = "Rate"
_DEMAND_CONSTANT_EVENT_NAME = "Demand:Constant"

_PREEMPTED_STATES: frozenset[trace_model.ThreadState] = frozenset(
    {
        trace_model.ThreadState.ZX_THREAD_STATE_NEW,
        trace_model.ThreadState.ZX_THREAD_STATE_RUNNING,
    }
)


class _WaitKind(enum.Enum):
    WAKEUP = 1
    PREEMPTION = 2


@dataclasses.dataclass(frozen=True)
class _PendingWait:
    kind: _WaitKind
    start: trace_time.TimePoint


class _CounterKind(enum.Enum):
    DEMAND = 1
    RATE = 2


@dataclasses.dataclass(frozen=True)
class _CounterChange:
    """A single per-CPU demand or processing-rate counter sample."""

    timestamp_ns: int
    kind: _CounterKind
    value: float


@dataclasses.dataclass
class _CpuFeasibility:
    """Tracks EDF schedule feasibility state and durations for a single CPU."""

    cursor_ns: int
    demand: float
    rate: float
    feasible_ns: int = 0
    total_ns: int = 0

    def advance_to(self, timestamp_ns: int) -> None:
        """Tallies [cursor_ns, timestamp_ns] in the running totals under the
        current demand and rate.

        Timestamps at or before `cursor_ns` (such as a second update at the same
        time) are no-ops here and `demand` or `rate` will be updated in place.
        """
        if timestamp_ns > self.cursor_ns:
            interval_ns = timestamp_ns - self.cursor_ns
            self.total_ns += interval_ns
            if self.demand <= self.rate:
                self.feasible_ns += interval_ns
            self.cursor_ns = timestamp_ns

    @property
    def feasible_percent(self) -> float:
        return (float(self.feasible_ns) / float(self.total_ns)) * 100.0


class SchedulerMetricsProcessor(trace_metrics.MetricsProcessor):
    """Computes kernel scheduler task wait-time and EDF schedule feasibility metrics.

    Calculates system-wide distributions of:
    - SchedWakeupLatency: Time from a thread waking up (`Waking` record) until it is scheduled
      onto a CPU (`ContextSwitch` record).
    - SchedPreemptionDelay: Time a runnable thread that was preempted (`ContextSwitch` with
      `outgoing_state` indicating it remains runnable) waits before being scheduled back onto
      a CPU.
    - SchedTaskWaitTime: Combined distribution of runnable wait times (both wakeup latencies
      and preemption delays).
    - SchedFeasibilityRate[_cpu<N>]: Percentage of time where EDF schedule
      demand (`Demand:Constant`) on a CPU does not exceed its processing supply rate (`Rate`).
      Requires the `kernel:sched-demand-deadline` and `kernel:power` trace categories.
      Each CPU is measured up to the last sample of either `Demand:Constant` or `Rate`,
      but without extrapolating the last sample. A CPU missing either counter, or with a
      zero-length span (e.g., steady values after trace start), is omitted.

    Idle threads and synthetic priority-inheritance self-switches (`incoming_tid == outgoing_tid`)
    are excluded from wait-time calculations.
    """

    def __init__(self, aggregates_only: bool = False) -> None:
        """Constructor.

        Args:
            aggregates_only: When True, generates Min, Max, Average, and P* (percentiles)
                via `standard_metrics_set`. Otherwise generates raw value series for
                SchedWakeupLatency, SchedPreemptionDelay, and SchedTaskWaitTime.
        """
        self._aggregates_only: bool = aggregates_only

    @property
    @typing.override
    def event_patterns(self) -> set[str]:
        """Patterns describing the counter events needed to compute schedule metrics."""
        return {
            f"{_CPU_MASK_EVENT_NAME}(?::.*)?",
            f"{_RATE_EVENT_NAME}.*",
            f"{_DEMAND_CONSTANT_EVENT_NAME}.*",
        }

    @typing.override
    def process_metrics(
        self, model: trace_model.Model
    ) -> MutableSequence[metrics.TestCaseResult]:
        return [
            *self._process_wait_time_metrics(model),
            *self._process_feasibility_metrics(model),
        ]

    def _process_wait_time_metrics(
        self, model: trace_model.Model
    ) -> Sequence[metrics.TestCaseResult]:
        if not model.scheduling_records:
            _LOGGER.warning(
                "No scheduling records are present in the trace model."
            )
            return []

        # Seed with TID 0, which the FXT importer uses for synthetic idle states
        # (including a CPU's initial ContextSwitch where outgoing_prio is None).
        idle_tids: set[int] = {0}
        all_records: list[trace_model.SchedulingRecord] = []
        for records in model.scheduling_records.values():
            for record in records:
                if record.prio == trace_model.INT32_MIN:
                    idle_tids.add(record.tid)
                if (
                    isinstance(record, trace_model.ContextSwitch)
                    and record.outgoing_prio == trace_model.INT32_MIN
                ):
                    idle_tids.add(record.outgoing_tid)
                all_records.append(record)

        # Sort chronologically across all CPUs. For identical timestamps, process Waking
        # records before ContextSwitch records so zero-latency wakeups are captured.
        # Packing `(start_ns << 1) | kind_bit` into a single int lets Timsort merge
        # the pre-sorted per-CPU runs using C integer comparisons.
        all_records.sort(
            key=lambda r: (r.start.to_epoch_nanoseconds() << 1)
            | (0 if isinstance(r, trace_model.Waking) else 1)
        )

        pending_waits: dict[int, _PendingWait] = {}
        wakeup_latencies: list[float] = []
        preemption_delays: list[float] = []
        task_wait_times: list[float] = []

        for record in all_records:
            if isinstance(record, trace_model.Waking):
                if record.tid not in idle_tids:
                    pending_waits[record.tid] = _PendingWait(
                        kind=_WaitKind.WAKEUP, start=record.start
                    )
            elif isinstance(record, trace_model.ContextSwitch):
                # Ignore synthetic self-switches emitted during priority-inheritance updates.
                if record.tid == record.outgoing_tid:
                    continue

                in_tid = record.tid
                pending = pending_waits.pop(in_tid, None)
                if pending is not None:
                    delta_ns = (
                        record.start.to_epoch_nanoseconds()
                        - pending.start.to_epoch_nanoseconds()
                    )
                    if delta_ns >= 0:
                        wait_ms = float(delta_ns) / 1_000_000.0
                        if pending.kind == _WaitKind.WAKEUP:
                            wakeup_latencies.append(wait_ms)
                        else:
                            preemption_delays.append(wait_ms)
                        task_wait_times.append(wait_ms)

                out_tid = record.outgoing_tid
                if out_tid not in idle_tids:
                    if record.outgoing_state in _PREEMPTED_STATES:
                        pending_waits[out_tid] = _PendingWait(
                            kind=_WaitKind.PREEMPTION, start=record.start
                        )
                    else:
                        # The thread blocked or terminated; discard any stale pending wait such as one left
                        # behind when its switch-in record was dropped.
                        pending_waits.pop(out_tid, None)

        metric_series: list[tuple[str, list[float], str]] = [
            (
                "SchedWakeupLatency",
                wakeup_latencies,
                "Time from thread wakeup until scheduled on a CPU",
            ),
            (
                "SchedPreemptionDelay",
                preemption_delays,
                "Time a preempted runnable thread waits until next scheduled on a CPU",
            ),
            (
                "SchedTaskWaitTime",
                task_wait_times,
                "Total runnable wait time (wakeup latency and preemption delay) before being scheduled on a CPU",
            ),
        ]

        results: list[metrics.TestCaseResult] = []
        for label_prefix, values, doc_prefix in metric_series:
            if not values:
                _LOGGER.info(f"No {label_prefix} samples found in trace.")
                continue
            if self._aggregates_only:
                results.extend(
                    trace_utils.standard_metrics_set(
                        values=values,
                        label_prefix=label_prefix,
                        unit=metrics.Unit.milliseconds,
                        doc_prefix=doc_prefix,
                    )
                )
            else:
                results.append(
                    metrics.TestCaseResult(
                        label=label_prefix,
                        unit=metrics.Unit.milliseconds,
                        values=values,
                        doc=doc_prefix,
                    )
                )

        return results

    def _process_feasibility_metrics(
        self, model: trace_model.Model
    ) -> Sequence[metrics.TestCaseResult]:
        """Computes per-CPU and aggregate EDF schedule feasibility rate metrics."""
        changes_by_cpu = self._collect_feasibility_changes(model)
        per_cpu_results: list[metrics.TestCaseResult] = []
        agg_feasible_ns = 0
        agg_total_ns = 0

        for cpu_idx in sorted(changes_by_cpu.keys()):
            cpu_state = self._compute_cpu_feasibility(changes_by_cpu[cpu_idx])
            if cpu_state is None:
                continue

            per_cpu_results.append(
                metrics.TestCaseResult(
                    label=f"SchedFeasibilityRate_cpu{cpu_idx}",
                    unit=metrics.Unit.percent,
                    values=[cpu_state.feasible_percent],
                    doc=f"Percentage of time EDF schedule demand is feasible (Demand:Constant <= Rate) on CPU {cpu_idx}",
                    direction=metrics.Direction.biggerIsBetter,
                )
            )
            agg_feasible_ns += cpu_state.feasible_ns
            agg_total_ns += cpu_state.total_ns

        if agg_total_ns == 0:
            _LOGGER.warning(
                "No CPU has overlapping Demand:Constant and Rate samples; "
                "SchedFeasibilityRate requires the kernel:sched-demand-deadline "
                "and kernel:power trace categories."
            )
            return []

        return [
            metrics.TestCaseResult(
                label="SchedFeasibilityRate",
                unit=metrics.Unit.percent,
                values=[100.0 * agg_feasible_ns / agg_total_ns],
                doc="Aggregate percentage of measured CPU-time where EDF schedule demand is feasible (Demand:Constant <= Rate)",
                direction=metrics.Direction.biggerIsBetter,
            ),
            *per_cpu_results,
        ]

    def _collect_feasibility_changes(
        self, model: trace_model.Model
    ) -> Mapping[int, Sequence[_CounterChange]]:
        """Extracts per-CPU Demand:Constant and processing-rate samples from `model`."""
        changes_by_cpu: collections.defaultdict[
            int, list[_CounterChange]
        ] = collections.defaultdict(list)
        rate_events: list[trace_model.CounterEvent] = []

        for event in model.all_events():
            if not isinstance(event, trace_model.CounterEvent):
                continue
            # Only per-CPU Demand:Constant counter events carry a "CPU" argument;
            # power-domain ("Domain") Demand:Constant events are ignored.
            if "CPU" in event.args and event.name.startswith(
                _DEMAND_CONSTANT_EVENT_NAME
            ):
                changes_by_cpu[trace_utils.cpu_counter_index(event)].append(
                    _CounterChange(
                        timestamp_ns=event.start.to_epoch_nanoseconds(),
                        kind=_CounterKind.DEMAND,
                        value=float(event.args["CPU"]),
                    )
                )
            elif (
                event.name == _CPU_MASK_EVENT_NAME
                or event.name.startswith(f"{_CPU_MASK_EVENT_NAME}:")
                or event.name == _RATE_EVENT_NAME
                or event.name.startswith(f"{_RATE_EVENT_NAME}:")
            ):
                rate_events.append(event)

        for (
            cpu_idx,
            samples,
        ) in trace_utils.extract_cpu_processing_rates_from_events(
            rate_events
        ).items():
            for ts, rate in samples:
                changes_by_cpu[cpu_idx].append(
                    _CounterChange(
                        timestamp_ns=ts.to_epoch_nanoseconds(),
                        kind=_CounterKind.RATE,
                        value=rate,
                    )
                )

        return changes_by_cpu

    def _compute_cpu_feasibility(
        self, changes: Sequence[_CounterChange]
    ) -> _CpuFeasibility | None:
        """Tallies feasible vs. total time for a single CPU while both its demand
        and its rate are known.

        Both `Demand:Constant` and `Rate` are step functions: the kernel emits
        each when it changes, and at trace start. Tallying starts at the later
        of the first `Demand:Constant` and `Rate`. It ends at the CPU's last
        sample of either kind, without extrapolating past it, since trace data
        may have been dropped or be absent at the end of the trace.

        Returns None if the CPU has no samples of either counter, or if the span
        where both are known covers no time.
        """
        state: _CpuFeasibility | None = None
        demand: float | None = None
        rate: float | None = None
        for change in sorted(changes, key=lambda c: c.timestamp_ns):
            if state is not None:
                state.advance_to(change.timestamp_ns)
            if change.kind == _CounterKind.DEMAND:
                demand = change.value
            else:
                rate = change.value
            if demand is None or rate is None:
                continue
            if state is None:
                # Both values are known from here on, so start tallying.
                state = _CpuFeasibility(
                    cursor_ns=change.timestamp_ns, demand=demand, rate=rate
                )
            else:
                state.demand = demand
                state.rate = rate

        return state if state is not None and state.total_ns > 0 else None
