# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for bazel_no_test_suite_rollups."""

load(
    "//scripts/shac/bazel.star",
    "_bazel_no_test_suite_rollups",
)
load("./base_test.star", "run_lint_test")

_ERROR_MSG = (
    "Don't define rollup `test_suite()` targets. `tests.json` finds Bazel " +
    "tests through `bazel_test_suite()` patterns in GN (such as " +
    "`\"//src/foo/...\"`), so this `test_suite()` is unused. Delete it and " +
    "make sure that a `bazel_test_suite()` pattern covers this package. " +
    "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#no-rollup-test-suites."
)

_STAND_IN_ERROR_MSG = (
    "Don't define rollup test targets. `tests.json` finds Bazel tests " +
    "through `bazel_test_suite()` patterns in GN (such as " +
    "`\"//src/foo/...\"`), so a target that's empty or only wraps tests or " +
    "other rollups does nothing. Delete it, remove any GN dependencies on " +
    "it (such as from a parent `group(\"tests\")`), and make sure that a " +
    "`bazel_test_suite()` pattern covers this package. " +
    "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#no-rollup-test-suites."
)

_VIOLATION = 'test_suite(name = "tests", tests = [":foo_test"])\n'

def _run_no_test_suite_rollups_test(files):
    return run_lint_test(
        _bazel_no_test_suite_rollups,
        "bazel_no_test_suite_rollups",
        files,
    )

def test_disallowed_test_suites():
    res = _run_no_test_suite_rollups_test({
        "src/foo/BUILD.bazel": "\n" + _VIOLATION + """test_suite(
    name = "host_tests",
    tests = [],
    visibility = ["//src:__pkg__"],
)
""",
        # Only the exact build-only visibility is exempt.
        "src/bar/BUILD.bazel": """
test_suite(
    name = "tests",
    tests = [":bar_test"],
    visibility = [
        "//build/bazel/rules/tests:__pkg__",
        "//src:__pkg__",
    ],
)
""",
        "src/qux/BUILD.bazel": """
test_suite(
    name = "tests",
    tests = [":qux_test"],
    tags = ["no-sandbox"],
)
test_suite(
    name = "more_tests",
    tests = [":qux_test"],
    tags = MANUAL_TAGS,
)
""",
        "src/baz/BUILD.bazel": """
test_suite(
    name = "tests",
    tests = [":baz_test"],
    visibility = ["//build/bazel/rules/tests:__pkg__", OTHER_VISIBILITY],
)
test_suite(
    name = "more_tests",
    tests = [":baz_test"],
    visibility = ["//build/bazel/rules/tests:__pkg__"] + OTHER_VISIBILITY,
)
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/bar/BUILD.bazel",
            line = 2,
            end_line = 9,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/baz/BUILD.bazel",
            line = 2,
            end_line = 6,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/baz/BUILD.bazel",
            line = 7,
            end_line = 11,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/foo/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 50,
        ),
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/foo/BUILD.bazel",
            line = 3,
            end_line = 7,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/qux/BUILD.bazel",
            line = 2,
            end_line = 6,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _ERROR_MSG,
            filepath = "src/qux/BUILD.bazel",
            line = 7,
            end_line = 11,
            col = 1,
            end_col = 2,
        ),
    ))

def test_disallowed_stand_in_rollups():
    res = _run_no_test_suite_rollups_test({
        "src/foo/BUILD.bazel": """
stamp_group(
    name = "tests",
    testonly = True,
    stamp = "tests.stamp",
    deps = [],
)
stamp_group(
    name = "host_tests",
    stamp = "host_tests.stamp",
)
alias(
    name = "foo-tests",
    actual = "//src/foo/cpp:foo-cpp-test",
)
filegroup(
    name = "tests",
    srcs = [
        ":foo_test",
        "//src/foo/bar:tests",
        "//src/foo/baz/tests",
    ],
)
""",
        "src/baz/tests/BUILD.bazel": """
stamp_group(
    name = "other_tests",
    deps = ["//src/baz/tests"],
)
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _STAND_IN_ERROR_MSG,
            filepath = "src/baz/tests/BUILD.bazel",
            line = 2,
            end_line = 5,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _STAND_IN_ERROR_MSG,
            filepath = "src/foo/BUILD.bazel",
            line = 2,
            end_line = 7,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _STAND_IN_ERROR_MSG,
            filepath = "src/foo/BUILD.bazel",
            line = 8,
            end_line = 11,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _STAND_IN_ERROR_MSG,
            filepath = "src/foo/BUILD.bazel",
            line = 12,
            end_line = 15,
            col = 1,
            end_col = 2,
        ),
        testing.finding(
            level = "error",
            message = _STAND_IN_ERROR_MSG,
            filepath = "src/foo/BUILD.bazel",
            line = 16,
            end_line = 23,
            col = 1,
            end_col = 2,
        ),
    ))

