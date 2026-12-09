# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines packaging metadata providers for Fuchsia package rules."""

visibility([
    "//build/bazel/rules/drivers/...",
    "//build/bazel/rules/packages/...",
])

PackagedBinaryInfo = provider(
    doc = "Exposes linked runtime shared library destinations of an `fx_packaged_binary()` target (excluding toolchain/sysroot `common_data`).",
    fields = {
        "linked_shared_lib_dests": "List of package destination strings for linked shared library dependencies.",
    },
)
