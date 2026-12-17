# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import collections
import dataclasses
import errno
import fcntl
import gzip
import io
import json
import math
import os
import statistics
import sys
import types
import zlib
from collections.abc import Callable, Iterator, Mapping, Set
from typing import Any, BinaryIO, TextIO

import dataparse
import environment
import event
import selection

_SUMMARY_TOP_N_MAX_COUNT = 5
_SUMMARY_TOP_N_CUTOFF_SECONDS = 1.0
_LOCK_CONTENTION_ERRNOS = frozenset(
    {errno.EACCES, errno.EAGAIN, errno.EWOULDBLOCK}
)
_CATEGORY_CODE_MAP = types.MappingProxyType(
    {
        event.EventStatCategory.TESTING: "T",
        event.EventStatCategory.BUILDING: "B",
        event.EventStatCategory.PARSING: "P",
        event.EventStatCategory.SEARCHING: "S",
        event.EventStatCategory.OTHERS: "O",
    }
)


def _reject_non_finite_constant(constant: str) -> Any:
    raise ValueError(f"Invalid JSON numeric constant: {constant}")


def _finite_float(value: float) -> float | None:
    if isinstance(value, bool):
        return None
    try:
        as_float = float(value)
    except (OverflowError, TypeError, ValueError):
        return None
    return as_float if math.isfinite(as_float) else None


def _safe_nonneg_delta(end: float, start: float) -> float:
    if isinstance(end, bool) or isinstance(start, bool):
        return 0.0
    end_val = _finite_float(end)
    start_val = _finite_float(start)
    if end_val is None or start_val is None or end_val <= start_val:
        return 0.0
    delta = end_val - start_val
    return delta if math.isfinite(delta) else sys.float_info.max


class _OwnedGzipTextIO(io.TextIOWrapper):
    """Gzip text stream that closes its owned binary file descriptor on close()."""

    def __init__(self, gzip_file: gzip.GzipFile, raw_file: BinaryIO) -> None:
        super().__init__(gzip_file, encoding="utf-8")
        self._raw_file = raw_file

    def close(self) -> None:
        try:
            super().close()
        finally:
            self._raw_file.close()


def format_fallback_path(path: str, pid: int) -> str:
    """Inserts .<pid> before compression extensions so tools still recognize the file."""
    for ext in (".log.json.gz", ".json.gz", ".gz"):
        if path.endswith(ext):
            base = path[: -len(ext)]
            if os.path.basename(base):
                return f"{base}.{pid}{ext}"
            parent = os.path.dirname(base)
            fallback_name = f"fxtest.{pid}{ext}"
            return (
                os.path.join(parent, fallback_name) if parent else fallback_name
            )
    return f"{path}.{pid}"


def _open_locked_file(path: str) -> TextIO:
    """Attempts to open, exclusively lock, and truncate a single gzip log file.

    Raises:
        OSError: If opening, locking, or truncating fails. The file descriptor
            is guaranteed to be closed on failure.
    """
    parent_dir = os.path.dirname(path)
    if parent_dir:
        os.makedirs(parent_dir, exist_ok=True)

    # Open without O_TRUNC to avoid clobbering active writers before acquiring the lock.
    fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o644)
    raw_file: BinaryIO | None = None
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)

        # Acquired exclusive lock. Truncate to overwrite cleanly.
        os.ftruncate(fd, 0)
        os.lseek(fd, 0, os.SEEK_SET)

        raw_file = os.fdopen(fd, "wb")
        gzip_file = gzip.GzipFile(filename="", mode="wb", fileobj=raw_file)
        return _OwnedGzipTextIO(gzip_file, raw_file)
    except BaseException:
        if raw_file is not None:
            raw_file.close()
        else:
            os.close(fd)
        raise


