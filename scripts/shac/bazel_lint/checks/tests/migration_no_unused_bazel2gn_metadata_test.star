# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for bazel_migration_no_unused_bazel2gn_metadata."""

load(
    "//scripts/shac/bazel_migration.star",
    "_bazel_migration_no_unused_bazel2gn_metadata",
)
load("./base_test.star", "run_lint_test")

_SENTINEL = "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##"

def _run_migration_no_unused_bazel2gn_metadata_test(files):
    return run_lint_test(
        _bazel_migration_no_unused_bazel2gn_metadata,
        "bazel_migration_no_unused_bazel2gn_metadata",
        files,
    )

def _attr_msg(attr_name, rule_name):
    return (
        "`%s` on `%s()` is only used for `bazel2gn` GN conversion and is " % (attr_name, rule_name) +
        "unused in Bazel, but this directory has no `bazel2gn`-managed " +
        "`BUILD.gn`. Remove this attribute."
    )

def _comment_msg(comment_text):
    return (
        "Unused `bazel2gn` annotation `%s`: this directory has no " % comment_text +
        "`bazel2gn`-managed `BUILD.gn`. Remove this comment."
    )

def test_unused_cc_attributes_without_build_gn():
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        "src/example/BUILD.bazel": """
load("//build/bazel/rules/cc:fx_cc_binary.bzl", "fx_cc_binary")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load("//build/bazel/rules/cc:fx_cc_test_binary.bzl", "fx_cc_test_binary")
load("//build/bazel/rules/host_tests:host_cc_test.bzl", "host_cc_test")
fx_cc_binary(
    name = "sample_bin",
    gn_output_name = "sample_gn_bin",
    disable_syslog_backend = True,
    public_configs = [":sample_config"],
)
fx_cc_library(
    name = "sample_lib",
    configs = [":sample_config"],
    friend = [":sample_test"],
    public_configs = [":sample_public_config"],
)
fx_cc_test_binary(
    name = "sample_test_bin",
    gn_output_name = "sample_gn_test_bin",
)
host_cc_test(
    name = "sample_host_test",
    disable_syslog_backend = True,
)
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _attr_msg("gn_output_name", "fx_cc_binary"),
            filepath = "src/example/BUILD.bazel",
            line = 8,
            col = 5,
            end_col = 37,
        ),
        testing.finding(
            level = "warning",
            message = _attr_msg("disable_syslog_backend", "fx_cc_binary"),
            filepath = "src/example/BUILD.bazel",
            line = 9,
            col = 5,
            end_col = 34,
        ),
        testing.finding(
            level = "warning",
            message = _attr_msg("public_configs", "fx_cc_binary"),
            filepath = "src/example/BUILD.bazel",
            line = 10,
            col = 5,
            end_col = 40,
        ),
        testing.finding(
            level = "warning",
            message = _attr_msg("configs", "fx_cc_library"),
            filepath = "src/example/BUILD.bazel",
            line = 14,
            col = 5,
            end_col = 33,
        ),
        testing.finding(
            level = "warning",
            message = _attr_msg("friend", "fx_cc_library"),
            filepath = "src/example/BUILD.bazel",
            line = 15,
            col = 5,
            end_col = 30,
        ),
        testing.finding(
            level = "warning",
            message = _attr_msg("public_configs", "fx_cc_library"),
            filepath = "src/example/BUILD.bazel",
            line = 16,
            col = 5,
            end_col = 47,
        ),
        testing.finding(
            level = "warning",
            message = _attr_msg("gn_output_name", "fx_cc_test_binary"),
            filepath = "src/example/BUILD.bazel",
            line = 20,
            col = 5,
            end_col = 42,
        ),
        testing.finding(
            level = "warning",
            message = _attr_msg("disable_syslog_backend", "host_cc_test"),
            filepath = "src/example/BUILD.bazel",
            line = 24,
            col = 5,
            end_col = 34,
        ),
    ))

def test_unused_other_rule_attributes_without_build_gn():
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        "src/other/BUILD.bazel": """
load("//build/bazel/rules:compiled_action.bzl", "compiled_action")
load("//build/bazel/rules/devicetree:devicetree.bzl", "devicetree")
load("//build/bazel/rules/devicetree:devicetree_visitor.bzl", "devicetree_visitor")
load("//build/bazel/rules/fidl:fidl_library.bzl", "fidl_library")
load("//build/bazel/rules/icu:icu_renamed_binary.bzl", "icu_renamed_binary")
load("//build/bazel/rules/icu:icu_resource.bzl", "icu_resource")
load("//build/bazel/rules/icu:third_party_icu_headers.bzl", "third_party_icu_headers")
load("//build/bazel/rules/idk:idk_cc_prebuilt_library.bzl", "idk_cc_shared_library")
load("//build/bazel/rules/idk:idk_cc_source_library.bzl", "idk_cc_source_library")
load("//build/bazel/rules/packages:resources.bzl", "resource")
load("//build/bazel/rules/rust:defs.bzl", "rustc_library", "rustc_staticlib")
compiled_action(
    name = "gen_action",
    tool_output_name = "gen_tool",
    depfile = "gen.d",
)
devicetree(name = "board_dt", gn_release_output = True)
devicetree_visitor(
    name = "board_visitor",
    enable_sdk_source_set = True,
    category = "internal",
)
fidl_library(
    name = "fuchsia.sample",
    additional_cpp_configs = [],
    non_fidl_deps = [":gen_fidl"],
)
icu_renamed_binary(name = "icu_bin", gn_source = "other_bin")
icu_resource(name = "icu_res", deps = [":gen_res"])
third_party_icu_headers(name = "icu_hdrs", icu_assembly = True)
idk_cc_shared_library(
    name = "sdk_shared",
    ldflags = ["-Wl,-z,now"],
    inputs = ["map.lds"],
)
idk_cc_source_library(name = "sdk_src", build_as_static = True)
resource(name = "pkg_res", deps = [":gen_file"])
rustc_library(name = "sample_crate", output_name = "sample_gn_crate")
rustc_staticlib(
    name = "sample_staticlib",
    output_name = "sample_gn_staticlib",
    gn_quiet_clippy = True,
    gn_disable_rustdoc = True,
)
""",
    })
    asserts.eq(
        [(f.line, f.message) for f in res.findings],
        [
            (15, _attr_msg("tool_output_name", "compiled_action")),
            (16, _attr_msg("depfile", "compiled_action")),
            (18, _attr_msg("gn_release_output", "devicetree")),
            (21, _attr_msg("enable_sdk_source_set", "devicetree_visitor")),
            (22, _attr_msg("category", "devicetree_visitor")),
            (26, _attr_msg("additional_cpp_configs", "fidl_library")),
            (27, _attr_msg("non_fidl_deps", "fidl_library")),
            (29, _attr_msg("gn_source", "icu_renamed_binary")),
            (30, _attr_msg("deps", "icu_resource")),
            (31, _attr_msg("icu_assembly", "third_party_icu_headers")),
            (34, _attr_msg("ldflags", "idk_cc_shared_library")),
            (35, _attr_msg("inputs", "idk_cc_shared_library")),
            (37, _attr_msg("build_as_static", "idk_cc_source_library")),
            (38, _attr_msg("deps", "resource")),
            (39, _attr_msg("output_name", "rustc_library")),
            (42, _attr_msg("output_name", "rustc_staticlib")),
            (43, _attr_msg("gn_quiet_clippy", "rustc_staticlib")),
            (44, _attr_msg("gn_disable_rustdoc", "rustc_staticlib")),
        ],
    )
    asserts.eq(all([f.level == "warning" for f in res.findings]), True)

def test_unused_attributes_aliased_canonical_and_relative_loads():
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        "src/lib/dso/BUILD.bazel": """
load("@//build/bazel/rules/cc:fx_cc_binary.bzl", my_cc_binary = "fx_cc_binary")
load("@@//build/bazel/rules/rust:rustc_dylib.bzl", my_dylib = "rustc_dylib")
load(":fuchsia_dso.bzl", "fuchsia_cc_dso")
my_cc_binary(name = "aliased_bin", gn_output_name = "gn_bin")
my_dylib(name = "aliased_dylib", output_name = "gn_dylib")
fuchsia_cc_dso(name = "local_dso", is_async = True, public_configs = [":cfg"])
""",
    })
    asserts.eq(
        [(f.line, f.message) for f in res.findings],
        [
            (5, _attr_msg("gn_output_name", "fx_cc_binary")),
            (6, _attr_msg("output_name", "rustc_dylib")),
            (7, _attr_msg("public_configs", "fuchsia_cc_dso")),
        ],
    )

def test_unused_annotations_and_unmanaged_build_gn():
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        "src/unmanaged/BUILD.gn": 'group("tests") {}\n',
        "src/unmanaged/BUILD.bazel": """
