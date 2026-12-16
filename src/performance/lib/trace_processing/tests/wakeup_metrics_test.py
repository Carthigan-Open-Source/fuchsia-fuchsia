#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for ../metrics/wakeup.py."""

import unittest
from collections.abc import Mapping

from reporting import metrics
from trace_processing import trace_model, trace_time
from trace_processing.metrics import wakeup

_LABEL = "WakeupTime"
_EVENTS = ["WakeupEvent1", "WakeupEvent2", "WakeupEvent3"]

# Boilerplate-busting constants:
U = metrics.Unit
TCR = metrics.TestCaseResult

_PID = 53280
_TID_MAIN = 49152
_TID_OTHER = 32768


def _duration(
    category: str,
    name: str,
    start_us: int,
    dur_us: int,
    *,
    pid: int = _PID,
    tid: int = _TID_MAIN,
    args: Mapping[str, object] | None = None,
) -> trace_model.DurationEvent:
    return trace_model.DurationEvent(
        duration=trace_time.TimeDelta.from_microseconds(dur_us),
        category=category,
        name=name,
        start=trace_time.TimePoint.from_microseconds(start_us),
        pid=pid,
        tid=tid,
        args=args,
    )


def _flow(
    flow_id: str,
    phase: trace_model.FlowEventPhase,
    category: str,
    name: str,
    start_us: int,
) -> trace_model.FlowEvent:
    return trace_model.FlowEvent(
        id=flow_id,
        phase=phase,
        category=category,
        name=name,
        start=trace_time.TimePoint.from_microseconds(start_us),
        pid=_PID,
        tid=_TID_MAIN,
    )


def _zero_wakeups_model() -> trace_model.Model:
    return trace_model.Model.from_events(
        (
            _duration("random", "non wakeup", 697503138, 1, pid=7009, tid=7022),
            _duration(
                "out-of-order", "WakeupEvent3", 697503139, 1, pid=7009, tid=7021
            ),
            _duration(
                "log",
                "log",
                698607465,
                1,
                pid=7009,
                tid=7021,
                args={"message": "Stopping trace"},
            ),
        )
    )


def _two_wakeup_attempts_model(
    *, complete_first_wakeup: bool
) -> trace_model.Model:
    events: list[trace_model.Event] = [
        _duration("random", "kick things off with a random event", 10000, 1),
        _duration("power", "WakeupEvent1", 20000, 1000),
        _duration("random", "another random event", 30000, 1),
        _duration("power", "WakeupEvent2", 40000, 1),
    ]
    if complete_first_wakeup:
        events.append(
            _duration("power", "WakeupEvent3", 50000, 2000, tid=_TID_OTHER)
        )
    events.extend(
        (
            _duration("random", "palette cleansing event", 70000, 1),
            _duration("power", "WakeupEvent1", 80000, 1000),
            _duration("random", "another random event", 85000, 1),
            _duration("power", "WakeupEvent2", 90000, 1),
            _duration("power", "WakeupEvent3", 100000, 3000, tid=_TID_OTHER),
        )
    )
    return trace_model.Model.from_events(events)


class WakeupMetricsTest(unittest.TestCase):
    """Wakeup Metrics tests."""

    def test_process_metrics_handles_zero_wakeups(self) -> None:
        model = _zero_wakeups_model()
        result = wakeup.WakeupMetricsProcessor(_LABEL, _EVENTS).process_metrics(
            model
        )
        self.assertEqual(result, [])

    def test_process_metrics_raises_on_zero_wakeups(self) -> None:
        model = _zero_wakeups_model()
        with self.assertRaises(RuntimeError) as context:
            wakeup.WakeupMetricsProcessor(
                _LABEL, _EVENTS, require_wakeup=True
            ).process_metrics(model)
        self.assertEqual(
            str(context.exception),
            "Required wakeup not present in trace, observed events: '', missing event: 'WakeupEvent1'",
        )

    def test_process_metrics_raises_on_incomplete_wakeup(self) -> None:
        model = trace_model.Model.from_events(
            (
                _duration(
                    "random", "kick things off with a random event", 10000, 1
                ),
                _duration("power", "WakeupEvent1", 20000, 1),
                _duration("random", "somethingelse", 30000, 1),
                _duration("power", "WakeupEvent2", 40000, 1),
            )
        )
        with self.assertRaises(RuntimeError) as context:
            wakeup.WakeupMetricsProcessor(
                _LABEL, _EVENTS, require_wakeup=True
            ).process_metrics(model)
        self.assertEqual(
            str(context.exception),
            "Required wakeup not present in trace, observed events: 'WakeupEvent1,WakeupEvent2', missing event: 'WakeupEvent3'",
        )

    def test_process_metrics_handles_one_wakeup(self) -> None:
        model = trace_model.Model.from_events(
            (
                _duration(
                    "random", "kick things off with a random event", 10000, 1
                ),
                # Flow events with matching wakeup names must be skipped gracefully.
                _flow(
                    "1234",
                    trace_model.FlowEventPhase.START,
                    "power",
                    "WakeupEvent1",
                    30001,
                ),
                _duration("power", "WakeupEvent1", 20000, 1000),
                _flow(
                    "1234",
                    trace_model.FlowEventPhase.END,
                    "power",
                    "WakeupEvent1",
                    30001,
                ),
                _duration("random", "somethingelse", 30000, 100),
                _flow(
                    "1235",
                    trace_model.FlowEventPhase.START,
                    "power",
                    "WakeupEvent2",
                    30001,
                ),
                _flow(
                    "1235",
                    trace_model.FlowEventPhase.END,
                    "power",
                    "WakeupEvent2",
                    40001,
                ),
                _duration("power", "WakeupEvent2", 40000, 100),
                _duration("power", "WakeupEvent3", 50000, 2000, tid=_TID_OTHER),
            )
        )
        result = wakeup.WakeupMetricsProcessor(_LABEL, _EVENTS).process_metrics(
            model
        )
        self.assertEqual(
            result,
            [
                TCR(
                    label=_LABEL,
                    unit=U.nanoseconds,
                    # Measured from end of WakeupEvent1 to end of WakeupEvent3.
                    values=[31000000],
                )
            ],
        )

    def test_process_metrics_handles_many_wakeup(self) -> None:
        model = _two_wakeup_attempts_model(complete_first_wakeup=True)
        result = wakeup.WakeupMetricsProcessor(_LABEL, _EVENTS).process_metrics(
            model
        )
        self.assertEqual(
            result,
            [
                TCR(
                    label=_LABEL,
                    unit=U.nanoseconds,
                    # Measured from end of WakeupEvent1 to end of WakeupEvent3.
                    values=[31000000, 22000000],
                )
            ],
        )

    def test_event_0_restarts_sequence(self) -> None:
        model = _two_wakeup_attempts_model(complete_first_wakeup=False)
        result = wakeup.WakeupMetricsProcessor(_LABEL, _EVENTS).process_metrics(
            model
        )
        self.assertEqual(
            result,
            [
                TCR(
                    label=_LABEL,
                    unit=U.nanoseconds,
                    # Measured from end of the second instance WakeupEvent1 to end of WakeupEvent3.
                    values=[22000000],
                )
            ],
        )
