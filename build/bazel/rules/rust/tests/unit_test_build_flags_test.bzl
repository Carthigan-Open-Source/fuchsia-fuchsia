# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for unit-test and debug-symbol build_flags() forwarding in rustc_*() macros."""

load(
    "@bazel_skylib//lib:unittest.bzl",
    "analysistest",
    "asserts",
)
load("@fuchsia_rules_common//build_flags:build_flags.bzl", "build_flags")
load(
    "@fuchsia_rules_common//build_flags:extra_linker_flags.bzl",
    "extra_linker_flags",
)
load("@fuchsia_rules_common//build_flags:providers.bzl", "BuildFlagsInfo", "BuildFlagsListInfo")
load("@rules_cc//cc:cc_import.bzl", "cc_import")
load("@rules_cc//cc:cc_library.bzl", "cc_library")
load("@rules_cc//cc:cc_shared_library.bzl", "cc_shared_library")
load("@rules_rust//rust:defs.bzl", "rust_common")
load(
    "//build/bazel/debug_symbols:aspects.bzl",
    "DebugSymbolManifestInfo",
    "collect_debug_symbols_manifest_aspect",
)
load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")
load("//build/bazel/rules/rust:rustc_dylib.bzl", "rustc_dylib")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")
load("//build/bazel/rules/rust:rustc_proc_macro.bzl", "rustc_proc_macro")
load("//build/bazel/rules/rust:rustc_test.bzl", "rustc_test")

visibility("private")

_UnitTestBuildFlagsLabelsInfo = provider(
    doc = "Records build_flags() labels applied to a Rust test or host_test wrapper target.",
    fields = {
        "labels": "list[Label] of applied build_flags() labels.",
    },
)

def _unit_test_build_flags_aspect_impl(target, ctx):
    for attr_name in ("rustc_build_flags_target", "link_deps"):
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
                _UnitTestBuildFlagsLabelsInfo(
                    labels = [info.label for info in lists[0].infos],
                ),
            ]

    unstripped_binary = getattr(ctx.rule.attr, "unstripped_binary", None)
    if unstripped_binary != None and _UnitTestBuildFlagsLabelsInfo in unstripped_binary:
        return [unstripped_binary[_UnitTestBuildFlagsLabelsInfo]]

    fail("Expected BuildFlagsListInfo or unstripped_binary[_UnitTestBuildFlagsLabelsInfo] on {}".format(target.label))

_unit_test_build_flags_aspect = aspect(
    doc = "Collects build_flags() labels from a rust_test or host_test wrapper target.",
    implementation = _unit_test_build_flags_aspect_impl,
    attr_aspects = ["unstripped_binary"],
    provides = [_UnitTestBuildFlagsLabelsInfo],
)

