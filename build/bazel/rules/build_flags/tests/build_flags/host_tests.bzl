# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Helper rules for verifying `BuildFlagsInfo` providers in host tests."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load("@fuchsia_rules_common//build_flags:providers.bzl", "BUILD_FLAGS_FEATURE_NAME", "BuildFlagsInfo", "BuildFlagsListInfo", "DefaultBuildFlagsSetInfo")
load(
    "@fuchsia_rules_common//build_flags:rust.bzl",
    "final_rust_build_flags",
    "wrap_rust_macro_args_with_build_flags",
)
load(
    "@fuchsia_rules_common//build_flags:toolchain.bzl",
    "apply_rust_non_lto_optimize_swap",
    "resolve_default_rust_build_flags",
)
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
        rust_exec_excluded_flags = [],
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
        rust_exec_excluded_flags = [],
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

def _verify_resolve_default_rust_build_flags_bin_impl(ctx):
    common_info = ctx.attr.common[BuildFlagsInfo]
    proc_macro_info = ctx.attr.proc_macro[BuildFlagsInfo]
    shlib_info = ctx.attr.shared_library[BuildFlagsInfo]
    exec_info = ctx.attr.executable[BuildFlagsInfo]
    extra_info = ctx.attr.extra[BuildFlagsInfo]
    source_info = ctx.attr.source[BuildFlagsInfo]
    target_info = ctx.attr.target[BuildFlagsInfo]

    default_flags = DefaultBuildFlagsSetInfo(
        cxx_common_infos = [],
        cxx_shared_library_infos = [],
        cxx_executable_infos = [],
        rust_common_infos = [common_info, source_info],
        rust_proc_macro_infos = [proc_macro_info, source_info],
        rust_non_lto_optimize_source_label = source_info.label,
        rust_non_lto_optimize_target_info = target_info,
        rust_shared_library_infos = [shlib_info],
        rust_executable_infos = [exec_info],
        rust_exec_excluded_flags = [],
    )

    cases = [
        ("rust_common", False, [common_info.label, source_info.label, extra_info.label]),
        ("rust_common", True, [proc_macro_info.label, target_info.label, extra_info.label]),
        ("rust_proc_macro", False, [proc_macro_info.label, target_info.label, shlib_info.label, extra_info.label]),
        ("rust_proc_macro", True, [proc_macro_info.label, target_info.label, shlib_info.label, extra_info.label]),
        ("rust_shared_library", False, [common_info.label, source_info.label, shlib_info.label, extra_info.label]),
        ("rust_shared_library", True, [proc_macro_info.label, target_info.label, shlib_info.label, extra_info.label]),
        ("rust_executable", False, [common_info.label, source_info.label, exec_info.label, extra_info.label]),
        ("rust_executable", True, [proc_macro_info.label, target_info.label, exec_info.label, extra_info.label]),
    ]
    for target_type, is_exec, expected in cases:
        actual = [
            i.label
            for i in resolve_default_rust_build_flags(
                default_flags,
                target_type,
                is_exec = is_exec,
                extra_default_infos = [extra_info],
            )
        ]
        if actual != expected:
            fail(
                "resolve_default_rust_build_flags({}, is_exec={}) expected {}, got {}".format(
                    target_type,
                    is_exec,
                    expected,
                    actual,
                ),
            )

    disabled_actual = [
        i.label
        for i in resolve_default_rust_build_flags(
            default_flags,
            "rust_proc_macro",
            is_exec = True,
            disabled_labels = [target_info.label],
        )
    ]
    disabled_expected = [proc_macro_info.label, shlib_info.label]
    if disabled_actual != disabled_expected:
        fail("Expected disabled target optimization to prune source without swapping: expected {}, got {}".format(
            disabled_expected,
            disabled_actual,
        ))

    return _write_passing_test_script(ctx)

