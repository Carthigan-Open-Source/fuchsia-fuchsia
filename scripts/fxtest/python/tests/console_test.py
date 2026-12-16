# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import contextlib
import dataclasses
import datetime
import io
import os
import sys
import unittest
from collections.abc import Sequence
from typing import Any
from unittest import mock

import agents.agents as agents_lib
import args
import console
import environment
import event
import statusinfo
import termout
from parameterized import parameterized


class _NotifyingStringIO(io.StringIO):
    """StringIO buffer that wakes waiters whenever new output is written."""

    def __init__(self) -> None:
        super().__init__()
        self._write_event = asyncio.Event()

    def write(self, s: str) -> int:
        written = super().write(s)
        if written > 0:
            self._write_event.set()
        return written

    def writelines(self, lines: Any) -> None:
        for line in lines:
            self.write(line)

    def _contains(self, substring: str) -> bool:
        val = self.getvalue()
        return substring in val or substring in statusinfo.strip_ansi(val)

    async def wait_for_text(self, substring: str, timeout: float = 2.0) -> None:
        async with asyncio.timeout(timeout):
            while not self._contains(substring):
                self._write_event.clear()
                if self._contains(substring):
                    return
                await self._write_event.wait()


class _FakeClock:
    """Controllable monotonic clock for deterministic duration tests."""

    def __init__(self, initial: float) -> None:
        self.now = initial

    def __call__(self) -> float:
        return self.now

    def advance(self, seconds: float) -> None:
        self.now += seconds


@dataclasses.dataclass(frozen=True)
class ConsoleTestArgs:
    name: str
    cli_args: Sequence[str]
    expected_present: Sequence[str]
    expected_absent: Sequence[str]
    wait_for_slow_reveal: bool = False

    def __str__(self) -> str:
        return self.name


