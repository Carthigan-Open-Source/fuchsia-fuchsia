#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for empty_build_bazel and includecode checks in migration_sanity.sh."""

import json
import os
import subprocess
import tempfile
import unittest

SCRIPT = os.path.join(
    os.path.dirname(os.path.abspath(__file__)), "migration_sanity.sh"
)

HEADER = """\
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""


def _git(repo: str, *args: str) -> str:
    return subprocess.check_output(
        ["git", "-C", repo, *args], text=True
    ).strip()


def _init_repo(tmpdir: str, files: dict[str, str]) -> str:
    _git(tmpdir, "init", "-q")
    _git(tmpdir, "config", "user.email", "test@example.com")
    _git(tmpdir, "config", "user.name", "Test User")
    for rel_path, content in files.items():
        full_path = os.path.join(tmpdir, rel_path)
        os.makedirs(os.path.dirname(full_path), exist_ok=True)
        with open(full_path, "w", encoding="utf-8") as f:
            f.write(content)
    _git(tmpdir, "add", ".")
    _git(tmpdir, "commit", "-q", "-m", "base")
    return _git(tmpdir, "rev-parse", "HEAD")


def _write_file(repo: str, rel_path: str, content: str) -> None:
    full_path = os.path.join(repo, rel_path)
    os.makedirs(os.path.dirname(full_path), exist_ok=True)
    with open(full_path, "w", encoding="utf-8") as f:
        f.write(content)


def _run_migration_sanity(
    repo: str, base_sha: str, target_dir: str, changed_files: list[str]
) -> list[dict]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")}
    env.update(
        {
            "PLANTER_WORKDIR": repo,
            "PLANTER_TARGET_DIR": target_dir,
            "PLANTER_TARGET_DIRS": target_dir,
            "PLANTER_CHANGE_BASE": base_sha,
            "PLANTER_RESOLVED_CHANGE_BASE": base_sha,
            "PLANTER_CHANGED_FILES": "\n".join(changed_files),
        }
    )
    out = subprocess.run(
        ["bash", SCRIPT], env=env, capture_output=True, text=True, check=True
    )
    return json.loads(out.stdout)


class MigrationSanityIncludecodeAndEmptyBazelTest(unittest.TestCase):
    def test_empty_build_bazel_flagged_when_no_targets_or_bzl_files(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/foo/BUILD.gn": HEADER
                    + 'source_set("foo") {\n  sources = [ "foo.cc" ]\n}\n',
                },
            )
            bz_rel = "src/foo/BUILD.bazel"
            _write_file(
                tmpdir,
                bz_rel,
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n',
            )
            findings = _run_migration_sanity(tmpdir, base, "src/foo", [bz_rel])
            cats = [f["category"] for f in findings]
            self.assertIn("empty_build_bazel", cats, findings)
            empty_f = next(
                f for f in findings if f["category"] == "empty_build_bazel"
            )
            self.assertEqual(empty_f["severity"], "error")
            self.assertEqual(empty_f["file"], bz_rel)

    def test_bzl_package_boundary_and_exports_files_not_flagged(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(tmpdir, {"README.md": "init\n"})
            bzl_pkg_bz = "tools/rules/BUILD.bazel"
            _write_file(tmpdir, "tools/rules/helper.bzl", 'HELPER = "ok"\n')
            _write_file(
                tmpdir,
                bzl_pkg_bz,
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n',
            )
            exp_bz = "src/data/BUILD.bazel"
            _write_file(
                tmpdir,
                exp_bz,
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n\n'
                + 'exports_files(["config.json"])\n',
            )
            findings = _run_migration_sanity(
                tmpdir, base, "src/data", [bzl_pkg_bz, exp_bz]
            )
            cats = [f["category"] for f in findings]
            self.assertNotIn("empty_build_bazel", cats, findings)

    def test_includecode_region_tag_removed_flagged(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            gn_rel = "examples/echo/BUILD.gn"
            doc_rel = "docs/development/echo.md"
            base = _init_repo(
                tmpdir,
                {
                    gn_rel: HEADER
                    + "# [START bin]\n"
                    + 'executable("bin") {\n  sources = [ "main.cc" ]\n}\n'
                    + "# [END bin]\n"
                    + "# [START unused]\n"
                    + 'group("extra") {}\n'
                    + "# [END unused]\n",
                    doc_rel: "# Echo\n\n"
                    + "{% includecode\n"
                    + '   gerrit_path="examples/echo/BUILD.gn"\n'
                    + '   region_tag="bin" %}\n',
                },
            )
            bz_rel = "examples/echo/BUILD.bazel"
            _write_file(
                tmpdir,
                bz_rel,
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_binary")\n\n'
                + 'package(default_applicable_licenses = ["//:license"])\n\n'
                + 'fx_cc_binary(\n    name = "bin",\n    srcs = ["main.cc"],\n)\n',
            )
            _write_file(
                tmpdir,
                gn_rel,
                HEADER
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'executable("bin") {\n  sources = [ "main.cc" ]\n}\n',
            )
            findings = _run_migration_sanity(
                tmpdir, base, "examples/echo", [gn_rel, bz_rel]
            )
            inc_findings = [
                f
                for f in findings
                if f["category"] == "includecode_region_tag_removed"
            ]
            self.assertEqual(len(inc_findings), 1, findings)
            self.assertEqual(inc_findings[0]["severity"], "error")
            self.assertIn("bin", inc_findings[0]["message"])
            self.assertIn(doc_rel, inc_findings[0]["message"])
            self.assertNotIn("unused", inc_findings[0]["message"])

    def test_includecode_preserved_above_sentinel_passes(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            gn_rel = "examples/echo/BUILD.gn"
            doc_rel = "docs/development/echo.md"
            base = _init_repo(
                tmpdir,
                {
                    gn_rel: HEADER
                    + "#[START pkg]\n"
                    + 'fuchsia_package("echo_pkg") {\n  deps = [ ":lib" ]\n}\n'
                    + "#[END pkg]\n"
                    + 'source_set("lib") {\n  sources = [ "lib.cc" ]\n}\n',
                    doc_rel: "# Echo\n\n"
                    + '{% includecode gerrit_path="examples/echo/BUILD.gn" region_tag="pkg" %}\n',
                },
            )
            bz_rel = "examples/echo/BUILD.bazel"
            _write_file(
                tmpdir,
                bz_rel,
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                + 'package(default_applicable_licenses = ["//:license"])\n\n'
                + 'fx_cc_library(\n    name = "lib",\n    srcs = ["lib.cc"],\n)\n',
            )
            _write_file(
                tmpdir,
                gn_rel,
                HEADER
                + "#[START pkg]\n"
                + 'fuchsia_package("echo_pkg") {\n  deps = [ ":lib" ]\n}\n'
                + "#[END pkg]\n\n"
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'source_set("lib") {\n  sources = [ "lib.cc" ]\n}\n',
            )
            findings = _run_migration_sanity(
                tmpdir, base, "examples/echo", [gn_rel, bz_rel]
            )
            cats = [f["category"] for f in findings]
            self.assertNotIn("includecode_region_tag_removed", cats, findings)

    def test_deleted_build_gn_with_whole_file_includecode_flagged(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            gn_rel = "examples/tool/BUILD.gn"
            doc_rel = "docs/development/tool.md"
            base = _init_repo(
                tmpdir,
                {
                    gn_rel: HEADER
                    + 'rustc_binary("tool") {\n  sources = [ "src/main.rs" ]\n}\n',
                    doc_rel: '{% includecode gerrit_path="examples/tool/BUILD.gn" %}\n',
                },
            )
            os.remove(os.path.join(tmpdir, gn_rel))
            bz_rel = "examples/tool/BUILD.bazel"
            _write_file(
                tmpdir,
                bz_rel,
                HEADER
                + 'load("//build/bazel/rules/rust:defs.bzl", "rustc_binary")\n\n'
                + 'package(default_applicable_licenses = ["//:license"])\n\n'
                + 'rustc_binary(\n    name = "tool",\n    srcs = ["src/main.rs"],\n    edition = "2024",\n)\n',
            )
            findings = _run_migration_sanity(
                tmpdir, base, "examples/tool", [gn_rel, bz_rel]
            )
            inc_findings = [
                f
                for f in findings
                if f["category"] == "includecode_region_tag_removed"
            ]
            self.assertEqual(len(inc_findings), 1, findings)
            self.assertIn("whole file", inc_findings[0]["message"])

    def test_unmigrated_target_dir_with_docs_includecode_emits_blocked_info(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            gn_blocked = "examples/fidl/client_sync/BUILD.gn"
            gn_unblocked = "examples/fidl/plain/BUILD.gn"
            doc_rel = "docs/tutorials/sync-client.md"
            base = _init_repo(
                tmpdir,
                {
                    gn_blocked: HEADER
                    + "# [START bin]\n"
                    + 'executable("bin") {\n  sources = [ "main.cc" ]\n}\n'
                    + "# [END bin]\n",
                    gn_unblocked: HEADER
                    + 'executable("plain") {\n  sources = [ "main.cc" ]\n}\n',
                    doc_rel: '{% includecode gerrit_path="examples/fidl/client_sync/BUILD.gn" region_tag="bin" %}\n',
                },
            )
            blocked_findings = _run_migration_sanity(
                tmpdir, base, "examples/fidl/client_sync", []
            )
            blocked_cats = [
                (f["category"], f["severity"]) for f in blocked_findings
            ]
            self.assertIn(
                ("target_blocked_by_unmigrated_deps", "INFO"),
                blocked_cats,
                blocked_findings,
            )
            self.assertNotIn(
                ("missing_target_bazel_file", "error"),
                blocked_cats,
                blocked_findings,
            )

            plain_findings = _run_migration_sanity(
                tmpdir, base, "examples/fidl/plain", []
            )
            plain_cats = [
                (f["category"], f["severity"]) for f in plain_findings
            ]
            self.assertIn(
                ("missing_target_bazel_file", "error"),
                plain_cats,
                plain_findings,
            )

    def test_untracked_binary_doc_and_unindexed_tag_on_deleted_build_gn(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            gn_rel = "examples/custom/BUILD.gn"
            doc_rel = "docs/development/custom.md"
            base = _init_repo(
                tmpdir,
                {
                    gn_rel: HEADER
                    + 'rustc_binary("custom") {\n  sources = [ "src/main.rs" ]\n}\n',
                    doc_rel: '{% includecode gerrit_path="examples/custom/BUILD.gn" region_tag="unindexed_tag" %}\n',
                },
            )
            png_path = os.path.join(tmpdir, "docs/images/diagram.png")
            os.makedirs(os.path.dirname(png_path), exist_ok=True)
            with open(png_path, "wb") as f:
                f.write(b"\x89PNG\r\n\x1a\n\xff\xfe\x00\x80")

            blocked_findings = _run_migration_sanity(
                tmpdir, base, "examples/custom", []
            )
            blocked_cats = [
                (f["category"], f["severity"]) for f in blocked_findings
            ]
            self.assertIn(
                ("target_blocked_by_unmigrated_deps", "INFO"),
                blocked_cats,
                blocked_findings,
            )

            os.remove(os.path.join(tmpdir, gn_rel))
            bz_rel = "examples/custom/BUILD.bazel"
            _write_file(
                tmpdir,
                bz_rel,
                HEADER
                + 'load("//build/bazel/rules/rust:defs.bzl", "rustc_binary")\n\n'
                + 'package(default_applicable_licenses = ["//:license"])\n\n'
                + 'rustc_binary(\n    name = "custom",\n    srcs = ["src/main.rs"],\n    edition = "2024",\n)\n',
            )
            del_findings = _run_migration_sanity(
                tmpdir, base, "examples/custom", [gn_rel, bz_rel]
            )
            inc_findings = [
                f
                for f in del_findings
                if f["category"] == "includecode_region_tag_removed"
            ]
            self.assertEqual(len(inc_findings), 1, del_findings)
            self.assertIn("unindexed_tag", inc_findings[0]["message"])

    def test_multi_target_dirs_checks_all_batch_packages(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/lib/unmig/BUILD.gn": HEADER
                    + 'source_set("unmig") {\n  sources = [ "unmig.cc" ]\n}\n',
                    "src/devices/stall/BUILD.gn": HEADER
                    + 'source_set("stall") {\n  deps = [ ":stall_rs" ]\n}\n'
                    + 'kernel_rust_mod("stall_rs") {\n  sources = [ "lib.rs" ]\n}\n',
                    "src/devices/blocked_mod/BUILD.gn": HEADER
                    + 'source_set("blocked_mod") {\n  deps = [ ":mod_rs" ]\n}\n'
                    + 'kernel_rust_mod("mod_rs") {\n'
                    + '  deps = [ "//src/lib/unmig" ]\n'
                    + "}\n",
                    "src/lib/ksync/BUILD.gn": HEADER
                    + 'rustc_library("ksync") {\n'
                    + '  edition = "2024"\n'
                    + '  sources = [ "src/lib.rs" ]\n'
                    + "}\n"
                    + "if (is_kernel) {\n"
                    + '  kernel_rust_mod("ksync_kernel_tests") {\n'
                    + "    testonly = true\n"
                    + '    test_deps = [ ":ksync" ]\n'
                    + "  }\n"
                    + "}\n",
                    "src/lib/unblocked/BUILD.gn": HEADER
                    + 'source_set("unblocked") {\n  sources = [ "u.cc" ]\n}\n',
                },
            )
            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": "src/devices/stall",
                    "PLANTER_TARGET_DIRS": "src/devices/stall,src/devices/blocked_mod,src/lib/ksync,src/lib/unblocked",
                    "PLANTER_CHANGE_BASE": base,
                    "PLANTER_RESOLVED_CHANGE_BASE": base,
                    "PLANTER_CHANGED_FILES": "",
                }
            )
            out = subprocess.run(
                ["bash", SCRIPT],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            findings = json.loads(out.stdout)
            by_file = {
                (f["file"], f["category"], f["severity"]): f for f in findings
            }
            for pkg_dir, blocker in (
                (
                    "src/devices/stall",
                    "//src/devices/stall:stall_rs (kernel_rust_mod GN-only target)",
                ),
                (
                    "src/devices/blocked_mod",
                    "//src/devices/blocked_mod:mod_rs (kernel_rust_mod GN-only target)",
                ),
                (
                    "src/lib/ksync",
                    "//src/lib/ksync:ksync_kernel_tests (kernel_rust_mod GN-only target)",
                ),
            ):
                blocked_key = (
                    f"{pkg_dir}/BUILD.gn",
                    "target_blocked_by_unmigrated_deps",
                    "INFO",
                )
                self.assertIn(blocked_key, by_file, findings)
                self.assertIn(blocker, by_file[blocked_key]["message"])
                self.assertNotIn(
                    (
                        f"{pkg_dir}/BUILD.gn",
                        "missing_target_bazel_file",
                        "error",
                    ),
                    by_file,
                    findings,
                )
            self.assertIn(
                "//src/lib/unmig",
                by_file[
                    (
                        "src/devices/blocked_mod/BUILD.gn",
                        "target_blocked_by_unmigrated_deps",
                        "INFO",
                    )
                ]["message"],
            )
            self.assertIn(
                (
                    "src/lib/unblocked/BUILD.gn",
                    "missing_target_bazel_file",
                    "error",
                ),
                by_file,
                findings,
            )

    def test_multi_target_dirs_checks_unused_gn_imports_in_unchanged_dirs(
        self,
    ):
        gn_text = (
            HEADER
            + 'import("//build/rust/rustc_library.gni")\n\n'
            + 'group("group") {\n}\n\n'
            + "## BAZEL2GN SENTINEL\n"
        )
        bazel_text = HEADER + 'cc_library(name = "lib")\n'
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/first/BUILD.gn": gn_text,
                    "src/first/BUILD.bazel": bazel_text,
                    "src/second/BUILD.gn": gn_text,
                    "src/second/BUILD.bazel": bazel_text,
                },
            )
            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": "src/first",
                    "PLANTER_TARGET_DIRS": "src/first,src/second",
                    "PLANTER_CHANGE_BASE": base,
                    "PLANTER_RESOLVED_CHANGE_BASE": base,
                    "PLANTER_CHANGED_FILES": "",
                }
            )
            out = subprocess.run(
                ["bash", SCRIPT],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            findings = json.loads(out.stdout)
            unused_import_files = {
                f["file"]
                for f in findings
                if f["category"] == "unused_gn_import"
            }
            self.assertEqual(
                unused_import_files,
                {"src/first/BUILD.gn", "src/second/BUILD.gn"},
                findings,
            )

    def test_bind_library_synced_below_sentinel_not_flagged_as_unsynced(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            gn_rel = "src/devices/bind/fuchsia.sample/BUILD.gn"
            bz_rel = "src/devices/bind/fuchsia.sample/BUILD.bazel"
            base = _init_repo(
                tmpdir,
                {
                    gn_rel: HEADER
                    + 'import("//build/bind/bind.gni")\n\n'
                    + 'bind_library("fuchsia.sample") {\n'
                    + '  source = "fuchsia.sample.bind"\n'
                    + '  sdk_category = "partner"\n'
                    + '  sdk_area = "Driver SDK"\n'
                    + "}\n",
                },
            )
            _write_file(
                tmpdir,
                bz_rel,
                HEADER
                + 'load("//build/bazel/rules/bind:bind_library.bzl", "bind_library")\n\n'
                + 'package(default_applicable_licenses = ["//:license"])\n\n'
                + "bind_library(\n"
                + '    name = "fuchsia.sample",\n'
                + '    src = "fuchsia.sample.bind",\n'
                + '    api_area = "Driver SDK",\n'
                + '    category = "partner",\n'
                + '    visibility = ["//sdk:__pkg__"],\n'
                + ")\n",
            )
            _write_file(
                tmpdir,
                gn_rel,
                HEADER
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n\n"
                + 'import("//build/tools/bazel2gn/bazel_migration.gni")\n\n'
                + 'bind_library("fuchsia.sample") {\n'
                + '  sdk_area = "Driver SDK"\n'
                + '  sdk_category = "partner"\n'
                + '  source = "fuchsia.sample.bind"\n'
                + '  visibility = [\n    ":*",\n    "//sdk:*",\n  ]\n'
                + "}\n",
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/devices/bind/fuchsia.sample",
                [gn_rel, bz_rel],
            )
            cats = [f["category"] for f in findings]
            self.assertNotIn(
                "unnecessary_bazel2gn_on_package_only_bazel", cats, findings
            )

    def test_missing_manual_tag_on_packaged_test(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(tmpdir, {"src/foo/BUILD.gn": HEADER})
            bz_rel = "src/foo/BUILD.bazel"
            _write_file(
                tmpdir,
                bz_rel,
                HEADER
                + """
