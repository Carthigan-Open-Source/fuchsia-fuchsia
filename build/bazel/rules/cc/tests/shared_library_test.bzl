# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for the rules and macros in shared_library.bzl."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_info.bzl", "CcSharedLibraryInfo")

visibility("private")

def _end_or_fail_build(env):
    # `analysistest` normally reports failures only when the test is run, so
    # also fail analysis directly if built via `fx build`.
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

def _cc_link_stub_from_ifs_file_name_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # The stub is imported as an interface library because the test targets
    # use `system_provided = True`. Tools such as @rules_rust derive
    # `-l<name>` from this file, so it must be named `lib<name>.so`.
    basenames = [
        library.interface_library.basename
        for linker_input in target[CcInfo].linking_context.linker_inputs.to_list()
        for library in linker_input.libraries
        if library.interface_library
    ]
    asserts.equals(env, [ctx.attr.expected_stub_basename], basenames)
    return _end_or_fail_build(env)

cc_link_stub_from_ifs_file_name_test = analysistest.make(
    _cc_link_stub_from_ifs_file_name_test_impl,
    doc = "Checks the file name of the link stub of a " +
          "`cc_link_stub_from_ifs_file(system_provided = True)` target.",
    attrs = {
        "expected_stub_basename": attr.string(
            doc = "Expected basename of the link stub `.so` file.",
            mandatory = True,
        ),
    },
)

def _cc_shared_library_transitive_features_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # The transition wrapper is non-executable and should forward the
    # transitioned DefaultInfo directly without creating an outer-config symlink.
    asserts.equals(
        env,
        [],
        target.actions,
        "Expected no wrapper symlink actions on transitioned shared library.",
    )
    asserts.true(
        env,
        CcSharedLibraryInfo in target,
        "Expected CcSharedLibraryInfo on transitioned shared library.",
    )
    asserts.true(
        env,
        OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "main_shared_library_output"),
        "Expected OutputGroupInfo with main_shared_library_output on transitioned shared library.",
    )

    default_files = target[DefaultInfo].files.to_list()
    asserts.equals(env, 1, len(default_files), "Expected 1 output .so file.")
    if default_files and CcSharedLibraryInfo in target:
        asserts.true(
            env,
            default_files[0].root.path != ctx.bin_dir.path,
            "Expected DefaultInfo output in transitioned config root distinct from {}, got {}.".format(
                ctx.bin_dir.path,
                default_files[0].root.path,
            ),
        )
        shlib_libs = target[CcSharedLibraryInfo].linker_input.libraries
        asserts.equals(
            env,
            1,
            len(shlib_libs),
            "Expected 1 library entry in CcSharedLibraryInfo.linker_input.libraries.",
        )
        if shlib_libs:
            asserts.equals(
                env,
                shlib_libs[0].resolved_symlink_dynamic_library.path,
                default_files[0].path,
                "Expected DefaultInfo output to match transitioned CcSharedLibraryInfo File.",
            )
        default_runfiles = target[DefaultInfo].default_runfiles.files.to_list()
        data_runfiles = target[DefaultInfo].data_runfiles.files.to_list()
        asserts.true(
            env,
            default_files[0] in default_runfiles,
            "Expected {} in default_runfiles, got {}.".format(
                default_files[0],
                default_runfiles,
            ),
        )
        asserts.true(
            env,
            default_files[0] in data_runfiles,
            "Expected {} in data_runfiles, got {}.".format(
                default_files[0],
                data_runfiles,
            ),
        )

    return _end_or_fail_build(env)

cc_shared_library_transitive_features_test = analysistest.make(
    _cc_shared_library_transitive_features_test_impl,
    doc = "Checks that fx_cc_shared_library_only(transitive_features = ...) " +
          "forwards the transitioned File and runfiles directly and preserves providers.",
)
