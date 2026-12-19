# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks that Bazel files use `@<repo>` labels for registered repositories.

When a directory in the Fuchsia workspace is registered as an external
repository in `//build/bazel/toplevel.MODULE.bazel`, referencing targets or
`.bzl` files in that directory through main-repository `//...` labels causes
Bazel to analyze and build the project under two separate repositories.

This check dynamically parses `//build/bazel/toplevel.MODULE.bazel` (cached by
resolved path and file stat metadata) for `bazel_dep()` +
`local_path_override()`, `local_repository()`, and `new_local_repository()`
declarations to build a workspace-path-to-repository mapping, so the prohibited
prefix list always stays in sync with repository registrations. For each string
literal in `BUILD.bazel`, `*.BUILD.bazel`, and `*.bzl` files, any `//<path>`
(including `@//<path>` and `@@//<path>`) matching a registered repository path
on a package boundary is reported with the equivalent `@<repo>` label
suggestion.
"""

import ast
from pathlib import Path

from framework import (
    BazelCheck,
    FileContext,
    FileKind,
    StringInfo,
    normalize_repo_prefix,
    register_check,
)

_REFERENCE_URL = "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/common#prohibited-label-patterns"

_TOPLEVEL_MODULE_REL_PATH = Path("build/bazel/toplevel.MODULE.bazel")

# Built-in Bazel local repository rule names that bind a workspace `path` to a
# repository `name`.
_LOCAL_REPO_RULE_NAMES: frozenset[str] = frozenset(
    {"local_repository", "new_local_repository"}
)

# Cache mapping resolved `toplevel.MODULE.bazel` path ->
# `((st_mtime_ns, st_size), ((repo_path, repo_name), ...))` sorted longest
# `repo_path` first so nested repository paths match most specifically.
_REPO_CACHE: dict[
    Path, tuple[tuple[int, int], tuple[tuple[str, str], ...]]
] = {}


def _const_str(node: ast.expr | None) -> str | None:
    """Returns the string value of `node` if it is a string literal, else None."""
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    return None


def _call_arg_str(
    call: ast.Call, keyword: str, pos_index: int | None = None
) -> str | None:
    """Extracts a string literal argument by keyword name or optional position."""
    for kw in call.keywords:
        if kw.arg == keyword:
            return _const_str(kw.value)
    if pos_index is not None and pos_index < len(call.args):
        return _const_str(call.args[pos_index])
    return None


def _normalize_repo_path(raw: str) -> str | None:
    """Normalizes a workspace-relative repository `path` from `MODULE.bazel`."""
    path = raw.strip()
    while path.startswith("./"):
        path = path[2:]
    path = path.rstrip("/")
    if not path or path.startswith(("/", "@")):
        return None
    if ".." in path.split("/"):
        return None
    return path


def _parse_registered_repos(
    source: str, filename: str
) -> tuple[tuple[str, str], ...]:
    """Parses `toplevel.MODULE.bazel` into `(repo_path, repo_name)` pairs.

    Pass 1 collects apparent `repo_name` mappings from `bazel_dep()` calls and
    any variable names bound via `use_repo_rule()` to `local_repository` or
    `new_local_repository`.

    Pass 2 maps `local_path_override()` and local repository rule calls with
    workspace-relative `path` literals to their apparent repository names.
    """
    tree = ast.parse(source, filename=filename)

    # Pass 1: Gather `bazel_dep()` apparent repo names and `use_repo_rule()`
    # bindings for `local_repository` / `new_local_repository`.
    dep_repo_names: dict[str, str] = {}
    local_repo_funcs: set[str] = set(_LOCAL_REPO_RULE_NAMES)

    for stmt in tree.body:
        if (
            isinstance(stmt, ast.Expr)
            and isinstance(stmt.value, ast.Call)
            and isinstance(stmt.value.func, ast.Name)
            and stmt.value.func.id == "bazel_dep"
        ):
            mod_name = _call_arg_str(stmt.value, "name", 0)
            repo_name = _call_arg_str(stmt.value, "repo_name")
            if mod_name:
                dep_repo_names[mod_name] = repo_name or mod_name
        elif (
            isinstance(stmt, ast.Assign)
            and len(stmt.targets) == 1
            and isinstance(stmt.targets[0], ast.Name)
            and isinstance(stmt.value, ast.Call)
            and isinstance(stmt.value.func, ast.Name)
            and stmt.value.func.id == "use_repo_rule"
        ):
            rule_name = _call_arg_str(stmt.value, "rule_name", 1)
            if rule_name in _LOCAL_REPO_RULE_NAMES:
                local_repo_funcs.add(stmt.targets[0].id)

    # Pass 2: Extract `(workspace_path, apparent_repo_name)` pairs from
    # `local_path_override()` and local repository rule invocations.
    path_to_repo: dict[str, str] = {}

    for stmt in tree.body:
        if not (
            isinstance(stmt, ast.Expr)
            and isinstance(stmt.value, ast.Call)
            and isinstance(stmt.value.func, ast.Name)
        ):
            continue
        call = stmt.value
        func_name = call.func.id

        if func_name == "local_path_override":
            mod_name = _call_arg_str(call, "module_name", 0)
            raw_path = _call_arg_str(call, "path", 1)
            if mod_name and raw_path:
                norm_path = _normalize_repo_path(raw_path)
                if norm_path:
                    path_to_repo[norm_path] = dep_repo_names.get(
                        mod_name, mod_name
                    )
        elif func_name in local_repo_funcs:
            repo_name = _call_arg_str(call, "name")
            raw_path = _call_arg_str(call, "path")
            if repo_name and raw_path:
                norm_path = _normalize_repo_path(raw_path)
                if norm_path:
                    path_to_repo[norm_path] = repo_name

    # Sort longest path first so nested registered paths match before ancestors.
    return tuple(
        sorted(path_to_repo.items(), key=lambda item: (-len(item[0]), item[0]))
    )


def _load_registered_repos(fuchsia_dir: Path) -> tuple[tuple[str, str], ...]:
    """Loads and caches registered repo mappings from `toplevel.MODULE.bazel`."""
    module_path = (fuchsia_dir / _TOPLEVEL_MODULE_REL_PATH).resolve()
    stat = module_path.stat()
    stamp = (stat.st_mtime_ns, stat.st_size)

    cached = _REPO_CACHE.get(module_path)
    if cached is not None and cached[0] == stamp:
        return cached[1]

    source = module_path.read_bytes().decode("utf-8", errors="replace")
    repos = _parse_registered_repos(source, str(module_path))
    _REPO_CACHE[module_path] = (stamp, repos)
    return repos


def _match_registered_repo(
    label: str, repos: tuple[tuple[str, str], ...]
) -> tuple[str, str, str] | None:
    """Matches a main-repository label against registered repo paths.

    Returns `(repo_path, repo_name, replacement_label)` if `label` is a `//...`
    (or `@//...` / `@@//...`) label targeting a registered repository directory,
    otherwise `None`.
    """
    normalized = normalize_repo_prefix(label)
    if not normalized.startswith("//"):
        return None
    rest = normalized[2:]
    for repo_path, repo_name in repos:
        if rest == repo_path:
            last_segment = repo_path.rsplit("/", 1)[-1]
            if last_segment == repo_name:
                return repo_path, repo_name, f"@{repo_name}"
            return repo_path, repo_name, f"@{repo_name}//:{last_segment}"
        if rest.startswith(f"{repo_path}:"):
            suffix = rest[len(repo_path) :]
            return repo_path, repo_name, f"@{repo_name}//{suffix}"
        if rest.startswith(f"{repo_path}/"):
            suffix = rest[len(repo_path) + 1 :]
            return repo_path, repo_name, f"@{repo_name}//{suffix}"
    return None


@register_check
class NoMainRepoLabelsForExternalReposCheck(BazelCheck):
    """Disallows `//...` labels for projects registered as repositories in `toplevel.MODULE.bazel`."""

    name = "bazel_no_main_repo_labels_for_external_repos"
    file_kinds = frozenset({FileKind.BUILD, FileKind.BZL})
    supports_allowlist = True
    supports_targets_allowlist = True

    def check_module(self, fc: FileContext) -> None:
        # Validate and warm the `toplevel.MODULE.bazel` cache even for files
        # containing no `//` label literals.
        _load_registered_repos(fc.fuchsia_dir)

    def check_string(self, fc: FileContext, s: StringInfo) -> None:
        if (
            s.is_docstring
            or s.in_compare
            or s.in_fail
            or s.keyword_arg == "doc"
        ):
            return
        if not s.value.startswith(("//", "@//", "@@//")):
            return
        repos = _load_registered_repos(fc.fuchsia_dir)
        match = _match_registered_repo(s.value, repos)
        if match is None:
            return
        repo_path, repo_name, replacement = match
        fc.report_string(
            f"Do not use main-repository label `{s.value}` for directory "
            f"`{repo_path}` registered as `@{repo_name}` in "
            "`//build/bazel/toplevel.MODULE.bazel`; "
            f"use `{replacement}` instead.",
            s.node,
            s.value,
            level="error",
            url=_REFERENCE_URL,
        )
