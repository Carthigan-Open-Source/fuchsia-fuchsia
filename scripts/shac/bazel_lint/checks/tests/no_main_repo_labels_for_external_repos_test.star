# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for bazel_no_main_repo_labels_for_external_repos."""

load(
    "//scripts/shac/bazel.star",
    "_bazel_no_main_repo_labels_for_external_repos",
)
load("./base_test.star", "run_lint_test")

_DOCS_SUFFIX = "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/common#prohibited-label-patterns."

_TEST_TOPLEVEL_MODULE = testing.file(
    content = """
module(name = "main", version = "1")

bazel_dep(name = "zlib", version = "")
local_path_override(
    module_name = "zlib",
    path = "third_party/zlib",
)

bazel_dep(name = "googletest", version = "", repo_name = "com_google_googletest")
local_path_override(
    module_name = "googletest",
    path = "third_party/googletest/src",
)

bazel_dep(name = "re2", version = "")
local_path_override(
    module_name = "re2",
    path = "third_party/re2/src",
)

local_repository = use_repo_rule(
    "@bazel_tools//tools/build_defs/repo:local.bzl",
    "local_repository",
)

custom_new_local_repo = use_repo_rule(
    "@bazel_tools//tools/build_defs/repo:local.bzl",
    "new_local_repository",
)

local_repository(
    name = "spirv_headers",
    path = "third_party/spirv-headers/src",
)

local_repository(
    name = "local_pkg",
    path = "third_party/local_pkg",
)

# Nested path under an already-registered directory to verify longest-prefix matching.
local_repository(
    name = "local_pkg_nested",
    path = "third_party/local_pkg/nested",
)

custom_new_local_repo(
    name = "new_local_pkg",
    build_file = "//third_party/new_local_pkg:BUILD.bazel",
    path = "third_party/new_local_pkg",
)

custom_new_local_repo(
    name = "freetype2",
    build_file = "//third_party/freetype2:BUILD.bazel",
    path = "third_party/freetype2",
)

custom_new_local_repo(
    name = "fuchsia_perfetto_protos",
    build_file = "//tools/protobuf:third-party-perfetto-protos.BUILD.bazel",
    path = "third_party/perfetto",
)

# Nested path under an already-registered directory to verify longest-prefix matching.
local_repository(
    name = "freetype2_nested",
    path = "third_party/freetype2/nested",
)
""",
    affected = False,
)

_VIOLATION_TARGET = 'filegroup(name = "zlib_dep", deps = ["//third_party/zlib"])\n'

def _run_no_main_repo_labels_for_external_repos_test(files, use_real_module = False):
    test_files = {}
    if not use_real_module:
        test_files["build/bazel/toplevel.MODULE.bazel"] = _TEST_TOPLEVEL_MODULE
    test_files.update(files)
    return run_lint_test(
        _bazel_no_main_repo_labels_for_external_repos,
        "bazel_no_main_repo_labels_for_external_repos",
        test_files,
    )

def _msg(label, repo_path, repo_name, replacement):
    return (
        "Do not use main-repository label `%s` for directory `%s` registered as `@%s` in `//build/bazel/toplevel.MODULE.bazel`; use `%s` instead. %s" % (
            label,
            repo_path,
            repo_name,
            replacement,
            _DOCS_SUFFIX,
        )
    )

