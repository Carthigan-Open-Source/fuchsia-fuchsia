# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks that discoverable Bazel test targets are covered by a GN `bazel_test_suite()`.

Every discoverable Bazel test target in a `BUILD.bazel` file (unless tagged
`"manual"`, which excludes it from Bazel wildcard patterns like `//...`) must
be matched by at least one ancestor `BUILD.gn` `bazel_test_suite()` target
whose `tests` patterns cover the target and whose unconditional `exclude_tests`
patterns do not exclude it.

Test rules and wrapper macros are resolved lazily from loaded `.bzl` files via
`test_rules_utils.loaded_test_rules(fc)`. Ancestor `BUILD.gn` files that
mention `bazel_test_suite` are parsed with `gn format --dump-tree=json` and
cached by resolved path and stat metadata.
"""

import dataclasses
import json
import platform
import subprocess
from collections.abc import Mapping
from pathlib import Path, PurePosixPath
from types import MappingProxyType
from typing import Any

from framework import (
    BazelCheck,
    CallInfo,
    FileContext,
    FileKind,
    normalize_repo_prefix,
    register_check,
)

from .test_rules_utils import (
    expr_contains_e2e_tag,
    expr_contains_manual_tag,
    loaded_e2e_tag_symbols,
    loaded_test_rules,
)

# LINT.IfChange(default_test_kinds)
_DEFAULT_TEST_KINDS: tuple[str, ...] = ("bootfs", "device", "host")
# LINT.ThenChange(//build/bazel/scripts/bazel_tests_utils.py:default_test_kinds)

_REFERENCE_URL = "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#connecting-to-gn"

_CIPD_PLATFORMS: Mapping[tuple[str, str], str] = MappingProxyType(
    {
        ("Linux", "x86_64"): "linux-x64",
        ("Linux", "aarch64"): "linux-arm64",
    }
)


@dataclasses.dataclass(frozen=True)
class _BazelTestSuite:
    """Parsed `bazel_test_suite()` metadata from a `BUILD.gn` file."""

    tests: tuple[str, ...]
    exclude_tests: tuple[str, ...]
    test_kinds: tuple[str, ...] = _DEFAULT_TEST_KINDS


def _has_manual_tag(call: CallInfo) -> bool:
    """Returns True if `call` has a `tags` argument containing `"manual"`."""
    kw = call.keywords.get("tags")
    return kw is not None and expr_contains_manual_tag(kw.value)


def _has_e2e_tag(call: CallInfo, e2e_tag_symbols: frozenset[str]) -> bool:
    """Returns True if `call` has a `tags` argument containing an E2E tag."""
    kw = call.keywords.get("tags")
    return kw is not None and expr_contains_e2e_tag(kw.value, e2e_tag_symbols)


def _find_gn_bin(fuchsia_dir: Path) -> Path:
    """Returns the prebuilt `gn` binary path under `fuchsia_dir`."""
    host_tag = _CIPD_PLATFORMS.get((platform.system(), platform.machine()))
    if host_tag is None:
        raise RuntimeError(
            f"Unsupported host platform: {platform.system()} {platform.machine()}"
        )
    direct = fuchsia_dir / "prebuilt" / "third_party" / "gn" / host_tag / "gn"
    if direct.exists():
        return direct
    # `cipd_prebuilt_file()` targets stage prebuilts under `build/prebuilt/...`
    # inside Bazel test runfiles.
    staged = (
        fuchsia_dir
        / "build"
        / "prebuilt"
        / "third_party"
        / "gn"
        / "prebuilt"
        / "third_party"
        / "gn"
        / host_tag
        / "gn"
    )
    if staged.exists():
        return staged
    return direct


def _decode_gn_string(raw: str) -> str | None:
    """Decodes a GN `LITERAL` string token (including quotes)."""
    if len(raw) < 2 or not (raw.startswith('"') and raw.endswith('"')):
        return None
    try:
        decoded = json.loads(raw)
        return decoded if isinstance(decoded, str) else None
    except json.JSONDecodeError:
        return raw[1:-1]


def _eval_gn_string_list(node: dict[str, Any]) -> list[str]:
    """Extracts string literals from a GN list expression."""
    node_type = node.get("type")
    if node_type == "LITERAL":
        decoded = _decode_gn_string(str(node.get("value", "")))
        return [decoded] if decoded is not None else []
    if node_type == "LIST":
        items: list[str] = []
        for child in node.get("child", []):
            items.extend(_eval_gn_string_list(child))
        return items
    if node_type == "BINARY":
        children = node.get("child", [])
        if len(children) != 2:
            return []
        op = node.get("value")
        left = _eval_gn_string_list(children[0])
        right = _eval_gn_string_list(children[1])
        if op == "+":
            return left + right
        if op == "-":
            drop = set(right)
            return [v for v in left if v not in drop]
    return []


def _apply_gn_list_op(
    existing: list[str],
    op: str,
    values: list[str],
    *,
    reset_on_assign: bool,
    apply_removals: bool = True,
) -> list[str]:
    """Applies a GN `=`, `+=`, or `-=` list operation to `existing`."""
    if op == "=" and reset_on_assign:
        return values
    if op == "-=":
        if not apply_removals:
            return existing
        drop = set(values)
        return [v for v in existing if v not in drop]
    return existing + values


def _collect_condition_attrs(
    cond_node: dict[str, Any],
    tests: list[str],
    exclude_tests: list[str],
    test_kinds: list[str],
) -> None:
    """Walks all branches (`then`, `else if`, `else`) of a GN `CONDITION` node."""
    # Children are `[cond_expr, then_block]` plus optional `else` block/condition.
    for branch in cond_node.get("child", [])[1:]:
        branch_type = branch.get("type")
        if branch_type == "BLOCK":
            _collect_suite_attrs(
                branch, tests, exclude_tests, test_kinds, conditional=True
            )
        elif branch_type == "CONDITION":
            _collect_condition_attrs(branch, tests, exclude_tests, test_kinds)


def _collect_suite_attrs(
    block: dict[str, Any],
    tests: list[str],
    exclude_tests: list[str],
    test_kinds: list[str],
    *,
    conditional: bool,
) -> bool:
    """Walks a `bazel_test_suite()` body block to populate suite attributes.

    Returns True if `test_kinds` was assigned unconditionally at top level.
    """
    has_unconditional_test_kinds = False
    for stmt in block.get("child", []):
        stmt_type = stmt.get("type")
        if stmt_type == "CONDITION":
            _collect_condition_attrs(stmt, tests, exclude_tests, test_kinds)
        elif stmt_type == "BINARY" and stmt.get("value") in ("=", "+=", "-="):
            children = stmt.get("child", [])
            if len(children) != 2:
                continue
            lhs, rhs = children
            if lhs.get("type") != "IDENTIFIER":
                continue
            name = lhs.get("value")
            op = str(stmt.get("value"))
            if name == "tests":
                values = _eval_gn_string_list(rhs)
                # Keep conditional `tests` branches additive (ignoring resets
                # and subtractions inside `if` blocks) so tests covered under
                # any GN branch are not treated as undiscovered.
                tests[:] = _apply_gn_list_op(
                    tests,
                    op,
                    values,
                    reset_on_assign=not conditional,
                    apply_removals=not conditional,
                )
            elif name == "exclude_tests" and not conditional:
                # Only unconditional top-level exclusions take a test out of a
                # suite; variant-gated blocks like `if (is_asan)` do not.
                values = _eval_gn_string_list(rhs)
                exclude_tests[:] = _apply_gn_list_op(
                    exclude_tests,
                    op,
                    values,
                    reset_on_assign=True,
                )
            elif name == "test_kinds":
                values = _eval_gn_string_list(rhs)
                if not conditional and op == "=":
                    has_unconditional_test_kinds = True
                test_kinds[:] = _apply_gn_list_op(
                    test_kinds,
                    op,
                    values,
                    reset_on_assign=not conditional,
                    apply_removals=not conditional,
                )
    return has_unconditional_test_kinds


def _extract_suites_from_ast(
    node: dict[str, Any], suites: list[_BazelTestSuite]
) -> None:
    """Recursively extracts all `bazel_test_suite()` calls from a GN JSON AST."""
    if (
        node.get("type") == "FUNCTION"
        and node.get("value") == "bazel_test_suite"
    ):
        for child in node.get("child", []):
            if child.get("type") == "BLOCK":
                tests: list[str] = []
                exclude_tests: list[str] = []
                test_kinds: list[str] = []
                has_unconditional_test_kinds = _collect_suite_attrs(
                    child, tests, exclude_tests, test_kinds, conditional=False
                )
                if has_unconditional_test_kinds:
                    resolved_kinds = tuple(test_kinds)
                elif test_kinds:
                    # Conditional-only `test_kinds` leaves the default kinds
                    # active on the false branch, so keep both.
                    resolved_kinds = tuple(
                        dict.fromkeys((*_DEFAULT_TEST_KINDS, *test_kinds))
                    )
                else:
                    resolved_kinds = _DEFAULT_TEST_KINDS
                suites.append(
                    _BazelTestSuite(
                        tests=tuple(tests),
                        exclude_tests=tuple(exclude_tests),
                        test_kinds=resolved_kinds,
                    )
                )
                return
    for child in node.get("child", []):
        _extract_suites_from_ast(child, suites)


def _parse_gn_bazel_test_suites(
    gn_bin: Path, gn_path: Path
) -> tuple[_BazelTestSuite, ...]:
    """Parses all `bazel_test_suite()` declarations from `gn_path` via `gn`."""
    res = subprocess.run(
        [str(gn_bin), "format", "--dump-tree=json", str(gn_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        detail = (res.stderr or res.stdout).strip()
        raise RuntimeError(
            f"gn format --dump-tree=json failed on {gn_path} "
            f"(exit {res.returncode}): {detail}"
        )
    try:
        tree = json.loads(res.stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"Invalid JSON from gn format --dump-tree=json on {gn_path}: {exc}"
        ) from exc
    if not isinstance(tree, dict):
        raise RuntimeError(
            f"Unexpected AST root type from gn format --dump-tree=json on "
            f"{gn_path}: {type(tree).__name__}"
        )
    suites: list[_BazelTestSuite] = []
    _extract_suites_from_ast(tree, suites)
    return tuple(suites)


def _pattern_matches_target(pattern: str, pkg: str, label: str | None) -> bool:
    """Returns True if a GN `bazel_test_suite()` pattern matches `label` or `pkg`.

    When `label` is `None` (e.g. a dynamically-named target in a list
    comprehension), only recursive wildcard patterns covering `pkg` match.
    """
    pattern = normalize_repo_prefix(pattern)
    if label is not None and pattern == label:
        return True
    if pattern == "//...":
        return True
    if pattern.startswith("//") and pattern.endswith("/..."):
        prefix = pattern[2:-4]
        return pkg == prefix or pkg.startswith(prefix + "/")
    return False


def _suite_covers_target(
    suite: _BazelTestSuite, pkg: str, label: str | None, kind: str
) -> bool:
    """Returns True if `suite` selects the target."""
    if kind not in suite.test_kinds:
        return False
    if not any(_pattern_matches_target(p, pkg, label) for p in suite.tests):
        return False
    return not any(
        _pattern_matches_target(p, pkg, label) for p in suite.exclude_tests
    )


def _resolve_gn_path(fc: FileContext, gn_rel_path: str) -> Path:
    """Resolves a workspace-relative `BUILD.gn` path on disk."""
    if fc.subrepo_prefix:
        prefix = fc.subrepo_prefix + "/"
        if gn_rel_path.startswith(prefix):
            return fc.root / gn_rel_path.removeprefix(prefix)
    return fc.fuchsia_dir / gn_rel_path


@register_check
class NoUndiscoveredTestTargetsCheck(BazelCheck):
    """Disallows runnable Bazel tests not covered by an ancestor GN `bazel_test_suite()`."""

    name = "bazel_no_undiscovered_test_targets"
    file_kinds = frozenset({FileKind.BUILD})
    policy_exempt_globs = (
        # The Bazel SDK has its own workspace and test runner, which don't use
        # tests.json.
        "build/bazel_sdk/**",
    )
    supports_allowlist = True
    supports_targets_allowlist = True

    def __init__(self) -> None:
        super().__init__()
        self._gn_suites_cache: dict[
            Path, tuple[int, int, tuple[_BazelTestSuite, ...]]
        ] = {}

    def _get_gn_suites(
        self, fuchsia_dir: Path, gn_path: Path
    ) -> tuple[_BazelTestSuite, ...]:
        try:
            st = gn_path.stat()
        except OSError:
            self._gn_suites_cache.pop(gn_path, None)
            return ()
        cached = self._gn_suites_cache.get(gn_path)
        if (
            cached is not None
            and cached[0] == st.st_mtime_ns
            and cached[1] == st.st_size
        ):
            return cached[2]
        contents = gn_path.read_text(encoding="utf-8", errors="replace")
        # Avoid spawning `gn` for the vast majority of BUILD.gn files that do
        # not declare any bazel_test_suite().
        if "bazel_test_suite" not in contents:
            suites: tuple[_BazelTestSuite, ...] = ()
        else:
            suites = _parse_gn_bazel_test_suites(
                _find_gn_bin(fuchsia_dir), gn_path
            )
        self._gn_suites_cache[gn_path] = (st.st_mtime_ns, st.st_size, suites)
        return suites

    def _is_covered_by_ancestor_suite(
        self, fc: FileContext, pkg: str, label: str | None, kind: str
    ) -> bool:
        cur = PurePosixPath(pkg)
        while cur.as_posix() != ".":
            gn_path = _resolve_gn_path(fc, f"{cur.as_posix()}/BUILD.gn")
            for suite in self._get_gn_suites(fc.fuchsia_dir, gn_path):
                if _suite_covers_target(suite, pkg, label, kind):
                    return True
            cur = cur.parent
        return False

    def check_module(self, fc: FileContext) -> None:
        # Ignore external-repo overlay templates (`*.BUILD.bazel`), whose
        # paths do not correspond to main-repo GN packages.
        if PurePosixPath(fc.path).name not in ("BUILD.bazel", "BUILD"):
            return
        test_rules = loaded_test_rules(fc)
        if not test_rules:
            return
        e2e_tag_symbols = loaded_e2e_tag_symbols(fc)
        pkg = PurePosixPath(fc.workspace_path).parent.as_posix()
        pkg_label = "//" if pkg == "." else f"//{pkg}"
        for call in fc.calls:
            kind = test_rules.get(call.func_name)
            if kind is None or _has_manual_tag(call):
                continue
            if kind == "host" and _has_e2e_tag(call, e2e_tag_symbols):
                kind = "e2e"

            label = (
                (
                    f"//:{call.target_name}"
                    if pkg == "."
                    else f"//{pkg}:{call.target_name}"
                )
                if call.target_name
                else None
            )
            if self._is_covered_by_ancestor_suite(fc, pkg, label, kind):
                continue

            target_desc = (
                f"`{label}`" if label is not None else f"in `{pkg_label}`"
            )
            e2e_hint = (
                ' (E2E tests require `"e2e"` in `test_kinds`)'
                if kind == "e2e"
                else ""
            )
            fc.report(
                f"Test target {target_desc} ({kind}) is not covered by any "
                f"ancestor `BUILD.gn` `bazel_test_suite()`{e2e_hint}. Add or "
                "update an ancestor `bazel_test_suite()` to include it or "
                'remove it from `exclude_tests`, or tag it `"manual"` if it '
                "should not run automatically.",
                call.node,
                level="error",
                url=_REFERENCE_URL,
            )
