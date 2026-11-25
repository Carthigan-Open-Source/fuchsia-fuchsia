# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `host_test()` timeout allowlist and skip exit code attributes."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("//build/bazel/rules/host_tests:host_test.bzl", "FuchsiaHostTestInfo")

visibility(["//build/bazel/rules/host_tests/tests/timeout_allowlist/..."])

def _host_test_attrs_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    info = target[FuchsiaHostTestInfo]

    asserts.equals(env, ctx.attr.expected_timeout_secs, info.timeout_secs)
    asserts.equals(env, ctx.attr.expected_skipped_test_exit_code, info.skipped_test_exit_code)

    # Fail analysis directly so both `bazel build` and `bazel test` catch assertion failures.
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

host_test_attrs_test = analysistest.make(
    _host_test_attrs_test_impl,
    doc = "Verifies `timeout_secs` and `skipped_test_exit_code` on `FuchsiaHostTestInfo`.",
    attrs = {
        "expected_timeout_secs": attr.int(
            doc = "Expected `FuchsiaHostTestInfo.timeout_secs` value.",
            default = 0,
        ),
        "expected_skipped_test_exit_code": attr.int(
            doc = "Expected `FuchsiaHostTestInfo.skipped_test_exit_code` value.",
            default = 0,
        ),
    },
)
