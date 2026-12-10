# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Common utilities for transition functions."""

load(
    "@fuchsia_rules_common//build_flags:variant_defs.bzl",
    "AUXILIARY_VARIANT_FEATURES",
    "FEATURE_TO_IMPLIED_GN_TAGS",
    "compute_active_gn_variant_tags",
)
load("@fuchsia_rules_common//debug_symbols:providers.bzl", "FuchsiaDebugSymbolInfo", "FuchsiaUnstrippedBinariesInfo")
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "CurrentVariantPackagingInfo",
    "FuchsiaPackageResourcesInfo",
    "TransitionedBinaryInfo",
)
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_info.bzl", "CcSharedLibraryInfo")
load("@rules_cc//cc/common:debug_package_info.bzl", "DebugPackageInfo")

visibility("public")

def set_command_line_option_value(input_args, option_prefix, option_value):
    """Set or reset of command-line option such as "--foo=bar".

    Args:
        input_args: [list(string)] A input list of command arguments.
        option_prefix: [string] The option prefix (e.g. "--foo=")
        option_value: [string] The new option value (e.g. "bar").
    Returns:
        If the option already appears in the input, change its value to option_value

        If multiple instances of the option appear in the input, they are all
        changed to the new value.

        Otherwise (i.e. if the option prefix is not in the input), return the input list
        with "${option_prefix}${option_value}" appended to it.
    """
    new_arg = option_prefix + option_value
    result = []
    replaced = False
    for arg in input_args:
        if arg.startswith(option_prefix):
            arg = new_arg
            replaced = True
        result.append(arg)

    if not replaced:
        result.append(new_arg)

    return result

def remove_command_line_option_values(input_args, option_prefix):
    """Remove all instances of a command-line option from an input arguments list.

    Args:
        input_args: [list(string)] A input list of command arguments.
        option_prefix: [string] The option prefix (e.g. "--foo=").
    Returns:
        new argument list, with all argument beginning with option_prefix removed.
    """
    return [arg for arg in input_args if not arg.startswith(option_prefix)]

def normalize_features_list(features):
    """Normalize a list of feature flag names.

    Args:
        features: A string list, each item is a feature flag name, that can be
            optionally prefixed with '-' to disable it, instead of enabling it.

    Returns:
        A sorted string list that contains a normalized version of the input list.
        Duplicates are removed and the last definition wins. The output is sorted
        to avoid configuration explosion.
    """
    features_map = {}

    for feature in reversed(features):
        if not feature:
            continue
        key = feature
        if feature[0] == "-":
            key = feature[1:]
        features_map.setdefault(key, feature)

    return sorted(features_map.values())

_ENABLED_FEATURES_FLAG = "@fuchsia_rules_common//build_flags:enabled_features"

VARIANT_TAGS = {k: True for k in FEATURE_TO_IMPLIED_GN_TAGS}

_STRIPPABLE_VARIANT_FEATURES = VARIANT_TAGS | {k: True for k in AUXILIARY_VARIANT_FEATURES}

def compute_transitioned_features(cur_features, cur_enabled_features, *, feature_names = [], exclude_toolchain_tags = []):
    """Computes transitioned features and enabled_features lists.

    Args:
        cur_features: List of strings from //command_line_option:features.
        cur_enabled_features: List of strings from @fuchsia_rules_common//build_flags:enabled_features.
        feature_names: List of strings from target's feature_names / transitive_features attribute.
        exclude_toolchain_tags: List of strings from target's exclude_toolchain_tags attribute.

    Returns:
        A tuple of (new_features, new_enabled_features).
    """
    cur_features = cur_features or []
    cur_enabled_features = cur_enabled_features or []
    feature_names = feature_names or []
    exclude_toolchain_tags = exclude_toolchain_tags or []

    norm_cur_features = normalize_features_list(cur_features)
    disabled_in_cur = {f[1:]: True for f in norm_cur_features if f.startswith("-")}
    active_variant_features = [
        f
        for f in (norm_cur_features + cur_enabled_features)
        if f and not f.startswith("-") and f not in disabled_in_cur and f in FEATURE_TO_IMPLIED_GN_TAGS
    ]
    active_tags = compute_active_gn_variant_tags(active_variant_features)

    excluded = any([t in active_tags for t in exclude_toolchain_tags])

    if not excluded and not feature_names:
        return cur_features, cur_enabled_features

    if excluded:
        # Mirror GN `variant_target()` fallback to the base toolchain: matching
        # any excluded tag resets all strippable variant features rather than
        # leaving a partially mixed variant active.
        new_enabled = [f for f in cur_enabled_features if f not in _STRIPPABLE_VARIANT_FEATURES]
        negated_features = ["-" + f for f in cur_enabled_features if f in _STRIPPABLE_VARIANT_FEATURES]
        base_features = []
        for f in norm_cur_features:
            raw = f.lstrip("-")
            if raw in _STRIPPABLE_VARIANT_FEATURES:
                if f.startswith("-"):
                    base_features.append(f)
                else:
                    negated_features.append("-" + raw)
                continue
            base_features.append(f)
        base_features = base_features + negated_features
    else:
        new_enabled = list(cur_enabled_features)
        base_features = list(norm_cur_features)

    new_features = normalize_features_list(base_features + feature_names)

    for fn in feature_names:
        if not fn:
            continue
        if fn.startswith("-"):
            dis = fn[1:]
            if dis in new_enabled:
                new_enabled.remove(dis)
        elif fn in VARIANT_TAGS and fn not in new_enabled:
            new_enabled.append(fn)

    return new_features, sorted(new_enabled)

