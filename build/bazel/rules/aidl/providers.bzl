# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Providers for AIDL Bazel rules and macros."""

visibility([
    "//build/bazel/rules/aidl/...",
    "//src/...",
    "//vendor/...",
])

AidlLibraryInfo = provider(
    doc = "Metadata and sources for an `aidl()` library.",
    fields = {
        "name": "Target name of the AIDL library.",
        "bases": "List of AIDL base directory strings as passed to the target.",
        "include_bases": "List of AIDL import-only search directory strings as passed to the target.",
        "parcelables": "Depset of parcelable `.aidl` `File`s.",
        "interfaces": "Depset of interface `.aidl` `File`s.",
        "transitive_aidl_files": "Depset of direct and transitive `.aidl` `File`s.",
        "stability": "Optional stability requirement string (e.g. `\"vintf\"`).",
        "structured": "Whether structured AIDL is enabled.",
        "version": "Optional AIDL version string.",
    },
)

AidlGenInfo = provider(
    doc = "Outputs and metadata produced by `_aidl_gen` for a single backend.",
    fields = {
        "headers": "Depset of generated C++ header `File`s.",
        "sources": "Depset of generated C++ source `File`s.",
        "rust_files": "Depset of generated Rust source `File`s.",
        "aidl_package_file": "Generated `aidl_package` metadata `File`.",
        "aidl_bases_file": "Generated `aidl_bases` metadata `File`.",
        "aidl_rust_glue_args_file": "Generated `aidl_rust_glue_args` metadata `File`.",
        "transitive_aidl_files": "Depset of `.aidl`, `.hash`, and metadata `File`s required by downstream AIDL compilation.",
    },
)
