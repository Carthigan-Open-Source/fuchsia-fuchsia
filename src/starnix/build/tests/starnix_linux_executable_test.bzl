# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for starnix_linux_executable()."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)

visibility("private")

def _packaged_executable_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    asserts.true(env, FuchsiaDebugSymbolInfo in target)
    asserts.true(env, FuchsiaPackageResourcesInfo in target)
    resources = target[FuchsiaPackageResourcesInfo].resources
    asserts.equals(env, [ctx.attr.expected_dest], [r.dest for r in resources])
    asserts.true(env, all([r.src.basename.endswith("_stripped") for r in resources]))
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_packaged_executable_test = analysistest.make(
    _packaged_executable_test_impl,
    attrs = {
        "expected_dest": attr.string(mandatory = True),
    },
)

def _starnix_linux_executable_test_suite_impl(name, visibility, **kwargs):
    default_output_name_test = name + "_default_output_name_test"
    _packaged_executable_test(
        name = default_output_name_test,
        expected_dest = "data/tests/hello_linux",
        target_under_test = ":hello_linux",
    )

    custom_output_name_test = name + "_custom_output_name_test"
    _packaged_executable_test(
        name = custom_output_name_test,
        expected_dest = "data/tests/hello_linux_custom",
        target_under_test = ":hello_linux_renamed",
    )

    native.test_suite(
        name = name,
        tests = [
            ":" + custom_output_name_test,
            ":" + default_output_name_test,
        ],
        visibility = visibility,
        **kwargs
    )

starnix_linux_executable_test_suite = macro(
    doc = "Defines analysis tests for starnix_linux_executable().",
    implementation = _starnix_linux_executable_test_suite_impl,
    inherit_attrs = native.test_suite,
    attrs = {
        "tests": None,
    },
)
