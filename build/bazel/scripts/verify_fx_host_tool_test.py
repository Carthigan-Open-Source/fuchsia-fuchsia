# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build/bazel/scripts/verify_fx_host_tool.sh."""

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path


def _find_verifier_script() -> Path:
    rel = "build/bazel/scripts/verify_fx_host_tool.sh"
    candidates: list[Path] = []
    runfiles_dir = os.environ.get("RUNFILES_DIR")
    if runfiles_dir:
        candidates.append(Path(runfiles_dir) / "_main" / rel)
    test_srcdir = os.environ.get("TEST_SRCDIR")
    if test_srcdir:
        candidates.append(Path(test_srcdir) / "_main" / rel)
    candidates.append(Path("_main") / rel)
    candidates.append(Path(rel))
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(
        f"Could not find verify_fx_host_tool.sh in {candidates}"
    )


def _make_executable(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class VerifyFxHostToolTest(unittest.TestCase):
    def setUp(self) -> None:
        self.verifier = _find_verifier_script()

    def _run_verifier(
        self, args: list[str]
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(self.verifier), *args],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    def test_verify_tool_passes_for_dry_run_and_help(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            launcher = root / "my-tool"
            runtime_dir = root / "my-tool.runtime_dir"
            _make_executable(
                runtime_dir / ".bin" / "helper",
                "#!/bin/sh\necho bundled-helper\n",
            )
            _make_executable(
                launcher,
                """#!/bin/sh
set -eu
if [ "${1:-}" = "--help" ]; then
  echo "usage: fx my-tool [--dry-run]"
  exit 0
fi
if [ "${1:-}" = "--dry-run" ]; then
  test -f "${FUCHSIA_DIR}/.fx-root"
  test -f "${FUCHSIA_DIR}/.fx-build-dir"
  test -f "${FUCHSIA_DIR}/tools/devshell/fx_host_tools.json"
  test -f "${FUCHSIA_BUILD_DIR}/fx.config"
  test -f "${FUCHSIA_BUILD_DIR}/args.json"
  test -f "${FUCHSIA_BUILD_DIR}/product_bundles.json"
  out="$("${0%/*}/my-tool.runtime_dir/.bin/helper")"
  test "${out}" = "bundled-helper"
  echo "DRY RUN OK"
  exit 0
fi
exit 2
""",
            )

            proc = self._run_verifier(
                [
                    f"--launcher-path={launcher}",
                    "--verify-arg=--dry-run",
                ]
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)

    def test_verify_tool_fails_when_tool_uses_poisoned_path_binary(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            launcher = root / "leaky-tool"
            runtime_dir = root / "leaky-tool.runtime_dir"
            _make_executable(
                runtime_dir / ".bin" / "jq",
                "#!/bin/sh\necho real-jq\n",
            )
            _make_executable(
                launcher,
                """#!/bin/sh
set -eu
if [ "${1:-}" = "--help" ]; then
  echo "usage: fx leaky-tool"
  exit 0
fi
jq --version
""",
            )

            proc = self._run_verifier(
                [
                    f"--launcher-path={launcher}",
                    "--verify-arg=--dry-run",
                ]
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("poisoned host binary", proc.stderr)

    def test_verify_tool_fails_even_if_poisoned_binary_error_is_swallowed(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            launcher = root / "swallowing-tool"
            runtime_dir = root / "swallowing-tool.runtime_dir"
            _make_executable(
                runtime_dir / ".bin" / "jq",
                "#!/bin/sh\necho real-jq\n",
            )
            _make_executable(
                launcher,
                """#!/bin/sh
if [ "${1:-}" = "--help" ]; then
  echo "usage: fx swallowing-tool"
  exit 0
fi
jq --version >/dev/null 2>&1 || true
exit 0
""",
            )

            proc = self._run_verifier(
                [
                    f"--launcher-path={launcher}",
                    "--verify-arg=--dry-run",
                ]
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("FAIL [poisoned PATH]", proc.stderr)

    def test_verify_tool_fails_when_help_exits_nonzero(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            launcher = root / "no-help-tool"
            _make_executable(launcher, "#!/bin/sh\nexit 1\n")

            proc = self._run_verifier(
                [
                    f"--launcher-path={launcher}",
                    "--verify-arg=--dry-run",
                ]
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("FAIL [--help]", proc.stderr)

    def test_verify_tool_supports_empty_args_and_custom_exit_code(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            launcher = root / "custom-tool"
            _make_executable(
                launcher,
                """#!/bin/sh
set -eu
if [ "${1:-}" = "--help" ]; then
  echo "usage: fx custom-tool"
  exit 0
fi
test "${CUSTOM_FLAG}" = "yes"
exit 1
""",
            )

            proc = self._run_verifier(
                [
                    f"--launcher-path={launcher}",
                    "--expected-exit-code=1",
                    "--verify-env=CUSTOM_FLAG=yes",
                ]
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)

    def test_expect_runtime_tools_fails_when_bin_dir_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            launcher = root / "missing-rt-tool"
            _make_executable(launcher, "#!/bin/sh\nexit 0\n")

            proc = self._run_verifier(
                [
                    f"--launcher-path={launcher}",
                    "--expect-runtime-tools",
                ]
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("FAIL [runtime_tools]", proc.stderr)

    def test_verify_tool_provides_isolated_tmpdir(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            launcher = root / "tmpdir-tool"
            _make_executable(
                launcher,
                """#!/bin/sh
set -eu
if [ "${1:-}" = "--help" ]; then
  echo "usage: fx tmpdir-tool"
  exit 0
fi
test -n "${TMPDIR}"
test -d "${TMPDIR}"
test "${TMPDIR}" != "/tmp"
""",
            )

            proc = self._run_verifier([f"--launcher-path={launcher}"])
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)


if __name__ == "__main__":
    unittest.main()
