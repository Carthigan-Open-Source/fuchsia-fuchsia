#!/bin/bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# gn_attr_parity: GN-only target attributes that bazel2gn does not translate from a plain
# BUILD.bazel attribute must not be dropped.
#
# Some GN target attributes change how (or in which toolchain variants) GN builds a target and
# have no plain BUILD.bazel attribute that bazel2gn translates:
#   - exclude_toolchain_tags = [ ... ]  (e.g. "instrumented", "asan", "hwasan", "heapdump": the
#     target, and a rustc_* target's with_unit_tests test, are not built/run in those variants)
#   - configs -= [ ... ]                (removes default configs, e.g. implicit host libs)
#   - disable_syslog_backend = ...      (no implicit syslog backend dependency)
#   - toolchain-qualified assert_no_deps entries (e.g.
#     "//third_party/rust_crates:serde_json5($current_toolchain)": only the target toolchain is
#     restricted, so build tools may still use the crate; the unqualified `assert_no_deps=` tag
#     form would restrict every toolchain)
# Converting such a target to bazel2gn without naming the attribute in BUILD.bazel silently
# drops it: the generated GN target then fails to link in instrumented builders or its tests run
# (and fail) in sanitizer builders. bazel2gn emits them when BUILD.bazel names them with
# `# @bazel2gn:raw_attribute:` (or dedicated forms such as `disable_instrumentation`,
# `disable_build_flags`, and the tags newer bazel2gn versions document), and migration_sanity
# accepts such generated lines below the sentinel.
#
# For every changed package, each GN target at $PLANTER_CHANGE_BASE carrying one of these
# attributes (directly, or through `forward_variables_from(<scope>, ...)` of a scope defined in the
# same BUILD.gn) must still exist in the package's BUILD.gn with the same values
# (gn_only_attr_dropped, error), unless the target is no longer compiled in GN (e.g. Case 1
# BUILD.gn deletion or a `bazel_fuchsia_package` / `bazel_host_tool` cutover) and its migrated
# BUILD.bazel target (or wrapped binary under `linux_resource` / `fx_packaged_binary`) satisfies
# the attribute in Bazel (`disable_syslog_backend` is GN-only because Bazel binaries have no
# implicit syslog backend dependency; `configs -=` maps to `disable_build_flags`;
# `exclude_toolchain_tags` maps to `disable_instrumentation` / `exclude_toolchain_tags` /
# `linux_resource`; toolchain-qualified `assert_no_deps` maps to `assert_no_deps*` tags).
#
# Exception (template semantics, see build/rust/rustc_library.gni): rustc_library and
# rustc_staticlib forward exclude_toolchain_tags only to their with_unit_tests test
# (`<name>_test`), never to the library artifact, and rustc_macro does not use it at all. For
# those templates a dropped exclude_toolchain_tags is accepted when the base target had no
# with_unit_tests, or when the current BUILD.gn keeps a hand-written `<name>_test` target with
# the same exclude_toolchain_tags values.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKDIR="${PLANTER_WORKDIR:-.}"
TARGET_DIR="${PLANTER_TARGET_DIR:-}"

python3 - "$SCRIPT_DIR" "$WORKDIR" "$TARGET_DIR" <<'PYEOF'
import ast
import json
import os
import re
import subprocess
import sys

script_dir = os.path.abspath(sys.argv[1])
sys.path.insert(0, script_dir)
try:
    import planter_check_lib as pcl
except ImportError:
    pcl = None
try:
    import rdeps_lib
except ImportError:
    rdeps_lib = None

workdir = os.path.abspath(sys.argv[2])
target_dir = (
    pcl.normalize_target_dir(sys.argv[3], workdir=workdir)
    if pcl is not None
    else sys.argv[3].strip().strip("/")
)
git_root, repo_prefix = (
    pcl.resolve_git_context(
        workdir, target_dirs=[target_dir] if target_dir else None
    )
    if pcl is not None
    else (workdir, "")
)
change_base = (
    os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
    or (
        pcl.resolve_change_base(
            workdir, target_dirs=[target_dir] if target_dir else None
        )
        if pcl is not None
        else ""
    )
    or os.environ.get("PLANTER_CHANGE_BASE", "").strip()
    or "HEAD"
)


def _emit(findings, category, severity, file, line, message, remediation=""):
    d = {
        "source": "gn_attr_parity",
        "category": category,
        "severity": severity,
        "file": file,
        "line": line,
        "message": message,
    }
    if remediation:
        d["remediation"] = remediation
    findings.append(d)


