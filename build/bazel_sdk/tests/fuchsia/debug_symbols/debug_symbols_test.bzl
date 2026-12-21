# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Fuchsia Debug Symbols support."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_sdk//:generated_constants.bzl", sdk_constants = "constants")
load("@rules_cc//cc/toolchains:cc_toolchain.bzl", "cc_toolchain")
load("@rules_fuchsia//common:toolchains/clang/toolchain_utils.bzl", "empty_cc_toolchain_config")
load(
    "@rules_fuchsia//fuchsia/private:fuchsia_debug_symbols.bzl",
    "fuchsia_debug_symbols",
    "fuchsia_unstripped_binary",
)
load(
    "@rules_fuchsia//fuchsia_rules_common/debug_symbols:debug_symbols.bzl",
    "STRIP_RESOURCES_ATTRS",
    "find_and_process_unstripped_binaries",
    "fuchsia_collect_all_debug_symbols_infos_aspect",
    "strip_resources",
    "transform_collected_debug_symbols_infos",
)
load(
    "@rules_fuchsia//fuchsia_rules_common/debug_symbols:providers.bzl",
    "FuchsiaCollectedUnstrippedBinariesInfo",
    "FuchsiaDebugSymbolInfo",
)
load("//test_utils:make_file.bzl", "make_fake_package", "make_file")

def _top_level_target_impl(ctx):
    return transform_collected_debug_symbols_infos(
        ctx.attr.deps,
        ctx.attr.dep,
    )

_top_level_target = rule(
    implementation = _top_level_target_impl,
    attrs = {
        "deps": attr.label_list(aspects = [fuchsia_collect_all_debug_symbols_infos_aspect]),
        "dep": attr.label(aspects = [fuchsia_collect_all_debug_symbols_infos_aspect]),
    },
)

def _debug_symbols_collection_test_impl(ctx):
    env = analysistest.begin(ctx)

    target_under_test = analysistest.target_under_test(env)

    asserts.true(
        env,
        FuchsiaDebugSymbolInfo in target_under_test,
        "target does not contain FuchsiaDebugSymbolInfo",
    )

    converted_build_ids = {}
    for key, build_id_dirs in target_under_test[FuchsiaDebugSymbolInfo].build_id_dirs_mapping.items():
        if type(key) == "File":
            source_search_root = key.short_path
        else:
            source_search_root = key

        converted_build_ids[source_search_root] = [f.short_path for f in build_id_dirs.to_list()]

    expected = json.decode(ctx.attr.expected_build_id_dirs)
    asserts.equals(
        env,
        expected,
        converted_build_ids,
        msg = "{} failed to match debug symbol infos:".format(ctx.label.name),
    )

    return analysistest.end(env)

debug_symbols_collection_test = analysistest.make(
    _debug_symbols_collection_test_impl,
    attrs = {
        "expected_build_id_dirs": attr.string(
            doc = """A json string of { string -> [ string ]} mappings.

            The string values should represent the result of calling short_path
            on the File objects in the build_id_dirs depset.
        """,
        ),
    },
)

def _make_files(filenames):
    for f in filenames:
        make_file(
            name = f,
            filename = f,
            content = "",
        )

