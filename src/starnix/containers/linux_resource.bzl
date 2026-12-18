# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule for packaging a Linux binary as a Fuchsia package resource."""

load("@fuchsia_build_info//:args.bzl", "target_cpu")
load("@fuchsia_rules_common//:utils.bzl", "make_resource_struct")
load("@fuchsia_rules_common//build_flags:variant_defs.bzl", "INSTRUMENTED_TAG_FEATURES")
load(
    "@fuchsia_rules_common//debug_symbols:debug_symbols.bzl",
    "STRIP_RESOURCES_ATTRS",
    "strip_resources",
)
load(
    "@fuchsia_rules_common//packages:resources.bzl",
    "package_resources_providers",
)

visibility([
    "//build/bazel/toolchains/tests",
    "//src/connectivity/network/tests/benchmarks/socket-loopback/...",
    "//src/developer/debug/e2e_tests/inferiors/...",
    "//src/starnix/...",
    "//src/tests/microbenchmarks/...",
    "//src/virtualization/buildtools",
    "//vendor/google/...",
])

# The CPUs that have a //build/bazel/platforms:linux_starnix_${cpu} platform
# for a Fuchsia target CPU, using Fuchsia CPU names.
_LINUX_CPUS = ("x64", "arm64", "riscv64")

_FEATURES = "//command_line_option:features"

# Coverage/profile .bazelrc configs pass Fuchsia linker flags (such as
# -Clink-arg=-lzircon) via extra_rustc_flags, so reset it across the
# transition.
_EXTRA_RUSTC_FLAGS = "@rules_rust//rust/settings:extra_rustc_flags"

# The C++ toolchain features that build a target with instrumentation, such as
# sanitizers. As in GN, which never builds Starnix Linux binaries in variant
# toolchains, linux_resource builds its sources with these disabled: nothing
# provides an instrumentation runtime for these binaries. They can't be
# removed from @fuchsia_rules_common//build_flags:enabled_features instead,
# because the linux_starnix platforms set it (from the host build
# configuration) after the transition.
_INSTRUMENTATION_FEATURES = list(INSTRUMENTED_TAG_FEATURES) + ["instrumented"]

def _linux_settings(cpu, settings):
    disabled = ["-" + f for f in _INSTRUMENTATION_FEATURES]
    return {
        "//command_line_option:platforms": ["@//build/bazel/platforms:linux_starnix_" + cpu],
        _FEATURES: [
            f
            for f in settings[_FEATURES]
            if f not in _INSTRUMENTATION_FEATURES and f not in disabled
        ] + disabled,
        _EXTRA_RUSTC_FLAGS: [],
    }

def _target_linux_transition_impl(settings, _attr):
    current_platforms = settings["//command_line_option:platforms"]
    if len(current_platforms) == 1:
        platform = str(current_platforms[0])
        for cpu in _LINUX_CPUS:
            if platform.endswith("_" + cpu):
                return _linux_settings(cpu, settings)
    if target_cpu in _LINUX_CPUS:
        return _linux_settings(target_cpu, settings)
    return {
        "//command_line_option:platforms": current_platforms,
        _FEATURES: settings[_FEATURES],
        _EXTRA_RUSTC_FLAGS: settings[_EXTRA_RUSTC_FLAGS],
    }

target_linux_transition = transition(
    implementation = _target_linux_transition_impl,
    inputs = ["//command_line_option:platforms", _FEATURES, _EXTRA_RUSTC_FLAGS],
    outputs = ["//command_line_option:platforms", _FEATURES, _EXTRA_RUSTC_FLAGS],
)

def _linux_resource_impl(ctx):
    if len(ctx.attr.dest) == 0:
        fail("dest must not be an empty string")

    resources = [make_resource_struct(
        src = ctx.files.src[0],
        dest = ctx.attr.dest,
    )]

    stripped_resources, debug_symbol_info = strip_resources(ctx, resources)
    return package_resources_providers(ctx, stripped_resources) + [debug_symbol_info]

linux_resource = rule(
    doc = """Declares a Linux binary resource to be included in a Fuchsia package.

    `src` is built for the Starnix Linux platform with the same CPU as the
    current Fuchsia target (//build/bazel/platforms:linux_starnix_${cpu}).""",
    implementation = _linux_resource_impl,
    toolchains = ["@bazel_tools//tools/cpp:toolchain_type"],
    attrs = {
        "src": attr.label(
            doc = "The Linux target to include in the package.",
            mandatory = True,
            allow_single_file = True,
            cfg = target_linux_transition,
        ),
        "dest": attr.string(
            doc = "The path where this will be installed in the package.",
            mandatory = True,
        ),
    } | STRIP_RESOURCES_ATTRS,
)
