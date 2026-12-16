# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Non-SDK Board Input Bundle macro and SDK-to-platform transition bridge."""

load(
    "@fuchsia_rules_common//assembly:board_input_bundle.bzl",
    "BOARD_INPUT_BUNDLE_COMMON_ATTRS",
    "board_input_bundle_common_impl",
)
load(
    "@fuchsia_rules_common//assembly:providers.bzl",
    "FuchsiaBoardInputBundleInfo",
)
load(
    "//build/bazel/platforms:validation.bzl",
    "FUCHSIA_PLATFORM_ONLY_ATTRS",
    "SDK_TO_PLATFORM_TRANSITION_ATTRS",
    "validate_fuchsia_platform_only",
    "validate_fuchsia_sdk_only",
)
load(
    "//build/bazel/platforms/transitions:transitions.bzl",
    "sdk_to_platform_transition",
)

# Board definitions and rule tests only.
visibility([
    "//boards/...",
    "//build/bazel/rules/assembly/tests/...",
    "//vendor/google/boards/...",
])

def _board_input_bundle_impl(ctx):
    # Enforce that non-SDK BIBs are built exclusively in the `fuchsia_platform`
    # configuration so that all transitive `fx_package`, `fx_cc_*`, `rustc_*`,
    # and IDK library dependencies resolve against the platform toolchains and
    # `PLATFORM` API level rather than `@fuchsia_sdk`.
    validate_fuchsia_platform_only(
        ctx,
        "_board_input_bundle",
        sdk_alternative = (
            "Use `board_input_bundle_from_fuchsia_platform()` to consume " +
            "non-SDK board input bundles from an SDK " +
            "`fuchsia_board_configuration` or `fuchsia_board_input_bundle_set`."
        ),
    )

    return board_input_bundle_common_impl(
        ctx,
        assembly_config_binary = ctx.executable._assembly_config,
        repo_name = "fuchsia",
    )

# Never expose `_board_input_bundle` directly: board rules in Bazel evaluate in
# `fuchsia_sdk`, where SDK-only bundles that do not need the platform transition
# use `fuchsia_board_input_bundle` from `@rules_fuchsia`, while bundles
# containing non-SDK targets are always consumed via
# `board_input_bundle_from_fuchsia_platform()`.
_board_input_bundle = rule(
    doc = "Generates a Board Input Bundle containing non-SDK-based packages and drivers in `fuchsia_platform`.",
    implementation = _board_input_bundle_impl,
    provides = [FuchsiaBoardInputBundleInfo],
    attrs = BOARD_INPUT_BUNDLE_COMMON_ATTRS | FUCHSIA_PLATFORM_ONLY_ATTRS | {
        "_assembly_config": attr.label(
            default = "//build/assembly/tools/assembly_config",
            executable = True,
            cfg = "exec",
        ),
    },
)

def _board_input_bundle_from_fuchsia_platform_rule_impl(ctx):
    validate_fuchsia_sdk_only(ctx, "board_input_bundle_from_fuchsia_platform")

    actual = ctx.attr.board_input_bundle[0]
    bib_info = actual[FuchsiaBoardInputBundleInfo]
    return [
        actual[DefaultInfo],
        bib_info,
        OutputGroupInfo(
            build_id_dirs = depset(transitive = bib_info.build_id_dirs),
        ),
    ]

_board_input_bundle_from_fuchsia_platform_rule = rule(
    doc = """Transition bridge exposing a non-SDK `_board_input_bundle` (built in
    `fuchsia_platform`) as a `FuchsiaBoardInputBundleInfo` to SDK board rules
    (evaluated in `fuchsia_sdk`).
    """,
    implementation = _board_input_bundle_from_fuchsia_platform_rule_impl,
    provides = [FuchsiaBoardInputBundleInfo],
    attrs = {
        "board_input_bundle": attr.label(
            doc = "The `_board_input_bundle` target to build in `fuchsia_platform`.",
            mandatory = True,
            providers = [DefaultInfo, FuchsiaBoardInputBundleInfo],
            cfg = sdk_to_platform_transition,
        ),
    } | SDK_TO_PLATFORM_TRANSITION_ATTRS,
)

def _board_input_bundle_from_fuchsia_platform_impl(name, visibility, **kwargs):
    tags = kwargs.pop("tags", None)
    platform_bib_name = name + "_platform"
    _board_input_bundle(
        name = platform_bib_name,
        tags = ["manual"] + (tags if tags != None else []),
        visibility = [Label("//build/bazel/rules/assembly/tests:__pkg__")],
        **kwargs
    )
    _board_input_bundle_from_fuchsia_platform_rule(
        name = name,
        board_input_bundle = ":" + platform_bib_name,
        tags = tags,
        target_compatible_with = kwargs.get("target_compatible_with"),
        testonly = kwargs.get("testonly"),
        visibility = visibility,
    )

board_input_bundle_from_fuchsia_platform = macro(
    doc = """Defines a Board Input Bundle containing non-SDK-based packages and drivers for SDK boards.

    Evaluated in the `fuchsia_sdk` configuration (from `fuchsia_board_configuration()`
    or `fuchsia_board_input_bundle_set()`); transitions internally to
    `fuchsia_platform` so non-SDK `fx_package()` and driver targets share
    compilation outputs with platform Assembly Input Bundles.

    Accepts the attributes of `fuchsia_board_input_bundle()`.
    """,
    implementation = _board_input_bundle_from_fuchsia_platform_impl,
    inherit_attrs = _board_input_bundle,
)
