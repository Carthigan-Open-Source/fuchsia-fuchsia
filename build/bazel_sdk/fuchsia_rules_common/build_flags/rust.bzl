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
    "BUILD_FLAGS_FEATURE_NAME",
    "BuildFlagsInfo",
    "BuildFlagsListInfo",
    "ResponseFileContentInfo",
)
load(
    ":toolchain.bzl",
    "is_exec_configuration",
    "resolve_default_rust_build_flags",
)

# Common attributes for all Rust macros that support build_flags().
#
# Note: build_flags is non-configurable to work-around the fact that
# include_str! directives with relative paths that start with
# ../ do not work properly. See https://fxbug.dev/516778625
BUILD_FLAGS_RUST_MACRO_ATTRS = {
    "build_flags": attr.label_list(
        doc = "List of build_flags() targets.",
        providers = [BuildFlagsInfo],
        configurable = False,
        default = [],
    ),
    "disable_build_flags": attr.label_list(
        doc = "List of build_flags() targets whose flags should be excluded.",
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
    # Internal wiring attribute populated by wrap_rust_macro_args_with_build_flags().
    "rustc_build_flags_target": None,
}

# The set of valid Rust "target_type" values for wrap_rust_macro_args_with_build_flags()
BUILD_FLAGS_RUST_TARGET_TYPES = set(["rust_common", "rust_proc_macro", "rust_executable", "rust_shared_library"])

# LINT.IfChange(rust_action_kinds)
ACTION_KIND_RUST_DEFAULT_COMPILE = "rust_default_compile"
ACTION_KIND_RUST_COMPILE = "rust_compile"

RUST_ACTION_KINDS = [
    ACTION_KIND_RUST_DEFAULT_COMPILE,
    ACTION_KIND_RUST_COMPILE,
]
# LINT.ThenChange(//build/bazel/scripts/bazel_build_args.py:rust_action_kinds)

#############################################################################
#############################################################################
#####
#####    _final_rust_build_flags() & wrap_rust_macro_args_with_build_flags()
#####

_CrateBuildFlagsInfo = provider(
    doc = "Internal provider forwarding BuildFlagsListInfo from a wrapped crate to rust_test.",
    fields = {
        "list_info": "Optional BuildFlagsListInfo from the wrapped crate, or None on the fast path.",
    },
)

def _collect_crate_build_flags_list_aspect_impl(_target, ctx):
    inherited = None

    # LINT.IfChange(rust_crate_carrier_attrs)
    for attr_name in ("crate", "shared_library", "actual"):
        attr_val = getattr(ctx.rule.attr, attr_name, None)
        if not attr_val:
            continue
        targets = attr_val if type(attr_val) == "list" else [attr_val]
        for t in targets:
            if _CrateBuildFlagsInfo in t:
                inherited = t[_CrateBuildFlagsInfo]
                break
        if inherited != None:
            break

    # Do not inspect link_deps here: fast-path executables and dylibs attach
    # default_rust_*_link_deps (which also provides BuildFlagsListInfo) there.
    list_info = None
    bf_target = getattr(ctx.rule.attr, "rustc_build_flags_target", None)
    if bf_target != None and BuildFlagsListInfo in bf_target:
        list_info = bf_target[BuildFlagsListInfo]

    return [
        _CrateBuildFlagsInfo(
            list_info = list_info if list_info != None else (inherited.list_info if inherited else None),
        ),
    ]

_collect_crate_build_flags_list_aspect = aspect(
    doc = "Reads BuildFlagsListInfo from a wrapped crate for rust_test(crate = ...).",
    implementation = _collect_crate_build_flags_list_aspect_impl,
    provides = [_CrateBuildFlagsInfo],
    attr_aspects = ["crate", "shared_library", "actual"],
)
# LINT.ThenChange(//build/bazel/debug_symbols/aspects.bzl:rust_crate_carrier_attrs)

def _compute_build_flags_for_rust_action(build_flags_infos, action_kind, excluded_flags = {}):
    """Compute the list of build flags for a given action kind.

    Args:
        build_flags_infos: A list of BuildFlagsInfo providers.
        action_kind: The kind of action to compute build flags for.
          Must be one of the ACTION_KIND_XXX constants defined in this module.
        excluded_flags: Dict mapping flag strings to True for flags to omit.

    Returns:
        A string list containing the build flags for the given action kind.
    """
    result = []
    if action_kind in (ACTION_KIND_RUST_DEFAULT_COMPILE, ACTION_KIND_RUST_COMPILE):
        for info in build_flags_infos:
            for flag in info.rustflags:
                if flag not in excluded_flags:
                    result.append(flag)
        for info in build_flags_infos:
            for lib_dir in info.lib_dirs:
                flag = "-Lnative={}".format(lib_dir)
                if flag not in excluded_flags:
                    result.append(flag)
    else:
        fail("Unsupported Rust action kind {}, must be one of: {}".format(
            action_kind,
            ", ".join(RUST_ACTION_KINDS),
        ))
    return result

def _extract_cfgs_from_flags(flags):
    """Extract `--cfg` specs (without the `--cfg=` prefix) from a list of rustc flags."""
    cfgs = []
    skip_next = False
    for idx, flag in enumerate(flags):
        if skip_next:
            skip_next = False
            continue
        if flag.startswith("--cfg="):
            cfgs.append(flag.removeprefix("--cfg="))
        elif flag == "--cfg" and idx + 1 < len(flags):
            cfgs.append(flags[idx + 1])
            skip_next = True
    return cfgs

def _infos_to_rust_env_dict(infos):
    """Flatten `BuildFlagsInfo.rustenv` entries (`NAME=value`) into an ordered dict."""
    env = {}
    for info in infos:
        for entry in info.rustenv:
            key, sep, val = entry.partition("=")
            if not sep or not key:
                fail("Invalid rustenv item {} in {}: must follow NAME=value format.".format(repr(entry), info.label))
            env[key] = val
    return env

def _write_rust_response_file(ctx, filename, flags):
    """Declare and write a multiline rustc response file when `flags` is non-empty."""
    if not flags:
        return None
    output = ctx.actions.declare_file(filename)
    args = ctx.actions.args()
    args.set_param_file_format("multiline")
    args.add_all(flags)
    ctx.actions.write(output, args)
    return output

def _final_rust_build_flags_impl(ctx):
    target_type = ctx.attr.target_type
    if target_type in ("rust_common", "rust_proc_macro") and ctx.attr.default_build_flags:
        fail(
            "default_build_flags cannot be non-empty for {} (target {}).".format(
                target_type,
                ctx.label,
            ),
        )

    is_exec = is_exec_configuration(ctx)

    crate_list_info = ctx.attr.crate[_CrateBuildFlagsInfo].list_info if ctx.attr.crate else None
    crate_disabled_labels = list(getattr(crate_list_info, "disabled_labels", None) or []) if crate_list_info else []
    own_disabled_labels = [target[BuildFlagsInfo].label for target in ctx.attr.disable_build_flags]
    disabled_labels = crate_disabled_labels + [label for label in own_disabled_labels if label not in crate_disabled_labels]

    # Default response files and default rustenv are emitted only when
    # toolchain defaults are disabled (explicitly on this target or inherited
    # from a wrapped crate that had disable_build_flags).
    should_emit_default_flags = ctx.attr.emit_default_flags or bool(crate_disabled_labels)

    # Validate default_build_flags has no compiler flags/env whenever no
    # default response/env files are emitted (fast path or non-opt-out slow path).
    extra_default_infos = [target[BuildFlagsInfo] for target in ctx.attr.default_build_flags]
    if not should_emit_default_flags:
        fast_path_default_infos = compute_final_build_flags_from(extra_default_infos, [])
        for info in fast_path_default_infos:
            if info.rustflags or info.rustenv or info.lib_dirs:
                fail(
                    ("default_build_flags target {} on the fast path of {} sets " +
                     "rustflags, rustenv, or lib_dirs, which are not applied without " +
                     "generating compiler flag/env response files.").format(
                        info.label,
                        ctx.label,
                    ),
                )

    raw_target_infos = [target[BuildFlagsInfo] for target in ctx.attr.build_flags]

    # Resolve defaults (applying disable_build_flags before the late non-LTO
    # optimization swap for proc-macro and exec targets), keeping default_infos
    # (before lint_config) separate from target_infos (after lint_config). For
    # rust_test(crate = ...), rustc_build_flags_target replaces only the crate's
    # build_flags while preserving user-authored files, so target_infos merges
    # crate_target_infos and own_target_infos in order (filtered by
    # disabled_labels).
    use_default_build_flags = ctx.attr._use_default_build_flags[BuildSettingInfo].value
    toolchain = ctx.toolchains["@fuchsia_rules_common//build_flags:toolchain_type"]
    if use_default_build_flags:
        if not toolchain:
            fail("@fuchsia_rules_common//build_flags:use_default_build_flags is True, but no @fuchsia_rules_common//build_flags:toolchain_type toolchain is registered.")
        default_flags = toolchain.default_flags
        default_infos = resolve_default_rust_build_flags(
            default_flags,
            target_type,
            is_exec = is_exec,
            extra_default_infos = extra_default_infos,
            disabled_labels = disabled_labels,
        )
        excluded_default_rustflags = list(default_flags.rust_exec_excluded_flags) if is_exec else []
    else:
        default_infos = compute_final_build_flags_from(
            extra_default_infos,
            disabled_labels,
        )
        excluded_default_rustflags = []

    raw_crate_target_infos = list(getattr(crate_list_info, "target_infos", None) or []) if crate_list_info else []
    default_labels = [info.label for info in default_infos]
    crate_target_infos = compute_final_build_flags_from(
        raw_crate_target_infos,
        disabled_labels + default_labels,
    )
    own_target_infos = compute_final_build_flags_from(
        raw_target_infos,
        own_disabled_labels + default_labels + [info.label for info in crate_target_infos],
    )
    merged_target_infos = crate_target_infos + own_target_infos
    final_infos = default_infos + merged_target_infos

    base_name = ctx.label.name.removesuffix(".final_build_flags")
    default_output_files = []
    target_output_files = []
    response_files_map = {}
    template_vars = {}

    if should_emit_default_flags:
        excluded_set = {flag: True for flag in excluded_default_rustflags}
        default_compile_flags = _compute_build_flags_for_rust_action(
            default_infos,
            ACTION_KIND_RUST_DEFAULT_COMPILE,
            excluded_flags = excluded_set,
        )
        default_file = _write_rust_response_file(
            ctx,
            "{}.{}.build_flags".format(base_name, ACTION_KIND_RUST_DEFAULT_COMPILE),
            default_compile_flags,
        )
        if default_file:
            default_output_files.append(default_file)
            response_files_map[default_file.path] = default_compile_flags
        default_cfgs = _extract_cfgs_from_flags(default_compile_flags)
        if default_cfgs:
            template_vars["RUSTC_DEFAULT_FLAGS_CFGS"] = "\n".join(default_cfgs)
        default_env_dict = _infos_to_rust_env_dict(default_infos)
        if default_env_dict:
            template_vars["RUSTC_DEFAULT_ENV_JSON"] = json.encode(default_env_dict)

    if ctx.attr.emit_target_flags:
        target_compile_flags = _compute_build_flags_for_rust_action(
            merged_target_infos,
            ACTION_KIND_RUST_COMPILE,
        )
        target_file = _write_rust_response_file(
            ctx,
            "{}.{}.build_flags".format(base_name, ACTION_KIND_RUST_COMPILE),
            target_compile_flags,
        )
        if target_file:
            target_output_files.append(target_file)
            response_files_map[target_file.path] = target_compile_flags
        target_cfgs = _extract_cfgs_from_flags(target_compile_flags)
        if target_cfgs:
            template_vars["RUSTC_TARGET_FLAGS_CFGS"] = "\n".join(target_cfgs)
        target_env_dict = _infos_to_rust_env_dict(merged_target_infos)
        if target_env_dict:
            template_vars["RUSTC_TARGET_ENV_JSON"] = json.encode(target_env_dict)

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
        OutputGroupInfo(
            rust_default_compile = depset(default_output_files),
            rust_compile = depset(target_output_files),
        ),
        platform_common.TemplateVariableInfo(template_vars),
        ResponseFileContentInfo(
            files = response_files_map,
            env_files = {},
        ),
        BuildFlagsListInfo(
            infos = final_infos,
            default_infos = default_infos,
            target_infos = merged_target_infos,
            disabled_labels = disabled_labels,
        ),
        cc_info,
    ]

