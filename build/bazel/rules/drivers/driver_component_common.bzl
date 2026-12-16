# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Implementation shared by `driver_component()` and the deprecated legacy component macro."""

load(
    "@fuchsia_rules_common//components:component.bzl",
    "component_common",
)
load(
    "@fuchsia_rules_common//components:providers.bzl",
    "FuchsiaComponentManifestInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load(
    "//build/bazel/platforms:validation.bzl",
    "FUCHSIA_PLATFORM_ONLY_ATTRS",
    "validate_fuchsia_platform_only",
)
load(
    "//build/bazel/rules/components:fx_check_includes.bzl",
    "fx_check_includes",
)
load(
    "//build/bazel/rules/components:fx_component.bzl",
    "fx_component_manifest",
)
load(":providers.bzl", "DriverBinaryInfo")

visibility("private")

def _check_driver_deps_impl(ctx):
    validate_fuchsia_platform_only(
        ctx,
        "driver_component",
        sdk_alternative = (
            "Bundle non-SDK-based driver packages with " +
            "`board_input_bundle_from_fuchsia_platform()` from " +
            "//build/bazel/rules/assembly:board_input_bundle.bzl."
        ),
    )

    drivers = [dep for dep in ctx.attr.deps if DriverBinaryInfo in dep]
    if len(drivers) != 1:
        fail("{} must have exactly one driver binary in `deps`, found {}: {}".format(
            ctx.attr.component,
            len(drivers),
            [str(d.label) for d in drivers],
        ))
    driver = drivers[0]
    is_legacy_dfv1 = driver[DriverBinaryInfo].is_legacy_dfv1
    if is_legacy_dfv1 and not ctx.attr.is_legacy_dfv1:
        fail(("{} is a legacy driver; it can only be used by " +
              "deprecated_do_not_use_legacy_dfv1_driver_component(), not by {}.").format(
            driver.label,
            ctx.attr.component,
        ))
    if not is_legacy_dfv1 and ctx.attr.is_legacy_dfv1:
        fail("{} is not a legacy driver; use driver_component() for {}.".format(
            driver.label,
            ctx.attr.component,
        ))

    # Contributes nothing to the package; see `_driver_binary_impl`.
    return [DefaultInfo(), FuchsiaPackageResourcesInfo(resources = [])]

_check_driver_deps = rule(
    doc = "Checks that a driver component runs in `fuchsia_platform` and has one driver binary of the right kind.",
    implementation = _check_driver_deps_impl,
    attrs = {
        "deps": attr.label_list(
            doc = "Dependencies passed to the driver component.",
            mandatory = True,
        ),
        "component": attr.string(
            doc = "Label of the driver component for error reporting.",
            mandatory = True,
        ),
        "is_legacy_dfv1": attr.bool(
            doc = "Whether the component expects a legacy driver binary.",
            mandatory = True,
        ),
    } | FUCHSIA_PLATFORM_ONLY_ATTRS,
)

def _check_dml_component_name_impl(ctx):
    dml_component_name = ctx.attr.compiled_manifest[FuchsiaComponentManifestInfo].component_name
    if ctx.attr.component_name != dml_component_name:
        fail((
            "{component}: `component_name` \"{name}\" does not match " +
            "\"{dml_name}\", the component name of {dml_manifest}. With " +
            "`dml`, drop `component_name` (and `includes`) from the driver " +
            "component and set them on `dml_outputs()` instead."
        ).format(
            component = ctx.attr.component,
            name = ctx.attr.component_name,
            dml_manifest = ctx.attr.compiled_manifest.label,
            dml_name = dml_component_name,
        ))

    # Contributes nothing to the package; see `_check_driver_deps_impl`.
    return [DefaultInfo(), FuchsiaPackageResourcesInfo(resources = [])]

_check_dml_component_name = rule(
    doc = """Checks that a driver component's `component_name` matches its `dml_outputs()` manifest.

    `driver_component(dml = ...)` temporarily tolerates a redundant
    `component_name` (and `includes`) as long as the component name is the
    one `dml_outputs()` uses for `{name}_manifest`, which is also what GN's
    `fuchsia_driver_component(dml_label = ...)` uses.
    """,
    implementation = _check_dml_component_name_impl,
    attrs = {
        "component": attr.string(
            doc = "Label of the driver component for error reporting.",
            mandatory = True,
        ),
        "component_name": attr.string(
            doc = "The component name the driver component uses.",
            mandatory = True,
        ),
        "compiled_manifest": attr.label(
            doc = "The `{name}_manifest` target defined by `dml_outputs()`.",
            providers = [FuchsiaComponentManifestInfo],
            mandatory = True,
        ),
    },
)

