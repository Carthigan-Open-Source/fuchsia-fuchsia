# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis and build helpers for `board_input_bundle_from_fuchsia_platform()` tests."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_build_info//:args.bzl", "target_cpu")
load(
    "@fuchsia_rules_common//assembly:providers.bzl",
    "FuchsiaBoardInputBundleInfo",
)
load(
    "//build/bazel/platforms:validation.bzl",
    "SDK_TO_PLATFORM_TRANSITION_ATTRS",
    "validate_fuchsia_sdk_only",
)

visibility("private")

def _end_or_fail_build(env):
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

def _board_input_bundle_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    bib_info = target[FuchsiaBoardInputBundleInfo]
    asserts.true(
        env,
        bib_info.directory.endswith("/" + ctx.attr.expected_dir_name),
        "Expected BIB directory ending with '/{}', got '{}'.".format(
            ctx.attr.expected_dir_name,
            bib_info.directory,
        ),
    )
    asserts.true(
        env,
        "build_id_dirs" in target[OutputGroupInfo],
        "Expected `build_id_dirs` output group on target.",
    )
    return _end_or_fail_build(env)

board_input_bundle_info_test = analysistest.make(
    _board_input_bundle_info_test_impl,
    doc = "Checks `FuchsiaBoardInputBundleInfo` and `OutputGroupInfo.build_id_dirs` on `_board_input_bundle()`.",
    attrs = {
        "expected_dir_name": attr.string(
            doc = "Expected trailing directory name of the generated BIB.",
            mandatory = True,
        ),
    },
)

board_input_bundle_from_platform_info_test = analysistest.make(
    _board_input_bundle_info_test_impl,
    doc = "Checks `board_input_bundle_from_fuchsia_platform()` evaluated under `fuchsia_sdk`.",
    config_settings = {
        "//command_line_option:platforms": str(Label("//build/bazel/platforms:fuchsia_sdk_" + target_cpu)),
    },
    attrs = {
        "expected_dir_name": attr.string(
            doc = "Expected trailing directory name of the transitioned BIB.",
            mandatory = True,
        ),
    },
)

def _expected_failure_test_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, ctx.attr.expected_message)
    return _end_or_fail_build(env)

bib_sdk_platform_failure_test = analysistest.make(
    _expected_failure_test_impl,
    doc = "Verifies expected analysis failures when evaluated under `fuchsia_sdk`.",
    expect_failure = True,
    config_settings = {
        "//command_line_option:platforms": str(Label("//build/bazel/platforms:fuchsia_sdk_" + target_cpu)),
    },
    attrs = {
        "expected_message": attr.string(
            doc = "Expected substring in the failure message.",
            mandatory = True,
        ),
    },
)

def _sdk_only_dummy_impl(ctx):
    validate_fuchsia_sdk_only(
        ctx,
        "sdk_only_dummy",
        platform_alternative = "Use the platform target instead.",
    )
    return [DefaultInfo()]

sdk_only_dummy = rule(
    doc = "Test-only rule exercising `validate_fuchsia_sdk_only()` without an outgoing transition.",
    implementation = _sdk_only_dummy_impl,
    attrs = SDK_TO_PLATFORM_TRANSITION_ATTRS,
)

def _platform_to_sdk_transition_impl(settings, _attr):
    current_platforms = settings["//command_line_option:platforms"]
    if len(current_platforms) != 1:
        fail("Found multiple platforms configured: %s" % current_platforms)
    platform = str(current_platforms[0])
    return {"//command_line_option:platforms": [platform.replace("_platform_", "_sdk_", 1)]}

_platform_to_sdk_transition = transition(
    implementation = _platform_to_sdk_transition_impl,
    inputs = ["//command_line_option:platforms"],
    outputs = ["//command_line_option:platforms"],
)

def _build_in_fuchsia_sdk_impl(ctx):
    return [
        DefaultInfo(
            files = depset(
                transitive = [dep[DefaultInfo].files for dep in ctx.attr.deps],
            ),
        ),
    ]

build_in_fuchsia_sdk = rule(
    doc = "Test-only bridge that evaluates `deps` in `fuchsia_sdk` when built from `fuchsia_platform`.",
    implementation = _build_in_fuchsia_sdk_impl,
    attrs = {
        "deps": attr.label_list(
            doc = "`fuchsia_sdk` targets to build.",
            mandatory = True,
            cfg = _platform_to_sdk_transition,
        ),
    },
)
