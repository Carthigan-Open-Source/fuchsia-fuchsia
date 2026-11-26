# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Helper rules for verifying `BuildFlagsInfo` providers in host tests."""

load("@fuchsia_rules_common//build_flags:providers.bzl", "BuildFlagsInfo", "DefaultBuildFlagsSetInfo")
load("@fuchsia_rules_common//build_flags:toolchain.bzl", "apply_rust_non_lto_optimize_swap")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")

visibility("private")

def _assert_list_equals(failures, field_name, expected, actual):
    if expected != actual:
        failures.append(
            "For field '{}': expected {}, got {}".format(field_name, expected, actual),
        )

def _verify_build_flags_bin_impl(ctx):
    target = ctx.attr.target_under_test
    if BuildFlagsInfo not in target:
        fail("Expected BuildFlagsInfo on target under test {}".format(target.label))

    info = target[BuildFlagsInfo]
    failures = []
    _assert_list_equals(failures, "cflags", ctx.attr.expected_cflags, info.cflags)
    _assert_list_equals(failures, "cflags_c", ctx.attr.expected_cflags_c, info.cflags_c)
    _assert_list_equals(failures, "cflags_cc", ctx.attr.expected_cflags_cc, info.cflags_cc)
    _assert_list_equals(failures, "defines", ctx.attr.expected_defines, info.defines)
    _assert_list_equals(failures, "include_dirs", ctx.attr.expected_include_dirs, info.include_dirs)
    _assert_list_equals(failures, "ldflags", ctx.attr.expected_ldflags, info.ldflags)
    _assert_list_equals(failures, "lib_dirs", ctx.attr.expected_lib_dirs, info.lib_dirs)
    _assert_list_equals(
        failures,
        "link_inputs",
        [f.short_path for f in ctx.files.expected_link_inputs],
        [f.short_path for f in info.link_inputs],
    )
    _assert_list_equals(
        failures,
        "link_deps",
        [dep[CcInfo] for dep in ctx.attr.expected_link_deps],
        info.link_deps,
    )
    _assert_list_equals(
        failures,
        "executable_link_deps",
        [dep[CcInfo] for dep in ctx.attr.expected_executable_link_deps],
        info.executable_link_deps,
    )
    _assert_list_equals(failures, "rustenv", ctx.attr.expected_rustenv, info.rustenv)
    _assert_list_equals(failures, "rustflags", ctx.attr.expected_rustflags, info.rustflags)

    if failures:
        fail("BuildFlagsInfo mismatch on {}:\n  {}".format(
            target.label,
            "\n  ".join(failures),
        ))

    output = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        output = output,
        content = "#!/bin/sh\nexit 0\n",
        is_executable = True,
    )
    return [
        DefaultInfo(
            files = depset([output]),
            executable = output,
            runfiles = ctx.runfiles(files = [output]),
        ),
    ]

_verify_build_flags_bin = rule(
    implementation = _verify_build_flags_bin_impl,
    executable = True,
    attrs = {
        "target_under_test": attr.label(
            mandatory = True,
            providers = [BuildFlagsInfo],
        ),
        "expected_cflags": attr.string_list(default = []),
        "expected_cflags_c": attr.string_list(default = []),
        "expected_cflags_cc": attr.string_list(default = []),
        "expected_defines": attr.string_list(default = []),
        "expected_include_dirs": attr.string_list(default = []),
        "expected_ldflags": attr.string_list(default = []),
        "expected_lib_dirs": attr.string_list(default = []),
        "expected_link_inputs": attr.label_list(allow_files = True, default = []),
        "expected_link_deps": attr.label_list(providers = [CcInfo], default = []),
        "expected_executable_link_deps": attr.label_list(providers = [CcInfo], default = []),
        "expected_rustenv": attr.string_list(default = []),
        "expected_rustflags": attr.string_list(default = []),
    },
)

def build_flags_info_test(name, **kwargs):
    """Define a host test verifying the BuildFlagsInfo provider of `target_under_test`."""
    bin_name = name + "_bin"
    _verify_build_flags_bin(
        name = bin_name,
        testonly = True,
        **kwargs
    )
    host_test(
        name = name,
        binary = ":" + bin_name,
    )

def _platform_transition_impl(_settings, attr):
    return {
        "//command_line_option:features": [],
        "//command_line_option:platforms": str(attr.test_platform),
        "@fuchsia_rules_common//build_flags:enabled_features": [],
    }

_platform_transition = transition(
    implementation = _platform_transition_impl,
    inputs = [],
    outputs = [
        "//command_line_option:features",
        "//command_line_option:platforms",
        "@fuchsia_rules_common//build_flags:enabled_features",
    ],
)

def _write_passing_test_script(ctx):
    output = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        output = output,
        content = "#!/bin/sh\nexit 0\n",
        is_executable = True,
    )
    return [
        DefaultInfo(
            files = depset([output]),
            executable = output,
            runfiles = ctx.runfiles(files = [output]),
        ),
    ]

