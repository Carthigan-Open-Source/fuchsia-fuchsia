# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis-time checks of the E2E infra metadata of host tests."""

load("//build/bazel/rules/host_tests:host_test_impl.bzl", "FuchsiaHostTestInfo")
load("//build/bazel/rules/testing:fx_test_environment.bzl", "FxTestEnvironmentInfo")

visibility([
    "//build/bazel/rules/host_tests/tests/environments",
    "//build/bazel/rules/host_tests/tests/python_mobly_test",
])

def _verify_host_test_info_impl(ctx):
    info = ctx.attr.test[FuchsiaHostTestInfo]
    expected_environments = [
        target[FxTestEnvironmentInfo].environment
        for target in ctx.attr.expected_environments
    ]
    actual = {
        "environments": info.environments,
        "expects_ssh": info.expects_ssh,
        "product_bundle": info.product_bundle,
        "timeout_secs": info.timeout_secs,
    }
    expected = {
        "environments": expected_environments,
        "expects_ssh": ctx.attr.expected_expects_ssh,
        "product_bundle": ctx.attr.expected_product_bundle,
        "timeout_secs": ctx.attr.expected_timeout_secs,
    }
    for field, expected_value in expected.items():
        if actual[field] != expected_value:
            fail("FuchsiaHostTestInfo.{} of {} is `{}`, expected `{}`.".format(
                field,
                ctx.attr.test.label,
                actual[field],
                expected_value,
            ))
    return []

verify_host_test_info = rule(
    doc = """Fails analysis unless a host test's FuchsiaHostTestInfo has the expected
    `environments`, `expects_ssh`, `product_bundle` and `timeout_secs`.

    It has no outputs: building it is the test.
    """,
    implementation = _verify_host_test_info_impl,
    attrs = {
        "test": attr.label(
            doc = "The host test to check.",
            mandatory = True,
            providers = [FuchsiaHostTestInfo],
        ),
        "expected_environments": attr.label_list(
            doc = "The `fx_test_environment()` targets whose environments are expected, in order.",
            providers = [FxTestEnvironmentInfo],
        ),
        "expected_expects_ssh": attr.bool(
            doc = "The expected value of `FuchsiaHostTestInfo.expects_ssh`.",
            mandatory = True,
        ),
        "expected_product_bundle": attr.string(
            doc = "The expected value of `FuchsiaHostTestInfo.product_bundle`.",
            default = "",
        ),
        "expected_timeout_secs": attr.int(
            doc = "The expected value of `FuchsiaHostTestInfo.timeout_secs`.",
            default = 0,
        ),
    },
)
