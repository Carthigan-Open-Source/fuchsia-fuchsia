# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests that workflow tasks include meta/manifest.json and ffx subtools in runfiles."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_sdk//:generated_constants.bzl", sdk_constants = "constants")
load(
    "@rules_fuchsia//fuchsia:defs.bzl",
    "fuchsia_component",
    "fuchsia_package",
    "fuchsia_remote_product_bundle",
)
load("@rules_fuchsia//fuchsia:workflows.bzl", "fuchsia_task_ffx")
load("//test_utils:make_file.bzl", "make_fake_component_manifest")

def _workflow_task_runfiles_test_impl(ctx):
    env = analysistest.begin(ctx)

    target_under_test = analysistest.target_under_test(env)
    runfile_short_paths = [
        file.short_path
        for file in target_under_test[DefaultInfo].default_runfiles.files.to_list()
    ]

    for expected_suffix in ctx.attr.expected_runfile_suffixes:
        matched = False
        for path in runfile_short_paths:
            if path.endswith(expected_suffix):
                matched = True
                break
        asserts.true(
            env,
            matched,
            "Expected runfile ending with %r in %r" % (
                expected_suffix,
                runfile_short_paths,
            ),
        )

    return analysistest.end(env)

_workflow_task_runfiles_test = analysistest.make(
    _workflow_task_runfiles_test_impl,
    attrs = {
        "expected_runfile_suffixes": attr.string_list(mandatory = True),
    },
)

def _common_ffx_suffixes():
    return [
        "meta/manifest.json",
        "tools/%s/ffx" % sdk_constants.host_cpus[0],
    ]

def _subtool_suffixes(tool_name):
    host_cpu = sdk_constants.host_cpus[0]
    ffx_tools = getattr(sdk_constants, "ffx_tools", [])
    if "//tools:%s/ffx_tools/%s" % (host_cpu, tool_name) not in ffx_tools:
        return []
    base = "tools/%s/ffx_tools/%s" % (host_cpu, tool_name)
    return [base, base + ".json", base + "-meta.json"]

def _test_workflow_task_ffx_runfiles():
    make_fake_component_manifest(
        name = "fake_manifest",
        component_name = "test_comp",
        tags = ["manual"],
    )

    fuchsia_component(
        name = "comp",
        manifest = ":fake_manifest",
        tags = ["manual"],
    )

    fuchsia_package(
        name = "pkg",
        components = [":comp"],
        tags = ["manual"],
    )

    fuchsia_remote_product_bundle(
        name = "remote_pb",
        transfer_url = "gs://fuchsia-artifacts/builds/1234/product_bundles/core.x64/transfer.json",
        product_bundle_name = "core.x64",
        product_version = "33.20260911.5.1",
        tags = ["manual"],
    )

    fuchsia_task_ffx(
        name = "custom_ffx",
        arguments = ["version"],
        tags = ["manual"],
    )

    common = _common_ffx_suffixes()

    _workflow_task_runfiles_test(
        name = "register_debug_symbols_runfiles_test",
        target_under_test = ":pkg.debug_symbols",
        expected_runfile_suffixes = common + _subtool_suffixes("ffx-debug"),
    )

    _workflow_task_runfiles_test(
        name = "publish_runfiles_test",
        target_under_test = ":pkg.publish_only",
        expected_runfile_suffixes = common + _subtool_suffixes("ffx-repository"),
    )

    _workflow_task_runfiles_test(
        name = "run_component_runfiles_test",
        target_under_test = ":pkg.comp.run_only",
        expected_runfile_suffixes = common + _subtool_suffixes("ffx-component") + _subtool_suffixes("ffx-session"),
    )

    all_ffx_subtools = (
        common +
        _subtool_suffixes("ffx-assembly") +
        _subtool_suffixes("ffx-component") +
        _subtool_suffixes("ffx-debug") +
        _subtool_suffixes("ffx-driver") +
        _subtool_suffixes("ffx-emu") +
        _subtool_suffixes("ffx-package") +
        _subtool_suffixes("ffx-product") +
        _subtool_suffixes("ffx-repository") +
        _subtool_suffixes("ffx-scrutiny") +
        _subtool_suffixes("ffx-session") +
        _subtool_suffixes("ffx-test")
    )

    _workflow_task_runfiles_test(
        name = "package_delete_repo_ffx_runfiles_test",
        target_under_test = ":pkg.publish_anonymous.delete_repo",
        expected_runfile_suffixes = all_ffx_subtools,
    )

    _workflow_task_runfiles_test(
        name = "custom_ffx_task_runfiles_test",
        target_under_test = ":custom_ffx",
        expected_runfile_suffixes = all_ffx_subtools,
    )

    _workflow_task_runfiles_test(
        name = "download_runfiles_test",
        target_under_test = ":remote_pb.download",
        expected_runfile_suffixes = common + _subtool_suffixes("ffx-product"),
    )

    _workflow_task_runfiles_test(
        name = "emu_runfiles_test",
        target_under_test = ":remote_pb.emu",
        expected_runfile_suffixes = common + _subtool_suffixes("ffx-emu"),
    )

def workflow_ffx_runfiles_test_suite(name, **kwargs):
    """Defines test suite verifying workflow task ffx subtool runfiles."""
    _test_workflow_task_ffx_runfiles()

    native.test_suite(
        name = name,
        tests = [
            ":register_debug_symbols_runfiles_test",
            ":publish_runfiles_test",
            ":run_component_runfiles_test",
            ":package_delete_repo_ffx_runfiles_test",
            ":custom_ffx_task_runfiles_test",
            ":download_runfiles_test",
            ":emu_runfiles_test",
        ],
        **kwargs
    )