def test_local_path_override_violations():
    res = _run_no_main_repo_labels_for_external_repos_test({
        "src/BUILD.bazel": """
load("//third_party/zlib:defs.bzl", "zlib_macro")
filegroup(name = "zlib_pkg", deps = ["//third_party/zlib"])
filegroup(name = "zlib_target", deps = ["//third_party/zlib:minizip"])
filegroup(name = "zlib_subpkg", deps = ["//third_party/zlib/contrib:zfstream"])
filegroup(name = "zlib_at_root", deps = ["@//third_party/zlib"])
filegroup(name = "zlib_canonical_root", deps = ["@@//third_party/zlib:z"])
filegroup(name = "gtest_pkg", deps = ["//third_party/googletest/src"])
filegroup(name = "gtest_target", deps = ["//third_party/googletest/src:gtest"])
filegroup(name = "gtest_subpkg", deps = ["//third_party/googletest/src/googletest:gtest_main"])
""",
        "src/defs.bzl": """
load("//third_party/googletest/src:defs.bzl", "gtest_helper")
ZLIB_DEP = "//third_party/zlib:z"
""",
        "src/custom.BUILD.bazel": _VIOLATION_TARGET,
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _msg("//third_party/zlib:defs.bzl", "third_party/zlib", "zlib", "@zlib//:defs.bzl"),
            filepath = "src/BUILD.bazel",
            line = 2,
            col = 7,
            end_col = 34,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/zlib", "third_party/zlib", "zlib", "@zlib"),
            filepath = "src/BUILD.bazel",
            line = 3,
            col = 39,
            end_col = 57,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/zlib:minizip", "third_party/zlib", "zlib", "@zlib//:minizip"),
            filepath = "src/BUILD.bazel",
            line = 4,
            col = 42,
            end_col = 68,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/zlib/contrib:zfstream", "third_party/zlib", "zlib", "@zlib//contrib:zfstream"),
            filepath = "src/BUILD.bazel",
            line = 5,
            col = 42,
            end_col = 77,
        ),
        testing.finding(
            level = "error",
            message = _msg("@//third_party/zlib", "third_party/zlib", "zlib", "@zlib"),
            filepath = "src/BUILD.bazel",
            line = 6,
            col = 43,
            end_col = 62,
        ),
        testing.finding(
            level = "error",
            message = _msg("@@//third_party/zlib:z", "third_party/zlib", "zlib", "@zlib//:z"),
            filepath = "src/BUILD.bazel",
            line = 7,
            col = 50,
            end_col = 72,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/googletest/src", "third_party/googletest/src", "com_google_googletest", "@com_google_googletest//:src"),
            filepath = "src/BUILD.bazel",
            line = 8,
            col = 40,
            end_col = 68,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/googletest/src:gtest", "third_party/googletest/src", "com_google_googletest", "@com_google_googletest//:gtest"),
            filepath = "src/BUILD.bazel",
            line = 9,
            col = 43,
            end_col = 77,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/googletest/src/googletest:gtest_main", "third_party/googletest/src", "com_google_googletest", "@com_google_googletest//googletest:gtest_main"),
            filepath = "src/BUILD.bazel",
            line = 10,
            col = 43,
            end_col = 93,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/zlib", "third_party/zlib", "zlib", "@zlib"),
            filepath = "src/custom.BUILD.bazel",
            line = 1,
            col = 39,
            end_col = 57,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/googletest/src:defs.bzl", "third_party/googletest/src", "com_google_googletest", "@com_google_googletest//:defs.bzl"),
            filepath = "src/defs.bzl",
            line = 2,
            col = 7,
            end_col = 44,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/zlib:z", "third_party/zlib", "zlib", "@zlib//:z"),
            filepath = "src/defs.bzl",
            line = 3,
            col = 13,
            end_col = 33,
        ),
    ))