_final_rust_build_flags = rule(
    doc = "Resolves final BuildFlagsInfo values and emits Rust response files, cfg/env metadata, and link deps.",
    provides = [
        BuildFlagsListInfo,
        CcInfo,
        OutputGroupInfo,
        ResponseFileContentInfo,
        platform_common.TemplateVariableInfo,
    ],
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
        "disable_build_flags": attr.label_list(
            doc = "List of build_flags() target labels whose flags should be excluded.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
        "crate": attr.label(
            doc = "Optional wrapped crate target for rust_test(crate = ...).",
            aspects = [_collect_crate_build_flags_list_aspect],
        ),
        "target_type": attr.string(
            doc = "The type of target being wrapped.",
            mandatory = True,
            values = list(BUILD_FLAGS_RUST_TARGET_TYPES),
        ),
        "emit_default_flags": attr.bool(
            doc = "If True, emits default compile response file and default rustenv metadata.",
            default = False,
        ),
        "emit_target_flags": attr.bool(
            doc = "If True, emits target compile response file and target rustenv metadata.",
            default = False,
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

_LINKING_RUST_TARGET_TYPES = set([
    "rust_executable",
    "rust_shared_library",
])

def _append_configurable_list(mapping, key, extra):
    result = mapping.get(key)
    result = (result + list(extra)) if result != None else list(extra)
    mapping[key] = result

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
    _append_configurable_list(result, "link_deps", [link_dep])

def wrap_rust_macro_args_with_build_flags(
        *,
        kwargs,
        name,
        rust_rule_name,
        build_flags,
        target_type,
        disable_build_flags = None,
        default_build_flags = [],
        fast_path_link_dep = None,
        wrapped_crate = None):
    """Wrap the keyword arguments of a given rust_xxx() wrapping macro.

    This is useful in macros that need to wrap regular rust_xxxx() rules
    to add support for `build_flags` and `disable_build_flags`.

    Args:
       kwargs: (dict) Keyword-argument dictionary of wrapper macro.
       name: (string) Target name
       rust_rule_name: (string) Name of wrapped rust_xxxx() rule.
       build_flags: (list[string]) List of build_flags() labels.
       target_type: (string) The type of target being wrapped, must
           be one of "rust_common", "rust_proc_macro", "rust_executable",
           or "rust_shared_library".
       disable_build_flags: (list[Label]) Optional list of build_flags() labels to exclude.
       default_build_flags: (list[Label]) List of default build_flags() labels
           to apply to this target (e.g. for executables).
       fast_path_link_dep: (Label or None) Optional pre-built
           `final_rust_build_flags` target combining toolchain defaults with
           `default_build_flags` so fast-path targets (`build_flags == []`)
           can share one `link_deps` target without creating per-target
           `.final_build_flags` helpers.
       wrapped_crate: (Label) Optional label of the crate wrapped by a generated
           unit-test target when `crate` is not present in `kwargs`.
    Returns:
       A new keyword-argument with updated values.
    """
    if target_type not in BUILD_FLAGS_RUST_TARGET_TYPES:
        fail("Invalid target_type value ({}), should be one of: {}".format(
            target_type,
            ", ".join(BUILD_FLAGS_RUST_TARGET_TYPES),
        ))

    result = dict(kwargs)
    kw_disable = result.pop("disable_build_flags", None)
    if disable_build_flags != None:
        if kw_disable:
            fail("Cannot pass `disable_build_flags` both explicitly and in `kwargs` for {}.".format(name))
    else:
        disable_build_flags = kw_disable if kw_disable != None else []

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
    testonly = bool(result.get("testonly")) or (rust_rule_name == "rust_test")
    effective_crate = wrapped_crate if wrapped_crate != None else (result.get("crate") if rust_rule_name == "rust_test" else None)

    # Fast path: targets without custom build_flags or disable_build_flags (or a
    # wrapped crate on rust_test) use toolchain defaults directly without
    # creating a per-target `.final_build_flags` helper.
    if not build_flags and not disable_build_flags and effective_crate == None:
        _attach_fast_path_link_deps(
            result,
            name,
            effective_target_type,
            testonly,
            default_build_flags,
            fast_path_link_dep = fast_path_link_dep,
        )
        return result

    # Custom or disabled build_flags (or wrapped rust_test) path: emit a single
    # `.final_build_flags` target wired via `rustc_build_flags_target`.
    final_build_flags_name = name + ".final_build_flags"
    _final_rust_build_flags(
        name = final_build_flags_name,
        default_build_flags = default_build_flags,
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        crate = effective_crate,
        target_type = effective_target_type,
        emit_default_flags = bool(disable_build_flags),
        emit_target_flags = bool(build_flags) or effective_crate != None,
        tags = ["manual"],
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    if disable_build_flags:
        _append_configurable_list(result, "features", ["-" + BUILD_FLAGS_FEATURE_NAME])
    result["rustc_build_flags_target"] = ":" + final_build_flags_name

    # Note: Even though rustc_proc_macro() sets effective_target_type = "rust_proc_macro",
    # @rules_rust's rust_proc_macro rule explicitly omits link_deps from _COMMON_ATTRS.
    # For rust_shared_library targets: @rules_rust's establish_cc_info() filters
    # cdylib (rustc_cdylib) deps with include_final_link_requirements = False
    # (dropping static archives, user_link_flags, and non-dynamic-only
    # additional_inputs while preserving additional_inputs on purely dynamic
    # flag-free LinkerInputs such as AS_NEEDED stub wrappers), and
    # _rustc_dylib_link_boundary matches that filtering for rustc_dylib
    # dependents.
    if effective_target_type in ("rust_executable", "rust_shared_library"):
        _append_configurable_list(result, "link_deps", [":" + final_build_flags_name])

    return result
