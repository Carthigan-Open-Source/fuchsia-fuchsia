# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks that discoverable Bazel test targets don't set non-private `visibility`.

`fx gen` discovers discoverable Bazel tests through `bazel_test_suite()` patterns
in GN and builds them as top-level targets, so individual tests don't need to
be visible to other packages.
"""

import ast

from framework import (
    BazelCheck,
    FileContext,
    FileKind,
    normalize_repo_prefix,
    register_check,
)

from .test_rules_utils import loaded_test_rules

_REFERENCE_URL = "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#target-names-and-visibility"

_ERROR_MSG = (
    "Don't set non-private `visibility` on Bazel test targets. "
    "`fx gen` discovers tests through `bazel_test_suite()` patterns in GN "
    "and builds them as top-level targets, so they don't need to be visible "
    "to other packages. Remove `visibility` (or use "
    '`["//visibility:private"]` if and only if the package sets `default_visibility`).'
)

_INHERITED_DEFAULT_VISIBILITY_MSG = (
    "Bazel test targets should not inherit a package "
    "`default_visibility` override. `fx gen` discovers tests through `bazel_test_suite()` "
    "patterns in GN and builds them as top-level targets, so they don't need "
    'to be visible to other packages. Set `visibility = ["//visibility:private"]` '
    "on this test target (or remove `default_visibility` from `package()`)."
)

_PRIVATE_VISIBILITY = "//visibility:private"
_BOOTFS_VISIBILITY = "//src/bringup/tests:__pkg__"
_BOOTFS_ALLOWED_VISIBILITY = frozenset(
    {_PRIVATE_VISIBILITY, _BOOTFS_VISIBILITY}
)

_BOOTFS_ERROR_MSG = (
    "Don't set broad `visibility` on `fx_bootfs_test()` targets. "
    "`fx_bootfs_test()` targets may only be private or visible to "
    f'`["{_BOOTFS_VISIBILITY}"]` so `fx_bootfs_files_package(resources = [...])` '
    "can consume them. Remove `visibility`, use "
    f'`["{_BOOTFS_VISIBILITY}"]`, or use `["{_PRIVATE_VISIBILITY}"]` '
    "if the package sets `default_visibility`."
)

_BOOTFS_INHERITED_DEFAULT_VISIBILITY_MSG = (
    "`fx_bootfs_test()` targets should not inherit a package "
    "`default_visibility` override. Set "
    f'`visibility = ["{_PRIVATE_VISIBILITY}"]` or '
    f'`visibility = ["{_BOOTFS_VISIBILITY}"]` '
    "on this test target (or remove `default_visibility` from `package()`)."
)


def _is_explicit_none_expr(kw: ast.keyword) -> bool:
    """Returns True if `kw` is explicitly `None`."""
    return isinstance(kw.value, ast.Constant) and kw.value.value is None


def _is_allowed_visibility(
    kw: ast.keyword,
    allowed: frozenset[str] = frozenset({_PRIVATE_VISIBILITY}),
) -> bool:
    """Returns True if `kw` is `[]` or a 1-element list in `allowed`."""
    if not isinstance(kw.value, ast.List):
        return False
    if len(kw.value.elts) == 0:
        return True
    if len(kw.value.elts) != 1:
        return False
    elt = kw.value.elts[0]
    return (
        isinstance(elt, ast.Constant)
        and isinstance(elt.value, str)
        and normalize_repo_prefix(elt.value) in allowed
    )


def _has_default_visibility(fc: FileContext) -> bool:
    """Returns True if `fc` sets `package(default_visibility=...)`."""
    for call in fc.calls:
        if call.func_name != "package":
            continue
        default_vis_kw = call.keywords.get("default_visibility")
        if default_vis_kw is not None and not _is_explicit_none_expr(
            default_vis_kw
        ):
            return True
    return False


@register_check
class NoTestVisibilityCheck(BazelCheck):
    """Disallows non-private `visibility` on discoverable Bazel test targets."""

    name = "bazel_no_test_visibility"
    # Macros in .bzl files legitimately forward `visibility` to inner test
    # rules, so only check BUILD.bazel files.
    file_kinds = frozenset({FileKind.BUILD})
    policy_exempt_globs = (
        # The Bazel SDK has its own workspace and test runner, which don't use
        # tests.json.
        "build/bazel_sdk/**",
    )
    supports_allowlist = True
    supports_targets_allowlist = True

    def check_module(self, fc: FileContext) -> None:
        test_rules = loaded_test_rules(fc)
        if not test_rules:
            return
        has_default_visibility = _has_default_visibility(fc)
        for call in fc.calls:
            kind = test_rules.get(call.func_name)
            if kind is None:
                continue
            is_bootfs = kind == "bootfs"
            visibility_kw = call.keywords.get("visibility")
            if visibility_kw is None or _is_explicit_none_expr(visibility_kw):
                if has_default_visibility:
                    fc.report(
                        _BOOTFS_INHERITED_DEFAULT_VISIBILITY_MSG
                        if is_bootfs
                        else _INHERITED_DEFAULT_VISIBILITY_MSG,
                        call.node if visibility_kw is None else visibility_kw,
                        level="error",
                        url=_REFERENCE_URL,
                    )
                continue
            allowed = (
                _BOOTFS_ALLOWED_VISIBILITY
                if is_bootfs
                else frozenset({_PRIVATE_VISIBILITY})
            )
            if _is_allowed_visibility(visibility_kw, allowed=allowed):
                continue
            fc.report(
                _BOOTFS_ERROR_MSG if is_bootfs else _ERROR_MSG,
                visibility_kw,
                level="error",
                url=_REFERENCE_URL,
            )
