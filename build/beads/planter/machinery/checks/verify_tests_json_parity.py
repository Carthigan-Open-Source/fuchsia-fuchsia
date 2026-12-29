#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Verifies <build dir>/tests.json parity across GN-to-Bazel migrations.

Enforces:
1. True product-root parity (no synthetic per-directory `:tests` root injection
   into the primary pass, catching severed parent `group("tests")` edges).
2. Off-CQ developer leaf test discovery via `fx gn refs` upward walk to the
   highest enclosing `group(...)` root (never skipping leaf packages that lack
   a local `group("tests")`).
3. Dual-build `-gn` (`gn_dual`) vs. `gn2gone` (`case3_gn2gone`) state machine:
   - Case 1 (full GN test removal, no `## BAZEL2GN SENTINEL` after):
     `1 gn -> 1 bazel`.
   - Case 2 (dual-build, `## BAZEL2GN SENTINEL` present after):
     `1 gn -> 1 bazel + 1 gn_dual` (or both host entries) unless attested via
     `Skipped-Dual-Tests:` or kept unmigrated above the sentinel.
   - Case 3 (`gn2gone` sentinel removal, sentinel present before and removed
     after): `1 bazel + 1 gn_dual -> 1 bazel` with
     `env_set(bazel) >= env_set(gn_dual)`.
4. Attribute parity (`os`, `cpu`, `environments` dimensions/tags,
   `log_settings.max_severity`, and `build_only` `false -> true` regressions).
5. Strict 1:1 `Renamed-Tests: <old> -> <new>` bijection and 1:1 same-package
   host wrapper matching.
6. Remediation guidance that forbids coding agents from waiving dropped tests
   via `disputed_findings` or inventing `Deleted-Tests:`.
