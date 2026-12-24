#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for commit_message_format.sh."""

import json
import os
import subprocess
import tempfile
import time
import unittest

SCRIPT = os.path.join(
    os.path.dirname(os.path.abspath(__file__)), "commit_message_format.sh"
)


def _git(repo: str, *args: str) -> str:
    return subprocess.check_output(
        ["git", "-C", repo, *args], text=True
    ).strip()


def _init_repo(tmpdir: str, files: dict[str, str], message: str) -> str:
    _git(tmpdir, "init", "-q")
    _git(tmpdir, "config", "user.email", "planter-test")
    _git(tmpdir, "config", "user.name", "Test User")
    for rel_path, content in files.items():
        full_path = os.path.join(tmpdir, rel_path)
        os.makedirs(os.path.dirname(full_path), exist_ok=True)
        with open(full_path, "w", encoding="utf-8") as f:
            f.write(content)
    _git(tmpdir, "add", ".")
    _git(tmpdir, "commit", "-q", "-m", "base")
    base_sha = _git(tmpdir, "rev-parse", "HEAD")
    return base_sha


def _run_commit_message_format(
    repo: str,
    base_sha: str,
    changed_files: list[str],
    target_dir: str = "",
) -> list[dict]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")}
    env.update(
        {
            "PLANTER_WORKDIR": repo,
            "PLANTER_CHANGE_BASE": base_sha,
            "PLANTER_RESOLVED_CHANGE_BASE": base_sha,
            "PLANTER_CHANGED_FILES": "\n".join(changed_files),
            "PLANTER_TARGET_DIR": target_dir,
        }
    )
    git_dir = _git(repo, "rev-parse", "--absolute-git-dir")
    with open(os.path.join(git_dir, "FETCH_HEAD"), "w") as fh:
        fh.write(base_sha + "\n")
    out = subprocess.run(
        ["bash", SCRIPT], env=env, capture_output=True, text=True, check=True
    )
    return json.loads(out.stdout)


