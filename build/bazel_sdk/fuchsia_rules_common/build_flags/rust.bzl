# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rules and helpers for applying build_flags() to Rust targets."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load(
    ":build_flags.bzl",
    "compute_final_build_flags_from",
)
load(
    ":providers.bzl",
    "BuildFlagsInfo",
    "BuildFlagsListInfo",
)
load(":toolchain.bzl", "resolve_default_rust_build_flags")

# Common attributes for all Rust macros that support build_flags().
# Two important points:
#
# - disable_build_flags is not supported for Rust targets due to
#   @rules_rust limitations. See README.md for details.
#
# - build_flags is non-configurable to work-around the fact that
#   include_str! directives with relative paths that start with
#   ../ do not work properly. See https://fxbug.dev/516778625
BUILD_FLAGS_RUST_MACRO_ATTRS = {
    "build_flags": attr.label_list(
        doc = "List of build_flags() targets.",
        providers = [BuildFlagsInfo],
        configurable = False,
        default = [],
    ),
    # Bazel's `inherit_attrs` skips undocumented built-in `BaseRuleClasses`
    # attributes such as `aspect_hints`, so it must be declared explicitly on
    # symbolic macros that accept `aspect_hints` from callers.
    "aspect_hints": attr.label_list(
        doc = "Hints for aspects.",
    ),
}

# The set of valid Rust "target_type" values for wrap_rust_macro_args_with_build_flags()
BUILD_FLAGS_RUST_TARGET_TYPES = set(["rust_common", "rust_proc_macro", "rust_executable", "rust_shared_library"])

# LINT.IfChange(rust_action_kinds)
ACTION_KIND_RUST_COMPILE = "rust_compile"

RUST_ACTION_KINDS = [
    ACTION_KIND_RUST_COMPILE,
]
# LINT.ThenChange(//build/bazel/scripts/bazel_build_args.py:rust_action_kinds)

#############################################################################
#############################################################################
#####
#####    wrap_rust_rule_with_build_flags()
#####

def _final_rust_build_flags_impl(ctx):
    target_type = ctx.attr.target_type
    if target_type in ("rust_common", "rust_proc_macro") and ctx.attr.default_build_flags:
        fail(
            "default_build_flags cannot be non-empty for {} (target {}).".format(
                target_type,
                ctx.label,
            ),
        )

    bin_parts = ctx.bin_dir.path.split("/")
    config_dir = bin_parts[1] if len(bin_parts) >= 3 and bin_parts[0] == "bazel-out" else ""
    is_exec = "-exec-" in config_dir or config_dir.endswith("-exec")

    raw_default_build_flags = [target[BuildFlagsInfo] for target in ctx.attr.default_build_flags]

    # Default build_flags passed to _final_rust_build_flags() (e.g. from macro
    # wrappers) only forward link-time inputs/deps here; rustflags, rustenv,
    # and lib_dirs would otherwise be dropped silently.
    validated_default_infos = compute_final_build_flags_from(
        raw_default_build_flags,
        [],
    )
    for info in validated_default_infos:
        if info.rustflags or info.rustenv or info.lib_dirs:
            fail(
                ("default_build_flags target {} on {} sets rustflags, rustenv, or " +
                 "lib_dirs, which are only applied for link-time attributes without " +
                 "default compiler flag/env response files.").format(
                    info.label,
                    ctx.label,
                ),
            )

    use_default_build_flags = ctx.attr._use_default_build_flags[BuildSettingInfo].value
    toolchain = ctx.toolchains["@fuchsia_rules_common//build_flags:toolchain_type"]
    if use_default_build_flags:
        if not toolchain:
            fail("@fuchsia_rules_common//build_flags:use_default_build_flags is True, but no @fuchsia_rules_common//build_flags:toolchain_type toolchain is registered.")
        default_infos = resolve_default_rust_build_flags(
            toolchain.default_flags,
            target_type,
            is_exec = is_exec,
            extra_default_infos = raw_default_build_flags,
        )
    else:
        default_infos = compute_final_build_flags_from(raw_default_build_flags, [])

    # Compute per-target build_flags for response files (default rustflags are
    # already set on the rust_toolchain via rust_toolchain_with_build_flags).
    target_infos = compute_final_build_flags_from(
        [target[BuildFlagsInfo] for target in ctx.attr.build_flags],
        [info.label for info in default_infos],
    )
    final_infos = default_infos + target_infos

    if target_type not in ("rust_common", "rust_proc_macro"):
        link_inputs = [
            f
            for info in final_infos
            for f in info.link_inputs
        ]
        cc_infos = [
            cc_info
            for info in final_infos
            for cc_info in info.link_deps
        ]
        runfiles_list = [
            rf
            for info in final_infos
            for rf in info.link_deps_runfiles
        ]
        if target_type == "rust_executable":
            cc_infos.extend([
                cc_info
                for info in final_infos
                for cc_info in info.executable_link_deps
            ])
            runfiles_list.extend([
                rf
                for info in final_infos
                for rf in info.executable_link_deps_runfiles
            ])
        if link_inputs:
            linker_input = cc_common.create_linker_input(
                owner = ctx.label,
                additional_inputs = depset(link_inputs),
            )
            cc_infos.append(
                CcInfo(
                    linking_context = cc_common.create_linking_context(
                        linker_inputs = depset([linker_input]),
                    ),
                ),
            )
        merged_cc_info = cc_common.merge_cc_infos(
            direct_cc_infos = cc_infos,
            cc_infos = cc_infos,
        )
        cc_info = CcInfo(linking_context = merged_cc_info.linking_context)
        runfiles = ctx.runfiles().merge_all(runfiles_list)
    else:
        link_inputs = []
        cc_info = CcInfo()
        runfiles = ctx.runfiles()

    return [
        DefaultInfo(files = depset(link_inputs), runfiles = runfiles),
        BuildFlagsListInfo(infos = final_infos, target_infos = target_infos),
        cc_info,
    ]

