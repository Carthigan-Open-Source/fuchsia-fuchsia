# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rules and macros for building Starnix containers from Docker archives."""

load(
    "@fuchsia_rules_common//:utils.bzl",
    "make_resource_struct",
)
load(
    "@fuchsia_rules_common//packages:resources.bzl",
    "package_resources_providers",
)
load(
    "//build/bazel/rules/components:fx_component.bzl",
    "fx_component",
    "fx_component_manifest",
)
load(
    "//src/starnix/containers/debian:ext4_to_pkg.bzl",
    "fx_package",
)

visibility([
    "//src/starnix/...",
    "//vendor/google/...",
])

_DockerContainerManifestsInfo = provider(
    doc = "Generated CML manifests for a Starnix Docker container.",
    fields = {
        "container_manifest": "File for the container component manifest (.cml).",
        "default_command_manifest": "File for the default command component manifest (.cml).",
    },
)

def _tar_to_pkg_impl(ctx):
    prefix = ctx.attr.prefix.removesuffix("/")
    if not prefix or prefix.startswith("/"):
        fail("prefix must be a non-empty relative path without a leading '/', got: %r" % ctx.attr.prefix)

    out_dir = ctx.actions.declare_directory(ctx.label.name)
    args = ctx.actions.args()
    args.add(ctx.file.input)
    args.add(out_dir.path)
    args.add(prefix)
    args.add(ctx.attr.format)

    # Note: `tar_to_pkg_bin` writes `out_dir/manifest.fini` from an unordered
    # `HashMap`; `ext4_to_pkg.bzl` sorts the manifest downstream.
    ctx.actions.run(
        executable = ctx.executable._tar_to_pkg,
        arguments = [args],
        inputs = [ctx.file.input],
        outputs = [out_dir],
        mnemonic = "TarToPkg",
        progress_message = "Running tar_to_pkg for %{label}",
    )

    return package_resources_providers(
        ctx,
        [
            make_resource_struct(
                src = out_dir,
                dest = prefix,
            ),
        ],
    )

_tar_to_pkg = rule(
    doc = """Converts a tarball or Docker archive into Starnix remote_bundle package resources.

    Private helper: emits a `TreeArtifact` containing `manifest.fini`, which
    only `ext4_to_pkg.bzl`'s `fx_package()` merges into a package manifest.
    Bazel counterpart of `tar_to_pkg()` in
    //src/starnix/tools/tar_to_pkg/tar_to_pkg.gni.
    """,
    implementation = _tar_to_pkg_impl,
    attrs = {
        "input": attr.label(
            doc = "The tarball or Docker archive file to extract.",
            allow_single_file = True,
            mandatory = True,
        ),
        "prefix": attr.string(
            doc = "Package destination directory prefix (e.g. 'data/system').",
            mandatory = True,
        ),
        "format": attr.string(
            doc = "Input archive format ('tarball' or 'docker-archive').",
            values = ["tarball", "docker-archive"],
            mandatory = True,
        ),
        "_tar_to_pkg": attr.label(
            default = "//src/starnix/tools/tar_to_pkg:tar_to_pkg_bin",
            executable = True,
            cfg = "exec",
        ),
    },
)

def _gen_docker_container_impl(ctx):
    container_manifest = ctx.actions.declare_file(ctx.label.name + "_container.cml")
    default_command_manifest = ctx.actions.declare_file(ctx.label.name + "_default_command.cml")

    args = ctx.actions.args()
    args.add(ctx.file.input)
    args.add(container_manifest)
    args.add(default_command_manifest)
    args.add("--container-name", ctx.attr.container_name)
    args.add_all(ctx.attr.container_features, before_each = "--features")

    ctx.actions.run(
        executable = ctx.executable._gen_docker_container,
        arguments = [args],
        inputs = [ctx.file.input],
        outputs = [container_manifest, default_command_manifest],
        mnemonic = "GenDockerContainer",
        progress_message = "Generating Starnix container manifests for %{label}",
    )

    return [
        DefaultInfo(files = depset([container_manifest, default_command_manifest])),
        _DockerContainerManifestsInfo(
            container_manifest = container_manifest,
            default_command_manifest = default_command_manifest,
        ),
    ]

_gen_docker_container = rule(
    doc = """Generates container and default-command CML manifests from a Docker archive.

    Private helper: emits both `.cml` files in `DefaultInfo`, selected via
    `_select_docker_container_manifest`.
    Bazel counterpart of `gen_docker_container()` in
    //src/starnix/tools/gen_docker_container/gen_docker_container.gni.
    """,
    implementation = _gen_docker_container_impl,
    attrs = {
        "input": attr.label(
            doc = "The Docker archive file.",
            allow_single_file = True,
            mandatory = True,
        ),
        "container_name": attr.string(
            doc = "The name of the container.",
            mandatory = True,
        ),
        "container_features": attr.string_list(
            doc = "Starnix features to add to the container manifest (GN equivalent: `features`).",
        ),
        "_gen_docker_container": attr.label(
            default = "//src/starnix/tools/gen_docker_container",
            executable = True,
            cfg = "exec",
        ),
    },
)