def test_local_and_new_local_repository_violations():
    res = _run_no_main_repo_labels_for_external_repos_test({
        "src/BUILD.bazel": """
filegroup(name = "freetype_pkg", deps = ["//third_party/freetype2"])
filegroup(name = "freetype_vis", visibility = ["//third_party/freetype2:__pkg__"])
filegroup(name = "freetype_nested", deps = ["//third_party/freetype2/nested:lib"])
filegroup(name = "spirv_headers_dep", deps = ["//third_party/spirv-headers/src:headers"])
filegroup(name = "local_pkg_dep", deps = ["//third_party/local_pkg"])
filegroup(name = "local_pkg_vis", visibility = ["//third_party/local_pkg:__pkg__"])
filegroup(name = "local_pkg_nested", deps = ["//third_party/local_pkg/nested:lib"])
filegroup(name = "new_local_pkg_dep", deps = ["//third_party/new_local_pkg"])
filegroup(name = "perfetto_pkg", deps = ["//third_party/perfetto"])
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _msg("//third_party/freetype2", "third_party/freetype2", "freetype2", "@freetype2"),
            filepath = "src/BUILD.bazel",
            line = 2,
            col = 43,
            end_col = 66,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/freetype2:__pkg__", "third_party/freetype2", "freetype2", "@freetype2//:__pkg__"),
            filepath = "src/BUILD.bazel",
            line = 3,
            col = 49,
            end_col = 80,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/freetype2/nested:lib", "third_party/freetype2/nested", "freetype2_nested", "@freetype2_nested//:lib"),
            filepath = "src/BUILD.bazel",
            line = 4,
            col = 46,
            end_col = 80,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/spirv-headers/src:headers", "third_party/spirv-headers/src", "spirv_headers", "@spirv_headers//:headers"),
            filepath = "src/BUILD.bazel",
            line = 5,
            col = 48,
            end_col = 87,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/local_pkg", "third_party/local_pkg", "local_pkg", "@local_pkg"),
            filepath = "src/BUILD.bazel",
            line = 6,
            col = 44,
            end_col = 67,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/local_pkg:__pkg__", "third_party/local_pkg", "local_pkg", "@local_pkg//:__pkg__"),
            filepath = "src/BUILD.bazel",
            line = 7,
            col = 50,
            end_col = 81,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/local_pkg/nested:lib", "third_party/local_pkg/nested", "local_pkg_nested", "@local_pkg_nested//:lib"),
            filepath = "src/BUILD.bazel",
            line = 8,
            col = 47,
            end_col = 81,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/new_local_pkg", "third_party/new_local_pkg", "new_local_pkg", "@new_local_pkg"),
            filepath = "src/BUILD.bazel",
            line = 9,
            col = 48,
            end_col = 75,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/perfetto", "third_party/perfetto", "fuchsia_perfetto_protos", "@fuchsia_perfetto_protos//:perfetto"),
            filepath = "src/BUILD.bazel",
            line = 10,
            col = 43,
            end_col = 65,
        ),
    ))

def test_allowed_labels_and_exemptions():
    res = _run_no_main_repo_labels_for_external_repos_test({
        "src/BUILD.bazel": """
load("@zlib//:defs.bzl", "zlib_macro")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

# Registered `@repo` labels, relative labels, unregistered sibling/parent paths
# (`//third_party/re2` when only `third_party/re2/src` is registered), and
# non-label path strings are all permitted:
fx_cc_library(
    name = "allowed_target",
    srcs = ["third_party/zlib"],
    deps = [
        ":local_dep",
        "@zlib",
        "@zlib//:minizip",
        "@@zlib//:z",
        "@com_google_googletest//:gtest",
        "@freetype2",
        "@freetype2//:freetype2_for_rust_host",
        "//third_party/re2",
        "//third_party/re2:re2_static",
        "//third_party/zlib_extra:lib",
        "//third_party/spirv-headers:wrapper",
    ],
)
""",
        "src/defs.bzl": '''
"""//third_party/zlib"""

def helper(label):
    """//third_party/freetype2:lib"""
    if label == "//third_party/zlib":
        fail("//third_party/zlib: disallowed; use @zlib instead.")

def other_helper():
    """//third_party/zlib:lib"""
    pass

my_rule = rule(
    doc = "//third_party/zlib",
    attrs = {
        "dep": attr.label(doc = "//third_party/googletest/src:gtest"),
    },
    implementation = helper,
)
''',
    })
    asserts.eq(res.findings, ())

def test_ignored_file_types():
    res = _run_no_main_repo_labels_for_external_repos_test({
        "MODULE.bazel": _VIOLATION_TARGET,
        "custom.MODULE.bazel": (
            'new_local_repository(name = "zlib", build_file = "//third_party/zlib:BUILD.bazel", path = "third_party/zlib")\n' +
            'new_local_repository(name = "freetype2", build_file = "//third_party/freetype2:BUILD.bazel", path = "third_party/freetype2")\n'
        ),
        "WORKSPACE.bazel": _VIOLATION_TARGET,
        "REPO.bazel": _VIOLATION_TARGET,
    })
    asserts.eq(res.findings, ())

def test_real_toplevel_module_violations():
    # Exercises dynamic parsing of the real //build/bazel/toplevel.MODULE.bazel
    # staged via `_EXTRA_DATA` in //scripts/shac/bazel_lint/checks/tests/BUILD.bazel.
    res = _run_no_main_repo_labels_for_external_repos_test(
        {
            "src/violating/BUILD.bazel": """
filegroup(name = "zlib_minizip", deps = ["//fuchsia_build_generated/zlib:minizip"])
filegroup(name = "gtest_src", deps = ["//third_party/googletest/src:gtest"])
filegroup(name = "freetype_vis", visibility = ["//third_party/freetype2:__pkg__"])
filegroup(name = "spirv_tools_dep", deps = ["//third_party/spirv-tools/src:spirv_tools"])
""",
        },
        use_real_module = True,
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _msg("//fuchsia_build_generated/zlib:minizip", "fuchsia_build_generated/zlib", "zlib", "@zlib//:minizip"),
            filepath = "src/violating/BUILD.bazel",
            line = 2,
            col = 43,
            end_col = 81,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/googletest/src:gtest", "third_party/googletest/src", "com_google_googletest", "@com_google_googletest//:gtest"),
            filepath = "src/violating/BUILD.bazel",
            line = 3,
            col = 40,
            end_col = 74,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/freetype2:__pkg__", "third_party/freetype2", "freetype2", "@freetype2//:__pkg__"),
            filepath = "src/violating/BUILD.bazel",
            line = 4,
            col = 49,
            end_col = 80,
        ),
        testing.finding(
            level = "error",
            message = _msg("//third_party/spirv-tools/src:spirv_tools", "third_party/spirv-tools/src", "spirv_tools", "@spirv_tools//:spirv_tools"),
            filepath = "src/violating/BUILD.bazel",
            line = 5,
            col = 46,
            end_col = 87,
        ),
    ))

def test_real_toplevel_module_allowed():
    res = _run_no_main_repo_labels_for_external_repos_test(
        {
            "src/allowed/BUILD.bazel": """
filegroup(
    name = "re2_wrapper",
    deps = [
        "//third_party/re2",
        "@zlib",
        "@com_google_googletest//:gtest",
    ],
)
""",
        },
        use_real_module = True,
    )
    asserts.eq(res.findings, ())
