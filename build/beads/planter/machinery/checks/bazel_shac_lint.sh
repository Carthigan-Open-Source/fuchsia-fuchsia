#!/bin/bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Deterministic check mirroring the CQ static-checks shac Bazel lint rules
# (bazel_bzl_files_have_load_visibility, bazel_configurable_attributes,
# bazel_load_visibility, bazel_no_public_target_visibility,
# bazel_no_root_package_labels, ...). It runs the checkout's own
# scripts/shac/bazel_lint/main.py for every registered rule on each Bazel file
# (BUILD.bazel, BUILD, *.bzl, *.bazel) the change adds or modifies, so these
# failures surface in seconds even when the full shac run in build_verification
# is skipped. Prints a JSON array of findings on stdout.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKDIR="${PLANTER_WORKDIR:-.}"
CHANGE_BASE="${PLANTER_RESOLVED_CHANGE_BASE:-${PLANTER_CHANGE_BASE:-HEAD}}"

python3 - "$WORKDIR" "$CHANGE_BASE" "$SCRIPT_DIR" <<'PYEOF'
import ast
import json
import os
import re
import subprocess
import sys

sys.path.insert(0, sys.argv[3])
import planter_check_lib as pcl

workdir = os.path.abspath(sys.argv[1])
change_base = sys.argv[2].strip() or "HEAD"
sys.path.insert(0, os.path.abspath(sys.argv[3]))
import planter_check_lib as pcl

git_root, repo_prefix = pcl.resolve_git_context(workdir)
change_base = pcl.resolve_change_base(workdir, change_base)
lint_dir = os.path.join(workdir, "scripts", "shac", "bazel_lint")
main_py = os.path.join(lint_dir, "main.py")
bazel_star = os.path.join(workdir, "scripts", "shac", "bazel.star")
vendored_py = os.path.join(workdir, "scripts", "fuchsia-vendored-python")
lint_python = (
    vendored_py
    if os.path.isfile(vendored_py) and os.access(vendored_py, os.X_OK)
    else sys.executable
)

HUNK_RE = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")