"""

import argparse
import ast
import dataclasses
import json
import os
import re
import sys
from collections.abc import Callable, Mapping, Sequence
from typing import Any

SOURCE = "tests_json_parity"
MAX_DROPPED_FINDINGS = 25

SENTINEL_RE = re.compile(
    r"^##\s*BAZEL2GN SENTINEL|#LOCAL_BAZEL_BUILD_SENTINEL", re.M
)
NEEDS_ATTENTION_SKIP_RE = re.compile(
    r"^#\s*Needs reviewer attention \(bazel2gn skip\):", re.IGNORECASE
)
PKG_URL_RE = re.compile(r"^fuchsia-pkg://([^/]+)/([^#]+)#(.+)$")
COMPONENT_URL_PREFIXES = ("fuchsia-pkg://", "fuchsia-boot:///")

PRODUCT_TARGET_ROOT = "//bundles/buildbot/core"
PRODUCT_HOST_ROOT = "//bundles/buildbot/host"
_VENDOR_REPO_PREFIX_RE = re.compile(r"^(vendor/[^/]+)(?:/|$)")
ROOTS_MARKER = (
    "# Added by planter's tests_json_parity check; it restores this file."
)

GN_DIRECT_TEST_TEMPLATES = frozenset(
    {
        "test",
        "cc_test",
        "cc_test_executable",
        "rustc_test",
        "go_test",
        "python_host_test",
        "python_mobly_test",
        "host_test",
        "bootfs_test",
        "fuchsia_unittest_package",
        "fuchsia_test_package",
        "fuchsia_fuzzer_package",
    }
)
GN_RUST_UNIT_TEST_TEMPLATES = frozenset(
    {
        "rustc_library",
        "rustc_binary",
        "rustc_proc_macro",
    }
)
GN_HOST_ONLY_TEST_TEMPLATES = frozenset(
    {
        "python_host_test",
        "python_mobly_test",
        "host_test",
    }
)

REMEDIATION = (
    "Keep every test that ran before the migration. Each Bazel test reaches "
    "tests.json when a GN `bazel_test_suite(tests = [...])` pattern (usually "
    'the area\'s `"//<area>/..."`) matches it, its `test_kinds` includes the '
    'test\'s kind (default `["bootfs", "device", "host"]`; E2E tests '
    'tagged `"fuchsia:e2e"` require `test_kinds = [ "e2e" ]`), and no '
    "`exclude_tests` entry excludes it; tests need no package `test_suite()` "
    "and no `visibility` for this. Make sure the Bazel test isn't listed in "
    'any `exclude_tests` and isn\'t tagged `"manual"` (recursive patterns skip '
    "manual tests), never add a per-package `bazel_test_suite()` in an "
    "individual package's `BUILD.gn`, keep dual-build GN test copies wired "
    'into `group("tests")`, and preserve device package names, component '
    "names, `environments`, `log_settings.max_severity`, and `build_only`. If "
    "no area `bazel_test_suite()` pattern covers the package, report the "
    "resulting `cq_reachability/unexported_bazel_test` and "
    "`tests_json_parity/test_dropped_from_tests_json` (or "
    "`tests_json_parity/dual_build_bazel_variant_missing` in Case 2) findings in "
    "`CoderReport.disputed_findings` and `summary`, asking the reviewer which "
    "area `bazel_test_suite()` should cover the package (in an interactive "
    "session, ask the user instead); never guess an area directory. Otherwise, coding agents MUST NEVER waive dropped tests via "
    "`disputed_findings` or emit `Deleted-Tests:`: if a test was legitimately "
    "renamed, declare `Renamed-Tests: <old> -> <new>` (strict 1:1 bijection); "
    "if a test cannot be migrated to Bazel yet, keep it in `BUILD.gn` above "
    "`## BAZEL2GN SENTINEL` (Case 2) or halt and escalate to a human."
)


@dataclasses.dataclass(frozen=True)
class PackageState:
    """Before/after build file state of a touched package directory."""

    pkg_dir: str
    before_gn: str | None = None
    after_gn: str | None = None
    before_bazel: str | None = None
    after_bazel: str | None = None


@dataclasses.dataclass
class ParsedFooters:
    """Machine-parsed test-parity footers extracted from a commit message."""

    renamed_old_to_new: dict[str, str] = dataclasses.field(default_factory=dict)
    renamed_new_to_old: dict[str, str] = dataclasses.field(default_factory=dict)
    skipped_dual_tests: set[str] = dataclasses.field(default_factory=set)
    is_gn2gone: bool = False
    errors: list[str] = dataclasses.field(default_factory=list)


def make_finding(
    category: str,
    severity: str,
    message: str,
    remediation: str | None = None,
    file: str | None = None,
) -> dict[str, Any]:
    """Builds a structured planter check finding dictionary."""
    finding: dict[str, Any] = {
        "source": SOURCE,
        "category": category,
        "severity": severity,
        "message": message,
    }
    if remediation:
        finding["remediation"] = remediation
    if file:
        finding["file"] = file
    return finding


def normalize_label(value: str | None) -> str:
    """Normalizes `@@//a:b(//toolchain)` or `//a/b:b` to `//a:b` / `//a/b:b`."""
    cleaned = re.sub(r"^@@?(?=//)", "", (value or "").strip()).split("(", 1)[0]
    if cleaned.startswith("//") and ":" not in cleaned:
        trimmed = cleaned.rstrip("/")
        leaf = trimmed.rsplit("/", 1)[-1]
        if leaf:
            return f"{trimmed}:{leaf}"
    return cleaned


def package_of(lbl: str) -> str:
    """Returns `//pkg/dir` from `//pkg/dir:name`, or empty string."""
    if not lbl.startswith("//"):
        return ""
    return lbl.split(":", 1)[0].rstrip("/")


def normalize_environment(env: Mapping[str, Any]) -> str:
    """Normalizes one `tests.json` environment scope to canonical JSON."""
    dims_raw = env.get("dimensions") or {}
    dims = {
        str(k): str(v)
        for k, v in sorted(dims_raw.items())
        if v is not None and str(v) != ""
    }
    tags_raw = env.get("tags") or []
    tags = sorted(str(t) for t in tags_raw if t is not None and str(t) != "")
    payload: dict[str, Any] = {"dimensions": dims}
    if tags:
        payload["tags"] = tags
    return json.dumps(payload, sort_keys=True, separators=(",", ":"))


def format_env_set(envs: Sequence[str]) -> str:
    """Formats normalized environment JSON strings for human error messages."""
    if not envs:
        return "[]"
    rendered = []
    for raw in sorted(set(envs)):
        try:
            parsed = json.loads(raw)
            dims = parsed.get("dimensions") or {}
            dim_str = ", ".join(f"{k}={v}" for k, v in sorted(dims.items()))
            tags = parsed.get("tags") or []
            if tags:
                dim_str += f" [tags: {','.join(tags)}]"
            rendered.append("{" + dim_str + "}")
        except ValueError:
            rendered.append(raw)
    return "[" + ", ".join(rendered) + "]"


# Check whether a test name or `package_url` identifies a Fuchsia component test.
# Under `use_test_pilot = true` in `fuchsia_test_package.gni`, GN component test
# specs emit `os = "linux"` (for the host `test-pilot` wrapper) alongside a
# `fuchsia-pkg://` `package_url` and Fuchsia device environments, whereas Bazel
# `fx_test` emits `os = "fuchsia"` for the same component URL.
def _is_fuchsia_component_url(value: str | None) -> bool:
    """Returns True when `value` is a Fuchsia package or bootfs component URL."""
    cleaned = (value or "").strip()
    return cleaned.startswith(COMPONENT_URL_PREFIXES)


def normalize_test_entry(entry: Mapping[str, Any]) -> dict[str, Any]:
    """Normalizes a single `<build dir>/tests.json` entry."""
    test_obj = entry.get("test") or {}
    raw_label = (test_obj.get("label") or "").strip()
    is_bazel = raw_label.startswith("@")
    pkg_url = (test_obj.get("package_url") or "").strip()
    name = (test_obj.get("name") or pkg_url).strip()
    raw_os = (test_obj.get("os") or "").strip()
    os_name = (
        "fuchsia"
        if (
            _is_fuchsia_component_url(pkg_url)
            or _is_fuchsia_component_url(name)
        )
        else raw_os
    )
    cpu = (test_obj.get("cpu") or "").strip()
    norm_label = normalize_label(raw_label)
    norm_source = normalize_label(test_obj.get("source_label")) or norm_label

    canonical_id = name
    variant = "bazel" if is_bazel else "gn"
    url_match = PKG_URL_RE.match(name)
    if url_match:
        repo_host, pkg_name, fragment = url_match.groups()
        if pkg_name.endswith("-gn") and not is_bazel:
            base_pkg = pkg_name[:-3]
            canonical_id = f"fuchsia-pkg://{repo_host}/{base_pkg}#{fragment}"
            variant = "gn_dual"

    log_settings = (
        test_obj.get("log_settings") or entry.get("log_settings") or {}
    )
    raw_max_sev = (log_settings.get("max_severity") or "").strip().upper()
    if os_name == "fuchsia":
        max_severity = raw_max_sev or "WARN"
    else:
        max_severity = raw_max_sev

    build_only = bool(
        entry.get("build_only", False) or test_obj.get("build_only", False)
    )
    envs_raw = entry.get("environments")
    if envs_raw is None:
        envs_raw = test_obj.get("environments") or []
    environments = sorted(
        {
            normalize_environment(env)
            for env in envs_raw
            if isinstance(env, Mapping)
        }
    )

    return {
        "name": name,
        "canonical_id": canonical_id,
        "variant": variant,
        "bazel": is_bazel,
        "label": norm_label,
        "source_label": norm_source,
        "os": os_name,
        "cpu": cpu,
        "max_severity": max_severity,
        "build_only": build_only,
        "environments": environments,
    }


def load_tests_from_entries(
    entries: Sequence[Mapping[str, Any]],
) -> list[dict[str, Any]]:
    """Loads and deduplicates normalized test records from JSON entries."""
    deduped: dict[tuple[str, str, str, str], dict[str, Any]] = {}
    for entry in entries:
        if not isinstance(entry, Mapping):
            continue
        rec = normalize_test_entry(entry)
        if not rec["name"]:
            continue
        key = (rec["os"], rec["cpu"], rec["name"], rec["variant"])
        deduped[key] = rec
    return sorted(
        deduped.values(),
        key=lambda r: (r["os"], r["cpu"], r["canonical_id"], r["variant"]),
    )


def load_tests_file(path: str) -> list[dict[str, Any]]:
    """Reads `<build dir>/tests.json` and returns normalized test records."""
    with open(path, encoding="utf-8") as fh:
        entries = json.load(fh)
    if not isinstance(entries, list):
        raise ValueError("tests.json root must be a JSON list")
    return load_tests_from_entries(entries)


def _canonical_skip_key(raw: str) -> str:
    cleaned = raw.strip()
    if cleaned.startswith(("@//", "@@//", "//")):
        return normalize_label(cleaned)
    return cleaned


def parse_commit_footers(commit_msg: str) -> ParsedFooters:
    """Parses `Renamed-Tests:` and `Skipped-Dual-Tests:` footers."""
    parsed = ParsedFooters()
    if not commit_msg:
        return parsed

    first_line = commit_msg.splitlines()[0] if commit_msg.splitlines() else ""
    if "[gn2gone]" in first_line.lower():
        parsed.is_gn2gone = True

    for line_no, raw_line in enumerate(commit_msg.splitlines(), start=1):
        if raw_line != raw_line.lstrip():
            continue
        stripped = raw_line.rstrip()
        m_ren = re.match(r"^Renamed-Tests\s*:\s*(.*)$", stripped, re.I)
        if m_ren:
            rhs = m_ren.group(1).strip()
            if "->" not in rhs:
                parsed.errors.append(
                    f"Line {line_no}: malformed `Renamed-Tests:` footer "
                    f"`{stripped}` (expected `Renamed-Tests: <old> -> <new>`)."
                )
                continue
            parts = [p.strip() for p in rhs.split("->")]
            if len(parts) != 2 or not parts[0] or not parts[1]:
                parsed.errors.append(
                    f"Line {line_no}: malformed `Renamed-Tests:` footer "
                    f"`{stripped}` (expected exactly one `->`)."
                )
                continue
            old_id, new_id = parts
            if "*" in old_id or "*" in new_id:
                parsed.errors.append(
                    f"Line {line_no}: wildcards are forbidden in "
                    f"`Renamed-Tests:` (`{stripped}`)."
                )
                continue
            norm_old = _canonical_skip_key(old_id)
            norm_new = _canonical_skip_key(new_id)
            if (
                norm_old in parsed.renamed_old_to_new
                and parsed.renamed_old_to_new[norm_old] != norm_new
            ):
                parsed.errors.append(
                    f"Line {line_no}: non-bijective `Renamed-Tests:` footer "
                    f"maps `{old_id}` to multiple targets."
                )
                continue
            if (
                norm_new in parsed.renamed_new_to_old
                and parsed.renamed_new_to_old[norm_new] != norm_old
            ):
                parsed.errors.append(
                    f"Line {line_no}: non-bijective `Renamed-Tests:` footer "
                    f"maps multiple old tests (`{parsed.renamed_new_to_old[norm_new]}` "
                    f"and `{old_id}`) to the same target `{new_id}`."
                )
                continue
            parsed.renamed_old_to_new[norm_old] = norm_new
            parsed.renamed_new_to_old[norm_new] = norm_old
            continue

        m_skip = re.match(r"^Skipped-Dual-Tests\s*:\s*(.*)$", stripped, re.I)
        if m_skip:
            for item in re.split(r"[,\s]+", m_skip.group(1).strip()):
                if item:
                    parsed.skipped_dual_tests.add(_canonical_skip_key(item))

    return parsed


def _blank_gn_comments(text: str) -> str:
    """Blanks `#` comments outside GN strings while keeping byte offsets."""
    return re.sub(
        r'("(?:\\.|[^"\\])*")|#[^\n]*',
        lambda m: m.group(1) or " " * len(m.group(0)),
        text,
    )


def _closing_delim(
    code: str, open_idx: int, open_ch: str, close_ch: str
) -> int:
    """Returns the index of `close_ch` matching `open_ch` at `open_idx`, skipping strings."""
    depth = 0
    in_str = False
    i = open_idx
    while i < len(code):
        ch = code[i]
        if in_str:
            if ch == "\\":
                i += 2
                continue
            in_str = ch != '"'
        elif ch == '"':
            in_str = True
        elif ch == open_ch:
            depth += 1
        elif ch == close_ch:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return len(code)


def _closing_brace(code: str, open_idx: int) -> int:
    return _closing_delim(code, open_idx, "{", "}")


def _closing_paren(code: str, open_idx: int) -> int:
    """Returns the index of the `)` matching `code[open_idx]`, skipping strings."""
    return _closing_delim(code, open_idx, "(", ")")


def extract_gn_test_targets(
    gn_text: str | None, pkg_dir: str
) -> list[dict[str, Any]]:
    """Extracts test target declarations from a `BUILD.gn` file."""
    if not gn_text:
        return []
    clean = _blank_gn_comments(gn_text)
    pkg_clean = pkg_dir.strip("/")
    asserts_host = bool(re.search(r"\bassert\(\s*is_host\b", clean))
    targets: list[dict[str, Any]] = []
    seen: set[str] = set()
    target_re = re.compile(r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{')
    for match in target_re.finditer(clean):
        tmpl, name = match.group(1), match.group(2)
        body_end = _closing_brace(clean, match.end() - 1)
        body = clean[match.end() : body_end]
        if tmpl in GN_DIRECT_TEST_TEMPLATES:
            label = f"//{pkg_clean}:{name}" if pkg_clean else f"//:{name}"
            if label not in seen:
                seen.add(label)
                is_host = (
                    asserts_host
                    or tmpl in GN_HOST_ONLY_TEST_TEMPLATES
                    or bool(
                        re.search(
                            r'":' + re.escape(name) + r'\(\$host_toolchain\)"',
                            clean,
                        )
                    )
                )
                targets.append(
                    {
                        "label": label,
                        "name": name,
                        "template": tmpl,
                        "is_host": is_host,
                    }
                )
        elif tmpl in GN_RUST_UNIT_TEST_TEMPLATES:
            has_ut = bool(re.search(r"\bwith_unit_tests\s*=\s*true\b", body))
            has_host_ut = bool(
                re.search(r"\bwith_host_unit_tests\s*=\s*true\b", body)
            )
            if has_ut or has_host_ut:
                ut_name = f"{name}_test"
                label = (
                    f"//{pkg_clean}:{ut_name}" if pkg_clean else f"//:{ut_name}"
                )
                if label not in seen:
                    seen.add(label)
                    is_host = (
                        asserts_host
                        or has_host_ut
                        or bool(
                            re.search(
                                r'":'
                                + re.escape(ut_name)
                                + r'\(\$host_toolchain\)"',
                                clean,
                            )
                        )
                    )
                    targets.append(
                        {
                            "label": label,
                            "name": ut_name,
                            "template": tmpl,
                            "is_host": is_host,
                        }
                    )
    return targets


_GN_NON_TARGET_BLOCKS = frozenset(
    {
        "group",
        "bazel_test_suite",
        "standardized_test_groups",
        "toolchain",
        "pool",
        "config",
        "resource",
        "copy",
        "generated_file",
    }
)

_GN_ASSIGN_OR_CALL_RE = re.compile(
    r"(?P<assign>^[ \t]*(?P<var>[A-Za-z_]\w*)[ \t]*=(?!=)[ \t]*(?P<rhs>[^\n]*))"
    r"|(?P<call>\b(?P<tmpl>[A-Za-z_]\w*)[ \t]*\()",
    re.M,
)

_BAZEL2GN_DIRECTIVE_RE = re.compile(r"#\s*@bazel2gn\b[^\n]*")
_GN_CONTROL_AND_GROUP_KEYWORDS = frozenset(
    {
        "if",
        "else",
        "foreach",
        "template",
        "assert",
        "forward_variables_from",
        "not_needed",
        "group",
        "bazel_test_suite",
        "standardized_test_groups",
        "config",
        "toolchain",
        "pool",
    }
)
_BAZEL_NON_TARGET_CALLS = frozenset(
    {
        "load",
        "package",
        "exports_files",
        "licenses",
        "package_group",
    }
)
_BAZEL_RUST_UNIT_TEST_RULES = frozenset(
    {
        "rustc_library",
        "rustc_binary",
        "rustc_proc_macro",
        "rust_library",
        "rust_binary",
        "rust_proc_macro",
    }
)


def _resolve_gn_str_expr(expr: str, str_vars: Mapping[str, str]) -> str | None:
    """Resolves a GN string literal, variable, or `$var`/`${var}` template."""
    cleaned = expr.strip()
    if re.fullmatch(r"[A-Za-z_]\w*", cleaned):
        return str_vars.get(cleaned)
    if not re.fullmatch(r'"(?:\\.|[^"\\])*"', cleaned):
        return None
    inner = cleaned[1:-1]
    if "$" not in inner:
        return inner
    unresolved = False

    def _sub_var(match: re.Match[str]) -> str:
        nonlocal unresolved
        if match.group(0).startswith("\\"):
            return match.group(0)
        vname = match.group(1) or match.group(2)
        if vname and vname in str_vars:
            return str_vars[vname]
        unresolved = True
        return match.group(0)

    expanded = re.sub(
        r"\\.|(?:\$\{([A-Za-z_]\w*)\}|\$([A-Za-z_]\w*))", _sub_var, inner
    )
    if unresolved or re.search(r"(?<!\\)(?:\\\\)*\$", expanded):
        return None
    return expanded


# Scan hand-written pre-sentinel GN code for target invocations, resolving local
# scalar string variables/interpolations and noting any dynamic target names
# (such as `foreach` loops or computed expressions) outside `template()` bodies.
def _scan_pre_sentinel_gn_targets(
    clean_pre: str,
) -> tuple[list[tuple[str, str, str]], bool]:
    """Returns `(resolved_calls, has_dynamic)` for pre-sentinel GN targets."""
    resolved_calls: list[tuple[str, str, str]] = []
    has_dynamic = False
    str_vars: dict[str, str] = {}
    pos = 0
    length = len(clean_pre)
    while pos < length:
        match = _GN_ASSIGN_OR_CALL_RE.search(clean_pre, pos)
        if not match:
            break
        if match.group("assign") is not None:
            var_name = match.group("var")
            rhs = match.group("rhs")
            resolved_rhs = _resolve_gn_str_expr(rhs, str_vars)
            if resolved_rhs is not None:
                str_vars[var_name] = resolved_rhs
            else:
                str_vars.pop(var_name, None)
            stripped_rhs = rhs.lstrip()
            if stripped_rhs.startswith("{"):
                brace_idx = match.start("rhs") + (len(rhs) - len(stripped_rhs))
                pos = _closing_brace(clean_pre, brace_idx) + 1
            else:
                pos = match.end()
            continue

        open_paren = match.end() - 1
        close_paren = _closing_paren(clean_pre, open_paren)
        after_paren = close_paren + 1
        while after_paren < length and clean_pre[after_paren].isspace():
            after_paren += 1
        if after_paren >= length or clean_pre[after_paren] != "{":
            pos = close_paren + 1
            continue

        tmpl = match.group("tmpl")
        arg = clean_pre[open_paren + 1 : close_paren].strip()
        if tmpl == "if":
            pos = after_paren + 1
            continue
        if tmpl == "foreach":
            loop_var = arg.split(",", 1)[0].strip()
            if re.fullmatch(r"[A-Za-z_]\w*", loop_var):
                str_vars.pop(loop_var, None)
            pos = after_paren + 1
            continue
        body_end = _closing_brace(clean_pre, after_paren)
        pos = body_end + 1
        if (
            tmpl in ("template", "declare_args")
            or tmpl in _GN_NON_TARGET_BLOCKS
        ):
            continue
        body = clean_pre[after_paren + 1 : body_end]
        resolved_name = _resolve_gn_str_expr(arg, str_vars)
        if resolved_name is not None:
            resolved_calls.append((tmpl, resolved_name, body))
        else:
            has_dynamic = True
    return resolved_calls, has_dynamic


# Extract statically declared target and `package_name` names from BUILD.bazel
# and report whether BUILD.bazel contains dynamic target name generation.
def _extract_bazel_target_names(
    bazel_text: str | None,
) -> tuple[set[str], bool]:
    """Returns `(bazel_names, has_dynamic_bazel)` for a `BUILD.bazel` file."""
    if not bazel_text or not bazel_text.strip():
        return set(), False
    try:
        tree = ast.parse(bazel_text)
    except SyntaxError:
        clean_bazel = _blank_gn_comments(bazel_text)
        return set(re.findall(r'\bname\s*=\s*"([^"]+)"', clean_bazel)), True

    names: set[str] = set()
    has_dynamic_bazel = False
    for node in ast.walk(tree):
        if isinstance(node, ast.Call):
            for kw in node.keywords:
                if kw.arg in ("name", "package_name"):
                    if not (
                        isinstance(kw.value, ast.Constant)
                        and isinstance(kw.value.value, str)
                    ):
                        has_dynamic_bazel = True

    def _inspect_stmts(stmts: Sequence[ast.stmt]) -> None:
        nonlocal has_dynamic_bazel
        for stmt in stmts:
            if isinstance(stmt, ast.Expr):
                if isinstance(stmt.value, ast.ListComp):
                    has_dynamic_bazel = True
                elif isinstance(stmt.value, ast.Call):
                    call = stmt.value
                    callee = (
                        call.func.id
                        if isinstance(call.func, ast.Name)
                        else (
                            call.func.attr
                            if isinstance(call.func, ast.Attribute)
                            else ""
                        )
                    )
                    if callee in _BAZEL_NON_TARGET_CALLS:
                        continue
                    kw_map = {
                        kw.arg: kw.value for kw in call.keywords if kw.arg
                    }
                    name_node = kw_map.get("name")
                    if not (
                        isinstance(name_node, ast.Constant)
                        and isinstance(name_node.value, str)
                    ):
                        has_dynamic_bazel = True
                    else:
                        nval = name_node.value
                        names.add(nval)
                        if callee in _BAZEL_RUST_UNIT_TEST_RULES:
                            names.add(f"{nval}_test")
                        elif callee == "ffx_plugin":
                            names.update(
                                {
                                    f"{nval}_tests",
                                    f"{nval}_test",
                                    f"{nval}_args_test",
                                    f"{nval}_lib_test",
                                }
                            )
                        elif callee.endswith("fuzzer_package"):
                            names.add(f"{nval}_package")
                    pkg_node = kw_map.get("package_name")
                    if isinstance(pkg_node, ast.Constant) and isinstance(
                        pkg_node.value, str
                    ):
                        pval = pkg_node.value
                        names.add(pval)
                        if pval.endswith("-gn"):
                            names.add(pval[:-3])
                        if callee.endswith("fuzzer_package"):
                            names.add(f"{pval}_package")
            elif isinstance(stmt, (ast.For, ast.If)):
                _inspect_stmts(stmt.body)
                _inspect_stmts(stmt.orelse)

    _inspect_stmts(tree.body)
    return names, has_dynamic_bazel


def _analyze_kept_gn_targets_above_sentinel(
    gn_text: str | None, bazel_text: str | None = None
) -> tuple[set[str], bool, set[str], set[str]]:
    """Returns `(kept_names, has_dynamic_pre, post_names, bazel_names)`."""
    if not gn_text:
        return set(), False, set(), set()
    m_sent = SENTINEL_RE.search(gn_text)
    pre = gn_text[: m_sent.start()] if m_sent else gn_text
    post = gn_text[m_sent.end() :] if m_sent else ""
    kept: set[str] = set()
    for item in extract_gn_test_targets(pre, ""):
        kept.add(item["name"])
    clean_pre = _blank_gn_comments(pre)
    clean_post = _blank_gn_comments(post)
    any_target_re = re.compile(r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{')
    post_names = {m.group(2) for m in any_target_re.finditer(clean_post)}
    for item in extract_gn_test_targets(post, ""):
        post_names.add(item["name"])
    bazel_names, _ = _extract_bazel_target_names(bazel_text)
    resolved_calls, has_dynamic = _scan_pre_sentinel_gn_targets(clean_pre)
    # Record unmigrated pre-sentinel GN targets and template-derived test package
    # subtargets: fuzzer `*_package` (`invoker.package_name` or `target_name`),
    # `fs_test_suite` `*-fs-tests`, and `slow_fs_test_suite` `*-slow-fs-tests`.
    # Check derived subtargets even when `tname` itself appears below the sentinel
    # (for example a migrated binary sharing the stem of `fs_test_suite("foo")`).
    fuzzer_pkg_templates = ("fuchsia_fuzzer_package", "fuzzer_package")
    suite_pkg_suffixes = {
        "fs_test_suite": "-fs-tests",
        "slow_fs_test_suite": "-slow-fs-tests",
    }
    dual_discards: set[str] = set()
    for tmpl, tname, body in resolved_calls:
        m_pkg = re.search(r'\bpackage_name\s*=\s*"([^"$]+)"', body)
        pkg_override = m_pkg.group(1) if m_pkg else ""
        if tname.endswith("-gn") or pkg_override.endswith("-gn"):
            dual_discards.add(tname)
            dual_discards.add(f"{tname}_package")
            if pkg_override:
                dual_discards.add(f"{pkg_override}_package")
            continue
        if tname not in post_names and tname not in bazel_names:
            kept.add(tname)
        if tmpl in fuzzer_pkg_templates or tmpl.endswith("_fuzzer_package"):
            pkg_stems = {tname}
            if pkg_override:
                pkg_stems.add(pkg_override)
            for stem in pkg_stems:
                pkg_subtarget = f"{stem}_package"
                if (
                    pkg_subtarget not in post_names
                    and pkg_subtarget not in bazel_names
                ):
                    kept.add(pkg_subtarget)
        elif tmpl in suite_pkg_suffixes:
            suite_subtarget = f"{tname}{suite_pkg_suffixes[tmpl]}"
            if (
                suite_subtarget not in post_names
                and suite_subtarget not in bazel_names
            ):
                kept.add(suite_subtarget)
    # Exclude `<pkg>-gn` dual-build wrapper packages from unmigrated GN-only set.
    kept -= dual_discards
    return kept, has_dynamic, post_names, bazel_names


def _is_kept_gn_only_target(
    src_target_name: str,
    b_by_var: Mapping[str, Any],
    a_by_var: Mapping[str, Any],
    kept_info: tuple[set[str], bool, set[str], set[str]],
    allow_dynamic_bazel: bool = True,
    extra_names: Sequence[str] = (),
) -> bool:
    """Returns True when a surviving GN test belongs to an unmigrated GN target."""
    if "gn" not in a_by_var or "bazel" in a_by_var:
        return False
    kept_names, has_dynamic_pre, post_names, bazel_names = kept_info
    if src_target_name in kept_names:
        return True
    return (
        has_dynamic_pre
        and allow_dynamic_bazel
        and "gn" in b_by_var
        and bool(src_target_name)
        and not src_target_name.endswith("-gn")
        and src_target_name not in post_names
        and src_target_name not in bazel_names
        and all(
            en not in post_names and en not in bazel_names
            for en in extra_names
            if en
        )
    )


PARTIAL_MIGRATION_TODO_RE = re.compile(
    r"^TODO\((?:https://)?fxbug\.dev/\d+\):\s*"
    r"partial migration:\s*kept in GN until .+\bmigrates?\b",
    re.IGNORECASE,
)


# Collect target names and explicit `package_name` overrides of pre-sentinel
# `fuchsia_test_package()` targets annotated with a declared partial-migration
# TODO comment directly above the declaration.
def _partial_migration_kept_test_packages(gn_text: str | None) -> set[str]:
    """Returns names of partial-migration `fuchsia_test_package`s above sentinel."""
    if not gn_text:
        return set()
    m_sent = SENTINEL_RE.search(gn_text)
    if not m_sent:
        return set()
    pre = gn_text[: m_sent.start()]
    clean_pre = _blank_gn_comments(pre)
    pkg_re = re.compile(r'\bfuchsia_test_package\(\s*"([^"$]+)"\s*\)\s*\{')
    annotated: set[str] = set()
    for match in pkg_re.finditer(clean_pre):
        line_start = pre.rfind("\n", 0, match.start()) + 1
        prefix_lines = pre[:line_start].splitlines()
        comment_bodies: list[str] = []
        for raw_line in reversed(prefix_lines):
            stripped = raw_line.strip()
            if not stripped or not stripped.startswith("#"):
                break
            body = stripped.lstrip("#").strip()
            if body:
                comment_bodies.append(body)
        comment_bodies.reverse()
        has_partial_todo = any(
            PARTIAL_MIGRATION_TODO_RE.match(" ".join(comment_bodies[i:]))
            for i in range(len(comment_bodies))
        )
        if not has_partial_todo:
            continue
        tname = match.group(1)
        annotated.add(tname)
        body = clean_pre[
            match.end() : _closing_brace(clean_pre, match.end() - 1)
        ]
        m_pkg = re.search(r'\bpackage_name\s*=\s*"([^"$]+)"', body)
        if m_pkg:
            annotated.add(m_pkg.group(1))
    return annotated


# Canonicalize BUILD.bazel AST while stripping visibility arguments so ancillary
# visibility-only edits on pre-existing dual-build packages are recognized.
def _canonicalize_bazel_without_visibility(
    bazel_text: str | None,
) -> str | None:
    """Returns a canonical AST dump of `BUILD.bazel` ignoring visibility args."""
    if not bazel_text or not bazel_text.strip():
        return None
    try:
        tree = ast.parse(bazel_text)
    except SyntaxError:
        return None

    class _StripVisibility(ast.NodeTransformer):
        def visit_Call(self, node: ast.Call) -> ast.AST:
            self.generic_visit(node)
            node.keywords = sorted(
                (
                    kw
                    for kw in node.keywords
                    if kw.arg not in ("visibility", "default_visibility")
                ),
                key=lambda kw: kw.arg or "",
            )
            return node

    return ast.dump(_StripVisibility().visit(tree), include_attributes=False)


def _bazel_unchanged_ignoring_visibility(
    before_bazel: str | None, after_bazel: str | None
) -> bool:
    """Returns True when `BUILD.bazel` has no semantic changes beyond visibility."""
    if (before_bazel or "") == (after_bazel or ""):
        return True
    if _BAZEL2GN_DIRECTIVE_RE.findall(
        before_bazel or ""
    ) != _BAZEL2GN_DIRECTIVE_RE.findall(after_bazel or ""):
        return False
    before_canon = _canonicalize_bazel_without_visibility(before_bazel)
    after_canon = _canonicalize_bazel_without_visibility(after_bazel)
    return before_canon is not None and before_canon == after_canon


def _has_dynamic_gn_targets(clean_gn: str) -> bool:
    """Returns True when comment-stripped GN text contains loops or non-literal targets."""
    if re.search(r"\bforeach\s*\(", clean_gn):
        return True
    for match in re.finditer(
        r'\b([A-Za-z_]\w*)\(\s*([A-Za-z_]\w*|"[^"]*\$[^"]*")\s*\)\s*\{',
        clean_gn,
    ):
        if match.group(1) not in _GN_CONTROL_AND_GROUP_KEYWORDS:
            return True
    return False


def _has_non_group_gn_targets(clean_gn: str) -> bool:
    """Returns True when comment-stripped GN text declares non-group targets."""
    if _has_dynamic_gn_targets(clean_gn):
        return True
    for match in re.finditer(
        r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{', clean_gn
    ):
        if match.group(1) not in _GN_CONTROL_AND_GROUP_KEYWORDS:
            return True
    return False


# Collect target and package names generated below the sentinel or declared in
# BUILD.bazel, and report whether BUILD.bazel contains dynamic target names.
def _extract_migrated_target_names(
    gn_text: str | None, bazel_text: str | None
) -> tuple[set[str], bool]:
    """Returns `(migrated_names, allows_dynamic_kept_gn)` for a dual-build package."""
    if not gn_text:
        return set(), False
    m_sent = SENTINEL_RE.search(gn_text)
    if not m_sent:
        return set(), False
    clean_pre = _blank_gn_comments(gn_text[: m_sent.start()])
    clean_post = _blank_gn_comments(gn_text[m_sent.end() :])
    if not _has_non_group_gn_targets(clean_pre) or _has_dynamic_gn_targets(
        clean_post
    ):
        return set(), False

    migrated: set[str] = set()
    any_target_re = re.compile(r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{')
    for match in any_target_re.finditer(clean_post):
        tmpl, tname = match.group(1), match.group(2)
        migrated.add(tname)
        body = clean_post[
            match.end() : _closing_brace(clean_post, match.end() - 1)
        ]
        m_pkg = re.search(r'\bpackage_name\s*=\s*"([^"$]+)"', body)
        pkg_override = m_pkg.group(1) if m_pkg else ""
        if pkg_override:
            migrated.add(pkg_override)
            if pkg_override.endswith("-gn"):
                migrated.add(pkg_override[:-3])
        if tmpl in GN_RUST_UNIT_TEST_TEMPLATES:
            migrated.add(f"{tname}_test")
        elif tmpl == "ffx_plugin":
            migrated.update(
                {
                    f"{tname}_tests",
                    f"{tname}_test",
                    f"{tname}_args_test",
                    f"{tname}_lib_test",
                }
            )
        elif tmpl in (
            "fuchsia_fuzzer_package",
            "fuzzer_package",
        ) or tmpl.endswith("_fuzzer_package"):
            migrated.add(f"{tname}_package")
            if pkg_override:
                migrated.add(f"{pkg_override}_package")

    if not bazel_text or not bazel_text.strip():
        return migrated, True
    bazel_names, has_dynamic_bazel = _extract_bazel_target_names(bazel_text)
    migrated.update(bazel_names)
    return migrated, not has_dynamic_bazel


def detect_package_mode(
    before_gn: str | None,
    after_gn: str | None,
    after_bazel: str | None,
    is_gn2gone_commit: bool = False,
    before_bazel: str | None = None,
) -> str:
    """Classifies a touched package's migration mode."""
    had_sentinel = bool(before_gn and SENTINEL_RE.search(before_gn))
    has_sentinel = bool(after_gn and SENTINEL_RE.search(after_gn))
    has_bazel = bool(after_bazel and after_bazel.strip())

    if has_sentinel:
        return "case2_dual_build"
    if had_sentinel and not has_sentinel and has_bazel:
        return "case3_gn2gone"
    if is_gn2gone_commit and has_bazel and not has_sentinel:
        return "case3_gn2gone"
    # A package that keeps its sentinel-less BUILD.gn and whose
    # pre-existing BUILD.bazel (e.g. only a license or visibility-widened
    # target) has no non-visibility changes was not migrated: it is a GN
    # package touched only for ancillary wiring, not Case 1.
    if (
        has_bazel
        and after_gn
        and after_gn.strip()
        and before_gn
        and bool(before_bazel and before_bazel.strip())
        and _bazel_unchanged_ignoring_visibility(before_bazel, after_bazel)
    ):
        return "gn_only"
    if has_bazel:
        return "case1_full_removal"
    return "gn_only"


