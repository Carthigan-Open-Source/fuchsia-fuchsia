# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Symbolic macro for prebuilt host LLVM libraries."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

visibility("private")

# ASan will report false positives for container overflow detection because
# LLVM is prebuilt without ASan.
_COMMON_DEPS = [
    "//build/config/sanitizers:suppress-asan-container-overflow",
]

def _llvm_host_library_impl(name, visibility):
    fx_cc_library(
        name = name,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = visibility,
        # IDK builds cross-compile host tools (such as //tools/symbolizer) for
        # both linux-x64 and linux-arm64 from an x64 build host. Both the
        # prebuilt static archives (libLLVM*.a) and generated headers
        # (llvm/Config/llvm-config.h) are architecture-specific, so select the
        # prebuilt LLVM repository matching the target host CPU instead of
        # unconditionally linking the build host's @prebuilt_llvm.
        deps = _COMMON_DEPS + select({
            "//build/bazel/platforms:is_linux_arm64": ["@prebuilt_llvm_linux_arm64//:" + name],
            "//build/bazel/platforms:is_linux_x64": ["@prebuilt_llvm_linux_x64//:" + name],
            "//conditions:default": ["@prebuilt_llvm//:" + name],
        }),
    )

llvm_host_library = macro(
    doc = "Defines a host C++ wrapper library for a prebuilt LLVM archive.",
    implementation = _llvm_host_library_impl,
    attrs = {},
)
