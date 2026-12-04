# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule capturing Fuchsia binary runtime library destination and common runtime data.

Used by `fx_cc_binary()` under a feature transition and as the default runtime
info target for `fx_packaged_binary()` so transitioned binaries (such as
`disable_instrumentation = True`) are packaged with the shared library
destination (`lib/` vs `lib/asan/`) and sysroot/Clang runtime libraries from
their inner transitioned configuration rather than the outer package
configuration.
"""

load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaUnstrippedBinariesInfo",
    "FuchsiaUnstrippedBinaryInfo",
)
load(
    "@fuchsia_rules_common//packages:clang_package_resources.bzl",
    "get_variant_dest_select_map",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load(":providers.bzl", "BinaryRuntimeInfo")

visibility("private")

def _fx_binary_runtime_info_impl(ctx):
    resources = []
    unstripped_binaries = []
    for dep in ctx.attr.common_data:
        if FuchsiaPackageResourcesInfo in dep:
            resources.extend(dep[FuchsiaPackageResourcesInfo].resources)
        if FuchsiaUnstrippedBinariesInfo in dep:
            unstripped_binaries.extend(dep[FuchsiaUnstrippedBinariesInfo].binaries)
        if FuchsiaUnstrippedBinaryInfo in dep:
            unstripped_binaries.append(dep[FuchsiaUnstrippedBinaryInfo])

    return [
        BinaryRuntimeInfo(
            shared_lib_dest = ctx.attr.shared_lib_dest,
            resources = resources,
            unstripped_binaries = unstripped_binaries,
        ),
    ]

_fx_binary_runtime_info = rule(
    doc = "Captures BinaryRuntimeInfo for the active build configuration.",
    implementation = _fx_binary_runtime_info_impl,
    provides = [BinaryRuntimeInfo],
    attrs = {
        "shared_lib_dest": attr.string(
            doc = "The install path of shared libraries in the current configuration.",
            mandatory = True,
        ),
        "common_data": attr.label_list(
            doc = "Common Fuchsia binary runtime targets in the current configuration.",
            providers = [
                [FuchsiaUnstrippedBinariesInfo],
                [FuchsiaUnstrippedBinaryInfo],
                [FuchsiaPackageResourcesInfo],
            ],
        ),
    },
)

def _fx_binary_runtime_info_macro_impl(name, visibility):
    _fx_binary_runtime_info(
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
        visibility = visibility,
    )

fx_binary_runtime_info = macro(
    doc = "Defines a target providing BinaryRuntimeInfo in the active build configuration.",
    implementation = _fx_binary_runtime_info_macro_impl,
)
