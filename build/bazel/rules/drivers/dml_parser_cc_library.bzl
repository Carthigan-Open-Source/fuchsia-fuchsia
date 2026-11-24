# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `dml_parser_cc_library()`, the C++ metadata parser generated from a driver's DML file."""

load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

visibility(["//..."])

def _dml_parser_cc_library_impl(name, visibility, dml, deps, includes, **kwargs):
    if dml.package != native.package_name():
        fail("{}: `dml` ({}) must be in the same Bazel package.".format(name, dml))

    fx_cc_library(
        name = name,
        visibility = visibility,
        srcs = [dml.same_package_label(dml.name + ".parser_srcs")],
        hdrs = [dml.same_package_label(dml.name + ".parser_hdrs")],
        # The generated header is included by name, matching the GN
        # `include_dirs` of `fuchsia_driver_dml_cpp_parser()`.
        includes = ["."] + (includes if includes != None else []),
        deps = [
            "//sdk/fidl/fuchsia.driver.metadata:fuchsia.driver.metadata_cpp",
            "//sdk/lib/driver/metadata/cpp",
        ] + (deps if deps != None else []),
        **kwargs
    )

dml_parser_cc_library = macro(
    doc = """Defines a C++ library with the metadata parser generated for a `dml_outputs()` target.

    The parser is generated in `{driver_name}_parser.h` and
    `{driver_name}_parser.cc`.

    Accepts the attributes of `fx_cc_library()`, plus `dml`.

    GN equivalent: `fuchsia_driver_dml_cpp_parser()` in //build/drivers/dml.gni.
    """,
    implementation = _dml_parser_cc_library_impl,
    inherit_attrs = fx_cc_library,
    attrs = {
        "dml": attr.label(
            doc = """The `dml_outputs()` target.
            GN equivalent: `dml_label`
            """,
            mandatory = True,
            configurable = False,
        ),
        # Set internally from `dml_outputs()`.
        "srcs": None,
        "hdrs": None,
    },
)