REMEDIATION_BY_RULE = {
    "bazel_bzl_files_have_load_visibility": (
        "Add a top-level load visibility() call after the load() statements of the .bzl\n"
        "file: visibility(\"private\") when only BUILD files of its own package load it,\n"
        "otherwise the narrowest list of loading packages or subtrees."
    ),
    "bazel_configurable_attributes": (
        "Do not evaluate configurable symbolic macro attributes or `select()` values as\n"
        "booleans (`if attr:`, `attr or []`, `bool(attr)`), compare them to non-`None`\n"
        "values, place them in list/tuple/dict literals (`[attr]`), iterate/index/format\n"
        "them, or pass them to non-configurable attributes (`name`, `tags`, `testonly`,\n"
        "`visibility`). Use `+` / `|` (and `!= None` / `== None` on `None`-defaulted\n"
        "`attr.label()` or `inherit_attrs` parameters), or set `configurable = False` in\n"
        "`macro(attrs = {...})` per //docs/development/languages/bazel/style/rules_macros.md."
    ),
    "bazel_no_public_target_visibility": (
        "Replace \"//visibility:public\" with the visibility find_rdeps recommends\n"
        "(per_target_recommended_visibility); test entry points need no visibility."
    ),
    "bazel_no_root_package_labels": (
        "Never reference a file in a subdirectory through the root package ('//:<dir>/<file>').\n"
        "Use the label of the package that owns the file ('//<dir>:<file>'), adding a\n"
        "BUILD.bazel with exports_files([...], visibility = [...]) or a filegroup there\n"
        "(in a separate CL below the migration when the directory is outside its scope)."
    ),
    "bazel_no_test_suite_rollups": (
        "Delete the rollup target (test_suite(), or a stamp_group(), alias(), or\n"
        "filegroup() that only wraps tests) and any references to it, including\n"
        "deps from parent BUILD.gn groups; the area's bazel_test_suite() pattern\n"
        "in BUILD.gn finds the tests instead."
    ),
    "bazel_no_main_repo_labels_for_external_repos": (
        "Replace the main-repository `//...` label with the `@<repo>` label reported\n"
        "above (registered in `//build/bazel/toplevel.MODULE.bazel`) and re-run\n"
        "`fx bazel2gn`. Do not add `# @bazel2gn:path_overwrite:` when\n"
        "`//build/tools/bazel2gn/third_party_target_map.json` already maps the\n"
        "`@<repo>` label to the original GN label; only add `path_overwrite` if\n"
        "`fx bazel2gn` cannot translate that `@<repo>` target automatically.\n"
        "If C/C++ sources or headers in the migrated package fail to compile against\n"
        "`@<repo>` because they use repo-root-relative `#include \"<repo_path>/...\"`\n"
        "directives, rewrite only those `#include` lines to the repository's canonical\n"
        "header path (for example `#include <header/path.h>`), run\n"
        "`fx format-code --changed-lines --files=<file>` to sort includes, and note\n"
        "the include normalization in the commit body (`build_only_scope` allows\n"
        "registered-repository `#include` normalization)."
    ),
    "bazel_no_unwrapped_upstream_rule_uses": (
        "Replace unwrapped upstream C/C++ or Rust rules (`cc_library`, `cc_binary`,\n"
        "`cc_shared_library`, `cc_test`, `rust_*`) on added or migrated targets with\n"
        "Fuchsia wrappers (`fx_cc_library` or `fx_cc_{source,static}_library_zx`,\n"
        "`fx_cc_binary`, `fx_cc_shared_library`, `rustc_*`) from `//build/bazel/rules/...`.\n"
        "When adding a target to a pre-existing BUILD.bazel whose untouched target(s)\n"
        "are target-allowlisted for an upstream rule, keep the existing upstream `load()`\n"
        "for those untouched target(s) and add a separate `load()` for the Fuchsia wrapper;\n"
        "shac suppresses the upstream `load()` finding once only allowlisted targets call\n"
        "it. Do not edit untouched allowlisted targets or shac allowlists."
    ),
}
DEFAULT_REMEDIATION = (
    "Fix the reported Bazel lint finding in the file (the same rule fails CQ\n"
    "static-checks); run `fx lint --only=<rule> <file>` to confirm."
)
PREEXISTING_WARNING_REMEDIATION = (
    "Pre-existing shac warning on an untouched line/target of a pre-existing file;\n"
    "it does not block Gerrit CQ. Do not edit untouched pre-existing targets to\n"
    "silence it."
)


# Collect Bazel files added or modified by the change (tracked and untracked).
def git_lines(args):
    try:
        out = subprocess.check_output(
            ["git", "-C", git_root] + args, stderr=subprocess.DEVNULL, text=True
        )
    except Exception:
        return []
    return [l.strip() for l in out.splitlines() if l.strip()]


