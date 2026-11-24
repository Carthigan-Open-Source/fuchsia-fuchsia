# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `//build/bazel/rules/icu:*`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaUnstrippedBinariesInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

visibility("private")

def _icu_header_content_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    asserts.true(env, CcInfo in target)
    comp_ctx = target[CcInfo].compilation_context
    hdr_names = [h.basename for h in comp_ctx.direct_public_headers]
    asserts.true(
        env,
        ctx.attr.expected_header_basename in hdr_names,
        "Expected %r in direct_public_headers %r" % (ctx.attr.expected_header_basename, hdr_names),
    )
    defines = comp_ctx.defines.to_list()
    asserts.true(
        env,
        ctx.attr.expected_variant_define in defines,
        "Expected %r in defines %r" % (ctx.attr.expected_variant_define, defines),
    )
    return analysistest.end(env)

icu_header_content_test = analysistest.make(
    _icu_header_content_test_impl,
    doc = "Checks `CcInfo` headers and `FUCHSIA_ICU_VARIANT` defines of `third_party_icu_headers()`.",
    attrs = {
        "expected_header_basename": attr.string(
            doc = "Expected generated `.h` basename.",
            mandatory = True,
        ),
        "expected_variant_define": attr.string(
            doc = "Expected `FUCHSIA_ICU_VARIANT=<N>` define.",
            mandatory = True,
        ),
    },
)

def _icu_packaged_binary_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    asserts.true(env, FuchsiaUnstrippedBinariesInfo in target)
    binaries = target[FuchsiaUnstrippedBinariesInfo].binaries
    asserts.true(env, len(binaries) >= 1)
    asserts.equals(env, ctx.attr.expected_primary_dest, binaries[0].dest)
    dests = [b.dest for b in binaries]
    for shlib_dest in ctx.attr.expected_shared_lib_dests:
        asserts.true(
            env,
            shlib_dest in dests,
            "Expected %r in packaged binary dests %r" % (shlib_dest, dests),
        )
    return analysistest.end(env)

icu_packaged_binary_info_test = analysistest.make(
    _icu_packaged_binary_info_test_impl,
    doc = "Checks `FuchsiaUnstrippedBinariesInfo` on ICU binary and renamed-binary targets.",
    attrs = {
        "expected_primary_dest": attr.string(
            doc = "Expected `dest` of the primary packaged binary.",
            mandatory = True,
        ),
        "expected_shared_lib_dests": attr.string_list(
            doc = "Expected shared library `dest` paths included with the binary.",
            default = [],
        ),
    },
)

def _icu_resource_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    asserts.true(env, FuchsiaPackageResourcesInfo in target)
    resources = target[FuchsiaPackageResourcesInfo].resources
    dests = sorted([r.dest for r in resources])
    asserts.equals(env, sorted(ctx.attr.expected_dests), dests)
    if ctx.attr.expected_src_substring:
        for r in resources:
            asserts.true(
                env,
                ctx.attr.expected_src_substring in r.src.path,
                "Expected %r in resource src path %r" % (ctx.attr.expected_src_substring, r.src.path),
            )
    return analysistest.end(env)

icu_resource_info_test = analysistest.make(
    _icu_resource_info_test_impl,
    doc = "Checks `FuchsiaPackageResourcesInfo` on `icu_resource()` and `icu_group()` targets.",
    attrs = {
        "expected_dests": attr.string_list(
            doc = "Expected package destination paths.",
            mandatory = True,
        ),
        "expected_src_substring": attr.string(
            doc = "Optional substring expected in every resource source file path.",
            default = "",
        ),
    },
)

def _icu_group_providers_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    asserts.equals(env, ctx.attr.expect_cc_info, CcInfo in target)
    asserts.equals(
        env,
        ctx.attr.expect_resources_info,
        FuchsiaPackageResourcesInfo in target,
    )
    return analysistest.end(env)

icu_group_providers_test = analysistest.make(
    _icu_group_providers_test_impl,
    doc = "Checks conditional `CcInfo` and `FuchsiaPackageResourcesInfo` forwarding on `icu_group()`.",
    attrs = {
        "expect_cc_info": attr.bool(
            doc = "Whether `CcInfo` should be provided.",
            mandatory = True,
        ),
        "expect_resources_info": attr.bool(
            doc = "Whether `FuchsiaPackageResourcesInfo` should be provided.",
            mandatory = True,
        ),
    },
)