def _test_debug_symbols_collection():
    # Test that an empty debug symbols info is returned when no deps have debug
    # symbols
    _top_level_target(
        name = "empty_deps",
    )

    debug_symbols_collection_test(
        name = "test_empty_deps",
        target_under_test = ":empty_deps",
        expected_build_id_dirs = "{}",
    )

    # Test that a single dep works
    _make_files(["single_dep_root", "single_dep_build_dir"])

    fuchsia_debug_symbols(
        name = "single_dep_debug_symbols",
        source_search_root = ":single_dep_root",
        build_id_dirs = [":single_dep_build_dir"],
    )

    _top_level_target(
        name = "single_dep",
        dep = ":single_dep_debug_symbols",
    )

    debug_symbols_collection_test(
        name = "test_single_dep",
        target_under_test = ":single_dep",
        expected_build_id_dirs = """
        {
            "fuchsia/debug_symbols/single_dep_root": ["fuchsia/debug_symbols/single_dep_build_dir"]
        }
        """,
    )

    # Test that we can have nested aspects
    _top_level_target(
        name = "nested_top_level",
        dep = ":single_dep",
    )

    debug_symbols_collection_test(
        name = "test_nested_aspects_works",
        target_under_test = ":nested_top_level",
        expected_build_id_dirs = """
        {
            "fuchsia/debug_symbols/single_dep_root": ["fuchsia/debug_symbols/single_dep_build_dir"]
        }
        """,
    )

    # Test that label_lists work
    _make_files(["multi_dep_root", "multi_dep_build_dir_1", "multi_dep_build_dir_2"])

    fuchsia_debug_symbols(
        name = "multi_deps_debug_symbols_1",
        source_search_root = ":multi_dep_root",
        build_id_dirs = [":multi_dep_build_dir_1"],
    )

    fuchsia_debug_symbols(
        name = "multi_deps_debug_symbols_2",
        source_search_root = ":multi_dep_root",
        build_id_dirs = [":multi_dep_build_dir_2"],
    )

    _top_level_target(
        name = "multi_deps",
        deps = [
            ":multi_deps_debug_symbols_1",
            ":multi_deps_debug_symbols_2",
        ],
    )

    debug_symbols_collection_test(
        name = "test_label_list_works",
        target_under_test = ":multi_deps",
        expected_build_id_dirs = """
        {
            "fuchsia/debug_symbols/multi_dep_root": [
                "fuchsia/debug_symbols/multi_dep_build_dir_1",
                "fuchsia/debug_symbols/multi_dep_build_dir_2"
            ]
        }
        """,
    )

    # Test that all attributes set will merge correctly
    _make_files(["all_attrs_root_1", "all_attrs_root_2", "all_attrs_root_3", "all_attrs_build_dir_1", "all_attrs_build_dir_2", "all_attrs_build_dir_3"])

    fuchsia_debug_symbols(
        name = "all_attrs_debug_symbols_1",
        source_search_root = ":all_attrs_root_1",
        build_id_dirs = [":all_attrs_build_dir_1"],
    )

    fuchsia_debug_symbols(
        name = "all_attrs_debug_symbols_2",
        source_search_root = ":all_attrs_root_2",
        build_id_dirs = [":all_attrs_build_dir_2"],
    )

    fuchsia_debug_symbols(
        name = "all_attrs_debug_symbols_3",
        source_search_root = ":all_attrs_root_3",
        build_id_dirs = [":all_attrs_build_dir_3", ":all_attrs_build_dir_1"],
    )

    _top_level_target(
        name = "all_attrs",
        deps = [
            ":all_attrs_debug_symbols_1",
            ":all_attrs_debug_symbols_2",
            ":all_attrs_debug_symbols_3",
        ],
    )

    debug_symbols_collection_test(
        name = "test_label_merge_all_attrs_works",
        target_under_test = ":all_attrs",
        expected_build_id_dirs = """
        {
            "fuchsia/debug_symbols/all_attrs_root_1": [
                "fuchsia/debug_symbols/all_attrs_build_dir_1"
            ],
            "fuchsia/debug_symbols/all_attrs_root_2": [
                "fuchsia/debug_symbols/all_attrs_build_dir_2"
            ],
            "fuchsia/debug_symbols/all_attrs_root_3": [
                "fuchsia/debug_symbols/all_attrs_build_dir_3",
                "fuchsia/debug_symbols/all_attrs_build_dir_1"
            ]
        }
        """,
    )

def _unstripped_binaries_barrier_test_impl(ctx):
    env = analysistest.begin(ctx)
    target_under_test = analysistest.target_under_test(env)
    asserts.true(
        env,
        FuchsiaCollectedUnstrippedBinariesInfo in target_under_test,
        "target does not contain FuchsiaCollectedUnstrippedBinariesInfo",
    )
    collected = []
    for bins in target_under_test[FuchsiaCollectedUnstrippedBinariesInfo].source_search_root_to_unstripped_binaries.values():
        for b in bins.to_list():
            collected.append(b.dest)
    asserts.equals(
        env,
        ctx.attr.expected_dests,
        sorted(collected),
        msg = "unstripped binary collection crossed a FuchsiaPackageInfo barrier",
    )
    return analysistest.end(env)

_unstripped_binaries_barrier_test = analysistest.make(
    _unstripped_binaries_barrier_test_impl,
    attrs = {
        "expected_dests": attr.string_list(),
    },
)

