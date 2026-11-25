# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `fidl_banjo_library()`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

visibility("private")

def _banjo_cc_headers_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(env, CcInfo in target, "Expected CcInfo provider on Banjo C/C++ target.")
    header_short_paths = [
        h.short_path
        for h in target[CcInfo].compilation_context.direct_public_headers
    ]
    for suffix in ctx.attr.expected_header_suffixes:
        matched = any([p.endswith(suffix) for p in header_short_paths])
        asserts.true(
            env,
            matched,
            "Expected direct public header ending with '%s', got %s" % (suffix, header_short_paths),
        )

    return analysistest.end(env)

banjo_cc_headers_test = analysistest.make(
    _banjo_cc_headers_test_impl,
    doc = "Checks that a Banjo C/C++ library target exposes the expected generated headers.",
    attrs = {
        "expected_header_suffixes": attr.string_list(
            doc = "Expected path suffixes of direct public headers in `CcInfo`.",
            mandatory = True,
        ),
    },
)
