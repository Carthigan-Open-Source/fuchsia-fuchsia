#!/usr/bin/env bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

set -uo pipefail

# Runs the deterministic checks of checks/manifest.json the way planter runs them
# after the coder reports: same scripts, arguments, environment, order, JSON
# parsing, severity normalization and de-duplication.
#
# Usage: run_checks.sh [--skip-build] [--only NAME[,NAME...]] [--json] [--list] [DIR...]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="${PLANTER_PROJECT_DIR:-$(dirname "$SCRIPT_DIR")}"

python3 - "$PROJECT_DIR" "$@" <<'PYEOF'
import ast
import atexit
from concurrent.futures import ThreadPoolExecutor
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time

USAGE = """\
usage: run_checks.sh [--skip-build] [--only NAME[,NAME...]] [--json] [--list] [DIR...]

Runs the checks in checks/manifest.json the way planter runs them after the
coder reports. Exits 1 if any ERROR or WARNING finding would send the change
back, 0 otherwise.

  --skip-build  set PLANTER_SKIP_BUILD=1 so build_verification does not build
  --only NAMES  run only these checks (comma-separated, repeatable)
  --json        print all findings as one JSON array instead of a report
  --list        list the checks and exit
  DIR...        target directories (default: $PLANTER_TARGET_DIRS)"""

SERIAL_BUILD_CHECKS = ("build_verification", "tests_json_parity")
# Must match planter's upload gate (mergeReviewDiffFindings): only visibility_narrowed
# honors check waivers. Listing other review_diff categories here hides blocking
# diffengine findings during coder runs that planter's upload gate still rejects.
WAIVABLE_REVIEW_DIFF_CATEGORIES = {"visibility_narrowed"}

sys.stdout.reconfigure(errors="replace")
sys.stderr.reconfigure(errors="replace")


def log(msg):
    print(f"[run_checks] {msg}", file=sys.stderr, flush=True)


def die(msg, show_usage=False):
    suffix = f"\n\n{USAGE}" if show_usage else ""
    print(f"run_checks: {msg}{suffix}", file=sys.stderr)
    sys.exit(2)


project_dir = os.path.abspath(sys.argv[1])
alt_root = os.path.join(project_dir, "machinery")
mroot = (
    alt_root
    if os.path.isdir(alt_root)
    and not os.path.islink(alt_root)
    and os.path.exists(os.path.join(alt_root, "prompts", "coder.md"))
    and not os.path.exists(os.path.join(project_dir, "prompts", "coder.md"))
    else project_dir
)

sys.path.insert(0, os.path.join(mroot, "checks"))
import planter_check_lib as pcl
import rdeps_lib as rl

skip_build = as_json = list_only = False
only, dir_args, args, i = [], [], sys.argv[2:], 0
while i < len(args):
    a = args[i]
    if a in ("-h", "--help"):
        print(USAGE)
        sys.exit(0)
    elif a == "--skip-build":
        skip_build = True
    elif a == "--json":
        as_json = True
    elif a == "--list":
        list_only = True
    elif a == "--only" or a.startswith("--only="):
        if a == "--only":
            i += 1
            if i >= len(args):
                die("--only needs a comma-separated list of check names", True)
            value = args[i]
        else:
            value = a[len("--only="):]
        names = [n.strip() for n in value.split(",") if n.strip()]
        if not names:
            die("--only needs a comma-separated list of check names", True)
        only.extend(names)
    elif a == "--":
        dir_args.extend(args[i + 1:])
        break
    elif a.startswith("-"):
        die(f"unknown option {a}", True)
    else:
        dir_args.append(a)
    i += 1

manifest_path = os.path.join(mroot, "checks", "manifest.json")
try:
    specs = pcl.load_check_manifest(manifest_path)
except ValueError as e:
    die(f"cannot parse {manifest_path} (planter would fail the same way): {e}")
if specs is None:
    log(f"no readable {manifest_path}; planter runs no checks")
    specs = []

if list_only:
    for s in specs:
        print(f"{s['name']}{'' if s['enabled'] else ' [disabled]'}: {s['description']}")
    sys.exit(0)

enabled = [s for s in specs if s["enabled"]]
disabled = [s for s in specs if not s["enabled"]]
if only:
    known = {s["name"] for s in specs} | {"review_diff"}
    unknown = [n for n in only if n not in known]
    if unknown:
        die(f"unknown check(s): {', '.join(unknown)}; checks: {', '.join(s['name'] for s in specs)}, review_diff", True)
    wanted = set(only)
    enabled = [s for s in enabled if s["name"] in wanted]
    disabled = [s for s in disabled if s["name"] in wanted]

# Target directory arguments may be whitespace- or comma-delimited; order is preserved.
workdir = os.environ.get("PLANTER_WORKDIR", "") or os.getcwd()
if dir_args:
    target_dirs = pcl.parse_target_dirs(" ".join(dir_args), workdir)
else:
    target_dirs = pcl.parse_target_dirs(os.environ.get("PLANTER_TARGET_DIRS", ""), workdir)
    if not target_dirs and os.environ.get("PLANTER_TARGET_DIR", "").strip():
        target_dirs = pcl.parse_target_dirs(os.environ["PLANTER_TARGET_DIR"], workdir)

# Fetch origin/main at most once up front, then export PLANTER_SKIP_FETCH=1 to all checks.
allow_origin_fetch = os.environ.get("PLANTER_SKIP_FETCH", "").strip() in ("", "0")
if allow_origin_fetch:
    for repo in rl.discover_git_repos(workdir):
        rl.maybe_refresh_repo_origin_main(repo)
os.environ["PLANTER_SKIP_FETCH"] = "1"

# Preserve the caller's raw PLANTER_CHANGE_BASE before resolving PLANTER_RESOLVED_CHANGE_BASE
# so child checks can detect premature pre-upload Git commits when PLANTER_CHANGE_BASE=HEAD.
os.environ.setdefault("PLANTER_ORIG_CHANGE_BASE", os.environ.get("PLANTER_CHANGE_BASE", ""))
os.environ["PLANTER_IN_RUN_CHECKS"] = "1"

# Resolve PLANTER_RESOLVED_CHANGE_BASE and PLANTER_CHANGED_FILES once up front.
change_base = pcl.resolve_change_base(workdir, target_dirs=target_dirs)
resolved_changed_files = pcl.changed_files(
    workdir, change_base, target_dirs=target_dirs
)
os.environ["PLANTER_RESOLVED_CHANGE_BASE"] = change_base
os.environ["PLANTER_CHANGED_FILES"] = "\n".join(resolved_changed_files)

signal.signal(signal.SIGTERM, lambda signum, _frame: sys.exit(128 + signum))


def execute(cmd, cwd, env, label):
    return pcl.execute_subprocess(cmd, cwd, env, label=label, log_fn=log)


_precomputed_diff_findings = None
macro_dispute_items = []
verified_diff_fp_ids = set()

# Detect Starlark macro and GN label-normalization false positives in review_diff findings.
# Known GN -> Bazel Starlark macro attribute renames that bazel2gn maps back to GN.
MACRO_ATTR_EQUIVALENTS = {
    "api": ("api_file_path",),
    "args": ("test_args",),
    "args_source_root": ("args_crate_root",),
    "args_sources": ("args_srcs",),
    "cm_label": ("compiled_manifest", "cm_label"),
    "extra_args": ("test_args", "args"),
    "features": ("crate_features",),
    "inputs": ("compile_data",),
    "libraries": ("deps",),
    "library_deps": ("deps",),
    "log_settings": ("max_log_severity",),
    "main_source": ("main", "srcs"),
    "max_severity": ("max_log_severity",),
    "output_name": (
        "output_name",
        "binary_name",
        "idk_name",
        "crate_name",
        "gn_output_name",
    ),
    "public": ("hdrs",),
    "rustenv": ("rustc_env",),
    "rustflags": ("rustc_flags",),
    "sdk_area": ("api_area",),
    "sdk_category": ("sdk_category", "category"),
    "sdk_name": ("idk_name",),
    "sdk_target_name": ("sdk_target_name", "idk_name"),
    "source_root": ("crate_root",),
    "sources": ("srcs",),
    "test_specs": ("environments", "max_log_severity"),
}

# Bazel test rules/macros that are implicitly `testonly = True` (excluding
# `host_py_test`, whose inner `py_binary` inherits `**kwargs` without setting
# `testonly = True`, and `host_test_data_files`, which is a plain rule).
IMPLICIT_TESTONLY_BAZEL_RULES = (
    pcl.BAZEL_TEST_RULES - {"host_py_test", "host_test_data_files"}
) | {"test_suite"}

# Host-only Starlark macros/rules that apply host constraints internally and reject
# explicit `target_compatible_with = HOST_OS_CONSTRAINTS` in BUILD.bazel.
# Note: `ffx_tool`, `cc_binary_host_tool`, `rustc_binary_host_tool`,
# `go_binary_host_tool`, `py_binary_host_tool`, and `host_py_test` accept (or require)
# `target_compatible_with = HOST_OS_CONSTRAINTS`, so they must set it explicitly when
# migrating `if (is_host)` GN targets rather than disputing `review_diff`.
IMPLICIT_HOST_ONLY_MACROS = {
    "ffx_plugin",
    "host_cc_test",
    "host_go_test",
    "host_rustc_test",
    "host_shac_test",
    "host_test",
    "idk_cc_binary_host_tool",
    "idk_ffx_tool",
    "idk_go_binary_host_tool",
    "idk_rustc_binary_host_tool",
    "wrap_host_rust_test",
}

FORBID_TCW_HOST_ONLY_MACROS = {
    "ffx_plugin",
    "host_cc_test",
    "host_rustc_test",
    "host_shac_test",
    "idk_cc_binary_host_tool",
    "idk_ffx_tool",
    "idk_rustc_binary_host_tool",
    "wrap_host_rust_test",
}

# GN binary/host-tool templates and Bazel binary/unit-test rules for parity checks.
NON_CRATE_GN_BINARY_TEMPLATES = {
    "bazel_ffx_tool",
    "bazel_host_tool",
    "cc_binary",
    "cc_test_executable",
    "executable",
    "ffx_tool",
    "go_binary",
    "install_host_tools",
    "python_binary",
    "rustc_binary",
    "sdk_executable_host_tool",
    "sdk_go_binary_host_tool",
    "sdk_host_tool",
    "sdk_rustc_binary_host_tool",
}
BAZEL_HOST_TOOL_BINARY_RULES = {
    "cc_binary_host_tool",
    "ffx_tool",
    "go_binary_host_tool",
    "idk_cc_binary_host_tool",
    "idk_ffx_tool",
    "idk_go_binary_host_tool",
    "idk_rustc_binary_host_tool",
    "py_binary_host_tool",
    "rustc_binary_host_tool",
}
BAZEL_PLAIN_BINARY_RULES = {
    "cc_binary",
    "fx_cc_binary",
    "go_binary",
    "py_binary",
    "rust_binary",
    "rustc_binary",
}
RUST_UNIT_TEST_RULES = {
    "ffx_plugin",
    "host_rustc_test",
    "rust_library",
    "rust_proc_macro",
    "rust_test",
    "rustc_binary",
    "rustc_library",
    "rustc_proc_macro",
    "rustc_test",
}

ATTR_ALIGN_MSG_RE = re.compile(
    r'^Target "([^"]+)" \(Target Attributes\): ([A-Za-z_]\w*) in GN not carried over to Bazel$'
)
IDK_NAME_RENAME_MSG_RE = re.compile(
    r'^Target "([^"]+)" \(Target Attributes\): idk_name=(\S+) differs from '
    r'GN\'s default sdk_name "[^"]+" \(the target name\); the IDK atom is renamed$'
)
ATTR_ALIGN_ESCAPED_QUOTE_RE = re.compile(
    r'^Target "([^"]+)" \(Target Attributes\): (rustflags|cflags\w*|defines)\s*\(\[.*\\.*\]\)\s*!=\s*(rustc_flags|copts|defines)\s*\(\['
)
RUST_CRATE_HYPHEN_MSG_RE = re.compile(
    r'^Target "([^"]+)" \(Target Attributes\): '
    r"(output_name|name|crate_name) \(\[([^\]]+)\]\) != "
    r"(crate_name|output_name|name) \(\[([^\]]+)\]\)$"
)
ATTR_ALIGN_UNUSUAL_RULE_RE = re.compile(
    r'^Target "([^"]+)" \(Rule & Directives\): '
    r"Unusual rule mapping from ([A-Za-z_]\w*) to ([A-Za-z_]\w*)$"
)
ATTR_ALIGN_COMPAT_SELECT_RE = re.compile(
    r'^Target "([^"]+)" \(Compatibility\): GN `default` has no platform restriction, '
    r"but Bazel adds target_compatible_with = select\(\{(.+)\}\); "
    r"verify the restriction is intended$"
)

# Standard Fuchsia GN-to-Bazel rule mappings flagged as unusual by review_diff.
VALID_GN_TO_BAZEL_RULE_MAPPINGS = {
    ("cc_test_executable", "fx_cc_test_binary"),
    ("cm", "fx_compiled_manifest"),
    ("cm", "fx_component_manifest"),
    ("executable", "cc_binary_host_tool"),
    ("executable", "fx_cc_test_binary"),
    ("ffx_plugin", "rustc_library"),
    ("ffx_tool", "idk_ffx_tool"),
    ("fuchsia_component", "fx_test_component"),
    ("fuchsia_package_with_single_component", "fx_package"),
    ("fuchsia_test_component", "fx_component"),
    ("fuchsia_test_package", "fx_package"),
    ("go_binary", "go_binary_host_tool"),
    ("rustc_binary", "rustc_binary_host_tool"),
    ("rustc_test", "host_rustc_test"),
    ("test", "fx_cc_test_binary"),
    ("test", "host_rustc_test"),
    ("test", "rustc_test"),
}
HOST_COMPAT_MSG_RE = re.compile(
    r'^Target "([^"]+)" .*missing `target_compatible_with = HOST_(?:OS_)?CONSTRAINTS` in BUILD\.bazel'
)
DEP_ALIGN_UNMATCHED_RE = re.compile(
    r'^Target "([^"]+)" dependencies differ between GN and Bazel:.*?'
    r"unmatched in GN: \[([^\]]+)\](?:; unmatched in Bazel: \[([^\]]+)\])?\s*$"
)
DEP_ALIGN_BAZEL_ONLY_RE = re.compile(
    r'^Target "([^"]+)" dependencies differ between GN and Bazel:'
    r"(?!.*unmatched in GN:).*?unmatched in Bazel: \[([^\]]+)\]\s*$"
)
UNIT_TEST_PARITY_MSG_RE = re.compile(
    r'^Unit tests of "([^"]+)": GN test_deps \[([^\]]+)\] '
    r'are not dependencies of "([^"]+)"\.?\s*$'
)
UNIT_TEST_CRATE_FEATURES_MSG_RE = re.compile(
    r'^Unit tests of "([^"]+)": "([^"]+)" does not enable crate_features \[([^\]]+)\]'
)
MISSING_SOURCES_MSG_RE = re.compile(
    r'^Target "([^"]+)" is missing source file\(s\) from BUILD\.gn:\s*(.+?)\s*$'
)
TEST_DATA_PATH_RE = re.compile(
    r"(^|[/_.-])(test_?data|testdata|tests?|fixtures?|golden)([/_.-]|$)", re.I
)

KNOWN_GN_TARGET_ATTRS = {
    "all_dependent_configs",
    "api",
    "args",
    "args_deps",
    "args_source_root",
    "args_sources",
    "args_test_deps",
    "args_with_unit_tests",
    "asmflags",
    "assert_no_deps",
    "category",
    "cflags",
    "cflags_c",
    "cflags_cc",
    "cflags_objc",
    "cflags_objcc",
    "check_cfgs",
    "cm_label",
    "complete_static_lib",
    "component_name",
    "config_data",
    "configs",
    "crate_name",
    "crate_root",
    "data",
    "data_deps",
    "defines",
    "depfile",
    "deps",
    "disable_clippy",
    "disable_rbe",
    "disable_syslog_backend",
    "edition",
    "exclude_toolchain_tags",
    "features",
    "include_dirs",
    "inputs",
    "ldflags",
    "lib_dirs",
    "library_name",
    "libs",
    "link_deps",
    "lint_config",
    "main_source",
    "manifest",
    "mnemonic",
    "name",
    "non_rust_deps",
    "non_test_deps",
    "output_dir",
    "output_extension",
    "output_name",
    "outputs",
    "package_name",
    "plugin_deps",
    "pool",
    "proc_macro_deps",
    "public",
    "public_configs",
    "public_deps",
    "resources",
    "rustenv",
    "rustflags",
    "script",
    "sdk_area",
    "sdk_category",
    "sdk_deps",
    "sdk_headers_for_internal_use",
    "sdk_name",
    "sdk_publishable",
    "sdk_target_name",
    "source_root",
    "sources",
    "test_deps",
    "testonly",
    "version",
    "visibility",
    "with_unit_tests",
}


_tp_target_map_cache = None


# Load build/tools/bazel2gn/third_party_target_map.json mapping @repo//... labels to GN.
def _load_third_party_target_map(wdir=""):
    global _tp_target_map_cache
    if _tp_target_map_cache is not None:
        return _tp_target_map_cache
    root = wdir or workdir
    tp_path = os.path.join(
        root, "build", "tools", "bazel2gn", "third_party_target_map.json"
    )
    try:
        with open(tp_path, encoding="utf-8") as tf:
            data = json.load(tf)
        _tp_target_map_cache = data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        _tp_target_map_cache = {}
    return _tp_target_map_cache


# Normalize GN/Bazel dependency labels (collapsing duplicate `/` inside package paths).
def _canon_dep_label(raw, pkg_dir=""):
    lbl = raw.strip().strip('"').strip("'")
    if not lbl:
        return None
    lbl = re.sub(r"\([^()]*\)$", "", lbl).strip()
    if not lbl or "$" in lbl:
        return None
    if lbl.startswith("@@"):
        lbl = lbl[1:]
    if lbl.startswith("@//"):
        lbl = lbl[1:]
    if lbl.startswith("@"):
        mapped = _load_third_party_target_map().get(lbl)
        if not mapped and lbl in (
            "@com_google_googletest//:gtest_for_library",
            "@googletest//:gtest_for_library",
        ):
            mapped = "//third_party/googletest:gtest"
        if not mapped:
            return None
        lbl = mapped
    if lbl.startswith("//"):
        body = re.sub(r"/+", "/", lbl[2:])
        path, sep, name = body.partition(":")
    elif lbl.startswith(":"):
        if not pkg_dir:
            return None
        path, sep, name = pkg_dir, ":", lbl[1:]
    elif pkg_dir:
        rel, sep, name = re.sub(r"/+", "/", lbl).partition(":")
        path = os.path.normpath(os.path.join(pkg_dir, rel)).replace("\\", "/")
        if path.startswith(".."):
            return None
    else:
        return None
    path = path.strip("/")
    if not path:
        return None
    name = name if sep else path.rsplit("/", 1)[-1]
    return f"//{path}:{name}" if name else None


# Read a package's BUILD.gn at base_rev (before migration edits or deletion),
# Resolve `<pkg_rel>/BUILD.gn` on disk, falling back to `build/secondary/<pkg_rel>/BUILD.gn`.
def _resolve_pkg_gn_path(wdir, pkg_rel):
    clean_pkg = (pkg_rel or "").strip("/")
    primary = (
        os.path.join(wdir, clean_pkg, "BUILD.gn")
        if clean_pkg
        else os.path.join(wdir, "BUILD.gn")
    )
    if (
        os.path.isfile(primary)
        or not clean_pkg
        or clean_pkg.startswith("build/secondary/")
    ):
        return primary
    sec = os.path.join(wdir, "build", "secondary", clean_pkg, "BUILD.gn")
    return sec if os.path.isfile(sec) else primary


# Read `<base_rev>:<pkg_rel>/BUILD.gn`,
# falling back to `build/secondary/<pkg_rel>/BUILD.gn` for secondary-tree packages.
def _read_base_pkg_gn(wdir, pkg_rel, base_rev):
    clean_pkg = (pkg_rel or "").strip("/")
    if not wdir or not clean_pkg or not base_rev:
        return ""
    cands = [f"{clean_pkg}/BUILD.gn"]
    if not clean_pkg.startswith("build/secondary/"):
        cands.append(f"build/secondary/{clean_pkg}/BUILD.gn")
    for rel_gn in cands:
        try:
            out = subprocess.check_output(
                ["git", "-C", wdir, "show", f"{base_rev}:{rel_gn}"],
                stderr=subprocess.DEVNULL,
                text=True,
            )
            if out:
                return out
        except Exception:
            continue
    return ""


# Map a GN target attribute and assignment operator (=, +=, -=) to the Bazel
# target attributes that carry its semantics after migration.
def _gn_consumer_bazel_equivalents(gn_consumer, op):
    if gn_consumer == "configs":
        if op == "-=":
            return (
                "disable_build_flags",
                "disable_instrumentation",
                "disable_lto",
            )
        return (
            "build_flags",
            "copts",
            "cxxopts",
            "conlyopts",
            "linkopts",
            "rustc_flags",
            "defines",
            "local_defines",
            "lint_config",
            "disable_lto",
        )
    if gn_consumer == "public_configs":
        return ("public_configs", "defines", "includes", "copts", "build_flags")
    if gn_consumer in ("cflags", "cflags_c", "cflags_cc"):
        return ("copts", "conlyopts", "cxxopts", "build_flags")
    if gn_consumer == "ldflags":
        return ("linkopts", "build_flags")
    if gn_consumer == "deps":
        return (
            "deps",
            "implementation_deps",
            "link_deps",
            "proc_macro_deps",
            "public_deps",
            "embed",
            "data",
            "test_data",
            "compile_data",
        )
    if gn_consumer == "public_deps":
        return ("deps", "public_deps")
    if gn_consumer == "sources":
        return ("srcs", "hdrs")
    return MACRO_ATTR_EQUIVALENTS.get(gn_consumer, (gn_consumer,))


# Check whether gn_attr was a local GN helper variable in base BUILD.gn whose
# interpolated or subtracted target attribute(s) are carried on the Bazel target.
def _is_base_gn_local_helper_var(
    wdir, pkg_rel, base_rev, gn_attr, bz_attrs, span_lines=()
):
    if gn_attr in KNOWN_GN_TARGET_ATTRS or not (bz_attrs or span_lines):
        return False
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    if not base_gn:
        return False
    clean_base = pcl.blank_comments(base_gn)
    if not re.search(rf"(?m)^\s*{re.escape(gn_attr)}\s*\+?=(?!=)", clean_base):
        return False
    var_ref_re = re.compile(
        rf"(?:\$\{{?{re.escape(gn_attr)}\}}?|(?<![\w.$]){re.escape(gn_attr)}(?![\w]))"
    )
    consumer_ops = set()
    for am in re.finditer(
        r"(?m)^\s*([A-Za-z_]\w*)\s*([+-]?=)(?!=)\s*(\[[^\]]*\]|[^\n]+)", clean_base
    ):
        other_attr, op, rhs = am.group(1), am.group(2), am.group(3)
        if other_attr != gn_attr and var_ref_re.search(rhs):
            consumer_ops.add((other_attr, op))
    if not consumer_ops:
        return False
    raw_ow_re = re.compile(
        r"#\s*@bazel2gn:(?:value_overwrite|raw_overwrite|raw_attribute):(.+)$"
    )
    raw_directives = [
        om.group(1) for ln in span_lines for om in (raw_ow_re.search(ln),) if om
    ]
    return all(
        any(eq in bz_attrs for eq in _gn_consumer_bazel_equivalents(ca, op))
        or any(
            re.search(rf"\b{re.escape(ca)}\s*[+-]?=(?!=)", d) for d in raw_directives
        )
        for ca, op in consumer_ops
    )


# Extract string literals assigned to `gn_attr` on `tname` (including any same-file
# GN `template(...)` wrapper invoked by `tname` and file/block GN list variables)
# in `base_gn`. Returns `(resolved_ok, items)`.
def _extract_base_gn_decomposed_attr_items(base_gn, tname, gn_attr):
    return pcl.extract_gn_decomposed_attr_items(base_gn, tname, gn_attr)


# Check whether gn_attr is a unit-test generation, test-args, or test-deps attribute
# decomposed into standalone test target(s) in BUILD.bazel (e.g. args -> test_args).
def _is_decomposed_unit_test_attr_false_positive(
    wdir, rel_bz, pkg_rel, base_rev, tname, gn_attr, bz_text, bz_targets
):
    if gn_attr not in (
        "args",
        "args_with_unit_tests",
        "with_unit_tests",
        "with_host_unit_tests",
        "args_test_deps",
        "test_deps",
    ):
        return False
    owner_targets = [bt for bt in bz_targets if bt["name"] == tname]
    if not owner_targets:
        return False
    is_args = gn_attr in ("args_with_unit_tests", "args_test_deps")
    crate_target = f"{tname}_args" if is_args else tname
    crate_forms = {f":{crate_target}", crate_target}
    if pkg_rel:
        crate_forms.add(f"//{pkg_rel}:{crate_target}")
    var_table = _parse_bazel_var_table(bz_text, filename=rel_bz)
    matched_tests = []
    for bt in bz_targets:
        if bt["rule"] not in ("host_rustc_test", "rustc_test", "rust_test"):
            continue
        crate_vals = pcl._extract_ast_strings(
            bt.get("keywords", {}).get("crate"), var_table
        )
        if any(cv.lstrip("@") in crate_forms for cv in crate_vals):
            matched_tests.append(bt["name"])
    if gn_attr in ("args_with_unit_tests", "with_unit_tests", "with_host_unit_tests"):
        if matched_tests:
            return True
        base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
        if base_gn:
            for gt in pcl.extract_gn_targets(base_gn):
                if gt["name"] == tname and re.search(
                    rf"(?<![\w.]){re.escape(gn_attr)}\s*=\s*false\b",
                    gt["clean_body"],
                ):
                    return True
        src_attr = "args_srcs" if is_args else "srcs"
        src_rels = pcl._extract_ast_strings(
            owner_targets[0].get("keywords", {}).get(src_attr), var_table
        )
        if src_rels:
            has_tests = False
            for rs_rel in src_rels:
                rs_abs = os.path.join(wdir, pkg_rel, rs_rel.lstrip(":/"))
                if not os.path.isfile(rs_abs):
                    has_tests = True
                    break
                try:
                    with open(rs_abs, encoding="utf-8", errors="ignore") as rf:
                        rs_txt = rf.read()
                except OSError:
                    has_tests = True
                    break
                if re.search(
                    r"#\s*\[\s*(?:cfg\s*\(\s*test\b|(?:\w+::)*test\b)", rs_txt
                ) or re.search(r"(?m)^\s*(?:pub\s+)?mod\s+\w+\s*;", rs_txt):
                    has_tests = True
                    break
            if not has_tests:
                return True
        return False
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    if not base_gn:
        return False
    if gn_attr == "args":
        arg_crate_forms = set(crate_forms) | {f":{tname}_args", f"{tname}_args"}
        if pkg_rel:
            arg_crate_forms.add(f"//{pkg_rel}:{tname}_args")
        carrier_names = set(matched_tests)
        for bt in bz_targets:
            if bt["rule"] in ("host_rustc_test", "rustc_test", "rust_test"):
                crate_vals = pcl._extract_ast_strings(
                    bt.get("keywords", {}).get("crate"), var_table
                )
                if any(cv.lstrip("@") in arg_crate_forms for cv in crate_vals):
                    carrier_names.add(bt["name"])
        for bt in bz_targets:
            if bt["rule"] not in ("host_test", "wrap_host_rust_test"):
                continue
            kws = bt.get("keywords", {})
            bin_vals = pcl._extract_ast_strings(
                kws.get("binary"), var_table
            ) + pcl._extract_ast_strings(kws.get("binary_name"), var_table)
            for bv in bin_vals:
                bv_clean = bv.lstrip("@")
                if bv_clean in arg_crate_forms or bv_clean.split(":")[-1] in carrier_names:
                    carrier_names.add(bt["name"])
        if not carrier_names:
            return False
        ok_args, gn_args = _extract_base_gn_decomposed_attr_items(
            base_gn, tname, "args"
        )
        if not ok_args or not gn_args:
            return False
        carried_args = set()
        for bt in bz_targets:
            if bt["name"] not in carrier_names:
                continue
            kws = bt.get("keywords", {})
            for arg_kw in ("test_args", "args"):
                carried_args.update(
                    pcl._extract_ast_strings(kws.get(arg_kw), var_table)
                )
        return set(gn_args) <= carried_args
    found_owner_gn, gn_items = _extract_base_gn_decomposed_attr_items(
        base_gn, tname, gn_attr
    )
    if found_owner_gn and not gn_items:
        return True
    if not gn_items or not matched_tests:
        return False
    gn_canon = [_canon_dep_label(s, pkg_rel) for s in gn_items]
    if None in gn_canon:
        return False
    for ut_name in matched_tests:
        ctx = _collect_unit_test_bazel_context(
            wdir, rel_bz, tname, ut_name, pkg_rel
        )
        if ctx is None:
            continue
        code_deps, data_deps, overwrites, misplaced_data = ctx
        if any(_norm_vendor_crate_label(g) in misplaced_data for g in gn_canon):
            continue
        stop_set = code_deps | data_deps
        all_ok = True
        for g_lbl in gn_canon:
            g_norm = _norm_vendor_crate_label(g_lbl)
            if g_norm in stop_set or (
                g_norm in overwrites and (overwrites[g_norm] & stop_set)
            ):
                continue
            if (
                _is_unused_host_test_data_in_pkg(
                    wdir, base_rev, pkg_rel, g_lbl, code_deps
                )
                or _is_non_crate_gn_pkg_or_component_target(wdir, base_rev, g_lbl)
                or _is_non_crate_gn_binary_target(wdir, base_rev, g_lbl)
            ):
                continue
            exp = _expand_pure_gn_forwarding_group(g_lbl, wdir, base_rev, stop_set)
            if not exp or not all(
                e_lbl in stop_set
                or _is_unused_host_test_data_in_pkg(
                    wdir, base_rev, pkg_rel, e_lbl, code_deps
                )
                or _is_non_crate_gn_pkg_or_component_target(wdir, base_rev, e_lbl)
                or _is_non_crate_gn_binary_target(wdir, base_rev, e_lbl)
                for e_lbl in exp
            ):
                all_ok = False
                break
        if all_ok:
            return True
    return False