def open_exclusive_log_file(desired_path: str) -> tuple[TextIO, str]:
    """Opens a log file for writing with an exclusive advisory lock.

    If nobody is writing to desired_path, it is exclusively locked and overwritten.
    If another process holds a write lock, appends the PID to the filename
    and opens that instead to avoid corrupting concurrent runs.

    Returns:
        A tuple of (writable_gzip_text_stream, actual_file_path).
    """
    try:
        return _open_locked_file(desired_path), desired_path
    except OSError as e:
        # Only fall back if the failure was due to lock contention from another process.
        # For other errors (e.g. disk full, bad directory permissions), re-raise immediately.
        if e.errno not in _LOCK_CONTENTION_ERRNOS:
            raise

        # Try once more with the PID-suffixed fallback path.
        # This call is deliberately not caught: if the fallback also fails,
        # we have exhausted our fallback options, so let the error propagate.
        fallback_path = format_fallback_path(desired_path, os.getpid())
        return _open_locked_file(fallback_path), fallback_path


async def writer(
    recorder: event.EventRecorder,
    out_stream: TextIO,
) -> None:
    """Asynchronously serialize events to the given stream.

    Args:
        recorder (event.EventRecorder): The source of events to
            drain. Continues until all events are written.
        out_stream (TextIO): Output text stream.
    """
    value: event.Event

    count = 0
    try:
        async for value in recorder.iter():
            try:
                json.dump(event.serialize_event(value), out_stream)
                out_stream.write("\n")
                count += 1
                if count >= 100:
                    out_stream.flush()
                    count = 0
            except TypeError as e:
                print(f"LOG ERROR: {e} {value}")
    finally:
        try:
            if isinstance(out_stream, _OwnedGzipTextIO):
                out_stream.close()
            else:
                out_stream.flush()
        except (ValueError, OSError):
            pass


@dataclasses.dataclass
class LogIterElement:
    # If set, this element provides the path of the log that was opened.
    log_path: str | None = None

    # If set, this element provides one event from the file.
    log_event: event.Event | None = None

    # If set, this element provides a warning message. Parsing should continue.
    warning: str | None = None

    # If set, this element provides a fatal error message. Parsing should stop.
    error: str | None = None


class LogSource:
    __static_key = object()

    def __init__(
        self,
        __static_key: Any,
        exec_env: environment.ExecutionEnvironment | None = None,
        stream: TextIO | None = None,
    ) -> None:
        assert (
            __static_key == self.__static_key
        ), "LogSource must be created by from_env() or from_stream()."
        assert (
            exec_env is None or stream is None
        ), "LogSource must be either an environment or stream."
        self._exec_env = exec_env
        self._stream = stream

    @classmethod
    def from_env(cls, exec_env: environment.ExecutionEnvironment) -> LogSource:
        return LogSource(cls.__static_key, exec_env=exec_env)

    @classmethod
    def from_stream(cls, stream: TextIO) -> LogSource:
        return LogSource(cls.__static_key, stream=stream)

    def read_log(
        self,
        event_filter: Callable[[dict[str, Any]], bool] | None = None,
        line_filter: Callable[[str], bool] | None = None,
    ) -> Iterator[LogIterElement]:
        stream = self._stream
        close_stream = False

        try:
            if stream is None and self._exec_env is not None:
                log_path = self._exec_env.get_most_recent_log()
                yield LogIterElement(log_path=log_path)
                stream = gzip.open(log_path, "rt", encoding="utf-8")
                close_stream = True

            assert stream is not None

            for line in stream:
                if not line.strip():
                    continue

                if line_filter is not None and not line_filter(line):
                    continue

                try:
                    json_contents = json.loads(
                        line, parse_constant=_reject_non_finite_constant
                    )
                except (json.JSONDecodeError, ValueError) as e:
                    yield LogIterElement(
                        warning=(
                            "Found invalid JSON data, skipping line and "
                            f"proceeding. ({e})"
                        )
                    )
                    continue

                if not isinstance(json_contents, dict):
                    yield LogIterElement(
                        warning=(
                            "Expected JSON object in log line, got "
                            f"{type(json_contents).__name__}; skipping line."
                        )
                    )
                    continue

                if event_filter is not None and not event_filter(json_contents):
                    continue

                try:
                    log_event = event.parse_event(json_contents)
                except (dataparse.DataParseError, ValueError) as e:
                    yield LogIterElement(
                        warning=f"Skipping malformed log event: {e}"
                    )
                    continue

                yield LogIterElement(log_event=log_event)
        except environment.EnvironmentError as e:
            yield LogIterElement(error=f"Failed to read log: {e}")
            return
        except gzip.BadGzipFile as e:
            yield LogIterElement(
                error=f"File does not appear to be a gzip file. ({e})"
            )
            return
        except (EOFError, zlib.error, UnicodeDecodeError) as e:
            yield LogIterElement(
                warning=f"File may be corrupt, skipping the rest and proceeding. ({e})",
            )
        except OSError as e:
            yield LogIterElement(error=f"Failed to read log: {e}")
            return
        finally:
            if close_stream and stream is not None:
                stream.close()


