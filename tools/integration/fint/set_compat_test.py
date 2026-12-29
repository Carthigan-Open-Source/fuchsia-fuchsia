#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Side-by-side Go `fint set` vs Python `fint_set.py` parity tests.

TODO(https://fxbug.dev/597018763): Delete this parity test once Go fint is
retired.

Executes the compiled Go `fint` binary and Python `fint_set.py` CLI inside
parallel fake checkouts with deterministic stub `gn` and `build/regenerator`
executables, verifying byte-identical `args.gn`, identical `regenerator`
arguments, identical `gn analyze` inputs, identical `PYTHONPYCACHEPREFIX`
behavior, and identical parsed `set_artifacts.json` output and schema.
"""

import json
import os
import pathlib
import stat
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Mapping, Sequence
from dataclasses import dataclass

from build.force_clean import force_clean_if_needed
from tools.integration.fint import common
from tools.integration.fint import fint_set as set_cli

_GO_FINT_REL_PATH = pathlib.Path("test_data/tools/integration/fint/fint_go")

_STUB_GN_SCRIPT = """import json
import os
import sys

config_path = os.environ["STUB_CONFIG"]
with open(config_path, encoding="utf-8") as f:
    cfg = json.load(f)

log_path = os.environ["STUB_GN_LOG"]
subcmd = sys.argv[1] if len(sys.argv) > 1 else ""
entry = {"argv": sys.argv[1:]}

if subcmd == "format":
    stdin_data = sys.stdin.read()
    entry["stdin"] = stdin_data
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(json.dumps(entry) + "\\n")
    if cfg.get("gn_format_fail"):
        sys.stdout.write(cfg.get("gn_format_stdout", "format stdout err\\n"))
        sys.stderr.write(cfg.get("gn_format_stderr", "format stderr err\\n"))
        sys.exit(1)
    # Echo stdin unchanged so tests verify byte-identical unformatted args.gn.
    sys.stdout.write(stdin_data)
    sys.exit(0)

if subcmd == "analyze":
    input_path = sys.argv[3]
    output_path = sys.argv[4]
    with open(input_path, encoding="utf-8") as f:
        entry["analyze_input"] = json.load(f)
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(json.dumps(entry) + "\\n")
    if cfg.get("gn_analyze_exit", 0) != 0:
        sys.stderr.write(cfg.get("gn_analyze_stderr", "analyze failed\\n"))
        sys.exit(cfg["gn_analyze_exit"])
    with open(output_path, "w", encoding="utf-8") as f:
        json.dump(cfg.get("gn_analyze_output", {"status": "Found dependency"}), f)
    sys.exit(0)

if subcmd == "clean":
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(json.dumps(entry) + "\\n")
    sys.exit(0)

with open(log_path, "a", encoding="utf-8") as f:
    f.write(json.dumps(entry) + "\\n")
sys.stderr.write(f"unexpected gn subcommand: {subcmd}\\n")
sys.exit(2)
"""

_STUB_REGEN_SCRIPT = """import json
import os
import sys

config_path = os.environ["STUB_CONFIG"]
with open(config_path, encoding="utf-8") as f:
    cfg = json.load(f)

log_path = os.environ["STUB_REGEN_LOG"]
entry = {
    "argv": sys.argv[1:],
    "pycache_prefix": os.environ.get("PYTHONPYCACHEPREFIX", ""),
}
with open(log_path, "a", encoding="utf-8") as f:
    f.write(json.dumps(entry) + "\\n")

if cfg.get("regen_stdout"):
    sys.stdout.write(cfg["regen_stdout"])
    sys.stdout.flush()
if cfg.get("regen_stderr"):
    sys.stderr.write(cfg["regen_stderr"])
    sys.stderr.flush()
sys.exit(cfg.get("regen_exit", 0))
"""

_STUB_PYTHON_WRAPPER = """#!/bin/sh
exec "{python}" "$@"
"""


def _write_python_tool(
    wrapper_path: pathlib.Path, script_path: pathlib.Path, script_body: str
) -> None:
    """Write a Python script + #!/bin/sh launcher (avoids Linux shebang length limits)."""
    script_path.parent.mkdir(parents=True, exist_ok=True)
    script_path.write_text(script_body, encoding="utf-8")
    _write_executable(
        wrapper_path,
        f'#!/bin/sh\nexec "{sys.executable}" -S "{script_path}" "$@"\n',
    )


def _locate_go_fint() -> pathlib.Path:
    candidates = [
        pathlib.Path.cwd() / _GO_FINT_REL_PATH,
    ]
    runfiles_dir = os.environ.get("RUNFILES_DIR")
    if runfiles_dir:
        rf = pathlib.Path(runfiles_dir)
        candidates.extend(
            [
                rf / _GO_FINT_REL_PATH,
                rf
                / "_main"
                / "tools"
                / "integration"
                / "fint"
                / "fint_go_"
                / "fint_go",
                rf / "_main" / "tools" / "integration" / "fint" / "fint_go",
            ]
        )
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate.resolve()
    raise FileNotFoundError(
        f"Could not locate Go fint binary in candidates: {candidates} (cwd={os.getcwd()})"
    )


def _write_executable(path: pathlib.Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


@dataclass
class _RunResult:
    returncode: int
    stdout: str
    stderr: str
    args_gn: str | None
    set_artifacts: dict[str, object] | None
    gn_events: list[dict[str, object]]
    regen_events: list[dict[str, object]]
    fences_file: str | None
    go_cache_entries: list[str] | None


def _normalize(obj: object, root: str) -> object:
    if isinstance(obj, str):
        return obj.replace(root, "<ROOT>")
    if isinstance(obj, list):
        return [_normalize(v, root) for v in obj]
    if isinstance(obj, dict):
        return {k: _normalize(v, root) for k, v in obj.items()}
    return obj


class FintSetCompatTest(unittest.TestCase):
    """Side-by-side Go `fint set` vs Python `fint_set.py` parity suite."""

    go_fint: pathlib.Path
    py_set_cli: pathlib.Path
    force_clean_src: pathlib.Path
    host: common.HostProperties
    python_path_env: str

    @classmethod
    def setUpClass(cls) -> None:
        cls.go_fint = _locate_go_fint()
        # Use .absolute() instead of .resolve() so Bazel runfiles symlinks are
        # not followed back into the source checkout.
        cls.py_set_cli = pathlib.Path(set_cli.__file__).absolute()
        cls.force_clean_src = pathlib.Path(
            force_clean_if_needed.__file__
        ).absolute()
        cls.host = common.HostProperties.detect_supported()
        # Preserve Bazel's stdlib/protobuf search path for child `python3 -S`.
        cls.python_path_env = os.pathsep.join(sys.path)

    def _run_one(
        self,
        impl: str,
        *,
        static_text: str | None,
        context_template: str | None,
        extra_flags: Sequence[str] = (),
        checkout_files: Mapping[str, str] | None = None,
        create_build_dir: bool = False,
        existing_fences: str | None = None,
        create_artifact_dir: bool = True,
        stub_config: Mapping[str, object] | None = None,
        extra_env: Mapping[str, str | None] | None = None,
        seed_go_cache: bool = False,
    ) -> _RunResult:
        with tempfile.TemporaryDirectory() as root_str:
            root = pathlib.Path(root_str)
            checkout = root / "checkout"
            build_dir = root / "out" / "default"
            artifact_dir = root / "artifacts"
            tmpdir = root / "tmp"
            checkout.mkdir()
            tmpdir.mkdir()
            if create_build_dir:
                build_dir.mkdir(parents=True)
                if existing_fences is not None:
                    (build_dir / ".force_clean_fences").write_text(
                        existing_fences, encoding="utf-8"
                    )
            if create_artifact_dir:
                artifact_dir.mkdir()

            if seed_go_cache:
                go_cache = tmpdir / "fuchsia_go_cache"
                go_cache.mkdir()
                (go_cache / "stale_entry").write_text("old", encoding="utf-8")

            # Install fake prebuilt gn, build/regenerator, and force_clean script.
            gn_path = checkout / self.host.gn_relative_path
            _write_python_tool(gn_path, root / "stub_gn.py", _STUB_GN_SCRIPT)
            _write_python_tool(
                checkout / "build" / "regenerator",
                root / "stub_regen.py",
                _STUB_REGEN_SCRIPT,
            )
            _write_executable(
                checkout / "scripts" / "fuchsia-vendored-python",
                _STUB_PYTHON_WRAPPER.format(python=sys.executable),
            )
            fc_dest = (
                checkout / "build" / "force_clean" / "force_clean_if_needed.py"
            )
            fc_dest.parent.mkdir(parents=True, exist_ok=True)
            fc_dest.write_text(
                self.force_clean_src.read_text(encoding="utf-8"),
                encoding="utf-8",
            )
            fc_dest.chmod(0o755)

            for rel, content in (checkout_files or {}).items():
                dest = checkout / rel
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_text(content, encoding="utf-8", newline="")

            stub_cfg_path = root / "stub_config.json"
            gn_log_path = root / "gn_events.jsonl"
            regen_log_path = root / "regen_events.jsonl"
            stub_cfg_path.write_text(
                json.dumps(dict(stub_config or {})), encoding="utf-8"
            )

            flags: list[str] = []
            if static_text is not None:
                static_path = root / "static.textproto"
                static_path.write_text(static_text, encoding="utf-8")
                flags.extend(["-static", str(static_path)])

            if context_template is not None:
                ctx_text = context_template.format(
                    checkout_dir=str(checkout),
                    build_dir=str(build_dir),
                    artifact_dir=str(artifact_dir),
                    root=str(root),
                )
                ctx_path = root / "context.textproto"
                ctx_path.write_text(ctx_text, encoding="utf-8")
                flags.extend(["-context", str(ctx_path)])

            flags.extend(extra_flags)

            if impl == "go":
                cmd = [str(self.go_fint), "set", *flags]
            else:
                cmd = [sys.executable, "-S", str(self.py_set_cli), *flags]

            env = dict(os.environ)
            env.pop("PYTHONPYCACHEPREFIX", None)
            env.pop("FUCHSIA_DIR", None)
            env["TMPDIR"] = str(tmpdir)
            env["PYTHONPATH"] = self.python_path_env
            env["STUB_CONFIG"] = str(stub_cfg_path)
            env["STUB_GN_LOG"] = str(gn_log_path)
            env["STUB_REGEN_LOG"] = str(regen_log_path)
            for k, v in (extra_env or {}).items():
                if v is None:
                    env.pop(k, None)
                else:
                    env[k] = v.format(
                        checkout_dir=str(checkout),
                        build_dir=str(build_dir),
                        root=str(root),
                    )

            proc = subprocess.run(
                cmd, env=env, capture_output=True, text=True, check=False
            )

            # Check both default build_dir and checkout/out/default (FUCHSIA_DIR fallback).
            args_gn: str | None = None
            for candidate in (
                build_dir / "args.gn",
                checkout / "out" / "default" / "args.gn",
            ):
                if candidate.is_file():
                    args_gn = candidate.read_text(encoding="utf-8").replace(
                        root_str, "<ROOT>"
                    )
                    break

            set_artifacts: dict[str, object] | None = None
            artifacts_path = artifact_dir / "set_artifacts.json"
            if artifacts_path.is_file():
                loaded = json.loads(artifacts_path.read_text(encoding="utf-8"))
                norm = _normalize(loaded, root_str)
                assert isinstance(norm, dict)
                set_artifacts = norm

            gn_events: list[dict[str, object]] = []
            if gn_log_path.is_file():
                for line in gn_log_path.read_text(
                    encoding="utf-8"
                ).splitlines():
                    ev = _normalize(json.loads(line), root_str)
                    assert isinstance(ev, dict)
                    # Redact randomized mkdtemp path for `gn analyze` input/output files.
                    argv = ev.get("argv")
                    if isinstance(argv, list) and argv[:1] == ["analyze"]:
                        ev["argv"] = [
                            argv[0],
                            argv[1],
                            "<INPUT_JSON>",
                            "<OUTPUT_JSON>",
                            *argv[4:],
                        ]
                    gn_events.append(ev)

            regen_events: list[dict[str, object]] = []
            if regen_log_path.is_file():
                for line in regen_log_path.read_text(
                    encoding="utf-8"
                ).splitlines():
                    ev = _normalize(json.loads(line), root_str)
                    assert isinstance(ev, dict)
                    regen_events.append(ev)

            fences_path = build_dir / ".force_clean_fences"
            fences_content = (
                fences_path.read_text(encoding="utf-8")
                if fences_path.is_file()
                else None
            )

            go_cache_dir = tmpdir / "fuchsia_go_cache"
            go_cache_entries = (
                sorted(p.name for p in go_cache_dir.iterdir())
                if go_cache_dir.is_dir()
                else None
            )

            return _RunResult(
                returncode=proc.returncode,
                stdout=proc.stdout,
                stderr=proc.stderr,
                args_gn=args_gn,
                set_artifacts=set_artifacts,
                gn_events=gn_events,
                regen_events=regen_events,
                fences_file=fences_content,
                go_cache_entries=go_cache_entries,
            )

    def _assert_parity(
        self,
        *,
        static_text: str | None,
        context_template: str
        | None = (
            'checkout_dir: "{checkout_dir}"\n'
            'build_dir: "{build_dir}"\n'
            'artifact_dir: "{artifact_dir}"\n'
        ),
        extra_flags: Sequence[str] = (),
        py_extra_flags: Sequence[str] | None = None,
        checkout_files: Mapping[str, str] | None = None,
        create_build_dir: bool = False,
        existing_fences: str | None = None,
        create_artifact_dir: bool = True,
        stub_config: Mapping[str, object] | None = None,
        extra_env: Mapping[str, str | None] | None = None,
        seed_go_cache: bool = False,
    ) -> tuple[_RunResult, _RunResult]:
        go_res = self._run_one(
            "go",
            static_text=static_text,
            context_template=context_template,
            extra_flags=extra_flags,
            checkout_files=checkout_files,
            create_build_dir=create_build_dir,
            existing_fences=existing_fences,
            create_artifact_dir=create_artifact_dir,
            stub_config=stub_config,
            extra_env=extra_env,
            seed_go_cache=seed_go_cache,
        )
        py_res = self._run_one(
            "py",
            static_text=static_text,
            context_template=context_template,
            extra_flags=(
                extra_flags if py_extra_flags is None else py_extra_flags
            ),
            checkout_files=checkout_files,
            create_build_dir=create_build_dir,
            existing_fences=existing_fences,
            create_artifact_dir=create_artifact_dir,
            stub_config=stub_config,
            extra_env=extra_env,
            seed_go_cache=seed_go_cache,
        )
        self.assertEqual(
            py_res.returncode,
            go_res.returncode,
            f"exit code mismatch: py={py_res.returncode} go={go_res.returncode}\n"
            f"py stderr: {py_res.stderr}\ngo stderr: {go_res.stderr}",
        )
        self.assertEqual(
            py_res.args_gn, go_res.args_gn, "args.gn byte mismatch"
        )
        self.assertEqual(
            py_res.gn_events, go_res.gn_events, "gn invocation mismatch"
        )
        self.assertEqual(
            py_res.regen_events,
            go_res.regen_events,
            "regenerator invocation mismatch",
        )
        self.assertEqual(
            py_res.fences_file,
            go_res.fences_file,
            "force_clean fences mismatch",
        )
        self.assertEqual(
            py_res.go_cache_entries,
            go_res.go_cache_entries,
            "temporary go cache contents mismatch",
        )
        self.assertEqual(
            py_res.set_artifacts,
            go_res.set_artifacts,
            "set_artifacts.json mismatch",
        )

        return go_res, py_res

    def test_minimal_and_all_compilation_modes_and_arches(self) -> None:
        cases = [
            ("COMPILATION_MODE_DEBUG", "X64", ""),
            ("COMPILATION_MODE_RELEASE", "ARM64", ""),
            ("COMPILATION_MODE_BALANCED", "RISCV64", ""),
            ("COMPILATION_MODE_SANITIZER", "X64", "boards/x64.gni"),
            # ARCH_UNSPECIFIED allowed when board is set; metadata.target_arch is "arch_unspecified".
            ("COMPILATION_MODE_DEBUG", "ARCH_UNSPECIFIED", "boards/x64.gni"),
        ]
        for mode, arch, board in cases:
            with self.subTest(mode=mode, arch=arch, board=board):
                static = (
                    f"compilation_mode: {mode}\n"
                    f"target_arch: {arch}\n"
                    + (f'board: "{board}"\n' if board else "")
                )
                go_res, _ = self._assert_parity(static_text=static)
                self.assertEqual(go_res.returncode, 0)
                assert go_res.set_artifacts is not None
                if arch == "ARCH_UNSPECIFIED":
                    meta = go_res.set_artifacts["metadata"]
                    assert isinstance(meta, dict)
                    self.assertEqual(meta["target_arch"], "arch_unspecified")

    def test_full_static_and_context_fields_and_escaping(self) -> None:
        from google.protobuf import text_format
        from tools.integration.fint.proto import (
            context_pb2,
            set_artifacts_pb2,
            static_pb2,
        )

        # Populates every Static field except skip_if_unaffected (exercised by
        # test_should_build_variants) and every Context field, including fields
        # only consumed by `fint build`, so Go-vs-Python parity fails loudly
        # whenever a new field is added to static.proto or context.proto.
        static = r"""
compilation_mode: COMPILATION_MODE_BALANCED
target_arch: ARM64
product: "products/core.gni"
board: "boards/arm64.gni"
main_pb_label: "//products/core:product_bundle"
gn_args: "import(\"//custom/first.gni\")"
gn_args: "import(\"//a/earlier.gni\")"
gn_args: "foo = \"bar\""
gn_args: "alpha = true"
gn_args: "target_labels += [\"//extra:target\"]"
gn_args: "custom_list += [\"//extra:item\"]"
target_labels: "//t:1"
target_labels: "//t:2"
universe_packages: "//u:1"
hermetic_test_packages: "//ht:1"
test_packages: "//tp:1"
e2e_test_labels: "//e2e:1"
developer_test_labels: "//dev:1"
host_labels: "//h:1"
host_test_labels: "//htest:1"
build_only_labels: "//bo:1"
variants: "thinlto"
variants: "{variant=\"asan-fuzzer\" target_type=[\"fuzzed_executable\"]}"
variants: "special\\slash\"quote$dollar${interp}"
rust_rbe_enable: true
cxx_rbe_enable: true
link_rbe_enable: true
bazel_rbe_enable: true
disable_xattr_for_rbe: true
export_rust_project: true
ide_files: "json"
ide_files: "vs"
json_ide_scripts: "//scripts/a.py"
json_ide_scripts: "//scripts/b.py"
build_event_service: "resultstore_infra"
build_event_service_ninja: "sponge_infra"
test_durations_file: "durations/builder.json"
default_test_durations_file: "durations/default.json"
experiments: "use_test_pilot"
experiments: "use_test_pilot:100"
experiments: "use_test_pilot:0"
use_temporary_go_cache: true
ninja_targets: "default"
ninja_args: "-d"
ninja_args: "explain"
tools: "zbi"
include_prebuilt_binary_manifests: true
include_generated_sources: true
incremental: true
include_default_ninja_target: true
include_lint_targets: ALL_LINT_TARGETS
"""
        context = r"""
checkout_dir: "{checkout_dir}/"
build_dir: "{build_dir}"
artifact_dir: "{artifact_dir}/"
sdk_id: "sdk-123$45\\6\"7"
release_version: "2026.12.14"
clang_toolchain_dir: "/opt/clang/"
gcc_toolchain_dir: "/opt/gcc"
rust_toolchain_dir: "/opt/rust/"
rust_bindgen_dir: "/opt/rust-bindgen/"
crubit_dir: "/opt/crubit/"
pgo_profile_path: "/opt/pgo/prof.data/"
collect_coverage: true
job_count: 16
skip_ninja_noop_check: true
changed_files {{ path: "src/foo.cc" }}
changed_files {{ path: "tools/templates/${{variant_snake_case}}/BUILD.gn.template" }}
changed_files {{ path: "src/a\"b\\c$d.rs" }}
"""
        parsed_static = text_format.Parse(static, static_pb2.Static())
        populated_static = {f.name for f, _ in parsed_static.ListFields()}
        static_desc = static_pb2.DESCRIPTOR.message_types_by_name["Static"]
        expected_static = {f.name for f in static_desc.fields} - {
            "skip_if_unaffected"
        }
        self.assertEqual(
            populated_static,
            expected_static,
            "Every Static proto field (except skip_if_unaffected, tested in "
            "test_should_build_variants) must be populated here so Go-vs-Python "
            "fint set parity stays complete.",
        )

        parsed_context = text_format.Parse(
            context.format(
                checkout_dir="/checkout",
                build_dir="/build",
                artifact_dir="/artifacts",
            ),
            context_pb2.Context(),
        )
        populated_context = {f.name for f, _ in parsed_context.ListFields()}
        context_desc = context_pb2.DESCRIPTOR.message_types_by_name["Context"]
        expected_context = {f.name for f in context_desc.fields}
        self.assertEqual(
            populated_context,
            expected_context,
            "Every Context proto field must be populated here so Go-vs-Python "
            "fint set parity stays complete.",
        )

        go_res, _ = self._assert_parity(
            static_text=static,
            context_template=context,
            checkout_files={"durations/builder.json": "[]"},
            seed_go_cache=True,
        )
        self.assertEqual(go_res.returncode, 0)
        assert go_res.args_gn is not None
        self.assertIn('rust_bindgen_prefix="/opt/rust-bindgen"', go_res.args_gn)
        self.assertIn('crubit_prefix="/opt/crubit"', go_res.args_gn)
        assert go_res.set_artifacts is not None
        artifacts_desc = set_artifacts_pb2.DESCRIPTOR.message_types_by_name[
            "SetArtifacts"
        ]
        self.assertEqual(
            set(go_res.set_artifacts.keys()),
            {f.name for f in artifacts_desc.fields},
        )
        self.assertEqual(go_res.go_cache_entries, [])

    def test_rbe_combinations_and_missing_test_durations(self) -> None:
        cases = [
            (
                "bazel_rbe_only",
                "compilation_mode: COMPILATION_MODE_RELEASE\ntarget_arch: X64\n"
                "bazel_rbe_enable: true\n"
                'test_durations_file: "durations/missing.json"\n'
                'default_test_durations_file: "durations/default.json"\n'
                'build_event_service: "other_bes"\n',
                False,
            ),
            (
                "link_rbe_only",
                "compilation_mode: COMPILATION_MODE_DEBUG\ntarget_arch: X64\n"
                "link_rbe_enable: true\n"
                'test_durations_file: "durations/missing.json"\n',
                True,
            ),
        ]
        for name, static, want_rbe in cases:
            with self.subTest(name=name):
                go_res, _ = self._assert_parity(static_text=static)
                self.assertEqual(go_res.returncode, 0)
                assert go_res.set_artifacts is not None
                self.assertEqual(go_res.set_artifacts["enable_rbe"], want_rbe)

    def test_skip_local_args(self) -> None:
        static = "compilation_mode: COMPILATION_MODE_DEBUG\ntarget_arch: X64\n"
        local = {"local/args.gn": 'my_local_arg = "hello"\n'}
        flag_cases: list[tuple[list[str], list[str], bool]] = [
            ([], [], False),
            (["-skip-local-args=true"], ["--skip-local-args"], False),
            (["-skip-local-args=false"], ["--no-skip-local-args"], True),
        ]
        for go_flags, py_flags, expect_local in flag_cases:
            with self.subTest(go_flags=go_flags, py_flags=py_flags):
                go_res, _ = self._assert_parity(
                    static_text=static,
                    extra_flags=go_flags,
                    py_extra_flags=py_flags,
                    checkout_files=local,
                )
                assert go_res.args_gn is not None
                self.assertEqual("my_local_arg" in go_res.args_gn, expect_local)

        # Missing local/args.gn when local args are enabled.
        self._assert_parity(
            static_text=static,
            extra_flags=["-skip-local-args=false"],
            py_extra_flags=["--no-skip-local-args"],
        )

    def test_gn_format_failure_fallback(self) -> None:
        static = "compilation_mode: COMPILATION_MODE_DEBUG\ntarget_arch: X64\n"
        go_res, _ = self._assert_parity(
            static_text=static,
            stub_config={
                "gn_format_fail": True,
                "gn_format_stdout": "ERROR at line 1: syntax\n",
                "gn_format_stderr": "extra stderr\n",
            },
        )
        self.assertEqual(go_res.returncode, 0)
        assert go_res.args_gn is not None
        self.assertIn('compilation_mode="debug"', go_res.args_gn)

    def test_should_build_variants(self) -> None:
        static = (
            "compilation_mode: COMPILATION_MODE_DEBUG\n"
            "target_arch: X64\n"
            "skip_if_unaffected: true\n"
        )
        cases = [
            ("no_dep", ["src/a.cc"], {"status": "No dependency"}, 0, True),
            (
                "found_dep",
                ["src/a.cc"],
                {"status": "Found dependency"},
                0,
                False,
            ),
            (
                "found_all",
                ["src/a.cc"],
                {"status": "Found dependency (all)"},
                0,
                False,
            ),
            ("owners", ["src/OWNERS"], {"status": "No dependency"}, 0, True),
            (
                "third_party_skipped",
                ["third_party/foo/a.go"],
                {"status": "No dependency"},
                0,
                False,
            ),
            (
                "unsupported_ext_skipped",
                ["src/foo.bin"],
                {"status": "No dependency"},
                0,
                False,
            ),
            (
                "analyze_error",
                ["src/a.cc"],
                {"error": "boom"},
                1,
                False,
            ),
        ]
        for name, files, analyze_out, want_rc, want_skip in cases:
            with self.subTest(name=name):
                changed = "".join(
                    f'changed_files {{{{ path: "{p}" }}}}\n' for p in files
                )
                ctx = (
                    'checkout_dir: "{checkout_dir}"\n'
                    'build_dir: "{build_dir}"\n'
                    'artifact_dir: "{artifact_dir}"\n' + changed
                )
                go_res, _ = self._assert_parity(
                    static_text=static,
                    context_template=ctx,
                    stub_config={"gn_analyze_output": analyze_out},
                )
                self.assertEqual(go_res.returncode, want_rc)
                assert go_res.set_artifacts is not None
                self.assertEqual(go_res.set_artifacts["skip_build"], want_skip)

    def test_regenerator_failure_summary(self) -> None:
        static = "compilation_mode: COMPILATION_MODE_DEBUG\ntarget_arch: X64\n"
        # Both stdout and stderr captured as stdout + stderr.
        go_res, _ = self._assert_parity(
            static_text=static,
            stub_config={
                "regen_stdout": "gn stdout error\n",
                "regen_stderr": "regen stderr error\n",
                "regen_exit": 1,
            },
        )
        self.assertEqual(go_res.returncode, 1)
        assert go_res.set_artifacts is not None
        self.assertEqual(
            go_res.set_artifacts["failure_summary"],
            "gn stdout error\nregen stderr error\n",
        )

        # Empty output falls back to error text.
        go_res2, _ = self._assert_parity(
            static_text=static,
            stub_config={"regen_exit": 1},
        )
        self.assertEqual(go_res2.returncode, 1)
        assert go_res2.set_artifacts is not None
        self.assertIn(
            "exit status 1", str(go_res2.set_artifacts["failure_summary"])
        )

    def test_pycache_prefix_and_fuchsia_dir_fallback(self) -> None:
        static = "compilation_mode: COMPILATION_MODE_DEBUG\ntarget_arch: X64\n"
        # Custom PYTHONPYCACHEPREFIX is preserved.
        go_res, _ = self._assert_parity(
            static_text=static,
            extra_env={"PYTHONPYCACHEPREFIX": "{root}/custom_pycache"},
        )
        self.assertEqual(
            go_res.regen_events[0]["pycache_prefix"], "<ROOT>/custom_pycache"
        )

        # -context omitted falls back to $FUCHSIA_DIR.
        go_res2, _ = self._assert_parity(
            static_text=static,
            context_template=None,
            extra_env={"FUCHSIA_DIR": "{checkout_dir}"},
        )
        self.assertEqual(go_res2.returncode, 0)

        # -context omitted without $FUCHSIA_DIR fails.
        go_res3, _ = self._assert_parity(
            static_text=static,
            context_template=None,
        )
        self.assertEqual(go_res3.returncode, 1)

    def test_force_clean_existing_build_dir(self) -> None:
        static = "compilation_mode: COMPILATION_MODE_DEBUG\ntarget_arch: X64\n"
        # First run records fences without calling `gn clean`.
        go_res, _ = self._assert_parity(
            static_text=static,
            create_build_dir=True,
            checkout_files={"build/force_clean/build_fences.txt": "fence-a\n"},
        )
        self.assertEqual(go_res.returncode, 0)
        self.assertEqual(go_res.fences_file, "fence-a\n")

        # Changed fences trigger `gn clean` before `gn format`.
        go_res2, _ = self._assert_parity(
            static_text=static,
            create_build_dir=True,
            existing_fences="fence-old\n",
            checkout_files={
                "build/force_clean/build_fences.txt": "fence-new\n"
            },
        )
        self.assertEqual(go_res2.returncode, 0)
        self.assertEqual(
            go_res2.gn_events[0]["argv"], ["clean", "<ROOT>/out/default"]
        )
        self.assertEqual(go_res2.fences_file, "fence-new\n")

    def test_error_cases_and_nil_artifacts_schema(self) -> None:
        cases = [
            ("missing_compilation_mode", "target_arch: X64\n", 1),
            (
                "missing_board_and_arch",
                "compilation_mode: COMPILATION_MODE_DEBUG\n",
                1,
            ),
            (
                "invalid_experiment",
                'compilation_mode: COMPILATION_MODE_DEBUG\ntarget_arch: X64\nexperiments: "bogus"\n',
                1,
            ),
            ("invalid_textproto", "this is not valid textproto ::::", 1),
            ("missing_static_flag", None, 2),
        ]
        for name, static_text, want_rc in cases:
            with self.subTest(name=name):
                go_res, _ = self._assert_parity(static_text=static_text)
                self.assertEqual(go_res.returncode, want_rc)

        valid_static = (
            "compilation_mode: COMPILATION_MODE_DEBUG\ntarget_arch: X64\n"
        )
        context_cases = [
            (
                "empty_build_dir",
                'checkout_dir: "{checkout_dir}"\nartifact_dir: "{artifact_dir}"\n',
                False,
                "build_dir must be set",
            ),
            (
                "empty_checkout_dir_existing_build_dir",
                'build_dir: "{build_dir}"\nartifact_dir: "{artifact_dir}"\n',
                True,
                "checkout_dir must be set",
            ),
        ]
        for name, ctx_template, create_build_dir, want_py_err in context_cases:
            with self.subTest(name=name):
                go_res, py_res = self._assert_parity(
                    static_text=valid_static,
                    context_template=ctx_template,
                    create_build_dir=create_build_dir,
                )
                self.assertEqual(go_res.returncode, 1)
                self.assertIn(want_py_err, py_res.stderr)


if __name__ == "__main__":
    unittest.main()
