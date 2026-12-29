# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `fx_cc_library(include_prefix = ...)`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

visibility("private")

_FEATURES_FLAG = "//command_line_option:features"

def _include_prefix_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    compilation_context = target[CcInfo].compilation_context
    package = target.label.package

    headers = [h.short_path for h in compilation_context.headers.to_list()]
    include_dirs = [
        d.split("/bin/", 1)[1]
        for d in compilation_context.includes.to_list()
        if "/bin/" in d
    ]
    expected_dir = "{}/{}".format(package, ctx.attr.expected_include_dir)

    asserts.equals(
        env,
        [expected_dir],
        include_dirs,
        "Unexpected include directories exported by {}".format(target.label),
    )
    for exposed_path in ctx.attr.expected_exposed_paths:
        path = "{}/{}".format(expected_dir, exposed_path)
        asserts.true(env, path in headers, "Expected {} in {}".format(path, headers))

    # Compile actions need the original headers as inputs either way.
    original = package + "/include/checked_in.h"
    asserts.true(env, original in headers, "Expected {} in {}".format(original, headers))

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_INCLUDE_PREFIX_ATTRS = {
    "expected_exposed_paths": attr.string_list(
        doc = "Expected header paths relative to `expected_include_dir`.",
        mandatory = True,
    ),
    "expected_include_dir": attr.string(
        doc = "Expected package-relative include directory.",
        mandatory = True,
    ),
}

include_prefix_coverage_test = analysistest.make(
    _include_prefix_test_impl,
    doc = "Checks the headers exposed by `fx_cc_library(include_prefix = ...)` in coverage builds.",
    attrs = _INCLUDE_PREFIX_ATTRS,
    config_settings = {_FEATURES_FLAG: ["coverage", "-coverage-cts"]},
)

include_prefix_coverage_cts_test = analysistest.make(
    _include_prefix_test_impl,
    doc = "Checks the headers exposed by `fx_cc_library(include_prefix = ...)` in CTS coverage builds.",
    attrs = _INCLUDE_PREFIX_ATTRS,
    config_settings = {_FEATURES_FLAG: ["-coverage", "coverage-cts"]},
)

include_prefix_no_coverage_test = analysistest.make(
    _include_prefix_test_impl,
    doc = "Checks the headers exposed by `fx_cc_library(include_prefix = ...)` without coverage.",
    attrs = _INCLUDE_PREFIX_ATTRS,
    config_settings = {_FEATURES_FLAG: ["-coverage", "-coverage-cts"]},
)

def _forwarding_headers_actions_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    package = target.label.package

    actions = {
        action.outputs.to_list()[0].basename: action
        for action in analysistest.target_actions(env)
    }

    asserts.equals(
        env,
        '#include "{}/include/checked_in.h"\n'.format(package),
        actions["checked_in.h"].content,
        "A checked-in header should be included by its checkout path",
    )
    asserts.equals(
        env,
        "Symlink",
        actions["generated.h"].mnemonic,
        "A generated header should be symlinked",
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

forwarding_headers_actions_test = analysistest.make(
    _forwarding_headers_actions_test_impl,
    doc = "Checks how `forwarding_headers()` exposes checked-in and generated headers.",
)
