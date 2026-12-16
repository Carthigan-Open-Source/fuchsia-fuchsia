# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Providers for Fuchsia packages."""

FuchsiaPackageInfo = provider(
    doc = "Contains information about a Fuchsia package.",
    fields = {
        "fuchsia_cpu": "The target CPU specified when building this package in Fuchsia format (x64, arm64, riscv64)",
        "package_manifest": "JSON package manifest file representing the Fuchsia package.",
        "package_name": "The name of the package",
        "far_file": "The far archive",
        "meta_far": "The meta.far file",
        "files": "A list of all files that compose this package, including the manifest, meta.far, and any subpackage files",
        "build_id_dirs": "Directories containing the debug symbols",
        "packaged_components": "A list of all the components in the form of FuchsiaPackagedComponentInfo structs",
        "package_resources": "A list of resources added to this package",
    },
)

FuchsiaPackageResourcesInfo = provider(
    doc = "Contains a collection of resources to include in a package",
    fields = {
        "resources": "A list of structs containing the src and dest of the resource",
    },
)

FuchsiaCollectedPackageResourcesInfo = provider(
    doc = """A provider which represents a package resource and all of its transitive resources.

    This provider should not be directly created. If a rule wants to expose a set
    of resources it should create a FuchsiaPackageResourcesInfo provider instead.
    """,
    fields = {
        "collected_resources": "A depset containing the direct and transitive resources",
    },
)

FuchsiaDriverToolInfo = provider(
    doc = "A provider which contains information about a driver tool.",
    fields = {
        "tool_path": "A tool's binary package-relative path (e.g. 'bin/tool').",
    },
)

FuchsiaStructuredConfigInfo = provider(
    doc = "A provider which contains the generated cvf for structured configs.",
    fields = {
        "cvf_source": "The generated cvf",
        "cvf_dest": "The location where the cvf is stored within a fuchsia package archive.",
    },
)
PackagedRuntimeInfo = provider(
    doc = "Common runtime resources and unstripped binaries attached to a packaged binary target for package and debug-symbol collection aspects without polluting `FuchsiaUnstrippedBinariesInfo`.",
    fields = {
        "resources": "List of resource structs (e.g. libc++ and sanitizer runtime resources).",
        "unstripped_binaries": "List of FuchsiaUnstrippedBinaryInfo structs (e.g. sysroot ld.so.1).",
    },
)

CurrentVariantPackagingInfo = provider(
    doc = "Carries post-transition runtime shared library destination, common runtime dependencies, and Clang/Rust debug symbols.",
    fields = {
        "shared_lib_dest": "String install path for runtime shared libraries relative to //pkg (e.g. 'lib' or 'lib/asan').",
        "common_data": "List of Target values providing runtime shared libraries/resources (sysroot_library_dist, libcxx_resources, sanitizer_resources).",
        "clang_debug_symbols": "Optional Target providing FuchsiaDebugSymbolInfo for prebuilt Clang libraries.",
        "rust_libstd_dist": "List of File values for the prebuilt dynamic Rust standard library.",
        "rust_libstd_debug_build_id": "Optional File directory containing prebuilt Rust runtime .build-id debug symbols.",
        "rust_debug_symbols_source_search_root": "Optional File identifying the source search root for Rust runtime debug symbols.",
    },
)

TransitionedBinaryInfo = provider(
    doc = "Attached by *_apply_transitive_features rules to expose the inner post-transition binary target and post-transition packaging metadata.",
    fields = {
        "binary": "The inner Target built in the transitioned build configuration.",
        "packaging_info": "Optional CurrentVariantPackagingInfo evaluated in the transitioned build configuration.",
    },
)
