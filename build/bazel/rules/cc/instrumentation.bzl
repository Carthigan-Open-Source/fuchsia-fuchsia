# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Common instrumentation definitions for Fuchsia C++ macros."""

visibility([
    "//build/bazel/rules/cc/...",
    "//build/bazel/rules/python/...",
])

# The C++ toolchain features that build a target with instrumentation, such as
# sanitizers. These are disabled for targets that set
# `disable_instrumentation = True`.
#
# LINT.IfChange(instrumentation_features)
_INSTRUMENTATION_FEATURES = [
    "asan",
    "coverage",
    "coverage-cts",
    "coverage-rust",
    "fuzzer",
    "heapdump",
    "hwasan",
    "instrumented",
    "lsan",
    "msan",
    "profile",
    "profile-rust",
    "profile-use",
    "profile-use-rust",
    "sancov",
    "tsan",
    "ubsan",
]
# LINT.ThenChange(
#     //build/bazel_sdk/bazel_rules_fuchsia/common/toolchains/clang/sanitizer.bzl:sanitizer_features,
#     //src/starnix/containers/linux_resource.bzl:instrumentation_features,
# )

INSTRUMENTATION_FEATURES = _INSTRUMENTATION_FEATURES

DISABLE_INSTRUMENTATION_FEATURES = ["-" + f for f in _INSTRUMENTATION_FEATURES]

CC_INSTRUMENTATION_ATTRS = {
    "disable_instrumentation": attr.bool(
        doc = """Never build this target or its transitive dependencies with instrumentation enabled (e.g. sanitizers).

        In `fx_cc_binary()`, this strips any active instrumentation features
        across the target and its dependency subtree via a Starlark feature
        transition (matching GN's `exclude_toolchain_tags = [ "instrumented" ]`,
        which bazel2gn generates from this attribute), disabling instrumentation
        in both the C++ toolchain and `variant_features/` selects while leaving
        uninstrumented builds in the outer configuration, and propagating the
        inner runtime library configuration to `fx_packaged_binary()`.
        """,
        default = False,
        configurable = False,
    ),
}
