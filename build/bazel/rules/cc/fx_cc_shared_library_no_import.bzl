# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining a Fuchsia C++ shared library that is only referenced as a file and not depended on by targets requiring `CcInfo`."""

load(
    "//build/bazel/rules/cc/private:fx_cc_shared_library.bzl",
    _fx_cc_shared_library_no_import = "fx_cc_shared_library_no_import",
)

visibility([
    "//build/bazel/rules/cc/tests/...",
    "//build/bazel/rules/drivers/...",
])

fx_cc_shared_library_no_import = _fx_cc_shared_library_no_import