_verify_resolve_default_rust_build_flags_bin = rule(
    doc = "Verifies resolve_default_rust_build_flags() across crate types and exec mode.",
    implementation = _verify_resolve_default_rust_build_flags_bin_impl,
    executable = True,
    attrs = {
        "common": attr.label(
            doc = "Common default build_flags() target.",
            mandatory = True,
            providers = [BuildFlagsInfo],
        ),
        "proc_macro": attr.label(
            doc = "Proc-macro and exec default build_flags() target.",
            mandatory = True,
            providers = [BuildFlagsInfo],
        ),
        "shared_library": attr.label(
            doc = "Shared-library default build_flags() target.",
            mandatory = True,
            providers = [BuildFlagsInfo],
        ),
        "executable": attr.label(
            doc = "Executable default build_flags() target.",
            mandatory = True,
            providers = [BuildFlagsInfo],
        ),
        "extra": attr.label(
            doc = "Extra default build_flags() target appended before deduplication.",
            mandatory = True,
            providers = [BuildFlagsInfo],
        ),
        "source": attr.label(
            doc = "Canonical optimization build_flags() target replaced in non-LTO builds.",
            mandatory = True,
            providers = [BuildFlagsInfo],
        ),
        "target": attr.label(
            doc = "Non-LTO optimization build_flags() target substituted for source.",
            mandatory = True,
            providers = [BuildFlagsInfo],
        ),
    },
)

