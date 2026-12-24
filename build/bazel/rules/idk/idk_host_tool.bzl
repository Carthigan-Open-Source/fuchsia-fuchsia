# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Forwarding definitions for IDK host tools."""

load(
    "//build/bazel/rules/idk/private:idk_host_tool.bzl",
    _idk_cc_binary_host_tool = "idk_cc_binary_host_tool",
    _idk_go_binary_host_tool = "idk_go_binary_host_tool",
    _idk_host_tool_atom = "idk_host_tool_atom",
    _idk_rustc_binary_host_tool = "idk_rustc_binary_host_tool",
)

# Macros that build a host tool binary in the specified language and define its
# IDK atom.
idk_cc_binary_host_tool = _idk_cc_binary_host_tool
idk_go_binary_host_tool = _idk_go_binary_host_tool
idk_rustc_binary_host_tool = _idk_rustc_binary_host_tool

# Defines only an IDK host tool atom for an existing executable.
# Prefer one of the language-specific macros above whenever possible, and only
# use this macro when really necessary (for example, when packaging an
# executable produced by a separate post-processing step).
idk_host_tool_atom = _idk_host_tool_atom
