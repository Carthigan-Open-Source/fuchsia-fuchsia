# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Implementation of the build_flags_toolchain_instance() rule."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load(":build_flags.bzl", "compute_final_build_flags_from")
load(
    ":providers.bzl",
    "BUILD_FLAGS_FEATURE_NAME",
    "BuildFlagsInfo",
    "DefaultBuildFlagsSetInfo",
)

def is_exec_configuration(ctx):
    """Returns True if `ctx` is being analyzed in the Bazel exec configuration."""
    bin_parts = ctx.bin_dir.path.split("/")
    config_dir = bin_parts[1] if len(bin_parts) >= 3 and bin_parts[0] == "bazel-out" else ""
    return "-exec-" in config_dir or config_dir.endswith("-exec")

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
    if ctx.attr.rust_common_build_flags and not ctx.attr.rust_proc_macro_build_flags:
        fail("rust_proc_macro_build_flags must be set when rust_common_build_flags is non-empty.")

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
                rust_exec_excluded_flags = list(ctx.attr.rust_exec_excluded_flags),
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
    See `//build/bazel_sdk/fuchsia_rules_common/build_flags/README.md` and
    `//build/config/lto/README.md` ("Disabling LTO for Host, Proc-Macro, and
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

def resolve_default_rust_build_flags(
        default_flags,
        target_type,
        *,
        is_exec,
        extra_default_infos = [],
        disabled_labels = []):
    """Resolve filtered, LTO-swapped default BuildFlagsInfo values for a Rust target.

    Args:
      default_flags: DefaultBuildFlagsSetInfo from @fuchsia_rules_common//build_flags:toolchain_type.
      target_type: Rust target category ("rust_common", "rust_proc_macro",
          "rust_executable", or "rust_shared_library").
      is_exec: True when compiling in the Bazel exec configuration.
      extra_default_infos: Optional extra default BuildFlagsInfo values appended
          before deduplication and `disable_build_flags` filtering.
      disabled_labels: Optional list of disabled Label values from `disable_build_flags`.
    Returns:
      Ordered list of resolved BuildFlagsInfo values for the target's defaults.
    """
    is_proc_macro = target_type == "rust_proc_macro"
    raw_infos = list(
        default_flags.rust_proc_macro_infos if (is_exec or is_proc_macro) else default_flags.rust_common_infos,
    )
    if target_type == "rust_executable":
        raw_infos.extend(default_flags.rust_executable_infos)
    elif target_type in ("rust_shared_library", "rust_proc_macro"):
        # Proc-macros are compiled as host shared libraries loaded by rustc, so
        # GN's `default_rust_proc_macro_configs` derives from
        # `default_shared_library_configs` (applying shared-library/PIC configs
        # and `remove_shared_configs`). Apply `rust_shared_library_infos` here
        # for GN parity.
        raw_infos.extend(default_flags.rust_shared_library_infos)
    elif target_type != "rust_common":
        fail("Invalid target_type {}".format(target_type))

    if extra_default_infos:
        raw_infos.extend(extra_default_infos)

    default_infos = compute_final_build_flags_from(raw_infos, disabled_labels)
    if is_exec or is_proc_macro:
        # Match fast-path toolchain flag substitution for proc-macro and exec
        # targets; see //build/config/lto/README.md.
        default_infos = apply_rust_non_lto_optimize_swap(
            default_infos,
            default_flags,
            disabled_labels = disabled_labels,
        )
    return default_infos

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
        "rust_exec_excluded_flags": attr.string_list(
            doc = "Optional Rust compiler flags omitted from default build_flags() in the exec configuration.",
            default = [],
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

_ALL_RUST_CRATE_TYPES = (
    "bin",
    "cdylib",
    "dylib",
    "lib",
    "proc-macro",
    "rlib",
    "staticlib",
)

def _infos_to_rust_flags(infos, excluded_flags = {}):
    flags = []
    for info in infos:
        for flag in info.rustflags:
            if flag not in excluded_flags:
                flags.append(flag)
    for info in infos:
        for lib_dir in info.lib_dirs:
            flag = "-Lnative=" + lib_dir
            if flag not in excluded_flags:
                flags.append(flag)
    return flags

def _infos_to_rust_env(infos):
    env = {}
    for info in infos:
        for entry in info.rustenv:
            key, sep, val = entry.partition("=")
            if not sep or not key:
                fail("Invalid rustenv item {!r} in {}: must follow NAME=value format.".format(entry, info.label))
            env[key] = val
    return env

def _rust_toolchain_with_build_flags_impl(ctx):
    base_info = ctx.attr.toolchain[platform_common.ToolchainInfo]
    use_default_build_flags = ctx.attr._use_default_build_flags[BuildSettingInfo].value
    flags_toolchain = ctx.toolchains["@fuchsia_rules_common//build_flags:toolchain_type"]
    excluded_exec_flags = {}

    default_common_flags = []
    default_proc_macro_flags = []
    default_bin_flags = []
    default_shlib_flags = []
    default_exec_common_flags = []
    default_exec_proc_macro_flags = []
    default_exec_bin_flags = []
    default_exec_shlib_flags = []
    default_rustc_env = {}
    if use_default_build_flags:
        if not flags_toolchain:
            fail("@fuchsia_rules_common//build_flags:use_default_build_flags is True, but no @fuchsia_rules_common//build_flags:toolchain_type toolchain is registered.")

        default_flags = flags_toolchain.default_flags
        excluded_exec_flags = {flag: True for flag in default_flags.rust_exec_excluded_flags}

        for extra_info in list(default_flags.rust_executable_infos) + list(default_flags.rust_shared_library_infos):
            if extra_info.rustenv:
                fail(
                    "Crate-type-specific default build_flags target {} sets rustenv, which cannot be scoped per crate type on rust_toolchain.".format(
                        extra_info.label,
                    ),
                )

        common_infos = resolve_default_rust_build_flags(default_flags, "rust_common", is_exec = False)
        proc_macro_infos = resolve_default_rust_build_flags(default_flags, "rust_proc_macro", is_exec = False)
        bin_infos = resolve_default_rust_build_flags(default_flags, "rust_executable", is_exec = False)
        shlib_infos = resolve_default_rust_build_flags(default_flags, "rust_shared_library", is_exec = False)

        exec_common_infos = resolve_default_rust_build_flags(default_flags, "rust_common", is_exec = True)
        exec_proc_macro_infos = proc_macro_infos
        exec_bin_infos = resolve_default_rust_build_flags(default_flags, "rust_executable", is_exec = True)
        exec_shlib_infos = resolve_default_rust_build_flags(default_flags, "rust_shared_library", is_exec = True)

        default_common_flags = _infos_to_rust_flags(common_infos)
        default_proc_macro_flags = _infos_to_rust_flags(proc_macro_infos)
        default_bin_flags = _infos_to_rust_flags(bin_infos)
        default_shlib_flags = _infos_to_rust_flags(shlib_infos)

        default_exec_common_flags = _infos_to_rust_flags(exec_common_infos, excluded_exec_flags)
        default_exec_proc_macro_flags = _infos_to_rust_flags(exec_proc_macro_infos, excluded_exec_flags)
        default_exec_bin_flags = _infos_to_rust_flags(exec_bin_infos, excluded_exec_flags)
        default_exec_shlib_flags = _infos_to_rust_flags(exec_shlib_infos, excluded_exec_flags)

        default_rustc_env = _infos_to_rust_env(common_infos)
        exec_common_rustc_env = _infos_to_rust_env(exec_common_infos)
        if exec_common_rustc_env != default_rustc_env:
            fail(
                "rust_proc_macro_build_flags rustenv ({}) must match rust_common_build_flags rustenv ({}) because rust_toolchain.default_rustc_env cannot be scoped to exec or proc-macro targets.".format(
                    exec_common_rustc_env,
                    default_rustc_env,
                ),
            )

    fields = {}
    for k in dir(base_info):
        if k in ("to_json", "to_proto"):
            continue
        fields[k] = getattr(base_info, k)

    fields["extra_rustc_flags"] = list(ctx.attr.extra_rustc_flags) + list(getattr(base_info, "extra_rustc_flags", []))
    fields["extra_exec_rustc_flags"] = [
        flag
        for flag in ctx.attr.extra_rustc_flags
        if flag not in excluded_exec_flags
    ] + list(getattr(base_info, "extra_exec_rustc_flags", []))

    fields["extra_rustc_flags_feature"] = getattr(base_info, "extra_rustc_flags_feature", "") or ctx.attr.extra_rustc_flags_feature

    base_default_crate_type_flags = getattr(base_info, "default_rustc_flags_for_crate_types", {}) or {}
    base_default_exec_crate_type_flags = getattr(base_info, "default_exec_rustc_flags_for_crate_types", {}) or {}
    default_crate_type_flags = {k: list(v) for k, v in base_default_crate_type_flags.items() if v}
    default_exec_crate_type_flags = {k: list(v) for k, v in base_default_exec_crate_type_flags.items() if v}
    for crate_type in _ALL_RUST_CRATE_TYPES:
        if crate_type == "proc-macro":
            flags = list(default_proc_macro_flags)
            exec_flags = list(default_exec_proc_macro_flags)
        elif crate_type == "bin":
            flags = list(default_bin_flags)
            exec_flags = list(default_exec_bin_flags)
        elif crate_type in ("cdylib", "dylib"):
            flags = list(default_shlib_flags)
            exec_flags = list(default_exec_shlib_flags)
        else:
            flags = list(default_common_flags)
            exec_flags = list(default_exec_common_flags)
        merged_flags = flags + default_crate_type_flags.get(crate_type, [])
        if merged_flags:
            default_crate_type_flags[crate_type] = merged_flags
        merged_exec_flags = exec_flags + default_exec_crate_type_flags.get(crate_type, [])
        if merged_exec_flags:
            default_exec_crate_type_flags[crate_type] = merged_exec_flags
    fields["default_rustc_flags_for_crate_types"] = default_crate_type_flags
    fields["default_exec_rustc_flags_for_crate_types"] = default_exec_crate_type_flags

    merged_default_env = dict(getattr(base_info, "default_rustc_env", {}) or {})
    merged_default_env.update(default_rustc_env)
    fields["default_rustc_env"] = merged_default_env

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
        "extra_rustc_flags_feature": attr.string(
            doc = (
                "Feature name used to disable toolchain default flags on custom-flag targets " +
                "and unconditionally disabled on cc_toolchain in find_cc_toolchain() calls. " +
                "Intentionally defaults to BUILD_FLAGS_FEATURE_NAME (shared with cc_toolchain) " +
                "so Rust links receive their default linker flags from rust_toolchain or " +
                ".final_build_flags without duplicating or leaking default C++ ldflags from cc_toolchain."
            ),
            default = BUILD_FLAGS_FEATURE_NAME,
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