def _features_list_transition_impl(settings, attr):
    cur_features = settings["//command_line_option:features"]
    cur_enabled = settings[_ENABLED_FEATURES_FLAG]
    feature_names = getattr(attr, "feature_names", [])
    exclude_tags = getattr(attr, "exclude_toolchain_tags", [])
    new_features, new_enabled = compute_transitioned_features(
        cur_features = cur_features,
        cur_enabled_features = cur_enabled,
        feature_names = feature_names,
        exclude_toolchain_tags = exclude_tags,
    )
    return {
        "//command_line_option:features": new_features,
        _ENABLED_FEATURES_FLAG: new_enabled,
    }

# Attributes required by `features_list_transition`.
FEATURES_LIST_TRANSITION_ATTRS = {
    # NOTE: The "features" attribute name is built-in and reserved by Bazel.
    "feature_names": attr.string_list(
        default = [],
        doc = "A list of feature flag names, each item can be prefixed with '-' to disable it instead of enabling it.",
    ),
    "exclude_toolchain_tags": attr.string_list(
        default = [],
        doc = "List of toolchain variant tags to exclude from this target and its transitive dependencies.",
    ),
    "_allowlist_function_transition": attr.label(
        default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
    ),
}

# Attribute dictionary for symbolic macros supporting `transitive_features`.
TRANSITIVE_FEATURES_ATTRS = {
    "transitive_features": attr.string_list(
        doc = """A list of feature flag names that apply to this target and all
        its transitive dependencies. Non-configurable. Each name can be prefixed with "-"
        to disable the feature instead of enabling it. If both `features` and
        `transitive_features` are used, the `features` list will override the
        `transitive_features` values for this target, but not for its dependencies.""",
        default = [],
        configurable = False,
    ),
}

EXCLUDE_TOOLCHAIN_TAGS_ATTRS = {
    "exclude_toolchain_tags": attr.string_list(
        doc = "List of toolchain variant tags to exclude from this target and its transitive dependencies.",
        default = [],
        configurable = False,
    ),
    "disable_instrumentation": attr.bool(
        doc = "Convenience shorthand equivalent to exclude_toolchain_tags = ['instrumented'].",
        default = False,
        configurable = False,
    ),
}

def resolve_exclude_toolchain_tags(*, exclude_toolchain_tags = None, disable_instrumentation = False):
    """Resolves exclude_toolchain_tags and disable_instrumentation into a sorted tag list.

    Args:
      exclude_toolchain_tags: Optional list of toolchain variant tags to exclude.
      disable_instrumentation: If true, adds 'instrumented' to the excluded tags.

    Returns:
      A sorted list of unique excluded toolchain tags.
    """
    resolved = list(exclude_toolchain_tags or [])
    if disable_instrumentation and "instrumented" not in resolved:
        resolved.append("instrumented")
    return sorted({tag: True for tag in resolved})

features_list_transition = transition(
    # Rules using this transition must include `FEATURES_LIST_TRANSITION_ATTRS`.
    implementation = _features_list_transition_impl,
    inputs = [
        "//command_line_option:features",
        _ENABLED_FEATURES_FLAG,
    ],
    outputs = [
        "//command_line_option:features",
        _ENABLED_FEATURES_FLAG,
    ],
)

def _apply_features_list_impl(ctx):
    actual = ctx.attr.actual[0]
    actual_default = actual[DefaultInfo]

    # Reconstruct DefaultInfo without `executable` because apply_features_list
    # is a non-executable rule and Bazel rejects a DefaultInfo carrying an
    # executable created by another rule.
    result = [
        DefaultInfo(
            files = actual_default.files,
            default_runfiles = actual_default.default_runfiles,
            data_runfiles = actual_default.data_runfiles,
        ),
    ]
    for provider in [InstrumentedFilesInfo, OutputGroupInfo]:
        if provider in actual:
            result.append(actual[provider])
    return result

apply_features_list = rule(
    implementation = _apply_features_list_impl,
    attrs = {
        "actual": attr.label(
            mandatory = True,
            doc = "Label to actual target to build under the new build configuration.",
            cfg = features_list_transition,
        ),
    } | FEATURES_LIST_TRANSITION_ATTRS,
)

