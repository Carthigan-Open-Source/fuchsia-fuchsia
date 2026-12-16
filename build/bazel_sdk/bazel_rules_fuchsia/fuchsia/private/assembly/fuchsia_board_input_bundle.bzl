# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rules for defining assembly board input bundle."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load(
    "@fuchsia_rules_common//assembly:board_input_bundle.bzl",
    "BOARD_INPUT_BUNDLE_COMMON_ATTRS",
    "board_input_bundle_common_impl",
    _INCLUDE_IN = "INCLUDE_IN",
)
load("@fuchsia_rules_common//assembly:providers.bzl", "FuchsiaBoardInputBundleInfo")
load("//fuchsia/constraints:target_compatibility.bzl", "COMPATIBILITY")
load("//fuchsia/private:fuchsia_toolchains.bzl", "FUCHSIA_TOOLCHAIN_DEFINITION", "get_fuchsia_sdk_toolchain")
load(":utils.bzl", "find_dir_containing")

INCLUDE_IN = _INCLUDE_IN

def _fuchsia_board_input_bundle_impl(ctx):
    sdk = get_fuchsia_sdk_toolchain(ctx)
    return board_input_bundle_common_impl(
        ctx,
        assembly_config_binary = sdk.assembly_config,
        repo_name = ctx.attr._release_repository_flag[BuildSettingInfo].value,
    )

fuchsia_board_input_bundle = rule(
    doc = """Generates a board input bundle.""",
    implementation = _fuchsia_board_input_bundle_impl,
    provides = [FuchsiaBoardInputBundleInfo],
    toolchains = [FUCHSIA_TOOLCHAIN_DEFINITION],
    attrs = BOARD_INPUT_BUNDLE_COMMON_ATTRS | {
        "_release_repository_flag": attr.label(
            doc = "String flag used to set the name of the release repository.",
            default = "@rules_fuchsia//fuchsia/flags:fuchsia_release_repository",
        ),
    } | COMPATIBILITY.HOST_ATTRS,
)

def _fuchsia_prebuilt_board_input_bundle_impl(ctx):
    directory, error_outputs = find_dir_containing(ctx, ctx.files.files, "board_input_bundle.json")
    return [
        OutputGroupInfo(_validation = depset(error_outputs)),
        DefaultInfo(files = depset(ctx.files.files + error_outputs)),
        FuchsiaBoardInputBundleInfo(
            directory = directory,
            build_id_dirs = [],
        ),
    ]

fuchsia_prebuilt_board_input_bundle = rule(
    doc = """Defines a Board Input Bundle based on preexisting BIB files.""",
    implementation = _fuchsia_prebuilt_board_input_bundle_impl,
    attrs = {
        "files": attr.label(
            doc = "All files belonging to the Board Input Bundles",
            allow_files = True,
            mandatory = True,
        ),
    },
)
