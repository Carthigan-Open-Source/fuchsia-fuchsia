# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule and action helper for stripping ELF host binaries before distribution.

Host binaries in Bazel are intentionally built unstripped (`--strip=never`) so
debug symbol collection aspects can archive their unstripped DWARF sections.
Use `strip_host_binary` or `strip_host_binary_action` when packaging host tools
for distribution (for example, in IDK atoms or platform artifacts) so the
distributed binaries do not carry full DWARF debug info while the underlying
targets remain unstripped for symbolization.
"""

load(
    "//build/bazel/rules/python:py_toolchain.bzl",
    "PY_TOOLCHAIN_ATTRS",
    "generate_python_build_action",
)

visibility([
    "//build/bazel/...",
    "//src/virtualization/buildtools",
])

# Attributes required by rules that invoke `strip_host_binary_action()`.
STRIP_HOST_BINARY_ATTRS = {
    "_llvm_objcopy": attr.label(
        default = "@prebuilt_clang//:bin/llvm-objcopy",
        allow_single_file = True,
        executable = True,
        cfg = "exec",
    ),
    "_strip_host_tool_script": attr.label(
        default = "//build/bazel/scripts:strip_host_tool.py",
        allow_single_file = True,
    ),
} | PY_TOOLCHAIN_ATTRS

def strip_host_binary_action(ctx, *, src, output):
    """Registers a build action that strips debug info from an ELF host binary.

    Non-ELF inputs (such as scripts or Mach-O binaries) are copied unchanged.

    Args:
        ctx: Rule context (the rule's `attrs` must include
            `STRIP_HOST_BINARY_ATTRS`).
        src: Input File to strip.
        output: Declared output File for the stripped binary.
    """
    generate_python_build_action(
        ctx = ctx,
        py_script = ctx.file._strip_host_tool_script,
        inputs = [src],
        tools = [ctx.executable._llvm_objcopy],
        outputs = [output],
        arguments = [
            "--objcopy",
            ctx.executable._llvm_objcopy.path,
            "--input",
            src.path,
            "--output",
            output.path,
        ],
        mnemonic = "StripHostBinary",
        progress_message = "Stripping host binary %s" % src.short_path,
    )

def _strip_host_binary_impl(ctx):
    binary_info = ctx.attr.binary[DefaultInfo]
    src = binary_info.files_to_run.executable
    if not src:
        files = binary_info.files.to_list()
        if len(files) != 1:
            fail("`binary` must be an executable target or a single file, got %d files" % len(files))
        src = files[0]

    stripped = ctx.actions.declare_file(ctx.label.name + "/" + src.basename)
    strip_host_binary_action(ctx, src = src, output = stripped)

    return [
        DefaultInfo(
            files = depset([stripped]),
            executable = stripped,
            runfiles = binary_info.default_runfiles,
        ),
    ]

strip_host_binary = rule(
    doc = "Produces a stripped copy of an ELF host binary while keeping the underlying binary target unstripped for debug symbol collection.",
    implementation = _strip_host_binary_impl,
    executable = True,
    attrs = {
        "binary": attr.label(
            doc = "Host executable target or single binary file to strip.",
            mandatory = True,
            allow_files = True,
        ),
    } | STRIP_HOST_BINARY_ATTRS,
)
