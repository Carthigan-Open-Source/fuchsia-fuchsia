# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks Bazel files for colon-slash labels referencing subdirectory paths.

The Fuchsia Bazel style guide prohibits labels containing a slash (`/`) after
the colon (`:`), because reaching into subdirectories across package boundaries
couples callers to a package's internal layout and breaks when a subdirectory
becomes its own package.

Workspace root package labels (`//:sub/file`) are already enforced as errors by
`bazel_no_root_package_labels` (`no_root_package_labels.py`).
This sibling check currently emits `warning`-level findings for soft rollout
across pre-existing violations and covers three conditions:

1. Non-root main-repository labels whose target name contains `/` (for example,
   `//pkg:sub/file`, `@//pkg:sub/file`, `@@//pkg:sub/file`, and trailing-slash
   label prefixes like `//pkg:sub/`), including `load()` module labels.
   External repository labels (`@repo//...`) and `//third_party/golibs:` Go
   import-path aliases are excluded.
2. Relative labels starting with `:` whose target name contains `/` (for
   example, `:sub/file` or `load(":sub/defs.bzl", ...)`).
3. `exports_files([...])` calls that export subdirectory file paths containing
   `/` (for example, `exports_files(["meta/foo.cml"], ...)`), which can only be
   referenced by other packages via colon-slash labels. Direct string literals
   in lists, tuples, and `+` concatenations are inspected; `glob(...)` calls
   are skipped (already flagged by `bazel_no_glob`), as are monolithic
   root/external-repo template exports mirroring `no_root_package_labels.py`.

