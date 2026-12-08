# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for host_test_data_product_bundle and emulator_go_test."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_rules_common//assembly:providers.bzl", "FuchsiaProductBundleInfo")
load("//build/bazel/rules/host_tests:host_test_data.bzl", "FuchsiaHostTestDataInfo")

visibility("private")

def _fake_product_bundle_impl(ctx):
    pb_dir = ctx.actions.declare_directory(ctx.label.name + "_pb")
    ctx.actions.run_shell(
        outputs = [pb_dir],
        command = "mkdir -p \"$1\"",
        arguments = [pb_dir.path],
    )
    return [
        FuchsiaProductBundleInfo(
            is_remote = False,
            product_bundle = pb_dir,
            product_bundle_name = "fake",
            product_version = "0",
            repository = "fuchsia.com",
            build_id_dirs = depset(),
        ),
    ]

fake_product_bundle = rule(
    implementation = _fake_product_bundle_impl,
    provides = [FuchsiaProductBundleInfo],
    doc = "Minimal local product bundle rule requiring Fuchsia target constraints.",
)

def _host_test_data_pb_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # DefaultInfo.files must stay empty so host_test_impl doesn't double-stage
    # the directory into both *.runfiles/ and runtime_dir/<dest>.
    asserts.equals(
        env,
        [],
        target[DefaultInfo].files.to_list(),
        "host_test_data_product_bundle should not emit DefaultInfo.files",
    )

    test_data = target[FuchsiaHostTestDataInfo]
    asserts.equals(env, 1, len(test_data.files))
    expected_dest = ctx.attr.expected_dest
    asserts.true(
        env,
        expected_dest in test_data.files,
        "Expected %s in FuchsiaHostTestDataInfo.files, got %s" % (expected_dest, test_data.files),
    )
    asserts.true(env, test_data.files[expected_dest].is_directory)

    return analysistest.end(env)

host_test_data_product_bundle_test = analysistest.make(
    _host_test_data_pb_test_impl,
    attrs = {
        "expected_dest": attr.string(mandatory = True),
    },
)

def _emulator_go_test_attrs_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    actions = [
        a
        for a in analysistest.target_actions(env)
        if a.argv and [arg for arg in a.argv if "--test-arg=" in arg]
    ]
    asserts.equals(env, 1, len(actions), "Expected host test wrapper action on %s" % target.label)
    argv = actions[0].argv
    asserts.true(
        env,
        "--test-arg=--emulator.pb-path" in argv,
        "Expected --test-arg=--emulator.pb-path in wrapper argv: %s" % argv,
    )
    asserts.true(
        env,
        ("--test-arg=" + ctx.attr.expected_pb_dest) in argv,
        "Expected --test-arg=%s in wrapper argv: %s" % (ctx.attr.expected_pb_dest, argv),
    )
    test_args = [arg.removeprefix("--test-arg=") for arg in argv if arg.startswith("--test-arg=")]
    flag_index = test_args.index("--emulator.test-data-dir") if "--emulator.test-data-dir" in test_args else -1
    asserts.true(
        env,
        flag_index >= 0 and test_args[flag_index + 1:flag_index + 2] == ["test_data"],
        "Expected --emulator.test-data-dir test_data in test args: %s" % test_args,
    )
    asserts.false(
        env,
        bool([arg for arg in argv if arg.startswith("--data-runfile=") and "_pb" in arg]),
        "Product bundle directory should not be passed via --data-runfile: %s" % argv,
    )

    return analysistest.end(env)

emulator_go_test_wrapper_test = analysistest.make(
    _emulator_go_test_attrs_test_impl,
    attrs = {
        "expected_pb_dest": attr.string(mandatory = True),
    },
)
