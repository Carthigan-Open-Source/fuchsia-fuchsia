# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule for prebuilt packages for platform testing."""

load(
    "@fuchsia_rules_common//components:providers.bzl",
    "FuchsiaComponentInfo",
    "FuchsiaPackagedComponentInfo",
)
load("@fuchsia_rules_common//packages:prebuilt_package.bzl", "unpack_prebuilt_package_common_impl")

def _normalize_test_component_dest(cm_str):
    if not cm_str.endswith(".cm"):
        fail("Test component '{}' must end with '.cm'.".format(cm_str))
    if cm_str.startswith("meta/"):
        return cm_str
    if "/" in cm_str:
        fail("Test component '{}' must be a bare '.cm' filename or start with 'meta/'.".format(cm_str))
    return "meta/" + cm_str

def _component_basename(dest):
    return dest.rpartition("/")[-1].removesuffix(".cm")

def _prebuilt_package_impl(ctx):
    if ctx.attr.test_components and not ctx.attr.testonly:
        fail("`prebuilt_package()` targets with `test_components` must set `testonly = True`.")

    packaged_components = [
        FuchsiaPackagedComponentInfo(
            dest = dest,
            component_info = FuchsiaComponentInfo(
                name = _component_basename(dest),
                is_test = True,
                is_driver = False,
                test_realm = None,
            ),
        )
        for dest in [_normalize_test_component_dest(tc) for tc in ctx.attr.test_components]
    ]

    return unpack_prebuilt_package_common_impl(
        ctx,
        package_tool = ctx.executable._package_tool,
        packaged_components = packaged_components,
        package_name = ctx.attr.package_name or (ctx.label.name if ctx.attr.test_components else None),
    )

prebuilt_package = rule(
    doc = "Unpacks a prebuilt Fuchsia package archive (.far).",
    implementation = _prebuilt_package_impl,
    attrs = {
        "archive": attr.label(
            doc = "The fuchsia archive (typically a .far file).",
            allow_single_file = True,
            mandatory = True,
        ),
        "package_name": attr.string(
            doc = "Optional name of the Fuchsia package. Must match the name in the archive (does not rename it). Defaults to target name when `test_components` is set.",
        ),
        "test_components": attr.string_list(
            doc = "Test component manifest paths in this package (e.g. `meta/foo.cm` or `foo.cm`).",
        ),
        "_package_tool": attr.label(
            default = "//src/sys/pkg/bin/package-tool",
            executable = True,
            cfg = "exec",
        ),
        "_rebase_package_manifest": attr.label(
            default = "@fuchsia_rules_common//packages:rebase_package_manifest",
            executable = True,
            cfg = "exec",
        ),
    },
)
