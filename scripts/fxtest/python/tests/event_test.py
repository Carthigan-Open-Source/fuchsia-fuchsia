# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import datetime
import sys
import unittest
from typing import Any
from unittest import mock

import dataparse
import environment
import event
import selection_types
import test_list_file
import tests_json_file
from parameterized import parameterized


class TestEvents(unittest.IsolatedAsyncioTestCase):
    def test_invalid_payload(self) -> None:
        """Test that EventPayloadUnion requires exactly one field set."""
        with self.assertRaisesRegex(ValueError, r"\[\]"):
            event.EventPayloadUnion()

        with self.assertRaisesRegex(
            ValueError, r"\['parse_flags', 'start_timestamp'\]"
        ):
            event.EventPayloadUnion(
                start_timestamp=10, parse_flags={"foo": "bar"}
            )

        empty_payload: dict[str, Any] = {}
        for bad_payload_dict in (
            empty_payload,
            {"unknown_future_field": 123},
            {"start_timestamp": 10.0, "build_targets": ["//foo"]},
        ):
            with self.subTest(bad_payload_dict=bad_payload_dict):
                with self.assertRaises(dataparse.DataParseError):
                    event.parse_payload(bad_payload_dict)
                with self.assertRaises(dataparse.DataParseError):
                    event.parse_event({"id": 1, "payload": bad_payload_dict})

    async def test_empty_run(self) -> None:
        """Test that a simple run consisting of start/stop is populated correctly."""
        recorder = event.EventRecorder()
        recorder.emit_init()
        recorder.emit_end(id=event.GLOBAL_RUN_ID)

        raw_events = [e async for e in recorder.iter()]
        events = [(e.id, e.starting, e.ending, e.payload) for e in raw_events]

        start_timestamp = recorder._system_time_start

        self.assertListEqual(
            events,
            [
                (
                    0,
                    True,
                    None,
                    event.EventPayloadUnion(start_timestamp=start_timestamp),
                ),
                (0, None, True, None),
            ],
        )
        self.assertEqual(
            raw_events[0].timestamp, recorder._monotonic_time_start
        )

    async def test_iter_direct_anext(self) -> None:
        """Test that EventRecorder.iter() supports direct anext() calls."""
        recorder = event.EventRecorder()
        recorder.emit_init()
        recorder.emit_end(id=event.GLOBAL_RUN_ID)

        iterator = recorder.iter()
        first = await anext(iterator)
        second = await anext(iterator)
        self.assertEqual(first.id, event.GLOBAL_RUN_ID)
        self.assertTrue(first.starting)
        self.assertEqual(second.id, event.GLOBAL_RUN_ID)
        self.assertTrue(second.ending)
        with self.assertRaises(StopAsyncIteration):
            await anext(iterator)
        # Subsequent anext() calls after exhaustion must immediately raise StopAsyncIteration.
        with self.assertRaises(StopAsyncIteration):
            await asyncio.wait_for(anext(iterator), timeout=1.0)

    async def test_empty_run_async(self) -> None:
        """Test a start/end run, but ensure that we receive at least one event asynchronously."""
        recorder = event.EventRecorder()
        recorder.emit_init()

        # Use this async condition to trigger writing the end event.
        # We trigger this condition after the first EventRecorder event is
        # returned. This means that the end event must be asynchronously queued
        # and read.
        wait_to_emit = asyncio.Event()

        async def emit_end_task() -> None:
            await wait_to_emit.wait()
            recorder.emit_end()

        task = asyncio.create_task(emit_end_task())

        events = []
        async for e in recorder.iter():
            events.append(e)
            wait_to_emit.set()

        await task

        self.assertEqual(len(events), 2)

    async def test_iter_queue_cleanup(self) -> None:
        """Test that iterating over EventRecorder cleans up its queue from _queues on completion."""
        recorder = event.EventRecorder()
        recorder.emit_init()
        self.assertEqual(len(recorder._queues), 0)

        async for _ in recorder.iter():
            self.assertEqual(len(recorder._queues), 1)
            recorder.emit_end()

        self.assertEqual(len(recorder._queues), 0)

    async def test_full_example(self) -> None:
        """Run through a representative example of events for fx test."""
        recorder = event.EventRecorder()
        recorder.emit_init()

        recorder.emit_load_config(
            "/home/.fxtestrc", {"style": False}, ["--no-style"]
        )
        recorder.emit_parse_flags({"test": True})
        recorder.emit_process_env(
            environment.ExecutionEnvironment(
                fuchsia_dir=".",
                out_dir=".",
                log_file=None,
                test_json_file=".",
                disabled_ctf_tests_file="",
            )
        )
        recorder.emit_artifact_directory_path("/tmp/artifacts")
        recorder.emit_artifact_directory_path(None)
        recorder.emit_instruction_message("This is just a test")
        recorder.emit_info_message("About to do testing")
        recorder.emit_warning_message("Still about to test, but in yellow")
        recorder.emit_verbatim_message("Print verbatim stuff")
        build_id = recorder.emit_build_start(["//test:one"])
        recorder.emit_end(id=build_id)
        preflight_id = recorder.emit_event_group(
            "Preflight checks", queued_events=2, hide_children=True
        )
        pre_id_1 = recorder.emit_program_start(
            "check", ["--one"], parent=preflight_id
        )
        pre_id_2 = recorder.emit_program_start(
            "check", ["--two"], parent=preflight_id
        )
        recorder.emit_program_output(
            pre_id_1, "Check OK", event.ProgramOutputStream.STDOUT
        )
        recorder.emit_program_output(
            pre_id_2,
            "Check warning, but still OK",
            event.ProgramOutputStream.STDERR,
        )
        recorder.emit_program_termination(pre_id_1, 0)
        recorder.emit_program_termination(
            pre_id_2, 1, "Had a check error, continuing..."
        )
        recorder.emit_end(id=preflight_id)
        parse_id = recorder.emit_start_file_parsing(
            "tests.json", "/home/tests.json"
        )
        recorder.emit_end(id=parse_id)
        recorder.emit_test_file_loaded(
            [
                tests_json_file.TestEntry(
                    tests_json_file.TestSection(
                        "my-test", "//src/my-test", "linux"
                    )
                ),
                tests_json_file.TestEntry(
                    tests_json_file.TestSection(
                        "other-test", "//src/other-test", "linux"
                    )
                ),
            ],
            "/home/tests.json",
        )
        recorder.emit_test_selections(
            selection_types.TestSelections(
                selected=[
                    test_list_file.Test(
                        tests_json_file.TestEntry(
                            tests_json_file.TestSection(
                                "my-test", "//src/my-test", "linux"
                            )
                        ),
                        test_list_file.TestListEntry("my-test", []),
                    ),
                ],
                selected_but_not_run=[],
                best_score={
                    "my-test": 1,
                    "other-test": 0,
                },
                group_matches=[],
                fuzzy_distance_threshold=3,
            )
        )
        test_group_id = recorder.emit_test_group(2)
        suite_id = recorder.emit_test_suite_started(
            "my-test", hermetic=True, parent=test_group_id
        )
        recorder.emit_test_suite_ended(
            suite_id, event.TestSuiteStatus.PASSED, None
        )
        host_suite_id = recorder.emit_test_suite_started(
            "my-host-test", hermetic=False, parent=test_group_id, is_host=True
        )
        recorder.emit_test_suite_ended(
            host_suite_id, event.TestSuiteStatus.PASSED, "All cases passed"
        )
        recorder.emit_end(id=test_group_id)
        recorder.emit_enumerate_test_cases(
            "my-test",
            ["CaseOne", "CaseTwo"],
            "fx test {test_name} -- --gtest_filter={test_case}",
        )
        recorder.emit_end()

        events = [e async for e in recorder.iter()]
        rendered_lines = [recorder.event_string(e) for e in events]
        self.assertTrue(
            any(
                "Artifact directory path: /tmp/artifacts" in line
                for line in rendered_lines
            )
        )
        self.assertTrue(
            any(
                "Artifact directory path: <none>" in line
                for line in rendered_lines
            )
        )

        for e, string_output in zip(events, rendered_lines, strict=True):
            self.assertNotIn(
                "BUG",
                string_output,
                f"Bug found in event output: {string_output}",
            )
            if e.starting:
                self.assertIn(
                    ":S]",
                    string_output,
                    f"Expected S marker: {string_output}",
                )
            if e.ending:
                self.assertIn(
                    ":E]",
                    string_output,
                    f"Expected E marker: {string_output}",
                )
            if not e.starting and not e.ending and e.id is not None:
                self.assertIn(
                    ":I]",
                    string_output,
                    f"Expected I marker: {string_output}",
                )
            if e.id is None:
                self.assertIn(
                    "[_______]",
                    string_output,
                    f"Expected blank id line: {string_output}",
                )

            if e.id is not None:
                id_format = f"[{e.id:05}:"
                self.assertIn(id_format, string_output)

        round_trip_events = [
            event.parse_event(event.serialize_event(e)) for e in events
        ]
        self.assertListEqual(events, round_trip_events)

        hidden_test_group = event.TestGroupPayload(3)
        hidden_test_group.hide_children = True
        hidden_payload = event.EventPayloadUnion(test_group=hidden_test_group)
        reparsed_payload = event.parse_payload(
            event.serialize_payload(hidden_payload)
        )
        self.assertIsNotNone(reparsed_payload.test_group)
        assert reparsed_payload.test_group is not None
        self.assertIsInstance(
            reparsed_payload.test_group, event.TestGroupPayload
        )
        self.assertTrue(reparsed_payload.test_group.hide_children)

    async def test_emit_test_selections_disjoint_sets(self) -> None:
        """Verify selected, selected_but_not_run, and not_selected are pairwise disjoint."""

        def make_test(name: str, path: str) -> test_list_file.Test:
            return test_list_file.Test(
                tests_json_file.TestEntry(
                    tests_json_file.TestSection(
                        name, f"//src:{name}", "linux", path=path
                    )
                ),
                test_list_file.TestListEntry(name, []),
            )

        recorder = event.EventRecorder()
        recorder.emit_init()
        recorder.emit_test_selections(
            selection_types.TestSelections(
                selected=[
                    make_test("selected_suite", "host_x64/selected_suite"),
                    make_test("dup_suite", "host_x64/dup_suite_v1"),
                    make_test(
                        "unscored_selected", "host_x64/unscored_selected"
                    ),
                ],
                selected_but_not_run=[
                    make_test("dup_suite", "host_x64/dup_suite_v2"),
                    make_test("omitted_suite", "host_x64/omitted_suite"),
                    make_test("unscored_omitted", "host_x64/unscored_omitted"),
                ],
                best_score={
                    "selected_suite": 0,
                    "dup_suite": 0,
                    "omitted_suite": 1,
                    "unselected_suite": 5,
                },
                group_matches=[],
                fuzzy_distance_threshold=3,
            )
        )
        recorder.emit_end()

        events = [e async for e in recorder.iter()]
        selection_events = [
            e.payload.test_selections
            for e in events
            if e.payload is not None and e.payload.test_selections is not None
        ]
        self.assertEqual(len(selection_events), 1)
        sel_payload = selection_events[0]
        self.assertEqual(
            sel_payload.selected,
            {"selected_suite": 0, "dup_suite": 0, "unscored_selected": 0},
        )
        self.assertEqual(
            sel_payload.selected_but_not_run,
            {"omitted_suite": 1, "unscored_omitted": 0},
        )
        self.assertEqual(sel_payload.not_selected, {"unselected_suite": 5})
        self.assertTrue(
            set(sel_payload.selected).isdisjoint(
                sel_payload.selected_but_not_run
            )
        )
        self.assertTrue(
            set(sel_payload.selected).isdisjoint(sel_payload.not_selected)
        )
        self.assertTrue(
            set(sel_payload.selected_but_not_run).isdisjoint(
                sel_payload.not_selected
            )
        )

    def test_event_string_extreme_timestamps_and_malformed_command_template(
        self,
    ) -> None:
        """Verify event_string clamps extreme/bool timestamps and maybe_format_command validates templates."""
        recorder = event.EventRecorder()
        recorder._system_time_start = 1_700_000_000.0
        recorder._monotonic_time_start = 500.0
        expected_start_prefix = datetime.datetime.fromtimestamp(
            1_700_000_000.0
        ).strftime("%Y-%m-%d %H:%M:%S.%f")
        expected_plus_two_prefix = datetime.datetime.fromtimestamp(
            1_700_000_002.0
        ).strftime("%Y-%m-%d %H:%M:%S.%f")
        self.assertTrue(
            recorder.event_string(
                event.Event(id=event.Id(1), timestamp=502.0)
            ).startswith(expected_plus_two_prefix)
        )
        for bool_ts in (True, False):
            bool_formatted = recorder.event_string(
                event.Event(id=event.Id(1), timestamp=bool_ts)
            )
            self.assertTrue(bool_formatted.startswith(expected_start_prefix))

        for ts in (
            1e20,
            -1e20,
            1e308,
            10**400,
            float("inf"),
            float("-inf"),
            float("nan"),
        ):
            formatted = recorder.event_string(
                event.Event(id=event.Id(1), timestamp=ts)
            )
            self.assertIn("[00001:I]", formatted)

        recorder._system_time_start = 1e20
        epoch_fallback = recorder.event_string(
            event.Event(id=event.Id(2), timestamp=10**400)
        )
        self.assertIn("[00002:I]", epoch_fallback)

        self.assertIsNone(
            event.EnumerateTestCasesPayload(
                "my_suite", ["CaseA"], command_template=None
            ).maybe_format_command("my_suite", "CaseA")
        )
        self.assertEqual(
            event.EnumerateTestCasesPayload(
                "my_suite",
                ["CaseA"],
                command_template="fx test {test_name} -- --gtest_filter={test_case}",
            ).maybe_format_command("my_suite", "CaseA"),
            "fx test my_suite -- --gtest_filter=CaseA",
        )
        self.assertEqual(
            event.EnumerateTestCasesPayload(
                "my_suite",
                ["CaseA"],
                command_template="{{lit}} {test_name} --test-filter {test_case}",
            ).maybe_format_command("my_suite", "CaseA"),
            "{lit} my_suite --test-filter CaseA",
        )
        for bad_template in (
            "fx test {bad_key}",
            "fx test {0}",
            "fx test {}",
            "fx test {unclosed",
            "fx test single }",
            "fx test {test_case.missing}",
            "fx test {test_case.__class__}",
            "fx test {test_case[0]}",
            "fx test {test_case!r}",
            f"fx test {{test_case:{sys.maxsize}}}",
            "{test_case:1000000}",
        ):
            with self.subTest(bad_template=bad_template):
                payload = event.EnumerateTestCasesPayload(
                    "my_suite", ["CaseA"], command_template=bad_template
                )
                self.assertIsNone(
                    payload.maybe_format_command("my_suite", "CaseA")
                )


