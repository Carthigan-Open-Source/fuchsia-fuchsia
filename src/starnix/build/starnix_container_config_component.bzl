# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Symbolic macros for Starnix container configuration components and shards."""

load(
    "//build/bazel/rules/components:fx_component.bzl",
    "fx_component",
    "fx_component_manifest",
)

visibility([
    "//src/starnix/tests/...",
    "//src/storage/fshost/...",
    "//vendor/google/...",
])

def _generate_container_config_manifest_impl(ctx):
    overrides_file = ctx.actions.declare_file(ctx.label.name + ".overrides.json")
    ctx.actions.write(output = overrides_file, content = ctx.attr.overrides)

    output_cml = ctx.actions.declare_file(ctx.label.name + ".cml")
    args = ctx.actions.args()
    args.add("--schema", ctx.file._schema)
    args.add("--overrides", overrides_file)
    args.add("--output", output_cml)

    ctx.actions.run(
        executable = ctx.executable._tool,
        arguments = [args],
        inputs = [ctx.file._schema, overrides_file],
        outputs = [output_cml],
        mnemonic = "StarnixContainerConfigComponent",
        progress_message = "Generating Starnix container config manifest %{output}",
    )
    return [DefaultInfo(files = depset([output_cml]))]

_generate_container_config_manifest = rule(
    doc = "Generates a component manifest exposing Starnix container config capabilities.",
    implementation = _generate_container_config_manifest_impl,
    attrs = {
        "overrides": attr.string(
            doc = "JSON-encoded object of container config key overrides.",
            default = "{}",
        ),
        "_schema": attr.label(
            default = "//src/starnix/containers:container_config.shard.cml",
            allow_single_file = True,
        ),
        "_tool": attr.label(
            default = "//src/starnix/build:generate_container_config_component",
            executable = True,
            cfg = "exec",
        ),
    },
)

def _generate_container_config_shard_impl(ctx):
    output_shard = ctx.actions.declare_file(ctx.label.name + ".shard.cml")
    args = ctx.actions.args()
    args.add("--schema", ctx.file._schema)
    args.add("--output", output_shard)
    args.add("--offer-from", ctx.attr.offer_from)
    for offer_target in ctx.attr.offer_to:
        args.add("--offer-to", offer_target)

    ctx.actions.run(
        executable = ctx.executable._tool,
        arguments = [args],
        inputs = [ctx.file._schema],
        outputs = [output_shard],
        mnemonic = "StarnixContainerConfigOffers",
        progress_message = "Generating Starnix container config offer shard %{output}",
    )
    return [DefaultInfo(files = depset([output_shard]))]

_generate_container_config_shard = rule(
    doc = "Generates a CML shard offering Starnix container config capabilities.",
    implementation = _generate_container_config_shard_impl,
    attrs = {
        "offer_from": attr.string(
            doc = "CF `from` for config capability offers.",
            mandatory = True,
        ),
        "offer_to": attr.string_list(
            doc = "CF `to` targets for config capability offers.",
            mandatory = True,
        ),
        "_schema": attr.label(
            default = "//src/starnix/containers:container_config.shard.cml",
            allow_single_file = True,
        ),
        "_tool": attr.label(
            default = "//src/starnix/build:generate_container_config_shard",
            executable = True,
            cfg = "exec",
        ),
    },
)

def _starnix_container_config_component_impl(
        name,
        visibility,
        config,
        testonly,
        tags,
        target_compatible_with):
    tags = tags or []
    generated_name = name + ".generated"
    _generate_container_config_manifest(
        name = generated_name,
        overrides = config,
        testonly = testonly,
        tags = tags + ["manual"],
        target_compatible_with = target_compatible_with,
    )

    manifest_name = name + ".manifest"
    fx_component_manifest(
        name = manifest_name,
        component_name = name,
        manifest = ":" + generated_name,
        testonly = testonly,
        tags = tags + ["manual"],
        target_compatible_with = target_compatible_with,
    )

    fx_component(
        name = name,
        compiled_manifest = ":" + manifest_name,
        testonly = testonly,
        visibility = visibility,
        tags = tags,
        target_compatible_with = target_compatible_with,
    )

starnix_container_config_component = macro(
    doc = """Defines a component exposing configuration capabilities for a Starnix test container.

    Keys in the JSON-encoded `config` object must match the schema in
    `//src/starnix/containers/container_config.shard.cml`.
    """,
    implementation = _starnix_container_config_component_impl,
    attrs = {
        "config": attr.string(
            doc = "JSON-encoded object of container config overrides (for example via `json.encode({...})`).",
            default = "{}",
            configurable = False,
        ),
        "testonly": attr.bool(
            doc = "Whether the component is testonly.",
            default = False,
            configurable = False,
        ),
        "tags": attr.string_list(
            doc = "Tags forwarded to the component.",
            default = [],
            configurable = False,
        ),
        "target_compatible_with": attr.label_list(
            doc = "Target compatibility constraints.",
            default = [],
        ),
    },
)

def _starnix_container_config_offers_impl(
        name,
        visibility,
        offer_from,
        offer_to,
        testonly,
        tags,
        target_compatible_with):
    _generate_container_config_shard(
        name = name,
        offer_from = offer_from,
        offer_to = offer_to,
        testonly = testonly,
        visibility = visibility,
        tags = tags,
        target_compatible_with = target_compatible_with,
    )

starnix_container_config_offers = macro(
    doc = "Generates a CML shard offering all Starnix container configuration capabilities.",
    implementation = _starnix_container_config_offers_impl,
    attrs = {
        "offer_from": attr.string(
            doc = "CF `from` for config capability offers.",
            mandatory = True,
        ),
        "offer_to": attr.string_list(
            doc = "CF `to` targets for config capability offers.",
            mandatory = True,
        ),
        "testonly": attr.bool(
            doc = "Whether the generated shard is testonly.",
            default = False,
            configurable = False,
        ),
        "tags": attr.string_list(
            doc = "Tags forwarded to the generated shard.",
            default = [],
            configurable = False,
        ),
        "target_compatible_with": attr.label_list(
            doc = "Target compatibility constraints.",
            default = [],
        ),
    },
)
