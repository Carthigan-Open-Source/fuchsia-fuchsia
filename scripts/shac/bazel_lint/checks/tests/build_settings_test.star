# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for bazel_build_settings."""

load(
    "//scripts/shac/bazel.star",
    "_bazel_build_settings",
)
load("./base_test.star", "run_lint_test")

_DOCS_SUFFIX = "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/common#do-not-define-local-build-settings."

_VIOLATION_LABEL_FLAG = 'label_flag(name = "local_label_flag", build_setting_default = ":default_target")'
_VIOLATION_LOAD = 'load("@bazel_skylib//rules:common_settings.bzl", "string_flag")'
_VIOLATION_RULE = "custom_flag = rule(implementation = _custom_flag_impl, build_setting = config.string(flag = True))"

_RULE_ERROR_MSG = (
    "Do not define custom build settings with `rule(..., build_setting = ...)`; " +
    "define platform build settings in " +
    "`//build/bazel/config/variables/BUILD.bazel` instead. " +
    _DOCS_SUFFIX
)

def _load_msg(exported_name, raw_module_label):
    return (
        "Do not load `%s` from `%s` outside " % (exported_name, raw_module_label) +
        "`//build/bazel/config/variables/BUILD.bazel`; " +
        "only `BuildSettingInfo` may be loaded to read existing build settings. " +
        _DOCS_SUFFIX
    )

def _native_rule_msg(func_name):
    return (
        "Do not define build settings with `%s()`; " % func_name +
        "define platform build settings in " +
        "`//build/bazel/config/variables/BUILD.bazel` instead. " +
        _DOCS_SUFFIX
    )

def _run_build_settings_test(files):
    return run_lint_test(
        _bazel_build_settings,
        "bazel_build_settings",
        files,
    )

def test_disallowed_common_settings_loads():
    res = _run_build_settings_test({
        # Sibling files or subpackages next to the policy-exempt BUILD.bazel
        # files are NOT exempt.
        "build/bazel/config/variables/defs.bzl": _VIOLATION_LOAD + "\n",
        "build/bazel/versioning/subpkg/BUILD.bazel": _VIOLATION_LOAD + "\n",
        "pkg/BUILD.bazel": """
load("@bazel_skylib//rules:common_settings.bzl", "string_flag")
load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo", "bool_flag", "int_setting")
load("@@bazel_skylib//rules:common_settings.bzl", _custom_flag = "string_list_flag")
""",
        "pkg/defs.bzl": _VIOLATION_LOAD + "\n",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _load_msg("string_flag", "@bazel_skylib//rules:common_settings.bzl"),
            filepath = "build/bazel/config/variables/defs.bzl",
            line = 1,
            col = 50,
            end_col = 63,
        ),
        testing.finding(
            level = "error",
            message = _load_msg("string_flag", "@bazel_skylib//rules:common_settings.bzl"),
            filepath = "build/bazel/versioning/subpkg/BUILD.bazel",
            line = 1,
            col = 50,
            end_col = 63,
        ),
        testing.finding(
            level = "error",
            message = _load_msg("string_flag", "@bazel_skylib//rules:common_settings.bzl"),
            filepath = "pkg/BUILD.bazel",
            line = 2,
            col = 50,
            end_col = 63,
        ),
        testing.finding(
            level = "error",
            message = _load_msg("bool_flag", "@bazel_skylib//rules:common_settings.bzl"),
            filepath = "pkg/BUILD.bazel",
            line = 3,
            col = 70,
            end_col = 81,
        ),
        testing.finding(
            level = "error",
            message = _load_msg("int_setting", "@bazel_skylib//rules:common_settings.bzl"),
            filepath = "pkg/BUILD.bazel",
            line = 3,
            col = 83,
            end_col = 96,
        ),
        testing.finding(
            level = "error",
            message = _load_msg("string_list_flag", "@@bazel_skylib//rules:common_settings.bzl"),
            filepath = "pkg/BUILD.bazel",
            line = 4,
            col = 51,
            end_col = 84,
        ),
        testing.finding(
            level = "error",
            message = _load_msg("string_flag", "@bazel_skylib//rules:common_settings.bzl"),
            filepath = "pkg/defs.bzl",
            line = 1,
            col = 50,
            end_col = 63,
        ),
    ))

