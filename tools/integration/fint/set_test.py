#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for should_build, set_lib, fint_set, and the fint wrapper."""

import contextlib
import io
import json
import os
import pathlib
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Callable, Iterator, Mapping, Sequence
from typing import Any, cast
from unittest import mock

from build.force_clean import force_clean_if_needed
from tools.integration.fint import common
from tools.integration.fint import fint_set as set_cli
from tools.integration.fint import set_lib, should_build
from tools.integration.fint.proto import (
    context_pb2,
    set_artifacts_pb2,
    static_pb2,
)


class _RecordedSubprocesses:
    """Recorded subprocess invocations captured by _mock_subprocesses."""

    def __init__(self) -> None:
        self.commands_run: list[list[str]] = []
        self.captured_stdin: list[str] = []


@contextlib.contextmanager
def _mock_subprocesses(
    *,
    mock_stdout: str = "",
    mock_stderr: str = "",
    fail: bool = False,
    on_run: Callable[[list[str], str | None], tuple[str, str]] | None = None,
) -> Iterator[_RecordedSubprocesses]:
    """Patch subprocess.run and common.run_streaming for unit tests."""
    recorded = _RecordedSubprocesses()

    def _dispatch(
        cmd: Sequence[str], stdin_data: str | None
    ) -> tuple[str, str]:
        cmd_list = list(cmd)
        recorded.commands_run.append(cmd_list)
        recorded.captured_stdin.append("" if stdin_data is None else stdin_data)
        if on_run is not None:
            return on_run(cmd_list, stdin_data)
        if fail:
            raise subprocess.CalledProcessError(
                1, cmd_list, output=mock_stdout, stderr=mock_stderr
            )
        return mock_stdout, mock_stderr

    def _fake_run(
        cmd: Sequence[str], *args: Any, **kwargs: Any
    ) -> subprocess.CompletedProcess[str]:
        del args
        out, err = _dispatch(cmd, kwargs.get("input"))
        return subprocess.CompletedProcess(list(cmd), 0, stdout=out, stderr=err)

    def _fake_run_streaming(
        cmd: Sequence[str], *, env: Mapping[str, str] | None = None
    ) -> tuple[str, str]:
        del env
        return _dispatch(cmd, None)

    with (
        mock.patch.object(
            subprocess, "run", side_effect=_fake_run, autospec=True
        ),
        mock.patch.object(
            common,
            "run_streaming",
            side_effect=_fake_run_streaming,
            autospec=True,
        ),
    ):
        yield recorded


def _assert_subset(
    test: unittest.TestCase,
    subset: Sequence[str],
    items: Sequence[str],
    *,
    order_matters: bool = False,
    allow_duplicates: bool = False,
) -> None:
    indices: dict[str, int] = {}
    for i, item in enumerate(items):
        if not allow_duplicates and item in indices:
            test.fail(
                f"Duplicate item {item!r} found at indices {indices[item]} and {i}"
            )
        indices[item] = i
    prev = -1
    for i, target in enumerate(subset):
        if target not in indices:
            test.fail(f"Expected to find {target!r} in {items!r}")
        idx = indices[target]
        if order_matters and idx < prev:
            test.fail(
                f"Expected {subset[i - 1]!r} to precede {target!r}, but it came after"
            )
        prev = idx


_LINUX_X64 = common.HostProperties(os="linux", cpu="x64")
_MAC_X64 = common.HostProperties(os="mac", cpu="x64")


