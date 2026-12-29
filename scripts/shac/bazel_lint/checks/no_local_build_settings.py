# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks that `build_setting` definitions only appear in designated packages.

Enforces the following conditions outside policy-exempt paths:
1. Disallows loading any symbol other than `BuildSettingInfo` from
   `@bazel_skylib//rules:common_settings.bzl`.
2. Disallows passing a non-`None` `build_setting` argument to `rule()`.
3. Disallows calling the native `label_flag()` and `label_setting()` rules.
"""

import ast

from framework import (
    BazelCheck,
    CallInfo,
    FileContext,
    FileKind,
    LoadInfo,
    register_check,
)

_REFERENCE_URL = "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/common#do-not-define-local-build-settings"

_COMMON_SETTINGS_MODULE = "@bazel_skylib//rules:common_settings.bzl"
_ALLOWED_COMMON_SETTINGS_SYMBOL = "BuildSettingInfo"

# Native rules that define build settings without loading
# `@bazel_skylib//rules:common_settings.bzl` or calling `rule()`.
_NATIVE_BUILD_SETTING_RULES = frozenset({"label_flag", "label_setting"})

_RULE_BUILD_SETTING_ERROR_MSG = (
    "Do not define custom build settings with `rule(..., build_setting = ...)`; "
    "define platform build settings in "
    "`//build/bazel/config/variables/BUILD.bazel` instead."
)


def _load_error_message(exported_name: str, raw_module_label: str) -> str:
    return (
        f"Do not load `{exported_name}` from `{raw_module_label}` outside "
        "`//build/bazel/config/variables/BUILD.bazel`; "
        "only `BuildSettingInfo` may "
        "be loaded to read existing build settings."
    )


def _native_rule_error_message(func_name: str) -> str:
    return (
        f"Do not define build settings with `{func_name}()`; "
        "define platform build settings in "
        "`//build/bazel/config/variables/BUILD.bazel` instead."
    )


@register_check
class NoLocalBuildSettingsCheck(BazelCheck):
    """Disallows `build_setting` definitions outside designated packages."""

    name = "bazel_no_local_build_settings"
    file_kinds = frozenset({FileKind.BUILD, FileKind.BZL})
    policy_exempt_globs = (
        # Canonical location for platform build configuration variables.
        "build/bazel/config/variables/BUILD.bazel",
        # API level build setting (primarily configured within the build).
        "build/bazel/versioning/BUILD.bazel",
        # Build settings used within @fuchsia_rules_common.
        "build/bazel_sdk/fuchsia_rules_common/build_flags/BUILD.bazel",
        # The Bazel SDK has its own build settings.
        "build/bazel_sdk/bazel_rules_fuchsia/**",
    )
    supports_allowlist = True
    supports_targets_allowlist = True

    def check_load(self, fc: FileContext, load: LoadInfo) -> None:
        if load.module_label != _COMMON_SETTINGS_MODULE:
            return
        for _local_name, exported_name, sym_node in load.symbols:
            if exported_name != _ALLOWED_COMMON_SETTINGS_SYMBOL:
                fc.report(
                    _load_error_message(exported_name, load.raw_module_label),
                    sym_node,
                    level="error",
                    url=_REFERENCE_URL,
                )

    def check_call(self, fc: FileContext, call: CallInfo) -> None:
        # `label_flag()` and `label_setting()` (including their `native.`
        # forms) define build settings directly.
        if call.func_name in _NATIVE_BUILD_SETTING_RULES:
            fc.report(
                _native_rule_error_message(call.func_name),
                call.node,
                level="error",
                url=_REFERENCE_URL,
            )
            return

        if call.func_name != "rule":
            return
        if (kw := call.keywords.get("build_setting")) is None:
            return
        # `build_setting = None` is Bazel's default (for example, when a macro
        # forwards default `rule()` arguments) and does not define a build
        # setting.
        if isinstance(kw.value, ast.Constant) and kw.value.value is None:
            return
        fc.report(
            _RULE_BUILD_SETTING_ERROR_MSG,
            kw,
            level="error",
            url=_REFERENCE_URL,
        )