# @bazel2gn:transformer=file_paths
# @bazel2gn:skip
# @bazel2gn:raw_attribute:public = []
cc_library(
    name = "legacy_target",
    srcs = [
        "main.cc",  # @bazel2gn:path_overwrite:other.cc
    ],  # @bazel2gn:raw_overwrite:[ "other.cc" ]
    copts = [],  # @bazel2gn:clear
    local_defines = {
        "KEY": "val",  # @bazel2gn:value_overwrite:other_val
    },
)
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = _comment_msg("# @bazel2gn:transformer=file_paths"),
            filepath = "src/unmanaged/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 35,
        ),
        testing.finding(
            level = "warning",
            message = _comment_msg("# @bazel2gn:skip"),
            filepath = "src/unmanaged/BUILD.bazel",
            line = 3,
            col = 1,
            end_col = 17,
        ),
        testing.finding(
            level = "warning",
            message = _comment_msg("# @bazel2gn:raw_attribute:public = []"),
            filepath = "src/unmanaged/BUILD.bazel",
            line = 4,
            col = 1,
            end_col = 38,
        ),
        testing.finding(
            level = "warning",
            message = _comment_msg("# @bazel2gn:path_overwrite:other.cc"),
            filepath = "src/unmanaged/BUILD.bazel",
            line = 8,
            col = 21,
            end_col = 56,
        ),
        testing.finding(
            level = "warning",
            message = _comment_msg('# @bazel2gn:raw_overwrite:[ "other.cc" ]'),
            filepath = "src/unmanaged/BUILD.bazel",
            line = 9,
            col = 9,
            end_col = 49,
        ),
        testing.finding(
            level = "warning",
            message = _comment_msg("# @bazel2gn:clear"),
            filepath = "src/unmanaged/BUILD.bazel",
            line = 10,
            col = 18,
            end_col = 35,
        ),
        testing.finding(
            level = "warning",
            message = _comment_msg("# @bazel2gn:value_overwrite:other_val"),
            filepath = "src/unmanaged/BUILD.bazel",
            line = 12,
            col = 24,
            end_col = 61,
        ),
    ))