class TestConsole(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        super().setUp()
        agent_vars = frozenset(agents_lib.get_agent_env_vars())
        clean_env = {
            k: v for k, v in os.environ.items() if k not in agent_vars
        } | {"COLUMNS": "80", "LINES": "24"}
        env_patcher = mock.patch.dict(os.environ, clean_env, clear=True)
        env_patcher.start()
        self.addCleanup(env_patcher.stop)

        termout.reset()
        self.addCleanup(termout.reset)

    def _start_console(
        self,
        cli_args: Sequence[str],
        *,
        is_tty: bool,
        columns: int = 80,
    ) -> tuple[
        _NotifyingStringIO,
        event.EventRecorder,
        args.Flags,
        asyncio.Task[None],
    ]:
        is_valid_patcher = mock.patch.object(
            termout, "is_valid", autospec=True, return_value=is_tty
        )
        is_valid_patcher.start()
        self.addCleanup(is_valid_patcher.stop)

        size_patcher = mock.patch.dict(
            os.environ, {"COLUMNS": str(columns), "LINES": "24"}
        )
        size_patcher.start()
        self.addCleanup(size_patcher.stop)

        if (
            is_tty
            and "--no-status" not in cli_args
            and "--status-delay" not in cli_args
        ):
            full_args = ["--status-delay", "0.005", *cli_args]
        else:
            full_args = list(cli_args)
        parsed_flags = args.parse_args(full_args)
        parsed_flags.validate()

        output = _NotifyingStringIO()
        stdout_cm = contextlib.redirect_stdout(output)
        stdout_cm.__enter__()
        self.addCleanup(stdout_cm.__exit__, None, None, None)

        recorder = event.EventRecorder()
        status_event = asyncio.Event()
        if parsed_flags.status:
            status_event.set()
        console_out = console.ConsoleOutput()
        printer_task = asyncio.create_task(
            console_out.console_printer(recorder, parsed_flags, status_event)
        )
        return output, recorder, parsed_flags, printer_task

    @parameterized.expand(
        [
            ConsoleTestArgs(
                "basic output with --status hides background task",
                cli_args=("--status",),
                expected_present=("Status", "(HOST)", "(NOT HERMETIC)"),
                expected_absent=(
                    "This is output from program",
                    "background_task",
                    "This is output from bg task",
                ),
            ),
            ConsoleTestArgs(
                "basic output with --status and --no-style",
                cli_args=("--status", "--no-style"),
                expected_present=(
                    "Status",
                    "Starting: foo ",
                    "Starting: bar (HOST)",
                    "Starting: baz (NOT HERMETIC)",
                ),
                expected_absent=(
                    "This is output from program",
                    "background_task",
                    "\x1b[1m",
                    "\x1b[2m",
                    "\x1b[31m",
                    "\x1b[32m",
                    "\x1b[33m",
                ),
            ),
            ConsoleTestArgs(
                "output is printed with --slow when timeout reached",
                cli_args=("--status", "--slow", "0.01"),
                expected_present=(
                    "Status",
                    "This is output from program",
                    "Runtime has exceeded 0.01 seconds",
                ),
                expected_absent=("background_task",),
                wait_for_slow_reveal=True,
            ),
            ConsoleTestArgs(
                "output is not printed with --slow when timeout not reached",
                cli_args=("--status", "--slow", "1000"),
                expected_present=("Status",),
                expected_absent=(
                    "This is output from program",
                    "Runtime has exceeded 1000.0 seconds",
                    "background_task",
                ),
            ),
        ]
    )
    async def test_console(self, test_args: ConsoleTestArgs) -> None:
        output, recorder, _, printer_task = self._start_console(
            test_args.cli_args, is_tty=True, columns=80
        )

        recorder.emit_init()
        build_id = recorder.emit_build_start([])
        recorder.emit_end(id=build_id)
        recorder.emit_info_message("A message")
        test_group_id = recorder.emit_test_group(3)
        suite_ids = [
            recorder.emit_test_suite_started(
                "foo", hermetic=True, parent=test_group_id
            ),
            recorder.emit_test_suite_started(
                "bar", hermetic=False, parent=test_group_id, is_host=True
            ),
            recorder.emit_test_suite_started(
                "baz", hermetic=False, parent=test_group_id
            ),
        ]
        bg_id = recorder.emit_program_start(
            "background_task", [], quiet_mode=True
        )

        await output.wait_for_text("Starting: baz")

        for suite_id in suite_ids:
            pid = recorder.emit_program_start("foo", [], {}, parent=suite_id)
            recorder.emit_program_output(
                pid,
                f"This is output from program {suite_id}",
                event.ProgramOutputStream.STDOUT,
            )
            recorder.emit_program_termination(pid, return_code=0)

        recorder.emit_program_output(
            bg_id,
            f"This is output from bg task {bg_id}",
            event.ProgramOutputStream.STDOUT,
        )
        recorder.emit_program_termination(bg_id, return_code=0)

        if test_args.wait_for_slow_reveal:
            await output.wait_for_text("Runtime has exceeded 0.01 seconds")
            await output.wait_for_text("This is output from program")
        else:
            recorder.emit_info_message("post-program-output-barrier")
            await output.wait_for_text("post-program-output-barrier")

        for suite_id in suite_ids:
            recorder.emit_test_suite_ended(
                suite_id, event.TestSuiteStatus.PASSED, "Passed"
            )

        recorder.emit_end(id=test_group_id)
        recorder.emit_end()
        await printer_task

        rendered = output.getvalue()
        for expected_string in test_args.expected_present:
            self.assertIn(expected_string, rendered)
        for not_expected in test_args.expected_absent:
            self.assertNotIn(not_expected, rendered)

    async def test_build_output_status_line(self) -> None:
        """Test that build output is shown as a status line and not printed verbatim."""
        output, recorder, _, printer_task = self._start_console(
            ["--status"], is_tty=True, columns=80
        )

        recorder.emit_init()
        build_id = recorder.emit_build_start(["//src:foo"])
        pid = recorder.emit_program_start(
            "fx", ["build", "//src:foo"], parent=build_id, quiet_mode=True
        )

        recorder.emit_program_output(
            pid,
            "[1/10] Compiling foo.cc\n[2/10] Compiling bar.cc\n",
            stream=event.ProgramOutputStream.STDOUT,
        )
        await output.wait_for_text("[2/10] Compiling bar.cc")

        recorder.emit_program_output(
            pid,
            "[3/10] Linking foo\n",
            stream=event.ProgramOutputStream.STDOUT,
        )
        await output.wait_for_text("[3/10] Linking foo")

        recorder.emit_program_termination(pid, return_code=0)
        recorder.emit_end(id=build_id)
        recorder.emit_end()
        await printer_task

    async def test_build_echoes_each_invocation(self) -> None:
        """Test that every `fx build` invocation of a build is echoed."""
        output, recorder, _, printer_task = self._start_console(
            ["--status", "--no-style"], is_tty=True, columns=200
        )

        recorder.emit_init()
        build_id = recorder.emit_build_start(["@@//src:foo_test"])
        pid = recorder.emit_program_start(
            "fx",
            ["--dir", "out/x", "build", "--host", "@@//src:foo_test"],
            parent=build_id,
            quiet_mode=True,
        )
        await output.wait_for_text(
            "> fx --dir out/x build --host @@//src:foo_test"
        )

        recorder.emit_program_termination(pid, return_code=0)
        recorder.emit_end(id=build_id)
        recorder.emit_end()
        await printer_task

        rendered = output.getvalue()
        self.assertIn("Refreshing 1 target", rendered)
        self.assertNotIn("Refreshing 1 targets", rendered)
        self.assertIn(
            "> fx --dir out/x build --host @@//src:foo_test", rendered
        )
        self.assertNotIn("BUG", rendered)

    async def test_build_with_no_targets_has_status_title(self) -> None:
        """Test that a build with no targets still gets a status line title."""
        output, recorder, _, printer_task = self._start_console(
            ["--status", "--no-style"], is_tty=True, columns=80
        )

        recorder.emit_init()
        build_id = recorder.emit_build_start([])
        await output.wait_for_text("Refreshing 0 targets")

        recorder.emit_end(id=build_id)
        recorder.emit_end()
        await printer_task

        self.assertNotIn("BUG", output.getvalue())

    async def test_host_vs_non_hermetic_output(self) -> None:
        """Test that host tests display (HOST) and non-hermetic device tests display (NOT HERMETIC)."""
        output, recorder, _, printer_task = self._start_console(
            ["--no-status", "--no-style"], is_tty=False
        )

        recorder.emit_init()
        test_group_id = recorder.emit_test_group(3)
        hermetic_id = recorder.emit_test_suite_started(
            "hermetic_suite", hermetic=True, parent=test_group_id
        )
        host_id = recorder.emit_test_suite_started(
            "host_suite",
            hermetic=False,
            parent=test_group_id,
            is_host=True,
        )
        non_hermetic_id = recorder.emit_test_suite_started(
            "non_hermetic_suite",
            hermetic=False,
            parent=test_group_id,
            is_host=False,
        )
        for suite_id in (hermetic_id, host_id, non_hermetic_id):
            recorder.emit_test_suite_ended(
                suite_id, event.TestSuiteStatus.PASSED, None
            )
        recorder.emit_end(id=test_group_id)
        recorder.emit_end()
        await printer_task

        rendered = output.getvalue()
        self.assertNotIn("\x1b[", rendered)
        self.assertIn("Starting: hermetic_suite \n", rendered)
        self.assertIn("Starting: host_suite (HOST)\n", rendered)
        self.assertIn("Starting: non_hermetic_suite (NOT HERMETIC)\n", rendered)
        self.assertIn("RAN: 3 | PASSED: 3 | FAILED: 0 | SKIPPED: 0", rendered)
        self.assertNotIn("ABORTED", rendered)

    def test_sibling_active_durations_sorted_longest_running_first(
        self,
    ) -> None:
        """Verify active sibling durations sort by ascending start_monotonic with deterministic ID tie-break."""
        clock = _FakeClock(20.0)
        console_out = console.ConsoleOutput(monotonic_time_source=clock)
        flags = args.parse_args(["--no-status", "--no-style"])
        flags.validate()

        state = console.ConsoleState()
        state.active_durations[event.GLOBAL_RUN_ID] = console.DurationInfo(
            "fx test", start_monotonic=5.0, parent=None
        )
        group_id = event.Id(1)
        state.active_durations[group_id] = console.DurationInfo(
            "Running 4 tests",
            start_monotonic=8.0,
            parent=event.GLOBAL_RUN_ID,
            expected_child_tasks=4,
        )
        # Insert in a non-palindromic order with Id(15) before Id(20) so LIFO
        # stack reversal, ascending sort, and missing ID tie-breakers all fail.
        state.active_durations[event.Id(15)] = console.DurationInfo(
            "suite_tie_a", start_monotonic=14.0, parent=group_id
        )
        state.active_durations[event.Id(10)] = console.DurationInfo(
            "suite_newest", start_monotonic=18.0, parent=group_id
        )
        state.active_durations[event.Id(5)] = console.DurationInfo(
            "suite_oldest", start_monotonic=10.0, parent=group_id
        )
        state.active_durations[event.Id(20)] = console.DurationInfo(
            "suite_tie_b", start_monotonic=14.0, parent=group_id
        )

        task_status = console_out._produce_task_status_from_state(state)
        ordered_entries = [
            (d.info.name, d.indent) for d in task_status.duration_infos
        ]
        self.assertSequenceEqual(
            ordered_entries,
            [
                ("Running 4 tests", 1),
                ("suite_oldest", 2),
                ("suite_tie_a", 2),
                ("suite_tie_b", 2),
                ("suite_newest", 2),
            ],
        )

        status_lines = console_out._create_status_lines_from_state(flags, state)
        self.assertNotIn("\x1b[", "\n".join(status_lines))
        self.assertIn("[duration: 15.0s]", status_lines[0])
        self.assertNotIn("ABORTED", status_lines[0])
        self.assertIn("suite_oldest", status_lines[2])
        self.assertIn("[10.0s]", status_lines[2])
        self.assertIn("suite_tie_a", status_lines[3])
        self.assertIn("[6.0s]", status_lines[3])
        self.assertIn("suite_tie_b", status_lines[4])
        self.assertIn("[6.0s]", status_lines[4])
        self.assertIn("suite_newest", status_lines[5])
        self.assertIn("[2.0s]", status_lines[5])

        state.test_results[event.TestSuiteStatus.PASSED].add("done_suite")
        status_no_abort = console_out._create_status_lines_from_state(
            flags, state
        )
        self.assertIn("PASSED: 1", status_no_abort[0])
        self.assertNotIn("ABORTED", status_no_abort[0])
        self.assertNotIn("\x1b[", "\n".join(status_no_abort))

        state.test_results[event.TestSuiteStatus.ABORTED].add("aborted_suite")
        status_with_abort = console_out._create_status_lines_from_state(
            flags, state
        )
        self.assertIn("ABORTED: 1", status_with_abort[0])
        self.assertNotIn("\x1b[", "\n".join(status_with_abort))

    def test_task_status_edge_cases_missing_root_orphan_parent_and_clock_skew(
        self,
    ) -> None:
        """Verify _produce_task_status_from_state handles missing GLOBAL_RUN_ID, orphan parents, and clock skew."""
        clock = _FakeClock(5.0)
        console_out = console.ConsoleOutput(monotonic_time_source=clock)
        flags = args.parse_args(["--no-status", "--no-style"])
        flags.validate()

        # Before emit_init(): GLOBAL_RUN_ID is not yet in state.
        empty_state = console.ConsoleState()
        empty_state.active_durations[event.Id(2)] = console.DurationInfo(
            "orphan_before_init", start_monotonic=6.0, parent=event.Id(999)
        )
        early_status = console_out._produce_task_status_from_state(empty_state)
        self.assertSequenceEqual(early_status.duration_infos, ())
        self.assertEqual(early_status.tasks_running, 1)
        self.assertSequenceEqual(
            console_out._create_status_lines_from_state(flags, empty_state), ()
        )

        # Clock skew (start_monotonic > clock.now), negative expected_child_tasks, and cyclic parents.
        skew_state = console.ConsoleState()
        skew_state.active_durations[event.GLOBAL_RUN_ID] = console.DurationInfo(
            "fx test", start_monotonic=10.0, parent=None
        )
        skew_state.active_durations[event.Id(3)] = console.DurationInfo(
            "skewed_group",
            start_monotonic=12.0,
            parent=event.GLOBAL_RUN_ID,
            expected_child_tasks=-2,
        )
        skew_state.complete_durations[event.Id(4)] = console.DurationInfo(
            "cycle_seed", start_monotonic=9.0, parent=event.GLOBAL_RUN_ID
        )
        skew_state.active_durations[event.Id(4)] = console.DurationInfo(
            "cycle_a", start_monotonic=11.0, parent=event.Id(5)
        )
        skew_state.active_durations[event.Id(5)] = console.DurationInfo(
            "cycle_b", start_monotonic=11.0, parent=event.Id(4)
        )
        lines = console_out._create_status_lines_from_state(flags, skew_state)
        joined = "\n".join(lines)
        self.assertIn("[duration: 0.0s]", joined)
        self.assertIn("[0.0s]", joined)
        self.assertNotIn("60.0s", joined)
        self.assertNotIn("59.", joined)

        # Extreme / non-finite / huge-int timestamps across _create_status_lines_from_state
        # and _format_duration_lines must clamp cleanly without OverflowError or ValueError.
        extreme_clock = _FakeClock(1e308)
        extreme_console = console.ConsoleOutput(
            monotonic_time_source=extreme_clock
        )
        for root_start in (-1e308, -1e20, float("nan"), 10**400):
            extreme_state = console.ConsoleState()
            extreme_state.active_durations[
                event.GLOBAL_RUN_ID
            ] = console.DurationInfo(
                "fx test", start_monotonic=root_start, parent=None
            )
            extreme_state.active_durations[event.Id(6)] = console.DurationInfo(
                "neg_extreme_suite",
                start_monotonic=-1e308,
                parent=event.GLOBAL_RUN_ID,
            )
            extreme_state.active_durations[event.Id(7)] = console.DurationInfo(
                "neg_1e20_suite",
                start_monotonic=-1e20,
                parent=event.GLOBAL_RUN_ID,
            )
            extreme_state.active_durations[event.Id(8)] = console.DurationInfo(
                "nan_suite",
                start_monotonic=float("nan"),
                parent=event.GLOBAL_RUN_ID,
            )
            extreme_state.active_durations[event.Id(9)] = console.DurationInfo(
                "huge_int_suite",
                start_monotonic=10**400,
                parent=event.GLOBAL_RUN_ID,
            )
            extreme_lines = extreme_console._create_status_lines_from_state(
                flags, extreme_state
            )
            extreme_joined = "\n".join(extreme_lines)
            self.assertNotIn("\x1b[", extreme_joined)
            self.assertNotIn("inf", extreme_joined.lower())
            self.assertIn("neg_extreme_suite", extreme_joined)
            self.assertIn("nan_suite", extreme_joined)
            self.assertIn("huge_int_suite", extreme_joined)

    async def test_no_style_zero_ansi_and_aborted_summary(self) -> None:
        """Verify --no-style emits zero ANSI sequences across failures/messages and reports ABORTED count."""
        output, recorder, _, printer_task = self._start_console(
            ["--no-status", "--no-style"], is_tty=False
        )

        recorder.emit_init()
        recorder.emit_warning_message("Caution message")
        recorder.emit_instruction_message("Instruction message")
        group_id = recorder.emit_test_group(7)
        suites = [
            ("pass_suite", event.TestSuiteStatus.PASSED, "ok"),
            ("fail_suite", event.TestSuiteStatus.FAILED, "assertion failed"),
            ("timeout_suite", event.TestSuiteStatus.TIMEOUT, "timed out"),
            (
                "no_start_suite",
                event.TestSuiteStatus.FAILED_TO_START,
                "bad manifest",
            ),
            ("skip_suite", event.TestSuiteStatus.SKIPPED, "skipped by filter"),
            (
                "abort_suite_1",
                event.TestSuiteStatus.ABORTED,
                "aborted after failure",
            ),
            (
                "abort_suite_2",
                event.TestSuiteStatus.ABORTED,
                "aborted after failure",
            ),
        ]
        for name, status, msg in suites:
            sid = recorder.emit_test_suite_started(
                name, hermetic=True, parent=group_id
            )
            recorder.emit_test_suite_ended(sid, status, msg)
        recorder.emit_end(id=group_id)
        recorder.emit_end(error="Test run failed")
        await printer_task

        rendered = output.getvalue()
        self.assertNotIn("\x1b[", rendered)
        self.assertIn(
            "RAN: 4 | PASSED: 1 | FAILED: 3 | SKIPPED: 1 | ABORTED: 2",
            rendered,
        )
        self.assertIn("FAILED: fail_suite", rendered)
        self.assertIn("TIMEOUT: timeout_suite", rendered)
        self.assertIn("FAILED TO START: no_start_suite", rendered)
        self.assertIn("ERROR: Test run failed", rendered)

    async def test_orphan_and_duplicate_suite_end_and_slow_cleanup_on_early_exit(
        self,
    ) -> None:
        """Verify duplicate/orphan test_suite_ended events never crash and --slow tasks clean up on abort."""
        output, recorder, _, printer_task = self._start_console(
            ["--no-status", "--no-style", "--slow", "1000"], is_tty=False
        )

        recorder._monotonic_time_start += 100.0
        recorder.emit_init()
        suite_1 = recorder.emit_test_suite_started("suite_one", hermetic=True)
        child_cmd = recorder.emit_program_start("runner", [], parent=suite_1)
        recorder.emit_program_output(
            child_cmd, "buffered line\n", event.ProgramOutputStream.STDOUT
        )
        recorder.emit_program_termination(child_cmd, return_code=0)
        recorder.emit_test_suite_ended(
            suite_1, event.TestSuiteStatus.PASSED, None
        )
        # Emit duplicate end for suite_1 and an orphan end for an unknown ID.
        recorder._emit(
            event.Event(
                id=suite_1,
                timestamp=1.5,
                ending=True,
                payload=event.EventPayloadUnion(
                    test_suite_ended=event.TestSuiteEndedPayload(
                        event.TestSuiteStatus.PASSED
                    )
                ),
            )
        )
        recorder._emit(
            event.Event(
                id=event.Id(999),
                timestamp=1.6,
                ending=True,
                payload=event.EventPayloadUnion(
                    test_suite_ended=event.TestSuiteEndedPayload(
                        event.TestSuiteStatus.FAILED
                    )
                ),
            )
        )
        # Start a second slow suite and end the global run without ending suite_2.
        recorder.emit_test_suite_started("suite_in_flight", hermetic=True)
        recorder.emit_end(error="Interrupted")
        await printer_task

        leaked_slow_tasks = [
            t
            for t in asyncio.all_tasks()
            if not t.done() and "output_printer_task" in repr(t)
        ]
        self.assertSequenceEqual(leaked_slow_tasks, ())
        rendered = output.getvalue()
        self.assertIn("PASSED: suite_one", rendered)
        self.assertIn("RAN: 1 | PASSED: 1 | FAILED: 0 | SKIPPED: 0", rendered)
        self.assertIn("Completed in 0.000s", rendered)

    async def test_printer_cancellation_cleans_up_event_loop_and_slow_tasks(
        self,
    ) -> None:
        """Verify cancelling printer_task cancels _console_event_loop and in-flight --slow tasks."""
        cancel_out, cancel_rec, _, cancel_printer = self._start_console(
            ["--no-status", "--no-style", "--slow", "1000"], is_tty=False
        )
        cancel_rec.emit_init()
        cancel_rec.emit_test_suite_started("in_flight_suite", hermetic=True)
        await cancel_out.wait_for_text("Starting: in_flight_suite")

        cancel_printer.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await cancel_printer
        leaked_tasks = [
            t
            for t in asyncio.all_tasks()
            if t is not asyncio.current_task()
            and not t.done()
            and (
                "_console_event_loop" in repr(t)
                or "output_printer_task" in repr(t)
            )
        ]
        try:
            self.assertSequenceEqual(leaked_tasks, ())
            self.assertEqual(len(cancel_rec._queues), 0)
        finally:
            for task in leaked_tasks:
                task.cancel()
            if leaked_tasks:
                await asyncio.gather(*leaked_tasks, return_exceptions=True)

    async def test_extreme_timestamps_and_malformed_command_templates(
        self,
    ) -> None:
        """Verify extreme/bool timestamps, empty replay paths, and malformed command_template strings never crash."""
        self.assertEqual(console._safe_elapsed_seconds(True, False), 0.0)
        self.assertEqual(console._safe_elapsed_seconds(True, -5.0), 0.0)
        self.assertEqual(console._safe_elapsed_seconds(5.0, False), 0.0)
        self.assertEqual(console._safe_timedelta(True), datetime.timedelta(0))
        self.assertEqual(console._safe_timedelta(False), datetime.timedelta(0))

        output, recorder, parsed_flags, printer_task = self._start_console(
            ["--verbose", "--no-status", "--no-style"], is_tty=False
        )
        self.assertFalse(parsed_flags.quiet)
        recorder._emit(
            event.Event(
                id=event.GLOBAL_RUN_ID,
                timestamp=-1e308,
                starting=True,
                payload=event.EventPayloadUnion(
                    start_timestamp=1_700_000_000.0
                ),
            )
        )
        recorder.emit_process_env(
            environment.ExecutionEnvironment(
                fuchsia_dir="/fuchsia",
                out_dir="/fuchsia/out/default",
                test_json_file="/fuchsia/out/default/tests.json",
                disabled_ctf_tests_file="",
            )
        )
        recorder.emit_test_file_loaded([], "/fuchsia/out/default/tests.json")
        recorder.emit_test_file_loaded([], "")
        empty_parse_id = recorder.emit_start_file_parsing("", "")
        recorder.emit_end(id=empty_parse_id)
        recorder.emit_process_env(
            environment.ExecutionEnvironment(
                fuchsia_dir="",
                out_dir="/out",
                test_json_file="/out/tests.json",
                disabled_ctf_tests_file="",
            )
        )
        recorder.emit_test_file_loaded([], "/out/tests.json")
        recorder.emit_test_file_loaded([], "")

        for idx, (start_ts, end_ts) in enumerate(
            (
                (-1e20, 100.0),
                (-1e308, 1e308),
                (float("nan"), 10.0),
                (10**400, 10**400 + 5),
            ),
            start=10,
        ):
            span_id = event.Id(idx)
            recorder._emit(
                event.Event(
                    id=span_id,
                    timestamp=start_ts,
                    starting=True,
                    payload=event.EventPayloadUnion(
                        parsing_file=event.FileParsingPayload(
                            f"file_{idx}.json", f"/tmp/file_{idx}.json"
                        )
                    ),
                )
            )
            recorder._emit(
                event.Event(id=span_id, timestamp=end_ts, ending=True)
            )

        bad_templates = (
            "fx test {bad_key}",
            "fx test {unclosed",
            "fx test {0}",
            "fx test {test_case.bad}",
            "fx test {test_case.__class__}",
            "fx test {test_case[bad]}",
            "fx test {test_case!r}",
            f"fx test {{test_case:{sys.maxsize}}}",
            "{test_case:1000000}",
        )
        for bad_template in bad_templates:
            recorder.emit_enumerate_test_cases(
                "extreme_suite", ["CaseA"], command_template=bad_template
            )

        recorder._emit(
            event.Event(id=event.GLOBAL_RUN_ID, timestamp=1e308, ending=True)
        )
        recorder.end()
        await printer_task

        rendered = output.getvalue()
        self.assertNotIn("\x1b[", rendered)
        self.assertNotIn("infs", rendered)
        self.assertNotIn("nans", rendered)
        self.assertIn(
            "Found 0 total tests in //out/default/tests.json", rendered
        )
        self.assertIn("Found 0 total tests in /out/tests.json", rendered)
        self.assertEqual(rendered.count("\nFound 0 total tests in \n"), 2)
        self.assertEqual(
            rendered.count('fx test extreme_suite --test-filter "CaseA"'),
            len(bad_templates),
        )

    @mock.patch.object(console, "os", autospec=True)
    async def test_relpath_value_error_falls_back_to_raw_file_path(
        self, mock_os: mock.MagicMock
    ) -> None:
        """Verify test_file_loaded falls back to file_path if os.path.relpath raises ValueError."""
        mock_os.path.relpath.side_effect = ValueError("cross-root")
        output, recorder, parsed_flags, printer_task = self._start_console(
            ["--no-status", "--no-style"], is_tty=False
        )
        self.assertFalse(parsed_flags.quiet)
        recorder.emit_init()
        recorder.emit_process_env(
            environment.ExecutionEnvironment(
                fuchsia_dir="/fuchsia",
                out_dir="/out",
                test_json_file="/other/tests.json",
                disabled_ctf_tests_file="",
            )
        )
        recorder.emit_test_file_loaded([], "/other/tests.json")
        recorder.emit_end()
        await printer_task

        self.assertIn(
            "Found 0 total tests in /other/tests.json", output.getvalue()
        )