class TestProgramExecutionPayload(unittest.TestCase):
    def test_to_formatted_command_line(self) -> None:
        self.assertEqual(
            event.ProgramExecutionPayload(
                "fx", ["--dir", "/out", "build"], {}
            ).to_formatted_command_line(),
            "fx --dir /out build",
        )
        # The absolute path to the program is shortened, but not its flags.
        self.assertEqual(
            event.ProgramExecutionPayload(
                "/fuchsia/out/default/host-tools/ffx",
                ["target", "list", "/abs/arg"],
                {},
            ).to_formatted_command_line(),
            "ffx target list /abs/arg",
        )


class TestEventSpan(unittest.IsolatedAsyncioTestCase):
    def _create_event_span(
        self, payload: event.EventPayloadUnion | None
    ) -> event.EventSpan:
        e = event.Event(
            id=event.Id(1), timestamp=0, starting=True, payload=payload
        )
        return event.EventSpan(start_time=0, start_event=e)

    @parameterized.expand(
        [
            ("none_payload", None, event.EventStatCategory.OTHERS),
            (
                "parsing_file",
                event.EventPayloadUnion(
                    parsing_file=event.FileParsingPayload("name", "path")
                ),
                event.EventStatCategory.PARSING,
            ),
            (
                "test_suite_started",
                event.EventPayloadUnion(
                    test_suite_started=event.TestSuiteStartedPayload(
                        "testsuiteA"
                    )
                ),
                event.EventStatCategory.TESTING,
            ),
            (
                "build_targets",
                event.EventPayloadUnion(build_targets=["//foo"]),
                event.EventStatCategory.BUILDING,
            ),
            (
                "event_group",
                event.EventPayloadUnion(
                    event_group=event.EventGroupPayload("group")
                ),
                event.EventStatCategory.IGNORE,
            ),
            (
                "test_group",
                event.EventPayloadUnion(test_group=event.TestGroupPayload(1)),
                event.EventStatCategory.IGNORE,
            ),
            (
                "direct_host_tools_dldist",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "/fuchsia/out/default/host-tools/dldist",
                        ["-v", "--needle", "my_test", "--input", "/tmp/in.txt"],
                        {},
                    )
                ),
                event.EventStatCategory.SEARCHING,
            ),
            (
                "fx_dldist_with_global_flags",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "/fuchsia/scripts/fx",
                        ["--dir", "out/default", "dldist", "--needle", "foo"],
                        {},
                    )
                ),
                event.EventStatCategory.SEARCHING,
            ),
            (
                "fx_search_tests",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "fx",
                        ["-t", "emu", "search-tests", "--color", "foo"],
                        {},
                    )
                ),
                event.EventStatCategory.SEARCHING,
            ),
            (
                "direct_search_tests",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "/fuchsia/tools/devshell/contrib/search-tests",
                        ["foo"],
                        {},
                    )
                ),
                event.EventStatCategory.SEARCHING,
            ),
            (
                "legacy_dldist_in_flags",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "cmd", ["--flag", "dldist"], {}
                    )
                ),
                event.EventStatCategory.SEARCHING,
            ),
            (
                "fx_build",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "fx", ["--dir=out/default", "build", "//src:foo"], {}
                    )
                ),
                event.EventStatCategory.BUILDING,
            ),
            (
                "fx_dir_named_serve_build_not_ignored",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "fx", ["--dir", "/tmp/serve", "build", "//src:foo"], {}
                    )
                ),
                event.EventStatCategory.BUILDING,
            ),
            (
                "fx_serve_with_path_and_global_flags",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "/fuchsia/scripts/fx",
                        ["--dir", "out/default", "-t", "emu", "serve"],
                        {},
                    )
                ),
                event.EventStatCategory.IGNORE,
            ),
            (
                "fx_serve_updates",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "fx", ["serve-updates", "-v"], {}
                    )
                ),
                event.EventStatCategory.IGNORE,
            ),
            (
                "direct_ffx_repo_server_foreground",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "/fuchsia/out/default/host-tools/ffx",
                        [
                            "-t",
                            "emu",
                            "--config",
                            "k=v",
                            "repository",
                            "server",
                            "start",
                            "--foreground",
                        ],
                        {},
                    )
                ),
                event.EventStatCategory.IGNORE,
            ),
            (
                "fx_ffx_repo_server_foreground",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "fx",
                        [
                            "--dir",
                            "out/default",
                            "ffx",
                            "--target=emu",
                            "repository",
                            "server",
                            "start",
                            "--foreground",
                        ],
                        {},
                    )
                ),
                event.EventStatCategory.IGNORE,
            ),
            (
                "direct_ffx_test_run_with_global_flags",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "/fuchsia/out/default/host-tools/ffx",
                        [
                            "-t",
                            "emu",
                            "--config",
                            "test.experimental=true",
                            "test",
                            "run",
                            "fuchsia-pkg://fuchsia.com/foo#meta/foo.cm",
                        ],
                        {},
                    )
                ),
                event.EventStatCategory.TESTING,
            ),
            (
                "fx_ffx_test_run",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "fx",
                        [
                            "-t",
                            "emu",
                            "ffx",
                            "test",
                            "run",
                            "fuchsia-pkg://fuchsia.com/foo#meta/foo.cm",
                        ],
                        {},
                    )
                ),
                event.EventStatCategory.TESTING,
            ),
            (
                "generic_command_others",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "cmd", ["--flag"], {}
                    )
                ),
                event.EventStatCategory.OTHERS,
            ),
            (
                "fx_double_dash_after_bool_flag",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "fx", ["-x", "--", "build", "//src:foo"], {}
                    )
                ),
                event.EventStatCategory.BUILDING,
            ),
            (
                "fx_double_dash_stops_flag_scanning",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "fx", ["-x", "--", "-v", "build"], {}
                    )
                ),
                event.EventStatCategory.OTHERS,
            ),
            (
                "fx_dangling_value_flag",
                event.EventPayloadUnion(
                    program_execution=event.ProgramExecutionPayload(
                        "fx", ["--dir"], {}
                    )
                ),
                event.EventStatCategory.OTHERS,
            ),
        ]
    )
    def test_classify_event_payload(
        self,
        _name: str,
        payload: event.EventPayloadUnion | None,
        expected: event.EventStatCategory,
    ) -> None:
        """Test that classify categorizes payloads and command invocations accurately."""
        self.assertEqual(self._create_event_span(payload).category, expected)

    async def test_event_recorder_iter_does_not_drop_concurrent_events(
        self,
    ) -> None:
        """Test that events emitted while an iterator is being initialized are not dropped."""
        recorder = event.EventRecorder()
        recorder.emit_init()

        orig_queue_cls = asyncio.Queue

        def queue_factory(*args: Any, **kwargs: Any) -> asyncio.Queue[Any]:
            q: asyncio.Queue[Any] = orig_queue_cls(*args, **kwargs)
            # Emitted while initializing the iterator before the queue is registered in _queues.
            recorder.emit_info_message("concurrent event")
            return q

        with mock.patch.object(
            event, "asyncio", autospec=True, spec_set=True
        ) as mock_asyncio:
            mock_asyncio.Queue.side_effect = queue_factory
            it = recorder.iter()
            recorder.emit_end()
            received = [e async for e in it]

        # The concurrent event must NOT be lost!
        messages = tuple(
            e.payload.user_message.value
            for e in received
            if e.payload and e.payload.user_message
        )
        self.assertIn("concurrent event", messages)
