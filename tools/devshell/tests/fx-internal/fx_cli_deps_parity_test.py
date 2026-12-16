#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Parity checks for btf::add_fx_cli_deps and //tools/devshell:fx_bash_test_runtime."""

import os
import pathlib
import subprocess
import tempfile
import unittest

_EXPECTED_MANIFEST_REL = "tools/devshell/fx_cli_expected_runfiles.txt"
_RUNTIME_MANIFEST_REL = "tools/devshell/fx_bash_test_runtime_runfiles.txt"
_FUCHSIA_MOCK_REL = "tools/devshell/tests/lib/fuchsia-mock.sh"

_REQUIRED_RUNTIME_FILES = frozenset(
    {
        "build/profile/procfs.py",
        "build/scripts/lock_utils.py",
        "scripts/fx",
        "tools/devshell/fx_cli/main.py",
        "tools/devshell/jq.fx",
        "tools/devshell/lib/vars.sh",
        "tools/devshell/tests/lib/bash_test_framework.sh",
        "tools/devshell/tests/lib/fuchsia-mock.sh",
        "tools/devshell/tests/lib/mock.sh",
        "tools/devshell/tests/lib/script_runner.sh",
    }
)


def _runfiles_main_root() -> pathlib.Path:
    runfiles_dir = os.environ.get("RUNFILES_DIR")
    if runfiles_dir:
        candidate = pathlib.Path(runfiles_dir) / "_main"
        if candidate.is_dir():
            return candidate
    abs_file = pathlib.Path(__file__).absolute()
    for parent in abs_file.parents:
        if (parent / _EXPECTED_MANIFEST_REL).is_file():
            return parent
    raise AssertionError(
        f"Could not locate runfiles _main root (RUNFILES_DIR={runfiles_dir!r})"
    )


def _read_manifest(path: pathlib.Path) -> list[str]:
    return [
        line
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def _run_bash(
    script: str,
    *,
    cwd: pathlib.Path | None = None,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin")}
    if extra_env:
        env.update(extra_env)
    return subprocess.run(
        ["bash", "-eu", "-c", script],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )


class FxCliDepsParityTest(unittest.TestCase):
    """Verifies btf::add_fx_cli_deps stays aligned with Bazel runfiles."""

    def setUp(self) -> None:
        self.root = _runfiles_main_root()
        self.fuchsia_mock = self.root / _FUCHSIA_MOCK_REL
        self.assertTrue(
            self.fuchsia_mock.is_file(),
            f"Missing staged {self.fuchsia_mock}",
        )

    def _collect_btf_deps(
        self,
        initial_deps: tuple[str, ...] = (),
        *,
        calls: int = 1,
        cwd: pathlib.Path | None = None,
        extra_env: dict[str, str] | None = None,
    ) -> list[str]:
        init_items = " ".join(f'"{d}"' for d in initial_deps)
        call_lines = "\n".join("btf::add_fx_cli_deps" for _ in range(calls))
        script = (
            f'source "{self.fuchsia_mock}"\n'
            f"BT_FILE_DEPS=({init_items})\n"
            f"{call_lines}\n"
            'printf "%s\\n" "${BT_FILE_DEPS[@]}"\n'
        )
        proc = _run_bash(script, cwd=cwd, extra_env=extra_env)
        self.assertEqual(
            proc.returncode,
            0,
            f"btf::add_fx_cli_deps failed: {proc.stderr}",
        )
        return proc.stdout.splitlines()

    def test_matches_staged_fx_cli_and_lock_utils_runfiles(self) -> None:
        expected = _read_manifest(self.root / _EXPECTED_MANIFEST_REL)
        actual = self._collect_btf_deps()
        self.assertEqual(
            actual,
            sorted(set(actual)),
            "btf::add_fx_cli_deps entries must be sorted and unique",
        )
        self.assertEqual(
            actual,
            sorted(set(expected)),
            "btf::add_fx_cli_deps drifted from "
            "//tools/devshell/fx_cli:runtime_files + "
            "//build/scripts:lock_utils transitive default_runfiles",
        )

    def test_fx_bash_test_runtime_stages_all_deps_via_default_runfiles(
        self,
    ) -> None:
        expected = set(_read_manifest(self.root / _EXPECTED_MANIFEST_REL))
        runtime = set(_read_manifest(self.root / _RUNTIME_MANIFEST_REL))

        missing_fx_cli = sorted(expected - runtime)
        self.assertEqual(
            missing_fx_cli,
            [],
            "Missing from //tools/devshell:fx_bash_test_runtime "
            f"default_runfiles: {missing_fx_cli}",
        )
        missing_required = sorted(_REQUIRED_RUNTIME_FILES - runtime)
        self.assertEqual(
            missing_required,
            [],
            "Missing required runtime files from "
            f"//tools/devshell:fx_bash_test_runtime: {missing_required}",
        )
        # Legacy tools/devshell/vendor must not be re-introduced into the
        # shared runtime bundle.
        self.assertNotIn("tools/devshell/vendor", runtime)

        # Confirm host_test() actually materialized every fx_cli dep on disk
        # from test_data = [":fx_bash_test_runtime"].
        for rel_path in sorted(expected | _REQUIRED_RUNTIME_FILES):
            self.assertTrue(
                (self.root / rel_path).is_file(),
                f"Expected staged runfile missing on disk: {rel_path}",
            )

    def test_idempotent_and_preserves_existing_entries(self) -> None:
        baseline = self._collect_btf_deps()
        initial = ("scripts/fx", "tools/devshell/lib/platform.sh")
        actual = self._collect_btf_deps(initial_deps=initial, calls=2)
        expected = list(initial) + [d for d in baseline if d not in initial]
        self.assertEqual(actual, expected)

    def test_safe_on_subshell_resource_without_bt_deps_root(self) -> None:
        baseline = self._collect_btf_deps()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            # Re-source with BT_DEPS_ROOT unset and BT_TEMP_DIR set to an
            # isolated directory, matching bash_test_framework.sh subshells.
            actual = self._collect_btf_deps(
                cwd=tmp_path,
                extra_env={"BT_TEMP_DIR": str(tmp_path)},
            )
        self.assertEqual(actual, baseline)

    def test_rejects_unexpected_arguments_without_mutating_deps(self) -> None:
        script = (
            f'source "{self.fuchsia_mock}"\n'
            'BT_FILE_DEPS=("scripts/fx")\n'
            "if btf::add_fx_cli_deps unexpected 2>/dev/null; then\n"
            "  exit 1\n"
            "fi\n"
            'printf "%s\\n" "${BT_FILE_DEPS[@]}"\n'
        )
        proc = _run_bash(script)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout.splitlines(), ["scripts/fx"])


if __name__ == "__main__":
    unittest.main()
