# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Common resources and binary collection rules."""

load(
    "@fuchsia_rules_common//:utils.bzl",
    "get_target_deps_from_attributes",
    "make_resource_struct",
)
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaUnstrippedBinariesInfo",
    "FuchsiaUnstrippedBinaryInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaCollectedPackageResourcesInfo",
    "FuchsiaPackageInfo",
    "FuchsiaPackageResourcesInfo",
    "PackagedRuntimeInfo",
)
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_info.bzl", "CcSharedLibraryInfo")
load("@rules_cc//cc/common:debug_package_info.bzl", "DebugPackageInfo")

# Providers emitted by compiled C++ and Rust binary or library rules.
COMPILED_BINARY_PROVIDERS = (
    DebugPackageInfo,
    CcSharedLibraryInfo,
    CcInfo,
    RunEnvironmentInfo,
)

# Providers emitted by Fuchsia binary packaging wrappers.
PACKAGED_BINARY_PROVIDERS = (
    FuchsiaUnstrippedBinariesInfo,
    FuchsiaUnstrippedBinaryInfo,
)

def _check_not_compiled_binary(label, rule_name, attr_name, target):
    if any([p in target for p in PACKAGED_BINARY_PROVIDERS]):
        fail(
            "{}() target '{}' cannot wrap '{}' in `{}`. Pass `fx_packaged_binary()` targets directly to `fx_component(deps = ...)` or `fx_package(resources = ...)` instead of wrapping them in `{}()`.".format(
                rule_name,
                label,
                target.label,
                attr_name,
                rule_name,
            ),
        )
    if any([p in target for p in COMPILED_BINARY_PROVIDERS]):
        fail(
            "{}() target '{}' cannot reference compiled binary or library target '{}' in `{}` because it would be packaged unstripped and without runtime dependencies or debug symbols. Use `fx_packaged_binary()` instead.".format(
                rule_name,
                label,
                target.label,
                attr_name,
            ),
        )

def _check_dest_not_binary_dir(label, rule_name, dest, allow_binary_output_dir):
    normalized_dest = dest.removeprefix("/")
    if not allow_binary_output_dir and (
        normalized_dest == "bin" or normalized_dest.startswith("bin/")
    ):
        fail(
            "{}() target '{}' cannot install to '{}' (`bin/` is reserved for packaged binaries; use `fx_packaged_binary()` or set `allow_binary_output_dir = True` for non-ELF files such as shell scripts).".format(
                rule_name,
                label,
                dest,
            ),
        )

# Package Resource providers & rules

def package_resources_providers(ctx, resources):
    """Builds the standard providers for package resource rules.

    Args:
        ctx: Rule context.
        resources: List of resource structs created by `make_resource_struct()`.

    Returns:
        A list of providers (`FuchsiaPackageResourcesInfo`, `DefaultInfo`, and
        `OutputGroupInfo` with `_validation` when `ctx.attr.validations` is set).
    """
    providers = [
        FuchsiaPackageResourcesInfo(resources = resources),
        # Note: We create a package_resource for our cc_binary distributions
        # in the SDK and we need to export the default info as a root symlink
        # to access them. This needs to exist until fuchsia_cc.bzl does not
        # need to access the root_symlinks.
        DefaultInfo(
            runfiles = ctx.runfiles(
                root_symlinks = {r.dest: r.src for r in resources},
            ),
        ),
    ]
    validations = getattr(ctx.attr, "validations", [])
    if validations:
        validation_depsets = []
        for dep in validations:
            validation_depsets.append(dep[DefaultInfo].files)
            if OutputGroupInfo in dep and hasattr(dep[OutputGroupInfo], "_validation"):
                validation_depsets.append(dep[OutputGroupInfo]._validation)
        providers.append(
            OutputGroupInfo(
                _validation = depset(transitive = validation_depsets),
            ),
        )
    return providers

