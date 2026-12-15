# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

_SCRUBBED_PATH = "/usr/bin:/bin"


def _find_tool_launcher() -> Path:
    rel = "tools/devshell/host_tools/binutils/binutils"
    candidates: list[Path] = []
    for env_var in ("TEST_SRCDIR", "RUNFILES_DIR"):
        base = os.environ.get(env_var)
        if base:
            candidates.append(Path(base) / "_main" / rel)
    candidates.extend((Path(rel), Path("_main") / rel))
    for candidate in candidates:
        if candidate.is_file():
            return candidate.resolve()
    raise FileNotFoundError(f"Could not find binutils launcher in {candidates}")


class BinutilsHostToolTests(unittest.TestCase):
    def setUp(self) -> None:
        self.launcher = _find_tool_launcher()

    def test_bundles_cipd_clang_tools_and_manifests(self) -> None:
        runtime_dir = self.launcher.parent / "binutils.runtime_dir"
        sources_manifest = runtime_dir / "sources.manifest"
        packages_manifest = runtime_dir / "packages.manifest"
        self.assertTrue(sources_manifest.is_file())
        self.assertTrue(packages_manifest.is_file())
        self.assertIn(
            "tools/devshell/host_tools/binutils/binutils.sh",
            sources_manifest.read_text(encoding="utf-8"),
        )
        self.assertIn(
            "tools/devshell/host_tools/binutils/BUILD.bazel",
            packages_manifest.read_text(encoding="utf-8"),
        )

        for tool in ("llvm-objdump", "llvm-readelf"):
            tool_bin = runtime_dir / ".bin" / tool
            self.assertTrue(
                tool_bin.exists(), msg=f"Missing bundled {tool}: {tool_bin}"
            )
            self.assertTrue(os.access(tool_bin, os.X_OK))

    def test_help_lists_llvm_tools_with_scrubbed_path(self) -> None:
        for flag in ("-h", "--help"):
            with self.subTest(flag=flag):
                proc = subprocess.run(
                    [str(self.launcher), flag],
                    env={"PATH": _SCRUBBED_PATH},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, msg=proc.stderr)
                self.assertIn("usage: fx binutils [tool name]", proc.stdout)
                self.assertIn(
                    "The list of LLVM tools accessible is:", proc.stdout
                )
                self.assertIn("\n   objdump\n", proc.stdout)
                self.assertIn("\n   readelf\n", proc.stdout)

    def test_no_args_prints_usage_and_exits_1(self) -> None:
        proc = subprocess.run(
            [str(self.launcher)],
            env={"PATH": _SCRUBBED_PATH},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 1)
        self.assertIn("usage: fx binutils [tool name]", proc.stdout)

    def test_invokes_objdump_and_ignores_poisoned_host_path(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            poison_bin = Path(td) / "poison_bin"
            poison_bin.mkdir()
            poison_objdump = poison_bin / "llvm-objdump"
            poison_objdump.write_text(
                "#!/bin/sh\necho 'POISON_HOST_OBJDUMP_CALLED' >&2\nexit 99\n",
                encoding="utf-8",
            )
            poison_objdump.chmod(0o755)

            proc = subprocess.run(
                [str(self.launcher), "objdump", "--version"],
                env={"PATH": f"{poison_bin}:{_SCRUBBED_PATH}"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertIn("LLVM version", proc.stdout)
            self.assertNotIn("POISON_HOST_OBJDUMP_CALLED", proc.stderr)

    def test_unknown_tool_exits_1_with_error(self) -> None:
        proc = subprocess.run(
            [str(self.launcher), "nonexistent-tool"],
            env={"PATH": _SCRUBBED_PATH},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 1)
        self.assertIn(
            "Prebuilt binutils tool doesn't exist or is not executable:",
            proc.stderr,
        )

    def test_path_traversal_tool_name_rejected(self) -> None:
        proc = subprocess.run(
            [str(self.launcher), "../binutils"],
            env={"PATH": _SCRUBBED_PATH},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 1)
        self.assertIn(
            "Prebuilt binutils tool doesn't exist or is not executable:",
            proc.stderr,
        )

    def test_raw_script_fails_without_fx_runtime_tools_dir(self) -> None:
        raw_script = (
            self.launcher.parent / "binutils.runtime_dir" / "binutils.sh"
        )
        proc = subprocess.run(
            [str(raw_script), "objdump", "--version"],
            env={"PATH": _SCRUBBED_PATH},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 1)
        self.assertIn(
            "Missing bundled LLVM binutils runtime tools", proc.stderr
        )


if __name__ == "__main__":
    unittest.main()
