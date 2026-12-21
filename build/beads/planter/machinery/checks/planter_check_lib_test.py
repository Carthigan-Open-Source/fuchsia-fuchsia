#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for planter_check_lib (and rdeps_lib)."""

import ast
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest
from contextlib import redirect_stdout
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import planter_check_lib as pcl
import rdeps_lib as rl


class PlanterCheckLibTest(unittest.TestCase):
    def test_canonical_sets(self):
        self.assertIn("bundles/assembly", pcl.EXCLUDED_GLOBAL_DIRS)
        self.assertIn("third_party/rust_crates", pcl.EXCLUDED_GLOBAL_DIRS)
        self.assertIn("rustc_test", pcl.BAZEL_TEST_RULES)
        self.assertIn("fx_bootfs_test", pcl.BAZEL_TEST_RULES)
        self.assertIn("fx_unittest_package", pcl.BAZEL_TEST_RULES)
        self.assertIn("fx_bootfs_test", pcl.DEVICE_TEST_RULES)
        self.assertIn("fx_bootfs_test", pcl.MANUAL_TAG_FORWARDING_TEST_RULES)
        self.assertIn("golden_test", pcl.BAZEL_TEST_RULES)
        self.assertIn("template", pcl.GN_NON_TARGET_KEYWORDS)
        self.assertIn("declare_args", pcl.GN_NON_TARGET_KEYWORDS)
        self.assertEqual(pcl.NOT_TARGETS, pcl.GN_NON_TARGET_KEYWORDS)

    def test_parse_bazel2gn_rule_map_resolves_go_consts(self):
        constants_go = textwrap.dedent(
            """\
            package bazel2gn

            const noGNEquivalent = "__NO_GN_EQUIVALENT__"

            var bazelRuleToGNTemplate = map[string]string{
            \t"fx_cc_library": "static_library",
            \t// Constant defined in sibling Go file:
            \tccLinkStubFromIfsFileRule: "ifs_shared_library",
            \tinternalFxTestComponentRule: "fuchsia_test_component",
            \t"fx_test": noGNEquivalent,
            \tbazelOnlyCustomRule: noGNEquivalent,
            }
            """
        )
        ifs_go = textwrap.dedent(
            """\
            package bazel2gn

            const ccLinkStubFromIfsFileRule = "cc_link_stub_from_ifs_file"
            const (
            \tinternalFxTestComponentRule = "$fx_test_component"
            \tbazelOnlyCustomRule = "bazel_only_custom"
            )
            """
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            b2gn_dir = os.path.join(tmpdir, "build", "tools", "bazel2gn")
            os.makedirs(b2gn_dir, exist_ok=True)
            with open(
                os.path.join(b2gn_dir, "constants.go"), "w", encoding="utf-8"
            ) as f:
                f.write(constants_go)
            with open(
                os.path.join(b2gn_dir, "ifs_shared_library.go"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(ifs_go)
            with open(
                os.path.join(b2gn_dir, "ifs_shared_library_test.go"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    'package bazel2gn\nconst testOnlyRule = "ignored_rule"\n'
                )
            combined = pcl.read_bazel2gn_go_sources(tmpdir)
            self.assertNotIn("ignored_rule", combined)
            rule_map = pcl.parse_bazel2gn_rule_map(combined)
            self.assertEqual(
                rule_map,
                {
                    "fx_cc_library": "static_library",
                    "cc_link_stub_from_ifs_file": "ifs_shared_library",
                    "fx_test": "noGNEquivalent",
                    "bazel_only_custom": "noGNEquivalent",
                },
            )

    def test_emit_and_emit_json(self):
        findings = []
        with mock.patch.dict(os.environ, {"PLANTER_CHECK_NAME": "my_check"}):
            entry = pcl.emit(
                findings,
                category="test_cat",
                severity="warn",
                file="src/foo/BUILD.bazel",
                line=42,
                message="something is off",
                remediation="fix it",
            )
        self.assertEqual(len(findings), 1)
        self.assertEqual(entry["source"], "my_check")
        self.assertEqual(entry["category"], "test_cat")
        self.assertEqual(entry["severity"], "WARNING")
        self.assertEqual(entry["file"], "src/foo/BUILD.bazel")
        self.assertEqual(entry["line"], 42)

        pcl.emit(
            findings,
            "info_cat",
            "nit",
            "a/b",
            1,
            "m",
            "r",
            source="explicit_src",
        )
        self.assertEqual(findings[1]["source"], "explicit_src")
        self.assertEqual(findings[1]["severity"], "INFO")

        pcl.emit(findings, "err_cat", "error", "a/b", 2, "m", "r")
        self.assertEqual(findings[2]["severity"], "error")

        buf = io.StringIO()
        with redirect_stdout(buf):
            pcl.emit_json(findings)
        parsed = json.loads(buf.getvalue())
        self.assertEqual(len(parsed), 3)
        self.assertEqual(parsed[0]["category"], "test_cat")

    def test_normalize_target_dir(self):
        self.assertEqual(
            pcl.normalize_target_dir("//src/lib/foo/"), "src/lib/foo"
        )
        self.assertEqual(
            pcl.normalize_target_dir("./src/lib/foo"), "src/lib/foo"
        )
        self.assertEqual(pcl.normalize_target_dir("."), "")
        self.assertEqual(
            pcl.normalize_target_dir(
                "/work/tree/src/bar", workdir="/work/tree"
            ),
            "src/bar",
        )

    def test_strip_and_blank_comments(self):
        src = textwrap.dedent(
            """            # Top comment
            rustc_library("foo") { # inline comment
              name = "foo#not_a_comment"
              deps = [ "//a/b" ] # trailing
            }
        """
        )
        stripped = pcl.strip_comments(src)
        self.assertNotIn("Top comment", stripped)
        self.assertNotIn("inline comment", stripped)
        self.assertIn('"foo#not_a_comment"', stripped)
        self.assertEqual(stripped.count("\n"), src.count("\n"))

        blanked = pcl.blank_comments(src)
        self.assertEqual(len(blanked), len(src))
        self.assertEqual(blanked.count("\n"), src.count("\n"))
        self.assertIn('"foo#not_a_comment"', blanked)

    def test_split_sentinel(self):
        gn_with_sentinel = textwrap.dedent(
            """            import("//build/rust/rustc_library.gni")
            group("tests") {
              testonly = true
            }
            ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
            rustc_library("foo") {
              edition = "2021"
            }
        """
        )
        self.assertTrue(pcl.has_sentinel(gn_with_sentinel))
        above, below = pcl.split_sentinel(gn_with_sentinel)
        self.assertIn('group("tests")', above)
        self.assertNotIn('rustc_library("foo")', above)
        self.assertIn('rustc_library("foo")', below)

        gn_local_sentinel = (
            'group("a") {}\n#LOCAL_BAZEL_BUILD_SENTINEL\nsource_set("b") {}\n'
        )
        self.assertTrue(pcl.has_sentinel(gn_local_sentinel))
        above2, below2 = pcl.split_sentinel(gn_local_sentinel)
        self.assertIn('group("a")', above2)
        self.assertIn('source_set("b")', below2)

        gn_no_sentinel = 'group("only") {}\n'
        self.assertFalse(pcl.has_sentinel(gn_no_sentinel))
        above3, below3 = pcl.split_sentinel(gn_no_sentinel)
        self.assertEqual(above3, gn_no_sentinel)
        self.assertEqual(below3, "")

    def test_extract_gn_targets(self):
        gn_text = textwrap.dedent(
            """            import("//build/components.gni")
            # rustc_library("commented_out") {}
            template("my_tmpl") {
              source_set(target_name) {}
            }
            if (is_host) {
              rustc_binary("my_bin") {
                deps = [ ":lib" ]
              }
            }
            rustc_library("lib") {
              sources = [ "src/lib.rs" ]
            }
        """
        )
        targets = pcl.extract_gn_targets(gn_text)
        names = [(t["type"], t["name"], t["line"]) for t in targets]
        self.assertEqual(
            names,
            [
                ("rustc_binary", "my_bin", 7),
                ("rustc_library", "lib", 11),
            ],
        )
        with_tmpls = pcl.extract_gn_targets(gn_text, include_templates=True)
        self.assertEqual(len(with_tmpls), 3)
        self.assertEqual(with_tmpls[0]["name"], "my_tmpl")

    def test_extract_bazel_targets(self):
        bazel_text = textwrap.dedent(
            """            load("//build/bazel/rules/rust:defs.bzl", "rustc_library", "rustc_test")

            COMMON_VIS = ["//src/sys:__subpackages__"]

            rustc_library(
                name = "foo",
                srcs = ["src/lib.rs"],
                deps = ["//src/lib/bar"],
                visibility = COMMON_VIS + ["//src/diagnostics:__pkg__"],
            )

            # @bazel2gn:skip
            rustc_test(
                name = "foo_test",
                testonly = True,
                deps = [":foo"],
            )
        """
        )
        targets = pcl.extract_bazel_targets(bazel_text)
        self.assertEqual(len(targets), 2)
        t0, t1 = targets[0], targets[1]
        self.assertEqual(t0["name"], "foo")
        self.assertEqual(t0["rule"], "rustc_library")
        self.assertFalse(t0["has_bazel2gn_skip"])
        self.assertEqual(
            t0["visibility"],
            ["//src/sys:__subpackages__", "//src/diagnostics:__pkg__"],
        )
        self.assertEqual(t0["deps"], ["//src/lib/bar"])

        self.assertEqual(t1["name"], "foo_test")
        self.assertEqual(t1["rule"], "rustc_test")
        self.assertTrue(t1["testonly"])
        self.assertTrue(t1["has_bazel2gn_skip"])

    def test_read_review_diff_findings(self):
        with tempfile.NamedTemporaryFile(
            "w", suffix=".json", delete=False
        ) as tf:
            json.dump([{"category": "visibility_narrowed", "line": 10}], tf)
            path = tf.name
        try:
            with mock.patch.dict(
                os.environ, {"PLANTER_REVIEW_DIFF_JSON": path}
            ):
                res = pcl.read_review_diff_findings()
                self.assertEqual(len(res), 1)
                self.assertEqual(res[0]["category"], "visibility_narrowed")
            with mock.patch.dict(
                os.environ, {"PLANTER_REVIEW_DIFF_JSON": "/nonexistent"}
            ):
                self.assertEqual(pcl.read_review_diff_findings(), [])
        finally:
            os.unlink(path)

    def test_resolve_change_base_and_changed_files(self):
        with mock.patch.dict(
            os.environ,
            {
                "PLANTER_RESOLVED_CHANGE_BASE": "deadbeef",
                "PLANTER_CHANGED_FILES": "src/a/BUILD.bazel\nsrc/a/BUILD.gn\n",
            },
        ):
            self.assertEqual(pcl.resolve_change_base("/tmp"), "deadbeef")
            self.assertEqual(
                pcl.changed_files("/tmp"),
                ["src/a/BUILD.bazel", "src/a/BUILD.gn"],
            )

        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "-C", tmpdir, "init", "-q"], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "config",
                    "user.email",
                    "test-user",
                ],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )
            f1 = os.path.join(tmpdir, "BUILD.gn")
            with open(f1, "w") as f:
                f.write("# init\n")
            subprocess.run(["git", "-C", tmpdir, "add", "BUILD.gn"], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "initial"],
                check=True,
            )

            f2 = os.path.join(tmpdir, "BUILD.bazel")
            with open(f2, "w") as f:
                f.write("# migrated\n")
            subprocess.run(
                ["git", "-C", tmpdir, "add", "BUILD.bazel"], check=True
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "commit",
                    "-q",
                    "-m",
                    "[bazel2gn] Migrate pkg",
                ],
                check=True,
            )
            with open(os.path.join(tmpdir, "CoderReport1.json"), "w") as f:
                f.write("{}")

            env = {
                k: v
                for k, v in os.environ.items()
                if k
                not in (
                    "PLANTER_RESOLVED_CHANGE_BASE",
                    "PLANTER_CHANGED_FILES",
                    "PLANTER_CHANGE_BASE",
                    "PLANTER_TARGET_DIR",
                    "PLANTER_TARGET_DIRS",
                )
            }
            with mock.patch.dict(os.environ, env, clear=True):
                self.assertEqual(pcl.resolve_change_base(tmpdir), "HEAD~1")
                cfiles = pcl.changed_files(tmpdir)
                self.assertIn("BUILD.bazel", cfiles)
                self.assertNotIn("CoderReport1.json", cfiles)

                # Upstream [bazel2gn]/[bazel_migration] commits on origin/main
                # must not step change_base back to HEAD~1.
                subprocess.run(
                    [
                        "git",
                        "-C",
                        tmpdir,
                        "update-ref",
                        "refs/remotes/origin/main",
                        "HEAD",
                    ],
                    check=True,
                )
                self.assertEqual(pcl.resolve_change_base(tmpdir), "HEAD")

                # Stacked prerequisite migration commits outside target_dirs
                # must stay at HEAD while local uncommitted edits are in progress.
                subprocess.run(
                    [
                        "git",
                        "-C",
                        tmpdir,
                        "update-ref",
                        "refs/remotes/origin/main",
                        "HEAD~1",
                    ],
                    check=True,
                )
                os.makedirs(os.path.join(tmpdir, "src", "other"))
                self.assertEqual(
                    pcl.resolve_change_base(tmpdir, target_dirs=["src/other"]),
                    "HEAD",
                )
                # Target directories relocated or removed upstream (absent on disk)
                # must also keep change_base at a stacked prerequisite HEAD.
                self.assertEqual(
                    pcl.resolve_change_base(
                        tmpdir, target_dirs=["src/relocated_upstream"]
                    ),
                    "HEAD",
                )
                self.assertEqual(pcl.resolve_change_base(tmpdir), "HEAD~1")

                # Uncommitted edits in an umbrella target_dir stacked on top of
                # a committed subpackage migration must keep change_base at HEAD.
                os.makedirs(os.path.join(tmpdir, "src", "area", "sub"))
                with open(
                    os.path.join(tmpdir, "src", "area", "sub", "BUILD.bazel"),
                    "w",
                    encoding="utf-8",
                ) as f:
                    f.write("# sub\n")
                subprocess.run(
                    ["git", "-C", tmpdir, "add", "src/area/sub/BUILD.bazel"],
                    check=True,
                )
                subprocess.run(
                    [
                        "git",
                        "-C",
                        tmpdir,
                        "commit",
                        "-q",
                        "-m",
                        "[bazel_migration] //src/area/sub",
                    ],
                    check=True,
                )
                with open(
                    os.path.join(tmpdir, "src", "area", "BUILD.bazel"),
                    "w",
                    encoding="utf-8",
                ) as f:
                    f.write("# umbrella\n")
                self.assertEqual(
                    pcl.resolve_change_base(
                        tmpdir, change_base="HEAD", target_dirs=["src/area"]
                    ),
                    "HEAD",
                )
                self.assertEqual(
                    pcl.changed_files(
                        tmpdir, change_base="HEAD", target_dirs=["src/area"]
                    ),
                    ["src/area/BUILD.bazel"],
                )

    def test_external_repo_test_blockers(self):
        """Shared external-repo detection used by migration_sanity and cq_reachability."""
        with tempfile.TemporaryDirectory() as tmpdir:

            def write(rel, text):
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as f:
                    f.write(text)

            write(
                "build/bazel/toplevel.MODULE.bazel",
                'bazel_dep(name = "badmod", version = "1", repo_name = "rules_incompat")\n'
                'local_path_override(module_name = "badmod", path = "third_party/badmod")\n',
            )
            write(
                "third_party/badmod/BUILD.bazel",
                'cc_library(name = "x", srcs = ["x.cc"])\n',
            )
            write(
                "third_party/badmod/x.cc",
                "#if defined(__Fuchsia__)\n#include <fuchsia/io/cpp/fidl.h>\n#endif\n",
            )
            write(
                "build/tools/bazel2gn/third_party_target_map.json",
                json.dumps({"@noinc//:lib": "//third_party/noinc:lib"}),
            )
            write(
                "third_party/noinc/src/BUILD.bazel",
                'cc_library(name = "lib")\n',
            )
            write("src/pkg/a.cc", "#include <noinc/api.h>\n")
            bazel_text = 'fx_cc_test_binary(name = "t", deps = ["@rules_incompat//:x", "@noinc//:lib"])\n'

            self.assertEqual(
                pcl.fuchsia_incompatible_ext_repos(tmpdir),
                {"badmod": "badmod", "rules_incompat": "badmod"},
            )
            self.assertEqual(
                pcl.ext_repos_missing_angled_includes(
                    tmpdir, "src/pkg", bazel_text
                ),
                ["//third_party/noinc"],
            )
            self.assertEqual(
                pcl.external_repo_test_blockers(tmpdir, "src/pkg", bazel_text),
                ["//third_party/noinc", "@rules_incompat"],
            )
            self.assertEqual(
                pcl.external_repo_test_blockers(
                    tmpdir, "src/pkg", bazel_text, device=False
                ),
                ["//third_party/noinc"],
            )
            rem = pcl.external_repo_blocked_test_remediation(
                "src/pkg", "`:t`", ["@rules_incompat"]
            )
            self.assertIn("## BAZEL2GN SENTINEL", rem)
            self.assertIn("exclude_tests", rem)