# Check whether base BUILD.gn set `check_references = false` on a component target
# migrated to `resource(src = ..., dest = ...)` or `fx_*component` in BUILD.bazel.
def _is_check_references_false_component_resource(wdir, pkg_rel, base_rev, tname, bt):
    if bt.get("rule") not in ("resource", "fx_component", "fx_test_component"):
        return False
    if bt.get("rule") == "resource" and not (
        {"src", "dest"} <= set(bt.get("attrs", ()))
    ):
        return False
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    if not base_gn:
        return False
    return any(
        gt["name"] == tname
        and gt["tmpl"] in ("fuchsia_component", "fuchsia_test_component")
        and re.search(r"(?<![\w.])check_references\s*=\s*false\b", gt["clean_body"])
        for gt in pcl.extract_gn_targets(base_gn)
    )


# Check whether a `target_compatible_with = select(...)` Compatibility warning on a
# Bazel target preserves an `if ([!]is_<variant>)` guard from base BUILD.gn.
def _match_group_guarded_compat_select(msg, wdir, pkg_rel, base_rev):
    m_cs = ATTR_ALIGN_COMPAT_SELECT_RE.match(msg)
    if not m_cs:
        return None
    tname, select_body = m_cs.group(1), m_cs.group(2)
    cond_vars = re.findall(
        r"//build/bazel/config/select/(is_[A-Za-z0-9_]+):(?:true|false)",
        select_body,
    )
    if not cond_vars:
        return None
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    if not base_gn:
        return None
    clean_base = pcl.blank_comments(base_gn)
    pkg_leaf = pkg_rel.rsplit("/", 1)[-1] if pkg_rel else ""
    ref_pat = (
        rf'"(?::|(?:[^"]*/)?{re.escape(pkg_leaf)}:){re.escape(tname)}"'
        if pkg_leaf
        else rf'":{re.escape(tname)}"'
    )
    if not re.search(ref_pat, clean_base):
        return None
    if not all(re.search(rf"\b{re.escape(cv)}\b", clean_base) for cv in cond_vars):
        return None
    return (tname, "target_compatible_with", "group_variant_guard")


# Check whether an unusual rule mapping attribute_alignment finding uses a valid Fuchsia rule pair.
def _match_verified_unusual_rule_mapping(msg, wdir, rel_bz, base_rev=""):
    m_rule = ATTR_ALIGN_UNUSUAL_RULE_RE.match(msg)
    if not m_rule:
        return None
    tname, gn_rule, bz_rule = m_rule.group(1), m_rule.group(2), m_rule.group(3)
    is_std_pair = (gn_rule, bz_rule) in VALID_GN_TO_BAZEL_RULE_MAPPINGS
    is_check_ref_pair = (
        gn_rule in ("fuchsia_component", "fuchsia_test_component")
        and bz_rule == "resource"
    )
    if not (is_std_pair or is_check_ref_pair):
        return None
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return None
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return None
    pkg_rel = os.path.dirname(rel_bz).strip("/")
    bz_targets = pcl.extract_bazel_targets(bz_text, filename=rel_bz)
    if (gn_rule, bz_rule) == ("ffx_plugin", "rustc_library") and not any(
        bt["name"] == f"{tname}_args" and bt["rule"] == "rustc_library"
        for bt in bz_targets
    ):
        return None
    for bt in bz_targets:
        if bt["name"] != tname or bt["rule"] != bz_rule:
            continue
        if is_std_pair:
            return (tname, f"{gn_rule} -> {bz_rule}", "rule_mapping")
        if _is_check_references_false_component_resource(
            wdir, pkg_rel, base_rev, tname, bt
        ):
            return (
                tname,
                f"{gn_rule}(check_references = false) -> {bz_rule}",
                "rule_mapping",
            )
    return None


# Check whether gn_attr on a GN ffx_plugin("<tname>") is carried by its decomposed
# companion targets (`rustc_library("<tname>_args")` and `json_merge("<tname>_config")`).
def _is_decomposed_ffx_plugin_attr_false_positive(tname, gn_attr, bt, by_name):
    if bt.get("rule") != "rustc_library":
        return False
    args_bt = by_name.get(f"{tname}_args")
    if not args_bt or args_bt.get("rule") != "rustc_library":
        return False
    if gn_attr == "sdk_category":
        return True
    if gn_attr in ("args_sources", "args_source_root"):
        return "srcs" in args_bt.get("attrs", ())
    if gn_attr == "args_deps":
        return "deps" in args_bt.get("attrs", ())
    if gn_attr == "config_data":
        cfg_bt = by_name.get(f"{tname}_config")
        return bool(cfg_bt and "srcs" in cfg_bt.get("attrs", ()))
    return False


# Return the 0-based [first, end) line slice of Bazel target `bt`, including the
# contiguous `#` comment lines (e.g. `# @bazel2gn:` directives) directly above it.
def _bazel_target_lines_with_leading_comments(lines, bt):
    start_ln = max(1, bt.get("line", 1))
    end_ln = min(len(lines), bt.get("end_line", start_ln))
    idx = start_ln - 2
    while idx >= 0 and lines[idx].strip().startswith("#"):
        idx -= 1
    return idx + 1, end_ln


HOST_TOOL_BINARY_MACROS = BAZEL_HOST_TOOL_BINARY_RULES
PLAIN_BINARY_RULES = BAZEL_PLAIN_BINARY_RULES


# Check whether GN exclude_toolchain_tags is satisfied via Bazel tags/disable_instrumentation
# or by migrating a host tool to a host-tool macro / bazel_host_tool / bazel_ffx_tool bridge.
def _is_host_tool_exclude_tags_false_positive(pkg_dir, tname, gn_attr, bt, gn_path=""):
    if gn_attr != "exclude_toolchain_tags":
        return None
    kws = bt.get("keywords", {})
    if "disable_instrumentation" in bt.get("attrs", ()):
        return "macro_attr"
    for tag_str in pcl._extract_ast_strings(kws.get("tags"), {}):
        if tag_str.startswith("exclude_toolchain_tags="):
            return "macro_attr"
    gn_path = gn_path or os.path.join(pkg_dir, "BUILD.gn")
    gn_cur = ""
    if os.path.isfile(gn_path):
        try:
            with open(gn_path, encoding="utf-8") as gf:
                gn_cur = gf.read()
        except OSError:
            return None
    gn_targets = pcl.extract_gn_targets(gn_cur) if gn_cur else []
    for gt in gn_targets:
        if gt["name"] == tname and gt["tmpl"] not in (
            "bazel_host_tool",
            "bazel_ffx_tool",
            "group",
        ):
            return None
    has_gn_bridge = any(
        gt["tmpl"] in ("bazel_host_tool", "bazel_ffx_tool") for gt in gn_targets
    )
    rule = bt.get("rule", "")
    if rule in HOST_TOOL_BINARY_MACROS or (rule in PLAIN_BINARY_RULES and has_gn_bridge):
        return "host_tool_exclude_tags"
    return None


# Check whether omitted GN `public_configs` on a Case 1 `rustc_*` target with
# `link_deps` only carried C++ standard library linkage configs handled by Bazel's
# C++ toolchain.
def _is_rust_cpp_link_deps_public_configs_false_positive(
    wdir, pkg_rel, base_rev, gn_path, tname, gn_attr, bt
):
    if (
        gn_attr != "public_configs"
        or os.path.isfile(gn_path)
        or os.path.isfile(_resolve_pkg_gn_path(wdir, pkg_rel))
        or bt.get("rule")
        not in (
            "host_rustc_test",
            "rust_binary",
            "rust_library",
            "rust_proc_macro",
            "rust_test",
            "rustc_binary",
            "rustc_library",
            "rustc_proc_macro",
            "rustc_test",
        )
        or "link_deps" not in bt.get("attrs", ())
    ):
        return False
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    if not base_gn:
        return False
    cfg_items = []
    for gt in pcl.extract_gn_targets(base_gn):
        if gt["name"] == tname:
            cfg_items.extend(
                _extract_gn_target_list_strings(gt["clean_body"], "public_configs")
            )
    if not cfg_items:
        return False
    cpp_stdlib_cfgs = {
        "dynamic_cpp_standard_library",
        "static_cpp_standard_library",
    }
    return all(c.split(":")[-1] in cpp_stdlib_cfgs for c in cfg_items)


# Check whether attribute_alignment is a Starlark macro rename, IDK name rename, companion
# manifest attribute, valid GN-to-Bazel rule mapping, escaped-quote flag, decomposed unit-test
# attribute, host-tool exclude_toolchain_tags bridge, @bazel2gn raw_attribute,
# Case 1 rustc_* link_deps C++ stdlib config, or local GN helper var false positive.
def is_macro_synced_attr_false_positive(finding, wdir, base_rev=""):
    """Returns (target_name, gn_attr, kind) when BUILD.bazel / bazel2gn already carries gn_attr."""
    if finding.get("category") != "attribute_alignment":
        return None
    if finding.get("severity") not in ("ERROR", "WARNING"):
        return None
    rel_bz = finding.get("file", "")
    if not rel_bz.endswith("BUILD.bazel") or not wdir:
        return None
    msg = finding.get("message", "")
    pkg_rel = os.path.dirname(rel_bz).strip("/")
    pkg_dir = os.path.dirname(os.path.join(wdir, rel_bz))
    m_idk = IDK_NAME_RENAME_MSG_RE.match(msg)
    if m_idk:
        tname, idk_val = m_idk.group(1), m_idk.group(2)
        val_re = re.compile(
            rf'(?<![\w.])(?:output_name|idk_name|sdk_name)\s*=\s*"{re.escape(idk_val)}"'
        )
        gn_path = _resolve_pkg_gn_path(wdir, pkg_rel)
        gn_cur = ""
        if os.path.isfile(gn_path):
            try:
                with open(gn_path, encoding="utf-8") as gf:
                    gn_cur = gf.read()
            except OSError:
                gn_cur = ""
        gn_base = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
        if val_re.search(pcl.blank_comments(gn_cur)) or val_re.search(
            pcl.blank_comments(gn_base)
        ):
            return (tname, "idk_name", "idk_macro")
        return None
    m_esc = ATTR_ALIGN_ESCAPED_QUOTE_RE.match(msg)
    if m_esc:
        return (m_esc.group(1), m_esc.group(2), "escaped_quote_flag")
    m_rust_hyphen = RUST_CRATE_HYPHEN_MSG_RE.match(msg)
    if m_rust_hyphen:
        tname, _, gn_val, bz_attr, bz_val = m_rust_hyphen.groups()
        if gn_val.strip().replace("-", "_") == bz_val.strip().replace("-", "_"):
            return (tname, bz_attr, "rust_crate_hyphen")
        return None
    matched_rule = _match_verified_unusual_rule_mapping(msg, wdir, rel_bz, base_rev)
    if matched_rule:
        return matched_rule
    matched_compat = _match_group_guarded_compat_select(
        msg, wdir, pkg_rel, base_rev
    )
    if matched_compat:
        return matched_compat
    m = ATTR_ALIGN_MSG_RE.match(msg)
    if not m:
        return None
    tname, gn_attr = m.group(1), m.group(2)
    var_ref_re = re.compile(
        rf"(?:\$\{{?{re.escape(gn_attr)}\}}?|(?<![\w.$]){re.escape(gn_attr)}(?![\w]))"
    )

    # Check 1: Dual-build BUILD.gn has gn_attr synced or referenced via pre-sentinel var on tname.
    gn_path = _resolve_pkg_gn_path(wdir, pkg_rel)
    gn_text = ""
    synced_below_sentinel = False
    if os.path.isfile(gn_path):
        try:
            with open(gn_path, encoding="utf-8") as gf:
                gn_text = gf.read()
        except OSError:
            gn_text = ""
        if pcl.has_sentinel(gn_text):
            above, below = pcl.split_sentinel(gn_text)
            attr_re = re.compile(rf"(?<![\w.]){re.escape(gn_attr)}\s*[+-]?=(?!=)")
            above_has_var = (
                gn_attr not in KNOWN_GN_TARGET_ATTRS
                and bool(
                    re.search(
                        rf"(?m)^\s*{re.escape(gn_attr)}\s*=", pcl.blank_comments(above)
                    )
                )
            )
            for gt in pcl.extract_gn_targets(below):
                if gt["name"] != tname:
                    continue
                if attr_re.search(gt["clean_body"]):
                    synced_below_sentinel = True
                    break
                if above_has_var and var_ref_re.search(gt["clean_body"]):
                    return (tname, gn_attr, "local_gn_var")

    # Check 2: BUILD.bazel sets gn_attr counterpart, companion manifest attr, @bazel2gn var overwrite, or local helper attr.
    bz_path = os.path.join(wdir, rel_bz)
    if os.path.isfile(bz_path):
        try:
            with open(bz_path, encoding="utf-8") as bf:
                bz_text = bf.read()
        except OSError:
            bz_text = ""
        lines = bz_text.splitlines()
        ow_var_re = re.compile(
            r"#\s*@bazel2gn:(?:value_overwrite|raw_overwrite|raw_attribute):(.+)$"
        )
        raw_assign_re = re.compile(rf"\b{re.escape(gn_attr)}\s*(?:\+?=|-=)")
        equivs = MACRO_ATTR_EQUIVALENTS.get(gn_attr, (gn_attr,))
        bz_targets = pcl.extract_bazel_targets(bz_text, filename=rel_bz)
        by_name = {bt["name"]: bt for bt in bz_targets}
        for bt in bz_targets:
            if bt["name"] != tname:
                continue
            bt_rule = bt.get("rule", "")
            if (gn_attr == "sdk_target_name" and bt_rule.startswith("idk_")) or (
                gn_attr == "output_name"
                and bt_rule == "idk_ffx_tool"
                and "idk_name" in bt["attrs"]
            ):
                return (tname, gn_attr, "idk_macro")
            if gn_attr == "sdk_area" and bt_rule == "idk_ffx_tool":
                base_gn_src = _read_base_pkg_gn(wdir, pkg_rel, base_rev) or gn_text
                t_bodies = [
                    gt["clean_body"]
                    for gt in pcl.extract_gn_targets(base_gn_src)
                    if gt["name"] == tname
                ]
                scan_gn = (
                    "\n".join(t_bodies)
                    if t_bodies
                    else pcl.blank_comments(base_gn_src)
                )
                area_m = re.search(
                    r'(?<![\w.])sdk_area\s*=\s*"([^"]*)"', scan_gn
                )
                if not re.search(r"(?<![\w.])sdk_area\s*=", scan_gn) or (
                    area_m and area_m.group(1) == "Developer"
                ):
                    return (tname, gn_attr, "idk_macro")
            if _is_decomposed_ffx_plugin_attr_false_positive(
                tname, gn_attr, bt, by_name
            ):
                return (tname, gn_attr, "decomposed_ffx_plugin")
            if any(a in bt["attrs"] for a in equivs):
                return (tname, gn_attr, "macro_attr")
            if gn_attr in (
                "check_references",
                "cm_label",
            ) and _is_check_references_false_component_resource(
                wdir, pkg_rel, base_rev, tname, bt
            ):
                return (tname, gn_attr, "check_references_false")
            if (
                gn_attr == "rustflags"
                and bt["rule"] == "rust_lint_config"
                and any(a in bt["attrs"] for a in ("clippy", "rustc"))
            ):
                return (tname, gn_attr, "rust_lint_config")
            if gn_attr == "testonly" and bt["rule"] in IMPLICIT_TESTONLY_BAZEL_RULES:
                return (tname, gn_attr, "macro_attr")
            # fx_component / fx_test_component delegates component_name and manifest to
            # its referenced compiled_manifest (fx_component_manifest) target.
            cm_node = bt.get("keywords", {}).get("compiled_manifest")
            if isinstance(cm_node, ast.Constant) and isinstance(cm_node.value, str):
                cm_lbl = _canon_dep_label(cm_node.value, pkg_rel)
                cm_name = (
                    cm_lbl.split(":", 1)[1]
                    if cm_lbl and cm_lbl.startswith(f"//{pkg_rel}:")
                    else cm_node.value.lstrip(":")
                )
                cm_bt = by_name.get(cm_name)
                if cm_bt and any(a in cm_bt["attrs"] for a in equivs):
                    return (tname, gn_attr, "companion_manifest")
            if (
                gn_attr in ("component_name", "manifest", "restricted_features")
                and bt.get("rule")
                in (
                    "fx_component",
                    "fx_test_component",
                    "fx_package",
                    "fx_test",
                    "fx_unittest_package",
                )
                and any(
                    m_bt.get("rule") in ("fx_component_manifest", "fx_compiled_manifest")
                    and any(a in m_bt["attrs"] for a in equivs)
                    for m_bt in bz_targets
                )
            ):
                return (tname, gn_attr, "companion_manifest")
            # Unrolled fx_package test packages delegate environments / max_log_severity
            # to their paired fx_test(package = ":<tname>") target.
            if (
                gn_attr in ("environments", "log_settings", "max_severity", "test_specs")
                and bt.get("rule") == "fx_package"
            ):
                pkg_refs = {f":{tname}", tname}
                if pkg_rel:
                    pkg_refs.add(f"//{pkg_rel}:{tname}")
                for t_bt in bz_targets:
                    if t_bt.get("rule") != "fx_test":
                        continue
                    pkg_node = t_bt.get("keywords", {}).get("package")
                    if (
                        isinstance(pkg_node, ast.Constant)
                        and isinstance(pkg_node.value, str)
                        and pkg_node.value in pkg_refs
                        and any(a in t_bt["attrs"] for a in equivs)
                    ):
                        return (tname, gn_attr, "macro_attr")
            span_first, span_end = _bazel_target_lines_with_leading_comments(lines, bt)
            for raw_ln in lines[span_first:span_end]:
                om = ow_var_re.search(raw_ln)
                if om and raw_assign_re.search(om.group(1)):
                    return (tname, gn_attr, "raw_attribute")
            excl_kind = _is_host_tool_exclude_tags_false_positive(
                pkg_dir, tname, gn_attr, bt, gn_path=gn_path
            )
            if excl_kind:
                return (tname, gn_attr, excl_kind)
            if _is_rust_cpp_link_deps_public_configs_false_positive(
                wdir, pkg_rel, base_rev, gn_path, tname, gn_attr, bt
            ):
                return (tname, gn_attr, "rust_cpp_link_deps_config")
            if _is_decomposed_unit_test_attr_false_positive(
                wdir, rel_bz, pkg_rel, base_rev, tname, gn_attr, bz_text, bz_targets
            ):
                return (tname, gn_attr, "decomposed_unit_test")
            if gn_attr not in KNOWN_GN_TARGET_ATTRS:
                for ln in lines[span_first:span_end]:
                    om = ow_var_re.search(ln)
                    if om and var_ref_re.search(om.group(1)):
                        return (tname, gn_attr, "local_gn_var")
                if _is_base_gn_local_helper_var(
                    wdir,
                    pkg_rel,
                    base_rev,
                    gn_attr,
                    bt["attrs"],
                    lines[span_first:span_end],
                ):
                    return (tname, gn_attr, "local_gn_var")
    if synced_below_sentinel:
        return (tname, gn_attr, "macro_attr")
    return None


# Check whether host_compatibility is a false positive on an implicitly host-only macro.
def is_host_only_macro_compat_false_positive(finding, wdir):
    """Returns (target_name, rule_name) when target uses an implicitly host-only macro."""
    if finding.get("category") != "host_compatibility":
        return None
    if finding.get("severity") not in ("ERROR", "WARNING"):
        return None
    rel_bz = finding.get("file", "")
    if not rel_bz.endswith("BUILD.bazel") or not wdir:
        return None
    m = HOST_COMPAT_MSG_RE.match(finding.get("message", ""))
    if not m:
        return None
    tname = m.group(1)
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return None
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return None
    for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz):
        if bt["name"] == tname and bt["rule"] in IMPLICIT_HOST_ONLY_MACROS:
            if bt["rule"] == "idk_go_binary_host_tool":
                gn_sib = os.path.join(os.path.dirname(bz_path), "BUILD.gn")
                try:
                    if os.path.isfile(gn_sib) and "## BAZEL2GN SENTINEL" in open(
                        gn_sib, encoding="utf-8", errors="ignore"
                    ).read():
                        return None
                except OSError:
                    pass
            return (tname, bt["rule"])
    return None


PURE_GN_GROUP_ATTRS = {"public_deps", "deps", "visibility", "testonly"}
BAZEL_CODE_DEP_ATTRS = (
    "deps",
    "args_deps",
    "plugin_deps",
    "proc_macro_deps",
    "link_deps",
    "implementation_deps",
    "public_deps",
    "embed",
    "aspect_hints",
)
BAZEL_DATA_DEP_ATTRS = (
    "data",
    "test_data",
    "compile_data",
)
BAZEL_DEP_LIST_ATTRS = BAZEL_CODE_DEP_ATTRS + BAZEL_DATA_DEP_ATTRS
RUST_CRATE_DEP_RULES = {
    "rustc_library",
    "rust_library",
    "rustc_proc_macro",
    "rust_proc_macro",
}


# Normalize vendored Rust crate Bazel labels to GN crate labels for parity comparison.
def _norm_vendor_crate_label(canon_lbl):
    if canon_lbl and canon_lbl.startswith("//third_party/rust_crates/vendor:"):
        crate = canon_lbl.split(":", 1)[1]
        return f"//third_party/rust_crates:{crate}"
    return canon_lbl


# Read a dependency package's BUILD.gn from disk, falling back to base_rev when deleted.
def _read_dep_pkg_gn(wdir, dep_pkg, base_rev):
    gn_path = _resolve_pkg_gn_path(wdir, dep_pkg)
    if os.path.isfile(gn_path):
        try:
            with open(gn_path, encoding="utf-8") as gf:
                return gf.read()
        except OSError:
            return ""
    return _read_base_pkg_gn(wdir, dep_pkg, base_rev)


# Expand a pure GN forwarding `group("<name>")` (no configs or link settings) to its targets.
def _expand_pure_gn_forwarding_group(canon_lbl, wdir, base_rev, stop_set, seen=()):
    norm_lbl = _norm_vendor_crate_label(canon_lbl)
    if norm_lbl in stop_set:
        return {norm_lbl}
    if not canon_lbl or not wdir or canon_lbl in seen or len(seen) >= 6:
        return None
    dep_pkg, _, dep_name = canon_lbl[2:].partition(":")
    if not dep_pkg or not dep_name:
        return None
    gn_text = _read_dep_pkg_gn(wdir, dep_pkg, base_rev)
    if not gn_text:
        return None
    blocks = [gt for gt in pcl.extract_gn_targets(gn_text) if gt["name"] == dep_name]
    if len(blocks) != 1 or blocks[0]["tmpl"] != "group":
        return None
    clean_body = blocks[0]["clean_body"]
    attrs = set(re.findall(r"(?m)^\s*([A-Za-z_]\w*)\s*[+-]?=", clean_body))
    if not attrs or not (attrs <= PURE_GN_GROUP_ATTRS):
        return None
    if re.search(r"(?m)^\s*[A-Za-z_]\w*\s*-=", clean_body) or re.search(
        r"\bif\s*\(", clean_body
    ):
        return None
    raw_deps = []
    for lm in re.finditer(r"(?<![\w.])(?:public_deps|deps)\s*\+?=\s*\[", clean_body):
        open_idx = lm.end() - 1
        close_idx = pcl.find_closing_delim(clean_body, open_idx, "[", "]")
        inner = clean_body[open_idx + 1 : close_idx]
        stripped_inner = re.sub(r'"(?:[^"\\]|\\.)*"', "", inner)
        if re.sub(r"[\s,]+", "", stripped_inner):
            return None
        raw_deps.extend(re.findall(r'"((?:[^"\\]|\\.)*)"', inner))
    if not raw_deps:
        return None
    expanded = set()
    next_seen = seen + (canon_lbl,)
    for raw in raw_deps:
        sub_canon = _canon_dep_label(raw, dep_pkg)
        if not sub_canon:
            return None
        sub_norm = _norm_vendor_crate_label(sub_canon)
        if sub_norm in stop_set:
            expanded.add(sub_norm)
            continue
        sub_exp = _expand_pure_gn_forwarding_group(
            sub_canon, wdir, base_rev, stop_set, next_seen
        )
        if sub_exp:
            expanded.update(sub_exp)
        else:
            expanded.add(sub_norm)
    return expanded if expanded else None


