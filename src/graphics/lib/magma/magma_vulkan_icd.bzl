# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining Magma Vulkan ICD shared libraries."""

load("@fuchsia_build_info//:args.bzl", "warn_on_sdk_changes")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_hint_info.bzl", "CcSharedLibraryHintInfo")
load("//build/bazel/config/derived:compilation_modes.bzl", "is_debug")
load("//build/bazel/rules/cc:fx_cc_shared_library.bzl", "fx_cc_shared_library")
load(
    "//build/bazel/rules/cc:imported_symbols.bzl",
    "extract_imported_symbols",
    "verify_imported_symbols",
)

visibility([
    "//src/graphics/...",
    "//vendor/...",
])

def _magma_vulkan_icd_wrapper_impl(ctx):
    if ctx.attr.verification == None and ctx.target_platform_has_constraint(
        ctx.attr._fuchsia_constraint[platform_common.ConstraintValueInfo],
    ):
        fail("`imported_symbols_allowlist` must be provided when targeting Fuchsia.")

    shlib = ctx.attr.shared_library
    providers = [
        DefaultInfo(
            files = shlib[DefaultInfo].files,
            runfiles = shlib[DefaultInfo].default_runfiles,
        ),
        shlib[CcInfo],
        coverage_common.instrumented_files_info(
            ctx,
            dependency_attributes = ["shared_library"],
        ),
        CcSharedLibraryHintInfo(attributes = ["shared_library"]),
    ]
    if ctx.attr.verification != None:
        providers.append(OutputGroupInfo(
            _validation = ctx.attr.verification[DefaultInfo].files,
        ))
    return providers

_magma_vulkan_icd_wrapper = rule(
    doc = "Forwards the ICD shared library providers while running imported-symbol verification as a validation action.",
    implementation = _magma_vulkan_icd_wrapper_impl,
    attrs = {
        "shared_library": attr.label(
            doc = "The underlying `fx_cc_shared_library()` target.",
            providers = [CcInfo],
            mandatory = True,
        ),
        "verification": attr.label(
            doc = "Optional `verify_imported_symbols()` target.",
        ),
        "_fuchsia_constraint": attr.label(
            default = Label("@platforms//os:fuchsia"),
        ),
    },
    provides = [CcInfo, CcSharedLibraryHintInfo],
)

def _resolve_shared_lib_name(output_name):
    if output_name.endswith(".so"):
        return output_name
    if output_name.startswith("lib"):
        return output_name + ".so"
    return "lib" + output_name + ".so"

def _magma_vulkan_icd_impl(
        name,
        visibility,
        output_name,
        imported_symbols_allowlist,
        user_link_flags,
        additional_linker_inputs,
        aspect_hints,
        deprecation,
        tags,
        testonly,
        target_compatible_with,
        **kwargs):
    shared_lib_name = _resolve_shared_lib_name(output_name)
    subtarget_tags = (list(tags) if tags else [])
    if "manual" not in subtarget_tags:
        subtarget_tags.append("manual")

    version_script = Label("//src/graphics/lib/magma:scripts/libvulkan.version")
    resolved_user_link_flags = user_link_flags
    resolved_linker_inputs = additional_linker_inputs
    if not is_debug:
        resolved_user_link_flags = select({
            "@platforms//os:fuchsia": ["-Wl,--version-script=$(execpath //src/graphics/lib/magma:scripts/libvulkan.version)"],
            "//conditions:default": [],
        }) + resolved_user_link_flags
        resolved_linker_inputs = select({
            "@platforms//os:fuchsia": [version_script],
            "//conditions:default": [],
        }) + resolved_linker_inputs

    # TODO(https://fxbug.dev/592686226): Pass `exclude_toolchain_tags = ["instrumented"]`
    # once `fx_cc_shared_library()` supports it (matching `magma.gni`).
    shlib_name = name + "__shlib"
    fx_cc_shared_library(
        name = shlib_name,
        shared_lib_name = shared_lib_name,
        user_link_flags = resolved_user_link_flags,
        additional_linker_inputs = resolved_linker_inputs,
        aspect_hints = None,
        deprecation = None,
        tags = subtarget_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = ["//visibility:private"],
        **kwargs
    )

    verify_label = None
    if imported_symbols_allowlist != None:
        extract_name = name + "__extract_imported_symbols"
        extract_imported_symbols(
            name = extract_name,
            library = ":" + shlib_name,
            output_name = output_name + ".imported_symbols.list",
            tags = subtarget_tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
            visibility = ["//visibility:private"],
        )

        verify_name = name + "__verify_imported_symbols"
        verify_imported_symbols(
            name = verify_name,
            current = ":" + extract_name,
            allowlist = imported_symbols_allowlist,
            library_name = shared_lib_name,
            only_warn_on_changes = warn_on_sdk_changes,
            tags = subtarget_tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
            visibility = ["//visibility:private"],
        )
        verify_label = ":" + verify_name

    _magma_vulkan_icd_wrapper(
        name = name,
        shared_library = ":" + shlib_name,
        verification = verify_label,
        aspect_hints = aspect_hints,
        deprecation = deprecation,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

magma_vulkan_icd = macro(
    doc = """Defines a Magma Vulkan ICD shared library with optional imported-symbol verification.

    Bazel counterpart of `magma_vulkan_icd()` in
    //src/graphics/lib/magma/gnbuild/magma.gni.
    """,
    implementation = _magma_vulkan_icd_impl,
    inherit_attrs = fx_cc_shared_library,
    attrs = {
        "output_name": attr.string(
            doc = "Base name of the ICD shared library (matching GN `output_name`).",
            mandatory = True,
            configurable = False,
        ),
        "imported_symbols_allowlist": attr.label(
            doc = "Checked-in allowlist file of permitted imported symbols (required on Fuchsia).",
            allow_single_file = True,
            configurable = False,
        ),
        # Suppressed because `{name}__shlib` is private, so forwarding
        # `allow_use_in_gn = True` would create a private
        # `{name}__shlib.gn_outputs` target.
        "allow_use_in_gn": None,
        "shared_lib_name": None,
        "user_link_flags": attr.string_list(
            doc = "Linker flags passed when linking the ICD shared library.",
            default = [],
        ),
        "additional_linker_inputs": attr.label_list(
            doc = "Additional linker inputs passed when linking the ICD shared library.",
            allow_files = True,
            default = [],
        ),
        "tags": attr.string_list(
            doc = "Standard meaning.",
            default = [],
            configurable = False,
        ),
        "testonly": attr.bool(
            doc = "Standard meaning.",
            default = False,
            configurable = False,
        ),
    },
)
