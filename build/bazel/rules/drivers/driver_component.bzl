# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `driver_component()`, a Fuchsia driver component."""

load(":driver_component_common.bzl", "driver_component_common")

visibility(["//..."])

def _driver_component_impl(name, visibility, **kwargs):
    driver_component_common(
        name = name,
        visibility = visibility,
        is_legacy_dfv1 = False,
        **kwargs
    )

driver_component = macro(
    doc = """Defines a Fuchsia driver component.

    Add the component to the `components` of an `fx_package()`. The package can
    go in an Assembly Input Bundle, a `board_input_bundle()`, or a test.

    The component manifest comes from `manifest`, `cm_label`, or the `.cml` that
    a `dml_outputs()` target generates (`dml`). Exactly one entry of `deps` must
    be a `cc_driver()` or `rust_driver()` target; list its
    `driver_bind_bytecode()` target in `deps` too.

    GN equivalent: `fuchsia_driver_component()` in
    //build/drivers/fuchsia_driver_component.gni.
    """,
    implementation = _driver_component_impl,
    inherit_attrs = driver_component_common,
    attrs = {
        "extra_deps": None,
        "is_legacy_dfv1": None,
    },
)
