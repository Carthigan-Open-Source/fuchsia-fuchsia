# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import contextlib
import dataclasses
import fcntl
import gc
import gzip
import io
import json
import math
import os
import sys
import tempfile
import unittest
import warnings
from collections.abc import Callable, Generator, Mapping
from typing import Any
from unittest import mock

import environment
import event
import log
from parameterized import parameterized


def _is_build_targets_event(d: dict[str, Any]) -> bool:
    return (
        isinstance(d.get("payload"), dict) and "build_targets" in d["payload"]
    )


def _has_build_targets_line(line: str) -> bool:
    return '"build_targets"' in line


class TestLogOutput(unittest.IsolatedAsyncioTestCase):
    async def _write_test_logs(self) -> io.StringIO:
        """Write out test logs to an in-memory buffer."""
        recorder = event.EventRecorder()
        output = io.StringIO()
        log_task = asyncio.create_task(log.writer(recorder, output))
        recorder.emit_init()
        build_id = recorder.emit_build_start(["//test"])
        recorder.emit_end(id=build_id)
        recorder.emit_info_message("Done testing")
        recorder.emit_end()

        await log_task
        return output

    async def test_logs_json(self) -> None:
        """Test that logs are properly serialized to JSON."""
        output = await self._write_test_logs()

        events = [
            event.parse_event(json.loads(line))
            for line in output.getvalue().splitlines()
        ]

        self.assertEqual(len(events), 5)
        payloads = [e.payload for e in events if e.payload is not None]
        self.assertEqual(len(payloads), 3)
        self.assertIsNotNone(payloads[0].start_timestamp)
        self.assertEqual(payloads[1].build_targets, ["//test"])
        self.assertEqual(
            payloads[2].user_message,
            event.Message("Done testing", event.MessageLevel.INFO),
        )

    async def test_gzip_writer_buffers_flushes_and_flushes_on_exit(
        self,
    ) -> None:
        """Test that log.writer buffers per-line flushes and flushes on exit."""
        recorder = event.EventRecorder()
        mock_stream = mock.create_autospec(
            io.StringIO, instance=True, spec_set=True
        )
        five_lines_written = asyncio.Event()
        newline_count = 0

        def record_write(chunk: str) -> int:
            nonlocal newline_count
            if chunk == "\n":
                newline_count += 1
                if newline_count >= 5:
                    five_lines_written.set()
            return len(chunk)

        mock_stream.write.side_effect = record_write

        log_task = asyncio.create_task(log.writer(recorder, mock_stream))
        for _ in range(5):
            recorder.emit_init()
        await asyncio.wait_for(five_lines_written.wait(), timeout=2.0)
        # With per-line flushing, call_count would be 5. With buffering it is < 5.
        self.assertLess(mock_stream.flush.call_count, 5)

        recorder.emit_end()
        await log_task
        # On stream end, flush must have been called at least once.
        self.assertGreaterEqual(mock_stream.flush.call_count, 1)

    async def test_gzip_writer_flushes_on_task_cancellation(self) -> None:
        """Test that log.writer flushes buffered events even when cancelled."""
        recorder = event.EventRecorder()
        mock_stream = mock.create_autospec(
            io.StringIO, instance=True, spec_set=True
        )
        first_line_written = asyncio.Event()

        def record_write(chunk: str) -> int:
            if chunk == "\n":
                first_line_written.set()
            return len(chunk)

        mock_stream.write.side_effect = record_write

        log_task = asyncio.create_task(log.writer(recorder, mock_stream))
        recorder.emit_init()
        await asyncio.wait_for(first_line_written.wait(), timeout=2.0)
        mock_stream.flush.reset_mock()

        log_task.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await log_task

        mock_stream.flush.assert_called_once()

    async def test_pretty_print(self) -> None:
        output = await self._write_test_logs()
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            self.assertTrue(log.pretty_print(log.LogSource.from_stream(output)))
        self.assertEqual(stdout.getvalue(), "0 tests were run\n")

    async def test_pretty_print_without_root_event(self) -> None:
        """Test pretty_print when root event 0 is missing."""
        output = io.StringIO()
        recorder = event.EventRecorder()
        log_task = asyncio.create_task(log.writer(recorder, output))
        suite_id = recorder.emit_test_suite_started("my_suite", False)
        recorder.emit_test_suite_ended(
            suite_id, event.TestSuiteStatus.PASSED, None
        )
        recorder.emit_end()
        await log_task

        output.seek(0)
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            self.assertTrue(log.pretty_print(log.LogSource.from_stream(output)))
        self.assertIn("1 tests were run", stdout.getvalue())

    async def test_pretty_print_handles_zero_ids_and_preserves_time_base(
        self,
    ) -> None:
        """Verify pretty_print handles Id(0) suites/parents without truthiness drops."""
        lines = [
            json.dumps(
                {
                    "id": 0,
                    "timestamp": 10.0,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "zero_id_suite",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 0,
                    "timestamp": 50.0,
                    "payload": {"artifact_directory_path": ""},
                }
            ),
            json.dumps(
                {
                    "id": 1,
                    "parent": 0,
                    "timestamp": 11.5,
                    "starting": True,
                    "payload": {
                        "program_execution": {
                            "command": "/bin/test_bin",
                            "flags": ["--flag"],
                            "environment": {},
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 1,
                    "timestamp": 12.0,
                    "payload": {
                        "program_output": {
                            "data": "zero-parent-output\n",
                            "stream": "STDOUT",
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 1,
                    "timestamp": 12.5,
                    "ending": True,
                    "payload": {"program_termination": {"return_code": 0}},
                }
            ),
            json.dumps(
                {
                    "id": 0,
                    "timestamp": 13.0,
                    "ending": True,
                    "payload": {"test_suite_ended": {"status": "PASSED"}},
                }
            ),
        ]
        stream = io.StringIO("\n".join(lines) + "\n")
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            ok = log.pretty_print(log.LogSource.from_stream(stream))
        self.assertTrue(ok)
        rendered = stdout.getvalue()
        self.assertIn("1 tests were run", rendered)
        self.assertIn("[START zero_id_suite]", rendered)
        self.assertIn("[0001.500] Running command", rendered)
        self.assertIn("zero-parent-output", rendered)
        self.assertIn("[0003.000] Suite ended with status PASSED", rendered)

    def test_pretty_print_extreme_timestamps_and_millisecond_precision(
        self,
    ) -> None:
        """Verify pretty_print handles extreme/huge-int timestamps and exact <2**53 vs >=2**53 ms formatting."""
        lines = [
            json.dumps({"id": 0, "timestamp": 0.0, "starting": True}),
            json.dumps(
                {
                    "id": 1,
                    "timestamp": 2.005,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "ms_suite",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 1,
                    "timestamp": float(1 << 53),
                    "ending": True,
                    "payload": {"test_suite_ended": {"status": "PASSED"}},
                }
            ),
            json.dumps(
                {
                    "id": 2,
                    "timestamp": 1e305,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "ulp_suite",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 2,
                    "timestamp": 1e308,
                    "ending": True,
                    "payload": {"test_suite_ended": {"status": "PASSED"}},
                }
            ),
            json.dumps(
                {
                    "id": 3,
                    "timestamp": 10**400,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "huge_int_suite",
                            "hermetic": True,
                        }
                    },
                }
            ),
        ]
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            self.assertTrue(
                log.pretty_print(
                    log.LogSource.from_stream(io.StringIO("\n".join(lines)))
                )
            )
        rendered = stdout.getvalue()
        self.assertIn("[0002.005] Starting suite ms_suite", rendered)
        self.assertIn(
            f"[{1 << 53}.000] Suite ended with status PASSED", rendered
        )
        self.assertIn(
            f"[{math.floor(1e305)}.000] Starting suite ulp_suite", rendered
        )
        self.assertIn(
            f"[{math.floor(1e308)}.000] Suite ended with status PASSED",
            rendered,
        )
        self.assertIn("[0000.000] Starting suite huge_int_suite", rendered)

        overflow_delta_lines = [
            json.dumps({"id": 0, "timestamp": -1e308, "starting": True}),
            json.dumps(
                {
                    "id": 1,
                    "timestamp": 1e308,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "delta_inf_suite",
                            "hermetic": True,
                        }
                    },
                }
            ),
        ]
        overflow_stdout = io.StringIO()
        with contextlib.redirect_stdout(overflow_stdout):
            self.assertTrue(
                log.pretty_print(
                    log.LogSource.from_stream(
                        io.StringIO("\n".join(overflow_delta_lines))
                    )
                )
            )
        self.assertIn(
            "[0000.000] Starting suite delta_inf_suite",
            overflow_stdout.getvalue(),
        )

        huge_root_lines = [
            json.dumps({"id": 0, "timestamp": 10**400, "starting": True}),
            json.dumps(
                {
                    "id": 1,
                    "timestamp": 2.5,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "after_huge_root",
                            "hermetic": True,
                        }
                    },
                }
            ),
        ]
        huge_root_stdout = io.StringIO()
        with contextlib.redirect_stdout(huge_root_stdout):
            self.assertTrue(
                log.pretty_print(
                    log.LogSource.from_stream(
                        io.StringIO("\n".join(huge_root_lines))
                    )
                )
            )
        self.assertIn(
            "[0000.000] Starting suite after_huge_root",
            huge_root_stdout.getvalue(),
        )

    @parameterized.expand(
        [
            (
                "event_filter",
                _is_build_targets_event,
                None,
            ),
            (
                "line_filter",
                None,
                _has_build_targets_line,
            ),
        ]
    )
    async def test_read_log_filters(
        self,
        _name: str,
        event_filter: Callable[[dict[str, Any]], bool] | None,
        line_filter: Callable[[str], bool] | None,
    ) -> None:
        """Test that read_log respects event_filter and line_filter."""
        output = await self._write_test_logs()
        output.seek(0)
        source = log.LogSource.from_stream(output)
        elements = list(
            source.read_log(
                event_filter=event_filter,
                line_filter=line_filter,
            )
        )
        self.assertEqual(len(elements), 1)
        log_event = elements[0].log_event
        self.assertIsNotNone(log_event)
        assert log_event is not None
        payload = log_event.payload
        self.assertIsNotNone(payload)
        assert payload is not None
        self.assertEqual(payload.build_targets, ["//test"])

    def test_read_log_corrupt_and_schema_error_resilience(self) -> None:
        """Verify read_log yields warnings/errors instead of raising on corrupt logs."""
        raw_lines = [
            "   \n",
            json.dumps({"id": 0, "timestamp": 1.0, "starting": True}),
            "{invalid json line",
            '{"id": 9, "timestamp": NaN}',
            "123",
            '["not", "a", "dict"]',
            json.dumps(
                {
                    "id": 1,
                    "timestamp": 1.1,
                    "payload": {
                        "user_message": {
                            "value": "hi",
                            "level": "INVALID_ENUM_LEVEL",
                        }
                    },
                }
            ),
            json.dumps({"id": 2, "timestamp": 1.2, "payload": {}}),
            json.dumps(
                {
                    "id": 3,
                    "timestamp": 1.3,
                    "payload": {
                        "start_timestamp": 1.0,
                        "build_targets": ["//a"],
                    },
                }
            ),
            json.dumps({"id": 0, "timestamp": 2.0, "ending": True}),
        ]
        stream = io.StringIO("\n".join(raw_lines) + "\n")
        # Pass an event_filter calling d.get(...) to ensure non-dict JSON lines
        # are rejected BEFORE invoking event_filter.
        elements = list(
            log.LogSource.from_stream(stream).read_log(
                event_filter=lambda d: d.get("id") is not None
            )
        )
        parsed_events = [
            el.log_event for el in elements if el.log_event is not None
        ]
        warnings_list = [
            el.warning for el in elements if el.warning is not None
        ]
        errors_list = [el.error for el in elements if el.error is not None]
        self.assertEqual(len(parsed_events), 2)
        self.assertEqual(len(warnings_list), 7)
        self.assertSequenceEqual(errors_list, ())

        with tempfile.TemporaryDirectory() as td:
            # 1. Plain non-gzip file must hit BadGzipFile BEFORE OSError.
            plain_path = os.path.join(td, "plain.log.json.gz")
            with open(plain_path, "w", encoding="utf-8") as f:
                f.write("not a gzip stream\n")
            env_plain = environment.ExecutionEnvironment(
                fuchsia_dir=td,
                out_dir=td,
                log_file=plain_path,
                test_json_file=td,
                disabled_ctf_tests_file="",
            )
            plain_els = list(log.LogSource.from_env(env_plain).read_log())
            self.assertTrue(
                any(
                    el.error is not None
                    and "File does not appear to be a gzip file" in el.error
                    for el in plain_els
                )
            )

            # 2. Truncated gzip file yields valid prefix + corrupt warning.
            trunc_path = os.path.join(td, "trunc.log.json.gz")
            valid_gz = gzip.compress(
                (
                    json.dumps({"id": 0, "timestamp": 1.0, "starting": True})
                    + "\n"
                ).encode("utf-8")
            )
            with open(trunc_path, "wb") as bf:
                bf.write(valid_gz[:-4])
            env_trunc = dataclasses.replace(env_plain, log_file=trunc_path)
            trunc_els = list(log.LogSource.from_env(env_trunc).read_log())
            self.assertTrue(any(el.warning is not None for el in trunc_els))

            # 3. Invalid UTF-8 bytes inside valid gzip yields warning without traceback.
            bad_utf8_path = os.path.join(td, "bad_utf8.log.json.gz")
            with open(bad_utf8_path, "wb") as bf:
                bf.write(gzip.compress(b"\xff\xfe\xfd\n"))
            env_utf8 = dataclasses.replace(env_plain, log_file=bad_utf8_path)
            utf8_els = list(log.LogSource.from_env(env_utf8).read_log())
            self.assertTrue(
                any(
                    el.warning is not None
                    and "File may be corrupt" in el.warning
                    for el in utf8_els
                )
            )

            # 4. Unreadable / missing file yields OSError/EnvironmentError element cleanly.
            missing_env = dataclasses.replace(
                env_plain, log_file=os.path.join(td, "missing.log.json.gz")
            )
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                self.assertFalse(
                    log.pretty_print(log.LogSource.from_env(missing_env))
                )
            self.assertIn("Failed to read log", stderr.getvalue())


