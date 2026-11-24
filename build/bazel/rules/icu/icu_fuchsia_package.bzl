# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_fuchsia_package() symbolic macro definition."""

load("@fuchsia_icu_config//:constants.bzl", "icu_flavors")
load(
    "//build/bazel/rules/icu:icu_names.bzl",
    "icu_combine_deps",
    "icu_flavored_label",
    "icu_flavored_name",
    "icu_flavored_visibility",
)
load("//build/bazel/rules/packages:fx_package.bzl", "fx_package")

visibility(["//..."])

def _icu_fuchsia_package_impl(
        name,
        visibility,
        package_name,
        components,
        resources,
        icu_components,
        icu_resources,
        **kwargs):
    flavored_vis = icu_flavored_visibility(visibility)
    resolved_pkg_name = package_name or None

    for icu_flavor in icu_flavors:
        flavored_name = icu_flavored_name(name, icu_flavor)
        flavored_pkg_name = package_name or name
        fx_package(
            name = flavored_name,
            package_name = flavored_pkg_name,
            components = icu_combine_deps(
                components,
                [icu_flavored_label(c, icu_flavor) for c in icu_components],
                icu_flavor = icu_flavor,
            ),
            resources = icu_combine_deps(
                resources,
                [icu_flavored_label(r, icu_flavor) for r in icu_resources],
                icu_flavor = icu_flavor,
            ),
            visibility = flavored_vis,
            **kwargs
        )

    fx_package(
        name = name,
        package_name = resolved_pkg_name,
        components = icu_combine_deps(components, icu_components),
        resources = icu_combine_deps(resources, icu_resources),
        visibility = visibility,
        **kwargs
    )

icu_fuchsia_package = macro(
    doc = """Defines an ICU flavor-aware Fuchsia package via `fx_package()`.

    Bazel counterpart of `icu_fuchsia_package()` in
    `//build/icu/icu_fuchsia_package.gni`.
    """,
    implementation = _icu_fuchsia_package_impl,
    inherit_attrs = fx_package,
    attrs = {
        "icu_components": attr.label_list(
            doc = "ICU-flavored component targets.",
            default = [],
            configurable = False,
        ),
        "icu_resources": attr.label_list(
            doc = "ICU-flavored resource targets.",
            default = [],
            configurable = False,
        ),
    },
)
