# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining a Fuchsia C++ shared library."""

load(
    "//build/bazel/rules/cc/private:fx_cc_shared_library.bzl",
    _fx_cc_shared_library = "fx_cc_shared_library",
)

visibility(["//..."])

fx_cc_shared_library = _fx_cc_shared_library