def pretty_print(
    log_source: LogSource,
) -> bool:
    suite_names: dict[event.Id, str] = {}
    command_to_suite: dict[event.Id, event.Id] = {}

    formatted_suite_events: collections.defaultdict[
        event.Id, list[str]
    ] = collections.defaultdict(list)

    time_base: float | None = None

    def format_time(e: event.Event) -> str:
        nonlocal time_base
        finite_ts = _finite_float(e.timestamp)
        ts_val = finite_ts if finite_ts is not None else 0.0
        if time_base is None:
            time_base = ts_val
        delta = ts_val - time_base
        ts = delta if math.isfinite(delta) and delta > 0.0 else 0.0
        seconds = math.floor(ts)
        millis = int(ts * 1e3 % 1e3) if ts < (1 << 53) else 0
        return f"{seconds:04}.{millis:03}"

    for element in log_source.read_log():
        if (e := element.log_event) is not None:
            if (
                e.id == event.GLOBAL_RUN_ID
                and (e.starting or time_base is None)
                and (finite_root_ts := _finite_float(e.timestamp)) is not None
            ):
                time_base = finite_root_ts
            if e.payload is None:
                continue
            if (
                ex := e.payload.test_suite_started
            ) is not None and e.id is not None:
                suite_names[e.id] = ex.name
                formatted_suite_events[e.id].append(
                    f"[{format_time(e)}] Starting suite {ex.name}"
                )
            if (
                (pid := e.parent) is not None
                and pid in suite_names
                and (command := e.payload.program_execution) is not None
                and e.id is not None
            ):
                command_to_suite[e.id] = pid
                args = " ".join((command.command, *command.flags))
                env = command.environment
                formatted_suite_events[pid].append(
                    f"[{format_time(e)}] Running command\n  Args: {args}\n   Env: {env}"
                )
            if e.id is not None and e.id in command_to_suite:
                if (output := e.payload.program_output) is not None:
                    formatted_suite_events[command_to_suite[e.id]].append(
                        f"[{format_time(e)}] {output.data}"
                    )
                if (termination := e.payload.program_termination) is not None:
                    formatted_suite_events[command_to_suite[e.id]].append(
                        f"[{format_time(e)}] Command terminated: {termination.return_code}"
                    )
            if (
                e.id is not None
                and e.id in suite_names
                and (outcome := e.payload.test_suite_ended) is not None
            ):
                formatted_suite_events[e.id].append(
                    f"[{format_time(e)}] Suite ended with status {outcome.status.value}"
                )
        elif (warning := element.warning) is not None:
            print(warning, file=sys.stderr)
        elif (error := element.error) is not None:
            print(error, file=sys.stderr)
            return False
    print(f"{len(suite_names)} tests were run")
    for suite_id in sorted(suite_names):
        name = suite_names[suite_id]
        print(f"\n[START {name}]")
        for line in formatted_suite_events[suite_id]:
            print(line.strip())
        print(f"[END {name}]\n")
    return True


def _clean_label(label: str) -> str:
    label = label.removeprefix("Running TestSuite ")
    label = label.removeprefix("fuchsia-pkg://fuchsia.com/")
    return label[:70]


def _to_micros(seconds: float) -> int:
    val = _finite_float(seconds)
    if val is None:
        return 0
    scaled = val * 1_000_000
    if not math.isfinite(scaled):
        return round(math.copysign(sys.float_info.max, val))
    return round(scaled)


@dataclasses.dataclass
class AbortedSpan:
    label: str
    elapsed_micros: int
    category: str


@dataclasses.dataclass
class TopNEvent:
    label: str
    duration: float
    category: event.EventStatCategory | None


@dataclasses.dataclass
class CategoryStats:
    sum: float
    count: int
    mean: float
    std: float


