# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import contextlib
import io
import os
import tempfile
import unittest
from collections.abc import Sequence
from typing import Any
from unittest import mock

import agents.agents as agents_lib
import args
import config
import termout
from parameterized import parameterized

_EXISTING_FILE_SENTINEL = "<existing_file>"
_MISSING_FILE_SENTINEL = "<missing_file>"


class TestArgs(unittest.TestCase):
    _temp_dir: tempfile.TemporaryDirectory[str]
    _existing_file: str

    @classmethod
    def setUpClass(cls) -> None:
        super().setUpClass()
        cls._temp_dir = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls._temp_dir.cleanup)
        cls._existing_file = os.path.join(cls._temp_dir.name, "tempfile")
        with open(cls._existing_file, "w", encoding="utf-8"):
            pass

    def setUp(self) -> None:
        super().setUp()
        agent_vars = frozenset(agents_lib.get_agent_env_vars())
        clean_env = {k: v for k, v in os.environ.items() if k not in agent_vars}
        patcher = mock.patch.dict(os.environ, clean_env, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_empty(self) -> None:
        flags = args.parse_args([])
        self.assertSequenceEqual(flags.selection, [])
        self.assertIs(flags.output, False)
        flags.validate()
        self.assertTrue(flags.allow_empty_selection)

    @parameterized.expand(
        [
            (
                "allow_empty_selection",
                "--allow-empty-selection",
                "allow_empty_selection",
                True,
            ),
            (
                "allow_temporary_emulator",
                "--allow-temporary-emulator",
                "allow_temporary_emulator",
                True,
            ),
            ("preflight", "--preflight", "preflight", True),
            ("capture_syslog", "--capture-syslog", "capture_syslog", True),
            (
                "break_on_failure",
                "--break-on-failure",
                "break_on_failure",
                False,
            ),
            (
                "enable_debug_adapter",
                "--enable-debug-adapter",
                "enable_debug_adapter",
                False,
            ),
        ]
    )
    def test_boolean_optional_flags(
        self,
        _name: str,
        flag_name: str,
        attr_name: str,
        default_after_validate: bool,
    ) -> None:
        default_flags = args.parse_args([])
        default_flags.validate()
        self.assertIs(getattr(default_flags, attr_name), default_after_validate)

        if attr_name == "enable_debug_adapter":
            enabled_flags = args.parse_args(["--break-on-failure", flag_name])
        else:
            enabled_flags = args.parse_args([flag_name])
        enabled_flags.validate()
        self.assertIs(getattr(enabled_flags, attr_name), True)

        no_flag = f"--no-{flag_name.removeprefix('--')}"
        disabled_flags = args.parse_args([no_flag])
        disabled_flags.validate()
        self.assertIs(getattr(disabled_flags, attr_name), False)

    @parameterized.expand(
        [
            (
                "simple_with_status",
                ["--simple", "--status"],
                r"--simple is incompatible with --status",
            ),
            (
                "simple_with_style",
                ["--simple", "--style"],
                r"--simple is incompatible with --style",
            ),
            (
                "agent_output_with_status",
                ["--agent-output", "--status"],
                r"--agent-output is incompatible with --status",
            ),
            (
                "agent_output_with_style",
                ["--agent-output", "--style"],
                r"--agent-output is incompatible with --style",
            ),
            (
                "status_on_non_tty",
                ["--status"],
                r"Refusing to output interactive status to a non-TTY",
            ),
            (
                "device_with_host",
                ["--device", "--host"],
                r"--device is incompatible with --host",
            ),
            (
                "host_with_e2e",
                ["--host", "--e2e"],
                r"--host excludes E2E tests",
            ),
            (
                "host_with_only_e2e",
                ["--host", "--only-e2e"],
                r"--host excludes E2E tests",
            ),
            (
                "device_with_e2e",
                ["--device", "--e2e"],
                r"--device excludes E2E tests",
            ),
            (
                "device_with_only_e2e",
                ["--device", "--only-e2e"],
                r"--device excludes E2E tests",
            ),
            (
                "status_delay_too_small",
                ["--status-delay", ".00001"],
                r"--status-delay must be at least 0\.005",
            ),
            (
                "status_delay_nan",
                ["--status-delay", "nan"],
                r"--status-delay must be at least 0\.005",
            ),
            (
                "status_delay_inf",
                ["--status-delay", "inf"],
                r"--status-delay must be at least 0\.005",
            ),
            (
                "status_delay_neg_inf",
                ["--status-delay=-inf"],
                r"--status-delay must be at least 0\.005",
            ),
            (
                "status_lines_zero",
                ["--status-lines", "0"],
                r"--status-lines must be a positive number",
            ),
            (
                "status_lines_negative",
                ["--status-lines", "-1"],
                r"--status-lines must be a positive number",
            ),
            (
                "suggestion_count_negative",
                ["--suggestion-count", "-1"],
                r"--suggestion-count must be non-negative",
            ),
            (
                "count_zero",
                ["--count", "0"],
                r"--count must be a positive number",
            ),
            (
                "count_negative",
                ["--count", "-1"],
                r"--count must be a positive number",
            ),
            (
                "limit_negative",
                ["--limit", "-1"],
                r"--limit must be non-negative",
            ),
            (
                "offset_negative",
                ["--offset", "-1"],
                r"--offset must be non-negative",
            ),
            (
                "fuzzy_negative",
                ["--fuzzy", "-1"],
                r"--fuzzy must be non-negative",
            ),
            (
                "timeout_negative",
                ["--timeout", "-3"],
                r"--timeout must be non-negative",
            ),
            (
                "timeout_nan",
                ["--timeout", "nan"],
                r"--timeout must be non-negative",
            ),
            (
                "timeout_inf",
                ["--timeout", "inf"],
                r"--timeout must be non-negative",
            ),
            (
                "timeout_neg_inf",
                ["--timeout=-inf"],
                r"--timeout must be non-negative",
            ),
            (
                "timeout_grace_period_zero",
                ["--timeout-grace-period", "0"],
                r"--timeout-grace-period must be greater than 0",
            ),
            (
                "timeout_grace_period_negative",
                ["--timeout-grace-period", "-1"],
                r"--timeout-grace-period must be greater than 0",
            ),
            (
                "timeout_grace_period_nan",
                ["--timeout-grace-period", "nan"],
                r"--timeout-grace-period must be greater than 0",
            ),
            (
                "timeout_grace_period_inf",
                ["--timeout-grace-period", "inf"],
                r"--timeout-grace-period must be greater than 0",
            ),
            (
                "slow_negative",
                ["--slow", "-0.5"],
                r"--slow must be non-negative",
            ),
            (
                "slow_nan",
                ["--slow", "nan"],
                r"--slow must be non-negative",
            ),
            (
                "slow_inf",
                ["--slow", "inf"],
                r"--slow must be non-negative",
            ),
            (
                "replay_speed_zero",
                ["--replay-speed", "0"],
                r"--replay-speed must be a positive number",
            ),
            (
                "replay_speed_negative",
                ["--replay-speed", "-1"],
                r"--replay-speed must be a positive number",
            ),
            (
                "replay_speed_nan",
                ["--replay-speed", "nan"],
                r"--replay-speed must be a positive number",
            ),
            (
                "replay_speed_inf",
                ["--replay-speed", "inf"],
                r"--replay-speed must be a positive number",
            ),
            (
                "affected_since_empty",
                ["--affected-since="],
                r"--affected-since must be a non-empty git revision",
            ),
            (
                "affected_since_whitespace",
                ["--affected-since=   "],
                r"--affected-since must be a non-empty git revision",
            ),
            (
                "affected_since_leading_dash",
                ["--affected-since=-p"],
                r"--affected-since must be a non-empty git revision",
            ),
            (
                "affected_since_whitespace_leading_dash",
                ["--affected-since", " -p"],
                r"--affected-since must be a non-empty git revision",
            ),
            (
                "ffx_output_directory_file",
                ["--ffx-output-directory", _EXISTING_FILE_SENTINEL],
                r"--artifact-output-directory cannot be a file",
            ),
            (
                "artifact_output_directory_file",
                ["--artifact-output-directory", _EXISTING_FILE_SENTINEL],
                r"--artifact-output-directory cannot be a file",
            ),
            (
                "outdir_file",
                ["--outdir", _EXISTING_FILE_SENTINEL],
                r"--artifact-output-directory cannot be a file",
            ),
            (
                "parallel_zero",
                ["--parallel", "0"],
                r"--parallel must be a positive number",
            ),
            (
                "parallel_negative",
                ["--parallel", "-1"],
                r"--parallel must be a positive number",
            ),
            (
                "parallel_cases_negative",
                ["--parallel-cases", "-1"],
                r"--parallel-cases must be non-negative",
            ),
            (
                "malformed_env_var",
                ["-e", "abcd"],
                r'Environment variable "abcd" must be formatted as "name=value"',
            ),
            (
                "break_on_failure_with_host",
                ["--break-on-failure", "--host"],
                r"--break-on-failure and --breakpoint flags are not supported with host tests",
            ),
            (
                "breakpoint_with_host",
                ["--breakpoint", "test.cc:123", "--host"],
                r"--break-on-failure and --breakpoint flags are not supported with host tests",
            ),
            (
                "breakpoint_with_use_existing_debugger",
                ["--breakpoint", "test.cc:123", "--use-existing-debugger"],
                r"--breakpoint does not support --use-existing-debugger",
            ),
            (
                "use_existing_debugger_with_enable_debug_adapter",
                [
                    "--break-on-failure",
                    "--use-existing-debugger",
                    "--enable-debug-adapter",
                ],
                r"--enable-debug-adapter and --use-existing-debugger are mutually exclusive",
            ),
            (
                "use_existing_debugger_without_break_on_failure",
                ["--use-existing-debugger"],
                r"--break-on-failure must be set when passing --use-existing-debugger",
            ),
            (
                "enable_debug_adapter_without_debugger",
                ["--enable-debug-adapter"],
                r"--enable-debug-adapter must be used with either --breakpoint or --break-on-failure",
            ),
            (
                "debug_adapter_port_zero_without_enable",
                ["--debug-adapter-port", "0"],
                r"--enable-debug-adapter must be set when passing --debug-adapter-port",
            ),
            (
                "debug_adapter_port_zero_with_enable",
                [
                    "--break-on-failure",
                    "--enable-debug-adapter",
                    "--debug-adapter-port",
                    "0",
                ],
                r"--debug-adapter-port must be between 1 and 65535",
            ),
            (
                "debug_adapter_port_negative",
                [
                    "--break-on-failure",
                    "--enable-debug-adapter",
                    "--debug-adapter-port",
                    "-1",
                ],
                r"--debug-adapter-port must be between 1 and 65535",
            ),
            (
                "debug_adapter_port_above_max",
                [
                    "--break-on-failure",
                    "--enable-debug-adapter",
                    "--debug-adapter-port",
                    "65536",
                ],
                r"--debug-adapter-port must be between 1 and 65535",
            ),
            (
                "agent_debugging_with_no_break_on_failure",
                ["--agent-debugging-mode", "--no-break-on-failure"],
                r"--no-break-on-failure is incompatible with --agent-debugging-mode",
            ),
            (
                "agent_debugging_with_no_enable_debug_adapter",
                ["--agent-debugging-mode", "--no-enable-debug-adapter"],
                r"--no-enable-debug-adapter is incompatible with --agent-debugging-mode",
            ),
            (
                "remote_suggestion_builder_without_remote_suggestions",
                ["--remote-suggestion-builder", "core.x64"],
                r"--remote-suggestion-builder is only effective when --remote-suggestions is enabled",
            ),
            (
                "profiler_with_host",
                ["--profiler", "--host"],
                r"--profiler is not supported with host tests",
            ),
            (
                "profiler_with_list",
                ["--profiler", "--list"],
                r"--profiler is incompatible with --list",
            ),
            (
                "profiler_with_list_runtime_deps",
                ["--profiler", "--list-runtime-deps"],
                r"--profiler is incompatible with --list",
            ),
            (
                "profiler_with_show_affected_tests",
                ["--profiler", "--show-affected-tests"],
                r"--profiler is incompatible with --list",
            ),
            (
                "profiler_with_previous",
                ["--profiler", "-pr", "log"],
                r"--profiler is incompatible with --list",
            ),
            (
                "profiler_with_count_2",
                ["--profiler", "--count", "2"],
                r"fxbug\.dev/535175455",
            ),
            (
                "profiler_with_break_on_failure",
                ["--profiler", "--break-on-failure"],
                r"--profiler is incompatible with --break-on-failure",
            ),
            (
                "profiler_with_breakpoint",
                ["--profiler", "--breakpoint", "test.cc:123"],
                r"--profiler is incompatible with --break-on-failure",
            ),
            (
                "profiler_config_missing_file",
                [
                    "--profiler",
                    "--profiler-config",
                    _MISSING_FILE_SENTINEL,
                ],
                r"^Failed to read --profiler-config ",
            ),
        ]
    )
    @mock.patch.object(termout, "is_valid", return_value=False, autospec=True)
    def test_validation_errors(
        self,
        _name: str,
        arg_list: Sequence[str],
        expected_regex: str,
        _mock_termout: mock.MagicMock,
    ) -> None:
        resolved_args = [
            self._existing_file
            if a == _EXISTING_FILE_SENTINEL
            else (
                os.path.join(self._temp_dir.name, "missing.json")
                if a == _MISSING_FILE_SENTINEL
                else a
            )
            for a in arg_list
        ]
        flags = args.parse_args(resolved_args)
        with self.assertRaisesRegex(args.FlagError, expected_regex):
            flags.validate()

    @parameterized.expand(
        [
            ("timeout_zero", ["--timeout", "0"], "timeout", 0.0),
            (
                "parallel_cases_zero",
                ["--parallel-cases", "0"],
                "parallel_cases",
                0,
            ),
            ("limit_zero", ["--limit", "0"], "limit", 0),
            ("offset_zero", ["--offset", "0"], "offset", 0),
            ("fuzzy_zero", ["--fuzzy", "0"], "fuzzy", 0),
            ("slow_zero", ["--slow", "0"], "slow", 0.0),
            (
                "suggestion_count_zero",
                ["--suggestion-count", "0"],
                "suggestion_count",
                0,
            ),
            (
                "status_delay_min",
                ["--status-delay", "0.005"],
                "status_delay",
                0.005,
            ),
            ("status_lines_one", ["--status-lines", "1"], "status_lines", 1),
            (
                "debug_adapter_port_min",
                [
                    "--break-on-failure",
                    "--enable-debug-adapter",
                    "--debug-adapter-port",
                    "1",
                ],
                "debug_adapter_port",
                1,
            ),
            (
                "debug_adapter_port_max",
                [
                    "--break-on-failure",
                    "--enable-debug-adapter",
                    "--debug-adapter-port",
                    "65535",
                ],
                "debug_adapter_port",
                65535,
            ),
            (
                "affected_since_valid",
                ["--affected-since", "HEAD~2"],
                "affected_since",
                "HEAD~2",
            ),
            (
                "affected_since_whitespace_trimmed",
                ["--affected-since", " HEAD~2 "],
                "affected_since",
                "HEAD~2",
            ),
        ]
    )
    def test_valid_numeric_and_revision_boundaries(
        self,
        _name: str,
        arg_list: Sequence[str],
        attr_name: str,
        expected_val: Any,
    ) -> None:
        flags = args.parse_args(arg_list)
        flags.validate()
        self.assertEqual(getattr(flags, attr_name), expected_val)

    def test_gemini_analysis(self) -> None:
        flags = args.parse_args([])
        flags.validate()
        self.assertIsNone(flags.gemini_analysis)

        flags = args.parse_args(["--gemini-analysis"])
        flags.validate()
        self.assertEqual(flags.gemini_analysis, 1)

        for i in range(1, 4):
            flags = args.parse_args([f"--gemini-analysis={i}"])
            flags.validate()
            self.assertEqual(flags.gemini_analysis, i)

        for bad_cli in ("--gemini-analysis=0", "--gemini-analysis=5"):
            with self.assertRaises(argparse.ArgumentError):
                args.parse_args([bad_cli])

        flags = args.parse_args([])
        flags.gemini_analysis = 4
        with self.assertRaisesRegex(
            args.FlagError, r"--gemini-analysis must be between 1 and 3"
        ):
            flags.validate()

    def test_gemini_model_arg(self) -> None:
        flags = args.parse_args([])
        flags.validate()
        self.assertEqual(
            flags.gemini_model, "gemini-2.5-flash-lite-preview-09-2025"
        )

        flags = args.parse_args(["--gemini-model", "test-model"])
        flags.validate()
        self.assertEqual(flags.gemini_model, "test-model")

    def test_simple(self) -> None:
        flags = args.parse_args(["--simple"])
        flags.validate()
        self.assertIs(flags.style, False)
        self.assertIs(flags.status, False)

    def test_agent_detection(self) -> None:
        flags = args.parse_args([])
        flags.validate()
        self.assertIs(flags.simple, False)
        self.assertIs(flags.agent_output, False)

        flags = args.parse_args(["--quiet"])
        flags.validate()
        self.assertIs(flags.quiet, True)

        agent_vars = agents_lib.get_agent_env_vars()
        self.assertTrue(agent_vars)
        for var in agent_vars:
            with self.subTest(var=var), mock.patch.dict(
                os.environ, {var: "true"}
            ):
                detected = args.parse_args([])
                detected.validate()
                self.assertIs(detected.simple, True)
                self.assertIs(detected.agent_output, True)
                self.assertIs(detected.quiet, True)

                no_simple = args.parse_args(["--no-simple"])
                no_simple.validate()
                self.assertIs(no_simple.simple, False)

                no_agent_out = args.parse_args(["--no-agent-output"])
                no_agent_out.validate()
                self.assertIs(no_agent_out.agent_output, False)

    def test_json(self) -> None:
        flags = args.parse_args(["--json"])
        flags.validate()
        self.assertIs(flags.json, True)
        self.assertEqual(flags.logpath, args.LOG_TO_STDOUT_OPTION)

        flags = args.parse_args([])
        flags.validate()
        self.assertIs(flags.json, False)
        self.assertIsNone(flags.logpath)

    def test_save_log_path_to_file(self) -> None:
        log_ptr = os.path.join(self._temp_dir.name, "logpath_ptr")
        flags = args.parse_args(["--save-log-path-to-file", log_ptr])
        flags.validate()
        self.assertEqual(flags.save_log_path_to_file, log_ptr)

        flags = args.parse_args([])
        flags.validate()
        self.assertIsNone(flags.save_log_path_to_file)

    def test_e2e(self) -> None:
        flags = args.parse_args(["--only-e2e"])
        flags.validate()
        self.assertIs(flags.e2e, True)
        self.assertIs(flags.only_e2e, True)

    def test_deprecated_and_removed_flags(self) -> None:
        stderr_buf = io.StringIO()
        with contextlib.redirect_stderr(stderr_buf):
            flags = args.parse_args(["--use-test-pilot"])
            flags.validate()
        self.assertIn("deprecated", stderr_buf.getvalue())

        with self.assertRaises(argparse.ArgumentError):
            args.parse_args(["--no-use-test-pilot"])

    def test_profiler(self) -> None:
        flags = args.parse_args([])
        flags.validate()
        self.assertFalse(flags.profiler)
        self.assertIsNone(flags.profiler_config)
        self.assertSequenceEqual(flags.profiler_attach_args, [])
        self.assertSequenceEqual(flags.profiler_stop_args, [])

        flags = args.parse_args(["--profiler"])
        flags.validate()
        self.assertTrue(flags.profiler)
        self.assertSequenceEqual(flags.profiler_attach_args, [])
        self.assertSequenceEqual(flags.profiler_stop_args, [])

        flags = args.parse_args(["--profiler", "--dry"])
        flags.validate()
        self.assertTrue(flags.profiler)
        self.assertTrue(flags.dry)

        # --profiler-config is only read with --profiler, so it can live in
        # ~/.fxtestrc without affecting other runs.
        config_path = os.path.join(self._temp_dir.name, "profiler.json")
        args.parse_args(["--profiler-config", config_path]).validate()

        # Test arguments after `--` are kept separate from the profiler config.
        with open(config_path, "w", encoding="utf-8") as f:
            f.write(
                '{"attach": ["--sample-period-us", "1000"],'
                ' "stop": ["--output-format", "perfetto"]}'
            )
        flags = args.parse_args(
            [
                "--profiler",
                "--profiler-config",
                config_path,
                "my_test",
                "--",
                "--runs",
                "5",
            ]
        )
        flags.validate()
        self.assertTrue(flags.profiler)
        self.assertEqual(flags.profiler_config, config_path)
        self.assertSequenceEqual(
            flags.profiler_attach_args, ["--sample-period-us", "1000"]
        )
        self.assertSequenceEqual(
            flags.profiler_stop_args, ["--output-format", "perfetto"]
        )
        self.assertSequenceEqual(flags.extra_args, ["--runs", "5"])

        for contents, error in [
            ("not json", r"^Failed to read --profiler-config "),
            ('["--system-wide"]', r"^--profiler-config must be a JSON object"),
            ('{"launch": []}', r"^--profiler-config must be a JSON object"),
            (
                '{"attach": [1000]}',
                r'^--profiler-config "attach" must be a list',
            ),
            (
                '{"stop": "--abort"}',
                r'^--profiler-config "stop" must be a list',
            ),
            (
                '{"attach": ["--duration", "5"], "stop": ["--abort"]}',
                r"^--profiler-config cannot include --abort, --duration;",
            ),
        ]:
            with open(config_path, "w", encoding="utf-8") as f:
                f.write(contents)
            with self.assertRaisesRegex(args.FlagError, error):
                args.parse_args(
                    ["--profiler", "--profiler-config", config_path]
                ).validate()

    def test_expand_output_variable_and_idempotent_timestamp(self) -> None:
        # By default the expanded path ends in a timestamped subdirectory.
        flags = args.parse_args(["--outdir", "$FUCHSIA_OUT/test_out"])
        flags.validate()
        flags.update_artifacts_directory_with_out_path("out/default")
        assert flags.artifact_output_directory is not None
        self.assertEqual(
            os.path.dirname(flags.artifact_output_directory),
            "out/default/test_out",
        )

        flags = args.parse_args(
            ["--outdir", "${FUCHSIA_OUT}/test_out2", "--no-timestamp-artifacts"]
        )
        flags.validate()
        flags.update_artifacts_directory_with_out_path("out/default2")
        self.assertEqual(
            flags.artifact_output_directory, "out/default2/test_out2"
        )

        # Backslashes and $FUCHSIA_OUT inside path expand literally without
        # regex escape errors or double-expansion.
        tricky_path = r"out\1\u\x/$FUCHSIA_OUT"
        flags = args.parse_args(
            [
                "--outdir",
                "${FUCHSIA_OUT}/sub/$FUCHSIA_OUT",
                "--no-timestamp-artifacts",
            ]
        )
        flags.validate()
        flags.update_artifacts_directory_with_out_path(tricky_path)
        self.assertEqual(
            flags.artifact_output_directory,
            f"{tricky_path}/sub/{tricky_path}",
        )

        # Calling validate() multiple times with --timestamp-artifacts appends
        # the timestamp subdirectory only once.
        ts_flags = args.parse_args(
            ["--outdir", "out/artifacts", "--timestamp-artifacts"]
        )
        ts_flags.validate()
        first_dir = ts_flags.artifact_output_directory
        assert first_dir is not None
        self.assertNotEqual(first_dir, "out/artifacts")
        ts_flags.validate()
        self.assertEqual(ts_flags.artifact_output_directory, first_dir)

    @parameterized.expand(
        (
            ("timestamped by default", (), (), True),
            (
                "--no-timestamp-artifacts on the command line",
                ("--no-timestamp-artifacts",),
                (),
                False,
            ),
            (
                "--no-timestamp-artifacts in the config file",
                (),
                ("--no-timestamp-artifacts",),
                False,
            ),
            (
                "--timestamp-artifacts overrides the config file",
                ("--timestamp-artifacts",),
                ("--no-timestamp-artifacts",),
                True,
            ),
        )
    )
    def test_timestamp_artifacts(
        self,
        _unused_name: str,
        arguments: Sequence[str],
        config_arguments: Sequence[str],
        timestamped: bool,
    ) -> None:
        config_file = config.ConfigFile(
            "path", args.parse_args(config_arguments)
        )
        flags = args.parse_args(
            ["--outdir", "test_out", *arguments], config_file.default_flags
        )
        flags.validate()
        assert flags.artifact_output_directory is not None
        self.assertRegex(
            flags.artifact_output_directory,
            r"^test_out/\d{4}-\d{2}-\d{2}-\d{2}:\d{2}:\d{2}\.\d{6}$"
            if timestamped
            else r"^test_out$",
        )

    def test_default_merging_and_non_mutation(self) -> None:
        defaults = args.parse_args(
            [
                "--parallel=10",
                "--test-filter",
                "preset*",
                "-e",
                "FOO=1",
                "default_sel",
                "--",
                "--default-extra",
            ]
        )
        config_file = config.ConfigFile("path", defaults)

        flags = args.parse_args([], config_file.default_flags)
        self.assertEqual(flags.parallel, 10)
        self.assertSequenceEqual(flags.test_filter, ["preset*"])
        self.assertSequenceEqual(flags.env, ["FOO=1"])
        self.assertSequenceEqual(flags.selection, ["default_sel"])
        self.assertSequenceEqual(flags.extra_args, ["--default-extra"])

        # Mutating empty-CLI flags directly must not mutate config defaults.
        flags.test_filter.append("manual*")
        flags.env.append("K=V")
        flags.selection.append("extra_sel")
        flags.extra_args.append("--mutated-empty")
        self.assertSequenceEqual(defaults.test_filter, ["preset*"])
        self.assertSequenceEqual(defaults.env, ["FOO=1"])
        self.assertSequenceEqual(defaults.selection, ["default_sel"])
        self.assertSequenceEqual(defaults.extra_args, ["--default-extra"])

        # Extending or mutating parsed flags must not mutate config defaults.
        extended = args.parse_args(
            [
                "--parallel=1",
                "--test-filter",
                "extra*",
                "-e",
                "BAR=2",
                "more",
                "--",
                "--cli-extra",
            ],
            config_file.default_flags,
        )
        extended.test_filter.append("manual*")
        extended.extra_args.append("--mutated-extended")
        self.assertEqual(extended.parallel, 1)
        self.assertSequenceEqual(
            extended.test_filter, ["preset*", "extra*", "manual*"]
        )
        self.assertSequenceEqual(extended.env, ["FOO=1", "BAR=2"])
        self.assertSequenceEqual(extended.selection, ["default_sel", "more"])
        self.assertSequenceEqual(
            extended.extra_args,
            ["--default-extra", "--cli-extra", "--mutated-extended"],
        )
        self.assertSequenceEqual(defaults.test_filter, ["preset*"])
        self.assertSequenceEqual(defaults.env, ["FOO=1"])
        self.assertSequenceEqual(defaults.selection, ["default_sel"])
        self.assertSequenceEqual(defaults.extra_args, ["--default-extra"])

    def test_quiet_override(self) -> None:
        """You can override -q in a config file with --no-quiet on the command line."""
        config_file = config.ConfigFile("path", args.parse_args(["-q"]))
        flags = args.parse_args([], config_file.default_flags)
        self.assertIs(flags.quiet, True)
        flags = args.parse_args(["--no-quiet"], config_file.default_flags)
        self.assertIs(flags.quiet, False)

    def test_selections_after_test_filter(self) -> None:
        """Passing more selections after a --test-filter works."""
        flags = args.parse_args(["foo", "--test-filter", "some*", "bar"])
        flags.validate()
        self.assertSequenceEqual(flags.test_filter, ["some*"])
        self.assertSequenceEqual(flags.selection, ["foo", "bar"])

        flags = args.parse_args(
            [
                "foo",
                "--test-filter",
                "some*",
                "bar",
                "-a",
                "baz",
                "alpha",
                "--test-filter",
                "something*",
                "beta",
                "-c",
                "gamma.cm",
            ]
        )
        flags.validate()
        self.assertSequenceEqual(flags.test_filter, ["some*", "something*"])
        self.assertSequenceEqual(
            flags.selection,
            [
                "foo",
                "bar",
                "--and",
                "baz",
                "alpha",
                "beta",
                "--component",
                "gamma.cm",
            ],
        )

    def test_exact_after_selections(self) -> None:
        """Passing --exact after a selection works (including with --host/--device)."""
        flags = args.parse_args(
            ["-p", "foo", "-a", "-c", "bar", "--exact", "--device"]
        )
        flags.validate()
        self.assertIs(flags.exact, True)
        self.assertIs(flags.device, True)
        self.assertSequenceEqual(
            flags.selection,
            ["--package", "foo", "--and", "--component", "bar"],
        )

    def test_selection_equals_prefixes_and_short_clusters(self) -> None:
        """Dash-prefixed =val operands, abbreviations, and short clusters behave safely."""
        stdout_buf = io.StringIO()
        with contextlib.redirect_stdout(stdout_buf):
            self.assertSequenceEqual(
                args.parse_args(["--package=--and"]).selection,
                ["--package", "--and"],
            )
            self.assertSequenceEqual(
                args.parse_args(["-p=-a"]).selection,
                ["--package", "-a"],
            )
            self.assertSequenceEqual(
                args.parse_args(["--package=--help"]).selection,
                ["--package", "--help"],
            )
            dash_v = args.parse_args(["-p=-v"])
            self.assertSequenceEqual(dash_v.selection, ["--package", "-v"])
            self.assertIs(dash_v.verbose, False)
        self.assertEqual(stdout_buf.getvalue(), "")

        clustered_vp = args.parse_args(["-vp", "foo"])
        self.assertIs(clustered_vp.verbose, True)
        self.assertSequenceEqual(clustered_vp.selection, ["--package", "foo"])

        clustered_dp = args.parse_args(["-dp", "foo"])
        self.assertIs(clustered_dp.device, True)
        self.assertSequenceEqual(clustered_dp.selection, ["--package", "foo"])

        clustered_va = args.parse_args(["foo", "-va", "bar"])
        self.assertIs(clustered_va.verbose, True)
        self.assertSequenceEqual(
            clustered_va.selection, ["foo", "--and", "bar"]
        )

        # Wrapper alias -pr continues to work with allow_abbrev=False.
        self.assertEqual(
            args.parse_args(["-pr", "stats-analytics"]).previous,
            args.PrevOption.STATS_ANALYTICS,
        )

        for invalid_cli in (
            ["--and=foo"],
            ["-a=foo"],
            ["--pack", "foo"],
            ["--comp", "foo"],
            ["--an", "foo"],
            ["-pc", "foo"],
            ["-pa", "foo"],
            ["-pfoo"],
            ["--affected-since", "-a"],
            ["--test-filter", "-p", "my_test"],
            ["--logpath", "-c", "my_test"],
            ["--_fxtest-end-opt"],
        ):
            with self.subTest(invalid_cli=invalid_cli), self.assertRaises(
                argparse.ArgumentError
            ):
                args.parse_args(invalid_cli)

        # Selections after variadic/optional flags and literal stand-in values
        # on non-selection options are preserved without corruption.
        for cli_args, expected_logs, expected_sel in (
            (
                ["--min-severity-logs", "WARN", "-p", "my_pkg"],
                ("WARN",),
                ("--package", "my_pkg"),
            ),
            (
                ["--min-severity-logs", "WARN", "-p=my_pkg"],
                ("WARN",),
                ("--package", "my_pkg"),
            ),
            (
                ["--min-severity-logs", "-p", "my_pkg"],
                (),
                ("--package", "my_pkg"),
            ),
        ):
            with self.subTest(cli_args=cli_args):
                sev_flags = args.parse_args(cli_args)
                sev_flags.validate()
                self.assertSequenceEqual(
                    sev_flags.min_severity_logs, expected_logs
                )
                self.assertSequenceEqual(sev_flags.selection, expected_sel)

        gem_flags = args.parse_args(["--gemini-analysis", "-p", "my_pkg"])
        gem_flags.validate()
        self.assertEqual(gem_flags.gemini_analysis, 1)
        self.assertSequenceEqual(gem_flags.selection, ["--package", "my_pkg"])

        lit_flags = args.parse_args(
            [
                "--test-filter",
                "__PACKAGE_____",
                "--logpath",
                "__LITERAL_____x",
                "-e",
                "__AND_____=1",
                "--package=--_fxtest-end-opt",
            ]
        )
        lit_flags.validate()
        self.assertSequenceEqual(lit_flags.test_filter, ["__PACKAGE_____"])
        self.assertEqual(lit_flags.logpath, "__LITERAL_____x")
        self.assertSequenceEqual(lit_flags.env, ["__AND_____=1"])
        self.assertSequenceEqual(
            lit_flags.selection, ["--package", "--_fxtest-end-opt"]
        )

        clustered_ve = args.parse_args(["-ve", "__PACKAGE_____", "my_sel"])
        self.assertIs(clustered_ve.verbose, True)
        self.assertSequenceEqual(clustered_ve.env, ["__PACKAGE_____"])
        self.assertSequenceEqual(clustered_ve.selection, ["my_sel"])
        with self.assertRaisesRegex(
            args.FlagError,
            r'Environment variable "__PACKAGE_____" must be formatted as "name=value"',
        ):
            clustered_ve.validate()

    @parameterized.expand(
        [
            ("default is False", [], [], False),
            ("config file overrides output", [], ["--output"], True),
            ("-o shows output", ["-o"], [], True),
            ("--output shows output", ["--output"], [], True),
            ("--no-output hides output", ["--no-output"], [], False),
            (
                "--no-output overrides config",
                ["--no-output"],
                ["--output"],
                False,
            ),
            (
                "-o overrides --no-output config",
                ["-o"],
                ["--no-output"],
                True,
            ),
        ]
    )
    def test_output_toggle(
        self,
        _unused_name: str,
        arguments: list[str],
        config_arguments: list[str],
        expected_value: bool,
    ) -> None:
        config_file = config.ConfigFile(
            "path", args.parse_args(config_arguments)
        )
        flags = args.parse_args(arguments, config_file.default_flags)
        self.assertIs(flags.output, expected_value)

    @parameterized.expand(
        [
            ("<no arguments>", [], False, False),
            ("--break-on-failure", ["--break-on-failure"], True, True),
            ("--breakpoint", ["--breakpoint", "test.cc:123"], True, True),
            (
                "--break-on-failure --use-existing-debugger",
                ["--break-on-failure", "--use-existing-debugger"],
                True,
                False,
            ),
            (
                "--breakpoint --break-on-failure",
                ["--break-on-failure", "--breakpoint", "test.cc:123"],
                True,
                True,
            ),
        ]
    )
    def test_should_start_debugger(
        self,
        _unused_name: str,
        arguments: list[str],
        debugger_will_attach: bool,
        debugger_should_spawn: bool,
    ) -> None:
        flags = args.parse_args(arguments)
        flags.validate()
        self.assertEqual(flags.debugger_will_attach(), debugger_will_attach)
        self.assertEqual(flags.debugger_should_spawn(), debugger_should_spawn)

    def test_agent_debugging_mode(self) -> None:
        """Tests that --agent-debugging-mode implies --break-on-failure and --enable-debug-adapter."""
        flags = args.parse_args(["--agent-debugging-mode"])
        flags.validate()
        self.assertIs(flags.agent_debugging_mode, True)
        self.assertIs(flags.break_on_failure, True)
        self.assertIs(flags.enable_debug_adapter, True)

    def test_help_concise_vs_advanced(self) -> None:
        """Tests that --help hides advanced options while --help-advanced shows them."""
        always_present_args = (
            "--test-filter",
            "--output",
            "--help-advanced",
        )
        advanced_optional_args = (
            "--save-log-path-to-file",
            "--ffx-usb-socket-path",
            "--remote-suggestion-builder",
        )

        help_buf = io.StringIO()
        with (
            self.assertRaises(SystemExit) as cm,
            contextlib.redirect_stdout(help_buf),
        ):
            args.parse_args(["--help"])
        self.assertEqual(cm.exception.code, 0)
        help_output = help_buf.getvalue()

        for flag in always_present_args:
            self.assertIn(flag, help_output)
        for flag in advanced_optional_args:
            self.assertNotIn(flag, help_output)

        # Verify updated --previous and --exact help text.
        self.assertIn("stats-analytics", help_output)
        self.assertNotIn("incompatible with --host/--device", help_output)
        for opt in args.PrevOption:
            self.assertTrue(opt.help().endswith("."), opt)

        adv_buf = io.StringIO()
        with (
            self.assertRaises(SystemExit) as cm,
            contextlib.redirect_stdout(adv_buf),
        ):
            args.parse_args(["--help-advanced"])
        self.assertEqual(cm.exception.code, 0)
        adv_output = adv_buf.getvalue()

        for flag in always_present_args:
            self.assertIn(flag, adv_output)
        for flag in advanced_optional_args:
            self.assertIn(flag, adv_output)

    @mock.patch.dict(os.environ, {"COLUMNS": "80"})
    def test_help_output_size_within_antigravity_limit(self) -> None:
        """Tests that standard --help output does not exceed Antigravity's output limit."""
        help_buf = io.StringIO()
        with (
            self.assertRaises(SystemExit) as cm,
            contextlib.redirect_stdout(help_buf),
        ):
            args.parse_args(["--help"])
        self.assertEqual(cm.exception.code, 0)
        help_output = help_buf.getvalue()

        antigravity_max_output_bytes = 8192
        output_bytes = len(help_output.encode("utf-8"))
        self.assertLess(
            output_bytes,
            antigravity_max_output_bytes,
            f"--help output ({output_bytes} bytes) exceeds the Antigravity limit of "
            f"{antigravity_max_output_bytes} bytes. Consider marking new flags with adv_help().",
        )

    def test_temporary_target_flags_defaults_and_valid_values(self) -> None:
        default_flags = args.parse_args([])
        default_flags.validate()
        self.assertIs(
            default_flags.temporary_target_backend,
            args.TemporaryTargetBackend.EMU,
        )
        self.assertIs(
            default_flags.temporary_target_lifetime,
            args.TemporaryTargetLifetime.INVOCATION,
        )
        self.assertIsNone(default_flags.temporary_gce_name)
        self.assertIsNone(default_flags.temporary_gce_nested_virtualization)

        adv_buf = io.StringIO()
        with (
            self.assertRaises(SystemExit) as cm,
            contextlib.redirect_stdout(adv_buf),
        ):
            args.parse_args(["--help-advanced"])
        self.assertEqual(cm.exception.code, 0)
        adv_help = adv_buf.getvalue()
        self.assertIn("--temporary-target-lifetime", adv_help)
        self.assertIn("--temporary-target-backend=gce", adv_help)
        self.assertIn("--temporary-gce-nested-virtualization", adv_help)
        self.assertIn("127.0.0.1", adv_help)
        self.assertIn("Follow-up", adv_help)

        gce_flags = args.parse_args(
            [
                "--temporary-target-backend",
                "gce",
                "--temporary-target-lifetime",
                "session",
                "--temporary-gce-name",
                "a",
                "--temporary-gce-nested-virtualization",
            ]
        )
        gce_flags.validate()
        self.assertIs(
            gce_flags.temporary_target_backend,
            args.TemporaryTargetBackend.GCE,
        )
        self.assertIs(
            gce_flags.temporary_target_lifetime,
            args.TemporaryTargetLifetime.SESSION,
        )
        self.assertEqual(gce_flags.temporary_gce_name, "a")
        self.assertTrue(gce_flags.temporary_gce_nested_virtualization)

        max_len_name = "a" + "b" * 61 + "9"
        self.assertEqual(len(max_len_name), 63)
        max_flags = args.parse_args(
            [
                "--temporary-gce-name",
                max_len_name,
                "--no-temporary-gce-nested-virtualization",
            ]
        )
        max_flags.validate()
        self.assertEqual(max_flags.temporary_gce_name, max_len_name)
        self.assertFalse(max_flags.temporary_gce_nested_virtualization)

    @parameterized.expand(
        [
            ("invalid_backend", ["--temporary-target-backend", "unknown"]),
            ("invalid_lifetime", ["--temporary-target-lifetime", "forever"]),
        ]
    )
    def test_temporary_target_invalid_enum_choices(
        self, _name: str, cli_args: list[str]
    ) -> None:
        with self.assertRaises(argparse.ArgumentError):
            args.parse_args(cli_args)

    @parameterized.expand(
        [
            ("empty", ""),
            ("uppercase", "My-Vm"),
            ("leading_digit", "1vm"),
            ("leading_hyphen", "-vm"),
            ("trailing_hyphen", "vm-"),
            ("underscore", "my_vm"),
            ("space", "my vm"),
            ("too_long_64", "a" * 64),
        ]
    )
    def test_temporary_gce_name_invalid_rfc1035(
        self, _name: str, bad_name: str
    ) -> None:
        flags = args.parse_args([f"--temporary-gce-name={bad_name}"])
        with self.assertRaisesRegex(
            args.FlagError, r"--temporary-gce-name must be a valid RFC 1035"
        ):
            flags.validate()
