# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macro for defining VX Rust proc-macro crates."""

load("//build/bazel/rules/rust:rustc_proc_macro.bzl", "rustc_proc_macro")

visibility([
    "//build/vx/...",
    "//sdk/vx/...",
])

def _vx_rust_proc_macro_impl(name, visibility, **kwargs):
    rustc_proc_macro(
        name = name,
        visibility = visibility,
        **kwargs
    )

vx_rust_proc_macro = macro(
    doc = """Defines a host Rust proc-macro crate for VX (`//sdk/vx/curry`).""",
    implementation = _vx_rust_proc_macro_impl,
    inherit_attrs = rustc_proc_macro,
    attrs = {
        "edition": attr.string(
            default = "2024",
            doc = "Rust edition used to compile the proc-macro crate (defaults to `2024`).",
        ),
    },
)
