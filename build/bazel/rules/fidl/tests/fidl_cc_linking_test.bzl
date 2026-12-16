# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests verifying lazy archive linking semantics for C++ FIDL bindings."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

visibility("private")

def _fidl_cc_linking_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    owned_libs = []
    for linker_input in target[CcInfo].linking_context.linker_inputs.to_list():
        if linker_input.owner == target.label:
            owned_libs.extend(linker_input.libraries)

    if ctx.attr.expect_archive:
        asserts.true(
            env,
            len(owned_libs) > 0,
            "Expected %s to produce at least one static archive library." % target.label,
        )
        for lib in owned_libs:
            asserts.false(
                env,
                lib.alwayslink,
                "Expected %s to link lazily (alwayslink = False), not eagerly." % target.label,
            )
            asserts.true(
                env,
                lib.static_library != None or lib.pic_static_library != None,
                "Expected %s to provide a static archive." % target.label,
            )
    else:
        asserts.equals(
            env,
            0,
            len(owned_libs),
            "Expected header-only target %s to produce no libraries." % target.label,
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

fidl_cc_linking_test = analysistest.make(
    _fidl_cc_linking_test_impl,
    doc = "Checks that a C++ FIDL bindings target produces a lazy static archive (alwayslink = False) or, when header-only, no archive.",
    attrs = {
        "expect_archive": attr.bool(
            doc = "Whether the target is expected to produce a lazy static archive.",
            mandatory = True,
        ),
    },
)
