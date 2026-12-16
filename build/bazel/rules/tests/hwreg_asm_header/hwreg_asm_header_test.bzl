# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for hwreg_asm_header()."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

visibility("private")

def _hwreg_asm_header_analysis_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        CcInfo in target,
        "hwreg_asm_header must provide CcInfo",
    )

    cc_info = target[CcInfo]
    compilation_context = cc_info.compilation_context
    direct_headers = [h.short_path for h in compilation_context.direct_headers]
    expected_suffix = "/" + ctx.attr.expected_header
    asserts.true(
        env,
        any([p.endswith(expected_suffix) for p in direct_headers]),
        "Expected generated header ending with %r in direct_headers, got %r" % (
            expected_suffix,
            direct_headers,
        ),
    )

    includes = compilation_context.includes.to_list()
    expected_inc_suffix = "/_virtual_includes/" + ctx.attr.expected_target_name
    asserts.true(
        env,
        any([inc.endswith(expected_inc_suffix) for inc in includes]),
        "Expected virtual include dir ending with %r in includes, got %r" % (
            expected_inc_suffix,
            includes,
        ),
    )

    defines = compilation_context.defines.to_list()
    asserts.equals(
        env,
        [],
        defines,
        "Generator tool defines must not propagate to header consumers",
    )

    default_files = [f.short_path for f in target[DefaultInfo].files.to_list()]
    asserts.false(
        env,
        any([p.endswith(".tool") for p in default_files]),
        "Primary target must not expose .tool binary in DefaultInfo.files: %r" % default_files,
    )

    return analysistest.end(env)

hwreg_asm_header_analysis_test = analysistest.make(
    _hwreg_asm_header_analysis_test_impl,
    attrs = {
        "expected_header": attr.string(
            doc = "Expected generated header path suffix relative to the package.",
            mandatory = True,
        ),
        "expected_target_name": attr.string(
            doc = "Expected primary target name used in the `_virtual_includes` path.",
            mandatory = True,
        ),
    },
)