def _is_unchanged_preexisting_dual_build(
    pstate: PackageState, mode: str
) -> bool:
    """Returns True for a pre-existing dual-build package with no non-visibility Bazel edits."""
    return (
        mode == "case2_dual_build"
        and bool(pstate.before_gn and SENTINEL_RE.search(pstate.before_gn))
        and bool(pstate.before_bazel and pstate.before_bazel.strip())
        and _bazel_unchanged_ignoring_visibility(
            pstate.before_bazel, pstate.after_bazel
        )
    )


# Strip synthetic `# planter-managed` label assignments from `<build dir>/args.gn`
# so baseline/post-change `fx gen` runs against true CQ product and scoped roots.
PLANTER_MANAGED_COMMENT_RE = re.compile(r"#\s*planter-managed\b", re.I)
_GN_LABEL_ASSIGN_RE = re.compile(r"^\s*([A-Za-z_]\w*_labels)\s*(\+?=|-=)")


def _gn_bracket_delta(clean_line: str) -> int:
    """Returns net `([{` minus `)]}` count outside GN string literals."""
    delta = 0
    in_str = False
    i = 0
    while i < len(clean_line):
        ch = clean_line[i]
        if in_str:
            if ch == "\\":
                i += 2
                continue
            if ch == '"':
                in_str = False
        elif ch == '"':
            in_str = True
        elif ch in "([{":
            delta += 1
        elif ch in ")]}":
            delta -= 1
        i += 1
    return delta


def _consume_gn_statement(raw_lines: Sequence[str], start: int) -> int:
    """Returns the line index past the GN statement starting at `start`."""
    n = len(raw_lines)
    clean_first = _blank_gn_comments(raw_lines[start])
    depth = _gn_bracket_delta(clean_first)
    needs_rhs = bool(re.search(r"(?<![=!<>])=\s*$", clean_first))
    idx = start + 1
    while idx < n and (depth > 0 or needs_rhs):
        clean_ln = _blank_gn_comments(raw_lines[idx])
        depth = max(0, depth + _gn_bracket_delta(clean_ln))
        needs_rhs = bool(re.search(r"(?<![=!<>])=\s*$", clean_ln))
        idx += 1
    return idx


def _find_top_gn_bracket_spans(clean_stmt: str) -> list[tuple[int, int]]:
    """Returns `(open_idx, close_idx)` character spans for top-level `[...]` lists."""
    spans: list[tuple[int, int]] = []
    depth = 0
    in_str = False
    cur_open = -1
    ci = 0
    while ci < len(clean_stmt):
        ch = clean_stmt[ci]
        if in_str:
            if ch == "\\":
                ci += 2
                continue
            if ch == '"':
                in_str = False
        elif ch == '"':
            in_str = True
        elif ch == "[":
            if depth == 0:
                cur_open = ci
            depth += 1
        elif ch == "]" and depth > 0:
            depth -= 1
            if depth == 0 and cur_open >= 0:
                spans.append((cur_open, ci))
                cur_open = -1
        ci += 1
    return spans


def _strip_pm_comment_from_tail(tail: str) -> str:
    nl = "\n" if tail.endswith("\n") else ""
    body = tail[:-1] if nl else tail
    if PLANTER_MANAGED_COMMENT_RE.search(body):
        clean_b = _blank_gn_comments(body)
        # Keep non-comment GN code before `#`, strip trailing `# ...` and spaces.
        code_len = len(clean_b.rstrip(" \t"))
        return body[:code_len].rstrip(" \t") + nl
    return tail


def _filter_planter_managed_list_stmt(
    var_name: str,
    op: str,
    stmt_lines: Sequence[str],
    whole_stmt_managed: bool = False,
) -> str:
    full_stmt = "".join(stmt_lines)
    clean_full = _blank_gn_comments(full_stmt)
    spans = _find_top_gn_bracket_spans(clean_full)
    if not spans:
        if whole_stmt_managed or PLANTER_MANAGED_COMMENT_RE.search(full_stmt):
            return "" if op in ("+=", "-=") else f"{var_name} = []\n"
        return full_stmt

    pure_list_assign = (
        len(spans) == 1
        and bool(
            re.match(
                r"^\s*[A-Za-z_]\w*\s*(?:\+=|-=|=)\s*$",
                clean_full[: spans[0][0]],
            )
        )
        and not clean_full[spans[0][1] + 1 :].strip()
    )

    out_stmt = full_stmt
    changed_any = False
    single_kept_elems = 0
    for idx in range(len(spans) - 1, -1, -1):
        open_idx, close_idx = spans[idx]
        open_line_start = full_stmt.rfind("\n", 0, open_idx) + 1
        open_nl = full_stmt.find("\n", open_idx)
        open_line_end = len(full_stmt) if open_nl < 0 else open_nl + 1
        close_line_start = full_stmt.rfind("\n", 0, close_idx) + 1
        close_nl = full_stmt.find("\n", close_idx)
        close_line_end = len(full_stmt) if close_nl < 0 else close_nl + 1

        prev_bound = 0
        if idx > 0:
            prev_nl = full_stmt.find("\n", spans[idx - 1][1])
            prev_bound = (
                min(open_idx, prev_nl + 1)
                if prev_nl >= 0
                else spans[idx - 1][1] + 1
            )
        next_bound = (
            spans[idx + 1][0] if idx + 1 < len(spans) else len(full_stmt)
        )
        same_line_brackets = open_line_start == close_line_start
        last_on_close_line = next_bound >= close_line_end

        before_open_pm = bool(
            PLANTER_MANAGED_COMMENT_RE.search(full_stmt[prev_bound:open_idx])
        )
        open_rest_code = clean_full[open_idx + 1 : open_line_end].strip()
        close_pre_code = clean_full[close_line_start:close_idx].strip()
        open_hdr_pm = (
            not same_line_brackets
            and not open_rest_code
            and bool(
                PLANTER_MANAGED_COMMENT_RE.search(
                    full_stmt[open_idx + 1 : open_line_end]
                )
            )
        )
        close_ftr_pm = (
            not same_line_brackets
            and not close_pre_code
            and last_on_close_line
            and bool(
                PLANTER_MANAGED_COMMENT_RE.search(
                    full_stmt[close_idx + 1 : close_line_end]
                )
            )
        )
        after_close_pm = last_on_close_line and bool(
            PLANTER_MANAGED_COMMENT_RE.search(
                full_stmt[close_line_end:next_bound]
            )
        )
        same_line_pm = same_line_brackets and (
            bool(
                PLANTER_MANAGED_COMMENT_RE.search(
                    full_stmt[open_idx : close_idx + 1]
                )
            )
            or (
                last_on_close_line
                and bool(
                    PLANTER_MANAGED_COMMENT_RE.search(
                        full_stmt[close_idx + 1 : close_line_end]
                    )
                )
            )
        )
        span_whole_managed = (
            whole_stmt_managed
            or before_open_pm
            or same_line_pm
            or open_hdr_pm
            or close_ftr_pm
            or after_close_pm
        )

        if span_whole_managed:
            changed_any = True
            single_kept_elems = 0
            rep_end = close_line_end if last_on_close_line else close_idx + 1
            tail = (
                _strip_pm_comment_from_tail(
                    out_stmt[close_idx + 1 : close_line_end]
                )
                if last_on_close_line
                else ""
            )
            out_stmt = out_stmt[:open_idx] + "[]" + tail + out_stmt[rep_end:]
            continue

        if same_line_brackets:
            single_kept_elems = 1
            continue

        segments: list[tuple[str, str]] = []
        if open_rest_code:
            seg = full_stmt[open_idx + 1 : open_line_end]
            if not seg.endswith("\n"):
                seg += "\n"
            segments.append(
                (
                    "  " + seg.lstrip(" "),
                    full_stmt[open_line_start:open_line_end],
                )
            )
        for mid_ln in full_stmt[open_line_end:close_line_start].splitlines(
            keepends=True
        ):
            segments.append((mid_ln, mid_ln))
        if close_pre_code:
            seg = full_stmt[close_line_start:close_idx].rstrip() + "\n"
            segments.append((seg, full_stmt[close_line_start:close_line_end]))

        kept_segs: list[str] = []
        kept_elems = 0
        dropped_in_span = False
        pending_comments: list[str] = []
        drop_next = False
        si = 0
        while si < len(segments):
            seg_txt, chk_ln = segments[si]
            stripped = seg_txt.strip()
            if not stripped:
                if not drop_next:
                    pending_comments.append(seg_txt)
                si += 1
                continue
            if stripped.startswith("#"):
                if PLANTER_MANAGED_COMMENT_RE.search(chk_ln):
                    drop_next = True
                else:
                    pending_comments.append(seg_txt)
                si += 1
                continue
            elem_segs = [(seg_txt, chk_ln)]
            edepth = _gn_bracket_delta(_blank_gn_comments(seg_txt))
            si += 1
            while si < len(segments) and edepth > 0:
                n_txt, n_chk = segments[si]
                elem_segs.append((n_txt, n_chk))
                edepth = max(
                    0, edepth + _gn_bracket_delta(_blank_gn_comments(n_txt))
                )
                si += 1
            elem_pm = drop_next or any(
                PLANTER_MANAGED_COMMENT_RE.search(c) for _, c in elem_segs
            )
            if not elem_pm:
                kept_segs.extend(pending_comments)
                kept_segs.extend(t for t, _ in elem_segs)
                kept_elems += 1
            else:
                dropped_in_span = True
            pending_comments = []
            drop_next = False

        single_kept_elems = kept_elems
        if not dropped_in_span:
            continue
        changed_any = True
        rep_end = close_line_end if last_on_close_line else close_idx + 1
        tail = out_stmt[close_idx + 1 : rep_end]
        if last_on_close_line and (close_pre_code or kept_elems == 0):
            tail = _strip_pm_comment_from_tail(tail)
        if kept_elems == 0:
            out_stmt = out_stmt[:open_idx] + "[]" + tail + out_stmt[rep_end:]
        else:
            kept_segs.extend(pending_comments)
            open_hdr_tail = (
                "\n"
                if open_rest_code
                else full_stmt[open_idx + 1 : open_line_end]
            )
            close_indent = (
                "" if close_pre_code else full_stmt[close_line_start:close_idx]
            )
            rebuilt_span = (
                "[" + open_hdr_tail + "".join(kept_segs) + close_indent + "]"
            )
            out_stmt = (
                out_stmt[:open_idx] + rebuilt_span + tail + out_stmt[rep_end:]
            )

    if not changed_any:
        return full_stmt
    if pure_list_assign and single_kept_elems == 0:
        return "" if op in ("+=", "-=") else f"{var_name} = []\n"
    if not out_stmt.endswith("\n"):
        out_stmt += "\n"
    return out_stmt


