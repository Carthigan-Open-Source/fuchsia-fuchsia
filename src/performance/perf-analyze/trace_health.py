# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Trace data quality (trace health) plugin.

Reports whether a trace lost data or has parser errors, so that other analyses
(and pre/post comparisons) are not silently skewed by missing events. It reads
trace_processor's `stats` table plus a few coverage checks and emits a verdict:

- UNUSABLE: the trace has no events, or a required category is missing.
- TRUNCATED: a Perfetto buffer discarded chunks or failed patches, so totals
  undercount and the trace is not comparable to a clean one.
- DEGRADED: other data_loss or error severity stats are non-zero (e.g.
  misplaced end events, flow errors); results are usable with caveats.

Warnings (info-severity loss stats such as ring-buffer wraps, session-wide
discards, slice-only lead-in, missing scheduler data) and event gaps are
reported but don't change the verdict.
- CLEAN: none of the above.

The `severity` column alone is not enough: `traced_buf_chunks_discarded` is
`info`, not `data_loss`. The session-wide `traced_chunks_discarded` is non-zero
even in clean traces, so it is a warning, not a truncation.
"""

from collections.abc import Sequence, Set
from typing import Any

from plugins import (
    AnalyzePlugin,
    PluginArgumentError,
    PluginArgumentParser,
    SectionResult,
)
from tp_shell import PerfettoTraceProcessor

VERDICT_CLEAN = "CLEAN"
VERDICT_DEGRADED = "DEGRADED"
VERDICT_TRUNCATED = "TRUNCATED"
VERDICT_UNUSABLE = "UNUSABLE"

# Per-buffer stats where any non-zero value means the trace lost data.
TRUNCATION_STATS = ("traced_buf_chunks_discarded", "traced_buf_patches_failed")

# Session-wide stat that is non-zero even in clean traces (late commits from
# producers outside the traced window).
SESSION_DISCARD_STAT = "traced_chunks_discarded"

# Stats reported in "Trace Loss Stats" whatever their severity.
_LOSS_STATS = (
    *TRUNCATION_STATS,
    SESSION_DISCARD_STAT,
    "traced_buf_write_wrap_count",
    "traced_buf_chunks_overwritten",
    "traced_buf_bytes_overwritten",
    "traced_buf_sequence_packet_loss",
    "traced_buf_trace_writer_packet_loss",
    "traced_buf_oversized_packets_dropped",
    "traced_buf_incremental_sequences_dropped",
    "traced_patches_discarded",
    "traced_flushes_failed",
    "traced_final_flush_failed",
)

# Gaps start counting from the first scheduler record, because blocked
# syscalls that began before tracing started carry their real begin time.
_MIN_GAP_CATEGORY_EVENTS = 10000
# A category gap is suspicious when the other categories keep emitting at
# least this fraction of their average rate during it.
_SUSPICIOUS_GAP_RATE_RATIO = 0.5
# Slice-only lead-in before the first scheduler record worth a warning.
_LEAD_IN_WARNING_NS = 1_000_000_000

# Android atrace slices have no category in Fuchsia traces.
_UNCATEGORIZED = "(none)"
# Android atrace is enabled with `starnix:atrace:<cat>` (bare `starnix:atrace`
# is deprecated), but its slices carry no category in the trace.
_ATRACE_CATEGORY = "starnix:atrace"
_SCHED_CATEGORY = "kernel:sched"


def _sql_list(values: Sequence[str]) -> str:
    return ", ".join("'" + v.replace("'", "''") + "'" for v in values)


def _run(
    name: str,
    tp: PerfettoTraceProcessor,
    query: str,
    required_tables: Set[str],
    db_objects: Set[str],
    note: str | None = None,
) -> SectionResult:
    if missing := required_tables - db_objects:
        return SectionResult(
            name=name,
            error=f"Required schema tables/views missing: {', '.join(sorted(missing))}",
        )
    try:
        return SectionResult(name=name, results=tp.run_query(query), note=note)
    except Exception as e:
        return SectionResult(name=name, error=f"Query execution failed: {e}")


def _window_clause(
    column: str, start_ts: int | None, end_ts: int | None
) -> str:
    clauses = []
    if start_ts is not None:
        clauses.append(f"{column} >= {start_ts}")
    if end_ts is not None:
        clauses.append(f"{column} <= {end_ts}")
    return " AND ".join(clauses) if clauses else "1"


def _analyze_trace_loss(
    tp: PerfettoTraceProcessor, db_objects: Set[str]
) -> SectionResult:
    """Lists the non-zero buffer and session loss stats, per buffer idx."""
    query = f"""
    SELECT
      name,
      idx,
      severity,
      SUM(value) AS value,
      name IN ({_sql_list(TRUNCATION_STATS)}) AS truncates
    FROM stats
    WHERE value != 0
      AND (name IN ({_sql_list(_LOSS_STATS)})
           OR name GLOB 'traced_buf_data_loss_*')
    GROUP BY name, idx
    ORDER BY truncates DESC, name, idx;
    """
    return _run(
        "Trace Loss Stats",
        tp,
        query,
        {"stats"},
        db_objects,
        note=(
            "Any traced_buf_chunks_discarded or traced_buf_patches_failed "
            "means a Perfetto buffer overflowed and the trace is truncated. "
            f"{SESSION_DISCARD_STAT} (idx NULL) is session-wide and non-zero "
            "even in clean traces."
        ),
    )


def _analyze_buffer_usage(
    tp: PerfettoTraceProcessor, db_objects: Set[str]
) -> SectionResult:
    """Shows each Perfetto buffer's size against the bytes written to it."""
    query = """
    SELECT
      idx AS buffer,
      SUM(CASE WHEN name = 'traced_buf_buffer_size' THEN value END)
        AS buffer_size,
      SUM(CASE WHEN name = 'traced_buf_bytes_written' THEN value END)
        AS bytes_written,
      ROUND(100.0
        * SUM(CASE WHEN name = 'traced_buf_bytes_written' THEN value END)
        / NULLIF(SUM(CASE WHEN name = 'traced_buf_buffer_size' THEN value END), 0),
        1) AS filled_pct,
      SUM(CASE WHEN name = 'traced_buf_write_wrap_count' THEN value END)
        AS wraps,
      SUM(CASE WHEN name = 'traced_buf_chunks_discarded' THEN value END)
        AS chunks_discarded,
      SUM(CASE WHEN name = 'traced_buf_patches_failed' THEN value END)
        AS patches_failed
    FROM stats
    WHERE name GLOB 'traced_buf_*' AND idx IS NOT NULL
    GROUP BY idx
    HAVING buffer_size IS NOT NULL
    ORDER BY idx;
    """
    return _run(
        "Perfetto Buffer Usage",
        tp,
        query,
        {"stats"},
        db_objects,
        note=(
            "A buffer at 100% that wrapped lost its oldest data (ring buffer) "
            "or dropped new data (discard mode). No rows means the trace has "
            "no Perfetto (Starnix/Android) data."
        ),
    )


