# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel rule and macro for publishing a devhost package repository for ffx_e2e_test()."""

load("@fuchsia_rules_common//:local_actions.bzl", "LOCAL_ONLY_ACTION_KWARGS")
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")

visibility([
    "//src/developer/ffx/...",
    "//src/memory/tools/dupefinder/tests/e2e/...",
])

def _ffx_e2e_package_repository_impl(ctx):
    out_dir = ctx.actions.declare_directory(ctx.label.name)
    keys = ctx.files._keys
    metadata = ctx.files._metadata

    direct_inputs = keys + metadata
    manifest_files = []
    for pkg in ctx.attr.packages:
        pkg_info = pkg[FuchsiaPackageInfo]
        direct_inputs.extend(pkg_info.files)
        manifest_files.append(pkg_info.package_manifest)

    inputs = depset(direct = direct_inputs + manifest_files)

    args = ctx.actions.args()
    args.add(ctx.executable._package_tool)
    args.add(out_dir.path)
    args.add(str(len(keys)))
    args.add_all(keys)
    args.add(str(len(metadata)))
    args.add_all(metadata)
    args.add_all(manifest_files, before_each = "--package")

    script = """
set -euo pipefail
PACKAGE_TOOL="$1"
OUT_DIR="$2"
shift 2

NUM_KEYS="$1"
shift
mkdir -p "${OUT_DIR}/keys"
for ((i=0; i<NUM_KEYS; i++)); do
  cp -Lf "$1" "${OUT_DIR}/keys/"
  shift
done

NUM_META="$1"
shift
mkdir -p "${OUT_DIR}/repository"
for ((i=0; i<NUM_META; i++)); do
  cp -Lf "$1" "${OUT_DIR}/repository/"
  shift
done
cp -Lf "${OUT_DIR}/repository/9.root.json" "${OUT_DIR}/repository/root.json"

"${PACKAGE_TOOL}" repository publish \
  --time-versioning \
  --copy-mode copy \
  --trusted-root "${OUT_DIR}/repository/9.root.json" \
  "$@" \
  "${OUT_DIR}"
"""

    ctx.actions.run_shell(
        inputs = inputs,
        outputs = [out_dir],
        tools = [ctx.executable._package_tool],
        command = script,
        arguments = [args],
        mnemonic = "FfxE2ePackageRepo",
        progress_message = "Publishing ffx e2e package repository %s" % ctx.label.name,
        **LOCAL_ONLY_ACTION_KWARGS
    )

    return [DefaultInfo(files = depset([out_dir]))]

_ffx_e2e_package_repository = rule(
    doc = "Publishes Fuchsia packages into a devhost repository directory.",
    implementation = _ffx_e2e_package_repository_impl,
    provides = [DefaultInfo],
    attrs = {
        "packages": attr.label_list(
            doc = "Fuchsia packages to publish into the repository.",
            providers = [FuchsiaPackageInfo],
        ),
        "_keys": attr.label(
            default = Label("//src/sys/pkg/repositories/devhost/keys:keys"),
            allow_files = True,
        ),
        "_metadata": attr.label(
            default = Label("//src/sys/pkg/repositories/devhost:metadata"),
            allow_files = True,
        ),
        "_package_tool": attr.label(
            default = Label("//src/sys/pkg/bin/package-tool:package-tool"),
            executable = True,
            cfg = "exec",
        ),
    },
)

def _ffx_e2e_package_repository_macro_impl(name, visibility, packages):
    _ffx_e2e_package_repository(
        name = name,
        testonly = True,
        packages = packages,
        target_compatible_with = ["@platforms//os:fuchsia"],
        visibility = visibility,
    )

ffx_e2e_package_repository = macro(
    doc = "Defines a devhost package repository for ffx_e2e_test().",
    implementation = _ffx_e2e_package_repository_macro_impl,
    attrs = {
        "packages": attr.label_list(
            default = [],
            doc = "Fuchsia packages to publish into the repository.",
        ),
    },
)
