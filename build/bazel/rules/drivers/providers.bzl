# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Providers for Fuchsia platform driver rules."""

visibility([
    "//build/bazel/rules/components/...",
    "//build/bazel/rules/drivers/...",
])

DriverBinaryInfo = provider(
    doc = """Marks a Fuchsia driver shared library (`cc_driver()` or `rust_driver()`).

    Used by `driver_component()` to validate its driver dependency and by
    `fx_component()` / `fx_test_component()` to reject direct dependencies on
    driver binaries without leaking non-SDK providers into
    `@fuchsia_rules_common` or `@rules_fuchsia`.
    """,
    fields = {
        "binary_name": "Name of the driver shared library in the package's `driver/` directory, e.g. `foo.so`.",
        "is_legacy_dfv1": "True only for `deprecated_do_not_use_legacy_dfv1_cc_driver()`.",
        "is_rust": "True for `rust_driver()`.",
    },
)
