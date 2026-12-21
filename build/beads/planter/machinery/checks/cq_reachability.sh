#!/usr/bin/env bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

set -euo pipefail

# Deterministic check verifying that migrated targets and tests in BUILD.bazel /
# BUILD.gn remain reachable in the build & CQ graph:
# 1. Every test target (`*_test`, `fuchsia_unittest_package`, `fuchsia_test_package`)
#    in the migrated package must be wired into the package's `group("tests")`
#    (or referenced by a test package in the same BUILD file that is wired into
#    `tests`).
# 2. The package must be registered in a parent BUILD file so CQ builds it.
# 3. Every Bazel test that Fuchsia test runners can run (`fx_test`, `host_rustc_test`,
#    `host_go_test`, `host_py_test`, `host_cc_test`, `host_test`, `wrap_host_rust_test`, and the
#    `<name>_test` host test of `rustc_*(with_unit_tests = "host"|"both")` or
#    `with_host_unit_tests = True`) must be selected by the `tests` patterns of a GN
#    `bazel_test_suite` (`//pkg/...` or `//pkg:name`, minus `exclude_tests`) that a
#    reachable GN `group("tests")` references. Otherwise it is missing from tests.json and
#    neither `fx test` nor infra runs it. The GN copy bazel2gn generates for a dual-build
#    library's test runs the GN build of the test, not the Bazel one, so the Bazel test
#    needs to be selected too. A new
#    package `test_suite()` is flagged as unneeded (`unneeded_test_suite`).
# 4. Every Rust device test binary (`rustc_test`, or the `<name>_test` of
#    `rustc_*(with_unit_tests = "fuchsia"|"both")`) must be packaged by an
#    `fx_unittest_package` or an `fx_packaged_binary` (for an `fx_test`) in the same
#    BUILD.bazel, otherwise nothing runs it (`unpackaged_rust_device_test`).
#    Only runs when the checkout has `build/bazel/rules/testing/fx_test.bzl` (older
#    checkouts keep tests in GN).
# 5. The change must merge cleanly onto `origin/main` without rebase conflicts
#    (`git merge-tree --write-tree`) or leftover conflict markers so Gerrit CQ
#    (`checkout|jiri patch`) does not fail with `Failed to rebase`.
# 6. Every main-repository `//<pkg>:...` dependency referenced in a migrated or
#    modified `BUILD.bazel` must resolve to an existing `<pkg>/BUILD.bazel` or
#    `<pkg>/BUILD` package committed in git ancestry (`origin/main`, `HEAD~1`, or
#    `HEAD`), and any manual `Depends-on:` declaration in `/COMMIT_MSG` must follow
#    Fuchsia's trailer format (`Depends-on: [<host>:]I<40-hex>` in the final
#    paragraph) without dropping local stacked parent commits
#    (`malformed_depends_on_footer`, `unstacked_depends_on_commit`).

WORKDIR="${PLANTER_WORKDIR:-.}"
TARGET_DIR="${PLANTER_TARGET_DIR:-}"
TARGET_DIRS="${PLANTER_TARGET_DIRS:-$TARGET_DIR}"
CHANGE_BASE="${PLANTER_RESOLVED_CHANGE_BASE:-${PLANTER_CHANGE_BASE:-HEAD}}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

python3 - "$WORKDIR" "$TARGET_DIRS" "$CHANGE_BASE" "$SCRIPT_DIR" <<'PYEOF'
import ast
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

workdir = os.path.abspath(sys.argv[1])
raw_dirs = sys.argv[2]
change_base = sys.argv[3].strip() or "HEAD"
# Shared Fuchsia-incompatible external repository detection and remediation
# (planter_check_lib.py), also used by migration_sanity and build_verification.
if len(sys.argv) > 4 and sys.argv[4]:
    sys.path.insert(0, os.path.abspath(sys.argv[4]))
import planter_check_lib as pcl
import rdeps_lib as rl
target_dirs = pcl.with_overlaid_target_dirs(
    pcl.parse_target_dirs(raw_dirs, workdir)
)
git_root, repo_prefix = pcl.resolve_git_context(
    workdir, target_dirs=target_dirs or None
)

TEST_RULES = {
    "rustc_test",
    "fx_bootfs_test",
    "fx_test",
    "cc_test",
    "fx_cc_test_binary",
    "go_test",
    "golden_test",
    "driver_bind_bytecode_test",
    "emulator_go_test",
    "ffx_e2e_test",
    "host_go_test",
    "host_rustc_test",
    "python_host_test",
    "python_mobly_test",
    "fx_unittest_package",
    "fuchsia_unittest_package",
    "fuchsia_test_package",
}

FETCH_TTL_SECS = (
    60
    if os.environ.get("PLANTER_SKIP_BUILD", "").strip() in ("1", "true")
    else 15
)

findings = []

# Internal time budget. All repository lookups are batched and cached, so even changes touching
# dozens of packages finish in well under a minute; the budget only guards against a future
# regression hanging the fleet. Running out of time never passes the change: the findings
# gathered so far are printed together with a blocking check_execution_error finding and the
# script exits non-zero.
try:
    TIME_BUDGET_SECS = int(os.environ.get("PLANTER_CQ_REACHABILITY_TIMEOUT", "900"))
except ValueError:
    TIME_BUDGET_SECS = 900


def _on_time_budget_exceeded(signum, frame):
    import signal as _signal

    _signal.signal(_signal.SIGALRM, _signal.SIG_IGN)
    out = list(findings)
    out.append({
        "source": "cq_reachability",
        "category": "check_execution_error",
        "severity": "error",
        "file": "",
        "line": 0,
        "message": (
            f"cq_reachability did not finish within its {TIME_BUDGET_SECS}s time budget "
            f"(stopped at line {frame.f_lineno if frame else '?'} of the embedded script), so "
            "CQ reachability of the change was not fully verified."
        ),
        "remediation": (
            "This is a machinery problem, not a problem with the change: report it as machinery "
            "friction. Do not dispute or work around it; re-run the check after the machinery is "
            "fixed (PLANTER_CQ_REACHABILITY_TIMEOUT=<secs> raises the budget)."
        ),
    })
    try:
        sys.stdout.write(json.dumps(out, indent=2) + "\n")
        sys.stdout.flush()
    finally:
        os._exit(3)


if TIME_BUDGET_SECS > 0:
    import signal

    signal.signal(signal.SIGALRM, _on_time_budget_exceeded)
    signal.alarm(TIME_BUDGET_SECS)

DEVICE_TEST_RULES = pcl.DEVICE_TEST_RULES
HOST_TEST_RULES = pcl.HOST_TEST_RULES
RUST_TEST_OWNERS = {"rustc_library", "rustc_binary", "rustc_proc_macro"}
# Checkouts without fx_test keep tests in GN (the old path): skip the export check there.
FX_TEST_AVAILABLE = os.path.isfile(os.path.join(workdir, "build/bazel/rules/testing/fx_test.bzl"))
SENTINEL_RE = re.compile(r"^##\s*BAZEL2GN SENTINEL|#LOCAL_BAZEL_BUILD_SENTINEL", re.M)
SUITE_RE = re.compile(r'\bbazel_test_suite\(\s*"([^"]+)"\s*\)\s*\{')


def bazel_strings(node):
    if isinstance(node, (ast.List, ast.Tuple)):
        return [e.value for e in node.elts if isinstance(e, ast.Constant) and isinstance(e.value, str)]
    return []


def is_true(node):
    return isinstance(node, ast.Constant) and node.value is True


def unit_test_envs(kws):
    """Environments (subset of {"fuchsia", "host"}) of the unit tests of a rustc_* target."""
    if is_true(kws.get("with_host_unit_tests")):
        return {"host"}
    v = kws.get("with_unit_tests")
    if isinstance(v, ast.Constant):
        return {"fuchsia": {"fuchsia"}, "host": {"host"}, "both": {"fuchsia", "host"}}.get(v.value, set())
    return set()


def split_label(label, pkg):
    """(package, name) of a Bazel label written in package pkg; None for other repositories."""
    label = re.sub(r"^@@?//", "//", label.strip())
    if label.startswith("@"):
        return None
    if label.startswith("//"):
        path, _, name = label[2:].partition(":")
        path = path.strip("/")
        return path, name or os.path.basename(path)
    return pkg, label.lstrip(":")


def local_name(label, pkg):
    parts = split_label(label, pkg)
    return parts[1] if parts and parts[0] == pkg else None


def gn_code(text):
    """Blanks out GN comments (outside strings) without moving offsets."""
    return re.sub(r'("(?:\\.|[^"\\])*")|#[^\n]*', lambda m: m.group(1) or " " * len(m.group(0)), text)


# Check whether a GN test package/component packages a test binary from pkg_dir.
def _pre_sentinel_packages_test_bin(
    raw_gn, pkg_dir, rel_from_anc, bin_name, allow_post_sentinel=False
):
    if not raw_gn:
        return False
    m_sent = SENTINEL_RE.search(raw_gn)
    scan_txt = raw_gn if allow_post_sentinel else (raw_gn[: m_sent.start()] if m_sent else raw_gn)
    pre_clean = gn_code(scan_txt)
    if not re.search(
        r"\b(?:bootfs_test|fuchsia_test_package|fuchsia_unittest_package|"
        r"fuchsia_test_component|fuchsia_unittest_component|"
        r"fuchsia_test_component_with_expectations|"
        r"fuchsia_test_with_expectations_package)\s*\(",
        pre_clean,
    ):
        return False
    prefixes = [f"//{pkg_dir}:"]
    if not rel_from_anc:
        prefixes.append(":")
        if os.path.basename(pkg_dir) == bin_name:
            prefixes.append(f"//{pkg_dir}")
    else:
        prefixes.append(f"{rel_from_anc}:")
        prefixes.append(f"./{rel_from_anc}:")
        if os.path.basename(pkg_dir) == bin_name:
            prefixes.append(rel_from_anc)
            prefixes.append(f"./{rel_from_anc}")
            prefixes.append(f"//{pkg_dir}")
    for pref in prefixes:
        if pref.endswith(":"):
            pat = r'"' + re.escape(pref) + re.escape(bin_name) + r'(?:\([^"]*\))?"'
        else:
            pat = r'"' + re.escape(pref) + r'(?:\([^"]*\))?"'
        if re.search(pat, pre_clean):
            return True
    if not rel_from_anc and "$" in pre_clean:
        return bin_name in pcl.expand_gn_local_label_refs(
            pre_clean, pkg_dir=pkg_dir, workdir=workdir
        )
    return False


# Check whether a cross-package BUILD.bazel packages //pkg_dir:bin_name.
def _cross_bazel_packages_test_bin(cross_dir, pkg_dir, bin_name):
    cross_bz = os.path.join(workdir, cross_dir, "BUILD.bazel")
    if not os.path.isfile(cross_bz):
        return False
    try:
        with open(cross_bz, "r", encoding="utf-8") as fh:
            bz_txt = fh.read()
    except OSError:
        return False
    if not re.search(
        r"\b(?:fx_bootfs_test|fx_unittest_package|fx_packaged_binary|"
        r"fx_test_component|fx_unittest_component|fx_component)\s*\(",
        bz_txt,
    ):
        return False
    clean_pkg = pkg_dir.strip("/")
    lbl_re = r'"//' + re.escape(clean_pkg) + r":" + re.escape(bin_name) + r'"'
    if bin_name == os.path.basename(clean_pkg):
        lbl_re += r'|"//' + re.escape(clean_pkg) + r'"'
    return bool(re.search(lbl_re, bz_txt))


# Collect cross-package directories (explicit visibility targets, ancestors, and siblings)
# whose BUILD.gn or BUILD.bazel may reference or package a target from pkg_dir.
def _collect_cross_pkg_gn_dirs(pkg_dir):
    clean_pkg = pkg_dir.strip("/")
    cands = []
    bz_path = os.path.join(workdir, clean_pkg, "BUILD.bazel")
    if os.path.isfile(bz_path):
        try:
            with open(bz_path, "r", encoding="utf-8") as bf:
                bz_txt = bf.read()
            for m in re.finditer(r'"//([A-Za-z0-9_./-]+)(?::[^"]*)?"', bz_txt):
                vp = m.group(1).strip("/")
                if vp and vp != clean_pkg and not vp.startswith("visibility"):
                    cands.append(vp)
        except OSError:
            pass
    parent_dir = os.path.dirname(clean_pkg)
    parent_abs = os.path.join(workdir, parent_dir) if parent_dir else ""
    if parent_abs and os.path.isdir(parent_abs):
        try:
            for entry in sorted(os.listdir(parent_abs)):
                if entry.startswith("."):
                    continue
                sub = f"{parent_dir}/{entry}" if parent_dir else entry
                if sub != clean_pkg and (
                    os.path.isfile(os.path.join(workdir, sub, "BUILD.gn"))
                    or os.path.isfile(os.path.join(workdir, sub, "BUILD.bazel"))
                ):
                    cands.append(sub)
        except OSError:
            pass
    return list(dict.fromkeys(cands))


# Check whether a cross-package BUILD.gn or BUILD.bazel references //pkg_dir:target_name.
def _is_referenced_by_cross_pkg_gn(pkg_dir, target_name):
    clean_pkg = pkg_dir.strip("/")
    lbl_re = (
        r'"//' + re.escape(clean_pkg) + r":" + re.escape(target_name) + r'(?:\(|")'
    )
    if target_name == os.path.basename(clean_pkg):
        lbl_re += r'|"//' + re.escape(clean_pkg) + r'(?:\(|")'
    for cross_dir in _collect_cross_pkg_gn_dirs(clean_pkg):
        cross_code = strip_bazel_test_suites(
            read_gn(os.path.join(cross_dir, "BUILD.gn"))
        )
        if cross_code and re.search(lbl_re, cross_code):
            return True
        if _cross_bazel_packages_test_bin(cross_dir, clean_pkg, target_name):
            return True
    return False


# Check whether any .gni template imported and invoked by raw_gn packages bin_name.
def _imported_gni_packages_test_bin(
    raw_gn, gn_dir, pkg_dir, bin_name, allow_post_sentinel=False
):
    if not raw_gn:
        return False
    m_sent = SENTINEL_RE.search(raw_gn)
    scan_txt = (
        raw_gn
        if allow_post_sentinel
        else (raw_gn[: m_sent.start()] if m_sent else raw_gn)
    )
    gn_clean = gn_code(scan_txt)
    for imp in re.findall(r'\bimport\s*\(\s*"([^"]+\.gni)"\s*\)', gn_clean):
        if imp.startswith("//"):
            imp_rel = imp[2:].lstrip("/")
        else:
            imp_rel = os.path.normpath(os.path.join(gn_dir, imp)).replace("\\", "/")
        if imp_rel.startswith(("build/", "out/")):
            continue
        imp_abs = os.path.join(workdir, imp_rel)
        if not os.path.isfile(imp_abs):
            continue
        try:
            with open(imp_abs, "r", encoding="utf-8") as fh:
                gni_raw = fh.read()
        except OSError:
            continue
        gni_clean = gn_code(gni_raw)
        tmpls = re.findall(r'\btemplate\s*\(\s*"([A-Za-z0-9_.-]+)"\s*\)', gni_clean)
        if tmpls and not any(
            re.search(r"\b" + re.escape(t) + r"\s*\(", gn_clean) for t in tmpls
        ):
            continue
        gni_dir = os.path.dirname(imp_rel).strip("/")
        rel_from_gni = "" if gni_dir == pkg_dir else os.path.relpath(pkg_dir, gni_dir)
        if _pre_sentinel_packages_test_bin(
            gni_raw, pkg_dir, rel_from_gni, bin_name, allow_post_sentinel=True
        ):
            return True
    return False


# Check whether a device test binary is packaged in local GN, ancestor GN/Bazel, or cross-pkg GN/Bazel.
def is_packaged_by_kept_gn_test_package(gn_text, pkg_dir, bin_name):
    clean_pkg = pkg_dir.strip("/")
    if _pre_sentinel_packages_test_bin(gn_text, clean_pkg, "", bin_name):
        return True
    if _imported_gni_packages_test_bin(gn_text, clean_pkg, clean_pkg, bin_name):
        return True
    anc = os.path.dirname(clean_pkg)
    while anc:
        anc_gn = os.path.join(workdir, anc, "BUILD.gn")
        if os.path.isfile(anc_gn):
            try:
                with open(anc_gn, "r", encoding="utf-8") as fh:
                    anc_raw = fh.read()
            except OSError:
                anc_raw = ""
            rel_sub = os.path.relpath(clean_pkg, anc)
            if _pre_sentinel_packages_test_bin(
                anc_raw, clean_pkg, rel_sub, bin_name, allow_post_sentinel=True
            ):
                return True
            if _imported_gni_packages_test_bin(
                anc_raw, anc, clean_pkg, bin_name, allow_post_sentinel=True
            ):
                return True
        if _cross_bazel_packages_test_bin(anc, clean_pkg, bin_name):
            return True
        next_anc = os.path.dirname(anc)
        if next_anc == anc:
            break
        anc = next_anc
    for cross_dir in _collect_cross_pkg_gn_dirs(clean_pkg):
        cross_gn = os.path.join(workdir, cross_dir, "BUILD.gn")
        if os.path.isfile(cross_gn):
            try:
                with open(cross_gn, "r", encoding="utf-8") as fh:
                    cross_raw = fh.read()
            except OSError:
                cross_raw = ""
            if _pre_sentinel_packages_test_bin(
                cross_raw, clean_pkg, "", bin_name, allow_post_sentinel=True
            ):
                return True
            if _imported_gni_packages_test_bin(
                cross_raw, cross_dir, clean_pkg, bin_name, allow_post_sentinel=True
            ):
                return True
        if _cross_bazel_packages_test_bin(cross_dir, clean_pkg, bin_name):
            return True
    return False


def closing(code, i):
    depth, in_str = 0, False
    while i < len(code):
        c = code[i]
        if in_str:
            if c == "\\":
                i += 2
                continue
            in_str = c != '"'
        elif c == '"':
            in_str = True
        elif c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return len(code)


_gn_cache = {}


def read_gn(rel):
    if rel not in _gn_cache:
        try:
            with open(os.path.join(workdir, rel), "r", encoding="utf-8") as f:
                _gn_cache[rel] = gn_code(f.read())
        except Exception:
            _gn_cache[rel] = ""
    return _gn_cache[rel]


# Blank bazel_test_suite blocks so GN label dependency checks ignore test patterns.
def strip_bazel_test_suites(code):
    out = list(code)
    for m in SUITE_RE.finditer(code):
        end = closing(code, m.end() - 1)
        for idx in range(m.start(), min(end + 1, len(out))):
            if out[idx] != "\n":
                out[idx] = " "
    return "".join(out)


# Blank bazel_test_suite blocks, GN target/template declaration headers
# (e.g. `group("tests") {`), non-dep allowlists, and scalar artifact-name
# attributes so relative subdirectory checks only match real GN dependencies.
def gn_dep_code(code):
    if not code:
        return ""
    cleaned = strip_bazel_test_suites(code)
    cleaned = re.sub(
        r'(\b[A-Za-z_]\w*\s*\(\s*")([^"]*)("\s*\)\s*\{)',
        lambda m: m.group(1) + re.sub(r"[^\n]", " ", m.group(2)) + m.group(3),
        cleaned,
    )
    cleaned = re.sub(
        r"\b(?:visibility|assert_no_deps|_?excluded_[A-Za-z0-9_]*)\s*\+?=\s*\[[^\]]*\]",
        lambda m: re.sub(r"[^\n]", " ", m.group(0)),
        cleaned,
        flags=re.DOTALL,
    )
    cleaned = re.sub(
        r'(\b(?:output_name|package_name|component_name|crate_name|'
        r'binary_name|library_name|test_component_name|sdk_name)\s*=\s*")([^"]*)(")',
        lambda m: m.group(1) + re.sub(r"[^\n]", " ", m.group(2)) + m.group(3),
        cleaned,
    )
    return cleaned


def gn_target_ref_re(pkg_dir, target_name, rel_from_anc=None):
    """Regex matching a GN dependency label referencing //pkg_dir:target_name."""
    prefixes = [f"//{pkg_dir}"]
    if rel_from_anc:
        prefixes.append(rel_from_anc)
    alt = "|".join(re.escape(p) for p in prefixes)
    pat = r'"(?:' + alt + r"):" + re.escape(target_name) + r'(?:\([^"]*\))?"'
    if pkg_dir and target_name == os.path.basename(pkg_dir):
        pat += r'|"(?:' + alt + r')(?:\([^"]*\))?"'
    return re.compile(pat)


def direct_gn_callers(pkg_dir, target_name):
    """Return ancestor directories whose BUILD.gn references //pkg_dir:target_name."""
    if not pkg_dir:
        return []
    callers = []
    anc = os.path.dirname(pkg_dir)
    while True:
        anc_rel = os.path.join(anc, "BUILD.gn") if anc else "BUILD.gn"
        anc_code = gn_dep_code(read_gn(anc_rel))
        if anc_code:
            rel_from_anc = os.path.relpath(pkg_dir, anc) if anc else pkg_dir
            if gn_target_ref_re(pkg_dir, target_name, rel_from_anc).search(anc_code):
                callers.append(anc)
        if not anc:
            break
        anc = os.path.dirname(anc)
    return sorted(set(callers))


def gn_block(code, template, name):
    m = re.search(r"\b" + re.escape(template) + r'\(\s*"' + re.escape(name) + r'"\s*\)\s*\{', code)
    return code[m.end() : closing(code, m.end() - 1)] if m else ""


def refs_local(code, d, name):
    prefix = f"(?://{re.escape(d)})?:" if d else ":"
    return bool(re.search(r'"' + prefix + re.escape(name) + r'(?:\([^"]*\))?"', code))


def refs_from_parent(parent_code, d, name):
    if not parent_code or not d:
        return False
    base = os.path.basename(d)
    pat = r'"(?://' + re.escape(d) + r"|" + re.escape(base) + r"):" + re.escape(name) + r'(?:\([^"]*\))?"'
    return bool(re.search(pat, parent_code))


ROOT_TEST_GROUPS = {
    "tests",
    "host_tests",
    "target_tests",
    "hermetic_tests",
    "non_hermetic_tests",
    "e2e_tests",
    "tests_no_e2e",
    "functional_tests",
    "unit_tests",
}
GN_TESTS_ROOT_RE = re.compile(
    r'\b(?:group|standardized_test_groups)\(\s*"tests"\s*\)'
)
GN_GROUP_OR_STD_TEST_GROUPS_RE = re.compile(
    r'\b(group|standardized_test_groups)\(\s*"([^"]+)"\s*\)\s*\{'
)


def _local_suite_wrappers(code, d, suite):
    """Return local target names in code that are suite or transitively include it."""
    groups = {}
    std_roots = set()
    for m in GN_GROUP_OR_STD_TEST_GROUPS_RE.finditer(code):
        tmpl, g_name = m.group(1), m.group(2)
        body = code[m.end() : closing(code, m.end() - 1)]
        groups[g_name] = groups.get(g_name, "") + "\n" + body
        if tmpl == "standardized_test_groups":
            std_roots.add(g_name)
    wrappers = [suite]
    seen = {suite}
    changed = True
    while changed:
        changed = False
        for g_name, body in groups.items():
            if g_name not in seen and any(refs_local(body, d, t) for t in wrappers):
                seen.add(g_name)
                wrappers.append(g_name)
                changed = True
    return wrappers, std_roots


# Check whether a GN `bazel_test_suite` is wired into a root test group (`group("tests")`,
# `standardized_test_groups(...)`, or a standard root group such as `host_tests`/`hermetic_tests`),
# either directly, via intermediate local groups, or from an ancestor `BUILD.gn`.
def suite_is_wired(gn_rel, suite):
    if suite in ROOT_TEST_GROUPS:
        return True
    d = os.path.dirname(gn_rel)
    wrappers, std_roots = _local_suite_wrappers(read_gn(gn_rel), d, suite)
    if any(t in ROOT_TEST_GROUPS or t in std_roots for t in wrappers):
        return True
    return bool(d and any(direct_gn_callers(d, t) for t in wrappers))


def pattern_group_is_wired(group):
    """Whether tests that a GN pattern group selects reach tests.json.

    A `bazel_test_suite()` (or a local group wrapping it) may also be wired from
    far away (e.g. a bundle .gni or non-ancestor BUILD.gn), so any other GN file
    referencing its label or a local wrapper group counts too.
    """
    if suite_is_wired(group.gn_file, group.name):
        return True
    if not group.gn_dir:
        return False
    wrappers, _ = _local_suite_wrappers(read_gn(group.gn_file), group.gn_dir, group.name)
    ref_res = [gn_target_ref_re(group.gn_dir, t) for t in wrappers]
    for rel in _gn_files_mentioning(group.gn_dir):
        if rel == group.gn_file:
            continue
        dep_code = gn_dep_code(read_gn(rel))
        if dep_code and any(r.search(dep_code) for r in ref_res):
            return True
    return False


_bazel_test_rules_cache = {}


def bazel_test_rule_info(pkg, t_name):
    """(rule name, tagged "manual", test_kind) of target t_name in pkg/BUILD.bazel.

    The rule is None for names that no call in the file declares, such as the
    `<name>_test` targets that `rustc_library(with_unit_tests = ...)` generates.
    """
    if pkg not in _bazel_test_rules_cache:
        info = {}
        try:
            with open(os.path.join(workdir, pkg, "BUILD.bazel"), encoding="utf-8") as f:
                tree = ast.parse(f.read())
        except (OSError, SyntaxError, ValueError):
            tree = None
        for node in ast.walk(tree) if tree is not None else ():
            if not isinstance(node, ast.Call):
                continue
            func = node.func
            rule = func.id if isinstance(func, ast.Name) else getattr(func, "attr", "")
            kws = {kw.arg: kw.value for kw in node.keywords if kw.arg}
            name_v = kws.get("name")
            if isinstance(name_v, ast.Constant) and isinstance(name_v.value, str):
                tags_v = kws.get("tags")
                envs_v = kws.get("environments")
                info[name_v.value] = (
                    rule,
                    pcl.bazel_ast_has_tag(tags_v, "manual")
                    and skips_patterns_when_manual(rule),
                    pcl.bazel_test_kind(rule, tags_v, envs_v, workdir=workdir),
                )
                if rule in ("rustc_library", "rustc_binary", "rustc_proc_macro"):
                    w_host = kws.get("with_host_unit_tests")
                    w_ut = kws.get("with_unit_tests")
                    if (isinstance(w_host, ast.Constant) and w_host.value is True) or (
                        isinstance(w_ut, ast.Constant) and w_ut.value in ("host", "both")
                    ):
                        info.setdefault(f"{name_v.value}_test", (None, False, "host"))
        _bazel_test_rules_cache[pkg] = info
    return _bazel_test_rules_cache[pkg].get(t_name, (None, False, None))


def skips_patterns_when_manual(rule):
    """Whether a "manual" tag on a target of this rule keeps patterns from selecting it.

    Some host test macros don't pass `tags` on to their `host_test()`, so "manual"
    on them only hides their private targets. Non-test rules are never selected.
    """
    return rule in pcl.MANUAL_TAG_FORWARDING_TEST_RULES or not is_pattern_discoverable_rule(
        rule
    )


def is_pattern_discoverable_rule(rule):
    """Whether `bazel_test_suite()` patterns can find a target of this rule.

    `fx gen` only discovers `fx_test`, `fx_bootfs_test`, and `host_test` rule
    kinds, which these macros produce. Unknown (macro-generated) targets get
    the benefit of the doubt.
    """
    return rule is None or rule in DEVICE_TEST_RULES | HOST_TEST_RULES


def test_pattern_selection(pkg, t_name, groups=None, test_kind=None):
    """(selecting, excluding) GN pattern groups for the Bazel test //pkg:t_name."""
    rule, manual, info_kind = bazel_test_rule_info(pkg, t_name)
    if not is_pattern_discoverable_rule(rule):
        return [], []
    if groups is None:
        groups = pcl.find_bazel_test_pattern_groups(workdir)
    effective_kind = test_kind if test_kind is not None else info_kind
    return pcl.bazel_test_selection(
        groups, f"//{pkg}:{t_name}", manual=manual, test_kind=effective_kind
    )


def test_selection_hint(td, ignore_gn_file=None, test_kind=None):
    """Remediation text for getting a new Bazel test in //td into tests.json.

    `ignore_gn_file` skips suites in that file, for when they are the problem.
    `test_kind` restricts candidate suites to those whose `test_kinds` selects
    that kind (`"bootfs"`, `"device"`, `"host"`, or `"e2e"`).
    """
    group = pcl.nearest_bazel_test_suite_for_package(
        [
            g
            for g in pcl.find_bazel_test_pattern_groups(workdir)
            if g.gn_file != ignore_gn_file
        ],
        td,
        test_kind=test_kind,
    )
    no_wiring = "no `test_suite()` or `visibility` is needed"
    probe = f"//{td}:_"
    if group is not None and any(
        pcl.bazel_test_pattern_matches(p, probe) for p in group.tests
    ) and not any(pcl.bazel_test_pattern_matches(p, probe) for p in group.exclude_tests):
        if test_kind == "e2e":
            return (
                f"the `tests` patterns of `bazel_test_suite(\"{group.name}\")` in "
                f"'{group.gn_file}' (with `test_kinds` including `\"e2e\"`) find the "
                f"test as long as it isn't tagged \"manual\" ({no_wiring}; parent area "
                "suites with default `test_kinds` already skip E2E tests, so no "
                "`exclude_tests` entry is needed there)"
            )
        return (
            f"the `tests` patterns of `bazel_test_suite(\"{group.name}\")` in "
            f"'{group.gn_file}' find the test as long as it isn't tagged \"manual\" "
            f"({no_wiring}; to opt a test out, list it in `exclude_tests`, because "
            "macros such as `host_cc_test` ignore a \"manual\" tag)"
        )
    if group is not None:
        if test_kind == "e2e":
            return (
                f"add `\"//{td}/...\"` (or the test label, in sorted order) to `tests` of "
                f"`bazel_test_suite(\"{group.name}\")` in '{group.gn_file}' "
                f"(which sets `test_kinds = [ \"e2e\" ]`; {no_wiring}, and parent area "
                "suites with default `test_kinds` already skip E2E tests so no "
                "`exclude_tests` entry is needed there)"
            )
        if test_kind == "bootfs":
            return (
                f"add the `fx_bootfs_test()` label (in sorted order) to `tests` of "
                f"`bazel_test_suite(\"{group.name}\")` in '{group.gn_file}' "
                f"({no_wiring}; if the area suite sets `test_kinds = [ \"device\", \"host\" ]`, "
                "no `exclude_tests` entry is needed there)"
            )
        return (
            f"add `\"//{td}/...\"` (in sorted order) to `tests` of "
            f"`bazel_test_suite(\"{group.name}\")` in '{group.gn_file}' ({no_wiring})"
        )
    if test_kind == "e2e":
        return (
            "area suites with default `test_kinds` (`[ \"bootfs\", \"device\", \"host\" ]`) "
            "already skip E2E tests (`\"fuchsia:e2e\"`), so do not add the test to a parent "
            "suite's `exclude_tests` (which fails `fx gen`); instead add a "
            "`bazel_test_suite()` with `test_kinds = [ \"e2e\" ]` where the GN E2E tests "
            "live (such as `:e2e_tests` or a `product_bundle_test_group()`, never under a "
            "`no_e2e` group because `\"e2e\"` adds `//build/bazel:e2e_test_marker` in "
            "`e2e_test_libs`)"
        )
    if test_kind == "bootfs":
        return (
            "BootFS tests only run in bringup `*_with_tests` builds: add the "
            "`fx_bootfs_test()` label to an ancestor `bazel_test_suite()` with "
            "`test_kinds = [ \"bootfs\" ]` wired from `//src/bringup/tests:bootfs-tests` "
            "(and omit any `exclude_tests` entry in area suites whose `test_kinds` "
            "already excludes `\"bootfs\"`, such as `test_kinds = [ \"device\", \"host\" ]`)"
        )
    return (
        f"don't add a `test_suite()` or guess an area directory: no "
        f"`bazel_test_suite()` with `tests` patterns exists in `//{td}` or its "
        "ancestors, so ask which area should hold one instead of inventing an area "
        "boundary: in an interactive session, ask the user; otherwise report the "
        "`unexported_bazel_test` finding in `CoderReport.disputed_findings` and "
        "`summary`, asking the reviewer which "
        "area `BUILD.gn` should hold `bazel_test_suite(\"bazel_tests\") { tests = "
        "[ \"//<area>/...\" ] }` (added to its `group(\"tests\")`), and suggesting "
        "asking a member of //build/bazel/BAZEL_OWNERS if they don't know"
    )


def has_child_bazel_package(pkg):
    """Whether any directory below pkg has a BUILD.bazel (tracked or new)."""
    if pkg:
        repo_pkg = pcl.to_repo_path(pkg, repo_prefix)
        if repo_pkg is None:
            return False
        pat = f"{repo_pkg}/*/BUILD.bazel" if repo_pkg else "*/BUILD.bazel"
    else:
        pat = "*/BUILD.bazel"
    return bool(
        git_lines(["ls-files", "-co", "--exclude-standard", "--", pat])
    )


def selects_only_own_package(entry, pkg):
    """Whether a `tests` entry selects tests in pkg alone."""
    entry = re.sub(r"^@@?//", "//", entry.strip())
    if entry.endswith("/..."):
        return entry == f"//{pkg}/..." and not has_child_bazel_package(pkg)
    return entry.split(":", 1)[0] == f"//{pkg}"


GN_TARGET_DECL_RE = re.compile(
    r'\b(?!(?:template|set_defaults)\b)[A-Za-z_]\w*\s*\(\s*"([^"]+)"\s*\)\s*\{'
)


# Return the set of GN target names declared in comment-stripped GN text.
def _gn_declared_target_names(gn_clean_code):
    return set(GN_TARGET_DECL_RE.findall(gn_clean_code or ""))


# Check whether a same-package GN block references local target `name`.
def _refs_local_or_default(body, pkg_dir, name):
    if refs_local(body, pkg_dir, name):
        return True
    if pkg_dir and name == os.path.basename(pkg_dir):
        return bool(
            re.search(r'"//' + re.escape(pkg_dir) + r'(?:\([^"]*\))?"', body)
        )
    return False


# Collect `target_name` plus same-package groups that transitively depend on it.
def _local_forwarding_group_targets(gn_clean_code, pkg_dir, target_name):
    groups = {}
    for m in GN_GROUP_OR_STD_TEST_GROUPS_RE.finditer(gn_clean_code):
        g_name = m.group(2)
        body = gn_clean_code[m.end() : closing(gn_clean_code, m.end() - 1)]
        groups[g_name] = groups.get(g_name, "") + "\n" + body
    reached = {target_name}
    changed = True
    while changed:
        changed = False
        for g_name, body in groups.items():
            if g_name in reached:
                continue
            if any(_refs_local_or_default(body, pkg_dir, t) for t in reached):
                reached.add(g_name)
                changed = True
    return reached


# Remove root test aggregation groups (`group("tests")`, `standardized_test_groups`, etc.)
# from comment-stripped GN code so only custom/non-root callers remain.
def _strip_gn_root_test_groups(gn_clean_code):
    parts = []
    pos = 0
    for m in GN_GROUP_OR_STD_TEST_GROUPS_RE.finditer(gn_clean_code):
        tmpl, g_name = m.group(1), m.group(2)
        if tmpl == "standardized_test_groups" or g_name in ROOT_TEST_GROUPS:
            if m.start() < pos:
                continue
            parts.append(gn_clean_code[pos : m.start()])
            pos = closing(gn_clean_code, m.end() - 1) + 1
    parts.append(gn_clean_code[pos:])
    return "".join(parts)


# Strip bazel_test_suite() blocks, visibility/assert_no_deps lists, target headers,
# and scalar name attributes so non-dependency strings don't count as GN callers.
def _strip_gn_non_dep_contexts(gn_clean_code):
    parts = []
    pos = 0
    for m in SUITE_RE.finditer(gn_clean_code):
        parts.append(gn_clean_code[pos : m.start()])
        pos = closing(gn_clean_code, m.end() - 1) + 1
    parts.append(gn_clean_code[pos:])
    cleaned = "".join(parts)
    cleaned = re.sub(
        r"\b(?:[A-Za-z0-9_]*_?visibility(?:_[A-Za-z0-9_]+)?|assert_no_deps)\s*\+?=\s*\[[^\]]*\]",
        "",
        cleaned,
        flags=re.DOTALL,
    )
    cleaned = re.sub(
        r'(\b(?!template\b)[A-Za-z_]\w*\s*\(\s*")([^"]*)("\s*\)\s*\{)',
        r"\1\3",
        cleaned,
    )
    cleaned = re.sub(
        r"(\b(?:output_name|package_name|component_name|crate_name|binary_name|"
        r'library_name|test_component_name|sdk_name|product_bundle_name)\s*=\s*")([^"]*)(")',
        r"\1\3",
        cleaned,
    )
    return cleaned


# Check whether cleaned GN code in `caller_dir` references any target in `target_names`
# belonging to `target_pkg`.
def _gn_code_refs_pkg_targets(cleaned_code, caller_dir, target_pkg, target_names):
    for m in re.finditer(r'"([^"\n]+)"', cleaned_code):
        raw = m.group(1).strip()
        if not raw:
            continue
        lbl = re.sub(r"\([^)]*\)$", "", raw)
        if not lbl or lbl.startswith(":") or any(ch in lbl for ch in (" ", "\t", "$", "*")):
            continue
        if lbl.startswith("//"):
            body = lbl[2:]
            if ":" in body:
                ref_dir, ref_name = body.split(":", 1)
                ref_dir = ref_dir.strip("/")
            else:
                ref_dir = body.strip("/")
                ref_name = os.path.basename(ref_dir)
        else:
            if lbl.startswith("/") or lbl.startswith("-"):
                continue
            if ":" in lbl:
                rel_part, ref_name = lbl.split(":", 1)
            else:
                rel_part, ref_name = lbl, ""
            if not rel_part:
                continue
            joined = os.path.join(caller_dir, rel_part) if caller_dir else rel_part
            ref_dir = os.path.normpath(joined).replace("\\", "/").strip("/")
            if ref_dir == ".":
                ref_dir = ""
            if not ref_name:
                ref_name = os.path.basename(ref_dir)
        if ref_dir == target_pkg and ref_name in target_names:
            return True
    return False


