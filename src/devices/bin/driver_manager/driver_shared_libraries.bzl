# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule for bundling driver runtime shared libraries into Fuchsia packages."""

load("@fuchsia_rules_common//:utils.bzl", "make_resource_struct")
load(
    "@fuchsia_rules_common//debug_symbols:debug_symbols.bzl",
    "merge_debug_symbol_infos",
)
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
    "FuchsiaUnstrippedBinariesInfo",
    "make_fuchsia_unstripped_binary_info",
)
load(
    "@fuchsia_rules_common//packages:clang_package_resources.bzl",
    "get_variant_dest_select_map",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

visibility("private")

def _driver_shared_libraries_impl(ctx):
    shared_lib_dest = ctx.attr.shared_lib_dest
    file_depsets = []
    linker_input_depsets = []

    for dep in ctx.attr.deps:
        if dep.files:
            file_depsets.append(dep.files)
        elif CcInfo in dep:
            # Targets backed by raw cc_import (such as crypto-shared) leave
            # DefaultInfo.files empty and expose the .so via linking_context.
            linker_input_depsets.append(dep[CcInfo].linking_context.linker_inputs)

    unstripped_binaries = []
    for f in depset(transitive = file_depsets).to_list():
        if f.basename.endswith(".so") or ".so." in f.basename:
            unstripped_binaries.append(
                make_fuchsia_unstripped_binary_info(
                    dest = shared_lib_dest + "/" + f.basename,
                    unstripped_file = f,
                ),
            )

    for linker_input in depset(transitive = linker_input_depsets).to_list():
        for lib in linker_input.libraries:
            if lib.dynamic_library and not (lib.static_library or lib.pic_static_library):
                unstripped_binaries.append(
                    make_fuchsia_unstripped_binary_info(
                        dest = shared_lib_dest + "/" + lib.dynamic_library.basename,
                        unstripped_file = lib.dynamic_library,
                    ),
                )

    resources = [
        make_resource_struct(
            src = f,
            dest = shared_lib_dest + "/" + f.basename,
        )
        for f in ctx.files._rust_libstd_dist
    ]

    debug_symbol_infos = [
        FuchsiaDebugSymbolInfo(build_id_dirs_mapping = {
            ctx.file._rust_debug_symbols_source_search_root: depset([
                ctx.file._rust_libstd_debug_build_id,
            ]),
        }),
    ]
    merged_debug = merge_debug_symbol_infos(debug_symbol_infos)

    return [
        DefaultInfo(),
        merged_debug,
        FuchsiaPackageResourcesInfo(resources = resources),
        FuchsiaUnstrippedBinariesInfo(binaries = unstripped_binaries),
    ]

_driver_shared_libraries_rule = rule(
    doc = "Collects shared libraries used by drivers at runtime for packaging into fx_package() or fx_component().",
    implementation = _driver_shared_libraries_impl,
    attrs = {
        "deps": attr.label_list(
            doc = "Shared library targets to package into lib/.",
            mandatory = True,
        ),
        "shared_lib_dest": attr.string(
            doc = "Destination directory for shared libraries in the package.",
            mandatory = True,
        ),
        "_rust_libstd_dist": attr.label(
            default = "//build/bazel/toolchains/rust:libstd_dist",
            allow_files = True,
        ),
        "_rust_libstd_debug_build_id": attr.label(
            default = "//build/bazel/toolchains/rust:libstd_debug_build_id",
            allow_single_file = True,
        ),
        "_rust_debug_symbols_source_search_root": attr.label(
            default = "//build/bazel/toolchains/rust:debug_symbols_source_search_root",
            allow_single_file = True,
        ),
    },
    provides = [
        FuchsiaDebugSymbolInfo,
        FuchsiaPackageResourcesInfo,
        FuchsiaUnstrippedBinariesInfo,
    ],
)

def _driver_shared_libraries_bundle_impl(
        name,
        visibility,
        target_compatible_with,
        **kwargs):
    if target_compatible_with == None:
        target_compatible_with = ["@platforms//os:fuchsia"]
    _driver_shared_libraries_rule(
        name = name,
        shared_lib_dest = select(get_variant_dest_select_map("@prebuilt_clang//")),
        target_compatible_with = target_compatible_with,
        visibility = visibility,
        **kwargs
    )

driver_shared_libraries_bundle = macro(
    doc = "Defines a runtime shared library bundle usable in fx_package(resources) or fx_component(deps).",
    implementation = _driver_shared_libraries_bundle_impl,
    inherit_attrs = _driver_shared_libraries_rule,
    attrs = {
        "shared_lib_dest": None,
    },
)