def test_disallowed_rule_build_setting():
    res = _run_build_settings_test({
        # Files next to the policy-exempt @fuchsia_rules_common BUILD.bazel
        # file are still checked.
        "build/bazel_sdk/fuchsia_rules_common/build_flags/defs.bzl": _VIOLATION_RULE + "\n",
        "pkg/multiline_rules.bzl": """
multiline_setting = rule(
    implementation = _multiline_impl,
    build_setting = config.string_list(
        flag = True,
    ),
)
""",
        "pkg/rules.bzl": """
custom_flag = rule(implementation = _custom_flag_impl, build_setting = config.string(flag = True))
native_flag = native.rule(implementation = _native_flag_impl, build_setting = config.bool())
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _RULE_ERROR_MSG,
            filepath = "build/bazel_sdk/fuchsia_rules_common/build_flags/defs.bzl",
            line = 1,
            col = 56,
            end_col = 98,
        ),
        testing.finding(
            level = "error",
            message = _RULE_ERROR_MSG,
            filepath = "pkg/multiline_rules.bzl",
            line = 4,
            end_line = 6,
            col = 5,
            end_col = 6,
        ),
        testing.finding(
            level = "error",
            message = _RULE_ERROR_MSG,
            filepath = "pkg/rules.bzl",
            line = 2,
            col = 56,
            end_col = 98,
        ),
        testing.finding(
            level = "error",
            message = _RULE_ERROR_MSG,
            filepath = "pkg/rules.bzl",
            line = 3,
            col = 63,
            end_col = 92,
        ),
    ))

def test_disallowed_native_build_setting_rules():
    res = _run_build_settings_test({
        "pkg/BUILD.bazel": "\n" + _VIOLATION_LABEL_FLAG + """
label_setting(name = "local_label_setting", build_setting_default = ":default_target")
""",
        # Macros that call the `native.` forms define build settings too.
        "pkg/defs.bzl": """
def local_label_flag(name): native.label_flag(name = name, build_setting_default = ":default_target")
def local_label_setting(name): native.label_setting(name = name, build_setting_default = ":default_target")
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _native_rule_msg("label_flag"),
            filepath = "pkg/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 81,
        ),
        testing.finding(
            level = "error",
            message = _native_rule_msg("label_setting"),
            filepath = "pkg/BUILD.bazel",
            line = 3,
            col = 1,
            end_col = 87,
        ),
        testing.finding(
            level = "error",
            message = _native_rule_msg("label_flag"),
            filepath = "pkg/defs.bzl",
            line = 2,
            col = 29,
            end_col = 102,
        ),
        testing.finding(
            level = "error",
            message = _native_rule_msg("label_setting"),
            filepath = "pkg/defs.bzl",
            line = 3,
            col = 32,
            end_col = 108,
        ),
    ))

def test_allowed_build_settings():
    res = _run_build_settings_test({
        "pkg/BUILD.bazel": """
load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load("//pkg:custom_helpers.bzl", "custom_helper", "string_flag")

custom_helper(
    name = "helper_target",
    build_setting = "not_a_rule_definition",
)

string_flag(
    name = "local_macro_target",
)
""",
        "pkg/rules.bzl": '''
"""Module docstring mentioning @bazel_skylib//rules:common_settings.bzl and build_setting."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load("@@bazel_skylib//rules:common_settings.bzl", _BuildSettingInfo = "BuildSettingInfo")

def _reader_rule_impl(ctx):
    if ctx.attr.mode == "@bazel_skylib//rules:common_settings.bzl":
        fail("Unexpected build_setting value")
    return [ctx.attr.flag[BuildSettingInfo], _BuildSettingInfo]

reader_rule = rule(
    doc = "Reads BuildSettingInfo without defining a build_setting.",
    implementation = _reader_rule_impl,
    attrs = {
        "flag": attr.label(providers = [BuildSettingInfo]),
        "mode": attr.string(),
    },
)

# `build_setting = None` is Bazel's default and does not define a build setting.
default_build_setting_rule = rule(
    implementation = _reader_rule_impl,
    build_setting = None,
)

helper_result = helper_namespace.rule(build_setting = "not_starlark_rule")
helper_label_flag = helper_namespace.label_flag(name = "not_native_label_flag")
''',
    })
    asserts.eq(res.findings, ())

def test_policy_exempt_paths():
    res = _run_build_settings_test({
        "build/bazel/config/variables/BUILD.bazel": _VIOLATION_LOAD + "\n",
        "build/bazel/versioning/BUILD.bazel": _VIOLATION_LOAD + "\n",
        # All files in the Bazel SDK's rules directory are exempt.
        "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/BUILD.bazel": _VIOLATION_LABEL_FLAG + "\n",
        "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/flags/BUILD.bazel": _VIOLATION_LOAD + "\n",
        "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/private/fuchsia_api_level.bzl": _VIOLATION_RULE + "\n",
        "build/bazel_sdk/fuchsia_rules_common/build_flags/BUILD.bazel": _VIOLATION_LOAD + "\n",
    })
    asserts.eq(res.findings, ())

def test_ignored_file_types():
    res = _run_build_settings_test({
        "MODULE.bazel": _VIOLATION_LOAD + "\n",
        "REPO.bazel": _VIOLATION_RULE + "\n",
        "WORKSPACE.bazel": _VIOLATION_LABEL_FLAG + "\n",
    })
    asserts.eq(res.findings, ())

def run_build_settings_tests():
    """Runs all build_settings tests."""
    test_disallowed_common_settings_loads()
    test_disallowed_rule_build_setting()
    test_disallowed_native_build_setting_rules()
    test_allowed_build_settings()
    test_policy_exempt_paths()
    test_ignored_file_types()
