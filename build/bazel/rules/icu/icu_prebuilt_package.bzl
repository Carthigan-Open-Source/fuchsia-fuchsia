# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_prebuilt_package() symbolic macro definition."""

load(
    "@fuchsia_icu_config//:constants.bzl",
    "icu_flavors",
)
load(
    "//build/bazel/rules/packages:prebuilt_package.bzl",
    "prebuilt_package",
)
load(
    ":icu_names.bzl",
    "icu_flavored_label",
    "icu_flavored_name",
    "icu_flavored_visibility",
)

visibility([
    "//build/bazel/rules/icu/...",
    "//bundles/assembly/...",
])

def _icu_prebuilt_package_impl(name, visibility, archive, **kwargs):
    # The standard package.
    prebuilt_package(
        name = name,
        archive = archive,
        visibility = visibility,
        **kwargs
    )

    # Each of the ICU flavors of the above package.
    flavored_vis = icu_flavored_visibility(visibility)
    for icu_flavor in icu_flavors:
        prebuilt_package(
            name = icu_flavored_name(name, icu_flavor),
            archive = icu_flavored_label(archive, icu_flavor),
            visibility = flavored_vis,
            **kwargs
        )

icu_prebuilt_package = macro(
    doc = """Declares a `prebuilt_package()` plus one ICU-flavored copy per ICU flavor.

    Generates an unflavored target `<name>` from `archive` and
    `<name>.icu_<flavor>_<commit>` from `<archive>.icu_<flavor>_<commit>` for
    each configured ICU flavor. See `prebuilt_package()` for further
    documentation.
    """,
    implementation = _icu_prebuilt_package_impl,
    inherit_attrs = prebuilt_package,
    attrs = {
        "archive": attr.label(
            doc = "The unflavored Fuchsia archive; flavored archives are `<archive>.icu_<flavor>_<commit>`.",
            mandatory = True,
            configurable = False,
        ),
    },
)
