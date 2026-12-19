# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks that Bazel files use Fuchsia-specific rule wrappers instead of upstream rules."""

import ast
import dataclasses
from collections.abc import Sequence

from framework import (
    BazelCheck,
    CallInfo,
    FileContext,
    FileKind,
    normalize_repo_prefix,
    register_check,
)

_REFERENCE_URL = "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/common#use-fuchsia-specific-wrappers"

_CC_MODULE_PREFIX = "@rules_cc//"
_GO_MODULE_PREFIXES = ("@io_bazel_rules_go//", "@rules_go//")
_PYTHON_MODULE_PREFIX = "@rules_python//"
_RUST_MODULE_PREFIX = "@rules_rust//"
_SHELL_MODULE_PREFIX = "@rules_shell//"

# Files that load from the Fuchsia Bazel SDK define SDK-based targets and must
# not load platform //build/bazel/rules/... wrappers.
_SDK_LOAD_PREFIXES = (
    "@fuchsia_sdk//",
    "@internal_sdk//",
    "@rules_fuchsia//fuchsia",
)

# Dependency prefixes that identify an SDK-based target when referenced outside
# an SDK-only branch of a dual-mode select().
_SDK_DEP_PREFIXES = (
    "@fuchsia_sdk//",
    "@internal_sdk//",
)

# Dependency keyword arguments inspected on wrapped rule calls.
_DEP_ATTRS = (
    "deps",
    "implementation_deps",
    "dynamic_deps",
    "proc_macro_deps",
    "link_deps",
)

_IS_FUCHSIA_PLATFORM_CONDITION = "//build/bazel/platforms:is_fuchsia_platform"
_IS_FUCHSIA_WITH_SDK_RULES_CONDITION = (
    "//build/bazel/platforms:is_fuchsia_with_sdk_rules"
)
_FUCHSIA_OS_CONDITION = "@platforms//os:fuchsia"
_CONDITIONS_DEFAULT = "//conditions:default"


@dataclasses.dataclass(frozen=True)
class _WrapperSpec:
    wrapper_name: str
    wrapper_module: str
    disallowed_module_prefix: str | tuple[str, ...]
    alt_wrapper_name: str | None = None
    alt_wrapper_module: str | None = None


