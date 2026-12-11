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

_PRIVATE_VISIBILITY = "//visibility:private"


def _is_private_visibility(kw: ast.keyword) -> bool:
    """Returns True if `kw` is `None`, `[]`, or `["//visibility:private"]`."""
    if isinstance(kw.value, ast.Constant) and kw.value.value is None:
        return True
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
        and normalize_repo_prefix(elt.value) == _PRIVATE_VISIBILITY
    )


@register_check
class TestVisibilityCheck(BazelCheck):
    """Disallows non-private `visibility` on discoverable Bazel test targets."""

    name = "bazel_test_visibility"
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
        for call in fc.calls:
            if call.func_name not in test_rules:
                continue
            visibility_kw = call.keywords.get("visibility")
            if visibility_kw is None or _is_private_visibility(visibility_kw):
                continue
            fc.report(
                _ERROR_MSG,
                visibility_kw,
                level="error",
                url=_REFERENCE_URL,
            )
