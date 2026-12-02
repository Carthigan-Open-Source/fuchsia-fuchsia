# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining a Fuchsia C++ shared library."""

load(
    "//build/bazel/rules/cc/private:fx_cc_shared_library_only.bzl",
    _fx_cc_shared_library_only = "fx_cc_shared_library_only",
)

visibility(["//..."])

# TODO(https://fxbug.dev/590592070): Switch to `private:fx_cc_shared_library.bzl`
# and migrate callers.
fx_cc_shared_library = _fx_cc_shared_library_only
