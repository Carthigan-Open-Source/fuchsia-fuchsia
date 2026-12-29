# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `romfs_image()`, a rule that generates and verifies a flat ROMFS image."""

load(
    "//build/bazel/rules/host:strip_binary.bzl",
    "STRIP_HOST_BINARY_ATTRS",
    "strip_host_binary_action",
)
load(
    "//build/bazel/rules/python:py_toolchain.bzl",
    "PY_TOOLCHAIN_ATTRS",
    "generate_python_build_action",
)
load("//src/starnix/containers:linux_resource.bzl", "target_linux_transition")

visibility([
    "//src/starnix/...",
    "//src/virtualization/...",
])

def _romfs_image_impl(ctx):
    out = ctx.outputs.output
    out_verify = ctx.actions.declare_file(out.basename + ".verify", sibling = out)

    stripped_linux_srcs = []
    seen_linux_srcs = {}
    for f in ctx.files.linux_srcs:
        if f.path in seen_linux_srcs:
            continue
        seen_linux_srcs[f.path] = True
        stripped = ctx.actions.declare_file(ctx.label.name + "/stripped/" + f.path)
        strip_host_binary_action(ctx, src = f, output = stripped)
        stripped_linux_srcs.append(stripped)

    all_inputs = depset(ctx.files.srcs + stripped_linux_srcs)

    mkromfs_args = ctx.actions.args()
    mkromfs_args.add(out)
    mkromfs_args.add_all(all_inputs)

    ctx.actions.run(
        executable = ctx.executable._mkromfs,
        arguments = [mkromfs_args],
        inputs = all_inputs,
        outputs = [out],
        mnemonic = "MkRomfs",
        progress_message = "Generating ROMFS image %{label}",
    )

    verify_args = ctx.actions.args()
    verify_args.add(out)
    verify_args.add(out_verify)

    generate_python_build_action(
        ctx,
        py_script = ctx.file._romfsck,
        inputs = [out],
        outputs = [out_verify],
        arguments = [verify_args],
        mnemonic = "Romfsck",
        progress_message = "Verifying ROMFS image %{label}",
    )

    return [
        DefaultInfo(
            files = depset([out]),
            runfiles = ctx.runfiles(files = [out]),
        ),
        OutputGroupInfo(
            _validation = depset([out_verify]),
        ),
    ]

romfs_image = rule(
    doc = """Generates a flat ROMFS image from the provided files and verifies it.

    This is the Bazel counterpart of the GN `romfs_image()` template in
    `//src/virtualization/buildtools/romfs_image.gni`. It runs `mkromfs` in the
    exec configuration to pack the basenames of `srcs` and `linux_srcs` into
    `output`, and attaches `romfsck.py` as a `_validation` action so the image
    header, alignment, and checksum are verified whenever the target is built.

    `DefaultInfo.files` contains only `output`, so `romfs_image()` targets can
    be passed directly to `resource(src = ..., dest = ...)`.

    `mkromfs` stores each file under its basename and rejects duplicate
    basenames. Entries in `linux_srcs` are transitioned to
    `//build/bazel/platforms:linux_starnix_<cpu>` via `target_linux_transition`
    and stripped via `strip_host_binary_action` (using `llvm-objcopy
    --strip-all` for ELF binaries and copying non-ELF files unchanged) into
    `<name>/stripped/<path>`, preserving their original basenames.
    """,
    implementation = _romfs_image_impl,
    attrs = {
        "srcs": attr.label_list(
            doc = "Files or targets to include in the ROMFS image in the current configuration.",
            allow_files = True,
            default = [],
        ),
        "linux_srcs": attr.label_list(
            doc = """Files or binary targets built for
            `//build/bazel/platforms:linux_starnix_<cpu>` (via
            `target_linux_transition`), stripped with `strip_host_binary_action`
            (preserving basenames), and included in the ROMFS image.
            """,
            allow_files = True,
            default = [],
            cfg = target_linux_transition,
        ),
        "output": attr.output(
            doc = "The generated ROMFS image file, relative to the package of the target.",
            mandatory = True,
        ),
        "_mkromfs": attr.label(
            default = Label(":mkromfs"),
            executable = True,
            cfg = "exec",
        ),
        "_romfsck": attr.label(
            default = Label(":romfsck.py"),
            allow_single_file = True,
            cfg = "exec",
        ),
    } | PY_TOOLCHAIN_ATTRS | STRIP_HOST_BINARY_ATTRS,
)
