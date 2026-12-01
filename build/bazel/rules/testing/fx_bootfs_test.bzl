# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for Fuchsia BootFS tests."""

load("//build/bazel/rules/packages:fx_packaged_binary.bzl", "fx_packaged_binary")
load(":fx_bootfs_test_impl.bzl", _fx_bootfs_test = "fx_bootfs_test")

visibility(["//..."])

def _fx_bootfs_test_impl(
        name,
        binary,
        test_name,
        testonly,
        tags,
        visibility,
        target_compatible_with,
        **kwargs):
    if testonly != None and not testonly:
        fail("`fx_bootfs_test()` targets are always testonly.")

    resolved_test_name = test_name or name
    if "/" in resolved_test_name:
        attr_name = "test_name" if test_name else "name"
        fail("`{}` must be a binary filename without '/', got '{}'.".format(attr_name, resolved_test_name))

    if target_compatible_with == None:
        target_compatible_with = ["@platforms//os:fuchsia"]

    tags = tags or []
    packaged_binary_name = name + ".packaged_binary"
    fx_packaged_binary(
        name = packaged_binary_name,
        testonly = True,
        binary = binary,
        binary_name = resolved_test_name,
        install_root = "test/",
        tags = tags + ["manual"],
        target_compatible_with = target_compatible_with,
    )

    _fx_bootfs_test(
        name = name,
        packaged_binary = ":" + packaged_binary_name,
        test_path = "/boot/test/" + resolved_test_name,
        testonly = True,
        tags = tags,
        visibility = visibility,
        target_compatible_with = target_compatible_with,
        **kwargs
    )

fx_bootfs_test = macro(
    implementation = _fx_bootfs_test_impl,
    inherit_attrs = _fx_bootfs_test,
    doc = """Exposes a standalone BootFS test binary to BootFS packaging and infra test runners.

    This is the Bazel equivalent of GN's `bootfs_test()` template:
    - Wraps `binary` with `fx_packaged_binary(..., install_root = "test/")` so
      it (and its runtime shared libraries) can be packaged via
      `fx_bootfs_files_package(resources = [...])`.
    - Provides `FuchsiaTestInfo` so `tests.json` emits a `bootfs_test` entry with
      `path = "/boot/test/<test_name>"` and `expects_ssh = False`.

    Defining this target alone does not add the test binary to a ZBI or
    `tests.json`: the target must still be included in an
    `fx_bootfs_files_package(resources = [...])` wired into assembly for
    `/boot/test/<test_name>` to exist on device at runtime, and listed in a GN
    `bazel_test_suite()` to be registered in `tests.json` for infra builders
    (`fx test` does not support running BootFS tests; run `/boot/test/<test_name>`
    directly on device via SSH or serial instead).

    Defaults `target_compatible_with` to `["@platforms//os:fuchsia"]` unless
    explicitly overridden.

    Example usage:

    ```bazel
    fx_cc_test_binary(
        name = "my_test_bin",
        srcs = ["my_test.cc"],
    )

    fx_bootfs_test(
        name = "my-bootfs-test",
        binary = ":my_test_bin",
        test_name = "my-test",
    )
    ```
    """,
    attrs = {
        "binary": attr.label(
            doc = "The executable test binary target (e.g. `fx_cc_test_binary()` or `rustc_test()`).",
            mandatory = True,
        ),
        "test_name": attr.string(
            doc = """Optional name of the test binary installed at `/boot/test/<test_name>`.

            Defaults to `name` when omitted.
            """,
            configurable = False,
        ),
        # Hide internal implementation details computed by the macro.
        "packaged_binary": None,
        "test_path": None,
    },
)
