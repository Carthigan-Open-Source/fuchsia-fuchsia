# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for trace_importing_fxt.py."""

import contextlib
import json
import pathlib
import tempfile
import unittest
from collections.abc import Sequence
from typing import Any
from unittest import mock

import test_utils
from tp_shell import PerfettoTraceProcessor
from trace_processing import (
    trace_importing_fxt,
    trace_model,
    trace_time,
)


class QueriesTest(unittest.TestCase):
    """Dedicated unit test suite validating trace query helper methods on _FxtImporter."""

    _exit_stack: contextlib.ExitStack
    session: PerfettoTraceProcessor
    importer: trace_importing_fxt._FxtImporter

    @classmethod
    def setUpClass(cls) -> None:
        cls._exit_stack = contextlib.ExitStack()
        fxt_path = (
            pathlib.Path(__file__).resolve().parent.parent.parent
            / "runtime_deps"
            / "model.fxt"
        )
        cls.session = cls._exit_stack.enter_context(
            PerfettoTraceProcessor(trace_path=str(fxt_path))
        )
        cls.importer = trace_importing_fxt._FxtImporter(cls.session)

    @classmethod
    def tearDownClass(cls) -> None:
        cls._exit_stack.close()

    def test_query_as(self) -> None:
        from typing import NamedTuple

        class TestRow(NamedTuple):
            val: int
            label: str

        rows = list(
            self.importer._query_as(
                TestRow, "SELECT 123 AS val, 'sample' AS label"
            )
        )
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0].val, 123)
        self.assertEqual(rows[0].label, "sample")
        self.assertIsInstance(rows[0], TestRow)

        # Mismatched columns must raise ValueError
        with self.assertRaises(ValueError):
            list(
                self.importer._query_as(
                    TestRow, "SELECT 123 AS wrong_col, 'sample' AS label"
                )
            )

    def test_legacy_query_method_removed(self) -> None:
        self.assertFalse(
            hasattr(trace_importing_fxt._FxtImporter, "_query"),
            "_query must be deleted in favor of typed _query_as",
        )

    def test_get_slices_with_filtering(self) -> None:
        # 1. Filter by pattern
        importer_filtered = trace_importing_fxt._FxtImporter(
            self.session, patterns={"Read"}
        )
        events, _, _ = importer_filtered.get_slices()
        self.assertGreater(len(events), 0)
        for event in events:
            self.assertIn("Read", event.name)

        # 2. Filter by category
        all_events, _, _ = self.importer.get_slices()
        target_cat = all_events[0].category
        importer_cat = trace_importing_fxt._FxtImporter(
            self.session, categories={target_cat}
        )
        cat_events, _, _ = importer_cat.get_slices()
        self.assertGreater(len(cat_events), 0)
        for event in cat_events:
            self.assertEqual(event.category, target_cat)

        # 3. Empty pattern set (discards all events)
        importer_empty = trace_importing_fxt._FxtImporter(
            self.session, patterns=set()
        )
        empty_events, _, _ = importer_empty.get_slices()
        self.assertEqual(len(empty_events), 0)

    def test_get_pid_to_name(self) -> None:
        processes = self.importer.get_pid_to_name()
        # Verify process mapping resolved actual Fuchsia processes from trace
        self.assertGreater(len(processes.pid_to_name), 0)
        self.assertIn("process_foo", processes.pid_to_name.values())

    def test_get_threads(self) -> None:
        tid_to_name, tid_to_pid = self.importer.get_threads()
        # Verify thread names mapped correctly
        self.assertGreater(len(tid_to_name), 0)
        self.assertIn("initial-thread", tid_to_name.values())

    def test_get_args_map(self) -> None:
        arg_set_id_to_args = self.importer._get_args_map()
        self.assertGreater(len(arg_set_id_to_args), 0)
        found_bool = False
        for args in arg_set_id_to_args.values():
            if "trace_id_is_process_scoped" in args:
                val = args["trace_id_is_process_scoped"]
                self.assertEqual(val, 0)
                found_bool = True
        self.assertTrue(found_bool)

    def test_get_args_map_excludes_chromium_binary_data(self) -> None:
        fresh_importer = trace_importing_fxt._FxtImporter(self.session)
        with mock.patch.object(
            fresh_importer, "_query_as", wraps=fresh_importer._query_as
        ) as mock_query_as:
            args_map = fresh_importer._get_args_map()

        mock_query_as.assert_called_once()
        row_type, executed_sql = mock_query_as.call_args[0]
        self.assertIs(row_type, trace_importing_fxt._ArgRow)
        self.assertIn("WHERE key NOT LIKE 'debug.params.%.data'", executed_sql)
        self.assertGreater(len(args_map), 0)

        # Verify SQLite filter semantics on Perfetto engine
        filtered = self.session.run_query(
            "SELECT 'debug.params.page_state.data' AS key "
            "WHERE 'debug.params.page_state.data' NOT LIKE 'debug.params.%.data'"
        )
        self.assertEqual(len(filtered), 0)

        unfiltered = self.session.run_query(
            "SELECT 'trace_id_is_process_scoped' AS key "
            "WHERE 'trace_id_is_process_scoped' NOT LIKE 'debug.params.%.data'"
        )
        self.assertEqual(len(unfiltered), 1)

    def test_get_slices(self) -> None:
        fresh_importer = trace_importing_fxt._FxtImporter(self.session)
        with mock.patch.object(
            fresh_importer, "_query_as", wraps=fresh_importer._query_as
        ) as mock_query_as:
            (
                result_events,
                slice_id_to_event,
                slice_parent_map,
            ) = fresh_importer.get_slices()

        mock_query_as.assert_called()
        slice_calls = [
            c
            for c in mock_query_as.call_args_list
            if c[0][0] is trace_importing_fxt._SliceRow
        ]
        self.assertEqual(len(slice_calls), 1)

        fresh_importer._restore_slice_hierarchy(
            slice_parent_map, slice_id_to_event
        )
        self.assertGreater(len(result_events), 0)
        slice_names = [e.name for e in result_events]
        self.assertIn("Read", slice_names)

        async_events = [
            e for e in result_events if isinstance(e, trace_model.AsyncEvent)
        ]
        self.assertGreater(len(async_events), 0)
        self.assertIsInstance(async_events[0], trace_model.AsyncEvent)

    def test_get_counter_events(self) -> None:
        fresh_importer = trace_importing_fxt._FxtImporter(self.session)
        with mock.patch.object(
            fresh_importer, "_query_as", wraps=fresh_importer._query_as
        ) as mock_query_as:
            counters = fresh_importer.get_counter_events()

        counter_calls = [
            c
            for c in mock_query_as.call_args_list
            if c[0][0] is trace_importing_fxt._CounterRow
        ]
        self.assertEqual(len(counter_calls), 1)

        self.assertGreater(len(counters.events), 0)
        self.assertIsInstance(counters.events[0], trace_model.CounterEvent)
        self.assertEqual(counters.events[0].name, "cpu_usage")

    def test_get_scheduling_records(self) -> None:
        scheduling = self.importer.get_scheduling_records()
        # Verify context switches scheduling tracks populated with actual trace records
        self.assertIn(0, scheduling.records)
        self.assertGreater(len(scheduling.records[0]), 0)
        first_switch = scheduling.records[0][0]
        self.assertIsInstance(first_switch, trace_model.ContextSwitch)

    def test_get_scheduling_records_queries_per_cpu(self) -> None:
        fresh_importer = trace_importing_fxt._FxtImporter(self.session)
        with mock.patch.object(
            fresh_importer, "_query_as", wraps=fresh_importer._query_as
        ) as mock_query_as:
            scheduling = fresh_importer.get_scheduling_records()

        first_call = mock_query_as.call_args_list[0]
        self.assertIs(first_call[0][0], trace_importing_fxt._CpuRow)

        cpus = list(scheduling.records.keys())
        sched_calls = [
            c
            for c in mock_query_as.call_args_list[1:]
            if c[0][0] is trace_importing_fxt._CpuSchedRow
        ]
        self.assertEqual(len(sched_calls), len(cpus))

    def test_get_scheduling_records_end_states(self) -> None:
        mock_rows = [
            trace_importing_fxt._CpuSchedRow(
                1000, 100, "R", 3122, 101, "Running"
            ),
            trace_importing_fxt._CpuSchedRow(
                1100, 100, "S", 3122, 102, "Running"
            ),
            trace_importing_fxt._CpuSchedRow(
                1200, 100, "D", 3122, 103, "Running"
            ),
            trace_importing_fxt._CpuSchedRow(
                1300, 100, "T", 3122, 104, "Running"
            ),
            trace_importing_fxt._CpuSchedRow(
                1400, 100, "Z", 3122, 105, "Running"
            ),
            # Gap from 1500 to 1600 exercises outgoing_state across an idle gap.
            trace_importing_fxt._CpuSchedRow(
                1600, 100, "X", 3122, 106, "Running"
            ),
            trace_importing_fxt._CpuSchedRow(
                1700, 100, "R", 3122, 107, "Running"
            ),
        ]

        def fake_query_as(row_type: Any, sql: str) -> Any:
            if row_type is trace_importing_fxt._CpuRow:
                return iter([trace_importing_fxt._CpuRow(0)])
            return iter(mock_rows)

        with mock.patch.object(
            self.importer, "_query_as", side_effect=fake_query_as
        ):
            scheduling = self.importer.get_scheduling_records()

        switches = [
            r
            for r in scheduling.records[0]
            if isinstance(r, trace_model.ContextSwitch)
        ]
        outgoing = [(r.outgoing_tid, r.outgoing_state) for r in switches]
        self.assertEqual(
            outgoing,
            [
                (0, trace_model.ThreadState.ZX_THREAD_STATE_RUNNING),
                (101, trace_model.ThreadState.ZX_THREAD_STATE_RUNNING),
                (102, trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED),
                (103, trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED),
                (104, trace_model.ThreadState.ZX_THREAD_STATE_SUSPENDED),
                (105, trace_model.ThreadState.ZX_THREAD_STATE_DYING),
                (0, trace_model.ThreadState.ZX_THREAD_STATE_RUNNING),
                (106, trace_model.ThreadState.ZX_THREAD_STATE_DEAD),
                (107, trace_model.ThreadState.ZX_THREAD_STATE_RUNNING),
            ],
        )

    def test_get_scheduling_records_waking_during_idle_gap(self) -> None:
        mock_rows = [
            trace_importing_fxt._CpuSchedRow(
                1000, 500, "S", 3122, 101, "Running"
            ),
            trace_importing_fxt._CpuSchedRow(2000, 0, "", 0, 102, "W"),
            trace_importing_fxt._CpuSchedRow(
                2500, 500, "R", 3122, 102, "Running"
            ),
        ]

        def fake_query_as(row_type: Any, sql: str) -> Any:
            if row_type is trace_importing_fxt._CpuRow:
                return iter([trace_importing_fxt._CpuRow(0)])
            return iter(mock_rows)

        with mock.patch.object(
            self.importer, "_query_as", side_effect=fake_query_as
        ):
            scheduling = self.importer.get_scheduling_records()

        records = scheduling.records[0]
        self.assertEqual(len(records), 5)

        self.assertIsInstance(records[0], trace_model.ContextSwitch)
        assert isinstance(records[0], trace_model.ContextSwitch)
        self.assertEqual(
            records[0].start,
            trace_time.TimePoint.from_epoch_delta(
                trace_time.TimeDelta.from_nanoseconds(1000.0)
            ),
        )
        self.assertEqual(records[0].tid, 101)
        self.assertEqual(records[0].outgoing_tid, 0)
        self.assertEqual(records[0].prio, 3122)
        self.assertIsNone(records[0].outgoing_prio)
        self.assertEqual(
            records[0].outgoing_state,
            trace_model.ThreadState.ZX_THREAD_STATE_RUNNING,
        )

        self.assertIsInstance(records[1], trace_model.ContextSwitch)
        assert isinstance(records[1], trace_model.ContextSwitch)
        self.assertEqual(
            records[1].start,
            trace_time.TimePoint.from_epoch_delta(
                trace_time.TimeDelta.from_nanoseconds(1500.0)
            ),
        )
        self.assertEqual(records[1].tid, 0)
        self.assertEqual(records[1].outgoing_tid, 101)
        self.assertEqual(records[1].prio, trace_model.INT32_MIN)
        self.assertEqual(records[1].outgoing_prio, 3122)
        self.assertEqual(
            records[1].outgoing_state,
            trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
        )

        self.assertIsInstance(records[2], trace_model.Waking)
        self.assertEqual(
            records[2].start,
            trace_time.TimePoint.from_epoch_delta(
                trace_time.TimeDelta.from_nanoseconds(2000.0)
            ),
        )
        self.assertEqual(records[2].tid, 102)
        self.assertEqual(records[2].prio, 0)

        self.assertIsInstance(records[3], trace_model.ContextSwitch)
        assert isinstance(records[3], trace_model.ContextSwitch)
        self.assertEqual(
            records[3].start,
            trace_time.TimePoint.from_epoch_delta(
                trace_time.TimeDelta.from_nanoseconds(2500.0)
            ),
        )
        self.assertEqual(records[3].tid, 102)
        self.assertEqual(records[3].outgoing_tid, 0)
        self.assertEqual(records[3].prio, 3122)
        self.assertEqual(records[3].outgoing_prio, trace_model.INT32_MIN)
        self.assertEqual(
            records[3].outgoing_state,
            trace_model.ThreadState.ZX_THREAD_STATE_RUNNING,
        )

        self.assertIsInstance(records[4], trace_model.ContextSwitch)
        assert isinstance(records[4], trace_model.ContextSwitch)
        self.assertEqual(
            records[4].start,
            trace_time.TimePoint.from_epoch_delta(
                trace_time.TimeDelta.from_nanoseconds(3000.0)
            ),
        )
        self.assertEqual(records[4].tid, 0)
        self.assertEqual(records[4].outgoing_tid, 102)
        self.assertEqual(records[4].prio, trace_model.INT32_MIN)
        self.assertEqual(records[4].outgoing_prio, 3122)
        self.assertEqual(
            records[4].outgoing_state,
            trace_model.ThreadState.ZX_THREAD_STATE_RUNNING,
        )

    def test_get_scheduling_records_final_outgoing_switch(self) -> None:
        def fake_query_as(row_type: Any, sql: str) -> Any:
            if row_type is trace_importing_fxt._CpuRow:
                return iter(
                    [
                        trace_importing_fxt._CpuRow(0),
                        trace_importing_fxt._CpuRow(1),
                    ]
                )
            if "COALESCE(s.cpu, 0) = 0" in sql:
                return iter(
                    [
                        trace_importing_fxt._CpuSchedRow(
                            1000, 500, "S", 3122, 101, "Running"
                        )
                    ]
                )
            else:
                return iter(
                    [
                        trace_importing_fxt._CpuSchedRow(
                            1000, -1, "", 3122, 201, "Running"
                        )
                    ]
                )

        with mock.patch.object(
            self.importer, "_query_as", side_effect=fake_query_as
        ):
            scheduling = self.importer.get_scheduling_records()

        cpu0_records = scheduling.records[0]
        self.assertEqual(len(cpu0_records), 2)
        self.assertIsInstance(cpu0_records[1], trace_model.ContextSwitch)
        assert isinstance(cpu0_records[1], trace_model.ContextSwitch)
        self.assertEqual(
            cpu0_records[1].start,
            trace_time.TimePoint.from_epoch_delta(
                trace_time.TimeDelta.from_nanoseconds(1500.0)
            ),
        )
        self.assertEqual(cpu0_records[1].tid, 0)
        self.assertEqual(cpu0_records[1].outgoing_tid, 101)
        self.assertEqual(cpu0_records[1].prio, trace_model.INT32_MIN)
        self.assertEqual(cpu0_records[1].outgoing_prio, 3122)
        self.assertEqual(
            cpu0_records[1].outgoing_state,
            trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
        )

        cpu1_records = scheduling.records[1]
        self.assertEqual(len(cpu1_records), 1)
        self.assertIsInstance(cpu1_records[0], trace_model.ContextSwitch)
        assert isinstance(cpu1_records[0], trace_model.ContextSwitch)
        self.assertEqual(cpu1_records[0].tid, 201)

    def test_get_scheduling_records_sparse_cpus(self) -> None:
        def fake_query_as(row_type: Any, sql: str) -> Any:
            if row_type is trace_importing_fxt._CpuRow:
                return iter(
                    [
                        trace_importing_fxt._CpuRow(0),
                        trace_importing_fxt._CpuRow(4),
                    ]
                )
            if "COALESCE(s.cpu, 0) = 0" in sql:
                return iter(
                    [
                        trace_importing_fxt._CpuSchedRow(
                            1000, -1, "", 3122, 101, "Running"
                        )
                    ]
                )
            if "COALESCE(s.cpu, 0) = 4" in sql:
                return iter(
                    [
                        trace_importing_fxt._CpuSchedRow(
                            2000, -1, "", 3122, 102, "Running"
                        )
                    ]
                )
            return iter([])

        with mock.patch.object(
            self.importer, "_query_as", side_effect=fake_query_as
        ):
            scheduling = self.importer.get_scheduling_records()

        self.assertEqual(sorted(scheduling.records.keys()), [0, 4])
        self.assertEqual(len(scheduling.records[0]), 1)
        self.assertEqual(scheduling.records[0][0].tid, 101)
        self.assertEqual(len(scheduling.records[4]), 1)
        self.assertEqual(scheduling.records[4][0].tid, 102)

    def test_get_scheduling_records_waking_only_cpu(self) -> None:
        def fake_query_as(row_type: Any, sql: str) -> Any:
            if row_type is trace_importing_fxt._CpuRow:
                return iter([trace_importing_fxt._CpuRow(2)])
            if "COALESCE(s.cpu, 0) = 2" in sql:
                return iter(
                    [
                        trace_importing_fxt._CpuSchedRow(
                            5000, 0, "", trace_model.INT32_MIN, 301, "W"
                        )
                    ]
                )
            return iter([])

        with mock.patch.object(
            self.importer, "_query_as", side_effect=fake_query_as
        ):
            scheduling = self.importer.get_scheduling_records()

        self.assertEqual(sorted(scheduling.records.keys()), [2])
        cpu2_records = scheduling.records[2]
        self.assertEqual(len(cpu2_records), 1)
        self.assertIsInstance(cpu2_records[0], trace_model.Waking)
        self.assertEqual(cpu2_records[0].tid, 301)

    def test_get_flow_events(self) -> None:
        (
            _,
            slice_id_to_event,
            slice_parent_map,
        ) = self.importer.get_slices()
        with mock.patch.object(
            self.importer, "_query_as", wraps=self.importer._query_as
        ) as mock_query_as:
            flows = self.importer.get_flow_events(
                slice_id_to_event, slice_parent_map
            )

        flow_calls = [
            c
            for c in mock_query_as.call_args_list
            if c[0][0] is trace_importing_fxt._FlowRow
        ]
        self.assertEqual(len(flow_calls), 1)

        flow_events = [
            e for e in flows.events if isinstance(e, trace_model.FlowEvent)
        ]
        self.assertGreater(len(flow_events), 0)
        self.assertIsNotNone(flow_events[0].id)

    def test_get_flow_events_with_category_filtering(self) -> None:
        all_slices = self.importer.get_slices()
        target_cat = all_slices.events[0].category
        filtered_importer = trace_importing_fxt._FxtImporter(
            self.session, categories={target_cat}
        )
        filtered_slices = filtered_importer.get_slices()
        flows = filtered_importer.get_flow_events(
            filtered_slices.id_to_event, filtered_slices.parent_map
        )
        flow_events = [
            e for e in flows.events if isinstance(e, trace_model.FlowEvent)
        ]
        self.assertGreater(len(flow_events), 0)
        has_enclosing = any(
            f.enclosing_duration is not None for f in flow_events
        )
        self.assertTrue(has_enclosing)

    @staticmethod
    def _make_duration(
        name: str,
        start_us: float,
        duration_us: float = 100.0,
        category: str = "io",
        pid: int = 1,
        tid: int = 1,
        parent: trace_model.DurationEvent | None = None,
    ) -> trace_model.DurationEvent:
        return trace_model.DurationEvent(
            duration=trace_time.TimeDelta.from_microseconds(duration_us),
            parent=parent,
            child_durations=(),
            child_flows=(),
            base=trace_model.Event(
                category=category,
                name=name,
                start=trace_time.TimePoint.from_epoch_delta(
                    trace_time.TimeDelta.from_microseconds(start_us)
                ),
                pid=pid,
                tid=tid,
                args={},
            ),
        )

    @staticmethod
    def _make_flow_chain(
        flow_id: str, durations: Sequence[trace_model.DurationEvent]
    ) -> list[trace_model.FlowEvent]:
        """Builds a linked START -> [STEP ...] -> END flow chain across `durations`."""
        flows: list[trace_model.FlowEvent] = []
        for idx, dur in enumerate(durations):
            if idx == 0:
                phase = trace_model.FlowEventPhase.START
            elif idx == len(durations) - 1:
                phase = trace_model.FlowEventPhase.END
            else:
                phase = trace_model.FlowEventPhase.STEP
            prev = flows[-1] if flows else None
            flow = trace_model.FlowEvent(
                id=flow_id,
                phase=phase,
                enclosing_duration=dur,
                previous_flow=prev,
                next_flow=None,
                base=dur,
            )
            if prev is not None:
                prev.next_flow = flow
            dur.child_flows = [*dur.child_flows, flow]
            flows.append(flow)
        return flows

    @staticmethod
    def _model_fxt_duration(
        name: str, pid: int = 7009
    ) -> trace_model.DurationEvent:
        """Returns a fresh detached copy of a DurationEvent from model.fxt's reference model."""
        for event in test_utils.get_test_model(is_fxt=True).all_events():
            if (
                isinstance(event, trace_model.DurationEvent)
                and event.name == name
                and event.pid == pid
            ):
                assert event.duration is not None
                return trace_model.DurationEvent(
                    duration=event.duration,
                    parent=None,
                    child_durations=(),
                    child_flows=(),
                    base=event,
                )
        raise AssertionError(f"DurationEvent {name!r} (pid={pid}) not found")

    def test_get_flow_events_resolves_filtered_child_slices_to_kept_ancestors(
        self,
    ) -> None:
        # In model.fxt, flow 1 runs ReadSubBegin -> WriteSubBegin -> WriteSubEnd.
        # Filtering to only parent slices {"^Read$", "^Write$"} drops all three
        # flow endpoint slices; ancestor_slice resolution must map ReadSubBegin
        # to Read and WriteSubBegin/WriteSubEnd to Write, while suppressing the
        # intra-Write self-loop (Write -> Write).
        filtered_importer = trace_importing_fxt._FxtImporter(
            self.session, patterns={"^Read$", "^Write$"}
        )
        events = filtered_importer.get_events().events

        exp_read = self._model_fxt_duration("Read", pid=7009)
        exp_write = self._model_fxt_duration("Write", pid=7009)
        exp_read2 = self._model_fxt_duration("Read", pid=7010)
        exp_start, exp_end = self._make_flow_chain("1", [exp_read, exp_write])

        test_utils.assertEventListsEqual(
            self,
            events,
            [exp_read, exp_start, exp_write, exp_end, exp_read2],
        )

    def test_get_flow_events_contracts_unkept_intermediate_hops_in_fxt(
        self,
    ) -> None:
        # Keeping only "^Read$" and "^WriteSubEnd$" in model.fxt drops both
        # WriteSubBegin and its parent Write, so hop 1 (ReadSubBegin ->
        # WriteSubBegin) resolves resolved_out=Read, resolved_in=NULL, and hop 2
        # (WriteSubBegin -> WriteSubEnd) contracts across WriteSubBegin to
        # connect Read -> WriteSubEnd.
        filtered_importer = trace_importing_fxt._FxtImporter(
            self.session, patterns={"^Read$", "^WriteSubEnd$"}
        )
        events = filtered_importer.get_events().events

        exp_read = self._model_fxt_duration("Read", pid=7009)
        exp_write_sub_end = self._model_fxt_duration("WriteSubEnd", pid=7009)
        exp_read2 = self._model_fxt_duration("Read", pid=7010)
        exp_start, exp_end = self._make_flow_chain(
            "1", [exp_read, exp_write_sub_end]
        )

        test_utils.assertEventListsEqual(
            self,
            events,
            [exp_read, exp_start, exp_write_sub_end, exp_end, exp_read2],
        )

    def test_get_flow_events_contracts_multi_hop_chain_and_skips_cycles(
        self,
    ) -> None:
        # Multi-hop chain with multiple consecutive unkept hops, STEP upgrade,
        # cycle rejection, and duplicate-branch rejection:
        # Flow 99: 1 (kept) -> 2 (unkept) -> 3 (unkept) -> 4 (kept) -> 5 (unkept) -> 6 (kept),
        # plus a cycle attempt 6 -> 1 and a duplicate branch attempt 1 -> 7.
        dur_1 = self._make_duration("slice_1", start_us=1000.0)
        dur_4 = self._make_duration("slice_4", start_us=2000.0)
        dur_6 = self._make_duration("slice_6", start_us=3000.0)
        dur_7 = self._make_duration("slice_7", start_us=4000.0)
        slice_id_to_event: dict[int, trace_model.Event] = {
            1: dur_1,
            4: dur_4,
            6: dur_6,
            7: dur_7,
        }
        mock_flow_rows = [
            trace_importing_fxt._FlowRow(1, 2, 99, 1, None),
            trace_importing_fxt._FlowRow(2, 3, 99, None, None),
            trace_importing_fxt._FlowRow(3, 4, 99, None, 4),
            trace_importing_fxt._FlowRow(4, 5, 99, 4, None),
            trace_importing_fxt._FlowRow(5, 6, 99, None, 6),
            # Cycle back to already-visited slice 1 must be ignored.
            trace_importing_fxt._FlowRow(6, 1, 99, 6, 1),
            # Second outgoing branch from slice 1 to unvisited slice 7 must not
            # overwrite slice_1.next_flow.
            trace_importing_fxt._FlowRow(1, 7, 99, 1, 7),
        ]
        with mock.patch.object(
            self.importer, "_query_as", return_value=iter(mock_flow_rows)
        ):
            contracted = self.importer.get_flow_events(slice_id_to_event, {})

        exp_dur_1 = self._make_duration("slice_1", start_us=1000.0)
        exp_dur_4 = self._make_duration("slice_4", start_us=2000.0)
        exp_dur_6 = self._make_duration("slice_6", start_us=3000.0)
        exp_dur_7 = self._make_duration("slice_7", start_us=4000.0)
        exp_flows = self._make_flow_chain(
            "99", [exp_dur_1, exp_dur_4, exp_dur_6]
        )

        test_utils.assertEventListsEqual(
            self,
            [dur_1, dur_4, dur_6, dur_7, *contracted.events],
            [exp_dur_1, exp_dur_4, exp_dur_6, exp_dur_7, *exp_flows],
        )

    def test_get_slices_clears_parent_when_all_ancestors_filtered(
        self,
    ) -> None:
        # In model.fxt, when a parent slice (Write) is filtered out and only its
        # child (WriteSubBegin) is kept, parent_id resolves to NULL so the kept
        # child has no parent.
        importer_dropped_parent = trace_importing_fxt._FxtImporter(
            self.session, patterns={"^WriteSubBegin$"}
        )
        test_utils.assertEventListsEqual(
            self,
            importer_dropped_parent.get_events().events,
            [self._model_fxt_duration("WriteSubBegin", pid=7009)],
        )

    def test_get_slices_resolves_parent_id_to_nearest_kept_ancestor(
        self,
    ) -> None:
        # When an intermediate parent slice is filtered out and both a
        # grandparent and great-grandparent slice are kept, get_slices() SQL
        # resolves parent_id across the filtered parent to the nearest kept
        # ancestor (Grandparent, depth=1) rather than the root ancestor
        # (GreatGrandparent, depth=0), and _restore_slice_hierarchy links them.
        nested_trace = {
            "traceEvents": [
                {
                    "cat": "io",
                    "name": "GreatGrandparent",
                    "ph": "X",
                    "pid": 1,
                    "tid": 1,
                    "ts": 50,
                    "dur": 1200,
                },
                {
                    "cat": "io",
                    "name": "Grandparent",
                    "ph": "X",
                    "pid": 1,
                    "tid": 1,
                    "ts": 100,
                    "dur": 1000,
                },
                {
                    "cat": "io",
                    "name": "FilteredParent",
                    "ph": "X",
                    "pid": 1,
                    "tid": 1,
                    "ts": 200,
                    "dur": 600,
                },
                {
                    "cat": "io",
                    "name": "KeptChild",
                    "ph": "X",
                    "pid": 1,
                    "tid": 1,
                    "ts": 300,
                    "dur": 200,
                },
            ],
        }
        with tempfile.NamedTemporaryFile(mode="w", suffix=".json") as tmp:
            json.dump(nested_trace, tmp)
            tmp.flush()
            with PerfettoTraceProcessor(trace_path=tmp.name) as nested_session:
                importer_filtered = trace_importing_fxt._FxtImporter(
                    nested_session,
                    patterns={
                        "^GreatGrandparent$",
                        "^Grandparent$",
                        "^KeptChild$",
                    },
                )
                events = importer_filtered.get_events().events

        exp_great_grandparent = self._make_duration(
            "GreatGrandparent", start_us=50.0, duration_us=1200.0
        )
        exp_grandparent = self._make_duration(
            "Grandparent",
            start_us=100.0,
            duration_us=1000.0,
            parent=exp_great_grandparent,
        )
        exp_child = self._make_duration(
            "KeptChild",
            start_us=300.0,
            duration_us=200.0,
            parent=exp_grandparent,
        )
        exp_great_grandparent.child_durations = [exp_grandparent]
        exp_grandparent.child_durations = [exp_child]

        test_utils.assertEventListsEqual(
            self,
            events,
            [exp_great_grandparent, exp_grandparent, exp_child],
        )

    def test_tp_session_query_and_create_model(self) -> None:
        fxt_path = (
            pathlib.Path(__file__).resolve().parent.parent.parent
            / "runtime_deps"
            / "model.fxt"
        )
        with PerfettoTraceProcessor(trace_path=str(fxt_path)) as session:
            # Query directly against the trace session without building a model
            res = session.run_query("SELECT count(*) as cnt FROM slice")
            self.assertEqual(len(res), 1)
            self.assertGreater(res[0]["cnt"], 0)

            # Build model from existing session without closing the session
            model = trace_importing_fxt.create_model_from_tp_session(session)
            self.assertGreater(len(list(model.all_events())), 0)

            # Verify session is still active after building model
            res2 = session.run_query("SELECT count(*) as cnt FROM slice")
            self.assertEqual(res, res2)

        # After context manager exits, querying closed session raises RuntimeError
        with self.assertRaises(RuntimeError):
            session.run_query("SELECT count(*) FROM slice")
