# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `cc_driver()`, a Fuchsia C++ driver shared library."""

load(":cc_driver_common.bzl", "cc_driver_common")

visibility(["//..."])

def _cc_driver_impl(name, visibility, **kwargs):
    cc_driver_common(
        name = name,
        visibility = visibility,
        is_legacy_dfv1 = False,
        **kwargs
    )

cc_driver = macro(
    doc = """Defines a Fuchsia C++ driver shared library.

    The driver is installed in its package as `driver/{output_name}.so`
    (`output_name` defaults to `name`). List it, and its
    `driver_bind_bytecode()` target, in the `deps` of a `driver_component()`.

    Accepts the attributes of `fx_cc_shared_library_no_import()` (except
    `public_configs` and `shared_lib_name`), plus `output_name`. Compared to
    `fx_cc_library()`, this adds `disable_instrumentation` and
    `transitive_features` and omits `alwayslink`, `data`, `linkstatic`, and
    `public_configs`.

    Legacy drivers are not supported; see
    //build/bazel/rules/drivers:deprecated_legacy_dfv1.bzl.

    GN equivalent: `fuchsia_cc_driver()` in //build/drivers/fuchsia_driver.gni.
    """,
    implementation = _cc_driver_impl,
    inherit_attrs = cc_driver_common,
    attrs = {
        "is_legacy_dfv1": None,
    },
)