def _resource_impl(ctx):
    if ctx.attr.src != None:
        if len(ctx.attr.sources) > 0 or len(ctx.attr.outputs) > 0:
            fail("resource() cannot specify both `src`/`dest` and `sources`/`outputs`")
        if len(ctx.attr.dest) == 0:
            fail("dest must not be an empty string")

        _check_not_compiled_binary(ctx.label, "resource", "src", ctx.attr.src)
        _check_dest_not_binary_dir(
            ctx.label,
            "resource",
            ctx.attr.dest,
            ctx.attr.allow_binary_output_dir,
        )

        return package_resources_providers(ctx, [make_resource_struct(
            src = ctx.files.src[0],
            dest = ctx.attr.dest,
        )])

    if len(ctx.attr.outputs) != 1:
        fail("resource() requires either (`src` and `dest`) or (`sources` and a single-element `outputs` list)")

    out_pattern = ctx.attr.outputs[0]
    if len(out_pattern) == 0 or out_pattern.startswith("/"):
        fail("outputs in resource() must be a non-empty relative path")

    for src_target in ctx.attr.sources:
        _check_not_compiled_binary(ctx.label, "resource", "sources", src_target)

    _check_dest_not_binary_dir(
        ctx.label,
        "resource",
        out_pattern,
        ctx.attr.allow_binary_output_dir,
    )

    resources = []
    if "{{source_file_part}}" in out_pattern or "{{source_name_part}}" in out_pattern:
        for f in ctx.files.sources:
            stem = f.basename[:-len(f.extension) - 1] if f.extension else f.basename
            dest = out_pattern.replace("{{source_file_part}}", f.basename).replace("{{source_name_part}}", stem)
            if "{{" in dest:
                fail("unsupported placeholder in resource() outputs: '{}'".format(out_pattern))
            _check_dest_not_binary_dir(
                ctx.label,
                "resource",
                dest,
                ctx.attr.allow_binary_output_dir,
            )
            resources.append(make_resource_struct(src = f, dest = dest))
    else:
        if "{{" in out_pattern:
            fail("unsupported placeholder in resource() outputs: '{}'".format(out_pattern))
        if len(ctx.files.sources) != 1:
            fail("outputs without {{source_file_part}} requires a single file in sources")
        resources.append(make_resource_struct(
            src = ctx.files.sources[0],
            dest = out_pattern,
        ))

    return package_resources_providers(ctx, resources)

common_resource = rule(
    doc = """Shared rule implementation for `resource()` targets.""",
    implementation = _resource_impl,
    attrs = {
        "src": attr.label(
            doc = "The single resource file to include in the package.",
            allow_single_file = True,
        ),
        "dest": attr.string(
            doc = "The path where `src` will be installed in the package. Cannot start with `bin/` unless `allow_binary_output_dir` is True.",
            default = "",
        ),
        "sources": attr.label_list(
            doc = "The list of resource files to include in the package (used with `outputs`).",
            allow_files = True,
            default = [],
        ),
        "outputs": attr.string_list(
            doc = "A list of one runtime path pattern (such as `['data/{{source_file_part}}']`) when using `sources`.",
            default = [],
        ),
        "allow_binary_output_dir": attr.bool(
            doc = "Whether to allow installing non-ELF files (such as shell scripts) into `bin/`.",
            default = False,
        ),
        "data_deps": attr.label_list(
            doc = "Additional resource targets to include in the package when this resource is included.",
            default = [],
        ),
        "validations": attr.label_list(
            doc = """Validation targets whose actions run whenever this resource is built.

            Default outputs (`DefaultInfo.files`) and any `_validation` output group
            from each listed target are attached to this target's `_validation` output
            group, so Bazel executes them whenever this resource or a package containing
            it is built without packaging their outputs.
            """,
            default = [],
        ),
    },
)

def _sdk_resource_impl(name, src, dest, **kwargs):
    common_resource(
        name = name,
        src = src,
        dest = dest,
        **kwargs
    )

resource = macro(
    doc = """Declares a resource to be included in a Fuchsia package.

`src` can be a static file or something generated by another rule. Compiled
binaries and libraries cannot be packaged as resources; use
`fx_packaged_binary()` instead.

`dest` must be a path relative to /. Installing directly into `bin/` is
disallowed unless `allow_binary_output_dir = True` (intended only for non-ELF
files like shell scripts).

This rule can be added as a dependency of a fuchsia_package and it
will be added to the final package contents.
""",
    implementation = _sdk_resource_impl,
    inherit_attrs = common_resource,
    attrs = {
        "src": attr.label(
            doc = "The resource to include in the package.",
            mandatory = True,
            allow_single_file = True,
        ),
        "dest": attr.string(
            doc = "The path where this will be installed in the package. Cannot start with `bin/` unless `allow_binary_output_dir` is True.",
            mandatory = True,
        ),
        "sources": None,
        "outputs": None,
    },
)

fuchsia_package_resource = resource

