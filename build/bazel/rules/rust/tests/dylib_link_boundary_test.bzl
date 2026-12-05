# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for rustc_dylib link-boundary provider filtering."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_rules_common//build_flags:extra_linker_flags.bzl", "extra_linker_flags")
load("@rules_cc//cc:cc_import.bzl", "cc_import")
load("@rules_cc//cc:cc_library.bzl", "cc_library")
load("@rules_cc//cc:cc_shared_library.bzl", "cc_shared_library")
load("@rules_cc//cc:find_cc_toolchain.bzl", "CC_TOOLCHAIN_ATTRS", "find_cc_toolchain", "use_cc_toolchain")
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_rust//rust:defs.bzl", "rust_clippy", "rust_clippy_aspect", "rust_clippy_test")
load("@rules_rust//rust:rust_common.bzl", "rust_common")
load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")
load("//build/bazel/rules/rust:rustc_dylib.bzl", "rustc_dylib")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

visibility("private")

def _collect_libs(linker_inputs):
    static_libs = []
    dynamic_libs = []
    for li in linker_inputs:
        for lib in li.libraries:
            if lib.static_library:
                static_libs.append(lib.static_library.basename)
            if lib.pic_static_library:
                static_libs.append(lib.pic_static_library.basename)
            if lib.dynamic_library:
                dynamic_libs.append(lib.dynamic_library.basename)
    return static_libs, dynamic_libs

