# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines the ffx_apply_version rule for applying version info to ffx binaries.

This rule solves the problem that ffx, being the largest binary in the
build, takes a long time to link. It is desirable to minimize causes of cache
invalidations for builds of this binary, so as to save build time. One of the
causes of invalidations is changes in repository version information, that
will occur for every patch in CI/CQ, even if no source files for ffx or its
dependencies change. Applying the version post-link avoids these costs, as it
is cheap compared to re-linking the binary.

This rule works with both stripped and unstripped binaries as input, but will
always produce a stripped binary. The build-id directory entry for the stripped
binary is not produced, if that's needed, it should be produced in a separate
action, and this rule used with the resultant stripped binary.
"""

load("@fuchsia_build_info//:args.bzl", "build_info_version")

def _ffx_apply_version_impl(ctx):
    unversioned = ctx.file.unversioned_binary
    output_name = ctx.attr.output_name or ctx.attr.name
    versioned = ctx.actions.declare_file(output_name)

    args = ctx.actions.args()

    # -x applies a "strip" on the output. Strip is currently performed after the link
    # step in the normal toolchain rules, and uses this same flag on most platforms.
    args.add("-x")
    args.add("--update-section=.ffx_version=%s" % ctx.file._version_info.path)
    args.add("--update-section=.ffx_build=%s" % ctx.file._build_version.path)
    args.add(unversioned)
    args.add(versioned)

    # When build_info_version is set (e.g. to the unique Buildbucket build ID on
    # CI/CQ), build_version.bin changes on every build, making FfxApplyVersion a
    # guaranteed remote cache miss. Run locally in that case to avoid shipping
    # large ffx binaries to/from RBE for a fast llvm-objcopy section update,
    # while keeping RBE enabled when build_info_version is empty (e.g. default
    # developer builds where remote cache hits and remote stripping still help).
    execution_requirements = {"no-remote": "1"} if build_info_version != "" else None

    ctx.actions.run(
        executable = ctx.executable._llvm_objcopy,
        arguments = [args],
        inputs = [unversioned, ctx.file._version_info, ctx.file._build_version],
        outputs = [versioned],
        execution_requirements = execution_requirements,
        mnemonic = "FfxApplyVersion",
        progress_message = "Applying version to %s" % ctx.label,
    )

    runfiles = ctx.runfiles(files = ctx.files.runtime_files).merge(
        ctx.attr.unversioned_binary[DefaultInfo].default_runfiles,
    )

    return [
        DefaultInfo(
            files = depset([versioned]),
            executable = versioned,
            runfiles = runfiles,
        ),
    ]

ffx_apply_version = rule(
    implementation = _ffx_apply_version_impl,
    attrs = {
        "unversioned_binary": attr.label(
            doc = "Unversioned binary",
            mandatory = True,
            allow_single_file = True,
        ),
        "output_name": attr.string(
            doc = "Name of the output versioned binary. Defaults to the target name.",
            default = "",
        ),
        "runtime_files": attr.label_list(
            doc = "Additional files required at runtime (exposed in DefaultInfo.runfiles).",
            default = [],
            allow_files = True,
        ),
        "_version_info": attr.label(
            doc = "Version info binary file",
            default = "//src/developer/ffx/lib/version/build:version_info.bin",
            allow_single_file = True,
        ),
        "_build_version": attr.label(
            doc = "Build version binary file",
            default = "//src/developer/ffx/lib/version/build:build_version.bin",
            allow_single_file = True,
        ),
        "_llvm_objcopy": attr.label(
            default = "@prebuilt_clang//:bin/llvm-objcopy",
            allow_single_file = True,
            executable = True,
            cfg = "exec",
        ),
    },
    executable = True,
)
