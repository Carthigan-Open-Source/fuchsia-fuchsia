#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Side-by-side Go `fx-set` vs Python `fx_cli` `fx set` parity tests.

TODO(https://fxbug.dev/597018763): Delete this parity test once Go fx-set is
retired.
"""

import dataclasses
import json
import os
import pathlib
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Mapping, Sequence

import main as fx_main
import test_utils
from tools.integration.fint import common as fint_common

_GO_FX_SET_REL_PATH = pathlib.Path("test_data/tools/devshell/fx_cli/fx-set")

# Ensure `set` dispatches through main.py to fx_builtins.run_set both before
# and after `@common.builtin("set")` is enabled.
_PY_SET_RUNNER = (
    "import sys, fx_builtins, main; "
    'fx_builtins.BUILTINS.setdefault("set", fx_builtins.BuiltinCommand("set", fx_builtins.run_set)); '
    "sys.exit(main.main(sys.argv[1:]))"
)

_STUB_GN_SH = """#!/bin/sh
if [ "$1" = "format" ]; then
  exec cat
fi
exit 0
"""

_STUB_REGEN_SH = """#!/bin/sh
build_dir=""
symlinks_only=0
prev=""
for a in "$@"; do
  if [ "$prev" = "--fuchsia-build-dir" ]; then
    build_dir="$a"
  fi
  if [ "$a" = "--symlinks-only" ]; then
    symlinks_only=1
  fi
  prev="$a"
done
if [ "$symlinks_only" = "1" ]; then
  exit 0
fi
printf '%s\\t%s\\n' "${FX_NO_ENV_SYMLINK:-}" "$*" >> "$STUB_REGEN_LOG"
if [ -n "$build_dir" ]; then
  mkdir -p "$build_dir"
  : > "$build_dir/fx.config"
  if [ -n "${STUB_PB_JSON:-}" ] && [ -f "$STUB_PB_JSON" ]; then
    cp "$STUB_PB_JSON" "$build_dir/product_bundles.json"
  fi
  # Record snapshot of args.gn for each regenerator pass (verifies 2-pass --main-pb).
  pass="$(wc -l < "$STUB_REGEN_LOG" | tr -d ' ')"
  if [ -f "$build_dir/args.gn" ]; then
    cp "$build_dir/args.gn" "$STUB_PASS_DIR/pass_${pass}.args.gn"
  fi
fi
exit 0
"""

_STUB_FX_REENTRY_SH = """#!/bin/sh
cmd="$1"
shift
if [ "$cmd" = "use" ]; then
  printf '%s\\n' "$1" > "$STUB_USE_LOG"
  exit 0
fi
if [ "$cmd" = "remote-build" ]; then
  args_file=""
  prev=""
  for a in "$@"; do
    if [ "$prev" = "--args-gn-file" ]; then
      args_file="$a"
    fi
    prev="$a"
  done
  printf '%s\\t%s\\n' "${_FX_BUILD_DIR:-}" "$*" >> "$STUB_PREWARM_LOG"
  if [ -n "$args_file" ] && [ -f "$args_file" ]; then
    cp "$args_file" "$STUB_PREWARM_ARGS"
  fi
  rc="${STUB_PREWARM_EXIT:-0}"
  if [ "$rc" = "0" ] && [ -n "${_FX_BUILD_DIR:-}" ]; then
    mkdir -p "$_FX_BUILD_DIR"
    cp "$args_file" "$_FX_BUILD_DIR/args.gn"
    : > "$_FX_BUILD_DIR/fx.config"
  fi
  exit "$rc"
fi
exit 0
"""

_STUB_FX_SH = """#!/bin/sh
# Return false for `fx host-tool --no-build ffx config get ...` in Go fx-set.
echo false
exit 0
"""

_STUB_RBE_SH = """#!/bin/sh
exit 0
"""

_STUB_GIT_SH = """#!/bin/sh
if [ "$1" = "remote" ] && [ "$2" = "-v" ]; then
  printf 'origin\\t%s (fetch)\\norigin\\t%s (push)\\n' "$STUB_GIT_REMOTE_URL" "$STUB_GIT_REMOTE_URL"
  exit 0
fi
exit 1
"""


def _locate_go_fx_set(
    *, cwd: pathlib.Path, env: Mapping[str, str]
) -> pathlib.Path:
    candidates = [cwd / _GO_FX_SET_REL_PATH]
    runfiles_dir = env.get("RUNFILES_DIR")
    if runfiles_dir:
        rf = pathlib.Path(runfiles_dir)
        candidates.extend(
            [
                rf / _GO_FX_SET_REL_PATH,
                rf
                / "_main"
                / "tools"
                / "build"
                / "fx-set"
                / "fx-set_"
                / "fx-set",
                rf / "_main" / "tools" / "build" / "fx-set" / "fx-set",
            ]
        )
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate.resolve()
    raise FileNotFoundError(
        f"Could not locate Go fx-set binary in {candidates} (cwd={cwd})"
    )


def _write_file(
    path: pathlib.Path, content: str, *, executable: bool = False
) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="")
    if executable:
        path.chmod(
            path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH
        )


def _redact_prewarm_line(line: str, root: str) -> str:
    line = line.replace(root, "<ROOT>")
    parts = line.split(" ")
    for i, tok in enumerate(parts):
        if tok == "--args-gn-file" and i + 1 < len(parts):
            parts[i + 1] = "<ARGS_GN_FILE>"
    return " ".join(parts)


@dataclasses.dataclass
class _RunResult:
    returncode: int
    stdout: str
    stderr: str
    selected_build_dir: str | None
    args_gn: str | None
    pass_args_gn: list[str]
    regen_lines: list[str]
    prewarm_lines: list[str]
    prewarm_args_gn: str | None
    out_default_is_symlink: bool
    checkout_files_after: dict[str, str | None] = dataclasses.field(
        default_factory=dict
    )


class FxSetCompatTest(unittest.TestCase):
    """Verify behavioral parity between Go `fx-set` and Python `fx set`."""

    go_fx_set: pathlib.Path
    py_fx_main: pathlib.Path
    host: fint_common.HostProperties
    python_path_env: str
    shared_pycache: str

    @classmethod
    def setUpClass(cls) -> None:
        cls.go_fx_set = _locate_go_fx_set(
            cwd=pathlib.Path.cwd(), env=os.environ
        )
        # Use .absolute() so Bazel runfiles symlinks are not followed back into
        # the source checkout.
        cls.py_fx_main = pathlib.Path(fx_main.__file__).absolute()
        cls.host = fint_common.HostProperties.detect_supported()
        cls.python_path_env = os.pathsep.join(sys.path)
        cls.shared_pycache = tempfile.mkdtemp(prefix="fx_set_compat_pyc_")

    @classmethod
    def tearDownClass(cls) -> None:
        shutil.rmtree(cls.shared_pycache, ignore_errors=True)

    def _run_one(
        self,
        impl: str,
        set_flags: Sequence[str],
        *,
        global_dir: str | None = None,
        remote_url: str = "https://example.com/integration",
        checkout_files: Mapping[str, str] | None = None,
        create_out_default_symlink: bool = False,
        product_bundles: list[dict[str, str]] | None = None,
        enable_prewarm_provider: bool = False,
        prewarm_exit: int = 0,
        expected_build_dir: str | None = None,
    ) -> _RunResult:
        with tempfile.TemporaryDirectory() as raw_root:
            root = pathlib.Path(raw_root).resolve()
            root_str = str(root)
            checkout = root / "checkout"
            pass_dir = root / "passes"
            pass_dir.mkdir()
            checkout.mkdir()

            # Synthetic empty files in the isolated temp checkout for product/
            # board discovery and vendor overlay precedence tests.
            for rel in (
                "products/core.gni",
                "products/bringup.gni",
                "products/tests/mytest.gni",
                "boards/x64.gni",
                "boards/arm64.gni",
                "vendor/alpha/products/shared.gni",
                "vendor/beta/products/shared.gni",
                "products/shared.gni",
            ):
                _write_file(checkout / rel, "")

            # Empty integration/ directory for `git remote -v` cwd.
            (checkout / "integration").mkdir()

            # Stub git outside checkout so the test does not depend on host git
            # (which may be absent in sandboxed test environments).
            stub_bin = root / "bin"
            _write_file(stub_bin / "git", _STUB_GIT_SH, executable=True)

            # Stub prebuilt gn, regenerator, force_clean (invoked by Go fint.Set
            # when build_dir already exists after probeXattrSupport), fx-reentry,
            # fx, and rbe.
            gn_path = self.host.third_party_prebuilt(checkout, "gn")
            _write_file(gn_path, _STUB_GN_SH, executable=True)
            _write_file(
                checkout / "build" / "regenerator",
                _STUB_REGEN_SH,
                executable=True,
            )
            _write_file(
                checkout / "scripts" / "fuchsia-vendored-python",
                "#!/bin/sh\nexit 0\n",
                executable=True,
            )
            _write_file(
                checkout / "build" / "force_clean" / "force_clean_if_needed.py",
                "",
                executable=True,
            )
            _write_file(
                checkout / "scripts" / "fx-reentry",
                _STUB_FX_REENTRY_SH,
                executable=True,
            )
            _write_file(
                checkout / "scripts" / "fx", _STUB_FX_SH, executable=True
            )
            _write_file(
                checkout / "tools" / "devshell" / "rbe",
                _STUB_RBE_SH,
                executable=True,
            )
            if enable_prewarm_provider:
                _write_file(
                    checkout / "tools" / "devshell" / "remote-build",
                    "#!/bin/sh\nexit 0\n",
                    executable=True,
                )

            if create_out_default_symlink:
                (checkout / "out" / "prev").mkdir(parents=True)
                (checkout / "out" / "default").symlink_to("prev")

            for rel, content in (checkout_files or {}).items():
                _write_file(checkout / rel, content)

            pb_json_path = ""
            if product_bundles is not None:
                pb_file = root / "product_bundles.json"
                _write_file(pb_file, json.dumps(product_bundles))
                pb_json_path = str(pb_file)

            regen_log = root / "regen.log"
            use_log = root / "use.log"
            prewarm_log = root / "prewarm.log"
            prewarm_args = root / "prewarm.args.gn"

            formatted_flags = [
                f.format(checkout_dir=str(checkout), root=root_str)
                for f in set_flags
            ]
            formatted_global_dir = (
                global_dir.format(checkout_dir=str(checkout), root=root_str)
                if global_dir is not None
                else None
            )

            home_dir = root / "home"
            home_dir.mkdir()
            tmp_dir = root / "tmp"
            tmp_dir.mkdir()
            extra_vars: dict[str, str] = {
                "FUCHSIA_DIR": str(checkout),
                "FUCHSIA_ANALYTICS_DISABLED": "1",
                "PYTHONPYCACHEPREFIX": self.shared_pycache,
                "STUB_GIT_REMOTE_URL": remote_url,
                "STUB_REGEN_LOG": str(regen_log),
                "STUB_USE_LOG": str(use_log),
                "STUB_PREWARM_LOG": str(prewarm_log),
                "STUB_PREWARM_ARGS": str(prewarm_args),
                "STUB_PASS_DIR": str(pass_dir),
                "STUB_PREWARM_EXIT": str(prewarm_exit),
            }
            if pb_json_path:
                extra_vars["STUB_PB_JSON"] = pb_json_path
            env = test_utils.fx_cli_subprocess_env(
                extra_vars,
                base_env={
                    "HOME": str(home_dir),
                    "PATH": f"{stub_bin}{os.pathsep}{os.environ.get('PATH', '/usr/bin:/bin')}",
                    "PYTHONPATH": self.python_path_env,
                    "TMPDIR": str(tmp_dir),
                },
                module_file=str(self.py_fx_main),
            )

            if impl == "go":
                if formatted_global_dir is not None:
                    bdir_clean = formatted_global_dir.rstrip("/")
                    if bdir_clean.startswith("//"):
                        env[
                            "_FX_BUILD_DIR"
                        ] = f"{checkout}/{bdir_clean.lstrip('/')}"
                    else:
                        env["_FX_BUILD_DIR"] = bdir_clean
                        env["FUCHSIA_BUILD_DIR_FROM_FX"] = bdir_clean
                cmd = [str(self.go_fx_set), *formatted_flags]
            else:
                gflags = (
                    ["--dir", formatted_global_dir]
                    if formatted_global_dir is not None
                    else []
                )
                cmd = [
                    sys.executable,
                    "-S",
                    "-P",
                    "-c",
                    _PY_SET_RUNNER,
                    *gflags,
                    "set",
                    *formatted_flags,
                ]

            proc = subprocess.run(
                cmd,
                cwd=str(checkout),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )

            selected: str | None = None
            if impl == "go" and use_log.is_file():
                selected = use_log.read_text(encoding="utf-8").strip()
            elif impl == "py" and (checkout / ".fx-build-dir").is_file():
                selected = (
                    (checkout / ".fx-build-dir")
                    .read_text(encoding="utf-8")
                    .strip()
                )

            args_gn: str | None = None
            bdir_rel = expected_build_dir or selected
            if bdir_rel:
                candidate = checkout / bdir_rel / "args.gn"
                if candidate.is_file():
                    args_gn = candidate.read_text(encoding="utf-8").replace(
                        root_str, "<ROOT>"
                    )

            pass_files = sorted(pass_dir.glob("pass_*.args.gn"))
            pass_args_gn = [
                p.read_text(encoding="utf-8").replace(root_str, "<ROOT>")
                for p in pass_files
            ]
            regen_lines = (
                [
                    line.replace(root_str, "<ROOT>")
                    for line in regen_log.read_text(
                        encoding="utf-8"
                    ).splitlines()
                ]
                if regen_log.is_file()
                else []
            )
            prewarm_lines = (
                [
                    _redact_prewarm_line(line, root_str)
                    for line in prewarm_log.read_text(
                        encoding="utf-8"
                    ).splitlines()
                ]
                if prewarm_log.is_file()
                else []
            )
            prewarm_args_text = (
                prewarm_args.read_text(encoding="utf-8").replace(
                    root_str, "<ROOT>"
                )
                if prewarm_args.is_file()
                else None
            )

            checkout_files_after: dict[str, str | None] = {}
            for rel in checkout_files or {}:
                p = checkout / rel
                checkout_files_after[rel] = (
                    p.read_text(encoding="utf-8") if p.is_file() else None
                )

            return _RunResult(
                returncode=proc.returncode,
                stdout=proc.stdout,
                stderr=proc.stderr,
                selected_build_dir=selected,
                args_gn=args_gn,
                pass_args_gn=pass_args_gn,
                regen_lines=regen_lines,
                prewarm_lines=prewarm_lines,
                prewarm_args_gn=prewarm_args_text,
                out_default_is_symlink=(
                    checkout / "out" / "default"
                ).is_symlink(),
                checkout_files_after=checkout_files_after,
            )

    def _assert_parity(
        self,
        set_flags: Sequence[str],
        *,
        global_dir: str | None = None,
        remote_url: str = "https://example.com/integration",
        checkout_files: Mapping[str, str] | None = None,
        create_out_default_symlink: bool = False,
        product_bundles: list[dict[str, str]] | None = None,
        enable_prewarm_provider: bool = False,
        prewarm_exit: int = 0,
        expected_build_dir: str | None = None,
    ) -> tuple[_RunResult, _RunResult]:
        go_res = self._run_one(
            "go",
            set_flags,
            global_dir=global_dir,
            remote_url=remote_url,
            checkout_files=checkout_files,
            create_out_default_symlink=create_out_default_symlink,
            product_bundles=product_bundles,
            enable_prewarm_provider=enable_prewarm_provider,
            prewarm_exit=prewarm_exit,
            expected_build_dir=expected_build_dir,
        )
        py_res = self._run_one(
            "py",
            set_flags,
            global_dir=global_dir,
            remote_url=remote_url,
            checkout_files=checkout_files,
            create_out_default_symlink=create_out_default_symlink,
            product_bundles=product_bundles,
            enable_prewarm_provider=enable_prewarm_provider,
            prewarm_exit=prewarm_exit,
            expected_build_dir=expected_build_dir,
        )
        self.assertEqual(
            py_res.returncode == 0,
            go_res.returncode == 0,
            f"exit status mismatch: py={py_res.returncode} go={go_res.returncode}\n"
            f"py stderr: {py_res.stderr}\ngo stderr: {go_res.stderr}",
        )
        self.assertEqual(py_res.selected_build_dir, go_res.selected_build_dir)
        self.assertEqual(py_res.args_gn, go_res.args_gn, "args.gn mismatch")
        self.assertEqual(
            py_res.pass_args_gn,
            go_res.pass_args_gn,
            "per-pass args.gn mismatch",
        )
        self.assertEqual(
            py_res.regen_lines, go_res.regen_lines, "regenerator call mismatch"
        )
        self.assertEqual(
            py_res.prewarm_lines, go_res.prewarm_lines, "prewarm call mismatch"
        )
        self.assertEqual(
            py_res.prewarm_args_gn,
            go_res.prewarm_args_gn,
            "prewarm args.gn mismatch",
        )
        self.assertEqual(
            py_res.out_default_is_symlink, go_res.out_default_is_symlink
        )
        return go_res, py_res

    def test_basic_modes_and_overlay_resolution(self) -> None:
        cases: list[tuple[str, list[str], str]] = [
            ("default balanced", ["core.x64"], "https://example.com/i"),
            (
                "release before positional",
                ["--release", "core.x64"],
                "https://example.com/i",
            ),
            ("debug", ["bringup.arm64", "--debug"], "https://example.com/i"),
            ("sanitizer", ["core.x64", "--sanitizer"], "https://example.com/i"),
            (
                "compilation-mode",
                ["core.x64", "--compilation-mode", "release"],
                "https://example.com/i",
            ),
            (
                "products/tests fallback",
                ["mytest.x64"],
                "https://example.com/i",
            ),
            ("vendor alpha overlay", ["shared.x64"], "https://example.com/i"),
            (
                "sso rbe access auto->workstation",
                ["core.x64"],
                "sso://internal/i",
            ),
        ]
        for name, flags, remote in cases:
            with self.subTest(name=name):
                go_res, _ = self._assert_parity(flags, remote_url=remote)
                self.assertEqual(go_res.returncode, 0)
                self.assertNotIn(
                    "Unable to determine RBE access",
                    go_res.stdout + go_res.stderr,
                )
                assert go_res.args_gn is not None
                if remote.startswith("sso://"):
                    expected_rbe = (
                        'rbe_mode="workstation"'
                        if self.host.cpu == "x64"
                        else 'rbe_mode="off"'
                    )
                    self.assertIn(expected_rbe, go_res.args_gn)
                else:
                    self.assertIn('rbe_mode="off"', go_res.args_gn)

    def test_slice_csv_args_commas_variants_and_rbe_flags(self) -> None:
        go_res, _ = self._assert_parity(
            [
                "core.x64",
                "--with",
                "//a:1,//a:2",
                "--with",
                "//a:3",
                "--with-test",
                "//t:1,//t:2",
                "--with-host",
                "//h:1,//h:2",
                "--variant",
                "profile,kasan",
                "--fuzz-with",
                "asan",
                "--ide",
                "json,vs",
                "--json-ide-script",
                "//s/1.py,//s/2.py",
                "--assembly-override",
                "//local:main,//img/*=//local:ov",
                "--args",
                'foo=["bar", "baz"]',
                "--args",
                "x = 42",
                "--cargo-toml-gen",
                "--no-ccache",
            ]
        )
        self.assertEqual(go_res.returncode, 0)
        assert go_res.args_gn is not None
        self.assertNotIn("include_clippy=true", go_res.args_gn)
        self.assertIn('foo=["bar", "baz"]', go_res.args_gn)

        # Explicit --include-clippy=true with variant + --ccache.
        go_res2, _ = self._assert_parity(
            [
                "core.x64",
                "--variant",
                "asan",
                "--include-clippy=true",
                "--ccache",
            ]
        )
        self.assertEqual(go_res2.returncode, 0)
        assert go_res2.args_gn is not None
        self.assertIn("include_clippy=true", go_res2.args_gn)
        self.assertIn("use_ccache=true", go_res2.args_gn)

        # Explicit =true / =false boolean flag syntax and overriding earlier
        # values match Go fx-set (CPU-independent non-RBE flags).
        go_res3, _ = self._assert_parity(
            [
                "core.x64",
                "--variant",
                "asan",
                "--include-clippy=True",
                "--prewarm=false",
                "--cargo-toml-gen=true",
                "--cargo-toml-gen=false",
                "--ccache",
            ]
        )
        self.assertEqual(go_res3.returncode, 0)
        assert go_res3.args_gn is not None
        self.assertIn("include_clippy=true", go_res3.args_gn)
        self.assertIn("use_ccache=true", go_res3.args_gn)
        self.assertNotIn("cargo_toml_gen", go_res3.args_gn)
        self.assertEqual(
            go_res3.selected_build_dir, "out/core.x64-asan-balanced"
        )

        # --include-clippy=false disables clippy without variants; --no-cxx-rbe
        # keeps rbe_mode="off" and succeeds on both x64 and arm64.
        go_res4, _ = self._assert_parity(
            ["core.x64", "--include-clippy=false", "--no-cxx-rbe"]
        )
        self.assertEqual(go_res4.returncode, 0)
        assert go_res4.args_gn is not None
        self.assertNotIn("include_clippy=true", go_res4.args_gn)
        self.assertNotIn("cxx_rbe_enable=true", go_res4.args_gn)

        # RBE-enabled flags succeed on linux-x64 and fail consistently on
        # non-x64 hosts.
        rbe_res, _ = self._assert_parity(
            [
                "core.x64",
                "--rbe-mode=cloudtop",
                "--cxx-rbe",
                "--rust-rbe",
                "--link-rbe",
                "--bazel-rbe",
                "--no-ccache",
            ]
        )
        rbe_bool_res, _ = self._assert_parity(
            [
                "core.x64",
                "--rust-rbe=true",
                "--link-rbe=TRUE",
                "--bazel-rbe=True",
            ]
        )
        if self.host.cpu == "x64":
            self.assertEqual(rbe_res.returncode, 0)
            assert rbe_res.args_gn is not None
            self.assertIn('rbe_mode="cloudtop"', rbe_res.args_gn)
            self.assertIn("cxx_rbe_enable=true", rbe_res.args_gn)
            self.assertIn("rust_rbe_enable=true", rbe_res.args_gn)
            self.assertIn("link_rbe_enable=true", rbe_res.args_gn)
            self.assertIn("enable_bazel_remote_rbe=true", rbe_res.args_gn)

            self.assertEqual(rbe_bool_res.returncode, 0)
            assert rbe_bool_res.args_gn is not None
            self.assertIn("rust_rbe_enable=true", rbe_bool_res.args_gn)
            self.assertIn("link_rbe_enable=true", rbe_bool_res.args_gn)
            self.assertIn("enable_bazel_remote_rbe=true", rbe_bool_res.args_gn)
        else:
            self.assertNotEqual(rbe_res.returncode, 0)
            self.assertIn("only supported on linux-x64", rbe_res.stderr)
            self.assertNotEqual(rbe_bool_res.returncode, 0)
            self.assertIn("only supported on linux-x64", rbe_bool_res.stderr)

    def test_dir_symlink_no_change_env_and_local_args(self) -> None:
        local = {"local/args.gn": "local_flag = true\n"}
        # Default includes local/args.gn; --dir out/default unlinks symlink.
        go_res, _ = self._assert_parity(
            ["core.x64", "--dir", "out/default"],
            checkout_files=local,
            create_out_default_symlink=True,
        )
        self.assertEqual(go_res.returncode, 0)
        self.assertFalse(go_res.out_default_is_symlink)
        assert go_res.args_gn is not None
        self.assertIn("local_flag = true", go_res.args_gn)

        # --skip-local-args + --no-change-env + global --dir.
        go_res2, _ = self._assert_parity(
            ["core.x64", "--skip-local-args", "--no-change-env"],
            global_dir="out/custom",
            checkout_files=local,
            expected_build_dir="out/custom",
        )
        self.assertEqual(go_res2.returncode, 0)
        self.assertIsNone(go_res2.selected_build_dir)
        assert go_res2.args_gn is not None
        self.assertNotIn("local_flag = true", go_res2.args_gn)
        self.assertTrue(go_res2.regen_lines[0].startswith("1\t"))

        # Absolute --dir under checkout.
        go_res3, _ = self._assert_parity(
            ["core.x64", "--dir", "{checkout_dir}/out/absdir"],
            expected_build_dir="out/absdir",
        )
        self.assertEqual(go_res3.returncode, 0)
        self.assertEqual(go_res3.selected_build_dir, "out/absdir")

    def test_fint_params_path_and_main_pb_two_pass(self) -> None:
        params = (
            "compilation_mode: COMPILATION_MODE_RELEASE\n"
            "target_arch: X64\n"
            'product: "products/core.gni"\n'
            'board: "boards/x64.gni"\n'
            "cxx_rbe_enable: true\n"
            "rust_rbe_enable: true\n"
            'gn_args: "from_params = true"\n'
        )
        go_res, _ = self._assert_parity(
            [
                "--fint-params-path",
                "params/test.textproto",
                "--dir",
                "out/repro",
                "--args",
                "extra = 1",
                "--rbe-mode=off",
            ],
            checkout_files={"params/test.textproto": params},
        )
        self.assertEqual(go_res.returncode, 0)

        # Unresolved --main-pb triggers 2-pass gn gen (pass 1 omits overrides).
        go_res2, _ = self._assert_parity(
            [
                "core.x64",
                "--main-pb",
                "my_pb",
                "--assembly-override",
                "//local:ov",
            ],
            product_bundles=[
                {
                    "name": "my_pb",
                    "label": "//products/core:my_pb(//build/toolchain/fuchsia:x64)",
                }
            ],
        )
        self.assertEqual(go_res2.returncode, 0)
        self.assertEqual(len(go_res2.pass_args_gn), 2)
        self.assertNotIn("//local:ov", go_res2.pass_args_gn[0])
        self.assertIn(
            'main_pb_label="//products/core:my_pb"', go_res2.pass_args_gn[1]
        )
        self.assertIn("//local:ov", go_res2.pass_args_gn[1])

    def test_prewarm_hit_force_miss_and_existing_build_ninja(self) -> None:
        # Hit skips regenerator and updates selected build dir.
        go_res, _ = self._assert_parity(
            ["core.x64", "--prewarm"],
            enable_prewarm_provider=True,
            prewarm_exit=0,
        )
        self.assertEqual(go_res.returncode, 0)
        self.assertEqual(go_res.regen_lines, [])
        self.assertEqual(len(go_res.prewarm_lines), 1)
        self.assertNotIn("--force", go_res.prewarm_lines[0])

        # A dir containing only a regular args.gn passes --force; exit 3 falls back.
        go_res2, _ = self._assert_parity(
            ["core.x64", "--prewarm", "--dir", "out/pw"],
            checkout_files={"out/pw/args.gn": ""},
            enable_prewarm_provider=True,
            prewarm_exit=3,
        )
        self.assertEqual(go_res2.returncode, 0)
        self.assertIn("--force", go_res2.prewarm_lines[0])
        self.assertEqual(len(go_res2.regen_lines), 1)

        # Existing build.ninja skips prewarm.
        go_res3, _ = self._assert_parity(
            ["core.x64", "--prewarm", "--dir", "out/existing"],
            checkout_files={"out/existing/build.ninja": ""},
            enable_prewarm_provider=True,
        )
        self.assertEqual(go_res3.returncode, 0)
        self.assertEqual(go_res3.prewarm_lines, [])
        self.assertEqual(len(go_res3.regen_lines), 1)

        # .fx/config/prewarm enables auto mode and skips cleanly on --ide conflict.
        go_res4, _ = self._assert_parity(
            ["core.x64", "--ide", "json"],
            checkout_files={".fx/config/prewarm": "FX_SET_PREWARM=1\n"},
            enable_prewarm_provider=True,
        )
        self.assertEqual(go_res4.returncode, 0)
        self.assertEqual(go_res4.prewarm_lines, [])
        self.assertEqual(len(go_res4.regen_lines), 1)

    def test_error_cases(self) -> None:
        cases: list[tuple[str, list[str], str | None]] = [
            ("missing positional", [], None),
            ("invalid positional", ["corex64"], None),
            ("two positionals", ["core.x64", "bringup.arm64"], None),
            ("unknown product", ["nope.x64"], None),
            ("unknown board", ["core.nope"], None),
            ("mode conflict", ["core.x64", "--release", "--debug"], None),
            ("invalid mode", ["core.x64", "--compilation-mode=bad"], None),
            ("global and local --dir", ["core.x64", "--dir", "out/b"], "out/a"),
            (
                "abs dir outside checkout",
                ["core.x64", "--dir", "/tmp/outside"],
                None,
            ),
            ("fint-params no dir", ["--fint-params-path", "a.textproto"], None),
            (
                "variant slash auto-dir",
                ["core.x64", "--variant", "asan/t"],
                None,
            ),
            ("ccache conflict", ["core.x64", "--ccache", "--no-ccache"], None),
            ("cxx-rbe + ccache", ["core.x64", "--cxx-rbe", "--ccache"], None),
            ("prewarm + ide", ["core.x64", "--prewarm", "--ide", "json"], None),
            (
                "prewarm + unresolved main-pb",
                ["core.x64", "--prewarm", "--main-pb", "foo"],
                None,
            ),
            ("unknown flag", ["core.x64", "--unknown-flag"], None),
            ("unknown flag bes", ["core.x64", "--bes=sponge"], None),
            ("unknown shorthand", ["core.x64", "-z"], None),
        ]
        for name, flags, gdir in cases:
            with self.subTest(name=name):
                go_res, _ = self._assert_parity(flags, global_dir=gdir)
                self.assertNotEqual(go_res.returncode, 0)

    def test_dev_flag_rejected_in_python(self) -> None:
        # Legacy Go fx-set accepted --dev in tools/devshell/set to recompile
        # from source; the Python built-in intentionally rejects --dev.
        py_res = self._run_one("py", ["--dev", "core.x64"])
        self.assertNotEqual(py_res.returncode, 0)
        self.assertIn("--dev", py_res.stderr)
        self.assertIsNone(py_res.args_gn)

    def test_prewarm_unexpected_files_in_python(self) -> None:
        # Python refuses to pass --force when a build dir holds unexpected files
        # without build.ninja (matching fxr/2074215): explicit --prewarm fails
        # without invoking prewarm, while auto mode skips prewarm with a note
        # and falls back to regenerator while preserving the files.
        py_explicit = self._run_one(
            "py",
            ["core.x64", "--prewarm", "--dir", "out/pw"],
            checkout_files={"out/pw/leftover": "x"},
            enable_prewarm_provider=True,
            prewarm_exit=0,
        )
        self.assertNotEqual(py_explicit.returncode, 0)
        self.assertIn("is not empty and lacks build.ninja", py_explicit.stderr)
        self.assertEqual(py_explicit.prewarm_lines, [])
        self.assertEqual(py_explicit.regen_lines, [])
        self.assertEqual(
            py_explicit.checkout_files_after.get("out/pw/leftover"), "x"
        )

        py_auto = self._run_one(
            "py",
            ["core.x64", "--dir", "out/pw"],
            checkout_files={
                ".fx/config/prewarm": "FX_SET_PREWARM=1\n",
                "out/pw/leftover": "x",
            },
            enable_prewarm_provider=True,
            prewarm_exit=0,
        )
        self.assertEqual(py_auto.returncode, 0)
        self.assertIn(
            "Note: skipping prewarm because build directory", py_auto.stderr
        )
        self.assertIn("is not empty and lacks build.ninja.", py_auto.stderr)
        self.assertEqual(py_auto.prewarm_lines, [])
        self.assertEqual(len(py_auto.regen_lines), 1)
        self.assertEqual(
            py_auto.checkout_files_after.get("out/pw/leftover"), "x"
        )


if __name__ == "__main__":
    unittest.main()