# Check whether a newly added per-package `bazel_test_suite(s_name)` preserves a
# pre-existing GN test target that external GN callers (downstream sub-repositories
# or non-ancestor/non-root GN test groups and bundles) depend on directly or via a
# same-package forwarding group.
def _has_external_forwarding_suite_caller(td, s_name, gn_src, td_base_gn_src):
    if not td_base_gn_src:
        return False
    if s_name not in _gn_declared_target_names(gn_code(td_base_gn_src)):
        return False
    target_names = _local_forwarding_group_targets(gn_code(gn_src), td, s_name)

    cand_rels = set()
    anc = os.path.dirname(td)
    while True:
        anc_rel = os.path.join(anc, "BUILD.gn") if anc else "BUILD.gn"
        if os.path.isfile(os.path.join(workdir, anc_rel)):
            cand_rels.add(anc_rel)
        if not anc:
            break
        anc = os.path.dirname(anc)

    pats = ["-e", f"//{td}"]
    base_td = os.path.basename(td)
    if base_td:
        pats += ["-e", f"{base_td}:{s_name}"]
    if base_td and base_td not in ("tests", "test", "testing", "lib", "bin", "src"):
        pats += ["-e", f"../{base_td}"]
    if "/" in td:
        tail2 = "/".join(td.split("/")[-2:])
        pats += ["-e", f"/{tail2}"]
    for abs_p in rl.grep_checkout_files(workdir, pats, ["*.gn", "*.gni"]):
        rel = os.path.relpath(abs_p, workdir).replace("\\", "/")
        if not rel.startswith(".."):
            cand_rels.add(rel)

    for caller_rel in sorted(cand_rels):
        caller_dir = os.path.dirname(caller_rel).strip("/")
        if caller_dir == td:
            continue
        code = read_gn(caller_rel)
        if not code:
            continue
        is_subrepo = rl.is_any_vendor_pkg(caller_rel)
        is_ancestor = not is_subrepo and (
            caller_dir == "" or td.startswith(caller_dir + "/")
        )
        # Ancestor root test groups (`group("tests")`, etc.) in the main repo are
        # standard area aggregation and should be removed rather than kept via a
        # per-package suite; any other caller (downstream sub-repo, non-ancestor
        # bundle, or custom non-root group) requires keeping the forwarding suite.
        if is_ancestor and os.path.basename(caller_rel) == "BUILD.gn":
            code = _strip_gn_root_test_groups(code)
        cleaned = _strip_gn_non_dep_contexts(code)
        if _gn_code_refs_pkg_targets(cleaned, caller_dir, td, target_names):
            return True
    return False


def check_new_test_suites():
    """Flags test_suite()s that the change adds to any BUILD.bazel."""
    for rel in sorted(task_changed_files):
        if os.path.basename(rel) != "BUILD.bazel" or rel.startswith("build/bazel/"):
            # Pure-Bazel analysistest suites under //build/bazel run via `bazel test`.
            continue
        pkg = os.path.dirname(rel)
        try:
            with open(os.path.join(workdir, rel), encoding="utf-8") as f:
                tree = ast.parse(f.read())
        except (OSError, SyntaxError, ValueError):
            continue
        base_names = base_bazel_suites_of(pkg)
        for node in ast.walk(tree):
            if not (
                isinstance(node, ast.Call)
                and isinstance(node.func, ast.Name)
                and node.func.id == "test_suite"
            ):
                continue
            name = next(
                (
                    kw.value.value
                    for kw in node.keywords
                    if kw.arg == "name" and isinstance(kw.value, ast.Constant)
                ),
                None,
            )
            if name is None or name in base_names:
                continue
            # A "manual" test_suite() groups tests by name without patterns selecting
            # it, which is what migration_sanity.sh suggests for named test groups.
            if any(
                kw.arg == "tags" and pcl.bazel_ast_has_tag(kw.value, "manual")
                for kw in node.keywords
            ):
                continue
            findings.append({
                "source": "cq_reachability",
                "category": "unneeded_test_suite",
                "severity": "warning",
                "file": rel,
                "line": node.lineno,
                "message": (
                    f"This change adds `test_suite(name = \"{name}\")` to '{rel}'. "
                    "GN `bazel_test_suite()` patterns find leaf tests directly, so tests.json "
                    "doesn't need package or area `test_suite()` rollups (and `fx gen` "
                    "rejects a `test_suite()` listed in `tests`)."
                ),
                "remediation": (
                    f"Remove `test_suite(name = \"{name}\")` from '{rel}' unless "
                    "something other than test selection needs it. For the tests, "
                    f"{test_selection_hint(pkg)}."
                ),
            })


def list_strings(node):
    """String elements of a Bazel list expression, including `a + b` concatenations."""
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        return list_strings(node.left) + list_strings(node.right)
    return bazel_strings(node)


# Find closing `]` matching `code[i] == "["` outside GN string literals.
def closing_bracket(code, i):
    depth, in_str = 0, False
    while i < len(code):
        c = code[i]
        if in_str:
            if c == "\\":
                i += 2
                continue
            in_str = c != '"'
        elif c == '"':
            in_str = True
        elif c == "[":
            depth += 1
        elif c == "]":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return len(code)


# Detect duplicate `<attr> = [ <non-empty> ]` assignments in the same GN `{ ... }` scope,
# which cause `gn gen` to fail with `Replacing nonempty list`.
def find_gn_duplicate_list_assignments(gn_text):
    code = gn_code(gn_text)
    if not code.strip():
        return []
    scopes = [(0, len(code))]
    in_str = False
    i = 0
    while i < len(code):
        c = code[i]
        if in_str:
            if c == "\\":
                i += 2
                continue
            in_str = c != '"'
        elif c == '"':
            in_str = True
        elif c == "{":
            end_i = closing(code, i)
            scopes.append((i + 1, end_i))
        i += 1

    dups = []
    assign_re = re.compile(r"(?m)^\s*([A-Za-z_]\w*)\s*(=|\+=|-=)\s*\[")
    for s_start, s_end in scopes:
        buf = list(code[s_start:s_end])
        b_in_str = False
        j = 0
        while j < len(buf):
            ch = buf[j]
            if b_in_str:
                if ch == "\\":
                    j += 2
                    continue
                b_in_str = ch != '"'
            elif ch == '"':
                b_in_str = True
            elif ch == "{":
                # Blank out the interior of every nested `{ ... }` scope (including scope
                # literals inside `[ ... ]` lists) while keeping the outer `{` and `}` tokens
                # so enclosing list assignments still register as non-empty.
                sub_end = closing(code, s_start + j) - s_start
                for k in range(j + 1, min(sub_end, len(buf))):
                    if buf[k] != "\n":
                        buf[k] = " "
                j = sub_end + 1
                continue
            j += 1
        direct = "".join(buf)
        seen_nonempty = {}
        for m in assign_re.finditer(direct):
            var_name, op = m.group(1), m.group(2)
            open_b = m.end() - 1
            close_b = closing_bracket(direct, open_b)
            inner = direct[open_b + 1 : close_b].strip()
            line_no = code.count("\n", 0, s_start + m.start(1)) + 1
            if op == "=":
                if not inner:
                    seen_nonempty.pop(var_name, None)
                elif var_name in seen_nonempty:
                    prev_ln, prev_end = seen_nonempty[var_name]
                    between = code[s_start + prev_end : s_start + m.start(1)]
                    clear_re = rf"(?m)^\s*{re.escape(var_name)}\s*=\s*\[\s*\]"
                    if not re.search(clear_re, between):
                        dups.append((var_name, prev_ln, line_no))
                    seen_nonempty[var_name] = (line_no, close_b)
                else:
                    seen_nonempty[var_name] = (line_no, close_b)
    return dups


