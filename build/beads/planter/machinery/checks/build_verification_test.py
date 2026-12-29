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
                # host_rustc_test, wrap_host_rust_test,
                # define_and_wrap_host_rust_test, and host_go_test forward tags
                # to host_test, so recursive patterns ignore them.
                'host_rustc_test(name = "manual_rust_test", tags = ["manual"])\n'
                'wrap_host_rust_test(name = "manual_wrap_rust_test", binary_name = "b", tags = ["manual"])\n'
                'define_and_wrap_host_rust_test(name = "manual_define_wrap_rust_test", rust_test_rule = rustc_test, visibility = [], tags = ["manual"])\n'
                'host_go_test(name = "manual_go_test", tags = ["manual"])\n'
                # host_cc_test doesn't forward tags to host_test, so patterns
                # still find it.
                'host_cc_test(name = "manual_cc_test", tags = ["manual"])\n'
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
                    "//src/foo:manual_cc_test",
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

    def _run_gn_action_failure_with_fx_ninja(
        self, ninja_inputs: list[str]
    ) -> list[dict[str, str]]:
        """Runs build_verification.sh when fx build fails on a general GN ACTION and
        ninja is absent from PATH, requiring `fx --dir ... ninja -C <abs_build_dir>`.
        """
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
            build_dir.mkdir(parents=True)
            (build_dir / "build.ninja").write_text("# stub\n", encoding="utf-8")
            (repo / ".fx-build-dir").write_text(
                "out/default\n", encoding="utf-8"
            )
            inputs_txt = "\\n".join(ninja_inputs)
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                "#!/bin/bash\n"
                'if [[ "$1" == build ]]; then\n'
                "  echo '[7/10] ACTION //pkg/other:gen_cfg(//build/toolchain/fuchsia:x64)'\n"
                "  echo 'FAILED: [code=1] gen/pkg/other/out.json5'\n"
                "  echo 'python3 ../../pkg/other/gen.py --output gen/pkg/other/out.json5'\n"
                "  echo 'Error: validation failed in ../../pkg/other/input.json5'\n"
                "  exit 1\n"
                "fi\n"
                'if [[ "$1" == --dir && "$3" == ninja ]]; then\n'
                f'  if [[ "$4" != -C || "$5" != "{build_dir}" ]]; then\n'
                "    echo \"ninja: error: loading 'build.ninja': No such file or directory\" >&2\n"
                "    exit 1\n"
                "  fi\n"
                '  if [[ "$6" == -t && "$7" == inputs && "$8" == gen/pkg/other/out.json5 ]]; then\n'
                f'    printf "{inputs_txt}\\n"\n'
                "    exit 0\n"
                "  fi\n"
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
            (repo / "pkg" / "other").mkdir(parents=True)
            (repo / "pkg" / "other" / "BUILD.gn").write_text(
                'action("gen_cfg") {}\n', encoding="utf-8"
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
                    "Change-Id: I1234567890abcdef1234567890abcdef12345682\n",
                ],
                cwd=repo,
                check=True,
            )
            path_no_ninja = os.pathsep.join(
                d
                for d in os.environ.get("PATH", "").split(os.pathsep)
                if d and not os.path.isfile(os.path.join(d, "ninja"))
            )
            run_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            } | {
                "PATH": path_no_ninja,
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

    def test_unrelated_gn_action_failure_uses_fx_ninja_dash_c(self) -> None:
        out = self._run_gn_action_failure_with_fx_ninja(
            ["../../pkg/other/input.json5", "../../third_party/other/reg.pb"]
        )
        cats = {f["category"] for f in out}
        self.assertIn("preexisting_failure_gn_build", cats, out)
        self.assertNotIn("build_failure_gn_build", cats, out)

    def test_related_gn_action_failure_stays_error(self) -> None:
        out = self._run_gn_action_failure_with_fx_ninja(
            ["../../pkg/other/input.json5", "../../src/foo.cc"]
        )
        cats = {f["category"] for f in out}
        self.assertIn("build_failure_gn_build", cats, out)
        self.assertNotIn("preexisting_failure_gn_build", cats, out)

    def test_nested_repo_shac_check_runs_fx_lint_from_git_root(self) -> None:
        script = _CHECKS_DIR / "build_verification.sh"
        with tempfile.TemporaryDirectory() as tmp:
            ws = pathlib.Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=ws, check=True)
            subprocess.run(
                ["git", "config", "user.email", "test-user"],
                cwd=ws,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test User"],
                cwd=ws,
                check=True,
            )
            (ws / ".gitignore").write_text("/vendor/\n", encoding="utf-8")
            (ws / "tools" / "devshell").mkdir(parents=True)
            (ws / "tools" / "devshell" / "lint").write_text(
                "##   --include-untracked\n", encoding="utf-8"
            )
            cwd_log = ws / "fx_cwd.log"
            (ws / "scripts").mkdir()
            (ws / "scripts" / "fx").write_text(
                "#!/bin/bash\n"
                f'echo "$1:$(pwd)" >> "{cwd_log}"\n'
                'if [[ "$1" == lint && -n "${FAKE_LINT_OUT:-}" ]]; then\n'
                '  printf "%s\\n" "$FAKE_LINT_OUT"\n'
                "  exit 1\n"
                "fi\n"
                "exit 0\n",
                encoding="utf-8",
            )
            os.chmod(ws / "scripts" / "fx", 0o755)
            subprocess.run(["git", "add", "."], cwd=ws, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "root base"], cwd=ws, check=True
            )

            sub = ws / "vendor" / "acme"
            (sub / "foo").mkdir(parents=True)
            (sub / "other").mkdir(parents=True)
            subprocess.run(["git", "init", "-q"], cwd=sub, check=True)
            subprocess.run(
                ["git", "config", "user.email", "test-user"],
                cwd=sub,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test User"],
                cwd=sub,
                check=True,
            )
            (sub / "foo" / "BUILD.gn").write_text(
                'source_set("demo") {}\n', encoding="utf-8"
            )
            (sub / "foo" / "demo.cc").write_text(
                "int demo() { return 0; }\n", encoding="utf-8"
            )
            (sub / "other" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "other")\n', encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "sub base"], cwd=sub, check=True
            )
            sub_base = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=sub, text=True
            ).strip()

            (sub / "foo" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "demo", srcs = ["demo.cc"])\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=sub, check=True)
            pkg_rel = "vendor/acme/foo"
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    f"[bazel_migration] //{pkg_rel}\n\n"
                    f"Bazel-Migration-Target: //{pkg_rel}:demo\n"
                    "Test: fx build\n"
                    "Test: fx lint\n"
                    "Change-Id: I1234567890abcdef1234567890abcdef12345678\n",
                ],
                cwd=sub,
                check=True,
            )

            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            # 1. Dry-run notes that shac_check runs in vendor/acme.
            dry_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=pkg_rel,
                PLANTER_CHANGE_BASE=sub_base,
                PLANTER_BUILD_DRY_RUN="1",
            )
            dry_out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=dry_env, text=True
                )
            )
            shac_dry = [
                f["message"]
                for f in dry_out
                if f["category"] == "build_dry_run"
                and "shac_check would run" in f["message"]
            ]
            self.assertEqual(len(shac_dry), 1, dry_out)
            self.assertIn("in `vendor/acme`", shac_dry[0])

            # 2. Real run invokes `fx lint` from vendor/acme and `fx build`/`bazel` from ws.
            # A repo-relative shac finding in the changed file maps to workspace-relative.
            fail_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=pkg_rel,
                PLANTER_CHANGE_BASE=sub_base,
                PLANTER_BUILD_NO_REUSE="1",
                FAKE_LINT_OUT="[bazel_no_public_target_visibility/error] foo/BUILD.bazel(1): bad vis",
            )
            fail_out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=fail_env, text=True
                )
            )
            logged = dict(
                line.split(":", 1)
                for line in cwd_log.read_text(encoding="utf-8").splitlines()
                if ":" in line
            )
            self.assertEqual(
                os.path.realpath(logged["lint"]),
                os.path.realpath(str(sub)),
                logged,
            )
            self.assertEqual(
                os.path.realpath(logged["build"]),
                os.path.realpath(str(ws)),
                logged,
            )
            shac_errs = [
                f
                for f in fail_out
                if f["category"] == "build_failure_shac_check"
            ]
            self.assertEqual(len(shac_errs), 1, fail_out)
            self.assertEqual(
                shac_errs[0]["file"], "vendor/acme/foo/BUILD.bazel"
            )

            # 3. Repo-relative shac finding in an untouched file is classified as preexisting.
            pre_env = dict(
                fail_env,
                FAKE_LINT_OUT="[bazel_no_public_target_visibility/error] other/BUILD.bazel(1): unrelated",
            )
            pre_out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=pre_env, text=True
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "preexisting_failure_shac_check"
                    for f in pre_out
                ),
                pre_out,
            )
            self.assertFalse(
                any(
                    f["category"] == "build_failure_shac_check" for f in pre_out
                ),
                pre_out,
            )

    def _run_ninja_missing_source(
        self,
        missing_rel: str,
        needed_by: str,
        *,
        modify_src_build_gn: bool = False,
        no_reuse: bool = True,
        fx_build_script: str | None = None,
    ) -> list[dict[str, str]]:
        """Runs build_verification.sh with an assembly-only removal (empty bazel_dirs)
        where unscoped `fx build` fails on a Ninja missing-source error."""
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
            if fx_build_script is None:
                fx_build_script = (
                    f"  echo \"ninja: error: '../../{missing_rel}', needed by '{needed_by}', missing and no known rule to make it\"\n"
                    "  exit 1\n"
                )
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                "#!/bin/bash\n"
                'if [[ "$1" == build ]]; then\n'
                f"{fx_build_script}"
                "fi\n"
                "exit 0\n",
                encoding="utf-8",
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "bundles" / "assembly" / "bazel_inputs" / "sub").mkdir(
                parents=True
            )
            (repo / "bundles" / "assembly" / "BUILD.bazel").write_text(
                'assembly_resources_directory(name = "resources", srcs = ["@gn_targets//pkg:rev"])\n',
                encoding="utf-8",
            )
            (
                repo / "bundles" / "assembly" / "bazel_inputs" / "BUILD.gn"
            ).write_text(
                'group("resources") { deps = ["//bundles/assembly/bazel_inputs/sub:rev"] }\n',
                encoding="utf-8",
            )
            (
                repo
                / "bundles"
                / "assembly"
                / "bazel_inputs"
                / "sub"
                / "BUILD.gn"
            ).write_text('bazel_input_file("rev") {}\n', encoding="utf-8")
            if modify_src_build_gn:
                (repo / "src").mkdir()
                (repo / "src" / "BUILD.gn").write_text(
                    'group("src") { deps = [] }\n', encoding="utf-8"
                )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=repo, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            (repo / "bundles" / "assembly" / "BUILD.bazel").write_text(
                'assembly_resources_directory(name = "resources", srcs = ["//pkg:rev"])\n',
                encoding="utf-8",
            )
            (
                repo / "bundles" / "assembly" / "bazel_inputs" / "BUILD.gn"
            ).write_text(
                'group("resources") { deps = [] }\n',
                encoding="utf-8",
            )
            (
                repo
                / "bundles"
                / "assembly"
                / "bazel_inputs"
                / "sub"
                / "BUILD.gn"
            ).unlink()
            if modify_src_build_gn:
                (repo / "src" / "BUILD.gn").write_text(
                    'group("src") { testonly = true\n  deps = [] }\n',
                    encoding="utf-8",
                )
            subprocess.run(["git", "add", "-A"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //bundles/assembly/bazel_inputs/sub\n\n"
                    "Bazel-Migration-Target: //bundles/assembly/bazel_inputs/sub:rev\n"
                    "Test: fx lint\n"
                    "Change-Id: I1234567890abcdef1234567890abcdef12345682\n",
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
                "PLANTER_TARGET_DIR": "bundles/assembly/bazel_inputs/sub",
                "PLANTER_CHANGE_BASE": base_sha,
            }
            if no_reuse:
                run_env["PLANTER_BUILD_NO_REUSE"] = "1"
            out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            if not no_reuse:
                out2 = json.loads(
                    subprocess.check_output(
                        ["bash", str(script)], env=run_env, text=True
                    )
                )
                return out + [{"_second_run": out2}]
            return out

    def test_unrelated_ninja_missing_source_without_bazel_dirs_is_preexisting(
        self,
    ) -> None:
        out = self._run_ninja_missing_source(
            "third_party/curl/src/lib/curl_refcount.c",
            "host_x64/obj/third_party/curl/src/lib/libcurl.curl_refcount.c.o",
        )
        cats = {f["category"] for f in out}
        self.assertIn("preexisting_failure_gn_build", cats, out)
        self.assertNotIn("build_failure_gn_build", cats, out)
        pre_msgs = [
            f["message"]
            for f in out
            if f["category"] == "preexisting_failure_gn_build"
        ]
        self.assertTrue(
            any("only `shac_check` verified the change" in m for m in pre_msgs),
            pre_msgs,
        )

    def test_unrelated_ninja_missing_source_with_src_build_gn_modified_and_no_reuse_cache(
        self,
    ) -> None:
        out = self._run_ninja_missing_source(
            "third_party/curl/src/lib/curl_refcount.c",
            "host_x64/obj/third_party/curl/src/lib/libcurl.curl_refcount.c.o",
            modify_src_build_gn=True,
            no_reuse=False,
        )
        first = [f for f in out if "_second_run" not in f]
        second = out[-1]["_second_run"]
        cats1 = {f["category"] for f in first}
        self.assertIn("preexisting_failure_gn_build", cats1, first)
        self.assertNotIn("build_failure_gn_build", cats1, first)
        cats2 = {f["category"] for f in second}
        self.assertNotIn("build_reused", cats2, second)
        self.assertIn("preexisting_failure_gn_build", cats2, second)

    def test_related_ninja_missing_source_in_changed_excluded_pkg_stays_error(
        self,
    ) -> None:
        out = self._run_ninja_missing_source(
            "bundles/assembly/bazel_inputs/missing.txt",
            "obj/bundles/assembly/bazel_inputs/resources.stamp",
        )
        cats = {f["category"] for f in out}
        self.assertIn("build_failure_gn_build", cats, out)
        self.assertNotIn("preexisting_failure_gn_build", cats, out)

    def test_non_missing_source_gn_failure_without_bazel_dirs_stays_error(
        self,
    ) -> None:
        out = self._run_ninja_missing_source(
            "",
            "",
            fx_build_script=(
                "  echo '[1/2] CXX obj/other/pkg/lib.o'\n"
                "  echo 'FAILED: [code=1] obj/other/pkg/lib.o'\n"
                "  echo 'clang++ -I../../third_party/missing_sub/include -c ../../other/pkg/lib.cc'\n"
                "  echo '../../other/pkg/lib.cc:1:10: fatal error: \"foo.h\" file not found'\n"
                "  exit 1\n"
            ),
        )
        cats = {f["category"] for f in out}
        self.assertIn("build_failure_gn_build", cats, out)
        self.assertNotIn("preexisting_failure_gn_build", cats, out)

    def test_preexisting_all_failure_allows_passing_specific_bazel_footers(
        self,
    ) -> None:
        script = _CHECKS_DIR / "build_verification.sh"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            repo = tmp_path / "repo"
            repo.mkdir()
            log_file = tmp_path / "fx-probe.log"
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
                f'echo "$@" >> "{log_file}"\n'
                'if [[ "$1" == bazel && "$2" == build ]]; then\n'
                '  for arg in "$@"; do\n'
                '    if [[ "$arg" == *":all" || "$arg" == *":demo_test_pkg" ]]; then\n'
                "      echo \"ERROR: missing input file '//third_party/external_tool:tool'\"\n"
                "      exit 1\n"
                "    fi\n"
                "  done\n"
                "fi\n"
                "exit 0\n",
                encoding="utf-8",
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "src" / "demo").mkdir(parents=True)
            (repo / "src" / "demo" / "BUILD.gn").write_text(
                'source_set("demo") {}\n', encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=repo, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            (repo / "src" / "demo" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "demo", srcs = ["demo.cc"])\n'
                'fx_cc_test_binary(name = "demo_test", srcs = ["demo_test.cc"])\n'
                'fx_unittest_package(name = "demo_test_pkg", unit_tests = [":demo_test"])\n',
                encoding="utf-8",
            )
            (repo / "src" / "demo" / "demo.cc").write_text(
                "int f() { return 0; }\n", encoding="utf-8"
            )
            (repo / "src" / "demo" / "demo_test.cc").write_text(
                "int main() { return 0; }\n", encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)

            passing_msg = (
                "[bazel_migration] //src/demo\n\n"
                "Bazel-Migration-Target: //src/demo:demo\n"
                "Test: fx bazel build --config=fuchsia_platform @//src/demo\n"
                "Test: fx bazel build --config=fuchsia_platform @//src/demo:demo_test\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345682\n"
            )
            subprocess.run(
                ["git", "commit", "-q", "-m", passing_msg],
                cwd=repo,
                check=True,
            )
            run_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            } | {
                "PLANTER_WORKDIR": str(repo),
                "PLANTER_TARGET_DIR": "src/demo",
                "PLANTER_CHANGE_BASE": base_sha,
            }
            out_pass = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            cats_pass = {f["category"] for f in out_pass}
            self.assertIn(
                "preexisting_failure_bazel_build_fuchsia", cats_pass, out_pass
            )
            self.assertNotIn(
                "test_footer_external_repo_failure", cats_pass, out_pass
            )

            # Reused build hit should skip re-probing already-verified Test: footers.
            log_file.write_text("", encoding="utf-8")
            out_reused = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            cats_reused = {f["category"] for f in out_reused}
            self.assertIn("build_reused", cats_reused, out_reused)
            self.assertNotIn(
                "test_footer_external_repo_failure", cats_reused, out_reused
            )
            self.assertNotIn(
                "bazel build", log_file.read_text(encoding="utf-8")
            )

            # A specific target that itself fails must still be flagged.
            failing_specific_msg = (
                "[bazel_migration] //src/demo\n\n"
                "Bazel-Migration-Target: //src/demo:demo\n"
                "Test: fx bazel build --config=fuchsia_platform @//src/demo:demo_test_pkg\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345682\n"
            )
            subprocess.run(
                ["git", "commit", "--amend", "-q", "-m", failing_specific_msg],
                cwd=repo,
                check=True,
            )
            out_fail_specific = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            cats_fail_specific = {f["category"] for f in out_fail_specific}
            self.assertIn(
                "test_footer_external_repo_failure",
                cats_fail_specific,
                out_fail_specific,
            )

            # A wildcard :all footer must still be flagged without error.
            failing_wildcard_msg = (
                "[bazel_migration] //src/demo\n\n"
                "Bazel-Migration-Target: //src/demo:demo\n"
                "Test: fx bazel build --config=fuchsia_platform //src/demo:all\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345682\n"
            )
            subprocess.run(
                ["git", "commit", "--amend", "-q", "-m", failing_wildcard_msg],
                cwd=repo,
                check=True,
            )
            out_fail_wild = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            cats_fail_wild = {f["category"] for f in out_fail_wild}
            self.assertIn(
                "test_footer_external_repo_failure",
                cats_fail_wild,
                out_fail_wild,
            )

    def test_jiri_skew_reused_cache_still_flags_gn_test_footer(self) -> None:
        script = _CHECKS_DIR / "build_verification.sh"
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(
                ["git", "config", "user.email", "test-user"],
                cwd=repo,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test User"],
                cwd=repo,
                check=True,
            )
            (repo / ".gitignore").write_text(
                "/third_party/\n", encoding="utf-8"
            )
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                "#!/bin/bash\n"
                'if [[ "$1" == build ]]; then\n'
                '  echo "ERROR at //build/foo/BUILD.gn:1:1: Unable to load."\n'
                '  echo "Unable to load \\"//third_party/skew/src/foo.gn\\"."\n'
                "  exit 1\n"
                "fi\n"
                "exit 0\n",
                encoding="utf-8",
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "build" / "foo").mkdir(parents=True)
            (repo / "build" / "foo" / "BUILD.gn").write_text(
                'import("//third_party/skew/src/foo.gn")\n', encoding="utf-8"
            )
            (repo / "src" / "bar").mkdir(parents=True)
            (repo / "src" / "bar" / "BUILD.gn").write_text(
                'source_set("bar") {}\n', encoding="utf-8"
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=repo, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            sub = repo / "third_party" / "skew" / "src"
            sub.mkdir(parents=True)
            subprocess.run(["git", "init", "-q"], cwd=sub, check=True)
            subprocess.run(
                ["git", "config", "user.email", "test-user"],
                cwd=sub,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test User"],
                cwd=sub,
                check=True,
            )
            (sub / "foo.gn").write_text("# v1\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "v1"], cwd=sub, check=True
            )
            exp_rev = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=sub, text=True
            ).strip()
            (sub / "foo.gn").write_text("# v2\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "v2"], cwd=sub, check=True
            )

            (repo / "manifests").mkdir()
            (repo / "manifests" / "all").write_text(
                f'<manifest><projects><project name="skew" path="third_party/skew/src" revision="{exp_rev}"/></projects></manifest>\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "manifests"], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "add manifest"],
                cwd=repo,
                check=True,
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            (repo / "src" / "bar" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "bar")\n', encoding="utf-8"
            )
            subprocess.run(["git", "add", "src/bar"], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //src/bar\n\n"
                    "Bazel-Migration-Target: //src/bar:bar\n"
                    "Test: fx build //src/bar\n"
                    "Test: fx lint\n"
                    "Change-Id: I1234567890abcdef1234567890abcdef12345683\n",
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
                "PLANTER_TARGET_DIR": "src/bar",
                "PLANTER_CHANGE_BASE": base_sha,
            }
            # 1. Fresh run populates the reuse cache and emits test_footer_gn_gen_skew.
            out1 = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            skew_errs1 = [
                f for f in out1 if f["category"] == "test_footer_gn_gen_skew"
            ]
            self.assertEqual(len(skew_errs1), 1, out1)
            self.assertNotIn(
                "note the pre-existing jiri subproject skew in the commit body",
                skew_errs1[0]["remediation"],
            )
            self.assertIn(
                "preexisting_failure_gn_build",
                {f["category"] for f in out1},
                out1,
            )

            # 2. Cached run hits build_reused AND still emits test_footer_gn_gen_skew.
            out2 = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            cats2 = {f["category"] for f in out2}
            self.assertIn("build_reused", cats2, out2)
            self.assertIn("test_footer_gn_gen_skew", cats2, out2)

            # 3. Replacing Test: footer with Bazel clears test_footer_gn_gen_skew on cached run.
            subprocess.run(
                [
                    "git",
                    "commit",
                    "--amend",
                    "-q",
                    "-m",
                    "[bazel_migration] //src/bar\n\n"
                    "Bazel-Migration-Target: //src/bar:bar\n"
                    "Test: fx bazel build --config=fuchsia_platform @//src/bar:bar\n"
                    "Test: fx lint\n"
                    "Change-Id: I1234567890abcdef1234567890abcdef12345683\n",
                ],
                cwd=repo,
                check=True,
            )
            out3 = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            self.assertEqual(
                [f for f in out3 if f["severity"] == "ERROR"], [], out3
            )
            self.assertIn("build_reused", {f["category"] for f in out3}, out3)

            # 4. When jiri skew occurs without any Bazel step running, replace
            #    the Bazel-verified tail instead of appending a second note.
            (repo / "src" / "bar" / "BUILD.bazel").unlink()
            (repo / "src" / "bar" / "BUILD.gn").write_text(
                'source_set("bar") { testonly = true }\n', encoding="utf-8"
            )
            subprocess.run(
                ["git", "add", "-A", "src/bar"], cwd=repo, check=True
            )
            subprocess.run(
                [
                    "git",
                    "commit",
                    "--amend",
                    "-q",
                    "-m",
                    "[bazel_migration] //src/bar\n\n"
                    "Test: fx lint\n"
                    "Change-Id: I1234567890abcdef1234567890abcdef12345683\n",
                ],
                cwd=repo,
                check=True,
            )
            out4 = json.loads(
                subprocess.check_output(
                    ["bash", str(script)],
                    env=run_env | {"PLANTER_BUILD_NO_REUSE": "1"},
                    text=True,
                )
            )
            pre_msgs4 = [
                f["message"]
                for f in out4
                if f["category"] == "preexisting_failure_gn_build"
            ]
            self.assertTrue(pre_msgs4, out4)
            self.assertTrue(
                any(
                    "only `shac_check` verified the change" in m
                    for m in pre_msgs4
                ),
                pre_msgs4,
            )
            self.assertFalse(
                any(
                    "the changed packages are still verified by `shac_check` and the Bazel build steps."
                    in m
                    for m in pre_msgs4
                ),
                pre_msgs4,
            )
            self.assertFalse(
                any("Note: no Bazel build steps" in m for m in pre_msgs4),
                pre_msgs4,
            )

    def test_skips_custom_env_and_manual_host_tests_in_bazel_test_host(
        self,
    ) -> None:
        script = _CHECKS_DIR / "build_verification.sh"
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            log_file = repo / "fx_calls.log"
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
                "#!/bin/bash\n"
                f'if [[ "$1" == bazel && "$2" == test ]]; then\n'
                f'  printf "%s\\n" "$@" >> "{log_file}"\n'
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
                'load("//build/bazel/rules/host_tests:host_cc_test.bzl", "host_cc_test")\n'
                'load("//build/bazel/rules/host_tests:host_go_test.bzl", "host_go_test")\n'
                'host_go_test(name = "plain_test", srcs = ["a_test.go"])\n'
                'host_go_test(name = "empty_env_test", srcs = ["a_test.go"], environments = [])\n'
                'host_go_test(name = "custom_env_test", srcs = ["a_test.go"], environments = [":custom_env"])\n'
                'host_go_test(name = "manual_test", srcs = ["a_test.go"], tags = ["manual"])\n'
                # host_cc_test doesn't forward tags to host_test, so a manual
                # tag on it still gets selected and should still run.
                'host_cc_test(name = "manual_cc_test", srcs = ["a_test.cc"], tags = ["manual"])\n',
                encoding="utf-8",
            )
            (repo / "src" / "a_test.go").write_text(
                "package a\n", encoding="utf-8"
            )
            (repo / "src" / "a_test.cc").write_text("", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //src\n\n"
                    "Test: fx bazel test --config=host //src:plain_test //src:empty_env_test //src:manual_cc_test\n"
                    "Change-Id: I1234567890abcdef1234567890abcdef12345684\n",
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
            subprocess.check_output(
                ["bash", str(script)], env=run_env, text=True
            )
            logged = log_file.read_text(encoding="utf-8").splitlines()
            self.assertIn("//src:plain_test", logged)
            self.assertIn("//src:empty_env_test", logged)
            self.assertIn("//src:manual_cc_test", logged)
            self.assertNotIn("//src:custom_env_test", logged)
            self.assertNotIn("//src:manual_test", logged)

    def _run_credhelper_case(
        self,
        fx_script: str,
        *,
        extra_env: dict[str, str] | None = None,
    ) -> tuple[list[dict[str, str]], list[str]]:
        """Runs build_verification.sh with a custom fake `fx` recording invocations."""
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
            call_log = repo / "fx_calls.log"
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                "#!/bin/bash\n" f'echo "$*" >> "{call_log}"\n' f"{fx_script}\n",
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
                    "Change-Id: I1234567890abcdef1234567890abcdef12345683\n",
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
                "PLANTER_CREDHELPER_RETRY_DELAY": "0",
            }
            if extra_env:
                run_env.update(extra_env)
            out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            calls = (
                call_log.read_text(encoding="utf-8").splitlines()
                if call_log.exists()
                else []
            )
            return out, calls

    def test_transient_credhelper_timeout_retries_and_succeeds(self) -> None:
        fx_script = (
            'if [[ "$1" == build ]]; then\n'
            '  count_file="$(dirname "$0")/build_attempts"\n'
            '  n=$(cat "$count_file" 2>/dev/null || echo 0)\n'
            "  n=$((n + 1))\n"
            '  echo "$n" > "$count_file"\n'
            '  if [[ "$n" -eq 1 ]]; then\n'
            '    echo "ERROR: Unable to write all BEP events to file due to '
            "'com.google.devtools.build.lib.remote.common.RemoteExecutionCapabilitiesException: "
            "com.google.devtools.build.lib.authandtls.credentialhelper.CredentialHelperException: "
            "Failed to get credentials for "
            "https://remotebuildexecution.googleapis.com/build.bazel.remote.execution.v2.Capabilities "
            "from helper /usr/bin/credhelper: process timed out'\"\n"
            "    exit 1\n"
            "  fi\n"
            "fi\n"
            "exit 0"
        )
        out, calls = self._run_credhelper_case(fx_script)
        blocking = [f for f in out if f.get("severity") in ("ERROR", "WARNING")]
        self.assertEqual(blocking, [], out)
        build_calls = [
            c for c in calls if c == "build" or c.startswith("build ")
        ]
        self.assertEqual(len(build_calls), 2, calls)

    def test_persistent_credhelper_timeout_emits_rbe_auth_error(self) -> None:
        fx_script = (
            'if [[ "$1" == build ]]; then\n'
            '  echo "ERROR: RemoteExecutionCapabilitiesException: '
            "CredentialHelperException: Failed to get credentials for "
            "'https://remotebuildexecution.googleapis.com/build.bazel.remote.execution.v2.Capabilities' "
            "from helper '/usr/bin/credhelper': process timed out\"\n"
            "  exit 1\n"
            "fi\n"
            "exit 0"
        )
        out, calls = self._run_credhelper_case(
            fx_script, extra_env={"PLANTER_CREDHELPER_RETRIES": "2"}
        )
        cats = {f["category"] for f in out}
        self.assertIn("rbe_auth_error", cats, out)
        self.assertNotIn("build_failure_gn_build", cats, out)
        rbe_msgs = [
            f["message"] for f in out if f["category"] == "rbe_auth_error"
        ]
        self.assertTrue(
            any("after 2 retry attempt(s)" in m for m in rbe_msgs), rbe_msgs
        )
        build_calls = [
            c for c in calls if c == "build" or c.startswith("build ")
        ]
        self.assertEqual(len(build_calls), 3, calls)
        self.assertTrue(any(c.startswith("lint") for c in calls), calls)
        self.assertFalse(any(c.startswith("bazel") for c in calls), calls)

    def test_non_timeout_credhelper_error_skips_retries_and_emits_rbe_auth_error(
        self,
    ) -> None:
        fx_script = (
            'if [[ "$1" == build ]]; then\n'
            '  echo "ERROR: CredentialHelperException: Failed to get credentials for '
            "'https://remotebuildexecution.googleapis.com/v2' "
            "from helper '/usr/bin/credhelper': exited with code 1\"\n"
            "  exit 1\n"
            "fi\n"
            "exit 0"
        )
        out, calls = self._run_credhelper_case(
            fx_script, extra_env={"PLANTER_CREDHELPER_RETRIES": "2"}
        )
        cats = {f["category"] for f in out}
        self.assertIn("rbe_auth_error", cats, out)
        self.assertNotIn("build_failure_gn_build", cats, out)
        build_calls = [
            c for c in calls if c == "build" or c.startswith("build ")
        ]
        self.assertEqual(len(build_calls), 1, calls)

    def test_shac_check_mentioning_credhelper_stays_shac_failure(self) -> None:
        fx_script = (
            'if [[ "$1" == lint ]]; then\n'
            '  echo "[format/error] src/BUILD.bazel(1): CredentialHelperException: '
            "Failed to get credentials for 'https://example.test' from helper "
            "'/usr/bin/credhelper': process timed out\"\n"
            "  exit 1\n"
            "fi\n"
            "exit 0"
        )
        out, _ = self._run_credhelper_case(fx_script)
        cats = {f["category"] for f in out}
        self.assertIn("build_failure_shac_check", cats, out)
        self.assertNotIn("rbe_auth_error", cats, out)

    def test_e2e_and_test_kinds_host_filtering_and_fx_test_footer(self) -> None:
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
            log_file = repo / "bazel_test_targets.log"
            (repo / "scripts").mkdir()
            (repo / "scripts" / "fx").write_text(
                "#!/bin/bash\n"
                'if [[ "$1" == bazel && "$2" == test ]]; then\n'
                '  for arg in "$@"; do\n'
                '    case "$arg" in\n'
                '      //*) printf "%s\\n" "$arg" >> "'
                + str(log_file)
                + '" ;;\n'
                "    esac\n"
                "  done\n"
                "fi\n"
                "exit 0\n",
                encoding="utf-8",
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "out" / "default" / "host_x64").mkdir(parents=True)
            (repo / ".fx-build-dir").write_text(
                "out/default\n", encoding="utf-8"
            )
            (repo / "out" / "default" / "host_x64" / "fxtest").write_text(
                "#!/bin/bash\n", encoding="utf-8"
            )
            (repo / "out" / "default" / "tests.json").write_text(
                "[]\n", encoding="utf-8"
            )
            (repo / "src" / "foo").mkdir(parents=True)
            (repo / "src" / "BUILD.gn").write_text(
                'bazel_test_suite("bazel_tests") {\n'
                '  tests = [ "//src/..." ]\n'
                '  test_kinds = [ "device", "host" ]\n'
                "}\n"
                'bazel_test_suite("e2e_tests") {\n'
                '  tests = [ "//src/foo:mobly_e2e_test" ]\n'
                '  test_kinds = [ "e2e" ]\n'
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
                'host_test(name = "plain_host_test")\n'
                'python_mobly_test(name = "mobly_e2e_test", main = "t.py")\n'
                'emulator_go_test(name = "emu_e2e_test", product_bundle = ":pb")\n'
                'ffx_e2e_test(name = "ffx_emu_test")\n'
                "host_test(\n"
                '    name = "device_env_host_test",\n'
                '    environments = ["//build/testing/environments:aemu_env"],\n'
                "    tags = [E2E_TAG],\n"
                ")\n"
                "host_test(\n"
                '    name = "tagged_e2e_host_test",\n'
                '    tags = ["fuchsia:e2e"],\n'
                ")\n"
                'fx_bootfs_test(name = "manual_bootfs_test", tags = ["manual"])\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //src/foo\n\n"
                    "Test: fx test //src/foo:device_env_host_test\n"
                    "Test: fx test //src/foo:emu_e2e_test\n",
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
                "PLANTER_TARGET_DIR": "src/foo",
                "PLANTER_CHANGE_BASE": base_sha,
                "PLANTER_BUILD_NO_REUSE": "1",
            }
            out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            logged = log_file.read_text(encoding="utf-8").splitlines()
            # Only the plain host test should execute under `bazel test --config=host`.
            self.assertEqual(logged, ["//src/foo:plain_host_test"])
            # Device-env host_test in `Test: fx test` is flagged as unsupported;
            # self-booting emulator_go_test (expects_ssh=false) is not falsely flagged.
            e2e_footer_msgs = [
                f["message"]
                for f in out
                if f["category"] == "e2e_fx_test_footer_unsupported"
            ]
            self.assertEqual(len(e2e_footer_msgs), 1, out)
            self.assertIn("device_env_host_test", e2e_footer_msgs[0])
            self.assertNotIn("emu_e2e_test", e2e_footer_msgs[0])

    def test_bazel_tests_export_notes_advises_build_only_for_e2e_host_tests(
        self,
    ) -> None:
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
                "#!/bin/bash\nexit 0\n", encoding="utf-8"
            )
            os.chmod(repo / "scripts" / "fx", 0o755)
            (repo / "out" / "default").mkdir(parents=True)
            (repo / ".fx-build-dir").write_text(
                "out/default\n", encoding="utf-8"
            )
            (repo / "out" / "default" / "tests.json").write_text(
                json.dumps([{"test": {"label": "//src/other:t"}}]) + "\n",
                encoding="utf-8",
            )
            (repo / "src" / "e2e_only").mkdir(parents=True)
            (repo / "src" / "BUILD.gn").write_text(
                'bazel_test_suite("e2e_tests") {\n'
                '  tests = [ "//src/e2e_only/..." ]\n'
                '  test_kinds = [ "e2e" ]\n'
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
            (repo / "src" / "e2e_only" / "BUILD.bazel").write_text(
                'python_mobly_test(name = "mobly_e2e_test", main = "t.py")\n'
                'emulator_go_test(name = "emu_e2e_test", product_bundle = ":pb")\n'
                "host_test(\n"
                '    name = "assembly_host_test",\n'
                "    tags = [NEEDS_ASSEMBLY_TAG],\n"
                ")\n"
                "host_test(\n"
                '    name = "custom_env_host_test",\n'
                '    environments = [":custom_env"],\n'
                ")\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //src/e2e_only\n\n"
                    "Test: fx test //src/e2e_only:emu_e2e_test\n",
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
                "PLANTER_TARGET_DIR": "src/e2e_only",
                "PLANTER_CHANGE_BASE": base_sha,
                "PLANTER_BUILD_DRY_RUN": "1",
                "PLANTER_BUILD_NO_REUSE": "1",
            }
            out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            dry_msgs = [
                f["message"] for f in out if f["category"] == "build_dry_run"
            ]
            self.assertTrue(
                any("bazel_build_host" in m for m in dry_msgs), dry_msgs
            )
            unconf = [
                f["remediation"]
                for f in out
                if f["category"] == "unconfigured_fx_test_footer_label"
            ]
            self.assertEqual(len(unconf), 1, out)
            self.assertIn("fx bazel build --config=host", unconf[0])
            self.assertNotIn("fx bazel test --config=host", unconf[0])

            run_env.pop("PLANTER_BUILD_DRY_RUN")
            run_env["PLANTER_SKIP_BUILD"] = "1"
            out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            export_notes = [
                f["message"]
                for f in out
                if f["category"] == "bazel_tests_exported"
            ]
            self.assertEqual(len(export_notes), 1, out)
            self.assertIn("fx bazel build --config=host", export_notes[0])
            self.assertNotIn("fx bazel test --config=host", export_notes[0])
            self.assertIn("//src/e2e_only:mobly_e2e_test", export_notes[0])
            self.assertIn("//src/e2e_only:emu_e2e_test", export_notes[0])
            self.assertIn("//src/e2e_only:assembly_host_test", export_notes[0])
            self.assertIn(
                "//src/e2e_only:custom_env_host_test", export_notes[0]
            )


if __name__ == "__main__":
    unittest.main()
