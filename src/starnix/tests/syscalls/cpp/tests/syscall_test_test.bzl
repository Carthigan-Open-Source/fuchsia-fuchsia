# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for syscall_test()."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//components:providers.bzl",
    "FuchsiaComponentInfo",
)

visibility("private")

_NOT_RISCV64 = select({
    "@platforms//cpu:riscv64": ["@platforms//:incompatible"],
    "//conditions:default": [],
})

def _syscall_test_component_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(env, FuchsiaComponentInfo in target)
    comp_info = target[FuchsiaComponentInfo]
    asserts.equals(env, ctx.attr.expected_component_name, comp_info.name)
    asserts.true(env, comp_info.is_test)
    asserts.equals(env, "/core/testing/starnix-tests", comp_info.test_realm)

    dests = [r.dest for r in comp_info.resources]
    for expected_dest in ctx.attr.expected_resource_dests:
        asserts.true(
            env,
            expected_dest in dests,
            "Expected '{}' in resources {}".format(expected_dest, dests),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_syscall_test_component_test = analysistest.make(
    _syscall_test_component_test_impl,
    attrs = {
        "expected_component_name": attr.string(mandatory = True),
        "expected_resource_dests": attr.string_list(mandatory = True),
    },
)

def _config_component_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(env, FuchsiaComponentInfo in target)
    comp_info = target[FuchsiaComponentInfo]
    asserts.equals(env, ctx.attr.expected_component_name, comp_info.name)
    asserts.false(env, comp_info.is_test)

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_config_component_test = analysistest.make(
    _config_component_test_impl,
    attrs = {
        "expected_component_name": attr.string(mandatory = True),
    },
)

def _syscall_test_suite_impl(name, visibility, **kwargs):
    _syscall_test_component_test(
        name = name + "_starnix_test",
        expected_component_name = "sample_test",
        expected_resource_dests = [
            "data/tests/starnix_sample_test_bin",
            "data/tests/expectations/sample_test/expectations.json5",
            "data/helper_child",
        ],
        target_under_test = ":sample_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    _config_component_test(
        name = name + "_config_component_test",
        expected_component_name = "sample_test_config",
        target_under_test = ":sample_test_config",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    _syscall_test_component_test(
        name = name + "_machina_test",
        expected_component_name = "linux_sample_test",
        expected_resource_dests = [
            "data/tests/starnix_linux_sample_test_sample_test_bin",
            "data/tests/expectations/linux_sample_test/expectations.json5",
        ],
        target_under_test = ":linux_sample_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    native.test_suite(
        name = name,
        tests = [
            ":" + name + "_config_component_test",
            ":" + name + "_machina_test",
            ":" + name + "_starnix_test",
        ],
        visibility = visibility,
        **kwargs
    )

syscall_test_suite = macro(
    doc = "Defines analysis tests for syscall_test().",
    implementation = _syscall_test_suite_impl,
    inherit_attrs = native.test_suite,
    attrs = {
        "tests": None,
    },
)
