# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `generate_package_licenses_spdx` aspect."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")
load("@rules_license//rules:license.bzl", "license")
load(
    "//build/bazel/aspects:package_licenses_spdx.bzl",
    "generate_package_licenses_spdx",
)

visibility("private")

def _fake_package_impl(_ctx):
    return [
        FuchsiaPackageInfo(
            package_name = "fake_pkg",
        ),
    ]

_fake_package = rule(
    implementation = _fake_package_impl,
    attrs = {
        "deps": attr.label_list(),
    },
)

def _fake_package_without_name_impl(_ctx):
    return [FuchsiaPackageInfo()]

_fake_package_without_name = rule(
    implementation = _fake_package_without_name_impl,
    attrs = {
        "deps": attr.label_list(),
    },
)

def _fake_non_package_impl(_ctx):
    return []

_fake_non_package = rule(
    implementation = _fake_non_package_impl,
    attrs = {
        "deps": attr.label_list(),
    },
)

def _package_produces_spdx_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    output_groups = target[OutputGroupInfo]
    spdx_files = output_groups.fuchsia_package_licenses_spdx.to_list()
    collection_files = output_groups.fuchsia_package_licenses_collection.to_list()

    asserts.equals(env, 1, len(spdx_files))
    asserts.equals(env, 1, len(collection_files))
    asserts.true(
        env,
        spdx_files[0].basename.endswith(".package_licenses.spdx.json"),
        "Expected SPDX output basename ending in .package_licenses.spdx.json, got %s" % spdx_files[0].basename,
    )
    asserts.true(
        env,
        collection_files[0].basename.endswith(".package_licenses_collection.json"),
        "Expected collection output basename ending in .package_licenses_collection.json, got %s" % collection_files[0].basename,
    )

    spdx_actions = [
        a
        for a in target.actions
        if a.mnemonic == "FuchsiaPackageLicensesSpdxGen"
    ]
    asserts.equals(env, 1, len(spdx_actions))
    if spdx_actions:
        expected_root_flag = "--root_package_name=%s" % ctx.attr.expected_package_name
        asserts.true(
            env,
            expected_root_flag in spdx_actions[0].argv,
            "Expected %s in %s" % (expected_root_flag, spdx_actions[0].argv),
        )
        input_basenames = [f.basename for f in spdx_actions[0].inputs.to_list()]
        asserts.true(
            env,
            ctx.attr.expected_license_basename in input_basenames,
            "Expected transitive license file %s in action inputs %s" % (
                ctx.attr.expected_license_basename,
                input_basenames,
            ),
        )

    return analysistest.end(env)

_package_produces_spdx_test = analysistest.make(
    _package_produces_spdx_test_impl,
    extra_target_under_test_aspects = [generate_package_licenses_spdx],
    attrs = {
        "expected_license_basename": attr.string(mandatory = True),
        "expected_package_name": attr.string(mandatory = True),
    },
)

def _non_package_ignored_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    output_groups = target[OutputGroupInfo]
    asserts.false(
        env,
        hasattr(output_groups, "fuchsia_package_licenses_spdx"),
        "Non-package target should not define fuchsia_package_licenses_spdx output group.",
    )
    asserts.false(
        env,
        hasattr(output_groups, "fuchsia_package_licenses_collection"),
        "Non-package target should not define fuchsia_package_licenses_collection output group.",
    )

    spdx_actions = [
        a
        for a in target.actions
        if a.mnemonic == "FuchsiaPackageLicensesSpdxGen"
    ]
    asserts.equals(env, 0, len(spdx_actions))

    return analysistest.end(env)

_non_package_ignored_test = analysistest.make(
    _non_package_ignored_test_impl,
    extra_target_under_test_aspects = [generate_package_licenses_spdx],
)

def package_licenses_spdx_test_suite(name):
    """Defines analysis tests for `generate_package_licenses_spdx`.

    Args:
        name: Name of the test suite.
    """
    license(
        name = "test_dep_license",
        license_text = "testdata/test_license.txt",
        package_name = "test_dep",
        visibility = ["//visibility:private"],
    )
    _fake_non_package(
        name = "test_licensed_dep",
        applicable_licenses = [":test_dep_license"],
        tags = ["manual"],
    )
    _fake_package(
        name = "test_fake_package",
        deps = [":test_licensed_dep"],
        tags = ["manual"],
    )
    _fake_package_without_name(
        name = "test_fake_package_without_name",
        deps = [":test_licensed_dep"],
        tags = ["manual"],
    )

    _package_produces_spdx_test(
        name = "package_licenses_spdx_generates_outputs_test",
        expected_license_basename = "test_license.txt",
        expected_package_name = "fake_pkg",
        target_under_test = ":test_fake_package",
    )
    _package_produces_spdx_test(
        name = "package_licenses_spdx_falls_back_to_target_name_test",
        expected_license_basename = "test_license.txt",
        expected_package_name = "test_fake_package_without_name",
        target_under_test = ":test_fake_package_without_name",
    )
    _non_package_ignored_test(
        name = "package_licenses_spdx_ignores_non_package_test",
        target_under_test = ":test_licensed_dep",
    )

    native.test_suite(
        name = name,
        visibility = ["//visibility:private"],
        tests = [
            ":package_licenses_spdx_falls_back_to_target_name_test",
            ":package_licenses_spdx_generates_outputs_test",
            ":package_licenses_spdx_ignores_non_package_test",
        ],
    )
