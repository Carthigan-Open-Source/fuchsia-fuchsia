# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Non-SDK rules for collecting Assembly Input Bundles into platform artifacts."""

load("@fuchsia_build_info//:args.bzl", "build_info_version", "target_cpu")
load("@fuchsia_rules_common//:local_actions.bzl", "LOCAL_ONLY_ACTION_KWARGS")
load(
    "@fuchsia_rules_common//assembly:providers.bzl",
    "AssemblyInputBundleInfo",
    "PlatformArtifactsInfo",
)
load(
    "//build/bazel/platforms:validation.bzl",
    "FUCHSIA_PLATFORM_ONLY_ATTRS",
    "SDK_TO_PLATFORM_TRANSITION_ATTRS",
    "validate_fuchsia_platform_only",
    "validate_fuchsia_sdk_only",
)
load("//build/bazel/platforms/transitions:transitions.bzl", "sdk_to_platform_transition")
load(
    "//build/bazel/rules/host:strip_binary.bzl",
    "STRIP_HOST_BINARY_ATTRS",
    "strip_host_binary_action",
)

visibility(["//build/bazel/assembly/assembly_input_bundles", "//bundles/assembly"])

def _platform_artifacts_impl(ctx):
    validate_fuchsia_platform_only(
        ctx,
        "platform_artifacts",
        sdk_alternative = (
            "Use the targets in `//build/bazel/assembly/assembly_input_bundles` " +
            "to reference platform artifacts from the SDK platform (`fuchsia_sdk`)."
        ),
    )

    # Now proceed with the actual implementation

    out_dir = ctx.actions.declare_directory(ctx.label.name + "/platform_artifacts")

    aib_list = []

    for aib in ctx.attr.assembly_input_bundles:
        info = aib[AssemblyInputBundleInfo]
        aib_list.append({
            "name": info.name,
            "path": info.directory,
        })

    aib_list_file = ctx.actions.declare_file(ctx.label.name + "_aib_list.json")
    ctx.actions.write(
        output = aib_list_file,
        content = json.encode_indent(aib_list),
    )

    inputs = [aib_list_file] + ctx.files.assembly_input_bundles

    args = ctx.actions.args()
    args.add("generate")
    args.add("platform-artifacts")
    args.add("--name", target_cpu)
    args.add("--aib-list", aib_list_file.path)
    args.add("--repo", "fuchsia")
    args.add("--version", build_info_version)
    args.add("--output", out_dir.path)

    # A depfile is required by the tool arguments struct
    depfile = ctx.actions.declare_file(ctx.label.name + ".depfile")
    args.add("--depfile", depfile.path)

    # Gather host tools
    host_tools = [
        ctx.file._assembly_tool,
        ctx.file._blobfs_tool,
        ctx.file._fvm_tool,
        ctx.file._zbi_tool,
        ctx.executable._cmc_tool,
        ctx.executable._fxfs_pbtool,
    ]

    for tool in host_tools:
        stripped_tool = ctx.actions.declare_file(
            ctx.label.name + "/stripped_tools/" + tool.basename,
        )
        strip_host_binary_action(ctx, src = tool, output = stripped_tool)
        inputs.append(stripped_tool)
        args.add("--tools", stripped_tool)

    ctx.actions.run(
        inputs = inputs,
        outputs = [out_dir, depfile],
        executable = ctx.executable._tool,
        arguments = [args],
        mnemonic = "PlatformArtifacts",
        progress_message = "Generating Platform Artifacts %s" % ctx.label.name,
        **LOCAL_ONLY_ACTION_KWARGS
    )

    return [
        DefaultInfo(files = depset([out_dir])),
        PlatformArtifactsInfo(
            root = out_dir.path,
            files = [out_dir],
        ),
    ]

platform_artifacts = rule(
    doc = "Generates a directory of platform artifacts for out-of-tree consumption.",
    implementation = _platform_artifacts_impl,
    provides = [PlatformArtifactsInfo],
    attrs = {
        "assembly_input_bundles": attr.label_list(
            mandatory = True,
            providers = [AssemblyInputBundleInfo],
            doc = "List of AIB targets to include.",
        ),
        "_assembly_tool": attr.label(
            default = "@gn_targets//toolchain_host_x64/build/assembly/tools/assembly:assembly",
            allow_single_file = True,
        ),
        "_blobfs_tool": attr.label(
            default = "@gn_targets//toolchain_host_x64/src/storage/blobfs/tools:blobfs",
            allow_single_file = True,
        ),
        "_fvm_tool": attr.label(
            default = "@gn_targets//toolchain_host_x64/src/storage/bin/fvm:fvm",
            allow_single_file = True,
        ),
        "_zbi_tool": attr.label(
            default = "@gn_targets//toolchain_host_x64/zircon/tools/zbi:zbi",
            allow_single_file = True,
        ),
        "_cmc_tool": attr.label(
            default = "//tools/cmc:cmc",
            executable = True,
            cfg = "exec",
        ),
        "_fxfs_pbtool": attr.label(
            default = "//src/storage/fxfs/fxfs_pbtool:fxfs_pbtool",
            executable = True,
            cfg = "exec",
        ),
        "_tool": attr.label(
            default = "//build/assembly/tools/assembly_config",
            executable = True,
            cfg = "exec",
        ),
    } | FUCHSIA_PLATFORM_ONLY_ATTRS | STRIP_HOST_BINARY_ATTRS,
)

def _platform_artifacts_from_fuchsia_platform_impl(ctx):
    # While using the transition targets appears to be idempotent, and doesn't cause problems,
    # we'll make sure people using the 'fuchsia_platform' configuration don't use these targets
    # and instead depend on the ones that are meant to be used from 'fuchsia_sdk'.
    validate_fuchsia_sdk_only(
        ctx,
        "platform_artifacts_from_fuchsia_platform",
        platform_alternative = (
            "Depend on the underlying `fuchsia_platform` target directly when " +
            "already in `fuchsia_platform`."
        ),
    )

    actual = ctx.attr.platform_artifacts[0]
    return [
        actual[DefaultInfo],
        actual[PlatformArtifactsInfo],
    ]

platform_artifacts_from_fuchsia_platform = rule(
    doc = "Transition target that returns the platform_artifacts from the non-sdk fuchsia_platform configuration, for use in the sdk-based rules.",
    implementation = _platform_artifacts_from_fuchsia_platform_impl,
    provides = [PlatformArtifactsInfo],
    attrs = {
        "platform_artifacts": attr.label(
            mandatory = True,
            providers = [DefaultInfo, PlatformArtifactsInfo],
            cfg = sdk_to_platform_transition,
        ),
    } | SDK_TO_PLATFORM_TRANSITION_ATTRS,
)
