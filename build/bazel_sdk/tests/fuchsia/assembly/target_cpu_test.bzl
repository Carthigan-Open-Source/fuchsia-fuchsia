# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for @rules_fuchsia//fuchsia/constraints:target_cpu_*."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")

_FUCHSIA_X64_PLATFORM = str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_x64"))
_FUCHSIA_ARM64_PLATFORM = str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_arm64"))
_FUCHSIA_RISCV64_PLATFORM = str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_riscv64"))

_LINUX_X64_PLATFORM = str(Label("//fuchsia/assembly:synthetic_linux_x64_platform"))
_LINUX_ARM64_PLATFORM = str(Label("//fuchsia/assembly:synthetic_linux_arm64_platform"))
_MACOS_ARM64_PLATFORM = str(Label("//fuchsia/assembly:synthetic_macos_arm64_platform"))
_MACOS_X64_PLATFORM = str(Label("//fuchsia/assembly:synthetic_macos_x64_platform"))
_WINDOWS_X64_PLATFORM = str(Label("//fuchsia/assembly:synthetic_windows_x64_platform"))
_OSLESS_X64_PLATFORM = str(Label("//fuchsia/assembly:synthetic_osless_x64_platform"))

# Non-skipping probe rule for directly asserting target_cpu_* resolution
# without relying on Bazel target skipping.
_TargetCpuProbeInfo = provider(
    doc = "Resolved CPU architecture from target_cpu_* select() probe.",
    fields = ["resolved_cpu"],
)

def _target_cpu_probe_impl(ctx):
    return [_TargetCpuProbeInfo(resolved_cpu = ctx.attr.resolved_cpu)]

target_cpu_probe = rule(
    implementation = _target_cpu_probe_impl,
    attrs = {
        "resolved_cpu": attr.string(mandatory = True),
    },
)

def _target_cpu_probe_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    asserts.equals(
        env,
        ctx.attr.expected_cpu,
        target[_TargetCpuProbeInfo].resolved_cpu,
    )
    return analysistest.end(env)

_PROBE_ATTRS = {
    "expected_cpu": attr.string(mandatory = True),
}

_target_cpu_probe_linux_k8_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic Linux x86_64 host with default --cpu=k8.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _LINUX_X64_PLATFORM,
        "//command_line_option:cpu": "k8",
    },
)

_target_cpu_probe_linux_arm64_with_cpu_x64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic Linux arm64 host with contrasting --cpu=x86_64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _LINUX_ARM64_PLATFORM,
        "//command_line_option:cpu": "x86_64",
    },
)

_target_cpu_probe_linux_x64_with_cpu_arm64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic Linux x86_64 host with --cpu=aarch64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _LINUX_X64_PLATFORM,
        "//command_line_option:cpu": "aarch64",
    },
)

_target_cpu_probe_linux_x64_with_cpu_riscv64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic Linux x86_64 host with --cpu=riscv64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _LINUX_X64_PLATFORM,
        "//command_line_option:cpu": "riscv64",
    },
)

_target_cpu_probe_linux_unsupported_cpu_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic Linux x86_64 host with unsupported --cpu=arm.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _LINUX_X64_PLATFORM,
        "//command_line_option:cpu": "arm",
    },
)

_target_cpu_probe_macos_darwin_arm64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic macOS arm64 host with --cpu=darwin_arm64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _MACOS_ARM64_PLATFORM,
        "//command_line_option:cpu": "darwin_arm64",
    },
)

_target_cpu_probe_macos_darwin_x64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic macOS x86_64 host with --cpu=darwin_x86_64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _MACOS_X64_PLATFORM,
        "//command_line_option:cpu": "darwin_x86_64",
    },
)

_target_cpu_probe_macos_darwin_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic macOS x86_64 host with --cpu=darwin.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _MACOS_X64_PLATFORM,
        "//command_line_option:cpu": "darwin",
    },
)

_target_cpu_probe_macos_arm64_with_cpu_darwin_x64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic macOS arm64 host with contrasting --cpu=darwin_x86_64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _MACOS_ARM64_PLATFORM,
        "//command_line_option:cpu": "darwin_x86_64",
    },
)

_target_cpu_probe_macos_x64_with_cpu_aarch64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic macOS x86_64 host with contrasting --cpu=aarch64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _MACOS_X64_PLATFORM,
        "//command_line_option:cpu": "aarch64",
    },
)

_target_cpu_probe_macos_arm64_with_cpu_x64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic macOS arm64 host with contrasting --cpu=x86_64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _MACOS_ARM64_PLATFORM,
        "//command_line_option:cpu": "x86_64",
    },
)

_target_cpu_probe_macos_arm64_with_cpu_riscv64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic macOS arm64 host with contrasting --cpu=riscv64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _MACOS_ARM64_PLATFORM,
        "//command_line_option:cpu": "riscv64",
    },
)

_target_cpu_probe_macos_unsupported_cpu_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic macOS arm64 host with unsupported --cpu=arm.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _MACOS_ARM64_PLATFORM,
        "//command_line_option:cpu": "arm",
    },
)

_target_cpu_probe_fuchsia_arm64_overrides_cpu_x64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* when --platforms=fuchsia_arm64 overrides conflicting --cpu=x86_64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _FUCHSIA_ARM64_PLATFORM,
        "//command_line_option:cpu": "x86_64",
    },
)

_target_cpu_probe_fuchsia_x64_overrides_cpu_arm64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* when --platforms=fuchsia_x64 overrides conflicting --cpu=aarch64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _FUCHSIA_X64_PLATFORM,
        "//command_line_option:cpu": "aarch64",
    },
)

