# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `dml_outputs()`, which compiles a driver's DML file with dmlc."""

load("//build/bazel/rules/bind:providers.bzl", "DriverDmlBindInfo")
load(":dml_common.bzl", "dmlc_compile_driver")

visibility(["//..."])

def _namespace(driver_name):
    # LINT.IfChange(dml_namespace)
    return (driver_name + "_metadata").replace("-", "_").replace(".", "_")
    # LINT.ThenChange(//build/drivers/dml.gni)

def _dmlc_compile_impl(ctx):
    driver_name = ctx.attr.driver_name
    gen = dmlc_compile_driver(
        ctx,
        dmlc = ctx.executable._dmlc,
        dml = ctx.file.dml,
        driver_name = driver_name,
        cml_basename = driver_name + ".cml",
        namespace = _namespace(driver_name),
        generate_bind = not ctx.attr.disable_autobind,
        generate_rust = True,
    )

    cml = gen.cml
    bind = gen.bind
    return [
        DefaultInfo(files = depset([cml] + ([bind] if bind else []))),
        DriverDmlBindInfo(bind = bind),
        OutputGroupInfo(
            cml = depset([cml]),
            bind = depset([bind] if bind else []),
            parser_hdrs = depset([gen.parser_h]),
            parser_srcs = depset([gen.parser_cc]),
            parser_rs = depset([gen.parser_rs]),
        ),
    ]

_dmlc_compile = rule(
    doc = "Runs `dmlc compile-driver` to generate a driver's manifest, bind rules, and metadata parsers.",
    implementation = _dmlc_compile_impl,
    attrs = {
        "dml": attr.label(
            doc = "The `.dml` input file.",
            mandatory = True,
            allow_single_file = [".dml"],
        ),
        "driver_name": attr.string(
            doc = "Name of the driver, used for generated file names and parser namespace.",
            mandatory = True,
        ),
        "disable_autobind": attr.bool(
            doc = "Whether to omit generating a `.bind` file.",
            default = False,
        ),
        "_dmlc": attr.label(
            default = "//src/devices/tools/dmlc:dmlc",
            executable = True,
            cfg = "exec",
        ),
    },
    provides = [DriverDmlBindInfo],
)

def dml_outputs(
        *,
        name,
        dml,
        driver_name,
        component_name = None,  # buildifier: disable=unused-variable - For GN conversion only.
        disable_autobind = False,
        # TODO(https://fxbug.dev/584335219): Remove these deprecated parameters
        # once callers stop passing them, and convert `dml_outputs()` to a
        # symbolic `macro()`.
        golden_cml = None,  # buildifier: disable=unused-variable
        golden_bind = None,  # buildifier: disable=unused-variable
        verify_goldens = None,  # buildifier: disable=unused-variable
        tags = None,
        target_compatible_with = None,
        testonly = False,
        visibility = None):
    """Holds what dmlc generates from a driver's DML file.

    The `.dml` file is the input. This target holds the generated component
    manifest (`.cml`), bind rules (`.bind`), and C++ and Rust metadata parser
    sources, for use by `driver_component(dml = ...)`,
    `driver_bind_bytecode(dml = ...)`, `dml_parser_cc_library()`, and
    `dml_parser_rust_library()`.

    Helper `filegroup` targets `<name>.cml`, `<name>.bind` (when
    `disable_autobind` is false), `<name>.parser_hdrs`, `<name>.parser_srcs`,
    and `<name>.parser_rs` expose individual output groups for consumers that
    expect single-file or single-group targets (such as
    `fuchsia_component_manifest()` and `fuchsia_driver_bind_bytecode()`).

    This is a legacy macro while deprecated golden parameters remain accepted
    during soft transition. It can become a symbolic `macro()` once callers
    drop `golden_cml`, `golden_bind`, and `verify_goldens`.

    GN equivalent: `fuchsia_driver_dml()` in //build/drivers/dml.gni.

    Args:
        name: Target name.
        dml: The `.dml` file.
        driver_name: Name of the driver, used for the generated file names and
            the parser namespace.
        component_name: Unused in Bazel, for GN conversion only (GN
            `{name}_manifest` component name).
        disable_autobind: If true, no bind rules are generated.
        golden_cml: Deprecated and ignored; kept temporarily for soft
            transition.
        golden_bind: Deprecated and ignored; kept temporarily for soft
            transition.
        verify_goldens: Deprecated and ignored; kept temporarily for soft
            transition.
        tags: Standard meaning.
        target_compatible_with: Standard meaning.
        testonly: Standard meaning.
        visibility: Standard meaning.
    """
    _dmlc_compile(
        name = name,
        dml = dml,
        driver_name = driver_name,
        disable_autobind = disable_autobind,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility if visibility != None else ["//visibility:private"],
    )

    inner_tags = ["manual"] + (tags if tags != None else [])

    # Helper filegroups (`<name>.cml`, `<name>.bind` when autobind is enabled,
    # `<name>.parser_hdrs`, `<name>.parser_srcs`, and `<name>.parser_rs`) expose
    # individual output groups for rules expecting single-group targets,
    # including the `driver_component()`, `dml_parser_cc_library()`, and
    # `dml_parser_rust_library()` symbolic macros (whose targets are checked
    # for visibility as if they were in //build/bazel/rules/drivers).
    if visibility == None:
        helper_visibility = ["//build/bazel/rules/drivers:__subpackages__"]
    elif "//visibility:public" in visibility or Label("//visibility:public") in visibility:
        helper_visibility = visibility
    else:
        helper_visibility = [
            v
            for v in visibility
            if v not in ("//visibility:private", Label("//visibility:private"))
        ] + ["//build/bazel/rules/drivers:__subpackages__"]
    groups = ["cml", "parser_hdrs", "parser_srcs", "parser_rs"]
    if not disable_autobind:
        groups.append("bind")
    for group in groups:
        native.filegroup(
            name = name + "." + group,
            srcs = [":" + name],
            output_group = group,
            tags = inner_tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
            visibility = helper_visibility,
        )
