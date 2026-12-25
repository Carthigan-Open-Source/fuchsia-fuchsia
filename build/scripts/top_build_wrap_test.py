#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for top_build_wrap.py."""

from __future__ import annotations

import argparse
import contextlib
import io
import pathlib
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Mapping, Sequence
from typing import Any
from unittest import mock

from build.resultstore import rs_profile, rsclient, rsproxy_wrap
from build.scripts import python_subprocess, top_build_wrap
from build.tui import build_tui_wrap


class TopBuildWrapTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = tempfile.TemporaryDirectory()
        self.tmp_path = pathlib.Path(self.temp_dir.name)
        self.build_dir = self.tmp_path / "out" / "default"
        self.build_dir.mkdir(parents=True)
        self.log_dir = self.tmp_path / "logs"
        self.log_dir.mkdir(parents=True)

        self.profile_wrapper = str(
            self.tmp_path / top_build_wrap._PROFILE_WRAPPER
        )
        self.profile_cmd = python_subprocess.cmd(
            self.tmp_path, self.tmp_path / top_build_wrap._PROFILE_WRAPPER
        )
        self.reproxy_wrapper = str(
            self.tmp_path / top_build_wrap._REPROXY_WRAPPER
        )
        self.reproxy_cmd = python_subprocess.cmd(
            self.tmp_path, self.tmp_path / top_build_wrap._REPROXY_WRAPPER
        )
        self.rsproxy_wrapper = str(
            self.tmp_path / top_build_wrap._RSPROXY_WRAPPER
        )
        self.rsproxy_cmd = python_subprocess.cmd(
            self.tmp_path, self.tmp_path / top_build_wrap._RSPROXY_WRAPPER
        )

    def tearDown(self) -> None:
        self.temp_dir.cleanup()

    def tui_prefix(
        self,
        log_dir: pathlib.Path,
        options: Sequence[str] = (),
        verbose: bool = False,
    ) -> list[str]:
        """Helper to generate expected TUI prefix via build_tui_wrap."""
        return list(
            build_tui_wrap.generate_buildminder_prefix(
                fuchsia_dir=self.tmp_path,
                log_dir=log_dir,
                buildminder_options=options,
                verbose=verbose,
            )
        )

    def make_context(
        self, environ: Mapping[str, str] | None = None, **kwargs: Any
    ) -> top_build_wrap.WrapContext:
        """Helper to create a WrapContext with test defaults."""
        defaults: dict[str, Any] = {
            "build_dir": self.build_dir,
            "log_dir": self.log_dir,
        }
        defaults.update(kwargs)
        return top_build_wrap.WrapContext(
            top_build_wrap.Config(**defaults),
            environ=environ if environ is not None else {},
            source_dir=self.tmp_path,
        )

    def run_dry_run(
        self,
        executable: Sequence[str],
        source_dir: pathlib.Path,
    ) -> str:
        """Runs a dry-run invocation and returns stdout."""
        cmd = list(executable) + [
            "--dry-run",
            "--build-dir",
            str(self.build_dir),
            "--log-dir",
            str(self.log_dir),
            "--",
            "ninja",
            "target",
        ]
        return python_subprocess.check_output(cmd, source_dir=source_dir)

    def test_execution_env_returns_copy_of_environ(self) -> None:
        base_env = {"FOO": "bar", "PATH": "/bin"}
        context = self.make_context(environ=base_env)
        env = context.execution_env()
        self.assertEqual(env, base_env)
        self.assertIsNot(env, base_env)

    def test_execution_env_merges_layer_env(self) -> None:
        base_env = {"FOO": "bar", "SHARED": "orig"}
        context = self.make_context(environ=base_env)
        mock_layer = top_build_wrap.FeatureLayer(
            name="mock",
            prefix=["mock-wrap"],
            log_dir=self.log_dir,
            env={"BAZ": "qux", "SHARED": "override"},
        )
        with mock.patch.object(
            top_build_wrap.WrapContext,
            "active_layers",
            new_callable=mock.PropertyMock,
            return_value=[mock_layer],
        ):
            env = context.execution_env()
            self.assertEqual(
                env,
                {
                    "FOO": "bar",
                    "SHARED": "override",
                    "BAZ": "qux",
                },
            )

    def test_execution_env_inner_layer_overrides_outer_layer(self) -> None:
        base_env = {"VAR": "base"}
        context = self.make_context(environ=base_env)
        outer_layer = top_build_wrap.FeatureLayer(
            name="outer",
            prefix=[],
            log_dir=self.log_dir,
            env={"VAR": "outer_val", "OUTER": "1"},
        )
        inner_layer = top_build_wrap.FeatureLayer(
            name="inner",
            prefix=[],
            log_dir=self.log_dir,
            env={"VAR": "inner_val", "INNER": "1"},
        )
        with mock.patch.object(
            top_build_wrap.WrapContext,
            "active_layers",
            new_callable=mock.PropertyMock,
            return_value=[outer_layer, inner_layer],
        ):
            env = context.execution_env()
            self.assertEqual(env["VAR"], "inner_val")
            self.assertEqual(env["OUTER"], "1")
            self.assertEqual(env["INNER"], "1")

    def test_all_layers_disabled_by_default(self) -> None:
        context = self.make_context()
        self.assertEqual(context.command_prefix(), [])
        self.assertIsNone(context.tui)
        self.assertIsNone(context.profile)
        self.assertIsNone(context.rbe)
        self.assertIsNone(context.resultstore)
        self.assertIsNone(context.python_forkserver)
        self.assertEqual(context.log_dir, self.log_dir)

    def test_tui_enabled(self) -> None:
        context = self.make_context(tui=True)
        assert context.tui is not None
        assert context.resultstore is not None
        self.assertEqual(
            context.command_prefix(),
            self.tui_prefix(context.tui.log_dir, ["--print_failed_actions"])
            + self.rsproxy_cmd
            + [
                "--auth-type",
                "none",
                "--log-dir",
                str(context.resultstore.log_dir),
                "--",
            ],
        )
        self.assertEqual(context.tui.log_dir.name, top_build_wrap._TUI_LOGS_DIR)
        self.assertEqual(
            context.tui.artifacts, {"log_dir": context.tui.log_dir}
        )

    def test_tui_verbose(self) -> None:
        context = self.make_context(tui=True, verbose=True)
        assert context.tui is not None
        self.assertEqual(
            context.tui.prefix,
            self.tui_prefix(
                context.tui.log_dir,
                ["--print_failed_actions"],
                verbose=True,
            ),
        )

    def test_tui_execution_env(self) -> None:
        context = self.make_context(
            tui=True, environ={"FOO": "bar", "PATH": "/bin"}
        )
        env = context.execution_env()
        self.assertEqual(env["FOO"], "bar")
        self.assertEqual(env[rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY], "1")
        self.assertIn(str(self.tmp_path), env["PYTHONPATH"])
        self.assertIn(str(pathlib.Path(sys.executable).parent), env["PATH"])

    def test_summarize_failures_headless(self) -> None:
        context = self.make_context(summarize_failures=True)
        assert context.tui is not None
        assert context.resultstore is not None
        expected_report = (
            context.log_dir / top_build_wrap.UNSUCCESSFUL_ACTIONS_REPORT_RELPATH
        )
        expected_summary = (
            context.log_dir / top_build_wrap.FAILURE_SUMMARY_RELPATH
        )
        self.assertEqual(
            context.command_prefix(),
            self.tui_prefix(
                context.tui.log_dir,
                [
                    "--print_failed_actions",
                    "--headless",
                    "--unsuccessful_actions_report",
                    str(expected_report),
                ],
            )
            + self.rsproxy_cmd
            + [
                "--auth-type",
                "none",
                "--log-dir",
                str(context.resultstore.log_dir),
                "--",
            ],
        )
        self.assertEqual(
            context.tui.artifacts,
            {
                "log_dir": context.tui.log_dir,
                "unsuccessful_actions": expected_report,
                "failure_summary": expected_summary,
            },
        )

    def test_summarize_failures_interactive(self) -> None:
        context = self.make_context(tui=True, summarize_failures=True)
        assert context.tui is not None
        expected_report = (
            context.log_dir / top_build_wrap.UNSUCCESSFUL_ACTIONS_REPORT_RELPATH
        )
        expected_summary = (
            context.log_dir / top_build_wrap.FAILURE_SUMMARY_RELPATH
        )
        prefix = context.command_prefix()
        self.assertEqual(prefix[: len(context.tui.prefix)], context.tui.prefix)
        self.assertIn("--print_failed_actions", prefix)
        self.assertIn("--unsuccessful_actions_report", prefix)
        self.assertIn(str(expected_report), prefix)
        self.assertNotIn("--write_failed_actions", prefix)
        self.assertNotIn("--headless", prefix)
        self.assertEqual(
            context.tui.artifacts[top_build_wrap.ARTIFACT_UNSUCCESSFUL_ACTIONS],
            expected_report,
        )
        self.assertEqual(
            context.tui.artifacts[top_build_wrap.ARTIFACT_FAILURE_SUMMARY],
            expected_summary,
        )

    def _create_fake_buildsnapshot(self) -> pathlib.Path:
        bin_path = (
            build_tui_wrap._rsclient_bin_dir(self.tmp_path)
            / rsclient.BUILDSNAPSHOT_BIN
        )
        bin_path.parent.mkdir(parents=True, exist_ok=True)
        bin_path.write_text("#!/bin/sh\n", encoding="utf-8")
        return bin_path

    def test_render_failure_summary_disabled_or_dry_run_is_noop(self) -> None:
        self._create_fake_buildsnapshot()
        report_path = (
            self.log_dir / top_build_wrap.UNSUCCESSFUL_ACTIONS_REPORT_RELPATH
        )
        report_path.parent.mkdir(parents=True, exist_ok=True)
        report_path.write_text('{"invocations":{}}', encoding="utf-8")

        for summarize_failures, dry_run in ((False, False), (True, True)):
            with self.subTest(
                summarize_failures=summarize_failures, dry_run=dry_run
            ):
                context = self.make_context(
                    summarize_failures=summarize_failures, dry_run=dry_run
                )
                with mock.patch.object(
                    subprocess, "run", autospec=True
                ) as mock_run:
                    self.assertIsNone(context.render_failure_summary())
                    mock_run.assert_not_called()

    def test_render_failure_summary_missing_snapshot_is_noop(self) -> None:
        self._create_fake_buildsnapshot()
        context = self.make_context(summarize_failures=True)
        with mock.patch.object(subprocess, "run", autospec=True) as mock_run:
            self.assertIsNone(context.render_failure_summary())
            mock_run.assert_not_called()

    def test_render_failure_summary_missing_binary_warns(self) -> None:
        context = self.make_context(summarize_failures=True)
        assert context.tui is not None
        report_path = context.tui.artifacts[
            top_build_wrap.ARTIFACT_UNSUCCESSFUL_ACTIONS
        ]
        report_path.parent.mkdir(parents=True, exist_ok=True)
        report_path.write_text("{}", encoding="utf-8")

        stderr = io.StringIO()
        with (
            contextlib.redirect_stderr(stderr),
            mock.patch.object(subprocess, "run", autospec=True) as mock_run,
        ):
            self.assertIsNone(context.render_failure_summary())
            mock_run.assert_not_called()
        self.assertIn("buildsnapshot binary not found", stderr.getvalue())

    def test_render_failure_summary_writes_compact_summary(self) -> None:
        buildsnapshot_bin = self._create_fake_buildsnapshot()
        context = self.make_context(summarize_failures=True)
        assert context.tui is not None
        report_path = context.tui.artifacts[
            top_build_wrap.ARTIFACT_UNSUCCESSFUL_ACTIONS
        ]
        summary_path = context.tui.artifacts[
            top_build_wrap.ARTIFACT_FAILURE_SUMMARY
        ]
        report_path.parent.mkdir(parents=True, exist_ok=True)
        report_path.write_text('{"invocations":{}}', encoding="utf-8")

        expected_cmd = [
            str(buildsnapshot_bin),
            "summary",
            f"--format={build_tui_wrap.DEFAULT_FAILURE_SUMMARY_FORMAT}",
            "--color=never",
            "--strip_ansi",
            f"--max_bytes={build_tui_wrap.DEFAULT_FAILURE_SUMMARY_MAX_BYTES}",
            str(report_path),
        ]
        rendered = "1 Failed Action(s) Detected\n[FAILED] foo.o\n"
        with mock.patch.object(
            subprocess,
            "run",
            autospec=True,
            return_value=subprocess.CompletedProcess(
                expected_cmd, 0, stdout=rendered, stderr=""
            ),
        ) as mock_run:
            result = context.render_failure_summary()

        self.assertEqual(result, summary_path)
        self.assertEqual(summary_path.read_text(encoding="utf-8"), rendered)
        mock_run.assert_called_once_with(
            expected_cmd,
            check=True,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=top_build_wrap._FAILURE_SUMMARY_TIMEOUT_SECONDS,
        )

    def test_render_failure_summary_empty_output_skips_writing_file(
        self,
    ) -> None:
        self._create_fake_buildsnapshot()
        context = self.make_context(summarize_failures=True)
        assert context.tui is not None
        report_path = context.tui.artifacts[
            top_build_wrap.ARTIFACT_UNSUCCESSFUL_ACTIONS
        ]
        summary_path = context.tui.artifacts[
            top_build_wrap.ARTIFACT_FAILURE_SUMMARY
        ]
        report_path.parent.mkdir(parents=True, exist_ok=True)
        report_path.write_text('{"invocations":{}}', encoding="utf-8")
        # Pre-create a stale summary file to confirm empty output cleans it up.
        summary_path.write_text("stale", encoding="utf-8")

        with mock.patch.object(
            subprocess,
            "run",
            autospec=True,
            return_value=subprocess.CompletedProcess(
                ["buildsnapshot"], 0, stdout="   \n", stderr=""
            ),
        ):
            self.assertIsNone(context.render_failure_summary())

        self.assertFalse(summary_path.exists())

    def test_render_failure_summary_subprocess_errors_degrade_gracefully(
        self,
    ) -> None:
        self._create_fake_buildsnapshot()
        context = self.make_context(summarize_failures=True)
        assert context.tui is not None
        report_path = context.tui.artifacts[
            top_build_wrap.ARTIFACT_UNSUCCESSFUL_ACTIONS
        ]
        summary_path = context.tui.artifacts[
            top_build_wrap.ARTIFACT_FAILURE_SUMMARY
        ]
        report_path.parent.mkdir(parents=True, exist_ok=True)
        report_path.write_text("{bad json", encoding="utf-8")

        error_cases: list[tuple[Exception, str]] = [
            (
                subprocess.CalledProcessError(
                    1, ["buildsnapshot"], stderr="invalid JSON\n"
                ),
                "invalid JSON",
            ),
            (
                subprocess.TimeoutExpired(["buildsnapshot"], 15.0),
                "Timed out",
            ),
            (
                OSError("Permission denied"),
                "Permission denied",
            ),
        ]
        for err, expected_msg in error_cases:
            with self.subTest(err=type(err).__name__):
                stderr = io.StringIO()
                with (
                    contextlib.redirect_stderr(stderr),
                    mock.patch.object(
                        subprocess, "run", autospec=True, side_effect=err
                    ),
                ):
                    self.assertIsNone(context.render_failure_summary())
                self.assertIn(expected_msg, stderr.getvalue())
                self.assertFalse(summary_path.exists())

    def test_summarize_failures_without_resultstore_omits_machine_credentials(
        self,
    ) -> None:
        context = self.make_context(
            needs_reproxy_rbe=True,
            rbe_auth_type="machine",
            resultstore_auth_type="none",
            use_machine_credentials=True,
            enable_resultstore=False,
            summarize_failures=True,
        )
        assert context.rbe is not None
        assert context.resultstore is not None
        self.assertIn("--use-machine-credentials", context.rbe.prefix)
        self.assertIn("--auth-type", context.resultstore.prefix)
        self.assertIn("none", context.resultstore.prefix)
        self.assertNotIn(
            "--use-machine-credentials", context.resultstore.prefix
        )

    def test_resultstore_enabled_passes_machine_credentials(self) -> None:
        context = self.make_context(
            resultstore_auth_type="machine",
            use_machine_credentials=True,
            enable_resultstore=True,
        )
        assert context.resultstore is not None
        self.assertIn("--use-machine-credentials", context.resultstore.prefix)
        self.assertNotIn(
            rs_profile.ENV_RESULTSTORE_NINJA, context.resultstore.env
        )

    def test_config_needs_buildminder_and_rsproxy_mode(self) -> None:
        disabled = top_build_wrap.Config(build_dir=self.build_dir)
        self.assertFalse(disabled.needs_buildminder)
        self.assertIs(disabled.rsproxy_mode, rsproxy_wrap.RsproxyMode.DISABLED)

        for tui, summarize_failures in (
            (True, False),
            (False, True),
            (True, True),
        ):
            local = top_build_wrap.Config(
                build_dir=self.build_dir,
                tui=tui,
                summarize_failures=summarize_failures,
            )
            self.assertTrue(local.needs_buildminder)
            self.assertIs(
                local.rsproxy_mode, rsproxy_wrap.RsproxyMode.LOCAL_JOBSTATUS
            )

        cloud_only = top_build_wrap.Config(
            build_dir=self.build_dir, enable_resultstore=True
        )
        self.assertFalse(cloud_only.needs_buildminder)
        self.assertIs(
            cloud_only.rsproxy_mode, rsproxy_wrap.RsproxyMode.RESULTSTORE
        )

        cloud_with_bm = top_build_wrap.Config(
            build_dir=self.build_dir,
            enable_resultstore=True,
            summarize_failures=True,
        )
        self.assertTrue(cloud_with_bm.needs_buildminder)
        self.assertIs(
            cloud_with_bm.rsproxy_mode, rsproxy_wrap.RsproxyMode.RESULTSTORE
        )

    def test_local_jobstatus_mode_disables_ninja_resultstore_in_env(
        self,
    ) -> None:
        # Even when top_build_wrap.py is run standalone with an ambient
        # RS_rs_service and no FX_INTERNAL_RESULTSTORE_NINJA, the resultstore
        # layer must export FX_INTERNAL_RESULTSTORE_NINJA=0 so rsproxy_wrap.py
        # stays in local JobStatus bridge mode instead of uploading to cloud.
        ambient_env = {"RS_rs_service": "resultstore.googleapis.com:443"}
        for tui, summarize_failures in ((False, True), (True, False)):
            context = self.make_context(
                environ=ambient_env,
                enable_resultstore=False,
                tui=tui,
                summarize_failures=summarize_failures,
            )
            assert context.resultstore is not None
            self.assertEqual(
                context.resultstore.env[rs_profile.ENV_RESULTSTORE_NINJA], "0"
            )
            exec_env = context.execution_env()
            self.assertEqual(exec_env[rs_profile.ENV_RESULTSTORE_NINJA], "0")
            self.assertIs(
                rsproxy_wrap.resolve_mode(
                    exec_env
                    | {
                        rsclient.ENV_JOBSTATUS_ADDR: "unix:///tmp/bm/jobstatus.sock"
                    }
                ),
                rsproxy_wrap.RsproxyMode.LOCAL_JOBSTATUS,
            )

    def test_profile_enabled(self) -> None:
        cache_file = self.build_dir / "hardware_profile.cache.json"
        cache_file.write_text('{"cpu": "x64"}\n', encoding="utf-8")

        context = self.make_context(
            collect_system_profile=True, enable_resultstore=True
        )
        assert context.profile is not None
        prefix = context.command_prefix()

        expected_profile_log = context.profile.artifacts["system_profile"]
        expected_hw_log = context.profile.artifacts["hardware_profile"]
        self.assertTrue(expected_hw_log.exists())
        self.assertEqual(
            expected_hw_log.read_text(encoding="utf-8"), '{"cpu": "x64"}\n'
        )

        self.assertIn(self.profile_wrapper, prefix)
        self.assertIn(str(expected_profile_log), prefix)
        self.assertIn(str(expected_hw_log), prefix)

    def test_profile_artifacts(self) -> None:
        cache_file = self.build_dir / "hardware_profile.cache.json"
        cache_file.write_text("{}", encoding="utf-8")

        context = self.make_context(collect_system_profile=True)
        layer = context.profile
        assert layer is not None
        assert layer.log_dir is not None
        self.assertEqual(layer.log_dir.name, top_build_wrap._BUILD_PROFILE_DIR)
        expected_sys_log = layer.artifacts["system_profile"]
        expected_hw_log = layer.artifacts["hardware_profile"]
        self.assertEqual(expected_sys_log.name, "system_profile.json")
        self.assertEqual(expected_hw_log.name, "hardware_profile.json")
        self.assertEqual(
            layer.prefix,
            self.profile_cmd
            + [
                "--system-log",
                str(expected_sys_log),
                "--",
            ],
        )
        self.assertEqual(
            layer.post_build_uploads, [expected_sys_log, expected_hw_log]
        )

    def test_python_forkserver_enabled(self) -> None:
        context = self.make_context(python_forkserver=True, verbose=True)
        layer = context.python_forkserver
        assert layer is not None
        self.assertEqual(
            layer.log_dir,
            self.log_dir / top_build_wrap._PYTHON_FORKSERVER_LOGS_DIR,
        )
        self.assertEqual(
            context.command_prefix(),
            python_subprocess.cmd(
                self.tmp_path,
                self.tmp_path / top_build_wrap._PYTHON_FORKSERVER_WRAPPER,
                "--build-dir",
                str(self.build_dir),
                "--logdir",
                str(layer.log_dir),
                "--verbose",
                "--",
            ),
        )
        self.assertEqual(
            layer.artifacts["stats"].name, "python_forkserver.stats.json"
        )
        self.assertSequenceEqual(
            layer.post_build_uploads,
            (layer.artifacts["log"], layer.artifacts["stats"]),
        )

    def test_python_forkserver_with_resultstore(self) -> None:
        context = self.make_context(
            python_forkserver=True,
            enable_resultstore=True,
        )
        assert context.python_forkserver is not None
        assert context.resultstore is not None
        prefix = context.command_prefix()

        self.assertIn(str(context.python_forkserver.artifacts["log"]), prefix)
        self.assertIn(str(context.python_forkserver.artifacts["stats"]), prefix)
        self.assertIn(
            context.python_forkserver.artifacts["log"],
            context.resultstore.post_build_uploads,
        )
        self.assertIn(
            context.python_forkserver.artifacts["stats"],
            context.resultstore.post_build_uploads,
        )

    def test_python_forkserver_is_innermost(self) -> None:
        context = self.make_context(
            python_forkserver=True, needs_reproxy_rbe=True
        )
        names = [layer.name for layer in context.active_layers]
        self.assertEqual(names[-2:], ["rbe", "python_forkserver"])

    def test_rbe_enabled_without_resultstore(self) -> None:
        context = self.make_context(
            needs_reproxy_rbe=True,
            enable_resultstore=False,
            rbe_auth_type="oauth",
            reproxy_cfgs=[pathlib.Path("/path/to/reproxy.cfg")],
        )
        prefix = context.command_prefix()

        self.assertIn(self.reproxy_wrapper, prefix)
        self.assertIn("--logdir", prefix)
        assert context.rbe is not None
        self.assertIn(str(context.rbe.log_dir), prefix)
        self.assertIn("--tmpdir", prefix)
        self.assertIn(
            top_build_wrap._REPROXY_TMPDIRS_DIR,
            prefix[prefix.index("--tmpdir") + 1],
        )
        self.assertIn("--auth-type", prefix)
        self.assertIn("oauth", prefix)
        self.assertIn("--cfg", prefix)
        self.assertIn("/path/to/reproxy.cfg", prefix)
        self.assertIn("--async_reproxy_termination", prefix)
        self.assertNotIn(self.rsproxy_wrapper, prefix)

    def test_rbe_enabled_with_resultstore(self) -> None:
        context = self.make_context(
            needs_reproxy_rbe=True,
            enable_resultstore=True,
        )
        assert context.rbe is not None
        prefix = context.command_prefix()

        self.assertIn(self.reproxy_wrapper, prefix)
        self.assertIn(self.rsproxy_wrapper, prefix)
        self.assertIn("--async_reproxy_termination", prefix)

        self.assertIn(str(context.rbe.artifacts["metrics"]), prefix)
        self.assertIn(str(context.rbe.artifacts["rrpl"]), prefix)

    def test_rbe_artifacts(self) -> None:
        context = self.make_context(
            needs_reproxy_rbe=True,
            rbe_auth_type="machine",
            use_machine_credentials=True,
            enable_resultstore=False,
        )
        layer = context.rbe
        self.assertIsNotNone(layer)
        assert layer is not None
        self.assertEqual(layer.log_dir.name, top_build_wrap._REPROXY_LOGS_DIR)
        metrics_file = layer.artifacts["metrics"]
        rrpl_file = layer.artifacts["rrpl"]
        self.assertEqual(metrics_file.name, "rbe_metrics.txt")
        self.assertEqual(rrpl_file.name, "reproxy.rrpl")
        reproxy_tmpdir = (
            self.build_dir
            / top_build_wrap._REPROXY_TMPDIRS_DIR
            / self.log_dir.name
        )
        self.assertEqual(
            layer.prefix,
            self.reproxy_cmd
            + [
                "--logdir",
                str(layer.log_dir),
                "--tmpdir",
                str(reproxy_tmpdir),
                "--auth-type",
                "machine",
                "--use-machine-credentials",
                "--async_reproxy_termination",
                "--",
            ],
        )
        self.assertEqual(
            layer.post_build_uploads,
            [metrics_file, rrpl_file],
        )

    def test_resultstore_uploads(self) -> None:
        context = self.make_context(
            enable_resultstore=True,
            resultstore_auth_type="auto",
            pre_build_uploads=[pathlib.Path("/path/pre.txt")],
            post_build_uploads=[pathlib.Path("/path/post.txt")],
        )
        layer = context.resultstore
        self.assertIsNotNone(layer)
        assert layer is not None
        self.assertEqual(
            layer.log_dir.name,
            top_build_wrap._RSPROXY_LOGS_DIR,
        )
        self.assertEqual(layer.artifacts, {"log_dir": layer.log_dir})
        self.assertEqual(
            layer.prefix,
            self.rsproxy_cmd
            + [
                "--auth-type",
                "auto",
                "--log-dir",
                str(layer.log_dir),
                "--pre_build_uploads",
                "/path/pre.txt",
                "--post_build_uploads",
                "/path/post.txt",
                "--",
            ],
        )

    def test_wrapper_stack_order(self) -> None:
        cache_file = self.build_dir / "hardware_profile.cache.json"
        cache_file.write_text("{}", encoding="utf-8")

        context = self.make_context(
            tui=True,
            enable_resultstore=True,
            collect_system_profile=True,
            needs_reproxy_rbe=True,
        )
        assert context.tui is not None
        prefix = context.command_prefix()

        tui_idx = prefix.index(context.tui.prefix[0])
        rsproxy_idx = prefix.index(self.rsproxy_wrapper)
        profile_idx = prefix.index(self.profile_wrapper)
        reproxy_idx = prefix.index(self.reproxy_wrapper)

        self.assertLess(tui_idx, rsproxy_idx)
        self.assertLess(rsproxy_idx, profile_idx)
        self.assertLess(profile_idx, reproxy_idx)

    def test_resolve_log_dir_explicit(self) -> None:
        config = top_build_wrap.Config(
            build_dir=self.build_dir,
            log_dir=self.log_dir,
        )
        resolved = top_build_wrap.resolve_log_dir(config, self.tmp_path)
        self.assertEqual(resolved, self.log_dir)

    def test_resolve_log_dir_generates_default(self) -> None:
        config = top_build_wrap.Config(build_dir=self.build_dir)
        resolved = top_build_wrap.resolve_log_dir(config, self.tmp_path)
        self.assertTrue(resolved.exists())
        self.assertEqual(resolved.parent.name, self.build_dir.name)
        self.assertEqual(resolved.parent.parent.name, "_build_logs")

    def test_parse_args(self) -> None:
        argv = [
            "--build-dir",
            str(self.build_dir),
            "--log-dir",
            str(self.log_dir),
            "--rbe=1",
            "--resultstore=all",
            "--summarize-failures",
            "--tui=0",
            "--verbose",
            "--dry-run",
            "--",
            "ninja",
            "-j",
            "32",
        ]
        config, command = top_build_wrap.parse_args(argv)
        self.assertIsNotNone(config)
        assert config is not None
        self.assertEqual(config.build_dir, self.build_dir)
        self.assertEqual(config.log_dir, self.log_dir)
        self.assertTrue(config.needs_reproxy_rbe)
        self.assertTrue(config.enable_resultstore)
        self.assertTrue(config.summarize_failures)
        self.assertFalse(config.tui)
        self.assertTrue(config.verbose)
        self.assertTrue(config.dry_run)
        self.assertEqual(command, ["ninja", "-j", "32"])

    def test_parse_args_no_summarize_failures(self) -> None:
        argv = [
            "--build-dir",
            str(self.build_dir),
            "--no-summarize-failures",
            "--",
            "ninja",
        ]
        config, command = top_build_wrap.parse_args(argv)
        self.assertIsNotNone(config)
        assert config is not None
        self.assertFalse(config.summarize_failures)

    def test_property_access_is_side_effect_free(self) -> None:
        context = self.make_context(
            collect_system_profile=True,
            needs_reproxy_rbe=True,
        )
        # Inspecting properties before setup() or command_prefix() should not create directories
        self.assertFalse(
            (self.log_dir / top_build_wrap._BUILD_PROFILE_DIR).exists()
        )
        self.assertFalse(
            (self.log_dir / top_build_wrap._REPROXY_LOGS_DIR).exists()
        )
        assert context.profile is not None
        assert context.rbe is not None
        _ = context.profile.artifacts
        _ = context.rbe.log_dir
        self.assertFalse(
            (self.log_dir / top_build_wrap._BUILD_PROFILE_DIR).exists()
        )
        self.assertFalse(
            (self.log_dir / top_build_wrap._REPROXY_LOGS_DIR).exists()
        )

    def test_parse_args_auth_types(self) -> None:
        argv = [
            "--build-dir",
            str(self.build_dir),
            "--rbe-auth-type",
            "machine",
            "--resultstore-auth-type",
            "oauth",
            "--",
            "ninja",
        ]
        config, command = top_build_wrap.parse_args(argv)
        assert config is not None
        self.assertEqual(config.rbe_auth_type, "machine")
        self.assertEqual(config.resultstore_auth_type, "oauth")

    def test_parse_args_invalid_argument_raises_argument_error(self) -> None:
        with self.assertRaises(argparse.ArgumentError):
            top_build_wrap.parse_args(["--profile=invalid", "--", "ninja"])

    def test_parse_args_missing_build_dir(self) -> None:
        with self.assertRaises(ValueError):
            top_build_wrap.parse_args(["--", "ninja"])

    def test_parse_args_missing_command(self) -> None:
        with self.assertRaises(ValueError):
            top_build_wrap.parse_args(["--build-dir", str(self.build_dir)])

    def test_parse_args_help_returns_none(self) -> None:
        with contextlib.redirect_stdout(io.StringIO()):
            config, command = top_build_wrap.parse_args(["--help"])
        self.assertIsNone(config)
        self.assertEqual(command, [])

    def test_str_to_bool(self) -> None:
        self.assertTrue(top_build_wrap._str_to_bool("1"))
        self.assertTrue(top_build_wrap._str_to_bool("true"))
        self.assertTrue(top_build_wrap._str_to_bool("yes"))
        self.assertFalse(top_build_wrap._str_to_bool("0"))
        self.assertFalse(top_build_wrap._str_to_bool("false"))
        self.assertFalse(top_build_wrap._str_to_bool("no"))
        self.assertFalse(top_build_wrap._str_to_bool(""))
        with self.assertRaises(argparse.ArgumentTypeError):
            top_build_wrap._str_to_bool("ninja")
        with self.assertRaises(argparse.ArgumentTypeError):
            top_build_wrap._str_to_bool("invalid")

    def test_parse_resultstore_mode(self) -> None:
        for val in ("all", "ninja", "bazel", "1", "true", "yes"):
            self.assertTrue(top_build_wrap._parse_resultstore_mode(val))
        for val in ("none", "0", "false", "no", ""):
            self.assertFalse(top_build_wrap._parse_resultstore_mode(val))
        with self.assertRaises(argparse.ArgumentTypeError):
            top_build_wrap._parse_resultstore_mode("invalid")

    def test_standalone_cli_dry_run(self) -> None:
        script_path = pathlib.Path(top_build_wrap.__file__).absolute()
        stdout = self.run_dry_run(
            [sys.executable, "-S", str(script_path)],
            source_dir=script_path.parent.parent.parent,
        )
        self.assertEqual(stdout, "ninja target")

    @mock.patch("os.execvpe")
    def test_main_delegates_to_execvpe(self, mock_execvpe: mock.Mock) -> None:
        argv = [
            "--build-dir",
            str(self.build_dir),
            "--log-dir",
            str(self.log_dir),
            "--",
            "ninja",
            "target",
        ]
        top_build_wrap.main(argv, {})
        mock_execvpe.assert_called_once_with(
            "ninja", ["ninja", "target"], mock.ANY
        )


if __name__ == "__main__":
    unittest.main()