def _analyze_parser_errors(
    tp: PerfettoTraceProcessor, db_objects: Set[str]
) -> SectionResult:
    """Lists every non-zero data_loss/error stat not already in Trace Loss."""
    query = f"""
    SELECT
      CASE
        WHEN name GLOB 'flow_*' THEN 'flow'
        WHEN name GLOB 'slice_*' OR name = 'misplaced_end_event'
          OR name = 'truncated_sys_write_duration' THEN 'slice'
        WHEN name GLOB 'clock_sync_*' THEN 'clock'
        WHEN name GLOB 'fuchsia_*' THEN 'fxt'
        ELSE 'other'
      END AS kind,
      name,
      idx,
      severity,
      source,
      SUM(value) AS value,
      description
    FROM stats
    WHERE value != 0
      AND severity IN ('data_loss', 'error')
      AND name NOT IN ({_sql_list(_LOSS_STATS)})
      AND NOT name GLOB 'traced_buf_data_loss_*'
    GROUP BY name, idx
    ORDER BY value DESC;
    """
    return _run(
        "Parser Errors",
        tp,
        query,
        {"stats"},
        db_objects,
        note=(
            "misplaced_end_event: an end event did not match the open slice "
            "(e.g. atrace B/E inside a sys_write slice); affected slices have "
            "wrong durations. flow_*: flow arrows are missing or joined to the "
            "wrong slices."
        ),
    )


