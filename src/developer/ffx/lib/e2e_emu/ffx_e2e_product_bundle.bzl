# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macro for defining an emulator product bundle for ffx_e2e_test()."""

load("@fuchsia_build_info//:args.bzl", "target_cpu")
load(
    "@rules_fuchsia//fuchsia:assembly.bzl",
    "fuchsia_product",
    "fuchsia_product_bundle",
    "fuchsia_product_configuration",
)
load(
    "//build/bazel/rules/assembly:package_from_fuchsia_platform.bzl",
    "package_from_fuchsia_platform",
)

visibility([
    "//src/developer/ffx/...",
    "//src/memory/tools/dupefinder/tests/e2e/...",
])

_SDK_TARGET_COMPATIBLE_WITH = [
    "@platforms//os:fuchsia",
    "//build/bazel/platforms:fuchsia_artifacts_build_with_sdk_rules",
]

def ffx_e2e_product_bundle(
        *,
        name,
        product_configuration,
        base_packages = [],
        product_bundle_name = None,
        visibility = None):
    """Defines a product bundle for an ffx_e2e_test() using an emulator board.

    Args:
      name: (string) Target name for the fuchsia_product_bundle().
      product_configuration: (dict) Product configuration JSON dictionary
        forwarded to fuchsia_product_configuration(product_config_json = ...).
      base_packages: (list[label]) Optional additional base packages to include
        in the product configuration.
      product_bundle_name: (string) Optional name for the product bundle.
        Defaults to `name`.
      visibility: (list[string]) Optional visibility for the product bundle.
    """
    pb_name = product_bundle_name if product_bundle_name != None else name
    config_label = name + ".assembly_config"
    assembled_label = name + ".assembled"

    # Matches GN ffx_e2e_product_bundle(), which boots //boards/arm64 rather
    # than qemu-arm64 on arm64.
    board_config = {
        "arm64": "//boards:arm64",
        "riscv64": "//boards:riscv64",
        "x64": "//boards:x64",
    }.get(target_cpu)
    if not board_config:
        # Unsupported target_cpu: define an incompatible stub so wildcard
        # builds skip this bundle and its consumers.
        native.filegroup(
            name = name,
            testonly = True,
            target_compatible_with = ["@platforms//:incompatible"],
            visibility = visibility,
        )
        return
    default_virtual_device = {
        "arm64": "//build/bazel/assembly/virtual_devices:arm64-emu-recommended",
        "riscv64": "//build/bazel/assembly/virtual_devices:riscv64-emu-recommended",
    }.get(target_cpu, "//build/bazel/assembly/virtual_devices:x64-emu-recommended")
    virtual_devices = {
        "arm64": [
            "//build/bazel/assembly/virtual_devices:arm64-emu-recommended",
            "//build/bazel/assembly/virtual_devices:arm64-emu-min",
        ],
        "riscv64": [
            "//build/bazel/assembly/virtual_devices:riscv64-emu-recommended",
            "//build/bazel/assembly/virtual_devices:riscv64-emu-min",
        ],
    }.get(target_cpu, [
        "//build/bazel/assembly/virtual_devices:x64-emu-recommended",
        "//build/bazel/assembly/virtual_devices:x64-emu-min",
    ])

    all_base_packages = list(base_packages)
    if target_cpu != "riscv64":
        all_base_packages.append("//src/developer/debug/debug_agent")

    sdk_base_packages = []
    for i, pkg in enumerate(all_base_packages):
        pkg_wrapper = "%s.pkg_%d" % (name, i)
        package_from_fuchsia_platform(
            name = pkg_wrapper,
            package = pkg,
            testonly = True,
            target_compatible_with = _SDK_TARGET_COMPATIBLE_WITH,
            visibility = ["//visibility:private"],
        )
        sdk_base_packages.append(":" + pkg_wrapper)

    fuchsia_product_configuration(
        name = config_label,
        testonly = True,
        base_packages = sdk_base_packages,
        product_config_json = product_configuration,
        target_compatible_with = _SDK_TARGET_COMPATIBLE_WITH,
        visibility = ["//visibility:private"],
    )

    fuchsia_product(
        name = assembled_label,
        testonly = True,
        board_config = board_config,
        platform_artifacts = "//build/bazel/assembly/assembly_input_bundles:platform",
        product_config = ":" + config_label,
        target_compatible_with = _SDK_TARGET_COMPATIBLE_WITH,
        visibility = ["//visibility:private"],
    )

    fuchsia_product_bundle(
        name = name,
        testonly = True,
        default_virtual_device = default_virtual_device,
        # Emulator-only host e2e test bundle; never flashed to physical storage.
        generate_size_report = False,
        main = ":" + assembled_label,
        product_bundle_name = pb_name,
        target_compatible_with = _SDK_TARGET_COMPATIBLE_WITH,
        virtual_devices = virtual_devices,
        visibility = visibility,
    )
