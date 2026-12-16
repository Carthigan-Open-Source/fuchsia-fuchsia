# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines the fx_packaged_binary rule for wrapping C++ and Rust binaries and shared objects.

`fx_packaged_binary` wraps a C++ or Rust executable binary or shared library /
DSO (e.g. `fx_cc_binary`, `rustc_binary`, `rustc_cdylib`, `rustc_dylib`,
`fuchsia_cc_dso`, `fuchsia_rust_dso`) so it can be packaged into a Fuchsia
package by providing the necessary providers and runtime shared libraries.

`fx_packaged_binary` must be used instead of the underlying binary rule when the
binary or shared object needs to be included in a Fuchsia package.
"""

load(
    "@fuchsia_rules_common//:utils.bzl",
    "get_runfiles_shared_lib_binary_info",
    "make_resource_struct",
)
load(
    "@fuchsia_rules_common//debug_symbols:debug_symbols.bzl",
    "merge_debug_symbol_infos",
)
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
    "FuchsiaUnstrippedBinariesInfo",
    "FuchsiaUnstrippedBinaryInfo",
    "make_fuchsia_unstripped_binary_info",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "CurrentVariantPackagingInfo",
    "FuchsiaPackageResourcesInfo",
    "PackagedRuntimeInfo",
    "TransitionedBinaryInfo",
)
load("@rules_cc//cc/common:debug_package_info.bzl", "DebugPackageInfo")
load("@rules_rust//rust:defs.bzl", "rust_common")
load(":providers.bzl", "PackagedBinaryInfo")

def _get_rust_runtime_shared_libraries(binary):
    """Returns the shared libraries a Rust executable links against at runtime.

    On Bazel 8 (`< 9.0.0-pre.20250911`), `@rules_cc`'s
    `@cc_compatibility_proxy//:proxy.bzl` (`rules_cc+/cc/extensions.bzl`)
    aliases `cc_import` to `native.cc_import`, whose built-in implementation
    (`builtins_bzl/common/cc/cc_import.bzl`) returns `[merged_cc_info]` with no
    `DefaultInfo` runfiles. In addition, `@rules_rust` (`rustc.bzl`) only adds
    shared libraries from `CcInfo` to runfiles for `bin`/`cdylib`/`dylib`/
    `staticlib` targets and only inspects the target's own `deps` and
    `link_deps`. As a result, shared libraries reached through an `rlib`'s
    `link_deps` in a `rust_test(crate = ...)` are linked (via `DepInfo`) but
    missing from the test binary's runfiles, and the test fails to load on
    device with `Error loading shared library lib<name>.so: ZX_ERR_NOT_FOUND`.

    `DepInfo.transitive_noncrates` contains every native library that rustc
    linked into the executable, so collect the shared libraries from there.
    These are the same `File` objects that @rules_rust adds to runfiles for
    executables' direct dependencies, so they deduplicate when merged.

    Args:
        binary: The binary target.

    Returns:
        A list of shared library `File`s.
    """
    if rust_common.dep_info not in binary:
        return []
    return [
        library.dynamic_library
        for linker_input in binary[rust_common.dep_info].transitive_noncrates.to_list()
        for library in linker_input.libraries
        if library.dynamic_library and not (library.static_library or library.pic_static_library)
    ]

def _fx_packaged_binary_impl(ctx):
    binary_outputs = ctx.attr.binary.files.to_list()
    if len(binary_outputs) != 1:
        fail("Expected exactly 1 native output for %s" % ctx.attr.binary)

    target_in = binary_outputs[0]

    # If the binary is wrapped by a transition rule (e.g., for `transitive_features`
    # or `exclude_toolchain_tags`), `DefaultInfo.files` on executable wrappers is a
    # symlink in the outer configuration, whereas `TransitionedBinaryInfo` exposes
    # the post-transition inner target and its `CurrentVariantPackagingInfo`.
    packaging_info = ctx.attr._default_variant_packaging_info[CurrentVariantPackagingInfo]
    inner_binary = ctx.attr.binary
    if TransitionedBinaryInfo in ctx.attr.binary:
        transitioned_info = ctx.attr.binary[TransitionedBinaryInfo]
        inner_binary = transitioned_info.binary
        if transitioned_info.packaging_info:
            packaging_info = transitioned_info.packaging_info

    shared_lib_dest = packaging_info.shared_lib_dest
    common_data = packaging_info.common_data
    clang_debug_symbols = packaging_info.clang_debug_symbols

    if DebugPackageInfo in inner_binary:
        unstripped_file = inner_binary[DebugPackageInfo].unstripped_file
    elif rust_common.crate_info in inner_binary:
        unstripped_file = inner_binary[rust_common.crate_info].output
    elif rust_common.test_crate_info in inner_binary:
        unstripped_file = inner_binary[rust_common.test_crate_info].crate.output
    else:
        unstripped_file = inner_binary[DefaultInfo].files.to_list()[0]

    runfiles_shared_libs = get_runfiles_shared_lib_binary_info(
        # TODO(https://fxbug.dev/532024842): Consider collecting from @rules_cc providers instead.
        runfiles = inner_binary[DefaultInfo].default_runfiles.merge(
            ctx.runfiles(files = _get_rust_runtime_shared_libraries(inner_binary)),
        ),
        shared_lib_dest = shared_lib_dest,
        exclude_libs = [
            target_in.basename,
            unstripped_file.basename,
        ],
    )

    # The prebuilt libstd is packaged below as a resource with its prebuilt
    # debug symbols, so keep it out of the shared libraries that are stripped
    # and need debug files from the build.
    libstd_basenames = [f.basename for f in packaging_info.rust_libstd_dist]
    links_rust_libstd = any([
        lib.unstripped_file.basename in libstd_basenames
        for lib in runfiles_shared_libs
    ])
    linked_shared_libs = [
        lib
        for lib in runfiles_shared_libs
        if lib.unstripped_file.basename not in libstd_basenames
    ]

    unstripped_binaries = [
        make_fuchsia_unstripped_binary_info(
            dest = ctx.attr.install_root + ctx.attr.binary_name,
            unstripped_file = unstripped_file,
        ),
    ] + linked_shared_libs

    common_resources = []
    common_unstripped = []
    resources = []
    debug_symbol_infos = [clang_debug_symbols] if clang_debug_symbols else []
    for dep in common_data:
        if FuchsiaUnstrippedBinaryInfo in dep:
            common_unstripped.append(dep[FuchsiaUnstrippedBinaryInfo])
        if FuchsiaUnstrippedBinariesInfo in dep:
            common_unstripped.extend(dep[FuchsiaUnstrippedBinariesInfo].binaries)
        if FuchsiaPackageResourcesInfo in dep:
            common_resources.extend(dep[FuchsiaPackageResourcesInfo].resources)
        if FuchsiaDebugSymbolInfo in dep:
            debug_symbol_infos.append(dep[FuchsiaDebugSymbolInfo])

    # Rust binaries are linked against a dynamic libstd, so the prebuilt
    # libstd.so has to travel with them into the package. This is the Bazel
    # equivalent of GN adding //build/toolchain/runtime:shared-rust-libstd-deps
    # to every Rust target built with -Cprefer-dynamic.
    #
    # This is keyed off CrateInfo / TestCrateInfo / CrateGroupInfo rather than
    # an attribute so that callers do not have to declare what language their
    # binary or shared library is written in, and so that C++ packages never
    # pick up an unnecessary copy of libstd. (`rust_binary` / `rust_test`
    # provide `CrateInfo`; `rust_shared_library` / `rustc_cdylib` provide
    # `TestCrateInfo`; `rustc_dylib` provides `CrateGroupInfo`.) C/C++ binaries
    # that link a `rustc_staticlib()` with `dynamic_libstd` have libstd in
    # their runfiles.
    if (
        links_rust_libstd or
        rust_common.crate_info in inner_binary or
        rust_common.test_crate_info in inner_binary or
        rust_common.crate_group_info in inner_binary
    ):
        resources.extend([
            make_resource_struct(
                src = f,
                dest = shared_lib_dest + "/" + f.basename,
            )
            for f in packaging_info.rust_libstd_dist
        ])
        if (
            packaging_info.rust_debug_symbols_source_search_root != None and
            packaging_info.rust_libstd_debug_build_id != None
        ):
            debug_symbol_infos.append(FuchsiaDebugSymbolInfo(build_id_dirs_mapping = {
                packaging_info.rust_debug_symbols_source_search_root: depset([
                    packaging_info.rust_libstd_debug_build_id,
                ]),
            }))

    extra_providers = []
    if resources:
        extra_providers.append(FuchsiaPackageResourcesInfo(resources = resources))

    return [
        DefaultInfo(files = depset([unstripped_file])),
        merge_debug_symbol_infos(debug_symbol_infos),
        # The wrapped binary is newly built, so stripping and debug symbol extraction are consolidated
        # in fx_package, and this rule only propagates the unstripped binaries.
        FuchsiaUnstrippedBinariesInfo(binaries = unstripped_binaries),
        PackagedRuntimeInfo(
            resources = common_resources,
            unstripped_binaries = common_unstripped,
        ),
        PackagedBinaryInfo(
            linked_shared_lib_dests = [b.dest for b in linked_shared_libs],
        ),
    ] + extra_providers

fx_packaged_binary = rule(
    doc = """Wraps a C++ or Rust executable binary or shared library target so it can be installed in a Fuchsia package.

    `fx_packaged_binary` attaches `FuchsiaUnstrippedBinariesInfo`,
    `PackagedRuntimeInfo`, `PackagedBinaryInfo`, and prebuilt Clang (and Rust,
    when applicable) debug symbols to the underlying native target so the binary
    or shared object and its runtime shared libraries can be installed to their
    corresponding locations in an `fx_package`.
    """,
    implementation = _fx_packaged_binary_impl,
    attrs = {
        "binary_name": attr.string(
            doc = "The name of the binary or shared object generated by `binary` when it is placed in `install_root`",
            mandatory = True,
        ),
        "install_root": attr.string(
            doc = "The path in the package at which the binary will be placed as `binary_name`. Relative to `//pkg`.",
            default = "bin/",
            mandatory = False,
        ),
        "binary": attr.label(
            doc = "The target that generates the executable binary or shared object to be packaged. It will be named `binary_name` in the package.",
            mandatory = True,
            providers = [DefaultInfo],
            cfg = "target",
        ),
        "_default_variant_packaging_info": attr.label(
            doc = "Packaging destinations and runtime resources evaluated in the current configuration for non-transitioned binaries.",
            default = "//build/bazel/rules/packages:current_variant_packaging_info",
            providers = [CurrentVariantPackagingInfo],
        ),
    },
)
