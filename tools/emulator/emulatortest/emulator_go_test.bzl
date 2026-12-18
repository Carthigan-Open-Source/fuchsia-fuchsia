# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macros for Go host tests that emulate Fuchsia using a product bundle."""

load(
    "@rules_fuchsia//fuchsia:assembly.bzl",
    "BUILD_TYPES",
    "fuchsia_product",
    "fuchsia_product_bundle",
    "fuchsia_test_product_bundle",
)
load("@rules_fuchsia//fuchsia/constraints:target_compatibility.bzl", "COMPATIBILITY")
load("//build/bazel/rules/assembly:package_from_fuchsia_platform.bzl", "package_from_fuchsia_platform")
load("//build/bazel/rules/assembly:product_configuration.bzl", "product_configuration")
load("//build/bazel/rules/host_tests:host_go_test.bzl", "host_go_test")
load("//build/bazel/rules/host_tests:host_test_data.bzl", "host_test_data_product_bundle")
load("//build/bazel/rules/host_tests:test_tags.bzl", "E2E_TAG", "NEEDS_ASSEMBLY_TAG")

visibility([
    "//build/bazel/rules/host_tests/tests/go",
    "//src/...",
])

def emulator_test_product_bundle(
        *,
        name,
        product_config_json = None,
        board_config = None,
        bootfs_files_package = None,
        testonly = True,
        visibility = None,
        **kwargs):
    """Define a test product bundle for emulator_go_test()s.

    Args:
      name: Name of the product bundle target.
      product_config_json: Product configuration. Defaults to an eng build with
        no other settings.
      board_config: Board configuration. Defaults to the emulator board for the
        build's target CPU.
      bootfs_files_package: An fx_bootfs_files_package() whose files are added
        to bootfs, like GN's test_product_bundle(bootfs_files_labels = ...).
      testonly: Whether the product bundle targets are testonly. Defaults to
        True.
      visibility: Visibility for the product bundle target.
      **kwargs: Common Bazel rule attributes (e.g. `tags`).
    """
    board_config = board_config or "//boards:default_for_emulator"
    product_config_json = product_config_json or {
        "platform": {"build_type": BUILD_TYPES.ENG},
    }
    if not bootfs_files_package:
        fuchsia_test_product_bundle(
            name = name,
            board_config = board_config,
            product_config_json = product_config_json,
            testonly = testonly,
            visibility = visibility,
            **kwargs
        )
        return

    # fuchsia_test_product_bundle() can't add bootfs files, which only the
    # in-tree product_configuration() supports, so assemble the same product
    # bundle from its parts.
    target_compatible_with = COMPATIBILITY.FUCHSIA_CONDITION

    # Product configurations are built in the `fuchsia_sdk` configuration,
    # where platform packages like fx_bootfs_files_package()s can't be
    # compiled.
    bootfs_files_package_name = name + ".bootfs_files_package"
    package_from_fuchsia_platform(
        name = bootfs_files_package_name,
        package = bootfs_files_package,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = ["//visibility:private"],
        **kwargs
    )

    product_config_name = name + ".product_config"
    product_configuration(
        name = product_config_name,
        product_config_json = product_config_json,
        bootfs_files_package = ":" + bootfs_files_package_name,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = ["//visibility:private"],
        **kwargs
    )

    product_name = name + ".product"
    fuchsia_product(
        name = product_name,
        board_config = board_config,
        platform_artifacts = "//build/bazel/assembly/assembly_input_bundles:platform_eng",
        product_config = ":" + product_config_name,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = ["//visibility:private"],
        **kwargs
    )

    fuchsia_product_bundle(
        name = name,
        main = ":" + product_name,
        product_bundle_name = name,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
        **kwargs
    )

def emulator_go_test(
        *,
        name,
        product_bundle,
        test_args = [],
        test_data = [],
        tags = [],
        timeout = "5m",
        **kwargs):
    """Define a host_go_test() that runs an emulator against a product bundle.

    Stages `product_bundle` into the test's runtime directory and passes it via
    `--emulator.pb-path`.

    Attaches `"fuchsia:needs_assembly"` so `regenerator.py` routes the test
    through `//build/bazel/assembly_host_tests`, which supplies IDK, board BIBs, and
    assembly inputs alongside `--config=host`. That action only exists in
    builds with a board, and including the test in other builds is an error.

    Args:
      name: Name of the host_test target.
      product_bundle: Product bundle target to stage and pass to the test via
        `--emulator.pb-path`, typically defined with
        emulator_test_product_bundle() or gn_product_bundle().
      test_args: Arguments passed to the Go test binary.
      test_data: Additional host_test_data / data dependencies.
      tags: Additional Bazel tags for the test target.
      timeout: Go test timeout passed through to `host_go_test`.
      **kwargs: Additional arguments forwarded to `host_go_test`.
    """
    test_tags = list(tags or [])
    if E2E_TAG not in test_tags:
        test_tags.append(E2E_TAG)
    if NEEDS_ASSEMBLY_TAG not in test_tags:
        test_tags.append(NEEDS_ASSEMBLY_TAG)

    # Keep `:all` from building the product bundle for tests that are
    # themselves excluded from wildcards.
    pb_tags = ["manual"] if "manual" in test_tags else []
    pb_dest = name + ".product_bundle"
    pb_data_name = name + ".product_bundle_data"
    host_test_data_product_bundle(
        name = pb_data_name,
        product_bundle = product_bundle,
        dest_dir = pb_dest,
        testonly = True,
        tags = pb_tags,
        visibility = ["//visibility:private"],
    )

    # //tools/emulator/emulatortest's data (//tools/emulator:test_data) stages
    # the emulator archives at test_data/emulator, relative to the runtime
    # directory that the host_test() wrapper runs the test from.
    all_test_args = [
        "--emulator.pb-path",
        pb_dest,
        "--emulator.test-data-dir",
        "test_data",
    ] + list(test_args or [])

    host_go_test(
        name = name,
        test_args = all_test_args,
        test_data = list(test_data or []) + [":" + pb_data_name],
        tags = test_tags,
        timeout = timeout,
        **kwargs
    )
