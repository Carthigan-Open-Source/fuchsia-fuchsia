# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rules and macro helpers for applying transitive features and variant transitions to Rust targets."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "FEATURES_LIST_TRANSITION_ATTRS",
    "extract_variant_packaging_info",
    "features_list_transition",
)
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
    "FuchsiaUnstrippedBinariesInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "CurrentVariantPackagingInfo",
    "FuchsiaPackageResourcesInfo",
    "TransitionedBinaryInfo",
)
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:debug_package_info.bzl", "DebugPackageInfo")
load("@rules_rust//rust:rust_common.bzl", "BuildInfo", "rust_common")

visibility([
    "//build/bazel/rules/rust/...",
    "//build/vx/...",
])

_RUST_KNOWN_PROVIDERS = [
    CcInfo,
    DebugPackageInfo,
    FuchsiaDebugSymbolInfo,
    FuchsiaPackageResourcesInfo,
    FuchsiaUnstrippedBinariesInfo,
    InstrumentedFilesInfo,
    OutputGroupInfo,
    BuildInfo,
    rust_common.crate_info,
    rust_common.test_crate_info,
    rust_common.dep_info,
    rust_common.crate_group_info,
]

def _forward_transitioned_rust_target(ctx, executable):
    actual = ctx.attr.actual[0]
    if executable:
        actual_files = actual[DefaultInfo].files.to_list()
        if not actual_files:
            fail("No files found in actual target: %s" % actual.label)

        output_name = ctx.attr.output_name or ctx.label.name
        final_executable = ctx.actions.declare_file(output_name)
        ctx.actions.symlink(
            output = final_executable,
            target_file = actual_files[0],
            is_executable = True,
        )
        default_info = DefaultInfo(
            files = depset([final_executable]),
            runfiles = ctx.runfiles(files = [final_executable]).merge(actual[DefaultInfo].default_runfiles),
            executable = final_executable,
        )
    else:
        default_info = DefaultInfo(
            files = actual[DefaultInfo].files,
            runfiles = actual[DefaultInfo].default_runfiles,
        )

    result = [default_info]
    if executable and RunEnvironmentInfo in actual:
        result.append(actual[RunEnvironmentInfo])
    for provider in _RUST_KNOWN_PROVIDERS:
        if provider in actual:
            result.append(actual[provider])

    result.append(TransitionedBinaryInfo(
        binary = actual,
        packaging_info = extract_variant_packaging_info(ctx),
    ))
    return result

def _rust_binary_apply_transitive_features_impl(ctx):
    return _forward_transitioned_rust_target(ctx, executable = True)

def _rust_shared_library_apply_transitive_features_impl(ctx):
    return _forward_transitioned_rust_target(ctx, executable = False)

_RUST_APPLY_TRANSITIVE_FEATURES_ATTRS = {
    "actual": attr.label(
        mandatory = True,
        providers = [rust_common.dep_info],
        cfg = features_list_transition,
        doc = "Label to the actual Rust target built under the transitioned configuration.",
    ),
    "output_name": attr.string(
        doc = "Optional output file name. Defaults to the target name.",
    ),
    "variant_packaging_info": attr.label(
        providers = [CurrentVariantPackagingInfo],
        cfg = features_list_transition,
        doc = "Optional CurrentVariantPackagingInfo evaluated in the transitioned configuration.",
    ),
} | FEATURES_LIST_TRANSITION_ATTRS

# Declare each wrapper's concrete Rust crate provider (`CrateInfo` for binary,
# test, dylib, and proc-macro; `TestCrateInfo` + `CcInfo` for cdylib) so
# `@rules_rust`'s `rust_clippy_aspect` attaches cleanly without requiring
# `DepInfo` in `required_providers` or eager aspects on `actual`.
rust_binary_apply_transitive_features = rule(
    implementation = _rust_binary_apply_transitive_features_impl,
    doc = "Apply transitive features and toolchain variant transitions to a Rust executable binary.",
    executable = True,
    attrs = _RUST_APPLY_TRANSITIVE_FEATURES_ATTRS,
    provides = [rust_common.crate_info, rust_common.dep_info],
)

