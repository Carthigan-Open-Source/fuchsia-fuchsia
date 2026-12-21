# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for the Fuchsia fuzzing rules in //build/bazel/rules/fuzzing."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_build_info//:args.bzl", "target_cpu")
load("@fuchsia_rules_common//components:providers.bzl", "FuchsiaComponentInfo")
load("//build/bazel/aspects:assert_no_deps.bzl", "assert_no_deps_aspect")
load(
    "//build/bazel/debug_symbols:aspects.bzl",
    "DebugSymbolManifestInfo",
    "collect_debug_symbols_manifest_aspect",
)
load("//build/bazel/rules/fuzzing:providers.bzl", "FuzzerBinaryInfo")
load("//build/bazel/rules/testing:fx_test.bzl", "FuchsiaTestInfo")

visibility("private")

def _end_or_fail_build(env):
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

def _fuzzer_binary_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    info = target[FuzzerBinaryInfo]
    asserts.equals(env, ctx.attr.expected_binary_name, info.binary_name)
    asserts.equals(env, ctx.attr.expected_is_rust, info.is_rust)
    return _end_or_fail_build(env)

fuzzer_binary_info_test = analysistest.make(
    _fuzzer_binary_info_test_impl,
    doc = "Checks `FuzzerBinaryInfo` of a `cc_fuzzer()` or `rustc_fuzzer()`.",
    attrs = {
        "expected_binary_name": attr.string(
            doc = "Expected binary file name under `test/`.",
            mandatory = True,
        ),
        "expected_is_rust": attr.bool(
            doc = "Expected `is_rust` value.",
            default = False,
        ),
    },
)

def _fuzzer_link_flags_test_impl(ctx):
    env = analysistest.begin(ctx)
    link_actions = [
        a
        for a in analysistest.target_actions(env)
        if a.mnemonic == "CppLink"
    ]
    asserts.true(
        env,
        len(link_actions) > 0,
        "Expected at least one `CppLink` action on fuzzer binary target.",
    )
    all_args = [arg for a in link_actions for arg in a.argv]
    for flag in ctx.attr.expected_link_flags:
        asserts.true(
            env,
            flag in all_args,
            "Expected link flag '{}' in CppLink argv: {}".format(flag, all_args),
        )
    for flag in ctx.attr.unexpected_link_flags:
        asserts.false(
            env,
            flag in all_args,
            "Did not expect link flag '{}' in CppLink argv: {}".format(flag, all_args),
        )
    return _end_or_fail_build(env)

fuzzer_link_flags_test = analysistest.make(
    _fuzzer_link_flags_test_impl,
    doc = "Checks linker flags on the `CppLink` action of a fuzzer binary.",
    attrs = {
        "expected_link_flags": attr.string_list(
            doc = "Exact flags that must appear in `CppLink` argv.",
            default = [],
        ),
        "unexpected_link_flags": attr.string_list(
            doc = "Exact flags that must not appear in `CppLink` argv.",
            default = [],
        ),
    },
)

def _fuzzer_component_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    comp_info = target[FuchsiaComponentInfo]
    asserts.equals(env, ctx.attr.expected_component_name, comp_info.name)
    asserts.true(env, comp_info.is_test, "Fuzzer component must have is_test = True.")
    asserts.false(env, comp_info.is_driver, "Fuzzer component must have is_driver = False.")
    return _end_or_fail_build(env)

fuzzer_component_info_test = analysistest.make(
    _fuzzer_component_info_test_impl,
    doc = "Checks `FuchsiaComponentInfo` of a `fuzzer_component()`.",
    attrs = {
        "expected_component_name": attr.string(
            doc = "Expected component name (without `.cm`).",
            mandatory = True,
        ),
    },
)

def _fuzzer_package_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    test_info = target[FuchsiaTestInfo].packaged_test
    asserts.true(env, test_info != None, "Expected FuchsiaTestInfo.packaged_test to be set.")
    asserts.equals(env, ctx.attr.expected_package_name, test_info.package_name)
    asserts.equals(env, ctx.attr.expected_max_log_severity, test_info.max_log_severity)

    urls = [entry.package_url for entry in test_info.test_components]
    for expected_url in ctx.attr.expected_package_urls:
        asserts.true(
            env,
            expected_url in urls,
            "Expected component URL '{}' in FuchsiaTestInfo.packaged_test.test_components: {}".format(expected_url, urls),
        )

    dests = [dest for _, dest in target[DebugSymbolManifestInfo].dest_paths.to_list()]
    for expected_dest in ctx.attr.expected_binary_dests:
        asserts.true(
            env,
            expected_dest in dests,
            "Expected binary '{}' in fuzzer package dests: {}".format(expected_dest, dests),
        )
    return _end_or_fail_build(env)

fuzzer_package_info_test = analysistest.make(
    _fuzzer_package_info_test_impl,
    doc = "Checks `FuchsiaTestInfo` and packaged binary destinations of a `fuzzer_package()`.",
    extra_target_under_test_aspects = [collect_debug_symbols_manifest_aspect],
    attrs = {
        "expected_binary_dests": attr.string_list(
            doc = "Expected binary destination paths inside the fuzzer package.",
            default = [],
        ),
        "expected_max_log_severity": attr.string(
            doc = "Expected `max_log_severity` on `FuchsiaTestInfo.packaged_test`.",
            default = "ERROR",
        ),
        "expected_package_name": attr.string(
            doc = "Expected Fuchsia package name.",
            mandatory = True,
        ),
        "expected_package_urls": attr.string_list(
            doc = "Expected component URLs in `FuchsiaTestInfo.packaged_test.test_components`.",
            default = [],
        ),
    },
)

def _expected_failure_test_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, ctx.attr.expected_message)
    return _end_or_fail_build(env)

fuzzer_assert_no_deps_failure_test = analysistest.make(
    _expected_failure_test_impl,
    doc = "Verifies that `target_under_test` fails `assert_no_deps_aspect` with `expected_message`.",
    expect_failure = True,
    extra_target_under_test_aspects = [assert_no_deps_aspect],
    attrs = {
        "expected_message": attr.string(
            doc = "Expected substring in the `assert_no_deps` failure message.",
            mandatory = True,
        ),
    },
)

fuzzer_sdk_platform_failure_test = analysistest.make(
    _expected_failure_test_impl,
    doc = "Verifies that `target_under_test` fails analysis when evaluated under the `fuchsia_sdk` platform.",
    expect_failure = True,
    config_settings = {
        "//command_line_option:platforms": str(Label("//build/bazel/platforms:fuchsia_sdk_" + target_cpu)),
    },
    attrs = {
        "expected_message": attr.string(
            doc = "Expected substring in the platform validation failure message.",
            mandatory = True,
        ),
    },
)

def _build_fuzzer_package_impl(ctx):
    return [DefaultInfo(files = ctx.attr.test[DefaultInfo].files)]

build_fuzzer_package = rule(
    doc = "Forwards `DefaultInfo.files` of a `fuzzer_package()` so `build_only_tests` builds it without placing a test target in `filegroup()`.",
    implementation = _build_fuzzer_package_impl,
    attrs = {
        "test": attr.label(
            doc = "The `fuzzer_package()` target to build.",
            providers = [FuchsiaTestInfo],
            mandatory = True,
        ),
    },
)
