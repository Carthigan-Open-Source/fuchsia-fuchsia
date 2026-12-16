# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining a Fuchsia C++ shared library."""

load(
    "//build/bazel/rules/cc/private:fx_cc_shared_library.bzl",
    _fx_cc_shared_library = "fx_cc_shared_library",
)

# Public load visibility allows Fuchsia-owned BUILD.bazel files for third-party
# projects exposed as separate Bazel repositories to load this macro.
visibility("public")

fx_cc_shared_library = _fx_cc_shared_library