# Collect canonical Bazel deps, @bazel2gn:path_overwrite mappings, and @bazel2gn:raw_attribute
# dependency labels on target `tname` (resolving top-level Starlark list variables).
def _collect_bazel_target_dep_context(wdir, rel_bz, tname, pkg_rel):
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return set(), {}, set()
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return set(), {}, set()
    existing = set()
    overwrites = {}
    raw_attr_deps = set()
    lines = bz_text.splitlines()
    ow_re = re.compile(r'"([^"]+)"\s*,?\s*#\s*@bazel2gn:path_overwrite:(\S+)')
    raw_attr_re = re.compile(r"#\s*@bazel2gn:raw_(?:attribute|overwrite):(.+)$")
    var_table = _parse_bazel_var_table(bz_text, filename=rel_bz)
    bz_targets = pcl.extract_bazel_targets(bz_text, filename=rel_bz)
    # Map same-package fx_packaged_binary targets to their wrapped binary labels.
    pkg_bin_by_name = {}
    for bt in bz_targets:
        if bt.get("rule") == "fx_packaged_binary":
            b_node = bt.get("keywords", {}).get("binary")
            if isinstance(b_node, ast.Constant) and isinstance(b_node.value, str):
                pkg_bin_by_name[bt["name"]] = b_node.value
    target_line_ranges = []
    for bt in bz_targets:
        if bt["name"] != tname:
            continue
        kws = bt.get("keywords", {})
        for attr in BAZEL_DEP_LIST_ATTRS:
            for d in pcl._extract_ast_strings(kws.get(attr), var_table):
                c = _canon_dep_label(d, pkg_rel)
                if c:
                    norm_c = _norm_vendor_crate_label(c)
                    existing.add(norm_c)
                    d_name = d[1:] if d.startswith(":") else ""
                    if d_name and d_name in pkg_bin_by_name:
                        inner_c = _canon_dep_label(pkg_bin_by_name[d_name], pkg_rel)
                        if inner_c:
                            norm_inner = _norm_vendor_crate_label(inner_c)
                            existing.add(norm_inner)
                            overwrites.setdefault(norm_inner, set()).add(norm_c)
        start_ln = max(1, bt.get("line", 1))
        span_first, end_ln = _bazel_target_lines_with_leading_comments(lines, bt)
        target_line_ranges.append((start_ln, end_ln))
        for raw_ln in lines[span_first:end_ln]:
            rm = raw_attr_re.search(raw_ln)
            if rm:
                for raw in re.findall(r'"([^"]+)"', rm.group(1)):
                    c = _canon_dep_label(raw, pkg_rel)
                    if c:
                        raw_attr_deps.add(_norm_vendor_crate_label(c))
        block_text = "\n".join(lines[start_ln - 1 : end_ln])
        for attr in BAZEL_DEP_LIST_ATTRS:
            for am in re.finditer(
                rf"(?m)^\s*{re.escape(attr)}\s*=\s*\[([^\]]*)\]", block_text
            ):
                for raw in re.findall(r'"([^"]+)"', am.group(1)):
                    c = _canon_dep_label(raw, pkg_rel)
                    if c:
                        existing.add(_norm_vendor_crate_label(c))
    for idx_ln, ln in enumerate(lines, 1):
        om = ow_re.search(ln)
        if not om:
            continue
        bz_c = _canon_dep_label(om.group(1), pkg_rel)
        gn_c = _canon_dep_label(om.group(2), pkg_rel)
        if not (bz_c and gn_c):
            continue
        bz_norm = _norm_vendor_crate_label(bz_c)
        in_target_span = any(s <= idx_ln <= e for s, e in target_line_ranges)
        if in_target_span or bz_norm in existing:
            overwrites.setdefault(_norm_vendor_crate_label(gn_c), set()).add(bz_norm)
    return existing, overwrites, raw_attr_deps


# Collect canonical dep labels gated inside `select(...)` expressions on `tname`.
def _collect_bazel_target_select_dep_norms(wdir, rel_bz, pkg_rel, tname):
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return set()
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return set()
    var_table = _parse_bazel_var_table(bz_text, filename=rel_bz)
    select_norms = set()

    def _walk_expr(node, in_select=False, seen_vars=()):
        if node is None:
            return
        if isinstance(node, ast.Name):
            if node.id in var_table and node.id not in seen_vars:
                _walk_expr(var_table[node.id], in_select, seen_vars + (node.id,))
            return
        if isinstance(node, ast.Call):
            func = node.func
            is_sel = in_select or (isinstance(func, ast.Name) and func.id == "select")
            for arg in node.args:
                _walk_expr(arg, is_sel, seen_vars)
            for kw in node.keywords:
                _walk_expr(kw.value, is_sel, seen_vars)
            return
        if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
            _walk_expr(node.left, in_select, seen_vars)
            _walk_expr(node.right, in_select, seen_vars)
            return
        if isinstance(node, (ast.List, ast.Tuple)):
            for elt in node.elts:
                _walk_expr(elt, in_select, seen_vars)
            return
        if isinstance(node, ast.Dict):
            for v in node.values:
                _walk_expr(v, in_select, seen_vars)
            return
        if in_select and isinstance(node, ast.Constant) and isinstance(node.value, str):
            c = _canon_dep_label(node.value, pkg_rel)
            if c:
                select_norms.add(_norm_vendor_crate_label(c))

    for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz):
        if bt["name"] != tname:
            continue
        kws = bt.get("keywords", {})
        for attr in BAZEL_DEP_LIST_ATTRS:
            _walk_expr(kws.get(attr))
    return select_norms


# Read an imported `.gni` file from disk or base_rev for conditional dep verification.
def _read_imported_gni_text(wdir, pkg_rel, raw_imp, base_rev):
    return pcl.read_imported_gni_text(wdir, pkg_rel, raw_imp, base_rev)


ZX_LIBRARY_BAZEL_MACROS = {
    "cc_shared_library_zx",
    "cc_source_library_zx",
    "cc_static_library_zx",
    "idk_cc_shared_library_zx",
    "idk_cc_source_library_zx",
    "idk_cc_static_library_zx",
}


# Collect (bazel_dep_norm, rewritten_lib_norm) pairs from zx_library.bzl :headers / .as-needed
# dependency rewrites on *_zx C++ library macros.
def _collect_zx_macro_rewritten_dep_pairs(wdir, rel_bz, tname, pkg_rel):
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return set()
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return set()
    pairs = set()
    lines = bz_text.splitlines()
    for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz):
        if bt["name"] != tname or bt.get("rule") not in ZX_LIBRARY_BAZEL_MACROS:
            continue
        raw_labels = list(bt.get("deps", ()))
        start_ln = max(1, bt.get("line", 1))
        _, end_ln = _bazel_target_lines_with_leading_comments(lines, bt)
        block_text = "\n".join(lines[start_ln - 1 : end_ln])
        for attr in BAZEL_DEP_LIST_ATTRS:
            for am in re.finditer(
                rf"(?m)^\s*{re.escape(attr)}\s*=\s*\[([^\]]*)\]", block_text
            ):
                raw_labels.extend(re.findall(r'"([^"]+)"', am.group(1)))
        for raw in raw_labels:
            c = _canon_dep_label(raw, pkg_rel)
            if not c or not c.startswith("//") or ":" not in c:
                continue
            dep_pkg, _, dep_name = c[2:].partition(":")
            main_raw = ""
            if dep_name == "headers":
                main_raw = f"//{dep_pkg}"
            elif dep_name.endswith(".headers"):
                main_raw = f"//{dep_pkg}:{dep_name[:-len('.headers')]}"
            elif dep_name.endswith(".as-needed"):
                main_raw = f"//{dep_pkg}:{dep_name[:-len('.as-needed')]}"
            if main_raw:
                mc = _canon_dep_label(main_raw, pkg_rel)
                if mc:
                    pairs.add(
                        (_norm_vendor_crate_label(c), _norm_vendor_crate_label(mc))
                    )
    return pairs


# Verify whether Bazel-only unmatched deps come from a shared `select(...)` list
# that was already present in conditional GN `deps` at base_rev and synced via bazel2gn.
def _is_conditional_select_dep_false_positive(
    wdir, pkg_rel, base_rev, bz_canon, rel_bz="", tname=""
):
    if not wdir or not pkg_rel or not bz_canon:
        return False
    bz_norms = {_norm_vendor_crate_label(c) for c in bz_canon}
    if rel_bz and tname:
        select_norms = _collect_bazel_target_select_dep_norms(
            wdir, rel_bz, pkg_rel, tname
        )
        if not (bz_norms <= select_norms):
            return False
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    if not base_gn:
        return False
    clean_base = pcl.blank_comments(base_gn)
    base_norms = {
        _norm_vendor_crate_label(c)
        for raw in re.findall(r'"((?:[^"\\]|\\.)*)"', clean_base)
        for c in (_canon_dep_label(raw, pkg_rel),)
        if c
    }
    if not (bz_norms <= base_norms):
        for raw_imp in re.findall(r'\bimport\(\s*"([^"$]+)"\s*\)', clean_base):
            gni_txt, gni_dir = _read_imported_gni_text(wdir, pkg_rel, raw_imp, base_rev)
            if not gni_txt:
                continue
            for raw in re.findall(r'"((?:[^"\\]|\\.)*)"', pcl.blank_comments(gni_txt)):
                for ctx_dir in (pkg_rel, gni_dir):
                    c = _canon_dep_label(raw, ctx_dir)
                    if c:
                        base_norms.add(_norm_vendor_crate_label(c))
        if not (bz_norms <= base_norms):
            return False
    gn_path = _resolve_pkg_gn_path(wdir, pkg_rel)
    if os.path.isfile(gn_path):
        try:
            with open(gn_path, encoding="utf-8") as gf:
                cur_gn = gf.read()
        except OSError:
            cur_gn = ""
        if pcl.has_sentinel(cur_gn):
            _, below = pcl.split_sentinel(cur_gn)
            t_blocks = (
                [gt for gt in pcl.extract_gn_targets(below) if gt["name"] == tname]
                if tname
                else []
            )
            scan_text = (
                "\n".join(gt["clean_body"] for gt in t_blocks)
                if t_blocks
                else pcl.blank_comments(below)
            )
            below_norms = {
                _norm_vendor_crate_label(c)
                for raw in re.findall(r'"((?:[^"\\]|\\.)*)"', scan_text)
                for c in (_canon_dep_label(raw, pkg_rel),)
                if c
            }
            return bz_norms <= below_norms
    return True


# Verify that `tname` is a Go rule in BUILD.bazel whose same-named GN target lives
# below the BAZEL2GN SENTINEL of the package BUILD.gn (i.e. generated by bazel2gn),
# so GN/Bazel dep list differences are only label spelling or strict Go imports.
def _is_sentinel_synced_go_target_in_wdir(wdir, rel_bz, pkg_rel, tname):
    if not wdir or not tname:
        return False
    try:
        with open(os.path.join(wdir, rel_bz), encoding="utf-8") as bf:
            bz_text = bf.read()
        with open(os.path.join(wdir, pkg_rel, "BUILD.gn"), encoding="utf-8") as gf:
            gn_text = gf.read()
    except OSError:
        return False
    is_go = any(
        bt.get("name") == tname and str(bt.get("rule", "")).startswith("go_")
        for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz)
    )
    if not is_go or not pcl.has_sentinel(gn_text):
        return False
    _, below = pcl.split_sentinel(gn_text)
    return any(
        gt.get("name") == tname and str(gt.get("type", "")).startswith("go_")
        for gt in pcl.extract_gn_targets(below)
    )


NON_RUST_BAZEL_RULES_OMITTING_CRATE_DEPS = {
    "cc_binary",
    "cc_library",
    "cc_test",
    "fx_cc_binary",
    "fx_cc_library",
    "fx_cc_library_headers",
    "fx_cc_test",
    "fx_cc_test_binary",
    "fx_component",
    "fx_package",
    "fx_test",
    "fx_test_component",
    "fx_unittest_component",
    "fx_unittest_package",
}


# Check whether an unmatched GN dependency on a non-Rust Bazel target resolves to a Rust
# crate (used in GN only for transitive expect_includes metadata) that Bazel rules reject.
def _is_cross_lang_rust_dep_on_non_rust_target(wdir, rel_bz, tname, gn_canon, base_rev=""):
    if not wdir or not gn_canon:
        return False
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return False
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return False
    t_rule = None
    for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz):
        if bt["name"] == tname:
            t_rule = bt["rule"]
            break
    if t_rule not in NON_RUST_BAZEL_RULES_OMITTING_CRATE_DEPS:
        return False
    for g_lbl in gn_canon:
        if _is_bazel_rust_crate_target(wdir, g_lbl):
            continue
        dep_pkg, _, dep_name = g_lbl[2:].partition(":")
        gn_text = _read_dep_pkg_gn(wdir, dep_pkg, base_rev)
        if any(
            gt["name"] == dep_name
            and gt["tmpl"] in ("rustc_library", "rustc_proc_macro")
            for gt in pcl.extract_gn_targets(gn_text)
        ):
            continue
        return False
    return True


# Expand GN `foreach(loop_var, list_var)` and local/imported `.gni` string/list variable
# interpolations (`$var` / `${var}`) in unmatched GN dependency labels from base `BUILD.gn`.
def _expand_gn_foreach_or_var_dep_items(
    gn_items, wdir, pkg_rel, base_rev="", tname=""
):
    if not gn_items or not any("$" in s for s in gn_items):
        return gn_items, False
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    return pcl.expand_gn_foreach_or_var_dep_items(
        gn_items,
        wdir,
        pkg_rel,
        base_rev=base_rev,
        tname=tname,
        base_gn_text=base_gn or None,
    )


RUST_TARGET_RULES_OMITTING_UNUSED_CC = {
    "ffx_plugin",
    "ffx_tool",
    "host_rustc_test",
    "idk_ffx_tool",
    "idk_rustc_binary_host_tool",
    "rust_binary",
    "rust_library",
    "rust_proc_macro",
    "rust_test",
    "rustc_binary",
    "rustc_binary_host_tool",
    "rustc_library",
    "rustc_proc_macro",
    "rustc_test",
}

CC_DEP_GN_TEMPLATES = {
    "cc_library",
    "fx_cc_library",
    "fx_cc_library_headers",
    "idk_cc_shared_library",
    "idk_cc_source_library",
    "idk_cc_static_library",
    "library_headers",
    "loadable_module",
    "sdk_shared_library",
    "sdk_source_set",
    "sdk_static_library",
    "shared_library",
    "source_set",
    "static_library",
    "zircon_library",
    "zx_library",
}

CC_DEP_BAZEL_RULES = {
    "cc_library",
    "cc_shared_library_zx",
    "fx_cc_library",
    "fx_cc_library_headers",
    "idk_cc_shared_library",
    "idk_cc_shared_library_zx",
    "idk_cc_source_library",
    "idk_cc_source_library_zx",
    "idk_cc_static_library",
    "idk_cc_static_library_zx",
}


# Extract (template_name, body_text) for GN target definitions matching target_name.
def _gn_target_blocks_for_name(gn_text, target_name):
    if not gn_text:
        return []
    clean = re.sub(
        r'("(?:\\.|[^"\\])*")|#[^\n]*',
        lambda m: m.group(1) or (" " * len(m.group(0))),
        gn_text,
    )
    pat = re.compile(
        r'(?m)^\s*([A-Za-z_]\w*)\(\s*"' + re.escape(target_name) + r'"\s*\)\s*\{'
    )
    blocks = []
    for m in pat.finditer(clean):
        idx, depth, in_str = m.end(), 1, False
        while idx < len(clean) and depth > 0:
            ch = clean[idx]
            if in_str:
                if ch == "\\":
                    idx += 2
                    continue
                in_str = ch != '"'
            elif ch == '"':
                in_str = True
            elif ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
            idx += 1
        blocks.append((m.group(1), clean[m.end() : max(m.end(), idx - 1)]))
    return blocks


# Check whether any .rs source file in pkg_rel declares extern FFI blocks or #[link].
def _pkg_rust_sources_declare_ffi(wdir, pkg_rel):
    pkg_full = os.path.join(wdir, pkg_rel) if pkg_rel else wdir
    if not os.path.isdir(pkg_full):
        return True
    found_rs = False
    ffi_re = re.compile(r'\bextern\s+"(?:C|system|cdecl|efiapi)"|#\s*\[\s*link\b')
    for root, _, files in os.walk(pkg_full):
        rel_root = os.path.relpath(root, pkg_full)
        if rel_root != "." and os.path.isfile(os.path.join(root, "BUILD.bazel")):
            continue
        for fname in files:
            if not fname.endswith(".rs"):
                continue
            found_rs = True
            try:
                with open(os.path.join(root, fname), encoding="utf-8") as rf:
                    rs_txt = rf.read()
            except OSError:
                return True
            if ffi_re.search(rs_txt):
                return True
    return not found_rs


# Check whether canon_lbl resolves exclusively to C/C++ library/header targets
# (directly or via pure GN forwarding groups) without linker-flag side effects.
def _gn_label_resolves_to_non_rust_cc(wdir, canon_lbl, base_rev="", depth=0):
    if depth > 4 or not canon_lbl or not canon_lbl.startswith("//"):
        return False
    if _is_bazel_rust_crate_target(wdir, canon_lbl):
        return False
    dep_pkg, _, dep_name = canon_lbl[2:].partition(":")
    if not dep_pkg or not dep_name:
        return False
    b_rule = ""
    bz_path = os.path.join(wdir, dep_pkg, "BUILD.bazel")
    if os.path.isfile(bz_path):
        try:
            with open(bz_path, encoding="utf-8") as bf:
                dep_bz = bf.read()
            for bt in pcl.extract_bazel_targets(dep_bz, filename=bz_path):
                if bt["name"] == dep_name:
                    b_rule = bt["rule"]
                    break
        except OSError:
            b_rule = ""
    gn_path = _resolve_pkg_gn_path(wdir, dep_pkg)
    gn_text = ""
    if os.path.isfile(gn_path):
        try:
            with open(gn_path, encoding="utf-8") as gf:
                gn_text = gf.read()
        except OSError:
            gn_text = ""
    if not gn_text:
        gn_text = _read_dep_pkg_gn(wdir, dep_pkg, base_rev)
    blocks = _gn_target_blocks_for_name(gn_text, dep_name)
    if not blocks:
        return b_rule in CC_DEP_BAZEL_RULES
    for tmpl, body in blocks:
        if re.search(
            r"(?<![\w.])(?:ldflags|libs|rustflags|all_dependent_configs)\s*\+?=",
            body,
        ):
            return False
        if tmpl in CC_DEP_GN_TEMPLATES:
            continue
        if tmpl == "group":
            sub_deps = []
            for dm in re.finditer(
                r"(?<![\w.])(?:public_deps|deps)\s*\+?=\s*\[([^\]]*)\]", body
            ):
                sub_deps.extend(re.findall(r'"([^"$]+)"', dm.group(1)))
            if not sub_deps:
                return False
            for raw_sub in sub_deps:
                sub_canon = _canon_dep_label(raw_sub, dep_pkg)
                if not sub_canon or not _gn_label_resolves_to_non_rust_cc(
                    wdir, sub_canon, base_rev, depth + 1
                ):
                    return False
            continue
        return False
    return True


# Check whether an unmatched GN dependency on a pure-Rust target is an unused C/C++
# library/header dependency pruned during migration (and synced out of BUILD.gn).
def _is_unused_cc_dep_on_rust_target(
    wdir, rel_bz, pkg_rel, tname, gn_canon, base_rev=""
):
    if not wdir or not gn_canon:
        return False
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return False
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return False
    t_bt = None
    for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz):
        if bt["name"] == tname:
            t_bt = bt
            break
    if (
        not t_bt
        or t_bt["rule"] not in RUST_TARGET_RULES_OMITTING_UNUSED_CC
        or "non_rust_deps" in t_bt.get("attrs", ())
    ):
        return False
    gn_path = _resolve_pkg_gn_path(wdir, pkg_rel)
    if os.path.isfile(gn_path):
        try:
            with open(gn_path, encoding="utf-8") as gf:
                gn_text = gf.read()
        except OSError:
            return False
        has_sent = pcl.has_sentinel(gn_text)
        pre_gn = (
            gn_text.split("## BAZEL2GN SENTINEL", 1)[0] if has_sent else gn_text
        )
        pre_targets = pcl.extract_gn_targets(pre_gn)
        if any(
            gt["name"] == tname
            and gt["tmpl"] not in ("bazel_host_tool", "bazel_ffx_tool", "group")
            for gt in pre_targets
        ):
            return False
        if not has_sent and not (
            t_bt["rule"]
            in (
                "ffx_tool",
                "idk_ffx_tool",
                "idk_rustc_binary_host_tool",
                "rustc_binary_host_tool",
            )
            and any(
                gt["tmpl"] in ("bazel_host_tool", "bazel_ffx_tool")
                for gt in pre_targets
            )
        ):
            return False
    if _pkg_rust_sources_declare_ffi(wdir, pkg_rel):
        return False
    return all(
        _gn_label_resolves_to_non_rust_cc(wdir, g_lbl, base_rev)
        for g_lbl in gn_canon
    )


# Collect canonical `aspect_hints` labels on Bazel target `tname` (such as
# `expect_includes` targets synced to GN `deps` below `## BAZEL2GN SENTINEL`).
def _collect_bazel_target_aspect_hints(wdir, rel_bz, tname, pkg_rel):
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return set()
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return set()
    var_table = _parse_bazel_var_table(bz_text, filename=rel_bz)
    hints = set()
    for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz):
        if bt["name"] != tname:
            continue
        raw_hints = pcl._extract_ast_strings(
            bt.get("keywords", {}).get("aspect_hints"), var_table
        )
        for raw in raw_hints:
            c = _canon_dep_label(raw, pkg_rel)
            if c:
                hints.add(_norm_vendor_crate_label(c))
    return hints


GN_CODE_DEP_ATTRS = (
    "deps",
    "public_deps",
    "proc_macro_deps",
    "non_rust_deps",
    "link_deps",
    "data_deps",
    "non_test_deps",
    "args_deps",
    "library_deps",
    "libraries",
)
GN_FORWARD_VARS_RE = re.compile(
    r'(?<![\w.])forward_variables_from\(\s*([A-Za-z_]\w*)\s*,\s*'
    r'("\*"|\[[^\]]*\])\s*(?:,\s*(\[[^\]]*\]))?\s*\)'
)


# Parse a GN `[...]` or `+`-joined list variable expression starting at `body[start_idx]`.
def _parse_gn_list_expr(body, start_idx, gn_vars):
    items, idx, n = [], start_idx, len(body)
    while idx < n:
        while idx < n and body[idx].isspace():
            idx += 1
        if idx >= n:
            break
        if body[idx] == "[":
            end_b = pcl.find_closing_delim(body, idx, "[", "]")
            items.extend(re.findall(r'"((?:[^"\\]|\\.)*)"', body[idx + 1 : end_b]))
            idx = end_b + 1
        else:
            id_m = re.match(r"[A-Za-z_]\w*", body[idx:])
            if not id_m:
                break
            items.extend(gn_vars.get(id_m.group(0), ()))
            idx += id_m.end()
        while idx < n and body[idx].isspace():
            idx += 1
        if idx < n and body[idx] == "+":
            idx += 1
        else:
            break
    return items


# Extract file-level GN list variables and scope literals outside target blocks.
def _extract_gn_scope_and_var_tables(gn_text):
    code = pcl.blank_comments(gn_text)
    gt_all = pcl.extract_gn_targets(gn_text)
    spans = [(gt["start"], gt["end"]) for gt in gt_all]
    gn_vars = {}
    for vm in re.finditer(r"(?m)^\s*([A-Za-z_]\w*)\s*(\+?=)\s*\[", code):
        if any(ts <= vm.start() < te for ts, te in spans):
            continue
        b_open = vm.end() - 1
        b_close = pcl.find_closing_delim(code, b_open, "[", "]")
        vals = re.findall(r'"((?:[^"\\]|\\.)*)"', code[b_open + 1 : b_close])
        if vm.group(2) == "+=" and vm.group(1) in gn_vars:
            gn_vars[vm.group(1)].extend(vals)
        else:
            gn_vars[vm.group(1)] = vals
    gn_scopes = {}
    for sm in re.finditer(r"(?m)^\s*([A-Za-z_]\w*)\s*=\s*\{", code):
        if any(ts <= sm.start() < te for ts, te in spans):
            continue
        b_open = sm.end() - 1
        b_close = pcl.find_closing_delim(code, b_open, "{", "}")
        gn_scopes[sm.group(1)] = code[b_open + 1 : b_close]
    return gt_all, gn_vars, gn_scopes


# Collect GN code dep lists from `body`, expanding `forward_variables_from(<scope>, ...)`.
def _collect_gn_body_code_deps(body, gn_vars, gn_scopes, seen=()):
    res = {}
    if gn_scopes and len(seen) < 5:
        for fm in GN_FORWARD_VARS_RE.finditer(body):
            sname = fm.group(1)
            if sname in seen or sname not in gn_scopes:
                continue
            wanted = (
                None
                if fm.group(2) == '"*"'
                else set(re.findall(r'"((?:[^"\\]|\\.)*)"', fm.group(2)))
            )
            excluded = set(re.findall(r'"((?:[^"\\]|\\.)*)"', fm.group(3) or ""))
            sub_res = _collect_gn_body_code_deps(
                gn_scopes[sname], gn_vars, gn_scopes, seen + (sname,)
            )
            for attr, items in sub_res.items():
                if attr in excluded or (wanted is not None and attr not in wanted):
                    continue
                res.setdefault(attr, []).extend(items)
    attr_alt = "|".join(GN_CODE_DEP_ATTRS)
    for m in re.finditer(rf"(?<![\w.])({attr_alt})\s*\+?=\s*", body):
        res.setdefault(m.group(1), []).extend(
            _parse_gn_list_expr(body, m.end(), gn_vars)
        )
    return res


# Collect canonical effective GN code dependencies of target `tname` at `base_rev`.
def _collect_base_gn_target_code_deps(wdir, pkg_rel, base_rev, tname):
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    if not base_gn:
        return []
    gt_all, gn_vars, gn_scopes = _extract_gn_scope_and_var_tables(base_gn)
    t_blocks = [gt for gt in gt_all if gt["name"] == tname]
    if not t_blocks:
        return []
    canon_set = set()
    attr_alt = "|".join(GN_CODE_DEP_ATTRS)
    for gt in t_blocks:
        body = gt["clean_body"]
        by_attr = _collect_gn_body_code_deps(body, gn_vars, gn_scopes)
        flat = list(body)
        i, n, in_s = 0, len(body), False
        while i < n:
            ch = body[i]
            if in_s:
                if ch == "\\":
                    i += 2
                    continue
                in_s = ch != '"'
            elif ch == '"':
                in_s = True
            elif ch == "{":
                end_b = pcl.find_closing_delim(body, i, "{", "}")
                for k in range(i, min(n, end_b + 1)):
                    flat[k] = " "
                i = end_b + 1
                continue
            i += 1
        flat_str = "".join(flat)
        rem_by_attr = {}
        for rm in re.finditer(rf"(?<![\w.])({attr_alt})\s*-=\s*", flat_str):
            rem_by_attr.setdefault(rm.group(1), set()).update(
                c
                for s in _parse_gn_list_expr(flat_str, rm.end(), gn_vars)
                for c in (_canon_dep_label(s, pkg_rel),)
                if c
            )
        for attr, items in by_attr.items():
            rem_set = rem_by_attr.get(attr, set())
            for raw in items:
                c = _canon_dep_label(raw, pkg_rel)
                if c and c not in rem_set:
                    canon_set.add(c)
    return sorted(canon_set)


# Check whether dep_alignment WARNING is caused by `forward_variables_from(...)` or
# file-level GN list variables combined with pure GN forwarding-group expansions.
def _is_forwarded_gn_scope_dep_false_positive(
    wdir, rel_bz, pkg_rel, base_rev, tname, unmatched_gn_canon, unmatched_bz_canon
):
    if not wdir or not tname:
        return False
    base_gn_canon = _collect_base_gn_target_code_deps(wdir, pkg_rel, base_rev, tname)
    if not base_gn_canon:
        return False
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return False
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return False
    bz_matches = [
        bt
        for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz)
        if bt["name"] == tname
    ]
    if not bz_matches:
        return False
    if not any(bt.get("has_bazel2gn_skip") for bt in bz_matches):
        gn_path = _resolve_pkg_gn_path(wdir, pkg_rel)
        if os.path.isfile(gn_path):
            try:
                with open(gn_path, encoding="utf-8") as gf:
                    cur_gn = gf.read()
            except OSError:
                cur_gn = ""
            if pcl.has_sentinel(cur_gn):
                _, below = pcl.split_sentinel(cur_gn)
                if not any(
                    gt["name"] == tname for gt in pcl.extract_gn_targets(below)
                ):
                    return False
    existing_bz, overwrites, raw_attr_deps = _collect_bazel_target_dep_context(
        wdir, rel_bz, tname, pkg_rel
    )
    aspect_hint_deps = _collect_bazel_target_aspect_hints(
        wdir, rel_bz, tname, pkg_rel
    )
    bz_norm_set = {_norm_vendor_crate_label(c) for c in unmatched_bz_canon}
    stop_set = bz_norm_set | existing_bz | aspect_hint_deps | raw_attr_deps
    if not stop_set:
        return False
    base_norm_set = {_norm_vendor_crate_label(c) for c in base_gn_canon}
    if unmatched_gn_canon and not (
        {_norm_vendor_crate_label(c) for c in unmatched_gn_canon} <= base_norm_set
    ):
        return False
    expanded_gn = set()
    for g_lbl in base_gn_canon:
        g_norm = _norm_vendor_crate_label(g_lbl)
        if g_norm in stop_set:
            expanded_gn.add(g_norm)
        elif g_norm in overwrites and (overwrites[g_norm] & stop_set):
            expanded_gn.update(overwrites[g_norm] & stop_set)
        else:
            exp = _expand_pure_gn_forwarding_group(g_lbl, wdir, base_rev, stop_set)
            if exp:
                expanded_gn.update(exp)
            elif _is_cross_lang_rust_dep_on_non_rust_target(
                wdir, rel_bz, tname, [g_lbl], base_rev
            ) or _is_unused_cc_dep_on_rust_target(
                wdir, rel_bz, pkg_rel, tname, [g_lbl], base_rev
            ):
                continue
            else:
                return False
    return expanded_gn <= stop_set and bz_norm_set <= expanded_gn



