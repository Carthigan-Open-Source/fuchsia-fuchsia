# Copyright 2022 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# buildifier: disable=module-docstring
load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_fuchsia//fuchsia/private/assembly:providers.bzl", "FuchsiaBoardInputBundleInfo")
load("//test_utils:json_validator.bzl", "CREATE_VALIDATION_SCRIPT_ATTRS", "create_validation_script_provider")

def _fuchsia_board_input_bundle_test_impl(ctx):
    board_input_bundle = ctx.attr.board_input_bundle[FuchsiaBoardInputBundleInfo]
    golden_file = ctx.file.golden_file

    if len(ctx.files.board_input_bundle) == 1:
        # This is a newly constructed board input bundle with the only file
        # being the directory.
        board_input_bundle_dir = ctx.files.board_input_bundle[0]
    else:
        # This is a prebuilt board input bundle.
        board_input_bundle_dir = board_input_bundle.directory

    return [
        create_validation_script_provider(
            ctx,
            board_input_bundle_dir,
            golden_file,
            relative_path = "board_input_bundle.json",
            runfiles = ctx.runfiles(files = ctx.files.board_input_bundle),
        ),
    ]

fuchsia_board_input_bundle_test = rule(
    doc = """Validate the generated board input bundle.""",
    test = True,
    implementation = _fuchsia_board_input_bundle_test_impl,
    attrs = {
        "board_input_bundle": attr.label(
            doc = "Built board input bundle.",
            providers = [FuchsiaBoardInputBundleInfo],
            mandatory = True,
        ),
        "golden_file": attr.label(
            doc = "Golden file to match against",
            allow_single_file = True,
            mandatory = True,
        ),
    } | CREATE_VALIDATION_SCRIPT_ATTRS,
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
        "board_input_bundle.json" in argv,
        "Expected missing filename in action argv: %s" % argv,
    )
    asserts.true(
        env,
        str(target.label) in argv,
        "Expected target label in action argv: %s" % argv,
    )

    default_files = [f.basename for f in target[DefaultInfo].files.to_list()]
    validation_files = [f.basename for f in target[OutputGroupInfo]._validation.to_list()]
    expected_error = target.label.name + "_missing_board_input_bundle.json.error"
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

    return analysistest.end(env)

prebuilt_board_input_bundle_missing_files_test = analysistest.make(
    _missing_files_build_error_test_impl,
    doc = "Checks that missing prebuilt BIB files defer failure to a build action.",
)
