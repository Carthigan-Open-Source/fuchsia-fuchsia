# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for linux_resource transitions."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")
load("//src/starnix/containers:linux_resource.bzl", "linux_resource")

visibility("private")

_NOT_RISCV64 = select({
    "@platforms//cpu:riscv64": ["@platforms//:incompatible"],
    "//conditions:default": [],
})

_TransitionedRustcActionsInfo = provider(
    doc = "Captures Rustc action argvs from the transitioned linux_resource src.",
    fields = ["argvs"],
)

def _transitioned_rustc_actions_aspect_impl(_target, ctx):
    if ctx.rule.kind != "linux_resource":
        return [_TransitionedRustcActionsInfo(argvs = [])]
    src = ctx.rule.attr.src[0] if type(ctx.rule.attr.src) == "list" else ctx.rule.attr.src
    return [
        _TransitionedRustcActionsInfo(
            argvs = [a.argv for a in src.actions if a.mnemonic == "Rustc"],
        ),
    ]

_transitioned_rustc_actions_aspect = aspect(
    implementation = _transitioned_rustc_actions_aspect_impl,
    provides = [_TransitionedRustcActionsInfo],
)

def _clears_extra_rustc_flags_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    argvs = target[_TransitionedRustcActionsInfo].argvs
    asserts.equals(env, 1, len(argvs))
    flat_argv = [arg for argv in argvs for arg in argv]
    asserts.false(env, any(["-lzircon" in arg for arg in flat_argv]))
    asserts.false(env, any(["-Cinstrument-coverage" in arg for arg in flat_argv]))
    asserts.false(env, any(["llvm_profile_counter_bias.ld" in arg for arg in flat_argv]))
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_clears_extra_rustc_flags_test = analysistest.make(
    _clears_extra_rustc_flags_test_impl,
    config_settings = {
        str(Label("@rules_rust//rust/settings:extra_rustc_flags")): [
            "-Cinstrument-coverage",
            "-Clink-arg=-lzircon",
            "-Clink-arg=build/config/profile/llvm_profile_counter_bias.ld",
        ],
    },
    extra_target_under_test_aspects = [_transitioned_rustc_actions_aspect],
)

def _strips_binary_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    asserts.true(env, FuchsiaDebugSymbolInfo in target)
    asserts.true(env, FuchsiaPackageResourcesInfo in target)
    resources = target[FuchsiaPackageResourcesInfo].resources
    asserts.equals(env, 1, len(resources))
    asserts.equals(env, "data/tests/hello", resources[0].dest)
    asserts.true(env, resources[0].src.basename.endswith("_stripped"))
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_strips_binary_test = analysistest.make(_strips_binary_test_impl)

def _linux_resource_test_suite_impl(name, visibility, srcs, **kwargs):
    rustc_binary(
        name = name + "_rust_bin",
        testonly = True,
        srcs = srcs,
        edition = "2024",
        tags = ["manual"],
        target_compatible_with = _NOT_RISCV64,
    )

    linux_resource(
        name = name + "_resource",
        testonly = True,
        src = ":" + name + "_rust_bin",
        dest = "data/tests/hello",
        tags = ["manual"],
        target_compatible_with = _NOT_RISCV64,
    )

    _clears_extra_rustc_flags_test(
        name = name + "_clears_extra_rustc_flags_test",
        target_under_test = ":" + name + "_resource",
        target_compatible_with = _NOT_RISCV64,
    )

    _strips_binary_test(
        name = name + "_strips_binary_test",
        target_under_test = ":" + name + "_resource",
        target_compatible_with = _NOT_RISCV64,
    )

    native.test_suite(
        name = name,
        tests = [
            ":" + name + "_clears_extra_rustc_flags_test",
            ":" + name + "_strips_binary_test",
        ],
        visibility = visibility,
        **kwargs
    )

linux_resource_test_suite = macro(
    doc = "Defines analysis tests for linux_resource().",
    implementation = _linux_resource_test_suite_impl,
    inherit_attrs = native.test_suite,
    attrs = {
        "srcs": attr.label_list(
            doc = "Source files for the test Rust binary.",
            allow_files = [".rs"],
            mandatory = True,
        ),
        "tests": None,
    },
)
