# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `dml_outputs()`, which compiles a driver's DML file with dmlc."""

load("//build/bazel/rules:golden_files.bzl", "verify_golden_files")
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
        cml_basename = driver_name + ".cml.raw",
        namespace = _namespace(driver_name),
        generate_bind = not ctx.attr.disable_autobind,
        generate_rust = True,
    )
    cml = ctx.actions.declare_file(driver_name + ".cml")
    format_args = ctx.actions.args()
    format_args.add("format")
    format_args.add("-o", cml)
    format_args.add(gen.cml)
    ctx.actions.run(
        executable = ctx.executable._cmc,
        arguments = [format_args],
        inputs = [gen.cml],
        outputs = [cml],
        mnemonic = "CmcFormat",
    )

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
    doc = "Runs `dmlc compile-driver` and formats the generated component manifest.",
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
        "_cmc": attr.label(
            default = "//tools/cmc:cmc",
            executable = True,
            cfg = "exec",
        ),
    },
    provides = [DriverDmlBindInfo],
)

def _dml_outputs_rule_impl(ctx):
    gen = ctx.attr.gen
    groups = gen[OutputGroupInfo]
    output_groups = {
        "cml": groups.cml,
        "bind": groups.bind,
        "parser_hdrs": groups.parser_hdrs,
        "parser_srcs": groups.parser_srcs,
        "parser_rs": groups.parser_rs,
    }
    if ctx.attr.golden != None:
        output_groups["_validation"] = ctx.attr.golden[DefaultInfo].files
    return [
        gen[DefaultInfo],
        gen[DriverDmlBindInfo],
        OutputGroupInfo(**output_groups),
    ]

_dml_outputs_rule = rule(
    doc = "Forwards the outputs of `_dmlc_compile` and optionally checks them against checked-in goldens.",
    implementation = _dml_outputs_rule_impl,
    attrs = {
        "gen": attr.label(
            doc = "The `_dmlc_compile` target.",
            mandatory = True,
            providers = [DriverDmlBindInfo],
        ),
        "golden": attr.label(
            doc = "The golden verification target, or None to skip golden verification.",
            mandatory = False,
            default = None,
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
        golden_cml = None,
        golden_bind = None,
        verify_goldens = True,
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

    When `verify_goldens` is true (default), the generated `.cml` and `.bind`
    files are checked against checked-in goldens (`meta/{driver_name}.cml` and
    `meta/{driver_name}.bind` by default) in a validation action. Set
    `verify_goldens = False` for Bazel-only drivers without checked-in `.cml`
    and `.bind` files.

    This is a legacy macro because the default golden file labels must resolve
    in the calling package. It can become a symbolic macro when the goldens are
    deleted.

    GN equivalent: `fuchsia_driver_dml()` in //build/drivers/dml.gni.

    Args:
        name: Target name.
        dml: The `.dml` file.
        driver_name: Name of the driver, used for the generated file names and
            the parser namespace.
        component_name: Unused in Bazel, for GN conversion only (GN
            `{name}_manifest` component name).
        disable_autobind: If true, no bind rules are generated.
        golden_cml: Checked-in golden for the generated `.cml`. Defaults to
            `meta/{driver_name}.cml`.
        golden_bind: Checked-in golden for the generated `.bind`. Defaults to
            `meta/{driver_name}.bind`.
        verify_goldens: If true (default), verify the generated `.cml` and
            `.bind` files against checked-in goldens. Set to false to skip
            golden verification for Bazel-only drivers without checked-in
            `.cml`/`.bind` files.
        tags: Standard meaning.
        target_compatible_with: Standard meaning.
        testonly: Standard meaning.
        visibility: Standard meaning.
    """
    inner_tags = ["manual"] + (tags if tags != None else [])

    gen_name = name + ".gen"
    _dmlc_compile(
        name = gen_name,
        dml = dml,
        driver_name = driver_name,
        disable_autobind = disable_autobind,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    # TODO(https://fxbug.dev/584335219): Remove the golden checks, here and in
    # //build/drivers/dml.gni, when the Driver Framework team deletes the
    # checked-in `.cml` and `.bind` files.
    golden_label = None
    if verify_goldens:
        gen_cml_name = gen_name + ".cml"
        candidates = [":" + gen_cml_name]
        goldens = [golden_cml if golden_cml != None else "meta/{}.cml".format(driver_name)]
        native.filegroup(
            name = gen_cml_name,
            srcs = [":" + gen_name],
            output_group = "cml",
            tags = inner_tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
            visibility = ["//visibility:private"],
        )
        if not disable_autobind:
            gen_bind_name = gen_name + ".bind"
            native.filegroup(
                name = gen_bind_name,
                srcs = [":" + gen_name],
                output_group = "bind",
                tags = inner_tags,
                target_compatible_with = target_compatible_with,
                testonly = testonly,
                visibility = ["//visibility:private"],
            )
            candidates.append(":" + gen_bind_name)
            goldens.append(golden_bind if golden_bind != None else "meta/{}.bind".format(driver_name))
        elif golden_bind != None:
            fail("{}: `golden_bind` cannot be set when `disable_autobind = True`.".format(name))

        golden_name = name + ".golden"
        verify_golden_files(
            name = golden_name,
            candidate_files = candidates,
            golden_files = goldens,
            message = "Copy the regenerated files over the goldens, or update the `.dml` file.",
            tags = inner_tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
            visibility = ["//visibility:private"],
        )
        golden_label = ":" + golden_name
    elif golden_cml != None or golden_bind != None:
        fail("{}: `golden_cml` and `golden_bind` cannot be set when `verify_goldens = False`.".format(name))

    _dml_outputs_rule(
        name = name,
        gen = ":" + gen_name,
        golden = golden_label,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility if visibility != None else ["//visibility:private"],
    )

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