GN_TARGET = re.compile(r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{')
NOT_TARGETS = {"template", "declare_args", "foreach", "forward_variables_from", "if"}
LIST_ATTRS = {
    "exclude_toolchain_tags": r"exclude_toolchain_tags\s*\+?=",
    "configs -=": r"configs\s*-=",
    "assert_no_deps": r"assert_no_deps\s*\+?=",
}
# GN variable each tracked attribute is assigned to (for forward_variables_from filtering).
ATTR_GN_VARS = {
    "exclude_toolchain_tags": "exclude_toolchain_tags",
    "configs -=": "configs",
    "assert_no_deps": "assert_no_deps",
    "disable_syslog_backend": "disable_syslog_backend",
}
SCALAR_ATTRS = {"disable_syslog_backend": r"disable_syslog_backend\s*="}
# Templates whose library artifact ignores exclude_toolchain_tags (only their unit test uses it).
TEST_ONLY_EXCLUDE_TEMPLATES = {"rustc_library", "rustc_staticlib"}
NO_EXCLUDE_TEMPLATES = {"rustc_macro"}
WITH_UNIT_TESTS = re.compile(r"(?<![\w.])with_unit_tests\s*=\s*true\b")


def git(args):
    if pcl is not None:
        return pcl.git_output(git_root, args, default=None)
    try:
        return subprocess.run(
            ["git", "-C", git_root] + args,
            capture_output=True,
            text=True,
            check=True,
        ).stdout
    except Exception:
        return None


def git_ws_lines(args):
    if pcl is not None:
        return pcl.git_ws_lines(git_root, args, repo_prefix=repo_prefix)
    return [l.strip() for l in (git(args) or "").splitlines() if l.strip()]


def git_show(ref, ws_path):
    if pcl is not None:
        return pcl.git_show(
            git_root, ref, ws_path, repo_prefix=repo_prefix, default=None
        )
    return git(["show", f"{ref}:{ws_path}"])


def to_repo_pathspecs(ws_paths):
    if pcl is not None:
        return pcl.to_repo_pathspecs(ws_paths, repo_prefix)
    return [p for p in ws_paths if p]


# Extract same-file GN `template("<name>")` inner target bodies so invocations of local
# wrapper templates inherit their attributes (`test_deps`, `deps`, `sources`, `rustenv`, etc.).
def _extract_local_gn_templates(text):
    templates = {}
    if not text:
        return templates
    for m in GN_TARGET.finditer(text):
        if m.group(1) != "template":
            continue
        depth, i = 1, m.end()
        while i < len(text) and depth:
            depth += {"{": 1, "}": -1}.get(text[i], 0)
            i += 1
        tmpl_body = text[m.end() : i - 1]
        inner_m = re.search(r"\b([A-Za-z_]\w*)\(\s*target_name\s*\)\s*\{", tmpl_body)
        if inner_m:
            idepth, ii = 1, inner_m.end()
            while ii < len(tmpl_body) and idepth:
                idepth += {"{": 1, "}": -1}.get(tmpl_body[ii], 0)
                ii += 1
            templates[m.group(2)] = tmpl_body[inner_m.end() : ii - 1]
        else:
            templates[m.group(2)] = tmpl_body
    return templates


def targets(text):
    out = {}
    if not text:
        return out
    local_templates = _extract_local_gn_templates(text)
    for m in GN_TARGET.finditer(text):
        if m.group(1) in NOT_TARGETS:
            continue
        depth, i = 1, m.end()
        while i < len(text) and depth:
            depth += {"{": 1, "}": -1}.get(text[i], 0)
            i += 1
        body = text[m.end():i - 1]
        if m.group(1) in local_templates:
            body = local_templates[m.group(1)] + "\n" + body
        line = text.count("\n", 0, m.start()) + 1
        out.setdefault(m.group(2), (m.group(1), line, body))
    return out


# Tokenize GN `if (...)`, `else if (...)`, `else`, target/template headers, `assert(...)`,
# string literals, and braces.
GN_TOKEN_RE = re.compile(
    r'\}\s*else\s+if\s*\(((?:[^(){}"]|"(?:\\.|[^"\\])*"|\([^()"{}]*\))+)\)\s*\{'
    r'|\}\s*(else)\s*\{'
    r'|\b(if)\s*\(((?:[^(){}"]|"(?:\\.|[^"\\])*"|\([^()"{}]*\))+)\)\s*\{'
    r'|\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{'
    r'|\b(assert)\s*\(((?:[^,(){}"]|"(?:\\.|[^"\\])*"|\([^()"{}]*\))+)\s*(?:\)|,)'
    r'|"(?:\\.|[^"\\])*"'
    r"|\{|\}"
)


# Normalize equivalent GN host/Fuchsia platform guards (`!is_fuchsia`,
# `current_toolchain == host_toolchain`, `is_linux || is_mac`, etc.) to canonical
# `"is_host"` or `"is_fuchsia"` tokens for parity checks against bazel2gn output.
def _strip_outer_parens(expr):
    c = expr
    while c.startswith("(") and c.endswith(")"):
        inner = c[1:-1]
        depth = 0
        balanced = True
        for ch in inner:
            depth += {"(": 1, ")": -1}.get(ch, 0)
            if depth < 0:
                balanced = False
                break
        if balanced and depth == 0:
            c = inner
        else:
            break
    return c


def _normalize_platform_cond(raw_cond):
    c = _strip_outer_parens(re.sub(r"\s+", "", raw_cond or ""))
    if c.startswith("!(") and c.endswith(")"):
        neg_inner = _strip_outer_parens(c[1:])
        if neg_inner in ("is_fuchsia", "is_host"):
            c = f"!{neg_inner}"
    if c in (
        "is_host",
        "!is_fuchsia",
        "current_toolchain==host_toolchain",
        "host_toolchain==current_toolchain",
        'current_os!="fuchsia"',
        "is_linux||is_mac",
        "is_mac||is_linux",
        "is_host&&is_linux",
        "is_linux&&is_host",
        "is_host&&is_mac",
        "is_mac&&is_host",
        "is_host&&(is_linux||is_mac)",
        "(is_linux||is_mac)&&is_host",
        "is_host||is_linux",
        "is_linux||is_host",
        "is_host||is_fidl_toolchain",
        "is_fidl_toolchain||is_host",
    ):
        return "is_host"
    if c in (
        "is_fuchsia",
        "!is_host",
        "current_toolchain!=host_toolchain",
        "host_toolchain!=current_toolchain",
        "current_toolchain==default_toolchain",
        "default_toolchain==current_toolchain",
        'current_os=="fuchsia"',
    ):
        return "is_fuchsia"
    return (raw_cond or "").strip()


# Negate a GN `if (...)` condition expression for its corresponding `else` branch.
def _negate_gn_cond(raw_cond):
    c = _strip_outer_parens(re.sub(r"\s+", " ", (raw_cond or "").strip())).strip()
    if not c:
        return ""
    if re.fullmatch(r"!\s*[A-Za-z_]\w*", c):
        negated = c[1:].strip()
    elif c.startswith("!(") and _strip_outer_parens(c[1:]) != c[1:]:
        negated = _strip_outer_parens(c[1:]).strip()
    elif re.fullmatch(r"[A-Za-z_]\w*", c):
        negated = f"!{c}"
    else:
        cmp_m = re.fullmatch(r'([A-Za-z0-9_."]+)\s*(==|!=)\s*([A-Za-z0-9_."]+)', c)
        if cmp_m:
            op = "!=" if cmp_m.group(2) == "==" else "=="
            negated = f"{cmp_m.group(1)} {op} {cmp_m.group(3)}"
        else:
            negated = f"!({c})"
    if re.sub(r"\s+", "", negated) in (
        "current_toolchain!=default_toolchain",
        "default_toolchain!=current_toolchain",
    ):
        return negated
    norm_orig = _normalize_platform_cond(c)
    norm_neg = _normalize_platform_cond(negated)
    if norm_orig == "is_fuchsia" and norm_neg != "is_host":
        return "!is_fuchsia"
    if norm_orig == "is_host" and norm_neg != "is_fuchsia":
        return "is_fuchsia"
    return negated


# Expand raw `(cond, line)` pairs into a set containing both raw and normalized platform tokens.
def _expand_platform_conds(cond_pairs):
    expanded = set()
    for raw_c, _ in cond_pairs:
        expanded.add(raw_c)
        expanded.add(_normalize_platform_cond(raw_c))
    return expanded


# Return the expanded condition set for `new_tmpl` in `old_info`, preferring per-template
# conditions when the same target name had distinct templates in mutually exclusive branches.
def _old_target_conds(old_info, new_tmpl):
    by_tmpl = old_info.get("by_tmpl", {})
    if new_tmpl in by_tmpl:
        t_info = by_tmpl[new_tmpl]
        return _expand_platform_conds(t_info["enclosing"] + t_info["inner"])
    return _expand_platform_conds(old_info["enclosing"] + old_info["inner"])


# Parse enclosing and inner `if (...)` / `else if (...)` / `else` / `assert(...)` conditions for
# each GN target in `text`, propagating conditions from file-level `assert(...)` and file-local
# `template(...)` definitions.
def parse_gn_target_conditions(text):
    out = {}
    if not text:
        return out
    cleaned = "\n".join(
        re.sub(r'("(?:\\.|[^"\\])*")|#.*$', lambda m: m.group(1) or "", ln)
        for ln in text.splitlines()
    )
    stack = []
    if_starts = {}
    tmpl_inner = {}
    tmpl_enclosing = {}
    file_asserts = []

    def _record_inner_cond(cond, cond_line, body_start):
        tnames = []
        for kind, tname, _, tmeta in stack:
            if kind == "target" and tname in out:
                out[tname]["inner"].append((cond, cond_line))
                if tmeta and tmeta in out[tname]["by_tmpl"]:
                    out[tname]["by_tmpl"][tmeta]["inner"].append((cond, cond_line))
                tnames.append(tname)
            elif kind == "template" and tname:
                tmpl_inner.setdefault(tname, []).append((cond, cond_line))
        if tnames:
            if_starts[len(stack)] = (tnames, cond, cond_line, body_start)

    def _close_top_frame(close_idx):
        if not stack:
            return None
        popped_depth = len(stack)
        popped = stack.pop()
        if popped_depth in if_starts:
            tnames, icond, iline, istart = if_starts.pop(popped_depth)
            ibody = cleaned[istart:close_idx]
            for tn in tnames:
                out[tn].setdefault("inner_bodies", {})[(icond, iline)] = ibody
        return popped

    for m in GN_TOKEN_RE.finditer(cleaned):
        tok = m.group(0)
        line = cleaned.count("\n", 0, m.start()) + 1
        if m.group(1) is not None:
            popped = _close_top_frame(m.start())
            prev_chain = popped[3] if (popped and popped[0] == "if") else []
            cond = re.sub(r"\s+", " ", m.group(1).strip())
            else_pos = cleaned.find("else", m.start())
            else_line = (
                cleaned.count("\n", 0, else_pos) + 1 if else_pos >= 0 else line
            )
            stack.append(("if", cond, else_line, prev_chain + [cond]))
            _record_inner_cond(cond, else_line, m.end())
        elif m.group(2) is not None:
            popped = _close_top_frame(m.start())
            prev_chain = popped[3] if (popped and popped[0] == "if") else []
            else_pos = cleaned.find("else", m.start())
            else_line = (
                cleaned.count("\n", 0, else_pos) + 1 if else_pos >= 0 else line
            )
            if prev_chain:
                if len(prev_chain) == 1:
                    cond = _negate_gn_cond(prev_chain[0])
                else:
                    cond = " && ".join(
                        neg for neg in (_negate_gn_cond(c) for c in prev_chain) if neg
                    )
            else:
                cond = ""
            if cond:
                stack.append(("if", cond, else_line, []))
                _record_inner_cond(cond, else_line, m.end())
            else:
                stack.append(("other", "", else_line, []))
        elif m.group(3) == "if":
            cond = re.sub(r"\s+", " ", m.group(4).strip())
            stack.append(("if", cond, line, [cond]))
            _record_inner_cond(cond, line, m.end())
        elif m.group(5):
            tmpl, tname = m.group(5), m.group(6)
            if tmpl == "template":
                stack.append(("template", tname, line, None))
                continue
            if tmpl in NOT_TARGETS:
                stack.append(("other", "", line, None))
                continue
            enclosing = [(c, l) for k, c, l, _ in stack if k == "if"]
            info = out.setdefault(
                tname,
                {
                    "tmpl": tmpl,
                    "line": line,
                    "enclosing": [],
                    "direct_if_enclosing": [],
                    "inner": [],
                    "inner_bodies": {},
                    "by_tmpl": {},
                },
            )
            info["enclosing"].extend(enclosing)
            info["direct_if_enclosing"].extend(enclosing)
            t_info = info["by_tmpl"].setdefault(tmpl, {"enclosing": [], "inner": []})
            t_info["enclosing"].extend(enclosing)
            stack.append(("target", tname, line, tmpl))
        elif m.group(7) == "assert":
            acond = _normalize_platform_cond(m.group(8))
            if acond not in ("is_host", "is_fuchsia"):
                continue
            in_target_or_tmpl = False
            for kind, tname, _, tmeta in stack:
                if kind == "target" and tname in out:
                    out[tname]["enclosing"].append((acond, line))
                    if tmeta and tmeta in out[tname]["by_tmpl"]:
                        out[tname]["by_tmpl"][tmeta]["enclosing"].append((acond, line))
                    in_target_or_tmpl = True
                elif kind == "template" and tname:
                    tmpl_enclosing.setdefault(tname, []).append((acond, line))
                    in_target_or_tmpl = True
            if not in_target_or_tmpl and not any(k == "if" for k, _, _, _ in stack):
                file_asserts.append((acond, line))
        elif tok == "{":
            stack.append(("other", "", line, None))
        elif tok == "}":
            _close_top_frame(m.start())
    for tname, info in out.items():
        if file_asserts:
            info["enclosing"] = list(file_asserts) + info["enclosing"]
            for t_info in info["by_tmpl"].values():
                t_info["enclosing"] = list(file_asserts) + t_info["enclosing"]
        if info["tmpl"] in tmpl_enclosing:
            info["enclosing"].extend(tmpl_enclosing[info["tmpl"]])
        if info["tmpl"] in tmpl_inner:
            info["inner"].extend(tmpl_inner[info["tmpl"]])
        for t_key, t_info in info["by_tmpl"].items():
            if t_key in tmpl_enclosing:
                t_info["enclosing"].extend(tmpl_enclosing[t_key])
            if t_key in tmpl_inner:
                t_info["inner"].extend(tmpl_inner[t_key])
    return out


# Check whether an inner `if (...)` inside a `group(...)` only gates newly added
# `bazel_test_suite` dependencies (e.g. `if (!is_asan) { deps += [ ":bazel_tests" ] }`
# matching `exclude_toolchain_tags` on the GN test binary, which Bazel ignores),
# or an inner `if (...)` inside an area `bazel_test_suite(...)` that only adjusts
# its test selection (e.g. `if (is_asan) { exclude_tests += [...] }`), which is
# how tests that can't run in some configs are kept out of the area suite.
def is_bazel_test_suite_inner_guard(pkg, new_info, cond, cond_line, above_after):
    ibody = new_info.get("inner_bodies", {}).get((cond, cond_line), "")
    if not ibody:
        return False
    if new_info.get("tmpl") == "bazel_test_suite":
        body = re.sub(r'"(?:\\.|[^"\\])*"', '""', ibody)
        return bool(
            re.fullmatch(
                r'\s*(?:(?:exclude_tests|test_kinds|tests)\s*[+-]?=\s*\[(?:\s|,|"")*\]\s*)+',
                body,
            )
        )
    if new_info.get("tmpl") != "group":
        return False
    above_code = re.sub(r"#[^\n]*", "", above_after or "")
    bts_names = set(
        re.findall(r'\bbazel_test_suite\(\s*"([^"$]+)"\s*\)', above_code)
    )
    if not bts_names:
        return False
    refs = re.findall(r'"([^"]+)"', ibody)
    if not refs:
        return False
    for ref in refs:
        base_ref = ref.split("(", 1)[0].strip()
        if base_ref.startswith(":"):
            tname = base_ref[1:]
        elif pkg and base_ref.startswith(f"//{pkg}:"):
            tname = base_ref[len(f"//{pkg}:") :]
        else:
            return False
        if tname not in bts_names:
            return False
    return True


# Collect unconditional dependency label strings from a Starlark AST node,
# ignoring conditional branches inside `select({...})`.
def _collect_unconditional_bazel_labels(node, top_vars):
    if node is None:
        return []
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return [node.value]
    if isinstance(node, (ast.List, ast.Tuple)):
        out = []
        for elem in node.elts:
            out.extend(_collect_unconditional_bazel_labels(elem, top_vars))
        return out
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        return _collect_unconditional_bazel_labels(
            node.left, top_vars
        ) + _collect_unconditional_bazel_labels(node.right, top_vars)
    if isinstance(node, ast.Name):
        return list(top_vars.get(node.id, []))
    return []


# Check whether `dep_pkg:dep_name` is already restricted to `cond` (`is_host` or
# `is_fuchsia`) in its own BUILD.gn or BUILD.bazel, meaning any target with an
# unconditional dependency on it could never build on other platforms in GN.
def _is_dep_restricted_to_platform(dep_pkg, dep_name, cond):
    gn_path = (
        os.path.join(workdir, dep_pkg, "BUILD.gn")
        if dep_pkg
        else os.path.join(workdir, "BUILD.gn")
    )
    if os.path.isfile(gn_path):
        try:
            with open(gn_path, encoding="utf-8") as gf:
                dep_gn = gf.read()
        except OSError:
            dep_gn = ""
        if dep_gn:
            dep_clean = "\n".join(
                re.sub(r'("(?:\\.|[^"\\])*")|#.*$', lambda m: m.group(1) or "", ln)
                for ln in dep_gn.splitlines()
            )
            if cond == "is_host" and re.search(
                r"(?m)^\s*assert\(\s*(?:is_host|!\s*is_fuchsia)\b", dep_clean
            ):
                return True
            if cond == "is_fuchsia" and re.search(
                r"(?m)^\s*assert\(\s*(?:is_fuchsia|!\s*is_host)\b", dep_clean
            ):
                return True
            dep_conds = parse_gn_target_conditions(dep_gn)
            if dep_name in dep_conds:
                dep_enc = _expand_platform_conds(dep_conds[dep_name]["enclosing"])
                opposite = "is_host" if cond == "is_fuchsia" else "is_fuchsia"
                if cond in dep_enc and opposite not in dep_enc:
                    return True
                if cond == "is_host" and dep_conds[dep_name].get("tmpl") in (
                    "bazel_ffx_tool",
                    "bazel_host_tool",
                    "bazel_py_host_tool",
                    "ffx_plugin",
                    "ffx_tool",
                    "go_test",
                    "host_test",
                    "host_test_data",
                    "python_binary",
                    "python_host_test",
                    "python_library",
                    "python_mobly_test",
                    "python_perf_test",
                ):
                    return True
    bz_path = (
        os.path.join(workdir, dep_pkg, "BUILD.bazel")
        if dep_pkg
        else os.path.join(workdir, "BUILD.bazel")
    )
    if os.path.isfile(bz_path):
        try:
            with open(bz_path, encoding="utf-8") as bf:
                dep_bz = bf.read()
            dep_tree = ast.parse(dep_bz, filename=bz_path)
        except (OSError, SyntaxError):
            dep_bz, dep_tree = "", None
        if dep_tree is not None:
            host_only_rules = {
                "cc_binary_host_tool",
                "ffx_plugin",
                "ffx_tool",
                "go_binary_host_tool",
                "golden_test",
                "host_cc_test",
                "host_go_test",
                "host_py_test",
                "host_rustc_test",
                "host_shac_test",
                "host_test",
                "host_test_data_files",
                "host_test_data_map",
                "idk_cc_binary_host_tool",
                "idk_ffx_tool",
                "idk_go_binary_host_tool",
                "idk_rustc_binary_host_tool",
                "py_binary",
                "py_binary_host_tool",
                "py_library",
                "py_zipapp_binary",
                "rustc_binary_host_tool",
                "wrap_host_rust_test",
            }
            for stmt in dep_tree.body:
                if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
                    continue
                call = stmt.value
                rname = call.func.id if isinstance(call.func, ast.Name) else ""
                kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
                nm = kws.get("name")
                if not (isinstance(nm, ast.Constant) and nm.value == dep_name):
                    continue
                if cond == "is_host" and rname in host_only_rules:
                    return True
                tcw = kws.get("target_compatible_with")
                if tcw is not None:
                    tcw_seg = ast.get_source_segment(dep_bz, tcw) or ""
                    if "select(" not in tcw_seg:
                        if cond == "is_host" and (
                            "HOST_OS_CONSTRAINTS" in tcw_seg
                            or "HOST_CONSTRAINTS" in tcw_seg
                        ):
                            return True
                        if cond == "is_fuchsia" and "@platforms//os:fuchsia" in tcw_seg:
                            return True
    return False


# Check whether `target_name` in `bz_txt` has an unconditional dependency that is
# itself restricted to `cond` (`is_host` or `is_fuchsia`).
def _target_has_platform_restricted_dep(bz_txt, cur_pkg, target_name, cond):
    if not bz_txt or cond not in ("is_host", "is_fuchsia"):
        return False
    try:
        tree = ast.parse(bz_txt)
    except SyntaxError:
        return False
    top_vars = {}
    for stmt in tree.body:
        if (
            isinstance(stmt, ast.Assign)
            and len(stmt.targets) == 1
            and isinstance(stmt.targets[0], ast.Name)
        ):
            top_vars[stmt.targets[0].id] = _collect_unconditional_bazel_labels(
                stmt.value, top_vars
            )
    dep_attrs = (
        "deps",
        "public_deps",
        "implementation_deps",
        "link_deps",
        "proc_macro_deps",
    )
    for stmt in tree.body:
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            continue
        call = stmt.value
        kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
        nm = kws.get("name")
        if not (isinstance(nm, ast.Constant) and nm.value == target_name):
            continue
        for attr in dep_attrs:
            for raw_lbl in _collect_unconditional_bazel_labels(kws.get(attr), top_vars):
                lbl = raw_lbl[1:] if raw_lbl.startswith("@//") else raw_lbl
                if lbl.startswith("//"):
                    body = lbl[2:]
                    if ":" in body:
                        d_pkg, d_name = body.split(":", 1)
                    else:
                        d_pkg = body.strip("/")
                        d_name = d_pkg.rsplit("/", 1)[-1]
                    d_pkg = d_pkg.strip("/")
                elif lbl.startswith(":"):
                    d_pkg, d_name = cur_pkg, lbl[1:]
                else:
                    continue
                if d_pkg.startswith("third_party/rust_crates"):
                    continue
                if _is_dep_restricted_to_platform(d_pkg, d_name, cond):
                    return True
    return False


# Zircon C++ headers that zircon/system/ulib/zx/BUILD.gn only exposes under
# `if (is_fuchsia && !is_kernel)` (unlike `lib/zx/result.h`, which is cross-platform).
_FUCHSIA_ONLY_ZX_HEADERS = frozenset(
    {
        "lib/zx/bti.h",
        "lib/zx/channel.h",
        "lib/zx/clock.h",
        "lib/zx/counter.h",
        "lib/zx/debuglog.h",
        "lib/zx/event.h",
        "lib/zx/eventpair.h",
        "lib/zx/exception.h",
        "lib/zx/fifo.h",
        "lib/zx/guest.h",
        "lib/zx/handle.h",
        "lib/zx/interrupt.h",
        "lib/zx/iob.h",
        "lib/zx/iommu.h",
        "lib/zx/job.h",
        "lib/zx/msi.h",
        "lib/zx/object.h",
        "lib/zx/object_traits.h",
        "lib/zx/pager.h",
        "lib/zx/pmt.h",
        "lib/zx/port.h",
        "lib/zx/process.h",
        "lib/zx/profile.h",
        "lib/zx/resource.h",
        "lib/zx/socket.h",
        "lib/zx/stream.h",
        "lib/zx/suspend_token.h",
        "lib/zx/task.h",
        "lib/zx/thread.h",
        "lib/zx/time.h",
        "lib/zx/timer.h",
        "lib/zx/vcpu.h",
        "lib/zx/vmar.h",
        "lib/zx/vmo.h",
    }
)

_GN_IF_OR_STR_RE = re.compile(
    r'"(?:\\.|[^"\\])*"'
    r'|\b(?:if\s*\((?:[^(){}"]|"(?:\\.|[^"\\])*"|\([^()"{}]*\))*\)'
    r'|else\s+if\s*\((?:[^(){}"]|"(?:\\.|[^"\\])*"|\([^()"{}]*\))*\)'
    r'|else)\s*\{'
)


# Strip GN `#` line comments while preserving `#` inside double-quoted strings.
def _plat_strip_gn_comments(text):
    if not text:
        return ""
    return "\n".join(
        re.sub(r'("(?:\\.|[^"\\])*")|#.*$', lambda m: m.group(1) or "", ln)
        for ln in text.splitlines()
    )


# Remove `if (...) { ... }` / `else if (...) { ... }` / `else { ... }` blocks from a
# GN target body so only unconditional statements remain.
def _plat_strip_gn_if_blocks(body):
    cleaned = _plat_strip_gn_comments(body)
    out = []
    i = 0
    n = len(cleaned)
    while i < n:
        m = _GN_IF_OR_STR_RE.search(cleaned, i)
        if not m:
            out.append(cleaned[i:])
            break
        if m.group(0).startswith('"'):
            out.append(cleaned[i : m.end()])
            i = m.end()
            continue
        out.append(cleaned[i : m.start()])
        depth = 1
        j = m.end()
        in_str = False
        esc = False
        while j < n and depth > 0:
            ch = cleaned[j]
            if in_str:
                if esc:
                    esc = False
                elif ch == "\\":
                    esc = True
                elif ch == '"':
                    in_str = False
            else:
                if ch == '"':
                    in_str = True
                elif ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
            j += 1
        i = j
    return "".join(out)


# Extract quoted string items from GN list assignments (`attr = [...]` / `attr += [...]`).
def _plat_extract_gn_list_attr(body, attr_names):
    vals = []
    if not body:
        return vals
    names_pat = "|".join(re.escape(a) for a in attr_names)
    pat = re.compile(
        r"(?<![\w.])(?:"
        + names_pat
        + r")\s*\+?=\s*((?:\[[^\]]*\](?:\s*\+\s*\[[^\]]*\])*))",
        re.S,
    )
    for m in pat.finditer(body):
        vals.extend(re.findall(r'"([^"]+)"', m.group(1)))
    return vals


# Resolve a GN label string relative to `cur_pkg`, returning `(dep_pkg, dep_name)`.
def _plat_resolve_gn_label(raw_lbl, cur_pkg):
    lbl = (raw_lbl or "").split("(", 1)[0].strip()
    if not lbl:
        return None, None
    if lbl.startswith("//"):
        body = lbl[2:]
        if ":" in body:
            d_pkg, d_name = body.split(":", 1)
        else:
            d_pkg = body.strip("/")
            d_name = d_pkg.rsplit("/", 1)[-1]
        return d_pkg.strip("/"), d_name
    if lbl.startswith(":"):
        return cur_pkg, lbl[1:]
    if ":" in lbl:
        rel_dir, d_name = lbl.split(":", 1)
    else:
        rel_dir = lbl.strip("/")
        d_name = rel_dir.rsplit("/", 1)[-1]
    joined = (
        os.path.normpath(os.path.join(cur_pkg, rel_dir))
        if cur_pkg
        else os.path.normpath(rel_dir)
    )
    if joined == ".":
        joined = ""
    return joined.strip("/"), d_name


# Collect `#include` targets from a C/C++ file that are NOT guarded by a
# `__Fuchsia__` preprocessor conditional matching `cond`.
def _plat_unguarded_cc_includes(src_path, cond):
    try:
        with open(src_path, encoding="utf-8", errors="ignore") as f:
            text = f.read()
    except OSError:
        return [], []
    text = re.sub(r"/\*.*?\*/", " ", text, flags=re.S)
    quoted = []
    angled = []
    # Stack entries are `(is_platform_frame, guards_cond)`.
    stack = []
    for raw_ln in text.splitlines():
        ln = re.sub(r"//.*$", "", raw_ln).strip()
        if not ln.startswith("#"):
            continue
        m_if = re.match(r"#\s*(ifdef|ifndef|if)\b(.*)", ln)
        if m_if:
            kind, expr = m_if.group(1), m_if.group(2).strip()
            if cond == "is_fuchsia":
                if kind == "ifdef" and re.match(r"__Fuchsia__\b", expr):
                    stack.append((True, True))
                elif kind == "ifndef" and re.match(r"__Fuchsia__\b", expr):
                    stack.append((True, False))
                elif kind == "if" and "__Fuchsia__" in expr:
                    negated = bool(
                        re.search(
                            r"!\s*(?:defined\s*\(\s*__Fuchsia__\s*\)|__Fuchsia__\b)",
                            expr,
                        )
                    )
                    stack.append((True, not negated))
                else:
                    stack.append((False, False))
            else:
                if kind == "ifndef" and re.match(r"__Fuchsia__\b", expr):
                    stack.append((True, True))
                elif kind == "ifdef" and re.match(r"__Fuchsia__\b", expr):
                    stack.append((True, False))
                elif kind == "if" and "__Fuchsia__" in expr:
                    negated = bool(
                        re.search(
                            r"!\s*(?:defined\s*\(\s*__Fuchsia__\s*\)|__Fuchsia__\b)",
                            expr,
                        )
                    )
                    stack.append((True, negated))
                else:
                    stack.append((False, False))
            continue
        m_elif = re.match(r"#\s*elif\b(.*)", ln)
        if m_elif:
            if stack:
                expr = m_elif.group(1).strip()
                if "__Fuchsia__" in expr:
                    negated = bool(
                        re.search(
                            r"!\s*(?:defined\s*\(\s*__Fuchsia__\s*\)|__Fuchsia__\b)",
                            expr,
                        )
                    )
                    guards = (not negated) if cond == "is_fuchsia" else negated
                    stack[-1] = (True, guards)
                else:
                    stack[-1] = (False, False)
            continue
        if re.match(r"#\s*else\b", ln):
            if stack:
                is_plat, guards = stack[-1]
                stack[-1] = (is_plat, (not guards) if is_plat else False)
            continue
        if re.match(r"#\s*endif\b", ln):
            if stack:
                stack.pop()
            continue
        if any(g for _, g in stack):
            continue
        m_inc = re.match(r'#\s*include\s*(?:"([^"]+)"|<([^>]+)>)', ln)
        if m_inc:
            if m_inc.group(1):
                quoted.append(m_inc.group(1))
            elif m_inc.group(2):
                angled.append(m_inc.group(2))
    return quoted, angled


# Return whether a GN inner `if (...)` condition matches `cond` (including compound
# Fuchsia guards like `is_fuchsia && !is_kernel`).
def _plat_cond_matches(icond, cond):
    nc = _normalize_platform_cond(icond)
    if nc == cond:
        return True
    compact = re.sub(r"\s+", "", icond or "")
    if cond == "is_fuchsia":
        return "is_fuchsia" in compact and "!is_fuchsia" not in compact
    if cond == "is_host":
        return "is_host" in compact and "!is_host" not in compact
    return False


# Check whether a quoted repo-relative header `<dep_pkg>/<subpath>` is only exposed
# under `cond` in its owning package's base BUILD.gn (or BUILD.bazel for Case 1 deps).
def _plat_is_header_restricted(header_rel_path, cur_pkg, cond, pkg_cache):
    parts = (header_rel_path or "").strip("/").split("/")
    if len(parts) < 2:
        return False
    hdr_pkg = None
    hdr_subpath = None
    for idx in range(len(parts) - 1, 0, -1):
        cand_pkg = "/".join(parts[:idx])
        cand_dir = os.path.join(workdir, cand_pkg)
        if os.path.isfile(os.path.join(cand_dir, "BUILD.gn")) or os.path.isfile(
            os.path.join(cand_dir, "BUILD.bazel")
        ):
            hdr_pkg = cand_pkg
            hdr_subpath = "/".join(parts[idx:])
            break
    if not hdr_pkg or hdr_pkg == cur_pkg:
        return False
    subpaths = {hdr_subpath}
    if hdr_subpath.startswith("include/"):
        subpaths.add(hdr_subpath[len("include/") :])

    if hdr_pkg not in pkg_cache:
        dep_gn = git_show(change_base, f"{hdr_pkg}/BUILD.gn")
        if dep_gn is None:
            gn_disk = os.path.join(workdir, hdr_pkg, "BUILD.gn")
            if os.path.isfile(gn_disk):
                try:
                    with open(gn_disk, encoding="utf-8") as gf:
                        dep_gn = gf.read()
                except OSError:
                    dep_gn = None
        dep_bz = None
        if not dep_gn:
            bz_disk = os.path.join(workdir, hdr_pkg, "BUILD.bazel")
            if os.path.isfile(bz_disk):
                try:
                    with open(bz_disk, encoding="utf-8") as bf:
                        dep_bz = bf.read()
                except OSError:
                    dep_bz = None
        pkg_cache[hdr_pkg] = (
            dep_gn,
            targets(dep_gn) if dep_gn else {},
            parse_gn_target_conditions(dep_gn) if dep_gn else {},
            dep_bz,
        )

    dep_gn, dep_targets, dep_conds, dep_bz = pkg_cache[hdr_pkg]
    if dep_gn:
        dep_clean = _plat_strip_gn_comments(dep_gn)
        if cond == "is_fuchsia" and re.search(
            r"(?m)^\s*assert\(\s*(?:is_fuchsia|!\s*is_host)\b", dep_clean
        ):
            return True
        if cond == "is_host" and re.search(
            r"(?m)^\s*assert\(\s*(?:is_host|!\s*is_fuchsia)\b", dep_clean
        ):
            return True
        found_any = False
        found_uncond = False
        for dtname, (_, _, dtbody) in dep_targets.items():
            all_files = set(
                _plat_extract_gn_list_attr(
                    _plat_strip_gn_comments(dtbody),
                    ("public", "sources", "sdk_headers"),
                )
            )
            if not (all_files & subpaths):
                continue
            found_any = True
            dt_enc = _expand_platform_conds(
                dep_conds.get(dtname, {}).get("enclosing", [])
            )
            if cond in dt_enc:
                continue
            uncond_files = set(
                _plat_extract_gn_list_attr(
                    _plat_strip_gn_if_blocks(dtbody),
                    ("public", "sources", "sdk_headers"),
                )
            )
            if uncond_files & subpaths:
                found_uncond = True
                break
            matched_cond_inner = False
            non_cond_inner = False
            for (icond, _), ibody in (
                dep_conds.get(dtname, {}).get("inner_bodies", {}).items()
            ):
                ifiles = set(
                    _plat_extract_gn_list_attr(
                        ibody, ("public", "sources", "sdk_headers")
                    )
                )
                if not (ifiles & subpaths):
                    continue
                if _plat_cond_matches(icond, cond):
                    matched_cond_inner = True
                else:
                    non_cond_inner = True
            if not matched_cond_inner or non_cond_inner:
                found_uncond = True
                break
        return found_any and not found_uncond

    if dep_bz:
        try:
            dep_tree = ast.parse(dep_bz)
        except SyntaxError:
            return False
        top_vars = {}
        for stmt in dep_tree.body:
            if (
                isinstance(stmt, ast.Assign)
                and len(stmt.targets) == 1
                and isinstance(stmt.targets[0], ast.Name)
            ):
                top_vars[stmt.targets[0].id] = _collect_unconditional_bazel_labels(
                    stmt.value, top_vars
                )
        found_any = False
        found_uncond = False
        for stmt in dep_tree.body:
            if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
                continue
            call = stmt.value
            kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
            all_strs = set()
            for attr in ("hdrs", "srcs"):
                node = kws.get(attr)
                if node is not None:
                    for sub in ast.walk(node):
                        if isinstance(sub, ast.Constant) and isinstance(sub.value, str):
                            all_strs.add(sub.value)
            if not (all_strs & subpaths):
                continue
            found_any = True
            tcw = kws.get("target_compatible_with")
            if tcw is not None:
                tcw_seg = ast.get_source_segment(dep_bz, tcw) or ""
                if "select(" not in tcw_seg:
                    if cond == "is_fuchsia" and "@platforms//os:fuchsia" in tcw_seg:
                        continue
                    if cond == "is_host" and (
                        "HOST_OS_CONSTRAINTS" in tcw_seg
                        or "HOST_CONSTRAINTS" in tcw_seg
                    ):
                        continue
            uncond_lbls = set(
                _collect_unconditional_bazel_labels(kws.get("hdrs"), top_vars)
                + _collect_unconditional_bazel_labels(kws.get("srcs"), top_vars)
            )
            if uncond_lbls & subpaths:
                found_uncond = True
                break
            matched_sel = False
            other_sel = False
            for attr in ("hdrs", "srcs"):
                node = kws.get(attr)
                if node is None:
                    continue
                for sub in ast.walk(node):
                    if (
                        isinstance(sub, ast.Call)
                        and isinstance(sub.func, ast.Name)
                        and sub.func.id == "select"
                        and sub.args
                        and isinstance(sub.args[0], ast.Dict)
                    ):
                        for k_node, v_node in zip(sub.args[0].keys, sub.args[0].values):
                            v_strs = {
                                x.value
                                for x in ast.walk(v_node)
                                if isinstance(x, ast.Constant)
                                and isinstance(x.value, str)
                            }
                            if not (v_strs & subpaths):
                                continue
                            k_str = (
                                k_node.value
                                if isinstance(k_node, ast.Constant)
                                and isinstance(k_node.value, str)
                                else ""
                            )
                            if cond == "is_fuchsia" and (
                                "@platforms//os:fuchsia" in k_str
                                or "is_fuchsia" in k_str
                            ):
                                matched_sel = True
                            elif cond == "is_host" and (
                                "@platforms//os:linux" in k_str
                                or "@platforms//os:macos" in k_str
                                or "is_host" in k_str
                            ):
                                matched_sel = True
                            else:
                                other_sel = True
            if not matched_sel or other_sel:
                found_uncond = True
                break
        return found_any and not found_uncond
    return False


# Check from the base GN target definition (`before_gn`, unspoofable by edits to
# BUILD.bazel) whether `tname`'s unconditional deps or unconditional C/C++ sources
# already require `cond` (`is_fuchsia` or `is_host`), even if `tname` carried a
# stale inner `if (is_fuchsia)` / `if (is_host)` block at the change base.
def _base_gn_target_requires_platform(before_gn, cur_pkg, tname, cond):
    if not before_gn or cond not in ("is_fuchsia", "is_host"):
        return False
    base_targets = targets(before_gn)
    if tname not in base_targets:
        return False
    base_body = base_targets[tname][2]
    uncond_body = _plat_strip_gn_if_blocks(base_body)

    # 1. Unconditional base GN deps already restricted to `cond`.
    uncond_deps = _plat_extract_gn_list_attr(uncond_body, ("deps", "public_deps"))
    for raw_lbl in uncond_deps:
        d_pkg, d_name = _plat_resolve_gn_label(raw_lbl, cur_pkg)
        if not d_name or (d_pkg == cur_pkg and d_name == tname):
            continue
        if (d_pkg or "").startswith("third_party/rust_crates"):
            continue
        if _is_dep_restricted_to_platform(d_pkg, d_name, cond):
            return True

    # 2. Unconditional base GN C/C++ sources/headers unguardedly `#include` headers
    #    that only exist under `is_fuchsia` (or come solely from inner `if (is_fuchsia)`
    #    FIDL deps of this target).
    if cond == "is_fuchsia":
        uncond_srcs = _plat_extract_gn_list_attr(uncond_body, ("sources", "public"))
        uncond_fidl_libs = set()
        for raw_lbl in uncond_deps:
            fm = re.search(r"/fidl/([A-Za-z0-9._-]+)(?:[:/\"(]|$)", raw_lbl)
            if fm:
                uncond_fidl_libs.add(fm.group(1))
        base_conds = parse_gn_target_conditions(before_gn)
        cond_only_fidl_libs = set()
        for (icond, _), ibody in (
            base_conds.get(tname, {}).get("inner_bodies", {}).items()
        ):
            if _plat_cond_matches(icond, cond):
                for raw_lbl in _plat_extract_gn_list_attr(
                    ibody, ("deps", "public_deps")
                ):
                    fm = re.search(r"/fidl/([A-Za-z0-9._-]+)(?:[:/\"(]|$)", raw_lbl)
                    if fm and fm.group(1) not in uncond_fidl_libs:
                        cond_only_fidl_libs.add(fm.group(1))
        cc_exts = {".h", ".hh", ".hpp", ".hxx", ".c", ".cc", ".cpp", ".cxx"}
        pkg_cache = {}
        for rel_src in uncond_srcs:
            _, ext = os.path.splitext(rel_src)
            if ext not in cc_exts:
                continue
            full_src = (
                os.path.join(workdir, cur_pkg, rel_src)
                if cur_pkg
                else os.path.join(workdir, rel_src)
            )
            if not os.path.isfile(full_src):
                continue
            quoted_incs, angled_incs = _plat_unguarded_cc_includes(full_src, cond)
            for q_inc in quoted_incs:
                if _plat_is_header_restricted(q_inc, cur_pkg, cond, pkg_cache):
                    return True
            for a_inc in angled_incs:
                if (
                    a_inc in _FUCHSIA_ONLY_ZX_HEADERS
                    or a_inc == "zircon/syscalls.h"
                    or a_inc.startswith("zircon/syscalls/")
                ):
                    return True
                if a_inc.startswith("fidl/"):
                    fidl_parts = a_inc.split("/", 2)
                    if len(fidl_parts) >= 2 and fidl_parts[1] in cond_only_fidl_libs:
                        return True
    return False


BAZEL_PACKAGE_GN_TEMPLATES = {
    "bazel_fuchsia_package",
    "bazel_driver_package",
    "bazel_fuchsia_test_package",
}
DEFAULT_TOOLCHAIN_EQ_CONDS = {
    "current_toolchain==default_toolchain",
    "default_toolchain==current_toolchain",
    "current_toolchain==target_toolchain",
    "target_toolchain==current_toolchain",
}
DEFAULT_TOOLCHAIN_NE_CONDS = {
    "current_toolchain!=default_toolchain",
    "default_toolchain!=current_toolchain",
    "current_toolchain!=target_toolchain",
    "target_toolchain!=current_toolchain",
}
GN_IF_HEADER_RE = re.compile(
    r'\bif\s*\(((?:[^(){}"]|"(?:\\.|[^"\\])*"|\([^()"{}]*\))+)\)\s*\{'
)
GN_BRACE_OR_STR_RE = re.compile(r'"(?:\\.|[^"\\])*"|\{|\}')


# Scan from an opening `{` in comment-stripped GN source to its matching `}`,
# skipping string literals, and return `(body, close_brace_idx)` or `(None, -1)`.
def _extract_gn_brace_block(cleaned, open_brace_idx):
    depth = 1
    for m in GN_BRACE_OR_STR_RE.finditer(cleaned, open_brace_idx + 1):
        tok = m.group(0)
        if tok == "{":
            depth += 1
        elif tok == "}":
            depth -= 1
            if depth == 0:
                return cleaned[open_brace_idx + 1 : m.start()], m.start()
    return None, -1


# Extract `(matching_body, opposite_body)` for the `if (...) { ... } else { ... }` block
# whose `if` or `else` starts on `cond_line` (1-based) of `text`. `opposite_body` is None
# if no `else` branch exists.
def _extract_gn_if_else_branches(text, cond_line):
    if not text or cond_line <= 0:
        return None, None
    cleaned = "\n".join(
        re.sub(r'("(?:\\.|[^"\\])*")|#.*$', lambda m: m.group(1) or "", ln)
        for ln in text.splitlines()
    )
    for m in GN_IF_HEADER_RE.finditer(cleaned):
        if_line = cleaned.count("\n", 0, m.start()) + 1
        then_body, close_idx = _extract_gn_brace_block(cleaned, m.end() - 1)
        if then_body is None:
            continue
        else_m = re.match(r"\s*else\s*\{", cleaned[close_idx + 1 :])
        if not else_m:
            if if_line == cond_line:
                return then_body, None
            continue
        else_pos = cleaned.find("else", close_idx + 1)
        else_line = cleaned.count("\n", 0, else_pos) + 1 if else_pos >= 0 else -1
        else_open_idx = close_idx + 1 + else_m.end() - 1
        else_body, _ = _extract_gn_brace_block(cleaned, else_open_idx)
        if if_line == cond_line:
            return then_body, else_body
        if else_line == cond_line:
            return else_body, then_body
    return None, None


# Check whether a newly added enclosing `if (current_toolchain == default_toolchain)`
# (or `target_toolchain` / negated `!=`) guard wraps a `bazel_fuchsia_package`,
# `bazel_driver_package`, or `bazel_fuchsia_test_package` target paired with an
# unconditional `group("<tname>")` fallback in the opposite branch. Unlike
# `fuchsia_package()` and `fuchsia_driver_package()`, which internally gate on
# `target_toolchain`/`default_toolchain` and emit an empty fallback `group(target_name)`
# outside it, `bazel_action()` emits no target at all outside `default_toolchain`; gating
# the Bazel package bridge with a fallback `group` preserves change-base availability
# across non-default variant toolchains.
def is_bazel_package_default_toolchain_guard(
    tname, new_info, cond, cond_line, above_after
):
    if (cond, cond_line) not in new_info.get("enclosing", []):
        return False
    norm = _strip_outer_parens(re.sub(r"\s+", "", cond or ""))
    if norm in DEFAULT_TOOLCHAIN_EQ_CONDS:
        pkg_is_then = True
    elif norm in DEFAULT_TOOLCHAIN_NE_CONDS:
        pkg_is_then = False
    else:
        return False
    then_body, else_body = _extract_gn_if_else_branches(above_after, cond_line)
    if then_body is None or else_body is None:
        return False
    pkg_branch = then_body if pkg_is_then else else_body
    fallback_branch = else_body if pkg_is_then else then_body
    pkg_info = parse_gn_target_conditions(pkg_branch).get(tname)
    fallback_info = parse_gn_target_conditions(fallback_branch).get(tname)
    if not pkg_info or not fallback_info:
        return False
    if pkg_info.get("tmpl") not in BAZEL_PACKAGE_GN_TEMPLATES:
        return False
    if fallback_info.get("tmpl") != "group":
        return False
    if fallback_info.get("enclosing"):
        return False
    return True


def _format_unrequested_gn_condition_remediation(
    cond, cond_line, gn_rel, joined, target_descs
):
    remediation = (
        f"Remove the newly added `if ({cond})` wrapper on line {cond_line} "
        f"of {gn_rel} so {joined} keeps its original unconditional "
        "definition from the change base."
    )
    has_bazel_pkg = any(
        d.startswith(f"`{tmpl}(")
        for d in target_descs
        for tmpl in BAZEL_PACKAGE_GN_TEMPLATES
    )
    if has_bazel_pkg:
        remediation += (
            " If an unmigrated GN caller expands this package in a non-default "
            "toolchain (e.g. `$host_toolchain` or a variant toolchain, where "
            "`bazel_action()` defines no target), guard it with "
            "`if (current_toolchain == default_toolchain)` and an unconditional "
            '`else` branch defining an empty `group("<name>")` (matching '
            "`fuchsia_package()` no-op behavior, with a "
            "`# Intentionally empty: ...` comment)."
        )
    return remediation


# Check that retained hand-written GN targets above BAZEL2GN SENTINEL and bazel2gn-synced
# library/binary targets below BAZEL2GN SENTINEL do not silently gain new `if (...)`
# platform/toolchain constraints that were absent at $PLANTER_CHANGE_BASE.
def check_unrequested_gn_conditions(gn_rel, pkg, before, after, before_bz=None):
    if not before or not after:
        return []
    parts = after.split("## BAZEL2GN SENTINEL", 1)
    above_after = parts[0]
    old_cond_map = parse_gn_target_conditions(before)
    new_cond_map = parse_gn_target_conditions(above_after)
    grouped = {}
    for tname, new_info in sorted(new_cond_map.items()):
        old_info = old_cond_map.get(tname)
        if not old_info:
            continue
        for new_tmpl, t_info in (
            new_info["by_tmpl"].items()
            if new_info.get("by_tmpl")
            else [(new_info["tmpl"], new_info)]
        ):
            old_conds = _old_target_conds(old_info, new_tmpl)
            for cond, cond_line in t_info["enclosing"] + t_info["inner"]:
                if cond in old_conds or _normalize_platform_cond(cond) in old_conds:
                    continue
                if is_bazel_test_suite_inner_guard(
                    pkg, new_info, cond, cond_line, above_after
                ):
                    continue
                if is_bazel_package_default_toolchain_guard(
                    tname, new_info, cond, cond_line, above_after
                ):
                    continue
                grouped.setdefault((cond, cond_line), []).append(
                    f'`{new_tmpl}("{tname}")`'
                )
    out_findings = []
    for (cond, cond_line), target_descs in sorted(
        grouped.items(), key=lambda x: x[0][1]
    ):
        joined = ", ".join(target_descs)
        _emit(
            out_findings,
            "unrequested_gn_condition",
            "error",
            gn_rel,
            cond_line,
            (
                f"Retained GN target(s) {joined} in //{pkg} are newly gated by "
                f"`if ({cond})` on line {cond_line} of {gn_rel}, which was not "
                "present at the change base. Adding unrequested platform or "
                "toolchain conditions to retained GN targets or `group(\"tests\")` "
                "alters GN target availability across toolchains."
            ),
            _format_unrequested_gn_condition_remediation(
                cond, cond_line, gn_rel, joined, target_descs
            ),
        )

    # Also check synced library/binary targets below BAZEL2GN SENTINEL for newly added
    # enclosing `if (is_fuchsia)` / `if (is_host)` platform restrictions on multi-platform
    # targets, and reject redundant `TODO: Verify whether ... should use target_compatible_with`
    # comments when `if (is_fuchsia)` / `if (is_host)` wrapping is expected.
    if len(parts) > 1:
        bz_rel = f"{pkg}/BUILD.bazel" if pkg else "BUILD.bazel"
        bz_txt = ""
        try:
            with open(os.path.join(workdir, bz_rel), encoding="utf-8") as bf:
                bz_txt = bf.read()
        except OSError:
            pass
        # Skip below-sentinel parity checks when neither BUILD.gn nor BUILD.bazel
        # changed relative to the change base (e.g. an unmodified already-migrated
        # package in a multi-directory task).
        if before == after and before_bz is not None and before_bz == bz_txt:
            return out_findings
        # Targets already below BAZEL2GN SENTINEL at the change base had their
        # enclosing `if (is_fuchsia)` / `if (is_host)` generated from
        # `target_compatible_with` by an earlier migration, not from original
        # hand-written GN.
        before_parts = before.split("## BAZEL2GN SENTINEL", 1)
        before_below_targets = set()
        if len(before_parts) > 1:
            before_below = (
                before_parts[1].split("\n", 1)[1] if "\n" in before_parts[1] else ""
            )
            before_below_targets = set(parse_gn_target_conditions(before_below).keys())
        full_cond_map = parse_gn_target_conditions(after)
        head_sha = (git(["rev-parse", "HEAD"]) or "").strip()
        base_sha = (git(["rev-parse", "--verify", f"{change_base}^{{commit}}"]) or "").strip()
        pair_specs = to_repo_pathspecs([bz_rel, gn_rel])
        head_touched = (
            set(
                git_ws_lines(
                    ["diff", "--name-only", "HEAD~1", "HEAD", "--"] + pair_specs
                )
            )
            if pair_specs
            else set()
        )
        bz_specs = to_repo_pathspecs([bz_rel])
        bz_untracked = bool(
            git_ws_lines(
                ["ls-files", "--others", "--exclude-standard", "--"] + bz_specs
            )
            if bz_specs
            else []
        )
        has_task_commit = bool(
            head_sha
            and base_sha
            and head_sha != base_sha
            and head_touched
            and not bz_untracked
        )
        commit_body = (
            (git(["log", "-1", "--format=%b", "HEAD"]) or "") if has_task_commit else ""
        )
        note_re = re.compile(
            r"#\s*(?:TODO|Note|Needs reviewer attention)\b[^\n]*(?:target_compatible_with|Fuchsia-only|host-only|platform)",
            re.I,
        )
        false_not_gated_note_re = re.compile(
            r"#\s*(?:TODO|Note|Needs reviewer attention)\b[^\n]*(?:"
            r"Verify\s+whether\b[^\n]*target_compatible_with"
            r"|target_compatible_with[^\n]*(?:\bnot\s+(?:gated|wrapped|guarded)\b|\b(?:unguarded|no\s+explicit)\b)"
            r")",
            re.I,
        )

        # Locate the target call line and check for explanatory or false-unguarded comments.
        def _bz_target_line_and_note(text, target_name):
            if not text:
                return 0, 0, False, False
            m_nm = re.search(r'(?m)^\s*name\s*=\s*"' + re.escape(target_name) + r'"', text)
            if not m_nm:
                return 0, 0, False, False
            call_start = text.rfind("\n(", 0, m_nm.start())
            for cm in re.finditer(r"(?m)^[A-Za-z_]\w*\s*\(", text[: m_nm.start()]):
                call_start = cm.start()
            if call_start < 0:
                call_start = m_nm.start()
            call_end = text.find("\n)", m_nm.end())
            call_end = len(text) if call_end < 0 else call_end + 2
            block = text[call_start:call_end]
            tcw_m = re.search(r"(?m)^\s*target_compatible_with\s*=", block)
            line_no = (
                text.count("\n", 0, call_start + tcw_m.start()) + 1
                if tcw_m
                else text.count("\n", 0, call_start) + 1
            )
            prefix_lines = text[:call_start].splitlines()
            above_comments = []
            for idx in range(len(prefix_lines) - 1, -1, -1):
                s = prefix_lines[idx].strip()
                if s.startswith("#"):
                    above_comments.append((idx + 1, s))
                elif s == "":
                    if above_comments:
                        break
                else:
                    break
            ordered_above = list(reversed(above_comments))
            unwrapped_above = (
                "# " + " ".join(s.lstrip("#").strip() for _, s in ordered_above)
                if ordered_above
                else ""
            )
            above_ctx = "\n".join(s for _, s in ordered_above) + "\n" + unwrapped_above
            comment_ctx = above_ctx + "\n" + block
            note_ln = line_no
            if ordered_above and false_not_gated_note_re.search(above_ctx):
                note_ln = next(
                    (
                        ln
                        for ln, s in ordered_above
                        if re.search(
                            r"(?:TODO|Note|Needs reviewer attention|target_compatible_with)",
                            s,
                            re.I,
                        )
                    ),
                    ordered_above[0][0],
                )
            return (
                line_no,
                note_ln,
                bool(note_re.search(comment_ctx)),
                bool(false_not_gated_note_re.search(comment_ctx)),
            )

        for tname, new_info in sorted(full_cond_map.items()):
            if tname in new_cond_map:
                continue
            if new_info["tmpl"] in ("rustc_test", "test", "go_test", "host_test"):
                continue
            old_info = old_cond_map.get(tname)
            if not old_info:
                continue
            old_enc = _expand_platform_conds(old_info["enclosing"])
            old_direct_if_enc = _expand_platform_conds(
                old_info.get("direct_if_enclosing", [])
            )
            old_inner = [c for c, _ in old_info["inner"]]
            had_multiplatform_inner = any(
                "is_fuchsia" in c or "is_host" in c for c in old_inner
            )
            bz_line, bz_note_line, has_bz_note, has_false_not_gated_note = (
                _bz_target_line_and_note(bz_txt, tname)
            )
            had_base_false_not_gated_note = (
                bool(before_bz) and _bz_target_line_and_note(before_bz, tname)[3]
            )
            rep_ln = bz_line or 1
            has_msg_note = (not has_task_commit) or bool(
                re.search(
                    r"\b(?:target_compatible_with|Fuchsia-only|host-only)\b",
                    commit_body,
                    re.I,
                )
            )
            for cond, cond_line in new_info["enclosing"]:
                if cond not in ("is_fuchsia", "is_host"):
                    continue
                # Targets already restricted to `cond` in BUILD.gn via `if (...)`,
                # equivalent toolchain/OS guards, or `assert(is_host)`/`assert(is_fuchsia)`
                # preserve 1:1 platform parity without needing extra `# Note:` or `# TODO:`
                # boilerplate claiming the target was unguarded in GN.
                if cond in old_enc:
                    if (
                        has_false_not_gated_note
                        and not had_base_false_not_gated_note
                        and tname not in before_below_targets
                    ):
                        guard_desc = (
                            "an enclosing `if (...)` platform guard"
                            if cond in old_direct_if_enc
                            else f"`assert({cond})` (or an equivalent platform guard)"
                        )
                        _emit(
                            out_findings,
                            "redundant_target_compatible_with_todo",
                            "error",
                            bz_rel,
                            bz_note_line or rep_ln,
                            (
                                f"Target `{tname}` in `{bz_rel}` has a comment/TODO claiming "
                                f"`{tname}` was not gated by `if ({cond})` in GN, but "
                                f"`{gn_rel}` at the change base already restricted `{tname}` "
                                f"to `{cond}` via {guard_desc}."
                            ),
                            (
                                f"Remove the `# Note:` / `# TODO:` comment questioning "
                                f"`target_compatible_with` on `{tname}` in `{bz_rel}` "
                                "while keeping `target_compatible_with` synced "
                                "(do not add `# @bazel2gn:skip`)."
                            ),
                        )
                        break
                    continue
                # Python is not supported on Fuchsia, so `py_library` and `py_binary`
                # always require `target_compatible_with = HOST_OS_CONSTRAINTS` (generating
                # `if (is_host)` in `BUILD.gn`) even when `python_library` or
                # `python_binary` was not wrapped in `if (is_host)` at the change base.
                if cond == "is_host" and new_info["tmpl"].startswith("python_"):
                    if has_false_not_gated_note and not had_base_false_not_gated_note:
                        _emit(
                            out_findings,
                            "redundant_target_compatible_with_todo",
                            "error",
                            bz_rel,
                            bz_note_line or rep_ln,
                            (
                                f"Python target `{tname}` in `{bz_rel}` has a redundant "
                                "comment/TODO questioning `target_compatible_with`. Python is "
                                "not supported on Fuchsia, so `py_library` and `py_binary` "
                                "targets always require `target_compatible_with = "
                                "HOST_OS_CONSTRAINTS` even when not wrapped in `if (is_host)` "
                                f"in `{gn_rel}`."
                            ),
                            (
                                f"Remove the `# Note:` / `# TODO:` comment questioning "
                                f"`target_compatible_with` on `{tname}` in `{bz_rel}` "
                                "while keeping `target_compatible_with = "
                                "HOST_OS_CONSTRAINTS` synced (do not add `# @bazel2gn:skip`)."
                            ),
                        )
                        break
                    continue
                if had_multiplatform_inner:
                    if not _base_gn_target_requires_platform(
                        before, pkg, tname, cond
                    ):
                        _emit(
                            out_findings,
                            "unrequested_gn_condition",
                            "error",
                            bz_rel,
                            rep_ln,
                            (
                                f"Target `{tname}` in `{bz_rel}` adds `target_compatible_with` "
                                f"(generating `if ({cond})` in `{gn_rel}`), narrowing `{tname}` "
                                "to a single platform even though the base GN target supported "
                                "multiple platforms via conditional dependencies "
                                f"(`if ({old_inner[0]})`)."
                            ),
                            (
                                f"Remove `target_compatible_with` from `{tname}` in `{bz_rel}`, "
                                'use `select({"@platforms//os:fuchsia": [...], '
                                '"//conditions:default": []})` on platform-specific '
                                "`deps`/`srcs`, and re-run `fx bazel2gn`."
                            ),
                        )
                        continue
                    if has_false_not_gated_note and not had_base_false_not_gated_note:
                        _emit(
                            out_findings,
                            "redundant_target_compatible_with_todo",
                            "error",
                            bz_rel,
                            bz_note_line or rep_ln,
                            (
                                f"Target `{tname}` in `{bz_rel}` has a redundant `# TODO` "
                                f"questioning `target_compatible_with`, even though `{tname}`'s "
                                f"unconditional base deps/sources require `{cond}`."
                            ),
                            (
                                f"Remove the `# Note:` / `# TODO:` comment questioning "
                                f"`target_compatible_with` on `{tname}` in `{bz_rel}` "
                                "while keeping `target_compatible_with` synced "
                                "(do not add `# @bazel2gn:skip`)."
                            ),
                        )
                        break
                    continue
                has_explicit_doc = has_bz_note or (has_task_commit and has_msg_note)
                if _target_has_platform_restricted_dep(
                    bz_txt, pkg, tname, cond
                ) or _base_gn_target_requires_platform(before, pkg, tname, cond):
                    if has_false_not_gated_note and not had_base_false_not_gated_note:
                        _emit(
                            out_findings,
                            "redundant_target_compatible_with_todo",
                            "error",
                            bz_rel,
                            bz_note_line or rep_ln,
                            (
                                f"Target `{tname}` in `{bz_rel}` has a redundant `# TODO` "
                                f"questioning `target_compatible_with`, even though `{tname}` "
                                f"depends unconditionally on `{cond}`-restricted targets and "
                                "therefore requires `target_compatible_with`."
                            ),
                            (
                                f"Remove the `# Note:` / `# TODO:` comment questioning "
                                f"`target_compatible_with` on `{tname}` in `{bz_rel}` "
                                "while keeping `target_compatible_with` synced "
                                "(do not add `# @bazel2gn:skip`)."
                            ),
                        )
                        break
                    continue
                if not has_explicit_doc:
                    _emit(
                        out_findings,
                        "unrequested_gn_condition",
                        "error",
                        bz_rel,
                        rep_ln,
                        (
                            f"Target `{tname}` in `{bz_rel}` adds `target_compatible_with` "
                            f"(generating `if ({cond})` in `{gn_rel}`), narrowing `{tname}` to "
                            f"`{cond}` when `{gn_rel}` at the change base did not wrap `{tname}` "
                            f"in `if ({cond})`."
                        ),
                        (
                            f"If `{tname}` itself can build on both host and Fuchsia (and only "
                            "its unit tests were platform-specific in GN), remove "
                            f"`target_compatible_with` from `{tname}` in `{bz_rel}` (keeping "
                            "`target_compatible_with` only on the platform-specific test "
                            f"target) and re-run `fx bazel2gn`. If `{tname}` genuinely cannot "
                            "compile on other platforms, add `# Note: Verify whether "
                            f"{tname} should use target_compatible_with (was not gated by "
                            f"if ({cond}) in GN).` (or `# TODO(https://fxbug.dev/<id>): ...` "
                            f"with a tracking bug) directly above `{tname}` in `{bz_rel}`, "
                            f"re-run `fx bazel2gn -d {pkg}`, and note the added "
                            "`target_compatible_with` restriction in the commit message body."
                        ),
                    )
    return out_findings


def gn_only_attrs(body, text=None):
    """GN-only attribute values of a target body. With the BUILD.gn `text`, also the values the
    body pulls in through `forward_variables_from(<scope>, ...)` of a scope literal in `text`."""
    body_code = re.sub(r"#[^\n]*", "", body)
    found = {}
    for attr, pat in LIST_ATTRS.items():
        vals = set()
        for m in re.finditer(r"(?<![\w.])" + pat + r"\s*\[([^\]]*)\]", body_code):
            vals |= set(re.findall(r'"([^"]+)"', m.group(1)))
        if attr == "assert_no_deps":
            # Only toolchain-qualified entries: the unqualified ones map to `assert_no_deps=` tags.
            vals = {v for v in vals if "($" in v}
        if vals:
            found[attr] = vals
    for attr, pat in SCALAR_ATTRS.items():
        m = re.search(r"(?<![\w.])" + pat + r"\s*(\w+)", body_code)
        if m:
            found[attr] = {m.group(1)}
    if text:
        scopes = gn_scope_literals(text)
        for fm in re.finditer(
            r"(?<![\w.])forward_variables_from\(\s*([A-Za-z_]\w*)\s*,\s*(\"\*\"|\[[^\]]*\])\s*(?:,\s*(\[[^\]]*\]))?\s*\)",
            body_code,
        ):
            scope_body = scopes.get(fm.group(1))
            if scope_body is None:
                continue
            wanted = None if fm.group(2) == '"*"' else set(re.findall(r'"([^"]+)"', fm.group(2)))
            excluded = set(re.findall(r'"([^"]+)"', fm.group(3) or ""))
            for attr, vals in gn_only_attrs(scope_body).items():
                gn_var = ATTR_GN_VARS[attr]
                if gn_var in excluded or (wanted is not None and gn_var not in wanted):
                    continue
                found.setdefault(attr, set()).update(vals)
    return found


_scope_cache = {}


def gn_scope_literals(text):
    """Bodies of top-level `name = { ... }` scope literals in a BUILD.gn."""
    key = hash(text)
    if key in _scope_cache:
        return _scope_cache[key]
    scopes = {}
    for m in re.finditer(r"(?m)^([A-Za-z_]\w*)\s*=\s*\{", text):
        depth, i = 1, m.end()
        while i < len(text) and depth:
            depth += {"{": 1, "}": -1}.get(text[i], 0)
            i += 1
        scopes[m.group(1)] = text[m.end():i - 1]
    _scope_cache[key] = scopes
    return scopes


def eval_starlark(node, top_vars):
    if node is None:
        return []
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return [node.value]
    if isinstance(node, ast.Name):
        return list(top_vars.get(node.id, [node.id]))
    if isinstance(node, (ast.List, ast.Tuple)):
        out = []
        for elem in node.elts:
            out.extend(eval_starlark(elem, top_vars))
        return out
    if isinstance(node, ast.BinOp):
        return eval_starlark(node.left, top_vars) + eval_starlark(node.right, top_vars)
    if isinstance(node, ast.IfExp):
        return eval_starlark(node.body, top_vars) + eval_starlark(node.orelse, top_vars)
    if isinstance(node, ast.Call):
        out = []
        for arg in node.args:
            out.extend(eval_starlark(arg, top_vars))
        return out
    if isinstance(node, ast.Dict):
        out = []
        for val in node.values:
            out.extend(eval_starlark(val, top_vars))
        return out
    return []


_GN_STR_LIT_RE_SRC = r'"(?:\\.|[^"\\])*"'
_GN_STR_CAPTURE_RE = re.compile(r'"((?:\\.|[^"\\])*)"')
_GN_REBASE_CALL_RE = re.compile(r"rebase_path\s*\(")
_GN_IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_.]*")
_GN_DYNAMIC_CONCAT_RE = re.compile(
    rf"(?:{_GN_STR_LIT_RE_SRC}\s*\+\s*)*\x00(?:\s*\+\s*(?:{_GN_STR_LIT_RE_SRC}|\x00))*|({_GN_STR_LIT_RE_SRC})"
)
_GN_INTERP_RE = re.compile(r"(?<!\\)(?:\\\\)*\$(?:\{[^}]+\}|[A-Za-z_]\w*)")
_GN_UNESCAPE_RE = re.compile(r'\\([\\"$])')


def _gn_string_end(text, start):
    """Return index just past the closing quote of a GN string at `start`."""
    i = start + 1
    n = len(text)
    while i < n:
        if text[i] == "\\":
            i += 2
            continue
        if text[i] == '"':
            return i + 1
        i += 1
    return n


def _gn_delim_delta(text):
    delta = 0
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == '"':
            i = _gn_string_end(text, i)
            continue
        if ch in "[(":
            delta += 1
        elif ch in "])":
            delta -= 1
        i += 1
    return delta


def _strip_gn_dynamic_exprs(rhs, top_list_vars=None):
    """Strip dynamic GN path/interpolation expressions and `+`-joined affixes.

    Replaces `rebase_path(...)` calls, quoted strings containing unescaped GN
    `${...}` / `$var` interpolations, and unquoted identifiers absent from
    `top_list_vars` (such as variables whose values were stripped) with a NUL
    sentinel, then removes any string literals directly `+`-concatenated to a
    sentinel so fragments like `"--input="` do not leak as standalone args.
    """
    out = []
    i = 0
    n = len(rhs)
    has_sentinel = False
    while i < n:
        ch = rhs[i]
        if ch == '"':
            end = _gn_string_end(rhs, i)
            lit = rhs[i:end]
            inner = lit[1:-1] if len(lit) >= 2 and lit.endswith('"') else lit[1:]
            if _GN_INTERP_RE.search(inner):
                out.append(" \x00 ")
                has_sentinel = True
            else:
                out.append(lit)
            i = end
            continue
        if ch.isalpha() or ch == "_":
            if ch == "r":
                m_rebase = _GN_REBASE_CALL_RE.match(rhs, i)
                if m_rebase:
                    depth = 1
                    i = m_rebase.end()
                    while i < n and depth > 0:
                        c = rhs[i]
                        if c == '"':
                            i = _gn_string_end(rhs, i)
                            continue
                        if c == "(":
                            depth += 1
                        elif c == ")":
                            depth -= 1
                        i += 1
                    out.append(" \x00 ")
                    has_sentinel = True
                    continue
            m_ident = _GN_IDENT_RE.match(rhs, i)
            ident = m_ident.group(0)
            i = m_ident.end()
            if top_list_vars and ident in top_list_vars:
                out.append(ident)
            else:
                out.append(" \x00 ")
                has_sentinel = True
            continue
        out.append(ch)
        i += 1
    cleaned = "".join(out)
    if has_sentinel:
        cleaned = _GN_DYNAMIC_CONCAT_RE.sub(
            lambda m: m.group(1) if m.group(1) is not None else " ",
            cleaned,
        )
    return cleaned


def parse_gn_top_attrs(body, top_list_vars=None):
    attrs = {}
    lines = body.splitlines()
    i = 0
    assign_re = re.compile(r"^([A-Za-z_]\w*)\s*(\+?=|-=)\s*(.*)$")
    while i < len(lines):
        code = re.sub(r"#.*$", "", lines[i]).strip()
        if not code or code == "}":
            i += 1
            continue
        m = assign_re.match(code)
        if not m or (m.group(2) == "=" and m.group(3).lstrip().startswith("=")):
            i += 1
            continue
        attr_name, op, rhs = m.group(1), m.group(2), m.group(3).strip()
        balance = _gn_delim_delta(rhs)
        while (balance > 0 or rhs.rstrip().endswith("+")) and i + 1 < len(lines):
            i += 1
            nxt = re.sub(r"#.*$", "", lines[i]).strip()
            rhs += " " + nxt
            balance += _gn_delim_delta(nxt)
        # Ignore `rebase_path(...)` calls, GN `${...}` / `$var` interpolations,
        # and unresolved identifiers (plus directly `+`-concatenated string
        # affixes such as `"--flag=" + rebase_path(...)` or `"--out=" +
        # "${target_gen_dir}/out"`) so dynamic GN paths (e.g. legacy `host_test`
        # wrapper scripts) are not treated as static literal values.
        clean_rhs = _strip_gn_dynamic_exprs(rhs, top_list_vars)
        vals = []
        if top_list_vars:
            unquoted_rhs = re.sub(_GN_STR_LIT_RE_SRC, " ", clean_rhs)
            for ident in _GN_IDENT_RE.findall(unquoted_rhs):
                if ident in top_list_vars:
                    vals.extend(top_list_vars[ident])
        for raw_v in _GN_STR_CAPTURE_RE.findall(clean_rhs):
            if raw_v:
                vals.append(_GN_UNESCAPE_RE.sub(r"\1", raw_v))
        # Preserve unquoted GN config variable references such as `_concurrent_jobs.configs`.
        if not vals and attr_name == "configs":
            tok = rhs.strip()
            if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_.]*", tok):
                vals = [tok]
        if op == "+=":
            cur_vals = attrs.setdefault(attr_name, [])
            cur_vals.extend(v for v in vals if v not in cur_vals)
        elif op == "=":
            if vals:
                cur_vals = attrs.setdefault(attr_name, [])
                cur_vals.extend(v for v in vals if v not in cur_vals)
            else:
                attrs.setdefault(attr_name, [])
        i += 1
    return attrs


