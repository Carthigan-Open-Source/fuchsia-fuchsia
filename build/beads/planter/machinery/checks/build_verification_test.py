#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import pathlib
import subprocess
import tempfile
import unittest

_CHECKS_DIR = pathlib.Path(__file__).resolve().parent


class BuildVerificationTest(unittest.TestCase):
    def test_too_many_test_footer_lines(self) -> None:
        script = _CHECKS_DIR / "build_verification.sh"
        env = dict(os.environ)

        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(
                ["git", "config", "user.email", "test@example.com"],
                cwd=repo,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test User"],
                cwd=repo,
                check=True,
            )
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                "#!/bin/bash\n", encoding="utf-8"
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "src").mkdir(parents=True)
            (repo / "src" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "foo", srcs = ["foo.cc"], alwayslink = True)\n',
                encoding="utf-8",
            )
            (repo / "src" / "foo.cc").write_text(
                "int main() { return 0; }\n", encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=repo, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            # 4 lines total, but one is shac check, so it should not trigger it
            commit_msg = (
                "[bazel_migration] //src\n\n"
                "Bazel-Migration-Target: //src:foo\n"
                "Test: fx bazel test --config=fuchsia_platform //src:foo\n"
                "Test: fx bazel test --config=host //src:foo\n"
                "Test: fx build\n"
                "Test: fx host-tool shac check\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            (repo / "src" / "foo.cc").write_text(
                "int main() { return 1; }\n", encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", commit_msg], cwd=repo, check=True
            )

            run_env = dict(
                env,
                PLANTER_WORKDIR=str(repo),
                PLANTER_TARGET_DIR="src",
                PLANTER_CHANGE_BASE=base_sha,
            )
            out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            cats = {f["category"] for f in out}
            self.assertNotIn("too_many_test_footer_lines", cats)

            # 4 lines total, none are shac check/fx lint
            commit_msg_bad = (
                "[bazel_migration] //src\n\n"
                "Bazel-Migration-Target: //src:foo\n"
                "Test: fx bazel test --config=fuchsia_platform //src:foo\n"
                "Test: fx bazel test --config=host //src:foo\n"
                "Test: fx build\n"
                "Test: fx build 2\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345679\n"
            )
            subprocess.run(
                ["git", "commit", "--amend", "-q", "-m", commit_msg_bad],
                cwd=repo,
                check=True,
            )

            out_bad = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            cats_bad = {f["category"] for f in out_bad}
            self.assertIn("too_many_test_footer_lines", cats_bad)

    def _run_shac_check(
        self, devshell_sources: dict[str, str], dry_run: bool
    ) -> list[dict[str, str]]:
        """Runs build_verification.sh on a checkout with the given devshell
        sources and returns its findings. Outside dry-run mode the fake `fx`
        fails `fx lint` and passes every other command."""
        script = _CHECKS_DIR / "build_verification.sh"
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                '#!/bin/bash\nif [[ "$1" == lint ]]; then\n'
                '  echo "shac: fail: lint failed"\n  exit 1\nfi\n',
                encoding="utf-8",
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "tools" / "devshell").mkdir(parents=True)
            for name, text in devshell_sources.items():
                (repo / "tools" / "devshell" / name).write_text(
                    text, encoding="utf-8"
                )
            (repo / "src").mkdir()
            (repo / "src" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "foo", srcs = ["foo.cc"])\n',
                encoding="utf-8",
            )
            (repo / "src" / "foo.cc").write_text(
                "int main() { return 0; }\n", encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=repo, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()
            (repo / "src" / "foo.cc").write_text(
                "int main() { return 1; }\n", encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //src\n\n"
                    "Bazel-Migration-Target: //src:foo\n"
                    "Test: fx build\n"
                    "Test: fx lint\n"
                    "Change-Id: I1234567890abcdef1234567890abcdef12345678\n",
                ],
                cwd=repo,
                check=True,
            )

            run_env = dict(
                os.environ,
                PLANTER_WORKDIR=str(repo),
                PLANTER_TARGET_DIR="src",
                PLANTER_CHANGE_BASE=base_sha,
                PLANTER_BUILD_NO_REUSE="1",
                PLANTER_BUILD_DRY_RUN="1" if dry_run else "0",
            )
            return json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )

    def _shac_check_dry_run_command(
        self, devshell_sources: dict[str, str]
    ) -> str:
        out = self._run_shac_check(devshell_sources, dry_run=True)
        msgs = [
            f["message"]
            for f in out
            if f["category"] == "build_dry_run"
            and "shac_check would run" in f["message"]
        ]
        self.assertEqual(len(msgs), 1, out)
        return msgs[0]

    def _shac_check_remediation(self, devshell_sources: dict[str, str]) -> str:
        out = self._run_shac_check(devshell_sources, dry_run=False)
        failures = [
            f for f in out if f["category"] == "build_failure_shac_check"
        ]
        self.assertEqual(len(failures), 1, out)
        return failures[0]["remediation"]

    def test_shac_check_omits_include_untracked_on_old_checkout(self) -> None:
        # Checkouts before `fx lint --include-untracked` existed forward the
        # unknown flag to shac, which rejects it.
        old_sources = {
            "lint": "## usage: fx lint [--all] [--fail-level <level>]\n",
            "lint.py": 'parser.add_argument("--all", action="store_true")\n',
            "format-code": "## usage: fx format-code [--all]\n",
            "format_code.py": 'parser.add_argument("--all")\n',
        }
        self.assertIn(
            "`fx lint --fail-level=warning`",
            self._shac_check_dry_run_command(old_sources),
        )
        remediation = self._shac_check_remediation(old_sources)
        self.assertIn("(`fx format-code`)", remediation)
        self.assertNotIn("--include-untracked", remediation)

    def test_shac_check_passes_include_untracked_when_supported(self) -> None:
        new_sources = {
            "lint": "##   --include-untracked\n",
            "lint.py": 'parser.add_argument(\n    "--include-untracked",\n)\n',
            "format-code": "##   --include-untracked\n",
            "format_code.py": 'parser.add_argument(\n    "--include-untracked",\n)\n',
        }
        self.assertIn(
            "`fx lint --include-untracked --fail-level=warning`",
            self._shac_check_dry_run_command(new_sources),
        )
        self.assertIn(
            "(`fx format-code --include-untracked`)",
            self._shac_check_remediation(new_sources),
        )

    def test_preexisting_host_test_failure_allows_host_build_footer(
        self,
    ) -> None:
        script = _CHECKS_DIR / "build_verification.sh"
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(
                ["git", "config", "user.email", "builder"],
                cwd=repo,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test User"],
                cwd=repo,
                check=True,
            )
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                "#!/bin/bash\n"
                'if [[ "$1" == bazel && "$2" == test ]]; then\n'
                "  echo \"ERROR: missing input file '//third_party/broken:missing.h'\"\n"
                "  exit 1\n"
                "fi\n"
                "exit 0\n",
                encoding="utf-8",
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "src").mkdir(parents=True)
            (repo / "src" / "BUILD.gn").write_text(
                'source_set("foo") {}\n', encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=repo, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            (repo / "src" / "BUILD.bazel").write_text(
                'load("//build/bazel/rules/cc:host_cc_test.bzl", "host_cc_test")\n'
                'host_cc_test(name = "foo_test", srcs = ["foo_test.cc"])\n',
                encoding="utf-8",
            )
            (repo / "src" / "foo_test.cc").write_text(
                "int main() { return 0; }\n", encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            build_footer_msg = (
                "[bazel_migration] //src\n\n"
                "Bazel-Migration-Target: //src:foo_test\n"
                "Test: fx bazel build --config=host //src:all\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345680\n"
            )
            subprocess.run(
                ["git", "commit", "-q", "-m", build_footer_msg],
                cwd=repo,
                check=True,
            )
            run_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            } | {
                "PLANTER_WORKDIR": str(repo),
                "PLANTER_TARGET_DIR": "src",
                "PLANTER_CHANGE_BASE": base_sha,
                "PLANTER_BUILD_NO_REUSE": "1",
            }
            out_build = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            cats_build = {f["category"] for f in out_build}
            self.assertIn(
                "preexisting_failure_bazel_test_host", cats_build, out_build
            )
            self.assertNotIn(
                "test_footer_external_repo_failure", cats_build, out_build
            )

            test_footer_msg = (
                "[bazel_migration] //src\n\n"
                "Bazel-Migration-Target: //src:foo_test\n"
                "Test: fx bazel test --config=host //src:all\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345680\n"
            )
            subprocess.run(
                ["git", "commit", "--amend", "-q", "-m", test_footer_msg],
                cwd=repo,
                check=True,
            )
            out_test = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            cats_test = {f["category"] for f in out_test}
            self.assertIn(
                "test_footer_external_repo_failure", cats_test, out_test
            )

    def test_exported_tests_follow_bazel_test_suite_patterns(self) -> None:
        script = _CHECKS_DIR / "build_verification.sh"

        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(
                ["git", "config", "user.email", "test@example.com"],
                cwd=repo,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test User"],
                cwd=repo,
                check=True,
            )
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                "#!/bin/bash\n", encoding="utf-8"
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "src" / "foo").mkdir(parents=True)
            (repo / "src" / "BUILD.gn").write_text(
                'bazel_test_suite("bazel_tests") {\n'
                '  tests = [ "//src/..." ]\n'
                '  exclude_tests = [ "//src/foo:excluded_test" ]\n'
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=repo, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()
            (repo / "src" / "foo" / "BUILD.bazel").write_text(
                'host_test(name = "selected_test")\n'
                'host_test(name = "excluded_test")\n'
                'host_test(name = "manual_test", tags = ["manual"])\n'
                # host_rustc_test doesn't forward tags, so patterns still find it.
                'host_rustc_test(name = "manual_rust_test", tags = ["manual"])\n'
                'fx_test(name = "device_test")\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "[bazel_migration] //src/foo"],
                cwd=repo,
                check=True,
            )

            out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)],
                    env={
                        k: v
                        for k, v in os.environ.items()
                        if not k.startswith("PLANTER_")
                    }
                    | {
                        "PLANTER_WORKDIR": str(repo),
                        "PLANTER_TARGET_DIR": "src/foo",
                        "PLANTER_CHANGE_BASE": base_sha,
                        "PLANTER_BUILD_DRY_RUN": "1",
                    },
                    text=True,
                )
            )
            msgs = [
                f["message"]
                for f in out
                if "bazel_tests_exported would check" in f.get("message", "")
            ]
            self.assertEqual(len(msgs), 1, out)
            exported = set(msgs[0].rsplit(" for ", 1)[1].split())
            self.assertEqual(
                exported,
                {
                    "//src/foo:selected_test",
                    "//src/foo:manual_rust_test",
                    "//src/foo:device_test",
                },
            )

    def _run_golden_gn_failure(
        self, comparisons: list[dict[str, str]]
    ) -> list[dict[str, str]]:
        """Runs build_verification.sh when fx build fails on a verify_golden_files.py ACTION."""
        script = _CHECKS_DIR / "build_verification.sh"
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(
                ["git", "config", "user.email", "builder"],
                cwd=repo,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test User"],
                cwd=repo,
                check=True,
            )
            build_dir = repo / "out" / "default"
            comp_rel = "gen/pkg/golden/check.json.comparisons.json"
            (build_dir / "gen" / "pkg" / "golden").mkdir(parents=True)
            (build_dir / comp_rel).write_text(
                json.dumps(comparisons), encoding="utf-8"
            )
            (repo / ".fx-build-dir").write_text(
                "out/default\n", encoding="utf-8"
            )
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                "#!/bin/bash\n"
                'if [[ "$1" == build ]]; then\n'
                "  echo '[1/10] ACTION //pkg/golden:check(//build/toolchain/fuchsia:x64)'\n"
                "  echo 'FAILED: [code=1] gen/pkg/golden/check.verified'\n"
                '  echo "python3 ../../build/testing/verify_golden_files.py '
                f"--comparisons {comp_rel} "
                '--label //pkg/golden:check\\(//build/toolchain/fuchsia:x64\\)"\n'
                "  echo 'Error: Golden file mismatch: ../../pkg/golden/expected.json'\n"
                "  exit 1\n"
                "fi\n"
                "exit 0\n",
                encoding="utf-8",
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "src").mkdir(parents=True)
            (repo / "src" / "BUILD.gn").write_text(
                'source_set("foo") {}\n', encoding="utf-8"
            )
            (repo / "pkg" / "golden").mkdir(parents=True)
            (repo / "pkg" / "golden" / "BUILD.gn").write_text(
                'golden_files("check") {}\n', encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=repo, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            (repo / "src" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "foo", srcs = ["foo.cc"])\n',
                encoding="utf-8",
            )
            (repo / "src" / "foo.cc").write_text(
                "int main() { return 0; }\n", encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //src\n\n"
                    "Bazel-Migration-Target: //src:foo\n"
                    "Test: fx bazel build --config=fuchsia_platform @//src:foo\n"
                    "Change-Id: I1234567890abcdef1234567890abcdef12345681\n",
                ],
                cwd=repo,
                check=True,
            )
            run_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            } | {
                "PLANTER_WORKDIR": str(repo),
                "PLANTER_TARGET_DIR": "src",
                "PLANTER_CHANGE_BASE": base_sha,
                "PLANTER_BUILD_NO_REUSE": "1",
            }
            return json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )

    def test_unrelated_golden_action_failure_is_preexisting(self) -> None:
        out = self._run_golden_gn_failure(
            [
                {
                    "candidate": "gen/pkg/golden/actual.json",
                    "golden": "pkg/golden/expected.json",
                }
            ]
        )
        cats = {f["category"] for f in out}
        self.assertIn("preexisting_failure_gn_build", cats, out)
        self.assertNotIn("build_failure_gn_build", cats, out)

    def test_related_golden_action_failure_stays_error(self) -> None:
        out = self._run_golden_gn_failure(
            [
                {
                    "candidate": "gen/src/actual.json",
                    "golden": "pkg/golden/expected.json",
                }
            ]
        )
        cats = {f["category"] for f in out}
        self.assertIn("build_failure_gn_build", cats, out)
        self.assertNotIn("preexisting_failure_gn_build", cats, out)


if __name__ == "__main__":
    unittest.main()
