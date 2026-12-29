# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for ffx_e2e_package_repository and ffx_e2e_product_bundle."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_rules_common//assembly:providers.bzl", "FuchsiaProductConfigInfo")
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")
load("//build/bazel/rules/host_tests:host_test_data.bzl", "FuchsiaHostTestDataInfo")

visibility("private")

def _fake_fuchsia_package_impl(ctx):
    manifest = ctx.actions.declare_file(ctx.label.name + "_package_manifest.json")
    ctx.actions.write(manifest, "{}")
    return [
        DefaultInfo(files = depset([manifest])),
        FuchsiaPackageInfo(
            fuchsia_cpu = "x64",
            package_manifest = manifest,
            package_name = ctx.label.name,
            far_file = manifest,
            meta_far = manifest,
            files = [manifest],
            build_id_dirs = [],
            packaged_components = [],
            package_resources = [],
        ),
    ]

fake_fuchsia_package = rule(
    implementation = _fake_fuchsia_package_impl,
    provides = [DefaultInfo, FuchsiaPackageInfo],
    doc = "Minimal fake FuchsiaPackageInfo rule for analysis tests.",
)

def _ffx_e2e_package_repository_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    files = target[DefaultInfo].files.to_list()
    asserts.equals(env, 1, len(files), "Expected 1 repository directory output")
    asserts.true(env, files[0].is_directory, "Expected repository output to be a directory")
    asserts.false(
        env,
        FuchsiaHostTestDataInfo in target,
        "ffx_e2e_package_repository must not provide FuchsiaHostTestDataInfo",
    )

    repo_actions = [
        a
        for a in analysistest.target_actions(env)
        if a.mnemonic == "FfxE2ePackageRepo"
    ]
    asserts.equals(env, 1, len(repo_actions), "Expected 1 FfxE2ePackageRepo action")

    return analysistest.end(env)

ffx_e2e_package_repository_test = analysistest.make(
    _ffx_e2e_package_repository_test_impl,
    config_settings = {
        "//command_line_option:platforms": str(Label("//build/bazel/platforms:fuchsia_platform_x64")),
    },
)

def _ffx_e2e_product_bundle_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        FuchsiaProductConfigInfo in target,
        "Expected FuchsiaProductConfigInfo on %s" % target.label,
    )

    return analysistest.end(env)

ffx_e2e_product_bundle_test = analysistest.make(
    _ffx_e2e_product_bundle_test_impl,
    config_settings = {
        "//command_line_option:platforms": str(Label("//build/bazel/platforms:fuchsia_sdk_x64")),
    },
)
