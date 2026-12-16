# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines the current_variant_packaging_info rule and macro."""

load("@fuchsia_rules_common//debug_symbols:providers.bzl", "FuchsiaDebugSymbolInfo")
load(
    "@fuchsia_rules_common//packages:clang_package_resources.bzl",
    "get_variant_dest_select_map",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "CurrentVariantPackagingInfo",
)

visibility("private")

def _current_variant_packaging_info_impl(ctx):
    return [
        CurrentVariantPackagingInfo(
            shared_lib_dest = ctx.attr.shared_lib_dest,
            common_data = ctx.attr.common_data,
            clang_debug_symbols = ctx.attr.clang_debug_symbols,
            rust_libstd_dist = ctx.files.rust_libstd_dist,
            rust_libstd_debug_build_id = ctx.file.rust_libstd_debug_build_id,
            rust_debug_symbols_source_search_root = ctx.file.rust_debug_symbols_source_search_root,
        ),
    ]

_current_variant_packaging_info = rule(
    doc = "Evaluates packaging destinations and runtime resources in the active build configuration.",
    implementation = _current_variant_packaging_info_impl,
    attrs = {
        "shared_lib_dest": attr.string(
            doc = "The install path of shared libraries, relative to //pkg.",
            mandatory = True,
        ),
        "common_data": attr.label_list(
            doc = "Targets providing shared object files needed by all Fuchsia binaries at runtime.",
            default = [],
        ),
        "clang_debug_symbols": attr.label(
            doc = "Prebuilt Clang debug symbols.",
            default = None,
            providers = [FuchsiaDebugSymbolInfo],
        ),
        "rust_libstd_dist": attr.label_list(
            doc = "Prebuilt dynamic Rust standard library, needed by Rust binaries at runtime.",
            default = [],
            allow_files = True,
        ),
        "rust_libstd_debug_build_id": attr.label(
            doc = "Prebuilt Rust runtime debug symbols, as a .build-id directory.",
            default = None,
            allow_single_file = True,
        ),
        "rust_debug_symbols_source_search_root": attr.label(
            doc = "A file in the directory used to look up sources for the Rust runtime debug symbols.",
            default = None,
            allow_single_file = True,
        ),
    },
)

def _current_variant_packaging_info_macro_impl(name, visibility):
    _current_variant_packaging_info(
        name = name,
        shared_lib_dest = select(get_variant_dest_select_map("@prebuilt_clang//")),
        common_data = select({
            "@platforms//os:fuchsia": [
                "@fuchsia_platform_sysroot//:sysroot_library_dist",
                "//build/bazel/toolchains/clang:libcxx_resources",
                "//build/bazel/toolchains/clang:sanitizer_resources",
            ],
            "//conditions:default": [],
        }),
        clang_debug_symbols = select({
            "@platforms//os:fuchsia": "//build/bazel/toolchains/clang:debug_symbols",
            "//conditions:default": None,
        }),
        rust_libstd_dist = select({
            "@platforms//os:fuchsia": ["//build/bazel/toolchains/rust:libstd_dist"],
            "//conditions:default": [],
        }),
        rust_libstd_debug_build_id = select({
            "@platforms//os:fuchsia": "//build/bazel/toolchains/rust:libstd_debug_build_id",
            "//conditions:default": None,
        }),
        rust_debug_symbols_source_search_root = select({
            "@platforms//os:fuchsia": "//build/bazel/toolchains/rust:debug_symbols_source_search_root",
            "//conditions:default": None,
        }),
        visibility = visibility,
    )

current_variant_packaging_info = macro(
    doc = "Instantiates a current_variant_packaging_info rule target configured for the current variant.",
    implementation = _current_variant_packaging_info_macro_impl,
)
