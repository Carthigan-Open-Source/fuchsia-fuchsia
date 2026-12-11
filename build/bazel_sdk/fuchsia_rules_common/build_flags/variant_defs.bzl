# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Canonical build-variant metadata shared across build_flags, toolchains, and packaging."""

visibility("public")

# Supported toolchain features that can be queried via feature_flag().
# Because feature_flag() does not depend on cc_toolchain (to avoid dependency
# cycles when used in default_build_flags), it does not evaluate C++ toolchain
# `feature(implies = ...)` relationships and only supports explicitly
# toggleable variant/instrumentation features.
#
# NOTE: "thinlto" is intentionally spelled without an underscore to avoid
# colliding with upstream Bazel / @rules_cc / @rules_rust / @rules_go's
# built-in "thin_lto" feature, which triggers hardcoded LTO indexing and
# backend actions that Fuchsia does not use.
SUPPORTED_VARIANT_FEATURES = (
    "asan",
    "cfi",
    "coverage",
    "coverage-cts",
    "coverage-rust",
    "fuzzer",
    "heapdump",
    "hwasan",
    "instrumented",
    "lsan",
    "lto",
    "msan",
    "profile",
    "profile-rust",
    "profile-use",
    "profile-use-rust",
    "sancov",
    "thinlto",
    "tsan",
    "ubsan",
)

# Leaf variant features that imply the aggregate "instrumented" GN tag.
INSTRUMENTED_TAG_FEATURES = (
    "asan",
    "coverage",
    "coverage-cts",
    "coverage-rust",
    "fuzzer",
    "heapdump",
    "hwasan",
    "lsan",
    "msan",
    "profile",
    "profile-rust",
    "profile-use",
    "profile-use-rust",
    "sancov",
    "tsan",
    "ubsan",
)

# Maps each supported Bazel variant feature to the tuple of GN tags it
# unconditionally implies in //build/toolchain/variant_tags.gni and
# //build/config/BUILDCONFIG.gn.
#
# Note on "custom-runtime": In GN (//build/config/BUILDCONFIG.gn), standalone
# `ubsan` carries "custom-runtime", whereas composite variants (`asan-ubsan`,
# `hwasan-ubsan`, `ubsan-sancov`, `ubsan-fuzzer`) do NOT. Because Bazel models
# composite variants as a set of leaf features, "custom-runtime" for `ubsan` is
# computed conditionally by compute_active_gn_variant_tags() rather than listed
# statically under "ubsan".
#
# Note on "hwasan": GN's `_hwasan_variant` does NOT carry the "asan" tag.
# LINT.IfChange(feature_to_implied_gn_tags)
FEATURE_TO_IMPLIED_GN_TAGS = {
    "asan": ("asan", "instrumented", "instrumentation-runtime", "needs-compiler-abi", "needs-writable-globals", "lsan", "replaces-allocator", "uses-shadow", "kernel-excluded"),
    "hwasan": ("hwasan", "instrumented", "instrumentation-runtime", "needs-compiler-abi", "needs-writable-globals", "lsan", "replaces-allocator", "uses-shadow", "kernel-excluded", "fuchsia-only"),
    "lsan": ("lsan", "instrumented", "instrumentation-runtime", "needs-compiler-abi", "needs-writable-globals", "replaces-allocator", "uses-shadow", "kernel-excluded"),
    "msan": (),
    "tsan": ("tsan", "instrumented", "instrumentation-runtime", "needs-compiler-abi", "needs-writable-globals", "uses-shadow", "kernel-excluded"),
    "ubsan": ("ubsan", "instrumented"),
    "sancov": ("sancov", "instrumented", "instrumentation-runtime", "needs-compiler-abi", "needs-writable-globals", "kernel-excluded"),
    "fuzzer": ("fuzzer", "instrumented", "instrumentation-runtime", "needs-compiler-abi"),
    "coverage": ("coverage", "coverage_clang", "coverage_rust", "debugdata", "instrumented", "llvm-profdata", "needs-writable-globals"),
    "coverage-cts": ("coverage", "coverage_clang", "debugdata", "instrumented", "llvm-profdata"),
    "coverage-rust": ("coverage", "coverage_rust", "debugdata", "instrumented", "llvm-profdata", "needs-writable-globals"),
    "profile": ("profile", "debugdata", "instrumented", "llvm-profdata", "needs-writable-globals"),
    "profile-rust": ("profile", "debugdata", "instrumented", "llvm-profdata", "needs-writable-globals"),
    "profile-use": ("instrumented",),
    "profile-use-rust": ("instrumented",),
    "heapdump": ("fuchsia-only", "heapdump", "instrumented", "instrumentation-runtime", "kernel-excluded", "needs-compiler-abi", "uses-shlibs"),
    "cfi": ("cfi", "lto", "custom-runtime"),
    "lto": ("lto",),
    "thinlto": ("lto",),
    "instrumented": ("instrumented",),
}
# LINT.ThenChange(//build/bazel/rules/cc/shared_library.bzl:novariant_exclude_toolchain_tags)

