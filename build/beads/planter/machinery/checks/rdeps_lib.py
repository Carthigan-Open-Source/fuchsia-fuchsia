#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared reverse-dependency discovery and Bazel visibility recommendation library.

Used by both `machinery/checks/visibility_audit.sh` and `machinery/tools/find_rdeps.sh`
so coder guidance and gate enforcement use identical rdep and visibility logic.
"""

import ast
import hashlib
import os
import re
import shutil
import subprocess
import tempfile
import time

import planter_check_lib as pcl

normalize_target_dir = pcl.normalize_target_dir
normalize_target_pkg = pcl.normalize_target_dir
has_bazel2gn_skip_comment = pcl.has_bazel2gn_skip_comment

VG_ROOT = "vendor/" + "google"
VG_SUBPKGS = "//" + VG_ROOT + ":__subpackages__"
VENDOR_ROOT = VG_ROOT.split("/")[0]
VENDOR_SUBPKGS = f"//{VENDOR_ROOT}:__subpackages__"


# Check whether a package path belongs to the primary internal vendor tree.
def is_vg_pkg(p):
    p = (p or "").strip("/")
    return p == VG_ROOT or p.startswith(VG_ROOT + "/")


# Check whether a package path belongs to another vendor sub-repository outside VG_ROOT.
def is_other_vendor_pkg(p):
    p = (p or "").strip("/")
    return (
        p == VENDOR_ROOT or p.startswith(VENDOR_ROOT + "/")
    ) and not is_vg_pkg(p)


# Check whether a package path belongs to any repository under VENDOR_ROOT.
def is_any_vendor_pkg(p):
    p = (p or "").strip("/")
    return p == VENDOR_ROOT or p.startswith(VENDOR_ROOT + "/")


EXCLUDED_GLOBAL_VIS_PREFIXES = tuple(
    f"{d.strip('/')}/" for d in sorted(pcl.EXCLUDED_GLOBAL_DIRS)
)

BANNED_TOP_LEVEL_SUBPKGS = {"src", "sdk", "build", "zircon", "third_party"}
BANNED_UMBRELLA_SUBPKGS = {
    "src/lib",
    "sdk/lib",
    "src/testing",
    "src/tests",
    "third_party/rust_crates",
}
BANNED_UMBRELLA_AREAS = BANNED_UMBRELLA_SUBPKGS

TEST_OR_BENCH_CALLER_SEGMENTS = {
    "test",
    "tests",
    "testing",
    "bench",
    "benchmarks",
    "test_runners",
    "stress",
    "e2e",
}
TEST_OR_BENCH_CALLER_SUFFIXES = (
    "_test",
    "_tests",
    "_bench",
    "_benchmarks",
    "_stress",
)

CONVERTIBLE_GN_TEMPLATES = {
    "fostr_fidl",
    "static_library",
    "source_set",
    "shared_library",
    "executable",
    "library_headers",
    "rustc_library",
    "rustc_library_with_features",
    "rustc_binary",
    "rustc_macro",
    "rustc_dylib",
    "rustc_test",
    "go_library",
    "go_binary",
    "go_test",
    "python_library",
    "python_binary",
    "fidl",
    "sdk_source_set",
    "sdk_static_library",
    "sdk_shared_library",
    "zx_library",
    "fuchsia_package",
    "fuchsia_package_with_single_component",
    "fuchsia_component",
    "fuchsia_component_manifest",
    "fuchsia_structured_config_rust_lib",
    "fuchsia_structured_config_cpp_elf_lib",
    "fuchsia_structured_config_values",
    "resource",
    "resource_tree",
    "resource_group",
    "config",
    "bind_library",
    "driver_bind_rules",
    "fuchsia_cc_driver",
    "fuchsia_rust_driver",
    "fuchsia_driver_component",
    "fuchsia_driver_dml",
    "fuchsia_driver_dml_cpp_parser",
    "fuchsia_driver_dml_rust_parser",
    "devicetree_visitor",
    "dtb",
    "cml_shard",
    "expect_includes",
}

SHARD_RULES = frozenset({"cml_shard", "expect_includes"})

GN_PACKAGE_TEMPLATES = {
    "fuchsia_package",
    "fuchsia_package_with_single_component",
    "fuchsia_driver_package",
}
BAZEL_GN_SYNCED_TEST_RULES = {
    "fuzzer_package",
    "rustc_test",
    "host_rustc_test",
    "go_test",
    "host_go_test",
}

# Discoverable Bazel test rules/macros that shac's `bazel_no_test_visibility`
# requires to stay private (`fx gen` selects them via `bazel_test_suite()`
# patterns; setting non-private `visibility` fails `fx lint`). `fx_bootfs_test`
# is excluded because it may grant `//src/bringup/tests:__pkg__`.
PRIVATE_ONLY_TEST_RULES = frozenset(
    {
        "driver_bind_bytecode_test",
        "fuzzer_package",
        "fx_test",
        "fx_test_package",
        "fx_unittest_package",
        "golden_test",
        "host_cc_test",
        "host_go_test",
        "host_py_test",
        "host_rustc_test",
        "host_shac_test",
        "host_test",
        "wrap_host_rust_test",
    }
)


def is_private_only_test_rule(func_name):
    """Returns True for discoverable test rules forbidden from setting non-private visibility."""
    fn = func_name or ""
    return fn in PRIVATE_ONLY_TEST_RULES or fn.startswith("wrap_host_")


BAZEL_NON_GN_SYNCED_RULES = {
    "cc_test",
    "cml_shard",
    "driver_bind_bytecode_test",
    "fx_bootfs_test",
    "fx_cc_test_binary",
    "fx_packaged_binary",
    "fx_test_component",
    "fx_unittest_component",
    "fx_test",
    "fx_unittest_package",
    "test_suite",
    "rustc_test",
    "host_cc_test",
    "host_rustc_test",
    "host_go_test",
    "host_py_test",
    "host_shac_test",
    "host_test",
    "host_test_data_files",
    "host_test_data_map",
    "cc_binary_host_tool",
    "go_binary_host_tool",
    "py_binary_host_tool",
    "py_zipapp_binary",
    "rustc_binary_host_tool",
    "idk_cc_binary_host_tool",
    "idk_go_binary_host_tool",
    "idk_rustc_binary_host_tool",
    # `ffx_tool` and `idk_ffx_tool` are Bazel-only (noGNEquivalent in bazel2gn) and
    # reach GN via handwritten `bazel_ffx_tool()` wrappers; their `_idk` atoms get
    # SDK visibility automatically via `get_atom_visibility()`.
    "ffx_tool",
    "idk_ffx_tool",
    "wrap_host_rust_test",
    "go_test",
    "golden_test",
}

GN_IMPORT_RE = re.compile(r'\bimport\(\s*"([^"]+\.gni)"\s*\)')
GN_TARGET_PARAM_VARS = {
    "args",
    "assert_no_deps",
    "cflags",
    "cflags_c",
    "cflags_cc",
    "configs",
    "data",
    "data_deps",
    "defines",
    "deps",
    "host_tests",
    "include_dirs",
    "inputs",
    "ldflags",
    "libs",
    "outputs",
    "packages",
    "public",
    "public_configs",
    "public_deps",
    "rustenv",
    "rustflags",
    "sources",
    "target_tests",
    "test_deps",
    "visibility",
}

# Keep origin/main fetch cache short so end-of-turn run_checks sees recent upstream commits.
FETCH_TTL_SECS = 15

# Match visibility and allowlist assignments (e.g. `visibility`, `*_visibility`,
# `visibility_*`, `*_VISIBILITY`, `*_allowlist(s)`, `*_ALLOWLIST(S)`).
_VIS_OR_ALLOWLIST_VAR_PAT = (
    r"(?:[A-Za-z0-9_]*_)?(?:visibility|VISIBILITY)(?:_[A-Za-z0-9_]+)?"
    r"|(?:[A-Za-z0-9_]*_)?(?:allowlists?|ALLOWLISTS?)"
)
_NON_DEP_LIST_RE = re.compile(
    r"\b(?:"
    + _VIS_OR_ALLOWLIST_VAR_PAT
    + r"|packages|assert_no_deps|_?excluded_[A-Za-z0-9_]*)\s*\+?=\s*\[[^\]]*\]",
    re.DOTALL,
)
_GN_NON_DEP_VAR_RE = re.compile(
    r"\b(?:"
    + _VIS_OR_ALLOWLIST_VAR_PAT
    + r"|packages|assert_no_deps|_?excluded_[A-Za-z0-9_]*)\s*\+?=\s*[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*"
)
# Starlark `.bzl` load-visibility calls (`visibility([...])`), which list
# packages allowed to load the `.bzl` file rather than dependency edges.
_BZL_VISIBILITY_CALL_OPEN_RE = re.compile(r"(?m)^[ \t]*visibility\s*\(")


# Return True when `rel_path` is a dedicated visibility or allowlist `.gni`/`.bzl` file.
def is_visibility_allowlist_file(rel_path):
    base = os.path.basename(rel_path or "")
    return base in (
        "visibility.gni",
        "visibility.bzl",
        "allowlist.gni",
        "allowlist.bzl",
        "allowlists.gni",
        "allowlists.bzl",
    ) or base.endswith(
        (
            "_visibility.gni",
            "_visibility.bzl",
            "_allowlist.gni",
            "_allowlist.bzl",
            "_allowlists.gni",
            "_allowlists.bzl",
        )
    )


_GN_MEMBERSHIP_CHECK_RE = re.compile(
    r"\b([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)\s*"
    r"(?:\+\s*\[[^\]]+\]\s*-\s*\[[^\]]+\]\s*[!=]=\s*\1\b"
    r"|[!=]=\s*\1\s*\+\s*\[[^\]]+\]\s*-\s*\[[^\]]+\])",
    re.DOTALL,
)
_EXCLUDED_DEP_LIST_RE = re.compile(
    r"\b(?:assert_no_deps|_?excluded_[A-Za-z0-9_]*)\s*\+?=\s*\[([^\]]*)\]",
    re.DOTALL,
)
# Entries in these bazel_test_suite() lists are test-selection patterns (`//pkg/...`) or
# labels resolved at `fx gen` time, not GN deps, so they never make a package an rdep.
_SUITE_LIST_RE = re.compile(
    r"\b(?:tests|exclude_tests)\s*\+?=\s*\[[^\]]*\]",
    re.DOTALL,
)
_BAZEL_TEST_SUITE_OPEN_RE = re.compile(
    r'\bbazel_test_suite\s*\(\s*"[^"]*"\s*\)\s*\{'
)
# GN target declaration headers (`group("tests") {`) and scalar artifact-name attributes,
# whose string literals name a local target/output rather than a dependency label.
_GN_TARGET_DECL_HEADER_RE = re.compile(
    r'(\b(?!template\b)[A-Za-z_]\w*\s*\(\s*")([^"]*)("\s*\)\s*\{)'
)
_GN_SCALAR_NAME_ATTR_RE = re.compile(
    r"(\b(?:output_name|package_name|component_name|crate_name|binary_name|"
    r'library_name|test_component_name|sdk_name)\s*=\s*")([^"]*)(")'
)


def get_pkg_area(p, in_vendor=False):
    parts = p.strip("/").split("/")
    if not parts or not parts[0]:
        return ""
    if in_vendor and is_vg_pkg(p):
        return "/".join(parts[:3]) if len(parts) >= 3 else VG_ROOT
    if parts[0] in ("src", "sdk") and len(parts) >= 2:
        return f"{parts[0]}/{parts[1]}"
    return parts[0]


def get_distinct_areas(rdep_pkgs, pkg_path="", with_slash_prefix=False):
    pkg_norm = (pkg_path or "").strip("/")
    in_vg = is_vg_pkg(pkg_norm)
    pkgs = sorted(
        {
            p.strip("/")
            for p in rdep_pkgs
            if p.strip("/") and p.strip("/") != pkg_norm
        }
    )
    if with_slash_prefix:
        return sorted(
            {
                f"//{get_pkg_area(p, in_vendor=in_vg)}"
                for p in pkgs
                if get_pkg_area(p, in_vendor=in_vg)
            }
        )
    return sorted(
        {
            get_pkg_area(p, in_vendor=in_vg)
            for p in pkgs
            if get_pkg_area(p, in_vendor=in_vg)
        }
    )


def sanitize_rdep_pkg(p, pkg_path=""):
    p = p.strip("/")
    if is_vg_pkg(p):
        return p if is_vg_pkg(pkg_path) else VG_ROOT
    if is_other_vendor_pkg(p):
        return VENDOR_ROOT
    return p


def is_test_support_package(pkg_path):
    p = (pkg_path or "").strip("/")
    if p.endswith(("/BUILD.bazel", "/BUILD.gn", "/BUILD")):
        p = os.path.dirname(p).strip("/")
    return (
        p == "testing"
        or p.startswith(("src/testing/", "src/lib/testing/", "testing/"))
        or p.endswith("/testing")
        or "/testing/" in p
    )


def _min_subpkg_depth(p):
    return 4 if is_vg_pkg(p) else 3


def recommend_narrow_visibility(rdep_pkgs, pkg_path=""):
    pkg_norm = (pkg_path or "").strip("/")
    in_vg = is_vg_pkg(pkg_norm)
    raw_pkgs = sorted(
        {
            p.strip("/")
            for p in rdep_pkgs
            if p.strip("/") and p.strip("/") != pkg_norm
        }
    )
    if not raw_pkgs:
        return []
    has_other_vendor = any(is_other_vendor_pkg(p) for p in raw_pkgs)
    has_vg = (not in_vg) and any(is_vg_pkg(p) for p in raw_pkgs)
    pkgs = [
        p
        for p in raw_pkgs
        if not is_other_vendor_pkg(p)
        and ((in_vg and not has_other_vendor) or not is_vg_pkg(p))
    ]
    vendor_entries = (
        [VENDOR_SUBPKGS]
        if has_other_vendor
        else ([VG_SUBPKGS] if has_vg else [])
    )
    if not pkgs:
        return vendor_entries
    if len(pkgs) <= 5:
        result = list(vendor_entries)
        for p in pkgs:
            if p == "bundles/assembly":
                result.append("//bundles/assembly:__subpackages__")
                continue
            if any(
                p != o and p.startswith(o + "/")
                for o in pkgs
                if len(o.split("/")) >= _min_subpkg_depth(o)
            ):
                continue
            has_child = any(o != p and o.startswith(p + "/") for o in pkgs)
            result.append(
                f"//{p}:__subpackages__"
                if (has_child and len(p.split("/")) >= _min_subpkg_depth(p))
                else f"//{p}:__pkg__"
            )
        return sorted(set(result))

    by_min_depth = {}
    for p in pkgs:
        parts = p.split("/")
        min_depth = _min_subpkg_depth(p)
        by_min_depth.setdefault(
            p if len(parts) < min_depth else "/".join(parts[:min_depth]), []
        ).append(p)

    result = set(vendor_entries)
    for bucket, group in sorted(by_min_depth.items()):
        min_depth = _min_subpkg_depth(bucket)
        if len(bucket.split("/")) < min_depth:
            for p in group:
                result.add(
                    "//bundles/assembly:__subpackages__"
                    if p == "bundles/assembly"
                    else f"//{p}:__pkg__"
                )
            continue

        split_group = [g.split("/") for g in group]
        min_len = min(len(s) for s in split_group)
        lca_len = 0
        for i in range(min_len):
            if len({s[i] for s in split_group}) == 1:
                lca_len = i + 1
            else:
                break
        lca = "/".join(split_group[0][: max(min_depth, lca_len)])
        lca_depth = len(lca.split("/"))

        if (
            (lca in group and len(group) >= 2 and lca_depth >= min_depth)
            or (lca_depth >= min_depth + 1 and len(group) >= 3)
            or (lca_depth == min_depth and len(group) >= 4)
        ):
            result.add(f"//{lca}:__subpackages__")
        else:
            for p in group:
                if any(
                    p != o and p.startswith(o + "/")
                    for o in group
                    if len(o.split("/")) >= _min_subpkg_depth(o)
                ):
                    continue
                has_child = any(o != p and o.startswith(p + "/") for o in group)
                result.add(
                    f"//{p}:__subpackages__"
                    if (has_child and len(p.split("/")) >= _min_subpkg_depth(p))
                    else f"//{p}:__pkg__"
                )

    return sorted(result)


def recommend_area_rollup_visibility(rdep_pkgs, pkg_path=""):
    pkg_norm = (pkg_path or "").strip("/")
    in_vg = is_vg_pkg(pkg_norm)
    raw_pkgs = sorted(
        {
            p.strip("/")
            for p in rdep_pkgs
            if p.strip("/") and p.strip("/") != pkg_norm
        }
    )
    if not raw_pkgs:
        return []
    has_other_vendor = any(is_other_vendor_pkg(p) for p in raw_pkgs)
    has_vg = (not in_vg) and any(is_vg_pkg(p) for p in raw_pkgs)
    pkgs = [
        p
        for p in raw_pkgs
        if not is_other_vendor_pkg(p)
        and ((in_vg and not has_other_vendor) or not is_vg_pkg(p))
    ]
    by_area = {}
    for p in pkgs:
        by_area.setdefault(get_pkg_area(p, in_vendor=in_vg), []).append(p)
    result = (
        {VENDOR_SUBPKGS}
        if has_other_vendor
        else ({VG_SUBPKGS} if has_vg else set())
    )
    for area, group in sorted(by_area.items()):
        if in_vg and area == VG_ROOT:
            result.add(f"//{VG_ROOT}:__pkg__")
        elif area in BANNED_UMBRELLA_SUBPKGS:
            result.update(recommend_narrow_visibility(group, pkg_norm))
        elif "/" in area:
            area_depth = len(area.split("/"))
            if len(group) >= 2 or any(
                g != area and len(g.split("/")) > area_depth for g in group
            ):
                result.add(f"//{area}:__subpackages__")
            else:
                result.add(f"//{group[0]}:__pkg__")
        else:
            by_d2 = {}
            for g in group:
                parts = g.split("/")
                by_d2.setdefault(
                    "/".join(parts[:2]) if len(parts) >= 2 else parts[0], []
                ).append(g)
            for d2, d2_group in sorted(by_d2.items()):
                if d2 in BANNED_UMBRELLA_SUBPKGS:
                    result.update(
                        recommend_narrow_visibility(d2_group, pkg_norm)
                    )
                elif len(d2_group) >= 2 or d2 == "bundles/assembly":
                    result.add(f"//{d2}:__subpackages__")
                else:
                    result.add(f"//{d2_group[0]}:__pkg__")
    return sorted(result)


def is_globally_used_target(rdep_pkgs, pkg_path=""):
    pkg_norm = (pkg_path or "").strip("/")
    pkgs = sorted(
        {
            p.strip("/")
            for p in rdep_pkgs
            if p.strip("/") and p.strip("/") != pkg_norm
        }
    )
    narrow = recommend_narrow_visibility(pkgs, pkg_norm)
    areas = get_distinct_areas(pkgs, pkg_norm)
    return len(areas) >= 6 and (len(narrow) > 15 or len(pkgs) >= 20)


def collapse_src_rollup_visibility(rdep_pkgs, pkg_path=""):
    """Collapses //src/* callers into //src:__subpackages__ while keeping narrow entries outside //src."""
    pkg_norm = (pkg_path or "").strip("/")
    raw_pkgs = sorted(
        {
            p.strip("/")
            for p in rdep_pkgs
            if p.strip("/") and p.strip("/") != pkg_norm
        }
    )
    if not raw_pkgs:
        return []
    has_src = any(p == "src" or p.startswith("src/") for p in raw_pkgs)
    non_src = [p for p in raw_pkgs if p != "src" and not p.startswith("src/")]
    res = set(recommend_narrow_visibility(non_src, pkg_norm))
    if has_src:
        res.add("//src:__subpackages__")
    return sorted(res)