def _select_docker_container_manifest_impl(ctx):
    info = ctx.attr.manifests[_DockerContainerManifestsInfo]
    selected = info.container_manifest if ctx.attr.kind == "container" else info.default_command_manifest
    return [DefaultInfo(files = depset([selected]))]

_select_docker_container_manifest = rule(
    doc = "Exposes a single generated CML file from `gen_docker_container()`.",
    implementation = _select_docker_container_manifest_impl,
    attrs = {
        "manifests": attr.label(
            doc = "The `gen_docker_container()` target.",
            providers = [_DockerContainerManifestsInfo],
            mandatory = True,
        ),
        "kind": attr.string(
            doc = "Which manifest to select ('container' or 'default_command').",
            values = ["container", "default_command"],
            mandatory = True,
        ),
    },
)

def _starnix_docker_container_impl(
        name,
        visibility,
        input,
        package_name,
        container_features,
        resources,
        testonly,
        tags,
        target_compatible_with):
    tags = tags or []
    inner_tags = tags + ["manual"]

    system_image_name = name + "_system_image"
    _tar_to_pkg(
        name = system_image_name,
        input = input,
        prefix = "data/system",
        format = "docker-archive",
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    manifests_name = name + "_container_manifests"
    _gen_docker_container(
        name = manifests_name,
        input = input,
        container_name = package_name,
        container_features = container_features,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    container_cml_name = name + "_container_cml"
    _select_docker_container_manifest(
        name = container_cml_name,
        manifests = ":" + manifests_name,
        kind = "container",
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    container_manifest_name = name + "_container_manifest"
    fx_component_manifest(
        name = container_manifest_name,
        component_name = package_name + "_container",
        includes = ["//src/starnix/containers:container.shard"],
        manifest = ":" + container_cml_name,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    container_name = name + "_container"
    fx_component(
        name = container_name,
        compiled_manifest = ":" + container_manifest_name,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

    default_command_cml_name = name + "_default_command_cml"
    _select_docker_container_manifest(
        name = default_command_cml_name,
        manifests = ":" + manifests_name,
        kind = "default_command",
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    default_command_manifest_name = name + "_default_command_manifest"
    fx_component_manifest(
        name = default_command_manifest_name,
        component_name = package_name + "_default_command",
        manifest = ":" + default_command_cml_name,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    default_command_name = name + "_default_command"
    fx_component(
        name = default_command_name,
        compiled_manifest = ":" + default_command_manifest_name,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

    # Reuse `ext4_to_pkg.bzl`'s `fx_package()` because it merges `manifest.fini`
    # directory outputs from `tar_to_pkg()`/`ext4_to_pkg()` into the package
    # manifest, which `//build/bazel/rules/packages:fx_package.bzl` does not yet
    # handle directly.
    fx_package(
        name = name,
        package_name = package_name,
        components = [
            ":" + container_name,
            ":" + default_command_name,
        ],
        resources = [
            ":" + system_image_name,
            "//src/starnix/containers:default_init",
        ] + resources,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

starnix_docker_container = macro(
    doc = """Creates a Fuchsia package for a Starnix container from a Docker archive.

    The component URL of the Starnix container is:

      fuchsia-pkg://fuchsia.com/${package_name}#meta/${package_name}_container.cm

    The default command component URL is:

      fuchsia-pkg://fuchsia.com/${package_name}#meta/${package_name}_default_command.cm

    Bazel counterpart of `starnix_docker_container()` in
    //src/starnix/build/starnix_docker_container.gni.
    """,
    implementation = _starnix_docker_container_impl,
    attrs = {
        "input": attr.label(
            doc = "The Docker archive file.",
            allow_single_file = True,
            mandatory = True,
        ),
        "package_name": attr.string(
            doc = "The name of the package and container to create.",
            mandatory = True,
            configurable = False,
        ),
        "container_features": attr.string_list(
            doc = "Starnix features to add to the container manifest (GN equivalent: `features`).",
            default = [],
        ),
        "resources": attr.label_list(
            doc = "Additional package resources to include in the container package.",
            default = [],
        ),
        "testonly": attr.bool(
            doc = "Standard meaning.",
            default = False,
            configurable = False,
        ),
        "tags": attr.string_list(
            doc = "Standard meaning.",
            default = [],
            configurable = False,
        ),
        "target_compatible_with": attr.label_list(
            doc = "Target compatibility constraints.",
            default = ["@platforms//os:fuchsia"],
        ),
    },
)