# Parse top-level GN list variables (outside target blocks) so target attributes
# referencing shared lists like `deps = lib_deps + [...]` expand cleanly.
def parse_gn_top_list_vars(text):
    if not text:
        return {}
    spans = []
    for m in GN_TARGET.finditer(text):
        if m.group(1) in NOT_TARGETS and m.group(1) != "template":
            continue
        depth, i = 1, m.end()
        while i < len(text) and depth:
            depth += {"{": 1, "}": -1}.get(text[i], 0)
            i += 1
        spans.append((m.start(), i))
    if spans:
        chunks = []
        last = 0
        for s, e in spans:
            if s > last:
                chunks.append(text[last:s])
            last = max(last, e)
        if last < len(text):
            chunks.append(text[last:])
        outer_text = "\n".join(chunks)
    else:
        outer_text = text
    raw_vars = parse_gn_top_attrs(outer_text)
    return {k: v for k, v in raw_vars.items() if v}


# Check whether a Starlark AST node is the boolean literal `value` (True/False).
def _is_starlark_bool(node, value):
    if isinstance(node, ast.Constant):
        return node.value is value
    return isinstance(node, ast.Name) and node.id in (str(value), str(value).lower())


# Check whether a BUILD.bazel `package(default_testonly = True)` call is present.
def bazel_has_default_testonly(bazel_tree):
    if bazel_tree is None:
        return False
    for stmt in bazel_tree.body:
        if isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call):
            call = stmt.value
            if isinstance(call.func, ast.Name) and call.func.id == "package":
                for kw in call.keywords:
                    if kw.arg == "default_testonly":
                        return _is_starlark_bool(kw.value, True)
    return False


