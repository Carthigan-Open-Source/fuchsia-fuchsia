# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""TRANSITIONAL rule that merges BootFS files packages during the GN -> Bazel `bootfs_test()` migration.

`product_configuration(bootfs_files_package = ...)` accepts a single package,
but while `bootfs_test()` targets are migrated to `fx_bootfs_test()` one at a
time, the BootFS test files of the bringup `*_with_tests` products come from
two sources:

- a GN-built package (e.g. `//products/bringup:bootfs_test_files_package`),
  with the tests that are not migrated yet and `//src/testing/runtests`, and
- the Bazel-built `//src/bringup/tests:bootfs_tests_package` of the migrated
  `fx_bootfs_test()` targets.

TODO(https://fxbug.dev/590684026): Remove this rule once every `bootfs_test()`
and `//src/testing/runtests` are built by Bazel: pass the Bazel package to
`product_configuration()` directly, delete the GN packages, and move the GN
`bazel_test_suite()` that exports the migrated tests to `tests.json` (it's
reached through `//src/bringup/tests:bootfs-tests`) so that it stays reachable
from the `*_with_tests` product bundles.
"""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load("@fuchsia_rules_common//:local_actions.bzl", "LOCAL_ONLY_ACTION_KWARGS")
load(
    "@fuchsia_rules_common//debug_symbols:debug_symbols.bzl",
    "merge_debug_symbol_infos",
)
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")

visibility([
    "//products/...",
    "//vendor/google/products/...",
])

def _merge_bootfs_files_packages_impl(ctx):
    package_name = ctx.attr.package_name or ctx.label.name
    package_infos = [p[FuchsiaPackageInfo] for p in ctx.attr.packages]

    pkg_dir = ctx.label.name + "_pkg/"
    package_manifest = ctx.actions.declare_file(pkg_dir + "package_manifest.json")
    meta_far = ctx.actions.declare_file(pkg_dir + "meta.far")

    # The merged package manifest references the blobs of the input packages
    # rather than copying them, so consumers need all of their files.
    input_files = [f for info in package_infos for f in info.files]

    args = ctx.actions.args()
    args.add_all(
        [info.package_manifest for info in package_infos],
        before_each = "--package-manifest",
    )
    args.add("--package-name", package_name)
    args.add("--package-tool", ctx.executable._package_tool)
    args.add("--api-level", ctx.attr._current_api_level[BuildSettingInfo].value)
    args.add("--output-dir", package_manifest.dirname)

    ctx.actions.run(
        executable = ctx.executable._merge_tool,
        arguments = [args],
        inputs = depset([info.package_manifest for info in package_infos] + input_files),
        tools = [ctx.executable._package_tool],
        outputs = [package_manifest, meta_far],
        mnemonic = "MergeBootfsFilesPackages",
        progress_message = "Merging BootFS files packages for %{label}",
        **LOCAL_ONLY_ACTION_KWARGS
    )

    return [
        DefaultInfo(files = depset([package_manifest, meta_far] + input_files)),
        # Only the fields that `product_configuration(bootfs_files_package = ...)`
        # reads are set.
        FuchsiaPackageInfo(
            package_manifest = package_manifest,
            package_name = package_name,
            meta_far = meta_far,
            files = [package_manifest, meta_far] + input_files,
            build_id_dirs = [
                d
                for info in package_infos
                for d in (getattr(info, "build_id_dirs", None) or [])
            ],
            packaged_components = [],
        ),
        merge_debug_symbol_infos(ctx.attr.packages),
    ]

merge_bootfs_files_packages = rule(
    doc = """TRANSITIONAL: Merges BootFS files packages into a single package for `product_configuration(bootfs_files_package = ...)`.

    Only exists to combine the GN- and Bazel-built BootFS test files packages of
    the bringup `*_with_tests` products while `bootfs_test()` targets are
    migrated to `fx_bootfs_test()`. Remove it once that migration is done.

    Every non-`meta/` blob of `packages` is installed into BootFS, at its path
    without any `bootfs/` prefix, like Assembly does. Blobs with the same
    destination and merkle (e.g. shared runtime libraries such as
    `lib/libfdio.so`) are deduplicated, keeping the first package's copy, and
    blobs with the same destination but different merkles fail the build.
    """,
    implementation = _merge_bootfs_files_packages_impl,
    provides = [FuchsiaPackageInfo],
    attrs = {
        "packages": attr.label_list(
            doc = "The BootFS files packages to merge.",
            providers = [FuchsiaPackageInfo],
            mandatory = True,
            allow_empty = False,
        ),
        "package_name": attr.string(
            doc = "The name of the merged package. Defaults to the target name.",
        ),
        "_merge_tool": attr.label(
            default = "//build/bazel/rules/packages/tools:merge_bootfs_files_packages",
            executable = True,
            cfg = "exec",
        ),
        "_package_tool": attr.label(
            default = "//src/sys/pkg/bin/package-tool",
            executable = True,
            cfg = "exec",
        ),
        "_current_api_level": attr.label(
            default = "@//build/bazel/versioning:api_level",
        ),
    },
)
