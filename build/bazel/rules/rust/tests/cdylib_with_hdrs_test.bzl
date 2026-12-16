# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for rustc_cdylib(hdrs = ...) provider forwarding."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@bazel_skylib//rules:write_file.bzl", "write_file")
load("@rules_cc//cc:cc_import.bzl", "cc_import")
load("@rules_cc//cc:cc_library.bzl", "cc_library")
load("@rules_cc//cc:cc_shared_library.bzl", "cc_shared_library")
load("@rules_cc//cc:find_cc_toolchain.bzl", "CC_TOOLCHAIN_ATTRS", "find_cc_toolchain", "use_cc_toolchain")
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_rust//rust:defs.bzl", "rust_common")
load("//build/bazel/rules/rust:rustc_cdylib.bzl", "rustc_cdylib")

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

def _cdylib_with_hdrs_providers_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        CcInfo in target,
        "Expected CcInfo on rustc_cdylib(hdrs=...) target.",
    )
    asserts.true(
        env,
        InstrumentedFilesInfo in target,
        "Expected InstrumentedFilesInfo on rustc_cdylib(hdrs=...) target.",
    )

    direct_headers = [
        f.basename
        for f in target[CcInfo].compilation_context.direct_headers
    ]
    asserts.true(
        env,
        "cdylib_with_hdrs.h" in direct_headers,
        "Expected cdylib_with_hdrs.h in CcInfo direct_headers, got {}.".format(direct_headers),
    )

    linker_inputs = target[CcInfo].linking_context.linker_inputs.to_list()
    cc_static, cc_dynamic = _collect_libs(linker_inputs)
    cc_additional_inputs = [
        f.basename
        for li in linker_inputs
        for f in li.additional_inputs
    ]
    cc_user_link_flags = [
        flag
        for li in linker_inputs
        for flag in li.user_link_flags
    ]
    asserts.false(
        env,
        any(["cdylib_static_public_dep" in name for name in cc_static]),
        "Expected headers' static public_deps not to leak into CcInfo, got {}.".format(cc_static),
    )
    asserts.false(
        env,
        any(["-Wl,-z,relro" in flag for flag in cc_user_link_flags]),
        "Expected headers' user_link_flags not to leak into CcInfo, got {}.".format(cc_user_link_flags),
    )
    asserts.false(
        env,
        any(["dep.cc" in name for name in cc_additional_inputs]),
        "Expected headers' additional_inputs not to leak into CcInfo, got {}.".format(cc_additional_inputs),
    )
    asserts.true(
        env,
        any(["cdylib_shared_public_dep" in name for name in cc_dynamic]),
        "Expected shared public_deps to propagate via cdylib CcInfo, got {}.".format(cc_dynamic),
    )
    asserts.true(
        env,
        any(["libcdylib_with_hdrs.so" == name for name in cc_dynamic]),
        "Expected libcdylib_with_hdrs.so in CcInfo dynamic libs, got {}.".format(cc_dynamic),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_cdylib_with_hdrs_providers_test = analysistest.make(
    _cdylib_with_hdrs_providers_test_impl,
)

def _cdylib_cargo_pkg_name_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    crate = target[rust_common.test_crate_info].crate
    asserts.equals(
        env,
        ctx.attr.expected_pkg_name,
        crate.rustc_env.get("CARGO_PKG_NAME"),
        "Expected CARGO_PKG_NAME={}, got {}.".format(
            ctx.attr.expected_pkg_name,
            crate.rustc_env.get("CARGO_PKG_NAME"),
        ),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_cdylib_cargo_pkg_name_test = analysistest.make(
    _cdylib_cargo_pkg_name_test_impl,
    attrs = {
        "expected_pkg_name": attr.string(mandatory = True),
    },
)

def _cdylib_dynamic_only_additional_input_dep_impl(ctx):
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

_cdylib_dynamic_only_additional_input_dep = rule(
    doc = "Provides a purely dynamic CcInfo LinkerInput with an additional_input (modeling an AS_NEEDED stub wrapper).",
    implementation = _cdylib_dynamic_only_additional_input_dep_impl,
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

def _cdylib_dynamic_additional_inputs_test_impl(ctx):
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
        "Expected purely-dynamic additional_inputs to be preserved in rustc_cdylib CcInfo, got {}.".format(cc_additional_inputs),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_cdylib_dynamic_additional_inputs_test = analysistest.make(
    _cdylib_dynamic_additional_inputs_test_impl,
    attrs = {
        "expected_additional_input": attr.string(mandatory = True),
    },
)

def cdylib_with_hdrs_test_suite(name):
    """Defines fixtures and analysis tests for rustc_cdylib(hdrs = ...).

    Args:
      name: Name of the generated test_suite target.
    """
    write_file(
        name = "cdylib_with_hdrs_header",
        out = "cdylib_with_hdrs.h",
        content = ["// Test header for rustc_cdylib."],
        visibility = ["//visibility:private"],
    )

    cc_library(
        name = "cdylib_static_public_dep",
        srcs = ["dep.cc"],
        additional_linker_inputs = ["dep.cc"],
        linkopts = ["-Wl,-z,relro"],
        visibility = ["//visibility:private"],
    )

    cc_library(
        name = "cdylib_shared_public_impl",
        srcs = ["dep.cc"],
        visibility = ["//visibility:private"],
    )

    cc_shared_library(
        name = "cdylib_shared_public_so",
        shared_lib_name = "libcdylib_shared_public_dep.so",
        visibility = ["//visibility:private"],
        deps = [":cdylib_shared_public_impl"],
    )

    cc_import(
        name = "cdylib_shared_public_dep",
        shared_library = ":cdylib_shared_public_so",
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib_with_hdrs",
        srcs = ["lib.rs"],
        hdrs = [":cdylib_with_hdrs_header"],
        edition = "2024",
        public_deps = [
            ":cdylib_shared_public_dep",
            ":cdylib_static_public_dep",
        ],
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib_with_hdrs_custom_pkg_name",
        srcs = ["lib.rs"],
        hdrs = [":cdylib_with_hdrs_header"],
        edition = "2024",
        rustc_env = {"CARGO_PKG_NAME": "custom_cdylib_pkg"},
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    _cdylib_with_hdrs_providers_test(
        name = "cdylib_with_hdrs_providers_test",
        target_under_test = ":cdylib_with_hdrs",
    )

    _cdylib_cargo_pkg_name_test(
        name = "cdylib_with_hdrs_default_cargo_pkg_name_test",
        expected_pkg_name = "cdylib_with_hdrs",
        target_under_test = ":cdylib_with_hdrs",
    )

    _cdylib_cargo_pkg_name_test(
        name = "cdylib_with_hdrs_override_cargo_pkg_name_test",
        expected_pkg_name = "custom_cdylib_pkg",
        target_under_test = ":cdylib_with_hdrs_custom_pkg_name",
    )

    _cdylib_dynamic_only_additional_input_dep(
        name = "cdylib_as_needed_stub_dep",
        additional_input = "staticlib_shared_dep.cc",
        interface_library = ":cdylib_shared_public_so",
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib_with_dynamic_additional_inputs",
        srcs = ["lib.rs"],
        edition = "2024",
        link_deps = [
            ":cdylib_as_needed_stub_dep",
            ":cdylib_static_public_dep",
        ],
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    rustc_cdylib(
        name = "cdylib_with_hdrs_and_dynamic_additional_inputs",
        srcs = ["lib.rs"],
        hdrs = [":cdylib_with_hdrs_header"],
        edition = "2024",
        public_deps = [
            ":cdylib_as_needed_stub_dep",
            ":cdylib_static_public_dep",
        ],
        rustc_flags = ["-Aunused-crate-dependencies"],
        visibility = ["//visibility:private"],
    )

    _cdylib_dynamic_additional_inputs_test(
        name = "cdylib_dynamic_additional_inputs_test",
        expected_additional_input = "staticlib_shared_dep.cc",
        target_under_test = ":cdylib_with_dynamic_additional_inputs",
        visibility = ["//visibility:private"],
    )

    _cdylib_dynamic_additional_inputs_test(
        name = "cdylib_with_hdrs_dynamic_additional_inputs_test",
        expected_additional_input = "staticlib_shared_dep.cc",
        target_under_test = ":cdylib_with_hdrs_and_dynamic_additional_inputs",
        visibility = ["//visibility:private"],
    )

    native.test_suite(
        name = name,
        tests = [
            ":cdylib_dynamic_additional_inputs_test",
            ":cdylib_with_hdrs_default_cargo_pkg_name_test",
            ":cdylib_with_hdrs_dynamic_additional_inputs_test",
            ":cdylib_with_hdrs_override_cargo_pkg_name_test",
            ":cdylib_with_hdrs_providers_test",
        ],
        visibility = ["//visibility:private"],
    )