_WRAPPED_RULES: dict[str, _WrapperSpec] = {
    "cc_binary": _WrapperSpec(
        wrapper_name="fx_cc_binary",
        wrapper_module="//build/bazel/rules/cc:fx_cc_binary.bzl",
        disallowed_module_prefix=_CC_MODULE_PREFIX,
    ),
    "cc_library": _WrapperSpec(
        wrapper_name="fx_cc_library",
        wrapper_module="//build/bazel/rules/cc:fx_cc_library.bzl",
        disallowed_module_prefix=_CC_MODULE_PREFIX,
        alt_wrapper_name="fx_cc_{source,static}_library_zx",
        alt_wrapper_module="//build/bazel/rules/cc:fx_cc_{source,static}_library_zx.bzl",
    ),
    "cc_shared_library": _WrapperSpec(
        wrapper_name="fx_cc_shared_library",
        wrapper_module="//build/bazel/rules/cc:fx_cc_shared_library.bzl",
        disallowed_module_prefix=_CC_MODULE_PREFIX,
        alt_wrapper_name="fx_cc_shared_library_zx",
        alt_wrapper_module="//build/bazel/rules/cc:fx_cc_shared_library_zx.bzl",
    ),
    # We don't run C++ tests directly, so there is no need to use cc_test().
    "cc_test": _WrapperSpec(
        wrapper_name="fx_cc_binary",
        wrapper_module="//build/bazel/rules/cc:fx_cc_binary.bzl",
        disallowed_module_prefix=_CC_MODULE_PREFIX,
    ),
    "go_test": _WrapperSpec(
        wrapper_name="host_go_test",
        wrapper_module="//build/bazel/rules/host_tests:host_go_test.bzl",
        disallowed_module_prefix=_GO_MODULE_PREFIXES,
    ),
    "py_test": _WrapperSpec(
        wrapper_name="host_py_test",
        wrapper_module="//build/bazel/rules/host_tests:host_py_test.bzl",
        disallowed_module_prefix=_PYTHON_MODULE_PREFIX,
    ),
    "rust_binary": _WrapperSpec(
        wrapper_name="rustc_binary",
        wrapper_module="//build/bazel/rules/rust:rustc_binary.bzl",
        disallowed_module_prefix=_RUST_MODULE_PREFIX,
    ),
    "rust_dylib_library": _WrapperSpec(
        wrapper_name="rustc_dylib",
        wrapper_module="//build/bazel/rules/rust:rustc_dylib.bzl",
        disallowed_module_prefix=_RUST_MODULE_PREFIX,
    ),
    "rust_library": _WrapperSpec(
        wrapper_name="rustc_library",
        wrapper_module="//build/bazel/rules/rust:rustc_library.bzl",
        disallowed_module_prefix=_RUST_MODULE_PREFIX,
    ),
    "rust_library_group": _WrapperSpec(
        wrapper_name="rustc_library_group",
        wrapper_module="//build/bazel/rules/rust:rustc_library_group.bzl",
        disallowed_module_prefix=_RUST_MODULE_PREFIX,
    ),
    "rust_proc_macro": _WrapperSpec(
        wrapper_name="rustc_proc_macro",
        wrapper_module="//build/bazel/rules/rust:rustc_proc_macro.bzl",
        disallowed_module_prefix=_RUST_MODULE_PREFIX,
    ),
    "rust_test": _WrapperSpec(
        wrapper_name="rustc_test",
        wrapper_module="//build/bazel/rules/rust:rustc_test.bzl",
        disallowed_module_prefix=_RUST_MODULE_PREFIX,
    ),
    "sh_test": _WrapperSpec(
        wrapper_name="host_test",
        wrapper_module="//build/bazel/rules/host_tests:host_test.bzl",
        disallowed_module_prefix=_SHELL_MODULE_PREFIX,
    ),
}


def _loads_from_sdk(fc: FileContext) -> bool:
    """Returns True if `fc` loads from `@rules_fuchsia//fuchsia`, `@fuchsia_sdk//`, or `@internal_sdk//`."""
    return any(
        load.module_label.startswith(_SDK_LOAD_PREFIXES) for load in fc.loads
    )


def _select_dict_has_sdk_dep(dict_node: ast.Dict) -> bool:
    """Returns True if `dict_node` in `select(...)` introduces an SDK dep on in-tree builds."""
    normalized_keys = tuple(
        normalize_repo_prefix(key_node.value)
        if isinstance(key_node, ast.Constant)
        and isinstance(key_node.value, str)
        else None
        for key_node in dict_node.keys
    )

    has_platform_branch = _IS_FUCHSIA_PLATFORM_CONDITION in normalized_keys
    has_sdk_rules_branch = (
        _IS_FUCHSIA_WITH_SDK_RULES_CONDITION in normalized_keys
    )
    has_fuchsia_os_branch = _FUCHSIA_OS_CONDITION in normalized_keys
    has_default_branch = _CONDITIONS_DEFAULT in normalized_keys

    if has_platform_branch:
        # In-tree platform Fuchsia builds match `is_fuchsia_platform`, which is
        # more specific than `@platforms//os:fuchsia` and `//conditions:default`.
        skip_keys = frozenset(
            {
                _IS_FUCHSIA_WITH_SDK_RULES_CONDITION,
                _FUCHSIA_OS_CONDITION,
                _CONDITIONS_DEFAULT,
            }
        )
    elif has_sdk_rules_branch and (has_default_branch or has_fuchsia_os_branch):
        # Dual-mode select(): in-tree platform builds take
        # `@platforms//os:fuchsia` or `//conditions:default` rather than
        # `is_fuchsia_with_sdk_rules`.
        skip_keys = frozenset({_IS_FUCHSIA_WITH_SDK_RULES_CONDITION})
    else:
        skip_keys = frozenset()

    for norm_key, value_node in zip(normalized_keys, dict_node.values):
        if norm_key in skip_keys:
            continue
        if _expr_has_sdk_dep(value_node):
            return True
    return False


