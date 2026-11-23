# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared platform constraint attributes and validation helpers for non-SDK rules.

We validate constraints in rule implementations rather than setting
`target_compatible_with` on each target so every instance of the rule is
checked automatically with an actionable error message naming the transition
target to use instead.
"""

visibility(["//build/bazel/rules/..."])

FUCHSIA_PLATFORM_ONLY_ATTRS = {
    "_fuchsia_constraint": attr.label(
        default = "@platforms//os:fuchsia",
    ),
    "_without_sdk_rules_constraint": attr.label(
        default = "//build/bazel/platforms:fuchsia_artifacts_build_without_sdk_rules",
    ),
}

def validate_fuchsia_platform_only(ctx, rule_name, *, sdk_alternative = None):
    """Fails analysis if `ctx` is not in the non-SDK `fuchsia_platform` configuration.

    Args:
      ctx: Rule context (`FUCHSIA_PLATFORM_ONLY_ATTRS` must be merged into `attrs`).
      rule_name: Name of the rule to display in the failure message.
      sdk_alternative: Optional guidance appended when a `fuchsia_sdk` transition alternative exists.
    """
    is_fuchsia = ctx.target_platform_has_constraint(
        ctx.attr._fuchsia_constraint[platform_common.ConstraintValueInfo],
    )
    is_without_sdk = ctx.target_platform_has_constraint(
        ctx.attr._without_sdk_rules_constraint[platform_common.ConstraintValueInfo],
    )
    if not is_fuchsia or not is_without_sdk:
        msg = (
            "`%s` can only be evaluated in the non-SDK `fuchsia_platform` " +
            "Bazel configuration."
        ) % rule_name
        if sdk_alternative:
            msg += " " + sdk_alternative
        fail(msg)