# Auxiliary variant-coupled Bazel features injected by bazel_args.gni alongside
# active variants (e.g. `no_coverage_clang` when `coverage` is enabled without C files).
AUXILIARY_VARIANT_FEATURES = (
    "has_pgo_profile_path",
    "no_coverage_clang",
)

# Composite variant features that suppress standalone ubsan's "custom-runtime" tag.
_UBSAN_NON_CUSTOM_RUNTIME_PEERS = ("asan", "hwasan", "sancov", "fuzzer")

def compute_active_gn_variant_tags(active_features):
    """Computes the dict (set) of implied GN variant tags for a set of active Bazel features.

    Args:
        active_features: Iterable of active Bazel variant feature names.

    Returns:
        A `{tag: True}` dict of GN variant tags active for that feature combination.
    """
    active_set = {f: True for f in active_features if f in FEATURE_TO_IMPLIED_GN_TAGS}
    tags = {
        tag: True
        for f in active_set
        for tag in FEATURE_TO_IMPLIED_GN_TAGS[f]
    }
    if "ubsan" in active_set:
        has_peer = False
        for peer in _UBSAN_NON_CUSTOM_RUNTIME_PEERS:
            if peer in active_set:
                has_peer = True
                break
        if not has_peer:
            tags["custom-runtime"] = True
    return tags

# Feature flags instantiated in Clang repositories (`define_clang_sanitizer_config_settings`)
# to select runtime/sysroot directories and packaged Clang runtime shared libraries.
CLANG_RUNTIME_FEATURE_FLAGS = (
    "asan",
    "hwasan",
    "ubsan",
    "coverage",
    "coverage-rust",
    "sancov",
    "profile",
    "profile-rust",
    "coverage-cts",
    "profile-use",
    "profile-use-rust",
    "heapdump",
)

# Features that override Fuchsia's default `-dynamic-linker=ld.so.1` via
# `cc_toolchain` (`sanitizer.bzl` / `toolchain_utils.bzl`).
DYNAMIC_LINKER_OVERRIDE_FEATURES = (
    "asan",
    "coverage",
    "coverage-cts",
    "coverage-rust",
    "heapdump",
    "hwasan",
    "profile",
    "profile-rust",
    "profile-use",
    "profile-use-rust",
    "ubsan",
)

_ALL_FUCHSIA_CPUS = ("arm64", "riscv64", "x64")
_HWASAN_FUCHSIA_CPUS = ("arm64", "riscv64")

def _runtime_variant(
        name,
        enabled_flags = (),
        ignored_flags = (),
        libcxx_subdir = "",
        runtime_lib = None,
        dest = "lib",
        supported_cpus = _ALL_FUCHSIA_CPUS):
    return struct(
        name = name,
        enabled_flags = enabled_flags,
        ignored_flags = ignored_flags,
        libcxx_subdir = libcxx_subdir,
        runtime_lib = runtime_lib,
        dest = dest,
        supported_cpus = supported_cpus,
    )

