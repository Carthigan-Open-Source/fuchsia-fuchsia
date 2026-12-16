# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `gzip()`, a rule that compresses a file with gzip."""

load(
    "//build/bazel/rules/python:py_toolchain.bzl",
    "PY_TOOLCHAIN_ATTRS",
    "generate_python_build_action",
)

visibility(["//src/..."])

def _gzip_impl(ctx):
    src = ctx.file.src
    out = ctx.outputs.output

    args = ctx.actions.args()
    args.add("--input", src)
    args.add("--output", out)

    generate_python_build_action(
        ctx,
        py_script = ctx.file._tool,
        inputs = [src],
        outputs = [out],
        arguments = [args],
        mnemonic = "Gzip",
        progress_message = "Compressing %s with gzip" % src.short_path,
    )

    return [DefaultInfo(files = depset([out]))]

gzip = rule(
    implementation = _gzip_impl,
    doc = """Compresses a file with gzip.

    The rule writes the content of `src`, in the gzip format, to
    `output`. The modification time in the gzip header is always zero,
    so the compressed file does not change from one build to the next.

    Example:

        gzip(
            name = "gzip_config",
            src = "data/config",
            output = "config.gz",
        )
    """,
    attrs = {
        "src": attr.label(
            doc = "The file to compress.",
            mandatory = True,
            allow_single_file = True,
        ),
        "output": attr.output(
            doc = "The compressed file, relative to the package of the target.",
            mandatory = True,
        ),
        "_tool": attr.label(
            default = "//build/tools/gzip",
            cfg = "exec",
            allow_single_file = True,
        ),
    } | PY_TOOLCHAIN_ATTRS,
)
