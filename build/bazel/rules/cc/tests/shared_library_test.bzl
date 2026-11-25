# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for the rules and macros in shared_library.bzl."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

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
