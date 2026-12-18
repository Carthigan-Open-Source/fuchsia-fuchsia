# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for romfs_image()."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)

visibility("private")

_NOT_RISCV64 = select({
    "@platforms//cpu:riscv64": ["@platforms//:incompatible"],
    "//conditions:default": [],
})

def _outputs_and_validation_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    default_files = target[DefaultInfo].files.to_list()
    asserts.equals(env, [ctx.attr.expected_output], [f.basename for f in default_files])

    asserts.true(env, OutputGroupInfo in target)
    asserts.true(env, hasattr(target[OutputGroupInfo], "_validation"))
    validation_files = target[OutputGroupInfo]._validation.to_list()
    asserts.equals(
        env,
        [ctx.attr.expected_output + ".verify"],
        [f.basename for f in validation_files],
    )

    strip_actions = [a for a in target.actions if a.mnemonic == "StripHostBinary"]
    stripped_outputs = [f for a in strip_actions for f in a.outputs.to_list()]
    asserts.equals(
        env,
        sorted(ctx.attr.expected_stripped_srcs),
        sorted([f.basename for f in stripped_outputs]),
    )
    for f in stripped_outputs:
        asserts.true(
            env,
            "/stripped/" in f.path,
            "Expected stripped output under /stripped/, got {}".format(f.path),
        )
        asserts.false(
            env,
            f.basename.endswith("_stripped"),
            "Expected stripped output to preserve basename, got {}".format(f.basename),
        )

    mkromfs_actions = [a for a in target.actions if a.mnemonic == "MkRomfs"]
    asserts.equals(env, 1, len(mkromfs_actions))
    if mkromfs_actions:
        action = mkromfs_actions[0]
        asserts.equals(env, [default_files[0]], action.outputs.to_list())
        asserts.true(env, len(action.argv) >= 2)
        asserts.equals(env, default_files[0].path, action.argv[1])
        arg_basenames = sorted([arg.split("/")[-1] for arg in action.argv[2:]])
        asserts.equals(env, sorted(ctx.attr.expected_srcs), arg_basenames)
        for basename in arg_basenames:
            asserts.false(
                env,
                basename.endswith("_stripped"),
                "Expected preserved basename, got {}".format(basename),
            )
        input_paths = {f.path: True for f in action.inputs.to_list()}
        for f in stripped_outputs:
            asserts.true(
                env,
                f.path in input_paths,
                "Expected stripped output {} in MkRomfs inputs".format(f.path),
            )
        input_basenames = {f.basename: True for f in action.inputs.to_list()}
        for expected in ctx.attr.expected_srcs:
            asserts.true(
                env,
                expected in input_basenames,
                "Expected input {} in {}".format(expected, sorted(input_basenames.keys())),
            )

    romfsck_actions = [a for a in target.actions if a.mnemonic == "Romfsck"]
    asserts.equals(env, 1, len(romfsck_actions))
    if romfsck_actions:
        asserts.equals(env, [validation_files[0]], romfsck_actions[0].outputs.to_list())

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_outputs_and_validation_test = analysistest.make(
    _outputs_and_validation_test_impl,
    attrs = {
        "expected_output": attr.string(mandatory = True),
        "expected_srcs": attr.string_list(mandatory = True),
        "expected_stripped_srcs": attr.string_list(default = []),
    },
)

def _resource_consumer_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    asserts.true(env, FuchsiaPackageResourcesInfo in target)
    resources = target[FuchsiaPackageResourcesInfo].resources
    asserts.equals(env, 1, len(resources))
    if resources:
        asserts.equals(env, ctx.attr.expected_dest, resources[0].dest)
        asserts.equals(env, ctx.attr.expected_src_basename, resources[0].src.basename)
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_resource_consumer_test = analysistest.make(
    _resource_consumer_test_impl,
    attrs = {
        "expected_dest": attr.string(mandatory = True),
        "expected_src_basename": attr.string(mandatory = True),
    },
)

def _romfs_image_test_suite_impl(
        name,
        visibility,
        static_target,
        linux_target,
        resource_target,
        **kwargs):
    static_test_name = name + "_static_outputs_test"
    _outputs_and_validation_test(
        name = static_test_name,
        expected_output = "test.img",
        expected_srcs = ["foo"],
        target_under_test = static_target,
    )

    linux_test_name = name + "_linux_outputs_test"
    _outputs_and_validation_test(
        name = linux_test_name,
        expected_output = "syscall_test_deps.romfs",
        expected_srcs = [
            "cpp_helper",
            "foo",
            "rust_renamed",
        ],
        expected_stripped_srcs = [
            "cpp_helper",
            "rust_renamed",
        ],
        target_under_test = linux_target,
        target_compatible_with = _NOT_RISCV64,
    )

    resource_test_name = name + "_resource_consumer_test"
    _resource_consumer_test(
        name = resource_test_name,
        expected_dest = "data/syscall_test_deps.romfs",
        expected_src_basename = "syscall_test_deps.romfs",
        target_under_test = resource_target,
        target_compatible_with = _NOT_RISCV64,
    )

    native.test_suite(
        name = name,
        tests = [
            ":" + linux_test_name,
            ":" + resource_test_name,
            ":" + static_test_name,
        ],
        visibility = visibility,
        **kwargs
    )

romfs_image_test_suite = macro(
    doc = "Defines analysis tests for romfs_image().",
    implementation = _romfs_image_test_suite_impl,
    inherit_attrs = native.test_suite,
    attrs = {
        "static_target": attr.label(
            doc = "A static-only romfs_image() target to verify.",
            mandatory = True,
            configurable = False,
        ),
        "linux_target": attr.label(
            doc = "A romfs_image() target with C++ and Rust linux_srcs to verify.",
            mandatory = True,
            configurable = False,
        ),
        "resource_target": attr.label(
            doc = "A resource() target wrapping linux_target to verify.",
            mandatory = True,
            configurable = False,
        ),
        "tests": None,
    },
)