def is_test_or_bench_caller_pkg(pkg):
    return any(
        seg in TEST_OR_BENCH_CALLER_SEGMENTS
        or seg.endswith(TEST_OR_BENCH_CALLER_SUFFIXES)
        for seg in pkg.strip("/").split("/")
        if seg
    )


def has_only_test_or_bench_rdeps(rdep_pkgs, pkg_path=""):
    pkg_norm = (pkg_path or "").strip("/")
    in_vg = is_vg_pkg(pkg_norm)
    pkgs = [
        p.strip("/")
        for p in rdep_pkgs
        if p.strip("/")
        and p.strip("/") != pkg_norm
        and not is_other_vendor_pkg(p.strip("/"))
        and (in_vg or not is_vg_pkg(p.strip("/")))
    ]
    return bool(pkgs) and all(is_test_or_bench_caller_pkg(p) for p in pkgs)


def is_non_library_target_rule(func_name):
    """Returns True for executable, component, and package rules that are not libraries."""
    if not func_name:
        return False
    return func_name.endswith(
        (
            "_binary",
            "_binary_zx",
            "_component",
            "_component_manifest",
            "_package",
            "_host_tool",
        )
    ) or func_name in ("binary", "executable")


def read_bazel_target_rules(workdir, pkg_path):
    """Returns {target_name: rule_func_name} for rule calls in pkg_path/BUILD.bazel."""
    pkg_norm = (pkg_path or "").strip("/")
    bazel_path = (
        os.path.join(workdir, pkg_norm, "BUILD.bazel")
        if pkg_norm
        else os.path.join(workdir, "BUILD.bazel")
    )
    if not workdir or not os.path.isfile(bazel_path):
        return {}
    try:
        with open(bazel_path, encoding="utf-8", errors="replace") as f:
            tree = ast.parse(f.read(), filename=bazel_path)
    except (OSError, SyntaxError):
        return {}
    rules = {}
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        func_name = ""
        if isinstance(node.func, ast.Name):
            func_name = node.func.id
        elif isinstance(node.func, ast.Attribute):
            func_name = node.func.attr
        if not func_name:
            continue
        for kw in node.keywords:
            if (
                kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                rules[kw.value.value] = func_name
                break
    return rules


def _blank_gn_strings(src):
    """Replaces double-quoted GN string literals with equal-length spaces."""
    return re.sub(r'"(?:\\.|[^"\\])*"', lambda m: " " * len(m.group(0)), src)


def _is_gn_branch_brace(src_nostr, brace_pos):
    """Returns True when `{` at `brace_pos` opens an `if`, `else`, or `foreach` block."""
    i = brace_pos - 1
    while i >= 0 and src_nostr[i].isspace():
        i -= 1
    if i < 0:
        return False
    if src_nostr[max(0, i - 3) : i + 1] == "else" and (
        i - 4 < 0 or not (src_nostr[i - 4].isalnum() or src_nostr[i - 4] == "_")
    ):
        return True
    if src_nostr[i] != ")":
        return False
    depth = 0
    while i >= 0:
        if src_nostr[i] == ")":
            depth += 1
        elif src_nostr[i] == "(":
            depth -= 1
            if depth == 0:
                break
        i -= 1
    if i <= 0 or depth != 0:
        return False
    j = i - 1
    while j >= 0 and src_nostr[j].isspace():
        j -= 1
    end_kw = j + 1
    while j >= 0 and (src_nostr[j].isalnum() or src_nostr[j] == "_"):
        j -= 1
    return src_nostr[j + 1 : end_kw] in ("if", "foreach")


def _mask_span_preserve_newlines(chars, start, end):
    for k in range(start, min(end, len(chars))):
        if chars[k] != "\n":
            chars[k] = " "


def _mask_gn_scope_literals(src, src_nostr):
    """Blanks `<ident> = { ... }` scope literals so their fields aren't parsed as vars."""
    src_chars = list(src)
    nostr_chars = list(src_nostr)
    skip_until = 0
    for m in re.finditer(r"(?<![\w.])([A-Za-z_]\w*)\s*=\s*\{", src_nostr):
        if m.start() < skip_until:
            continue
        open_idx = m.end() - 1
        close_idx = pcl.find_closing_delim(src, open_idx, "{", "}")
        end_idx = min(close_idx + 1, len(src))
        _mask_span_preserve_newlines(src_chars, open_idx, end_idx)
        _mask_span_preserve_newlines(nostr_chars, open_idx, end_idx)
        skip_until = end_idx
    return "".join(src_chars), "".join(nostr_chars)


def _specialize_absent_invoker_visibility(src, src_nostr):
    """Partially evaluates `if (defined(invoker.visibility))` as false for template defaults."""
    src_chars = list(src)
    nostr_chars = list(src_nostr)
    guard_re = re.compile(
        r"\bif\s*\(\s*defined\s*\(\s*invoker\.visibility\s*\)\s*\)\s*\{"
    )
    skip_until = 0
    for m in guard_re.finditer(src_nostr):
        if m.start() < skip_until:
            continue
        open_idx = m.end() - 1
        close_idx = pcl.find_closing_delim(src, open_idx, "{", "}")
        end_idx = min(close_idx + 1, len(src))
        _mask_span_preserve_newlines(src_chars, m.start(), end_idx)
        _mask_span_preserve_newlines(nostr_chars, m.start(), end_idx)
        skip_until = end_idx
        em = re.match(r"\s*else\s*\{", src_nostr[end_idx:])
        if em:
            else_open = end_idx + em.end() - 1
            else_close = pcl.find_closing_delim(src, else_open, "{", "}")
            _mask_span_preserve_newlines(src_chars, end_idx, else_open + 1)
            _mask_span_preserve_newlines(nostr_chars, end_idx, else_open + 1)
            if else_close < len(src):
                _mask_span_preserve_newlines(
                    src_chars, else_close, else_close + 1
                )
                _mask_span_preserve_newlines(
                    nostr_chars, else_close, else_close + 1
                )
    return "".join(src_chars), "".join(nostr_chars)


def _parse_gn_string_list_rhs(src, pos, known_vars):
    """Evaluates a GN list RHS (`[...]`, local vars, `+`, `-`).

    Returns `(vals, resolved_ok, has_wildcard)` where `has_wildcard` is True if
    any resolved added term contains `"*"` or `"//*"`.
    """
    vals = []
    n = len(src)
    saw_term = False
    resolved_ok = True
    saw_added_wildcard = False
    term_op = "+"
    while True:
        while pos < n and src[pos].isspace():
            pos += 1
        if pos >= n:
            break
        term_vals = None
        if src[pos] == "[":
            end_b = pcl.find_closing_delim(src, pos, "[", "]")
            if end_b <= pos or end_b >= n or src[end_b] != "]":
                resolved_ok = False
                break
            inner = src[pos + 1 : end_b]
            pos = end_b + 1
            saw_term = True
            if re.sub(r'"(?:[^"\\]|\\.)*"|[\s,]', "", inner):
                resolved_ok = False
            else:
                strs = re.findall(r'"((?:[^"\\]|\\.)*)"', inner)
                if any("$" in s for s in strs):
                    resolved_ok = False
                else:
                    term_vals = strs
        else:
            idm = re.match(r"([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)", src[pos:])
            if not idm:
                resolved_ok = False
                break
            ident = idm.group(1)
            pos += idm.end()
            saw_term = True
            if pos < n and src[pos] == "(":
                resolved_ok = False
                break
            if known_vars.get(ident) is not None:
                term_vals = list(known_vars[ident])
            else:
                resolved_ok = False
        if term_vals is not None:
            if term_op == "+":
                if any(v in ("*", "//*") for v in term_vals):
                    saw_added_wildcard = True
                vals.extend(term_vals)
            else:
                vals = [v for v in vals if v not in term_vals]
        ws = pos
        while ws < n and src[ws].isspace():
            ws += 1
        if (
            ws < n
            and src[ws] in ("+", "-")
            and (ws + 1 >= n or src[ws + 1] != "=")
        ):
            term_op = src[ws]
            pos = ws + 1
            continue
        break
    if not saw_term:
        return [], False, False
    if resolved_ok:
        has_wildcard = any(v in ("*", "//*") for v in vals)
        return vals, True, has_wildcard
    return [], False, saw_added_wildcard


def _parse_gn_vis_patterns(pats, pkg_norm):
    """Converts concrete GN visibility strings to `[(scope_pkg, 'pkg'|'subpackages'), ...]`."""
    if not pats:
        return None
    scopes = []
    for pat in pats:
        if "$" in pat or pat in ("*", "//*"):
            return None
        if pat.startswith(":"):
            scopes.append((pkg_norm, "pkg"))
            continue
        if not pat.startswith("//"):
            rel_p = pat
            while rel_p.startswith("./"):
                rel_p = rel_p[2:]
            pat = f"//{pkg_norm}/{rel_p}" if pkg_norm else f"//{rel_p}"
        m_gn = re.match(r"^//([^:*]*?)/?(\*|:.*)?$", pat)
        if not m_gn:
            return None
        sp = os.path.normpath(m_gn.group(1).strip("/"))
        if sp == ".":
            sp = ""
        if sp == ".." or sp.startswith("../"):
            return None
        suffix = m_gn.group(2) or ""
        scopes.append((sp, "subpackages" if suffix == "*" else "pkg"))
    return scopes


_GN_ASSIGN_RE = re.compile(
    r"(?m)(?:^|[;{}])\s*([A-Za-z_]\w*)\s*(\+?=|-=)(?!=)\s*"
)


def _apply_gn_visibility_stmt(
    cur_kind,
    cur_vals,
    vis_unconditional,
    op,
    rhs_vals,
    rhs_ok,
    rhs_wildcard,
    in_branch,
):
    """Updates `(cur_kind, cur_vals, vis_unconditional)` for one `visibility` statement."""
    if op == "=":
        if rhs_wildcard:
            return "unrestricted", None, vis_unconditional or (not in_branch)
        if not in_branch:
            if rhs_ok:
                return "restricted", list(rhs_vals), True
            return "explicit_unknown", None, True
        if cur_kind == "unrestricted":
            return "unrestricted", None, vis_unconditional
        if vis_unconditional and cur_kind == "restricted" and rhs_ok:
            return "restricted", cur_vals + list(rhs_vals), True
        return "explicit_unknown", None, vis_unconditional
    if op == "+=":
        if rhs_wildcard or cur_kind == "unrestricted":
            return "unrestricted", None, vis_unconditional
        if cur_kind == "restricted" and rhs_ok:
            return "restricted", cur_vals + list(rhs_vals), vis_unconditional
        return "explicit_unknown", None, vis_unconditional
    # op == "-="
    if cur_kind == "restricted" and rhs_ok:
        if not in_branch:
            return (
                "restricted",
                [x for x in cur_vals if x not in rhs_vals],
                vis_unconditional,
            )
        return "restricted", cur_vals, vis_unconditional
    if cur_kind == "unrestricted":
        return "unrestricted", None, vis_unconditional
    return "explicit_unknown", None, vis_unconditional


def _eval_gn_visibility_in_body(
    body, base_vars, inherited_vis=("omitted", None), is_template=False
):
    """Evaluates effective GN visibility state in a target or template body.

    Returns `(kind, patterns)` where `kind` is one of `"omitted"`, `"unrestricted"`,
    `"restricted"`, or `"explicit_unknown"`.
    """
    src_nostr = _blank_gn_strings(body)
    body, src_nostr = _mask_gn_scope_literals(body, src_nostr)
    if is_template:
        body, src_nostr = _specialize_absent_invoker_visibility(body, src_nostr)

    known_vars = {
        k: (list(v) if v is not None else None)
        for k, v in (base_vars or {}).items()
    }
    cur_kind, cur_vals = inherited_vis[0], (
        list(inherited_vis[1]) if inherited_vis[1] is not None else None
    )
    vis_unconditional = cur_kind == "restricted"
    if cur_kind == "restricted":
        known_vars["visibility"] = list(cur_vals)
    elif cur_kind == "unrestricted":
        known_vars["visibility"] = ["*"]
    else:
        known_vars.pop("visibility", None)

    brace_stack = []
    scan_pos = 0
    for m in _GN_ASSIGN_RE.finditer(src_nostr):
        name_start = m.start(1)
        for idx in range(scan_pos, name_start):
            ch = src_nostr[idx]
            if ch == "{":
                brace_stack.append(_is_gn_branch_brace(src_nostr, idx))
            elif ch == "}" and brace_stack:
                brace_stack.pop()
        scan_pos = name_start
        in_branch = any(brace_stack)
        vname, op = m.group(1), m.group(2)
        rhs_vals, rhs_ok, rhs_wildcard = _parse_gn_string_list_rhs(
            body, m.end(), known_vars
        )
        if vname != "visibility":
            if not rhs_ok:
                known_vars[vname] = None
            elif op == "=":
                if not in_branch or vname not in known_vars:
                    known_vars[vname] = list(rhs_vals)
                elif known_vars[vname] is not None:
                    known_vars[vname].extend(rhs_vals)
            elif op == "+=":
                if known_vars.get(vname) is not None:
                    known_vars[vname].extend(rhs_vals)
                else:
                    known_vars[vname] = None
            elif op == "-=":
                if known_vars.get(vname) is not None:
                    if not in_branch:
                        known_vars[vname] = [
                            x for x in known_vars[vname] if x not in rhs_vals
                        ]
                else:
                    known_vars[vname] = None
            continue

        cur_kind, cur_vals, vis_unconditional = _apply_gn_visibility_stmt(
            cur_kind,
            cur_vals,
            vis_unconditional,
            op,
            rhs_vals,
            rhs_ok,
            rhs_wildcard,
            in_branch,
        )
        if cur_kind == "restricted":
            known_vars["visibility"] = list(cur_vals)
        elif cur_kind == "unrestricted":
            known_vars["visibility"] = ["*"]
        else:
            known_vars["visibility"] = None

    if cur_kind == "restricted" and cur_vals is not None:
        cur_vals = list(dict.fromkeys(cur_vals))
    return cur_kind, cur_vals


def _parse_gn_file_visibility(gn_src):
    """Analyzes target visibility in a single BUILD.gn (above BAZEL2GN SENTINEL).

    Resolves file-level and target-local GN list variables (including `+`, `-`,
    `+=`, and file-level `visibility`) and local `template(...)` defaults.
    Returns `(target_entries, unrestricted_groups)` where each entry is
    `(tmpl_kind, tname, tbody, vis_kind, vis_patterns)`.
    """
    raw_above, _ = pcl.split_sentinel(gn_src)
    above_sentinel = pcl.blank_comments(raw_above)
    above_nostr = _blank_gn_strings(above_sentinel)
    target_re = re.compile(r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{')

    # Collect top-level templates and target blocks while masking their bodies
    # out of the top-level text so file-level list vars and `visibility` can be
    # evaluated in source order without bleeding across target scopes.
    masked_chars = list(above_sentinel)
    masked_nostr_chars = list(above_nostr)
    raw_blocks = []
    skip_until = 0
    for m in target_re.finditer(above_sentinel):
        if m.start() < skip_until:
            continue
        tmpl_kind, tname = m.group(1), m.group(2)
        if tmpl_kind in pcl.GN_NON_TARGET_KEYWORDS and tmpl_kind != "template":
            continue
        open_idx = m.end() - 1
        close_idx = pcl.find_closing_delim(above_sentinel, open_idx, "{", "}")
        end_idx = min(close_idx + 1, len(above_sentinel))
        tbody = above_sentinel[m.end() : close_idx]
        raw_blocks.append((m.start(), tmpl_kind, tname, tbody))
        _mask_span_preserve_newlines(masked_chars, m.start(), end_idx)
        _mask_span_preserve_newlines(masked_nostr_chars, m.start(), end_idx)
        skip_until = end_idx

    masked_top, masked_top_nostr = _mask_gn_scope_literals(
        "".join(masked_chars), "".join(masked_nostr_chars)
    )
    top_assigns = list(_GN_ASSIGN_RE.finditer(masked_top_nostr))
    top_idx = 0
    top_scan_pos = 0
    top_brace_stack = []
    file_vars = {}
    file_vis_kind, file_vis_vals = "omitted", None
    file_vis_uncond = False

    def advance_top_vars(limit_pos):
        nonlocal top_idx, top_scan_pos, file_vis_kind, file_vis_vals, file_vis_uncond
        while (
            top_idx < len(top_assigns)
            and top_assigns[top_idx].start(1) < limit_pos
        ):
            tm = top_assigns[top_idx]
            top_idx += 1
            name_start = tm.start(1)
            for idx in range(top_scan_pos, name_start):
                ch = masked_top_nostr[idx]
                if ch == "{":
                    top_brace_stack.append(
                        _is_gn_branch_brace(masked_top_nostr, idx)
                    )
                elif ch == "}" and top_brace_stack:
                    top_brace_stack.pop()
            top_scan_pos = name_start
            in_branch = any(top_brace_stack)
            vname, op = tm.group(1), tm.group(2)
            rhs_vals, rhs_ok, rhs_wildcard = _parse_gn_string_list_rhs(
                masked_top, tm.end(), file_vars
            )
            if vname != "visibility":
                if not rhs_ok:
                    file_vars[vname] = None
                elif op == "=":
                    if not in_branch or vname not in file_vars:
                        file_vars[vname] = list(rhs_vals)
                    elif file_vars[vname] is not None:
                        file_vars[vname].extend(rhs_vals)
                elif op == "+=":
                    if file_vars.get(vname) is not None:
                        file_vars[vname].extend(rhs_vals)
                    else:
                        file_vars[vname] = None
                elif op == "-=":
                    if file_vars.get(vname) is not None:
                        if not in_branch:
                            file_vars[vname] = [
                                x for x in file_vars[vname] if x not in rhs_vals
                            ]
                    else:
                        file_vars[vname] = None
                continue
            (
                file_vis_kind,
                file_vis_vals,
                file_vis_uncond,
            ) = _apply_gn_visibility_stmt(
                file_vis_kind,
                file_vis_vals,
                file_vis_uncond,
                op,
                rhs_vals,
                rhs_ok,
                rhs_wildcard,
                in_branch,
            )
            if file_vis_kind == "restricted":
                file_vars["visibility"] = list(file_vis_vals)
            elif file_vis_kind == "unrestricted":
                file_vars["visibility"] = ["*"]
            else:
                file_vars["visibility"] = None

    tmpl_vis_states = {}
    target_entries = []
    unrestricted_group_bodies = []
    for block_start, tmpl_kind, tname, tbody in raw_blocks:
        advance_top_vars(block_start)
        if tmpl_kind == "template":
            tmpl_vis_states[tname] = _eval_gn_visibility_in_body(
                tbody,
                file_vars,
                inherited_vis=("omitted", None),
                is_template=True,
            )
            continue
        tmpl_vis = tmpl_vis_states.get(tmpl_kind, ("omitted", None))
        inherited = (
            tmpl_vis
            if tmpl_vis[0] != "omitted"
            else (file_vis_kind, file_vis_vals)
        )
        vis_kind, vis_pats = _eval_gn_visibility_in_body(
            tbody, file_vars, inherited_vis=inherited, is_template=False
        )
        target_entries.append((tmpl_kind, tname, tbody, vis_kind, vis_pats))
        if (
            tmpl_kind == "group"
            and vis_kind in ("omitted", "unrestricted")
            and not re.search(r"\btestonly\s*=\s*true\b", tbody)
        ):
            unrestricted_group_bodies.append(tbody)
    return target_entries, unrestricted_group_bodies


def _iter_orig_gn_sources(workdir, pkg_norm, change_base=None):
    """Yields pre-migration `BUILD.gn` sources for `pkg_norm` across candidate git refs."""
    gn_rel = f"{pkg_norm}/BUILD.gn" if pkg_norm else "BUILD.gn"
    eff_base = (
        change_base
        or os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
        or os.environ.get("PLANTER_CHANGE_BASE", "").strip()
        or "HEAD"
    )
    git_root, repo_prefix = pcl.resolve_git_context(
        workdir, target_dirs=[pkg_norm] if pkg_norm else None
    )
    gn_repo_rel = pcl.to_repo_path(gn_rel, repo_prefix)
    if not gn_repo_rel:
        return
    for ref in dict.fromkeys(["origin/main", "HEAD~1", eff_base, "HEAD"]):
        if not ref:
            continue
        try:
            gn_src = subprocess.check_output(
                ["git", "-C", git_root, "show", f"{ref}:{gn_repo_rel}"],
                stderr=subprocess.DEVNULL,
                text=True,
            )
        except Exception:
            continue
        yield gn_src


def get_orig_gn_visibility_scopes(workdir, pkg_path, change_base=None):
    """Returns {target_name: [(scope_pkg, 'pkg'|'subpackages'), ...]} for targets in pre-migration
    BUILD.gn (above BAZEL2GN SENTINEL) that had an explicit non-wildcard visibility restriction.
    """
    pkg_norm = (pkg_path or "").strip("/")
    out = {}
    for gn_src in _iter_orig_gn_sources(workdir, pkg_norm, change_base):
        target_entries, unrestricted_group_bodies = _parse_gn_file_visibility(
            gn_src
        )
        for _tmpl_kind, tname, _tbody, vis_kind, vis_pats in target_entries:
            if tname in out or vis_kind != "restricted":
                continue
            scopes = _parse_gn_vis_patterns(vis_pats, pkg_norm)
            if not scopes:
                continue
            fwd_re = re.compile(r'":' + re.escape(tname) + r'(?:\([^)]*\))?"')
            if any(fwd_re.search(gbody) for gbody in unrestricted_group_bodies):
                continue
            out[tname] = list(scopes)
    return out


_GN_NON_LIBRARY_VIS_RULES = frozenset(
    {
        "test",
        "cc_test_executable",
        "rustc_test",
        "go_test",
        "go_library",
        "go_binary",
        "python_host_test",
        "python_library",
        "python_binary",
        "host_test",
        "host_test_data",
        "fuchsia_fuzzer_component",
        "fuchsia_fuzzer_package",
        "fuchsia_unittest_package",
        "fuchsia_test_package",
        "fuchsia_unittest_component",
        "fuchsia_test_component",
        "fuchsia_package",
        "fuchsia_driver_package",
        "fuchsia_component",
        "fuchsia_driver_component",
        "fuchsia_component_manifest",
        "fuchsia_package_with_single_component",
        "resource",
    }
)

# Auxiliary test, example, benchmark, script, skill, and tool subdirectories nested
# under //sdk/lib or //zircon/system/ulib are not public SDK/ulib library packages.
_NON_PUBLIC_SDK_ULIB_SUBDIRS = frozenset(
    {
        "bench",
        "benchmarks",
        "example",
        "examples",
        "scripts",
        "skills",
        "test",
        "tests",
        "tools",
    }
)


def is_public_sdk_or_ulib_pkg(pkg_path):
    """Returns True for SDK and Zircon ulib library packages intended for tree-wide callers."""
    p = (pkg_path or "").strip("/")
    if p.startswith("sdk/lib/"):
        rest = p[len("sdk/lib/") :].split("/")
    elif p.startswith("zircon/system/ulib/"):
        rest = p[len("zircon/system/ulib/") :].split("/")
    else:
        return False
    return bool(rest and rest[0]) and not (
        _NON_PUBLIC_SDK_ULIB_SUBDIRS.intersection(rest)
    )


def get_orig_gn_unrestricted_targets(workdir, pkg_path, change_base=None):
    """Returns set of target names in pre-migration BUILD.gn (above BAZEL2GN SENTINEL)
    that had unrestricted GN visibility (omitted visibility, `["*"]`/`["//*"]`, or re-exported
    by an unrestricted group), excluding test/package/component leaf rules.
    """
    pkg_norm = (pkg_path or "").strip("/")
    unrestricted = set()
    non_unrestricted = set()
    for gn_src in _iter_orig_gn_sources(workdir, pkg_norm, change_base):
        target_entries, _unrestricted_groups = _parse_gn_file_visibility(gn_src)
        for tmpl_kind, tname, tbody, vis_kind, _vis_pats in target_entries:
            if tmpl_kind in _GN_NON_LIBRARY_VIS_RULES:
                continue
            if tmpl_kind == "group" and tname in (
                "tests",
                "benchmarks",
                "hermetic_tests",
            ):
                continue
            # Non-SDK fidl() targets (for example test/example protocols under
            # //sdk/lib or //zircon/system/ulib) are not public SDK library APIs.
            if tmpl_kind == "fidl":
                m_cat = re.search(
                    r'\bsdk_category\s*=\s*(?:"([^"]*)"|([A-Za-z_]\w*))',
                    tbody,
                )
                if not m_cat or (
                    m_cat.group(1) is not None
                    and m_cat.group(1) in ("", "excluded")
                ):
                    continue
            # Non-SDK testonly targets are never tree-wide public SDK APIs.
            if not tmpl_kind.startswith("sdk_") and re.search(
                r"\btestonly\s*=\s*true\b", tbody
            ):
                continue
            if vis_kind in ("restricted", "explicit_unknown"):
                non_unrestricted.add(tname)
                if tmpl_kind == "zx_library" and tname == "lib" and pkg_norm:
                    non_unrestricted.add(os.path.basename(pkg_norm))
                continue
            unrestricted.add(tname)
            if tmpl_kind == "zx_library" and tname == "lib" and pkg_norm:
                unrestricted.add(os.path.basename(pkg_norm))
    return unrestricted - non_unrestricted


def get_preserved_gn_visibility(
    workdir,
    tname,
    rdep_pkgs,
    pkg_path,
    orig_gn_vis_map,
    vis_only_pkgs=(),
    gn_only_pkgs=(),
    non_gn_synced_targets=(),
):
    """Converts explicit narrow GN visibility from pre-migration BUILD.gn into Bazel visibility labels."""
    if not tname or not orig_gn_vis_map or tname in non_gn_synced_targets:
        return None
    gn_scopes = orig_gn_vis_map.get(tname)
    if not gn_scopes:
        return None
    pkg_norm = (pkg_path or "").strip("/")
    in_vg = is_vg_pkg(pkg_norm)
    pkgs = sorted(
        {
            p.strip("/")
            for p in rdep_pkgs
            if p.strip("/") and p.strip("/") != pkg_norm
        }
    )
    has_other_vendor = any(is_other_vendor_pkg(p) for p in pkgs)
    has_vg = (not in_vg) and any(is_vg_pkg(p) for p in pkgs)
    valid_scopes = []
    for sp, kind in gn_scopes:
        if sp == pkg_norm and kind == "pkg":
            continue
        if is_vg_pkg(sp) and not in_vg:
            if has_other_vendor:
                valid_scopes.append((VENDOR_ROOT, "subpackages"))
            elif has_vg:
                valid_scopes.append((VG_ROOT, "subpackages"))
            continue
        if in_vg and sp == VENDOR_ROOT and kind == "subpackages":
            return None
        if is_other_vendor_pkg(sp):
            if has_other_vendor or has_vg:
                valid_scopes.append((VENDOR_ROOT, "subpackages"))
            continue
        if kind == "subpackages":
            if (
                not sp
                or sp in BANNED_TOP_LEVEL_SUBPKGS
                or sp in BANNED_UMBRELLA_SUBPKGS
                or (in_vg and sp in (VG_ROOT, VENDOR_ROOT))
            ):
                return None
            parts = sp.split("/")
            if (
                (len(parts) == 2 and parts[0] in ("src", "sdk"))
                or (len(parts) == 3 and is_vg_pkg(sp))
            ) and not (pkg_norm == sp or pkg_norm.startswith(sp + "/")):
                return None
            if not os.path.isdir(os.path.join(workdir, sp)):
                continue
            valid_scopes.append((sp, "subpackages"))
        else:
            if (
                not sp
                or not os.path.isdir(os.path.join(workdir, sp))
                or not (
                    os.path.isfile(os.path.join(workdir, sp, "BUILD.bazel"))
                    or os.path.isfile(os.path.join(workdir, sp, "BUILD"))
                )
                or sp in vis_only_pkgs
                or sp in gn_only_pkgs
            ):
                continue
            valid_scopes.append((sp, "pkg"))
    if not valid_scopes:
        return None
    sub_roots = {sp for sp, k in valid_scopes if k == "subpackages"}
    preserved = set()
    for sp, kind in valid_scopes:
        if kind == "subpackages":
            if not any(sp != o and sp.startswith(o + "/") for o in sub_roots):
                preserved.add(
                    VG_SUBPKGS
                    if sp == VG_ROOT
                    else (
                        VENDOR_SUBPKGS
                        if sp == VENDOR_ROOT
                        else f"//{sp}:__subpackages__"
                    )
                )
        elif not any(sp == o or sp.startswith(o + "/") for o in sub_roots):
            preserved.add(f"//{sp}:__pkg__")
    uncovered = [
        r
        for r in pkgs
        if not any(
            r == gsp
            or (gk == "subpackages" and (gsp == "" or r.startswith(gsp + "/")))
            for gsp, gk in valid_scopes
        )
    ]
    if uncovered:
        preserved.update(recommend_narrow_visibility(uncovered, pkg_norm))
    preserved_sub_roots = {
        e[2 : -len(":__subpackages__")].strip("/")
        for e in preserved
        if e.startswith("//") and e.endswith(":__subpackages__")
    }
    if preserved_sub_roots:
        pruned = set()
        for entry in preserved:
            if entry.startswith("//") and entry.endswith(":__subpackages__"):
                sp = entry[2 : -len(":__subpackages__")].strip("/")
                if any(
                    sp != o and (o == "" or sp.startswith(o + "/"))
                    for o in preserved_sub_roots
                ):
                    continue
            elif entry.startswith("//") and entry.endswith(":__pkg__"):
                sp = entry[2 : -len(":__pkg__")].strip("/")
                if any(
                    sp == o or o == "" or sp.startswith(o + "/")
                    for o in preserved_sub_roots
                ):
                    continue
            pruned.add(entry)
        preserved = pruned
    if not preserved or len(preserved) > 15:
        return None
    return sorted(preserved)


def recommend_visibility(
    rdep_pkgs,
    pkg_path="",
    is_test_support=False,
    target_name=None,
    orig_gn_vis_map=None,
    vis_only_pkgs=(),
    gn_only_pkgs=(),
    non_gn_synced_targets=(),
    workdir=None,
    orig_gn_unrestricted_targets=None,
    idk_targets=(),
    package_targets=(),
    allow_test_bench_rdep_inference=True,
):
    pkg_norm = (pkg_path or "").strip("/")
    pkgs = sorted(
        {
            p.strip("/")
            for p in rdep_pkgs
            if p.strip("/") and p.strip("/") != pkg_norm
        }
    )
    narrow = recommend_narrow_visibility(pkgs, pkg_norm)
    globally_used = is_globally_used_target(pkgs, pkg_norm)
    if (
        target_name
        and target_name not in non_gn_synced_targets
        and orig_gn_unrestricted_targets
        and target_name in orig_gn_unrestricted_targets
        and (
            target_name in idk_targets
            or (
                is_public_sdk_or_ulib_pkg(pkg_norm)
                and (
                    bool(pkgs)
                    or not workdir
                    or os.path.isfile(
                        os.path.join(workdir, pkg_norm, "BUILD.gn")
                    )
                )
            )
        )
    ):
        return ["//:__subpackages__"]
    if target_name and not globally_used and orig_gn_vis_map and workdir:
        preserved = get_preserved_gn_visibility(
            workdir,
            target_name,
            pkgs,
            pkg_norm,
            orig_gn_vis_map,
            vis_only_pkgs=vis_only_pkgs,
            gn_only_pkgs=gn_only_pkgs,
            non_gn_synced_targets=non_gn_synced_targets,
        )
        if preserved:
            return preserved
    is_pkg_target = target_name is not None and target_name in package_targets
    is_shared_test_bench = not is_pkg_target and (
        is_test_support
        or (
            allow_test_bench_rdep_inference
            and target_name is not None
            and target_name not in non_gn_synced_targets
            and has_only_test_or_bench_rdeps(pkgs, pkg_norm)
        )
    )
    distinct_areas = get_distinct_areas(pkgs, pkg_norm)
    if is_shared_test_bench and len(distinct_areas) >= 2:
        return ["//:__subpackages__"]
    if globally_used or len(narrow) > 8:
        rollup = recommend_area_rollup_visibility(pkgs, pkg_norm)
        if (
            globally_used
            and len(rollup) > 15
            and (len(pkgs) >= 50 or len(distinct_areas) > 15)
        ):
            if len(pkgs) >= 50:
                return ["//:__subpackages__"]
            src_collapsed = collapse_src_rollup_visibility(pkgs, pkg_norm)
            return (
                src_collapsed
                if len(src_collapsed) <= 15
                else ["//:__subpackages__"]
            )
        if len(rollup) <= len(narrow):
            return rollup
    return narrow


# Discover all git repositories in the checkout, including nested Jiri sub-repositories
# under VENDOR_ROOT (up to 3 levels deep, such as nested driver or third_party repos
# that parent git grep commands skip when a child directory has its own .git).
def discover_git_repos(workdir):
    """Discovers all git repositories in the checkout (root and vendor sub-repositories)."""
    repos = [workdir]
    sub_root = os.path.join(workdir, VENDOR_ROOT)
    if not os.path.isdir(sub_root):
        return repos
    try:
        d1_entries = sorted(os.listdir(sub_root))
    except OSError:
        return repos
    for d1 in d1_entries:
        if d1.startswith("."):
            continue
        d1_path = os.path.join(sub_root, d1)
        if not os.path.isdir(d1_path):
            continue
        d1_has_git = os.path.exists(os.path.join(d1_path, ".git"))
        if d1_has_git:
            repos.append(d1_path)
        try:
            d2_entries = sorted(os.listdir(d1_path))
        except OSError:
            continue
        for d2 in d2_entries:
            if d2.startswith(".") or d2 in ("out", "__pycache__"):
                continue
            d2_path = os.path.join(d1_path, d2)
            if not os.path.isdir(d2_path):
                continue
            if os.path.exists(os.path.join(d2_path, ".git")):
                repos.append(d2_path)
                continue
            if d2 == "third_party" or not d1_has_git:
                try:
                    d3_entries = sorted(os.listdir(d2_path))
                except OSError:
                    continue
                for d3 in d3_entries:
                    if d3.startswith("."):
                        continue
                    d3_path = os.path.join(d2_path, d3)
                    if os.path.isdir(d3_path) and os.path.exists(
                        os.path.join(d3_path, ".git")
                    ):
                        repos.append(d3_path)
    return repos


# Collect top-level relative subtrees that may host nested Jiri git sub-repositories.
def _subrepo_search_rel_roots(workdir):
    candidates = ["third_party", "build/secondary", VG_ROOT.split("/")[0]]
    seen = set()
    rel_roots = []
    for rel in candidates:
        if rel not in seen and os.path.isdir(os.path.join(workdir, rel)):
            seen.add(rel)
            rel_roots.append(rel)
    skip_top = {".git", ".hg", ".jiri_root", "out", "prebuilt"} | seen
    try:
        for entry in sorted(os.listdir(workdir)):
            if entry in skip_top or entry.startswith("."):
                continue
            sub = os.path.join(workdir, entry)
            if (
                os.path.isdir(sub)
                and not os.path.islink(sub)
                and os.path.exists(os.path.join(sub, ".git"))
            ):
                rel_roots.append(entry)
    except OSError:
        pass
    return rel_roots


# Check whether a Bazel file sits inside a nested standalone Bazel workspace root.
def _is_nested_bazel_workspace_file(workdir, abs_path):
    if not abs_path.endswith((".bazel", ".bzl", "/BUILD")):
        return False
    norm_root = os.path.normpath(workdir)
    cur = os.path.normpath(os.path.dirname(abs_path))
    markers = ("MODULE.bazel", "REPO.bazel", "WORKSPACE", "WORKSPACE.bazel")
    while cur and cur != norm_root and cur.startswith(norm_root + os.sep):
        if any(os.path.isfile(os.path.join(cur, m)) for m in markers):
            return True
        parent = os.path.dirname(cur)
        if parent == cur:
            break
        cur = parent
    return False


# Discover nested git repositories up to max_depth under subtrees when rg is unavailable.
def _discover_nested_git_dirs(workdir, rel_roots, max_depth=3):
    repos = []
    skip_names = {
        ".git",
        ".hg",
        ".jiri_root",
        "out",
        "bazel_vendor",
        "cargo_vendor",
    }
    for rel_root in rel_roots:
        top = os.path.join(workdir, rel_root)
        base_depth = rel_root.strip("/").count("/")
        for root, dirs, files in os.walk(top, followlinks=False):
            rel = os.path.relpath(root, workdir).replace("\\", "/").strip("/")
            if rel == "third_party/rust_crates/vendor":
                dirs[:] = []
                continue
            if ".git" in dirs or ".git" in files:
                repos.append(root)
            if rel.count("/") - base_depth >= max_depth:
                dirs[:] = []
            else:
                dirs[:] = [
                    d
                    for d in dirs
                    if d not in skip_names and not d.startswith(".")
                ]
    return repos


# Search tracked and untracked non-ignored files matching fixed-string patterns.
# Queries tracked files separately from untracked files because `git grep
# --untracked` prunes `.gitignore`-matched directories and silently omits
# force-tracked (`git add -f`) files inside them.
def _git_grep_fixed_files(repo, pattern_args, file_globs):
    matches = set()
    pargs = list(pattern_args)
    if not pargs:
        return False, matches
    try:
        proc = subprocess.run(
            ["git", "-C", repo, "grep", "-l", "--fixed-strings"]
            + pargs
            + ["--"]
            + list(file_globs),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
    except OSError:
        return False, matches
    if proc.returncode not in (0, 1):
        return False, matches
    for line in proc.stdout.splitlines():
        rel = line.strip()
        if rel:
            matches.add(rel)

    try:
        ls_proc = subprocess.run(
            [
                "git",
                "-C",
                repo,
                "ls-files",
                "--others",
                "--exclude-standard",
                "--",
            ]
            + list(file_globs),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        untracked = [
            line.strip() for line in ls_proc.stdout.splitlines() if line.strip()
        ]
    except OSError:
        untracked = []

    if untracked:
        terms = []
        i = 0
        while i < len(pargs):
            if pargs[i] == "-e" and i + 1 < len(pargs):
                terms.append(pargs[i + 1])
                i += 2
            else:
                terms.append(pargs[i])
                i += 1
        if terms:
            for rel in untracked:
                abs_p = os.path.join(repo, rel)
                if not os.path.isfile(abs_p):
                    continue
                try:
                    with open(abs_p, encoding="utf-8", errors="ignore") as f:
                        content = f.read()
                except OSError:
                    continue
                if any(t in content for t in terms):
                    matches.add(rel)

    return True, matches


# Search nested Jiri git sub-repositories (e.g. under third_party/) skipped by root git grep.
def grep_subrepo_files(workdir, pattern_args, file_globs):
    rel_roots = _subrepo_search_rel_roots(workdir)
    if not rel_roots or not pattern_args:
        return set()
    hits = set()
    rg_bin = shutil.which(
        "rg",
        path=os.environ.get("PATH", "")
        + os.pathsep
        + os.path.expanduser("~/.cargo/bin"),
    )
    used_rg = False
    if rg_bin:
        rg_cmd = (
            [
                rg_bin,
                "-l",
                "--no-ignore",
                "--no-ignore-parent",
                "--no-require-git",
                "--fixed-strings",
            ]
            + [arg for g in file_globs for arg in ("-g", g)]
            + [
                "-g",
                "!.git/**",
                "-g",
                "!out/**",
                "-g",
                "!third_party/bazel_vendor/**",
                "-g",
                "!third_party/rust_crates/vendor/**",
            ]
            + list(pattern_args)
            + rel_roots
        )
        try:
            proc = subprocess.run(
                rg_cmd,
                cwd=workdir,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
            )
            if proc.returncode in (0, 1):
                used_rg = True
                for line in proc.stdout.splitlines():
                    rel = re.sub(r"^\./", "", line.strip())
                    if rel:
                        abs_p = os.path.join(workdir, rel)
                        if not _is_nested_bazel_workspace_file(workdir, abs_p):
                            hits.add(abs_p)
        except OSError:
            pass
    if not used_rg:
        for sub_repo in _discover_nested_git_dirs(workdir, rel_roots):
            _, matched = _git_grep_fixed_files(
                sub_repo, pattern_args, file_globs
            )
            for rel in matched:
                abs_p = os.path.join(sub_repo, rel)
                if not _is_nested_bazel_workspace_file(workdir, abs_p):
                    hits.add(abs_p)
    return hits


# Search matching files across root git repositories and nested Jiri sub-repositories.
def grep_checkout_files(workdir, pattern_args, file_globs):
    hits = set()
    if not pattern_args:
        return hits
    for repo in discover_git_repos(workdir):
        if not os.path.exists(os.path.join(repo, ".git")):
            continue
        _, matched = _git_grep_fixed_files(repo, pattern_args, file_globs)
        for rel in matched:
            abs_p = os.path.join(repo, rel)
            if not _is_nested_bazel_workspace_file(workdir, abs_p):
                hits.add(abs_p)
    hits.update(grep_subrepo_files(workdir, pattern_args, file_globs))
    return hits


def sso_https_git_config_args(repo):
    """Builds git config arguments rewriting sso:// remotes to https:// when needed."""
    try:
        url = subprocess.check_output(
            ["git", "-C", repo, "config", "--get", "remote.origin.url"],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
    except Exception:
        return []
    if not url.startswith("sso://"):
        return []
    if VG_ROOT in repo or VG_ROOT in url:
        return []
    host = url[len("sso://") :].split("/", 1)[0].strip()
    if not host:
        return []
    return [
        "-c",
        f"url.https://{host}.googlesource.com/.insteadOf=sso://{host}/",
    ]


# Probe whether a repository's git directory accepts non-empty file writes before
# running `git fetch`, preventing 0-byte `.git/FETCH_HEAD` truncation and repeated
# failing network fetches when a FUSE/casfs mount rejects write().
def _is_repo_git_dir_writable(repo):
    try:
        gdir = subprocess.check_output(
            ["git", "-C", repo, "rev-parse", "--absolute-git-dir"],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
    except (OSError, subprocess.SubprocessError):
        return False
    if not gdir or not os.path.isdir(gdir):
        return False
    probe_bytes = b"planter-write-probe\n"
    fd = None
    probe_path = None
    try:
        fd, probe_path = tempfile.mkstemp(
            dir=gdir, prefix=".planter-fetch-probe."
        )
        if os.write(fd, probe_bytes) != len(probe_bytes):
            raise OSError("short write during git fetch writability probe")
        os.close(fd)
        fd = None
        os.unlink(probe_path)
        return True
    except OSError:
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass
        if probe_path and os.path.lexists(probe_path):
            try:
                os.unlink(probe_path)
            except OSError:
                pass
        return False


def maybe_refresh_repo_origin_main(repo, ttl_secs=FETCH_TTL_SECS):
    """Refreshes origin/main at most once per TTL unless PLANTER_SKIP_FETCH is set.

    Returns True when origin/main is fresh or was refreshed successfully, else False.
    """
    if os.environ.get("PLANTER_SKIP_FETCH", "").strip() not in (
        "",
        "0",
        "false",
    ):
        return False
    if os.environ.get("PLANTER_BUILD_DRY_RUN", "").strip() not in (
        "",
        "0",
        "false",
    ):
        return False
    if os.environ.get("PLANTER_AGENT_ROLE", "").strip() == "evolver":
        return False
    force_fetch = os.environ.get("PLANTER_FORCE_FETCH", "").strip() in (
        "1",
        "true",
    )
    stamp_key = hashlib.sha256(
        os.path.abspath(repo).encode("utf-8")
    ).hexdigest()[:16]
    stamp_path = os.path.join(
        tempfile.gettempdir(), f"planter-origin-main-fetch-{stamp_key}.stamp"
    )
    now = int(time.time())
    if not force_fetch:
        try:
            if os.path.isfile(stamp_path):
                if time.time() - os.path.getmtime(stamp_path) < ttl_secs:
                    return True
                with open(stamp_path, encoding="utf-8") as sf:
                    parts = sf.read().strip().split()
                if parts and (now - int(parts[0])) < ttl_secs:
                    return True
        except (OSError, ValueError):
            pass
    if not _is_repo_git_dir_writable(repo):
        return False

    fetch_ok = False
    try:
        cfg_args = sso_https_git_config_args(repo)
        fetch_env = os.environ.copy()
        fetch_env["GIT_TERMINAL_PROMPT"] = "0"
        proc = subprocess.run(
            ["git", "-C", repo]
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
            env=fetch_env,
            timeout=90,
            check=False,
        )
        fetch_ok = proc.returncode == 0
    except Exception:
        pass
    if fetch_ok:
        try:
            sha = subprocess.check_output(
                [
                    "git",
                    "-C",
                    repo,
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "origin/main",
                ],
                stderr=subprocess.DEVNULL,
                text=True,
            ).strip()
        except Exception:
            sha = ""
        try:
            with open(stamp_path, "w", encoding="utf-8") as sf:
                sf.write(f"{now} {sha}".strip() + "\n")
        except OSError:
            pass
    return fetch_ok


def is_subrepo_origin_main_stale(workdir, sub_rel):
    sub_repo = os.path.join(workdir, sub_rel)
    if not os.path.exists(os.path.join(sub_repo, ".git")):
        return False
    try:
        root_ts = int(
            subprocess.check_output(
                ["git", "-C", workdir, "log", "-1", "--format=%ct", "HEAD"],
                stderr=subprocess.DEVNULL,
                text=True,
            ).strip()
        )
        sub_ts = int(
            subprocess.check_output(
                [
                    "git",
                    "-C",
                    sub_repo,
                    "log",
                    "-1",
                    "--format=%ct",
                    "origin/main",
                ],
                stderr=subprocess.DEVNULL,
                text=True,
            ).strip()
        )
        return (root_ts - sub_ts) > 86400
    except Exception:
        return False


_upstream_only_files_cache = {}


def get_upstream_only_file_filter(repo, change_base=None):
    """Returns a filter for files that only changed upstream in `repo`.

    The returned function `is_upstream_only_file(rel_path)` is True only when
    `rel_path` was modified upstream on `origin/main` since
    `merge-base(HEAD, origin/main)` and was not modified locally in the current
    branch or working tree. This prevents pre-migration dependency labels
    removed or updated by the current change from being resurrected from
    `origin/main`.
    """
    if repo in _upstream_only_files_cache:
        return _upstream_only_files_cache[repo]
    eff_base = (
        change_base
        or os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
        or os.environ.get("PLANTER_CHANGE_BASE", "").strip()
        or "HEAD"
    )
    local_changed = set()
    for cmd in (
        ["git", "-C", repo, "diff", "--name-only", "origin/main...HEAD"],
        ["git", "-C", repo, "diff", "--name-only", eff_base],
        ["git", "-C", repo, "diff", "--name-only", "HEAD"],
        ["git", "-C", repo, "diff", "--cached", "--name-only"],
    ):
        try:
            out = subprocess.check_output(
                cmd, stderr=subprocess.DEVNULL, text=True
            )
            for line in out.splitlines():
                if line.strip():
                    local_changed.add(line.strip())
        except Exception:
            pass
    try:
        up_out = subprocess.check_output(
            ["git", "-C", repo, "diff", "--name-only", "HEAD...origin/main"],
            stderr=subprocess.DEVNULL,
            text=True,
        )
        upstream_only = {
            line.strip() for line in up_out.splitlines() if line.strip()
        } - local_changed

        def fn(rel_p, u=upstream_only):
            return rel_p in u

    except Exception:

        def fn(rel_p, lc=local_changed):
            return rel_p not in lc

    _upstream_only_files_cache[repo] = fn
    return fn


# Collect descendant build files under `pkg_clean` (bounded by `max_depth`) that may
# reference targets in `pkg_clean` via local or parent-relative (`..`) labels.
def _collect_descendant_build_files(workdir, pkg_clean, max_depth=4):
    """Collects build files under `workdir/pkg_clean` that may reference `//pkg_clean`."""
    descendants = set()
    p_clean = (pkg_clean or "").strip("/")
    if not p_clean:
        return descendants
    pkg_dir = os.path.join(workdir, p_clean)
    if not os.path.isdir(pkg_dir):
        return descendants
    skip_dirs = {".git", ".hg", ".jiri_root", "out", "__pycache__"}
    norm_pkg_dir = os.path.normpath(pkg_dir)
    base_depth = p_clean.count("/")
    for dirpath, dirnames, filenames in os.walk(pkg_dir, followlinks=False):
        rel_dir = (
            os.path.relpath(dirpath, workdir).replace("\\", "/").strip("/")
        )
        cur_depth = rel_dir.count("/") - base_depth
        if cur_depth >= max_depth:
            dirnames[:] = []
        else:
            dirnames[:] = [
                d
                for d in dirnames
                if d not in skip_dirs and not d.startswith(".")
            ]
        is_pkg_root = os.path.normpath(dirpath) == norm_pkg_dir
        for fname in filenames:
            if fname not in (
                "BUILD.gn",
                "BUILD.bazel",
                "BUILD",
            ) and not fname.endswith((".gni", ".bzl")):
                continue
            fpath = os.path.join(dirpath, fname)
            if not os.path.isfile(fpath):
                continue
            if is_pkg_root:
                descendants.add(fpath)
                continue
            try:
                with open(fpath, encoding="utf-8", errors="ignore") as f:
                    if ".." in f.read():
                        descendants.add(fpath)
            except OSError:
                continue
    return descendants


def discover_referencing_build_files(
    workdir,
    pkg_list,
    candidate_files=(),
    change_base=None,
    origin_main_sources=None,
    refresh_origin_main=False,
):
    """Batch-discovers all build files mentioning any package in `pkg_list` across all repos."""
    found = {
        os.path.join(workdir, rel)
        for rel in candidate_files
        if os.path.isfile(os.path.join(workdir, rel))
    }
    if not pkg_list:
        return found
    eff_base = (
        change_base
        or os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
        or os.environ.get("PLANTER_CHANGE_BASE", "").strip()
        or "HEAD"
    )
    search_terms = set()
    for p in pkg_list:
        p_clean = p.strip("/")
        if not p_clean:
            continue
        search_terms.add(f"//{p_clean}:")
        search_terms.add(f'//{p_clean}"')
        search_terms.add(f"//{p_clean}(")
        p_parts = [seg for seg in p_clean.split("/") if seg]
        for i in range(1, len(p_parts)):
            rel_p = "../" + "/".join(p_parts[i:])
            search_terms.add(f"{rel_p}:")
            search_terms.add(f'{rel_p}"')
            search_terms.add(f"{rel_p}(")
    if not search_terms:
        return found
    pattern_args = [
        arg for term in sorted(search_terms) for arg in ("-e", term)
    ]
    repos = discover_git_repos(workdir)
    used_git_grep = False
    for repo in repos:
        if not os.path.exists(os.path.join(repo, ".git")):
            continue
        if refresh_origin_main:
            maybe_refresh_repo_origin_main(repo)
        ran, matched = _git_grep_fixed_files(
            repo,
            pattern_args,
            ("*BUILD.gn", "*BUILD.bazel", "*.gni", "*.bzl"),
        )
        if ran:
            used_git_grep = True
        for rel in matched:
            found.add(os.path.join(repo, rel))

        if origin_main_sources is not None:
            # Also search origin/main so callers added upstream in a
            # sub-repository whose working tree is at an older Jiri snapshot
            # are found, excluding files modified locally by the migration
            # change.
            is_upstream_only = get_upstream_only_file_filter(repo, eff_base)
            om_grep_cmd = (
                ["git", "-C", repo, "grep", "-l", "--fixed-strings"]
                + pattern_args
                + [
                    "origin/main",
                    "--",
                    "*BUILD.gn",
                    "*BUILD.bazel",
                    "*.gni",
                    "*.bzl",
                ]
            )
            try:
                om_proc = subprocess.run(
                    om_grep_cmd,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL,
                    text=True,
                )
                if om_proc.returncode == 0:
                    for line in om_proc.stdout.splitlines():
                        s = line.strip()
                        if s.startswith("origin/main:"):
                            rel_line = s[len("origin/main:") :]
                            if not is_upstream_only(rel_line):
                                continue
                            abs_cand = os.path.join(repo, rel_line)
                            origin_main_sources[abs_cand] = (repo, rel_line)
                            found.add(abs_cand)
            except OSError:
                pass

        for diff_cmd in (
            ["git", "-C", repo, "diff", "--name-only", eff_base],
            ["git", "-C", repo, "diff", "--cached", "--name-only"],
            [
                "git",
                "-C",
                repo,
                "ls-files",
                "--others",
                "--exclude-standard",
                "--",
                "*BUILD.bazel",
                "*BUILD.gn",
                "*.gni",
                "*.bzl",
            ],
        ):
            try:
                out = subprocess.check_output(
                    diff_cmd, stderr=subprocess.DEVNULL, text=True
                )
                for line in out.splitlines():
                    rel_line = line.strip()
                    if not rel_line:
                        continue
                    direct_cand = os.path.join(repo, rel_line)
                    if rel_line.endswith(
                        ("BUILD.bazel", "BUILD.gn", ".gni", ".bzl")
                    ) and os.path.isfile(direct_cand):
                        found.add(direct_cand)
                    d = os.path.dirname(rel_line)
                    for bname in ("BUILD.bazel", "BUILD.gn"):
                        cand = (
                            os.path.join(repo, d, bname)
                            if d
                            else os.path.join(repo, bname)
                        )
                        if os.path.isfile(cand):
                            found.add(cand)
            except Exception:
                pass

    if not used_git_grep:
        rg_bin = shutil.which(
            "rg",
            path=os.environ.get("PATH", "")
            + os.pathsep
            + os.path.expanduser("~/.cargo/bin"),
        )
        if rg_bin:
            rg_globs = [
                "-g",
                "*BUILD.gn",
                "-g",
                "*BUILD.bazel",
                "-g",
                "*.gni",
                "-g",
                "*.bzl",
                "-g",
                "!out/**",
            ]
            if ".jiri_root" not in workdir:
                rg_globs.extend(["-g", "!.jiri_root/**"])
            rg_cmd = (
                [
                    rg_bin,
                    "-l",
                    "--no-ignore-parent",
                    "--no-require-git",
                    "--fixed-strings",
                ]
                + rg_globs
                + pattern_args
                + repos
            )
            try:
                proc = subprocess.run(
                    rg_cmd,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL,
                    text=True,
                )
                if proc.returncode in (0, 1):
                    for line in proc.stdout.splitlines():
                        if line.strip():
                            found.add(line.strip())
            except OSError:
                pass

    # Include referencing build files in nested Jiri git sub-repositories (e.g. third_party/).
    found.update(
        grep_subrepo_files(
            workdir,
            pattern_args,
            ("*BUILD.gn", "*BUILD.bazel", "*.gni", "*.bzl"),
        )
    )

    for p in pkg_list:
        p_clean = p.strip("/")
        parts = [seg for seg in p_clean.split("/") if seg]
        for i in range(1, len(parts)):
            anc_gn = os.path.join(workdir, "/".join(parts[:i]), "BUILD.gn")
            if os.path.isfile(anc_gn):
                found.add(anc_gn)
        found.update(_collect_descendant_build_files(workdir, p_clean))
    return found


def _blank_match(m):
    return re.sub(r"[^\n]", " ", m.group(0))


def _blank_spans(text, spans):
    """Replaces `(start_offset, end_offset)` inclusive spans with spaces, preserving offsets."""
    if not spans:
        return text
    merged = []
    for s, e in sorted(spans):
        if merged and s <= merged[-1][1] + 1:
            merged[-1] = (merged[-1][0], max(merged[-1][1], e))
        else:
            merged.append((s, e))
    out = []
    pos = 0
    n = len(text)
    for s, e in merged:
        end = min(n, e + 1)
        if s > pos:
            out.append(text[pos:s])
        if end > s:
            out.append(" " * (end - s))
        pos = max(pos, end)
    if pos < n:
        out.append(text[pos:])
    return "".join(out)


def _blank_non_interp_string_contents(text):
    """Blanks non-interpolated string literal contents so prose/paths never match identifiers."""
    if not text:
        return ""
    out = []
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        if c in ('"', "'"):
            q = c
            out.append(q)
            i += 1
            while i < n:
                sc = text[i]
                if sc == "\\" and i + 1 < n:
                    out.append("  ")
                    i += 2
                    continue
                if sc == q:
                    out.append(q)
                    i += 1
                    break
                if q == '"' and sc == "$" and i + 1 < n:
                    nxt = text[i + 1]
                    if nxt == "{":
                        close_b = text.find("}", i + 2)
                        if close_b != -1:
                            out.append(text[i : close_b + 1])
                            i = close_b + 1
                            continue
                    elif nxt.isalpha() or nxt == "_":
                        m_id = re.match(r"[A-Za-z_]\w*", text[i + 1 :])
                        tok = m_id.group(0)
                        out.append("$" + tok)
                        i += 1 + len(tok)
                        continue
                out.append(" ")
                i += 1
        else:
            out.append(c)
            i += 1
    return "".join(out)


def _uses_any_ident(code, idents):
    """Returns True if `code` references any top-level/interpolated identifier in `idents`."""
    return bool(idents) and any(
        re.search(r"(?<![.\w])" + re.escape(ident) + r"\b", code)
        for ident in idents
    )


def _expand_gn_label_variants(raw_lbl):
    """Returns normalized GN label variants (with and without `:default_target` or toolchain)."""
    s = raw_lbl.strip().strip('"').strip("'")
    if "(" in s:
        s = s.split("(", 1)[0].strip()
    if not s.startswith("//"):
        return {s} if s else set()
    variants = {s}
    pkg_part, sep, tgt_part = s[2:].partition(":")
    pkg_clean = pkg_part.strip("/")
    default_t = os.path.basename(pkg_clean)
    if sep:
        variants.add(f"//{pkg_clean}:{tgt_part}")
        if tgt_part == default_t:
            variants.add(f"//{pkg_clean}")
    else:
        variants.add(f"//{pkg_clean}")
        if default_t:
            variants.add(f"//{pkg_clean}:{default_t}")
    return variants


def _is_gn_label_excluded(raw_lbl, excluded_labels):
    """Returns True if `raw_lbl` matches any entry or package wildcard in `excluded_labels`."""
    if not excluded_labels:
        return False
    if _expand_gn_label_variants(raw_lbl) & excluded_labels:
        return True
    s = raw_lbl.strip().strip('"').strip("'")
    if "(" in s:
        s = s.split("(", 1)[0].strip()
    if s.startswith("//"):
        pkg_clean = s[2:].partition(":")[0].strip("/")
        if (
            f"//{pkg_clean}:*" in excluded_labels
            or f"//{pkg_clean}/*" in excluded_labels
        ):
            return True
    return False


def _extract_excluded_gn_labels(no_comments):
    """Returns frozenset of GN label variants listed in assert_no_deps / _?excluded_* lists."""
    if "excluded_" not in no_comments and "assert_no_deps" not in no_comments:
        return frozenset()
    excluded = set()
    for excl_m in _EXCLUDED_DEP_LIST_RE.finditer(no_comments):
        for raw_excl in re.findall(r'"([^"]+)"', excl_m.group(1)):
            excluded |= _expand_gn_label_variants(raw_excl)
    return frozenset(excluded)


def _blank_inner_group(m):
    return m.group(1) + re.sub(r"[^\n]", " ", m.group(2)) + m.group(3)


# Blank Starlark `.bzl` top-level `visibility(...)` load-visibility calls while
# preserving character offsets and line breaks.
def _strip_bzl_visibility_calls(text):
    if "visibility" not in text:
        return text
    out = []
    pos = 0
    n = len(text)
    for m in _BZL_VISIBILITY_CALL_OPEN_RE.finditer(text):
        if m.start() < pos:
            continue
        open_paren = m.end() - 1
        close_paren = pcl.find_closing_delim(text, open_paren, "(", ")")
        if (
            close_paren <= open_paren
            or close_paren >= n
            or text[close_paren] != ")"
        ):
            continue
        out.append(text[pos : m.start()])
        out.append(re.sub(r"[^\n]", " ", text[m.start() : close_paren + 1]))
        pos = close_paren + 1
    if pos == 0:
        return text
    out.append(text[pos:])
    return "".join(out)


def strip_non_dep_lists(no_comments, is_gn):
    """Replaces non-dependency attributes/constructs with spaces while preserving offsets."""
    stripped = _NON_DEP_LIST_RE.sub(_blank_match, no_comments)
    if not is_gn:
        return _strip_bzl_visibility_calls(stripped)
    stripped = _GN_TARGET_DECL_HEADER_RE.sub(_blank_inner_group, stripped)
    stripped = _GN_SCALAR_NAME_ATTR_RE.sub(_blank_inner_group, stripped)
    stripped = _GN_NON_DEP_VAR_RE.sub(_blank_match, stripped)
    stripped = _GN_MEMBERSHIP_CHECK_RE.sub(_blank_match, stripped)
    for _ in range(3):
        stripped = re.sub(
            r"\bforeach\s*\([^)]*\)\s*\{\s*\}"
            r"|(?<!\belse\s)\bif\s*\([^)]*\)\s*\{\s*\}(?!\s*else\b)",
            _blank_match,
            stripped,
        )
    out = []
    pos = 0
    for m in _BAZEL_TEST_SUITE_OPEN_RE.finditer(stripped):
        start = m.end()
        if start < pos:
            continue
        depth, i = 1, start
        while i < len(stripped) and depth > 0:
            if stripped[i] == "{":
                depth += 1
            elif stripped[i] == "}":
                depth -= 1
            i += 1
        out.append(stripped[pos:start])
        out.append(_SUITE_LIST_RE.sub(_blank_match, stripped[start:i]))
        pos = i
    out.append(stripped[pos:])
    return "".join(out)


def build_file_cache(matched_files, origin_main_sources=None):
    """Reads and strips comments/non-dep lists for all `matched_files`."""
    file_cache = {}
    om_map = origin_main_sources or {}
    for fpath in sorted(set(matched_files)):
        try:
            parts = []
            if os.path.isfile(fpath):
                with open(fpath, encoding="utf-8", errors="ignore") as f:
                    parts.append(f.read())
            om_info = om_map.get(fpath)
            if om_info:
                repo, rel_line = om_info
                try:
                    om_raw = subprocess.check_output(
                        ["git", "-C", repo, "show", f"origin/main:{rel_line}"],
                        stderr=subprocess.DEVNULL,
                        text=True,
                    )
                    if om_raw and (not parts or om_raw != parts[0]):
                        parts.append(om_raw)
                except Exception:
                    pass
            raw = "\n".join(parts)
            if not raw:
                continue
            no_comments = re.sub(r"#[^\n]*", "", raw)
            file_cache[fpath] = (
                no_comments,
                strip_non_dep_lists(
                    no_comments, fpath.endswith((".gn", ".gni"))
                ),
            )
        except Exception:
            pass
    return file_cache


_GN_CONTROL_AND_TARGET_FUNCS = frozenset(
    {
        "if",
        "else",
        "foreach",
        "template",
        "declare_args",
        "assert",
        "not_needed",
        "import",
        "set_defaults",
        "pool",
        "toolchain",
        "target",
        "action",
        "action_foreach",
        "copy",
        "executable",
        "group",
        "loadable_module",
        "shared_library",
        "source_set",
        "static_library",
        "rust_library",
        "rust_proc_macro",
        "rustc_binary",
        "rustc_library",
        "rustc_macro",
        "rustc_test",
        "fidl",
        "fidl_library",
    }
)


def parse_gni_template_blocks(no_comments):
    """Returns {template_name: (start_offset, end_offset, body_str)} for template() blocks."""
    tmpls = {}
    for m in re.finditer(r'\btemplate\(\s*"([^"$]+)"\s*\)\s*\{', no_comments):
        close_idx = pcl.find_closing_delim(no_comments, m.end() - 1, "{", "}")
        tmpls[m.group(1)] = (
            m.start(),
            close_idx,
            no_comments[m.end() : close_idx],
        )
    return tmpls


def _parse_gni_top_vars(text, tmpls=None):
    """Returns `(var_spans, rhs_deps)` for top-level variable assignments outside templates.

    `var_spans`: `{var_name: [(rhs_start, rhs_end), ...]}` in `text` character offsets.
    `rhs_deps`: `{var_name: set_of_referenced_identifiers}` on the RHS of `var_name`.
    """
    top_text = _blank_spans(
        text, [(s, e) for _, (s, e, _) in (tmpls or {}).items()]
    )
    search_top = _blank_non_interp_string_contents(top_text)
    target_block_spans = []
    pos_scan = 0
    n_top = len(search_top)
    for cm in re.finditer(r"(?<![.\w=+\-])\b([A-Za-z_]\w*)\s*\(", search_top):
        if cm.start() < pos_scan:
            continue
        line_start = search_top.rfind("\n", 0, cm.start()) + 1
        if search_top[line_start : cm.start()].rstrip().endswith("="):
            continue
        close_p = pcl.find_closing_delim(search_top, cm.end() - 1, "(", ")")
        j = close_p + 1
        while j < n_top and search_top[j].isspace():
            j += 1
        if j < n_top and search_top[j] == "{":
            close_b = pcl.find_closing_delim(search_top, j, "{", "}")
            if cm.group(1) not in ("if", "foreach", "declare_args"):
                target_block_spans.append((cm.start(), close_b))
                pos_scan = close_b + 1

    var_code = _blank_spans(search_top, target_block_spans)
    var_spans = {}
    rhs_deps = {}
    n = len(var_code)
    scan_pos = 0
    for vm in re.finditer(
        r"(?<![!<>=+\-*/.])\b([A-Za-z_]\w*)\s*(\+?=)(?!=)", var_code
    ):
        if vm.start() < scan_pos:
            continue
        vname = vm.group(1)
        idx = vm.end()
        depth = 0
        last_tok = ""
        rhs_tokens = set()
        while idx < n:
            ch = var_code[idx]
            if ch in " \t\r":
                idx += 1
                continue
            if ch == "\n":
                if depth > 0 or last_tok in (
                    "+",
                    "-",
                    "==",
                    "!=",
                    "<=",
                    ">=",
                    "&&",
                    "||",
                    "!",
                    "=",
                    "+=",
                ):
                    idx += 1
                    continue
                j = idx + 1
                while j < n and var_code[j] in " \t\r":
                    j += 1
                if j < n and var_code[j] in ("+", "-", "&", "|", "=", "!"):
                    idx = j
                    continue
                break
            if ch == "[":
                if depth == 0:
                    close_br = pcl.find_closing_delim(var_code, idx, "[", "]")
                    rhs_tokens.update(
                        re.findall(
                            r"\b([A-Za-z_]\w*)\b", var_code[idx:close_br]
                        )
                    )
                    rhs_tokens.discard(vname)
                    last_tok = "]"
                    idx = close_br + 1
                    continue
                depth += 1
                last_tok = "["
                idx += 1
                continue
            if ch in ("(", "{"):
                depth += 1
                last_tok = ch
                idx += 1
                continue
            if ch in (")", "}", "]"):
                if depth == 0:
                    break
                depth -= 1
                last_tok = ch
                idx += 1
                continue
            if ch.isalpha() or ch == "_":
                m_id = re.match(r"[A-Za-z_]\w*", var_code[idx:])
                ident = m_id.group(0)
                if ident != vname:
                    rhs_tokens.add(ident)
                last_tok = ident
                idx += len(ident)
                continue
            if var_code[idx : idx + 2] in ("==", "!=", "<=", ">=", "&&", "||"):
                last_tok = var_code[idx : idx + 2]
                idx += 2
                continue
            last_tok = ch
            idx += 1
        scan_pos = idx
        if (
            vname not in GN_TARGET_PARAM_VARS
            and vname not in _GN_CONTROL_AND_TARGET_FUNCS
        ):
            var_spans.setdefault(vname, []).append((vm.end(), idx))
            rhs_deps.setdefault(vname, set()).update(rhs_tokens)
    return var_spans, rhs_deps


def _resolve_gni_enclosing_scopes(pos, tmpls, var_spans, rhs_deps):
    """Returns `(frozenset(enc_tmpls), frozenset(enc_vars))` for match offset `pos` in a `.gni`."""
    direct_tmpls = {t for t, (s, e, _) in tmpls.items() if s <= pos <= e}
    direct_vars = {
        v
        for v, spans in var_spans.items()
        if any(s <= pos <= e for s, e in spans)
    }
    enc_vars = set(direct_vars)
    changed = True
    while changed:
        changed = False
        for v, deps in rhs_deps.items():
            if v not in enc_vars and (deps & enc_vars):
                enc_vars.add(v)
                changed = True

    enc_tmpls = set(direct_tmpls)
    if enc_vars:
        for t, (_, _, tbody) in tmpls.items():
            if t not in enc_tmpls:
                tbody_code = _blank_non_interp_string_contents(
                    strip_non_dep_lists(tbody, True)
                )
                if _uses_any_ident(tbody_code, enc_vars):
                    enc_tmpls.add(t)

    changed = True
    while changed:
        changed = False
        for t, (_, _, tbody) in tmpls.items():
            if t not in enc_tmpls and any(
                re.search(r"\b" + re.escape(c) + r"\s*\(", tbody)
                for c in enc_tmpls
            ):
                enc_tmpls.add(t)
                changed = True

    return frozenset(enc_tmpls), frozenset(enc_vars)


def _propagate_gni_downstream_scopes(
    imp_text, imp_dir, target_gni_rel, active_tmpls, active_vars
):
    """Computes `(top_direct_use, next_active_tmpls, next_active_vars)` when `imp_text` imports `target_gni_rel`."""
    cand_tmpls = parse_gni_template_blocks(imp_text)
    imp_stripped = strip_non_dep_lists(imp_text, True)
    imp_code = _blank_non_interp_string_contents(imp_stripped)
    cand_vars, cand_rhs = _parse_gni_top_vars(imp_stripped, cand_tmpls)

    top_level_import = False
    importing_tmpls = set()
    for m_imp in GN_IMPORT_RE.finditer(imp_text):
        imp_p = m_imp.group(1)
        resolved_p = (
            imp_p[2:].strip("/")
            if imp_p.startswith("//")
            else os.path.normpath(os.path.join(imp_dir, imp_p)).strip("/")
        )
        if resolved_p != target_gni_rel:
            continue
        enc_imp_t = {
            t for t, (s, e, _) in cand_tmpls.items() if s <= m_imp.start() <= e
        }
        if enc_imp_t:
            importing_tmpls |= enc_imp_t
        else:
            top_level_import = True

    cand_top_code = _blank_spans(
        imp_code, [(s, e) for _, (s, e, _) in cand_tmpls.items()]
    )
    cand_non_var_code = _blank_spans(
        cand_top_code,
        [sp for spans in cand_vars.values() for sp in spans],
    )
    top_direct_use = top_level_import and (
        (
            bool(active_tmpls)
            and any(
                re.search(r"\b" + re.escape(t) + r"\s*\(", cand_non_var_code)
                for t in active_tmpls
            )
        )
        or (
            bool(active_vars)
            and _uses_any_ident(cand_non_var_code, active_vars)
        )
    )
    if top_direct_use:
        return True, None, None

    wanted = set(active_tmpls or ()) | set(active_vars or ())
    next_vars = set()
    if top_level_import:
        next_vars = {
            vn
            for vn, spans in cand_vars.items()
            if any(_uses_any_ident(imp_code[vs:ve], wanted) for vs, ve in spans)
        }
        changed_v = True
        while changed_v:
            changed_v = False
            for vn, deps in cand_rhs.items():
                if vn not in next_vars and (deps & next_vars):
                    next_vars.add(vn)
                    changed_v = True

    wanted_in_tmpl = wanted | next_vars
    cand_tmpl_pool = cand_tmpls.keys() if top_level_import else importing_tmpls
    wrappers = set()
    for t in cand_tmpl_pool:
        if t in cand_tmpls:
            tbody = cand_tmpls[t][2]
            tbody_code = _blank_non_interp_string_contents(
                strip_non_dep_lists(tbody, True)
            )
            if _uses_any_ident(tbody_code, wanted_in_tmpl) or (
                active_tmpls
                and any(
                    re.search(r"\b" + re.escape(c) + r"\s*\(", tbody_code)
                    for c in active_tmpls
                )
            ):
                wrappers.add(t)

    changed_t = True
    while changed_t:
        changed_t = False
        for t, (_, _, tbody) in cand_tmpls.items():
            if t not in wrappers and any(
                re.search(r"\b" + re.escape(c) + r"\s*\(", tbody)
                for c in wrappers
            ):
                wrappers.add(t)
                changed_t = True

    if top_level_import:
        next_active_tmpls = (
            frozenset(set(active_tmpls or ()) | wrappers)
            if (active_tmpls or wrappers)
            else None
        )
        next_active_vars = (
            frozenset(set(active_vars or ()) | next_vars)
            if (active_vars or next_vars)
            else None
        )
    else:
        next_active_tmpls = frozenset(wrappers) if wrappers else None
        next_active_vars = None

    return False, next_active_tmpls, next_active_vars


def _gni_basename_importers(workdir, basename, grep_cache):
    if basename in grep_cache:
        return grep_cache[basename]
    hits = sorted(
        grep_checkout_files(workdir, ["-e", basename], ("*BUILD.gn", "*.gni"))
    )
    grep_cache[basename] = hits
    return hits


def _raw_gni_importers(
    workdir,
    gni_rel,
    active_tmpls=None,
    active_vars=None,
    depth=0,
    importer_cache=None,
    grep_cache=None,
):
    if importer_cache is None:
        importer_cache = {}
    if grep_cache is None:
        grep_cache = {}
    cache_key = (gni_rel, active_tmpls, active_vars)
    if cache_key in importer_cache:
        return importer_cache[cache_key]
    importer_cache[cache_key] = (set(), {})
    if depth > 3:
        return set(), {}
    importers = set()
    excl_by_pkg = {}
    for imp_abs in _gni_basename_importers(
        workdir, os.path.basename(gni_rel), grep_cache
    ):
        imp_rel = os.path.relpath(imp_abs, workdir).strip("/")
        if imp_rel == gni_rel or is_visibility_allowlist_file(imp_rel):
            continue
        try:
            with open(imp_abs, encoding="utf-8", errors="ignore") as f:
                imp_text = re.sub(r"#[^\n]*", "", f.read())
        except OSError:
            continue
        imp_dir = os.path.dirname(imp_rel).strip("/")
        imports_target = any(
            (
                path[2:].strip("/")
                if path.startswith("//")
                else os.path.normpath(os.path.join(imp_dir, path)).strip("/")
            )
            == gni_rel
            for path in GN_IMPORT_RE.findall(imp_text)
        )
        if not imports_target:
            continue
        file_excl = _extract_excluded_gn_labels(imp_text)
        if imp_rel.endswith(".gni"):
            if active_tmpls is None and active_vars is None:
                sub_imps, sub_excl = _raw_gni_importers(
                    workdir,
                    imp_rel,
                    active_tmpls=None,
                    active_vars=None,
                    depth=depth + 1,
                    importer_cache=importer_cache,
                    grep_cache=grep_cache,
                )
            else:
                (
                    top_direct_use,
                    next_active_tmpls,
                    next_active_vars,
                ) = _propagate_gni_downstream_scopes(
                    imp_text, imp_dir, gni_rel, active_tmpls, active_vars
                )
                if top_direct_use:
                    sub_imps, sub_excl = _raw_gni_importers(
                        workdir,
                        imp_rel,
                        active_tmpls=None,
                        active_vars=None,
                        depth=depth + 1,
                        importer_cache=importer_cache,
                        grep_cache=grep_cache,
                    )
                elif (
                    next_active_tmpls is not None
                    or next_active_vars is not None
                ):
                    sub_imps, sub_excl = _raw_gni_importers(
                        workdir,
                        imp_rel,
                        active_tmpls=next_active_tmpls,
                        active_vars=next_active_vars,
                        depth=depth + 1,
                        importer_cache=importer_cache,
                        grep_cache=grep_cache,
                    )
                else:
                    sub_imps, sub_excl = set(), {}
            importers |= sub_imps
            for p in sub_imps:
                merged_e = sub_excl.get(p, frozenset()) | file_excl
                if merged_e:
                    excl_by_pkg[p] = excl_by_pkg.get(p, frozenset()) | merged_e
        else:
            matched_pkg = False
            if active_tmpls is None and active_vars is None:
                matched_pkg = True
            else:
                imp_code = _blank_non_interp_string_contents(
                    strip_non_dep_lists(imp_text, True)
                )
                tmpl_match = bool(active_tmpls) and any(
                    re.search(r"\b" + re.escape(t) + r"\s*\(", imp_code)
                    for t in active_tmpls
                )
                var_match = bool(active_vars) and _uses_any_ident(
                    imp_code, active_vars
                )
                if tmpl_match or var_match:
                    matched_pkg = True
            if matched_pkg:
                importers.add(imp_dir)
                if file_excl:
                    excl_by_pkg[imp_dir] = (
                        excl_by_pkg.get(imp_dir, frozenset()) | file_excl
                    )
    res = (importers, excl_by_pkg)
    importer_cache[cache_key] = res
    return res


def gni_importer_pkgs(
    workdir,
    gni_rel,
    match_pos=None,
    gni_no_comments=None,
    active_tmpls=None,
    active_vars=None,
    depth=0,
    importer_cache=None,
    grep_cache=None,
    target_label=None,
):
    """Returns packages whose BUILD.gn imports `gni_rel` and uses any enclosing template/variable."""
    if importer_cache is None:
        importer_cache = {}
    if grep_cache is None:
        grep_cache = {}
    if (
        active_tmpls is None
        and active_vars is None
        and match_pos is not None
        and gni_no_comments
    ):
        tmpls = parse_gni_template_blocks(gni_no_comments)
        var_spans, rhs_deps = _parse_gni_top_vars(gni_no_comments, tmpls)
        enc_tmpls, enc_vars = _resolve_gni_enclosing_scopes(
            match_pos, tmpls, var_spans, rhs_deps
        )
        if enc_tmpls:
            active_tmpls = enc_tmpls
        if enc_vars:
            active_vars = enc_vars
    importers, excl_by_pkg = _raw_gni_importers(
        workdir,
        gni_rel,
        active_tmpls=active_tmpls,
        active_vars=active_vars,
        depth=depth,
        importer_cache=importer_cache,
        grep_cache=grep_cache,
    )
    if not target_label or not excl_by_pkg:
        return set(importers)
    return {
        p
        for p in importers
        if not _is_gn_label_excluded(target_label, excl_by_pkg.get(p))
    }


def resolve_in_tree_bzl_path(workdir, raw_label, cur_pkg):
    s = (raw_label or "").strip()
    if s.startswith("@@//"):
        s = s[2:]
    elif s.startswith("@//"):
        s = s[1:]
    if s.startswith("@"):
        return None
    if s.startswith("//"):
        lpkg, sep, lfile = s[2:].partition(":")
        bzl_rel = (
            f"{lpkg.strip('/')}/{lfile.lstrip('/')}".strip("/")
            if sep
            else lpkg.strip("/")
        )
    elif s.startswith(":"):
        bzl_rel = (
            f"{cur_pkg}/{s[1:].lstrip('/')}".strip("/")
            if cur_pkg
            else s[1:].lstrip("/")
        )
    else:
        return None
    if not bzl_rel.endswith(".bzl") or not os.path.isfile(
        os.path.join(workdir, bzl_rel)
    ):
        return None
    return bzl_rel


def get_bzl_symbolic_macro_pkgs(workdir, bzl_rel, visiting=None, cache=None):
    if cache is not None and bzl_rel in cache:
        return cache[bzl_rel]
    active = set() if visiting is None else set(visiting)
    if bzl_rel in active:
        return frozenset()
    active.add(bzl_rel)
    try:
        with open(os.path.join(workdir, bzl_rel), encoding="utf-8") as f:
            bzl_tree = ast.parse(f.read(), filename=bzl_rel)
    except Exception:
        if cache is not None:
            cache[bzl_rel] = frozenset()
        return frozenset()
    cur_pkg = os.path.dirname(bzl_rel).strip("/")
    pkgs = set()
    for node in ast.walk(bzl_tree):
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name):
            if node.func.id == "macro" and cur_pkg:
                pkgs.add(cur_pkg)
            elif (
                node.func.id == "load"
                and node.args
                and isinstance(node.args[0], ast.Constant)
                and isinstance(node.args[0].value, str)
            ):
                sub_bzl = resolve_in_tree_bzl_path(
                    workdir, node.args[0].value, cur_pkg
                )
                if sub_bzl:
                    pkgs.update(
                        get_bzl_symbolic_macro_pkgs(
                            workdir, sub_bzl, active, cache=cache
                        )
                    )
    frozen = frozenset(pkgs)
    if visiting is None and cache is not None:
        cache[bzl_rel] = frozen
    return frozen


def _collect_ast_strings(node, var_table, depth=0):
    if node is None or depth > 5:
        return []
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return [node.value]
    if isinstance(node, ast.Name) and node.id in var_table:
        return _collect_ast_strings(var_table[node.id], var_table, depth + 1)
    if isinstance(node, (ast.List, ast.Tuple, ast.Set)):
        res = []
        for elt in node.elts:
            res.extend(_collect_ast_strings(elt, var_table, depth + 1))
        return res
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        return _collect_ast_strings(
            node.left, var_table, depth + 1
        ) + _collect_ast_strings(node.right, var_table, depth + 1)
    return []


def compute_symbolic_macro_caller_pkgs(
    workdir, tree, var_table, pkg_path, bzl_cache=None
):
    """Maps same-package targets passed into a loaded Bazel 8 symbolic macro to the macro definition package(s)."""
    loaded_sym_macros = {}
    for st in tree.body:
        if not (isinstance(st, ast.Expr) and isinstance(st.value, ast.Call)):
            continue
        call = st.value
        if not (
            isinstance(call.func, ast.Name)
            and call.func.id == "load"
            and call.args
        ):
            continue
        if not (
            isinstance(call.args[0], ast.Constant)
            and isinstance(call.args[0].value, str)
        ):
            continue
        bzl_rel = resolve_in_tree_bzl_path(
            workdir, call.args[0].value, pkg_path
        )
        if not bzl_rel:
            continue
        macro_pkgs = get_bzl_symbolic_macro_pkgs(
            workdir, bzl_rel, cache=bzl_cache
        )
        if not macro_pkgs:
            continue
        for arg in call.args[1:]:
            if isinstance(arg, ast.Constant) and isinstance(arg.value, str):
                loaded_sym_macros[arg.value] = macro_pkgs
        for kw in call.keywords:
            if kw.arg:
                loaded_sym_macros[kw.arg] = macro_pkgs
    if not loaded_sym_macros:
        return {}
    label_to_target = {}
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        tname = next(
            (
                kw.value.value
                for kw in node.keywords
                if kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ),
            None,
        )
        if not tname:
            continue
        label_to_target[tname] = tname
        for kw in node.keywords:
            if kw.arg in ("outs", "out"):
                for out_str in _collect_ast_strings(kw.value, var_table):
                    clean_out = out_str.strip().lstrip(":")
                    if clean_out:
                        label_to_target[clean_out] = tname
    sym_rdeps = {}
    pkg_prefix = f"//{pkg_path}:" if pkg_path else "//:"
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        fn = node.func.id if isinstance(node.func, ast.Name) else ""
        macro_pkgs = loaded_sym_macros.get(fn)
        if not macro_pkgs:
            continue
        caller_tname = next(
            (
                kw.value.value
                for kw in node.keywords
                if kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ),
            None,
        )
        for kw in node.keywords:
            if kw.arg in ("name", "visibility"):
                continue
            for raw_s in _collect_ast_strings(kw.value, var_table):
                s = raw_s.strip()
                ref_name = (
                    s[1:]
                    if s.startswith(":")
                    else s[len(pkg_prefix) :]
                    if s.startswith(pkg_prefix)
                    else s
                    if ("/" not in s and ":" not in s and s in label_to_target)
                    else None
                )
                owner = label_to_target.get(ref_name) if ref_name else None
                if owner and owner != caller_tname:
                    sym_rdeps.setdefault(owner, set()).update(macro_pkgs)
    return sym_rdeps


def is_idk_generated_ref(sub, owner, idk_targets):
    """Whether `sub` names an IDK atom target generated for the idk_* Bazel target `owner`."""
    return (
        bool(owner)
        and owner in idk_targets
        and sub != owner
        and sub.startswith(owner + "_")
        and (sub.endswith(("_sdk", "_idk")) or "_sdk_" in sub or "_idk_" in sub)
    )


def owning_bazel_target(
    sub,
    bazel_targets,
    default_target="",
    non_gn_synced_targets=(),
    test_rule_targets=(),
    shard_targets=(),
):
    """Maps a referenced label name to the Bazel target that defines or generates it."""
    if sub in bazel_targets:
        return sub
    # Match component manifest shard labels when either side omits or includes '.cml'.
    if sub.endswith(".cml") and sub[: -len(".cml")] in bazel_targets:
        return sub[: -len(".cml")]
    if f"{sub}.cml" in bazel_targets:
        return f"{sub}.cml"
    norm_sub = sub.replace("-", "_")
    for t in bazel_targets:
        if t.replace("-", "_") == norm_sub:
            return t
    best = None
    for t in bazel_targets:
        norm_t = t.replace("-", "_")
        if (sub.startswith(t + "_") or norm_sub.startswith(norm_t + "_")) and (
            best is None or len(t) > len(best)
        ):
            best = t
    if best is not None:
        return best
    if default_target and sub == default_target:
        primary = [
            t
            for t in bazel_targets
            if t not in non_gn_synced_targets
            and t not in test_rule_targets
            and t not in shard_targets
            and t != "headers"
        ]
        if len(primary) == 1:
            return primary[0]
    return None


def is_gn_only_target_ref(
    rel,
    caller_pkg,
    sub,
    owner,
    bazel_targets,
    is_pkg_target,
    non_gn_synced_targets,
    gn_nonconvertible_targets,
):
    if not rel.endswith((".gn", ".gni")):
        return False
    if sub in non_gn_synced_targets or sub in gn_nonconvertible_targets:
        return True
    if owner in non_gn_synced_targets or owner in gn_nonconvertible_targets:
        return True
    if is_pkg_target and not caller_pkg.startswith(
        ("bundles/assembly", "build/images")
    ):
        return True
    if owner is None and bazel_targets and not is_pkg_target:
        return True
    return False


def extract_gn_forwarding_groups(
    gn_text, bazel_targets, non_gn_synced_targets, package_targets
):
    """Maps non-testonly GN forwarding group('<g>') targets above the sentinel to the Bazel targets they forward."""
    eligible = [
        t
        for t in bazel_targets
        if t not in non_gn_synced_targets and t not in package_targets
    ]
    if not eligible:
        return {}
    no_comments = re.sub(r"#[^\n]*", "", gn_text)
    forwarding = {}
    for m in re.finditer(r'\bgroup\(\s*"([^"$]+)"\s*\)\s*\{', no_comments):
        gname = m.group(1)
        if gname in ("tests", "benchmarks") or gname in bazel_targets:
            continue
        close_idx = pcl.find_closing_delim(no_comments, m.end() - 1, "{", "}")
        gbody = no_comments[m.end() : close_idx]
        if re.search(r"\btestonly\s*=\s*true\b", gbody):
            continue
        forwarded = [
            bt
            for bt in eligible
            if re.search(r'":' + re.escape(bt) + r'(?:\([^)]*\))?"', gbody)
        ]
        if forwarded:
            forwarding[gname] = forwarded
    return forwarding


def extract_bazel_var_table(tree):
    """Extracts top-level variable name -> AST expression bindings from a BUILD.bazel AST."""
    var_table = {}
    for node in tree.body:
        if isinstance(node, ast.Assign):
            for t in node.targets:
                if isinstance(t, ast.Name):
                    var_table[t.id] = node.value
        elif (
            isinstance(node, ast.AugAssign)
            and isinstance(node.op, ast.Add)
            and isinstance(node.target, ast.Name)
        ):
            prev = var_table.get(node.target.id)
            var_table[node.target.id] = (
                ast.BinOp(left=prev, op=ast.Add(), right=node.value)
                if prev is not None
                else node.value
            )
    return var_table


def parse_package_bazel_targets(tree, src_lines):
    """Extracts target sets, variable table, and alias map from a parsed BUILD.bazel AST."""
    var_table = extract_bazel_var_table(tree)
    bazel_targets = []
    package_targets = set()
    non_gn_synced_targets = set()
    test_rule_targets = set()
    private_test_targets = set()
    testonly_targets = set()
    shard_targets = set()
    idk_targets = set()
    bazel2gn_skipped_targets = set()
    alias_map = {}

    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        func = (
            node.func.id
            if isinstance(node.func, ast.Name)
            else (
                node.func.attr if isinstance(node.func, ast.Attribute) else ""
            )
        )
        tname = None
        actual = None
        is_test_package = False
        is_testonly = False
        has_sdk_category = False
        for kw in node.keywords:
            if (
                kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                tname = kw.value.value
            elif (
                kw.arg == "actual"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                actual = kw.value.value
            elif kw.arg == "test_components":
                is_test_package = True
            elif kw.arg == "testonly":
                if (
                    isinstance(kw.value, ast.Constant)
                    and kw.value.value is True
                ) or (
                    isinstance(kw.value, ast.Name)
                    and kw.value.id in ("True", "true")
                ):
                    is_testonly = True
            elif kw.arg == "sdk_category" and not (
                isinstance(kw.value, ast.Constant)
                and kw.value.value == "excluded"
            ):
                has_sdk_category = True
        if tname:
            bazel_targets.append(tname)
            if is_testonly:
                testonly_targets.add(tname)
            if func in SHARD_RULES:
                shard_targets.add(tname)
            if func in (
                "fuzzer_package",
                "fx_package",
                "fuchsia_package",
                "fx_unittest_package",
            ):
                package_targets.add(tname)
            if func in BAZEL_GN_SYNCED_TEST_RULES:
                test_rule_targets.add(tname)
            if is_private_only_test_rule(func):
                private_test_targets.add(tname)
                test_rule_targets.add(tname)
            if func in BAZEL_NON_GN_SYNCED_RULES:
                non_gn_synced_targets.add(tname)
                test_rule_targets.add(tname)
            if func == "fx_package" and is_test_package:
                test_rule_targets.add(tname)
            if func == "fx_component_manifest" and is_testonly:
                test_rule_targets.add(tname)
            if func.startswith("idk_") or (
                func == "fidl_library" and has_sdk_category
            ):
                idk_targets.add(tname)
            if has_bazel2gn_skip_comment(src_lines, node.lineno):
                bazel2gn_skipped_targets.add(tname)
                if func not in ("fx_package", "fuchsia_package"):
                    non_gn_synced_targets.add(tname)
            if func == "alias" and actual and actual.startswith(":"):
                alias_map[tname] = actual[1:]

    return {
        "var_table": var_table,
        "bazel_targets": bazel_targets,
        "package_targets": package_targets,
        "non_gn_synced_targets": non_gn_synced_targets,
        "test_rule_targets": test_rule_targets,
        "private_test_targets": private_test_targets,
        "testonly_targets": testonly_targets,
        "shard_targets": shard_targets,
        "idk_targets": idk_targets,
        "bazel2gn_skipped_targets": bazel2gn_skipped_targets,
        "alias_map": alias_map,
    }


# Return target names declared with cml_shard or expect_includes in BUILD.gn.
def get_gn_shard_targets(workdir, pkg_path):
    pkg_norm = (pkg_path or "").strip("/")
    gn_file = os.path.join(workdir, pkg_norm, "BUILD.gn")
    if not os.path.isfile(gn_file):
        return set()
    try:
        with open(gn_file, encoding="utf-8", errors="ignore") as f:
            gn_clean = re.sub(r"#[^\n]*", "", f.read())
    except OSError:
        return set()
    return {
        m.group(1)
        for m in re.finditer(
            r'^\s*(?:cml_shard|expect_includes)\(\s*"([^"$]+)"\s*\)',
            gn_clean,
            flags=re.MULTILINE,
        )
    }


# Collect Bazel targets whose absolute GN labels are hard-coded inside exported (non-`_`)
# `template(...)` blocks of non-vendor, non-verification `.gni` files. GN evaluates visibility
# against the invoking `BUILD.gn`'s package, so callers anywhere in the repository that import
# the `.gni` template need visibility to these targets.
def _collect_gni_template_injected_targets(
    gni_template_map,
    bazel_targets,
    default_target,
    non_gn_synced_targets,
    test_rule_targets,
    shard_targets,
    idk_targets,
    gn_only_targets,
    gn_nonconvertible_targets,
    gn_forwarding_groups,
):
    injected = set()
    for gni_lbl, (
        _t_names,
        _v_names,
        scoped_matches,
    ) in gni_template_map.items():
        g_rel = (
            gni_lbl[2:].strip("/")
            if gni_lbl.startswith("//")
            else gni_lbl.strip("/")
        )
        if is_any_vendor_pkg(g_rel) or "verification" in os.path.basename(
            g_rel
        ):
            continue
        for enc_tmpls, _enc_vars, m_obj in scoped_matches:
            # In GN, `_`-prefixed template names are private to the defining `.gni` file.
            if not any(not t.startswith("_") for t in enc_tmpls):
                continue
            # Ignore label removals such as `deps -= [ "//pkg:target" ]`.
            prefix_ctx = m_obj.string[
                max(0, m_obj.start() - 1000) : m_obj.start()
            ]
            if re.search(r"-=\s*(?:\[[^\]]*)?$", prefix_ctx):
                continue
            sub = m_obj.group(1) or default_target
            if (
                sub in ("__pkg__", "__subpackages__")
                or sub in gn_forwarding_groups
            ):
                continue
            owner = owning_bazel_target(
                sub,
                bazel_targets,
                default_target,
                non_gn_synced_targets,
                test_rule_targets,
                shard_targets=shard_targets,
            )
            if (
                owner is None
                and sub == default_target
                and len(bazel_targets) == 1
            ):
                owner = bazel_targets[0]
            if owner is None or is_idk_generated_ref(sub, owner, idk_targets):
                continue
            if sub in gn_only_targets and sub not in bazel_targets:
                continue
            if (
                sub in non_gn_synced_targets
                or sub in gn_nonconvertible_targets
                or owner in non_gn_synced_targets
                or owner in gn_nonconvertible_targets
            ):
                continue
            injected.add(owner)
    return injected


# Replace GN string literal contents with spaces of equal length so bracket,
# brace, and identifier scans preserve exact offsets without matching inside
# quoted strings.
def _blank_gn_string_contents(text):
    return re.sub(
        r'"(?:\\.|[^"\\])*"',
        lambda m: '"' + (" " * (len(m.group(0)) - 2)) + '"',
        text,
    )


# Parse GN `foreach(iter_var, list_expr) { body }` blocks once per build file so
# bare package labels in list variables can be mapped accurately to subtargets.
def _parse_gn_foreach_context(text):
    blanked = _blank_gn_string_contents(text)
    foreach_blocks = []
    for fm in re.finditer(r"\bforeach\s*(\()\s*([A-Za-z_]\w*)\s*,", blanked):
        open_paren = fm.start(1)
        iter_var = fm.group(2)
        close_paren = pcl.find_closing_delim(blanked, open_paren, "(", ")")
        if close_paren >= len(blanked):
            continue
        m_brace = re.match(r"\s*\{", blanked[close_paren + 1 :])
        if not m_brace:
            continue
        open_brace = close_paren + 1 + m_brace.end() - 1
        close_brace = pcl.find_closing_delim(blanked, open_brace, "{", "}")
        if close_brace >= len(blanked):
            continue
        list_expr_start = fm.end()
        list_expr_blanked = blanked[list_expr_start:close_paren]
        body_raw = text[open_brace + 1 : close_brace]
        body_blanked = blanked[open_brace + 1 : close_brace]
        iv = re.escape(iter_var)
        subs = list(
            dict.fromkeys(
                re.findall(
                    r'"(?:\$'
                    + iv
                    + r"|\$\{"
                    + iv
                    + r'\}):([A-Za-z0-9_.+/-]+)(?:\([^)]*\))?"',
                    body_raw,
                )
            )
        )
        has_bare_use = bool(
            re.search(
                r'"(?:\$' + iv + r"|\$\{" + iv + r'\})(?:\([^)]*\))?"',
                body_raw,
            )
            or re.search(
                r"(?:[\[,]\s*|(?:\+?=)\s*)\b" + iv + r"\b\s*(?:[\],]|$)",
                body_blanked,
                re.M,
            )
        )
        foreach_blocks.append(
            (
                iter_var,
                list_expr_start,
                close_paren,
                list_expr_blanked,
                subs,
                has_bare_use,
            )
        )
    return blanked, foreach_blocks


# Return True when GN list variable `var_name` is referenced directly outside
# its own assignments, `foreach` list headers, field accesses, `defined(...)`,
# and equality comparisons.
def _gn_var_has_direct_use(blanked, foreach_blocks, var_name):
    header_spans = [(fe[1], fe[2]) for fe in foreach_blocks]
    for occ in re.finditer(r"\b" + re.escape(var_name) + r"\b", blanked):
        start, end = occ.start(), occ.end()
        if any(hs <= start < he for hs, he in header_spans):
            continue
        if start > 0 and blanked[start - 1] == ".":
            continue
        if re.search(r"\bdefined\s*\(\s*$", blanked[:start]):
            continue
        if re.match(r"\s*(?:\+|-)?=(?!=)", blanked[end:]):
            continue
        if re.match(r"\s*[!=]=", blanked[end:]):
            continue
        if re.search(r"[!=]=\s*$", blanked[:start]):
            continue
        return True
    return False


# Resolve subtarget names for a GN list variable `var_name` using `foreach`
# interpolations and direct uses in `ctx`.
def _resolve_gn_var_subs(ctx, var_name, default_target):
    blanked, foreach_blocks = ctx
    matched_subs = []
    has_bare = False
    found_foreach = False
    var_re = re.compile(r"\b" + re.escape(var_name) + r"\b")
    for _, _, _, list_expr_blanked, subs, has_bare_use in foreach_blocks:
        if not var_re.search(list_expr_blanked):
            continue
        found_foreach = True
        for s in subs:
            if s not in matched_subs:
                matched_subs.append(s)
        if has_bare_use:
            has_bare = True
    if not found_foreach:
        return [default_target]
    if (
        has_bare
        or not matched_subs
        or _gn_var_has_direct_use(blanked, foreach_blocks, var_name)
    ):
        if default_target not in matched_subs:
            matched_subs.append(default_target)
    return matched_subs


# Find the index of the `[` opening the list literal immediately enclosing `pos`.
def _find_enclosing_gn_list_open(blanked, pos):
    bracket_depth = 0
    brace_depth = 0
    for idx in range(pos - 1, -1, -1):
        ch = blanked[idx]
        if ch == "}":
            brace_depth += 1
        elif ch == "{":
            if brace_depth == 0:
                return -1
            brace_depth -= 1
        elif ch == "]":
            bracket_depth += 1
        elif ch == "[":
            if bracket_depth == 0 and brace_depth == 0:
                return idx
            if bracket_depth > 0:
                bracket_depth -= 1
    return -1


# Expand a bare GN package label match (no explicit `:target` suffix) into the
# target name(s) it actually references, preserving `default_target` whenever
# the label (or its enclosing list variable) is used directly in addition to
# any `foreach` `:subtarget` interpolation.
def _expand_gn_bare_label_subs(text, ctx, pos, default_target):
    blanked, foreach_blocks = ctx
    for _, list_start, list_end, _, subs, has_bare_use in foreach_blocks:
        if list_start <= pos < list_end:
            out = list(subs)
            if (has_bare_use or not out) and default_target not in out:
                out.append(default_target)
            return out
    open_bracket = _find_enclosing_gn_list_open(blanked, pos)
    if open_bracket >= 0:
        m_lhs = re.search(
            r"([A-Za-z_]\w*)\s*(?:\+|-)?=\s*(?:[^;{}\n]*\+\s*)?$",
            blanked[:open_bracket],
        )
        if m_lhs:
            lhs_var = m_lhs.group(1)
            if lhs_var in GN_TARGET_PARAM_VARS:
                return [default_target]
            return _resolve_gn_var_subs(ctx, lhs_var, default_target)
        return [default_target]
    m_scalar = re.search(r"([A-Za-z_]\w*)\s*=\s*$", blanked[:pos])
    if m_scalar:
        scalar_var = m_scalar.group(1)
        if scalar_var not in GN_TARGET_PARAM_VARS:
            sv = re.escape(scalar_var)
            scalar_subs = list(
                dict.fromkeys(
                    re.findall(
                        r'"(?:\$'
                        + sv
                        + r"|\$\{"
                        + sv
                        + r'\}):([A-Za-z0-9_.+/-]+)(?:\([^)]*\))?"',
                        text,
                    )
                )
            )
            if scalar_subs:
                has_bare_scalar = bool(
                    re.search(
                        r'"(?:\$' + sv + r"|\$\{" + sv + r'\})(?:\([^)]*\))?"',
                        text,
                    )
                    or _gn_var_has_direct_use(
                        blanked, foreach_blocks, scalar_var
                    )
                )
                if has_bare_scalar and default_target not in scalar_subs:
                    scalar_subs.append(default_target)
                return scalar_subs
    return [default_target]


def compute_package_rdeps(
    workdir,
    pkg_path,
    bazel_targets,
    package_targets,
    non_gn_synced_targets,
    alias_map,
    orig_gn_vis_map=None,
    test_rule_targets=(),
    idk_targets=(),
    file_cache=None,
    origin_main_sources=None,
    target_dir="",
    excluded_gn_only_out=None,
    importer_cache=None,
    grep_cache=None,
    shard_targets=(),
    private_test_targets=(),
    gni_template_injected_targets_out=None,
):
    """Computes package-level and per-target reverse dependencies across the checkout."""
    pkg_norm = (pkg_path or "").strip("/")
    default_target = os.path.basename(pkg_norm)
    gn_file = os.path.join(workdir, pkg_norm, "BUILD.gn")
    gn_only_targets = {"tests", "benchmarks"}
    gn_nonconvertible_targets = {"tests", "benchmarks"}
    gn_forwarding_groups = {}

    if os.path.isfile(gn_file):
        try:
            with open(gn_file, encoding="utf-8", errors="ignore") as f:
                gn_src = f.read()
            local_convertible_tmpls = set()
            for tm in re.finditer(
                r'\btemplate\(\s*"([^"$]+)"\s*\)\s*\{', gn_src
            ):
                close_idx = pcl.find_closing_delim(
                    gn_src, tm.end() - 1, "{", "}"
                )
                tbody_loc = gn_src[tm.end() : close_idx]
                if any(
                    re.search(r"\b" + re.escape(ct) + r"\s*\(", tbody_loc)
                    for ct in CONVERTIBLE_GN_TEMPLATES
                ):
                    local_convertible_tmpls.add(tm.group(1))
            all_convertible_tmpls = (
                CONVERTIBLE_GN_TEMPLATES | local_convertible_tmpls
            )
            for m in re.finditer(
                r'^\s*([a-zA-Z0-9_]+)\(\s*"([^"]+)"\s*\)',
                gn_src,
                flags=re.MULTILINE,
            ):
                if m.group(1) in GN_PACKAGE_TEMPLATES:
                    package_targets.add(m.group(2))
            if bazel_targets:
                has_sent = pcl.has_sentinel(gn_src)
                above_sentinel, below_sentinel = pcl.split_sentinel(gn_src)
                gn_forwarding_groups = extract_gn_forwarding_groups(
                    above_sentinel,
                    bazel_targets,
                    non_gn_synced_targets,
                    package_targets,
                )
                above_clean = re.sub(r"#[^\n]*", "", above_sentinel)
                below_clean = re.sub(r"#[^\n]*", "", below_sentinel)
                below_synced_targets = {
                    m.group(2)
                    for m in re.finditer(
                        r'^\s*([a-zA-Z0-9_]+)\(\s*"([^"]+)"\s*\)',
                        below_clean,
                        flags=re.MULTILINE,
                    )
                    if m.group(2) in bazel_targets
                }
                above_defined_targets = set()
                for m in re.finditer(
                    r'^\s*([a-zA-Z0-9_]+)\(\s*"([^"]+)"\s*\)',
                    above_clean,
                    flags=re.MULTILINE,
                ):
                    tmpl, t = m.group(1), m.group(2)
                    if tmpl == "template" or t in gn_forwarding_groups:
                        continue
                    above_defined_targets.add(t)
                    if t not in bazel_targets:
                        gn_only_targets.add(t)
                    is_unmigrated_dep_target = (
                        not has_sent
                        and target_dir
                        and pkg_norm != target_dir
                        and t not in bazel_targets
                    )
                    if (
                        tmpl not in all_convertible_tmpls
                        and (
                            t not in bazel_targets
                            or t in ("tests", "benchmarks")
                            or tmpl == "bazel_test_suite"
                        )
                    ) or is_unmigrated_dep_target:
                        gn_nonconvertible_targets.add(t)
                non_gn_synced_targets.difference_update(below_synced_targets)
                package_targets.difference_update(below_synced_targets)
                # When a Bazel target named "tests" or "benchmarks" is synced below
                # the sentinel (e.g. fx_package(name = "tests") generating
                # fuchsia_test_package("tests")) and not defined above the sentinel,
                # treat GN callers of :<name> as true rdeps rather than GN-only refs.
                synced_only_targets = (
                    below_synced_targets - above_defined_targets
                )
                gn_only_targets.difference_update(synced_only_targets)
                gn_nonconvertible_targets.difference_update(synced_only_targets)
            else:
                for m in re.finditer(
                    r'^\s*([a-zA-Z0-9_]+)\(\s*"([^"]+)"\s*\)',
                    gn_src,
                    flags=re.MULTILINE,
                ):
                    tmpl, t = m.group(1), m.group(2)
                    if tmpl in all_convertible_tmpls and t not in bazel_targets:
                        bazel_targets.append(t)
                gn_forwarding_groups = extract_gn_forwarding_groups(
                    gn_src,
                    bazel_targets,
                    non_gn_synced_targets,
                    package_targets,
                )
                for m in re.finditer(
                    r'^\s*([a-zA-Z0-9_]+)\(\s*"([^"]+)"\s*\)',
                    gn_src,
                    flags=re.MULTILINE,
                ):
                    tmpl, t = m.group(1), m.group(2)
                    if (
                        tmpl != "template"
                        and t not in gn_forwarding_groups
                        and tmpl not in all_convertible_tmpls
                        and t not in bazel_targets
                    ):
                        gn_only_targets.add(t)
                        gn_nonconvertible_targets.add(t)
        except Exception:
            pass

    if file_cache is None:
        if origin_main_sources is None:
            origin_main_sources = {}
        matched = discover_referencing_build_files(
            workdir, [pkg_norm], origin_main_sources=origin_main_sources
        )
        file_cache = build_file_cache(matched, origin_main_sources)
    elif origin_main_sources is None:
        origin_main_sources = {}

    if importer_cache is None:
        importer_cache = {}
    if grep_cache is None:
        grep_cache = {}

    # Bazel target names may contain `/` and `+` (e.g. cml_shard(name = "meta/foo.shard")).
    abs_label_re = re.compile(
        r'"//'
        + re.escape(pkg_norm)
        + r'(?::([A-Za-z0-9_.+/-]+))?(?:\([^)]*\))?"'
    )
    true_rdep_packages = set()
    visibility_only_packages = set()
    gn_only_ref_packages = set()
    per_target_rdeps = {t: set() for t in bazel_targets}
    per_target_direct_rdeps = {t: {} for t in bazel_targets}
    has_macro_injected_rdeps = False

    def collect_gni_template_matches(label_re):
        out = {}
        pkg_prefix = f"//{pkg_norm}"
        for fp, (_, strp) in list(file_cache.items()):
            if pkg_prefix not in strp:
                continue
            g_rel = os.path.relpath(fp, workdir).replace("\\", "/").strip("/")
            if (
                not g_rel.endswith(".gni")
                or is_visibility_allowlist_file(g_rel)
                or g_rel == "build/fuzzing/fuzzer_packages.gni"
            ):
                continue
            m_list = list(label_re.finditer(strp))
            if not m_list:
                continue
            tmpls = parse_gni_template_blocks(strp)
            var_spans, rhs_deps = _parse_gni_top_vars(strp, tmpls)
            v_names = set(var_spans.keys())
            scoped_matches = [
                (
                    *_resolve_gni_enclosing_scopes(
                        m_obj.start(), tmpls, var_spans, rhs_deps
                    ),
                    m_obj,
                )
                for m_obj in m_list
            ]
            if tmpls or v_names or scoped_matches:
                out[f"//{g_rel}"] = (set(tmpls.keys()), v_names, scoped_matches)
        if out:
            gni_pat_args = [arg for lbl in sorted(out) for arg in ("-e", lbl)]
            for repo in discover_git_repos(workdir):
                if not os.path.exists(os.path.join(repo, ".git")):
                    continue
                is_upstream_only = get_upstream_only_file_filter(repo)
                _, wt_matched = _git_grep_fixed_files(
                    repo, gni_pat_args, ("*BUILD.gn", "*.gni")
                )
                om_lines = []
                try:
                    proc = subprocess.run(
                        ["git", "-C", repo, "grep", "-l", "--fixed-strings"]
                        + gni_pat_args
                        + ["origin/main", "--", "*BUILD.gn", "*.gni"],
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.DEVNULL,
                        text=True,
                    )
                    om_lines = proc.stdout.splitlines()
                except Exception:
                    pass
                for lines, is_om in (
                    (sorted(wt_matched), False),
                    (om_lines, True),
                ):
                    try:
                        for line in lines:
                            s = line.strip()
                            if not s:
                                continue
                            if is_om and s.startswith("origin/main:"):
                                rel_l = s[len("origin/main:") :]
                                if not is_upstream_only(rel_l):
                                    continue
                                abs_c = os.path.join(repo, rel_l)
                                origin_main_sources[abs_c] = (repo, rel_l)
                            else:
                                abs_c = os.path.join(repo, s)
                            if abs_c not in file_cache:
                                parts_c = []
                                if os.path.isfile(abs_c):
                                    with open(
                                        abs_c,
                                        encoding="utf-8",
                                        errors="ignore",
                                    ) as cf:
                                        parts_c.append(cf.read())
                                om_i = origin_main_sources.get(abs_c)
                                if om_i:
                                    try:
                                        om_r = subprocess.check_output(
                                            [
                                                "git",
                                                "-C",
                                                om_i[0],
                                                "show",
                                                f"origin/main:{om_i[1]}",
                                            ],
                                            stderr=subprocess.DEVNULL,
                                            text=True,
                                        )
                                        if om_r and (
                                            not parts_c or om_r != parts_c[0]
                                        ):
                                            parts_c.append(om_r)
                                    except Exception:
                                        pass
                                raw_c = "\n".join(parts_c)
                                if raw_c:
                                    nc = re.sub(r"#[^\n]*", "", raw_c)
                                    file_cache[abs_c] = (
                                        nc,
                                        strip_non_dep_lists(nc, True),
                                    )
                    except Exception:
                        pass
            for abs_c in sorted(
                grep_subrepo_files(
                    workdir, gni_pat_args, ("*BUILD.gn", "*.gni")
                )
            ):
                if abs_c in file_cache or not os.path.isfile(abs_c):
                    continue
                try:
                    with open(abs_c, encoding="utf-8", errors="ignore") as cf:
                        raw_c = cf.read()
                    if raw_c:
                        nc = re.sub(r"#[^\n]*", "", raw_c)
                        file_cache[abs_c] = (nc, strip_non_dep_lists(nc, True))
                except OSError:
                    pass
        return out

    gni_template_map = collect_gni_template_matches(abs_label_re)
    if gni_template_injected_targets_out is not None:
        gni_template_injected_targets_out.update(
            _collect_gni_template_injected_targets(
                gni_template_map,
                bazel_targets,
                default_target,
                non_gn_synced_targets,
                test_rule_targets,
                shard_targets,
                idk_targets,
                gn_only_targets,
                gn_nonconvertible_targets,
                gn_forwarding_groups,
            )
        )

    # Iterate through all build files (BUILD.gn, BUILD.bazel, *.gni, *.bzl) across the
    # repository that were pre-matched in `file_cache` as referencing `//{pkg_norm}`.
    # For each candidate referencing file `fpath`:
    #   - `rel`: Path of the referencing file relative to the checkout root.
    #   - `caller_pkg`: Directory/package path containing the referencing file (i.e. the
    #     referencing consumer or dependent package).
    # We inspect whether `fpath` contains actual target dependencies (in `stripped`, where
    # visibility and package list declarations have been removed) to distinguish true
    # reverse dependencies from comment-only or visibility-only references.
    for fpath, (no_comments, stripped) in file_cache.items():
        rel = os.path.relpath(fpath, workdir)
        caller_pkg = os.path.dirname(rel).strip("/")
        if caller_pkg == pkg_norm:
            continue

        # Only GN/GNI files resolve cross-package labels via directory-relative paths
        # (e.g. "tests" or "../sub:target"); Bazel cross-package labels always start
        # with "//" (matched by `abs_label_re`), whereas bare strings in BUILD.bazel
        # name local targets/files or attributes such as `name = "tests"`.
        rel_sub = None
        if rel.endswith((".gn", ".gni")) and pkg_norm:
            if not caller_pkg:
                rel_sub = pkg_norm
            elif pkg_norm.startswith(caller_pkg + "/"):
                rel_sub = pkg_norm[len(caller_pkg) + 1 :]
            else:
                try:
                    if os.path.commonpath([pkg_norm, caller_pkg]):
                        cand_rel = os.path.relpath(pkg_norm, caller_pkg)
                        if (
                            cand_rel
                            and cand_rel != "."
                            and not cand_rel.startswith("../../..")
                        ):
                            rel_sub = cand_rel
                except ValueError:
                    pass
        if (
            f"//{pkg_norm}" not in no_comments
            and (not rel_sub or rel_sub not in no_comments)
            and not any(g_lbl in no_comments for g_lbl in gni_template_map)
        ):
            continue

        rel_label_re = (
            re.compile(
                r'"(?:\./)?'
                + re.escape(rel_sub)
                + r'(?::([A-Za-z0-9_.+/-]+))?(?:\([^)]*\))?"'
            )
            if rel_sub
            else None
        )

        if is_visibility_allowlist_file(rel):
            if abs_label_re.search(no_comments) or (
                rel_label_re and rel_label_re.search(no_comments)
            ):
                visibility_only_packages.add(caller_pkg)
            continue

        excluded_labels = set()
        if rel.endswith((".gn", ".gni")):
            for excl_m in _EXCLUDED_DEP_LIST_RE.finditer(no_comments):
                for raw_excl in re.findall(r'"([^"]+)"', excl_m.group(1)):
                    excluded_labels |= _expand_gn_label_variants(raw_excl)

        gni_call_matches = []
        gni_call_trigger = {}
        if rel.endswith((".gn", ".gni")) and gni_template_map:
            rel_dir = os.path.dirname(rel).strip("/")
            imported_gni_lbls = {
                "//" + imp_p[2:].strip("/")
                if imp_p.startswith("//")
                else "//"
                + os.path.normpath(os.path.join(rel_dir, imp_p)).strip("/")
                for imp_p in GN_IMPORT_RE.findall(stripped)
            }
            stripped_code = _blank_non_interp_string_contents(stripped)
            for gni_lbl, (
                t_names,
                v_names,
                scoped_matches,
            ) in gni_template_map.items():
                if gni_lbl not in imported_gni_lbls:
                    continue
                used_top_vars = {
                    vn for vn in v_names if _uses_any_ident(stripped_code, {vn})
                }
                called_tmpls = {
                    tn
                    for tn in t_names
                    if re.search(
                        r"\b" + re.escape(tn) + r"\s*\(", stripped_code
                    )
                }
                for enc_tmpls, enc_vars, m_obj in scoped_matches:
                    matched_tmpls = enc_tmpls & called_tmpls
                    matched_vars = enc_vars & used_top_vars
                    if not (matched_tmpls or matched_vars):
                        continue
                    if _is_gn_label_excluded(m_obj.group(0), excluded_labels):
                        continue
                    gni_call_matches.append(m_obj)
                    gni_call_trigger[id(m_obj)] = (
                        gni_lbl[2:].strip("/"),
                        frozenset(matched_tmpls),
                        frozenset(matched_vars),
                    )

        all_matches = (
            list(abs_label_re.finditer(no_comments))
            + (list(rel_label_re.finditer(no_comments)) if rel_label_re else [])
            + gni_call_matches
        )
        if not all_matches:
            continue

        # Exclude Bazel `:__pkg__` and `:__subpackages__` package-group specifiers,
        # which only appear in visibility/allowlist lists and never name dependency targets.
        raw_dep_matches = (
            list(abs_label_re.finditer(stripped))
            + (list(rel_label_re.finditer(stripped)) if rel_label_re else [])
            + gni_call_matches
        )
        dep_matches = [
            m
            for m in raw_dep_matches
            if m.group(1) not in ("__pkg__", "__subpackages__")
        ]
        if not dep_matches:
            visibility_only_packages.add(caller_pkg)
            continue

        is_gn_file = rel.endswith((".gn", ".gni"))
        gn_foreach_ctx = (
            _parse_gn_foreach_context(stripped) if is_gn_file else None
        )
        gni_foreach_ctx_cache = {}
        expanded_subs = []
        for m in dep_matches:
            if m.group(1):
                expanded_subs.append((m.group(1), m))
            elif is_gn_file:
                trig = gni_call_trigger.get(id(m))
                if trig and trig[2]:
                    subs_for_m = []
                    for v_name in sorted(trig[2]):
                        for s in _resolve_gn_var_subs(
                            gn_foreach_ctx, v_name, default_target
                        ):
                            if s not in subs_for_m:
                                subs_for_m.append(s)
                elif m.string is stripped:
                    subs_for_m = _expand_gn_bare_label_subs(
                        stripped, gn_foreach_ctx, m.start(), default_target
                    )
                else:
                    src_key = id(m.string)
                    if src_key not in gni_foreach_ctx_cache:
                        gni_foreach_ctx_cache[
                            src_key
                        ] = _parse_gn_foreach_context(m.string)
                    subs_for_m = _expand_gn_bare_label_subs(
                        m.string,
                        gni_foreach_ctx_cache[src_key],
                        m.start(),
                        default_target,
                    )
                for isub in subs_for_m:
                    expanded_subs.append((isub, m))
            else:
                expanded_subs.append((default_target, m))

        for sub, m in expanded_subs:
            norm_caller = (
                "bundles/assembly"
                if (
                    caller_pkg == "bundles/assembly"
                    or caller_pkg.startswith("bundles/assembly/")
                )
                else caller_pkg
            )
            if sub in gn_forwarding_groups:
                true_rdep_packages.add(norm_caller)
                for bt in gn_forwarding_groups[sub]:
                    per_target_rdeps[bt].add(norm_caller)
                continue
            is_pkg_target = sub in package_targets or (
                sub == default_target
                and len(bazel_targets) == 1
                and bazel_targets[0] in package_targets
            )
            owner = owning_bazel_target(
                sub,
                bazel_targets,
                default_target,
                non_gn_synced_targets,
                test_rule_targets,
                shard_targets=shard_targets,
            )
            if (
                owner is None
                and sub == default_target
                and len(bazel_targets) == 1
            ):
                owner = bazel_targets[0]
            # Keep Bazel callers of macro-generated `<owner>_<suffix>` sub-targets even when
            # `BUILD.gn` retains a same-named GN bridge target above the sentinel.
            if (
                sub in gn_only_targets
                and sub not in bazel_targets
                and (rel.endswith((".gn", ".gni")) or owner is None)
            ):
                if excluded_gn_only_out is not None:
                    excluded_gn_only_out.add(f"//{caller_pkg} (:{sub})")
                gn_only_ref_packages.add(caller_pkg)
                continue
            if is_idk_generated_ref(sub, owner, idk_targets):
                continue
            if is_gn_only_target_ref(
                rel,
                caller_pkg,
                sub,
                owner,
                bazel_targets,
                is_pkg_target,
                non_gn_synced_targets,
                gn_nonconvertible_targets,
            ):
                if excluded_gn_only_out is not None:
                    excluded_gn_only_out.add(f"//{caller_pkg} (:{sub})")
                gn_only_ref_packages.add(caller_pkg)
                continue
            # Discoverable Bazel test rules/macros (such as `fuzzer_package()`,
            # `fx_test()`, `fx_unittest_package()`, and `host_*_test()`) must stay
            # private per shac's `bazel_no_test_visibility`. When synced to GN via
            # `bazel2gn`, omitting `visibility` leaves the generated GN target
            # unrestricted, so GN-only callers never require Bazel visibility.
            if rel.endswith((".gn", ".gni")) and (
                sub in private_test_targets or owner in private_test_targets
            ):
                if excluded_gn_only_out is not None:
                    excluded_gn_only_out.add(f"//{caller_pkg} (:{sub})")
                gn_only_ref_packages.add(caller_pkg)
                continue
            # `caller_pkg` is the package directory of the referencing build file.
            # If the referencing file lives directly in a top-level SDK allowlist package
            # ("build/sdk" or "sdk/fidl"), it references this target as part of an IDK
            # collection allowlist or group (e.g. partner_idk_versioned_shared_libraries).
            # Bazel IDK atom rules and GN templates automatically inject visibility to these
            # top-level collection targets, so the migrated target does not need to explicitly
            # grant them visibility in BUILD.bazel. Similarly,
            # `build/fuzzing/fuzzer_packages.gni` lists GN `fuchsia_fuzzer_package`
            # `<name>_package` targets for ClusterFuzz assembly overrides evaluated in
            # `//build/assembly/overrides:*`, to which `fuchsia_fuzzer_package.gni` already
            # grants visibility automatically. Classifying them as `gn_only_ref_packages`
            # prevents the audit and rdep discovery from expecting redundant visibility entries.
            # Note: This only checks exact top-level package roots; legitimate library consumers
            # in subdirectories (such as "sdk/lib/..." or "sdk/fidl/...") are NOT excluded and
            # are tracked as true reverse dependencies.
            if (
                caller_pkg in ("build/sdk", "sdk/fidl")
                or rel.replace("\\", "/").strip("/")
                == "build/fuzzing/fuzzer_packages.gni"
            ):
                if excluded_gn_only_out is not None:
                    excluded_gn_only_out.add(f"//{caller_pkg} (:{sub})")
                gn_only_ref_packages.add(caller_pkg)
                continue
            if rel.endswith(".gni") and id(m) in gni_call_trigger:
                src_gni_rel, trig_tmpls, trig_vars = gni_call_trigger[id(m)]
                (
                    top_direct_use,
                    next_active_tmpls,
                    next_active_vars,
                ) = _propagate_gni_downstream_scopes(
                    no_comments,
                    caller_pkg,
                    src_gni_rel,
                    trig_tmpls or None,
                    trig_vars or None,
                )
                propagates_downstream = (
                    top_direct_use
                    or next_active_tmpls is not None
                    or next_active_vars is not None
                )
            else:
                top_direct_use = False
                next_active_tmpls = None
                next_active_vars = None
                propagates_downstream = True
            if (
                caller_pkg.startswith("build/")
                and (rel.endswith(".bzl") or rel.endswith(".gni"))
                and "verification" not in os.path.basename(rel)
                and propagates_downstream
            ):
                has_macro_injected_rdeps = True

            if (
                rel.endswith(".gni")
                and not caller_pkg.startswith("build/")
                and propagates_downstream
            ):
                if id(m) in gni_call_trigger:
                    gni_importers = gni_importer_pkgs(
                        workdir,
                        rel,
                        active_tmpls=(
                            None if top_direct_use else next_active_tmpls
                        ),
                        active_vars=(
                            None if top_direct_use else next_active_vars
                        ),
                        importer_cache=importer_cache,
                        grep_cache=grep_cache,
                        target_label=m.group(0),
                    )
                else:
                    gni_importers = gni_importer_pkgs(
                        workdir,
                        rel,
                        match_pos=m.start(),
                        gni_no_comments=no_comments,
                        importer_cache=importer_cache,
                        grep_cache=grep_cache,
                        target_label=m.group(0),
                    )
            else:
                gni_importers = set()

            has_non_test_bazel_targets = any(
                t not in test_rule_targets for t in bazel_targets
            )
            is_test_only_owner = (
                owner is not None
                and owner in test_rule_targets
                and has_non_test_bazel_targets
            )
            if rel.endswith(".gni") and not caller_pkg.startswith("build/"):
                if gni_importers and norm_caller and norm_caller != pkg_norm:
                    if not is_test_only_owner:
                        true_rdep_packages.add(norm_caller)
                    if owner is not None:
                        per_target_rdeps[owner].add(norm_caller)
                callers = sorted(gni_importers - {pkg_norm})
            elif not propagates_downstream:
                callers = []
            else:
                callers = (
                    sorted(gni_importers - {pkg_norm})
                    if gni_importers
                    else [norm_caller]
                )
            for caller in callers:
                if not is_test_only_owner:
                    true_rdep_packages.add(caller)
                if owner is None:
                    continue
                per_target_rdeps[owner].add(caller)
                if gni_importers:
                    per_target_direct_rdeps[owner].setdefault(
                        caller, set()
                    ).add("gn")
                elif os.path.basename(rel) in ("BUILD.gn", "BUILD.bazel"):
                    kind_bs = "gn" if rel.endswith(".gn") else "bazel"
                    per_target_direct_rdeps[owner].setdefault(
                        caller_pkg, set()
                    ).add(kind_bs)

    for alias_name, actual_name in alias_map.items():
        if alias_name in per_target_rdeps and actual_name in per_target_rdeps:
            combined = (
                per_target_rdeps[alias_name] | per_target_rdeps[actual_name]
            )
            per_target_rdeps[alias_name] = set(combined)
            if not orig_gn_vis_map or actual_name not in orig_gn_vis_map:
                per_target_rdeps[actual_name] = set(combined)

    all_target_rdeps = set(true_rdep_packages)
    for t_set in per_target_rdeps.values():
        all_target_rdeps.update(t_set)
    visibility_only_packages -= all_target_rdeps
    gn_only_ref_packages -= true_rdep_packages
    return (
        true_rdep_packages,
        per_target_rdeps,
        per_target_direct_rdeps,
        visibility_only_packages,
        gn_only_ref_packages,
        has_macro_injected_rdeps,
    )


def extract_list_entries(expr, var_table, default_lineno):
    """Extracts [(string_value, lineno), ...] from a Bazel AST list expression."""
    if isinstance(expr, ast.List):
        return [
            (elt.value, getattr(elt, "lineno", default_lineno))
            for elt in expr.elts
            if isinstance(elt, ast.Constant) and isinstance(elt.value, str)
        ]
    if isinstance(expr, ast.Name) and expr.id in var_table:
        return extract_list_entries(
            var_table[expr.id], var_table, default_lineno
        )
    if isinstance(expr, ast.BinOp) and isinstance(expr.op, ast.Add):
        left = extract_list_entries(expr.left, var_table, default_lineno)
        right = extract_list_entries(expr.right, var_table, default_lineno)
        if left is not None and right is not None:
            return left + right
    return None


def get_preexisting_vis_info(workdir, rel_path, change_base="HEAD"):
    """Returns (vis_strings, no_vis_targets, has_pkg_default_vis) from change_base."""
    git_root, repo_prefix = pcl.resolve_git_context(
        workdir, target_dirs=[os.path.dirname(rel_path)] if rel_path else None
    )
    repo_rel = pcl.to_repo_path(rel_path, repo_prefix)
    if not repo_rel:
        return set(), set(), False
    wt_diff = False
    try:
        wt_out = subprocess.check_output(
            [
                "git",
                "-C",
                git_root,
                "diff",
                "--name-only",
                "HEAD",
                "--",
                repo_rel,
            ],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
        wt_diff = bool(wt_out)
    except Exception:
        pass
    refs = (
        ["HEAD~1"]
        if (change_base == "HEAD" and not wt_diff)
        else [change_base, "HEAD~1"]
    )
    for ref in dict.fromkeys(refs):
        try:
            prev_src = subprocess.check_output(
                ["git", "-C", git_root, "show", f"{ref}:{repo_rel}"],
                stderr=subprocess.DEVNULL,
                text=True,
            )
            prev_tree = ast.parse(prev_src, filename=rel_path)
            prev_var_table = extract_bazel_var_table(prev_tree)
            vis_vals, no_vis_targets, has_pkg_default_vis = set(), set(), False
            for node in ast.walk(prev_tree):
                if not isinstance(node, ast.Call):
                    continue
                func_name = (
                    node.func.id
                    if isinstance(node.func, ast.Name)
                    else (
                        node.func.attr
                        if isinstance(node.func, ast.Attribute)
                        else ""
                    )
                )
                if func_name == "package":
                    if any(
                        kw.arg == "default_visibility" for kw in node.keywords
                    ):
                        has_pkg_default_vis = True
                    continue
                if func_name == "exports_files":
                    continue
                tname, has_vis = None, False
                for kw in node.keywords:
                    if (
                        kw.arg == "name"
                        and isinstance(kw.value, ast.Constant)
                        and isinstance(kw.value.value, str)
                    ):
                        tname = kw.value.value
                    elif kw.arg == "visibility":
                        has_vis = True
                        vis_entries = extract_list_entries(
                            kw.value, prev_var_table, getattr(kw, "lineno", 1)
                        )
                        if vis_entries is not None:
                            for val, _ in vis_entries:
                                vis_vals.add(val)
                if tname and not has_vis:
                    no_vis_targets.add(tname)
            return vis_vals, no_vis_targets, has_pkg_default_vis
        except Exception:
            continue
    return set(), set(), False


def find_planter_bin():
    """Locates the active planter executable on disk without scanning unrelated /proc processes."""

    def valid_exe(path):
        return bool(path) and os.path.isfile(path) and os.access(path, os.X_OK)

    env_bin = os.environ.get("PLANTER_BIN", "").strip()
    if env_bin:
        resolved = env_bin if "/" in env_bin else (shutil.which(env_bin) or "")
        if valid_exe(resolved):
            return os.path.abspath(resolved)

    pid = os.getppid()
    visited = set()
    while pid > 1 and pid not in visited:
        visited.add(pid)
        next_pid = 0
        try:
            with open(f"/proc/{pid}/comm", encoding="utf-8") as cf:
                is_planter = cf.read().strip() == "planter"
            if is_planter:
                try:
                    with open(f"/proc/{pid}/cmdline", "rb") as cmdf:
                        parts = [p for p in cmdf.read().split(b"\x00") if p]
                    if b"diff" not in parts[1:]:
                        target = os.readlink(f"/proc/{pid}/exe")
                        if target.endswith(" (deleted)"):
                            target = target[: -len(" (deleted)")]
                        if valid_exe(target):
                            return target
                except OSError:
                    pass
            with open(f"/proc/{pid}/status", encoding="utf-8") as sf:
                for line in sf:
                    if line.startswith("PPid:"):
                        next_pid = int(line.split()[1])
                        break
        except (OSError, ValueError):
            break
        pid = next_pid

    which_bin = shutil.which("planter")
    if valid_exe(which_bin):
        return os.path.abspath(which_bin)

    for cand in (
        os.path.expanduser("~/.local/bin/planter"),
        os.path.expanduser("~/go/bin/planter"),
    ):
        if valid_exe(cand):
            return cand
    return None
