# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `power_config()`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageInfo",
    "FuchsiaPackageResourcesInfo",
)

visibility("private")

def _end_or_fail_build(env):
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

def _power_config_resource_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    files = target[DefaultInfo].files.to_list()
    asserts.equals(env, 1, len(files))
    asserts.equals(env, ctx.attr.expected_src_basename, files[0].basename)

    resources = target[FuchsiaPackageResourcesInfo].resources
    asserts.equals(env, 1, len(resources))
    asserts.equals(env, ctx.attr.expected_dest, resources[0].dest)
    asserts.equals(env, files[0], resources[0].src)
    return _end_or_fail_build(env)

power_config_resource_info_test = analysistest.make(
    _power_config_resource_info_test_impl,
    doc = "Checks `DefaultInfo` and `FuchsiaPackageResourcesInfo` of a `power_config()` target.",
    attrs = {
        "expected_dest": attr.string(
            doc = "Expected package destination path (`data/{output_name}`).",
            mandatory = True,
        ),
        "expected_src_basename": attr.string(
            doc = "Expected basename of the compiled FIDL output file.",
            mandatory = True,
        ),
    },
)

def _power_config_package_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    dests = [r.dest for r in target[FuchsiaPackageInfo].package_resources]
    for expected_dest in ctx.attr.expected_resource_dests:
        asserts.true(
            env,
            expected_dest in dests,
            "Expected '{}' in package resources: {}".format(expected_dest, dests),
        )
    return _end_or_fail_build(env)

power_config_package_info_test = analysistest.make(
    _power_config_package_info_test_impl,
    doc = "Checks that an `fx_package()` includes `power_config()` resources at `data/{output_name}`.",
    attrs = {
        "expected_resource_dests": attr.string_list(
            doc = "Expected resource destination paths inside the package.",
            mandatory = True,
        ),
    },
)