# Collect canonical GN sibling labels bundled into an external Bazel repository target
# when third_party_target_map.json lists sibling @repo//:sub -> //pkg:sub entries whose
# target names do not exist separately in the repository's BUILD.bazel (e.g. GoogleMock
# compiled directly into @com_google_googletest//:gtest and :gtest_main).
def _bundled_ext_repo_gn_deps(wdir, bz_items):
    bundled = set()
    if not wdir or not bz_items:
        return bundled
    tp_map = _load_third_party_target_map(wdir)
    if not tp_map:
        return bundled
    for raw in bz_items:
        lbl = raw.strip().strip('"').strip("'")
        if lbl.startswith("@@"):
            lbl = lbl[1:]
        if not lbl.startswith("@") or lbl.startswith("@//") or "//:" not in lbl:
            continue
        mapped = tp_map.get(lbl)
        if not mapped or not mapped.startswith("//"):
            continue
        repo_prefix, bz_tname = lbl.split("//:", 1)
        gn_pkg = mapped[2:].split(":", 1)[0].strip("/")
        repo_bz_text = ""
        for cand_rel in (f"{gn_pkg}/src/BUILD.bazel", f"{gn_pkg}/BUILD.bazel"):
            cand_path = os.path.join(wdir, cand_rel)
            if os.path.isfile(cand_path):
                try:
                    with open(cand_path, encoding="utf-8") as rf:
                        repo_bz_text = rf.read()
                    break
                except OSError:
                    pass
        if not repo_bz_text:
            continue
        defined_names = {
            bt["name"]
            for bt in pcl.extract_bazel_targets(repo_bz_text, filename="BUILD.bazel")
        }
        if bz_tname not in defined_names:
            continue
        is_main = bz_tname.endswith("_main")
        for other_bz, other_gn in tp_map.items():
            if not other_bz.startswith(repo_prefix + "//:"):
                continue
            other_tname = other_bz.split("//:", 1)[1]
            if other_tname in defined_names or (other_tname.endswith("_main") != is_main):
                continue
            c = _canon_dep_label(other_gn, gn_pkg)
            if c and c.startswith(f"//{gn_pkg}:"):
                bundled.add(_norm_vendor_crate_label(c))
    return bundled


# Check whether unmatched GN/Bazel googletest/googlemock labels are equivalent because
# @com_google_googletest//:gtest bundles gtest + gmock and :gtest_main bundles
# gtest_main + gmock_main (with optional # @bazel2gn:raw_attribute: in dual builds).
def _is_bundled_googletest_dep_match(
    gn_norm_set, bz_norm_set, existing_bz, raw_attr_deps
):
    if not gn_norm_set:
        return False
    gtest_lbl = "//third_party/googletest:gtest"
    gmock_lbl = "//third_party/googletest:gmock"
    gtest_main_lbl = "//third_party/googletest:gtest_main"
    gmock_main_lbl = "//third_party/googletest:gmock_main"
    gtest_pair = {gtest_lbl, gmock_lbl}
    main_pair = {gtest_main_lbl, gmock_main_lbl}
    all_bz = bz_norm_set | existing_bz
    covered_bz = set()
    bundled_gn = set()
    if gtest_lbl in all_bz and (
        gtest_lbl not in bz_norm_set or bool(gn_norm_set & gtest_pair)
    ):
        covered_bz.add(gtest_lbl)
        bundled_gn.update(gtest_pair)
    if gtest_main_lbl in all_bz and (
        gtest_main_lbl not in bz_norm_set or bool(gn_norm_set & main_pair)
    ):
        covered_bz.add(gtest_main_lbl)
        bundled_gn.update(gtest_pair | main_pair)
    if not (gn_norm_set & {gmock_lbl, gmock_main_lbl}):
        return False
    if not (bz_norm_set <= (covered_bz | gn_norm_set)):
        return False
    allowed_gn = bundled_gn | bz_norm_set | existing_bz | raw_attr_deps
    return gn_norm_set <= allowed_gn


# Check whether dep_alignment WARNING is a verified label-normalization, pure GN
# forwarding-group expansion, conditional select(), Python library_deps/libraries rename,
# unused C/C++ dep on a pure Rust target, bundled third_party repo target,
# @bazel2gn:path_overwrite, or @bazel2gn:raw_attribute false positive.
def is_verified_dep_alignment_false_positive(finding, wdir="", base_rev=""):
    """Returns (target_name, kind) when unmatched GN/Bazel dep lists are equivalent."""
    if finding.get("category") != "dep_alignment":
        return None
    if finding.get("severity") != "WARNING":
        return None
    rel_bz = finding.get("file", "")
    if not rel_bz.endswith("BUILD.bazel"):
        return None
    pkg_rel = os.path.dirname(rel_bz).strip("/")
    m_bz_only = DEP_ALIGN_BAZEL_ONLY_RE.match(finding.get("message", ""))
    if m_bz_only:
        tname = m_bz_only.group(1)
        bz_items = [s.strip() for s in m_bz_only.group(2).split(",") if s.strip()]
        bz_canon = [_canon_dep_label(s, pkg_rel) for s in bz_items]
        if (
            wdir
            and pkg_rel
            and bz_canon == [f"//{pkg_rel}:{tname}_args"]
            and any(
                gt["name"] == tname and gt["tmpl"] == "ffx_plugin"
                for gt in pcl.extract_gn_targets(
                    _read_base_pkg_gn(wdir, pkg_rel, base_rev)
                )
            )
        ):
            return (tname, "decomposed_ffx_plugin_args")
        if (
            bz_canon
            and None not in bz_canon
            and _is_conditional_select_dep_false_positive(
                wdir, pkg_rel, base_rev, bz_canon, rel_bz=rel_bz, tname=tname
            )
        ):
            return (tname, "conditional_select")
        if _is_sentinel_synced_go_target_in_wdir(wdir, rel_bz, pkg_rel, tname):
            return (tname, "go_strict_deps")
        if bz_canon and None not in bz_canon and wdir:
            base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
            py_gn_items = []
            for gt in pcl.extract_gn_targets(base_gn):
                if gt["name"] != tname:
                    continue
                for dm in re.finditer(
                    r"(?<![\w.])(?:library_deps|libraries|deps|public_deps)\s*\+?=\s*\[([^\]]*)\]",
                    gt["clean_body"],
                ):
                    py_gn_items.extend(re.findall(r'"([^"]+)"', dm.group(1)))
            py_gn_canon = [_canon_dep_label(s, pkg_rel) for s in py_gn_items]
            if py_gn_canon and None not in py_gn_canon and set(py_gn_canon) == set(bz_canon):
                return (tname, "slash_or_shorthand")
            if _is_forwarded_gn_scope_dep_false_positive(
                wdir, rel_bz, pkg_rel, base_rev, tname, [], bz_canon
            ):
                return (tname, "forwarded_gn_scope")
        return None
    m = DEP_ALIGN_UNMATCHED_RE.match(finding.get("message", ""))
    if not m:
        return None
    tname = m.group(1)
    raw_gn_items = [s.strip() for s in m.group(2).split(",") if s.strip()]
    bz_items = [s.strip() for s in (m.group(3) or "").split(",") if s.strip()]
    gn_items, expanded_gn_vars = _expand_gn_foreach_or_var_dep_items(
        raw_gn_items, wdir, pkg_rel, base_rev, tname
    )
    gn_canon = [_canon_dep_label(s, pkg_rel) for s in gn_items]
    bz_canon = [_canon_dep_label(s, pkg_rel) for s in bz_items]
    if None in gn_canon or None in bz_canon:
        return None
    if gn_canon and bz_canon and (
        set(gn_canon) == set(bz_canon)
        or (
            expanded_gn_vars
            and {_norm_vendor_crate_label(c) for c in gn_canon}
            == {_norm_vendor_crate_label(c) for c in bz_canon}
        )
    ):
        if any(s.startswith("@") and not s.startswith("@//") for s in bz_items):
            return (tname, "third_party_ext_repo")
        if expanded_gn_vars:
            return (tname, "gn_foreach_expansion")
        return (tname, "slash_or_shorthand")
    if not wdir:
        return None
    existing_bz, overwrites, raw_attr_deps = _collect_bazel_target_dep_context(
        wdir, rel_bz, tname, pkg_rel
    )
    aspect_hint_deps = _collect_bazel_target_aspect_hints(
        wdir, rel_bz, tname, pkg_rel
    )
    existing_bz = existing_bz | aspect_hint_deps
    zx_pairs = _collect_zx_macro_rewritten_dep_pairs(wdir, rel_bz, tname, pkg_rel)
    zx_rewritten_deps = {mc for _, mc in zx_pairs}
    gn_norm_set = {_norm_vendor_crate_label(c) for c in gn_canon}
    bz_norm_set = {_norm_vendor_crate_label(c) for c in bz_canon}
    zx_sources_for_gn = {src for src, mc in zx_pairs if mc in gn_norm_set}
    if (
        not bz_canon
        and gn_canon
        and (gn_norm_set & aspect_hint_deps)
        and gn_norm_set <= (aspect_hint_deps | existing_bz | raw_attr_deps)
    ):
        return (tname, "aspect_hints")
    if (
        gn_canon
        and zx_rewritten_deps
        and bz_norm_set <= (gn_norm_set | zx_sources_for_gn)
        and bool(gn_norm_set & zx_rewritten_deps)
        and gn_norm_set
        <= (bz_norm_set | existing_bz | raw_attr_deps | zx_rewritten_deps)
    ):
        return (tname, "zx_headers_rewrite")
    if _is_bundled_googletest_dep_match(
        gn_norm_set, bz_norm_set, existing_bz, raw_attr_deps
    ):
        return (tname, "bundled_third_party_ext_repo")
    if (
        gn_canon
        and raw_attr_deps
        and bz_norm_set <= gn_norm_set
        and gn_norm_set <= (bz_norm_set | raw_attr_deps | existing_bz)
        and (not bz_canon or bool(gn_norm_set & raw_attr_deps))
    ):
        return (tname, "raw_attribute")
    if _is_sentinel_synced_go_target_in_wdir(wdir, rel_bz, pkg_rel, tname):
        return (tname, "go_strict_deps")
    if not bz_canon and _is_cross_lang_rust_dep_on_non_rust_target(
        wdir, rel_bz, tname, gn_canon, base_rev
    ):
        return (tname, "cross_lang_rust_dep")
    if not bz_canon and _is_unused_cc_dep_on_rust_target(
        wdir, rel_bz, pkg_rel, tname, gn_canon, base_rev
    ):
        return (tname, "unused_cc_dep_on_rust_target")
    if not gn_canon:
        return None
    if not os.path.isfile(os.path.join(wdir, pkg_rel, "BUILD.gn")):
        bundled_gn = _bundled_ext_repo_gn_deps(wdir, bz_items)
        if (
            bundled_gn
            and (gn_norm_set & bundled_gn)
            and gn_norm_set <= (bz_norm_set | existing_bz | bundled_gn)
        ):
            return (tname, "third_party_ext_repo")
    stop_set = bz_norm_set | existing_bz | raw_attr_deps
    expanded_gn = set()
    all_expanded = True
    for g_lbl in gn_canon:
        g_norm = _norm_vendor_crate_label(g_lbl)
        if g_norm in stop_set:
            expanded_gn.add(g_norm)
        elif g_norm in overwrites and (overwrites[g_norm] & stop_set):
            expanded_gn.update(overwrites[g_norm] & stop_set)
        else:
            exp = _expand_pure_gn_forwarding_group(g_lbl, wdir, base_rev, stop_set)
            if not exp:
                all_expanded = False
                break
            expanded_gn.update(exp)
    if all_expanded and expanded_gn <= stop_set and bz_norm_set <= expanded_gn:
        return (tname, "gn_foreach_expansion" if expanded_gn_vars else "forwarding_group")
    if _is_forwarded_gn_scope_dep_false_positive(
        wdir, rel_bz, pkg_rel, base_rev, tname, gn_canon, bz_canon
    ):
        return (tname, "forwarded_gn_scope")
    return None


# Extract top-level Starlark variable assignments for AST string resolution.
def _parse_bazel_var_table(bz_text, filename="<BUILD.bazel>"):
    try:
        tree = ast.parse(bz_text, filename=filename)
    except SyntaxError:
        return {}
    var_table = {}
    for stmt in tree.body:
        if isinstance(stmt, ast.Assign):
            for tgt in stmt.targets:
                if isinstance(tgt, ast.Name):
                    var_table[tgt.id] = stmt.value
    return var_table


# Check whether canon_lbl resolves to a Rust crate/proc-macro target requiring `deps`.
def _is_bazel_rust_crate_target(wdir, canon_lbl):
    if not canon_lbl or not canon_lbl.startswith("//"):
        return False
    if canon_lbl.startswith(
        (
            "//third_party/rust_crates:",
            "//third_party/rust_crates/vendor:",
            "//third_party/rust_crates/forks/",
        )
    ):
        return True
    dep_pkg, _, dep_name = canon_lbl[2:].partition(":")
    if not dep_pkg or not dep_name:
        return False
    if dep_name.endswith(
        ("_rust", "_rust_flex", "_rust_fdomain", "_rust_fdomain_flex", "_rust_next")
    ):
        return True
    bz_path = os.path.join(wdir, dep_pkg, "BUILD.bazel")
    if not os.path.isfile(bz_path):
        return False
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return False
    for bt in pcl.extract_bazel_targets(bz_text, filename=bz_path):
        if bt["name"] == dep_name and (
            bt["rule"] in RUST_CRATE_DEP_RULES or bt["rule"] == "fidl_library"
        ):
            return True
    return False


# Collect code_deps, data_deps, and @bazel2gn:path_overwrite mappings for unit test target.
def _collect_unit_test_bazel_context(wdir, rel_bz, lib_name, test_name, pkg_rel):
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return None
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return None
    var_table = _parse_bazel_var_table(bz_text, filename=rel_bz)
    bz_targets = pcl.extract_bazel_targets(bz_text, filename=rel_bz)
    by_name = {bt["name"]: bt for bt in bz_targets}
    matched_names = set()
    if test_name in by_name:
        matched_names.add(test_name)
        bin_vals = pcl._extract_ast_strings(
            by_name[test_name]["keywords"].get("binary_name"), var_table
        )
        for bv in bin_vals:
            bname = bv.lstrip(":")
            if bname in by_name:
                matched_names.add(bname)
    for bt in bz_targets:
        if bt["rule"] == "wrap_host_rust_test":
            bin_vals = pcl._extract_ast_strings(
                bt["keywords"].get("binary_name"), var_table
            )
            if any(bv.lstrip(":") == test_name for bv in bin_vals):
                matched_names.add(bt["name"])
    if not matched_names:
        return None

    code_deps = set()
    data_deps = set()
    # Runtime test data placed in `data` of a host_rustc_test (forwarded to the
    # inner rustc_test binary) instead of `test_data` (forwarded to the
    # host_test() wrapper). These are real findings, not false positives.
    host_test_misplaced_data = set()
    overwrites = {}
    lines = bz_text.splitlines()
    ow_re = re.compile(r'"([^"]+)"\s*,?\s*#\s*@bazel2gn:path_overwrite:(\S+)')
    def _load_pkg_bz(p_rel):
        if p_rel == pkg_rel:
            return by_name, var_table
        p_path = os.path.join(wdir, p_rel, "BUILD.bazel")
        if not os.path.isfile(p_path):
            return {}, {}
        try:
            with open(p_path, encoding="utf-8") as pf:
                p_txt = pf.read()
        except OSError:
            return {}, {}
        p_vt = _parse_bazel_var_table(p_txt, filename=p_path)
        p_by_name = {
            t["name"]: t for t in pcl.extract_bazel_targets(p_txt, filename=p_path)
        }
        return p_by_name, p_vt

    def _add_crate_owner_deps(raw_crate_lbl):
        cur_canon = _canon_dep_label(raw_crate_lbl, pkg_rel)
        for _ in range(4):
            if not cur_canon or not cur_canon.startswith("//"):
                return
            c_pkg, _, c_name = cur_canon[2:].partition(":")
            c_pkg = c_pkg.strip("/")
            if not c_pkg or not c_name or c_pkg.startswith("third_party/"):
                return
            code_deps.add(_norm_vendor_crate_label(cur_canon))
            c_by_name, c_vt = _load_pkg_bz(c_pkg)
            c_bt = c_by_name.get(c_name)
            c_attrs = BAZEL_CODE_DEP_ATTRS
            if c_bt is None:
                if c_name.endswith("_args") and len(c_name) > 5:
                    c_bt = c_by_name.get(c_name[:-5])
                    c_attrs = ("args_deps", "plugin_deps")
                elif c_name.endswith("_sub_command") and len(c_name) > 12:
                    c_bt = c_by_name.get(c_name[:-12])
                    c_attrs = ("plugin_deps", "args_deps")
                elif c_name.endswith("_suite") and len(c_name) > 6:
                    c_bt = c_by_name.get(c_name[:-6])
            if c_bt is None:
                return
            c_kws = c_bt.get("keywords", {})
            if c_bt.get("rule") == "alias":
                acts = pcl._extract_ast_strings(c_kws.get("actual"), c_vt)
                if not acts:
                    return
                cur_canon = _canon_dep_label(acts[0], c_pkg)
                continue
            for attr in c_attrs:
                for raw in pcl._extract_ast_strings(c_kws.get(attr), c_vt):
                    dc = _canon_dep_label(raw, c_pkg)
                    if dc:
                        code_deps.add(_norm_vendor_crate_label(dc))
            for attr in ("compile_data", "test_data", "test_compile_data"):
                for raw in pcl._extract_ast_strings(c_kws.get(attr), c_vt):
                    dc = _canon_dep_label(raw, c_pkg)
                    if dc:
                        data_deps.add(_norm_vendor_crate_label(dc))
            return

    for t_nm in matched_names:
        bt = by_name[t_nm]
        kws = bt.get("keywords", {})
        for attr in BAZEL_CODE_DEP_ATTRS:
            for raw in pcl._extract_ast_strings(kws.get(attr), var_table):
                c = _canon_dep_label(raw, pkg_rel)
                if c:
                    code_deps.add(_norm_vendor_crate_label(c))
        for raw_crate in pcl._extract_ast_strings(kws.get("crate"), var_table):
            _add_crate_owner_deps(raw_crate)
        for attr in BAZEL_DATA_DEP_ATTRS:
            for raw in pcl._extract_ast_strings(kws.get(attr), var_table):
                c = _canon_dep_label(raw, pkg_rel)
                if not c:
                    continue
                if attr == "data" and bt["rule"] == "host_rustc_test":
                    host_test_misplaced_data.add(_norm_vendor_crate_label(c))
                else:
                    data_deps.add(_norm_vendor_crate_label(c))
        start_ln = max(1, bt.get("line", 1))
        end_ln = min(len(lines), bt.get("end_line", start_ln))
        for ln in lines[start_ln - 1 : end_ln]:
            om = ow_re.search(ln)
            if om:
                bz_c = _canon_dep_label(om.group(1), pkg_rel)
                gn_c = _canon_dep_label(om.group(2), pkg_rel)
                if bz_c and gn_c:
                    overwrites.setdefault(_norm_vendor_crate_label(gn_c), set()).add(
                        _norm_vendor_crate_label(bz_c)
                    )
    if lib_name in by_name:
        lib_kws = by_name[lib_name].get("keywords", {})
        for attr in ("test_data", "test_compile_data"):
            for raw in pcl._extract_ast_strings(lib_kws.get(attr), var_table):
                c = _canon_dep_label(raw, pkg_rel)
                if c:
                    data_deps.add(_norm_vendor_crate_label(c))

    # Expand same-package host_test_data_files / host_test_data_map targets in data_deps.
    local_prefix = f"//{pkg_rel}:" if pkg_rel else "//:"
    for d_lbl in list(data_deps):
        if not d_lbl.startswith(local_prefix):
            continue
        htd = by_name.get(d_lbl[len(local_prefix) :])
        if not htd or htd["rule"] not in ("host_test_data_files", "host_test_data_map"):
            continue
        hkws = htd.get("keywords", {})
        for raw in pcl._extract_ast_strings(hkws.get("srcs"), var_table):
            c = _canon_dep_label(raw, pkg_rel)
            if c:
                data_deps.add(_norm_vendor_crate_label(c))
        fmap = hkws.get("files_map")
        if isinstance(fmap, ast.Name) and fmap.id in var_table:
            fmap = var_table[fmap.id]
        if isinstance(fmap, ast.Dict):
            for vnode in fmap.values:
                for raw in pcl._extract_ast_strings(vnode, var_table):
                    c = _canon_dep_label(raw, pkg_rel)
                    if c:
                        data_deps.add(_norm_vendor_crate_label(c))
    return code_deps, data_deps, overwrites, host_test_misplaced_data - data_deps


_GENERIC_TEST_DATA_SEGMENTS = {
    "test_data",
    "testdata",
    "data",
    "host_test_data",
    "keys",
    "repository",
    "blobs",
    "meta",
    "bin",
    "lib",
}
_pkg_source_blob_cache = {}
_htd_tokens_cache = {}


# Add non-generic staged directory path tokens for host_test_data consumption checks.
def _add_test_data_dir_tokens(tokens, raw_dir):
    dd = (raw_dir or "").strip().strip("/")
    if not dd:
        return
    tokens.add(dd)
    parent = os.path.dirname(dd)
    if parent and parent not in _GENERIC_TEST_DATA_SEGMENTS:
        tokens.add(parent)
    for seg in dd.split("/"):
        if seg and seg not in _GENERIC_TEST_DATA_SEGMENTS:
            tokens.add(seg)


# Read all non-BUILD source files in package `pkg_rel` to verify test_data consumption.
def _package_non_build_source_blob(wdir, pkg_rel):
    key = (wdir, pkg_rel)
    if key not in _pkg_source_blob_cache:
        chunks = []
        root = os.path.join(wdir, pkg_rel) if pkg_rel else wdir
        if os.path.isdir(root):
            for dirpath, dirnames, filenames in os.walk(root):
                dirnames[:] = [
                    dn
                    for dn in dirnames
                    if not dn.startswith(".")
                    and not os.path.isfile(os.path.join(dirpath, dn, "BUILD.bazel"))
                ]
                for fn in filenames:
                    if fn in ("BUILD.bazel", "BUILD.gn", "BUILD"):
                        continue
                    try:
                        with open(
                            os.path.join(dirpath, fn),
                            encoding="utf-8",
                            errors="ignore",
                        ) as sf:
                            chunks.append(sf.read())
                    except OSError:
                        pass
        _pkg_source_blob_cache[key] = "\n".join(chunks)
    return _pkg_source_blob_cache[key]


# Collect staged path tokens for a host_test_data target in BUILD.bazel or BUILD.gn.
def _host_test_data_target_tokens(wdir, base_rev, canon_lbl):
    if not canon_lbl or not canon_lbl.startswith("//") or not wdir:
        return None
    key = (wdir, base_rev, canon_lbl)
    if key in _htd_tokens_cache:
        return _htd_tokens_cache[key]
    dep_pkg, _, dep_name = canon_lbl[2:].partition(":")
    if not dep_pkg or not dep_name:
        _htd_tokens_cache[key] = None
        return None
    tokens = set()
    is_htd = False
    bz_path = os.path.join(wdir, dep_pkg, "BUILD.bazel")
    if os.path.isfile(bz_path):
        try:
            with open(bz_path, encoding="utf-8") as bf:
                bz_text = bf.read()
        except OSError:
            bz_text = ""
        if bz_text:
            var_table = _parse_bazel_var_table(bz_text, filename=bz_path)
            for bt in pcl.extract_bazel_targets(bz_text, filename=bz_path):
                if bt["name"] == dep_name and bt["rule"] in (
                    "host_test_data_files",
                    "host_test_data_map",
                ):
                    is_htd = True
                    kws = bt.get("keywords", {})
                    for dd in pcl._extract_ast_strings(
                        kws.get("dest_dir"), var_table
                    ):
                        _add_test_data_dir_tokens(tokens, dd)
                    fmap = kws.get("files_map")
                    if isinstance(fmap, ast.Name) and fmap.id in var_table:
                        fmap = var_table[fmap.id]
                    if isinstance(fmap, ast.Dict):
                        for knode in fmap.keys:
                            for dkey in pcl._extract_ast_strings(knode, var_table):
                                dclean = dkey.strip().strip("/")
                                _add_test_data_dir_tokens(
                                    tokens, os.path.dirname(dclean)
                                )
                                dbase = os.path.basename(dclean)
                                if (
                                    dbase
                                    and dbase not in _GENERIC_TEST_DATA_SEGMENTS
                                ):
                                    tokens.add(dbase)
                    for src in pcl._extract_ast_strings(kws.get("srcs"), var_table):
                        base = os.path.basename(src.split(":", 1)[-1]).strip()
                        if base and not tokens:
                            tokens.add(base)
    if not is_htd or not tokens:
        gn_text = _read_dep_pkg_gn(wdir, dep_pkg, base_rev)
        for gt in pcl.extract_gn_targets(gn_text):
            if gt["name"] == dep_name and gt["tmpl"] == "host_test_data":
                is_htd = True
                body = gt["clean_body"]
                for om in re.finditer(r"(?<![\w.])outputs\s*\+?=\s*\[", body):
                    close_idx = pcl.find_closing_delim(body, om.end() - 1, "[", "]")
                    for raw_out in re.findall(
                        r'"((?:[^"\\]|\\.)*)"', body[om.end() : close_idx]
                    ):
                        cleaned = re.sub(
                            r"^\$\{?root_(?:out|build)_dir\}?/+", "", raw_out.strip()
                        )
                        cleaned = re.sub(r"/+\{\{[^}]+\}\}.*$", "", cleaned)
                        _add_test_data_dir_tokens(tokens, cleaned)
    res = tokens if (is_htd and tokens) else None
    _htd_tokens_cache[key] = res
    return res


