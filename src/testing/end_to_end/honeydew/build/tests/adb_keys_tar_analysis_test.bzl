# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `adb_keys_tar()` and `@honeydew_adb_keys`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@honeydew_adb_keys//:defs.bzl", "HAS_ADB_KEYS")

visibility("private")

def _adb_keys_tar_populated_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    outputs = target[DefaultInfo].files.to_list()
    asserts.equals(env, 1, len(outputs))
    if outputs:
        asserts.equals(env, ctx.attr.expected_out_basename, outputs[0].basename)

    actions = analysistest.target_actions(env)
    tar_actions = [a for a in actions if a.mnemonic == "HoneydewAdbKeysTar"]
    asserts.equals(env, 1, len(tar_actions))
    if tar_actions:
        argv = tar_actions[0].argv
        asserts.true(env, "--input-dir" in argv, "Missing --input-dir in action argv")
        asserts.true(env, "--output" in argv, "Missing --output in action argv")
        asserts.false(env, "--depfile" in argv, "Unexpected --depfile in Bazel action argv")

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

adb_keys_tar_populated_test = analysistest.make(
    _adb_keys_tar_populated_test_impl,
    doc = "Checks that `adb_keys_tar()` registers a tarball action when keys are present.",
    attrs = {
        "expected_out_basename": attr.string(
            doc = "Expected basename of the generated tarball.",
            mandatory = True,
        ),
    },
)

def _adb_keys_tar_empty_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.equals(env, [], target[DefaultInfo].files.to_list())
    asserts.equals(env, [], analysistest.target_actions(env))

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

adb_keys_tar_empty_test = analysistest.make(
    _adb_keys_tar_empty_test_impl,
    doc = "Checks that `adb_keys_tar()` emits no files or actions when keys are empty.",
)

def _adb_keys_tar_repo_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    outputs = target[DefaultInfo].files.to_list()
    tar_actions = [a for a in analysistest.target_actions(env) if a.mnemonic == "HoneydewAdbKeysTar"]

    if HAS_ADB_KEYS:
        asserts.equals(env, 1, len(outputs))
        asserts.equals(env, 1, len(tar_actions))
    else:
        asserts.equals(env, [], outputs)
        asserts.equals(env, [], tar_actions)

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

adb_keys_tar_repo_test = analysistest.make(
    _adb_keys_tar_repo_test_impl,
    doc = "Checks that `adb_keys_tar()` on `@honeydew_adb_keys//:keys` matches `HAS_ADB_KEYS`.",
)
