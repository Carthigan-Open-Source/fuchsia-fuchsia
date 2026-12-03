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

def run_no_test_suite_rollups_tests():
    """Runs all no_test_suite_rollups tests."""
    test_disallowed_test_suites()
    test_allowed_build_only_test_suites()
    test_allowed_manual_test_suites()
    test_policy_exempt_paths()
    test_ignored_file_types()
