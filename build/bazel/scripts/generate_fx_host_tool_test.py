#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import hashlib
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Mapping, Sequence
from contextlib import redirect_stderr
from io import StringIO
from pathlib import Path

# Ensure repository root is on sys.path when running standalone.
_REPO_ROOT = Path(__file__).resolve().parents[3]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from build.bazel.scripts import generate_fx_host_tool  # noqa: E402

_FAKE_PYTHON_REPO_NAME = "compact_prebuilt_python"
_FAKE_PYTHON_VERSION = "3.14"

_FAKE_COMPACT_PYTHON_REAL = (
    "#!/bin/bash\n"
    "set -euo pipefail\n"
    'flags=""\n'
    'while [[ $# -gt 0 && "$1" == -* ]]; do\n'
    '  flags="${flags}${flags:+ }$1"\n'
    "  shift\n"
    "done\n"
    'script="$1"\n'
    "shift\n"
    'if [[ "${script}" == */my_py_bin ]]; then\n'
    '  if [[ -n "${PYTHONHOME+x}" ]]; then\n'
    '    echo "ERROR: stage1 saw PYTHONHOME=${PYTHONHOME}" >&2\n'
    "    exit 11\n"
    "  fi\n"
    '  venv_dir="$(mktemp -d)"\n'
    '  mkdir -p "${venv_dir}/bin"\n'
    '  ln -s "${RUNFILES_DIR}/compact_prebuilt_python/python3" "${venv_dir}/bin/python3"\n'
    "  export PYTHONSAFEPATH=1\n"
    '  exec "${venv_dir}/bin/python3" "${RUNFILES_DIR}/_main/pkg/stage2.py" "$@"\n'
    "fi\n"
    'echo "flags=${flags}"\n'
    'echo "script=$(basename "${script}")"\n'
    'echo "PYTHONHOME=${PYTHONHOME-<UNSET>}"\n'
    'echo "PYTHONPATH=${PYTHONPATH-<UNSET>}"\n'
    'echo "PYTHONSAFEPATH=${PYTHONSAFEPATH-<UNSET>}"\n'
    'echo "_FX_UNSET_PYTHONSAFEPATH=${_FX_UNSET_PYTHONSAFEPATH-<UNSET>}"\n'
    'echo "args=$*"\n'
)


def _stage_fake_compact_python_repo(
    execroot: Path,
) -> tuple[Path, Sequence[tuple[str, Path]]]:
    external_repo = execroot / "external" / _FAKE_PYTHON_REPO_NAME
    external_repo.mkdir(parents=True, exist_ok=True)

    prebuilt_real = (
        execroot
        / "prebuilt"
        / "third_party"
        / "python3"
        / "linux-x64"
        / "bin"
        / f"python{_FAKE_PYTHON_VERSION}"
    )
    prebuilt_real.parent.mkdir(parents=True, exist_ok=True)
    prebuilt_real.write_text(_FAKE_COMPACT_PYTHON_REAL, encoding="utf-8")
    prebuilt_real.chmod(0o755)

    py_real_link = external_repo / f"python{_FAKE_PYTHON_VERSION}-real"
    py_real_link.symlink_to(prebuilt_real)

    lib_zip = external_repo / f"lib_python{_FAKE_PYTHON_VERSION}.zip"
    lib_zip.write_bytes(b"PK\x05\x06" + b"\x00" * 18)

    dynload_so = (
        external_repo
        / "lib"
        / f"python{_FAKE_PYTHON_VERSION}"
        / "lib-dynload"
        / "_m.so"
    )
    dynload_so.parent.mkdir(parents=True, exist_ok=True)
    dynload_so.write_bytes(b"\x7fELF")

    orig_wrapper = external_repo / "python3"
    orig_wrapper.write_text(
        "#!/bin/bash\n"
        "# ORIGINAL WRAPPER\n"
        'PYTHONHOME="/broken" PYTHONPATH="/broken/lib.zip" exec true "$@"\n',
        encoding="utf-8",
    )
    orig_wrapper.chmod(0o755)

    manifest_entries = (
        (f"{_FAKE_PYTHON_REPO_NAME}/python3", orig_wrapper),
        (
            f"{_FAKE_PYTHON_REPO_NAME}/python{_FAKE_PYTHON_VERSION}-real",
            py_real_link,
        ),
        (
            f"{_FAKE_PYTHON_REPO_NAME}/lib_python{_FAKE_PYTHON_VERSION}.zip",
            lib_zip,
        ),
        (
            f"{_FAKE_PYTHON_REPO_NAME}/lib/python{_FAKE_PYTHON_VERSION}/lib-dynload/_m.so",
            dynload_so,
        ),
    )
    return external_repo, manifest_entries


def _generate_compact_python_tool(
    execroot: Path,
    *,
    entry_body: str,
    entry_name: str = "my_py_bin",
    extra_manifest_entries: Sequence[tuple[str, Path]] = (),
    runtime_tools: Mapping[str, Path] | None = None,
) -> tuple[int, Path, Path, Path]:
    bin_dir = execroot / "bazel-out" / "k8-opt" / "bin" / "pkg"
    bin_dir.mkdir(parents=True, exist_ok=True)

    external_repo, py_entries = _stage_fake_compact_python_repo(execroot)

    entry_point = bin_dir / entry_name
    entry_point.write_text(entry_body, encoding="utf-8")
    entry_point.chmod(0o755)

    manifest_file = bin_dir / f"{entry_name}.runfiles_manifest"
    all_entries = (*py_entries, *extra_manifest_entries)
    manifest_file.write_text(
        "\n".join(f"{rloc} {target}" for rloc, target in all_entries) + "\n",
        encoding="utf-8",
    )

    out_launcher = bin_dir / "my-py-tool"
    out_runtime = bin_dir / "my-py-tool.runtime_dir"
    rc = generate_fx_host_tool.generate_fx_host_tool(
        entry_point=entry_point.relative_to(execroot),
        entry_runfiles_manifest=manifest_file.relative_to(execroot),
        output_launcher=out_launcher,
        output_runtime_dir=out_runtime,
        bazel_execroot=execroot,
        data_runfiles=(),
        runtime_tools=runtime_tools if runtime_tools is not None else {},
    )
    return rc, external_repo, out_launcher, out_runtime