# Check whether canon_lbl is a host_test_data target whose staged paths are unused in pkg_rel
# (both directly in pkg_rel sources and indirectly via helper functions in code_deps).
def _is_unused_host_test_data_in_pkg(wdir, base_rev, pkg_rel, canon_lbl, code_deps=()):
    tokens = _host_test_data_target_tokens(wdir, base_rev, canon_lbl)
    if not tokens:
        return False
    src_blob = _package_non_build_source_blob(wdir, pkg_rel)
    if any(tok in src_blob for tok in tokens):
        return False
    dep_pkg, _, dep_name = canon_lbl[2:].partition(":")
    dest_dirs = {}
    bz_path = os.path.join(wdir, dep_pkg, "BUILD.bazel")
    if os.path.isfile(bz_path):
        try:
            with open(bz_path, encoding="utf-8") as bf:
                bz_text = bf.read()
        except OSError:
            bz_text = ""
        if bz_text:
            var_table = _parse_bazel_var_table(bz_text, filename=bz_path)
            for bt in pcl.extract_bazel_targets(bz_text, filename=bz_path):
                if bt["rule"] in ("host_test_data_files", "host_test_data_map"):
                    dds = pcl._extract_ast_strings(
                        bt.get("keywords", {}).get("dest_dir"), var_table
                    )
                    if dds:
                        dest_dirs[bt["name"]] = dds[0].strip().strip("/")
    dd = dest_dirs.get(dep_name, "")
    parent = os.path.dirname(dd) if dd else ""
    leaf = os.path.basename(dd) if dd else ""
    sibling_leaves = (
        {
            os.path.basename(other_dd)
            for other_dd in dest_dirs.values()
            if other_dd
            and os.path.dirname(other_dd) == parent
            and os.path.basename(other_dd)
        }
        if parent
        else set()
    )
    if len(sibling_leaves) < 2:
        sibling_leaves = set()
    direct_pkgs = []
    hop2_by_pkg = {}
    pkg_bz_cache = {}

    def _get_pkg_bz_map(p_rel):
        if p_rel in pkg_bz_cache:
            return pkg_bz_cache[p_rel]
        p_path = os.path.join(wdir, p_rel, "BUILD.bazel")
        if not os.path.isfile(p_path):
            pkg_bz_cache[p_rel] = ({}, {})
            return pkg_bz_cache[p_rel]
        try:
            with open(p_path, encoding="utf-8") as pf:
                p_txt = pf.read()
        except OSError:
            pkg_bz_cache[p_rel] = ({}, {})
            return pkg_bz_cache[p_rel]
        p_vt = _parse_bazel_var_table(p_txt, filename=p_path)
        p_map = {
            t["name"]: t for t in pcl.extract_bazel_targets(p_txt, filename=p_path)
        }
        pkg_bz_cache[p_rel] = (p_map, p_vt)
        return pkg_bz_cache[p_rel]

    dep_queue = [(cl, 0, None) for cl in (code_deps or ())]
    seen_dep_lbls = set()
    while dep_queue:
        cur_lbl, hop, origin_dp = dep_queue.pop(0)
        resolved_dp = ""
        abt = None
        p_vt = {}
        valid = False
        for _ in range(4):
            if (
                not cur_lbl
                or (cur_lbl, hop, origin_dp) in seen_dep_lbls
                or not cur_lbl.startswith("//")
                or cur_lbl.startswith("//third_party/")
            ):
                break
            seen_dep_lbls.add((cur_lbl, hop, origin_dp))
            dp_raw, _, dn = cur_lbl[2:].partition(":")
            dp = dp_raw.strip("/")
            if not dp:
                break
            dn = dn or os.path.basename(dp)
            if not dn:
                break
            p_map, cur_vt = _get_pkg_bz_map(dp)
            cur_abt = p_map.get(dn)
            if cur_abt is None:
                for suf in ("_args", "_suite", "_sub_command", "_config"):
                    if dn.endswith(suf) and len(dn) > len(suf):
                        cur_abt = p_map.get(dn[: -len(suf)])
                        if cur_abt is not None:
                            break
            if cur_abt and cur_abt.get("rule") == "alias":
                acts = pcl._extract_ast_strings(
                    cur_abt.get("keywords", {}).get("actual"), cur_vt
                )
                nxt = _canon_dep_label(acts[0], dp) if acts else ""
                if nxt and nxt != cur_lbl:
                    cur_lbl = nxt
                    continue
                break
            resolved_dp = dp
            abt = cur_abt
            p_vt = cur_vt
            valid = True
            break
        if not valid or not resolved_dp:
            continue
        if resolved_dp == pkg_rel:
            if hop == 0 and abt:
                akws = abt.get("keywords", {})
                for dattr in ("deps", "args_deps", "plugin_deps", "proc_macro_deps"):
                    for draw in pcl._extract_ast_strings(akws.get(dattr), p_vt):
                        dlbl = _canon_dep_label(draw, resolved_dp)
                        if dlbl:
                            dep_queue.append((dlbl, 0, None))
            continue
        if hop == 0:
            if resolved_dp not in hop2_by_pkg:
                direct_pkgs.append(resolved_dp)
                hop2_by_pkg[resolved_dp] = set()
            if abt:
                akws = abt.get("keywords", {})
                for dattr in ("deps", "args_deps", "plugin_deps", "proc_macro_deps"):
                    for draw in pcl._extract_ast_strings(akws.get(dattr), p_vt):
                        dlbl = _canon_dep_label(draw, resolved_dp)
                        if not dlbl:
                            continue
                        if (
                            dlbl.startswith(f"//{resolved_dp}:")
                            or dlbl == f"//{resolved_dp}"
                        ):
                            dep_queue.append((dlbl, 0, None))
                        else:
                            dep_queue.append((dlbl, 1, resolved_dp))
        elif hop == 1 and origin_dp and resolved_dp != origin_dp:
            hop2_by_pkg.setdefault(origin_dp, set()).add(resolved_dp)

    caller_clean = pcl.strip_rust_comments(src_blob, blank_strings=False)
    eff_leaf = leaf if (sibling_leaves and leaf in sibling_leaves) else None
    other_leaves = (sibling_leaves - {leaf}) if eff_leaf else None
    return not pcl.is_host_test_data_consumed_via_rust_deps(
        wdir,
        caller_clean,
        direct_pkgs,
        hop2_by_pkg,
        tokens,
        leaf=eff_leaf,
        other_leaves=other_leaves,
    )


# Check whether test_name was an explicit standalone `rustc_test("<test_name>")` in base
# BUILD.gn that omitted unused GN template `test_deps` from `<lib_name>`.
def _is_explicit_gn_rustc_test_omitting_template_deps(
    wdir, base_rev, pkg_rel, lib_name, test_name, gn_canon
):
    if not wdir or not pkg_rel or test_name == f"{lib_name}_test":
        return False
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    if not base_gn:
        return False
    blocks = [
        gt
        for gt in pcl.extract_gn_targets(base_gn)
        if gt["name"] == test_name and gt["tmpl"] == "rustc_test"
    ]
    if len(blocks) != 1:
        return False
    test_body_norms = {
        _norm_vendor_crate_label(c)
        for raw in re.findall(r'"((?:[^"\\]|\\.)*)"', blocks[0]["clean_body"])
        for c in (_canon_dep_label(raw, pkg_rel),)
        if c
    }
    return all(_norm_vendor_crate_label(g) not in test_body_norms for g in gn_canon)


# Check whether `test_name` or `lib_name` in `rel_bz` is a Rust target/unit test.
def _is_rust_unit_test_target(wdir, rel_bz, lib_name, test_name):
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return False
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return False
    for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz):
        if bt["name"] in (test_name, lib_name) and bt["rule"] in RUST_UNIT_TEST_RULES:
            return True
    return False


# Check whether canon_lbl is a non-crate GN package/component/resource target that
# cannot be added to Bazel rustc_test(deps = [...]).
def _is_non_crate_gn_pkg_or_component_target(wdir, base_rev, canon_lbl):
    if not canon_lbl or not canon_lbl.startswith("//") or ":" not in canon_lbl:
        return False
    dep_pkg, dep_name = canon_lbl[2:].split(":", 1)
    if not dep_pkg or not dep_name or _is_bazel_rust_crate_target(wdir, canon_lbl):
        return False
    gn_text = _read_dep_pkg_gn(wdir, dep_pkg, base_rev)
    for gt in pcl.extract_gn_targets(gn_text):
        if gt["name"] == dep_name and gt["tmpl"] in (
            "fuchsia_package",
            "fuchsia_package_with_single_component",
            "fuchsia_component",
            "fuchsia_test_component",
            "fuchsia_component_manifest",
            "fuchsia_structured_config_values",
            "resource",
            "resource_group",
            "resource_tree",
        ):
            return True
    return False


# Check whether canon_lbl is a non-crate GN/Bazel binary or host-tool target (which
# provides no CrateInfo for Bazel rustc_test / host_rustc_test deps).
def _is_non_crate_gn_binary_target(wdir, base_rev, canon_lbl):
    if not canon_lbl or not canon_lbl.startswith("//") or ":" not in canon_lbl or not wdir:
        return False
    dep_pkg, dep_name = canon_lbl[2:].split(":", 1)
    if not dep_pkg or not dep_name or _is_bazel_rust_crate_target(wdir, canon_lbl):
        return False
    gn_text = _read_dep_pkg_gn(wdir, dep_pkg, base_rev)
    for gt in pcl.extract_gn_targets(gn_text):
        if gt["name"] == dep_name and gt["tmpl"] in NON_CRATE_GN_BINARY_TEMPLATES:
            return True
        if (
            dep_name.endswith("_host_tool")
            and gt["name"] == dep_name[: -len("_host_tool")]
            and gt["tmpl"] == "ffx_tool"
        ):
            return True
    bz_path = os.path.join(wdir, dep_pkg, "BUILD.bazel")
    if os.path.isfile(bz_path):
        try:
            with open(bz_path, encoding="utf-8") as bf:
                bz_text = bf.read()
        except OSError:
            bz_text = ""
        for bt in pcl.extract_bazel_targets(bz_text, filename=bz_path):
            if bt["name"] == dep_name and bt["rule"] in (
                BAZEL_HOST_TOOL_BINARY_RULES | BAZEL_PLAIN_BINARY_RULES
            ):
                return True
    return False


# Check whether unit_test_parity ERROR/WARNING is a false positive on non-Rust
# runtime/compile test data (`data`/`test_data`/`compile_data`), mapped test deps,
# explicit standalone GN `rustc_test` targets, non-crate GN package/component/binary
# test_deps, or unused GN `host_test_data` `test_deps`.
def is_verified_unit_test_parity_false_positive(finding, wdir="", base_rev=""):
    """Returns (test_name, kind) when reported GN test_deps are carried on test_name."""
    if finding.get("category") != "unit_test_parity":
        return None
    if finding.get("severity") not in ("ERROR", "WARNING"):
        return None
    rel_bz = finding.get("file", "")
    if not rel_bz.endswith("BUILD.bazel") or not wdir:
        return None
    msg = finding.get("message", "")
    m_cf = UNIT_TEST_CRATE_FEATURES_MSG_RE.match(msg)
    if m_cf:
        _, test_name, raw_feats = m_cf.group(1), m_cf.group(2), m_cf.group(3)
        req_feats = [s.strip().strip("'\"") for s in raw_feats.split(",") if s.strip().strip("'\"")]
        bz_path = os.path.join(wdir, rel_bz)
        if not req_feats or not os.path.isfile(bz_path):
            return None
        try:
            bz_text = open(bz_path, encoding="utf-8").read()
        except OSError:
            return None
        for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz):
            if bt["name"] == test_name and "crate_features" in bt.get("attrs", ()):
                cf_node = bt.get("keywords", {}).get("crate_features")
                found_feats = {
                    sub.value
                    for sub in ast.walk(cf_node)
                    if isinstance(sub, ast.Constant) and isinstance(sub.value, str)
                } if cf_node is not None else set()
                if set(req_feats) <= found_feats:
                    return (test_name, "crate_features_expr")
        return None
    m = UNIT_TEST_PARITY_MSG_RE.match(msg)
    if not m:
        return None
    lib_name, raw_list, test_name = m.group(1), m.group(2), m.group(3)
    pkg_rel = os.path.dirname(rel_bz).strip("/")
    gn_items = [s.strip() for s in raw_list.split(",") if s.strip()]
    gn_canon = [_canon_dep_label(s, pkg_rel) for s in gn_items]
    if not gn_canon or None in gn_canon:
        return None
    ctx = _collect_unit_test_bazel_context(wdir, rel_bz, lib_name, test_name, pkg_rel)
    if ctx is None:
        return None
    code_deps, data_deps, overwrites, misplaced_data = ctx
    if any(_norm_vendor_crate_label(g) in misplaced_data for g in gn_canon):
        return (test_name, "data_not_test_data")
    if _is_explicit_gn_rustc_test_omitting_template_deps(
        wdir, base_rev, pkg_rel, lib_name, test_name, gn_canon
    ):
        return (test_name, "explicit_gn_rustc_test")
    is_rust_ut = _is_rust_unit_test_target(wdir, rel_bz, lib_name, test_name)
    stop_set = code_deps | data_deps
    used_runtime_data = False
    dropped_unused_test_data = False
    dropped_non_crate_gn_target = False
    dropped_non_crate_gn_binary = False
    for g_lbl in gn_canon:
        g_norm = _norm_vendor_crate_label(g_lbl)
        if g_norm in code_deps:
            continue
        if g_norm in data_deps and not _is_bazel_rust_crate_target(wdir, g_lbl):
            used_runtime_data = True
            continue
        if g_norm in overwrites:
            ow_targets = overwrites[g_norm]
            if ow_targets & code_deps:
                continue
            ow_data = ow_targets & data_deps
            if ow_data and any(not _is_bazel_rust_crate_target(wdir, b) for b in ow_data):
                used_runtime_data = True
                continue
        if _is_unused_host_test_data_in_pkg(
            wdir, base_rev, pkg_rel, g_lbl, code_deps
        ):
            dropped_unused_test_data = True
            continue
        if _is_non_crate_gn_pkg_or_component_target(wdir, base_rev, g_lbl):
            dropped_non_crate_gn_target = True
            continue
        if is_rust_ut and _is_non_crate_gn_binary_target(wdir, base_rev, g_lbl):
            dropped_non_crate_gn_binary = True
            continue
        exp = _expand_pure_gn_forwarding_group(g_lbl, wdir, base_rev, stop_set)
        if not exp:
            return None
        for e_lbl in exp:
            if e_lbl in code_deps:
                continue
            if e_lbl in data_deps and not _is_bazel_rust_crate_target(wdir, e_lbl):
                used_runtime_data = True
                continue
            if _is_unused_host_test_data_in_pkg(
                wdir, base_rev, pkg_rel, e_lbl, code_deps
            ):
                dropped_unused_test_data = True
                continue
            if _is_non_crate_gn_pkg_or_component_target(wdir, base_rev, e_lbl):
                dropped_non_crate_gn_target = True
                continue
            if is_rust_ut and _is_non_crate_gn_binary_target(wdir, base_rev, e_lbl):
                dropped_non_crate_gn_binary = True
                continue
            return None
    if dropped_non_crate_gn_target:
        return (test_name, "non_crate_gn_target")
    if dropped_non_crate_gn_binary:
        return (test_name, "non_crate_gn_binary")
    if dropped_unused_test_data:
        return (test_name, "unused_host_test_data")
    return (test_name, "runtime_data" if used_runtime_data else "code_or_forwarding")


# Check whether sentinel_drift WARNING is a false positive on a BUILD.gn that
# retains only GN-only bridge/group targets with no GN consumers of BUILD.bazel
# convertible targets.
GN_ONLY_SENTINEL_FREE_TEMPLATES = {
    "bazel_ffx_tool",
    "bazel_fuchsia_package",
    "bazel_host_tool",
    "bazel_test_package",
    "bazel_test_suite",
    "group",
    "host_test_data",
    "install_host_tools",
    "sdk_atom",
    "sdk_host_tool",
}
GN_BAZEL_BRIDGE_TEMPLATES = {
    "bazel_ffx_tool",
    "bazel_fuchsia_package",
    "bazel_host_tool",
    "bazel_test_package",
    "bazel_test_suite",
}


# Read a repo-relative file at `base_rev` from git, returning "" when absent.
def _read_git_file_at_base(wdir, rel_path, base_rev=""):
    if not wdir or not rel_path:
        return ""
    ref = (base_rev or "HEAD").strip()
    try:
        return subprocess.check_output(
            ["git", "-C", wdir, "show", f"{ref}:{rel_path.strip('/')}"],
            stderr=subprocess.DEVNULL,
            text=True,
        )
    except Exception:
        return ""


# Check whether `pkg_rel` is a pre-existing Bazel package outside `target_dirs`
# whose `BUILD.bazel` added no new non-`test_suite` targets in this change.
def _is_collateral_preexisting_bazel_pkg(pkg_rel, cur_bz_text, wdir, base_rev=""):
    pkg_clean = (pkg_rel or "").strip("/")
    if pkg_clean in target_dirs:
        return False, ""
    rel_bz = f"{pkg_clean}/BUILD.bazel" if pkg_clean else "BUILD.bazel"
    base_bz = _read_git_file_at_base(wdir, rel_bz, base_rev)
    if not base_bz.strip():
        return False, ""
    base_pairs = {
        (bt["rule"], bt["name"])
        for bt in pcl.extract_bazel_targets(base_bz, filename=rel_bz)
    }
    cur_non_suite = {
        (bt["rule"], bt["name"])
        for bt in pcl.extract_bazel_targets(cur_bz_text, filename=rel_bz)
        if bt["rule"] not in ("test_suite", "exports_files")
    }
    if not (cur_non_suite <= base_pairs):
        return False, ""
    return True, base_bz


# Canonicalize a named top-level Starlark target call, ignoring collateral
# `visibility`, `HOST_CONSTRAINTS` <-> `HOST_OS_CONSTRAINTS`, and optionally
# label references pointing to migrated `target_dirs` packages.
def _canon_collateral_bazel_target(
    bz_text, tname, filename="<BUILD.bazel>", norm_target_dirs=False
):
    try:
        tree = ast.parse(bz_text, filename=filename)
    except SyntaxError:
        return None

    def _dump_node(node):
        dumped = ast.dump(node)
        if not norm_target_dirs or not target_dirs:
            return dumped
        for td in target_dirs:
            if td:
                dumped = re.sub(
                    r"'//" + re.escape(td) + r"(?:[:/][^']*)?'",
                    "'__TARGET_DIR_REF__'",
                    dumped,
                )
        return dumped

    matches = []
    for stmt in tree.body:
        if not (
            isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)
        ):
            continue
        call = stmt.value
        fn = (
            call.func.id
            if isinstance(call.func, ast.Name)
            else (
                call.func.attr if isinstance(call.func, ast.Attribute) else ""
            )
        )
        kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
        nm = kws.get("name")
        if not (
            isinstance(nm, ast.Constant)
            and isinstance(nm.value, str)
            and nm.value == tname
        ):
            continue
        norm_kws = []
        for k, v in sorted(kws.items()):
            if k == "visibility":
                continue
            if (
                k == "target_compatible_with"
                and isinstance(v, ast.Name)
                and v.id in ("HOST_CONSTRAINTS", "HOST_OS_CONSTRAINTS")
            ):
                norm_kws.append((k, "HOST_COMPAT"))
            else:
                norm_kws.append((k, _dump_node(v)))
        matches.append((fn, [_dump_node(a) for a in call.args], norm_kws))
    return matches if matches else None


COLLATERAL_TARGET_FP_CATEGORIES = {
    "attribute_alignment",
    "dep_alignment",
    "host_compatibility",
    "missing_sources",
    "unit_test_parity",
}
TARGET_HEAD_MSG_RE = re.compile(r'^(?:Target|Unit tests of) "([^"]+)"')


# Check whether a target-level review_diff finding flags an untouched pre-existing
# target (or one modified only to rewire label references to `target_dirs`) in a
# collateral-modified non-target BUILD.bazel package.
def is_preexisting_collateral_target_false_positive(
    finding, wdir="", base_rev=""
):
    if finding.get("category") not in COLLATERAL_TARGET_FP_CATEGORIES:
        return None
    if finding.get("severity") not in ("ERROR", "WARNING"):
        return None
    rel_bz = finding.get("file", "")
    if (
        not (rel_bz == "BUILD" or rel_bz.endswith(("BUILD.bazel", "/BUILD")))
        or not wdir
    ):
        return None
    msg = finding.get("message", "") or ""
    m = TARGET_HEAD_MSG_RE.match(msg)
    if not m:
        return None
    tname = m.group(1)
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return None
    try:
        with open(bz_path, encoding="utf-8") as bf:
            cur_bz = bf.read()
    except OSError:
        return None
    pkg_rel = os.path.dirname(rel_bz).strip("/")
    is_col, base_bz = _is_collateral_preexisting_bazel_pkg(
        pkg_rel, cur_bz, wdir, base_rev
    )
    if not is_col:
        return None
    base_canon = _canon_collateral_bazel_target(
        base_bz, tname, filename=rel_bz
    )
    cur_canon = _canon_collateral_bazel_target(cur_bz, tname, filename=rel_bz)
    if base_canon and base_canon == cur_canon:
        return tname
    if target_dirs and not any(td in msg for td in target_dirs if td):
        base_td_canon = _canon_collateral_bazel_target(
            base_bz, tname, filename=rel_bz, norm_target_dirs=True
        )
        cur_td_canon = _canon_collateral_bazel_target(
            cur_bz, tname, filename=rel_bz, norm_target_dirs=True
        )
        if base_td_canon and base_td_canon == cur_td_canon:
            return tname
    return None


_NO_GN_EQUIV_CACHE = {}
_PRE_RESOLVED_NO_GN_EQUIV_RULES = {
    "fx_packaged_binary",
    "fx_test",
    "fx_test_component",
    "fx_unittest_component",
}


# Load Bazel rule names mapped to `noGNEquivalent` in build/tools/bazel2gn/*.go.
def _load_bazel2gn_no_gn_equiv_rules(wdir):
    if wdir in _NO_GN_EQUIV_CACHE:
        return _NO_GN_EQUIV_CACHE[wdir]
    rules = {
        "cml_shard",
        "exports_files",
        "ffx_tool",
        "fx_bootfs_files_package",
        "fx_package",
        "fx_runner_shard",
        "host_cc_test",
        "host_py_test",
        "host_shac_test",
        "host_test",
        "host_test_data_files",
        "idk_ffx_tool",
        "test_suite",
        "wrap_host_rust_test",
    }
    b2gn_dir = os.path.join(wdir, "build", "tools", "bazel2gn")
    try:
        for fn in sorted(os.listdir(b2gn_dir)):
            if not fn.endswith(".go") or fn.endswith("_test.go"):
                continue
            with open(os.path.join(b2gn_dir, fn), encoding="utf-8") as gf:
                rules.update(
                    re.findall(r'"([A-Za-z0-9_]+)"\s*:\s*noGNEquivalent\b', gf.read())
                )
    except OSError:
        pass
    _NO_GN_EQUIV_CACHE[wdir] = rules
    return rules


def is_verified_sentinel_drift_false_positive(finding, wdir="", base_rev=""):
    """Returns reason kind when sentinel_drift flags non-synced or noGNEquivalent targets."""
    if finding.get("category") != "sentinel_drift":
        return None
    if finding.get("severity") not in ("ERROR", "WARNING"):
        return None
    rel_gn = (finding.get("file", "") or "").strip("/")
    if not rel_gn.endswith("BUILD.gn") or not wdir:
        return None
    gn_path = os.path.join(wdir, rel_gn)
    raw_pkg_rel = os.path.dirname(rel_gn).strip("/")
    pkg_rel = raw_pkg_rel
    bz_path = (
        os.path.join(wdir, raw_pkg_rel, "BUILD.bazel")
        if raw_pkg_rel
        else os.path.join(wdir, "BUILD.bazel")
    )
    if not os.path.isfile(bz_path) and raw_pkg_rel.startswith("build/secondary/"):
        overlaid_rel = raw_pkg_rel[len("build/secondary/") :].strip("/")
        overlaid_bz = (
            os.path.join(wdir, overlaid_rel, "BUILD.bazel")
            if overlaid_rel
            else os.path.join(wdir, "BUILD.bazel")
        )
        if os.path.isfile(overlaid_bz):
            bz_path = overlaid_bz
            pkg_rel = overlaid_rel
    if not (os.path.isfile(gn_path) and os.path.isfile(bz_path)):
        return None
    try:
        with open(gn_path, encoding="utf-8") as gf:
            gn_text = gf.read()
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return None
    if pcl.has_sentinel(gn_text):
        m_sd = re.match(
            r"^Bazel target\(s\)\s*\[([^\]]+)\]\s*without\b",
            (finding.get("message") or "").strip(),
        )
        if not m_sd:
            return None
        missing_names = [
            t.strip().strip('"').strip("'")
            for t in re.split(r"[,\s]+", m_sd.group(1))
            if t.strip().strip('"').strip("'")
        ]
        if not missing_names:
            return None
        no_gn_equiv = _load_bazel2gn_no_gn_equiv_rules(wdir)
        bz_by_name = {
            bt["name"]: bt
            for bt in pcl.extract_bazel_targets(bz_text, filename=bz_path)
        }
        for tname in missing_names:
            bt = bz_by_name.get(tname)
            if not bt:
                return None
            rname = bt["rule"]
            if rname not in no_gn_equiv or rname in _PRE_RESOLVED_NO_GN_EQUIV_RULES:
                return None
            if rname == "fx_package" and "test_components" in bt.get("keywords", {}):
                return None
        return "no_gn_equiv_targets"
    gt_list = pcl.extract_gn_targets(gn_text)
    if gt_list and all(
        gt["tmpl"] in GN_ONLY_SENTINEL_FREE_TEMPLATES for gt in gt_list
    ):
        bridge_names = {
            gt["name"]
            for gt in gt_list
            if gt["tmpl"] in GN_BAZEL_BRIDGE_TEMPLATES
        }
        if bridge_names:
            bridge_derived = set(bridge_names)
            for bname in bridge_names:
                bridge_derived.add(f"{bname}_host_tool")
                bridge_derived.add(f"{bname}_versioned")
            bz_targets = pcl.extract_bazel_targets(bz_text, filename=bz_path)
            non_bridge_bz_names = set()
            for bt in bz_targets:
                bname = bt["name"]
                if bname in bridge_derived:
                    continue
                non_bridge_bz_names.add(bname)
                for sfx in (
                    "_test",
                    "_tests",
                    "_args",
                    "_args_test",
                    "_suite",
                    "_sub_command",
                    "-gn",
                ):
                    non_bridge_bz_names.add(f"{bname}{sfx}")
            has_local_ref = False
            for gt in gt_list:
                if gt["tmpl"] in GN_BAZEL_BRIDGE_TEMPLATES:
                    continue
                for bname in non_bridge_bz_names:
                    pat = (
                        r'"(?::|//'
                        + re.escape(pkg_rel)
                        + r":)"
                        + re.escape(bname)
                        + r'(?:"|\()'
                    )
                    if re.search(pat, gt["clean_body"]):
                        has_local_ref = True
                        break
                if has_local_ref:
                    break
            if not has_local_ref:
                return "gn_only_bridge"
    is_col, _ = _is_collateral_preexisting_bazel_pkg(
        pkg_rel, bz_text, wdir, base_rev
    )
    if is_col:
        base_gn = _read_git_file_at_base(wdir, rel_gn, base_rev)
        if base_gn and not pcl.has_sentinel(base_gn):
            base_gn_names = {
                gt["name"] for gt in pcl.extract_gn_targets(base_gn)
            }
            new_gn_tmpls = {
                gt["tmpl"]
                for gt in gt_list
                if gt["name"] not in base_gn_names
            }
            if new_gn_tmpls <= {"bazel_test_suite", "group"}:
                return "collateral_non_sentinel_pkg"
    return None


# Normalize a GN or Bazel file path or label to a repo-relative path without `//`.
def _norm_repo_file_path(raw, pkg_rel=""):
    s = (raw or "").strip().strip('"').strip("'")
    if not s or "$" in s:
        return ""
    if s.startswith("@//"):
        s = s[1:]
    if s.startswith("//"):
        body = s[2:].replace(":", "/")
        return os.path.normpath(body).replace("\\", "/").lstrip("/")
    if s.startswith(":"):
        s = s[1:]
    joined = os.path.join(pkg_rel, s) if pkg_rel else s
    return os.path.normpath(joined).replace("\\", "/").lstrip("/")


# Extract string literal list items assigned to `attr_name` inside a GN target body.
def _extract_gn_target_list_strings(clean_body, attr_name):
    items = []
    for m in re.finditer(rf"(?<![\w.]){re.escape(attr_name)}\s*\+?=\s*\[", clean_body):
        close_idx = pcl.find_closing_delim(clean_body, m.end() - 1, "[", "]")
        items.extend(
            re.findall(r'"((?:[^"\\]|\\.)*)"', clean_body[m.end() : close_idx])
        )
    return items


