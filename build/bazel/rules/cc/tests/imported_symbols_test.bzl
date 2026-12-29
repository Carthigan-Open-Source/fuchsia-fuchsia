# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `extract_imported_symbols()` and `verify_imported_symbols()`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")

visibility("private")

def _extract_imported_symbols_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    default_files = [f.basename for f in target[DefaultInfo].files.to_list()]
    asserts.equals(
        env,
        [ctx.attr.expected_output_basename],
        default_files,
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

extract_imported_symbols_test = analysistest.make(
    _extract_imported_symbols_test_impl,
    doc = "Verifies `DefaultInfo.files` of an `extract_imported_symbols()` target.",
    attrs = {
        "expected_output_basename": attr.string(
            doc = "Expected output symbols list basename.",
            mandatory = True,
        ),
    },
)

def _verify_imported_symbols_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    default_files = [f.basename for f in target[DefaultInfo].files.to_list()]
    validation_files = [f.basename for f in target[OutputGroupInfo]._validation.to_list()]
    asserts.equals(env, [ctx.attr.expected_stamp_basename], default_files)
    asserts.equals(env, [ctx.attr.expected_stamp_basename], validation_files)

    verify_actions = [a for a in target.actions if a.mnemonic == "VerifyImportedSymbols"]
    asserts.equals(env, 1, len(verify_actions))
    has_warn = "--warn" in verify_actions[0].argv
    asserts.equals(env, ctx.attr.expected_warn, has_warn)

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

verify_imported_symbols_test = analysistest.make(
    _verify_imported_symbols_test_impl,
    doc = "Verifies outputs, `_validation`, and `--warn` flag of a `verify_imported_symbols()` target.",
    attrs = {
        "expected_stamp_basename": attr.string(
            doc = "Expected verification stamp basename.",
            mandatory = True,
        ),
        "expected_warn": attr.bool(
            doc = "Whether `--warn` is expected in `VerifyImportedSymbols` argv.",
            mandatory = True,
        ),
    },
)