class TestPreviousStats(unittest.IsolatedAsyncioTestCase):
    async def _write_test_logs(self) -> io.StringIO:
        """Write out test logs with a deterministic clock without touching asyncio's clock."""
        output = io.StringIO()
        fake_now = 1000.0
        recorder = event.EventRecorder()
        recorder._monotonic_time_start = fake_now

        with mock.patch.object(
            recorder,
            "_get_timestamp",
            autospec=True,
            side_effect=lambda: fake_now,
        ):
            log_task = asyncio.create_task(log.writer(recorder, output))
            recorder.emit_init()

            id_a = recorder.emit_event_group("Group A")
            id_b = recorder.emit_program_start("prog_b", [], parent=id_a)
            recorder.emit_program_termination(id_b, 0)
            id_c = recorder.emit_program_start(
                "/out/default/host-tools/dldist",
                ["--needle", "foo"],
                parent=id_a,
            )
            recorder.emit_program_termination(id_c, 0)
            recorder.emit_end(id=id_a)

            id_d = recorder.emit_build_start(["//build_target_123"])
            fake_now += 3.0
            id_e = recorder.emit_program_start("prog_e", [], parent=id_d)
            fake_now += 1.0
            recorder.emit_program_termination(id_e, 0)
            recorder.emit_end(id=id_d)

            id_f = recorder.emit_test_group(1)
            id_g = recorder.emit_test_suite_started(
                "suite_g", False, parent=id_f
            )
            id_h = recorder.emit_program_start("prog_h", [], parent=id_g)
            fake_now += 2.0
            recorder.emit_program_termination(id_h, 0)
            recorder.emit_test_suite_ended(
                id_g, event.TestSuiteStatus.PASSED, None
            )

            id_i = recorder.emit_test_suite_started(
                "suite_i", False, parent=id_f
            )
            id_j = recorder.emit_program_start("prog_j", [], parent=id_i)
            fake_now += 3.0
            recorder.emit_program_termination(id_j, 0)
            recorder.emit_test_suite_ended(
                id_i, event.TestSuiteStatus.PASSED, None
            )
            recorder.emit_end(id=id_f)

            id_k = recorder.emit_start_file_parsing("file", "path")
            recorder.emit_end(id=id_k)

            recorder.emit_end()
            await log_task

        output.seek(0)
        return output

    async def test_compute_stats(self) -> None:
        output = await self._write_test_logs()
        stats = log.compute_stats(log.LogSource.from_stream(output))

        top_n_list = stats.top_n
        self.assertEqual(len(top_n_list), 3)

        self.assertEqual(
            top_n_list[0].category, event.EventStatCategory.BUILDING
        )
        self.assertIn("Building 1 targets", top_n_list[0].label)
        self.assertEqual(
            top_n_list[1].category, event.EventStatCategory.TESTING
        )
        self.assertEqual(top_n_list[1].label, "Running TestSuite suite_i")
        self.assertEqual(
            top_n_list[2].category, event.EventStatCategory.TESTING
        )
        self.assertEqual(top_n_list[2].label, "Running TestSuite suite_g")

        summary = stats.summary
        self.assertIn(event.EventStatCategory.BUILDING, summary)
        self.assertEqual(summary[event.EventStatCategory.BUILDING].count, 1)
        self.assertEqual(summary[event.EventStatCategory.BUILDING].mean, 4.0)
        self.assertIn(event.EventStatCategory.TESTING, summary)
        self.assertEqual(summary[event.EventStatCategory.TESTING].count, 2)
        self.assertIn(event.EventStatCategory.SEARCHING, summary)
        self.assertEqual(summary[event.EventStatCategory.SEARCHING].count, 1)
        self.assertIn(event.EventStatCategory.OTHERS, summary)
        self.assertEqual(summary[event.EventStatCategory.OTHERS].count, 1)
        self.assertIn(event.EventStatCategory.PARSING, summary)
        self.assertEqual(summary[event.EventStatCategory.PARSING].count, 1)

    async def test_to_analytics_dict(self) -> None:
        output = await self._write_test_logs()
        stats = log.compute_stats(log.LogSource.from_stream(output))
        analytics = stats.to_analytics_dict()

        self.assertGreater(analytics["t"], 0)
        self.assertEqual(analytics["a"], 0)
        self.assertIsNone(analytics["ab"])

        self.assertEqual(len(analytics["top"]), 3)
        self.assertEqual(analytics["top"][0]["c"], "B")
        self.assertIn("Building 1 targets", analytics["top"][0]["l"])
        self.assertGreater(analytics["top"][0]["d"], 0)
        self.assertEqual(analytics["top"][1]["c"], "T")
        self.assertEqual(analytics["top"][1]["l"], "suite_i")
        self.assertGreater(analytics["top"][1]["d"], 0)
        self.assertEqual(analytics["top"][2]["c"], "T")
        self.assertEqual(analytics["top"][2]["l"], "suite_g")
        self.assertGreater(analytics["top"][2]["d"], 0)

        self.assertIn("B", analytics["sum"])
        self.assertIn("T", analytics["sum"])
        self.assertIn("S", analytics["sum"])
        self.assertIn("P", analytics["sum"])
        self.assertIn("O", analytics["sum"])
        self.assertEqual(analytics["sum"]["T"]["c"], 2)
        self.assertGreater(analytics["sum"]["T"]["s"], 0)
        self.assertGreater(analytics["sum"]["T"]["m"], 0)

    def test_execution_stats_fields_accounted_for_in_analytics(self) -> None:
        """Verify that all ExecutionStats fields are accounted for in analytics."""
        field_to_analytics_key = {
            "top_n": "top",
            "summary": "sum",
            "was_aborted": "a",
            "total_elapsed_micros": "t",
            "aborted_span": "ab",
            "selection": "sel",
        }
        excluded_fields: set[str] = set()

        all_dataclass_fields = {
            f.name for f in dataclasses.fields(log.ExecutionStats)
        }
        accounted_fields = set(field_to_analytics_key.keys()) | excluded_fields

        self.assertEqual(
            all_dataclass_fields,
            accounted_fields,
            "ExecutionStats fields changed! Please update to_analytics_dict() "
            "and field_to_analytics_key (or add to excluded_fields).",
        )

        stats = log.ExecutionStats(
            top_n=[],
            summary={},
            was_aborted=True,
            total_elapsed_micros=100,
            aborted_span=log.AbortedSpan("test", 100, "T"),
        )
        analytics_dict = stats.to_analytics_dict()
        self.assertEqual(
            set(analytics_dict.keys()),
            set(field_to_analytics_key.values()),
            "to_analytics_dict() output keys do not match field_to_analytics_key.",
        )

    def test_category_code_map_covers_all_categories(self) -> None:
        """Verify that _CATEGORY_CODE_MAP covers all non-ignored EventStatCategory members."""
        expected_categories = set(event.EventStatCategory) - {
            event.EventStatCategory.IGNORE
        }
        self.assertEqual(
            set(log._CATEGORY_CODE_MAP.keys()),
            expected_categories,
            "New category added to EventStatCategory! Please map it in _CATEGORY_CODE_MAP.",
        )
        self.assertEqual(
            len(set(log._CATEGORY_CODE_MAP.values())),
            len(log._CATEGORY_CODE_MAP),
            "Duplicate category code found in _CATEGORY_CODE_MAP.",
        )

    async def test_compute_stats_interrupted(self) -> None:
        output = io.StringIO()
        fake_now = 2000.0
        recorder = event.EventRecorder()
        recorder._monotonic_time_start = fake_now

        with mock.patch.object(
            recorder,
            "_get_timestamp",
            autospec=True,
            side_effect=lambda: fake_now,
        ):
            log_task = asyncio.create_task(log.writer(recorder, output))
            recorder.emit_init()

            # Completed test
            id_f = recorder.emit_test_group(1)
            id_completed = recorder.emit_test_suite_started(
                "fuchsia-pkg://fuchsia.com/quick-test#meta/quick-test.cm",
                False,
                parent=id_f,
            )
            fake_now += 2.0
            recorder.emit_test_suite_ended(
                id_completed, event.TestSuiteStatus.PASSED, None
            )

            # In-flight test that gets interrupted
            recorder.emit_test_suite_started(
                "fuchsia-pkg://fuchsia.com/slow-test#meta/slow-test.cm",
                False,
                parent=id_f,
            )
            fake_now += 5.0
            # Simulating abort: suite never emits test_suite_ended, global run ends abruptly
            recorder.emit_end()
            await log_task

        output.seek(0)
        stats = log.compute_stats(log.LogSource.from_stream(output))
        self.assertTrue(stats.was_aborted)
        self.assertIsNotNone(stats.aborted_span)
        assert stats.aborted_span is not None
        self.assertEqual(
            stats.aborted_span.label,
            "Running TestSuite fuchsia-pkg://fuchsia.com/slow-test#meta/slow-test.cm",
        )
        self.assertEqual(stats.aborted_span.category, "T")
        self.assertEqual(stats.aborted_span.elapsed_micros, 5_000_000)

        self.assertEqual(
            stats.summary[event.EventStatCategory.TESTING].count, 1
        )
        self.assertEqual(len(stats.top_n), 1)
        self.assertEqual(
            stats.top_n[0].label,
            "Running TestSuite fuchsia-pkg://fuchsia.com/quick-test#meta/quick-test.cm",
        )

        analytics = stats.to_analytics_dict()
        self.assertEqual(analytics["a"], 1)
        self.assertIsNotNone(analytics["ab"])
        assert analytics["ab"] is not None
        self.assertEqual(analytics["ab"]["l"], "slow-test#meta/slow-test.cm")
        self.assertEqual(analytics["ab"]["c"], "T")
        self.assertEqual(analytics["ab"]["d"], 5_000_000)

    def test_compute_stats_handles_self_parent_and_clock_skew(self) -> None:
        """Verify compute_stats handles self-parented spans, negative skew, and id=None flags."""
        lines = [
            json.dumps(
                {
                    "timestamp": 5.0,
                    "payload": {"parse_flags": {"selection": ["skew_suite"]}},
                }
            ),
            json.dumps(
                {
                    "id": 2,
                    "parent": 2,
                    "timestamp": 10.0,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "self_parent_suite",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 2,
                    "timestamp": 8.0,
                    "ending": True,
                    "payload": {"test_suite_ended": {"status": "PASSED"}},
                }
            ),
        ]
        stream = io.StringIO("\n".join(lines) + "\n")
        stats = log.compute_stats(log.LogSource.from_stream(stream))
        self.assertEqual(stats.selection, "skew_suite")
        self.assertEqual(
            stats.summary[event.EventStatCategory.TESTING].count, 1
        )
        self.assertEqual(
            stats.summary[event.EventStatCategory.TESTING].sum, 0.0
        )

    def test_compute_stats_extreme_floats_and_multi_node_cycles(self) -> None:
        """Verify _to_micros saturation, bool rejection, extreme float stats, and rho/2-node parent cycles."""
        self.assertIsNone(log._finite_float(True))
        self.assertIsNone(log._finite_float(False))
        self.assertEqual(log._to_micros(True), 0)
        self.assertEqual(log._to_micros(False), 0)
        self.assertEqual(log._safe_nonneg_delta(True, False), 0.0)
        self.assertEqual(log._safe_nonneg_delta(True, -5.0), 0.0)
        self.assertEqual(log._safe_nonneg_delta(5.0, False), 0.0)
        self.assertEqual(log._to_micros(1e305), round(sys.float_info.max))
        self.assertEqual(log._to_micros(-1e305), -round(sys.float_info.max))
        self.assertEqual(log._to_micros(10**400), 0)
        self.assertEqual(log._to_micros(float("nan")), 0)
        self.assertEqual(log._to_micros(float("inf")), 0)

        extreme_lines = [
            json.dumps({"id": 0, "timestamp": -1e308, "starting": True}),
            json.dumps(
                {
                    "id": 1,
                    "timestamp": -1e308,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "suite_span_overflow",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 1,
                    "timestamp": 1e308,
                    "ending": True,
                    "payload": {"test_suite_ended": {"status": "PASSED"}},
                }
            ),
            json.dumps(
                {
                    "id": 2,
                    "timestamp": 0.0,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "suite_huge_a",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 2,
                    "timestamp": 1e308,
                    "ending": True,
                    "payload": {"test_suite_ended": {"status": "PASSED"}},
                }
            ),
            json.dumps(
                {
                    "id": 3,
                    "timestamp": 0.0,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "suite_huge_b",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 3,
                    "timestamp": 1e308,
                    "ending": True,
                    "payload": {"test_suite_ended": {"status": "PASSED"}},
                }
            ),
            json.dumps(
                {
                    "id": 4,
                    "timestamp": 10**400,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "suite_400_digit_int",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps({"id": 0, "timestamp": 1e308, "ending": True}),
        ]
        extreme_stats = log.compute_stats(
            log.LogSource.from_stream(io.StringIO("\n".join(extreme_lines)))
        )
        testing = extreme_stats.summary[event.EventStatCategory.TESTING]
        self.assertEqual(testing.count, 3)
        self.assertTrue(math.isfinite(testing.sum))
        self.assertTrue(math.isfinite(testing.mean))
        self.assertTrue(math.isfinite(testing.std))
        self.assertEqual(testing.sum, sys.float_info.max)
        self.assertGreater(testing.mean, 0.0)
        self.assertGreaterEqual(testing.std, 0.0)
        self.assertEqual(extreme_stats.top_n[0].duration, sys.float_info.max)

        extreme_analytics = extreme_stats.to_analytics_dict()
        self.assertEqual(
            extreme_analytics["top"][0]["d"], round(sys.float_info.max)
        )
        self.assertEqual(extreme_analytics["t"], round(sys.float_info.max))
        self.assertIsInstance(
            json.dumps(extreme_analytics, allow_nan=False), str
        )

        cycle_lines = [
            json.dumps({"id": 0, "timestamp": 0.0, "starting": True}),
            # Emit child span Id(9) -> parent Id(10) BEFORE the 10 <-> 11 cycle
            # so _find_root_span_ids traverses the rho-tail [9, 10, 11] first.
            json.dumps(
                {
                    "id": 9,
                    "parent": 10,
                    "timestamp": 1.2,
                    "starting": True,
                    "payload": {
                        "program_execution": {
                            "command": "runner_before_cycle",
                            "flags": [],
                            "environment": {},
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 9,
                    "timestamp": 2.2,
                    "ending": True,
                    "payload": {"program_termination": {"return_code": 0}},
                }
            ),
            json.dumps(
                {
                    "id": 10,
                    "parent": 11,
                    "timestamp": 1.0,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "closed_cycle_a",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 11,
                    "parent": 10,
                    "timestamp": 1.0,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "closed_cycle_b",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 20,
                    "parent": 10,
                    "timestamp": 1.5,
                    "starting": True,
                    "payload": {
                        "program_execution": {
                            "command": "runner",
                            "flags": [],
                            "environment": {},
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 20,
                    "timestamp": 2.5,
                    "ending": True,
                    "payload": {"program_termination": {"return_code": 0}},
                }
            ),
            json.dumps(
                {
                    "id": 10,
                    "timestamp": 3.0,
                    "ending": True,
                    "payload": {"test_suite_ended": {"status": "PASSED"}},
                }
            ),
            json.dumps(
                {
                    "id": 11,
                    "timestamp": 4.0,
                    "ending": True,
                    "payload": {"test_suite_ended": {"status": "PASSED"}},
                }
            ),
            json.dumps(
                {
                    "id": 12,
                    "parent": 13,
                    "timestamp": 1.0,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "open_cycle_a",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps(
                {
                    "id": 13,
                    "parent": 12,
                    "timestamp": 2.0,
                    "starting": True,
                    "payload": {
                        "test_suite_started": {
                            "name": "open_cycle_b",
                            "hermetic": True,
                        }
                    },
                }
            ),
            json.dumps({"id": 0, "timestamp": 5.0, "ending": True}),
        ]
        cycle_stats = log.compute_stats(
            log.LogSource.from_stream(io.StringIO("\n".join(cycle_lines)))
        )
        self.assertEqual(
            cycle_stats.summary[event.EventStatCategory.TESTING].count, 2
        )
        self.assertEqual(
            cycle_stats.summary[event.EventStatCategory.TESTING].sum, 5.0
        )
        self.assertNotIn(event.EventStatCategory.OTHERS, cycle_stats.summary)
        self.assertTrue(cycle_stats.was_aborted)
        self.assertIsNotNone(cycle_stats.aborted_span)
        assert cycle_stats.aborted_span is not None
        self.assertEqual(
            cycle_stats.aborted_span.label, "Running TestSuite open_cycle_a"
        )
        self.assertEqual(cycle_stats.aborted_span.elapsed_micros, 4_000_000)

    @parameterized.expand(
        [
            ("none_flags", None, ""),
            ("empty_dict", {}, ""),
            ("empty_selection", {"selection": []}, ""),
            ("single_test", {"selection": ["archivist"]}, "archivist"),
            (
                "conjunction",
                {
                    "selection": [
                        "--package",
                        "foo",
                        "--and",
                        "--component",
                        "bar",
                    ]
                },
                "--package foo --and --component bar",
            ),
            (
                "disjunction",
                {"selection": ["--package", "foo", "--component", "bar"]},
                "--package foo --component bar",
            ),
            (
                "run_affected_alone",
                {"run_affected_tests": True},
                "--run-affected-tests",
            ),
            (
                "run_affected_combined",
                {"run_affected_tests": True, "selection": ["my_test"]},
                "my_test --run-affected-tests",
            ),
            (
                "syntax_error_fallback",
                {"selection": ["--package"]},
                "--package",
            ),
            ("malformed_int_selection", {"selection": 123}, ""),
            ("malformed_non_str_items", {"selection": [1, 2]}, ""),
        ]
    )
    def test_format_selection_string(
        self,
        _name: str,
        flags_dict: Mapping[str, Any] | None,
        expected: str,
    ) -> None:
        """Test canonical selection string formatting across normal and malformed inputs."""
        self.assertEqual(log.format_selection_string(flags_dict), expected)

    def test_format_selection_string_caps_length_at_1000(self) -> None:
        long_names = [f"very_long_test_name_{i}" for i in range(100)]
        formatted = log.format_selection_string({"selection": long_names})
        self.assertEqual(len(formatted), 1000)

    async def test_compute_stats_with_selection(self) -> None:
        """Verify that compute_stats extracts selection from parse_flags event."""
        output = io.StringIO()
        recorder = event.EventRecorder()
        log_task = asyncio.create_task(log.writer(recorder, output))
        recorder.emit_init()
        recorder.emit_parse_flags(
            {
                "selection": [
                    "--package",
                    "my_pkg",
                    "--and",
                    "--component",
                    "my_comp",
                ],
                "run_affected_tests": True,
            }
        )
        recorder.emit_end()
        await log_task

        output.seek(0)
        stats = log.compute_stats(log.LogSource.from_stream(output))
        self.assertEqual(
            stats.selection,
            "--package my_pkg --and --component my_comp --run-affected-tests",
        )
        analytics = stats.to_analytics_dict()
        self.assertEqual(
            analytics["sel"],
            "--package my_pkg --and --component my_comp --run-affected-tests",
        )


class TestExclusiveLogFile(unittest.IsolatedAsyncioTestCase):
    @parameterized.expand(
        [
            ("log_json_gz", "test.log.json.gz", 1234, "test.1234.log.json.gz"),
            ("json_gz", "foo.json.gz", 5678, "foo.5678.json.gz"),
            ("gz", "bar.gz", 9999, "bar.9999.gz"),
            ("bare_gz_stem", ".gz", 42, "fxtest.42.gz"),
            ("dir_bare_gz_stem", "/tmp/.gz", 42, "/tmp/fxtest.42.gz"),
            ("custom_no_ext", "custom_log", 42, "custom_log.42"),
        ]
    )
    def test_format_fallback_path(
        self, _name: str, path: str, pid: int, expected: str
    ) -> None:
        self.assertEqual(log.format_fallback_path(path, pid), expected)

    @contextlib.contextmanager
    def _assert_no_resource_warnings(self) -> Generator[None, None, None]:
        unraisables: list[sys.UnraisableHookArgs] = []
        orig_hook = sys.unraisablehook
        sys.unraisablehook = unraisables.append
        try:
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always", ResourceWarning)
                yield
                gc.collect()
        finally:
            sys.unraisablehook = orig_hook
        self.assertSequenceEqual(
            [
                str(w.message)
                for w in caught
                if issubclass(w.category, ResourceWarning)
            ],
            (),
        )
        self.assertSequenceEqual(
            [repr(u.exc_value) for u in unraisables if u.exc_value is not None],
            (),
        )

    def test_open_exclusive_log_file_single_and_overwrite(self) -> None:
        with self._assert_no_resource_warnings():
            with tempfile.TemporaryDirectory() as td:
                path = os.path.join(td, "test.log.json.gz")

                stream1, actual_path1 = log.open_exclusive_log_file(path)
                self.assertEqual(actual_path1, path)
                stream1.write("run 1 content\n")
                stream1.close()
                self.assertTrue(stream1.closed)

                stream2, actual_path2 = log.open_exclusive_log_file(path)
                self.assertEqual(actual_path2, path)
                stream2.write("run 2 content\n")
                stream2.close()
                self.assertTrue(stream2.closed)
                del stream1, stream2

                with gzip.open(path, "rt", encoding="utf-8") as f:
                    content = f.read()
                self.assertEqual(content, "run 2 content\n")

    def test_open_exclusive_log_file_contention_fallback(self) -> None:
        with self._assert_no_resource_warnings():
            with tempfile.TemporaryDirectory() as td:
                path = os.path.join(td, "test.log.json.gz")

                fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o644)
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)

                    stream, actual_path = log.open_exclusive_log_file(path)
                    expected_fallback = log.format_fallback_path(
                        path, os.getpid()
                    )
                    self.assertEqual(actual_path, expected_fallback)
                    self.assertTrue(os.path.exists(expected_fallback))

                    stream.write("fallback content\n")
                    stream.close()
                    self.assertTrue(stream.closed)
                    del stream

                    with gzip.open(
                        expected_fallback, "rt", encoding="utf-8"
                    ) as f:
                        self.assertEqual(f.read(), "fallback content\n")
                finally:
                    os.close(fd)

    async def test_writer_closes_exclusive_gzip_file_without_resource_warning(
        self,
    ) -> None:
        """Verify log.writer closes _OwnedGzipTextIO and releases flock cleanly."""
        with self._assert_no_resource_warnings():
            with tempfile.TemporaryDirectory() as td:
                path = os.path.join(td, "writer.log.json.gz")
                stream, actual_path = log.open_exclusive_log_file(path)
                self.assertEqual(actual_path, path)

                recorder = event.EventRecorder()
                writer_task = asyncio.create_task(log.writer(recorder, stream))
                recorder.emit_init()
                recorder.emit_end()
                await writer_task

                self.assertTrue(stream.closed)
                with gzip.open(path, "rt", encoding="utf-8") as f:
                    self.assertEqual(len(f.read().splitlines()), 2)

                # Lock must already be released while `stream` is still bound!
                stream2, actual_path2 = log.open_exclusive_log_file(path)
                self.assertEqual(actual_path2, path)
                stream2.close()
                self.assertTrue(stream2.closed)
                del stream, stream2
