# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Platform transition helper for host ELF verification of Fuchsia AArch64 VX binaries."""

visibility("private")

def _fuchsia_arm64_transition_impl(_settings, _attr):
    return {
        "//command_line_option:platforms": "@//build/bazel/platforms:fuchsia_platform_arm64",
    }

_fuchsia_arm64_transition = transition(
    implementation = _fuchsia_arm64_transition_impl,
    inputs = [],
    outputs = ["//command_line_option:platforms"],
)

def _fuchsia_arm64_binary_filegroup_impl(ctx):
    files = ctx.attr.binary[0][DefaultInfo].files.to_list()
    if len(files) != 1:
        fail("Expected exactly 1 file from {}, got {}".format(ctx.attr.binary[0].label, len(files)))
    out = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.symlink(output = out, target_file = files[0])
    return [DefaultInfo(files = depset([out]))]

fuchsia_arm64_binary_filegroup = rule(
    doc = "Builds `binary` for Fuchsia AArch64 via platform transition and exposes the ELF as a single file for host inspection tests.",
    implementation = _fuchsia_arm64_binary_filegroup_impl,
    attrs = {
        "binary": attr.label(
            mandatory = True,
            cfg = _fuchsia_arm64_transition,
            doc = "Fuchsia AArch64 binary target to inspect from a host test.",
        ),
        "_allowlist_function_transition": attr.label(
            default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
        ),
    },
)
