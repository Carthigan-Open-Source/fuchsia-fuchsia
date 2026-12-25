# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for `@rules_fuchsia//fuchsia/private/licenses:common.bzl` and validation license isolation."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_fuchsia//fuchsia/private/licenses:common.bzl", "to_package_str")

visibility("private")

def _to_package_str_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    expected = "@%s//%s" % (target.label.workspace_name, target.label.package)
    asserts.equals(env, expected, to_package_str(target))
    asserts.equals(env, expected, to_package_str(target.label))
    return analysistest.end(env)

to_package_str_test = analysistest.make(_to_package_str_test_impl)

def _validation_fixture_impl(ctx):
    stamp = ctx.actions.declare_file(ctx.label.name + ".stamp")
    ctx.actions.write(stamp, content = "ok\n")
    return [DefaultInfo(files = depset([stamp]))]

validation_fixture = rule(
    doc = "Validation fixture referencing an optional non-executable input for license-isolation tests.",
    implementation = _validation_fixture_impl,
    attrs = {
        "non_exec_input": attr.label(
            doc = "Optional non-executable input (such as a schema or golden file).",
            allow_single_file = True,
        ),
    },
)
