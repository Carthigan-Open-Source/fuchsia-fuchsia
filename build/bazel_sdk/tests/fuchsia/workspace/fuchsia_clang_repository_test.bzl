# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for fuchsia_clang_repository(from_workspace = ...)."""

load("@bazel_skylib//lib:unittest.bzl", "asserts", "unittest")
load(
    "@fuchsia_clang//common:toolchains/clang/providers.bzl",
    ExpectedClangInfo = "ClangInfo",
)
load(
    "@test_fuchsia_clang_from_workspace//:defs.bzl",
    "register_clang_toolchains",
)
load(
    "@test_fuchsia_clang_from_workspace//common:toolchains/clang/providers.bzl",
    ActualClangInfo = "ClangInfo",
)

def _fuchsia_clang_from_workspace_test_impl(ctx):
    env = unittest.begin(ctx)

    actual = ctx.attr.clang_info[ActualClangInfo]
    expected = ctx.attr.expected_clang_info[ExpectedClangInfo]

    asserts.equals(env, expected.short_version, actual.short_version)
    asserts.equals(env, expected.long_version, actual.long_version)
    asserts.equals(env, expected.fuchsia_host_os, actual.fuchsia_host_os)
    asserts.equals(env, expected.fuchsia_host_arch, actual.fuchsia_host_arch)
    asserts.true(env, register_clang_toolchains != None)

    return unittest.end(env)

fuchsia_clang_from_workspace_test = unittest.make(
    _fuchsia_clang_from_workspace_test_impl,
    attrs = {
        "clang_info": attr.label(
            mandatory = True,
            providers = [ActualClangInfo],
        ),
        "expected_clang_info": attr.label(
            mandatory = True,
            providers = [ExpectedClangInfo],
        ),
    },
)

# buildifier: disable=function-docstring
def fuchsia_clang_repository_test_suite(name, **kwargs):
    fuchsia_clang_from_workspace_test(
        name = "fuchsia_clang_from_workspace_test",
        clang_info = "@test_fuchsia_clang_from_workspace//:clang_info",
        expected_clang_info = "@fuchsia_clang//:clang_info",
    )

    native.test_suite(
        name = name,
        tests = [
            ":fuchsia_clang_from_workspace_test",
        ],
        **kwargs
    )
