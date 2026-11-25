# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Quarantined Bazel macros for migrating existing legacy drivers.

DO NOT USE for new drivers. All new Fuchsia drivers must use `cc_driver()`,
`rust_driver()`, and `driver_component()`.

Only the packages in `DEPRECATED_LEGACY_DFV1_PACKAGES` can load this file.
"""

load(":cc_driver_common.bzl", "cc_driver_common")
load(":driver_component_common.bzl", "driver_component_common")
load(":legacy_dfv1_allowlist.bzl", "DEPRECATED_LEGACY_DFV1_PACKAGES")

visibility(
    DEPRECATED_LEGACY_DFV1_PACKAGES + [
        "//vendor/...",
    ],
)

def _deprecated_do_not_use_legacy_dfv1_cc_driver_impl(name, visibility, defines, **kwargs):
    cc_driver_common(
        name = name,
        visibility = visibility,
        # Inherited attributes are None when omitted.
        defines = ["DFV1_DRIVER"] + (defines if defines != None else []),
        is_legacy_dfv1 = True,
        **kwargs
    )

deprecated_do_not_use_legacy_dfv1_cc_driver = macro(
    doc = """Defines a legacy C++ driver shared library.

    DEPRECATED: Only for migrating existing legacy drivers.
    GN equivalent: `fuchsia_cc_driver(legacy = true)`.
    """,
    implementation = _deprecated_do_not_use_legacy_dfv1_cc_driver_impl,
    inherit_attrs = cc_driver_common,
    attrs = {
        "is_legacy_dfv1": None,
    },
)

def _deprecated_do_not_use_legacy_dfv1_driver_component_impl(name, visibility, manifest, includes, **kwargs):
    if manifest != None:
        includes = (includes if includes != None else []) + [
            Label("//sdk/lib/driver/compat:compat.shard"),
        ]
    driver_component_common(
        name = name,
        visibility = visibility,
        manifest = manifest,
        includes = includes,
        is_legacy_dfv1 = True,
        extra_deps = [Label("//src/devices/misc/drivers/compat:driver")],
        **kwargs
    )

deprecated_do_not_use_legacy_dfv1_driver_component = macro(
    doc = """Defines a legacy driver component.

    DEPRECATED: Only for migrating existing legacy drivers.
    GN equivalent: `fuchsia_driver_component()`.
    """,
    implementation = _deprecated_do_not_use_legacy_dfv1_driver_component_impl,
    inherit_attrs = driver_component_common,
    attrs = {
        "extra_deps": None,
        "is_legacy_dfv1": None,
    },
)