def strip_planter_managed_args_gn(original_args: str) -> str:
    """Strips `# planter-managed` label entries from `args.gn` content."""
    if not PLANTER_MANAGED_COMMENT_RE.search(original_args):
        return original_args

    raw_lines = original_args.splitlines(keepends=True)
    kept_lines: list[str] = []
    i = 0
    n = len(raw_lines)
    while i < n:
        line = raw_lines[i]
        if line.lstrip().startswith("#") and PLANTER_MANAGED_COMMENT_RE.search(
            line
        ):
            while (
                i < n
                and raw_lines[i].lstrip().startswith("#")
                and PLANTER_MANAGED_COMMENT_RE.search(raw_lines[i])
            ):
                i += 1
            if i < n:
                m_next = _GN_LABEL_ASSIGN_RE.match(
                    _blank_gn_comments(raw_lines[i])
                )
                if m_next:
                    var_name, op = m_next.group(1), m_next.group(2)
                    end = _consume_gn_statement(raw_lines, i)
                    rewritten = _filter_planter_managed_list_stmt(
                        var_name, op, raw_lines[i:end], whole_stmt_managed=True
                    )
                    if rewritten:
                        kept_lines.append(rewritten)
                    i = end
            continue

        m_stmt = _GN_LABEL_ASSIGN_RE.match(_blank_gn_comments(line))
        if m_stmt:
            var_name, op = m_stmt.group(1), m_stmt.group(2)
            end = _consume_gn_statement(raw_lines, i)
            stmt_lines = raw_lines[i:end]
            i = end
            if any(PLANTER_MANAGED_COMMENT_RE.search(ln) for ln in stmt_lines):
                rewritten = _filter_planter_managed_list_stmt(
                    var_name, op, stmt_lines
                )
                if rewritten:
                    kept_lines.append(rewritten)
                continue
            kept_lines.extend(stmt_lines)
            continue

        kept_lines.append(line)
        i += 1

    return "".join(kept_lines)


def _gn_label_resolvable_in_touched_dirs(
    lbl: str,
    gn_by_dir: Mapping[str, str | None] | None,
) -> bool:
    """Returns False when `lbl` targets a touched directory lacking that GN target."""
    if gn_by_dir is None:
        return True
    clean_lbl = (lbl or "").strip().split("(", 1)[0].strip()
    if not clean_lbl.startswith("//"):
        return True
    pkg_part, sep, tgt_part = clean_lbl[2:].partition(":")
    pkg_dir = pkg_part.strip("/")
    if pkg_dir not in gn_by_dir:
        return True
    gn_txt = gn_by_dir.get(pkg_dir)
    if not gn_txt:
        return False
    tgt_name = tgt_part.strip() if sep else pkg_dir.rsplit("/", 1)[-1]
    if not tgt_name:
        return True
    clean_gn = _blank_gn_comments(gn_txt)
    if re.search(rf'"{re.escape(tgt_name)}"', clean_gn):
        return True
    return tgt_name == "tests" and "standardized_test_groups" in clean_gn


def sanitize_args_gn(
    original_args: str,
    gn_by_dir: Mapping[str, str | None] | None = None,
) -> str:
    """Strips `# planter-managed` entries and unresolvable touched-dir GN labels."""
    stripped = strip_planter_managed_args_gn(original_args)
    if not gn_by_dir:
        return stripped
    raw_lines = stripped.splitlines(keepends=True)
    kept_lines: list[str] = []
    i = 0
    n = len(raw_lines)
    while i < n:
        line = raw_lines[i]
        m_stmt = _GN_LABEL_ASSIGN_RE.match(_blank_gn_comments(line))
        if not m_stmt:
            kept_lines.append(line)
            i += 1
            continue
        var_name, op = m_stmt.group(1), m_stmt.group(2)
        end = _consume_gn_statement(raw_lines, i)
        stmt_lines = raw_lines[i:end]
        i = end
        stmt_clean = "".join(_blank_gn_comments(ln) for ln in stmt_lines)
        stmt_lbls = re.findall(r'"(//[^"\n]+)"', stmt_clean)
        bad_lbls = [
            lbl
            for lbl in stmt_lbls
            if not _gn_label_resolvable_in_touched_dirs(lbl, gn_by_dir)
        ]
        if not bad_lbls:
            kept_lines.extend(stmt_lines)
            continue
        if len(bad_lbls) == len(stmt_lbls):
            if op not in ("+=", "-="):
                kept_lines.append(f"{var_name} = []\n")
            continue
        filtered_stmt: list[str] = []
        for sln in stmt_lines:
            sclean = _blank_gn_comments(sln)
            line_lbls = re.findall(r'"(//[^"\n]+)"', sclean)
            if line_lbls and all(
                not _gn_label_resolvable_in_touched_dirs(lbl, gn_by_dir)
                for lbl in line_lbls
            ):
                continue
            for bl in bad_lbls:
                sln = re.sub(rf'\s*"{re.escape(bl)}"\s*,?', "", sln)
            filtered_stmt.append(sln)
        kept_lines.extend(filtered_stmt)
    return "".join(kept_lines)


def _normalize_rel_dir(raw_dir: str | None) -> str:
    """Normalizes a workspace-relative directory or GN label prefix."""
    cleaned = re.sub(r"^(?://|\./)+", "", (raw_dir or "").strip()).strip("/")
    return "" if cleaned == "." else cleaned


def _vendor_prefix_for_dir(raw_dir: str | None) -> str:
    """Returns `vendor/<name>` if `raw_dir` lies under a nested vendor tree, else ''."""
    norm = _normalize_rel_dir(raw_dir)
    if not norm:
        return ""
    m = _VENDOR_REPO_PREFIX_RE.match(norm)
    return m.group(1) if m else ""


_SIZE_LIMITED_TARGET_RE = re.compile(r'\bgroup\s*\(\s*"size-limited"\s*\)')
_MISSING_PREBUILT_PATH_RE = re.compile(
    r'(?:I resolved this to "|")(?:[^"]*/)?prebuilt/[^"]+"'
)


def is_missing_prebuilt_read_file_error(gen_error: str | None) -> bool:
    """Returns True when `fx gen` failed on a missing prebuilt `read_file(...)`."""
    if not gen_error:
        return False
    return (
        "Could not read file." in gen_error
        and bool(re.search(r"\bread_file\s*\(", gen_error))
        and bool(_MISSING_PREBUILT_PATH_RE.search(gen_error))
    )


def _vendor_core_has_size_limited(workdir: str, vendor_prefix: str) -> bool:
    """Returns True when `<vendor_prefix>/bundles/buildbot/core/BUILD.gn` defines `group("size-limited")`."""
    if not workdir or not vendor_prefix:
        return False
    core_gn = os.path.join(
        workdir, vendor_prefix, "bundles", "buildbot", "core", "BUILD.gn"
    )
    if not os.path.isfile(core_gn):
        return False
    try:
        with open(core_gn, encoding="utf-8", errors="replace") as fh:
            clean = _blank_gn_comments(fh.read())
    except OSError:
        return False
    return bool(_SIZE_LIMITED_TARGET_RE.search(clean))


def _args_gn_selects_size_limited(args_gn: str, vendor_prefix: str) -> bool:
    """Returns True when `args_gn` selects `:size-limited` (and not `:core`) for `vendor_prefix`."""
    if not args_gn or not vendor_prefix:
        return False
    clean = _blank_gn_comments(args_gn)
    core_lbl = f"//{vendor_prefix}/bundles/buildbot/core"
    sl_lbl = f"{core_lbl}:size-limited"
    if f'"{sl_lbl}"' not in clean:
        return False
    if f'"{core_lbl}"' in clean or f'"{core_lbl}:core"' in clean:
        return False
    return True


def _replace_vendor_core_with_size_limited(
    args_gn: str, vendor_prefix: str
) -> str:
    """Rewrites `//<vpref>/bundles/buildbot/core[:core]` literals to `:size-limited`."""
    core_lbl = f"//{vendor_prefix}/bundles/buildbot/core"
    sl_lbl = f"{core_lbl}:size-limited"
    pattern = re.compile(rf'"{re.escape(core_lbl)}(?::core)?"')
    out_lines: list[str] = []
    for line in args_gn.splitlines(keepends=True):
        in_str = False
        esc = False
        comment_idx = -1
        for idx, ch in enumerate(line):
            if in_str:
                if esc:
                    esc = False
                elif ch == "\\":
                    esc = True
                elif ch == '"':
                    in_str = False
            elif ch == '"':
                in_str = True
            elif ch == "#":
                comment_idx = idx
                break
        if comment_idx >= 0:
            code, comment = line[:comment_idx], line[comment_idx:]
        else:
            code, comment = line, ""
        out_lines.append(pattern.sub(f'"{sl_lbl}"', code) + comment)
    return "".join(out_lines)


def _vendor_product_root_available(
    workdir: str, vendor_prefix: str, kind: str
) -> bool:
    """Returns True when `<vendor_prefix>/bundles/buildbot/<kind>` should be used."""
    if not workdir:
        return True
    vendor_gn = os.path.join(
        workdir, vendor_prefix, "bundles", "buildbot", kind, "BUILD.gn"
    )
    if os.path.isfile(vendor_gn):
        return True
    root_gn = os.path.join(workdir, "bundles", "buildbot", kind, "BUILD.gn")
    return not os.path.isfile(root_gn)


def resolve_product_roots(
    target_dirs: Sequence[str] | None = None,
    repo_prefix: str = "",
    workdir: str = "",
    original_args: str = "",
    prefer_size_limited_vendor_core: bool = False,
) -> tuple[list[str], list[str]]:
    """Returns `(target_roots, host_roots)` for the active repo/target dirs.

    Public `fuchsia.git` targets use `//bundles/buildbot/{core,host}`. Targets
    under a nested `vendor/<name>/` repository with its own buildbot bundles
    use `//vendor/<name>/bundles/buildbot/{core,host}` as the primary CQ roots,
    or `:size-limited` when `group("size-limited")` is defined and either
    `original_args` already selects it or `prefer_size_limited_vendor_core` is
    enabled as a fallback.
    """
    raw_dirs: list[str] = []
    for d in target_dirs or ():
        norm = _normalize_rel_dir(d)
        if norm:
            raw_dirs.append(norm)
    norm_prefix = _normalize_rel_dir(repo_prefix)
    if not raw_dirs and norm_prefix:
        raw_dirs.append(norm_prefix)

    vendor_prefixes: list[str] = []
    has_root_dir = False
    for d in raw_dirs:
        vpref = _vendor_prefix_for_dir(d)
        if vpref:
            if vpref not in vendor_prefixes:
                vendor_prefixes.append(vpref)
        else:
            has_root_dir = True

    if not vendor_prefixes:
        return [PRODUCT_TARGET_ROOT], [PRODUCT_HOST_ROOT]

    target_roots: list[str] = []
    host_roots: list[str] = []
    if has_root_dir:
        target_roots.append(PRODUCT_TARGET_ROOT)
        host_roots.append(PRODUCT_HOST_ROOT)

    for vpref in vendor_prefixes:
        if _vendor_product_root_available(workdir, vpref, "core"):
            use_size_limited = _vendor_core_has_size_limited(
                workdir, vpref
            ) and (
                prefer_size_limited_vendor_core
                or _args_gn_selects_size_limited(original_args, vpref)
            )
            lbl = (
                f"//{vpref}/bundles/buildbot/core:size-limited"
                if use_size_limited
                else f"//{vpref}/bundles/buildbot/core"
            )
            if lbl not in target_roots:
                target_roots.append(lbl)
        elif PRODUCT_TARGET_ROOT not in target_roots:
            target_roots.append(PRODUCT_TARGET_ROOT)

        if _vendor_product_root_available(workdir, vpref, "host"):
            lbl = f"//{vpref}/bundles/buildbot/host"
            if lbl not in host_roots:
                host_roots.append(lbl)
        elif PRODUCT_HOST_ROOT not in host_roots:
            host_roots.append(PRODUCT_HOST_ROOT)

    return target_roots, host_roots


def build_product_args_gn(
    original_args: str,
    gn_by_dir: Mapping[str, str | None] | None = None,
    target_dirs: Sequence[str] | None = None,
    repo_prefix: str = "",
    workdir: str = "",
    prefer_size_limited_vendor_core: bool = False,
) -> str:
    """Appends true CQ product roots without per-directory `:tests` injection."""
    base_args = sanitize_args_gn(original_args, gn_by_dir=gn_by_dir)
    effective_dirs = (
        list(target_dirs)
        if target_dirs is not None
        else (
            [repo_prefix]
            if repo_prefix
            else (list(gn_by_dir.keys()) if gn_by_dir else [])
        )
    )
    target_roots, host_roots = resolve_product_roots(
        target_dirs=effective_dirs,
        repo_prefix=repo_prefix,
        workdir=workdir,
        original_args=base_args,
        prefer_size_limited_vendor_core=prefer_size_limited_vendor_core,
    )
    if prefer_size_limited_vendor_core:
        for lbl in target_roots:
            if lbl.endswith("/bundles/buildbot/core:size-limited"):
                vpref = _vendor_prefix_for_dir(lbl)
                if vpref:
                    base_args = _replace_vendor_core_with_size_limited(
                        base_args, vpref
                    )
    clean = _blank_gn_comments(base_args)
    lines: list[str] = []
    for var, root_lbls in (
        ("target_labels", target_roots),
        ("host_labels", host_roots),
    ):
        missing = [lbl for lbl in root_lbls if f'"{lbl}"' not in clean]
        if not missing:
            continue
        op = "+=" if re.search(rf"^\s*{var}\s*\+?=", clean, re.M) else "="
        lines.append(f"{var} {op} {json.dumps(missing)}")
    if not lines:
        return base_args
    return base_args + "\n".join([f"\n{ROOTS_MARKER}"] + lines) + "\n"


def build_scoped_args_gn(
    original_args: str,
    host_roots: Sequence[str],
    device_roots: Sequence[str],
    gn_by_dir: Mapping[str, str | None] | None = None,
) -> str:
    """Appends enclosing group roots for off-CQ developer tests."""
    base_args = sanitize_args_gn(original_args, gn_by_dir=gn_by_dir)
    clean = _blank_gn_comments(base_args)
    host_filtered = sorted(
        {
            lbl
            for lbl in host_roots
            if lbl
            and f'"{lbl}"' not in clean
            and _gn_label_resolvable_in_touched_dirs(lbl, gn_by_dir)
        }
    )
    dev_filtered = sorted(
        {
            lbl
            for lbl in device_roots
            if lbl
            and f'"{lbl}"' not in clean
            and _gn_label_resolvable_in_touched_dirs(lbl, gn_by_dir)
        }
    )
    lines: list[str] = []
    for var, labels in (
        ("host_labels", host_filtered),
        ("developer_test_labels", dev_filtered),
    ):
        if labels:
            op = "+=" if re.search(rf"^\s*{var}\s*\+?=", clean, re.M) else "="
            lines.append(f"{var} {op} {json.dumps(labels)}")
    if not lines:
        return base_args
    return base_args + "\n".join([f"\n{ROOTS_MARKER}"] + lines) + "\n"


def find_uncovered_gn_test_targets(
    gn_targets: Sequence[Mapping[str, Any]],
    baseline_tests: Sequence[Mapping[str, Any]],
) -> list[dict[str, Any]]:
    """Returns baseline touched GN test targets absent from product tests.json."""
    covered_labels: set[str] = set()
    covered_pkgs_with_device_tests: set[str] = set()
    for rec in baseline_tests:
        is_device_rec = (
            rec.get("os") == "fuchsia"
            or _is_fuchsia_component_url(rec.get("name"))
            or _is_fuchsia_component_url(rec.get("canonical_id"))
        )
        for field in ("label", "source_label"):
            val = rec.get(field) or ""
            if val:
                covered_labels.add(val)
                if is_device_rec:
                    covered_pkgs_with_device_tests.add(package_of(val))

    uncovered: list[dict[str, Any]] = []
    for tgt in gn_targets:
        lbl = tgt["label"]
        pkg = package_of(lbl)
        if lbl in covered_labels:
            continue
        # Inner test binary (including `rustc_*` `with_unit_tests = true`
        # `<name>_test` targets and `cc_test_executable`) packaged into a
        # covered device test package in the same directory is already covered.
        if (
            not tgt.get("is_host")
            and (
                tgt["template"]
                in (
                    "test",
                    "cc_test",
                    "cc_test_executable",
                    "rustc_test",
                    "go_test",
                )
                or tgt["template"] in GN_RUST_UNIT_TEST_TEMPLATES
            )
            and pkg in covered_pkgs_with_device_tests
        ):
            continue
        uncovered.append(dict(tgt))
    return uncovered