def _fuchsia_package_resource_collection_impl(ctx):
    resources = []

    for dep in ctx.attr.resources:
        resources.extend(dep[FuchsiaPackageResourcesInfo].resources)

    return package_resources_providers(ctx, resources)

fuchsia_package_resource_collection = rule(
    doc = """Declares a collection of resources to be included in a Fuchsia package.
""",
    implementation = _fuchsia_package_resource_collection_impl,
    attrs = {
        "resources": attr.label_list(
            doc = "The resources to include in the package.",
            mandatory = True,
        ),
    },
)

def _fuchsia_package_resource_group_impl(ctx):
    resources = []
    dest = ctx.attr.dest.removesuffix("/")

    for src_target in ctx.attr.srcs:
        _check_not_compiled_binary(
            ctx.label,
            "fuchsia_package_resource_group",
            "srcs",
            src_target,
        )
    _check_dest_not_binary_dir(
        ctx.label,
        "fuchsia_package_resource_group",
        dest,
        ctx.attr.allow_binary_output_dir,
    )

    for src in ctx.files.srcs:
        if ctx.attr.basename_only:
            name = src.basename
        else:
            name = src.path
            if src.root:
                # Remove gen directories, e.g. bazel-bin
                name = name.removeprefix(src.root.path + "/")
            if src.owner.workspace_root:
                # Remove workspace name, e.g. external/fuchsia_sdk
                name = name.removeprefix(src.owner.workspace_root + "/")
            name = name.removeprefix(ctx.label.package + "/").removeprefix(ctx.attr.strip_prefix).removeprefix("/")

        full_dest = (dest + "/" + name) if dest else name
        _check_dest_not_binary_dir(
            ctx.label,
            "fuchsia_package_resource_group",
            full_dest,
            ctx.attr.allow_binary_output_dir,
        )
        resources.append(
            make_resource_struct(src = src, dest = full_dest),
        )

    return package_resources_providers(ctx, resources)

fuchsia_package_resource_group = rule(
    doc = """Declares a group of resources to be included in a Fuchsia package.

Compiled binaries and libraries cannot be packaged as resources; use
`fx_packaged_binary()` instead.

Installing directly into `bin/` is disallowed unless
`allow_binary_output_dir = True` (intended only for non-ELF files like shell
scripts).
""",
    implementation = _fuchsia_package_resource_group_impl,
    attrs = {
        "srcs": attr.label_list(
            doc = "The resource to include in the package.",
            mandatory = True,
            allow_files = True,
        ),
        "dest": attr.string(
            doc = "The path where this will be installed in the package. Cannot start with `bin/` unless `allow_binary_output_dir` is True.",
            mandatory = True,
        ),
        "strip_prefix": attr.string(
            doc = "A path to remove from the srcs",
            default = "",
        ),
        "basename_only": attr.bool(
            doc = "The dir will be removed from srcs attribute, and installed in dest + basename",
        ),
        "allow_binary_output_dir": attr.bool(
            doc = "Whether to allow installing non-ELF files (such as shell scripts) into `bin/`.",
            default = False,
        ),
        "data_deps": attr.label_list(
            doc = "Additional resource targets to include in the package when this resource group is included.",
            default = [],
        ),
        "validations": attr.label_list(
            doc = """Validation targets whose actions run whenever this resource group is built.

            Default outputs (`DefaultInfo.files`) and any `_validation` output group
            from each listed target are attached to this target's `_validation` output
            group, so Bazel executes them whenever this resource group or a package
            containing it is built without packaging their outputs.
            """,
            default = [],
        ),
    },
)

def _resource_group_impl(ctx):
    if len(ctx.attr.srcs) != len(ctx.attr.dests):
        fail("srcs and dests must have the same length")

    resources = []
    for i, src_target in enumerate(ctx.attr.srcs):
        dest = ctx.attr.dests[i]
        if len(dest) == 0 or dest.startswith("/"):
            fail("dest in resource_group() must be a non-empty relative path, got '{}'".format(dest))
        _check_not_compiled_binary(ctx.label, "resource_group", "files", src_target)
        _check_dest_not_binary_dir(
            ctx.label,
            "resource_group",
            dest,
            ctx.attr.allow_binary_output_dir,
        )
        files = src_target.files.to_list()
        if len(files) != 1:
            fail("each entry in resource_group() files must produce a single file, got {} from {}".format(len(files), src_target.label))
        resources.append(make_resource_struct(src = files[0], dest = dest))

    return package_resources_providers(ctx, resources)