class RdepsLibAndScriptsTest(unittest.TestCase):
    def test_visibility_recommendation_tiers(self):
        # Tier 1: narrow
        self.assertEqual(
            rl.recommend_narrow_visibility(
                ["src/sys/pkg/bin/pkg-cache", "src/sys/pkg/lib/fuchsia-pkg"],
                "src/lib/my_lib",
            ),
            [
                "//src/sys/pkg/bin/pkg-cache:__pkg__",
                "//src/sys/pkg/lib/fuchsia-pkg:__pkg__",
            ],
        )
        # Vendor subpackage rollup sanitization
        self.assertEqual(
            rl.recommend_narrow_visibility(
                [f"{rl.VG_ROOT}/foo/bar", "src/diagnostics/archivist"],
                "src/lib/my_lib",
            ),
            [
                "//src/diagnostics/archivist:__pkg__",
                rl.VG_SUBPKGS,
            ],
        )

        # Tier 2: area rollup when narrow > 8
        many_callers = [f"src/connectivity/sub_{i}/leaf" for i in range(5)] + [
            f"src/diagnostics/tool_{i}" for i in range(5)
        ]
        self.assertEqual(
            rl.recommend_visibility(many_callers, "src/lib/my_lib"),
            [
                "//src/connectivity:__subpackages__",
                "//src/diagnostics:__subpackages__",
            ],
        )

        # Tier 3: globally used across >= 6 areas and >= 20 callers
        global_callers = [
            f"src/{area}/comp_{i}"
            for area in (
                "connectivity",
                "diagnostics",
                "devices",
                "Modular",
                "security",
                "storage",
                "sys",
            )
            for i in range(8)
        ]
        self.assertTrue(
            rl.is_globally_used_target(global_callers, "src/lib/base")
        )

        # Multi-area test/benchmark callers -> //:__subpackages__
        test_callers = [
            "src/sys/pkg/tests/pkg-resolver",
            "src/storage/benchmarks/vfs",
        ]
        self.assertTrue(
            rl.has_only_test_or_bench_rdeps(test_callers, "src/lib/helper")
        )
        self.assertEqual(
            rl.recommend_visibility(
                test_callers, "src/lib/helper", target_name="helper"
            ),
            ["//:__subpackages__"],
        )

        # Non-library production rules (e.g. binaries, components, packages) do
        # not infer //:__subpackages__ solely from test/benchmark caller paths.
        self.assertTrue(rl.is_non_library_target_rule("fx_cc_binary"))
        self.assertTrue(rl.is_non_library_target_rule("fx_component"))
        self.assertTrue(rl.is_non_library_target_rule("fx_package"))
        self.assertFalse(rl.is_non_library_target_rule("fx_cc_library"))
        non_lib_vis = rl.recommend_visibility(
            test_callers,
            "src/lib/helper",
            target_name="helper_bin",
            allow_test_bench_rdep_inference=False,
        )
        self.assertNotIn("//:__subpackages__", non_lib_vis)
        self.assertEqual(
            non_lib_vis,
            rl.recommend_narrow_visibility(test_callers, "src/lib/helper"),
        )

    def test_find_rdeps_and_visibility_audit_integration(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        tools_dir = os.path.abspath(os.path.join(checks_dir, "..", "tools"))
        find_rdeps_sh = os.path.join(tools_dir, "find_rdeps.sh")
        vis_audit_sh = os.path.join(checks_dir, "visibility_audit.sh")

        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "-C", tmpdir, "init", "-q"], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "test-user"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )

            lib_dir = os.path.join(tmpdir, "src/lib/foo")
            caller_dir = os.path.join(tmpdir, "src/sys/bar")
            os.makedirs(lib_dir)
            os.makedirs(caller_dir)

            with open(os.path.join(lib_dir, "BUILD.gn"), "w") as f:
                f.write(
                    """
rustc_library("foo") {
  sources = [ "src/lib.rs" ]
}
group("tests") {
  testonly = true
}
"""
                )
            with open(os.path.join(caller_dir, "BUILD.gn"), "w") as f:
                f.write(
                    """
rustc_binary("bar") {
  deps = [ "//src/lib/foo:foo" ]
}
"""
                )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "init"], check=True
            )

            # Now migrate src/lib/foo to BUILD.bazel without visibility first
            with open(os.path.join(lib_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    """
load("//build/bazel/rules/rust:defs.bzl", "rustc_library")

rustc_library(
    name = "foo",
    srcs = ["src/lib.rs"],
)
"""
                )
            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/lib/foo"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            rdeps_out = subprocess.check_output(
                [find_rdeps_sh, "src/lib/foo"], env=env, text=True
            )
            rdeps_data = json.loads(rdeps_out)
            self.assertEqual(
                rdeps_data["true_rdep_packages"], ["//src/sys/bar"]
            )
            self.assertEqual(
                rdeps_data["per_target_recommended_visibility"]["foo"],
                ["//src/sys/bar:__pkg__"],
            )

            # visibility_audit should report missing_target_visibility
            va_out = subprocess.check_output([vis_audit_sh], env=env, text=True)
            va_findings = json.loads(va_out)
            self.assertEqual(len(va_findings), 1)
            self.assertEqual(
                va_findings[0]["category"], "missing_target_visibility"
            )

            # Now set the recommended visibility on foo
            with open(os.path.join(lib_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    """
load("//build/bazel/rules/rust:defs.bzl", "rustc_library")

rustc_library(
    name = "foo",
    srcs = ["src/lib.rs"],
    visibility = ["//src/sys/bar:__pkg__"],
)
"""
                )
            va_out_clean = subprocess.check_output(
                [vis_audit_sh], env=env, text=True
            )
            self.assertEqual(json.loads(va_out_clean), [])

    def test_shac_bazel_lint_allowlist_entry_removal(self) -> None:
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        scope_sh = os.path.join(checks_dir, "build_only_scope.sh")

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", tmpdir, *args],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

            def write(rel: str, content: str) -> None:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")
            allow_rel = "build/bazel/shac/allowlists/bazel_no_public_target_visibility.json"
            write(
                allow_rel,
                json.dumps(
                    {
                        "entries": [
                            {
                                "path": "src/other/BUILD.bazel",
                                "bug": "https://fxbug.dev/570203009",
                            },
                            {
                                "path": "src/demo/BUILD.bazel",
                                "targets": ["keep_me", "drop_me"],
                                "bug": "https://fxbug.dev/570203009",
                            },
                        ]
                    },
                    indent=4,
                )
                + "\n",
            )
            write("src/demo/BUILD.bazel", 'fx_cc_library(name = "keep_me")\n')
            write("src/demo/BUILD.gn", 'source_set("keep_me") {}\n')
            git("add", ".")
            git("commit", "-q", "-m", "base")

            # Removing a single target (or whole entry) for an in-scope package passes.
            write(
                allow_rel,
                json.dumps(
                    {
                        "entries": [
                            {
                                "path": "src/other/BUILD.bazel",
                                "bug": "https://fxbug.dev/570203009",
                            },
                            {
                                "path": "src/demo/BUILD.bazel",
                                "targets": ["keep_me"],
                                "bug": "https://fxbug.dev/570203009",
                            },
                        ]
                    },
                    indent=4,
                )
                + "\n",
            )
            write(
                "src/demo/BUILD.bazel",
                'fx_cc_library(name = "keep_me", visibility = ["//src/demo:__pkg__"])\n',
            )
            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/demo"
            env["PLANTER_CHANGE_BASE"] = "HEAD"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            out_ok = json.loads(
                subprocess.check_output([scope_sh], env=env, text=True)
            )
            self.assertEqual(
                [f for f in out_ok if f.get("severity") == "error"],
                [],
                out_ok,
            )

            # Removing an out-of-scope entry must still fail build_only_scope.
            write(
                allow_rel,
                json.dumps(
                    {
                        "entries": [
                            {
                                "path": "src/demo/BUILD.bazel",
                                "targets": ["keep_me"],
                                "bug": "https://fxbug.dev/570203009",
                            },
                        ]
                    },
                    indent=4,
                )
                + "\n",
            )
            out_bad = json.loads(
                subprocess.check_output([scope_sh], env=env, text=True)
            )
            self.assertTrue(
                any(
                    f.get("category") == "non_build_file_modified"
                    for f in out_bad
                ),
                out_bad,
            )

            # Adding an entry must also be rejected.
            write(
                allow_rel,
                json.dumps(
                    {
                        "entries": [
                            {
                                "path": "src/other/BUILD.bazel",
                                "bug": "https://fxbug.dev/570203009",
                            },
                            {
                                "path": "src/demo/BUILD.bazel",
                                "targets": ["keep_me", "drop_me", "new_tgt"],
                                "bug": "https://fxbug.dev/570203009",
                            },
                        ]
                    },
                    indent=4,
                )
                + "\n",
            )
            out_add = json.loads(
                subprocess.check_output([scope_sh], env=env, text=True)
            )
            self.assertTrue(
                any(
                    f.get("category") == "non_build_file_modified"
                    for f in out_add
                ),
                out_add,
            )

    def test_manifest_and_findings_parsing(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            mpath = os.path.join(tmpdir, "manifest.json")
            with open(mpath, "w") as f:
                json.dump(
                    {
                        "version": 1,
                        "checks": [
                            {
                                "name": "vis_check",
                                "description": "Visibility check",
                                "script_file": "visibility_audit.sh",
                                "args": ["--strict"],
                                "enabled": True,
                            }
                        ],
                    },
                    f,
                )
            specs = pcl.load_check_manifest(mpath)
            self.assertEqual(len(specs), 1)
            self.assertEqual(specs[0]["name"], "vis_check")
            self.assertTrue(specs[0]["enabled"])

            # Recovery of trailing JSON array after stdout noise
            noisy_raw = 'some debug log\n[{"category": "cat1", "severity": "warn", "line": 7, "message": "m"}]'
            findings, ok = pcl.parse_check_findings(noisy_raw)
            self.assertTrue(ok)
            self.assertEqual(len(findings), 1)
            self.assertEqual(findings[0]["category"], "cat1")
            self.assertEqual(findings[0]["line"], 7)

            # The explicit review_diff waiver survives parsing (planter's gate reads it).
            findings, ok = pcl.parse_check_findings(
                '[{"category": "visibility_narrowed", "severity": "info", "message": "m", "waiver": "verified"}]'
            )
            self.assertTrue(ok)
            self.assertEqual(findings[0]["waiver"], "verified")

    def test_run_checks_integration(self):
        run_checks_sh = os.path.normpath(
            os.path.join(
                os.path.dirname(os.path.abspath(__file__)),
                "..",
                "tools",
                "run_checks.sh",
            )
        )
        list_out = subprocess.check_output([run_checks_sh, "--list"], text=True)
        self.assertIn("visibility_audit:", list_out)
        self.assertIn("migration_sanity:", list_out)

        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "-C", tmpdir, "init", "-q"], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "config",
                    "user.email",
                    "test-user",
                ],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test User"],
                check=True,
            )
            pkg_dir = os.path.join(tmpdir, "src", "lib", "foo")
            os.makedirs(pkg_dir)
            with open(os.path.join(pkg_dir, "BUILD.gn"), "w") as f:
                f.write('rustc_library("foo") {}\n')
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "init"], check=True
            )

            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_SKIP_FETCH"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            proc = subprocess.run(
                [
                    run_checks_sh,
                    "--only=visibility_audit",
                    "--json",
                    "src/lib/foo",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(json.loads(proc.stdout), [])

    def test_migration_sanity_rust_next_detection_follows_split_bzl(self):
        """fidl_library() now builds rust_next via fidl_rust_next_library.bzl."""
        script = os.path.join(
            os.path.dirname(os.path.abspath(__file__)), "migration_sanity.sh"
        )
        stub = "def fidl_library(name, enable_rust_next = False, **kwargs):\n    pass\n"
        split = (
            'load(":fidl_rust_next_library.bzl", "fidl_rust_next_library")\n'
            "def fidl_library(name, enable_rust_next = False, **kwargs):\n"
            "    if enable_rust_next:\n"
            "        fidl_rust_next_library(name = name)\n"
        )
        next_bzl = 'def _suffix(flavor):\n    return "rust_fdomain_next"\n'

        def run(files):
            with tempfile.TemporaryDirectory() as tmpdir:
                for rel, text in files.items():
                    os.makedirs(
                        os.path.dirname(os.path.join(tmpdir, rel)),
                        exist_ok=True,
                    )
                    with open(os.path.join(tmpdir, rel), "w") as f:
                        f.write(text)
                subprocess.run(["git", "init", "-q", tmpdir], check=True)
                subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
                subprocess.run(
                    [
                        "git",
                        "-C",
                        tmpdir,
                        "-c",
                        "user.name=t",
                        "-c",
                        "user.email=t@x",
                        "commit",
                        "-q",
                        "-m",
                        "init",
                    ],
                    check=True,
                )
                env = dict(os.environ)
                env.update(
                    PLANTER_WORKDIR=tmpdir,
                    PLANTER_TARGET_DIRS="src/foo",
                    PLANTER_TARGET_DIR="src/foo",
                    PLANTER_SKIP_FETCH="1",
                )
                proc = subprocess.run(
                    ["bash", script],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                return {
                    f.get("category") for f in json.loads(proc.stdout or "[]")
                }

        pkg = {
            "src/foo/BUILD.gn": "",
            "src/foo/BUILD.bazel": textwrap.dedent(
                """\
                rustc_library(
                    name = "foo",
                    deps = ["//src/fidl:foo_rust_next"],
                )
                """
            ),
        }
        stub_cats = run(
            {"build/bazel/rules/fidl/fidl_library.bzl": stub, **pkg}
        )
        self.assertIn("unimplemented_fidl_rust_next_dep", stub_cats)
        split_cats = run(
            {
                "build/bazel/rules/fidl/fidl_library.bzl": split,
                "build/bazel/rules/fidl/fidl_rust_next_library.bzl": next_bzl,
                **pkg,
            }
        )
        self.assertNotIn("unimplemented_fidl_rust_next_dep", split_cats)

    def test_fuchsia_only_target_can_drop_zircon_system_public(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        gn_dep_sh = os.path.join(checks_dir, "gn_dep_parity.sh")

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", tmpdir, *args],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

            def write(rel: str, content: str) -> None:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(textwrap.dedent(content))

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")

            write(
                "zircon/system/public/BUILD.gn",
                """
                config("public.config") {
                  include_dirs = [ "include" ]
                }
                source_set("public") {
                  public_configs = [ ":public.config" ]
                }
                """,
            )
            write(
                "zircon/system/ulib/fbl/BUILD.gn",
                """
                source_set("fbl") {}
                """,
            )
            write(
                "src/sec/lib/BUILD.gn",
                """
                source_set("lib") {
                  sources = [ "lib.cc" ]
                  public = [ "lib.h" ]
                  public_deps = [
                    "//zircon/system/public",
                    "//zircon/system/ulib/fbl",
                  ]
                }
                """,
            )
            write("src/sec/lib/lib.cc", "int f() { return 0; }\n")
            write("src/sec/lib/lib.h", "int f();\n")
            git("add", ".")
            git("commit", "-q", "-m", "base")

            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/sec/lib"
            env["PLANTER_CHANGE_BASE"] = "HEAD"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            # 1. Fuchsia-only target dropping //zircon/system/public passes.
            write(
                "src/sec/lib/BUILD.bazel",
                """
                load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

                fx_cc_library(
                    name = "lib",
                    srcs = ["lib.cc"],
                    hdrs = ["lib.h"],
                    target_compatible_with = ["@platforms//os:fuchsia"],
                    deps = ["//zircon/system/ulib/fbl"],
                )
                """,
            )
            write(
                "src/sec/lib/BUILD.gn",
                """
                ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                if (is_fuchsia) {
                  static_library("lib") {
                    sources = [ "lib.cc" ]
                    public = [ "lib.h" ]
                    public_deps = [ "//zircon/system/ulib/fbl" ]
                  }
                }
                """,
            )
            out_ok = subprocess.check_output([gn_dep_sh], env=env, text=True)
            errs_ok = [
                f
                for f in json.loads(out_ok)
                if f.get("category") == "dep_link_settings_dropped"
            ]
            self.assertEqual(errs_ok, [], out_ok)

            # 2. Unguarded multi-platform target dropping //zircon/system/public
            # still fails with dep_link_settings_dropped.
            write(
                "src/sec/lib/BUILD.bazel",
                """
                load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

                fx_cc_library(
                    name = "lib",
                    srcs = ["lib.cc"],
                    hdrs = ["lib.h"],
                    deps = ["//zircon/system/ulib/fbl"],
                )
                """,
            )
            write(
                "src/sec/lib/BUILD.gn",
                """
                ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                static_library("lib") {
                  sources = [ "lib.cc" ]
                  public = [ "lib.h" ]
                  public_deps = [ "//zircon/system/ulib/fbl" ]
                }
                """,
            )
            out_bad = subprocess.check_output([gn_dep_sh], env=env, text=True)
            errs_bad = [
                f
                for f in json.loads(out_bad)
                if f.get("category") == "dep_link_settings_dropped"
            ]
            self.assertEqual(len(errs_bad), 1, out_bad)
            self.assertIn("zircon/system/public", errs_bad[0]["message"])

    def test_terminal_non_library_public_dep_forwarding_exemption(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        gn_dep_sh = os.path.join(checks_dir, "gn_dep_parity.sh")

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", tmpdir, *args],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

            def write(rel: str, content: str) -> None:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(textwrap.dedent(content))

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")

            write(
                "src/dep/BUILD.gn",
                """
                config("dep.config") {
                  include_dirs = [ "include" ]
                }
                source_set("dep") {
                  public_configs = [ ":dep.config" ]
                }
                """,
            )
            write(
                "src/pkg/BUILD.gn",
                """
                fuchsia_library_fuzzer("fuzz") {
                  sources = [ "fuzz.cc" ]
                  public_deps = [ "//src/dep" ]
                }
                executable("bin") {
                  sources = [ "main.cc" ]
                  public_deps = [ "//src/dep" ]
                }
                source_set("lib") {
                  sources = [ "lib.cc" ]
                  public_deps = [ "//src/dep" ]
                }
                source_set("mixed") {
                  sources = [ "mixed.cc" ]
                  public_deps = [ "//src/dep" ]
                }
                """,
            )
            git("add", ".")
            git("commit", "-q", "-m", "base")

            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/pkg"
            env["PLANTER_CHANGE_BASE"] = "HEAD"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            # 1. Terminal-to-terminal targets (fuchsia_library_fuzzer -> cpp_fuzzer,
            #    executable -> executable) moving public_deps into deps are exempt.
            write(
                "src/pkg/BUILD.bazel",
                """
                load("@rules_cc//cc:defs.bzl", "cc_binary", "cc_library")

                cc_binary(
                    name = "fuzz",
                    srcs = ["fuzz.cc"],
                    deps = ["//src/dep"],
                )
                cc_binary(
                    name = "bin",
                    srcs = ["main.cc"],
                    deps = ["//src/dep"],
                )
                cc_library(
                    name = "lib",
                    srcs = ["lib.cc"],
                    deps = ["//src/dep"],
                )
                cc_library(
                    name = "mixed",
                    srcs = ["mixed.cc"],
                    deps = ["//src/dep"],
                )
                """,
            )
            write(
                "src/pkg/BUILD.gn",
                """
                ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                cpp_fuzzer("fuzz") {
                  sources = [ "fuzz.cc" ]
                  deps = [ "//src/dep" ]
                }
                executable("bin") {
                  sources = [ "main.cc" ]
                  deps = [ "//src/dep" ]
                }
                source_set("lib") {
                  sources = [ "lib.cc" ]
                  public_deps = [ "//src/dep" ]
                }
                source_set("mixed") {
                  sources = [ "mixed.cc" ]
                  public_deps = [ "//src/dep" ]
                }
                """,
            )
            out_ok = subprocess.check_output([gn_dep_sh], env=env, text=True)
            errs_ok = [
                f
                for f in json.loads(out_ok)
                if f.get("category") == "public_dep_forwarding_lost"
            ]
            self.assertEqual(errs_ok, [], out_ok)

            # 2. Library target and mixed non-terminal -> terminal transition moving
            #    public_deps into deps still trigger public_dep_forwarding_lost.
            write(
                "src/pkg/BUILD.gn",
                """
                ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                cpp_fuzzer("fuzz") {
                  sources = [ "fuzz.cc" ]
                  deps = [ "//src/dep" ]
                }
                executable("bin") {
                  sources = [ "main.cc" ]
                  deps = [ "//src/dep" ]
                }
                static_library("lib") {
                  sources = [ "lib.cc" ]
                  deps = [ "//src/dep" ]
                }
                executable("mixed") {
                  sources = [ "mixed.cc" ]
                  deps = [ "//src/dep" ]
                }
                """,
            )
            out_bad = subprocess.check_output([gn_dep_sh], env=env, text=True)
            errs_bad = [
                f
                for f in json.loads(out_bad)
                if f.get("category") == "public_dep_forwarding_lost"
            ]
            self.assertEqual(len(errs_bad), 2, out_bad)
            bad_msgs = "\n".join(f["message"] for f in errs_bad)
            self.assertIn('`source_set("lib")`', bad_msgs)
            self.assertIn('`source_set("mixed")`', bad_msgs)
            self.assertNotIn('"fuzz"', bad_msgs)
            self.assertNotIn('"bin"', bad_msgs)

    def test_rdeps_gni_variable_scoping_and_excluded_lists(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "-C", tmpdir, "init", "-q"], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "test-user"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )

            def write(rel, content):
                p = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "w", encoding="utf-8") as f:
                    f.write(textwrap.dedent(content))

            write(
                "src/lib/multi/BUILD.gn",
                """
                rustc_library("used") {}
                rustc_library("unused") {}
                rustc_library("member") {}
                rustc_library("excluded") {}
                rustc_library("wrapped") {}
                """,
            )
            write(
                "src/lists/defs.gni",
                """
                used_list = [ "//src/lib/multi:used" ]
                unused_list = [ "//src/lib/multi:unused" ]
                allowlist_var = [ "//src/lib/multi:member" ]
                base_excl_src = [ "//src/lib/multi:excluded" ]
                combined_list = used_list
                combined_list += base_excl_src

                template("inner_wrap") {
                  group(target_name) {
                    deps = [ "//src/lib/multi:wrapped" ]
                  }
                }
                """,
            )
            write(
                "src/lists/reexport.gni",
                """
                import("//src/lists/defs.gni")

                template("outer_wrap") {
                  inner_wrap(target_name) {}
                }
                """,
            )
            write(
                "src/consumer/dep_user/BUILD.gn",
                """
                import("//src/lists/defs.gni")

                _excluded_targets = [
                  "//src/lib/multi:excluded",
                ]

                group("all") {
                  deps = combined_list
                }
                """,
            )
            write(
                "src/consumer/allowlist_user/BUILD.gn",
                """
                import("//src/lists/defs.gni")

                _is_allowed = allowlist_var + [ target_name ] - [ target_name ] != allowlist_var
                _is_not_allowed = allowlist_var != allowlist_var + [ target_name ] - [ target_name ]
                if (allowlist_var == allowlist_var + [ target_name ] - [ target_name ]) {
                }
                group("vis_only") {
                  visibility = []
                  foreach(t, allowlist_var) {
                    visibility += [ "${t}_sub" ]
                  }
                }
                """,
            )
            write(
                "src/consumer/wrap_user/BUILD.gn",
                """
                import("//src/lists/reexport.gni")

                outer_wrap("my_target") {}
                """,
            )

            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "init"], check=True
            )

            (
                true_rdeps,
                per_target_rdeps,
                per_target_direct_rdeps,
                _,
                _,
                _,
            ) = rl.compute_package_rdeps(
                tmpdir,
                "src/lib/multi",
                ["used", "unused", "member", "excluded", "wrapped"],
                set(),
                set(),
                {},
            )
            self.assertEqual(
                set(per_target_direct_rdeps["used"].keys()),
                {"src/consumer/dep_user"},
            )
            self.assertEqual(
                per_target_rdeps["used"],
                {"src/consumer/dep_user", "src/lists"},
            )
            self.assertEqual(per_target_rdeps["unused"], set())
            self.assertEqual(per_target_rdeps["member"], set())
            self.assertEqual(per_target_rdeps["excluded"], set())
            self.assertEqual(
                set(per_target_direct_rdeps["wrapped"].keys()),
                {"src/consumer/wrap_user"},
            )
            self.assertEqual(
                per_target_rdeps["wrapped"],
                {"src/consumer/wrap_user", "src/lists"},
            )
            self.assertEqual(
                true_rdeps,
                {
                    "src/consumer/dep_user",
                    "src/consumer/wrap_user",
                    "src/lists",
                },
            )

    def test_visibility_audit_preexisting_variable_bound_visibility(self):
        vis_audit_sh = os.path.join(
            os.path.dirname(os.path.abspath(__file__)), "visibility_audit.sh"
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "-C", tmpdir, "init", "-q"], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "test-user"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )

            callers = []
            for area in (
                "cobalt",
                "connectivity",
                "developer",
                "diagnostics",
                "media",
                "power",
                "security",
            ):
                for idx in range(3):
                    pkg = f"src/{area}/comp_{idx}"
                    callers.append(f"//{pkg}:__pkg__")
                    cdir = os.path.join(tmpdir, pkg)
                    os.makedirs(cdir, exist_ok=True)
                    with open(os.path.join(cdir, "BUILD.bazel"), "w") as f:
                        f.write(
                            f'rustc_library(name = "c_{idx}", deps = ["//src/lib/shared"])\n'
                        )

            vis_entries_src = ",\n    ".join(f'"{c}"' for c in callers)
            shared_dir = os.path.join(tmpdir, "src/lib/shared")
            os.makedirs(shared_dir, exist_ok=True)
            with open(os.path.join(shared_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    f"""SHARED_VIS = [
    {vis_entries_src},
]

SHARED_VIS += []

rustc_library(
    name = "shared",
    srcs = ["lib.rs"],
    visibility = SHARED_VIS,
)
"""
                )
            with open(os.path.join(shared_dir, "lib.rs"), "w") as f:
                f.write("pub fn f() {}\n")

            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "init"], check=True
            )

            # Edit an unrelated attribute on the target with pre-existing variable visibility.
            with open(os.path.join(shared_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    f"""SHARED_VIS = [
    {vis_entries_src},
]

SHARED_VIS += []

rustc_library(
    name = "shared",
    srcs = ["lib.rs"],
    edition = "2024",
    visibility = SHARED_VIS,
)
"""
                )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "update target"],
                check=True,
            )

            vis_vals, no_vis, has_default = rl.get_preexisting_vis_info(
                tmpdir, "src/lib/shared/BUILD.bazel", "HEAD~1"
            )
            self.assertEqual(vis_vals, set(callers))
            self.assertEqual(no_vis, set())
            self.assertFalse(has_default)

            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/lib/shared"
            env["PLANTER_CHANGE_BASE"] = "HEAD~1"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            va_out = subprocess.check_output([vis_audit_sh], env=env, text=True)
            errors = [
                f for f in json.loads(va_out) if f.get("severity") == "error"
            ]
            self.assertEqual(errors, [])

            # Also verify uncommitted edits (change_base == HEAD) resolve
            # pre-existing variable-bound visibility from HEAD while catching
            # a newly added sprawling variable-bound visibility list.
            other_callers = []
            for area in (
                "cobalt",
                "connectivity",
                "developer",
                "diagnostics",
                "media",
                "power",
                "security",
            ):
                for idx in range(3):
                    opkg = f"src/{area}/other_{idx}"
                    other_callers.append(f"//{opkg}:__pkg__")
                    odir = os.path.join(tmpdir, opkg)
                    os.makedirs(odir, exist_ok=True)
                    with open(os.path.join(odir, "BUILD.bazel"), "w") as f:
                        f.write(
                            f'rustc_library(name = "o_{idx}", deps = ["//src/lib/shared:shared_new"])\n'
                        )
            other_vis_entries_src = ",\n    ".join(
                f'"{c}"' for c in other_callers
            )
            with open(os.path.join(shared_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    f"""SHARED_VIS = [
    {vis_entries_src},
]

SHARED_VIS += []

NEW_SPRAWLING_VIS = [
    {other_vis_entries_src},
]

rustc_library(
    name = "shared",
    srcs = ["lib.rs"],
    edition = "2024",
    visibility = SHARED_VIS,
)

rustc_library(
    name = "shared_new",
    srcs = ["lib.rs"],
    visibility = NEW_SPRAWLING_VIS,
)
"""
                )
            env["PLANTER_CHANGE_BASE"] = "HEAD"
            va_wt_out = subprocess.check_output(
                [vis_audit_sh], env=env, text=True
            )
            wt_errors = [
                f for f in json.loads(va_wt_out) if f.get("severity") == "error"
            ]
            self.assertEqual(len(wt_errors), 1)
            self.assertEqual(
                wt_errors[0]["category"], "overly_narrow_global_visibility"
            )
            self.assertIn("shared_new", wt_errors[0]["message"])

    def test_includecode_repoint_and_fence_language_update(self):
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", tmpdir, *args],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

            def write(rel: str, content: str) -> None:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(textwrap.dedent(content))

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")
            write(
                "src/ex/BUILD.gn",
                """
                # [START ex_cfg]
                fuchsia_structured_config("cfg") {}
                # [END ex_cfg]
                """,
            )
            write(
                "docs/ex/page.md",
                """
                Example:

                ```gn
                {% includecode gerrit_path="src/ex/BUILD.gn" region_tag="ex_cfg" adjust_indentation="auto" %}
                ```

                Unrelated snippet:

                ```gn
                group("other") {}
                ```
                """,
            )
            git("add", ".")
            git("commit", "-q", "-m", "base")

            write("src/ex/BUILD.gn", "")
            write(
                "src/ex/BUILD.bazel",
                """
                # [START ex_cfg]
                fx_structured_config(name = "cfg")
                # [END ex_cfg]
                """,
            )
            # Paired ```gn -> ```bazel fence around repointed includecode passes.
            write(
                "docs/ex/page.md",
                """
                Example:

                ```bazel
                {% includecode gerrit_path="src/ex/BUILD.bazel" region_tag="ex_cfg" adjust_indentation="auto" %}
                ```

                Unrelated snippet:

                ```gn
                group("other") {}
                ```
                """,
            )
            self.assertTrue(
                pcl.is_includecode_repoint_edit(
                    tmpdir, "HEAD", "docs/ex/page.md"
                )
            )

            # Switching an unrelated ```gn fence not wrapping a repointed block fails.
            write(
                "docs/ex/page.md",
                """
                Example:

                ```bazel
                {% includecode gerrit_path="src/ex/BUILD.bazel" region_tag="ex_cfg" adjust_indentation="auto" %}
                ```

                Unrelated snippet:

                ```bazel
                group("other") {}
                ```
                """,
            )
            self.assertFalse(
                pcl.is_includecode_repoint_edit(
                    tmpdir, "HEAD", "docs/ex/page.md"
                )
            )

    def test_strip_non_dep_lists_drops_bazel_test_patterns(self):
        gn = textwrap.dedent(
            """
            bazel_test_suite("bazel_tests") {
              tests = [ "//src/foo/..." ]
              exclude_tests = [ "//src/foo/bar:baz_test" ]
            }
            group("tests") {
              deps = [ "//src/keep:tests" ]
            }
            """
        )
        stripped = rl.strip_non_dep_lists(gn, True)
        self.assertEqual(len(stripped), len(gn))
        self.assertNotIn("//src/foo", stripped)
        self.assertIn("//src/keep:tests", stripped)

    def test_bazel_test_selection_checks(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        tools_dir = os.path.abspath(os.path.join(checks_dir, "..", "tools"))
        ann_sh = os.path.join(checks_dir, "cc_header_deps_and_annotations.sh")
        vis_audit_sh = os.path.join(checks_dir, "visibility_audit.sh")
        cq_reach_sh = os.path.join(checks_dir, "cq_reachability.sh")
        run_checks_sh = os.path.join(tools_dir, "run_checks.sh")

        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "-C", tmpdir, "init", "-q"], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "test-user"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )

            def write(rel, content):
                p = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "w", encoding="utf-8") as f:
                    f.write(textwrap.dedent(content))

            # Set up origin/main commit, including a pre-existing test_suite().
            write(
                "build/bazel/rules/testing/fx_test.bzl",
                "def fx_test(**kw): pass\n",
            )
            write(
                "src/area/BUILD.bazel",
                """
                # @bazel2gn:skip
                test_suite(
                    name = "analysis_tests",
                    tests = [],
                )
                """,
            )
            write(
                "src/area/BUILD.gn",
                """
                group("tests") {
                  testonly = true
                }
                """,
            )
            write(
                "src/area/sub/pkg/BUILD.gn",
                """
                ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                rustc_library("pkg") {}
                """,
            )
            write(
                "src/dual_anc/BUILD.gn",
                """
                group("tests") {
                  testonly = true
                }
                ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                rustc_library("dual_anc") {}
                """,
            )
            write(
                "src/dual_anc/child/BUILD.gn",
                """
                group("tests") {
                  testonly = true
                  deps = [ ":child_test($host_toolchain)" ]
                }
                rustc_library("child") {}
                rustc_test("child_test") {}
                """,
            )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "init"], check=True
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "update-ref",
                    "refs/remotes/origin/main",
                    "HEAD",
                ],
                check=True,
            )

            # 1. # @bazel2gn:skip above test_suite() does not require a comment,
            # while an undocumented # @bazel2gn:skip on rustc_library does.
            write(
                "src/area/sub/pkg/BUILD.bazel",
                """
                load("//build/bazel/rules/rust:defs.bzl", "rustc_library", "rustc_test")

                # @bazel2gn:skip
                test_suite(
                    name = "tests",
                    tests = [":pkg_test"],
                    visibility = ["//src/area:__pkg__"],
                )

                # @bazel2gn:skip
                rustc_library(
                    name = "pkg",
                    srcs = ["lib.rs"],
                )

                rustc_test(
                    name = "pkg_test",
                    deps = [":pkg"],
                )
                """,
            )
            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/area/sub/pkg"
            env["PLANTER_TARGET_DIRS"] = "src/area/sub/pkg"
            env["PLANTER_CHANGE_BASE"] = "HEAD"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            ann_findings = json.loads(
                subprocess.check_output([ann_sh], env=env, text=True)
            )
            undoc_lines = [
                f["line"]
                for f in ann_findings
                if f.get("category") == "undocumented_bazel2gn_directive"
            ]
            self.assertEqual(undoc_lines, [11])

            # 2. Patterns select tests, so visibility_audit flags ancestor visibility
            # on tests and test_suite()s alike.
            write(
                "src/area/sub/pkg/BUILD.bazel",
                """
                load("//build/bazel/rules/rust:defs.bzl", "rustc_test")

                # @bazel2gn:skip
                test_suite(
                    name = "tests",
                    tests = [":pkg_test"],
                    visibility = ["//src/area:__pkg__"],
                )

                # @bazel2gn:skip
                test_suite(
                    name = "sub_tests",
                    tests = ["//src/area/sub/other:tests"],
                    visibility = ["//src/area:__pkg__"],
                )

                # @bazel2gn:skip
                test_suite(
                    name = "local_helper_suite",
                    tests = [":pkg_test"],
                    visibility = ["//src/area:__pkg__"],
                )

                rustc_test(
                    name = "pkg_test",
                    visibility = ["//src/area:__pkg__"],
                )
                """,
            )
            va_findings = json.loads(
                subprocess.check_output([vis_audit_sh], env=env, text=True)
            )
            fp_msgs = [
                f["message"]
                for f in va_findings
                if f.get("category") == "false_positive_rdep_visibility"
            ]
            for name in (
                "tests",
                "sub_tests",
                "local_helper_suite",
                "pkg_test",
            ):
                self.assertTrue(
                    any(f"'{name}'" in m for m in fp_msgs), (name, fp_msgs)
                )
            for f in va_findings:
                self.assertNotIn(
                    'test_suite(name = "tests"', f.get("remediation") or ""
                )
            self.assertTrue(
                any(
                    "'pkg_test'" in f["message"]
                    and "bazel_test_suite()" in (f.get("remediation") or "")
                    for f in va_findings
                    if f.get("category") == "false_positive_rdep_visibility"
                )
            )

            # 3. With no `bazel_test_suite()` pattern above the package,
            # cq_reachability asks the coder to dispute instead of adding a
            # `test_suite()`, and never asks for `# @bazel2gn:skip`.
            write(
                "src/dual_anc/child/BUILD.bazel",
                """
                load("//build/bazel/rules/rust:defs.bzl", "host_rustc_test", "rustc_library")

                rustc_library(
                    name = "child",
                    srcs = ["lib.rs"],
                )

                host_rustc_test(
                    name = "child_test",
                    deps = [":child"],
                )
                """,
            )
            env_dual = dict(env)
            env_dual["PLANTER_TARGET_DIR"] = "src/dual_anc/child"
            env_dual["PLANTER_TARGET_DIRS"] = "src/dual_anc/child"

            def cq_findings_of(category, target_env=env_dual):
                return tuple(
                    f
                    for f in json.loads(
                        subprocess.check_output(
                            [cq_reach_sh], env=target_env, text=True
                        )
                    )
                    if f.get("category") == category
                )

            unexp = cq_findings_of("unexported_bazel_test")
            self.assertEqual(len(unexp), 1)
            self.assertIn(
                "`CoderReport.disputed_findings`", unexp[0]["remediation"]
            )
            self.assertNotIn("test_suite(name", unexp[0]["remediation"])
            self.assertNotIn("@bazel2gn:skip", unexp[0]["remediation"])

            # 4. run_checks._is_missing_agg_disputable_finding matches child
            # subpackages and overflow summary findings.
            with open(run_checks_sh, encoding="utf-8") as rcf:
                rc_src = rcf.read()
            m_fn = re.search(
                r"(def _missing_agg_disputable_dirs.*?\n(?=def _format_script_blocking_summary))",
                rc_src,
                re.S,
            )
            self.assertIsNotNone(m_fn)
            ns = {"os": os}
            exec(m_fn.group(1), ns)
            is_disp = ns["_is_missing_agg_disputable_finding"]
            sample_findings = [
                {
                    "source": "cq_reachability",
                    "category": "unexported_bazel_test",
                    "file": "src/foo/BUILD.bazel",
                    "remediation": "report in `CoderReport.disputed_findings`",
                },
                {
                    "source": "tests_json_parity",
                    "category": "test_dropped_from_tests_json",
                    "file": "src/foo/sub/BUILD.gn",
                },
                {
                    "source": "tests_json_parity",
                    "category": "test_dropped_from_tests_json",
                    "file": "",
                },
                {
                    "source": "tests_json_parity",
                    "category": "dual_build_bazel_variant_missing",
                    "file": "src/foo/BUILD.gn",
                },
            ]
            self.assertTrue(is_disp(sample_findings[1], sample_findings))
            self.assertTrue(is_disp(sample_findings[2], sample_findings))
            self.assertTrue(is_disp(sample_findings[3], sample_findings))
            sample_with_unrelated = sample_findings + [
                {
                    "source": "tests_json_parity",
                    "category": "test_dropped_from_tests_json",
                    "file": "src/other/BUILD.gn",
                }
            ]
            self.assertFalse(is_disp(sample_findings[2], sample_with_unrelated))

            # 5. An ancestor `bazel_test_suite()` whose patterns don't cover the
            # package gets a new pattern for it.
            write(
                "src/BUILD.gn",
                """
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/other/..." ]
                }
                group("tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }
                """,
            )
            unexp = cq_findings_of("unexported_bazel_test")
            self.assertEqual(len(unexp), 1)
            self.assertIn(
                '`"//src/dual_anc/child/..."`', unexp[0]["remediation"]
            )
            self.assertIn("'src/BUILD.gn'", unexp[0]["remediation"])
            self.assertNotIn("disputed_findings", unexp[0]["remediation"])

            # A covering pattern exports the test with no other wiring.
            write(
                "src/BUILD.gn",
                """
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/..." ]
                }
                group("tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }
                """,
            )
            self.assertSequenceEqual(
                cq_findings_of("unexported_bazel_test"), ()
            )
            self.assertSequenceEqual(
                cq_findings_of("unwired_bazel_test_suite"), ()
            )

            # `exclude_tests` keeps a test out on purpose.
            write(
                "src/BUILD.gn",
                """
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/..." ]
                  exclude_tests = [ "//src/dual_anc/child:child_test" ]
                }
                group("tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }
                """,
            )
            self.assertSequenceEqual(
                cq_findings_of("unexported_bazel_test"), ()
            )

            # A pattern suite that no test group reaches doesn't count.
            write(
                "src/BUILD.gn",
                """
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/..." ]
                }
                """,
            )
            unwired = cq_findings_of("unwired_bazel_test_suite")
            self.assertEqual(len(unwired), 1)
            self.assertEqual(unwired[0]["file"], "src/BUILD.gn")
            self.assertIn('`":bazel_tests"`', unwired[0]["remediation"])

            write(
                "src/BUILD.gn",
                """
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/..." ]
                }
                group("tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }
                """,
            )

            # A bare `go_test` isn't something patterns find, so it isn't wired
            # just because a pattern covers its package.
            write(
                "src/dual_anc/child/BUILD.bazel",
                """
                load("//build/bazel/rules/go:defs.bzl", "go_test")
                load("//build/bazel/rules/rust:defs.bzl", "host_rustc_test", "rustc_library")

                rustc_library(
                    name = "child",
                    srcs = ["lib.rs"],
                )

                host_rustc_test(
                    name = "child_test",
                    deps = [":child"],
                )

                go_test(
                    name = "child_go_test",
                )
                """,
            )
            orphaned = cq_findings_of("orphaned_test_target")
            self.assertEqual(
                [f["message"].split("'")[1] for f in orphaned],
                [":child_go_test"],
            )

            # Migrated packages don't get their own `bazel_test_suite()`.
            with open(
                os.path.join(tmpdir, "src/dual_anc/child/BUILD.gn"),
                encoding="utf-8",
            ) as f:
                child_gn = f.read()
            write(
                "src/dual_anc/child/BUILD.gn",
                child_gn
                + """
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/dual_anc/child/..." ]
                }
                """,
            )
            per_pkg = cq_findings_of("per_package_bazel_test_suite")
            self.assertEqual(len(per_pkg), 1)
            self.assertEqual(per_pkg[0]["severity"], "warning")
            # The hint mustn't point back at the suite it asks to remove.
            hint = per_pkg[0]["remediation"].split("For the tests")[1]
            self.assertNotIn("'src/dual_anc/child/BUILD.gn'", hint)
            # A package with child packages may be an area root, so its suite is fine.
            write("src/dual_anc/child/sub/BUILD.bazel", "")
            self.assertSequenceEqual(
                cq_findings_of("per_package_bazel_test_suite"), ()
            )
            os.remove(
                os.path.join(tmpdir, "src/dual_anc/child/sub/BUILD.bazel")
            )
            write("src/dual_anc/child/BUILD.gn", child_gn)

            # A raw host `rustc_test` isn't a `host_test` rule, so patterns
            # don't find it even when they cover its package.
            write(
                "src/dual_anc/child/BUILD.bazel",
                """
                load("//build/bazel/rules/rust:defs.bzl", "rustc_library", "rustc_test")

                rustc_library(
                    name = "child",
                    srcs = ["lib.rs"],
                )

                rustc_test(
                    name = "child_test",
                    deps = [":child"],
                    target_compatible_with = HOST_OS_CONSTRAINTS,
                )
                """,
            )
            unexp = cq_findings_of("unexported_bazel_test")
            self.assertEqual(len(unexp), 1)
            self.assertIn("wrap_host_rust_test", unexp[0]["remediation"])

            # A new package `test_suite()` is flagged as unneeded.
            write(
                "src/dual_anc/child/BUILD.bazel",
                """
                load("//build/bazel/rules/rust:defs.bzl", "host_rustc_test", "rustc_library")

                test_suite(
                    name = "host_tests",
                    tests = [":child_test"],
                )

                rustc_library(
                    name = "child",
                    srcs = ["lib.rs"],
                )

                host_rustc_test(
                    name = "child_test",
                    deps = [":child"],
                )
                """,
            )
            # New test_suite()s count anywhere in the change, not just in the target.
            write(
                "src/area/BUILD.bazel",
                """
                # @bazel2gn:skip
                test_suite(
                    name = "analysis_tests",
                    tests = [],
                )

                test_suite(
                    name = "more_tests",
                    tests = [],
                )

                # "manual" keeps patterns from selecting it, so it's fine.
                test_suite(
                    name = "grouped_tests",
                    tests = ["//src/area/sub:sub_tests"],
                    tags = ["manual"],
                )
                """,
            )
            unneeded = cq_findings_of("unneeded_test_suite")
            self.assertEqual(
                sorted(
                    (f["file"], f["line"], f["severity"])
                    for f in unneeded
                    # Part 2 added suites there too.
                    if f["file"] != "src/area/sub/pkg/BUILD.bazel"
                ),
                [
                    ("src/area/BUILD.bazel", 8, "warning"),
                    ("src/dual_anc/child/BUILD.bazel", 4, "warning"),
                ],
            )
            self.assertSequenceEqual(
                cq_findings_of("unexported_bazel_test"), ()
            )

            # `fx_bootfs_test` is recognized as a device test rule that wraps
            # its inner `fx_cc_test_binary` and honors `tags = ["manual"]`,
            # including when `BUILD.gn` drops `group("tests")` for a Bazel
            # pattern suite (or keeps a sentinel GN file in dual-build).
            write("src/BUILD.gn", "")
            write(
                "src/bootfs_pkg/BUILD.gn",
                """
                group("tests") {
                  testonly = true
                  deps = [ ":child_bootfs_test" ]
                }
                bootfs_test("child_bootfs_test") {}
                """,
            )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "bootfs base"],
                check=True,
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "update-ref",
                    "refs/remotes/origin/main",
                    "HEAD",
                ],
                check=True,
            )
            write(
                "src/BUILD.gn",
                """
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/..." ]
                }
                group("tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }
                """,
            )
            write(
                "src/bootfs_pkg/BUILD.bazel",
                """
                load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")

                fx_cc_test_binary(
                    name = "child_bin",
                    srcs = ["test.cc"],
                )

                fx_bootfs_test(
                    name = "child_bootfs_test",
                    binary = ":child_bin",
                )

                fx_bootfs_test(
                    name = "child_manual_bootfs_test",
                    binary = ":child_bin",
                    tags = ["manual"],
                )
                """,
            )
            env_bootfs = env | {
                "PLANTER_CHANGE_BASE": "origin/main",
                "PLANTER_TARGET_DIR": "src/bootfs_pkg",
                "PLANTER_TARGET_DIRS": "src/bootfs_pkg",
            }

            # Dual-build `BUILD.gn` keeps `bootfs_test(...)` above the sentinel
            # referencing the generated `cc_test_executable`; no orphan errors.
            write(
                "src/bootfs_pkg/BUILD.gn",
                """
                bootfs_test("child_bootfs_test") {
                  deps = [ ":child_bin" ]
                }
                ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                cc_test_executable("child_bin") {}
                """,
            )
            self.assertSequenceEqual(
                cq_findings_of("unexported_bazel_test", env_bootfs), ()
            )
            self.assertSequenceEqual(
                cq_findings_of("orphaned_test_target", env_bootfs), ()
            )

            # Partial migration keeping a non-test GN file without `group("tests")`
            # passes `check_base_gn_test_preservation` only when `fx_bootfs_test`
            # unwraps `:child_bin` and is selected by `bazel_test_suite()`.
            write("src/bootfs_pkg/BUILD.gn", 'source_set("helper") {}\n')
            self.assertSequenceEqual(
                cq_findings_of("unexported_bazel_test", env_bootfs), ()
            )
            self.assertSequenceEqual(
                cq_findings_of("orphaned_test_target", env_bootfs), ()
            )
            self.assertSequenceEqual(
                cq_findings_of("dropped_tests_group", env_bootfs), ()
            )

            write(
                "src/BUILD.gn",
                """
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/other/..." ]
                }
                group("tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }
                """,
            )
            self.assertSequenceEqual(
                tuple(
                    f["message"].split("'")[1]
                    for f in cq_findings_of("unexported_bazel_test", env_bootfs)
                ),
                (":child_bootfs_test",),
            )
            self.assertEqual(
                len(cq_findings_of("dropped_tests_group", env_bootfs)), 1
            )

    def test_build_only_scope_rustfmt_clone_reflow(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        scope_sh = os.path.join(checks_dir, "build_only_scope.sh")

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", tmpdir, *args],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

            def write(rel: str, content: str) -> None:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(textwrap.dedent(content))

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")
            write("src/demo/BUILD.gn", 'rustc_library("demo") {\n}\n')
            write(
                "src/demo/src/lib.rs",
                """
                #[cfg(test)]
                mod tests {
                    fn t(v: String) {
                        check(
                            v.clone(),
                        );
                    }
                }
                """,
            )
            git("add", ".")
            git("commit", "-q", "-m", "base")

            write(
                "src/demo/BUILD.bazel",
                """
                load("//build/bazel/rules/rust:defs.bzl", "rustc_test")

                rustc_test(
                    name = "demo_test",
                    srcs = ["src/lib.rs"],
                    lint_config = "//build/config/rust/lints:clippy_warn_all",
                )
                """,
            )
            write(
                "src/demo/src/lib.rs",
                """
                #[cfg(test)]
                mod tests {
                    fn t(v: String) {
                        check(v);
                    }
                }
                """,
            )
            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/demo"
            env["PLANTER_CHANGE_BASE"] = "HEAD"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            out = json.loads(
                subprocess.check_output([scope_sh], env=env, text=True)
            )
            self.assertEqual(
                [f for f in out if f.get("severity") == "error"],
                [],
                out,
            )

            # Adding an unrelated token edit alongside .clone() removal must fail.
            write(
                "src/demo/src/lib.rs",
                """
                #[cfg(test)]
                mod tests {
                    fn t(v: String) {
                        other(v);
                    }
                }
                """,
            )
            out_bad = json.loads(
                subprocess.check_output([scope_sh], env=env, text=True)
            )
            errs_bad = [
                f
                for f in out_bad
                if f.get("category") == "non_build_file_modified"
            ]
            self.assertEqual(len(errs_bad), 1, out_bad)

    def test_stacked_parent_commit_format_and_active_prereq_rebase_guard(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        cm_sh = os.path.join(checks_dir, "commit_message_format.sh")
        cq_sh = os.path.join(checks_dir, "cq_reachability.sh")

        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "-C", tmpdir, "init", "-q"], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "test-user"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )

            def write(rel, content):
                p = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "w", encoding="utf-8") as f:
                    f.write(textwrap.dedent(content))

            write(
                "src/dep/BUILD.bazel",
                """
                cc_library(
                    name = "dep",
                    visibility = ["//src/foo:__pkg__"],
                )
                """,
            )
            write("src/foo/BUILD.gn", 'source_set("foo") {}\n')
            write("src/foo/bar/BUILD.gn", 'source_set("bar") {}\n')
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "base"], check=True
            )
            base_sha = subprocess.check_output(
                ["git", "-C", tmpdir, "rev-parse", "HEAD"], text=True
            ).strip()

            # Upstream origin/main advances with a conflicting edit in src/dep/BUILD.bazel.
            write(
                "src/dep/BUILD.bazel",
                """
                cc_library(
                    name = "dep",
                    visibility = [
                        "//src/foo:__pkg__",
                        "//src/upstream:__pkg__",
                    ],
                )
                """,
            )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "upstream"],
                check=True,
            )
            origin_sha = subprocess.check_output(
                ["git", "-C", tmpdir, "rev-parse", "HEAD"], text=True
            ).strip()
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "update-ref",
                    "refs/remotes/origin/main",
                    origin_sha,
                ],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "reset", "--hard", "-q", base_sha],
                check=True,
            )

            # Stacked prerequisite commit 1 grants visibility in src/dep/BUILD.bazel.
            write(
                "src/dep/BUILD.bazel",
                """
                cc_library(
                    name = "dep",
                    visibility = [
                        "//src/foo:__pkg__",
                        "//src/foo/bar:__pkg__",
                    ],
                )
                """,
            )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "commit",
                    "-q",
                    "-m",
                    "[bazel] Grant dep visibility\n\nChange-Id: I" + "1" * 40,
                ],
                check=True,
            )

            # Stacked parent migration commit migrates //src/foo (not child //src/foo/bar).
            write("src/foo/BUILD.bazel", 'cc_library(name = "foo")\n')
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //src/foo\n\n"
                    "Migrate //src/foo.\n\n"
                    "Test: fx lint\n"
                    "Bazel-Migration-Target: //src/foo:foo\n"
                    "Change-Id: I" + "2" * 40,
                ],
                check=True,
            )

            # Current task is //src/foo/bar with uncommitted working-tree edits.
            write(
                "src/foo/bar/BUILD.bazel",
                """
                cc_library(
                    name = "bar",
                    deps = ["//src/dep"],
                )
                """,
            )
            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": "src/foo/bar",
                    "PLANTER_TARGET_DIRS": "src/foo/bar",
                    "PLANTER_CHANGE_BASE": base_sha,
                    "PLANTER_ORIG_CHANGE_BASE": "HEAD",
                    "PLANTER_SKIP_BUILD": "1",
                }
            )
            # Prevent cq_reachability from fetching network origin/main over test ref.
            git_dir = subprocess.check_output(
                ["git", "-C", tmpdir, "rev-parse", "--absolute-git-dir"],
                text=True,
            ).strip()
            with open(os.path.join(git_dir, "FETCH_HEAD"), "w") as fh:
                fh.write(origin_sha + "\n")

            cm_findings = json.loads(
                subprocess.check_output([cm_sh], env=env, text=True)
            )
            self.assertEqual(cm_findings, [])

            cq_findings = json.loads(
                subprocess.check_output([cq_sh], env=env, text=True)
            )
            rebase_findings = [
                f
                for f in cq_findings
                if f.get("category") == "upstream_rebase_conflict"
            ]
            self.assertEqual(len(rebase_findings), 1)
            self.assertIn(
                "Rebase the full prerequisite commit stack",
                rebase_findings[0]["remediation"],
            )
            self.assertNotIn(
                "Detach `HEAD` onto the latest `origin/main`",
                rebase_findings[0]["remediation"],
            )

            # Also keep active prerequisite stack when HEAD is a task commit
            # whose prerequisite commit HEAD~1 grants visibility in src/dep.
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //src/foo/bar\n\n"
                    "Migrate //src/foo/bar.\n\n"
                    "Test: fx lint\n"
                    "Bazel-Migration-Target: //src/foo/bar:bar\n"
                    "TAG: planter\n"
                    "Change-Id: I" + "3" * 40,
                ],
                check=True,
            )
            cq_committed = json.loads(
                subprocess.check_output([cq_sh], env=env, text=True)
            )
            rebase_committed = [
                f
                for f in cq_committed
                if f.get("category") == "upstream_rebase_conflict"
            ]
            self.assertEqual(len(rebase_committed), 1)
            self.assertIn(
                "Rebase the full prerequisite commit stack",
                rebase_committed[0]["remediation"],
            )
            self.assertNotIn(
                "Detach `HEAD` onto the latest `origin/main`",
                rebase_committed[0]["remediation"],
            )

    def test_sso_https_git_config_args_skips_vendor_google(self):
        import rdeps_lib as rl

        with tempfile.TemporaryDirectory() as td:
            subprocess.run(
                ["git", "init", td], check=True, stdout=subprocess.DEVNULL
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    td,
                    "config",
                    "remote.origin.url",
                    "sso://turquoise-internal/vendor/google",
                ],
                check=True,
            )
            self.assertEqual(rl.sso_https_git_config_args(td), [])

            subprocess.run(
                [
                    "git",
                    "-C",
                    td,
                    "config",
                    "remote.origin.url",
                    "sso://fuchsia/third_party/foo",
                ],
                check=True,
            )
            self.assertEqual(
                rl.sso_https_git_config_args(td),
                [
                    "-c",
                    "url.https://fuchsia.googlesource.com/.insteadOf=sso://fuchsia/",
                ],
            )

    def test_unrestricted_fostr_fidl_subpackages(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        vis_audit_sh = os.path.join(checks_dir, "visibility_audit.sh")

        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "-C", tmpdir, "init", "-q"], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "test-user"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )

            pkg_dir = os.path.join(tmpdir, "src/lib/fostr/fidl/fuchsia.example")
            caller_dir = os.path.join(tmpdir, "src/sys/bar")
            os.makedirs(pkg_dir)
            os.makedirs(caller_dir)

            with open(os.path.join(pkg_dir, "BUILD.gn"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        fostr_fidl("fuchsia.example") {
                          fidl_target = "//sdk/fidl/fuchsia.example"
                        }
                        fostr_fidl("testonly_ex") {
                          fidl_target = "//sdk/fidl/fuchsia.example"
                          testonly = true
                        }
                        """
                    )
                )
            with open(os.path.join(caller_dir, "BUILD.gn"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        source_set("bar") {
                          deps = [
                            "//src/lib/fostr/fidl/fuchsia.example",
                            "//src/lib/fostr/fidl/fuchsia.example:testonly_ex",
                          ]
                        }
                        """
                    )
                )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "init"], check=True
            )

            with open(os.path.join(pkg_dir, "BUILD.gn"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                        fostr_fidl("fuchsia.example") {
                          fidl_target = "//sdk/fidl/fuchsia.example"
                        }
                        fostr_fidl("testonly_ex") {
                          fidl_target = "//sdk/fidl/fuchsia.example"
                          testonly = true
                        }
                        """
                    )
                )

            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/lib/fostr/fidl/fuchsia.example"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            # 1. Non-test unrestricted GN-synced fostr_fidl allows //:__subpackages__.
            with open(os.path.join(pkg_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        load("//src/lib/fostr/build:fostr_fidl.bzl", "fostr_fidl")

                        fostr_fidl(
                            name = "fuchsia.example",
                            fidl_target = "//sdk/fidl/fuchsia.example",
                            visibility = ["//:__subpackages__"],
                        )
                        """
                    )
                )
            va_out = subprocess.check_output([vis_audit_sh], env=env, text=True)
            findings = json.loads(va_out)
            disguised = [
                f
                for f in findings
                if f.get("category") == "disguised_public_visibility"
            ]
            self.assertEqual(disguised, [], findings)

            # 2. testonly=True or @bazel2gn:skip fostr_fidl still flags disguised_public_visibility.
            with open(os.path.join(pkg_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        load("//src/lib/fostr/build:fostr_fidl.bzl", "fostr_fidl")

                        fostr_fidl(
                            name = "testonly_ex",
                            fidl_target = "//sdk/fidl/fuchsia.example",
                            testonly = True,
                            visibility = ["//:__subpackages__"],
                        )

                        # @bazel2gn:skip
                        fostr_fidl(
                            name = "brand_new",
                            fidl_target = "//sdk/fidl/fuchsia.example",
                            visibility = ["//:__subpackages__"],
                        )
                        """
                    )
                )
            va_out2 = subprocess.check_output(
                [vis_audit_sh], env=env, text=True
            )
            findings2 = json.loads(va_out2)
            disguised2 = [
                f
                for f in findings2
                if f.get("category") == "disguised_public_visibility"
            ]
            self.assertEqual(len(disguised2), 2, findings2)

    def test_preexisting_narrow_vis_and_fx_package_not_widened(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        vis_audit_sh = os.path.join(checks_dir, "visibility_audit.sh")

        # Unit check: package_targets use narrow caller visibility rather than
        # repository-wide subpackage rollup even when testonly across 3 areas.
        multi_area_callers = [
            "src/alpha/sub/tests/a",
            "src/beta/tests/b",
            "src/gamma/tests/c",
        ]
        self.assertEqual(
            rl.recommend_visibility(
                multi_area_callers,
                "src/alpha/sub",
                is_test_support=True,
                target_name="pkg-debug",
                package_targets={"pkg-debug"},
            ),
            [
                "//src/alpha/sub/tests/a:__pkg__",
                "//src/beta/tests/b:__pkg__",
                "//src/gamma/tests/c:__pkg__",
            ],
        )
        self.assertEqual(
            rl.recommend_visibility(
                multi_area_callers,
                "src/alpha/sub",
                is_test_support=True,
                target_name="support_lib",
                package_targets={"pkg-debug"},
            ),
            ["//:__subpackages__"],
        )

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", tmpdir, *args],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

            def write(rel: str, content: str) -> None:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(textwrap.dedent(content))

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")

            # Upstream package with pre-existing narrow visibility on both a
            # testonly fx_package and a testonly rustc_library, plus unrestricted
            # GN targets in BUILD.gn.
            write(
                "src/alpha/svc/BUILD.gn",
                """
                bazel_fuchsia_package("pkg-debug") {
                  testonly = true
                }
                rustc_library("preexisting_helper") {
                  testonly = true
                }
                rustc_library("new_helper") {
                  testonly = true
                }
                """,
            )
            write(
                "src/alpha/svc/BUILD.bazel",
                """
                fx_package(
                    name = "pkg-debug",
                    testonly = True,
                    components = [":cmp"],
                    visibility = [
                        "//src/alpha/caller:__pkg__",
                        "//src/beta/caller:__pkg__",
                    ],
                )

                rustc_library(
                    name = "preexisting_helper",
                    srcs = ["helper.rs"],
                    testonly = True,
                    visibility = [
                        "//src/alpha/caller:__pkg__",
                        "//src/beta/caller:__pkg__",
                    ],
                )
                """,
            )
            write(
                "src/alpha/caller/BUILD.bazel",
                """
                fx_package(
                    name = "a_test",
                    testonly = True,
                    subpackages = ["//src/alpha/svc:pkg-debug"],
                )
                rustc_test(
                    name = "a_unit",
                    deps = [
                        "//src/alpha/svc:new_helper",
                        "//src/alpha/svc:preexisting_helper",
                    ],
                )
                """,
            )
            write(
                "src/beta/caller/BUILD.bazel",
                """
                fx_package(
                    name = "b_test",
                    testonly = True,
                    subpackages = ["//src/alpha/svc:pkg-debug"],
                )
                rustc_test(
                    name = "b_unit",
                    deps = [
                        "//src/alpha/svc:new_helper",
                        "//src/alpha/svc:preexisting_helper",
                    ],
                )
                """,
            )
            git("add", ".")
            git("commit", "-q", "-m", "base")

            # Now a third-area caller is added to the pre-existing narrow lists,
            # while a newly migrated fx_package keeps narrow visibility and a
            # newly migrated GN-synced testonly library narrows unrestricted GN
            # visibility across 3 areas.
            write(
                "src/gamma/caller/BUILD.bazel",
                """
                fx_package(
                    name = "c_test",
                    testonly = True,
                    subpackages = [
                        "//src/alpha/svc:pkg-debug",
                        "//src/alpha/svc:new-pkg-debug",
                    ],
                )
                rustc_test(
                    name = "c_unit",
                    deps = [
                        "//src/alpha/svc:new_helper",
                        "//src/alpha/svc:preexisting_helper",
                    ],
                )
                """,
            )
            write(
                "src/alpha/caller/BUILD.bazel",
                """
                fx_package(
                    name = "a_test",
                    testonly = True,
                    subpackages = [
                        "//src/alpha/svc:pkg-debug",
                        "//src/alpha/svc:new-pkg-debug",
                    ],
                )
                rustc_test(
                    name = "a_unit",
                    deps = [
                        "//src/alpha/svc:new_helper",
                        "//src/alpha/svc:preexisting_helper",
                    ],
                )
                """,
            )
            write(
                "src/beta/caller/BUILD.bazel",
                """
                fx_package(
                    name = "b_test",
                    testonly = True,
                    subpackages = [
                        "//src/alpha/svc:pkg-debug",
                        "//src/alpha/svc:new-pkg-debug",
                    ],
                )
                rustc_test(
                    name = "b_unit",
                    deps = [
                        "//src/alpha/svc:new_helper",
                        "//src/alpha/svc:preexisting_helper",
                    ],
                )
                """,
            )
            write(
                "src/alpha/svc/BUILD.bazel",
                """
                fx_package(
                    name = "pkg-debug",
                    testonly = True,
                    components = [":cmp"],
                    visibility = [
                        "//src/alpha/caller:__pkg__",
                        "//src/beta/caller:__pkg__",
                        "//src/gamma/caller:__pkg__",
                    ],
                )

                fx_package(
                    name = "new-pkg-debug",
                    testonly = True,
                    components = [":cmp"],
                    visibility = [
                        "//src/alpha/caller:__pkg__",
                        "//src/beta/caller:__pkg__",
                        "//src/gamma/caller:__pkg__",
                    ],
                )

                rustc_library(
                    name = "preexisting_helper",
                    srcs = ["helper.rs"],
                    testonly = True,
                    visibility = [
                        "//src/alpha/caller:__pkg__",
                        "//src/beta/caller:__pkg__",
                        "//src/gamma/caller:__pkg__",
                    ],
                )

                rustc_library(
                    name = "new_helper",
                    srcs = ["new_helper.rs"],
                    testonly = True,
                    visibility = [
                        "//src/alpha/caller:__pkg__",
                        "//src/beta/caller:__pkg__",
                        "//src/gamma/caller:__pkg__",
                    ],
                )
                """,
            )
            git("add", ".")
            git("commit", "-q", "-m", "add third area caller")

            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/gamma/caller"
            env["PLANTER_CHANGE_BASE"] = "HEAD~1"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            out = subprocess.check_output([vis_audit_sh], env=env, text=True)
            narrow_errs = [
                f
                for f in json.loads(out)
                if f.get("category") == "overly_narrow_global_visibility"
            ]
            # Only the newly migrated GN-synced library `new_helper` should be
            # flagged; pre-existing narrow lists and fx_package targets stay ok.
            self.assertEqual(len(narrow_errs), 1, narrow_errs)
            self.assertIn("new_helper", narrow_errs[0]["message"])

    def test_visibility_allowlist_files_not_external_rdeps(self):
        import rdeps_lib

        self.assertTrue(
            rdeps_lib.is_visibility_allowlist_file(
                "build/cpp/hlcpp_visibility.gni"
            )
        )
        self.assertTrue(
            rdeps_lib.is_visibility_allowlist_file(
                "build/cpp/hlcpp_visibility.bzl"
            )
        )
        self.assertFalse(
            rdeps_lib.is_visibility_allowlist_file("src/foo/BUILD.gn")
        )

        checks_dir = os.path.dirname(os.path.abspath(__file__))
        vis_audit_sh = os.path.join(checks_dir, "visibility_audit.sh")
        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "-C", tmpdir, "init", "-q"], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "test-user"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )
            pkg_dir = os.path.join(tmpdir, "src/camera/bin/factory_cli")
            allow_dir = os.path.join(tmpdir, "build/cpp")
            os.makedirs(pkg_dir)
            os.makedirs(allow_dir)
            with open(
                os.path.join(allow_dir, "hlcpp_visibility.gni"), "w"
            ) as f:
                f.write(
                    'hlcpp_visibility = [\n  "//src/camera/bin/factory_cli:camera_factory_cli_bin",\n]\n'
                )
            with open(
                os.path.join(allow_dir, "hlcpp_visibility.bzl"), "w"
            ) as f:
                f.write(
                    'HLCPP_VISIBILITY = [\n    "//src/camera/bin/factory_cli:__pkg__",\n]\n'
                )
            with open(os.path.join(pkg_dir, "BUILD.gn"), "w") as f:
                f.write(
                    'executable("camera_factory_cli_bin") {\n  sources = [ "main.cc" ]\n}\n'
                )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "init"], check=True
            )
            with open(os.path.join(pkg_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        load("//build/bazel/rules/cc:defs.bzl", "fx_cc_binary")

                        fx_cc_binary(
                            name = "camera_factory_cli_bin",
                            srcs = ["main.cc"],
                        )
                        """
                    )
                )
            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/camera/bin/factory_cli"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)
            out = subprocess.check_output([vis_audit_sh], env=env, text=True)
            findings = json.loads(out)
            self.assertEqual(
                [
                    f
                    for f in findings
                    if f.get("category")
                    in (
                        "missing_target_visibility",
                        "visibility_allowlist_false_rdep",
                        "false_positive_rdep_visibility",
                    )
                ],
                [],
                findings,
            )

    def test_resolve_relocated_target_dir(self):
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", tmpdir, *args], text=True
                ).strip()

            git("init", "-q")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test User")
            old_dir = os.path.join(tmpdir, "src", "old", "pkg")
            del_dir = os.path.join(tmpdir, "src", "deleted", "pkg")
            os.makedirs(old_dir, exist_ok=True)
            os.makedirs(del_dir, exist_ok=True)
            with open(os.path.join(old_dir, "BUILD.gn"), "w") as f:
                f.write(
                    '# Copyright\nsource_set("pkg") {\n  sources = [ "a.cc" ]\n}\n'
                )
            with open(os.path.join(old_dir, "a.cc"), "w") as f:
                f.write(
                    "// source file for rename detection\nint f() { return 0; }\n"
                )
            with open(os.path.join(del_dir, "BUILD.gn"), "w") as f:
                f.write('group("dead") {}\n')
            git("add", ".")
            git("commit", "-q", "-m", "initial")

            os.makedirs(os.path.join(tmpdir, "src", "mid"), exist_ok=True)
            git("mv", "src/old/pkg", "src/mid/pkg")
            git("commit", "-q", "-m", "move 1")
            os.makedirs(os.path.join(tmpdir, "src", "new"), exist_ok=True)
            git("mv", "src/mid/pkg", "src/new/pkg")
            git("commit", "-q", "-m", "move 2")
            git("rm", "-r", "-q", "src/deleted/pkg")
            git("commit", "-q", "-m", "delete dead")

            pcl._relocated_target_dir_cache.clear()
            self.assertEqual(
                pcl.resolve_relocated_target_dir(tmpdir, "src/old/pkg"),
                "src/new/pkg",
            )
            self.assertEqual(
                pcl.resolve_relocated_target_dir(tmpdir, "src/new/pkg"),
                "",
            )
            self.assertEqual(
                pcl.resolve_relocated_target_dir(tmpdir, "src/deleted/pkg"),
                "",
            )
            self.assertEqual(
                pcl.with_relocated_target_dirs(tmpdir, ["src/old/pkg"]),
                ["src/old/pkg", "src/new/pkg"],
            )