# Collect repo-relative paths and basenames staged in test_data or host_test_data_* in BUILD.bazel.
def _collect_bazel_test_data_files(bz_text, pkg_rel, filename="<BUILD.bazel>"):
    var_table = _parse_bazel_var_table(bz_text, filename=filename)
    paths = set()
    basenames = set()
    for bt in pcl.extract_bazel_targets(bz_text, filename=filename):
        kws = bt.get("keywords", {})
        attrs = (
            ("srcs",)
            if bt["rule"] in ("host_test_data_files", "host_test_data_map")
            else ("test_data", "data")
        )
        for attr in attrs:
            for raw in pcl._extract_ast_strings(kws.get(attr), var_table):
                np = _norm_repo_file_path(raw, pkg_rel)
                if np:
                    paths.add(np)
                    basenames.add(os.path.basename(np))
        if bt["rule"] == "host_test_data_map":
            fmap = kws.get("files_map")
            if isinstance(fmap, ast.Name) and fmap.id in var_table:
                fmap = var_table[fmap.id]
            if isinstance(fmap, ast.Dict):
                for vnode in fmap.values:
                    for raw in pcl._extract_ast_strings(vnode, var_table):
                        np = _norm_repo_file_path(raw, pkg_rel)
                        if np:
                            paths.add(np)
                            basenames.add(os.path.basename(np))
    return paths, basenames


# Extract GN `inputs`, `sources`/`public`, and `if (...with_unit_tests...)` guarded `inputs`
# for `tname`, expanding any file-local `template(...)` wrapper invoked by `tname`.
def _collect_gn_target_inputs_and_sources(base_gn, tname, pkg_rel):
    all_blocks = pcl.extract_gn_targets(base_gn, include_templates=True)
    tmpl_bodies = {
        b["name"]: b["clean_body"] for b in all_blocks if b["tmpl"] == "template"
    }
    gt_blocks = [
        b for b in all_blocks if b["tmpl"] != "template" and b["name"] == tname
    ]
    if not gt_blocks:
        return set(), set(), set(), False
    if_re = re.compile(r"\bif\s*\(([^(){}\"]*(?:\([^(){}\"]*\)[^(){}\"]*)*)\)\s*\{")
    gn_inputs = set()
    ut_guarded_inputs = set()
    gn_real_srcs = set()
    all_disable_ut = True
    for gt in gt_blocks:
        inv_body = gt["clean_body"]
        tmpl_body = tmpl_bodies.get(gt["tmpl"], "")
        combined_bodies = (inv_body, tmpl_body) if tmpl_body else (inv_body,)
        for body_code in combined_bodies:
            for s in _extract_gn_target_list_strings(body_code, "inputs"):
                np = _norm_repo_file_path(s, pkg_rel)
                if np:
                    gn_inputs.add(np)
            for src_attr in ("sources", "args_sources", "public"):
                for s in _extract_gn_target_list_strings(body_code, src_attr):
                    np = _norm_repo_file_path(s, pkg_rel)
                    if np:
                        gn_real_srcs.add(np)
            for im in if_re.finditer(body_code):
                cond = im.group(1)
                if "with_unit_tests" not in cond or re.search(
                    r"!\s*(?:invoker\.)?with_unit_tests|with_unit_tests\s*==\s*false\b",
                    cond,
                ):
                    continue
                close_b = pcl.find_closing_delim(body_code, im.end() - 1, "{", "}")
                for s in _extract_gn_target_list_strings(
                    body_code[im.end() : close_b], "inputs"
                ):
                    np = _norm_repo_file_path(s, pkg_rel)
                    if np:
                        ut_guarded_inputs.add(np)
        explicit_false = bool(
            re.search(r"(?<![\w.])with_unit_tests\s*=\s*false\b", inv_body)
        )
        default_off_tmpl = bool(
            tmpl_body
            and re.search(
                r"(?<![\w.])with_unit_tests\s*=\s*defined\(\s*invoker\.with_unit_tests\s*\)"
                r"\s*&&\s*invoker\.with_unit_tests\b",
                tmpl_body,
            )
            and not re.search(r"(?<![\w.])with_unit_tests\s*=\s*true\b", inv_body)
        )
        if not (explicit_false or default_off_tmpl):
            all_disable_ut = False
    return gn_inputs, ut_guarded_inputs, gn_real_srcs, all_disable_ut


# Collect normalized `compile_data` paths declared on `crate`-linked standalone Bazel
# unit test targets associated with `tname`.
def _collect_decomposed_unit_test_compile_data(bz_text, tname, pkg_rel, filename):
    var_table = _parse_bazel_var_table(bz_text, filename=filename)
    ut_rules = {"rustc_test", "rust_test", "host_rustc_test"}
    crate_refs = {tname, f":{tname}", f"{tname}_args", f":{tname}_args"}
    if pkg_rel:
        crate_refs.add(f"//{pkg_rel}:{tname}")
        crate_refs.add(f"//{pkg_rel}:{tname}_args")
    paths = set()
    for bt in pcl.extract_bazel_targets(bz_text, filename=filename):
        if bt["rule"] not in ut_rules:
            continue
        kws = bt.get("keywords", {})
        crate_vals = {
            v.lstrip("@")
            for v in pcl._extract_ast_strings(kws.get("crate"), var_table)
        }
        if not (crate_vals & crate_refs):
            continue
        for raw in pcl._extract_ast_strings(kws.get("compile_data"), var_table):
            np = _norm_repo_file_path(raw, pkg_rel)
            if np:
                paths.add(np)
    return paths


# Check whether missing_sources ERROR/WARNING only reports base GN `inputs` entries that
# were guarded by disabled `with_unit_tests`, moved to a decomposed unit test, unreferenced
# in package sources, or omitted as runtime test fixtures.
def is_verified_missing_sources_false_positive(finding, wdir="", base_rev=""):
    """Returns (target_name, kind) when missing GN files are verified `inputs` false positives."""
    if finding.get("category") != "missing_sources":
        return None
    if finding.get("severity") not in ("ERROR", "WARNING"):
        return None
    rel_bz = finding.get("file", "")
    if not rel_bz.endswith("BUILD.bazel") or not wdir:
        return None
    m = MISSING_SOURCES_MSG_RE.match(finding.get("message", ""))
    if not m:
        return None
    tname, raw_list = m.group(1), m.group(2)
    missing_items = [s.strip() for s in raw_list.split(",") if s.strip()]
    if not missing_items:
        return None
    pkg_rel = os.path.dirname(rel_bz).strip("/")
    base_gn = _read_base_pkg_gn(wdir, pkg_rel, base_rev)
    if not base_gn:
        return None
    gn_inputs, ut_guarded_inputs, gn_real_srcs, disables_ut = (
        _collect_gn_target_inputs_and_sources(base_gn, tname, pkg_rel)
    )
    if not gn_inputs:
        return None
    bz_path = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_path):
        return None
    try:
        with open(bz_path, encoding="utf-8") as bf:
            bz_text = bf.read()
    except OSError:
        return None
    bz_targets = [
        bt
        for bt in pcl.extract_bazel_targets(bz_text, filename=rel_bz)
        if bt["name"] == tname
    ]
    if not bz_targets or any("rustc_env" in bt["attrs"] for bt in bz_targets):
        return None
    ut_cd_paths = _collect_decomposed_unit_test_compile_data(
        bz_text, tname, pkg_rel, filename=rel_bz
    )
    td_paths, td_basenames = _collect_bazel_test_data_files(
        bz_text, pkg_rel, filename=rel_bz
    )
    src_blob = None
    reasons = set()
    for item in missing_items:
        np = _norm_repo_file_path(item, pkg_rel)
        base = os.path.basename(np)
        if not np or not base or np in gn_real_srcs or np not in gn_inputs:
            return None
        if disables_ut and np in ut_guarded_inputs:
            reasons.add("disabled_unit_test_inputs")
            continue
        if np in ut_cd_paths:
            if pcl.rust_target_non_test_sources_embed(
                wdir, pkg_rel, tname, bz_text, base
            ):
                return None
            reasons.add("unit_test_compile_data")
            continue
        if src_blob is None:
            src_blob = _package_non_build_source_blob(wdir, pkg_rel)
        inc_pat = re.compile(
            r"include(?:_(?:str|bytes))?!\s*\([^)]*" + re.escape(base), re.S
        )
        if inc_pat.search(src_blob) or (
            "concat!" in src_blob
            and re.search(r"include(?:_(?:str|bytes))?!", src_blob)
            and base in src_blob
        ):
            return None
        if base not in src_blob:
            reasons.add("unreferenced_gn_inputs")
            continue
        if TEST_DATA_PATH_RE.search(item) or np in td_paths or base in td_basenames:
            reasons.add("runtime_fixture")
            continue
        return None
    for ordered_kind in (
        "disabled_unit_test_inputs",
        "unit_test_compile_data",
        "unreferenced_gn_inputs",
        "runtime_fixture",
    ):
        if len(reasons) == 1 and ordered_kind in reasons:
            return (tname, ordered_kind)
    return (tname, "runtime_fixture")
