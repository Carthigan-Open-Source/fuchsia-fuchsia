# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule for defining a devicetree fragment (`.dtsi` or `.dtsi.S`)."""

load("@fuchsia_rules_common//devicetree:providers.bzl", "FuchsiaDeviceTreeSegmentInfo")
load(
    ":dts_common.bzl",
    "DTS_PREPROCESS_ATTRS",
    "collect_dts_deps",
    "preprocess_dts_source",
)

visibility([
    "//boards/...",
    "//build/bazel/rules/devicetree/...",
    "//examples/...",
    "//sdk/...",
    "//src/...",
    "//vendor/...",
    "//zircon/...",
])

def _devicetree_fragment_impl(ctx):
    if len(ctx.files.srcs) != 1:
        fail("devicetree_fragment() requires exactly one `.dtsi` or `.dtsi.S` file in `srcs`, got %d." % len(ctx.files.srcs))

    source = ctx.files.srcs[0]
    if not (source.basename.endswith(".dtsi") or source.basename.endswith(".dtsi.S")):
        fail("devicetree_fragment() `srcs` file must end with `.dtsi` or `.dtsi.S`, got `%s`." % source.basename)

    deps_info = collect_dts_deps(deps = ctx.attr.deps)
    rel_source = source.short_path.removeprefix("../")

    # Stage each fragment in an isolated directory tree that mirrors its
    # workspace-relative path so downstream `/include/` directives can match
    # either the workspace-root-relative path (`path/to/foo.dtsi`) or the
    # fragment's own directory (`foo.dtsi`) without exposing undeclared files.
    if source.basename.endswith(".dtsi.S"):
        rel_dtsi = rel_source.removesuffix(".S")
        stage_prefix = "_devicetree_fragment." + ctx.label.name + ".preprocessed"
        staged_dtsi = ctx.actions.declare_file(stage_prefix + "/" + rel_dtsi)
        preprocess_dts_source(
            ctx,
            source = source,
            output_file = staged_dtsi,
            deps_info = deps_info,
        )
        default_output = staged_dtsi
        direct_files = [staged_dtsi]
    else:
        rel_dtsi = rel_source
        stage_prefix = "_devicetree_fragment." + ctx.label.name + ".staged"
        staged_dtsi = ctx.actions.declare_file(stage_prefix + "/" + rel_dtsi)
        ctx.actions.symlink(
            output = staged_dtsi,
            target_file = source,
        )
        default_output = source
        direct_files = [staged_dtsi, source]

    stage_root = staged_dtsi.path.removesuffix("/" + rel_dtsi)
    direct_includes = [stage_root, staged_dtsi.dirname]

    return [
        DefaultInfo(
            files = depset([default_output]),
        ),
        FuchsiaDeviceTreeSegmentInfo(
            includes = depset(
                direct = direct_includes,
                transitive = deps_info.fragment_includes,
            ),
            files = depset(
                direct = direct_files,
                transitive = deps_info.fragment_files,
            ),
        ),
    ]

devicetree_fragment = rule(
    doc = """Defines a devicetree fragment (`.dtsi` or `.dtsi.S`) that can be included by other devicetrees.

    Equivalent to GN `devicetree_fragment()` in //build/devicetree/devicetree.gni.
    Files ending in `.dtsi.S` are preprocessed with Clang before being included by
    downstream `devicetree_fragment()`, `dtb()`, or `devicetree()` targets.
    """,
    implementation = _devicetree_fragment_impl,
    provides = [FuchsiaDeviceTreeSegmentInfo],
    attrs = DTS_PREPROCESS_ATTRS | {
        "srcs": attr.label_list(
            doc = "Singleton list containing the `.dtsi` or `.dtsi.S` fragment file.",
            allow_files = [".dtsi", ".dtsi.S"],
            mandatory = True,
        ),
    },
)
