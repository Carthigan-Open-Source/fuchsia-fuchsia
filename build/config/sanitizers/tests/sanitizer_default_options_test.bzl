# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for sanitizer_default_options() in variant builds."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")

visibility("private")

# Flagless platform so that the Fuchsia platform `flags` do not override the
# `enabled_features` value set by each test below.
_TEST_PLATFORM = str(Label("//build/config/sanitizers/tests:flagless_fuchsia_arm64_platform"))
_ENABLED_FEATURES_FLAG = str(Label("@fuchsia_rules_common//build_flags:enabled_features"))

def _compile_test_impl(ctx):
    # Reaching this point means `target_under_test` was analyzed successfully.
    # Before https://fxbug.dev/584335219 was fixed, the C++ toolchain features
    # enabled by sanitizer variants implied the "clang_sanitizer" feature
    # disabled by sanitizer_default_options(), which failed analysis.
    env = analysistest.begin(ctx)

    compile_argvs = [
        a.argv
        for a in analysistest.target_actions(env)
        if a.mnemonic == "CppCompile"
    ]
    if ctx.attr.expect_compile:
        asserts.true(
            env,
            len(compile_argvs) > 0,
            "Expected at least one CppCompile action, got none.",
        )
    else:
        asserts.equals(
            env,
            0,
            len(compile_argvs),
            "Expected no CppCompile actions, got: %s" % compile_argvs,
        )

    for argv in compile_argvs:
        for flag in ctx.attr.expected_flags:
            asserts.true(
                env,
                flag in argv,
                "Expected %r in CppCompile argv: %s" % (flag, argv),
            )
        for flag in ctx.attr.unexpected_flags:
            asserts.false(
                env,
                flag in argv,
                "Unexpected %r in CppCompile argv: %s" % (flag, argv),
            )

    return analysistest.end(env)

def _make_variant_test(enabled_features):
    return analysistest.make(
        _compile_test_impl,
        attrs = {
            "expect_compile": attr.bool(
                default = True,
                doc = "Whether the target is expected to compile any source.",
            ),
            "expected_flags": attr.string_list(
                doc = "Flags expected in every CppCompile action.",
            ),
            "unexpected_flags": attr.string_list(
                doc = "Flags that must not appear in any CppCompile action.",
            ),
        },
        config_settings = {
            "//command_line_option:platforms": _TEST_PLATFORM,
            _ENABLED_FEATURES_FLAG: enabled_features,
        },
    )

# Each rule below analyzes `target_under_test` with the C++ toolchain
# features that the corresponding GN variant enables by default, and checks
# the flags of its CppCompile actions.
hwasan_variant_compile_test = _make_variant_test(["hwasan", "lsan", "ubsan", "instrumented"])

asan_variant_compile_test = _make_variant_test(["asan", "lsan", "ubsan", "instrumented"])

ubsan_variant_compile_test = _make_variant_test(["ubsan", "instrumented"])

no_variant_compile_test = _make_variant_test([])
