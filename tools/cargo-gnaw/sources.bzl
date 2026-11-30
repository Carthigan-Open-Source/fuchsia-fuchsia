# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared source and dependency lists for cargo-gnaw.

Loaded by both //tools/cargo-gnaw/BUILD.bazel (using Fuchsia platform Rust
wrappers) and the standalone workspace in //build/bazel/update-rustc-third-party
(using raw @rules_rust rules).
"""

visibility("private")

CARGO_GNAW_EDITION = "2024"

CARGO_GNAW_BIN_SRCS = ["src/main.rs"]

CARGO_GNAW_BIN_DEPS = [
    ":cargo-gnaw-lib",
    "//third_party/rust_crates/vendor:anyhow",
]

CARGO_GNAW_LIB_SRCS = [
    "src/build.rs",
    "src/cfg.rs",
    "src/gn.rs",
    "src/graph.rs",
    "src/lib.rs",
    "src/target.rs",
    "src/types.rs",
]

CARGO_GNAW_LIB_COMPILE_DATA = [
    "templates/gn_group.template",
    "templates/gn_header.template",
    "templates/gn_import.template",
    "templates/gn_license.template",
    "templates/gn_rule.template",
    "templates/gn_sdk_metadata_header.template",
    "templates/top_level_binary_gn_rule.template",
    "templates/top_level_gn_rule.template",
]

CARGO_GNAW_LIB_PROC_MACRO_DEPS = [
    "//third_party/rust_crates/vendor:serde_derive",
]

CARGO_GNAW_LIB_DEPS = [
    "//third_party/rust_crates/vendor:anyhow",
    "//third_party/rust_crates/vendor:argh",
    "//third_party/rust_crates/vendor:camino",
    "//third_party/rust_crates/vendor:cargo_metadata",
    "//third_party/rust_crates/vendor:semver",
    "//third_party/rust_crates/vendor:serde",
    "//third_party/rust_crates/vendor:serde_json",
    "//third_party/rust_crates/vendor:tempfile",
    "//third_party/rust_crates/vendor:toml",
    "//third_party/rust_crates/vendor:walkdir",
]
