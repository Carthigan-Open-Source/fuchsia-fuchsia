# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for rust_syscall_test()."""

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

def _rust_syscall_test_component_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(env, FuchsiaComponentInfo in target)
    comp_info = target[FuchsiaComponentInfo]
    asserts.equals(env, ctx.attr.expected_component_name, comp_info.name)
    asserts.true(env, comp_info.is_test)
    asserts.equals(env, "/core/testing/starnix-tests", comp_info.test_realm)

    dests = [r.dest for r in comp_info.resources]
    asserts.true(
        env,
        ctx.attr.expected_resource_dest in dests,
        "Expected '{}' in resources {}".format(ctx.attr.expected_resource_dest, dests),
    )
    asserts.true(
        env,
        ctx.attr.expected_expectations_dest in dests,
        "Expected '{}' in resources {}".format(ctx.attr.expected_expectations_dest, dests),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_rust_syscall_test_component_test = analysistest.make(
    _rust_syscall_test_component_test_impl,
    attrs = {
        "expected_component_name": attr.string(mandatory = True),
        "expected_expectations_dest": attr.string(mandatory = True),
        "expected_resource_dest": attr.string(mandatory = True),
    },
)

def _rust_syscall_test_suite_impl(name, visibility, **kwargs):
    _rust_syscall_test_component_test(
        name = name + "_starnix_test",
        expected_component_name = "sample_test",
        expected_expectations_dest = "data/tests/expectations/sample_test/expectations.json5",
        expected_resource_dest = "data/tests/starnix_rust_sample_test_bin",
        target_under_test = ":sample_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    _rust_syscall_test_component_test(
        name = name + "_machina_test",
        expected_component_name = "linux_sample_test",
        expected_expectations_dest = "data/tests/expectations/linux_sample_test/expectations.json5",
        expected_resource_dest = "data/tests/starnix_rust_linux_sample_test_sample_test_bin",
        target_under_test = ":linux_sample_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    native.test_suite(
        name = name,
        tests = [
            ":" + name + "_machina_test",
            ":" + name + "_starnix_test",
        ],
        visibility = visibility,
        **kwargs
    )

rust_syscall_test_suite = macro(
    doc = "Defines analysis tests for rust_syscall_test().",
    implementation = _rust_syscall_test_suite_impl,
    inherit_attrs = native.test_suite,
    attrs = {
        "tests": None,
    },
)
