# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks that BUILD.bazel files avoid default_visibility in package()."""

import ast

from framework import (
    BazelCheck,
    CallInfo,
    FileContext,
    FileKind,
    normalize_repo_prefix,
    register_check,
)

from .visibility_utils import ALLOWED_VENDOR_TARGET_VISIBILITY_LABELS

_REFERENCE_URL = "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/build_files#avoid-package-default-visibility"

_BROAD_VISIBILITY_ERROR_MSG = (
    "Do not use `default_visibility` in `package()` for broad visibility "
    "(such as `//visibility:public` or top-level `__subpackages__`). "
    "Specify `visibility` on individual targets instead."
)

_NARROW_VISIBILITY_WARNING_MSG = (
    "Prefer specifying `visibility` on individual targets rather than setting "
    "`default_visibility` in `package()`. `default_visibility` should only be "
    "used when every target in the file (with no private helper targets) "
    "shares the same narrow visibility."
)


def _is_broad_visibility_label(label: str, *, subrepo_prefix: str = "") -> bool:
    """Returns True if `label` grants broad package visibility."""
    normalized = normalize_repo_prefix(label)
    if normalized == "//visibility:public":
        return True
    if normalized.startswith("//") and normalized.endswith(":__subpackages__"):
        pkg = normalized[2 : -len(":__subpackages__")]
        # Disallow the subrepo root (e.g. `//vendor/acme:__subpackages__` when
        # running inside `vendor/acme/`) and enclosing ancestor packages (e.g.
        # `//vendor:__subpackages__`) as broad repo-wide visibility. Even though
        # `ALLOWED_VENDOR_TARGET_VISIBILITY_LABELS` permits these labels in
        # `fuchsia.git` despite being broad, they are disallowed in vendor repos
        # because vendor repos and paths are not necessarily private from each
        # other the way they are from `fuchsia.git`.
        if subrepo_prefix and (
            pkg == subrepo_prefix or subrepo_prefix.startswith(f"{pkg}/")
        ):
            return True
        if normalized in ALLOWED_VENDOR_TARGET_VISIBILITY_LABELS:
            return False
        # TODO(https://fxbug.dev/590557050): Decide whether immediate top-level
        # directories within a subrepo (such as
        # `//vendor/acme/boards:__subpackages__`) should also be treated as
        # errors to match `fuchsia.git` (where `//boards:__subpackages__` has
        # `"/" not in pkg` and is an error, whereas inside a subrepo
        # `"/" in pkg` is True so it is currently a warning).
        # Root package ("") or top-level directory (e.g. //src:__subpackages__).
        return "/" not in pkg
    return False


def _has_broad_visibility(
    value_node: ast.expr, *, subrepo_prefix: str = ""
) -> bool:
    """Returns True if `value_node` contains any broad visibility label."""
    for node in ast.walk(value_node):
        if (
            isinstance(node, ast.Constant)
            and isinstance(node.value, str)
            and _is_broad_visibility_label(
                node.value, subrepo_prefix=subrepo_prefix
            )
        ):
            return True
    return False


@register_check
class PackageDefaultVisibilityCheck(BazelCheck):
    """Flags `default_visibility` in `package()` (error on broad, warning on narrow)."""

    name = "bazel_package_default_visibility"
    file_kinds = frozenset({FileKind.BUILD})
    supports_allowlist = True

    def check_call(self, fc: FileContext, call: CallInfo) -> None:
        if (
            call.func_name != "package"
            or "default_visibility" not in call.keywords
        ):
            return
        kw = call.keywords["default_visibility"]
        if _has_broad_visibility(kw.value, subrepo_prefix=fc.subrepo_prefix):
            fc.report(
                _BROAD_VISIBILITY_ERROR_MSG,
                kw,
                level="error",
                url=_REFERENCE_URL,
            )
        else:
            # Reaching here means visibility is not broad (e.g., narrow
            # subpackages or allowed vendor root labels). Emit a warning
            # recommending target-level visibility.
            fc.report(
                _NARROW_VISIBILITY_WARNING_MSG,
                kw,
                level="warning",
                url=_REFERENCE_URL,
            )
