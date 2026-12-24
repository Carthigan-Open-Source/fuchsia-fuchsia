# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `dml_parsed()`, which dumps a board's compiled DML config and checks it against a golden."""

load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules:golden_files.bzl", "verify_golden_files")
load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")
load(":providers.bzl", "BoardDmlInfo")

visibility(["//..."])

def _dml_parsed_dump_impl(ctx):
    board_config = ctx.attr.dml[BoardDmlInfo].board_config
    output = ctx.actions.declare_file(ctx.attr.output_name)
    dumper = ctx.executable.dumper if ctx.executable.dumper else ctx.executable._default_dumper

    args = ctx.actions.args()
    args.add(board_config)
    args.add(output)

    ctx.actions.run(
        executable = dumper,
        arguments = [args],
        inputs = [board_config],
        outputs = [output],
        mnemonic = "DmlDumpParsed",
        progress_message = "Dumping parsed DML config for %{label}",
    )
    return [DefaultInfo(files = depset([output]))]

_dml_parsed_dump = rule(
    doc = "Runs a host DML config dumper on `board-config.fidl` to produce a `.dml.parsed` text file.",
    implementation = _dml_parsed_dump_impl,
    attrs = {
        "dml": attr.label(
            doc = "The `board_dml_outputs()` target.",
            mandatory = True,
            providers = [BoardDmlInfo],
        ),
        "dumper": attr.label(
            doc = "Optional board-specific host dumper binary.",
            executable = True,
            cfg = "exec",
        ),
        "output_name": attr.string(
            doc = "Name of the generated `.dml.parsed` candidate file.",
            mandatory = True,
        ),
        "_default_dumper": attr.label(
            default = "//src/devices/board/lib/dml-config:dml-dump-parsed",
            executable = True,
            cfg = "exec",
        ),
    },
)

def _dml_parsed_check_impl(ctx):
    if ctx.attr.validation_error:
        fail("{}: {}".format(ctx.label, ctx.attr.validation_error))
    stamp_files = ctx.attr.golden_check[DefaultInfo].files
    return [
        DefaultInfo(files = stamp_files),
        # `dml_parsed()` targets can be listed in `driver_component(deps = ...)`
        # so building the board component runs the golden check without
        # packaging the verification stamp file.
        FuchsiaPackageResourcesInfo(resources = []),
        OutputGroupInfo(_validation = stamp_files),
    ]

# LINT.IfChange(dml_parsed_check_rule)
_dml_parsed_check = rule(
    doc = "Exposes the `.dml.parsed` golden verification result without contributing package resources.",
    implementation = _dml_parsed_check_impl,
    attrs = {
        "golden_check": attr.label(
            doc = "The `verify_golden_files()` target.",
            mandatory = True,
        ),
        "validation_error": attr.string(
            doc = "Analysis-time validation error reported when invalid macro attributes were passed.",
        ),
    },
    provides = [FuchsiaPackageResourcesInfo],
)
# LINT.ThenChange(//tools/devshell/contrib/check-goldens.py:bazel_golden_rules)

def _dml_parsed_impl(
        name,
        visibility,
        dml,
        golden,
        srcs,
        crate_root,
        deps,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    validation_error = ""
    if not srcs and (crate_root != None or deps):
        validation_error = "`crate_root` and `deps` can only be set when `srcs` is non-empty."

    inner_tags = ["manual"] + (tags if tags != None else [])

    dumper = None
    if srcs:
        dumper_name = name + "_dumper"
        rustc_binary(
            name = dumper_name,
            crate_name = dumper_name.replace("-", "_").replace(".", "_"),
            srcs = srcs,
            crate_root = crate_root,
            edition = "2024",
            deps = deps + [
                dep
                for dep in (
                    Label("//src/devices/board/lib/dml-config"),
                    Label("//third_party/rust_crates/vendor:anyhow"),
                )
                if dep not in deps
            ],
            tags = inner_tags,
            target_compatible_with = HOST_OS_CONSTRAINTS,
            testonly = testonly,
        )
        dumper = ":" + dumper_name

    dump_name = name + ".dump"
    _dml_parsed_dump(
        name = dump_name,
        dml = dml,
        dumper = dumper,
        # Scope the candidate file under `name + "/"` so it cannot collide
        # with a checked-in golden named `<name>.dml.parsed` in the package.
        output_name = name + "/" + name + ".dml.parsed",
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    golden_name = name + ".golden"
    verify_golden_files(
        name = golden_name,
        candidate_files = [":" + dump_name],
        golden_file = golden,
        message = "Copy the regenerated `.dml.parsed` file over the golden, or update the `.dml` file.",
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    _dml_parsed_check(
        name = name,
        golden_check = ":" + golden_name,
        validation_error = validation_error,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
        **kwargs
    )

dml_parsed = macro(
    doc = """Dumps a board's compiled `board-config.fidl` to text and checks it against a golden.

    Runs a host DML parser dumper on the `board-config.fidl` generated by `dml`
    (`board_dml_outputs()`) to produce a sorted `.dml.parsed` representation
    (`platform_bus_nodes`, `composite_node_specs`, and `iommus`) and compares it
    against `golden`.

    May be built directly or listed in `driver_component(deps = ...)` without
    contributing files to the Fuchsia package.

    GN equivalent: `dml_parsed()` in //build/drivers/dml.gni.
    """,
    implementation = _dml_parsed_impl,
    inherit_attrs = _dml_parsed_check,
    attrs = {
        "dml": attr.label(
            doc = """The `board_dml_outputs()` target to dump.

            GN equivalent: `dml_label`
            """,
            mandatory = True,
            providers = [BoardDmlInfo],
        ),
        "golden": attr.label(
            doc = "Checked-in `.dml.parsed` golden file to compare against.",
            mandatory = True,
            allow_single_file = True,
        ),
        "srcs": attr.label_list(
            doc = """Optional Rust source files for a board-specific host dumper binary.

            When omitted, uses the default
            `//src/devices/board/lib/dml-config:dml-dump-parsed` binary.
            GN equivalent: `sources`
            """,
            allow_files = [".rs"],
            default = [],
            configurable = False,
        ),
        "crate_root": attr.label(
            doc = """Crate root for the board-specific host dumper binary when `srcs` is set.

            GN equivalent: `source_root`
            """,
            allow_single_file = [".rs"],
            configurable = False,
        ),
        "deps": attr.label_list(
            doc = "Additional Rust crate dependencies for the board-specific host dumper binary when `srcs` is set.",
            default = [],
            configurable = False,
        ),
        "golden_check": None,
        "validation_error": None,
    },
)
