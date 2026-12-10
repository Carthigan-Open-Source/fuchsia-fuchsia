# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for starnix_linux_test_component() and fx_test timeout."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//components:providers.bzl",
    "FuchsiaComponentInfo",
)
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
)
load("//build/bazel/rules/testing:fx_test.bzl", "FuchsiaTestInfo")

visibility("private")

def _starnix_linux_test_component_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(env, FuchsiaComponentInfo in target)
    asserts.true(env, FuchsiaDebugSymbolInfo in target)

    info = target[FuchsiaComponentInfo]
    asserts.true(env, info.is_test)
    asserts.equals(env, ctx.attr.expected_component_name, info.name)
    asserts.equals(env, ctx.attr.expected_test_realm, info.test_realm)

    resources_by_dest = {r.dest: r.src for r in info.resources}
    binary_src = resources_by_dest.get(ctx.attr.expected_resource_dest)
    asserts.true(
        env,
        binary_src != None,
        "Expected {} in {}".format(
            ctx.attr.expected_resource_dest,
            sorted(resources_by_dest.keys()),
        ),
    )
    if binary_src != None:
        asserts.true(
            env,
            binary_src.basename.endswith("_stripped"),
            "Expected stripped binary for {}, got {}".format(
                ctx.attr.expected_resource_dest,
                binary_src.basename,
            ),
        )

    if ctx.attr.expected_expectations_dest:
        asserts.true(
            env,
            ctx.attr.expected_expectations_dest in resources_by_dest,
            "Expected {} in {}".format(
                ctx.attr.expected_expectations_dest,
                sorted(resources_by_dest.keys()),
            ),
        )
    else:
        expectations_dests = [
            dest
            for dest in resources_by_dest
            if dest.startswith("data/tests/expectations/")
        ]
        asserts.equals(env, [], expectations_dests)

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_starnix_linux_test_component_test = analysistest.make(
    _starnix_linux_test_component_test_impl,
    attrs = {
        "expected_component_name": attr.string(mandatory = True),
        "expected_test_realm": attr.string(mandatory = True),
        "expected_resource_dest": attr.string(mandatory = True),
        "expected_expectations_dest": attr.string(default = ""),
    },
)

def _fx_test_resolution_timeout_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    asserts.true(env, FuchsiaTestInfo in target)
    packaged_test = target[FuchsiaTestInfo].packaged_test
    asserts.true(env, packaged_test != None)
    if packaged_test != None:
        asserts.equals(
            env,
            ctx.attr.expected_timeout_secs,
            packaged_test.package_resolution_timeout_secs,
        )
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_fx_test_resolution_timeout_test = analysistest.make(
    _fx_test_resolution_timeout_test_impl,
    attrs = {
        "expected_timeout_secs": attr.int(mandatory = True),
    },
)

_NOT_RISCV64 = select({
    "@platforms//cpu:riscv64": ["@platforms//:incompatible"],
    "//conditions:default": [],
})

def _starnix_linux_test_component_test_suite_impl(name, visibility, **kwargs):
    _starnix_linux_test_component_test(
        name = name + "_cpp_linux_test_component_test",
        expected_component_name = "cpp_linux_test",
        expected_resource_dest = "data/tests/cpp_linux_test",
        expected_test_realm = "/core/testing/starnix-tests",
        target_under_test = ":cpp_linux_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    _starnix_linux_test_component_test(
        name = name + "_rust_linux_test_component_test",
        expected_component_name = "rust_custom_component",
        expected_expectations_dest = "data/tests/expectations/rust_custom_component/expectations.json5",
        expected_resource_dest = "data/tests/rust_custom_bin",
        expected_test_realm = "/core/testing/starnix-tests",
        target_under_test = ":rust_linux_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    _starnix_linux_test_component_test(
        name = name + "_bench_test_component_test",
        expected_component_name = "bench_test",
        expected_resource_dest = "data/tests/bench_test",
        expected_test_realm = "/core/testing/starnix-tests",
        target_under_test = ":bench_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    _starnix_linux_test_component_test(
        name = name + "_machina_test_component_test",
        expected_component_name = "machina_test",
        expected_expectations_dest = "data/tests/expectations/machina_test/expectations.json5",
        expected_resource_dest = "data/tests/machina_test",
        expected_test_realm = "/core/testing/starnix-tests",
        target_under_test = ":machina_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    _starnix_linux_test_component_test(
        name = name + "_system_realm_test_component_test",
        expected_component_name = "system_realm_test",
        expected_resource_dest = "data/tests/cpp_linux_test",
        expected_test_realm = "/core/testing/system-tests",
        target_under_test = ":system_realm_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    _fx_test_resolution_timeout_test(
        name = name + "_fx_test_resolution_timeout_test",
        expected_timeout_secs = 660,
        target_under_test = ":starnix_linux_test_pkg_test",
        target_compatible_with = ["@platforms//os:fuchsia"] + _NOT_RISCV64,
    )

    native.test_suite(
        name = name,
        tests = [
            ":" + name + "_bench_test_component_test",
            ":" + name + "_cpp_linux_test_component_test",
            ":" + name + "_fx_test_resolution_timeout_test",
            ":" + name + "_machina_test_component_test",
            ":" + name + "_rust_linux_test_component_test",
            ":" + name + "_system_realm_test_component_test",
        ],
        visibility = visibility,
        **kwargs
    )

starnix_linux_test_component_test_suite = macro(
    doc = "Defines analysis tests for starnix_linux_test_component() and fx_test().",
    implementation = _starnix_linux_test_component_test_suite_impl,
    inherit_attrs = native.test_suite,
    attrs = {
        "tests": None,
    },
)
