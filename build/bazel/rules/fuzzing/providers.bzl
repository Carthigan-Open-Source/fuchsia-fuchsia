# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Providers for Fuchsia Bazel fuzzing rules."""

visibility(["//build/bazel/rules/fuzzing/..."])

FuzzerBinaryInfo = provider(
    doc = "Marks a `cc_fuzzer()` or `rustc_fuzzer()` target.",
    fields = {
        "binary_name": "File name of the fuzzer executable installed at `test/{binary_name}`.",
        "is_rust": "True for `rustc_fuzzer()`, False for `cc_fuzzer()`.",
    },
)