class CommitMessageFormatTest(unittest.TestCase):
    def test_source_deletion_wording(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/foo/BUILD.gn": "",
                    "src/foo/lib.cc": "int foo() { return 0; }",
                },
                "base",
            )

            # Delete lib.cc and write new commit message
            _git(tmpdir, "rm", "src/foo/lib.cc")
            msg = """[bazel_migration] //src/foo

Delete lib.cc because it is unused dead code.

Test: fx lint
Change-Id: I1234567890
"""
            _git(tmpdir, "commit", "-q", "-m", msg)

            findings = _run_commit_message_format(
                tmpdir, base, ["src/foo/lib.cc"]
            )
            cats = [
                (f["category"], f.get("message", ""))
                for f in findings
                if f["category"] == "commit_body_unmentioned_source_fix"
            ]
            self.assertEqual(len(cats), 0, cats)

    def test_converted_rustc_staticlib_and_companion_headers_bmt(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/wlan/BUILD.gn": (
                        'rustc_staticlib("wlansoftmac-c") {\n'
                        '  sources = ["src/lib.rs"]\n'
                        '  public = ["c.h"]\n'
                        "}\n"
                    ),
                    "src/wlan/BUILD.bazel": (
                        'load("@rules_rust//rust:defs.bzl", "rust_static_library")\n\n'
                        "rust_static_library(\n"
                        '    name = "wlansoftmac-c",\n'
                        '    srcs = ["src/lib.rs"],\n'
                        ")\n"
                    ),
                },
                "base",
            )
            with open(
                os.path.join(tmpdir, "src/wlan/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n'
                    'load("//build/bazel/rules/rust:rustc_staticlib.bzl", "rustc_staticlib")\n\n'
                    "rustc_staticlib(\n"
                    '    name = "wlansoftmac-c",\n'
                    '    srcs = ["src/lib.rs"],\n'
                    ")\n\n"
                    "fx_cc_library(\n"
                    '    name = "wlansoftmac-c_headers",\n'
                    '    hdrs = ["c.h"],\n'
                    '    deps = [":wlansoftmac-c"],\n'
                    ")\n"
                )
            with open(
                os.path.join(tmpdir, "src/wlan/BUILD.gn"), "w", encoding="utf-8"
            ) as f:
                f.write(
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n\n"
                    'rustc_staticlib("wlansoftmac-c") {\n'
                    '  sources = ["src/lib.rs"]\n'
                    "}\n"
                )
            _git(tmpdir, "add", "src/wlan/BUILD.bazel", "src/wlan/BUILD.gn")
            msg = """[bazel_migration] //src/wlan

Convert wlansoftmac-c to rustc_staticlib synced via bazel2gn and add
the companion wlansoftmac-c_headers target for C++ consumers.

Test: fx bazel build --config=fuchsia_platform @//src/wlan:wlansoftmac-c
Test: fx lint
Bazel-Migration-Target: //src/wlan:wlansoftmac-c
Change-Id: I1234567890
"""
            _git(tmpdir, "commit", "-q", "-m", msg)
            findings = _run_commit_message_format(
                tmpdir, base, ["src/wlan/BUILD.bazel", "src/wlan/BUILD.gn"]
            )
            bmt_errors = [
                f
                for f in findings
                if f["category"]
                in (
                    "bazel_migration_target_not_migrated",
                    "missing_bazel_migration_target_footer",
                )
            ]
            self.assertEqual(bmt_errors, [], bmt_errors)

    def test_dead_code_build_gn_deletion_rejects_migrate_body(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/dead/BUILD.gn": 'group("dead") {}\n',
                },
                "base",
            )
            _git(tmpdir, "rm", "src/dead/BUILD.gn")
            bad_msg = """[bazel_migration] //src/dead

Migrate //src/dead from GN to Bazel.

Test: fx lint
Change-Id: I1234567890
"""
            _git(tmpdir, "commit", "-q", "-m", bad_msg)
            findings = _run_commit_message_format(
                tmpdir, base, ["src/dead/BUILD.gn"]
            )
            errs = [
                f
                for f in findings
                if f["category"] == "commit_body_claims_unmigrated_target"
                and f["severity"] == "error"
            ]
            self.assertEqual(len(errs), 1, findings)

            good_msg = """[bazel_migration] //src/dead

Delete unused src/dead/BUILD.gn because the package has no remaining GN
consumers and nothing is migrated to Bazel.

Test: fx lint
Change-Id: I1234567890
"""
            _git(tmpdir, "commit", "-q", "--amend", "-m", good_msg)
            findings2 = _run_commit_message_format(
                tmpdir, base, ["src/dead/BUILD.gn"]
            )
            errs2 = [
                f
                for f in findings2
                if f["category"] == "commit_body_claims_unmigrated_target"
            ]
            self.assertEqual(errs2, [], findings2)

    def test_plus_sign_in_target_labels(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "sdk/lib/stdcompat/test/BUILD.gn": 'config("stdcompat-c++-17") {}\n',
                },
                "base",
            )
            with open(
                os.path.join(tmpdir, "sdk/lib/stdcompat/test/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    'load("//build/bazel/rules:build_flags.bzl", "build_flags")\n\n'
                    'build_flags(name = "stdcompat-c++-17")\n'
                )
            with open(
                os.path.join(tmpdir, "sdk/lib/stdcompat/test/BUILD.gn"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n\n"
                    'config("stdcompat-c++-17") {}\n'
                )
            _git(
                tmpdir,
                "add",
                "sdk/lib/stdcompat/test/BUILD.bazel",
                "sdk/lib/stdcompat/test/BUILD.gn",
            )
            msg = """[bazel_migration][stdcompat] //sdk/lib/stdcompat/test

Migrate stdcompat-c++-17 config to BUILD.bazel and sync BUILD.gn via
bazel2gn.

Test: fx bazel build --config=fuchsia_platform @//sdk/lib/stdcompat/test:stdcompat-c++-17
Test: fx lint
Bazel-Migration-Target: //sdk/lib/stdcompat/test:stdcompat-c++-17
Change-Id: I1234567890
"""
            _git(tmpdir, "commit", "-q", "-m", msg)
            findings = _run_commit_message_format(
                tmpdir,
                base,
                [
                    "sdk/lib/stdcompat/test/BUILD.bazel",
                    "sdk/lib/stdcompat/test/BUILD.gn",
                ],
            )
            bad = [
                f
                for f in findings
                if f["category"] == "bazel_migration_target_footer_format"
            ]
            self.assertEqual(bad, [], findings)

    def test_canonical_verify_bazel2gn_footer_without_fx_lint(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/foo/BUILD.gn": 'source_set("foo") {}\n',
                },
                "base",
            )
            with open(
                os.path.join(tmpdir, "src/foo/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                    'fx_cc_library(name = "foo", srcs = ["a.cc"])\n'
                )
            with open(
                os.path.join(tmpdir, "src/foo/BUILD.gn"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n\n"
                    'source_set("foo") {}\n'
                )
            _git(tmpdir, "add", "src/foo/BUILD.bazel", "src/foo/BUILD.gn")
            msg = """[bazel_migration] //src/foo

Migrate foo to BUILD.bazel and sync BUILD.gn via bazel2gn.

Test: fx bazel build --config=fuchsia_platform @//src/foo
Test: fx host-tool shac check --only verify_bazel2gn
Bazel-Migration-Target: //src/foo:foo
Change-Id: I1234567890
"""
            _git(tmpdir, "commit", "-q", "-m", msg)
            findings = _run_commit_message_format(
                tmpdir, base, ["src/foo/BUILD.bazel", "src/foo/BUILD.gn"]
            )
            bad = [
                f
                for f in findings
                if f["category"] == "test_footer_bazel2gn_form"
            ]
            self.assertEqual(bad, [], findings)

            bad_msg = """[bazel_migration] //src/foo

Migrate foo to BUILD.bazel and sync BUILD.gn via bazel2gn.

Test: fx bazel build --config=fuchsia_platform @//src/foo
Test: fx host-tool shac check
Bazel-Migration-Target: //src/foo:foo
Change-Id: I1234567890
"""
            _git(tmpdir, "commit", "-q", "--amend", "-m", bad_msg)
            findings2 = _run_commit_message_format(
                tmpdir, base, ["src/foo/BUILD.bazel", "src/foo/BUILD.gn"]
            )
            bad2 = [
                f
                for f in findings2
                if f["category"] == "test_footer_bazel2gn_form"
            ]
            self.assertEqual(len(bad2), 1, findings2)

    def test_missing_bazel_test_footer_waived_on_preexisting_failure(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/foo/BUILD.gn": 'source_set("foo") {}\n',
                },
                "base",
            )
            with open(
                os.path.join(tmpdir, "src/foo/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n\n'
                    "fx_cc_library(\n"
                    '    name = "foo",\n'
                    '    srcs = ["a.cc"],\n'
                    '    target_compatible_with = ["@platforms//os:fuchsia"],\n'
                    ")\n"
                )
            with open(
                os.path.join(tmpdir, "src/foo/BUILD.gn"), "w", encoding="utf-8"
            ) as f:
                f.write(
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n\n"
                    'source_set("foo") {}\n'
                )
            _git(tmpdir, "add", "src/foo/BUILD.bazel", "src/foo/BUILD.gn")
            msg = """[bazel_migration] //src/foo

Omit fx bazel build --config=fuchsia_platform from Test: because an
unrelated checkout dependency fails outside the migrated target.

Test: fx lint
Bazel-Migration-Target: //src/foo:foo
Change-Id: I1234567890
"""
            _git(tmpdir, "commit", "-q", "-m", msg)
            git_dir = _git(tmpdir, "rev-parse", "--absolute-git-dir")
            head_tree = _git(tmpdir, "rev-parse", "HEAD^{tree}")
            cache_path = os.path.join(
                git_dir, "planter-build-verification.json"
            )
            fuchsia_blocked = (
                {
                    "source": "build_verification",
                    "category": "preexisting_failure_bazel_build_fuchsia",
                    "severity": "INFO",
                    "message": "`fx bazel build --config=fuchsia_platform //src/foo:all` failed outside the change",
                },
            )
            jiri_latest = os.path.join(
                tmpdir, ".jiri_root", "update_history", "latest"
            )
            os.makedirs(os.path.dirname(jiri_latest), exist_ok=True)
            with open(jiri_latest, "w", encoding="utf-8") as fh:
                fh.write("snapshot-1\n")

            def write_cache(
                key,
                tree,
                cached_findings,
                dirs=("src/foo",),
                jiri=None,
            ):
                payload = {
                    "key": key,
                    "time": time.time(),
                    "dirs": list(dirs),
                    "findings": list(cached_findings),
                    "entries": {},
                }
                if tree is not None:
                    payload["tree"] = tree
                if jiri is not None:
                    payload["jiri"] = jiri
                with open(cache_path, "w", encoding="utf-8") as fh:
                    json.dump(payload, fh)

            def run_missing(
                changed_files=("src/foo/BUILD.bazel", "src/foo/BUILD.gn"),
            ):
                findings = _run_commit_message_format(
                    tmpdir, base, list(changed_files)
                )
                missing = tuple(
                    f
                    for f in findings
                    if f["category"] == "missing_bazel_test_footer"
                )
                return findings, missing

            write_cache("k1", head_tree, fuchsia_blocked)
            findings, missing = run_missing()
            waived = tuple(
                f
                for f in findings
                if f["category"]
                == "bazel_test_footer_waived_preexisting_failure"
            )
            self.assertSequenceEqual(missing, (), findings)
            self.assertEqual(len(waived), 1, findings)

            # A clean cached build for the same tree must still require the footer.
            write_cache("k2", head_tree, ())
            findings_clean, missing_clean = run_missing()
            self.assertEqual(len(missing_clean), 1, findings_clean)

            # A cached failure recorded against a different tree hash must not
            # waive the footer on the current tree.
            write_cache("k2_stale", "0" * 40, fuchsia_blocked)
            findings_stale, missing_stale = run_missing()
            self.assertEqual(len(missing_stale), 1, findings_stale)

            # A same-tree cache entry from an older jiri snapshot must not waive.
            write_cache("k2_jiri", head_tree, fuchsia_blocked, jiri="0" * 64)
            findings_jiri, missing_jiri = run_missing()
            self.assertEqual(len(missing_jiri), 1, findings_jiri)

            # A cache entry covering only a subset of changed packages (whether
            # tree-matched or legacy) must not waive the footer for the whole change.
            os.makedirs(os.path.join(tmpdir, "src/bar"), exist_ok=True)
            with open(
                os.path.join(tmpdir, "src/bar/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n\n'
                    "fx_cc_library(\n"
                    '    name = "bar",\n'
                    '    srcs = ["b.cc"],\n'
                    '    target_compatible_with = ["@platforms//os:fuchsia"],\n'
                    ")\n"
                )
            two_pkg_files = (
                "src/foo/BUILD.bazel",
                "src/foo/BUILD.gn",
                "src/bar/BUILD.bazel",
            )
            write_cache("k2_partial_tree", head_tree, fuchsia_blocked)
            findings_partial_tree, missing_partial_tree = run_missing(
                two_pkg_files
            )
            self.assertEqual(
                len(missing_partial_tree), 1, findings_partial_tree
            )

            write_cache("k2_partial", None, fuchsia_blocked)
            findings_partial, missing_partial = run_missing(two_pkg_files)
            self.assertEqual(len(missing_partial), 1, findings_partial)

            # A target that is also host-compatible must still require `--config=host`
            # when only `fuchsia_platform` is blocked (even if `bazel_test_host`
            # failed, since `fx bazel build --config=host` remains runnable).
            with open(
                os.path.join(tmpdir, "src/foo/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as f:
                f.write(
                    'load("//build/bazel/rules/rust:defs.bzl", "rustc_library")\n\n'
                    "rustc_library(\n"
                    '    name = "foo",\n'
                    '    srcs = ["lib.rs"],\n'
                    '    with_unit_tests = "both",\n'
                    ")\n"
                )
            _git(tmpdir, "add", "src/foo/BUILD.bazel")
            _git(tmpdir, "commit", "-q", "--amend", "-m", msg)
            head_tree_both = _git(tmpdir, "rev-parse", "HEAD^{tree}")
            write_cache(
                "k3",
                head_tree_both,
                fuchsia_blocked
                + (
                    {
                        "source": "build_verification",
                        "category": "preexisting_failure_bazel_test_host",
                        "severity": "INFO",
                        "message": "`fx bazel test --config=host //src/foo:all` failed outside the change",
                    },
                ),
            )
            findings_both, missing_both = run_missing()
            self.assertEqual(len(missing_both), 1, findings_both)
            self.assertIn("--config=host", missing_both[0]["remediation"])

    def test_multi_dir_shared_prefix_and_established_broad_tag(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _git(tmpdir, "init", "-q")
            _git(tmpdir, "config", "user.email", "test@example.com")
            _git(tmpdir, "config", "user.name", "Test User")
            dirs = (
                "src/power/pm/sub/sys_cfg",
                "src/power/pm/sub/thermal_cfg",
            )
            for sub in dirs:
                p = os.path.join(tmpdir, sub)
                os.makedirs(p, exist_ok=True)
                with open(os.path.join(p, "BUILD.gn"), "w") as f:
                    f.write('group("cfg") {}\n')
            _git(tmpdir, "add", ".")
            _git(tmpdir, "commit", "-q", "-m", "[power] init configs")
            for idx in range(3):
                for sub in dirs:
                    with open(os.path.join(tmpdir, sub, "BUILD.gn"), "a") as f:
                        f.write(f"# rev {idx}\n")
                _git(tmpdir, "add", ".")
                _git(tmpdir, "commit", "-q", "-m", f"[power] update {idx}")
            base_sha = _git(tmpdir, "rev-parse", "HEAD")

            for sub in dirs:
                with open(os.path.join(tmpdir, sub, "BUILD.bazel"), "w") as f:
                    f.write('package(default_visibility = ["//:__pkg__"])\n')
            _git(tmpdir, "add", ".")
            # Shared prefix is src/power/pm/sub, so [sub] is NOT overly broad.
            ok_msg = (
                "[bazel_migration][sub] //src/power/pm/sub: sys_cfg, thermal_cfg\n\n"
                "Migrate pm configs.\n\n"
                "Test: fx lint\n"
                "Bazel-Migration-Target: //src/power/pm/sub/sys_cfg:cfg\n"
                "Change-Id: I1234567890\n"
            )
            _git(tmpdir, "commit", "-q", "-m", ok_msg)
            git_dir = _git(tmpdir, "rev-parse", "--absolute-git-dir")
            with open(os.path.join(git_dir, "FETCH_HEAD"), "w") as fh:
                fh.write(base_sha + "\n")
            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIRS": " ".join(dirs),
                    "PLANTER_CHANGE_BASE": base_sha,
                    "PLANTER_RESOLVED_CHANGE_BASE": base_sha,
                    "PLANTER_CHANGED_FILES": "\n".join(
                        f"{d}/BUILD.bazel" for d in dirs
                    ),
                }
            )
            res_ok = json.loads(
                subprocess.check_output(["bash", SCRIPT], env=env, text=True)
            )
            self.assertEqual(
                [
                    f
                    for f in res_ok
                    if f["category"] == "commit_subject_broad_tag"
                ],
                [],
                res_ok,
            )

            # Using [power] when git history establishes [power] (and not [sub])
            # emits advisory info suggesting [sub] rather than a leaf subdir.
            info_msg = (
                "[bazel_migration][power] //src/power/pm/sub: sys_cfg, thermal_cfg\n\n"
                "Migrate pm configs.\n\n"
                "Test: fx lint\n"
                "Bazel-Migration-Target: //src/power/pm/sub/sys_cfg:cfg\n"
                "Change-Id: I1234567890\n"
            )
            _git(tmpdir, "commit", "-q", "--amend", "-m", info_msg)
            res_info = json.loads(
                subprocess.check_output(["bash", SCRIPT], env=env, text=True)
            )
            broad = [
                f
                for f in res_info
                if f["category"] == "commit_subject_broad_tag"
            ]
            self.assertEqual(len(broad), 1, res_info)
            self.assertEqual(broad[0]["severity"], "info", broad)
            self.assertIn("[sub]", broad[0]["remediation"])
            self.assertNotIn("[sys_cfg]", broad[0]["remediation"])

    def test_nested_repo_commit_message_validation(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _init_repo(
                tmpdir,
                {".gitignore": "/vendor/\n", "src/root/BUILD.gn": ""},
                "root base",
            )
            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            sub_base = _init_repo(
                sub_repo,
                {
                    "foo/BUILD.gn": 'source_set("demo") {}\n',
                    "foo/demo.cc": "int demo() { return 0; }\n",
                },
                "sub base",
            )
            with open(
                os.path.join(sub_repo, "foo/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as fh:
                fh.write(
                    'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                    'fx_cc_library(name = "demo", srcs = ["demo.cc"])\n'
                )
            _git(sub_repo, "rm", "-q", "foo/BUILD.gn")
            _git(sub_repo, "add", "foo/BUILD.bazel")
            pkg_rel = "vendor/acme/foo"
            good_msg = (
                f"[bazel_migration] //{pkg_rel}\n\n"
                f"Bazel-Migration-Target: //{pkg_rel}:demo\n"
                f"Test: fx bazel build --config=fuchsia_platform @//{pkg_rel}:demo\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(sub_repo, "commit", "-q", "-m", good_msg)

            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": pkg_rel,
                    "PLANTER_CHANGE_BASE": sub_base,
                }
            )
            res_ok = json.loads(
                subprocess.check_output(["bash", SCRIPT], env=env, text=True)
            )
            self.assertEqual(
                [
                    f
                    for f in res_ok
                    if f["severity"].upper() in ("ERROR", "WARNING")
                ],
                [],
                res_ok,
            )

            # Amending the nested repo's commit to drop Bazel-Migration-Target fails.
            bad_msg = (
                f"[bazel_migration] //{pkg_rel}\n\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(sub_repo, "commit", "-q", "--amend", "-m", bad_msg)
            res_bad = json.loads(
                subprocess.check_output(["bash", SCRIPT], env=env, text=True)
            )
            self.assertTrue(
                any(
                    f["category"] == "missing_bazel_migration_target_footer"
                    for f in res_bad
                ),
                res_bad,
            )

    def test_intent_trailer_exempt_from_wrapping_and_footer_separation(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _init_repo(
                tmpdir,
                {".gitignore": "/vendor/\n", "src/root/BUILD.gn": ""},
                "root base",
            )
            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            sub_base = _init_repo(
                sub_repo,
                {
                    "foo/BUILD.gn": 'source_set("demo") {}\n',
                    "foo/demo.cc": "int demo() { return 0; }\n",
                },
                "sub base",
            )
            with open(
                os.path.join(sub_repo, "foo/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as fh:
                fh.write(
                    'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                    'fx_cc_library(name = "demo", srcs = ["demo.cc"])\n'
                )
            _git(sub_repo, "rm", "-q", "foo/BUILD.gn")
            _git(sub_repo, "add", "foo/BUILD.bazel")
            pkg_rel = "vendor/acme/foo"
            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": pkg_rel,
                    "PLANTER_CHANGE_BASE": sub_base,
                }
            )

            # 1. Long Intent: trailer (non-URL, >72 chars) above footers with a blank line.
            long_opaque_intent = (
                "Intent: intent-identifier-without-scheme-" + "a" * 50
            )
            msg_above_blank = (
                f"[bazel_migration] //{pkg_rel}\n\n"
                f"{long_opaque_intent}\n\n"
                "Bug: 590557444\n"
                f"Bazel-Migration-Target: //{pkg_rel}:demo\n"
                f"Test: fx bazel build --config=fuchsia_platform @//{pkg_rel}:demo\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(sub_repo, "commit", "-q", "-m", msg_above_blank)
            res_above = json.loads(
                subprocess.check_output(["bash", SCRIPT], env=env, text=True)
            )
            self.assertEqual(
                [
                    f
                    for f in res_above
                    if f["severity"].upper() in ("ERROR", "WARNING")
                ],
                [],
                res_above,
            )

            # 2. Long Intent: URL trailer inside the contiguous footer block.
            long_url_intent = (
                "Intent: https://example.invalid/tracker/" + "b" * 50
            )
            msg_in_footer = (
                f"[bazel_migration] //{pkg_rel}\n\n"
                f"{long_url_intent}\n"
                "Bug: 590557444\n"
                f"Bazel-Migration-Target: //{pkg_rel}:demo\n"
                f"Test: fx bazel build --config=fuchsia_platform @//{pkg_rel}:demo\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(sub_repo, "commit", "-q", "--amend", "-m", msg_in_footer)
            res_in_footer = json.loads(
                subprocess.check_output(["bash", SCRIPT], env=env, text=True)
            )
            self.assertEqual(
                [
                    f
                    for f in res_in_footer
                    if f["severity"].upper() in ("ERROR", "WARNING")
                ],
                [],
                res_in_footer,
            )

            # 3. Long opaque Intent: trailer inside the contiguous footer block.
            msg_opaque_in_footer = (
                f"[bazel_migration] //{pkg_rel}\n\n"
                "Bug: 590557444\n"
                f"{long_opaque_intent}\n"
                f"Bazel-Migration-Target: //{pkg_rel}:demo\n"
                f"Test: fx bazel build --config=fuchsia_platform @//{pkg_rel}:demo\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(
                sub_repo, "commit", "-q", "--amend", "-m", msg_opaque_in_footer
            )
            res_opaque_in_footer = json.loads(
                subprocess.check_output(["bash", SCRIPT], env=env, text=True)
            )
            self.assertEqual(
                [
                    f
                    for f in res_opaque_in_footer
                    if f["severity"].upper() in ("ERROR", "WARNING")
                ],
                [],
                res_opaque_in_footer,
            )

    def test_dual_built_renamed_unittest_package_bmt(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/foo/BUILD.gn": (
                        'fuchsia_unittest_package("foo-tests") {\n'
                        '  deps = [ ":foo_test" ]\n'
                        "}\n"
                        "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                        'source_set("existing") {\n'
                        '  sources = [ "existing.cc" ]\n'
                        "}\n"
                    ),
                    "src/foo/BUILD.bazel": (
                        'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                        'fx_cc_library(name = "existing", srcs = ["existing.cc"])\n'
                    ),
                },
                "base",
            )

            # Dual-build: GN twin above sentinel is renamed with -gn while Bazel
            # fx_unittest_package carries # @bazel2gn:skip.
            with open(os.path.join(tmpdir, "src/foo/BUILD.gn"), "w") as fh:
                fh.write(
                    'fuchsia_unittest_package("foo-tests") {\n'
                    '  package_name = "foo-tests-gn"\n'
                    '  deps = [ ":foo_test" ]\n'
                    "}\n"
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'source_set("existing") {\n'
                    '  sources = [ "existing.cc" ]\n'
                    "}\n"
                )
            with open(os.path.join(tmpdir, "src/foo/BUILD.bazel"), "w") as fh:
                fh.write(
                    'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                    'load("//build/bazel/rules/fuchsia:fx_unittest_package.bzl", "fx_unittest_package")\n'
                    'fx_cc_library(name = "existing", srcs = ["existing.cc"])\n'
                    "# @bazel2gn:skip\n"
                    "fx_unittest_package(\n"
                    '    name = "foo-tests",\n'
                    '    unit_tests = [":foo_test"],\n'
                    ")\n"
                )
            _git(tmpdir, "add", "src/foo/BUILD.gn", "src/foo/BUILD.bazel")
            good_msg = (
                "[bazel_migration] //src/foo:foo-tests\n\n"
                "Migrate :foo-tests to Bazel and rename the GN copy to foo-tests-gn.\n\n"
                "Bazel-Migration-Target: //src/foo:foo-tests\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(tmpdir, "commit", "-q", "-m", good_msg)

            res_ok = _run_commit_message_format(
                tmpdir,
                base,
                ["src/foo/BUILD.gn", "src/foo/BUILD.bazel"],
                target_dir="src/foo",
            )
            bad_cats = [
                f
                for f in res_ok
                if f["category"]
                in (
                    "bazel_migration_target_not_migrated",
                    "missing_bazel_migration_target_footer",
                    "commit_body_claims_unmigrated_target",
                    "commit_subject_already_migrated_directory",
                )
            ]
            self.assertEqual(bad_cats, [], bad_cats)

            # Dropping the Bazel-Migration-Target footer must fail specifically
            # for //src/foo:foo-tests (even though BUILD.bazel already existed).
            missing_msg = (
                "[bazel_migration] //src/foo:foo-tests\n\n"
                "Migrate :foo-tests to Bazel.\n\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(tmpdir, "commit", "-q", "--amend", "-m", missing_msg)
            res_missing = _run_commit_message_format(
                tmpdir,
                base,
                ["src/foo/BUILD.gn", "src/foo/BUILD.bazel"],
                target_dir="src/foo",
            )
            self.assertTrue(
                any(
                    f["category"] == "missing_bazel_migration_target_footer"
                    for f in res_missing
                ),
                res_missing,
            )

            # Without a -gn package_name rename in BUILD.gn, a skipped
            # fx_unittest_package is still excluded as an unmigrated copy.
            with open(os.path.join(tmpdir, "src/foo/BUILD.gn"), "w") as fh:
                fh.write(
                    'fuchsia_unittest_package("foo-tests") {\n'
                    '  deps = [ ":foo_test" ]\n'
                    "}\n"
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'source_set("existing") {\n'
                    '  sources = [ "existing.cc" ]\n'
                    "}\n"
                )
            _git(tmpdir, "add", "src/foo/BUILD.gn")
            _git(tmpdir, "commit", "-q", "--amend", "-m", good_msg)
            res_unrenamed = _run_commit_message_format(
                tmpdir,
                base,
                ["src/foo/BUILD.gn", "src/foo/BUILD.bazel"],
                target_dir="src/foo",
            )
            self.assertTrue(
                any(
                    f["category"] == "bazel_migration_target_not_migrated"
                    for f in res_unrenamed
                ),
                res_unrenamed,
            )

    def test_non_build_file_edit_requires_body_mention(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/foo/BUILD.gn": "",
                    "src/foo/meta/foo-test.cml": "{ program: {} }\n",
                    "src/foo/meta/ifttt-only.cml": "{ program: {} }\n",
                    "src/foo/OWNERS": "alice@example.com\n",
                },
                "base",
            )

            with open(
                os.path.join(tmpdir, "src/foo/meta/foo-test.cml"), "w"
            ) as fh:
                fh.write('{ program: { binary: "bin/foo_test" } }\n')
            with open(
                os.path.join(tmpdir, "src/foo/meta/ifttt-only.cml"), "w"
            ) as fh:
                fh.write(
                    "// LINT.IfChange\n"
                    "{ program: {} }\n"
                    "// LINT.ThenChange(BUILD.bazel)\n"
                )
            with open(os.path.join(tmpdir, "src/foo/OWNERS"), "w") as fh:
                fh.write("alice@example.com\nbob@example.com\n")
            with open(
                os.path.join(tmpdir, "src/foo/meta/new-test.cml"), "w"
            ) as fh:
                fh.write('{ program: { binary: "bin/new_test" } }\n')
            changed_files = [
                "src/foo/meta/foo-test.cml",
                "src/foo/meta/ifttt-only.cml",
                "src/foo/OWNERS",
                "src/foo/meta/new-test.cml",
            ]
            _git(tmpdir, "add", *changed_files)

            # Unmentioned edits to existing .cml and OWNERS must be flagged;
            # newly added .cml and IFTTT-only .cml must not be flagged.
            unmentioned_msg = (
                "[bazel_migration] //src/foo\n\n"
                "Migrate //src/foo to Bazel.\n\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(tmpdir, "commit", "-q", "-m", unmentioned_msg)
            res_bad = _run_commit_message_format(
                tmpdir,
                base,
                changed_files,
                target_dir="src/foo",
            )
            non_build_findings = [
                f
                for f in res_bad
                if f["category"] == "commit_body_unmentioned_non_build_edit"
            ]
            self.assertEqual(len(non_build_findings), 2, non_build_findings)
            msgs = "\n".join(f["message"] for f in non_build_findings)
            self.assertIn("foo-test.cml", msgs)
            self.assertIn("OWNERS", msgs)

            # Mentioning foo-test.cml and OWNERS in the commit body clears them.
            mentioned_msg = (
                "[bazel_migration] //src/foo\n\n"
                "Migrate //src/foo to Bazel, update meta/foo-test.cml binary path, "
                "and update OWNERS.\n\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(tmpdir, "commit", "-q", "--amend", "-m", mentioned_msg)
            res_ok = _run_commit_message_format(
                tmpdir,
                base,
                changed_files,
                target_dir="src/foo",
            )
            non_build_findings_ok = [
                f
                for f in res_ok
                if f["category"] == "commit_body_unmentioned_non_build_edit"
            ]
            self.assertEqual(non_build_findings_ok, [], non_build_findings_ok)

    def test_secondary_build_gn_target_in_test_footer_accepted(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "build/secondary/third_party/sec_pkg/BUILD.gn": 'source_set("sec_pkg") {}\n',
                    "third_party/sec_pkg/src.cc": "// upstream source\n",
                    "src/foo/BUILD.gn": 'source_set("foo") {}\n',
                },
                "base",
            )
            with open(
                os.path.join(tmpdir, "src/foo/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as fh:
                fh.write('fx_cc_library(name = "foo")\n')
            _git(tmpdir, "add", "src/foo/BUILD.bazel")
            msg = (
                "[bazel_migration] //src/foo\n\n"
                "Migrate //src/foo to Bazel.\n\n"
                "Test: fx build //third_party/sec_pkg:sec_pkg\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(tmpdir, "commit", "-q", "-m", msg)
            res = _run_commit_message_format(
                tmpdir,
                base,
                ["src/foo/BUILD.bazel"],
                target_dir="src/foo",
            )
            unknown = [
                f
                for f in res
                if f["category"] == "test_footer_unknown_gn_build_target"
            ]
            self.assertEqual(unknown, [], res)

    def test_emulator_go_test_recognized_as_test_for_fx_test_footer(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/foo/BUILD.gn": 'go_test("my_emu_test") {}\n',
                },
                "base",
            )
            os.remove(os.path.join(tmpdir, "src/foo/BUILD.gn"))
            with open(
                os.path.join(tmpdir, "src/foo/BUILD.bazel"),
                "w",
                encoding="utf-8",
            ) as fh:
                fh.write(
                    'load("//build/bazel/rules/host_tests:emulator_go_test.bzl", '
                    '"emulator_go_test")\n\n'
                    "emulator_go_test(\n"
                    '    name = "my_emu_test",\n'
                    '    product_bundle = ":pb",\n'
                    ")\n"
                )
            _git(tmpdir, "add", "-A")
            msg = (
                "[bazel_migration] //src/foo\n\n"
                "Migrate //src/foo emulator_go_test to Bazel.\n\n"
                "Test: fx test //src/foo:my_emu_test\n"
                "Test: fx lint\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            _git(tmpdir, "commit", "-q", "-m", msg)
            res = _run_commit_message_format(
                tmpdir,
                base,
                ["src/foo/BUILD.bazel", "src/foo/BUILD.gn"],
                target_dir="src/foo",
            )
            missing_verif = [
                f
                for f in res
                if f["category"] == "missing_bazel_verification_test_footer"
            ]
            self.assertEqual(missing_verif, [], res)


if __name__ == "__main__":
    unittest.main()