def test_triggered_by_sibling_build_gn_delete_or_edit():
    untouched_bazel = testing.file(
        content = (
            'load("//build/bazel/rules/cc:fx_cc_binary.bzl", "fx_cc_binary")\n' +
            "# @bazel2gn:skip\n" +
            'fx_cc_binary(name = "stale_bin", gn_output_name = "stale")\n'
        ),
        affected = False,
    )
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        # Deleting BUILD.gn should trigger the untouched sibling BUILD.bazel.
        "src/deleted_gn/BUILD.gn": testing.file(action = "D"),
        "src/deleted_gn/BUILD.bazel": untouched_bazel,
        # Removing the sentinel from BUILD.gn should also trigger its sibling,
        # but not an untouched descendant BUILD.bazel.
        "src/removed_sentinel/BUILD.gn": 'group("manual_only") {}\n',
        "src/removed_sentinel/BUILD.bazel": untouched_bazel,
        "src/removed_sentinel/sub/BUILD.bazel": untouched_bazel,
        # Root BUILD.gn deletion triggers root BUILD.bazel.
        "BUILD.gn": testing.file(action = "D"),
        "BUILD.bazel": untouched_bazel,
    })
    asserts.eq(
        [(f.filepath, f.line, f.level) for f in res.findings],
        [
            ("BUILD.bazel", 2, "warning"),
            ("BUILD.bazel", 3, "warning"),
            ("src/deleted_gn/BUILD.bazel", 2, "warning"),
            ("src/deleted_gn/BUILD.bazel", 3, "warning"),
            ("src/removed_sentinel/BUILD.bazel", 2, "warning"),
            ("src/removed_sentinel/BUILD.bazel", 3, "warning"),
        ],
    )