def _unit_test_build_flags_analysis_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    actual_labels = target[_UnitTestBuildFlagsLabelsInfo].labels
    for expected_target in ctx.attr.expected_labels:
        expected_label = expected_target[BuildFlagsInfo].label
        asserts.true(
            env,
            expected_label in actual_labels,
            "Expected {} in _UnitTestBuildFlagsLabelsInfo on {}, got {}.".format(
                expected_label,
                target.label,
                actual_labels,
            ),
        )
    for unexpected_target in ctx.attr.unexpected_labels:
        unexpected_label = unexpected_target[BuildFlagsInfo].label
        asserts.false(
            env,
            unexpected_label in actual_labels,
            "Unexpected {} in _UnitTestBuildFlagsLabelsInfo on {}, got {}.".format(
                unexpected_label,
                target.label,
                actual_labels,
            ),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_unit_test_build_flags_analysis_test = analysistest.make(
    _unit_test_build_flags_analysis_test_impl,
    doc = "Asserts expected and excluded build_flags() labels on a generated unit-test target.",
    extra_target_under_test_aspects = [_unit_test_build_flags_aspect],
    attrs = {
        "expected_labels": attr.label_list(
            doc = "build_flags() targets that must be present on the target.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
        "unexpected_labels": attr.label_list(
            doc = "build_flags() targets that must be absent from the target.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
    },
)

def _debug_symbols_manifest_entries_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    actual_entry_labels = [
        entry.label
        for entry in target[DebugSymbolManifestInfo].entries.to_list()
    ]
    for expected_target in ctx.attr.expected_entry_targets:
        asserts.true(
            env,
            expected_target.label in actual_entry_labels,
            "Expected debug symbol entry {} on {}, got {}.".format(
                expected_target.label,
                target.label,
                actual_entry_labels,
            ),
        )
    for unexpected_target in ctx.attr.unexpected_entry_targets:
        asserts.false(
            env,
            unexpected_target.label in actual_entry_labels,
            "Unexpected debug symbol entry {} on {}, got {}.".format(
                unexpected_target.label,
                target.label,
                actual_entry_labels,
            ),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_debug_symbols_manifest_entries_test = analysistest.make(
    _debug_symbols_manifest_entries_test_impl,
    doc = "Asserts presence and absence of debug symbol entries collected by collect_debug_symbols_manifest_aspect.",
    extra_target_under_test_aspects = [collect_debug_symbols_manifest_aspect],
    attrs = {
        "expected_entry_targets": attr.label_list(
            doc = "Targets whose binaries must appear in DebugSymbolManifestInfo.entries.",
            default = [],
        ),
        "unexpected_entry_targets": attr.label_list(
            doc = "Targets whose binaries must not appear in DebugSymbolManifestInfo.entries.",
            default = [],
        ),
    },
)

def _additive_build_flags_gating_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
    asserts.equals(env, 1, len(rustc_actions), "Expected 1 Rustc action on {}.".format(target.label))
    if rustc_actions:
        argv = rustc_actions[0].argv
        inputs = [f.basename for f in rustc_actions[0].inputs.to_list()]
        asserts.true(
            env,
            any([".rust_compile.build_flags" in item for item in argv]),
            "Expected target .rust_compile.build_flags in argv: {}".format(argv),
        )
        asserts.false(
            env,
            any([".rust_default_compile.build_flags" in item for item in argv]),
            "Did not expect .rust_default_compile.build_flags on additive-only target: {}".format(argv),
        )
        asserts.false(
            env,
            "UT_BF_ENV_FLAG" in rustc_actions[0].env,
            "Did not expect UT_BF_ENV_FLAG in Rustc action env when rustenv is empty: {}".format(
                rustc_actions[0].env,
            ),
        )
        asserts.false(
            env,
            any([name.endswith(".rust_default_compile.build_flags") for name in inputs]),
            "Did not expect default response file input: {}".format(inputs),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_additive_build_flags_gating_test = analysistest.make(
    _additive_build_flags_gating_test_impl,
    doc = "Verifies additive-only build_flags targets skip default response files and empty env files.",
)

def _test_flags_file_impl(ctx):
    output = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(output, ctx.attr.content)
    providers = [DefaultInfo(files = depset([output]))]
    if ctx.attr.cfgs:
        providers.append(
            platform_common.TemplateVariableInfo({
                "RUSTC_FLAGS_FILE_CFGS": "\n".join(ctx.attr.cfgs),
            }),
        )
    return providers

_test_flags_file = rule(
    doc = "Generates a synthetic response or env file for testing non-build_flags file forwarding.",
    implementation = _test_flags_file_impl,
    attrs = {
        "cfgs": attr.string_list(default = []),
        "content": attr.string(mandatory = True),
    },
)

def _find_arg_index(argv, needle):
    for idx, arg in enumerate(argv):
        if needle in arg:
            return idx
    return -1

def _standalone_crate_user_files_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
    asserts.equals(env, 1, len(rustc_actions), "Expected 1 Rustc action on {}.".format(target.label))
    if rustc_actions:
        argv = rustc_actions[0].argv
        action_env = rustc_actions[0].env
        inputs = [f.basename for f in rustc_actions[0].inputs.to_list()]
        for present in ctx.attr.expected_argv_substrings:
            asserts.equals(
                env,
                1,
                len([arg for arg in argv if present in arg]),
                "Expected exactly one occurrence of '{}' in argv: {}".format(present, argv),
            )
            asserts.true(
                env,
                any([present in name for name in inputs]),
                "Expected '{}' in Rustc inputs: {}".format(present, inputs),
            )
        for absent in ctx.attr.unexpected_argv_substrings:
            asserts.false(
                env,
                any([absent in arg for arg in argv]),
                "Did not expect '{}' in argv: {}".format(absent, argv),
            )
        prev_idx = -1
        for ordered in ctx.attr.expected_ordered_argv_substrings:
            idx = _find_arg_index(argv, ordered)
            asserts.true(env, idx >= 0, "Missing '{}' in argv: {}".format(ordered, argv))
            asserts.true(
                env,
                idx > prev_idx,
                "Expected '{}' after previous marker (idx {} vs {}) in argv: {}".format(
                    ordered,
                    idx,
                    prev_idx,
                    argv,
                ),
            )
            prev_idx = idx
        for k, v in ctx.attr.expected_env.items():
            asserts.equals(
                env,
                v,
                action_env.get(k),
                "Expected env {}={} in Rustc env: {}".format(k, repr(v), action_env),
            )

    crate_info = target[rust_common.crate_info]
    for cfg in ctx.attr.expected_cfgs:
        asserts.true(
            env,
            cfg in crate_info.cfgs,
            "Expected cfg '{}' in CrateInfo.cfgs ({})".format(cfg, crate_info.cfgs),
        )
    for cfg in ctx.attr.unexpected_cfgs:
        asserts.false(
            env,
            cfg in crate_info.cfgs,
            "Did not expect cfg '{}' in CrateInfo.cfgs ({})".format(cfg, crate_info.cfgs),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_standalone_crate_user_files_test = analysistest.make(
    _standalone_crate_user_files_test_impl,
    config_settings = {
        str(Label("@rules_rust//rust/settings:collect_cfgs")): True,
    },
    doc = "Verifies standalone rustc_test(crate = ...) forwarding of user-authored response and env files.",
    attrs = {
        "expected_argv_substrings": attr.string_list(default = []),
        "expected_cfgs": attr.string_list(default = []),
        "expected_env": attr.string_dict(default = {}),
        "expected_ordered_argv_substrings": attr.string_list(default = []),
        "unexpected_argv_substrings": attr.string_list(default = []),
        "unexpected_cfgs": attr.string_list(default = []),
    },
)

def unit_test_build_flags_test_suite(name):
    """Defines fixtures and analysis tests for with_*unit_tests build_flags() and debug symbols.

    Args:
      name: Name of the generated test_suite target.
    """
    build_flags(
        name = "ut_bf_custom_flag",
        rustflags = ["--cfg=ut_bf_custom_marker"],
        visibility = ["//visibility:private"],
    )

    build_flags(
        name = "ut_bf_disabled_flag",
        rustflags = ["--cfg=ut_bf_disabled_marker"],
        visibility = ["//visibility:private"],
    )

    rustc_library(
        name = "ut_bf_lib",
        srcs = ["lib.rs"],
        build_flags = [
            ":ut_bf_custom_flag",
            ":ut_bf_disabled_flag",
        ],
        disable_build_flags = [":ut_bf_disabled_flag"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
        with_host_unit_tests = True,
    )

    rustc_binary(
        name = "ut_bf_bin",
        srcs = ["main.rs"],
        build_flags = [
            ":ut_bf_custom_flag",
            ":ut_bf_disabled_flag",
        ],
        disable_build_flags = [":ut_bf_disabled_flag"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
        with_host_unit_tests = True,
    )

    rustc_proc_macro(
        name = "ut_bf_proc_macro",
        srcs = ["lib.rs"],
        build_flags = [
            ":ut_bf_custom_flag",
            ":ut_bf_disabled_flag",
        ],
        disable_build_flags = [":ut_bf_disabled_flag"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
        with_host_unit_tests = True,
    )

    rustc_dylib(
        name = "ut_bf_dylib",
        srcs = ["lib.rs"],
        build_flags = [
            ":ut_bf_custom_flag",
            ":ut_bf_disabled_flag",
        ],
        disable_build_flags = [":ut_bf_disabled_flag"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
        with_unit_tests = True,
    )

    expected_ut_flags = [
        "//build/config/fuchsia:maybe_scudo_default_options",
        "//build/config/sanitizers:maybe_sanitizer_default_options",
        ":ut_bf_custom_flag",
    ]
    unexpected_ut_flags = [":ut_bf_disabled_flag"]

    _unit_test_build_flags_analysis_test(
        name = "ut_bf_lib_test_build_flags_test",
        expected_labels = expected_ut_flags,
        target_under_test = ":ut_bf_lib_test",
        unexpected_labels = unexpected_ut_flags,
        visibility = ["//visibility:private"],
    )

    _unit_test_build_flags_analysis_test(
        name = "ut_bf_bin_test_build_flags_test",
        expected_labels = expected_ut_flags,
        target_under_test = ":ut_bf_bin_test",
        unexpected_labels = unexpected_ut_flags,
        visibility = ["//visibility:private"],
    )

    _unit_test_build_flags_analysis_test(
        name = "ut_bf_proc_macro_test_build_flags_test",
        expected_labels = expected_ut_flags,
        target_under_test = ":ut_bf_proc_macro_test",
        unexpected_labels = unexpected_ut_flags,
        visibility = ["//visibility:private"],
    )

    _unit_test_build_flags_analysis_test(
        name = "ut_bf_dylib_test_build_flags_test",
        expected_labels = expected_ut_flags,
        target_under_test = ":ut_bf_dylib_test",
        unexpected_labels = unexpected_ut_flags,
        visibility = ["//visibility:private"],
    )

    rustc_library(
        name = "ut_bf_additive_only_lib",
        srcs = ["lib.rs"],
        build_flags = [":ut_bf_custom_flag"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _additive_build_flags_gating_test(
        name = "ut_bf_additive_build_flags_gating_test",
        target_under_test = ":ut_bf_additive_only_lib",
        visibility = ["//visibility:private"],
    )

    _test_flags_file(
        name = "ut_bf_crate_user_default_rsp",
        cfgs = ["crate_user_default_cfg"],
        content = "--cfg=crate_user_default_cfg\n",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _test_flags_file(
        name = "ut_bf_crate_user_target_rsp",
        cfgs = ["crate_user_target_cfg"],
        content = "--cfg=crate_user_target_cfg\n",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _test_flags_file(
        name = "ut_bf_crate_user_env",
        content = "CRATE_USER_ENV=1\n",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _test_flags_file(
        name = "ut_bf_test_own_target_rsp",
        cfgs = ["test_own_target_cfg"],
        content = "--cfg=test_own_target_cfg\n",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _test_flags_file(
        name = "ut_bf_test_own_env",
        content = "TEST_OWN_ENV=1\n",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    build_flags(
        name = "ut_bf_user_env_flag",
        rustenv = [
            "UT_BF_ENV_FLAG=1",
            "UT_BF_TARGET_OVERRIDE_ENV=from_build_flags",
        ],
        visibility = ["//visibility:private"],
    )

    rustc_library(
        name = "ut_bf_user_files_lib",
        srcs = ["lib.rs"],
        build_flags = [
            ":ut_bf_custom_flag",
            ":ut_bf_user_env_flag",
        ],
        default_rustc_flags_files = [":ut_bf_crate_user_default_rsp"],
        edition = "2024",
        rustc_env = {
            "UT_BF_TARGET_OVERRIDE_ENV": "from_target_rustc_env",
        },
        rustc_env_files = [":ut_bf_crate_user_env"],
        rustc_flags_files = [":ut_bf_crate_user_target_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rustc_test(
        name = "ut_bf_standalone_preserves_user_files_test_bin",
        crate = ":ut_bf_user_files_lib",
        rustc_env_files = [":ut_bf_test_own_env"],
        rustc_flags_files = [":ut_bf_test_own_target_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _standalone_crate_user_files_test(
        name = "ut_bf_standalone_preserves_user_files_test",
        expected_argv_substrings = [
            "ut_bf_crate_user_default_rsp",
            "ut_bf_crate_user_target_rsp",
            "ut_bf_test_own_target_rsp",
            "ut_bf_crate_user_env",
            "ut_bf_test_own_env",
            "ut_bf_standalone_preserves_user_files_test_bin.rust_compile.build_flags",
        ],
        expected_cfgs = [
            "crate_user_default_cfg",
            "crate_user_target_cfg",
            "test_own_target_cfg",
            "ut_bf_custom_marker",
        ],
        expected_env = {
            "UT_BF_ENV_FLAG": "1",
            "UT_BF_TARGET_OVERRIDE_ENV": "from_target_rustc_env",
        },
        expected_ordered_argv_substrings = [
            "ut_bf_crate_user_default_rsp",
            "ut_bf_standalone_preserves_user_files_test_bin.rust_compile.build_flags",
            "ut_bf_crate_user_target_rsp",
            "ut_bf_test_own_target_rsp",
        ],
        target_under_test = ":ut_bf_standalone_preserves_user_files_test_bin",
        unexpected_argv_substrings = [
            "ut_bf_standalone_preserves_user_files_test_bin.rust_default_compile.build_flags",
            "ut_bf_user_files_lib.rust_compile.build_flags",
        ],
        visibility = ["//visibility:private"],
    )

    rustc_test(
        name = "ut_bf_standalone_dedup_user_files_test_bin",
        crate = ":ut_bf_user_files_lib",
        rustc_env_files = [":ut_bf_crate_user_env"],
        rustc_flags_files = [":ut_bf_crate_user_target_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _standalone_crate_user_files_test(
        name = "ut_bf_standalone_dedup_user_files_test",
        expected_argv_substrings = [
            "ut_bf_crate_user_default_rsp",
            "ut_bf_crate_user_target_rsp",
            "ut_bf_crate_user_env",
        ],
        expected_cfgs = [
            "crate_user_default_cfg",
            "crate_user_target_cfg",
            "ut_bf_custom_marker",
        ],
        expected_env = {
            "UT_BF_ENV_FLAG": "1",
            "UT_BF_TARGET_OVERRIDE_ENV": "from_target_rustc_env",
        },
        target_under_test = ":ut_bf_standalone_dedup_user_files_test_bin",
        visibility = ["//visibility:private"],
    )

    rustc_test(
        name = "ut_bf_standalone_disable_defaults_user_files_test_bin",
        crate = ":ut_bf_user_files_lib",
        disable_build_flags = ["//build/config:werror"],
        rustc_env_files = [":ut_bf_test_own_env"],
        rustc_flags_files = [":ut_bf_test_own_target_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _standalone_crate_user_files_test(
        name = "ut_bf_standalone_disable_defaults_user_files_test",
        expected_argv_substrings = [
            "ut_bf_standalone_disable_defaults_user_files_test_bin.rust_default_compile.build_flags",
            "ut_bf_standalone_disable_defaults_user_files_test_bin.rust_compile.build_flags",
            "ut_bf_crate_user_target_rsp",
            "ut_bf_test_own_target_rsp",
            "ut_bf_crate_user_env",
            "ut_bf_test_own_env",
        ],
        expected_cfgs = [
            "crate_user_target_cfg",
            "test_own_target_cfg",
            "ut_bf_custom_marker",
        ],
        expected_env = {
            "UT_BF_ENV_FLAG": "1",
            "UT_BF_TARGET_OVERRIDE_ENV": "from_target_rustc_env",
        },
        target_under_test = ":ut_bf_standalone_disable_defaults_user_files_test_bin",
        unexpected_argv_substrings = [
            "ut_bf_crate_user_default_rsp",
            "ut_bf_user_files_lib.rust_compile.build_flags",
        ],
        unexpected_cfgs = [
            "crate_user_default_cfg",
        ],
        visibility = ["//visibility:private"],
    )

    cc_library(
        name = "ut_bf_link_dep_cc_impl",
        srcs = ["dep.cc"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    cc_shared_library(
        name = "ut_bf_link_dep_so",
        shared_lib_name = "libut_bf_link_dep.so",
        tags = ["manual"],
        visibility = ["//visibility:private"],
        deps = [":ut_bf_link_dep_cc_impl"],
    )

    cc_import(
        name = "ut_bf_link_dep",
        shared_library = ":ut_bf_link_dep_so",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    cc_library(
        name = "ut_bf_exec_dep_cc_impl",
        srcs = ["dep.cc"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    cc_shared_library(
        name = "ut_bf_exec_dep_so",
        shared_lib_name = "libut_bf_exec_dep.so",
        tags = ["manual"],
        visibility = ["//visibility:private"],
        deps = [":ut_bf_exec_dep_cc_impl"],
    )

    cc_import(
        name = "ut_bf_exec_dep",
        shared_library = ":ut_bf_exec_dep_so",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    extra_linker_flags(
        name = "ut_bf_extra_linker_flags",
        executable_link_deps = [":ut_bf_exec_dep"],
        link_deps = [":ut_bf_link_dep"],
        visibility = ["//visibility:private"],
    )

    rustc_library(
        name = "ut_bf_debug_lib",
        srcs = ["lib.rs"],
        build_flags = [":ut_bf_extra_linker_flags"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
        with_unit_tests = True,
    )

    rustc_library(
        name = "ut_bf_debug_rlib_consumer",
        srcs = ["lib.rs"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
        with_unit_tests = True,
        deps = [":ut_bf_debug_lib"],
    )

    rustc_proc_macro(
        name = "ut_bf_debug_proc_macro",
        srcs = ["lib.rs"],
        build_flags = [":ut_bf_extra_linker_flags"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rustc_test(
        name = "ut_bf_debug_lib_disabled_flags_test",
        crate = ":ut_bf_debug_lib",
        disable_build_flags = [":ut_bf_extra_linker_flags"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _debug_symbols_manifest_entries_test(
        name = "ut_bf_debug_lib_omits_extra_linker_flags_test",
        target_under_test = ":ut_bf_debug_lib",
        unexpected_entry_targets = [
            ":ut_bf_exec_dep_so",
            ":ut_bf_link_dep_so",
        ],
        visibility = ["//visibility:private"],
    )

    _debug_symbols_manifest_entries_test(
        name = "ut_bf_debug_proc_macro_omits_extra_linker_flags_test",
        target_under_test = ":ut_bf_debug_proc_macro",
        unexpected_entry_targets = [
            ":ut_bf_exec_dep_so",
            ":ut_bf_link_dep_so",
        ],
        visibility = ["//visibility:private"],
    )

    _debug_symbols_manifest_entries_test(
        name = "ut_bf_debug_lib_unit_test_promotes_extra_linker_flags_test",
        expected_entry_targets = [
            ":ut_bf_exec_dep_so",
            ":ut_bf_link_dep_so",
        ],
        target_under_test = ":ut_bf_debug_lib_test",
        visibility = ["//visibility:private"],
    )

    _debug_symbols_manifest_entries_test(
        name = "ut_bf_debug_rlib_consumer_unit_test_does_not_leak_test",
        target_under_test = ":ut_bf_debug_rlib_consumer_test",
        unexpected_entry_targets = [
            ":ut_bf_exec_dep_so",
            ":ut_bf_link_dep_so",
        ],
        visibility = ["//visibility:private"],
    )

    _debug_symbols_manifest_entries_test(
        name = "ut_bf_debug_lib_disabled_flags_test_omits_extra_linker_flags_test",
        target_under_test = ":ut_bf_debug_lib_disabled_flags_test",
        unexpected_entry_targets = [
            ":ut_bf_exec_dep_so",
            ":ut_bf_link_dep_so",
        ],
        visibility = ["//visibility:private"],
    )

    native.test_suite(
        name = name,
        visibility = ["//visibility:private"],
        tests = [
            ":ut_bf_additive_build_flags_gating_test",
            ":ut_bf_bin_test_build_flags_test",
            ":ut_bf_debug_lib_disabled_flags_test_omits_extra_linker_flags_test",
            ":ut_bf_debug_lib_omits_extra_linker_flags_test",
            ":ut_bf_debug_lib_unit_test_promotes_extra_linker_flags_test",
            ":ut_bf_debug_proc_macro_omits_extra_linker_flags_test",
            ":ut_bf_debug_rlib_consumer_unit_test_does_not_leak_test",
            ":ut_bf_dylib_test_build_flags_test",
            ":ut_bf_lib_test_build_flags_test",
            ":ut_bf_proc_macro_test_build_flags_test",
            ":ut_bf_standalone_dedup_user_files_test",
            ":ut_bf_standalone_disable_defaults_user_files_test",
            ":ut_bf_standalone_preserves_user_files_test",
        ],
    )
