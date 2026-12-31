# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""CPU utilization, wakeups, DVFS processing rates, and power triage plugin.

This plugin provides a 10,000-foot diagnostic view of system activity during an
idle trace, identifying timer thrashing, excessive wakeups, per-core utilization
and frequency scaling, async executor overhead, binder IPC chatter, and suspend/wake
lease blockers.
"""

from collections.abc import Sequence, Set

from plugins import (
    AnalyzePlugin,
    PluginArgumentError,
    PluginArgumentParser,
    SectionResult,
)
from tp_shell import PerfettoTraceProcessor


def _perform_analysis_query(
    name: str,
    tp: PerfettoTraceProcessor,
    query: str,
    required_tables: Set[str],
    db_objects: Set[str],
) -> SectionResult:
    if missing := required_tables - db_objects:
        return SectionResult(
            name=name,
            error=f"Required schema tables/views missing: {', '.join(sorted(missing))}",
        )
    try:
        results = tp.run_query(query)
        return SectionResult(
            name=name,
            results=results,
        )
    except Exception as e:
        return SectionResult(
            name=name,
            error=f"Query execution failed: {e}",
        )


def _analyze_restless_sleepers(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
    limit: int,
) -> SectionResult:
    """Analyzes thread wakeup counts and context switches (Restless Sleepers)."""
    required_tables = {"thread_state", "thread", "process"}
    query = f"""
    SELECT
      t.name AS thread_name,
      t.tid AS tid,
      p.name AS process_name,
      p.pid AS pid,
      COUNT(*) AS wakeup_count,
      ROUND(AVG(ts.dur) / 1e6, 3) AS avg_duration_ms
    FROM thread_state ts
    JOIN thread t USING(utid)
    LEFT JOIN process p USING(upid)
    WHERE ts.state = 'Running'
    GROUP BY utid
    ORDER BY wakeup_count DESC
    LIMIT {limit};
    """
    return _perform_analysis_query(
        "Restless Sleepers (Wakeup Counts)",
        tp,
        query,
        required_tables,
        db_objects,
    )


_CPU_MASK_RATE_PREFIX = "CpuMask:Rate:"


def _parse_cpu_mask_rate_track(track_name: str) -> int | None:
    """Parses the unsigned 64-bit CPU bitmask from a `CpuMask:Rate:<mask>` track name."""
    if not track_name.startswith(_CPU_MASK_RATE_PREFIX):
        return None
    suffix = track_name.removeprefix(_CPU_MASK_RATE_PREFIX)
    if not suffix.isascii() or not suffix.isdigit():
        return None
    mask = int(suffix)
    if mask <= 0 or mask >= (1 << 64):
        return None
    return mask


def _get_cpu_mask_rate_tracks(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
) -> list[tuple[int, int]]:
    """Returns `(cpu, track_id)` mappings expanded from `CpuMask:Rate:<mask>` tracks."""
    if {"counter", "process_counter_track", "process"} - db_objects:
        return []
    try:
        rows = tp.run_query(
            "SELECT pct.id AS track_id, pct.name AS name "
            "FROM process_counter_track pct "
            "JOIN process p USING (upid) "
            "WHERE p.name = 'kernel' AND pct.name LIKE 'CpuMask:Rate:%' "
            "ORDER BY pct.id ASC;"
        )
    except Exception:
        return []

    tracks: set[tuple[int, int]] = set()
    for row in rows:
        track_id = row["track_id"]
        mask = _parse_cpu_mask_rate_track(row["name"])
        if mask is None:
            continue
        while mask:
            lsb = mask & -mask
            cpu_idx = lsb.bit_length() - 1
            mask ^= lsb
            tracks.add((cpu_idx, track_id))
    return sorted(tracks)


def _has_power_counters(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
) -> bool:
    """Checks whether the trace database contains legacy per-CPU kernel:power counters."""
    if {"counter", "process_counter_track", "process"} - db_objects:
        return False
    try:
        rows = tp.run_query(
            "SELECT 1 FROM process_counter_track pct "
            "JOIN process p USING (upid) "
            "WHERE p.name = 'kernel' AND pct.name LIKE 'Rate:CPU:%' "
            "LIMIT 1;"
        )
        return len(rows) > 0
    except Exception:
        return False


def _analyze_core_utilization_from_counters(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
    cpu_mask_tracks: Sequence[tuple[int, int]] | None = None,
) -> SectionResult:
    """Analyzes per-core CPU utilization percentage weighted by DVFS processing rates.

    Reference: https://fuchsia.dev/fuchsia-src/development/tracing/advanced/recording-cpu-frequency
    Docs: //docs/development/tracing/advanced/recording-cpu-frequency.md

    In Fuchsia traces with the 'kernel:power' category, CPU frequency changes appear
    as per-domain 'CpuMask:Rate:M' counters (keyed by 64-bit CPU bitmask M) or
    legacy per-CPU 'Rate:CPU:N' counters under the 'kernel' process. The values
    are on a normalized scale (1000 = 100% max frequency). Legacy 'Rate:CPU:N'
    tracks are only used for CPUs not covered by any 'CpuMask:Rate:M' track.

    `avg_rate_pct` is the rate time-averaged from the CPU's first rate sample
    to the trace end, idle time included. `active_rate_pct` is the rate
    averaged over the time the CPU ran non-idle threads. `effective_load_pct`
    weights each running interval by the rate at that moment, divided by the
    trace duration. Running time before a CPU's first rate sample counts at
    that first rate.
    """
    required_tables = {
        "trace_bounds",
        "thread_state",
        "thread",
        "process",
        "counter",
        "process_counter_track",
    }
    if cpu_mask_tracks:
        values_sql = ", ".join(
            f"({int(cpu)}, {int(track_id)})"
            for cpu, track_id in cpu_mask_tracks
        )
        cpu_mask_cte = (
            f"cpu_mask_tracks(cpu, track_id) AS (VALUES {values_sql})"
        )
    else:
        cpu_mask_cte = (
            "cpu_mask_tracks(cpu, track_id) AS (SELECT NULL, NULL WHERE 0)"
        )
    query = f"""
    INCLUDE PERFETTO MODULE intervals.intersect;

    CREATE OR REPLACE PERFETTO TABLE _pa_cpu_running AS
    SELECT
      ts.id,
      ts.ts,
      ts.dur,
      ts.cpu
    FROM thread_state ts
    JOIN thread t USING (utid)
    LEFT JOIN process p USING (upid)
    WHERE ts.state = 'Running'
      AND ts.cpu IS NOT NULL
      AND ts.dur > 0
      AND (p.name IS NULL OR p.name != 'idle')
      AND (t.name IS NULL OR t.name != 'idle');

    CREATE OR REPLACE PERFETTO TABLE _pa_cpu_rate_steps AS
    WITH {cpu_mask_cte},
    rate_tracks AS (
      SELECT cpu, track_id FROM cpu_mask_tracks
      UNION ALL
      SELECT
        CAST(SUBSTR(pct.name, 10) AS INT) AS cpu,
        pct.id AS track_id
      FROM process_counter_track pct
      JOIN process p USING (upid)
      WHERE p.name = 'kernel'
        AND pct.name LIKE 'Rate:CPU:%'
        AND NOT EXISTS (
          SELECT 1 FROM cpu_mask_tracks cmt
          WHERE cmt.cpu = CAST(SUBSTR(pct.name, 10) AS INT)
        )
    ),
    kernel_rate_raw AS (
      SELECT
        rt.cpu,
        c.ts,
        c.value AS rate_val,
        (LEAD(c.ts, 1, (SELECT end_ts FROM trace_bounds)) OVER (
          PARTITION BY rt.cpu ORDER BY c.ts, c.id ASC
        ) - c.ts) AS step_dur
      FROM rate_tracks rt
      JOIN counter c ON c.track_id = rt.track_id
      WHERE rt.cpu IS NOT NULL
    ),
    steps AS (
      SELECT cpu, ts, step_dur AS dur, rate_val
      FROM kernel_rate_raw
      WHERE step_dur > 0
    )
    SELECT
      ROW_NUMBER() OVER (ORDER BY cpu, ts) AS id,
      cpu,
      ts,
      dur,
      rate_val
    FROM steps;

    -- Running time before the first rate sample counts at the first rate, so
    -- each CPU's first step extends back to the trace start.
    CREATE OR REPLACE PERFETTO TABLE _pa_cpu_rate_spans AS
    WITH clamped AS (
      SELECT
        id,
        cpu,
        ts + dur AS end_ts,
        rate_val,
        CASE
          WHEN ts = MIN(ts) OVER (PARTITION BY cpu)
            THEN (SELECT start_ts FROM trace_bounds)
          ELSE ts
        END AS ts
      FROM _pa_cpu_rate_steps
    )
    SELECT id, cpu, ts, end_ts - ts AS dur, rate_val
    FROM clamped;

    WITH trace_window AS (
      SELECT (end_ts - start_ts) AS total_dur FROM trace_bounds
    ),
    core_util AS (
      SELECT cpu, SUM(dur) AS running_dur
      FROM _pa_cpu_running
      GROUP BY cpu
    ),
    core_rate AS (
      SELECT
        cpu,
        ROUND(SUM(rate_val * dur) / CAST(SUM(dur) AS DOUBLE) / 10.0, 1) AS avg_rate_pct,
        ROUND(MIN(rate_val) / 10.0, 1) AS min_rate_pct,
        ROUND(MAX(rate_val) / 10.0, 1) AS max_rate_pct
      FROM _pa_cpu_rate_steps
      GROUP BY cpu
    ),
    busy_rate AS (
      SELECT
        ii.cpu,
        SUM(ii.dur) AS rated_running_dur,
        SUM(ii.dur * rs.rate_val) AS rate_weighted_running_dur
      FROM _interval_intersect!((_pa_cpu_running, _pa_cpu_rate_spans), (cpu)) ii
      JOIN _pa_cpu_rate_spans rs ON rs.id = ii.id_1
      WHERE ii.dur > 0
      GROUP BY ii.cpu
    )
    SELECT
      u.cpu,
      ROUND(u.running_dur / 1e6, 2) AS running_ms,
      ROUND((CAST(u.running_dur AS DOUBLE) / (SELECT total_dur FROM trace_window)) * 100.0, 2) AS running_pct,
      r.avg_rate_pct,
      ROUND(b.rate_weighted_running_dur / CAST(b.rated_running_dur AS DOUBLE) / 10.0, 1) AS active_rate_pct,
      r.min_rate_pct,
      r.max_rate_pct,
      ROUND(
        COALESCE(
          b.rate_weighted_running_dur / 1000.0,
          CAST(u.running_dur AS DOUBLE)
        ) / (SELECT total_dur FROM trace_window) * 100.0,
        2
      ) AS effective_load_pct
    FROM core_util u
    LEFT JOIN core_rate r USING (cpu)
    LEFT JOIN busy_rate b USING (cpu)
    ORDER BY u.cpu;
    """
    return _perform_analysis_query(
        "Per-Core Utilization & Processing Rate",
        tp,
        query,
        required_tables,
        db_objects,
    )


def _analyze_core_utilization_from_average(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
) -> SectionResult:
    """Analyzes per-core CPU utilization percentage over the trace window without DVFS rates."""
    required_tables = {"trace_bounds", "thread_state", "thread", "process"}
    query = """
    WITH trace_window AS (
      SELECT (end_ts - start_ts) AS total_dur FROM trace_bounds
    )
    SELECT
      ts.cpu,
      ROUND(SUM(ts.dur) / 1e6, 2) AS running_ms,
      ROUND((CAST(SUM(ts.dur) AS DOUBLE) / (SELECT total_dur FROM trace_window)) * 100.0, 2) AS running_pct,
      NULL AS avg_rate_pct,
      NULL AS active_rate_pct,
      NULL AS min_rate_pct,
      NULL AS max_rate_pct,
      ROUND((CAST(SUM(ts.dur) AS DOUBLE) / (SELECT total_dur FROM trace_window)) * 100.0, 2) AS effective_load_pct
    FROM thread_state ts
    JOIN thread t USING (utid)
    LEFT JOIN process p USING (upid)
    WHERE ts.state = 'Running'
      AND ts.cpu IS NOT NULL
      AND (p.name IS NULL OR p.name != 'idle')
      AND (t.name IS NULL OR t.name != 'idle')
    GROUP BY ts.cpu
    ORDER BY ts.cpu;
    """
    return _perform_analysis_query(
        "Per-Core Utilization & Processing Rate",
        tp,
        query,
        required_tables,
        db_objects,
    )


def _analyze_core_utilization_and_rate(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
) -> SectionResult:
    """Analyzes per-core CPU utilization percentage and DVFS processing rates.

    Reference: https://fuchsia.dev/fuchsia-src/development/tracing/advanced/recording-cpu-frequency
    Docs: //docs/development/tracing/advanced/recording-cpu-frequency.md

    In Fuchsia traces with the 'kernel:power' category, CPU frequency changes appear
    as per-domain 'CpuMask:Rate:M' counters (keyed by 64-bit CPU bitmask M) or
    legacy per-CPU 'Rate:CPU:N' counters under the 'kernel' process. The values
    are on a normalized scale (1000 = 100% max frequency).
    """
    if cpu_mask_tracks := _get_cpu_mask_rate_tracks(tp, db_objects):
        return _analyze_core_utilization_from_counters(
            tp, db_objects, cpu_mask_tracks=cpu_mask_tracks
        )
    if _has_power_counters(tp, db_objects):
        return _analyze_core_utilization_from_counters(tp, db_objects)
    return _analyze_core_utilization_from_average(tp, db_objects)


def _analyze_usual_suspects(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
    limit: int,
) -> SectionResult:
    """Analyzes top CPU runtime consumers across all threads."""
    required_tables = {"thread_state", "thread", "process"}
    query = f"""
    SELECT
      t.name AS thread_name,
      t.tid AS tid,
      p.name AS process_name,
      p.pid AS pid,
      ROUND(SUM(ts.dur) / 1e6, 2) AS total_cpu_ms
    FROM thread_state ts
    JOIN thread t USING(utid)
    LEFT JOIN process p USING(upid)
    WHERE ts.state = 'Running'
    GROUP BY utid
    ORDER BY total_cpu_ms DESC
    LIMIT {limit};
    """
    return _perform_analysis_query(
        "Top CPU Consumers (Usual Suspects)",
        tp,
        query,
        required_tables,
        db_objects,
    )


def _analyze_executor_overhead(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
    limit: int,
) -> SectionResult:
    """Analyzes Fuchsia async executor and futures management overhead."""
    required_tables = {"slice", "thread_track", "thread"}
    query = f"""
    SELECT
      t.name AS thread_name,
      t.tid AS tid,
      COUNT(*) AS slice_count,
      ROUND(SUM(s.dur) / 1e6, 2) AS total_duration_ms
    FROM slice s
    JOIN thread_track tr ON s.track_id = tr.id
    JOIN thread t USING(utid)
    WHERE s.name LIKE '%executor%' OR s.name LIKE '%fuchsia_async%'
    GROUP BY utid, t.name, t.tid
    ORDER BY total_duration_ms DESC
    LIMIT {limit};
    """
    return _perform_analysis_query(
        "Fuchsia Async Executor Overhead",
        tp,
        query,
        required_tables,
        db_objects,
    )


def _analyze_binder_overhead(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
    limit: int,
) -> SectionResult:
    """Analyzes Starnix/Android Binder IPC transaction volume and latencies.

    Starnix binderfs ('starnix:binder') records each transaction as a flow chain between
    zero-duration instants: `enqueue_transaction` on the client, `dequeue_transaction` and
    `enqueue_reply` on the server, and `dequeue_reply` back on the client. A two-way
    transaction counts here with its round trip, from `enqueue_transaction` to
    `dequeue_reply`, attributed to the client thread; `enqueue_oneway` instants count as
    oneway transactions with no duration. Linux traces use the ftrace `binder transaction`
    and `binder reply` slices instead.
    """
    required_tables = {"slice", "thread_track", "thread", "process", "flow"}
    query = f"""
    WITH calls AS (
      SELECT tt.utid AS utid, (c.ts - e.ts) AS dur, 0 AS oneway
      FROM slice e
      JOIN thread_track tt ON e.track_id = tt.id
      JOIN flow f1 ON f1.slice_out = e.id
      JOIN slice d ON d.id = f1.slice_in AND d.name = 'dequeue_transaction'
      JOIN flow f2 ON f2.slice_out = d.id
      JOIN slice r ON r.id = f2.slice_in AND r.name = 'enqueue_reply'
      JOIN flow f3 ON f3.slice_out = r.id
      JOIN slice c ON c.id = f3.slice_in AND c.name = 'dequeue_reply'
      WHERE e.category = 'starnix:binder' AND e.name = 'enqueue_transaction'
      UNION ALL
      SELECT tt.utid, 0, 1
      FROM slice e
      JOIN thread_track tt ON e.track_id = tt.id
      WHERE e.category = 'starnix:binder' AND e.name = 'enqueue_oneway'
      UNION ALL
      SELECT tt.utid, s.dur, 0
      FROM slice s
      JOIN thread_track tt ON s.track_id = tt.id
      WHERE s.name LIKE 'binder transaction%' OR s.name LIKE 'binder reply%'
    )
    SELECT
      t.name AS thread_name,
      t.tid AS tid,
      p.name AS process_name,
      p.pid AS pid,
      SUM(calls.oneway = 0) AS transaction_count,
      SUM(calls.oneway) AS oneway_count,
      ROUND(COALESCE(SUM(calls.dur) / 1e6, 0.0), 2) AS total_duration_ms,
      ROUND(COALESCE(MAX(calls.dur) / 1e6, 0.0), 2) AS max_duration_ms
    FROM calls
    JOIN thread t USING (utid)
    LEFT JOIN process p USING (upid)
    GROUP BY calls.utid, t.name, t.tid, p.name, p.pid
    ORDER BY total_duration_ms DESC, transaction_count + oneway_count DESC
    LIMIT {limit};
    """
    return _perform_analysis_query(
        "Binder IPC Breakdown",
        tp,
        query,
        required_tables,
        db_objects,
    )


def _analyze_suspend_wake_leases(
    tp: PerfettoTraceProcessor,
    db_objects: Set[str],
    limit: int,
) -> SectionResult:
    """Analyzes System Activity Governor (SAG) suspend attempts and wake lease events."""
    required_tables = {"slice", "thread_track", "thread", "process"}
    query = f"""
    SELECT
      s.name AS event_name,
      t.name AS thread_name,
      p.name AS process_name,
      COUNT(*) AS occurrences,
      ROUND(COALESCE(SUM(s.dur) / 1e6, 0.0), 2) AS total_duration_ms,
      ROUND(COALESCE(MAX(s.dur) / 1e6, 0.0), 2) AS max_duration_ms
    FROM slice s
    LEFT JOIN thread_track tr ON s.track_id = tr.id
    LEFT JOIN thread t ON tr.utid = t.utid
    LEFT JOIN process p ON t.upid = p.upid
    WHERE s.name LIKE '%wake_lease%' OR s.name LIKE '%suspend%'
    GROUP BY s.name, t.name, p.name
    ORDER BY occurrences DESC
    LIMIT {limit};
    """
    return _perform_analysis_query(
        "Suspend and Wake Lease Tracking",
        tp,
        query,
        required_tables,
        db_objects,
    )


class CpuPlugin(AnalyzePlugin):
    """Analysis plugin for CPU utilization, wakeups, DVFS rates, and idle power diagnostics."""

    name: str = "cpu"
    description: str = (
        "Analyze CPU utilization, wakeups, processing rates, executor overhead, "
        "binder IPC, and suspend/wake leases (optimized for idle/power triage)"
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
            default=15,
            help="Maximum number of rows to return for ranked queries (default: 15)",
        )
        args = parser.parse_args(remaining_args)

        if args.limit <= 0:
            raise PluginArgumentError("Limit must be a positive integer.")

        with PerfettoTraceProcessor(trace_path, cache=cache) as tp:
            db_objects = tp.get_tables()
            return [
                _analyze_restless_sleepers(tp, db_objects, args.limit),
                _analyze_core_utilization_and_rate(tp, db_objects),
                _analyze_usual_suspects(tp, db_objects, args.limit),
                _analyze_executor_overhead(tp, db_objects, args.limit),
                _analyze_binder_overhead(tp, db_objects, args.limit),
                _analyze_suspend_wake_leases(tp, db_objects, args.limit),
            ]
