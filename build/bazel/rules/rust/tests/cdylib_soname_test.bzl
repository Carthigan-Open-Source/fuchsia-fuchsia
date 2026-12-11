# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for default DT_SONAME emission on rustc_cdylib targets."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@bazel_skylib//rules:write_file.bzl", "write_file")
load("//build/bazel/rules/rust:rustc_cdylib.bzl", "rustc_cdylib")

visibility("private")

_RustcArgvInfo = provider(
    doc = "Captures Rustc action argv from a rustc_cdylib target or its inner shared_library/actual target.",
    fields = {"argv": "List[str]: argv of the Rustc action."},
)

def _rustc_argv_aspect_impl(target, ctx):
    rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
    if rustc_actions:
        return [_RustcArgvInfo(argv = rustc_actions[0].argv)]
    for attr_name in ("shared_library", "actual"):
        dep = getattr(ctx.rule.attr, attr_name, None)
        if dep == None:
            continue
        deps = dep if type(dep) == "list" else [dep]
        for d in deps:
            if _RustcArgvInfo in d:
                return [d[_RustcArgvInfo]]
    return []

_rustc_argv_aspect = aspect(
    doc = "Collects Rustc action argv across _cdylib_with_hdrs and transition wrappers.",
    implementation = _rustc_argv_aspect_impl,
    attr_aspects = ["shared_library", "actual"],
)

def _cdylib_soname_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        _RustcArgvInfo in target,
        "Expected _RustcArgvInfo on {}.".format(target.label),
    )
    argv = target[_RustcArgvInfo].argv if _RustcArgvInfo in target else []
    expected_flag = "-Clink-arg=-Wl,-soname={}".format(ctx.attr.expected_soname)

    asserts.true(
        env,
        expected_flag in argv,
        "Expected '{}' in Rustc argv for {}: {}".format(expected_flag, target.label, argv),
    )
    if ctx.attr.expected_override_flag:
        asserts.true(
            env,
            ctx.attr.expected_override_flag in argv,
            "Expected override flag '{}' in Rustc argv for {}: {}".format(
                ctx.attr.expected_override_flag,
                target.label,
                argv,
            ),
        )
        if expected_flag in argv and ctx.attr.expected_override_flag in argv:
            default_idx = argv.index(expected_flag)
            override_idx = argv.index(ctx.attr.expected_override_flag)
            asserts.true(
                env,
                default_idx < override_idx,
                "Expected default soname '{}' (index {}) before override '{}' (index {}).".format(
                    expected_flag,
                    default_idx,
                    ctx.attr.expected_override_flag,
                    override_idx,
                ),
            )

    if env.failures:
        # Call fail explicitly so it fails on `bazel build`, which is needed to
        # execute these tests as build-time tests in our GN/Bazel setup today.
        fail("\n".join(env.failures))
    return analysistest.end(env)

_cdylib_soname_test = analysistest.make(
    _cdylib_soname_test_impl,
    extra_target_under_test_aspects = [_rustc_argv_aspect],
    attrs = {
        "expected_override_flag": attr.string(default = ""),
        "expected_soname": attr.string(mandatory = True),
    },
)

def cdylib_soname_test_suite(name):
    """Defines fixtures and analysis tests for rustc_cdylib DT_SONAME flags.

    Args:
      name: Name of the generated test_suite target.
    """
    write_file(
        name = "cdylib_soname_test_header",
        out = "cdylib_soname_test.h",
        content = ["// Test header for rustc_cdylib soname."],
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib_default_soname",
        srcs = ["lib.rs"],
        edition = "2024",
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib_custom_output_name_soname",
        srcs = ["lib.rs"],
        edition = "2024",
        output_name = "custom_cdylib_out",
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib_hdrs_soname",
        srcs = ["lib.rs"],
        hdrs = [":cdylib_soname_test_header"],
        edition = "2024",
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib_override_soname",
        srcs = ["lib.rs"],
        edition = "2024",
        rustc_flags = [
            "-Aunused-crate-dependencies",
            "-Clink-arg=-Wl,-soname=liboverride_soname.so",
        ],
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib-explicit-crate-name",
        srcs = ["lib.rs"],
        crate_name = "explicit_cdylib_crate",
        edition = "2024",
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib_transitioned_soname",
        srcs = ["lib.rs"],
        disable_instrumentation = True,
        edition = "2024",
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    _cdylib_soname_test(
        name = "cdylib_default_soname_test",
        expected_soname = "libcdylib_default_soname.so",
        target_under_test = ":cdylib_default_soname",
        visibility = ["//visibility:private"],
    )

    _cdylib_soname_test(
        name = "cdylib_custom_output_name_soname_test",
        expected_soname = "libcustom_cdylib_out.so",
        target_under_test = ":cdylib_custom_output_name_soname",
        visibility = ["//visibility:private"],
    )

    _cdylib_soname_test(
        name = "cdylib_explicit_crate_name_soname_test",
        expected_soname = "libexplicit_cdylib_crate.so",
        target_under_test = ":cdylib-explicit-crate-name",
        visibility = ["//visibility:private"],
    )

    _cdylib_soname_test(
        name = "cdylib_hdrs_soname_test",
        expected_soname = "libcdylib_hdrs_soname.so",
        target_under_test = ":cdylib_hdrs_soname",
        visibility = ["//visibility:private"],
    )

    _cdylib_soname_test(
        name = "cdylib_override_soname_test",
        expected_override_flag = "-Clink-arg=-Wl,-soname=liboverride_soname.so",
        expected_soname = "libcdylib_override_soname.so",
        target_under_test = ":cdylib_override_soname",
        visibility = ["//visibility:private"],
    )

    _cdylib_soname_test(
        name = "cdylib_transitioned_soname_test",
        expected_soname = "libcdylib_transitioned_soname.so",
        target_under_test = ":cdylib_transitioned_soname",
        visibility = ["//visibility:private"],
    )

    native.test_suite(
        name = name,
        tests = [
            ":cdylib_custom_output_name_soname_test",
            ":cdylib_default_soname_test",
            ":cdylib_explicit_crate_name_soname_test",
            ":cdylib_hdrs_soname_test",
            ":cdylib_override_soname_test",
            ":cdylib_transitioned_soname_test",
        ],
        visibility = ["//visibility:private"],
    )
