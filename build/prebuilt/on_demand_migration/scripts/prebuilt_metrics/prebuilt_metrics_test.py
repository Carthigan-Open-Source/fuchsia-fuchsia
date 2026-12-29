#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for prebuilt_metrics.py."""

import json
import os
import pathlib
import signal
import stat
import subprocess
import tempfile
import unittest
from collections.abc import Callable, Sequence
from typing import Any
from unittest import mock

import prebuilt_metrics


def _setup_bazel_launcher(
    fuchsia_dir: pathlib.Path, build_dir: pathlib.Path
) -> pathlib.Path:
    top_dir_file = fuchsia_dir / "build" / "bazel" / "config" / "bazel_top_dir"
    top_dir_file.parent.mkdir(parents=True, exist_ok=True)
    top_dir_file.write_text("gen/build/bazel\n", encoding="utf-8")
    wrapper = fuchsia_dir / "build" / "bazel" / "wrapper.bazel.sh"
    wrapper.write_text("#!/bin/bash\n", encoding="utf-8")
    launcher = build_dir / "gen" / "build" / "bazel" / "bazel"
    launcher.parent.mkdir(parents=True, exist_ok=True)
    launcher.symlink_to(wrapper)
    return launcher


def _aquery_json(pin_segments: Sequence[str]) -> str:
    fragments: list[dict[str, Any]] = []
    for idx, segment in enumerate(pin_segments, start=1):
        frag: dict[str, Any] = {"id": idx, "label": segment}
        if idx > 1:
            frag["parentId"] = idx - 1
        fragments.append(frag)
    return json.dumps(
        {
            "targets": [{"id": 1, "label": "//build/prebuilt/jq:jq"}],
            "configuration": [{"id": 1, "mnemonic": "k8-fastbuild"}],
            "pathFragments": fragments,
            "artifacts": [{"id": 1, "pathFragmentId": len(fragments)}],
            "depSetOfFiles": [{"id": 1, "directArtifactIds": [1]}],
            "actions": [
                {
                    "mnemonic": "CipdPrebuiltFetch",
                    "targetId": 1,
                    "configurationId": 1,
                    "inputDepSetIds": [1],
                }
            ],
        }
    )


def _write_profile(profile_path: pathlib.Path, executed: int) -> None:
    events = [
        {
            "cat": "action processing",
            "name": f"Fetching CIPD prebuilt //prebuilt/pkg_{idx}",
            "ph": "X",
            "dur": 50000,
            "args": {"mnemonic": "CipdPrebuiltFetch"},
        }
        for idx in range(executed)
    ]
    profile_path.write_text(
        json.dumps({"traceEvents": events}), encoding="utf-8"
    )


def _make_fx_runner(
    aquery_stdout: str,
    ninja_query_stdout: str,
    ninja_explain_stdout: str,
    executed_counts: Sequence[int],
) -> Callable[..., subprocess.CompletedProcess[str]]:
    remaining = iter(executed_counts)

    def _fake_run(
        cmd: Sequence[str], **_kwargs: Any
    ) -> subprocess.CompletedProcess[str]:
        if "aquery" in cmd:
            return subprocess.CompletedProcess(cmd, 0, aquery_stdout, "")
        if "build" in cmd:
            for arg in cmd:
                if arg.startswith("--profile="):
                    _write_profile(
                        pathlib.Path(arg.removeprefix("--profile=")),
                        next(remaining),
                    )
            return subprocess.CompletedProcess(cmd, 0, "", "")
        if "-t" in cmd:
            return subprocess.CompletedProcess(cmd, 0, ninja_query_stdout, "")
        if "explain" in cmd:
            return subprocess.CompletedProcess(cmd, 0, ninja_explain_stdout, "")
        return subprocess.CompletedProcess(cmd, 0, "", "")

    return _fake_run


