# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for the trace-health plugin."""

import importlib.resources
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock, patch

from plugins import PluginArgumentError, SectionResult
from trace_health import (
    VERDICT_CLEAN,
    VERDICT_DEGRADED,
    VERDICT_TRUNCATED,
    VERDICT_UNUSABLE,
    TraceHealthPlugin,
    compute_verdict,
)

_ALL_TABLES = {"stats", "slice", "sched", "thread_state", "trace_bounds"}
_COVERAGE = [
    {"category": "kernel:syscall", "slices": 1000},
    {"category": "toplevel,Java", "slices": 3},
    {"category": "(none)", "slices": 50},
]
_SPAN = [{"lead_in_ns": 0, "sched_slices": 100}]
_SCHED = [{"state": "Running", "count": 10}]


def _section(name: str, rows: list[dict[str, Any]]) -> SectionResult:
    return SectionResult(name=name, results=rows)


def _verdict(
    loss: list[dict[str, Any]] | None = None,
    errors: list[dict[str, Any]] | None = None,
    coverage: list[dict[str, Any]] | None = None,
    span: list[dict[str, Any]] | None = None,
    required: tuple[str, ...] = (),
) -> dict[str, Any]:
    section = compute_verdict(
        _section("Trace Loss Stats", loss or []),
        _section("Parser Errors", errors or []),
        _section(
            "Category Coverage", _COVERAGE if coverage is None else coverage
        ),
        _section("Trace Span", _SPAN if span is None else span),
        _section("Scheduler Coverage", _SCHED),
        required,
    )
    assert section.results is not None
    return dict(section.results[0])


