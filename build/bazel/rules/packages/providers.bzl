# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Providers for in-tree Fuchsia package rules."""

visibility([
    "//build/bazel/rules/cc/...",
    "//build/bazel/rules/packages/...",
])

BinaryRuntimeInfo = provider(
    doc = "Runtime library destination and common runtime resources evaluated in a binary's build configuration.",
    fields = {
        "shared_lib_dest": "String install path for runtime shared libraries (e.g. 'lib' or 'lib/asan').",
        "resources": "List of resource structs (e.g. libc++ and sanitizer runtime resources).",
        "unstripped_binaries": "List of FuchsiaUnstrippedBinaryInfo structs (e.g. sysroot ld.so.1).",
    },
)
