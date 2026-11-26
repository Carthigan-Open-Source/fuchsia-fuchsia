# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Implementation of the build_flags_toolchain_instance() rule."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load(":providers.bzl", "BuildFlagsInfo", "DefaultBuildFlagsSetInfo")

#############################################################################
#############################################################################
#####
#####    build_flags_toolchain_instance()
#####
#####    This is a Bazel toolchain type to provide different lists of
#####    default build_flags() labels, for different types of targets.
#####
#####

def _build_flags_toolchain_instance_impl(ctx):
    non_lto_source = ctx.attr.rust_non_lto_optimize_source
    non_lto_target = ctx.attr.rust_non_lto_optimize_target
    if (non_lto_source == None) != (non_lto_target == None):
        fail("rust_non_lto_optimize_source and rust_non_lto_optimize_target must both be set or both omitted.")

    return [
        platform_common.ToolchainInfo(
            default_flags = DefaultBuildFlagsSetInfo(
                cxx_common_infos = [
                    target[BuildFlagsInfo]
                    for target in ctx.attr.cxx_common_build_flags
                ],
                cxx_shared_library_infos = [
                    target[BuildFlagsInfo]
                    for target in ctx.attr.cxx_shared_library_build_flags
                ],
                cxx_executable_infos = [
                    target[BuildFlagsInfo]
                    for target in ctx.attr.cxx_executable_build_flags
                ],
                rust_common_infos = [
                    target[BuildFlagsInfo]
                    for target in ctx.attr.rust_common_build_flags
                ],
                rust_proc_macro_infos = [
                    target[BuildFlagsInfo]
                    for target in ctx.attr.rust_proc_macro_build_flags
                ],
                rust_non_lto_optimize_source_label = (
                    non_lto_source[BuildFlagsInfo].label if non_lto_source != None else None
                ),
                rust_non_lto_optimize_target_info = (
                    non_lto_target[BuildFlagsInfo] if non_lto_target != None else None
                ),
                rust_shared_library_infos = [
                    target[BuildFlagsInfo]
                    for target in ctx.attr.rust_shared_library_build_flags
                ],
                rust_executable_infos = [
                    target[BuildFlagsInfo]
                    for target in ctx.attr.rust_executable_build_flags
                ],
            ),
        ),
    ]

def apply_rust_non_lto_optimize_swap(build_flags_infos, default_flags, *, disabled_labels = []):
    """Swap canonical optimization flags for their non-LTO counterpart in-place.

    Bazel exec and proc-macro targets inherit top-level `optimize` build
    settings (which may select LTO/ThinLTO on Fuchsia builds), yet targets still
    disable the canonical optimize target (e.g. `default_optimize`) via
    `disable_build_flags`. Running this swap *after* `compute_final_build_flags_from()`
    removes LTO in-place without re-introducing optimization flags on opt-out.
    See `//build/config/lto/README.md` ("Disabling LTO for Host, Proc-Macro, and
    Exec Targets").

    Args:
      build_flags_infos: List of BuildFlagsInfo values (after disable_build_flags filtering).
      default_flags: DefaultBuildFlagsSetInfo from @fuchsia_rules_common//build_flags:toolchain_type.
      disabled_labels: Optional list of disabled Label values from disable_build_flags.
    Returns:
      Updated list of BuildFlagsInfo values preserving first-seen label order.
    """
    source_label = default_flags.rust_non_lto_optimize_source_label
    target_info = default_flags.rust_non_lto_optimize_target_info
    if source_label == None or target_info == None:
        return build_flags_infos
    if target_info.label in disabled_labels:
        return [
            info
            for info in build_flags_infos
            if info.label != source_label and info.label != target_info.label
        ]
    result = []
    seen_target = False
    for info in build_flags_infos:
        candidate = target_info if info.label == source_label else info
        if candidate.label == target_info.label:
            if seen_target:
                continue
            seen_target = True
        result.append(candidate)
    return result