def _analyze_unclosed_slices(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
    limit: int,
) -> SectionResult:
    """Groups slices with no end event (dur = -1) by category and name."""
    query = f"""
    SELECT
      IFNULL(s.category, '{_UNCATEGORIZED}') AS category,
      s.name,
      COUNT(*) AS count,
      COUNT(DISTINCT s.track_id) AS tracks,
      MIN(s.ts) AS first_ts
    FROM slice s
    WHERE s.dur = -1
    GROUP BY 1, 2
    ORDER BY count DESC
    LIMIT {limit};
    """
    return _run(
        "Unclosed Slices",
        tp,
        query,
        {"slice"},
        db_objects,
        note=(
            "Slices that never got an end event. Blocking syscalls "
            "(futex_wait, port_wait, object_wait_*) still open when tracing "
            "stopped are expected; others point to a missing end event or a "
            "provider that stopped early."
        ),
    )


def _analyze_category_coverage(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
    start_ts: int | None,
    end_ts: int | None,
) -> SectionResult:
    """Counts slices per category inside the analysis window."""
    query = f"""
    SELECT
      IFNULL(category, '{_UNCATEGORIZED}') AS category,
      COUNT(*) AS slices,
      MIN(ts) AS first_ts,
      MAX(ts) AS last_ts
    FROM slice
    WHERE {_window_clause("ts", start_ts, end_ts)}
    GROUP BY 1
    ORDER BY slices DESC;
    """
    return _run(
        "Category Coverage",
        tp,
        query,
        {"slice"},
        db_objects,
        note=(
            f"Android atrace slices have no category and count as "
            f"'{_UNCATEGORIZED}'."
        ),
    )


def _analyze_trace_span(
    tp: PerfettoTraceProcessor, db_objects: Set[str]
) -> SectionResult:
    """Compares the trace bounds with the span that has scheduler data."""
    query = """
    SELECT
      b.start_ts AS bounds_start_ts,
      b.end_ts AS bounds_end_ts,
      ROUND((b.end_ts - b.start_ts) / 1e6, 1) AS bounds_ms,
      s.sched_start_ts,
      s.sched_end_ts,
      s.sched_slices,
      ROUND((s.sched_end_ts - s.sched_start_ts) / 1e6, 1) AS sched_ms,
      s.sched_start_ts - b.start_ts AS lead_in_ns
    FROM trace_bounds b,
      (SELECT MIN(ts) AS sched_start_ts, MAX(ts + dur) AS sched_end_ts,
              COUNT(*) AS sched_slices
       FROM sched) s;
    """
    return _run(
        "Trace Span",
        tp,
        query,
        {"trace_bounds", "sched"},
        db_objects,
        note=(
            "lead_in_ns is slice-only time before the first scheduler record, "
            "usually from syscalls already blocked when tracing started. It "
            "stretches trace_bounds and dilutes whole-trace averages."
        ),
    )


def _analyze_scheduler_coverage(
    tp: PerfettoTraceProcessor, db_objects: Set[str]
) -> SectionResult:
    """Counts thread states and how many carry a waker."""
    query = """
    SELECT
      state,
      COUNT(*) AS count,
      SUM(waker_utid IS NOT NULL) AS with_waker,
      SUM(dur = -1) AS open_at_end
    FROM thread_state
    GROUP BY state
    ORDER BY count DESC;
    """
    return _run(
        "Scheduler Coverage",
        tp,
        query,
        {"thread_state"},
        db_objects,
        note=(
            "No rows means the trace has no kernel:sched data, so wakeup and "
            "critical-path analyses cannot run. In Fuchsia traces only 'W' "
            "rows carry a waker."
        ),
    )


