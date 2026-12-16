# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_fuchsia_component() symbolic macro definition."""

load("@fuchsia_icu_config//:constants.bzl", "icu_flavors")
load(
    "//build/bazel/rules/components:fx_component.bzl",
    "fx_component",
    "fx_component_manifest",
)
load(
    "//build/bazel/rules/icu:icu_names.bzl",
    "icu_combine_deps",
    "icu_flavored_label",
    "icu_flavored_name",
    "icu_flavored_visibility",
)

visibility(["//..."])

def _icu_fuchsia_component_impl(
        name,
        visibility,
        component_name,
        manifest,
        compiled_manifest,
        includes,
        restricted_features,
        deps,
        icu_deps,
        icu_public_deps,
        testonly,
        target_compatible_with,
        tags,
        **kwargs):
    if (manifest == None) == (compiled_manifest == None):
        fail("icu_fuchsia_component %r requires exactly one of `manifest` or `compiled_manifest`" % name)

    cm_target = compiled_manifest
    if manifest != None:
        cm_name = "%s_manifest" % name
        fx_component_manifest(
            name = cm_name,
            component_name = component_name or name,
            manifest = manifest,
            includes = includes,
            restricted_features = restricted_features,
            testonly = testonly,
            target_compatible_with = target_compatible_with,
            tags = tags,
            visibility = ["//visibility:private"],
        )
        cm_target = ":%s" % cm_name

    extra_icu_deps = icu_deps + icu_public_deps
    flavored_vis = icu_flavored_visibility(visibility)

    for icu_flavor in icu_flavors:
        flavored_icu_deps = [icu_flavored_label(d, icu_flavor) for d in extra_icu_deps]
        fx_component(
            name = icu_flavored_name(name, icu_flavor),
            compiled_manifest = cm_target,
            deps = icu_combine_deps(deps, flavored_icu_deps, icu_flavor = icu_flavor),
            testonly = testonly,
            target_compatible_with = target_compatible_with,
            tags = tags,
            visibility = flavored_vis,
            **kwargs
        )

    fx_component(
        name = name,
        compiled_manifest = cm_target,
        deps = icu_combine_deps(deps, extra_icu_deps),
        testonly = testonly,
        target_compatible_with = target_compatible_with,
        tags = tags,
        visibility = visibility,
        **kwargs
    )

icu_fuchsia_component = macro(
    doc = """Defines an ICU flavor-aware Fuchsia component via `fx_component()`.

    Bazel counterpart of `icu_fuchsia_component()` in
    `//build/icu/icu_fuchsia_component.gni`.

    List `//src/lib/icu:*` dependencies in `icu_deps` or `icu_public_deps`
    (as in `//src/lib/icu/BUILD.gn`), not `deps`: `deps` is forwarded
    unchanged to every flavor. The legacy macro silently stripped
    `//src/lib/icu:*` labels from `deps`.
    """,
    implementation = _icu_fuchsia_component_impl,
    inherit_attrs = fx_component,
    attrs = {
        "component_name": attr.string(
            doc = "Optional component name (defaults to `name`).",
            default = "",
            configurable = False,
        ),
        "manifest": attr.label(
            doc = "Component manifest `.cml` file label. Mutually exclusive with `compiled_manifest`.",
            allow_single_file = [".cml"],
            configurable = False,
        ),
        "compiled_manifest": attr.label(
            doc = "Label of an `fx_component_manifest()` target. Mutually exclusive with `manifest`.",
            configurable = False,
        ),
        "includes": attr.label_list(
            doc = "Optional `.cml` shard labels included by `manifest` (omitted by `bazel2gn`).",
            allow_files = [".cml"],
            default = [],
            configurable = False,
        ),
        "restricted_features": attr.string_list(
            doc = "Optional list of restricted CML features.",
            default = [],
            configurable = False,
        ),
        "icu_deps": attr.label_list(
            doc = "ICU-flavored component dependencies.",
            default = [],
            configurable = False,
        ),
        "icu_public_deps": attr.label_list(
            doc = "Public ICU-flavored component dependencies.",
            default = [],
            configurable = False,
        ),
    },
)
