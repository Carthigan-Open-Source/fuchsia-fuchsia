# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Cycle-free feature_flag() rule for C++ and Rust toolchain features."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load(":toolchain.bzl", "is_exec_configuration")
load(
    ":variant_defs.bzl",
    "INSTRUMENTED_TAG_FEATURES",
    "SUPPORTED_VARIANT_FEATURES",
)

visibility("public")

def _is_leaf_enabled(name, features, disabled_features, enabled_features):
    return (name not in disabled_features) and (
        name in enabled_features or name in features
    )

def _is_any_leaf_enabled(leaf_list, features, disabled_features, enabled_features):
    for f in leaf_list:
        if _is_leaf_enabled(f, features, disabled_features, enabled_features):
            return True
    return False

def _feature_flag_impl(ctx):
    """Evaluate whether a toolchain feature is enabled in the current configuration.

    Args:
        ctx: Rule context.

    Returns:
        List of providers (FeatureFlagInfo and BuildSettingInfo).
    """
    feature_name = ctx.attr.feature_name

    # Exec-configured build tools and proc-macros must not inherit host platform
    # variant features (e.g. `host_asan` on `--host_platform=//build/bazel/platforms:host`).
    # Analysis tests wrapped in `build_for_host` (`cfg = "exec"`) retain `-exec-`
    # in `ctx.bin_dir.path` even after transitioning `--platforms` to a Fuchsia
    # test platform, so do not suppress `enabled_features` when targeting Fuchsia.
    is_host_exec = is_exec_configuration(ctx) and not ctx.target_platform_has_constraint(
        ctx.attr._fuchsia_os[platform_common.ConstraintValueInfo],
    )
    enabled_features = [] if is_host_exec else ctx.attr._enabled_features[BuildSettingInfo].value
    disabled_features = ctx.disabled_features
    features = ctx.features

    if feature_name in disabled_features:
        is_enabled = False
    elif feature_name in enabled_features or feature_name in features:
        is_enabled = True
    elif feature_name == "instrumented":
        is_enabled = _is_any_leaf_enabled(
            INSTRUMENTED_TAG_FEATURES,
            features,
            disabled_features,
            enabled_features,
        )
    elif feature_name == "lto":
        is_enabled = _is_any_leaf_enabled(
            ("thinlto", "cfi"),
            features,
            disabled_features,
            enabled_features,
        )
    elif feature_name == "lsan":
        # ASan and HWASan runtimes bundle LSan support, so "lsan" is implied
        # whenever "asan" or "hwasan" is active unless explicitly disabled.
        is_enabled = _is_any_leaf_enabled(
            ("asan", "hwasan"),
            features,
            disabled_features,
            enabled_features,
        )
    else:
        is_enabled = False

    return [
        config_common.FeatureFlagInfo(value = str(is_enabled)),
        BuildSettingInfo(value = is_enabled),
    ]

feature_flag = rule(
    implementation = _feature_flag_impl,
    doc = "A cycle-free flag whose value ('True' or 'False') reflects whether a toolchain feature is enabled via `--features`, `transitive_features`, or `@fuchsia_rules_common//build_flags:enabled_features`.",
    attrs = {
        "feature_name": attr.string(
            mandatory = True,
            values = list(SUPPORTED_VARIANT_FEATURES),
        ),
        "_enabled_features": attr.label(
            default = "@fuchsia_rules_common//build_flags:enabled_features",
            providers = [BuildSettingInfo],
        ),
        "_fuchsia_os": attr.label(
            default = "@platforms//os:fuchsia",
            providers = [platform_common.ConstraintValueInfo],
        ),
    },
)
