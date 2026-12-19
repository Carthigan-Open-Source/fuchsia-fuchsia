# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for bazel_no_test_visibility."""

load(
    "//scripts/shac/bazel.star",
    "_bazel_no_test_visibility",
)
load("./base_test.star", "run_lint_test")

_ERROR_MSG = (
    "Don't set non-private `visibility` on Bazel test targets. " +
    "`fx gen` discovers tests through `bazel_test_suite()` patterns in GN " +
    "and builds them as top-level targets, so they don't need to be visible " +
    "to other packages. Remove `visibility` (or use " +
    '`["//visibility:private"]` if and only if the package sets `default_visibility`). ' +
    "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#target-names-and-visibility."
)

_VIOLATION = """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")

host_test(
    name = "example_test",
    visibility = ["//src/foo:__pkg__"],
)
"""

def _run_no_test_visibility_test(files):
    return run_lint_test(
        _bazel_no_test_visibility,
        "bazel_no_test_visibility",
        files,
    )

def test_disallowed_test_visibility():
    res = _run_no_test_visibility_test({
        "src/foo/BUILD.bazel": _VIOLATION,
        # Custom .bzl wrapper macro resolved lazily through load().
        "src/bar/my_test.bzl": """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")

def _my_unittest_impl(name, **kwargs):
    fx_test(name = name, **kwargs)

my_unittest_package = macro(implementation = _my_unittest_impl)
""",
        "src/bar/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
load(":my_test.bzl", my_unittest = "my_unittest_package")

fx_test(
    name = "device_test",
    visibility = ["//visibility:public"],
)
my_unittest(
    name = "aliased_unittest",
    visibility = [
        "//visibility:private",
        "//src/bar:__subpackages__",
    ],
)
""",
        "src/baz/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")

[
    host_test(
        name = name,
        visibility = OTHER_VISIBILITY,
    )
    for name in ["first_test", "second_test"]
]
""",
        "src/bootfs_disallowed/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")

fx_bootfs_test(
    name = "broad_bootfs_test",
    visibility = ["//:__subpackages__"],
)
""",
    })
    bootfs_error_msg = (
        "Don't set broad `visibility` on `fx_bootfs_test()` targets. " +
        "`fx_bootfs_test()` targets may only be private or visible to " +
        '`["//src/bringup/tests:__pkg__"]` so `fx_bootfs_files_package(resources = [...])` ' +
        "can consume them. Remove `visibility`, use " +
        '`["//src/bringup/tests:__pkg__"]`, or use `["//visibility:private"]` ' +
        "if the package sets `default_visibility`. " +
        "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#target-names-and-visibility."
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/bar/BUILD.bazel",
            line = 7,
            col = 5,
            end_col = 41,
        ),
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/bar/BUILD.bazel",
            line = 11,
            end_line = 14,
            col = 5,
            end_col = 6,
        ),
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/baz/BUILD.bazel",
            line = 7,
            col = 9,
            end_col = 38,
        ),
        testing.finding(
            level = "error",
            message = bootfs_error_msg,
            filepath = "src/bootfs_disallowed/BUILD.bazel",
            line = 6,
            col = 5,
            end_col = 40,
        ),
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/foo/BUILD.bazel",
            line = 6,
            col = 5,
            end_col = 39,
        ),
    ))

def test_allowed_test_visibility():
    res = _run_no_test_visibility_test({
        "src/bootfs/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")

fx_bootfs_test(
    name = "bootfs_test",
    visibility = ["//src/bringup/tests:__pkg__"],
)
""",
        "src/foo/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")

# Omitting visibility is allowed.
host_test(
    name = "default_private_test",
)

# Explicit None uses Bazel's default visibility.
host_test(
    name = "none_visibility_test",
    visibility = None,
)

# Empty visibility list is strictly private in Bazel.
fx_test(
    name = "empty_visibility_test",
    visibility = [],
)

# Non-test targets may set visibility.
rustc_library(
    name = "my_lib",
    visibility = ["//src/bar:__pkg__"],
)
""",
        # Explicit private visibility is allowed (needed when package sets default_visibility).
        "src/pkg_default/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")

package(default_visibility = ["//src/pkg_default:__subpackages__"])

fx_test(
    name = "explicit_private_test",
    visibility = ["//visibility:private"],
)

fx_test(
    name = "repo_prefixed_private_test",
    visibility = ["@//visibility:private"],
)
""",
        # Local macro shadowing a test rule name without wrapping a real test rule is ignored.
        "src/local/defs.bzl": """
def host_test(name, visibility = None):
    pass
""",
        "src/local/BUILD.bazel": """
load("//src/local:defs.bzl", "host_test")

host_test(
    name = "shadowed_non_test_macro",
    visibility = ["//src/local:__subpackages__"],
)
""",
    })
    asserts.eq(res.findings, ())

_EXPECTED_INHERITED_MSG = (
    "Bazel test targets should not inherit a package " +
    "`default_visibility` override. `fx gen` discovers tests through `bazel_test_suite()` " +
    "patterns in GN and builds them as top-level targets, so they don't need " +
    'to be visible to other packages. Set `visibility = ["//visibility:private"]` ' +
    "on this test target (or remove `default_visibility` from `package()`). " +
    "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#target-names-and-visibility."
)

_EXPECTED_BOOTFS_INHERITED_MSG = (
    "`fx_bootfs_test()` targets should not inherit a package " +
    "`default_visibility` override. Set " +
    '`visibility = ["//visibility:private"]` or ' +
    '`visibility = ["//src/bringup/tests:__pkg__"]` ' +
    "on this test target (or remove `default_visibility` from `package()`). " +
    "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#target-names-and-visibility."
)

def test_inherited_package_default_visibility():
    res = _run_no_test_visibility_test({
        "src/bootfs_inherited/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")

package(default_visibility = ["//src/bootfs_inherited:__subpackages__"])

fx_bootfs_test(
    name = "omitted_bootfs_vis_test",
)
""",
        "src/inherited/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")

package(default_visibility = ["//src/inherited:__subpackages__"])

fx_test(
    name = "omitted_vis_test",
)

fx_test(
    name = "none_vis_test",
    visibility = None,
)
""",
        "src/private_default/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")

package(default_visibility = ["//visibility:private"])

fx_test(
    name = "omitted_vis_private_default",
)
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _EXPECTED_BOOTFS_INHERITED_MSG,
            filepath = "src/bootfs_inherited/BUILD.bazel",
            line = 6,
            end_line = 8,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _EXPECTED_INHERITED_MSG,
            filepath = "src/inherited/BUILD.bazel",
            line = 6,
            end_line = 8,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _EXPECTED_INHERITED_MSG,
            filepath = "src/inherited/BUILD.bazel",
            line = 12,
            col = 5,
            end_col = 22,
        ),
        testing.finding(
            level = "error",
            message = _EXPECTED_INHERITED_MSG,
            filepath = "src/private_default/BUILD.bazel",
            line = 6,
            end_line = 8,
            col = 1,
            end_col = 2,
        ),
    ))

def test_policy_exempt_paths():
    res = _run_no_test_visibility_test({
        "build/bazel_sdk/tests/BUILD.bazel": _VIOLATION,
    })
    asserts.eq(res.findings, ())

def test_ignored_file_types():
    res = _run_no_test_visibility_test({
        "src/foo/defs.bzl": _VIOLATION,
        "MODULE.bazel": _VIOLATION,
    })
    asserts.eq(res.findings, ())
