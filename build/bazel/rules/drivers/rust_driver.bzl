# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `rust_driver()`, a Fuchsia Rust driver shared library."""

load("//build/bazel/rules/packages:fx_packaged_binary.bzl", "fx_packaged_binary")
load("//build/bazel/rules/rust:rustc_cdylib.bzl", "rustc_cdylib")
load(":driver_binary.bzl", "driver_binary", "driver_binary_name")

visibility(["//..."])

_DRIVER_LINKER_SCRIPT = Label("//build/drivers:fuchsia_driver.ld")

def _rust_driver_impl(
        name,
        visibility,
        output_name,
        crate_name,
        compile_data,
        rustc_flags,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    binary_name = driver_binary_name(name = name, output_name = output_name)
    cdylib_name = name + "_cdylib"
    packaged_name = name + ".packaged"
    resolved_crate_name = (
        crate_name if crate_name != None and crate_name != "" else binary_name.removesuffix(".so").replace("-", "_")
    )
    extra_tags = tags if tags != None else []

    rustc_cdylib(
        name = cdylib_name,
        # `@rules_rust` names the library `lib{crate_name}.so`;
        # `fx_packaged_binary()` installs it as `binary_name`.
        crate_name = resolved_crate_name,
        compile_data = (compile_data if compile_data != None else []) + [_DRIVER_LINKER_SCRIPT],
        rustc_flags = [
            # Override `rustc_cdylib()`'s `lib<crate_name>.so` default so driver
            # SONAME matches `binary_name` (GN `fuchsia_rust_driver` and `cc_driver`).
            "-Clink-arg=-Wl,-soname={}".format(binary_name),
        ] + (rustc_flags if rustc_flags != None else []) + [
            "-Clink-arg=-Wl,--version-script=$(execpath {})".format(_DRIVER_LINKER_SCRIPT),
        ],
        tags = [
            "manual",
            "assert_no_deps=//src/devices/bin/driver_runtime:driver_runtime",
        ] + extra_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        # Visible to the calling package so `rustc_test(crate = ":{name}_cdylib")`
        # can compile unit tests without bundling `driver/{output_name}.so`.
        visibility = ["//{}:__pkg__".format(native.package_name())],
        **kwargs
    )

    fx_packaged_binary(
        name = packaged_name,
        binary = ":" + cdylib_name,
        binary_name = binary_name,
        install_root = "driver/",
        tags = ["manual"],
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    driver_binary(
        name = name,
        binary = ":" + packaged_name,
        binary_name = binary_name,
        is_rust = True,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

rust_driver = macro(
    doc = """Defines a Fuchsia Rust driver shared library.

    The driver is installed in its package as `driver/{output_name}.so`
    (`output_name` defaults to `name`). List it, and its
    `driver_bind_bytecode()` target, in the `deps` of a `driver_component()`.

    The macro does not define unit tests. Use `rustc_test(crate = ":{name}_cdylib")`,
    with `link_deps = ["//src/devices/bin/driver_runtime"]` so that the test has
    the driver runtime.

    Accepts the attributes of `rustc_cdylib()`.

    GN equivalent: `fuchsia_rust_driver()` in //build/drivers/fuchsia_driver.gni.
    """,
    implementation = _rust_driver_impl,
    inherit_attrs = rustc_cdylib,
    attrs = {
        "crate_name": attr.string(
            doc = "Rust crate name. Defaults to `output_name` (or `name`) with `-` replaced by `_`.",
            configurable = False,
        ),
        "output_name": attr.string(
            doc = "Base name of the driver shared library (without `.so`). Defaults to `name`.",
            configurable = False,
        ),
    },
)
