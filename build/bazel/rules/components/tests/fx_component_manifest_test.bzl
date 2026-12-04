# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `fx_component_manifest()` and `fx_compiled_manifest()`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//components:providers.bzl",
    "FuchsiaComponentManifestInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load(
    "//build/bazel/rules/components:fx_component.bzl",
    "fx_compiled_manifest",
    "fx_component_manifest",
)

visibility("private")

def _fx_component_manifest_resources_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        FuchsiaComponentManifestInfo in target,
        "Expected FuchsiaComponentManifestInfo on target.",
    )
    asserts.true(
        env,
        FuchsiaPackageResourcesInfo in target,
        "Expected FuchsiaPackageResourcesInfo on fx_component_manifest().",
    )

    manifest_file = target[FuchsiaComponentManifestInfo].compiled_manifest
    resources = target[FuchsiaPackageResourcesInfo].resources
    asserts.equals(env, 1, len(resources))
    asserts.equals(env, ctx.attr.expected_dest, resources[0].dest)
    asserts.equals(env, manifest_file, resources[0].src)

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_fx_component_manifest_resources_test = analysistest.make(
    _fx_component_manifest_resources_test_impl,
    attrs = {
        "expected_dest": attr.string(mandatory = True),
    },
)

def _fx_compiled_manifest_no_package_resources_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        FuchsiaComponentManifestInfo in target,
        "Expected FuchsiaComponentManifestInfo on fx_compiled_manifest().",
    )
    asserts.false(
        env,
        FuchsiaPackageResourcesInfo in target,
        "Did not expect FuchsiaPackageResourcesInfo on fx_compiled_manifest().",
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_fx_compiled_manifest_no_package_resources_test = analysistest.make(
    _fx_compiled_manifest_no_package_resources_test_impl,
)

def fx_component_manifest_test_suite(name, *, manifest, visibility = None):
    """Defines analysis tests for `fx_component_manifest()` and `fx_compiled_manifest()`.

    Args:
      name: Name of the generated `test_suite` target.
      manifest: Manifest file (`.cml`) target to compile in test fixtures.
      visibility: Visibility for the generated `test_suite` target.
    """
    fx_component_manifest(
        name = "default_component_name_manifest",
        testonly = True,
        manifest = manifest,
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _fx_component_manifest_resources_test(
        name = "fx_component_manifest_default_name_resources_test",
        expected_dest = "meta/default_component_name_manifest.cm",
        target_under_test = ":default_component_name_manifest",
        visibility = ["//visibility:private"],
    )

    fx_component_manifest(
        name = "custom_component_name_manifest",
        testonly = True,
        component_name = "custom_component_name",
        manifest = manifest,
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _fx_component_manifest_resources_test(
        name = "fx_component_manifest_custom_name_resources_test",
        expected_dest = "meta/custom_component_name.cm",
        target_under_test = ":custom_component_name_manifest",
        visibility = ["//visibility:private"],
    )

    fx_compiled_manifest(
        name = "compiled_manifest_only",
        testonly = True,
        component_name = "compiled_only",
        manifest = manifest,
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _fx_compiled_manifest_no_package_resources_test(
        name = "fx_compiled_manifest_no_package_resources_test",
        target_under_test = ":compiled_manifest_only",
        visibility = ["//visibility:private"],
    )

    native.test_suite(
        name = name,
        visibility = visibility,
        tests = [
            ":fx_compiled_manifest_no_package_resources_test",
            ":fx_component_manifest_custom_name_resources_test",
            ":fx_component_manifest_default_name_resources_test",
        ],
    )