Strict label-character matching excludes non-label strings such as URLs, shell
commands, regexes, prose with whitespace, `:/...` PATH fragments, and format or
template strings containing `{`, `}`, or `%`. Docstrings, `doc = "..."` keyword
arguments, comparisons, and `fail()` messages are also skipped.
"""

import ast
import re
from collections.abc import Iterator
from pathlib import PurePosixPath

from framework import (
    ALL_BAZEL_FILE_KINDS,
    BazelCheck,
    CallInfo,
    FileContext,
    FileKind,
    StringInfo,
    normalize_repo_prefix,
    register_check,
)

_REFERENCE_URL = "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/common#prohibited-label-patterns"

# Normalized non-root main-repository label prefixes exempted as third-party
# integration exceptions per the style guide.
_ALLOWED_LABEL_PREFIXES: tuple[str, ...] = (
    # Auto-generated Go import-path aliases in //third_party/golibs/BUILD.bazel
    # (for example, `//third_party/golibs:google.golang.org/protobuf/proto`),
    # which `bazel2gn` explicitly expects and transforms.
    "//third_party/golibs:",
)

_TOPLEVEL_BUILD_PATH = "build/bazel/toplevel.BUILD.bazel"

# Subdirectory exports allowed in //build/bazel/toplevel.BUILD.bazel, matching
# `_WORKSPACE_ROOT_EXPORT_PREFIXES` in `no_root_package_labels.py`.
# LINT.IfChange(workspace_root_export_prefixes)
_TOPLEVEL_EXPORT_EXEMPT_PREFIXES: tuple[str, ...] = (
    "prebuilt/",
    "fuchsia_build_generated/",
    "integration/MILESTONE",
)
# LINT.ThenChange(//scripts/shac/bazel_lint/checks/no_root_package_labels.py:workspace_root_export_prefixes)

# Marker files indicating the root of a nested standalone Bazel workspace
# (such as `build/bazel_sdk/tests/` or `build/bazel_sdk/bazel_rules_fuchsia/`).
_WORKSPACE_BOUNDARY_FILES: tuple[str, ...] = (
    "MODULE.bazel",
    "WORKSPACE.bazel",
    "WORKSPACE.bzlmod",
    "WORKSPACE",
)

# External-repository root BUILD.bazel templates whose entire repository lives
# in a single monolithic package without child BUILD.bazel files.
_EXTERNAL_REPO_EXPORT_EXEMPT_FILES: frozenset[str] = frozenset(
    {
        "build/bazel/toolchains/rust/rust.BUILD.bazel",
        "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/workspace/clang_templates/fuchsia_clang.BUILD.bazel",
    }
)

# Restrict path segments to standard Bazel label characters so non-label strings
# (whitespace/prose, URLs, regexes, shell commands, template placeholders with
# `{}`/`%`, empty segments like `//` or `:/`) are never matched.
_LABEL_SEGMENT = r"[A-Za-z0-9_.\-+@]+"
_SUBDIR_TARGET = (
    rf"{_LABEL_SEGMENT}(?:/{_LABEL_SEGMENT})*/(?:{_LABEL_SEGMENT})?"
)
_MAIN_REPO_COLON_SLASH_RE = re.compile(
    rf"^//({_LABEL_SEGMENT}(?:/{_LABEL_SEGMENT})*):({_SUBDIR_TARGET})$"
)
_RELATIVE_COLON_SLASH_RE = re.compile(rf"^:({_SUBDIR_TARGET})$")
_EXPORT_SUBDIR_PATH_RE = re.compile(
    rf"^{_LABEL_SEGMENT}(?:/{_LABEL_SEGMENT})+$"
)


def _has_dot_segment(path: str) -> bool:
    """Returns True if any slash-separated segment of `path` is `.` or `..`."""
    return any(seg in (".", "..") for seg in path.split("/"))


def _split_subdir_target(target: str) -> tuple[str, str]:
    """Splits `sub/dir/name` into `("sub/dir", "name")` (or `("sub/dir", "")` for trailing `/`)."""
    subdir, leaf = target.rsplit("/", 1)
    return subdir, leaf


def _format_subpackage_label(
    pkg: str, subdir: str, leaf: str
) -> tuple[str, str]:
    """Returns `(target_dir, suggested_label)` for moving `subdir/leaf` out of `pkg`."""
    target_dir = f"//{pkg}/{subdir}" if pkg else f"//{subdir}"
    return target_dir, f"{target_dir}:{leaf}"


def _package_for_file(fc: FileContext) -> str | None:
    """Returns the Bazel package path for a BUILD file, or None if template-only.

    Used only to synthesize diagnostic suggestions (such as suggested
    `//<pkg>/...` targets); does not affect whether a finding is reported.

    When the file resides inside a nested standalone Bazel workspace (marked by
    a `MODULE.bazel`, `WORKSPACE.bazel`, `WORKSPACE.bzlmod`, or `WORKSPACE` file
    below the main workspace root), the returned package path is relative to the
    nearest enclosing sub-workspace root rather than the Fuchsia checkout root.
    """
    if fc.workspace_path == _TOPLEVEL_BUILD_PATH:
        return ""
    path = PurePosixPath(fc.workspace_path)
    # `*.BUILD.bazel` files (other than `toplevel.BUILD.bazel`) are templates
    # for standalone external repositories, so their directory in fuchsia.git
    # is not the Bazel package they define.
    if fc.kind == FileKind.BUILD and path.name not in ("BUILD.bazel", "BUILD"):
        return None
    ws_parent = path.parent
    subrepo = PurePosixPath(fc.subrepo_prefix) if fc.subrepo_prefix else None
    # Walk from `ws_parent` upward, stopping strictly below the main workspace
    # root (`.`), to detect nested standalone Bazel sub-workspaces.
    for candidate in (ws_parent, *ws_parent.parents):
        if candidate == PurePosixPath("."):
            break
        # Resolve paths inside the active repo against `fc.root` (handling
        # subrepo layouts/virtual test roots) and outer ancestors against
        # `fc.fuchsia_dir`.
        if subrepo is not None and candidate.is_relative_to(subrepo):
            disk_dir = fc.root / candidate.relative_to(subrepo)
        else:
            disk_dir = fc.fuchsia_dir / candidate
        if any(
            (disk_dir / marker).is_file()
            for marker in _WORKSPACE_BOUNDARY_FILES
        ):
            rel = ws_parent.relative_to(candidate).as_posix()
            return "" if rel == "." else rel
    return "" if ws_parent == PurePosixPath(".") else ws_parent.as_posix()


def _iter_exported_path_nodes(expr: ast.expr) -> Iterator[ast.Constant]:
    """Yields direct string literal nodes in an `exports_files()` `srcs` expression.

    Walks list/tuple literals and `+` concatenations while skipping call
    expressions such as `glob(...)`.
    """
    if isinstance(expr, (ast.List, ast.Tuple)):
        for elt in expr.elts:
            if isinstance(elt, ast.Constant) and isinstance(elt.value, str):
                yield elt
    elif isinstance(expr, ast.BinOp) and isinstance(expr.op, ast.Add):
        yield from _iter_exported_path_nodes(expr.left)
        yield from _iter_exported_path_nodes(expr.right)


def _is_exported_path_exempt(path: str, workspace_path: str) -> bool:
    """Returns True if `exports_files([path])` is policy-exempt in `workspace_path`."""
    if workspace_path == _TOPLEVEL_BUILD_PATH:
        return path.startswith(_TOPLEVEL_EXPORT_EXEMPT_PREFIXES)
    return workspace_path in _EXTERNAL_REPO_EXPORT_EXEMPT_FILES


@register_check
class NoColonSlashLabelsCheck(BazelCheck):
    """Warns on non-root colon-slash labels and subdirectory `exports_files()`."""

    name = "bazel_no_colon_slash_labels"
    file_kinds = ALL_BAZEL_FILE_KINDS
    supports_allowlist = True
    supports_targets_allowlist = True

    def check_string(self, fc: FileContext, s: StringInfo) -> None:
        if (
            s.is_docstring
            or s.in_compare
            or s.in_fail
            or s.keyword_arg == "doc"
        ):
            return

        raw = s.value
        normalized = normalize_repo_prefix(raw)

        # Condition 1: Non-root main-repository labels `//pkg:sub/target`
        # (including `@//` and `@@//`). Workspace root `//:` labels are handled
        # at error level by `bazel_no_root_package_labels`.
        if normalized.startswith("//"):
            if normalized.startswith("//:") or normalized.startswith(
                _ALLOWED_LABEL_PREFIXES
            ):
                return
            match = _MAIN_REPO_COLON_SLASH_RE.match(normalized)
            if match is None:
                return
            pkg, target = match.group(1), match.group(2)
            if _has_dot_segment(pkg) or _has_dot_segment(target):
                return
            subdir, leaf = _split_subdir_target(target)
            target_dir, suggested = _format_subpackage_label(pkg, subdir, leaf)
            if s.is_load_source:
                msg = (
                    f"Avoid colon-slash label `{raw}` in `load()`. "
                    f"Use `{suggested}` instead, adding a `BUILD.bazel` file to "
                    f"`{target_dir}` if needed."
                )
            else:
                msg = (
                    f"Avoid colon-slash label `{raw}`. "
                    f"Prefer `{suggested}` (adding a `BUILD.bazel` file to "
                    f"`{target_dir}` if needed), or expose a slash-free target "
                    f"(such as a `filegroup`) in `//{pkg}` when a subdirectory "
                    "cannot have its own `BUILD.bazel`."
                )
            fc.report_string(
                msg, s.node, raw, level="warning", url=_REFERENCE_URL
            )
            return

        # Condition 2: Relative labels `:sub/target` (in `load()` or attributes).
        if raw.startswith(":"):
            match = _RELATIVE_COLON_SLASH_RE.match(raw)
            if match is None:
                return
            target = match.group(1)
            if _has_dot_segment(target):
                return
            subdir, leaf = _split_subdir_target(target)
            # Only synthesize `//<pkg>/...` for BUILD files: in `.bzl` files,
            # non-`load()` labels may resolve in a caller's package, and
            # `load()` resolves relative to the nearest enclosing package rather
            # than `path.parent` when a subdirectory has no sibling BUILD.bazel.
            pkg = _package_for_file(fc) if fc.kind == FileKind.BUILD else None
            if s.is_load_source:
                if pkg is None:
                    msg = (
                        f"Avoid colon-slash label `{raw}` in `load()`. "
                        f"Add a `BUILD.bazel` file to `{subdir}/` and load "
                        f"`{leaf}` from that package instead."
                    )
                else:
                    target_dir, suggested = _format_subpackage_label(
                        pkg, subdir, leaf
                    )
                    msg = (
                        f"Avoid colon-slash label `{raw}` in `load()`. "
                        f"Use `{suggested}` instead, adding a `BUILD.bazel` "
                        f"file to `{target_dir}` if needed."
                    )
            elif pkg is None:
                msg = (
                    f"Avoid colon-slash label `{raw}`. "
                    f"For a file in the same package, omit the leading `:` "
                    f"(`{target}`); otherwise move the target into a "
                    f"`BUILD.bazel` file under `{subdir}/`."
                )
            else:
                target_dir, suggested = _format_subpackage_label(
                    pkg, subdir, leaf
                )
                msg = (
                    f"Avoid colon-slash label `{raw}`. "
                    f"For a file in this package, omit the leading `:` "
                    f"(`{target}`); otherwise move the target into "
                    f"`{target_dir}/BUILD.bazel` and reference `{suggested}`."
                )
            fc.report_string(
                msg, s.node, raw, level="warning", url=_REFERENCE_URL
            )

    def check_call(self, fc: FileContext, call: CallInfo) -> None:
        # Condition 3: `exports_files(["sub/file", ...])`, which forces
        # cross-package callers to use colon-slash labels.
        if call.func_name != "exports_files":
            return
        srcs_node: ast.expr | None = None
        if "srcs" in call.keywords:
            srcs_node = call.keywords["srcs"].value
        elif call.args:
            srcs_node = call.args[0]
        if srcs_node is None:
            return

        pkg = _package_for_file(fc) if fc.kind == FileKind.BUILD else None
        for str_node in _iter_exported_path_nodes(srcs_node):
            path = str_node.value
            # Strings starting with `:`, `//`, or `@` are handled by
            # `check_string` (if they contain a colon-slash).
            if "/" not in path or path.startswith((":", "//", "@")):
                continue
            if not _EXPORT_SUBDIR_PATH_RE.match(path) or _has_dot_segment(path):
                continue
            if _is_exported_path_exempt(path, fc.workspace_path):
                continue
            subdir, leaf = _split_subdir_target(path)
            if pkg is None:
                msg = (
                    f"Exporting subdirectory file `{path}` creates a "
                    "colon-slash label. "
                    f'Move `exports_files(["{leaf}"], ...)` into a '
                    f"`BUILD.bazel` file under `{subdir}/`, or wrap it in a "
                    "slash-free target (such as a `filegroup`) in the package "
                    "if the subdirectory cannot have its own `BUILD.bazel`."
                )
            else:
                created_label = f"//{pkg}:{path}" if pkg else f"//:{path}"
                target_dir, suggested = _format_subpackage_label(
                    pkg, subdir, leaf
                )
                msg = (
                    f"Exporting subdirectory file `{path}` creates a "
                    f"colon-slash label (`{created_label}`). "
                    f'Move `exports_files(["{leaf}"], ...)` into '
                    f"`{target_dir}/BUILD.bazel` (and reference `{suggested}`), "
                    "or wrap it in a slash-free target (such as a `filegroup`) "
                    "in this package if the subdirectory cannot have its own "
                    "`BUILD.bazel`."
                )
            fc.report_string(
                msg, str_node, path, level="warning", url=_REFERENCE_URL
            )
