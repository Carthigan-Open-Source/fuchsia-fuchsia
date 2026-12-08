# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macros for Go host tests that emulate Fuchsia using a product bundle."""

load("@rules_fuchsia//fuchsia:assembly.bzl", "BUILD_TYPES", "fuchsia_test_product_bundle")
load("//build/bazel/rules/host_tests:host_go_test.bzl", "host_go_test")
load("//build/bazel/rules/host_tests:host_test_data.bzl", "host_test_data_product_bundle")
load("//build/bazel/rules/host_tests:test_tags.bzl", "NEEDS_ASSEMBLY_TAG")

visibility([
    "//build/bazel/rules/host_tests/tests/go",
    "//src/...",
])

def emulator_test_product_bundle(
        name,
        product_config_json = None,
        board_config = None,
        **kwargs):
    """Define a test product bundle for emulator_go_test()s.

    emulator_go_test() calls this itself, so only use it directly to share one
    product bundle across several tests through their `product_bundle`.

    Args:
      name: Name of the product bundle target.
      product_config_json: Product configuration. Defaults to an eng build with
        no other settings.
      board_config: Board configuration. Defaults to the emulator board for the
        build's target CPU.
      **kwargs: Common Bazel rule attributes (e.g. `tags`, `testonly`,
        `visibility`).
    """
    fuchsia_test_product_bundle(
        name = name,
        board_config = board_config or "//boards:default_for_emulator",
        product_config_json = product_config_json or {
            "platform": {"build_type": BUILD_TYPES.ENG},
        },
        **kwargs
    )

def emulator_go_test(
        name,
        product_config_json = None,
        board_config = None,
        product_bundle = None,
        test_args = [],
        test_data = [],
        tags = [],
        timeout = "5m",
        **kwargs):
    """Define a host_go_test() that runs an emulator against a product bundle.

    Unless `product_bundle` is set, builds an emulator_test_product_bundle()
    named `<name>_product_bundle`. Either way, stages the product bundle into
    the test's runtime directory and passes it via `--emulator.pb-path`.

    Attaches `"fuchsia:needs_assembly"` so `regenerator.py` routes the test
    through `//build/bazel/assembly_host_tests`, which supplies IDK, board BIBs, and
    assembly inputs alongside `--config=host`. That action only exists in
    builds with a board that aren't bringup builds, and including the test in
    other builds is an error.

    Args:
      name: Name of the host_test target.
      product_config_json: Product configuration for the test product bundle.
        See emulator_test_product_bundle().
      board_config: Board configuration for the test product bundle. See
        emulator_test_product_bundle().
      product_bundle: An existing product bundle target to stage instead of
        building one, e.g. to share one emulator_test_product_bundle() across
        several tests. Can't be combined with `product_config_json` or
        `board_config`.
      test_args: Arguments passed to the Go test binary.
      test_data: Additional host_test_data / data dependencies.
      tags: Additional Bazel tags for the test target.
      timeout: Go test timeout passed through to `host_go_test`.
      **kwargs: Additional arguments forwarded to `host_go_test`.
    """
    test_tags = list(tags or [])
    if NEEDS_ASSEMBLY_TAG not in test_tags:
        test_tags.append(NEEDS_ASSEMBLY_TAG)

    # Keep `:all` from building the product bundle for tests that are
    # themselves excluded from wildcards.
    pb_tags = ["manual"] if "manual" in test_tags else []
    pb_dest = name + "_product_bundle"

    if product_bundle:
        if product_config_json != None or board_config != None:
            fail("product_bundle can't be combined with product_config_json or board_config")
    else:
        emulator_test_product_bundle(
            name = pb_dest,
            product_config_json = product_config_json,
            board_config = board_config,
            testonly = True,
            tags = pb_tags,
            visibility = ["//visibility:private"],
        )
        product_bundle = ":" + pb_dest

    pb_data_name = name + "_product_bundle_data"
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