def extract_variant_packaging_info(ctx):
    """Returns CurrentVariantPackagingInfo from `ctx.attr.variant_packaging_info`, or None.

    Args:
      ctx: Rule context with an optional `variant_packaging_info` label attribute.

    Returns:
      A CurrentVariantPackagingInfo provider instance, or None.
    """
    if not ctx.attr.variant_packaging_info:
        return None
    pkg_target = (
        ctx.attr.variant_packaging_info[0] if type(ctx.attr.variant_packaging_info) == "list" else ctx.attr.variant_packaging_info
    )
    if CurrentVariantPackagingInfo in pkg_target:
        return pkg_target[CurrentVariantPackagingInfo]
    return None

CC_KNOWN_PROVIDERS = [
    CcInfo,
    # This provider is generated by cc_binary/cc_test, but there's no way to
    # load it.
    # CcLauncherInfo,
    CcSharedLibraryInfo,
    DebugPackageInfo,
    FuchsiaDebugSymbolInfo,
    FuchsiaPackageResourcesInfo,
    FuchsiaUnstrippedBinariesInfo,
    InstrumentedFilesInfo,
    OutputGroupInfo,
]

def _forward_transitioned_cc_target(ctx, executable):
    actual = ctx.attr.actual[0]
    if executable:
        # Bazel requires an executable rule's `DefaultInfo.executable` to be
        # created by the rule itself, so symlink the inner binary in the outer
        # build configuration's output directory.
        output_name = ctx.attr.output_name or ctx.label.name
        final_executable = ctx.actions.declare_file(output_name)
        ctx.actions.symlink(
            output = final_executable,
            target_file = actual[DefaultInfo].files.to_list()[0],
            is_executable = True,
        )
        default_info = DefaultInfo(
            files = depset([final_executable]),
            runfiles = ctx.runfiles(files = [final_executable]).merge(actual[DefaultInfo].default_runfiles),
            executable = final_executable,
        )
    else:
        actual_default = actual[DefaultInfo]
        default_info = DefaultInfo(
            files = actual_default.files,
            default_runfiles = actual_default.default_runfiles,
            data_runfiles = actual_default.data_runfiles,
        )

    result = [default_info]
    if executable and RunEnvironmentInfo in actual:
        result.append(actual[RunEnvironmentInfo])
    for provider in CC_KNOWN_PROVIDERS:
        if provider in actual:
            result.append(actual[provider])

    if len(result) == 1:
        fail("Could not find any providers in: {}".format(actual.label))

    result.append(TransitionedBinaryInfo(
        binary = actual,
        packaging_info = extract_variant_packaging_info(ctx),
    ))
    return result

def cc_apply_transitive_features_impl(ctx):
    """Implementation of cc_apply_transitive_features.

    Calling rules must include `CC_APPLY_TRANSITIVE_FEATURES_ATTRS` in `attrs`.

    Args:
      ctx: Rule context (with `CC_APPLY_TRANSITIVE_FEATURES_ATTRS`).

    Returns:
      List of providers forwarding target outputs and providers.
    """
    return _forward_transitioned_cc_target(ctx, executable = True)

# Attributes required by `cc_apply_transitive_features_impl()` and
# `cc_shared_library_apply_transitive_features_impl()`.
CC_APPLY_TRANSITIVE_FEATURES_ATTRS = {
    "actual": attr.label(
        mandatory = True,
        doc = "Label to actual target to build under the new build configuration.",
        providers = [[DefaultInfo, CcInfo], [DefaultInfo, CcSharedLibraryInfo]],
        cfg = features_list_transition,
    ),
    "output_name": attr.string(
        doc = "Optional output file name. Defaults to the target name.",
    ),
    "variant_packaging_info": attr.label(
        providers = [CurrentVariantPackagingInfo],
        doc = "Optional CurrentVariantPackagingInfo evaluated in the transitioned configuration.",
        cfg = features_list_transition,
    ),
} | FEATURES_LIST_TRANSITION_ATTRS

cc_apply_transitive_features = rule(
    implementation = cc_apply_transitive_features_impl,
    doc = "Apply a list of feature flag names to a C++ target and its dependencies.",
    executable = True,
    attrs = CC_APPLY_TRANSITIVE_FEATURES_ATTRS,
)

def cc_shared_library_apply_transitive_features_impl(ctx):
    """Implementation of cc_shared_library_apply_transitive_features.

    Calling rules must include `CC_APPLY_TRANSITIVE_FEATURES_ATTRS` in `attrs`.

    Args:
      ctx: Rule context (with `CC_APPLY_TRANSITIVE_FEATURES_ATTRS`).

    Returns:
      List of providers forwarding shared library outputs and providers.
    """
    return _forward_transitioned_cc_target(ctx, executable = False)

cc_shared_library_apply_transitive_features = rule(
    implementation = cc_shared_library_apply_transitive_features_impl,
    doc = "Apply a list of feature flag names to a C++ shared library target and its dependencies.",
    executable = False,
    attrs = CC_APPLY_TRANSITIVE_FEATURES_ATTRS,
)
