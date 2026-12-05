# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `built_cc_shared_library_import()`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_hint_info.bzl", "CcSharedLibraryHintInfo")

visibility("private")

_AspectHintsInfo = provider(
    doc = "Captures `aspect_hints` labels on the target under test.",
    fields = {
        "labels": "List of `Label`s from `ctx.rule.attr.aspect_hints`.",
    },
)

def _aspect_hints_collector_aspect_impl(_target, ctx):
    return [
        _AspectHintsInfo(
            labels = [hint.label for hint in ctx.rule.attr.aspect_hints],
        ),
    ]

_aspect_hints_collector_aspect = aspect(
    implementation = _aspect_hints_collector_aspect_impl,
)

def _built_cc_shared_library_import_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    default_files = target[DefaultInfo].files.to_list()
    default_files_basenames = [f.basename for f in default_files]
    asserts.equals(
        env,
        ctx.attr.expected_default_files_basenames,
        default_files_basenames,
    )

    default_runfiles = target[DefaultInfo].default_runfiles.files.to_list()
    runfiles_so_basenames = sorted(set([
        f.basename
        for f in default_runfiles
        if f.basename.endswith(".so")
    ]))
    asserts.equals(
        env,
        sorted(ctx.attr.expected_runfile_shared_libs),
        runfiles_so_basenames,
    )

    # Every file exposed in `DefaultInfo.files` must be the exact same `File`
    # object (and thus share `File.owner`) as in `default_runfiles` so passing
    # the target in `data` deduplicates cleanly during `fx_package()` packaging.
    default_runfiles_set = set(default_runfiles)
    for f in default_files:
        asserts.true(
            env,
            f in default_runfiles_set,
            "Expected DefaultInfo.files entry `%s` (owner `%s`) to be in default_runfiles" % (
                f.short_path,
                f.owner,
            ),
        )

    asserts.true(env, InstrumentedFilesInfo in target)
    asserts.true(env, CcSharedLibraryHintInfo in target)
    asserts.equals(
        env,
        ["cc_import", "deps"],
        target[CcSharedLibraryHintInfo].attributes,
    )
    asserts.equals(
        env,
        [hint.label for hint in ctx.attr.expected_aspect_hints],
        target[_AspectHintsInfo].labels,
    )

    cc_info = target[CcInfo]
    header_basenames = set([
        f.basename
        for f in cc_info.compilation_context.headers.to_list()
    ])
    for expected_hdr in ctx.attr.expected_headers:
        asserts.true(
            env,
            expected_hdr in header_basenames,
            "Expected header `%s` in compilation_context.headers, got %s" % (
                expected_hdr,
                sorted(header_basenames),
            ),
        )
    for unexpected_hdr in ctx.attr.unexpected_headers:
        asserts.false(
            env,
            unexpected_hdr in header_basenames,
            "Did not expect private header `%s` in compilation_context.headers" % unexpected_hdr,
        )

    defines = set(cc_info.compilation_context.defines.to_list())
    for expected_define in ctx.attr.expected_defines:
        asserts.true(
            env,
            expected_define in defines,
            "Expected define `%s` in compilation_context.defines, got %s" % (
                expected_define,
                sorted(defines),
            ),
        )

    linked_dynamic_basenames = []
    linked_interface_only_basenames = []
    additional_input_basenames = []

    # `to_list()` traverses `linker_inputs` in its declared `"topological"`
    # order (dependents before their dependencies).
    for linker_input in cc_info.linking_context.linker_inputs.to_list():
        asserts.equals(env, [], linker_input.user_link_flags)
        for additional_input in linker_input.additional_inputs:
            additional_input_basenames.append(additional_input.basename)
        for lib in linker_input.libraries:
            asserts.equals(env, None, lib.static_library)
            asserts.equals(env, None, lib.pic_static_library)
            asserts.equals(env, [], lib.objects)
            asserts.equals(env, [], lib.pic_objects)

            asserts.true(
                env,
                lib.dynamic_library != None or lib.interface_library != None,
            )
            if lib.dynamic_library != None:
                linked_dynamic_basenames.append(lib.dynamic_library.basename)
            elif lib.interface_library != None:
                linked_interface_only_basenames.append(lib.interface_library.basename)

    # `asserts.equals()` checks element-by-element list equality, enforcing both
    # the exact set of forwarded shared libraries and their topological order.
    asserts.equals(
        env,
        ctx.attr.expected_linked_shared_libs_in_topological_order,
        linked_dynamic_basenames,
    )
    asserts.equals(
        env,
        ctx.attr.expected_linked_interface_only_libs,
        linked_interface_only_basenames,
    )
    asserts.equals(
        env,
        sorted(ctx.attr.expected_additional_inputs),
        sorted(additional_input_basenames),
    )

    return analysistest.end(env)

built_cc_shared_library_import_info_test = analysistest.make(
    _built_cc_shared_library_import_info_test_impl,
    doc = "Verifies `DefaultInfo`, `CcInfo`, `InstrumentedFilesInfo`, `CcSharedLibraryHintInfo`, and `aspect_hints` of a `built_cc_shared_library_import()` target.",
    attrs = {
        "expected_additional_inputs": attr.string_list(
            doc = "Expected `additional_inputs` basenames preserved on purely dynamic `LinkerInput`s.",
            default = [],
        ),
        "expected_aspect_hints": attr.label_list(
            doc = "Expected labels forwarded via `aspect_hints`.",
            default = [],
        ),
        "expected_default_files_basenames": attr.string_list(
            doc = "Expected `DefaultInfo.files` basenames.",
            default = [],
        ),
        "expected_defines": attr.string_list(
            doc = "Defines that must appear in `CcInfo.compilation_context.defines`.",
            default = [],
        ),
        "expected_runfile_shared_libs": attr.string_list(
            doc = "Expected `.so` basenames in `DefaultInfo.default_runfiles`.",
            mandatory = True,
        ),
        "expected_headers": attr.string_list(
            doc = "Header basenames that must appear in `CcInfo.compilation_context.headers`.",
            default = [],
        ),
        "unexpected_headers": attr.string_list(
            doc = "Private header basenames that must not leak into `CcInfo.compilation_context.headers`.",
            default = [],
        ),
        "expected_linked_shared_libs_in_topological_order": attr.string_list(
            doc = "Expected `.so` basenames in `CcInfo.linking_context` in topological order (dependents before their dependencies).",
            mandatory = True,
        ),
        "expected_linked_interface_only_libs": attr.string_list(
            doc = "Expected interface-only (`dynamic_library == None`) basenames in `CcInfo.linking_context`.",
            default = [],
        ),
    },
    extra_target_under_test_aspects = [_aspect_hints_collector_aspect],
)
