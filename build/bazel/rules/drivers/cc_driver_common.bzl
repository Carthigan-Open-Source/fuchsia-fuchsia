# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Implementation shared by `cc_driver()` and the deprecated legacy C++ driver macro."""

load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load(
    "//build/bazel/rules/cc/private:fx_cc_shared_library_only.bzl",
    "fx_cc_shared_library_only",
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
        build_flags,
        disable_build_flags,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    binary_name = driver_binary_name(name = name, output_name = output_name)
    linker_script = _LEGACY_DFV1_LINKER_SCRIPT if is_legacy_dfv1 else _DRIVER_LINKER_SCRIPT
    inner_tags = ["manual"]
    extra_tags = tags if tags != None else []
    impl_tags = inner_tags + [
        "assert_no_deps=//src/devices/bin/driver_runtime:driver_runtime",
    ] + extra_tags

    impl_name = name + ".impl"
    shlib_name = name + ".shlib"
    packaged_name = name + ".packaged"

    fx_cc_library(
        name = impl_name,
        alwayslink = True,
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        tags = impl_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        **kwargs
    )

    fx_cc_shared_library_only(
        name = shlib_name,
        deps = [":" + impl_name],
        shared_lib_name = binary_name,
        additional_linker_inputs = [linker_script] + (
            additional_linker_inputs if additional_linker_inputs != None else []
        ),
        user_link_flags = [
            "-Wl,--version-script=$(location {})".format(linker_script),
        ] + (linkopts if linkopts != None else []),
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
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
    doc = """Defines a C++ driver target; shared by `cc_driver()` and the deprecated legacy macro.

    Defines:
      * `{name}.impl`: an `alwayslink` `fx_cc_library()` with the driver sources and deps.
      * `{name}.shlib`: the `fx_cc_shared_library_only()` linked with the driver
        version script, named `{output_name}.so`.
      * `{name}.packaged`: an `fx_packaged_binary()` that installs it in
        `driver/` along with its runtime shared libraries.
      * `{name}`: the driver binary, for the `deps` of a driver component.
    """,
    implementation = _cc_driver_common_impl,
    inherit_attrs = fx_cc_library,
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
        # Set internally on `{name}.impl`; drivers are always linked as `.so`s.
        "alwayslink": None,
        "linkstatic": None,
        "public_configs": None,
    },
)
