#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for shared_config_reuse.sh."""

import json
import os
import subprocess
import tempfile
import unittest

CHECKS_DIR = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(CHECKS_DIR, "shared_config_reuse.sh")


def _git(repo: str, *args: str) -> str:
    return subprocess.check_output(
        ["git", "-C", repo, *args], text=True
    ).strip()


def _write_file(repo: str, rel_path: str, content: str) -> None:
    full_path = os.path.join(repo, rel_path)
    os.makedirs(os.path.dirname(full_path), exist_ok=True)
    with open(full_path, "w", encoding="utf-8") as f:
        f.write(content)


def _init_repo(repo: str, files: dict[str, str]) -> str:
    _git(repo, "init", "-q")
    _git(repo, "config", "user.email", "test@example.com")
    _git(repo, "config", "user.name", "Test User")
    for rel_path, content in files.items():
        _write_file(repo, rel_path, content)
    _git(repo, "add", ".")
    _git(repo, "commit", "-q", "-m", "base")
    return _git(repo, "rev-parse", "HEAD")


def _run(
    repo: str,
    base_sha: str,
    target_dirs: list[str],
    changed_files: list[str] | None = None,
) -> list[dict]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")}
    env.update(
        {
            "PLANTER_WORKDIR": repo,
            "PLANTER_CHANGE_BASE": base_sha,
            "PLANTER_RESOLVED_CHANGE_BASE": base_sha,
            "PLANTER_TARGET_DIRS": " ".join(target_dirs),
        }
    )
    if changed_files is not None:
        env["PLANTER_CHANGED_FILES"] = "\n".join(changed_files)
    out = subprocess.run(
        ["bash", SCRIPT], env=env, capture_output=True, text=True, check=True
    )
    return json.loads(out.stdout)


def _ifttt_findings(findings: list[dict]) -> list[dict]:
    return [
        f
        for f in findings
        if f["category"]
        in ("missing_gn_build_arg_ifttt", "unscoped_gn_build_arg_ifttt")
    ]


