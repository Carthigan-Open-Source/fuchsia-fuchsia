# Copyright 2022 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Repository rules used to populate Clang-based repositories."""

load(
    "@rules_fuchsia//common:repository_utils.bzl",
    "bazel_major_version_is_at_least",
)
load(
    "@rules_fuchsia//common:toolchains/clang/repository_utils.bzl",
    "prepare_clang_repository",
)
load(
    "@rules_fuchsia//fuchsia/workspace:utils.bzl",
    "abspath_from_full_label_or_repo_relpath",
)

# generate_prebuilt_clang_toolchain_repository() is used to generate
# an external repository that contains a copy of the prebuilt
# Clang toolchain that is already available in the Fuchsia source
# tree, then adding Bazel specific files there.
#
# Because repository_ctx.symlink only works for real files and
# not directories, we have to invoke a special script to perform
# the copy, possibly using hard links.
#
def _generate_prebuilt_clang_toolchain_impl(repo_ctx):
    prepare_clang_repository(
        repo_ctx,
        abspath_from_full_label_or_repo_relpath(repo_ctx, repo_ctx.attr.clang_install_dir),
    )
    workspace_dir = str(repo_ctx.workspace_root)

    if repo_ctx.attr.repository_version_file:
        # Force Bazel to record an association with this file, if it is provided.
        # If its content changes (for example after a `jiri update` that modifies
        # the toolchain directory), this Bazel repository will be automatically
        # re-generated.
        if bazel_major_version_is_at_least(repo_ctx, 7):
            repo_ctx.watch("%s/%s" % (workspace_dir, repo_ctx.attr.repository_version_file))
        else:
            # This can only work if the path does not cross package boundaries.
            repo_ctx.path(Label("@//:" + repo_ctx.attr.repository_version_file))

    repo_ctx.symlink(
        repo_ctx.path(Label("@//build/bazel/toolchains/clang:prebuilt_clang.BUILD.bazel")),
        "BUILD.bazel",
    )

    repo_ctx.symlink(
        workspace_dir + "/build/bazel_sdk/bazel_rules_fuchsia/common",
        "common",
    )

generate_prebuilt_clang_toolchain_repository = repository_rule(
    implementation = _generate_prebuilt_clang_toolchain_impl,
    attrs = {
        "clang_install_dir": attr.string(
            doc = "Clang installation directory, a full label, or path relative to workspace root.",
            mandatory = True,
        ),
        "repository_version_file": attr.string(
            doc = "Clang toolchain content identification file, relative to workspace root.",
            mandatory = False,
        ),
    },
)

def _generate_prebuilt_llvm_repository_impl(repo_ctx):
    workspace_dir = str(repo_ctx.workspace_root)

    # Symlink the content of the LLVM installation directory into the repository.
    # This allows us to add Bazel-specific files in this location.

    # Resolve full path of script before executing it, this ensures that the repository
    # rule will be re-run everytime the invoked script is modified.
    script_path = str(repo_ctx.path(Label("@//build/bazel/scripts:symlink-directory.py")))

    # Bazel can't track the directory that symlink-directory.py mirrors, so
    # without this the repository would go stale when the LLVM prebuilt
    # changes (e.g. after a `jiri update` that rolls it).
    repo_ctx.watch("%s/%s" % (workspace_dir, repo_ctx.attr.repository_version_file))

    llvm_install_dir = repo_ctx.attr.llvm_install_dir
    if llvm_install_dir.startswith("@"):
        # Resolve labels here rather than in abspath_from_full_label_or_repo_relpath()
        # so apparent repository names (e.g. @fuchsia_build_config) use this
        # module's repository mapping instead of @rules_fuchsia's.
        install_dir = str(repo_ctx.path(Label(llvm_install_dir)))
    else:
        install_dir = abspath_from_full_label_or_repo_relpath(repo_ctx, llvm_install_dir)
    if repo_ctx.attr.llvm_platform:
        # Resolve symlinked host_prebuilts/llvm to its parent LLVM directory,
        # then select the requested platform sibling (e.g. linux-x64, linux-arm64).
        install_dir = "%s/%s" % (
            repo_ctx.path(install_dir).realpath.dirname,
            repo_ctx.attr.llvm_platform,
        )

    result = repo_ctx.execute(
        [
            script_path,
            install_dir,
            ".",
        ],
        quiet = False,  # False for debugging!
    )
    if result.return_code != 0:
        fail("Failed to symlink LLVM directory %s: %s" % (install_dir, result.stderr))

    # Symlink the BUILD.bazel file.
    repo_ctx.symlink(
        repo_ctx.path(Label("@//build/bazel/toolchains/clang:prebuilt_llvm.BUILD.bazel")),
        "BUILD.bazel",
    )

generate_prebuilt_llvm_repository = repository_rule(
    implementation = _generate_prebuilt_llvm_repository_impl,
    attrs = {
        "llvm_install_dir": attr.string(
            mandatory = True,
            doc = "Location of prebuilt LLVM toolchain installation, a full label, or relative to workspace dir",
        ),
        "llvm_platform": attr.string(
            default = "",
            doc = "Optional platform subdirectory (e.g. 'linux-x64', 'linux-arm64') resolved as a sibling of llvm_install_dir.",
        ),
        "repository_version_file": attr.string(
            mandatory = True,
            doc = "Content hash file for the LLVM prebuilt, relative to workspace root.",
        ),
    },
)