# Check whether a Bazel target is testonly, explicitly or via package default_testonly.
def _bazel_target_has_testonly(bt_kws, pkg_default_testonly=False):
    to_node = bt_kws.get("testonly")
    if to_node is None:
        return pkg_default_testonly
    if _is_starlark_bool(to_node, True):
        return True
    return pkg_default_testonly and not _is_starlark_bool(to_node, False)


# GN bridge templates whose `testonly = true` attribute wraps cross-graph Bazel/GN
# inputs or actions rather than a direct same-package Bazel target equivalent.
GN_BAZEL_BRIDGE_TEMPLATES = (
    "bazel_action",
    "bazel_build_action",
    "bazel_build_group",
    "bazel_input_directory",
    "bazel_input_file",
    "export_fuchsia_package_to_bazel",
    "icu_aib_bazel_inputs",
)


# Verify that GN `testonly = true` on a newly migrated target is preserved on its Bazel target.
def check_testonly_dropped_from_gn(
    pkg,
    gn_rel,
    bazel_rel,
    body,
    bt_name,
    bt_rule,
    bt_line,
    bt_kws,
    pkg_default_testonly=False,
    cur=None,
    before_bt=None,
    before_pkg_default_testonly=False,
    tmpl="",
):
    if (
        tmpl in GN_BAZEL_BRIDGE_TEMPLATES
        or bt_rule in BAZEL_TEST_RULES
        or bt_rule
        in (
            "assembly_input_bundle",
            "cc_test_executable",
            "fuchsia_test_component",
            "fuchsia_unittest_component",
            "fuchsia_unittest_package",
            "fuchsia_test_package",
            "fx_bootfs_files_package",
            "fuchsia_prebuilt_package",
            "host_shac_test",
            "icu_assembly_input_bundle",
            "platform_artifacts",
            "prebuilt_package",
            "test_suite",
        )
    ):
        return None
    body_code = re.sub(r"#[^\n]*", "", body)
    if not re.search(r"(?<![\w.])testonly\s*=\s*true\b", body_code):
        return None
    if _bazel_target_has_testonly(bt_kws, pkg_default_testonly):
        return None
    # Skip pre-existing BUILD.bazel targets that already had no `testonly = True` at the
    # change base (or whose retained BUILD.gn definition still carries `testonly = true`).
    if before_bt is not None and not _bazel_target_has_testonly(
        before_bt[-1], before_pkg_default_testonly
    ):
        return None
    if cur is not None:
        cur_code = re.sub(r"#[^\n]*", "", cur[2])
        if re.search(r"(?<![\w.])testonly\s*=\s*true\b", cur_code) and (
            before_bt is not None
            or bool(_find_non_testonly_bazel_rdeps(pkg, {bt_name}).get(bt_name))
        ):
            return None
    return {
        "source": "gn_attr_parity",
        "category": "attribute_alignment",
        "severity": "error",
        "file": bazel_rel,
        "line": bt_line,
        "message": (
            f'Target "{bt_name}" (Target Attributes): '
            "testonly in GN not carried over to Bazel"
        ),
        "remediation": (
            f'Restore `testonly = True` on `{bt_rule}(name = "{bt_name}")` in '
            f"'{bazel_rel}' and re-run `fx bazel2gn -d {pkg}` so `{gn_rel}` "
            "preserves `testonly = true` from the change base. If `testonly` was "
            "dropped for an `fx_package` assembly cutover that cannot proceed, "
            "keep the `fuchsia_package` in `BUILD.gn` bridged via "
            "`//bundles/assembly/bazel_inputs/...`, keep "
            f"`testonly = True` on `{bt_name}`, and set `disputed_findings: []`."
        ),
    }


NON_TESTONLY_EXEMPT_BAZEL_RULES = (
    "assembly_input_bundle",
    "cc_test_executable",
    "fuchsia_prebuilt_package",
    "fuchsia_test_component",
    "fuchsia_unittest_component",
    "fuchsia_unittest_package",
    "fuchsia_test_package",
    "fx_bootfs_files_package",
    "host_shac_test",
    "icu_assembly_input_bundle",
    "platform_artifacts",
    "prebuilt_package",
    "test_suite",
)
INHERENTLY_TESTONLY_RULE_SUFFIXES = (
    "_test",
    "_tests",
    "_test_binary",
    "_test_package",
    "_test_component",
    "_unittest_component",
    "_unittest_package",
)
NON_DEP_BAZEL_KWARGS = {
    "applicable_licenses",
    "binary_name",
    "component_name",
    "crate_name",
    "name",
    "package_name",
    "visibility",
}
_non_testonly_rdeps_cache = {}


# Find non-testonly BUILD.bazel targets across the checkout that depend on `//{pkg}:<name>`.
def _find_non_testonly_bazel_rdeps(pkg, cand_names):
    if not pkg or not cand_names or rdeps_lib is None:
        return {}
    cache_key = (pkg, tuple(sorted(cand_names)))
    if cache_key in _non_testonly_rdeps_cache:
        return _non_testonly_rdeps_cache[cache_key]
    hits = {}
    pkg_base = os.path.basename(pkg)
    self_bz = os.path.abspath(os.path.join(workdir, pkg, "BUILD.bazel"))
    ref_files = rdeps_lib.grep_checkout_files(
        workdir, ["-e", f"//{pkg}"], ["BUILD.bazel", "*/BUILD.bazel"]
    )
    for ref_abs in sorted(ref_files):
        if os.path.abspath(ref_abs) == self_bz or not os.path.isfile(ref_abs):
            continue
        try:
            ref_src = open(ref_abs, encoding="utf-8").read()
            ref_tree = ast.parse(ref_src, filename=ref_abs)
        except Exception:
            continue
        ref_rel_dir = os.path.dirname(os.path.relpath(ref_abs, workdir)).replace(
            os.sep, "/"
        ).strip("/")
        ref_pkg_def_to = bazel_has_default_testonly(ref_tree)
        ref_top_vars = {}
        for stmt in ref_tree.body:
            if isinstance(stmt, ast.Assign):
                for tgt in stmt.targets:
                    if isinstance(tgt, ast.Name):
                        ref_top_vars[tgt.id] = eval_starlark(stmt.value, ref_top_vars)
            elif isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call):
                call = stmt.value
                r_rule = call.func.id if isinstance(call.func, ast.Name) else None
                if not r_rule:
                    continue
                if (
                    r_rule in BAZEL_TEST_RULES
                    or r_rule in NON_TESTONLY_EXEMPT_BAZEL_RULES
                    or r_rule.endswith(INHERENTLY_TESTONLY_RULE_SUFFIXES)
                ):
                    continue
                r_kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
                if _bazel_target_has_testonly(r_kws, ref_pkg_def_to):
                    continue
                nm_node = r_kws.get("name")
                r_name = (
                    nm_node.value
                    if isinstance(nm_node, ast.Constant) and isinstance(nm_node.value, str)
                    else "?"
                )
                dep_labels = set()
                for kw_name, kw_val in r_kws.items():
                    if kw_name in NON_DEP_BAZEL_KWARGS:
                        continue
                    for raw_l in eval_starlark(kw_val, ref_top_vars):
                        if isinstance(raw_l, str):
                            dep_labels.add(raw_l.lstrip("@").strip())
                for bt_name in cand_names:
                    full_lbl = f"//{pkg}:{bt_name}"
                    matched = full_lbl in dep_labels or (
                        bt_name == pkg_base and f"//{pkg}" in dep_labels
                    )
                    if matched and bt_name not in hits:
                        if ref_rel_dir == rdeps_lib.VG_ROOT or ref_rel_dir.startswith(
                            rdeps_lib.VG_ROOT + "/"
                        ):
                            hits[bt_name] = "an existing non-testonly Bazel target"
                        else:
                            hits[bt_name] = f"`//{ref_rel_dir}:{r_name}`"
    _non_testonly_rdeps_cache[cache_key] = hits
    return hits


# Flag newly added `testonly = True` on a Bazel target when non-testonly Bazel callers depend on it.
def check_testonly_breaks_non_testonly_bazel_rdeps(
    pkg,
    gn_rel,
    bazel_rel,
    bazel_targets,
    pkg_default_testonly,
    before_bazel_targets,
    before_pkg_default_testonly,
):
    cand_targets = {}
    for bt_name, bt_val in sorted(bazel_targets.items()):
        bt_rule, bt_line, _, bt_kws = bt_val
        if (
            bt_rule in BAZEL_TEST_RULES
            or bt_rule in NON_TESTONLY_EXEMPT_BAZEL_RULES
            or bt_rule.endswith(INHERENTLY_TESTONLY_RULE_SUFFIXES)
        ):
            continue
        if not _bazel_target_has_testonly(bt_kws, pkg_default_testonly):
            continue
        before_bt = before_bazel_targets.get(bt_name)
        if before_bt is not None and _bazel_target_has_testonly(
            before_bt[-1], before_pkg_default_testonly
        ):
            continue
        cand_targets[bt_name] = (bt_rule, bt_line)
    if not cand_targets:
        return []
    broken_callers = _find_non_testonly_bazel_rdeps(pkg, set(cand_targets.keys()))
    out = []
    for bt_name, caller_desc in sorted(broken_callers.items()):
        bt_rule, bt_line = cand_targets[bt_name]
        _emit(
            out,
            "testonly_breaks_non_testonly_bazel_rdep",
            "error",
            bazel_rel,
            bt_line,
            (
                f'Target `{bt_rule}(name = "{bt_name}")` in `{bazel_rel}` sets '
                f"`testonly = True` (or `default_testonly = True`), but {caller_desc} "
                f"depends on `//{pkg}:{bt_name}` without `testonly = True`, causing "
                "Bazel analysis to fail (`non-test target ... depends on testonly "
                f"target '//{pkg}:{bt_name}'`)."
            ),
            (
                f'Omit `testonly = True` on `{bt_rule}(name = "{bt_name}")` in '
                f"`{bazel_rel}` so non-testonly Bazel reverse dependencies continue "
                f"to build, and preserve `testonly = true` in `{gn_rel}` via a "
                "documented `# @bazel2gn:raw_attribute:testonly = true` comment "
                f"directly above `{bt_name}` (then re-run `fx bazel2gn -d {pkg}`)."
            ),
        )
    return out


# Verify that a custom GN `name`, `output_name`, or `crate_name` on a migrated target at
# $PLANTER_CHANGE_BASE is preserved on the generated GN target (via `crate_name` on
# `rustc_test` or `binary_name` on `rustc_binary` in BUILD.bazel).
def check_custom_output_or_crate_name_dropped(
    pkg,
    gn_rel,
    bazel_rel,
    name,
    tmpl,
    bt_rule,
    bt_line,
    gn_top,
    cur,
    cur_top,
    bt_name=None,
    cur_name=None,
):
    if not cur or cur_top is None:
        return None
    rust_bin_tmpls = ("rustc_test", "rustc_binary")
    rust_lib_tmpls = (
        "rustc_library",
        "rustc_macro",
        "rustc_dylib",
        "rustc_staticlib",
        "fuchsia_driver_dml_rust_parser",
    )
    cc_bin_tmpls = ("executable", "test", "cc_test_executable")
    driver_bin_tmpls = ("fuchsia_cc_driver", "fuchsia_rust_driver")
    if tmpl in rust_bin_tmpls:
        base_vals = gn_top.get("output_name") or gn_top.get("name") or gn_top.get("crate_name")
        if not base_vals:
            return None
        expected = base_vals[0]
        if expected.replace("-", "_") == name.replace("-", "_"):
            return None
        cur_vals = (
            cur_top.get("output_name", [])
            + cur_top.get("name", [])
            + cur_top.get("crate_name", [])
        )
        if any(v.replace("-", "_") == expected.replace("-", "_") for v in cur_vals):
            return None
        # When a Rust test or binary is renamed in Bazel/GN to match its prior output_name,
        # the migrated GN target name already supplies that output_name by default.
        if (
            not cur_vals
            and cur_name
            and (
                (
                    tmpl == "rustc_test"
                    and cur_name.replace("-", "_") == expected.replace("-", "_")
                )
                or (tmpl == "rustc_binary" and cur_name == expected)
            )
        ):
            return None
        exp_crate = expected.replace("-", "_")
        # rules_rust names a binary's executable from binary_name, not crate_name, so crate_name
        # would only rename the GN output and leave the Bazel binary misnamed. binary_name is the
        # literal file name, so keep any hyphens GN's output_name had.
        if tmpl == "rustc_binary":
            name_attr, name_val = "binary_name", expected
        else:
            name_attr, name_val = "crate_name", exp_crate
        return {
            "source": "gn_attr_parity",
            "category": "gn_custom_output_name_dropped",
            "severity": "error",
            "file": bazel_rel,
            "line": bt_line,
            "message": (
                f'`{tmpl}("{name}")` in //{pkg} set custom binary/crate name `"{expected}"` '
                f"in BUILD.gn at the change base, but the migrated target in '{gn_rel}' no "
                f'longer sets `output_name = "{exp_crate}"` (changing the GN binary output '
                f"name to `{name.replace('-', '_')}` and risking duplicate output collisions)."
            ),
            "remediation": (
                f'Set `{name_attr} = "{name_val}"` on `{bt_rule}(name = "{name}")` in '
                f"'{bazel_rel}' and re-run `fx bazel2gn -d {pkg}` so the generated GN target "
                f'keeps `output_name = "{name_val}"`.'
            ),
        }
    if tmpl in rust_lib_tmpls:
        base_vals = gn_top.get("crate_name") or gn_top.get("name")
        if not base_vals:
            return None
        expected = base_vals[0].replace("-", "_")
        if expected == name.replace("-", "_"):
            return None
        cur_vals = cur_top.get("crate_name", []) + cur_top.get("name", [])
        if any(v.replace("-", "_") == expected for v in cur_vals):
            return None
        # When a GN library like `rustc_library("lib") { crate_name = "foo" }` is folded
        # into `rustc_library(name = "foo")`, the migrated GN target name supplies `foo`.
        if not cur_vals and cur_name and cur_name.replace("-", "_") == expected:
            return None
        return {
            "source": "gn_attr_parity",
            "category": "gn_custom_output_name_dropped",
            "severity": "error",
            "file": bazel_rel,
            "line": bt_line,
            "message": (
                f'`{tmpl}("{name}")` in //{pkg} set custom crate name `"{expected}"` in '
                f"BUILD.gn at the change base, but the migrated target in '{gn_rel}' lost it."
            ),
            "remediation": (
                f'Set `crate_name = "{expected}"` on `{bt_rule}(name = "{name}")` in '
                f"'{bazel_rel}' and re-run `fx bazel2gn -d {pkg}`."
            ),
        }
    if tmpl in cc_bin_tmpls and "output_name" in gn_top:
        base_vals = gn_top.get("output_name", [])
        if not base_vals or base_vals[0] == name:
            return None
        expected = base_vals[0]
        if expected in cur_top.get("output_name", []):
            return None
        return {
            "source": "gn_attr_parity",
            "category": "gn_custom_output_name_dropped",
            "severity": "error",
            "file": bazel_rel,
            "line": bt_line,
            "message": (
                f'`{tmpl}("{name}")` in //{pkg} set `output_name = "{expected}"` in BUILD.gn '
                f"at the change base, but the migrated target in '{gn_rel}' dropped it."
            ),
            "remediation": (
                f'Set `gn_output_name = "{expected}"` on `{bt_rule}(name = "{name}")` in '
                f"'{bazel_rel}' (and `binary_name = \"{expected}\"` on `fx_packaged_binary` "
                f"when packaged; never `# @bazel2gn:raw_attribute:output_name`) and re-run "
                f"`fx bazel2gn -d {pkg}`."
            ),
        }
    if tmpl in driver_bin_tmpls and "output_name" in gn_top:
        base_vals = gn_top.get("output_name", [])
        if not base_vals or base_vals[0] == name:
            return None
        expected = base_vals[0]
        if expected in cur_top.get("output_name", []):
            return None
        if not cur_top.get("output_name") and bt_name and (
            bt_name == expected
            or (tmpl == "fuchsia_rust_driver" and bt_name.replace("-", "_") == expected.replace("-", "_"))
        ):
            return None
        return {
            "source": "gn_attr_parity",
            "category": "gn_custom_output_name_dropped",
            "severity": "error",
            "file": bazel_rel,
            "line": bt_line,
            "message": (
                f'`{tmpl}("{name}")` in //{pkg} set `output_name = "{expected}"` in BUILD.gn '
                f"at the change base, but the migrated target in '{gn_rel}' dropped it."
            ),
            "remediation": (
                f'Set `output_name = "{expected}"` on `{bt_rule}(name = "{name}")` in '
                f"'{bazel_rel}' and re-run `fx bazel2gn -d {pkg}`."
            ),
        }
    return None


