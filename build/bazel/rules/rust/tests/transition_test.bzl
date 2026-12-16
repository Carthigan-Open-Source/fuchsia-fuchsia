# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for exclude_toolchain_tags transitions across Fuchsia Rust macros."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_rules_common//packages:providers.bzl", "TransitionedBinaryInfo")
load("@rules_cc//cc:cc_library.bzl", "cc_library")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_rust//rust:defs.bzl", "rust_analyzer_aspect", "rust_clippy_aspect")
load("@rules_rust//rust/private:providers.bzl", "RustAnalyzerGroupInfo", "RustAnalyzerInfo")
load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")
load("//build/bazel/rules/rust:rustc_cdylib.bzl", "rustc_cdylib")
load("//build/bazel/rules/rust:rustc_dylib.bzl", "rustc_dylib")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")
load("//build/bazel/rules/rust:rustc_proc_macro.bzl", "rustc_proc_macro")
load("//build/bazel/rules/rust:rustc_test.bzl", "rustc_test")

visibility("private")

def _transition_analysis_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # 1. TransitionedBinaryInfo
    asserts.true(
        env,
        TransitionedBinaryInfo in target,
        "Expected TransitionedBinaryInfo in target.",
    )
    if TransitionedBinaryInfo in target:
        trans_info = target[TransitionedBinaryInfo]
        if trans_info.packaging_info:
            asserts.equals(
                env,
                "lib",
                trans_info.packaging_info.shared_lib_dest,
                "Expected packaging_info.shared_lib_dest to be 'lib'.",
            )
        inner_binary = trans_info.binary
        rustc_actions = [a for a in inner_binary.actions if a.mnemonic == "Rustc"]
        for a in rustc_actions:
            for arg in a.argv:
                asserts.false(
                    env,
                    "sanitizer=address" in arg,
                    "Expected no 'sanitizer=address' in inner Rustc action argv: " + arg,
                )

    # 2. OutputGroupInfo has clippy_checks (forwarded without spawning duplicate Clippy actions on the wrapper)
    has_clippy_checks = OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "clippy_checks")
    asserts.true(env, has_clippy_checks, "Expected clippy_checks in OutputGroupInfo.")
    wrapper_clippy_actions = [a for a in target.actions if a.mnemonic == "Clippy"]
    asserts.equals(
        env,
        0,
        len(wrapper_clippy_actions),
        "Expected wrapper target not to spawn duplicate Clippy actions.",
    )

    # 3. RustAnalyzerInfo or RustAnalyzerGroupInfo in target, emitting outer-label crate spec
    has_rust_analyzer = RustAnalyzerInfo in target or RustAnalyzerGroupInfo in target
    asserts.true(env, has_rust_analyzer, "Expected RustAnalyzerInfo or RustAnalyzerGroupInfo in target.")
    expected_spec_basename = "{}.rust_analyzer_crate_spec.json".format(target.label.name)
    if RustAnalyzerInfo in target:
        spec_basenames = [f.basename for f in target[RustAnalyzerInfo].crate_specs.to_list()]
        asserts.true(
            env,
            expected_spec_basename in spec_basenames,
            "Expected outer crate spec '{}' in {}.".format(expected_spec_basename, spec_basenames),
        )
    elif RustAnalyzerGroupInfo in target:
        spec_basenames = [
            f.basename
            for dep in target[RustAnalyzerGroupInfo].deps
            for f in dep.crate_specs.to_list()
        ]
        asserts.true(
            env,
            expected_spec_basename in spec_basenames,
            "Expected outer crate spec '{}' in {}.".format(expected_spec_basename, spec_basenames),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_transition_analysis_test = analysistest.make(
    _transition_analysis_test_impl,
    config_settings = {
        "//command_line_option:features": ["asan"],
        str(Label("@fuchsia_rules_common//build_flags:enabled_features")): ["asan"],
    },
    extra_target_under_test_aspects = [rust_clippy_aspect, rust_analyzer_aspect],
)

def _no_eager_aspect_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # Normal builds without rust_analyzer_aspect / rust_clippy_aspect must NOT
    # eagerly attach those aspects or emit rust_analyzer_crate_spec.json actions.
    asserts.false(
        env,
        RustAnalyzerInfo in target or RustAnalyzerGroupInfo in target,
        "Did not expect RustAnalyzerInfo/RustAnalyzerGroupInfo without rust_analyzer_aspect.",
    )
    has_clippy_checks = OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "clippy_checks")
    asserts.false(
        env,
        has_clippy_checks,
        "Did not expect clippy_checks without rust_clippy_aspect.",
    )
    ra_outputs = [
        f.basename
        for a in target.actions
        for f in a.outputs.to_list()
        if f.basename.endswith(".rust_analyzer_crate_spec.json")
    ]
    asserts.equals(
        env,
        [],
        ra_outputs,
        "Did not expect rust_analyzer_crate_spec.json actions on normal build.",
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_no_eager_aspect_test = analysistest.make(
    _no_eager_aspect_test_impl,
    config_settings = {
        "//command_line_option:features": ["asan"],
        str(Label("@fuchsia_rules_common//build_flags:enabled_features")): ["asan"],
    },
)

def _cdylib_hdrs_linking_context_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # Verify that _cdylib_with_hdrs re-exports public headers in
    # compilation_context without leaking outer-config linking_context entries
    # (such as static archives from public_deps compiled under ASan) alongside
    # the post-transition cdylib.
    direct_header_basenames = [h.basename for h in target[CcInfo].compilation_context.direct_headers]
    asserts.true(
        env,
        "cdylib.h" in direct_header_basenames,
        "Expected 'cdylib.h' in direct_headers, got {}.".format(direct_header_basenames),
    )
    leaked_static_libs = [
        lib
        for li in target[CcInfo].linking_context.linker_inputs.to_list()
        for lib in li.libraries
        if (lib.static_library and "transition_cdylib_public_cc_dep" in lib.static_library.basename) or
           (lib.pic_static_library and "transition_cdylib_public_cc_dep" in lib.pic_static_library.basename)
    ]
    asserts.equals(
        env,
        [],
        leaked_static_libs,
        "Expected no outer-config static linker inputs leaked from headers/public_deps, got {}.".format(
            leaked_static_libs,
        ),
    )
    cdylib_libs = [
        lib.dynamic_library.basename
        for li in target[CcInfo].linking_context.linker_inputs.to_list()
        for lib in li.libraries
        if lib.dynamic_library and "transition_cdylib_hdrs" in lib.dynamic_library.basename
    ]
    asserts.equals(
        env,
        1,
        len(cdylib_libs),
        "Expected 1 cdylib dynamic library in CcInfo.linking_context, got {}.".format(cdylib_libs),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_cdylib_hdrs_linking_context_test = analysistest.make(
    _cdylib_hdrs_linking_context_test_impl,
    config_settings = {
        "//command_line_option:features": ["asan"],
        str(Label("@fuchsia_rules_common//build_flags:enabled_features")): ["asan"],
    },
)

def transition_test_suite(name):
    """Defines fixtures and analysis tests for exclude_toolchain_tags transitions.

    Args:
      name: Name of the test_suite target.
    """
    tests = []

    rustc_proc_macro(
        name = "transition_proc_macro",
        srcs = ["lib.rs"],
        edition = "2024",
        visibility = ["//visibility:private"],
    )
    _transition_analysis_test(
        name = "transition_proc_macro_analysis_test",
        target_under_test = ":transition_proc_macro",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_proc_macro_analysis_test")

    rustc_binary(
        name = "transition_bin",
        srcs = ["main.rs"],
        edition = "2024",
        exclude_toolchain_tags = ["asan"],
        proc_macro_deps = [":transition_proc_macro"],
        visibility = ["//visibility:private"],
    )
    _transition_analysis_test(
        name = "transition_bin_analysis_test",
        target_under_test = ":transition_bin",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_bin_analysis_test")
    _no_eager_aspect_test(
        name = "transition_bin_no_eager_aspect_test",
        target_under_test = ":transition_bin",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_bin_no_eager_aspect_test")

    rustc_test(
        name = "transition_test_target",
        srcs = ["main.rs"],
        edition = "2024",
        exclude_toolchain_tags = ["asan"],
        visibility = ["//visibility:private"],
    )
    _transition_analysis_test(
        name = "transition_test_target_analysis_test",
        target_under_test = ":transition_test_target",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_test_target_analysis_test")

    rustc_cdylib(
        name = "transition_cdylib_nohdrs",
        srcs = ["lib.rs"],
        edition = "2024",
        exclude_toolchain_tags = ["asan"],
        visibility = ["//visibility:private"],
    )
    _transition_analysis_test(
        name = "transition_cdylib_nohdrs_analysis_test",
        target_under_test = ":transition_cdylib_nohdrs",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_cdylib_nohdrs_analysis_test")

    cc_library(
        name = "transition_cdylib_public_cc_dep",
        srcs = ["dep.cc"],
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "transition_cdylib_hdrs",
        srcs = ["lib.rs"],
        hdrs = ["cdylib.h"],
        edition = "2024",
        exclude_toolchain_tags = ["asan"],
        public_deps = [":transition_cdylib_public_cc_dep"],
        visibility = ["//visibility:private"],
    )
    _transition_analysis_test(
        name = "transition_cdylib_hdrs_analysis_test",
        target_under_test = ":transition_cdylib_hdrs",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_cdylib_hdrs_analysis_test")
    _no_eager_aspect_test(
        name = "transition_cdylib_hdrs_no_eager_aspect_test",
        target_under_test = ":transition_cdylib_hdrs",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_cdylib_hdrs_no_eager_aspect_test")
    _cdylib_hdrs_linking_context_test(
        name = "transition_cdylib_hdrs_linking_context_test",
        target_under_test = ":transition_cdylib_hdrs",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_cdylib_hdrs_linking_context_test")

    rustc_dylib(
        name = "transition_dylib",
        srcs = ["lib.rs"],
        edition = "2024",
        exclude_toolchain_tags = ["asan"],
        visibility = ["//visibility:private"],
    )
    _transition_analysis_test(
        name = "transition_dylib_analysis_test",
        target_under_test = ":transition_dylib",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_dylib_analysis_test")
    _no_eager_aspect_test(
        name = "transition_dylib_no_eager_aspect_test",
        target_under_test = ":transition_dylib",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_dylib_no_eager_aspect_test")

    rustc_library(
        name = "transition_lib",
        srcs = ["lib.rs"],
        edition = "2024",
        with_unit_tests = True,
        exclude_toolchain_tags = ["asan"],
        visibility = ["//visibility:private"],
    )
    _transition_analysis_test(
        name = "transition_lib_analysis_test",
        target_under_test = ":transition_lib_test",
        visibility = ["//visibility:private"],
    )
    tests.append(":transition_lib_analysis_test")

    native.test_suite(
        name = name,
        tests = tests,
        visibility = ["//visibility:private"],
    )
