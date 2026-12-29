# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for AIDL Bazel rules and macros."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("//build/bazel/rules/aidl:providers.bzl", "AidlGenInfo", "AidlLibraryInfo")

visibility("private")

def _aidl_library_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    info = target[AidlLibraryInfo]
    asserts.equals(env, ctx.attr.expected_name, info.name)
    asserts.equals(env, ctx.attr.expected_bases, info.bases)
    asserts.equals(env, ctx.attr.expected_include_bases, info.include_bases)
    asserts.equals(
        env,
        ctx.attr.expected_stability if ctx.attr.expected_stability else None,
        info.stability,
    )
    asserts.equals(env, ctx.attr.expected_structured, info.structured)
    asserts.equals(
        env,
        ctx.attr.expected_version if ctx.attr.expected_version else None,
        info.version,
    )
    asserts.equals(
        env,
        sorted([f.short_path for f in ctx.files.expected_transitive_files]),
        sorted([f.short_path for f in info.transitive_aidl_files.to_list()]),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

aidl_library_info_test = analysistest.make(
    _aidl_library_info_test_impl,
    doc = "Verifies the `AidlLibraryInfo` provider on an `aidl()` target.",
    attrs = {
        "expected_name": attr.string(mandatory = True),
        "expected_bases": attr.string_list(mandatory = True),
        "expected_include_bases": attr.string_list(default = []),
        "expected_stability": attr.string(default = ""),
        "expected_structured": attr.bool(default = True),
        "expected_version": attr.string(default = ""),
        "expected_transitive_files": attr.label_list(allow_files = [".aidl"], mandatory = True),
    },
)

def _has_flag_pair(argv, flag, value):
    """Returns True if `flag` immediately precedes `value` in `argv`."""
    return any([argv[i] == flag and argv[i + 1] == value for i in range(len(argv) - 1)])

def _aidl_gen_action_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    gen_info = target[AidlGenInfo]
    actual_outputs = sorted([f.short_path for f in target[DefaultInfo].files.to_list()])
    asserts.equals(
        env,
        sorted(ctx.attr.expected_output_short_paths),
        actual_outputs,
    )

    actions = [a for a in analysistest.target_actions(env) if a.mnemonic == "AidlGen"]
    asserts.equals(env, 1, len(actions))
    action = actions[0]
    argv = action.argv

    for expected_flag in ctx.attr.expected_aidl_gen_flags:
        asserts.true(
            env,
            _has_flag_pair(argv, "--args", expected_flag),
            "Expected adjacent `[\"--args\", %r]` in AidlGen argv: %s" % (expected_flag, argv),
        )

    for forbidden_flag in ctx.attr.forbidden_aidl_gen_flags:
        asserts.true(
            env,
            forbidden_flag not in argv,
            "Did not expect `%s` in AidlGen argv: %s" % (forbidden_flag, argv),
        )

    if ctx.attr.expected_version:
        asserts.true(
            env,
            _has_flag_pair(argv, "--version", ctx.attr.expected_version),
            "Expected adjacent `[\"--version\", %r]` in AidlGen argv: %s" % (ctx.attr.expected_version, argv),
        )
    else:
        asserts.true(
            env,
            "--version" not in argv,
            "Did not expect `--version` in AidlGen argv: %s" % argv,
        )

    for expected_base in ctx.attr.expected_bases:
        asserts.true(
            env,
            _has_flag_pair(argv, "--base", expected_base),
            "Expected adjacent `[\"--base\", %r]` in AidlGen argv: %s" % (expected_base, argv),
        )

    for expected_include_base in ctx.attr.expected_include_bases:
        asserts.true(
            env,
            _has_flag_pair(argv, "--include-base", expected_include_base),
            "Expected adjacent `[\"--include-base\", %r]` in AidlGen argv: %s" % (expected_include_base, argv),
        )
        asserts.false(
            env,
            _has_flag_pair(argv, "--base", expected_include_base),
            "Did not expect `[\"--base\", %r]` for include base in AidlGen argv: %s" % (expected_include_base, argv),
        )

    if ctx.attr.expect_deps_flag:
        asserts.true(
            env,
            "--deps" in argv,
            "Expected `--deps` in AidlGen argv: %s" % argv,
        )
    else:
        asserts.true(
            env,
            "--deps" not in argv,
            "Did not expect `--deps` in AidlGen argv: %s" % argv,
        )

    if ctx.attr.expected_input_short_paths:
        actual_inputs = [f.short_path for f in action.inputs.to_list()]
        for expected_input in ctx.attr.expected_input_short_paths:
            asserts.true(
                env,
                expected_input in actual_inputs,
                "Expected `%s` in AidlGen inputs: %s" % (expected_input, actual_inputs),
            )

    if not gen_info.aidl_package_file:
        fail("Expected `aidl_package_file` in AidlGenInfo.")

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

aidl_gen_action_test = analysistest.make(
    _aidl_gen_action_test_impl,
    doc = "Verifies `AidlGen` action arguments, inputs, and declared outputs on `*_aidl` targets.",
    attrs = {
        "expected_output_short_paths": attr.string_list(mandatory = True),
        "expected_aidl_gen_flags": attr.string_list(default = []),
        "forbidden_aidl_gen_flags": attr.string_list(default = []),
        "expected_version": attr.string(default = ""),
        "expected_bases": attr.string_list(default = []),
        "expected_include_bases": attr.string_list(default = []),
        "expected_input_short_paths": attr.string_list(default = []),
        "expect_deps_flag": attr.bool(default = False),
    },
)

def _aidl_cc_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    defines = target[CcInfo].compilation_context.defines.to_list()
    for d in ctx.attr.expected_defines:
        asserts.true(
            env,
            d in defines,
            "Expected define `%s` in %s" % (d, defines),
        )
    for d in ctx.attr.forbidden_defines:
        asserts.true(
            env,
            d not in defines,
            "Did not expect define `%s` in %s" % (d, defines),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

aidl_cc_info_test = analysistest.make(
    _aidl_cc_info_test_impl,
    doc = "Verifies `CcInfo` defines on `aidl_cpp()` and `aidl_ndk()` targets.",
    attrs = {
        "expected_defines": attr.string_list(default = []),
        "forbidden_defines": attr.string_list(default = []),
    },
)

def _aidl_rust_glue_action_test_impl(ctx):
    env = analysistest.begin(ctx)
    actions = [a for a in analysistest.target_actions(env) if a.mnemonic == "AidlRustGlue"]
    asserts.equals(env, 1, len(actions))

    argv = actions[0].argv
    asserts.true(
        env,
        any([arg.endswith("/aidl_rust_glue_args") and arg.startswith("@") for arg in argv]),
        "Expected `@.../aidl_rust_glue_args` in AidlRustGlue argv: %s" % argv,
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

aidl_rust_glue_action_test = analysistest.make(
    _aidl_rust_glue_action_test_impl,
    doc = "Verifies the `AidlRustGlue` action created by `aidl_rust()`.",
)

def _aidl_rust_extra_deps_test_impl(ctx):
    env = analysistest.begin(ctx)
    rustc_actions = [a for a in analysistest.target_actions(env) if a.mnemonic == "Rustc"]
    asserts.true(
        env,
        len(rustc_actions) >= 1,
        "Expected at least one `Rustc` action on target under test.",
    )
    all_inputs = [
        f.basename
        for action in rustc_actions
        for f in action.inputs.to_list()
    ]
    for expected_substr in ctx.attr.expected_input_substrings:
        asserts.true(
            env,
            any([expected_substr in name for name in all_inputs]),
            "Expected input matching `%s` in Rustc action inputs: %s" % (expected_substr, all_inputs),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

aidl_rust_extra_deps_test = analysistest.make(
    _aidl_rust_extra_deps_test_impl,
    doc = "Verifies that `extra_rust_deps` are wired into the generated `rustc_library`.",
    attrs = {
        "expected_input_substrings": attr.string_list(mandatory = True),
    },
)