def _test_unstripped_binaries_package_barrier():
    _make_files(["barrier_dummy.elf"])

    fuchsia_unstripped_binary(
        name = "inner_pkg_unstripped_bin",
        dest = "bin/inner_should_not_leak",
        unstripped_file = ":barrier_dummy.elf",
        stripped_file = ":barrier_dummy.elf",
        tags = ["manual"],
    )

    make_fake_package(
        name = "inner_pkg_for_unstripped_barrier",
        deps = [":inner_pkg_unstripped_bin"],
        tags = ["manual"],
    )

    fuchsia_unstripped_binary(
        name = "outer_unstripped_bin",
        dest = "bin/outer",
        unstripped_file = ":barrier_dummy.elf",
        stripped_file = ":barrier_dummy.elf",
        tags = ["manual"],
    )

    find_and_process_unstripped_binaries(
        name = "find_unstripped_with_pkg_barrier",
        deps = [
            ":outer_unstripped_bin",
            ":inner_pkg_for_unstripped_barrier",
        ],
        tags = ["manual"],
    )

    _unstripped_binaries_barrier_test(
        name = "test_unstripped_binaries_package_barrier",
        target_under_test = ":find_unstripped_with_pkg_barrier",
        expected_dests = ["bin/outer"],
    )

_FUCHSIA_PLATFORM_AND_CPU = {
    "x64": (str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_x64")), "x86_64"),
    "arm64": (str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_arm64")), "aarch64"),
    "riscv64": (str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_riscv64")), "riscv64"),
}

# Pick a target CPU present in @fuchsia_sdk so the matching @fuchsia_clang C++
# toolchain is registered on single-arch (x64/arm64/riscv64) and multi-arch SDK
# builds alike.
_EXTRACT_DEBUG_PLATFORM, _EXTRACT_DEBUG_CPU = _FUCHSIA_PLATFORM_AND_CPU[sdk_constants.target_cpus[0]]

def _extract_debug_from_elf_tools_test_impl(ctx):
    env = analysistest.begin(ctx)

    extract_actions = [
        action
        for action in analysistest.target_actions(env)
        if action.mnemonic == "ExtractDebugFromELF"
    ]
    asserts.equals(
        env,
        2,
        len(extract_actions),
        msg = "Expected two ExtractDebugFromELF actions.",
    )
    for action in extract_actions:
        input_files = action.inputs.to_list()
        has_objcopy = any([f.path.endswith("bin/llvm-objcopy") for f in input_files])
        asserts.true(
            env,
            has_objcopy,
            "Expected ExtractDebugFromELF inputs to include bin/llvm-objcopy.",
        )
        forbidden = [
            f.path
            for f in input_files
            if f.basename in ("clang", "clang++") or "/include/" in f.path or "sysroot" in f.path
        ]
        asserts.equals(
            env,
            [],
            forbidden[:10],
            msg = "ExtractDebugFromELF must not pull compiler or sysroot files into its action inputs.",
        )

    return analysistest.end(env)

_extract_debug_from_elf_tools_test = analysistest.make(
    _extract_debug_from_elf_tools_test_impl,
    config_settings = {
        "//command_line_option:platforms": _EXTRACT_DEBUG_PLATFORM,
        "//command_line_option:cpu": _EXTRACT_DEBUG_CPU,
    },
)

def _extract_debug_from_elf_fallback_test_impl(ctx):
    env = analysistest.begin(ctx)

    extract_actions = [
        action
        for action in analysistest.target_actions(env)
        if action.mnemonic == "ExtractDebugFromELF"
    ]
    asserts.equals(
        env,
        2,
        len(extract_actions),
        msg = "Expected two ExtractDebugFromELF actions.",
    )
    for action in extract_actions:
        input_files = action.inputs.to_list()
        has_fallback = any([f.basename == "fake_toolchain_all_files_marker" for f in input_files])
        asserts.true(
            env,
            has_fallback,
            "Expected ExtractDebugFromELF to fall back to cc_toolchain.all_files when _objcopy_files is empty.",
        )

    return analysistest.end(env)

_extract_debug_from_elf_empty_objcopy_test = analysistest.make(
    _extract_debug_from_elf_fallback_test_impl,
    config_settings = {
        "//command_line_option:platforms": _EXTRACT_DEBUG_PLATFORM,
        "//command_line_option:cpu": _EXTRACT_DEBUG_CPU,
        "//command_line_option:extra_toolchains": [
            str(Label("//fuchsia/debug_symbols:empty_objcopy_cc_toolchain")),
        ],
    },
)

def _empty_strip_resources_target_impl(ctx):
    stripped, debug_info = strip_resources(ctx, [])
    if stripped:
        fail("Expected no stripped resources for empty input, got: {}".format(stripped))
    return [debug_info]

_empty_strip_resources_target = rule(
    implementation = _empty_strip_resources_target_impl,
    toolchains = ["@bazel_tools//tools/cpp:toolchain_type"],
    attrs = STRIP_RESOURCES_ATTRS,
)

def _strip_resources_empty_test_impl(ctx):
    env = analysistest.begin(ctx)

    actions = analysistest.target_actions(env)
    extract_actions = [a for a in actions if a.mnemonic == "ExtractDebugFromELF"]
    generate_actions = [a for a in actions if a.mnemonic == "GenerateDebugSymbols"]
    asserts.equals(
        env,
        0,
        len(extract_actions),
        msg = "Expected no ExtractDebugFromELF actions for empty resources.",
    )
    asserts.equals(
        env,
        1,
        len(generate_actions),
        msg = "Expected one GenerateDebugSymbols action for empty resources.",
    )

    return analysistest.end(env)

_strip_resources_empty_test = analysistest.make(
    _strip_resources_empty_test_impl,
    config_settings = {
        "//command_line_option:platforms": _EXTRACT_DEBUG_PLATFORM,
        "//command_line_option:cpu": _EXTRACT_DEBUG_CPU,
    },
)

def _test_extract_debug_from_elf_tools():
    _make_files([
        "extract_debug_dummy_1.elf",
        "extract_debug_dummy_2.elf",
        "fake_toolchain_all_files_marker",
    ])

    fuchsia_unstripped_binary(
        name = "extract_debug_unstripped_bin_1",
        dest = "bin/extract_debug_dummy_1",
        unstripped_file = ":extract_debug_dummy_1.elf",
        tags = ["manual"],
    )

    fuchsia_unstripped_binary(
        name = "extract_debug_unstripped_bin_2",
        dest = "bin/extract_debug_dummy_2",
        unstripped_file = ":extract_debug_dummy_2.elf",
        tags = ["manual"],
    )

    find_and_process_unstripped_binaries(
        name = "find_unstripped_for_extract_debug",
        deps = [
            ":extract_debug_unstripped_bin_1",
            ":extract_debug_unstripped_bin_2",
        ],
        tags = ["manual"],
    )

    _extract_debug_from_elf_tools_test(
        name = "test_extract_debug_from_elf_tools",
        target_under_test = ":find_unstripped_for_extract_debug",
    )

    native.filegroup(
        name = "empty_objcopy_files",
        srcs = [],
        tags = ["manual"],
    )

    empty_cc_toolchain_config(
        name = "empty_objcopy_cc_toolchain_config",
        tags = ["manual"],
    )

    cc_toolchain(
        name = "empty_objcopy_cc_toolchain_impl",
        all_files = ":fake_toolchain_all_files_marker",
        ar_files = ":empty_objcopy_files",
        as_files = ":empty_objcopy_files",
        compiler_files = ":empty_objcopy_files",
        dwp_files = ":empty_objcopy_files",
        linker_files = ":empty_objcopy_files",
        objcopy_files = ":empty_objcopy_files",
        strip_files = ":empty_objcopy_files",
        toolchain_config = ":empty_objcopy_cc_toolchain_config",
        toolchain_identifier = "empty_objcopy_cc_toolchain",
        tags = ["manual"],
    )

    native.toolchain(
        name = "empty_objcopy_cc_toolchain",
        target_compatible_with = ["@platforms//os:fuchsia"],
        toolchain = ":empty_objcopy_cc_toolchain_impl",
        toolchain_type = "@bazel_tools//tools/cpp:toolchain_type",
        tags = ["manual"],
    )

    _extract_debug_from_elf_empty_objcopy_test(
        name = "test_extract_debug_from_elf_empty_objcopy_fallback",
        target_under_test = ":find_unstripped_for_extract_debug",
    )

    _empty_strip_resources_target(
        name = "empty_strip_resources_target",
        tags = ["manual"],
    )

    _strip_resources_empty_test(
        name = "test_strip_resources_empty",
        target_under_test = ":empty_strip_resources_target",
    )

def debug_symbols_test_suite(name, **kwargs):
    _test_debug_symbols_collection()
    _test_unstripped_binaries_package_barrier()
    _test_extract_debug_from_elf_tools()

    native.test_suite(
        name = name,
        tests = [
            ":test_empty_deps",
            ":test_single_dep",
            ":test_nested_aspects_works",
            ":test_label_list_works",
            ":test_label_merge_all_attrs_works",
            ":test_unstripped_binaries_package_barrier",
            ":test_extract_debug_from_elf_tools",
            ":test_extract_debug_from_elf_empty_objcopy_fallback",
            ":test_strip_resources_empty",
        ],
        **kwargs
    )
