# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macro replacing the `standalone_test` GN template in this package."""

load("//build/bazel/rules/host_tests:host_rustc_test.bzl", "wrap_host_rust_test")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")
load("//build/bazel/rules/rust:rustc_test.bzl", "rustc_test")
load("//build/bazel/rules/testing:fx_unittest_package.bzl", "fx_unittest_package")

visibility("private")

def _standalone_test_impl(name, visibility, type, src, deps):
    test_name = "src_lib_fuchsia_" + name
    crate_name = test_name.replace("-", "_")
    bin_name = name + "_bin"
    host_test_name = name + "_host_test"
    pkg_test_name = name + "_test"
    all_deps = [
        ":src_lib_fuchsia_testing",
        "//src/lib/fuchsia",
    ] + deps

    if type == "binary":
        rustc_binary(
            name = bin_name,
            srcs = [src],
            binary_name = test_name,
            crate_name = crate_name,
            crate_root = src,
            edition = "2024",
            tags = ["manual"],
            deps = all_deps,
        )
        host_test(
            name = host_test_name,
            binary = ":" + bin_name,
            visibility = visibility,
        )
    elif type == "test":
        rustc_test(
            name = bin_name,
            srcs = [src],
            crate_name = crate_name,
            crate_root = src,
            edition = "2024",
            tags = ["manual"],
            deps = all_deps,
        )
        wrap_host_rust_test(
            name = host_test_name,
            binary_name = bin_name,
            visibility = visibility,
        )
    else:
        fail("Unsupported `standalone_test` type: {}".format(type))

    fx_unittest_package(
        name = pkg_test_name,
        package_name = test_name,
        unit_tests = [":" + bin_name],
        visibility = visibility,
    )

_standalone_test = macro(
    doc = "Internal symbolic macro backing `standalone_test()`.",
    implementation = _standalone_test_impl,
    attrs = {
        "type": attr.string(
            doc = "Target kind, either `\"binary\"` (for `#[fuchsia::main]`) or `\"test\"` (for `#[fuchsia::test]`).",
            mandatory = True,
            values = ["binary", "test"],
            configurable = False,
        ),
        "src": attr.label(
            doc = "Rust crate root source file.",
            allow_single_file = [".rs"],
            mandatory = True,
            configurable = False,
        ),
        "deps": attr.label_list(
            doc = "Additional Rust dependencies beyond `:src_lib_fuchsia_testing` and `//src/lib/fuchsia`.",
            default = [],
        ),
    },
)

def standalone_test(*, name, src = None, **kwargs):
    """Defines a standalone Rust binary or test verifying `//src/lib/fuchsia` macros.

    Creates:
    - `<name>_bin`: `rustc_binary()` (when `type = "binary"`) or `rustc_test()`
      (when `type = "test"`), tagged `"manual"`, compiling `<src>` (default
      `<name>.rs`) against `:src_lib_fuchsia_testing` and `//src/lib/fuchsia`.
    - `<name>_test`: `fx_unittest_package()` with `package_name =
      "src_lib_fuchsia_<name>"`.
    - `<name>_host_test`: `host_test()` (when `type = "binary"`) or
      `wrap_host_rust_test()` (when `type = "test"`) running the host build.

    Args:
      name: Target base name (and default `<name>.rs` stem).
      src: Optional Rust crate root source file. Defaults to `<name>.rs`.
      **kwargs: Passed to `_standalone_test()` (`type`, `deps`, `visibility`).
    """
    _standalone_test(
        name = name,
        src = src if src != None else native.package_relative_label(name + ".rs"),
        **kwargs
    )
