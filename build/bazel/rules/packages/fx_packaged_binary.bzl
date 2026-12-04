# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines the fx_packaged_binary rule for wrapping C++ and Rust binaries and shared objects.

`fx_packaged_binary` wraps a C++ or Rust executable binary or shared library /
DSO (e.g. `rustc_cdylib`, `fuchsia_cc_dso`, `fuchsia_rust_dso`) so it can be
packaged into a Fuchsia package by providing the necessary providers and data
files.

`fx_packaged_binary` must be used instead of the underlying binary rule
(e.g., `fx_cc_binary`, `rustc_binary`, `rustc_cdylib`, `fuchsia_cc_dso`,
`fuchsia_rust_dso`) when the binary or shared object needs to be included in a
Fuchsia package.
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
    "make_fuchsia_unstripped_binary_info",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
    "PackagedRuntimeInfo",
)
load("@rules_cc//cc/common:debug_package_info.bzl", "DebugPackageInfo")
load("@rules_rust//rust:defs.bzl", "rust_common")
load(":providers.bzl", "BinaryRuntimeInfo")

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

    # If the binary is wrapped by a transition rule (e.g., for `transitive_features`),
    # `DefaultInfo.files` contains an executable symlink in the outer configuration,
    # whereas the actual unstripped ELF binary is exposed via `DebugPackageInfo` (C++)
    # or `CrateInfo` / `TestCrateInfo` (Rust) and is what `collect_debug_symbols_manifest_aspect` records.
    if DebugPackageInfo in ctx.attr.binary:
        unstripped_file = ctx.attr.binary[DebugPackageInfo].unstripped_file
    elif rust_common.crate_info in ctx.attr.binary:
        unstripped_file = ctx.attr.binary[rust_common.crate_info].output
    elif rust_common.test_crate_info in ctx.attr.binary:
        unstripped_file = ctx.attr.binary[rust_common.test_crate_info].crate.output
    else:
        unstripped_file = target_in

    runtime_info = (
        ctx.attr.binary[BinaryRuntimeInfo] if BinaryRuntimeInfo in ctx.attr.binary else ctx.attr._default_runtime_info[BinaryRuntimeInfo]
    )
    shared_lib_dest = runtime_info.shared_lib_dest
    common_resources = list(runtime_info.resources)
    common_unstripped = list(runtime_info.unstripped_binaries)

    unstripped_binaries = [
        make_fuchsia_unstripped_binary_info(
            dest = ctx.attr.install_root + ctx.attr.binary_name,
            unstripped_file = unstripped_file,
        ),
    ] + get_runfiles_shared_lib_binary_info(
        # TODO(https://fxbug.dev/532024842): Consider collecting from @rules_cc providers instead.
        runfiles = ctx.attr.binary[DefaultInfo].default_runfiles.merge(
            ctx.runfiles(files = _get_rust_runtime_shared_libraries(ctx.attr.binary)),
        ),
        shared_lib_dest = shared_lib_dest,
        exclude_libs = [
            target_in.basename,
            unstripped_file.basename,
        ],
    )

    # Prebuilt debug symbols are propagated directly because they are already
    # generated. Only one FuchsiaDebugSymbolInfo may be returned, so they are
    # collected here and merged below.
    debug_symbol_infos = [ctx.attr._clang_debug_symbols]

    extra_providers = []

    # Rust binaries are linked against a dynamic libstd, so the prebuilt
    # libstd.so has to travel with them into the package. This is the Bazel
    # equivalent of GN adding //build/toolchain/runtime:shared-rust-libstd-deps
    # to every Rust target built with -Cprefer-dynamic.
    #
    # This is keyed off CrateInfo / TestCrateInfo rather than an attribute so
    # that callers do not have to declare what language their binary or cdylib
    # is written in, and so that C++ packages never pick up an unnecessary copy
    # of libstd. (`rust_binary` / `rust_test` provide `CrateInfo`;
    # `rust_shared_library` / `rustc_cdylib` provide `TestCrateInfo`.)
    if rust_common.crate_info in ctx.attr.binary or rust_common.test_crate_info in ctx.attr.binary:
        extra_providers.append(FuchsiaPackageResourcesInfo(resources = [
            make_resource_struct(
                src = f,
                dest = shared_lib_dest + "/" + f.basename,
            )
            for f in ctx.files._rust_libstd_dist
        ]))
        debug_symbol_infos.append(FuchsiaDebugSymbolInfo(build_id_dirs_mapping = {
            ctx.file._rust_debug_symbols_source_search_root: depset([
                ctx.file._rust_libstd_debug_build_id,
            ]),
        }))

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
    ] + extra_providers

fx_packaged_binary = rule(
    doc = """Wraps a C++ or Rust executable binary or shared library target so it can be installed in a Fuchsia package.

    `fx_packaged_binary` attaches `FuchsiaUnstrippedBinariesInfo`, `PackagedRuntimeInfo`,
    and prebuilt Clang (and Rust, when applicable) debug symbols to the underlying
    native target so the binary or shared object and its runtime shared libraries
    can be installed to their corresponding locations in an `fx_package`.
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
        "_default_runtime_info": attr.label(
            doc = "Fallback BinaryRuntimeInfo target evaluated in the outer configuration when `binary` does not provide `BinaryRuntimeInfo`. Ignored by collection aspects and merged directly into `PackagedRuntimeInfo`.",
            default = "//build/bazel/rules/packages:binary_runtime_info",
            providers = [BinaryRuntimeInfo],
        ),
        "_clang_debug_symbols": attr.label(
            doc = "Prebuilt Clang debug symbols.",
            default = "//build/bazel/toolchains/clang:debug_symbols",
            providers = [FuchsiaDebugSymbolInfo],
        ),
        "_rust_libstd_dist": attr.label(
            doc = "Prebuilt dynamic Rust standard library, needed by Rust binaries at runtime.",
            default = "//build/bazel/toolchains/rust:libstd_dist",
            allow_files = True,
        ),
        "_rust_libstd_debug_build_id": attr.label(
            doc = "Prebuilt Rust runtime debug symbols, as a .build-id directory.",
            default = "//build/bazel/toolchains/rust:libstd_debug_build_id",
            allow_single_file = True,
        ),
        "_rust_debug_symbols_source_search_root": attr.label(
            doc = "A file in the directory used to look up sources for the Rust runtime debug symbols.",
            default = "//build/bazel/toolchains/rust:debug_symbols_source_search_root",
            allow_single_file = True,
        ),
    },
)
