# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining a Fuchsia C++ library."""

load(
    "//build/bazel/rules/cc/private:fx_cc_library.bzl",
    _fx_cc_library = "fx_cc_library",
)

fx_cc_library = _fx_cc_library
