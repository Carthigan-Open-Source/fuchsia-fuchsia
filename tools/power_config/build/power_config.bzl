# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `power_config()`, which compiles a power configuration JSON5 file into a packaged FIDL resource."""

load("@fuchsia_rules_common//:utils.bzl", "make_resource_struct")
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageResourcesInfo")

visibility([
    "//build/bazel/rules/...",
    "//src/...",
    "//tools/power_config/...",
    "//vendor/...",
])

def _power_config_impl(ctx):
    file_output_name = ctx.attr.output_name or ctx.label.name
    if file_output_name.startswith("/") or ".." in file_output_name.split("/"):
        fail("{}: `output_name` must be a relative path without `..`, got '{}'.".format(
            ctx.label,
            file_output_name,
        ))
    if file_output_name.endswith("/"):
        fail("{}: `output_name` must name a file and cannot end with '/', got '{}'.".format(
            ctx.label,
            file_output_name,
        ))

    compiled_output = ctx.actions.declare_file(ctx.label.name + "/" + file_output_name)

    args = ctx.actions.args()
    args.add("--values", ctx.file.src)
    args.add("--output", compiled_output)

    ctx.actions.run(
        executable = ctx.executable._power_config_tool,
        arguments = [args],
        inputs = [ctx.file.src],
        outputs = [compiled_output],
        mnemonic = "PowerConfig",
        progress_message = "Compiling power configuration %{label}",
    )

    dest = "data/" + file_output_name
    return [
        DefaultInfo(
            files = depset([compiled_output]),
            runfiles = ctx.runfiles(
                root_symlinks = {dest: compiled_output},
            ),
        ),
        FuchsiaPackageResourcesInfo(
            resources = [make_resource_struct(src = compiled_output, dest = dest)],
        ),
    ]

power_config = rule(
    doc = """Compiles a power configuration JSON5 file into a persisted `fuchsia.hardware.power/ComponentPowerConfiguration` FIDL resource.

    The compiled file is installed into the Fuchsia package at
    `data/{output_name}` (`output_name` defaults to `{name}`), where components
    and drivers read it at `/pkg/data/{output_name}` via the libraries in
    `//tools/power_config/lib/`.

    Include this target in `fx_package(resources = ...)`,
    `fx_unittest_package(resources = ...)`, `driver_component(deps = ...)`, or
    `fx_component(deps = ...)`.

    GN equivalent: `power_config()` in //tools/power_config/build/config.gni.
    """,
    implementation = _power_config_impl,
    attrs = {
        "src": attr.label(
            doc = """The JSON5 file containing the power configuration values to compile.

            GN equivalent: `value_file`
            """,
            mandatory = True,
            allow_single_file = [".json5", ".json"],
        ),
        "output_name": attr.string(
            doc = "Name of the compiled FIDL file under `data/` in the package. Defaults to `{name}`.",
        ),
        "_power_config_tool": attr.label(
            default = "//tools/power_config:power_config",
            executable = True,
            cfg = "exec",
        ),
    },
    provides = [FuchsiaPackageResourcesInfo],
)