def _analyze_event_gaps(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
    gap_ms: float,
    start_ts: int | None,
    end_ts: int | None,
    limit: int,
) -> SectionResult:
    """Finds busy categories that go silent while the rest keep emitting."""
    required_tables = {"slice", "sched"}
    if missing := required_tables - db_objects:
        return SectionResult(
            name="Event Gaps",
            error=f"Required schema tables/views missing: {', '.join(sorted(missing))}",
        )
    gap_ns = int(gap_ms * 1e6)
    window = _window_clause("s.ts", start_ts, end_ts)
    statements = [
        f"""
        CREATE OR REPLACE PERFETTO TABLE _th_ev AS
        SELECT s.ts, IFNULL(s.category, '{_UNCATEGORIZED}') AS cat
        FROM slice s
        WHERE s.ts >= (SELECT MIN(ts) FROM sched)
          AND s.ts <= (SELECT MAX(ts) FROM sched)
          AND {window};
        """,
    ]
    query = f"""
    WITH
      span AS (SELECT MAX(ts) - MIN(ts) AS dur, COUNT(*) AS n FROM _th_ev),
      busy AS (
        SELECT cat, COUNT(*) AS n FROM _th_ev
        GROUP BY cat HAVING n >= {_MIN_GAP_CATEGORY_EVENTS}
      ),
      bounds AS (SELECT MIN(ts) AS t0, MAX(ts) AS t1 FROM _th_ev),
      all_gaps AS (
        SELECT cat, 'middle' AS position, prev_ts AS gap_start_ts,
               ts AS gap_end_ts
        FROM (
          SELECT cat, ts, LAG(ts) OVER (PARTITION BY cat ORDER BY ts) AS prev_ts
          FROM _th_ev WHERE cat IN (SELECT cat FROM busy)
        )
        WHERE prev_ts IS NOT NULL
        UNION ALL
        -- A category that starts late or stops early (e.g. a provider whose
        -- buffer filled) has a gap at the start or end of the span.
        SELECT e.cat, 'start', b.t0, MIN(e.ts)
        FROM _th_ev e CROSS JOIN bounds b
        WHERE e.cat IN (SELECT cat FROM busy) GROUP BY e.cat
        UNION ALL
        SELECT e.cat, 'end', MAX(e.ts), b.t1
        FROM _th_ev e CROSS JOIN bounds b
        WHERE e.cat IN (SELECT cat FROM busy) GROUP BY e.cat
      ),
      gaps AS (
        SELECT cat, position, gap_start_ts, gap_end_ts,
               gap_end_ts - gap_start_ts AS gap_ns
        FROM all_gaps
        WHERE gap_end_ts - gap_start_ts >= {gap_ns}
        ORDER BY gap_ns DESC
        LIMIT {limit}
      )
    SELECT
      g.cat AS category,
      g.position,
      g.gap_start_ts,
      ROUND(g.gap_ns / 1e6, 1) AS gap_ms,
      b.n AS category_events,
      o.others AS other_events_in_gap,
      ROUND(
        (o.others * 1.0 / g.gap_ns)
        / NULLIF((span.n - b.n) * 1.0 / NULLIF(span.dur, 0), 0),
        2) AS other_rate_ratio
    FROM gaps g
    JOIN busy b USING (cat)
    CROSS JOIN span
    JOIN (
      SELECT g2.cat, g2.gap_start_ts, COUNT(e.ts) AS others
      FROM gaps g2
      LEFT JOIN _th_ev e
        ON e.ts > g2.gap_start_ts AND e.ts < g2.gap_end_ts AND e.cat != g2.cat
      GROUP BY g2.cat, g2.gap_start_ts
    ) o ON o.cat = g.cat AND o.gap_start_ts = g.gap_start_ts
    ORDER BY g.gap_ns DESC;
    """
    try:
        for statement in statements:
            tp.run_query(statement)
        rows = tp.run_query(query)
    except Exception as e:
        return SectionResult(
            name="Event Gaps", error=f"Query execution failed: {e}"
        )
    for row in rows:
        ratio = row.get("other_rate_ratio")
        row["suspicious"] = (
            ratio is not None and ratio >= _SUSPICIOUS_GAP_RATE_RATIO
        )
    return SectionResult(
        name="Event Gaps",
        results=rows,
        note=(
            f"Categories with >= {_MIN_GAP_CATEGORY_EVENTS} events that went "
            f"silent for >= {gap_ms:g} ms. A gap is suspicious when the other "
            f"categories kept >= {_SUSPICIOUS_GAP_RATE_RATIO:g}x their average "
            "rate during it; otherwise the system was probably idle. Bursty "
            "categories (e.g. magma, gfx) have legitimate gaps, so gaps don't "
            "affect the verdict; check suspicious gaps in steady categories "
            "(e.g. kernel:syscall, starnix) against the analysis window."
        ),
    )