GN_INV_TOKEN_RE = re.compile(
    r"\}\s*else\s+if\s*\(((?:[^(){}\"]|\"(?:\\.|[^\"\\])*\"|\([^()\"{}]*\))+)\)\s*\{"
    r"|\}\s*(else)\s*\{"
    r"|\bif\s*\(((?:[^(){}\"]|\"(?:\\.|[^\"\\])*\"|\([^()\"{}]*\))+)\)\s*\{"
    r"|\b([A-Za-z_]\w*)\(\s*\"([^\"$]+)\"\s*\)\s*\{"
    r"|\"(?:\\.|[^\"\\])*\""
    r"|\{|\}"
)
GN_BIN_TEMPLATES = (
    "executable",
    "test",
    "cc_test_executable",
    "rustc_binary",
    "rustc_test",
)


_NON_FUCHSIA_CONJUNCTS = frozenset(
    {
        "is_host",
        "!is_fuchsia",
        "is_linux",
        "is_mac",
        "is_win",
        "is_android",
        "is_fidl_toolchain",
        'current_os=="linux"',
        'current_os=="mac"',
        'current_os=="win"',
        'current_os!="fuchsia"',
        "current_toolchain==host_toolchain",
        "current_toolchain==target_linux_toolchain",
        "current_toolchain!=default_toolchain",
    }
)


# Split a boolean expression string on top-level `sep` (`"||"` or `"&&"`), ignoring
# separators inside parenthesized sub-expressions.
def _split_top_level_bool(expr, sep):
    parts = []
    depth = 0
    start = 0
    i = 0
    n = len(expr)
    sep_len = len(sep)
    while i < n:
        ch = expr[i]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth = max(0, depth - 1)
        elif depth == 0 and expr[i : i + sep_len] == sep:
            parts.append(expr[start:i])
            i += sep_len
            start = i
            continue
        i += 1
    parts.append(expr[start:])
    return parts


# Return True when a GN `if (...)` condition cannot hold in the default Fuchsia toolchain
# (e.g. `is_host`, `is_linux`, `is_linux && !is_host`, `current_os == "linux"`, etc.).
def _cond_excludes_fuchsia(raw_cond):
    norm = _normalize_platform_cond(raw_cond)
    if norm == "is_host":
        return True
    if norm in ("is_fuchsia", "else", ""):
        return False
    compact = _strip_outer_parens(re.sub(r"\s+", "", raw_cond or ""))
    if not compact:
        return False
    or_parts = _split_top_level_bool(compact, "||")
    if len(or_parts) > 1:
        return all(_cond_excludes_fuchsia(p) for p in or_parts)
    and_parts = _split_top_level_bool(compact, "&&")
    for part in and_parts:
        p = _strip_outer_parens(part)
        if p in _NON_FUCHSIA_CONJUNCTS or _normalize_platform_cond(p) == "is_host":
            return True
        if p.startswith("!(") and p.endswith(")"):
            if _strip_outer_parens(p[1:]) == "is_fuchsia":
                return True
        if p != compact and "||" in p and _cond_excludes_fuchsia(p):
            return True
    return False


# Parse GN target invocations with enclosing `if (...)` / `else` platform state.
def _iter_gn_target_invocations_with_platform(text):
    if not text:
        return []
    local_templates = _extract_local_gn_templates(text)
    cleaned = "\n".join(
        re.sub(r'("(?:\\.|[^"\\])*")|#.*$', lambda m: m.group(1) or "", ln)
        for ln in text.splitlines()
    )
    file_is_non_fuchsia = bool(
        re.search(r"(?m)^\s*assert\(\s*(?:is_host|is_linux|!\s*is_fuchsia)\b", cleaned)
    )
    stack = []
    invocations = []
    for m in GN_INV_TOKEN_RE.finditer(cleaned):
        tok = m.group(0)
        line = cleaned.count("\n", 0, m.start()) + 1
        if m.group(1) is not None:
            if stack:
                stack.pop()
            stack.append(("if", _normalize_platform_cond(m.group(1))))
        elif m.group(2) is not None:
            prev_cond = stack.pop()[1] if stack else ""
            if prev_cond == "is_host":
                stack.append(("if", "is_fuchsia"))
            elif prev_cond == "is_fuchsia":
                stack.append(("if", "is_host"))
            else:
                stack.append(("if", "else"))
        elif m.group(3) is not None:
            stack.append(("if", _normalize_platform_cond(m.group(3))))
        elif m.group(4) is not None:
            tmpl, tname = m.group(4), m.group(5)
            if tmpl in NOT_TARGETS:
                stack.append(("other", ""))
                continue
            is_non_fuchsia = file_is_non_fuchsia or any(
                item[0] == "if" and _cond_excludes_fuchsia(item[1]) for item in stack
            )
            stack.append(("target", tmpl, tname, line, m.end(), is_non_fuchsia))
        elif tok == "{":
            stack.append(("other", ""))
        elif tok == "}" and stack:
            top = stack.pop()
            if top[0] == "target":
                _, tmpl, tname, tline, bstart, is_non_fuchsia = top
                body = cleaned[bstart : m.start()]
                if tmpl in local_templates:
                    body = local_templates[tmpl] + "\n" + body
                if re.search(
                    r"\bassert\(\s*(?:is_host|is_linux|!\s*is_fuchsia)\b", body
                ):
                    is_non_fuchsia = True
                invocations.append((tmpl, tname, tline, body, is_non_fuchsia))
    return invocations


# Collect `host_test("<ht_name>")` blocks in `gn_text` mapped by their local binary dep.
def _collect_gn_host_test_binary_paths(gn_text, pkg):
    out = {}
    if not gn_text:
        return out
    for m in GN_TARGET.finditer(gn_text):
        if m.group(1) != "host_test":
            continue
        ht_name = m.group(2)
        depth, i = 1, m.end()
        while i < len(gn_text) and depth:
            depth += {"{": 1, "}": -1}.get(gn_text[i], 0)
            i += 1
        body = gn_text[m.end() : i - 1]
        body_start_line = gn_text.count("\n", 0, m.end()) + 1
        bp_m = re.search(
            r'^\s*binary_path\s*=\s*"\$root_out_dir/([^"$]+)"', body, re.M
        )
        if not bp_m:
            continue
        bp_val = bp_m.group(1).strip()
        bp_line = body_start_line + body.count("\n", 0, bp_m.start())
        dep_pat = (
            r'"(?::|//'
            + re.escape(pkg)
            + r':)([A-Za-z0-9_.-]+)(?:\([^"]*\))?"'
        )
        for dep_m in re.finditer(dep_pat, body):
            out.setdefault(dep_m.group(1), (ht_name, bp_val, bp_line))
    return out


# Check that `gn_output_name` on a Fuchsia-toolchain binary does not introduce a new
# default-toolchain `output_name` colliding with a same-package target (such as
# `fuchsia_unittest_package`) or copying an `is_host`-only binary name, and verify
# that `host_test()` `binary_path` in BUILD.gn matches its binary target's output name.
def check_fuchsia_toolchain_gn_output_name_cycle(
    pkg,
    gn_rel,
    bazel_rel,
    before,
    after,
    bazel_targets,
    top_vars,
    before_top_lists,
    after_top_lists,
    has_gn_sentinel=False,
):
    if not has_gn_sentinel or not before or not after:
        return []
    before_invs = _iter_gn_target_invocations_with_platform(before)
    after_invs = _iter_gn_target_invocations_with_platform(after)

    fuchsia_base_bin_outputs = set()
    host_only_base_bin_outputs = set()
    for tmpl, tname, _, body, is_host_only in before_invs:
        if tmpl not in GN_BIN_TEMPLATES:
            continue
        gtop = parse_gn_top_attrs(body, before_top_lists)
        out_vals = gtop.get("output_name") or (
            gtop.get("name") if tmpl.startswith("rustc_") else None
        )
        eff_out = out_vals[0] if out_vals else tname
        if is_host_only:
            host_only_base_bin_outputs.add(eff_out)
        else:
            fuchsia_base_bin_outputs.add(eff_out)

    fuchsia_non_bin_targets = {}
    for tmpl, tname, _, _, is_host_only in before_invs + after_invs:
        if not is_host_only and tmpl not in GN_BIN_TEMPLATES:
            fuchsia_non_bin_targets.setdefault(tname, tmpl)

    after_bin_outputs = {}
    after_fuchsia_bins = {}
    for tmpl, tname, tline, body, is_host_only in after_invs:
        if tmpl not in GN_BIN_TEMPLATES:
            continue
        gtop = parse_gn_top_attrs(body, after_top_lists)
        out_vals = gtop.get("output_name") or (
            gtop.get("name") if tmpl.startswith("rustc_") else None
        )
        eff_out = (
            out_vals[0]
            if out_vals
            else (tname.replace("-", "_") if tmpl.startswith("rustc_") else tname)
        )
        after_bin_outputs[tname] = (tmpl, eff_out, tline)
        if not is_host_only:
            after_fuchsia_bins[tname] = (tmpl, eff_out, tline)

    host_test_by_bin = _collect_gn_host_test_binary_paths(after, pkg)
    out_findings = []
    flagged_bins = set()

    for bt_name, bt_val in sorted(bazel_targets.items()):
        if bt_name not in after_fuchsia_bins:
            continue
        bt_rule, bt_line, _, bt_kws = bt_val
        gn_out_node = bt_kws.get("gn_output_name")
        out_vals = (
            eval_starlark(gn_out_node, top_vars) if gn_out_node is not None else []
        )
        out_name = (
            out_vals[0]
            if out_vals
            else after_fuchsia_bins[bt_name][1]
        )
        if not out_name or out_name == bt_name:
            continue
        if out_name in fuchsia_base_bin_outputs:
            continue
        if (
            out_name not in fuchsia_non_bin_targets
            and out_name not in host_only_base_bin_outputs
        ):
            continue
        flagged_bins.add(bt_name)
        rep_line = (
            getattr(gn_out_node, "lineno", bt_line)
            if gn_out_node is not None
            else bt_line
        )
        pkg_tmpl = fuchsia_non_bin_targets.get(out_name, "fuchsia_unittest_package")
        ht_info = host_test_by_bin.get(bt_name)
        ht_fix = (
            f'update `binary_path = "$root_out_dir/{bt_name}"` in '
            f'`host_test("{ht_info[0]}")` in `{gn_rel}`, and '
            if ht_info and ht_info[1] != bt_name
            else ""
        )
        msg = (
            f'`{bt_rule}(name = "{bt_name}")` in `{bazel_rel}` sets '
            f'`gn_output_name = "{out_name}"`, causing `bazel2gn` to emit '
            f'`output_name = "{out_name}"` in the default Fuchsia toolchain in '
            f"`{gn_rel}`. At the change base, no Fuchsia-toolchain binary used "
            f'output name `"{out_name}"` (the Fuchsia binary was `"{bt_name}"`, '
            f'wrapped by `{pkg_tmpl}("{out_name}")`), so emitting '
            f'`$root_build_dir/{out_name}` records `{out_name}` in `.ninja_deps` '
            "for `package_manifest.json` and forms a fatal 4-node Ninja startup "
            f"dependency cycle with `build {out_name}: phony phony/{pkg}/{out_name}` "
            "when switching back to a commit without this change "
            "(https://fxbug.dev/584543989)."
        )
        rem = (
            f'Remove `gn_output_name = "{out_name}"` from '
            f'`{bt_rule}(name = "{bt_name}")` in `{bazel_rel}`, {ht_fix}'
            f"re-run `fx bazel2gn -d {pkg}`."
        )
        _emit(
            out_findings,
            "fuchsia_toolchain_gn_output_name_cycle",
            "error",
            bazel_rel,
            rep_line,
            msg,
            rem,
        )

    for bin_name, (ht_name, bp_val, bp_line) in sorted(host_test_by_bin.items()):
        if bin_name in flagged_bins or bin_name not in after_bin_outputs:
            continue
        bin_tmpl, eff_out, _ = after_bin_outputs[bin_name]
        if bp_val != eff_out:
            msg = (
                f'`host_test("{ht_name}")` in `{gn_rel}` sets '
                f'`binary_path = "$root_out_dir/{bp_val}"`, but its binary '
                f'dependency `:{bin_name}` (`{bin_tmpl}("{bin_name}")`) outputs '
                f'`$root_out_dir/{eff_out}`.'
            )
            rem = (
                f'Update `binary_path = "$root_out_dir/{eff_out}"` in '
                f'`host_test("{ht_name}")` in `{gn_rel}`.'
            )
            _emit(
                out_findings,
                "gn_host_test_binary_path_mismatch",
                "error",
                gn_rel,
                bp_line,
                msg,
                rem,
            )

    return out_findings


CC_RULES = {
    "fx_cc_library",
    "cc_library",
    "fx_cc_binary",
    "cc_binary",
    "fx_cc_test_binary",
    "cc_test",
    "cc_driver",
    "deprecated_do_not_use_legacy_dfv1_cc_driver",
    "devicetree_visitor",
}
CC_SRC_EXTS = (".c", ".cc", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".inl", ".inc", ".S")
QUOTED_INCLUDE_RE = re.compile(r'^\s*#\s*include\s*"([^"]+)"', re.M)


# Resolve a BUILD.bazel source/header entry to (workspace_rel_path, source_pkg_prefix).
def resolve_bazel_src_path(b_pkg, entry):
    s = entry.strip()
    if not s or "$" in s or s.startswith("@"):
        return None, None
    if s.startswith("//"):
        if ":" not in s:
            return None, None
        l_pkg, l_rel = s[2:].split(":", 1)
        l_pkg = l_pkg.strip("/")
        norm = os.path.normpath(os.path.join(l_pkg, l_rel)).strip("/")
        return norm, l_pkg
    if s.startswith(":"):
        s = s[1:]
    norm = os.path.normpath(os.path.join(b_pkg, s)).strip("/")
    return norm, b_pkg


# Check whether a Starlark AST node contains a glob() call.
def ast_has_glob(node):
    if node is None:
        return False
    for child in ast.walk(node):
        if isinstance(child, ast.Call) and isinstance(child.func, ast.Name):
            if child.func.id == "glob":
                return True
    return False


# Verify that every quoted relative #include "..." in C/C++ sources and headers
# across all preprocessor branches (including non-default target CPUs like
# riscv64/arm64) is declared in the BUILD.bazel target's srcs/hdrs/textual_hdrs
# or exported via hdrs/textual_hdrs/hdrs_for_internal_use of its deps.
_bazel_pkg_ast_cache = {}


def load_bazel_pkg_targets(b_pkg):
    if b_pkg in _bazel_pkg_ast_cache:
        return _bazel_pkg_ast_cache[b_pkg]
    b_rel = f"{b_pkg}/BUILD.bazel"
    b_abs = os.path.join(workdir, b_rel)
    if not os.path.isfile(b_abs):
        _bazel_pkg_ast_cache[b_pkg] = ({}, {})
        return {}, {}
    try:
        b_tree = ast.parse(open(b_abs, encoding="utf-8").read(), filename=b_rel)
    except Exception:
        _bazel_pkg_ast_cache[b_pkg] = ({}, {})
        return {}, {}
    top_vars = {}
    pkg_targets = {}
    for stmt in b_tree.body:
        if isinstance(stmt, ast.Assign):
            for tgt in stmt.targets:
                if isinstance(tgt, ast.Name):
                    top_vars[tgt.id] = eval_starlark(stmt.value, top_vars)
        elif isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call):
            call = stmt.value
            rule = call.func.id if isinstance(call.func, ast.Name) else None
            if not rule:
                continue
            kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
            tname_node = kws.get("name")
            if isinstance(tname_node, ast.Constant) and isinstance(tname_node.value, str):
                pkg_targets[tname_node.value] = (rule, call.lineno, kws)
    _bazel_pkg_ast_cache[b_pkg] = (top_vars, pkg_targets)
    return top_vars, pkg_targets


def resolve_bazel_target_ref(cur_pkg, label):
    s = label.strip()
    if not s or "$" in s or s.startswith("@"):
        return None, None
    if s.startswith(":"):
        return cur_pkg, s[1:]
    if s.startswith("//"):
        body = s[2:]
        if ":" in body:
            d_pkg, d_name = body.split(":", 1)
            return d_pkg.strip("/"), d_name.strip()
        d_pkg = body.strip("/")
        return d_pkg, os.path.basename(d_pkg)
    if "/" not in s:
        return cur_pkg, s
    return None, None


def collect_target_declared_files(t_pkg, kws, top_vars, attrs):
    raw_entries = []
    for attr in attrs:
        raw_entries.extend(eval_starlark(kws.get(attr), top_vars))
    declared = {}
    for rf in raw_entries:
        ref_pkg, ref_name = resolve_bazel_target_ref(t_pkg, rf)
        if ref_pkg is not None and ref_name:
            fg_vars, fg_targets = load_bazel_pkg_targets(ref_pkg)
            fg = fg_targets.get(ref_name)
            if fg and fg[0] == "filegroup":
                for fg_src in eval_starlark(fg[2].get("srcs"), fg_vars):
                    norm_p, src_prefix = resolve_bazel_src_path(ref_pkg, fg_src)
                    if norm_p:
                        declared[norm_p] = src_prefix
                continue
        norm_p, src_prefix = resolve_bazel_src_path(t_pkg, rf)
        if norm_p:
            declared[norm_p] = src_prefix
    return declared


def collect_dep_exported_headers(b_pkg, kws, top_vars, src_prefixes):
    direct_attrs = (
        "deps",
        "implementation_deps",
        "fuchsia_deps",
        "fuchsia_implementation_deps",
        "non_fuchsia_deps",
    )
    transitive_attrs = ("deps", "fuchsia_deps", "non_fuchsia_deps", "actual")
    hdr_attrs = ("hdrs", "textual_hdrs", "hdrs_for_internal_use")
    queue = []
    for attr in direct_attrs:
        for lbl in eval_starlark(kws.get(attr), top_vars):
            d_pkg, d_name = resolve_bazel_target_ref(b_pkg, lbl)
            if d_pkg is not None and d_name:
                queue.append((d_pkg, d_name))
    visited = set()
    exported_hdrs = set()
    has_dep_glob = False
    while queue:
        d_pkg, d_name = queue.pop(0)
        if (d_pkg, d_name) in visited:
            continue
        visited.add((d_pkg, d_name))
        d_vars, d_targets = load_bazel_pkg_targets(d_pkg)
        d_tgt = d_targets.get(d_name)
        if not d_tgt:
            continue
        _, _, d_kws = d_tgt
        if d_pkg in src_prefixes and any(ast_has_glob(d_kws.get(a)) for a in hdr_attrs):
            has_dep_glob = True
        exported_hdrs.update(
            collect_target_declared_files(d_pkg, d_kws, d_vars, hdr_attrs).keys()
        )
        for t_attr in transitive_attrs:
            for sub_lbl in eval_starlark(d_kws.get(t_attr), d_vars):
                sub_pkg, sub_name = resolve_bazel_target_ref(d_pkg, sub_lbl)
                if sub_pkg is not None and sub_name and (
                    sub_pkg == d_pkg or sub_pkg in src_prefixes
                ):
                    queue.append((sub_pkg, sub_name))
    return exported_hdrs, has_dep_glob


# Collect unconditional string literals from a Starlark AST node (ignoring select()).
def _collect_unconditional_cc_strings(node, top_vars, _seen=None):
    if node is None:
        return []
    if isinstance(node, str):
        return [node]
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return [node.value]
    if isinstance(node, (ast.List, ast.Tuple)):
        out = []
        for elem in node.elts:
            out.extend(_collect_unconditional_cc_strings(elem, top_vars, _seen))
        return out
    if isinstance(node, (list, tuple)):
        out = []
        for elem in node:
            out.extend(_collect_unconditional_cc_strings(elem, top_vars, _seen))
        return out
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        return _collect_unconditional_cc_strings(
            node.left, top_vars, _seen
        ) + _collect_unconditional_cc_strings(node.right, top_vars, _seen)
    if (
        isinstance(node, ast.Name)
        and isinstance(top_vars, dict)
        and node.id in top_vars
    ):
        seen = set() if _seen is None else set(_seen)
        if node.id in seen:
            return []
        seen.add(node.id)
        return _collect_unconditional_cc_strings(top_vars[node.id], top_vars, seen)
    return []


# Parse a C/C++ macro definition entry ("NAME" or "NAME=VALUE") into (name, int_or_None).
def _parse_cc_macro_def(raw_entry):
    s = (raw_entry or "").strip()
    if s.startswith("-D"):
        s = s[2:].strip()
    m = re.match(r"^([A-Za-z_]\w*)(?:=(.*))?$", s)
    if not m:
        return None, None
    name = m.group(1)
    raw_val = m.group(2)
    if raw_val is None:
        return name, 1
    v_str = raw_val.strip()
    if re.fullmatch(r"[+-]?(?:0[xX][0-9a-fA-F]+|\d+)[uUlL]*", v_str):
        num_str = re.sub(r"[uUlL]+$", "", v_str)
        try:
            return name, int(num_str, 0)
        except ValueError:
            return name, None
    return name, None