def _extract_gn_groups(
    gn_text: str, pkg_dir: str
) -> tuple[dict[str, set[str]], set[tuple[str, str]], set[str]]:
    """Maps `//pkg:group_name` -> deps, `(dep, group)` host edges, and `if (is_host)` groups."""
    clean = _blank_gn_comments(gn_text)
    pkg_clean = pkg_dir.strip("/")
    out: dict[str, set[str]] = {}
    host_edges: set[tuple[str, str]] = set()
    host_guarded_groups: set[str] = set()

    if_host_spans: list[tuple[int, int]] = []
    for m_if in re.finditer(r"\bif\s*\(\s*is_host\b[^{]*\{", clean):
        span_end = _closing_brace(clean, m_if.end() - 1)
        if_host_spans.append((m_if.start(), span_end))

    grp_re = re.compile(
        r'\b(?:group|standardized_test_groups)\(\s*"([^"$]+)"\s*\)\s*\{'
    )
    for match in grp_re.finditer(clean):
        gname = match.group(1)
        body = clean[match.end() : _closing_brace(clean, match.end() - 1)]
        glabel = f"//{pkg_clean}:{gname}" if pkg_clean else f"//:{gname}"
        if any(s <= match.start() < e for s, e in if_host_spans):
            host_guarded_groups.add(glabel)
        refs = out.setdefault(glabel, set())
        for raw_dep in re.findall(
            r'"([^"$\n]+(?:\(\$host_toolchain\))?)"', body
        ):
            is_host_dep = "($host_toolchain)" in raw_dep or (
                "(" in raw_dep and "host" in raw_dep.split("(", 1)[1]
            )
            dep_no_tc = raw_dep.split("(", 1)[0].strip()
            norm_dep = ""
            if dep_no_tc.startswith(":"):
                norm_dep = (
                    f"//{pkg_clean}{dep_no_tc}"
                    if pkg_clean
                    else f"//{dep_no_tc}"
                )
            elif dep_no_tc.startswith("//"):
                norm_dep = normalize_label(dep_no_tc)
            elif "/" in dep_no_tc or ":" in dep_no_tc:
                joined = f"{pkg_clean}/{dep_no_tc}".strip("/")
                norm_dep = normalize_label(f"//{joined}")
            if norm_dep:
                refs.add(norm_dep)
                if is_host_dep:
                    host_edges.add((norm_dep, glabel))
        # Also resolve bare relative subdir deps (e.g. `deps = [ "tests" ]`) inside
        # deps/public_deps/data_deps lists to `//<pkg>/<subdir>:<subdir>`.
        for dep_block in re.findall(
            r"\b(?:public_|data_)?deps\s*\+?=\s*\[(.*?)\]", body, re.S
        ):
            for raw_dep in re.findall(
                r'"([^"$\n]+(?:\(\$host_toolchain\))?)"', dep_block
            ):
                is_host_dep = "($host_toolchain)" in raw_dep or (
                    "(" in raw_dep and "host" in raw_dep.split("(", 1)[1]
                )
                dep_no_tc = raw_dep.split("(", 1)[0].strip()
                if re.fullmatch(r"[A-Za-z0-9_.\-]+", dep_no_tc):
                    joined = f"{pkg_clean}/{dep_no_tc}".strip("/")
                    norm_dep = normalize_label(f"//{joined}")
                    if norm_dep:
                        refs.add(norm_dep)
                        if is_host_dep:
                            host_edges.add((norm_dep, glabel))
    return out, host_edges, host_guarded_groups


_STOP_CLIMB_PREFIXES = ("//:", "//bundles/", "//build/")
_VENDOR_STOP_CLIMB_RE = re.compile(
    r"^//vendor/[^/]+/(?:bundles|build)(?:/|:|$)"
)
MAX_GN_REFS_CALLS = 16


def _is_stop_climb_label(lbl: str) -> bool:
    """Returns True when upward group climbing should stop before `lbl`."""
    return lbl.startswith(_STOP_CLIMB_PREFIXES) or bool(
        _VENDOR_STOP_CLIMB_RE.match(lbl)
    )


def _is_package_level_root(raw_root: str) -> bool:
    """Returns True when `raw_root` targets the package's default label."""
    clean = raw_root.split("(", 1)[0].strip()
    if ":" not in clean:
        return True
    pkg_part, tgt_part = clean.rsplit(":", 1)
    return tgt_part == os.path.basename(pkg_part.rstrip("/"))


def resolve_highest_enclosing_groups(
    uncovered_targets: Sequence[Mapping[str, Any]],
    gn_refs_fn: Callable[[str], Sequence[str]] | None,
    gn_files_by_pkg: Mapping[str, str],
    read_gn_fn: Callable[[str], str | None] | None = None,
    max_gn_refs_calls: int = MAX_GN_REFS_CALLS,
    product_roots: Sequence[str] | None = None,
) -> tuple[list[str], list[str]]:
    """Walks `fx gn refs` (with static BUILD.gn fallback) to top `group(...)`."""
    reverse_groups: dict[str, set[str]] = {}
    host_edges: set[tuple[str, str]] = set()
    known_groups: set[str] = set()
    host_only_pkgs: set[str] = set()
    host_guarded_groups: set[str] = set()
    indexed_pkgs: set[str] = set()
    pkg_gn_texts: dict[str, str] = {}
    refs_cache: dict[str, list[str]] = {}
    gn_refs_calls = 0

    if product_roots is not None:
        active_product_roots = [
            r.strip() for r in product_roots if r and r.strip()
        ]
    else:
        inferred_dirs = [
            package_of(normalize_label(t["label"]))[2:].strip("/")
            for t in uncovered_targets
            if package_of(normalize_label(t["label"]))
        ]
        if not inferred_dirs:
            inferred_dirs = [d.strip("/") for d in gn_files_by_pkg if d]
        t_roots, h_roots = resolve_product_roots(target_dirs=inferred_dirs)
        active_product_roots = t_roots + h_roots

    all_product_root_pkgs = {
        package_of(r) for r in active_product_roots if package_of(r)
    }
    product_root_pkgs = {
        package_of(r)
        for r in active_product_roots
        if package_of(r) and _is_package_level_root(r)
    }
    product_root_labels = {
        normalize_label(r) for r in active_product_roots if r
    }
    has_public_product_roots = (
        PRODUCT_TARGET_ROOT in product_root_pkgs
        or PRODUCT_HOST_ROOT in product_root_pkgs
    )

    def _index_pkg(pkg_dir: str, gn_text: str | None) -> None:
        clean_dir = pkg_dir.strip("/")
        if clean_dir in indexed_pkgs:
            return
        indexed_pkgs.add(clean_dir)
        if not gn_text:
            return
        clean_gn = _blank_gn_comments(gn_text)
        pkg_gn_texts[clean_dir] = clean_gn
        if re.search(r"\bassert\(\s*is_host\b", clean_gn):
            host_only_pkgs.add(f"//{clean_dir}" if clean_dir else "//")
        groups_map, pkg_host_edges, pkg_host_groups = _extract_gn_groups(
            gn_text, clean_dir
        )
        host_edges.update(pkg_host_edges)
        host_guarded_groups.update(pkg_host_groups)
        for glabel, deps in groups_map.items():
            known_groups.add(glabel)
            for dep in deps:
                reverse_groups.setdefault(dep, set()).add(glabel)

    for pkg_dir, gn_text in gn_files_by_pkg.items():
        _index_pkg(pkg_dir, gn_text)

    def _ensure_pkg_and_ancestors_indexed(lbl: str) -> None:
        if read_gn_fn is None:
            return
        pkg = package_of(lbl)
        if not pkg:
            return
        cur_dir = pkg[2:].strip("/")
        while True:
            if cur_dir not in indexed_pkgs:
                _index_pkg(cur_dir, read_gn_fn(cur_dir))
            if not cur_dir:
                break
            cur_dir = os.path.dirname(cur_dir)

    if read_gn_fn is not None:
        for root_pkg in sorted(all_product_root_pkgs):
            prod_dir = root_pkg[2:].strip("/")
            if prod_dir and prod_dir not in indexed_pkgs:
                _index_pkg(prod_dir, read_gn_fn(prod_dir))

    def _cached_gn_refs(lbl: str) -> list[str]:
        nonlocal gn_refs_calls
        if gn_refs_fn is None:
            return []
        if lbl in refs_cache:
            return refs_cache[lbl]
        if gn_refs_calls >= max_gn_refs_calls:
            return []
        gn_refs_calls += 1
        res = list(gn_refs_fn(lbl))
        refs_cache[lbl] = res
        return res

    host_roots: set[str] = set()
    device_roots: set[str] = set()

    def _find_dynamic_parent_groups(start_lbl: str) -> list[str]:
        pkg = package_of(start_lbl)
        if not pkg:
            return []
        pkg_dir = pkg[2:].strip("/")
        if not pkg_dir:
            return []
        tgt_name = start_lbl.split(":", 1)[-1]
        cur_anc = os.path.dirname(pkg_dir)
        while cur_anc:
            anc_prefix = f"//{cur_anc}"
            if _is_stop_climb_label(anc_prefix):
                break
            if cur_anc not in indexed_pkgs and read_gn_fn is not None:
                _index_pkg(cur_anc, read_gn_fn(cur_anc))
            anc_clean = pkg_gn_texts.get(cur_anc, "")
            if anc_clean:
                anc_groups = sorted(
                    g for g in known_groups if package_of(g) == anc_prefix
                )
                if anc_groups:
                    rel_sub = os.path.relpath(pkg_dir, cur_anc)
                    leaf = os.path.basename(pkg_dir)
                    tokens = {rel_sub, leaf, tgt_name, f"//{pkg_dir}"}
                    if any(
                        f'"{tok}"' in anc_clean or f'"{tok}:' in anc_clean
                        for tok in tokens
                        if tok
                    ):
                        tests_grp = f"{anc_prefix}:tests"
                        return (
                            [tests_grp]
                            if tests_grp in anc_groups
                            else anc_groups
                        )
            cur_anc = os.path.dirname(cur_anc)
        return []

    def _climb_groups(
        start_lbl: str,
        initial_nodes: Sequence[tuple[str, bool]],
    ) -> tuple[set[tuple[str, bool]], bool]:
        visited: set[tuple[str, bool]] = set()
        frontier = list(initial_nodes)
        found_top: set[tuple[str, bool]] = set()
        found_product = False
        while frontier and len(visited) < 200:
            cur, cur_is_host = frontier.pop(0)
            if (cur, cur_is_host) in visited:
                continue
            visited.add((cur, cur_is_host))

            if cur != start_lbl and (
                cur in product_root_labels
                or package_of(cur) in product_root_pkgs
            ):
                found_product = True
                continue

            if cur != start_lbl and _is_stop_climb_label(cur):
                continue

            parents_with_host: dict[str, bool] = {}
            for grp_parent in reverse_groups.get(cur, set()):
                _ensure_pkg_and_ancestors_indexed(grp_parent)
                edge_host = cur_is_host or (cur, grp_parent) in host_edges
                parents_with_host[grp_parent] = (
                    parents_with_host.get(grp_parent, False) or edge_host
                )
            if gn_refs_fn is not None and (
                cur not in known_groups or not parents_with_host
            ):
                for raw_ref in _cached_gn_refs(cur):
                    ref_has_host_tc = (
                        "(" in raw_ref and "host" in raw_ref.split("(", 1)[1]
                    )
                    norm_ref = normalize_label(raw_ref)
                    if norm_ref and norm_ref != cur:
                        _ensure_pkg_and_ancestors_indexed(norm_ref)
                        edge_host = (
                            cur_is_host
                            or ref_has_host_tc
                            or (cur, norm_ref) in host_edges
                        )
                        parents_with_host[norm_ref] = (
                            parents_with_host.get(norm_ref, False) or edge_host
                        )

            next_steps: list[tuple[str, bool]] = []
            for p, p_host in sorted(parents_with_host.items()):
                if (
                    p in product_root_labels
                    or package_of(p) in product_root_pkgs
                ):
                    found_product = True
                    continue
                if has_public_product_roots and p.startswith(
                    "//bundles/buildbot/"
                ):
                    found_product = True
                    continue
                if _is_stop_climb_label(p):
                    continue
                if cur in known_groups:
                    p_pkg = package_of(p)[2:].strip("/")
                    if p not in known_groups and (
                        read_gn_fn is not None or p_pkg in indexed_pkgs
                    ):
                        continue
                if p in known_groups or (
                    gn_refs_fn is not None and (p, p_host) not in visited
                ):
                    next_steps.append((p, p_host))

            if not next_steps:
                if (
                    cur in known_groups
                    and cur != start_lbl
                    and not found_product
                ):
                    found_top.add((cur, cur_is_host))
                continue
            for parent, p_host in next_steps:
                if (parent, p_host) not in visited:
                    frontier.append((parent, p_host))
                elif parent in known_groups:
                    found_top.add((parent, p_host))
        return found_top, found_product

    for tgt in uncovered_targets:
        start_lbl = normalize_label(tgt["label"])
        _ensure_pkg_and_ancestors_indexed(start_lbl)
        start_is_host = bool(tgt.get("is_host"))
        top_groups, reached_product_root = _climb_groups(
            start_lbl, [(start_lbl, start_is_host)]
        )

        if not top_groups and not reached_product_root:
            # If the leaf has no enclosing group anywhere, first look for an
            # ancestor BUILD.gn test group packaging this leaf via `foreach`
            # or a local `:tests` group before falling back to the target itself.
            pkg = package_of(start_lbl)
            local_tests = f"{pkg}:tests" if pkg else "//:tests"
            if local_tests in known_groups:
                top_groups.add((local_tests, start_is_host))
            else:
                anc_groups = _find_dynamic_parent_groups(start_lbl)
                if anc_groups:
                    top_groups, reached_product_root = _climb_groups(
                        start_lbl, [(g, start_is_host) for g in anc_groups]
                    )
                if not top_groups and not reached_product_root:
                    top_groups.add((start_lbl, start_is_host))

        for root_lbl, root_is_host in top_groups:
            root_pkg = package_of(root_lbl)
            # In Fuchsia's //BUILD.gn, `host_labels` attaches `($host_toolchain)`
            # while `developer_test_labels` evaluates in `$default_toolchain`
            # (which is required for `bazel_test_suite` and also follows
            # `($host_toolchain)` edges inside `$default_toolchain` groups).
            # Put roots in `host_labels` when the root package asserts `is_host`,
            # the group is inside `if (is_host)`, or the root is a bare host
            # test target with no enclosing group.
            is_bare_host_target = root_lbl not in known_groups and root_is_host
            if (
                root_pkg in host_only_pkgs
                or root_lbl in host_guarded_groups
                or is_bare_host_target
            ):
                host_roots.add(root_lbl)
            else:
                device_roots.add(root_lbl)

    return sorted(host_roots), sorted(device_roots)


