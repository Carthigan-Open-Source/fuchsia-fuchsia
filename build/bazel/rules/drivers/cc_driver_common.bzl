# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Implementation shared by `cc_driver()` and the deprecated legacy C++ driver macro."""

load(
    "//build/bazel/rules/cc:fx_cc_shared_library_no_import.bzl",
    "fx_cc_shared_library_no_import",
)
load("//build/bazel/rules/packages:fx_packaged_binary.bzl", "fx_packaged_binary")
load(":driver_binary.bzl", "driver_binary", "driver_binary_name")

visibility("private")

_DRIVER_LINKER_SCRIPT = Label("//build/drivers:fuchsia_driver.ld")
_LEGACY_DFV1_LINKER_SCRIPT = Label("//build/drivers:fuchsia_driver_legacy.ld")

def _cc_driver_common_impl(
        name,
        visibility,
        output_name,
        is_legacy_dfv1,
        linkopts,
        additional_linker_inputs,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    binary_name = driver_binary_name(name = name, output_name = output_name)
    linker_script = _LEGACY_DFV1_LINKER_SCRIPT if is_legacy_dfv1 else _DRIVER_LINKER_SCRIPT
    inner_tags = ["manual"]
    extra_tags = tags if tags != None else []

    # Passing `assert_no_deps=...` in `shlib_tags` attaches it to all targets
    # created by `fx_cc_shared_library_no_import()`, which is harmless since
    # `assert_no_deps_aspect` deduplicates via `depset`.
    shlib_tags = inner_tags + [
        "assert_no_deps=//src/devices/bin/driver_runtime:driver_runtime",
    ] + extra_tags

    shlib_name = name + ".shlib"
    packaged_name = name + ".packaged"

    fx_cc_shared_library_no_import(
        name = shlib_name,
        shared_lib_name = binary_name,
        additional_linker_inputs = [linker_script] + (
            additional_linker_inputs if additional_linker_inputs != None else []
        ),
        user_link_flags = [
            "-Wl,--version-script=$(execpath {})".format(linker_script),
        ] + (linkopts if linkopts != None else []),
        tags = shlib_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        **kwargs
    )

    fx_packaged_binary(
        name = packaged_name,
        binary = ":" + shlib_name,
        binary_name = binary_name,
        install_root = "driver/",
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    driver_binary(
        name = name,
        binary = ":" + packaged_name,
        binary_name = binary_name,
        is_legacy_dfv1 = is_legacy_dfv1,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

cc_driver_common = macro(
    doc = """Defines a C++ driver target; shared by `cc_driver()` and `deprecated_do_not_use_legacy_dfv1_cc_driver()`.

    Defines:
      * `{name}.shlib`: an `fx_cc_shared_library_no_import()` linked with the
        driver version script, named `{output_name}.so`.
      * `{name}.packaged`: an `fx_packaged_binary()` that installs it in
        `driver/` along with its runtime shared libraries.
      * `{name}`: the driver binary, for the `deps` of a driver component.
    """,
    implementation = _cc_driver_common_impl,
    inherit_attrs = fx_cc_shared_library_no_import,
    attrs = {
        "output_name": attr.string(
            doc = "Base name of the driver shared library (without `.so`). Defaults to `name`.",
            configurable = False,
        ),
        "is_legacy_dfv1": attr.bool(
            doc = "Whether to link with the legacy DFv1 version script.",
            mandatory = True,
            configurable = False,
        ),
        # Keep existing driver API using `linkopts` until the
        # `fx_cc_shared_library*()` linking attribute decision is made.
        "linkopts": attr.string_list(
            doc = "Additional linker flags when linking the driver shared library.",
            default = [],
        ),
        "user_link_flags": None,
        # Not used for drivers.
        "public_configs": None,
        # Set internally.
        "shared_lib_name": None,
    },
)