class ComputeVerdictTest(unittest.TestCase):
    def test_clean(self) -> None:
        row = _verdict()
        self.assertEqual(row["verdict"], VERDICT_CLEAN, row)
        self.assertFalse(row["truncated"])
        self.assertEqual(row["reasons"], "")

    def test_chunks_discarded_truncates(self) -> None:
        loss = [{"name": "traced_buf_chunks_discarded", "idx": 0, "value": 1}]
        row = _verdict(loss=loss)
        self.assertEqual(row["verdict"], VERDICT_TRUNCATED, (loss, row))
        self.assertTrue(row["truncated"])
        self.assertIn("traced_buf_chunks_discarded[0] = 1", row["reasons"])

    def test_patches_failed_truncates(self) -> None:
        loss = [{"name": "traced_buf_patches_failed", "idx": 2, "value": 5}]
        row = _verdict(loss=loss)
        self.assertEqual(row["verdict"], VERDICT_TRUNCATED, (loss, row))

    def test_session_discards_only_warn(self) -> None:
        loss = [{"name": "traced_chunks_discarded", "idx": None, "value": 242}]
        row = _verdict(loss=loss)
        self.assertEqual(row["verdict"], VERDICT_CLEAN, (loss, row))
        self.assertIn("traced_chunks_discarded = 242", row["warnings"])

    def test_info_loss_stats_only_warn(self) -> None:
        loss = [
            {
                "name": "traced_buf_write_wrap_count",
                "idx": 0,
                "severity": "info",
                "value": 1,
            }
        ]
        row = _verdict(loss=loss)
        self.assertEqual(row["verdict"], VERDICT_CLEAN, (loss, row))
        self.assertIn("traced_buf_write_wrap_count[0] = 1", row["warnings"])

    def test_data_loss_stats_degrade(self) -> None:
        loss = [
            {
                "name": "traced_final_flush_failed",
                "idx": None,
                "severity": "data_loss",
                "value": 1,
            }
        ]
        row = _verdict(loss=loss)
        self.assertEqual(row["verdict"], VERDICT_DEGRADED, (loss, row))

    def test_parser_errors_degrade(self) -> None:
        errors = [{"name": "misplaced_end_event", "value": 4}]
        row = _verdict(errors=errors)
        self.assertEqual(row["verdict"], VERDICT_DEGRADED, (errors, row))
        self.assertIn("misplaced_end_event = 4", row["reasons"])

    def test_truncated_wins_over_degraded(self) -> None:
        loss = [{"name": "traced_buf_chunks_discarded", "idx": 0, "value": 1}]
        errors = [{"name": "flow_duplicate_id", "value": 9}]
        row = _verdict(loss=loss, errors=errors)
        self.assertEqual(row["verdict"], VERDICT_TRUNCATED, row)

    def test_no_slices_is_unusable(self) -> None:
        row = _verdict(coverage=[])
        self.assertEqual(row["verdict"], VERDICT_UNUSABLE, row)

    def test_missing_required_category_is_unusable(self) -> None:
        row = _verdict(required=("kernel:syscall", "starnix:binder"))
        self.assertEqual(row["verdict"], VERDICT_UNUSABLE, row)
        self.assertIn("starnix:binder", row["reasons"])
        self.assertNotIn("kernel:syscall", row["reasons"])

    def test_required_category_in_multi_category_slice(self) -> None:
        row = _verdict(required=("Java",))
        self.assertEqual(row["verdict"], VERDICT_CLEAN, row)

    def test_sched_category_comes_from_sched_rows(self) -> None:
        row = _verdict(required=("kernel:sched",))
        self.assertEqual(row["verdict"], VERDICT_CLEAN, row)
        span = [{"lead_in_ns": None, "sched_slices": 0}]
        row = _verdict(span=span, required=("kernel:sched",))
        self.assertEqual(row["verdict"], VERDICT_UNUSABLE, (span, row))

    def test_atrace_matches_uncategorized(self) -> None:
        coverage = [{"category": "kernel:syscall", "slices": 1}]
        for category in (
            "starnix:atrace",
            "starnix:atrace:*",
            "starnix:atrace:am",
        ):
            with self.subTest(category=category):
                row = _verdict(required=(category,))
                self.assertEqual(row["verdict"], VERDICT_CLEAN, row)
                row = _verdict(coverage=coverage, required=(category,))
                self.assertEqual(
                    row["verdict"], VERDICT_UNUSABLE, (coverage, row)
                )

    def test_query_error_is_unusable(self) -> None:
        section = compute_verdict(
            SectionResult(name="Trace Loss Stats", error="no such table"),
            _section("Parser Errors", []),
            _section("Category Coverage", _COVERAGE),
            _section("Trace Span", _SPAN),
            _section("Scheduler Coverage", _SCHED),
        )
        assert section.results is not None
        self.assertEqual(section.results[0]["verdict"], VERDICT_UNUSABLE)

    def test_lead_in_warns(self) -> None:
        span = [{"lead_in_ns": 53_000_000_000, "sched_slices": 100}]
        row = _verdict(span=span)
        self.assertEqual(row["verdict"], VERDICT_CLEAN, row)
        self.assertIn("53.0 s before", row["warnings"])

    def test_no_sched_warns(self) -> None:
        row = _verdict(span=[{"lead_in_ns": None, "sched_slices": 0}])
        self.assertIn("no kernel:sched data", row["warnings"])


