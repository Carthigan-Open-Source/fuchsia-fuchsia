#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for transitive header dep reachability in cc_header_deps_and_annotations.sh."""

import json
import os
import subprocess
import tempfile
import unittest
from typing import cast

SCRIPT = os.path.join(
    os.path.dirname(os.path.abspath(__file__)),
    "cc_header_deps_and_annotations.sh",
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


def _run_check(
    repo: str, base_sha: str, target_dir: str
) -> list[dict[str, object]]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")}
    env.update(
        {
            "PLANTER_WORKDIR": repo,
            "PLANTER_TARGET_DIR": target_dir,
            "PLANTER_TARGET_DIRS": target_dir,
            "PLANTER_CHANGE_BASE": base_sha,
            "PLANTER_RESOLVED_CHANGE_BASE": base_sha,
        }
    )
    out = subprocess.run(
        ["bash", SCRIPT], env=env, capture_output=True, text=True, check=True
    )
    return cast(list[dict[str, object]], json.loads(out.stdout))


class CcHeaderDepsAndAnnotationsTest(unittest.TestCase):
    def test_four_hop_transitive_dep_satisfies_header_check(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/up/foo.h": "#pragma once\n",
                    "src/up/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + 'cc_library(\n    name = "strings",\n    hdrs = ["foo.h"],\n)\n',
                    "src/mid/a.h": '#include "src/up/foo.h"\n',
                    "src/mid/b.h": '#include "src/mid/a.h"\n',
                    "src/mid/c.h": '#include "src/mid/b.h"\n',
                    "src/mid/d.h": '#include "src/mid/c.h"\n',
                    "src/mid/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + 'cc_library(\n    name = "h1",\n    hdrs = ["a.h"],\n    deps = ["//src/up:strings"],\n)\n'
                    + 'cc_library(\n    name = "h2",\n    hdrs = ["b.h"],\n    deps = [":h1"],\n)\n'
                    + 'cc_library(\n    name = "h3",\n    hdrs = ["c.h"],\n    deps = [":h2"],\n)\n'
                    + 'cc_library(\n    name = "h4",\n    hdrs = ["d.h"],\n    deps = [":h3"],\n)\n',
                    "src/leaf/main.cc": '#include "src/up/foo.h"\n',
                },
            )
            _write_file(
                tmpdir,
                "src/leaf/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + 'cc_library(\n    name = "leaf",\n    srcs = ["main.cc"],\n    deps = ["//src/mid:h4"],\n)\n',
            )
            findings = _run_check(tmpdir, base, "src/leaf")
            cats = [f["category"] for f in findings]
            self.assertNotIn("missing_cc_header_dep", cats, findings)

    def test_missing_transitive_dep_still_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/up/foo.h": "#pragma once\n",
                    "src/up/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + 'cc_library(\n    name = "strings",\n    hdrs = ["foo.h"],\n)\n',
                    "src/leaf/main.cc": '#include "src/up/foo.h"\n',
                },
            )
            _write_file(
                tmpdir,
                "src/leaf/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + 'cc_library(\n    name = "leaf",\n    srcs = ["main.cc"],\n    deps = [],\n)\n',
            )
            findings = _run_check(tmpdir, base, "src/leaf")
            cats = [f["category"] for f in findings]
            self.assertIn("missing_cc_header_dep", cats, findings)

    def test_double_slash_include_path_normalized_for_dep_lookup(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/up/pkg/foo.h": "#pragma once\n",
                    "src/up/pkg/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + 'cc_library(\n    name = "common",\n    hdrs = ["foo.h"],\n)\n',
                    "src/leaf/main.cc": '#include "src/up//pkg/foo.h"\n',
                    "src/leaf/other.cc": '#include "src/up/pkg/./foo.h"\n',
                },
            )
            _write_file(
                tmpdir,
                "src/leaf/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + 'cc_library(\n    name = "leaf",\n    srcs = ["main.cc", "other.cc"],\n    deps = ["//src/up/pkg:common"],\n)\n',
            )
            findings = _run_check(tmpdir, base, "src/leaf")
            cats = [f["category"] for f in findings]
            self.assertNotIn("missing_cc_header_dep", cats, findings)
            self.assertNotIn("undeclared_upstream_cc_header", cats, findings)

    def test_sibling_target_in_same_pkg_not_falsely_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "sdk/lib/my-loop/include/lib/my-loop/loop.h": "#pragma once\n",
                    "sdk/lib/my-loop/include/lib/my-loop/cpp/loop.h": "#pragma once\n",
                    "sdk/lib/my-loop/include/lib/my-loop/default.h": "#pragma once\n",
                    "sdk/lib/my-loop/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + "idk_cc_source_library_zx(\n"
                    + '    name = "my-loop",\n'
                    + '    hdrs = ["include/lib/my-loop/loop.h"],\n'
                    + ")\n"
                    + "idk_cc_source_library_zx(\n"
                    + '    name = "my-loop-cpp",\n'
                    + '    hdrs = ["include/lib/my-loop/cpp/loop.h"],\n'
                    + '    deps = [":my-loop"],\n'
                    + ")\n"
                    + "idk_cc_static_library_zx(\n"
                    + '    name = "my-loop-default",\n'
                    + '    hdrs = ["include/lib/my-loop/default.h"],\n'
                    + '    deps = [":my-loop"],\n'
                    + ")\n",
                    "src/pkg/foo.h": "#include <lib/my-loop/cpp/loop.h>\n",
                    "src/pkg/foo.cc": "#include <lib/my-loop/default.h>\n",
                },
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + "fx_cc_library(\n"
                + '    name = "lib",\n'
                + '    srcs = ["foo.cc"],\n'
                + '    hdrs = ["foo.h"],\n'
                + "    implementation_deps = [\n"
                + '        "//sdk/lib/my-loop:my-loop-default",\n'
                + "    ],\n"
                + "    deps = [\n"
                + '        "//sdk/lib/my-loop:my-loop-cpp",\n'
                + "    ],\n"
                + ")\n",
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            cats = [f["category"] for f in findings]
            self.assertNotIn(
                "public_header_dep_in_implementation_deps", cats, findings
            )

    def test_sibling_target_own_header_in_hdrs_still_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "sdk/lib/my-loop/include/lib/my-loop/loop.h": "#pragma once\n",
                    "sdk/lib/my-loop/include/lib/my-loop/cpp/loop.h": "#pragma once\n",
                    "sdk/lib/my-loop/include/lib/my-loop/default.h": "#pragma once\n",
                    "sdk/lib/my-loop/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + "idk_cc_source_library_zx(\n"
                    + '    name = "my-loop",\n'
                    + '    hdrs = ["include/lib/my-loop/loop.h"],\n'
                    + ")\n"
                    + "idk_cc_source_library_zx(\n"
                    + '    name = "my-loop-cpp",\n'
                    + '    hdrs = ["include/lib/my-loop/cpp/loop.h"],\n'
                    + '    deps = [":my-loop"],\n'
                    + ")\n"
                    + "idk_cc_static_library_zx(\n"
                    + '    name = "my-loop-default",\n'
                    + '    hdrs = ["include/lib/my-loop/default.h"],\n'
                    + '    deps = [":my-loop"],\n'
                    + ")\n",
                    "src/pkg/foo.h": "#include <lib/my-loop/default.h>\n",
                    "src/pkg/foo.cc": '#include "src/pkg/foo.h"\n',
                },
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + "fx_cc_library(\n"
                + '    name = "lib",\n'
                + '    srcs = ["foo.cc"],\n'
                + '    hdrs = ["foo.h"],\n'
                + "    implementation_deps = [\n"
                + '        "//sdk/lib/my-loop:my-loop-default",\n'
                + "    ],\n"
                + "    deps = [\n"
                + '        "//sdk/lib/my-loop:my-loop-cpp",\n'
                + "    ],\n"
                + ")\n",
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            cats = [f["category"] for f in findings]
            self.assertIn(
                "public_header_dep_in_implementation_deps", cats, findings
            )

    def test_headers_subtarget_in_deps_covers_full_lib_in_impl_deps(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "zircon/system/ulib/my-zx/include/lib/my-zx/handle.h": "#pragma once\n",
                    "zircon/system/ulib/my-zx/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + "idk_cc_source_library_zx(\n"
                    + '    name = "my-zx",\n'
                    + '    hdrs = ["include/lib/my-zx/handle.h"],\n'
                    + ")\n",
                    "src/pkg/foo.h": "#include <lib/my-zx/handle.h>\n",
                    "src/pkg/foo.cc": '#include "src/pkg/foo.h"\n',
                },
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + "fx_cc_library(\n"
                + '    name = "lib",\n'
                + '    srcs = ["foo.cc"],\n'
                + '    hdrs = ["foo.h"],\n'
                + "    implementation_deps = [\n"
                + '        "//zircon/system/ulib/my-zx",\n'
                + "    ],\n"
                + "    deps = [\n"
                + '        "//zircon/system/ulib/my-zx:headers",\n'
                + "    ],\n"
                + ")\n",
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            cats = [f["category"] for f in findings]
            self.assertNotIn(
                "public_header_dep_in_implementation_deps", cats, findings
            )

    def test_fidl_subflavor_matching_distinguishes_conversion_headers(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/pkg/foo.h": "#include <fidl/fuchsia.demo/cpp/fidl.h>\n",
                    "src/pkg/foo.cc": "#include <fidl/fuchsia.demo/cpp/hlcpp_conversion.h>\n",
                },
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + "fx_cc_library(\n"
                + '    name = "lib",\n'
                + '    srcs = ["foo.cc"],\n'
                + '    hdrs = ["foo.h"],\n'
                + "    implementation_deps = [\n"
                + '        "//sdk/fidl/fuchsia.demo:fuchsia.demo_cpp_hlcpp_conversion",\n'
                + "    ],\n"
                + "    deps = [\n"
                + '        "//sdk/fidl/fuchsia.demo:fuchsia.demo_cpp",\n'
                + "    ],\n"
                + ")\n",
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            cats = [f["category"] for f in findings]
            self.assertNotIn(
                "public_header_dep_in_implementation_deps", cats, findings
            )

    def test_retained_gn_comment_with_adjacent_partial_migration_todo(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            orig_comment = (
                "# This archive collects low-level helper objects so the final\n"
                "# standalone image only pulls in symbols referenced by startup\n"
                "# code without relying on aggressive linker garbage collection.\n"
            )
            base_gn = (
                HEADER
                + orig_comment
                + 'static_library("kept_lib") {\n'
                + '  sources = [ "kept.cc" ]\n'
                + "}\n"
                + 'source_set("migrated_lib") {\n'
                + '  sources = [ "migrated.cc" ]\n'
                + "}\n"
            )
            base = _init_repo(
                tmpdir,
                {
                    "src/pkg/kept.cc": "int kept() { return 1; }\n",
                    "src/pkg/migrated.cc": "int migrated() { return 2; }\n",
                    "src/pkg/BUILD.gn": base_gn,
                },
            )
            cur_gn = (
                HEADER
                + orig_comment
                + "# TODO(https://fxbug.dev/12345): partial migration: kept in GN until //src/other:dep migrate\n"
                + 'static_library("kept_lib") {\n'
                + '  sources = [ "kept.cc" ]\n'
                + "}\n"
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'source_set("migrated_lib") {\n'
                + '  sources = [ "migrated.cc" ]\n'
                + "}\n"
            )
            _write_file(tmpdir, "src/pkg/BUILD.gn", cur_gn)
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + "fx_cc_library(\n"
                + '    name = "migrated_lib",\n'
                + '    srcs = ["migrated.cc"],\n'
                + ")\n",
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            cats = [f["category"] for f in findings]
            self.assertNotIn("dropped_gn_comment_block", cats, findings)

    def test_dropped_gn_comment_replaced_by_todo_still_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            orig_comment = (
                "# This archive collects low-level helper objects so the final\n"
                "# standalone image only pulls in symbols referenced by startup\n"
                "# code without relying on aggressive linker garbage collection.\n"
            )
            base_gn = (
                HEADER
                + orig_comment
                + 'static_library("kept_lib") {\n'
                + '  sources = [ "kept.cc" ]\n'
                + "}\n"
            )
            base = _init_repo(
                tmpdir,
                {
                    "src/pkg/kept.cc": "int kept() { return 1; }\n",
                    "src/pkg/BUILD.gn": base_gn,
                },
            )
            cur_gn = (
                HEADER
                + "# TODO(https://fxbug.dev/12345): partial migration: kept in GN until //src/other:dep migrate\n"
                + 'static_library("kept_lib") {\n'
                + '  sources = [ "kept.cc" ]\n'
                + "}\n"
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            )
            _write_file(tmpdir, "src/pkg/BUILD.gn", cur_gn)
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n',
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            cats = [f["category"] for f in findings]
            self.assertIn("dropped_gn_comment_block", cats, findings)

    def test_per_target_partial_migration_todos_and_distinct_refs_not_redundant(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/pkg/BUILD.gn": HEADER
                    + 'source_set("kept_one") {\n  sources = [ "a.cc" ]\n}\n\n'
                    + 'source_set("kept_two") {\n  sources = [ "b.cc" ]\n}\n\n'
                    + 'source_set("kept_three") {\n  sources = [ "c.cc" ]\n}\n\n'
                    + 'source_set("kept_four") {\n  sources = [ "d.cc" ]\n}\n\n'
                    + 'source_set("kept_five") {\n  sources = [ "e.cc" ]\n}\n\n'
                    + 'source_set("kept_six") {\n  sources = [ "f.cc" ]\n}\n\n'
                    + 'source_set("ready") {\n  sources = [ "r.cc" ]\n}\n',
                },
            )
            todo = (
                "# TODO(https://fxbug.dev/123456789): partial migration: "
                "kept in GN until //src/dep_a:dep_a, //src/dep_b:dep_b migrate\n"
            )
            wrapped_three_line_todo = (
                "# TODO(https://fxbug.dev/123456789): partial migration:\n"
                "# kept in GN until //src/dep_a:dep_a,\n"
                "# //src/dep_b:dep_b migrate\n"
            )
            non_todo_partial_note = (
                "# Partial migration: kept in GN until //src/dep_a:dep_a,\n"
                "# //src/dep_b:dep_b, and //src/dep_c:dep_c migrate.\n"
            )
            distinct_ref_one = (
                "# Retained manually above sentinel because upstream library "
                "//src/dep_x:dep_x requires legacy linker flags.\n"
            )
            distinct_ref_two = (
                "# Retained manually above sentinel because upstream library "
                "//src/dep_y:dep_y requires legacy linker flags.\n"
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n\n'
                + 'package(default_applicable_licenses = ["//:license"])\n\n'
                + 'fx_cc_library(\n    name = "ready",\n    srcs = ["r.cc"],\n)\n',
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.gn",
                HEADER
                + todo
                + 'source_set("kept_one") {\n  sources = [ "a.cc" ]\n}\n\n'
                + todo
                + 'source_set("kept_two") {\n  sources = [ "b.cc" ]\n}\n\n'
                + wrapped_three_line_todo
                + 'source_set("kept_three") {\n  sources = [ "c.cc" ]\n}\n\n'
                + non_todo_partial_note
                + 'source_set("kept_four") {\n  sources = [ "d.cc" ]\n}\n\n'
                + distinct_ref_one
                + 'source_set("kept_five") {\n  sources = [ "e.cc" ]\n}\n\n'
                + distinct_ref_two
                + 'source_set("kept_six") {\n  sources = [ "f.cc" ]\n}\n\n'
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'import("//build/tools/bazel2gn/bazel_migration.gni")\n\n'
                + 'source_set("ready") {\n  sources = [ "r.cc" ]\n}\n',
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            cats = [f["category"] for f in findings]
            self.assertNotIn("redundant_gn_comment_block", cats, findings)

    def test_redundant_prose_gn_comment_block_still_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/pkg/BUILD.gn": HEADER
                    + 'source_set("kept_one") {\n  sources = [ "a.cc" ]\n}\n\n'
                    + 'source_set("kept_two") {\n  sources = [ "b.cc" ]\n}\n\n'
                    + 'source_set("ready") {\n  sources = [ "r.cc" ]\n}\n',
                },
            )
            prose = (
                "# Retained manually above sentinel because upstream library "
                "//src/dep_a:dep_a requires unmigrated legacy compilation flags "
                "and custom linker scripts.\n"
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n\n'
                + 'package(default_applicable_licenses = ["//:license"])\n\n'
                + 'fx_cc_library(\n    name = "ready",\n    srcs = ["r.cc"],\n)\n',
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.gn",
                HEADER
                + prose
                + 'source_set("kept_one") {\n  sources = [ "a.cc" ]\n}\n\n'
                + prose
                + 'source_set("kept_two") {\n  sources = [ "b.cc" ]\n}\n\n'
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + 'import("//build/tools/bazel2gn/bazel_migration.gni")\n\n'
                + 'source_set("ready") {\n  sources = [ "r.cc" ]\n}\n',
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            cats = [f["category"] for f in findings]
            self.assertIn("redundant_gn_comment_block", cats, findings)

    def test_stale_bazel_comments_wrapped_retention_and_migration_todo(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/pkg/a.cc": "int a() { return 1; }\n",
                    "src/pkg/b.cc": "int b() { return 2; }\n",
                    "src/pkg/c.cc": "int c() { return 3; }\n",
                    "src/pkg/BUILD.gn": HEADER
                    + "# Keep this wrapper target\n"
                    + "# in GN until consumers switch.\n"
                    + 'source_set("a") {\n  sources = [ "a.cc" ]\n}\n'
                    + "# TODO(https://fxbug.dev/12345): Migrate to fx_cc_library once deps land.\n"
                    + 'source_set("b") {\n  sources = [ "b.cc" ]\n}\n'
                    + "# Keep the public ABI stable. Previously built in GN.\n"
                    + 'source_set("c") {\n  sources = [ "c.cc" ]\n}\n',
                },
            )
            os.remove(os.path.join(tmpdir, "src/pkg/BUILD.gn"))
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n\n'
                + "# Keep this wrapper target\n"
                + "# in GN until consumers switch.\n"
                + "fx_cc_library(\n"
                + '    name = "a",\n'
                + '    srcs = ["a.cc"],\n'
                + ")\n\n"
                + "# TODO(https://fxbug.dev/12345): Migrate to fx_cc_library once deps land.\n"
                + "fx_cc_library(\n"
                + '    name = "b",\n'
                + '    srcs = ["b.cc"],\n'
                + ")\n\n"
                + "# Keep the public ABI stable. Exported symbols are checked in GN.\n"
                + "fx_cc_library(\n"
                + '    name = "c",\n'
                + '    srcs = ["c.cc"],\n'
                + ")\n",
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            stale = [
                f
                for f in findings
                if f["category"] == "stale_gn_retention_comment_in_bazel"
            ]
            self.assertEqual(len(stale), 2, stale)
            self.assertTrue(
                any(
                    "retained or staying in GN" in str(f["message"])
                    for f in stale
                ),
                stale,
            )
            self.assertTrue(
                any(
                    "resolved GN-to-Bazel migration TODO" in str(f["message"])
                    for f in stale
                ),
                stale,
            )

    def test_upstream_zx_host_public_deps_filtering_and_transitive_providers(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "zircon/system/public/zircon/types.h": "#pragma once\n",
                    "zircon/system/public/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + 'cc_library(name = "public", hdrs = ["zircon/types.h"])\n',
                    "src/zx_provider/include/lib/p/p.h": "#include <zircon/types.h>\n",
                    "src/zx_provider/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + "idk_cc_source_library_zx(\n"
                    + '    name = "zx_provider",\n'
                    + '    hdrs = ["include/lib/p/p.h"],\n'
                    + '    non_fuchsia_deps = ["//zircon/system/public"],\n'
                    + ")\n",
                    "src/zx_transitive/include/lib/t/t.h": "#include <zircon/types.h>\n",
                    "src/zx_transitive/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + "idk_cc_source_library_zx(\n"
                    + '    name = "zx_transitive",\n'
                    + '    hdrs = ["include/lib/t/t.h"],\n'
                    + '    deps = ["//src/zx_provider"],\n'
                    + ")\n",
                    "src/zx_fuchsia_only/include/lib/f/f.h": "#include <zircon/types.h>\n",
                    "src/zx_fuchsia_only/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + "idk_cc_source_library_zx(\n"
                    + '    name = "zx_fuchsia_only",\n'
                    + '    hdrs = ["include/lib/f/f.h"],\n'
                    + '    target_compatible_with = ["@platforms//os:fuchsia"],\n'
                    + ")\n",
                    "src/zx_missing/include/lib/m/m.h": "#include <zircon/types.h>\n",
                    "src/zx_missing/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + "idk_cc_source_library_zx(\n"
                    + '    name = "zx_missing",\n'
                    + '    hdrs = ["include/lib/m/m.h"],\n'
                    + ")\n",
                    "src/pkg/host_test.cc": "int main() { return 0; }\n",
                    "src/pkg/dev_only.cc": "int dev() { return 0; }\n",
                },
            )
            _write_file(
                tmpdir,
                "src/pkg/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + "fx_cc_library(\n"
                + '    name = "device_only",\n'
                + '    srcs = ["dev_only.cc"],\n'
                + '    target_compatible_with = ["@platforms//os:fuchsia"],\n'
                + '    deps = ["//src/zx_missing"],\n'
                + ")\n"
                + "fx_cc_test_binary(\n"
                + '    name = "my_test_bin",\n'
                + '    srcs = ["host_test.cc"],\n'
                + "    deps = [\n"
                + '        "//src/zx_transitive",\n'
                + '        "//src/zx_fuchsia_only",\n'
                + "    ] + select({\n"
                + '        "@platforms//os:fuchsia": ["//src/zx_missing"],\n'
                + '        "//conditions:default": [],\n'
                + "    }),\n"
                + ")\n"
                + "wrap_host_cc_test(\n"
                + '    name = "my_host_test",\n'
                + '    binary_name = "my_test_bin",\n'
                + ")\n",
            )
            findings = _run_check(tmpdir, base, "src/pkg")
            zx_hits = [
                f
                for f in findings
                if f["category"] == "missing_upstream_zx_host_public_dep"
            ]
            self.assertEqual(zx_hits, [], zx_hits)


if __name__ == "__main__":
    unittest.main()