_rust_test_apply_transitive_features_test = rule(
    implementation = _rust_binary_apply_transitive_features_impl,
    doc = "Apply transitive features and toolchain variant transitions to a Rust test executable binary.",
    test = True,
    attrs = _RUST_APPLY_TRANSITIVE_FEATURES_ATTRS,
    provides = [rust_common.crate_info, rust_common.dep_info],
)

rust_test_apply_transitive_features = _rust_test_apply_transitive_features_test

rust_shared_library_apply_transitive_features = rule(
    implementation = _rust_shared_library_apply_transitive_features_impl,
    doc = "Apply transitive features and toolchain variant transitions to a Rust dylib or proc-macro library.",
    executable = False,
    attrs = _RUST_APPLY_TRANSITIVE_FEATURES_ATTRS,
    provides = [rust_common.crate_info, rust_common.dep_info],
)

rust_cdylib_apply_transitive_features = rule(
    implementation = _rust_shared_library_apply_transitive_features_impl,
    doc = "Apply transitive features and toolchain variant transitions to a Rust cdylib shared library.",
    executable = False,
    attrs = _RUST_APPLY_TRANSITIVE_FEATURES_ATTRS,
    provides = [CcInfo, rust_common.test_crate_info, rust_common.dep_info],
)

def add_manual_tag(tags):
    """Returns a copy of `tags` with `"manual"` appended if not already present.

    Args:
      tags: Optional list of existing tag strings, or None.

    Returns:
      A new list containing all elements of `tags` plus `"manual"`.
    """
    inner_tags = list(tags or [])
    if "manual" not in inner_tags:
        inner_tags.append("manual")
    return inner_tags

def wrap_rust_target_with_transition(
        *,
        kind,
        name,
        actual,
        feature_names = [],
        exclude_toolchain_tags = [],
        output_name = None,
        include_packaging_info = True,
        kwargs = {},
        tags = None,
        visibility = None):
    """Instantiates the matching Rust transition wrapper rule for `kind`.

    Args:
        kind: One of `"binary"`, `"test"`, `"shared_library"`, or `"cdylib"`.
        name: Public target name of the transition wrapper.
        actual: Label string pointing to the inner `.actual` Rust target.
        feature_names: Transitive feature flags to apply.
        exclude_toolchain_tags: Resolved toolchain variant tags to exclude.
        output_name: Optional output file name for executable/test wrappers.
        include_packaging_info: Whether to evaluate `current_variant_packaging_info`
            in the transitioned configuration (True for packaged binaries/shlibs,
            False for proc-macros).
        kwargs: Original macro kwargs used to forward metadata (`args`,
            `flaky`, `local`, `shard_count`, `size`, `timeout`,
            `target_compatible_with`, `testonly`).
        tags: Outer target tags.
        visibility: Outer target visibility.
    """
    common_kwargs = {
        "name": name,
        "actual": actual,
        "feature_names": feature_names,
        "exclude_toolchain_tags": exclude_toolchain_tags,
        "tags": tags,
        "target_compatible_with": kwargs.get("target_compatible_with"),
        "visibility": visibility,
    }
    if include_packaging_info:
        common_kwargs["variant_packaging_info"] = Label("//build/bazel/rules/packages:current_variant_packaging_info")

    if kind == "binary":
        rust_binary_apply_transitive_features(
            output_name = output_name,
            args = kwargs.get("args"),
            testonly = kwargs.get("testonly"),
            **common_kwargs
        )
    elif kind == "test":
        rust_test_apply_transitive_features(
            output_name = output_name,
            args = kwargs.get("args"),
            flaky = kwargs.get("flaky"),
            local = kwargs.get("local"),
            shard_count = kwargs.get("shard_count"),
            size = kwargs.get("size"),
            testonly = True,
            timeout = kwargs.get("timeout"),
            **common_kwargs
        )
    elif kind == "shared_library":
        rust_shared_library_apply_transitive_features(
            testonly = kwargs.get("testonly"),
            **common_kwargs
        )
    elif kind == "cdylib":
        rust_cdylib_apply_transitive_features(
            testonly = kwargs.get("testonly"),
            **common_kwargs
        )
    else:
        fail("Unsupported Rust transition wrapper kind: %r" % kind)