class GenerateFxHostToolTest(unittest.TestCase):
    def test_relocated_tool_preserves_cwd_runfiles_and_runtime_tools(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            data_file = execroot / "pkg" / "greeting.txt"
            data_file.parent.mkdir(parents=True)
            data_file.write_text("hello from runfiles")

            repo_mapping = bin_dir / "my_tool_bin.repo_mapping"
            repo_mapping.write_text(",main,_main\n")

            helper_tool = execroot / "prebuilt_out" / "custom-helper"
            helper_tool.parent.mkdir(parents=True)
            helper_tool.write_text("#!/bin/bash\necho helper-ok\n")
            helper_tool.chmod(0o755)

            entry_point = bin_dir / "my_tool_bin"
            entry_point.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                'echo "cwd=${PWD}"\n'
                'echo "data=$(cat "${RUNFILES_DIR}/_main/pkg/greeting.txt")"\n'
                'echo "helper=$(custom-helper)"\n'
                'echo "args=$*"\n'
            )
            entry_point.chmod(0o755)

            manifest_file = bin_dir / "my_tool_bin.runfiles_manifest"
            manifest_file.write_text(
                f"_main/__init__.py \n"
                f"_main/pkg/greeting.txt pkg/greeting.txt\n"
                f"_repo_mapping {repo_mapping}\n"
            )

            bazel_out_launcher = bin_dir / "my-tool"
            bazel_out_runtime = bin_dir / "my-tool.runtime_dir"

            rc = generate_fx_host_tool.generate_fx_host_tool(
                entry_point=entry_point.relative_to(execroot),
                entry_runfiles_manifest=manifest_file.relative_to(execroot),
                output_launcher=bazel_out_launcher,
                output_runtime_dir=bazel_out_runtime,
                bazel_execroot=execroot,
                data_runfiles=[],
                runtime_tools={
                    "custom-helper": helper_tool.relative_to(execroot)
                },
            )
            self.assertEqual(rc, 0)

            # Simulate `fx` copying the built tool + runtime_dir into out/default/host-tools.
            host_tools_dir = tmp_path / "out" / "default" / "host-tools"
            host_tools_dir.mkdir(parents=True)
            shutil.copy2(bazel_out_launcher, host_tools_dir / "my-tool")
            shutil.copytree(
                bazel_out_runtime,
                host_tools_dir / "my-tool.runtime_dir",
                symlinks=True,
            )

            launcher_text = (host_tools_dir / "my-tool").read_text()
            self.assertIn(
                'export FX_RUNTIME_TOOLS_DIR="${_FX_RUNTIME_DIR}/.bin"',
                launcher_text,
            )

            caller_cwd = tmp_path / "caller_workdir"
            caller_cwd.mkdir()

            proc = subprocess.run(
                [str(host_tools_dir / "my-tool"), "--flag", "val"],
                cwd=caller_cwd,
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=True,
            )
            lines = proc.stdout.strip().splitlines()
            self.assertEqual(
                lines,
                [
                    f"cwd={caller_cwd.resolve()}",
                    "data=hello from runfiles",
                    "helper=helper-ok",
                    "args=--flag val",
                ],
            )
            # Empty __init__.py entry must also be materialized in relocated runfiles.
            self.assertTrue(
                (
                    host_tools_dir
                    / "my-tool.runtime_dir"
                    / "my_tool_bin.runfiles"
                    / "_main"
                    / "__init__.py"
                ).is_file()
            )

    def test_single_file_executable_without_runfiles_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            entry_point = bin_dir / "plain_tool"
            entry_point.write_text('#!/bin/bash\necho "plain:$1:${PWD}"\n')
            entry_point.chmod(0o755)

            out_launcher = bin_dir / "plain-tool"
            out_runtime = bin_dir / "plain-tool.runtime_dir"

            rc = generate_fx_host_tool.generate_fx_host_tool(
                entry_point=entry_point.relative_to(execroot),
                entry_runfiles_manifest=None,
                output_launcher=out_launcher,
                output_runtime_dir=out_runtime,
                bazel_execroot=execroot,
                data_runfiles=[],
                runtime_tools={},
            )
            self.assertEqual(rc, 0)

            host_tools_dir = tmp_path / "host-tools"
            host_tools_dir.mkdir()
            shutil.copy2(out_launcher, host_tools_dir / "plain-tool")
            shutil.copytree(
                out_runtime,
                host_tools_dir / "plain-tool.runtime_dir",
                symlinks=True,
            )

            caller_cwd = tmp_path / "sub_cwd"
            caller_cwd.mkdir()
            proc = subprocess.run(
                [str(host_tools_dir / "plain-tool"), "ok"],
                cwd=caller_cwd,
                env={"PATH": os.environ.get("PATH", "/usr/bin:/bin")},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(
                proc.stdout.strip(), f"plain:ok:{caller_cwd.resolve()}"
            )
            # Compiled/generated entry points inside bazel-out remain regular files, not symlinks.
            self.assertFalse((out_runtime / "plain_tool").is_symlink())

    def test_in_tree_source_files_staged_for_isolated_swarming_relocation(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            build_bot_fuchsia_dir = tmp_path / "cache" / "incremental"
            build_bot_out = build_bot_fuchsia_dir / "out" / "not-default"
            execroot = (
                build_bot_out
                / "gen"
                / "build"
                / "bazel"
                / "output_base"
                / "execroot"
                / "_main"
            )
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            in_tree_src = (
                build_bot_fuchsia_dir
                / "tools"
                / "devshell"
                / "host_tools"
                / "foo"
                / "foo.sh"
            )
            in_tree_src.parent.mkdir(parents=True)
            in_tree_src.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                'cat "${RUNFILES_DIR}/_main/tools/devshell/host_tools/foo/helper.txt"\n'
            )
            in_tree_src.chmod(0o755)

            in_tree_helper = in_tree_src.parent / "helper.txt"
            in_tree_helper.write_text("swarming-isolated-ok\n")

            (execroot / "tools" / "devshell" / "host_tools" / "foo").mkdir(
                parents=True
            )
            (
                execroot
                / "tools"
                / "devshell"
                / "host_tools"
                / "foo"
                / "foo.sh"
            ).symlink_to(in_tree_src)
            (
                execroot
                / "tools"
                / "devshell"
                / "host_tools"
                / "foo"
                / "helper.txt"
            ).symlink_to(in_tree_helper)

            out_launcher = bin_dir / "foo"
            out_runtime = bin_dir / "foo.runtime_dir"

            rc = generate_fx_host_tool.generate_fx_host_tool(
                entry_point=Path("tools/devshell/host_tools/foo/foo.sh"),
                entry_runfiles_manifest=None,
                output_launcher=out_launcher,
                output_runtime_dir=out_runtime,
                bazel_execroot=execroot,
                data_runfiles=["tools/devshell/host_tools/foo/helper.txt"],
                runtime_tools={},
                fuchsia_dir=build_bot_fuchsia_dir,
            )
            self.assertEqual(rc, 0)
            self.assertFalse((out_runtime / "foo.sh").is_symlink())
            self.assertFalse(
                (
                    out_runtime
                    / "foo.sh.runfiles"
                    / "_main"
                    / "tools"
                    / "devshell"
                    / "host_tools"
                    / "foo"
                    / "helper.txt"
                ).is_symlink()
            )

            # Simulate Swarming CAS unpacking `out/not-default` at `/b/s/w/ir/out/not-default`
            # on a clean test bot where `cache/incremental` does not exist.
            swarming_root = tmp_path / "swarming_ir"
            swarming_out = swarming_root / "out" / "not-default"
            swarming_out.parent.mkdir(parents=True)
            shutil.move(str(build_bot_out), str(swarming_out))
            shutil.rmtree(build_bot_fuchsia_dir)

            swarming_launcher = (
                swarming_out
                / "gen"
                / "build"
                / "bazel"
                / "output_base"
                / "execroot"
                / "_main"
                / "bazel-out"
                / "k8-fastbuild"
                / "bin"
                / "pkg"
                / "foo"
            )
            proc = subprocess.run(
                [str(swarming_launcher)],
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(proc.stdout.strip(), "swarming-isolated-ok")

    def test_always_build_flag_writes_marker_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            entry_point = bin_dir / "compiled_bin"
            entry_point.write_text("#!/bin/bash\nexit 0\n")
            entry_point.chmod(0o755)

            no_marker_runtime = bin_dir / "no-marker.runtime_dir"
            rc1 = generate_fx_host_tool.main(
                [
                    f"--entry-point={entry_point.relative_to(execroot)}",
                    f"--output-launcher={bin_dir / 'no-marker'}",
                    f"--output-runtime-dir={no_marker_runtime}",
                    f"--bazel-execroot={execroot}",
                ]
            )
            self.assertEqual(rc1, 0)
            self.assertFalse((no_marker_runtime / ".always_build").exists())

            marker_runtime = bin_dir / "with-marker.runtime_dir"
            rc2 = generate_fx_host_tool.main(
                [
                    f"--entry-point={entry_point.relative_to(execroot)}",
                    f"--output-launcher={bin_dir / 'with-marker'}",
                    f"--output-runtime-dir={marker_runtime}",
                    f"--bazel-execroot={execroot}",
                    "--always-build",
                ]
            )
            self.assertEqual(rc2, 0)
            self.assertTrue((marker_runtime / ".always_build").is_file())

    def test_runtime_fx_tool_composition_survives_relocation_and_source_deletion(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            child_bin_dir = (
                execroot / "bazel-out" / "k8-fastbuild" / "bin" / "child_pkg"
            )
            parent_bin_dir = (
                execroot / "bazel-out" / "k8-fastbuild" / "bin" / "parent_pkg"
            )
            child_bin_dir.mkdir(parents=True)
            parent_bin_dir.mkdir(parents=True)

            inner_helper = execroot / "prebuilt_out" / "inner-cipd-bin"
            inner_helper.parent.mkdir(parents=True)
            inner_helper.write_text("#!/bin/bash\necho inner-cipd-ok\n")
            inner_helper.chmod(0o755)

            child_data = execroot / "child_pkg" / "config.txt"
            child_data.parent.mkdir(parents=True)
            child_data.write_text("child-runfile-ok")

            child_entry = child_bin_dir / "child_entry_bin"
            child_entry.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                'echo "child_fx_tools_dir_has_inner=$([[ -x "${FX_RUNTIME_TOOLS_DIR}/inner-cipd-bin" ]] && echo yes || echo no)"\n'
                'echo "child_helper=$(inner-cipd-bin)"\n'
                'echo "child_data=$(cat "${RUNFILES_DIR}/_main/child_pkg/config.txt")"\n'
                'echo "child_args=$*"\n'
            )
            child_entry.chmod(0o755)

            child_launcher = child_bin_dir / "child-tool"
            child_runtime = child_bin_dir / "child-tool.runtime_dir"
            rc_child = generate_fx_host_tool.main(
                [
                    f"--entry-point={child_entry.relative_to(execroot)}",
                    f"--output-launcher={child_launcher}",
                    f"--output-runtime-dir={child_runtime}",
                    f"--bazel-execroot={execroot}",
                    "--data-runfile=child_pkg/config.txt",
                    f"--runtime-tool=inner-cipd-bin={inner_helper.relative_to(execroot)}",
                ]
            )
            self.assertEqual(rc_child, 0)

            parent_entry = (
                execroot / "tools" / "parent_pkg" / "parent_script.sh"
            )
            parent_entry.parent.mkdir(parents=True)
            parent_entry.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                'echo "fx_tools_dir_has_child=$([[ -x "${FX_RUNTIME_TOOLS_DIR}/child-tool" ]] && echo yes || echo no)"\n'
                'child-tool "$@"\n'
            )
            parent_entry.chmod(0o755)

            parent_launcher = parent_bin_dir / "parent-tool"
            parent_runtime = parent_bin_dir / "parent-tool.runtime_dir"
            rc_parent = generate_fx_host_tool.main(
                [
                    f"--entry-point={parent_entry.relative_to(execroot)}",
                    f"--output-launcher={parent_launcher}",
                    f"--output-runtime-dir={parent_runtime}",
                    f"--bazel-execroot={execroot}",
                    (
                        "--runtime-fx-tool=child-tool="
                        f"{child_launcher.relative_to(execroot)}:"
                        f"{child_runtime.relative_to(execroot)}"
                    ),
                ]
            )
            self.assertEqual(rc_parent, 0)

            staged_child_launcher = parent_runtime / ".bin" / "child-tool"
            staged_child_runtime = (
                parent_runtime / ".bin" / "child-tool.runtime_dir"
            )
            self.assertTrue(staged_child_launcher.is_file())
            self.assertFalse(staged_child_launcher.is_symlink())
            self.assertTrue(os.access(staged_child_launcher, os.X_OK))
            self.assertTrue(staged_child_runtime.is_dir())
            self.assertFalse(staged_child_runtime.is_symlink())

            # Relocate parent-tool to host-tools/ and DELETE child_bin_dir completely.
            host_tools_dir = tmp_path / "host-tools"
            host_tools_dir.mkdir()
            shutil.copy2(parent_launcher, host_tools_dir / "parent-tool")
            shutil.copytree(
                parent_runtime,
                host_tools_dir / "parent-tool.runtime_dir",
                symlinks=True,
            )
            shutil.rmtree(child_bin_dir)

            proc = subprocess.run(
                [str(host_tools_dir / "parent-tool"), "--via-parent"],
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(
                proc.stdout.strip().splitlines(),
                [
                    "fx_tools_dir_has_child=yes",
                    "child_fx_tools_dir_has_inner=yes",
                    "child_helper=inner-cipd-ok",
                    "child_data=child-runfile-ok",
                    "child_args=--via-parent",
                ],
            )

    def test_directory_runtime_tool_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            clang_tree = (
                execroot
                / "bazel-out"
                / "k8-fastbuild"
                / "bin"
                / "cipd"
                / "prebuilt"
                / "third_party"
                / "clang"
                / "linux-x64"
            )
            (clang_tree / "bin").mkdir(parents=True)
            clang_exe = clang_tree / "bin" / "clang"
            clang_exe.write_text("#!/bin/bash\necho clang-from-pkg-root\n")
            clang_exe.chmod(0o755)

            entry_point = bin_dir / "wrapper.sh"
            entry_point.write_text('#!/bin/bash\nexec clang "$@"\n')
            entry_point.chmod(0o755)

            out_launcher = bin_dir / "llvm-wrap"
            out_runtime = bin_dir / "llvm-wrap.runtime_dir"

            rc = generate_fx_host_tool.generate_fx_host_tool(
                entry_point=entry_point.relative_to(execroot),
                entry_runfiles_manifest=None,
                output_launcher=out_launcher,
                output_runtime_dir=out_runtime,
                bazel_execroot=execroot,
                data_runfiles=[],
                runtime_tools={
                    "linux-x64": clang_tree.relative_to(execroot),
                },
            )
            self.assertEqual(rc, 1)

    def test_generated_data_runfiles_map_short_path_to_bazel_out_path(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            gen_shac = (
                execroot
                / "bazel-out"
                / "k8-fastbuild"
                / "bin"
                / "cipd"
                / "prebuilt"
                / "tools"
                / "shac"
                / "shac"
            )
            gen_shac.parent.mkdir(parents=True)
            gen_shac.write_text("#!/bin/bash\necho real-shac\n")
            gen_shac.chmod(0o755)

            entry_point = bin_dir / "runner"
            entry_point.write_text("#!/bin/bash\nexit 0\n")
            entry_point.chmod(0o755)

            out_launcher = bin_dir / "fmt-tool"
            out_runtime = bin_dir / "fmt-tool.runtime_dir"

            short_path = "cipd/prebuilt/tools/shac/shac"
            exec_path = str(gen_shac.relative_to(execroot))
            rc = generate_fx_host_tool.generate_fx_host_tool(
                entry_point=entry_point.relative_to(execroot),
                entry_runfiles_manifest=None,
                output_launcher=out_launcher,
                output_runtime_dir=out_runtime,
                bazel_execroot=execroot,
                data_runfiles=[f"{short_path}={exec_path}"],
                runtime_tools={},
            )
            self.assertEqual(rc, 0)

            staged = (
                out_runtime / "runner.runfiles" / "_main" / Path(short_path)
            )
            self.assertTrue(staged.is_file())
            self.assertFalse(staged.is_symlink())
            self.assertEqual(staged.read_text(), gen_shac.read_text())

    def test_survives_bazel_clean_with_bzlmod_repo_mapping_and_cipd_dir(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fuchsia_dir = tmp_path / "fuchsia"
            output_base = (
                fuchsia_dir
                / "out"
                / "default"
                / "gen"
                / "build"
                / "bazel"
                / "output_base"
            )
            execroot = output_base / "execroot" / "_main"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            # In-tree source file under $FUCHSIA_DIR (symlinked in execroot).
            real_src_data = fuchsia_dir / "pkg" / "in_tree.txt"
            real_src_data.parent.mkdir(parents=True)
            real_src_data.write_text("in-tree-v1")
            (execroot / "pkg").mkdir(parents=True)
            (execroot / "pkg" / "in_tree.txt").symlink_to(real_src_data)

            # External repository file under output_base/external/rules_python+/...
            ext_file = (
                output_base
                / "external"
                / "rules_python+"
                / "python"
                / "runfiles"
                / "runfiles.py"
            )
            ext_file.parent.mkdir(parents=True)
            ext_file.write_text("# external runfiles helper\n")

            # CIPD directory under $FUCHSIA_DIR/prebuilt/third_party/clang/linux-x64
            # with multicall clang++ -> clang -> llvm symlink chain and ../lib/libclang.so.
            clang_src_dir = (
                fuchsia_dir / "prebuilt" / "third_party" / "clang" / "linux-x64"
            )
            (clang_src_dir / "bin").mkdir(parents=True)
            (clang_src_dir / "lib").mkdir(parents=True)
            llvm_multicall = clang_src_dir / "bin" / "llvm"
            llvm_multicall.write_text(
                "#!/bin/bash\n"
                'echo "argv0=$(basename "$0")"\n'
                '_exe_dir="$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")"\n'
                'echo "has_lib=$([[ -f "${_exe_dir}/../lib/libclang.so" ]] && echo yes || echo no)"\n'
            )
            llvm_multicall.chmod(0o755)
            (clang_src_dir / "bin" / "clang").symlink_to("llvm")
            (clang_src_dir / "bin" / "clang++").symlink_to("clang")
            (clang_src_dir / "lib" / "libclang.so").write_text("libclang")

            # TreeArtifact copy in bazel-out (which will be deleted on `fx bazel clean`).
            clang_tree = (
                bin_dir / "prebuilt" / "third_party" / "clang" / "linux-x64"
            )
            shutil.copytree(clang_src_dir, clang_tree, symlinks=True)

            # Single-file CIPD / wrapper tool in bazel-out with auxiliary wrapped_bin in runfiles.
            wrapper_src = fuchsia_dir / "tools" / "cipd" / "shac_runner.sh"
            wrapper_src.parent.mkdir(parents=True)
            wrapper_src.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                'for rf in "${FX_RUNTIME_TOOLS_DIR}/.."/*.runfiles "${BASH_SOURCE[0]}.runfiles"; do\n'
                '  if [[ -x "${rf}/_main/tools/cipd/shac.wrapped_bin" ]]; then\n'
                '    exec "${rf}/_main/tools/cipd/shac.wrapped_bin" "$@"\n'
                "  fi\n"
                "done\n"
                "exit 1\n"
            )
            wrapper_src.chmod(0o755)
            wrapper_out = bin_dir / "shac"
            wrapper_out.symlink_to(wrapper_src)
            wrapped_bin = bin_dir / "shac.wrapped_bin"
            wrapped_bin.write_text("#!/bin/bash\necho shac-wrapped-ok:$*\n")
            wrapped_bin.chmod(0o755)

            repo_mapping = bin_dir / "tool_bin.repo_mapping"
            repo_mapping.write_text(
                ",fuchsia,_main\n,rules_python,rules_python+\n"
            )

            gen_so = bin_dir / "libhelper.so"
            gen_so.write_text("fake-so")

            entry_point = bin_dir / "tool_bin"
            entry_point.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                'echo "manifest_env=${RUNFILES_MANIFEST_FILE:-UNSET}"\n'
                'echo "manifest_file_exists=$([[ -e "${RUNFILES_DIR}/MANIFEST" ]] && echo yes || echo no)"\n'
                'echo "ld_env=${LD_LIBRARY_PATH:-UNSET}"\n'
                'echo "repo_map=$(head -n 1 "${RUNFILES_DIR}/_repo_mapping")"\n'
                'echo "in_tree=$(cat "${RUNFILES_DIR}/_main/pkg/in_tree.txt")"\n'
                'echo "ext_exists=$([[ -f "${RUNFILES_DIR}/rules_python+/python/runfiles/runfiles.py" ]] && echo yes || echo no)"\n'
                'echo "legacy_ext_removed=$([[ -e "${RUNFILES_DIR}/_main/external/rules_python+/python/runfiles/runfiles.py" ]] && echo no || echo yes)"\n'
                "clang++\n"
                "shac check\n"
            )
            entry_point.chmod(0o755)

            manifest_file = bin_dir / "tool_bin.runfiles_manifest"
            manifest_file.write_text(
                f"_main/pkg/in_tree.txt {execroot / 'pkg' / 'in_tree.txt'}\n"
                f"_main/pkg/libhelper.so {gen_so}\n"
                f"rules_python+/python/runfiles/runfiles.py {ext_file}\n"
                f"_main/external/rules_python+/python/runfiles/runfiles.py {ext_file}\n"
                f"_repo_mapping {repo_mapping}\n"
            )

            out_launcher = bin_dir / "clean-safe-tool"
            out_runtime = bin_dir / "clean-safe-tool.runtime_dir"
            rc = generate_fx_host_tool.main(
                [
                    f"--entry-point={entry_point.relative_to(execroot)}",
                    f"--entry-runfiles-manifest={manifest_file.relative_to(execroot)}",
                    f"--output-launcher={out_launcher}",
                    f"--output-runtime-dir={out_runtime}",
                    f"--bazel-execroot={execroot}",
                    f"--fuchsia-dir={fuchsia_dir}",
                    f"--data-runfile=tools/cipd/shac.wrapped_bin={wrapped_bin.relative_to(execroot)}",
                    f"--runtime-tool=shac={wrapper_out.relative_to(execroot)}",
                    (
                        "--runtime-cipd-dir=linux-x64="
                        f"{clang_tree.relative_to(execroot)}:"
                        + "/".join(
                            ("prebuilt", "third_party", "clang", "linux-x64")
                        )
                    ),
                ]
            )
            self.assertEqual(rc, 0)

            launcher_text = out_launcher.read_text()
            self.assertNotIn("LD_LIBRARY_PATH", launcher_text)
            self.assertIn("unset RUNFILES_MANIFEST_FILE", launcher_text)

            # Relocate into out/default/host-tools and simulate `fx bazel clean --expunge`
            # by deleting the entire `output_base` directory tree.
            host_tools_dir = fuchsia_dir / "out" / "default" / "host-tools"
            host_tools_dir.mkdir(parents=True)
            shutil.copy2(out_launcher, host_tools_dir / "clean-safe-tool")
            shutil.copytree(
                out_runtime,
                host_tools_dir / "clean-safe-tool.runtime_dir",
                symlinks=True,
            )
            shutil.rmtree(output_base)
            # Deleting or mutating the original source file leaves the staged copy self-contained.
            real_src_data.unlink()

            # Materialized POSIX runfiles directories must omit MANIFEST and
            # .runfiles_manifest so C++/Rust/Python runfiles libraries use
            # CWD-independent directory lookup under ${RUNFILES_DIR}.
            relocated_runtime = host_tools_dir / "clean-safe-tool.runtime_dir"
            relocated_runfiles = relocated_runtime / "tool_bin.runfiles"
            self.assertFalse((relocated_runfiles / "MANIFEST").exists())
            self.assertFalse((relocated_runfiles / "MANIFEST").is_symlink())
            self.assertFalse(
                (relocated_runtime / "tool_bin.runfiles_manifest").exists()
            )
            self.assertFalse(
                (relocated_runtime / "tool_bin.runfiles_manifest").is_symlink()
            )

            # Even if caller environment has a stale RUNFILES_MANIFEST_FILE, launcher unsets it.
            caller_cwd = tmp_path / "arbitrary_cwd"
            caller_cwd.mkdir()
            proc = subprocess.run(
                [str(host_tools_dir / "clean-safe-tool")],
                cwd=caller_cwd,
                env={
                    "PATH": "/usr/bin:/bin",
                    "RUNFILES_MANIFEST_FILE": "/nonexistent/MANIFEST",
                },
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(
                proc.stdout.strip().splitlines(),
                [
                    "manifest_env=UNSET",
                    "manifest_file_exists=no",
                    "ld_env=UNSET",
                    "repo_map=,fuchsia,_main",
                    "in_tree=in-tree-v1",
                    "ext_exists=yes",
                    "legacy_ext_removed=yes",
                    "argv0=clang++",
                    "has_lib=yes",
                    "shac-wrapped-ok:check",
                ],
            )

    def test_cipd_prebuilt_dir_in_data_runfiles_symlinks_to_persistent_prebuilt(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fuchsia_dir = tmp_path / "fuchsia"
            output_base = (
                fuchsia_dir
                / "out"
                / "default"
                / "gen"
                / "build"
                / "bazel"
                / "output_base"
            )
            execroot = output_base / "execroot" / "_main"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            prebuilt_rel = Path("prebuilt", "third_party", "go", "linux-x64")
            go_src_dir = fuchsia_dir / prebuilt_rel
            (go_src_dir / "bin").mkdir(parents=True)
            go_bin = go_src_dir / "bin" / "go"
            go_bin.write_text("#!/bin/bash\necho go-ok\n")
            go_bin.chmod(0o755)
            (go_src_dir / "bin" / "gofmt").symlink_to("go")

            # Ephemeral TreeArtifact produced by cipd_prebuilt_directory in bazel-out.
            go_tree = (
                execroot
                / "bazel-out"
                / "k8-fastbuild"
                / "bin"
                / "tools"
                / "devshell"
                / "host_tools"
                / "cipd"
                / prebuilt_rel
            )
            shutil.copytree(go_src_dir, go_tree, symlinks=True)

            entry_point = bin_dir / "runner_bin"
            entry_point.write_text("#!/bin/bash\nexit 0\n")
            entry_point.chmod(0o755)

            short_path = f"tools/devshell/host_tools/cipd/{prebuilt_rel}"
            exec_path = str(go_tree.relative_to(execroot))

            out_launcher = bin_dir / "go-data-tool"
            out_runtime = bin_dir / "go-data-tool.runtime_dir"
            rc = generate_fx_host_tool.main(
                [
                    f"--entry-point={entry_point.relative_to(execroot)}",
                    f"--output-launcher={out_launcher}",
                    f"--output-runtime-dir={out_runtime}",
                    f"--bazel-execroot={execroot}",
                    f"--fuchsia-dir={fuchsia_dir}",
                    f"--data-runfile={short_path}={exec_path}",
                ]
            )
            self.assertEqual(rc, 0)

            staged_go_dir = (
                out_runtime / "runner_bin.runfiles" / "_main" / Path(short_path)
            )
            self.assertTrue(staged_go_dir.is_symlink())
            self.assertEqual(staged_go_dir.resolve(), go_src_dir.resolve())

            # Deleting ephemeral output_base leaves the staged runfiles symlink intact.
            host_tools_dir = fuchsia_dir / "out" / "default" / "host-tools"
            host_tools_dir.mkdir(parents=True)
            shutil.copytree(
                out_runtime,
                host_tools_dir / "go-data-tool.runtime_dir",
                symlinks=True,
            )
            shutil.rmtree(output_base)

            relocated_go_dir = (
                host_tools_dir
                / "go-data-tool.runtime_dir"
                / "runner_bin.runfiles"
                / "_main"
                / Path(short_path)
            )
            self.assertTrue(relocated_go_dir.is_dir())
            self.assertTrue((relocated_go_dir / "bin" / "gofmt").is_symlink())

    def test_ephemeral_directory_in_data_runfiles_preserves_internal_symlinks(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            output_base = tmp_path / "output_base"
            execroot = output_base / "execroot" / "_main"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            gen_bundle = bin_dir / "gen_bundle_dir"
            (gen_bundle / "bin").mkdir(parents=True)
            multicall = gen_bundle / "bin" / "multicall"
            multicall.write_text('#!/bin/bash\necho "mc:$(basename "$0")"\n')
            multicall.chmod(0o755)
            (gen_bundle / "bin" / "sub1").symlink_to("multicall")
            (gen_bundle / "bin" / "sub2").symlink_to("sub1")

            entry_point = bin_dir / "bundle_runner"
            entry_point.write_text("#!/bin/bash\nexit 0\n")
            entry_point.chmod(0o755)

            out_launcher = bin_dir / "bundle-tool"
            out_runtime = bin_dir / "bundle-tool.runtime_dir"
            rc = generate_fx_host_tool.main(
                [
                    f"--entry-point={entry_point.relative_to(execroot)}",
                    f"--output-launcher={out_launcher}",
                    f"--output-runtime-dir={out_runtime}",
                    f"--bazel-execroot={execroot}",
                    f"--data-runfile=pkg/gen_bundle_dir={gen_bundle.relative_to(execroot)}",
                ]
            )
            self.assertEqual(rc, 0)

            host_tools_dir = tmp_path / "host-tools"
            host_tools_dir.mkdir()
            shutil.copytree(
                out_runtime,
                host_tools_dir / "bundle-tool.runtime_dir",
                symlinks=True,
            )
            shutil.rmtree(output_base)

            staged_bundle = (
                host_tools_dir
                / "bundle-tool.runtime_dir"
                / "bundle_runner.runfiles"
                / "_main"
                / "pkg"
                / "gen_bundle_dir"
            )
            self.assertTrue(staged_bundle.is_dir())
            self.assertFalse(staged_bundle.is_symlink())
            self.assertTrue((staged_bundle / "bin" / "sub1").is_symlink())
            self.assertEqual(
                os.readlink(staged_bundle / "bin" / "sub1"), "multicall"
            )
            self.assertTrue((staged_bundle / "bin" / "sub2").is_symlink())
            self.assertEqual(
                os.readlink(staged_bundle / "bin" / "sub2"), "sub1"
            )

    def test_in_tree_non_prebuilt_directory_materialized_for_swarming_relocation(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            build_bot_fuchsia_dir = tmp_path / "cache" / "incremental"
            build_bot_out = build_bot_fuchsia_dir / "out" / "not-default"
            execroot = (
                build_bot_out
                / "gen"
                / "build"
                / "bazel"
                / "output_base"
                / "execroot"
                / "_main"
            )
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            # Non-prebuilt in-tree directory with internal relative symlink and
            # relative cross-directory symlinks (both directory and file) to
            # another in-tree non-prebuilt directory.
            in_tree_data_dir = build_bot_fuchsia_dir / "tools" / "data_dir"
            (in_tree_data_dir / "sub").mkdir(parents=True)
            (in_tree_data_dir / "sub" / "config.json").write_text(
                '{"mode":"hermetic"}\n'
            )
            (in_tree_data_dir / "sub" / "alias.json").symlink_to("config.json")

            other_in_tree_dir = build_bot_fuchsia_dir / "src" / "shared_assets"
            other_in_tree_dir.mkdir(parents=True)
            (other_in_tree_dir / "asset.txt").write_text("asset-ok\n")
            (other_in_tree_dir / "doc.txt").write_text("doc-ok\n")
            (in_tree_data_dir / "linked_assets").symlink_to(
                os.path.relpath(other_in_tree_dir, in_tree_data_dir)
            )
            (in_tree_data_dir / "sub" / "linked_doc.txt").symlink_to(
                os.path.relpath(
                    other_in_tree_dir / "doc.txt", in_tree_data_dir / "sub"
                )
            )

            # Prebuilt directory under fuchsia_dir / "prebuilt" must remain a symlink.
            prebuilt_rel = Path(
                "prebuilt", "third_party", "jq_pkg", "linux-x64"
            )
            prebuilt_dir = build_bot_fuchsia_dir / prebuilt_rel
            (prebuilt_dir / "bin").mkdir(parents=True)
            (prebuilt_dir / "bin" / "jq").write_text("#!/bin/bash\nexit 0\n")
            (prebuilt_dir / "bin" / "jq").chmod(0o755)

            in_tree_entry = (
                build_bot_fuchsia_dir / "tools" / "runner" / "run_tool.sh"
            )
            in_tree_entry.parent.mkdir(parents=True)
            in_tree_entry.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                'cat "${RUNFILES_DIR}/_main/tools/data_dir/sub/alias.json"\n'
                'cat "${RUNFILES_DIR}/_main/tools/data_dir/linked_assets/asset.txt"\n'
                'cat "${RUNFILES_DIR}/_main/tools/data_dir/sub/linked_doc.txt"\n'
            )
            in_tree_entry.chmod(0o755)

            (execroot / "tools" / "runner").mkdir(parents=True)
            (execroot / "tools" / "runner" / "run_tool.sh").symlink_to(
                in_tree_entry
            )
            (execroot / "tools" / "data_dir").symlink_to(in_tree_data_dir)
            (execroot / prebuilt_rel.parent).mkdir(parents=True)
            (execroot / prebuilt_rel).symlink_to(prebuilt_dir)

            out_launcher = bin_dir / "dir-tool"
            out_runtime = bin_dir / "dir-tool.runtime_dir"
            rc = generate_fx_host_tool.generate_fx_host_tool(
                entry_point=Path("tools/runner/run_tool.sh"),
                entry_runfiles_manifest=None,
                output_launcher=out_launcher,
                output_runtime_dir=out_runtime,
                bazel_execroot=execroot,
                data_runfiles=[
                    "tools/data_dir",
                    str(prebuilt_rel),
                ],
                runtime_tools={},
                fuchsia_dir=build_bot_fuchsia_dir,
            )
            self.assertEqual(rc, 0)

            staged_data_dir = (
                out_runtime
                / "run_tool.sh.runfiles"
                / "_main"
                / "tools"
                / "data_dir"
            )
            self.assertTrue(staged_data_dir.is_dir())
            self.assertFalse(staged_data_dir.is_symlink())
            self.assertTrue(
                (staged_data_dir / "sub" / "alias.json").is_symlink()
            )
            self.assertEqual(
                os.readlink(staged_data_dir / "sub" / "alias.json"),
                "config.json",
            )
            self.assertTrue((staged_data_dir / "linked_assets").is_dir())
            self.assertFalse((staged_data_dir / "linked_assets").is_symlink())
            self.assertTrue(
                (staged_data_dir / "sub" / "linked_doc.txt").is_file()
            )
            self.assertFalse(
                (staged_data_dir / "sub" / "linked_doc.txt").is_symlink()
            )

            staged_prebuilt_dir = (
                out_runtime / "run_tool.sh.runfiles" / "_main" / prebuilt_rel
            )
            self.assertTrue(staged_prebuilt_dir.is_symlink())
            self.assertEqual(
                staged_prebuilt_dir.resolve(), prebuilt_dir.resolve()
            )

            local_caller = tmp_path / "local_caller"
            local_caller.mkdir()
            local_proc = subprocess.run(
                [str(out_launcher)],
                cwd=local_caller,
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(
                local_proc.stdout.strip().splitlines(),
                ['{"mode":"hermetic"}', "asset-ok", "doc-ok"],
            )

            # Relocate out/not-default to an isolated Swarming directory and remove the checkout.
            swarming_out = tmp_path / "swarming_ir" / "out" / "not-default"
            swarming_out.parent.mkdir(parents=True)
            shutil.move(str(build_bot_out), str(swarming_out))
            shutil.rmtree(build_bot_fuchsia_dir)

            swarming_launcher = (
                swarming_out
                / "gen"
                / "build"
                / "bazel"
                / "output_base"
                / "execroot"
                / "_main"
                / "bazel-out"
                / "k8-fastbuild"
                / "bin"
                / "pkg"
                / "dir-tool"
            )
            caller_cwd = tmp_path / "swarming_caller"
            caller_cwd.mkdir()
            proc = subprocess.run(
                [str(swarming_launcher)],
                cwd=caller_cwd,
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(
                proc.stdout.strip().splitlines(),
                ['{"mode":"hermetic"}', "asset-ok", "doc-ok"],
            )

    def test_duplicate_runtime_tool_command_names_fail_at_build_time(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            entry_point = bin_dir / "entry.sh"
            entry_point.write_text("#!/bin/bash\nexit 0\n")
            entry_point.chmod(0o755)

            tool_a = execroot / "pkg_a" / "dup-cmd"
            tool_a.parent.mkdir(parents=True)
            tool_a.write_text("#!/bin/bash\necho a\n")
            tool_a.chmod(0o755)

            tool_b = execroot / "pkg_b" / "dup-cmd"
            tool_b.parent.mkdir(parents=True)
            tool_b.write_text("#!/bin/bash\necho b\n")
            tool_b.chmod(0o755)

            # 1. Duplicate --runtime-tool command names on CLI.
            err_dup_rt = StringIO()
            with redirect_stderr(err_dup_rt):
                rc_dup_rt = generate_fx_host_tool.main(
                    [
                        f"--entry-point={entry_point.relative_to(execroot)}",
                        f"--output-launcher={bin_dir / 'out1'}",
                        f"--output-runtime-dir={bin_dir / 'out1.runtime_dir'}",
                        f"--bazel-execroot={execroot}",
                        f"--runtime-tool=dup-cmd={tool_a.relative_to(execroot)}",
                        f"--runtime-tool=dup-cmd={tool_b.relative_to(execroot)}",
                    ]
                )
            self.assertEqual(rc_dup_rt, 1)
            self.assertIn("ERROR:", err_dup_rt.getvalue())
            self.assertIn("dup-cmd", err_dup_rt.getvalue())

            # 2. Collision between --runtime-cipd-dir executable and --runtime-tool.
            cipd_dir_a = execroot / "cipd_a"
            (cipd_dir_a / "bin").mkdir(parents=True)
            (cipd_dir_a / "bin" / "dup-cmd").write_text("#!/bin/bash\nexit 0\n")
            (cipd_dir_a / "bin" / "dup-cmd").chmod(0o755)

            err_cipd_rt = StringIO()
            with redirect_stderr(err_cipd_rt):
                rc_cipd_rt = generate_fx_host_tool.main(
                    [
                        f"--entry-point={entry_point.relative_to(execroot)}",
                        f"--output-launcher={bin_dir / 'out2'}",
                        f"--output-runtime-dir={bin_dir / 'out2.runtime_dir'}",
                        f"--bazel-execroot={execroot}",
                        (
                            "--runtime-cipd-dir=cipd_a="
                            f"{cipd_dir_a.relative_to(execroot)}:"
                            f"{Path('prebuilt', 'cipd_a')}"
                        ),
                        f"--runtime-tool=dup-cmd={tool_a.relative_to(execroot)}",
                    ]
                )
            self.assertEqual(rc_cipd_rt, 1)
            self.assertIn("ERROR:", err_cipd_rt.getvalue())
            self.assertIn("dup-cmd", err_cipd_rt.getvalue())

            # 3. Collision between --runtime-tool and --runtime-fx-tool.
            fx_launcher = bin_dir / "fx_child"
            fx_launcher.write_text("#!/bin/bash\nexit 0\n")
            fx_launcher.chmod(0o755)
            fx_runtime = bin_dir / "fx_child.runtime_dir"
            fx_runtime.mkdir()

            err_fx_rt = StringIO()
            with redirect_stderr(err_fx_rt):
                rc_fx_rt = generate_fx_host_tool.main(
                    [
                        f"--entry-point={entry_point.relative_to(execroot)}",
                        f"--output-launcher={bin_dir / 'out3'}",
                        f"--output-runtime-dir={bin_dir / 'out3.runtime_dir'}",
                        f"--bazel-execroot={execroot}",
                        f"--runtime-tool=dup-cmd={tool_a.relative_to(execroot)}",
                        (
                            "--runtime-fx-tool=dup-cmd="
                            f"{fx_launcher.relative_to(execroot)}:"
                            f"{fx_runtime.relative_to(execroot)}"
                        ),
                    ]
                )
            self.assertEqual(rc_fx_rt, 1)
            self.assertIn("ERROR:", err_fx_rt.getvalue())
            self.assertIn("dup-cmd", err_fx_rt.getvalue())

            # 4. Collision across two --runtime-cipd-dir packages exposing the same executable.
            cipd_dir_b = execroot / "cipd_b"
            (cipd_dir_b / "bin").mkdir(parents=True)
            (cipd_dir_b / "bin" / "dup-cmd").write_text("#!/bin/bash\nexit 0\n")
            (cipd_dir_b / "bin" / "dup-cmd").chmod(0o755)

            err_cipd_dup = StringIO()
            with redirect_stderr(err_cipd_dup):
                rc_cipd_dup = generate_fx_host_tool.main(
                    [
                        f"--entry-point={entry_point.relative_to(execroot)}",
                        f"--output-launcher={bin_dir / 'out4'}",
                        f"--output-runtime-dir={bin_dir / 'out4.runtime_dir'}",
                        f"--bazel-execroot={execroot}",
                        (
                            "--runtime-cipd-dir=cipd_a="
                            f"{cipd_dir_a.relative_to(execroot)}:"
                            f"{Path('prebuilt', 'cipd_a')}"
                        ),
                        (
                            "--runtime-cipd-dir=cipd_b="
                            f"{cipd_dir_b.relative_to(execroot)}:"
                            f"{Path('prebuilt', 'cipd_b')}"
                        ),
                    ]
                )
            self.assertEqual(rc_cipd_dup, 1)
            self.assertIn("ERROR:", err_cipd_dup.getvalue())
            self.assertIn("dup-cmd", err_cipd_dup.getvalue())

    def test_runtime_tool_runfiles_manifest_and_repo_mapping_merged(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            # Plain shell entry without its own runfiles manifest invoking a
            # Bazel executable runtime_tool that relies on its runfiles_manifest
            # (empty __init__.py, external repo file, and _repo_mapping).
            ext_data = execroot / "external" / "helper_repo+" / "data.txt"
            ext_data.parent.mkdir(parents=True)
            ext_data.write_text("from-helper-manifest\n")

            helper_repo_map = bin_dir / "py_helper.repo_mapping"
            helper_repo_map.write_text(",helper_repo,helper_repo+\n")

            helper_bin = bin_dir / "py_helper"
            helper_bin.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                '_self_rf="${BASH_SOURCE[0]}.runfiles"\n'
                'echo "has_init=$([[ -f "${_self_rf}/_main/helper_pkg/__init__.py" ]] && echo yes || echo no)"\n'
                'echo "ext_data=$(cat "${RUNFILES_DIR}/helper_repo+/data.txt")"\n'
                'echo "repo_map=$(cat "${RUNFILES_DIR}/_repo_mapping")"\n'
            )
            helper_bin.chmod(0o755)

            helper_manifest = bin_dir / "py_helper.runfiles_manifest"
            helper_manifest.write_text(
                f"_main/helper_pkg/__init__.py \n"
                f"helper_repo+/data.txt {ext_data}\n"
                f"_repo_mapping {helper_repo_map}\n"
            )

            sh_entry = execroot / "pkg" / "driver.sh"
            sh_entry.parent.mkdir(parents=True)
            sh_entry.write_text(
                '#!/bin/bash\nset -euo pipefail\npy_helper "$@"\n'
            )
            sh_entry.chmod(0o755)

            out_launcher = bin_dir / "sh-with-py-helper"
            out_runtime = bin_dir / "sh-with-py-helper.runtime_dir"
            rc = generate_fx_host_tool.main(
                [
                    f"--entry-point={sh_entry.relative_to(execroot)}",
                    f"--output-launcher={out_launcher}",
                    f"--output-runtime-dir={out_runtime}",
                    f"--bazel-execroot={execroot}",
                    f"--runtime-tool=py_helper={helper_bin.relative_to(execroot)}",
                    f"--runtime-tool-manifest=py_helper={helper_manifest.relative_to(execroot)}",
                ]
            )
            self.assertEqual(rc, 0)

            # Also verify merging when entry has its own _repo_mapping alongside runtime_tool's.
            entry_repo_map = bin_dir / "entry_bin.repo_mapping"
            entry_repo_map.write_text(",fuchsia,_main\n")
            entry_manifest = bin_dir / "entry_bin.runfiles_manifest"
            entry_manifest.write_text(f"_repo_mapping {entry_repo_map}\n")

            merged_launcher = bin_dir / "merged-tool"
            merged_runtime = bin_dir / "merged-tool.runtime_dir"
            rc_merged = generate_fx_host_tool.main(
                [
                    f"--entry-point={sh_entry.relative_to(execroot)}",
                    f"--entry-runfiles-manifest={entry_manifest.relative_to(execroot)}",
                    f"--output-launcher={merged_launcher}",
                    f"--output-runtime-dir={merged_runtime}",
                    f"--bazel-execroot={execroot}",
                    f"--runtime-tool=py_helper={helper_bin.relative_to(execroot)}",
                    f"--runtime-tool-manifest=py_helper={helper_manifest.relative_to(execroot)}",
                ]
            )
            self.assertEqual(rc_merged, 0)

            host_tools_dir = tmp_path / "host-tools"
            host_tools_dir.mkdir()
            for name, launcher, runtime in (
                ("sh-with-py-helper", out_launcher, out_runtime),
                ("merged-tool", merged_launcher, merged_runtime),
            ):
                shutil.copy2(launcher, host_tools_dir / name)
                shutil.copytree(
                    runtime,
                    host_tools_dir / f"{name}.runtime_dir",
                    symlinks=True,
                )
            shutil.rmtree(execroot)

            caller_cwd = tmp_path / "ext_cwd"
            caller_cwd.mkdir()
            proc1 = subprocess.run(
                [str(host_tools_dir / "sh-with-py-helper")],
                cwd=caller_cwd,
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(
                proc1.stdout.strip().splitlines(),
                [
                    "has_init=yes",
                    "ext_data=from-helper-manifest",
                    "repo_map=,helper_repo,helper_repo+",
                ],
            )

            proc2 = subprocess.run(
                [str(host_tools_dir / "merged-tool")],
                cwd=caller_cwd,
                env={"PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(
                proc2.stdout.strip().splitlines(),
                [
                    "has_init=yes",
                    "ext_data=from-helper-manifest",
                    "repo_map=,fuchsia,_main",
                    ",helper_repo,helper_repo+",
                ],
            )

    def test_runtime_tool_manifest_and_repo_mapping_validation_errors(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            entry_point = bin_dir / "entry.sh"
            entry_point.write_text("#!/bin/bash\nexit 0\n")
            entry_point.chmod(0o755)

            helper_bin = bin_dir / "py_helper"
            helper_bin.write_text("#!/bin/bash\nexit 0\n")
            helper_bin.chmod(0o755)

            entry_repo_map = bin_dir / "entry.repo_mapping"
            entry_repo_map.write_text(",shared_repo,shared_repo+v1\n")
            entry_manifest = bin_dir / "entry.runfiles_manifest"
            entry_manifest.write_text(f"_repo_mapping {entry_repo_map}\n")

            helper_repo_map = bin_dir / "helper.repo_mapping"
            helper_repo_map.write_text(",shared_repo,shared_repo+v2\n")
            helper_manifest = bin_dir / "helper.runfiles_manifest"
            helper_manifest.write_text(f"_repo_mapping {helper_repo_map}\n")

            # 1. Conflicting _repo_mapping entries across entry and runtime_tool manifests.
            err_conflict = StringIO()
            with redirect_stderr(err_conflict):
                rc_conflict = generate_fx_host_tool.main(
                    [
                        f"--entry-point={entry_point.relative_to(execroot)}",
                        f"--entry-runfiles-manifest={entry_manifest.relative_to(execroot)}",
                        f"--output-launcher={bin_dir / 'conflict-out'}",
                        f"--output-runtime-dir={bin_dir / 'conflict-out.runtime_dir'}",
                        f"--bazel-execroot={execroot}",
                        f"--runtime-tool=py_helper={helper_bin.relative_to(execroot)}",
                        f"--runtime-tool-manifest=py_helper={helper_manifest.relative_to(execroot)}",
                    ]
                )
            self.assertEqual(rc_conflict, 1)
            self.assertIn("Conflicting _repo_mapping", err_conflict.getvalue())
            self.assertIn("shared_repo+v1", err_conflict.getvalue())
            self.assertIn("shared_repo+v2", err_conflict.getvalue())

            # 2. runtime_tool_manifests key without a matching runtime_tools entry.
            err_orphan = StringIO()
            with redirect_stderr(err_orphan):
                rc_orphan = generate_fx_host_tool.main(
                    [
                        f"--entry-point={entry_point.relative_to(execroot)}",
                        f"--output-launcher={bin_dir / 'orphan-out'}",
                        f"--output-runtime-dir={bin_dir / 'orphan-out.runtime_dir'}",
                        f"--bazel-execroot={execroot}",
                        f"--runtime-tool-manifest=orphan_helper={helper_manifest.relative_to(execroot)}",
                    ]
                )
            self.assertEqual(rc_orphan, 1)
            self.assertIn(
                "runtime_tool_manifest 'orphan_helper' has no matching runtime_tool",
                err_orphan.getvalue(),
            )

            # 3. Duplicate --runtime-tool-manifest for the same tool name in main().
            alt_manifest = bin_dir / "helper_alt.runfiles_manifest"
            alt_manifest.write_text("_main/__init__.py \n")
            err_dup = StringIO()
            with redirect_stderr(err_dup):
                rc_dup = generate_fx_host_tool.main(
                    [
                        f"--entry-point={entry_point.relative_to(execroot)}",
                        f"--output-launcher={bin_dir / 'dup-manifest-out'}",
                        f"--output-runtime-dir={bin_dir / 'dup-manifest-out.runtime_dir'}",
                        f"--bazel-execroot={execroot}",
                        f"--runtime-tool=py_helper={helper_bin.relative_to(execroot)}",
                        f"--runtime-tool-manifest=py_helper={helper_manifest.relative_to(execroot)}",
                        f"--runtime-tool-manifest=py_helper={alt_manifest.relative_to(execroot)}",
                    ]
                )
            self.assertEqual(rc_dup, 1)
            self.assertIn(
                "Duplicate --runtime-tool-manifest for 'py_helper'",
                err_dup.getvalue(),
            )

    def test_sources_manifest_and_build_working_directory(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            source_file = execroot / "tools" / "tool.py"
            source_file.parent.mkdir(parents=True)
            source_file.write_text("print('hello')\n", encoding="utf-8")

            runner_src = (
                execroot / "build" / "prebuilt" / "cipd" / "shac_runner.sh"
            )
            runner_src.parent.mkdir(parents=True)
            runner_src.write_text("#!/bin/bash\nexit 0\n", encoding="utf-8")
            runner_src.chmod(0o644)
            gen_symlink = bin_dir / "shac"
            gen_symlink.symlink_to(runner_src)

            prebuilt_rel = Path("prebuilt", "third_party", "foo", "bar.txt")
            prebuilt_file = execroot / prebuilt_rel
            prebuilt_file.parent.mkdir(parents=True)
            prebuilt_file.write_text("prebuilt", encoding="utf-8")

            entry_point = bin_dir / "compiled_bin"
            entry_point.write_text("#!/bin/bash\nexit 0\n")
            entry_point.chmod(0o755)

            out_launcher = bin_dir / "my-tool"
            out_runtime = bin_dir / "my-tool.runtime_dir"
            rc = generate_fx_host_tool.main(
                [
                    f"--entry-point={entry_point.relative_to(execroot)}",
                    f"--output-launcher={out_launcher}",
                    f"--output-runtime-dir={out_runtime}",
                    f"--bazel-execroot={execroot}",
                    f"--source-file=tools/tool.py={source_file.relative_to(execroot)}",
                    f"--source-file=build/prebuilt/cipd/shac_runner.sh={runner_src.relative_to(execroot)}",
                    f"--data-runfile=build/prebuilt/cipd/shac={gen_symlink.relative_to(execroot)}",
                    f"--data-runfile={prebuilt_rel}={prebuilt_file.relative_to(execroot)}",
                    f"--runtime-tool=shac={gen_symlink.relative_to(execroot)}",
                ]
            )
            self.assertEqual(rc, 0)
            manifest = out_runtime / "sources.manifest"
            self.assertTrue(manifest.is_file())
            content = manifest.read_text(encoding="utf-8")
            expected_git_sha = hashlib.sha1(
                b"blob 15\0print('hello')\n"
            ).hexdigest()
            self.assertIn(f"{expected_git_sha}  tools/tool.py\n", content)
            self.assertIn("  build/prebuilt/cipd/shac_runner.sh\n", content)
            self.assertNotIn("  build/prebuilt/cipd/shac\n", content)
            self.assertNotIn(str(prebuilt_rel), content)
            self.assertTrue(os.access(out_runtime / ".bin" / "shac", os.X_OK))

            launcher_content = out_launcher.read_text(encoding="utf-8")
            self.assertIn("BUILD_WORKING_DIRECTORY", launcher_content)
            self.assertIn('cd "${BUILD_WORKING_DIRECTORY}"', launcher_content)
            self.assertIn("unset BUILD_WORKING_DIRECTORY", launcher_content)

    def test_launcher_with_relative_invocation_and_build_working_directory(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "bin"
            bin_dir.mkdir(parents=True)

            entry_point = bin_dir / "tool_bin"
            entry_point.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                'echo "cwd=${PWD}"\n'
                'echo "bwd=${BUILD_WORKING_DIRECTORY:-UNSET}"\n'
                'echo "args=$*"\n'
            )
            entry_point.chmod(0o755)

            out_launcher = bin_dir / "my-tool"
            out_runtime = bin_dir / "my-tool.runtime_dir"
            rc = generate_fx_host_tool.generate_fx_host_tool(
                entry_point=entry_point.relative_to(execroot),
                entry_runfiles_manifest=None,
                output_launcher=out_launcher,
                output_runtime_dir=out_runtime,
                bazel_execroot=execroot,
                data_runfiles=[],
                runtime_tools={},
            )
            self.assertEqual(rc, 0)

            launcher_lines = out_launcher.read_text(
                encoding="utf-8"
            ).splitlines()
            tool_dir_idx = next(
                i
                for i, line in enumerate(launcher_lines)
                if "_FX_TOOL_DIR=" in line
            )
            cd_idx = next(
                i
                for i, line in enumerate(launcher_lines)
                if 'cd "${BUILD_WORKING_DIRECTORY}"' in line
            )
            unset_bwd_idx = next(
                i
                for i, line in enumerate(launcher_lines)
                if "unset BUILD_WORKING_DIRECTORY" in line
            )
            self.assertLess(
                tool_dir_idx,
                cd_idx,
                msg="_FX_TOOL_DIR must be resolved before changing into BUILD_WORKING_DIRECTORY",
            )
            self.assertLess(
                cd_idx,
                unset_bwd_idx,
                msg="unset BUILD_WORKING_DIRECTORY must follow cd ${BUILD_WORKING_DIRECTORY}",
            )

            work_dir = tmp_path / "other_work_dir"
            work_dir.mkdir()

            # Execute launcher via relative path `./my-tool` from bin_dir,
            # with BUILD_WORKING_DIRECTORY pointing to work_dir.
            proc = subprocess.run(
                ["./my-tool", "hello", "world"],
                cwd=bin_dir,
                env={
                    "PATH": "/usr/bin:/bin",
                    "BUILD_WORKING_DIRECTORY": str(work_dir),
                },
                capture_output=True,
                text=True,
                check=True,
            )
            lines = proc.stdout.strip().splitlines()
            self.assertEqual(lines[0], f"cwd={work_dir.resolve()}")
            self.assertEqual(lines[1], "bwd=UNSET")
            self.assertEqual(lines[2], "args=hello world")

    def test_packages_manifest_generation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            entry_point = bin_dir / "compiled_bin"
            entry_point.write_text("#!/bin/bash\nexit 0\n")
            entry_point.chmod(0o755)

            out_launcher = bin_dir / "my-tool"
            out_runtime = bin_dir / "my-tool.runtime_dir"
            rc = generate_fx_host_tool.main(
                [
                    f"--entry-point={entry_point.relative_to(execroot)}",
                    f"--output-launcher={out_launcher}",
                    f"--output-runtime-dir={out_runtime}",
                    f"--bazel-execroot={execroot}",
                    "--source-package=tools/cmc",
                    "--source-package=tools/lib/cml",
                    "--source-package=",
                ]
            )
            self.assertEqual(rc, 0)
            pkg_manifest = out_runtime / "packages.manifest"
            self.assertTrue(pkg_manifest.is_file())
            content = pkg_manifest.read_text(encoding="utf-8")
            self.assertEqual(
                content,
                "BUILD.bazel\ntools/cmc/BUILD.bazel\ntools/lib/cml/BUILD.bazel\n",
            )

    def test_normalizes_compact_python_runtime_layout(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            execroot = Path(tmp) / "execroot"
            rc, external_repo, _, out_runtime = _generate_compact_python_tool(
                execroot,
                entry_body="#!/bin/bash\nexit 0\n",
            )
            self.assertEqual(rc, 0)

            staged_repo = (
                out_runtime / "my_py_bin.runfiles" / "compact_prebuilt_python"
            )
            staged_bin = staged_repo / "bin" / "python3.14"
            staged_zip = staged_repo / "lib" / "python314.zip"
            staged_so = (
                staged_repo / "lib" / "python3.14" / "lib-dynload" / "_m.so"
            )

            self.assertTrue(staged_bin.is_file())
            self.assertFalse(staged_bin.is_symlink())
            self.assertTrue(os.access(staged_bin, os.X_OK))
            self.assertTrue(staged_zip.is_file())
            self.assertEqual(
                staged_zip.read_bytes(), b"PK\x05\x06" + b"\x00" * 18
            )
            self.assertTrue(staged_so.is_file())
            self.assertFalse((staged_repo / "python3.14-real").exists())
            self.assertFalse((staged_repo / "lib_python3.14.zip").exists())

            # Rewriting staged python3 must not mutate the external hardlink source.
            self.assertIn(
                "ORIGINAL WRAPPER",
                (external_repo / "python3").read_text(encoding="utf-8"),
            )
            staged_wrapper_text = (staged_repo / "python3").read_text(
                encoding="utf-8"
            )
            self.assertNotIn("ORIGINAL WRAPPER", staged_wrapper_text)
            self.assertIn("unset PYTHONHOME", staged_wrapper_text)
            self.assertIn("bin/python3.14", staged_wrapper_text)

            self.assertFalse(
                (out_runtime / "my_py_bin.runfiles" / "MANIFEST").exists()
            )
            self.assertFalse(
                (out_runtime / "my_py_bin.runfiles" / "MANIFEST").is_symlink()
            )
            self.assertFalse(
                (out_runtime / "my_py_bin.runfiles_manifest").exists()
            )
            self.assertFalse(
                (out_runtime / "my_py_bin.runfiles_manifest").is_symlink()
            )

    def test_normalized_compact_python_runtime_two_stage_bootstrap_env(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            stage2_py = execroot / "pkg" / "stage2.py"
            stage2_py.parent.mkdir(parents=True, exist_ok=True)
            stage2_py.write_text("# stage2\n", encoding="utf-8")

            rc, _, out_launcher, out_runtime = _generate_compact_python_tool(
                execroot,
                entry_body=(
                    "#!/bin/bash\n"
                    '"exec" "${RUNFILES_DIR:-$(readlink "$0" || echo "$0").runfiles}/compact_prebuilt_python/python3" "$0" "$@"\n'
                ),
                extra_manifest_entries=(("_main/pkg/stage2.py", stage2_py),),
            )
            self.assertEqual(rc, 0)

            # Relocate bundle and delete execroot to verify full relocatability.
            relocated = tmp_path / "relocated"
            relocated.mkdir()
            shutil.copy2(out_launcher, relocated / "my-py-tool")
            shutil.copytree(
                out_runtime, relocated / "my-py-tool.runtime_dir", symlinks=True
            )
            shutil.rmtree(execroot)

            # 1. Default caller env (no PYTHONSAFEPATH) with ambient PYTHONHOME
            #    and caller PYTHONPATH: PYTHONHOME is cleared, caller PYTHONPATH
            #    is preserved without lib_python zip pollution, -P is passed, and
            #    PYTHONSAFEPATH + internal _FX_UNSET_PYTHONSAFEPATH are unset.
            proc_default = subprocess.run(
                (str(relocated / "my-py-tool"), "arg1", "arg2"),
                env={
                    "PATH": "/usr/bin:/bin",
                    "TMPDIR": str(tmp_path),
                    "PYTHONHOME": "/polluted/pythonhome",
                    "PYTHONPATH": "/caller/site",
                },
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertSequenceEqual(
                proc_default.stdout.strip().splitlines(),
                (
                    "flags=-P -S -s",
                    "script=stage2.py",
                    "PYTHONHOME=<UNSET>",
                    "PYTHONPATH=/caller/site",
                    "PYTHONSAFEPATH=<UNSET>",
                    "_FX_UNSET_PYTHONSAFEPATH=<UNSET>",
                    "args=arg1 arg2",
                ),
            )

            # 2. Caller explicitly sets PYTHONSAFEPATH=1: preserved without -P.
            proc_explicit = subprocess.run(
                (str(relocated / "my-py-tool"), "keep"),
                env={
                    "PATH": "/usr/bin:/bin",
                    "TMPDIR": str(tmp_path),
                    "PYTHONSAFEPATH": "1",
                },
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertSequenceEqual(
                proc_explicit.stdout.strip().splitlines(),
                (
                    "flags=-S -s",
                    "script=stage2.py",
                    "PYTHONHOME=<UNSET>",
                    "PYTHONPATH=<UNSET>",
                    "PYTHONSAFEPATH=1",
                    "_FX_UNSET_PYTHONSAFEPATH=<UNSET>",
                    "args=keep",
                ),
            )

    def test_normalized_compact_python_runtime_single_stage_shell_bootstrap_env(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            execroot = Path(tmp) / "execroot"
            stage2_py = execroot / "pkg" / "stage2.py"
            stage2_py.parent.mkdir(parents=True, exist_ok=True)
            stage2_py.write_text("# stage2\n", encoding="utf-8")

            # Simulate rules_python's 1-stage shell bootstrap: sets
            # PYTHONSAFEPATH=1 (unless already set) and invokes python3 once
            # directly on stage2.py.
            rc, _, out_launcher, _ = _generate_compact_python_tool(
                execroot,
                entry_body=(
                    "#!/bin/bash\n"
                    "set -euo pipefail\n"
                    'if [[ -z "${PYTHONSAFEPATH+x}" ]]; then\n'
                    "  export PYTHONSAFEPATH=1\n"
                    "fi\n"
                    'exec "${RUNFILES_DIR}/compact_prebuilt_python/python3" "${RUNFILES_DIR}/_main/pkg/stage2.py" "$@"\n'
                ),
                extra_manifest_entries=(("_main/pkg/stage2.py", stage2_py),),
            )
            self.assertEqual(rc, 0)

            proc_default = subprocess.run(
                (str(out_launcher), "hello"),
                env={"PATH": "/usr/bin:/bin", "PYTHONHOME": "/polluted"},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertSequenceEqual(
                proc_default.stdout.strip().splitlines(),
                (
                    "flags=-P -S -s",
                    "script=stage2.py",
                    "PYTHONHOME=<UNSET>",
                    "PYTHONPATH=<UNSET>",
                    "PYTHONSAFEPATH=<UNSET>",
                    "_FX_UNSET_PYTHONSAFEPATH=<UNSET>",
                    "args=hello",
                ),
            )

            proc_empty_safepath = subprocess.run(
                (str(out_launcher), "empty"),
                env={"PATH": "/usr/bin:/bin", "PYTHONSAFEPATH": ""},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertSequenceEqual(
                proc_empty_safepath.stdout.strip().splitlines(),
                (
                    "flags=-S -s",
                    "script=stage2.py",
                    "PYTHONHOME=<UNSET>",
                    "PYTHONPATH=<UNSET>",
                    "PYTHONSAFEPATH=",
                    "_FX_UNSET_PYTHONSAFEPATH=<UNSET>",
                    "args=empty",
                ),
            )

    def test_non_python_entry_with_compact_python_in_runfiles_skips_safepath_handshake(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            execroot = Path(tmp) / "execroot"
            helper_script = execroot / "pkg" / "helper.py"
            helper_script.parent.mkdir(parents=True, exist_ok=True)
            helper_script.write_text("# helper\n", encoding="utf-8")

            py_helper_bin = execroot / "pkg" / "py_helper"
            py_helper_bin.write_text(
                "#!/bin/bash\n"
                "set -euo pipefail\n"
                'exec "${RUNFILES_DIR}/compact_prebuilt_python/python3" "${RUNFILES_DIR}/_main/pkg/helper.py" "$@"\n',
                encoding="utf-8",
            )
            py_helper_bin.chmod(0o755)

            # Shell entry point does not invoke compact_prebuilt_python/python3
            # directly; instead it calls a helper staged in .bin/ via PATH.
            rc, _, out_launcher, out_runtime = _generate_compact_python_tool(
                execroot,
                entry_name="my_shell_tool",
                entry_body=(
                    "#!/bin/bash\n"
                    "set -euo pipefail\n"
                    'echo "entry_handshake=${_FX_UNSET_PYTHONSAFEPATH-<UNSET>}"\n'
                    'py-helper "$@"\n'
                ),
                extra_manifest_entries=(
                    ("_main/pkg/helper.py", helper_script),
                ),
                runtime_tools={
                    "py-helper": py_helper_bin.relative_to(execroot),
                },
            )
            self.assertEqual(rc, 0)

            self.assertNotIn(
                "_FX_UNSET_PYTHONSAFEPATH",
                out_launcher.read_text(encoding="utf-8"),
            )
            staged_repo = (
                out_runtime
                / "my_shell_tool.runfiles"
                / "compact_prebuilt_python"
            )
            self.assertTrue((staged_repo / "bin" / "python3.14").is_file())
            self.assertTrue((staged_repo / "lib" / "python314.zip").is_file())

            proc = subprocess.run(
                (str(out_launcher), "hi"),
                env={"PATH": "/usr/bin:/bin", "PYTHONHOME": "/polluted"},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertSequenceEqual(
                proc.stdout.strip().splitlines(),
                (
                    "entry_handshake=<UNSET>",
                    "flags=-S -s",
                    "script=helper.py",
                    "PYTHONHOME=<UNSET>",
                    "PYTHONPATH=<UNSET>",
                    "PYTHONSAFEPATH=<UNSET>",
                    "_FX_UNSET_PYTHONSAFEPATH=<UNSET>",
                    "args=hi",
                ),
            )

            # Even if _FX_UNSET_PYTHONSAFEPATH=1 is present in the environment,
            # invoking the wrapper with PYTHONSAFEPATH unset must not inject -P.
            direct_wrapper = subprocess.run(
                (
                    str(staged_repo / "python3"),
                    str(
                        out_runtime
                        / "my_shell_tool.runfiles"
                        / "_main"
                        / "pkg"
                        / "helper.py"
                    ),
                    "direct",
                ),
                env={
                    "PATH": "/usr/bin:/bin",
                    "PYTHONHOME": "/polluted",
                    "_FX_UNSET_PYTHONSAFEPATH": "1",
                },
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertSequenceEqual(
                direct_wrapper.stdout.strip().splitlines(),
                (
                    "flags=-S -s",
                    "script=helper.py",
                    "PYTHONHOME=<UNSET>",
                    "PYTHONPATH=<UNSET>",
                    "PYTHONSAFEPATH=<UNSET>",
                    "_FX_UNSET_PYTHONSAFEPATH=1",
                    "args=direct",
                ),
            )

    def _make_rules_python_stage1(
        self,
        *,
        stage2_bootstrap: str = "_main/pkg/stage2.py",
        python_binary_actual: str = "compact_prebuilt_python/python3",
        is_zipfile: str = "0",
        resolve_at_runtime: str = "0",
        interpreter_args_raw: str = "",
        runtime_venv_symlinks: str = "",
    ) -> str:
        return (
            "#!/bin/bash\n"
            '"exec" "${RUNFILES_DIR:-$(readlink $0 || echo $0).runfiles}/compact_prebuilt_python/python3" "$0" "$@"\n'
            f'STAGE2_BOOTSTRAP="{stage2_bootstrap}"\n'
            f'PYTHON_BINARY_ACTUAL = "{python_binary_actual}"\n'
            f'IS_ZIPFILE = "{is_zipfile}" == "1"\n'
            'RECREATE_VENV_AT_RUNTIME = "1" == "1"\n'
            f'RESOLVE_PYTHON_BINARY_AT_RUNTIME = "{resolve_at_runtime}" == "1"\n'
            f"_INTERPRETER_ARGS_RAW = {interpreter_args_raw!r}\n"
            'RUNTIME_VENV_SYMLINKS = """\n'
            f"{runtime_venv_symlinks}\n"
            '""".strip().split("\\n")\n'
        )

    def test_bypasses_rules_python_stage1_bootstrap_directly_to_stage2(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            stage2_py = execroot / "pkg" / "stage2.py"
            stage2_py.parent.mkdir(parents=True, exist_ok=True)
            stage2_py.write_text("# stage2\n", encoding="utf-8")

            rc, _, out_launcher, out_runtime = _generate_compact_python_tool(
                execroot,
                entry_body=self._make_rules_python_stage1(
                    interpreter_args_raw="-u\n-B",
                ),
                extra_manifest_entries=(("_main/pkg/stage2.py", stage2_py),),
            )
            self.assertEqual(rc, 0)

            launcher_text = out_launcher.read_text(encoding="utf-8")
            self.assertIn(
                "compact_prebuilt_python/bin/python3.14",
                launcher_text,
            )
            self.assertIn("_main/pkg/stage2.py", launcher_text)
            self.assertIn("unset PYTHONHOME __PYVENV_LAUNCHER__", launcher_text)

            # Relocate bundle and remove execroot to verify full relocatability.
            relocated = tmp_path / "relocated"
            relocated.mkdir()
            shutil.copy2(out_launcher, relocated / "my-py-tool")
            shutil.copytree(
                out_runtime, relocated / "my-py-tool.runtime_dir", symlinks=True
            )
            # Replace stage-1 entry with a failing sentinel to prove stage-1 is
            # completely bypassed on the normal fast path.
            stage1_entry = relocated / "my-py-tool.runtime_dir" / "my_py_bin"
            stage1_entry.write_text(
                "#!/bin/bash\necho STAGE1_CALLED >&2\nexit 99\n",
                encoding="utf-8",
            )
            stage1_entry.chmod(0o755)
            shutil.rmtree(execroot)

            proc_default = subprocess.run(
                (str(relocated / "my-py-tool"), "arg1", "arg with spaces"),
                env={
                    "PATH": "/usr/bin:/bin",
                    "PYTHONHOME": "/polluted/pythonhome",
                    "__PYVENV_LAUNCHER__": "/polluted/launcher",
                    "PYTHONPATH": "/caller/site",
                },
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertSequenceEqual(
                proc_default.stdout.strip().splitlines(),
                (
                    "flags=-P -S -s -u -B",
                    "script=stage2.py",
                    "PYTHONHOME=<UNSET>",
                    "PYTHONPATH=/caller/site",
                    "PYTHONSAFEPATH=<UNSET>",
                    "_FX_UNSET_PYTHONSAFEPATH=<UNSET>",
                    "args=arg1 arg with spaces",
                ),
            )

            # Caller's explicit PYTHONSAFEPATH is preserved unmodified.
            proc_explicit_safepath = subprocess.run(
                (str(relocated / "my-py-tool"), "keep"),
                env={
                    "PATH": "/usr/bin:/bin",
                    "PYTHONSAFEPATH": "1",
                },
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertSequenceEqual(
                proc_explicit_safepath.stdout.strip().splitlines(),
                (
                    "flags=-P -S -s -u -B",
                    "script=stage2.py",
                    "PYTHONHOME=<UNSET>",
                    "PYTHONPATH=<UNSET>",
                    "PYTHONSAFEPATH=1",
                    "_FX_UNSET_PYTHONSAFEPATH=<UNSET>",
                    "args=keep",
                ),
            )

            # Setting RULES_PYTHON_ADDITIONAL_INTERPRETER_ARGS falls back to
            # the stage-1 bootstrap script so additional args are honored.
            proc_fallback = subprocess.run(
                (str(relocated / "my-py-tool"), "extra"),
                env={
                    "PATH": "/usr/bin:/bin",
                    "RULES_PYTHON_ADDITIONAL_INTERPRETER_ARGS": "-v",
                },
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc_fallback.returncode, 99)
            self.assertIn("STAGE1_CALLED", proc_fallback.stderr)

    def test_stage1_bootstrap_falls_back_on_unsupported_options(self) -> None:
        cases = (
            ("is_zipfile", {"is_zipfile": "1"}),
            ("resolve_at_runtime", {"resolve_at_runtime": "1"}),
            (
                "non_empty_venv_symlinks",
                {"runtime_venv_symlinks": "lib/foo|_main/pkg/foo"},
            ),
            ("missing_stage2", {"stage2_bootstrap": "_main/pkg/missing.py"}),
            ("escaping_stage2", {"stage2_bootstrap": "../escape.py"}),
            (
                "unsubstituted_sentinel",
                {"stage2_bootstrap": "%stage2_bootstrap%"},
            ),
            (
                "unmatched_python_repo",
                {"python_binary_actual": "other_repo/python3"},
            ),
        )
        for name, kwargs in cases:
            with self.subTest(case=name), tempfile.TemporaryDirectory() as tmp:
                execroot = Path(tmp) / "execroot"
                stage2_py = execroot / "pkg" / "stage2.py"
                stage2_py.parent.mkdir(parents=True, exist_ok=True)
                stage2_py.write_text("# stage2\n", encoding="utf-8")

                rc, _, out_launcher, _ = _generate_compact_python_tool(
                    execroot,
                    entry_body=self._make_rules_python_stage1(**kwargs),
                    extra_manifest_entries=(
                        ("_main/pkg/stage2.py", stage2_py),
                    ),
                )
                self.assertEqual(rc, 0)
                launcher_text = out_launcher.read_text(encoding="utf-8")
                self.assertNotIn(
                    "compact_prebuilt_python/bin/python3.14",
                    launcher_text,
                    msg=f"Expected stage-1 fallback for case={name}",
                )
                self.assertIn(
                    'exec "${_FX_RUNTIME_DIR}"/my_py_bin "$@"', launcher_text
                )

    def test_precompiled_python_stdlib_zip_replaces_matching_version(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            execroot = tmp_path / "execroot"
            bin_dir = execroot / "bazel-out" / "k8-opt" / "bin" / "pkg"
            bin_dir.mkdir(parents=True)

            _, py_entries = _stage_fake_compact_python_repo(execroot)
            entry_point = bin_dir / "my_py_bin"
            entry_point.write_text("#!/bin/bash\nexit 0\n", encoding="utf-8")
            entry_point.chmod(0o755)
            manifest_file = bin_dir / "my_py_bin.runfiles_manifest"
            manifest_file.write_text(
                "\n".join(f"{rloc} {target}" for rloc, target in py_entries)
                + "\n",
                encoding="utf-8",
            )

            precompiled_zip = (
                execroot
                / "bazel-out"
                / "k8-opt"
                / "bin"
                / "build"
                / "bazel"
                / "rules"
                / "host"
                / "fx_python_stdlib_zip.zip"
            )
            precompiled_zip.parent.mkdir(parents=True, exist_ok=True)
            precompiled_bytes = b"PRECOMPILED_STDLIB_ZIP_MARKER"
            precompiled_zip.write_bytes(precompiled_bytes)

            out_launcher = bin_dir / "my-py-tool"
            out_runtime = bin_dir / "my-py-tool.runtime_dir"
            rc = generate_fx_host_tool.main(
                (
                    f"--entry-point={entry_point.relative_to(execroot)}",
                    f"--entry-runfiles-manifest={manifest_file.relative_to(execroot)}",
                    f"--output-launcher={out_launcher}",
                    f"--output-runtime-dir={out_runtime}",
                    f"--bazel-execroot={execroot}",
                    f"--precompiled-python-stdlib-zip={_FAKE_PYTHON_VERSION}={precompiled_zip.relative_to(execroot)}",
                )
            )
            self.assertEqual(rc, 0)

            staged_repo = (
                out_runtime / "my_py_bin.runfiles" / _FAKE_PYTHON_REPO_NAME
            )
            staged_zip = staged_repo / "lib" / "python314.zip"
            self.assertTrue(staged_zip.is_file())
            self.assertEqual(staged_zip.read_bytes(), precompiled_bytes)
            self.assertFalse(
                (staged_repo / f"lib_python{_FAKE_PYTHON_VERSION}.zip").exists()
            )

            # A mismatched version leaves the original compact zip untouched.
            out_launcher_mismatch = bin_dir / "my-py-tool-mismatch"
            out_runtime_mismatch = bin_dir / "my-py-tool-mismatch.runtime_dir"
            rc_mismatch = generate_fx_host_tool.main(
                (
                    f"--entry-point={entry_point.relative_to(execroot)}",
                    f"--entry-runfiles-manifest={manifest_file.relative_to(execroot)}",
                    f"--output-launcher={out_launcher_mismatch}",
                    f"--output-runtime-dir={out_runtime_mismatch}",
                    f"--bazel-execroot={execroot}",
                    f"--precompiled-python-stdlib-zip=3.13={precompiled_zip.relative_to(execroot)}",
                )
            )
            self.assertEqual(rc_mismatch, 0)
            staged_zip_mismatch = (
                out_runtime_mismatch
                / "my_py_bin.runfiles"
                / _FAKE_PYTHON_REPO_NAME
                / "lib"
                / "python314.zip"
            )
            self.assertEqual(
                staged_zip_mismatch.read_bytes(), b"PK\x05\x06" + b"\x00" * 18
            )


if __name__ == "__main__":
    unittest.main()