def _rows(section: SectionResult) -> Sequence[dict[str, Any]]:
    return section.results or []


def _missing_categories(
    coverage: SectionResult, span: SectionResult, required: Sequence[str]
) -> list[str]:
    present: set[str] = set()
    # kernel:sched produces sched and thread_state rows, not slices.
    if any(row.get("sched_slices") for row in _rows(span)):
        present.add(_SCHED_CATEGORY)
    for row in _rows(coverage):
        if not row.get("slices"):
            continue
        category = str(row.get("category"))
        # Slices can list several categories, e.g. "toplevel,Java".
        present.update(c.strip() for c in category.split(","))
    has_atrace = _UNCATEGORIZED in present

    def is_present(category: str) -> bool:
        if category == _ATRACE_CATEGORY or category.startswith(
            _ATRACE_CATEGORY + ":"
        ):
            return has_atrace
        return category in present

    return [c for c in required if not is_present(c)]


def compute_verdict(
    trace_loss: SectionResult,
    parser_errors: SectionResult,
    coverage: SectionResult,
    span: SectionResult,
    scheduler: SectionResult,
    required_categories: Sequence[str] = (),
) -> SectionResult:
    """Combines the check sections into one verdict row."""
    reasons: list[str] = []
    warnings: list[str] = []
    verdict = VERDICT_CLEAN

    def worse(new: str) -> None:
        nonlocal verdict
        order = (
            VERDICT_CLEAN,
            VERDICT_DEGRADED,
            VERDICT_TRUNCATED,
            VERDICT_UNUSABLE,
        )
        if order.index(new) > order.index(verdict):
            verdict = new

    for section in (trace_loss, parser_errors, coverage):
        if section.error:
            worse(VERDICT_UNUSABLE)
            reasons.append(f"{section.name}: {section.error}")

    if coverage.results is not None and not coverage.results:
        worse(VERDICT_UNUSABLE)
        reasons.append("the trace has no slices")
    if missing := _missing_categories(coverage, span, required_categories):
        worse(VERDICT_UNUSABLE)
        reasons.append(f"required categories missing: {', '.join(missing)}")

    for row in _rows(trace_loss):
        name, idx, value = row.get("name"), row.get("idx"), row.get("value")
        if name in TRUNCATION_STATS and value:
            worse(VERDICT_TRUNCATED)
            reasons.append(f"{name}[{idx}] = {value}")
        elif name == SESSION_DISCARD_STAT and value:
            warnings.append(f"{name} = {value} (session-wide; often benign)")
        elif value and row.get("severity") in ("data_loss", "error"):
            worse(VERDICT_DEGRADED)
            reasons.append(f"{name}[{idx}] = {value}")
        elif value:
            warnings.append(f"{name}[{idx}] = {value}")

    for row in _rows(parser_errors):
        if row.get("value"):
            worse(VERDICT_DEGRADED)
            reasons.append(f"{row.get('name')} = {row.get('value')}")

    for row in _rows(span):
        lead_in = row.get("lead_in_ns") or 0
        if lead_in >= _LEAD_IN_WARNING_NS:
            warnings.append(
                f"trace_bounds starts {lead_in / 1e9:.1f} s before the first "
                "scheduler record; use an explicit window for averages"
            )
        if not row.get("sched_slices"):
            warnings.append("no kernel:sched data")
    if scheduler.results is not None and not scheduler.results:
        warnings.append("no thread_state data")

    impact = {
        VERDICT_CLEAN: "No data loss detected.",
        VERDICT_DEGRADED: (
            "Some events were dropped or mismatched by the parser. Slice "
            "durations and flows near the errors may be wrong; prefer thread "
            "state and leaf-slice sums."
        ),
        VERDICT_TRUNCATED: (
            "A trace buffer overflowed. Slice totals, binder delays, and CPU "
            "time undercount, and the trace is not comparable to one without "
            "loss."
        ),
        VERDICT_UNUSABLE: (
            "The trace lacks the data needed for analysis. Fix the capture "
            "before drawing conclusions."
        ),
    }[verdict]

    return SectionResult(
        name="Trace Health Verdict",
        results=[
            {
                "verdict": verdict,
                "truncated": verdict == VERDICT_TRUNCATED,
                "reasons": "; ".join(reasons),
                "warnings": "; ".join(warnings),
            }
        ],
        note=impact,
    )