def _expr_has_sdk_dep(expr: ast.expr) -> bool:
    """Returns True if `expr` references an SDK dependency outside dual-mode branches."""
    if isinstance(expr, ast.Constant) and isinstance(expr.value, str):
        return normalize_repo_prefix(expr.value).startswith(_SDK_DEP_PREFIXES)

    if (
        isinstance(expr, ast.Call)
        and isinstance(expr.func, ast.Name)
        and expr.func.id == "select"
    ):
        if expr.args and isinstance(expr.args[0], ast.Dict):
            return _select_dict_has_sdk_dep(expr.args[0])
        return any(_expr_has_sdk_dep(arg) for arg in expr.args)

    if isinstance(expr, (ast.List, ast.Tuple, ast.Set)):
        return any(_expr_has_sdk_dep(elt) for elt in expr.elts)
    if isinstance(expr, ast.BinOp) and isinstance(expr.op, ast.Add):
        return _expr_has_sdk_dep(expr.left) or _expr_has_sdk_dep(expr.right)
    if isinstance(expr, ast.BoolOp):
        return any(_expr_has_sdk_dep(val) for val in expr.values)
    if isinstance(expr, ast.IfExp):
        return _expr_has_sdk_dep(expr.body) or _expr_has_sdk_dep(expr.orelse)
    if isinstance(expr, ast.ListComp):
        return _expr_has_sdk_dep(expr.elt) or any(
            _expr_has_sdk_dep(gen.iter) for gen in expr.generators
        )
    return False


def _is_sdk_target_call(call: CallInfo) -> bool:
    """Returns True if `call` has SDK dependencies on non-dual-mode branches."""
    for attr_name in _DEP_ATTRS:
        kw = call.keywords.get(attr_name)
        if kw is not None and _expr_has_sdk_dep(kw.value):
            return True
    return False


def _non_sdk_load_targets(
    fc: FileContext,
    calls_by_node: dict[ast.Call, CallInfo],
    name_nodes: dict[str, list[ast.Name]],
    local_name: str,
) -> tuple[bool, Sequence[str]]:
    """Checks whether a loaded symbol has any non-SDK uses in `fc`.

    Returns `(has_non_sdk_use, targets)` where `targets` lists the enclosing
    named targets for non-SDK uses (or `()` if unused or any non-SDK use is
    not inside a named statement call).
    """
    nodes = name_nodes.get(local_name, ())
    if not nodes:
        return True, ()

    has_unscoped_non_sdk_use = False
    non_sdk_targets: list[str] = []

    for node in nodes:
        parent = fc.parent(node)
        if (
            isinstance(parent, ast.Call)
            and parent.func is node
            and parent in calls_by_node
        ):
            if _is_sdk_target_call(calls_by_node[parent]):
                continue
            stmt_call = fc.enclosing_statement_call(parent)
        else:
            stmt_call = fc.enclosing_statement_call(node)

        if stmt_call is None or stmt_call.target_name is None:
            has_unscoped_non_sdk_use = True
        elif stmt_call.target_name not in non_sdk_targets:
            non_sdk_targets.append(stmt_call.target_name)

    if not non_sdk_targets and not has_unscoped_non_sdk_use:
        return False, ()
    return True, () if has_unscoped_non_sdk_use else tuple(non_sdk_targets)


def _resolve_wrapped_rule(fc: FileContext, call: CallInfo) -> str | None:
    """Returns the unwrapped rule name if `call` invokes a rule that has a Fuchsia wrapper."""
    if call.func_name in _WRAPPED_RULES:
        return call.func_name
    loaded = fc.loaded_symbols.get(call.func_name)
    if loaded is not None:
        module_label, exported_name = loaded
        spec = _WRAPPED_RULES.get(exported_name)
        if spec is not None and module_label.startswith(
            spec.disallowed_module_prefix
        ):
            return exported_name
    return None


