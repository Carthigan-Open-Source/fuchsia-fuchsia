# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for the Fuchsia driver rules (`cc_driver()`, `rust_driver()`, and `driver_component()`)."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_build_info//:args.bzl", "target_cpu")
load("@fuchsia_rules_common//components:providers.bzl", "FuchsiaComponentInfo")
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")
load("//build/bazel/aspects:assert_no_deps.bzl", "assert_no_deps_aspect")
load(
    "//build/bazel/debug_symbols:aspects.bzl",
    "DebugSymbolManifestInfo",
    "collect_debug_symbols_manifest_aspect",
)
load("//build/bazel/rules/bind:providers.bzl", "DriverDmlBindInfo")
load("//build/bazel/rules/drivers:providers.bzl", "DriverBinaryInfo")
load("//build/bazel/rules/testing:fx_test.bzl", "FuchsiaTestInfo")

visibility("private")

def _end_or_fail_build(env):
    # `analysistest` normally reports failures only when the test is run, so
    # also fail analysis directly if built via `fx build`.
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

def _dml_outputs_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    dml_info = target[DriverDmlBindInfo]
    groups = target[OutputGroupInfo]
    asserts.equals(env, ctx.attr.expected_has_bind, dml_info.bind != None)
    asserts.equals(env, 1, len(groups.cml.to_list()))
    asserts.equals(env, 1 if ctx.attr.expected_has_bind else 0, len(groups.bind.to_list()))
    asserts.equals(env, 1, len(groups.parser_hdrs.to_list()))
    asserts.equals(env, 1, len(groups.parser_srcs.to_list()))
    asserts.equals(env, 1, len(groups.parser_rs.to_list()))
    validation_files = groups._validation.to_list() if hasattr(groups, "_validation") else []
    asserts.equals(env, ctx.attr.expected_has_validation, len(validation_files) > 0)
    return _end_or_fail_build(env)

dml_outputs_info_test = analysistest.make(
    _dml_outputs_info_test_impl,
    doc = "Checks `DriverDmlBindInfo` and `OutputGroupInfo` of a `dml_outputs()` target.",
    attrs = {
        "expected_has_bind": attr.bool(
            doc = "Whether `DriverDmlBindInfo.bind` is expected to be non-None.",
            mandatory = True,
        ),
        "expected_has_validation": attr.bool(
            doc = "Whether the `_validation` output group is expected to be non-empty.",
            default = True,
        ),
    },
)

def _dml_outputs_filegroup_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    basenames = [f.basename for f in target[DefaultInfo].files.to_list()]
    asserts.equals(env, [ctx.attr.expected_basename], basenames)
    return _end_or_fail_build(env)

dml_outputs_filegroup_test = analysistest.make(
    _dml_outputs_filegroup_test_impl,
    doc = "Checks that a `dml_outputs()` output-group `filegroup` exposes the expected single file.",
    attrs = {
        "expected_basename": attr.string(
            doc = "Expected basename of the single file exposed by the `filegroup`.",
            mandatory = True,
        ),
    },
)

def _driver_binary_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    info = target[DriverBinaryInfo]
    asserts.equals(env, ctx.attr.expected_binary_file_name, info.binary_name)
    asserts.equals(env, ctx.attr.expected_is_legacy_dfv1, info.is_legacy_dfv1)
    asserts.equals(env, ctx.attr.expected_is_rust, info.is_rust)
    return _end_or_fail_build(env)

driver_binary_info_test = analysistest.make(
    _driver_binary_info_test_impl,
    doc = "Checks the `DriverBinaryInfo` of a `cc_driver()` or `rust_driver()`.",
    attrs = {
        "expected_binary_file_name": attr.string(
            doc = "Expected `.so` file name of the driver in `driver/`.",
            mandatory = True,
        ),
        "expected_is_legacy_dfv1": attr.bool(
            doc = "Whether the driver is expected to be a legacy DFv1 driver.",
            default = False,
        ),
        "expected_is_rust": attr.bool(
            doc = "Whether the driver is expected to be a Rust driver.",
            default = False,
        ),
    },
)

