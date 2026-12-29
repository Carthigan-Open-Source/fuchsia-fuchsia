#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for tools/devshell/fx_cli/set_prewarm.py."""

import dataclasses
import io
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Sequence
from unittest import mock

import set_prewarm
from tools.integration.fint.proto import context_pb2, static_pb2


def _write_file(path: pathlib.Path, content: str, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(mode)


@dataclasses.dataclass
class _FakePrewarmArgs:
    checkout_dir: str = ""
    build_dir: str = "out/default"
    prewarm: set_prewarm.PrewarmMode = set_prewarm.PrewarmMode.AUTO
    fint_params_path: str = ""
    ide_files: Sequence[str] = ()
    json_ide_scripts: Sequence[str] = ()
    skip_local_args: bool = False
    assembly_override_strings: Sequence[str] = ()


class PrewarmConfigAndDiscoveryTest(unittest.TestCase):
    """Tests for prewarm config parsing, precedence, discovery, and runner."""

    def test_parse_prewarm_bool(self) -> None:
        for raw in ("1", "true", "TRUE", " yes ", "Yes"):
            with self.subTest(raw=raw):
                self.assertIs(set_prewarm.parse_prewarm_bool(raw), True)
        for raw in ("0", "false", "FALSE", " no ", "No"):
            with self.subTest(raw=raw):
                self.assertIs(set_prewarm.parse_prewarm_bool(raw), False)
        for raw in ("", "   ", "maybe", "2", "t", "f"):
            with self.subTest(raw=raw):
                self.assertIsNone(set_prewarm.parse_prewarm_bool(raw))

    def test_resolve_prewarm_mode_precedence_and_properties(self) -> None:
        cases: list[
            tuple[str, str | None, str, bool | None, set_prewarm.PrewarmMode]
        ] = [
            (
                "default off",
                None,
                "",
                None,
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "config enables",
                "FX_SET_PREWARM=1\n",
                "",
                None,
                set_prewarm.PrewarmMode.AUTO,
            ),
            (
                "export comments quotes last-wins",
                '# c1\n// c2\nFX_SET_PREWARM=0\nexport FX_SET_PREWARM="yes" # inline\n',
                "",
                None,
                set_prewarm.PrewarmMode.AUTO,
            ),
            (
                "single quote",
                "FX_SET_PREWARM='true'\n",
                "",
                None,
                set_prewarm.PrewarmMode.AUTO,
            ),
            (
                "explicit zero",
                "FX_SET_PREWARM=1\nFX_SET_PREWARM=0\n",
                "",
                None,
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "invalid config",
                "FX_SET_PREWARM=maybe\n",
                "",
                None,
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "unclosed quote",
                'FX_SET_PREWARM="1\n',
                "",
                None,
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "env 0 overrides config 1",
                "FX_SET_PREWARM=1\n",
                "0",
                None,
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "env 1 overrides config 0",
                "FX_SET_PREWARM=0\n",
                "1",
                None,
                set_prewarm.PrewarmMode.AUTO,
            ),
            (
                "invalid env falls back to config",
                "FX_SET_PREWARM=1\n",
                "invalid",
                None,
                set_prewarm.PrewarmMode.AUTO,
            ),
            (
                "--prewarm=false overrides config",
                "FX_SET_PREWARM=1\n",
                "",
                False,
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "--prewarm overrides env 0",
                "FX_SET_PREWARM=0\n",
                "0",
                True,
                set_prewarm.PrewarmMode.EXPLICIT,
            ),
        ]
        for name, cfg, env_val, flag_value, want in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as td:
                root = pathlib.Path(td)
                if cfg is not None:
                    _write_file(root / ".fx" / "config" / "prewarm", cfg)
                env: dict[str, str] = {}
                if env_val:
                    env[set_prewarm.PREWARM_ENV_VAR] = env_val
                got = set_prewarm.resolve_prewarm_mode(
                    flag_value=flag_value,
                    checkout_dir=root,
                    env=env,
                    stderr=io.StringIO(),
                )
                self.assertEqual(got, want)

    def test_is_unresolved_main_pb_and_flag_conflicts(self) -> None:
        self.assertFalse(set_prewarm.is_unresolved_main_pb(""))
        self.assertFalse(set_prewarm.is_unresolved_main_pb("//products:pb"))
        self.assertTrue(set_prewarm.is_unresolved_main_pb("minimal.x64"))

        self.assertEqual(
            set_prewarm.prewarm_flag_conflict(_FakePrewarmArgs(), ""),
            ("", ""),
        )
        err, note = set_prewarm.prewarm_flag_conflict(
            _FakePrewarmArgs(fint_params_path="params.textproto"), ""
        )
        self.assertIn("--fint-params-path", err)
        self.assertIn("--fint-params-path", note)

        err, note = set_prewarm.prewarm_flag_conflict(
            _FakePrewarmArgs(), "minimal.x64"
        )
        self.assertIn("--main-pb", err)
        self.assertIn("--main-pb", note)

        err, note = set_prewarm.prewarm_flag_conflict(
            _FakePrewarmArgs(ide_files=["json"]), ""
        )
        self.assertIn("--ide", err)
        self.assertIn("--ide", note)

        err, note = set_prewarm.prewarm_flag_conflict(
            _FakePrewarmArgs(json_ide_scripts=["//scripts:ide"]), ""
        )
        self.assertIn("--json-ide-script", err)
        self.assertIn("--json-ide-script", note)

    def test_has_fx_subcommand_and_resolve(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self.assertIsNone(set_prewarm.resolve_prewarm_command(root))
            # Malformed / null registry entry does not crash and returns False.
            _write_file(
                root / "tools" / "devshell" / "fx_host_tools.json",
                json.dumps({"remote-build": None}),
            )
            self.assertFalse(
                set_prewarm.has_fx_subcommand(root, "remote-build")
            )
            # Valid core registered host tool enables discovery.
            _write_file(
                root / "tools" / "devshell" / "fx_host_tools.json",
                json.dumps({"remote-build": "//tools/devshell:remote-build"}),
            )
            self.assertTrue(set_prewarm.has_fx_subcommand(root, "remote-build"))
            # Reset core registry to invalid JSON and verify vendor contrib .fx
            # takes precedence in locator resolution.
            _write_file(
                root / "tools" / "devshell" / "fx_host_tools.json",
                "{invalid json",
            )
            self.assertFalse(
                set_prewarm.has_fx_subcommand(root, "remote-build")
            )
            _write_file(
                root
                / "vendor"
                / "acme"
                / "scripts"
                / "devshell"
                / "contrib"
                / "remote-build.fx",
                "",
            )
            cmd = set_prewarm.resolve_prewarm_command(root)
            self.assertEqual(
                cmd,
                [
                    str(root / "scripts" / "fx-reentry"),
                    "remote-build",
                    "pull",
                    "--lkgb",
                ],
            )

    def test_build_dir_prewarm_state(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self.assertIs(
                set_prewarm.build_dir_prewarm_state(root / "missing"),
                set_prewarm.BuildDirState.READY,
            )
            empty = root / "empty"
            empty.mkdir()
            self.assertIs(
                set_prewarm.build_dir_prewarm_state(empty),
                set_prewarm.BuildDirState.READY,
            )
            args_only = root / "args_only"
            _write_file(args_only / "args.gn", "")
            self.assertIs(
                set_prewarm.build_dir_prewarm_state(args_only),
                set_prewarm.BuildDirState.ARGS_GN_ONLY,
            )
            unexpected = root / "unexpected"
            _write_file(unexpected / "leftover", "x")
            self.assertIs(
                set_prewarm.build_dir_prewarm_state(unexpected),
                set_prewarm.BuildDirState.UNEXPECTED_FILES,
            )
            args_plus_extra = root / "args_plus_extra"
            _write_file(args_plus_extra / "args.gn", "")
            _write_file(args_plus_extra / "extra", "x")
            self.assertIs(
                set_prewarm.build_dir_prewarm_state(args_plus_extra),
                set_prewarm.BuildDirState.UNEXPECTED_FILES,
            )
            args_symlink = root / "args_symlink"
            args_symlink.mkdir()
            target_args = root / "real_args.gn"
            _write_file(target_args, "")
            (args_symlink / "args.gn").symlink_to(target_args)
            self.assertIs(
                set_prewarm.build_dir_prewarm_state(args_symlink),
                set_prewarm.BuildDirState.UNEXPECTED_FILES,
            )
            args_dir = root / "args_dir"
            (args_dir / "args.gn").mkdir(parents=True)
            self.assertIs(
                set_prewarm.build_dir_prewarm_state(args_dir),
                set_prewarm.BuildDirState.UNEXPECTED_FILES,
            )
            with_ninja = root / "with_ninja"
            _write_file(with_ninja / "build.ninja", "")
            self.assertIs(
                set_prewarm.build_dir_prewarm_state(with_ninja),
                set_prewarm.BuildDirState.HAS_BUILD_NINJA,
            )
            bad_ninja = root / "bad_ninja"
            (bad_ninja / "build.ninja").mkdir(parents=True)
            with self.assertRaises(IsADirectoryError):
                set_prewarm.build_dir_prewarm_state(bad_ninja)

    def test_try_prewarm_build_dir_unexpected_files(self) -> None:
        cases = ("unexpected_file", "args_gn_plus_extra", "args_gn_symlink")
        for case in cases:
            with self.subTest(case=case), tempfile.TemporaryDirectory() as td:
                root = pathlib.Path(td)
                _write_file(
                    root
                    / "vendor"
                    / "acme"
                    / "scripts"
                    / "devshell"
                    / "remote-build",
                    "#!/bin/sh\n",
                    mode=0o755,
                )
                build_dir = root / "out" / "default"
                if case == "unexpected_file":
                    _write_file(build_dir / "leftover", "keep")
                elif case == "args_gn_plus_extra":
                    _write_file(build_dir / "args.gn", "")
                    _write_file(build_dir / "extra", "keep")
                else:
                    build_dir.mkdir(parents=True)
                    real_args = root / "external_args.gn"
                    _write_file(real_args, "")
                    (build_dir / "args.gn").symlink_to(real_args)

                static_spec = static_pb2.Static()
                context_spec = context_pb2.Context(build_dir=str(build_dir))
                runner = mock.Mock()
                fmt = mock.Mock(return_value="a = 1\n")

                # Explicit mode fails without invoking prewarm.
                with self.assertRaisesRegex(
                    RuntimeError,
                    "is not empty and lacks build.ninja; remove its contents or omit --prewarm",
                ):
                    set_prewarm.try_prewarm_build_dir(
                        _FakePrewarmArgs(
                            checkout_dir=td,
                            prewarm=set_prewarm.PrewarmMode.EXPLICIT,
                        ),
                        static_spec,
                        context_spec,
                        "",
                        fmt,
                        runner,
                        stderr=io.StringIO(),
                    )
                runner.assert_not_called()

                # Auto mode prints a note to stderr and skips cleanly.
                err_auto = io.StringIO()
                self.assertFalse(
                    set_prewarm.try_prewarm_build_dir(
                        _FakePrewarmArgs(
                            checkout_dir=td,
                            prewarm=set_prewarm.PrewarmMode.AUTO,
                        ),
                        static_spec,
                        context_spec,
                        "",
                        fmt,
                        runner,
                        stderr=err_auto,
                    )
                )
                self.assertIn(
                    f"Note: skipping prewarm because build directory {build_dir} "
                    "is not empty and lacks build.ninja.",
                    err_auto.getvalue(),
                )
                runner.assert_not_called()

    def test_try_prewarm_build_dir_conflicts_and_build_dir_states(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            build_dir = root / "out" / "default"
            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(build_dir=str(build_dir))
            runner = mock.Mock()
            fmt = mock.Mock(return_value="a = 1\n")

            # Auto conflict prints note to stderr and skips without running.
            err_buf = io.StringIO()
            self.assertFalse(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.AUTO,
                        ide_files=["json"],
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    runner,
                    stderr=err_buf,
                )
            )
            self.assertIn("skipping prewarm because --ide", err_buf.getvalue())
            runner.assert_not_called()

            # Explicit conflict raises ValueError.
            with self.assertRaisesRegex(ValueError, "--ide"):
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.EXPLICIT,
                        ide_files=["json"],
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    runner,
                    stderr=io.StringIO(),
                )

            # Existing build.ninja: explicit prints skip note, auto is silent.
            _write_file(build_dir / "build.ninja", "")
            err_explicit = io.StringIO()
            self.assertFalse(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.EXPLICIT,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    runner,
                    stderr=err_explicit,
                )
            )
            self.assertIn(
                "skipping prewarm because build.ninja already exists",
                err_explicit.getvalue(),
            )
            err_auto = io.StringIO()
            self.assertFalse(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.AUTO,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    runner,
                    stderr=err_auto,
                )
            )
            self.assertEqual(err_auto.getvalue(), "")

            # build.ninja as a directory raises RuntimeError.
            (build_dir / "build.ninja").unlink()
            (build_dir / "build.ninja").mkdir()
            with self.assertRaisesRegex(
                RuntimeError, "failed to inspect build directory"
            ):
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.AUTO,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    runner,
                    stderr=io.StringIO(),
                )

    def test_try_prewarm_build_dir_provider_format_and_runner_outcomes(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            build_dir = root / "out" / "default"
            static_spec = static_pb2.Static()
            context_spec = context_pb2.Context(build_dir=str(build_dir))
            fmt = mock.Mock(return_value="use_foo = true\n")
            runner = mock.Mock()

            # Missing remote-build provider: auto silently skips, explicit raises.
            err_auto = io.StringIO()
            self.assertFalse(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.AUTO,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    runner,
                    stderr=err_auto,
                )
            )
            self.assertEqual(err_auto.getvalue(), "")
            with self.assertRaisesRegex(
                RuntimeError, "fx remote-build is not available"
            ):
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.EXPLICIT,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    runner,
                    stderr=io.StringIO(),
                )

            # Register remote-build provider for subsequent checks.
            _write_file(
                root
                / "vendor"
                / "acme"
                / "scripts"
                / "devshell"
                / "remote-build",
                "#!/bin/sh\n",
                mode=0o755,
            )

            # format_args_fn failure: explicit raises, auto warns and skips.
            bad_fmt = mock.Mock(side_effect=ValueError("bad arg"))
            with self.assertRaisesRegex(
                RuntimeError, "failed to format GN args"
            ):
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.EXPLICIT,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    bad_fmt,
                    runner,
                    stderr=io.StringIO(),
                )
            err_fmt = io.StringIO()
            self.assertFalse(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.AUTO,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    bad_fmt,
                    runner,
                    stderr=err_fmt,
                )
            )
            self.assertIn(
                "Warning: failed to format GN args for prewarm",
                err_fmt.getvalue(),
            )

            # Successful prewarm on empty build_dir omits --force; non-empty adds it.
            seen_cmds: list[list[str]] = []
            seen_args_contents: list[str] = []

            def capture_runner(
                cmd: Sequence[str],
                *,
                cwd: str,
                env_overrides: dict[str, str],
                stdout: io.StringIO,
                stderr: io.StringIO,
            ) -> None:
                del stdout, stderr
                self.assertEqual(cwd, td)
                self.assertEqual(
                    env_overrides, {"_FX_BUILD_DIR": "out/default"}
                )
                cmd_list = list(cmd)
                seen_cmds.append(cmd_list)
                args_idx = cmd_list.index("--args-gn-file") + 1
                seen_args_contents.append(
                    pathlib.Path(cmd_list[args_idx]).read_text(encoding="utf-8")
                )

            self.assertTrue(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.EXPLICIT,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    capture_runner,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )
            )
            self.assertNotIn("--force", seen_cmds[0])
            self.assertEqual(seen_args_contents[0], "use_foo = true\n")

            # Existing empty build_dir also omits --force.
            build_dir.mkdir(parents=True)
            self.assertTrue(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.EXPLICIT,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    capture_runner,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )
            )
            self.assertNotIn("--force", seen_cmds[1])

            # Lone regular args.gn passes --force.
            _write_file(build_dir / "args.gn", "")
            self.assertTrue(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.AUTO,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    capture_runner,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )
            )
            self.assertIn("--force", seen_cmds[2])

            # Exit code 3 (no snapshot) silently returns False even in EXPLICIT mode.
            self.assertFalse(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.EXPLICIT,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    mock.Mock(
                        side_effect=set_prewarm.SubprocessExitError(
                            set_prewarm.PREWARM_EXIT_NO_SNAPSHOT
                        )
                    ),
                    stderr=io.StringIO(),
                )
            )

            # Non-3 SubprocessExitError raises in EXPLICIT mode and warns in AUTO mode.
            err_fail = io.StringIO()
            self.assertFalse(
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.AUTO,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    mock.Mock(side_effect=set_prewarm.SubprocessExitError(1)),
                    stderr=err_fail,
                )
            )
            self.assertIn("Warning: prewarm failed", err_fail.getvalue())
            with self.assertRaisesRegex(RuntimeError, "prewarm failed"):
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.EXPLICIT,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    mock.Mock(side_effect=set_prewarm.SubprocessExitError(1)),
                    stderr=io.StringIO(),
                )

            # Unrelated RuntimeError from prewarm_runner propagates instead of
            # being disguised as a prewarm command failure.
            with self.assertRaisesRegex(RuntimeError, "unexpected bug"):
                set_prewarm.try_prewarm_build_dir(
                    _FakePrewarmArgs(
                        checkout_dir=td,
                        prewarm=set_prewarm.PrewarmMode.AUTO,
                    ),
                    static_spec,
                    context_spec,
                    "",
                    fmt,
                    mock.Mock(side_effect=RuntimeError("unexpected bug")),
                    stderr=io.StringIO(),
                )

    def test_default_prewarm_runner_uses_subprocess_run(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out = io.StringIO()
            err = io.StringIO()
            with mock.patch.object(
                set_prewarm.subprocess,
                "run",
                return_value=subprocess.CompletedProcess(
                    ("echo", "hi"), 0, stdout="captured\n", stderr=""
                ),
                autospec=True,
            ) as mock_run:
                set_prewarm.default_prewarm_runner(
                    ("echo", "hi"),
                    cwd=td,
                    env_overrides={},
                    stdout=out,
                    stderr=err,
                )
                mock_run.assert_called_once()
                self.assertEqual(
                    mock_run.call_args.kwargs["stdin"], subprocess.DEVNULL
                )
                self.assertEqual(
                    mock_run.call_args.kwargs["stdout"], subprocess.PIPE
                )
                self.assertEqual(
                    mock_run.call_args.kwargs["stderr"], subprocess.PIPE
                )
                self.assertTrue(mock_run.call_args.kwargs["check"])
            self.assertEqual(out.getvalue(), "captured\n")

            out2 = io.StringIO()
            err2 = io.StringIO()
            set_prewarm.default_prewarm_runner(
                (
                    sys.executable,
                    "-S",
                    "-c",
                    "import os, sys; assert sys.stdin.read() == ''; "
                    "print(os.environ['MY_TEST_VAR']); "
                    "print('err_msg', file=sys.stderr)",
                ),
                cwd=td,
                env_overrides={"MY_TEST_VAR": "ok"},
                stdout=out2,
                stderr=err2,
            )
            self.assertEqual(out2.getvalue().strip(), "ok")
            self.assertEqual(err2.getvalue().strip(), "err_msg")

            err3 = io.StringIO()
            with self.assertRaises(set_prewarm.SubprocessExitError) as ctx:
                set_prewarm.default_prewarm_runner(
                    (
                        sys.executable,
                        "-S",
                        "-c",
                        "import sys; print('miss', file=sys.stderr); sys.exit(3)",
                    ),
                    cwd=td,
                    env_overrides={},
                    stdout=io.StringIO(),
                    stderr=err3,
                )
            self.assertEqual(ctx.exception.returncode, 3)
            self.assertEqual(err3.getvalue().strip(), "miss")


if __name__ == "__main__":
    unittest.main()