build_flags_toolchain_instance = rule(
    implementation = _build_flags_toolchain_instance_impl,
    doc = "A toolchain() instance target which provides lists of default build flags by target type.",
    attrs = {
        "cxx_common_build_flags": attr.label_list(
            doc = "The build_flags() targets to use by default for all C/C++ targets.",
            providers = [BuildFlagsInfo],
        ),
        "cxx_shared_library_build_flags": attr.label_list(
            doc = "Extra build_flags() targets for C/C++ shared library targets.",
            providers = [BuildFlagsInfo],
        ),
        "cxx_executable_build_flags": attr.label_list(
            doc = "Extra build_flags() targets for C/C++ executable targets.",
            providers = [BuildFlagsInfo],
        ),
        "rust_common_build_flags": attr.label_list(
            doc = "The build_flags() targets to use by default for all Rust targets.",
            providers = [BuildFlagsInfo],
        ),
        "rust_proc_macro_build_flags": attr.label_list(
            doc = "The build_flags() targets to use by default for Rust proc-macro and exec targets.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
        "rust_non_lto_optimize_source": attr.label(
            doc = "Optional canonical optimization build_flags() target replaced for Rust proc-macro and exec targets.",
            providers = [BuildFlagsInfo],
        ),
        "rust_non_lto_optimize_target": attr.label(
            doc = "Optional non-LTO optimization build_flags() target substituted for rust_non_lto_optimize_source.",
            providers = [BuildFlagsInfo],
        ),
        "rust_shared_library_build_flags": attr.label_list(
            doc = "Extra build_flags() targets for Rust shared library targets.",
            providers = [BuildFlagsInfo],
        ),
        "rust_executable_build_flags": attr.label_list(
            doc = "Extra build_flags() targets for Rust executable targets.",
            providers = [BuildFlagsInfo],
        ),
    },
)

#############################################################################
#############################################################################
#####
#####    rust_toolchain_with_build_flags()
#####
#####    Wraps a rust_toolchain() target to append default build flags from
#####    @fuchsia_rules_common//build_flags:toolchain_type.
#####

def _dedup_list(items):
    seen = {}
    result = []
    for item in items:
        if item not in seen:
            seen[item] = True
            result.append(item)
    return result

def _rust_toolchain_with_build_flags_impl(ctx):
    base_info = ctx.attr.toolchain[platform_common.ToolchainInfo]
    use_default_build_flags = ctx.attr._use_default_build_flags[BuildSettingInfo].value
    flags_toolchain = ctx.toolchains["@fuchsia_rules_common//build_flags:toolchain_type"]

    extra_flags = []
    if use_default_build_flags:
        if not flags_toolchain:
            fail("@fuchsia_rules_common//build_flags:use_default_build_flags is True, but no @fuchsia_rules_common//build_flags:toolchain_type toolchain is registered.")

        # Only use the common_infos list for Rust targets, since the GN default configs
        # for Rust do not change for executables or shared libraries.
        for info in flags_toolchain.default_flags.rust_common_infos:
            extra_flags.extend(info.rustflags)
            for lib_dir in info.lib_dirs:
                extra_flags.append("-Lnative=" + lib_dir)

    fields = {}
    for k in dir(base_info):
        if k in ("to_json", "to_proto"):
            continue
        fields[k] = getattr(base_info, k)
    excluded_exec_flags = {flag: True for flag in ctx.attr.exclude_exec_rustc_flags}
    exec_flags = [
        flag
        for flag in extra_flags + ctx.attr.extra_rustc_flags
        if flag not in excluded_exec_flags
    ]
    fields["extra_rustc_flags"] = _dedup_list(
        extra_flags + ctx.attr.extra_rustc_flags + getattr(base_info, "extra_rustc_flags", []),
    )
    fields["extra_exec_rustc_flags"] = _dedup_list(
        exec_flags + getattr(base_info, "extra_exec_rustc_flags", []),
    )

    # Expose exclude_exec_rustc_flags on ToolchainInfo so slow-path response
    # file generation (https://fxrev.dev/1991901) can also omit exec-excluded
    # default flags when toolchain defaults are disabled on an exec target.
    fields["exclude_exec_rustc_flags"] = list(ctx.attr.exclude_exec_rustc_flags)

    providers = [platform_common.ToolchainInfo(**fields)]
    if platform_common.TemplateVariableInfo in ctx.attr.toolchain:
        providers.append(ctx.attr.toolchain[platform_common.TemplateVariableInfo])

    return providers

rust_toolchain_with_build_flags = rule(
    implementation = _rust_toolchain_with_build_flags_impl,
    doc = "Wraps a rust_toolchain() target to append default build flags from @fuchsia_rules_common//build_flags:toolchain_type.",
    attrs = {
        "toolchain": attr.label(
            doc = "The base rust_toolchain() target.",
            mandatory = True,
            providers = [platform_common.ToolchainInfo],
        ),
        "extra_rustc_flags": attr.string_list(
            doc = "Extra flags to append after default build flags.",
            default = [],
        ),
        "exclude_exec_rustc_flags": attr.string_list(
            doc = "Flags from default build flags and extra_rustc_flags to omit from extra_exec_rustc_flags.",
            default = [],
        ),
        "_use_default_build_flags": attr.label(
            default = "@fuchsia_rules_common//build_flags:use_default_build_flags",
            providers = [BuildSettingInfo],
        ),
    },
    toolchains = [
        config_common.toolchain_type(
            "@fuchsia_rules_common//build_flags:toolchain_type",
            mandatory = False,
        ),
    ],
)
