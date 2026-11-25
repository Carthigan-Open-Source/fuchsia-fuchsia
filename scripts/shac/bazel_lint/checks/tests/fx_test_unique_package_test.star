# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for bazel_fx_test_unique_package."""

load(
    "//scripts/shac/bazel.star",
    "_bazel_fx_test_unique_package",
)
load("./base_test.star", "run_lint_test")

_ERROR_MSG = (
    "`:first_test` already wraps `:shared_package`. Each `fx_package()` can " +
    "only be wrapped by one `fx_test()`: device tests are named after their " +
    "component URLs, so both targets would produce tests with the same name. " +
    "Give this `fx_test()` its own `fx_package()`. " +
    "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#one-fx-test-per-fx-package."
)

# The first `fx_test()` of a package is fine, and the second gets a finding.
_VIOLATION = """
fx_test(name = "first_test", package = ":shared_package")
fx_test(name = "second_test", package = ":shared_package")
"""

def _run_fx_test_unique_package_test(files):
    return run_lint_test(
        _bazel_fx_test_unique_package,
        "bazel_fx_test_unique_package",
        files,
    )

def _finding(filepath, line, col, end_col):
    return testing.finding(
        level = "error",
        message = _ERROR_MSG,
        filepath = filepath,
        line = line,
        col = col,
        end_col = end_col,
    )

def test_disallowed_shared_package():
    # Every later `fx_test()` of the package gets a finding, however its label
    # for the package is written.
    res = _run_fx_test_unique_package_test({
        "pkg/BUILD.bazel": _VIOLATION + """fx_test(name = "absolute_label_test", package = "//pkg:shared_package")
fx_test(name = "canonical_label_test", package = "@@//pkg:shared_package")
fx_test(name = "bare_name_test", package = "shared_package")
""",
    })
    asserts.eq(res.findings, (
        _finding("pkg/BUILD.bazel", line = 3, col = 31, end_col = 58),
        _finding("pkg/BUILD.bazel", line = 4, col = 39, end_col = 71),
        _finding("pkg/BUILD.bazel", line = 5, col = 40, end_col = 74),
        _finding("pkg/BUILD.bazel", line = 6, col = 34, end_col = 60),
    ))

def test_disallowed_directory_shorthand():
    # `//shared_package` is short for `//shared_package:shared_package`.
    res = _run_fx_test_unique_package_test({
        "shared_package/BUILD.bazel": """
fx_test(name = "first_test", package = ":shared_package")
fx_test(name = "shorthand_test", package = "//shared_package")
""",
    })
    asserts.eq(res.findings, (
        _finding("shared_package/BUILD.bazel", line = 3, col = 34, end_col = 62),
    ))

def test_disallowed_in_root_build_file():
    res = _run_fx_test_unique_package_test({
        "BUILD.bazel": """
fx_test(name = "first_test", package = ":shared_package")
fx_test(name = "root_label_test", package = "//:shared_package")
""",
    })
    asserts.eq(res.findings, (
        _finding("BUILD.bazel", line = 3, col = 35, end_col = 64),
    ))

def test_allowed_separate_packages():
    res = _run_fx_test_unique_package_test({
        "pkg/BUILD.bazel": """
fx_test(name = "first_test", package = ":first_package")
fx_test(name = "second_test", package = ":second_package")

# Packages with the same name in other directories are different packages.
fx_test(name = "other_dir_test", package = "//other:first_package")
fx_test(name = "subdir_test", package = "//pkg/sub:first_package")

# Only string literals are compared.
fx_test(name = "selected_test", package = select({"//conditions:default": ":first_package"}))
fx_test(name = "variable_test", package = FIRST_PACKAGE)
""",
        # The same label in another `BUILD.bazel` file is a different package.
        "other/BUILD.bazel": """
fx_test(name = "first_test", package = ":first_package")
""",
        # In the root package, only `//:` labels are in the same package.
        "BUILD.bazel": """
fx_test(name = "first_test", package = ":first_package")
fx_test(name = "other_dir_test", package = "//other:first_package")
""",
    })
    asserts.eq(res.findings, ())

def test_ignored_file_types():
    res = _run_fx_test_unique_package_test({
        "pkg/defs.bzl": _VIOLATION,
        "MODULE.bazel": _VIOLATION,
    })
    asserts.eq(res.findings, ())

def run_fx_test_unique_package_tests():
    """Runs all fx_test_unique_package tests."""
    test_disallowed_shared_package()
    test_disallowed_directory_shorthand()
    test_disallowed_in_root_build_file()
    test_allowed_separate_packages()
    test_ignored_file_types()