def test_allowed_stand_ins():
    res = _run_no_test_suite_rollups_test({
        "src/foo/BUILD.bazel": """
# Builds a non-test target, so it's not a pure rollup.
stamp_group(
    name = "tests",
    deps = ["//sdk/fidl/fuchsia.foo:fuchsia.foo_cpp"],
)
stamp_group(
    name = "unit_tests",
    deps = [
        ":foo_test",
        ":foo_lib",
    ],
)
filegroup(
    name = "data_tests",
    srcs = [":foo_test"],
    data = [":foo_lib"],
)
# The check can't tell what non-literal values contain.
stamp_group(
    name = "extra_tests",
    deps = [":foo_test", EXTRA_DEP],
)
stamp_group(
    name = "kwargs_tests",
    **COMMON_KWARGS
)
filegroup(
    name = "more_tests",
    srcs = [":" + t for t in TESTS],
)
alias(
    name = "other_tests",
    actual = select({"//conditions:default": ":foo_test"}),
)
# Not named like a test rollup.
stamp_group(
    name = "drivers",
    deps = [],
)
alias(
    name = "foo-test",
    actual = "//src/foo/cpp:foo-cpp-test",
)
filegroup(
    name = "build_only_tests",
    testonly = True,
    srcs = [":foo_test"],
    visibility = ["//build/bazel/rules/tests:__pkg__"],
)
stamp_group(
    name = "stress_tests",
    deps = [":foo_stress_test"],
    tags = ["manual"],
)
""",
    })
    asserts.eq(res.findings, ())

def test_allowed_build_only_test_suites():
    res = _run_no_test_suite_rollups_test({
        "src/foo/rules/tests/BUILD.bazel": """
test_suite(
    name = "analysis_tests",
    tests = [":foo_analysis_test"],
    visibility = ["//build/bazel/rules/tests:__pkg__"],
)
test_suite(
    name = "quick_build_only_tests",
    tests = [":foo_analysis_test"],
    visibility = ["@//build/bazel/rules/tests:__pkg__"],
)
""",
    })
    asserts.eq(res.findings, ())

def test_allowed_manual_test_suites():
    res = _run_no_test_suite_rollups_test({
        "src/foo/BUILD.bazel": """
test_suite(
    name = "stress_tests",
    tests = [":foo_stress_test"],
    tags = ["manual"],
)
test_suite(
    name = "benchmarks",
    tests = [":foo_benchmark_test"],
    tags = [
        "no-sandbox",
        "manual",
    ],
)
""",
    })
    asserts.eq(res.findings, ())

def test_policy_exempt_paths():
    res = _run_no_test_suite_rollups_test({
        "build/bazel/rules/foo/tests/BUILD.bazel": _VIOLATION,
        "build/bazel_sdk/tests/fuchsia/foo/BUILD.bazel": _VIOLATION,
    })
    asserts.eq(res.findings, ())

def test_ignored_file_types():
    res = _run_no_test_suite_rollups_test({
        "MODULE.bazel": _VIOLATION,
        "WORKSPACE.bazel": _VIOLATION,
        "src/foo/defs.bzl": "def foo(name):\n    native." + _VIOLATION,
    })
    asserts.eq(res.findings, ())
