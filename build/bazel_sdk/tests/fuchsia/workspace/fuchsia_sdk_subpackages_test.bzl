# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests that @fuchsia_sdk exposes arch/ and obj/ as standalone subpackages."""

load("@bazel_skylib//lib:unittest.bzl", "asserts", "unittest")
load("@fuchsia_sdk//:generated_constants.bzl", sdk_constants = "constants")

_TO_BAZEL_CPU_MAP = {
    "x64": "x86_64",
    "arm64": "aarch64",
}

def _fuchsia_sdk_subpackages_test_impl(ctx):
    env = unittest.begin(ctx)

    asserts.equals(env, "arch", ctx.file.arch_build.owner.package)
    asserts.true(env, ctx.file.arch_build.short_path.endswith("/arch/BUILD.bazel"))

    asserts.equals(env, "obj", ctx.file.obj_build.owner.package)
    asserts.true(env, ctx.file.obj_build.short_path.endswith("/obj/BUILD.bazel"))

    for hdrs_target in ctx.attr.sysroot_headers:
        hdrs_files = hdrs_target[DefaultInfo].files.to_list()
        asserts.true(env, len(hdrs_files) > 0)
        for f in hdrs_files:
            asserts.equals(env, "arch", f.owner.package)

    for libs_target in ctx.attr.sysroot_libs:
        libs_files = libs_target[DefaultInfo].files.to_list()
        asserts.true(env, len(libs_files) > 0)
        for f in libs_files:
            asserts.equals(env, "arch", f.owner.package)

    return unittest.end(env)

_fuchsia_sdk_subpackages_test = unittest.make(
    _fuchsia_sdk_subpackages_test_impl,
    attrs = {
        "arch_build": attr.label(
            mandatory = True,
            allow_single_file = True,
        ),
        "obj_build": attr.label(
            mandatory = True,
            allow_single_file = True,
        ),
        "sysroot_headers": attr.label_list(mandatory = True),
        "sysroot_libs": attr.label_list(mandatory = True),
    },
)

def fuchsia_sdk_subpackages_test_suite(name, visibility = None):
    """Defines a test suite verifying @fuchsia_sdk//arch and @fuchsia_sdk//obj subpackages.

    Args:
        name: Name of the test suite target.
        visibility: Visibility of the test suite target.
    """
    bazel_cpus = [_TO_BAZEL_CPU_MAP.get(cpu, cpu) for cpu in sdk_constants.target_cpus]

    _fuchsia_sdk_subpackages_test(
        name = name + "_subpackages_test",
        arch_build = "@fuchsia_sdk//arch:BUILD.bazel",
        obj_build = "@fuchsia_sdk//obj:BUILD.bazel",
        sysroot_headers = [
            "@fuchsia_sdk//arch:fuchsia-sysroot-headers-" + cpu
            for cpu in bazel_cpus
        ],
        sysroot_libs = [
            "@fuchsia_sdk//arch:fuchsia-sysroot-libraries-" + cpu
            for cpu in bazel_cpus
        ],
        visibility = ["//visibility:private"],
    )

    native.test_suite(
        name = name,
        tests = [
            ":" + name + "_subpackages_test",
        ],
        visibility = visibility,
    )
