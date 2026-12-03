# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks that BUILD.bazel files don't define rollup `test_suite()` targets.

`tests.json` finds Bazel tests through `bazel_test_suite()` patterns in GN and
rejects `test_suite()` labels, so a `test_suite()` that rolls up a package's or
area's tests does nothing. Stale migration changes keep adding them anyway.
"""

import ast

from framework import (
    BazelCheck,
    CallInfo,
    FileContext,
    FileKind,
    normalize_repo_prefix,
    register_check,
)

_REFERENCE_URL = "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#no-rollup-test-suites"

_ERROR_MSG = (
    "Don't define rollup `test_suite()` targets. `tests.json` finds Bazel "
    "tests through `bazel_test_suite()` patterns in GN (such as "
    '`"//src/foo/..."`), so this `test_suite()` is unused. Delete it and '
    "make sure that a `bazel_test_suite()` pattern covers this package."
)

_RULE_TESTS_PACKAGE_VISIBILITY = "//build/bazel/rules/tests:__pkg__"


def _is_visible_only_to(call: CallInfo, label: str) -> bool:
    """Returns True if `call` has a literal `visibility` of exactly `[label]`.

    `label` must be in normalized form, without a leading `@` or `@@`.
    """
    kw = call.keywords.get("visibility")
    if (
        kw is None
        or not isinstance(kw.value, ast.List)
        or len(kw.value.elts) != 1
    ):
        return False
    elt = kw.value.elts[0]
    return (
        isinstance(elt, ast.Constant)
        and isinstance(elt.value, str)
        and normalize_repo_prefix(elt.value) == label
    )


def _has_manual_tag(call: CallInfo) -> bool:
    """Returns True if `call` has a literal `tags` list containing "manual"."""
    kw = call.keywords.get("tags")
    if kw is None or not isinstance(kw.value, ast.List):
        return False
    return any(
        isinstance(elt, ast.Constant) and elt.value == "manual"
        for elt in kw.value.elts
    )


@register_check
class NoTestSuiteRollupsCheck(BazelCheck):
    """Disallows non-manual `test_suite()` targets in BUILD.bazel files."""

    name = "bazel_no_test_suite_rollups"
    # Macros in .bzl files may use `test_suite()` to give a single test a
    # user-facing name, which is harmless.
    file_kinds = frozenset({FileKind.BUILD})
    policy_exempt_globs = (
        # Tests of the build's own Bazel rules (mostly `analysistest`
        # suites), which //build/bazel/rules/tests builds rather than running
        # from tests.json.
        "build/bazel/**",
        # The Bazel SDK has its own workspace and test runner, which don't use
        # tests.json.
        "build/bazel_sdk/**",
    )
    supports_allowlist = True
    supports_targets_allowlist = True

    def check_call(self, fc: FileContext, call: CallInfo) -> None:
        if call.func_name != "test_suite":
            return
        # Build-only test suites outside //build/bazel that only
        # //build/bazel/rules/tests can see are built there rather than run
        # from tests.json.
        if _is_visible_only_to(call, _RULE_TESTS_PACKAGE_VISIBILITY):
            return
        # Manual suites group tests for running by hand with `fx bazel test`.
        if _has_manual_tag(call):
            return
        fc.report(_ERROR_MSG, call.node, level="error", url=_REFERENCE_URL)
