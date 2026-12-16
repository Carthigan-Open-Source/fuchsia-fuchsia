# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks that BUILD.bazel files don't define rollup test targets.

`tests.json` finds Bazel tests through `bazel_test_suite()` patterns in GN and
rejects `test_suite()` labels, so a `test_suite()` that rolls up a package's or
area's tests does nothing. Stale migration changes keep adding them anyway.

The same goes for `stamp_group()`, `alias()`, and `filegroup()` targets named
like test rollups that only wrap tests or other rollups. In `bazel2gn`
packages, these usually exist only so that an unmigrated parent `BUILD.gn`
can keep depending on `<pkg>:tests`.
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

_STAND_IN_ERROR_MSG = (
    "Don't define rollup test targets. `tests.json` finds Bazel tests "
    "through `bazel_test_suite()` patterns in GN (such as "
    '`"//src/foo/..."`), so a target that\'s empty or only wraps tests or '
    "other rollups does nothing. Delete it, remove any GN dependencies on it "
    '(such as from a parent `group("tests")`), and make sure that a '
    "`bazel_test_suite()` pattern covers this package."
)

_RULE_TESTS_PACKAGE_VISIBILITY = "//build/bazel/rules/tests:__pkg__"

# Rules that can stand in for a `test_suite()`, mapped to the attributes that
# hold the wrapped labels.
_STAND_IN_RULE_ATTRS = {
    "alias": ("actual",),
    "filegroup": ("srcs", "data"),
    "stamp_group": ("deps",),
}


def _looks_like_test_rollup_name(name: str) -> bool:
    return name == "tests" or name.endswith(("_tests", "-tests"))


def _label_target_name(label: str) -> str:
    if ":" in label:
        return label.rsplit(":", 1)[1]
    return label.rsplit("/", 1)[-1]


def _is_test_or_rollup_label(label: str) -> bool:
    name = _label_target_name(label)
    return name.endswith(("_test", "-test")) or _looks_like_test_rollup_name(
        name
    )


def _wraps_only_tests(call: CallInfo, attr: str) -> bool:
    """Returns True if `attr` is missing, empty, or only lists test labels.

    Non-literal values (variables, comprehensions, `select()`s, etc.) and calls
    that forward `**kwargs` return False, since the check can't tell what they
    contain.
    """
    if call.forwards_kwargs:
        return False
    kw = call.keywords.get(attr)
    if kw is None:
        return True
    value = kw.value
    if isinstance(value, ast.Constant) and isinstance(value.value, str):
        return _is_test_or_rollup_label(value.value)
    if not isinstance(value, ast.List):
        return False
    return all(
        isinstance(elt, ast.Constant)
        and isinstance(elt.value, str)
        and _is_test_or_rollup_label(elt.value)
        for elt in value.elts
    )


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
    """Disallows non-manual `test_suite()`s and stand-ins in BUILD.bazel files."""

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
        if call.func_name == "test_suite":
            message = _ERROR_MSG
        elif call.func_name in _STAND_IN_RULE_ATTRS:
            if not self._is_stand_in_rollup(call):
                return
            message = _STAND_IN_ERROR_MSG
        else:
            return
        # Build-only test targets outside //build/bazel that only
        # //build/bazel/rules/tests can see are built there rather than run
        # from tests.json.
        if _is_visible_only_to(call, _RULE_TESTS_PACKAGE_VISIBILITY):
            return
        # Manual suites group tests for running by hand with `fx bazel test`,
        # and a manual tag on a stand-in at least signals the same intent.
        if _has_manual_tag(call):
            return
        fc.report(message, call.node, level="error", url=_REFERENCE_URL)

    def _is_stand_in_rollup(self, call: CallInfo) -> bool:
        if call.target_name is None or not _looks_like_test_rollup_name(
            call.target_name
        ):
            return False
        # A target that depends on anything other than tests, like a library
        # that's only built to check that it compiles, isn't a pure rollup.
        return all(
            _wraps_only_tests(call, attr)
            for attr in _STAND_IN_RULE_ATTRS[call.func_name]
        )
