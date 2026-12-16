# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macro for defining VX `#![no_std]` Rust libraries."""

load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

visibility([
    "//build/vx/...",
    "//examples/components/routing/vx/...",
    "//sdk/vx/...",
    "//src/vx/...",
    "//tools/fidl/fidlgen_curry/...",
])

def _vx_rust_library_impl(name, visibility, **kwargs):
    rustc_library(
        name = name,
        visibility = visibility,
        **kwargs
    )

vx_rust_library = macro(
    doc = """Defines a VX `#![no_std]` Rust library crate.

    Wraps Fuchsia's platform `rustc_library()` with edition 2024 defaults for VX
    runtime crates and generated bindings.
    """,
    implementation = _vx_rust_library_impl,
    inherit_attrs = rustc_library,
    attrs = {
        "edition": attr.string(
            default = "2024",
            doc = "Rust edition used to compile the library (defaults to `2024`).",
        ),
    },
)