def host_pkg_stems(rec: Mapping[str, Any]) -> set[tuple[str, str, str, str]]:
    """Computes normalized `(os, cpu, pkg, stem)` keys for a host test."""
    if rec["os"] == "fuchsia":
        return set()
    pkg = package_of(rec["source_label"] or rec["label"])
    if not pkg:
        return set()
    raw_tokens: list[str] = []
    name = rec["name"]
    if name.startswith("//"):
        if ":" in name:
            raw_tokens.append(name.split(":", 1)[1])
    elif name:
        raw_tokens.append(os.path.basename(name))
    for lbl in (rec["label"], rec["source_label"]):
        if lbl and ":" in lbl:
            raw_tokens.append(lbl.split(":", 1)[1])

    stems: set[tuple[str, str, str, str]] = set()
    suffixes = (
        "_lib_test",
        "_bin_test",
        "_instrumented_test",
        "_host_unittests",
        "_host_unittest",
        "_host_tests",
        "_host_test",
        "_unittest",
        "_unittests",
        "_tests",
        "_test",
        "_bin",
    )
    generic = {
        "lib",
        "bin",
        "host",
        "test",
        "tests",
        "unit",
        "unittest",
        "unittests",
    }

    # Peel stacked test wrapper suffixes (e.g. `<stem>_test_host_test` ->
    # `<stem>_test` -> `<stem>`) so Bazel `host_test()` wrappers around shared
    # `*_test` binaries match their baseline GN host test entries 1:1.
    def _peel_host_stems(norm_tok: str) -> list[str]:
        peeled: list[str] = []
        cur = norm_tok
        while True:
            matched_sfx = next(
                (s for s in suffixes if cur.endswith(s) and len(cur) > len(s)),
                None,
            )
            if matched_sfx is None:
                break
            cur = cur[: -len(matched_sfx)]
            peeled.append(cur)
            if cur in generic:
                break
        return peeled or [norm_tok]

    pkg_stem = os.path.basename(pkg).replace("-", "_")
    for tok in raw_tokens:
        norm = tok.replace("-", "_")
        for stem in _peel_host_stems(norm):
            if stem in generic:
                if pkg_stem:
                    stems.add((rec["os"], rec["cpu"], pkg, pkg_stem))
            elif stem:
                stems.add((rec["os"], rec["cpu"], pkg, stem))
                for mid in ("_lib", "_bin", "_host"):
                    if stem.endswith(mid) and len(stem) > len(mid):
                        trimmed = stem[: -len(mid)]
                        if trimmed in generic:
                            if pkg_stem:
                                stems.add(
                                    (rec["os"], rec["cpu"], pkg, pkg_stem)
                                )
                        else:
                            stems.add((rec["os"], rec["cpu"], pkg, trimmed))
    return stems


def _record_matches_rename_token(rec: Mapping[str, Any], token: str) -> bool:
    """Checks if `rec` matches a `Renamed-Tests:` key/target token."""
    norm_tok = _canonical_skip_key(token)
    if norm_tok in (
        rec["name"],
        rec["canonical_id"],
        rec["label"],
        rec["source_label"],
    ):
        return True
    if not norm_tok.startswith("//") and "/" not in norm_tok:
        for lbl in (rec["label"], rec["source_label"]):
            if lbl.endswith(f":{norm_tok}"):
                return True
    return False


def _is_skipped_dual_test(
    rec: Mapping[str, Any], skipped_dual_tests: set[str]
) -> bool:
    """Checks whether `rec` is covered by `Skipped-Dual-Tests:`."""
    if not skipped_dual_tests:
        return False
    candidates = {
        rec["name"],
        rec["canonical_id"],
        rec["label"],
        rec["source_label"],
    }
    url_match = PKG_URL_RE.match(rec["canonical_id"])
    if url_match:
        pkg_name = url_match.group(2)
        pkg_dir = package_of(rec["source_label"] or rec["label"])
        if pkg_dir:
            candidates.add(f"{pkg_dir}:{pkg_name}")
    return bool(candidates & skipped_dual_tests)


