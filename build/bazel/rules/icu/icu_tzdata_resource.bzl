# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""`icu_tzdata_resource()` symbolic macro definition."""

load(
    "@fuchsia_rules_common//packages:resources.bzl",
    "common_resource",
    "fuchsia_package_resource_collection",
)
load("//build/bazel/rules/icu:static_icu_data.bzl", "PREBUILT_TZRES_FILES")

visibility([
    "//build/bazel/rules/icu/...",
    "//src/intl/tzdata_provider",
    "//src/lib/icu_data/rust/icu_data",
])

_TZDATA_REVISION_LABEL = Label("//src/lib/icu/tzdata:revision")
_TEST_MARKER_LABEL = Label("//src/lib/icu/tzdata/testing:FUCHSIA_IN_TREE_TEST")

def _icu_tzdata_resource_impl(
        name,
        visibility,
        data_version,
        format,
        testonly,
        **kwargs):
    if data_version != "44" or format != "le":
        fail("Unsupported data version or format: data_version=%r, format=%r" % (data_version, format))

    resources_name = name + "_resources"
    common_resource(
        name = resources_name,
        outputs = ["data/tzdata/icu/%s/%s/{{source_file_part}}" % (data_version, format)],
        sources = PREBUILT_TZRES_FILES,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    revision_name = name + "_revision"
    common_resource(
        name = revision_name,
        dest = "data/tzdata/revision.txt",
        src = _TZDATA_REVISION_LABEL,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    revision_versioned_name = name + "_revision_versioned"
    common_resource(
        name = revision_versioned_name,
        dest = "data/tzdata/icu/%s/%s/revision.txt" % (data_version, format),
        src = _TZDATA_REVISION_LABEL,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    revision_tzdata_icu_versioned_name = name + "_tzdata_icu_revision_versioned"
    common_resource(
        name = revision_tzdata_icu_versioned_name,
        dest = "data/tzdata/icu/revision.txt",
        src = _TZDATA_REVISION_LABEL,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    base_resources = [
        ":" + resources_name,
        ":" + revision_name,
        ":" + revision_versioned_name,
        ":" + revision_tzdata_icu_versioned_name,
    ]

    fuchsia_package_resource_collection(
        name = name + "_for_tzdata_provider",
        resources = base_resources,
        testonly = testonly,
        visibility = [
            "//build/bazel/rules/icu/tests:__pkg__",
            "//src/intl/tzdata_provider:__subpackages__",
        ],
        **kwargs
    )

    test_marker_name = name + "_test_marker"
    common_resource(
        name = test_marker_name,
        dest = "data/FUCHSIA_IN_TREE_TEST",
        src = _TEST_MARKER_LABEL,
        testonly = True,
        visibility = ["//visibility:private"],
    )

    fuchsia_package_resource_collection(
        name = name,
        resources = base_resources + [":" + test_marker_name],
        testonly = True,
        visibility = visibility,
        **kwargs
    )

icu_tzdata_resource = macro(
    doc = """Provides ICU time zone resource files to a Fuchsia package.

    Bazel counterpart of `icu_tzdata_resource()` in
    `//src/lib/icu/tzdata/icu_tzdata_resource.gni`.

    Installs:
    - `data/tzdata/revision.txt`
    - `data/tzdata/icu/revision.txt`
    - `data/tzdata/icu/<data_version>/<format>/revision.txt`
    - `data/tzdata/icu/<data_version>/<format>/{metaZones,timezoneTypes,zoneinfo64}.res`
    - `data/FUCHSIA_IN_TREE_TEST` (on `<name>`, matching GN's forced `testonly = true` group)

    Defines `<name>` (testonly resource collection) and
    `<name>_for_tzdata_provider` (non-testonly collection for
    `//src/intl/tzdata_provider`).
    """,
    implementation = _icu_tzdata_resource_impl,
    inherit_attrs = fuchsia_package_resource_collection,
    attrs = {
        "data_version": attr.string(
            doc = "ICU tzdata version directory (only `'44'` is supported).",
            default = "44",
            configurable = False,
        ),
        "format": attr.string(
            doc = "ICU tzdata endianness format (only `'le'` is supported).",
            default = "le",
            configurable = False,
        ),
        "testonly": attr.bool(
            doc = "Whether `<name>_for_tzdata_provider` and helper resources are testonly (the main `<name>` target is always testonly, matching GN).",
            default = False,
            configurable = False,
        ),
        "resources": None,
    },
)
