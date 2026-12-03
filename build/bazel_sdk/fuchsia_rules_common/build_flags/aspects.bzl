# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Aspects for inspecting the build_flags() applied to a target."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load(":providers.bzl", "BuildFlagsListInfo")
load(":toolchain.bzl", "is_exec_configuration", "resolve_default_rust_build_flags")

BuildFlagsLabelsInfo = provider(
    doc = "The ordered list of build_flags() labels applied to a target.",
    fields = {
        "labels": """(list[Label]) Labels of the final BuildFlagsInfo values
            applied to the target, in order, after deduplication and removal
            of `disable_build_flags`.""",
    },
)

_RULES_RUST_RULE_KINDS = set([
    "rust_binary",
    "rust_binary_without_process_wrapper",
    "rust_cdylib_library",
    "rust_clippy",
    "rust_clippy_test",
    "rust_doc",
    "rust_doc_test",
    "rust_dylib_library",
    "rust_library",
    "rust_library_without_process_wrapper",
    "rust_proc_macro",
    "rust_static_library",
    "rust_static_library_without_process_wrapper",
    "rust_test",
    "rust_test_without_process_wrapper_test",
])

def _collect_build_flags_labels_aspect_impl(target, ctx):
    # Wrapper and transition boundary rules forward BuildFlagsLabelsInfo from their inner target,
    # whereas @rules_rust rules resolve their own flags (e.g. rust_test(crate = ...)).
    if ctx.rule.kind not in _RULES_RUST_RULE_KINDS:
        for attr_name in ("crate", "shared_library", "actual"):
            attr_val = getattr(ctx.rule.attr, attr_name, None)
            if not attr_val:
                continue
            targets = attr_val if type(attr_val) == "list" else [attr_val]
            for t in targets:
                if BuildFlagsLabelsInfo in t:
                    return [t[BuildFlagsLabelsInfo]]

    # Targets wrapped with build_flags() support attach :<name>.final_build_flags
    # in rustc_build_flags_target, deps, link_deps, or additional_linker_inputs.
    # deps is checked before additional_linker_inputs because cc_binary places
    # :<name>.final_build_flags in both, whereas cc_shared_library cannot take
    # it in deps and only attaches it to additional_linker_inputs (see
    # "Supporting `cc_shared_library()` targets" in build_flags/README.md).
    for attr_name in (
        "rustc_build_flags_target",
        "deps",
        "link_deps",
        "additional_linker_inputs",
    ):
        attr_val = getattr(ctx.rule.attr, attr_name, None)
        if not attr_val:
            continue
        targets = attr_val if type(attr_val) == "list" else [attr_val]
        lists = [t[BuildFlagsListInfo] for t in targets if BuildFlagsListInfo in t]
        if lists:
            if len(lists) != 1:
                fail("Expected exactly 1 target in {} providing BuildFlagsListInfo on {}, got {}".format(
                    attr_name,
                    target.label,
                    len(lists),
                ))
            return [
                BuildFlagsLabelsInfo(
                    labels = [info.label for info in lists[0].infos],
                ),
            ]

    # Fast-path compile-only or unwrapped Rust rules (which have no
    # .final_build_flags target in link_deps or flags attributes) query the
    # toolchain defaults directly. Fast-path executables and dylibs already
    # return above via link_deps.
    if ctx.rule.kind in _RULES_RUST_RULE_KINDS:
        use_default = ctx.attr._use_default_build_flags[BuildSettingInfo].value
        flags_toolchain = ctx.toolchains["@fuchsia_rules_common//build_flags:toolchain_type"]
        if use_default:
            if not flags_toolchain:
                fail("@fuchsia_rules_common//build_flags:use_default_build_flags is True, but no @fuchsia_rules_common//build_flags:toolchain_type toolchain is registered.")
            is_exec = is_exec_configuration(ctx)
            if ctx.rule.kind == "rust_proc_macro":
                target_type = "rust_proc_macro"
            elif ctx.rule.kind in ("rust_binary", "rust_test"):
                target_type = "rust_executable"
            elif ctx.rule.kind in ("rust_cdylib_library", "rust_dylib_library"):
                target_type = "rust_shared_library"
            else:
                target_type = "rust_common"
            final_infos = resolve_default_rust_build_flags(
                flags_toolchain.default_flags,
                target_type,
                is_exec = is_exec,
            )
            return [
                BuildFlagsLabelsInfo(
                    labels = [info.label for info in final_infos],
                ),
            ]
        return [BuildFlagsLabelsInfo(labels = [])]

    fail("Expected BuildFlagsListInfo or build_flags toolchain on {}".format(target.label))

collect_build_flags_labels_aspect = aspect(
    doc = """Collects the final build_flags() labels applied to a target.

    Provides BuildFlagsLabelsInfo from the target's build_flags provider (in
    `deps`, `additional_linker_inputs`, or Rust flags attributes) or toolchain
    defaults.
    """,
    implementation = _collect_build_flags_labels_aspect_impl,
    provides = [BuildFlagsLabelsInfo],
    attr_aspects = ["crate", "shared_library", "actual"],
    attrs = {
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
