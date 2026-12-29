#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for tools/devshell/fx_cli/fx_builtins/set_cmd.py."""

import contextlib
import io
import json
import logging
import os
import pathlib
import signal
import stat
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Iterator, Mapping, Sequence
from unittest import mock

import fx_builtins
import set_args
import set_prewarm
import set_rbe
from fx_builtins import common, set_cmd
from tools.integration.fint import common as fint_common
from tools.integration.fint import set_lib as fint_set_lib
from tools.integration.fint.proto import context_pb2, static_pb2


def _write_file(path: pathlib.Path, content: str, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(mode)


class LazyStartupImportTest(unittest.TestCase):
    """Importing fx_builtins or running `fx set --help` skips heavy modules."""

    def test_importing_fx_builtins_and_help_avoid_set_helpers_and_protobuf(
        self,
    ) -> None:
        code = (
            "import io, pathlib, sys\n"
            "import fx_builtins\n"
            "rc = fx_builtins.run_set(pathlib.Path('.'), ['--help'], stdout=io.StringIO(), stderr=io.StringIO())\n"
            "assert rc == 0\n"
            "for mod in ('set_args', 'set_prewarm', 'set_rbe', "
            "'tools.integration.fint.protobuf_support', "
            "'tools.integration.fint.common', "
            "'tools.integration.fint.set_lib', "
            "'tools.integration.fint.proto.static_pb2', "
            "'google.protobuf'):\n"
            "    assert mod not in sys.modules, f'{mod} imported eagerly'\n"
        )
        env = dict(os.environ)
        env["PYTHONPATH"] = os.pathsep.join(sys.path)
        proc = subprocess.run(
            (sys.executable, "-S", "-c", code),
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(
            proc.returncode,
            0,
            f"lazy import check failed:\nstdout={proc.stdout}\nstderr={proc.stderr}",
        )


class ExecuteSetTest(unittest.TestCase):
    """Tests for _resolve_product_bundle_name and _execute_set flows."""

    def test_resolve_product_bundle_name(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            pb_path = root / "out" / "b" / set_cmd._PRODUCT_BUNDLES_FILE

            with self.assertRaisesRegex(RuntimeError, "failed to read"):
                set_cmd._resolve_product_bundle_name(
                    root, pathlib.Path("out/b"), "core.x64"
                )

            _write_file(
                pb_path,
                json.dumps(
                    [
                        {
                            "name": "core.x64",
                            "label": "//products/core:core.x64(//build/toolchain/fuchsia:x64)",
                        },
                        {
                            "name": "bringup.x64",
                            "label": "//products/bringup:pb",
                        },
                    ]
                ),
            )
            self.assertEqual(
                set_cmd._resolve_product_bundle_name(
                    root, pathlib.Path("out/b"), "core.x64"
                ),
                "//products/core:core.x64",
            )
            self.assertEqual(
                set_cmd._resolve_product_bundle_name(
                    root, pathlib.Path("out/b"), "bringup.x64"
                ),
                "//products/bringup:pb",
            )
            with self.assertRaisesRegex(
                ValueError,
                "Available product bundles:\n  bringup.x64\n  core.x64",
            ):
                set_cmd._resolve_product_bundle_name(
                    root, pathlib.Path("out/b"), "missing"
                )

            for raw_json, expected_msg in (
                ("{invalid", "failed to parse"),
                ("{}", "expected a JSON list"),
                ('["not-an-object"]', "expected object entries"),
                (
                    '[{"name": null, "label": "//a"}]',
                    "expected string bundle name",
                ),
                (
                    '[{"name": "core.x64", "label": null}]',
                    "expected string bundle label",
                ),
            ):
                _write_file(pb_path, raw_json)
                with self.assertRaisesRegex(RuntimeError, expected_msg):
                    set_cmd._resolve_product_bundle_name(
                        root, pathlib.Path("out/b"), "core.x64"
                    )

    def test_execute_set_prewarm_paths(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            _write_file(
                root / "tools" / "devshell" / "remote-build",
                "#!/bin/sh\nexit 0\n",
                mode=0o755,
            )
            build_dir = root / "out" / "core.x64-balanced"
            args = set_args.SetArgs(
                checkout_dir=td,
                build_dir="out/core.x64-balanced",
                prewarm=set_prewarm.PrewarmMode.EXPLICIT,
            )
            static = static_pb2.Static()
            context = context_pb2.Context(
                checkout_dir=td, build_dir=str(build_dir)
            )

            # Hit skips fint_set and calls use.
            seen_cmds: list[list[str]] = []
            seen_args_gn: list[str] = []
            use_calls: list[str] = []
            fint_calls = 0

            def fake_fint(*_a: object) -> None:
                nonlocal fint_calls
                fint_calls += 1

            def fmt_rbe(*_a: object) -> str:
                return 'rbe_mode = "cloudtop"\n'

            def fmt_empty(*_a: object) -> str:
                return ""

            def fake_prewarm(
                cmd: Sequence[str],
                *,
                cwd: str,
                env_overrides: dict[str, str],
                stdout: io.StringIO,
                stderr: io.StringIO,
            ) -> None:
                del cwd, stdout, stderr
                seen_cmds.append(list(cmd))
                self.assertEqual(
                    env_overrides[set_args.BUILD_DIR_ENV_VAR], args.build_dir
                )
                idx = cmd.index("--args-gn-file")
                seen_args_gn.append(pathlib.Path(cmd[idx + 1]).read_text())

            set_cmd._execute_set(
                args,
                static,
                context,
                "",
                format_args_fn=fmt_rbe,
                fint_set_fn=fake_fint,
                use_fn=lambda d: (use_calls.append(d), 0)[1],
                prewarm_runner=fake_prewarm,
                stdout=io.StringIO(),
                stderr=io.StringIO(),
            )
            self.assertEqual(fint_calls, 0)
            self.assertEqual(seen_args_gn, ['rbe_mode = "cloudtop"\n'])
            self.assertNotIn("--force", seen_cmds[0])
            self.assertEqual(use_calls, ["out/core.x64-balanced"])

            # Non-empty dir without build.ninja passes --force; exit 3 falls back.
            _write_file(build_dir / "args.gn", "")
            seen_cmds.clear()

            def miss_prewarm(cmd: Sequence[str], **_kw: object) -> None:
                seen_cmds.append(list(cmd))
                raise set_prewarm.SubprocessExitError(
                    set_prewarm.PREWARM_EXIT_NO_SNAPSHOT
                )

            set_cmd._execute_set(
                args,
                static,
                context,
                "",
                format_args_fn=fmt_empty,
                fint_set_fn=fake_fint,
                use_fn=lambda _d: 0,
                prewarm_runner=miss_prewarm,
                stdout=io.StringIO(),
                stderr=io.StringIO(),
            )
            self.assertIn("--force", seen_cmds[0])
            self.assertEqual(fint_calls, 1)

            # Explicit prewarm failure raises; auto mode warns and falls back.
            def err_prewarm(_cmd: Sequence[str], **_kw: object) -> None:
                raise set_prewarm.SubprocessExitError(1)

            with self.assertRaisesRegex(RuntimeError, "prewarm failed"):
                set_cmd._execute_set(
                    args,
                    static,
                    context,
                    "",
                    format_args_fn=fmt_empty,
                    fint_set_fn=fake_fint,
                    use_fn=lambda _d: 0,
                    prewarm_runner=err_prewarm,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )

            args.prewarm = set_prewarm.PrewarmMode.AUTO
            err_buf = io.StringIO()
            set_cmd._execute_set(
                args,
                static,
                context,
                "",
                format_args_fn=fmt_empty,
                fint_set_fn=fake_fint,
                use_fn=lambda _d: 0,
                prewarm_runner=err_prewarm,
                stdout=io.StringIO(),
                stderr=err_buf,
            )
            self.assertEqual(fint_calls, 2)
            self.assertIn("falling back to gn gen", err_buf.getvalue())

            # KeyboardInterrupt is never swallowed.
            def interrupt_prewarm(_cmd: Sequence[str], **_kw: object) -> None:
                raise KeyboardInterrupt()

            with self.assertRaises(KeyboardInterrupt):
                set_cmd._execute_set(
                    args,
                    static,
                    context,
                    "",
                    format_args_fn=fmt_empty,
                    fint_set_fn=fake_fint,
                    use_fn=lambda _d: 0,
                    prewarm_runner=interrupt_prewarm,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )

    def test_execute_set_two_pass_main_pb(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            build_dir = root / "out" / "pb"
            args = set_args.SetArgs(
                checkout_dir=td,
                build_dir="out/pb",
                prewarm=set_prewarm.PrewarmMode.OFF,
                skip_local_args=True,
                assembly_override_strings=["//assembly:a=//local:o"],
            )
            static = static_pb2.Static()
            context = context_pb2.Context(
                checkout_dir=td, build_dir=str(build_dir)
            )
            fint_calls: list[tuple[str, bool, tuple[str, ...]]] = []
            use_calls: list[str] = []

            def fake_fint(
                spec: static_pb2.Static,
                ctx: context_pb2.Context,
                skip_local: bool,
                overrides: Sequence[str],
            ) -> None:
                del ctx
                fint_calls.append(
                    (spec.main_pb_label, skip_local, tuple(overrides))
                )
                if len(fint_calls) == 1:
                    _write_file(
                        build_dir / set_cmd._PRODUCT_BUNDLES_FILE,
                        json.dumps(
                            [
                                {
                                    "name": "core.x64",
                                    "label": "//products/core:core.x64(//build/toolchain/fuchsia:x64)",
                                }
                            ]
                        ),
                    )

            def fmt_empty(*_a: object) -> str:
                return ""

            out = io.StringIO()
            set_cmd._execute_set(
                args,
                static,
                context,
                "core.x64",
                format_args_fn=fmt_empty,
                fint_set_fn=fake_fint,
                use_fn=lambda d: (use_calls.append(d), 0)[1],
                stdout=out,
                stderr=io.StringIO(),
            )
            self.assertEqual(
                fint_calls,
                [
                    ("", True, ()),
                    (
                        "//products/core:core.x64",
                        True,
                        ("//assembly:a=//local:o",),
                    ),
                ],
            )
            self.assertEqual(static.main_pb_label, "//products/core:core.x64")
            self.assertEqual(use_calls, ["out/pb"])
            self.assertIn(
                "[Tip]: Pass the full label (e.g. `--main-pb //products/core:core.x64`)",
                out.getvalue(),
            )

    def test_execute_set_use_return_codes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = pathlib.Path(td) / "out" / "b"
            args = set_args.SetArgs(
                checkout_dir=td,
                build_dir="out/b",
                prewarm=set_prewarm.PrewarmMode.OFF,
            )
            static = static_pb2.Static()
            context = context_pb2.Context(
                checkout_dir=td, build_dir=str(build_dir)
            )

            def fmt_empty(*_a: object) -> str:
                return ""

            def noop_fint(*_a: object) -> None:
                pass

            with self.assertRaises(KeyboardInterrupt):
                set_cmd._execute_set(
                    args,
                    static,
                    context,
                    "",
                    format_args_fn=fmt_empty,
                    fint_set_fn=noop_fint,
                    use_fn=lambda _d: 130,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )

            with self.assertRaises(set_cmd._SignalInterrupt) as sig_ctx:
                set_cmd._execute_set(
                    args,
                    static,
                    context,
                    "",
                    format_args_fn=fmt_empty,
                    fint_set_fn=noop_fint,
                    use_fn=lambda _d: 128 + signal.SIGTERM,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )
            self.assertEqual(sig_ctx.exception.signum, signal.SIGTERM)

            with self.assertRaisesRegex(
                RuntimeError, "failed to set build directory: exit status 2"
            ):
                set_cmd._execute_set(
                    args,
                    static,
                    context,
                    "",
                    format_args_fn=fmt_empty,
                    fint_set_fn=noop_fint,
                    use_fn=lambda _d: 2,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )


class WrapperFeaturesTest(unittest.TestCase):
    """Tests for --help, rejected flags, macOS check, and rbe preflight."""

    _AMBIENT_ENV_KEYS = (
        "_FX_BUILD_DIR",
        "FUCHSIA_BUILD_DIR_FROM_FX",
        "FUCHSIA_BUILD_DIR",
        "CCACHE_DIR",
        "FX_SET_PREWARM",
        "FX_NO_ENV_SYMLINK",
        "FUCHSIA_DIR",
        "FX_ON_DEMAND_PREBUILTS_LOG_FETCHES",
    )

    @contextlib.contextmanager
    def _clean_env(
        self, extra: Mapping[str, str] | None = None
    ) -> Iterator[None]:
        with mock.patch.dict(os.environ, {}, clear=False):
            for key in self._AMBIENT_ENV_KEYS:
                os.environ.pop(key, None)
            for key in list(os.environ):
                if key.startswith("_FX_LOADED_DEP_"):
                    os.environ.pop(key, None)
            if extra:
                os.environ.update(extra)
            yield

    def test_help(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out = io.StringIO()
            err = io.StringIO()
            rc = fx_builtins.run_set(
                pathlib.Path(td), ["--help"], stdout=out, stderr=err
            )
            self.assertEqual(rc, 0)
            self.assertIn("usage: fx set PRODUCT.BOARD", out.getvalue())
            self.assertIn("--no-prewarm", out.getvalue())
            self.assertNotIn("--dev", out.getvalue())

    def test_help_omits_netboot(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out = io.StringIO()
            rc = set_cmd.run_set(
                pathlib.Path(td), ["--help"], stdout=out, stderr=io.StringIO()
            )
            self.assertEqual(rc, 0)
            self.assertNotIn("--netboot", out.getvalue())
            self.assertNotIn("--resultstore", out.getvalue())

    def test_dev_flag_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td, self._clean_env():
            root = pathlib.Path(td)
            out = io.StringIO()
            err = io.StringIO()
            rc = set_cmd.run_set(
                root, ["--dev", "core.x64"], stdout=out, stderr=err
            )
            self.assertEqual(rc, 1)
            self.assertIn("--dev", err.getvalue())
            self.assertFalse((root / ".fx-build-dir").exists())

    def test_resultstore_flag_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td, self._clean_env():
            root = pathlib.Path(td)
            out = io.StringIO()
            err = io.StringIO()
            rc = set_cmd.run_set(
                root, ["--resultstore", "core.x64"], stdout=out, stderr=err
            )
            self.assertEqual(rc, 1)
            self.assertIn("--resultstore", err.getvalue())
            self.assertFalse((root / ".fx-build-dir").exists())

    def test_macos_rejected(self) -> None:
        with (
            tempfile.TemporaryDirectory() as td,
            self._clean_env(),
            mock.patch.object(sys, "platform", "darwin"),
        ):
            err = io.StringIO()
            rc = set_cmd.run_set(
                pathlib.Path(td), ["core.x64"], stdout=io.StringIO(), stderr=err
            )
            self.assertEqual(rc, 1)
            self.assertIn("macOS is not supported", err.getvalue())

    def test_scoped_env_restores_existing_and_removes_added(self) -> None:
        with mock.patch.dict(
            os.environ, {"_TEST_EXISTING": "orig"}, clear=False
        ):
            os.environ.pop("_TEST_ADDED", None)
            with set_cmd._scoped_env(
                {"_TEST_EXISTING": "updated", "_TEST_ADDED": "1"}
            ):
                self.assertEqual(os.environ["_TEST_EXISTING"], "updated")
                self.assertEqual(os.environ["_TEST_ADDED"], "1")
            self.assertEqual(os.environ["_TEST_EXISTING"], "orig")
            self.assertNotIn("_TEST_ADDED", os.environ)

            with self.assertRaises(RuntimeError):
                with set_cmd._scoped_env(
                    {"_TEST_EXISTING": "boom", "_TEST_ADDED": "2"}
                ):
                    raise RuntimeError("fail")
            self.assertEqual(os.environ["_TEST_EXISTING"], "orig")
            self.assertNotIn("_TEST_ADDED", os.environ)

    def _make_stub_checkout(self, root: pathlib.Path, rbe_script: str) -> None:
        _write_file(root / "products" / "core.gni", "")
        _write_file(root / "boards" / "x64.gni", "")
        gn_path = (
            fint_common.HostProperties.detect_supported().third_party_prebuilt(
                root, "gn"
            )
        )
        _write_file(gn_path, "#!/bin/sh\ncat\n", mode=0o755)
        _write_file(
            root / "build" / "regenerator",
            "#!/bin/sh\n"
            'while [ "$#" -gt 0 ]; do\n'
            '  if [ "$1" = "--fuchsia-build-dir" ]; then touch "$2/fx.config"; fi\n'
            "  shift\n"
            "done\n",
            mode=0o755,
        )
        _write_file(root / "tools" / "devshell" / "rbe", rbe_script, mode=0o755)

    def test_rbe_preflight_flow(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            rbe_log = root / "rbe.log"
            self._make_stub_checkout(
                root, f'#!/bin/sh\necho "$@" > "{rbe_log}"\n'
            )
            # StringIO works directly because stdout/stderr redirection is
            # scoped strictly to set_lib.run_set (not all of _execute_set).
            out = io.StringIO()
            err = io.StringIO()
            with (
                self._clean_env(),
                mock.patch.object(
                    set_rbe,
                    "can_access_rbe",
                    return_value=False,
                    autospec=True,
                ),
            ):
                rc = set_cmd.run_set(
                    root,
                    ["core.x64"],
                    stdout=out,
                    stderr=err,
                )
                err_text = err.getvalue()
                self.assertEqual(rc, 0, f"stderr={err_text}")
                self.assertEqual(
                    (root / ".fx-build-dir").read_text().strip(),
                    "out/core.x64-balanced",
                )
                self.assertEqual(rbe_log.read_text().strip(), "preflight")
                # Confirm rbe preflight failure propagates.
                _write_file(
                    root / "tools" / "devshell" / "rbe",
                    "#!/bin/sh\nexit 7\n",
                    mode=stat.S_IRWXU,
                )
                rc2 = set_cmd.run_set(
                    root,
                    ["core.x64"],
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )
                self.assertEqual(rc2, 7)

    def test_rbe_preflight_with_no_change_env(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            prev_bdir = root / "out" / "prev"
            prev_bdir.mkdir(parents=True)
            _write_file(root / ".fx-build-dir", "out/prev\n")
            rbe_env_log = root / "rbe_env.log"
            self._make_stub_checkout(
                root,
                f'#!/bin/sh\nprintf "%s\\n%s\\n" "$*" "${{_FX_BUILD_DIR:-}}" > "{rbe_env_log}"\n',
            )
            out = io.StringIO()
            err = io.StringIO()
            with (
                self._clean_env(),
                mock.patch.object(
                    set_rbe,
                    "can_access_rbe",
                    return_value=False,
                    autospec=True,
                ),
            ):
                rc = set_cmd.run_set(
                    root,
                    ["--no-change-env", "core.x64"],
                    stdout=out,
                    stderr=err,
                )
                self.assertEqual(rc, 0, f"stderr={err.getvalue()}")
                self.assertNotIn("_FX_BUILD_DIR", os.environ)
                self.assertNotIn("FX_NO_ENV_SYMLINK", os.environ)
            expected_bdir = root / "out" / "core.x64-balanced"
            self.assertEqual(
                (root / ".fx-build-dir").read_text().strip(), "out/prev"
            )
            self.assertEqual(
                rbe_env_log.read_text().splitlines(),
                ["preflight", str(expected_bdir)],
            )

    def test_ensure_prebuilts_tracks_gn_ninja_python3(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self._make_stub_checkout(root, "#!/bin/sh\nexit 0\n")
            with (
                self._clean_env({"FX_ON_DEMAND_PREBUILTS_LOG_FETCHES": "1"}),
                mock.patch.object(
                    set_rbe,
                    "can_access_rbe",
                    return_value=False,
                    autospec=True,
                ),
            ):
                # --help exits before ensure_prebuilts.
                self.assertEqual(
                    set_cmd.run_set(
                        root,
                        ["--help"],
                        stdout=io.StringIO(),
                        stderr=io.StringIO(),
                    ),
                    0,
                )
                self.assertFalse(
                    (root / "out" / ".on-demand-fetch-log").exists()
                )

                err = io.StringIO()
                rc = set_cmd.run_set(
                    root,
                    ["core.x64"],
                    stdout=io.StringIO(),
                    stderr=err,
                )
                self.assertEqual(rc, 0, f"stderr={err.getvalue()}")
                loaded = [
                    k for k in os.environ if k.startswith("_FX_LOADED_DEP_")
                ]
                self.assertTrue(any("_gn" in k for k in loaded), loaded)
                self.assertTrue(any("_ninja" in k for k in loaded), loaded)
                self.assertTrue(any("_python3" in k for k in loaded), loaded)

    def test_run_set_two_pass_main_pb(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self._make_stub_checkout(root, "#!/bin/sh\nexit 0\n")
            _write_file(
                root / "build" / "regenerator",
                "#!/bin/sh\n"
                'bdir=""\n'
                'while [ "$#" -gt 0 ]; do\n'
                '  if [ "$1" = "--symlinks-only" ]; then exit 0; fi\n'
                '  if [ "$1" = "--fuchsia-build-dir" ]; then bdir="$2"; shift; fi\n'
                "  shift\n"
                "done\n"
                'touch "$bdir/fx.config"\n'
                'if [ ! -f "$bdir/args_pass1.gn" ]; then\n'
                '  cp "$bdir/args.gn" "$bdir/args_pass1.gn"\n'
                "  printf '%s\\n' "
                '\'[{"name":"core.x64","label":"//products/core:core.x64(//build/toolchain/fuchsia:x64)"}]\' '
                '> "$bdir/product_bundles.json"\n'
                "else\n"
                '  cp "$bdir/args.gn" "$bdir/args_pass2.gn"\n'
                "fi\n",
                mode=0o755,
            )
            out = io.StringIO()
            err = io.StringIO()
            with (
                self._clean_env(),
                mock.patch.object(
                    set_rbe,
                    "can_access_rbe",
                    return_value=False,
                    autospec=True,
                ),
            ):
                rc = set_cmd.run_set(
                    root,
                    [
                        "--main-pb",
                        "core.x64",
                        "--assembly-override",
                        "//assembly:a=//local:o",
                        "core.x64",
                    ],
                    stdout=out,
                    stderr=err,
                )
            self.assertEqual(rc, 0, f"stderr={err.getvalue()}")
            bdir = root / "out" / "core.x64-balanced"
            pass1 = (bdir / "args_pass1.gn").read_text(encoding="utf-8")
            pass2 = (bdir / "args_pass2.gn").read_text(encoding="utf-8")
            self.assertNotIn("main_pb_label", pass1)
            self.assertNotIn("//local:o", pass1)
            self.assertIn('main_pb_label="//products/core:core.x64"', pass2)
            self.assertIn('assembly = "//assembly:a"', pass2)
            self.assertIn('overrides = "//local:o"', pass2)
            self.assertIn(
                "[Tip]: Pass the full label (e.g. `--main-pb //products/core:core.x64`)",
                out.getvalue(),
            )
            self.assertEqual(
                (root / ".fx-build-dir").read_text(encoding="utf-8").strip(),
                "out/core.x64-balanced",
            )

    def test_run_set_fint_params_path(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self._make_stub_checkout(root, "#!/bin/sh\nexit 0\n")
            _write_file(
                root / "configs" / "params.textproto",
                'product: "products/core.gni"\n'
                'board: "boards/x64.gni"\n'
                "compilation_mode: COMPILATION_MODE_BALANCED\n"
                'gn_args: "from_textproto=true"\n',
            )
            _write_file(
                root / "configs" / "bad.textproto",
                "not_a_valid_field: 123\n",
            )
            out = io.StringIO()
            err = io.StringIO()
            with (
                self._clean_env(),
                mock.patch.object(
                    set_rbe,
                    "can_access_rbe",
                    return_value=True,
                    autospec=True,
                ),
                mock.patch.object(
                    set_rbe,
                    "rbe_is_supported",
                    return_value=True,
                    autospec=True,
                ),
                mock.patch.object(
                    set_rbe,
                    "probe_xattr_support",
                    return_value=True,
                    autospec=True,
                ),
            ):
                rc = set_cmd.run_set(
                    root,
                    [
                        "--fint-params-path",
                        "configs/params.textproto",
                        "--dir",
                        "out/from_params",
                        "--args",
                        "extra_arg=1",
                        "--rbe-mode=cloudtop",
                        "--cxx-rbe",
                    ],
                    stdout=out,
                    stderr=err,
                )
                self.assertEqual(rc, 0, f"stderr={err.getvalue()}")
                args_gn = (root / "out" / "from_params" / "args.gn").read_text(
                    encoding="utf-8"
                )
                self.assertIn("from_textproto=true", args_gn)
                self.assertIn("extra_arg=1", args_gn)
                self.assertIn('rbe_mode="cloudtop"', args_gn)
                self.assertIn("cxx_rbe_enable=true", args_gn)
                self.assertEqual(
                    (root / ".fx-build-dir")
                    .read_text(encoding="utf-8")
                    .strip(),
                    "out/from_params",
                )

                bad_err = io.StringIO()
                bad_rc = set_cmd.run_set(
                    root,
                    [
                        "--fint-params-path",
                        "configs/bad.textproto",
                        "--dir",
                        "out/bad_params",
                    ],
                    stdout=io.StringIO(),
                    stderr=bad_err,
                )
                self.assertEqual(bad_rc, 1)
                self.assertIn(
                    "Failed to load fint params file", bad_err.getvalue()
                )

                missing_err = io.StringIO()
                missing_rc = set_cmd.run_set(
                    root,
                    [
                        "--fint-params-path",
                        "configs/missing.textproto",
                        "--dir",
                        "out/missing_params",
                    ],
                    stdout=io.StringIO(),
                    stderr=missing_err,
                )
                self.assertEqual(missing_rc, 1)
                self.assertIn(
                    "Failed to load fint params file", missing_err.getvalue()
                )

    def test_normalize_global_dir_and_build_dir_override(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self.assertEqual(
                set_cmd._normalize_global_dir(root, "out/custom/"),
                "out/custom",
            )
            self.assertEqual(
                set_cmd._normalize_global_dir(root, "//out/slash_custom/"),
                str(root / "out" / "slash_custom"),
            )

            self._make_stub_checkout(root, "#!/bin/sh\nexit 0\n")
            with (
                self._clean_env(),
                mock.patch.object(
                    set_rbe,
                    "can_access_rbe",
                    return_value=False,
                    autospec=True,
                ),
            ):
                err1 = io.StringIO()
                rc1 = set_cmd.run_set(
                    root,
                    ["core.x64"],
                    build_dir_override="out/custom/",
                    stdout=io.StringIO(),
                    stderr=err1,
                )
                self.assertEqual(rc1, 0, f"stderr={err1.getvalue()}")
                self.assertEqual(
                    (root / ".fx-build-dir")
                    .read_text(encoding="utf-8")
                    .strip(),
                    "out/custom",
                )
                self.assertTrue((root / "out" / "custom" / "args.gn").is_file())

                err2 = io.StringIO()
                rc2 = set_cmd.run_set(
                    root,
                    ["core.x64"],
                    build_dir_override="//out/slash_custom/",
                    stdout=io.StringIO(),
                    stderr=err2,
                )
                self.assertEqual(rc2, 0, f"stderr={err2.getvalue()}")
                self.assertEqual(
                    (root / ".fx-build-dir")
                    .read_text(encoding="utf-8")
                    .strip(),
                    "out/slash_custom",
                )
                self.assertTrue(
                    (root / "out" / "slash_custom" / "args.gn").is_file()
                )

                err_conflict = io.StringIO()
                rc_conflict = set_cmd.run_set(
                    root,
                    ["--dir", "out/other", "core.x64"],
                    build_dir_override="out/custom",
                    stdout=io.StringIO(),
                    stderr=err_conflict,
                )
                self.assertEqual(rc_conflict, 1)
                self.assertIn("ERROR:", err_conflict.getvalue())

    def test_fint_import_failure_reports_fx_error(self) -> None:
        for exc in (
            FileNotFoundError("protobuf wheel missing"),
            subprocess.CalledProcessError(1, ["jiri", "fetch-package"]),
        ):
            with (
                tempfile.TemporaryDirectory() as td,
                self._clean_env(),
                mock.patch.object(
                    set_args,
                    "import_fint_modules",
                    side_effect=exc,
                    autospec=True,
                ),
            ):
                err = io.StringIO()
                rc = set_cmd.run_set(
                    pathlib.Path(td),
                    ["core.x64"],
                    stdout=io.StringIO(),
                    stderr=err,
                )
                self.assertEqual(rc, 1)
                self.assertIn("ERROR:", err.getvalue())

    def test_keyboard_interrupt_returns_130(self) -> None:
        with (
            tempfile.TemporaryDirectory() as td,
            self._clean_env(),
            mock.patch.object(
                set_args,
                "parse_args_and_env",
                side_effect=KeyboardInterrupt,
                autospec=True,
            ),
        ):
            err = io.StringIO()
            rc = set_cmd.run_set(
                pathlib.Path(td),
                ["core.x64"],
                stdout=io.StringIO(),
                stderr=err,
            )
            self.assertEqual(rc, 130)
            self.assertEqual(err.getvalue(), "")

        with (
            tempfile.TemporaryDirectory() as td,
            self._clean_env(),
            mock.patch.object(
                set_args,
                "import_fint_modules",
                side_effect=KeyboardInterrupt,
                autospec=True,
            ),
        ):
            err = io.StringIO()
            rc = set_cmd.run_set(
                pathlib.Path(td),
                ["core.x64"],
                stdout=io.StringIO(),
                stderr=err,
            )
            self.assertEqual(rc, 130)
            self.assertEqual(err.getvalue(), "")

        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self._make_stub_checkout(root, "#!/bin/sh\nexit 0\n")

            def interrupt_use(*_a: object, **_kw: object) -> int:
                return 130

            use_cmd = common.BuiltinCommand("use", interrupt_use)
            with (
                self._clean_env(),
                mock.patch.object(
                    set_rbe,
                    "can_access_rbe",
                    return_value=False,
                    autospec=True,
                ),
                mock.patch.dict(common.BUILTINS, {"use": use_cmd}),
            ):
                err = io.StringIO()
                rc = set_cmd.run_set(
                    root,
                    ["core.x64"],
                    stdout=io.StringIO(),
                    stderr=err,
                )
                self.assertEqual(rc, 130)
                self.assertEqual(err.getvalue(), "")
                self.assertNotIn("FUCHSIA_DIR", os.environ)

    def test_ensure_prebuilts_os_error_reports_fx_error(self) -> None:
        with (
            tempfile.TemporaryDirectory() as td,
            self._clean_env(),
            mock.patch.object(
                common,
                "ensure_prebuilts",
                side_effect=PermissionError("read-only checkout"),
                autospec=True,
            ),
        ):
            err = io.StringIO()
            rc = set_cmd.run_set(
                pathlib.Path(td),
                ["core.x64"],
                stdout=io.StringIO(),
                stderr=err,
            )
            self.assertEqual(rc, 1)
            self.assertIn("ERROR:", err.getvalue())
            self.assertIn("read-only checkout", err.getvalue())

    def test_sigterm_unwinds_and_returns_143(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self._make_stub_checkout(root, "#!/bin/sh\nexit 0\n")
            prev_handler = signal.getsignal(signal.SIGTERM)
            logger = logging.getLogger("tools.integration.fint")
            orig_level = logger.level
            orig_handlers = list(logger.handlers)
            orig_propagate = logger.propagate
            seen_during_fint: dict[str, object] = {}

            def send_sigterm(*_a: object, **_kw: object) -> None:
                seen_during_fint["fuchsia_dir"] = os.environ.get("FUCHSIA_DIR")
                seen_during_fint["handler_count"] = len(logger.handlers)
                os.kill(os.getpid(), signal.SIGTERM)

            with (
                self._clean_env(),
                mock.patch.object(
                    set_rbe,
                    "can_access_rbe",
                    return_value=False,
                    autospec=True,
                ),
                mock.patch.object(
                    fint_set_lib,
                    "run_set",
                    side_effect=send_sigterm,
                    autospec=True,
                ),
            ):
                err = io.StringIO()
                rc = set_cmd.run_set(
                    root,
                    ["core.x64"],
                    stdout=io.StringIO(),
                    stderr=err,
                )
                self.assertEqual(rc, 128 + signal.SIGTERM)
                self.assertEqual(err.getvalue(), "")
                self.assertEqual(seen_during_fint["fuchsia_dir"], str(root))
                self.assertEqual(
                    seen_during_fint["handler_count"], len(orig_handlers) + 1
                )
                self.assertEqual(signal.getsignal(signal.SIGTERM), prev_handler)
                self.assertNotIn("FUCHSIA_DIR", os.environ)
                self.assertEqual(logger.level, orig_level)
                self.assertEqual(logger.handlers, orig_handlers)
                self.assertEqual(logger.propagate, orig_propagate)

            def sigterm_use(*_a: object, **_kw: object) -> int:
                return 128 + signal.SIGTERM

            use_cmd = common.BuiltinCommand("use", sigterm_use)
            with (
                self._clean_env(),
                mock.patch.object(
                    set_rbe,
                    "can_access_rbe",
                    return_value=False,
                    autospec=True,
                ),
                mock.patch.dict(common.BUILTINS, {"use": use_cmd}),
            ):
                err = io.StringIO()
                rc = set_cmd.run_set(
                    root,
                    ["core.x64"],
                    stdout=io.StringIO(),
                    stderr=err,
                )
                self.assertEqual(rc, 128 + signal.SIGTERM)
                self.assertEqual(err.getvalue(), "")
                self.assertEqual(signal.getsignal(signal.SIGTERM), prev_handler)
                self.assertNotIn("FUCHSIA_DIR", os.environ)

    def test_distinct_error_messages_for_os_and_subprocess_errors(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self._make_stub_checkout(root, "#!/bin/sh\nexit 0\n")
            for exc, expected in (
                (OSError("disk full"), "I/O error during fx set: disk full"),
                (
                    subprocess.CalledProcessError(1, ["gn"]),
                    "Subprocess failed during fx set:",
                ),
            ):
                with (
                    self._clean_env(),
                    mock.patch.object(
                        set_rbe,
                        "can_access_rbe",
                        return_value=False,
                        autospec=True,
                    ),
                    mock.patch.object(
                        set_cmd,
                        "_execute_set",
                        side_effect=exc,
                        autospec=True,
                    ),
                ):
                    err = io.StringIO()
                    rc = set_cmd.run_set(
                        root,
                        ["core.x64"],
                        stdout=io.StringIO(),
                        stderr=err,
                    )
                    self.assertEqual(rc, 1)
                    self.assertIn(expected, err.getvalue())

    def test_scoped_fint_logging_restores_logger_state(self) -> None:
        logger = logging.getLogger("tools.integration.fint")
        orig_level = logger.level
        orig_handlers = list(logger.handlers)
        orig_propagate = logger.propagate
        buf = io.StringIO()
        with set_cmd._scoped_fint_logging(logging.DEBUG, buf):
            logger.debug("hello")
        self.assertEqual(buf.getvalue(), "fint hello\n")
        self.assertEqual(logger.level, orig_level)
        self.assertEqual(logger.handlers, orig_handlers)
        self.assertEqual(logger.propagate, orig_propagate)


if __name__ == "__main__":
    unittest.main()
