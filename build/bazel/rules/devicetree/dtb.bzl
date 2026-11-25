# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule for compiling a devicetree source (`.dts` or `.dts.S`) into a `.dtb`."""

load(":dts_common.bzl", "DTB_COMPILE_ATTRS", "compile_dtb")

visibility([
    "//boards/...",
    "//build/bazel/rules/devicetree/...",
    "//examples/...",
    "//sdk/...",
    "//src/...",
    "//vendor/...",
    "//zircon/...",
])

def _dtb_impl(ctx):
    output_dtb = compile_dtb(ctx, rule_name = "dtb")
    return [
        DefaultInfo(
            files = depset([output_dtb]),
            runfiles = ctx.runfiles(files = [output_dtb]),
        ),
    ]

dtb = rule(
    doc = """Compiles a devicetree source file (`.dts` or `.dts.S`) into a `.dtb` blob.

    Equivalent to GN `dtb()` in //build/devicetree/devicetree.gni. Files ending in
    `.dts.S` are preprocessed with Clang before invoking `dtc`.
    """,
    implementation = _dtb_impl,
    attrs = DTB_COMPILE_ATTRS,
)