def _resolve_default_rust_build_flags_test_impl(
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
    _verify_resolve_default_rust_build_flags_bin(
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

resolve_default_rust_build_flags_test = macro(
    doc = "Define a host test verifying resolve_default_rust_build_flags().",
    implementation = _resolve_default_rust_build_flags_test_impl,
    inherit_attrs = _verify_resolve_default_rust_build_flags_bin,
)

def _mock_rust_toolchain_provider_impl(ctx):
    return [
        platform_common.ToolchainInfo(
            extra_rustc_flags = list(ctx.attr.extra_rustc_flags),
            extra_exec_rustc_flags = list(ctx.attr.extra_exec_rustc_flags),
            extra_rustc_flags_for_crate_types = dict(ctx.attr.extra_rustc_flags_for_crate_types),
            extra_exec_rustc_flags_for_crate_types = dict(ctx.attr.extra_exec_rustc_flags_for_crate_types),
            default_rustc_flags_for_crate_types = dict(ctx.attr.default_rustc_flags_for_crate_types),
            default_exec_rustc_flags_for_crate_types = dict(ctx.attr.default_exec_rustc_flags_for_crate_types),
            default_rustc_env = dict(ctx.attr.default_rustc_env),
            env = dict(ctx.attr.env),
        ),
    ]

mock_rust_toolchain_provider = rule(
    doc = "Provides a minimal mock Rust ToolchainInfo for testing rust_toolchain_with_build_flags().",
    implementation = _mock_rust_toolchain_provider_impl,
    provides = [platform_common.ToolchainInfo],
    attrs = {
        "extra_rustc_flags": attr.string_list(
            doc = "Base extra rustc flags exposed by the mock toolchain.",
            default = [],
        ),
        "extra_exec_rustc_flags": attr.string_list(
            doc = "Base extra exec rustc flags exposed by the mock toolchain.",
            default = [],
        ),
        "extra_rustc_flags_for_crate_types": attr.string_list_dict(
            doc = "Base per-crate-type target rustc flags exposed by the mock toolchain.",
            default = {},
        ),
        "extra_exec_rustc_flags_for_crate_types": attr.string_list_dict(
            doc = "Base per-crate-type exec rustc flags exposed by the mock toolchain.",
            default = {},
        ),
        "default_rustc_flags_for_crate_types": attr.string_list_dict(
            doc = "Base per-crate-type gated default target rustc flags exposed by the mock toolchain.",
            default = {},
        ),
        "default_exec_rustc_flags_for_crate_types": attr.string_list_dict(
            doc = "Base per-crate-type gated default exec rustc flags exposed by the mock toolchain.",
            default = {},
        ),
        "default_rustc_env": attr.string_dict(
            doc = "Base gated default environment variables exposed by the mock toolchain.",
            default = {},
        ),
        "env": attr.string_dict(
            doc = "Base environment variables exposed by the mock toolchain.",
            default = {},
        ),
    },
)

def _verify_rust_toolchain_with_build_flags_bin_impl(ctx):
    tc_info = ctx.attr.toolchain_under_test[platform_common.ToolchainInfo]
    failures = []

    _assert_list_equals(
        failures,
        "extra_rustc_flags",
        ctx.attr.expected_extra_rustc_flags,
        tc_info.extra_rustc_flags,
    )
    _assert_list_equals(
        failures,
        "extra_exec_rustc_flags",
        ctx.attr.expected_extra_exec_rustc_flags,
        tc_info.extra_exec_rustc_flags,
    )

    if tc_info.extra_rustc_flags_for_crate_types.get("bin", []) != ["--base-bin-flag"]:
        failures.append("Expected extra bin flags to preserve --base-bin-flag, got {}".format(
            tc_info.extra_rustc_flags_for_crate_types.get("bin", []),
        ))
    if tc_info.extra_exec_rustc_flags_for_crate_types.get("proc-macro", []) != ["--base-exec-pm-flag"]:
        failures.append("Expected extra exec proc-macro flags to preserve --base-exec-pm-flag, got {}".format(
            tc_info.extra_exec_rustc_flags_for_crate_types.get("proc-macro", []),
        ))
    if tc_info.default_rustc_flags_for_crate_types.get("bin", [])[-1:] != ["--base-default-bin-flag"]:
        failures.append("Expected default bin flags to preserve --base-default-bin-flag, got {}".format(
            tc_info.default_rustc_flags_for_crate_types.get("bin", []),
        ))
    for crate_type in ("rlib", "proc-macro", "bin", "cdylib", "dylib"):
        exec_flags = tc_info.default_exec_rustc_flags_for_crate_types.get(crate_type, [])
        if "-Zremap-cwd-prefix=." not in exec_flags:
            failures.append("Expected -Zremap-cwd-prefix=. retained in default exec {}, got {}".format(
                crate_type,
                exec_flags,
            ))
        if "--remap-path-prefix==../.." in exec_flags:
            failures.append("Expected --remap-path-prefix==../.. excluded from default exec {}, got {}".format(
                crate_type,
                exec_flags,
            ))
    if tc_info.default_exec_rustc_flags_for_crate_types.get("proc-macro", [])[-1:] != ["--base-default-exec-pm-flag"]:
        failures.append("Expected default exec proc-macro flags to preserve --base-default-exec-pm-flag, got {}".format(
            tc_info.default_exec_rustc_flags_for_crate_types.get("proc-macro", []),
        ))

    if "--remap-path-prefix==../.." not in tc_info.default_rustc_flags_for_crate_types.get("rlib", []):
        failures.append("Expected --remap-path-prefix==../.. in default target rlib flags, got {}".format(
            tc_info.default_rustc_flags_for_crate_types.get("rlib", []),
        ))

    if tc_info.env.get("BASE_VAR") != "1":
        failures.append("Expected BASE_VAR=1 in base env, got {}".format(tc_info.env))
    if tc_info.default_rustc_env.get("BASE_DEFAULT_VAR") != "2":
        failures.append("Expected BASE_DEFAULT_VAR=2 preserved in default_rustc_env, got {}".format(
            tc_info.default_rustc_env,
        ))
    if tc_info.extra_rustc_flags_feature != BUILD_FLAGS_FEATURE_NAME:
        failures.append("Expected extra_rustc_flags_feature={}, got {}".format(
            BUILD_FLAGS_FEATURE_NAME,
            repr(tc_info.extra_rustc_flags_feature),
        ))

    if failures:
        fail("rust_toolchain_with_build_flags mismatch:\n  {}".format("\n  ".join(failures)))

    return _write_passing_test_script(ctx)

_verify_rust_toolchain_with_build_flags_bin = rule(
    doc = "Verifies crate-type maps, exec exclusions, and env merging on rust_toolchain_with_build_flags().",
    implementation = _verify_rust_toolchain_with_build_flags_bin_impl,
    executable = True,
    attrs = {
        "toolchain_under_test": attr.label(
            doc = "The rust_toolchain_with_build_flags() target to verify.",
            mandatory = True,
            providers = [platform_common.ToolchainInfo],
        ),
        "expected_extra_rustc_flags": attr.string_list(
            doc = "Expected merged extra_rustc_flags on the wrapped toolchain.",
            default = [],
        ),
        "expected_extra_exec_rustc_flags": attr.string_list(
            doc = "Expected merged extra_exec_rustc_flags on the wrapped toolchain.",
            default = [],
        ),
    },
)

def _rust_toolchain_with_build_flags_test_impl(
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
    _verify_rust_toolchain_with_build_flags_bin(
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

rust_toolchain_with_build_flags_test = macro(
    doc = "Define a host test verifying rust_toolchain_with_build_flags().",
    implementation = _rust_toolchain_with_build_flags_test_impl,
    inherit_attrs = _verify_rust_toolchain_with_build_flags_bin,
)

def _feature_flag_transition_impl(_settings, attr):
    return {
        "//command_line_option:features": list(attr.cli_features),
        "//command_line_option:platforms": str(attr._test_platform),
        "@fuchsia_rules_common//build_flags:enabled_features": list(attr.enabled_features),
    }

_feature_flag_transition = transition(
    implementation = _feature_flag_transition_impl,
    inputs = [],
    outputs = [
        "//command_line_option:features",
        "//command_line_option:platforms",
        "@fuchsia_rules_common//build_flags:enabled_features",
    ],
)

def _verify_feature_flag_derivation_bin_impl(ctx):
    failures = []
    for flag_target, expected_bool in [
        (ctx.attr.asan_flag[0], ctx.attr.expect_asan),
        (ctx.attr.hwasan_flag[0], ctx.attr.expect_hwasan),
        (ctx.attr.lsan_flag[0], ctx.attr.expect_lsan),
        (ctx.attr.instrumented_flag[0], ctx.attr.expect_instrumented),
        (ctx.attr.lto_flag[0], ctx.attr.expect_lto),
        (ctx.attr.thinlto_flag[0], ctx.attr.expect_thinlto),
        (ctx.attr.cfi_flag[0], ctx.attr.expect_cfi),
    ]:
        actual = flag_target[BuildSettingInfo].value
        if actual != expected_bool:
            failures.append(
                "{}: expected {}, got {}".format(flag_target.label, expected_bool, actual),
            )
    if failures:
        fail("feature_flag() derivation mismatch:\n  " + "\n  ".join(failures))
    return _write_passing_test_script(ctx)

_verify_feature_flag_derivation_bin = rule(
    doc = "Verifies composite feature_flag() derivation under transitioned feature sets.",
    implementation = _verify_feature_flag_derivation_bin_impl,
    executable = True,
    attrs = {
        "asan_flag": attr.label(
            default = "//build/bazel/config/variant_features:asan",
            cfg = _feature_flag_transition,
            providers = [BuildSettingInfo],
        ),
        "cfi_flag": attr.label(
            default = "//build/bazel/config/variant_features:cfi",
            cfg = _feature_flag_transition,
            providers = [BuildSettingInfo],
        ),
        "cli_features": attr.string_list(default = []),
        "enabled_features": attr.string_list(default = []),
        "expect_asan": attr.bool(default = False),
        "expect_cfi": attr.bool(default = False),
        "expect_hwasan": attr.bool(default = False),
        "expect_instrumented": attr.bool(default = False),
        "expect_lsan": attr.bool(default = False),
        "expect_lto": attr.bool(default = False),
        "expect_thinlto": attr.bool(default = False),
        "hwasan_flag": attr.label(
            default = "//build/bazel/config/variant_features:hwasan",
            cfg = _feature_flag_transition,
            providers = [BuildSettingInfo],
        ),
        "instrumented_flag": attr.label(
            default = "//build/bazel/config/variant_features:instrumented",
            cfg = _feature_flag_transition,
            providers = [BuildSettingInfo],
        ),
        "lsan_flag": attr.label(
            default = "//build/bazel/config/variant_features:lsan",
            cfg = _feature_flag_transition,
            providers = [BuildSettingInfo],
        ),
        "lto_flag": attr.label(
            default = "//build/bazel/config/variant_features:lto",
            cfg = _feature_flag_transition,
            providers = [BuildSettingInfo],
        ),
        "thinlto_flag": attr.label(
            default = "//build/bazel/config/variant_features:thinlto",
            cfg = _feature_flag_transition,
            providers = [BuildSettingInfo],
        ),
        "_test_platform": attr.label(
            default = "//build/bazel/rules/build_flags/tests/build_flags:host_clean_platform",
        ),
    },
)

def _feature_flag_derivation_test_impl(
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
    _verify_feature_flag_derivation_bin(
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

feature_flag_derivation_test = macro(
    doc = "Define a host test verifying composite feature_flag() derivation.",
    implementation = _feature_flag_derivation_test_impl,
    inherit_attrs = _verify_feature_flag_derivation_bin,
)

def _verify_final_rust_build_flags_bin_impl(ctx):
    failures = []
    shlib = ctx.attr.shared_library_flags
    shlib_info = shlib[BuildFlagsListInfo]
    shlib_info_labels = [str(i.label) for i in shlib_info.infos]
    shlib_target_labels = [str(i.label) for i in shlib_info.target_infos]

    if str(Label("//build/config:default_optimize")) not in shlib_info_labels:
        failures.append("Expected //build/config:default_optimize in shlib infos, got {}".format(shlib_info_labels))
    if str(Label("//build/config:default_optimize")) in shlib_target_labels:
        failures.append("Expected //build/config:default_optimize deduplicated from shlib target_infos, got {}".format(shlib_target_labels))
    if str(ctx.attr.expected_target_flag[BuildFlagsInfo].label) not in shlib_target_labels:
        failures.append("Expected target flag in shlib target_infos, got {}".format(shlib_target_labels))
    if not shlib[CcInfo].linking_context.linker_inputs.to_list():
        failures.append("Expected non-empty CcInfo linking_context on rust_shared_library final_rust_build_flags")
    if not shlib[DefaultInfo].files.to_list():
        failures.append("Expected non-empty link_inputs files on rust_shared_library final_rust_build_flags")

    pm = ctx.attr.proc_macro_flags
    pm_info = pm[BuildFlagsListInfo]
    pm_info_labels = [str(i.label) for i in pm_info.infos]
    pm_target_labels = [str(i.label) for i in pm_info.target_infos]
    if str(Label("//build/config:default_optimize_without_lto")) not in pm_info_labels:
        failures.append("Expected default_optimize_without_lto swap in rust_proc_macro infos, got {}".format(pm_info_labels))
    if str(Label("//build/config:default_optimize_without_lto")) in pm_target_labels:
        failures.append("Expected default_optimize_without_lto deduplicated from rust_proc_macro target_infos, got {}".format(pm_target_labels))
    if str(Label("//build/config:default_optimize")) in pm_info_labels:
        failures.append("Expected //build/config:default_optimize swapped out of rust_proc_macro infos, got {}".format(pm_info_labels))
    if str(Label("//build/config:shared_library_config")) not in pm_info_labels:
        failures.append("Expected //build/config:shared_library_config in rust_proc_macro infos, got {}".format(pm_info_labels))
    if pm[CcInfo].linking_context.linker_inputs.to_list():
        failures.append("Expected empty CcInfo linking_context on rust_proc_macro final_rust_build_flags")
    if pm[DefaultInfo].files.to_list():
        failures.append("Expected empty link_inputs files on rust_proc_macro final_rust_build_flags")

    if failures:
        fail("final_rust_build_flags mismatch:\n  {}".format("\n  ".join(failures)))

    return _write_passing_test_script(ctx)

_verify_final_rust_build_flags_bin = rule(
    doc = "Verifies final_rust_build_flags() default/target split, LTO swap, and CcInfo behavior.",
    implementation = _verify_final_rust_build_flags_bin_impl,
    executable = True,
    attrs = {
        "shared_library_flags": attr.label(
            doc = "The rust_shared_library final_rust_build_flags target under test.",
            mandatory = True,
            providers = [BuildFlagsListInfo, CcInfo],
        ),
        "proc_macro_flags": attr.label(
            doc = "The rust_proc_macro final_rust_build_flags target under test.",
            mandatory = True,
            providers = [BuildFlagsListInfo, CcInfo],
        ),
        "expected_target_flag": attr.label(
            doc = "Per-target build_flags label expected in target_infos.",
            mandatory = True,
            providers = [BuildFlagsInfo],
        ),
    },
)

def final_rust_build_flags_test(
        *,
        name,
        target_flag,
        link_flag,
        visibility = None):
    """Defines targets and a host test verifying final_rust_build_flags() and fast-path wrapping.

    Args:
      name: Name of the generated host_test target.
      target_flag: Build flags target label used as a per-target flag.
      link_flag: Extra linker flags target label providing link_deps and link_inputs.
      visibility: Optional visibility list for the generated host_test target.
    """
    shlib_name = name + "_shlib"
    pm_name = name + "_proc_macro"
    final_rust_build_flags(
        name = shlib_name,
        build_flags = [
            Label("//build/config:default_optimize"),
            target_flag,
            link_flag,
        ],
        target_type = "rust_shared_library",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )
    final_rust_build_flags(
        name = pm_name,
        build_flags = [
            Label("//build/config:default_optimize_without_lto"),
            target_flag,
            link_flag,
        ],
        target_type = "rust_proc_macro",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    # Verify fast-path wrap_rust_macro_args_with_build_flags() link_deps attachment.
    exec_fast = wrap_rust_macro_args_with_build_flags(
        kwargs = {},
        name = name + "_exec_fast",
        rust_rule_name = "rust_binary",
        build_flags = [],
        target_type = "rust_executable",
    )
    expected_exec_fallback = ":" + name + "_exec_fast.final_build_flags"
    if exec_fast.get("link_deps") != [expected_exec_fallback]:
        fail("Expected per-target fallback link_deps on fast-path executable without fast_path_link_dep, got {}".format(exec_fast))
    if native.existing_rule(name + "_exec_fast.final_build_flags") == None:
        fail("Expected per-target .final_build_flags fallback when fast_path_link_dep is None")

    shared_fast_label = Label("//build/bazel/rules/rust:default_rust_executable_link_deps")
    exec_shared_fast = wrap_rust_macro_args_with_build_flags(
        kwargs = {},
        name = name + "_exec_shared_fast",
        rust_rule_name = "rust_binary",
        build_flags = [],
        target_type = "rust_executable",
        default_build_flags = [Label("//build/config/fuchsia:maybe_scudo_default_options")],
        fast_path_link_dep = shared_fast_label,
    )
    if exec_shared_fast.get("link_deps") != [shared_fast_label]:
        fail("Expected fast_path_link_dep on fast-path executable, got {}".format(exec_shared_fast))
    if native.existing_rule(name + "_exec_shared_fast.final_build_flags") != None:
        fail("Did not expect per-target .final_build_flags when fast_path_link_dep is provided")

    shlib_shared_fast_label = Label("//build/bazel/rules/rust:default_rust_shared_library_link_deps")
    shlib_fast = wrap_rust_macro_args_with_build_flags(
        kwargs = {},
        name = name + "_shlib_fast",
        rust_rule_name = "rust_shared_library",
        build_flags = [],
        target_type = "rust_shared_library",
        fast_path_link_dep = shlib_shared_fast_label,
    )
    if shlib_fast.get("link_deps") != [shlib_shared_fast_label]:
        fail("Expected fast_path_link_dep on fast-path shlib, got {}".format(shlib_fast))
    if native.existing_rule(name + "_shlib_fast.final_build_flags") != None:
        fail("Did not expect per-target .final_build_flags on fast-path shlib when fast_path_link_dep is provided")

    shlib_fallback_fast = wrap_rust_macro_args_with_build_flags(
        kwargs = {},
        name = name + "_shlib_fallback_fast",
        rust_rule_name = "rust_shared_library",
        build_flags = [],
        target_type = "rust_shared_library",
    )
    expected_shlib_fallback = ":" + name + "_shlib_fallback_fast.final_build_flags"
    if shlib_fallback_fast.get("link_deps") != [expected_shlib_fallback]:
        fail("Expected per-target fallback link_deps on fast-path shlib without fast_path_link_dep, got {}".format(shlib_fallback_fast))

    for rule_name, ttype in (("rust_library", "rust_common"), ("rust_proc_macro", "rust_proc_macro")):
        compile_fast = wrap_rust_macro_args_with_build_flags(
            kwargs = {},
            name = name + "_" + ttype + "_fast",
            rust_rule_name = rule_name,
            build_flags = [],
            target_type = ttype,
        )
        if "link_deps" in compile_fast:
            fail("Did not expect link_deps on fast-path {}, got {}".format(ttype, compile_fast))

    bin_name = name + "_bin"
    _verify_final_rust_build_flags_bin(
        name = bin_name,
        expected_target_flag = target_flag,
        proc_macro_flags = ":" + pm_name,
        shared_library_flags = ":" + shlib_name,
        tags = ["manual"],
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = True,
        visibility = ["//visibility:private"],
    )
    host_test(
        name = name,
        binary = ":" + bin_name,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = True,
        visibility = visibility,
    )