class SharedConfigReuseIftttTest(unittest.TestCase):
    def test_multiple_preceding_then_change_does_not_skip_lint_check(self):
        """Two LINT.ThenChange markers before declaration must not double-count prev_floor."""
        with tempfile.TemporaryDirectory() as repo:
            base = _init_repo(
                repo,
                {
                    "build/bazel/BUILD.gn": (
                        'generated_file("gn_build_variables_for_bazel") {\n'
                        "  contents = []\n"
                        "}\n"
                    ),
                    "src/area/args.gni": "declare_args() {\n  my_arg = false\n}\n",
                    "src/area/BUILD.gn": 'import("//src/area/args.gni")\n',
                },
            )
            _write_file(
                repo,
                "build/bazel/BUILD.gn",
                'generated_file("gn_build_variables_for_bazel") {\n'
                "  contents = []\n"
                "  # LINT.IfChange(prev_a)\n"
                '  declaration = "//src/prev/a.gni"\n'
                "  import(declaration)\n"
                '  contents += [{ name = "prev_a" }]\n'
                "  # LINT.ThenChange(//src/prev/a.gni)\n"
                "  # LINT.IfChange(prev_b)\n"
                '  contents += [{ name = "prev_b" }]\n'
                "  # LINT.ThenChange(//src/prev/b.py)\n"
                "\n"
                "  # LINT.IfChange(my_arg)\n"
                '  declaration = "//src/area/args.gni"\n'
                "  import(declaration)\n"
                '  contents += [{ name = "my_arg" }]\n'
                "  # LINT.ThenChange(//src/area/args.gni)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/args.gni",
                "declare_args() {\n"
                "  # LINT.IfChange\n"
                "  my_arg = false\n"
                "  # LINT.ThenChange(//build/bazel/BUILD.gn:my_arg)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/BUILD.bazel",
                'load("@fuchsia_build_info//:args.bzl", "my_arg")\n',
            )
            findings = _run(repo, base, ["src/area"])
            self.assertEqual(_ifttt_findings(findings), [])

    def test_missing_if_change_does_not_match_next_block_if_change(self):
        """Missing LINT.IfChange must not falsely match the following export block's marker."""
        with tempfile.TemporaryDirectory() as repo:
            base = _init_repo(
                repo,
                {
                    "build/bazel/BUILD.gn": (
                        'generated_file("gn_build_variables_for_bazel") {\n'
                        "  contents = []\n"
                        "}\n"
                    ),
                    "src/area/args.gni": "declare_args() {\n  my_arg = false\n}\n",
                    "src/area/BUILD.gn": 'import("//src/area/args.gni")\n',
                },
            )
            _write_file(
                repo,
                "build/bazel/BUILD.gn",
                'generated_file("gn_build_variables_for_bazel") {\n'
                "  contents = []\n"
                '  declaration = "//src/area/args.gni"\n'
                "  import(declaration)\n"
                '  contents += [{ name = "my_arg" }]\n'
                "  # LINT.ThenChange(//src/area/args.gni)\n"
                "\n"
                "  # LINT.IfChange(next_arg)\n"
                '  declaration = "//src/next/args.gni"\n'
                "  import(declaration)\n"
                '  contents += [{ name = "next_arg" }]\n'
                "  # LINT.ThenChange(//src/next/args.gni)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/args.gni",
                "declare_args() {\n"
                "  # LINT.IfChange\n"
                "  my_arg = false\n"
                "  # LINT.ThenChange(//build/bazel/BUILD.gn:my_arg)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/BUILD.bazel",
                'load("@fuchsia_build_info//:args.bzl", "my_arg")\n',
            )
            findings = _ifttt_findings(_run(repo, base, ["src/area"]))
            bb_missing = [
                f
                for f in findings
                if f["category"] == "missing_gn_build_arg_ifttt"
                and f["file"] == "build/bazel/BUILD.gn"
            ]
            self.assertEqual(len(bb_missing), 1, findings)

    def test_if_change_after_declaration_before_then_change_accepted(self):
        """LINT.IfChange placed between declaration and LINT.ThenChange is valid."""
        with tempfile.TemporaryDirectory() as repo:
            base = _init_repo(
                repo,
                {
                    "build/bazel/BUILD.gn": (
                        'generated_file("gn_build_variables_for_bazel") {\n'
                        "  contents = []\n"
                        "}\n"
                    ),
                    "src/area/args.gni": "declare_args() {\n  my_arg = false\n}\n",
                    "src/area/BUILD.gn": 'import("//src/area/args.gni")\n',
                },
            )
            _write_file(
                repo,
                "build/bazel/BUILD.gn",
                'generated_file("gn_build_variables_for_bazel") {\n'
                "  contents = []\n"
                '  declaration = "//src/area/args.gni"\n'
                "  import(declaration)\n"
                "  # LINT.IfChange(my_arg)\n"
                '  contents += [{ name = "my_arg" }]\n'
                "  # LINT.ThenChange(//src/area/args.gni:my_arg)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/args.gni",
                "declare_args() {\n"
                "  # LINT.IfChange(my_arg)\n"
                "  my_arg = false\n"
                "  # LINT.ThenChange(//build/bazel/BUILD.gn:my_arg)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/BUILD.bazel",
                'load("@fuchsia_build_info//:args.bzl", "my_arg")\n',
            )
            findings = _run(repo, base, ["src/area"])
            self.assertEqual(_ifttt_findings(findings), [])

    def test_new_scoped_export_ignores_preexisting_unscoped_sibling(self):
        """Adding a scoped export to a .gni with an untouched unscoped sibling must not error."""
        with tempfile.TemporaryDirectory() as repo:
            base = _init_repo(
                repo,
                {
                    "build/bazel/BUILD.gn": (
                        'generated_file("gn_build_variables_for_bazel") {\n'
                        "  contents = []\n"
                        "  # LINT.IfChange\n"
                        '  declaration = "//src/area/args.gni"\n'
                        "  import(declaration)\n"
                        '  contents += [{ name = "old_arg" }]\n'
                        "  # LINT.ThenChange(//src/area/args.gni)\n"
                        "}\n"
                    ),
                    "src/area/args.gni": (
                        "declare_args() {\n"
                        "  # LINT.IfChange\n"
                        "  old_arg = false\n"
                        "  # LINT.ThenChange(//build/bazel/BUILD.gn)\n"
                        "\n"
                        "  new_arg = false\n"
                        "}\n"
                    ),
                    "src/area/BUILD.gn": 'import("//src/area/args.gni")\n',
                },
            )
            _write_file(
                repo,
                "build/bazel/BUILD.gn",
                'generated_file("gn_build_variables_for_bazel") {\n'
                "  contents = []\n"
                "  # LINT.IfChange\n"
                '  declaration = "//src/area/args.gni"\n'
                "  import(declaration)\n"
                '  contents += [{ name = "old_arg" }]\n'
                "  # LINT.ThenChange(//src/area/args.gni)\n"
                "\n"
                "  # LINT.IfChange(new_arg)\n"
                '  declaration = "//src/area/args.gni"\n'
                "  import(declaration)\n"
                '  contents += [{ name = "new_arg" }]\n'
                "  # LINT.ThenChange(//src/area/args.gni)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/args.gni",
                "declare_args() {\n"
                "  # LINT.IfChange\n"
                "  old_arg = false\n"
                "  # LINT.ThenChange(//build/bazel/BUILD.gn)\n"
                "\n"
                "  # LINT.IfChange\n"
                "  new_arg = false\n"
                "  # LINT.ThenChange(//build/bazel/BUILD.gn:new_arg)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/BUILD.bazel",
                'load("@fuchsia_build_info//:args.bzl", "new_arg")\n',
            )
            findings = _run(repo, base, ["src/area"])
            self.assertEqual(_ifttt_findings(findings), [])

    def test_new_unscoped_then_change_on_preexisting_export_flagged(self):
        """Adding an unscoped marker to a preexisting export must be flagged even if a sibling has one."""
        with tempfile.TemporaryDirectory() as repo:
            base = _init_repo(
                repo,
                {
                    "build/bazel/BUILD.gn": (
                        'generated_file("gn_build_variables_for_bazel") {\n'
                        "  contents = []\n"
                        "  # LINT.IfChange\n"
                        '  declaration = "//src/area/args.gni"\n'
                        "  import(declaration)\n"
                        '  contents += [{ name = "other_arg" }, { name = "target_arg" }]\n'
                        "  # LINT.ThenChange(//src/area/args.gni)\n"
                        "}\n"
                    ),
                    "src/area/args.gni": (
                        "declare_args() {\n"
                        "  # LINT.IfChange\n"
                        "  other_arg = false\n"
                        "  # LINT.ThenChange(//build/bazel/BUILD.gn)\n"
                        "\n"
                        "  target_arg = false\n"
                        "}\n"
                    ),
                    "src/area/BUILD.gn": 'import("//src/area/args.gni")\n',
                },
            )
            _write_file(
                repo,
                "src/area/args.gni",
                "declare_args() {\n"
                "  # LINT.IfChange\n"
                "  other_arg = false\n"
                "  # LINT.ThenChange(//build/bazel/BUILD.gn)\n"
                "\n"
                "  # LINT.IfChange\n"
                "  target_arg = false\n"
                "  # LINT.ThenChange(//build/bazel/BUILD.gn)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/BUILD.bazel",
                'load("@fuchsia_build_info//:args.bzl", "target_arg")\n',
            )
            findings = _ifttt_findings(_run(repo, base, ["src/area"]))
            unscoped = [
                f
                for f in findings
                if f["category"] == "unscoped_gn_build_arg_ifttt"
            ]
            self.assertEqual(len(unscoped), 1, findings)
            self.assertEqual(unscoped[0]["line"], 8)

    def test_duplicate_unscoped_then_change_added_to_preexisting_export_flagged(
        self,
    ):
        """Adding a second unscoped LINT.ThenChange around a preexisting export is flagged."""
        with tempfile.TemporaryDirectory() as repo:
            base = _init_repo(
                repo,
                {
                    "build/bazel/BUILD.gn": (
                        'generated_file("gn_build_variables_for_bazel") {\n'
                        "  contents = []\n"
                        "  # LINT.IfChange\n"
                        '  declaration = "//src/area/args.gni"\n'
                        "  import(declaration)\n"
                        '  contents += [{ name = "target_arg" }]\n'
                        "  # LINT.ThenChange(//src/area/args.gni)\n"
                        "}\n"
                    ),
                    "src/area/args.gni": (
                        "declare_args() {\n"
                        "  # LINT.IfChange\n"
                        "  target_arg = false\n"
                        "  # LINT.ThenChange(//build/bazel/BUILD.gn)\n"
                        "}\n"
                    ),
                    "src/area/BUILD.gn": 'import("//src/area/args.gni")\n',
                },
            )
            _write_file(
                repo,
                "src/area/args.gni",
                "# LINT.IfChange\n"
                "declare_args() {\n"
                "  # LINT.IfChange\n"
                "  target_arg = false\n"
                "  # LINT.ThenChange(//build/bazel/BUILD.gn)\n"
                "}\n"
                "# LINT.ThenChange(//build/bazel/BUILD.gn)\n",
            )
            _write_file(
                repo,
                "src/area/BUILD.bazel",
                'load("@fuchsia_build_info//:args.bzl", "target_arg")\n',
            )
            findings = _ifttt_findings(_run(repo, base, ["src/area"]))
            unscoped = [
                f
                for f in findings
                if f["category"] == "unscoped_gn_build_arg_ifttt"
            ]
            self.assertEqual(len(unscoped), 1, findings)

    def test_preexisting_untouched_export_exempted(self):
        """Loading a preexisting exported arg without touching .gni or build/bazel/BUILD.gn passes."""
        with tempfile.TemporaryDirectory() as repo:
            base = _init_repo(
                repo,
                {
                    "build/bazel/BUILD.gn": (
                        'generated_file("gn_build_variables_for_bazel") {\n'
                        "  contents = []\n"
                        '  declaration = "//src/area/args.gni"\n'
                        "  import(declaration)\n"
                        '  contents += [{ name = "legacy_arg" }]\n'
                        "}\n"
                    ),
                    "src/area/args.gni": (
                        "declare_args() {\n" "  legacy_arg = false\n" "}\n"
                    ),
                    "src/area/BUILD.gn": 'import("//src/area/args.gni")\n',
                },
            )
            _write_file(
                repo,
                "src/area/BUILD.bazel",
                'load("@fuchsia_build_info//:args.bzl", "legacy_arg")\n',
            )
            findings = _run(repo, base, ["src/area"])
            self.assertEqual(_ifttt_findings(findings), [])

    def test_outer_ifttt_wrapping_declare_args_accepted(self):
        """IFTTT markers placed outside declare_args() { ... } enclose its args."""
        with tempfile.TemporaryDirectory() as repo:
            base = _init_repo(
                repo,
                {
                    "build/bazel/BUILD.gn": (
                        'generated_file("gn_build_variables_for_bazel") {\n'
                        "  contents = []\n"
                        "}\n"
                    ),
                    "src/area/args.gni": "declare_args() {\n  outer_arg = true\n}\n",
                    "src/area/BUILD.gn": 'import("//src/area/args.gni")\n',
                },
            )
            _write_file(
                repo,
                "build/bazel/BUILD.gn",
                'generated_file("gn_build_variables_for_bazel") {\n'
                "  contents = []\n"
                "  # LINT.IfChange(outer_arg)\n"
                '  declaration = "//src/area/args.gni"\n'
                "  import(declaration)\n"
                '  contents += [{ name = "outer_arg" }]\n'
                "  # LINT.ThenChange(//src/area/args.gni:outer_arg)\n"
                "}\n",
            )
            _write_file(
                repo,
                "src/area/args.gni",
                "# LINT.IfChange(outer_arg)\n"
                "declare_args() {\n"
                "  outer_arg = true\n"
                "}\n"
                "# LINT.ThenChange(//build/bazel/BUILD.gn:outer_arg)\n",
            )
            _write_file(
                repo,
                "src/area/BUILD.bazel",
                'load("@fuchsia_build_info//:args.bzl", "outer_arg")\n',
            )
            findings = _run(repo, base, ["src/area"])
            self.assertEqual(_ifttt_findings(findings), [])

    def test_nested_repo_alias_obscures_config(self):
        with tempfile.TemporaryDirectory() as workdir:
            _init_repo(workdir, {".gitignore": "/vendor/\n"})
            sub_repo = os.path.join(workdir, "vendor", "acme")
            os.makedirs(sub_repo)
            sub_base = _init_repo(
                sub_repo,
                {
                    "foo/BUILD.bazel": (
                        "alias(\n"
                        '    name = "existing_lints",\n'
                        '    actual = "//build/config/rust/lints:clippy_warn_all",\n'
                        ")\n"
                    ),
                },
            )
            _write_file(
                sub_repo,
                "foo/BUILD.bazel",
                (
                    "alias(\n"
                    '    name = "existing_lints",\n'
                    '    actual = "//build/config/rust/lints:clippy_warn_all",\n'
                    ")\n"
                    "alias(\n"
                    '    name = "new_lints",\n'
                    '    actual = "//build/config/rust/lints:clippy_warn_all",\n'
                    ")\n"
                ),
            )
            findings = _run(workdir, sub_base, ["vendor/acme/foo"])
            alias_hits = [
                f for f in findings if f["category"] == "alias_obscures_config"
            ]
            self.assertEqual(len(alias_hits), 1, findings)
            self.assertEqual(
                alias_hits[0]["file"], "vendor/acme/foo/BUILD.bazel"
            )
            self.assertIn("new_lints", alias_hits[0]["message"])


if __name__ == "__main__":
    unittest.main()