# Parse Bazel test targets and `with_*unit_tests` attributes explicitly marked
# with both `# Needs reviewer attention (bazel2gn skip):` and `# @bazel2gn:skip`.
def _attention_skipped_bazel_tests(bazel_text: str | None) -> set[str]:
    """Returns target/package names explicitly skipped via reviewer-attention comments."""
    if not bazel_text or "@bazel2gn:skip" not in bazel_text:
        return set()
    try:
        tree = ast.parse(bazel_text)
    except SyntaxError:
        return set()

    lines = bazel_text.splitlines()

    def _comment_flags(
        start_line: int, min_line: int = 1, inline_line: int | None = None
    ) -> tuple[bool, bool]:
        has_skip = bool(
            inline_line is not None
            and 1 <= inline_line <= len(lines)
            and "@bazel2gn:skip" in lines[inline_line - 1]
        )
        has_attention = False
        idx = start_line - 2
        while idx >= min_line - 1:
            s = lines[idx].strip()
            if not s:
                idx -= 1
                continue
            if s.startswith("#"):
                if "@bazel2gn:skip" in s:
                    has_skip = True
                if NEEDS_ATTENTION_SKIP_RE.search(s):
                    has_attention = True
                idx -= 1
                continue
            break
        return has_skip, has_attention

    def _str_kw(call: ast.Call, arg: str) -> str:
        for kw in call.keywords:
            if (
                kw.arg == arg
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                return kw.value.value.strip()
        return ""

    targets: list[dict[str, Any]] = []
    pkg_names_by_target: dict[str, str] = {}
    for stmt in tree.body:
        if not isinstance(stmt, ast.Expr) or not isinstance(
            stmt.value, ast.Call
        ):
            continue
        call = stmt.value
        name = _str_kw(call, "name")
        if not name:
            continue
        pkg_name = _str_kw(call, "package_name")
        pkg_ref = _str_kw(call, "package")
        pkg_names_by_target[name] = pkg_name or name
        has_skip, has_attention = _comment_flags(stmt.lineno)
        skipped_ut_attr = False
        for kw in call.keywords:
            if kw.arg in ("with_unit_tests", "with_host_unit_tests"):
                a_skip, a_attn = _comment_flags(
                    kw.lineno, min_line=stmt.lineno, inline_line=kw.lineno
                )
                if a_skip and a_attn:
                    skipped_ut_attr = True
        targets.append(
            {
                "name": name,
                "package_name": pkg_name,
                "package_ref": pkg_ref,
                "attention_skipped": has_skip and has_attention,
                "skipped_ut_attr": skipped_ut_attr,
            }
        )

    skipped: set[str] = set()
    for tgt in targets:
        tname = tgt["name"]
        if tgt["attention_skipped"]:
            skipped.add(tname)
            if tgt["package_name"]:
                skipped.add(tgt["package_name"])
            pkg_ref = tgt["package_ref"]
            if pkg_ref.startswith(":"):
                ref_name = pkg_ref[1:]
                if ref_name in pkg_names_by_target:
                    skipped.add(ref_name)
                    skipped.add(pkg_names_by_target[ref_name])
        if tgt["skipped_ut_attr"]:
            skipped.update(
                {
                    f"{tname}_test",
                    f"{tname}_host_test",
                    f"{tname}_test_host_test",
                    f"{tname}_lib_test",
                    f"{tname}_bin_test",
                }
            )
    return skipped


def _is_attention_skipped_dual_test(
    rec: Mapping[str, Any], skipped_names: set[str]
) -> bool:
    """Checks whether `rec` matches an attention-skipped Bazel test target."""
    if not skipped_names:
        return False
    candidates: set[str] = set()
    for lbl in (rec["label"], rec["source_label"]):
        if lbl and ":" in lbl:
            candidates.add(lbl.split(":", 1)[1])
    url_match = PKG_URL_RE.match(rec["canonical_id"])
    if url_match:
        candidates.add(url_match.group(2))
    return bool(candidates & skipped_names)


# Build targeted remediation for dropped Case 2 dual-build GN test copies.
def _dual_build_gn_dropped_remediation(
    pkg: str,
    target_label: str,
    has_attention_skip: bool,
    has_commit_msg: bool,
    is_device: bool = False,
) -> str:
    pkg_rel = pkg[2:] if pkg.startswith("//") else pkg
    if has_attention_skip and has_commit_msg:
        return (
            f"`{pkg_rel}/BUILD.bazel` marks this test with "
            "`# Needs reviewer attention (bazel2gn skip):` and "
            "`# @bazel2gn:skip`, so amend the commit message (`git commit "
            "--amend`, preserving `Change-Id:` and `TAG:`) to add "
            f"`Skipped-Dual-Tests: {target_label}` and a numeric `Bug: <id>` "
            "footer for human reviewer sign-off. Never dispute "
            "`dual_build_gn_variant_dropped`."
        )
    if is_device:
        return (
            "In a Case 2 dual-build (`## BAZEL2GN SENTINEL` present), keep "
            "the `-gn` GN test copy in `<build dir>/tests.json`: let "
            "`bazel2gn` generate `<pkg>-gn` below the sentinel and wire it "
            f'into `group("tests")` in `{pkg_rel}/BUILD.gn`, or—when the '
            "Bazel test package uses `# @bazel2gn:skip` for untranslatable "
            "attributes (such as `select()` in `environments` or `resources`)—"
            "keep the hand-written `fuchsia_unittest_package` / "
            "`fuchsia_test_package` above the sentinel with "
            '`package_name = "<pkg>-gn"` wrapping the bazel2gn-generated test '
            "binary. Do not replace a GN test package with "
            "`bazel_fuchsia_package` (it emits no `test_spec` metadata and "
            "drops the GN test copy). Only when a Condition 5 or hardcoded "
            "self-package-URL exception applies (e.g., "
            "`dual_build_self_package_url_mismatch` or dual-testing cost on a "
            "non-`sdk_*` library), annotate the test target in "
            f"`{pkg_rel}/BUILD.bazel` with "
            "`# Needs reviewer attention (bazel2gn skip): <reason>` directly "
            "above `# @bazel2gn:skip`, and include `Needs reviewer attention:`, "
            f"`Skipped-Dual-Tests: {target_label}`, and a numeric `Bug: <id>` "
            "in `CoderReport.summary` (and in the commit footers once `HEAD` "
            "has a `TAG: planter` commit)."
        )
    return (
        "Keep the dual-build GN test copy generated by `bazel2gn` and wired "
        f'into `group("tests")` in `{pkg_rel}/BUILD.gn` (remove any '
        "unjustified `# @bazel2gn:skip` and re-run `fx bazel2gn`). Only when "
        "a Condition 5 or hardcoded self-package-URL exception applies (e.g., "
        "`dual_build_self_package_url_mismatch` or dual-testing cost on a "
        "non-`sdk_*` library), annotate the test target in "
        f"`{pkg_rel}/BUILD.bazel` with "
        "`# Needs reviewer attention (bazel2gn skip): <reason>` directly "
        "above `# @bazel2gn:skip`, and include `Needs reviewer attention:`, "
        f"`Skipped-Dual-Tests: {target_label}`, and a numeric `Bug: <id>` in "
        "`CoderReport.summary` (and in the commit footers once `HEAD` has a "
        "`TAG: planter` commit)."
    )


def _best_Build_file(pkg: str, prefer_bazel: bool, workdir: str) -> str | None:
    if not pkg or not pkg.startswith("//") or not workdir:
        return None
    rel_dir = pkg[2:]
    order = (
        ("BUILD.bazel", "BUILD.gn")
        if prefer_bazel
        else ("BUILD.gn", "BUILD.bazel")
    )
    for bname in order:
        cand = os.path.join(rel_dir, bname)
        if os.path.isfile(os.path.join(workdir, cand)):
            return cand
    return None


def _check_attribute_parity(
    before_rec: Mapping[str, Any],
    after_rec: Mapping[str, Any],
    change_base: str,
    workdir: str,
) -> list[dict[str, Any]]:
    """Checks `cpu`, `build_only`, `environments`, and `max_severity` parity."""
    errs: list[dict[str, Any]] = []
    pkg = package_of(
        after_rec["source_label"]
        or after_rec["label"]
        or before_rec["source_label"]
        or before_rec["label"]
    )
    bfile = _best_Build_file(pkg, bool(after_rec.get("bazel")), workdir)
    test_disp = after_rec["name"] or before_rec["name"]

    if before_rec["os"] != after_rec["os"]:
        errs.append(
            make_finding(
                "test_os_mismatch",
                "ERROR",
                f"Test `{test_disp}` changed OS from `{before_rec['os']}` before "
                f"the change to `{after_rec['os']}` after the change.",
                remediation=REMEDIATION,
                file=bfile,
            )
        )

    if before_rec["cpu"] != after_rec["cpu"]:
        errs.append(
            make_finding(
                "test_cpu_mismatch",
                "ERROR",
                f"Test `{test_disp}` changed CPU architecture from "
                f"`{before_rec['cpu']}` before the change to "
                f"`{after_rec['cpu']}` after the change.",
                remediation=REMEDIATION,
                file=bfile,
            )
        )

    if not before_rec["build_only"] and after_rec["build_only"]:
        errs.append(
            make_finding(
                "test_became_build_only",
                "ERROR",
                f"Test `{test_disp}` (`{after_rec['source_label']}`) flipped "
                f"`build_only` from `false` before the change to `true` after "
                "the change, disabling CQ test execution.",
                remediation=REMEDIATION,
                file=bfile,
            )
        )

    if not after_rec["build_only"]:
        before_envs = set(before_rec["environments"])
        after_envs = set(after_rec["environments"])
        lost_envs = sorted(before_envs - after_envs)
        if lost_envs:
            errs.append(
                make_finding(
                    "test_environments_lost",
                    "ERROR",
                    f"Test `{test_disp}` (`{after_rec['source_label']}`) lost "
                    f"execution environment(s) {format_env_set(lost_envs)} "
                    f"present before the change (now has "
                    f"{format_env_set(sorted(after_envs))}).",
                    remediation=REMEDIATION,
                    file=bfile,
                )
            )

    if before_rec["os"] == "fuchsia" and after_rec["os"] == "fuchsia":
        if before_rec["max_severity"] != after_rec["max_severity"]:
            errs.append(
                make_finding(
                    "test_max_severity_changed",
                    "ERROR",
                    f"Test `{test_disp}` (`{after_rec['source_label']}`) "
                    f"changed `log_settings.max_severity` from "
                    f"`{before_rec['max_severity']}` before the change to "
                    f"`{after_rec['max_severity']}` after the change.",
                    remediation=REMEDIATION,
                    file=bfile,
                )
            )

    return errs


# Canonicalize pre-normalized test dicts (e.g. from cached baselines or unit
# tests) so Fuchsia component URL records always carry `os = "fuchsia"`.
def _ensure_normalized_record(
    rec_or_entry: Mapping[str, Any]
) -> dict[str, Any]:
    """Normalizes a raw `tests.json` entry or canonicalizes a normalized dict."""
    if "canonical_id" not in rec_or_entry:
        return normalize_test_entry(rec_or_entry)
    rec = dict(rec_or_entry)
    if _is_fuchsia_component_url(rec.get("name")) or _is_fuchsia_component_url(
        rec.get("canonical_id")
    ):
        rec["os"] = "fuchsia"
        if not rec.get("max_severity"):
            rec["max_severity"] = "WARN"
    return rec


# Match a device test component split out of a declared partial-migration GN
# `fuchsia_test_package` into its own same-directory `fx_package` when both the
# baseline and post-change `(os, cpu, pkg, repo_host, fragment)` sides are 1:1.
def _find_partial_migration_split_group(
    os_name: str,
    cpu: str,
    canon_id: str,
    b_rec: Mapping[str, Any],
    pkg_modes: Mapping[str, str],
    partial_kept_test_pkgs_by_pkg: Mapping[str, set[str]],
    before_device_groups: Mapping[tuple[str, str, str], list[dict[str, Any]]],
    after_device_by_canon: Mapping[tuple[str, str, str], list[dict[str, Any]]],
    matched_after_ids: set[int],
    unmatched_before_frag_counts: Mapping[tuple[str, str, str, str, str], int],
) -> tuple[str, list[dict[str, Any]]] | None:
    """Returns `(new_canon_id, after_group)` for a 1:1 partial-migration split."""
    b_url = PKG_URL_RE.match(canon_id)
    if not b_url:
        return None
    b_host, b_pkg_name, b_frag = b_url.groups()
    pkg = package_of(b_rec["source_label"] or b_rec["label"])
    if not pkg or pkg_modes.get(pkg) != "case2_dual_build":
        return None
    kept_partial_pkgs = partial_kept_test_pkgs_by_pkg.get(pkg, set())
    if not kept_partial_pkgs:
        return None
    src_names = {
        lbl.split(":", 1)[1]
        for lbl in (b_rec["source_label"], b_rec["label"])
        if lbl and ":" in lbl
    }
    if b_pkg_name not in kept_partial_pkgs and not (
        src_names & kept_partial_pkgs
    ):
        return None
    frag_key = (os_name, cpu, pkg, b_host, b_frag)
    if unmatched_before_frag_counts.get(frag_key, 0) != 1:
        return None
    candidates: list[tuple[str, list[dict[str, Any]]]] = []
    for (a_os, a_cpu, a_canon_id), cand_group in sorted(
        after_device_by_canon.items()
    ):
        if (a_os, a_cpu) != (os_name, cpu) or a_canon_id == canon_id:
            continue
        if (a_os, a_cpu, a_canon_id) in before_device_groups:
            continue
        if any(id(r) in matched_after_ids for r in cand_group):
            continue
        a_url = PKG_URL_RE.match(a_canon_id)
        if not a_url:
            continue
        a_host, _a_pkg_name, a_frag = a_url.groups()
        if a_host != b_host or a_frag != b_frag:
            continue
        if not any(r["variant"] == "bazel" for r in cand_group):
            continue
        if not all(
            package_of(r["source_label"] or r["label"]) == pkg
            for r in cand_group
        ):
            continue
        candidates.append((a_canon_id, cand_group))
    if len(candidates) != 1:
        return None
    return candidates[0]


def verify_parity(
    before_tests: Sequence[Mapping[str, Any]],
    after_tests: Sequence[Mapping[str, Any]],
    package_states: Mapping[str, PackageState] | None = None,
    commit_msg: str = "",
    change_base: str = "HEAD",
    workdir: str = "",
) -> list[dict[str, Any]]:
    """Compares normalized baseline and post-change `tests.json` records."""
    before = [_ensure_normalized_record(t) for t in before_tests]
    after = [_ensure_normalized_record(t) for t in after_tests]
    pkg_states = dict(package_states or {})
    footers = parse_commit_footers(commit_msg)

    findings: list[dict[str, Any]] = []
    for err in footers.errors:
        findings.append(
            make_finding(
                "invalid_renamed_tests_footer",
                "ERROR",
                err,
                remediation=REMEDIATION,
                file="/COMMIT_MSG",
            )
        )

    pkg_modes: dict[str, str] = {}
    kept_gn_info_by_pkg: dict[
        str, tuple[set[str], bool, set[str], set[str]]
    ] = {}
    partial_kept_test_pkgs_by_pkg: dict[str, set[str]] = {}
    migrated_names_by_pkg: dict[str, set[str]] = {}
    allows_dynamic_kept_by_pkg: dict[str, bool] = {}
    bazel_has_dynamic_by_pkg: dict[str, bool] = {}
    bazel_only_host_by_pkg: dict[str, set[str]] = {}
    bazel_only_device_by_pkg: dict[str, set[str]] = {}
    attention_skipped_by_pkg: dict[str, set[str]] = {}
    unchanged_dual_build_pkgs: set[str] = set()
    has_commit_msg = bool(commit_msg and commit_msg.strip())
    for pkg_key, pstate in pkg_states.items():
        norm_pkg = (
            pkg_key if pkg_key.startswith("//") else f"//{pkg_key.strip('/')}"
        )
        pkg_modes[norm_pkg] = detect_package_mode(
            pstate.before_gn,
            pstate.after_gn,
            pstate.after_bazel,
            is_gn2gone_commit=footers.is_gn2gone,
            before_bazel=pstate.before_bazel,
        )
        if _is_unchanged_preexisting_dual_build(pstate, pkg_modes[norm_pkg]):
            unchanged_dual_build_pkgs.add(norm_pkg)
        kept_info = _analyze_kept_gn_targets_above_sentinel(
            pstate.after_gn, pstate.after_bazel
        )
        kept_gn_info_by_pkg[norm_pkg] = kept_info
        partial_kept_test_pkgs_by_pkg[
            norm_pkg
        ] = _partial_migration_kept_test_packages(pstate.after_gn)
        mig_names, allow_dyn = _extract_migrated_target_names(
            pstate.after_gn, pstate.after_bazel
        )
        migrated_names_by_pkg[norm_pkg] = mig_names
        allows_dynamic_kept_by_pkg[norm_pkg] = allow_dyn
        _, has_dyn_bazel = _extract_bazel_target_names(pstate.after_bazel)
        bazel_has_dynamic_by_pkg[norm_pkg] = has_dyn_bazel
        attention_skipped_by_pkg[norm_pkg] = _attention_skipped_bazel_tests(
            pstate.after_bazel
        )
        if pstate.after_bazel:
            clean_after_bazel = _blank_gn_comments(pstate.after_bazel)
            # Host test rules that are `noGNEquivalent` in bazel2gn never get a
            # `-gn` GN copy in dual-build packages.
            bazel_only_host_by_pkg[norm_pkg] = {
                m.group(1)
                for m in re.finditer(
                    r"\b(?:driver_bind_bytecode_test|emulator_go_test|python_mobly_test)\s*\([^)]*?\bname\s*=\s*\"([^\"]+)\"",
                    clean_after_bazel,
                    re.S,
                )
            }
            # `fx_bootfs_test` is `noGNEquivalent` in bazel2gn, so bazel2gn
            # never generates a `-gn` GN copy for it in dual-build packages.
            bazel_only_device_by_pkg[norm_pkg] = {
                m.group(1)
                for m in re.finditer(
                    r"\bfx_bootfs_test\s*\([^)]*?\bname\s*=\s*\"([^\"]+)\"",
                    clean_after_bazel,
                    re.S,
                )
            }

    # Validate explicit `Renamed-Tests: <old> -> <new>` mappings (strict 1:1).
    explicit_rename_map: dict[int, list[dict[str, Any]]] = {}
    claimed_after_ids: set[int] = set()
    for old_tok, new_tok in footers.renamed_old_to_new.items():
        old_matches = [
            b for b in before if _record_matches_rename_token(b, old_tok)
        ]
        new_matches = [
            a for a in after if _record_matches_rename_token(a, new_tok)
        ]
        if not old_matches:
            findings.append(
                make_finding(
                    "unmatched_renamed_tests_footer",
                    "ERROR",
                    f"`Renamed-Tests: {old_tok} -> {new_tok}` names `{old_tok}`, "
                    f"which does not exist in `<build dir>/tests.json` before "
                    "the change.",
                    remediation=REMEDIATION,
                    file="/COMMIT_MSG",
                )
            )
            continue
        if not new_matches:
            findings.append(
                make_finding(
                    "unmatched_renamed_tests_footer",
                    "ERROR",
                    f"`Renamed-Tests: {old_tok} -> {new_tok}` names `{new_tok}`, "
                    "which does not exist in `<build dir>/tests.json` after "
                    "the change.",
                    remediation=REMEDIATION,
                    file="/COMMIT_MSG",
                )
            )
            continue
        old_oses = {m["os"] == "fuchsia" for m in old_matches}
        new_oses = {m["os"] == "fuchsia" for m in new_matches}
        if old_oses != new_oses:
            findings.append(
                make_finding(
                    "renamed_tests_polarity_mismatch",
                    "ERROR",
                    f"`Renamed-Tests: {old_tok} -> {new_tok}` mismatches "
                    "device (`fuchsia`) vs. host test polarity.",
                    remediation=REMEDIATION,
                    file="/COMMIT_MSG",
                )
            )
            continue
        # Group multiple variants of the same logical new test (e.g. Case 2
        # `bazel` + `gn_dual` of the renamed package) for the old logical test.
        new_canon_ids = {m["canonical_id"] for m in new_matches}
        old_canon_ids = {m["canonical_id"] for m in old_matches}
        if len(old_canon_ids) > 1 or len(new_canon_ids) > 1:
            findings.append(
                make_finding(
                    "non_bijective_renamed_tests_footer",
                    "ERROR",
                    f"`Renamed-Tests: {old_tok} -> {new_tok}` matches "
                    f"{len(old_canon_ids)} baseline test(s) and "
                    f"{len(new_canon_ids)} post-change test(s); "
                    "`Renamed-Tests:` must be a strict 1:1 bijection.",
                    remediation=REMEDIATION,
                    file="/COMMIT_MSG",
                )
            )
            continue
        for b_rec in old_matches:
            explicit_rename_map[id(b_rec)] = new_matches
        for a_rec in new_matches:
            claimed_after_ids.add(id(a_rec))

    # Group device tests by `(os, cpu, canonical_id)` and host tests via 1:1
    # matching per variant.
    after_device_by_canon: dict[tuple[str, str, str], list[dict[str, Any]]] = {}
    after_host_pool: list[dict[str, Any]] = []
    for a_rec in after:
        if a_rec["os"] == "fuchsia":
            after_device_by_canon.setdefault(
                (a_rec["os"], a_rec["cpu"], a_rec["canonical_id"]), []
            ).append(a_rec)
        else:
            after_host_pool.append(a_rec)

    before_device_groups: dict[tuple[str, str, str], list[dict[str, Any]]] = {}
    before_host_list: list[dict[str, Any]] = []
    for b_rec in before:
        if b_rec["os"] == "fuchsia":
            before_device_groups.setdefault(
                (b_rec["os"], b_rec["cpu"], b_rec["canonical_id"]), []
            ).append(b_rec)
        else:
            before_host_list.append(b_rec)

    dropped_records: list[dict[str, Any]] = []
    matched_after_ids: set[int] = set(claimed_after_ids)

    # Count unmatched baseline device tests per `(os, cpu, pkg, repo_host,
    # fragment)` so partial-migration component splits out of a kept
    # `fuchsia_test_package` only auto-match when strictly 1:1.
    unmatched_before_frag_counts: dict[tuple[str, str, str, str, str], int] = {}
    for (os_name, cpu, canon_id), b_group in before_device_groups.items():
        if id(b_group[0]) in explicit_rename_map:
            continue
        if (os_name, cpu, canon_id) in after_device_by_canon:
            continue
        b_url = PKG_URL_RE.match(canon_id)
        if not b_url:
            continue
        b_pkg = package_of(b_group[0]["source_label"] or b_group[0]["label"])
        if not b_pkg:
            continue
        frag_key = (os_name, cpu, b_pkg, b_url.group(1), b_url.group(3))
        unmatched_before_frag_counts[frag_key] = (
            unmatched_before_frag_counts.get(frag_key, 0) + 1
        )

    # 1. Verify all Fuchsia device test groups.
    for (os_name, cpu, canon_id), b_group in sorted(
        before_device_groups.items()
    ):
        if id(b_group[0]) in explicit_rename_map:
            a_group = explicit_rename_map[id(b_group[0])]
        else:
            a_group = after_device_by_canon.get((os_name, cpu, canon_id), [])
            if not a_group:
                # Check if `cpu` changed for the same `canonical_id` so we emit
                # an explicit `test_cpu_mismatch` error.
                other_cpu = [
                    r
                    for (o, c, cid), grp in after_device_by_canon.items()
                    if o == os_name and cid == canon_id and c != cpu
                    for r in grp
                ]
                if other_cpu:
                    for oc in other_cpu:
                        matched_after_ids.add(id(oc))
                    findings.extend(
                        _check_attribute_parity(
                            b_group[0], other_cpu[0], change_base, workdir
                        )
                    )
                    continue
                split_match = _find_partial_migration_split_group(
                    os_name,
                    cpu,
                    canon_id,
                    b_group[0],
                    pkg_modes,
                    partial_kept_test_pkgs_by_pkg,
                    before_device_groups,
                    after_device_by_canon,
                    matched_after_ids,
                    unmatched_before_frag_counts,
                )
                if split_match is not None:
                    split_canon_id, a_group = split_match
                    split_pkg = package_of(
                        b_group[0]["source_label"] or b_group[0]["label"]
                    )
                    findings.append(
                        make_finding(
                            "partial_migration_test_package_split",
                            "INFO",
                            f"Test `{canon_id}` ({os_name}/{cpu}) was split "
                            "out of partial-migration GN "
                            f"`fuchsia_test_package` in `{split_pkg}` into "
                            f"`{split_canon_id}` with identical component "
                            "manifest fragment (dual-build and attribute "
                            "parity verified against the new package).",
                            file=_best_Build_file(split_pkg, True, workdir),
                        )
                    )

        if not a_group:
            dropped_records.append(b_group[0])
            continue

        for a_rec in a_group:
            matched_after_ids.add(id(a_rec))

        b_by_var = {r["variant"]: r for r in b_group}
        a_by_var = {r["variant"]: r for r in a_group}

        pkg = package_of(
            b_group[0]["source_label"]
            or b_group[0]["label"]
            or a_group[0]["source_label"]
            or a_group[0]["label"]
        )
        mode = pkg_modes.get(pkg, "untouched")
        bfile = _best_Build_file(pkg, "bazel" in a_by_var, workdir)
        kept_gn_info = kept_gn_info_by_pkg.get(
            pkg, (set(), False, set(), set())
        )
        src_target_name = (
            (b_group[0]["source_label"] or "").split(":", 1)[1]
            if ":" in (b_group[0]["source_label"] or "")
            else ""
        )
        url_m = PKG_URL_RE.match(canon_id)
        pkg_url_name = url_m.group(2) if url_m else ""
        is_kept_gn_only = _is_kept_gn_only_target(
            src_target_name,
            b_by_var,
            a_by_var,
            kept_gn_info,
            allow_dynamic_bazel=not bazel_has_dynamic_by_pkg.get(pkg, False),
            extra_names=(pkg_url_name,) if pkg_url_name else (),
        )

        if mode == "case1_full_removal":
            if "bazel" not in a_by_var and not is_kept_gn_only:
                findings.append(
                    make_finding(
                        "test_dropped_from_tests_json",
                        "ERROR",
                        f"Device test `{canon_id}` in Case 1 package `{pkg}` "
                        "has no exported Bazel variant (`@//...`) in "
                        "`<build dir>/tests.json` after the change.",
                        remediation=REMEDIATION,
                        file=bfile,
                    )
                )
        elif mode == "case2_dual_build":
            is_unchanged_ancillary_dual = (
                pkg in unchanged_dual_build_pkgs
                and set(b_by_var) == set(a_by_var)
            )
            migrated_names = migrated_names_by_pkg.get(pkg, set())
            is_dynamic_kept_gn_only = (
                allows_dynamic_kept_by_pkg.get(pkg, False)
                and set(b_by_var) == {"gn"}
                and set(a_by_var) == {"gn"}
                and src_target_name not in migrated_names
                and (not pkg_url_name or pkg_url_name not in migrated_names)
            )
            if (
                is_kept_gn_only
                or is_unchanged_ancillary_dual
                or is_dynamic_kept_gn_only
            ):
                pass
            else:
                if "bazel" not in a_by_var:
                    findings.append(
                        make_finding(
                            "dual_build_bazel_variant_missing",
                            "ERROR",
                            f"Dual-build package `{pkg}` keeps only the GN "
                            f"variant of `{canon_id}`; no `bazel_test_suite` "
                            "pattern selects the Bazel variant.",
                            remediation=REMEDIATION,
                            file=bfile,
                        )
                    )
                bz_dev_rec = a_by_var.get("bazel")
                bz_dev_lbl = (
                    (bz_dev_rec["source_label"] or bz_dev_rec["label"])
                    if bz_dev_rec
                    else ""
                )
                bz_dev_tname = (
                    bz_dev_lbl.split(":", 1)[1].split("(", 1)[0]
                    if ":" in bz_dev_lbl
                    else ""
                )
                is_bazel_only_device_test = (
                    bz_dev_tname in bazel_only_device_by_pkg.get(pkg, set())
                )
                # BootFS / non-`fuchsia-pkg://` device tests keep variant `gn`
                # (never `-gn`) alongside their Bazel variant.
                is_non_pkg_gn_retained = "gn" in a_by_var and not url_m
                if (
                    ("gn" in b_by_var or "gn_dual" in b_by_var)
                    and "gn_dual" not in a_by_var
                    and not is_non_pkg_gn_retained
                    and not is_bazel_only_device_test
                    and not any(
                        _is_skipped_dual_test(r, footers.skipped_dual_tests)
                        for r in (b_group + a_group)
                    )
                ):
                    has_attn_skip = any(
                        _is_attention_skipped_dual_test(
                            r, attention_skipped_by_pkg.get(pkg, set())
                        )
                        for r in (b_group + a_group)
                    )
                    tgt_lbl = (
                        a_by_var["bazel"]["source_label"]
                        if "bazel" in a_by_var
                        and a_by_var["bazel"].get("source_label")
                        else (b_group[0]["source_label"] or b_group[0]["label"])
                    )
                    if (
                        not has_commit_msg
                        and has_attn_skip
                        and "bazel" in a_by_var
                    ):
                        findings.append(
                            make_finding(
                                "dual_build_gn_variant_skipped_pre_upload",
                                "INFO",
                                f"Dual-build package `{pkg}` skips the `-gn` "
                                f"GN test copy of `{canon_id}` via "
                                "`# Needs reviewer attention (bazel2gn skip):` "
                                "+ `# @bazel2gn:skip` while the change is "
                                "uncommitted (no commit message exists yet for "
                                "a `Skipped-Dual-Tests:` footer); the Bazel "
                                "variant passed parity.",
                                remediation=(
                                    "Include `Needs reviewer attention:`, "
                                    f"`Skipped-Dual-Tests: {tgt_lbl}`, and a "
                                    "numeric `Bug: <id>` in "
                                    "`CoderReport.summary` (and add "
                                    f"`Skipped-Dual-Tests: {tgt_lbl}` + "
                                    "`Bug: <id>` to the commit footers once "
                                    "`HEAD` has a `TAG: planter` commit). Do "
                                    "not dispute this INFO note."
                                ),
                                file=bfile,
                            )
                        )
                    else:
                        findings.append(
                            make_finding(
                                "dual_build_gn_variant_dropped",
                                "ERROR",
                                f"Dual-build package `{pkg}` (`## BAZEL2GN "
                                f"SENTINEL` present) dropped the `-gn` GN test "
                                f"copy of `{canon_id}` from `<build dir>/tests.json` "
                                "without `Skipped-Dual-Tests:` attestation.",
                                remediation=_dual_build_gn_dropped_remediation(
                                    pkg,
                                    tgt_lbl,
                                    has_attn_skip,
                                    has_commit_msg,
                                    is_device=True,
                                ),
                                file=bfile,
                            )
                        )
        elif mode == "case3_gn2gone":
            if "bazel" not in a_by_var:
                findings.append(
                    make_finding(
                        "gn2gone_bazel_variant_missing",
                        "ERROR",
                        f"`gn2gone` sentinel removal in `{pkg}` removed the "
                        f"`-gn` variant of `{canon_id}` without keeping an "
                        "exported Bazel variant (`@//...`) in "
                        "`<build dir>/tests.json`.",
                        remediation=REMEDIATION,
                        file=bfile,
                    )
                )
            elif "gn_dual" in b_by_var:
                findings.extend(
                    _check_attribute_parity(
                        b_by_var["gn_dual"],
                        a_by_var["bazel"],
                        change_base,
                        workdir,
                    )
                )

        # Attribute parity check between baseline primary record and every
        # surviving post-change variant.
        primary_before = (
            b_by_var.get("bazel")
            or b_by_var.get("gn")
            or b_by_var.get("gn_dual")
            or b_group[0]
        )
        for a_rec in a_group:
            findings.extend(
                _check_attribute_parity(
                    primary_before, a_rec, change_base, workdir
                )
            )

    # 2. Verify all host tests with strict 1:1 matching per variant!
    # Group baseline host tests by logical identity `(os, cpu, pkg, logical_key)`
    # so dual-built baseline (`1 bazel + 1 gn`) is recognized cleanly.
    used_after_bazel_host: set[int] = set()
    used_after_gn_host: set[int] = set()

    def _claim_host_match(
        b_rec: Mapping[str, Any], want_variant: str
    ) -> dict[str, Any] | None:
        used_set = (
            used_after_bazel_host
            if want_variant == "bazel"
            else used_after_gn_host
        )
        pool = [
            a
            for a in after_host_pool
            if a["variant"] == want_variant and id(a) not in used_set
        ]
        # Tier 1: exact `(os, cpu, name)`
        for cand in pool:
            if (cand["os"], cand["cpu"], cand["name"]) == (
                b_rec["os"],
                b_rec["cpu"],
                b_rec["name"],
            ):
                used_set.add(id(cand))
                matched_after_ids.add(id(cand))
                return cand
        # Tier 2: exact `(os, cpu, source_label or label)`
        b_lbls = {lbl for lbl in (b_rec["label"], b_rec["source_label"]) if lbl}
        for cand in pool:
            c_lbls = {
                lbl for lbl in (cand["label"], cand["source_label"]) if lbl
            }
            if (
                cand["os"] == b_rec["os"]
                and cand["cpu"] == b_rec["cpu"]
                and (b_lbls & c_lbls)
            ):
                used_set.add(id(cand))
                matched_after_ids.add(id(cand))
                return cand
        # Tier 3: same-package 1:1 host wrapper stem (e.g. `//dir:foo_test` ->
        # `//dir:foo_host_test`), preferring attribute-compatible candidates.
        b_stems = host_pkg_stems(b_rec)
        if b_stems:
            stem_cands = [
                cand for cand in pool if b_stems & host_pkg_stems(cand)
            ]
            # Prefer exact env + build_only match first.
            stem_cands.sort(
                key=lambda c: (
                    c["build_only"] != b_rec["build_only"],
                    set(b_rec["environments"]) - set(c["environments"])
                    != set(),
                )
            )
            if stem_cands:
                chosen = stem_cands[0]
                used_set.add(id(chosen))
                matched_after_ids.add(id(chosen))
                return chosen
        return None

    # Pair baseline `bazel` + `gn` host entries of the same logical test so
    # Case 2 / Case 3 transitions check both variants together.
    paired_before_host_ids: set[int] = set()
    logical_host_groups: list[list[dict[str, Any]]] = []
    for i, b_rec in enumerate(before_host_list):
        if id(b_rec) in paired_before_host_ids:
            continue
        paired_before_host_ids.add(id(b_rec))
        grp = [b_rec]
        b_stems = host_pkg_stems(b_rec)
        b_lbls = {
            label for label in (b_rec["label"], b_rec["source_label"]) if label
        }
        for other in before_host_list[i + 1 :]:
            if (
                id(other) in paired_before_host_ids
                or other["variant"] == b_rec["variant"]
                or other["os"] != b_rec["os"]
                or other["cpu"] != b_rec["cpu"]
            ):
                continue
            o_lbls = {
                label
                for label in (other["label"], other["source_label"])
                if label
            }
            if (b_lbls & o_lbls) or (
                b_stems and (b_stems & host_pkg_stems(other))
            ):
                paired_before_host_ids.add(id(other))
                grp.append(other)
                break
        logical_host_groups.append(grp)

    for b_grp in logical_host_groups:
        primary_b = b_grp[0]
        if id(primary_b) in explicit_rename_map:
            a_matches = explicit_rename_map[id(primary_b)]
            for a_rec in a_matches:
                if a_rec["variant"] == "bazel":
                    used_after_bazel_host.add(id(a_rec))
                else:
                    used_after_gn_host.add(id(a_rec))
        else:
            a_matches = []
            m_bz = _claim_host_match(primary_b, "bazel")
            if m_bz is not None:
                a_matches.append(m_bz)
            m_gn = _claim_host_match(primary_b, "gn")
            if m_gn is not None:
                a_matches.append(m_gn)

        if not a_matches:
            dropped_records.append(primary_b)
            continue

        a_by_var = {r["variant"]: r for r in a_matches}
        b_by_var = {r["variant"]: r for r in b_grp}
        pkg = package_of(primary_b["source_label"] or primary_b["label"])
        mode = pkg_modes.get(pkg, "untouched")
        bfile = _best_Build_file(pkg, "bazel" in a_by_var, workdir)
        kept_gn_info = kept_gn_info_by_pkg.get(
            pkg, (set(), False, set(), set())
        )
        src_name = (
            (primary_b["source_label"] or "").split(":", 1)[1]
            if ":" in (primary_b["source_label"] or "")
            else ""
        )
        host_base = os.path.basename(primary_b["name"] or "")
        is_kept_gn_only = _is_kept_gn_only_target(
            src_name,
            b_by_var,
            a_by_var,
            kept_gn_info,
            allow_dynamic_bazel=not bazel_has_dynamic_by_pkg.get(pkg, False),
            extra_names=(host_base,) if host_base else (),
        )

        if mode == "case1_full_removal":
            if "bazel" not in a_by_var and not is_kept_gn_only:
                findings.append(
                    make_finding(
                        "test_dropped_from_tests_json",
                        "ERROR",
                        f"Host test `{primary_b['name']}` (`{primary_b['source_label']}`) "
                        f"in Case 1 package `{pkg}` has no exported Bazel "
                        "host test in `<build dir>/tests.json` after the change.",
                        remediation=REMEDIATION,
                        file=bfile,
                    )
                )
        elif mode == "case2_dual_build":
            is_unchanged_ancillary_dual = (
                pkg in unchanged_dual_build_pkgs
                and set(b_by_var) == set(a_by_var)
            )
            migrated_names = migrated_names_by_pkg.get(pkg, set())
            is_dynamic_kept_gn_only = (
                allows_dynamic_kept_by_pkg.get(pkg, False)
                and set(b_by_var) == {"gn"}
                and set(a_by_var) == {"gn"}
                and src_name not in migrated_names
                and (not host_base or host_base not in migrated_names)
            )
            if (
                not is_kept_gn_only
                and not is_unchanged_ancillary_dual
                and not is_dynamic_kept_gn_only
            ):
                if "bazel" not in a_by_var:
                    findings.append(
                        make_finding(
                            "dual_build_bazel_variant_missing",
                            "ERROR",
                            f"Dual-build package `{pkg}` keeps only the GN "
                            f"host test `{primary_b['name']}`; no "
                            "`bazel_test_suite` pattern selects the Bazel host test.",
                            remediation=REMEDIATION,
                            file=bfile,
                        )
                    )
                bz_host_rec = a_by_var.get("bazel")
                bz_host_lbl = (
                    (bz_host_rec["source_label"] or bz_host_rec["label"])
                    if bz_host_rec
                    else ""
                )
                bz_host_tname = (
                    bz_host_lbl.split(":", 1)[1].split("(", 1)[0]
                    if ":" in bz_host_lbl
                    else ""
                )
                is_bazel_only_host_test = (
                    bz_host_tname in bazel_only_host_by_pkg.get(pkg, set())
                )
                if (
                    "gn" in b_by_var
                    and "gn" not in a_by_var
                    and not is_bazel_only_host_test
                    and not any(
                        _is_skipped_dual_test(r, footers.skipped_dual_tests)
                        for r in (b_grp + a_matches)
                    )
                ):
                    has_attn_skip = any(
                        _is_attention_skipped_dual_test(
                            r, attention_skipped_by_pkg.get(pkg, set())
                        )
                        for r in (b_grp + a_matches)
                    )
                    tgt_lbl = (
                        bz_host_lbl
                        if bz_host_lbl
                        else (primary_b["source_label"] or primary_b["label"])
                    )
                    if (
                        not has_commit_msg
                        and has_attn_skip
                        and "bazel" in a_by_var
                    ):
                        findings.append(
                            make_finding(
                                "dual_build_gn_variant_skipped_pre_upload",
                                "INFO",
                                f"Dual-build package `{pkg}` skips the GN host "
                                f"test copy of `{primary_b['name']}` "
                                f"(`{primary_b['source_label']}`) via "
                                "`# Needs reviewer attention (bazel2gn skip):` "
                                "+ `# @bazel2gn:skip` while the change is "
                                "uncommitted (no commit message exists yet for "
                                "a `Skipped-Dual-Tests:` footer); the Bazel "
                                "host test passed parity.",
                                remediation=(
                                    "Include `Needs reviewer attention:`, "
                                    f"`Skipped-Dual-Tests: {tgt_lbl}`, and a "
                                    "numeric `Bug: <id>` in "
                                    "`CoderReport.summary` (and add "
                                    f"`Skipped-Dual-Tests: {tgt_lbl}` + "
                                    "`Bug: <id>` to the commit footers once "
                                    "`HEAD` has a `TAG: planter` commit). Do "
                                    "not dispute this INFO note."
                                ),
                                file=bfile,
                            )
                        )
                    else:
                        findings.append(
                            make_finding(
                                "dual_build_gn_variant_dropped",
                                "ERROR",
                                f"Dual-build package `{pkg}` (`## BAZEL2GN "
                                "SENTINEL` present) dropped the GN host test copy "
                                f"of `{primary_b['name']}` (`{primary_b['source_label']}`) "
                                "without `Skipped-Dual-Tests:` attestation.",
                                remediation=_dual_build_gn_dropped_remediation(
                                    pkg, tgt_lbl, has_attn_skip, has_commit_msg
                                ),
                                file=bfile,
                            )
                        )
        elif mode == "case3_gn2gone":
            if "bazel" not in a_by_var:
                findings.append(
                    make_finding(
                        "gn2gone_bazel_variant_missing",
                        "ERROR",
                        f"`gn2gone` sentinel removal in `{pkg}` dropped the "
                        f"GN host test `{primary_b['name']}` without keeping "
                        "an exported Bazel host test in `<build dir>/tests.json`.",
                        remediation=REMEDIATION,
                        file=bfile,
                    )
                )
            elif "gn" in b_by_var:
                findings.extend(
                    _check_attribute_parity(
                        b_by_var["gn"],
                        a_by_var["bazel"],
                        change_base,
                        workdir,
                    )
                )

        for a_rec in a_matches:
            findings.extend(
                _check_attribute_parity(primary_b, a_rec, change_base, workdir)
            )

    added_records = [a for a in after if id(a) not in matched_after_ids]

    for rec in dropped_records[:MAX_DROPPED_FINDINGS]:
        pkg = package_of(rec["source_label"] or rec["label"])
        bfile = _best_Build_file(pkg, bool(rec.get("bazel")), workdir)
        msg = (
            f"Test `{rec['name']}` ({rec['os']}/{rec['cpu']}, "
            f"`{rec['source_label'] or rec['label']}`) is in "
            f"`<build dir>/tests.json` before the change but not after the "
            "change, so neither `fx test` nor infra runs it anymore."
        )
        same_pkg = [
            a
            for a in added_records
            if a["os"] == rec["os"]
            and pkg
            and package_of(a["source_label"] or a["label"]) == pkg
        ]
        if same_pkg:
            shown = ", ".join(f"`{a['name']}`" for a in same_pkg[:5])
            extra = (
                "" if len(same_pkg) <= 5 else f" and {len(same_pkg) - 5} more"
            )
            msg += (
                f" Tests the change added in the same package: {shown}{extra}."
            )
        findings.append(
            make_finding(
                "test_dropped_from_tests_json",
                "ERROR",
                msg,
                remediation=REMEDIATION,
                file=bfile,
            )
        )

    if len(dropped_records) > MAX_DROPPED_FINDINGS:
        rest = dropped_records[MAX_DROPPED_FINDINGS:]
        rest_names = ", ".join(f"`{t['name']}`" for t in rest[:50])
        suffix = "" if len(rest) <= 50 else ", ..."
        findings.append(
            make_finding(
                "test_dropped_from_tests_json",
                "ERROR",
                f"{len(rest)} more tests from `<build dir>/tests.json` before "
                "the change are missing after the change: "
                f"{rest_names}{suffix}",
                remediation=REMEDIATION,
            )
        )

    return findings


def main(argv: Sequence[str] | None = None) -> int:
    """CLI entry point for standalone `tests.json` parity verification."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--before", required=True, help="Path to baseline tests.json."
    )
    parser.add_argument(
        "--after", required=True, help="Path to post-change tests.json."
    )
    parser.add_argument(
        "--package-states-json",
        default="",
        help="Optional JSON file mapping pkg_dir -> {before_gn, after_gn, after_bazel}.",
    )
    parser.add_argument(
        "--commit-msg-file",
        default="",
        help="Optional file containing commit message for footer parsing.",
    )
    parser.add_argument(
        "--change-base",
        default="HEAD",
        help="Change base label for diagnostics.",
    )
    parser.add_argument(
        "--workdir",
        default="",
        help="Optional Fuchsia checkout root for resolving BUILD file paths.",
    )
    args = parser.parse_args(argv)

    before_tests = load_tests_file(args.before)
    after_tests = load_tests_file(args.after)

    pkg_states: dict[str, PackageState] = {}
    if args.package_states_json:
        with open(args.package_states_json, encoding="utf-8") as fh:
            raw_states = json.load(fh)
        for pkg_dir, item in raw_states.items():
            pkg_states[pkg_dir] = PackageState(
                pkg_dir=pkg_dir,
                before_gn=item.get("before_gn"),
                after_gn=item.get("after_gn"),
                before_bazel=item.get("before_bazel"),
                after_bazel=item.get("after_bazel"),
            )

    commit_msg = ""
    if args.commit_msg_file and os.path.isfile(args.commit_msg_file):
        with open(
            args.commit_msg_file, encoding="utf-8", errors="replace"
        ) as fh:
            commit_msg = fh.read()

    findings = verify_parity(
        before_tests=before_tests,
        after_tests=after_tests,
        package_states=pkg_states,
        commit_msg=commit_msg,
        change_base=args.change_base,
        workdir=args.workdir,
    )
    if not findings:
        findings.append(
            make_finding(
                "tests_json_parity",
                "INFO",
                f"All {len(before_tests)} baseline test entries in "
                f"`<build dir>/tests.json` before the change satisfy "
                "migration parity.",
            )
        )
    print(json.dumps(findings, indent=2))
    return 1 if any(f["severity"] == "ERROR" for f in findings) else 0


if __name__ == "__main__":
    sys.exit(main())