def test_allowed_with_bazel2gn_managed_build_gn():
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        "src/managed/BUILD.gn": (
            "# Hand-written header\n" +
            _SENTINEL + "\n" +
            "# Generated content\n"
        ),
        "src/managed/BUILD.bazel": """
load("//build/bazel/rules/cc:fx_cc_binary.bzl", "fx_cc_binary")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load("//build/bazel/rules/packages:resources.bzl", "resource")
load("//build/bazel/rules/rust:defs.bzl", "rustc_library", "rustc_staticlib")

# @bazel2gn:skip
fx_cc_binary(
    name = "managed_bin",
    gn_output_name = "managed_gn_bin",
    disable_syslog_backend = True,
    public_configs = [":managed_cfg"],
)

# @bazel2gn:raw_attribute:public = []
fx_cc_library(
    name = "managed_lib",
    configs = [":managed_cfg"],
    friend = [":managed_test"],
    public_configs = [":managed_public_cfg"],
)

resource(
    name = "managed_res",
    deps = [":gen_res"],  # @bazel2gn:path_overwrite::other_res
)

rustc_library(name = "managed_crate", output_name = "managed_gn_crate")
rustc_staticlib(
    name = "managed_staticlib",
    output_name = "managed_gn_staticlib",
    gn_quiet_clippy = True,
    gn_disable_rustdoc = True,
)
""",
    })
    asserts.eq(res.findings, ())

def test_allowed_active_attributes_unrelated_rules_and_non_directive_text():
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        "src/clean/BUILD.bazel": """
load("//build/bazel/rules/drivers:cc_driver.bzl", "cc_driver")
load("//build/bazel/rules/fuzzing:rustc_fuzzer.bzl", "rustc_fuzzer")
load("//build/bazel/rules/icu:icu_executable.bzl", "icu_executable")
load("//build/bazel/rules/rust:defs.bzl", "rustc_binary")
load("//src/custom:rules.bzl", "compiled_action", "resource")
load("//src/lib/vulkan/build:vulkan_targets.bzl", "vulkan_executable")

# Prose comment mentioning @bazel2gn:skip is not an annotation directive.
cc_driver(
    name = "sample_driver",
    output_name = "custom_driver",
)
rustc_fuzzer(
    name = "sample_fuzzer",
    output_name = "custom_fuzzer",
)
icu_executable(
    name = "sample_icu_exe",
    output_name = "custom_icu_exe",
)
rustc_binary(
    name = "sample_rust_bin",
    srcs = ["main.rs"],
    deps = [":helper"],
)
vulkan_executable(
    name = "sample_vulkan_exe",
    configs = ["//build/config:Wno-conversion"],
)
# Rules with the same name loaded from unrelated modules are not flagged.
resource(
    name = "custom_resource",
    deps = [":custom_dep"],
    doc = "# @bazel2gn:skip",
)
compiled_action(
    name = "custom_compiled_action",
    depfile = "custom.d",
)
""",
    })
    asserts.eq(res.findings, ())

def test_policy_exemptions():
    content = """
load("//build/bazel/rules/cc:fx_cc_binary.bzl", "fx_cc_binary")
load("//build/bazel/rules/devicetree:devicetree.bzl", "devicetree")
# @bazel2gn:skip
fx_cc_binary(name = "toolchain_test_bin", disable_syslog_backend = True)
devicetree(name = "rule_test_dt", gn_release_output = True)
"""
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        "build/bazel/rules/devicetree/tests/BUILD.bazel": content,
        "build/bazel/tests/BUILD.bazel": content,
        "build/bazel/toolchains/tests/BUILD.bazel": content,
        "build/bazel_sdk/tests/BUILD.bazel": content,
    })
    asserts.eq(res.findings, ())

def test_non_test_file_under_build_bazel_not_exempt():
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        "build/bazel/rules/cc/BUILD.bazel": """
load("//build/bazel/rules/cc:fx_cc_binary.bzl", "fx_cc_binary")
fx_cc_binary(name = "helper_bin", gn_output_name = "helper")
""",
    })
    asserts.eq(
        [(f.filepath, f.line, f.message) for f in res.findings],
        [
            ("build/bazel/rules/cc/BUILD.bazel", 3, _attr_msg("gn_output_name", "fx_cc_binary")),
        ],
    )

def test_unsupported_file_types():
    content = """
load("//build/bazel/rules/cc:fx_cc_binary.bzl", "fx_cc_binary")
# @bazel2gn:skip
fx_cc_binary(name = "ignored_bin", gn_output_name = "ignored")
"""
    res = _run_migration_no_unused_bazel2gn_metadata_test({
        "src/example/macros.bzl": content,
        "src/example/external.BUILD.bazel": content,
    })
    asserts.eq(res.findings, ())
