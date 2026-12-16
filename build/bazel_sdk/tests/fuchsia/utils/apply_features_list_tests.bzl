# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for apply_features_list()."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@bazel_skylib//rules:write_file.bzl", "write_file")
load("@rules_fuchsia//common:transition_utils.bzl", "apply_features_list")

def _apply_features_list_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    files = [f.basename for f in target[DefaultInfo].files.to_list()]
    asserts.equals(
        env,
        [ctx.attr.expected_basename],
        files,
        "Expected apply_features_list() to forward DefaultInfo.files.",
    )
    asserts.equals(
        env,
        None,
        target[DefaultInfo].files_to_run.executable,
        "Expected non-executable apply_features_list() not to forward an executable.",
    )
    default_runfiles = [f.basename for f in target[DefaultInfo].default_runfiles.files.to_list()]
    asserts.equals(
        env,
        ctx.attr.expected_default_runfiles,
        default_runfiles,
        "Expected apply_features_list() to forward DefaultInfo.default_runfiles.",
    )
    data_runfiles = [f.basename for f in target[DefaultInfo].data_runfiles.files.to_list()]
    asserts.equals(
        env,
        [ctx.attr.expected_basename],
        data_runfiles,
        "Expected apply_features_list() to forward DefaultInfo.data_runfiles.",
    )
    return analysistest.end(env)

_apply_features_list_test = analysistest.make(
    _apply_features_list_test_impl,
    attrs = {
        "expected_basename": attr.string(mandatory = True),
        "expected_default_runfiles": attr.string_list(default = []),
    },
)

_ProbeFeaturesInfo = provider(
    doc = "Captures ctx.features recorded by a transitioned _custom_feature_probe target.",
    fields = ["features"],
)

def _probe_features_aspect_impl(target, ctx):
    if ctx.rule.kind == "_custom_feature_probe":
        contents = [a.content for a in target.actions if a.mnemonic == "FileWrite"]
        if contents:
            return [_ProbeFeaturesInfo(features = json.decode(contents[0])["features"])]
    actual = getattr(ctx.rule.attr, "actual", None)
    if type(actual) == "list" and actual and _ProbeFeaturesInfo in actual[0]:
        return [actual[0][_ProbeFeaturesInfo]]
    return []

_probe_features_aspect = aspect(
    implementation = _probe_features_aspect_impl,
    attr_aspects = ["actual"],
)

def _custom_feature_probe_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.output_name)
    ctx.actions.write(
        output = out,
        content = json.encode({"features": ctx.features}),
    )
    return [
        DefaultInfo(files = depset([out])),
        OutputGroupInfo(probe_group = depset([out])),
        coverage_common.instrumented_files_info(
            ctx,
            extensions = ["bazel"],
            source_attributes = ["srcs"],
        ),
    ]

_custom_feature_probe = rule(
    doc = "Fixture rule emitting OutputGroupInfo, InstrumentedFilesInfo, and transitioned ctx.features.",
    implementation = _custom_feature_probe_impl,
    attrs = {
        "output_name": attr.string(mandatory = True),
        "srcs": attr.label_list(allow_files = True, default = []),
    },
)

def _apply_features_list_providers_and_transition_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "probe_group"),
        "Expected apply_features_list() to forward OutputGroupInfo.probe_group.",
    )
    if OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "probe_group"):
        probe_files = [f.basename for f in target[OutputGroupInfo].probe_group.to_list()]
        asserts.equals(
            env,
            ["apply_features_list_probe.txt"],
            probe_files,
            "Expected probe_group output file in forwarded OutputGroupInfo.",
        )

    asserts.true(
        env,
        InstrumentedFilesInfo in target,
        "Expected apply_features_list() to forward InstrumentedFilesInfo.",
    )
    if InstrumentedFilesInfo in target:
        instrumented = [f.basename for f in target[InstrumentedFilesInfo].instrumented_files.to_list()]
        asserts.equals(
            env,
            ["BUILD.bazel"],
            instrumented,
            "Expected InstrumentedFilesInfo.instrumented_files to be forwarded from actual.",
        )

    asserts.true(
        env,
        _ProbeFeaturesInfo in target,
        "Expected aspect to capture transitioned ctx.features from actual.",
    )
    if _ProbeFeaturesInfo in target:
        actual_features = target[_ProbeFeaturesInfo].features
        asserts.true(
            env,
            "custom_added" in actual_features,
            "Expected features_list_transition to add 'custom_added', got {}.".format(actual_features),
        )
        asserts.false(
            env,
            "custom_preexisting" in actual_features,
            "Expected features_list_transition to disable 'custom_preexisting', got {}.".format(actual_features),
        )

    return analysistest.end(env)

_apply_features_list_providers_and_transition_test = analysistest.make(
    _apply_features_list_providers_and_transition_test_impl,
    config_settings = {
        "//command_line_option:collect_code_coverage": True,
        "//command_line_option:features": ["custom_preexisting"],
    },
    extra_target_under_test_aspects = [_probe_features_aspect],
)

def apply_features_list_test_suite(name, **kwargs):
    """Defines fixtures and analysis tests for apply_features_list().

    Args:
        name: The name of the test suite.
        **kwargs: Additional arguments forwarded to native.test_suite().
    """
    write_file(
        name = "apply_features_list_sample",
        out = "apply_features_list_sample.txt",
        content = ["ok"],
        visibility = ["//visibility:private"],
    )

    apply_features_list(
        name = "apply_features_list_target",
        actual = ":apply_features_list_sample",
        feature_names = ["-ubsan"],
        visibility = ["//visibility:private"],
    )

    _apply_features_list_test(
        name = "apply_features_list_forwards_default_info_test",
        target_under_test = ":apply_features_list_target",
        expected_basename = "apply_features_list_sample.txt",
        expected_default_runfiles = [],
    )

    write_file(
        name = "apply_features_list_executable_sample",
        out = "apply_features_list_executable_sample.sh",
        content = ["#!/bin/sh", "exit 0"],
        is_executable = True,
        visibility = ["//visibility:private"],
    )

    apply_features_list(
        name = "apply_features_list_executable_target",
        actual = ":apply_features_list_executable_sample",
        feature_names = ["-ubsan"],
        visibility = ["//visibility:private"],
    )

    _apply_features_list_test(
        name = "apply_features_list_executable_actual_test",
        target_under_test = ":apply_features_list_executable_target",
        expected_basename = "apply_features_list_executable_sample.sh",
        expected_default_runfiles = ["apply_features_list_executable_sample.sh"],
    )

    _custom_feature_probe(
        name = "apply_features_list_probe_sample",
        output_name = "apply_features_list_probe.txt",
        srcs = ["BUILD.bazel"],
        visibility = ["//visibility:private"],
    )

    apply_features_list(
        name = "apply_features_list_probe_target",
        actual = ":apply_features_list_probe_sample",
        feature_names = ["-custom_preexisting", "custom_added"],
        visibility = ["//visibility:private"],
    )

    _apply_features_list_providers_and_transition_test(
        name = "apply_features_list_providers_and_transition_test",
        target_under_test = ":apply_features_list_probe_target",
    )

    native.test_suite(
        name = name,
        tests = [
            ":apply_features_list_forwards_default_info_test",
            ":apply_features_list_executable_actual_test",
            ":apply_features_list_providers_and_transition_test",
        ],
        **kwargs
    )