class LazyImportTest(unittest.TestCase):
    """Verify importing set CLI and running -help skips protobuf."""

    def test_cli_import_and_help_do_not_load_protobuf(self) -> None:
        code = (
            "import contextlib, io, sys\n"
            "from tools.integration.fint import fint_set\n"
            "with contextlib.redirect_stdout(io.StringIO()):\n"
            "    assert fint_set.main(['-help']) == 0\n"
            "assert 'google.protobuf' not in sys.modules, 'google.protobuf imported eagerly'\n"
            "assert 'tools.integration.fint.set_lib' not in sys.modules\n"
            "assert 'tools.integration.fint.common' not in sys.modules\n"
            "assert 'tools.integration.fint.protobuf_support' not in sys.modules\n"
        )
        env = dict(os.environ)
        env["PYTHONPATH"] = os.pathsep.join(sys.path)
        proc = subprocess.run(
            [sys.executable, "-S", "-c", code],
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


class SetImplTest(unittest.TestCase):
    """Tests for _set_impl and run_set."""

    def _make_specs(
        self, build_dir: str
    ) -> tuple[static_pb2.Static, context_pb2.Context]:
        static = static_pb2.Static(
            board="boards/x64.gni",
            compilation_mode=static_pb2.Static.COMPILATION_MODE_DEBUG,
            product="products/bringup.gni",
            target_arch=static_pb2.Static.X64,
            variants=["asan"],
        )
        context = context_pb2.Context(
            checkout_dir="/path/to/checkout",
            build_dir=build_dir,
            artifact_dir="/tmp/fint-set-artifacts",
        )
        return static, context

    def test_sets_artifacts_metadata_fields(self) -> None:
        with tempfile.TemporaryDirectory() as build_dir, _mock_subprocesses():
            static, context = self._make_specs(build_dir)
            artifacts = set_lib._set_impl(
                static, context, _LINUX_X64, skip_local_args=False
            )
            self.assertEqual(
                artifacts.metadata,
                set_artifacts_pb2.SetArtifacts.Metadata(
                    board="boards/x64.gni",
                    compilation_mode="debug",
                    product="products/bringup.gni",
                    target_arch="x64",
                    variants=["asan"],
                ),
            )
            self.assertEqual(artifacts.failure_summary, "")

    def test_requires_checkout_dir_and_build_dir(self) -> None:
        static = static_pb2.Static(
            compilation_mode=static_pb2.Static.COMPILATION_MODE_DEBUG,
            target_arch=static_pb2.Static.X64,
        )
        with self.assertRaisesRegex(ValueError, "checkout_dir must be set"):
            set_lib._set_impl(
                static,
                context_pb2.Context(build_dir="/tmp/b"),
                _LINUX_X64,
            )

        with self.assertRaisesRegex(ValueError, "build_dir must be set"):
            set_lib._set_impl(
                static,
                context_pb2.Context(checkout_dir="/tmp/c"),
                _LINUX_X64,
            )

    def test_run_set_validates_context_dirs_before_force_clean(self) -> None:
        static = static_pb2.Static(
            compilation_mode=static_pb2.Static.COMPILATION_MODE_DEBUG,
            target_arch=static_pb2.Static.X64,
        )
        with tempfile.TemporaryDirectory() as td:
            existing_dir = pathlib.Path(td) / "existing"
            existing_dir.mkdir()
            cases = [
                (
                    "empty_build_dir",
                    context_pb2.Context(checkout_dir=str(existing_dir)),
                    "build_dir must be set",
                ),
                (
                    "empty_checkout_dir_missing_build_dir",
                    context_pb2.Context(
                        build_dir=str(pathlib.Path(td) / "missing")
                    ),
                    "checkout_dir must be set",
                ),
                (
                    "empty_checkout_dir_existing_build_dir",
                    context_pb2.Context(build_dir=str(existing_dir)),
                    "checkout_dir must be set",
                ),
            ]
            for name, context, want_msg in cases:
                with (
                    self.subTest(name=name),
                    mock.patch.object(
                        common.HostProperties,
                        "detect_supported",
                        return_value=_LINUX_X64,
                        autospec=True,
                    ),
                    mock.patch.object(
                        set_lib.force_clean_if_needed,
                        "force_clean_if_needed",
                        autospec=True,
                    ) as mock_force_clean,
                ):
                    with self.assertRaisesRegex(set_lib.SetError, want_msg):
                        set_lib.run_set(static, context)
                    mock_force_clean.assert_not_called()

    def test_propagates_regenerator_stdout_and_stderr_to_failure_summary(
        self,
    ) -> None:
        with (
            tempfile.TemporaryDirectory() as build_dir,
            _mock_subprocesses(
                mock_stdout="some stdout\n",
                mock_stderr="some stderr\n",
                fail=True,
            ),
        ):
            static, context = self._make_specs(build_dir)
            with self.assertRaises(set_lib.SetError) as ctx:
                set_lib._set_impl(
                    static, context, _LINUX_X64, skip_local_args=False
                )
            assert ctx.exception.artifacts is not None
            self.assertEqual(
                ctx.exception.artifacts.failure_summary,
                "some stdout\nsome stderr\n",
            )

    def test_rbe_flags(self) -> None:
        cases: list[tuple[str, dict[str, bool], bool]] = [
            ("rust", {"rust_rbe_enable": True}, True),
            ("cxx", {"cxx_rbe_enable": True}, True),
            ("link", {"link_rbe_enable": True}, True),
            ("bazel_only", {"bazel_rbe_enable": True}, False),
            ("none", {}, False),
        ]
        for name, overrides, want_rbe in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as bd:
                static, context = self._make_specs(bd)
                for k, v in overrides.items():
                    setattr(static, k, v)
                with _mock_subprocesses(mock_stdout="ok"):
                    artifacts = set_lib._set_impl(
                        static,
                        context,
                        _LINUX_X64,
                    )
                self.assertTrue(
                    artifacts.gn_trace_path.startswith(context.artifact_dir)
                )
                self.assertEqual(artifacts.enable_rbe, want_rbe)

    def test_build_event_service_canonicalization(self) -> None:
        self.assertEqual(
            set_lib._canonicalize_build_event_service("resultstore_infra"),
            "resultstore",
        )
        self.assertEqual(
            set_lib._canonicalize_build_event_service("sponge_infra"),
            "sponge",
        )
        self.assertEqual(
            set_lib._canonicalize_build_event_service("custom"), "custom"
        )
        with tempfile.TemporaryDirectory() as build_dir:
            static, context = self._make_specs(build_dir)
            static.build_event_service = "resultstore_infra"
            static.build_event_service_ninja = "sponge_prod"
            with _mock_subprocesses():
                artifacts = set_lib._set_impl(static, context, _LINUX_X64)
            self.assertEqual(artifacts.build_event_service, "resultstore")
            self.assertEqual(artifacts.build_event_service_ninja, "sponge")

    def test_populates_experiments(self) -> None:
        with tempfile.TemporaryDirectory() as build_dir:
            static, context = self._make_specs(build_dir)
            static.experiments.append("use_test_pilot")
            with _mock_subprocesses():
                artifacts = set_lib._set_impl(static, context, _LINUX_X64)
            self.assertEqual(
                list(artifacts.experiment_specs), ["use_test_pilot"]
            )
            self.assertEqual(
                list(artifacts.enabled_experiments), ["use_test_pilot"]
            )

    def test_resets_temporary_go_cache(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmp_dir,
            tempfile.TemporaryDirectory() as build_dir,
            mock.patch.object(tempfile, "gettempdir", return_value=tmp_dir),
        ):
            cache_dir = pathlib.Path(tmp_dir) / "fuchsia_go_cache"
            cache_dir.mkdir()
            stale = cache_dir / "stale"
            stale.write_text("stale")
            static, context = self._make_specs(build_dir)
            static.use_temporary_go_cache = True
            with _mock_subprocesses():
                set_lib._set_impl(static, context, _LINUX_X64)
            self.assertFalse(stale.exists())
            self.assertEqual(list(cache_dir.iterdir()), [])

    def test_run_set_falls_back_to_error_text_for_empty_failure_summary(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            checkout = pathlib.Path(tmp_dir) / "checkout"
            build_dir = pathlib.Path(tmp_dir) / "out"
            checkout.mkdir()
            static = static_pb2.Static(
                compilation_mode=static_pb2.Static.COMPILATION_MODE_DEBUG,
                target_arch=static_pb2.Static.X64,
            )
            context = context_pb2.Context(
                checkout_dir=str(checkout), build_dir=str(build_dir)
            )
            with (
                _mock_subprocesses(fail=True),
                mock.patch.object(set_lib, "_force_clean_if_needed"),
                self.assertRaises(set_lib.SetError) as ctx,
            ):
                set_lib.run_set(static, context)
            assert ctx.exception.artifacts is not None
            self.assertEqual(
                ctx.exception.artifacts.failure_summary, str(ctx.exception)
            )
            self.assertIn(
                "exit status 1", ctx.exception.artifacts.failure_summary
            )

    def test_run_set_does_not_swallow_programming_errors(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            static, context = self._make_specs(tmp_dir)
            with (
                mock.patch.object(
                    set_lib,
                    "_force_clean_if_needed",
                    side_effect=TypeError("bug"),
                ),
                self.assertRaises(TypeError),
            ):
                set_lib.run_set(static, context)

    def test_skip_if_unaffected_sets_skip_build(self) -> None:
        with tempfile.TemporaryDirectory() as build_dir:
            static, context = self._make_specs(build_dir)
            static.skip_if_unaffected = True
            context.changed_files.append(
                context_pb2.Context.ChangedFile(path="src/foo.cc")
            )

            def on_run(cmd: list[str], _stdin: str | None) -> tuple[str, str]:
                if len(cmd) >= 5 and cmd[1] == "analyze":
                    pathlib.Path(cmd[4]).write_text(
                        json.dumps(
                            {"status": should_build._AnalyzeStatus.NOT_AFFECTED}
                        )
                    )
                return "", ""

            with _mock_subprocesses(on_run=on_run):
                artifacts = set_lib._set_impl(static, context, _LINUX_X64)
            self.assertTrue(artifacts.skip_build)


class GetEnabledExperimentsTest(unittest.TestCase):
    """Tests for _get_enabled_experiments."""

    def test_stratification(self) -> None:
        supported = ("exp0", "exp30", "exp50", "exp100", "exp_default")
        experiments = [
            "exp0:0",
            "exp30:30",
            "exp50:50",
            "exp100:100",
            "exp_default",
        ]
        counts: dict[str, int] = {}
        for i in range(100):

            def fake_rand(bound: int, val: int = i) -> int:
                self.assertEqual(bound, 100)
                return val

            got = set_lib._get_enabled_experiments(
                experiments,
                rand_int=fake_rand,
                supported_experiments=supported,
            )
            for exp in got:
                counts[exp] = counts.get(exp, 0) + 1
        self.assertEqual(
            counts,
            {
                "exp30": 30,
                "exp50": 50,
                "exp100": 100,
                "exp_default": 100,
            },
        )

    def test_errors(self) -> None:
        supported = ("exp30",)
        cases = [
            ("empty", [""], "Experiments must be non-empty"),
            (
                "too many colons",
                ["exp30:50:60"],
                'Invalid experiment format: "exp30:50:60"',
            ),
            (
                "unsupported",
                ["unsupported_exp"],
                'unsupported experiment "unsupported_exp"',
            ),
            (
                "unsupported with pct",
                ["unsupported_exp:50"],
                'unsupported experiment "unsupported_exp"',
            ),
            (
                "non-integer pct",
                ["exp30:abc"],
                'Invalid experiment format: "exp30:abc"',
            ),
            (
                "empty pct",
                ["exp30:"],
                'Invalid experiment format: "exp30:"',
            ),
            (
                "negative pct",
                ["exp30:-1"],
                "invalid experiment percentage -1, must be between 0 and 100",
            ),
            (
                "over 100 pct",
                ["exp30:101"],
                "invalid experiment percentage 101, must be between 0 and 100",
            ),
        ]
        for name, experiments, want in cases:
            with self.subTest(name=name):
                with self.assertRaises(ValueError) as ctx:
                    set_lib._get_enabled_experiments(
                        experiments, supported_experiments=supported
                    )
                self.assertIn(want, str(ctx.exception))


class RunGenTest(unittest.TestCase):
    """Tests for _run_gen."""

    def test_regenerator_flags(self) -> None:
        cases: list[
            tuple[str, static_pb2.Static, str, bool, list[str], list[str]]
        ] = [
            (
                "gn trace",
                static_pb2.Static(),
                "/tmp/gn_trace.json",
                False,
                ["--gn-tracelog=/tmp/gn_trace.json"],
                ["--color"],
            ),
            (
                "tty color",
                static_pb2.Static(),
                "",
                True,
                ["--color"],
                [],
            ),
            (
                "ide files",
                static_pb2.Static(ide_files=["json", "vs"]),
                "",
                False,
                ["--gn-ide=json", "--gn-ide=vs"],
                [],
            ),
            (
                "export rust project enabled",
                static_pb2.Static(export_rust_project=True),
                "",
                False,
                [],
                ["--no-export-rust-project"],
            ),
            (
                "export rust project disabled",
                static_pb2.Static(export_rust_project=False),
                "",
                False,
                ["--no-export-rust-project"],
                [],
            ),
            (
                "json ide scripts",
                static_pb2.Static(json_ide_scripts=["foo.py", "bar.py"]),
                "",
                False,
                [
                    "--gn-json-ide-script=foo.py",
                    "--gn-json-ide-script=bar.py",
                ],
                [],
            ),
        ]
        for (
            name,
            static,
            trace_path,
            is_tty,
            expected_opts,
            unexpected_opts,
        ) in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as bd:
                context = context_pb2.Context(
                    checkout_dir="/path/to/checkout", build_dir=bd
                )
                with _mock_subprocesses(mock_stdout="some stdout") as runner:
                    output = set_lib._run_gen(
                        static,
                        context,
                        _MAC_X64,
                        trace_path,
                        ["arg1", "arg2"],
                        is_tty=is_tty,
                    )
                self.assertEqual(output, "some stdout")
                self.assertEqual(len(runner.commands_run), 2)
                cmd = runner.commands_run[1]
                self.assertEqual(
                    cmd[:5],
                    [
                        "/path/to/checkout/build/regenerator",
                        "--fuchsia-dir",
                        "/path/to/checkout",
                        "--fuchsia-build-dir",
                        bd,
                    ],
                )
                _assert_subset(self, expected_opts, cmd[5:])
                for opt in unexpected_opts:
                    self.assertNotIn(opt, cmd[5:])
                self.assertTrue((pathlib.Path(bd) / "args.gn").is_file())

    def test_falls_back_to_unformatted_args_on_gn_format_error(self) -> None:
        with tempfile.TemporaryDirectory() as bd:
            context = context_pb2.Context(
                checkout_dir="/path/to/checkout", build_dir=bd
            )

            def on_run(cmd: list[str], _stdin: str | None) -> tuple[str, str]:
                if len(cmd) >= 2 and cmd[1] == "format":
                    raise subprocess.CalledProcessError(
                        1, cmd, output="parse err", stderr=""
                    )
                return "regen ok", ""

            with _mock_subprocesses(on_run=on_run):
                output = set_lib._run_gen(
                    static_pb2.Static(),
                    context,
                    _LINUX_X64,
                    "",
                    ["a=1", "b=2"],
                    is_tty=False,
                )
            self.assertEqual(output, "regen ok")
            self.assertEqual(
                (pathlib.Path(bd) / "args.gn").read_text(), "a=1\nb=2"
            )

    def test_aborts_without_writing_args_gn_on_keyboard_interrupt(self) -> None:
        with tempfile.TemporaryDirectory() as bd:
            context = context_pb2.Context(
                checkout_dir="/path/to/checkout", build_dir=bd
            )

            def on_run(cmd: list[str], _stdin: str | None) -> tuple[str, str]:
                del cmd
                raise KeyboardInterrupt()

            with (
                _mock_subprocesses(on_run=on_run) as runner,
                self.assertRaises(KeyboardInterrupt),
            ):
                set_lib._run_gen(
                    static_pb2.Static(),
                    context,
                    _LINUX_X64,
                    "",
                    ["arg1=true"],
                    is_tty=False,
                )
            self.assertEqual(len(runner.commands_run), 1)
            self.assertFalse((pathlib.Path(bd) / "args.gn").exists())


class ToGNValueTest(unittest.TestCase):
    """Tests for _to_gn_value."""

    def test_values(self) -> None:
        self.assertEqual(set_lib._to_gn_value(True), "true")
        self.assertEqual(set_lib._to_gn_value(False), "false")
        self.assertEqual(set_lib._to_gn_value(""), '""')
        self.assertEqual(set_lib._to_gn_value("foo"), '"foo"')
        self.assertEqual(
            set_lib._to_gn_value(r'a\b"c$d${e}'),
            r'"a\\b\"c\$d\${e}"',
        )
        self.assertEqual(set_lib._to_gn_value("{x=5}"), "{x=5}")
        self.assertEqual(set_lib._to_gn_value([]), "[]")
        self.assertEqual(set_lib._to_gn_value(["foo"]), '["foo"]')
        self.assertEqual(set_lib._to_gn_value(["foo", "bar"]), '["foo","bar"]')
        with self.assertRaises(TypeError):
            set_lib._to_gn_value(cast(Any, 123))


class GenArgsTest(unittest.TestCase):
    """Tests for gen_args."""

    def _run_gen_args(
        self,
        *,
        static: static_pb2.Static | None = None,
        context: context_pb2.Context | None = None,
        checkout_files: Sequence[str] = (),
        skip_local_args: bool = False,
        assembly_overrides: Sequence[str] = (),
        enabled_experiments: Sequence[str] = (),
    ) -> tuple[list[str], str, str]:
        with tempfile.TemporaryDirectory() as tmp_dir:
            checkout_dir = os.path.join(tmp_dir, "checkout")
            build_dir = os.path.join(tmp_dir, "build")
            os.makedirs(checkout_dir, exist_ok=True)
            for rel in checkout_files:
                full = pathlib.Path(checkout_dir) / rel
                full.parent.mkdir(parents=True, exist_ok=True)
                full.write_text("")
            s = static or static_pb2.Static(
                target_arch=static_pb2.Static.X64,
                compilation_mode=static_pb2.Static.COMPILATION_MODE_DEBUG,
            )
            c = context_pb2.Context()
            if context is not None:
                c.CopyFrom(context)
            c.checkout_dir = checkout_dir
            c.build_dir = build_dir
            args = set_lib.gen_args(
                s,
                c,
                skip_local_args=skip_local_args,
                assembly_overrides_strings=assembly_overrides,
                enabled_experiments=enabled_experiments,
            )
            return args, checkout_dir, build_dir

    def test_modes_and_toolchains(self) -> None:
        args, _, _ = self._run_gen_args(
            static=static_pb2.Static(
                target_arch=static_pb2.Static.ARM64,
                compilation_mode=static_pb2.Static.COMPILATION_MODE_RELEASE,
            )
        )
        _assert_subset(
            self, ['target_cpu="arm64"', 'compilation_mode="release"'], args
        )

        args, _, _ = self._run_gen_args(
            static=static_pb2.Static(
                target_arch=static_pb2.Static.X64,
                compilation_mode=static_pb2.Static.COMPILATION_MODE_SANITIZER,
            ),
            context=context_pb2.Context(
                clang_toolchain_dir="/tmp/clang_toolchain/",
                gcc_toolchain_dir="/tmp/gcc_toolchain",
                rust_toolchain_dir="/tmp/rust_toolchain/",
                rust_bindgen_dir="/tmp/rust_bindgen/",
                crubit_dir="/tmp/crubit/",
                pgo_profile_path="/tmp/pgo_profile_path/",
                sdk_id="789",
                release_version="1234",
            ),
        )
        _assert_subset(
            self,
            [
                'compilation_mode="sanitizer"',
                'clang_prefix="/tmp/clang_toolchain/bin"',
                'gcc_tool_dir="/tmp/gcc_toolchain/bin"',
                'rustc_prefix="/tmp/rust_toolchain"',
                'rust_bindgen_prefix="/tmp/rust_bindgen"',
                'crubit_prefix="/tmp/crubit"',
                'pgo_profile_path="/tmp/pgo_profile_path"',
                'sdk_id="789"',
                'build_info_version="1234"',
            ],
            args,
        )

    def test_validation_errors(self) -> None:
        with self.assertRaisesRegex(
            ValueError, "target_arch must be set if board is not"
        ):
            self._run_gen_args(
                static=static_pb2.Static(
                    compilation_mode=static_pb2.Static.COMPILATION_MODE_DEBUG
                )
            )
        with self.assertRaisesRegex(
            ValueError, "compilation_mode is unspecified or invalid"
        ):
            self._run_gen_args(
                static=static_pb2.Static(target_arch=static_pb2.Static.X64)
            )
        bad_mode_static = static_pb2.Static(target_arch=static_pb2.Static.X64)
        bad_mode_static.compilation_mode = cast(Any, 99)
        with self.assertRaisesRegex(ValueError, "unknown compilation_mode"):
            self._run_gen_args(static=bad_mode_static)
        # Board alone satisfies the target_arch check.
        args, _, _ = self._run_gen_args(
            static=static_pb2.Static(
                board="boards/x64.gni",
                compilation_mode=static_pb2.Static.COMPILATION_MODE_BALANCED,
            )
        )
        self.assertFalse(any(a.startswith("target_cpu=") for a in args))
        _assert_subset(
            self, ['build_info_board="x64"', 'import("//boards/x64.gni")'], args
        )

    def test_test_durations_file(self) -> None:
        static = static_pb2.Static(
            target_arch=static_pb2.Static.X64,
            compilation_mode=static_pb2.Static.COMPILATION_MODE_DEBUG,
            test_durations_file="test_durations/foo.json",
            default_test_durations_file="test_durations/default.json",
        )
        args, _, _ = self._run_gen_args(
            static=static, checkout_files=["test_durations/foo.json"]
        )
        _assert_subset(
            self,
            [
                'default_test_durations_file="test_durations/default.json"',
                'test_durations_file="test_durations/foo.json"',
            ],
            args,
        )

        args, _, _ = self._run_gen_args(static=static)
        _assert_subset(
            self, ['test_durations_file="test_durations/default.json"'], args
        )
        self.assertNotIn(
            'default_test_durations_file="test_durations/default.json"', args
        )

    def test_packages_variants_coverage_and_ordering(self) -> None:
        args, _, _ = self._run_gen_args(
            static=static_pb2.Static(
                target_arch=static_pb2.Static.X64,
                compilation_mode=static_pb2.Static.COMPILATION_MODE_DEBUG,
                product="products/core.gni",
                target_labels=["//dt1"],
                universe_packages=["//u1"],
                hermetic_test_packages=["//a"],
                test_packages=["//b"],
                e2e_test_labels=["//c"],
                developer_test_labels=["//e"],
                host_labels=["//h1"],
                host_test_labels=["//d"],
                build_only_labels=["//bo1"],
                variants=["thinlto", '{variant="asan-fuzzer"}'],
                gn_args=[
                    'foo="bar"',
                    'import("//foo.gni")',
                    'host_labels+=["//x"]',
                ],
                rust_rbe_enable=True,
                cxx_rbe_enable=True,
                link_rbe_enable=True,
                bazel_rbe_enable=True,
                disable_xattr_for_rbe=True,
                main_pb_label="//products/core",
            ),
            context=context_pb2.Context(
                collect_coverage=True,
                changed_files=[
                    context_pb2.Context.ChangedFile(path="src/foo.cc"),
                    context_pb2.Context.ChangedFile(
                        path="tools/templates/${variant_snake_case}/BUILD.gn.template"
                    ),
                ],
            ),
            enabled_experiments=["use_test_pilot"],
        )
        _assert_subset(
            self,
            [
                'import("//foo.gni")',
                'import("//products/core.gni")',
                'compilation_mode="debug"',
                'build_info_product="core"',
                "cxx_rbe_enable=true",
                "disable_xattr_for_rbe=true",
                "dont_profile_source_files=[]",
                "enable_bazel_remote_rbe=true",
                'foo="bar"',
                "link_rbe_enable=true",
                'main_pb_label="//products/core"',
                r'profile_source_files=["//src/foo.cc","//tools/templates/\${variant_snake_case}/BUILD.gn.template"]',
                "rust_rbe_enable=true",
                'select_variant=["thinlto",{variant="asan-fuzzer"}]',
                "use_test_pilot=true",
                'build_only_labels=["//bo1"]',
                'host_labels+=["//x"]',
                'host_labels=["//h1","//d"]',
                'target_labels=["//dt1","//u1","//a","//b","//c","//e"]',
            ],
            args,
            order_matters=True,
        )

    def test_local_args_and_assembly_overrides(self) -> None:
        args, checkout_dir, _ = self._run_gen_args(
            checkout_files=["local/args.gn"],
            skip_local_args=False,
            assembly_overrides=[
                "//local:main_override",
                "//build/images/fuchsia/*=//local:test_args",
                "//build/images/bringup/*=//local:bringup_args",
            ],
        )
        _assert_subset(
            self,
            [
                '\n\nproduct_assembly_overrides_label = "//local:main_override"',
                "\n\nproduct_assembly_overrides = [",
                'assembly = "//build/images/fuchsia/*"',
                'overrides = "//local:test_args"',
                'assembly = "//build/images/bringup/*"',
                'overrides = "//local:bringup_args"',
                "]",
                f"\n\n# Local args from {checkout_dir}/local/args.gn:",
            ],
            args,
            order_matters=True,
            allow_duplicates=True,
        )

        for bad in (
            ["//a", "//b"],
            ["//a=//b=//c"],
            ["//a=//b", "//a=//c"],
        ):
            with self.assertRaises(ValueError):
                self._run_gen_args(assembly_overrides=bad)

        args_skipped, checkout_dir_2, _ = self._run_gen_args(
            checkout_files=["local/args.gn"], skip_local_args=True
        )
        self.assertNotIn(
            f"\n\n# Local args from {checkout_dir_2}/local/args.gn:",
            args_skipped,
        )

    def test_temporary_go_cache_arg(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmp_dir,
            mock.patch.object(tempfile, "gettempdir", return_value=tmp_dir),
        ):
            args, _, _ = self._run_gen_args(
                static=static_pb2.Static(
                    target_arch=static_pb2.Static.X64,
                    compilation_mode=static_pb2.Static.COMPILATION_MODE_DEBUG,
                    use_temporary_go_cache=True,
                )
            )
            self.assertIn(f'gocache_dir="{tmp_dir}/fuchsia_go_cache"', args)


class FormatArgsTest(unittest.TestCase):
    """Tests for _format_args_impl."""

    def test_formats_without_modifying_build_dir_or_go_cache(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmp_dir,
            mock.patch.object(tempfile, "gettempdir", return_value=tmp_dir),
        ):
            checkout_dir = pathlib.Path(tmp_dir) / "checkout"
            build_dir = pathlib.Path(tmp_dir) / "build"
            cache_dir = pathlib.Path(tmp_dir) / "fuchsia_go_cache"
            checkout_dir.mkdir()
            build_dir.mkdir()
            cache_dir.mkdir()
            marker = cache_dir / "keep"
            marker.write_text("keep")

            static = static_pb2.Static(
                board="boards/x64.gni",
                compilation_mode=static_pb2.Static.COMPILATION_MODE_BALANCED,
                product="products/core.gni",
                target_arch=static_pb2.Static.X64,
                gn_args=['foo="bar"'],
                use_temporary_go_cache=True,
            )
            context = context_pb2.Context(
                checkout_dir=str(checkout_dir), build_dir=str(build_dir)
            )
            with _mock_subprocesses(mock_stdout="formatted\n") as runner:
                got = set_lib._format_args_impl(
                    static, context, _LINUX_X64, skip_local_args=True
                )
            self.assertEqual(got, "formatted\n")
            want_gn = str(
                _LINUX_X64.third_party_prebuilt(
                    pathlib.Path(checkout_dir), "gn"
                )
            )
            self.assertEqual(
                runner.commands_run, [[want_gn, "format", "--stdin"]]
            )
            self.assertIn(
                'compilation_mode="balanced"', runner.captured_stdin[0]
            )
            self.assertEqual(list(build_dir.iterdir()), [])
            self.assertTrue(marker.exists())

    def test_propagates_gn_format_failure_details(self) -> None:
        cases = [
            (
                "stdout only",
                "ERROR at line 1:4: Unexpected token\n",
                "",
                ": ERROR at line 1:4: Unexpected token",
            ),
            (
                "stderr only",
                "",
                "ERROR at line 1: syntax error\n",
                ": ERROR at line 1: syntax error",
            ),
            (
                "stdout and stderr",
                "ERROR stdout\n",
                "ERROR stderr\n",
                ": ERROR stdout\nERROR stderr",
            ),
            ("no output", "", "", ""),
        ]
        for name, out, err_s, want_suffix in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as td:
                static = static_pb2.Static(
                    compilation_mode=static_pb2.Static.COMPILATION_MODE_BALANCED,
                    target_arch=static_pb2.Static.X64,
                )
                context = context_pb2.Context(checkout_dir=td, build_dir=td)
                want_cmd = [
                    str(
                        _LINUX_X64.third_party_prebuilt(pathlib.Path(td), "gn")
                    ),
                    "format",
                    "--stdin",
                ]
                want = (
                    f"gn format failed: "
                    f"{subprocess.CalledProcessError(1, want_cmd)}{want_suffix}"
                )
                with (
                    _mock_subprocesses(
                        fail=True, mock_stdout=out, mock_stderr=err_s
                    ),
                    self.assertRaises(RuntimeError) as ctx,
                ):
                    set_lib._format_args_impl(static, context, _LINUX_X64)
                self.assertEqual(str(ctx.exception), want)


class ShouldBuildTest(unittest.TestCase):
    """Tests for should_build and file filtering."""

    def test_can_analyze_files(self) -> None:
        self.assertTrue(should_build._can_analyze_files([]))
        self.assertTrue(
            should_build._can_analyze_files(
                ["foo.py", "baz.go", "abc/def.cc", "abc/OWNERS"]
            )
        )
        self.assertFalse(
            should_build._can_analyze_files(
                ["foo.py", "bar/baz.invalid", "noextension"]
            )
        )
        self.assertFalse(
            should_build._can_analyze_files(["third_party/golibs/foo.go"])
        )

    def test_should_build_statuses(self) -> None:
        cases: list[tuple[str, list[str], dict[str, str], bool, bool, bool]] = [
            ("unknown ext", ["foo.invalid"], {}, True, True, False),
            ("skipped dir", ["third_party/a.go"], {}, True, True, False),
            (
                "affected",
                ["foo/bar.cc", "baz.py"],
                {"status": should_build._AnalyzeStatus.AFFECTED},
                False,
                True,
                False,
            ),
            (
                "unaffected",
                ["foo/bar.cc", "baz.py"],
                {"status": should_build._AnalyzeStatus.NOT_AFFECTED},
                False,
                False,
                False,
            ),
            (
                "unknown affected",
                ["foo/bar.cc"],
                {"status": should_build._AnalyzeStatus.UNKNOWN_AFFECTED},
                False,
                True,
                False,
            ),
            (
                "invalid status",
                ["foo/bar.cc"],
                {"status": "invalid"},
                False,
                False,
                True,
            ),
            (
                "error field",
                ["foo/bar.cc"],
                {"error": "bad graph"},
                False,
                False,
                True,
            ),
        ]
        for (
            name,
            files,
            mock_out,
            expect_no_cmd,
            expect_build,
            expect_err,
        ) in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as td:
                recorded_input: dict[str, object] = {}

                def on_run(
                    cmd: list[str],
                    _stdin: str | None,
                    payload: dict[str, str] = mock_out,
                    rec: dict[str, object] = recorded_input,
                ) -> tuple[str, str]:
                    rec.update(json.loads(pathlib.Path(cmd[3]).read_text()))
                    pathlib.Path(cmd[4]).write_text(json.dumps(payload))
                    return "", ""

                build_dir = os.path.join(td, "build")
                checkout_dir = os.path.join(td, "checkout")
                if expect_err:
                    with (
                        _mock_subprocesses(on_run=on_run),
                        self.assertRaises(RuntimeError),
                    ):
                        should_build.should_build(
                            build_dir, checkout_dir, _LINUX_X64, files
                        )
                    continue
                with _mock_subprocesses(on_run=on_run) as runner:
                    got = should_build.should_build(
                        build_dir, checkout_dir, _LINUX_X64, files
                    )
                self.assertEqual(got, expect_build)
                if expect_no_cmd:
                    self.assertEqual(runner.commands_run, [])
                else:
                    self.assertEqual(len(runner.commands_run), 1)
                    cmd = runner.commands_run[0]
                    self.assertEqual(
                        cmd[:3],
                        [
                            str(
                                _LINUX_X64.third_party_prebuilt(
                                    pathlib.Path(checkout_dir), "gn"
                                )
                            ),
                            "analyze",
                            build_dir,
                        ],
                    )
                    self.assertEqual(cmd[5], f"--root={checkout_dir}")
                    self.assertEqual(
                        recorded_input,
                        {
                            "files": [f"//{p}" for p in files],
                            "test_targets": [],
                            "additional_compile_targets": ["all"],
                        },
                    )

    def test_should_build_rejects_non_object_json(self) -> None:
        for raw_json in ("null", "[1, 2]", '"ok"'):
            with (
                self.subTest(raw_json=raw_json),
                tempfile.TemporaryDirectory() as td,
            ):

                def on_run(
                    cmd: list[str],
                    _stdin: str | None,
                    payload: str = raw_json,
                ) -> tuple[str, str]:
                    pathlib.Path(cmd[4]).write_text(payload)
                    return "", ""

                with (
                    _mock_subprocesses(on_run=on_run),
                    self.assertRaisesRegex(
                        RuntimeError, "gn analyze output must be a JSON object"
                    ),
                ):
                    should_build.should_build(
                        os.path.join(td, "build"),
                        os.path.join(td, "checkout"),
                        _LINUX_X64,
                        ["foo/bar.cc"],
                    )


class SetArtifactsSerializeTest(unittest.TestCase):
    """Tests for SetArtifacts JSONPB serialization."""

    def test_set_artifacts_to_json_emits_snake_case_and_defaults(self) -> None:
        expected_empty: dict[str, object] = {
            "failure_summary": "",
            "gn_trace_path": "",
            "skip_build": False,
            "metadata": None,
            "enable_rbe": False,
            "build_event_service": "",
            "build_event_service_ninja": "",
            "experiment_specs": [],
            "enabled_experiments": [],
        }
        self.assertEqual(
            json.loads(set_lib.set_artifacts_to_json(None)), expected_empty
        )
        self.assertEqual(
            json.loads(
                set_lib.set_artifacts_to_json(set_artifacts_pb2.SetArtifacts())
            ),
            expected_empty,
        )
        pb_with_meta = set_artifacts_pb2.SetArtifacts()
        pb_with_meta.metadata.SetInParent()
        with_meta = json.loads(set_lib.set_artifacts_to_json(pb_with_meta))
        self.assertEqual(
            with_meta["metadata"],
            {
                "board": "",
                "compilation_mode": "",
                "product": "",
                "target_arch": "",
                "variants": [],
            },
        )


class ForceCleanHelperTest(unittest.TestCase):
    """Verify in-process force_clean_if_needed helper."""

    def test_creates_fences_then_clobbers_on_change(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            checkout = pathlib.Path(td) / "checkout"
            build_dir = pathlib.Path(td) / "build"
            fences_file = (
                checkout / "build" / "force_clean" / "build_fences.txt"
            )
            fences_file.parent.mkdir(parents=True)
            build_dir.mkdir()
            fences_file.write_text("# comment\nfence-1\n")

            log_file = pathlib.Path(td) / "gn.log"
            gn_bin = pathlib.Path(td) / "gn"
            gn_bin.write_text(f"#!/bin/sh\necho \"$@\" >> '{log_file}'\n")
            gn_bin.chmod(0o755)

            status1 = force_clean_if_needed.force_clean_if_needed(
                str(gn_bin), str(checkout), str(build_dir)
            )
            self.assertTrue(status1.startswith("ok:"))
            self.assertFalse(log_file.exists())

            status2 = force_clean_if_needed.force_clean_if_needed(
                str(gn_bin), str(checkout), str(build_dir)
            )
            self.assertTrue(status2.startswith("ok:"))
            self.assertFalse(log_file.exists())

            fences_file.write_text("fence-1\nfence-2\n")
            status3 = force_clean_if_needed.force_clean_if_needed(
                str(gn_bin), str(checkout), str(build_dir)
            )
            self.assertTrue(status3.startswith("clean:"))
            self.assertEqual(log_file.read_text().strip(), f"clean {build_dir}")

    def test_main_forwards_argv_and_env(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            checkout = pathlib.Path(td) / "checkout"
            build_dir = pathlib.Path(td) / "build"
            fences_file = (
                checkout / "build" / "force_clean" / "build_fences.txt"
            )
            fences_file.parent.mkdir(parents=True)
            build_dir.mkdir()
            (build_dir / ".force_clean_fences").write_text("old-fence\n")
            fences_file.write_text("new-fence\n")

            env_log = pathlib.Path(td) / "env.log"
            gn_bin = pathlib.Path(td) / "gn"
            gn_bin.write_text(
                f"#!/bin/sh\necho \"$TEST_MARKER\" > '{env_log}'\n"
            )
            gn_bin.chmod(0o755)
            status_file = pathlib.Path(td) / "status" / "out.txt"

            with mock.patch.object(sys, "stdout", io.StringIO()):
                rc = force_clean_if_needed.main(
                    [
                        "--gn-bin",
                        str(gn_bin),
                        "--checkout-dir",
                        str(checkout),
                        "--build-dir",
                        str(build_dir),
                        "--output-status",
                        str(status_file),
                    ],
                    env={"PATH": "/usr/bin:/bin", "TEST_MARKER": "from-env"},
                )
            self.assertEqual(rc, 0)
            self.assertEqual(env_log.read_text().strip(), "from-env")
            self.assertTrue(status_file.read_text().startswith("clean:"))


class CLITest(unittest.TestCase):
    """Tests for argparse CLI flag parsing, SIGTERM handling, and defaults."""

    def test_parse_cli_flags(self) -> None:
        parser = set_cli._build_arg_parser()
        parsed = parser.parse_args(
            [
                "-log-level",
                "info",
                "-static",
                "/a/static.textproto",
                "--context=/a/ctx.textproto",
                "--no-skip-local-args",
            ]
        )
        self.assertEqual(parsed.static_path, "/a/static.textproto")
        self.assertEqual(parsed.context_path, "/a/ctx.textproto")
        self.assertFalse(parsed.skip_local_args)
        self.assertEqual(parsed.log_level, "info")

        self.assertTrue(
            parser.parse_args(["-static=s", "-skip-local-args"]).skip_local_args
        )
        self.assertTrue(
            parser.parse_args(
                ["-static=s", "--skip-local-args"]
            ).skip_local_args
        )
        self.assertFalse(
            parser.parse_args(
                ["-static=s", "--no-skip-local-args"]
            ).skip_local_args
        )

        # Default skip-local-args is True.
        parsed_default = parser.parse_args(["-static=s.textproto"])
        self.assertTrue(parsed_default.skip_local_args)

    def test_missing_static_and_help(self) -> None:
        with (
            mock.patch.object(sys, "stdout", io.StringIO()),
            mock.patch.object(sys, "stderr", io.StringIO()),
        ):
            self.assertEqual(set_cli.main(["-help"]), 0)
            self.assertEqual(set_cli.main(["--help"]), 0)
            self.assertEqual(set_cli.main([]), 2)
            self.assertEqual(set_cli.main(["-static="]), 2)
            self.assertEqual(set_cli.main(["-unknown-flag"]), 2)

    def test_sigterm_exits_with_128_plus_sigterm(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            static_path = pathlib.Path(td) / "static.textproto"
            static_path.write_text(
                "compilation_mode: COMPILATION_MODE_DEBUG\ntarget_arch: X64\n"
            )
            ctx_path = pathlib.Path(td) / "context.textproto"
            ctx_path.write_text(
                f'checkout_dir: "{td}"\nbuild_dir: "{td}/out"\n'
            )

            def raise_sigterm(*_args: Any, **_kwargs: Any) -> Any:
                os.kill(os.getpid(), signal.SIGTERM)
                raise AssertionError("SIGTERM should have interrupted run_set")

            with mock.patch.object(
                set_lib, "run_set", side_effect=raise_sigterm
            ):
                rc = set_cli.main(
                    ["-static", str(static_path), "-context", str(ctx_path)]
                )
            self.assertEqual(rc, 128 + signal.SIGTERM)


_FINT_WRAPPER_REL_PATH = pathlib.Path("test_data/tools/integration/fint/fint")


def _locate_fint_wrapper() -> pathlib.Path:
    candidates = [
        pathlib.Path.cwd() / _FINT_WRAPPER_REL_PATH,
    ]
    runfiles_dir = os.environ.get("RUNFILES_DIR")
    if runfiles_dir:
        rf = pathlib.Path(runfiles_dir)
        candidates.extend(
            [
                rf / _FINT_WRAPPER_REL_PATH,
                rf / "_main" / "tools" / "integration" / "fint" / "fint",
            ]
        )
    candidates.append(pathlib.Path(__file__).resolve().parent / "fint")
    for candidate in candidates:
        if candidate.is_file():
            return candidate.resolve()
    raise FileNotFoundError(
        f"Could not locate fint wrapper script in candidates: {candidates}"
    )


class FintWrapperScriptTest(unittest.TestCase):
    """Tests for the tools/integration/fint/fint shell entrypoint."""

    def _create_fake_checkout(
        self, root: pathlib.Path
    ) -> tuple[pathlib.Path, pathlib.Path, pathlib.Path]:
        wrapper_src = _locate_fint_wrapper()
        self.assertTrue(
            os.access(wrapper_src, os.X_OK),
            f"wrapper script {wrapper_src} must be executable",
        )
        fint_dir = root / "tools" / "integration" / "fint"
        fint_dir.mkdir(parents=True)
        wrapper = fint_dir / "fint"
        shutil.copy2(wrapper_src, wrapper)
        (fint_dir / "fint_set.py").write_text("# stub fint_set\n")
        (fint_dir / "fint_build.py").write_text("# stub fint_build\n")

        platform = common.HostProperties.detect_supported().platform_dir
        capture_path = root / "_captured.bin"
        # Use a pure POSIX /bin/sh capture script (no sys.executable) so the
        # test works under stripped environments even on swarming bots where
        # host_py_test's python3.14-real needs PYTHONHOME/stdlib zip.
        fake_python = (
            root
            / "prebuilt"
            / "third_party"
            / "python3"
            / platform
            / "bin"
            / "python3"
        )
        fake_python.parent.mkdir(parents=True)
        fake_python.write_text(
            "#!/bin/sh\n"
            "set -eu\n"
            "{\n"
            "  printf '%s\\0' \"$(pwd)\"\n"
            "  printf '%s\\0' \"${PYTHONPYCACHEPREFIX+=${PYTHONPYCACHEPREFIX}}\"\n"
            "  printf '%s\\0' \"${LUCI_CONTEXT+=${LUCI_CONTEXT}}\"\n"
            "  printf '%s\\0' \"${PYTHONPATH+=${PYTHONPATH}}\"\n"
            "  printf '%s\\0' \"${FUCHSIA_DIR+=${FUCHSIA_DIR}}\"\n"
            '  for arg in "$@"; do\n'
            "    printf '%s\\0' \"$arg\"\n"
            "  done\n"
            f"}} > {shlex.quote(str(capture_path))}\n"
        )
        fake_python.chmod(0o755)
        return wrapper, fint_dir, capture_path

    @staticmethod
    def _read_capture(
        capture_path: pathlib.Path,
    ) -> tuple[str, dict[str, str | None], list[str]]:
        parts = capture_path.read_bytes().decode("utf-8").split("\0")
        assert parts[-1] == "", f"expected trailing NUL in {parts!r}"
        parts = parts[:-1]
        cwd = parts[0]
        env_keys = (
            "pycache_prefix",
            "luci_context",
            "pythonpath",
            "fuchsia_dir",
        )
        env_vals: dict[str, str | None] = {
            key: encoded[1:] if encoded.startswith("=") else None
            for key, encoded in zip(env_keys, parts[1:5], strict=True)
        }
        return cwd, env_vals, parts[5:]

    def test_dispatches_set_from_unrelated_cwd_with_minimal_env(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            base = pathlib.Path(td).resolve()
            checkout = base / "checkout"
            unrelated_cwd = base / "elsewhere"
            tmp_dir = base / "tmp"
            unrelated_cwd.mkdir()
            tmp_dir.mkdir()
            wrapper, fint_dir, capture_path = self._create_fake_checkout(
                checkout
            )

            result = subprocess.run(
                [
                    str(wrapper),
                    "set",
                    "-static",
                    "static.textproto",
                    "-context",
                    "context.textproto",
                ],
                cwd=unrelated_cwd,
                env={
                    "PATH": "/usr/bin:/bin",
                    "TMPDIR": str(tmp_dir),
                    "LUCI_CONTEXT": "/fake/luci.json",
                },
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, msg=result.stderr)
            cwd, env_vals, argv = self._read_capture(capture_path)
            self.assertEqual(
                argv,
                [
                    "-S",
                    "-u",
                    "-B",
                    str(fint_dir / "fint_set.py"),
                    "-static",
                    "static.textproto",
                    "-context",
                    "context.textproto",
                ],
            )
            self.assertEqual(cwd, str(unrelated_cwd))
            self.assertIsNone(env_vals["pycache_prefix"])
            self.assertEqual(env_vals["luci_context"], "/fake/luci.json")
            self.assertIsNone(env_vals["pythonpath"])
            self.assertIsNone(env_vals["fuchsia_dir"])

    def test_preserves_caller_pycache_prefix(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            base = pathlib.Path(td).resolve()
            checkout = base / "checkout"
            wrapper, fint_dir, capture_path = self._create_fake_checkout(
                checkout
            )
            custom_pycache = str(base / "custom_pycache")

            result = subprocess.run(
                [str(wrapper), "set", "-help"],
                cwd=base,
                env={
                    "PATH": "/usr/bin:/bin",
                    "PYTHONPYCACHEPREFIX": custom_pycache,
                },
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, msg=result.stderr)
            _, env_vals, argv = self._read_capture(capture_path)
            self.assertEqual(
                argv,
                ["-S", "-u", str(fint_dir / "fint_set.py"), "-help"],
            )
            self.assertEqual(env_vals["pycache_prefix"], custom_pycache)

    def test_resolves_symlinked_wrapper(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            base = pathlib.Path(td).resolve()
            checkout = base / "checkout"
            unrelated_cwd = base / "elsewhere"
            bin_dir = base / "bin"
            unrelated_cwd.mkdir()
            bin_dir.mkdir()
            wrapper, fint_dir, capture_path = self._create_fake_checkout(
                checkout
            )
            symlink = bin_dir / "fint"
            symlink.symlink_to(wrapper)

            result = subprocess.run(
                [str(symlink), "set", "-help"],
                cwd=unrelated_cwd,
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, msg=result.stderr)
            _, _, argv = self._read_capture(capture_path)
            self.assertEqual(
                argv,
                ["-S", "-u", "-B", str(fint_dir / "fint_set.py"), "-help"],
            )

    def test_dispatches_build_subcommand(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            base = pathlib.Path(td).resolve()
            checkout = base / "checkout"
            wrapper, fint_dir, capture_path = self._create_fake_checkout(
                checkout
            )

            result = subprocess.run(
                [str(wrapper), "build", "--mode=ninja", "--", "ninja"],
                cwd=base,
                env={"PATH": "/usr/bin:/bin", "TMPDIR": str(base)},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, msg=result.stderr)
            _, env_vals, argv = self._read_capture(capture_path)
            self.assertEqual(
                argv,
                [
                    "-S",
                    "-u",
                    "-B",
                    str(fint_dir / "fint_build.py"),
                    "--mode=ninja",
                    "--",
                    "ninja",
                ],
            )
            self.assertIsNone(env_vals["pycache_prefix"])

    def test_help_and_invalid_subcommands(self) -> None:
        wrapper = _locate_fint_wrapper()
        for flag in ("-h", "-help", "--help"):
            result = subprocess.run(
                [str(wrapper), flag],
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                result.returncode, 0, msg=f"{flag}: {result.stderr}"
            )
            self.assertIn("Usage: fint", result.stdout)

        invalid_invocations: tuple[Sequence[str], ...] = (
            (),
            ("unknown-cmd",),
        )
        for bad_args in invalid_invocations:
            result = subprocess.run(
                [str(wrapper), *bad_args],
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                result.returncode, 2, msg=f"{bad_args}: {result.stdout}"
            )
            self.assertIn("Usage: fint", result.stderr)

    def test_unsupported_host_platform_exits_one(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            base = pathlib.Path(td).resolve()
            fake_bin = base / "bin"
            fake_bin.mkdir()
            fake_uname = fake_bin / "uname"
            fake_uname.write_text("#!/bin/sh\necho 'Darwin arm64'\n")
            fake_uname.chmod(0o755)

            wrapper = _locate_fint_wrapper()
            result = subprocess.run(
                [str(wrapper), "set", "-help"],
                env={"PATH": f"{fake_bin}:/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn(
                "unsupported host platform: Darwin arm64", result.stderr
            )


if __name__ == "__main__":
    unittest.main()
