# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for bazel_no_colon_slash_labels."""

load(
    "//scripts/shac/bazel.star",
    "_bazel_no_colon_slash_labels",
)
load("./base_test.star", "run_lint_test")

_DOCS_SUFFIX = "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/common#prohibited-label-patterns."

def _run_no_colon_slash_labels_test(files):
    return run_lint_test(
        _bazel_no_colon_slash_labels,
        "bazel_no_colon_slash_labels",
        files,
    )

def _main_msg(raw, suggested, target_dir, pkg):
    return (
        "Avoid colon-slash label `%s`. Prefer `%s` (adding a `BUILD.bazel` file to `%s` if needed), " +
        "or expose a slash-free target (such as a `filegroup`) in `//%s` when a subdirectory " +
        "cannot have its own `BUILD.bazel`. %s"
    ) % (raw, suggested, target_dir, pkg, _DOCS_SUFFIX)

def _load_msg(raw, suggested, target_dir):
    return (
        "Avoid colon-slash label `%s` in `load()`. Use `%s` instead, " +
        "adding a `BUILD.bazel` file to `%s` if needed. %s"
    ) % (raw, suggested, target_dir, _DOCS_SUFFIX)

def _rel_pkg_msg(raw, target, target_dir, suggested):
    return (
        "Avoid colon-slash label `%s`. For a file in this package, omit the leading `:` (`%s`); " +
        "otherwise move the target into `%s/BUILD.bazel` and reference `%s`. %s"
    ) % (raw, target, target_dir, suggested, _DOCS_SUFFIX)

def _exports_pkg_msg(path, created_label, leaf, target_dir, suggested):
    return (
        "Exporting subdirectory file `%s` creates a colon-slash label (`%s`). " +
        "Move `exports_files([\"%s\"], ...)` into `%s/BUILD.bazel` (and reference `%s`), " +
        "or wrap it in a slash-free target (such as a `filegroup`) in this package if the " +
        "subdirectory cannot have its own `BUILD.bazel`. %s"
    ) % (path, created_label, leaf, target_dir, suggested, _DOCS_SUFFIX)

