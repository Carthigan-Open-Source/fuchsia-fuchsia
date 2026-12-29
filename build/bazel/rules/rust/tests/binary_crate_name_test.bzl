# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for rustc_binary default crate_name derivation from binary_name."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_rust//rust:rust_common.bzl", "rust_common")
load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")

visibility("private")

_RustcCrateNameInfo = provider(
    doc = "Captures the Rustc action --crate-name flag from a target or its inner transitioned target.",
    fields = {
        "argv_crate_name": "str or None: Value of --crate-name in the Rustc action argv.",
    },
)

def _extract_crate_name_flag(argv):
    for i, arg in enumerate(argv):
        if arg.startswith("--crate-name="):
            return arg[len("--crate-name="):]
        if arg == "--crate-name" and i + 1 < len(argv):
            return argv[i + 1]
    return None

def _rustc_crate_name_aspect_impl(target, ctx):
    rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
    if rustc_actions:
        return [
            _RustcCrateNameInfo(
                argv_crate_name = _extract_crate_name_flag(rustc_actions[0].argv),
            ),
        ]
    actual = getattr(ctx.rule.attr, "actual", None)
    if actual != None:
        deps = actual if type(actual) == "list" else [actual]
        for dep in deps:
            if _RustcCrateNameInfo in dep:
                return [dep[_RustcCrateNameInfo]]
    return []

_rustc_crate_name_aspect = aspect(
    doc = "Collects Rustc --crate-name argv across rustc_binary and transition wrappers.",
    implementation = _rustc_crate_name_aspect_impl,
    attr_aspects = ["actual"],
)

def _binary_crate_name_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        rust_common.crate_info in target,
        "Expected CrateInfo on {}.".format(target.label),
    )
    if rust_common.crate_info in target:
        asserts.equals(
            env,
            ctx.attr.expected_crate_name,
            target[rust_common.crate_info].name,
            "Unexpected CrateInfo.name for {}.".format(target.label),
        )

    asserts.true(
        env,
        _RustcCrateNameInfo in target,
        "Expected _RustcCrateNameInfo on {}.".format(target.label),
    )
    if _RustcCrateNameInfo in target:
        asserts.equals(
            env,
            ctx.attr.expected_crate_name,
            target[_RustcCrateNameInfo].argv_crate_name,
            "Unexpected Rustc --crate-name flag for {}.".format(target.label),
        )

    executable = target[DefaultInfo].files_to_run.executable
    asserts.true(
        env,
        executable != None,
        "Expected executable output on {}.".format(target.label),
    )
    if executable != None:
        asserts.equals(
            env,
            ctx.attr.expected_output_name,
            executable.basename,
            "Unexpected executable output filename for {}.".format(target.label),
        )

    if env.failures:
        # Call fail explicitly so it fails on `bazel build`, which is needed to
        # execute these tests as build-time tests in our GN/Bazel setup today.
        fail("\n".join(env.failures))
    return analysistest.end(env)

_binary_crate_name_test = analysistest.make(
    _binary_crate_name_test_impl,
    extra_target_under_test_aspects = [_rustc_crate_name_aspect],
    attrs = {
        "expected_crate_name": attr.string(mandatory = True),
        "expected_output_name": attr.string(mandatory = True),
    },
)

def binary_crate_name_test_suite(name):
    """Defines fixtures and analysis tests for rustc_binary crate_name defaulting.

    Args:
      name: Name of the generated test_suite target.
    """
    rustc_binary(
        name = "bin_default_from_binary_name",
        testonly = True,
        srcs = ["main.rs"],
        binary_name = "my-custom-bin",
        edition = "2024",
        visibility = ["//visibility:private"],
    )

    rustc_binary(
        name = "bin_explicit_crate_name",
        testonly = True,
        srcs = ["main.rs"],
        binary_name = "ignored-for-crate",
        crate_name = "explicit_crate",
        edition = "2024",
        visibility = ["//visibility:private"],
    )

    rustc_binary(
        name = "bin-default-from-name",
        testonly = True,
        srcs = ["main.rs"],
        edition = "2024",
        visibility = ["//visibility:private"],
    )

    rustc_binary(
        name = "bin_transitioned_binary_name",
        testonly = True,
        srcs = ["main.rs"],
        binary_name = "trans-custom-bin",
        edition = "2024",
        exclude_toolchain_tags = ["asan"],
        visibility = ["//visibility:private"],
    )

    rustc_binary(
        name = "bin-transitioned-default-name",
        testonly = True,
        srcs = ["main.rs"],
        edition = "2024",
        exclude_toolchain_tags = ["asan"],
        visibility = ["//visibility:private"],
    )

    rustc_binary(
        name = "bin_with_unit_tests_binary_name",
        testonly = True,
        srcs = ["main.rs"],
        binary_name = "tested-custom-bin",
        edition = "2024",
        visibility = ["//visibility:private"],
        with_unit_tests = True,
    )

    test_cases = [
        ("bin_default_from_binary_name_test", ":bin_default_from_binary_name", "my_custom_bin", "my-custom-bin"),
        ("bin_explicit_crate_name_test", ":bin_explicit_crate_name", "explicit_crate", "ignored-for-crate"),
        ("bin_default_from_name_test", ":bin-default-from-name", "bin_default_from_name", "bin-default-from-name"),
        ("bin_transitioned_binary_name_test", ":bin_transitioned_binary_name", "trans_custom_bin", "trans-custom-bin"),
        ("bin_transitioned_default_name_test", ":bin-transitioned-default-name", "bin_transitioned_default_name", "bin-transitioned-default-name"),
        ("bin_with_unit_tests_binary_name_bin_test", ":bin_with_unit_tests_binary_name", "tested_custom_bin", "tested-custom-bin"),
        ("bin_with_unit_tests_binary_name_unit_test", ":bin_with_unit_tests_binary_name_test", "tested_custom_bin", "bin_with_unit_tests_binary_name_test"),
    ]

    tests = []
    for test_name, target_under_test, expected_crate_name, expected_output_name in test_cases:
        _binary_crate_name_test(
            name = test_name,
            expected_crate_name = expected_crate_name,
            expected_output_name = expected_output_name,
            target_under_test = target_under_test,
            visibility = ["//visibility:private"],
        )
        tests.append(":" + test_name)

    native.test_suite(
        name = name,
        tests = tests,
        visibility = ["//visibility:private"],
    )