class TraceHealthPlugin(AnalyzePlugin):
    """Analysis plugin that reports trace data loss and parser errors."""

    name: str = "trace-health"
    description: str = (
        "Report trace data quality: buffer overflows, parser errors, unclosed "
        "slices, flow errors, category coverage, and event gaps, with a "
        "CLEAN/DEGRADED/TRUNCATED/UNUSABLE verdict"
    )

    def analyze(
        self,
        remaining_args: Sequence[str],
        trace_path: str,
        cache: bool = True,
    ) -> Sequence[SectionResult]:
        parser = PluginArgumentParser(
            prog=f"perf-analyze analyze --plugin {self.name}"
        )
        parser.add_argument(
            "--limit",
            type=int,
            default=20,
            help="Maximum rows for ranked sections (default: 20)",
        )
        parser.add_argument(
            "--gap-ms",
            type=float,
            default=100.0,
            help="Minimum silent time for an event gap (default: 100)",
        )
        parser.add_argument(
            "--require-categories",
            default="",
            help=(
                "Comma-separated categories the trace must contain, e.g. "
                "'starnix:binder,kernel:sched'. Missing ones make the trace "
                f"UNUSABLE. '{_ATRACE_CATEGORY}' and '{_ATRACE_CATEGORY}:*' "
                "match uncategorized (Android atrace) slices "
                f"and '{_SCHED_CATEGORY}' matches scheduler records."
            ),
        )
        parser.add_argument(
            "--start-ts",
            type=int,
            help="Window start (ns) for category coverage and event gaps",
        )
        parser.add_argument(
            "--end-ts",
            type=int,
            help="Window end (ns) for category coverage and event gaps",
        )
        args = parser.parse_args(remaining_args)

        if args.limit <= 0:
            raise PluginArgumentError("Limit must be a positive integer.")
        if args.gap_ms <= 0:
            raise PluginArgumentError("--gap-ms must be positive.")
        if (
            args.start_ts is not None
            and args.end_ts is not None
            and args.start_ts >= args.end_ts
        ):
            raise PluginArgumentError("--start-ts must be before --end-ts.")
        required = [
            c.strip() for c in args.require_categories.split(",") if c.strip()
        ]

        with PerfettoTraceProcessor(trace_path, cache=cache) as tp:
            db_objects = tp.get_tables()
            trace_loss = _analyze_trace_loss(tp, db_objects)
            buffers = _analyze_buffer_usage(tp, db_objects)
            parser_errors = _analyze_parser_errors(tp, db_objects)
            unclosed = _analyze_unclosed_slices(tp, db_objects, args.limit)
            coverage = _analyze_category_coverage(
                tp, db_objects, args.start_ts, args.end_ts
            )
            span = _analyze_trace_span(tp, db_objects)
            scheduler = _analyze_scheduler_coverage(tp, db_objects)
            gaps = _analyze_event_gaps(
                tp,
                db_objects,
                args.gap_ms,
                args.start_ts,
                args.end_ts,
                args.limit,
            )
        verdict = compute_verdict(
            trace_loss,
            parser_errors,
            coverage,
            span,
            scheduler,
            required,
        )
        return [
            verdict,
            trace_loss,
            buffers,
            parser_errors,
            unclosed,
            coverage,
            span,
            scheduler,
            gaps,
        ]
