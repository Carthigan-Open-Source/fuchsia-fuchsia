# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Symbolic macro for packaging a C/C++ Linux executable for use in Starnix."""

load("//build/bazel/rules/cc:fx_cc_binary.bzl", "fx_cc_binary")
load("//src/starnix/containers:linux_resource.bzl", "linux_resource")

visibility([
    "//src/developer/debug/e2e_tests/inferiors/...",
    "//src/starnix/...",
    "//vendor/google/...",
])

# Starnix Linux C/C++ binaries are not supported on riscv64, because the Bazel
# Starnix Clang toolchain has no linux-riscv64 C++ runtime libraries.
_NOT_RISCV64 = select({
    "@platforms//cpu:riscv64": ["@platforms//:incompatible"],
    "//conditions:default": [],
})

def _starnix_linux_executable_impl(
        name,
        visibility,
        output_name,
        testonly,
        tags,
        target_compatible_with,
        **kwargs):
    tags = tags or []

    bin_name = name + "_bin"
    fx_cc_binary(
        name = bin_name,
        # TODO(https://fxbug.dev/297293167): Enable ASan instrumentation for
        # Linux binaries in Starnix.
        disable_instrumentation = True,
        testonly = testonly,
        tags = tags + ["manual"],
        # Only built by `linux_resource()`, for the Starnix Linux platform
        # matching the current Fuchsia target CPU.
        target_compatible_with = [Label("//build/bazel/platforms:linux_flavor_starnix")],
        **kwargs
    )

    linux_resource(
        name = name,
        src = ":" + bin_name,
        dest = "data/tests/" + (output_name or name),
        testonly = testonly,
        visibility = visibility,
        tags = tags,
        target_compatible_with = (
            target_compatible_with if target_compatible_with != None else []
        ) + _NOT_RISCV64,
    )

starnix_linux_executable = macro(
    doc = """Builds a C/C++ Linux executable and packages it for use in Starnix.

    Defines `<name>_bin`, an `fx_cc_binary()` built for the Starnix Linux
    platform with the same CPU as the current Fuchsia target
    (`//build/bazel/platforms:linux_starnix_<cpu>`), and `<name>`, a
    `linux_resource()` that installs it in Fuchsia packages at
    `data/tests/<output_name>` to be compatible with typical Starnix container
    mount layouts. Add `<name>` to the `deps` of a Fuchsia component to include
    the executable in its package.

    Accepts the same attributes as `fx_cc_binary()`, except that the executable
    is never instrumented (as with `disable_instrumentation = True`) and is
    never a shared library. Use `disable_build_flags` to remove default
    `build_flags()`, like `remove_configs` in GN. `testonly` and `tags` apply to
    both targets, while `visibility` and `target_compatible_with` only apply to
    `<name>`. `<name>` is always incompatible with riscv64, because the Bazel
    Starnix Clang toolchain has no linux-riscv64 C++ runtime libraries.

    Bazel counterpart of `starnix_linux_executable()` in
    //src/starnix/build/starnix_linux_executable.gni.
    """,
    implementation = _starnix_linux_executable_impl,
    inherit_attrs = fx_cc_binary,
    attrs = {
        "output_name": attr.string(
            doc = "Filename of the executable under `data/tests/` in Fuchsia packages. Defaults to `name`.",
            default = "",
            configurable = False,
        ),
        # Starnix Linux executables are never instrumented, as in GN.
        "disable_instrumentation": None,
        # GN `starnix_linux_executable()` always produces an executable, never
        # a shared library.
        "linkshared": None,
        # Superseded by `output_name`.
        "gn_output_name": None,
    },
)
