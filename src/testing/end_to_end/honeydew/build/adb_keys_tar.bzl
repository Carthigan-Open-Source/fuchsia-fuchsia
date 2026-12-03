# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel rule to bundle Honeydew ADB vendor keys into a deterministic tarball."""

load("//build/bazel/rules/python:py_toolchain.bzl", "PY_TOOLCHAIN_ATTRS", "generate_python_build_action")

visibility(["//src/testing/end_to_end/honeydew/..."])

def _adb_keys_tar_impl(ctx):
    key_files = ctx.files.keys
    if not key_files:
        return [DefaultInfo(files = depset())]

    first = key_files[0]
    dir_parts = []
    if first.root.path:
        dir_parts.append(first.root.path)
    if first.owner.workspace_root:
        dir_parts.append(first.owner.workspace_root)
    if first.owner.package:
        dir_parts.append(first.owner.package)
    strip_prefix = ctx.attr.strip_prefix.strip("/")
    if strip_prefix:
        dir_parts.append(strip_prefix)
    input_dir = "/".join(dir_parts) if dir_parts else "."

    prefix = (input_dir + "/") if input_dir != "." else None
    for key_file in key_files:
        if not key_file.basename.endswith(".adb_key"):
            fail("Expected *.adb_key files in keys, got '%s'." % key_file.path)
        if prefix and not key_file.path.startswith(prefix):
            fail("All key files must be under '%s', got '%s'." % (input_dir, key_file.path))

    out_tar = ctx.actions.declare_file(ctx.attr.out)

    args = ctx.actions.args()
    args.add("--input-dir", input_dir)
    args.add("--output", out_tar)

    generate_python_build_action(
        ctx,
        py_script = ctx.file._script,
        inputs = key_files,
        outputs = [out_tar],
        arguments = [args],
        mnemonic = "HoneydewAdbKeysTar",
        progress_message = "Creating Honeydew ADB keys tarball %{output}",
    )

    return [DefaultInfo(files = depset([out_tar]))]

adb_keys_tar = rule(
    implementation = _adb_keys_tar_impl,
    doc = """Creates a deterministic tarball of *.adb_key files using create_adb_keys_tar.py.

    When `keys` provides no files (e.g., open-source checkouts or empty key directories),
    registers no build action and returns an empty `DefaultInfo`.
    """,
    attrs = {
        "keys": attr.label(
            default = "@honeydew_adb_keys//:keys",
            allow_files = True,
            doc = "Target providing *.adb_key files to bundle.",
        ),
        "out": attr.string(
            default = "adb_keys.tar",
            doc = "Output tarball filename.",
        ),
        "strip_prefix": attr.string(
            default = "",
            doc = "Optional package-relative subdirectory prefix to strip from key paths.",
        ),
        "_script": attr.label(
            default = "//src/testing/end_to_end/honeydew/scripts:create_adb_keys_tar.py",
            allow_single_file = True,
        ),
    } | PY_TOOLCHAIN_ATTRS,
)
