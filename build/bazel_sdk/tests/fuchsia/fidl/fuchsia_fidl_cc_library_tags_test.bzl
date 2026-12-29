# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for generated_cc_hdr and keep_dep tags on C++ FIDL rules."""

load("@bazel_skylib//lib:unittest.bzl", "asserts", "unittest")
load("@rules_fuchsia//fuchsia:defs.bzl", "fuchsia_fidl_hlcpp_library", "fuchsia_fidl_library")
load("@rules_fuchsia//fuchsia/private:fuchsia_fidl_cc_library.bzl", "fuchsia_fidl_cc_library")
load("//test_utils:make_file.bzl", "make_file")

def _tags_test_impl(ctx):
    env = unittest.begin(ctx)
    asserts.equals(env, sorted(ctx.attr.expected_tags), sorted(ctx.attr.actual_tags))
    return unittest.end(env)

_tags_test = unittest.make(
    _tags_test_impl,
    attrs = {
        "actual_tags": attr.string_list(mandatory = True),
        "expected_tags": attr.string_list(mandatory = True),
    },
)

def fuchsia_fidl_cc_library_tags_test_suite(name, visibility = None):
    """Defines tests verifying build_cleaner tags on C++ FIDL rules.

    Args:
        name: Name of the test suite target.
        visibility: Visibility of the test suite target.
    """
    make_file(
        name = "_test_fidl_src",
        filename = "test.fidl",
        content = "library fuchsia.test.example;\n",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    fuchsia_fidl_library(
        name = "_test_fidl",
        library = "fuchsia.test.example",
        srcs = [":_test_fidl_src"],
        cc_bindings = ["cpp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    fuchsia_fidl_hlcpp_library(
        name = "_test_fidl_hlcpp",
        library = ":_test_fidl",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    fuchsia_fidl_cc_library(
        name = "_cross_pkg_cpp",
        library = "@fuchsia_sdk//fidl/fuchsia.io:fuchsia.io",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    fuchsia_fidl_cc_library(
        name = "_cross_pkg_cpp_with_keep_dep",
        library = "@fuchsia_sdk//fidl/fuchsia.io:fuchsia.io",
        tags = ["manual", "keep_dep"],
        visibility = ["//visibility:private"],
    )

    fuchsia_fidl_hlcpp_library(
        name = "_cross_pkg_hlcpp",
        library = "@fuchsia_sdk//fidl/fuchsia.io:fuchsia.io",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_cc_same_package_codegen_tags_test",
        actual_tags = native.existing_rule("_test_fidl_cpp_codegen")["tags"],
        expected_tags = [
            "manual",
            "generated_cc_hdr=fidl/fuchsia.test.example/cpp/*",
            "generated_cc_hdr=fidl/fuchsia.test.example/cpp/driver/*",
        ],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_cc_same_package_impl_tags_test",
        actual_tags = native.existing_rule("_test_fidl_cpp_impl")["tags"],
        expected_tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_cc_same_package_lib_tags_test",
        actual_tags = native.existing_rule("_test_fidl_cpp")["tags"],
        expected_tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_hlcpp_same_package_codegen_tags_test",
        actual_tags = native.existing_rule("_test_fidl_hlcpp_codegen")["tags"],
        expected_tags = [
            "manual",
            "generated_cc_hdr=fuchsia/test/example/cpp/*",
        ],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_hlcpp_same_package_impl_tags_test",
        actual_tags = native.existing_rule("_test_fidl_hlcpp_impl")["tags"],
        expected_tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_hlcpp_same_package_lib_tags_test",
        actual_tags = native.existing_rule("_test_fidl_hlcpp")["tags"],
        expected_tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_cc_cross_package_codegen_tags_test",
        actual_tags = native.existing_rule("_cross_pkg_cpp_codegen")["tags"],
        expected_tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_cc_cross_package_impl_tags_test",
        actual_tags = native.existing_rule("_cross_pkg_cpp_impl")["tags"],
        expected_tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_cc_cross_package_lib_tags_test",
        actual_tags = native.existing_rule("_cross_pkg_cpp")["tags"],
        expected_tags = ["manual", "keep_dep"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_cc_cross_package_keep_dep_impl_tags_test",
        actual_tags = native.existing_rule("_cross_pkg_cpp_with_keep_dep_impl")["tags"],
        expected_tags = ["manual", "keep_dep"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_cc_cross_package_keep_dep_dedup_test",
        actual_tags = native.existing_rule("_cross_pkg_cpp_with_keep_dep")["tags"],
        expected_tags = ["manual", "keep_dep"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_hlcpp_cross_package_codegen_tags_test",
        actual_tags = native.existing_rule("_cross_pkg_hlcpp_codegen")["tags"],
        expected_tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_hlcpp_cross_package_impl_tags_test",
        actual_tags = native.existing_rule("_cross_pkg_hlcpp_impl")["tags"],
        expected_tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _tags_test(
        name = "fidl_hlcpp_cross_package_lib_tags_test",
        actual_tags = native.existing_rule("_cross_pkg_hlcpp")["tags"],
        expected_tags = ["manual", "keep_dep"],
        visibility = ["//visibility:private"],
    )

    native.test_suite(
        name = name,
        tests = [
            ":fidl_cc_same_package_codegen_tags_test",
            ":fidl_cc_same_package_impl_tags_test",
            ":fidl_cc_same_package_lib_tags_test",
            ":fidl_hlcpp_same_package_codegen_tags_test",
            ":fidl_hlcpp_same_package_impl_tags_test",
            ":fidl_hlcpp_same_package_lib_tags_test",
            ":fidl_cc_cross_package_codegen_tags_test",
            ":fidl_cc_cross_package_impl_tags_test",
            ":fidl_cc_cross_package_lib_tags_test",
            ":fidl_cc_cross_package_keep_dep_impl_tags_test",
            ":fidl_cc_cross_package_keep_dep_dedup_test",
            ":fidl_hlcpp_cross_package_codegen_tags_test",
            ":fidl_hlcpp_cross_package_impl_tags_test",
            ":fidl_hlcpp_cross_package_lib_tags_test",
        ],
        visibility = visibility,
    )
