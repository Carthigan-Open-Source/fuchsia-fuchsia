# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Internal rule backing `fx_bootfs_test()`."""

load("@fuchsia_rules_common//:utils.bzl", "stub_executable")
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
    "FuchsiaUnstrippedBinariesInfo",
)
load(
    "//build/bazel/debug_symbols:aspects.bzl",
    "DebugSymbolManifestInfo",
    "collect_debug_symbols_manifest_aspect",
)
load(
    "//build/bazel/rules:current_platform_info.bzl",
    "CURRENT_PLATFORM_INFO_ATTRS",
    "get_current_platform_info",
)
load(
    ":fx_test.bzl",
    "FuchsiaTestInfo",
    "TEST_ENVIRONMENT_ATTRS",
    "collect_test_environments",
)

visibility("private")

def _fx_bootfs_test_impl(ctx):
    if not ctx.attr.testonly:
        fail("`fx_bootfs_test()` targets are always testonly.")

    packaged = ctx.attr.packaged_binary
    current_platform = get_current_platform_info(ctx)
    unstripped_binaries = packaged[DebugSymbolManifestInfo].unstripped_binaries

    return [
        # Include `unstripped_binaries` in `DefaultInfo.files` so that building
        # an `fx_bootfs_test()` target downloads the unstripped ELF binaries
        # under `--remote_download_outputs=toplevel`.
        DefaultInfo(
            files = unstripped_binaries,
            executable = stub_executable(ctx),
        ),
        FuchsiaTestInfo(
            test_label = ctx.label,
            os = current_platform.os,
            cpu = current_platform.cpu,
            environments = collect_test_environments(ctx),
            build_only = ctx.attr.build_only,
            unstripped_binaries = unstripped_binaries,
            bootfs_test = struct(
                test_path = ctx.attr.test_path,
            ),
        ),
        packaged[FuchsiaDebugSymbolInfo],
        # Lets `fx_bootfs_files_package(resources = [...])` package this
        # target directly. Its resource-collection aspect traverses
        # `packaged_binary` to find the binary and its runtime libraries.
        packaged[FuchsiaUnstrippedBinariesInfo],
    ]

# LINT.IfChange(fx_bootfs_test_rule_kind)
fx_bootfs_test = rule(
    # LINT.ThenChange(//build/bazel/scripts/bazel_tests_utils.py:test_rule_kinds)
    doc = """Internal rule backing `fx_bootfs_test()`.""",
    implementation = _fx_bootfs_test_impl,
    test = True,
    attrs = {
        "packaged_binary": attr.label(
            doc = "The `fx_packaged_binary()` target for the BootFS test binary.",
            providers = [
                FuchsiaDebugSymbolInfo,
                FuchsiaUnstrippedBinariesInfo,
            ],
            aspects = [collect_debug_symbols_manifest_aspect],
            mandatory = True,
        ),
        "test_path": attr.string(
            doc = "Device path of the test binary in BootFS (e.g. `/boot/test/<name>`).",
            mandatory = True,
        ),
    } | TEST_ENVIRONMENT_ATTRS | CURRENT_PLATFORM_INFO_ATTRS,
)
