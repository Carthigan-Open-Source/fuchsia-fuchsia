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
        for sub in ctx.attr.expected_flag_substrings:
            asserts.true(
                env,
                any([sub in flag for flag in argv]),
                "Expected substring %r in CppCompile argv: %s" % (sub, argv),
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
            "expected_flag_substrings": attr.string_list(
                default = [],
                doc = "Substrings expected to appear in at least one flag in every CppCompile action.",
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
# features that the corresponding GN variant enables by default (leaf features
# only - "lsan" and "instrumented" are derived dynamically by feature_flag()),
# and checks the flags of its CppCompile actions.
hwasan_variant_compile_test = _make_variant_test(["hwasan", "ubsan"])

asan_variant_compile_test = _make_variant_test(["asan", "ubsan"])

asan_fuzzer_variant_compile_test = _make_variant_test(["asan", "fuzzer"])

ubsan_variant_compile_test = _make_variant_test(["ubsan"])

no_variant_compile_test = _make_variant_test([])

def _link_inputs_test_impl(ctx):
    env = analysistest.begin(ctx)

    link_actions = [
        a
        for a in analysistest.target_actions(env)
        if a.mnemonic in ("CppLink", "Rustc")
    ]
    asserts.true(
        env,
        len(link_actions) > 0,
        "Expected at least one CppLink or Rustc action, got none.",
    )
    input_basenames = [
        f.basename
        for a in link_actions
        for f in a.inputs.to_list()
    ]
    all_argv = [
        arg
        for a in link_actions
        for arg in a.argv
    ]
    for substr in ctx.attr.expected_input_substrings:
        asserts.true(
            env,
            any([substr in b for b in input_basenames]),
            "Expected link input matching %r in %s" % (substr, input_basenames),
        )
    if ctx.attr.expected_input_substrings:
        # sanitizer_default_options.c defines __<san>_default_options with no
        # direct callers, so alwayslink (--whole-archive) is load-bearing.
        asserts.true(
            env,
            any(["whole-archive" in arg for arg in all_argv]),
            "Expected whole-archive flag in link argv for alwayslink sanitizer options: %s" % all_argv,
        )
    for substr in ctx.attr.unexpected_input_substrings:
        asserts.false(
            env,
            any([substr in b for b in input_basenames]),
            "Unexpected link input matching %r in %s" % (substr, input_basenames),
        )

    return analysistest.end(env)

def _make_link_inputs_test(enabled_features):
    return analysistest.make(
        _link_inputs_test_impl,
        attrs = {
            "expected_input_substrings": attr.string_list(
                doc = "Substrings expected in link action input basenames.",
            ),
            "unexpected_input_substrings": attr.string_list(
                doc = "Substrings that must not appear in link action input basenames.",
            ),
        },
        config_settings = {
            "//command_line_option:platforms": _TEST_PLATFORM,
            _ENABLED_FEATURES_FLAG: enabled_features,
        },
    )

asan_variant_link_test = _make_link_inputs_test(["asan", "ubsan"])

hwasan_variant_link_test = _make_link_inputs_test(["hwasan", "ubsan"])

tsan_variant_link_test = _make_link_inputs_test(["tsan"])

ubsan_variant_link_test = _make_link_inputs_test(["ubsan"])

no_variant_link_test = _make_link_inputs_test([])
