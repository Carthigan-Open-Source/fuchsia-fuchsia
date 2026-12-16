# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for fuchsia_transition platform and --cpu precedence."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@rules_fuchsia//fuchsia/constraints/platforms:supported_platforms.bzl",
    "fuchsia_platforms",
)
load(
    "@rules_fuchsia//fuchsia/private:fuchsia_transition.bzl",
    "fuchsia_transition",
)

_FUCHSIA_X64_PLATFORM = str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_x64"))
_FUCHSIA_ARM64_PLATFORM = str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_arm64"))
_FUCHSIA_RISCV64_PLATFORM = str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_riscv64"))
_LINUX_X64_PLATFORM = str(Label("//fuchsia/packaging:synthetic_linux_x64_platform"))

_TransitionProbeInfo = provider(
    doc = "Captures effective CPU and platform constraints after fuchsia_transition.",
    fields = [
        "target_cpu",
        "is_fuchsia_os",
        "matched_cpu_constraint",
    ],
)

def _transition_probe_impl(ctx):
    is_fuchsia = ctx.target_platform_has_constraint(
        ctx.attr._os_fuchsia[platform_common.ConstraintValueInfo],
    )
    matched_cpu = "unknown"
    if ctx.target_platform_has_constraint(
        ctx.attr._cpu_x64[platform_common.ConstraintValueInfo],
    ):
        matched_cpu = "x86_64"
    elif ctx.target_platform_has_constraint(
        ctx.attr._cpu_arm64[platform_common.ConstraintValueInfo],
    ):
        matched_cpu = "aarch64"
    elif ctx.target_platform_has_constraint(
        ctx.attr._cpu_riscv64[platform_common.ConstraintValueInfo],
    ):
        matched_cpu = "riscv64"

    return [
        _TransitionProbeInfo(
            target_cpu = ctx.var["TARGET_CPU"],
            is_fuchsia_os = is_fuchsia,
            matched_cpu_constraint = matched_cpu,
        ),
    ]

_transition_probe = rule(
    implementation = _transition_probe_impl,
    cfg = fuchsia_transition,
    attrs = {
        "platform": attr.string(default = ""),
        "_os_fuchsia": attr.label(default = "@platforms//os:fuchsia"),
        "_cpu_x64": attr.label(default = "@platforms//cpu:x86_64"),
        "_cpu_arm64": attr.label(default = "@platforms//cpu:aarch64"),
        "_cpu_riscv64": attr.label(default = "@platforms//cpu:riscv64"),
    },
)

def _transition_test_impl(ctx):
    env = analysistest.begin(ctx)
    info = analysistest.target_under_test(env)[_TransitionProbeInfo]
    asserts.true(env, info.is_fuchsia_os, "Expected target platform OS to be Fuchsia")
    asserts.equals(env, ctx.attr.expected_cpu, info.target_cpu)
    asserts.equals(env, ctx.attr.expected_cpu, info.matched_cpu_constraint)
    return analysistest.end(env)

def _make_transition_test(platform, cpu):
    return analysistest.make(
        _transition_test_impl,
        attrs = {
            "expected_cpu": attr.string(mandatory = True),
        },
        config_settings = {
            "//command_line_option:platforms": platform,
            "//command_line_option:cpu": cpu,
        },
    )

_fuchsia_arm64_platform_with_k8_cpu_test = _make_transition_test(
    _FUCHSIA_ARM64_PLATFORM,
    "k8",
)
_fuchsia_x64_platform_with_arm64_cpu_test = _make_transition_test(
    _FUCHSIA_X64_PLATFORM,
    "aarch64",
)
_fuchsia_riscv64_platform_with_k8_cpu_test = _make_transition_test(
    _FUCHSIA_RISCV64_PLATFORM,
    "k8",
)
_linux_host_platform_with_arm64_cpu_test = _make_transition_test(
    _LINUX_X64_PLATFORM,
    "aarch64",
)
_linux_host_platform_with_k8_cpu_test = _make_transition_test(
    _LINUX_X64_PLATFORM,
    "k8",
)
_linux_host_platform_with_riscv64_cpu_test = _make_transition_test(
    _LINUX_X64_PLATFORM,
    "riscv64",
)

def fuchsia_transition_test_suite(name):
    """Defines hermetic analysistests for fuchsia_transition.

    Args:
      name: Name of the generated test_suite target.
    """
    native.platform(
        name = "synthetic_linux_x64_platform",
        constraint_values = [
            "@platforms//cpu:x86_64",
            "@platforms//os:linux",
        ],
    )

    _transition_probe(
        name = "probe_default",
        tags = ["manual"],
    )

    _transition_probe(
        name = "probe_explicit_x64_platform",
        platform = fuchsia_platforms.x64,
        tags = ["manual"],
    )

    _fuchsia_arm64_platform_with_k8_cpu_test(
        name = "test_cli_platform_arm64_overrides_host_k8_cpu",
        target_under_test = ":probe_default",
        expected_cpu = "aarch64",
    )

    _fuchsia_x64_platform_with_arm64_cpu_test(
        name = "test_cli_platform_x64_overrides_arm64_cpu",
        target_under_test = ":probe_default",
        expected_cpu = "x86_64",
    )

    _fuchsia_riscv64_platform_with_k8_cpu_test(
        name = "test_cli_platform_riscv64_overrides_host_k8_cpu",
        target_under_test = ":probe_default",
        expected_cpu = "riscv64",
    )

    _fuchsia_arm64_platform_with_k8_cpu_test(
        name = "test_attr_platform_overrides_cli_platform",
        target_under_test = ":probe_explicit_x64_platform",
        expected_cpu = "x86_64",
    )

    _linux_host_platform_with_arm64_cpu_test(
        name = "test_legacy_cpu_aarch64_fallback_on_host_platform",
        target_under_test = ":probe_default",
        expected_cpu = "aarch64",
    )

    _linux_host_platform_with_k8_cpu_test(
        name = "test_legacy_cpu_k8_fallback_on_host_platform",
        target_under_test = ":probe_default",
        expected_cpu = "x86_64",
    )

    _linux_host_platform_with_riscv64_cpu_test(
        name = "test_legacy_cpu_riscv64_fallback_on_host_platform",
        target_under_test = ":probe_default",
        expected_cpu = "riscv64",
    )

    native.test_suite(
        name = name,
        tests = [
            ":test_cli_platform_arm64_overrides_host_k8_cpu",
            ":test_cli_platform_x64_overrides_arm64_cpu",
            ":test_cli_platform_riscv64_overrides_host_k8_cpu",
            ":test_attr_platform_overrides_cli_platform",
            ":test_legacy_cpu_aarch64_fallback_on_host_platform",
            ":test_legacy_cpu_k8_fallback_on_host_platform",
            ":test_legacy_cpu_riscv64_fallback_on_host_platform",
        ],
    )
