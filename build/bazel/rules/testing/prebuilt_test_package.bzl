# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining a prebuilt Fuchsia test package."""

load("//build/bazel/rules/packages:prebuilt_package.bzl", "prebuilt_package")
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")

visibility(["//..."])

def _prebuilt_test_package_impl(
        name,
        visibility,
        archive,
        package_name,
        test_components,
        testonly,
        tags,
        target_compatible_with,
        **kwargs):
    if testonly != None and not testonly:
        fail("`prebuilt_test_package()` targets are always testonly.")
    if package_name == name:
        fail(
            "The specified `package_name` (`%s`) matches the default. " % package_name +
            "`package_name` only needs to be specified when overriding the default.",
        )

    resolved_package_name = package_name or name
    if target_compatible_with == None:
        target_compatible_with = ["@platforms//os:fuchsia"]
    tags = tags or []

    package_target_name = name + "_package"
    prebuilt_package(
        name = package_target_name,
        archive = archive,
        package_name = resolved_package_name,
        test_components = test_components,
        testonly = True,
        tags = tags + ["manual"],
        target_compatible_with = target_compatible_with,
    )

    fx_test(
        name = name,
        package = ":" + package_target_name,
        testonly = True,
        visibility = visibility,
        tags = tags,
        target_compatible_with = target_compatible_with,
        **kwargs
    )

prebuilt_test_package = macro(
    doc = """Defines a prebuilt Fuchsia test package and exposes it to Fuchsia test runners.

    Unpacks `archive` via `prebuilt_package(name = name + "_package", ...)` and
    wraps it in `fx_test(name = name, ...)` so it is discovered by `fx test` and
    infra builders.

    Defaults `target_compatible_with` to `["@platforms//os:fuchsia"]` unless
    explicitly overridden.

    Example usage:
    ```bazel
    prebuilt_test_package(
        name = "base_unittests",
        archive = select({
            "//build/bazel/platforms:is_fuchsia_arm64": "//build/prebuilt/third_party/web_engine_tests_latest:base_unittests_arm64",
            "//build/bazel/platforms:is_fuchsia_x64": "//build/prebuilt/third_party/web_engine_tests_latest:base_unittests_x64",
        }),
        test_components = ["base_unittests.cm"],
        max_log_severity = "ERROR",
    )
    ```
    """,
    implementation = _prebuilt_test_package_impl,
    inherit_attrs = fx_test,
    attrs = {
        "archive": attr.label(
            doc = "The prebuilt Fuchsia package archive (typically a .far file).",
            allow_single_file = True,
            mandatory = True,
        ),
        "package_name": attr.string(
            doc = """Optional name of the Fuchsia package.

            Must match the name in `archive` (does not rename it). Defaults to
            `name`. Only set this when it differs from `name`.
            """,
            # Otherwise an unset value reaches the impl as an always-truthy
            # select(), and the `name` fallback never applies.
            configurable = False,
        ),
        "test_components": attr.string_list(
            doc = "Test component manifest paths in this package (e.g. `meta/foo.cm` or `foo.cm`).",
            mandatory = True,
            allow_empty = False,
        ),
        # Set internally by the macro.
        "package": None,
    },
)