# Canonical table of Clang runtime / sysroot variants shared by:
#   - `define_clang_sanitizer_config_settings()` (sanitizer.bzl)
#   - `get_clang_package_resources()` (clang_package_resources.bzl)
#   - `//build/bazel/toolchains/clang/BUILD.bazel` sysroot aliases
#
# LINT.IfChange(sysroot_variants)
CLANG_RUNTIME_VARIANTS = (
    # Note: `sancov` is intentionally ignored by `novariant` so standalone
    # `--features=sancov` (which has no separate runtime/sysroot directory)
    # still matches `novariant`.
    _runtime_variant(
        name = "novariant",
        ignored_flags = ("sancov",),
        dest = "lib",
    ),
    _runtime_variant(
        name = "asan_variant",
        enabled_flags = ("asan",),
        libcxx_subdir = "asan",
        runtime_lib = "libclang_rt.asan.so",
        dest = "lib/asan",
    ),
    _runtime_variant(
        name = "asan-ubsan_variant",
        enabled_flags = ("asan", "ubsan"),
        libcxx_subdir = "asan",
        runtime_lib = "libclang_rt.asan.so",
        dest = "lib/asan-ubsan",
    ),
    _runtime_variant(
        name = "asan-sancov_variant",
        enabled_flags = ("asan", "sancov"),
        libcxx_subdir = "asan",
        runtime_lib = "libclang_rt.asan.so",
        dest = "lib/asan-sancov",
    ),
    _runtime_variant(
        name = "hwasan_variant",
        enabled_flags = ("hwasan",),
        libcxx_subdir = "hwasan",
        runtime_lib = "libclang_rt.hwasan.so",
        dest = "lib/hwasan",
        supported_cpus = _HWASAN_FUCHSIA_CPUS,
    ),
    _runtime_variant(
        name = "hwasan-ubsan_variant",
        enabled_flags = ("hwasan", "ubsan"),
        libcxx_subdir = "hwasan",
        runtime_lib = "libclang_rt.hwasan.so",
        dest = "lib/hwasan-ubsan",
        supported_cpus = _HWASAN_FUCHSIA_CPUS,
    ),
    _runtime_variant(
        name = "ubsan_variant",
        enabled_flags = ("ubsan",),
        runtime_lib = "libclang_rt.ubsan_standalone.so",
        dest = "lib/ubsan",
    ),
    _runtime_variant(
        name = "ubsan-sancov_variant",
        enabled_flags = ("ubsan", "sancov"),
        runtime_lib = "libclang_rt.ubsan_standalone.so",
        dest = "lib/ubsan-sancov",
    ),
    _runtime_variant(
        name = "coverage_variant",
        enabled_flags = ("coverage",),
        dest = "lib/coverage",
    ),
    _runtime_variant(
        name = "coverage-rust_variant",
        enabled_flags = ("coverage-rust",),
        dest = "lib/coverage-rust",
    ),
    _runtime_variant(
        name = "coverage-cts_variant",
        enabled_flags = ("coverage-cts",),
        dest = "lib/coverage-cts",
    ),
    _runtime_variant(
        name = "profile_variant",
        enabled_flags = ("profile",),
        dest = "lib/profile",
    ),
    _runtime_variant(
        name = "profile-rust_variant",
        enabled_flags = ("profile-rust",),
        dest = "lib/profile-rust",
    ),
    _runtime_variant(
        name = "profile-use_variant",
        enabled_flags = ("profile-use",),
        dest = "lib/profile-use",
    ),
    _runtime_variant(
        name = "profile-use-rust_variant",
        enabled_flags = ("profile-use-rust",),
        dest = "lib/profile-use-rust",
    ),
    _runtime_variant(
        name = "heapdump_variant",
        enabled_flags = ("heapdump",),
        dest = "lib/heapdump",
    ),
)
# LINT.ThenChange(
#   //build/bazel/scripts/workspace_utils.py:sysroot_variants,
#   //build/bazel_sdk/bazel_rules_fuchsia/fuchsia/workspace/sdk_templates/generate_sdk_build_rules.bzl:sysroot_variants,
# )