common_resource_group = rule(
    doc = """Shared rule implementation for `resource_group()` targets with explicit per-file destinations.""",
    implementation = _resource_group_impl,
    attrs = {
        "srcs": attr.label_list(
            doc = "The resource files to include in the package.",
            allow_files = True,
            default = [],
        ),
        "dests": attr.string_list(
            doc = "The package destination paths corresponding 1:1 with `srcs`.",
            default = [],
        ),
        "allow_binary_output_dir": attr.bool(
            doc = "Whether to allow installing non-ELF files (such as shell scripts) into `bin/`.",
            default = False,
        ),
        "data_deps": attr.label_list(
            doc = "Additional resource targets to include in the package when this resource group is included.",
            default = [],
        ),
        "validations": attr.label_list(
            doc = """Validation targets whose actions run whenever this resource group is built.

            Default outputs (`DefaultInfo.files`) and any `_validation` output group
            from each listed target are attached to this target's `_validation` output
            group, so Bazel executes them whenever this resource group or a package
            containing it is built without packaging their outputs.
            """,
            default = [],
        ),
    },
)

# Resources Collection Aspect & Rule

def _collect_package_resources_info(deps):
    resource_depsets = []
    for t in deps:
        if FuchsiaCollectedPackageResourcesInfo in t:
            resource_depsets.append(t[FuchsiaCollectedPackageResourcesInfo].collected_resources)
    return resource_depsets

# Attributes referencing manifests or build-time inputs only used during
# compilation/validation must not pull `FuchsiaPackageResourcesInfo` into
# packages (for example `compiled_manifest` on structured config source rules,
# mirroring GN's `distribution_entries_barrier = []` in
# //build/components/fuchsia_structured_config.gni, `compile_data`, and
# `validations`).
_IGNORED_RESOURCE_ATTR_NAMES = (
    "compiled_manifest",
    "compile_data",
    "validations",
)

def _collect_all_package_resources_aspect_impl(target, aspect_ctx):
    # Do not traverse through a FuchsiaPackageInfo boundary (mirroring GN's
    # distribution_entries_barrier on fuchsia_package). Targets referencing a
    # package's outputs (for example, packaging another package's meta.far as a
    # resource) must not absorb the inner package's resources.
    if FuchsiaPackageInfo in target:
        return FuchsiaCollectedPackageResourcesInfo(
            collected_resources = depset(),
        )

    direct = []
    if FuchsiaPackageResourcesInfo in target:
        direct.extend(target[FuchsiaPackageResourcesInfo].resources)
    if PackagedRuntimeInfo in target:
        direct.extend(target[PackagedRuntimeInfo].resources)

    return FuchsiaCollectedPackageResourcesInfo(
        collected_resources = depset(
            direct = direct,
            transitive = _collect_package_resources_info(
                get_target_deps_from_attributes(
                    aspect_ctx.rule.attr,
                    aspect_ctx.rule.kind,
                    ignored_attr_names = _IGNORED_RESOURCE_ATTR_NAMES,
                ),
            ),
        ),
    )

_collect_all_package_resources_aspect = aspect(
    doc = """An apsect which collects all of the package resources in the dependency
    chain. The resources will be added to a FuchsiaCollectedPackageResourcesInfo
    provider.""",
    implementation = _collect_all_package_resources_aspect_impl,
    attr_aspects = ["*"],
    provides = [FuchsiaCollectedPackageResourcesInfo],
)

def _find_all_package_resources_impl(ctx):
    return FuchsiaCollectedPackageResourcesInfo(
        collected_resources = depset(
            direct = [],
            transitive = _collect_package_resources_info(
                ctx.attr.deps,
            ),
        ),
    )

fuchsia_find_all_package_resources = rule(
    doc = """A rule which collects all of the FuchsiaPackageResourcesInfo providers.

    This rule will take a set of deps and runs through all of their dependencies
    to find any rules which export the FuchsiaPackageResourcesInfo provider. It
    then will collect all of the resources and expose them in a FuchsiaCollectedPackageResourcesInfo
    provider.
        """,
    implementation = _find_all_package_resources_impl,
    provides = [FuchsiaCollectedPackageResourcesInfo],
    attrs = {
        "deps": attr.label_list(
            doc = "A list of roots for the DAG of dependencies to scan.",
            mandatory = True,
            aspects = [_collect_all_package_resources_aspect],
        ),
    },
)