_final_rust_build_flags = rule(
    doc = "Provides the final ordered list of BuildFlagsInfo values. This is used " +
          "to generate response files for different action types.",
    provides = [BuildFlagsListInfo, CcInfo],
    attrs = {
        "build_flags": attr.label_list(
            doc = "List of build_flags() target labels.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
        "default_build_flags": attr.label_list(
            doc = "List of default build_flags() target labels.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
        "target_type": attr.string(
            doc = "The type of target being wrapped.",
            mandatory = True,
            values = list(BUILD_FLAGS_RUST_TARGET_TYPES),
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
    implementation = _final_rust_build_flags_impl,
)

final_rust_build_flags = _final_rust_build_flags

def _compute_build_flags_for_rust_action(build_flags_infos, action_kind):
    """Compute the list of build flags for a given action kind.

    Args:
        build_flags_infos: A list of BuildFlagsInfo providers.
        action_kind: The kind of action to compute build flags for.
          Must be one of the ACTION_KIND_XXX constants defined in this module.

    Returns:
        A string list containing the build flags for the given action kind.
    """
    result = []
    if action_kind == ACTION_KIND_RUST_COMPILE:
        for info in build_flags_infos:
            result.extend(info.rustflags)
        for info in build_flags_infos:
            result.extend(["-Lnative={}".format(lib_dir) for lib_dir in info.lib_dirs])
    else:
        fail("Unsupported Rust action kind {}, must be one of: {}".format(
            action_kind,
            ", ".join(RUST_ACTION_KINDS),
        ))
    return result

def _rust_response_file_internal_impl(ctx):
    build_flags_infos = ctx.attr.final_build_flags[BuildFlagsListInfo].target_infos
    flags = _compute_build_flags_for_rust_action(build_flags_infos, ctx.attr.action_kind)
    output = ctx.actions.declare_file(ctx.label.name)
    args = ctx.actions.args()
    args.set_param_file_format("multiline")
    args.add_all(flags)
    ctx.actions.write(output, args)

    # Ensure the response files are part of the compiler sandbox by
    # making them available through the CcInfo provider.
    # TODO(https://fxbug.dev/1650836) A cleaner way would be to use additional_compiler_inputs,
    # but this attribute is only available from Bazel 9.1.
    compilation_context = cc_common.create_compilation_context(
        headers = depset([output]),
    )
    return [
        DefaultInfo(files = depset([output])),
        CcInfo(compilation_context = compilation_context),
    ]

_rust_response_file_internal = rule(
    doc = "Generate a response file containing build flags for a given Rust action.",
    implementation = _rust_response_file_internal_impl,
    attrs = {
        "action_kind": attr.string(
            doc = "The kind of Rust action to generate build flags for.",
            mandatory = True,
            values = RUST_ACTION_KINDS,
        ),
        "final_build_flags": attr.label(
            doc = "A _final_rust_build_flags() target label.",
            mandatory = True,
            providers = [BuildFlagsListInfo],
        ),
    },
)

def _rust_response_file(target_name, action_kind, final_build_flags, testonly):
    """Generate a new response file containing build_flags() flags for a given action kind.

    Args:
        target_name: Name of the wrapped target that will use the response file.
        action_kind: The kind of Rust action to generate a response file for.
        final_build_flags: The label of a _final_rust_build_flags() target to use.
        testonly: Whether the response file target should be testonly.

    Returns:
        The label of the new response file target.
    """
    name = "{}.{}.build_flags".format(target_name, action_kind)
    _rust_response_file_internal(
        name = name,
        action_kind = action_kind,
        final_build_flags = final_build_flags,
        tags = ["manual"],
        testonly = testonly,
        visibility = ["//visibility:private"],
    )
    return name

def _rustc_env_file_internal_impl(ctx):
    build_flags_infos = ctx.attr.final_build_flags[BuildFlagsListInfo].target_infos
    env_vars = []
    for info in build_flags_infos:
        for entry in info.rustenv:
            key, sep, _ = entry.partition("=")
            if not sep or not key:
                fail("Invalid rustenv item {!r} in {}: must follow NAME=value format.".format(entry, info.label))
        env_vars.extend(info.rustenv)

    output = ctx.actions.declare_file(ctx.label.name)
    args = ctx.actions.args()
    args.set_param_file_format("multiline")
    args.add_all(env_vars)
    ctx.actions.write(output, args)
    return [DefaultInfo(files = depset([output]))]

_rustc_env_file_internal = rule(
    doc = "Generate a file containing NAME=value definitions for rustc environment variables.",
    implementation = _rustc_env_file_internal_impl,
    attrs = {
        "final_build_flags": attr.label(
            doc = "A _final_rust_build_flags() target label.",
            mandatory = True,
            providers = [BuildFlagsListInfo],
        ),
    },
)

def _rustc_env_file(target_name, final_build_flags, testonly):
    name = "{}.rustc_env_file.build_flags".format(target_name)
    _rustc_env_file_internal(
        name = name,
        final_build_flags = final_build_flags,
        tags = ["manual"],
        testonly = testonly,
        visibility = ["//visibility:private"],
    )
    return name

_LINKING_RUST_TARGET_TYPES = set([
    "rust_executable",
    "rust_shared_library",
])

def _attach_fast_path_link_deps(result, name, target_type, testonly, default_build_flags, fast_path_link_dep = None):
    if target_type not in _LINKING_RUST_TARGET_TYPES:
        return
    if fast_path_link_dep != None:
        link_dep = fast_path_link_dep
    else:
        final_build_flags_name = name + ".final_build_flags"
        _final_rust_build_flags(
            name = final_build_flags_name,
            default_build_flags = default_build_flags,
            target_type = target_type,
            tags = ["manual"],
            testonly = testonly,
            visibility = ["//visibility:private"],
        )
        link_dep = ":" + final_build_flags_name
    link_deps = result.get("link_deps")
    result["link_deps"] = (link_deps if link_deps != None else []) + [link_dep]

def wrap_rust_macro_args_with_build_flags(
        *,
        kwargs,
        name,
        rust_rule_name,
        build_flags,
        target_type,
        default_build_flags = [],
        fast_path_link_dep = None):
    """Wrap the keyword arguments of a given rust_xxx() wrapping macro.

    This is useful in macros that need to wrap regular rust_xxxx() rules
    to add support for `build_flags`.

    Example usage:
        ```
        def my_rust_library(name, build_flags = [], **kwargs):
            new_kwargs = wrap_rust_macro_args_with_build_flags(
                kwargs = kwargs,
                name = name,
                rust_rule_name = "rust_library",
                build_flags = build_flags,
                target_type = "rust_common",
            )

            rust_library(
                name = name,
                **new_kwargs,
            )
        ```

    Args:
       kwargs: (dict) Keyword-argument dictionary of wrapper macro.
       name: (string) Target name
       rust_rule_name: (string) Name of wrapped rust_xxxx() rule.
       build_flags: (list[string]) List of build_flags() labels.
       target_type: (string) The type of target being wrapped, must
           be one of "rust_common", "rust_proc_macro", "rust_executable",
           or "rust_shared_library".
       default_build_flags: (list[Label]) List of default build_flags() labels
           to apply to this target (e.g. for executables).
       fast_path_link_dep: (Label or None) Optional pre-built
           `final_rust_build_flags` target combining toolchain defaults with
           `default_build_flags` so fast-path targets (`build_flags == []`)
           can share one `link_deps` target without creating per-target
           `.final_build_flags` helpers.
    Returns:
       A new keyword-argument with updated values.
    """
    if target_type not in BUILD_FLAGS_RUST_TARGET_TYPES:
        fail("Invalid target_type value ({}), should be one of: {}".format(
            target_type,
            ", ".join(BUILD_FLAGS_RUST_TARGET_TYPES),
        ))

    effective_target_type = "rust_proc_macro" if rust_rule_name == "rust_proc_macro" else target_type
    if effective_target_type in ("rust_common", "rust_proc_macro"):
        if default_build_flags:
            fail(
                "default_build_flags cannot be non-empty for {} (target {}).".format(
                    effective_target_type,
                    name,
                ),
            )
        if fast_path_link_dep != None:
            fail(
                "fast_path_link_dep cannot be set for {} (target {}).".format(
                    effective_target_type,
                    name,
                ),
            )

    result = dict(kwargs)
    testonly = bool(result.get("testonly")) or (rust_rule_name == "rust_test")

    if not build_flags:
        _attach_fast_path_link_deps(
            result,
            name,
            effective_target_type,
            testonly,
            default_build_flags,
            fast_path_link_dep = fast_path_link_dep,
        )
        return result

    # Compute the final set of build flags for this target.
    final_build_flags_name = name + ".final_build_flags"
    _final_rust_build_flags(
        name = final_build_flags_name,
        default_build_flags = default_build_flags,
        build_flags = build_flags,
        target_type = effective_target_type,
        tags = ["manual"],
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    # Generate response files for all action types that may be generated by rust targets.
    # This response file will include rustflags, and its
    # path will be added to the result's compile_data list to make it available
    # to the rust compiler's sandbox.
    rustc_flags_response_name = _rust_response_file(
        target_name = name,
        action_kind = ACTION_KIND_RUST_COMPILE,
        final_build_flags = final_build_flags_name,
        testonly = testonly,
    )

    # This env file contains the rustenv environment variable definitions
    # that need to be passed to the rustc action.
    rustc_env_file_name = _rustc_env_file(
        target_name = name,
        final_build_flags = final_build_flags_name,
        testonly = testonly,
    )

    # Add the response files to the corresponding action attributes.
    rustc_flags = kwargs.get("rustc_flags")
    result["rustc_flags"] = ["@$(execpath {})".format(rustc_flags_response_name)] + (rustc_flags if rustc_flags != None else [])
    rustc_env_files = kwargs.get("rustc_env_files")
    result["rustc_env_files"] = (rustc_env_files if rustc_env_files != None else []) + [":" + rustc_env_file_name]

    compile_data = kwargs.get("compile_data")
    result["compile_data"] = (compile_data if compile_data != None else []) + [
        ":" + rustc_flags_response_name,
    ]

    # Forward extra_linker_flags() dependencies (link_inputs, link_deps, and
    # executable_link_deps) provided via CcInfo on the .final_build_flags target
    # to terminal Rust executable and shared library targets.
    #
    # Note: Even though rustc_proc_macro() sets effective_target_type = "rust_proc_macro",
    # @rules_rust's rust_proc_macro rule explicitly omits the `link_deps` attribute
    # from _COMMON_ATTRS and deprecates passing CcInfo targets in `deps`. In GN
    # (//build/rust/rustc_macro.gni), proc-macros are also always built in the
    # unvarianted host_toolchain without variant executable_deps/link_deps, so
    # rust_proc_macro targets must not receive .final_build_flags in link_deps.
    #
    # For rust_shared_library targets: @rules_rust's establish_cc_info() filters
    # cdylib (rustc_cdylib) deps with include_final_link_requirements = False
    # (dropping static archives, user_link_flags, and additional_inputs), and
    # _rustc_dylib_link_boundary matches that filtering for rustc_dylib
    # dependents.
    if effective_target_type in ("rust_executable", "rust_shared_library"):
        link_deps = result.get("link_deps")
        result["link_deps"] = (link_deps if link_deps != None else []) + [":" + final_build_flags_name]

    return result