@register_check
class NoUnwrappedUpstreamRuleUsesCheck(BazelCheck):
    """Requires Fuchsia-specific wrapper macros instead of upstream rules."""

    name = "bazel_no_unwrapped_upstream_rule_uses"
    file_kinds = frozenset({FileKind.BUILD, FileKind.BZL})
    policy_exempt_globs = (
        # Standalone workspace that only runs during development when updating
        # third-party Rust crates and cannot depend on platform wrappers under
        # //build/bazel/rules/.
        "build/bazel/update-rustc-third-party/**",
        # The Fuchsia C/C++, Rust, and host test wrapper macro implementations
        # themselves load and invoke the underlying upstream macros/rules.
        "build/bazel/rules/cc/private/*.bzl",
        "build/bazel/rules/host_tests/*.bzl",
        "build/bazel/rules/rust/**",
        # The Fuchsia Bazel SDK rules and tests cannot depend on platform
        # wrapper rules under //build/bazel/rules/. (Note: Other files that load
        # from `@fuchsia_sdk//`, `@internal_sdk//`, or `@rules_fuchsia//fuchsia`
        # define SDK-based targets and are exempted via `_loads_from_sdk()`,
        # and individual targets with SDK `deps` are exempted via
        # `_is_sdk_target_call()`.)
        "build/bazel_sdk/bazel_rules_fuchsia/**",
        "build/bazel_sdk/tests/**",
        # Standalone `#![no_std]` / `-nostdlib` static-PIE Rust binary macro;
        # cannot use `rustc_binary` because it unconditionally adds
        # `fdio_for_rust_stdlib` (pulling in libc, Scudo, and `PT_INTERP`).
        "build/vx/vx_rust_binary.bzl",
    )
    supports_allowlist = True
    supports_targets_allowlist = True

    def check_module(self, fc: FileContext) -> None:
        if _loads_from_sdk(fc):
            return

        calls_by_node = {call.node: call for call in fc.calls}
        name_nodes: dict[str, list[ast.Name]] | None = None

        for load in fc.loads:
            for local_name, exported_name, sym_node in load.symbols:
                spec = _WRAPPED_RULES.get(exported_name)
                if spec is None or not load.module_label.startswith(
                    spec.disallowed_module_prefix
                ):
                    continue
                if name_nodes is None:
                    name_nodes = {}
                    for node in ast.walk(fc.tree):
                        if isinstance(node, ast.Name):
                            name_nodes.setdefault(node.id, []).append(node)
                has_non_sdk_use, non_sdk_targets = _non_sdk_load_targets(
                    fc, calls_by_node, name_nodes, local_name
                )
                if not has_non_sdk_use:
                    continue
                alt = (
                    f" (or `{spec.alt_wrapper_name}` from `{spec.alt_wrapper_module}`"
                    " for Zircon libraries)"
                    if spec.alt_wrapper_name and spec.alt_wrapper_module
                    else ""
                )
                fc.report(
                    f"Do not load `{exported_name}` from `{load.raw_module_label}`; "
                    f"load `{spec.wrapper_name}` from `{spec.wrapper_module}`{alt} instead.",
                    sym_node,
                    level="error",
                    url=_REFERENCE_URL,
                    targets=non_sdk_targets,
                )

        for call in fc.calls:
            rule_name = _resolve_wrapped_rule(fc, call)
            if rule_name is None or _is_sdk_target_call(call):
                continue
            spec = _WRAPPED_RULES[rule_name]
            alt = (
                f" (or `{spec.alt_wrapper_name}()` from `{spec.alt_wrapper_module}`"
                " for Zircon libraries)"
                if spec.alt_wrapper_name and spec.alt_wrapper_module
                else ""
            )
            fc.report(
                f"Do not use `{rule_name}()`; "
                f"use `{spec.wrapper_name}()` from `{spec.wrapper_module}`{alt} instead.",
                call.node,
                level="error",
                url=_REFERENCE_URL,
            )
