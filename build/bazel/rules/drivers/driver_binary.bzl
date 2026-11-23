# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Implementation shared by the Fuchsia driver binary macros."""

load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
    "FuchsiaUnstrippedBinariesInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load(":providers.bzl", "DriverBinaryInfo")

visibility("private")

def _driver_binary_impl(ctx):
    packaged = ctx.attr.binary
    unstripped_binaries = packaged[FuchsiaUnstrippedBinariesInfo].binaries

    # Verify that the driver's shared library dependencies are on
    # //build/drivers:driver_shared_library_allowlist, matching `_fuchsia_driver`
    # in //build/drivers/fuchsia_driver.gni.
    libs_used_file = ctx.actions.declare_file(ctx.label.name + ".driver_shlibs_used")
    shlib_dests = [b.dest for b in unstripped_binaries[1:]]
    ctx.actions.write(
        output = libs_used_file,
        content = "\n".join(shlib_dests) + ("\n" if shlib_dests else ""),
    )
    shlib_check_stamp = ctx.actions.declare_file(ctx.label.name + ".driver_shlib_allowlist.stamp")
    shlib_args = ctx.actions.args()
    shlib_args.add(str(ctx.label))
    shlib_args.add(libs_used_file)
    shlib_args.add(ctx.file._shlib_allowlist)
    shlib_args.add(shlib_check_stamp)
    ctx.actions.run(
        executable = ctx.executable._verify_shlibs,
        arguments = [shlib_args],
        inputs = [libs_used_file, ctx.file._shlib_allowlist],
        outputs = [shlib_check_stamp],
        mnemonic = "VerifyDriverSharedLibraries",
        progress_message = "Verifying driver shared libraries for %{label}",
    )

    return [
        DefaultInfo(files = packaged[DefaultInfo].files),
        packaged[FuchsiaDebugSymbolInfo],
        # `find_and_process_unstripped_binaries()` strips and installs `binary`
        # into `driver/`; return an empty `FuchsiaPackageResourcesInfo` so
        # `component_common()` does not also add the unstripped `.so` to
        # `FuchsiaComponentInfo.resources`.
        FuchsiaPackageResourcesInfo(resources = []),
        DriverBinaryInfo(
            binary_name = ctx.attr.binary_name,
            is_legacy_dfv1 = ctx.attr.is_legacy_dfv1,
            is_rust = ctx.attr.is_rust,
        ),
        OutputGroupInfo(_validation = depset([shlib_check_stamp])),
    ]

driver_binary = rule(
    doc = "Marks an `fx_packaged_binary()` installed in `driver/` as a Fuchsia driver binary.",
    implementation = _driver_binary_impl,
    attrs = {
        "binary": attr.label(
            doc = "The `fx_packaged_binary()` target of the driver shared library.",
            mandatory = True,
            providers = [FuchsiaDebugSymbolInfo, FuchsiaUnstrippedBinariesInfo],
        ),
        "binary_name": attr.string(
            doc = "File name of the driver shared library in `driver/`.",
            mandatory = True,
        ),
        "is_legacy_dfv1": attr.bool(
            doc = "Whether the driver uses the deprecated legacy DFv1 ABI.",
            default = False,
        ),
        "is_rust": attr.bool(
            doc = "Whether the driver is built with `rust_driver()`.",
            default = False,
        ),
        "_shlib_allowlist": attr.label(
            default = "//build/drivers:driver_shared_library_allowlist",
            allow_single_file = True,
        ),
        "_verify_shlibs": attr.label(
            default = "//build/drivers:verify_shared_libraries.sh",
            allow_single_file = True,
            executable = True,
            cfg = "exec",
        ),
    },
    provides = [
        DriverBinaryInfo,
        FuchsiaDebugSymbolInfo,
        FuchsiaPackageResourcesInfo,
    ],
)

def driver_binary_name(*, name, output_name = None):
    """Returns the file name of a driver in the package's `driver/` directory.

    Installs `driver/{output_name}.so` (`output_name` defaults to `name`).

    Args:
      name: Name of the driver target.
      output_name: Optional base name of the driver shared library (without `.so`).

    Returns:
      The `.so` file name of the driver binary.
    """
    base = output_name if output_name != None and output_name != "" else name
    if base.endswith(".so"):
        fail(
            "{}: `output_name` (or `name` when `output_name` is omitted) must not end with '.so'; got '{}'.".format(
                name,
                base,
            ),
        )
    return base + ".so"