_target_cpu_probe_fuchsia_riscv64_overrides_cpu_x64_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* when --platforms=fuchsia_riscv64 overrides conflicting --cpu=x86_64.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _FUCHSIA_RISCV64_PLATFORM,
        "//command_line_option:cpu": "x86_64",
    },
)

_target_cpu_probe_fuchsia_arm64_overrides_cpu_k8_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* when --platforms=fuchsia_arm64 overrides conflicting --cpu=k8.",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _FUCHSIA_ARM64_PLATFORM,
        "//command_line_option:cpu": "k8",
    },
)

_target_cpu_probe_windows_unsupported_os_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under synthetic Windows x86_64 platform with --cpu=k8 (unsupported OS).",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _WINDOWS_X64_PLATFORM,
        "//command_line_option:cpu": "k8",
    },
)

_target_cpu_probe_osless_platform_test = analysistest.make(
    _target_cpu_probe_test_impl,
    doc = "Probes target_cpu_* under an OS-less platform with --cpu=k8 (hits //conditions:default).",
    attrs = _PROBE_ATTRS,
    config_settings = {
        "//command_line_option:platforms": _OSLESS_X64_PLATFORM,
        "//command_line_option:cpu": "k8",
    },
)

_PROBE_CASES = [
    ("target_cpu_probe_linux_k8_test", _target_cpu_probe_linux_k8_test, "x64"),
    ("target_cpu_probe_linux_arm64_with_cpu_x64_test", _target_cpu_probe_linux_arm64_with_cpu_x64_test, "x64"),
    ("target_cpu_probe_linux_x64_with_cpu_arm64_test", _target_cpu_probe_linux_x64_with_cpu_arm64_test, "arm64"),
    ("target_cpu_probe_linux_x64_with_cpu_riscv64_test", _target_cpu_probe_linux_x64_with_cpu_riscv64_test, "riscv64"),
    ("target_cpu_probe_linux_unsupported_cpu_test", _target_cpu_probe_linux_unsupported_cpu_test, "incompatible"),
    ("target_cpu_probe_macos_darwin_arm64_test", _target_cpu_probe_macos_darwin_arm64_test, "arm64"),
    ("target_cpu_probe_macos_darwin_x64_test", _target_cpu_probe_macos_darwin_x64_test, "x64"),
    ("target_cpu_probe_macos_darwin_test", _target_cpu_probe_macos_darwin_test, "x64"),
    ("target_cpu_probe_macos_arm64_with_cpu_darwin_x64_test", _target_cpu_probe_macos_arm64_with_cpu_darwin_x64_test, "x64"),
    ("target_cpu_probe_macos_x64_with_cpu_aarch64_test", _target_cpu_probe_macos_x64_with_cpu_aarch64_test, "arm64"),
    ("target_cpu_probe_macos_arm64_with_cpu_x64_test", _target_cpu_probe_macos_arm64_with_cpu_x64_test, "x64"),
    ("target_cpu_probe_macos_arm64_with_cpu_riscv64_test", _target_cpu_probe_macos_arm64_with_cpu_riscv64_test, "riscv64"),
    ("target_cpu_probe_macos_unsupported_cpu_test", _target_cpu_probe_macos_unsupported_cpu_test, "incompatible"),
    ("target_cpu_probe_fuchsia_arm64_overrides_cpu_x64_test", _target_cpu_probe_fuchsia_arm64_overrides_cpu_x64_test, "arm64"),
    ("target_cpu_probe_fuchsia_x64_overrides_cpu_arm64_test", _target_cpu_probe_fuchsia_x64_overrides_cpu_arm64_test, "x64"),
    ("target_cpu_probe_fuchsia_riscv64_overrides_cpu_x64_test", _target_cpu_probe_fuchsia_riscv64_overrides_cpu_x64_test, "riscv64"),
    ("target_cpu_probe_fuchsia_arm64_overrides_cpu_k8_test", _target_cpu_probe_fuchsia_arm64_overrides_cpu_k8_test, "arm64"),
    ("target_cpu_probe_windows_unsupported_os_test", _target_cpu_probe_windows_unsupported_os_test, "incompatible"),
    ("target_cpu_probe_osless_platform_test", _target_cpu_probe_osless_platform_test, "incompatible"),
]

def target_cpu_tests(name = "target_cpu_tests"):
    """Defines probe-only synthetic platforms, probe target, and non-skipping target_cpu_* tests.

    Args:
        name: Name of the generated test_suite target.
    """
    for plat_name, constraints in [
        ("synthetic_macos_arm64_platform", ["@platforms//os:macos", "@platforms//cpu:arm64"]),
        ("synthetic_macos_x64_platform", ["@platforms//os:macos", "@platforms//cpu:x86_64"]),
        ("synthetic_windows_x64_platform", ["@platforms//os:windows", "@platforms//cpu:x86_64"]),
        ("synthetic_osless_x64_platform", ["@platforms//cpu:x86_64"]),
    ]:
        native.platform(
            name = plat_name,
            constraint_values = constraints,
            visibility = ["//visibility:private"],
        )

    target_cpu_probe(
        name = "target_cpu_probe_target",
        resolved_cpu = select({
            "@rules_fuchsia//fuchsia/constraints:target_cpu_x64": "x64",
            "@rules_fuchsia//fuchsia/constraints:target_cpu_arm64": "arm64",
            "@rules_fuchsia//fuchsia/constraints:target_cpu_riscv64": "riscv64",
            "//conditions:default": "incompatible",
        }),
        tags = ["manual"],
    )

    test_names = []
    for test_name, test_rule, expected_cpu in _PROBE_CASES:
        test_rule(
            name = test_name,
            expected_cpu = expected_cpu,
            target_under_test = ":target_cpu_probe_target",
        )
        test_names.append(":" + test_name)

    native.test_suite(
        name = name,
        tests = test_names,
        visibility = ["//visibility:public"],
    )
