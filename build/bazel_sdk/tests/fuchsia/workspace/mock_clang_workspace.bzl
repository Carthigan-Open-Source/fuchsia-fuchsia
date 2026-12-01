# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Test repository rule wrapping prebuilt clang with colliding Bazel metadata."""

def _mock_clang_workspace_repository_impl(ctx):
    clang_dir = ctx.path(ctx.attr.clang_dir)
    for entry in clang_dir.readdir():
        if entry.basename in ("BUILD", "BUILD.bazel", "MODULE.bazel", "REPO.bazel", "WORKSPACE", "WORKSPACE.bazel"):
            continue
        ctx.symlink(entry, entry.basename)

    # Populate Bazel metadata and colliding files to verify that
    # `fuchsia_clang_repository(from_workspace = ...)` and
    # `prepare_clang_repository` do not leak them or overwrite caller entries.
    ctx.file("sentinel", content = "", executable = False)
    ctx.file("BUILD.bazel", content = 'exports_files(["sentinel"])\n', executable = False)
    ctx.file("MODULE.bazel", content = 'module(name = "colliding_module")\n', executable = False)
    ctx.file("REPO.bazel", content = 'ignore_directories(["lib"])\n', executable = False)
    ctx.file("WORKSPACE", content = "", executable = False)
    ctx.file("WORKSPACE.bazel", content = "", executable = False)
    ctx.file("defs.bzl", content = 'fail("defs.bzl was overwritten")\n', executable = False)
    ctx.file(
        "common/toolchains/clang/repository_utils.bzl",
        content = 'fail("common was overwritten")\n',
        executable = False,
    )

mock_clang_workspace_repository = repository_rule(
    implementation = _mock_clang_workspace_repository_impl,
    attrs = {
        "clang_dir": attr.label(mandatory = True),
    },
)