def git_ok(args):
    try:
        res = subprocess.run(
            ["git", "-C", git_root] + args,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        return res.returncode == 0
    except Exception:
        return False


# Read rules whose effective enforcement in scripts/shac/bazel.star is
# "unchanged_lines_warning_only" for the current repository (`repo_prefix`), so
# unchanged pre-existing lines downgrade to non-blocking `info` notes in Planter
# (matching shac downgrading them to non-blocking warnings).
def load_unchanged_warning_rules():
    rules = set()
    if not os.path.isfile(bazel_star):
        return rules
    try:
        with open(bazel_star, encoding="utf-8") as fh:
            tree = ast.parse(fh.read(), filename=bazel_star)
    except (OSError, SyntaxError):
        return rules

    consts = {}
    for stmt in tree.body:
        if (
            isinstance(stmt, ast.Assign)
            and len(stmt.targets) == 1
            and isinstance(stmt.targets[0], ast.Name)
            and isinstance(stmt.value, ast.Constant)
            and isinstance(stmt.value.value, str)
        ):
            consts[stmt.targets[0].id] = stmt.value.value

    def resolve_str(expr):
        if expr is None:
            return None
        if isinstance(expr, ast.Constant) and isinstance(expr.value, str):
            return expr.value
        if isinstance(expr, ast.Name) and expr.id in consts:
            return consts[expr.id]
        return None

    for node in ast.walk(tree):
        if not (
            isinstance(node, ast.Call)
            and isinstance(node.func, ast.Name)
            and node.func.id == "_make_bazel_lint_check"
        ):
            continue
        kwargs = {kw.arg: kw.value for kw in node.keywords if kw.arg}
        name = resolve_str(
            node.args[0] if node.args else kwargs.get("check_name")
        )
        if not name:
            continue
        enforcement = resolve_str(kwargs.get("enforcement")) or "all"
        subrepo_enforcement = resolve_str(kwargs.get("subrepo_enforcement"))
        effective_enforcement = (
            subrepo_enforcement
            if (repo_prefix and subrepo_enforcement is not None)
            else enforcement
        )
        if effective_enforcement == "unchanged_lines_warning_only":
            rules.add(name)
    return rules


UNCHANGED_WARNING_RULES = load_unchanged_warning_rules()
changed_lines_cache = {}
starlark_spans_cache = {}


# Collect added/modified line numbers and pure-deletion anchors for `rel_path`
# relative to `change_base`. Returns `(None, None)` when the file did not exist
# at `change_base` (newly added file: every line is considered changed).
def get_file_diff_lines(rel_path):
    if rel_path in changed_lines_cache:
        return changed_lines_cache[rel_path]
    if not git_ok(["cat-file", "-e", f"{change_base}:{rel_path}"]):
        changed_lines_cache[rel_path] = (None, None)
        return None, None
    changed = set()
    deletion_anchors = set()
    for raw in git_lines(["diff", "-U0", change_base, "--", rel_path]):
        m = HUNK_RE.match(raw)
        if not m:
            continue
        start = int(m.group(1))
        count = 1 if m.group(2) is None else int(m.group(2))
        if count > 0:
            changed.update(range(start, start + count))
        elif start > 0:
            # Pure deletion occurring strictly between `start` and `start + 1`.
            deletion_anchors.add(start)
    changed_lines_cache[rel_path] = (changed, deletion_anchors)
    return changed, deletion_anchors


# Collect top-level Starlark statement line spans so pre-existing warnings on
# untouched targets are distinguished from warnings on modified targets.
def get_top_level_starlark_spans(rel_path):
    if rel_path in starlark_spans_cache:
        return starlark_spans_cache[rel_path]
    spans = []
    full = os.path.join(git_root, rel_path)
    try:
        with open(full, encoding="utf-8", errors="replace") as f:
            tree = ast.parse(f.read())
        for stmt in tree.body:
            start_ln = getattr(stmt, "lineno", 0) or 0
            end_ln = getattr(stmt, "end_lineno", start_ln) or start_ln
            if start_ln > 0:
                spans.append((start_ln, max(start_ln, end_ln)))
    except (OSError, SyntaxError):
        pass
    starlark_spans_cache[rel_path] = spans
    return spans


# Downgrade non-blocking pre-existing shac findings on unchanged lines/targets
# of pre-existing files to `info` (matching shac + build_verification):
# 1. `unchanged_lines_warning_only` rules when `main.py` emits `error` on
#    unchanged lines (shac downgrades them to non-blocking warnings).
# 2. Rules that directly emit `warning` (such as
#    `bazel_package_default_visibility` or `bazel_load_visibility`) when
#    neither the finding's span nor its enclosing top-level Starlark statement
#    was modified.
def should_downgrade_to_info(rule, level, filepath, raw_line, end_line):
    if not raw_line or not filepath:
        return False
    changed_lines, deletion_anchors = get_file_diff_lines(filepath)
    if changed_lines is None:
        return False  # Newly added file: all findings belong to this change.
    end_ln = end_line or raw_line
    if any(ln in changed_lines for ln in range(raw_line, end_ln + 1)):
        return False
    if rule in UNCHANGED_WARNING_RULES and level == "error":
        return True
    if level == "warning":
        for stmt_start, stmt_end in get_top_level_starlark_spans(filepath):
            if stmt_start <= end_ln and raw_line <= stmt_end:
                if any(stmt_start <= ln <= stmt_end for ln in changed_lines):
                    return False
                if any(stmt_start <= ln < stmt_end for ln in deletion_anchors):
                    return False
                return True
        return True
    return False


# Read ignored directory prefixes from shac.textproto so bazel_shac_lint matches shac.
def load_shac_ignored_prefixes():
    prefixes = ["third_party/bazel_vendor/", "third_party/rust_crates/vendor/"]
    shac_cfg = os.path.join(git_root, "shac.textproto")
    if os.path.isfile(shac_cfg):
        try:
            with open(shac_cfg, encoding="utf-8") as cf:
                for raw_line in cf:
                    line = raw_line.split("#", 1)[0].strip()
                    if line.startswith("ignore:"):
                        val = line.split(":", 1)[1].strip().strip('"').strip("/")
                        if val:
                            prefixes.append(val + "/")
        except OSError:
            pass
    return tuple(sorted(set(prefixes)))


SHAC_IGNORED_PREFIXES = load_shac_ignored_prefixes()


def is_bazel_file(path):
    base = os.path.basename(path)
    ws_path = pcl.to_workspace_path(path, repo_prefix)
    # shac skips paths listed in shac.textproto ignore entries, vendored Bazel
    # repositories, upstream third-party source trees, and symlinks.
    if path.startswith(SHAC_IGNORED_PREFIXES) or ws_path.startswith(
        SHAC_IGNORED_PREFIXES
    ):
        return False
    if ws_path.startswith("third_party/") and "/src/" in ws_path:
        return False
    full = os.path.join(git_root, path)
    if os.path.islink(full):
        return False
    return base in ("BUILD.bazel", "BUILD") or base.endswith(".bzl") or base.endswith(".bazel")


def changed_bazel_files():
    changed = set(git_lines(["diff", "--name-only", "--diff-filter=AMR", change_base]))
    changed.update(git_lines(["ls-files", "--others", "--exclude-standard"]))
    return sorted(
        p for p in changed if is_bazel_file(p) and os.path.isfile(os.path.join(git_root, p))
    )


# Discover the rule names main.py registers (its --check choices).
def registered_rules():
    sys.path.insert(0, lint_dir)
    try:
        import importlib

        importlib.import_module("checks")
        from framework import REGISTRY

        return sorted(REGISTRY.keys())
    except Exception:
        return []


# Run one rule on the files; returns main.py's JSON findings (empty on tool error).
def run_rule(rule, files):
    try:
        res = subprocess.run(
            [
                lint_python,
                main_py,
                "--check",
                rule,
                "--root",
                git_root,
                "--fuchsia-dir",
                workdir,
                "--subrepo-prefix",
                repo_prefix,
                "--json",
            ]
            + files,
            cwd=git_root,
            capture_output=True,
            text=True,
            timeout=120,
        )
    except Exception:
        return []
    if res.returncode not in (0, 42):
        return []
    try:
        data = json.loads(res.stdout or "[]")
    except ValueError:
        return []
    return data if isinstance(data, list) else []


findings = []
files = changed_bazel_files()


# main.py rejects a whole invocation when one file has a kind the rule does not
# apply to, so run each rule separately on .bzl files, BUILD files and others.
def file_kind(path):
    base = os.path.basename(path)
    if base.endswith(".bzl"):
        return "bzl"
    if base in ("BUILD.bazel", "BUILD") or base.endswith(".BUILD.bazel"):
        return "build"
    return "other"


groups = {}
for p in files:
    groups.setdefault(file_kind(p), []).append(p)

if files and os.path.isfile(main_py):
    for rule in registered_rules():
        rule_findings = []
        for group in groups.values():
            rule_findings.extend(run_rule(rule, group))
        for f in rule_findings:
            level = f.get("level", "error")
            if level not in ("error", "warning"):
                continue
            filepath = f.get("filepath", "")
            raw_line = f.get("line")
            downgraded = should_downgrade_to_info(
                rule, level, filepath, raw_line, f.get("end_line")
            )
            if downgraded:
                level = "info"
            message = f.get("message", "")
            if f.get("url"):
                message += f" See {f['url']}."
            remediation = (
                PREEXISTING_WARNING_REMEDIATION
                if downgraded
                else REMEDIATION_BY_RULE.get(rule, DEFAULT_REMEDIATION)
            )
            findings.append({
                "source": "bazel_shac_lint",
                "category": rule,
                "severity": level,
                "file": pcl.to_workspace_path(filepath, repo_prefix),
                "line": raw_line or 1,
                "message": f"[shac {rule}] {message}",
                "remediation": remediation,
            })

print(json.dumps(findings, indent=2))
PYEOF
