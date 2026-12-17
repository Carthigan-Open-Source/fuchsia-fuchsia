# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `host_test_data_files()` staging paths and validation errors."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("//build/bazel/rules/host_tests:host_test_data.bzl", "FuchsiaHostTestDataInfo")

visibility("private")

def _host_test_data_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    info = target[FuchsiaHostTestDataInfo]

    actual_paths = sorted(info.files.keys())
    expected_paths = sorted(ctx.attr.expected_paths)
    asserts.equals(env, expected_paths, actual_paths)

    # Fail analysis directly so both `bazel build` and `bazel test` catch assertion failures.
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

host_test_data_info_test = analysistest.make(
    _host_test_data_info_test_impl,
    doc = "Verifies the exact staged destination paths recorded in `FuchsiaHostTestDataInfo.files`.",
    attrs = {
        "expected_paths": attr.string_list(
            doc = "Expected destination paths relative to the host test runtime directory.",
            mandatory = True,
        ),
    },
)