def _driver_component_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    comp_info = target[FuchsiaComponentInfo]
    asserts.equals(env, ctx.attr.expected_component_name, comp_info.name)
    asserts.true(env, comp_info.is_driver, "Driver component must have is_driver = True.")
    asserts.false(env, comp_info.is_test, "Driver component must have is_test = False.")
    return _end_or_fail_build(env)

driver_component_info_test = analysistest.make(
    _driver_component_info_test_impl,
    doc = "Checks the `FuchsiaComponentInfo` of a `driver_component()`.",
    attrs = {
        "expected_component_name": attr.string(
            doc = "Expected component name (without `.cm`).",
            mandatory = True,
        ),
    },
)

def _driver_package_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    pkg_info = target[FuchsiaPackageInfo]
    asserts.equals(env, ctx.attr.expected_package_name, pkg_info.package_name)
    dests = [r.dest for r in pkg_info.package_resources]
    for expected_dest in ctx.attr.expected_resource_dests:
        asserts.true(
            env,
            expected_dest in dests,
            "Expected resource '{}' in package resources: {}".format(expected_dest, dests),
        )
    for forbidden_dest in ctx.attr.forbidden_resource_dests:
        asserts.false(
            env,
            forbidden_dest in dests,
            "Unexpected resource '{}' in package resources: {}".format(forbidden_dest, dests),
        )
    return _end_or_fail_build(env)

driver_package_info_test = analysistest.make(
    _driver_package_info_test_impl,
    doc = "Checks an `fx_package()` containing a `driver_component()`.",
    attrs = {
        "expected_package_name": attr.string(
            doc = "Expected Fuchsia package name.",
            mandatory = True,
        ),
        "expected_resource_dests": attr.string_list(
            doc = "Expected destination paths inside the package.",
            default = [],
        ),
        "forbidden_resource_dests": attr.string_list(
            doc = "Destination paths that must not appear inside the package.",
            default = [],
        ),
    },
)

def _driver_unittest_package_dests_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    dests = [dest for _, dest in target[DebugSymbolManifestInfo].dest_paths.to_list()]
    for expected_dest in ctx.attr.expected_binary_dests:
        asserts.true(
            env,
            expected_dest in dests,
            "Expected binary '{}' in test package dests: {}".format(expected_dest, dests),
        )
    for forbidden_dest in ctx.attr.forbidden_binary_dests:
        asserts.false(
            env,
            forbidden_dest in dests,
            "Unexpected binary '{}' in test package dests: {}".format(forbidden_dest, dests),
        )
    return _end_or_fail_build(env)

driver_unittest_package_dests_test = analysistest.make(
    _driver_unittest_package_dests_test_impl,
    doc = "Checks the packaged binary destination paths of an `fx_unittest_package()`.",
    extra_target_under_test_aspects = [collect_debug_symbols_manifest_aspect],
    attrs = {
        "expected_binary_dests": attr.string_list(
            doc = "Expected binary destination paths inside the test package.",
            default = [],
        ),
        "forbidden_binary_dests": attr.string_list(
            doc = "Binary destination paths that must not appear inside the test package.",
            default = [],
        ),
    },
)

def _expected_failure_test_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, ctx.attr.expected_message)
    return _end_or_fail_build(env)

driver_assert_no_deps_failure_test = analysistest.make(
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

driver_sdk_platform_failure_test = analysistest.make(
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

def _build_driver_unittest_package_impl(ctx):
    return [DefaultInfo(files = ctx.attr.test[DefaultInfo].files)]

build_driver_unittest_package = rule(
    doc = "Forwards `DefaultInfo.files` of an `fx_unittest_package()` so `build_only_tests` builds it without placing a test target in `filegroup()`.",
    implementation = _build_driver_unittest_package_impl,
    attrs = {
        "test": attr.label(
            doc = "The `fx_unittest_package()` target to build.",
            providers = [FuchsiaTestInfo],
            mandatory = True,
        ),
    },
)