def _dylib_boundary_providers_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        rust_common.crate_group_info in target,
        "Expected CrateGroupInfo on rustc_dylib boundary target.",
    )
    asserts.true(
        env,
        CcInfo in target,
        "Expected CcInfo on rustc_dylib boundary target.",
    )

    cc_static, cc_dynamic = _collect_libs(
        target[CcInfo].linking_context.linker_inputs.to_list(),
    )
    cc_additional_inputs = [
        f.basename
        for li in target[CcInfo].linking_context.linker_inputs.to_list()
        for f in li.additional_inputs
    ]
    cc_user_link_flags = [
        flag
        for li in target[CcInfo].linking_context.linker_inputs.to_list()
        for flag in li.user_link_flags
    ]
    asserts.equals(
        env,
        [],
        cc_static,
        "Expected no static archives in rustc_dylib CcInfo, got {}.".format(cc_static),
    )
    asserts.equals(
        env,
        [],
        cc_additional_inputs,
        "Expected no additional_inputs in rustc_dylib CcInfo, got {}.".format(cc_additional_inputs),
    )
    asserts.equals(
        env,
        [],
        cc_user_link_flags,
        "Expected no user_link_flags in rustc_dylib CcInfo, got {}.".format(cc_user_link_flags),
    )
    asserts.true(
        env,
        any(["dylib_shared_cc_dep" in name for name in cc_dynamic]),
        "Expected shared library dylib_shared_cc_dep in CcInfo dynamic libs, got {}.".format(cc_dynamic),
    )

    dep_variants = target[rust_common.crate_group_info].dep_variant_infos.to_list()
    asserts.equals(env, 1, len(dep_variants), "Expected 1 DepVariantInfo.")
    variant = dep_variants[0]
    asserts.equals(env, "dylib", variant.crate_info.type, "Expected dylib CrateInfo.")

    noncrate_static, noncrate_dynamic = _collect_libs(
        variant.dep_info.transitive_noncrates.to_list(),
    )
    noncrate_additional_inputs = [
        f.basename
        for li in variant.dep_info.transitive_noncrates.to_list()
        for f in li.additional_inputs
    ]
    noncrate_user_link_flags = [
        flag
        for li in variant.dep_info.transitive_noncrates.to_list()
        for flag in li.user_link_flags
    ]
    asserts.equals(
        env,
        [],
        noncrate_static,
        "Expected no static archives in DepInfo.transitive_noncrates, got {}.".format(noncrate_static),
    )
    asserts.equals(
        env,
        [],
        noncrate_additional_inputs,
        "Expected no additional_inputs in DepInfo.transitive_noncrates, got {}.".format(noncrate_additional_inputs),
    )
    asserts.equals(
        env,
        [],
        noncrate_user_link_flags,
        "Expected no user_link_flags in DepInfo.transitive_noncrates, got {}.".format(noncrate_user_link_flags),
    )
    asserts.true(
        env,
        any(["dylib_shared_cc_dep" in name for name in noncrate_dynamic]),
        "Expected shared library dylib_shared_cc_dep in DepInfo.transitive_noncrates, got {}.".format(noncrate_dynamic),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_dylib_boundary_providers_test = analysistest.make(
    _dylib_boundary_providers_test_impl,
)

def _dylib_dependent_binary_link_args_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
    asserts.equals(env, 1, len(rustc_actions), "Expected 1 Rustc action.")

    argv = rustc_actions[0].argv
    asserts.false(
        env,
        any(["dylib_static_cc_dep" in arg for arg in argv]),
        "Expected static C++ dep of rustc_dylib not to be relinked into dependent binary.",
    )
    asserts.false(
        env,
        any([arg.startswith("-lstatic=std-") for arg in argv]),
        "Expected static libstd not to be relinked into dependent binary.",
    )
    asserts.false(
        env,
        any(["-Wl,-z,relro" in arg for arg in argv]),
        "Expected user_link_flags from rustc_dylib build_flags(link_deps) not to propagate to dependent binary.",
    )
    asserts.true(
        env,
        any(["boundary_dylib" in arg and arg.endswith(".so") for arg in argv]),
        "Expected dependent binary to link against boundary_dylib .so.",
    )
    asserts.true(
        env,
        any(["dylib_shared_cc_dep" in arg for arg in argv]),
        "Expected shared C++ dep of rustc_dylib to be propagated to dependent binary.",
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_dylib_dependent_binary_link_args_test = analysistest.make(
    _dylib_dependent_binary_link_args_test_impl,
)

def _dylib_boundary_clippy_forwarding_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    has_clippy_checks = OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "clippy_checks")
    asserts.equals(
        env,
        ctx.attr.expect_clippy,
        has_clippy_checks,
        "Expected clippy_checks={} on rustc_dylib boundary target.".format(ctx.attr.expect_clippy),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_dylib_boundary_clippy_forwarding_test = analysistest.make(
    _dylib_boundary_clippy_forwarding_test_impl,
    extra_target_under_test_aspects = [rust_clippy_aspect],
    attrs = {
        "expect_clippy": attr.bool(mandatory = True),
    },
)

def _dylib_cargo_pkg_name_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
    asserts.equals(env, 1, len(rustc_actions), "Expected 1 Rustc action.")
    if rustc_actions:
        action_env = rustc_actions[0].env
        asserts.equals(
            env,
            ctx.attr.expected_pkg_name,
            action_env.get("CARGO_PKG_NAME"),
            "Expected CARGO_PKG_NAME={}, got {}.".format(
                ctx.attr.expected_pkg_name,
                action_env.get("CARGO_PKG_NAME"),
            ),
        )
        for key, value in ctx.attr.expected_extra_env.items():
            asserts.equals(
                env,
                value,
                action_env.get(key),
                "Expected {}={}, got {}.".format(key, value, action_env.get(key)),
            )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_dylib_cargo_pkg_name_test = analysistest.make(
    _dylib_cargo_pkg_name_test_impl,
    attrs = {
        "expected_extra_env": attr.string_dict(default = {}),
        "expected_pkg_name": attr.string(mandatory = True),
    },
)

def _dylib_boundary_rust_clippy_rule_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    files = target[DefaultInfo].files.to_list()
    asserts.equals(
        env,
        1,
        len(files),
        "Expected rust_clippy on CrateGroupInfo target to expose 1 clippy output file, got {}.".format(files),
    )
    if files:
        asserts.true(
            env,
            files[0].basename.endswith(".clippy.ok"),
            "Expected clippy check marker file ending in '.clippy.ok', got {}.".format(files[0].basename),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_dylib_boundary_rust_clippy_rule_test = analysistest.make(
    _dylib_boundary_rust_clippy_rule_test_impl,
)

def _dynamic_only_additional_input_dep_impl(ctx):
    cc_toolchain = find_cc_toolchain(ctx)
    feature_configuration = cc_common.configure_features(
        ctx = ctx,
        cc_toolchain = cc_toolchain,
        requested_features = ctx.features,
        unsupported_features = ctx.disabled_features,
    )
    lib_to_link = cc_common.create_library_to_link(
        actions = ctx.actions,
        feature_configuration = feature_configuration,
        cc_toolchain = cc_toolchain,
        interface_library = ctx.file.interface_library,
    )
    linker_input = cc_common.create_linker_input(
        owner = ctx.label,
        libraries = depset([lib_to_link]),
        additional_inputs = depset([ctx.file.additional_input]),
    )
    return [
        CcInfo(
            linking_context = cc_common.create_linking_context(
                linker_inputs = depset([linker_input]),
            ),
        ),
    ]

_dynamic_only_additional_input_dep = rule(
    doc = "Provides a purely dynamic CcInfo LinkerInput with an additional_input (modeling an AS_NEEDED stub wrapper).",
    implementation = _dynamic_only_additional_input_dep_impl,
    attrs = {
        "additional_input": attr.label(
            allow_single_file = True,
            mandatory = True,
        ),
        "interface_library": attr.label(
            allow_single_file = True,
            mandatory = True,
        ),
    } | CC_TOOLCHAIN_ATTRS,
    fragments = ["cpp"],
    provides = [CcInfo],
    toolchains = use_cc_toolchain(),
)

def _dylib_boundary_dynamic_additional_inputs_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    cc_additional_inputs = [
        f.basename
        for li in target[CcInfo].linking_context.linker_inputs.to_list()
        for f in li.additional_inputs
    ]
    asserts.equals(
        env,
        [ctx.attr.expected_additional_input],
        cc_additional_inputs,
        "Expected purely-dynamic additional_inputs to be preserved in rustc_dylib CcInfo, got {}.".format(cc_additional_inputs),
    )

    variant = target[rust_common.crate_group_info].dep_variant_infos.to_list()[0]
    noncrate_additional_inputs = [
        f.basename
        for li in variant.dep_info.transitive_noncrates.to_list()
        for f in li.additional_inputs
    ]
    asserts.equals(
        env,
        [ctx.attr.expected_additional_input],
        noncrate_additional_inputs,
        "Expected purely-dynamic additional_inputs to be preserved in DepInfo.transitive_noncrates, got {}.".format(noncrate_additional_inputs),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_dylib_boundary_dynamic_additional_inputs_test = analysistest.make(
    _dylib_boundary_dynamic_additional_inputs_test_impl,
    attrs = {
        "expected_additional_input": attr.string(mandatory = True),
    },
)

def dylib_link_boundary_test_suite(name):
    """Defines fixtures and analysis tests for rustc_dylib link-boundary behavior.

    Args:
      name: Name of the generated test_suite target.
    """
    cc_library(
        name = "dylib_static_cc_dep",
        srcs = ["dep.cc"],
    )

    cc_library(
        name = "dylib_shared_cc_impl",
        srcs = ["dep.cc"],
    )

    cc_shared_library(
        name = "dylib_shared_cc_so",
        shared_lib_name = "libdylib_shared_cc_dep.so",
        deps = [":dylib_shared_cc_impl"],
    )

    cc_import(
        name = "dylib_shared_cc_dep",
        shared_library = ":dylib_shared_cc_so",
    )

    rustc_library(
        name = "dylib_rlib_dep",
        srcs = ["lib.rs"],
        edition = "2024",
    )

    cc_library(
        name = "dylib_local_link_dep",
        additional_linker_inputs = ["dep.cc"],
        linkopts = ["-Wl,-z,relro"],
        visibility = ["//visibility:private"],
    )

    extra_linker_flags(
        name = "dylib_local_link_inputs",
        link_deps = [":dylib_local_link_dep"],
        link_inputs = ["dep.cc"],
        visibility = ["//visibility:private"],
    )

    rustc_dylib(
        name = "boundary_dylib",
        srcs = ["lib.rs"],
        build_flags = [":dylib_local_link_inputs"],
        edition = "2024",
        link_deps = [":dylib_static_cc_dep"],
        public_deps = [":dylib_shared_cc_dep"],
        rustc_flags = ["-Aunused-crate-dependencies"],
        deps = [":dylib_rlib_dep"],
    )

    rustc_binary(
        name = "bin_depending_on_boundary_dylib",
        srcs = ["main.rs"],
        edition = "2024",
        rustc_flags = ["-Aunused-crate-dependencies"],
        deps = [":boundary_dylib"],
    )

    _dylib_boundary_providers_test(
        name = "dylib_boundary_providers_test",
        target_under_test = ":boundary_dylib",
    )

    _dylib_dependent_binary_link_args_test(
        name = "dylib_dependent_binary_link_args_test",
        target_under_test = ":bin_depending_on_boundary_dylib",
    )

    _dylib_boundary_clippy_forwarding_test(
        name = "dylib_boundary_clippy_enabled_test",
        expect_clippy = True,
        target_under_test = ":dylib_default",
    )

    _dylib_boundary_clippy_forwarding_test(
        name = "dylib_boundary_clippy_disabled_test",
        expect_clippy = False,
        target_under_test = ":dylib_disabled",
    )

    rustc_dylib(
        name = "boundary_dylib_custom_pkg_name",
        srcs = ["lib.rs"],
        edition = "2024",
        rustc_env = {"CARGO_PKG_NAME": "custom_dylib_pkg"},
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    rustc_dylib(
        name = "boundary_dylib_select_override_pkg_name",
        srcs = ["lib.rs"],
        edition = "2024",
        rustc_env = select({
            "@platforms//os:fuchsia": {
                "CARGO_PKG_NAME": "selected_dylib_pkg_fuchsia",
                "EXTRA_SELECT_ENV": "override_fuchsia",
            },
            "//conditions:default": {
                "CARGO_PKG_NAME": "selected_dylib_pkg",
                "EXTRA_SELECT_ENV": "override",
            },
        }),
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    rustc_dylib(
        name = "boundary_dylib_select_default_pkg_name",
        srcs = ["lib.rs"],
        edition = "2024",
        rustc_env = select({
            "@platforms//os:fuchsia": {"EXTRA_SELECT_ENV": "preserved_fuchsia"},
            "//conditions:default": {"EXTRA_SELECT_ENV": "preserved"},
        }),
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    _dylib_cargo_pkg_name_test(
        name = "dylib_default_cargo_pkg_name_test",
        expected_pkg_name = "boundary_dylib",
        target_under_test = ":boundary_dylib.dylib",
    )

    _dylib_cargo_pkg_name_test(
        name = "dylib_override_cargo_pkg_name_test",
        expected_pkg_name = "custom_dylib_pkg",
        target_under_test = ":boundary_dylib_custom_pkg_name.dylib",
    )

    _dylib_cargo_pkg_name_test(
        name = "dylib_select_override_cargo_pkg_name_test",
        expected_extra_env = select({
            "@platforms//os:fuchsia": {"EXTRA_SELECT_ENV": "override_fuchsia"},
            "//conditions:default": {"EXTRA_SELECT_ENV": "override"},
        }),
        expected_pkg_name = select({
            "@platforms//os:fuchsia": "selected_dylib_pkg_fuchsia",
            "//conditions:default": "selected_dylib_pkg",
        }),
        target_under_test = ":boundary_dylib_select_override_pkg_name.dylib",
    )

    _dylib_cargo_pkg_name_test(
        name = "dylib_select_default_cargo_pkg_name_test",
        expected_extra_env = select({
            "@platforms//os:fuchsia": {"EXTRA_SELECT_ENV": "preserved_fuchsia"},
            "//conditions:default": {"EXTRA_SELECT_ENV": "preserved"},
        }),
        expected_pkg_name = "boundary_dylib_select_default_pkg_name",
        target_under_test = ":boundary_dylib_select_default_pkg_name.dylib",
    )

    rust_clippy(
        name = "dylib_boundary_rust_clippy",
        visibility = ["//visibility:private"],
        deps = [":dylib_default"],
    )

    _dylib_boundary_rust_clippy_rule_test(
        name = "dylib_boundary_rust_clippy_rule_test",
        target_under_test = ":dylib_boundary_rust_clippy",
        visibility = ["//visibility:private"],
    )

    rust_clippy_test(
        name = "dylib_boundary_rust_clippy_test",
        targets = [":dylib_default"],
        visibility = ["//visibility:private"],
    )

    _dynamic_only_additional_input_dep(
        name = "dylib_as_needed_stub_dep",
        additional_input = "staticlib_shared_dep.cc",
        interface_library = ":dylib_shared_cc_so",
        visibility = ["//visibility:private"],
    )

    rustc_dylib(
        name = "boundary_dylib_with_dynamic_additional_inputs",
        srcs = ["lib.rs"],
        build_flags = [":dylib_local_link_inputs"],
        edition = "2024",
        link_deps = [":dylib_static_cc_dep"],
        public_deps = [":dylib_as_needed_stub_dep"],
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    _dylib_boundary_dynamic_additional_inputs_test(
        name = "dylib_boundary_dynamic_additional_inputs_test",
        expected_additional_input = "staticlib_shared_dep.cc",
        target_under_test = ":boundary_dylib_with_dynamic_additional_inputs",
        visibility = ["//visibility:private"],
    )
    native.test_suite(
        name = name,
        visibility = ["//visibility:private"],
        tests = [
            ":dylib_boundary_clippy_disabled_test",
            ":dylib_boundary_clippy_enabled_test",
            ":dylib_boundary_dynamic_additional_inputs_test",
            ":dylib_boundary_providers_test",
            ":dylib_boundary_rust_clippy_rule_test",
            ":dylib_boundary_rust_clippy_test",
            ":dylib_default_cargo_pkg_name_test",
            ":dylib_dependent_binary_link_args_test",
            ":dylib_override_cargo_pkg_name_test",
            ":dylib_select_default_cargo_pkg_name_test",
            ":dylib_select_override_cargo_pkg_name_test",
        ],
    )
