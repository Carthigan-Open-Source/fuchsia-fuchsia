#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build_lib.py and fint_build.py."""

import contextlib
import io
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import time
import unittest
from collections.abc import Generator
from typing import Any
from unittest import mock
from unittest.mock import MagicMock

from build.scripts import signal_utils
from tools.integration.fint import build_lib, fint_build, protobuf_support

# Keep protobuf_support ahead of google.protobuf when isort sorts imports, so
# the vendored protobuf wheel is bootstrapped before importing protobuf modules.
# isort: split

from google.protobuf import json_format, text_format
from tools.integration.fint.proto import (
    build_artifacts_pb2,
    context_pb2,
    static_pb2,
)


class SpecificationsParserTest(unittest.TestCase):
    """Tests the parsing of protobuf specifications."""

    def test_parse_specs(self) -> None:
        """Verifies that static_pb2 textproto parsing works correctly."""
        static_text = 'incremental: true\nninja_targets: "target1"\nninja_targets: "target2"\n'
        static_spec = static_pb2.Static()
        text_format.Merge(static_text, static_spec)
        self.assertTrue(static_spec.incremental)
        self.assertEqual(
            list(static_spec.ninja_targets), ["target1", "target2"]
        )


class LoadJsonDictTest(unittest.TestCase):
    """Tests load_json_dict helper."""

    def test_valid_dict(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            file_path = pathlib.Path(temp_dir) / "test.json"
            file_path.write_text('{"key": "value", "count": 42}')
            data = build_lib.load_json_dict(file_path)
            self.assertEqual(data, {"key": "value", "count": 42})

    def test_error_cases(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            cases = [
                ("list.json", "[1, 2, 3]", "Warning: Expected JSON object"),
                (
                    "str.json",
                    '"just a string"',
                    "Warning: Expected JSON object",
                ),
                (
                    "corrupt.json",
                    "{broken json",
                    "Warning: Failed to read JSON",
                ),
                ("missing.json", None, "Warning: Failed to read JSON"),
            ]
            for filename, content, expected_warn in cases:
                with self.subTest(filename=filename):
                    file_path = temp_path / filename
                    if content is not None:
                        file_path.write_text(content)
                    f = io.StringIO()
                    with contextlib.redirect_stderr(f):
                        data = build_lib.load_json_dict(file_path)
                    self.assertIsNone(data)
                    self.assertIn(expected_warn, f.getvalue())


class ParseNinjaActionMetricsTest(unittest.TestCase):
    """Tests parse_ninja_action_metrics helper."""

    def test_parse_ninja_action_metrics(self) -> None:
        cases: list[
            tuple[str, build_lib.JSONValue, int, int, dict[str, int]]
        ] = [
            (
                "valid_dict",
                {
                    "initial_actions": 100,
                    "final_actions": 50,
                    "action_counts": {"ACTION": 10, "CXX": 40},
                },
                100,
                50,
                {"ACTION": 10, "CXX": 40},
            ),
            ("empty_dict", {}, 0, 0, {}),
            (
                "malformed_numeric",
                {
                    "initial_actions": "not_an_int",
                    "final_actions": None,
                    "action_counts": {"ACTION": "bad", "CXX": 20},
                },
                0,
                0,
                {"CXX": 20},
            ),
            (
                "non_dict_action_counts",
                {"action_counts": [1, 2, 3]},
                0,
                0,
                {},
            ),
            ("non_dict_data", [1, 2, 3], 0, 0, {}),
        ]
        for name, data, exp_init, exp_final, exp_counts in cases:
            with self.subTest(name=name):
                with contextlib.redirect_stderr(io.StringIO()):
                    metrics = build_lib.parse_ninja_action_metrics(data)
                self.assertEqual(metrics.initial_actions, exp_init)
                self.assertEqual(metrics.final_actions, exp_final)
                self.assertEqual(dict(metrics.actions_by_type), exp_counts)


class BuildArtifactsTest(unittest.TestCase):
    """Tests the produce_build_artifacts method on BuildContext."""

    def test_produce_build_artifacts(self) -> None:
        """Verifies that produce_build_artifacts successfully writes build_artifacts.json."""
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            artifact_dir = temp_path / "artifact"
            build_dir.mkdir()
            artifact_dir.mkdir()

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(
                build_dir=str(build_dir),
                artifact_dir=str(artifact_dir),
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(
                static_spec=static_spec,
                context_spec=context_spec,
                host=host,
                verbose=False,
            )

            ctx.produce_build_artifacts(42)
            manifest_path = artifact_dir / build_lib.BUILD_ARTIFACTS_JSON
            self.assertTrue(manifest_path.exists())

            # Load and verify content
            manifest_content = json.loads(manifest_path.read_text())
            self.assertEqual(manifest_content.get("ninjaDurationSeconds"), 42)

    def test_produce_build_artifacts_with_failure(self) -> None:
        """Verifies that produce_build_artifacts successfully writes build_artifacts.json with a failure_summary."""
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            artifact_dir = temp_path / "artifact"
            build_dir.mkdir()
            artifact_dir.mkdir()

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(
                build_dir=str(build_dir),
                artifact_dir=str(artifact_dir),
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(
                static_spec=static_spec,
                context_spec=context_spec,
                host=host,
                verbose=False,
            )

            ctx.produce_build_artifacts(42, failure_summary="test failure")
            manifest_path = artifact_dir / build_lib.BUILD_ARTIFACTS_JSON
            self.assertTrue(manifest_path.exists())

            # Load and verify content
            manifest_content = json.loads(manifest_path.read_text())
            self.assertEqual(manifest_content.get("ninjaDurationSeconds"), 42)
            self.assertEqual(
                manifest_content.get("failureSummary"), "test failure"
            )

    def test_produce_build_artifacts_with_debug_symbols(self) -> None:
        """Verifies that produce_build_artifacts copies debug_symbols.json and populates log_files."""
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            artifact_dir = temp_path / "artifact"
            build_dir.mkdir()
            artifact_dir.mkdir()

            # Create fake debug_symbols.json inside build_dir/debug_symbols
            debug_symbols_dir = build_dir / "debug_symbols"
            debug_symbols_dir.mkdir()
            manifest_src = debug_symbols_dir / "debug_symbols.json"
            manifest_src.write_text("[]")

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(
                build_dir=str(build_dir),
                artifact_dir=str(artifact_dir),
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(
                static_spec=static_spec,
                context_spec=context_spec,
                host=host,
                verbose=False,
            )

            ctx.produce_build_artifacts(42)

            manifest_path = artifact_dir / build_lib.BUILD_ARTIFACTS_JSON
            self.assertTrue(manifest_path.exists())

            # Verify debug_symbols.json was copied
            symbols_dest = artifact_dir / "debug_symbols.json"
            self.assertTrue(symbols_dest.exists())
            self.assertEqual(symbols_dest.read_text(), "[]")

            # Load and verify content
            manifest_content = json.loads(manifest_path.read_text())
            self.assertEqual(manifest_content.get("ninjaDurationSeconds"), 42)
            self.assertIn(
                "debug_symbols.json", manifest_content.get("logFiles", {})
            )
            self.assertEqual(
                manifest_content.get("logFiles", {}).get("debug_symbols.json"),
                str(symbols_dest),
            )

    @mock.patch.object(subprocess, "run")
    def test_produce_build_artifacts_with_ninja_traces(
        self, mock_run: mock.Mock
    ) -> None:
        """Verifies that produce_build_artifacts generates and copies ninja traces."""
        mock_run.return_value.returncode = 0
        mock_run.return_value.stdout = ""
        mock_run.return_value.stderr = ""
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            checkout_dir = temp_path / "checkout"
            build_dir = checkout_dir / "out" / "default"
            artifact_dir = temp_path / "artifact"
            checkout_dir.mkdir()
            build_dir.mkdir(parents=True)
            artifact_dir.mkdir()

            # Create fake raw ninja_build_trace.json.gz
            raw_trace = build_dir / build_lib.NINJA_BUILD_TRACE_GZ
            raw_trace.write_text("raw-trace-content")

            # Create fake tool paths file to provide ninjatrace_prebuilt and buildstats_prebuilt
            # using relative paths starting with ../.. from build_dir
            tool_paths_file = build_dir / build_lib.TOOL_PATHS_JSON
            tool_paths_file.write_text(
                json.dumps(
                    [
                        {
                            "name": "ninjatrace_prebuilt",
                            "path": "../../prebuilt/tools/ninjatrace/linux-x64/ninjatrace",
                            "os": "linux",
                            "cpu": "x64",
                        },
                        {
                            "name": "buildstats_prebuilt",
                            "path": "../../prebuilt/tools/buildstats/linux-x64/buildstats",
                            "os": "linux",
                            "cpu": "x64",
                        },
                    ]
                )
            )

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(
                checkout_dir=str(checkout_dir),
                build_dir=str(build_dir),
                artifact_dir=str(artifact_dir),
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(
                static_spec=static_spec,
                context_spec=context_spec,
                host=host,
                verbose=False,
            )

            executed_cmds: list[list[str]] = []

            # We must stub subprocess.run to touch the files they generate, since they are mocked
            def side_effect(
                cmd: list[str],
            ) -> subprocess.CompletedProcess[bytes]:
                executed_cmds.append(cmd)
                if "ninjatrace" in cmd[0]:
                    (build_dir / build_lib.NINJATRACE_JSON_GZ).write_text(
                        "processed-trace"
                    )
                elif "buildstats" in cmd[0]:
                    (build_dir / build_lib.BUILDSTATS_JSON_GZ).write_text(
                        "processed-stats"
                    )
                return subprocess.CompletedProcess(cmd, 0)

            mock_run.side_effect = side_effect

            ctx.produce_build_artifacts(42)

            # Verify that ninjatrace and buildstats tools were resolved relative to build_dir
            expected_ninjatrace_tool = str(
                build_dir
                / "../../prebuilt/tools/ninjatrace/linux-x64/ninjatrace"
            )
            expected_buildstats_tool = str(
                build_dir
                / "../../prebuilt/tools/buildstats/linux-x64/buildstats"
            )
            self.assertEqual(executed_cmds[0][0], expected_ninjatrace_tool)
            self.assertEqual(executed_cmds[1][0], expected_buildstats_tool)

            # Verify that ninjatrace.json.gz was copied to artifact_dir
            trace_dest = artifact_dir / build_lib.NINJATRACE_JSON_GZ
            self.assertTrue(trace_dest.exists())
            self.assertEqual(trace_dest.read_text(), "processed-trace")

            # Verify that buildstats.json.gz was copied to artifact_dir
            stats_dest = artifact_dir / build_lib.BUILDSTATS_JSON_GZ
            self.assertTrue(stats_dest.exists())
            self.assertEqual(stats_dest.read_text(), "processed-stats")

            # Verify that ninjatrace_json_files list is populated in the manifest
            manifest_path = artifact_dir / build_lib.BUILD_ARTIFACTS_JSON
            manifest_content = json.loads(manifest_path.read_text())
            self.assertEqual(
                manifest_content.get("ninjatraceJsonFiles"),
                [str(trace_dest)],
            )

            # Verify that buildstats_json_files list is populated in the manifest
            self.assertEqual(
                manifest_content.get("buildstatsJsonFiles"),
                [str(stats_dest)],
            )

    @mock.patch.object(subprocess, "run")
    def test_produce_build_artifacts_with_subbuild_ninja_traces(
        self, mock_run: mock.Mock
    ) -> None:
        """Verifies that subbuild traces are merged with ninjatrace tool resolved relative to build_dir."""
        mock_run.return_value.returncode = 0
        mock_run.return_value.stdout = ""
        mock_run.return_value.stderr = ""
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            checkout_dir = temp_path / "checkout"
            build_dir = checkout_dir / "out" / "default"
            artifact_dir = temp_path / "artifact"
            checkout_dir.mkdir()
            build_dir.mkdir(parents=True)
            artifact_dir.mkdir()

            # Create raw trace, ninja_subbuilds.json, and the ninjatrace2json.py script
            raw_trace = build_dir / build_lib.NINJA_BUILD_TRACE_GZ
            raw_trace.write_text("raw-trace-content")

            subbuilds_json = build_dir / "ninja_subbuilds.json"
            subbuilds_json.write_text("[]")

            ninjatrace2json_script = (
                checkout_dir / build_lib.NINJATRACE2JSON_PY_RELATIVE_PATH
            )
            ninjatrace2json_script.parent.mkdir(parents=True, exist_ok=True)
            ninjatrace2json_script.write_text("#!/usr/bin/env python3\n")

            tool_paths_file = build_dir / build_lib.TOOL_PATHS_JSON
            tool_paths_file.write_text(
                json.dumps(
                    [
                        {
                            "name": "ninjatrace_prebuilt",
                            "path": "../../prebuilt/tools/ninjatrace/linux-x64/ninjatrace",
                            "os": "linux",
                            "cpu": "x64",
                        },
                    ]
                )
            )

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(
                checkout_dir=str(checkout_dir),
                build_dir=str(build_dir),
                artifact_dir=str(artifact_dir),
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(
                static_spec=static_spec,
                context_spec=context_spec,
                host=host,
                verbose=False,
            )

            executed_cmds: list[list[str]] = []

            def side_effect(
                cmd: list[str],
            ) -> subprocess.CompletedProcess[bytes]:
                executed_cmds.append(cmd)
                if "ninjatrace" in cmd[0]:
                    (build_dir / build_lib.NINJATRACE_JSON_GZ).write_text(
                        "processed-trace"
                    )
                return subprocess.CompletedProcess(cmd, 0)

            mock_run.side_effect = side_effect

            ctx.produce_build_artifacts(42)

            # Step 1: raw ninjatrace prebuilt
            expected_ninjatrace_tool = str(
                build_dir
                / "../../prebuilt/tools/ninjatrace/linux-x64/ninjatrace"
            )
            self.assertEqual(executed_cmds[0][0], expected_ninjatrace_tool)

            # Step 3: ninjatrace2json.py merging subbuild traces
            self.assertEqual(len(executed_cmds), 2)
            merge_cmd = executed_cmds[1]
            self.assertIn("--ninjatrace-path", merge_cmd)
            idx = merge_cmd.index("--ninjatrace-path")
            self.assertEqual(merge_cmd[idx + 1], expected_ninjatrace_tool)

    def test_produce_build_artifacts_with_ninja_traces_missing_tool_paths(
        self,
    ) -> None:
        """Verifies that a warning is logged when raw trace exists but tool_paths is missing."""
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            artifact_dir = temp_path / "artifact"
            build_dir.mkdir()
            artifact_dir.mkdir()

            # Create raw trace but NO tool_paths.json
            raw_trace = build_dir / build_lib.NINJA_BUILD_TRACE_GZ
            raw_trace.write_text("raw-trace-content")

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(
                build_dir=str(build_dir),
                artifact_dir=str(artifact_dir),
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(
                static_spec=static_spec,
                context_spec=context_spec,
                host=host,
                verbose=False,
            )

            # Execution should succeed, but print warning using contextlib redirect_stderr
            f = io.StringIO()
            with contextlib.redirect_stderr(f):
                ctx.produce_build_artifacts(42)

            self.assertIn(
                "Warning: Skipping Ninja trace analysis: tool_paths.json is missing or empty.",
                f.getvalue(),
            )

    def test_produce_build_artifacts_with_ninja_traces_missing_ninjatrace_tool(
        self,
    ) -> None:
        """Verifies that a warning is logged when raw trace exists but ninjatrace tool is missing."""
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            artifact_dir = temp_path / "artifact"
            build_dir.mkdir()
            artifact_dir.mkdir()

            # Create raw trace
            raw_trace = build_dir / build_lib.NINJA_BUILD_TRACE_GZ
            raw_trace.write_text("raw-trace-content")

            # Create a non-empty tool_paths.json list missing ninjatrace_prebuilt
            tool_paths_file = build_dir / build_lib.TOOL_PATHS_JSON
            tool_paths_file.write_text(
                json.dumps(
                    [
                        {
                            "name": "some_other_tool",
                            "path": "prebuilt/some_other_tool",
                            "os": "linux",
                            "cpu": "x64",
                        }
                    ]
                )
            )

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(
                build_dir=str(build_dir),
                artifact_dir=str(artifact_dir),
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(
                static_spec=static_spec,
                context_spec=context_spec,
                host=host,
                verbose=False,
            )

            # Execution should succeed, but print warning using contextlib redirect_stderr
            f = io.StringIO()
            with contextlib.redirect_stderr(f):
                ctx.produce_build_artifacts(42)

            self.assertIn(
                "Warning: Skipping Ninja trace analysis: ninjatrace_prebuilt tool path not found in tool paths.",
                f.getvalue(),
            )

    def test_resolve_targets_generated_sources_warning_missing(self) -> None:
        """Verifies a warning is logged when include_generated_sources is enabled but generated_sources.json is missing."""
        static_spec = static_pb2.Static(include_generated_sources=True)
        context_spec = context_pb2.Context(
            checkout_dir="fake_checkout", build_dir="fake_dir"
        )
        host = build_lib.HostProperties(os="linux", cpu="x64")
        ctx = build_lib.BuildContext(static_spec, context_spec, host)

        f = io.StringIO()
        with contextlib.redirect_stderr(f):
            targets = list(ctx._generated_source_targets())

        self.assertEqual(targets, [])
        self.assertIn(
            "Warning: include_generated_sources is enabled, but generated_sources.json is missing on disk.",
            f.getvalue(),
        )

    def test_resolve_targets_prebuilt_binaries_warning_missing(self) -> None:
        """Verifies a warning is logged when include_prebuilt_binary_manifests is enabled but prebuilt_binaries.json is missing."""
        static_spec = static_pb2.Static(include_prebuilt_binary_manifests=True)
        context_spec = context_pb2.Context(
            checkout_dir="fake_checkout", build_dir="fake_dir"
        )
        host = build_lib.HostProperties(os="linux", cpu="x64")
        ctx = build_lib.BuildContext(static_spec, context_spec, host)

        f = io.StringIO()
        with contextlib.redirect_stderr(f):
            targets = list(ctx._prebuilt_binary_manifests())

        self.assertEqual(targets, [])
        self.assertIn(
            f"Warning: include_prebuilt_binary_manifests is enabled, but {build_lib.PREBUILT_BINARY_SETS_JSON} is missing on disk.",
            f.getvalue(),
        )

    def test_produce_build_artifacts_action_metrics(self) -> None:
        """Verifies that produce_build_artifacts populates ninjaActionMetrics from custom path or default build_dir."""
        cases = [
            ("custom_path", True),
            ("default_path", False),
        ]
        for name, use_custom_path in cases:
            with self.subTest(name=name):
                with tempfile.TemporaryDirectory() as temp_dir:
                    temp_path = pathlib.Path(temp_dir)
                    build_dir = temp_path / "build"
                    artifact_dir = temp_path / "artifact"
                    build_dir.mkdir()
                    artifact_dir.mkdir()

                    if use_custom_path:
                        metrics_dir = temp_path / "ninja_logs"
                        metrics_dir.mkdir()
                        metrics_file = (
                            metrics_dir / build_lib.NINJA_ACTION_METRICS_JSON
                        )
                        explicit_arg = metrics_file
                    else:
                        metrics_file = (
                            build_dir / build_lib.NINJA_ACTION_METRICS_JSON
                        )
                        explicit_arg = None

                    metrics_file.write_text(
                        json.dumps(
                            {
                                "initial_actions": 120,
                                "final_actions": 60,
                                "action_counts": {
                                    "ACTION": 10,
                                    "CXX": 45,
                                    "LINK": 5,
                                },
                            }
                        )
                    )

                    ctx = build_lib.BuildContext(
                        static_spec=static_pb2.Static(),
                        context_spec=context_pb2.Context(
                            build_dir=str(build_dir),
                            artifact_dir=str(artifact_dir),
                        ),
                        host=build_lib.HostProperties(os="linux", cpu="x64"),
                        verbose=False,
                    )
                    ctx.produce_build_artifacts(
                        42, ninja_action_metrics_path=explicit_arg
                    )

                    manifest_path = (
                        artifact_dir / build_lib.BUILD_ARTIFACTS_JSON
                    )
                    self.assertTrue(manifest_path.exists())

                    manifest_content = json.loads(manifest_path.read_text())
                    metrics = manifest_content.get("ninjaActionMetrics", {})
                    self.assertEqual(metrics.get("initialActions"), 120)
                    self.assertEqual(metrics.get("finalActions"), 60)
                    self.assertEqual(
                        metrics.get("actionsByType"),
                        {"ACTION": 10, "CXX": 45, "LINK": 5},
                    )


class ResolveAffectedTestNamesTest(unittest.TestCase):
    """Tests the resolve_affected_test_names function."""

    def test_resolve_affected_test_names(self) -> None:
        specs = [
            build_lib.TestSpec(
                label="//src/foo:foo_test(//build/toolchain/fuchsia:x64)",
                os="fuchsia",
                cpu="x64",
                path="",
                name="fuchsia-pkg://fuchsia.com/foo#meta/foo.cm",
                package_label="//src/foo:foo_pkg(//build/toolchain/fuchsia:x64)",
            ),
            build_lib.TestSpec(
                label="@@//src/bar:bar_test",
                os="linux",
                cpu="x64",
                path="host_x64/bar_test",
                name="host_x64/bar_test",
                source_label="//src/bar:bar_test",
            ),
            build_lib.TestSpec(
                label="//src/recovery/simulator:recovery_simulator_boot_test(//build/toolchain/fuchsia:x64)",
                os="fuchsia",
                cpu="x64",
                path="",
                name="recovery_simulator_boot_test",
            ),
            build_lib.TestSpec(
                label="@@//src/recovery/simulator:recovery_simulator_serial_test",
                os="linux",
                cpu="x64",
                path="",
                name="//src/recovery/simulator:recovery_simulator_serial_test",
                source_label="//src/recovery/simulator:recovery_simulator_serial_test",
            ),
        ]
        cases: list[tuple[str, list[str], list[str]]] = [
            (
                "exact label",
                ["//src/foo:foo_test(//build/toolchain/fuchsia:x64)"],
                ["fuchsia-pkg://fuchsia.com/foo#meta/foo.cm"],
            ),
            (
                "package label without toolchain",
                ["//src/foo:foo_pkg"],
                ["fuchsia-pkg://fuchsia.com/foo#meta/foo.cm"],
            ),
            (
                "bazel source label",
                ["//src/bar:bar_test"],
                ["host_x64/bar_test"],
            ),
            (
                "test name",
                ["host_x64/bar_test"],
                ["host_x64/bar_test"],
            ),
            (
                "never affected",
                ["//src/recovery/simulator:recovery_simulator_boot_test"],
                [],
            ),
            (
                "never affected bazel",
                ["@@//src/recovery/simulator:recovery_simulator_serial_test"],
                [],
            ),
            (
                "unknown label passes through",
                ["//src/unknown:test"],
                ["//src/unknown:test"],
            ),
            (
                "duplicates removed",
                ["//src/foo:foo_test", "//src/foo:foo_pkg"],
                ["fuchsia-pkg://fuchsia.com/foo#meta/foo.cm"],
            ),
        ]
        for name, labels, expected in cases:
            with self.subTest(name=name):
                self.assertEqual(
                    build_lib.resolve_affected_test_names(specs, labels),
                    expected,
                )


class FindAffectedTestsTest(unittest.TestCase):
    """Tests the _find_affected_tests method on BuildContext."""

    def _make_ctx(
        self,
        temp_path: pathlib.Path,
        changed_files: list[str],
    ) -> build_lib.BuildContext:
        build_dir = temp_path / "build"
        artifact_dir = temp_path / "artifact"
        checkout_dir = temp_path / "checkout"
        for d in (build_dir, artifact_dir, checkout_dir):
            d.mkdir()
        (build_dir / build_lib.TESTS_JSON).write_text(
            json.dumps(
                [
                    {
                        "test": {
                            "label": "//src/foo:foo_test(//build/toolchain/fuchsia:x64)",
                            "name": "foo_test",
                            "os": "fuchsia",
                            "cpu": "x64",
                        }
                    }
                ]
            )
        )
        context_spec = context_pb2.Context(
            build_dir=str(build_dir),
            artifact_dir=str(artifact_dir),
            checkout_dir=str(checkout_dir),
            changed_files=[
                context_pb2.Context.ChangedFile(path=f) for f in changed_files
            ],
        )
        return build_lib.BuildContext(
            static_pb2.Static(),
            context_spec,
            build_lib.HostProperties(os="linux", cpu="x64"),
        )

    @mock.patch.object(subprocess, "run")
    def test_success(self, mock_run: MagicMock) -> None:
        files_list_contents: list[str] = []

        def fake_run(cmd: list[str], **kwargs: Any) -> MagicMock:
            files_list = next(
                a for a in cmd if a.startswith("--files-list=")
            ).removeprefix("--files-list=")
            files_list_contents.append(pathlib.Path(files_list).read_text())
            return MagicMock(
                returncode=0,
                stdout=json.dumps(
                    {
                        "test_targets": [
                            {"label": "//src/foo:foo_test", "env": "device"},
                        ],
                        "build_not_affected": False,
                    }
                ),
                stderr="",
            )

        mock_run.side_effect = fake_run
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            ctx = self._make_ctx(
                temp_path, ["src/foo/foo.cc", "src/foo/BUILD.gn"]
            )
            result = build_lib.BuildExecution(command=["ninja"])
            ctx._find_affected_tests(result)

            self.assertEqual(result.affected_tests, ["foo_test"])
            self.assertFalse(result.build_not_affected)
            self.assertEqual(
                files_list_contents, ["src/foo/foo.cc\nsrc/foo/BUILD.gn\n"]
            )
            cmd = mock_run.call_args.args[0]
            self.assertEqual(
                cmd[:4],
                [
                    str(temp_path / "checkout" / "build" / "api" / "client"),
                    "--build-dir",
                    str(temp_path / "build"),
                    "affected_tests",
                ],
            )
            self.assertEqual(cmd[-1], "--format=json")
            self.assertTrue(mock_run.call_args.kwargs.get("capture_output"))
            self.assertTrue(mock_run.call_args.kwargs.get("text"))
            self.assertEqual(mock_run.call_args.kwargs.get("encoding"), "utf-8")
            self.assertEqual(mock_run.call_args.kwargs.get("errors"), "replace")
            # The temporary changed files list should be cleaned up.
            self.assertEqual(list((temp_path / "artifact").iterdir()), [])

    @mock.patch.object(subprocess, "run")
    def test_success_forwards_stderr_without_printing_stdout(
        self, mock_run: MagicMock
    ) -> None:
        mock_run.return_value = MagicMock(
            returncode=0,
            stdout=json.dumps(
                {
                    "test_targets": [{"label": "//src/foo:foo_test"}],
                    "build_not_affected": False,
                }
            ),
            stderr="WARNING: diagnostic on stderr\n",
        )
        fake_out = io.StringIO()
        fake_err = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as temp_dir,
            contextlib.redirect_stdout(fake_out),
            contextlib.redirect_stderr(fake_err),
        ):
            ctx = self._make_ctx(pathlib.Path(temp_dir), ["src/foo/foo.cc"])
            result = build_lib.BuildExecution(command=["ninja"])
            ctx._find_affected_tests(result)

        self.assertEqual(result.affected_tests, ["foo_test"])
        self.assertEqual(fake_err.getvalue(), "WARNING: diagnostic on stderr\n")
        self.assertNotIn("test_targets", fake_out.getvalue())

    @mock.patch.object(subprocess, "run")
    def test_build_not_affected(self, mock_run: MagicMock) -> None:
        mock_run.return_value = MagicMock(
            returncode=0,
            stdout=json.dumps({"test_targets": [], "build_not_affected": True}),
            stderr="",
        )
        with tempfile.TemporaryDirectory() as temp_dir:
            ctx = self._make_ctx(pathlib.Path(temp_dir), ["README.md"])
            result = build_lib.BuildExecution(command=["ninja"])
            ctx._find_affected_tests(result)
            self.assertEqual(result.affected_tests, [])
            self.assertTrue(result.build_not_affected)

    @mock.patch.object(subprocess, "run")
    def test_no_changed_files(self, mock_run: MagicMock) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            ctx = self._make_ctx(pathlib.Path(temp_dir), [])
            result = build_lib.BuildExecution(command=["ninja"])
            ctx._find_affected_tests(result)
            mock_run.assert_not_called()
            self.assertEqual(result.affected_tests, [])
            self.assertFalse(result.build_not_affected)

    @mock.patch.object(subprocess, "run")
    def test_tool_failure(self, mock_run: MagicMock) -> None:
        mock_run.return_value = MagicMock(returncode=1, stdout="", stderr="")
        with tempfile.TemporaryDirectory() as temp_dir:
            ctx = self._make_ctx(pathlib.Path(temp_dir), ["src/foo/foo.cc"])
            result = build_lib.BuildExecution(command=["ninja"])
            with self.assertRaises(RuntimeError) as err_ctx:
                ctx._find_affected_tests(result)
        self.assertEqual(
            str(err_ctx.exception), "affected_tests failed with exit code 1"
        )

    @mock.patch.object(subprocess, "run")
    def test_tool_failure_includes_and_forwards_stderr(
        self, mock_run: MagicMock
    ) -> None:
        stderr_text = (
            "Traceback (most recent call last):\n"
            "RuntimeError: bazel query timed out after 300s\n"
        )
        mock_run.return_value = MagicMock(
            returncode=2,
            stdout="",
            stderr=stderr_text,
        )
        fake_err = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as temp_dir,
            contextlib.redirect_stderr(fake_err),
        ):
            ctx = self._make_ctx(pathlib.Path(temp_dir), ["src/foo/foo.cc"])
            result = build_lib.BuildExecution(command=["ninja"])
            with self.assertRaises(RuntimeError) as err_ctx:
                ctx._find_affected_tests(result)

        self.assertEqual(fake_err.getvalue(), stderr_text)
        self.assertEqual(
            str(err_ctx.exception),
            "affected_tests failed with exit code 2:\n"
            "Traceback (most recent call last):\n"
            "RuntimeError: bazel query timed out after 300s",
        )

    @mock.patch.object(subprocess, "run")
    def test_tool_failure_omits_stdout_from_error_but_forwards_to_stderr(
        self, mock_run: MagicMock
    ) -> None:
        for stdout_text in (
            "unexpected stdout output\n",
            "unexpected stdout output",
        ):
            with self.subTest(stdout=stdout_text):
                mock_run.return_value = MagicMock(
                    returncode=1,
                    stdout=stdout_text,
                    stderr="",
                )
                fake_err = io.StringIO()
                with (
                    tempfile.TemporaryDirectory() as temp_dir,
                    contextlib.redirect_stderr(fake_err),
                ):
                    ctx = self._make_ctx(
                        pathlib.Path(temp_dir), ["src/foo/foo.cc"]
                    )
                    result = build_lib.BuildExecution(command=["ninja"])
                    with self.assertRaises(RuntimeError) as err_ctx:
                        ctx._find_affected_tests(result)

                self.assertEqual(
                    fake_err.getvalue(), "unexpected stdout output\n"
                )
                self.assertEqual(
                    str(err_ctx.exception),
                    "affected_tests failed with exit code 1",
                )

    @mock.patch.object(subprocess, "run")
    @mock.patch.object(build_lib, "check_ninja_noop", return_value=(0, None))
    @mock.patch.object(build_lib, "run_gn_check", return_value=(0, None))
    def test_post_ninja_checks_propagates_affected_tests_stderr(
        self,
        mock_gn_check: MagicMock,
        mock_noop: MagicMock,
        mock_run: MagicMock,
    ) -> None:
        # Omit trailing newline to verify newline termination when forwarding.
        mock_run.return_value = MagicMock(
            returncode=1,
            stdout="",
            stderr="RuntimeError: bazel query failed with returncode 2",
        )
        fake_err = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as temp_dir,
            contextlib.redirect_stderr(fake_err),
        ):
            temp_path = pathlib.Path(temp_dir)
            ctx = self._make_ctx(temp_path, ["src/foo/foo.cc"])
            result = build_lib.BuildExecution(command=["ninja"])
            with mock.patch.object(
                build_lib.BuildContext, "_export_debug_symbols"
            ):
                ctx._run_post_ninja_checks(
                    result, ["default"], temp_path / "build" / "stamp"
                )
        self.assertEqual(
            fake_err.getvalue(),
            "RuntimeError: bazel query failed with returncode 2\n"
            "[fint_build.py] Error: affected_tests failed with exit code 1\n",
        )
        self.assertEqual(result.exit_code, 1)
        self.assertEqual(
            result.failure_summary,
            "Failed to find affected tests: "
            "affected_tests failed with exit code 1:\n"
            "RuntimeError: bazel query failed with returncode 2",
        )

    @mock.patch.object(build_lib, "check_ninja_noop", return_value=(0, None))
    @mock.patch.object(build_lib, "run_gn_check", return_value=(0, None))
    def test_failure_sets_failure_summary(
        self, mock_gn_check: MagicMock, mock_noop: MagicMock
    ) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            ctx = self._make_ctx(temp_path, ["src/foo/foo.cc"])
            result = build_lib.BuildExecution(command=["ninja"])
            with (
                mock.patch.object(
                    build_lib.BuildContext, "_export_debug_symbols"
                ),
                mock.patch.object(
                    build_lib.BuildContext,
                    "_find_affected_tests",
                    side_effect=RuntimeError("boom"),
                ),
            ):
                ctx._run_post_ninja_checks(
                    result, ["default"], temp_path / "build" / "stamp"
                )
            self.assertEqual(result.exit_code, 1)
            self.assertEqual(
                result.failure_summary, "Failed to find affected tests: boom"
            )

    @mock.patch.object(build_lib, "check_ninja_noop", return_value=(0, None))
    @mock.patch.object(build_lib, "run_gn_check", return_value=(0, None))
    def test_export_debug_symbols_failure_sets_failure_summary(
        self, mock_gn_check: MagicMock, mock_noop: MagicMock
    ) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            ctx = self._make_ctx(temp_path, ["src/foo/foo.cc"])
            result = build_lib.BuildExecution(command=["ninja"])
            with mock.patch.object(
                build_lib.BuildContext,
                "_export_debug_symbols",
                side_effect=RuntimeError(
                    "export_last_build_debug_symbols failed with exit code 1"
                ),
            ):
                ctx._run_post_ninja_checks(
                    result, ["default"], temp_path / "build" / "stamp"
                )
            self.assertEqual(result.exit_code, 1)
            self.assertEqual(
                result.failure_summary,
                "Failed to export debug symbols: export_last_build_debug_symbols failed with exit code 1",
            )

    def test_produce_build_artifacts_includes_affected_tests(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            ctx = self._make_ctx(temp_path, [])
            ctx.produce_build_artifacts(
                42,
                affected_tests=["foo_test", "bar_test"],
                build_not_affected=True,
            )
            manifest = json.loads(
                (
                    temp_path / "artifact" / build_lib.BUILD_ARTIFACTS_JSON
                ).read_text()
            )
            self.assertEqual(
                manifest["affectedTests"], ["foo_test", "bar_test"]
            )
            self.assertTrue(manifest["buildNotAffected"])


class ExportDebugSymbolsTest(unittest.TestCase):
    """Tests the _export_debug_symbols method on BuildContext."""

    def test_should_export_breakpad_symbols(self) -> None:
        """Verifies that should_export_breakpad_symbols handles whitespace and formatting robustly."""
        test_cases: list[tuple[list[str], bool]] = [
            (["output_breakpad_syms=true"], True),
            (["output_breakpad_syms = true"], True),
            (["output_breakpad_syms=True"], True),
            (["  output_breakpad_syms  =  true  "], True),
            (["output_breakpad_syms=false"], False),
            (["output_breakpad_syms = false"], False),
            (["other_arg=true"], False),
            ([], False),
        ]
        for gn_args, expected in test_cases:
            with self.subTest(gn_args=gn_args):
                static_spec = static_pb2.Static(gn_args=gn_args)
                context_spec = context_pb2.Context()
                host = build_lib.HostProperties(os="linux", cpu="x64")
                ctx = build_lib.BuildContext(static_spec, context_spec, host)
                self.assertEqual(ctx.should_export_breakpad_symbols, expected)

    @mock.patch.object(subprocess, "run")
    def test_export_debug_symbols_success(self, mock_run: mock.Mock) -> None:
        """Verifies successful invocation of export_last_build_debug_symbols command."""
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            checkout_dir = temp_path / "checkout"
            build_dir.mkdir()
            checkout_dir.mkdir()

            # Test using the spaces-formatted GN argument used in production infra
            static_spec = static_pb2.Static(
                gn_args=["output_breakpad_syms = true"]
            )
            context_spec = context_pb2.Context(
                build_dir=str(build_dir),
                checkout_dir=str(checkout_dir),
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(
                static_spec, context_spec, host, verbose=False
            )

            mock_run.return_value = MagicMock(returncode=0, stderr="")

            ctx._export_debug_symbols(targets=["default"])

            mock_run.assert_called_once_with(
                [
                    str(checkout_dir / "build" / "api" / "client"),
                    "--build-dir",
                    str(build_dir),
                    "export_last_build_debug_symbols",
                    f"--output-dir={build_dir / 'debug_symbols'}",
                    "--with-breakpad-symbols",
                ],
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
            self.assertTrue((build_dir / "debug_symbols").is_dir())

    @mock.patch.object(subprocess, "run")
    def test_export_debug_symbols_success_forwards_stderr(
        self, mock_run: mock.Mock
    ) -> None:
        """Verifies stderr diagnostics are forwarded even when export succeeds."""
        mock_run.return_value = MagicMock(
            returncode=0,
            stderr="WARNING: Ignoring breakpad symbol generation.\n",
        )
        fake_err = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as temp_dir,
            contextlib.redirect_stderr(fake_err),
        ):
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            checkout_dir = temp_path / "checkout"
            build_dir.mkdir()
            checkout_dir.mkdir()
            ctx = build_lib.BuildContext(
                static_pb2.Static(),
                context_pb2.Context(
                    build_dir=str(build_dir),
                    checkout_dir=str(checkout_dir),
                ),
                build_lib.HostProperties(os="linux", cpu="x64"),
            )
            ctx._export_debug_symbols(targets=["default"])

        self.assertEqual(
            fake_err.getvalue(),
            "WARNING: Ignoring breakpad symbol generation.\n",
        )

    @mock.patch.object(subprocess, "run")
    def test_export_debug_symbols_empty_targets(
        self, mock_run: mock.Mock
    ) -> None:
        """Verifies _export_debug_symbols writes empty manifests without subprocess when targets is empty."""
        with tempfile.TemporaryDirectory() as temp_dir:
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            checkout_dir = temp_path / "checkout"
            build_dir.mkdir()
            checkout_dir.mkdir()

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(
                build_dir=str(build_dir),
                checkout_dir=str(checkout_dir),
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(
                static_spec, context_spec, host, verbose=False
            )

            ctx._export_debug_symbols(targets=[])

            mock_run.assert_not_called()
            debug_dir = build_dir / "debug_symbols"
            self.assertTrue(debug_dir.is_dir())
            self.assertEqual((debug_dir / "build-ids.json").read_text(), "{}\n")
            self.assertEqual((debug_dir / "build-ids.txt").read_text(), "")
            self.assertEqual(
                (debug_dir / "debug_symbols.json").read_text(), "[]\n"
            )

    @mock.patch.object(subprocess, "run")
    def test_export_debug_symbols_failure_includes_and_forwards_stderr(
        self, mock_run: mock.Mock
    ) -> None:
        """Verifies full stderr output is forwarded and appended to RuntimeError on failure."""
        stderr_text = (
            "ERROR: Missing debug symbols for assembled ELF binaries:\n"
            "  - build_id=abcdef path=obj/foo (source-built ELF)\n"
        )
        mock_run.return_value = MagicMock(returncode=1, stderr=stderr_text)
        fake_err = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as temp_dir,
            contextlib.redirect_stderr(fake_err),
        ):
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            checkout_dir = temp_path / "checkout"
            build_dir.mkdir()
            checkout_dir.mkdir()
            ctx = build_lib.BuildContext(
                static_pb2.Static(),
                context_pb2.Context(
                    build_dir=str(build_dir),
                    checkout_dir=str(checkout_dir),
                ),
                build_lib.HostProperties(os="linux", cpu="x64"),
            )
            with self.assertRaises(RuntimeError) as err_ctx:
                ctx._export_debug_symbols(targets=["default"])

        self.assertEqual(fake_err.getvalue(), stderr_text)
        self.assertEqual(
            str(err_ctx.exception),
            "export_last_build_debug_symbols failed with exit code 1:\n"
            "ERROR: Missing debug symbols for assembled ELF binaries:\n"
            "  - build_id=abcdef path=obj/foo (source-built ELF)",
        )

    @mock.patch.object(subprocess, "run")
    def test_export_debug_symbols_failure_without_stderr(
        self, mock_run: mock.Mock
    ) -> None:
        """Verifies exit-code-only RuntimeError when stderr is empty or whitespace."""
        mock_run.return_value = MagicMock(returncode=1, stderr="   \n")
        fake_err = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as temp_dir,
            contextlib.redirect_stderr(fake_err),
        ):
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            checkout_dir = temp_path / "checkout"
            build_dir.mkdir()
            checkout_dir.mkdir()
            ctx = build_lib.BuildContext(
                static_pb2.Static(),
                context_pb2.Context(
                    build_dir=str(build_dir),
                    checkout_dir=str(checkout_dir),
                ),
                build_lib.HostProperties(os="linux", cpu="x64"),
            )
            with self.assertRaises(RuntimeError) as err_ctx:
                ctx._export_debug_symbols(targets=["default"])

        self.assertEqual(
            str(err_ctx.exception),
            "export_last_build_debug_symbols failed with exit code 1",
        )

    @mock.patch.object(subprocess, "run")
    @mock.patch.object(build_lib, "check_ninja_noop", return_value=(0, None))
    @mock.patch.object(build_lib, "run_gn_check", return_value=(0, None))
    def test_post_ninja_checks_propagates_export_debug_symbols_stderr(
        self,
        mock_gn_check: MagicMock,
        mock_noop: MagicMock,
        mock_run: MagicMock,
    ) -> None:
        """Verifies stderr is forwarded once and propagated in full to failure_summary."""
        # Omit trailing newline to verify newline termination when forwarding.
        mock_run.return_value = MagicMock(
            returncode=1,
            stderr="ERROR: Missing debug symbols for foo.elf",
        )
        fake_err = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as temp_dir,
            contextlib.redirect_stderr(fake_err),
        ):
            temp_path = pathlib.Path(temp_dir)
            build_dir = temp_path / "build"
            checkout_dir = temp_path / "checkout"
            build_dir.mkdir()
            checkout_dir.mkdir()
            ctx = build_lib.BuildContext(
                static_pb2.Static(),
                context_pb2.Context(
                    build_dir=str(build_dir),
                    checkout_dir=str(checkout_dir),
                ),
                build_lib.HostProperties(os="linux", cpu="x64"),
            )
            result = build_lib.BuildExecution(command=["ninja"])
            ctx._run_post_ninja_checks(result, ["default"], build_dir / "stamp")

        self.assertEqual(
            fake_err.getvalue(),
            "ERROR: Missing debug symbols for foo.elf\n"
            "[fint_build.py] Error: export_last_build_debug_symbols failed with exit code 1\n",
        )
        self.assertEqual(result.exit_code, 1)
        self.assertEqual(
            result.failure_summary,
            "Failed to export debug symbols: "
            "export_last_build_debug_symbols failed with exit code 1:\n"
            "ERROR: Missing debug symbols for foo.elf",
        )


class RunGnCheckTest(unittest.TestCase):
    """Tests the run_gn_check helper function."""

    @mock.patch.object(subprocess, "run")
    def test_run_gn_check_success(self, mock_run: MagicMock) -> None:
        """Verifies run_gn_check returns (0, None) on success."""
        mock_run.return_value.returncode = 0
        mock_run.return_value.stdout = "Header dependency check OK\n"
        host = build_lib.HostProperties(os="linux", cpu="x64")
        status, summary = build_lib.run_gn_check(
            pathlib.Path("fake_checkout"), pathlib.Path("fake_build"), host
        )
        self.assertEqual(status, 0)
        self.assertIsNone(summary)
        mock_run.assert_called_once()

    @mock.patch.object(subprocess, "run")
    def test_run_gn_check_failure(self, mock_run: MagicMock) -> None:
        """Verifies run_gn_check returns non-zero and output summary on failure."""
        mock_run.return_value.returncode = 12
        mock_run.return_value.stdout = (
            "ERROR at //foo/bar.cc:10:11: Include not allowed.\n"
        )
        host = build_lib.HostProperties(os="linux", cpu="x64")
        status, summary = build_lib.run_gn_check(
            pathlib.Path("fake_checkout"), pathlib.Path("fake_build"), host
        )
        self.assertEqual(status, 12)
        self.assertEqual(
            summary, "ERROR at //foo/bar.cc:10:11: Include not allowed."
        )


class CheckNinjaNoopTest(unittest.TestCase):
    """Tests the check_ninja_noop helper function."""

    @mock.patch.object(subprocess, "run")
    def test_check_ninja_noop_converges(self, mock_run: MagicMock) -> None:
        """Verifies check_ninja_noop returns (0, None) if ninja converges."""
        mock_run.return_value.returncode = 0
        mock_run.return_value.stdout = (
            "ninja: Entering directory ...\nninja: no work to do."
        )
        mock_run.return_value.stderr = ""
        host = build_lib.HostProperties(os="linux", cpu="x64")
        status, summary = build_lib.check_ninja_noop(
            pathlib.Path("fake_checkout"),
            pathlib.Path("fake_build"),
            host,
            [],
        )
        self.assertEqual(status, 0)
        self.assertIsNone(summary)

    @mock.patch.object(subprocess, "run")
    def test_check_ninja_noop_diverges(self, mock_run: MagicMock) -> None:
        """Verifies check_ninja_noop returns non-zero and a failure summary if ninja diverges."""

        def mock_run_impl(
            cmd: list[str], *args: Any, **kwargs: Any
        ) -> MagicMock:
            # Locate `--dirty_sources_list` and write simulated dirty files into its path
            for i, arg in enumerate(cmd):
                if arg == "--dirty_sources_list" and i + 1 < len(cmd):
                    path = cmd[i + 1]
                    pathlib.Path(path).write_text("sdk/lib/fdio/private.h\n")
            return MagicMock(
                returncode=0,
                stdout="ninja: Entering directory ...\nbuilding target foo.o",
                stderr="ninja explain: output foo.o older than most recent input foo.cc\nninja explain: foo.o is dirty\n",
            )

        mock_run.side_effect = mock_run_impl
        host = build_lib.HostProperties(os="linux", cpu="x64")
        status, summary = build_lib.check_ninja_noop(
            pathlib.Path("fake_checkout"),
            pathlib.Path("fake_build"),
            host,
            [],
        )
        self.assertEqual(status, 1)
        self.assertEqual(
            summary,
            "\n".join(
                [
                    "Ninja build did not converge to no-op.",
                    "See: https://fuchsia.dev/fuchsia-src/development/build/ninja_no_op",
                    "",
                    "First line of ninja explain output:",
                    "",
                    "output foo.o older than most recent input foo.cc",
                ]
            ),
        )

    @mock.patch.object(subprocess, "run")
    def test_check_ninja_noop_subprocess_fails(
        self, mock_run: MagicMock
    ) -> None:
        """Verifies check_ninja_noop returns ninja's exit code and summary if subprocess fails."""
        mock_run.return_value.returncode = 2
        mock_run.return_value.stdout = "ninja: error: ..."
        mock_run.return_value.stderr = ""
        host = build_lib.HostProperties(os="linux", cpu="x64")
        status, summary = build_lib.check_ninja_noop(
            pathlib.Path("fake_checkout"),
            pathlib.Path("fake_build"),
            host,
            [],
        )
        self.assertEqual(status, 2)
        self.assertEqual(
            summary, "ninja dry-run check failed:\nninja: error: ..."
        )


class ToolPathSpecTest(unittest.TestCase):
    """Tests ToolPathSpec host matching."""

    def test_matches_host(self) -> None:
        """Verifies ToolPathSpec.matches_host checks both os and cpu."""
        host = build_lib.HostProperties(os="linux", cpu="x64")
        tool_matching = build_lib.ToolPathSpec(
            name="tool", os="linux", cpu="x64", path="path/to/tool"
        )
        tool_mismatch_os = build_lib.ToolPathSpec(
            name="tool", os="mac", cpu="x64", path="path/to/tool"
        )
        tool_mismatch_cpu = build_lib.ToolPathSpec(
            name="tool", os="linux", cpu="arm64", path="path/to/tool"
        )

        self.assertTrue(tool_matching.matches_host(host))
        self.assertFalse(tool_mismatch_os.matches_host(host))
        self.assertFalse(tool_mismatch_cpu.matches_host(host))


class MainArgParserTest(unittest.TestCase):
    """Tests the command-line argument parser construction and parsing validation."""

    def test_main_arg_parser(self) -> None:
        """Verifies that the command-line argument parser works as expected."""
        parser = fint_build._main_arg_parser()
        args = parser.parse_args(
            [
                "--static",
                "/path/to/static",
                "--context",
                "/path/to/context",
                "--ninja-action-metrics-output",
                "/path/to/metrics.json",
                "--",
                "ninja",
                "target",
            ]
        )
        self.assertEqual(args.static, pathlib.Path("/path/to/static"))
        self.assertEqual(args.context, pathlib.Path("/path/to/context"))
        self.assertEqual(
            args.ninja_action_metrics_output,
            pathlib.Path("/path/to/metrics.json"),
        )
        self.assertEqual(args.wrapped_cmd, ["ninja", "target"])


class NinjaBuildWrapTest(unittest.TestCase):
    """Tests target resolution, lifecycles, and bazel builds inside wrap_ninja and _get_targets."""

    def test_resolve_targets_default(self) -> None:
        """Verifies target resolution returns :default when requested."""
        static_spec = static_pb2.Static(include_default_ninja_target=True)
        context_spec = context_pb2.Context(
            checkout_dir="fake_checkout", build_dir="fake_dir"
        )

        host = build_lib.HostProperties(os="linux", cpu="x64")
        ctx = build_lib.BuildContext(static_spec, context_spec, host)
        targets = ctx._get_targets()
        self.assertEqual(targets, [":default"])

    def test_resolve_targets_custom_ninja(self) -> None:
        """Verifies custom targets are correctly appended and resolved."""
        static_spec = static_pb2.Static(ninja_targets=["foo", "bar"])
        context_spec = context_pb2.Context(
            checkout_dir="fake_checkout", build_dir="fake_dir"
        )

        host = build_lib.HostProperties(os="linux", cpu="x64")
        ctx = build_lib.BuildContext(static_spec, context_spec, host)
        targets = ctx._get_targets()
        self.assertEqual(targets, ["bar", "foo"])

    def test_resolve_targets_prebuilt_binaries(self) -> None:
        """Verifies prebuilt_binaries.json targets are loaded and resolved cleanly."""
        static_spec = static_pb2.Static(include_prebuilt_binary_manifests=True)
        with tempfile.TemporaryDirectory() as tmp_dir:
            (pathlib.Path(tmp_dir) / "prebuilt_binaries.json").write_text(
                json.dumps(
                    [
                        {
                            "name": "packages",
                            "manifest": "prebuilt_binaries.manifest",
                        }
                    ]
                )
            )
            context_spec = context_pb2.Context(
                checkout_dir="fake_checkout", build_dir=tmp_dir
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(static_spec, context_spec, host)
            self.assertEqual(ctx._get_targets(), ["prebuilt_binaries.manifest"])

    def test_wrap_ninja_empty_targets_skips_ninja(self) -> None:
        """Verifies wrap_ninja runs no-op python command when targets is empty and default ninja target is disabled."""
        static_spec = static_pb2.Static(include_default_ninja_target=False)
        context_spec = context_pb2.Context(
            checkout_dir="fake_checkout", build_dir="fake_dir"
        )
        host = build_lib.HostProperties(os="linux", cpu="x64")
        ctx = build_lib.BuildContext(static_spec, context_spec, host)
        self.assertTrue(ctx.ninja_skipped)
        with ctx.wrap_ninja(["ninja", "-C", "out/default"]) as run:
            self.assertEqual(run.command, [sys.executable, "-c", ""])
            run.exit_code = 1  # prevent post-build checks in mock dir

    def test_wrap_ninja_with_targets(self) -> None:
        """Verifies wrap_ninja appends resolved targets to base command."""
        static_spec = static_pb2.Static(include_default_ninja_target=True)
        context_spec = context_pb2.Context(
            checkout_dir="fake_checkout", build_dir="fake_dir"
        )
        host = build_lib.HostProperties(os="linux", cpu="x64")
        ctx = build_lib.BuildContext(static_spec, context_spec, host)
        self.assertFalse(ctx.ninja_skipped)
        with ctx.wrap_ninja(["ninja", "-C", "out/default"]) as run:
            self.assertEqual(
                run.command, ["ninja", "-C", "out/default", ":default"]
            )
            run.exit_code = 1  # prevent post-build checks in mock dir

    def test_clippy_target_spec_from_dict_pure(self) -> None:
        """Verifies ClippyTargetSpec.from_dict safely parses dictionaries."""
        valid_dict: build_lib.JSONObject = {
            "clippy_output": "gen/src/foo.clippy",
            "src": ["src/foo.rs", "src/bar.rs"],
            "disable_clippy": False,
        }
        spec = build_lib.ClippyTargetSpec.from_dict(valid_dict)
        self.assertIsNotNone(spec)
        assert spec is not None
        self.assertEqual(spec.output, pathlib.Path("gen/src/foo.clippy"))
        self.assertEqual(
            spec.sources,
            [pathlib.Path("src/foo.rs"), pathlib.Path("src/bar.rs")],
        )
        self.assertFalse(spec.disable_clippy)

        # Non-dict and incorrect type structures raise ValueError strictly
        with self.assertRaises(ValueError):
            build_lib.ClippyTargetSpec.from_dict({})
        invalid_dict: build_lib.JSONObject = {"clippy_output": 123}
        with self.assertRaises(ValueError):
            build_lib.ClippyTargetSpec.from_dict(invalid_dict)

    def test_resolve_targets_clippy_all(self) -> None:
        """Verifies ALL_LINT_TARGETS includes all enabled clippy targets."""
        static_spec = static_pb2.Static(
            include_lint_targets=static_pb2.Static.ALL_LINT_TARGETS
        )
        with tempfile.TemporaryDirectory() as tmp_dir:
            (pathlib.Path(tmp_dir) / "rust_target_mapping.json").write_text(
                json.dumps(
                    [
                        {
                            "clippy_output": "gen/src/foo.clippy",
                            "src": ["src/foo.rs"],
                            "disable_clippy": False,
                        },
                        {
                            "clippy_output": "gen/src/bar.clippy",
                            "src": ["src/bar.rs"],
                            "disable_clippy": True,
                        },
                    ]
                )
            )
            context_spec = context_pb2.Context(
                checkout_dir="fake_checkout", build_dir=tmp_dir
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(static_spec, context_spec, host)
            self.assertEqual(ctx._get_targets(), ["gen/src/foo.clippy"])

    def test_resolve_targets_clippy_affected(self) -> None:
        """Verifies AFFECTED_LINT_TARGETS yields only modified clippy targets."""
        static_spec = static_pb2.Static(
            include_lint_targets=static_pb2.Static.AFFECTED_LINT_TARGETS
        )
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            checkout_dir = tmp_path / "checkout"
            build_dir = checkout_dir / "out" / "default"
            build_dir.mkdir(parents=True)

            (build_dir / "rust_target_mapping.json").write_text(
                json.dumps(
                    [
                        {
                            "clippy_output": "gen/src/foo.clippy",
                            "src": ["../../src/foo.rs"],
                            "disable_clippy": False,
                        },
                        {
                            "clippy_output": "gen/src/bar.clippy",
                            "src": ["../../src/bar.rs"],
                            "disable_clippy": False,
                        },
                    ]
                )
            )
            context_spec = context_pb2.Context(
                checkout_dir=str(checkout_dir),
                build_dir=str(build_dir),
                changed_files=[
                    context_pb2.Context.ChangedFile(path="src/foo.rs")
                ],
            )
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(static_spec, context_spec, host)
            self.assertEqual(ctx._get_targets(), ["gen/src/foo.clippy"])

    def test_test_spec_from_dict_pure(self) -> None:
        """Verifies TestSpec.from_dict safely parses dictionaries."""
        valid_dict: build_lib.JSONObject = {
            "test": {
                "label": "@//src/foo:foo_test",
                "os": "linux",
                "cpu": "x64",
                "path": "host_test_1",
            }
        }
        spec = build_lib.TestSpec.from_dict(valid_dict)
        self.assertIsNotNone(spec)
        assert spec is not None
        self.assertEqual(spec.label, "@//src/foo:foo_test")
        self.assertEqual(spec.os, "linux")
        self.assertEqual(spec.cpu, "x64")
        self.assertEqual(spec.path, "host_test_1")
        self.assertEqual(spec.name, "")

        bazel_spec = build_lib.TestSpec.from_dict(
            {
                "test": {
                    "label": "@@//src/foo:foo_test",
                    "name": "host_x64/foo_test",
                    "package_label": "//src/foo:pkg",
                    "source_label": "//src/foo:foo_test",
                }
            }
        )
        self.assertEqual(bazel_spec.name, "host_x64/foo_test")
        self.assertEqual(bazel_spec.package_label, "//src/foo:pkg")
        self.assertEqual(bazel_spec.source_label, "//src/foo:foo_test")

        # Non-dict and missing key structures raise ValueError strictly
        with self.assertRaises(ValueError):
            build_lib.TestSpec.from_dict({})
        # Create invalid dict with typed values to keep Mypy happy
        invalid_dict: build_lib.JSONObject = {"test": "not-a-dict"}
        with self.assertRaises(ValueError):
            build_lib.TestSpec.from_dict(invalid_dict)

    def test_tool_path_spec_from_dict_pure(self) -> None:
        """Verifies ToolPathSpec.from_dict safely parses dictionaries."""
        valid_dict: build_lib.JSONObject = {
            "name": "gn",
            "path": "prebuilt/third_party/gn/linux-x64/gn",
            "os": "linux",
            "cpu": "x64",
        }
        tool = build_lib.ToolPathSpec.from_dict(valid_dict)
        self.assertIsNotNone(tool)
        assert tool is not None
        self.assertEqual(tool.name, "gn")
        self.assertEqual(tool.path, "prebuilt/third_party/gn/linux-x64/gn")
        self.assertEqual(tool.os, "linux")
        self.assertEqual(tool.cpu, "x64")

        # Missing and incorrect type structures raise ValueError strictly
        with self.assertRaises(ValueError):
            build_lib.ToolPathSpec.from_dict({})
        invalid_dict: build_lib.JSONObject = {"name": 123}
        with self.assertRaises(ValueError):
            build_lib.ToolPathSpec.from_dict(invalid_dict)

    @mock.patch.object(subprocess, "run")
    def test_lifecycle_context_manager(self, mock_run: MagicMock) -> None:
        """Verifies wrap_ninja touches files and manages success stamp correctly."""
        # Mock subprocess run to simulate successful execution of GN check and Ninja no-op check
        mock_run.return_value.returncode = 0
        mock_run.return_value.stdout = "ninja: no work to do."
        mock_run.return_value.stderr = ""

        with tempfile.TemporaryDirectory() as tmp_dir:
            static_spec = static_pb2.Static(incremental=True)
            context_spec = context_pb2.Context(
                checkout_dir="fake_checkout", build_dir=tmp_dir
            )

            tmp_path = pathlib.Path(tmp_dir)
            stamp_path = tmp_path / build_lib.LAST_NINJA_BUILD_SUCCESS_STAMP
            stamp_path.write_text("old-content")

            source_sentinel = tmp_path / "source_force_nonhermetic_rebuild"
            source_sentinel.write_text("do not truncate")
            os.utime(source_sentinel, (0, 0))
            sentinel = tmp_path / build_lib.FORCE_NONHERMETIC_REBUILD_SENTINEL
            sentinel.hardlink_to(source_sentinel)

            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(static_spec, context_spec, host)
            with mock.patch.object(
                build_lib.BuildContext, "_export_debug_symbols"
            ) as mock_export:
                with ctx.wrap_ninja(["ninja"]) as run:
                    # Entering should remove the success stamp
                    self.assertFalse(stamp_path.exists())

                    # Rebuild sentinel should be touched on incremental builds
                    # without truncating hard-linked source files.
                    self.assertGreater(sentinel.stat().st_mtime, 0)
                    self.assertEqual(
                        source_sentinel.read_text(), "do not truncate"
                    )

                    run.exit_code = 0

                # Exiting with success should write a new success stamp
                self.assertTrue(stamp_path.exists())
                mock_export.assert_called_once()


class BuildContextToolPathsTest(unittest.TestCase):
    """Tests BuildContext tool path resolution and cached properties."""

    def test_resolve_tool_path_success(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            build_dir = pathlib.Path(tmp_dir) / "out" / "default"
            build_dir.mkdir(parents=True)

            tool_paths_file = build_dir / build_lib.TOOL_PATHS_JSON
            tool_paths_file.write_text(
                json.dumps(
                    [
                        {
                            "name": "ninjatrace_prebuilt",
                            "path": "../../prebuilt/tools/ninjatrace",
                            "os": "linux",
                            "cpu": "x64",
                        },
                        {
                            "name": "buildstats_prebuilt",
                            "path": "../../prebuilt/tools/buildstats",
                            "os": "linux",
                            "cpu": "x64",
                        },
                    ]
                )
            )

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(build_dir=str(build_dir))
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(static_spec, context_spec, host)

            expected_ninjatrace = build_dir / "../../prebuilt/tools/ninjatrace"
            expected_buildstats = build_dir / "../../prebuilt/tools/buildstats"

            self.assertEqual(
                ctx.resolve_tool_path("ninjatrace_prebuilt"),
                expected_ninjatrace,
            )
            self.assertEqual(
                ctx.resolve_tool_path("buildstats_prebuilt"),
                expected_buildstats,
            )
            self.assertEqual(ctx.ninjatrace_tool_path, expected_ninjatrace)
            self.assertEqual(ctx.buildstats_tool_path, expected_buildstats)
            self.assertIsNone(ctx.resolve_tool_path("nonexistent_tool"))

    def test_resolve_tool_path_missing_or_invalid_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            build_dir = pathlib.Path(tmp_dir) / "out" / "default"
            build_dir.mkdir(parents=True)

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(build_dir=str(build_dir))
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(static_spec, context_spec, host)

            # When tool_paths.json does not exist
            self.assertIsNone(ctx.resolve_tool_path("ninjatrace_prebuilt"))
            self.assertIsNone(ctx.ninjatrace_tool_path)
            self.assertIsNone(ctx.buildstats_tool_path)

            # When tool_paths.json is invalid JSON
            ctx_invalid = build_lib.BuildContext(
                static_spec, context_spec, host
            )
            tool_paths_file = build_dir / build_lib.TOOL_PATHS_JSON
            tool_paths_file.write_text("invalid json")
            self.assertIsNone(
                ctx_invalid.resolve_tool_path("ninjatrace_prebuilt")
            )
            self.assertIsNone(ctx_invalid.ninjatrace_tool_path)

    def test_cached_properties(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            build_dir = pathlib.Path(tmp_dir) / "out" / "default"
            build_dir.mkdir(parents=True)

            tool_paths_file = build_dir / build_lib.TOOL_PATHS_JSON
            tool_paths_file.write_text(
                json.dumps(
                    [
                        {
                            "name": "ninjatrace_prebuilt",
                            "path": "../../prebuilt/tools/ninjatrace",
                            "os": "linux",
                            "cpu": "x64",
                        },
                    ]
                )
            )

            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(build_dir=str(build_dir))
            host = build_lib.HostProperties(os="linux", cpu="x64")
            ctx = build_lib.BuildContext(static_spec, context_spec, host)

            first_trace = ctx.ninjatrace_tool_path
            self.assertIsNotNone(first_trace)

            # Delete the file from disk; cached property should still return the cached Path
            tool_paths_file.unlink()
            second_trace = ctx.ninjatrace_tool_path
            self.assertEqual(first_trace, second_trace)


class MainExecutionTest(unittest.TestCase):
    """Integration tests for the wrapper main() execution flow."""

    def setUp(self) -> None:
        super().setUp()
        fake_root = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        )
        (fake_root / ".jiri_manifest").touch()
        self.enterContext(
            mock.patch.object(build_lib, "fuchsia_root", fake_root)
        )

    @mock.patch.object(subprocess, "run")
    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_main_writes_build_artifacts_json(
        self, mock_managed: MagicMock, mock_run: MagicMock
    ) -> None:
        """Verifies that main writes build_artifacts.json when artifact_dir is present."""
        with tempfile.TemporaryDirectory() as artifact_dir, tempfile.TemporaryDirectory() as build_dir:
            with tempfile.NamedTemporaryFile(
                mode="w", suffix=".textproto", delete=False
            ) as static_file:
                static_file.write("incremental: true")
                static_path = static_file.name

            with tempfile.NamedTemporaryFile(
                mode="w", suffix=".textproto", delete=False
            ) as context_file:
                context_file.write(
                    f'checkout_dir: "fake_checkout"\nartifact_dir: "{artifact_dir}"\nbuild_dir: "{build_dir}"'
                )
                context_path = context_file.name

            try:
                # Mock successful build command execution
                mock_managed.return_value.run.return_value = 0
                mock_run.return_value.returncode = 0
                mock_run.return_value.stdout = "ninja: no work to do."
                mock_run.return_value.stderr = ""

                real_argv = [
                    "--static",
                    static_path,
                    "--context",
                    context_path,
                    "--",
                    "ninja",
                    "target",
                ]

                # Run main() passing arguments directly
                exit_code = fint_build.main(real_argv, {})
                self.assertEqual(exit_code, 0)

                # Verify build_artifacts.json was written to the artifact directory
                manifest_path = os.path.join(
                    artifact_dir, build_lib.BUILD_ARTIFACTS_JSON
                )
                self.assertTrue(os.path.exists(manifest_path))

                # Load and verify content
                with open(manifest_path) as f:
                    manifest_content = json.loads(f.read())
                self.assertIn("ninjaDurationSeconds", manifest_content)

            finally:
                os.unlink(static_path)
                os.unlink(context_path)

    @mock.patch.object(subprocess, "run")
    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_main_writes_build_artifacts_json_with_use_failure_summary(
        self, mock_managed: MagicMock, mock_run: MagicMock
    ) -> None:
        """Verifies that main writes build_artifacts.json with a failure summary when use_failure_summary is present."""
        with tempfile.TemporaryDirectory() as artifact_dir, tempfile.TemporaryDirectory() as build_dir:
            with tempfile.NamedTemporaryFile(
                mode="w", suffix=".textproto", delete=False
            ) as static_file:
                static_file.write("incremental: true")
                static_path = static_file.name

            with tempfile.NamedTemporaryFile(
                mode="w", suffix=".textproto", delete=False
            ) as context_file:
                context_file.write(
                    f'checkout_dir: "fake_checkout"\nartifact_dir: "{artifact_dir}"\nbuild_dir: "{build_dir}"'
                )
                context_path = context_file.name

            failure_summary_path = os.path.join(
                build_dir, "failure_summary.txt"
            )
            with open(failure_summary_path, "w") as f:
                f.write(
                    "FAILED: out/default/foo.o\nsome compiler error output\nline 2"
                )

            try:
                # Mock failed build command execution
                mock_managed.return_value.run.return_value = 1
                mock_run.return_value.returncode = 0
                mock_run.return_value.stdout = "ninja: build failed."
                mock_run.return_value.stderr = ""

                real_argv = [
                    "--static",
                    static_path,
                    "--context",
                    context_path,
                    "--use-failure-summary",
                    failure_summary_path,
                    "--",
                    "ninja",
                    "target",
                ]

                # Run main() passing arguments directly
                exit_code = fint_build.main(real_argv, {})
                self.assertEqual(exit_code, 1)

                # Verify build_artifacts.json was written to the artifact directory
                manifest_path = os.path.join(
                    artifact_dir, build_lib.BUILD_ARTIFACTS_JSON
                )
                self.assertTrue(os.path.exists(manifest_path))

                # Load and verify content
                with open(manifest_path) as f:
                    manifest_content = json.loads(f.read())
                self.assertIn("ninjaDurationSeconds", manifest_content)
                self.assertIn(
                    "FAILED: out/default/foo.o",
                    manifest_content["failureSummary"],
                )
                self.assertIn(
                    "some compiler error output",
                    manifest_content["failureSummary"],
                )

            finally:
                os.unlink(static_path)
                os.unlink(context_path)

    @mock.patch.object(subprocess, "run")
    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_main_propagates_ninja_noop_failure_summary(
        self, mock_managed: MagicMock, mock_run: MagicMock
    ) -> None:
        """Verifies that a post-build ninja no-op failure propagates its summary to build_artifacts.json."""
        with tempfile.TemporaryDirectory() as artifact_dir, tempfile.TemporaryDirectory() as build_dir:
            static_path = os.path.join(build_dir, "static.textproto")
            pathlib.Path(static_path).write_text(
                "incremental: true\ninclude_default_ninja_target: true\n"
            )
            context_path = os.path.join(build_dir, "context.textproto")
            pathlib.Path(context_path).write_text(
                f'checkout_dir: "fake_checkout"\nartifact_dir: "{artifact_dir}"\nbuild_dir: "{build_dir}"'
            )

            def mock_run_impl(
                cmd: list[str], *args: Any, **kwargs: Any
            ) -> MagicMock:
                if "check" in cmd:
                    return MagicMock(returncode=0, stdout="", stderr="")
                return MagicMock(
                    returncode=0,
                    stdout="ninja: Entering directory ...\n[1/1] CXX foo.o",
                    stderr="ninja explain: restat of output foo.o older than input foo.cc\n",
                )

            mock_managed.return_value.run.return_value = 0
            mock_run.side_effect = mock_run_impl

            exit_code = fint_build.main(
                [
                    "--static",
                    static_path,
                    "--context",
                    context_path,
                    "--",
                    "ninja",
                    "target",
                ],
                {},
            )
            self.assertEqual(exit_code, 1)

            manifest_path = os.path.join(
                artifact_dir, build_lib.BUILD_ARTIFACTS_JSON
            )
            with open(manifest_path) as f:
                manifest_content = json.loads(f.read())
            self.assertEqual(
                manifest_content["failureSummary"],
                "\n".join(
                    [
                        "Ninja build did not converge to no-op.",
                        "See: https://fuchsia.dev/fuchsia-src/development/build/ninja_no_op",
                        "",
                        "First line of ninja explain output:",
                        "",
                        "restat of output foo.o older than input foo.cc",
                    ]
                ),
            )

    @mock.patch.object(subprocess, "run")
    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_main_propagates_gn_check_failure_summary(
        self, mock_managed: MagicMock, mock_run: MagicMock
    ) -> None:
        """Verifies that a post-build gn check failure propagates its output to build_artifacts.json."""
        with tempfile.TemporaryDirectory() as artifact_dir, tempfile.TemporaryDirectory() as build_dir:
            static_path = os.path.join(build_dir, "static.textproto")
            pathlib.Path(static_path).write_text("incremental: true")
            context_path = os.path.join(build_dir, "context.textproto")
            pathlib.Path(context_path).write_text(
                f'checkout_dir: "fake_checkout"\nartifact_dir: "{artifact_dir}"\nbuild_dir: "{build_dir}"'
            )

            mock_managed.return_value.run.return_value = 0
            mock_run.return_value = MagicMock(
                returncode=1,
                stdout="ERROR at //src/foo/bar.cc:5:10: Include not allowed.\n",
                stderr="",
            )

            exit_code = fint_build.main(
                [
                    "--static",
                    static_path,
                    "--context",
                    context_path,
                    "--",
                    "ninja",
                    "target",
                ],
                {},
            )
            self.assertEqual(exit_code, 1)

            manifest_path = os.path.join(
                artifact_dir, build_lib.BUILD_ARTIFACTS_JSON
            )
            with open(manifest_path) as f:
                manifest_content = json.loads(f.read())
            self.assertEqual(
                manifest_content["failureSummary"],
                "ERROR at //src/foo/bar.cc:5:10: Include not allowed.",
            )

    @mock.patch.object(subprocess, "run")
    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_main_propagates_affected_tests(
        self, mock_managed: MagicMock, mock_run: MagicMock
    ) -> None:
        """Verifies that post-build affected tests are written to build_artifacts.json."""
        with tempfile.TemporaryDirectory() as artifact_dir, tempfile.TemporaryDirectory() as build_dir:
            static_path = os.path.join(build_dir, "static.textproto")
            pathlib.Path(static_path).write_text("incremental: true")
            context_path = os.path.join(build_dir, "context.textproto")
            pathlib.Path(context_path).write_text(
                f'checkout_dir: "fake_checkout"\nartifact_dir: "{artifact_dir}"\nbuild_dir: "{build_dir}"\nchanged_files {{ path: "src/foo.cc" }}'
            )
            tests_json_path = pathlib.Path(build_dir) / build_lib.TESTS_JSON
            tests_json_path.write_text(
                json.dumps(
                    [
                        {
                            "test": {
                                "name": "foo_test",
                                "label": "//src:foo_test(//toolchain)",
                                "os": "linux",
                            }
                        },
                        {
                            "test": {
                                "name": "bar_test",
                                "label": "//src:bar_test(//toolchain)",
                                "os": "linux",
                            }
                        },
                    ]
                )
            )

            def mock_run_impl(
                cmd: list[str], *args: Any, **kwargs: Any
            ) -> MagicMock:
                if "affected_tests" in cmd:
                    return MagicMock(
                        returncode=0,
                        stdout=json.dumps(
                            {
                                "test_targets": [
                                    {"label": "//src:foo_test"},
                                    {"label": "//src:bar_test"},
                                ],
                                "build_not_affected": True,
                            }
                        ),
                        stderr="",
                    )
                return MagicMock(
                    returncode=0,
                    stdout="ninja: no work to do.",
                    stderr="",
                )

            mock_managed.return_value.run.return_value = 0
            mock_run.side_effect = mock_run_impl

            exit_code = fint_build.main(
                [
                    "--static",
                    static_path,
                    "--context",
                    context_path,
                    "--",
                    "ninja",
                    "target",
                ],
                {},
            )
            self.assertEqual(exit_code, 0)

            manifest_path = os.path.join(
                artifact_dir, build_lib.BUILD_ARTIFACTS_JSON
            )
            with open(manifest_path) as f:
                manifest_content = json.loads(f.read())
            self.assertEqual(
                manifest_content["affectedTests"],
                ["foo_test", "bar_test"],
            )
            self.assertTrue(manifest_content["buildNotAffected"])

    def _run_main_with_action_metrics(
        self,
        mock_managed: MagicMock,
        mock_run: MagicMock,
        extra_argv: list[str],
        metrics_data: dict[str, Any],
    ) -> dict[str, Any]:
        """Helper to run main() with mocked action metrics and return parsed build_artifacts.json."""
        with tempfile.TemporaryDirectory() as artifact_dir, tempfile.TemporaryDirectory() as build_dir:
            with tempfile.NamedTemporaryFile(
                mode="w", suffix=".textproto", delete=False
            ) as static_file:
                static_file.write("incremental: true")
                static_path = static_file.name

            with tempfile.NamedTemporaryFile(
                mode="w", suffix=".textproto", delete=False
            ) as context_file:
                context_file.write(
                    f'checkout_dir: "fake_checkout"\nartifact_dir: "{artifact_dir}"\nbuild_dir: "{build_dir}"'
                )
                context_path = context_file.name

            metrics_json_path = os.path.join(
                build_dir, build_lib.NINJA_ACTION_METRICS_JSON
            )
            with open(metrics_json_path, "w") as f:
                json.dump(metrics_data, f)

            resolved_argv = [
                arg.replace("{metrics_path}", metrics_json_path)
                for arg in extra_argv
            ]

            try:
                mock_managed.return_value.run.return_value = 0
                mock_run.return_value.returncode = 0
                mock_run.return_value.stdout = "ninja: no work to do."
                mock_run.return_value.stderr = ""

                real_argv = [
                    "--static",
                    static_path,
                    "--context",
                    context_path,
                ] + resolved_argv

                exit_code = fint_build.main(real_argv, {})
                self.assertEqual(exit_code, 0)

                manifest_path = os.path.join(
                    artifact_dir, build_lib.BUILD_ARTIFACTS_JSON
                )
                self.assertTrue(os.path.exists(manifest_path))

                with open(manifest_path) as f:
                    manifest = json.loads(f.read())
                if not isinstance(manifest, dict):
                    self.fail(
                        f"Expected JSON object in {manifest_path}, got {type(manifest).__name__}"
                    )
                return manifest
            finally:
                os.unlink(static_path)
                os.unlink(context_path)

    @mock.patch.object(subprocess, "run")
    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_main_writes_build_artifacts_json_with_ninja_action_metrics_output(
        self, mock_managed: MagicMock, mock_run: MagicMock
    ) -> None:
        """Verifies that main writes build_artifacts.json with ninjaActionMetrics when --ninja-action-metrics-output is passed."""
        manifest = self._run_main_with_action_metrics(
            mock_managed,
            mock_run,
            [
                "--ninja-action-metrics-output",
                "{metrics_path}",
                "--",
                "ninja",
                "target",
            ],
            {
                "initial_actions": 50,
                "final_actions": 25,
                "action_counts": {"ACTION": 5, "CXX": 20},
            },
        )
        metrics = manifest.get("ninjaActionMetrics", {})
        self.assertEqual(metrics.get("initialActions"), 50)
        self.assertEqual(metrics.get("finalActions"), 25)
        self.assertEqual(
            metrics.get("actionsByType"),
            {"ACTION": 5, "CXX": 20},
        )

    @mock.patch.object(subprocess, "run")
    @mock.patch.object(signal_utils, "SignalManagedProcess")
    @mock.patch.object(build_lib, "load_json_list")
    @mock.patch.object(pathlib.Path, "cwd")
    def test_main_omitted_context(
        self,
        mock_cwd: MagicMock,
        mock_load_json_list: MagicMock,
        mock_managed: MagicMock,
        mock_run: MagicMock,
    ) -> None:
        """Verifies that omitting --context automatically generates context_spec."""
        empty_json_list: build_lib.JSONArray = []
        mock_load_json_list.return_value = empty_json_list
        with tempfile.TemporaryDirectory() as tmp_dir, tempfile.TemporaryDirectory() as fake_root_dir:
            mock_cwd.return_value = pathlib.Path(tmp_dir)
            fake_root = pathlib.Path(fake_root_dir)
            (fake_root / ".jiri_manifest").touch()
            with mock.patch.object(build_lib, "fuchsia_root", fake_root):
                with tempfile.NamedTemporaryFile(
                    mode="w", suffix=".textproto", delete=False
                ) as static_file:
                    static_file.write("")
                    static_path = static_file.name

                try:
                    # Mock successful build command execution
                    mock_managed.return_value.run.return_value = 0
                    mock_run.return_value.returncode = 0
                    mock_run.return_value.stdout = "ninja: no work to do."
                    mock_run.return_value.stderr = ""

                    real_argv = [
                        "--static",
                        static_path,
                        "--",
                        "ninja",
                        "-j",
                        "64",
                        "target",
                    ]

                    # Run main() passing arguments directly without --context
                    exit_code = fint_build.main(real_argv, {})
                    self.assertEqual(exit_code, 0)

                finally:
                    os.unlink(static_path)

    @mock.patch.object(signal_utils, "SignalManagedProcess")
    @mock.patch.object(build_lib.BuildContext, "wrap_bazel")
    @mock.patch.object(build_lib.BuildContext, "wrap_ninja")
    @mock.patch.object(build_lib, "make_build_context")
    def test_main_selects_wrapper_ninja(
        self,
        mock_make_ctx: MagicMock,
        mock_wrap_ninja: MagicMock,
        mock_wrap_bazel: MagicMock,
        mock_managed: MagicMock,
    ) -> None:
        """Verifies that main() selects wrap_ninja in default or ninja mode."""
        # Setup mock context to be a real BuildContext instance
        static_spec = static_pb2.Static()
        context_spec = context_pb2.Context()
        host = build_lib.HostProperties(os="linux", cpu="x64")
        ctx = build_lib.BuildContext(static_spec, context_spec, host)
        mock_make_ctx.return_value = ctx

        # Mock successful subprocess execution
        mock_managed.return_value.run.return_value = 0

        @contextlib.contextmanager
        def fake_wrap_ninja(
            wrapped_cmd: list[str],
        ) -> Generator[build_lib.BuildExecution]:
            yield build_lib.BuildExecution(command=["ninja"])

        mock_wrap_ninja.side_effect = fake_wrap_ninja

        test_env = {"FINT_TEST_VAR": "1"}
        fint_build.main(["--static", "fake_static", "--", "ninja"], test_env)
        mock_wrap_ninja.assert_called_once()
        mock_managed.assert_called_once_with(
            ["ninja"], verbose=False, env=test_env
        )
        mock_wrap_bazel.assert_not_called()

    @mock.patch.object(signal_utils, "SignalManagedProcess")
    @mock.patch.object(build_lib.BuildContext, "wrap_bazel")
    @mock.patch.object(build_lib.BuildContext, "wrap_ninja")
    @mock.patch.object(build_lib, "make_build_context")
    def test_main_selects_wrapper_bazel(
        self,
        mock_make_ctx: MagicMock,
        mock_wrap_ninja: MagicMock,
        mock_wrap_bazel: MagicMock,
        mock_managed: MagicMock,
    ) -> None:
        """Verifies that main() selects wrap_bazel in bazel mode."""
        # Setup mock context to be a real BuildContext instance
        static_spec = static_pb2.Static()
        context_spec = context_pb2.Context()
        host = build_lib.HostProperties(os="linux", cpu="x64")
        ctx = build_lib.BuildContext(static_spec, context_spec, host)
        mock_make_ctx.return_value = ctx

        # Mock successful subprocess execution
        mock_managed.return_value.run.return_value = 0

        @contextlib.contextmanager
        def fake_wrap_bazel(
            wrapped_cmd: list[str],
        ) -> Generator[build_lib.BuildExecution]:
            yield build_lib.BuildExecution(command=["bazel"])

        mock_wrap_bazel.side_effect = fake_wrap_bazel

        fint_build.main(
            ["--static", "fake_static", "--mode", "bazel", "--", "bazel"], {}
        )
        mock_wrap_bazel.assert_called_once()
        mock_wrap_ninja.assert_not_called()


class FintBuildMainTest(unittest.TestCase):
    """Tests for the main() function entrypoint of fint_build.py."""

    def setUp(self) -> None:
        super().setUp()
        fake_root = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        )
        (fake_root / ".jiri_manifest").touch()
        self.enterContext(
            mock.patch.object(build_lib, "fuchsia_root", fake_root)
        )

    def test_main_print_artifact_dir_success(self) -> None:
        """Verifies that --print-artifact-dir outputs the correct directory."""
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            context_file = tmp_path / "context.textproto"
            context_file.write_text('artifact_dir: "/mock/artifact/dir"\n')

            # Redirect stdout to capture the printed path
            f_stdout = io.StringIO()
            with contextlib.redirect_stdout(f_stdout):
                exit_code = fint_build.main(
                    ["--context", str(context_file), "--print-artifact-dir"], {}
                )

            self.assertEqual(exit_code, 0)
            self.assertEqual(f_stdout.getvalue().strip(), "/mock/artifact/dir")

    def test_main_print_artifact_dir_missing_context(self) -> None:
        """Verifies that using --print-artifact-dir without --context returns an error."""
        f_stderr = io.StringIO()
        with contextlib.redirect_stderr(f_stderr):
            exit_code = fint_build.main(["--print-artifact-dir"], {})

        self.assertEqual(exit_code, 1)
        self.assertIn(
            "Error: --context is required with --print-artifact-dir",
            f_stderr.getvalue(),
        )

    def test_main_print_job_count_success(self) -> None:
        """Verifies that --print-job-count outputs the correct job count."""
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            context_file = tmp_path / "context.textproto"
            context_file.write_text("job_count: 32\n")

            # Redirect stdout to capture the printed job count
            f_stdout = io.StringIO()
            with contextlib.redirect_stdout(f_stdout):
                exit_code = fint_build.main(
                    ["--context", str(context_file), "--print-job-count"], {}
                )

            self.assertEqual(exit_code, 0)
            self.assertEqual(f_stdout.getvalue().strip(), "32")

    def test_main_print_job_count_default_zero(self) -> None:
        """Verifies that --print-job-count outputs 0 when job_count is omitted."""
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            context_file = tmp_path / "context.textproto"
            context_file.write_text('checkout_dir: "/mock/checkout"\n')

            # Redirect stdout to capture the printed job count
            f_stdout = io.StringIO()
            with contextlib.redirect_stdout(f_stdout):
                exit_code = fint_build.main(
                    ["--context", str(context_file), "--print-job-count"], {}
                )

            self.assertEqual(exit_code, 0)
            self.assertEqual(f_stdout.getvalue().strip(), "0")

    def test_main_print_job_count_missing_context(self) -> None:
        """Verifies that using --print-job-count without --context returns an error."""
        f_stderr = io.StringIO()
        with contextlib.redirect_stderr(f_stderr):
            exit_code = fint_build.main(["--print-job-count"], {})

        self.assertEqual(exit_code, 1)
        self.assertIn(
            "Error: --context is required with --print-job-count",
            f_stderr.getvalue(),
        )

    def test_main_missing_required_args(self) -> None:
        """Verifies that missing static or wrapped_cmd returns 2."""
        # 1. Missing static
        f_stderr = io.StringIO()
        with contextlib.redirect_stderr(f_stderr):
            exit_code = fint_build.main(["--static", "", "--", "ninja"], {})
        self.assertEqual(exit_code, 2)
        self.assertIn(
            "Error: the following arguments are required: --static",
            f_stderr.getvalue(),
        )

        # 2. Missing wrapped_cmd
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".textproto", delete=False
        ) as f:
            f.write("")
            static_path = f.name
        try:
            f_stderr = io.StringIO()
            with contextlib.redirect_stderr(f_stderr):
                exit_code = fint_build.main(["--static", static_path], {})
            self.assertEqual(exit_code, 2)
            self.assertIn(
                "Error: wrapped_cmd is required for build execution",
                f_stderr.getvalue(),
            )
        finally:
            os.unlink(static_path)


class TimerTest(unittest.TestCase):
    """Tests the Timer context manager."""

    def test_timer_measures_duration(self) -> None:
        """Verifies that the Timer correctly measures elapsed time."""
        with mock.patch.object(time, "time") as mock_time:
            # Simulate passage of 5.5 seconds
            mock_time.side_effect = [100.0, 105.5]
            with build_lib.Timer() as t:
                pass
            self.assertEqual(t.duration, 5.5)


class MakeBuildContextTest(unittest.TestCase):
    """Tests the make_build_context helper function."""

    @mock.patch.object(build_lib, "load_static_spec")
    @mock.patch.object(build_lib, "load_context_spec")
    @mock.patch.object(build_lib.HostProperties, "detect")
    def test_make_build_context_with_context_path(
        self,
        mock_detect: MagicMock,
        mock_load_context: MagicMock,
        mock_load_static: MagicMock,
    ) -> None:
        """Verifies make_build_context loads both specs when context path is provided."""
        mock_detect.return_value = build_lib.HostProperties(
            os="linux", cpu="x64"
        )
        static_path = pathlib.Path("fake_static.textproto")
        context_path = pathlib.Path("fake_context.textproto")

        ctx = build_lib.make_build_context(static_path, context_path)

        mock_load_static.assert_called_once_with(static_path)
        mock_load_context.assert_called_once_with(context_path)
        self.assertEqual(ctx.host.os, "linux")

    @mock.patch.object(build_lib, "load_static_spec")
    @mock.patch.object(build_lib.HostProperties, "detect")
    @mock.patch.object(pathlib.Path, "cwd")
    def test_make_build_context_omitted_context_path(
        self,
        mock_cwd: MagicMock,
        mock_detect: MagicMock,
        mock_load_static: MagicMock,
    ) -> None:
        """Verifies make_build_context generates a fallback context spec when context path is omitted."""
        mock_detect.return_value = build_lib.HostProperties(
            os="linux", cpu="x64"
        )
        mock_cwd.return_value = pathlib.Path("/mock/cwd")
        static_path = pathlib.Path("fake_static.textproto")

        with tempfile.TemporaryDirectory() as fake_root_dir:
            fake_root = pathlib.Path(fake_root_dir)
            with mock.patch.object(build_lib, "fuchsia_root", fake_root):
                ctx = build_lib.make_build_context(static_path, None)

                mock_load_static.assert_called_once_with(static_path)
                self.assertEqual(
                    ctx.context_spec.checkout_dir,
                    str(fake_root.resolve()),
                )
                self.assertEqual(ctx.context_spec.build_dir, "/mock/cwd")

    def test_make_build_context_with_explicit_build_dir(self) -> None:
        """Verifies make_build_context uses explicit build_dir if provided."""
        with tempfile.TemporaryDirectory() as tmp_dir:
            static_path = pathlib.Path(tmp_dir) / "static.textproto"
            static_path.write_text("")
            out_dir = pathlib.Path(tmp_dir) / "out_custom"
            out_dir.mkdir()

            ctx = build_lib.make_build_context(
                static_path,
                None,
                build_dir=out_dir,
            )
            self.assertEqual(ctx.context_spec.build_dir, str(out_dir.resolve()))


class BuildDirResolutionTest(unittest.TestCase):
    """Tests for resolving the build directory fallback."""

    def test_resolve_fallback_explicit_build_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            explicit_dir = pathlib.Path(tmp_dir)
            resolved = build_lib.resolve_fallback_build_dir(
                build_dir=explicit_dir
            )
            self.assertEqual(resolved, explicit_dir.resolve())

    def test_resolve_fallback_to_cwd(self) -> None:
        with tempfile.TemporaryDirectory() as fake_root_dir, tempfile.TemporaryDirectory() as tmp_cwd:
            fake_root = pathlib.Path(fake_root_dir)
            with mock.patch.object(build_lib, "fuchsia_root", fake_root):
                with mock.patch.object(pathlib.Path, "cwd") as mock_cwd:
                    mock_cwd.return_value = pathlib.Path(tmp_cwd)
                    resolved = build_lib.resolve_fallback_build_dir()
                    self.assertEqual(resolved, pathlib.Path(tmp_cwd).resolve())

    def test_resolve_fallback_from_fx_build_dir(self) -> None:
        with tempfile.TemporaryDirectory() as fake_root_dir:
            fake_root = pathlib.Path(fake_root_dir)
            fx_build_dir = fake_root / ".fx-build-dir"
            custom_out = fake_root / "out/my_target"
            custom_out.mkdir(parents=True)
            fx_build_dir.write_text("out/my_target\n")

            with mock.patch.object(pathlib.Path, "cwd") as mock_cwd:
                mock_cwd.return_value = fake_root
                with mock.patch.object(build_lib, "fuchsia_root", fake_root):
                    resolved = build_lib.resolve_fallback_build_dir()
                    self.assertEqual(resolved, custom_out.resolve())

    def test_resolve_fallback_from_out_default(self) -> None:
        with tempfile.TemporaryDirectory() as fake_root_dir:
            fake_root = pathlib.Path(fake_root_dir)
            default_out = fake_root / "out/default"
            default_out.mkdir(parents=True)

            with mock.patch.object(pathlib.Path, "cwd") as mock_cwd:
                mock_cwd.return_value = fake_root
                with mock.patch.object(build_lib, "fuchsia_root", fake_root):
                    resolved = build_lib.resolve_fallback_build_dir()
                    self.assertEqual(resolved, default_out.resolve())

    def test_ingest_build_metadata(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            artifact_dir = tmp_path / "artifacts"
            artifact_dir.mkdir(parents=True)

            context_path = tmp_path / "context.textproto"
            context_path.write_text(
                f'artifact_dir: "{artifact_dir}"\n', encoding="utf-8"
            )

            artifacts_path = artifact_dir / build_lib.BUILD_ARTIFACTS_JSON
            initial_artifacts = build_artifacts_pb2.BuildArtifacts(
                failure_summary="Build failed: exit status 124"
            )
            artifacts_path.write_text(
                json_format.MessageToJson(initial_artifacts), encoding="utf-8"
            )

            metadata_path = tmp_path / "output_metadata.json"
            metadata_path.write_text(
                json.dumps(
                    {
                        "timeout": {
                            "log_dir": "/path/to/timeout_logs",
                            "snapshots": ["pstree_stop.json"],
                            "active_processes": [
                                "[CPU] rustc foo.rs (pid 1001)",
                                "[DISK-WAIT] clang++ bar.cc (pid 1002)",
                            ],
                            "total_matching_processes": 3,
                            "total_leaf_processes": 5,
                        }
                    }
                ),
                encoding="utf-8",
            )

            ret = build_lib.ingest_build_metadata(context_path, metadata_path)
            self.assertEqual(ret, 0)

            # Verify build_artifacts.json was updated with active processes
            updated_artifacts = build_artifacts_pb2.BuildArtifacts()
            json_format.Parse(
                artifacts_path.read_text(encoding="utf-8"), updated_artifacts
            )
            summary = updated_artifacts.failure_summary
            self.assertIn("Build failed: exit status 124", summary)
            self.assertIn("Active processes at timeout:", summary)
            self.assertIn("* [CPU] rustc foo.rs (pid 1001)", summary)
            self.assertIn("* [DISK-WAIT] clang++ bar.cc (pid 1002)", summary)
            self.assertIn("... and 1 more (see pstree_stop.json)", summary)

    def test_ingest_build_metadata_initializes_fresh_artifacts_when_absent(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            artifact_dir = tmp_path / "artifacts"
            artifact_dir.mkdir(parents=True)

            context_path = tmp_path / "context.textproto"
            context_path.write_text(
                f'artifact_dir: "{artifact_dir}"\n', encoding="utf-8"
            )

            # Note: build_artifacts.json does NOT exist yet!
            artifacts_path = artifact_dir / build_lib.BUILD_ARTIFACTS_JSON

            metadata_path = tmp_path / "output_metadata.json"
            metadata_path.write_text(
                json.dumps(
                    {
                        "timeout": {
                            "log_dir": "/path/to/timeout_logs",
                            "snapshots": ["pstree_stop.json"],
                            "active_processes": [
                                "[CPU] rustc foo.rs (pid 1001)",
                            ],
                            "total_matching_processes": 1,
                            "total_leaf_processes": 1,
                        }
                    }
                ),
                encoding="utf-8",
            )

            ret = build_lib.ingest_build_metadata(context_path, metadata_path)
            self.assertEqual(ret, 0)

            # Verify build_artifacts.json was created with active processes
            self.assertTrue(artifacts_path.exists())
            updated_artifacts = build_artifacts_pb2.BuildArtifacts()
            json_format.Parse(
                artifacts_path.read_text(encoding="utf-8"), updated_artifacts
            )
            summary = updated_artifacts.failure_summary
            self.assertIn("Active processes at timeout:", summary)
            self.assertIn("* [CPU] rustc foo.rs (pid 1001)", summary)

    def test_ingest_metadata_with_failure_summary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            artifact_dir = tmp_path / "artifacts"
            artifact_dir.mkdir(parents=True)

            context_path = tmp_path / "context.textproto"
            context_path.write_text(
                f'artifact_dir: "{artifact_dir}"\n', encoding="utf-8"
            )

            artifacts_path = artifact_dir / build_lib.BUILD_ARTIFACTS_JSON
            initial_artifacts = build_artifacts_pb2.BuildArtifacts(
                failure_summary="Initial failure"
            )
            artifacts_path.write_text(
                json_format.MessageToJson(initial_artifacts), encoding="utf-8"
            )

            failure_summary_file = tmp_path / "failure_summary.txt"
            failure_summary_file.write_text(
                "1 Failed Action Detected\n[FAILED] foo.o\nerror: syntax error\n",
                encoding="utf-8",
            )

            metadata_path = tmp_path / "output_metadata.json"
            metadata_path.write_text(
                json.dumps({"failure_summary": str(failure_summary_file)}),
                encoding="utf-8",
            )

            ret = build_lib.ingest_build_metadata(context_path, metadata_path)
            self.assertEqual(ret, 0)

            updated_artifacts = build_artifacts_pb2.BuildArtifacts()
            json_format.Parse(
                artifacts_path.read_text(encoding="utf-8"), updated_artifacts
            )
            summary = updated_artifacts.failure_summary
            # Primary failure summary replaces initial preliminary summary
            self.assertNotIn("Initial failure", summary)
            self.assertIn("1 Failed Action Detected", summary)
            self.assertIn("[FAILED] foo.o", summary)
            self.assertEqual(summary.count("1 Failed Action Detected"), 1)

            # Ingesting a second time should detect content is already present and skip duplicating.
            ret2 = build_lib.ingest_build_metadata(context_path, metadata_path)
            self.assertEqual(ret2, 0)
            updated_artifacts2 = build_artifacts_pb2.BuildArtifacts()
            json_format.Parse(
                artifacts_path.read_text(encoding="utf-8"), updated_artifacts2
            )
            self.assertEqual(
                updated_artifacts2.failure_summary.count(
                    "1 Failed Action Detected"
                ),
                1,
            )
            self.assertNotIn(
                "Initial failure", updated_artifacts2.failure_summary
            )

    def test_ingest_metadata_propagates_write_failure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            artifact_dir = tmp_path / "artifacts"
            artifact_dir.mkdir(parents=True)

            context_path = tmp_path / "context.textproto"
            context_path.write_text(
                f'artifact_dir: "{artifact_dir}"\n', encoding="utf-8"
            )

            artifacts_path = artifact_dir / build_lib.BUILD_ARTIFACTS_JSON
            # Corrupt artifacts file to trigger parse/write failure
            artifacts_path.write_text("invalid json", encoding="utf-8")

            failure_summary_file = tmp_path / "failure_summary.txt"
            failure_summary_file.write_text("error", encoding="utf-8")

            metadata_path = tmp_path / "output_metadata.json"
            metadata_path.write_text(
                json.dumps({"failure_summary": str(failure_summary_file)}),
                encoding="utf-8",
            )

            ret = build_lib.ingest_build_metadata(context_path, metadata_path)
            self.assertEqual(ret, 1)


class ProtobufWheelDiscoveryTest(unittest.TestCase):
    """Tests discovery of the prebuilt protobuf wheel archive."""

    def test_find_protobuf_wheel_single(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            wheel_dir = pathlib.Path(tmp_dir)
            wheel = wheel_dir / "protobuf-7.35.1-py3-none-any.whl"
            wheel.touch()
            self.assertEqual(
                protobuf_support._find_protobuf_wheel(wheel_dir), wheel
            )

    def test_find_protobuf_wheel_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            wheel_dir = pathlib.Path(tmp_dir)
            self.assertIsNone(protobuf_support._find_protobuf_wheel(wheel_dir))

    def test_find_protobuf_wheel_multiple_raises(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            wheel_dir = pathlib.Path(tmp_dir)
            (wheel_dir / "protobuf-6.33.0-py3-none-any.whl").touch()
            (wheel_dir / "protobuf-7.35.1-py3-none-any.whl").touch()
            with self.assertRaises(RuntimeError):
                protobuf_support._find_protobuf_wheel(wheel_dir)

    @mock.patch.object(
        protobuf_support, "subprocess", autospec=True, spec_set=True
    )
    def test_ensure_protobuf_wheel_existing_skips_fetch(
        self, mock_subprocess: mock.Mock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            root = pathlib.Path(tmp_dir)
            wheel_dir = root / protobuf_support.PREBUILT_PROTOBUF_WHEEL_DIR
            wheel_dir.mkdir(parents=True)
            wheel = wheel_dir / "protobuf-7.35.1-py3-none-any.whl"
            wheel.touch()
            self.assertEqual(
                protobuf_support._ensure_protobuf_wheel(root), wheel
            )
            mock_subprocess.run.assert_not_called()

    @mock.patch.object(
        protobuf_support, "subprocess", autospec=True, spec_set=True
    )
    def test_ensure_protobuf_wheel_fetches_on_demand(
        self, mock_subprocess: mock.Mock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            root = pathlib.Path(tmp_dir)
            jiri_bin = root / ".jiri_root" / "bin" / "jiri"
            jiri_bin.parent.mkdir(parents=True)
            jiri_bin.touch()
            jiri_bin.chmod(0o755)
            wheel_dir = root / protobuf_support.PREBUILT_PROTOBUF_WHEEL_DIR
            wheel = wheel_dir / "protobuf-7.35.1-py3-none-any.whl"

            def fake_run(
                cmd: list[str], **_kwargs: Any
            ) -> subprocess.CompletedProcess[bytes]:
                wheel_dir.mkdir(parents=True, exist_ok=True)
                wheel.touch()
                return subprocess.CompletedProcess(cmd, 0)

            mock_subprocess.run.side_effect = fake_run
            self.assertEqual(
                protobuf_support._ensure_protobuf_wheel(root), wheel
            )
            mock_subprocess.run.assert_called_once_with(
                [
                    str(jiri_bin),
                    "fetch-package",
                    str(protobuf_support.PREBUILT_PROTOBUF_WHEEL_DIR),
                ],
                cwd=root,
                stdout=sys.stderr,
                check=True,
            )

    def test_ensure_protobuf_wheel_missing_without_jiri_raises(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            root = pathlib.Path(tmp_dir)
            with self.assertRaises(FileNotFoundError):
                protobuf_support._ensure_protobuf_wheel(root)


class TestFintBuildCliBootstrap(unittest.TestCase):
    """Tests for CLI log prefix, lazy --help imports, and standalone execution."""

    @staticmethod
    def _isolated_python_env() -> dict[str, str]:
        """Return an env without workspace or runfiles PYTHONPATH entries.

        Under Bazel host_py_test, sys.executable is a compact
        `python<X>.<Y>-real` binary whose stdlib lives in a sibling
        `lib_python<X>.<Y>.zip`; keep only PYTHONHOME and that stdlib zip so
        CPython starts without exposing workspace paths on sys.path.
        """
        env = {
            k: v
            for k, v in os.environ.items()
            if k not in ("PYTHONPATH", "PYTHONHOME", "PYTHONSAFEPATH")
        }
        py_path = pathlib.Path(sys.executable).absolute()
        stdlib_zip = (
            py_path.parent
            / f"lib_python{sys.version_info.major}.{sys.version_info.minor}.zip"
        )
        if py_path.name.endswith("-real") and stdlib_zip.is_file():
            env["PYTHONHOME"] = str(py_path.parent)
            env["PYTHONPATH"] = str(stdlib_zip)
        return env

    def test_msg_and_ts_msg_preserve_fint_build_prefix(self) -> None:
        out = io.StringIO()
        err = io.StringIO()
        build_lib.msg("hello", file=out)
        build_lib.ts_msg("detail", verbose=True, file=err)
        self.assertEqual(out.getvalue(), "[fint_build.py] hello\n")
        self.assertRegex(
            err.getvalue(), r"^\[\d+\.\d{9}\] \[fint_build\.py\]: detail\n$"
        )

    def test_help_does_not_import_build_lib_or_protobuf(self) -> None:
        self.assertIsNotNone(fint_build.__file__)
        script_path = pathlib.Path(fint_build.__file__ or "").absolute()
        code = (
            "import contextlib, io, runpy, sys\n"
            f"script = {str(script_path)!r}\n"
            "sys.argv = [script, '--help']\n"
            "buf = io.StringIO()\n"
            "with contextlib.redirect_stdout(buf):\n"
            "    try:\n"
            "        runpy.run_path(script, run_name='__main__')\n"
            "    except SystemExit as exc:\n"
            "        assert exc.code == 0, f'unexpected exit code: {exc.code}'\n"
            "    else:\n"
            "        raise AssertionError('--help did not exit')\n"
            "assert 'Python-based fint build command wrapper' in buf.getvalue()\n"
            "for mod in ('tools.integration.fint.build_lib', 'tools.integration.fint.common', 'tools.integration.fint.protobuf_support', 'build_lib', 'google.protobuf'):\n"
            "    assert mod not in sys.modules, f'{mod} was imported eagerly'\n"
        )
        env = self._isolated_python_env()
        with tempfile.TemporaryDirectory() as empty_cwd:
            proc = subprocess.run(
                [sys.executable, "-S", "-c", code],
                cwd=empty_cwd,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                proc.returncode,
                0,
                f"subprocess failed:\nstdout={proc.stdout}\nstderr={proc.stderr}",
            )

            direct = subprocess.run(
                [sys.executable, "-S", str(script_path), "--help"],
                cwd=empty_cwd,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                direct.returncode,
                0,
                f"direct --help failed:\nstdout={direct.stdout}\nstderr={direct.stderr}",
            )
            self.assertIn(
                "Python-based fint build command wrapper", direct.stdout
            )

    def test_standalone_execution_without_pythonpath_resolves_repo_root(
        self,
    ) -> None:
        self.assertIsNotNone(fint_build.__file__)
        script_path = pathlib.Path(fint_build.__file__ or "").absolute()
        with (
            tempfile.TemporaryDirectory() as fake_root_str,
            tempfile.TemporaryDirectory() as other_cwd,
        ):
            fake_root = pathlib.Path(fake_root_str)
            (fake_root / ".jiri_manifest").write_text("")
            fint_dir = fake_root / "tools" / "integration" / "fint"
            fint_dir.mkdir(parents=True)
            copied_script = fint_dir / "fint_build.py"
            copied_script.write_text(script_path.read_text())
            (fint_dir / "build_lib.py").write_text(
                "import pathlib, sys, types\n"
                "assert __name__ == 'tools.integration.fint.build_lib', __name__\n"
                f"fuchsia_root = pathlib.Path({str(fake_root)!r})\n"
                "assert str(fuchsia_root) in sys.path\n"
                "def msg(text, file=sys.stdout):\n"
                "    print(f'[fint_build.py] {text}', file=file)\n"
                "def load_context_spec(_path):\n"
                "    return types.SimpleNamespace(artifact_dir='stub/artifacts')\n"
            )
            env = self._isolated_python_env()
            for cwd in (fake_root_str, other_cwd):
                proc = subprocess.run(
                    [
                        sys.executable,
                        "-S",
                        str(copied_script),
                        "--print-artifact-dir",
                        "--context",
                        "ctx.textproto",
                    ],
                    cwd=cwd,
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(
                    proc.returncode,
                    0,
                    f"standalone failed (cwd={cwd}):\nstdout={proc.stdout}\nstderr={proc.stderr}",
                )
                self.assertEqual(proc.stdout.strip(), "stub/artifacts")


if __name__ == "__main__":
    unittest.main()