class BazelTestPatternTest(unittest.TestCase):
    def test_pattern_matches(self):
        self.assertTrue(pcl.bazel_test_pattern_matches("//foo/...", "//foo:t"))
        self.assertTrue(
            pcl.bazel_test_pattern_matches("//foo/...", "//foo/bar:t")
        )
        self.assertFalse(
            pcl.bazel_test_pattern_matches("//foo/...", "//foobar:t")
        )
        self.assertTrue(pcl.bazel_test_pattern_matches("//...", "//foo:t"))
        self.assertTrue(pcl.bazel_test_pattern_matches("//foo:t", "//foo:t"))
        self.assertTrue(pcl.bazel_test_pattern_matches("//foo:foo", "@//foo"))
        # `fx gen` rejects shorthand patterns, so they match nothing.
        self.assertFalse(pcl.bazel_test_pattern_matches("//foo", "//foo:foo"))
        self.assertFalse(pcl.bazel_test_pattern_matches("//foo:t", "//foo:u"))

    def test_parse_and_select(self):
        gn = textwrap.dedent(
            """\
            import("//build/bazel/bazel_test_suite.gni")

            # bazel_test_suite("commented_out") { tests = [ "//nope/..." ] }
            bazel_test_suite("bazel_tests") {
              tests = [ "//src/foo/..." ]
              exclude_tests = [
                # TODO(https://fxbug.dev/585649932): Run the Bazel twin.
                "//src/foo/twin:twin_test",
              ]
              tests += [ "//src/other:manual_test" ]
            }

            bazel_test_suite("pb_tests") {
              tests = [ "//src/pb/..." ]
              exclude_tests = [ "//src/pb/skip/..." ]
            }
            """
        )
        groups = pcl.parse_bazel_test_pattern_groups(gn, "src/BUILD.gn")
        self.assertEqual(
            [(g.name, g.line) for g in groups],
            [("bazel_tests", 4), ("pb_tests", 13)],
        )
        suite, pb = groups
        self.assertEqual(
            suite.tests, ("//src/foo/...", "//src/other:manual_test")
        )
        self.assertEqual(pb.exclude_tests, ("//src/pb/skip/...",))
        self.assertEqual(suite.gn_label, "//src:bazel_tests")

        self.assertEqual(
            pcl.bazel_test_selection(groups, "//src/foo/bar:t"), ([suite], [])
        )
        self.assertEqual(
            pcl.bazel_test_selection(groups, "//src/foo/twin:twin_test"),
            ([], [suite]),
        )
        # Recursive patterns skip "manual" tests, but labels include them.
        self.assertEqual(
            pcl.bazel_test_selection(groups, "//src/foo:t", manual=True),
            ([], []),
        )
        self.assertEqual(
            pcl.bazel_test_selection(
                groups, "//src/other:manual_test", manual=True
            ),
            ([suite], []),
        )
        self.assertEqual(
            pcl.bazel_test_selection(groups, "//src/pb/skip:t"), ([], [pb])
        )
        self.assertEqual(
            pcl.bazel_test_selection(groups, "//src/pb:t"), ([pb], [])
        )

    def test_nearest_bazel_test_suite_for_package(self):
        groups = pcl.parse_bazel_test_pattern_groups(
            'bazel_test_suite("a") { tests = [ "//src/x/..." ] }',
            "src/BUILD.gn",
        ) + pcl.parse_bazel_test_pattern_groups(
            'bazel_test_suite("b") { tests = [ "//src/foo/..." ] }',
            "src/foo/BUILD.gn",
        )
        self.assertEqual(
            pcl.nearest_bazel_test_suite_for_package(
                groups, "src/foo/bar"
            ).name,
            "b",
        )
        self.assertEqual(
            pcl.nearest_bazel_test_suite_for_package(groups, "src/baz").name,
            "a",
        )
        self.assertIsNone(
            pcl.nearest_bazel_test_suite_for_package(groups, "tools/x")
        )
        # A deeper suite that only lists a label doesn't beat the area suite
        # that covers the package.
        groups += pcl.parse_bazel_test_pattern_groups(
            'bazel_test_suite("c") { tests = [ "//src/foo/bar:only_test" ] }',
            "src/foo/bar/BUILD.gn",
        )
        self.assertEqual(
            pcl.nearest_bazel_test_suite_for_package(
                groups, "src/foo/bar/baz"
            ).name,
            "b",
        )

    def test_find_bazel_test_pattern_groups(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "init", "-q", tmpdir], check=True)
            os.makedirs(os.path.join(tmpdir, "src/foo"))
            with open(os.path.join(tmpdir, "src/foo/BUILD.gn"), "w") as f:
                f.write(
                    'bazel_test_suite("t") { tests = [ "//src/foo/..." ] }\n'
                )
            # Untracked files count too: a migration may add the area BUILD.gn.
            # fuchsia.git ignores /vendor/, so vendor/google is grepped as its
            # own repository.
            with open(os.path.join(tmpdir, ".gitignore"), "w") as f:
                f.write("/vendor/\n")
            vg = os.path.join(tmpdir, "vendor/google")
            os.makedirs(os.path.join(vg, "foo"))
            subprocess.run(["git", "init", "-q", vg], check=True)
            with open(os.path.join(vg, "foo/BUILD.gn"), "w") as f:
                f.write(
                    'bazel_test_suite("v") { tests = [ "//vendor/google/foo/..." ] }\n'
                )
            groups = pcl.find_bazel_test_pattern_groups(tmpdir)
            self.assertEqual(
                sorted(g.gn_label for g in groups),
                ["//src/foo:t", "//vendor/google/foo:v"],
            )

    def test_find_bazel_test_pattern_groups_force_tracked_ignored_dir(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "init", "-q", tmpdir], check=True)
            with open(os.path.join(tmpdir, ".gitignore"), "w") as f:
                f.write("/ignored_tree/*\n")
            tracked_dir = os.path.join(tmpdir, "ignored_tree/pkg")
            os.makedirs(tracked_dir)
            tracked_gn = os.path.join(tracked_dir, "BUILD.gn")
            with open(tracked_gn, "w") as f:
                f.write(
                    'bazel_test_suite("s") { tests = [ "//ignored_tree/pkg/..." ] }\n'
                )
            subprocess.run(
                ["git", "-C", tmpdir, "add", "-f", "ignored_tree/pkg/BUILD.gn"],
                check=True,
            )
            untracked_dir = os.path.join(tmpdir, "ignored_tree/untracked")
            os.makedirs(untracked_dir)
            with open(os.path.join(untracked_dir, "BUILD.gn"), "w") as f:
                f.write(
                    'bazel_test_suite("u") { tests = [ "//ignored_tree/untracked/..." ] }\n'
                )
            groups = pcl.find_bazel_test_pattern_groups(tmpdir)
            self.assertEqual(
                sorted(g.gn_label for g in groups),
                ["//ignored_tree/pkg:s"],
            )

    def test_rdeps_lib_force_tracked_file_in_ignored_dir(self) -> None:
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        find_rdeps_sh = os.path.abspath(
            os.path.join(checks_dir, "..", "tools", "find_rdeps.sh")
        )
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo: str, *args: str) -> None:
                subprocess.run(
                    ["git", "-C", repo, *args],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

            def write(rel: str, content: str) -> str:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)
                return path

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(".gitignore", "/ignored_tree/*\n/third_party/*\n")
            write("src/lib/foo/BUILD.gn", 'source_set("foo") {}\n')
            committed_gn = write(
                "ignored_tree/committed/BUILD.gn",
                'source_set("c") { deps = [ "//src/lib/foo" ] }\n',
            )
            git(tmpdir, "add", ".gitignore", "src/lib/foo/BUILD.gn")
            git(tmpdir, "add", "-f", "ignored_tree/committed/BUILD.gn")
            git(tmpdir, "commit", "-q", "-m", "init")

            # Staged (uncommitted) force-tracked file in an ignored directory.
            staged_gn = write(
                "ignored_tree/staged/BUILD.gn",
                'source_set("s") { deps = [ "//src/lib/foo" ] }\n',
            )
            git(tmpdir, "add", "-f", "ignored_tree/staged/BUILD.gn")

            # Untracked non-ignored file (must be found).
            untracked_gn = write(
                "src/untracked_caller/BUILD.gn",
                'source_set("u") { deps = [ "//src/lib/foo" ] }\n',
            )

            # Untracked ignored file (must stay excluded).
            write(
                "ignored_tree/untracked/BUILD.gn",
                'source_set("skip") { deps = [ "//src/lib/foo" ] }\n',
            )

            # Nested sub-repository with its own .gitignore and force-tracked file.
            sub_repo = os.path.join(tmpdir, "third_party/sub")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write("third_party/sub/.gitignore", "/ignored_sub/*\n")
            sub_tracked_gn = write(
                "third_party/sub/ignored_sub/pkg/BUILD.gn",
                'source_set("p") { deps = [ "//src/lib/foo" ] }\n',
            )
            write(
                "third_party/sub/ignored_sub/skip/BUILD.gn",
                'source_set("skip") { deps = [ "//src/lib/foo" ] }\n',
            )
            git(sub_repo, "add", ".gitignore")
            git(sub_repo, "add", "-f", "ignored_sub/pkg/BUILD.gn")
            git(sub_repo, "commit", "-q", "-m", "init sub")

            with mock.patch.object(rl.shutil, "which", return_value=None):
                hits = rl.grep_checkout_files(
                    tmpdir, ["-e", "//src/lib/foo"], ("*BUILD.gn",)
                )
            self.assertEqual(
                hits,
                {committed_gn, staged_gn, untracked_gn, sub_tracked_gn},
            )

            env = os.environ.copy()
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_GIT_ROOT"] = tmpdir
            proc = subprocess.run(
                [find_rdeps_sh, "src/lib/foo"],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            data = json.loads(proc.stdout)
            rdeps = set(data["true_rdep_packages"])
            self.assertTrue(
                {
                    "//ignored_tree/committed",
                    "//ignored_tree/staged",
                    "//src/untracked_caller",
                    "//third_party/sub/ignored_sub/pkg",
                }.issubset(rdeps),
                rdeps,
            )
            self.assertNotIn("//ignored_tree/untracked", rdeps)

    def test_build_only_scope_readme_test_name_updates(self) -> None:
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        scope_sh = os.path.join(checks_dir, "build_only_scope.sh")

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", tmpdir, *args],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

            def write(rel: str, content: str) -> None:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")
            write(
                "src/ffx/emu/BUILD.gn",
                'ffx_plugin("ffx_emu_input") {\n'
                "  args_with_unit_tests = true\n"
                "}\n",
            )
            write(
                "src/ffx/emu/README.md",
                "Run unit tests with `fx test ffx_emu_input_args_lib_test`.\n",
            )
            git("add", ".")
            git("commit", "-q", "-m", "base")

            write(
                "src/ffx/emu/BUILD.bazel",
                'load("//build/bazel/rules/rust:defs.bzl", "rustc_test")\n'
                'rustc_test(name = "ffx_emu_input_args_test", srcs = ["src/args.rs"])\n',
            )
            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": "src/ffx/emu",
                    "PLANTER_TARGET_DIRS": "src/ffx/emu",
                    "PLANTER_CHANGE_BASE": "HEAD",
                    "PLANTER_RESOLVED_CHANGE_BASE": "HEAD",
                }
            )

            # Stale retired implicit GN test name in README.md is flagged.
            stale_out = json.loads(
                subprocess.check_output([scope_sh], env=env, text=True)
            )
            stale_cats = [f["category"] for f in stale_out]
            self.assertIn("stale_readme_test_name", stale_cats, stale_out)

            # Replacing the retired test name with the migrated Bazel test name is allowed.
            write(
                "src/ffx/emu/README.md",
                "Run unit tests with `fx test ffx_emu_input_args_test`.\n",
            )
            ok_out = json.loads(
                subprocess.check_output([scope_sh], env=env, text=True)
            )
            self.assertEqual(
                [f for f in ok_out if f.get("severity") == "error"],
                [],
                ok_out,
            )

            # Unrelated prose edits in README.md are still rejected.
            write(
                "src/ffx/emu/README.md",
                "Run unit tests with `fx test ffx_emu_input_args_test`.\n"
                "Also added unrelated documentation prose.\n",
            )
            bad_out = json.loads(
                subprocess.check_output([scope_sh], env=env, text=True)
            )
            self.assertIn(
                "non_build_file_modified",
                [f["category"] for f in bad_out],
                bad_out,
            )

    def test_nested_repo_git_root_resolution_and_path_translation(self) -> None:
        with tempfile.TemporaryDirectory() as outer:
            real_ws = os.path.join(outer, "real_ws")
            link_ws = os.path.join(outer, "link_ws")
            os.makedirs(real_ws)
            os.symlink(real_ws, link_ws)

            def git(repo: str, *args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root: str, rel: str, content: str) -> None:
                path = os.path.join(root, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)

            # Initialize root workspace repo ignoring /vendor/.
            git(real_ws, "init", "-q")
            git(real_ws, "config", "user.email", "test-user")
            git(real_ws, "config", "user.name", "Test")
            write(real_ws, ".gitignore", "/vendor/\n")
            write(real_ws, "src/root_pkg/BUILD.gn", 'source_set("root") {}\n')
            write(real_ws, "build/config/shared.gni", 'shared_var = "ok"\n')
            git(real_ws, "add", ".")
            git(real_ws, "commit", "-q", "-m", "root base")

            # Initialize nested git repo at vendor/acme and nested jj repo at vendor/jjrepo.
            sub_repo = os.path.join(real_ws, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(sub_repo, "old_pkg/BUILD.gn", 'source_set("old") {}\n')
            write(sub_repo, "foo/defs.gni", 'local_var = "base"\n')
            write(sub_repo, "foo/BUILD.gn", 'source_set("demo") {}\n')
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            # Relocate old_pkg -> new_pkg inside the nested repo.
            git(sub_repo, "mv", "old_pkg", "new_pkg")
            git(sub_repo, "commit", "-q", "-m", "move old_pkg")

            jj_repo = os.path.join(real_ws, "vendor", "jjrepo")
            os.makedirs(os.path.join(jj_repo, ".jj"))
            os.makedirs(os.path.join(jj_repo, "pkg"))

            clean_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            with mock.patch.dict(os.environ, clean_env, clear=True):
                # Auto-detect nested .git from target_dirs (even through symlinked workdir
                # and nonexistent leaf paths).
                groot, pref = pcl.resolve_git_context(
                    link_ws, target_dirs=["vendor/acme/foo/nonexistent"]
                )
                self.assertEqual(
                    os.path.realpath(groot), os.path.realpath(sub_repo)
                )
                self.assertEqual(pref, "vendor/acme")

                # Auto-detect nested .jj repo from target_dirs.
                jj_root, jj_pref = pcl.resolve_git_context(
                    link_ws, target_dirs=["vendor/jjrepo/pkg"]
                )
                self.assertEqual(
                    os.path.realpath(jj_root), os.path.realpath(jj_repo)
                )
                self.assertEqual(jj_pref, "vendor/jjrepo")

                # Fall back to workdir for root-repo target or mixed repos.
                r_root, r_pref = pcl.resolve_git_context(
                    link_ws, target_dirs=["src/root_pkg"]
                )
                self.assertEqual(
                    os.path.realpath(r_root), os.path.realpath(real_ws)
                )
                self.assertEqual(r_pref, "")
                mix_root, mix_pref = pcl.resolve_git_context(
                    link_ws, target_dirs=["src/root_pkg", "vendor/acme/foo"]
                )
                self.assertEqual(
                    os.path.realpath(mix_root), os.path.realpath(real_ws)
                )
                self.assertEqual(mix_pref, "")

                # Path translation helpers.
                self.assertEqual(
                    pcl.to_workspace_path("foo/BUILD.bazel", "vendor/acme"),
                    "vendor/acme/foo/BUILD.bazel",
                )
                self.assertEqual(
                    pcl.to_repo_path(
                        "vendor/acme/foo/BUILD.bazel", "vendor/acme"
                    ),
                    "foo/BUILD.bazel",
                )
                self.assertEqual(
                    pcl.to_repo_path("vendor/acme", "vendor/acme"), ""
                )
                self.assertEqual(
                    pcl.to_repo_pathspec("vendor/acme", "vendor/acme"), "."
                )
                self.assertIsNone(
                    pcl.to_repo_path("src/root_pkg/BUILD.gn", "vendor/acme")
                )

                # Explicit PLANTER_GIT_ROOT overrides target_dirs (both relative & absolute).
                with mock.patch.dict(
                    os.environ,
                    {
                        "PLANTER_WORKDIR": link_ws,
                        "PLANTER_GIT_ROOT": "vendor/acme",
                        "PLANTER_TARGET_DIR": "src/root_pkg",
                    },
                ):
                    eg, ep = pcl.resolve_git_context(link_ws)
                    self.assertEqual(
                        os.path.realpath(eg), os.path.realpath(sub_repo)
                    )
                    self.assertEqual(ep, "vendor/acme")

                # Upstream relocation lookup runs in the nested repo and returns workspace path.
                self.assertEqual(
                    pcl.resolve_relocated_target_dir(
                        link_ws, "vendor/acme/old_pkg"
                    ),
                    "vendor/acme/new_pkg",
                )

                # Local task commit + uncommitted edits + changed_files in nested repo.
                write(
                    sub_repo,
                    "foo/BUILD.bazel",
                    'fx_cc_library(name = "demo")\n',
                )
                self.assertTrue(
                    pcl.has_uncommitted_worktree_edits(
                        link_ws, target_dirs=["vendor/acme/foo"]
                    )
                )
                self.assertEqual(
                    pcl.changed_files(
                        link_ws, "HEAD", target_dirs=["vendor/acme/foo"]
                    ),
                    ["vendor/acme/foo/BUILD.bazel"],
                )
                git(sub_repo, "add", "foo/BUILD.bazel")
                git(
                    sub_repo,
                    "commit",
                    "-q",
                    "-m",
                    "[bazel_migration] //"
                    + "vendor/acme/foo\n\nTAG: planter\n",
                )
                self.assertEqual(
                    pcl.resolve_change_base(
                        link_ws, "HEAD", target_dirs=["vendor/acme/foo"]
                    ),
                    "HEAD~1",
                )
                self.assertEqual(
                    pcl.changed_files(
                        link_ws, "HEAD", target_dirs=["vendor/acme/foo"]
                    ),
                    ["vendor/acme/foo/BUILD.bazel"],
                )

                # read_imported_gni_text reads in-subrepo .gni from base_rev and
                # root-repo .gni from disk.
                write(sub_repo, "foo/defs.gni", 'local_var = "edited"\n')
                sub_gni_txt, _ = pcl.read_imported_gni_text(
                    link_ws,
                    "vendor/acme/foo",
                    "defs.gni",
                    base_rev=sub_base,
                    prefer_base=True,
                )
                self.assertIn('local_var = "base"', sub_gni_txt)
                root_gni_txt, _ = pcl.read_imported_gni_text(
                    link_ws,
                    "vendor/acme/foo",
                    "//build/config/shared.gni",
                    base_rev=sub_base,
                    prefer_base=True,
                )
                self.assertIn('shared_var = "ok"', root_gni_txt)

    def test_nested_repo_shac_allowlist_and_build_only_scope(self) -> None:
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        scope_sh = os.path.join(checks_dir, "build_only_scope.sh")

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo: str, *args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root: str, rel: str, content: str) -> None:
                path = os.path.join(root, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            allow_repo_rel = "build/bazel/shac/allowlists/bazel_no_public_target_visibility.json"
            allow_ws_rel = f"vendor/acme/{allow_repo_rel}"
            write(
                sub_repo,
                allow_repo_rel,
                json.dumps(
                    {
                        "entries": [
                            {
                                "path": "foo/other/BUILD.bazel",
                                "bug": "https://fxbug.dev/570203009",
                            },
                            {
                                "path": "foo/demo/BUILD.bazel",
                                "targets": ["keep_me", "drop_me"],
                                "bug": "https://fxbug.dev/570203009",
                            },
                        ]
                    },
                    indent=4,
                )
                + "\n",
            )
            write(
                sub_repo,
                "foo/demo/BUILD.bazel",
                'fx_cc_library(name = "keep_me")\n',
            )
            write(sub_repo, "foo/demo/BUILD.gn", 'source_set("keep_me") {}\n')
            write(sub_repo, "foo/demo/lib.cc", "int f() { return 0; }\n")
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")

            # Removing a stale in-scope target in vendor/acme allowlist passes.
            write(
                sub_repo,
                allow_repo_rel,
                json.dumps(
                    {
                        "entries": [
                            {
                                "path": "foo/other/BUILD.bazel",
                                "bug": "https://fxbug.dev/570203009",
                            },
                            {
                                "path": "foo/demo/BUILD.bazel",
                                "targets": ["keep_me"],
                                "bug": "https://fxbug.dev/570203009",
                            },
                        ]
                    },
                    indent=4,
                )
                + "\n",
            )
            write(
                sub_repo,
                "foo/demo/BUILD.bazel",
                'fx_cc_library(name = "keep_me", visibility = ["//visibility:private"])\n',
            )
            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/foo/demo",
                PLANTER_CHANGE_BASE="HEAD",
            )
            out_ok = json.loads(
                subprocess.check_output(["bash", scope_sh], env=env, text=True)
            )
            self.assertEqual(
                [f for f in out_ok if f["severity"].upper() != "INFO"],
                [],
                out_ok,
            )
            self.assertTrue(
                any(
                    f["category"] == "allowed_shac_bazel_lint_allowlist_cleanup"
                    and f["file"] == allow_ws_rel
                    for f in out_ok
                ),
                out_ok,
            )

            # Removing an out-of-scope entry in vendor/acme allowlist fails.
            write(
                sub_repo,
                allow_repo_rel,
                json.dumps({"entries": []}, indent=4) + "\n",
            )
            out_bad = json.loads(
                subprocess.check_output(["bash", scope_sh], env=env, text=True)
            )
            self.assertTrue(
                any(
                    f["category"] == "non_build_file_modified"
                    and f["file"] == allow_ws_rel
                    for f in out_bad
                ),
                out_bad,
            )

            # Non-build source edit in nested repo reports workspace-relative path.
            git(sub_repo, "checkout", "--", allow_repo_rel)
            write(sub_repo, "foo/demo/lib.cc", "int f() { return 1; }\n")
            out_src = json.loads(
                subprocess.check_output(["bash", scope_sh], env=env, text=True)
            )
            self.assertTrue(
                any(
                    f["category"] == "non_build_file_modified"
                    and f["file"] == "vendor/acme/foo/demo/lib.cc"
                    for f in out_src
                ),
                out_src,
            )

            # Unfinished git operation in nested repo's .git dir is detected.
            sub_git_dir = git(sub_repo, "rev-parse", "--absolute-git-dir")
            merge_head = os.path.join(sub_git_dir, "MERGE_HEAD")
            with open(merge_head, "w", encoding="utf-8") as fh:
                fh.write(git(sub_repo, "rev-parse", "HEAD") + "\n")
            out_merge = json.loads(
                subprocess.check_output(["bash", scope_sh], env=env, text=True)
            )
            self.assertTrue(
                any(
                    f["category"] == "unfinished_git_operation"
                    for f in out_merge
                ),
                out_merge,
            )

    def test_nested_repo_bazel_shac_lint_and_cc_header_deps(self) -> None:
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        shac_lint_sh = os.path.join(checks_dir, "bazel_shac_lint.sh")
        cc_hdr_sh = os.path.join(
            checks_dir, "cc_header_deps_and_annotations.sh"
        )

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo: str, *args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root: str, rel: str, content: str) -> None:
                path = os.path.join(root, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            # Stub scripts/shac/bazel_lint/{framework.py,checks/__init__.py,main.py}
            # that validates CLI args (--root, --fuchsia-dir, --subrepo-prefix).
            write(
                tmpdir,
                "scripts/shac/bazel_lint/framework.py",
                'REGISTRY = {"fake_rule": object()}\n',
            )
            write(tmpdir, "scripts/shac/bazel_lint/checks/__init__.py", "")
            write(
                tmpdir,
                "scripts/shac/bazel_lint/main.py",
                (
                    "import argparse, json, sys\n"
                    "p = argparse.ArgumentParser()\n"
                    "p.add_argument('--check', required=True)\n"
                    "p.add_argument('--root', required=True)\n"
                    "p.add_argument('--fuchsia-dir', required=True)\n"
                    "p.add_argument('--subrepo-prefix', required=True)\n"
                    "p.add_argument('--json', action='store_true')\n"
                    "p.add_argument('files', nargs='*')\n"
                    "a = p.parse_args()\n"
                    "out = []\n"
                    "for f in a.files:\n"
                    "    out.append({\n"
                    "        'filepath': f,\n"
                    "        'line': 1,\n"
                    "        'level': 'warning',\n"
                    "        'message': f'root={a.root} fdir={a.fuchsia_dir} pref={a.subrepo_prefix}',\n"
                    "    })\n"
                    "    out.append({\n"
                    "        'filepath': f,\n"
                    "        'line': 2,\n"
                    "        'level': 'error',\n"
                    "        'message': f'changed line root={a.root} pref={a.subrepo_prefix}',\n"
                    "    })\n"
                    "print(json.dumps(out))\n"
                    "sys.exit(42 if out else 0)\n"
                ),
            )
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(sub_repo, "shac.textproto", 'ignore: "ignored_dir"\n')
            write(
                sub_repo,
                "foo/BUILD.bazel",
                (
                    'package(default_applicable_licenses = ["//:license"])\n'
                    "x = 1\n"
                    '# @bazel2gn:raw_attribute:configs = [ "//src:old" ]\n'
                    'fx_cc_library(name = "existing", srcs = ["a.cc"])\n'
                ),
            )
            write(sub_repo, "foo/BUILD.gn", 'source_set("existing") {}\n')
            write(sub_repo, "foo/a.cc", "int a() { return 0; }\n")
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            # Add an ignored file and edit line 2 + add an undocumented directive.
            write(
                sub_repo,
                "ignored_dir/BUILD.bazel",
                'fx_cc_library(name = "skip_me")\n',
            )
            write(
                sub_repo,
                "foo/BUILD.bazel",
                (
                    'package(default_applicable_licenses = ["//:license"])\n'
                    "x = 2\n"
                    '# @bazel2gn:raw_attribute:configs = [ "//src:old" ]\n'
                    'fx_cc_library(name = "existing", srcs = ["a.cc"])\n'
                    '# @bazel2gn:raw_attribute:configs = [ "//src:new" ]\n'
                    'fx_cc_library(name = "added", srcs = ["a.cc"])\n'
                ),
            )
            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/foo",
                PLANTER_CHANGE_BASE=sub_base,
            )

            # Verify bazel_shac_lint.sh respects vendor/acme/shac.textproto ignore,
            # passes --root/--fuchsia-dir/--subrepo-prefix, downgrades unchanged line 1,
            # and reports workspace-relative file paths.
            lint_out = json.loads(
                subprocess.check_output(
                    ["bash", shac_lint_sh], env=env, text=True
                )
            )
            self.assertEqual(len(lint_out), 2, lint_out)
            self.assertEqual(
                {f["file"] for f in lint_out},
                {"vendor/acme/foo/BUILD.bazel"},
                lint_out,
            )
            by_line = {f["line"]: f for f in lint_out}
            self.assertEqual(by_line[1]["severity"], "info", lint_out)
            self.assertEqual(by_line[2]["severity"], "error", lint_out)
            self.assertIn(
                f"root={os.path.realpath(sub_repo)}",
                by_line[1]["message"],
            )
            self.assertIn("pref=vendor/acme", by_line[1]["message"])

            # Verify cc_header_deps_and_annotations.sh flags only the newly added
            # undocumented directive (not the pre-existing one at sub_base), and also
            # discovers target_dirs via PLANTER_GIT_ROOT when PLANTER_TARGET_DIR is unset.
            cc_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_GIT_ROOT=sub_repo,
                PLANTER_CHANGE_BASE=sub_base,
            )
            cc_out = json.loads(
                subprocess.check_output(
                    ["bash", cc_hdr_sh], env=cc_env, text=True
                )
            )
            undoc = [
                f
                for f in cc_out
                if f["category"] == "undocumented_bazel2gn_directive"
            ]
            self.assertEqual(len(undoc), 1, cc_out)
            self.assertEqual(undoc[0]["file"], "vendor/acme/foo/BUILD.bazel")
            self.assertEqual(undoc[0]["line"], 5)

    def test_bazel_shac_lint_subrepo_enforcement_alignment(self) -> None:
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        shac_lint_sh = os.path.join(checks_dir, "bazel_shac_lint.sh")

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo: str, *args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root: str, rel: str, content: str) -> None:
                path = os.path.join(root, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            write(
                tmpdir,
                "scripts/shac/bazel.star",
                (
                    '_ENFORCEMENT_ALL = "all"\n'
                    '_ENFORCEMENT_UNCHANGED_LINES_WARNING_ONLY = "unchanged_lines_warning_only"\n'
                    "_r1 = _make_bazel_lint_check(\n"
                    '    "subrepo_only_warn",\n'
                    '    applies_to_globs = ["BUILD.bazel"],\n'
                    "    subrepo_enforcement = _ENFORCEMENT_UNCHANGED_LINES_WARNING_ONLY,\n"
                    ")\n"
                    "_r2 = _make_bazel_lint_check(\n"
                    '    "global_warn_subrepo_all",\n'
                    '    applies_to_globs = ["BUILD.bazel"],\n'
                    "    enforcement = _ENFORCEMENT_UNCHANGED_LINES_WARNING_ONLY,\n"
                    "    subrepo_enforcement = _ENFORCEMENT_ALL,\n"
                    ")\n"
                    "_r3 = _make_bazel_lint_check(\n"
                    '    "global_warn",\n'
                    '    applies_to_globs = ["BUILD.bazel"],\n'
                    '    enforcement = "unchanged_lines_warning_only",\n'
                    ")\n"
                ),
            )
            write(
                tmpdir,
                "scripts/shac/bazel_lint/framework.py",
                (
                    "REGISTRY = {\n"
                    '    "subrepo_only_warn": object(),\n'
                    '    "global_warn_subrepo_all": object(),\n'
                    '    "global_warn": object(),\n'
                    "}\n"
                ),
            )
            write(tmpdir, "scripts/shac/bazel_lint/checks/__init__.py", "")
            write(
                tmpdir,
                "scripts/shac/bazel_lint/main.py",
                (
                    "import argparse, json, sys\n"
                    "p = argparse.ArgumentParser()\n"
                    "p.add_argument('--check', required=True)\n"
                    "p.add_argument('--root', required=True)\n"
                    "p.add_argument('--fuchsia-dir', required=True)\n"
                    "p.add_argument('--subrepo-prefix', required=True)\n"
                    "p.add_argument('--json', action='store_true')\n"
                    "p.add_argument('files', nargs='*')\n"
                    "a = p.parse_args()\n"
                    "out = []\n"
                    "for f in a.files:\n"
                    "    out.append({'filepath': f, 'line': 1, 'level': 'error', 'message': 'unchanged'})\n"
                    "    out.append({'filepath': f, 'line': 2, 'level': 'error', 'message': 'changed'})\n"
                    "print(json.dumps(out))\n"
                    "sys.exit(42 if out else 0)\n"
                ),
            )
            write(tmpdir, "src/foo/BUILD.bazel", "x = 1\ny = 1\n")
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")
            root_base = git(tmpdir, "rev-parse", "HEAD")

            # Edit only line 2 at workspace root.
            write(tmpdir, "src/foo/BUILD.bazel", "x = 1\ny = 2\n")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(sub_repo, "bar/BUILD.bazel", "x = 1\ny = 1\n")
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            # Edit only line 2 in nested sub-repository.
            write(sub_repo, "bar/BUILD.bazel", "x = 1\ny = 2\n")

            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }

            # Workspace root (repo_prefix == ""): subrepo_enforcement is ignored,
            # so subrepo_only_warn keeps unchanged line 1 as error while
            # global_warn and global_warn_subrepo_all downgrade line 1 to info.
            root_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="src/foo",
                PLANTER_CHANGE_BASE=root_base,
            )
            root_out = json.loads(
                subprocess.check_output(
                    ["bash", shac_lint_sh], env=root_env, text=True
                )
            )
            root_sev = {
                (f["category"], f["line"]): f["severity"] for f in root_out
            }
            self.assertEqual(
                root_sev,
                {
                    ("subrepo_only_warn", 1): "error",
                    ("subrepo_only_warn", 2): "error",
                    ("global_warn_subrepo_all", 1): "info",
                    ("global_warn_subrepo_all", 2): "error",
                    ("global_warn", 1): "info",
                    ("global_warn", 2): "error",
                },
                root_out,
            )

            # Nested sub-repository (repo_prefix == "vendor/acme"):
            # subrepo_enforcement overrides enforcement, so subrepo_only_warn
            # and global_warn downgrade unchanged line 1 to info while
            # global_warn_subrepo_all keeps line 1 as error.
            sub_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/bar",
                PLANTER_CHANGE_BASE=sub_base,
            )
            sub_out = json.loads(
                subprocess.check_output(
                    ["bash", shac_lint_sh], env=sub_env, text=True
                )
            )
            sub_sev = {
                (f["category"], f["line"]): f["severity"] for f in sub_out
            }
            self.assertEqual(
                sub_sev,
                {
                    ("subrepo_only_warn", 1): "info",
                    ("subrepo_only_warn", 2): "error",
                    ("global_warn_subrepo_all", 1): "error",
                    ("global_warn_subrepo_all", 2): "error",
                    ("global_warn", 1): "info",
                    ("global_warn", 2): "error",
                },
                sub_out,
            )

    def test_rdeps_lib_vendor_visibility_for_public_vs_nested_vg(self) -> None:
        vg = rl.VG_ROOT
        vg_lib = f"{vg}/lib/my_lib"
        vg_app = f"{vg}/bin/app"
        vg_cast = f"{vg}/bin/cast"
        vg_cast_tests = f"{vg}/bin/cast/tests"
        vg_bin = f"{vg}/bin"

        # Public fuchsia.git target still collapses VG callers to VG_SUBPKGS.
        self.assertEqual(
            rl.recommend_narrow_visibility(
                [vg_app, "src/sys/foo"], "src/lib/my_lib"
            ),
            ["//src/sys/foo:__pkg__", rl.VG_SUBPKGS],
        )
        self.assertEqual(
            rl.recommend_area_rollup_visibility(
                [vg_app, f"{vg}/sub/drv", "src/sys/a", "src/sys/b"],
                "src/lib/my_lib",
            ),
            ["//src/sys:__subpackages__", rl.VG_SUBPKGS],
        )
        self.assertEqual(rl.sanitize_rdep_pkg(vg_app, "src/lib/my_lib"), vg)

        # Nested VG target gets narrow package/subsystem visibility, never VG_SUBPKGS.
        self.assertEqual(
            rl.recommend_narrow_visibility([vg_app], vg_lib),
            [f"//{vg_app}:__pkg__"],
        )
        self.assertEqual(
            rl.recommend_narrow_visibility([vg_bin, vg_app], vg_lib),
            [f"//{vg_app}:__pkg__", f"//{vg_bin}:__pkg__"],
        )
        self.assertEqual(
            rl.recommend_narrow_visibility([vg_cast, vg_cast_tests], vg_lib),
            [f"//{vg_cast}:__subpackages__"],
        )
        self.assertEqual(
            rl.recommend_narrow_visibility([vg, vg_app], vg_lib),
            [f"//{vg_app}:__pkg__", f"//{vg}:__pkg__"],
        )
        self.assertEqual(rl.sanitize_rdep_pkg(vg_app, vg_lib), vg_app)

        # When a primary vendor target also has other-vendor callers, narrow
        # vendor entries are pruned against //vendor:__subpackages__.
        other_vendor_caller = "vendor/acme/bar"
        self.assertEqual(
            rl.recommend_narrow_visibility(
                [vg_app, other_vendor_caller, "src/sys/foo"], vg_lib
            ),
            ["//src/sys/foo:__pkg__", rl.VENDOR_SUBPKGS],
        )
        self.assertEqual(
            rl.recommend_area_rollup_visibility(
                [
                    vg_app,
                    f"{vg}/sub_a/p1",
                    other_vendor_caller,
                    "src/sys/a",
                    "src/sys/b",
                ],
                vg_lib,
            ),
            ["//src/sys:__subpackages__", rl.VENDOR_SUBPKGS],
        )

        # >5 callers inside VG: bucket by _min_subpkg_depth (depth 4), roll up
        # 4 callers in one depth-4 subsystem + 1 sibling, without collapsing
        # depth-3 vendor areas.
        audio_callers = [f"{vg}/sub/audio/a{i}" for i in range(4)]
        self.assertEqual(
            rl.recommend_narrow_visibility(
                audio_callers + [f"{vg}/sub/camera", f"{vg}/other/x"], vg_lib
            ),
            [
                f"//{vg}/other/x:__pkg__",
                f"//{vg}/sub/audio:__subpackages__",
                f"//{vg}/sub/camera:__pkg__",
            ],
        )
        # 4 callers across 4 distinct depth-4 packages in one depth-3 area
        # must NOT collapse to a depth-3 area wildcard.
        wide_area_callers = [f"{vg}/sub/p{i}" for i in range(4)] + [
            f"{vg}/other/q0",
            f"{vg}/other/q1",
        ]
        self.assertEqual(
            rl.recommend_narrow_visibility(wide_area_callers, vg_lib),
            sorted(f"//{p}:__pkg__" for p in wide_area_callers),
        )
        # 3 callers sharing a depth-5 LCA (min_depth + 1) roll up to depth 5.
        dsp_callers = [f"{vg}/sub/audio/dsp/c{i}" for i in range(3)]
        self.assertEqual(
            rl.recommend_narrow_visibility(
                dsp_callers
                + [f"{vg}/other/q0", f"{vg}/other/q1", f"{vg}/other/q2"],
                vg_lib,
            ),
            [
                f"//{vg}/other/q0:__pkg__",
                f"//{vg}/other/q1:__pkg__",
                f"//{vg}/other/q2:__pkg__",
                f"//{vg}/sub/audio/dsp:__subpackages__",
            ],
        )

        # Area rollup inside VG uses subsystem subtrees, never VG_SUBPKGS.
        many_vg = [f"{vg}/sub_a/p{i}" for i in range(5)] + [
            f"{vg}/sub_b/q{i}" for i in range(5)
        ]
        self.assertEqual(
            rl.get_distinct_areas(many_vg, vg_lib),
            [f"{vg}/sub_a", f"{vg}/sub_b"],
        )
        self.assertEqual(
            rl.recommend_area_rollup_visibility(many_vg + [vg], vg_lib),
            [
                f"//{vg}/sub_a:__subpackages__",
                f"//{vg}/sub_b:__subpackages__",
                f"//{vg}:__pkg__",
            ],
        )

        # Preserved GN visibility: public collapses VG scopes; nested VG preserves
        # narrow subsystem scopes, rejects repo-wide VG/VENDOR_ROOT and cross-area
        # depth-3 wildcards, and prunes vendor entries covered by VENDOR_SUBPKGS.
        with tempfile.TemporaryDirectory() as tmpdir:
            for d in (vg_app, f"{vg}/lib", vg_bin):
                os.makedirs(os.path.join(tmpdir, d), exist_ok=True)
            with open(
                os.path.join(tmpdir, vg_app, "BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as fh:
                fh.write("# empty\n")

            self.assertEqual(
                rl.get_preserved_gn_visibility(
                    tmpdir,
                    "my_lib",
                    [vg_app],
                    "src/lib/my_lib",
                    {"my_lib": [(vg_app, "subpackages")]},
                ),
                [rl.VG_SUBPKGS],
            )
            self.assertEqual(
                rl.get_preserved_gn_visibility(
                    tmpdir,
                    "my_lib",
                    [vg_app],
                    vg_lib,
                    {"my_lib": [(vg_app, "subpackages")]},
                ),
                [f"//{vg_app}:__subpackages__"],
            )
            self.assertEqual(
                rl.get_preserved_gn_visibility(
                    tmpdir,
                    "my_lib",
                    [vg_app],
                    vg_lib,
                    {"my_lib": [(vg_app, "pkg")]},
                ),
                [f"//{vg_app}:__pkg__"],
            )
            self.assertIsNone(
                rl.get_preserved_gn_visibility(
                    tmpdir,
                    "my_lib",
                    [vg_app],
                    vg_lib,
                    {"my_lib": [(vg, "subpackages")]},
                )
            )
            # VENDOR_ROOT subpackages inside VG returns None even with other-vendor rdeps.
            self.assertIsNone(
                rl.get_preserved_gn_visibility(
                    tmpdir,
                    "my_lib",
                    [vg_app, other_vendor_caller],
                    vg_lib,
                    {"my_lib": [(rl.VENDOR_ROOT, "subpackages")]},
                )
            )
            # Cross-area depth-3 primary vendor scope returns None; same-area is preserved.
            self.assertIsNone(
                rl.get_preserved_gn_visibility(
                    tmpdir,
                    "my_lib",
                    [vg_app],
                    vg_lib,
                    {"my_lib": [(vg_bin, "subpackages")]},
                )
            )
            self.assertEqual(
                rl.get_preserved_gn_visibility(
                    tmpdir,
                    "my_lib",
                    [f"{vg}/lib/consumer"],
                    vg_lib,
                    {"my_lib": [(f"{vg}/lib", "subpackages")]},
                ),
                [f"//{vg}/lib:__subpackages__"],
            )
            # Uncovered other-vendor caller adds VENDOR_SUBPKGS and prunes covered VG entry.
            self.assertEqual(
                rl.get_preserved_gn_visibility(
                    tmpdir,
                    "my_lib",
                    [vg_app, other_vendor_caller],
                    vg_lib,
                    {"my_lib": [(vg_app, "pkg")]},
                ),
                [rl.VENDOR_SUBPKGS],
            )

    def test_visibility_audit_nested_vg_repo(self) -> None:
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        vis_audit_sh = os.path.join(checks_dir, "visibility_audit.sh")
        vg = rl.VG_ROOT

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo: str, *args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root: str, rel: str, content: str) -> None:
                path = os.path.join(root, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, vg)
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(
                sub_repo,
                "lib/foo/BUILD.gn",
                'source_set("foo") {\n'
                f'  visibility = [ "//{vg}/bin/app:*" ]\n'
                '  sources = [ "foo.cc" ]\n'
                "}\n",
            )
            write(
                sub_repo,
                "bin/app/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_binary")\n'
                "cc_binary(\n"
                '    name = "app",\n'
                '    srcs = ["main.cc"],\n'
                f'    deps = ["//{vg}/lib/foo:foo"],\n'
                ")\n",
            )
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")

            # Verify rdeps_lib GN scope lookup works via nested git root.
            gn_scopes = rl.get_orig_gn_visibility_scopes(
                tmpdir, f"{vg}/lib/foo", change_base="HEAD"
            )
            self.assertEqual(gn_scopes.get("foo"), [(f"{vg}/bin/app", "pkg")])

            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR=f"{vg}/lib/foo",
                PLANTER_CHANGE_BASE="HEAD",
                PLANTER_SKIP_DIFF_COVERAGE="1",
            )

            # 1. Repo-wide VG_SUBPKGS inside VG is flagged as overbroad.
            write(
                sub_repo,
                "lib/foo/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "cc_library(\n"
                '    name = "foo",\n'
                '    srcs = ["foo.cc"],\n'
                f'    visibility = ["{rl.VG_SUBPKGS}"],\n'
                ")\n",
            )
            broad_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=env, text=True
                )
            )
            broad_hits = [
                f
                for f in broad_out
                if f["category"] == "overbroad_top_level_subpackages_visibility"
            ]
            self.assertEqual(len(broad_hits), 1, broad_out)
            self.assertIn(
                f"//{vg}/bin/app:__pkg__", broad_hits[0]["remediation"]
            )

            # 2. Narrow VG package visibility passes cleanly.
            write(
                sub_repo,
                "lib/foo/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "cc_library(\n"
                '    name = "foo",\n'
                '    srcs = ["foo.cc"],\n'
                f'    visibility = ["//{vg}/bin/app:__pkg__"],\n'
                ")\n",
            )
            narrow_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=env, text=True
                )
            )
            self.assertEqual(
                [f for f in narrow_out if f.get("severity") == "error"],
                [],
                narrow_out,
            )

            # 3. False-positive VG package visibility is flagged.
            write(
                sub_repo,
                "lib/foo/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "cc_library(\n"
                '    name = "foo",\n'
                '    srcs = ["foo.cc"],\n'
                "    visibility = [\n"
                f'        "//{vg}/bin/app:__pkg__",\n'
                f'        "//{vg}/bin/unused:__pkg__",\n'
                "    ],\n"
                ")\n",
            )
            fp_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=env, text=True
                )
            )
            fp_hits = [
                f
                for f in fp_out
                if f["category"] == "false_positive_rdep_visibility"
            ]
            self.assertEqual(len(fp_hits), 1, fp_out)
            self.assertIn(f"//{vg}/bin/unused:__pkg__", fp_hits[0]["message"])

            # 4. find_rdeps.sh passes target_pkg to sanitize_rdep_pkg so primary
            # vendor caller lists stay narrow instead of collapsing to //vg.
            find_rdeps_sh = os.path.join(
                checks_dir, "..", "tools", "find_rdeps.sh"
            )
            write(
                sub_repo,
                "bin/vis_only/visibility.gni",
                f'my_visibility = [ "//{vg}/lib/foo:foo" ]\n',
            )
            rdeps_out = json.loads(
                subprocess.check_output(
                    ["bash", find_rdeps_sh, f"{vg}/lib/foo"],
                    env=env,
                    text=True,
                )
            )
            self.assertEqual(
                rdeps_out["true_rdep_packages"], [f"//{vg}/bin/app"]
            )
            self.assertEqual(
                rdeps_out["per_target_rdeps"].get("foo"), [f"//{vg}/bin/app"]
            )
            self.assertEqual(
                rdeps_out["excluded_visibility_allowlist_packages"],
                [f"//{vg}/bin/vis_only"],
            )

            # 5. Depth-3 cross-area wildcard //vg/bin:__subpackages__ from
            # //vg/lib/foo is flagged as overbroad_subpackages_visibility.
            write(
                sub_repo,
                "bin/other/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_binary")\n'
                "cc_binary(\n"
                '    name = "other",\n'
                '    srcs = ["other.cc"],\n'
                f'    deps = ["//{vg}/lib/foo:foo"],\n'
                ")\n",
            )
            write(
                sub_repo,
                "lib/foo/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "cc_library(\n"
                '    name = "foo",\n'
                '    srcs = ["foo.cc"],\n'
                f'    visibility = ["//{vg}/bin:__subpackages__"],\n'
                ")\n",
            )
            cross_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=env, text=True
                )
            )
            cross_hits = [
                f
                for f in cross_out
                if f["category"] == "overbroad_subpackages_visibility"
            ]
            self.assertEqual(len(cross_hits), 1, cross_out)
            self.assertIn(
                f"//{vg}/bin:__subpackages__", cross_hits[0]["message"]
            )

            # 6. 3 callers across 3 VG areas (allow_broad_rollup=True) must
            # STILL reject VG_SUBPKGS on a normal target; testonly target
            # (allow_broad_test_vis=True) accepts VG_SUBPKGS but rejects
            # VENDOR_SUBPKGS when no other-vendor callers exist (suggesting VG_SUBPKGS).
            for sub_pkg in ("sub_a/p1", "sub_b/p2"):
                write(
                    sub_repo,
                    f"{sub_pkg}/BUILD.bazel",
                    'load("@rules_cc//cc:defs.bzl", "cc_binary")\n'
                    "cc_binary(\n"
                    '    name = "app",\n'
                    '    srcs = ["main.cc"],\n'
                    f'    deps = ["//{vg}/lib/foo:foo"],\n'
                    ")\n",
                )
            write(
                sub_repo,
                "lib/foo/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "cc_library(\n"
                '    name = "foo",\n'
                '    srcs = ["foo.cc"],\n'
                f'    visibility = ["{rl.VG_SUBPKGS}"],\n'
                ")\n",
            )
            three_area_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=env, text=True
                )
            )
            self.assertEqual(
                len(
                    [
                        f
                        for f in three_area_out
                        if f["category"]
                        == "overbroad_top_level_subpackages_visibility"
                    ]
                ),
                1,
                three_area_out,
            )

            # testonly=True (allow_broad_test_vis=True) + VENDOR_SUBPKGS without
            # other-vendor callers flags VENDOR_SUBPKGS and suggests [VG_SUBPKGS].
            write(
                sub_repo,
                "lib/foo/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "cc_library(\n"
                '    name = "foo",\n'
                '    srcs = ["foo.cc"],\n'
                "    testonly = True,\n"
                f'    visibility = ["{rl.VENDOR_SUBPKGS}"],\n'
                ")\n",
            )
            vendor_test_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=env, text=True
                )
            )
            vendor_test_hits = [
                f
                for f in vendor_test_out
                if f["category"] == "overbroad_top_level_subpackages_visibility"
            ]
            self.assertEqual(len(vendor_test_hits), 1, vendor_test_out)
            self.assertIn(
                json.dumps([rl.VG_SUBPKGS]), vendor_test_hits[0]["remediation"]
            )

            # Same testonly target with VG_SUBPKGS is allowed.
            write(
                sub_repo,
                "lib/foo/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "cc_library(\n"
                '    name = "foo",\n'
                '    srcs = ["foo.cc"],\n'
                "    testonly = True,\n"
                f'    visibility = ["{rl.VG_SUBPKGS}"],\n'
                ")\n",
            )
            vg_test_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=env, text=True
                )
            )
            self.assertEqual(
                [
                    f
                    for f in vg_test_out
                    if f["category"]
                    == "overbroad_top_level_subpackages_visibility"
                ],
                [],
                vg_test_out,
            )

            # 7. IFTTT paired GN block inside nested git repo is detected via
            # nested git root + pcl.to_repo_path.
            write(
                sub_repo,
                "lib/ifttt/BUILD.gn",
                "# LINT.IfChange(foo_ifttt)\n"
                'source_set("ifttt") {\n'
                '  sources = [ "a.cc" ]\n'
                "}\n"
                "# LINT.ThenChange(BUILD.bazel:foo_ifttt)\n",
            )
            write(
                sub_repo,
                "lib/ifttt/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "# LINT.IfChange(foo_ifttt)\n"
                "cc_library(\n"
                '    name = "ifttt",\n'
                '    srcs = ["a.cc"],\n'
                ")\n"
                "# LINT.ThenChange(BUILD.gn:foo_ifttt)\n",
            )
            git(sub_repo, "add", "lib/ifttt")
            git(sub_repo, "commit", "-q", "-m", "add ifttt pair")
            write(
                sub_repo,
                "lib/ifttt/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "# LINT.IfChange(foo_ifttt)\n"
                "cc_library(\n"
                '    name = "ifttt",\n'
                '    srcs = ["a.cc", "b.cc"],\n'
                ")\n"
                "# LINT.ThenChange(BUILD.gn:foo_ifttt)\n",
            )
            ifttt_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR=f"{vg}/lib/ifttt",
                PLANTER_CHANGE_BASE="HEAD",
                PLANTER_SKIP_DIFF_COVERAGE="1",
            )
            ifttt_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=ifttt_env, text=True
                )
            )
            ifttt_hits = [
                f for f in ifttt_out if "ifttt" in f.get("category", "")
            ]
            self.assertEqual(len(ifttt_hits), 1, ifttt_out)

            # 8. Target in another vendor repo is audited rather than skipped
            # by both confidentiality_check and visibility_audit.
            acme_root = f"{rl.VENDOR_ROOT}/acme"
            other_repo = os.path.join(tmpdir, rl.VENDOR_ROOT, "acme")
            os.makedirs(other_repo)
            git(other_repo, "init", "-q")
            git(other_repo, "config", "user.email", "test-user")
            git(other_repo, "config", "user.name", "Test")
            write(other_repo, "lib/bar/BUILD.gn", 'source_set("bar") {}\n')
            git(other_repo, "add", ".")
            git(other_repo, "commit", "-q", "-m", "acme base")
            write(
                other_repo,
                "lib/bar/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "cc_library(\n"
                '    name = "bar",\n'
                '    srcs = ["bar.cc"],\n'
                f'    visibility = ["//{acme_root}/bin/unused:__pkg__"],\n'
                ")\n",
            )
            acme_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR=f"{acme_root}/lib/bar",
                PLANTER_CHANGE_BASE="HEAD",
                PLANTER_SKIP_DIFF_COVERAGE="1",
            )
            acme_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=acme_env, text=True
                )
            )
            acme_fp = [
                f
                for f in acme_out
                if f["category"] == "false_positive_rdep_visibility"
            ]
            self.assertEqual(len(acme_fp), 1, acme_out)
            self.assertIn(
                f"//{acme_root}/bin/unused:__pkg__", acme_fp[0]["message"]
            )

            # 9. discover_cml_shard_rdeps uses rl.grep_checkout_files to find
            # .cml callers across nested vendor sub-repositories.
            write(
                sub_repo,
                "bin/app/app.cml",
                '{\n    include: [ "//src/lib/shard/foo.shard.cml" ],\n}\n',
            )
            write(
                tmpdir,
                "src/lib/shard/BUILD.bazel",
                'load("//build/bazel/rules/components:cml_shard.bzl", "cml_shard")\n'
                "cml_shard(\n"
                '    name = "foo.shard",\n'
                '    shard = "foo.shard.cml",\n'
                f'    visibility = ["{rl.VG_SUBPKGS}"],\n'
                ")\n",
            )
            shard_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="src/lib/shard",
                PLANTER_CHANGE_BASE="HEAD",
                PLANTER_SKIP_DIFF_COVERAGE="1",
            )
            shard_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=shard_env, text=True
                )
            )
            self.assertEqual(
                [
                    f
                    for f in shard_out
                    if f["category"] == "false_positive_rdep_visibility"
                ],
                [],
                shard_out,
            )

            # 10. Macro-injected rdeps (has_macro_injected_rdeps=True) exempt
            # repo-wide VG_SUBPKGS inside VG from false errors.
            write(
                tmpdir,
                "build/macros/inject.bzl",
                f'_INJECTED_DEP = "//{vg}/lib/macro_lib:macro_lib"\n',
            )
            write(
                sub_repo,
                "lib/macro_lib/BUILD.bazel",
                'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                "cc_library(\n"
                '    name = "macro_lib",\n'
                '    srcs = ["macro_lib.cc"],\n'
                f'    visibility = ["{rl.VG_SUBPKGS}"],\n'
                ")\n",
            )
            macro_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR=f"{vg}/lib/macro_lib",
                PLANTER_CHANGE_BASE="HEAD",
                PLANTER_SKIP_DIFF_COVERAGE="1",
            )
            macro_out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=macro_env, text=True
                )
            )
            self.assertEqual(
                [
                    f
                    for f in macro_out
                    if f["category"]
                    in (
                        "overbroad_top_level_subpackages_visibility",
                        "false_positive_rdep_visibility",
                    )
                ],
                [],
                macro_out,
            )

    def test_confidentiality_check_public_vs_nested_vendor_repo(self) -> None:
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        conf_sh = os.path.join(checks_dir, "confidentiality_check.sh")
        vg = rl.VG_ROOT
        internal_dom = "cor" + "p." + "goo" + "gle.com"
        sample_email = "dev" + "@" + "example.com"

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo: str, *args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root: str, rel: str, content: str) -> None:
                path = os.path.join(root, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            write(tmpdir, "src/foo/BUILD.bazel", "# base\n")
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, vg)
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(sub_repo, "bin/app/BUILD.bazel", "# base\n")
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")

            # Modify public fuchsia.git file with internal path + domain + email.
            write(
                tmpdir,
                "src/foo/BUILD.bazel",
                f"# base\n# see //{vg}/secret/pkg and {internal_dom} ({sample_email})\n",
            )
            # Modify nested internal vendor repo file with VG subpath + domain + email.
            write(
                sub_repo,
                "bin/app/BUILD.bazel",
                f"# base\n# //{vg}/lib/foo:__pkg__ {internal_dom} {sample_email}\n",
            )

            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }

            # Public fuchsia.git still enforces confidentiality strictly.
            pub_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="src/foo",
                PLANTER_CHANGE_BASE="HEAD",
            )
            pub_out = json.loads(
                subprocess.check_output(
                    ["bash", conf_sh], env=pub_env, text=True
                )
            )
            pub_cats = [f["category"] for f in pub_out]
            self.assertIn("confidentiality_violation", pub_cats, pub_out)
            self.assertGreaterEqual(len(pub_out), 2, pub_out)

            # Nested vendor repo emits [] and exits 0 (via PLANTER_TARGET_DIR).
            vg_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR=f"{vg}/bin/app",
                PLANTER_CHANGE_BASE="HEAD",
            )
            vg_out = json.loads(
                subprocess.check_output(
                    ["bash", conf_sh], env=vg_env, text=True
                )
            )
            self.assertEqual(vg_out, [])

            # Nested vendor repo also emits [] via PLANTER_GIT_ROOT without TARGET_DIR.
            vg_root_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_GIT_ROOT=sub_repo,
                PLANTER_CHANGE_BASE="HEAD",
            )
            vg_root_out = json.loads(
                subprocess.check_output(
                    ["bash", conf_sh], env=vg_root_env, text=True
                )
            )
            self.assertEqual(vg_root_out, [])

            # Standalone run without PLANTER_CHANGE_BASE resolves HEAD~1 on a
            # committed public change and catches both diff and COMMIT_MSG leaks.
            git(tmpdir, "update-ref", "refs/remotes/origin/main", "HEAD")
            git(tmpdir, "add", "src/foo/BUILD.bazel")
            git(
                tmpdir,
                "commit",
                "-q",
                "-m",
                f"[bazel_migration] //src/foo\n\nRefs {internal_dom}",
            )
            standalone_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="src/foo",
            )
            standalone_out = json.loads(
                subprocess.check_output(
                    ["bash", conf_sh], env=standalone_env, text=True
                )
            )
            standalone_files = {f["file"] for f in standalone_out}
            self.assertIn(
                "src/foo/BUILD.bazel", standalone_files, standalone_out
            )
            self.assertIn("COMMIT_MSG", standalone_files, standalone_out)

    def test_nested_repo_git_helpers(self):
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo, *args):
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root, rel, content):
                full = os.path.join(root, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            write(
                tmpdir,
                "src/shared/BUILD.gn",
                'group("shared") { deps = [ ":marker_token" ] }\n',
            )
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(
                sub_repo,
                "foo/BUILD.gn",
                'group("foo") { deps = [ ":marker_token" ] }\n',
            )
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            write(
                sub_repo,
                "foo/BUILD.gn",
                'group("foo") { deps = [ ":updated_token" ] }\n',
            )
            git(sub_repo, "add", "foo/BUILD.gn")
            git(sub_repo, "commit", "-q", "-m", "sub update")
            sub_head = git(sub_repo, "rev-parse", "HEAD")
            write(sub_repo, "foo/BUILD.bazel", 'filegroup(name = "new")\n')

            groot, pref = pcl.resolve_git_context(
                tmpdir, target_dirs=["vendor/acme/foo"]
            )
            self.assertEqual(
                os.path.realpath(groot), os.path.realpath(sub_repo)
            )
            self.assertEqual(pref, "vendor/acme")

            self.assertEqual(
                pcl.to_repo_pathspecs(
                    [
                        "vendor/acme/foo",
                        "vendor/acme",
                        "src/shared",
                        "vendor/acme/foo",
                        "",
                        "   ",
                    ],
                    pref,
                ),
                ["foo", "."],
            )
            self.assertEqual(
                pcl.to_repo_pathspecs(["", "   ", "src/a", "src/a"], ""),
                ["src/a"],
            )
            self.assertEqual(
                pcl.normalize_workspace_paths(
                    ["foo/BUILD.gn", "vendor/acme/foo/BUILD.bazel", ""],
                    tmpdir,
                    git_root=groot,
                    repo_prefix=pref,
                ),
                ["vendor/acme/foo/BUILD.gn", "vendor/acme/foo/BUILD.bazel"],
            )
            self.assertEqual(
                pcl.git_output(groot, ["rev-parse", "HEAD"], strip=True),
                sub_head,
            )
            self.assertIsNone(
                pcl.git_output(
                    groot, ["show", "HEAD:missing.txt"], default=None
                )
            )
            self.assertTrue(pcl.git_is_ancestor(groot, sub_base, sub_head))
            self.assertFalse(pcl.git_is_ancestor(groot, sub_head, sub_base))
            self.assertEqual(
                pcl.git_ws_lines(
                    groot, ["diff", "--name-only", sub_base, sub_head], pref
                ),
                ["vendor/acme/foo/BUILD.gn"],
            )
            self.assertIn(
                ":marker_token",
                pcl.git_show(groot, sub_base, "vendor/acme/foo/BUILD.gn", pref),
            )
            self.assertIsNone(
                pcl.git_show(
                    groot,
                    sub_base,
                    "src/shared/BUILD.gn",
                    pref,
                    default=None,
                )
            )
            self.assertTrue(
                pcl.git_cat_file_exists(
                    groot, sub_base, "vendor/acme/foo/BUILD.gn", pref
                )
            )
            self.assertFalse(
                pcl.git_cat_file_exists(
                    groot, sub_base, "vendor/acme/foo/BUILD.bazel", pref
                )
            )
            self.assertFalse(
                pcl.git_cat_file_exists(
                    groot, sub_base, "src/shared/BUILD.gn", pref
                )
            )
            grep_hits = pcl.git_grep_ws_files(
                tmpdir,
                ["-l", "--fixed-strings", "marker_token", "--", "*BUILD.gn"],
                git_root=groot,
                repo_prefix=pref,
            )
            self.assertEqual(grep_hits, ["src/shared/BUILD.gn"])
            write(
                sub_repo,
                "foo/BUILD.gn",
                'group("foo") { deps = [ ":marker_token" ] }\n',
            )
            grep_both = pcl.git_grep_ws_files(
                tmpdir,
                ["-l", "--fixed-strings", "marker_token", "--", "*BUILD.gn"],
                git_root=groot,
            )
            self.assertEqual(
                sorted(grep_both),
                ["src/shared/BUILD.gn", "vendor/acme/foo/BUILD.gn"],
            )
            non_utf8_path = os.path.join(sub_repo, "foo", "non_utf8.bin")
            with open(non_utf8_path, "wb") as bf:
                bf.write(b"raw\xff\xfe\n")
            git(sub_repo, "add", "foo/non_utf8.bin")
            git(sub_repo, "commit", "-q", "-m", "add non-utf8 blob")
            self.assertEqual(
                pcl.git_show(
                    groot, "HEAD", "vendor/acme/foo/non_utf8.bin", pref
                ),
                "raw\ufffd\ufffd\n",
            )

    def test_nested_repo_batch1_gn_parity_and_format_checks(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo, *args):
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root, rel, content, executable=False):
                full = os.path.join(root, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(content)
                if executable:
                    os.chmod(full, 0o755)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n/prebuilt/\n/.jiri_root/\n")
            write(
                tmpdir,
                os.path.join(".jiri_root", "bin", "cipd"),
                "#!/usr/bin/env bash\nexit 1\n",
                executable=True,
            )
            write(
                tmpdir,
                "manifests/jiri.lock",
                json.dumps(
                    [
                        {
                            "package": "gn/gn/linux-amd64",
                            "version": "git_revision:abcdef1234567890",
                        }
                    ]
                )
                + "\n",
            )
            write(
                tmpdir,
                os.path.join(
                    "prebuilt", "third_party", "gn", "linux-x64", "gn"
                ),
                (
                    "#!/usr/bin/env python3\n"
                    "import sys\n"
                    "if '--version' in sys.argv:\n"
                    "    print('2614 (111111111111)')\n"
                    "    sys.exit(0)\n"
                    "if 'format' in sys.argv and '--dry-run' in sys.argv:\n"
                    "    sys.exit(2)\n"
                    "sys.exit(0)\n"
                ),
                executable=True,
            )
            write(
                tmpdir,
                "src/dep_a/BUILD.gn",
                (
                    'source_set("helper") { sources = [ "a.cc" ] }\n'
                    'source_set("alt") { sources = [ "b.cc" ] }\n'
                ),
            )
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(sub_repo, "foo/foo.cc", "int foo() { return 0; }\n")
            write(
                sub_repo,
                "foo/BUILD.gn",
                (
                    'source_set("demo") {\n'
                    '  sources = [ "foo.cc" ]\n'
                    '  deps = [ "//src/dep_a:helper" ]\n'
                    '  exclude_toolchain_tags = [ "instrumented" ]\n'
                    "}\n"
                ),
            )
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            # Introduce sibling dep substitution, dropped exclude_toolchain_tags,
            # source_set -> static_library change, and formatting drift.
            write(
                sub_repo,
                "foo/BUILD.gn",
                (
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'static_library("demo") {\n'
                    '  sources = [ "foo.cc" ]\n'
                    '  deps = [ "//src/dep_a:alt" ]\n'
                    "}\n"
                ),
            )
            write(
                sub_repo,
                "foo/BUILD.bazel",
                (
                    'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                    "fx_cc_library(\n"
                    '    name = "demo",\n'
                    '    srcs = ["foo.cc"],\n'
                    '    deps = ["//src/dep_a:alt"],\n'
                    ")\n"
                ),
            )

            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            pkg_rel = "vendor/acme/foo"
            gn_rel = f"{pkg_rel}/BUILD.gn"
            env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR=pkg_rel,
                PLANTER_TARGET_DIRS=pkg_rel,
                PLANTER_CHANGE_BASE=sub_base,
            )

            dep_out = json.loads(
                subprocess.check_output(
                    ["bash", os.path.join(checks_dir, "gn_dep_parity.sh")],
                    env=env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "dep_label_substituted"
                    and f["file"] == f"{pkg_rel}/BUILD.bazel"
                    for f in dep_out
                ),
                dep_out,
            )

            attr_out = json.loads(
                subprocess.check_output(
                    ["bash", os.path.join(checks_dir, "gn_attr_parity.sh")],
                    env=env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "gn_only_attr_dropped"
                    and f["file"] == gn_rel
                    for f in attr_out
                ),
                attr_out,
            )

            type_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "gn_target_type_parity.sh"),
                    ],
                    env=env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "source_set_became_static_library"
                    and f["file"] == gn_rel
                    for f in type_out
                ),
                type_out,
            )

            fmt_out = json.loads(
                subprocess.check_output(
                    ["bash", os.path.join(checks_dir, "gn_format.sh")],
                    env=env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "stale_gn_prebuilt" and f["file"] == gn_rel
                    for f in fmt_out
                ),
                fmt_out,
            )
            self.assertTrue(
                any(
                    f["category"] == "gn_format" and f["file"] == gn_rel
                    for f in fmt_out
                ),
                fmt_out,
            )

    def test_nested_repo_host_test_lost_from_outer_caller(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        type_sh = os.path.join(checks_dir, "gn_target_type_parity.sh")
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo, *args):
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root, rel, content):
                full = os.path.join(root, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(content)

            pkg_rel = "vendor/acme/foo"
            gn_rel = f"{pkg_rel}/BUILD.gn"

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            write(
                tmpdir,
                "bundles/tests/BUILD.gn",
                (
                    'group("host_tests") {\n'
                    "  testonly = true\n"
                    f'  deps = [ "//{pkg_rel}:my_unit_test($host_toolchain)" ]\n'
                    "}\n"
                ),
            )
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(sub_repo, "foo/foo_test.cc", "int main() { return 0; }\n")
            write(
                sub_repo,
                "foo/BUILD.gn",
                (
                    'test("my_unit_test") {\n'
                    '  sources = [ "foo_test.cc" ]\n'
                    "}\n"
                ),
            )
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            # Migrate test() -> cc_test_executable() without keeping host_test().
            write(
                sub_repo,
                "foo/BUILD.gn",
                (
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'cc_test_executable("my_unit_test") {\n'
                    '  sources = [ "foo_test.cc" ]\n'
                    "}\n"
                ),
            )
            write(
                sub_repo,
                "foo/BUILD.bazel",
                (
                    'load("//build/bazel/rules/cc:fx_cc_test_binary.bzl", "fx_cc_test_binary")\n'
                    "fx_cc_test_binary(\n"
                    '    name = "my_unit_test",\n'
                    '    srcs = ["foo_test.cc"],\n'
                    ")\n"
                ),
            )

            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": pkg_rel,
                    "PLANTER_TARGET_DIRS": pkg_rel,
                    "PLANTER_CHANGE_BASE": sub_base,
                }
            )
            out = json.loads(
                subprocess.check_output(["bash", type_sh], env=env, text=True)
            )
            self.assertTrue(
                any(
                    f["category"] == "host_test_lost" and f["file"] == gn_rel
                    for f in out
                ),
                out,
            )

            # Adding a hand-written host_test() wiring :my_unit_test clears the error.
            write(
                sub_repo,
                "foo/BUILD.gn",
                (
                    'host_test("my_unit_test_host") {\n'
                    '  binary_path = "$root_out_dir/my_unit_test"\n'
                    '  deps = [ ":my_unit_test" ]\n'
                    "}\n"
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'cc_test_executable("my_unit_test") {\n'
                    '  sources = [ "foo_test.cc" ]\n'
                    "}\n"
                ),
            )
            out_fixed = json.loads(
                subprocess.check_output(["bash", type_sh], env=env, text=True)
            )
            self.assertFalse(
                any(f["category"] == "host_test_lost" for f in out_fixed),
                out_fixed,
            )

    def test_nested_repo_cq_drop_obsolete_ancestors_and_outer_ancestors(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        cq_sh = os.path.join(checks_dir, "cq_reachability.sh")
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo, *args):
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root, rel, content):
                full = os.path.join(root, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/acme/\n")
            write(
                tmpdir,
                "src/lib/fxl/BUILD.bazel",
                'fx_cc_library(name = "fxl", srcs = ["fxl.cc"])\n',
            )
            # Pre-existing duplicate list assignment in outer-repo ancestor
            # vendor/BUILD.gn must not be falsely flagged when checking vendor/acme/foo.
            write(
                tmpdir,
                "vendor/BUILD.gn",
                (
                    'group("outer_root") {\n'
                    '  deps = [ ":a" ]\n'
                    '  deps = [ ":b" ]\n'
                    "}\n"
                ),
            )
            write(tmpdir, "build/bazel/rules/cc/BUILD.bazel", "")
            write(
                tmpdir,
                "build/bazel/rules/cc/fx_cc_library.bzl",
                "def fx_cc_library(**kwargs):\n    pass\n",
            )
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(
                sub_repo,
                "foo/BUILD.gn",
                'source_set("demo") {\n  sources = [ "a.cc" ]\n}\n',
            )
            write(
                sub_repo,
                "other/BUILD.gn",
                'source_set("other") {\n  sources = [ "x.cc" ]\n}\n',
            )
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            # Advance nested origin/main with a conflicting edit to other/BUILD.gn.
            git(sub_repo, "checkout", "-q", "-b", "upstream-main")
            write(
                sub_repo,
                "other/BUILD.gn",
                'source_set("other") {\n  sources = [ "upstream.cc" ]\n}\n',
            )
            git(sub_repo, "add", "other/BUILD.gn")
            git(sub_repo, "commit", "-q", "-m", "upstream other edit")
            upstream_sha = git(sub_repo, "rev-parse", "HEAD")
            git(
                sub_repo,
                "update-ref",
                "refs/remotes/origin/main",
                upstream_sha,
            )

            # Build a branch with an obsolete stacked ancestor touching other/BUILD.gn,
            # followed by the task commit depending only on outer-repo //src/lib/fxl:fxl.
            git(sub_repo, "checkout", "-q", "-b", "work", sub_base)
            write(
                sub_repo,
                "other/BUILD.gn",
                'source_set("other") {\n  sources = [ "obsolete.cc" ]\n}\n',
            )
            git(sub_repo, "add", "other/BUILD.gn")
            git(sub_repo, "commit", "-q", "-m", "obsolete ancestor")
            anc_sha = git(sub_repo, "rev-parse", "HEAD")

            pkg_rel = "vendor/acme/foo"
            write(
                sub_repo,
                "foo/BUILD.gn",
                'source_set("demo") {\n  sources = [ "a.cc" ]\n  deps = [ "//src/lib/fxl" ]\n}\n',
            )
            write(
                sub_repo,
                "foo/BUILD.bazel",
                (
                    'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                    "fx_cc_library(\n"
                    '    name = "demo",\n'
                    '    srcs = ["a.cc"],\n'
                    '    deps = ["//src/lib/fxl:fxl"],\n'
                    ")\n"
                ),
            )
            git(sub_repo, "add", "foo/BUILD.gn", "foo/BUILD.bazel")
            git(
                sub_repo,
                "commit",
                "-q",
                "-m",
                (
                    f"[bazel_migration] //{pkg_rel}\n\n"
                    f"Bazel-Migration-Target: //{pkg_rel}:demo\n"
                    "Test: fx lint\n"
                    "TAG: planter\n"
                ),
            )

            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": pkg_rel,
                    "PLANTER_TARGET_DIRS": pkg_rel,
                    "PLANTER_CHANGE_BASE": anc_sha,
                    "PLANTER_SKIP_FETCH": "1",
                }
            )
            cq_out = json.loads(
                subprocess.check_output(["bash", cq_sh], env=env, text=True)
            )
            self.assertFalse(
                any(
                    f["category"] == "duplicate_gn_list_assignment"
                    and f["file"] == "vendor/BUILD.gn"
                    for f in cq_out
                ),
                cq_out,
            )
            conflict_findings = [
                f for f in cq_out if f["category"] == "upstream_rebase_conflict"
            ]
            self.assertTrue(conflict_findings, cq_out)
            self.assertTrue(
                any(
                    "git rebase --onto origin/main HEAD~1"
                    in f.get("remediation", "")
                    for f in conflict_findings
                ),
                conflict_findings,
            )

    def test_nested_repo_cq_reachability_checks(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        cq_sh = os.path.join(checks_dir, "cq_reachability.sh")
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo, *args):
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root, rel, content):
                full = os.path.join(root, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            write(
                tmpdir,
                "src/lib/fxl/BUILD.bazel",
                'fx_cc_library(name = "fxl", srcs = ["fxl.cc"])\n',
            )
            write(tmpdir, "build/bazel/rules/cc/BUILD.bazel", "")
            write(
                tmpdir,
                "build/bazel/rules/cc/fx_cc_library.bzl",
                "def fx_cc_library(**kwargs):\n    pass\n",
            )
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(
                sub_repo,
                "foo/BUILD.gn",
                'source_set("demo") {\n  sources = [ "a.cc" ]\n}\n',
            )
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            # Advance nested origin/main with a conflicting edit to foo/BUILD.gn.
            git(sub_repo, "checkout", "-q", "-b", "upstream-main")
            write(
                sub_repo,
                "foo/BUILD.gn",
                'source_set("demo") {\n  sources = [ "upstream.cc" ]\n}\n',
            )
            git(sub_repo, "add", "foo/BUILD.gn")
            git(sub_repo, "commit", "-q", "-m", "upstream edit")
            upstream_sha = git(sub_repo, "rev-parse", "HEAD")
            git(
                sub_repo,
                "update-ref",
                "refs/remotes/origin/main",
                upstream_sha,
            )

            # Switch back to sub_base and commit a migration depending on:
            # 1) outer-repo //src/lib/fxl:fxl (valid, in outer repo)
            # 2) unlanded nested-repo package vendor/acme/unlanded:lib
            git(sub_repo, "checkout", "-q", "-b", "work", sub_base)
            pkg_rel = "vendor/acme/foo"
            unlanded_rel = "vendor/acme/unlanded"
            write(
                sub_repo,
                "unlanded/BUILD.bazel",
                'fx_cc_library(name = "lib", srcs = ["u.cc"])\n',
            )
            write(
                sub_repo,
                "foo/BUILD.gn",
                'source_set("demo") {\n  sources = [ "local.cc" ]\n}\n',
            )
            write(
                sub_repo,
                "foo/BUILD.bazel",
                (
                    'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                    "fx_cc_library(\n"
                    '    name = "demo",\n'
                    '    srcs = ["local.cc"],\n'
                    "    deps = [\n"
                    '        "//src/lib/fxl:fxl",\n'
                    f'        "//{unlanded_rel}:lib",\n'
                    "    ],\n"
                    ")\n"
                ),
            )
            git(sub_repo, "add", "foo/BUILD.gn", "foo/BUILD.bazel")
            git(
                sub_repo,
                "commit",
                "-q",
                "-m",
                (
                    f"[bazel_migration] //{pkg_rel}\n\n"
                    f"Bazel-Migration-Target: //{pkg_rel}:demo\n"
                    "Test: fx lint\n"
                    "TAG: planter\n"
                ),
            )

            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": pkg_rel,
                    "PLANTER_TARGET_DIRS": pkg_rel,
                    "PLANTER_CHANGE_BASE": sub_base,
                    "PLANTER_SKIP_FETCH": "1",
                }
            )
            cq_out = json.loads(
                subprocess.check_output(["bash", cq_sh], env=env, text=True)
            )
            # Outer-repo //src/lib/fxl must NOT be falsely flagged.
            self.assertFalse(
                any("src/lib/fxl" in f.get("message", "") for f in cq_out),
                cq_out,
            )
            # Unlanded nested-repo dependency IS detected with workspace-relative file path.
            self.assertTrue(
                any(
                    f["category"] == "unlanded_bazel_dependency_package"
                    and f["file"] == f"{pkg_rel}/BUILD.bazel"
                    and unlanded_rel in f.get("message", "")
                    for f in cq_out
                ),
                cq_out,
            )
            # Merge conflict with nested origin/main IS detected with workspace-relative path.
            self.assertTrue(
                any(
                    f["category"] == "upstream_rebase_conflict"
                    and f["file"] == f"{pkg_rel}/BUILD.gn"
                    for f in cq_out
                ),
                cq_out,
            )

    def test_nested_repo_batch2_lint_test_data_speculative_and_py_checks(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo, *args):
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root, rel, content):
                full = os.path.join(root, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(
                sub_repo,
                "rustpkg/src/lib.rs",
                "pub fn answer() -> i32 { 42 }\n",
            )
            write(
                sub_repo,
                "rustpkg/BUILD.gn",
                (
                    'rustc_library("demo") {\n'
                    '  edition = "2024"\n'
                    '  sources = [ "src/lib.rs" ]\n'
                    "}\n"
                ),
            )
            write(
                sub_repo,
                "datapkg/test_foo.py",
                'DATA = "../../vendor/acme/datapkg/fixture.txt"\n',
            )
            write(
                sub_repo,
                "datapkg/BUILD.gn",
                (
                    'host_test_data("td") {\n'
                    '  sources = [ "fixture.txt" ]\n'
                    "}\n"
                    'python_host_test("foo_test") {\n'
                    '  main_source = "test_foo.py"\n'
                    '  deps = [ ":td" ]\n'
                    "}\n"
                ),
            )
            write(
                sub_repo,
                "pypkg/BUILD.gn",
                (
                    'python_binary("tool") {\n'
                    '  main_source = "tool.py"\n'
                    '  data_package_name = "my_data"\n'
                    '  data_sources = [ "cfg.json" ]\n'
                    "}\n"
                ),
            )
            write(sub_repo, "pypkg/tool.py", "print('ok')\n")
            write(sub_repo, "pypkg/cfg.json", "{}\n")
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            # 1) lint_config_parity.sh + speculative_unit_test.sh edits in rustpkg
            write(
                sub_repo,
                "rustpkg/src/lib.rs",
                "#[allow(dead_code)]\npub fn answer() -> i32 { 42 }\n",
            )
            write(
                sub_repo,
                "rustpkg/BUILD.bazel",
                (
                    'load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")\n'
                    'load("//build/bazel/rules/rust:rustc_test.bzl", "rustc_test")\n'
                    "rustc_library(\n"
                    '    name = "demo",\n'
                    '    edition = "2021",\n'
                    '    srcs = ["src/lib.rs"],\n'
                    ")\n"
                    "rustc_test(\n"
                    '    name = "demo_test",\n'
                    '    crate = ":demo",\n'
                    ")\n"
                ),
            )

            # 2) test_data_attribute.sh edit in datapkg (drops GN fallback path in dual build)
            write(
                sub_repo,
                "datapkg/test_foo.py",
                'DATA = "test_data/datapkg/fixture.txt"\n',
            )
            write(
                sub_repo,
                "datapkg/BUILD.bazel",
                (
                    'load("//build/bazel/rules/host_tests:host_py_test.bzl", "host_py_test")\n'
                    'load("//build/bazel/rules/host_tests:host_test_data.bzl", "host_test_data_files")\n'
                    "host_test_data_files(\n"
                    '    name = "td",\n'
                    '    sources = ["fixture.txt"],\n'
                    '    test_data_dir = "datapkg",\n'
                    ")\n"
                    "host_py_test(\n"
                    '    name = "foo_test",\n'
                    '    main = "test_foo.py",\n'
                    '    srcs = ["test_foo.py"],\n'
                    '    test_data = [":td"],\n'
                    ")\n"
                ),
            )

            # 3) py_library_data_package.sh edit in pypkg (drops data_package_name on py_zipapp_binary)
            write(
                sub_repo,
                "pypkg/BUILD.bazel",
                (
                    'load("//build/bazel/rules/python:py_zipapp_binary.bzl", "py_zipapp_binary")\n'
                    "py_zipapp_binary(\n"
                    '    name = "tool",\n'
                    '    main = "tool.py",\n'
                    '    srcs = ["tool.py"],\n'
                    ")\n"
                ),
            )

            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }

            rust_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/rustpkg",
                PLANTER_TARGET_DIRS="vendor/acme/rustpkg",
                PLANTER_CHANGE_BASE=sub_base,
            )
            lint_out = json.loads(
                subprocess.check_output(
                    ["bash", os.path.join(checks_dir, "lint_config_parity.sh")],
                    env=rust_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "lint_driven_source_edit"
                    and f["file"] == "vendor/acme/rustpkg/src/lib.rs"
                    for f in lint_out
                ),
                lint_out,
            )
            self.assertTrue(
                any(
                    f["category"] == "rust_edition_downgrade"
                    and f["file"] == "vendor/acme/rustpkg/BUILD.bazel"
                    for f in lint_out
                ),
                lint_out,
            )

            spec_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "speculative_unit_test.sh"),
                    ],
                    env=rust_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "speculative_empty_unit_test"
                    and f["file"] == "vendor/acme/rustpkg/BUILD.bazel"
                    for f in spec_out
                ),
                spec_out,
            )

            data_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/datapkg",
                PLANTER_TARGET_DIRS="vendor/acme/datapkg",
                PLANTER_CHANGE_BASE=sub_base,
            )
            td_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "test_data_attribute.sh"),
                    ],
                    env=data_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["file"] == "vendor/acme/datapkg/test_foo.py"
                    for f in td_out
                ),
                td_out,
            )

            py_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/pypkg",
                PLANTER_TARGET_DIRS="vendor/acme/pypkg",
                PLANTER_CHANGE_BASE=sub_base,
            )
            py_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "py_library_data_package.sh"),
                    ],
                    env=py_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["file"] == "vendor/acme/pypkg/BUILD.bazel"
                    and "data_package_name" in f.get("message", "")
                    for f in py_out
                ),
                py_out,
            )

    def test_nested_repo_batch2_boundary_owners_idk_cutover_secondary_and_lint(
        self,
    ):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo, *args):
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root, rel, content):
                full = os.path.join(root, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/\n")
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(
                sub_repo,
                "parent/BUILD.bazel",
                'filegroup(name = "all", srcs = ["sub/data.txt"])\n',
            )
            write(sub_repo, "parent/sub/data.txt", "hello\n")
            write(
                sub_repo,
                "area/child/BUILD.gn",
                'group("restricted") {}\n',
            )
            write(sub_repo, "area/child/OWNERS", "*\n")
            write(
                sub_repo,
                "idkpkg/BUILD.gn",
                (
                    'sdk_shared_library("lib") {\n'
                    '  runtime_deps = [ "//sdk/lib/fdio" ]\n'
                    "}\n"
                ),
            )
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")
            git(sub_repo, "update-ref", "refs/remotes/origin/main", sub_base)

            # 1) package_boundary_labels.sh: add parent/sub/BUILD.bazel
            write(
                sub_repo,
                "parent/sub/BUILD.bazel",
                (
                    'exports_files(["data.txt"])\n'
                    'filegroup(name = "bad", srcs = ["//build/secondary/third_party/foo:bar"])\n'
                ),
            )
            # 2) owners_allowlist_scope.sh: add area/allowlists.bzl defining restricted
            write(
                sub_repo,
                "area/allowlists.bzl",
                'ALLOWLISTS = {"restricted": ["//src/a"]}\n',
            )
            # 3) idk_attributes.sh: drop runtime_deps in idkpkg/BUILD.gn
            write(
                sub_repo,
                "idkpkg/BUILD.gn",
                'sdk_shared_library("lib") {}\n',
            )
            write(
                sub_repo,
                "idkpkg/BUILD.bazel",
                'idk_cc_shared_library(name = "lib", api_area = "Core")\n',
            )

            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }

            sub_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/parent/sub",
                PLANTER_TARGET_DIRS="vendor/acme/parent/sub",
                PLANTER_CHANGE_BASE=sub_base,
            )
            pbl_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "package_boundary_labels.sh"),
                    ],
                    env=sub_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "crossed_package_boundary"
                    and f["file"] == "vendor/acme/parent/BUILD.bazel"
                    for f in pbl_out
                ),
                pbl_out,
            )

            sec_out = json.loads(
                subprocess.check_output(
                    ["bash", os.path.join(checks_dir, "gn_secondary_tree.sh")],
                    env=sub_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "bazel_dep_on_gn_secondary_tree"
                    and f["file"] == "vendor/acme/parent/sub/BUILD.bazel"
                    for f in sec_out
                ),
                sec_out,
            )

            cut_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "cutover_consistency.sh"),
                    ],
                    env=sub_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "cutover_info_tool_unavailable"
                    for f in cut_out
                ),
                cut_out,
            )

            owners_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/area",
                PLANTER_TARGET_DIRS="vendor/acme/area",
                PLANTER_CHANGE_BASE=sub_base,
            )
            owners_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "owners_allowlist_scope.sh"),
                    ],
                    env=owners_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "owners_scoped_allowlist_misplaced"
                    and f["file"] == "vendor/acme/area/allowlists.bzl"
                    for f in owners_out
                ),
                owners_out,
            )

            idk_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/idkpkg",
                PLANTER_TARGET_DIRS="vendor/acme/idkpkg",
                PLANTER_CHANGE_BASE=sub_base,
            )
            idk_out = json.loads(
                subprocess.check_output(
                    ["bash", os.path.join(checks_dir, "idk_attributes.sh")],
                    env=idk_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "runtime_deps_dropped"
                    and f["file"] == "vendor/acme/idkpkg/BUILD.gn"
                    for f in idk_out
                ),
                idk_out,
            )

            lint_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "machinery_script_lint.sh"),
                        "--no-project-dir",
                    ],
                    env=sub_env,
                    text=True,
                )
            )
            self.assertEqual(lint_out, [])

    def test_nested_repo_batch2_outer_head_fallbacks_and_cutover_cli(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        with tempfile.TemporaryDirectory() as tmpdir:

            def git(repo, *args):
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(root, rel, content):
                full = os.path.join(root, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git(tmpdir, "init", "-q")
            git(tmpdir, "config", "user.email", "test-user")
            git(tmpdir, "config", "user.name", "Test")
            write(tmpdir, ".gitignore", "/vendor/acme/\n")
            # Outer-repo secondary-tree BUILD.gn for vendor/acme/secpkg and
            # outer-repo ancestor vendor/BUILD.gn with assert(is_host).
            write(
                tmpdir,
                "build/secondary/vendor/acme/secpkg/BUILD.gn",
                (
                    'rustc_library("secpkg") {\n'
                    '  edition = "2021"\n'
                    "  disable_clippy = true\n"
                    "  with_unit_tests = false\n"
                    '  sources = [ "src/lib.rs" ]\n'
                    "}\n"
                ),
            )
            write(tmpdir, "vendor/BUILD.gn", "assert(is_host)\n")
            write(
                tmpdir,
                "build/beads/verifications/verify_package_cutover.py",
                (
                    "import argparse, json, sys\n"
                    "p = argparse.ArgumentParser()\n"
                    "p.add_argument('--workdir', default='')\n"
                    "p.add_argument('--json', action='store_true')\n"
                    "p.add_argument('--base', default='')\n"
                    "p.add_argument('--changed-files', default='')\n"
                    "a, _ = p.parse_known_args()\n"
                    "paths = []\n"
                    "if a.changed_files:\n"
                    "    with open(a.changed_files, encoding='utf-8') as fh:\n"
                    "        paths = [l.strip() for l in fh if l.strip()]\n"
                    "print(json.dumps([{'source': 'stub_cli', 'paths': paths}]))\n"
                ),
            )
            write(tmpdir, "src/rootpkg/BUILD.gn", 'group("rootpkg") {}\n')
            git(tmpdir, "add", ".")
            git(tmpdir, "commit", "-q", "-m", "root base")
            root_base = git(tmpdir, "rev-parse", "HEAD")

            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            git(sub_repo, "init", "-q")
            git(sub_repo, "config", "user.email", "test-user")
            git(sub_repo, "config", "user.name", "Test")
            write(sub_repo, "secpkg/src/lib.rs", "pub fn x() -> i32 { 1 }\n")
            write(
                sub_repo,
                "hostpkg/src/lib.rs",
                "#[test]\nfn ok() {}\n",
            )
            write(
                sub_repo,
                "hostpkg/BUILD.gn",
                (
                    'rustc_library("hostpkg") {\n'
                    '  edition = "2021"\n'
                    "  with_unit_tests = true\n"
                    '  sources = [ "src/lib.rs" ]\n'
                    "}\n"
                    'fuchsia_unittest_package("hostpkg-tests") {\n'
                    '  deps = [ ":hostpkg_test" ]\n'
                    "}\n"
                ),
            )
            git(sub_repo, "add", ".")
            git(sub_repo, "commit", "-q", "-m", "sub base")
            sub_base = git(sub_repo, "rev-parse", "HEAD")

            # Migrate secpkg inheriting disable_clippy = True from outer secondary
            # BUILD.gn while changing edition ("2018" vs "2021") and adding a
            # speculative unit test when secondary BUILD.gn set with_unit_tests = false.
            write(
                sub_repo,
                "secpkg/BUILD.bazel",
                (
                    'load("//build/bazel/rules/rust:defs.bzl", "rustc_library")\n'
                    "rustc_library(\n"
                    '    name = "secpkg",\n'
                    '    edition = "2018",\n'
                    "    disable_clippy = True,\n"
                    "    with_unit_tests = True,\n"
                    '    srcs = ["src/lib.rs"],\n'
                    ")\n"
                ),
            )
            # Migrate hostpkg with a host test wrapper; outer vendor/BUILD.gn
            # asserts is_host so speculative_host_unit_test must NOT fire.
            write(
                sub_repo,
                "hostpkg/BUILD.bazel",
                (
                    'load("//build/bazel/rules/rust:defs.bzl", "rustc_library", "wrap_host_rust_test")\n'
                    "rustc_library(\n"
                    '    name = "hostpkg",\n'
                    '    edition = "2021",\n'
                    "    with_unit_tests = True,\n"
                    '    srcs = ["src/lib.rs"],\n'
                    ")\n"
                    "wrap_host_rust_test(\n"
                    '    name = "hostpkg_test_host",\n'
                    '    crate = ":hostpkg_test",\n'
                    ")\n"
                ),
            )

            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            sec_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/secpkg",
                PLANTER_TARGET_DIRS="vendor/acme/secpkg",
                PLANTER_CHANGE_BASE=sub_base,
            )

            # 1. lint_config_parity.sh reads outer secondary BUILD.gn from outer HEAD.
            lcp_out = json.loads(
                subprocess.check_output(
                    ["bash", os.path.join(checks_dir, "lint_config_parity.sh")],
                    env=sec_env,
                    text=True,
                )
            )
            self.assertFalse(
                any(
                    f["category"] == "unrequested_disable_clippy"
                    for f in lcp_out
                ),
                lcp_out,
            )
            self.assertTrue(
                any(
                    f["category"] == "rust_edition_downgrade"
                    and f["file"] == "vendor/acme/secpkg/BUILD.bazel"
                    for f in lcp_out
                ),
                lcp_out,
            )

            # 2. speculative_unit_test.sh reads outer secondary BUILD.gn and
            # outer ancestor vendor/BUILD.gn from outer HEAD.
            sut_sec_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "speculative_unit_test.sh"),
                    ],
                    env=sec_env,
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "speculative_empty_unit_test"
                    and "with_unit_tests = false" in f.get("message", "")
                    for f in sut_sec_out
                ),
                sut_sec_out,
            )

            host_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="vendor/acme/hostpkg",
                PLANTER_TARGET_DIRS="vendor/acme/hostpkg",
                PLANTER_CHANGE_BASE=sub_base,
            )
            sut_host_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "speculative_unit_test.sh"),
                    ],
                    env=host_env,
                    text=True,
                )
            )
            self.assertFalse(
                any(
                    f["category"] == "speculative_host_unit_test"
                    for f in sut_host_out
                ),
                sut_host_out,
            )

            # 3. cutover_consistency.sh with CLI present:
            # (a) nested repo touching BUILD.bazel emits cutover_info_not_compared.
            cut_nested_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "cutover_consistency.sh"),
                    ],
                    env=sec_env,
                    text=True,
                )
            )
            self.assertEqual(len(cut_nested_out), 1, cut_nested_out)
            self.assertEqual(
                cut_nested_out[0]["category"], "cutover_info_not_compared"
            )
            self.assertEqual(cut_nested_out[0]["severity"], "INFO")
            self.assertIn("vendor/acme", cut_nested_out[0]["message"])

            # (b) nested repo with no BUILD.bazel in PLANTER_CHANGED_FILES stays silent.
            cut_nobzl_env = dict(
                sec_env, PLANTER_CHANGED_FILES="secpkg/src/lib.rs\n"
            )
            cut_nobzl_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "cutover_consistency.sh"),
                    ],
                    env=cut_nobzl_env,
                    text=True,
                )
            )
            self.assertEqual(cut_nobzl_out, [])

            # (c) root repo normalizes PLANTER_CHANGED_FILES before invoking CLI.
            cut_root_env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR="src/rootpkg",
                PLANTER_TARGET_DIRS="src/rootpkg",
                PLANTER_CHANGE_BASE=root_base,
                PLANTER_CHANGED_FILES="./src/rootpkg/BUILD.bazel\n\n/src/rootpkg/BUILD.gn\n",
            )
            cut_root_out = json.loads(
                subprocess.check_output(
                    [
                        "bash",
                        os.path.join(checks_dir, "cutover_consistency.sh"),
                    ],
                    env=cut_root_env,
                    text=True,
                )
            )
            self.assertEqual(
                cut_root_out,
                [
                    {
                        "source": "stub_cli",
                        "paths": [
                            "src/rootpkg/BUILD.bazel",
                            "src/rootpkg/BUILD.gn",
                        ],
                    }
                ],
            )

    def test_find_skewed_jiri_subprojects_peels_annotated_tags(self):
        with tempfile.TemporaryDirectory() as tmpdir:

            def git_in(repo: str, *args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", repo, *args],
                    text=True,
                    stderr=subprocess.DEVNULL,
                ).strip()

            def init_subrepo(rel_path: str, with_tag: bool) -> tuple[str, str]:
                sub = os.path.join(tmpdir, rel_path)
                os.makedirs(sub, exist_ok=True)
                git_in(sub, "init", "-q")
                git_in(sub, "config", "user.email", "test-user")
                git_in(sub, "config", "user.name", "Test User")
                with open(
                    os.path.join(sub, "README"), "w", encoding="utf-8"
                ) as f:
                    f.write("v1\n")
                git_in(sub, "add", ".")
                git_in(sub, "commit", "-q", "-m", "v1")
                c1 = git_in(sub, "rev-parse", "HEAD")
                if with_tag:
                    git_in(sub, "tag", "-a", "v1.0", "-m", "annotated tag")
                    tag_sha = git_in(sub, "rev-parse", "v1.0")
                    self.assertNotEqual(tag_sha, c1)
                    return tag_sha, c1
                with open(
                    os.path.join(sub, "README"), "w", encoding="utf-8"
                ) as f:
                    f.write("v2\n")
                git_in(sub, "add", ".")
                git_in(sub, "commit", "-q", "-m", "v2")
                c2 = git_in(sub, "rev-parse", "HEAD")
                return c1, c2

            tag_sha, _ = init_subrepo("third_party/tagrepo/src", with_tag=True)
            skew_exp, skew_act = init_subrepo(
                "third_party/skewrepo/src", with_tag=False
            )

            os.makedirs(os.path.join(tmpdir, "manifests"), exist_ok=True)
            with open(
                os.path.join(tmpdir, "manifests", "third_party"),
                "w",
                encoding="utf-8",
            ) as mf:
                mf.write(
                    textwrap.dedent(
                        f"""\
                        <manifest>
                          <projects>
                            <project name="tagrepo"
                                     path="third_party/tagrepo/src"
                                     revision="{tag_sha}"/>
                            <project name="skewrepo"
                                     path="third_party/skewrepo/src"
                                     revision="{skew_exp}"/>
                          </projects>
                        </manifest>
                        """
                    )
                )

            skewed = pcl.find_skewed_jiri_subprojects(tmpdir)
            self.assertEqual(
                skewed,
                [("third_party/skewrepo/src", skew_act, skew_exp)],
            )

    def test_unrelated_gn_jiri_subproject_skew_call_stack_gn_code_and_nested_repo(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmpdir:

            def git_in(repo: str, *args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", repo, *args],
                    text=True,
                    stderr=subprocess.DEVNULL,
                ).strip()

            git_in(tmpdir, "init", "-q")
            git_in(tmpdir, "config", "user.email", "test-user")
            git_in(tmpdir, "config", "user.name", "Test User")
            with open(
                os.path.join(tmpdir, ".gitignore"), "w", encoding="utf-8"
            ) as f:
                f.write("/third_party/\n/subrepos/\n")

            os.makedirs(os.path.join(tmpdir, "build", "config"), exist_ok=True)
            with open(
                os.path.join(tmpdir, "build", "config", "BUILD.gn"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    'label_tag = "v1#anchor"; import("//build/config/skew.gni")\n'
                )
            with open(
                os.path.join(tmpdir, "build", "config", "skew.gni"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    'label_tag = "keep#str"; import("//src/caller/defs.gni")\n'
                    'dep_path = "//third_party/skewrepo/src/lib.gn"\n'
                )
            os.makedirs(os.path.join(tmpdir, "src", "caller"), exist_ok=True)
            with open(
                os.path.join(tmpdir, "src", "caller", "defs.gni"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write("x = 1\n")
            with open(
                os.path.join(tmpdir, "src", "caller", "BUILD.gn"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write('group("caller") {}\n')
            os.makedirs(os.path.join(tmpdir, "src", "target"), exist_ok=True)
            with open(
                os.path.join(tmpdir, "src", "target", "BUILD.gn"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write('source_set("target") {}\n')
            git_in(tmpdir, "add", ".")
            git_in(tmpdir, "commit", "-q", "-m", "base")
            root_base = git_in(tmpdir, "rev-parse", "HEAD")

            sub = os.path.join(tmpdir, "third_party", "skewrepo", "src")
            os.makedirs(sub, exist_ok=True)
            git_in(sub, "init", "-q")
            git_in(sub, "config", "user.email", "test-user")
            git_in(sub, "config", "user.name", "Test User")
            with open(
                os.path.join(sub, "BUILD.gn"), "w", encoding="utf-8"
            ) as f:
                f.write('group("lib") {}\n')
            git_in(sub, "add", ".")
            git_in(sub, "commit", "-q", "-m", "c1")
            exp_rev = git_in(sub, "rev-parse", "HEAD")
            with open(
                os.path.join(sub, "BUILD.gn"), "w", encoding="utf-8"
            ) as f:
                f.write('group("lib2") {}\n')
            git_in(sub, "add", ".")
            git_in(sub, "commit", "-q", "-m", "c2")

            os.makedirs(os.path.join(tmpdir, "manifests"), exist_ok=True)
            with open(
                os.path.join(tmpdir, "manifests", "all"),
                "w",
                encoding="utf-8",
            ) as mf:
                mf.write(
                    f'<manifest><projects><project name="s" path="third_party/skewrepo/src" revision="{exp_rev}"/></projects></manifest>\n'
                )

            # 1. Untouched GN error referencing skewed subproject is detected.
            skew_err = (
                "ERROR at //build/config/BUILD.gn:1:1: Unable to load.\n"
                "See //build/config/skew.gni:2:1: whence it was imported.\n"
                'Unable to load "//third_party/skewrepo/src/lib.gn".\n'
            )
            note = pcl.unrelated_gn_jiri_subproject_skew(
                skew_err,
                workdir=tmpdir,
                changed_paths={"src/target/BUILD.bazel"},
                target_dirs=["src/target"],
                change_base=root_base,
            )
            self.assertIsNotNone(note)
            self.assertIn("third_party/skewrepo/src", note)
            self.assertIn("//build/config/BUILD.gn", note)

            # 2. `See //` line pointing at a modified BUILD.gn is NOT misclassified.
            see_modified_err = (
                "ERROR at //build/config/skew.gni:2:1: Bad arg.\n"
                "See //src/caller/BUILD.gn:1:1: whence it was called.\n"
            )
            self.assertIsNone(
                pcl.unrelated_gn_jiri_subproject_skew(
                    see_modified_err,
                    workdir=tmpdir,
                    changed_paths={"src/caller/BUILD.gn"},
                    target_dirs=["src/target"],
                    change_base=root_base,
                )
            )

            # 3. `gn_code` preserves `import(...)` after a string containing `#`
            #    so a modified imported `.gni` is still recognized as touched.
            self.assertIsNone(
                pcl.unrelated_gn_jiri_subproject_skew(
                    skew_err,
                    workdir=tmpdir,
                    changed_paths={"src/caller/defs.gni"},
                    target_dirs=["src/target"],
                    change_base=root_base,
                )
            )

            # 4. Nested sub-repo uses nested git_root + git_pathspec_lines cleanly.
            vrepo = os.path.join(tmpdir, "subrepos", "acme")
            os.makedirs(os.path.join(vrepo, "pkg"), exist_ok=True)
            git_in(vrepo, "init", "-q")
            git_in(vrepo, "config", "user.email", "test-user")
            git_in(vrepo, "config", "user.name", "Test User")
            with open(
                os.path.join(vrepo, "pkg", "BUILD.gn"), "w", encoding="utf-8"
            ) as f:
                f.write('source_set("pkg") {}\n')
            git_in(vrepo, "add", ".")
            git_in(vrepo, "commit", "-q", "-m", "vbase")
            vbase = git_in(vrepo, "rev-parse", "HEAD")
            with open(
                os.path.join(vrepo, "pkg", "BUILD.gn"), "w", encoding="utf-8"
            ) as f:
                f.write('source_set("pkg") { testonly = true }\n')
            v_note = pcl.unrelated_gn_jiri_subproject_skew(
                skew_err,
                workdir=tmpdir,
                changed_paths={"subrepos/acme/pkg/BUILD.bazel"},
                target_dirs=["subrepos/acme/pkg"],
                change_base=vbase,
                git_root=vrepo,
                repo_prefix="subrepos/acme",
            )
            self.assertIsNotNone(v_note)
            # When the failing file is in the nested sub-repo and modified in git_root,
            # git_pathspec_lines detects it and returns None.
            nested_err = (
                "ERROR at //subrepos/acme/pkg/BUILD.gn:1:1: Bad.\n"
                'Unable to load "//third_party/skewrepo/src/lib.gn".\n'
            )
            self.assertIsNone(
                pcl.unrelated_gn_jiri_subproject_skew(
                    nested_err,
                    workdir=tmpdir,
                    changed_paths=set(),
                    target_dirs=["subrepos/acme/other"],
                    change_base=vbase,
                    git_root=vrepo,
                    repo_prefix="subrepos/acme",
                )
            )

    def test_expand_gn_local_label_refs_template_and_scope_foreach(self):
        gn_src = textwrap.dedent(
            """\
            alpha_label = "alpha"
            beta_label = "beta"
            unused_label = "unused"
            dead_ref = ":demo_${unused_label}_test"

            template("unused_tmpl") {
              fuchsia_unittest_component(target_name) {
                deps = [ ":demo_unused_test" ]
              }
            }

            template("demo_test_component") {
              comp_label = target_name
              _comp_name = invoker.component_name
              test_target = ":demo_${comp_label}_test"
              if (defined(invoker.expects_path)) {
                fuchsia_test_component_with_expectations("${_comp_name}_component") {
                  deps = [ test_target ]
                  expectations = rebase_path(invoker.expects_path)
                }
              } else {
                fuchsia_unittest_component("${_comp_name}_component") {
                  deps = [ test_target ]
                  if (defined(invoker.extra_dep)) {
                    deps += [ invoker.extra_dep ]
                  }
                }
              }
            }

            demo_tests = [
              {
                label = alpha_label
                expects = true
              },
              {
                label = beta_label
                extra_dep = ":extra_includes"
              },
            ]

            comp_names = []
            foreach(item, demo_tests) {
              _name = "demo_${item.label}_test"
              demo_test_component(item.label) {
                component_name = _name
                if (defined(item.expects) && item.expects) {
                  expects_path = "expects/${item.label}.json5"
                }
                if (defined(item.extra_dep)) {
                  extra_dep = item.extra_dep
                }
              }
              comp_names += [ _name ]
            }

            fuchsia_test_package("demo-tests") {
              visibility = [ ":demo_vis_only_test" ]
              assert_no_deps = [ ":demo_forbidden_test" ]
              test_components = []
              foreach(c, comp_names) {
                test_components += [ ":${c}_component" ]
              }
              deps = [ "//src/demo/pkg:explicit_pkg_dep($host_toolchain)" ]
              deps -= [ ":demo_subtracted_test" ]
            }
            """
        )
        refs = pcl.expand_gn_local_label_refs(gn_src, pkg_dir="src/demo/pkg")
        self.assertIn("demo_alpha_test", refs)
        self.assertIn("demo_beta_test", refs)
        self.assertIn("extra_includes", refs)
        self.assertIn("demo_alpha_test_component", refs)
        self.assertIn("demo_beta_test_component", refs)
        self.assertIn("explicit_pkg_dep", refs)
        self.assertNotIn("demo_unused_test", refs)
        self.assertNotIn("demo_vis_only_test", refs)
        self.assertNotIn("demo_forbidden_test", refs)
        self.assertNotIn("demo_subtracted_test", refs)
        self.assertNotIn("demo-tests", refs)

    def test_expand_gn_local_label_refs_same_pkg_gni_and_forward_vars(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            pkg = os.path.join(tmpdir, "src/demo/pkg")
            os.makedirs(pkg)
            with open(
                os.path.join(pkg, "helpers.gni"), "w", encoding="utf-8"
            ) as f:
                f.write(
                    textwrap.dedent(
                        """\
                        shared_items = [ "one", "two" ]
                        template("wrap_unit") {
                          fuchsia_unittest_component("${target_name}_comp") {
                            forward_variables_from(invoker, [ "deps" ])
                          }
                        }
                        """
                    )
                )
            gn_src = textwrap.dedent(
                """\
                import("helpers.gni")
                foreach(it, shared_items) {
                  wrap_unit(it) {
                    deps = [ ":mod_${it}_test" ]
                  }
                }
                """
            )
            refs = pcl.expand_gn_local_label_refs(
                gn_src, pkg_dir="src/demo/pkg", workdir=tmpdir
            )
            self.assertEqual(refs, {"mod_one_test", "mod_two_test"})

    def test_cq_reachability_interpolated_pre_sentinel_template_ref(self):
        script = os.path.join(
            os.path.dirname(os.path.abspath(__file__)), "cq_reachability.sh"
        )
        with tempfile.TemporaryDirectory() as tmpdir:

            def write(rel, content):
                full = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(textwrap.dedent(content))

            subprocess.run(["git", "init", "-q", tmpdir], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "test.local"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )
            write("build/bazel/rules/testing/fx_test.bzl", "")
            write("build/bazel/bazel_test_suite.gni", "# exclude_tests\n")
            write(
                "src/demo/BUILD.gn",
                """\
                group("tests") {
                  testonly = true
                  deps = [ "pkg:tests" ]
                }
                """,
            )
            write(
                "src/demo/pkg/BUILD.gn",
                """\
                group("tests") {
                  testonly = true
                }
                """,
            )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-qm", "init"], check=True
            )

            write(
                "src/demo/pkg/BUILD.bazel",
                """\
                load("//build/bazel/rules/cc:fx_cc_test_binary.bzl", "fx_cc_test_binary")

                fx_cc_test_binary(
                    name = "demo_wired_test",
                    srcs = ["wired_test.cc"],
                )

                fx_cc_test_binary(
                    name = "demo_orphan_test",
                    srcs = ["orphan_test.cc"],
                )
                """,
            )
            write(
                "src/demo/pkg/BUILD.gn",
                """\
                wired_label = "wired"

                template("demo_comp") {
                  test_target = ":demo_${target_name}_test"
                  fuchsia_unittest_component("${target_name}_component") {
                    deps = [ test_target ]
                  }
                }

                items = [
                  {
                    label = wired_label
                  },
                ]

                foreach(it, items) {
                  demo_comp(it.label) {
                  }
                }

                group("tests") {
                  testonly = true
                  deps = [ ":wired_component" ]
                }

                ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                cc_test_executable("demo_wired_test") {
                  sources = [ "wired_test.cc" ]
                }
                cc_test_executable("demo_orphan_test") {
                  sources = [ "orphan_test.cc" ]
                }
                """,
            )
            env = dict(os.environ)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)
            env.pop("PLANTER_CHANGE_BASE", None)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/demo/pkg"
            env["PLANTER_TARGET_DIRS"] = "src/demo/pkg"
            env["PLANTER_SKIP_BUILD"] = "1"
            res = subprocess.run(
                ["bash", script],
                cwd=tmpdir,
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            found = [
                f
                for f in json.loads(res.stdout)
                if f["category"] == "orphaned_test_target"
            ]
            self.assertEqual(
                [f["message"].split("'")[1] for f in found],
                [":demo_orphan_test"],
            )

    def test_gni_template_injected_target_allows_subpackages_visibility(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        vis_audit_sh = os.path.join(checks_dir, "visibility_audit.sh")
        with tempfile.TemporaryDirectory() as tmpdir:
            subprocess.run(["git", "init", "-q", tmpdir], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "test-user"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )
            with open(os.path.join(tmpdir, ".gitignore"), "w") as f:
                f.write("/vendor/\n")
            pkg_dir = os.path.join(tmpdir, "src/example/service")
            consumer_dir = os.path.join(tmpdir, "src/consumer")
            os.makedirs(pkg_dir)
            os.makedirs(consumer_dir)
            with open(os.path.join(pkg_dir, "package.gni"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        template("_private_only") {
                          group(target_name) {
                            deps = [ "//src/example/service:private_tmpl_dep" ]
                          }
                        }

                        template("service_package") {
                          fuchsia_package(target_name) {
                            deps = [
                              "//src/example/service:pkg_config",
                              "//src/example/service:narrow_orig",
                            ]
                            deps -= [ "//src/example/service:removed_dep" ]
                          }
                        }
                        """
                    )
                )
            with open(os.path.join(pkg_dir, "BUILD.gn"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        fuchsia_component("pkg_config") {
                          manifest = "meta/pkg_config.cml"
                        }
                        source_set("unreferenced_lib") {}
                        source_set("private_tmpl_dep") {}
                        source_set("removed_dep") {}
                        source_set("vendor_tmpl_dep") {}
                        source_set("narrow_orig") {
                          visibility = [ "//src/consumer:*" ]
                        }
                        """
                    )
                )
            with open(os.path.join(consumer_dir, "BUILD.gn"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        import("//src/example/service/package.gni")
                        service_package("app") {}
                        """
                    )
                )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "base"], check=True
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    tmpdir,
                    "update-ref",
                    "refs/remotes/origin/main",
                    "HEAD",
                ],
                check=True,
            )

            vg = os.path.join(tmpdir, rl.VG_ROOT)
            os.makedirs(os.path.join(vg, "tmpl"))
            subprocess.run(["git", "init", "-q", vg], check=True)
            with open(os.path.join(vg, "tmpl/pkg.gni"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        template("vendor_pkg") {
                          group(target_name) {
                            deps = [ "//src/example/service:vendor_tmpl_dep" ]
                          }
                        }
                        """
                    )
                )

            with open(os.path.join(pkg_dir, "BUILD.gn"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                        fuchsia_component("pkg_config") {
                          visibility = [ "//*" ]
                        }
                        source_set("unreferenced_lib") {
                          visibility = [ "//*" ]
                        }
                        source_set("private_tmpl_dep") {
                          visibility = [ "//*" ]
                        }
                        source_set("removed_dep") {
                          visibility = [ "//*" ]
                        }
                        source_set("vendor_tmpl_dep") {
                          visibility = [ "//*" ]
                        }
                        source_set("narrow_orig") {
                          visibility = [ "//*" ]
                        }
                        """
                    )
                )
            with open(os.path.join(pkg_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
                        load("//build/bazel/rules/components:fx_component.bzl", "fx_component")

                        fx_component(
                            name = "pkg_config",
                            visibility = ["//:__subpackages__"],
                        )
                        fx_cc_library(
                            name = "unreferenced_lib",
                            visibility = ["//:__subpackages__"],
                        )
                        fx_cc_library(
                            name = "private_tmpl_dep",
                            visibility = ["//:__subpackages__"],
                        )
                        fx_cc_library(
                            name = "removed_dep",
                            visibility = ["//:__subpackages__"],
                        )
                        fx_cc_library(
                            name = "vendor_tmpl_dep",
                            visibility = ["//:__subpackages__"],
                        )
                        fx_cc_library(
                            name = "narrow_orig",
                            visibility = ["//:__subpackages__"],
                        )
                        """
                    )
                )

            env = dict(os.environ)
            env["PLANTER_WORKDIR"] = tmpdir
            env["PLANTER_TARGET_DIR"] = "src/example/service"
            env["PLANTER_SKIP_FETCH"] = "1"
            env["PLANTER_SKIP_DIFF_COVERAGE"] = "1"
            env.pop("PLANTER_CHANGED_FILES", None)
            env.pop("PLANTER_RESOLVED_CHANGE_BASE", None)

            va_out = subprocess.check_output([vis_audit_sh], env=env, text=True)
            findings = json.loads(va_out)
            disguised_targets = sorted(
                re.search(r"Target '([^']+)'", f["message"]).group(1)
                for f in findings
                if f.get("category") == "disguised_public_visibility"
            )
            self.assertEqual(
                disguised_targets,
                [
                    "narrow_orig",
                    "private_tmpl_dep",
                    "removed_dep",
                    "unreferenced_lib",
                    "vendor_tmpl_dep",
                ],
                findings,
            )

            # Keeping narrow visibility on pkg_config must remain valid (not forced wide).
            with open(os.path.join(pkg_dir, "BUILD.bazel"), "w") as f:
                f.write(
                    textwrap.dedent(
                        """
                        load("//build/bazel/rules/components:fx_component.bzl", "fx_component")

                        fx_component(
                            name = "pkg_config",
                            visibility = ["//src/consumer:__pkg__"],
                        )
                        """
                    )
                )
            va_out_narrow = subprocess.check_output(
                [vis_audit_sh], env=env, text=True
            )
            narrow_errors = [
                f
                for f in json.loads(va_out_narrow)
                if f.get("severity", "").lower() != "info"
            ]
            self.assertEqual(narrow_errors, [], narrow_errors)

    def test_gn_format_stale_prebuilt_downgrades_to_info_when_pinned_passes(
        self,
    ):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        gn_format_sh = os.path.join(checks_dir, "gn_format.sh")
        with tempfile.TemporaryDirectory() as tmpdir:
            iso_tmp = os.path.join(tmpdir, "iso_tmp")
            os.makedirs(iso_tmp, exist_ok=True)
            repo = os.path.join(tmpdir, "repo")
            os.makedirs(repo, exist_ok=True)

            def git(*args):
                return subprocess.check_output(
                    ["git", "-C", repo, *args], text=True
                ).strip()

            def write(rel, content, executable=False):
                full = os.path.join(repo, rel)
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(content)
                if executable:
                    os.chmod(full, 0o755)

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")
            write(".gitignore", "/prebuilt/\n/.jiri_root/\n")
            write(
                "manifests/jiri.lock",
                json.dumps(
                    [
                        {
                            "package": "gn/gn/linux-amd64",
                            "version": "git_revision:2222222222223333333333334444444444445555",
                        }
                    ]
                )
                + "\n",
            )
            write("src/pkg/BUILD.gn", 'group("pkg") {\n  deps = []\n}\n')
            git("add", ".")
            git("commit", "-q", "-m", "base")
            base_rev = git("rev-parse", "HEAD")

            # Local GN prebuilt is stale relative to manifests/jiri.lock.
            write(
                os.path.join(
                    "prebuilt", "third_party", "gn", "linux-x64", "gn"
                ),
                (
                    "#!/usr/bin/env python3\n"
                    "import sys\n"
                    "if '--version' in sys.argv:\n"
                    "    print('2673 (111111111111)')\n"
                    "    sys.exit(0)\n"
                    "sys.exit(0)\n"
                ),
                executable=True,
            )
            write("src/pkg/BUILD.gn", 'group("pkg") {\n  deps = [ ":a" ]\n}\n')

            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env = dict(
                base_env,
                TMPDIR=iso_tmp,
                PLANTER_WORKDIR=repo,
                PLANTER_TARGET_DIR="src/pkg",
                PLANTER_TARGET_DIRS="src/pkg",
                PLANTER_CHANGE_BASE=base_rev,
            )

            # (1) CIPD export succeeds with pinned GN passing `format --dry-run`
            # -> `stale_gn_prebuilt` is non-blocking INFO and no error is emitted.
            write(
                ".jiri_root/bin/cipd",
                (
                    "#!/usr/bin/env python3\n"
                    "import os, sys\n"
                    "root = sys.argv[sys.argv.index('-root') + 1]\n"
                    "gn_path = os.path.join(root, 'gn')\n"
                    "with open(gn_path, 'w') as f:\n"
                    "    f.write('#!/usr/bin/env python3\\n')\n"
                    "    f.write('import sys\\n')\n"
                    "    f.write(\"if '--version' in sys.argv: print('2674 (222222222222)'); sys.exit(0)\\n\")\n"
                    "    f.write('sys.exit(0)\\n')\n"
                    "os.chmod(gn_path, 0o755)\n"
                ),
                executable=True,
            )
            out_clean = json.loads(
                subprocess.check_output(
                    ["bash", gn_format_sh], env=env, text=True
                )
            )
            self.assertEqual(len(out_clean), 1, out_clean)
            self.assertEqual(out_clean[0]["category"], "stale_gn_prebuilt")
            self.assertEqual(out_clean[0]["severity"], "info")

            # (2) Pinned GN reports formatting drift (exit 2)
            # -> both `stale_gn_prebuilt` and `gn_format` are blocking ERRORs.
            iso_tmp_drift = os.path.join(tmpdir, "iso_tmp_drift")
            os.makedirs(iso_tmp_drift, exist_ok=True)
            write(
                ".jiri_root/bin/cipd",
                (
                    "#!/usr/bin/env python3\n"
                    "import os, sys\n"
                    "root = sys.argv[sys.argv.index('-root') + 1]\n"
                    "gn_path = os.path.join(root, 'gn')\n"
                    "with open(gn_path, 'w') as f:\n"
                    "    f.write('#!/usr/bin/env python3\\n')\n"
                    "    f.write('import sys\\n')\n"
                    "    f.write(\"if '--version' in sys.argv: print('2674 (222222222222)'); sys.exit(0)\\n\")\n"
                    "    f.write(\"if 'format' in sys.argv: sys.exit(2)\\n\")\n"
                    "    f.write('sys.exit(0)\\n')\n"
                    "os.chmod(gn_path, 0o755)\n"
                ),
                executable=True,
            )
            out_drift = json.loads(
                subprocess.check_output(
                    ["bash", gn_format_sh],
                    env=dict(env, TMPDIR=iso_tmp_drift),
                    text=True,
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "stale_gn_prebuilt"
                    and f["severity"] == "error"
                    for f in out_drift
                ),
                out_drift,
            )
            self.assertTrue(
                any(
                    f["category"] == "gn_format" and f["severity"] == "error"
                    for f in out_drift
                ),
                out_drift,
            )

            # (3) CIPD export fails even though stale local GN exits 0
            # -> `stale_gn_prebuilt` stays a blocking ERROR because pinned GN
            # could not be verified.
            iso_tmp_fail = os.path.join(tmpdir, "iso_tmp_fail")
            os.makedirs(iso_tmp_fail, exist_ok=True)
            write(
                ".jiri_root/bin/cipd",
                "#!/usr/bin/env bash\nexit 1\n",
                executable=True,
            )
            out_unverified = json.loads(
                subprocess.check_output(
                    ["bash", gn_format_sh],
                    env=dict(env, TMPDIR=iso_tmp_fail),
                    text=True,
                )
            )
            self.assertEqual(len(out_unverified), 1, out_unverified)
            self.assertEqual(out_unverified[0]["category"], "stale_gn_prebuilt")
            self.assertEqual(out_unverified[0]["severity"], "error")

    def test_orig_gn_visibility_local_vars_and_templates(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        vis_audit_sh = os.path.join(checks_dir, "visibility_audit.sh")

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> str:
                return subprocess.check_output(
                    ["git", "-C", tmpdir, *args], text=True
                ).strip()

            def write(rel: str, content: str) -> None:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(content)

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")

            write(
                "zircon/system/ulib/demo/rust/ffi/BUILD.gn",
                '_base_vis = [ ":*", "//zircon/system/ulib/demo:*" ]\n'
                '_visibility = _base_vis + [ "//zircon/system/ulib/demo/alt:*" ]\n'
                '_wildcard_vis = [ "*" ]\n'
                'template("local_restricted") {\n'
                "  source_set(target_name) {\n"
                "    visibility = _visibility\n"
                "  }\n"
                "}\n"
                'template("local_passthrough") {\n'
                "  source_set(target_name) {\n"
                "    if (defined(invoker.visibility)) {\n"
                "      visibility = invoker.visibility\n"
                "    }\n"
                "  }\n"
                "}\n"
                'source_set("ffi") {\n'
                '  public = [ "ffi.h" ]\n'
                "  visibility = _visibility\n"
                "}\n"
                'source_set("extended") {\n'
                "  visibility = _base_vis\n"
                "  if (is_fuchsia) {\n"
                '    visibility += [ "//zircon/system/ulib/demo/extra:*" ]\n'
                "  }\n"
                "}\n"
                'source_set("imported_restricted") {\n'
                "  visibility = some_imported_visibility\n"
                "}\n"
                'source_set("wildcard_via_var") {\n'
                "  visibility = _wildcard_vis\n"
                "}\n"
                'local_restricted("via_tmpl_restricted") {\n'
                '  sources = [ "a.cc" ]\n'
                "}\n"
                'local_passthrough("via_tmpl_open") {\n'
                '  sources = [ "b.cc" ]\n'
                "}\n"
                'source_set("default_open") {\n'
                '  sources = [ "c.cc" ]\n'
                "}\n",
            )
            write(
                "zircon/system/ulib/demo/file_vis/BUILD.gn",
                'visibility = [ ":*" ]\n'
                'source_set("inherits_file_vis") {\n'
                '  sources = [ "a.cc" ]\n'
                "}\n"
                'source_set("overrides_open") {\n'
                '  visibility = [ "*" ]\n'
                '  sources = [ "b.cc" ]\n'
                "}\n",
            )
            write(
                "zircon/system/ulib/demo/BUILD.bazel",
                'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                "fx_cc_library(\n"
                '    name = "demo",\n'
                '    deps = ["//zircon/system/ulib/demo/rust/ffi:ffi"],\n'
                ")\n",
            )
            write(
                "zircon/system/ulib/demo/alt/BUILD.gn",
                'source_set("alt") {\n'
                '  deps = [ "//zircon/system/ulib/demo/rust/ffi:ffi" ]\n'
                "}\n",
            )
            git("add", ".")
            git("commit", "-q", "-m", "base")

            pkg = "zircon/system/ulib/demo/rust/ffi"
            gn_scopes = rl.get_orig_gn_visibility_scopes(
                tmpdir, pkg, change_base="HEAD"
            )
            self.assertEqual(
                gn_scopes.get("ffi"),
                [
                    (pkg, "pkg"),
                    ("zircon/system/ulib/demo", "pkg"),
                    ("zircon/system/ulib/demo/alt", "pkg"),
                ],
            )
            self.assertEqual(
                gn_scopes.get("extended"),
                [
                    (pkg, "pkg"),
                    ("zircon/system/ulib/demo", "pkg"),
                    ("zircon/system/ulib/demo/extra", "pkg"),
                ],
            )
            self.assertEqual(
                gn_scopes.get("via_tmpl_restricted"), gn_scopes.get("ffi")
            )
            self.assertNotIn("imported_restricted", gn_scopes)
            self.assertNotIn("wildcard_via_var", gn_scopes)
            self.assertNotIn("via_tmpl_open", gn_scopes)
            self.assertNotIn("default_open", gn_scopes)

            unrestricted = rl.get_orig_gn_unrestricted_targets(
                tmpdir, pkg, change_base="HEAD"
            )
            self.assertNotIn("ffi", unrestricted)
            self.assertNotIn("extended", unrestricted)
            self.assertNotIn("imported_restricted", unrestricted)
            self.assertNotIn("via_tmpl_restricted", unrestricted)
            self.assertIn("wildcard_via_var", unrestricted)
            self.assertIn("via_tmpl_open", unrestricted)
            self.assertIn("default_open", unrestricted)

            file_vis_pkg = "zircon/system/ulib/demo/file_vis"
            self.assertEqual(
                rl.get_orig_gn_visibility_scopes(
                    tmpdir, file_vis_pkg, change_base="HEAD"
                ).get("inherits_file_vis"),
                [(file_vis_pkg, "pkg")],
            )
            file_vis_unrestricted = rl.get_orig_gn_unrestricted_targets(
                tmpdir, file_vis_pkg, change_base="HEAD"
            )
            self.assertNotIn("inherits_file_vis", file_vis_unrestricted)
            self.assertIn("overrides_open", file_vis_unrestricted)

            # End-to-end visibility_audit: narrow visibility on `ffi` (which used
            # `visibility = _visibility` in GN) must NOT trigger
            # `visibility_tightened_from_gn`.
            write(
                f"{pkg}/BUILD.bazel",
                'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                "fx_cc_library(\n"
                '    name = "ffi",\n'
                '    hdrs = ["ffi.h"],\n'
                "    visibility = [\n"
                '        "//zircon/system/ulib/demo:__pkg__",\n'
                '        "//zircon/system/ulib/demo/alt:__pkg__",\n'
                "    ],\n"
                ")\n",
            )
            base_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env = dict(
                base_env,
                PLANTER_WORKDIR=tmpdir,
                PLANTER_TARGET_DIR=pkg,
                PLANTER_CHANGE_BASE="HEAD",
                PLANTER_SKIP_DIFF_COVERAGE="1",
            )
            out = json.loads(
                subprocess.check_output(
                    ["bash", vis_audit_sh], env=env, text=True
                )
            )
            self.assertEqual(
                [f for f in out if f.get("severity") == "error"], [], out
            )

    def test_expand_gn_local_label_refs_respects_target_dep_subtraction(self):
        gn_text = (
            'group("tests") {\n'
            '  deps = [ ":kept_test", ":dropped_test" ]\n'
            '  deps -= [ ":dropped_test" ]\n'
            "}\n"
        )
        refs = pcl.expand_gn_local_label_refs(gn_text, pkg_dir="src/demo")
        self.assertIn("kept_test", refs)
        self.assertNotIn("dropped_test", refs)

        scalar_gn = (
            'fuchsia_test_component("c") {\n'
            '  binary = ":default_bin"\n'
            "  if (is_debug) {\n"
            '    binary = ":debug_bin"\n'
            "  }\n"
            "}\n"
        )
        scalar_refs = pcl.expand_gn_local_label_refs(
            scalar_gn, pkg_dir="src/demo"
        )
        self.assertEqual(scalar_refs, {"default_bin", "debug_bin"})

    def test_run_checks_disputable_branch_rejects_genuine_review_diff_error(
        self,
    ):
        run_checks_path = os.path.join(
            os.path.dirname(os.path.abspath(__file__)),
            "..",
            "tools",
            "run_checks.sh",
        )
        with open(run_checks_path, encoding="utf-8") as fh:
            src = fh.read()
        self.assertNotIn("missing_agg_findings\n            or all(", src)
        self.assertIn(
            "_is_missing_agg_disputable_finding(f, blocking_findings)\n"
            "            or _is_disputable_review_diff_finding(f, workdir)",
            src,
        )

    def test_bazel_test_kind_and_test_kinds_selection(self):
        def parse_expr(src):
            return ast.parse(src, mode="eval").body

        self.assertEqual(pcl.bazel_test_kind("fx_bootfs_test"), "bootfs")
        self.assertEqual(pcl.bazel_test_kind("fx_test"), "device")
        self.assertEqual(pcl.bazel_test_kind("fx_unittest_package"), "device")
        self.assertEqual(pcl.bazel_test_kind("fuzzer_package"), "device")
        self.assertEqual(pcl.bazel_test_kind("python_mobly_test"), "e2e")
        self.assertEqual(pcl.bazel_test_kind("emulator_go_test"), "e2e")
        self.assertEqual(pcl.bazel_test_kind("host_test"), "host")
        self.assertEqual(pcl.bazel_test_kind("host_rustc_test"), "host")
        self.assertEqual(
            pcl.bazel_test_kind(
                "host_test", tags_node=parse_expr('["fuchsia:e2e"]')
            ),
            "e2e",
        )
        self.assertEqual(
            pcl.bazel_test_kind(
                "host_go_test", tags_node=parse_expr('["manual"] + [E2E_TAG]')
            ),
            "e2e",
        )
        self.assertEqual(
            pcl.bazel_test_kind(
                "host_test",
                envs_node=parse_expr(
                    '["//build/testing/environments:aemu_env"]'
                ),
            ),
            "host",
        )
        self.assertEqual(
            pcl.bazel_test_kind(
                "host_test",
                tags_node=parse_expr(
                    'select({"//conditions:default": [E2E_TAG]})'
                ),
                envs_node=parse_expr(
                    '["//build/testing/environments:aemu_env"]'
                ),
            ),
            "e2e",
        )
        self.assertTrue(
            pcl.bazel_ast_has_device_environments(
                parse_expr('["//build/testing/environments:aemu_env"]')
            )
        )
        self.assertTrue(
            pcl.bazel_ast_has_device_environments(
                parse_expr(
                    'select({"//conditions:default": [emu_env]}) + [linux_env]'
                )
            )
        )
        self.assertFalse(
            pcl.bazel_ast_has_device_environments(
                parse_expr('["//build/testing/environments:linux_env"]')
            )
        )
        self.assertFalse(
            pcl.bazel_ast_has_device_environments(
                parse_expr('[":custom_service_account_env"]')
            )
        )
        self.assertTrue(
            pcl.bazel_ast_has_tag(
                parse_expr('["manual"] + [E2E_TAG]'), "manual"
            )
        )
        self.assertEqual(
            pcl.bazel_test_kind(
                "host_test",
                envs_node=parse_expr(
                    '["//build/testing/environments:linux_env"]'
                ),
            ),
            "host",
        )
        self.assertEqual(
            pcl.bazel_test_kind(
                "host_test",
                envs_node=parse_expr('[":custom_service_account_env"]'),
            ),
            "host",
        )
        # ffx_e2e_test matches ffx_e2e_test.bzl's live E2E_TAG behavior.
        self.assertEqual(pcl.bazel_test_kind("ffx_e2e_test"), "host")
        self.assertEqual(
            pcl.bazel_test_kind(
                "ffx_e2e_test", tags_node=parse_expr("[E2E_TAG]")
            ),
            "e2e",
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            bzl = os.path.join(
                tmpdir, "src/developer/ffx/lib/e2e_emu/ffx_e2e_test.bzl"
            )
            os.makedirs(os.path.dirname(bzl))
            with open(bzl, "w", encoding="utf-8") as fh:
                fh.write(
                    'load("//build/bazel/rules/host_tests:test_tags.bzl", "E2E_TAG")\n'
                )
            self.assertEqual(
                pcl.bazel_test_kind("ffx_e2e_test", workdir=tmpdir), "e2e"
            )

        gn = textwrap.dedent(
            """\
            bazel_test_suite("default_suite") {
              tests = [ "//src/..." ]
            }

            bazel_test_suite("e2e_suite") {
              tests = [ "//src/e2e/..." ]
              test_kinds = [ "e2e" ]
            }

            bazel_test_suite("no_bootfs_suite") {
              tests = [ "//src/bringup/..." ]
              test_kinds = [ "device", "host" ]
            }

            bazel_test_suite("bootfs_suite") {
              tests = [ "//src/bringup/bin/foo:my_bootfs_test" ]
              test_kinds = [ "bootfs" ]
            }

            bazel_test_suite("minus_suite") {
              tests = [ "//src/minus/..." ]
              test_kinds = [ "bootfs", "device", "host" ]
              test_kinds -= [ "bootfs" ]
              if (is_asan) {
                test_kinds -= [ "device" ]
              }
            }

            bazel_test_suite("cond_only_suite") {
              tests = [ "//src/cond/..." ]
              if (enable_e2e) {
                test_kinds += [ "e2e" ]
              }
            }

            bazel_test_suite("quoted_braces_suite") {
              tests = [ "//src/quoted/..." ]
              metadata = [ "{ test_kinds = [ \"e2e\" ] }" ]
              test_kinds = [ "device" ]
            }
            """
        )
        groups = pcl.parse_bazel_test_pattern_groups(gn, "src/BUILD.gn")
        by_name = {g.name: g for g in groups}
        self.assertEqual(
            by_name["default_suite"].test_kinds, ("bootfs", "device", "host")
        )
        self.assertEqual(by_name["e2e_suite"].test_kinds, ("e2e",))
        self.assertEqual(
            by_name["no_bootfs_suite"].test_kinds, ("device", "host")
        )
        self.assertEqual(by_name["bootfs_suite"].test_kinds, ("bootfs",))
        self.assertEqual(by_name["minus_suite"].test_kinds, ("device", "host"))
        self.assertEqual(
            by_name["cond_only_suite"].test_kinds,
            ("bootfs", "device", "host", "e2e"),
        )
        self.assertEqual(by_name["quoted_braces_suite"].test_kinds, ("device",))

        # Default suite skips E2E tests even with no exclude_tests.
        self.assertEqual(
            pcl.bazel_test_selection(
                [by_name["default_suite"]],
                "//src/foo:mobly_test",
                test_kind="e2e",
            ),
            ([], []),
        )
        self.assertEqual(
            pcl.bazel_test_selection(
                [by_name["default_suite"], by_name["e2e_suite"]],
                "//src/e2e/foo:mobly_test",
                test_kind="e2e",
            ),
            ([by_name["e2e_suite"]], []),
        )
        self.assertEqual(
            pcl.bazel_test_selection(
                [by_name["e2e_suite"]],
                "//src/e2e/foo:unit_test",
                test_kind="host",
            ),
            ([], []),
        )
        # Area suite with test_kinds = ["device", "host"] skips bootfs tests.
        self.assertEqual(
            pcl.bazel_test_selection(
                [by_name["no_bootfs_suite"]],
                "//src/bringup/bin/foo:my_bootfs_test",
                test_kind="bootfs",
            ),
            ([], []),
        )
        self.assertEqual(
            pcl.bazel_test_selection(
                [by_name["no_bootfs_suite"], by_name["bootfs_suite"]],
                "//src/bringup/bin/foo:my_bootfs_test",
                test_kind="bootfs",
            ),
            ([by_name["bootfs_suite"]], []),
        )

        # nearest_bazel_test_suite_for_package respects test_kind.
        scoped_groups = (
            pcl.parse_bazel_test_pattern_groups(
                'bazel_test_suite("area") { tests = [ "//src/testing/..." ] }',
                "src/testing/BUILD.gn",
            )
            + pcl.parse_bazel_test_pattern_groups(
                'bazel_test_suite("e2e") {\n'
                '  tests = [ "//src/testing/e2e/sub/..." ]\n'
                '  test_kinds = [ "e2e" ]\n'
                "}\n",
                "src/testing/e2e/BUILD.gn",
            )
            + pcl.parse_bazel_test_pattern_groups(
                'bazel_test_suite("bazel_tests") {\n'
                '  tests = [ "//src/bringup/..." ]\n'
                '  test_kinds = [ "device", "host" ]\n'
                "}\n"
                'bazel_test_suite("bazel_bootfs_tests") {\n'
                '  tests = [ "//src/bringup/bin/a:t" ]\n'
                '  test_kinds = [ "bootfs" ]\n'
                "}\n",
                "src/bringup/BUILD.gn",
            )
        )
        self.assertEqual(
            pcl.nearest_bazel_test_suite_for_package(
                scoped_groups, "src/testing/e2e/sub/pkg", test_kind="e2e"
            ).name,
            "e2e",
        )
        self.assertIsNone(
            pcl.nearest_bazel_test_suite_for_package(
                scoped_groups, "src/testing/other/pkg", test_kind="e2e"
            )
        )
        self.assertEqual(
            pcl.nearest_bazel_test_suite_for_package(
                scoped_groups, "src/bringup/bin/b", test_kind="bootfs"
            ).name,
            "bazel_bootfs_tests",
        )
        # Non-covering product/specific E2E ancestor suites must not match
        # unrelated sibling E2E packages.
        non_covering_e2e = pcl.parse_bazel_test_pattern_groups(
            'bazel_test_suite("bazel_tests") { tests = [ "//src/tests/..." ] }\n'
            'bazel_test_suite("bazel_e2e_tests") {\n'
            '  tests = [ "//src/tests/disable_shell/..." ]\n'
            '  test_kinds = [ "e2e" ]\n'
            "}\n",
            "src/tests/BUILD.gn",
        ) + pcl.parse_bazel_test_pattern_groups(
            'bazel_test_suite("ffx_log_e2e_tests") {\n'
            '  tests = [ "//src/developer/ffx/plugins/log/tests/e2e:ffx_log_e2e_test" ]\n'
            '  test_kinds = [ "e2e" ]\n'
            "}\n",
            "src/developer/BUILD.gn",
        )
        self.assertIsNone(
            pcl.nearest_bazel_test_suite_for_package(
                non_covering_e2e,
                "src/tests/end_to_end/snapshot",
                test_kind="e2e",
            )
        )
        self.assertIsNone(
            pcl.nearest_bazel_test_suite_for_package(
                non_covering_e2e,
                "src/developer/ffx/tests/e2e",
                test_kind="e2e",
            )
        )

    def test_cq_reachability_test_kinds_e2e_and_bootfs(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        cq_sh = os.path.join(checks_dir, "cq_reachability.sh")
        with tempfile.TemporaryDirectory() as tmpdir:

            def write(rel, content):
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(textwrap.dedent(content))

            def run_cq(target_dir):
                env = {
                    k: v
                    for k, v in os.environ.items()
                    if not k.startswith("PLANTER_")
                } | {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": target_dir,
                    "PLANTER_TARGET_DIRS": target_dir,
                    "PLANTER_CHANGE_BASE": base_sha,
                    "PLANTER_SKIP_BUILD": "1",
                }
                proc = subprocess.run(
                    ["bash", cq_sh],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                return json.loads(proc.stdout)

            subprocess.run(["git", "init", "-q", tmpdir], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.email", "t@example.com"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", tmpdir, "config", "user.name", "Test"],
                check=True,
            )
            write(
                "build/bazel/rules/testing/fx_test.bzl",
                "def fx_test(**kwargs): pass\n",
            )
            write(
                "src/testing/BUILD.gn",
                """
                group("tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/testing/..." ]
                }
                """,
            )
            write(
                "src/testing/end_to_end/foo/BUILD.gn",
                """
                python_mobly_test("foo_e2e_test") {
                  main_source = "foo.py"
                }
                """,
            )
            write(
                "src/bringup/BUILD.gn",
                """
                group("tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/bringup/..." ]
                  test_kinds = [ "device", "host" ]
                }
                """,
            )
            write(
                "src/bringup/bin/bar/BUILD.gn",
                """
                bootfs_test("bar_bootfs_test") {}
                """,
            )
            subprocess.run(["git", "-C", tmpdir, "add", "."], check=True)
            subprocess.run(
                ["git", "-C", tmpdir, "commit", "-q", "-m", "base"], check=True
            )
            base_sha = subprocess.check_output(
                ["git", "-C", tmpdir, "rev-parse", "HEAD"], text=True
            ).strip()

            # 1. E2E test under default-test_kinds area suite (no exclude_tests)
            # must be flagged as unexported and recommend test_kinds = ["e2e"]
            # instead of adding it to exclude_tests.
            os.remove(
                os.path.join(tmpdir, "src/testing/end_to_end/foo/BUILD.gn")
            )
            write(
                "src/testing/end_to_end/foo/BUILD.bazel",
                """
                load("//build/bazel/rules/host_tests:python_mobly_test.bzl", "python_mobly_test")

                python_mobly_test(
                    name = "foo_e2e_test",
                    environments = ["//build/testing/environments:aemu_env"],
                    main = "foo.py",
                )
                """,
            )
            findings = run_cq("src/testing/end_to_end/foo")
            self.assertEqual(
                [
                    f
                    for f in findings
                    if f["category"] == "orphaned_test_target"
                ],
                [],
                findings,
            )
            unexp = [
                f for f in findings if f["category"] == "unexported_bazel_test"
            ]
            self.assertEqual(len(unexp), 1, findings)
            self.assertIn('test_kinds = [ "e2e" ]', unexp[0]["remediation"])
            self.assertIn("do not add", unexp[0]["remediation"].lower())

            # 2. A wired per-package E2E suite when no ancestor E2E suite exists
            # exports the test cleanly and does not emit per_package_bazel_test_suite.
            write(
                "src/testing/end_to_end/foo/BUILD.gn",
                """
                import("//build/bazel/bazel_test_suite.gni")

                group("e2e_tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }

                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/testing/end_to_end/foo/..." ]
                  test_kinds = [ "e2e" ]
                }
                """,
            )
            findings = run_cq("src/testing/end_to_end/foo")
            self.assertEqual(
                [
                    f
                    for f in findings
                    if f["category"] == "unexported_bazel_test"
                ],
                [],
                findings,
            )
            self.assertEqual(
                [
                    f
                    for f in findings
                    if f["category"] == "per_package_bazel_test_suite"
                ],
                [],
                findings,
            )

            # 3a. A non-covering sibling E2E ancestor suite does not reject a
            # wired per-package E2E suite.
            write(
                "src/testing/end_to_end/BUILD.gn",
                """
                group("e2e_tests") {
                  testonly = true
                  deps = [ ":bazel_e2e_tests" ]
                }
                bazel_test_suite("bazel_e2e_tests") {
                  tests = [ "//src/testing/end_to_end/other/..." ]
                  test_kinds = [ "e2e" ]
                }
                """,
            )
            findings = run_cq("src/testing/end_to_end/foo")
            self.assertEqual(
                [
                    f
                    for f in findings
                    if f["category"] == "per_package_bazel_test_suite"
                ],
                [],
                findings,
            )

            # 3b. Once a covering ancestor E2E suite exists, a redundant
            # per-package E2E suite triggers per_package_bazel_test_suite.
            write(
                "src/testing/end_to_end/BUILD.gn",
                """
                group("e2e_tests") {
                  testonly = true
                  deps = [ ":bazel_e2e_tests" ]
                }
                bazel_test_suite("bazel_e2e_tests") {
                  tests = [ "//src/testing/end_to_end/..." ]
                  test_kinds = [ "e2e" ]
                }
                """,
            )
            findings = run_cq("src/testing/end_to_end/foo")
            per_pkg = [
                f
                for f in findings
                if f["category"] == "per_package_bazel_test_suite"
            ]
            self.assertEqual(len(per_pkg), 1, findings)
            self.assertIn("bazel_e2e_tests", per_pkg[0]["remediation"])
            self.assertIn('test_kinds = [ "e2e" ]', per_pkg[0]["remediation"])

            # Removing the per-package suite and wiring into the ancestor E2E suite
            # passes with zero unexported_bazel_test or per_package_bazel_test_suite.
            os.remove(
                os.path.join(tmpdir, "src/testing/end_to_end/foo/BUILD.gn")
            )
            write(
                "src/testing/end_to_end/BUILD.gn",
                """
                group("e2e_tests") {
                  testonly = true
                  deps = [ ":bazel_e2e_tests" ]
                }
                bazel_test_suite("bazel_e2e_tests") {
                  tests = [
                    "//src/testing/end_to_end/foo/...",
                    "//src/testing/end_to_end/other/...",
                  ]
                  test_kinds = [ "e2e" ]
                }
                """,
            )
            findings = run_cq("src/testing/end_to_end/foo")
            self.assertEqual(
                [
                    f
                    for f in findings
                    if f["category"]
                    in ("unexported_bazel_test", "per_package_bazel_test_suite")
                ],
                [],
                findings,
            )

            # 4. BootFS test under test_kinds = ["device", "host"] area suite
            # (no exclude_tests) is unexported until added to a bootfs suite.
            os.remove(os.path.join(tmpdir, "src/bringup/bin/bar/BUILD.gn"))
            write(
                "src/bringup/bin/bar/BUILD.bazel",
                """
                load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")

                fx_bootfs_test(
                    name = "bar_bootfs_test",
                    binary = ":bar_bin",
                )
                """,
            )
            findings = run_cq("src/bringup/bin/bar")
            unexp = [
                f for f in findings if f["category"] == "unexported_bazel_test"
            ]
            self.assertEqual(len(unexp), 1, findings)
            self.assertIn('test_kinds = [ "bootfs" ]', unexp[0]["remediation"])

            write(
                "src/bringup/BUILD.gn",
                """
                group("tests") {
                  testonly = true
                  deps = [ ":bazel_tests" ]
                }
                bazel_test_suite("bazel_tests") {
                  tests = [ "//src/bringup/..." ]
                  test_kinds = [ "device", "host" ]
                }
                group("bootfs_tests") {
                  testonly = true
                  deps = [ ":bazel_bootfs_tests" ]
                }
                bazel_test_suite("bazel_bootfs_tests") {
                  tests = [ "//src/bringup/bin/bar:bar_bootfs_test" ]
                  test_kinds = [ "bootfs" ]
                }
                """,
            )
            write(
                "src/bringup/tests/BUILD.gn",
                """
                group("tests") {
                  testonly = true
                  deps = [ "//src/bringup:bootfs_tests" ]
                }
                """,
            )
            findings = run_cq("src/bringup/bin/bar")
            self.assertEqual(
                [
                    f
                    for f in findings
                    if f["category"] == "unexported_bazel_test"
                ],
                [],
                findings,
            )

            # 5. Deleting BUILD.gn for an E2E test with an external GN caller
            # suggests a forwarding bazel_test_suite with test_kinds = ["e2e"].
            write(
                "src/testing/end_to_end/caller/BUILD.gn",
                """
                group("caller") {
                  testonly = true
                  deps = [ "//src/testing/end_to_end/foo:foo_e2e_test($host_toolchain)" ]
                }
                """,
            )
            findings = run_cq("src/testing/end_to_end/foo")
            del_findings = [
                f
                for f in findings
                if f["category"] == "deleted_gn_build_file_with_callers"
            ]
            self.assertEqual(len(del_findings), 1, findings)
            self.assertIn(
                'test_kinds = [ "e2e" ]', del_findings[0]["remediation"]
            )

            # 5b. Mixed E2E + non-E2E callers still emit test_kinds = ["e2e"]
            # when the sampled first target is E2E.
            write(
                "src/testing/end_to_end/foo/BUILD.bazel",
                """
                load("//build/bazel/rules/host_tests:python_mobly_test.bzl", "python_mobly_test")
                load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
                load("//build/bazel/rules/host_tests:test_tags.bzl", "E2E_TAG")

                python_mobly_test(
                    name = "foo_e2e_test",
                    environments = ["//build/testing/environments:aemu_env"],
                    main = "foo.py",
                )
                host_test(
                    name = "foo_unit_test",
                )
                host_test(
                    name = "foo_manual_e2e_test",
                    tags = ["manual"] + [E2E_TAG],
                )
                """,
            )
            write(
                "src/testing/end_to_end/caller/BUILD.gn",
                """
                group("caller") {
                  testonly = true
                  deps = [
                    "//src/testing/end_to_end/foo:foo_e2e_test($host_toolchain)",
                    "//src/testing/end_to_end/foo:foo_unit_test($host_toolchain)",
                  ]
                }
                """,
            )
            findings = run_cq("src/testing/end_to_end/foo")
            del_findings = [
                f
                for f in findings
                if f["category"] == "deleted_gn_build_file_with_callers"
            ]
            self.assertEqual(len(del_findings), 1, findings)
            self.assertIn(
                'test_kinds = [ "e2e" ]', del_findings[0]["remediation"]
            )
            # Compound `tags = ["manual"] + [E2E_TAG]` is recognized as manual
            # and does not emit unexported_bazel_test or orphaned_test_target.
            self.assertEqual(
                [
                    f
                    for f in findings
                    if f["category"]
                    in ("unexported_bazel_test", "orphaned_test_target")
                    and "foo_manual_e2e_test" in f["message"]
                ],
                [],
                findings,
            )
            # Dual-build sentinel BUILD.gn with unwired E2E test must not emit
            # orphaned_test_target for discoverable HOST_TEST_RULES.
            write(
                "src/testing/end_to_end/foo/BUILD.gn",
                """
                ## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##
                """,
            )
            write(
                "src/testing/end_to_end/BUILD.gn",
                """
                group("e2e_tests") {
                  testonly = true
                  deps = []
                }
                """,
            )
            findings = run_cq("src/testing/end_to_end/foo")
            self.assertEqual(
                [
                    f
                    for f in findings
                    if f["category"] == "orphaned_test_target"
                ],
                [],
                findings,
            )


if __name__ == "__main__":
    unittest.main()
