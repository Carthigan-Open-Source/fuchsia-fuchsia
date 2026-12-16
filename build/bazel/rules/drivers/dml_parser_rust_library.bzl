# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `dml_parser_rust_library()`, the Rust metadata parser generated from a driver's DML file."""

load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

visibility(["//..."])

def _dml_parser_rust_library_impl(name, visibility, dml, deps, **kwargs):
    if dml.package != native.package_name():
        fail("{}: `dml` ({}) must be in the same Bazel package.".format(name, dml))

    rustc_library(
        name = name,
        visibility = visibility,
        srcs = [dml.same_package_label(dml.name + ".parser_rs")],
        edition = "2024",
        deps = [
            "//sdk/fidl/fuchsia.driver.metadata:fuchsia.driver.metadata_rust_common",
            "//src/lib/fidl/rust/fidl",
        ] + (deps if deps != None else []),
        **kwargs
    )

dml_parser_rust_library = macro(
    doc = """Defines a Rust library with the metadata parser generated for a `dml_outputs()` target.

    The parser is generated in `{driver_name}_parser.rs`.

    Accepts the attributes of `rustc_library()`, plus `dml`.

    GN equivalent: `fuchsia_driver_dml_rust_parser()` in //build/drivers/dml.gni.
    """,
    implementation = _dml_parser_rust_library_impl,
    inherit_attrs = rustc_library,
    attrs = {
        "dml": attr.label(
            doc = """The `dml_outputs()` target.
            GN equivalent: `dml_label`
            """,
            mandatory = True,
            configurable = False,
        ),
        # Set internally from `dml_outputs()`; parser crates do not generate unit tests.
        "srcs": None,
        "crate_root": None,
        "edition": None,
        "with_host_unit_tests": None,
        "with_unit_tests": None,
        "test_deps": None,
    },
)
