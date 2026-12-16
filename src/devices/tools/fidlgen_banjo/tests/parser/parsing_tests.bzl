# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""FIDL IR parsing validation targets for fidlgen_banjo."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules:compiled_action.bzl", "compiled_action")
load("//tools/fidl/fidlc/testdata:info.bzl", "fidl_testdata_info")

visibility("private")

# LINT.IfChange(parsing_tests)
def _fidlgen_banjo_parsing_tests_impl(name, visibility):
    test_targets = []

    for info in fidl_testdata_info:
        if "fidlgen_banjo" in info["denylist"]:
            continue

        target_name = "%s.%s" % (name, info["target_name"])
        stamp_file = target_name + ".success.stamp"

        compiled_action(
            name = target_name,
            testonly = True,
            srcs = [info["target"]],
            outs = [stamp_file],
            args = [
                "--input",
                "$(location %s)" % info["target"],
                "--stamp",
                "$(location :%s)" % stamp_file,
            ],
            target_compatible_with = HOST_OS_CONSTRAINTS,
            tool = ":parser_bin",
        )
        test_targets.append(":" + target_name)

    native.filegroup(
        name = name,
        testonly = True,
        srcs = test_targets,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = visibility,
    )

fidlgen_banjo_parsing_tests = macro(
    doc = "Defines FIDL JSON IR parsing validation targets for fidlgen_banjo.",
    implementation = _fidlgen_banjo_parsing_tests_impl,
    attrs = {},
)

# LINT.ThenChange(//src/devices/tools/fidlgen_banjo/tests/parser/BUILD.gn:parsing_tests)