# Extract macros unconditionally defined by a C/C++ target (`defines`, `local_defines`,
# and `-D` entries in `copts`), excluding any macro undef'd via `-U` in `copts`.
def _extract_unconditional_cc_defines(kws, top_vars):
    defined = {}
    for attr in ("defines", "local_defines"):
        for entry in _collect_unconditional_cc_strings(kws.get(attr), top_vars):
            mname, mval = _parse_cc_macro_def(entry)
            if mname:
                defined[mname] = mval
    copt_strs = _collect_unconditional_cc_strings(kws.get("copts"), top_vars)
    i = 0
    while i < len(copt_strs):
        flag = copt_strs[i].strip()
        if flag == "-D" and i + 1 < len(copt_strs):
            mname, mval = _parse_cc_macro_def(copt_strs[i + 1])
            if mname:
                defined[mname] = mval
            i += 2
            continue
        if flag.startswith("-D") and len(flag) > 2:
            mname, mval = _parse_cc_macro_def(flag[2:])
            if mname:
                defined[mname] = mval
        i += 1
    # Drop any macro that appears in `-U<MACRO>` anywhere inside `copts`.
    copts_node = kws.get("copts")
    if isinstance(copts_node, ast.AST):
        all_copt_strs = [
            n.value
            for n in ast.walk(copts_node)
            if isinstance(n, ast.Constant) and isinstance(n.value, str)
        ]
    elif isinstance(copts_node, (list, tuple)):
        all_copt_strs = [x for x in copts_node if isinstance(x, str)]
    else:
        all_copt_strs = []
    for idx, flag in enumerate(all_copt_strs):
        f_s = flag.strip()
        if f_s == "-U" and idx + 1 < len(all_copt_strs):
            defined.pop(all_copt_strs[idx + 1].strip(), None)
        elif f_s.startswith("-U") and len(f_s) > 2:
            defined.pop(f_s[2:].strip(), None)
    return defined


_CC_COMMENT_OR_STR_RE = re.compile(
    r'"(?:\\.|[^"\\\n])*"|\'(?:\\.|[^\'\\\n])*\'|/\*[\s\S]*?\*/|//[^\n]*'
)
_PP_TOKEN_RE = re.compile(
    r"\s*(?:(\|\||&&|==|!=|<=|>=|[!()<>+-])|"
    r"(0[xX][0-9a-fA-F]+[uUlL]*|\d+[uUlL]*)|"
    r"([A-Za-z_]\w*)|(\S))"
)


# Strip C/C++ comments while preserving quoted literals and line structure.
def _strip_cc_comments(text):
    def _repl(m):
        s = m.group(0)
        if s[0] in ("'", '"'):
            return s
        if s.startswith("/*"):
            return ("\n" * s.count("\n")) + " "
        return ""

    return _CC_COMMENT_OR_STR_RE.sub(_repl, text)


# Evaluate a C preprocessor `#if`/`#elif` expression using three-valued logic
# (`True`, `False`, or `None` when unknown). Macros absent from `active_defines`
# evaluate to `None` so compiler/CPU/dep guards stay live and checked.
def _eval_pp_expr(expr, active_defines):
    tokens = []
    pos = 0
    n = len(expr)
    while pos < n:
        m = _PP_TOKEN_RE.match(expr, pos)
        if not m:
            break
        pos = m.end()
        if m.group(4):
            return None
        if m.group(1):
            tokens.append(("op", m.group(1)))
        elif m.group(2):
            tokens.append(("int", int(re.sub(r"[uUlL]+$", "", m.group(2)), 0)))
        elif m.group(3):
            tokens.append(("id", m.group(3)))
    if not tokens:
        return None
    idx = [0]

    def _peek():
        return tokens[idx[0]] if idx[0] < len(tokens) else (None, None)

    def _consume():
        tok = tokens[idx[0]]
        idx[0] += 1
        return tok

    def _to_bool(val):
        return None if val is None else bool(val)

    def _parse_unary():
        kind, val = _peek()
        if kind == "op" and val == "!":
            _consume()
            sub = _parse_unary()
            return None if sub is None else (not bool(sub))
        if kind == "op" and val in ("+", "-"):
            _consume()
            sub = _parse_unary()
            if sub is None:
                return None
            iv = int(sub)
            return iv if val == "+" else -iv
        if kind == "id" and val == "defined":
            _consume()
            nk, nv = _peek()
            if nk == "op" and nv == "(":
                _consume()
                ik, iv = _peek()
                if ik != "id":
                    return None
                _consume()
                ck, cv = _peek()
                if ck != "op" or cv != ")":
                    return None
                _consume()
                return True if iv in active_defines else None
            if nk == "id":
                _consume()
                return True if nv in active_defines else None
            return None
        if kind == "op" and val == "(":
            _consume()
            inner = _parse_or()
            ck, cv = _peek()
            if ck != "op" or cv != ")":
                return None
            _consume()
            return inner
        if kind == "int":
            _consume()
            return val
        if kind == "id":
            _consume()
            return active_defines.get(val, None)
        return None

    def _parse_cmp():
        left = _parse_unary()
        kind, op = _peek()
        if kind == "op" and op in ("==", "!=", "<", "<=", ">", ">="):
            _consume()
            right = _parse_unary()
            if left is None or right is None:
                return None
            lv, rv = int(left), int(right)
            if op == "==":
                return lv == rv
            if op == "!=":
                return lv != rv
            if op == "<":
                return lv < rv
            if op == "<=":
                return lv <= rv
            if op == ">":
                return lv > rv
            return lv >= rv
        return left

    def _parse_and():
        vals = [_parse_cmp()]
        while _peek() == ("op", "&&"):
            _consume()
            vals.append(_parse_cmp())
        if len(vals) == 1:
            return vals[0]
        bvals = [_to_bool(v) for v in vals]
        if any(v is False for v in bvals):
            return False
        if all(v is True for v in bvals):
            return True
        return None

    def _parse_or():
        vals = [_parse_and()]
        while _peek() == ("op", "||"):
            _consume()
            vals.append(_parse_and())
        if len(vals) == 1:
            return vals[0]
        bvals = [_to_bool(v) for v in vals]
        if any(v is True for v in bvals):
            return True
        if all(v is False for v in bvals):
            return False
        return None

    res = _parse_or()
    if idx[0] != len(tokens):
        return None
    return _to_bool(res)


# Return the subset of `content` outside preprocessor branches provably false
# under `target_defines` (e.g. `#if !defined(FOO)` when `defines = ["FOO=1"]`).
def _extract_live_cc_lines(content, target_defines):
    stripped = _strip_cc_comments(content)
    logical_lines = []
    buf = ""
    for raw_line in stripped.splitlines():
        if raw_line.endswith("\\"):
            buf += raw_line[:-1]
        else:
            logical_lines.append(buf + raw_line)
            buf = ""
    if buf:
        logical_lines.append(buf)

    active_defines = dict(target_defines)
    # Stack frames: [parent_dead, any_taken, any_unknown, cur_state]
    stack = []
    live_lines = []
    dir_re = re.compile(
        r"^\s*#\s*(if|ifdef|ifndef|elif|elifdef|elifndef|else|endif|undef|define)\b(.*)$"
    )
    ident_re = re.compile(r"^\s*([A-Za-z_]\w*)")

    for line in logical_lines:
        is_dead = bool(stack) and stack[-1][3] is False
        dm = dir_re.match(line)
        if dm:
            directive, rest = dm.group(1), dm.group(2)
            if directive in ("if", "ifdef", "ifndef"):
                if is_dead:
                    stack.append([True, True, False, False])
                else:
                    if directive == "if":
                        val = _eval_pp_expr(rest, active_defines)
                    else:
                        im = ident_re.match(rest)
                        mname = im.group(1) if im else ""
                        if not mname:
                            val = None
                        elif directive == "ifdef":
                            val = True if mname in active_defines else None
                        else:
                            val = False if mname in active_defines else None
                    stack.append([False, val is True, val is None, val])
                continue
            if directive in ("elif", "elifdef", "elifndef"):
                if stack:
                    p_dead, any_taken, any_unknown, _ = stack[-1]
                    if p_dead or any_taken:
                        stack[-1] = [p_dead, True, any_unknown, False]
                    else:
                        if directive == "elif":
                            val = _eval_pp_expr(rest, active_defines)
                        else:
                            im = ident_re.match(rest)
                            mname = im.group(1) if im else ""
                            if not mname:
                                val = None
                            elif directive == "elifdef":
                                val = True if mname in active_defines else None
                            else:
                                val = False if mname in active_defines else None
                        if val is False:
                            stack[-1] = [False, False, any_unknown, False]
                        elif val is True:
                            stack[-1] = [
                                False,
                                True,
                                any_unknown,
                                None if any_unknown else True,
                            ]
                        else:
                            stack[-1] = [False, False, True, None]
                continue
            if directive == "else":
                if stack:
                    p_dead, any_taken, any_unknown, _ = stack[-1]
                    if p_dead or any_taken:
                        stack[-1] = [p_dead, True, any_unknown, False]
                    elif not any_unknown:
                        stack[-1] = [False, True, False, True]
                    else:
                        stack[-1] = [False, False, True, None]
                continue
            if directive == "endif":
                if stack:
                    stack.pop()
                continue
            if directive in ("undef", "define") and not is_dead:
                im = ident_re.match(rest)
                if im:
                    active_defines.pop(im.group(1), None)
                continue
        if not is_dead:
            live_lines.append(line)
    return "\n".join(live_lines)


def check_undeclared_cc_local_headers(pkg):
    out = []
    candidate_pkgs = [pkg]
    bazel_path = os.path.join(workdir, pkg, "BUILD.bazel")
    if os.path.isfile(bazel_path):
        try:
            raw_text = open(bazel_path, encoding="utf-8").read()
        except OSError:
            raw_text = ""
        compat_root = os.path.join(workdir, "third_party/rust_crates/compat")
        if os.path.isdir(compat_root):
            try:
                compat_entries = sorted(os.listdir(compat_root))
            except OSError:
                compat_entries = []
            for m in re.finditer(
                r"//third_party/rust_crates/(?:vendor:([A-Za-z0-9_-]+)|compat/([^:\"\s]+))",
                raw_text,
            ):
                if m.group(2):
                    c_pkg = f"third_party/rust_crates/compat/{m.group(2).strip('/')}"
                    if c_pkg not in candidate_pkgs:
                        candidate_pkgs.append(c_pkg)
                elif m.group(1):
                    crate_norm = m.group(1).replace("_", "-")
                    for ce in compat_entries:
                        if ce == crate_norm or ce.startswith(crate_norm + "-"):
                            c_pkg = f"third_party/rust_crates/compat/{ce}"
                            if c_pkg not in candidate_pkgs:
                                candidate_pkgs.append(c_pkg)

    for b_pkg in candidate_pkgs:
        b_rel = f"{b_pkg}/BUILD.bazel"
        top_vars, pkg_targets = load_bazel_pkg_targets(b_pkg)
        if not pkg_targets:
            continue
        cc_targets = [
            (tname, rule, lineno, kws)
            for tname, (rule, lineno, kws) in pkg_targets.items()
            if rule in CC_RULES
        ]

        for tname, rule, lineno, kws in cc_targets:
            if any(ast_has_glob(kws.get(a)) for a in ("srcs", "hdrs", "textual_hdrs")):
                continue
            declared = collect_target_declared_files(
                b_pkg, kws, top_vars, ("srcs", "hdrs", "textual_hdrs", "hdrs_for_internal_use")
            )
            if not declared:
                continue
            src_prefixes = set(declared.values()) | {b_pkg}
            dep_hdrs, has_dep_glob = collect_dep_exported_headers(
                b_pkg, kws, top_vars, src_prefixes
            )
            if has_dep_glob:
                continue
            target_defines = _extract_unconditional_cc_defines(kws, top_vars)
            reported = set()
            for f_rel, src_prefix in sorted(declared.items()):
                if not f_rel.endswith(CC_SRC_EXTS):
                    continue
                f_abs = os.path.join(workdir, f_rel)
                if not os.path.isfile(f_abs):
                    continue
                try:
                    content = open(f_abs, encoding="utf-8", errors="replace").read()
                except OSError:
                    continue
                live_content = _extract_live_cc_lines(content, target_defines)
                f_dir = os.path.dirname(f_rel)
                for inc_m in QUOTED_INCLUDE_RE.finditer(live_content):
                    inc = inc_m.group(1).strip()
                    cand_rel = os.path.normpath(os.path.join(f_dir, inc)).strip("/")
                    if os.path.dirname(cand_rel) != f_dir:
                        continue
                    if not (cand_rel == src_prefix or cand_rel.startswith(src_prefix + "/")):
                        continue
                    if cand_rel in declared or cand_rel in dep_hdrs or cand_rel in reported:
                        continue
                    if not os.path.isfile(os.path.join(workdir, cand_rel)):
                        continue
                    reported.add(cand_rel)
                    _emit(
                        out,
                        "undeclared_cc_local_header",
                        "error",
                        b_rel,
                        lineno,
                        (
                            f'`{rule}("{tname}")` in {b_rel} compiles `{f_rel}`, which has '
                            f'`#include "{inc}"` resolving to `{cand_rel}` on disk, but '
                            f"`{cand_rel}` is not listed in `srcs`, `hdrs`, or `textual_hdrs` "
                            "(nor exported via `hdrs` of its `deps`). "
                            "GN compiles unsandboxed against the source tree, whereas Bazel "
                            "enforces sandboxed header inclusion checking (including on "
                            "non-default target CPUs such as riscv64 or arm64 when `#include` "
                            "is guarded by an `#if` branch)."
                        ),
                        (
                            f"Add `{cand_rel}` (or its `//{src_prefix}:...` label) to `srcs` "
                            f'or `hdrs` (or to `hdrs` of a library in `deps`) of `{rule}("{tname}")` '
                            f"in `{b_rel}`, and if `{b_pkg}/BUILD.gn` is dual-built, regenerate "
                            f"it with `fx bazel2gn -d {b_pkg}`."
                        ),
                    )
    return out


env_changed = os.environ.get("PLANTER_CHANGED_FILES", "").strip()
if env_changed:
    changed = (
        pcl.normalize_workspace_paths(
            env_changed.splitlines(),
            workdir,
            git_root=git_root,
            repo_prefix=repo_prefix,
        )
        if pcl is not None
        else [p.strip() for p in env_changed.splitlines() if p.strip()]
    )
else:
    changed = git_ws_lines(["diff", "--name-only", change_base]) + git_ws_lines(
        ["ls-files", "--others", "--exclude-standard"]
    )
head_subj = (git(["log", "-1", "--format=%s", "HEAD"]) or "").strip()
# Commit subject tags identifying the task's own migration commit at HEAD.
MIGRATION_SUBJECT_PREFIXES = ("[bazel_migration]", "[bazel2gn]", "[bazel]")
head_sha = (git(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) or "").strip()
base_sha = (git(["rev-parse", "--verify", "--quiet", f"{change_base}^{{commit}}"]) or "").strip()
parent_sha = (git(["rev-parse", "--verify", "--quiet", "HEAD~1^{commit}"]) or "").strip()


# Check whether `anc` is a git ancestor of `desc` in the checkout.
def _is_git_ancestor(anc, desc):
    if pcl is not None:
        return pcl.git_is_ancestor(git_root, anc, desc)
    if not anc or not desc:
        return False
    return (
        subprocess.run(
            ["git", "-C", git_root, "merge-base", "--is-ancestor", anc, desc],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode
        == 0
    )


if head_subj.startswith(MIGRATION_SUBJECT_PREFIXES) and (
    change_base == "HEAD"
    or (head_sha and base_sha == head_sha and not changed)
    or (head_sha and base_sha and not _is_git_ancestor(base_sha, head_sha))
    or (
        head_sha
        and base_sha
        and parent_sha
        and base_sha != parent_sha
        and _is_git_ancestor(base_sha, parent_sha)
    )
):
    head_files = git_ws_lines(["diff", "--name-only", "HEAD~1", "HEAD"])
    if not target_dir or any(p.startswith(target_dir + "/") for p in head_files):
        change_base = "HEAD~1"
        changed = head_files + git_ws_lines(
            ["ls-files", "--others", "--exclude-standard"]
        )
dirs = {target_dir} if target_dir else set()
for p in changed:
    if os.path.basename(p) in ("BUILD.gn", "BUILD.bazel") and os.path.dirname(p):
        dirs.add(os.path.dirname(p).strip("/"))


def ast_str_list(node):
    if isinstance(node, (ast.List, ast.Tuple)):
        return [
            el.value for el in node.elts
            if isinstance(el, ast.Constant) and isinstance(el.value, str)
        ]
    return []


BAZEL_TEST_RULES = (
    tuple(sorted(pcl.BAZEL_TEST_RULES - {"host_test_data_files"}))
    if pcl is not None
    else (
        "rustc_test",
        "rust_test",
        "host_rustc_test",
        "wrap_host_rust_test",
        "fx_bootfs_test",
        "fx_test",
        "fx_unittest_package",
        "fx_unittest_component",
        "fx_test_component",
        "cc_test",
        "fx_cc_test_binary",
        "host_cc_test",
        "host_py_test",
        "host_go_test",
        "host_test",
        "driver_bind_bytecode_test",
        "emulator_go_test",
        "ffx_e2e_test",
        "go_test",
        "golden_test",
        "python_mobly_test",
    )
)


# Match a GN target to its BUILD.bazel target by name, GN output_name, or identical source list.
def match_bazel_target_for_gn(name, gn_top, before_targets, bazel_targets, top_vars=None):
    gn_tmpl = before_targets.get(name, ("",))[0]
    bt = bazel_targets.get(name)
    if bt and not (
        gn_tmpl in ("fuchsia_cc_driver", "fuchsia_rust_driver")
        and bt[0]
        in (
            "driver_component",
            "deprecated_do_not_use_legacy_dfv1_driver_component",
            "fx_component",
            "fx_test_component",
        )
    ):
        return name, bt
    for out_n in gn_top.get("output_name", []):
        if out_n in bazel_targets:
            return out_n, bazel_targets[out_n]
    gn_srcs = set(gn_top.get("sources", []))
    if gn_srcs:
        for cand_n, cand_bt in sorted(bazel_targets.items()):
            if cand_n in before_targets and before_targets[cand_n][0] != "group":
                continue
            cand_srcs = set(
                eval_starlark(cand_bt[-1].get("srcs"), top_vars or {})
                if top_vars is not None
                else ast_str_list(cand_bt[-1].get("srcs"))
            )
            if cand_srcs and cand_srcs == gn_srcs:
                return cand_n, cand_bt
    return None, None


# Check whether a parsed BUILD.bazel target tuple is annotated with `# @bazel2gn:skip`.
def _bazel_call_has_skip(bt_val, bazel_lines):
    if not bt_val or not bazel_lines or len(bt_val) < 3:
        return False
    bt_line, bt_end_line = bt_val[1], bt_val[2]
    if bt_line <= 0:
        return False
    start_idx = max(0, bt_line - 1)
    while start_idx > 0 and bazel_lines[start_idx - 1].strip().startswith("#"):
        start_idx -= 1
    span_txt = "\n".join(bazel_lines[start_idx : max(bt_line, bt_end_line)])
    return bool(re.search(r"#\s*@bazel2gn:skip\b", span_txt))


UNIT_TEST_FLAG_RE = re.compile(
    r"(?<![\w.])(?:with_unit_tests|with_host_unit_tests|args_with_unit_tests)\s*=\s*true\b"
)
GN_TEST_ARGS_TEMPLATES = ("rustc_test", "go_test", "host_test", "test")


# Collect post-migration GN test targets in `new_targets` corresponding to `name`.
def _matching_gn_test_targets(name, new_targets, carrying_entries):
    cand_names = {
        name,
        f"{name}_test",
        f"{name}_lib_test",
        f"{name}_bin_test",
        f"{name}_host_test",
        f"{name}_unittest",
        f"{name}_args_test",
        f"{name}_args_lib_test",
    }
    for bname, _, _, _, _, wrapped_bins in carrying_entries:
        cand_names.add(bname)
        cand_names.update(wrapped_bins)
    matched = []
    for nname, (ntmpl, _, nbody) in new_targets.items():
        if nname not in cand_names:
            continue
        if ntmpl in GN_TEST_ARGS_TEMPLATES or UNIT_TEST_FLAG_RE.search(nbody):
            matched.append((nname, ntmpl, nbody))
    return matched


# Check whether post-migration BUILD.gn still defines (or should define via bazel2gn)
# a GN test target corresponding to `name` that must carry `old_args` in `args = [...]`.
def _requires_gn_test_args_sync(
    name,
    new_targets,
    carrying_entries,
    bazel_rustc_test_skips,
    has_gn_sentinel=False,
):
    if not new_targets:
        return False
    if _matching_gn_test_targets(name, new_targets, carrying_entries):
        return True
    if has_gn_sentinel and carrying_entries:
        for _, brule, _, _, has_skip, wrapped_bins in carrying_entries:
            if has_skip:
                continue
            if brule in ("rustc_test", "host_rustc_test", "host_go_test"):
                return True
            if brule == "wrap_host_rust_test" and any(
                wb in bazel_rustc_test_skips and not bazel_rustc_test_skips[wb]
                for wb in wrapped_bins
            ):
                return True
    return False


# Verify that Rust host test `test_args`/`args` do not use `"env RUST_BACKTRACE=0"` (which
# GN's `rustc_test.gni` overrides by appending `"env RUST_BACKTRACE=1"` after `args`), and
# that `args = [...]` on base GN test or unit-tested targets are preserved on the migrated
# Bazel test target (and on the GN test target when dual-run in GN).
def check_test_args_parity(
    pkg,
    gn_rel,
    bazel_rel,
    before_targets,
    new_targets,
    bazel_targets,
    top_vars,
    bazel_lines=None,
    before_top_lists=None,
    after_top_lists=None,
    has_gn_sentinel=False,
):
    out = []
    rust_test_rules = ("host_rustc_test", "wrap_host_rust_test", "rustc_test", "rust_test")
    all_bazel_test_args = set()
    bazel_test_entries = []
    bazel_rustc_test_skips = {}
    for bname, bt_val in sorted(bazel_targets.items()):
        brule, bline, bkws = bt_val[0], bt_val[1], bt_val[-1]
        if brule not in BAZEL_TEST_RULES:
            continue
        has_skip = _bazel_call_has_skip(bt_val, bazel_lines)
        if brule == "rustc_test":
            bazel_rustc_test_skips[bname] = has_skip
        # `host_test` runs `ctx.expand_make_variables` on `test_args`
        # (//build/bazel/rules/host_tests/host_test_impl.bzl), and Bazel's
        # built-in `args` attribute also expands Make variables, so literal `$`
        # must be written as `$$` in BUILD.bazel. Normalize `$$` -> `$` before
        # comparing against GN `args` (which already unescapes `\$`).
        b_args = [
            a.replace("$$", "$")
            for a in (
                eval_starlark(bkws.get("test_args"), top_vars)
                + eval_starlark(bkws.get("args"), top_vars)
            )
        ]
        wrapped_bins = [
            s.split(":")[-1].strip()
            for s in (
                eval_starlark(bkws.get("binary_name"), top_vars)
                + eval_starlark(bkws.get("binary"), top_vars)
            )
            if s.strip()
        ]
        all_bazel_test_args.update(b_args)
        bazel_test_entries.append(
            (bname, brule, bline, set(b_args), has_skip, wrapped_bins)
        )
        if brule in rust_test_rules and "env RUST_BACKTRACE=0" in b_args:
            _emit(
                out,
                "invalid_rust_backtrace_test_arg",
                "error",
                bazel_rel,
                bline,
                (
                    f'`{brule}("{bname}")` in //{pkg} sets `"env RUST_BACKTRACE=0"` in '
                    "`test_args`/`args`. When synced to GN `rustc_test`, `rustc_test.gni` "
                    'appends `"env RUST_BACKTRACE=1"` after `args`, overriding '
                    '`RUST_BACKTRACE=0` and causing tests that assert on exact '
                    "`anyhow::Error` output to fail on CQ."
                ),
                (
                    f'Replace `"env RUST_BACKTRACE=0"` with `"env RUST_LIB_BACKTRACE=0"` '
                    f'in `test_args` on `{brule}("{bname}")` in {bazel_rel} and re-run '
                    f"`fx bazel2gn -d {pkg}`."
                ),
            )

    all_new_gn_test_args = set()
    for _, (ntmpl, _, nbody) in new_targets.items():
        if ntmpl not in GN_TEST_ARGS_TEMPLATES and not UNIT_TEST_FLAG_RE.search(nbody):
            continue
        ntop = parse_gn_top_attrs(nbody, after_top_lists)
        all_new_gn_test_args.update(ntop.get("args", []))

    for name, (tmpl, line, body) in sorted(before_targets.items()):
        if tmpl in ("action", "action_foreach", "compiled_action"):
            continue
        if tmpl not in GN_TEST_ARGS_TEMPLATES and not UNIT_TEST_FLAG_RE.search(body):
            continue
        gn_top = parse_gn_top_attrs(body, before_top_lists)
        old_args = gn_top.get("args", [])
        if not old_args:
            continue
        # Only require BUILD.gn to carry `args` when a corresponding GN test target (or
        # target with `with_unit_tests = true`) still exists in BUILD.gn; decomposed unit
        # tests marked `# @bazel2gn:skip` in BUILD.bazel emit no GN test target.
        missing_bz = [a for a in old_args if a not in all_bazel_test_args]
        carrying_entries = [
            e for e in bazel_test_entries if e[3] & set(old_args)
        ]
        needs_gn_sync = _requires_gn_test_args_sync(
            name,
            new_targets,
            carrying_entries,
            bazel_rustc_test_skips,
            has_gn_sentinel=has_gn_sentinel,
        )
        matched_gn_tests = (
            _matching_gn_test_targets(name, new_targets, carrying_entries)
            if needs_gn_sync
            else []
        )
        if matched_gn_tests:
            gn_test_args = set()
            for _, _, mbody in matched_gn_tests:
                gn_test_args.update(
                    parse_gn_top_attrs(mbody, after_top_lists).get("args", [])
                )
        else:
            gn_test_args = all_new_gn_test_args
        missing_gn = (
            [a for a in old_args if a not in gn_test_args] if needs_gn_sync else []
        )
        if missing_bz or missing_gn:
            shown = ", ".join(f'"{a}"' for a in old_args)
            rep_line = (
                carrying_entries[0][2]
                if carrying_entries
                else (bazel_test_entries[0][2] if bazel_test_entries else 1)
            )
            _emit(
                out,
                "test_args_dropped_or_modified",
                "error",
                bazel_rel,
                rep_line,
                (
                    f'`{tmpl}("{name}")` in //{pkg} had `args = [{shown}]` at the '
                    "change base, but the migrated test target in BUILD.bazel/BUILD.gn "
                    "dropped or modified those test arguments."
                ),
                (
                    f"Preserve `test_args = [{shown}]` on the migrated host test target "
                    f"(or `args = [{shown}]` on `rustc_test`) in {bazel_rel}, and keep "
                    f"`args = [{shown}]` on the GN test target in {gn_rel} via "
                    f"`fx bazel2gn -d {pkg}` when dual-run in GN (including on an "
                    "unskipped inner `rustc_test` wrapped by `wrap_host_rust_test`)."
                ),
            )
    return out


HOST_BIN_GN_TEMPLATES = {
    "rustc_binary",
    "go_binary",
    "python_binary",
    "executable",
    "cc_binary",
    "ffx_tool",
    "install_host_tools",
    "install_python_tool",
    "sdk_executable_host_tool",
    "sdk_go_binary_host_tool",
    "sdk_rustc_binary_host_tool",
}
BAZEL_HOST_TOOL_BINARY_RULES = {
    "rustc_binary_host_tool",
    "cc_binary_host_tool",
    "go_binary_host_tool",
    "py_binary_host_tool",
    "py_zipapp_binary",
    "idk_rustc_binary_host_tool",
    "idk_cc_binary_host_tool",
    "idk_go_binary_host_tool",
    "ffx_tool",
    "idk_ffx_tool",
}
BAZEL_PLAIN_BINARY_RULES = {
    "rustc_binary",
    "rust_binary",
    "go_binary",
    "cc_binary",
    "fx_cc_binary",
    "py_binary",
}
HOST_TOOLCHAIN_GN_CONDS = {
    "is_host",
    "!is_host",
    "is_fuchsia",
    "!is_fuchsia",
    "current_toolchain == host_toolchain",
    "current_toolchain != host_toolchain",
}


# Parse top-level variables and rule target calls from a package's BUILD.bazel file.
def parse_bazel_package_targets(bazel_path, bazel_rel):
    if not os.path.isfile(bazel_path):
        return None, [], {}, {}, False
    try:
        bazel_src = open(bazel_path, encoding="utf-8").read()
        bazel_lines = bazel_src.splitlines()
        bazel_tree = ast.parse(bazel_src, filename=bazel_rel)
    except Exception:
        return None, [], {}, {}, False
    top_vars = {}
    bazel_targets = {}
    has_bazel_test_rule = False
    for stmt in bazel_tree.body:
        if isinstance(stmt, ast.Assign):
            for tgt in stmt.targets:
                if isinstance(tgt, ast.Name):
                    top_vars[tgt.id] = eval_starlark(stmt.value, top_vars)
        elif isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call):
            call = stmt.value
            rule = call.func.id if isinstance(call.func, ast.Name) else None
            if not rule:
                continue
            if rule in (
                "rustc_test",
                "rust_test",
                "fx_bootfs_test",
                "fx_test",
                "fx_unittest_package",
                "driver_bind_bytecode_test",
            ):
                has_bazel_test_rule = True
            kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
            tname_node = kws.get("name")
            if isinstance(tname_node, ast.Constant) and isinstance(tname_node.value, str):
                bazel_targets[tname_node.value] = (
                    rule,
                    call.lineno,
                    getattr(call, "end_lineno", call.lineno),
                    kws,
                )
    return bazel_tree, bazel_lines, top_vars, bazel_targets, has_bazel_test_rule