@dataclasses.dataclass
class ExecutionStats:
    top_n: list[TopNEvent]
    summary: dict[event.EventStatCategory, CategoryStats]
    was_aborted: bool = False
    total_elapsed_micros: int = 0
    aborted_span: AbortedSpan | None = None
    selection: str = ""

    def to_analytics_dict(self) -> dict[str, Any]:
        """Convert execution stats to a compact dictionary for analytics reporting.

        Short keys and codes are used to minimize payload size:

        Top-level keys:
            t: total_elapsed_micros - Total elapsed time in microseconds (int).
            a: was_aborted - 1 if execution was aborted, 0 if completed (int).
            ab: aborted_span - Dict with details of span active during abort, or None.
            top: top_n - List of top slowest operations (list[dict]).
            sum: summary - Aggregated metrics grouped by category code (dict[str, dict]).
            sel: selection - Canonical test selection string (str).

        Aborted span ('ab') keys:
            l: label - Cleaned label of the aborted operation (str).
            d: duration - Elapsed time before abort in microseconds (int).
            c: category - Category short code (e.g. "T", "B", "O") (str).

        Top operation ('top') item keys:
            l: label - Cleaned label of the operation (str).
            d: duration - Operation duration in microseconds (int).
            c: category - Category short code ("T", "B", "P", "S", "O") (str).

        Summary ('sum') category codes:
            T: Testing (EventStatCategory.TESTING)
            B: Building (EventStatCategory.BUILDING)
            P: Parsing (EventStatCategory.PARSING)
            S: Searching (EventStatCategory.SEARCHING)
            O: Others (EventStatCategory.OTHERS)

        Summary metric keys (under each category in 'sum'):
            s: sum - Total cumulative duration in microseconds (int).
            c: count - Number of events in this category (int).
            m: mean - Average event duration in microseconds (int).
            sd: std - Standard deviation of event durations in microseconds (int).

        Returns:
            Dictionary with short keys suitable for analytics serialization.
        """
        aborted_dict = None
        if self.aborted_span is not None:
            aborted_dict = {
                "l": _clean_label(self.aborted_span.label),  # label
                "d": self.aborted_span.elapsed_micros,  # elapsed duration (micros)
                "c": self.aborted_span.category,  # category code
            }

        return {
            "t": self.total_elapsed_micros,  # total elapsed microseconds
            "a": 1 if self.was_aborted else 0,  # was aborted flag (1 or 0)
            "ab": aborted_dict,  # aborted span details or None
            "top": [
                {
                    "l": _clean_label(item.label),  # label
                    "d": _to_micros(item.duration),  # duration (micros)
                    "c": _CATEGORY_CODE_MAP.get(
                        item.category, "O"
                    )  # category code
                    if item.category
                    else "O",
                }
                for item in self.top_n
            ],
            "sum": {
                _CATEGORY_CODE_MAP.get(cat, "O"): {  # category code key
                    "s": _to_micros(data.sum),  # sum of durations (micros)
                    "c": data.count,  # count of events
                    "m": _to_micros(data.mean),  # mean duration (micros)
                    "sd": _to_micros(data.std),  # standard deviation (micros)
                }
                for cat, data in self.summary.items()
            },
            "sel": self.selection,  # canonical selection string
        }


def format_selection_string(
    flags_dict: Mapping[str, Any] | None,
) -> str:
    """Reconstruct a canonical selection string from parsed flags.

    Args:
        flags_dict: Serialized flags dictionary from parse_flags event.

    Returns:
        Canonical selection string (capped at 1000 characters).
        Returns empty string if no selection was specified.
    """
    if flags_dict is None or not isinstance(flags_dict, Mapping):
        return ""

    raw_selection = flags_dict.get("selection")
    run_affected = bool(flags_dict.get("run_affected_tests", False))

    selection_parts: list[str] = []
    if (
        isinstance(raw_selection, list)
        and raw_selection
        and all(isinstance(s, str) for s in raw_selection)
    ):
        try:
            match_groups = selection._parse_selection_command_line(
                list(raw_selection)
            )
            selection_parts.extend(str(group) for group in match_groups)
        except (selection.SelectionError, ValueError, TypeError):
            selection_parts.extend(raw_selection)

    if run_affected:
        selection_parts.append("--run-affected-tests")

    return " ".join(selection_parts)[:1000]


