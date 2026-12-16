# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Internal rule for checking component manifest includes against `expect_includes()`."""

load(
    "@fuchsia_rules_common//components:providers.bzl",
    "FuchsiaComponentManifestInfo",
)
load(
    "//build/bazel/aspects:component_manifests.bzl",
    "collect_component_manifests_aspect",
)
load(
    "//build/bazel/rules/components:expect_includes.bzl",
    "FuchsiaExpectedIncludesInfo",
)

# Internal to in-tree component and driver rules; do not expand visibility
# outside `//build/bazel/rules/...`.
visibility([
    "//build/bazel/rules/components/...",
    "//build/bazel/rules/drivers/...",
])

# `FuchsiaComponentManifestInfo` from `@fuchsia_rules_common` only carries the
# compiled `.cm` output file, whereas `cmc check-includes` must inspect the
# uncompiled `.cml` source file and its `includes` shards in the action sandbox.
# Because `fx_component_manifest` (which receives `manifest` and `includes`) and
# `fx_component` / `driver_component` (which receive `deps` carrying
# `expect_includes()`) are separate targets, `fx_component_manifest` attaches
# this provider so `fx_check_includes` can access the source `.cml` and its
# shard inputs.
FxComponentManifestSourcesInfo = provider(
    doc = "Carries the source `.cml` file and `includes` shards from `fx_component_manifest` to `fx_check_includes`.",
    fields = {
        "source_manifest": "The uncompiled `.cml` File passed to `fx_component_manifest`.",
        "includes": "A `depset[File]` of `.cml` shard files passed in `includes` to `fx_component_manifest`.",
    },
)

def _fx_check_includes_impl(ctx):
    enforced_shards = depset(
        transitive = [
            dep[FuchsiaExpectedIncludesInfo].enforced_shards
            for dep in ctx.attr.deps
            if FuchsiaExpectedIncludesInfo in dep
        ],
    )
    transitive_shards = depset(
        transitive = [
            dep[FuchsiaExpectedIncludesInfo].transitive_shards
            for dep in ctx.attr.deps
            if FuchsiaExpectedIncludesInfo in dep
        ],
    )
    manifest_info = ctx.attr.compiled_manifest[FuchsiaComponentManifestInfo]
    sources_info = ctx.attr.compiled_manifest[FxComponentManifestSourcesInfo]
    enforced_list = enforced_shards.to_list()
    if not enforced_list:
        return [
            ctx.attr.compiled_manifest[DefaultInfo],
            manifest_info,
        ]

    manifest_in = sources_info.source_manifest
    stamp_file = ctx.actions.declare_file(ctx.label.name + ".stamp")

    args = ctx.actions.args()
    args.add("--stamp", stamp_file)
    args.add("check-includes")
    args.add(manifest_in)
    args.add_all([s.short_path for s in enforced_list])
    args.add("--includeroot", ".")
    args.add("--includepath", manifest_in.dirname)
    args.add("--includepath", "sdk/lib")

    ctx.actions.run(
        executable = ctx.executable._cmc_tool,
        arguments = [args],
        inputs = depset(
            [manifest_in],
            transitive = [sources_info.includes, transitive_shards],
        ),
        outputs = [stamp_file],
        mnemonic = "CmcCheckIncludes",
    )

    return [
        ctx.attr.compiled_manifest[DefaultInfo],
        manifest_info,
        OutputGroupInfo(_validation = depset([stamp_file])),
    ]

fx_check_includes = rule(
    doc = """Verifies that a component manifest includes all expected shards from its dependencies.

    Inspects `deps` via `collect_component_manifests_aspect` for
    `FuchsiaExpectedIncludesInfo`. If any `enforced_shards` are present, runs
    `cmc check-includes` on the source `.cml` manifest from `compiled_manifest`
    and registers the validation stamp in `OutputGroupInfo._validation`.
    """,
    implementation = _fx_check_includes_impl,
    attrs = {
        "compiled_manifest": attr.label(
            doc = "The `fx_component_manifest` target for the component.",
            providers = [
                FuchsiaComponentManifestInfo,
                FxComponentManifestSourcesInfo,
            ],
            mandatory = True,
        ),
        "deps": attr.label_list(
            doc = "Dependencies of the component to inspect for expected includes.",
            aspects = [collect_component_manifests_aspect],
        ),
        "_cmc_tool": attr.label(
            doc = "The path to the component manifest compiler (cmc) tool.",
            default = "//tools/cmc:cmc",
            executable = True,
            cfg = "exec",
        ),
    },
    provides = [FuchsiaComponentManifestInfo],
)