def _driver_component_common_impl(
        name,
        visibility,
        component_name,
        manifest,
        cm_label,
        dml,
        includes,
        restricted_features,
        deps,
        extra_deps,
        is_legacy_dfv1,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    manifest_sources = (
        (1 if manifest != None else 0) +
        (1 if cm_label != None else 0) +
        (1 if dml != None else 0)
    )
    if manifest_sources != 1:
        fail("{}: set exactly one of `manifest`, `cm_label`, or `dml`.".format(name))

    resolved_deps = deps if deps != None else []
    inner_tags = ["manual"] + (tags if tags != None else [])

    if cm_label != None:
        if component_name or includes or restricted_features:
            fail("{}: `component_name`, `includes`, and `restricted_features` cannot be set with `cm_label`.".format(name))
        check_includes_name = name + ".check_includes"
        fx_check_includes(
            name = check_includes_name,
            compiled_manifest = cm_label,
            deps = resolved_deps,
            tags = inner_tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
        )
        compiled_manifest = ":" + check_includes_name
    elif dml != None:
        dml_manifest = dml.same_package_label(dml.name + "_manifest")

        # TODO(https://fxbug.dev/584335219): Reject `component_name`,
        # `includes`, and `restricted_features` with `dml` (set them on
        # `dml_outputs()` instead) once in-flight driver migrations stop
        # passing them. Until then, they are accepted as long as
        # `component_name` matches the component name of `{dml}_manifest`;
        # see `_check_dml_component_name`.
        if includes or restricted_features:
            # Compile the generated `.cml` again with the extra includes and
            # restricted features. Since the component names must match, the
            # result is equivalent to `{dml}_manifest`, which GN's
            # `fuchsia_driver_component(dml_label = ...)` uses.
            expected_component_name = (
                component_name if component_name != "" else name.replace("_", "-")
            )
            manifest_name = name + ".manifest"
            fx_component_manifest(
                name = manifest_name,
                manifest = dml.same_package_label(dml.name + ".cml"),
                component_name = expected_component_name,
                includes = includes,
                restricted_features = restricted_features,
                tags = inner_tags,
                target_compatible_with = target_compatible_with,
                testonly = testonly,
            )
            compiled_manifest = ":" + manifest_name
        else:
            expected_component_name = component_name

            # TODO(https://fxbug.dev/42161384): Run `fx_check_includes` on
            # `{dml}_manifest` once driver manifests include all expected
            # shards, matching GN's `fuchsia_driver_component.gni`.
            compiled_manifest = dml_manifest

        if expected_component_name:
            check_dml_name = name + ".check_dml_component_name"
            _check_dml_component_name(
                name = check_dml_name,
                component = "//{}:{}".format(native.package_name(), name),
                component_name = expected_component_name,
                compiled_manifest = dml_manifest,
                tags = inner_tags,
                target_compatible_with = target_compatible_with,
                testonly = testonly,
            )
            extra_deps = extra_deps + [":" + check_dml_name]
    else:
        resolved_component_name = (
            component_name if component_name != "" else name.replace("_", "-")
        )
        manifest_name = name + ".manifest"

        # TODO(https://fxbug.dev/42161384): Run `fx_check_includes` on `manifest`
        # once driver manifests include all expected shards, matching GN's
        # `fuchsia_driver_component.gni`.
        fx_component_manifest(
            name = manifest_name,
            manifest = manifest,
            # Target names use `_` and component names use `-`.
            component_name = resolved_component_name,
            includes = includes,
            restricted_features = restricted_features,
            tags = inner_tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
        )
        compiled_manifest = ":" + manifest_name

    check_name = name + ".check_driver_deps"
    _check_driver_deps(
        name = check_name,
        deps = resolved_deps,
        component = "//{}:{}".format(native.package_name(), name),
        is_legacy_dfv1 = is_legacy_dfv1,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    component_common(
        name = name,
        compiled_manifest = compiled_manifest,
        deps = resolved_deps + extra_deps + [":" + check_name],
        is_driver = True,
        is_test = False,
        moniker = None,
        test_realm = None,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
        **kwargs
    )

driver_component_common = macro(
    doc = "Defines a driver component; shared by `driver_component()` and the deprecated legacy macro.",
    implementation = _driver_component_common_impl,
    inherit_attrs = component_common,
    attrs = {
        "component_name": attr.string(
            doc = """The name of the component (`meta/{component_name}.cm`) when using `manifest`. Defaults to `name` with `_` replaced by `-`.

            Cannot be set with `cm_label`. Deprecated with `dml` (set it on
            `dml_outputs()` instead); temporarily accepted there only if it
            matches the component name of the `dml_outputs()` manifest.
            """,
            configurable = False,
        ),
        "manifest": attr.label(
            doc = "The component manifest (`.cml`). Mutually exclusive with `cm_label` and `dml`.",
            allow_single_file = [".cml"],
            configurable = False,
        ),
        "cm_label": attr.label(
            doc = "A compiled `fx_component_manifest()` target. Mutually exclusive with `manifest` and `dml`.",
            configurable = False,
        ),
        "dml": attr.label(
            doc = """A `dml_outputs()` target whose `{name}_manifest` target provides the compiled component manifest.

            Mutually exclusive with `manifest` and `cm_label`.
            GN equivalent: `dml_label`
            """,
            configurable = False,
        ),
        "includes": attr.label_list(
            doc = """Manifest shards included by `manifest`, needed in the Bazel action sandbox.

            Cannot be set with `cm_label`. Deprecated with `dml` (set
            `includes` on `dml_outputs()` instead); temporarily accepted there
            by compiling the generated `.cml` again with these shards.
            Bazel-only; GN discovers includes through depfiles.
            """,
            allow_files = [".cml"],
            default = [],
            configurable = False,
        ),
        "restricted_features": attr.string_list(
            doc = "Restricted CML features to allow when compiling `manifest`; see `fx_component_manifest()`. Deprecated with `dml`, like `includes`.",
            default = [],
            configurable = False,
        ),
        "deps": attr.label_list(
            doc = """The driver binary, its `driver_bind_bytecode()` target, and anything else to include in the package.

            Exactly one dependency must be a driver binary.
            """,
            default = [],
        ),
        "extra_deps": attr.label_list(
            doc = "Additional dependencies appended to `component_common()` (such as the legacy compat shim).",
            default = [],
        ),
        "is_legacy_dfv1": attr.bool(
            doc = "Whether the component wraps a legacy driver binary.",
            mandatory = True,
            configurable = False,
        ),
        # Set internally by `driver_component_common`.
        "compiled_manifest": None,
        "is_driver": None,
        "is_test": None,
        "moniker": None,
        "test_realm": None,
    },
)
