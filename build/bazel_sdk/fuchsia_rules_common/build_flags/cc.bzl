# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Implementation of the build_flags() rule and related definitions for cc targets.

See README.md file for full technical details.
"""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load("@rules_cc//cc:action_names.bzl", "ACTION_NAMES")
load(
    "@rules_cc//cc:cc_toolchain_config_lib.bzl",
    "feature",
    "flag_group",
    "flag_set",
)
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_info.bzl", "CcSharedLibraryInfo")
load(
    ":providers.bzl",
    "BUILD_FLAGS_FEATURE_NAME",
    "BuildFlagsInfo",
    "BuildFlagsListInfo",
    "ResponseFileContentInfo",
)

# Common attributes for all C++ macros that support build_flags().
BUILD_FLAGS_CC_MACRO_ATTRS = {
    "build_flags": attr.label_list(
        doc = "List of `build_flags()` targets.",
        providers = [BuildFlagsInfo],
        default = [],
    ),
    "disable_build_flags": attr.label_list(
        doc = "List of `build_flags()` targets whose flags should be excluded.",
        providers = [BuildFlagsInfo],
        default = [],
    ),
    # Bazel's `inherit_attrs` skips undocumented built-in `BaseRuleClasses`
    # attributes such as `aspect_hints`, so it must be declared explicitly on
    # symbolic macros that accept `aspect_hints` from callers.
    "aspect_hints": attr.label_list(
        doc = "Hints for aspects.",
    ),
}

# The set of valid "target_type" values for wrap_cc_macro_args_with_build_flags()
BUILD_FLAGS_CC_TARGET_TYPES = set(["cxx_common", "cxx_executable", "cxx_shared_library"])

# Constants used to identify the type of actions that require build flags.
# These are NOT the @rules_cc//cc:action_names.bzl names.
# LINT.IfChange(cc_action_kinds)
ACTION_KIND_COMPILE_COMMON = "compile_common"
ACTION_KIND_CPP_COMPILE = "cpp_compile"
ACTION_KIND_C_COMPILE = "c_compile"
ACTION_KIND_CPP_LINK = "cpp_link"

CC_ACTION_KINDS = [
    ACTION_KIND_COMPILE_COMMON,
    ACTION_KIND_CPP_COMPILE,
    ACTION_KIND_C_COMPILE,
    ACTION_KIND_CPP_LINK,
]
# LINT.ThenChange(//build/bazel/scripts/bazel_build_args.py:cc_action_kinds)

#############################################################################
#############################################################################
#####
#####    _final_cc_build_flags(), _compute_build_flags_for_cc_action() and
#####    _cc_response_file()
#####

_DynamicDepAdditionalInputsInfo = provider(
    doc = "Transitive `additional_inputs` for dynamic-only libraries exported by `cc_shared_library` targets.",
    fields = {
        "files": "depset[File]: Additional linker input files needed by dynamic-only libraries.",
    },
)

def _is_dynamic_only_linker_input(linker_input):
    if not linker_input.libraries or linker_input.user_link_flags:
        return False
    for lib in linker_input.libraries:
        if not ((lib.interface_library or lib.dynamic_library) and not (
            lib.static_library or lib.pic_static_library or lib.objects or lib.pic_objects
        )):
            return False
    return True

def _collect_dynamic_dep_additional_inputs_aspect_impl(target, ctx):
    direct_files = []
    transitive_depsets = []
    if CcSharedLibraryInfo in target and target[CcSharedLibraryInfo].linker_input:
        direct_files.extend(target[CcSharedLibraryInfo].linker_input.additional_inputs)
    linker_input_depsets = [
        dep[CcInfo].linking_context.linker_inputs
        for attr_name in ("deps", "roots")
        for dep in getattr(ctx.rule.attr, attr_name, [])
        if CcInfo in dep
    ]
    for li in depset(transitive = linker_input_depsets).to_list():
        if li.additional_inputs and _is_dynamic_only_linker_input(li):
            direct_files.extend(li.additional_inputs)
    for attr_name in ("dynamic_deps", "actual"):
        val = getattr(ctx.rule.attr, attr_name, None)
        if type(val) == "list":
            for dep in val:
                if _DynamicDepAdditionalInputsInfo in dep:
                    transitive_depsets.append(dep[_DynamicDepAdditionalInputsInfo].files)
        elif val != None and _DynamicDepAdditionalInputsInfo in val:
            transitive_depsets.append(val[_DynamicDepAdditionalInputsInfo].files)
    return [_DynamicDepAdditionalInputsInfo(
        files = depset(direct = direct_files, transitive = transitive_depsets),
    )]

_collect_dynamic_dep_additional_inputs_aspect = aspect(
    implementation = _collect_dynamic_dep_additional_inputs_aspect_impl,
    attr_aspects = ["dynamic_deps", "actual"],
    doc = """Collects `additional_inputs` of dynamic-only libraries exported via `CcSharedLibraryInfo`.

    Works around Bazel's `cc_shared_library` dropping `additional_inputs` when copying
    `precompiled_only_dynamic_libraries` into `CcSharedLibraryInfo.linker_input`.
    This lives in `build_flags/cc.bzl` rather than a `@rules_cc` vendor patch so it
    remains compatible with out-of-tree `@fuchsia_rules_common` / Bazel SDK consumers
    that do not carry Fuchsia's in-tree `@rules_cc` patches; note that it therefore
    covers only `build_flags`-wrapped targets, not raw `cc_binary` or
    `cc_shared_library` `dynamic_deps` consumers.
    """,
)

def _final_cc_build_flags_impl(ctx):
    # Compute the default build_flags + the target-specific ones first.
    build_flags_infos = []
    use_default_build_flags = ctx.attr._use_default_build_flags[BuildSettingInfo].value
    toolchain = ctx.toolchains["@fuchsia_rules_common//build_flags:toolchain_type"]
    if use_default_build_flags:
        if not toolchain:
            fail("@fuchsia_rules_common//build_flags:use_default_build_flags is True, but no @fuchsia_rules_common//build_flags:toolchain_type toolchain is registered.")
        target_type = ctx.attr.target_type
        if target_type == "cxx_common":
            build_flags_infos.extend(toolchain.default_flags.cxx_common_infos)
        elif target_type == "cxx_executable":
            build_flags_infos.extend(toolchain.default_flags.cxx_common_infos)
            build_flags_infos.extend(toolchain.default_flags.cxx_executable_infos)
        elif target_type == "cxx_shared_library":
            build_flags_infos.extend(toolchain.default_flags.cxx_common_infos)
            build_flags_infos.extend(toolchain.default_flags.cxx_shared_library_infos)
        else:
            # Should never happen due to the 'values' list for the "target_type" attribute definition.
            fail("Invalid target_type {}".format(target_type))

    build_flags_infos += [target[BuildFlagsInfo] for target in ctx.attr.build_flags]

    # De-deduplicate and remove entries from disabled_build_flags
    disabled_labels = [target[BuildFlagsInfo].label for target in ctx.attr.disable_build_flags]
    known_labels = set(disabled_labels)

    final_infos = []
    for info in build_flags_infos:
        if info.label not in known_labels:
            known_labels.add(info.label)
            final_infos.append(info)

    if ctx.attr.target_type != "cxx_common":
        all_link_files = []
        for info in final_infos:
            all_link_files.extend(info.link_inputs)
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
        if ctx.attr.target_type == "cxx_executable":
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
        merged_cc_info = cc_common.merge_cc_infos(
            direct_cc_infos = cc_infos,
            cc_infos = cc_infos,
        )

        # cc_shared_library cannot accept :<name>.final_build_flags in `deps`,
        # and `additional_linker_inputs` ignores `CcInfo(linking_context)`.
        # When `include_link_deps = True`, serialize `link_deps` into
        # `extra_cpp_link_items` / `extra_cpp_link_flags` and add `link_dep_files`
        # to `DefaultInfo.files` so `additional_linker_inputs` stages them.
        # Keep this gated on `include_link_deps` so `cc_binary` (which also puts
        # :<name>.final_build_flags in `additional_linker_inputs` for `link_inputs`)
        # does not stage unused PIC static archives alongside non-PIC archives.
        # See "Supporting `cc_shared_library()` targets" in build_flags/README.md.
        if ctx.attr.include_link_deps:
            extra_cpp_link_items, extra_cpp_link_flags, link_dep_files = _compute_link_deps_flags(
                ctx.label,
                merged_cc_info.linking_context,
                ctx.attr.existing_deps,
                ctx.attr.existing_dynamic_deps,
            )
            all_link_files.extend(link_dep_files)
        else:
            extra_cpp_link_items = []
            extra_cpp_link_flags = []
        dynamic_dep_additional_inputs = [
            dep[_DynamicDepAdditionalInputsInfo].files
            for dep in ctx.attr.existing_dynamic_deps
            if _DynamicDepAdditionalInputsInfo in dep
        ]
        link_inputs = depset(all_link_files, transitive = dynamic_dep_additional_inputs)
        cc_info = CcInfo(linking_context = merged_cc_info.linking_context)
        runfiles = ctx.runfiles().merge_all(runfiles_list)
    else:
        link_inputs = depset()
        cc_info = CcInfo()
        runfiles = ctx.runfiles()
        extra_cpp_link_items = []
        extra_cpp_link_flags = []

    return [
        DefaultInfo(files = link_inputs, runfiles = runfiles),
        BuildFlagsListInfo(
            infos = final_infos,
            extra_cpp_link_flags = extra_cpp_link_flags,
            extra_cpp_link_items = extra_cpp_link_items,
        ),
        cc_info,
    ]

_final_cc_build_flags = rule(
    implementation = _final_cc_build_flags_impl,
    doc = "Provides the final ordered list of BuildFlagsInfo values. This is used " +
          "to generate response files for different C++ action types.",
    provides = [BuildFlagsListInfo, CcInfo],
    attrs = {
        "build_flags": attr.label_list(
            doc = "List of `build_flags()` targets.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
        "disable_build_flags": attr.label_list(
            doc = "List of `build_flags()` targets whose flags should be excluded.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
        "target_type": attr.string(
            doc = "The type of target being wrapped.",
            mandatory = True,
            values = list(BUILD_FLAGS_CC_TARGET_TYPES),
        ),
        # `include_link_deps` and `existing_deps` exist because
        # cc_shared_library cannot accept :<name>.final_build_flags in `deps`,
        # requiring manual link-response-file serialization and deduplication
        # against `deps` and `dynamic_deps` (see "Supporting
        # `cc_shared_library()` targets" in build_flags/README.md).
        # `existing_dynamic_deps` is also populated for all linking targets so
        # `_collect_dynamic_dep_additional_inputs_aspect` stages dynamic-only
        # stub `additional_inputs` dropped by `cc_shared_library`.
        "include_link_deps": attr.bool(
            doc = "Whether to serialize BuildFlagsInfo.link_deps into extra_cpp_link_items/extra_cpp_link_flags and DefaultInfo.files (for cc_shared_library, where :<name>.final_build_flags cannot be passed in deps).",
            default = False,
        ),
        "existing_deps": attr.label_list(
            doc = "Existing deps on the wrapped cc_shared_library target so manually serialized link_deps do not duplicate libraries linked via deps.",
            providers = [CcInfo],
            default = [],
        ),
        "existing_dynamic_deps": attr.label_list(
            doc = "Existing dynamic_deps on the wrapped linking target so manually serialized link_deps do not re-bundle libraries exported via dynamic_deps, and so additional_inputs of dynamic-only stubs exported by cc_shared_library are staged in the link sandbox.",
            providers = [CcSharedLibraryInfo],
            aspects = [_collect_dynamic_dep_additional_inputs_aspect],
            default = [],
        ),
        "_use_default_build_flags": attr.label(
            default = "@fuchsia_rules_common//build_flags:use_default_build_flags",
            providers = [BuildSettingInfo],
        ),
    },

    # Used to find the list of default build_flags() per target type.
    # See @fuchsia_rules_common//build_flags:{host,fuchsia}_default_build_flags_toolchain
    # for exact definitions. This must be optional because OOT SDK projects
    # will not register these toolchains in their top-level MODULE.bazel file.
    # This is ok, as build_flags() are only available within the Fuchsia source tree.
    toolchains = [
        config_common.toolchain_type(
            "@fuchsia_rules_common//build_flags:toolchain_type",
            mandatory = False,
        ),
    ],
)

def _compute_build_flags_for_cc_action(build_flags_infos, action_kind):
    """Compute the list of build flags for a given action kind.

    Args:
        build_flags_infos: A list of BuildFlagsInfo providers.
        action_kind: The kind of action to compute build flags for.
          Must be one of the ACTION_KIND_XXX constants defined in this module.

    Returns:
        A string list containing the build flags for the given action kind.
    """
    result = []
    if action_kind == ACTION_KIND_COMPILE_COMMON:
        # NOTE: The GN toolchain definition in clang_toolchain() uses
        # {{defines}} {{include_dirs}} {{cflags}} for C, C++, and assembly (.s/.S).
        for info in build_flags_infos:
            result.extend(["-D{}".format(define) for define in info.defines])
        for info in build_flags_infos:
            result.extend(["-I{}".format(include_dir) for include_dir in info.include_dirs])
        for info in build_flags_infos:
            result.extend(info.cflags)
    elif action_kind == ACTION_KIND_CPP_COMPILE:
        for info in build_flags_infos:
            result.extend(info.cflags_cc)
    elif action_kind == ACTION_KIND_C_COMPILE:
        for info in build_flags_infos:
            result.extend(info.cflags_c)
    elif action_kind == ACTION_KIND_CPP_LINK:
        for info in build_flags_infos:
            result.extend(["-L{}".format(lib_dir) for lib_dir in info.lib_dirs])
            result.extend(info.ldflags)
    else:
        fail("Unsupported C++ action kind {}, must be one of: {}".format(
            action_kind,
            ", ".join(CC_ACTION_KINDS),
        ))
    return result

def _compute_link_deps_flags(target_label, linking_context, existing_deps, existing_dynamic_deps):
    """Serialize link_deps for cc_shared_library link response files.

    Because cc_shared_library cannot accept :<name>.final_build_flags in `deps`,
    linker inputs from BuildFlagsInfo.link_deps must be injected via
    `user_link_flags`, bypassing cc_shared_library's native deduplication and PIC
    checks. This helper deduplicates against `existing_deps` (`deps`) and
    `existing_dynamic_deps` (including transitive `dynamic_deps` and `exports`)
    so shared libraries do not get duplicate symbols or re-bundle exported
    libraries, and validates that static archives have PIC variants. See
    "Supporting `cc_shared_library()` targets" in build_flags/README.md.
    """
    if not linking_context.linker_inputs:
        return [], [], []

    already_linked_owners = {}
    already_linked_files = {}
    for dep in existing_deps:
        for li in dep[CcInfo].linking_context.linker_inputs.to_list():
            already_linked_owners[str(li.owner)] = True
            for lib in li.libraries:
                for f in (
                    lib.pic_static_library,
                    lib.static_library,
                    lib.interface_library,
                    lib.dynamic_library,
                ) + tuple(lib.pic_objects or ()) + tuple(lib.objects or ()):
                    if f:
                        already_linked_files[f] = True

    # Inspect exports and direct linker inputs across direct and transitive
    # dynamic_deps. Note that CcSharedLibraryInfo.link_once_static_libs
    # (libraries privately linked into an upstream DSO without being exported)
    # is intentionally neither skipped nor rejected: link_deps models per-DSO
    # hidden runtime archives (like GN's toolchain_variant.link_deps) that each
    # shared library links independently without linkable_more_than_once tags.
    for dyn_dep in existing_dynamic_deps:
        dyn_info = dyn_dep[CcSharedLibraryInfo]
        for entry in [dyn_info] + dyn_info.dynamic_deps.to_list():
            for exp in entry.exports:
                already_linked_owners[exp] = True
            if entry.linker_input:
                already_linked_owners[str(entry.linker_input.owner)] = True
                for lib in entry.linker_input.libraries:
                    for f in (
                        lib.pic_static_library,
                        lib.static_library,
                        lib.interface_library,
                        lib.dynamic_library,
                    ) + tuple(lib.pic_objects or ()) + tuple(lib.objects or ()):
                        if f:
                            already_linked_files[f] = True

    items = []
    flags = []
    link_files = []
    for li in linking_context.linker_inputs.to_list():
        if str(li.owner) in already_linked_owners:
            continue
        for lib in li.libraries:
            # Replicate cc_shared_library's PIC requirement when bypassing native linking.
            if lib.static_library and not lib.pic_static_library and not (lib.interface_library or lib.dynamic_library or lib.pic_objects):
                fail(
                    "In {}, link_deps library {} provides only a non-PIC static archive ({}), which cannot be linked into cc_shared_library.".format(
                        target_label,
                        li.owner,
                        lib.static_library.short_path,
                    ),
                )
            lib_file = lib.pic_static_library or lib.interface_library or lib.dynamic_library
            if lib_file and lib_file not in already_linked_files:
                already_linked_files[lib_file] = True
                link_files.append(lib_file)
                if lib.pic_static_library and lib.alwayslink:
                    # build_flags() is Fuchsia in-tree only (Linux and Fuchsia
                    # hosts/targets), which all use ELF/ld.lld semantics.
                    items.extend(["-Wl,--whole-archive", lib_file, "-Wl,--no-whole-archive"])
                    flags.extend(["-Wl,--whole-archive", lib_file.path, "-Wl,--no-whole-archive"])
                else:
                    items.append(lib_file)
                    flags.append(lib_file.path)
            elif lib.pic_objects:
                # Bazel 8's _PRIVATE_STARLARKIFICATION_ALLOWLIST gates
                # cc_common.create_library_to_link(pic_objects=...), so only
                # internal @rules_cc targets (e.g. with supports_start_end_lib)
                # can reach this branch without pic_static_library. Preserve
                # lazy-linking semantics unless alwayslink is set.
                new_objs = []
                for obj in lib.pic_objects:
                    if obj not in already_linked_files:
                        already_linked_files[obj] = True
                        link_files.append(obj)
                        new_objs.append(obj)
                if new_objs:
                    if not lib.alwayslink:
                        items.append("-Wl,--start-lib")
                        flags.append("-Wl,--start-lib")
                    for obj in new_objs:
                        items.append(obj)
                        flags.append(obj.path)
                    if not lib.alwayslink:
                        items.append("-Wl,--end-lib")
                        flags.append("-Wl,--end-lib")
            elif lib.objects:
                fail(
                    "In {}, link_deps library {} provides only non-PIC objects ({}), which cannot be linked into cc_shared_library.".format(
                        target_label,
                        li.owner,
                        lib.objects[0].short_path,
                    ),
                )
        link_files.extend(li.additional_inputs)
        items.extend(li.user_link_flags)
        flags.extend(li.user_link_flags)
    return items, flags, link_files

def _cc_response_file_internal_impl(ctx):
    list_info = ctx.attr.final_build_flags[BuildFlagsListInfo]
    flags = list(_compute_build_flags_for_cc_action(list_info.infos, ctx.attr.action_kind))
    extra_items = []
    extra_flags = []
    if ctx.attr.action_kind == ACTION_KIND_CPP_LINK:
        extra_items = getattr(list_info, "extra_cpp_link_items", None) or []
        extra_flags = getattr(list_info, "extra_cpp_link_flags", None) or []

    output = ctx.actions.declare_file(ctx.label.name)
    args = ctx.actions.args()
    args.set_param_file_format("shell")
    args.add_all(flags)
    if extra_items:
        # File items keep execution-time path mapping in RBE sandboxes.
        args.add_all(extra_items)
    ctx.actions.write(output, args)

    # Ensure the response files are part of the compiler sandbox by
    # making them available through the CcInfo provider. A cleaner way
    # would be to use additional_compiler_inputs, but this attribute is
    # only available from Bazel 9.1. See TODO(https://fxbug.dev/1650836)
    # and related comment below in wrap_cc_rule_with_build_flags().
    compilation_context = cc_common.create_compilation_context(
        headers = depset([output]),
    )
    return [
        DefaultInfo(files = depset([output])),
        CcInfo(compilation_context = compilation_context),
        ResponseFileContentInfo(
            files = {output.path: flags + list(extra_flags)},
            env_files = {},
        ),
    ]

_cc_response_file_internal = rule(
    doc = "Generate a response file containing build flags for a given C++ action kind.",
    implementation = _cc_response_file_internal_impl,
    provides = [CcInfo, ResponseFileContentInfo],
    attrs = {
        "action_kind": attr.string(
            doc = "The kind of C++ action to generate build flags for.",
            mandatory = True,
            values = CC_ACTION_KINDS,
        ),
        "final_build_flags": attr.label(
            doc = "A _final_cc_build_flags() target label.",
            mandatory = True,
            providers = [BuildFlagsListInfo],
        ),
    },
)

def _cc_response_file(target_name, action_kind, final_build_flags, testonly):
    """Generate a new response file containing build_flags() flags for a given action kind.

    Args:
        target_name: Name of the wrapped target that will use the response file.
        action_kind: The kind of C++ action to generate a response file for.
        final_build_flags: The label of a _final_cc_build_flags() target to use.
        testonly: Whether the response file target should be testonly.

    Returns:
        The label of the new response file target.
    """
    name = "{}.{}.build_flags".format(target_name, action_kind)
    _cc_response_file_internal(
        name = name,
        action_kind = action_kind,
        final_build_flags = final_build_flags,
        tags = ["manual"],
        testonly = testonly,
    )
    return name

#############################################################################
#############################################################################
#####
#####    wrap_cc_macro_args_with_build_flags()
#####

# The BUILD_FLAGS_FEATURE_NAME feature (defined in providers.bzl) is used by the
# C++ toolchain to add all flags corresponding to the default build_flags() list.
# It is disabled explicitly by wrap_cc_macro_args_with_build_flags() to make
# 'disable_build_flags' work properly when it references a default build_flags()
# label.

def wrap_cc_macro_args_with_build_flags(
        *,
        kwargs,
        name,
        cc_rule_name,
        build_flags,
        disable_build_flags,
        target_type):
    """Wrap the keyword arguments of a given `cc_xxx()` wrapping macro.

    This is useful in macros that need to wrap regular `cc_xxx()` rules
    to add support for `build_flags` and `disable_build_flags`.

    IMPORTANT: The input 'kwargs' must include all attributes supported by the
    wrapped `cc_xxx()` rule for the wrapping to work correctly.

    Example usage:
        ```
        def my_cc_library(
            name,
            build_flags = [],
            disable_build_flags = [],
            **kwargs,
        ):
            new_kwargs = wrap_cc_macro_args_with_build_flags(
                kwargs = kwargs,
                name = name,
                cc_rule_name = "cc_library",
                build_flags = build_flags,
                disable_build_flags = disable_build_flags,
                target_type = "common",
            )

            cc_library(
                name = name,
                **new_kwargs,
            )
        ```

    Args:
       kwargs: (dict) Keyword-argument dictionary of wrapper macro.
       name: (string) Target name
       cc_rule_name: (string) Name of wrapped cc_xxxx() rule (e.g. "cc_binary",
          "cc_library", "cc_shared_library").
       build_flags: (list[label]) List of build_flags() labels.
       disable_build_flags: (list[label]) List of build_flags() labels to disable.
       target_type: (string) The type of target being wrapped, must
          be one of "cxx_common", "cxx_executable" or "cxx_shared_library".
    Returns:
       (dict) A new keyword-argument with updated values.
    """

    if target_type not in BUILD_FLAGS_CC_TARGET_TYPES:
        fail("Invalid target_type value ({}), should be one of: {}".format(
            target_type,
            ", ".join(BUILD_FLAGS_CC_TARGET_TYPES),
        ))

    # NOTE: The following is commented out because build_flags and disable_build_flags are
    # configurable attributes, their default value is something like
    # select({"//conditions:default": []}) and there is no way to look
    # inside the select() statement to exit early if nothing is selected.
    #
    #if not build_flags and not disable_build_flags: return kwargs

    testonly = kwargs.get("testonly", False)

    # Compute the final set of build flags for this target.
    final_build_flags_name = name + ".final_build_flags"
    is_cc_shared_library = (cc_rule_name == "cc_shared_library")
    dynamic_deps = kwargs.get("dynamic_deps")
    _final_cc_build_flags(
        name = final_build_flags_name,
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        target_type = target_type,
        include_link_deps = is_cc_shared_library,
        existing_deps = (kwargs.get("deps") or []) if is_cc_shared_library else [],
        existing_dynamic_deps = [] if (target_type == "cxx_common" or dynamic_deps == None) else dynamic_deps,
        tags = ["manual"],
        testonly = testonly,
    )

    result = dict(kwargs)

    # Ensure the special BUILD_FLAGS_FEATURE_NAME feature is disabled, since this wrapping
    # will add all the default flags, while removing the disabled ones.
    result["features"] = (kwargs.get("features") or []) + ["-{}".format(BUILD_FLAGS_FEATURE_NAME)]

    # Only generate and apply linker flags for targets that actually link (executables and shared libraries)
    if target_type != "cxx_common":
        link_response_name = _cc_response_file(
            target_name = name,
            action_kind = ACTION_KIND_CPP_LINK,
            final_build_flags = final_build_flags_name,
            testonly = testonly,
        )
        result["additional_linker_inputs"] = (kwargs.get("additional_linker_inputs") or []) + [
            ":" + link_response_name,
            ":" + final_build_flags_name,
        ]
        if cc_rule_name == "cc_shared_library":
            # @rules_cc's cc_shared_library rule links existing cc_library deps
            # without compiling sources of its own. It accepts custom linker
            # options via user_link_flags (rather than linkopts) and enforces
            # export/ownership constraints on deps, so final_build_flags_name
            # cannot be added to deps. Instead, final_build_flags_name is added
            # to additional_linker_inputs while link_response_name forwards
            # link_deps library paths and user_link_flags (via
            # _final_cc_build_flags(include_link_deps=True)). See "Supporting
            # `cc_shared_library()` targets" in build_flags/README.md.
            result["user_link_flags"] = ["@$(execpath :{})".format(link_response_name)] + (kwargs.get("user_link_flags") or [])
            return result

        result["linkopts"] = ["@$(execpath {})".format(link_response_name)] + (kwargs.get("linkopts") or [])

    common_response_name = _cc_response_file(
        target_name = name,
        action_kind = ACTION_KIND_COMPILE_COMMON,
        final_build_flags = final_build_flags_name,
        testonly = testonly,
    )

    cxx_response_name = _cc_response_file(
        target_name = name,
        action_kind = ACTION_KIND_CPP_COMPILE,
        final_build_flags = final_build_flags_name,
        testonly = testonly,
    )

    conly_response_name = _cc_response_file(
        target_name = name,
        action_kind = ACTION_KIND_C_COMPILE,
        final_build_flags = final_build_flags_name,
        testonly = testonly,
    )

    # Place common_response_name (defines, include_dirs, cflags) at the start of
    # `copts` so that:
    # 1) Assembly actions (`assemble` and `preprocess_assemble`, which only
    #    receive `copts`) get all common compile flags without receiving C/C++-only
    #    flags (`cflags_c` / `cflags_cc`), and
    # 2) Target-specific `copts` appear after default warning/optimization `cflags`
    #    on the compiler command line.
    result["copts"] = ["@$(execpath {})".format(common_response_name)] + (kwargs.get("copts") or [])
    result["cxxopts"] = ["@$(execpath {})".format(cxx_response_name)] + (kwargs.get("cxxopts") or [])
    result["conlyopts"] = ["@$(execpath {})".format(conly_response_name)] + (kwargs.get("conlyopts") or [])

    # TODO(https://fxbug.dev/1650836). Use "additional_compiler_inputs" when Bazel 9.1 or higher
    # is used (Fuchsia hasn't upgraded yet). In the meantime, the workaround is to export CcInfo
    # providers from the response file targets and add them to 'deps'.
    # Also attach final_build_flags_name unconditionally so BuildFlagsLabelsInfo
    # inspection works consistently across all target types (cxx_common exports
    # an empty CcInfo()), and linking targets propagate CcInfo from link_deps.
    result["deps"] = (kwargs.get("deps") or []) + [
        ":" + common_response_name,
        ":" + cxx_response_name,
        ":" + conly_response_name,
        ":" + final_build_flags_name,
    ]

    return result

#############################################################################
#############################################################################
#####
#####    compute_cc_toolchain_feature_for_default_build_flags()
#####
#####

def compute_cc_toolchain_feature_for_default_build_flags(
        default_flags_set):
    """Compute a C++ toolchain feature() for default build_flags() labels.

    Args:
      default_flags_set: (DefaultBuildFlagsSetInfo) a set of lists of build flags by
        target type.

    Returns:
      A new Bazel feature() object, enabled by default, which injects the appropriate
      compiler and linker flags for different action types.
    """

    def define_flag_set(actions, flags):
        """Return a flag_set() for a simple list of flags and set of actions.

        Args:
           actions: (list[str]) list of C++ action names.
           flags: (list[str]) list of command-line flags. These are interpreted
                verbatim without any type of Make variable expansion.
        Returns:
           A new flag_set() value.
        """

        # NOTE: Bazel complains when using 'flag_group(flags = [])' hence
        # the need for the "... if flags else []" expression below.
        return flag_set(
            actions = actions,
            flag_groups = [
                flag_group(flags = flags),
            ] if flags else [],
        )

    common_compile_flags = _compute_build_flags_for_cc_action(
        default_flags_set.cxx_common_infos,
        ACTION_KIND_COMPILE_COMMON,
    )
    asm_compile_actions = [
        ACTION_NAMES.assemble,
        ACTION_NAMES.preprocess_assemble,
    ]
    conly_compile_flags = common_compile_flags + _compute_build_flags_for_cc_action(
        default_flags_set.cxx_common_infos,
        ACTION_KIND_C_COMPILE,
    )
    conly_compile_actions = [
        ACTION_NAMES.c_compile,
        ACTION_NAMES.objc_compile,
    ]
    cxx_compile_flags = common_compile_flags + _compute_build_flags_for_cc_action(
        default_flags_set.cxx_common_infos,
        ACTION_KIND_CPP_COMPILE,
    )
    cxx_compile_actions = [
        ACTION_NAMES.linkstamp_compile,
        ACTION_NAMES.cpp_compile,
        ACTION_NAMES.cpp_header_parsing,
        ACTION_NAMES.cpp_module_compile,
        ACTION_NAMES.cpp_module_codegen,
        ACTION_NAMES.lto_backend,
        ACTION_NAMES.clif_match,
    ]

    common_link_flags = _compute_build_flags_for_cc_action(
        default_flags_set.cxx_common_infos,
        ACTION_KIND_CPP_LINK,
    )
    shared_link_flags = common_link_flags + _compute_build_flags_for_cc_action(
        default_flags_set.cxx_shared_library_infos,
        ACTION_KIND_CPP_LINK,
    )
    shared_link_actions = [
        ACTION_NAMES.cpp_link_dynamic_library,
        ACTION_NAMES.cpp_link_nodeps_dynamic_library,
    ]

    exec_link_flags = common_link_flags + _compute_build_flags_for_cc_action(
        default_flags_set.cxx_executable_infos,
        ACTION_KIND_CPP_LINK,
    )
    exec_link_actions = [
        ACTION_NAMES.cpp_link_executable,
    ]

    flag_sets = []
    if common_compile_flags:
        flag_sets.append(define_flag_set(asm_compile_actions, common_compile_flags))
    if conly_compile_flags:
        flag_sets.append(define_flag_set(conly_compile_actions, conly_compile_flags))
    if cxx_compile_flags:
        flag_sets.append(define_flag_set(cxx_compile_actions, cxx_compile_flags))
    if shared_link_flags:
        flag_sets.append(define_flag_set(shared_link_actions, shared_link_flags))
    if exec_link_flags:
        flag_sets.append(define_flag_set(exec_link_actions, exec_link_flags))

    return feature(
        name = BUILD_FLAGS_FEATURE_NAME,
        enabled = True,
        flag_sets = flag_sets,
    )