class TraceHealthPluginTest(unittest.TestCase):
    def _run(
        self,
        args: list[str],
        run_query: Any,
        tables: set[str] = _ALL_TABLES,
    ) -> dict[str, SectionResult]:
        mock_tp = MagicMock()
        mock_tp.get_tables.return_value = tables
        mock_tp.run_query.side_effect = run_query
        with patch("trace_health.PerfettoTraceProcessor") as mock_tp_class:
            mock_tp_class.return_value.__enter__.return_value = mock_tp
            sections = TraceHealthPlugin().analyze(args, "trace.fxt")
        return {s.name: s for s in sections}

    def test_sections_and_truncated_verdict(self) -> None:
        def run_query(sql: str) -> list[dict[str, Any]]:
            if "AS truncates" in sql:
                return [
                    {
                        "name": "traced_buf_chunks_discarded",
                        "idx": 0,
                        "severity": "info",
                        "value": 1805,
                        "truncates": 1,
                    }
                ]
            if "AS kind" in sql:
                return [{"name": "flow_duplicate_id", "value": 47268}]
            if "AS slices" in sql:
                return _COVERAGE
            if "lead_in_ns" in sql:
                return _SPAN
            if "other_rate_ratio" in sql:
                return [
                    {
                        "category": "starnix",
                        "gap_ms": 200.0,
                        "other_rate_ratio": 0.9,
                    },
                    {
                        "category": "gfx",
                        "gap_ms": 120.0,
                        "other_rate_ratio": 0.1,
                    },
                ]
            return []

        sections = self._run([], run_query)
        self.assertEqual(
            list(sections),
            [
                "Trace Health Verdict",
                "Trace Loss Stats",
                "Perfetto Buffer Usage",
                "Parser Errors",
                "Unclosed Slices",
                "Category Coverage",
                "Trace Span",
                "Scheduler Coverage",
                "Event Gaps",
            ],
        )
        verdict = sections["Trace Health Verdict"].results
        assert verdict is not None
        self.assertEqual(verdict[0]["verdict"], VERDICT_TRUNCATED)
        self.assertIn("flow_duplicate_id = 47268", verdict[0]["reasons"])
        gaps = sections["Event Gaps"].results
        assert gaps is not None
        self.assertEqual([g["suspicious"] for g in gaps], [True, False])

    def test_window_and_gap_args_reach_sql(self) -> None:
        seen: list[str] = []

        def run_query(sql: str) -> list[dict[str, Any]]:
            seen.append(sql)
            return []

        self._run(
            ["--start-ts", "100", "--end-ts", "200", "--gap-ms", "50"],
            run_query,
        )
        coverage_sql = next(s for s in seen if "AS slices" in s)
        self.assertIn("ts >= 100 AND ts <= 200", coverage_sql)
        gap_sql = next(s for s in seen if "other_rate_ratio" in s)
        self.assertIn(">= 50000000", gap_sql)

    def test_missing_tables_reported(self) -> None:
        sections = self._run([], lambda sql: [], tables={"slice"})
        loss = sections["Trace Loss Stats"]
        self.assertIsNotNone(loss.error)
        verdict = sections["Trace Health Verdict"].results
        assert verdict is not None
        self.assertEqual(verdict[0]["verdict"], VERDICT_UNUSABLE)

    def test_bad_args(self) -> None:
        for args in (
            ["--limit", "0"],
            ["--gap-ms", "0"],
            ["--start-ts", "5", "--end-ts", "5"],
        ):
            with self.subTest(args=args):
                with self.assertRaises(PluginArgumentError):
                    TraceHealthPlugin().analyze(args, "trace.fxt")


class TraceHealthRealTraceTest(unittest.TestCase):
    """Runs every query against a real trace with trace_processor."""

    def test_sample_trace(self) -> None:
        source = importlib.resources.files("test_data").joinpath(
            "sample_fxt.fxt"
        )
        with tempfile.TemporaryDirectory() as tmp:
            trace = Path(tmp) / "sample_fxt.fxt"
            trace.write_bytes(source.read_bytes())
            sections = TraceHealthPlugin().analyze(
                ["--require-categories", "kernel:sched"],
                str(trace),
                cache=False,
            )
        by_name = {s.name: s for s in sections}
        errors = {s.name: s.error for s in sections if s.error}
        self.assertEqual(errors, {})
        coverage = by_name["Category Coverage"].results
        assert coverage is not None
        self.assertTrue(coverage, "sample trace has slices")
        verdict = by_name["Trace Health Verdict"].results
        assert verdict is not None
        # The sample trace has no scheduler records.
        self.assertEqual(verdict[0]["verdict"], VERDICT_UNUSABLE, verdict)
        self.assertIn("kernel:sched", verdict[0]["reasons"])


if __name__ == "__main__":
    unittest.main()
