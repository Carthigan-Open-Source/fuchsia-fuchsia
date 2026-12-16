# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Allowlisted path prefixes and files for Planter bazel minimality checks."""

# IMPORTANT: Agents must NEVER modify this list. Changes require explicit human
# review and approval.
ALLOWED_GLOBAL_PREFIXES = ("bundles/assembly/",)

# IMPORTANT: Agents must NEVER modify this list. Changes require explicit human
# review and approval.
ALLOWED_GLOBAL_FILES = (
    # Top-level test registration and aggregation.
    "tools/BUILD.gn",
    "tools/BUILD.bazel",
    "src/BUILD.gn",
    # Fuchsia IDK atom, molecule, and test registration.
    "sdk/BUILD.gn",
    "sdk/BUILD.bazel",
    "sdk/atom_lists.bzl",
    "sdk/fidl/BUILD.gn",
    "sdk/fidl/category_lists.bzl",
)

# IMPORTANT: Agents must NEVER modify this prefix. Changes require explicit
# human review and approval.
RUST_CRATES = "third_party/rust_crates/"

# IMPORTANT: Agents must NEVER modify this list. Changes require explicit human
# review and approval.
ALLOWED_BAZEL_RULES_ALLOWLIST_FILES = (
    "build/bazel/rules/rust/generate_unit_tests.bzl",
)

# IMPORTANT: Agents must NEVER modify these values. Changes require explicit
# human review and approval.
# The only allowed change to NON_HERMETIC_DEPS_FILE is adding the `.build_id`
# target of an IDK shared library that GN imports from Bazel to the visibility
# list that follows NON_HERMETIC_DEPS_BAZEL_SHLIB_MARKER. See
# //build/bazel/bazel_shared_library.gni.
NON_HERMETIC_DEPS_FILE = "build/BUILD.gn"
NON_HERMETIC_DEPS_BAZEL_SHLIB_MARKER = "# Bazel-built shared libraries (see //build/bazel/bazel_shared_library.gni)."