def _verify_default_optimize_without_lto_impl(ctx):
    opt_target = ctx.attr.default_optimize_under_test
    if type(opt_target) == "list":
        opt_target = opt_target[0]
    default_optimize_info = opt_target[BuildFlagsInfo]

    no_lto_target = ctx.attr.default_optimize_without_lto_under_test
    if type(no_lto_target) == "list":
        no_lto_target = no_lto_target[0]
    without_lto_info = no_lto_target[BuildFlagsInfo]

    flag_checks = (
        (
            "cflags",
            default_optimize_info.cflags,
            without_lto_info.cflags,
            ctx.attr.expected_with_lto_cflags,
            ctx.attr.expected_present_cflags,
            ctx.attr.expected_stripped_cflags,
        ),
        (
            "ldflags",
            default_optimize_info.ldflags,
            without_lto_info.ldflags,
            ctx.attr.expected_with_lto_ldflags,
            ctx.attr.expected_present_ldflags,
            ctx.attr.expected_stripped_ldflags,
        ),
        (
            "rustflags",
            default_optimize_info.rustflags,
            without_lto_info.rustflags,
            ctx.attr.expected_with_lto_rustflags,
            ctx.attr.expected_present_rustflags,
            ctx.attr.expected_stripped_rustflags,
        ),
    )
    for field_name, opt_flags, no_lto_flags, expected_with_lto, expected_present, expected_stripped in flag_checks:
        for expected_flag in expected_with_lto:
            if expected_flag not in opt_flags:
                fail(
                    "Expected {}.{} (platform={}) to contain {}, got {}".format(
                        default_optimize_info.label,
                        field_name,
                        ctx.attr.test_platform.label,
                        expected_flag,
                        opt_flags,
                    ),
                )

        for expected_flag in expected_present:
            if expected_flag not in no_lto_flags:
                fail(
                    "Expected {}.{} (platform={}) to contain {}, got {}".format(
                        without_lto_info.label,
                        field_name,
                        ctx.attr.test_platform.label,
                        expected_flag,
                        no_lto_flags,
                    ),
                )

        for stripped_flag in expected_stripped:
            if stripped_flag in no_lto_flags:
                fail(
                    "Expected {}.{} (platform={}) to omit {}, still got {}".format(
                        without_lto_info.label,
                        field_name,
                        ctx.attr.test_platform.label,
                        stripped_flag,
                        no_lto_flags,
                    ),
                )

    return _write_passing_test_script(ctx)

_verify_default_optimize_without_lto_bin = rule(
    doc = "Verifies default_optimize_without_lto flags under transitioned platforms.",
    implementation = _verify_default_optimize_without_lto_impl,
    executable = True,
    attrs = {
        "default_optimize_under_test": attr.label(
            doc = "Canonical default_optimize build_flags() target evaluated under test_platform.",
            mandatory = True,
            providers = [BuildFlagsInfo],
            cfg = _platform_transition,
        ),
        "default_optimize_without_lto_under_test": attr.label(
            doc = "Non-LTO default_optimize_without_lto build_flags() target evaluated under test_platform.",
            mandatory = True,
            providers = [BuildFlagsInfo],
            cfg = _platform_transition,
        ),
        "test_platform": attr.label(
            doc = "Platform configuration under test.",
            mandatory = True,
            providers = [platform_common.PlatformInfo],
        ),
        "expected_with_lto_cflags": attr.string_list(
            doc = "C/C++ cflags expected on default_optimize before LTO stripping.",
            default = [],
        ),
        "expected_present_cflags": attr.string_list(
            doc = "C/C++ cflags expected on default_optimize_without_lto.",
            default = [],
        ),
        "expected_stripped_cflags": attr.string_list(
            doc = "C/C++ cflags expected to be absent from default_optimize_without_lto.",
            default = [],
        ),
        "expected_with_lto_ldflags": attr.string_list(
            doc = "Linker flags expected on default_optimize before LTO stripping.",
            default = [],
        ),
        "expected_present_ldflags": attr.string_list(
            doc = "Linker flags expected on default_optimize_without_lto.",
            default = [],
        ),
        "expected_stripped_ldflags": attr.string_list(
            doc = "Linker flags expected to be absent from default_optimize_without_lto.",
            default = [],
        ),
        "expected_with_lto_rustflags": attr.string_list(
            doc = "Rustflags expected on default_optimize before LTO stripping.",
            default = [],
        ),
        "expected_present_rustflags": attr.string_list(
            doc = "Rustflags expected on default_optimize_without_lto.",
            default = [],
        ),
        "expected_stripped_rustflags": attr.string_list(
            doc = "Rustflags expected to be absent from default_optimize_without_lto.",
            default = [],
        ),
        "_allowlist_function_transition": attr.label(
            default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
        ),
    },
)