def _format_top_n_event_label(payload: event.EventPayloadUnion | None) -> str:
    if payload is not None and payload.test_suite_started is not None:
        return f"Running TestSuite {payload.test_suite_started.name}"
    return str(payload)


def _find_root_span_ids(
    candidate_map: Mapping[event.Id, event.EventSpan],
) -> Set[event.Id]:
    """Return span IDs with no parent in candidate_map or lying on a parent cycle."""
    roots: set[event.Id] = set()
    visit_state: dict[event.Id, int] = {}
    for start_id in candidate_map:
        if start_id in visit_state:
            continue
        trail: list[event.Id] = []
        cur_id: event.Id | None = start_id
        while (
            cur_id is not None
            and cur_id in candidate_map
            and cur_id not in visit_state
        ):
            visit_state[cur_id] = 1
            trail.append(cur_id)
            cur_id = candidate_map[cur_id].start_event.parent
        if cur_id is None or cur_id not in candidate_map:
            roots.add(trail[-1])
        elif visit_state[cur_id] == 1:
            roots.update(trail[trail.index(cur_id) :])
        for node_id in trail:
            visit_state[node_id] = 2
    return frozenset(roots)


def compute_stats(log_source: LogSource) -> ExecutionStats:
    """Calculate and return statistics from the log source.

    This function processes the event stream to compute durations for various operations.
    It filters out container events (like groups) and child events whose parents are
    already accounted for to provide a meaningful summary of where time was spent.

    Args:
        log_source (LogSource): The source of log events to analyze.

    Returns:
        ExecutionStats: A dataclass containing top N events and summary stats.
    """
    event_dict: dict[event.Id, event.EventSpan] = {}
    global_start_time: float | None = None
    global_end_time: float | None = None
    last_event_time: float | None = None
    first_event_time: float | None = None
    aborted_suite_id: event.Id | None = None
    aborted_suite_time: float | None = None
    parsed_flags: Mapping[str, Any] | None = None

    # Fast-path: Only parse starting, ending, and parse_flags events, skipping
    # JSON decoding and dataclass deserialization for all other events
    # (such as program_output lines).
    for element in log_source.read_log(
        event_filter=lambda d: bool(
            d.get("starting")
            or d.get("ending")
            or (
                isinstance(d.get("payload"), dict)
                and "parse_flags" in d["payload"]
            )
        ),
        line_filter=lambda line: '"starting"' in line
        or '"ending"' in line
        or '"parse_flags"' in line,
    ):
        if element.log_event is None:
            continue
        payload = element.log_event.payload
        if payload is not None and payload.parse_flags is not None:
            parsed_flags = payload.parse_flags
        if element.log_event.id is None:
            continue

        event_id = element.log_event.id
        finite_ts = _finite_float(element.log_event.timestamp)
        if finite_ts is None:
            continue
        ts = finite_ts
        if first_event_time is None:
            first_event_time = ts
        last_event_time = (
            ts if last_event_time is None else max(last_event_time, ts)
        )

        if event_id == event.GLOBAL_RUN_ID:
            if element.log_event.starting:
                global_start_time = ts
            elif element.log_event.ending:
                global_end_time = ts
            continue

        if element.log_event.starting:
            event_dict[event_id] = event.EventSpan(
                start_time=ts,
                start_event=element.log_event,
            )
        elif element.log_event.ending and event_id in event_dict:
            if (
                payload is not None
                and payload.test_suite_ended is not None
                and payload.test_suite_ended.status
                == event.TestSuiteStatus.ABORTED
            ):
                aborted_suite_id = event_id
                aborted_suite_time = ts
            else:
                event_dict[event_id].duration = _safe_nonneg_delta(
                    ts, event_dict[event_id].start_time
                )

    # In-flight / open spans
    open_by_id = {
        event_id: span
        for event_id, span in event_dict.items()
        if span.duration is None
        and span.category != event.EventStatCategory.IGNORE
    }

    # Drop Ignore and incomplete events
    filtered_events = {
        event_id: span
        for event_id, span in event_dict.items()
        if span.duration is not None
        and span.category != event.EventStatCategory.IGNORE
    }

    # Drop children of existing parents (or children of open parents),
    # preserving top-level roots and spans on corrupt parent cycles.
    accounted_spans = filtered_events | open_by_id
    root_accounted_ids = _find_root_span_ids(accounted_spans)
    final_events = tuple(
        span
        for event_id, span in filtered_events.items()
        if event_id in root_accounted_ids
    )

    categorized_events: dict[
        event.EventStatCategory, list[event.EventSpan]
    ] = collections.defaultdict(list)
    for span in final_events:
        if span.category:
            categorized_events[span.category].append(span)

    filtered_and_sorted_events = sorted(
        (
            e
            for e in final_events
            if e.duration is not None
            and e.duration >= _SUMMARY_TOP_N_CUTOFF_SECONDS
        ),
        key=lambda x: x.duration or 0.0,
        reverse=True,
    )

    top_n_list: list[TopNEvent] = []
    for event_stat in filtered_and_sorted_events[:_SUMMARY_TOP_N_MAX_COUNT]:
        top_n_list.append(
            TopNEvent(
                label=_format_top_n_event_label(event_stat.start_event.payload),
                duration=event_stat.duration or 0.0,
                category=event_stat.category,
            )
        )

    summary_dict: dict[event.EventStatCategory, CategoryStats] = {}
    for category, events in categorized_events.items():
        durations = [x.duration for x in events if x.duration is not None]
        count = len(durations)
        if count == 0:
            continue
        raw_total = sum(durations)
        if math.isfinite(raw_total):
            total_duration = raw_total
            mean = total_duration / count
        else:
            total_duration = sys.float_info.max
            raw_mean = statistics.mean(durations)
            mean = raw_mean if math.isfinite(raw_mean) else sys.float_info.max
        if count > 1:
            try:
                raw_std = statistics.stdev(durations)
                std = raw_std if math.isfinite(raw_std) else sys.float_info.max
            except (OverflowError, ValueError, statistics.StatisticsError):
                std = 0.0
        else:
            std = 0.0

        summary_dict[category] = CategoryStats(
            sum=total_duration, count=count, mean=mean, std=std
        )

    # Identify aborted in-flight span
    root_open_ids = _find_root_span_ids(open_by_id)
    top_open_spans = tuple(
        span
        for event_id, span in open_by_id.items()
        if event_id in root_open_ids
    )

    fallback_end_time = last_event_time if last_event_time is not None else 0.0
    abort_timestamp = (
        aborted_suite_time
        if aborted_suite_time is not None
        else (
            global_end_time
            if global_end_time is not None
            else fallback_end_time
        )
    )

    aborted_span: AbortedSpan | None = None
    if top_open_spans:
        chosen_span = None
        if aborted_suite_id is not None and aborted_suite_id in event_dict:
            chosen_span = event_dict[aborted_suite_id]
        if chosen_span is None:
            chosen_span = max(
                top_open_spans,
                key=lambda s: _safe_nonneg_delta(abort_timestamp, s.start_time),
            )
        elapsed = _safe_nonneg_delta(abort_timestamp, chosen_span.start_time)
        cat_code = (
            _CATEGORY_CODE_MAP.get(chosen_span.category, "O")
            if chosen_span.category
            else "O"
        )
        aborted_span = AbortedSpan(
            label=_format_top_n_event_label(chosen_span.start_event.payload),
            elapsed_micros=_to_micros(elapsed),
            category=cat_code,
        )

    was_aborted = (
        aborted_span is not None
        or aborted_suite_id is not None
        or bool(open_by_id)
        or (global_start_time is not None and global_end_time is None)
    )

    if global_start_time is not None:
        end_t = (
            global_end_time
            if global_end_time is not None
            else fallback_end_time
        )
        total_elapsed_micros = _to_micros(
            _safe_nonneg_delta(end_t, global_start_time)
        )
    elif first_event_time is not None and last_event_time is not None:
        total_elapsed_micros = _to_micros(
            _safe_nonneg_delta(last_event_time, first_event_time)
        )
    else:
        total_elapsed_micros = 0

    return ExecutionStats(
        top_n=top_n_list,
        summary=summary_dict,
        was_aborted=was_aborted,
        total_elapsed_micros=total_elapsed_micros,
        aborted_span=aborted_span,
        selection=format_selection_string(parsed_flags),
    )