# Check whether a review_diff/missing_sources finding only names GN source paths that are
# explicitly mapped via `# @bazel2gn:path_overwrite:<gn_path>` in `BUILD.bazel`.
def is_path_overwrite_missing_sources_false_positive(f, wdir):
    if f.get("category") != "missing_sources":
        return None
    if f.get("severity") not in ("ERROR", "WARNING"):
        return None
    rel_bz = (f.get("file") or "").strip("/")
    msg = (f.get("message") or "").strip()
    if os.path.basename(rel_bz) != "BUILD.bazel":
        return None
    m = MISSING_SOURCES_MSG_RE.match(msg)
    if not m:
        return None
    tname = m.group(1)
    req_srcs = [s.strip() for s in m.group(2).split(",") if s.strip()]
    if not req_srcs:
        return None
    bz_full = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_full):
        return None
    try:
        src_text = open(bz_full, encoding="utf-8").read()
        src_lines = src_text.splitlines()
        tree = ast.parse(src_text, filename=bz_full)
    except Exception:
        return None
    for stmt in tree.body:
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            continue
        call = stmt.value
        cname = ""
        has_srcs = False
        for kw in call.keywords:
            if (
                kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                cname = kw.value.value
            elif kw.arg == "srcs":
                has_srcs = True
        if cname != tname or not has_srcs:
            continue
        end_ln = getattr(stmt, "end_lineno", stmt.lineno) or stmt.lineno
        chunk = "\n".join(src_lines[max(0, stmt.lineno - 1) : end_ln])
        overwrites = {
            ow.group(1).strip()
            for ow in re.finditer(r"#\s*@bazel2gn:path_overwrite:([^\s#]+)", chunk)
        }
        if all(r in overwrites for r in req_srcs):
            return tname
    return None


# Check whether a review_diff/template_parity finding is a verified C++ test binary,
# test package, or test-component rule mapping.
def is_verified_template_parity_false_positive(f, wdir):
    """Returns (target_name, kind) when a template_parity finding matches a valid Bazel rule mapping."""
    if f.get("category") != "template_parity":
        return None
    if f.get("severity") not in ("ERROR", "WARNING"):
        return None
    rel_bz = (f.get("file") or "").strip("/")
    msg = f.get("message") or ""
    if os.path.basename(rel_bz) != "BUILD.bazel":
        return None
    m = re.match(r'^Target "([^"]+)"', msg)
    if not m:
        return None
    tname = m.group(1)
    bz_full = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_full):
        return None
    try:
        tree = ast.parse(open(bz_full, encoding="utf-8").read(), filename=bz_full)
    except Exception:
        return None
    pkg_dir = os.path.dirname(rel_bz).strip("/")
    cand_refs = {tname, f":{tname}"}
    if pkg_dir:
        cand_refs.add(f"//{pkg_dir}:{tname}")
    rule_of = {}
    has_testonly = set()
    has_no_fat_lto = set()
    test_comp_refs = set()
    for stmt in tree.body:
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            continue
        call = stmt.value
        fn = call.func.id if isinstance(call.func, ast.Name) else ""
        cname = ""
        is_to = False
        is_no_fat_lto = False
        tcomps = set()
        for kw in call.keywords:
            if (
                kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                cname = kw.value.value
            elif (
                kw.arg == "testonly"
                and isinstance(kw.value, ast.Constant)
                and kw.value.value is True
            ):
                is_to = True
            elif kw.arg == "build_flags":
                for sub in ast.walk(kw.value):
                    if (
                        isinstance(sub, ast.Constant)
                        and sub.value == "//build/config/lto:no-fat-lto-objects-linking"
                    ):
                        is_no_fat_lto = True
            elif kw.arg == "test_components":
                for sub in ast.walk(kw.value):
                    if isinstance(sub, ast.Constant) and isinstance(sub.value, str):
                        tcomps.add(sub.value)
        if cname:
            rule_of[cname] = fn
            if is_to:
                has_testonly.add(cname)
            if is_no_fat_lto:
                has_no_fat_lto.add(cname)
        if fn == "fx_package":
            test_comp_refs.update(tcomps)
    t_rule = rule_of.get(tname)
    if (
        t_rule == "fx_cc_test_binary"
        and "cc_test_executable" in msg
        and ("was test(" in msg or "was executable(" in msg)
    ):
        return (tname, "cc_test_executable")
    if (
        t_rule == "fx_cc_binary"
        and tname in has_testonly
        and tname in has_no_fat_lto
        and "generated executable(" in msg
        and "was cc_test_executable(" in msg
    ):
        return (tname, "cc_test_binary_lto")
    if (
        t_rule in ("fx_package", "fx_unittest_package")
        and "generated fuchsia_test_package(" in msg
        and "was fuchsia_unittest_package(" in msg
    ):
        return (tname, "unittest_package")
    if "fuchsia_test_component" not in msg or (
        "fuchsia_component" not in msg
        and "fuchsia_unittest_component" not in msg
    ):
        return None
    in_test_comps = bool(cand_refs & test_comp_refs)
    if t_rule == "fx_test_component" and (
        in_test_comps or "was fuchsia_unittest_component(" in msg
    ):
        return (tname, "test_root")
    if (
        t_rule == "fx_component"
        and tname in has_testonly
        and not in_test_comps
    ):
        return (tname, "test_helper")
    return None


GN_RETENTION_DROPPED_COMMENT_RE = re.compile(
    r"\b(?:(?:retained|kept|stay(?:s|ing)?|remain(?:s|ing)?)\s+in\s+(?:gn|build\.gn)"
    r"|keep\b[^\n]*\bin\s+(?:gn|build\.gn))\b",
    re.I,
)

COMMENTED_GN_ATTR_TO_BAZEL = {
    "configs": (
        "lint_config",
        "build_flags",
        "disable_build_flags",
        "copts",
        "rustc_flags",
        "linkopts",
        "defines",
        "local_defines",
        "disable_clippy",
    ),
    "public_configs": ("includes", "defines", "copts", "build_flags"),
    "all_dependent_configs": ("includes", "defines", "copts", "build_flags"),
    "cflags": ("copts", "build_flags"),
    "cflags_c": ("copts", "build_flags"),
    "cflags_cc": ("copts", "build_flags"),
    "cflags_objc": ("copts", "build_flags"),
    "cflags_objcc": ("copts", "build_flags"),
    "asmflags": ("copts", "build_flags"),
    "rustflags": ("rustc_flags", "build_flags"),
    "ldflags": ("linkopts", "build_flags"),
    "arflags": ("linkopts", "build_flags"),
    "defines": ("defines", "local_defines"),
    "features": ("crate_features",),
    "include_dirs": ("includes", "copts"),
    "rustenv": ("rustc_env",),
}


# Extract lines spanning target `tname` (plus leading `#` comments) in a BUILD.bazel file.
def _extract_bazel_target_span_lines(bz_txt, tname):
    if not bz_txt or not tname:
        return []
    lines = bz_txt.splitlines()
    try:
        tree = ast.parse(bz_txt)
    except SyntaxError:
        tree = None
    if tree is not None:
        for stmt in tree.body:
            if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
                continue
            for kw in stmt.value.keywords:
                if (
                    kw.arg == "name"
                    and isinstance(kw.value, ast.Constant)
                    and kw.value.value == tname
                ):
                    start_idx = max(0, stmt.lineno - 1)
                    end_idx = min(len(lines), getattr(stmt, "end_lineno", stmt.lineno))
                    while start_idx > 0 and lines[start_idx - 1].lstrip().startswith("#"):
                        start_idx -= 1
                    return lines[start_idx:end_idx]
    return []


# Classify a review_diff/dropped_comment finding on a commented-out GN attribute line.
# Returns ("translated", tname, bz_attr) when translated to Bazel syntax on `tname`,
# ("missing", tname, (gn_attr, allowed_bz)) when dropped without translation, or None.
def _classify_commented_gn_attr_dropped_comment(finding, wdir):
    if finding.get("category") != "dropped_comment":
        return None
    if finding.get("severity") not in ("ERROR", "WARNING"):
        return None
    rel_bz = finding.get("file", "") or ""
    if not rel_bz.endswith("BUILD.bazel") or not wdir:
        return None
    m = re.match(
        r'^Target "([^"]+)" dropped comment from BUILD\.gn:\s*(.+)$',
        finding.get("message") or "",
    )
    if not m:
        return None
    tname, dropped_line = m.group(1), m.group(2).strip()
    body = dropped_line.lstrip().lstrip("#").strip()
    m_gn = re.match(r"^([a-z_][a-z0-9_]*)\s*(\+=|-=|=)\s*(.+)$", body)
    if not m_gn:
        return None
    gn_attr, op, gn_rhs = m_gn.groups()
    dead_list_attrs = {
        "deps",
        "public_deps",
        "test_deps",
        "data_deps",
        "sources",
        "public",
        "inputs",
    }
    bz_full = os.path.join(wdir, rel_bz)
    if not os.path.isfile(bz_full):
        return None
    try:
        bz_txt = open(bz_full, encoding="utf-8").read()
    except OSError:
        return None
    t_lines = _extract_bazel_target_span_lines(bz_txt, tname)
    if not t_lines:
        return None
    if gn_attr in dead_list_attrs:
        norm_dropped = re.sub(r"\s+", "", dropped_line.lstrip()).rstrip(",")
        if not any(
            re.sub(r"\s+", "", ln.lstrip()).rstrip(",") == norm_dropped
            for ln in t_lines
        ):
            return ("removed_dead_list_attr", tname, gn_attr)
        return None
    allowed_bz = COMMENTED_GN_ATTR_TO_BAZEL.get(gn_attr)
    if allowed_bz is None:
        if op in ("+=", "-="):
            allowed_bz = (gn_attr,)
        else:
            return None
    gn_quotes = re.findall(r'"([^"]+)"', gn_rhs)
    for idx, raw_ln in enumerate(t_lines):
        stripped = raw_ln.lstrip()
        if not stripped.startswith("#") or "@bazel2gn:" in stripped:
            continue
        c_body = stripped.lstrip("#").strip()
        m_bz = re.match(r"^([a-z_][a-z0-9_]*)\s*=\s*(.+)$", c_body)
        if not m_bz or m_bz.group(1) not in allowed_bz:
            continue
        bz_attr = m_bz.group(1)
        tail_parts = [c_body]
        k = idx + 1
        while k < len(t_lines) and t_lines[k].lstrip().startswith("#"):
            tail_parts.append(t_lines[k].lstrip().lstrip("#").strip())
            k += 1
        block_tail = " ".join(tail_parts)
        if not gn_quotes:
            return ("translated", tname, bz_attr)
        for q in gn_quotes:
            short_name = q.rsplit(":", 1)[1] if ":" in q else ""
            if (
                q in block_tail
                or (len(short_name) >= 4 and short_name in block_tail)
                or (bz_attr == "disable_clippy" and "clippy" in q)
            ):
                return ("translated", tname, bz_attr)
    return ("missing", tname, (gn_attr, allowed_bz))


# Collect (file, target_name) pairs whose review_diff/dropped_comment findings
# come from an obsolete "Retained in GN / stay in GN" comment block on a migrated target.
def _collect_gn_retention_dropped_comment_targets(diff_findings, wdir):
    candidates = set()
    for f in diff_findings:
        if f.get("category") != "dropped_comment":
            continue
        if f.get("severity") not in ("ERROR", "WARNING"):
            continue
        msg = f.get("message") or ""
        m = re.match(r'^Target "([^"]+)"', msg)
        if m and GN_RETENTION_DROPPED_COMMENT_RE.search(msg):
            candidates.add((f.get("file", ""), m.group(1)))
    verified = set()
    for rel_bz, tname in candidates:
        if not rel_bz.endswith("BUILD.bazel") or not wdir:
            continue
        bz_full = os.path.join(wdir, rel_bz)
        pkg_rel = os.path.dirname(rel_bz).strip("/")
        gn_full = os.path.join(wdir, pkg_rel, "BUILD.gn")
        sec_gn_full = (
            os.path.join(wdir, "build/secondary", pkg_rel, "BUILD.gn")
            if pkg_rel and not pkg_rel.startswith("build/secondary/")
            else ""
        )
        if not os.path.isfile(gn_full) and not (
            sec_gn_full and os.path.isfile(sec_gn_full)
        ):
            verified.add((rel_bz, tname))
            continue
        if os.path.isfile(bz_full):
            try:
                bz_txt = open(bz_full, encoding="utf-8").read()
            except OSError:
                bz_txt = ""
            if re.search(r'name\s*=\s*"' + re.escape(tname) + r'"', bz_txt):
                verified.add((rel_bz, tname))
    return verified


# Annotate verified review_diff false positives with accurate dispute instructions.
def annotate_review_diff_macro_false_positives(diff_findings, wdir, base_rev=""):
    """Updates remediation on verified false positives; returns (items, finding_ids)."""
    dispute_items = []
    seen_items = set()
    fp_ids = set()
    gn_retention_dropped = _collect_gn_retention_dropped_comment_targets(
        diff_findings, wdir
    )
    for f in diff_findings:
        f_path = f.get("file", "")
        f_cat = f.get("category", "")
        matched_dropped_comment = None
        missing_commented_gn_attr = None
        if f_cat == "dropped_comment" and f.get("severity") in ("ERROR", "WARNING"):
            m_dc = re.match(r'^Target "([^"]+)"', f.get("message") or "")
            if m_dc and (f_path, m_dc.group(1)) in gn_retention_dropped:
                matched_dropped_comment = (m_dc.group(1), "gn_retention", "")
            else:
                classified_dc = _classify_commented_gn_attr_dropped_comment(f, wdir)
                if classified_dc and classified_dc[0] == "translated":
                    matched_dropped_comment = (
                        classified_dc[1],
                        "translated_attr",
                        classified_dc[2],
                    )
                elif classified_dc and classified_dc[0] == "removed_dead_list_attr":
                    matched_dropped_comment = (
                        classified_dc[1],
                        "removed_dead_list_attr",
                        classified_dc[2],
                    )
                elif classified_dc and classified_dc[0] == "missing":
                    missing_commented_gn_attr = (classified_dc[1], classified_dc[2])
        # Evaluate verifiers in priority order; each runs only if no earlier one matched.
        prior = matched_dropped_comment or missing_commented_gn_attr
        matched_attr = (
            None if prior else is_macro_synced_attr_false_positive(f, wdir, base_rev)
        )
        prior = prior or matched_attr
        matched_host = (
            None if prior else is_host_only_macro_compat_false_positive(f, wdir)
        )
        prior = prior or matched_host
        matched_dep = (
            None if prior else is_verified_dep_alignment_false_positive(f, wdir, base_rev)
        )
        prior = prior or matched_dep
        matched_unit_test = (
            None
            if prior
            else is_verified_unit_test_parity_false_positive(f, wdir, base_rev)
        )
        prior = prior or matched_unit_test
        matched_sentinel = (
            None
            if prior
            else is_verified_sentinel_drift_false_positive(f, wdir, base_rev)
        )
        prior = prior or matched_sentinel
        matched_tmpl = (
            None if prior else is_verified_template_parity_false_positive(f, wdir)
        )
        prior = prior or matched_tmpl
        matched_missing_src = (
            None
            if prior
            else is_verified_missing_sources_false_positive(f, wdir, base_rev)
        )
        prior = prior or matched_missing_src
        matched_path_ow_srcs = (
            None
            if prior
            else is_path_overwrite_missing_sources_false_positive(f, wdir)
        )
        prior = prior or matched_path_ow_srcs
        matched_preexisting = (
            None
            if prior
            else is_preexisting_collateral_target_false_positive(f, wdir, base_rev)
        )
        if matched_dropped_comment:
            tname, dc_kind, dc_detail = matched_dropped_comment
            if dc_kind == "translated_attr":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` translates this commented-out GN '
                    f"attribute into its Bazel `{dc_detail}` equivalent so uncommenting "
                    "it during local development remains valid Starlark. Once all "
                    "deterministic check scripts pass, dispute this "
                    "`review_diff/dropped_comment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dropped_comment"`, `file: "{f_path}"`) using a short, '
                    "factual justification addressed to the human reviewer."
                )
            elif dc_kind == "removed_dead_list_attr":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` intentionally omits dead '
                    f"commented-out GN `{dc_detail}` list syntax from `BUILD.bazel` "
                    "(carrying commented-out GN dependency/source lists into "
                    "`BUILD.bazel` is rejected by "
                    "`cc_header_deps_and_annotations/untranslated_gn_commented_attr` "
                    "and `bazel_minimality/commented_out_dependency`). Once all "
                    "deterministic check scripts pass, dispute this "
                    "`review_diff/dropped_comment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dropped_comment"`, `file: "{f_path}"`) using a short, '
                    "factual justification addressed to the human reviewer."
                )
            else:
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` is now migrated to `BUILD.bazel`, so '
                    "its transitional GN-retention comment from `BUILD.gn` is obsolete "
                    "(carrying it into `BUILD.bazel` is rejected by "
                    "`cc_header_deps_and_annotations/stale_gn_retention_comment_in_bazel`). "
                    "Once all deterministic check scripts pass, dispute this "
                    "`review_diff/dropped_comment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dropped_comment"`, `file: "{f_path}"`) using a short, '
                    "factual justification addressed to the human reviewer."
                )
        elif missing_commented_gn_attr:
            # Not a false positive: guide translation to valid Bazel Starlark syntax.
            tname, (gn_attr, allowed_bz) = missing_commented_gn_attr
            suggested = ", ".join(f"`# {a} = ...`" for a in allowed_bz[:3])
            f["remediation"] = (
                f'Translate the commented-out GN `{gn_attr}` attribute from `BUILD.gn` '
                f'into its commented-out Bazel Starlark equivalent ({suggested}) on '
                f'target "{tname}" in `{f_path}` (preserving any accompanying '
                "local-development comment) rather than copying raw GN syntax or "
                "dropping it, then re-run `run_checks.sh`. Do NOT dispute this "
                "finding while the commented-out attribute is missing."
            )
            continue
        elif matched_path_ow_srcs:
            tname = matched_path_ow_srcs
            f["remediation"] = (
                f'Target "{tname}" in `{f_path}` maps every listed GN source path via '
                "`# @bazel2gn:path_overwrite:` in `srcs` and generates matching GN "
                "`sources` below `## BAZEL2GN SENTINEL`. Once all deterministic check "
                "scripts pass, dispute this `review_diff/missing_sources` false positive "
                'in `CoderReport.disputed_findings` (`source: "review_diff"`, '
                f'`category: "missing_sources"`, `file: "{f_path}"`) using a short, '
                "factual justification addressed to the human reviewer."
            )
        elif matched_attr:
            tname, gn_attr, attr_kind = matched_attr
            if attr_kind == "companion_manifest":
                f["remediation"] = (
                    f'`fx_component` / `fx_test_component` does not accept `{gn_attr}` '
                    f'in Bazel; `{gn_attr}` is set on the companion '
                    f'`fx_component_manifest` target in `{f_path}`. Once all '
                    "deterministic check scripts pass, dispute this `review_diff` false "
                    'positive in `CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) using a '
                    "short, factual justification addressed to the human reviewer "
                    '(e.g., `"fx_component does not accept component_name in Bazel; it '
                    'is set on the companion fx_component_manifest target"`). Never put '
                    "instructions to other agents in `reason`."
                )
            elif attr_kind == "escaped_quote_flag":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` carries the exact `{gn_attr}` value '
                    "(the `review_diff` string parser truncated at the escaped quote "
                    '`\\"` in GN). Once all deterministic check scripts pass, dispute it '
                    'in `CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with a '
                    "short, factual justification addressed to the human reviewer. Never "
                    "put instructions to other agents in `reason`."
                )
            elif attr_kind == "rule_mapping":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` uses the standard Fuchsia Bazel '
                    f'rule mapping (`{gn_attr}`), which `gn_target_type_parity` '
                    "verifies and check scripts cannot waive in `review_diff`. Once "
                    "all deterministic check scripts pass, dispute this "
                    "`review_diff/attribute_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with a '
                    "short, factual justification addressed to the human reviewer. "
                    "Never put instructions to other agents in `reason`."
                )
            elif attr_kind == "local_gn_var":
                f["remediation"] = (
                    f'In `{f_path}`, `{gn_attr}` was a local GN helper variable '
                    "(not a standalone target parameter) whose effect is already "
                    f'carried on "{tname}" in Bazel (and synced via `bazel2gn` '
                    "when dual-built), so this `review_diff/attribute_alignment` "
                    "finding is a parser false positive that check scripts cannot "
                    "waive. First amend `HEAD` with `Test:` and "
                    "`Bazel-Migration-Target:` footers when `HEAD` carries "
                    "`TAG: planter` (otherwise keep Git edits uncommitted), "
                    "and run full `run_checks.sh` (without `--skip-build` or "
                    "`--only`); once all fixable deterministic check scripts "
                    "pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with a '
                    "short, factual justification addressed to the human reviewer. "
                    "Never put instructions to other agents in `reason`."
                )
            elif attr_kind == "decomposed_ffx_plugin":
                f["remediation"] = (
                    f'In `{f_path}`, GN `ffx_plugin("{tname}")` is decomposed into '
                    f'`rustc_library("{tname}")`, `rustc_library("{tname}_args")`, '
                    f'and `json_merge("{tname}_config")` (carrying `{gn_attr}` on '
                    "the decomposed target(s), or omitting GN-only plugin "
                    "`sdk_category`), so this `review_diff/attribute_alignment` "
                    "WARNING is a false positive that check scripts cannot waive. "
                    "Once all deterministic check scripts pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) using '
                    "a short, factual justification addressed to the human reviewer."
                )
            elif attr_kind == "decomposed_unit_test":
                f["remediation"] = (
                    f'In `{f_path}`, GN `{gn_attr}` on "{tname}" is decomposed '
                    "into standalone `host_rustc_test`/`rustc_test`/`host_test` "
                    "target(s) (carrying unit-test `args` as `test_args` and "
                    "`test_deps` as `deps`, since the Bazel library/binary rule "
                    "does not accept inline unit-test attributes), so this "
                    "`review_diff/attribute_alignment` WARNING is a parser false "
                    "positive that check scripts cannot waive. Once all "
                    "deterministic check scripts pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) using '
                    "a short, factual justification addressed to the human reviewer."
                )
            elif attr_kind == "rust_crate_hyphen":
                f["remediation"] = (
                    f'In `{f_path}`, GN `rustc_*` templates normalize hyphens to '
                    "underscores in crate and `rustc_test` binary names while Bazel "
                    f'`{gn_attr}` requires a valid Rust identifier without hyphens '
                    f'(which `bazel2gn` syncs back to GN `output_name`/`crate_name` '
                    f'on "{tname}"), so this `review_diff/attribute_alignment` WARNING '
                    "is a hyphen-normalization false positive that check scripts "
                    "cannot waive. Once all deterministic check scripts pass, dispute "
                    'it in `CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`).'
                )
            elif attr_kind == "host_tool_exclude_tags":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` is a host tool (bridged via '
                    "`bazel_host_tool` / `bazel_ffx_tool` in `BUILD.gn` when "
                    "dual-built, which builds in `toolchain_variant.base` rather "
                    "than instrumented variant toolchains; `gn_attr_parity` verifies "
                    "this), so check scripts cannot waive this "
                    "`review_diff/attribute_alignment` WARNING. Once all "
                    "deterministic check scripts pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with a '
                    "short, factual justification addressed to the human reviewer. "
                    "Never put instructions to other agents in `reason`."
                )
            elif attr_kind == "idk_macro":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` uses a Bazel `idk_*` macro '
                    "(where `idk_name` sets the IDK atom/binary name matching GN "
                    "`output_name`/`sdk_name`, `:<name>_idk` replaces GN "
                    "`sdk_target_name`, and `idk_ffx_tool` sets `binary_name` and "
                    "`api_area` internally), so this `review_diff/attribute_alignment` "
                    "WARNING is a macro false positive that check scripts cannot drop "
                    "from `review_diff`. Once all deterministic check scripts pass, "
                    'dispute it in `CoderReport.disputed_findings` (`source: '
                    f'"review_diff"`, `category: "attribute_alignment"`, `file: '
                    f'"{f_path}"`) using a short, factual justification addressed to '
                    "the human reviewer. Never put instructions to other agents in "
                    "`reason`."
                )
            elif attr_kind == "rust_lint_config":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` is a `@rules_rust` '
                    "`rust_lint_config` rule, which expresses GN `config()` "
                    "`rustflags` lint settings via `clippy` and `rustc` attribute "
                    "dicts rather than a `rustflags` list (`lint_config_parity` "
                    "verifies default lint parity), so this "
                    "`review_diff/attribute_alignment` WARNING is a rule-schema "
                    "false positive that check scripts cannot waive. Once all "
                    "deterministic check scripts pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with '
                    "a short, factual justification addressed to the human reviewer."
                )
            elif attr_kind == "raw_attribute":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` has no Bazel `{gn_attr}` '
                    f"attribute on its rule and preserves GN `{gn_attr}` below "
                    "`## BAZEL2GN SENTINEL` via `# @bazel2gn:raw_attribute:` / "
                    "`# @bazel2gn:raw_overwrite:`, so this "
                    "`review_diff/attribute_alignment` WARNING is a rule-schema "
                    "false positive that check scripts cannot waive. Once all "
                    "deterministic check scripts pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with '
                    "a short, factual justification addressed to the human reviewer. "
                    "Never put instructions to other agents in `reason`."
                )
            elif attr_kind == "rust_cpp_link_deps_config":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` is a Bazel `rustc_*` target '
                    "(which has no `public_configs` attribute) that links the C++ "
                    "standard library transitively through `link_deps` via the C++ "
                    "toolchain, so this `review_diff/attribute_alignment` WARNING is "
                    "a rule-schema false positive that check scripts cannot waive. "
                    "Once all deterministic check scripts pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with '
                    "a short, factual justification addressed to the human reviewer. "
                    "Never put instructions to other agents in `reason`."
                )
            elif attr_kind == "check_references_false":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` translates a GN component '
                    "that set `check_references = false` (unsupported on Bazel "
                    "`fx_package` `components`), staging the compiled manifest "
                    "without binary reference validation, so this "
                    "`review_diff/attribute_alignment` WARNING is a rule-schema "
                    "false positive that check scripts cannot waive. Once all "
                    "deterministic check scripts pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with '
                    "a short, factual justification addressed to the human reviewer."
                )
            elif attr_kind == "group_variant_guard":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` uses `target_compatible_with '
                    "= select(...)` to preserve a conditional variant guard (e.g. "
                    "`if (!is_<variant>)` in `group(\"tests\")`) from the original "
                    "`BUILD.gn`, so this `review_diff/attribute_alignment` WARNING "
                    "is a false positive that check scripts cannot waive. Once all "
                    "deterministic check scripts pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with '
                    "a short, factual justification addressed to the human reviewer."
                )
            else:
                f["remediation"] = (
                    f'Target "{tname}" already carries `{gn_attr}` in `{f_path}` '
                    "(and in `BUILD.gn` when dual-built or bridged), so this "
                    "`review_diff/attribute_alignment` WARNING is a Starlark macro "
                    "parser false positive that check scripts cannot waive. Once all "
                    "deterministic check scripts pass, dispute it in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "attribute_alignment"`, `file: "{f_path}"`) with a '
                    "short, factual justification addressed to the human reviewer. Never "
                    "put instructions to other agents in `reason`."
                )
        elif matched_host:
            tname, rule_name = matched_host
            if rule_name in FORBID_TCW_HOST_ONLY_MACROS:
                tcw_detail = (
                    "applies host platform constraints internally and does not "
                    "accept `target_compatible_with` (passing it fails Bazel "
                    "loading)"
                )
            else:
                tcw_detail = (
                    "already defaults and applies `HOST_OS_CONSTRAINTS` "
                    "internally to its generated targets, so repeating "
                    "`target_compatible_with = HOST_OS_CONSTRAINTS` is redundant"
                )
            f["remediation"] = (
                f'Target "{tname}" uses host-only macro `{rule_name}`, which '
                f"{tcw_detail}. Keep `target_compatible_with` omitted; once all "
                "deterministic check scripts pass, dispute this `review_diff` "
                "false positive in `CoderReport.disputed_findings` "
                f'(`source: "review_diff"`, `category: "host_compatibility"`, '
                f'`file: "{f_path}"`).'
            )
        elif matched_dep:
            tname, dep_kind = matched_dep
            commit_gate_note = (
                "First amend `HEAD` with `Test:` and `Bazel-Migration-Target:` "
                "footers when `HEAD` carries `TAG: planter` (otherwise keep Git "
                "edits uncommitted), and run full `run_checks.sh` (without "
                "`--skip-build` or `--only`); once all fixable deterministic "
                "check scripts pass, "
            )
            if dep_kind == "third_party_ext_repo":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` maps GN `//third_party/...` '
                    "dependency target(s) to their Bazel external repository "
                    "counterpart(s) from "
                    "`build/tools/bazel2gn/third_party_target_map.json` (which "
                    f"`bazel2gn` translates back to GN). {commit_gate_note}"
                    "dispute this `review_diff/dep_alignment` "
                    'false positive in `CoderReport.disputed_findings` (`source: '
                    f'"review_diff"`, `category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "gn_foreach_expansion":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` unrolls the GN `foreach(...)` / '
                    "variable-interpolated dependency list into explicit Bazel labels "
                    "(matching the `bazel2gn` output below `## BAZEL2GN SENTINEL`). "
                    "Once all deterministic check scripts pass, dispute this "
                    "`review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "bundled_third_party_ext_repo":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` maps split GN '
                    "`//third_party/googletest` targets (`gtest`/`gmock` or "
                    "`gtest_main`/`gmock_main`) to `@com_google_googletest` (which "
                    "bundles GoogleMock into `:gtest` and `:gtest_main`, with "
                    "`# @bazel2gn:raw_attribute:` preserving any split GN dependency "
                    "below `## BAZEL2GN SENTINEL` in dual builds). Because check "
                    "scripts cannot waive `dep_alignment` in `review_diff`, once all "
                    "deterministic check scripts pass, dispute this "
                    "`review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`) using a short, '
                    "factual justification addressed to the human reviewer."
                )
            elif dep_kind == "slash_or_shorthand":
                f["remediation"] = (
                    f'Target "{tname}" has identical dependencies in GN and Bazel '
                    "after normalizing duplicate slashes (`//` inside package paths, "
                    "which Bazel rejects) and shorthand target labels. "
                    f"{commit_gate_note}dispute this "
                    "`review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "zx_headers_rewrite":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` uses a `*_zx` library macro '
                    "that rewrites `:headers` / `:<lib>.headers` in `deps` and "
                    "`:<lib>.as-needed` in `implementation_deps` to their main "
                    "library targets in Bazel (do NOT duplicate them in "
                    "`implementation_deps`, which strips them from public `deps`), "
                    "while any conditional GN `deps` are preserved via "
                    f"`# @bazel2gn:raw_attribute:`. {commit_gate_note}dispute this "
                    "`review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "aspect_hints":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` carries the GN '
                    "`expect_includes` / hint dependency target(s) in `aspect_hints` "
                    "(which `fx bazel2gn` syncs back to `BUILD.gn` `deps` below "
                    "`## BAZEL2GN SENTINEL`, as Bazel `deps` rejects non-code hint "
                    "targets). Once all deterministic check scripts pass, dispute "
                    "this `review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "raw_attribute":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` preserves the GN-only '
                    "or split third-party dependency in `BUILD.gn` below "
                    "`## BAZEL2GN SENTINEL` via `# @bazel2gn:raw_attribute:` "
                    f"(verified by `gn_dep_parity`). {commit_gate_note}"
                    "dispute this `review_diff/dep_alignment` false "
                    'positive in `CoderReport.disputed_findings` (`source: '
                    f'"review_diff"`, `category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "go_strict_deps":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` is a sentinel-synced Go target '
                    "whose `BUILD.bazel` `deps` use canonical package labels and list "
                    "strict direct Go package imports synced to `BUILD.gn` below "
                    f"`## BAZEL2GN SENTINEL` via `fx bazel2gn`. {commit_gate_note}"
                    "dispute this `review_diff/dep_alignment` "
                    "false positive in `CoderReport.disputed_findings` (`source: "
                    f'"review_diff"`, `category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "conditional_select":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` gates these platform-conditional '
                    "dependencies behind `select(...)` (matching the conditional GN "
                    "`if (...)` branch synced below `## BAZEL2GN SENTINEL`, which "
                    "`review_diff` omits when GN only instantiates one toolchain for "
                    "the target). Once all deterministic check scripts pass, dispute "
                    "this `review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`) using a short, '
                    "factual justification addressed to the human reviewer."
                )
            elif dep_kind == "decomposed_ffx_plugin_args":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` explicitly depends on '
                    f'`:{tname}_args` because GN `ffx_plugin("{tname}")` implicitly '
                    f'injected `:{tname}_args` into `:{tname}` `deps` and the plugin '
                    "is decomposed into explicit `rustc_library` targets in Bazel. "
                    "Once all deterministic check scripts pass, dispute this "
                    "`review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "cross_lang_rust_dep":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` is a non-Rust C/C++ or '
                    "component/package target that omits a GN Rust crate dependency "
                    "(used in GN only for transitive `expect_includes` manifest "
                    "metadata, as Bazel non-Rust rules cannot depend on `CrateInfo` "
                    f"targets). {commit_gate_note}dispute this "
                    "`review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "unused_cc_dep_on_rust_target":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` is a pure-Rust target with no '
                    "`extern` FFI declarations that prunes unused non-Rust C/C++ "
                    "library/header GN dependencies (which Bazel `rustc_*` `deps` "
                    "rejects without `CrateInfo`, and `fx bazel2gn` syncs out of "
                    "`BUILD.gn` below `## BAZEL2GN SENTINEL`). Once all deterministic "
                    "check scripts pass, dispute this `review_diff/dep_alignment` "
                    "false positive in `CoderReport.disputed_findings` (`source: "
                    f'"review_diff"`, `category: "dep_alignment"`, `file: "{f_path}"`).'
                )
            elif dep_kind == "forwarded_gn_scope":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` inherits shared GN '
                    "dependencies via `forward_variables_from(...)` or file-level "
                    "GN list variables (which `review_diff` does not expand "
                    "statically), and all effective GN and Bazel dependencies "
                    "match (including any expanded pure GN forwarding groups, "
                    "`proc_macro_deps`, or `aspect_hints`), as verified by "
                    "`gn_dep_parity`. Once all deterministic check scripts pass, "
                    "dispute this `review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`) using a '
                    "short, factual justification addressed to the human reviewer."
                )
            else:
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` expands pure GN forwarding '
                    "group dependency target(s) directly to their underlying Bazel "
                    "target(s) (or maps them via `# @bazel2gn:path_overwrite:`), "
                    "which `gn_dep_parity` verifies and check scripts cannot waive "
                    f"in `review_diff`. {commit_gate_note}"
                    "dispute this `review_diff/dep_alignment` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "dep_alignment"`, `file: "{f_path}"`).'
                )
        elif matched_unit_test and matched_unit_test[1] == "data_not_test_data":
            # Not a false positive: keep the finding blocking and point at `test_data`.
            f["remediation"] = (
                f'Target "{matched_unit_test[0]}" in `{f_path}` lists these runtime test data '
                "targets (e.g. `host_test_data_files`/`host_test_data_map`) in `data`, which "
                "only reaches the inner `rustc_test` binary. Move them to `test_data` of the "
                "`host_rustc_test` (forwarded to its `host_test()` wrapper). `bazel2gn` cannot "
                "translate `test_data` on `host_rustc_test`, so mark the test "
                "`# @bazel2gn:skip` (migration_sanity T3) with a comment, run it from Bazel via "
                "the area's aggregation `test_suite()` (`host_tests`), and remove the GN "
                "`host_test_data` targets above the sentinel if no GN consumers remain. Do NOT "
                "dispute this finding."
            )
            continue
        elif matched_unit_test:
            test_name, ut_kind = matched_unit_test
            if ut_kind == "non_crate_gn_target":
                f["remediation"] = (
                    f'Target "{test_name}" in `{f_path}` intentionally omits '
                    "non-crate GN package/component/resource `test_deps` entry/entries "
                    "because Bazel `rustc_test(deps)` requires `CrateInfo` (and any "
                    "packaged test helper components belong on the test package target "
                    "rather than `rustc_test.deps`), which check scripts cannot waive "
                    "in `review_diff`. Once all deterministic check scripts pass, "
                    "dispute this `review_diff/unit_test_parity` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "unit_test_parity"`, `file: "{f_path}"`) using a '
                    "short, factual justification addressed to the human reviewer "
                    "(dropping any stale dispute entries for check scripts that now "
                    "pass)."
                )
            elif ut_kind == "non_crate_gn_binary":
                f["remediation"] = (
                    f'Target "{test_name}" in `{f_path}` omits non-crate GN '
                    "executable/host-tool `test_deps` entry/entries that do not "
                    "provide `CrateInfo` for Bazel `rustc_test` / `host_rustc_test` "
                    "`deps`. If any unit test invokes the binary at runtime, stage "
                    "it via `host_test_data_files` / `host_test_data_map` in "
                    "`test_data` (do NOT dispute); otherwise, once all deterministic "
                    "check scripts and unit tests pass without it, dispute this "
                    "`review_diff/unit_test_parity` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "unit_test_parity"`, `file: "{f_path}"`) using a '
                    "short, factual justification addressed to the human reviewer."
                )
            elif ut_kind == "unused_host_test_data":
                f["remediation"] = (
                    f'Target "{test_name}" in `{f_path}` intentionally omits unused '
                    "GN `host_test_data` `test_deps` entry/entries whose staged test "
                    "data paths are not referenced by any source or test file in the "
                    "package (adding them to `test_data` is rejected by "
                    "`test_data_attribute/unused_test_data`), which check scripts "
                    "cannot waive in `review_diff`. Once all deterministic check "
                    "scripts pass, dispute this `review_diff/unit_test_parity` false "
                    'positive in `CoderReport.disputed_findings` (`source: '
                    f'"review_diff"`, `category: "unit_test_parity"`, `file: '
                    f'"{f_path}"`) using a short, factual justification addressed to '
                    "the human reviewer."
                )
            elif ut_kind == "runtime_data":
                f["remediation"] = (
                    f'Target "{test_name}" in `{f_path}` already carries these '
                    "non-Rust test dependencies in `test_data`/`compile_data` "
                    "(mapped to `non_rust_deps`/`inputs` by `bazel2gn`; Rust `deps` "
                    "requires `CrateInfo` and rejects runtime data targets). Do NOT "
                    "move them to `deps`; once all deterministic check scripts pass, "
                    "dispute this `review_diff/unit_test_parity` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "unit_test_parity"`, `file: "{f_path}"`) using a '
                    "short, factual justification addressed to the human reviewer."
                )
            else:
                f["remediation"] = (
                    f'Target "{test_name}" in `{f_path}` already carries these GN '
                    "`test_deps` entries (via normalized Bazel labels, `link_deps`, "
                    "pure GN forwarding group expansion, or "
                    "`# @bazel2gn:path_overwrite:`), which check scripts cannot "
                    "waive in `review_diff`. Once all deterministic check scripts "
                    "pass, dispute this `review_diff/unit_test_parity` false "
                    'positive in `CoderReport.disputed_findings` (`source: '
                    f'"review_diff"`, `category: "unit_test_parity"`, `file: '
                    f'"{f_path}"`) using a short, factual justification addressed to '
                    "the human reviewer."
                )
        elif matched_tmpl:
            tname, tmpl_kind = matched_tmpl
            if tmpl_kind == "cc_test_executable":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` uses `fx_cc_test_binary` '
                    "in Bazel, which is the canonical rule for C++ test "
                    "binaries and causes `bazel2gn` to emit "
                    "`cc_test_executable()` below `## BAZEL2GN SENTINEL` "
                    "(verified by `gn_target_type_parity`). Once all "
                    "deterministic check scripts pass, dispute this "
                    "`review_diff/template_parity` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "template_parity"`, `file: "{f_path}"`).'
                )
            elif tmpl_kind == "cc_test_binary_lto":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` uses `fx_cc_binary` with '
                    "`testonly = True` and "
                    "`//build/config/lto:no-fat-lto-objects-linking`, which "
                    "causes `bazel2gn` to emit `executable()` below "
                    "`## BAZEL2GN SENTINEL` (verified by "
                    "`gn_target_type_parity`). Once all deterministic check "
                    "scripts pass, dispute this `review_diff/template_parity` "
                    'false positive in `CoderReport.disputed_findings` (`source: '
                    f'"review_diff"`, `category: "template_parity"`, `file: '
                    f'"{f_path}"`).'
                )
            elif tmpl_kind == "unittest_package":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` causes `bazel2gn` to emit '
                    "`fuchsia_test_package` below `## BAZEL2GN SENTINEL` "
                    "(verified by `gn_target_type_parity`). Once all "
                    "deterministic check scripts pass, dispute this "
                    "`review_diff/template_parity` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "template_parity"`, `file: "{f_path}"`).'
                )
            elif tmpl_kind == "test_root":
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` is a test root component '
                    "that requires `fx_test_component` in Bazel and causes "
                    "`bazel2gn` to emit `fuchsia_test_component` below the "
                    "sentinel. Once all deterministic check scripts pass, "
                    "dispute this `review_diff/template_parity` false positive "
                    'in `CoderReport.disputed_findings` (`source: '
                    f'"review_diff"`, `category: "template_parity"`, `file: '
                    f'"{f_path}"`).'
                )
            else:
                f["remediation"] = (
                    f'Target "{tname}" in `{f_path}` is a test helper component not '
                    "listed in `fx_package.test_components`, which requires "
                    "`fx_component(testonly = True)` in Bazel and causes `bazel2gn` "
                    "to emit `fuchsia_component` below the sentinel. Once all "
                    "deterministic check scripts pass, dispute this "
                    "`review_diff/template_parity` false positive in "
                    '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                    f'`category: "template_parity"`, `file: "{f_path}"`).'
                )
        elif matched_sentinel == "collateral_non_sentinel_pkg":
            f["remediation"] = (
                f"`{f_path}` is a pre-existing non-`bazel2gn` package outside "
                "the migrated target directories, modified only for collateral "
                "test or dependency wiring, so omitting `## BAZEL2GN SENTINEL` "
                "is expected. Do NOT run `fx bazel2gn` or add `# LINT.IfChange` "
                "to it; once all deterministic check scripts pass, dispute this "
                "`review_diff/sentinel_drift` false positive in "
                '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                f'`category: "sentinel_drift"`, `file: "{f_path}"`).'
            )
        elif matched_sentinel == "no_gn_equiv_targets":
            f["remediation"] = (
                f"`{f_path}` is synced with `fx bazel2gn`; the listed Bazel "
                "target(s) use `noGNEquivalent` rule(s) (such as `test_suite`) "
                "that `bazel2gn` ignores and where `# @bazel2gn:skip` is "
                "rejected as redundant by "
                "`migration_sanity/redundant_bazel2gn_skip`. Do NOT add "
                "`# @bazel2gn:skip` to them; once all deterministic check "
                "scripts pass, dispute this `review_diff/sentinel_drift` false "
                'positive in `CoderReport.disputed_findings` (`source: '
                f'"review_diff"`, `category: "sentinel_drift"`, `file: '
                f'"{f_path}"`).'
            )
        elif matched_sentinel:
            f["remediation"] = (
                f"`{f_path}` retains only GN-only bridge/group targets (such as "
                "`bazel_ffx_tool`, `bazel_host_tool`, `bazel_fuchsia_package`, "
                "`bazel_test_suite`, `sdk_atom`, `host_test_data`, or `group`) with "
                "no GN consumers of convertible `BUILD.bazel` targets, so omitting "
                "`## BAZEL2GN SENTINEL` is required. Do NOT add `## BAZEL2GN SENTINEL` "
                "or `# LINT.IfChange`; once all deterministic check scripts pass, "
                "dispute this `review_diff/sentinel_drift` false positive in "
                '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                f'`category: "sentinel_drift"`, `file: "{f_path}"`).'
            )
        elif matched_missing_src:
            ms_tname, ms_kind = matched_missing_src
            if ms_kind == "disabled_unit_test_inputs":
                ms_detail = (
                    f'Target "{ms_tname}" in `{f_path}` sets `with_unit_tests = false` in '
                    "`BUILD.gn`, so `inputs` guarded by `if (with_unit_tests)` inside its "
                    "local GN template never applied to this target"
                )
            elif ms_kind == "unit_test_compile_data":
                ms_detail = (
                    f'Target "{ms_tname}" in `{f_path}` moves unit-test-only GN `inputs` to '
                    "its decomposed standalone unit test target in `BUILD.bazel`"
                )
            elif ms_kind == "unreferenced_gn_inputs":
                ms_detail = (
                    f'Target "{ms_tname}" in `{f_path}` omits unused GN `inputs` entry/entries '
                    "that no source or test file in the package references"
                )
            else:
                ms_detail = (
                    f'Target "{ms_tname}" in `{f_path}` intentionally omits runtime test '
                    "fixture(s) listed in GN `inputs` at the change base (adding runtime "
                    "fixtures to `compile_data` is rejected by "
                    "`test_data_attribute/runtime_test_data_in_compile_data`; they belong "
                    "on the test target via `test_data` / `host_test_data_*`)"
                )
            f["remediation"] = (
                f"{ms_detail}, which check scripts cannot suppress in `review_diff`. "
                "Once all deterministic check scripts pass, dispute this "
                "`review_diff/missing_sources` false positive in "
                '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                f'`category: "missing_sources"`, `file: "{f_path}"`) using a short, '
                "factual justification addressed to the human reviewer."
            )
        elif matched_preexisting:
            f["remediation"] = (
                f'Target "{matched_preexisting}" in `{f_path}` is a pre-existing '
                "target in a non-target package modified only for collateral test "
                "suite, visibility, or host constraint wiring, and is outside "
                "this migration's scope. Do NOT modify this pre-existing target; "
                "once all deterministic check scripts pass, dispute this "
                f"`review_diff/{f_cat}` false positive in "
                '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                f'`category: "{f_cat}"`, `file: "{f_path}"`).'
            )
        else:
            continue
        fp_ids.add(id(f))
        item_key = (f_cat, f_path)
        if f_cat and f_path and item_key not in seen_items:
            seen_items.add(item_key)
            dispute_items.append(item_key)
    # Remind coder to combine multiple verified false positives sharing (category, file).
    key_counts = {}
    for f in diff_findings:
        if id(f) in fp_ids:
            k = (f.get("category", ""), f.get("file", ""))
            key_counts[k] = key_counts.get(k, 0) + 1
    for f in diff_findings:
        if id(f) in fp_ids:
            k = (f.get("category", ""), f.get("file", ""))
            if key_counts.get(k, 0) >= 2:
                f["remediation"] = (
                    f"{f.get('remediation', '')} Multiple `review_diff/{k[0]}` "
                    f"false positives exist in `{k[1]}`; emit one combined "
                    "`CoderReport.disputed_findings` entry for this `(source, "
                    "category, file)` whose `reason` covers all of them."
                ).strip()
    return dispute_items, fp_ids