package(default_applicable_licenses = ["//:license"])

fx_unittest_package(
    name = "pkg",
    unit_tests = [":rust_test", ":rust_test_manual", ":cc_test"],
)

rustc_test(
    name = "rust_test",
    srcs = ["test.rs"],
)

rustc_test(
    name = "rust_test_manual",
    srcs = ["test.rs"],
    tags = ["manual"],
)

fx_cc_test_binary(
    name = "cc_test",
    srcs = ["test.cc"],
)
""",
            )
            findings = _run_migration_sanity(tmpdir, base, "src/foo", [bz_rel])
            cats = [
                (f["category"], f.get("message", ""))
                for f in findings
                if f["category"] == "missing_manual_tag_on_packaged_test"
            ]
            self.assertEqual(len(cats), 1, cats)
            self.assertIn("rust_test", cats[0][1])

    def test_owner_kept_skip_widening_visibility(self):
        base_gn = (
            'shared_library("prebuilt_tbl") {\n'
            '  sources = ["a.cc"]\n'
            '  visibility = [":*"]\n'
            "}\n\n"
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
        )
        base_bz = (
            HEADER
            + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
            + "# Owner-kept shared_library mirror.\n"
            + "# @bazel2gn:skip\n"
            + "fx_cc_library(\n"
            + '    name = "prebuilt_tbl",\n'
            + '    srcs = ["a.cc"],\n'
            + '    visibility = [":__pkg__"],\n'
            + ")\n"
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/dep/BUILD.gn": base_gn,
                    "src/dep/BUILD.bazel": base_bz,
                    "src/consumer/BUILD.gn": 'source_set("consumer") {}\n',
                },
            )
            os.remove(os.path.join(tmpdir, "src/consumer/BUILD.gn"))
            _write_file(
                tmpdir,
                "src/consumer/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                + 'fx_cc_library(\n    name = "consumer",\n    deps = ["//src/dep:prebuilt_tbl"],\n)\n',
            )
            _write_file(
                tmpdir,
                "src/dep/BUILD.gn",
                'shared_library("prebuilt_tbl") {\n'
                '  sources = ["a.cc"]\n'
                '  visibility = [":*", "//src/consumer:*"]\n'
                "}\n\n"
                "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n",
            )
            _write_file(
                tmpdir,
                "src/dep/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                + "# Owner-kept shared_library mirror.\n"
                + "# @bazel2gn:skip\n"
                + "fx_cc_library(\n"
                + '    name = "prebuilt_tbl",\n'
                + '    srcs = ["a.cc"],\n'
                + '    visibility = [":__pkg__", "//src/consumer:__pkg__"],\n'
                + ")\n",
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/consumer",
                [
                    "src/consumer/BUILD.gn",
                    "src/consumer/BUILD.bazel",
                    "src/dep/BUILD.gn",
                    "src/dep/BUILD.bazel",
                ],
            )
            kept = [
                f
                for f in findings
                if f["category"] == "preexisting_owner_skip_kept"
            ]
            new_skip = [
                f for f in findings if f["category"] == "new_bazel2gn_skip"
            ]
            self.assertEqual(len(kept), 1, findings)
            self.assertEqual(new_skip, [], findings)

            # Changing srcs breaks owner_kept_skips.
            _write_file(
                tmpdir,
                "src/dep/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                + "# Owner-kept shared_library mirror.\n"
                + "# @bazel2gn:skip\n"
                + "fx_cc_library(\n"
                + '    name = "prebuilt_tbl",\n'
                + '    srcs = ["a.cc", "b.cc"],\n'
                + '    visibility = [":__pkg__", "//src/consumer:__pkg__"],\n'
                + ")\n",
            )
            findings2 = _run_migration_sanity(
                tmpdir,
                base,
                "src/consumer",
                [
                    "src/consumer/BUILD.gn",
                    "src/consumer/BUILD.bazel",
                    "src/dep/BUILD.gn",
                    "src/dep/BUILD.bazel",
                ],
            )
            kept2 = [
                f
                for f in findings2
                if f["category"] == "preexisting_owner_skip_kept"
            ]
            self.assertEqual(kept2, [], findings2)

    def test_disconnected_zero_rdep_package_migrated_flagged(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    "bundles/BUILD.gn": (
                        'group("bundles") {\n  deps = ["//src/live"]\n}\n'
                    ),
                    "src/dead/BUILD.gn": 'source_set("dead") {\n  sources = ["a.cc"]\n}\n',
                    "src/live/BUILD.gn": 'source_set("live") {\n  sources = ["b.cc"]\n}\n',
                },
            )
            _write_file(
                tmpdir,
                "src/dead/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                + 'fx_cc_library(\n    name = "dead",\n    srcs = ["a.cc"],\n)\n',
            )
            _write_file(
                tmpdir,
                "src/dead/BUILD.gn",
                "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n",
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/dead",
                ["src/dead/BUILD.bazel", "src/dead/BUILD.gn"],
            )
            hits = [
                f
                for f in findings
                if f["category"] == "disconnected_zero_rdep_package_migrated"
                and f["severity"] == "error"
            ]
            self.assertEqual(len(hits), 1, findings)

            _write_file(
                tmpdir,
                "src/live/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                + 'fx_cc_library(\n    name = "live",\n    srcs = ["b.cc"],\n    visibility = ["//bundles:__pkg__"],\n)\n',
            )
            _write_file(
                tmpdir,
                "src/live/BUILD.gn",
                "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n",
            )
            findings_live = _run_migration_sanity(
                tmpdir,
                base,
                "src/live",
                ["src/live/BUILD.bazel", "src/live/BUILD.gn"],
            )
            hits_live = [
                f
                for f in findings_live
                if f["category"] == "disconnected_zero_rdep_package_migrated"
            ]
            self.assertEqual(hits_live, [], findings_live)

    def test_undeclared_cc_header_caller_blocked_with_missing_gn_dep_edge(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                    "src/BUILD.gn": HEADER + 'group("src") {}\n',
                    "src/direct.cc": '#include "src/hdr_top/top.h"\n',
                    "src/hdr_top/BUILD.gn": HEADER
                    + 'source_set("hdr_top") {\n  public = [ "top.h" ]\n}\n',
                    "src/hdr_top/top.h": "#pragma once\n",
                    "src/hdr_root/BUILD.gn": HEADER
                    + 'source_set("hdr_root") {\n  public = [ "hdr.h" ]\n}\n',
                    "src/hdr_root/hdr.h": "#pragma once\n",
                    "src/consumer_a/BUILD.gn": HEADER
                    + 'source_set("consumer_a") {\n  sources = [ "a.cc" ]\n}\n',
                    "src/consumer_a/a.cc": '#include "src/hdr_root/hdr.h"\n',
                    "src/area/hdr_rel/BUILD.gn": HEADER
                    + 'source_set("hdr_rel") {\n  public = [ "rel.h" ]\n}\n',
                    "src/area/hdr_rel/rel.h": "#pragma once\n",
                    "src/area/consumer_b/BUILD.gn": HEADER
                    + 'source_set("consumer_b") {\n  sources = [ "b.cc" ]\n}\n',
                    "src/area/consumer_b/b.cc": '#include "../hdr_rel/rel.h"\n',
                    "src/hdr_unused/BUILD.gn": HEADER
                    + 'source_set("hdr_unused") {\n  public = [ "unused.h" ]\n}\n',
                    "src/hdr_unused/unused.h": "#pragma once\n",
                    "src/orphaned/unbuilt/scratch.cc": '#include "src/hdr_unused/unused.h"\n',
                    "src/consumer_untracked/BUILD.gn": HEADER
                    + 'source_set("consumer_untracked") {}\n',
                },
            )
            # Untracked local file must not count as a live caller.
            _write_file(
                tmpdir,
                "src/consumer_untracked/scratch.cc",
                '#include "src/hdr_unused/unused.h"\n',
            )

            # 1. Repo-root #include caller blocks pre-migration with missing GN dep edge.
            pre_root = _run_migration_sanity(tmpdir, base, "src/hdr_root", [])
            self.assertEqual(len(pre_root), 1, pre_root)
            self.assertEqual(
                pre_root[0]["category"], "target_blocked_by_unmigrated_deps"
            )
            self.assertEqual(pre_root[0]["severity"], "INFO")
            self.assertIn("missing GN dependency edge", pre_root[0]["message"])
            self.assertIn("src/consumer_a/a.cc", pre_root[0]["message"])

            # Creating BUILD.bazel anyway triggers missing_gn_dependency_edge error.
            _write_file(
                tmpdir,
                "src/hdr_root/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                + 'fx_cc_library(\n    name = "hdr_root",\n    hdrs = ["hdr.h"],\n)\n',
            )
            post_root = _run_migration_sanity(
                tmpdir, base, "src/hdr_root", ["src/hdr_root/BUILD.bazel"]
            )
            err_root = [
                f
                for f in post_root
                if f["category"] == "missing_gn_dependency_edge"
                and f["severity"] == "error"
            ]
            self.assertEqual(len(err_root), 1, post_root)
            self.assertIn("src/consumer_a/a.cc", err_root[0]["message"])
            self.assertNotIn(
                "disconnected_zero_rdep_package_migrated",
                {f["category"] for f in post_root},
            )

            # 2. Relative #include caller blocks similarly.
            pre_rel = _run_migration_sanity(
                tmpdir, base, "src/area/hdr_rel", []
            )
            self.assertEqual(len(pre_rel), 1, pre_rel)
            self.assertEqual(
                pre_rel[0]["category"], "target_blocked_by_unmigrated_deps"
            )
            self.assertIn("missing GN dependency edge", pre_rel[0]["message"])
            self.assertIn("src/area/consumer_b/b.cc", pre_rel[0]["message"])

            # 3. File directly inside top-level src/ with src/BUILD.gn counts as caller.
            pre_top = _run_migration_sanity(tmpdir, base, "src/hdr_top", [])
            self.assertEqual(len(pre_top), 1, pre_top)
            self.assertEqual(
                pre_top[0]["category"], "target_blocked_by_unmigrated_deps"
            )
            self.assertIn("missing GN dependency edge", pre_top[0]["message"])
            self.assertIn("src/direct.cc", pre_top[0]["message"])

            # 4. Orphaned file under top-level src/ without intermediate BUILD file and
            #    untracked file are ignored, so unused header pkg remains dead code.
            pre_unused = _run_migration_sanity(
                tmpdir, base, "src/hdr_unused", []
            )
            self.assertEqual(len(pre_unused), 1, pre_unused)
            self.assertEqual(
                pre_unused[0]["category"], "target_blocked_by_unmigrated_deps"
            )
            self.assertIn(
                "disconnected from the GN/Bazel build graph",
                pre_unused[0]["message"],
            )
            _write_file(
                tmpdir,
                "src/hdr_unused/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                + 'fx_cc_library(\n    name = "hdr_unused",\n    hdrs = ["unused.h"],\n)\n',
            )
            post_unused = _run_migration_sanity(
                tmpdir, base, "src/hdr_unused", ["src/hdr_unused/BUILD.bazel"]
            )
            self.assertIn(
                "disconnected_zero_rdep_package_migrated",
                {f["category"] for f in post_unused},
                post_unused,
            )

    def test_ancillary_preexisting_targets_exempted(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/upstream/BUILD.bazel": (
                        HEADER
                        + 'load("//build/bazel/rules/packages:defs.bzl", "fx_package")\n'
                        + 'load("//build/bazel/rules/rust:defs.bzl", "rustc_test")\n\n'
                        + "rustc_test(\n"
                        + '    name = "bin_test",\n'
                        + '    srcs = ["lib.rs"],\n'
                        + ")\n\n"
                        + "fx_package(\n"
                        + '    name = "upstream",\n'
                        + '    test_components = [":bin_comp"],\n'
                        + ")\n\n"
                        + "fx_package(\n"
                        + '    name = "package-debug",\n'
                        + '    visibility = ["//src/other:__pkg__"],\n'
                        + ")\n"
                    ),
                    "src/upstream/BUILD.gn": (
                        HEADER
                        + 'fuchsia_package("upstream") {\n'
                        + '  deps = [ ":bin_comp" ]\n'
                        + "}\n"
                    ),
                    "src/caller/BUILD.gn": (HEADER + 'group("caller") {\n}\n'),
                },
            )
            _write_file(
                tmpdir,
                "src/upstream/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/packages:defs.bzl", "fx_package")\n'
                + 'load("//build/bazel/rules/rust:defs.bzl", "rustc_test")\n\n'
                + "rustc_test(\n"
                + '    name = "bin_test",\n'
                + '    srcs = ["lib.rs"],\n'
                + ")\n\n"
                + "fx_package(\n"
                + '    name = "upstream",\n'
                + '    test_components = [":bin_comp"],\n'
                + ")\n\n"
                + "fx_package(\n"
                + '    name = "package-debug",\n'
                + "    visibility = [\n"
                + '        "//src/caller:__pkg__",\n'
                + '        "//src/other:__pkg__",\n'
                + "    ],\n"
                + ")\n",
            )
            _write_file(
                tmpdir,
                "src/caller/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/packages:defs.bzl", "fx_package")\n'
                + 'load("//build/bazel/rules/rust:defs.bzl", "rustc_test")\n'
                + 'load("//build/bazel/rules/testing:defs.bzl", "fx_unittest_package")\n\n'
                + "rustc_test(\n"
                + '    name = "caller_test",\n'
                + '    srcs = ["caller.rs"],\n'
                + ")\n\n"
                + "fx_unittest_package(\n"
                + '    name = "caller_tests",\n'
                + '    unit_tests = [":caller_test"],\n'
                + ")\n",
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/caller",
                ["src/caller/BUILD.bazel", "src/upstream/BUILD.bazel"],
            )
            ancillary_hits = [
                f
                for f in findings
                if f.get("file") == "src/upstream/BUILD.bazel"
                or f.get("category") == "duplicate_gn_fuchsia_package"
            ]
            self.assertEqual(ancillary_hits, [], findings)
            caller_manual = [
                f
                for f in findings
                if f.get("file") == "src/caller/BUILD.bazel"
                and f.get("category") == "missing_manual_tag_on_packaged_test"
            ]
            self.assertEqual(len(caller_manual), 1, findings)


def _run_check_script(
    script_name: str,
    repo: str,
    base_sha: str,
    target_dir: str,
    changed_files: list[str],
) -> list[dict]:
    checks_dir = os.path.dirname(os.path.abspath(__file__))
    script_path = os.path.join(checks_dir, script_name)
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")}
    env.update(
        {
            "PLANTER_WORKDIR": repo,
            "PLANTER_TARGET_DIR": target_dir,
            "PLANTER_TARGET_DIRS": target_dir,
            "PLANTER_CHANGE_BASE": base_sha,
            "PLANTER_RESOLVED_CHANGE_BASE": base_sha,
            "PLANTER_CHANGED_FILES": "\n".join(changed_files),
            "PLANTER_SKIP_BUILD": "1",
        }
    )
    out = subprocess.run(
        ["bash", script_path],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if not out.stdout.strip():
        raise AssertionError(
            f"{script_name} exited {out.returncode} with empty stdout; stderr:\n{out.stderr}"
        )
    return json.loads(out.stdout)


class FuzzingRulesConvertibilityTest(unittest.TestCase):
    def test_fuchsia_library_fuzzer_with_ordinary_targets_is_migratable(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            gn_rel = "src/lib/foo/BUILD.gn"
            base = _init_repo(
                tmpdir,
                {
                    gn_rel: HEADER
                    + 'import("//build/fuzzing/fuchsia_library_fuzzer.gni")\n'
                    + 'import("//build/fuzz.gni")\n\n'
                    + 'source_set("foo") {\n  sources = [ "foo.cc" ]\n}\n\n'
                    + 'fuchsia_library_fuzzer("foo-fuzzer") {\n'
                    + '  sources = [ "foo_fuzzer.cc" ]\n'
                    + '  deps = [ ":foo" ]\n'
                    + "}\n\n"
                    + 'fuchsia_fuzzer_component("foo-fuzzer-component") {\n'
                    + '  manifest = "meta/foo-fuzzer.cml"\n'
                    + '  deps = [ ":foo-fuzzer" ]\n'
                    + "}\n\n"
                    + 'fuchsia_fuzzer_package("foo-fuzzers") {\n'
                    + '  cpp_fuzzer_components = [ ":foo-fuzzer-component" ]\n'
                    + "}\n",
                },
            )
            findings = _run_migration_sanity(tmpdir, base, "src/lib/foo", [])
            cats = [(f["category"], f["severity"]) for f in findings]
            self.assertNotIn(
                ("target_blocked_by_unmigrated_deps", "INFO"), cats, findings
            )
            self.assertIn(
                ("missing_target_bazel_file", "error"), cats, findings
            )


class DriverDmlBindAndDevicetreeRulesTest(unittest.TestCase):
    def test_convertible_driver_dml_bind_devicetree_rules_enforced(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            constants_go = (
                "package bazel2gn\n"
                "var bazelRuleToGNTemplate = map[string]string{\n"
                '\t"cc_driver": "fuchsia_cc_driver",\n'
                '\t"rust_driver": "fuchsia_rust_driver",\n'
                '\t"deprecated_do_not_use_legacy_dfv1_cc_driver": "fuchsia_cc_driver",\n'
                '\t"deprecated_do_not_use_legacy_dfv1_driver_component": "fuchsia_driver_component",\n'
                '\t"driver_component": "fuchsia_driver_component",\n'
                '\t"driver_bind_bytecode": "driver_bind_rules",\n'
                '\t"driver_bind_bytecode_test": noGNEquivalent,\n'
                '\t"dml_outputs": "fuchsia_driver_dml",\n'
                '\t"dml_parser_cc_library": "fuchsia_driver_dml_cpp_parser",\n'
                '\t"dml_parser_rust_library": "fuchsia_driver_dml_rust_parser",\n'
                '\t"devicetree_visitor": "devicetree_visitor",\n'
                '\t"dtb": "dtb",\n'
                "}\n"
            )
            base = _init_repo(
                tmpdir,
                {
                    "build/tools/bazel2gn/constants.go": constants_go,
                    "src/devices/drv/BUILD.gn": (
                        HEADER
                        + 'import("//build/drivers.gni")\n\n'
                        + 'driver_bind_rules("drv_bind") {\n'
                        + '  rules = "drv.bind"\n'
                        + "}\n"
                        + 'fuchsia_cc_driver("drv-driver") {\n'
                        + '  sources = [ "drv.cc" ]\n'
                        + "}\n"
                        + 'fuchsia_driver_component("drv") {\n'
                        + '  manifest = "meta/drv.cml"\n'
                        + '  deps = [ ":drv-driver", ":drv_bind" ]\n'
                        + "}\n"
                    ),
                    "src/caller/BUILD.gn": (
                        HEADER
                        + 'group("caller") { deps = [ "//src/devices/drv:drv" ] }\n'
                    ),
                },
            )
            _write_file(
                tmpdir,
                "src/devices/drv/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/bind:driver_bind_bytecode.bzl", "driver_bind_bytecode")\n'
                + 'load("//build/bazel/rules/bind:driver_bind_bytecode_test.bzl", "driver_bind_bytecode_test")\n'
                + 'load("//build/bazel/rules/drivers:cc_driver.bzl", "cc_driver")\n'
                + 'load("//build/bazel/rules/drivers:driver_component.bzl", "driver_component")\n\n'
                + "# @bazel2gn:skip\n"
                + 'driver_bind_bytecode(\n    name = "drv_bind",\n    src = "drv.bind",\n)\n\n'
                + "# @bazel2gn:skip\n"
                + 'driver_bind_bytecode_test(\n    name = "drv_bind_test",\n    bytecode = ":drv_bind",\n    test_specification = "tests.json",\n)\n\n'
                + "# @bazel2gn:skip\n"
                + 'cc_driver(\n    name = "drv-driver",\n    srcs = ["drv.cc"],\n)\n\n'
                + 'driver_component(\n    name = "drv",\n    manifest = "meta/drv.cml",\n    deps = [":drv-driver", ":drv_bind"],\n    visibility = ["//src/caller:__pkg__"],\n)\n',
            )
            _write_file(
                tmpdir,
                "src/devices/drv/BUILD.gn",
                HEADER
                + 'import("//build/bind/bind.gni")\n'
                + 'import("//build/drivers.gni")\n\n'
                + 'fuchsia_cc_driver("drv-driver") {\n'
                + '  sources = [ "drv.cc" ]\n'
                + "}\n\n"
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'import("//build/tools/bazel2gn/bazel_migration.gni")\n\n'
                + 'fuchsia_driver_component("drv") {\n'
                + '  manifest = "meta/drv.cml"\n'
                + '  deps = [ ":drv-driver", ":drv_bind" ]\n'
                + '  visibility = [ "//src/caller:*" ]\n'
                + "}\n",
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/devices/drv",
                ["src/devices/drv/BUILD.bazel", "src/devices/drv/BUILD.gn"],
            )
            cats = {f["category"] for f in findings}
            self.assertIn("duplicate_target_above_sentinel", cats, findings)
            self.assertIn("skipped_convertible_target", cats, findings)
            self.assertIn("redundant_bazel2gn_skip", cats, findings)
            self.assertIn("unused_gn_import", cats, findings)

    def test_case2_bib_driver_and_tests_pass_cleanly(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            constants_go = (
                "package bazel2gn\n"
                "var bazelRuleToGNTemplate = map[string]string{\n"
                '\t"rust_driver": "fuchsia_rust_driver",\n'
                '\t"driver_component": "fuchsia_driver_component",\n'
                '\t"driver_bind_bytecode": "driver_bind_rules",\n'
                '\t"driver_bind_bytecode_test": noGNEquivalent,\n'
                '\t"dml_outputs": "fuchsia_driver_dml",\n'
                '\t"dml_parser_rust_library": "fuchsia_driver_dml_rust_parser",\n'
                '\t"rustc_test": "rustc_test",\n'
                '\t"fx_unittest_package": "fuchsia_unittest_package",\n'
                '\t"test_suite": noGNEquivalent,\n'
                "}\n"
            )
            base_bz = (
                HEADER
                + 'load("@rules_fuchsia//fuchsia:assembly.bzl", "fuchsia_prebuilt_package")\n\n'
                + "fuchsia_prebuilt_package(\n"
                + '    name = "saradc",\n'
                + '    archive = "@gn_targets//src/devices/adc/saradc:saradc",\n'
                + '    visibility = ["//boards:__subpackages__"],\n'
                + ")\n"
            )
            base_gn = (
                HEADER
                + 'import("//build/bind/bind.gni")\n'
                + 'import("//build/components.gni")\n'
                + 'import("//build/drivers.gni")\n\n'
                + 'group("tests") {\n'
                + "  testonly = true\n"
                + "  deps = [\n"
                + '    ":saradc-test",\n'
                + '    ":saradc_bind_test",\n'
                + "  ]\n"
                + "}\n\n"
                + 'driver_bind_rules("saradc_bind") {\n'
                + '  rules = "meta/saradc.bind"\n'
                + '  bind_output = "saradc.bindbc"\n'
                + '  tests = "meta/bind_tests.json"\n'
                + "}\n\n"
                + 'fuchsia_driver_dml("saradc_dml") {\n'
                + '  dml = "meta/saradc.dml"\n'
                + "}\n\n"
                + 'fuchsia_driver_dml_rust_parser("saradc_dml_cfg") {\n'
                + '  dml_label = ":saradc_dml"\n'
                + "}\n\n"
                + 'fuchsia_rust_driver("saradc-driver") {\n'
                + '  output_name = "saradc"\n'
                + '  edition = "2024"\n'
                + "  with_unit_tests = true\n"
                + '  sources = [ "src/lib.rs" ]\n'
                + '  deps = [ ":saradc_dml_cfg" ]\n'
                + "}\n\n"
                + 'fuchsia_driver_component("saradc-component") {\n'
                + '  component_name = "saradc"\n'
                + '  dml_label = ":saradc_dml"\n'
                + '  deps = [ ":saradc-driver", ":saradc_bind" ]\n'
                + "}\n\n"
                + 'fuchsia_driver_package("saradc") {\n'
                + '  package_name = "saradc"\n'
                + '  driver_components = [ ":saradc-component" ]\n'
                + "}\n\n"
                + 'fuchsia_unittest_package("saradc-test") {\n'
                + '  deps = [ ":saradc-driver_test" ]\n'
                + "}\n"
            )
            base = _init_repo(
                tmpdir,
                {
                    "build/tools/bazel2gn/constants.go": constants_go,
                    "build/bazel/rules/bind/BUILD.bazel": HEADER,
                    "build/bazel/rules/bind/driver_bind_bytecode.bzl": "# stub\n",
                    "build/bazel/rules/bind/driver_bind_bytecode_test.bzl": "# stub\n",
                    "build/bazel/rules/drivers/BUILD.bazel": HEADER,
                    "build/bazel/rules/drivers/dml_outputs.bzl": "# stub\n",
                    "build/bazel/rules/drivers/dml_parser_rust_library.bzl": "# stub\n",
                    "build/bazel/rules/drivers/driver_component.bzl": "# stub\n",
                    "build/bazel/rules/drivers/rust_driver.bzl": "# stub\n",
                    "build/bazel/rules/rust/BUILD.bazel": HEADER,
                    "build/bazel/rules/rust/rustc_test.bzl": "# stub\n",
                    "build/bazel/rules/testing/BUILD.bazel": HEADER,
                    "build/bazel/rules/testing/fx_test.bzl": "# stub\n",
                    "build/bazel/rules/testing/fx_unittest_package.bzl": "# stub\n",
                    "src/devices/bin/driver_runtime/BUILD.bazel": (
                        HEADER
                        + 'package(default_visibility = ["//visibility:public"])\n'
                    ),
                    "src/devices/adc/saradc/src/lib.rs": (
                        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn it_works() {}\n}\n"
                    ),
                    "src/devices/adc/saradc/meta/saradc.bind": "\n",
                    "src/devices/adc/saradc/meta/saradc.dml": "{}\n",
                    "src/devices/adc/saradc/meta/bind_tests.json": "[]\n",
                    "src/devices/adc/saradc/BUILD.bazel": base_bz,
                    "src/devices/adc/saradc/BUILD.gn": base_gn,
                    "boards/vim3/BUILD.bazel": (
                        HEADER
                        + 'fuchsia_board_input_bundle(\n    name = "main",\n    drivers = ["//src/devices/adc/saradc"],\n)\n'
                    ),
                    "src/devices/BUILD.gn": (
                        HEADER
                        + 'import("//build/bazel/bazel_test_suite.gni")\n\n'
                        + 'bazel_test_suite("bazel_tests") {\n'
                        + '  tests = [ "//src/devices/..." ]\n'
                        + "}\n\n"
                        + 'group("tests") {\n'
                        + "  testonly = true\n"
                        + '  deps = [ ":bazel_tests", "adc/saradc:tests" ]\n'
                        + "}\n"
                    ),
                    "src/BUILD.gn": HEADER
                    + 'group("tests") { testonly = true deps = [ "devices:tests" ] }\n',
                    "BUILD.gn": HEADER
                    + 'group("tests") { testonly = true deps = [ "//src:tests" ] }\n',
                },
            )
            _write_file(
                tmpdir,
                "src/devices/adc/saradc/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/bind:driver_bind_bytecode.bzl", "driver_bind_bytecode")\n'
                + 'load("//build/bazel/rules/bind:driver_bind_bytecode_test.bzl", "driver_bind_bytecode_test")\n'
                + 'load("//build/bazel/rules/drivers:dml_outputs.bzl", "dml_outputs")\n'
                + 'load("//build/bazel/rules/drivers:dml_parser_rust_library.bzl", "dml_parser_rust_library")\n'
                + 'load("//build/bazel/rules/drivers:driver_component.bzl", "driver_component")\n'
                + 'load("//build/bazel/rules/drivers:rust_driver.bzl", "rust_driver")\n'
                + 'load("//build/bazel/rules/rust:rustc_test.bzl", "rustc_test")\n'
                + 'load("//build/bazel/rules/testing:fx_unittest_package.bzl", "fx_unittest_package")\n'
                + 'load("@rules_fuchsia//fuchsia:assembly.bzl", "fuchsia_prebuilt_package")\n\n'
                + "driver_bind_bytecode(\n"
                + '    name = "saradc_bind",\n'
                + '    bind_output = "saradc.bindbc",\n'
                + '    src = "meta/saradc.bind",\n'
                + ")\n\n"
                + "driver_bind_bytecode_test(\n"
                + '    name = "saradc_bind_test",\n'
                + '    bytecode = ":saradc_bind",\n'
                + '    test_specification = "meta/bind_tests.json",\n'
                + ")\n\n"
                + "dml_outputs(\n"
                + '    name = "saradc_dml",\n'
                + '    dml = "meta/saradc.dml",\n'
                + ")\n\n"
                + "dml_parser_rust_library(\n"
                + '    name = "saradc_dml_cfg",\n'
                + '    dml = ":saradc_dml",\n'
                + ")\n\n"
                + "rust_driver(\n"
                + '    name = "saradc-driver",\n'
                + '    srcs = ["src/lib.rs"],\n'
                + '    edition = "2024",\n'
                + '    output_name = "saradc",\n'
                + '    deps = [":saradc_dml_cfg"],\n'
                + ")\n\n"
                + "driver_component(\n"
                + '    name = "saradc-component",\n'
                + '    component_name = "saradc",\n'
                + '    dml = ":saradc_dml",\n'
                + '    deps = [":saradc-driver", ":saradc_bind"],\n'
                + ")\n\n"
                + "# @bazel2gn:skip\n"
                + "fuchsia_prebuilt_package(\n"
                + '    name = "saradc",\n'
                + '    archive = "@gn_targets//src/devices/adc/saradc:saradc",\n'
                + '    visibility = ["//boards/vim3:__pkg__"],\n'
                + ")\n\n"
                + "rustc_test(\n"
                + '    name = "saradc_bin_test",\n'
                + '    crate = ":saradc-driver_cdylib",\n'
                + '    link_deps = ["//src/devices/bin/driver_runtime"],\n'
                + '    tags = ["manual"],\n'
                + '    target_compatible_with = ["@platforms//os:fuchsia"],\n'
                + ")\n\n"
                + "fx_unittest_package(\n"
                + '    name = "saradc-test",\n'
                + '    unit_tests = [":saradc_bin_test"],\n'
                + ")\n",
            )
            _write_file(
                tmpdir,
                "src/devices/adc/saradc/BUILD.gn",
                HEADER
                + 'import("//build/drivers.gni")\n\n'
                + 'group("tests") {\n'
                + "  testonly = true\n"
                + '  deps = [ ":saradc-test" ]\n'
                + "}\n\n"
                + 'fuchsia_driver_package("saradc") {\n'
                + '  package_name = "saradc"\n'
                + '  driver_components = [ ":saradc-component" ]\n'
                + "}\n\n"
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'import("//build/tools/bazel2gn/bazel_migration.gni")\n\n'
                + 'driver_bind_rules("saradc_bind") {\n'
                + '  rules = "meta/saradc.bind"\n'
                + '  bind_output = "saradc.bindbc"\n'
                + "}\n\n"
                + 'fuchsia_driver_dml("saradc_dml") {\n'
                + '  dml = "meta/saradc.dml"\n'
                + "}\n\n"
                + 'fuchsia_driver_dml_rust_parser("saradc_dml_cfg") {\n'
                + '  dml_label = ":saradc_dml"\n'
                + "}\n\n"
                + 'fuchsia_rust_driver("saradc-driver") {\n'
                + '  output_name = "saradc"\n'
                + '  edition = "2024"\n'
                + '  sources = [ "src/lib.rs" ]\n'
                + '  deps = [ ":saradc_dml_cfg" ]\n'
                + "}\n\n"
                + 'fuchsia_driver_component("saradc-component") {\n'
                + '  component_name = "saradc"\n'
                + '  dml_label = ":saradc_dml"\n'
                + '  deps = [ ":saradc-driver", ":saradc_bind" ]\n'
                + "}\n\n"
                + 'rustc_test("saradc_bin_test") {\n'
                + '  edition = "2024"\n'
                + '  sources = [ "src/lib.rs" ]\n'
                + '  deps = [ ":saradc_dml_cfg" ]\n'
                + '  link_deps = [ "//src/devices/bin/driver_runtime:driver_runtime" ]\n'
                + "}\n\n"
                + 'fuchsia_unittest_package("saradc-test") {\n'
                + '  package_name = "saradc-test-gn"\n'
                + '  deps = [ ":saradc_bin_test" ]\n'
                + "}\n",
            )
            changed = [
                "src/devices/adc/saradc/BUILD.bazel",
                "src/devices/adc/saradc/BUILD.gn",
            ]
            for check_script in (
                "migration_sanity.sh",
                "gn_target_type_parity.sh",
                "gn_attr_parity.sh",
                "gn_dep_parity.sh",
                "bazel_minimality.sh",
                "cq_reachability.sh",
            ):
                res = _run_check_script(
                    check_script,
                    tmpdir,
                    base,
                    "src/devices/adc/saradc",
                    changed,
                )
                blocking = [
                    f
                    for f in res
                    if str(f.get("severity", "")).lower()
                    in ("error", "warning")
                    # buildifier_format fires when the prebuilt buildifier is absent
                    # or differs.
                    and f.get("category") != "buildifier_format"
                ]
                self.assertEqual(blocking, [], f"{check_script}: {res}")

    def test_legacy_dfv1_allowlist_enforced(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            allowlist = (
                HEADER
                + "DEPRECATED_LEGACY_DFV1_PACKAGES = [\n"
                + '    "//src/devices/allowed",\n'
                + "]\n"
            )
            base = _init_repo(
                tmpdir,
                {
                    "build/bazel/rules/drivers/legacy_dfv1_allowlist.bzl": allowlist,
                    "src/devices/allowed/BUILD.gn": HEADER
                    + 'group("tests") {}\n',
                    "src/devices/blocked/BUILD.gn": HEADER
                    + 'group("tests") {}\n',
                },
            )
            bz_body = (
                HEADER
                + 'load("//build/bazel/rules/drivers:deprecated_legacy_dfv1.bzl", "deprecated_do_not_use_legacy_dfv1_cc_driver")\n\n'
                + "deprecated_do_not_use_legacy_dfv1_cc_driver(\n"
                + '    name = "drv",\n'
                + '    srcs = ["drv.cc"],\n'
                + '    visibility = ["//bundles/assembly:__subpackages__"],\n'
                + ")\n"
            )
            _write_file(tmpdir, "src/devices/allowed/BUILD.bazel", bz_body)
            ok_findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/devices/allowed",
                ["src/devices/allowed/BUILD.bazel"],
            )
            self.assertEqual(
                [
                    f
                    for f in ok_findings
                    if f["category"] == "unallowlisted_legacy_dfv1_driver"
                ],
                [],
                ok_findings,
            )

            _write_file(tmpdir, "src/devices/blocked/BUILD.bazel", bz_body)
            bad_findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/devices/blocked",
                ["src/devices/blocked/BUILD.bazel"],
            )
            self.assertEqual(
                len(
                    [
                        f
                        for f in bad_findings
                        if f["category"] == "unallowlisted_legacy_dfv1_driver"
                    ]
                ),
                1,
                bad_findings,
            )

    def test_cc_header_deps_host_zx_ignores_host_tests_suite_and_bind_test(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "zircon/system/public/zircon/types.h": "typedef int zx_status_t;\n",
                    "zircon/system/ulib/zx/include/lib/zx/result.h": "#include <zircon/types.h>\n",
                    "zircon/system/ulib/zx/BUILD.bazel": (
                        HEADER
                        + "idk_cc_source_library_zx(\n"
                        + '    name = "zx",\n'
                        + '    hdrs = ["include/lib/zx/result.h"],\n'
                        + ")\n"
                    ),
                    "src/devices/adc/BUILD.gn": HEADER + 'group("tests") {}\n',
                },
            )
            _write_file(
                tmpdir, "src/devices/adc/adc.cc", "#include <lib/zx/result.h>\n"
            )
            _write_file(
                tmpdir,
                "src/devices/adc/BUILD.bazel",
                HEADER
                + "test_suite(\n"
                + '    name = "host_tests",\n'
                + '    tests = [":adc_bind_test"],\n'
                + ")\n\n"
                + "driver_bind_bytecode_test(\n"
                + '    name = "adc_bind_test",\n'
                + '    bytecode = ":adc_bind",\n'
                + '    test_specification = "tests.json",\n'
                + ")\n\n"
                + "cc_driver(\n"
                + '    name = "adc-driver",\n'
                + '    srcs = ["adc.cc"],\n'
                + '    deps = ["//zircon/system/ulib/zx"],\n'
                + ")\n",
            )
            res_ok = _run_check_script(
                "cc_header_deps_and_annotations.sh",
                tmpdir,
                base,
                "src/devices/adc",
                ["src/devices/adc/BUILD.bazel"],
            )
            zx_hits = [
                f
                for f in res_ok
                if f["category"] == "missing_upstream_zx_host_public_dep"
            ]
            self.assertEqual(zx_hits, [], res_ok)

            # Adding an actual host_cc_test reaching //zircon/system/ulib/zx IS caught.
            _write_file(
                tmpdir,
                "src/devices/adc/BUILD.bazel",
                HEADER
                + "host_cc_test(\n"
                + '    name = "adc_host_test",\n'
                + '    srcs = ["adc.cc"],\n'
                + '    deps = ["//zircon/system/ulib/zx"],\n'
                + ")\n",
            )
            res_host = _run_check_script(
                "cc_header_deps_and_annotations.sh",
                tmpdir,
                base,
                "src/devices/adc",
                ["src/devices/adc/BUILD.bazel"],
            )
            zx_host_hits = [
                f
                for f in res_host
                if f["category"] == "missing_upstream_zx_host_public_dep"
            ]
            self.assertEqual(len(zx_host_hits), 1, res_host)

    def test_driver_underscore_rename_and_swapped_driver_name_parity(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/devices/misc/tp/BUILD.gn": (
                        HEADER
                        + 'driver_bind_rules("tp-bind") {\n'
                        + '  rules = "tp.bind"\n'
                        + "}\n\n"
                        + 'fuchsia_cc_driver("tp-driver") {\n'
                        + '  output_name = "tp"\n'
                        + '  sources = [ "tp.cc" ]\n'
                        + "}\n\n"
                        + 'fuchsia_driver_component("tp-sys") {\n'
                        + '  component_name = "tp"\n'
                        + '  deps = [ ":tp-driver", ":tp-bind" ]\n'
                        + "}\n\n"
                        + 'group("tp") {\n'
                        + '  deps = [ ":tp-sys" ]\n'
                        + "}\n"
                    ),
                },
            )
            _write_file(
                tmpdir,
                "src/devices/misc/tp/BUILD.bazel",
                HEADER
                + 'driver_bind_bytecode(name = "tp_bind", src = "tp.bind")\n'
                + 'cc_driver(name = "tp", srcs = ["tp.cc"])\n'
                + 'driver_component(name = "tp-driver", component_name = "tp", deps = [":tp", ":tp_bind"])\n'
                + 'alias(name = "tp_sys", actual = ":tp-driver")\n',
            )
            # Verify swapped `tp-driver` (driver -> component) + renamed `tp` (`output_name = "tp"`):
            _write_file(
                tmpdir,
                "src/devices/misc/tp/BUILD.gn",
                HEADER
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'driver_bind_rules("tp_bind") {\n'
                + '  rules = "tp.bind"\n'
                + "}\n"
                + 'fuchsia_cc_driver("tp") {\n'
                + '  sources = [ "tp.cc" ]\n'
                + "}\n"
                + 'fuchsia_driver_component("tp-driver") {\n'
                + '  component_name = "tp"\n'
                + '  deps = [ ":tp", ":tp_bind" ]\n'
                + "}\n",
            )
            attr_res = _run_check_script(
                "gn_attr_parity.sh",
                tmpdir,
                base,
                "src/devices/misc/tp",
                [
                    "src/devices/misc/tp/BUILD.bazel",
                    "src/devices/misc/tp/BUILD.gn",
                ],
            )
            self.assertEqual(
                [
                    f
                    for f in attr_res
                    if f["category"] == "gn_custom_output_name_dropped"
                ],
                [],
                attr_res,
            )

            # Verify Case 2 forwarding group `group("tp")` + hyphen-to-underscore private targets:
            _write_file(
                tmpdir,
                "src/devices/misc/tp/BUILD.bazel",
                HEADER
                + 'driver_bind_bytecode(name = "tp_bind", src = "tp.bind")\n'
                + 'cc_driver(name = "tp_driver", output_name = "tp", srcs = ["tp.cc"])\n'
                + 'driver_component(name = "tp_sys", component_name = "tp", deps = [":tp_driver", ":tp_bind"])\n'
                + 'alias(name = "tp", actual = ":tp_sys")\n',
            )
            _write_file(
                tmpdir,
                "src/devices/misc/tp/BUILD.gn",
                HEADER
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'driver_bind_rules("tp_bind") {\n'
                + '  rules = "tp.bind"\n'
                + "}\n"
                + 'fuchsia_cc_driver("tp_driver") {\n'
                + '  output_name = "tp"\n'
                + '  sources = [ "tp.cc" ]\n'
                + "}\n"
                + 'fuchsia_driver_component("tp_sys") {\n'
                + '  component_name = "tp"\n'
                + '  deps = [ ":tp_driver", ":tp_bind" ]\n'
                + "}\n"
                + 'group("tp") {\n'
                + '  public_deps = [ ":tp_sys" ]\n'
                + "}\n",
            )
            type_res = _run_check_script(
                "gn_target_type_parity.sh",
                tmpdir,
                base,
                "src/devices/misc/tp",
                [
                    "src/devices/misc/tp/BUILD.bazel",
                    "src/devices/misc/tp/BUILD.gn",
                ],
            )
            self.assertEqual(type_res, [], type_res)

    def test_rust_crates_dep_not_treated_as_blocked_testonly_above_sentinel(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "third_party/rust_crates/BUILD.gn": 'group("serde") {}\n',
                    "third_party/rust_crates/BUILD.bazel": (
                        'package_group(name = "serde_visibility")\n'
                    ),
                    "src/foo/BUILD.gn": HEADER
                    + 'source_set("foo") {\n  sources = [ "foo.cc" ]\n}\n'
                    + 'rustc_library("test_helper") {\n'
                    + "  testonly = true\n"
                    + '  deps = [ "//third_party/rust_crates:serde" ]\n'
                    + "}\n",
                },
            )
            _write_file(
                tmpdir,
                "src/foo/BUILD.bazel",
                HEADER + 'fx_cc_library(name = "foo", srcs = ["foo.cc"])\n',
            )
            _write_file(
                tmpdir,
                "src/foo/BUILD.gn",
                HEADER
                + 'rustc_library("test_helper") {\n'
                + "  testonly = true\n"
                + '  deps = [ "//third_party/rust_crates:serde" ]\n'
                + "}\n"
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'source_set("foo") {\n  sources = [ "foo.cc" ]\n}\n',
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/foo",
                ["src/foo/BUILD.bazel", "src/foo/BUILD.gn"],
            )
            unmigrated = tuple(
                f
                for f in findings
                if f["category"] == "duplicate_target_above_sentinel"
                and "test_helper" in f.get("message", "")
            )
            self.assertEqual(len(unmigrated), 1, findings)

    def test_dead_gn_target_parity_ignores_prefix_sibling_and_non_dep_attrs(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/pkg/live.cc": "int live() { return 0; }\n",
                    "src/pkg/helper.cc": "int helper() { return 0; }\n",
                    "src/pkg/consumer.cc": "int consumer() { return 0; }\n",
                    "src/pkg/friend.cc": "int friend_fn() { return 0; }\n",
                    "src/pkg/BUILD.gn": HEADER
                    + 'source_set("live") {\n  sources = [ "live.cc" ]\n}\n'
                    + 'source_set("foo") {\n  sources = [ "missing.cc" ]\n}\n'
                    + 'source_set("foo_helper") {\n  sources = [ "helper.cc" ]\n}\n'
                    + 'source_set("consumer_of_helper") {\n'
                    + '  sources = [ "consumer.cc" ]\n'
                    + '  deps = [ ":foo_helper" ]\n'
                    + "}\n"
                    + 'source_set("friend_of_foo") {\n'
                    + '  sources = [ "friend.cc" ]\n'
                    + '  visibility = [ ":foo" ]\n'
                    + '  friend = [ ":foo" ]\n'
                    + '  assert_no_deps = [ ":foo" ]\n'
                    + "}\n",
                },
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER + 'fx_cc_library(name = "live", srcs = ["live.cc"])\n',
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.gn",
                HEADER
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'source_set("live") {\n  sources = [ "live.cc" ]\n}\n',
            )
            findings = _run_check_script(
                "gn_target_type_parity.sh",
                tmpdir,
                base,
                "src/pkg",
                ["src/pkg/BUILD.bazel", "src/pkg/BUILD.gn"],
            )
            dead_info = tuple(
                f
                for f in findings
                if f["category"] == "dropped_unbuildable_dead_target"
            )
            missing_err = tuple(
                f
                for f in findings
                if f["category"] == "missing_migrated_target"
            )
            self.assertEqual(len(dead_info), 1, findings)
            self.assertIn("`//src/pkg:foo`", dead_info[0]["message"])
            missing_msgs = "\n".join(f["message"] for f in missing_err)
            for name in ("foo_helper", "consumer_of_helper", "friend_of_foo"):
                self.assertIn(f"`//src/pkg:{name}`", missing_msgs, findings)

    def test_pre_sentinel_order_ignores_same_stem_post_sentinel_target(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/demo/BUILD.gn": HEADER
                    + 'fs_test_suite("demo") {}\n'
                    + 'group("tests") { deps = [ ":demo-fs-tests", "//src/demo/child:tests" ] }\n'
                    + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    + 'rustc_library("demo") { edition = "2024" }\n',
                    "src/demo/BUILD.bazel": HEADER
                    + 'load("//build/bazel/rules/rust:defs.bzl", "rustc_library")\n'
                    + 'rustc_library(name = "demo")\n',
                },
            )

            # Removing a child dep from group("tests") without reordering pre-sentinel
            # targets must pass even though rustc_library("demo") sits below the sentinel.
            _write_file(
                tmpdir,
                "src/demo/BUILD.gn",
                HEADER
                + 'fs_test_suite("demo") {}\n'
                + 'group("tests") { deps = [ ":demo-fs-tests" ] }\n'
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'rustc_library("demo") { edition = "2024" }\n',
            )
            ok_res = _run_migration_sanity(
                tmpdir, base, "src/demo", ["src/demo/BUILD.gn"]
            )
            self.assertEqual(
                [
                    f
                    for f in ok_res
                    if f.get("category")
                    == "reordered_gn_targets_above_sentinel"
                ],
                [],
                ok_res,
            )

            # Reordering pre-sentinel declarations must still trigger the error.
            _write_file(
                tmpdir,
                "src/demo/BUILD.gn",
                HEADER
                + 'group("tests") { deps = [ ":demo-fs-tests" ] }\n'
                + 'fs_test_suite("demo") {}\n'
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'rustc_library("demo") { edition = "2024" }\n',
            )
            bad_res = _run_migration_sanity(
                tmpdir, base, "src/demo", ["src/demo/BUILD.gn"]
            )
            reordered_errs = [
                f
                for f in bad_res
                if f.get("category") == "reordered_gn_targets_above_sentinel"
            ]
            self.assertEqual(len(reordered_errs), 1, bad_res)

    def test_shared_library_above_sentinel_flagged_with_hint(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "build/tools/bazel2gn/constants.go": (
                        "package bazel2gn\n"
                        "var bazelRuleToGNTemplate = map[string]string{\n"
                        '\t"fx_cc_shared_library": "shared_library",\n'
                        "}\n"
                    ),
                    "src/shlib/BUILD.gn": (
                        HEADER
                        + 'shared_library("shlib") {\n'
                        + '  sources = [ "shlib.cc" ]\n'
                        + "}\n\n"
                        + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    ),
                },
            )
            _write_file(
                tmpdir,
                "src/shlib/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:fx_cc_shared_library.bzl", "fx_cc_shared_library")\n\n'
                + 'fx_cc_shared_library(\n    name = "other",\n    srcs = ["other.cc"],\n)\n',
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/shlib",
                ["src/shlib/BUILD.bazel"],
            )
            dup_hits = [
                f
                for f in findings
                if f.get("category") == "duplicate_target_above_sentinel"
            ]
            self.assertEqual(len(dup_hits), 1, findings)
            self.assertIn(
                "fx_cc_shared_library", dup_hits[0].get("remediation", "")
            )


class GnAttrParityAreaSuiteGuardTest(unittest.TestCase):
    def _unrequested_conditions(self, guard_body: str) -> list[dict]:
        with tempfile.TemporaryDirectory() as tmpdir:
            base_gn = (
                HEADER
                + 'import("//build/bazel/bazel_test_suite.gni")\n\n'
                + 'bazel_test_suite("tests") {\n'
                + '  tests = [ "//src/area/..." ]\n'
                + "}\n"
            )
            base = _init_repo(tmpdir, {"src/area/BUILD.gn": base_gn})
            _write_file(
                tmpdir,
                "src/area/BUILD.gn",
                base_gn[: -len("}\n")]
                + "  if (is_asan) {\n"
                + guard_body
                + "  }\n"
                + "}\n",
            )
            findings = _run_check_script(
                "gn_attr_parity.sh",
                tmpdir,
                base,
                "src/area",
                ["src/area/BUILD.gn"],
            )
            return [
                f
                for f in findings
                if f["category"] == "unrequested_gn_condition"
            ]

    def test_exclude_tests_guard_allowed(self):
        self.assertEqual(
            self._unrequested_conditions(
                '    exclude_tests = [ "//src/area/foo:foo_test" ]\n'
            ),
            [],
        )

    def test_other_assignments_still_flagged(self):
        self.assertEqual(
            len(self._unrequested_conditions("    testonly = false\n")), 1
        )


class MigrationSanitySameFileGroupWrapperTest(unittest.TestCase):
    def test_wrapped_gn_pkg_with_external_caller_gets_bazel_fuchsia_package_hint(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "examples/parent/BUILD.gn": HEADER
                    + 'group("parent") {\n  deps = [ "sub" ]\n}\n',
                    "examples/parent/sub/BUILD.gn": HEADER
                    + 'group("sub") {\n  deps = [ ":pkg" ]\n}\n\n'
                    + 'fuchsia_package("pkg") {\n'
                    + '  package_name = "pkg"\n'
                    + "}\n",
                },
            )
            _write_file(
                tmpdir,
                "examples/parent/sub/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules:defs.bzl", "fx_package")\n\n'
                + 'fx_package(\n    name = "pkg",\n)\n',
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "examples/parent/sub",
                ["examples/parent/sub/BUILD.bazel"],
            )
            dup_hits = [
                f
                for f in findings
                if f.get("category") == "duplicate_gn_fuchsia_package"
            ]
            self.assertEqual(len(dup_hits), 1, findings)
            self.assertIn(
                'bazel_fuchsia_package("pkg")',
                str(dup_hits[0].get("remediation", "")),
            )

    def test_nested_repo_migration_sanity_resolves_git_root_and_paths(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _init_repo(tmpdir, {".gitignore": "/vendor/\n"})
            sub_repo = os.path.join(tmpdir, "vendor", "acme")
            os.makedirs(sub_repo)
            sub_base = _init_repo(
                sub_repo,
                {
                    "parent/BUILD.gn": HEADER
                    + 'group("parent") {\n  deps = [ "sub" ]\n}\n',
                    "parent/sub/BUILD.gn": HEADER
                    + 'group("sub") {\n  deps = [ ":pkg" ]\n}\n\n'
                    + 'fuchsia_package("pkg") {\n'
                    + '  package_name = "pkg"\n'
                    + "}\n",
                },
            )
            _write_file(
                sub_repo,
                "parent/sub/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules:defs.bzl", "fx_package")\n\n'
                + 'fx_package(\n    name = "pkg",\n)\n',
            )
            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("PLANTER_")
            }
            env.update(
                {
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": "vendor/acme/parent/sub",
                    "PLANTER_TARGET_DIRS": "vendor/acme/parent/sub",
                    "PLANTER_CHANGE_BASE": sub_base,
                }
            )
            out = subprocess.run(
                ["bash", SCRIPT],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            findings = json.loads(out.stdout)
            dup_hits = [
                f
                for f in findings
                if f.get("category") == "duplicate_gn_fuchsia_package"
            ]
            self.assertEqual(len(dup_hits), 1, findings)
            self.assertEqual(
                dup_hits[0].get("file"), "vendor/acme/parent/sub/BUILD.gn"
            )
            self.assertIn(
                'bazel_fuchsia_package("pkg")',
                str(dup_hits[0].get("remediation", "")),
            )


class MigrationSanityDisconnectedPkgTest(unittest.TestCase):
    def test_grandparent_relative_caller_not_flagged_disconnected(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                    "src/graphics/BUILD.gn": HEADER
                    + 'group("tests") {\n  testonly = true\n  deps = [ "bin/agis:agis-test" ]\n}\n',
                    "src/graphics/bin/agis/BUILD.gn": HEADER
                    + 'executable("agis") {\n  sources = [ "main.cc" ]\n}\n',
                },
            )
            _write_file(
                tmpdir,
                "src/graphics/bin/agis/BUILD.bazel",
                HEADER
                + 'load("@rules_cc//cc:defs.bzl", "cc_binary")\n'
                + 'cc_binary(name = "agis", srcs = ["main.cc"])\n',
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/graphics/bin/agis",
                ["src/graphics/bin/agis/BUILD.bazel"],
            )
            cats = [f["category"] for f in findings]
            self.assertNotIn(
                "disconnected_zero_rdep_package_migrated", cats, findings
            )

    def test_caller_removed_in_cl_still_counts_as_connected_at_base(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                    "src/caller/BUILD.gn": HEADER
                    + 'group("caller") {\n  deps = [ "//src/live:live" ]\n}\n',
                    "src/live/BUILD.gn": HEADER
                    + 'source_set("live") {\n  sources = [ "live.cc" ]\n}\n',
                },
            )
            _write_file(
                tmpdir,
                "src/caller/BUILD.gn",
                HEADER + 'group("caller") {\n  deps = []\n}\n',
            )
            _write_file(
                tmpdir,
                "src/live/BUILD.bazel",
                HEADER
                + 'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                + 'cc_library(name = "live", srcs = ["live.cc"])\n',
            )
            findings = _run_migration_sanity(
                tmpdir,
                base,
                "src/live",
                ["src/caller/BUILD.gn", "src/live/BUILD.bazel"],
            )
            cats = [f["category"] for f in findings]
            self.assertNotIn(
                "disconnected_zero_rdep_package_migrated", cats, findings
            )

    def test_truly_disconnected_pkg_still_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                    "src/dead/BUILD.gn": HEADER
                    + 'source_set("dead") {\n  sources = [ "dead.cc" ]\n}\n',
                },
            )
            _write_file(
                tmpdir,
                "src/dead/BUILD.bazel",
                HEADER
                + 'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                + 'cc_library(name = "dead", srcs = ["dead.cc"])\n',
            )
            findings = _run_migration_sanity(
                tmpdir, base, "src/dead", ["src/dead/BUILD.bazel"]
            )
            cats = [f["category"] for f in findings]
            self.assertIn(
                "disconnected_zero_rdep_package_migrated", cats, findings
            )

    def _run_zero_rdep_fuzzer_pkg(self, fuzzer_packages_gni: str) -> list[dict]:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                    "build/fuzzing/fuzzer_packages.gni": HEADER
                    + fuzzer_packages_gni,
                    "src/fuzz/BUILD.gn": HEADER
                    + 'source_set("fuzz") {\n  sources = [ "fuzz.cc" ]\n}\n',
                },
            )
            _write_file(
                tmpdir,
                "src/fuzz/BUILD.bazel",
                HEADER
                + 'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                + 'cc_library(name = "fuzz", srcs = ["fuzz.cc"])\n',
            )
            return _run_migration_sanity(
                tmpdir, base, "src/fuzz", ["src/fuzz/BUILD.bazel"]
            )

    def test_zero_rdep_pkg_in_excluded_fuzzer_packages_not_flagged(
        self,
    ) -> None:
        findings = self._run_zero_rdep_fuzzer_pkg(
            "excluded_fuzzer_packages = [\n"
            '  "//src/fuzz:fuzz-fuzzers_package",\n'
            "]\n"
        )
        cats = [f["category"] for f in findings]
        self.assertNotIn(
            "disconnected_zero_rdep_package_migrated", cats, findings
        )

    def test_zero_rdep_pkg_without_fuzzer_packages_entry_still_flagged(
        self,
    ) -> None:
        findings = self._run_zero_rdep_fuzzer_pkg(
            "excluded_fuzzer_packages = [\n"
            '  "//src/other:other-fuzzers_package",\n'
            "]\n"
        )
        cats = [f["category"] for f in findings]
        self.assertIn("disconnected_zero_rdep_package_migrated", cats, findings)

    def test_zero_rdep_pkg_only_in_fuzzer_packages_comment_still_flagged(
        self,
    ) -> None:
        findings = self._run_zero_rdep_fuzzer_pkg(
            "excluded_fuzzer_packages = [\n"
            '  # "//src/fuzz:fuzz-fuzzers_package",\n'
            '  "//src/other:other-fuzzers_package",\n'
            "]\n"
        )
        cats = [f["category"] for f in findings]
        self.assertIn("disconnected_zero_rdep_package_migrated", cats, findings)

    def _run_nested_migration_sanity(
        self,
        tmpdir: str,
        sub_repo: str,
        sub_base: str,
        target_dir: str,
        target_dirs: list[str] | None = None,
    ) -> list[dict[str, object]]:
        env = {
            k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")
        }
        env.update(
            {
                "PLANTER_WORKDIR": tmpdir,
                "PLANTER_GIT_ROOT": sub_repo,
                "PLANTER_TARGET_DIR": target_dir,
                "PLANTER_TARGET_DIRS": " ".join(target_dirs or [target_dir]),
                "PLANTER_CHANGE_BASE": sub_base,
            }
        )
        out = subprocess.run(
            ["bash", SCRIPT],
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )
        return json.loads(out.stdout)

    def test_nested_repo_deleted_parent_build_gn_not_flagged_disconnected(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    ".gitignore": "/subrepos/\n",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                },
            )
            sub_repo = os.path.join(tmpdir, "subrepos", "acme")
            os.makedirs(sub_repo)
            sub_base = _init_repo(
                sub_repo,
                {
                    "scripts/BUILD.gn": HEADER
                    + 'group("host_tests") {\n  testonly = true\n  deps = [ "intl:tests" ]\n}\n',
                    "scripts/intl/BUILD.gn": HEADER
                    + 'group("tests") {\n  testonly = true\n  deps = [ "upload:tests" ]\n}\n',
                    "scripts/intl/upload/BUILD.gn": HEADER
                    + 'group("tests") {\n  testonly = true\n  deps = [ ":upload_test" ]\n}\n\n'
                    + 'python_host_test("upload_test") {\n'
                    + '  main_source = "upload_test.py"\n'
                    + "}\n",
                },
            )
            os.unlink(os.path.join(sub_repo, "scripts/intl/upload/BUILD.gn"))
            os.unlink(os.path.join(sub_repo, "scripts/intl/BUILD.gn"))
            _write_file(
                sub_repo,
                "scripts/BUILD.gn",
                HEADER
                + 'import("//build/bazel/bazel_test_suite.gni")\n\n'
                + 'bazel_test_suite("bazel_tests") {\n'
                + '  tests = [ "//subrepos/acme/scripts/..." ]\n'
                + "}\n\n"
                + 'group("host_tests") {\n  testonly = true\n  deps = [ ":bazel_tests" ]\n}\n',
            )
            _write_file(
                sub_repo,
                "scripts/intl/upload/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/host_tests:host_py_test.bzl", "host_py_test")\n\n'
                + 'host_py_test(\n    name = "upload_test",\n    srcs = ["upload_test.py"],\n)\n',
            )
            findings = self._run_nested_migration_sanity(
                tmpdir,
                sub_repo,
                sub_base,
                "subrepos/acme/scripts/intl/upload",
                [
                    "subrepos/acme/scripts/intl/upload",
                    "subrepos/acme/scripts/intl",
                    "subrepos/acme/scripts",
                ],
            )
            cats = [f["category"] for f in findings]
            self.assertNotIn(
                "disconnected_zero_rdep_package_migrated", cats, findings
            )

    def test_nested_repo_sibling_caller_removed_in_cl_not_flagged_disconnected(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    ".gitignore": "/subrepos/\n",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                },
            )
            sub_repo = os.path.join(tmpdir, "subrepos", "acme")
            os.makedirs(sub_repo)
            sub_base = _init_repo(
                sub_repo,
                {
                    "caller/BUILD.gn": HEADER
                    + 'group("caller") {\n  deps = [ "//subrepos/acme/live:live" ]\n}\n',
                    "live/BUILD.gn": HEADER
                    + 'source_set("live") {\n  sources = [ "live.cc" ]\n}\n',
                },
            )
            os.unlink(os.path.join(sub_repo, "caller/BUILD.gn"))
            os.unlink(os.path.join(sub_repo, "live/BUILD.gn"))
            _write_file(
                sub_repo,
                "live/BUILD.bazel",
                HEADER
                + 'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                + 'cc_library(name = "live", srcs = ["live.cc"])\n',
            )
            findings = self._run_nested_migration_sanity(
                tmpdir,
                sub_repo,
                sub_base,
                "subrepos/acme/live",
                ["subrepos/acme/live", "subrepos/acme/caller"],
            )
            cats = [f["category"] for f in findings]
            self.assertNotIn(
                "disconnected_zero_rdep_package_migrated", cats, findings
            )

    def test_nested_repo_deleted_child_pkg_not_flagged_disconnected(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    ".gitignore": "/subrepos/\n",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                },
            )
            sub_repo = os.path.join(tmpdir, "subrepos", "acme")
            os.makedirs(sub_repo)
            sub_base = _init_repo(
                sub_repo,
                {
                    "parent_pkg/BUILD.gn": HEADER
                    + 'source_set("parent_pkg") {\n  sources = [ "p.cc" ]\n}\n',
                    "parent_pkg/sub/BUILD.gn": HEADER
                    + 'source_set("sub") {\n  sources = [ "s.cc" ]\n}\n',
                },
            )
            os.unlink(os.path.join(sub_repo, "parent_pkg/sub/BUILD.gn"))
            _write_file(
                sub_repo,
                "parent_pkg/BUILD.bazel",
                HEADER
                + 'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                + 'cc_library(name = "parent_pkg", srcs = ["p.cc"])\n',
            )
            findings = self._run_nested_migration_sanity(
                tmpdir,
                sub_repo,
                sub_base,
                "subrepos/acme/parent_pkg",
            )
            cats = [f["category"] for f in findings]
            self.assertNotIn(
                "disconnected_zero_rdep_package_migrated", cats, findings
            )

    def test_nested_repo_truly_disconnected_pkg_still_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    ".gitignore": "/subrepos/\n",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                },
            )
            sub_repo = os.path.join(tmpdir, "subrepos", "acme")
            os.makedirs(sub_repo)
            sub_base = _init_repo(
                sub_repo,
                {
                    "dead/BUILD.gn": HEADER
                    + 'source_set("dead") {\n  sources = [ "dead.cc" ]\n}\n',
                },
            )
            _write_file(
                sub_repo,
                "dead/BUILD.bazel",
                HEADER
                + 'load("@rules_cc//cc:defs.bzl", "cc_library")\n'
                + 'cc_library(name = "dead", srcs = ["dead.cc"])\n',
            )
            findings = self._run_nested_migration_sanity(
                tmpdir,
                sub_repo,
                sub_base,
                "subrepos/acme/dead",
            )
            cats = [f["category"] for f in findings]
            self.assertIn(
                "disconnected_zero_rdep_package_migrated", cats, findings
            )

    def test_nested_repo_undeclared_cc_header_caller_missing_gn_dep_edge(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _init_repo(
                tmpdir,
                {
                    ".gn": "",
                    ".gitignore": "/subrepos/\n",
                    "bundles/BUILD.gn": HEADER + 'group("bundles") {}\n',
                },
            )
            sub_repo = os.path.join(tmpdir, "subrepos", "acme")
            os.makedirs(sub_repo)
            sub_base = _init_repo(
                sub_repo,
                {
                    "hdr/BUILD.gn": HEADER
                    + 'source_set("hdr") {\n  public = [ "h.h" ]\n}\n',
                    "hdr/h.h": "#pragma once\n",
                    "consumer/BUILD.gn": HEADER
                    + 'source_set("consumer") {\n  sources = [ "c.cc" ]\n}\n',
                    "consumer/c.cc": '#include "subrepos/acme/hdr/h.h"\n',
                },
            )
            pre = self._run_nested_migration_sanity(
                tmpdir, sub_repo, sub_base, "subrepos/acme/hdr"
            )
            self.assertEqual(len(pre), 1, pre)
            self.assertEqual(
                pre[0]["category"], "target_blocked_by_unmigrated_deps"
            )
            self.assertIn("missing GN dependency edge", pre[0]["message"])
            self.assertIn("subrepos/acme/consumer/c.cc", pre[0]["message"])

            _write_file(
                sub_repo,
                "hdr/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:defs.bzl", "fx_cc_library")\n\n'
                + 'fx_cc_library(\n    name = "hdr",\n    hdrs = ["h.h"],\n)\n',
            )
            post = self._run_nested_migration_sanity(
                tmpdir, sub_repo, sub_base, "subrepos/acme/hdr"
            )
            err_hits = [
                f
                for f in post
                if f["category"] == "missing_gn_dependency_edge"
                and f["severity"] == "error"
            ]
            self.assertEqual(len(err_hits), 1, post)
            self.assertIn("subrepos/acme/consumer/c.cc", err_hits[0]["message"])

    def test_gn_target_type_parity_resolves_local_template_with_side_targets(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/pkg/BUILD.gn": HEADER
                    + 'template("helper_comp") {\n'
                    + '  _cml = "${target_name}_cml"\n'
                    + "  generated_file(_cml) {\n"
                    + '    outputs = [ "${target_gen_dir}/${target_name}.cml" ]\n'
                    + '    contents = "{}"\n'
                    + "  }\n"
                    + "  fuchsia_component(target_name) {\n"
                    + '    manifest_deps = [ ":${_cml}" ]\n'
                    + "  }\n"
                    + "}\n"
                    + 'template("pkg_wrap") {\n'
                    + '  _comp = "${target_name}_comp"\n'
                    + "  helper_comp(_comp) {}\n"
                    + "  fuchsia_test_package(target_name) {\n"
                    + '    deps = [ ":${_comp}" ]\n'
                    + "  }\n"
                    + "}\n"
                    + 'pkg_wrap("my_test_pkg") {}\n'
                    + 'template("lib_with_gen") {\n'
                    + '  action("${target_name}_gen") {}\n'
                    + "  source_set(target_name) {\n"
                    + '    sources = [ "a.cc" ]\n'
                    + "  }\n"
                    + "}\n"
                    + 'lib_with_gen("my_lib") {}\n',
                },
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
                + 'fx_cc_library(name = "my_lib", srcs = ["a.cc"])\n',
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.gn",
                HEADER
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'fuchsia_component("my_test_pkg_comp") {\n'
                + '  manifest = "meta/comp.cml"\n'
                + "}\n"
                + 'fuchsia_test_package("my_test_pkg") {\n'
                + '  deps = [ ":my_test_pkg_comp" ]\n'
                + "}\n"
                + 'static_library("my_lib") {\n'
                + '  sources = [ "a.cc" ]\n'
                + "}\n",
            )
            findings = _run_check_script(
                "gn_target_type_parity.sh",
                tmpdir,
                base,
                "src/pkg",
                ["src/pkg/BUILD.bazel", "src/pkg/BUILD.gn"],
            )
            self.assertEqual(
                [
                    (f["category"], f["file"], f["message"].splitlines()[0])
                    for f in findings
                ],
                [
                    (
                        "source_set_became_static_library",
                        "src/pkg/BUILD.gn",
                        "`//src/pkg:my_lib` was a GN `source_set()` and is now a `static_library()`. "
                        "A static_library only links the objects that resolve undefined symbols, so "
                        "GN dependents silently lose static initializers and other unreferenced "
                        "objects of this library.",
                    )
                ],
                findings,
            )


if __name__ == "__main__":
    unittest.main()