def _default_optimize_without_lto_test_impl(
        name,
        visibility,
        target_compatible_with,
        tags,
        testonly,
        **kwargs):
    bin_name = name + "_bin"
    if target_compatible_with == None:
        target_compatible_with = HOST_OS_CONSTRAINTS
    bin_tags = list(tags or [])
    if "manual" not in bin_tags:
        bin_tags.append("manual")
    _verify_default_optimize_without_lto_bin(
        name = bin_name,
        tags = bin_tags,
        target_compatible_with = target_compatible_with,
        testonly = True,
        visibility = ["//visibility:private"],
        **kwargs
    )
    host_test(
        name = name,
        binary = ":" + bin_name,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

default_optimize_without_lto_test = macro(
    doc = "Define a host test verifying default_optimize_without_lto behavior.",
    implementation = _default_optimize_without_lto_test_impl,
    inherit_attrs = _verify_default_optimize_without_lto_bin,
)

def _verify_apply_rust_non_lto_optimize_swap_impl(ctx):
    a_info = ctx.attr.flag_a[BuildFlagsInfo]
    b_info = ctx.attr.flag_b[BuildFlagsInfo]
    source_info = ctx.attr.source[BuildFlagsInfo]
    target_info = ctx.attr.target[BuildFlagsInfo]

    no_swap_flags = DefaultBuildFlagsSetInfo(
        cxx_common_infos = [],
        cxx_shared_library_infos = [],
        cxx_executable_infos = [],
        rust_common_infos = [],
        rust_proc_macro_infos = [],
        rust_non_lto_optimize_source_label = None,
        rust_non_lto_optimize_target_info = None,
        rust_shared_library_infos = [],
        rust_executable_infos = [],
    )
    swap_flags = DefaultBuildFlagsSetInfo(
        cxx_common_infos = [],
        cxx_shared_library_infos = [],
        cxx_executable_infos = [],
        rust_common_infos = [],
        rust_proc_macro_infos = [],
        rust_non_lto_optimize_source_label = source_info.label,
        rust_non_lto_optimize_target_info = target_info,
        rust_shared_library_infos = [],
        rust_executable_infos = [],
    )

    sample = [a_info, source_info, b_info]
    if [i.label for i in apply_rust_non_lto_optimize_swap(sample, no_swap_flags)] != [i.label for i in sample]:
        fail("Expected no-op when swap attributes are None")

    if [i.label for i in apply_rust_non_lto_optimize_swap(sample, swap_flags)] != [a_info.label, target_info.label, b_info.label]:
        fail("Expected in-place replacement of source with target")

    if [i.label for i in apply_rust_non_lto_optimize_swap(sample, swap_flags, disabled_labels = [target_info.label])] != [a_info.label, b_info.label]:
        fail("Expected disabling target to strip source")

    if [i.label for i in apply_rust_non_lto_optimize_swap([a_info, source_info, b_info, target_info], swap_flags)] != [a_info.label, target_info.label, b_info.label]:
        fail("Expected duplicate target after swapped source to be deduplicated")

    if [i.label for i in apply_rust_non_lto_optimize_swap([target_info, a_info, source_info], swap_flags)] != [target_info.label, a_info.label]:
        fail("Expected swapped source after explicit target to be deduplicated")

    return _write_passing_test_script(ctx)

_verify_apply_rust_non_lto_optimize_swap_bin = rule(
    doc = "Verifies apply_rust_non_lto_optimize_swap() behavior.",
    implementation = _verify_apply_rust_non_lto_optimize_swap_impl,
    executable = True,
    attrs = {
        "flag_a": attr.label(mandatory = True, providers = [BuildFlagsInfo]),
        "flag_b": attr.label(mandatory = True, providers = [BuildFlagsInfo]),
        "source": attr.label(mandatory = True, providers = [BuildFlagsInfo]),
        "target": attr.label(mandatory = True, providers = [BuildFlagsInfo]),
    },
)

def _apply_rust_non_lto_optimize_swap_test_impl(
        name,
        visibility,
        target_compatible_with,
        tags,
        testonly,
        **kwargs):
    bin_name = name + "_bin"
    if target_compatible_with == None:
        target_compatible_with = HOST_OS_CONSTRAINTS
    bin_tags = list(tags or [])
    if "manual" not in bin_tags:
        bin_tags.append("manual")
    _verify_apply_rust_non_lto_optimize_swap_bin(
        name = bin_name,
        tags = bin_tags,
        target_compatible_with = target_compatible_with,
        testonly = True,
        visibility = ["//visibility:private"],
        **kwargs
    )
    host_test(
        name = name,
        binary = ":" + bin_name,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

apply_rust_non_lto_optimize_swap_test = macro(
    doc = "Define a host test verifying apply_rust_non_lto_optimize_swap().",
    implementation = _apply_rust_non_lto_optimize_swap_test_impl,
    inherit_attrs = _verify_apply_rust_non_lto_optimize_swap_bin,
)