# Detect duplicate top-level rule target `name = "..."` definitions in a BUILD.bazel file.
def find_bazel_duplicate_targets(bazel_text, bazel_rel=""):
    if not bazel_text.strip():
        return []
    try:
        tree = ast.parse(bazel_text, filename=bazel_rel or "<BUILD.bazel>")
    except Exception:
        return []
    seen = {}
    dups = []
    for stmt in tree.body:
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            continue
        call = stmt.value
        rule_name = (
            call.func.id
            if isinstance(call.func, ast.Name)
            else (call.func.attr if isinstance(call.func, ast.Attribute) else "target")
        )
        t_name = None
        for kw in call.keywords:
            if (
                kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                t_name = kw.value.value
                break
        if not t_name:
            continue
        line_no = getattr(stmt, "lineno", 1)
        if t_name in seen:
            dups.append((t_name, rule_name, seen[t_name], line_no))
        else:
            seen[t_name] = line_no
    return dups


# Read the base version of a package's BUILD.bazel to check pre-existing test_suite entries.
_base_bazel_src_cache = {}


def base_bazel_src_of(pkg):
    if pkg not in _base_bazel_src_cache:
        rel = os.path.join(pkg, "BUILD.bazel") if pkg else "BUILD.bazel"
        eff_base = globals().get("effective_diff_base") or change_base
        if eff_base == "HEAD" and globals().get("head_is_task_commit"):
            refs = ["HEAD~1"]
        elif eff_base == "HEAD":
            refs = ["HEAD~1", "HEAD"]
        else:
            refs = [eff_base]
        content = ""
        for r in refs:
            cand = pcl.git_show(
                git_root, r, rel, repo_prefix=repo_prefix, default=None
            )
            if cand is not None:
                content = cand
                break
        _base_bazel_src_cache[pkg] = content
    return _base_bazel_src_cache[pkg]


_base_bazel_suites_cache = {}


# Parse test_suite target names and member lists present in pkg's BUILD.bazel at the change base.
def base_bazel_suite_members(pkg):
    if pkg not in _base_bazel_suites_cache:
        suites = {}
        src = base_bazel_src_of(pkg)
        if src:
            try:
                t = ast.parse(src)
                for node in ast.walk(t):
                    if (
                        isinstance(node, ast.Call)
                        and isinstance(node.func, ast.Name)
                        and node.func.id == "test_suite"
                    ):
                        kws = {kw.arg: kw.value for kw in node.keywords if kw.arg}
                        n = kws.get("name")
                        if isinstance(n, ast.Constant) and isinstance(n.value, str):
                            t_kw = kws.get("tests")
                            suites[n.value] = (
                                None if t_kw is None else list_strings(t_kw)
                            )
            except Exception:
                pass
        _base_bazel_suites_cache[pkg] = suites
    return _base_bazel_suites_cache[pkg]


def base_bazel_suites_of(pkg):
    return set(base_bazel_suite_members(pkg).keys())


# Check whether a pre-migration GN test package existed in base BUILD.gn alongside an
# explicit test group (`group("tests")`), yet was never wired into any test group or
# parent BUILD.gn (so leaving it unexported preserves 1-to-1 tests.json parity).
def was_unwired_gn_test_package_at_base(base_gn_text, parent_gn_text, target_name):
    if not base_gn_text:
        return False
    base_clean = re.sub(r"#.*", "", base_gn_text)
    parent_clean = re.sub(r"#.*", "", parent_gn_text) if parent_gn_text else ""
    pkg_decl_re = re.compile(
        r'\b(?:fuchsia_unittest_package|fuchsia_test_package)\(\s*"'
        + re.escape(target_name)
        + r'"\s*\)'
    )
    if not pkg_decl_re.search(base_clean):
        return False
    if not re.search(
        r'\bgroup\(\s*"(?:tests|hermetic_tests|non_hermetic_tests)"\s*\)',
        base_clean,
    ):
        return False
    if re.search(r'":' + re.escape(target_name) + r'(?:\(|")', base_clean):
        return False
    if "$" in base_clean and target_name in pcl.expand_gn_local_label_refs(base_clean):
        return False
    if parent_clean and re.search(
        r":" + re.escape(target_name) + r'(?:\(|")', parent_clean
    ):
        return False
    return True


_GIT_OUT_CACHE = {}
_IS_ANCESTOR_CACHE = {}


def git_out(args):
    if len(args) == 3 and args[0] == "cat-file" and args[1] == "-t" and _FIXED_OBJ_SPEC_RE.match(args[2]):
        return git_obj_type(args[2])
    key = tuple(args)
    if key in _GIT_OUT_CACHE:
        return _GIT_OUT_CACHE[key]
    res = pcl.git_output(git_root, key, default="", strip=True)
    _GIT_OUT_CACHE[key] = res
    return res


def git_lines(args):
    out = git_out(args)
    return [l.strip() for l in out.splitlines() if l.strip()]


def git_ws_lines(args):
    return pcl.translate_repo_paths(git_lines(args), repo_prefix)


def git_show(ref, ws_path):
    if not ref:
        return ""
    repo_rel = pcl.to_repo_path(ws_path, repo_prefix)
    if not repo_rel:
        return ""
    return git_out(["show", f"{ref}:{repo_rel}"])


def git_cat_file_exists(ref, ws_path):
    if not ref:
        return False
    repo_rel = pcl.to_repo_path(ws_path, repo_prefix)
    if not repo_rel:
        return False
    return git_success(["cat-file", "-e", f"{ref}:{repo_rel}"])


def is_ancestor(anc, desc):
    if not anc or not desc:
        return False
    key = (anc, desc)
    if key in _IS_ANCESTOR_CACHE:
        return _IS_ANCESTOR_CACHE[key]
    res = pcl.git_is_ancestor(git_root, anc, desc)
    _IS_ANCESTOR_CACHE[key] = res
    return res


_GIT_SUCCESS_CACHE = {}


def git_success(args):
    if len(args) == 3 and args[0] == "cat-file" and args[1] == "-e" and _FIXED_OBJ_SPEC_RE.match(args[2]):
        return git_obj_type(args[2]) != ""
    key = tuple(args)
    if key in _GIT_SUCCESS_CACHE:
        return _GIT_SUCCESS_CACHE[key]
    try:
        res = (
            subprocess.run(
                ["git", "-C", git_root] + list(key),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            ).returncode
            == 0
        )
    except Exception:
        res = False
    _GIT_SUCCESS_CACHE[key] = res
    return res


# Object lookups (`git cat-file -e/-t <commit-sha>:<path>`) are answered by one long-running
# `git cat-file --batch-check` process and memoized. The dependency walk below asks about the same
# few hundred paths tens of thousands of times on large multi-package changes; spawning a git
# process for each lookup made the check take half an hour. Only specs rooted at a full commit
# SHA are batched and cached, since their answer cannot change while the check runs.
_FIXED_OBJ_SPEC_RE = re.compile(r"^[0-9a-f]{40}(?:[0-9a-f]{24})?:[^\n]*$")
_obj_type_cache = {}
_cat_file_batch = {}


def _git_obj_type_uncached(spec):
    try:
        out = subprocess.run(
            ["git", "-C", git_root, "cat-file", "-t", spec],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=False,
        )
        return out.stdout.strip() if out.returncode == 0 else ""
    except Exception:
        return ""


def git_obj_type(spec):
    """Object type ("blob", "tree", ...) of `<sha>:<path>`, or "" when it does not exist."""
    if spec in _obj_type_cache:
        return _obj_type_cache[spec]
    obj_type = None
    if not _cat_file_batch.get("failed"):
        try:
            proc = _cat_file_batch.get("proc")
            if proc is None:
                proc = subprocess.Popen(
                    ["git", "-C", git_root, "cat-file", "--batch-check"],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL,
                    text=True,
                )
                _cat_file_batch["proc"] = proc
            proc.stdin.write(spec + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            if not line.endswith("\n"):
                raise OSError("git cat-file --batch-check exited")
            parts = line.split()
            # "<oid> <type> <size>" for existing objects, "<spec> missing|ambiguous" otherwise.
            if len(parts) == 3 and re.fullmatch(r"[0-9a-f]{40,64}", parts[0]) and parts[2].isdigit():
                obj_type = parts[1]
            else:
                obj_type = ""
        except Exception:
            _cat_file_batch["failed"] = True
            obj_type = None
    if obj_type is None:
        obj_type = _git_obj_type_uncached(spec)
    _obj_type_cache[spec] = obj_type
    return obj_type


# Refresh local `refs/remotes/origin/main` when stale so `git merge-tree` checks
# against current upstream `origin/main` and only caches a stamp on success.
def maybe_refresh_origin_main(parent_sha):
    if (
        os.environ.get("PLANTER_SKIP_FETCH", "").strip() not in ("", "0", "false")
        or os.environ.get("PLANTER_AGENT_ROLE", "").strip() == "evolver"
    ):
        return
    force_fetch = os.environ.get("PLANTER_FORCE_FETCH", "").strip() in ("1", "true")
    origin_sha = git_out(["rev-parse", "--verify", "--quiet", "origin/main^{commit}"])
    stamp_name = (
        "planter-origin-main-fetch-"
        + hashlib.sha256(git_root.encode("utf-8")).hexdigest()[:16]
        + ".stamp"
    )
    stamp_path = os.path.join(tempfile.gettempdir(), stamp_name)
    now = time.time()
    fresh_stamp = False
    try:
        with open(stamp_path, "r", encoding="utf-8") as sf:
            parts = sf.read().strip().split()
        if (
            len(parts) == 2
            and now - int(parts[0]) < FETCH_TTL_SECS
            and origin_sha
            and parts[1] == origin_sha
        ):
            fresh_stamp = True
    except (OSError, ValueError):
        pass
    fresh_ref = False
    if origin_sha and origin_sha != parent_sha:
        for ref_rel in ("logs/refs/remotes/origin/main", "refs/remotes/origin/main"):
            gp = git_out(["rev-parse", "--git-path", ref_rel])
            if gp:
                abs_gp = gp if os.path.isabs(gp) else os.path.join(git_root, gp)
                try:
                    if now - os.path.getmtime(abs_gp) < FETCH_TTL_SECS:
                        fresh_ref = True
                        break
                except OSError:
                    pass
    behind_parent = bool(
        origin_sha
        and parent_sha
        and origin_sha != parent_sha
        and is_ancestor(origin_sha, parent_sha)
    )
    if origin_sha and not force_fetch and (fresh_stamp or fresh_ref) and not behind_parent:
        return
    # Fast-path: check remote refs/heads/main SHA first to avoid a full fetch when unchanged.
    cfg_args = rl.sso_https_git_config_args(git_root)
    remote_sha = ""
    git_env = os.environ.copy()
    git_env["GIT_TERMINAL_PROMPT"] = "0"
    try:
        ls_proc = subprocess.run(
            ["git", "-C", git_root]
            + cfg_args
            + ["ls-remote", "--exit-code", "origin", "refs/heads/main"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=git_env,
            text=True,
            timeout=15,
            check=False,
        )
        if ls_proc.returncode == 0 and ls_proc.stdout:
            remote_sha = ls_proc.stdout.strip().split()[0]
    except Exception:
        remote_sha = ""
    if origin_sha and remote_sha and remote_sha == origin_sha:
        try:
            with open(stamp_path, "w", encoding="utf-8") as sf:
                sf.write(f"{int(now)} {origin_sha}\n")
        except OSError:
            pass
        return
    fetch_ok = False
    try:
        fetch_proc = subprocess.run(
            ["git", "-C", git_root]
            + cfg_args
            + [
                "fetch",
                "--quiet",
                "--no-tags",
                "origin",
                "+refs/heads/main:refs/remotes/origin/main",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=git_env,
            timeout=90,
            check=False,
        )
        fetch_ok = fetch_proc.returncode == 0
    except Exception:
        fetch_ok = False
    new_origin_sha = git_out(["rev-parse", "--verify", "--quiet", "origin/main^{commit}"])
    if fetch_ok and new_origin_sha and (not remote_sha or new_origin_sha == remote_sha):
        try:
            with open(stamp_path, "w", encoding="utf-8") as sf:
                sf.write(f"{int(time.time())} {new_origin_sha}\n")
        except OSError:
            pass


# 1. Check for unfinished git rebase/merge state or unmerged index entries.
# Note: Do not check standalone `REBASE_HEAD`, which git can leave behind after `git rebase --continue`
# finishes even when `rebase-merge` and `rebase-apply` are gone.
active_rebase_or_merge = None
for state_name in ("rebase-merge", "rebase-apply", "MERGE_HEAD"):
    git_path = git_out(["rev-parse", "--git-path", state_name])
    if git_path:
        abs_git_path = git_path if os.path.isabs(git_path) else os.path.join(git_root, git_path)
        if os.path.exists(abs_git_path):
            active_rebase_or_merge = state_name
            break
unmerged = git_ws_lines(["diff", "--name-only", "--diff-filter=U"])
if active_rebase_or_merge or unmerged:
    state_desc = active_rebase_or_merge or "unmerged index entries"
    findings.append({
        "source": "cq_reachability",
        "category": "unresolved_rebase_or_conflict_markers",
        "severity": "error",
        "file": unmerged[0] if unmerged else "",
        "line": 1,
        "message": (
            f"An unfinished git rebase/merge (`{state_desc}`) is in progress in the checkout"
            + (f" with unmerged file(s): {', '.join(unmerged)}" if unmerged else "")
            + "."
        ),
        "remediation": (
            "Resolve all conflicted files (remove `<<<<<<<`/`=======`/`>>>>>>>` markers and keep "
            "entries sorted; if a conflicted dependency `BUILD.bazel`/`BUILD.gn` outside the "
            "target directory was only edited for `visibility` and `origin/main` already grants "
            "sufficient visibility such as `[\"//:__subpackages__\"]`, take `origin/main`'s "
            "version cleanly with `git checkout origin/main -- <file>`; if `origin/main` "
            "removed `lint_config = \"//build/config/rust/lints:clippy_warn_default\"` from a "
            "`testonly = True` `rustc_*` target because `rustc_*` rules now default to that "
            "`lint_config` when `testonly = True`, keep `origin/main`'s removal), stage resolved "
            "files with `git add <file>`, and finish with "
            "`git -c core.editor=true rebase --continue` (or abort with `git rebase --abort` "
            "and re-run `git fetch origin main && git rebase origin/main`)."
        ),
    })

head_sha = git_out(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
parent_sha = git_out(["rev-parse", "--verify", "--quiet", "HEAD~1^{commit}"])
maybe_refresh_origin_main(parent_sha)
origin_main = git_out(["rev-parse", "--verify", "--quiet", "origin/main^{commit}"])
head_is_on_origin_main = bool(
    origin_main and head_sha and is_ancestor(head_sha, origin_main)
)
base_sha = git_out(["rev-parse", "--verify", "--quiet", f"{change_base}^{{commit}}"])
merge_base_with_origin = (
    git_out(["merge-base", origin_main, head_sha]) if (origin_main and head_sha) else ""
)
effective_diff_base = change_base
# Filter untracked paths so generated Bazel vendor trees and Python bytecode caches are ignored.
def list_untracked_worktree_files(extra_args=None):
    cmd = ["ls-files", "--others", "--exclude-standard"]
    if extra_args:
        cmd.extend(extra_args)
    return [
        f
        for f in git_ws_lines(cmd)
        if not f.startswith("third_party/bazel_vendor/")
        and "/__pycache__/" not in f
        and not f.startswith("__pycache__/")
        and not f.endswith(".pyc")
    ]


# Detect migration commits and infer target_dirs when PLANTER_TARGET_DIR(S) is unset.
_UMBRELLA_PKG_DIRS = {
    "",
    "build",
    "build/bazel",
    "bundles/assembly",
    "sdk",
    "src",
    "third_party/rust_crates",
    "tools",
    "zircon",
}


def is_migration_commit_message(msg):
    if not msg:
        return False
    subj = msg.splitlines()[0].strip()
    if subj.startswith(("[bazel_migration]", "[bazel2gn]", "[bazel]")):
        return True
    return bool(re.search(r"^Bazel-Migration-Target:\s*//", msg, re.M))


def infer_target_dirs_from_commit_and_files(msg, files):
    inferred = []
    seen = set()
    for m in re.finditer(r"^Bazel-Migration-Target:\s*//([^:\s]+)", msg or "", re.M):
        pkg = m.group(1).strip("/")
        if pkg and pkg not in _UMBRELLA_PKG_DIRS and pkg not in seen:
            seen.add(pkg)
            inferred.append(pkg)
    for rel_p in sorted(files):
        if os.path.basename(rel_p) not in ("BUILD.bazel", "BUILD.gn"):
            continue
        pkg = os.path.dirname(rel_p).strip("/")
        if (
            pkg
            and pkg not in _UMBRELLA_PKG_DIRS
            and not pkg.startswith("build/bazel/")
            and pkg not in seen
        ):
            seen.add(pkg)
            inferred.append(pkg)
    return inferred


head_msg_early = git_out(["log", "-1", "--format=%B", "HEAD"]) if head_sha else ""
wt_changed_files = (
    git_ws_lines(["diff", "--name-only", "HEAD"])
    + list_untracked_worktree_files()
)
wt_dirty = bool(wt_changed_files)
wt_touches_target = (
    any(any(p.startswith(td + "/") for td in target_dirs) for p in wt_changed_files)
    if target_dirs
    else wt_dirty
)
head_commit_files = (
    git_ws_lines(["diff", "--name-only", "HEAD~1", "HEAD"]) if parent_sha else []
)
head_touches_target = (
    any(any(p.startswith(td + "/") for td in target_dirs) for p in head_commit_files)
    if target_dirs
    else (bool(head_commit_files) and is_migration_commit_message(head_msg_early))
)
if (
    base_sha
    and merge_base_with_origin
    and base_sha != merge_base_with_origin
    and is_ancestor(base_sha, merge_base_with_origin)
):
    effective_diff_base = merge_base_with_origin
elif parent_sha and (
    not base_sha
    or (
        change_base == "HEAD"
        and base_sha == head_sha
        and not head_is_on_origin_main
        and not wt_dirty
        and head_touches_target
    )
    or not is_ancestor(base_sha, head_sha)
):
    effective_diff_base = merge_base_with_origin or "HEAD~1"

# Check whether HEAD is the task's own commit rather than an upstream origin/main commit,
# PLANTER_CHANGE_BASE, or a shared base commit during a parallel uncommitted working-tree migration.
head_is_task_commit = bool(
    head_sha
    and not head_is_on_origin_main
    and (not base_sha or base_sha != head_sha or effective_diff_base == "HEAD~1")
    and not (wt_touches_target and not head_touches_target)
)

# 2. Check changed and target files for leftover conflict markers.
env_changed = os.environ.get("PLANTER_CHANGED_FILES", "").strip()
if env_changed:
    changed_files = set(
        pcl.normalize_workspace_paths(
            env_changed.splitlines(),
            workdir,
            git_root=git_root,
            repo_prefix=repo_prefix,
        )
    )
else:
    changed_files = set(git_ws_lines(["diff", "--name-only", effective_diff_base]))
    changed_files.update(git_ws_lines(["diff", "--name-only", "HEAD"]))
    changed_files.update(list_untracked_worktree_files())
if not target_dirs:
    target_dirs = infer_target_dirs_from_commit_and_files(
        head_msg_early if head_is_task_commit else "", changed_files
    )
for td in target_dirs:
    for bname in ("BUILD.bazel", "BUILD.gn"):
        rel_p = os.path.join(td, bname)
        if os.path.isfile(os.path.join(workdir, rel_p)):
            changed_files.add(rel_p)

# Collect changed and ancestor BUILD.gn / BUILD.bazel files to audit for duplicate definitions.
audit_build_files = set(changed_files)
for td in target_dirs:
    cur_anc = os.path.dirname(td)
    while cur_anc:
        if (
            repo_prefix
            and cur_anc != repo_prefix
            and not cur_anc.startswith(repo_prefix + "/")
        ):
            break
        for bname in ("BUILD.bazel", "BUILD.gn"):
            anc_rel = os.path.join(cur_anc, bname)
            if os.path.isfile(os.path.join(workdir, anc_rel)):
                audit_build_files.add(anc_rel)
        if repo_prefix and cur_anc == repo_prefix:
            break
        cur_anc = os.path.dirname(cur_anc)

worktree_gn_dups = {}
worktree_bz_dups = {}
pre_task_base_ref = "HEAD~1" if (head_is_task_commit and parent_sha) else "HEAD"


# Collect pre-existing duplicate-list variable names from upstream/parent revisions of a GN file.
def collect_preexisting_gn_dup_vars(rel_path):
    dup_vars = set()
    if repo_prefix and pcl.to_repo_path(rel_path, repo_prefix) is None:
        base_txt = pcl.git_show(workdir, "HEAD", rel_path, default="")
        if base_txt:
            dup_vars.update(
                v for v, _, _ in find_gn_duplicate_list_assignments(base_txt)
            )
        return dup_vars
    for base_ref in (origin_main, effective_diff_base, pre_task_base_ref):
        if not base_ref:
            continue
        base_txt = git_show(base_ref, rel_path)
        if base_txt:
            dup_vars.update(
                v for v, _, _ in find_gn_duplicate_list_assignments(base_txt)
            )
    return dup_vars


for rel_p in sorted(audit_build_files):
    abs_p = os.path.join(workdir, rel_p)
    if not os.path.isfile(abs_p):
        continue
    try:
        with open(abs_p, "r", encoding="utf-8", errors="replace") as f:
            src_txt = f.read()
    except OSError:
        continue
    if rel_p.endswith((".gn", ".gni")):
        gn_dups = find_gn_duplicate_list_assignments(src_txt)
        worktree_gn_dups[rel_p] = {(v, p_ln, c_ln) for v, p_ln, c_ln in gn_dups}
        base_dup_vars = collect_preexisting_gn_dup_vars(rel_p) if gn_dups else set()
        for var_name, prev_ln, cur_ln in gn_dups:
            if var_name in base_dup_vars:
                continue
            findings.append({
                "source": "cq_reachability",
                "category": "duplicate_gn_list_assignment",
                "severity": "error",
                "file": rel_p,
                "line": cur_ln,
                "message": (
                    f"'{rel_p}' assigns non-empty list `{var_name} = [...]` at line {cur_ln} "
                    f"after already assigning `{var_name} = [...]` at line {prev_ln} in the "
                    "same GN scope, which causes `gn gen` to fail across CQ builders with "
                    "`ERROR: Replacing nonempty list`."
                ),
                "remediation": (
                    f"Remove the duplicate `{var_name} = [...]` assignment at line {cur_ln} in "
                    f"'{rel_p}' (or merge its entries into the `{var_name} = [...]` list at "
                    f"line {prev_ln} in sorted order)."
                ),
            })
    elif os.path.basename(rel_p) in ("BUILD.bazel", "BUILD"):
        bz_dups = find_bazel_duplicate_targets(src_txt, rel_p)
        worktree_bz_dups[rel_p] = {(t, r) for t, r, _, _ in bz_dups}
        for t_name, rule_name, prev_ln, cur_ln in bz_dups:
            findings.append({
                "source": "cq_reachability",
                "category": "duplicate_bazel_target",
                "severity": "error",
                "file": rel_p,
                "line": cur_ln,
                "message": (
                    f"'{rel_p}' defines `{rule_name}(name = \"{t_name}\")` at line {cur_ln}, "
                    f"duplicating the `{t_name}` target already defined at line {prev_ln} in "
                    "the same package."
                ),
                "remediation": (
                    f"Merge the duplicate `{rule_name}(name = \"{t_name}\")` blocks at lines "
                    f"{prev_ln} and {cur_ln} in '{rel_p}' into a single `{rule_name}(name = "
                    f"\"{t_name}\")` definition combining their target lists in sorted order."
                ),
            })

CONFLICT_MARKER_RE = re.compile(r"^(?:<{7}\s|={7}\s*$|>{7}\s)")
for rel_p in sorted(changed_files):
    abs_p = os.path.join(workdir, rel_p)
    if not os.path.isfile(abs_p):
        continue
    try:
        with open(abs_p, "r", encoding="utf-8", errors="replace") as f:
            for idx, line in enumerate(f, 1):
                if CONFLICT_MARKER_RE.match(line):
                    findings.append({
                        "source": "cq_reachability",
                        "category": "unresolved_rebase_or_conflict_markers",
                        "severity": "error",
                        "file": rel_p,
                        "line": idx,
                        "message": f"Leftover git merge conflict marker `{line.strip()}` in '{rel_p}' at line {idx}.",
                        "remediation": (
                            f"Edit '{rel_p}' to remove all `<<<<<<<`, `=======`, and `>>>>>>>` "
                            "conflict markers, keep both upstream `origin/main` entries and this "
                            "change's additions in sorted order (or run "
                            f"`git checkout origin/main -- {rel_p}` if '{rel_p}' is an external "
                            "dependency package where `origin/main` already widened visibility), "
                            "and stage the resolved file with `git add`."
                        ),
                    })
                    break
    except OSError:
        pass

# Parse `git merge-tree --write-tree --name-only` stdout into (conflicted_files, conflict_msgs).
def parse_merge_tree_conflicts(stdout_text):
    mt_lines = [l.strip() for l in (stdout_text or "").splitlines()]
    conflicted_files = []
    conflict_msgs = []
    in_files = True
    for idx, line in enumerate(mt_lines):
        if idx == 0 and re.fullmatch(r"[0-9a-f]{40}", line):
            continue
        if not line:
            in_files = False
            continue
        if in_files and not line.startswith(
            ("Auto-merging ", "CONFLICT ", "error: ", "fatal: ", "merge-tree: ")
        ):
            ws_line = pcl.to_workspace_path(line, repo_prefix)
            if ws_line and ws_line not in conflicted_files:
                conflicted_files.append(ws_line)
        elif line.startswith("CONFLICT "):
            conflict_msgs.append(line)
    return conflicted_files, conflict_msgs


# Extract top-level named rule target names defined in a BUILD.bazel source string.
def extract_bazel_target_names(bazel_text, filename_hint="<BUILD.bazel>"):
    if not (bazel_text or "").strip():
        return set()
    try:
        tree = ast.parse(bazel_text, filename=filename_hint)
    except Exception:
        return set()
    names = set()
    for stmt in tree.body:
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            continue
        for kw in stmt.value.keywords:
            if (
                kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                names.add(kw.value.value)
                break
    return names


# Collect `{change_id: max_commit_timestamp}` across all commits in `rev_range`.
def _collect_range_cid_timestamps(rev_range):
    cid_ct = {}
    if not rev_range:
        return cid_ct
    raw_log = git_out(
        ["log", "--format=<<COMMIT_TS:%ct>>%n%B%n<<COMMIT_END>>", rev_range]
    )
    for block in raw_log.split("<<COMMIT_END>>"):
        m_ts = re.search(r"<<COMMIT_TS:(\d+)>>", block)
        if not m_ts:
            continue
        ct = int(m_ts.group(1))
        for cid in re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", block, re.M):
            if ct >= cid_ct.get(cid, 0):
                cid_ct[cid] = ct
    return cid_ct


# Check whether all needed Change-Ids in `ref_sha` are present in `target_ref` at or
# after the timestamps of any unapplied commits in `ref_mb..ref_sha`.
def _composite_commits_superseded_by(
    target_ref, target_mb, ref_sha, ref_mb, needed_cids
):
    if not target_ref or not needed_cids or not is_ancestor(ref_mb, target_ref):
        return False
    target_cid_ct = _collect_range_cid_timestamps(f"{ref_mb}..{target_ref}")
    if not (needed_cids <= set(target_cid_ct.keys())):
        return False
    cherry_out = git_lines(["cherry", target_ref, ref_sha, ref_mb])
    unapplied_shas = [l[2:].strip() for l in cherry_out if l.startswith("+ ")]
    if target_mb == ref_mb and not unapplied_shas:
        return False
    for u_sha in unapplied_shas:
        u_msg = git_out(["log", "-1", "--format=%B", u_sha])
        u_ct_raw = git_out(["log", "-1", "--format=%ct", u_sha])
        u_ct = int(u_ct_raw) if u_ct_raw.isdigit() else 0
        u_cids = set(re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", u_msg, re.M))
        for cid in u_cids & needed_cids:
            p_ct = target_cid_ct.get(cid, 0)
            if target_mb == ref_mb:
                if u_ct >= p_ct:
                    return False
            elif u_ct > p_ct:
                return False
    return True


# Check whether a composite ref is a stale pre-rebase snapshot or a downstream task's
# stack rather than an unapplied upstream dependency stack for the current commit.
def _is_superseded_or_downstream_composite(
    short_name, ref_sha, norm_targets, own_cids, dep_cids
):
    if not origin_main or not head_sha:
        return False
    ref_is_active_ancestor = bool(
        ref_sha
        and is_ancestor(ref_sha, head_sha)
        and not is_ancestor(ref_sha, origin_main)
    )
    comp_log = git_out(["log", "--format=%B", f"{origin_main}..{ref_sha}"])
    comp_cids = set(re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", comp_log, re.M))
    if short_name not in norm_targets:
        if not (dep_cids & comp_cids) and not ref_is_active_ancestor:
            return True
        if own_cids and (own_cids & comp_cids) and ref_sha != head_sha:
            return True
    head_mb = git_out(["merge-base", origin_main, head_sha])
    ref_mb = git_out(["merge-base", origin_main, ref_sha])
    if not ref_mb:
        return False
    needed_cids = (
        (comp_cids - own_cids)
        if (short_name in norm_targets or ref_is_active_ancestor)
        else (dep_cids & comp_cids)
    )
    if not needed_cids:
        return False
    # If all needed prerequisite Change-Ids on `ref_sha` have already landed on
    # `origin/main` since `ref_mb`, the composite stack ref is superseded by `origin/main`.
    if origin_main != ref_mb and _composite_commits_superseded_by(
        origin_main, origin_main, ref_sha, ref_mb, needed_cids
    ):
        return True
    if not head_mb or not is_ancestor(ref_mb, head_mb):
        return False
    # Prerequisite commits also supersede `ref_sha` when every needed Change-Id is in
    # `ref_mb..HEAD~1` (combining commits that landed in `ref_mb..head_mb` on `origin/main`
    # with remaining unlanded prerequisite commits stacked in `origin/main..HEAD~1`, while
    # never counting commits squashed into `HEAD` itself).
    return _composite_commits_superseded_by(
        parent_sha, head_mb, ref_sha, ref_mb, needed_cids
    )


# Discover active Planter task slugs from environment variables or `<build_dir>/args.gn`.
def _discover_active_task_slugs():
    slugs = set()
    for env_key in (
        "PLANTER_TASK",
        "PLANTER_TASK_ID",
        "PLANTER_TASK_NAME",
        "SMELT_TASK_ID",
        "SMELT_TASK_NAME",
    ):
        val = os.environ.get(env_key, "").strip().replace("_", "-")
        if val:
            slugs.add(val)
    fx_bdir_path = os.path.join(workdir, ".fx-build-dir")
    if os.path.isfile(fx_bdir_path):
        try:
            with open(fx_bdir_path, "r", encoding="utf-8") as fh:
                bdir = fh.read().strip()
            args_gn = os.path.join(workdir, bdir, "args.gn") if bdir else ""
            if args_gn and os.path.isfile(args_gn):
                with open(args_gn, "r", encoding="utf-8", errors="ignore") as af:
                    args_txt = af.read()
                task_re = (
                    r"#\s*planter-managed\b[^\n]*\(\s*task\s+([A-Za-z0-9_.-]+)\s*\)"
                )
                for m_slug in re.finditer(task_re, args_txt):
                    slugs.add(m_slug.group(1).replace("_", "-"))
        except OSError:
            pass
    return slugs


# Match a unique composite ref whose non-generic tokens all belong to `target_dirs`
# (including the leaf directory segment) when the task slug abbreviates the path.
def _match_unique_target_composite_slug(parsed_refs, norm_targets, own_cids, dep_cids):
    if not target_dirs:
        return set()
    generic_toks = {
        "src", "sdk", "build", "tools", "tool", "zircon", "third", "party",
        "lib", "libs", "bin", "bins", "test", "tests", "target", "targets",
        "task", "pkg", "plugin", "plugins", "leaves", "a", "b", "c",
    }
    dir_toks = set()
    leaf_toks = set()
    for td in target_dirs:
        clean_td = td.strip("/")
        if not clean_td:
            continue
        for seg in clean_td.split("/"):
            norm_seg = seg.lower().replace("_", "-")
            dir_toks.add(norm_seg)
            dir_toks.update(t for t in norm_seg.split("-") if t)
        leaf_norm = os.path.basename(clean_td).lower().replace("_", "-")
        leaf_toks.add(leaf_norm)
        leaf_toks.update(t for t in leaf_norm.split("-") if len(t) > 1)
    dir_toks -= generic_toks
    leaf_toks -= generic_toks
    if not leaf_toks:
        return set()
    matched = []
    for _, ref_sha, short_name in parsed_refs:
        toks = [t.lower() for t in short_name.split("-") if t]
        core = {t for t in toks if t not in generic_toks}
        if not core or not (core <= dir_toks) or not (core & leaf_toks):
            continue
        if _is_superseded_or_downstream_composite(
            short_name, ref_sha, norm_targets | {short_name}, own_cids, dep_cids
        ):
            continue
        matched.append(short_name)
    return {matched[0]} if len(matched) == 1 else set()


# Resolve the active `refs/planter/composite/<task>` ref and SHA for the current task.
def resolve_task_composite_ref(head_msg_text):
    ref_lines = git_lines(
        ["for-each-ref", "--format=%(refname) %(objectname)", "refs/planter/composite"]
    )
    if not ref_lines:
        return "", ""
    norm_targets = _discover_active_task_slugs()
    for td in target_dirs:
        clean_td = td.strip("/")
        full_slug = clean_td.replace("/", "-").replace("_", "-")
        short_slug = (
            re.sub(
                r"^(?:src|sdk|build|tools|zircon|third_party)/",
                "",
                clean_td,
            )
            .replace("/", "-")
            .replace("_", "-")
        )
        if full_slug:
            norm_targets.add(full_slug)
        if short_slug:
            norm_targets.add(short_slug)
    dep_cids = set(re.findall(r"\b(I[0-9a-f]{40})\b", head_msg_text or ""))
    own_cids = set(
        re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", head_msg_text or "", re.M)
    )
    dep_cids -= own_cids
    parsed_refs = []
    for entry in ref_lines:
        parts = entry.split()
        if len(parts) == 2:
            ref_name, ref_sha = parts
            short_name = ref_name.rsplit("/", 1)[-1].replace("_", "-")
            parsed_refs.append((ref_name, ref_sha, short_name))
    if not any(short_name in norm_targets for _, _, short_name in parsed_refs):
        norm_targets |= _match_unique_target_composite_slug(
            parsed_refs, norm_targets, own_cids, dep_cids
        )
    for ref_name, ref_sha, short_name in parsed_refs:
        if short_name in norm_targets:
            if not _is_superseded_or_downstream_composite(
                short_name, ref_sha, norm_targets, own_cids, dep_cids
            ):
                return ref_name, ref_sha
    if origin_main:
        cands = []
        for ref_name, ref_sha, short_name in parsed_refs:
            ref_is_anc = bool(
                head_sha
                and is_ancestor(ref_sha, head_sha)
                and not is_ancestor(ref_sha, origin_main)
            )
            if not dep_cids and not ref_is_anc:
                continue
            if _is_superseded_or_downstream_composite(
                short_name, ref_sha, norm_targets, own_cids, dep_cids
            ):
                continue
            comp_log = git_out(["log", "--format=%B", f"{origin_main}..{ref_sha}"])
            comp_cids = set(
                re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", comp_log, re.M)
            )
            cands.append(
                (
                    ref_is_anc,
                    len(dep_cids & comp_cids),
                    len(comp_cids),
                    ref_name,
                    ref_sha,
                )
            )
        if cands:
            cands.sort(key=lambda item: (item[0], item[1], item[2]), reverse=True)
            return cands[0][3], cands[0][4]
    return "", ""


# Check whether a package and target label already exist in origin/main's BUILD.bazel,
# including macro-generated sub-targets (such as fidl_library's <name>_rust / <name>_cpp
# or bind_library's <name>_rust / <name>_cpp across any package directory).
def _bazel_dep_target_exists_on_ref(ref_name, dep_pkg, dep_tgt=""):
    if not ref_name or not dep_pkg:
        return False
    bz_txt = ""
    for bfile in ("BUILD.bazel", "BUILD"):
        txt = git_show(ref_name, f"{dep_pkg}/{bfile}")
        if txt:
            bz_txt += "\n" + txt
    if not bz_txt:
        return False
    if not dep_tgt:
        return True
    if dep_tgt.endswith(".bzl"):
        return git_cat_file_exists(ref_name, f"{dep_pkg}/{dep_tgt}")
    defined_tgts = extract_bazel_target_names(bz_txt, f"{dep_pkg}/BUILD.bazel")
    if dep_tgt in defined_tgts or any(
        dep_tgt.startswith((t + "_", t + "-")) for t in defined_tgts
    ):
        return True
    if defined_tgts and (
        dep_pkg.startswith("sdk/fidl/")
        or re.search(
            r"\b(?:fidl_library|fuchsia_fidl_library|bind_library|fuchsia_bind_library)\s*\(",
            bz_txt,
        )
    ):
        return True
    if f'"{dep_tgt}"' in bz_txt and git_cat_file_exists(
        ref_name, f"{dep_pkg}/{dep_tgt}"
    ):
        return True
    return False


# Extract candidate in-tree Bazel dependency `(pkg, tgt)` pairs from a BUILD.bazel source,
# skipping comments, visibility specs, path sentinels, and GN-conversion-only string attrs.
def _iter_bazel_dep_pairs_from_src(bz_src, td):
    try:
        bz_tree = ast.parse(bz_src, filename=f"{td}/BUILD.bazel")
        non_dep_ids = pcl.collect_non_dep_ast_node_ids(bz_tree)
        raw_tokens = [
            node.value.strip()
            for node in ast.walk(bz_tree)
            if id(node) not in non_dep_ids
            and isinstance(node, ast.Constant)
            and isinstance(node.value, str)
        ]
    except SyntaxError:
        raw_tokens = [
            m.group(0).strip('"')
            for m in re.finditer(r'"@?//([A-Za-z0-9_./-]+)(?::([^"]*))?"', bz_src)
        ]
    for tok in raw_tokens:
        norm = re.sub(r"^@@?//", "//", tok)
        if (
            not norm.startswith("//")
            or norm == "//..."
            or norm.startswith("-//")
            or norm.endswith((":__pkg__", ":__subpackages__", "/..."))
            or bool(re.search(r"\s", norm))
        ):
            continue
        parts = split_label(norm, td)
        if parts:
            yield parts[0], (parts[1] if len(parts) > 1 else "")


_REAL_GIT_ROOT = os.path.realpath(git_root)
_NESTED_REPO_PKG_CACHE = {}


# Check whether a package directory resides in a different git repository or submodule
# outside the active `git_root` repository (so `git -C <git_root> cat-file -e origin/main:...`
# does not resolve files inside that other repository).
def is_nested_git_repo_pkg(pkg):
    clean_pkg = (pkg or "").strip("/")
    if not clean_pkg:
        return False
    if clean_pkg in _NESTED_REPO_PKG_CACHE:
        return _NESTED_REPO_PKG_CACHE[clean_pkg]
    probe = os.path.join(workdir, clean_pkg)
    while probe and not os.path.isdir(probe):
        nxt = os.path.dirname(probe)
        if nxt == probe:
            break
        probe = nxt
    if not os.path.isdir(probe):
        _NESTED_REPO_PKG_CACHE[clean_pkg] = False
        return False
    try:
        top = subprocess.check_output(
            ["git", "-C", probe, "rev-parse", "--show-toplevel"],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
        is_nested = bool(top and os.path.realpath(top) != _REAL_GIT_ROOT)
    except Exception:
        is_nested = False
    _NESTED_REPO_PKG_CACHE[clean_pkg] = is_nested
    return is_nested


# Check whether all in-tree Bazel dependency packages and targets referenced by
# target_dirs already exist on origin/main (so HEAD needs no unmerged parent commits).
def all_target_bazel_deps_exist_on_origin_main():
    if not origin_main or not target_dirs:
        return False
    target_set = set(target_dirs)
    own_files = (
        set(head_commit_files)
        if (head_touches_target and not wt_touches_target)
        else changed_files
    )
    for td in target_dirs:
        bz_full = os.path.join(workdir, td, "BUILD.bazel")
        if not os.path.isfile(bz_full):
            continue
        try:
            with open(bz_full, "r", encoding="utf-8") as bf:
                bz_src = bf.read()
        except OSError:
            continue
        for dep_pkg, dep_tgt in _iter_bazel_dep_pairs_from_src(bz_src, td):
            if (
                not dep_pkg
                or dep_pkg in target_set
                or dep_pkg in ("conditions", "visibility", "command_line_option")
                or dep_pkg.startswith(("build/", "tools/", "third_party/"))
                or is_nested_git_repo_pkg(dep_pkg)
            ):
                continue
            if (
                f"{dep_pkg}/BUILD.bazel" in own_files
                or f"{dep_pkg}/BUILD" in own_files
                or (
                    dep_tgt
                    and f"{dep_pkg}/{dep_tgt}" in own_files
                    and _bazel_dep_target_exists_on_ref(origin_main, dep_pkg)
                )
            ):
                continue
            if not _bazel_dep_target_exists_on_ref(origin_main, dep_pkg, dep_tgt):
                return False
    return True


# Build rebase command guidance preserving stacked prerequisite commits only when still needed.
# Explain how to resolve modify/delete conflicts where upstream deleted a file the change
# edits (for example, a frozen per-API-level snapshot or a relocated BUILD file). A plain
# "keep both entries" hint does not apply: the edit must follow the content or be dropped.
def modify_delete_conflict_hint(conflict_msgs):
    paths = []
    for msg in conflict_msgs or []:
        m = re.match(r"CONFLICT \(modify/delete\): (\S+) deleted in ", msg)
        if m and m.group(1) not in paths:
            paths.append(m.group(1))
    if not paths:
        return ""
    files_desc = ", ".join(f"'{p}'" for p in paths)
    return (
        f" For the modify/delete conflict in {files_desc}: upstream deleted the file, "
        "so do not keep the stale copy. Run `git rm <file>` during the rebase, then "
        "inspect the deleting commit (`git log -1 --stat --diff-filter=D origin/main -- "
        "<file>`) to see where its content moved. Re-apply the task's edit to that "
        "successor file only if the task still needs it there; drop the edit if the "
        "deleted file was a frozen snapshot or generated copy. Re-run `fx bazel2gn` if "
        "a synced BUILD.gn is affected."
    )


# Explain how to resolve conflicts in a migrated package's BUILD.gn where upstream modified
# a GN target that this migration moved to BUILD.bazel (e.g. added or removed deps/sources).
def migrated_build_gn_conflict_hint(conflicted_files):
    migrated_gns = []
    for rel_path in conflicted_files or []:
        if os.path.basename(rel_path) != "BUILD.gn":
            continue
        pkg_dir = os.path.dirname(rel_path)
        bazel_rel = f"{pkg_dir}/BUILD.bazel" if pkg_dir else "BUILD.bazel"
        if os.path.isfile(os.path.join(workdir, bazel_rel)):
            migrated_gns.append((rel_path, bazel_rel))
    if not migrated_gns:
        return ""
    gn_desc = ", ".join(f"'{g}'" for g, _ in migrated_gns)
    bz_desc = ", ".join(f"'{b}'" for _, b in migrated_gns)
    return (
        f" For the conflict in migrated {gn_desc}: if upstream modified a GN target "
        f"that this change moved to {bz_desc} (such as adding or removing deps, "
        "sources, or configs), do not re-add the deleted GN target in `BUILD.gn`; "
        f"port upstream's target edits into the corresponding target in {bz_desc}, "
        "re-run `fx bazel2gn` if dual-built, and keep `BUILD.gn` clean (or `git rm` "
        "it in Case 1)."
    )


def build_rebase_command_hint(
    composite_ref, has_stacked_parents, drop_obsolete_ancestors=False
):
    if composite_ref and not (
        composite_sha and head_sha and is_ancestor(composite_sha, head_sha)
    ):
        return (
            f"Rebase onto `{composite_ref}` (`git rebase {composite_ref}` after "
            "stashing any uncommitted or untracked edits with "
            "`git stash push -u -m planter-wip`; never drop prerequisite commits with "
            "`git rebase --onto origin/main "
            "HEAD~1`), drop any duplicate prerequisite `BUILD.bazel` target "
            "definitions now provided by the dependency commit (keeping only minimal "
            "caller `visibility` or `exports_files(...)` additions), keep both "
            "upstream/dependency and task entries in sorted order without duplicates, "
            "stage resolved files with `git add <file>`, finish with "
            "`git -c core.editor=true rebase --continue` (preserving `Change-Id`), "
            "and restore stashed working-tree edits with `git stash pop`."
        )
    if drop_obsolete_ancestors:
        return (
            "All in-tree Bazel dependencies of this package already exist on "
            "`origin/main`, while local ancestor commits between `merge-base` and "
            "`HEAD~1` have already landed on `origin/main` or are unrelated stale "
            "stack commits that cause Gerrit `jiri patch` to fail with `Failed to "
            "rebase`. Detach `HEAD` onto the latest `origin/main` by running "
            "`git fetch origin main && git rebase --onto origin/main HEAD~1` (stash "
            "any uncommitted or untracked edits with `git stash push -u -m planter-wip` "
            "first, then `git stash pop` "
            "after rebasing), revert any redundant edit to shared `.bzl` rules under "
            "`build/bazel/rules/` already satisfied on `origin/main` "
            "(`git checkout origin/main -- <file>`), resolve any remaining conflict "
            "keeping entries in sorted order without duplicates, and preserve the "
            "existing `Change-Id` footer."
        )
    if has_stacked_parents:
        return (
            "Rebase the full prerequisite commit stack onto the latest `origin/main` "
            "so Gerrit CQ and downstream stacked tasks apply cleanly: if `HEAD` is an "
            "unuploaded local `[bazel_migration]` commit without `TAG: planter`, first "
            "run `git reset HEAD~1` so task edits are in the working tree; (1) if the "
            "working tree has uncommitted or untracked task files (such as new "
            "`BUILD.bazel` files), stash them with `git stash push -u -m planter-wip` "
            "(never create a pre-upload `git commit` without `TAG: planter`, and note "
            "plain `git stash` skips untracked files); (2) run `git fetch origin "
            "main && git rebase origin/main` (never rebase onto the old merge-base or "
            "drop stacked prerequisite commits with `git rebase --onto origin/main "
            "HEAD~1`); (3) for each conflicted ancestor commit in the stack (even in "
            "packages outside `PLANTER_TARGET_DIR`), drop duplicate prerequisite "
            "`BUILD.bazel` definitions already on `origin/main`, keep both upstream "
            "and stack entries in sorted order without duplicates, stage with "
            "`git add <file>`, and run `git -c core.editor=true rebase --continue` "
            "(preserving `Change-Id`); (4) restore stashed task edits with "
            "`git stash pop` (keeping them uncommitted unless `HEAD` already carries "
            "`TAG: planter`)."
        )
    return (
        "Rebase the change onto the latest `origin/main` so Gerrit CQ can patch it "
        "cleanly: (1) if the working tree has uncommitted or untracked files (such "
        "as a new `BUILD.bazel`), stash them first with `git stash push -u -m "
        "planter-wip`; (2) run `git fetch origin main && git rebase origin/main`, "
        "resolve each conflicted file keeping both `origin/main`'s entries and this "
        "change's additions in sorted order without duplicate entries, stage the "
        "resolved file(s) with `git add <file>`, and finish with "
        "`git -c core.editor=true rebase --continue` (preserving `Change-Id`); "
        "(3) if edits were stashed, restore them with `git stash pop`."
    )


# Snapshot the current working tree (or HEAD tree when clean) as a git tree SHA.
def compute_worktree_tree_sha():
    dirty_tracked = git_ws_lines(
        ["diff", "--name-only", "--ignore-submodules=all", "HEAD"]
    )
    untracked_build = [
        f
        for f in list_untracked_worktree_files()
        if os.path.basename(f) in ("BUILD.bazel", "BUILD.gn", "BUILD")
        or f.endswith((".bzl", ".gni", ".cml"))
    ]
    for td in target_dirs:
        td_spec = pcl.to_repo_pathspec(td, repo_prefix)
        if td_spec is not None and os.path.isdir(os.path.join(workdir, td)):
            for f in list_untracked_worktree_files(["--", td_spec]):
                if f not in untracked_build:
                    untracked_build.append(f)
    if not dirty_tracked and not untracked_build:
        return git_out(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) or git_out(
            ["rev-parse", "--verify", "--quiet", "HEAD^{tree}"]
        )
    git_dir = git_out(["rev-parse", "--absolute-git-dir"])
    if not (git_dir and os.path.isdir(git_dir)):
        return ""
    # Allocate temporary index in system temp dir so worktrees with read-only
    # parent .git directories still run merge-tree cleanly.
    fd, tmp_idx = tempfile.mkstemp(prefix=".planter-cq-merge-index.")
    os.close(fd)
    try:
        real_idx = os.path.join(git_dir, "index")
        if os.path.isfile(real_idx):
            shutil.copyfile(real_idx, tmp_idx)
        else:
            os.unlink(tmp_idx)
        env = dict(os.environ, GIT_INDEX_FILE=tmp_idx)
        to_stage = pcl.to_repo_pathspecs(
            dirty_tracked + untracked_build, repo_prefix
        )
        if to_stage:
            subprocess.run(
                ["git", "-C", git_root, "add", "-A", "--"] + to_stage,
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
        wt_proc = subprocess.run(
            ["git", "-C", git_root, "write-tree"],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=False,
        )
        tree_sha = wt_proc.stdout.strip() if wt_proc.returncode == 0 else ""
        if not tree_sha:
            return ""
        # Wrap the tree in an ephemeral commit so `git merge-tree --write-tree --merge-base=...`
        # works on Git <= 2.43 (which requires commit objects rather than raw tree SHAs).
        ct_env = dict(
            os.environ,
            GIT_AUTHOR_NAME="planter",
            GIT_AUTHOR_EMAIL="planter",
            GIT_COMMITTER_NAME="planter",
            GIT_COMMITTER_EMAIL="planter",
        )
        ct_proc = subprocess.run(
            ["git", "-C", git_root, "commit-tree", tree_sha, "-m", "planter-wip"],
            env=ct_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=False,
        )
        return ct_proc.stdout.strip() if ct_proc.returncode == 0 and ct_proc.stdout.strip() else tree_sha
    finally:
        try:
            os.unlink(tmp_idx)
        except OSError:
            pass


# Verify HEAD is rebased onto its composite dependency stack ref without conflicts.
def check_composite_stack_alignment(composite_ref, comp_sha, wt_tree):
    if not composite_ref or not comp_sha or not head_sha or not head_is_task_commit:
        return
    if is_ancestor(comp_sha, head_sha):
        return
    comp_base = git_out(["merge-base", comp_sha, head_sha])
    target_tree = wt_tree or git_out(
        ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]
    )
    conflicted_files = []
    conflict_msgs = []
    if target_tree:
        mt_cmd = [
            "git",
            "-C",
            git_root,
            "merge-tree",
            "--write-tree",
            "--name-only",
        ]
        if comp_base:
            mt_cmd.append(f"--merge-base={comp_base}")
        mt_cmd.extend([comp_sha, target_tree])
        mt_res = subprocess.run(
            mt_cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            check=False,
        )
        if mt_res.returncode != 0:
            conflicted_files, conflict_msgs = parse_merge_tree_conflicts(
                mt_res.stdout
            )
    first_file = conflicted_files[0] if conflicted_files else "/COMMIT_MSG"
    conflict_detail = ""
    if conflicted_files:
        files_str = ", ".join(f"'{f}'" for f in conflicted_files)
        notes_str = f" ({'; '.join(conflict_msgs)})" if conflict_msgs else ""
        conflict_detail = (
            f" with merge/cherry-pick conflict(s) in {files_str}{notes_str}"
        )
    msg_text = (
        f"HEAD ({head_sha[:11]}) is not rebased onto its composite dependency stack "
        f"`{composite_ref}` ({comp_sha[:11]}){conflict_detail}, causing downstream "
        "stacked tasks and Gerrit cherry-picks to fail."
    )
    rem_text = (
        f"Rebase onto `{composite_ref}` (`git rebase {composite_ref}` after "
        "stashing any uncommitted or untracked edits with "
        "`git stash push -u -m planter-wip`; never drop prerequisite "
        "commits with `git rebase --onto origin/main HEAD~1`). For any `add/add` "
        "conflict in a prerequisite package's `BUILD.bazel`, drop the duplicate "
        "target definitions now provided by the dependency commit and keep only "
        "minimal caller additions (such as `visibility` or `exports_files(...)`) "
        "required by this task. For shared `BUILD.bazel`/`BUILD.gn` conflicts, keep "
        "both upstream/dependency and task entries in sorted order without "
        "duplicates, stage resolved files with `git add`, complete "
        "`git -c core.editor=true rebase --continue` preserving `Change-Id`, and "
        "restore any stashed edits with `git stash pop`."
    )
    findings.append({
        "source": "cq_reachability",
        "category": "unrebased_composite_stack",
        "severity": "error",
        "file": first_file,
        "line": 1,
        "message": msg_text,
        "remediation": rem_text,
    })


# Collect ancestor BUILD.gn / BUILD.bazel and IDK registration paths routinely touched for wiring.
def _ancestor_wiring_build_files():
    wiring = {"sdk/atom_lists.bzl"}
    for td in target_dirs:
        cur = os.path.dirname(td.strip("/"))
        while True:
            for bname in ("BUILD.gn", "BUILD.bazel", "BUILD"):
                wiring.add(f"{cur}/{bname}" if cur else bname)
            if not cur:
                break
            cur = os.path.dirname(cur)
    return wiring


# Collect non-target package directories migrated by `cand_sha` (from
# `Bazel-Migration-Target:` footers, newly added `BUILD.bazel` files, or deleted
# `BUILD.gn` files) so shared caller-visibility edits in unrelated worktree
# reflog commits are not misclassified as squashed prerequisite commits.
def _extract_cand_migrated_pkgs(cand_parent, cand_sha, cand_msg):
    pkgs = {
        m.group(1).strip("/")
        for m in re.finditer(
            r"(?mi)^Bazel-Migration-Target:\s*@{0,2}//([^:\s]+)", cand_msg or ""
        )
        if m.group(1).strip("/")
    }
    for f in git_ws_lines(
        ["diff", "--diff-filter=A", "--name-only", cand_parent, cand_sha]
    ):
        if os.path.basename(f) in ("BUILD.bazel", "BUILD") and os.path.dirname(f):
            pkgs.add(os.path.dirname(f))
    for f in git_ws_lines(
        ["diff", "--diff-filter=D", "--name-only", cand_parent, cand_sha]
    ):
        if os.path.basename(f) == "BUILD.gn" and os.path.dirname(f):
            pkgs.add(os.path.dirname(f))
    return {
        p
        for p in pkgs
        if not any(p == td or p.startswith(td + "/") for td in target_dirs)
    }


# Detect when `HEAD` squashes an unlanded prerequisite commit (from a composite stack ref
# or checkout reflog) into `HEAD~1..HEAD` instead of stacking on top of it as `HEAD~1`.
def _find_squashed_prerequisite_commit(composite_ref, comp_sha, head_msg_text):
    if not (head_is_task_commit and head_sha and parent_sha and target_dirs):
        return None
    non_target_head = {
        f
        for f in head_commit_files
        if not any(f == td or f.startswith(td + "/") for td in target_dirs)
    }
    wiring_files = _ancestor_wiring_build_files()
    subst_head = non_target_head - wiring_files
    if len(non_target_head) < 2 or not subst_head:
        return None
    own_cids = set(
        re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", head_msg_text or "", re.M)
    )
    parent_anc_cids = set()
    parent_anc_subjs = set()
    if origin_main and parent_sha and not is_ancestor(parent_sha, origin_main):
        for p_sha in git_lines(["rev-list", f"{origin_main}..{parent_sha}"]):
            p_msg = git_out(["log", "-1", "--format=%B", p_sha])
            parent_anc_cids.update(
                re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", p_msg, re.M)
            )
            if p_msg.splitlines():
                p_subj = p_msg.splitlines()[0].strip()
                if p_subj:
                    parent_anc_subjs.add(p_subj)
    head_mb = (
        git_out(["merge-base", origin_main, head_sha])
        if (origin_main and head_sha)
        else ""
    )
    cand_sources = []
    seen_cands = set()

    def _add_cand(c_sha, src_label):
        if not c_sha or c_sha in seen_cands or c_sha == head_sha:
            return
        if is_ancestor(c_sha, head_sha):
            return
        if origin_main and is_ancestor(c_sha, origin_main):
            return
        seen_cands.add(c_sha)
        cand_sources.append((c_sha, src_label))

    if comp_sha and not is_ancestor(comp_sha, head_sha):
        rng = f"{origin_main}..{comp_sha}" if origin_main else comp_sha
        for c_sha in git_lines(["rev-list", "--max-count=10", rng]):
            _add_cand(c_sha, composite_ref or c_sha[:12])
    for entry in git_lines(
        ["for-each-ref", "--format=%(refname) %(objectname)", "refs/planter/composite"]
    ):
        parts = entry.split()
        if len(parts) == 2 and not is_ancestor(parts[1], head_sha):
            rng = f"{origin_main}..{parts[1]}" if origin_main else parts[1]
            for c_sha in git_lines(["rev-list", "--max-count=10", rng]):
                _add_cand(c_sha, parts[0])
    for c_sha in git_lines(["log", "-g", "-n", "30", "--format=%H", "HEAD"]):
        _add_cand(c_sha, "")

    for cand_sha, src_label in cand_sources:
        if git_out(["rev-parse", "--verify", "--quiet", f"{cand_sha}^2^{{commit}}"]):
            continue
        cand_parent = git_out(
            ["rev-parse", "--verify", "--quiet", f"{cand_sha}~1^{{commit}}"]
        )
        if not cand_parent:
            continue
        cand_msg = git_out(["log", "-1", "--format=%B", cand_sha])
        cand_cids = set(re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", cand_msg, re.M))
        if cand_cids and (cand_cids & (own_cids | parent_anc_cids)):
            continue
        if origin_main and head_mb and cand_cids:
            cand_mb = git_out(["merge-base", origin_main, cand_sha])
            if cand_mb and cand_mb != head_mb and is_ancestor(cand_mb, head_mb):
                landed_log = git_out(["log", "--format=%B", f"{cand_mb}..{head_mb}"])
                landed_cids = set(
                    re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", landed_log, re.M)
                )
                if cand_cids & landed_cids:
                    continue
        cand_subj = cand_msg.splitlines()[0].strip() if cand_msg.splitlines() else ""
        if not cand_cids and cand_subj and cand_subj in parent_anc_subjs:
            continue
        cand_files = git_ws_lines(["diff", "--name-only", cand_parent, cand_sha])
        if not pcl.is_stacked_prerequisite_head(
            cand_subj, cand_msg, cand_files, target_dirs
        ):
            continue
        cand_non_target = {
            f
            for f in cand_files
            if not any(f == td or f.startswith(td + "/") for td in target_dirs)
        }
        overlap = sorted(cand_non_target & non_target_head)
        subst_overlap = [f for f in overlap if f not in wiring_files]
        if subst_overlap:
            already_in_parent_pkgs = set()
            for f_rel in subst_overlap:
                if os.path.basename(f_rel) in ("BUILD.bazel", "BUILD"):
                    cand_bz = git_show(cand_sha, f_rel)
                    cand_p_bz = git_show(cand_parent, f_rel)
                    parent_bz = git_show(parent_sha, f_rel)
                    cand_added_tgts = extract_bazel_target_names(
                        cand_bz, f_rel
                    ) - extract_bazel_target_names(cand_p_bz, f_rel)
                    parent_tgts = extract_bazel_target_names(parent_bz, f_rel)
                    if cand_added_tgts and cand_added_tgts <= parent_tgts:
                        already_in_parent_pkgs.add(os.path.dirname(f_rel))
            if already_in_parent_pkgs:
                overlap = [
                    f
                    for f in overlap
                    if os.path.dirname(f) not in already_in_parent_pkgs
                ]
                subst_overlap = [f for f in overlap if f not in wiring_files]
        cand_mig_pkgs = _extract_cand_migrated_pkgs(cand_parent, cand_sha, cand_msg)
        cand_mig_files = {
            f
            for f in cand_non_target
            if any(f == p or f.startswith(p + "/") for p in cand_mig_pkgs)
        }
        if cand_mig_files:
            owned_overlap = [f for f in subst_overlap if f in cand_mig_files]
            if not owned_overlap:
                continue
            subst_overlap = owned_overlap + [
                f for f in subst_overlap if f not in cand_mig_files
            ]
        if (
            len(cand_non_target) >= 2
            and subst_overlap
            and len(overlap) >= max(2, (len(cand_non_target) + 1) // 2)
        ):
            return (cand_sha, cand_subj, src_label, subst_overlap, overlap)
    return None


# Emit an error when `HEAD` squashes an unlanded prerequisite commit into `HEAD~1..HEAD`.
def check_squashed_prerequisite_commit(sq_info):
    if sq_info is None:
        return
    sq_sha, sq_subj, sq_ref, sq_subst, sq_overlap = sq_info
    restack_target = f"`{sq_ref}` ({sq_sha[:11]})" if sq_ref else f"`{sq_sha[:12]}`"
    restack_rev = sq_ref or sq_sha[:12]
    sample_files = ", ".join(f"'{f}'" for f in sq_subst[:4])
    extra_cnt = len(sq_overlap) - len(sq_subst[:4])
    more_note = f" (+{extra_cnt} more)" if extra_cnt > 0 else ""
    td_list = ", ".join(f"`//{td}`" for td in target_dirs)
    msg_text = (
        f"HEAD ({head_sha[:11]}) is parented on {parent_sha[:11]} without "
        f"prerequisite commit {sq_sha[:11]} ({sq_subj!r}) as a separate parent "
        f"commit, and squashes {len(sq_overlap)} prerequisite file(s) "
        f"({sample_files}{more_note}) directly into `HEAD~1..HEAD`. Every file in "
        "`git diff --name-only HEAD~1 HEAD` is uploaded in this CL's file list "
        "(never dispute out-of-scope findings as belonging to a stacked parent "
        "commit when `HEAD` squashes them)."
    )
    rem_text = (
        f"Re-stack this change on top of {restack_target} as a separate child "
        f"commit so `HEAD~1` is the prerequisite commit and "
        f"`git diff --name-only HEAD~1 HEAD` contains only {td_list} (plus minimal "
        f"caller wiring): e.g. run `git rebase {restack_rev}` (or check out "
        f"`{restack_rev}` and re-apply only {td_list} and caller wiring as a new "
        "commit preserving `Change-Id`), strip squashed prerequisite prose and "
        "foreign `Bazel-Migration-Target:` footers from `HEAD` (`git commit "
        "--amend`), and set `disputed_findings` to `[]`."
    )
    findings.append({
        "source": "cq_reachability",
        "category": "squashed_prerequisite_commit",
        "severity": "error",
        "file": sq_subst[0],
        "line": 1,
        "message": msg_text,
        "remediation": rem_text,
    })


early_head_msg = git_out(["log", "-1", "--format=%B", head_sha]) if head_sha else ""
composite_ref_name, composite_sha = resolve_task_composite_ref(early_head_msg)
squashed_prereq_info = _find_squashed_prerequisite_commit(
    composite_ref_name, composite_sha, early_head_msg
)


# Rebase target with the same precedence as build_rebase_command_hint and prompts/coder.md:
# the task's `refs/planter/composite/<task>` ref when it exists (and HEAD is not already on
# it), else the latest `origin/main`. Returns (description, command).
def rebase_target():
    if composite_ref_name and not (
        composite_sha and head_sha and is_ancestor(composite_sha, head_sha)
    ):
        return f"`{composite_ref_name}`", f"git rebase {composite_ref_name}"
    return "the latest `origin/main`", "git fetch origin main && git rebase origin/main"


# Check whether stacked ancestor commits carry Depends-on metadata or unlanded
# modifications to any BUILD.bazel package directly depended upon by target_dirs.
def _stack_has_active_prerequisite_deps(stack_top_ref):
    if not origin_main or not merge_base_with_origin or not stack_top_ref:
        return False
    stack_msgs = git_out(
        ["log", "--format=%B", f"{merge_base_with_origin}..{stack_top_ref}"]
    )
    if re.search(r"(?im)^Depends[- ]on:", stack_msgs):
        return True
    stack_touched = set(
        git_ws_lines(
            ["diff", "--name-only", f"{merge_base_with_origin}..{stack_top_ref}"]
        )
    )
    target_set = set(target_dirs)
    for td in target_dirs:
        bz_full = os.path.join(workdir, td, "BUILD.bazel")
        if not os.path.isfile(bz_full):
            continue
        try:
            with open(bz_full, "r", encoding="utf-8") as bf:
                bz_src = bf.read()
        except OSError:
            continue
        for dep_pkg, _ in _iter_bazel_dep_pairs_from_src(bz_src, td):
            if not dep_pkg or dep_pkg in target_set:
                continue
            for bfile in ("BUILD.bazel", "BUILD"):
                rel_b = f"{dep_pkg}/{bfile}"
                repo_b = pcl.to_repo_path(rel_b, repo_prefix)
                if rel_b in stack_touched and repo_b and not git_success(
                    ["diff", "--quiet", origin_main, stack_top_ref, "--", repo_b]
                ):
                    return True
    return False


has_stacked_ancestors = bool(
    origin_main
    and parent_sha
    and merge_base_with_origin
    and parent_sha != merge_base_with_origin
    and not is_ancestor(parent_sha, origin_main)
)
drop_obsolete_ancestors = bool(
    has_stacked_ancestors
    and head_is_task_commit
    and not composite_ref_name
    and not re.search(r"(?im)^Depends[- ]on:", early_head_msg)
    and not _stack_has_active_prerequisite_deps("HEAD~1")
    and all_target_bazel_deps_exist_on_origin_main()
)
shared_worktree_tree = ""
if head_sha and (
    (composite_ref_name and composite_sha and not is_ancestor(composite_sha, head_sha))
    or (
        origin_main
        and head_sha != origin_main
        and merge_base_with_origin
        and merge_base_with_origin != origin_main
    )
):
    shared_worktree_tree = compute_worktree_tree_sha()

check_squashed_prerequisite_commit(squashed_prereq_info)
if squashed_prereq_info is None:
    check_composite_stack_alignment(
        composite_ref_name, composite_sha, shared_worktree_tree
    )


# Parse `bazelRuleToGNTemplate` from `build/tools/bazel2gn` Go sources into `{rule: gn_tmpl}`,
# resolving Go string `const` keys declared across non-test `.go` files in `build/tools/bazel2gn`.
def _parse_bazel2gn_rule_map(go_src):
    return pcl.parse_bazel2gn_rule_map(go_src)


# Check whether a 1-based line in BUILD.bazel is preceded by a `# @bazel2gn:skip` comment.
def has_skip_above(lines, line_1based):
    idx = line_1based - 2
    while idx >= 0:
        s = lines[idx].strip() if idx < len(lines) else ""
        if not s:
            idx -= 1
            continue
        if s.startswith("#"):
            if "@bazel2gn:skip" in s:
                return True
            idx -= 1
            continue
        break
    return False


# Extract top-level rule calls `(rule_name, target_name, lineno, is_skipped)` from BUILD.bazel.
def _extract_bazel_rule_calls(bazel_text, filename_hint="<BUILD.bazel>"):
    if not (bazel_text or "").strip():
        return []
    try:
        tree_b = ast.parse(bazel_text, filename=filename_hint)
    except Exception:
        return []
    lines = bazel_text.splitlines()
    non_rule_calls = {
        "load",
        "package",
        "licenses",
        "exports_files",
        "rustc_check_cfg_build_flags",
    }
    calls = []
    for stmt in getattr(tree_b, "body", []):
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            continue
        call = stmt.value
        if not isinstance(call.func, ast.Name):
            continue
        r_name = call.func.id
        if r_name in non_rule_calls:
            continue
        t_name = ""
        for kw in call.keywords:
            if (
                kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                t_name = kw.value.value
                break
        ln = getattr(stmt, "lineno", 1)
        calls.append((r_name, t_name, ln, has_skip_above(lines, ln)))
    return calls


# Load the active worktree's `bazelRuleToGNTemplate` map from `build/tools/bazel2gn`
# (including Go rule-name constants in sibling `.go` files) so unskipped rule calls
# in sentinel-synced BUILD.bazel files can be validated.
def _load_worktree_bazel2gn_rule_map():
    go_src = pcl.read_bazel2gn_go_sources(workdir)
    if go_src:
        parsed = _parse_bazel2gn_rule_map(go_src)
        if parsed:
            return parsed
    return {}


worktree_b2gn_rule_map = _load_worktree_bazel2gn_rule_map()
reported_b2gn_rule_lines = set()

# 3. Check whether the change merges cleanly onto `origin/main` (`git merge-tree --write-tree`).
if origin_main and head_sha and head_sha != origin_main:
    merge_base = merge_base_with_origin or git_out(["merge-base", origin_main, head_sha])
    if merge_base and merge_base != origin_main:
        worktree_tree = shared_worktree_tree or compute_worktree_tree_sha()
        # Check whether upstream origin/main updated `build/tools/bazel2gn` rule mappings
        # relative to merge_base (adding support for skipped rules, or removing/renaming
        # or changing the GN template of an unskipped rule used in BUILD.bazel).
        b2gn_upstream_diff = (
            git_lines(
                ["diff", "--name-only", merge_base, origin_main, "--", "build/tools/bazel2gn"]
            )
            if not repo_prefix
            else []
        )
        if b2gn_upstream_diff:
            base_known = (
                pcl.read_bazel2gn_go_sources(workdir, git_rev=merge_base)
                or git_out(["show", f"{merge_base}:build/tools/bazel2gn/constants.go"])
                or git_out(["show", f"{merge_base}:build/tools/bazel2gn/known_rules.go"])
            )
            main_known = (
                pcl.read_bazel2gn_go_sources(workdir, git_rev=origin_main)
                or git_out(["show", f"{origin_main}:build/tools/bazel2gn/constants.go"])
                or git_out(["show", f"{origin_main}:build/tools/bazel2gn/known_rules.go"])
            )
            base_rule_map = _parse_bazel2gn_rule_map(base_known)
            main_rule_map = _parse_bazel2gn_rule_map(main_known)
            newly_supported_rules = {
                r
                for r, tmpl in main_rule_map.items()
                if tmpl != "noGNEquivalent"
                and base_rule_map.get(r, "noGNEquivalent") == "noGNEquivalent"
            }
            removed_or_changed_rules = {
                r
                for r, tmpl in base_rule_map.items()
                if r not in main_rule_map or main_rule_map[r] != tmpl
            }
            first_td_gn = ""
            matched_new_rules = []
            removed_hit = None
            for td in target_dirs:
                cand_gn = os.path.join(td, "BUILD.gn")
                cand_bz = os.path.join(td, "BUILD.bazel")
                if not (
                    os.path.isfile(os.path.join(workdir, cand_gn))
                    and os.path.isfile(os.path.join(workdir, cand_bz))
                ):
                    continue
                try:
                    with open(os.path.join(workdir, cand_bz), "r", encoding="utf-8") as bf:
                        bz_txt = bf.read()
                    with open(os.path.join(workdir, cand_gn), "r", encoding="utf-8") as gf:
                        gn_txt = gf.read()
                except OSError:
                    continue
                if newly_supported_rules and not first_td_gn:
                    used_new = sorted(
                        r
                        for r in newly_supported_rules
                        if re.search(r"\b" + re.escape(r) + r"\s*\(", bz_txt)
                    )
                    if used_new and ("@bazel2gn:skip" in bz_txt or not SENTINEL_RE.search(gn_txt)):
                        first_td_gn = cand_gn
                        matched_new_rules = used_new
                if main_rule_map and SENTINEL_RE.search(gn_txt) and removed_hit is None:
                    for r_name, _, r_ln, is_sk in _extract_bazel_rule_calls(bz_txt, cand_bz):
                        if not is_sk and (
                            r_name in removed_or_changed_rules or r_name not in main_rule_map
                        ):
                            removed_hit = (cand_bz, r_ln, r_name, td)
                            break
            if first_td_gn and matched_new_rules:
                rules_desc = ", ".join(f"`{r}`" for r in matched_new_rules)
                findings.append({
                    "source": "cq_reachability",
                    "category": "upstream_rebase_conflict",
                    "severity": "error",
                    "file": first_td_gn,
                    "line": 1,
                    "message": (
                        f"Checkout base {merge_base[:11]} is behind upstream `origin/main` "
                        f"({origin_main[:11]}), which adds `build/tools/bazel2gn` rule "
                        f"conversion support for {rules_desc} used in this package. "
                        "Migrating on a stale base leaves parallel hand-written target "
                        "definitions in `BUILD.gn`."
                    ),
                    "remediation": (
                        f"Rebase the checkout onto {rebase_target()[0]} before running "
                        "`fx bazel2gn`: stash any uncommitted or untracked worktree edits "
                        f"with `git stash push -u -m planter-wip`, run `{rebase_target()[1]}`, restore "
                        "stashed edits with `git stash pop`, resolve any conflicts keeping "
                        "both upstream and migration changes, remove obsolete "
                        "`# @bazel2gn:skip` annotations and parallel `BUILD.gn` definitions "
                        "above `## BAZEL2GN SENTINEL`, and re-run `fx bazel2gn`."
                    ),
                })
            if removed_hit is not None:
                hit_bz, hit_ln, hit_rule, hit_td = removed_hit
                reported_b2gn_rule_lines.add((hit_bz, hit_ln))
                findings.append({
                    "source": "cq_reachability",
                    "category": "upstream_rebase_conflict",
                    "severity": "error",
                    "file": hit_bz,
                    "line": hit_ln,
                    "message": (
                        f"Checkout base {merge_base[:11]} is behind upstream `origin/main` "
                        f"({origin_main[:11]}), where `build/tools/bazel2gn/constants.go` "
                        f"removed, renamed, or changed the GN conversion of `{hit_rule}` "
                        f"used in '{hit_bz}', causing `verify_bazel2gn` in CQ to fail."
                    ),
                    "remediation": (
                        f"Rebase the checkout onto {rebase_target()[0]} (`{rebase_target()[1]}`), "
                        f"update '{hit_bz}' to load and call "
                        "the current rule in `build/tools/bazel2gn/constants.go`, and re-run "
                        f"`fx bazel2gn -d {hit_td}`."
                    ),
                })
        if worktree_tree:
            mt_proc = subprocess.run(
                [
                    "git",
                    "-C",
                    git_root,
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    f"--merge-base={merge_base}",
                    origin_main,
                    worktree_tree,
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                check=False,
            )
            if mt_proc.returncode != 0:
                conflicted_files, conflict_msgs = parse_merge_tree_conflicts(
                    mt_proc.stdout
                )
                first_file = conflicted_files[0] if conflicted_files else ""
                files_desc = (
                    ", ".join(f"'{f}'" for f in conflicted_files)
                    if conflicted_files
                    else "modified files"
                )
                detail_desc = (
                    f" ({'; '.join(conflict_msgs)})" if conflict_msgs else ""
                )
                # Identify when merge conflicts come from stacked parent commits in merge_base..HEAD.
                stack_note = ""
                if has_stacked_ancestors and conflicted_files:
                    anc_files = set(
                        git_ws_lines(["diff", "--name-only", f"{merge_base}..HEAD"])
                    )
                    anc_conf = [f for f in conflicted_files if f in anc_files]
                    if anc_conf:
                        anc_desc = ", ".join(f"'{f}'" for f in anc_conf)
                        stack_note = (
                            f" (originating in stacked prerequisite commit(s) "
                            f"`{merge_base[:11]}..HEAD` in {anc_desc})"
                        )
                msg_text = (
                    f"Change based on {merge_base[:11]} has a merge conflict "
                    f"with upstream `origin/main` ({origin_main[:11]}) in "
                    f"{files_desc}{stack_note}{detail_desc}, which causes Gerrit CQ "
                    "(`checkout|jiri patch`) to fail across all builders "
                    "with `Failed to rebase`."
                )
                rem_text = (
                    build_rebase_command_hint(
                        composite_ref_name,
                        has_stacked_ancestors,
                        drop_obsolete_ancestors,
                    )
                    + modify_delete_conflict_hint(conflict_msgs)
                    + migrated_build_gn_conflict_hint(conflicted_files)
                )
                findings.append({
                    "source": "cq_reachability",
                    "category": "upstream_rebase_conflict",
                    "severity": "error",
                    "file": first_file,
                    "line": 1,
                    "message": msg_text,
                    "remediation": rem_text,
                })
            else:
                mt_lines = [l.strip() for l in (mt_proc.stdout or "").splitlines() if l.strip()]
                merged_tree = (
                    mt_lines[0]
                    if mt_lines and re.fullmatch(r"[0-9a-f]{40}", mt_lines[0])
                    else ""
                )
                if merged_tree:
                    upstream_touched = set(
                        git_ws_lines(["diff", "--name-only", merge_base, origin_main])
                    )
                    for rel_p in sorted(changed_files & upstream_touched):
                        if not (
                            rel_p.endswith((".gn", ".gni"))
                            or os.path.basename(rel_p) in ("BUILD.bazel", "BUILD")
                        ):
                            continue
                        merged_txt = git_show(merged_tree, rel_p)
                        if not merged_txt:
                            continue
                        if rel_p.endswith((".gn", ".gni")):
                            m_gn_dups = find_gn_duplicate_list_assignments(merged_txt)
                            if m_gn_dups and not worktree_gn_dups.get(rel_p):
                                var_name, prev_ln, cur_ln = m_gn_dups[0]
                                findings.append({
                                    "source": "cq_reachability",
                                    "category": "upstream_rebase_conflict",
                                    "severity": "error",
                                    "file": rel_p,
                                    "line": cur_ln,
                                    "message": (
                                        f"3-way merge of '{rel_p}' with upstream `origin/main` "
                                        f"({origin_main[:11]}) produces duplicate non-empty "
                                        f"`{var_name} = [...]` assignments (lines {prev_ln} and "
                                        f"{cur_ln}), which causes Gerrit CQ (`gn gen`) to fail "
                                        "with `Replacing nonempty list`."
                                    ),
                                    "remediation": (
                                        f"Rebase onto {rebase_target()[0]} (`{rebase_target()[1]}`) "
                                        "and deduplicate the "
                                        f"`{var_name} = [...]` assignment in '{rel_p}' so "
                                        f"`{var_name}` is assigned only once."
                                    ),
                                })
                        else:
                            m_bz_dups = find_bazel_duplicate_targets(merged_txt, rel_p)
                            if m_bz_dups and not worktree_bz_dups.get(rel_p):
                                t_name, rule_name, prev_ln, cur_ln = m_bz_dups[0]
                                findings.append({
                                    "source": "cq_reachability",
                                    "category": "upstream_rebase_conflict",
                                    "severity": "error",
                                    "file": rel_p,
                                    "line": cur_ln,
                                    "message": (
                                        f"3-way merge of '{rel_p}' with upstream `origin/main` "
                                        f"({origin_main[:11]}) produces duplicate "
                                        f"`{rule_name}(name = \"{t_name}\")` definitions "
                                        f"(lines {prev_ln} and {cur_ln})."
                                    ),
                                    "remediation": (
                                        f"Rebase onto {rebase_target()[0]} (`{rebase_target()[1]}`) "
                                        "and merge the duplicate "
                                        f"`{rule_name}(name = \"{t_name}\")` blocks in '{rel_p}' "
                                        "into a single target definition."
                                    ),
                                })
                    # Flag target directories where upstream origin/main modified BUILD or
                    # source files since merge_base that are not yet reflected in the
                    # worktree (so a 3-way merge changes files under `td` relative to
                    # `worktree_tree`, leaving BUILD.bazel and bazel2gn output out of sync).
                    for td in target_dirs:
                        td_upstream = sorted(
                            u for u in upstream_touched if u.startswith(td + "/")
                        )
                        if not td_upstream:
                            continue
                        td_spec = pcl.to_repo_pathspec(td, repo_prefix)
                        td_merged_diff = (
                            git_ws_lines(
                                [
                                    "diff",
                                    "--name-only",
                                    worktree_tree,
                                    merged_tree,
                                    "--",
                                    td_spec,
                                ]
                            )
                            if td_spec is not None
                            else []
                        )
                        if not td_merged_diff:
                            continue
                        td_bz = f"{td}/BUILD.bazel"
                        rep_file = (
                            td_bz
                            if os.path.isfile(os.path.join(workdir, td_bz))
                            else td_upstream[0]
                        )
                        touched_list = ", ".join(f"'{u}'" for u in td_upstream[:4])
                        findings.append({
                            "source": "cq_reachability",
                            "category": "upstream_rebase_conflict",
                            "severity": "error",
                            "file": rep_file,
                            "line": 1,
                            "message": (
                                f"Upstream `origin/main` ({origin_main[:11]}) modified "
                                f"{touched_list} in target package `//{td}` since checkout "
                                f"base {merge_base[:11]}. A 3-way git merge updates those "
                                f"files without updating '{td_bz}' or re-running "
                                "`fx bazel2gn`, leaving stale dependencies (such as unused "
                                "Rust crate dependencies) or `verify_bazel2gn` drift in CQ."
                            ),
                            "remediation": (
                                f"Rebase onto {rebase_target()[0]} (`{rebase_target()[1]}`), "
                                "update "
                                f"'{td_bz}' to match upstream's changes in `//{td}`, and "
                                f"re-run `fx bazel2gn -d {td}` (or if `origin/main` already "
                                f"landed the full migration of `//{td}` so no local changes "
                                "are needed, leave the checkout clean on `origin/main` with "
                                "`modified_files: []`, `test_footers: [\"fx lint\"]`, and "
                                "`disputed_findings: []` -- never disputing "
                                "`empty_migration_diff` -- and note the upstream landing "
                                "in `CoderReport.summary`)."
                            ),
                        })

# Check whether all Bazel-Migration-Target entries and modified BUILD.bazel targets of a
# local ancestor commit have actually landed on origin/main since merge_base (and not just
# pre-existing exports_files / expect_includes stub files).
def _ancestor_targets_landed_on_main(anc, anc_msg, merge_base, origin_main, up_files):
    if composite_sha and is_ancestor(anc, composite_sha):
        return False
    mig_pairs = [
        (
            m.group(1).strip("/"),
            (m.group(2) or os.path.basename(m.group(1).strip("/"))).strip(),
        )
        for m in re.finditer(
            r"^Bazel-Migration-Target:\s*//([^:\s]+)(?::([^\s]+))?",
            anc_msg,
            re.M,
        )
        if m.group(1).strip("/")
    ]
    anc_bz_files = [
        f
        for f in git_ws_lines(["diff-tree", "--no-commit-id", "--name-only", "-r", anc])
        if os.path.basename(f) in ("BUILD.bazel", "BUILD")
    ]
    if not mig_pairs and not anc_bz_files:
        return False
    added_any_target = False
    for rel_bz in anc_bz_files:
        if rel_bz not in up_files:
            return False
        anc_bz = git_show(anc, rel_bz)
        parent_anc_bz = git_show(f"{anc}~1", rel_bz)
        main_bz = git_show(origin_main, rel_bz)
        anc_tgts = extract_bazel_target_names(anc_bz, rel_bz)
        parent_anc_tgts = extract_bazel_target_names(parent_anc_bz, rel_bz)
        main_tgts = extract_bazel_target_names(main_bz, rel_bz)
        if not anc_tgts or not (anc_tgts <= main_tgts):
            return False
        if anc_tgts - parent_anc_tgts:
            added_any_target = True
    for pkg, tgt in mig_pairs:
        if f"{pkg}/BUILD.bazel" not in up_files and f"{pkg}/BUILD" not in up_files:
            return False
        if not _bazel_dep_target_exists_on_ref(origin_main, pkg, tgt):
            return False
        if not _bazel_dep_target_exists_on_ref(merge_base, pkg, tgt):
            added_any_target = True
        anc_bz = git_show(anc, f"{pkg}/BUILD.bazel") or git_show(
            anc, f"{pkg}/BUILD"
        )
        main_bz = git_show(origin_main, f"{pkg}/BUILD.bazel") or git_show(
            origin_main, f"{pkg}/BUILD"
        )
        anc_tgts = extract_bazel_target_names(anc_bz, f"{pkg}/BUILD.bazel")
        main_tgts = extract_bazel_target_names(main_bz, f"{pkg}/BUILD.bazel")
        if anc_tgts and not (anc_tgts <= main_tgts):
            return False
    return added_any_target


# Validate manual `Depends-on:` / `Depends-On:` footer spelling, value, and trailer placement
# per //docs/development/source_code/dependent_changes.md (while ignoring Planter's uploader-
# generated `Depends on:\n- task <slug> ...` block) so Gerrit CQ (`tricium` and `jiri patch`)
# never ignores manual prose `Depends on:` blocks or non-Change-Id values.
def _find_malformed_depends_on(msg_text):
    msg_lines = msg_text.rstrip().splitlines()
    if not msg_lines:
        return None
    last_para_start = len(msg_lines)
    for i in range(len(msg_lines) - 1, -1, -1):
        if not msg_lines[i].strip():
            last_para_start = i + 1
            break
    cand_re = re.compile(
        r"^(?:[-*]\s+)?(?:Depends[- ][oO]n|[dD]epends-[oO]n|DEPENDS[- _]ON)\s*:"
    )
    valid_re = re.compile(r"^Depends-[oO]n:\s+(?:[a-z0-9-]+:)?I[0-9a-f]{40}\s*$")
    idx = 0
    while idx < len(msg_lines):
        raw = msg_lines[idx]
        if not cand_re.match(raw):
            idx += 1
            continue
        cont_end = idx + 1
        while cont_end < len(msg_lines) and msg_lines[cont_end].startswith(
            (" ", "\t", "- ", "* ")
        ):
            cont_end += 1
        cont_block = "\n".join(msg_lines[idx + 1 : cont_end])
        if (
            re.fullmatch(r"(?i)Depends on:\s*", raw)
            and cont_block
            and not re.sub(
                r"(?im)^[ \t]*[-*][ \t]*task[ \t]+[A-Za-z0-9_.-]+[^\n]*(?:\n[ \t]+(?![-*]\s)[^\n]*)*",
                "",
                cont_block,
            ).strip()
        ):
            idx = cont_end
            continue
        has_cont = cont_end > idx + 1
        if not raw.startswith(("Depends-on:", "Depends-On:")):
            return (
                idx + 1,
                raw.strip(),
                "uses non-standard key spelling instead of case-sensitive "
                "`Depends-on:` or `Depends-On:`",
            )
        if idx < last_para_start:
            return (
                idx + 1,
                raw.strip(),
                "appears outside the final contiguous trailer paragraph "
                "(separated from `Change-Id:` by a blank line)",
            )
        if not valid_re.match(raw) or has_cont:
            return (
                idx + 1,
                raw.strip(),
                "does not specify a single bare `[<host>:]I<40-hex>` Gerrit "
                "Change-Id on one line",
            )
        idx = cont_end
    return None


landed_depends_on_pkgs = set()


# Collect in-tree Bazel package directories touched (`BUILD.bazel` or `BUILD`) by a commit.
def _collect_commit_bazel_pkgs(commit_sha):
    if not commit_sha:
        return set()
    pkgs = set()
    for path in git_ws_lines(
        ["diff-tree", "--no-commit-id", "--name-only", "-r", commit_sha]
    ):
        if os.path.basename(path) in ("BUILD.bazel", "BUILD"):
            pkg = os.path.dirname(path).strip("/")
            if pkg:
                pkgs.add(pkg)
    return pkgs


# Check whether HEAD is stacked on a local ancestor commit that has already landed on
# origin/main, carries a landed or malformed 'Depends on:' / 'Depends-on:' reference,
# or dropped a local stacked prerequisite commit referenced by 'Depends on:' / 'Depends-on:'.
def check_landed_ancestor_commits(merge_base, origin_main, parent_sha, head_sha):
    # When HEAD is an ancestor of origin/main (merge_base == head_sha), there are no
    # local commits ahead of origin/main (e.g. uncommitted working-tree edits on top
    # of a base commit after origin/main advanced).
    if not merge_base or merge_base == head_sha:
        return
    landed_ancestors = []
    upstream_log = ""
    if merge_base != origin_main:
        upstream_log = git_out(
            ["log", "--format=%H%n%B%n---END---", f"{merge_base}..{origin_main}"]
        )
    if (
        parent_sha
        and merge_base != origin_main
        and merge_base != parent_sha
        and is_ancestor(merge_base, parent_sha)
    ):
        upstream_cids = set(
            re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", upstream_log, re.M)
        )
        upstream_files = set(git_ws_lines(["diff", "--name-only", merge_base, origin_main]))
        cherry_lines = git_lines(["cherry", origin_main, parent_sha, merge_base])
        cherry_landed = {
            line[2:].strip() for line in cherry_lines if line.startswith("- ")
        }
        for anc in git_lines(["rev-list", f"{merge_base}..{parent_sha}"]):
            anc_msg = git_out(["log", "-1", "--format=%B", anc])
            anc_cids = set(
                re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", anc_msg, re.M)
            )
            anc_pkgs_on_main = _ancestor_targets_landed_on_main(
                anc, anc_msg, merge_base, origin_main, upstream_files
            )
            if anc in cherry_landed or (anc_cids & upstream_cids) or anc_pkgs_on_main:
                anc_subj = (
                    anc_msg.splitlines()[0] if anc_msg.splitlines() else anc[:11]
                )
                landed_ancestors.append((anc[:11], anc_subj))

    # Only inspect HEAD's commit message for 'Depends on:' when HEAD is a task commit.
    head_msg = (
        git_out(["log", "-1", "--format=%B", head_sha])
        if head_sha and head_is_task_commit
        else ""
    )
    if re.search(r"(?m)^Reviewed-on:\s+\S+", head_msg) and not head_touches_target:
        return
    head_cids = set(re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", head_msg, re.M))
    stale_depends_on = []
    unlanded_depends_on = []
    unlanded_same_host_cids = []
    # Extract only explicit 'Depends on:' / 'Depends-on:' lines and bulleted/indented blocks
    # so Gerrit 'Reviewed-on:' footers or prose URLs in the commit body are not misread.
    dep_cont_re = (
        r"(?:[ \t]*[-*].*|[ \t]+\S.*"
        r"|(?:https?://|fxrev\.dev/|fxr/|I[0-9a-f]{40}\b).*)"
    )
    dep_section_re = re.compile(
        r"(?im)^(?:[-*]\s+)?Depends[- ]on:[ \t]*([^\n]*)"
        r"(?:\n((?:" + dep_cont_re + r"(?:\n|$))+))?"
    )
    dep_text = "\n".join(
        f"{m.group(1) or ''}\n{m.group(2) or ''}"
        for m in dep_section_re.finditer(head_msg)
    )
    dep_cl_re = (
        r"(?:fxrev\.dev|fxr|fuchsia-review\.googlesource\.com/c/fuchsia/\+)/(\d+)"
    )
    # Planter's uploader (`dependsOnBlock`) regenerates `- task <slug> (CL ...)` bullets from
    # `task.depends_on` on every upload even after the prerequisite task lands; ignore those
    # Planter-managed bullets (including 72-char wrapped continuation lines) for `stale_depends_on`
    # so post-ack uploads do not bounce.
    manual_dep_text = re.sub(
        r"(?im)^[ \t]*[-*][ \t]*task[ \t]+[A-Za-z0-9_.-]+[^\n]*(?:\n[ \t]+(?![-*]\s)[^\n]*)*",
        "",
        dep_text,
    )
    manual_cl_nums = set(re.findall(dep_cl_re, manual_dep_text))
    manual_cids = set(re.findall(r"\b(I[0-9a-f]{40})\b", manual_dep_text))
    unlanded_manual_deps = []
    for cl_num in re.findall(dep_cl_re, dep_text):
        rev_pat = r"Reviewed-on:[^\n]*/\+/" + re.escape(cl_num) + r"\b"
        ref = f"fxrev.dev/{cl_num}"
        landed_cl_sha = git_out(
            [
                "log",
                "-1",
                "--since=90.days.ago",
                "--format=%H",
                f"--grep=Reviewed-on: .*/+/{cl_num}\\b",
                origin_main,
            ]
        )
        if landed_cl_sha or re.search(rev_pat, upstream_log):
            if landed_cl_sha:
                landed_depends_on_pkgs.update(
                    _collect_commit_bazel_pkgs(landed_cl_sha)
                )
            if cl_num in manual_cl_nums and ref not in stale_depends_on:
                stale_depends_on.append(ref)
        else:
            if ref not in unlanded_depends_on:
                unlanded_depends_on.append(ref)
            if cl_num in manual_cl_nums and ref not in unlanded_manual_deps:
                unlanded_manual_deps.append(ref)

    for task_cl_num in re.findall(r"\bCL\s+(\d+)\b", dep_text):
        task_cl_sha = git_out(
            [
                "log",
                "-1",
                "--since=90.days.ago",
                "--format=%H",
                f"--grep=Reviewed-on: .*/+/{task_cl_num}\\b",
                origin_main,
            ]
        )
        if task_cl_sha:
            landed_depends_on_pkgs.update(_collect_commit_bazel_pkgs(task_cl_sha))

    # Check Change-Id references in 'Depends on:' sections against origin/main.
    # Cross-host prefixes (`<host>:I<hex>`) are kept for remediation hints.
    unlanded_cid_hosts = {}
    for host_pfx, cid in re.findall(r"(?:([a-z0-9-]+):)?\b(I[0-9a-f]{40})\b", dep_text):
        if cid in head_cids:
            continue
        landed_sha = git_out(
            [
                "log",
                "-1",
                "--since=90.days.ago",
                "--format=%H",
                f"--grep=^Change-Id: {cid}$",
                origin_main,
            ]
        )
        if landed_sha:
            landed_depends_on_pkgs.update(_collect_commit_bazel_pkgs(landed_sha))
            if cid in manual_cids and cid not in stale_depends_on:
                stale_depends_on.append(cid)
        else:
            if cid not in unlanded_depends_on:
                unlanded_depends_on.append(cid)
            if cid in manual_cids and cid not in unlanded_manual_deps:
                unlanded_manual_deps.append(cid)
            if host_pfx:
                unlanded_cid_hosts.setdefault(cid, host_pfx)
            if not host_pfx and cid not in unlanded_same_host_cids:
                unlanded_same_host_cids.append(cid)

    # Check that unlanded same-host 'Depends on:' Change-Ids and Gerrit CL refs are stacked
    # in git ancestry (`merge_base..parent_sha`). Gerrit CQ/Tricium builds HEAD's git tree
    # and ignores prose 'Depends on:' lines; parented directly on origin/main, HEAD
    # either lacks the prerequisite tree or squashes the prerequisite CL into HEAD.
    stack_commits = []
    stack_cids = set()
    if parent_sha and merge_base != parent_sha and is_ancestor(merge_base, parent_sha):
        stack_commits = git_lines(["rev-list", f"{merge_base}..{parent_sha}"])
        stack_log = git_out(["log", "--format=%B", f"{merge_base}..{parent_sha}"])
        stack_cids = set(re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", stack_log, re.M))
    unlanded_cids = [
        item for item in unlanded_depends_on if re.fullmatch(r"I[0-9a-f]{40}", item)
    ]
    unlanded_cl_refs = [
        item for item in unlanded_depends_on if not re.fullmatch(r"I[0-9a-f]{40}", item)
    ]
    unpaired_cl_refs = []
    for cl_ref in unlanded_cl_refs:
        cl_num = cl_ref.rsplit("/", 1)[-1]
        paired = any(
            re.search(r"\b" + re.escape(cl_num) + r"\b", dep_ln)
            and any(cid in dep_ln for cid in unlanded_cids)
            for dep_ln in dep_text.splitlines()
        )
        if not paired:
            unpaired_cl_refs.append(cl_ref)
    unstacked_prereqs = []
    matched_stack_cids = set()
    for cid in unlanded_same_host_cids:
        if cid in stack_cids:
            matched_stack_cids.add(cid)
            continue
        local_prereq = git_out(
            ["log", "--all", "--reflog", "-1", "--format=%H", f"--grep=^Change-Id: {cid}$"]
        )
        unstacked_prereqs.append((cid, local_prereq[:12] if local_prereq else ""))
    landed_anc_shas = {sha for sha, _ in landed_ancestors}
    unmatched_unlanded_stack = 0
    for s_sha in stack_commits:
        if s_sha[:11] in landed_anc_shas:
            continue
        s_msg = git_out(["log", "-1", "--format=%B", s_sha])
        s_cids = set(re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", s_msg, re.M))
        if s_cids & matched_stack_cids:
            continue
        unmatched_unlanded_stack += 1
    missing_cl_count = len(unpaired_cl_refs) - unmatched_unlanded_stack
    if missing_cl_count > 0 and unpaired_cl_refs:
        fallback_sha = (
            composite_sha[:12]
            if (composite_sha and not is_ancestor(composite_sha, head_sha))
            else ""
        )
        for cl_ref in unpaired_cl_refs[:missing_cl_count]:
            unstacked_prereqs.append((cl_ref, fallback_sha))
    if unstacked_prereqs and squashed_prereq_info is None:
        prereq_desc = ", ".join(
            f"{ref} (local commit {sha})" if sha else ref
            for ref, sha in unstacked_prereqs
        )
        first_sha = (
            composite_ref_name
            if (
                composite_ref_name
                and composite_sha
                and not is_ancestor(composite_sha, head_sha)
            )
            else next((sha for _, sha in unstacked_prereqs if sha), "<prereq_commit>")
        )
        wiring_set = _ancestor_wiring_build_files()
        squashed_extra = sorted(
            f
            for f in head_commit_files
            if not any(f == td or f.startswith(td + "/") for td in target_dirs)
            and f not in wiring_set
        )
        squash_detail = ""
        if len(squashed_extra) >= 2:
            sample_ex = ", ".join(f"'{f}'" for f in squashed_extra[:4])
            squash_detail = (
                f" Instead, `HEAD~1..HEAD` directly modifies {len(squashed_extra)} "
                f"non-target file(s) ({sample_ex}), squashing prerequisite changes "
                "into this CL's file list (never dispute those files as belonging to "
                "a stacked parent commit)."
            )
        findings.append({
            "source": "cq_reachability",
            "category": "unstacked_depends_on_commit",
            "severity": "error",
            "file": "/COMMIT_MSG",
            "line": 1,
            "message": (
                f"Commit message lists unlanded `Depends on:` prerequisite(s) "
                f"{prereq_desc}, but those commit(s) are missing from `HEAD`'s "
                f"parent git ancestry (`origin/main..HEAD~1`).{squash_detail} Gerrit "
                "CQ/Tricium ignores prose `Depends on:` lines and tests `HEAD`'s git "
                "tree directly."
            ),
            "remediation": (
                f"Re-stack `HEAD` on top of the prerequisite commit (`git rebase "
                f"{first_sha}`, or fetch the open prerequisite CL and cherry-pick/"
                "re-apply only this task's changes as a separate child commit "
                "preserving `Change-Id`) so `HEAD~1` is the prerequisite commit and "
                "`git diff --name-only HEAD~1 HEAD` contains only this task's files, "
                "or if the prerequisite CL has since landed, rebase onto "
                f"{rebase_target()[0]} (`{rebase_target()[1]}`) and remove `Depends on:`."
            ),
        })

    if landed_ancestors or stale_depends_on:
        anc_desc = ", ".join(f"{sha} ({subj!r})" for sha, subj in landed_ancestors)
        dep_desc = ", ".join(stale_depends_on)
        msg_parts = []
        if landed_ancestors:
            msg_parts.append(
                f"HEAD is stacked on local ancestor commit(s) {anc_desc} that have "
                f"already landed on `origin/main` ({origin_main[:11]}), leaving the "
                "branch diverged from `origin/main` on a closed prerequisite change."
            )
        if stale_depends_on:
            msg_parts.append(
                f"Commit message still lists `Depends on:` {dep_desc}, which has "
                "already landed on `origin/main`."
            )
        rem_parts = []
        if landed_ancestors:
            if drop_obsolete_ancestors:
                rem_parts.append(
                    "All in-tree Bazel dependencies of this package already exist on "
                    "`origin/main`: run `git fetch origin main && git rebase --onto "
                    "origin/main HEAD~1` (preserving the existing `Change-Id`) to "
                    "detach `HEAD` from the landed/superseded ancestor stack onto "
                    "`origin/main`, and revert any redundant edit to shared `.bzl` "
                    "rules under `build/bazel/rules/` (`git checkout origin/main -- "
                    "<file>`)."
                )
            else:
                rem_parts.append(
                    "Run `git fetch origin main && git rebase origin/main` so git drops the "
                    "already-landed prerequisite commit(s) and rebases onto `origin/main`, "
                    "then re-run the build and `run_checks.sh` (dropping any stale "
                    "`build_failure_*` dispute that no longer reproduces)."
                )
        if stale_depends_on and not landed_ancestors and merge_base != origin_main:
            rem_parts.append(
                "Run `git fetch origin main && git rebase origin/main` so `HEAD` picks up "
                "the landed prerequisite and current `origin/main`, then re-run the build "
                "and `run_checks.sh` (dropping any stale `build_failure_*` dispute that no "
                "longer reproduces)."
            )
        if stale_depends_on:
            if unlanded_depends_on:
                keep_desc = ", ".join(unlanded_depends_on)
                rem_parts.append(
                    f"Remove the landed `Depends on:` entry/entries ({dep_desc}) from "
                    f"the commit message with `git commit --amend` while keeping still-"
                    f"unmerged `Depends on:` entry/entries ({keep_desc}), any local "
                    "unmerged prerequisite ancestor commit(s), and the existing "
                    "`Change-Id`."
                )
            else:
                rem_parts.append(
                    f"Remove the obsolete `Depends on:` block ({dep_desc}) from the "
                    "commit message with `git commit --amend` (preserving the existing "
                    "`Change-Id`)."
                )
        findings.append({
            "source": "cq_reachability",
            "category": "stale_landed_parent_commit",
            "severity": "error",
            "file": "/COMMIT_MSG",
            "line": 1,
            "message": " ".join(msg_parts),
            "remediation": " ".join(rem_parts),
        })

    malformed_dep = _find_malformed_depends_on(head_msg)
    if malformed_dep is not None and (not stale_depends_on or unlanded_manual_deps):
        bad_ln, bad_line, bad_reason = malformed_dep
        trailer_hint = (
            ", ".join(
                f"`Depends-on: {unlanded_cid_hosts[c]}:{c}`"
                if unlanded_cid_hosts.get(c)
                else f"`Depends-on: {c}`"
                for c in unlanded_cids
            )
            if unlanded_cids
            else "`Depends-on: [<host>:]I<40-hex>`"
        )
        findings.append({
            "source": "cq_reachability",
            "category": "malformed_depends_on_footer",
            "severity": "error",
            "file": "/COMMIT_MSG",
            "line": bad_ln,
            "message": (
                f"Commit message line {bad_ln} (`{bad_line}`) {bad_reason}. "
                "Fuchsia Gerrit CQ (`tricium` and `jiri patch`) ignores manual prose "
                "`Depends on:` blocks, body lines, and integer CL numbers, so "
                "presubmit patches this CL without the prerequisite change and "
                "fails analysis (e.g. `no such package` in `tests.json` cquery)."
            ),
            "remediation": (
                "First run `git fetch origin main` (and `git rebase origin/main`, "
                "deleting any manual `Depends on:` block if the prerequisite CL has landed). "
                "Otherwise, per `//docs/development/source_code/dependent_changes.md`, "
                f"replace the manual prose `Depends on:` section with {trailer_hint} in the "
                "final contiguous footer paragraph right above `Change-Id:` (with no "
                "blank lines between footers), and for same-repository Bazel "
                "dependencies keep the prerequisite commit stacked in "
                "`origin/main..HEAD~1` (or revert premature migration edits with "
                "`modified_files: []` if blocked by an unstacked upstream CL)."
            ),
        })


# Check that in-tree Bazel dependency packages exist on disk and on origin/main when standalone.
def is_non_dependency_bazel_label(val):
    if (
        not val.startswith("//")
        or val == "//..."
        or val.startswith("-//")
        or val.startswith(
            (
                "//build",
                "//tools",
                "//conditions:",
                "//visibility:",
                "//command_line_option:",
            )
        )
        or val.endswith((":__pkg__", ":__subpackages__", "/..."))
        or bool(re.search(r"\s", val))
    ):
        return True
    return False


# Collect AST node IDs belonging to non-dependency attributes or package_group specifications.
def collect_non_dep_ast_node_ids(tree):
    return pcl.collect_non_dep_ast_node_ids(tree)


# Check whether a BUILD.bazel source only contains file exports / package metadata
# (no rule or macro target calls that could dynamically generate targets).
def _is_exports_only_bazel_file(bazel_text, filename_hint="<BUILD.bazel>"):
    if not (bazel_text or "").strip():
        return False
    try:
        tree_b = ast.parse(bazel_text, filename=filename_hint)
    except Exception:
        return False
    meta_calls = {"load", "package", "package_group", "licenses", "exports_files"}
    for node in ast.walk(tree_b):
        if isinstance(node, ast.Call):
            fn = (
                node.func.id
                if isinstance(node.func, ast.Name)
                else (node.func.attr if isinstance(node.func, ast.Attribute) else "")
            )
            if fn and fn not in meta_calls:
                return False
    return True


def check_unlanded_bazel_dependencies(origin_main, parent_sha):
    if not origin_main or not head_is_task_commit:
        return
    is_standalone_on_origin = parent_sha == origin_main or is_ancestor(
        parent_sha, origin_main
    )
    missing_packages = set()
    checked_targets = set()
    for td in target_dirs:
        bazel_rel = os.path.join(td, "BUILD.bazel")
        bazel_full = os.path.join(workdir, bazel_rel)
        if not os.path.isfile(bazel_full):
            continue
        try:
            with open(bazel_full, "r", encoding="utf-8") as f:
                bazel_src = f.read()
            tree = ast.parse(bazel_src, filename=bazel_rel)
        except Exception:
            continue

        non_dep_nodes = collect_non_dep_ast_node_ids(tree)

        for node in ast.walk(tree):
            if id(node) in non_dep_nodes:
                continue
            if not isinstance(node, ast.Constant) or not isinstance(node.value, str):
                continue
            val = node.value.strip()
            if is_non_dependency_bazel_label(val):
                continue
            parts = split_label(val, td)
            if not parts:
                continue
            dep_pkg, dep_tgt_name = parts[0], (parts[1] if len(parts) > 1 else "")
            if (
                not dep_pkg
                or dep_pkg in ("conditions", "visibility", "command_line_option")
                or dep_pkg == td
                or dep_pkg in target_dirs
                or dep_pkg in missing_packages
                or (dep_pkg, dep_tgt_name) in checked_targets
            ):
                continue
            checked_targets.add((dep_pkg, dep_tgt_name))

            # Defer packages missing from the worktree to check_missing_bazel_dep_packages,
            # which distinguishes landed origin/main and composite-stack packages from truly
            # unmigrated dependencies without emitting a duplicate conflicting finding.
            dep_bazel_rel = os.path.join(dep_pkg, "BUILD.bazel")
            dep_build_rel = os.path.join(dep_pkg, "BUILD")
            on_disk = os.path.isfile(
                os.path.join(workdir, dep_bazel_rel)
            ) or os.path.isfile(os.path.join(workdir, dep_build_rel))
            if not on_disk:
                missing_packages.add(dep_pkg)
                continue

            # Skip dependency packages or target files added/modified in HEAD (co-migrated
            # in this CL) or committed in a stacked ancestor when not standalone on origin/main.
            co_migrated_files = (
                set(head_commit_files)
                if (head_touches_target and not wt_touches_target)
                else changed_files
            )
            dep_target_rel = f"{dep_pkg}/{dep_tgt_name}" if dep_tgt_name else ""
            dep_in_head = (
                dep_bazel_rel in co_migrated_files
                or dep_build_rel in co_migrated_files
                or (
                    dep_target_rel
                    and dep_target_rel in co_migrated_files
                    and (
                        _bazel_dep_target_exists_on_ref(origin_main, dep_pkg)
                        or _bazel_dep_target_exists_on_ref(head_sha, dep_pkg)
                    )
                )
                or (
                    not is_standalone_on_origin
                    and (
                        git_cat_file_exists(head_sha, dep_bazel_rel)
                        or git_cat_file_exists(head_sha, dep_build_rel)
                    )
                )
            )
            if dep_in_head:
                continue

            # Skip dependency packages residing in a nested jiri git repository /
            # submodule outside the root repository.
            if is_nested_git_repo_pkg(dep_pkg):
                continue

            # Check if this in-tree package and target exist on origin/main
            dep_on_origin = _bazel_dep_target_exists_on_ref(
                origin_main, dep_pkg, dep_tgt_name
            )
            if dep_on_origin:
                continue

            pkg_on_origin = git_cat_file_exists(
                origin_main, dep_bazel_rel
            ) or git_cat_file_exists(origin_main, dep_build_rel)
            if pkg_on_origin:
                origin_bz = git_show(origin_main, dep_bazel_rel) or git_show(
                    origin_main, dep_build_rel
                )
                wt_modified = (
                    dep_bazel_rel in changed_files or dep_build_rel in changed_files
                )
                if not wt_modified and not _is_exports_only_bazel_file(
                    origin_bz, dep_bazel_rel
                ):
                    continue

            # If it does not exist on origin/main and HEAD is parented on origin/main:
            # Pushing standalone to refs/for/main will fail Tricium.
            if is_standalone_on_origin:
                if pkg_on_origin:
                    tgt_lbl = (
                        f"//{dep_pkg}:{dep_tgt_name}"
                        if dep_tgt_name
                        else f"//{dep_pkg}"
                    )
                    msg = (
                        f"Target in '{bazel_rel}' depends on '{tgt_lbl}', which is "
                        f"not declared in '{dep_bazel_rel}' on 'origin/main' (or "
                        "committed in HEAD), while HEAD is parented directly on "
                        "origin/main. Uploading standalone will fail Tricium with "
                        f"'no such target \"{tgt_lbl}\"'."
                    )
                    rem = (
                        f"Commit '{dep_bazel_rel}' if co-migrating '//{dep_pkg}' "
                        "in scope, stack this change on the prerequisite CL adding "
                        f"'{tgt_lbl}', or wait for that CL to land on origin/main."
                    )
                else:
                    msg = (
                        f"Target in '{bazel_rel}' depends on in-tree package "
                        f"'//{dep_pkg}', but '{dep_bazel_rel}' does not exist on "
                        "'origin/main', and HEAD is parented directly on origin/main. "
                        "Uploading or dry-running this CL standalone will fail Tricium "
                        f"with 'ERROR: no such package \"{dep_pkg}\"'. Wait for the "
                        f"prerequisite CL migrating '//{dep_pkg}' to land on "
                        "origin/main, or stack this change on top of it."
                    )
                    rem = (
                        f"Ensure the prerequisite migration CL for '//{dep_pkg}' lands "
                        "on 'origin/main' before pushing or running CQ dry runs "
                        "standalone. If developing stacked changes, ensure this commit "
                        "is stacked on top of the prerequisite commit and includes "
                        "`Depends-on: <Change-Id>` in the final footer paragraph."
                    )
                findings.append({
                    "source": "cq_reachability",
                    "category": "unlanded_bazel_dependency_package",
                    "severity": "error",
                    "file": bazel_rel,
                    "line": getattr(node, "lineno", 1),
                    "message": msg,
                    "remediation": rem,
                })


if origin_main and head_is_task_commit:
    check_landed_ancestor_commits(
        git_out(["merge-base", origin_main, head_sha]),
        origin_main,
        parent_sha,
        head_sha,
    )
    check_unlanded_bazel_dependencies(origin_main, parent_sha)


# Check that every main-repo Bazel package referenced (directly or transitively)
# in BUILD.bazel dependency attributes has a BUILD.bazel or BUILD file in the
# checkout, and note when a dependency package is added or updated by an unmerged
# stacked parent commit above origin/main (using 3-dot diff against the task's
# parent commit so stacked ancestor commits are distinguished from HEAD even when
# PLANTER_CHANGE_BASE points to the base of the stack).
task_parent_ref = (
    "HEAD~1"
    if (
        parent_sha
        and head_touches_target
        and not (wt_touches_target and not head_touches_target)
    )
    else (
        "HEAD"
        if (wt_touches_target and not head_touches_target and head_sha)
        else effective_diff_base
    )
)
has_stacked_ancestors_for_task = bool(
    origin_main and task_parent_ref and not is_ancestor(task_parent_ref, origin_main)
)
task_changed_files = (
    (set(head_commit_files) | set(wt_changed_files))
    if task_parent_ref == "HEAD~1"
    else set(changed_files)
)
wt_changed_set = set(wt_changed_files)
stacked_parent_files = (
    set(git_ws_lines(["diff", "--name-only", f"{origin_main}...{task_parent_ref}"]))
    if has_stacked_ancestors_for_task
    else set()
)
head_commit_msg = (
    git_out(["log", "-1", "--format=%B", "HEAD"])
    if head_sha and head_is_task_commit
    else ""
)


# Flag prerequisite BUILD.bazel files outside target_dirs whose targets were dropped during rebase.
def check_prerequisite_bazel_target_loss(parent_ref):
    if not parent_ref or not stacked_parent_files:
        return
    target_set = set(target_dirs)
    for rel_p in sorted(task_changed_files & stacked_parent_files):
        if os.path.basename(rel_p) not in ("BUILD.bazel", "BUILD"):
            continue
        pkg_dir = os.path.dirname(rel_p).strip("/")
        if pkg_dir in target_set:
            continue
        parent_txt = git_show(parent_ref, rel_p)
        if not parent_txt:
            continue
        abs_p = os.path.join(workdir, rel_p)
        if not os.path.isfile(abs_p):
            continue
        try:
            with open(abs_p, "r", encoding="utf-8", errors="replace") as fh:
                cur_txt = fh.read()
        except OSError:
            continue
        parent_targets = extract_bazel_target_names(parent_txt, rel_p)
        cur_targets = extract_bazel_target_names(cur_txt, rel_p)
        dropped = sorted(parent_targets - cur_targets)
        if not dropped:
            continue
        dropped_desc = ", ".join(f"`:{t}`" for t in dropped[:5])
        msg_text = (
            f"Prerequisite package '{rel_p}' (provided by a stacked parent commit) "
            f"lost rule target(s) {dropped_desc} when resolving an `add/add` or "
            "rebase conflict."
        )
        rem_text = (
            f"Restore the prerequisite commit's version of '{rel_p}' with "
            f"`git checkout {parent_ref} -- {rel_p}`, drop duplicate target "
            "definitions from this commit, and re-apply only the minimal caller "
            "additions (such as `visibility` or `exports_files(...)`) needed by "
            "this task."
        )
        findings.append({
            "source": "cq_reachability",
            "category": "prerequisite_bazel_targets_overwritten",
            "severity": "error",
            "file": rel_p,
            "line": 1,
            "message": msg_text,
            "remediation": rem_text,
        })


check_prerequisite_bazel_target_loss(task_parent_ref)

# Dependency-bearing Starlark attributes whose cross-package main-repo labels (`//<pkg>:...`)
# must resolve to an existing `<pkg>/BUILD.bazel` or `<pkg>/BUILD` file in the checkout.
DEP_ATTRS = {
    "actual",
    "archive",
    "args_deps",
    "aspect_hints",
    "binary",
    "compile_data",
    "compiled_manifest",
    "compiled_packages",
    "components",
    "config_data",
    "config_data_labels",
    "core_shards",
    "crate",
    "data",
    "deps",
    "driver_lib",
    "embed",
    "exec_compatible_with",
    "flexible_packages",
    "hdrs",
    "implementation_deps",
    "includes",
    "library",
    "link_deps",
    "lint_config",
    "manifest",
    "non_test_deps",
    "package",
    "plugin_deps",
    "proc_macro_deps",
    "resources",
    "root_shards",
    "srcs",
    "subpackages",
    "system_packages",
    "target_compatible_with",
    "test_components",
    "test_data",
    "test_deps",
    "tests",
    "tools",
    "unit_tests",
}


def has_bazel_pkg_in_worktree(pkg):
    if not pkg:
        return True
    pkg_dir = os.path.join(workdir, pkg)
    for bfile in ("BUILD.bazel", "BUILD"):
        if os.path.isfile(os.path.join(pkg_dir, bfile)):
            return True
    return False


_PKG_AT_REF_CACHE = {}


def has_bazel_pkg_at_ref(pkg, ref):
    if not pkg or not ref:
        return True
    key = (pkg, ref)
    if key in _PKG_AT_REF_CACHE:
        return _PKG_AT_REF_CACHE[key]
    res = False
    for bfile in ("BUILD.bazel", "BUILD"):
        if git_cat_file_exists(ref, f"{pkg}/{bfile}"):
            res = True
            break
    _PKG_AT_REF_CACHE[key] = res
    return res


def iter_dep_label_strings(val_node, var_defs=None, seen_vars=None):
    if isinstance(val_node, ast.Constant) and isinstance(val_node.value, str):
        yield val_node.value, getattr(val_node, "lineno", 1)
    elif isinstance(val_node, (ast.List, ast.Tuple)):
        for elt in val_node.elts:
            yield from iter_dep_label_strings(elt, var_defs, seen_vars)
    elif isinstance(val_node, ast.BinOp) and isinstance(val_node.op, ast.Add):
        yield from iter_dep_label_strings(val_node.left, var_defs, seen_vars)
        yield from iter_dep_label_strings(val_node.right, var_defs, seen_vars)
    elif isinstance(val_node, ast.Call):
        for arg in val_node.args:
            if isinstance(arg, ast.Dict):
                for k in arg.keys:
                    if (
                        isinstance(k, ast.Constant)
                        and isinstance(k.value, str)
                        and not k.value.startswith("//conditions:")
                    ):
                        yield k.value, getattr(k, "lineno", 1)
                for v in arg.values:
                    yield from iter_dep_label_strings(v, var_defs, seen_vars)
    elif isinstance(val_node, ast.Name) and var_defs and val_node.id in var_defs:
        seen = seen_vars or set()
        if val_node.id not in seen:
            for item, _ in iter_dep_label_strings(
                var_defs[val_node.id], var_defs, seen | {val_node.id}
            ):
                yield item, getattr(val_node, "lineno", 1)


def iter_pkg_dep_labels(cur_tree):
    var_defs = {}
    for stmt in getattr(cur_tree, "body", []):
        if isinstance(stmt, ast.Assign):
            for t in stmt.targets:
                if isinstance(t, ast.Name):
                    var_defs[t.id] = stmt.value
    for node in ast.walk(cur_tree):
        if not isinstance(node, ast.Call):
            continue
        if isinstance(node.func, ast.Name) and node.func.id == "package_group":
            continue
        if (
            isinstance(node.func, ast.Name)
            and node.func.id == "load"
            and node.args
            and isinstance(node.args[0], ast.Constant)
            and isinstance(node.args[0].value, str)
        ):
            yield node.args[0].value, getattr(node.args[0], "lineno", 1)
            continue
        for kw in node.keywords:
            if kw.arg in DEP_ATTRS:
                yield from iter_dep_label_strings(kw.value, var_defs)


_PREEXISTING_NON_TARGET_DEPS = {}


# Collect cross-package dependencies already present on `origin/main` (or the change base)
# for a non-target package `pkg_d`, cached per package to avoid repeated `git show` calls.
def get_preexisting_non_target_dep_pkgs(pkg_d):
    if pkg_d in _PREEXISTING_NON_TARGET_DEPS:
        return _PREEXISTING_NON_TARGET_DEPS[pkg_d]
    if origin_main:
        ref_src = git_show(origin_main, f"{pkg_d}/BUILD.bazel") or git_show(
            origin_main, f"{pkg_d}/BUILD"
        )
    else:
        ref_src = base_bazel_src_of(pkg_d)
    pkgs = set()
    if ref_src:
        try:
            ref_tree = ast.parse(ref_src, filename=f"{pkg_d}/BUILD.bazel")
            for raw_lbl, _ in iter_pkg_dep_labels(ref_tree):
                parsed_lbl = split_label(raw_lbl, pkg_d)
                if parsed_lbl and parsed_lbl[0]:
                    pkgs.add(parsed_lbl[0])
        except Exception:
            for m in re.finditer(r"//([A-Za-z0-9_./-]+)(?![A-Za-z0-9_/-])", ref_src):
                pkgs.add(m.group(1).strip("/"))
    _PREEXISTING_NON_TARGET_DEPS[pkg_d] = pkgs
    return pkgs


# Check whether a cross-package reference to `dep_pkg` in a non-target package `pkg_d`
# was already present on `origin/main` (or the change base when `origin/main` is absent),
# such as pre-existing `test_deps` in an already-migrated upstream library touched only
# to update `visibility` or `HOST_OS_CONSTRAINTS`.
def is_preexisting_non_target_dep(pkg_d, dep_pkg):
    if not pkg_d or pkg_d in target_dirs:
        return False
    return dep_pkg in get_preexisting_non_target_dep_pkgs(pkg_d)


# Check whether a missing .bzl load label in a non-target package was already present
# in a stacked prerequisite commit above origin/main at change_base or task_parent_ref.
def is_preexisting_stacked_parent_bzl_load(cur_rel, raw_label):
    cur_pkg = os.path.dirname(cur_rel).strip("/")
    if not cur_pkg or cur_pkg in target_dirs or is_nested_git_repo_pkg(cur_pkg):
        return False
    in_parent = cur_rel in stacked_parent_files or (
        has_stacked_ancestors_for_task
        and not git_cat_file_exists(origin_main, cur_rel)
    )
    if not in_parent:
        return False
    base_src = base_bazel_src_of(cur_pkg)
    if base_src and raw_label in base_src:
        return True
    parent_src = (
        git_show(task_parent_ref, cur_rel) if task_parent_ref else ""
    )
    return bool(parent_src and raw_label in parent_src)


# Verify that a loaded .bzl file exists in the checkout and note when it comes
# from a stacked parent commit above origin/main.
def check_bzl_load_target(
    cur_rel, report_file, report_ln, raw_label, dep_pkg, dep_name, reported_bzl
):
    if not dep_name.endswith(".bzl"):
        return
    bzl_rel = f"{dep_pkg}/{dep_name}" if dep_pkg else dep_name
    if bzl_rel in reported_bzl:
        return
    if not os.path.isfile(os.path.join(workdir, bzl_rel)):
        reported_bzl.add(bzl_rel)
        if is_preexisting_stacked_parent_bzl_load(cur_rel, raw_label):
            findings.append({
                "source": "cq_reachability",
                "category": "stacked_bazel_dependency_package",
                "severity": "INFO",
                "file": report_file,
                "line": report_ln,
                "message": (
                    f"Load statement `{raw_label}` in '{cur_rel}' comes from an "
                    "unlanded stacked parent commit above `origin/main` whose "
                    f"Starlark file '{bzl_rel}' does not exist in the current "
                    "checkout."
                ),
                "remediation": (
                    f"Do not rewrite unrelated rules in '{cur_rel}' inside this leaf "
                    "CL (update the prerequisite CL separately so downstream "
                    "cherry-picks apply cleanly), keep any collateral edits in "
                    f"'{cur_rel}' minimal, and set `disputed_findings` to `[]`."
                ),
            })
            return
        findings.append({
            "source": "cq_reachability",
            "category": "missing_bazel_bzl_load_file",
            "severity": "error",
            "file": report_file,
            "line": report_ln,
            "message": (
                f"Load statement `{raw_label}` in '{cur_rel}' references Starlark "
                f"file '{bzl_rel}', which does not exist in the checkout, causing "
                "Bazel package loading in CQ to fail with "
                f"`cannot load '{raw_label}': no such file`."
            ),
            "remediation": (
                f"Load an existing Starlark `.bzl` file under `//{dep_pkg}` or "
                f"restore the stacked prerequisite commit that provides '{bzl_rel}' "
                "(and any corresponding `build/tools/bazel2gn` rule conversion) in "
                "the git parent ancestry before `HEAD`."
            ),
        })
        return
    if is_nested_git_repo_pkg(dep_pkg):
        return
    # Flag loaded Starlark `.bzl` files from a stale merge-base that were deleted or
    # renamed on upstream `origin/main`.
    if (
        origin_main
        and merge_base_with_origin
        and merge_base_with_origin != origin_main
        and bzl_rel not in task_changed_files
        and bzl_rel not in stacked_parent_files
        and git_cat_file_exists(merge_base_with_origin, bzl_rel)
        and not git_cat_file_exists(origin_main, bzl_rel)
    ):
        reported_bzl.add(bzl_rel)
        findings.append({
            "source": "cq_reachability",
            "category": "upstream_rebase_conflict",
            "severity": "error",
            "file": report_file,
            "line": report_ln,
            "message": (
                f"Load statement `{raw_label}` in '{cur_rel}' references Starlark "
                f"file '{bzl_rel}' from stale base {merge_base_with_origin[:11]}, "
                f"which was deleted or renamed on upstream `origin/main` "
                f"({origin_main[:11]})."
            ),
            "remediation": (
                f"Rebase onto {rebase_target()[0]} (`{rebase_target()[1]}`), "
                f"update `load(\"{raw_label}\", ...)` and "
                f"its rule calls in '{cur_rel}' to use the current `.bzl` rule under "
                f"`//{dep_pkg}`, and re-run `fx bazel2gn`."
            ),
        })
        return
    in_stacked_bzl = bzl_rel in stacked_parent_files or (
        has_stacked_ancestors_for_task
        and not git_cat_file_exists(origin_main, bzl_rel)
    )
    if origin_main and bzl_rel not in task_changed_files and in_stacked_bzl:
        reported_bzl.add(bzl_rel)
        findings.append({
            "source": "cq_reachability",
            "category": "stacked_bazel_dependency_package",
            "severity": "INFO",
            "file": report_file,
            "line": report_ln,
            "message": (
                f"Load statement `{raw_label}` in '{cur_rel}' references Starlark "
                f"file '{bzl_rel}', which is provided by a stacked parent commit "
                "above `origin/main` rather than `origin/main` itself."
            ),
            "remediation": (
                f"Keep the stacked parent commit that provides '{bzl_rel}' (and "
                "any accompanying `build/tools/bazel2gn` rule support) in the git "
                "ancestry between `origin/main` and `HEAD` when rebasing (never "
                "drop parent commits with `git rebase --onto origin/main HEAD~1` "
                "or fold shared rule/bazel2gn changes into the package migration "
                "commit)."
            ),
        })


def find_reflog_commit_for_pkg(pkg):
    if not pkg or is_nested_git_repo_pkg(pkg):
        return ""
    specs = pcl.to_repo_pathspecs(
        [f"{pkg}/BUILD.bazel", f"{pkg}/BUILD"], repo_prefix
    )
    if not specs:
        return ""
    return git_out(
        [
            "log",
            "--reflog",
            "-n",
            "1",
            "--format=%h",
            "--",
        ]
        + specs
    )


# Build context-aware diagnosis when a referenced Bazel package is absent from the worktree
# because HEAD sits on a pre-rebase patchset behind origin/main, composite stack, or Depends-on.
def _diagnose_missing_worktree_dep_pkg(cur_rel, raw_label, dep_pkg):
    base_msg = (
        f"Dependency `{raw_label}` in '{cur_rel}' references Bazel "
        f"package `//{dep_pkg}`, but neither '{dep_pkg}/BUILD.bazel' "
        f"nor '{dep_pkg}/BUILD' exists in the checkout, causing CQ "
        "`tests.json` generation (`bazel query`) to fail with "
        f"`no such package '{dep_pkg}': BUILD file not found`."
    )
    if dep_pkg in target_dirs:
        return base_msg, (
            f"`//{dep_pkg}` is one of this task's assigned target "
            "directories (`$PLANTER_TARGET_DIRS`), but "
            f"'{dep_pkg}/BUILD.bazel' is missing from the worktree "
            "(for example because a parallel worker did not write or "
            "merge its edits before the integration round). Author "
            f"'{dep_pkg}/BUILD.bazel' and update '{dep_pkg}/BUILD.gn' "
            f"(running `fx bazel2gn -d {dep_pkg}` if dual-built) "
            "directly in this round; never report "
            "`missing_bazel_dependency_package` in `disputed_findings`."
        )
    if (
        origin_main
        and not is_nested_git_repo_pkg(dep_pkg)
        and has_bazel_pkg_at_ref(dep_pkg, origin_main)
    ):
        rb_desc, rb_cmd = rebase_target()
        return (
            f"{base_msg} `//{dep_pkg}` has already landed on `origin/main`, "
            "so `HEAD` is on a stale pre-landing base."
        ), (
            f"Rebase onto {rb_desc} (`{rb_cmd}`; stash any uncommitted edits "
            "first with `git stash push -u`, keep conflict entries sorted "
            "without duplicates, and preserve `Change-Id`) so "
            f"'{dep_pkg}/BUILD.bazel' from `origin/main` is present in `HEAD` "
            "(remove any obsolete manual `Depends on:` line; never duplicate "
            f"or stub '{dep_pkg}/BUILD.bazel' in this commit)."
        )
    if (
        composite_ref_name
        and composite_sha
        and not is_nested_git_repo_pkg(dep_pkg)
        and has_bazel_pkg_at_ref(dep_pkg, composite_sha)
    ):
        return (
            f"{base_msg} `//{dep_pkg}` is provided by the composite "
            f"dependency stack `{composite_ref_name}`, which is not an "
            "ancestor of `HEAD`."
        ), (
            f"Rebase onto `{composite_ref_name}` (`git rebase "
            f"{composite_ref_name}` after stashing any uncommitted or untracked "
            "edits with `git stash push -u -m planter-wip`, preserving "
            "`Change-Id`, then `git stash pop` after rebasing) so the "
            "prerequisite commit providing "
            f"'{dep_pkg}/BUILD.bazel' is in `HEAD`'s git "
            "ancestry; never duplicate or stub "
            f"'{dep_pkg}/BUILD.bazel' in this commit."
        )
    own_head_cids = set(
        re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", head_commit_msg, re.M)
    )
    prereq_sha = ""
    for cid in re.findall(r"\b(I[0-9a-f]{40})\b", head_commit_msg):
        if cid in own_head_cids:
            continue
        cand_sha = git_out(
            [
                "log",
                "--all",
                "--reflog",
                "-1",
                "--format=%H",
                f"--grep=^Change-Id: {cid}$",
            ]
        )
        if (
            cand_sha
            and not (origin_main and is_ancestor(cand_sha, origin_main))
            and has_bazel_pkg_at_ref(dep_pkg, cand_sha)
        ):
            prereq_sha = cand_sha[:12]
            break
    if not prereq_sha:
        prereq_sha = find_reflog_commit_for_pkg(dep_pkg)
    if prereq_sha:
        return (
            f"{base_msg} `//{dep_pkg}` is provided by unstacked local "
            f"prerequisite commit `{prereq_sha}` listed in `Depends on:`, "
            "which Gerrit CQ/Tricium ignores unless stacked in git ancestry."
        ), (
            f"Restack `HEAD` onto prerequisite commit `{prereq_sha}` "
            f"(`git rebase --onto {prereq_sha} HEAD~1 HEAD`, preserving "
            "`Change-Id`), or if the prerequisite CL has since landed, run "
            "`git fetch origin main && git rebase origin/main`; never "
            f"duplicate or stub '{dep_pkg}/BUILD.bazel' in this commit."
        )
    return base_msg, (
        f"Ensure `//{dep_pkg}` is present before uploading: "
        "rebase onto `origin/main` (`git fetch origin main && git rebase "
        "origin/main`) if its prerequisite CL landed, co-migrate "
        f"`//{dep_pkg}` in the integration/main pass if it is a small "
        "same-area helper within CL scoping limits (`<= 5` dirs, "
        "`<= ~500` lines), otherwise create a minimal header-only / "
        f"file-export bridge stub '{dep_pkg}/BUILD.bazel' (no compiled "
        f"`srcs`; leaving '{dep_pkg}/BUILD.gn' "
        "completely untouched) whose rule target(s) each carry an "
        "explanatory comment above `# @bazel2gn:skip` (e.g. `# Bridge "
        "stub for Bazel callers; bazel2gn skips it and BUILD.gn is "
        "unchanged.`, not \"kept/remains in GN\" wording, which "
        "stale_gn_retention_comment_in_bazel rejects), export any "
        "required public `hdrs`/`includes` (and `exports_files(...)` "
        "if headers in subdirs are read across packages), and grant "
        "`visibility` to the caller package; if no bridge stub is "
        "viable, revert the blocked `BUILD.bazel` / `BUILD.gn` edits "
        "and report the blocker with `disputed_findings: []` (never "
        "dispute `missing_bazel_dependency_package`). Never leave a "
        "dangling label to a directory without `BUILD.bazel`."
    )


# Check whether a landed Gerrit CL number referenced inside a `Depends on:` / `Depends-on:`
# block of `HEAD`'s commit message added or modified `<dep_pkg>/BUILD.bazel` or `<dep_pkg>/BUILD`.
def _dep_pkg_in_landed_depends_on_cls(dep_pkg, msg_text):
    if not msg_text:
        return False
    dep_cont_re = (
        r"(?:[ \t]*[-*].*|[ \t]+\S.*"
        r"|(?:https?://|fxrev\.dev/|fxr/|I[0-9a-f]{40}\b).*)"
    )
    dep_section_re = re.compile(
        r"(?im)^(?:[-*]\s+)?Depends[- ]on:[ \t]*([^\n]*)"
        r"(?:\n((?:" + dep_cont_re + r"(?:\n|$))+))?"
    )
    dep_text = "\n".join(
        f"{m.group(1) or ''}\n{m.group(2) or ''}"
        for m in dep_section_re.finditer(msg_text)
    )
    if not dep_text.strip():
        return False
    own_cls = set(re.findall(r"(?m)^Reviewed-on:[^\n]*/\+/(\d+)\b", msg_text))
    cl_re = re.compile(
        r"(?:(?:fxrev\.dev|fxr|fuchsia-review\.googlesource\.com/c/fuchsia/\+)/"
        r"|\bCL\s+)(\d+)\b"
    )
    seen_cls = set()
    for cl_num in cl_re.findall(dep_text):
        if cl_num in own_cls or cl_num in seen_cls:
            continue
        seen_cls.add(cl_num)
        landed_sha = git_out(
            [
                "log",
                "-1",
                "--since=90.days.ago",
                "--format=%H",
                f"--grep=Reviewed-on: .*/+/{cl_num}\\b",
                origin_main,
            ]
        )
        if landed_sha:
            touched = set(
                git_ws_lines(
                    ["diff-tree", "--no-commit-id", "--name-only", "-r", landed_sha]
                )
            )
            if f"{dep_pkg}/BUILD.bazel" in touched or f"{dep_pkg}/BUILD" in touched:
                return True
    return False


_own_cid_reflog_entries = {}


# Check whether a dependency package now on `origin/main` was previously missing on an
# earlier pre-rebase parent commit for `HEAD`'s Change-Id or listed via a `Depends on:`
# Change-Id/CL/slug in `HEAD`'s commit message.
def _dep_pkg_landed_since_prior_patchset(dep_pkg):
    if (
        not origin_main
        or not head_is_task_commit
        or is_nested_git_repo_pkg(dep_pkg)
        or not has_bazel_pkg_at_ref(dep_pkg, origin_main)
    ):
        return False
    if dep_pkg in landed_depends_on_pkgs:
        return True
    if _dep_pkg_in_landed_depends_on_cls(dep_pkg, head_commit_msg):
        return True
    if head_commit_msg and (
        re.search(
            r"(?<![A-Za-z0-9_-])"
            + re.escape(dep_pkg.replace("/", "-").replace("_", "-"))
            + r"(?![A-Za-z0-9_/-])",
            head_commit_msg.replace("_", "-"),
        )
        or re.search(
            r"(?<![A-Za-z0-9_])"
            + re.escape(
                re.sub(
                    r"^(?:src|sdk|build|tools|zircon|third_party)/",
                    "",
                    dep_pkg,
                )
                .replace("/", "-")
                .replace("_", "-")
            )
            + r"(?![A-Za-z0-9_/-])",
            head_commit_msg.replace("_", "-"),
        )
        or re.search(
            r"//" + re.escape(dep_pkg) + r"(?![A-Za-z0-9_/-])",
            head_commit_msg,
        )
    ):
        return True
    own_cids = set(
        re.findall(r"^Change-Id:\s*(I[0-9a-f]{40})\b", head_commit_msg or "", re.M)
    )
    for cid in re.findall(r"\b(I[0-9a-f]{40})\b", head_commit_msg or ""):
        if cid in own_cids:
            continue
        landed_sha = git_out(
            [
                "log",
                "-1",
                "--since=90.days.ago",
                "--format=%H",
                f"--grep=^Change-Id: {cid}$",
                origin_main,
            ]
        )
        if landed_sha and dep_pkg in _collect_commit_bazel_pkgs(landed_sha):
            return True
    for own_cid in own_cids:
        entries = _own_cid_reflog_entries.get(own_cid)
        if entries is None:
            entries = git_lines(
                [
                    "log",
                    "--all",
                    "--reflog",
                    "-n",
                    "10",
                    "--format=%H %P",
                    f"--grep=^Change-Id: {own_cid}$",
                ]
            )
            _own_cid_reflog_entries[own_cid] = entries
        for entry in entries:
            parts = entry.split()
            if len(parts) >= 2 and not has_bazel_pkg_at_ref(dep_pkg, parts[1]):
                return True
    if head_is_task_commit and head_sha:
        at_ct = git_out(["log", "-1", "--format=%at %ct", head_sha]).split()
        dep_specs = pcl.to_repo_pathspecs(
            [f"{dep_pkg}/BUILD.bazel", f"{dep_pkg}/BUILD"], repo_prefix
        )
        add_ct_raw = (
            git_out(
                [
                    "log",
                    "-1",
                    "--diff-filter=A",
                    "--format=%ct",
                    origin_main,
                    "--",
                ]
                + dep_specs
            )
            if dep_specs
            else ""
        )
        if (
            len(at_ct) == 2
            and at_ct[0].isdigit()
            and at_ct[1].isdigit()
            and add_ct_raw.isdigit()
        ):
            head_at, head_ct, add_ct = int(at_ct[0]), int(at_ct[1]), int(add_ct_raw)
            if head_at < add_ct <= head_ct:
                return True
    return False


def check_missing_bazel_dep_packages(bazel_rel, td, tree):
    reported_pkgs = set()
    reported_bzl = set()
    visited_pkgs = {td}
    queue = [(bazel_rel, td, tree, None)]
    while queue:
        cur_rel, cur_pkg, cur_tree, root_line = queue.pop(0)
        for raw_label, ln in iter_pkg_dep_labels(cur_tree):
            if raw_label.endswith((":__pkg__", ":__subpackages__")):
                continue
            parsed = split_label(raw_label, cur_pkg)
            if not parsed:
                continue
            dep_pkg, dep_name = parsed
            if (
                not dep_pkg
                or dep_pkg in ("conditions", "visibility", "command_line_option")
                or dep_pkg == cur_pkg
            ):
                continue
            report_ln = root_line if root_line is not None else ln
            check_bzl_load_target(
                cur_rel, bazel_rel, report_ln, raw_label, dep_pkg, dep_name, reported_bzl
            )
            if not has_bazel_pkg_in_worktree(dep_pkg):
                if is_preexisting_non_target_dep(cur_pkg, dep_pkg):
                    continue
                if dep_pkg not in reported_pkgs:
                    reported_pkgs.add(dep_pkg)
                    msg, rem = _diagnose_missing_worktree_dep_pkg(
                        cur_rel, raw_label, dep_pkg
                    )
                    findings.append({
                        "source": "cq_reachability",
                        "category": "missing_bazel_dependency_package",
                        "severity": "error",
                        "file": bazel_rel,
                        "line": report_ln,
                        "message": msg,
                        "remediation": rem,
                    })
                continue
            # Skip nested git repositories (e.g. jiri subprojects under third_party/)
            # that are tracked outside the main repository's HEAD commit tree.
            if is_nested_git_repo_pkg(dep_pkg):
                continue
            # Verify that committed task changes do not rely on untracked/uncommitted
            # dependency BUILD.bazel files (direct or transitive) missing from HEAD's tree.
            if (
                head_is_task_commit
                and not wt_touches_target
                and head_sha
                and not has_bazel_pkg_at_ref(dep_pkg, head_sha)
            ):
                if dep_pkg not in reported_pkgs:
                    reported_pkgs.add(dep_pkg)
                    msg = (
                        f"Dependency `{raw_label}` in '{cur_rel}' references Bazel "
                        f"package `//{dep_pkg}`, which exists in the working tree but "
                        "is missing from `HEAD`'s committed git tree, causing Gerrit "
                        "CQ/Tricium (`bazel query` for `tests.json`) to fail with "
                        f"`no such package '{dep_pkg}': BUILD file not found`."
                    )
                    rem = (
                        f"Commit '{dep_pkg}/BUILD.bazel' if co-migrating `//{dep_pkg}` "
                        "in scope, restack `HEAD` onto the prerequisite commit that "
                        f"adds '{dep_pkg}/BUILD.bazel', or rebase onto `origin/main` "
                        "once the prerequisite CL lands."
                    )
                    findings.append({
                        "source": "cq_reachability",
                        "category": "unlanded_bazel_dependency_package",
                        "severity": "error",
                        "file": bazel_rel,
                        "line": report_ln,
                        "message": msg,
                        "remediation": rem,
                    })
                continue
            in_stacked_parent = (
                f"{dep_pkg}/BUILD.bazel" in stacked_parent_files
                or f"{dep_pkg}/BUILD" in stacked_parent_files
                or (
                    has_stacked_ancestors_for_task
                    and (not head_sha or has_bazel_pkg_at_ref(dep_pkg, head_sha))
                    and not has_bazel_pkg_at_ref(dep_pkg, origin_main)
                )
            )
            if (
                origin_main
                and f"{dep_pkg}/BUILD.bazel" not in task_changed_files
                and f"{dep_pkg}/BUILD" not in task_changed_files
                and in_stacked_parent
                and dep_pkg not in reported_pkgs
            ):
                reported_pkgs.add(dep_pkg)
                msg = (
                    f"Dependency `{raw_label}` in '{cur_rel}' references Bazel "
                    f"package `//{dep_pkg}`, whose `BUILD.bazel` is provided by a "
                    "stacked parent commit above `origin/main` rather than "
                    "`origin/main` itself."
                )
                rem = (
                    f"Keep the stacked parent commit that provides '{dep_pkg}/BUILD.bazel' "
                    "in the git ancestry between `origin/main` and `HEAD` (when rebasing, "
                    "rebase the full stack rather than dropping parent commits with "
                    "`git rebase --onto origin/main HEAD~1`; if a prior CQ run failed "
                    f"with `no such package '{dep_pkg}'` on a pre-rebase or unstacked "
                    f"patchset before the parent commit was re-cherry-picked into "
                    "`origin/main..HEAD`, do not duplicate or fold "
                    f"'{dep_pkg}/BUILD.bazel' into `HEAD` or dispute `cq_reachability` "
                    "in `disputed_findings` -- instead, fix any remaining check findings on "
                    "`HEAD`, run `run_checks.sh`, and report (with `disputed_findings: []` "
                    "unless `run_checks.sh` identifies an active verified `review_diff` "
                    "false positive) so the properly stacked patchset is uploaded)."
                )
                findings.append({
                    "source": "cq_reachability",
                    "category": "stacked_bazel_dependency_package",
                    "severity": "INFO",
                    "file": bazel_rel,
                    "line": report_ln,
                    "message": msg,
                    "remediation": rem,
                })
            elif (
                origin_main
                and f"{dep_pkg}/BUILD.bazel" not in task_changed_files
                and f"{dep_pkg}/BUILD" not in task_changed_files
                and not in_stacked_parent
                and dep_pkg not in reported_pkgs
                and _dep_pkg_landed_since_prior_patchset(dep_pkg)
            ):
                reported_pkgs.add(dep_pkg)
                msg = (
                    f"Dependency `{raw_label}` in '{cur_rel}' references Bazel "
                    f"package `//{dep_pkg}`, which is listed in `Depends on:` and "
                    "has now landed in `origin/main` and `HEAD~1`."
                )
                rem = (
                    f"'{dep_pkg}/BUILD.bazel' is now present in `HEAD~1` after rebasing onto "
                    "`origin/main` (resolving any earlier CQ `no such package` failure from "
                    "a pre-rebase patchset); remove any obsolete manually written landed "
                    "`Depends on:` entry with `git commit --amend` (Planter-managed "
                    "`- task <slug>` bullets are regenerated on upload and may remain), "
                    "run `run_checks.sh` once, and report (with `disputed_findings: []` "
                    "unless `run_checks.sh` identifies an active verified `review_diff` "
                    "false positive) so the rebased patchset is uploaded."
                )
                findings.append({
                    "source": "cq_reachability",
                    "category": "rebased_bazel_dependency_package",
                    "severity": "INFO",
                    "file": bazel_rel,
                    "line": report_ln,
                    "message": msg,
                    "remediation": rem,
                })
            if dep_pkg not in visited_pkgs and (
                f"{dep_pkg}/BUILD.bazel" in task_changed_files
                or f"{dep_pkg}/BUILD" in task_changed_files
                or in_stacked_parent
            ):
                visited_pkgs.add(dep_pkg)
                for bfile in ("BUILD.bazel", "BUILD"):
                    dep_rel = os.path.join(dep_pkg, bfile)
                    dep_full = os.path.join(workdir, dep_rel)
                    if os.path.isfile(dep_full):
                        dep_tree = _parse_bazel_file_cached(dep_rel)
                        if dep_tree is not None:
                            queue.append((dep_rel, dep_pkg, dep_tree, report_ln))
                        break


# The dependency walk runs once per changed package and re-reads the same BUILD.bazel files of
# co-migrated packages; parse each once (the trees are only read).
_bazel_ast_cache = {}


def _parse_bazel_file_cached(rel):
    if rel not in _bazel_ast_cache:
        try:
            with open(os.path.join(workdir, rel), "r", encoding="utf-8") as df:
                _bazel_ast_cache[rel] = ast.parse(df.read(), filename=rel)
        except Exception:
            _bazel_ast_cache[rel] = None
    return _bazel_ast_cache[rel]


_gn_mention_cache = {}  # pkg -> .gn/.gni paths mentioning //pkg


def _gn_files_mentioning(pkg):
    # `git grep` scans the whole worktree, so run it once per package rather than once per call.
    if pkg not in _gn_mention_cache:
        _gn_mention_cache[pkg] = pcl.git_grep_ws_files(
            workdir,
            ["-l", "--fixed-strings", f"//{pkg}", "--", "*.gn", "*.gni"],
            git_root=git_root,
            repo_prefix=repo_prefix,
        )
    return _gn_mention_cache[pkg]


# Verify that any modified non-target BUILD.bazel (such as a co-migrated helper
# BUILD.bazel) does not reference a missing or uncommitted
# Bazel dependency package.
def check_modified_ancestor_bazel_dep_packages():
    target_set = set(target_dirs)
    for rel_f in sorted(task_changed_files):
        if os.path.basename(rel_f) not in ("BUILD.bazel", "BUILD"):
            continue
        pkg_d = os.path.dirname(rel_f).strip("/")
        if pkg_d in target_set:
            continue
        full_f = os.path.join(workdir, rel_f)
        if not os.path.isfile(full_f):
            continue
        try:
            with open(full_f, "r", encoding="utf-8") as f:
                anc_tree = ast.parse(f.read(), filename=rel_f)
        except Exception:
            continue
        if not (
            origin_main
            and not is_nested_git_repo_pkg(pkg_d)
            and has_bazel_pkg_at_ref(pkg_d, origin_main)
        ) and not is_nested_git_repo_pkg(pkg_d):
            check_missing_bazel_dep_packages(rel_f, pkg_d, anc_tree)
            continue
        seen_missing = set()
        seen_bzl = set()
        for raw_label, ln in iter_pkg_dep_labels(anc_tree):
            if raw_label.endswith((":__pkg__", ":__subpackages__")):
                continue
            parsed = split_label(raw_label, pkg_d)
            if not parsed:
                continue
            dep_pkg, dep_name = parsed
            if (
                not dep_pkg
                or dep_pkg in ("conditions", "visibility", "command_line_option")
                or dep_pkg == pkg_d
            ):
                continue
            check_bzl_load_target(
                rel_f, rel_f, ln, raw_label, dep_pkg, dep_name, seen_bzl
            )
            if dep_pkg in seen_missing:
                continue
            if not has_bazel_pkg_in_worktree(dep_pkg):
                if is_preexisting_non_target_dep(pkg_d, dep_pkg):
                    continue
                seen_missing.add(dep_pkg)
                if (
                    origin_main
                    and not is_nested_git_repo_pkg(dep_pkg)
                    and has_bazel_pkg_at_ref(dep_pkg, origin_main)
                ) or (
                    composite_ref_name
                    and composite_sha
                    and not is_nested_git_repo_pkg(dep_pkg)
                    and has_bazel_pkg_at_ref(dep_pkg, composite_sha)
                ):
                    anc_msg, anc_rem = _diagnose_missing_worktree_dep_pkg(
                        rel_f, raw_label, dep_pkg
                    )
                else:
                    anc_msg = (
                        f"Dependency `{raw_label}` in '{rel_f}' references Bazel "
                        f"package `//{dep_pkg}`, but neither '{dep_pkg}/BUILD.bazel' "
                        f"nor '{dep_pkg}/BUILD' exists in the checkout, causing CQ "
                        "`tests.json` generation (`bazel query`) to fail with "
                        f"`no such package '{dep_pkg}': BUILD file not found`."
                    )
                    anc_rem = (
                        f"Remove the stale `{raw_label}` entry from '{rel_f}', or "
                        f"ensure '{dep_pkg}/BUILD.bazel' is present in the checkout "
                        "(or in a stacked parent commit before `HEAD`)."
                    )
                findings.append({
                    "source": "cq_reachability",
                    "category": "missing_bazel_dependency_package",
                    "severity": "error",
                    "file": rel_f,
                    "line": ln,
                    "message": anc_msg,
                    "remediation": anc_rem,
                })
            elif (
                head_is_task_commit
                and not wt_touches_target
                and (
                    f"{dep_pkg}/BUILD.bazel" in wt_changed_set
                    or f"{dep_pkg}/BUILD" in wt_changed_set
                )
                and not is_nested_git_repo_pkg(dep_pkg)
                and not has_bazel_pkg_at_ref(dep_pkg, "HEAD")
                and not is_preexisting_non_target_dep(pkg_d, dep_pkg)
            ):
                seen_missing.add(dep_pkg)
                findings.append({
                    "source": "cq_reachability",
                    "category": "unlanded_bazel_dependency_package",
                    "severity": "error",
                    "file": rel_f,
                    "line": ln,
                    "message": (
                        f"Dependency `{raw_label}` in '{rel_f}' references "
                        f"Bazel package `//{dep_pkg}`, whose `BUILD.bazel` "
                        "exists only as an uncommitted file in the working "
                        "tree and is missing from `HEAD`, causing Gerrit CQ "
                        f"to fail with `no such package '{dep_pkg}'`."
                    ),
                    "remediation": (
                        f"Stage '{dep_pkg}/BUILD.bazel' (and '{dep_pkg}/BUILD.gn' "
                        "if updated) with `git add` and amend `HEAD` (`git commit "
                        "--amend --no-edit`) if `//{dep_pkg}` is co-migrated in "
                        "scope; never leave a required dependency package "
                        "untracked or unstaged when `HEAD` is committed."
                    ),
                })


check_modified_ancestor_bazel_dep_packages()


# Check that component manifest includes (and other `*.shard` labels) name a target the
# owning package declares. A package that exists but lacks the cml_shard passes the package
# check above, yet `fx bazel build` fails analysis with `no such target '<pkg>:<x>.shard'`.
def iter_shard_labels(tree):
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        for kw in node.keywords:
            if kw.arg not in DEP_ATTRS:
                continue
            for raw_label, ln in iter_dep_label_strings(kw.value):
                name_part = raw_label.rpartition(":")[2]
                if kw.arg == "includes" or name_part.endswith(".shard"):
                    yield raw_label, ln


def bazel_pkg_declares(pkg, name):
    """True when <pkg>/BUILD(.bazel) quotes "<name>" (target or exports_files) or it is a file."""
    if os.path.isfile(os.path.join(workdir, pkg, name)):
        return True
    for bfile in ("BUILD.bazel", "BUILD"):
        full = os.path.join(workdir, pkg, bfile)
        if os.path.isfile(full):
            try:
                with open(full, "r", encoding="utf-8") as bf:
                    return f'"{name}"' in bf.read()
            except Exception:
                return True
    return True  # A missing package is reported as missing_bazel_dependency_package.


def check_missing_shard_targets(bazel_rel, td, tree):
    reported = set()
    for raw_label, ln in iter_shard_labels(tree):
        parsed = split_label(raw_label, td)
        if not parsed or not parsed[0] or not parsed[1]:
            continue
        dep_pkg, name = parsed
        if (dep_pkg, name) in reported or bazel_pkg_declares(dep_pkg, name):
            continue
        reported.add((dep_pkg, name))
        shard_src = f"{name}.cml" if name.endswith(".shard") else "<stem>.shard.cml"
        msg = (
            f"`{raw_label}` in '{bazel_rel}' names target `{name}`, which "
            f"'{dep_pkg}/BUILD.bazel' does not declare, so `fx bazel build` fails analysis "
            f"with `no such target '//{dep_pkg}:{name}'`."
        )
        rem = (
            f"Add `cml_shard(name = \"{name}\", shard = \"{shard_src}\", "
            "includes = [<cml_shard targets of the shards it includes>], "
            "visibility = [...])` (load from "
            "`//build/bazel/rules/components:cml_shard.bzl`) to "
            f"'{dep_pkg}/BUILD.bazel' as part of this change, the same way a dependency "
            "without a Bazel target is migrated. If another agent owns that file in this "
            "task, ask for that exact edit and keep the label; do not drop the include."
        )
        findings.append({
            "source": "cq_reachability",
            "category": "missing_bazel_dependency_target",
            "severity": "error",
            "file": bazel_rel,
            "line": ln,
            "message": msg,
            "remediation": rem,
        })


for _td in target_dirs:
    _bz_rel = os.path.join(_td, "BUILD.bazel")
    try:
        with open(os.path.join(workdir, _bz_rel), "r", encoding="utf-8") as _f:
            check_missing_shard_targets(_bz_rel, _td, ast.parse(_f.read(), filename=_bz_rel))
    except Exception:
        pass

# Strip synthetic `# planter-managed` label assignments from `<build dir>/args.gn`
# so pre-refresh task test labels do not masquerade as real callers of `group("tests")`.
_PLANTER_MANAGED_ARGS_RE = re.compile(r"#\s*planter-managed\b", re.I)
_GN_ARGS_LABEL_ASSIGN_RE = re.compile(r"^\s*([A-Za-z_]\w*_labels)\s*(\+?=|-=)")


def _gn_args_bracket_delta(clean_line):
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


def _consume_gn_args_stmt(raw_lines, start):
    n = len(raw_lines)
    clean_first = gn_code(raw_lines[start])
    depth = _gn_args_bracket_delta(clean_first)
    needs_rhs = bool(re.search(r"(?<![=!<>])=\s*$", clean_first))
    idx = start + 1
    while idx < n and (depth > 0 or needs_rhs):
        clean_ln = gn_code(raw_lines[idx])
        depth = max(0, depth + _gn_args_bracket_delta(clean_ln))
        needs_rhs = bool(re.search(r"(?<![=!<>])=\s*$", clean_ln))
        idx += 1
    return idx


def _find_top_gn_args_bracket_spans(clean_stmt):
    spans = []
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


def _strip_pm_args_comment_from_tail(tail):
    nl = "\n" if tail.endswith("\n") else ""
    body = tail[:-1] if nl else tail
    if _PLANTER_MANAGED_ARGS_RE.search(body):
        clean_b = gn_code(body)
        code_len = len(clean_b.rstrip(" \t"))
        return body[:code_len].rstrip(" \t") + nl
    return tail


def _filter_planter_managed_args_stmt(
    var_name, op, stmt_lines, whole_stmt_managed=False
):
    full_stmt = "".join(stmt_lines)
    clean_full = gn_code(full_stmt)
    spans = _find_top_gn_args_bracket_spans(clean_full)
    if not spans:
        if whole_stmt_managed or _PLANTER_MANAGED_ARGS_RE.search(full_stmt):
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
        next_bound = spans[idx + 1][0] if idx + 1 < len(spans) else len(full_stmt)
        same_line_brackets = open_line_start == close_line_start
        last_on_close_line = next_bound >= close_line_end

        before_open_pm = bool(
            _PLANTER_MANAGED_ARGS_RE.search(full_stmt[prev_bound:open_idx])
        )
        open_rest_code = clean_full[open_idx + 1 : open_line_end].strip()
        close_pre_code = clean_full[close_line_start:close_idx].strip()
        open_hdr_pm = (
            not same_line_brackets
            and not open_rest_code
            and bool(
                _PLANTER_MANAGED_ARGS_RE.search(
                    full_stmt[open_idx + 1 : open_line_end]
                )
            )
        )
        close_ftr_pm = (
            not same_line_brackets
            and not close_pre_code
            and last_on_close_line
            and bool(
                _PLANTER_MANAGED_ARGS_RE.search(
                    full_stmt[close_idx + 1 : close_line_end]
                )
            )
        )
        after_close_pm = last_on_close_line and bool(
            _PLANTER_MANAGED_ARGS_RE.search(full_stmt[close_line_end:next_bound])
        )
        same_line_pm = same_line_brackets and (
            bool(
                _PLANTER_MANAGED_ARGS_RE.search(
                    full_stmt[open_idx : close_idx + 1]
                )
            )
            or (
                last_on_close_line
                and bool(
                    _PLANTER_MANAGED_ARGS_RE.search(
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
                _strip_pm_args_comment_from_tail(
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

        segments = []
        if open_rest_code:
            seg = full_stmt[open_idx + 1 : open_line_end]
            if not seg.endswith("\n"):
                seg += "\n"
            segments.append(
                ("  " + seg.lstrip(" "), full_stmt[open_line_start:open_line_end])
            )
        for mid_ln in full_stmt[open_line_end:close_line_start].splitlines(
            keepends=True
        ):
            segments.append((mid_ln, mid_ln))
        if close_pre_code:
            seg = full_stmt[close_line_start:close_idx].rstrip() + "\n"
            segments.append((seg, full_stmt[close_line_start:close_line_end]))

        kept_segs = []
        kept_elems = 0
        dropped_in_span = False
        pending_comments = []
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
                if _PLANTER_MANAGED_ARGS_RE.search(chk_ln):
                    drop_next = True
                else:
                    pending_comments.append(seg_txt)
                si += 1
                continue
            elem_segs = [(seg_txt, chk_ln)]
            edepth = _gn_args_bracket_delta(gn_code(seg_txt))
            si += 1
            while si < len(segments) and edepth > 0:
                n_txt, n_chk = segments[si]
                elem_segs.append((n_txt, n_chk))
                edepth = max(0, edepth + _gn_args_bracket_delta(gn_code(n_txt)))
                si += 1
            elem_pm = drop_next or any(
                _PLANTER_MANAGED_ARGS_RE.search(c) for _, c in elem_segs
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
            tail = _strip_pm_args_comment_from_tail(tail)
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


def _strip_planter_managed_args_gn(raw_args):
    if not _PLANTER_MANAGED_ARGS_RE.search(raw_args):
        return raw_args
    raw_lines = raw_args.splitlines(keepends=True)
    kept = []
    i = 0
    n = len(raw_lines)
    while i < n:
        line = raw_lines[i]
        if line.lstrip().startswith("#") and _PLANTER_MANAGED_ARGS_RE.search(line):
            while (
                i < n
                and raw_lines[i].lstrip().startswith("#")
                and _PLANTER_MANAGED_ARGS_RE.search(raw_lines[i])
            ):
                i += 1
            if i < n:
                m_next = _GN_ARGS_LABEL_ASSIGN_RE.match(gn_code(raw_lines[i]))
                if m_next:
                    var_name, op = m_next.group(1), m_next.group(2)
                    end = _consume_gn_args_stmt(raw_lines, i)
                    rewritten = _filter_planter_managed_args_stmt(
                        var_name, op, raw_lines[i:end], whole_stmt_managed=True
                    )
                    if rewritten:
                        kept.append(rewritten)
                    i = end
            continue
        m_stmt = _GN_ARGS_LABEL_ASSIGN_RE.match(gn_code(line))
        if m_stmt:
            var_name, op = m_stmt.group(1), m_stmt.group(2)
            end = _consume_gn_args_stmt(raw_lines, i)
            stmt_lines = raw_lines[i:end]
            i = end
            if any(_PLANTER_MANAGED_ARGS_RE.search(ln) for ln in stmt_lines):
                rewritten = _filter_planter_managed_args_stmt(
                    var_name, op, stmt_lines
                )
                if rewritten:
                    kept.append(rewritten)
                continue
            kept.extend(stmt_lines)
            continue
        kept.append(line)
        i += 1
    return "".join(kept)


# Read active build directory `args.gn` (if present) so GN targets referenced in
# build arguments (e.g. `target_labels`, `host_labels`, `developer_test_labels`)
# are recognized as reachable roots in `gn gen`.
def read_active_args_gn_code():
    bdirs = []
    env_bdir = os.environ.get("FUCHSIA_BUILD_DIR", "").strip()
    if env_bdir:
        bdirs.append(env_bdir)
    fx_bdir_file = os.path.join(workdir, ".fx-build-dir")
    if os.path.isfile(fx_bdir_file):
        try:
            with open(fx_bdir_file, "r", encoding="utf-8") as f:
                val = f.read().strip()
            if val:
                bdirs.append(val)
        except OSError:
            pass
    chunks = []
    seen_paths = set()
    for bdir in bdirs:
        full_bdir = bdir if os.path.isabs(bdir) else os.path.join(workdir, bdir)
        args_path = os.path.abspath(os.path.join(full_bdir, "args.gn"))
        if args_path in seen_paths or not os.path.isfile(args_path):
            continue
        seen_paths.add(args_path)
        try:
            with open(args_path, "r", encoding="utf-8") as f:
                chunks.append(gn_code(_strip_planter_managed_args_gn(f.read())))
        except OSError:
            pass
    return "\n".join(chunks)


# Helpers for auditing ancestor GN umbrella `ffx_plugin(plugin_deps = [...])` `group("tests")`
# blocks when child plugins with unit tests migrate to Bazel (`fx bazel2gn` emits `ffx_plugin`
# without `with_unit_tests = true`, so `:<umbrella>_tests` stops aggregating migrated child tests).
STALE_ALL_PLUGINS_COMMENT_RE = re.compile(
    r"(?i)\b(?:aggregates?|includes?|collects?|covers?|runs?)\b[^.;]*"
    r"\b(?:for\s+|of\s+|from\s+|across\s+)?all\s+(?:the\s+)?(?:ffx\s+)?"
    r"(?:sub-?)?(?:plugins?|subcommands?|commands?|`?plugin_deps`?)\b"
)


def _resolve_gn_label(raw_lbl, cur_dir):
    lbl = raw_lbl.split("(", 1)[0].strip()
    if not lbl:
        return None, None
    if lbl.startswith("//"):
        path_part, sep, name_part = lbl[2:].partition(":")
        pkg = path_part.strip("/")
        return pkg, (name_part if sep else os.path.basename(pkg))
    if lbl.startswith(":"):
        return cur_dir, lbl[1:]
    path_part, sep, name_part = lbl.partition(":")
    pkg = os.path.normpath(os.path.join(cur_dir, path_part)).strip("/")
    if pkg == ".":
        pkg = ""
    return pkg, (name_part if sep else os.path.basename(pkg))


def _bazel_ffx_plugin_names(bz_tree):
    names = []
    for node in ast.walk(bz_tree):
        if not isinstance(node, ast.Call):
            continue
        r_nm = (
            node.func.id
            if isinstance(node.func, ast.Name)
            else (node.func.attr if isinstance(node.func, ast.Attribute) else "")
        )
        if r_nm != "ffx_plugin":
            continue
        for kw in node.keywords:
            if (
                kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                names.append(kw.value.value)
    return sorted(set(names))


def _gn_plugin_deps_reach(start_dir, start_plugin, target_pkg, target_plugins):
    queue = [(start_dir, start_plugin)]
    visited = set(queue)
    while queue:
        cur_dir, cur_plug = queue.pop(0)
        cur_rel = os.path.join(cur_dir, "BUILD.gn") if cur_dir else "BUILD.gn"
        cur_code = read_gn(cur_rel)
        if not cur_code:
            continue
        plug_body = gn_block(cur_code, "ffx_plugin", cur_plug)
        if not plug_body:
            continue
        for m_pd in re.finditer(r"\bplugin_deps\s*\+?=\s*\[", plug_body):
            open_b = m_pd.end() - 1
            close_b = closing_bracket(plug_body, open_b)
            for raw_dep in re.findall(r'"([^"]+)"', plug_body[open_b + 1 : close_b]):
                dep_pkg, dep_name = _resolve_gn_label(raw_dep, cur_dir)
                if not dep_pkg or not dep_name:
                    continue
                if dep_pkg == target_pkg and dep_name in target_plugins:
                    return True
                nxt = (dep_pkg, dep_name)
                if nxt in visited:
                    continue
                dep_code = read_gn(os.path.join(dep_pkg, "BUILD.gn"))
                if (
                    dep_code
                    and gn_block(dep_code, "ffx_plugin", dep_name)
                    and not gn_block(dep_code, "group", "tests")
                ):
                    visited.add(nxt)
                    queue.append(nxt)
    return False


def _find_umbrella_ffx_tests_owner(td_pkg, plugin_names):
    anc = os.path.dirname(td_pkg)
    while anc:
        anc_gn_rel = os.path.join(anc, "BUILD.gn")
        anc_full = os.path.join(workdir, anc_gn_rel)
        if os.path.isfile(anc_full):
            try:
                with open(anc_full, "r", encoding="utf-8") as af:
                    anc_raw = af.read()
            except OSError:
                anc_raw = ""
            anc_clean = gn_code(anc_raw)
            if re.search(r'\bgroup\(\s*"tests"\s*\)\s*\{', anc_clean):
                for m_fp in re.finditer(
                    r'\bffx_plugin\(\s*"([^"]+)"\s*\)\s*\{', anc_clean
                ):
                    umb_name = m_fp.group(1)
                    if _gn_plugin_deps_reach(anc, umb_name, td_pkg, set(plugin_names)):
                        return (anc, anc_gn_rel, anc_raw, anc_clean, umb_name)
        next_anc = os.path.dirname(anc)
        if next_anc == anc:
            break
        anc = next_anc
    return None


def _parse_gn_list_sections(list_raw, first_line_no):
    sections = []
    cur = {"first_line": None, "comments": [], "items": []}
    for offset, raw_line in enumerate(list_raw.splitlines()):
        ln = first_line_no + offset
        stripped = raw_line.strip()
        if not stripped:
            if cur["comments"] or cur["items"]:
                sections.append(cur)
                cur = {"first_line": None, "comments": [], "items": []}
            continue
        if cur["first_line"] is None:
            cur["first_line"] = ln
        if stripped.startswith("#"):
            cur["comments"].append(stripped.lstrip("#").strip())
        else:
            for s_val in re.findall(r'"([^"]+)"', gn_code(raw_line)):
                cur["items"].append((s_val, ln))
    if cur["comments"] or cur["items"]:
        sections.append(cur)
    return sections


def _check_umbrella_tests_stale_comment(
    anc_gn_rel, raw_grp, body_start_line, umb_name, seen_keys
):
    blocks = []
    cur_start = None
    cur_lines = []
    for idx, r_line in enumerate(raw_grp.splitlines()):
        s_line = r_line.strip()
        if s_line.startswith("#"):
            if cur_start is None:
                cur_start = body_start_line + idx
            cur_lines.append(s_line.lstrip("#").strip())
        elif cur_lines:
            blocks.append((cur_start, " ".join(cur_lines)))
            cur_start = None
            cur_lines = []
    if cur_lines:
        blocks.append((cur_start, " ".join(cur_lines)))
    for c_line, joined in blocks:
        if not STALE_ALL_PLUGINS_COMMENT_RE.search(joined):
            continue
        if re.search(r"(?i)\b(?:unmigrated|non-migrated|except)\b", joined):
            continue
        dedup_key = ("stale_comment", anc_gn_rel, c_line)
        if dedup_key in seen_keys:
            continue
        seen_keys.add(dedup_key)
        msg_text = (
            f"Comment in `group(\"tests\")` of '{anc_gn_rel}' at line {c_line} still "
            f"claims `:{umb_name}_tests` aggregates tests for all plugins in "
            "`plugin_deps`, which ceases to be true once child plugins migrate to "
            "Bazel (`fx bazel2gn` emits `ffx_plugin` without `with_unit_tests = true`)."
        )
        rem_text = (
            f"Update the comment above `\":{umb_name}_tests\"` in '{anc_gn_rel}' to "
            "clarify that it aggregates `<subdir>:<plugin_name>_tests` only for "
            "unmigrated plugins in `plugin_deps`, and list Bazel-migrated plugin "
            "`:tests` targets in a separate commented section below."
        )
        findings.append({
            "source": "cq_reachability",
            "category": "stale_plugin_tests_aggregation_comment",
            "severity": "error",
            "file": anc_gn_rel,
            "line": c_line,
            "message": msg_text,
            "remediation": rem_text,
        })


# Check whether an umbrella `group("tests")` section already lists pre-existing
# Bazel-migrated child plugin packages from before the current change.
def _has_preexisting_flat_migrated_peer(items, anc, in_scope_pkgs):
    anc_prefix = f"{anc}/" if anc else ""
    for lbl, _ in items:
        i_pkg, _ = _resolve_gn_label(lbl, anc)
        if (
            not i_pkg
            or i_pkg == anc
            or i_pkg in in_scope_pkgs
            or (anc_prefix and not i_pkg.startswith(anc_prefix))
        ):
            continue
        if has_bazel_pkg_in_worktree(i_pkg) and base_bazel_src_of(i_pkg):
            return True
    return False


def _check_umbrella_tests_migrated_section(
    anc, anc_gn_rel, anc_raw, clean_grp, raw_grp, body_start, umb_name, td_pkg, valid_names, seen_keys
):
    rel_td = os.path.relpath(td_pkg, anc)
    in_scope_pkgs = set(target_dirs) | {td_pkg}
    for m_list in re.finditer(r"\b(?:public_)?deps\s*\+?=\s*\[", clean_grp):
        open_b = m_list.end() - 1
        close_b = closing_bracket(clean_grp, open_b)
        first_line_no = anc_raw.count("\n", 0, body_start + open_b + 1) + 1
        sections = _parse_gn_list_sections(raw_grp[open_b + 1 : close_b], first_line_no)
        list_has_umbrella = any(
            _resolve_gn_label(lbl, anc) == (anc, f"{umb_name}_tests")
            for sec in sections
            for lbl, _ in sec["items"]
        )
        if not list_has_umbrella:
            continue
        list_has_migrated_section = any(
            bool(re.search(r"(?i)\b(?:bazel|migrated)\b", " ".join(s["comments"])))
            for s in sections
        )
        for sec in sections:
            td_matches = [
                (lbl, ln)
                for lbl, ln in sec["items"]
                if _resolve_gn_label(lbl, anc)[0] == td_pkg
                and _resolve_gn_label(lbl, anc)[1] in valid_names
            ]
            if not td_matches:
                continue
            mixed_with_umbrella = any(
                _resolve_gn_label(lbl, anc) == (anc, f"{umb_name}_tests")
                for lbl, _ in sec["items"]
            )
            sec_comment = " ".join(sec["comments"])
            # Preserve an established flat `deps` list when pre-existing migrated child
            # plugin packages already share the `:<umb_name>_tests` section without a
            # separate Bazel-migrated section or unmigrated-only section comment.
            if (
                mixed_with_umbrella
                and not list_has_migrated_section
                and not re.search(r"(?i)\b(?:unmigrated|non-migrated)\b", sec_comment)
                and not STALE_ALL_PLUGINS_COMMENT_RE.search(sec_comment)
                and _has_preexisting_flat_migrated_peer(sec["items"], anc, in_scope_pkgs)
            ):
                continue
            has_migrated_comment = bool(
                re.search(r"(?i)\b(?:bazel|migrated)\b", sec_comment)
            )
            unmigrated_in_sec = []
            if not mixed_with_umbrella:
                for lbl, _ in sec["items"]:
                    i_pkg, _ = _resolve_gn_label(lbl, anc)
                    if i_pkg and (
                        (i_pkg == anc and not has_bazel_pkg_in_worktree(anc))
                        or not has_bazel_pkg_in_worktree(i_pkg)
                    ):
                        unmigrated_in_sec.append(lbl)
            if not (mixed_with_umbrella or not has_migrated_comment or unmigrated_in_sec):
                continue
            dedup_key = ("ungrouped_section", anc_gn_rel, sec["first_line"])
            if dedup_key in seen_keys:
                continue
            seen_keys.add(dedup_key)
            report_ln = td_matches[0][1]
            detail = (
                f"mixes unmigrated target(s) ({', '.join(f'`{u}`' for u in unmigrated_in_sec)}) "
                "into the Bazel-migrated plugins section"
                if unmigrated_in_sec
                else f"lists `{td_matches[0][0]}` without a separate commented section "
                f"from `\":{umb_name}_tests\"`"
            )
            msg_text = (
                f"`group(\"tests\")` in '{anc_gn_rel}' {detail}; migrated `ffx_plugin` "
                f"targets define standalone unit tests no longer aggregated by "
                f"`:{umb_name}_tests` and belong in their own commented section."
            )
            rem_text = (
                f"In `group(\"tests\")` of '{anc_gn_rel}', keep `\":{umb_name}_tests\"` "
                "(and any unmigrated test deps) in the first `deps` section, then add a "
                "blank line and a `# Plugins migrated to Bazel define standalone unit "
                f"test targets that are not aggregated by `:{umb_name}_tests`.` comment "
                f"header before sorted Bazel-migrated plugin `:tests` entries such as "
                f"`\"{rel_td}:tests\"`."
            )
            findings.append({
                "source": "cq_reachability",
                "category": "ungrouped_migrated_plugin_tests",
                "severity": "error",
                "file": anc_gn_rel,
                "line": report_ln,
                "message": msg_text,
                "remediation": rem_text,
            })


# Return the external repositories that keep a package's Bazel tests out of
# tests.json: third_party_target_map.json modules whose upstream third_party/<repo>/src
# BUILD.bazel omits `includes` for angled `#include <prefix/...>` headers used by the
# package's C/C++ sources, and (for device tests) Bzlmod modules that cannot build for
# Fuchsia (selecting such a test for tests.json fails `fx build` inside the upstream repo
# while the bazel2gn-generated GN test runs in CQ). Shared with migration_sanity.
def _external_repo_test_blockers(pkg_dir, bz_src, bz_tree, device=True):
    return pcl.external_repo_test_blockers(
        workdir,
        pkg_dir,
        bz_src,
        [raw_lbl for raw_lbl, _ in iter_pkg_dep_labels(bz_tree)],
        device=device,
    )


active_args_gn_code = read_active_args_gn_code()


# When no explicit PLANTER_TARGET_DIR is provided, infer modified BUILD.bazel package
# directories that introduce new runnable Bazel test targets so their bazel_test_suite
# selection is still verified.
def extract_runnable_bazel_test_names(bazel_text):
    names = set()
    if not bazel_text.strip():
        return names
    try:
        tree_b = ast.parse(bazel_text)
    except Exception:
        return names
    runnable_rules = DEVICE_TEST_RULES | HOST_TEST_RULES | {"rustc_test"}
    for stmt in getattr(tree_b, "body", []):
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            continue
        call = stmt.value
        r_name = (
            call.func.id
            if isinstance(call.func, ast.Name)
            else (call.func.attr if isinstance(call.func, ast.Attribute) else "")
        )
        kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
        n_node = kws.get("name")
        if not (isinstance(n_node, ast.Constant) and isinstance(n_node.value, str)):
            continue
        t_name = n_node.value
        if r_name in runnable_rules:
            names.add(t_name)
        elif r_name in RUST_TEST_OWNERS and unit_test_envs(kws):
            names.add(f"{t_name}_test")
    return names


def infer_unwired_test_target_dirs():
    if target_dirs:
        return list(target_dirs)
    inferred = []
    for rel_f in sorted(task_changed_files):
        if os.path.basename(rel_f) != "BUILD.bazel":
            continue
        pkg_d = os.path.dirname(rel_f).strip("/")
        if not pkg_d:
            continue
        abs_f = os.path.join(workdir, rel_f)
        if not os.path.isfile(abs_f):
            continue
        try:
            with open(abs_f, "r", encoding="utf-8") as fh:
                cur_src = fh.read()
        except OSError:
            continue
        cur_tests = extract_runnable_bazel_test_names(cur_src)
        base_tests = extract_runnable_bazel_test_names(base_bazel_src_of(pkg_d))
        if cur_tests - base_tests:
            inferred.append(pkg_d)
    return inferred


effective_target_dirs = infer_unwired_test_target_dirs()
unwired_reported = set()  # (gn_rel, suite) already reported as unwired
umbrella_plugin_findings_seen = set()
for td in effective_target_dirs:
    bazel_rel = os.path.join(td, "BUILD.bazel")
    bazel_full = os.path.join(workdir, bazel_rel)
    gn_rel = os.path.join(td, "BUILD.gn")
    gn_full = os.path.join(workdir, gn_rel)

    if not os.path.isfile(bazel_full):
        continue

    try:
        with open(bazel_full, "r", encoding="utf-8") as f:
            bazel_src = f.read()
        tree = ast.parse(bazel_src, filename=bazel_rel)
    except Exception:
        continue

    check_missing_bazel_dep_packages(bazel_rel, td, tree)

    gn_src = ""
    if os.path.isfile(gn_full):
        try:
            with open(gn_full, "r", encoding="utf-8") as f:
                gn_src = f.read()
        except Exception:
            gn_src = ""

    # Dual-built packages blocked by an upstream external repository keep running their
    # tests via the generated GN copy: skip fx_test packaging/preservation requirements and
    # handle their `bazel_test_suite()` export specially below. A blocked package that is not
    # dual-built is reported by migration_sanity unbuildable_external_dep_device_test.
    ext_blockers_by_kind = {
        "target": _external_repo_test_blockers(td, bazel_src, tree, device=True),
        "host": _external_repo_test_blockers(td, bazel_src, tree, device=False),
    }
    ext_suite_blocked = bool(SENTINEL_RE.search(gn_src) and ext_blockers_by_kind["target"])

    # Verify that every unskipped top-level rule call in a sentinel-synced BUILD.bazel
    # is known to `build/tools/bazel2gn/constants.go` (`bazelRuleToGNTemplate`).
    if SENTINEL_RE.search(gn_src) and worktree_b2gn_rule_map:
        for r_name, r_tgt, r_ln, is_sk in _extract_bazel_rule_calls(bazel_src, bazel_rel):
            if (
                not is_sk
                and r_name not in worktree_b2gn_rule_map
                and (bazel_rel, r_ln) not in reported_b2gn_rule_lines
            ):
                tgt_desc = (
                    f"`{r_name}(name = \"{r_tgt}\")`" if r_tgt else f"`{r_name}(...)`"
                )
                msg_unk = (
                    f"{tgt_desc} in '{bazel_rel}' is not preceded by `# @bazel2gn:skip`, "
                    f"and `{r_name}` is not a known Bazel rule in "
                    "`build/tools/bazel2gn/constants.go` (`bazelRuleToGNTemplate`), so "
                    f"`verify_bazel2gn` fails with `{r_name} is not a known Bazel rule "
                    "to convert to GN`."
                )
                rem_unk = (
                    f"Replace `{r_name}` in '{bazel_rel}' with the supported Bazel rule "
                    "mapped in `build/tools/bazel2gn/constants.go` (for example, "
                    "`fx_cc_test_binary` from `//build/bazel/rules/cc:fx_cc_test_binary.bzl` "
                    f"for `cc_test_executable`) and re-run `fx bazel2gn -d {td}`, or add a "
                    "justified `# @bazel2gn:skip` annotation if the target is Bazel-only."
                )
                findings.append({
                    "source": "cq_reachability",
                    "category": "unknown_bazel2gn_rule",
                    "severity": "error",
                    "file": bazel_rel,
                    "line": r_ln,
                    "message": msg_unk,
                    "remediation": rem_unk,
                })

    has_explicit_rustc_test = any(
        isinstance(n, ast.Call)
        and (
            (isinstance(n.func, ast.Name) and n.func.id in ("rustc_test", "host_rustc_test"))
            or (isinstance(n.func, ast.Attribute) and n.func.attr in ("rustc_test", "host_rustc_test"))
        )
        for n in ast.walk(tree)
    )
    base_gn_ref = change_base if change_base != "HEAD" else "HEAD~1"
    base_gn_src = git_show(base_gn_ref, gn_rel) if gn_rel else ""

    test_targets = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        rule_name = ""
        if isinstance(node.func, ast.Name):
            rule_name = node.func.id
        elif isinstance(node.func, ast.Attribute):
            rule_name = node.func.attr
        kws = {kw.arg: kw.value for kw in node.keywords if kw.arg}
        t_name = ""
        call_lineno = getattr(node, "lineno", 1)
        lineno = call_lineno
        for kw in node.keywords:
            if kw.arg == "name" and isinstance(kw.value, ast.Constant) and isinstance(kw.value.value, str):
                t_name = kw.value.value
                lineno = kw.lineno
        if not t_name:
            continue
        if rule_name in TEST_RULES and not pcl.bazel_ast_has_tag(
            kws.get("tags"), "manual"
        ):
            test_targets.append((t_name, rule_name, lineno, [call_lineno]))
        elif rule_name in RUST_TEST_OWNERS and unit_test_envs(kws) and not has_explicit_rustc_test:
            unit_t_name = t_name + "_test"
            has_gn_tests_group = bool(
                re.search(r'\bgroup\(\s*"tests"\s*\)|\bbazel_test_suite\(', gn_src)
                or re.search(r'":' + re.escape(unit_t_name) + r'(?:\(|")', base_gn_src)
            )
            if has_gn_tests_group:
                for kw in node.keywords:
                    if kw.arg in ("with_unit_tests", "with_host_unit_tests"):
                        test_targets.append(
                            (unit_t_name, f"{rule_name}({kw.arg})", kw.lineno, [call_lineno, kw.lineno])
                        )
                        break

    parent_gn = os.path.join(workdir, os.path.dirname(td), "BUILD.gn")
    parent_gn_src = ""
    if os.path.isfile(parent_gn):
        try:
            with open(parent_gn, "r", encoding="utf-8") as f:
                parent_gn_src = f.read()
        except Exception:
            parent_gn_src = ""

    def direct_gn_test_callers(pkg_dir, target_name):
        return direct_gn_callers(pkg_dir, target_name)

    # Check whether group("tests") in pkg_dir/BUILD.gn is referenced by any ancestor BUILD.gn
    # or any other .gn/.gni file in the checkout.
    def gn_tests_group_is_referenced(pkg_dir):
        if direct_gn_test_callers(pkg_dir, "tests"):
            return True
        abs_tests_re = re.compile(
            r'"//'
            + re.escape(pkg_dir)
            + (
                r'(?::tests)?(?:\([^"]*\))?"'
                if os.path.basename(pkg_dir) == "tests"
                else r':tests(?:\([^"]*\))?"'
            )
        )
        # Check whether group("tests") in pkg_dir/BUILD.gn is referenced by any ancestor BUILD.gn,
        # active build-directory args.gn, or any other .gn/.gni file in the checkout.
        if active_args_gn_code and abs_tests_re.search(active_args_gn_code):
            return True
        for cand_rel in _gn_files_mentioning(pkg_dir):
            if os.path.dirname(cand_rel).strip("/") == pkg_dir:
                continue
            if abs_tests_re.search(gn_dep_code(read_gn(cand_rel))):
                return True
        return False

    # Check whether test target t_name of pkg_dir is selected by a wired GN pattern group
    # (`bazel_test_suite(tests = ...)`).
    # This covers Bazel-only host tests (e.g. host tools bridged to GN with bazel_host_tool()
    # instead of bazel2gn), which intentionally have no GN test target or group("tests").
    def wired_via_bazel_test_suite(pkg_dir, t_name):
        return any(pattern_group_is_wired(g) for g in test_pattern_selection(pkg_dir, t_name)[0])

    bazel_lines = bazel_src.splitlines()
    base_gn_clean = gn_code(base_gn_src) if base_gn_src else ""

    # Map each unskipped `fx_test` target to the `fuchsia_test_package` name generated by
    # bazel2gn from its same-package `fx_package(test_components = [...])` target, and
    # collect all converted test `fx_package` targets `{pkg_name: lineno}`.
    def _collect_fx_test_gn_package_info():
        converted_pkgs = {}
        fx_test_to_pkg = {}
        for call_node in ast.walk(tree):
            if not isinstance(call_node, ast.Call):
                continue
            r_name = (
                call_node.func.id
                if isinstance(call_node.func, ast.Name)
                else (
                    call_node.func.attr
                    if isinstance(call_node.func, ast.Attribute)
                    else ""
                )
            )
            if r_name not in ("fx_package", "fx_test"):
                continue
            kw_map = {kw.arg: kw for kw in call_node.keywords if kw.arg}
            name_kw = kw_map.get("name")
            if not (
                name_kw
                and isinstance(name_kw.value, ast.Constant)
                and isinstance(name_kw.value.value, str)
            ):
                continue
            c_name = name_kw.value.value
            c_lineno = getattr(call_node, "lineno", 1)
            if has_skip_above(bazel_lines, c_lineno):
                continue
            if r_name == "fx_package":
                tc_kw = kw_map.get("test_components")
                tc_val = tc_kw.value if tc_kw is not None else None
                while isinstance(tc_val, ast.Tuple):
                    break
                has_unskipped_comp = bool(
                    tc_kw is not None
                    and isinstance(tc_val, ast.List)
                    and not has_skip_above(bazel_lines, tc_kw.lineno)
                    and any(
                        isinstance(elm, ast.Constant)
                        and isinstance(elm.value, str)
                        and not has_skip_above(bazel_lines, elm.lineno)
                        for elm in tc_val.elts
                    )
                )
                if has_unskipped_comp:
                    converted_pkgs[c_name] = c_lineno
            elif r_name == "fx_test":
                pkg_kw = kw_map.get("package")
                if (
                    pkg_kw is not None
                    and isinstance(pkg_kw.value, ast.Constant)
                    and isinstance(pkg_kw.value.value, str)
                    and not has_skip_above(bazel_lines, pkg_kw.lineno)
                ):
                    fx_test_to_pkg[c_name] = local_name(pkg_kw.value.value, td)
        pkg_map = {
            ft: pkg if pkg in converted_pkgs else None
            for ft, pkg in fx_test_to_pkg.items()
        }
        return pkg_map, converted_pkgs

    fx_test_gn_pkg_map, converted_fx_test_pkgs = _collect_fx_test_gn_package_info()

    # Check whether a test target ran on host in base BUILD.gn (`:<name>($host_toolchain)`).
    def ran_on_host_in_base_gn(t_name):
        if not base_gn_clean:
            return False
        return bool(
            re.search(
                r'":' + re.escape(t_name) + r'\(\$host_toolchain\)"',
                base_gn_clean,
            )
        )

    # Check whether a pre-migration GN test binary existed in base BUILD.gn without
    # any local, ancestor, or cross-package GN reference (so leaving its migrated
    # copy unreferenced preserves 1-to-1 parity without speculative wiring).
    def was_unreferenced_gn_test_binary_at_base(t_name):
        if not base_gn_clean or not t_name:
            return False
        bin_decl_re = re.compile(
            r'\b(?:test|cc_test_executable|rustc_test|go_test)\(\s*"'
            + re.escape(t_name)
            + r'"\s*\)'
        )
        if not bin_decl_re.search(base_gn_clean):
            return False
        base_dep_code = gn_dep_code(base_gn_clean)
        local_ref_pat = (
            r'"(?://' + re.escape(td) + r')?:' + re.escape(t_name) + r'(?:\(|")'
            if td
            else r'":' + re.escape(t_name) + r'(?:\(|")'
        )
        if td and t_name == os.path.basename(td):
            local_ref_pat += r'|"//' + re.escape(td) + r'(?:\(|")'
        if re.search(local_ref_pat, base_dep_code):
            return False
        if direct_gn_test_callers(td, t_name):
            return False
        return not _is_referenced_by_cross_pkg_gn(td, t_name)

    # Check whether any ancestor BUILD.gn references pkg_dir:tests($host_toolchain).
    def ancestor_gn_calls_host_tests_group(pkg_dir):
        if not pkg_dir:
            return False
        anc = os.path.dirname(pkg_dir)
        while True:
            anc_rel = os.path.join(anc, "BUILD.gn") if anc else "BUILD.gn"
            anc_code = strip_bazel_test_suites(read_gn(anc_rel))
            if anc_code:
                rel_from_anc = os.path.relpath(pkg_dir, anc) if anc else pkg_dir
                pat = (
                    r'"(?://'
                    + re.escape(pkg_dir)
                    + r"|"
                    + re.escape(rel_from_anc)
                    + r'):tests\(\$host_toolchain\)"'
                )
                if os.path.basename(pkg_dir) == "tests":
                    pat += (
                        r'|"(?://'
                        + re.escape(pkg_dir)
                        + r"|"
                        + re.escape(rel_from_anc)
                        + r')\(\$host_toolchain\)"'
                    )
                if re.search(pat, anc_code):
                    return True
            if not anc:
                break
            anc = os.path.dirname(anc)
        return False

    # Check whether character offset `pos` in `code` lies inside an `if (is_host)` block.
    def _pos_in_is_host_block(code, pos):
        for mh in re.finditer(r"\bif\s*\(\s*is_host\b[^{]*\{", code):
            brace_i = mh.end() - 1
            end_i = closing(code, brace_i)
            if brace_i < pos < end_i:
                return True
        return False

    # Check whether a base GN `with_unit_tests = true` target (`:<ut_name>`) was
    # decomposed into a standalone `rustc_test("<ut_name>")` kept above
    # `## BAZEL2GN SENTINEL` in BUILD.gn and remains wired into GN tests.
    def decomposed_unit_test_kept_above_sentinel(ut_name):
        if not gn_src:
            return False
        m_sent_ut = SENTINEL_RE.search(gn_src)
        if not m_sent_ut:
            return False
        gn_pre_clean = strip_bazel_test_suites(gn_code(gn_src[: m_sent_ut.start()]))
        if not re.search(
            r'\brustc_test\(\s*"' + re.escape(ut_name) + r'"\s*\)\s*\{',
            gn_pre_clean,
        ):
            return False
        host_ref_pat = (
            r'"(?://' + re.escape(td) + r')?:' + re.escape(ut_name) + r'\(\$host_toolchain\)"'
            if td
            else r'":' + re.escape(ut_name) + r'\(\$host_toolchain\)"'
        )
        if (
            ran_on_host_in_base_gn(ut_name)
            and not re.search(host_ref_pat, gn_pre_clean)
            and not direct_gn_test_callers(td, ut_name)
        ):
            return False
        if direct_gn_test_callers(td, ut_name):
            return True
        blocks = {}
        for mb in re.finditer(r'\b[A-Za-z_]\w*\(\s*"([^"]+)"\s*\)\s*\{', gn_pre_clean):
            b_name = mb.group(1)
            b_body = gn_pre_clean[mb.end() : closing(gn_pre_clean, mb.end() - 1)]
            blocks[b_name] = blocks.get(b_name, "") + "\n" + b_body
        queue = ["tests"] if "tests" in blocks else []
        visited = set(queue)
        while queue:
            cur_body = blocks[queue.pop(0)]
            if refs_local(cur_body, td, ut_name):
                return True
            for cand_name in blocks:
                if cand_name not in visited and refs_local(cur_body, td, cand_name):
                    visited.add(cand_name)
                    queue.append(cand_name)
        return False

    # Verify that any host-only GN unit test (`rustc_test` or `go_test`) kept above
    # `## BAZEL2GN SENTINEL` in BUILD.gn is explicitly qualified with `($host_toolchain)`
    # in `group("tests")` so static parity checks (`review_diff/unit_test_parity`) do not
    # treat the group("tests") dependency as build-only.
    def check_kept_pre_sentinel_host_tests():
        if not gn_src:
            return
        m_sent_ht = SENTINEL_RE.search(gn_src)
        if not m_sent_ht:
            return
        gn_pre_clean = strip_bazel_test_suites(gn_code(gn_src[: m_sent_ht.start()]))
        file_is_host = bool(
            re.search(r"\bassert\s*\(\s*is_host\b", gn_pre_clean)
            or ancestor_gn_calls_host_tests_group(td)
        )
        if not file_is_host and not re.search(r"\bif\s*\(\s*is_host\b", gn_pre_clean):
            return
        bazel_test_names = {tn for tn, _, _, _ in test_targets}
        pkg_wrapper_bodies = [
            gn_pre_clean[mp.end() : closing(gn_pre_clean, mp.end() - 1)]
            for mp in re.finditer(
                r'\b(?:fuchsia_(?:unit)?test_(?:package|component)|fuchsia_component|bootfs_test)'
                r'\(\s*"[^"]+"\s*\)\s*\{',
                gn_pre_clean,
            )
        ]
        for mt in re.finditer(
            r'\b(rustc_test|go_test)\(\s*"([^"]+)"\s*\)\s*\{',
            gn_pre_clean,
        ):
            t_tmpl, t_name = mt.group(1), mt.group(2)
            t_body = gn_pre_clean[mt.end() : closing(gn_pre_clean, mt.end() - 1)]
            out_m = re.search(r'\boutput_name\s*=\s*"([^"]+)"', t_body)
            if t_name in bazel_test_names or (out_m and out_m.group(1) in bazel_test_names):
                continue
            if any(refs_local(wb, td, t_name) for wb in pkg_wrapper_bodies):
                continue
            if is_packaged_by_kept_gn_test_package(gn_src, td, t_name):
                continue
            test_is_host = (
                file_is_host
                or _pos_in_is_host_block(gn_pre_clean, mt.start())
                or ran_on_host_in_base_gn(t_name)
            )
            unqual_pat = (
                r'"(?://' + re.escape(td) + r')?:' + re.escape(t_name) + r'"'
                if td
                else r'":' + re.escape(t_name) + r'"'
            )
            host_pat = (
                r'"(?://' + re.escape(td) + r')?:' + re.escape(t_name) + r'\(\$host_toolchain\)"'
                if td
                else r'":' + re.escape(t_name) + r'\(\$host_toolchain\)"'
            )
            for mg in re.finditer(r'\bgroup\(\s*"tests"\s*\)\s*\{', gn_pre_clean):
                g_body = gn_pre_clean[mg.end() : closing(gn_pre_clean, mg.end() - 1)]
                m_unqual = re.search(unqual_pat, g_body)
                if not m_unqual or re.search(host_pat, g_body):
                    continue
                ref_abs_pos = mg.end() + m_unqual.start()
                if not (test_is_host or _pos_in_is_host_block(gn_pre_clean, ref_abs_pos)):
                    continue
                g_line = gn_pre_clean.count("\n", 0, mg.start()) + 1
                msg_text = (
                    f"`group(\"tests\")` above `## BAZEL2GN SENTINEL` in '{gn_rel}' "
                    f"lists kept host `{t_tmpl}(\"{t_name}\")` as '\":{t_name}\"' "
                    "without `($host_toolchain)`, which static parity analysis "
                    "treats as build-only (`review_diff/unit_test_parity`)."
                )
                rem_text = (
                    f"Replace '\":{t_name}\"' with '\":{t_name}($host_toolchain)\"' "
                    f"in `group(\"tests\")` above `## BAZEL2GN SENTINEL` in '{gn_rel}' "
                    "so both GN and static parity checks recognize that the kept "
                    "host unit test still runs."
                )
                findings.append({
                    "source": "cq_reachability",
                    "category": "unqualified_kept_host_test",
                    "severity": "error",
                    "file": gn_rel,
                    "line": g_line,
                    "message": msg_text,
                    "remediation": rem_text,
                })

    # Verify that unit tests and group("tests") present in base BUILD.gn are not dropped.
    def check_base_gn_test_preservation():
        if not base_gn_clean or not FX_TEST_AVAILABLE or ext_suite_blocked:
            return
        had_base_tests_group = bool(re.search(r'\bgroup\(\s*"tests"\s*\)\s*\{', base_gn_clean))
        has_now_tests_group = bool(
            gn_src and re.search(r'\bgroup\(\s*"tests"\s*\)\s*\{', gn_code(gn_src))
        )
        top_gn_test_names = []
        if SENTINEL_RE.search(gn_src):
            for tn, r_nm, _, c_lns in test_targets:
                if any(has_skip_above(bazel_lines, ln) for ln in c_lns):
                    continue
                if r_nm == "fx_test":
                    mapped_pkg = fx_test_gn_pkg_map.get(tn)
                    if mapped_pkg:
                        top_gn_test_names.append(mapped_pkg)
                    continue
                if r_nm == "fx_bootfs_test":
                    continue
                if (
                    r_nm in ("rustc_test", "cc_test", "fx_cc_test_binary")
                    or r_nm.startswith("rustc_")
                ) and not ran_on_host_in_base_gn(tn) and _pre_sentinel_packages_test_bin(
                    gn_src, td, "", tn, allow_post_sentinel=True
                ):
                    continue
                top_gn_test_names.append(tn)
            for pkg_nm in converted_fx_test_pkgs:
                if pkg_nm not in top_gn_test_names:
                    top_gn_test_names.append(pkg_nm)
        else:
            top_gn_test_names = [
                tn for tn, r_nm, _, _ in test_targets if r_nm not in ("fx_test", "fx_bootfs_test")
            ]
        all_tests_wired_in_anc_gn = bool(
            top_gn_test_names
            and not gn_tests_group_is_referenced(td)
            and all(direct_gn_test_callers(td, gn_tn) for gn_tn in top_gn_test_names)
        )
        # Collect runnable Bazel test targets that tests.json should list, excluding
        # inner test binaries packaged into a local `fx_test`/`fx_unittest_package` or
        # wrapped by `wrap_host_rust_test`/`host_test`.
        has_device_runner = any(r in DEVICE_TEST_RULES for _, r, _, _ in test_targets)
        host_wrapper_targets = []
        wrapped_inner_bins = set()
        for call_n in ast.walk(tree):
            if not isinstance(call_n, ast.Call):
                continue
            c_rule = (
                call_n.func.id
                if isinstance(call_n.func, ast.Name)
                else (call_n.func.attr if isinstance(call_n.func, ast.Attribute) else "")
            )
            c_kws = {kw.arg: kw.value for kw in call_n.keywords if kw.arg}
            c_nm_v = c_kws.get("name")
            c_nm = (
                c_nm_v.value
                if isinstance(c_nm_v, ast.Constant) and isinstance(c_nm_v.value, str)
                else ""
            )
            if (
                c_nm
                and c_rule in HOST_TEST_RULES
                and not (
                    pcl.bazel_ast_has_tag(c_kws.get("tags"), "manual")
                    and skips_patterns_when_manual(c_rule)
                )
            ):
                host_wrapper_targets.append(c_nm)
            if c_rule in ("wrap_host_rust_test", "host_test") and c_nm:
                for b_attr in ("binary_name", "binary", "unstripped_binary"):
                    bv = c_kws.get(b_attr)
                    if isinstance(bv, ast.Constant) and isinstance(bv.value, str):
                        bn = (
                            local_name(bv.value, td)
                            if (":" in bv.value or bv.value.startswith("//"))
                            else bv.value
                        )
                        if bn:
                            wrapped_inner_bins.add(bn)
            if has_device_runner and c_rule in (
                "fx_bootfs_test",
                "fx_packaged_binary",
                "fx_unittest_package",
                "fx_unittest_component",
                "fx_test_component",
                "fx_component",
            ):
                for b_attr in ("binary", "unit_tests", "deps"):
                    bv = c_kws.get(b_attr)
                    if isinstance(bv, ast.Constant) and isinstance(bv.value, str):
                        bn = local_name(bv.value, td)
                        if bn:
                            wrapped_inner_bins.add(bn)
                    elif bv is not None:
                        for s_lbl in list_strings(bv):
                            bn = local_name(s_lbl, td)
                            if bn:
                                wrapped_inner_bins.add(bn)
        suite_target_names = list(
            dict.fromkeys(
                [
                    tn
                    for tn, r, _, _ in test_targets
                    if not (
                        r in ("fx_cc_test_binary", "cc_test", "rustc_test", "go_test")
                        and tn in wrapped_inner_bins
                    )
                ]
                + host_wrapper_targets
            )
        )
        # Bazel-only tests (no GN test target left in BUILD.gn) reached through a wired
        # bazel_test_suite keep CI coverage, provided nothing still depends on `//td:tests`.
        all_tests_wired_via_bazel_suite = bool(
            suite_target_names
            and not gn_tests_group_is_referenced(td)
            and all(wired_via_bazel_test_suite(td, tn) for tn in suite_target_names)
        )
        has_todo_omitted_test = bool(re.search(r"#\s*TODO\b", bazel_src))
        if (
            had_base_tests_group
            and (gn_src or gn_tests_group_is_referenced(td))
            and not has_now_tests_group
            and (
                gn_tests_group_is_referenced(td)
                or (
                    not all_tests_wired_in_anc_gn
                    and not all_tests_wired_via_bazel_suite
                )
            )
            and (gn_tests_group_is_referenced(td) or test_targets or not has_todo_omitted_test)
        ):
            msg_text = (
                f"'{gn_rel}' defined `group(\"tests\")` in base GN, "
                "but `group(\"tests\")` was removed during migration while callers or "
                "package tests still depend on it, dropping CI build and test verification."
            )
            rem_text = (
                f"Restore `group(\"tests\") {{ testonly = true deps = [ ... ] }}` "
                f"in '{gn_rel}' (or wire the generated GN test target directly into the "
                f"parent `BUILD.gn` `group(\"tests\")` when nothing references `//{td}:tests`). "
                f"For the Bazel tests, {test_selection_hint(td)}."
            )
            findings.append({
                "source": "cq_reachability",
                "category": "dropped_tests_group",
                "severity": "error",
                "file": gn_rel,
                "line": 1,
                "message": msg_text,
                "remediation": rem_text,
            })
        for m_ut in re.finditer(
            r'\b(rustc_library|rustc_binary|rustc_proc_macro)\(\s*"([^"]+)"\s*\)\s*\{',
            base_gn_clean,
        ):
            lib_name = m_ut.group(2)
            lib_body = base_gn_clean[m_ut.end() : closing(base_gn_clean, m_ut.end() - 1)]
            if not re.search(r"\bwith_unit_tests\s*=\s*true\b", lib_body):
                continue
            ut_name = f"{lib_name}_test"
            if not re.search(r'":' + re.escape(ut_name) + r'(?:\(|")', base_gn_clean):
                continue
            if decomposed_unit_test_kept_above_sentinel(ut_name):
                continue
            ut_reachable_in_gn = bool(
                gn_tests_group_is_referenced(td)
                or direct_gn_test_callers(td, ut_name)
                or re.search(r"\bfuchsia_(?:unit)?test_package\s*\(", base_gn_clean)
            )
            if not test_targets and (ut_reachable_in_gn or not has_todo_omitted_test):
                msg_text = (
                    f"`{m_ut.group(1)}(\"{lib_name}\")` in '{gn_rel}' had "
                    f"`with_unit_tests = true` (`:{ut_name}` wired into tests in base GN), "
                    f"but '{bazel_rel}' defines no unit test target for it."
                )
                rem_text = (
                    f"Migrate `:{ut_name}` to '{bazel_rel}' (`rustc_test(name = "
                    f"\"{ut_name}\", crate = \":{lib_name}\")`, plus "
                    "`fx_unittest_package` for target tests and `wrap_host_rust_test` "
                    f"when GN ran it on `$host_toolchain`), and {test_selection_hint(td)}."
                )
                findings.append({
                    "source": "cq_reachability",
                    "category": "missing_migrated_tests",
                    "severity": "error",
                    "file": bazel_rel,
                    "line": 1,
                    "message": msg_text,
                    "remediation": rem_text,
                })
            elif ran_on_host_in_base_gn(ut_name) and not any(
                r in HOST_TEST_RULES for _, r, _, _ in test_targets
            ) and not re.search(r"\b(?:wrap_host_rust_test|host_rustc_test)\s*\(", bazel_src):
                msg_text = (
                    f"'{gn_rel}' ran `:{ut_name}($host_toolchain)` on host in CI "
                    f"in base GN, but '{bazel_rel}' does not declare "
                    f"`wrap_host_rust_test(name = \"{lib_name}_host_test\", "
                    f"binary_name = \"{ut_name}\")` (or `host_rustc_test`)."
                )
                rem_text = (
                    f"Add `wrap_host_rust_test(name = \"{lib_name}_host_test\", "
                    f"binary_name = \"{ut_name}\")` in '{bazel_rel}', keep "
                    f"'\":{ut_name}($host_toolchain)\"' in `group(\"tests\")`, and "
                    f"{test_selection_hint(td)}."
                )
                findings.append({
                    "source": "cq_reachability",
                    "category": "missing_bazel_host_test_wrapper",
                    "severity": "error",
                    "file": bazel_rel,
                    "line": 1,
                    "message": msg_text,
                    "remediation": rem_text,
                })

        # Verify that GN `ffx_plugin` inline unit tests (`with_unit_tests = true` and
        # `args_with_unit_tests = true`) are decomposed into standalone Rust test targets.
        def check_base_ffx_plugin_unit_tests():
            try:
                bz_tree = ast.parse(bazel_src)
            except SyntaxError:
                return
            tested_crates = set()
            bazel_test_names_set = set()
            for c_node in ast.walk(bz_tree):
                if not isinstance(c_node, ast.Call):
                    continue
                r_nm = (
                    c_node.func.id
                    if isinstance(c_node.func, ast.Name)
                    else (
                        c_node.func.attr
                        if isinstance(c_node.func, ast.Attribute)
                        else ""
                    )
                )
                if r_nm not in ("host_rustc_test", "rustc_test", "rust_test"):
                    continue
                c_kws = {kw.arg: kw.value for kw in c_node.keywords if kw.arg}
                nm_v = c_kws.get("name")
                if isinstance(nm_v, ast.Constant) and isinstance(nm_v.value, str):
                    bazel_test_names_set.add(nm_v.value)
                cr_v = c_kws.get("crate")
                if isinstance(cr_v, ast.Constant) and isinstance(cr_v.value, str):
                    ln = local_name(cr_v.value, td)
                    if ln:
                        tested_crates.add(ln)

            for m_fp in re.finditer(
                r'\bffx_plugin\(\s*"([^"]+)"\s*\)\s*\{', base_gn_clean
            ):
                p_name = m_fp.group(1)
                fp_body = base_gn_clean[
                    m_fp.end() : closing(base_gn_clean, m_fp.end() - 1)
                ]
                specs = (
                    (
                        "with_unit_tests",
                        "test_deps",
                        p_name,
                        f"{p_name}_test",
                        "sources",
                        "src/lib.rs",
                    ),
                    (
                        "args_with_unit_tests",
                        "args_test_deps",
                        f"{p_name}_args",
                        f"{p_name}_args_test",
                        "args_sources",
                        "src/args.rs",
                    ),
                )
                for attr_nm, deps_attr, crate_nm, ut_nm, src_attr, def_src in specs:
                    if not re.search(rf"\b{attr_nm}\s*=\s*true\b", fp_body):
                        continue
                    if (
                        crate_nm in tested_crates
                        or ut_nm in bazel_test_names_set
                        or f"{crate_nm}_lib_test" in bazel_test_names_set
                        or decomposed_unit_test_kept_above_sentinel(ut_nm)
                        or has_todo_omitted_test
                    ):
                        continue
                    src_m = re.search(
                        rf"\b{src_attr}\s*=\s*\[([^\]]*)\]", fp_body
                    )
                    rel_srcs = (
                        re.findall(r'"([^"]+)"', src_m.group(1))
                        if src_m
                        else [def_src]
                    ) or [def_src]
                    has_rust_tests = False
                    for rs_rel in rel_srcs:
                        rs_abs = os.path.join(workdir, td, rs_rel.lstrip("/"))
                        if not os.path.isfile(rs_abs):
                            has_rust_tests = True
                            break
                        try:
                            with open(rs_abs, encoding="utf-8", errors="ignore") as rf:
                                rs_txt = rf.read()
                        except OSError:
                            has_rust_tests = True
                            break
                        if re.search(
                            r"#\s*\[\s*(?:cfg\b[^\]]*\btest\b|(?:\w+::)*test(?:_case)?\b)|\bproptest!\s*[\(\{]",
                            rs_txt,
                        ) or re.search(r"(?m)^\s*(?:pub\s+)?mod\s+\w+\s*;", rs_txt):
                            has_rust_tests = True
                            break
                    if not has_rust_tests:
                        continue
                    suite_hint = test_selection_hint(td)
                    msg_text = (
                        f"`ffx_plugin(\"{p_name}\")` in '{gn_rel}' had "
                        f"`{attr_nm} = true`, but '{bazel_rel}' defines no "
                        f"`host_rustc_test` for `:{crate_nm}` (`:{ut_nm}`), "
                        "dropping its unit tests."
                    )
                    rem_text = (
                        f"Add `host_rustc_test(name = \"{ut_nm}\", "
                        f"crate = \":{crate_nm}\", deps = [<GN {deps_attr}>])` "
                        f"in '{bazel_rel}' (the Bazel `ffx_plugin` macro does not "
                        f"accept inline `{attr_nm}` or `{deps_attr}` attributes), "
                        f"re-run `fx bazel2gn -d {td}`, wire "
                        f"'\":{ut_nm}($host_toolchain)\"' into `group(\"tests\")` "
                        f"in '{gn_rel}', and {suite_hint}."
                    )
                    findings.append({
                        "source": "cq_reachability",
                        "category": "missing_migrated_tests",
                        "severity": "error",
                        "file": bazel_rel,
                        "line": 1,
                        "message": msg_text,
                        "remediation": rem_text,
                    })

        check_base_ffx_plugin_unit_tests()

    # Verify that ancestor GN umbrella `ffx_plugin(plugin_deps = [...])` `group("tests")`
    # targets wire migrated child plugin `:tests` directly in a dedicated commented section
    # and update stale "for all plugins" aggregation comments.
    def check_umbrella_ffx_plugin_tests_group():
        plugin_names = _bazel_ffx_plugin_names(tree)
        if not plugin_names or not (test_targets or converted_fx_test_pkgs) or not SENTINEL_RE.search(gn_src):
            return
        has_gn_tests = (
            any(
                not any(has_skip_above(bazel_lines, ln) for ln in c_lns)
                and (r_nm != "fx_test" or bool(fx_test_gn_pkg_map.get(t_nm)))
                for t_nm, r_nm, _, c_lns in test_targets
            )
            or bool(converted_fx_test_pkgs)
            or bool(re.search(r'\bgroup\(\s*"tests"\s*\)\s*\{', gn_code(gn_src)))
        )
        if not has_gn_tests:
            return
        owner = _find_umbrella_ffx_tests_owner(td, plugin_names)
        if not owner:
            return
        anc, anc_gn_rel, anc_raw, anc_clean, umb_name = owner
        rel_td = os.path.relpath(td, anc)
        valid_names = (
            {"tests"}
            | {tn for tn, _, _, _ in test_targets}
            | set(converted_fx_test_pkgs.keys())
        )
        stale_subtargets = {f"{pn}_tests" for pn in plugin_names}
        wired_in_anc = False
        first_grp_line = 1
        for m_grp in re.finditer(r'\bgroup\(\s*"tests"\s*\)\s*\{', anc_clean):
            end_pos = closing(anc_clean, m_grp.end() - 1)
            body_start = m_grp.end()
            clean_grp = anc_clean[body_start:end_pos]
            raw_grp = anc_raw[body_start:end_pos]
            grp_line = anc_raw.count("\n", 0, m_grp.start()) + 1
            body_start_line = anc_raw.count("\n", 0, body_start) + 1
            if (
                re.search(r'":tests\(\$host_toolchain\)"', clean_grp)
                and not refs_local(clean_grp, anc, f"{umb_name}_tests")
            ):
                continue
            first_grp_line = grp_line
            for raw_lbl in re.findall(r'"([^"]+)"', clean_grp):
                l_pkg, l_nm = _resolve_gn_label(raw_lbl, anc)
                if l_pkg == td and l_nm in valid_names:
                    wired_in_anc = True
                elif l_pkg == td and l_nm in stale_subtargets:
                    s_key = ("stale_subtarget", anc_gn_rel, raw_lbl)
                    if s_key not in umbrella_plugin_findings_seen:
                        umbrella_plugin_findings_seen.add(s_key)
                        findings.append({
                            "source": "cq_reachability",
                            "category": "stale_ffx_plugin_tests_subtarget",
                            "severity": "error",
                            "file": anc_gn_rel,
                            "line": grp_line,
                            "message": (
                                f"`group(\"tests\")` in '{anc_gn_rel}' still references "
                                f"`\"{raw_lbl}\"`, which is empty after migrating "
                                f"`//{td}` to Bazel (`fx bazel2gn` emits `ffx_plugin` "
                                "without `with_unit_tests = true`)."
                            ),
                            "remediation": (
                                f"Replace `\"{raw_lbl}\"` with `\"{rel_td}:tests\"` in "
                                f"`group(\"tests\")` of '{anc_gn_rel}' so the standalone "
                                "generated unit test target runs in GN."
                            ),
                        })
            if refs_local(clean_grp, anc, f"{umb_name}_tests"):
                _check_umbrella_tests_stale_comment(
                    anc_gn_rel,
                    raw_grp,
                    body_start_line,
                    umb_name,
                    umbrella_plugin_findings_seen,
                )
                _check_umbrella_tests_migrated_section(
                    anc,
                    anc_gn_rel,
                    anc_raw,
                    clean_grp,
                    raw_grp,
                    body_start,
                    umb_name,
                    td,
                    valid_names,
                    umbrella_plugin_findings_seen,
                )
        if (
            not wired_in_anc
            and not gn_tests_group_is_referenced(td)
            and not any(direct_gn_test_callers(td, tn) for tn, _, _, _ in test_targets)
        ):
            u_key = ("unwired_plugin", anc_gn_rel, td)
            if u_key not in umbrella_plugin_findings_seen:
                umbrella_plugin_findings_seen.add(u_key)
                findings.append({
                    "source": "cq_reachability",
                    "category": "unwired_migrated_plugin_tests",
                    "severity": "error",
                    "file": anc_gn_rel,
                    "line": first_grp_line,
                    "message": (
                        f"Migrated `ffx_plugin` package `//{td}` defines unit tests in "
                        f"'{gn_rel}', but '{anc_gn_rel}' only references "
                        f"`:{umb_name}_tests`, which no longer aggregates `//{td}`'s "
                        "standalone unit tests once `with_unit_tests` moves out of "
                        "`ffx_plugin`."
                    ),
                    "remediation": (
                        f"Add `\"{rel_td}:tests\"` to `group(\"tests\")` in "
                        f"'{anc_gn_rel}' under a dedicated commented section for "
                        f"Bazel-migrated plugins (separated by a blank line from "
                        f"`\":{umb_name}_tests\"`), and update any comment claiming "
                        f"`:{umb_name}_tests` covers all `plugin_deps`. Pass the "
                        f"absolute `$PLANTER_WORKDIR/{anc_gn_rel}` path to `edit_file` "
                        f"(or `write_file` with `Overwrite=true`): passing a relative "
                        "path triggers a spurious `write_file denied` error even when "
                        "the checkout is writable; do not dispute this finding unless "
                        "the mount itself fails with `workspace_write_error`."
                    ),
                })

    check_base_gn_test_preservation()
    check_kept_pre_sentinel_host_tests()
    check_umbrella_ffx_plugin_tests_group()

    # Include any converted `fx_package(test_components = [...])` not already paired with an
    # unskipped `fx_test` in `test_targets` so its generated `fuchsia_test_package` below
    # `## BAZEL2GN SENTINEL` is still audited for `group("tests")` reachability.
    paired_gn_test_pkgs = {
        fx_test_gn_pkg_map.get(t_nm)
        for t_nm, r_nm, _, c_lns in test_targets
        if r_nm == "fx_test"
        and not any(has_skip_above(bazel_lines, ln) for ln in c_lns)
        and fx_test_gn_pkg_map.get(t_nm)
    }
    reachability_targets = list(test_targets) + [
        (pkg_nm, "fx_package", pkg_ln, [pkg_ln])
        for pkg_nm, pkg_ln in sorted(converted_fx_test_pkgs.items())
        if pkg_nm not in paired_gn_test_pkgs
    ]

    gn_pre_expanded_refs = None
    gn_full_expanded_refs = None
    for t_name, rule_name, lineno, check_linenos in reachability_targets:
        # Check if this test target (or test attribute) has `# @bazel2gn:skip` in BUILD.bazel
        # (so bazel2gn does not generate a GN copy; migration_sanity.sh validates the skip).
        no_gn_equivalents = {
            "driver_bind_bytecode_test",
            "emulator_go_test",
            "ffx_e2e_test",
            "fx_bootfs_test",
            "fx_test_component",
            "fx_test_component_with_expectations",
            "fx_unittest_component",
            "golden_test",
            "host_cc_test",
            "host_py_test",
            "host_shac_test",
            "host_test",
            "python_mobly_test",
            "wrap_host_rust_test",
        }
        is_skipped = any(has_skip_above(bazel_lines, ln) for ln in check_linenos)
        m_sent = SENTINEL_RE.search(gn_src)
        gn_t_name = (
            fx_test_gn_pkg_map.get(t_name) if rule_name == "fx_test" else t_name
        )
        if m_sent and not is_skipped and gn_t_name and rule_name not in no_gn_equivalents:
            gn_pre_no_suites = strip_bazel_test_suites(gn_code(gn_src[: m_sent.start()]))
            gn_post_code = gn_code(gn_src[m_sent.end() :])
            ref_in_gn_pre = bool(
                re.search(
                    r'"(?://' + re.escape(td) + r')?:' + re.escape(gn_t_name) + r'(?:\(|")',
                    gn_pre_no_suites,
                )
            )
            # Expand GN vars, foreach loops (including scope lists), and local template()
            # invocations so interpolated pre-sentinel refs are recognized without matching
            # uninvoked templates or unused variables.
            if not ref_in_gn_pre and "$" in gn_pre_no_suites:
                if gn_pre_expanded_refs is None:
                    gn_pre_expanded_refs = pcl.expand_gn_local_label_refs(
                        gn_pre_no_suites, pkg_dir=td, workdir=workdir
                    )
                ref_in_gn_pre = gn_t_name in gn_pre_expanded_refs
            needs_host_gn_ref = ran_on_host_in_base_gn(gn_t_name) and not bool(
                re.search(
                    r'":' + re.escape(gn_t_name) + r'\(\$host_toolchain\)"',
                    gn_pre_no_suites,
                )
            )
            ref_in_gn_post_pkg = (
                not needs_host_gn_ref
                and (
                    rule_name in ("rustc_test", "cc_test", "fx_cc_test_binary")
                    or rule_name.startswith("rustc_")
                )
                and bool(re.search(r'":' + re.escape(gn_t_name) + r'"', gn_post_code))
            )
            ref_in_ancestor_gn = False
            anc = os.path.dirname(td)
            while True:
                anc_rel = os.path.join(anc, "BUILD.gn") if anc else "BUILD.gn"
                anc_code = gn_dep_code(read_gn(anc_rel))
                if anc_code:
                    rel_from_anc = os.path.relpath(td, anc) if anc else td
                    label_re = (
                        r'"(?://'
                        + re.escape(td)
                        + r"|"
                        + re.escape(rel_from_anc)
                        + r"):"
                        + re.escape(gn_t_name)
                        + r'(?:\(|")'
                    )
                    if gn_t_name == os.path.basename(td):
                        # `gn format` shortens "dir/name:name" to "dir/name".
                        label_re += (
                            r'|"(?://'
                            + re.escape(td)
                            + r"|"
                            + re.escape(rel_from_anc)
                            + r')(?:\(|")'
                        )
                    if re.search(label_re, anc_code):
                        ref_in_ancestor_gn = True
                        break
                if not anc:
                    break
                anc = os.path.dirname(anc)
            # Exemption & guard: if a device test package existed in base BUILD.gn
            # alongside `group("tests")` but was unwired or commented out, do not
            # require wiring it into `group("tests")` (and flag if it was newly wired).
            if (
                was_unwired_gn_test_package_at_base(
                    base_gn_clean, parent_gn_src, gn_t_name
                )
                and not ref_in_ancestor_gn
                and not _is_referenced_by_cross_pkg_gn(td, gn_t_name)
            ):
                if ref_in_gn_pre:
                    findings.append({
                        "source": "cq_reachability",
                        "category": "unwired_base_test_package_enabled",
                        "severity": "error",
                        "file": gn_rel,
                        "line": 1,
                        "message": (
                            f"Test package ':{gn_t_name}' was unwired (or commented out) in "
                            f"base '{gn_rel}', but is now wired into `group(\"tests\")` "
                            "above `## BAZEL2GN SENTINEL`. Enabling previously disabled "
                            "or unwired device test packages during a build migration "
                            "breaks 1-to-1 test parity and can trigger unnecessary "
                            "`//build/bazel/target_tests` rebuilds."
                        ),
                        "remediation": (
                            f"Keep '\":{gn_t_name}\"' unwired (or commented out, preserving "
                            f"any `# TODO` comment from base '{gn_rel}') in "
                            "`group(\"tests\")` above `## BAZEL2GN SENTINEL`, and list "
                            f"`//{td}:{t_name}` in `exclude_tests` of the area "
                            "`bazel_test_suite()` if its `tests` patterns match it. `fx gen` "
                            "fails if a `tests` entry matches nothing after exclusions, so if "
                            f"an entry like `//{td}/...` only matches this test, remove that "
                            "entry instead."
                        ),
                    })
                continue
            if not (
                ref_in_gn_pre
                or ref_in_gn_post_pkg
                or ref_in_ancestor_gn
                or _is_referenced_by_cross_pkg_gn(td, gn_t_name)
                or (
                    rule_name in ("rustc_test", "cc_test", "fx_cc_test_binary", "go_test")
                    and was_unreferenced_gn_test_binary_at_base(gn_t_name)
                )
            ):
                src_desc = (
                    f'`fx_package(name = "{gn_t_name}")` + `{rule_name}`'
                    if gn_t_name != t_name
                    else f"`{rule_name}`"
                )
                msg_text = (
                    f"Generated GN test copy ':{gn_t_name}' (from {src_desc} in "
                    f"'{bazel_rel}') below `## BAZEL2GN SENTINEL` in '{gn_rel}' is "
                    "not wired into `group(\"tests\")` above the sentinel (or an "
                    "ancestor `BUILD.gn` `tests` group outside `bazel_test_suite`), "
                    "so the GN build of this test is dead code and never runs in CQ."
                )
                rem_text = (
                    f"Add '\":{gn_t_name}\"' (or '\":{gn_t_name}($host_toolchain)\"' "
                    "for a host test) to `group(\"tests\")` above `## BAZEL2GN "
                    f"SENTINEL` in '{gn_rel}'."
                )
                findings.append({
                    "source": "cq_reachability",
                    "category": "orphaned_test_target",
                    "severity": "error",
                    "file": gn_rel,
                    "line": 1,
                    "message": msg_text,
                    "remediation": rem_text,
                })
                continue
        if (m_sent and rule_name not in no_gn_equivalents) or rule_name in (
            DEVICE_TEST_RULES | HOST_TEST_RULES | {"fx_package"}
        ):
            continue
        ref_patterns = [
            f'":{t_name}"',
            f'"{t_name}"',
            f":{t_name}\"",
            f"{os.path.basename(td)}:{t_name}",
        ]
        referenced_in_gn = any(p in gn_src for p in ref_patterns)
        if not referenced_in_gn and "$" in gn_src:
            if gn_full_expanded_refs is None:
                gn_full_expanded_refs = pcl.expand_gn_local_label_refs(
                    strip_bazel_test_suites(gn_code(gn_src)),
                    pkg_dir=td,
                    workdir=workdir,
                )
            referenced_in_gn = t_name in gn_full_expanded_refs
        referenced_in_parent = any(p in parent_gn_src for p in ref_patterns) or (
            f'"{os.path.basename(td)}:tests"' in parent_gn_src
        )
        referenced_in_bazel = bazel_src.count(f'":{t_name}"') >= 1 or bazel_src.count(f'"{t_name}"') >= 2
        if not (
            referenced_in_gn
            or referenced_in_parent
            or referenced_in_bazel
            or _is_referenced_by_cross_pkg_gn(td, t_name)
            or wired_via_bazel_test_suite(td, t_name)
            or (
                rule_name in ("rustc_test", "cc_test", "fx_cc_test_binary", "go_test")
                and was_unreferenced_gn_test_binary_at_base(t_name)
            )
        ):
            findings.append({
                "source": "cq_reachability",
                "category": "orphaned_test_target",
                "severity": "error",
                "file": bazel_rel,
                "line": lineno,
                "message": (
                    f"Test target ':{t_name}' ({rule_name}) in '{bazel_rel}' is not referenced by "
                    "a test package, a host test wrapper, or GN, and no `bazel_test_suite()` "
                    "pattern selects it, so it would be silently dropped from CQ."
                ),
                "remediation": (
                    f"Package ':{t_name}' in an `fx_unittest_package`/`fx_test` (device) or wrap it "
                    "in a host test rule such as `wrap_host_rust_test` (host), then "
                    f"{test_selection_hint(td, test_kind=bazel_test_rule_info(td, t_name)[2])}."
                ),
            })

    # Bazel tests reach Fuchsia test runners only through the patterns of GN
    # `bazel_test_suite`s.
    exportable = []  # (name, kind, rule, lineno)

    # Collect local test binary target names wrapped by `wrap_host_rust_test` or
    # `host_test` in the same BUILD.bazel so the underlying `rustc_test`/`rust_test`
    # binary is not flagged as a separate unexported host test alongside its wrapper.
    def collect_host_wrapped_binaries(tree_node, pkg_dir):
        wrapped = set()
        for call_node in ast.walk(tree_node):
            if not isinstance(call_node, ast.Call):
                continue
            r_name = (
                call_node.func.id
                if isinstance(call_node.func, ast.Name)
                else (
                    call_node.func.attr
                    if isinstance(call_node.func, ast.Attribute)
                    else ""
                )
            )
            if r_name not in ("wrap_host_rust_test", "host_test"):
                continue
            for kw in call_node.keywords:
                if (
                    kw.arg in ("binary_name", "binary", "unstripped_binary")
                    and isinstance(kw.value, ast.Constant)
                    and isinstance(kw.value.value, str)
                ):
                    bn = local_name(kw.value.value, pkg_dir)
                    if bn:
                        wrapped.add(bn)
        return wrapped

    host_wrapped_bins = collect_host_wrapped_binaries(tree, td)

    # Check whether a Rust device test binary is packaged in BUILD.bazel or a GN-kept test pkg.
    def is_rust_device_test_packaged(device_bin, call_node):
        call_seg = ast.get_source_segment(bazel_src, call_node) or ""
        if "HOST_OS_CONSTRAINTS" in call_seg or "HOST_CONSTRAINTS" in call_seg:
            return True
        if device_bin in host_wrapped_bins and not re.search(
            r"\b(?:fuchsia_unittest_package|fuchsia_test_package|"
            r"fuchsia_test_component|fuchsia_unittest_component)\s*\(",
            base_gn_clean,
        ):
            return True
        bin_pat = (
            r'\bbinary\s*=\s*"(?://'
            + re.escape(td)
            + r')?:'
            + re.escape(device_bin)
            + r'"'
        )
        ut_pat = (
            r'\bunit_tests\s*=\s*\[[^\]]*"(?://'
            + re.escape(td)
            + r')?:'
            + re.escape(device_bin)
            + r'"'
        )
        if re.search(bin_pat, bazel_src) or re.search(ut_pat, bazel_src):
            return True
        comp_dep_pat = (
            r'\b(?:fx_component|fx_test_component)\s*\([^)]*"(?://'
            + re.escape(td)
            + r')?:'
            + re.escape(device_bin)
            + r'"'
        )
        if re.search(comp_dep_pat, bazel_src, re.S) and not re.search(
            r"\b(?:fuchsia_unittest_package|fuchsia_test_package)\s*\(",
            base_gn_clean,
        ):
            return True
        m_s = SENTINEL_RE.search(gn_src)
        gn_pre_clean = gn_code(gn_src[: m_s.start()]) if m_s else gn_code(gn_src)
        gn_pkg_pat = (
            r"\b(?:bootfs_test|fuchsia_unittest_package|fuchsia_test_package|"
            r"fuchsia_test_component|fuchsia_unittest_component|"
            r"fuchsia_component)\s*\("
        )
        gn_ref_pat = (
            r'"(?://' + re.escape(td) + r')?:' + re.escape(device_bin) + r'"'
        )
        return bool(
            re.search(gn_pkg_pat, gn_pre_clean)
            and re.search(gn_ref_pat, gn_pre_clean)
        )

    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        rule_name = node.func.id if isinstance(node.func, ast.Name) else (
            node.func.attr if isinstance(node.func, ast.Attribute) else ""
        )
        kws = {kw.arg: kw.value for kw in node.keywords if kw.arg}
        name_v = kws.get("name")
        if not (isinstance(name_v, ast.Constant) and isinstance(name_v.value, str)):
            continue
        t_name, lineno = name_v.value, getattr(node, "lineno", 1)
        manual = pcl.bazel_ast_has_tag(
            kws.get("tags"), "manual"
        ) and skips_patterns_when_manual(rule_name)
        if not manual:
            if rule_name in DEVICE_TEST_RULES:
                exportable.append((t_name, "target", rule_name, lineno))
            elif rule_name in HOST_TEST_RULES or (
                rule_name in ("rustc_test", "rust_test")
                and t_name not in host_wrapped_bins
                and "HOST_OS_CONSTRAINTS" in (ast.get_source_segment(bazel_src, node) or "")
            ):
                exportable.append((t_name, "host", rule_name, lineno))
            elif rule_name in RUST_TEST_OWNERS and "host" in unit_test_envs(kws):
                exportable.append((t_name + "_test", "host", f"{rule_name}(with_unit_tests)", lineno))
        if rule_name == "rustc_test" or (rule_name in RUST_TEST_OWNERS and "fuchsia" in unit_test_envs(kws)):
            device_bin = t_name if rule_name == "rustc_test" else t_name + "_test"
            packaged_in_bin = re.search(
                r'\bbinary\s*=\s*"(?://' + re.escape(td) + r')?:' + re.escape(device_bin) + r'"', bazel_src
            )
            packaged_in_unit_tests = re.search(
                r'\bunit_tests\s*=\s*\[[^\]]*"(?://' + re.escape(td) + r')?:' + re.escape(device_bin) + r'"', bazel_src
            )
            packaged_in_gn_pkg = is_packaged_by_kept_gn_test_package(
                gn_src, td, device_bin
            )
            if FX_TEST_AVAILABLE and not ext_suite_blocked and not (
                packaged_in_bin
                or packaged_in_unit_tests
                or packaged_in_gn_pkg
                or is_rust_device_test_packaged(device_bin, node)
            ):
                findings.append({
                    "source": "cq_reachability",
                    "category": "unpackaged_rust_device_test",
                    "severity": "error",
                    "file": bazel_rel,
                    "line": lineno,
                    "message": (
                        f"Rust device test binary ':{device_bin}' ({rule_name}) in '{bazel_rel}' is not packaged by any "
                        "`fx_packaged_binary` or `fx_unittest_package`, so no `fx_test` runs it and it is missing from tests.json."
                    ),
                    "remediation": (
                        f"Add `fx_unittest_package(name = ..., unit_tests = [\":{device_bin}\"])`. Only when "
                        "the test needs a custom `.cml` beyond the standard Rust test runner/syslog shards "
                        "(otherwise migration_sanity reports `unrolled_unittest_package`), unroll it into "
                        f"`fx_packaged_binary(testonly = True, binary = \":{device_bin}\", binary_name = ...)` "
                        "(GN's output name, e.g. `<crate>_lib_test`), a custom `meta/<component>.cml` with "
                        "`program.binary` = `bin/<binary_name>`, `fx_component_manifest`, `fx_test_component`, "
                        "`fx_package(test_components = ...)` and `fx_test`, exported by a GN `bazel_test_suite` "
                        "(see \"Migrating Tests\" in the coder instructions). If the tests only ran on host in GN, "
                        "use `host_rustc_test` instead."
                    ),
                })
    # The GN files at the change base, for telling what this change added. Prefer a
    # version without the bazel2gn sentinel, since HEAD may already hold the migrated
    # BUILD.gn from an earlier Planter iteration.
    td_base_gn_src = ""
    for ref in [effective_diff_base] if effective_diff_base != "HEAD" else (
        ["HEAD~1"] if head_is_task_commit else ["HEAD", "HEAD~1"]
    ):
        src = git_show(ref, gn_rel) if gn_rel else ""
        if src and not td_base_gn_src:
            td_base_gn_src = src
        if src and not SENTINEL_RE.search(src):
            td_base_gn_src = src
            break
    # Verify that deleting BUILD.gn does not leave live references in other GN files
    # (such as product_bundle_test_group() or downstream vendor test groups), which
    # causes `gn gen` in CQ to fail with `Can't load input file`.
    def check_deleted_gn_external_callers():
        if not gn_rel or os.path.isfile(gn_full) or not td_base_gn_src:
            return
        base_clean = gn_code(td_base_gn_src)
        base_targets = {
            m_bt.group(2)
            for m_bt in re.finditer(
                r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{', base_clean
            )
            if m_bt.group(1) != "template"
        }
        if not base_targets:
            return
        pkg_base = os.path.basename(td)
        pattern_args = ["-e", f"//{td}"]
        if pkg_base:
            pattern_args.extend(["-e", f"{pkg_base}:"])
        file_globs = ["BUILD.gn", "**/BUILD.gn", "*.gni", "**/*.gni"]
        cand_rels = set()
        for abs_p in rl.grep_checkout_files(workdir, pattern_args, file_globs):
            rel = os.path.relpath(abs_p, workdir).replace(os.sep, "/")
            if rel != gn_rel:
                cand_rels.add(rel)
        parent_dir = os.path.dirname(td)
        parent_gn_rel = (
            os.path.join(parent_dir, "BUILD.gn") if parent_dir else "BUILD.gn"
        )
        if parent_gn_rel != gn_rel and os.path.isfile(
            os.path.join(workdir, parent_gn_rel)
        ):
            cand_rels.add(parent_gn_rel)
        in_tree_hits = []
        vendor_targets = set()
        for rel in sorted(cand_rels):
            if rl.is_visibility_allowlist_file(rel):
                continue
            try:
                with open(
                    os.path.join(workdir, rel), encoding="utf-8", errors="replace"
                ) as fh:
                    raw_ext = fh.read()
            except OSError:
                continue
            ext_clean = rl.strip_non_dep_lists(gn_dep_code(gn_code(raw_ext)), True)
            ext_dir = os.path.dirname(rel).strip("/")
            rel_from_ext = None
            if not ext_dir:
                rel_from_ext = td
            elif td.startswith(ext_dir + "/"):
                rel_from_ext = td[len(ext_dir) + 1 :]
            prefixes = [f"//{td}"]
            if rel_from_ext:
                prefixes.extend([rel_from_ext, f"./{rel_from_ext}"])
            prefix_pat = "|".join(re.escape(p) for p in prefixes)
            lbl_re = re.compile(
                r'"(?:' + prefix_pat + r')(?::([A-Za-z0-9_.+/-]+))?(?:\([^"]*\))?"'
            )
            for m_lbl in lbl_re.finditer(ext_clean):
                sub_t = m_lbl.group(1)
                if not sub_t and (not pkg_base or pkg_base not in base_targets):
                    continue
                t_ref = sub_t or pkg_base
                if t_ref not in base_targets:
                    continue
                if rl.is_any_vendor_pkg(rel):
                    vendor_targets.add(t_ref)
                else:
                    ln_no = ext_clean.count("\n", 0, m_lbl.start()) + 1
                    in_tree_hits.append((rel, t_ref, ln_no))
        if not in_tree_hits and not vendor_targets:
            return
        referenced_targets = sorted({t for _, t, _ in in_tree_hits} | vendor_targets)
        bazel_test_names = set(extract_runnable_bazel_test_names(bazel_src))
        bazel_test_names.update(tn for tn, _, _, _ in test_targets)
        all_are_tests = all(
            t in bazel_test_names
            or bool(
                re.search(
                    r'\b[A-Za-z0-9_]*test[A-Za-z0-9_]*\(\s*"'
                    + re.escape(t)
                    + r'"\s*\)\s*\{',
                    base_clean,
                )
            )
            for t in referenced_targets
        )
        t_list = ", ".join(f"`//{td}:{t}`" for t in referenced_targets[:4])
        unique_in_tree = list(dict.fromkeys(r for r, _, _ in in_tree_hits))
        if vendor_targets and not in_tree_hits:
            caller_desc = "downstream vendor GN target(s)"
            report_file = bazel_rel
            report_line = 1
        elif vendor_targets:
            caller_desc = (
                ", ".join(f"'{r}'" for r in unique_in_tree[:3])
                + " and downstream vendor GN target(s)"
            )
            report_file = in_tree_hits[0][0]
            report_line = in_tree_hits[0][2]
        else:
            caller_desc = ", ".join(f"'{r}'" for r in unique_in_tree[:4])
            report_file = in_tree_hits[0][0]
            report_line = in_tree_hits[0][2]
        if all_are_tests:
            sample_t = referenced_targets[0]
            is_sample_e2e = bazel_test_rule_info(td, sample_t)[2] == "e2e"
            kinds_snippet = ' test_kinds = [ "e2e" ]' if is_sample_e2e else ""
            rem_text = (
                f"Restore '{gn_rel}' with `import(\"//build/bazel/bazel_test_suite.gni\")` "
                f"and a forwarding `bazel_test_suite(\"{sample_t}\") "
                f"{{ tests = [ \"//{td}:{sample_t}\" ]{kinds_snippet} }}` for any target still "
                "referenced by external/vendor GN test groups (or update in-tree callers "
                "to use the area `bazel_test_suite()` when no vendor callers remain)."
            )
        else:
            rem_text = (
                f"Update the in-tree GN caller(s) ({caller_desc}) to stop referencing "
                f"'{gn_rel}', or restore '{gn_rel}' via `fx bazel2gn -d {td}` (Case 2 "
                "dual-build) if external or vendor GN callers still depend on it."
            )
        findings.append({
            "source": "cq_reachability",
            "category": "deleted_gn_build_file_with_callers",
            "severity": "error",
            "file": report_file,
            "line": report_line,
            "message": (
                f"'{gn_rel}' was deleted, but {caller_desc} still reference(s) "
                f"{t_list}, causing `gn gen` in CQ to fail with `Can't load input file`."
            ),
            "remediation": rem_text,
        })

    check_deleted_gn_external_callers()

    if gn_rel:
        base_gn_suites = set(SUITE_RE.findall(gn_code(td_base_gn_src)))
        new_groups = {g.name: g for g in pcl.parse_bazel_test_pattern_groups(gn_src, gn_rel)}
        for m_suite in SUITE_RE.finditer(gn_code(gn_src)):
            s_name = m_suite.group(1)
            if s_name in base_gn_suites:
                continue
            suite_group = new_groups.get(s_name)
            entries = suite_group.tests if suite_group is not None else []
            # An area root with child packages may hold the area suite; only a suite
            # that selects nothing but this one package is per-package.
            if not entries or not all(selects_only_own_package(e, td) for e in entries):
                continue
            # Preserve per-package forwarding suites that replace a pre-existing GN
            # test target still referenced by downstream sub-repositories, non-ancestor
            # test bundles, or custom non-root GN test groups.
            if _has_external_forwarding_suite_caller(
                td, s_name, gn_src, td_base_gn_src
            ):
                continue
            suite_kind = (
                suite_group.test_kinds[0]
                if suite_group is not None and len(suite_group.test_kinds) == 1
                else None
            )
            # A wired nested `test_kinds = [ "e2e" ]` or `[ "bootfs" ]` suite is
            # expected when no ancestor suite of that kind exists for `td` (default
            # area suites exclude E2E tests and bringup excludes bootfs via test_kinds).
            if suite_group is not None and suite_kind in ("e2e", "bootfs"):
                anc_kind_suite = pcl.nearest_bazel_test_suite_for_package(
                    [
                        g
                        for g in pcl.find_bazel_test_pattern_groups(workdir)
                        if g.gn_file != gn_rel
                    ],
                    td,
                    test_kind=suite_kind,
                )
                if anc_kind_suite is None and pattern_group_is_wired(suite_group):
                    continue
            findings.append({
                "source": "cq_reachability",
                "category": "per_package_bazel_test_suite",
                "severity": "warning",
                "file": gn_rel,
                "line": gn_src.count("\n", 0, m_suite.start()) + 1,
                "message": (
                    f"This change adds `bazel_test_suite(\"{s_name}\")` to '{gn_rel}', and "
                    f"it only selects tests in `//{td}`. Tests are selected by the area's "
                    "`bazel_test_suite()` patterns, so migrated packages don't define their own."
                ),
                "remediation": (
                    f"Remove `bazel_test_suite(\"{s_name}\")` (and its `group(\"tests\")` "
                    f"entry and unused import) from '{gn_rel}'. For the tests, "
                    f"{test_selection_hint(td, ignore_gn_file=gn_rel, test_kind=suite_kind)}. "
                    "A nested suite is fine when its tests mustn't run with the area suite "
                    "(e.g. a config-gated, E2E `test_kinds = [ \"e2e\" ]`, or BootFS "
                    "`test_kinds = [ \"bootfs\" ]` suite with no ancestor suite of that kind) "
                    "or when it preserves a pre-existing GN test target for external test "
                    "bundles that don't include the area suite."
                ),
            })
    if not exportable or not FX_TEST_AVAILABLE:
        continue

    gn_pre = gn_src[: SENTINEL_RE.search(gn_src).start()] if SENTINEL_RE.search(gn_src) else gn_src
    # Tests that the loop below asks to keep out of tests.json, so `_unexport_step`
    # can tell when a narrow `//td/...` entry would end up matching nothing.
    unexporting = set()
    for t_name, kind, rule_name, _ in exportable:
        if ext_blockers_by_kind.get(kind) and SENTINEL_RE.search(gn_src):
            unexporting.add(t_name)
            continue
        gn_pkg_name = fx_test_gn_pkg_map.get(t_name) if rule_name == "fx_test" else None
        cand = list(dict.fromkeys(filter(None, [t_name, gn_pkg_name])))
        if not any(direct_gn_test_callers(td, nm) for nm in cand) and any(
            was_unwired_gn_test_package_at_base(td_base_gn_src, parent_gn_src, nm)
            for nm in cand
        ):
            unexporting.add(t_name)
    exportable_names = {e[0] for e in exportable}
    for t_name, kind, rule_name, lineno in exportable:
        # Pattern discovery only finds `fx_test`, `fx_bootfs_test`, and `host_test`
        # rules, so a raw host `rustc_test` needs a wrapper even when a pattern
        # covers its package.
        t_rule, _, t_kind = bazel_test_rule_info(td, t_name)
        if t_kind is None and rule_name.endswith("(with_unit_tests)"):
            t_kind = "host"
        discoverable = is_pattern_discoverable_rule(t_rule)
        selecting, excluding = test_pattern_selection(td, t_name, test_kind=t_kind)
        exported = bool(selecting)
        label = f"//{td}:{t_name}"

        def _unexport_step(g):
            # `fx gen` fails if a `tests` entry matches nothing after exclusions, so
            # drop entries that only select tests being kept out instead of excluding.
            narrow = [
                p
                for p in g.tests
                if p == label
                or (
                    p.endswith("/...")
                    and selects_only_own_package(p, td)
                    and exportable_names <= unexporting
                )
            ]
            still_selected = any(
                pcl.bazel_test_pattern_matches(p, label)
                for p in g.tests
                if p not in narrow
            )
            steps = []
            if narrow:
                steps.append(
                    "remove "
                    + ", ".join(f"`{p}`" for p in narrow)
                    + f" from `tests` of `bazel_test_suite(\"{g.name}\")` in '{g.gn_file}' "
                    "(deleting the suite and the GN deps on it if `tests` becomes empty)"
                )
            if not narrow or still_selected:
                steps.append(
                    f"list `{label}` in `exclude_tests` of `bazel_test_suite(\"{g.name}\")` "
                    f"in '{g.gn_file}'"
                )
            return "; ".join(steps)

        unexport_steps = [_unexport_step(g) for g in selecting]
        unexport_text = "; ".join(unexport_steps)
        unexport_text = unexport_text[:1].upper() + unexport_text[1:]
        kind_ext_blockers = ext_blockers_by_kind.get(kind, [])
        fuchsia_incompat_blockers = [b for b in kind_ext_blockers if b.startswith("@")]
        if fuchsia_incompat_blockers and not SENTINEL_RE.search(gn_src) and not exported:
            # Not dual-built: migration_sanity unbuildable_external_dep_device_test asks to keep
            # the package dual-built with this test unexported, so do not demand an export.
            findings.append({
                "source": "cq_reachability",
                "category": "external_repo_blocked_bazel_test_export",
                "severity": "INFO",
                "file": bazel_rel,
                "line": lineno,
                "message": (
                    f"Bazel test ':{t_name}' ({rule_name}) in '{bazel_rel}' doesn't need to be "
                    "in tests.json because the package depends on "
                    + ", ".join(f"`{b}`" for b in fuchsia_incompat_blockers)
                    + ", which cannot build for `@platforms//os:fuchsia`. "
                    + pcl.external_repo_blocked_test_remediation(
                        td, f"`:{t_name}`", fuchsia_incompat_blockers
                    )
                ),
            })
            continue
        if kind_ext_blockers and SENTINEL_RE.search(gn_src):
            if any(pattern_group_is_wired(g) for g in selecting):
                findings.append({
                    "source": "cq_reachability",
                    "category": "external_repo_incompatible_bazel_test_export",
                    "severity": "error",
                    "file": bazel_rel,
                    "line": lineno,
                    "message": (
                        f"Dual-built Bazel test ':{t_name}' ({rule_name}) in '{bazel_rel}' "
                        "is in tests.json, which makes `fx build` on CQ fail in an upstream "
                        "external repository under `third_party/` whose `BUILD.bazel` lacks "
                        "`includes` / Fuchsia SDK dependencies, while the generated GN test "
                        f"copy below `## BAZEL2GN SENTINEL` in '{gn_rel}' already runs in CQ."
                    ),
                    "remediation": (
                        unexport_text
                        + ". "
                        + pcl.external_repo_blocked_test_remediation(
                            td, f"`:{t_name}`", kind_ext_blockers
                        )
                    ),
                })
            else:
                findings.append({
                    "source": "cq_reachability",
                    "category": "external_repo_blocked_bazel_test_export",
                    "severity": "INFO",
                    "file": bazel_rel,
                    "line": lineno,
                    "message": (
                        f"Bazel test ':{t_name}' ({rule_name}) in '{bazel_rel}' is intentionally "
                        "not in tests.json because an upstream external repository dependency "
                        "under `third_party/` lacks Fuchsia `BUILD.bazel` support; the "
                        f"generated GN test below `## BAZEL2GN SENTINEL` in '{gn_rel}' "
                        "continues to run in CQ."
                    ),
                })
            continue
        gn_pkg_name = (
            fx_test_gn_pkg_map.get(t_name) if rule_name == "fx_test" else None
        )
        gn_cand_names = list(dict.fromkeys(filter(None, [t_name, gn_pkg_name])))
        gn_test_callers = sorted(
            {c for nm in gn_cand_names for c in direct_gn_test_callers(td, nm)}
        )

        # Exemption & guard: if a device test package existed in base BUILD.gn
        # alongside `group("tests")` but was unwired or commented out, keep it out of
        # tests.json.
        if not gn_test_callers and any(
            was_unwired_gn_test_package_at_base(
                td_base_gn_src, parent_gn_src, nm
            )
            for nm in gn_cand_names
        ):
            if any(pattern_group_is_wired(g) for g in selecting):
                findings.append({
                    "source": "cq_reachability",
                    "category": "unwired_base_test_package_enabled",
                    "severity": "error",
                    "file": bazel_rel,
                    "line": lineno,
                    "message": (
                        f"Test package ':{t_name}' was unwired (or commented out) in "
                        f"base '{gn_rel}', but a `bazel_test_suite()` now puts it in "
                        "tests.json. Enabling previously disabled or unwired device "
                        "test packages during a build migration breaks 1-to-1 test parity "
                        "and can trigger unnecessary `//build/bazel/target_tests` rebuilds."
                    ),
                    "remediation": (
                        unexport_text
                        + f", and keep '\":{t_name}\"' unwired (or commented out) in "
                        f"`group(\"tests\")` in '{gn_rel}'."
                    ),
                })
            continue
        if not exported:
            if excluding:
                # An `exclude_tests` entry keeps this test out on purpose.
                continue
            if not discoverable:
                stem = t_name[:-5] if t_name.endswith("_test") else t_name
                msg_text = (
                    f"Bazel test ':{t_name}' ({rule_name}) in '{bazel_rel}' is a raw "
                    f"`{rule_name}`, which `bazel_test_suite()` patterns don't find (they "
                    "only match `fx_test`, `fx_bootfs_test`, and `host_test` rules), so it "
                    "is missing from tests.json and neither `fx test` nor infra runs it."
                )
                rem_text = (
                    f"Wrap `:{t_name}` with `wrap_host_rust_test(name = \"{stem}_host_test\", "
                    f"binary_name = \"{t_name}\")` (or use `host_rustc_test` when `BUILD.gn` "
                    "has no unguarded `assert(is_host)` unit test), and "
                    f"{test_selection_hint(td, test_kind='host')}."
                )
            else:
                if t_kind == "e2e":
                    msg_text = (
                        f"Bazel E2E test ':{t_name}' ({rule_name}) in '{bazel_rel}' isn't "
                        "matched by any GN `bazel_test_suite()` whose `test_kinds` includes "
                        "`\"e2e\"` (default `test_kinds` omits `\"e2e\"`), so it is missing "
                        "from tests.json and neither `fx test` nor infra runs it."
                    )
                elif t_kind == "bootfs":
                    msg_text = (
                        f"Bazel BootFS test ':{t_name}' ({rule_name}) in '{bazel_rel}' isn't "
                        "matched by any GN `bazel_test_suite()` whose `tests` and `test_kinds` "
                        "include `\"bootfs\"`, so it is missing from tests.json."
                    )
                else:
                    msg_text = (
                        f"Bazel test ':{t_name}' ({rule_name}) in '{bazel_rel}' isn't matched by "
                        "the `tests` patterns of any GN `bazel_test_suite()`, so it is missing "
                        "from tests.json: "
                        "neither `fx test` nor infra runs it, and defining it (or running it with "
                        "`fx bazel test`) does not change that."
                    )
                rem_text = test_selection_hint(td, test_kind=t_kind)
                rem_text = rem_text[:1].upper() + rem_text[1:] + "."
            findings.append({
                "source": "cq_reachability",
                "category": "unexported_bazel_test",
                "severity": "error",
                "file": bazel_rel,
                "line": lineno,
                "message": msg_text,
                "remediation": rem_text,
            })
            continue
        if any(pattern_group_is_wired(g) for g in selecting):
            continue
        s_rel, s_name, s_line = selecting[0].gn_file, selecting[0].name, selecting[0].line
        if (s_rel, s_name) in unwired_reported:
            continue
        unwired_reported.add((s_rel, s_name))
        s_dir = os.path.dirname(s_rel)
        findings.append({
            "source": "cq_reachability",
            "category": "unwired_bazel_test_suite",
            "severity": "error",
            "file": s_rel,
            "line": s_line,
            "message": (
                f"Bazel test ':{t_name}' ({rule_name}) is only selected by "
                f"`bazel_test_suite(\"{s_name}\")` in '{s_rel}', which matches it with its "
                "`tests` patterns, but no reachable `group(\"tests\")` in the GN build graph "
                "references that suite, "
                "so it is not reachable from the test roots and stays out of tests.json."
            ),
            "remediation": (
                f"Add `\":{s_name}\"` to `group(\"tests\")` in '{s_rel}' (or reference "
                f"`//{s_dir}:{s_name}` from the parent directory's `tests` group)."
            ),
        })

    # Flag an unreachable hand-written group("tests") above BAZEL2GN SENTINEL when an ancestor
    # BUILD.gn depends directly on the package's generated test target(s) instead of //<td >:tests.
    m_tests_grp = re.search(r'\bgroup\(\s*"tests"\s*\)\s*\{', gn_code(gn_pre))
    if (
        m_tests_grp
        and SENTINEL_RE.search(gn_src)
        and not SUITE_RE.search(gn_code(gn_pre))
        and not gn_tests_group_is_referenced(td)
        and any(direct_gn_test_callers(td, tn) for tn, _, _, _ in test_targets)
    ):
        grp_line = gn_pre.count("\n", 0, m_tests_grp.start()) + 1
        direct_callers = sorted(
            {c for tn, _, _, _ in test_targets for c in direct_gn_test_callers(td, tn)}
        )
        caller_desc = ", ".join(f"'{c}/BUILD.gn'" for c in direct_callers)
        findings.append({
            "source": "cq_reachability",
            "category": "unreachable_local_gn_tests_group",
            "severity": "error",
            "file": gn_rel,
            "line": grp_line,
            "message": (
                f"`group(\"tests\")` above `## BAZEL2GN SENTINEL` in '{gn_rel}' is unreachable in "
                f"the GN build graph because nothing depends on `//{td}:tests` ({caller_desc} "
                "depends directly on the generated test target below the sentinel)."
            ),
            "remediation": (
                f"Remove the unreachable `group(\"tests\")` target above `## BAZEL2GN SENTINEL` "
                f"in '{gn_rel}'."
            ),
        })

    # Check ancestor migrated-test exclusion lists (e.g. `<all_var> - <migrated_var>` in an
    # ancestor BUILD.gn or its imported .gni files feeding `foreach(..., ...) { deps += [ "...:tests" ] }`)
    # and flag leftover empty `group("tests")` stubs or `:tests` deps in `group("<name>")` when all
    # package tests are migrated to Bazel and skipped in bazel2gn.
    def check_ancestor_migrated_tests_list():
        if not SENTINEL_RE.search(gn_src) or not test_targets:
            return
        gn_post_clean = gn_code(gn_src[SENTINEL_RE.search(gn_src).end() :])
        if re.search(
            r"\b(?:rustc_test|go_test|test|fuchsia_unittest_package|fuchsia_test_package)\s*\("
            r"|\bwith_unit_tests\s*=\s*true\b",
            gn_post_clean,
        ):
            return
        gn_pre_clean = gn_code(gn_pre)
        if SUITE_RE.search(gn_pre_clean):
            return
        anc = os.path.dirname(td)
        while anc:
            anc_gn_rel = os.path.join(anc, "BUILD.gn")
            anc_code = read_gn(anc_gn_rel)
            if anc_code and re.search(r'\bforeach\s*\([^)]*\)\s*\{[^}]*:tests"', anc_code, re.S):
                gni_rels = [anc_gn_rel]
                for im in re.finditer(r'\bimport\(\s*"([^"]+\.gni)"\s*\)', anc_code):
                    imp = im.group(1)
                    if not imp.startswith("//"):
                        cand_gni = os.path.normpath(os.path.join(anc, imp))
                        if os.path.isfile(os.path.join(workdir, cand_gni)):
                            gni_rels.append(cand_gni)
                combined = "\n".join(read_gn(r) for r in gni_rels)
                sub_m = re.search(r"\b([A-Za-z_]\w*)\s*-\s*([A-Za-z_]\w*)\b", combined)
                if sub_m:
                    all_var, mig_var = sub_m.group(1), sub_m.group(2)
                    rel_td = os.path.relpath(td, anc)
                    for def_rel in gni_rels:
                        def_code = read_gn(def_rel)
                        all_m = re.search(
                            r"\b" + re.escape(all_var) + r"\s*=\s*\[", def_code
                        )
                        mig_m = re.search(
                            r"\b" + re.escape(mig_var) + r"\s*=\s*\[", def_code
                        )
                        if not (all_m and mig_m):
                            continue
                        all_items = re.findall(
                            r'"([^"]+)"',
                            def_code[all_m.end() : closing_bracket(def_code, all_m.end() - 1)],
                        )
                        mig_items = re.findall(
                            r'"([^"]+)"',
                            def_code[mig_m.end() : closing_bracket(def_code, mig_m.end() - 1)],
                        )
                        entry_key = (
                            rel_td
                            if rel_td in all_items
                            else (f"//{td}" if f"//{td}" in all_items else None)
                        )
                        if not entry_key:
                            continue
                        if entry_key not in mig_items:
                            mig_ln = def_code.count("\n", 0, mig_m.start()) + 1
                            findings.append({
                                "source": "cq_reachability",
                                "category": "unregistered_migrated_test_library",
                                "severity": "error",
                                "file": def_rel,
                                "line": mig_ln,
                                "message": (
                                    f"Tests for `//{td}` are migrated to Bazel and skipped in "
                                    f"`bazel2gn`, but `\"{entry_key}\"` is not listed in "
                                    f"`{mig_var}` in '{def_rel}'."
                                ),
                                "remediation": (
                                    f"Add `\"{entry_key}\"` (in sorted order) to `{mig_var}` "
                                    f"in '{def_rel}', remove the empty `group(\"tests\")` stub "
                                    f"from '{gn_rel}', and drop `\":tests\"` from "
                                    f"`group(\"{os.path.basename(td)}\")` in '{gn_rel}'."
                                ),
                            })
                        if m_tests_grp:
                            grp_ln = gn_pre.count("\n", 0, m_tests_grp.start()) + 1
                            findings.append({
                                "source": "cq_reachability",
                                "category": "empty_gn_tests_group_stub",
                                "severity": "error",
                                "file": gn_rel,
                                "line": grp_ln,
                                "message": (
                                    f"`group(\"tests\")` in '{gn_rel}' is an obsolete stub now "
                                    f"that `//{td}`'s tests are migrated to Bazel and excluded "
                                    f"via `{mig_var}` in '{def_rel}'."
                                ),
                                "remediation": (
                                    f"Ensure `\"{entry_key}\"` is in `{mig_var}` in '{def_rel}', "
                                    f"remove `group(\"tests\")` from '{gn_rel}', and drop "
                                    f"`\":tests\"` from `group(\"{os.path.basename(td)}\")` in "
                                    f"'{gn_rel}'."
                                ),
                            })
                        pkg_grp_body = gn_block(gn_pre_clean, "group", os.path.basename(td))
                        if pkg_grp_body and re.search(r'":tests"', pkg_grp_body):
                            findings.append({
                                "source": "cq_reachability",
                                "category": "dangling_local_tests_group_dep",
                                "severity": "error",
                                "file": gn_rel,
                                "line": 1,
                                "message": (
                                    f"`group(\"{os.path.basename(td)}\")` in '{gn_rel}' still "
                                    f"lists `\":tests\"` in `deps` even though `//{td}`'s tests "
                                    "are migrated to Bazel and skipped in `bazel2gn`."
                                ),
                                "remediation": (
                                    f"Remove `\":tests\"` from `group(\"{os.path.basename(td)}\")` "
                                    f"in '{gn_rel}'."
                                ),
                            })
                        return
            next_anc = os.path.dirname(anc)
            if next_anc == anc:
                break
            anc = next_anc

    check_ancestor_migrated_tests_list()

check_new_test_suites()
print(json.dumps(findings, indent=2))
PYEOF
