# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines the ffx_tool macro for building ffx subtools."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host:defs.bzl", "rustc_binary_host_tool")
load("//build/bazel/rules/host_tests:host_test_data.bzl", "host_test_data_files")
load("//build/bazel/rules/python:py_toolchain.bzl", "PY_TOOLCHAIN_ATTRS", "generate_python_build_action")
load("//src/developer/ffx/lib/version/build:ffx_apply_version.bzl", "ffx_apply_version")

def _ffx_static_metadata_impl(ctx):
    output = ctx.actions.declare_file(ctx.attr.output_name)
    build_version = ctx.file._build_version

    # Write metadata statically instead of executing the subtool binary via
    # `cfg = "exec"`, which previously forced a duplicate ~50-172 MB exec
    # build of every ffx subtool. Parity with Rust `argh::CommandInfo` is
    # enforced at compile time via FFX_SUBTOOL_NAME / FFX_SUBTOOL_DESCRIPTION
    # in `fho::verify_subcommand_metadata!` / `fho::execute_tool!`.
    generate_python_build_action(
        ctx,
        py_script = ctx.file._script,
        inputs = [build_version],
        outputs = [output],
        arguments = [
            "--name",
            ctx.attr.subtool_name,
            "--description",
            ctx.attr.description,
            "--version-file",
            build_version.path,
            "--output",
            output.path,
        ],
        mnemonic = "FfxSubtoolMetadata",
        progress_message = "Writing %{output}",
    )

    return [DefaultInfo(files = depset([output]))]

_ffx_static_metadata = rule(
    doc = """Statically writes an ffx subtool's `<output_name>.json` metadata.

    Emits the FHO v0 metadata JSON without executing the compiled subtool binary
    under `cfg = "exec"`. Compile-time parity with `argh::CommandInfo` is
    verified in Rust via `FFX_SUBTOOL_NAME` and `FFX_SUBTOOL_DESCRIPTION`.
    """,
    implementation = _ffx_static_metadata_impl,
    attrs = PY_TOOLCHAIN_ATTRS | {
        "subtool_name": attr.string(
            doc = "Subcommand name recorded in the metadata JSON.",
            mandatory = True,
        ),
        "description": attr.string(
            doc = "One-line subcommand description recorded in the metadata JSON.",
            mandatory = True,
        ),
        "output_name": attr.string(
            doc = "Filename of the emitted metadata JSON.",
            mandatory = True,
        ),
        "_build_version": attr.label(
            default = Label("//build/info:version"),
            allow_single_file = True,
        ),
        "_script": attr.label(
            default = Label("//src/developer/ffx/build:write_subtool_metadata.py"),
            allow_single_file = True,
        ),
    },
)

def _ffx_tool_impl(
        name,
        binary_name,
        runtime_test_data,
        description,
        rustc_env,
        target_compatible_with,
        visibility,
        testonly,
        **kwargs):
    if not description:
        fail("`description` must be a non-empty string.")

    output_name = binary_name or name
    resolved_subtool_name = output_name.removeprefix("ffx-")
    if not resolved_subtool_name:
        fail("`output_name` must produce a non-empty subtool name after stripping `ffx-`.")

    metadata_name = name + "_metadata"
    versioned_name = name + "_versioned"
    test_data_name = name + "_test_data"
    subtarget_compatible_with = (
        target_compatible_with if target_compatible_with != None else HOST_OS_CONSTRAINTS
    )

    # Pass declared metadata into rustc so `fho::verify_subcommand_metadata!` /
    # `fho::execute_tool!` fails compilation if `argh::CommandInfo` drifts from
    # the static JSON written by `_ffx_static_metadata`.
    # `rules_rust` runs Make-variable expansion on `rustc_env` values containing
    # `$` (e.g. `$FUCHSIA_DIR`), so escape `$` as `$$` for literal delivery.
    metadata_env = {
        "FFX_SUBTOOL_NAME": resolved_subtool_name.replace("$", "$$"),
        "FFX_SUBTOOL_DESCRIPTION": description.replace("$", "$$"),
    }

    rustc_binary_host_tool(
        name = name,
        binary_name = output_name + "_unversioned",
        rustc_env = metadata_env if rustc_env == None else rustc_env | metadata_env,
        target_compatible_with = target_compatible_with,
        visibility = visibility,
        testonly = testonly,
        **kwargs
    )

    _ffx_static_metadata(
        name = metadata_name,
        subtool_name = resolved_subtool_name,
        description = description,
        output_name = output_name + ".json",
        target_compatible_with = subtarget_compatible_with,
        visibility = visibility,
        testonly = testonly,
    )

    ffx_apply_version(
        name = versioned_name,
        unversioned_binary = ":" + name,
        output_name = output_name,
        runtime_files = [":" + metadata_name],
        target_compatible_with = subtarget_compatible_with,
        visibility = visibility,
        testonly = testonly,
    )

    host_test_data_files(
        name = test_data_name,
        srcs = [
            ":" + versioned_name,
            ":" + metadata_name,
        ] + runtime_test_data,
        dest_dir = "host-tools",
        target_compatible_with = subtarget_compatible_with,
        visibility = visibility,
        testonly = testonly,
    )

ffx_tool = macro(
    doc = """Defines an ffx-compatible subtool.

    To also include the tool in the IDK, use `idk_ffx_tool()` instead.

    Wraps `rustc_binary_host_tool` to create an unversioned binary, statically
    writes its subtool metadata JSON (verified against `argh::CommandInfo` at
    compile time), applies version info to create the versioned binary, and
    exposes host test data.

    Subtargets created by this macro:

      - name: The unversioned binary (`<output_name>_unversioned`).
      - name + "_metadata": The subtool metadata JSON (`<output_name>.json`).
      - name + "_versioned": The versioned binary (`<output_name>`), with `<output_name>.json` in runfiles.
      - name + "_test_data": Host test data placing `<output_name>` and `<output_name>.json` under `host-tools/`.

    An unversioned binary is created to avoid build cache invalidations. This makes incremental
    builds much faster for users who don't need version information in ffx binaries.

    A versioned binary is created for official builds, SDK distributions, and runtime version
    reporting (such as `ffx version`, `ffx doctor`, logging, and analytics).
    """,
    implementation = _ffx_tool_impl,
    inherit_attrs = rustc_binary_host_tool,
    attrs = {
        # Redefined from `rustc_binary_host_tool` to document the default and
        # set `configurable = False`; otherwise an unset value reaches the impl
        # as an always-truthy `select()`, and the `name` fallback never applies.
        "binary_name": attr.string(
            doc = "Name of the output binary. Defaults to the target name.",
            configurable = False,
        ),
        "runtime_test_data": attr.label_list(
            doc = "Additional host test data targets required at runtime by tests using this subtool.",
            default = [],
        ),
        "description": attr.string(
            doc = """One-line description of the subtool written into `<output_name>.json`.

            Must match the `argh` `#[argh(subcommand, description = ...)]` string on the
            subtool's command struct (enforced at compile time via `FFX_SUBTOOL_DESCRIPTION`).
            """,
            mandatory = True,
            configurable = False,
        ),
    },
)