# Check retained GN targets above BAZEL2GN SENTINEL for newly added `if (...)` conditions,
# allowing `if (is_host)` / `else` toolchain guards required by `bazel_host_tool()` or
# `bazel_ffx_tool()` (whose underlying `bazel_host_tool` template in
# //build/bazel/bazel_host_tool.gni asserts `is_host`) and companion forwarding groups.
def check_gn_conditions_with_host_tools(gn_rel, pkg, before, after, before_bz=None):
    if not before or not after:
        return []
    above_after = after.split("## BAZEL2GN SENTINEL", 1)[0]
    above_code = re.sub(r"#[^\n]*", "", above_after)
    before_code = re.sub(r"#[^\n]*", "", before)
    bht_pat = r'\b(?:bazel_host_tool|bazel_py_host_tool|bazel_ffx_tool)\(\s*"([^"$]+)"\s*\)'
    bht_names_after = set(re.findall(bht_pat, above_code))
    if not bht_names_after:
        return check_unrequested_gn_conditions(
            gn_rel, pkg, before, after, before_bz=before_bz
        )
    bht_names_before = set(re.findall(bht_pat, before_code))
    new_bht_names = bht_names_after - bht_names_before
    after_above_targets = targets(above_after)
    old_cond_map = parse_gn_target_conditions(before)
    new_cond_map = parse_gn_target_conditions(above_after)
    grouped = {}
    for tname, new_info in sorted(new_cond_map.items()):
        old_info = old_cond_map.get(tname)
        if not old_info:
            continue
        t_body = after_above_targets.get(tname, ("", 0, ""))[2]
        refs_new_bht = new_info["tmpl"] in (
            "group",
            "sdk_atom",
            "host_test_data",
        ) and any(
            re.search(
                r'":' + re.escape(bn) + r'(?:_[A-Za-z0-9_-]+)?(?:"|\()',
                t_body,
            )
            for bn in new_bht_names
        )
        is_migrated_host_tool = (
            tname in new_bht_names
            or refs_new_bht
            or (
                tname not in bht_names_before
                and new_info["tmpl"] == "group"
                and old_info["tmpl"] in HOST_BIN_GN_TEMPLATES
            )
        )
        for new_tmpl, t_info in (
            new_info["by_tmpl"].items()
            if new_info.get("by_tmpl")
            else [(new_info["tmpl"], new_info)]
        ):
            old_conds = _old_target_conds(old_info, new_tmpl)
            for cond, cond_line in t_info["enclosing"] + t_info["inner"]:
                if cond in old_conds or _normalize_platform_cond(cond) in old_conds:
                    continue
                if is_bazel_test_suite_inner_guard(
                    pkg, new_info, cond, cond_line, above_after
                ):
                    continue
                if is_bazel_package_default_toolchain_guard(
                    tname, new_info, cond, cond_line, above_after
                ):
                    continue
                if is_migrated_host_tool and cond in HOST_TOOLCHAIN_GN_CONDS:
                    continue
                grouped.setdefault((cond, cond_line), []).append(
                    f'`{new_tmpl}("{tname}")`'
                )
    out_findings = []
    for (cond, cond_line), target_descs in sorted(
        grouped.items(), key=lambda x: x[0][1]
    ):
        joined = ", ".join(target_descs)
        _emit(
            out_findings,
            "unrequested_gn_condition",
            "error",
            gn_rel,
            cond_line,
            (
                f"Retained GN target(s) {joined} in //{pkg} are newly gated by "
                f"`if ({cond})` on line {cond_line} of {gn_rel}, which was not "
                "present at the change base. Adding unrequested platform or "
                "toolchain conditions to retained GN targets or `group(\"tests\")` "
                "alters GN target availability across toolchains."
            ),
            _format_unrequested_gn_condition_remediation(
                cond, cond_line, gn_rel, joined, target_descs
            ),
        )
    return out_findings


# Check that migrated `bazel_ffx_tool` / `bazel_host_tool` targets in BUILD.gn do not carry over
# redundant `testonly = false` from `ffx_tool()` (which only needed `testonly = false` in GN to
# override the `testonly = true` default on its internal `host_test_data` sub-target).
def check_redundant_gn_host_tool_testonly_false(gn_rel, before, after):
    if not after:
        return []
    above_after = after.split("## BAZEL2GN SENTINEL", 1)[0]
    old_targets = targets(before) if before else {}
    out_findings = []
    for m in GN_TARGET.finditer(above_after):
        tmpl, tname = m.group(1), m.group(2)
        if tmpl not in ("bazel_ffx_tool", "bazel_host_tool", "bazel_py_host_tool"):
            continue
        depth, i = 1, m.end()
        while i < len(above_after) and depth:
            depth += {"{": 1, "}": -1}.get(above_after[i], 0)
            i += 1
        body = above_after[m.end() : i - 1]
        old_t = old_targets.get(tname)
        if old_t and old_t[0] == tmpl:
            old_clean = re.sub(r"#[^\n]*", "", old_t[2])
            if re.search(r"(?<![\w.])testonly\s*=\s*false\b", old_clean):
                continue
        body_start_line = above_after.count("\n", 0, m.end()) + 1
        for offset_idx, raw_ln in enumerate(body.splitlines()):
            code_ln = re.sub(r"#.*$", "", raw_ln)
            if re.search(r"(?<![\w.])testonly\s*=\s*false\b", code_ln):
                ln_no = body_start_line + offset_idx
                _emit(
                    out_findings,
                    "redundant_gn_testonly_false",
                    "error",
                    gn_rel,
                    ln_no,
                    (
                        f'`{tmpl}("{tname}")` in {gn_rel} sets `testonly = false` on line '
                        f"{ln_no}. Unlike `ffx_tool()` (which only needed `testonly = false` "
                        "to override the `testonly = true` default on its generated "
                        f"`host_test_data` sub-target), `{tmpl}()` does not produce a "
                        "`host_test_data` target and already defaults to `testonly = false` "
                        "in GN."
                    ),
                    (
                        f"Remove `testonly = false` (and any comment explaining it) from "
                        f'`{tmpl}("{tname}")` in {gn_rel}. Keep `testonly = false` only on '
                        "an explicit `host_test_data(...)` target if one is defined in "
                        f"{gn_rel}."
                    ),
                )
    return out_findings


# Extract `exclude_toolchain_tags` values carried on a BUILD.bazel target via
# `tags = ["exclude_toolchain_tags=<tag>", ...]`, `exclude_toolchain_tags = ["<tag>", ...]`,
# `disable_instrumentation = True`, or `# @bazel2gn:raw_attribute:exclude_toolchain_tags` comments,
# plus whether the target has `# @bazel2gn:skip`.
def bazel_target_exclude_toolchain_tags(bt, top_vars, bazel_lines=None):
    if not bt:
        return set(), False
    _, bt_line, bt_end_line, bt_kws = bt
    found = set()
    for t in eval_starlark(bt_kws.get("tags"), top_vars):
        if t.startswith("exclude_toolchain_tags="):
            val = t.split("=", 1)[1].strip()
            if val:
                found.add(val)
    for tag in eval_starlark(bt_kws.get("exclude_toolchain_tags"), top_vars):
        if isinstance(tag, str) and tag.strip():
            found.add(tag.strip())
    dis_inst = bt_kws.get("disable_instrumentation")
    if isinstance(dis_inst, ast.Constant) and dis_inst.value is True:
        found.add("instrumented")
    has_skip = False
    if bazel_lines and bt_line > 0:
        start_idx = max(0, bt_line - 1)
        while start_idx > 0 and bazel_lines[start_idx - 1].strip().startswith("#"):
            start_idx -= 1
        span_txt = "\n".join(bazel_lines[start_idx : max(bt_line, bt_end_line)])
        if re.search(r"#\s*@bazel2gn:skip\b", span_txt):
            has_skip = True
        for rm in re.finditer(
            r"#\s*@bazel2gn:raw_attribute:\s*exclude_toolchain_tags\s*\+?=\s*\[([^\]]*)\]",
            span_txt,
        ):
            found.update(re.findall(r'"([^"]+)"', rm.group(1)))
    return found, has_skip


# Check whether a base GN target's `exclude_toolchain_tags` is satisfied by migrating
# a host binary or ffx subtool to a Bazel `*_binary_host_tool` / `ffx_tool` / `idk_ffx_tool`
# or `bazel_host_tool` / `bazel_ffx_tool`-wrapped binary rule (which builds only in
# `toolchain_variant.base` with `bazel_config = "host"` and copies the uninstrumented
# binary into variant toolchains), or by carrying all missing tags on the BUILD.bazel
# target via `exclude_toolchain_tags=<tag>` / `disable_instrumentation` /
# `@bazel2gn:raw_attribute` when the target is not generated as a convertible rule below
# the BAZEL2GN SENTINEL (e.g. `# @bazel2gn:skip`, `bazel_host_tool`, or full removal).
def is_host_tool_exclude_tags_exempt(
    name,
    tmpl,
    body,
    cur,
    after,
    new_targets,
    bt_rule,
    missing_tags,
    matched_bt=None,
    top_vars=None,
    bazel_lines=None,
    wrapped_bt=None,
):
    bz_tags, has_bz_skip = bazel_target_exclude_toolchain_tags(
        matched_bt, top_vars or {}, bazel_lines
    )
    if matched_bt and matched_bt[0] == "linux_resource":
        # linux_resource transitions to linux_starnix_* with instrumentation features disabled.
        bz_tags.add("instrumented")
    if wrapped_bt:
        w_tags, _ = bazel_target_exclude_toolchain_tags(
            wrapped_bt, top_vars or {}, bazel_lines
        )
        bz_tags |= w_tags
    non_generated_gn = (
        after is None
        or cur is None
        or cur[0]
        in (
            "bazel_host_tool",
            "bazel_py_host_tool",
            "bazel_ffx_tool",
            "group",
            "bazel_test_suite",
            "bazel_fuchsia_package",
        )
        or has_bz_skip
    )
    carried_in_bazel = bool(matched_bt) and not (missing_tags - bz_tags) and non_generated_gn
    after_code = re.sub(r"#[^\n]*", "", after) if after is not None else ""
    has_gn_bht = bool(
        after_code
        and re.search(
            r'\b(?:bazel_host_tool|bazel_py_host_tool|bazel_ffx_tool)\(\s*"[^"$]+"\s*\)',
            after_code,
        )
    )
    is_host_bin_migration = tmpl in HOST_BIN_GN_TEMPLATES and (
        bt_rule in BAZEL_HOST_TOOL_BINARY_RULES
        or (bt_rule in BAZEL_PLAIN_BINARY_RULES and has_gn_bht)
    )
    if not carried_in_bazel and not is_host_bin_migration:
        return False
    if after is not None:
        if not carried_in_bazel:
            if cur is not None and cur[0] not in (
                "bazel_host_tool",
                "bazel_py_host_tool",
                "bazel_ffx_tool",
                "group",
            ):
                return False
            if cur is not None and not has_gn_bht:
                return False
        if WITH_UNIT_TESTS.search(body):
            gn_tests = [
                (t_name, t_body)
                for t_name, (t_tmpl, _, t_body) in new_targets.items()
                if t_name in (f"{name}_test", f"{name}_bin_test")
                or t_tmpl == "rustc_test"
            ]
            if gn_tests and not any(
                not (
                    missing_tags
                    - gn_only_attrs(t_body, after).get("exclude_toolchain_tags", set())
                )
                for _, t_body in gn_tests
            ):
                return False
    return True


# Resolve a same-package GN target name referenced by `linux_resource` `src = "..."`.
def _resolve_linux_resource_src_target(body, pkg):
    cleaned = re.sub(r"#[^\n]*", "", body or "")
    m = re.search(r'(?<![\w.])src\s*=\s*"([^"]+)"', cleaned)
    if not m:
        return None
    raw = m.group(1).split("(", 1)[0].strip()
    if raw.startswith(":"):
        return raw[1:]
    if pkg and raw.startswith(f"//{pkg}:"):
        return raw[len(f"//{pkg}:") :]
    if pkg and raw == f"//{pkg}":
        return os.path.basename(pkg)
    return None


# Resolve a same-package inner binary target wrapped by `linux_resource(src = ...)`,
# `fx_packaged_binary(binary = ...)`, or `host_test(binary = ...)`.
def _resolve_bazel_wrapped_target(bt, pkg, bazel_targets, top_vars):
    if not bt or not bazel_targets:
        return None, None
    bt_rule, _, _, bt_kws = bt
    if bt_rule == "linux_resource":
        ref_attr = "src"
    elif bt_rule in ("fx_packaged_binary", "host_test"):
        ref_attr = "binary"
    else:
        return None, None
    for raw_lbl in eval_starlark(bt_kws.get(ref_attr), top_vars):
        if not isinstance(raw_lbl, str):
            continue
        lbl = raw_lbl[1:] if raw_lbl.startswith("@//") else raw_lbl
        ref_pkg, ref_name = resolve_bazel_target_ref(pkg, lbl)
        if ref_pkg == pkg and ref_name and ref_name in bazel_targets:
            return ref_name, bazel_targets[ref_name]
    return None, None


# Normalize a GN or Bazel label for parity comparisons (strip leading `@` and GN
# toolchain suffixes, expand same-package `:target` and implicit `//a/b` labels,
# and map third_party/rust_crates/vendor: to third_party/rust_crates:).
def _normalize_gn_bazel_label(label, pkg):
    s = (label or "").strip()
    if not s:
        return ""
    if s.startswith("@//"):
        s = s[1:]
    if "(" in s:
        s = s.split("(", 1)[0].strip()
    if s.startswith(":"):
        s = f"//{pkg}{s}" if pkg else s
    elif s.startswith("//"):
        body = s[2:].strip("/")
        if ":" not in body and body:
            s = f"//{body}:{os.path.basename(body)}"
    if s.startswith("//third_party/rust_crates/vendor:"):
        s = "//third_party/rust_crates:" + s[len("//third_party/rust_crates/vendor:") :]
    return s


GN_NON_COMPILED_BRIDGE_TEMPLATES = {
    "bazel_host_tool",
    "bazel_py_host_tool",
    "bazel_ffx_tool",
    "bazel_fuchsia_package",
    "bazel_test_suite",
    "group",
}


# Return True when the migrated target is no longer compiled in GN (Case 1 BUILD.gn
# deletion, or a Bazel package/host-tool cutover where neither the original target
# nor its matched/wrapped Bazel counterpart remains as a compiled GN target).
def _target_not_built_in_gn(cur, after, new_targets, matched_bt_name, wrapped_bt_name):
    if after is None:
        return True
    if cur is not None and cur[0] not in GN_NON_COMPILED_BRIDGE_TEMPLATES:
        return False
    for cand_name in (matched_bt_name, wrapped_bt_name):
        if cand_name and cand_name in new_targets:
            if new_targets[cand_name][0] not in GN_NON_COMPILED_BRIDGE_TEMPLATES:
                return False
    return True


# Check whether a GN-only attribute on a target no longer compiled in GN is already
# satisfied on its migrated BUILD.bazel target (or wrapped inner binary).
def _gn_only_attr_satisfied_in_bazel(
    attr, missing, pkg, matched_bt, wrapped_bt, top_vars
):
    if matched_bt is None:
        return False
    # Bazel binaries do not receive an implicit syslog backend dependency
    # (fx_cc_binary.disable_syslog_backend is unused in Bazel, for GN conversion only).
    if attr == "disable_syslog_backend":
        return True
    candidates = [bt for bt in (matched_bt, wrapped_bt) if bt is not None]
    if attr == "configs -=":
        carried = set()
        for _, _, _, bt_kws in candidates:
            for raw_val in eval_starlark(bt_kws.get("disable_build_flags"), top_vars):
                if isinstance(raw_val, str):
                    norm = _normalize_gn_bazel_label(raw_val, pkg)
                    if norm:
                        carried.add(norm)
        return all(_normalize_gn_bazel_label(m, pkg) in carried for m in missing)
    if attr == "assert_no_deps":
        carried = set()
        for _, _, _, bt_kws in candidates:
            for tag in eval_starlark(bt_kws.get("tags"), top_vars):
                if not isinstance(tag, str):
                    continue
                if tag.startswith(
                    ("assert_no_deps=", "assert_no_deps_current_toolchain=")
                ):
                    lbl = tag.split("=", 1)[1].strip()
                    norm = _normalize_gn_bazel_label(lbl, pkg)
                    if norm:
                        carried.add(norm)
        return all(_normalize_gn_bazel_label(m, pkg) in carried for m in missing)
    return False