def precompute_review_diff():
    global _precomputed_diff_findings
    planter_bin = rl.find_planter_bin()
    if not planter_bin or not workdir:
        return
    env = dict(os.environ, PLANTER_BIN=planter_bin, PLANTER_WORKDIR=workdir,
               PLANTER_TARGET_DIRS=" ".join(target_dirs), PLANTER_CHANGE_BASE=change_base,
               PLANTER_RESOLVED_CHANGE_BASE=change_base, PLANTER_SKIP_FETCH="1",
               PLANTER_SKIP_DIFF_COVERAGE="1")
    for flag in ("--format=findings-json", "--check-findings"):
        out, _, err_text = execute([planter_bin, "diff", "--local", flag, f"--workdir={workdir}"], workdir, env, "review_diff")
        findings, parsed_ok = pcl.parse_check_findings(out.strip())
        if parsed_ok or (err_text is None and out.strip().startswith("[")):
            _precomputed_diff_findings = findings
            break
    if _precomputed_diff_findings is None:
        _precomputed_diff_findings = []
    try:
        tf = tempfile.NamedTemporaryFile("w", prefix="planter-review-diff-", suffix=".json", delete=False)
        json.dump(_precomputed_diff_findings, tf)
        tf.close()
        os.environ["PLANTER_REVIEW_DIFF_JSON"] = tf.name
        atexit.register(lambda p=tf.name: os.path.exists(p) and os.unlink(p))
    except OSError:
        pass


def run_once(spec, target_dir):
    script = spec["script_file"]
    if not os.path.isabs(script):
        for cand in (
            os.path.normpath(os.path.join(mroot, "checks", script)),
            os.path.normpath(os.path.join(project_dir, "checks", script)),
            os.path.normpath(os.path.join(mroot, script)),
            os.path.normpath(os.path.join(project_dir, script)),
        ):
            if os.path.exists(cand):
                script = cand
                break
        else:
            return [pcl.new_finding(
                source=spec["name"], category="check_script_missing_in_pin", severity="INFO",
                message=f"check script {json.dumps(spec['script_file'])} is not present in this pinned machinery snapshot; skipping.",
            )]
    path = os.environ.get("PATH", "")
    env = dict(os.environ, SMELT_PROJECT_DIR=project_dir, PLANTER_PROJECT_DIR=project_dir,
               PLANTER_WORKDIR=workdir, PLANTER_CHECK_NAME=spec["name"],
               PLANTER_TARGET_DIR=target_dir, PLANTER_TARGET_DIRS=" ".join(target_dirs),
               PLANTER_CHANGE_BASE=change_base, PLANTER_RESOLVED_CHANGE_BASE=change_base,
               PLANTER_SKIP_FETCH="1",
               PATH=os.path.join(project_dir, "tools") + (os.pathsep + path if path else ""))
    if skip_build:
        env["PLANTER_SKIP_BUILD"] = "1"
    label = spec["name"] + (f" ({target_dir})" if len(target_dirs) > 1 else "")
    out, err, err_text = execute(["bash", script] + spec["args"], workdir or project_dir, env, label)
    raw = out.strip()
    findings, parsed_ok = pcl.parse_check_findings(raw)
    for f in findings:
        f["source"] = f["source"] or spec["name"]
        f["severity"] = pcl.normalize_severity(f["severity"])
    if err_text is not None and (not parsed_ok or not any(pcl.is_blocking_finding(f) for f in findings)):
        findings.append(pcl.new_finding(
            source=spec["name"], category="check_script_failure", severity="ERROR",
            message=f"check tool {json.dumps(spec['name'], ensure_ascii=False)} exited with error ({err_text}): {err.strip() or raw or err_text}",
        ))
    return findings


def _exec_check(spec):
    started, seen, results = time.monotonic(), set(), []
    for d in target_dirs or [""]:
        for f in run_once(spec, d):
            key = (f["source"], f["category"], f["file"], f["line"], f["message"])
            if key not in seen:
                seen.add(key)
                if len(target_dirs) > 1 and not f["file"] and d:
                    f["message"] = f"[{d}] {f['message']}"
                results.append(f)
    return spec, results, time.monotonic() - started


builds_skipped = skip_build or os.environ.get("PLANTER_SKIP_BUILD", "").strip() not in ("", "0")
log(f"{len(enabled)} check(s) in {workdir}; target dirs: {' '.join(target_dirs) or '(none)'}; change base: {change_base}" + ("; builds skipped" if builds_skipped else ""))
max_workers = 1 if os.environ.get("PLANTER_SERIAL_CHECKS", "").strip() in ("1", "true") else min(8, os.cpu_count() or 4)

# Static checks run in parallel; build_verification and tests_json_parity NEVER run concurrently
# with static checks or with each other so tests_json_parity's tree/args.gn swap never races fx build.
static_specs = [s for s in enabled if s["name"] not in SERIAL_BUILD_CHECKS]
serial_specs = [s for s in enabled if s["name"] in SERIAL_BUILD_CHECKS]

try:
    diff_start = time.monotonic()
    if not only or "review_diff" in only or any(s["name"] in ("visibility_audit", "migration_sanity", "gn_attr_parity") for s in enabled):
        precompute_review_diff()
    diff_duration = time.monotonic() - diff_start

    total, idx_map, results_by_idx, done_count = len(enabled), {id(s): i for i, s in enumerate(enabled)}, {}, 0
    if static_specs:
        with ThreadPoolExecutor(max_workers=max_workers) as executor:
            for fut in [executor.submit(_exec_check, spec) for spec in static_specs]:
                spec, findings, duration = fut.result()
                done_count += 1
                log(f"({done_count}/{total}) {spec['name']} done ({pcl.fmt_secs(duration)})")
                results_by_idx[idx_map[id(spec)]] = (spec, findings, duration)
    for spec in serial_specs:
        spec, findings, duration = _exec_check(spec)
        done_count += 1
        log(f"({done_count}/{total}) {spec['name']} done ({pcl.fmt_secs(duration)})")
        results_by_idx[idx_map[id(spec)]] = (spec, findings, duration)

    rows = [results_by_idx[i] for i in range(total)]
    all_findings = [f for _, flist, _ in rows for f in flist]

    if (not only or "review_diff" in only) and _precomputed_diff_findings is not None:
        # Same rule as planter's upload gate (mergeReviewDiffFindings): a review_diff finding is
        # skipped only when a check reported the same key at a severity that blocks at least as
        # much, or explicitly waived it in a waivable category. A non-blocking check finding never
        # hides a blocking review_diff finding.
        seen_blocking = {}
        waived = set()
        check_waiver_reasons = {}
        for f in all_findings:
            key = (f["category"], f["file"], f["line"], f["message"])
            seen_blocking[key] = seen_blocking.get(key, False) or pcl.is_blocking_finding(f)
            if f.get("waiver"):
                check_waiver_reasons[key] = f["waiver"]
                if f["category"] in WAIVABLE_REVIEW_DIFF_CATEGORIES:
                    waived.add(key)
        diff_findings = []
        for raw_f in _precomputed_diff_findings:
            f = dict(raw_f, source="review_diff", severity=pcl.normalize_severity(raw_f.get("severity", "")))
            key = (f["category"], f["file"], f["line"], f["message"])
            blocks = pcl.is_blocking_finding(f)
            if key in waived or (key in seen_blocking and (seen_blocking[key] or not blocks)):
                continue
            seen_blocking[key] = blocks
            diff_findings.append(f)
        macro_dispute_items, verified_diff_fp_ids = (
            annotate_review_diff_macro_false_positives(
                diff_findings, workdir, change_base
            )
        )
        # Annotate review_diff findings verified safe by check waivers outside
        # WAIVABLE_REVIEW_DIFF_CATEGORIES with human-facing dispute guidance.
        seen_dispute_items = set(macro_dispute_items)
        for f in diff_findings:
            key = (f["category"], f["file"], f["line"], f["message"])
            w_reason = check_waiver_reasons.get(key)
            if not w_reason or id(f) in verified_diff_fp_ids:
                continue
            f_cat, f_path = f.get("category", ""), f.get("file", "")
            f["remediation"] = (
                f"{w_reason} Because planter's upload gate requires an explicit "
                f"dispute for `review_diff/{f_cat}`, first amend `HEAD` with "
                "`Test:` and `Bazel-Migration-Target:` footers when `HEAD` "
                "carries `TAG: planter` (otherwise keep Git edits uncommitted), "
                "and run full `run_checks.sh` (without `--skip-build` or "
                "`--only`); once all fixable deterministic checks pass, list "
                "this finding in "
                '`CoderReport.disputed_findings` (`source: "review_diff"`, '
                f'`category: "{f_cat}"`, `file: "{f_path}"`) using a short, '
                "factual justification of the build structure addressed to the "
                "human reviewer (do not reference internal check names in `reason`)."
            )
            verified_diff_fp_ids.add(id(f))
            item_key = (f_cat, f_path)
            if f_cat and f_path and item_key not in seen_dispute_items:
                seen_dispute_items.add(item_key)
                macro_dispute_items.append(item_key)
        rows.append(({"name": "review_diff", "enabled": True}, diff_findings, diff_duration))
        all_findings.extend(diff_findings)
except KeyboardInterrupt:
    log("interrupted")
    sys.exit(130)

# Annotate review_diff findings caused by unlinked or 0-byte working-tree build files so
# the coder gets consistent recovery or workspace_write_error instructions instead of
# misdiagnosing missing on-disk files as unmigrated GN targets.
def annotate_corrupted_worktree_review_diff(findings_list):
    has_write_err = any(f["category"] == "workspace_write_error" for f in findings_list)
    corrupted_dirs = {
        os.path.dirname(f["file"]).strip("/")
        for f in findings_list
        if f["category"] == "corrupted_working_tree_build_file" and f.get("file")
    }
    if not corrupted_dirs:
        return
    for f in findings_list:
        if f["source"] != "review_diff" or not pcl.is_blocking_finding(f):
            continue
        f_dir = os.path.dirname(f.get("file") or "").strip("/")
        if f_dir not in corrupted_dirs:
            continue
        if has_write_err:
            f["remediation"] = (
                f"Caused by missing or 0-byte working-tree build file(s) in '{f_dir}' while "
                "`workspace_write_error` prevents disk writes (`HEAD` still holds the "
                "committed files). Do not edit build files, run `git checkout`/`git restore`, "
                "or list `review_diff` in `CoderReport.disputed_findings` while "
                "`workspace_write_error` is active; keep `HEAD`'s changed files in "
                "`modified_files`, set `test_footers` to `[\"fx lint\"]` and "
                "`disputed_findings` to `[]`, and report `workspace_write_error` in `summary`."
            )
        else:
            f["remediation"] = (
                f"Caused by missing or 0-byte working-tree build file(s) in '{f_dir}' "
                "(see `migration_sanity/corrupted_working_tree_build_file`). Restore the "
                "working-tree build file(s) from `HEAD` via atomic sibling `tempfile.mkstemp` "
                "+ `os.write` + `os.replace` (never `open(..., \"w\")` or `git checkout --`), "
                "then re-run `run_checks.sh`."
            )


annotate_corrupted_worktree_review_diff(all_findings)

# Downgrade unamendable commit-message and corrupted working-tree findings when a
# workspace write error occurred, or when build_verification built `test` during the run.
def _downgrade_unwritable_workspace_findings(findings_list):
    if not any(f["category"] == "workspace_write_error" for f in findings_list):
        return
    unwritable_corrupted_rem = (
        "Workspace filesystem/mount write failure (`workspace_write_error`) prevents "
        "restoring working-tree build files on disk (`HEAD` still holds the committed "
        "files). Do not retry `tempfile.mkstemp`, `open(..., \"w\")`, "
        "`git checkout`/`git restore`, `fx bazel2gn`, or builds; keep `HEAD`'s changed "
        "files in `CoderReport.modified_files`, set `test_footers` to `[\"fx lint\"]` "
        "and `disputed_findings` to `[]`, and report `workspace_write_error` in "
        "`summary`."
    )
    for f in findings_list:
        if not pcl.is_blocking_finding(f):
            continue
        if f["source"] == "commit_message_format":
            f["severity"] = "INFO"
        elif f["category"] == "corrupted_working_tree_build_file":
            f["severity"] = "INFO"
            f["remediation"] = unwritable_corrupted_rem


_downgrade_unwritable_workspace_findings(all_findings)
if not builds_skipped and not any(f["category"] == "unbuilt_fx_test_tool" for f in all_findings):
    for f in all_findings:
        if (
            f["source"] == "commit_message_format"
            and f["category"] == "test_footer_fx_test_tool_not_built"
        ):
            f["severity"] = "INFO"

blocking_findings = [f for f in all_findings if pcl.is_blocking_finding(f)]
exit_code = 1 if blocking_findings else 0

if as_json:
    out = [
        {k: f[k] for k in ("source", "category", "severity", "file", "line", "message", "remediation", "waiver") if k in ("source", "category", "severity", "message") or f.get(k)}
        for f in all_findings
    ]
    print(json.dumps(out, indent=2))
    sys.exit(exit_code)


def counts(findings):
    return ", ".join(f"{n} {sev}" for sev in ("ERROR", "WARNING", "INFO") for n in [sum(1 for f in findings if f["severity"] == sev)] if n)


def print_finding(prefix, f):
    where = f["file"] + (f":{f['line']}" if f["file"] and f["line"] else "")
    print(f"{prefix}[{f['severity']}] {f['source']}/{f['category'] or '-'}" + (f"  {where}" if where else ""))
    for line in f["message"].splitlines() or [""]:
        print("    " + line)
    if f.get("waiver"):
        print("    Waiver: " + f["waiver"])
    elif f["remediation"]:
        rem = f["remediation"].splitlines()
        print("    Remediation: " + rem[0])
        for line in rem[1:]:
            print("    " + line)


width = max([len(s["name"]) for s, _, _ in rows] + [len(s["name"]) for s in disabled] + [4])
print("Checks (planter runs these, in this order, after you report):")
for spec, findings, secs in rows:
    status = "FAIL" if any(pcl.is_blocking_finding(f) for f in findings) else "PASS"
    detail = counts(findings)
    print(f"  {status}  {spec['name']:<{width}}  {pcl.fmt_secs(secs):>7}" + (f"  {detail}" if detail else ""))
for spec in disabled:
    print(f"  ----  {spec['name']:<{width}}  disabled in checks/manifest.json (planter skips it)")
if not rows:
    print("  (no enabled checks)")

if blocking_findings:
    print(f"\nBlocking findings ({len(blocking_findings)}); planter sends the change back for any of these:\n")
    for n, f in enumerate(blocking_findings, 1):
        print_finding(f"{n}. ", f)
        print()
others = [f for f in all_findings if not pcl.is_blocking_finding(f)]
if others:
    print(f"\nNon-blocking informational/waived notes ({len(others)}) -- already satisfied, do NOT dispute:\n")
    for f in others:
        print_finding("- ", f)
        print()

print()
def _missing_agg_disputable_dirs(findings_list):
    return {
        os.path.dirname(f["file"]).strip("/")
        for f in findings_list
        if f.get("source") == "cq_reachability"
        and f.get("category") == "unexported_bazel_test"
        and "`CoderReport.disputed_findings`" in (f.get("remediation") or "")
        and f.get("file")
    }


def _dir_in_any_subtree(sub_dir, parent_dirs):
    return any(
        pd == "" or sub_dir == pd or sub_dir.startswith(pd + "/")
        for pd in parent_dirs
    )


# Check whether a finding is an expected human-disputable test-suite finding
# (missing area aggregation test_suite() in Case 1/Case 2 or expanded empty test_suite()).
def _is_missing_agg_disputable_finding(f, findings_list):
    rem = f.get("remediation") or ""
    if (
        f.get("source") == "cq_reachability"
        and f.get("category") == "unexported_bazel_test"
        and "`CoderReport.disputed_findings`" in rem
    ):
        return True
    if (
        f.get("source") == "test_suite_layout"
        and f.get("category") == "expanded_empty_test_suite"
    ):
        return True
    missing_dirs = _missing_agg_disputable_dirs(findings_list)
    parity_cats = (
        "test_dropped_from_tests_json",
        "dual_build_bazel_variant_missing",
    )
    if (
        missing_dirs
        and f.get("source") == "tests_json_parity"
        and f.get("category") in parity_cats
    ):
        f_path = f.get("file") or ""
        if f_path:
            return _dir_in_any_subtree(
                os.path.dirname(f_path).strip("/"), missing_dirs
            )
        other_dropped_dirs = {
            os.path.dirname(g["file"]).strip("/")
            for g in findings_list
            if g.get("source") == "tests_json_parity"
            and g.get("category") in parity_cats
            and g.get("file")
            and not _dir_in_any_subtree(
                os.path.dirname(g["file"]).strip("/"), missing_dirs
            )
        }
        return not other_dropped_dirs
    return False


# Format deterministic check script blocking items for the run_checks.sh summary footer.
def _format_script_blocking_summary(findings_list):
    if any(f.get("category") == "workspace_write_error" for f in findings_list):
        return None
    script_blocking = [
        f
        for f in findings_list
        if f.get("source")
        and f.get("source") != "review_diff"
        and not _is_missing_agg_disputable_finding(f, findings_list)
    ]
    if not script_blocking:
        return None
    item_labels = sorted(
        {
            f"`{f['source']}/{f['category']}` (`{f['file']}`)"
            if f.get("file")
            else f"`{f['source']}/{f['category']}`"
            for f in script_blocking
        }
    )
    premature_note = ""
    if any(
        f.get("category") == "premature_pre_upload_git_commit"
        for f in script_blocking
    ):
        premature_note = (
            " Run `git reset HEAD~1` (without `--hard`) to move the local "
            "commit back into the uncommitted working tree before re-running "
            "`run_checks.sh`: Planter's host upload gate keeps "
            "`PLANTER_CHANGE_BASE=HEAD` without `TAG: planter`, so leaving "
            "`HEAD` committed fails upload with `empty_migration_diff` and "
            "`premature_pre_upload_git_commit` is never check-runner skew."
        )
    extra = ""
    if any(_is_missing_agg_disputable_finding(f, findings_list) for f in findings_list):
        extra = (
            " Once those fixable findings pass, report any remaining "
            "human-verification (`expanded_empty_test_suite`) or "
            "missing-aggregation-suite finding(s) in "
            "`CoderReport.disputed_findings` and `summary`."
        )
    return (
        f"ACTION REQUIRED: fix all {len(script_blocking)} deterministic check "
        f"finding(s) ({', '.join(item_labels)}) in the workspace and re-run "
        "`run_checks.sh` BEFORE submitting `CoderReport` (including on rebased or "
        "follow-up patchsets). Do NOT stop early or submit `disputed_findings` "
        "while any fixable deterministic check script reports "
        f"ERROR/WARNING.{premature_note}{extra}"
    )


# Format the clean-pass footer, distinguishing an intentionally unmigrated
# blocked or upstream-relocated target (where Planter's post-turn upload gate
# emits expected empty_migration_diff) from a normal non-empty migration diff.
def _format_clean_pass_summary(findings_list, changed_raw):
    has_changed = bool((changed_raw or "").strip())
    is_blocked_unmigrated = any(
        f.get("category")
        in ("target_blocked_by_unmigrated_deps", "target_directory_missing")
        for f in findings_list
    )
    if not has_changed and is_blocked_unmigrated:
        return (
            "RESULT: PASS: no blocking findings in live `$PLANTER_PROJECT_DIR` "
            "checks (target directory is blocked by unmigrated upstream "
            "dependencies or no longer exists in the checkout, and has no "
            "migration diff). Keep `modified_files` set to `[]`, `test_footers` "
            "set to `[\"fx lint\"]`, and `disputed_findings` set to `[]` in "
            "`CoderReport` (including on retry rounds). Planter's post-turn "
            "upload gate emits `migration_sanity/empty_migration_diff` whenever "
            "`modified_files` is empty so no empty CL is uploaded before halting "
            "the task; `empty_migration_diff` is the expected host empty-CL "
            "guard, NOT check-runner skew, so NEVER add `empty_migration_diff` "
            "to `disputed_findings`."
        )
    if not has_changed:
        return (
            "RESULT: PASS: no blocking findings in live `$PLANTER_PROJECT_DIR` "
            "checks (working tree currently has no modified files). If leaving "
            "a blocked or pre-existing broken target unmigrated on purpose, "
            "keep `modified_files: []`, `test_footers: [\"fx lint\"]`, and "
            "`disputed_findings: []` (post-turn "
            "`migration_sanity/empty_migration_diff` is Planter's expected "
            "empty-CL halt guard, NOT check-runner skew, and must NEVER be "
            "disputed). Otherwise author the migration edits in "
            "`$PLANTER_WORKDIR` and re-run `run_checks.sh` before reporting."
        )
    # Allow disputing prior-round post-turn check-runner skew absent from live
    # run_checks.sh (such as stale uncommitted-Git missing_bazel_migration_target_footer).
    return (
        "RESULT: PASS: no blocking findings in live `$PLANTER_PROJECT_DIR` "
        "checks. Set `disputed_findings` to `[]` in `CoderReport` unless a "
        "prior-round post-turn check finding is absent from `run_checks.sh` "
        "(other than `empty_migration_diff`, `premature_pre_upload_git_commit`, "
        "`outside_changes`, or `task_prompt`; e.g. a stale uncommitted-Git "
        "`commit_message_format/missing_bazel_migration_target_footer` on "
        "`/COMMIT_MSG`), in which case report that check-runner skew in "
        "`disputed_findings` (without running `git commit`) so the stale pin "
        "or runner is refreshed."
    )


has_workspace_write_error = any(
    f["category"] == "workspace_write_error" for f in blocking_findings
)
if blocking_findings:
    sources = sorted({f["source"] for f in blocking_findings})
    print(f"RESULT: FAIL: {len(blocking_findings)} blocking finding(s) ({counts(blocking_findings)}) from {', '.join(sources)}.")
    script_action_note = _format_script_blocking_summary(blocking_findings)
    if script_action_note:
        print(script_action_note)
    missing_agg_findings = [
        f for f in blocking_findings if _is_missing_agg_disputable_finding(f, blocking_findings)
    ]
    # Guide CoderReport.disputed_findings when all fixable check scripts passed
    # and only disputable check findings (missing-aggregation test findings or
    # expanded_empty_test_suite) and/or review_diff WARNINGs or verified
    # review_diff false positives remain.
    if (
        not script_action_note
        and not has_workspace_write_error
        and (
            missing_agg_findings
            or all(
                f["source"] == "review_diff"
                and (f["severity"] == "WARNING" or id(f) in verified_diff_fp_ids)
                for f in blocking_findings
            )
        )
    ):
        dispute_parts = []
        if missing_agg_findings:
            agg_labels = ", ".join(
                sorted(
                    {
                        f"`{f['source']}/{f['category']}` (`{f['file']}`)"
                        if f.get("file")
                        else f"`{f['source']}/{f['category']}`"
                        for f in missing_agg_findings
                    }
                )
            )
            dispute_parts.append(
                f"human-review / missing-aggregation-suite test finding(s) ({agg_labels})"
            )
        if macro_dispute_items:
            items_str = ", ".join(
                f"`review_diff/{cat}` (`{p}`)" for cat, p in macro_dispute_items
            )
            dispute_parts.append(
                f"verified macro/forwarding-group/label false positive(s) ({items_str})"
            )
        other_diff_warnings = []
        seen_other_diff = set(macro_dispute_items)
        for f in blocking_findings:
            if f["source"] == "review_diff" and id(f) not in verified_diff_fp_ids:
                k = (f.get("category", ""), f.get("file", ""))
                if k not in seen_other_diff:
                    seen_other_diff.add(k)
                    other_diff_warnings.append(k)
        if other_diff_warnings:
            warn_str = ", ".join(
                f"`review_diff/{cat}` (`{p}`)" if p else f"`review_diff/{cat}`"
                for cat, p in other_diff_warnings
            )
            dispute_parts.append(f"`review_diff` WARNING(s) ({warn_str})")
        # Never instruct the coder to emit disputed_findings during partial preview runs.
        if builds_skipped or only:
            print(
                "NOTE: partial check preview only (`--skip-build` / `--only`): only "
                + " and ".join(dispute_parts)
                + " remain in the checks run so far, but build verification and "
                "commit-message checks were skipped. Do NOT submit `CoderReport` or "
                "populate `disputed_findings` after a `--skip-build` or `--only` run: "
                "finish targeted build/test verification, amend `HEAD` with `Test:` "
                "and `Bazel-Migration-Target:` footers when `HEAD` carries `TAG: planter` "
                "(otherwise keep Git edits uncommitted), and run full `run_checks.sh` "
                "(with no flags) before reporting any remaining `disputed_findings`."
            )
        else:
            print(
                "NOTE: all fixable deterministic check scripts passed; only "
                + " and ".join(dispute_parts)
                + " remain. Ensure the package `test_suite()` is defined with explicit "
                "`tests = [...]` (omitting `visibility` until the aggregation package is "
                "known when unexported; never add a per-package `bazel_test_suite` or "
                "guess an aggregation directory) and list each remaining item in "
                "`CoderReport.disputed_findings` (plus `summary`: for "
                "`expanded_empty_test_suite`, request that a human reviewer ensure that "
                "all relevant tests in the package have been included and state that "
                "agents must not resolve that comment; for `unexported_bazel_test`, ask "
                "the reviewer which aggregation `test_suite()` -- or where a new one, "
                "with a matching `bazel_test_suite` in `BUILD.gn`, should be added if "
                "none exists -- the package's `test_suite()`(s) should be added to, "
                "suggesting asking the Build team if they do not know). Include one "
                "`disputed_findings` entry per `(source, category, file)` across ALL "
                "applicable items together (both the `review_diff` / human-review "
                "finding(s) above AND any prior-round post-turn check finding absent "
                "from `run_checks.sh`, other than `empty_migration_diff`, "
                "`premature_pre_upload_git_commit`, `outside_changes`, or "
                "`task_prompt` -- e.g. uncommitted-Git "
                "`commit_message_format/missing_bazel_migration_target_footer` on "
                "`/COMMIT_MSG`, without running `git commit` -- caused by "
                "host/container check-runner skew). Drop only entries for previously "
                "failing `run_checks.sh` checks that you fixed (never drop post-turn "
                "skew or an active `test_suite_layout/expanded_empty_test_suite`). "
                "Each `reason` in `disputed_findings` is posted directly to the human "
                "reviewer as a Gerrit review thread, so write a short, factual "
                "message addressed to a human."
            )
else:
    print(
        _format_clean_pass_summary(
            all_findings, os.environ.get("PLANTER_CHANGED_FILES", "")
        )
    )
if any(f["category"] == "workspace_write_error" for f in blocking_findings):
    print(
        "NOTE: workspace filesystem/mount write failure detected (`workspace_write_error`). "
        "Stop retrying build or `git commit` write commands, keep `HEAD~1..HEAD` changed "
        "files in `CoderReport.modified_files` when `HEAD` already holds this task's local "
        "migration commit (never `[]`, which triggers `empty_migration_diff` when "
        "`PLANTER_CHANGE_BASE=HEAD`), set `test_footers` to `[\"fx lint\"]` and "
        "`disputed_findings` to `[]` in `CoderReport` (empty `test_footers` fails "
        "`test_verifier` with `missing_test_footer`, while target-bearing `Test:` commands "
        "trigger spurious query errors on an unwritable mount), and report the mount write "
        "failure in `summary`."
    )
if any(f["category"] == "rbe_auth_error" for f in blocking_findings):
    print(
        "NOTE: remote build (RBE) authentication failure detected (`rbe_auth_error`). "
        "Do not retry failing RBE `fx build` or `fx bazel` commands; fix all static "
        "check findings, keep pre-upload Git edits uncommitted in the working tree "
        "(or `git commit --amend` only when `HEAD` already carries `TAG: planter`), "
        "keep all changed files in `CoderReport.modified_files`, and note the RBE "
        "credential error in `summary`."
    )
if only:
    print("NOTE: only some checks ran (--only). Run all of them before reporting.")
if any(f["category"] == "build_skipped" for f in all_findings):
    print("NOTE: the builds were skipped. Run `run_checks.sh` without --skip-build before reporting.")
sys.exit(exit_code)
PYEOF
