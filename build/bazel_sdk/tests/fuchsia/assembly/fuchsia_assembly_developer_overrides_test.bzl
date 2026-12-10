# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for assembly developer overrides rules."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@rules_fuchsia//fuchsia/private/assembly:providers.bzl",
    "FuchsiaAssemblyDeveloperOverridesInfo",
)

def _missing_files_build_error_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    actions = [
        a
        for a in analysistest.target_actions(env)
        if a.mnemonic == "CheckAssemblyInputFiles"
    ]
    asserts.equals(env, 1, len(actions), "Expected one CheckAssemblyInputFiles action")
    argv = " ".join(actions[0].argv)
    asserts.true(env, "exit 1" in argv, "Expected non-zero exit in action command: %s" % argv)
    asserts.true(
        env,
        "product_assembly_overrides.json" in argv,
        "Expected missing filename in action argv: %s" % argv,
    )
    asserts.true(
        env,
        str(target.label) in argv,
        "Expected target label in action argv: %s" % argv,
    )

    expected_error = target.label.name + "_missing_product_assembly_overrides.json.error"
    default_files = [f.basename for f in target[DefaultInfo].files.to_list()]
    validation_files = [f.basename for f in target[OutputGroupInfo]._validation.to_list()]
    overrides_info = target[FuchsiaAssemblyDeveloperOverridesInfo]
    provider_inputs = [f.basename for f in overrides_info.inputs]

    asserts.equals(env, expected_error, overrides_info.manifest.basename)
    asserts.true(
        env,
        expected_error in default_files,
        "Expected %s in DefaultInfo.files, got %s" % (expected_error, default_files),
    )
    asserts.true(
        env,
        expected_error in validation_files,
        "Expected %s in OutputGroupInfo._validation, got %s" % (expected_error, validation_files),
    )
    asserts.true(
        env,
        expected_error in provider_inputs,
        "Expected %s in FuchsiaAssemblyDeveloperOverridesInfo.inputs, got %s" % (expected_error, provider_inputs),
    )

    return analysistest.end(env)

prebuilt_assembly_developer_overrides_missing_files_test = analysistest.make(
    _missing_files_build_error_test_impl,
    doc = "Checks that missing prebuilt developer overrides defer failure to a build action.",
)