class PrebuiltMetricsTest(unittest.TestCase):
    def test_temporarily_append_restores_on_success_and_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            target = pathlib.Path(tmp) / "snapshot"
            archive = pathlib.Path(tmp) / "archive"
            target.write_bytes(b"original\n")
            os.chmod(target, 0o640)
            os.link(target, archive)
            orig_mtime_ns = target.stat().st_mtime_ns
            orig_sigterm = signal.getsignal(signal.SIGTERM)

            with prebuilt_metrics._temporarily_append(target, b"extra\n"):
                self.assertEqual(target.read_bytes(), b"original\nextra\n")
                self.assertEqual(archive.read_bytes(), b"original\n")
                self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o640)
            self.assertEqual(target.read_bytes(), b"original\n")
            self.assertEqual(target.stat().st_mtime_ns, orig_mtime_ns)
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o640)
            self.assertEqual(signal.getsignal(signal.SIGTERM), orig_sigterm)

            with self.assertRaisesRegex(RuntimeError, "boom"):
                with prebuilt_metrics._temporarily_append(target, b"extra\n"):
                    raise RuntimeError("boom")
            self.assertEqual(target.read_bytes(), b"original\n")
            self.assertEqual(target.stat().st_mtime_ns, orig_mtime_ns)
            self.assertEqual(archive.read_bytes(), b"original\n")

            with self.assertRaises(SystemExit) as exit_ctx:
                with prebuilt_metrics._temporarily_append(target, b"extra\n"):
                    os.kill(os.getpid(), signal.SIGTERM)
            self.assertEqual(exit_ctx.exception.code, 143)
            self.assertEqual(target.read_bytes(), b"original\n")
            self.assertEqual(target.stat().st_mtime_ns, orig_mtime_ns)
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o640)
            self.assertEqual(signal.getsignal(signal.SIGTERM), orig_sigterm)

    def test_find_build_dir_reads_fx_build_dir_and_validates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            fuchsia_dir.mkdir()
            with self.assertRaises(ValueError):
                prebuilt_metrics._find_build_dir(fuchsia_dir, None)
            (fuchsia_dir / ".fx-build-dir").write_text(
                "out/core.x64\n", encoding="utf-8"
            )
            self.assertEqual(
                prebuilt_metrics._find_build_dir(fuchsia_dir, None),
                (fuchsia_dir / "out" / "core.x64").resolve(),
            )

    @mock.patch.dict(os.environ, {"FUCHSIA_DIR": "/ambient/fuchsia"})
    @mock.patch.object(
        prebuilt_metrics, "subprocess", autospec=True, spec_set=True
    )
    def test_run_probe_monolithic_and_external_build_dir(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            fuchsia_dir = root / "fuchsia"
            build_dir = (root / "out" / "external").resolve()
            snapshot = fuchsia_dir / ".jiri_root" / "update_history" / "latest"
            snapshot.parent.mkdir(parents=True)
            build_dir.mkdir(parents=True)
            snapshot.write_bytes(b"<manifest/>\n")
            launcher = _setup_bazel_launcher(fuchsia_dir.resolve(), build_dir)
            base_runner = _make_fx_runner(
                aquery_stdout=_aquery_json(
                    ("build", "info", "jiri_snapshot.xml")
                ),
                ninja_query_stdout=(
                    "gen/prebuilt/tzres/LICENSE:\n"
                    "  input: __rule\n"
                    "    ../../.jiri_root/update_history/latest\n"
                ),
                ninja_explain_stdout=(
                    "ninja explain: gen/prebuilt/tzres/LICENSE is dirty\n"
                ),
                executed_counts=(1, 0, 1),
            )
            gn_warmup_snapshot_bytes: list[bytes] = []

            def _recording_runner(
                cmd: Sequence[str], **kwargs: Any
            ) -> subprocess.CompletedProcess[str]:
                if "ninja" in cmd and "-t" not in cmd and "explain" not in cmd:
                    gn_warmup_snapshot_bytes.append(snapshot.read_bytes())
                return base_runner(cmd, **kwargs)

            mock_subprocess.run.side_effect = _recording_runner
            out_path = root / "report.json"
            exit_code = prebuilt_metrics.main(
                (
                    "--fuchsia-dir",
                    str(fuchsia_dir),
                    "--build-dir",
                    str(build_dir),
                    "--bazel-target",
                    "//build/prebuilt/jq:jq",
                    "--gn-output",
                    "gen/prebuilt/tzres/LICENSE",
                    "--output",
                    str(out_path),
                )
            )
            self.assertEqual(exit_code, 0)
            report = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertEqual(report["build_dir"], str(build_dir))
            self.assertEqual(report["pin_strategy"], "monolithic_jiri_snapshot")
            self.assertEqual(
                report["scenarios"]["unrelated_snapshot_change"][
                    "cipd_cache_hits"
                ],
                0,
            )
            self.assertSequenceEqual(
                report["scenarios"]["unrelated_snapshot_change"][
                    "ninja_explain"
                ]["dirtied_gn_targets"],
                ("gen/prebuilt/tzres/LICENSE",),
            )
            self.assertNotIn("target_package_roll", report["scenarios"])
            self.assertEqual(snapshot.read_bytes(), b"<manifest/>\n")
            self.assertSequenceEqual(
                gn_warmup_snapshot_bytes, (b"<manifest/>\n",)
            )
            bazel_cmds = [
                call.args[0]
                for call in mock_subprocess.run.call_args_list
                if "aquery" in call.args[0] or "build" in call.args[0]
            ]
            self.assertEqual(len(bazel_cmds), 4)
            for cmd in bazel_cmds:
                self.assertEqual(cmd[0], str(launcher))
            for call in mock_subprocess.run.call_args_list:
                self.assertEqual(
                    call.kwargs["env"]["FUCHSIA_DIR"],
                    str(fuchsia_dir.resolve()),
                )

    @mock.patch.object(
        prebuilt_metrics, "subprocess", autospec=True, spec_set=True
    )
    def test_run_probe_per_package_rolls_and_refreshes_pins(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            snapshot = fuchsia_dir / ".jiri_root" / "update_history" / "latest"
            snapshot.parent.mkdir(parents=True)
            snapshot.write_bytes(b"<manifest/>\n")
            launcher = _setup_bazel_launcher(fuchsia_dir, build_dir)
            pin_script = (
                fuchsia_dir / "build" / "prebuilt" / "cipd_prebuilt_pins.py"
            )
            pin_script.parent.mkdir(parents=True)
            pin_script.write_text("# stub\n", encoding="utf-8")
            pin_file = (
                build_dir
                / "regenerator_outputs"
                / "cipd_prebuilt_pins"
                / "pins"
                / "prebuilt"
                / "jq.pin"
            )
            pin_file.parent.mkdir(parents=True)
            pin_file.write_bytes(b"pkg v1 id1\n")

            mock_subprocess.run.side_effect = _make_fx_runner(
                aquery_stdout=_aquery_json(
                    (
                        "external",
                        "cipd_prebuilt_pins+",
                        "pins",
                        "prebuilt",
                        "jq.pin",
                    )
                ),
                ninja_query_stdout=(
                    "gen/prebuilt/tzres/LICENSE:\n"
                    "  input: __rule\n"
                    "    gen/build/prebuilt/tzres/tzres.cipd_pin\n"
                ),
                ninja_explain_stdout="",
                executed_counts=(1, 0, 0, 1),
            )
            report = prebuilt_metrics.run_probe(
                fuchsia_dir=fuchsia_dir,
                build_dir=build_dir,
                bazel_config="host",
                bazel_targets=("//build/prebuilt/jq:jq",),
                gn_outputs=("gen/prebuilt/tzres/LICENSE",),
                skip_invalidation_probe=False,
            )
            self.assertEqual(report["build_dir"], "out/default")
            self.assertEqual(report["pin_strategy"], "per_package_pins")
            self.assertEqual(
                report["scenarios"]["unrelated_snapshot_change"][
                    "cipd_cache_hits"
                ],
                1,
            )
            self.assertTrue(
                report["scenarios"]["unrelated_snapshot_change"][
                    "regenerator_pins_refreshed"
                ]
            )
            self.assertEqual(
                report["scenarios"]["target_package_roll"][
                    "expected_reexecuted_target"
                ],
                "//build/prebuilt/jq:jq",
            )
            self.assertEqual(pin_file.read_bytes(), b"pkg v1 id1\n")
            refresh_calls = [
                call
                for call in mock_subprocess.run.call_args_list
                if str(pin_script) in call.args[0]
            ]
            self.assertEqual(len(refresh_calls), 2)
            bazel_cmds = [
                call.args[0]
                for call in mock_subprocess.run.call_args_list
                if "aquery" in call.args[0] or "build" in call.args[0]
            ]
            self.assertEqual(len(bazel_cmds), 5)
            for cmd in bazel_cmds:
                self.assertEqual(cmd[0], str(launcher))

    @mock.patch.object(
        prebuilt_metrics, "subprocess", autospec=True, spec_set=True
    )
    def test_refresh_pins_requires_generated_pins_dir(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            pin_script = (
                fuchsia_dir / "build" / "prebuilt" / "cipd_prebuilt_pins.py"
            )
            pin_script.parent.mkdir(parents=True)
            pin_script.write_text("# stub\n", encoding="utf-8")

            self.assertFalse(
                prebuilt_metrics._refresh_pins_if_present(
                    fuchsia_dir, build_dir
                )
            )
            mock_subprocess.run.assert_not_called()

    @mock.patch.object(
        prebuilt_metrics, "subprocess", autospec=True, spec_set=True
    )
    def test_skip_invalidation_probe_without_snapshot(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            fuchsia_dir = (root / "fuchsia").resolve()
            build_dir = fuchsia_dir / "out" / "default"
            _setup_bazel_launcher(fuchsia_dir, build_dir)
            mock_subprocess.run.side_effect = _make_fx_runner(
                aquery_stdout=_aquery_json(("pins", "jq.pin")),
                ninja_query_stdout=(
                    "gen/prebuilt/tzres/LICENSE:\n"
                    "  input: __rule\n"
                    "    gen/build/prebuilt/tzres/tzres.cipd_pin\n"
                ),
                ninja_explain_stdout="",
                executed_counts=(1, 0),
            )
            out_path = root / "report.json"
            exit_code = prebuilt_metrics.main(
                (
                    "--fuchsia-dir",
                    str(fuchsia_dir),
                    "--build-dir",
                    str(build_dir),
                    "--bazel-target",
                    "//build/prebuilt/jq:jq",
                    "--gn-output",
                    "gen/prebuilt/tzres/LICENSE",
                    "--skip-invalidation-probe",
                    "--output",
                    str(out_path),
                )
            )
            self.assertEqual(exit_code, 0)
            report = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertSequenceEqual(
                tuple(report["scenarios"]), ("warm_steady_state",)
            )
            self.assertEqual(mock_subprocess.run.call_count, 4)

    @mock.patch.object(
        prebuilt_metrics, "subprocess", autospec=True, spec_set=True
    )
    def test_gn_query_and_command_errors(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            _setup_bazel_launcher(fuchsia_dir, build_dir)

            def _unknown_target(
                cmd: Sequence[str], **_kwargs: Any
            ) -> subprocess.CompletedProcess[str]:
                if "aquery" in cmd:
                    return subprocess.CompletedProcess(
                        cmd, 0, _aquery_json(("pins", "jq.pin")), ""
                    )
                if "-t" in cmd:
                    return subprocess.CompletedProcess(
                        cmd,
                        1,
                        "",
                        "ninja: error: unknown target 'missing'\n",
                    )
                for arg in cmd:
                    if arg.startswith("--profile="):
                        _write_profile(
                            pathlib.Path(arg.removeprefix("--profile=")), 0
                        )
                return subprocess.CompletedProcess(cmd, 0, "", "")

            mock_subprocess.run.side_effect = _unknown_target
            with self.assertRaisesRegex(
                RuntimeError, "unknown target 'missing'"
            ):
                prebuilt_metrics.run_probe(
                    fuchsia_dir=fuchsia_dir,
                    build_dir=build_dir,
                    bazel_config="host",
                    bazel_targets=("//build/prebuilt/jq:jq",),
                    gn_outputs=("missing",),
                    skip_invalidation_probe=True,
                )

            report = prebuilt_metrics.run_probe(
                fuchsia_dir=fuchsia_dir,
                build_dir=build_dir,
                bazel_config="host",
                bazel_targets=("//build/prebuilt/jq:jq",),
                gn_outputs=("missing",),
                skip_invalidation_probe=True,
                allow_missing_gn_outputs=True,
            )
            self.assertEqual(report["gn_audit"]["targets"], {})

            mock_subprocess.run.side_effect = None
            mock_subprocess.run.return_value = subprocess.CompletedProcess(
                ("bazel",), 1, "partial stdout\n", "fatal stderr\n"
            )
            with self.assertRaisesRegex(
                RuntimeError, "(?s)fatal stderr.*partial stdout"
            ):
                prebuilt_metrics.run_probe(
                    fuchsia_dir=fuchsia_dir,
                    build_dir=build_dir,
                    bazel_config="host",
                    bazel_targets=("//build/prebuilt/jq:jq",),
                    gn_outputs=(),
                    skip_invalidation_probe=True,
                    allow_missing_gn_outputs=True,
                )

    @mock.patch.object(
        prebuilt_metrics, "subprocess", autospec=True, spec_set=True
    )
    def test_run_probe_rejects_zero_cipd_actions(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            _setup_bazel_launcher(fuchsia_dir, build_dir)
            mock_subprocess.run.return_value = subprocess.CompletedProcess(
                ("bazel",), 0, json.dumps({"actions": []}), ""
            )
            with self.assertRaisesRegex(
                ValueError, r"direct cipd_prebuilt_file\(\)"
            ):
                prebuilt_metrics.run_probe(
                    fuchsia_dir=fuchsia_dir,
                    build_dir=build_dir,
                    bazel_config="host",
                    bazel_targets=("//some:alias",),
                    gn_outputs=(),
                    skip_invalidation_probe=True,
                )

    @mock.patch.object(
        prebuilt_metrics, "subprocess", autospec=True, spec_set=True
    )
    def test_run_probe_refreshes_pins_on_probe_error(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            snapshot = fuchsia_dir / ".jiri_root" / "update_history" / "latest"
            snapshot.parent.mkdir(parents=True)
            snapshot.write_bytes(b"<manifest/>\n")
            _setup_bazel_launcher(fuchsia_dir, build_dir)
            pin_script = (
                fuchsia_dir / "build" / "prebuilt" / "cipd_prebuilt_pins.py"
            )
            pin_script.parent.mkdir(parents=True)
            pin_script.write_text("# stub\n", encoding="utf-8")
            (build_dir / "regenerator_outputs" / "cipd_prebuilt_pins").mkdir(
                parents=True
            )
            base_runner = _make_fx_runner(
                aquery_stdout=_aquery_json(("pins", "jq.pin")),
                ninja_query_stdout="",
                ninja_explain_stdout="",
                executed_counts=(1, 0),
            )
            refresh_snapshots: list[bytes] = []

            def _failing_runner(
                cmd: Sequence[str], **kwargs: Any
            ) -> subprocess.CompletedProcess[str]:
                if str(pin_script) in cmd:
                    refresh_snapshots.append(snapshot.read_bytes())
                    return subprocess.CompletedProcess(cmd, 0, "", "")
                if any(
                    arg.endswith("unrelated_snapshot.profile.gz") for arg in cmd
                ):
                    return subprocess.CompletedProcess(
                        cmd, 1, "", "unrelated build failed\n"
                    )
                return base_runner(cmd, **kwargs)

            mock_subprocess.run.side_effect = _failing_runner
            with self.assertRaisesRegex(RuntimeError, "unrelated build failed"):
                prebuilt_metrics.run_probe(
                    fuchsia_dir=fuchsia_dir,
                    build_dir=build_dir,
                    bazel_config="host",
                    bazel_targets=("//build/prebuilt/jq:jq",),
                    gn_outputs=(),
                    skip_invalidation_probe=False,
                )
            self.assertEqual(len(refresh_snapshots), 2)
            self.assertIn(b"unrelated snapshot probe", refresh_snapshots[0])
            self.assertEqual(refresh_snapshots[1], b"<manifest/>\n")


if __name__ == "__main__":
    unittest.main()
