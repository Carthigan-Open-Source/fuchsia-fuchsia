# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `dml_parser_sdk_cc_library()`, the SDK C++ metadata parser generated from a driver's DML file."""

load("@rules_fuchsia//fuchsia:defs.bzl", "fuchsia_cc_library")

visibility([
    "//src/...",
    "//vendor/...",
])

# Legacy macro (rather than symbolic `macro()`) for two reasons:
# 1. `fuchsia_cc_library` is itself a legacy macro (cannot be used with
#    `inherit_attrs`).
# 2. A symbolic macro defined in `//sdk/lib/driver/dml` cannot reference
#    caller-private `<dml>.parser_srcs` / `<dml>.parser_hdrs` filegroups
#    synthesized from `dml` because Bazel checks macro-synthesized label
#    visibility against the macro's defining package.
def dml_parser_sdk_cc_library(
        *,
        name,
        dml,
        deps = None,
        includes = None,
        visibility = None,
        **kwargs):
    """Defines an SDK C++ library with the metadata parser generated for a `dml_outputs()` target.

    The parser is generated in `{driver_name}_parser.h` and
    `{driver_name}_parser.cc`.

    Use this macro for SDK-based drivers built with `@rules_fuchsia` and
    `@fuchsia_sdk`. Platform drivers should use `dml_parser_cc_library()` from
    `//build/bazel/rules/drivers:dml_parser_cc_library.bzl`.

    Args:
      name: Name of the generated `fuchsia_cc_library` target.
      dml: The `dml_outputs()` target in the same Bazel package.
      deps: Additional SDK dependencies for the generated parser library.
      includes: Additional include directories for the generated parser library.
      visibility: Visibility of the generated `fuchsia_cc_library` target.
      **kwargs: Additional attributes forwarded to `fuchsia_cc_library()`.
    """
    dml_label = native.package_relative_label(dml)
    if dml_label.package != native.package_name():
        fail("{}: `dml` ({}) must be in the same Bazel package.".format(name, dml))

    fuchsia_cc_library(
        name = name,
        srcs = [dml_label.same_package_label(dml_label.name + ".parser_srcs")],
        hdrs = [dml_label.same_package_label(dml_label.name + ".parser_hdrs")],
        # The generated header is included by name, matching the GN
        # `include_dirs` of `fuchsia_driver_dml_cpp_parser()`.
        includes = ["."] + (includes if includes != None else []),
        deps = [
            "@fuchsia_sdk//fidl/fuchsia.driver.metadata:fuchsia.driver.metadata_cpp",
            "@fuchsia_sdk//pkg/driver_metadata_cpp",
        ] + (deps if deps != None else []),
        visibility = visibility,
        **kwargs
    )
