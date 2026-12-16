# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Lazy AST resolver for discoverable Bazel test rules and wrapper macros.

Resolves which symbols loaded in a `BUILD.bazel` file produce targets
discovered by `regenerator.py` from `bazel_test_suite()` patterns (`host_test`,
`fx_test`, and `fx_bootfs_test`), by starting from those three leaf rules and
lazily parsing loaded `.bzl` files on disk (cached per process).
"""

import ast
from collections.abc import Mapping
from pathlib import Path, PurePosixPath
from types import MappingProxyType

from framework import FileContext, normalize_repo_prefix

_HOST_TESTS = "//build/bazel/rules/host_tests"
_TESTING = "//build/bazel/rules/testing"

# Leaf test rules matched by `//build/bazel/scripts/bazel_tests_utils.py`
# (`_RuleKind`), keyed by `(normalized_bzl_label, exported_symbol)`.
# LINT.IfChange(leaf_test_rules)
LEAF_TEST_RULES: Mapping[tuple[str, str], str] = MappingProxyType(
    {
        (f"{_HOST_TESTS}:host_test.bzl", "host_test"): "host",
        (f"{_TESTING}:fx_test.bzl", "fx_test"): "device",
        (f"{_TESTING}:fx_bootfs_test.bzl", "fx_bootfs_test"): "bootfs",
    }
)
# LINT.ThenChange(//build/bazel/scripts/bazel_tests_utils.py:test_rule_kinds)

# Per-process cache mapping `(root, fuchsia_dir, subrepo_prefix, bzl_label)` to
# `{exported_sym: kind}`.
_BZL_EXPORTS_CACHE: dict[tuple[Path, Path, str, str], Mapping[str, str]] = {}


def normalize_module_label(mod: str, pkg: str) -> str:
    """Normalizes a `load()` module label, resolving package-relative `:foo.bzl`."""
    normalized = normalize_repo_prefix(mod)
    if normalized.startswith(":"):
        return f"//{normalized}" if pkg == "." else f"//{pkg}{normalized}"
    return normalized


def _resolve_bzl_path(
    mod_label: str,
    root: Path,
    fuchsia_dir: Path,
    subrepo_prefix: str,
) -> Path | None:
    """Resolves a normalized `//pkg:file.bzl` label to a file on disk, if present."""
    if not mod_label.startswith("//") or ":" not in mod_label:
        return None
    pkg_part, file_part = mod_label[2:].split(":", 1)
    rel_path = f"{pkg_part}/{file_part}" if pkg_part else file_part

    candidates: list[Path] = []
    if subrepo_prefix:
        if rel_path.startswith(subrepo_prefix + "/"):
            candidates.append(
                root / rel_path.removeprefix(subrepo_prefix + "/")
            )
        candidates.append(fuchsia_dir / rel_path)
    else:
        candidates.append(root / rel_path)
        if fuchsia_dir != root:
            candidates.append(fuchsia_dir / rel_path)

    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def expr_contains_manual_tag(expr: ast.expr) -> bool:
    """Returns True if a `tags` AST expression statically contains `"manual"`."""
    if isinstance(expr, (ast.List, ast.Tuple)):
        return any(
            isinstance(elt, ast.Constant) and elt.value == "manual"
            for elt in expr.elts
        )
    if isinstance(expr, ast.BinOp) and isinstance(expr.op, ast.Add):
        return expr_contains_manual_tag(expr.left) or expr_contains_manual_tag(
            expr.right
        )
    return False


def _macro_impl_name(call: ast.Call) -> str | None:
    """Returns the `implementation` identifier for a `macro(...)` call, if static."""
    for kw in call.keywords:
        if kw.arg == "implementation" and isinstance(kw.value, ast.Name):
            return kw.value.id
    return None


def _extract_bzl_loads(
    tree: ast.Module, pkg: str
) -> dict[str, tuple[str, str]]:
    """Extracts `{local_name: (normalized_mod_label, exported_name)}` from `load()` calls."""
    loaded: dict[str, tuple[str, str]] = {}
    for stmt in tree.body:
        if not (
            isinstance(stmt, ast.Expr)
            and isinstance(stmt.value, ast.Call)
            and isinstance(stmt.value.func, ast.Name)
            and stmt.value.func.id == "load"
            and stmt.value.args
            and isinstance(stmt.value.args[0], ast.Constant)
            and isinstance(stmt.value.args[0].value, str)
        ):
            continue
        mod_label = normalize_module_label(stmt.value.args[0].value, pkg)
        for arg in stmt.value.args[1:]:
            if isinstance(arg, ast.Constant) and isinstance(arg.value, str):
                loaded[arg.value] = (mod_label, arg.value)
        for kw in stmt.value.keywords:
            if (
                kw.arg is not None
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                loaded[kw.arg] = (mod_label, kw.value.value)
    return loaded


def _forwards_primary_name(fn: ast.FunctionDef, call: ast.Call) -> bool:
    """Returns True if `call` forwards `fn`'s `name` (or `**kwargs`) as `name`.

    Macros like `rustc_library` (via `with_host_unit_tests`) create auxiliary
    `<name>_test` subtargets rather than making the macro call itself a test
    target. Requiring `name = name` (or forwarded `**kwargs` without overriding
    `name`) restricts propagation to macros whose primary target is the test
    itself.
    """
    param_names = {arg.arg for arg in fn.args.args + fn.args.kwonlyargs}
    has_name_param = "name" in param_names
    has_fn_kwargs = fn.args.kwarg is not None
    if not has_name_param and not has_fn_kwargs:
        return False

    name_kw = next((kw for kw in call.keywords if kw.arg == "name"), None)
    call_has_kwargs = any(kw.arg is None for kw in call.keywords)
    if name_kw is not None:
        return (
            has_name_param
            and isinstance(name_kw.value, ast.Name)
            and name_kw.value.id == "name"
        )
    return call_has_kwargs and has_fn_kwargs


def _resolve_bzl_exports(
    mod_label: str,
    root: Path,
    fuchsia_dir: Path,
    subrepo_prefix: str,
    visiting: set[str],
) -> tuple[Mapping[str, str], bool]:
    """Resolves discoverable test symbols exported by `mod_label`.

    Returns `(exports, hit_cycle)` where:
    - `exports` maps each exported test rule/wrapper symbol name in `mod_label`
      to its leaf test kind (`"host"`, `"device"`, or `"bootfs"`).
    - `hit_cycle` is True if recursive resolution encountered an active `.bzl`
      load cycle in `visiting`, signaling callers not to cache partial results.
    """
    cache_key = (root, fuchsia_dir, subrepo_prefix, mod_label)
    cached = _BZL_EXPORTS_CACHE.get(cache_key)
    if cached is not None:
        return cached, False
    if mod_label in visiting:
        return MappingProxyType({}), True

    visiting.add(mod_label)
    hit_cycle = False
    try:
        path = _resolve_bzl_path(mod_label, root, fuchsia_dir, subrepo_prefix)
        if path is None:
            empty: Mapping[str, str] = MappingProxyType({})
            _BZL_EXPORTS_CACHE[cache_key] = empty
            return empty, False

        try:
            source = path.read_bytes().decode("utf-8", errors="replace")
            tree = ast.parse(source, filename=str(path))
        except (OSError, SyntaxError):
            empty = MappingProxyType({})
            _BZL_EXPORTS_CACHE[cache_key] = empty
            return empty, False

        pkg = mod_label[2:].split(":", 1)[0] or "."
        local_test_rules: dict[str, str] = {}
        for local_name, (sub_mod, exported_name) in _extract_bzl_loads(
            tree, pkg
        ).items():
            kind = LEAF_TEST_RULES.get((sub_mod, exported_name))
            if kind is None:
                sub_exports, sub_cycle = _resolve_bzl_exports(
                    sub_mod, root, fuchsia_dir, subrepo_prefix, visiting
                )
                hit_cycle = hit_cycle or sub_cycle
                kind = sub_exports.get(exported_name)
            if kind is not None:
                local_test_rules[local_name] = kind

        for (leaf_mod, leaf_sym), leaf_kind in LEAF_TEST_RULES.items():
            if leaf_mod == mod_label:
                local_test_rules[leaf_sym] = leaf_kind

        if not local_test_rules:
            empty = MappingProxyType({})
            if not hit_cycle:
                _BZL_EXPORTS_CACHE[cache_key] = empty
            return empty, hit_cycle

        defs: dict[str, ast.FunctionDef] = {}
        assigns: dict[str, ast.Assign] = {}
        for stmt in tree.body:
            if isinstance(stmt, ast.FunctionDef):
                defs[stmt.name] = stmt
            elif (
                isinstance(stmt, ast.Assign)
                and len(stmt.targets) == 1
                and isinstance(stmt.targets[0], ast.Name)
            ):
                assigns[stmt.targets[0].id] = stmt

        changed = True
        while changed:
            changed = False
            for fn_name, fn in defs.items():
                if fn_name in local_test_rules:
                    continue
                for node in ast.walk(fn):
                    if not (
                        isinstance(node, ast.Call)
                        and isinstance(node.func, ast.Name)
                        and node.func.id in local_test_rules
                    ):
                        continue
                    tags_kw = next(
                        (kw for kw in node.keywords if kw.arg == "tags"), None
                    )
                    if tags_kw is not None and expr_contains_manual_tag(
                        tags_kw.value
                    ):
                        continue
                    if not _forwards_primary_name(fn, node):
                        continue
                    local_test_rules[fn_name] = local_test_rules[node.func.id]
                    changed = True
                    break

            for var_name, assign in assigns.items():
                if var_name in local_test_rules:
                    continue
                val = assign.value
                target_kind: str | None = None
                if isinstance(val, ast.Name) and val.id in local_test_rules:
                    target_kind = local_test_rules[val.id]
                elif (
                    isinstance(val, ast.Call)
                    and isinstance(val.func, ast.Name)
                    and val.func.id == "macro"
                ):
                    impl_name = _macro_impl_name(val)
                    if impl_name is not None and impl_name in local_test_rules:
                        target_kind = local_test_rules[impl_name]
                if target_kind is not None:
                    local_test_rules[var_name] = target_kind
                    changed = True

        # Only symbols defined or assigned in this file are exported in Bazel
        # Starlark (load() statements are file-private).
        exports: Mapping[str, str] = MappingProxyType(
            {
                sym: kind
                for sym, kind in local_test_rules.items()
                if not sym.startswith("_") and (sym in defs or sym in assigns)
            }
        )
        if not hit_cycle:
            _BZL_EXPORTS_CACHE[cache_key] = exports
        return exports, hit_cycle
    finally:
        visiting.discard(mod_label)


def loaded_test_rules(fc: FileContext) -> dict[str, str]:
    """Returns `{local_name: kind}` for discoverable test rules loaded in `fc`."""
    pkg = PurePosixPath(fc.workspace_path).parent.as_posix()
    rules: dict[str, str] = {}
    visiting: set[str] = set()
    for local_name, (mod, exported_name) in fc.loaded_symbols.items():
        mod_label = normalize_module_label(mod, pkg)
        kind = LEAF_TEST_RULES.get((mod_label, exported_name))
        if kind is None:
            exports, _ = _resolve_bzl_exports(
                mod_label,
                fc.root,
                fc.fuchsia_dir,
                fc.subrepo_prefix,
                visiting,
            )
            kind = exports.get(exported_name)
        if kind is not None:
            rules[local_name] = kind
    return rules
