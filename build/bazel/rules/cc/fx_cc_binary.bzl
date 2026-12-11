# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining a Fuchsia C++ binary."""

# TODO(https://fxbug.dev/594851349): Add load visibility once uses from
# external repositories (for example, `@freetype2` in
# `//src/fonts/freetype_ffi:third-party-freetype2.BUILD.bazel`) are
# addressed.

load(
    "//build/bazel/rules/cc/private:fx_cc_binary.bzl",
    _fx_cc_binary = "fx_cc_binary",
)

fx_cc_binary = _fx_cc_binary