findings = []
for pkg in sorted(d for d in dirs if d):
    findings.extend(check_undeclared_cc_local_headers(pkg))
    gn_rel = f"{pkg}/BUILD.gn"
    pkg_base = change_base
    before = git_show(change_base, gn_rel)
    now_path = os.path.join(workdir, gn_rel)
    after = open(now_path, encoding="utf-8").read() if os.path.isfile(now_path) else None
    if head_subj.startswith(MIGRATION_SUBJECT_PREFIXES):
        prev_gn = git_show("HEAD~1", gn_rel)
        if prev_gn and prev_gn != after and (
            not before
            or before == after
            or (
                "## BAZEL2GN SENTINEL" in before
                and "## BAZEL2GN SENTINEL" not in prev_gn
            )
        ):
            before = prev_gn
            pkg_base = "HEAD~1"
    if not before:
        continue
    new_targets = targets(after)
    before_targets = targets(before)
    before_top_lists = parse_gn_top_list_vars(before)
    bazel_rel = f"{pkg}/BUILD.bazel"
    bazel_path = os.path.join(workdir, bazel_rel)
    before_bazel_src = git(["show", f"{pkg_base}:{bazel_rel}"])
    if (
        before_bazel_src is not None
        and os.path.isfile(bazel_path)
        and head_subj.startswith(MIGRATION_SUBJECT_PREFIXES)
    ):
        try:
            cur_bz_src = open(bazel_path, encoding="utf-8").read()
        except OSError:
            cur_bz_src = None
        if before_bazel_src == cur_bz_src:
            prev_bz = git(["show", f"HEAD~1:{bazel_rel}"])
            if prev_bz is not None and prev_bz != cur_bz_src:
                before_bazel_src = prev_bz
    bazel_tree, bazel_lines, top_vars, bazel_targets, has_bazel_test_rule = (
        parse_bazel_package_targets(bazel_path, bazel_rel)
    )
    findings.extend(
        check_gn_conditions_with_host_tools(
            gn_rel, pkg, before, after, before_bz=before_bazel_src
        )
    )
    findings.extend(check_redundant_gn_host_tool_testonly_false(gn_rel, before, after))
    for name, (tmpl, line, body) in sorted(before_targets.items()):
        if tmpl == "config":
            continue
        old_attrs = gn_only_attrs(body, before)
        if not old_attrs:
            continue
        cur = new_targets.get(name)
        new_attrs = gn_only_attrs(cur[2], after) if cur else {}
        if cur is not None and cur[0] == "linux_resource":
            src_bin_name = _resolve_linux_resource_src_target(cur[2], pkg)
            if src_bin_name and src_bin_name in new_targets:
                for attr_k, attr_vals in gn_only_attrs(
                    new_targets[src_bin_name][2], after
                ).items():
                    new_attrs.setdefault(attr_k, set()).update(attr_vals)
        gn_top_for_match = (
            parse_gn_top_attrs(body, before_top_lists)
            if before_top_lists
            else parse_gn_top_attrs(body)
        )
        matched_bt_name, matched_bt = match_bazel_target_for_gn(
            name, gn_top_for_match, before_targets, bazel_targets, top_vars
        )
        matched_bt_rule = matched_bt[0] if matched_bt else None
        wrapped_bt_name, wrapped_bt = _resolve_bazel_wrapped_target(
            matched_bt, pkg, bazel_targets, top_vars
        )
        if (
            cur is None
            and matched_bt_name
            and matched_bt_name in new_targets
            and matched_bt_name in before_targets
            and before_targets[matched_bt_name][0] == "group"
            and re.search(
                r'"(?::|//' + re.escape(pkg) + r":)" + re.escape(name) + r'(?:\([^"]*\))?"',
                before_targets[matched_bt_name][2],
            )
        ):
            cur = new_targets[matched_bt_name]
            new_attrs = gn_only_attrs(cur[2], after)
        not_built_in_gn = _target_not_built_in_gn(
            cur, after, new_targets, matched_bt_name, wrapped_bt_name
        )
        lost = []
        for attr, vals in sorted(old_attrs.items()):
            missing = vals - new_attrs.get(attr, set())
            if missing and attr == "exclude_toolchain_tags" and tmpl in NO_EXCLUDE_TEMPLATES:
                continue
            if missing and attr == "exclude_toolchain_tags" and tmpl in TEST_ONLY_EXCLUDE_TEMPLATES:
                if not WITH_UNIT_TESTS.search(body):
                    continue
                if any(
                    not (missing - gn_only_attrs(t_body, after).get(attr, set()))
                    for t_name, (t_tmpl, _, t_body) in new_targets.items()
                    if t_name == f"{name}_test" or t_tmpl == "rustc_test"
                ):
                    continue
            if (
                missing
                and attr == "exclude_toolchain_tags"
                and is_host_tool_exclude_tags_exempt(
                    name,
                    tmpl,
                    body,
                    cur,
                    after,
                    new_targets,
                    matched_bt_rule,
                    missing,
                    matched_bt,
                    top_vars,
                    bazel_lines,
                    wrapped_bt=wrapped_bt,
                )
            ):
                continue
            if (
                missing
                and not_built_in_gn
                and matched_bt is not None
                and _gn_only_attr_satisfied_in_bazel(
                    attr, missing, pkg, matched_bt, wrapped_bt, top_vars
                )
            ):
                continue
            if missing:
                shown = ", ".join(f'"{v}"' for v in sorted(missing))
                lost.append(
                    f"`{attr}` ({shown})" if attr in LIST_ATTRS else f"`{attr} = {sorted(missing)[0]}`"
                )
        if not lost:
            continue
        where = (
            f"is now `{cur[0]}(\"{name}\")` without them"
            if cur
            else ("was removed from BUILD.gn" if after is not None else "lost them when BUILD.gn was deleted")
        )
        _emit(
            findings,
            "gn_only_attr_dropped",
            "error",
            gn_rel if after is not None else f"{pkg}/BUILD.bazel",
            cur[1] if cur else 1,
            (
                f'`{tmpl}("{name}")` in //{pkg} had GN-only attribute(s) {", ".join(lost)} at the change base '
                f"and {where}. No plain BUILD.bazel attribute carries them, so unless BUILD.bazel names them "
                "explicitly the generated GN target is built differently (e.g. linked with coverage/profile "
                "runtimes it cannot satisfy, its unit tests run in sanitizer builders they are excluded from, or "
                "its assert_no_deps restricts a different set of toolchains)."
            ),
            (
                f'Preferred: keep `{name}` generated by bazel2gn and name the attributes on its BUILD.bazel target, '
                "then re-run `fx bazel2gn`. Use the dedicated forms the checkout's build/tools/bazel2gn/README.md "
                'documents: `exclude_toolchain_tags = ["heapdump"]` on supported targets or '
                '`tags = ["exclude_toolchain_tags=heapdump"]` on supported Rust targets (and '
                "`rustc_library` only with Starlark `with_unit_tests = True`), "
                "`assert_no_deps=<label>` tags (with `# @bazel2gn:path_overwrite:<gn_label>($current_toolchain)` "
                "for toolchain-qualified labels), and on `fx_cc_binary` / `fx_cc_shared_library` / "
                "`fuchsia_cc_dso` `disable_instrumentation = True` "
                "(`exclude_toolchain_tags = [ \"instrumented\" ]`) / `disable_build_flags` (`configs -=`) / "
                "`disable_syslog_backend = True`. "
                "Only when bazel2gn has no dedicated form for that rule/value (e.g. `configs -=`, "
                "non-`instrumented` tags on unsupported rules, or `rustc_library` with raw-attribute "
                "`with_unit_tests`), stack `# @bazel2gn:raw_attribute:<GN line>` "
                "comments right above the target. For host tools "
                "and ffx subtools migrated to `*_binary_host_tool` / `ffx_tool` / `idk_ffx_tool` in BUILD.bazel and "
                "`bazel_host_tool` / `bazel_ffx_tool` (inside `if (is_host)`) in BUILD.gn, `exclude_toolchain_tags` "
                "on the host binary is satisfied automatically by building in `toolchain_variant.base`. See "
                "\"GN-only attributes on generated "
                "targets\" in the coder prompt. Alternative when even that cannot express "
                f'it: keep `{tmpl}("{name}")` hand-written above the BAZEL2GN SENTINEL of {gn_rel} with the original '
                "attributes and a comment saying why; mark the BUILD.bazel target `# @bazel2gn:skip` (it stays in "
                "Bazel, migration_sanity accepts the skip for such targets) with a comment naming why bazel2gn cannot "
                "generate it (e.g. `# bazel2gn cannot express <attribute>; hand-written above the GN sentinel.`, not "
                "\"kept/remains in GN\", which stale_gn_retention_comment_in_bazel rejects). If the target has `with_unit_tests`/"
                "`test_deps` or is a test binary, keep its GN test package in GN too (the Bazel fx_test would lose "
                "the toolchain-variant exclusion), and name the kept attributes in the CoderReport summary. Do not "
                "approximate them with copts/linkopts alone. For rustc_library/rustc_staticlib, exclude_toolchain_tags "
                "only reaches the with_unit_tests test: the library may be generated by bazel2gn if a hand-written GN "
                f"`{name}_test` above the sentinel keeps the same exclude_toolchain_tags."
            ),
        )

    if os.path.isfile(bazel_path):
        if bazel_tree is not None:
            after_top_lists = parse_gn_top_list_vars(after) if after else {}
            pkg_def_testonly = bazel_has_default_testonly(bazel_tree)
            before_bazel_src = git_show(change_base, bazel_rel)
            if (
                before_bazel_src is not None
                and os.path.isfile(bazel_path)
                and head_subj.startswith(MIGRATION_SUBJECT_PREFIXES)
            ):
                try:
                    cur_bz_src = open(bazel_path, encoding="utf-8").read()
                except OSError:
                    cur_bz_src = None
                if before_bazel_src == cur_bz_src:
                    prev_bz = git_show("HEAD~1", bazel_rel)
                    if prev_bz is not None and prev_bz != cur_bz_src:
                        before_bazel_src = prev_bz
            before_bazel_targets = {}
            before_pkg_def_testonly = False
            if before_bazel_src:
                try:
                    before_bz_tree = ast.parse(before_bazel_src, filename=bazel_rel)
                    before_pkg_def_testonly = bazel_has_default_testonly(before_bz_tree)
                    for stmt in before_bz_tree.body:
                        if isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call):
                            call = stmt.value
                            b_rule = call.func.id if isinstance(call.func, ast.Name) else None
                            if not b_rule:
                                continue
                            b_kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
                            tn_node = b_kws.get("name")
                            if isinstance(tn_node, ast.Constant) and isinstance(tn_node.value, str):
                                before_bazel_targets[tn_node.value] = (
                                    b_rule,
                                    call.lineno,
                                    getattr(call, "end_lineno", call.lineno),
                                    b_kws,
                                )
                except Exception:
                    pass
            has_after_sentinel = bool(
                after
                and (
                    pcl.has_sentinel(after)
                    if pcl is not None
                    else "## BAZEL2GN SENTINEL" in after
                )
            )
            findings.extend(
                check_test_args_parity(
                    pkg,
                    gn_rel,
                    bazel_rel,
                    before_targets,
                    new_targets,
                    bazel_targets,
                    top_vars,
                    bazel_lines,
                    before_top_lists,
                    after_top_lists,
                    has_gn_sentinel=has_after_sentinel,
                )
            )
            for name, (tmpl, gn_line, body) in sorted(before_targets.items()):
                gn_top = parse_gn_top_attrs(body)
                gn_top_expanded = (
                    parse_gn_top_attrs(body, before_top_lists)
                    if before_top_lists
                    else gn_top
                )
                bt_name, bt = match_bazel_target_for_gn(
                    name, gn_top_expanded, before_targets, bazel_targets, top_vars
                )
                if not bt:
                    continue
                bt_rule, bt_line, bt_end_line, bt_kws = bt
                cur_by_name = new_targets.get(name)
                cur_by_bt = new_targets.get(bt_name)
                if cur_by_bt and (
                    not cur_by_name or (cur_by_name[0] != tmpl and cur_by_bt[0] == tmpl)
                ):
                    cur = cur_by_bt
                    cur_name = bt_name
                else:
                    cur = cur_by_name or cur_by_bt
                    cur_name = name if cur_by_name else bt_name
                cur_top = parse_gn_top_attrs(cur[2], after_top_lists) if cur else None
                dropped_name = check_custom_output_or_crate_name_dropped(
                    pkg,
                    gn_rel,
                    bazel_rel,
                    name,
                    tmpl,
                    bt_rule,
                    bt_line,
                    gn_top,
                    cur,
                    cur_top,
                    bt_name=bt_name,
                    cur_name=cur_name,
                )
                if dropped_name:
                    findings.append(dropped_name)
                dropped_testonly = check_testonly_dropped_from_gn(
                    pkg,
                    gn_rel,
                    bazel_rel,
                    body,
                    bt_name,
                    bt_rule,
                    bt_line,
                    bt_kws,
                    pkg_def_testonly,
                    cur=cur,
                    before_bt=before_bazel_targets.get(bt_name),
                    before_pkg_default_testonly=before_pkg_def_testonly,
                    tmpl=tmpl,
                )
                if dropped_testonly:
                    findings.append(dropped_testonly)
            findings.extend(
                check_testonly_breaks_non_testonly_bazel_rdeps(
                    pkg,
                    gn_rel,
                    bazel_rel,
                    bazel_targets,
                    pkg_def_testonly,
                    before_bazel_targets,
                    before_pkg_def_testonly,
                )
            )
            findings.extend(
                check_fuchsia_toolchain_gn_output_name_cycle(
                    pkg,
                    gn_rel,
                    bazel_rel,
                    before,
                    after,
                    bazel_targets,
                    top_vars,
                    before_top_lists,
                    after_top_lists,
                    has_gn_sentinel=has_after_sentinel,
                )
            )

# Check for GN root_out_dir binary output_name collisions on migrated rustc_test targets
def check_rust_test_output_name_collision():
    for t_dir in sorted(d for d in dirs if d):
        gn_rel = f"{t_dir}/BUILD.gn"
        bz_rel = f"{t_dir}/BUILD.bazel"
        gn_abs = os.path.join(workdir, gn_rel)
        bz_abs = os.path.join(workdir, bz_rel)
        if not os.path.isfile(gn_abs) or not os.path.isfile(bz_abs):
            continue
        try:
            with open(gn_abs, "r", encoding="utf-8") as f:
                gn_content = f.read()
            with open(bz_abs, "r", encoding="utf-8") as f:
                bz_content = f.read()
        except OSError:
            continue

        sent_split = re.split(r"^##\s*BAZEL2GN SENTINEL[^\n]*\n", gn_content, maxsplit=1, flags=re.M)
        if len(sent_split) < 2:
            continue
        generated_gn = sent_split[1]
        gen_targets = targets(generated_gn)

        for t_name, (tmpl, _, body) in sorted(gen_targets.items()):
            if tmpl != "rustc_test":
                continue
            out_m = re.search(r'\b(?:output_name|name)\s*=\s*"([^"]+)"', body)
            out_name = out_m.group(1) if out_m else t_name.replace("-", "_")

            # Search other BUILD.gn files for targets producing the same root_out_dir binary
            if pcl is not None:
                grep_hits = pcl.git_grep_ws_files(
                    workdir,
                    ["-l", f'"{out_name}"', "--", ":(glob)**/BUILD.gn"],
                    git_root=git_root,
                    repo_prefix=repo_prefix,
                    timeout=15,
                )
                candidate_files = [p for p in grep_hits if p != gn_rel]
            else:
                try:
                    res = subprocess.run(
                        [
                            "git",
                            "-C",
                            git_root,
                            "grep",
                            "-l",
                            f'"{out_name}"',
                            "--",
                            ":(glob)**/BUILD.gn",
                        ],
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )
                    candidate_files = [
                        p.strip()
                        for p in res.stdout.splitlines()
                        if p.strip() and p.strip() != gn_rel
                    ]
                except Exception:
                    candidate_files = []

            colliding_file = None
            target_pat = re.compile(
                r'\b(?:test|executable|cc_test_executable|rustc_test|rustc_binary)\("'
                + re.escape(out_name)
                + r'"\)\s*\{([^}]*)\}'
            )
            for c_file in candidate_files:
                try:
                    with open(os.path.join(workdir, c_file), "r", encoding="utf-8") as cf:
                        c_text = cf.read()
                except OSError:
                    continue
                for cm in target_pat.finditer(c_text):
                    c_body = cm.group(1)
                    c_out = re.search(r'\b(?:output_name|name)\s*=\s*"([^"]+)"', c_body)
                    if not c_out or c_out.group(1) == out_name:
                        colliding_file = c_file
                        break
                if colliding_file:
                    break

            stem = t_name[:-5] if t_name.endswith("_test") else t_name
            lib_crate = None
            if not out_m and stem in gen_targets and gen_targets[stem][0] == "rustc_library":
                cm = re.search(r'\b(?:crate_name|name)\s*=\s*"([^"]+)"', gen_targets[stem][2])
                if cm and cm.group(1).replace("-", "_") != stem.replace("-", "_"):
                    lib_crate = cm.group(1).replace("-", "_")
            if not colliding_file and lib_crate:
                if pcl is not None:
                    lib_hits = pcl.git_grep_ws_files(
                        workdir,
                        ["-l", f'rustc_library("{stem}")', "--", ":(glob)**/BUILD.gn"],
                        git_root=git_root,
                        repo_prefix=repo_prefix,
                        timeout=15,
                    )
                    for p in lib_hits:
                        if p != gn_rel:
                            colliding_file = p
                            break
                else:
                    try:
                        lres = subprocess.run(
                            [
                                "git",
                                "-C",
                                git_root,
                                "grep",
                                "-l",
                                f'rustc_library("{stem}")',
                                "--",
                                ":(glob)**/BUILD.gn",
                            ],
                            capture_output=True,
                            text=True,
                            timeout=15,
                        )
                        for p in lres.stdout.splitlines():
                            if p.strip() and p.strip() != gn_rel:
                                colliding_file = p.strip()
                                break
                    except Exception:
                        pass

            if colliding_file:
                suggested_out = (
                    f"{lib_crate}_test" if lib_crate else f"{stem.replace('-', '_')}_lib_test"
                )
                line_no = 1
                bz_m = re.search(
                    r'name\s*=\s*"' + re.escape(t_name) + r'"', bz_content
                )
                if bz_m:
                    line_no = bz_content[: bz_m.start()].count("\n") + 1
                msg = (
                    f"Migrated rustc_test(\"{t_name}\") emits GN binary '{out_name}' "
                    f"in root_out_dir, which collides with '{colliding_file}' "
                    f"(GN ERROR: Duplicate output file: {out_name})."
                )
                rem = (
                    f"Set `crate_name = \"{suggested_out}\"` on `rustc_test(name = \"{t_name}\")` "
                    f"in '{bz_rel}' and re-run `fx bazel2gn -d {t_dir}` so the generated GN "
                    f"target emits `output_name = \"{suggested_out}\"`."
                )
                _emit(
                    findings,
                    "duplicate_gn_output_name",
                    "ERROR",
                    bz_rel,
                    line_no,
                    msg,
                    rem,
                )


check_rust_test_output_name_collision()


# Check that GN `disable_rustdoc = true` on Rust targets is preserved below
# `## BAZEL2GN SENTINEL` when `BUILD.gn` still defines the target in dual builds.
# In Case 1 (`BUILD.gn` deleted), Bazel Rust rules do not generate rustdoc by
# default, so no Bazel attribute is required.
DISABLE_RUSTDOC_TEMPLATES = {
    "rustc_library",
    "rustc_binary",
    "rustc_macro",
    "rustc_staticlib",
}
DISABLE_RUSTDOC_TRUE_RE = re.compile(r"(?<![\w.])disable_rustdoc\s*=\s*true\b")


def _collect_changed_gn_files_for_rustdoc():
    paths = set()
    for rel in git_ws_lines(["diff", "--name-only", change_base]):
        if rel == "BUILD.gn" or rel.endswith("/BUILD.gn"):
            paths.add(rel)
    raw_tdirs = os.environ.get("PLANTER_TARGET_DIRS", "") or target_dir
    for td in (
        pcl.parse_target_dirs(raw_tdirs, workdir)
        if pcl is not None
        else [d.strip().strip("/") for d in re.split(r"[\s,]+", raw_tdirs) if d.strip().strip("/")]
    ):
        paths.add(f"{td}/BUILD.gn")
    return sorted(paths)


def check_retained_gn_disable_rustdoc():
    for gn_rel in _collect_changed_gn_files_for_rustdoc():
        gn_abs = os.path.join(workdir, gn_rel)
        if not os.path.isfile(gn_abs):
            continue
        before_txt = git_show(change_base, gn_rel)
        if not before_txt or "disable_rustdoc" not in before_txt:
            continue
        try:
            after_txt = open(gn_abs, encoding="utf-8").read()
        except OSError:
            continue
        if "## BAZEL2GN SENTINEL" not in after_txt:
            continue
        above_after, below_after = after_txt.split("## BAZEL2GN SENTINEL", 1)
        before_targets = targets(before_txt)
        below_targets = targets(below_after)
        sentinel_lines = above_after.count("\n")
        pkg_dir = os.path.dirname(gn_rel)
        bz_rel = f"{pkg_dir}/BUILD.bazel" if pkg_dir else "BUILD.bazel"
        for tname, (btmpl, _, bbody) in sorted(before_targets.items()):
            if btmpl not in DISABLE_RUSTDOC_TEMPLATES:
                continue
            if not DISABLE_RUSTDOC_TRUE_RE.search(bbody):
                continue
            if tname not in below_targets:
                continue
            _, rel_line, abody = below_targets[tname]
            if DISABLE_RUSTDOC_TRUE_RE.search(abody):
                continue
            gn_line = sentinel_lines + rel_line
            attr_hint = (
                "set `gn_disable_rustdoc = True` on the `rustc_staticlib` target"
                if btmpl == "rustc_staticlib"
                else (
                    "add `# @bazel2gn:raw_attribute:disable_rustdoc = true` "
                    "(preceded by a brief `# ...` explanation comment) directly "
                    "above the target"
                )
            )
            msg = (
                f"Target `{tname}` in `{gn_rel}` had `disable_rustdoc = true` at "
                "the change base, but the `bazel2gn`-generated target below "
                "`## BAZEL2GN SENTINEL` drops `disable_rustdoc = true`, re-enabling "
                "GN rustdoc generation under `include_rustdoc`."
            )
            rem = (
                f"In `{bz_rel}`, {attr_hint} for `{tname}` and re-run `fx bazel2gn` "
                "so `disable_rustdoc = true` is preserved in `BUILD.gn`."
            )
            _emit(findings, "gn_only_attr_dropped", "error", gn_rel, gn_line, msg, rem)


check_retained_gn_disable_rustdoc()

deduped_findings = []
seen_keys = set()
for f in findings:
    key = (f["category"], f["file"], f["line"], f["message"])
    if key not in seen_keys:
        seen_keys.add(key)
        deduped_findings.append(f)

print(json.dumps(deduped_findings, indent=2))
PYEOF
