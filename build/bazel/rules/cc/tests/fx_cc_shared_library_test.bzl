# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `fx_cc_shared_library()` and `fx_cc_shared_library_no_import()`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_info.bzl", "CcSharedLibraryInfo")

visibility("private")

_ShlibLinkActionsInfo = provider(
    doc = "Captures `CppLink` action arguments and input basenames for a shared library.",
    fields = [
        "link_argvs",
        "link_input_basenames",
    ],
)

def _shlib_link_actions_aspect_impl(target, ctx):
    if hasattr(ctx.rule.attr, "shared_library") and ctx.rule.attr.shared_library != None:
        return [ctx.rule.attr.shared_library[_ShlibLinkActionsInfo]]
    link_actions = [a for a in target.actions if a.mnemonic == "CppLink"]
    return [
        _ShlibLinkActionsInfo(
            link_argvs = [a.argv for a in link_actions],
            link_input_basenames = [
                f.basename
                for a in link_actions
                for f in a.inputs.to_list()
            ],
        ),
    ]

_shlib_link_actions_aspect = aspect(
    implementation = _shlib_link_actions_aspect_impl,
    attr_aspects = ["shared_library"],
)

def _fx_cc_shared_library_link_actions_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    info = target[_ShlibLinkActionsInfo]

    asserts.true(
        env,
        len(info.link_argvs) > 0,
        "Expected at least one `CppLink` action on shared library target.",
    )
    all_args = [arg for argv in info.link_argvs for arg in argv]
    for expected_flag in ctx.attr.expected_link_flags:
        asserts.true(
            env,
            expected_flag in all_args,
            "Expected link flag `%s` in CppLink argv: %s" % (expected_flag, all_args),
        )
    for unexpected_flag in ctx.attr.unexpected_link_flags:
        asserts.false(
            env,
            unexpected_flag in all_args,
            "Did not expect link flag `%s` in CppLink argv: %s" % (unexpected_flag, all_args),
        )
    for expected_flag in ctx.attr.expected_link_flag_substrings:
        asserts.true(
            env,
            any([expected_flag in arg for arg in all_args]),
            "Expected link flag containing `%s` in CppLink argv: %s" % (expected_flag, all_args),
        )
    for expected_input in ctx.attr.expected_linker_input_basenames:
        asserts.true(
            env,
            expected_input in info.link_input_basenames,
            "Expected linker input `%s` in CppLink inputs: %s" % (expected_input, info.link_input_basenames),
        )

    if env.failures:
        # Call fail explicitly so it fails on `bazel build`, which is needed to
        # execute these tests as build-time tests in our GN/Bazel setup today.
        fail("\n".join(env.failures))
    return analysistest.end(env)

fx_cc_shared_library_link_actions_test = analysistest.make(
    _fx_cc_shared_library_link_actions_test_impl,
    doc = "Verifies linker flags and `additional_linker_inputs` on the `CppLink` action of an `fx_cc_shared_library()` or `fx_cc_shared_library_no_import()` target.",
    attrs = {
        "expected_link_flags": attr.string_list(
            doc = "Exact flags that must appear in `CppLink` argv.",
            default = [],
        ),
        "expected_link_flag_substrings": attr.string_list(
            doc = "Substrings that must appear in at least one `CppLink` argv element.",
            default = [],
        ),
        "expected_linker_input_basenames": attr.string_list(
            doc = "Input file basenames that must appear in `CppLink` action inputs.",
            default = [],
        ),
        "unexpected_link_flags": attr.string_list(
            doc = "Exact flags that must not appear in `CppLink` argv.",
            default = [],
        ),
    },
    extra_target_under_test_aspects = [_shlib_link_actions_aspect],
)

def _fx_cc_shared_library_no_import_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    default_files = [f.basename for f in target[DefaultInfo].files.to_list()]
    asserts.equals(
        env,
        ctx.attr.expected_default_files,
        default_files,
    )
    asserts.true(
        env,
        CcSharedLibraryInfo in target,
        "Expected `CcSharedLibraryInfo` on `fx_cc_shared_library_no_import()` target.",
    )
    asserts.false(
        env,
        CcInfo in target,
        "Did not expect `CcInfo` on `fx_cc_shared_library_no_import()` target.",
    )

    return analysistest.end(env)

fx_cc_shared_library_no_import_info_test = analysistest.make(
    _fx_cc_shared_library_no_import_info_test_impl,
    doc = "Verifies `DefaultInfo`, `CcSharedLibraryInfo`, and absence of `CcInfo` on an `fx_cc_shared_library_no_import()` target.",
    attrs = {
        "expected_default_files": attr.string_list(
            doc = "Expected `DefaultInfo.files` basenames.",
            mandatory = True,
        ),
    },
)