def test_main_repo_colon_slash_labels():
    res = _run_no_colon_slash_labels_test({
        "src/developer/forensics/BUILD.bazel": """
manifest = "//src/developer/forensics/feedback:meta/feedback.cml"
config = "//src/developer/forensics/feedback:configs/snapshot/default.json"
at_root = "@//src/example:sub/target"
canonical_root = "@@//src/example:sub/nested/file.json"
prefix = "//tools/testgen/testdata:goldens/integration_test/" + item
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _main_msg(
                "//src/developer/forensics/feedback:meta/feedback.cml",
                "//src/developer/forensics/feedback/meta:feedback.cml",
                "//src/developer/forensics/feedback/meta",
                "src/developer/forensics/feedback",
            ),
            filepath = "src/developer/forensics/BUILD.bazel",
            line = 2,
            col = 13,
            end_col = 65,
        ),
        testing.finding(
            level = "warning",
            message = _main_msg(
                "//src/developer/forensics/feedback:configs/snapshot/default.json",
                "//src/developer/forensics/feedback/configs/snapshot:default.json",
                "//src/developer/forensics/feedback/configs/snapshot",
                "src/developer/forensics/feedback",
            ),
            filepath = "src/developer/forensics/BUILD.bazel",
            line = 3,
            col = 11,
            end_col = 75,
        ),
        testing.finding(
            level = "warning",
            message = _main_msg(
                "@//src/example:sub/target",
                "//src/example/sub:target",
                "//src/example/sub",
                "src/example",
            ),
            filepath = "src/developer/forensics/BUILD.bazel",
            line = 4,
            col = 12,
            end_col = 37,
        ),
        testing.finding(
            level = "warning",
            message = _main_msg(
                "@@//src/example:sub/nested/file.json",
                "//src/example/sub/nested:file.json",
                "//src/example/sub/nested",
                "src/example",
            ),
            filepath = "src/developer/forensics/BUILD.bazel",
            line = 5,
            col = 19,
            end_col = 55,
        ),
        testing.finding(
            level = "warning",
            message = _main_msg(
                "//tools/testgen/testdata:goldens/integration_test/",
                "//tools/testgen/testdata/goldens/integration_test:",
                "//tools/testgen/testdata/goldens/integration_test",
                "tools/testgen/testdata",
            ),
            filepath = "src/developer/forensics/BUILD.bazel",
            line = 6,
            col = 11,
            end_col = 61,
        ),
    ))

def test_load_colon_slash_labels():
    res = _run_no_colon_slash_labels_test({
        "src/example/BUILD.bazel": """
load("//src/other:helpers/rules.bzl", "my_rule")
load(":helpers/local.bzl", "local_rule")
""",
        "src/example/defs.bzl": """
load(":private/impl.bzl", "impl_helper")
""",
        "src/example/custom.BUILD.bazel": 'load(":helpers/template.bzl", "tmpl")\n',
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _load_msg(
                "//src/other:helpers/rules.bzl",
                "//src/other/helpers:rules.bzl",
                "//src/other/helpers",
            ),
            filepath = "src/example/BUILD.bazel",
            line = 2,
            col = 7,
            end_col = 36,
        ),
        testing.finding(
            level = "warning",
            message = _load_msg(
                ":helpers/local.bzl",
                "//src/example/helpers:local.bzl",
                "//src/example/helpers",
            ),
            filepath = "src/example/BUILD.bazel",
            line = 3,
            col = 7,
            end_col = 25,
        ),
        testing.finding(
            level = "warning",
            message = (
                "Avoid colon-slash label `:helpers/template.bzl` in `load()`. " +
                "Add a `BUILD.bazel` file to `helpers/` and load `template.bzl` from that package instead. " +
                _DOCS_SUFFIX
            ),
            filepath = "src/example/custom.BUILD.bazel",
            line = 1,
            col = 7,
            end_col = 28,
        ),
        testing.finding(
            level = "warning",
            message = (
                "Avoid colon-slash label `:private/impl.bzl` in `load()`. " +
                "Add a `BUILD.bazel` file to `private/` and load `impl.bzl` from that package instead. " +
                _DOCS_SUFFIX
            ),
            filepath = "src/example/defs.bzl",
            line = 2,
            col = 7,
            end_col = 24,
        ),
    ))

def test_relative_colon_slash_labels():
    res = _run_no_colon_slash_labels_test({
        "src/example/BUILD.bazel": """
shard = ":meta/service.shard"
generated = ":gen/nested/schema.rs"
prefix = ":triage/" + filename
""",
        "src/example/macros.bzl": 'DEFAULT_CONFIG = ":configs/default.json"\n',
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _rel_pkg_msg(
                ":meta/service.shard",
                "meta/service.shard",
                "//src/example/meta",
                "//src/example/meta:service.shard",
            ),
            filepath = "src/example/BUILD.bazel",
            line = 2,
            col = 10,
            end_col = 29,
        ),
        testing.finding(
            level = "warning",
            message = _rel_pkg_msg(
                ":gen/nested/schema.rs",
                "gen/nested/schema.rs",
                "//src/example/gen/nested",
                "//src/example/gen/nested:schema.rs",
            ),
            filepath = "src/example/BUILD.bazel",
            line = 3,
            col = 14,
            end_col = 35,
        ),
        testing.finding(
            level = "warning",
            message = _rel_pkg_msg(
                ":triage/",
                "triage/",
                "//src/example/triage",
                "//src/example/triage:",
            ),
            filepath = "src/example/BUILD.bazel",
            line = 4,
            col = 11,
            end_col = 19,
        ),
        testing.finding(
            level = "warning",
            message = (
                "Avoid colon-slash label `:configs/default.json`. " +
                "For a file in the same package, omit the leading `:` (`configs/default.json`); " +
                "otherwise move the target into a `BUILD.bazel` file under `configs/`. " +
                _DOCS_SUFFIX
            ),
            filepath = "src/example/macros.bzl",
            line = 1,
            col = 19,
            end_col = 40,
        ),
    ))

def test_exports_files_subdirectory_paths():
    res = _run_no_colon_slash_labels_test({
        "build/bazel/toplevel.BUILD.bazel": 'exports_files(["src/unexempt_file.txt"])\n',
        "src/developer/forensics/feedback/BUILD.bazel": """
exports_files(["meta/feedback.cml"], visibility = ["//src/developer/forensics:__pkg__"])
exports_files(srcs = ["configs/snapshot/default.json"], visibility = ["//src/developer/forensics:__pkg__"])
exports_files(["meta/private.cml"], visibility = ["//visibility:private"])
exports_files(glob(["ignored/*"]) + ["data/extra.txt"])
native.exports_files(("nested/tuple_file.json",))
""",
        "src/example/macros.bzl": 'native.exports_files(["sub/exported.txt"], visibility = ["//src:__subpackages__"])\n',
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _exports_pkg_msg(
                "src/unexempt_file.txt",
                "//:src/unexempt_file.txt",
                "unexempt_file.txt",
                "//src",
                "//src:unexempt_file.txt",
            ),
            filepath = "build/bazel/toplevel.BUILD.bazel",
            line = 1,
            col = 17,
            end_col = 38,
        ),
        testing.finding(
            level = "warning",
            message = _exports_pkg_msg(
                "meta/feedback.cml",
                "//src/developer/forensics/feedback:meta/feedback.cml",
                "feedback.cml",
                "//src/developer/forensics/feedback/meta",
                "//src/developer/forensics/feedback/meta:feedback.cml",
            ),
            filepath = "src/developer/forensics/feedback/BUILD.bazel",
            line = 2,
            col = 17,
            end_col = 34,
        ),
        testing.finding(
            level = "warning",
            message = _exports_pkg_msg(
                "configs/snapshot/default.json",
                "//src/developer/forensics/feedback:configs/snapshot/default.json",
                "default.json",
                "//src/developer/forensics/feedback/configs/snapshot",
                "//src/developer/forensics/feedback/configs/snapshot:default.json",
            ),
            filepath = "src/developer/forensics/feedback/BUILD.bazel",
            line = 3,
            col = 24,
            end_col = 53,
        ),
        testing.finding(
            level = "warning",
            message = _exports_pkg_msg(
                "meta/private.cml",
                "//src/developer/forensics/feedback:meta/private.cml",
                "private.cml",
                "//src/developer/forensics/feedback/meta",
                "//src/developer/forensics/feedback/meta:private.cml",
            ),
            filepath = "src/developer/forensics/feedback/BUILD.bazel",
            line = 4,
            col = 17,
            end_col = 33,
        ),
        testing.finding(
            level = "warning",
            message = _exports_pkg_msg(
                "data/extra.txt",
                "//src/developer/forensics/feedback:data/extra.txt",
                "extra.txt",
                "//src/developer/forensics/feedback/data",
                "//src/developer/forensics/feedback/data:extra.txt",
            ),
            filepath = "src/developer/forensics/feedback/BUILD.bazel",
            line = 5,
            col = 39,
            end_col = 53,
        ),
        testing.finding(
            level = "warning",
            message = _exports_pkg_msg(
                "nested/tuple_file.json",
                "//src/developer/forensics/feedback:nested/tuple_file.json",
                "tuple_file.json",
                "//src/developer/forensics/feedback/nested",
                "//src/developer/forensics/feedback/nested:tuple_file.json",
            ),
            filepath = "src/developer/forensics/feedback/BUILD.bazel",
            line = 6,
            col = 24,
            end_col = 46,
        ),
        testing.finding(
            level = "warning",
            message = (
                "Exporting subdirectory file `sub/exported.txt` creates a colon-slash label. " +
                "Move `exports_files([\"exported.txt\"], ...)` into a `BUILD.bazel` file under `sub/`, " +
                "or wrap it in a slash-free target (such as a `filegroup`) in the package if the " +
                "subdirectory cannot have its own `BUILD.bazel`. " +
                _DOCS_SUFFIX
            ),
            filepath = "src/example/macros.bzl",
            line = 1,
            col = 24,
            end_col = 40,
        ),
    ))

def test_exports_files_with_leading_colon_reported_once():
    res = _run_no_colon_slash_labels_test({
        "src/example/BUILD.bazel": 'exports_files([":meta/feedback.cml"], visibility = ["//src:__pkg__"])\n',
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _rel_pkg_msg(
                ":meta/feedback.cml",
                "meta/feedback.cml",
                "//src/example/meta",
                "//src/example/meta:feedback.cml",
            ),
            filepath = "src/example/BUILD.bazel",
            line = 1,
            col = 17,
            end_col = 35,
        ),
    ))

def test_module_and_workspace_files():
    res = _run_no_colon_slash_labels_test({
        "MODULE.bazel": 'single_version_override(module_name = "foo", patches = ["//build/bazel:vendor_patches/fix.patch"])\n',
        "WORKSPACE.bazel": 'load("//build/bazel:sub/deps.bzl", "setup_deps")\n',
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _main_msg(
                "//build/bazel:vendor_patches/fix.patch",
                "//build/bazel/vendor_patches:fix.patch",
                "//build/bazel/vendor_patches",
                "build/bazel",
            ),
            filepath = "MODULE.bazel",
            line = 1,
            col = 58,
            end_col = 96,
        ),
        testing.finding(
            level = "warning",
            message = _load_msg(
                "//build/bazel:sub/deps.bzl",
                "//build/bazel/sub:deps.bzl",
                "//build/bazel/sub",
            ),
            filepath = "WORKSPACE.bazel",
            line = 1,
            col = 7,
            end_col = 33,
        ),
    ))

def test_golibs_subpackage_still_flagged():
    res = _run_no_colon_slash_labels_test({
        "tools/example/BUILD.bazel": 'dep = "//third_party/golibs/subpkg:dir/target"\n',
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _main_msg(
                "//third_party/golibs/subpkg:dir/target",
                "//third_party/golibs/subpkg/dir:target",
                "//third_party/golibs/subpkg/dir",
                "third_party/golibs/subpkg",
            ),
            filepath = "tools/example/BUILD.bazel",
            line = 1,
            col = 8,
            end_col = 46,
        ),
    ))

def test_allowed_labels_and_non_label_strings():
    res = _run_no_colon_slash_labels_test({
        "src/example/BUILD.bazel": """
# Comments mentioning //src/example:sub/file and :sub/file are ignored.
load("//src/other/helpers:rules.bzl", "my_rule")
load(":local_helpers.bzl", "local_helper")

exports_files(["same_dir.cml"], visibility = ["//src:__subpackages__"])
exports_files(glob(["sub/*.data"]), visibility = ["//src:__pkg__"])

my_rule(
    name = "valid_target",
    srcs = [
        "src/lib.rs",
        "meta/component.cml",
        ":local_generated.rs",
    ],
    deps = [
        "//src/lib",
        "//src/lib:lib",
        "@//src/lib:target",
        "@@//src/lib:target",
        # Workspace root labels are handled by bazel_no_root_package_labels.
        "//:root/subfile",
        "@//:root/subfile",
        "@@//:root/subfile",
        # External repository labels are outside this check's scope.
        "@prebuilt_clang//:bin/clang",
        "@@fuchsia_sdk//tools:x64/cmc",
        "@rules_fuchsia//common:toolchains/clang/clang_utils.bzl",
    ],
    non_labels = [
        "https://example.com/path:with/slash",
        "http://example.com:8080/index.html",
        "file:relative/path.txt",
        "fuchsia-pkg://fuchsia.com/pkg#meta/component.cm",
        ":/usr/local/bin",
        "echo //src/pkg:sub/file && true",
        "//src/pkg:target_a (required by //src/pkg:target_b)",
        ":[a-z]+/pattern",
        "//src/pkg:[a-z]+/pattern",
        "//tools:{{HOST_CPU}}/cmc",
        "//tools:%s/ffx",
        "//tools:{}/ffx",
        ":include/%s/header.h",
        ":golden/{}Schema.lean",
        ":%s/%s",
        "//src/pkg:./file",
        "//src/pkg:../file",
        ":./file",
        "//src/pkg:extra:colon/file",
        ":extra:colon/file",
        "//src/pkg:double//slash",
        ":double//slash",
    ],
    visibility = [
        "//src/other:__pkg__",
        "//src/other:__subpackages__",
    ],
)
""",
        "src/example/defs.bzl": '''
"""Module docstring referencing //src/example:sub/file and :sub/file."""

def check_label(label):
    """Function docstring referencing //src/example:meta/foo.cml."""
    if label == "//src/example:sub/file" or label != ":sub/other":
        fail("Disallowed label //src/example:sub/file and :sub/other")
    if label in ("//src/example:a/b", ":a/b"):
        fail("//src/example:a/b")

example_rule = rule(
    doc = "Example using //src/example:sub/file",
    attrs = {
        "src": attr.label(doc = "Avoid :sub/file"),
    },
    implementation = check_label,
)
''',
    })
    asserts.eq(res.findings, ())

def test_nested_subworkspace_package_suggestions():
    res = _run_no_colon_slash_labels_test({
        "nested/legacy_workspace/WORKSPACE.bazel": testing.file(
            content = 'workspace(name = "legacy_workspace")\n',
            affected = False,
        ),
        "nested/legacy_workspace/pkg/BUILD.bazel": 'target = ":sub/item"\n',
        "nested/subworkspace/MODULE.bazel": testing.file(
            content = 'module(name = "nested_subworkspace")\n',
            affected = False,
        ),
        "nested/subworkspace/BUILD.bazel": 'exports_files(["data/root_export.json"], visibility = ["//:__subpackages__"])\n',
        "nested/subworkspace/fuchsia/assembly/BUILD.bazel": """
archive = ":test_data/example.far"
exports_files(["test_data/golden.json"], visibility = ["//fuchsia:__subpackages__"])
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _rel_pkg_msg(
                ":sub/item",
                "sub/item",
                "//pkg/sub",
                "//pkg/sub:item",
            ),
            filepath = "nested/legacy_workspace/pkg/BUILD.bazel",
            line = 1,
            col = 11,
            end_col = 20,
        ),
        testing.finding(
            level = "warning",
            message = _exports_pkg_msg(
                "data/root_export.json",
                "//:data/root_export.json",
                "root_export.json",
                "//data",
                "//data:root_export.json",
            ),
            filepath = "nested/subworkspace/BUILD.bazel",
            line = 1,
            col = 17,
            end_col = 38,
        ),
        testing.finding(
            level = "warning",
            message = _rel_pkg_msg(
                ":test_data/example.far",
                "test_data/example.far",
                "//fuchsia/assembly/test_data",
                "//fuchsia/assembly/test_data:example.far",
            ),
            filepath = "nested/subworkspace/fuchsia/assembly/BUILD.bazel",
            line = 2,
            col = 12,
            end_col = 34,
        ),
        testing.finding(
            level = "warning",
            message = _exports_pkg_msg(
                "test_data/golden.json",
                "//fuchsia/assembly:test_data/golden.json",
                "golden.json",
                "//fuchsia/assembly/test_data",
                "//fuchsia/assembly/test_data:golden.json",
            ),
            filepath = "nested/subworkspace/fuchsia/assembly/BUILD.bazel",
            line = 3,
            col = 17,
            end_col = 38,
        ),
    ))

def test_policy_exemptions():
    res = _run_no_colon_slash_labels_test({
        "build/bazel/toolchains/rust/rust.BUILD.bazel": """
exports_files([
    "bin/cargo",
    "bin/rustc",
    "lib/debug/.build-id",
])
""",
        "build/bazel/toplevel.BUILD.bazel": """
exports_files([
    "prebuilt/example/bin/fake_tool",
    "fuchsia_build_generated/jiri_snapshot.xml",
    "integration/MILESTONE",
])
""",
        "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/workspace/clang_templates/fuchsia_clang.BUILD.bazel": """
exports_files(glob(["**/*"]) + ["lib/debug/.build-id"])
""",
        "tools/example/BUILD.bazel": """
go_deps = [
    "//third_party/golibs:google.golang.org/protobuf/proto",
    "@//third_party/golibs:github.com/google/go-cmp/cmp",
    "@@//third_party/golibs:golang.org/x/crypto/ssh",
]
""",
    })
    asserts.eq(res.findings, ())
