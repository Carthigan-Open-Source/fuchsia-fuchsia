#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared helpers for Planter deterministic check scripts and tools."""

import ast
import builtins as _builtins
import dataclasses
import fcntl
import io as _io
import json
import os
import re
import signal
import subprocess
import tempfile as _tempfile
import time

EXCLUDED_GLOBAL_DIRS = {
    "bundles/assembly",
    "build/bazel",
    "build/bazel2gn",
    "build/images",
    "build/config/rust/lints",
    "third_party/rust_crates",
}

BAZEL_TEST_RULES = {
    "cc_test",
    "driver_bind_bytecode_test",
    "emulator_go_test",
    "ffx_e2e_test",
    "fuzzer_package",
    "fx_bootfs_test",
    "fx_cc_test_binary",
    "fx_test",
    "fx_test_component",
    "fx_unittest_component",
    "fx_unittest_package",
    "go_test",
    "golden_test",
    "host_cc_test",
    "host_go_test",
    "host_py_test",
    "host_rustc_test",
    "host_shac_test",
    "host_test",
    "host_test_data_files",
    "python_mobly_test",
    "rust_test",
    "rustc_test",
    "wrap_host_rust_test",
}

# Bazel test tags and `bazel_test_suite(test_kinds = ...)` values matching
# //build/bazel/rules/host_tests/test_tags.bzl, //build/bazel/bazel_test_suite.gni,
# and //build/bazel/scripts/bazel_tests_utils.py.
E2E_TAG = "fuchsia:e2e"
NEEDS_ASSEMBLY_TAG = "fuchsia:needs_assembly"
DEFAULT_BAZEL_TEST_KINDS = ("bootfs", "device", "host")
VALID_BAZEL_TEST_KINDS = frozenset({"bootfs", "device", "host", "e2e"})

# Rules and macros that produce the `fx_test`, `fx_bootfs_test`, and
# `host_test` rule kinds, which `fx gen` discovers from `bazel_test_suite()`
# patterns.
BOOTFS_TEST_RULES = frozenset({"fx_bootfs_test"})
DEVICE_TEST_RULES = frozenset(
    {"fuzzer_package", "fx_bootfs_test", "fx_test", "fx_unittest_package"}
)
# Host test macros that unconditionally attach E2E_TAG ("fuchsia:e2e") in-tree.
E2E_TEST_RULES = frozenset({"emulator_go_test", "python_mobly_test"})
# Host test macros that require a device or assembly/emulator runtime and
# therefore cannot execute under `fx bazel test --config=host --config=remote`.
NON_REMOTE_HOST_TEST_RULES = frozenset(
    {"emulator_go_test", "ffx_e2e_test", "python_mobly_test"}
)
HOST_TEST_RULES = {
    "define_and_wrap_host_rust_test",
    "driver_bind_bytecode_test",
    "emulator_go_test",
    "ffx_e2e_test",
    "golden_test",
    "host_cc_test",
    "host_go_test",
    "host_py_test",
    "host_rustc_test",
    "host_shac_test",
    "host_test",
    "python_mobly_test",
    "wrap_host_rust_test",
}
# The subset that passes `tags` on to the discovered target, so that tagging them
# "manual" keeps recursive patterns from selecting them. The other macros (e.g.
# host_cc_test) need an `exclude_tests` entry instead.
MANUAL_TAG_FORWARDING_TEST_RULES = {
    "define_and_wrap_host_rust_test",
    "driver_bind_bytecode_test",
    "emulator_go_test",
    "ffx_e2e_test",
    "fuzzer_package",
    "fx_bootfs_test",
    "fx_test",
    "fx_unittest_package",
    "host_go_test",
    "host_py_test",
    "host_rustc_test",
    "host_test",
    "python_mobly_test",
    "wrap_host_rust_test",
}

GN_NON_TARGET_KEYWORDS = {
    "assert",
    "declare_args",
    "else",
    "foreach",
    "forward_variables_from",
    "if",
    "import",
    "pool",
    "set_default_toolchain",
    "set_defaults",
    "template",
    "toolchain",
}

NOT_TARGETS = GN_NON_TARGET_KEYWORDS

# Starlark rule and macro keyword attributes whose string values are path sentinels,
# compiler/linker/CLI flags, visibility/license specs, target metadata, or bazel2gn
# GN-conversion-only pass-through strings rather than Bazel target dependency labels.
BAZEL_NON_DEP_LABEL_ATTRS = frozenset(
    {
        "additional_cpp_configs",
        "api_area",
        "applicable_licenses",
        "args",
        "binary_name",
        "category",
        "cmd",
        "cmd_bash",
        "component_name",
        "configs",
        "conlyopts",
        "copts",
        "crate_name",
        "cxxopts",
        "default_applicable_licenses",
        "default_visibility",
        "defines",
        "depfile",
        "env",
        "fidl_library_name",
        "friend",
        "gn_output_name",
        "idk_name",
        "imports",
        "include_base",
        "include_dir",
        "includes",
        "inputs",
        "install_root",
        "ldflags",
        "library_name",
        "linkopts",
        "local_defines",
        "max_log_severity",
        "mnemonic",
        "name",
        "non_fidl_deps",
        "output_name",
        "package_name",
        "packages",
        "public_configs",
        "restricted_features",
        "rustc_env",
        "rustc_flags",
        "stub_name",
        "tags",
        "test_args",
        "test_rustc_flags",
        "test_type",
        "tool_output_name",
        "visibility",
    }
)


# Collect AST node IDs inside non-dependency keyword attributes or package_group calls.
def collect_non_dep_ast_node_ids(tree, extra_attrs=()):
    skip_attrs = (
        BAZEL_NON_DEP_LABEL_ATTRS | frozenset(extra_attrs)
        if extra_attrs
        else BAZEL_NON_DEP_LABEL_ATTRS
    )
    node_ids = set()
    for call_node in ast.walk(tree):
        if isinstance(call_node, ast.Call):
            if (
                isinstance(call_node.func, ast.Name)
                and call_node.func.id == "package_group"
            ):
                for sub in ast.walk(call_node):
                    node_ids.add(id(sub))
                continue
            for kw in call_node.keywords:
                if kw.arg in skip_attrs:
                    for sub in ast.walk(kw.value):
                        node_ids.add(id(sub))
    return node_ids


SENTINEL_RE = re.compile(
    r"^[ \t]*(?:##\s*BAZEL2GN SENTINEL[^\n]*|#LOCAL_BAZEL_BUILD_SENTINEL[^\n]*)",
    re.MULTILINE,
)

_GN_CALL_RE = re.compile(r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{')
_WARNING_SEVERITIES = {"WARNING", "WARN", "MINOR", "MEDIUM", "MODERATE"}
_INFO_SEVERITIES = {
    "INFO",
    "INFORMATIONAL",
    "NOTE",
    "NIT",
    "NITPICK",
    "SUGGESTION",
    "OPTIONAL",
    "LOW",
    "FYI",
}


def normalize_severity(severity):
    s = (severity or "").strip().upper()
    if s in _WARNING_SEVERITIES:
        return "WARNING"
    if s in _INFO_SEVERITIES:
        return "INFO"
    return "ERROR"


def emit(
    findings,
    category,
    severity,
    file="",
    line=0,
    message="",
    remediation="",
    source=None,
):
    """Appends a standardized finding dictionary to `findings` and returns it."""
    src = (
        source
        or os.environ.get("PLANTER_CHECK_NAME", "").strip()
        or "planter_check"
    )
    raw_sev = (severity or "").strip()
    sev_out = (
        raw_sev
        if raw_sev in ("error", "warning", "info", "ERROR", "WARNING", "INFO")
        else normalize_severity(raw_sev)
    )
    entry = {
        "source": src,
        "category": category or "",
        "severity": sev_out,
        "file": file or "",
        "line": int(line or 0),
        "message": message or "",
        "remediation": remediation or "",
    }
    if findings is not None:
        findings.append(entry)
    return entry


def emit_json(findings):
    """Prints `findings` as formatted JSON to stdout."""
    print(json.dumps(findings, indent=2))


def normalize_target_dir(raw_dir, workdir=None):
    """Normalizes a package directory argument to a checkout-relative path."""
    d = (raw_dir or "").strip()
    if d.startswith("//"):
        d = d[2:]
    elif workdir and os.path.isabs(d):
        rel = os.path.relpath(os.path.abspath(d), os.path.abspath(workdir))
        if rel != ".." and not rel.startswith("../"):
            d = rel
    while d.startswith("./"):
        d = d[2:]
    d = d.strip("/")
    return "" if d == "." else d


# Parse whitespace- or comma-delimited target directory arguments into normalized
# checkout-relative paths while preserving order.
def parse_target_dirs(raw_dirs, workdir=None):
    """Splits whitespace- or comma-separated target dirs (or an iterable of dirs) into normalized unique paths."""
    raw_items = (
        re.split(r"[\s,]+", raw_dirs or "")
        if raw_dirs is None or isinstance(raw_dirs, str)
        else list(raw_dirs)
    )
    out = []
    for item in raw_items:
        norm = normalize_target_dir(item, workdir=workdir)
        if norm and norm not in out:
            out.append(norm)
    return out


def _is_same_or_subpath(path, root):
    if not path or not root:
        return False
    try:
        real_p = os.path.realpath(os.path.abspath(path))
        real_r = os.path.realpath(os.path.abspath(root))
        return os.path.commonpath([real_p, real_r]) == real_r
    except ValueError:
        return False


def _find_nested_repo_root(abs_workdir, real_workdir, rel_dir):
    norm = normalize_target_dir(rel_dir, workdir=abs_workdir)
    if not norm:
        return ""
    cur = os.path.abspath(os.path.join(abs_workdir, norm))
    while cur:
        real_cur = os.path.realpath(cur)
        if real_cur == real_workdir or not _is_same_or_subpath(
            cur, abs_workdir
        ):
            break
        if os.path.exists(os.path.join(cur, ".git")) or os.path.isdir(
            os.path.join(cur, ".jj")
        ):
            return cur
        parent = os.path.dirname(cur)
        if parent == cur:
            break
        cur = parent
    return ""


def resolve_git_root(workdir, target_dirs=None):
    """Resolves the owning Git/jj repository root for `workdir` and `target_dirs`.

    Honors `PLANTER_GIT_ROOT` when set; otherwise walks up from `target_dirs`
    (or `PLANTER_TARGET_DIRS` / `PLANTER_TARGET_DIR`) to detect a nested
    `.git`/`.jj` repository strictly under `workdir`, falling back to
    `os.path.abspath(workdir)`.
    """
    if not workdir:
        return ""
    abs_wdir = os.path.abspath(workdir)
    real_wdir = os.path.realpath(abs_wdir)
    env_wdir = os.environ.get("PLANTER_WORKDIR", "").strip()
    same_workdir = (
        not env_wdir
        or not os.path.isdir(env_wdir)
        or os.path.realpath(os.path.abspath(env_wdir)) == real_wdir
    )

    env_groot = os.environ.get("PLANTER_GIT_ROOT", "").strip()
    if env_groot:
        cand = (
            os.path.abspath(env_groot)
            if os.path.isabs(env_groot)
            else os.path.abspath(os.path.join(abs_wdir, env_groot))
        )
        if same_workdir or _is_same_or_subpath(cand, abs_wdir):
            return cand

    raw_tdirs = (
        parse_target_dirs(target_dirs, abs_wdir)
        if target_dirs is not None
        else []
    )
    if not raw_tdirs and same_workdir:
        raw_env_dirs = (
            f"{os.environ.get('PLANTER_TARGET_DIRS', '').strip()} "
            f"{os.environ.get('PLANTER_TARGET_DIR', '').strip()}"
        ).strip()
        raw_tdirs = parse_target_dirs(raw_env_dirs, abs_wdir)
    if not raw_tdirs and same_workdir:
        env_changed = os.environ.get("PLANTER_CHANGED_FILES", "").strip()
        if env_changed:
            raw_tdirs = parse_target_dirs(
                [
                    os.path.dirname(ln.strip()) or ln.strip()
                    for ln in env_changed.splitlines()
                    if ln.strip()
                ],
                abs_wdir,
            )

    roots_by_real = {}
    for td in raw_tdirs:
        nested = _find_nested_repo_root(abs_wdir, real_wdir, td)
        chosen = nested or abs_wdir
        roots_by_real[os.path.realpath(chosen)] = chosen
    if len(roots_by_real) == 1:
        only_real, only_path = next(iter(roots_by_real.items()))
        if only_real != real_wdir:
            return only_path
    return abs_wdir


def git_repo_rel_prefix(workdir, git_root=None, target_dirs=None):
    """Returns the POSIX path of `git_root` relative to `workdir` ('' when identical)."""
    if not workdir:
        return ""
    groot = (
        git_root
        if git_root is not None
        else resolve_git_root(workdir, target_dirs=target_dirs)
    )
    if not groot:
        return ""
    real_wdir = os.path.realpath(os.path.abspath(workdir))
    real_groot = os.path.realpath(os.path.abspath(groot))
    if real_groot == real_wdir:
        return ""
    try:
        rel = os.path.relpath(real_groot, real_wdir)
    except ValueError:
        return ""
    if (
        rel in ("", ".")
        or rel == ".."
        or rel.startswith("../")
        or os.path.isabs(rel)
    ):
        return ""
    return rel.replace(os.sep, "/").strip("/")


def resolve_git_context(workdir, target_dirs=None):
    """Returns `(git_root, repo_rel_prefix)` for `workdir` and `target_dirs`."""
    groot = resolve_git_root(workdir, target_dirs=target_dirs)
    return groot, git_repo_rel_prefix(workdir, git_root=groot)


def to_workspace_path(rel_path, repo_prefix):
    """Translates a repo-relative path to a workspace-relative path using `repo_prefix`."""
    norm = (rel_path or "").strip().lstrip("/")
    while norm.startswith("./"):
        norm = norm[2:]
    if norm == ".":
        norm = ""
    pref = (repo_prefix or "").strip("/")
    if not pref:
        return norm
    if not norm:
        return pref
    return f"{pref}/{norm}"


def to_repo_path(ws_path, repo_prefix):
    """Translates a workspace-relative path to a repo-relative path, or None if outside the repo."""
    norm = (ws_path or "").strip().lstrip("/")
    while norm.startswith("./"):
        norm = norm[2:]
    if norm == ".":
        norm = ""
    pref = (repo_prefix or "").strip("/")
    if not pref:
        return norm
    if norm == pref:
        return ""
    if norm.startswith(pref + "/"):
        return norm[len(pref) + 1 :]
    return None


def to_repo_pathspec(ws_path, repo_prefix):
    """Like `to_repo_path`, mapping the repository root itself ('') to '.' for git pathspecs."""
    rel = to_repo_path(ws_path, repo_prefix)
    if rel is None:
        return None
    return rel or "."


def to_repo_pathspecs(ws_paths, repo_prefix):
    """Translates workspace-relative paths/dirs to deduplicated repo-relative git pathspecs."""
    out = []
    for p in ws_paths or ():
        if not (p or "").strip():
            continue
        spec = to_repo_pathspec(p, repo_prefix)
        if spec is not None and spec not in out:
            out.append(spec)
    return out


def translate_repo_paths(paths, repo_prefix):
    """Translates a sequence of repo-relative paths to workspace-relative paths."""
    out = []
    for p in paths or ():
        s = (p or "").strip()
        if s:
            out.append(to_workspace_path(s, repo_prefix))
    return out


def normalize_workspace_path(path, workdir, git_root=None, repo_prefix=None):
    """Normalizes a path from env (workspace-relative, or repo-relative when unambiguous)."""
    norm = (path or "").strip().lstrip("/")
    while norm.startswith("./"):
        norm = norm[2:]
    if norm == ".":
        norm = ""
    pref = (
        repo_prefix
        if repo_prefix is not None
        else git_repo_rel_prefix(workdir, git_root=git_root)
    )
    if not pref or not norm or norm == pref or norm.startswith(pref + "/"):
        return norm
    groot = git_root or (
        os.path.join(os.path.abspath(workdir), pref) if workdir else ""
    )
    if (
        groot
        and workdir
        and os.path.exists(os.path.join(groot, norm))
        and not os.path.exists(os.path.join(workdir, norm))
    ):
        return f"{pref}/{norm}"
    return norm


def normalize_workspace_paths(paths, workdir, git_root=None, repo_prefix=None):
    """Normalizes a sequence of workspace- or repo-relative paths to workspace-relative paths."""
    pref = (
        repo_prefix
        if repo_prefix is not None
        else git_repo_rel_prefix(workdir, git_root=git_root)
    )
    out = []
    for p in paths or ():
        norm = normalize_workspace_path(
            p, workdir, git_root=git_root, repo_prefix=pref
        )
        if norm:
            out.append(norm)
    return out


def git_output(git_root, args, default="", strip=False, timeout=None):
    """Runs `git -C <git_root> <args...>` and returns stdout, or `default` on failure."""
    if not git_root:
        return default
    try:
        proc = subprocess.run(
            ["git", "-C", git_root] + list(args),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return default
    if proc.returncode != 0:
        return default
    return proc.stdout.strip() if strip else proc.stdout


def git_lines(git_root, args, timeout=None):
    """Runs `git -C <git_root> <args...>` and returns stripped non-empty output lines."""
    out = git_output(git_root, args, default="", strip=False, timeout=timeout)
    return [line.strip() for line in out.splitlines() if line.strip()]


def git_ws_lines(git_root, args, repo_prefix="", timeout=None):
    """Runs a path-returning `git` command in `git_root` and returns workspace-relative paths."""
    return translate_repo_paths(
        git_lines(git_root, args, timeout=timeout), repo_prefix
    )


def git_pathspec_lines(
    git_root, prefix_args, ws_path, repo_prefix="", timeout=None
):
    """Runs a pathspec-scoped `git` command in `git_root` for `ws_path`."""
    spec = to_repo_pathspec(ws_path, repo_prefix)
    if spec is None:
        return []
    return git_lines(
        git_root, list(prefix_args) + ["--", spec], timeout=timeout
    )


def git_show(git_root, ref, ws_path, repo_prefix="", default="", timeout=None):
    """Reads `ws_path` at `ref` from `git_root`, translating `ws_path` via `repo_prefix`."""
    if not git_root or not ref:
        return default
    repo_rel = to_repo_path(ws_path, repo_prefix)
    if not repo_rel:
        return default
    return git_output(
        git_root,
        ["show", f"{ref}:{repo_rel}"],
        default=default,
        strip=False,
        timeout=timeout,
    )


def git_cat_file_exists(
    git_root,
    ref,
    ws_path,
    repo_prefix="",
    default_on_error=False,
    timeout=None,
):
    """Returns True when `ws_path` exists at `ref` in `git_root`."""
    if not git_root or not ref:
        return False
    repo_rel = to_repo_path(ws_path, repo_prefix)
    if not repo_rel:
        return False
    try:
        proc = subprocess.run(
            ["git", "-C", git_root, "cat-file", "-e", f"{ref}:{repo_rel}"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=timeout,
            check=False,
        )
        return proc.returncode == 0
    except (OSError, subprocess.SubprocessError):
        return default_on_error


def git_is_ancestor(git_root, anc, desc, timeout=None):
    """Returns True when `anc` is a Git ancestor of `desc` in `git_root`."""
    if not git_root or not anc or not desc:
        return False
    try:
        return (
            subprocess.run(
                [
                    "git",
                    "-C",
                    git_root,
                    "merge-base",
                    "--is-ancestor",
                    anc,
                    desc,
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=timeout,
                check=False,
            ).returncode
            == 0
        )
    except (OSError, subprocess.SubprocessError):
        return False


def git_grep_ws_files(
    workdir,
    grep_args,
    git_root=None,
    repo_prefix=None,
    include_workdir=True,
    timeout=None,
):
    """Runs `git grep` (with `-l`) across outer `workdir` and/or nested `git_root`."""
    scan_repos = []
    seen_real = set()
    if include_workdir and workdir:
        abs_w = os.path.abspath(workdir)
        seen_real.add(os.path.realpath(abs_w))
        scan_repos.append((abs_w, ""))
    if git_root:
        abs_g = os.path.abspath(git_root)
        real_g = os.path.realpath(abs_g)
        if real_g not in seen_real:
            seen_real.add(real_g)
            pref = (
                repo_prefix
                if repo_prefix is not None
                else git_repo_rel_prefix(workdir, git_root=abs_g)
            )
            scan_repos.append((abs_g, pref))
    out = []
    seen_paths = set()
    cmd = ["grep"] + list(grep_args)
    for scan_root, scan_pref in scan_repos:
        for ws_p in git_ws_lines(
            scan_root, cmd, repo_prefix=scan_pref, timeout=timeout
        ):
            if ws_p and ws_p not in seen_paths:
                seen_paths.add(ws_p)
                out.append(ws_p)
    return out


def _git_out(workdir, args):
    return git_output(workdir, args, default="", strip=True)


def _is_ancestor(workdir, anc, desc):
    return git_is_ancestor(workdir, anc, desc)


def with_overlaid_target_dirs(tdirs):
    """Appends `<dir>` for each GN-overlay `build/secondary/<dir>` target dir.

    A `build/secondary/<dir>` task migrates its code to `//<dir>`, so its commit
    subject, `Bazel-Migration-Target:` footer, and committed files name `<dir>`.
    """
    out = list(tdirs or [])
    for td in list(out):
        if td.startswith("build/secondary/"):
            stripped = td[len("build/secondary/") :]
            if stripped and stripped not in out:
                out.append(stripped)
    return out


# Cache upstream directory rename lookups keyed by (workdir, HEAD SHA, old_dir).
_relocated_target_dir_cache = {}


# Follow git history renames when an assigned target directory was moved upstream.
def resolve_relocated_target_dir(workdir, td):
    """Returns the relocated checkout-relative package path if `td` moved upstream, else ''."""
    cur = normalize_target_dir(td, workdir=workdir)
    if (
        not workdir
        or not cur
        or not os.path.isdir(workdir)
        or cur.startswith("build/secondary/")
        or os.path.exists(os.path.join(workdir, cur))
    ):
        return ""
    abs_wdir = os.path.abspath(workdir)
    git_root, repo_prefix = resolve_git_context(abs_wdir, target_dirs=[cur])
    repo_cur = to_repo_path(cur, repo_prefix)
    if not repo_cur:
        return ""
    head_sha = _git_out(
        git_root, ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]
    )
    cache_key = (abs_wdir, os.path.abspath(git_root), head_sha, cur)
    if cache_key in _relocated_target_dir_cache:
        return _relocated_target_dir_cache[cache_key]
    resolved = ""
    probe = repo_cur
    for _ in range(3):
        del_sha = _git_out(
            git_root,
            [
                "log",
                "-n",
                "1",
                "--format=%H",
                "--diff-filter=D",
                "HEAD",
                "--",
                f"{probe}/BUILD.gn",
                f"{probe}/BUILD.bazel",
            ],
        )
        if not del_sha:
            break
        ren_out = _git_out(
            git_root,
            [
                "-c",
                "diff.renameLimit=5000",
                "diff-tree",
                "-r",
                "-M",
                "--diff-filter=R",
                "--name-status",
                f"{del_sha}^",
                del_sha,
            ],
        )
        exact_cand = ""
        fallback_cand = ""
        for line in ren_out.splitlines():
            parts = line.split("\t")
            if len(parts) < 3 or not parts[0].startswith("R"):
                continue
            old_p = parts[1].strip("/")
            new_p = parts[2].strip("/")
            if old_p in (f"{probe}/BUILD.gn", f"{probe}/BUILD.bazel") and (
                os.path.basename(new_p) in ("BUILD.gn", "BUILD.bazel")
            ):
                exact_cand = os.path.dirname(new_p).strip("/")
                break
            if not fallback_cand and old_p.startswith(probe + "/"):
                rel_sub = old_p[len(probe) + 1 :]
                if rel_sub and new_p.endswith("/" + rel_sub):
                    fallback_cand = new_p[: -(len(rel_sub) + 1)].strip("/")
        next_dir = exact_cand or fallback_cand
        if not next_dir or next_dir == probe:
            break
        probe = next_dir
        ws_probe = to_workspace_path(probe, repo_prefix)
        if os.path.isdir(os.path.join(abs_wdir, ws_probe)):
            resolved = ws_probe
            break
    _relocated_target_dir_cache[cache_key] = resolved
    return resolved


# Expand target directories with both `build/secondary/` overlays and upstream git renames.
def with_relocated_target_dirs(workdir, tdirs):
    """Appends overlaid and upstream-relocated target directories to `tdirs`."""
    out = with_overlaid_target_dirs(tdirs)
    if not workdir or not os.path.isdir(workdir):
        return out
    for td in list(out):
        reloc = resolve_relocated_target_dir(workdir, td)
        if reloc and reloc not in out:
            out.append(reloc)
    return out


def _resolve_active_target_dirs(workdir, target_dirs=None):
    """Normalizes explicit `target_dirs` or `$PLANTER_TARGET_DIRS` / `$PLANTER_TARGET_DIR`."""
    if target_dirs is None:
        env_wdir = os.environ.get("PLANTER_WORKDIR", "").strip()
        if (
            workdir
            and env_wdir
            and os.path.isdir(env_wdir)
            and os.path.realpath(workdir) != os.path.realpath(env_wdir)
        ):
            return []
        raw_dirs = os.environ.get("PLANTER_TARGET_DIRS", "").strip()
        raw_dir = os.environ.get("PLANTER_TARGET_DIR", "").strip()
        target_dirs = f"{raw_dirs} {raw_dir}".strip()
    parsed = parse_target_dirs(target_dirs, workdir)
    return with_relocated_target_dirs(workdir, parsed)


_SHARED_INFRA_PREFIXES = (
    "build/bazel/rules/",
    "build/bazel/aspects/",
    "build/bazel/toolchains/",
    "build/bazel/starlark/",
    "build/bazel/scripts/",
    "tools/devshell/",
)


# Check whether the git working tree has uncommitted tracked or untracked task files.
def has_uncommitted_worktree_edits(workdir, target_dirs=None):
    """Returns True when `workdir` (or its resolved nested git root) has uncommitted edits."""
    if not workdir or not os.path.isdir(workdir):
        return False
    git_root, repo_prefix = resolve_git_context(
        workdir, target_dirs=target_dirs
    )
    if not git_root or not os.path.isdir(git_root):
        return False
    raw = []
    for args in (
        ["diff", "--name-only", "HEAD"],
        ["diff", "--cached", "--name-only"],
        ["ls-files", "--others", "--exclude-standard"],
    ):
        raw.extend(_git_out(git_root, args).splitlines())
    for entry in raw:
        raw_path = entry.strip()
        if not raw_path:
            continue
        path = to_workspace_path(raw_path, repo_prefix)
        if (
            path.startswith("third_party/bazel_vendor/")
            or path.startswith("build/info/jiri_generated/")
            or "/__pycache__/" in path
            or path.startswith("__pycache__/")
            or path.endswith(".pyc")
            or (
                "/" not in raw_path
                and re.fullmatch(r"CoderReport[\w.-]*\.json", raw_path)
            )
            or (
                "/" not in path
                and re.fullmatch(r"CoderReport[\w.-]*\.json", path)
            )
        ):
            continue
        return True
    return False


# Match a target directory against a `//<sdir>` commit-subject path token.
def _matches_subject_dir_token(pkg, sdir):
    if not pkg or not sdir:
        return False
    if sdir.startswith(".../"):
        suf = sdir[4:]
        return bool(suf) and (
            pkg == suf or pkg.endswith("/" + suf) or f"/{suf}/" in f"/{pkg}/"
        )
    return (
        pkg == sdir or pkg.startswith(sdir + "/") or sdir.startswith(pkg + "/")
    )


# Detect when HEAD is a stacked prerequisite commit rather than a task commit for `tdirs`.
def is_stacked_prerequisite_head(head_subj, head_msg, head_files, tdirs):
    """Returns True when HEAD is a prerequisite/infrastructure commit outside `tdirs`."""
    if not tdirs:
        return False
    # A build/secondary/<dir> task migrates to //<dir> (commit_message_format.sh), so also
    # match commit subjects and Bazel-Migration-Target footers against the overlaid <dir>.
    tdirs = with_overlaid_target_dirs(tdirs)
    subj = (head_subj or "").strip()
    sdir = (
        subj.split(" //", 1)[1]
        .split()[0]
        .split(":", 1)[0]
        .strip()
        .rstrip(".,;:")
        .strip("/")
        if " //" in subj
        else ""
    )
    subj_matches = bool(sdir) and any(
        _matches_subject_dir_token(td, sdir) for td in tdirs
    )
    if sdir and not subj_matches:
        return True
    bmt_pkgs = {
        m.strip("/")
        for m in re.findall(
            r"(?mi)^Bazel-Migration-Target:\s*//([^:\s]+)", head_msg or ""
        )
        if m.strip("/")
    }
    if bmt_pkgs and not any(
        bp == td or bp.startswith(td + "/") or td.startswith(bp + "/")
        for bp in bmt_pkgs
        for td in tdirs
    ):
        return True
    if not subj.startswith("[bazel_migration]") and not subj_matches:
        touches_shared_infra = any(
            f.strip("/").startswith(_SHARED_INFRA_PREFIXES) for f in head_files
        ) and not any(
            td.startswith(_SHARED_INFRA_PREFIXES)
            or any(p.startswith(td + "/") for p in _SHARED_INFRA_PREFIXES)
            for td in tdirs
        )
        has_unrelated_bmt = any(
            not any(
                bp == td or bp.startswith(td + "/") or td.startswith(bp + "/")
                for td in tdirs
            )
            for bp in bmt_pkgs
        )
        if touches_shared_infra or has_unrelated_bmt:
            return True
    return False


# Check whether a changed path belongs directly to `td` rather than a nested subpackage.
def _is_direct_target_pkg_file(workdir, rel_file, td, commit_files=()):
    """Returns True if `rel_file` belongs to `td` rather than a nested build subpackage."""
    if rel_file == td:
        return True
    if not rel_file.startswith(td + "/"):
        return False
    sub_rel = rel_file[len(td) + 1 :]
    if "/" not in sub_rel:
        return True
    commit_set = set(commit_files)
    parts = sub_rel.split("/")[:-1]
    for idx in range(1, len(parts) + 1):
        sub_pkg = td + "/" + "/".join(parts[:idx])
        for bname in ("BUILD.bazel", "BUILD", "BUILD.gn"):
            cand = f"{sub_pkg}/{bname}"
            if cand in commit_set or os.path.isfile(
                os.path.join(workdir, cand)
            ):
                return False
    return True


def _matches_migration_subject_pkg(pkg, sdir):
    """Returns True if package `pkg` matches the `//<sdir>` target in a commit subject."""
    if not pkg or not sdir:
        return False
    if sdir.startswith(".../"):
        suf = sdir[4:]
        return bool(suf) and (pkg == suf or pkg.endswith("/" + suf))
    return pkg == sdir


# Detect stacked prerequisite commits migrating child or upstream packages outside `tdirs`.
def _is_prerequisite_stack_commit(
    workdir,
    commit_msg,
    subj,
    commit_files,
    tdirs,
    check_untracked=False,
    git_root=None,
    repo_prefix=None,
):
    """Returns True when a migration commit belongs to a stacked prerequisite package."""
    if not tdirs:
        return False
    tdir_set = set(tdirs)
    commit_bazel_pkgs = {
        os.path.dirname(f)
        for f in commit_files
        if os.path.basename(f) in ("BUILD.bazel", "BUILD")
    }
    if commit_bazel_pkgs & tdir_set:
        return False
    if check_untracked:
        if git_root is None or repo_prefix is None:
            groot, rpref = resolve_git_context(workdir, target_dirs=tdirs)
        else:
            groot, rpref = git_root, repo_prefix
        untracked = translate_repo_paths(
            _git_out(
                groot, ["ls-files", "--others", "--exclude-standard"]
            ).splitlines(),
            rpref,
        )
        untracked_bazel_pkgs = {
            os.path.dirname(f)
            for f in untracked
            if os.path.basename(f) in ("BUILD.bazel", "BUILD")
        }
        if untracked_bazel_pkgs & tdir_set:
            return True
    bmt_pkgs = {
        m.group(1).strip("/")
        for m in re.finditer(
            r"(?mi)^Bazel-Migration-Target\s*:\s*@@?//([^:\s]+)", commit_msg
        )
        if m.group(1).strip("/")
    }
    if bmt_pkgs and not (bmt_pkgs & tdir_set):
        return True
    sdir = (
        subj.split(" //", 1)[1]
        .split()[0]
        .split(":", 1)[0]
        .strip()
        .rstrip(".,;:")
        .strip("/")
        if " //" in subj
        else ""
    )
    if (
        sdir
        and commit_bazel_pkgs
        and not any(_matches_migration_subject_pkg(td, sdir) for td in tdirs)
    ):
        return True
    return False


# Resolve the repository `.git` directory without spawning a git subprocess on the fast path.
def _resolve_git_dir_fast(workdir):
    if not workdir or not os.path.isdir(workdir):
        return ""
    dot_git = os.path.join(workdir, ".git")
    if os.path.isdir(dot_git):
        return dot_git
    if os.path.isfile(dot_git):
        try:
            with open(dot_git, encoding="utf-8") as fh:
                first = fh.readline().strip()
            if first.startswith("gitdir:"):
                raw = first.split(":", 1)[1].strip()
                return (
                    raw
                    if os.path.isabs(raw)
                    else os.path.abspath(os.path.join(workdir, raw))
                )
        except OSError:
            pass
    return ""


# Wait for any active `tests_json_parity` baseline working-tree reversion to restore files
# (or run journal recovery if an interrupted run left `restore.json` behind) so concurrent
# static checks never inspect a temporarily reverted checkout.
def wait_for_tests_json_parity_restore(workdir, timeout_sec=180):
    if os.environ.get("PLANTER_IN_TESTS_JSON_PARITY_RESTORE") == "1":
        return
    gdirs = []
    for cand_root in (workdir, resolve_git_root(workdir)):
        gdir = _resolve_git_dir_fast(cand_root)
        if gdir and gdir not in gdirs:
            gdirs.append(gdir)
    for gdir in gdirs:
        parity_dir = os.path.join(gdir, "planter-tests-json-parity")
        journal_path = os.path.join(parity_dir, "restore.json")
        if not os.path.exists(journal_path):
            continue
        lock_path = os.path.join(parity_dir, "lock")
        deadline = time.monotonic() + timeout_sec
        acquired_fd = None
        while time.monotonic() < deadline:
            if not os.path.exists(journal_path):
                break
            try:
                fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o644)
            except OSError:
                break
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                acquired_fd = fd
                break
            except BlockingIOError:
                os.close(fd)
                time.sleep(0.25)
        if acquired_fd is not None:
            still_reverted = os.path.exists(journal_path)
            try:
                fcntl.flock(acquired_fd, fcntl.LOCK_UN)
            except OSError:
                pass
            os.close(acquired_fd)
            if still_reverted:
                parity_sh = os.path.join(
                    os.path.dirname(os.path.abspath(__file__)),
                    "tests_json_parity.sh",
                )
                if os.path.isfile(parity_sh):
                    env = dict(
                        os.environ,
                        PLANTER_WORKDIR=os.path.abspath(workdir),
                        PLANTER_SKIP_BUILD="1",
                        PLANTER_IN_TESTS_JSON_PARITY_RESTORE="1",
                    )
                    subprocess.run(
                        ["bash", parity_sh],
                        cwd=workdir,
                        env=env,
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        timeout=30,
                        check=False,
                    )


def resolve_change_base(workdir, change_base=None, target_dirs=None):
    """Deterministically resolves the git change base for the current check run."""
    wait_for_tests_json_parity_restore(workdir)
    env_resolved = os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
    raw = (
        change_base
        if change_base is not None
        else (env_resolved or os.environ.get("PLANTER_CHANGE_BASE", ""))
    )
    base = (raw or "").strip() or "HEAD"
    if (
        env_resolved
        and change_base is not None
        and base
        in (
            "HEAD",
            os.environ.get("PLANTER_CHANGE_BASE", "").strip(),
        )
    ):
        base = env_resolved

    m_jj = re.fullmatch(r"@(-*)", base)
    if m_jj:
        base = f"HEAD~{len(m_jj.group(1))}" if m_jj.group(1) else "HEAD"

    if not workdir or not os.path.isdir(workdir):
        return base

    git_root, repo_prefix = resolve_git_context(
        workdir, target_dirs=target_dirs
    )
    if not git_root or not os.path.isdir(git_root):
        return base

    head_sha = _git_out(
        git_root, ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]
    )
    if not head_sha:
        return base

    parent_sha = _git_out(
        git_root, ["rev-parse", "--verify", "--quiet", "HEAD~1^{commit}"]
    )
    base_sha = _git_out(
        git_root, ["rev-parse", "--verify", "--quiet", f"{base}^{{commit}}"]
    )
    origin_main = _git_out(
        git_root, ["rev-parse", "--verify", "--quiet", "origin/main^{commit}"]
    )
    merge_base = (
        _git_out(git_root, ["merge-base", origin_main, head_sha])
        if (origin_main and head_sha)
        else ""
    )
    head_on_origin = bool(
        origin_main
        and head_sha
        and (head_sha == origin_main or merge_base == head_sha)
    )
    tdirs = _resolve_active_target_dirs(workdir, target_dirs)
    subj = _git_out(git_root, ["log", "-1", "--format=%s", "HEAD"])
    head_msg = _git_out(git_root, ["log", "-1", "--format=%B", "HEAD"])
    head_files = (
        translate_repo_paths(
            _git_out(
                git_root, ["diff", "--name-only", "HEAD~1", "HEAD"]
            ).splitlines(),
            repo_prefix,
        )
        if parent_sha
        else []
    )
    head_is_prereq = bool(
        parent_sha
        and not head_on_origin
        and _is_prerequisite_stack_commit(
            workdir,
            head_msg,
            subj,
            head_files,
            tdirs,
            check_untracked=True,
            git_root=git_root,
            repo_prefix=repo_prefix,
        )
    )

    if (
        base_sha
        and merge_base
        and base_sha != merge_base
        and _is_ancestor(git_root, base_sha, merge_base)
    ):
        base = merge_base
        base_sha = merge_base
    elif (
        head_sha and base_sha and not _is_ancestor(git_root, base_sha, head_sha)
    ):
        if head_is_prereq:
            base = "HEAD"
        else:
            pair_mb = _git_out(git_root, ["merge-base", base_sha, head_sha])
            parent_on_origin = bool(
                origin_main
                and parent_sha
                and _is_ancestor(git_root, parent_sha, origin_main)
            )
            parent_is_prereq = False
            if parent_sha and not parent_on_origin:
                p_subj = _git_out(
                    git_root, ["log", "-1", "--format=%s", "HEAD~1"]
                )
                p_msg = _git_out(
                    git_root, ["log", "-1", "--format=%B", "HEAD~1"]
                )
                p_parent = _git_out(
                    git_root,
                    ["rev-parse", "--verify", "--quiet", "HEAD~2^{commit}"],
                )
                p_files = (
                    translate_repo_paths(
                        _git_out(
                            git_root,
                            ["diff", "--name-only", p_parent, "HEAD~1"],
                        ).splitlines(),
                        repo_prefix,
                    )
                    if p_parent
                    else []
                )
                parent_is_prereq = _is_prerequisite_stack_commit(
                    workdir,
                    p_msg,
                    p_subj,
                    p_files,
                    tdirs,
                    check_untracked=False,
                    git_root=git_root,
                    repo_prefix=repo_prefix,
                )
            if pair_mb and (
                not merge_base
                or (
                    pair_mb != merge_base
                    and _is_ancestor(git_root, merge_base, pair_mb)
                )
            ):
                base = pair_mb
            elif parent_is_prereq:
                base = "HEAD~1"
            else:
                base = merge_base or ("HEAD~1" if parent_sha else base)
        base_sha = _git_out(
            git_root, ["rev-parse", "--verify", "--quiet", f"{base}^{{commit}}"]
        )

    # Do not step back to HEAD~1 when HEAD is already merged on origin/main
    # (e.g. an upstream [bazel_migration] commit at checkout base while edits
    # are uncommitted) or is a stacked prerequisite commit outside target_dirs.
    if parent_sha and not head_on_origin:
        has_task_footer = bool(
            re.search(
                r"^(?:TAG\s*[:=]\s*.*\bplanter\b|Bazel-Migration-Target\s*:)",
                head_msg,
                re.M | re.I,
            )
        )
        is_mig_subj = (
            subj.startswith(("[bazel_migration]", "[bazel2gn]", "[bazel]"))
            or has_task_footer
        )
        tdirs = with_overlaid_target_dirs(
            _resolve_active_target_dirs(workdir, target_dirs)
        )
        # Include submodule gitlink edits hidden by `.gitmodules` `ignore = all`.
        head_files = translate_repo_paths(
            _git_out(
                git_root,
                [
                    "diff",
                    "--ignore-submodules=none",
                    "--name-only",
                    "HEAD~1",
                    "HEAD",
                ],
            ).splitlines(),
            repo_prefix,
        )
        head_touches_tdirs = any(
            _is_direct_target_pkg_file(workdir, f, td, head_files)
            for td in tdirs
            for f in head_files
        )
        # HEAD is not on origin/main here, so a HEAD commit touching target_dirs
        # is a local task commit unless uncommitted edits sit on top of HEAD or
        # HEAD is a stacked prerequisite commit.
        is_prereq_head = head_is_prereq or is_stacked_prerequisite_head(
            subj, head_msg, head_files, tdirs
        )
        # Advance past a stacked prerequisite commit cherry-picked on top of a pinned base
        # while the current task's edits remain in the working tree (or yet to be made).
        if (
            is_prereq_head
            and base_sha
            and base_sha != head_sha
            and _is_ancestor(git_root, base_sha, head_sha)
        ):
            has_prereq_markers = " //" in subj or bool(
                re.search(r"(?mi)^Bazel-Migration-Target:", head_msg)
            )
            if (
                has_uncommitted_worktree_edits(workdir, target_dirs=target_dirs)
                or not head_touches_tdirs
                or has_prereq_markers
            ):
                return "HEAD"
        is_local_task_head = not is_prereq_head and (
            is_mig_subj or (head_touches_tdirs and bool(origin_main))
        )
        # Keep change_base at HEAD when tdirs is non-empty and HEAD touches none
        # of them (including when tdirs were moved or deleted upstream and HEAD
        # is a stacked prerequisite commit for a different package), or when HEAD
        # already carries a merged Gerrit Reviewed-on: trailer.
        if re.search(r"(?m)^Reviewed-on:\s*\S", head_msg):
            return base
        if is_local_task_head and (base == "HEAD" or base_sha == head_sha):
            if has_uncommitted_worktree_edits(workdir, target_dirs=target_dirs):
                return base
            if not tdirs or head_touches_tdirs:
                return "HEAD~1"
            return base
        if (
            is_local_task_head
            and (head_touches_tdirs or not head_files)
            and base_sha
            and base_sha != parent_sha
            and _is_ancestor(git_root, base_sha, parent_sha)
        ):
            head_cids = re.findall(r"(?mi)^Change-Id:\s*(I[0-9a-f]+)", head_msg)
            parent_subj = _git_out(
                git_root, ["log", "-1", "--format=%s", "HEAD~1"]
            )
            parent_msg = _git_out(
                git_root, ["log", "-1", "--format=%B", "HEAD~1"]
            )
            parent_cids = re.findall(
                r"(?mi)^Change-Id:\s*(I[0-9a-f]+)", parent_msg
            )
            if (
                head_cids and parent_cids and head_cids[-1] != parent_cids[-1]
            ) or (parent_cids and not head_cids):
                return "HEAD~1"
            stack_out = _git_out(
                git_root, ["diff", "--name-only", base_sha, "HEAD~1"]
            )
            stack_files = translate_repo_paths(
                stack_out.splitlines(), repo_prefix
            )
            if is_stacked_prerequisite_head(
                parent_subj, parent_msg, stack_files, tdirs
            ):
                return "HEAD~1"
            if not any(
                any(
                    _is_direct_target_pkg_file(workdir, p, td, stack_files)
                    for td in tdirs
                )
                for p in stack_files
            ):
                return "HEAD~1"
        # Advance past stacked prerequisite commits when edits in target_dirs
        # live in the working tree on top of a prerequisite HEAD commit.
        if (
            is_mig_subj
            and tdirs
            and not head_touches_tdirs
            and (
                base == "HEAD"
                or (
                    base_sha
                    and base_sha != head_sha
                    and _is_ancestor(git_root, base_sha, head_sha)
                )
            )
        ):
            wt_candidates = translate_repo_paths(
                _git_out(git_root, ["diff", "--name-only", "HEAD"]).splitlines()
                + _git_out(
                    git_root, ["diff", "--cached", "--name-only"]
                ).splitlines()
                + _git_out(
                    git_root, ["ls-files", "--others", "--exclude-standard"]
                ).splitlines(),
                repo_prefix,
            )
            wt_touches_tdirs = any(
                f == td or f.startswith(td + "/")
                for td in tdirs
                for f in wt_candidates
            )
            if wt_touches_tdirs:
                stack_out = (
                    _git_out(
                        git_root, ["diff", "--name-only", base_sha, "HEAD"]
                    )
                    if base_sha
                    else ""
                )
                stack_files = translate_repo_paths(
                    stack_out.splitlines(), repo_prefix
                )
                if not any(
                    any(p == td or p.startswith(td + "/") for td in tdirs)
                    for p in stack_files
                ):
                    return "HEAD"

    return base


def changed_files(workdir, change_base=None, target_dirs=None):
    """Returns the list of changed and untracked files relative to `workdir`."""
    eff_base = (
        resolve_change_base(workdir, change_base, target_dirs=target_dirs)
        if (workdir and os.path.isdir(workdir))
        else (change_base or "HEAD")
    )
    git_root, repo_prefix = (
        resolve_git_context(workdir, target_dirs=target_dirs)
        if (workdir and os.path.isdir(workdir))
        else ("", "")
    )
    pinned_base = (
        os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
        or os.environ.get("PLANTER_CHANGE_BASE", "").strip()
    )
    pinned_matches_eff = bool(
        not pinned_base
        or eff_base == pinned_base
        or (
            git_root
            and os.path.isdir(git_root)
            and _git_out(
                git_root,
                ["rev-parse", "--verify", "--quiet", f"{eff_base}^{{commit}}"],
            )
            == _git_out(
                git_root,
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    f"{pinned_base}^{{commit}}",
                ],
            )
        )
    )
    # Filter out unmodified stacked prerequisite files outside target_dirs when eff_base is HEAD.
    tdirs = (
        _resolve_active_target_dirs(workdir, target_dirs)
        if (workdir and os.path.isdir(workdir))
        else []
    )
    if (
        "PLANTER_CHANGED_FILES" in os.environ
        and pinned_matches_eff
        and (
            change_base is None
            or change_base
            in (
                "HEAD",
                os.environ.get("PLANTER_CHANGE_BASE", "").strip(),
                os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip(),
                eff_base,
            )
        )
    ):
        env_files = [
            normalize_workspace_path(
                line.strip(),
                workdir,
                git_root=git_root,
                repo_prefix=repo_prefix,
            )
            for line in os.environ["PLANTER_CHANGED_FILES"].splitlines()
            if line.strip()
        ]
        if (
            eff_base == "HEAD"
            and tdirs
            and git_root
            and os.path.isdir(git_root)
        ):
            head_files = translate_repo_paths(
                _git_out(
                    git_root, ["diff", "--name-only", "HEAD~1", "HEAD"]
                ).splitlines(),
                repo_prefix,
            )
            head_touches_tdirs = any(
                f == td or f.startswith(td + "/")
                for td in tdirs
                for f in head_files
            )
            if head_files and not head_touches_tdirs:
                wt_dirty = set(
                    translate_repo_paths(
                        _git_out(
                            git_root, ["diff", "--name-only", "HEAD"]
                        ).splitlines(),
                        repo_prefix,
                    )
                )
                wt_dirty.update(
                    translate_repo_paths(
                        _git_out(
                            git_root,
                            ["ls-files", "--others", "--exclude-standard"],
                        ).splitlines(),
                        repo_prefix,
                    )
                )
                env_files = [
                    p
                    for p in env_files
                    if p in wt_dirty
                    or any(p == td or p.startswith(td + "/") for td in tdirs)
                ]
        return env_files

    if not git_root or not os.path.isdir(git_root):
        return []

    seen = set()
    result = []

    for cmd in (
        ["git", "-C", git_root, "diff", "--name-only", eff_base],
        ["git", "-C", git_root, "diff", "--cached", "--name-only"],
        ["git", "-C", git_root, "ls-files", "--others", "--exclude-standard"],
    ):
        try:
            out = subprocess.check_output(
                cmd, stderr=subprocess.DEVNULL, text=True
            )
        except Exception:
            continue
        for line in out.splitlines():
            raw_rel = line.strip()
            if not raw_rel:
                continue
            bname = os.path.basename(raw_rel)
            if bname.startswith("CoderReport") and bname.endswith(".json"):
                continue
            ws_rel = to_workspace_path(raw_rel, repo_prefix)
            if not ws_rel or ws_rel in seen:
                continue
            seen.add(ws_rel)
            result.append(ws_rel)

    return result


_BUILD_FILENAME_RE = re.compile(
    r"(?:^|/)(?:BUILD|BUILD\.gn|BUILD\.bazel|MODULE\.bazel|[^/]+\.(?:bzl|gni))$"
)
_REAL_OPEN = _builtins.open
_truncated_blob_map = {}


# Check whether a working-tree build file is 0-byte truncated or unlinked on disk.
def _is_corrupted_worktree_build_candidate(full):
    try:
        if not os.path.lexists(full):
            return False, True
        if (
            not os.path.islink(full)
            and os.path.isfile(full)
            and os.path.getsize(full) == 0
        ):
            return True, False
    except OSError:
        pass
    return False, False


# Exclude intentional Case 1 BUILD.gn removals where sibling or overlaid BUILD.bazel is non-empty.
def _is_intentional_unstaged_gn_removal(wdir, full, rel, head_blob):
    if os.path.basename(rel) != "BUILD.gn" or os.path.lexists(full):
        return False
    bz_cands = [os.path.join(os.path.dirname(full), "BUILD.bazel")]
    pkg = os.path.dirname(rel).strip("/")
    if pkg.startswith("build/secondary/"):
        overlaid_pkg = pkg[len("build/secondary/") :].strip("/")
        if overlaid_pkg:
            bz_cands.append(os.path.join(wdir, overlaid_pkg, "BUILD.bazel"))
    sib_ok = False
    for bz_sib in bz_cands:
        try:
            if (
                not os.path.islink(bz_sib)
                and os.path.isfile(bz_sib)
                and os.path.getsize(bz_sib) > 0
            ):
                sib_ok = True
                break
        except OSError:
            pass
    return sib_ok and b"bazel_test_suite(" not in head_blob


# Collect tracked build files in `workdir` that were committed non-empty in a
# local migration `HEAD` commit but truncated to 0 bytes or unlinked on disk
# (for example after an interrupted write or revert on a degraded FUSE mount).
def find_truncated_head_build_blobs(workdir, target_dirs=None):
    """Maps paths of 0-byte or unlinked working-tree build files to `HEAD` bytes."""
    if not workdir or not os.path.isdir(workdir):
        return {}
    wdir = os.path.abspath(workdir)
    wait_for_tests_json_parity_restore(wdir)
    git_root, repo_prefix = resolve_git_context(wdir, target_dirs=target_dirs)
    if not git_root or not os.path.isdir(git_root):
        return {}
    wt_diff = _git_out(git_root, ["diff", "--name-only", "HEAD"])
    if not wt_diff:
        return {}
    candidates = []
    for raw_ln in wt_diff.splitlines():
        repo_rel = raw_ln.strip()
        if not repo_rel or not _BUILD_FILENAME_RE.search(repo_rel):
            continue
        ws_rel = to_workspace_path(repo_rel, repo_prefix)
        full = os.path.join(wdir, ws_rel)
        is_zero, is_missing = _is_corrupted_worktree_build_candidate(full)
        if not is_zero and not is_missing:
            continue
        candidates.append((repo_rel, ws_rel, full, is_missing))
    if not candidates:
        return {}

    head_sha = _git_out(
        git_root, ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]
    )
    parent_sha = _git_out(
        git_root, ["rev-parse", "--verify", "--quiet", "HEAD~1^{commit}"]
    )
    if not head_sha or not parent_sha:
        return {}
    origin_main = _git_out(
        git_root, ["rev-parse", "--verify", "--quiet", "origin/main^{commit}"]
    )
    if origin_main and (
        head_sha == origin_main
        or _git_out(git_root, ["merge-base", origin_main, head_sha]) == head_sha
    ):
        return {}
    subj = _git_out(git_root, ["log", "-1", "--format=%s", "HEAD"])
    head_msg = _git_out(git_root, ["log", "-1", "--format=%B", "HEAD"])
    if re.search(r"(?m)^Reviewed-on:\s*\S", head_msg):
        return {}
    tdirs = with_overlaid_target_dirs(
        _resolve_active_target_dirs(wdir, target_dirs)
    )
    head_files = translate_repo_paths(
        _git_out(
            git_root,
            [
                "diff",
                "--ignore-submodules=none",
                "--name-only",
                "HEAD~1",
                "HEAD",
            ],
        ).splitlines(),
        repo_prefix,
    )
    if _is_prerequisite_stack_commit(
        wdir,
        head_msg,
        subj,
        head_files,
        tdirs,
        check_untracked=True,
        git_root=git_root,
        repo_prefix=repo_prefix,
    ) or is_stacked_prerequisite_head(subj, head_msg, head_files, tdirs):
        return {}
    has_task_footer = bool(
        re.search(
            r"^(?:TAG\s*[:=]\s*.*\bplanter\b|Bazel-Migration-Target\s*:)",
            head_msg,
            re.M | re.I,
        )
    )
    is_mig_subj = (
        subj.startswith(("[bazel_migration]", "[bazel2gn]", "[bazel]"))
        or has_task_footer
    )
    head_touches_tdirs = any(
        _is_direct_target_pkg_file(wdir, f, td, head_files)
        for td in tdirs
        for f in head_files
    )
    if not (is_mig_subj or (head_touches_tdirs and bool(origin_main))):
        return {}
    if tdirs and not head_touches_tdirs:
        return {}

    staged = set(
        _git_out(git_root, ["diff", "--cached", "--name-only"]).splitlines()
    )
    recovered = {}
    for repo_rel, ws_rel, full, is_missing in candidates:
        if repo_rel in staged:
            continue
        try:
            blob = subprocess.check_output(
                ["git", "-C", git_root, "cat-file", "blob", f"HEAD:{repo_rel}"],
                stderr=subprocess.DEVNULL,
            )
        except Exception:
            continue
        if not blob:
            continue
        if is_missing and _is_intentional_unstaged_gn_removal(
            wdir, full, ws_rel, blob
        ):
            continue
        recovered[os.path.abspath(full)] = blob
        recovered[os.path.realpath(full)] = blob
    return recovered


# Return True if `path` has a recovered non-empty `HEAD` build blob in memory.
def has_recovered_build_blob(path):
    if not path:
        return False
    return os.path.abspath(path) in _truncated_blob_map


# Probe whether `.git` and candidate workspace directories accept non-empty file
# writes during full check runs, returning `(probe_dir, error)` on failure.
def probe_workspace_write_error(workdir, extra_dirs=()):
    skip_b = os.environ.get("PLANTER_SKIP_BUILD", "").strip() not in ("", "0")
    dry_r = os.environ.get("PLANTER_BUILD_DRY_RUN", "").strip() not in ("", "0")
    if skip_b or dry_r or not workdir or not os.path.isdir(workdir):
        return None
    wdir = os.path.abspath(workdir)
    git_root = resolve_git_root(wdir)
    probe_dirs = []
    gdir = _git_out(git_root, ["rev-parse", "--absolute-git-dir"])
    if gdir and os.path.isdir(gdir):
        probe_dirs.append(gdir)
    for raw_d in list(extra_dirs or ()) + [git_root, wdir]:
        if not raw_d:
            continue
        cur = os.path.abspath(raw_d)
        while cur and not os.path.isdir(cur):
            nxt = os.path.dirname(cur)
            if nxt == cur:
                cur = ""
                break
            cur = nxt
        if cur and os.path.isdir(cur) and cur not in probe_dirs:
            probe_dirs.append(cur)
    probe_bytes = b"planter-write-probe\n"
    for pdir in probe_dirs:
        fd = None
        probe_path = None
        try:
            fd, probe_path = _tempfile.mkstemp(
                dir=pdir, prefix=".planter-write-probe."
            )
            os.write(fd, probe_bytes)
            os.close(fd)
            fd = None
            with _REAL_OPEN(probe_path, "rb") as rf:
                if rf.read() != probe_bytes:
                    raise OSError("short write during writability probe")
            os.unlink(probe_path)
        except OSError as err:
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
            return pdir, err
    return None


# Install a read-only open() fallback so static checks evaluate committed `HEAD`
# bytes instead of emitting false-positive empty-file errors when a degraded
# mount leaves 0-byte truncated build files in the working tree.
def install_truncated_worktree_fallback(workdir=None):
    """Installs an in-memory `HEAD` reader for 0-byte truncated build files."""
    wdir = workdir or os.environ.get("PLANTER_WORKDIR", "").strip()
    if not wdir:
        return {}
    blobs = find_truncated_head_build_blobs(wdir)
    if not blobs:
        return {}
    _truncated_blob_map.update(blobs)

    def _fallback_open(
        file,
        mode="r",
        buffering=-1,
        encoding=None,
        errors=None,
        newline=None,
        closefd=True,
        opener=None,
    ):
        if (
            isinstance(file, (str, bytes, os.PathLike))
            and "r" in mode
            and not any(ch in mode for ch in ("w", "a", "x", "+"))
        ):
            try:
                raw_p = os.fsdecode(file)
                key = os.path.abspath(raw_p)
            except Exception:
                raw_p = None
                key = None
            data = _truncated_blob_map.get(key) if key else None
            if data is not None and any(
                _is_corrupted_worktree_build_candidate(key)
            ):
                raw_buf = _io.BytesIO(data)
                if raw_p:
                    try:
                        raw_buf.name = raw_p
                    except Exception:
                        pass
                if "b" in mode:
                    return raw_buf
                return _io.TextIOWrapper(
                    raw_buf,
                    encoding=encoding or "utf-8",
                    errors=errors or "strict",
                    newline=newline,
                )
        return _REAL_OPEN(
            file,
            mode=mode,
            buffering=buffering,
            encoding=encoding,
            errors=errors,
            newline=newline,
            closefd=closefd,
            opener=opener,
        )

    if _builtins.open is _REAL_OPEN:
        _builtins.open = _fallback_open
        _io.open = _fallback_open
    return blobs


if os.environ.get("PLANTER_WORKDIR", "").strip() and (
    os.environ.get("PLANTER_TARGET_DIR", "").strip()
    or os.environ.get("PLANTER_TARGET_DIRS", "").strip()
    or os.environ.get("PLANTER_CHECK_NAME", "").strip()
):
    install_truncated_worktree_fallback()


_review_diff_cache = {}


def read_review_diff_findings(workdir=None):
    """Loads precomputed review_diff findings from PLANTER_REVIEW_DIFF_JSON, or queries planter diff --local when unset."""
    if "PLANTER_REVIEW_DIFF_JSON" in os.environ:
        path = os.environ.get("PLANTER_REVIEW_DIFF_JSON", "").strip()
        if not path or not os.path.isfile(path):
            return []
        try:
            with open(path, encoding="utf-8") as f:
                data = json.load(f)
            return data if isinstance(data, list) else []
        except Exception:
            return []
    if os.environ.get("PLANTER_SKIP_DIFF_COVERAGE") == "1":
        return []
    wdir = (
        workdir or os.environ.get("PLANTER_WORKDIR", "").strip() or os.getcwd()
    )
    if not wdir or not os.path.isdir(wdir):
        return []
    wdir = os.path.abspath(wdir)
    if wdir in _review_diff_cache:
        return list(_review_diff_cache[wdir])
    try:
        import rdeps_lib as rl

        planter_bin = rl.find_planter_bin()
    except Exception:
        planter_bin = None
    if not planter_bin:
        return []
    env = dict(
        os.environ,
        PLANTER_BIN=planter_bin,
        PLANTER_SKIP_DIFF_COVERAGE="1",
    )
    for flag in ("--format=findings-json", "--check-findings"):
        try:
            out = subprocess.run(
                [planter_bin, "diff", "--local", flag, f"--workdir={wdir}"],
                cwd=wdir,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                timeout=15,
            ).stdout.strip()
            findings, parsed_ok = parse_check_findings(out)
            if parsed_ok or out.startswith("["):
                _review_diff_cache[wdir] = findings
                return list(findings)
        except Exception:
            continue
    return []


def strip_comments(text, blank=False):
    """Strips `#` comments outside string literals while preserving line numbers.

    When `blank=True`, replaces comment characters with spaces so character offsets
    remain identical to `text`.
    """
    if not text:
        return ""
    out = []
    i = 0
    n = len(text)
    quote = None
    while i < n:
        c = text[i]
        if quote is not None:
            if c == "\\" and i + 1 < n:
                out.append(text[i : i + 2])
                i += 2
                continue
            if c == quote:
                quote = None
            out.append(c)
            i += 1
        elif c in ('"', "'"):
            quote = c
            out.append(c)
            i += 1
        elif c == "#":
            j = text.find("\n", i)
            if j < 0:
                j = n
            if blank:
                out.append(" " * (j - i))
            i = j
        else:
            out.append(c)
            i += 1
    return "".join(out)


def blank_comments(text):
    """Replaces `#` comments outside strings with spaces, preserving offsets and lines."""
    return strip_comments(text, blank=True)


def gn_code(text):
    """Blanks out GN `#` comments outside double-quoted strings, preserving offsets."""
    if not text:
        return ""
    out = []
    i = 0
    n = len(text)
    in_str = False
    while i < n:
        c = text[i]
        if in_str:
            if c == "\\" and i + 1 < n:
                out.append(text[i : i + 2])
                i += 2
                continue
            in_str = c != '"'
        elif c == '"':
            in_str = True
        elif c == "#":
            j = text.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
            continue
        out.append(c)
        i += 1
    return "".join(out)


# Allow //docs/ `{% includecode %}` repoints that follow a BUILD.gn region tag into
# BUILD.bazel. migration_sanity's includecode_region_tag_removed blocks removing a
# doc-referenced `# [START x]` / `# [END x]` region from BUILD.gn, so a migration that moves
# the region into the same directory's BUILD.bazel must repoint the directive in the same
# CL; build_only_scope and bazel_minimality accept exactly that docs edit (plus a paired
# ```gn -> ```bazel fence language update wrapping the repointed block) and nothing else.
# Example: examples/components/routing echo packages (cl/1973114), structured_config (cl/1980114).
_INCLUDECODE_LINE_RE = re.compile(r"\{%\s*includecode\b.*%\}")
_INCLUDECODE_FENCE_RE = re.compile(r"^(\s*```)gn(\s*)$")
_INCLUDECODE_GERRIT_PATH_RE = re.compile(r'\bgerrit_path\s*=\s*"([^"]+)"')
_INCLUDECODE_REGION_TAG_RE = re.compile(r'\bregion_tag\s*=\s*"([^"]+)"')
_BUILD_REGION_MARKER_RE = re.compile(
    r"^\s*#\s*\[(START|END)\s+([^\]\s]+)\s*\]", re.M
)


def _complete_region_tags(text):
    """Returns region tags that have both `# [START t]` and `# [END t]` in `text`."""
    starts, ends = set(), set()
    for m in _BUILD_REGION_MARKER_RE.finditer(text or ""):
        (starts if m.group(1) == "START" else ends).add(m.group(2))
    return starts & ends


def _read_worktree_text(workdir, rel):
    try:
        with open(
            os.path.join(workdir, rel), encoding="utf-8", errors="replace"
        ) as f:
            return f.read()
    except OSError:
        return None


def _is_valid_includecode_repoint(workdir, change_base, old_line, new_line):
    """Checks one removed/added directive pair is a BUILD.gn -> BUILD.bazel region repoint."""
    old_gp = _INCLUDECODE_GERRIT_PATH_RE.search(old_line)
    new_gp = _INCLUDECODE_GERRIT_PATH_RE.search(new_line)
    tag_m = _INCLUDECODE_REGION_TAG_RE.search(old_line)
    if not (old_gp and new_gp and tag_m):
        return False
    gn_rel = old_gp.group(1).strip("/")
    if os.path.basename(gn_rel) != "BUILD.gn":
        return False
    bazel_rel = os.path.join(os.path.dirname(gn_rel), "BUILD.bazel")
    # The only allowed textual change is the gerrit_path value itself.
    expected = old_line.replace(
        old_gp.group(0), f'gerrit_path="{bazel_rel}"', 1
    )
    if new_gp.group(1).strip("/") != bazel_rel or new_line != expected:
        return False
    tag = tag_m.group(1).strip()
    # The BUILD.gn region must be gone: removed in this CL, or already dangling at the
    # change base because an earlier migration moved it into BUILD.bazel.
    cur_gn = _read_worktree_text(workdir, gn_rel)
    if cur_gn is not None and tag in _complete_region_tags(cur_gn):
        return False
    return tag in _complete_region_tags(_read_worktree_text(workdir, bazel_rel))


def _is_valid_includecode_fence_pair(old_line, new_line):
    """True if old/new only switches a ```gn Markdown code fence to ```bazel."""
    m = _INCLUDECODE_FENCE_RE.match(old_line)
    return bool(m and new_line == f"{m.group(1)}bazel{m.group(2)}")


def is_includecode_repoint_edit(workdir, change_base, path):
    """True if every changed line of an existing docs/**/*.md file is an allowed repoint."""
    norm = path.strip("/")
    if not (norm.startswith("docs/") and norm.endswith(".md")):
        return False
    git_root, repo_prefix = resolve_git_context(workdir)
    repo_norm = to_repo_path(norm, repo_prefix)
    if not repo_norm:
        return False
    if (
        subprocess.call(
            [
                "git",
                "-C",
                git_root,
                "cat-file",
                "-e",
                f"{change_base}:{repo_norm}",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        != 0
    ):
        return False  # Newly added docs files are never allowed.
    diff = _git_out(
        git_root, ["diff", "-U0", "--no-renames", change_base, "--", repo_norm]
    )
    removed, added, added_linenos = [], [], []
    cur_new_line = 0
    for line in diff.splitlines():
        if line.startswith(("+++", "---")):
            continue
        if line.startswith("@@"):
            m = re.search(r"\+(\d+)", line)
            cur_new_line = int(m.group(1)) if m else 0
            continue
        if line.startswith("-"):
            removed.append(line[1:])
        elif line.startswith("+"):
            added.append(line[1:])
            added_linenos.append(cur_new_line)
            if cur_new_line:
                cur_new_line += 1
    if not removed or len(removed) != len(added):
        return False
    # Separate includecode directive lines from optional ```gn -> ```bazel fence lines.
    old_inc = [
        diff_line
        for diff_line in removed
        if _INCLUDECODE_LINE_RE.search(diff_line)
    ]
    old_fence = [
        diff_line
        for diff_line in removed
        if not _INCLUDECODE_LINE_RE.search(diff_line)
    ]
    new_inc = [
        (diff_line, ln)
        for diff_line, ln in zip(added, added_linenos)
        if _INCLUDECODE_LINE_RE.search(diff_line)
    ]
    new_fence = [
        (diff_line, ln)
        for diff_line, ln in zip(added, added_linenos)
        if not _INCLUDECODE_LINE_RE.search(diff_line)
    ]
    if (
        not old_inc
        or len(old_inc) != len(new_inc)
        or len(old_fence) != len(new_fence)
    ):
        return False
    remaining_inc = list(new_inc)
    repointed_pairs = set()
    for old_line in old_inc:
        match = next(
            (
                pair
                for pair in remaining_inc
                if _is_valid_includecode_repoint(
                    workdir, change_base, old_line, pair[0]
                )
            ),
            None,
        )
        if match is None:
            return False
        remaining_inc.remove(match)
        repointed_pairs.add((match[1], match[0]))
    if not old_fence:
        return True
    # Only allow ```gn -> ```bazel fence updates that directly wrap a repointed includecode.
    post_text = _read_worktree_text(workdir, norm)
    post_lines = post_text.splitlines() if post_text is not None else []
    remaining_fence = list(new_fence)
    for old_line in old_fence:
        match = next(
            (
                pair
                for pair in remaining_fence
                if _is_valid_includecode_fence_pair(old_line, pair[0])
            ),
            None,
        )
        if match is None:
            return False
        _, fence_lineno = match
        if not fence_lineno:
            return False
        next_nonempty = next(
            (
                (ln, post_line)
                for ln, post_line in enumerate(
                    post_lines[fence_lineno:], start=fence_lineno + 1
                )
                if post_line.strip()
            ),
            None,
        )
        if next_nonempty not in repointed_pairs:
            return False
        remaining_fence.remove(match)
    return True


def has_sentinel(gn_text):
    """Returns True if `gn_text` contains a BAZEL2GN or LOCAL_BAZEL_BUILD sentinel line."""
    return bool(gn_text and SENTINEL_RE.search(gn_text))


def split_sentinel(gn_text):
    """Splits `gn_text` at the canonical BAZEL2GN SENTINEL line into `(above, below)`.

    If no sentinel line is present, returns `(gn_text, "")`.
    """
    if not gn_text:
        return "", ""
    m = SENTINEL_RE.search(gn_text)
    if not m:
        return gn_text, ""
    return gn_text[: m.start()], gn_text[m.end() :]


# Fuchsia-incompatible external Bazel repositories. migration_sanity, cq_reachability and
# build_verification share these helpers so they give one verdict and one remediation: a
# migrated test that reaches such a repository stays dual-built (synced below
# `## BAZEL2GN SENTINEL`, so its generated GN copy runs in CQ) and is excluded from the
# area's GN `bazel_test_suite()` patterns.
_third_party_target_map_cache = {}
_fuchsia_incompat_ext_repos_cache = {}


def load_third_party_target_map(workdir):
    """Returns `build/tools/bazel2gn/third_party_target_map.json` (Bazel label -> GN label)."""
    wdir = os.path.abspath(workdir)
    if wdir not in _third_party_target_map_cache:
        tp_path = os.path.join(
            wdir, "build", "tools", "bazel2gn", "third_party_target_map.json"
        )
        try:
            with open(tp_path, encoding="utf-8") as tf:
                loaded = json.load(tf)
        except (OSError, ValueError):
            loaded = {}
        _third_party_target_map_cache[wdir] = (
            loaded if isinstance(loaded, dict) else {}
        )
    return _third_party_target_map_cache[wdir]


def fuchsia_incompatible_ext_repos(workdir):
    """Maps third-party Bzlmod modules (and their repo_name aliases) that cannot build for Fuchsia
    to the root-cause module.

    A module in `build/bazel/toplevel.MODULE.bazel` with a `local_path_override` under
    `third_party/` is incompatible when its upstream BUILD.bazel compiles `__Fuchsia__` sources
    that include `<fuchsia/...>` headers without Fuchsia SDK/FIDL deps, or when it depends on such a
    module.
    """
    wdir = os.path.abspath(workdir)
    if wdir in _fuchsia_incompat_ext_repos_cache:
        return _fuchsia_incompat_ext_repos_cache[wdir]
    incompat = {}
    mod_path = os.path.join(wdir, "build/bazel/toplevel.MODULE.bazel")
    try:
        with open(mod_path, encoding="utf-8") as mf:
            mod_txt = mf.read()
    except OSError:
        mod_txt = None
    if mod_txt is not None:
        repo_aliases = {}
        for m in re.finditer(
            r'bazel_dep\([^)]*\bname\s*=\s*"([^"]+)"[^)]*\brepo_name\s*=\s*"([^"]+)"',
            mod_txt,
            re.S,
        ):
            repo_aliases[m.group(1)] = m.group(2)
        mod_dirs = {}
        for m in re.finditer(
            r'local_path_override\(\s*module_name\s*=\s*"([^"]+)"\s*,\s*path\s*=\s*"([^"]+)"',
            mod_txt,
            re.S,
        ):
            mname, mpath = m.group(1), m.group(2)
            if mpath.startswith("third_party/"):
                mod_dirs[mname] = os.path.join(wdir, mpath)
        mod_deps = {m: set() for m in mod_dirs}
        for mname, mroot in mod_dirs.items():
            mfile = os.path.join(mroot, "MODULE.bazel")
            try:
                with open(mfile, encoding="utf-8") as mf:
                    mtxt = mf.read()
                for dm in re.finditer(
                    r'bazel_dep\(\s*name\s*=\s*"([^"]+)"', mtxt
                ):
                    mod_deps[mname].add(dm.group(1))
            except OSError:
                pass
            for cur_root, _, files in os.walk(mroot):
                if "BUILD.bazel" not in files:
                    continue
                try:
                    with open(
                        os.path.join(cur_root, "BUILD.bazel"), encoding="utf-8"
                    ) as bf:
                        btxt = bf.read()
                except OSError:
                    continue
                if "@fuchsia_sdk" in btxt or "//sdk/fidl/" in btxt:
                    continue
                for srel in re.findall(r'"([^"]+\.(?:cc|cpp|c|h))"', btxt):
                    sp = os.path.join(cur_root, srel)
                    if not os.path.isfile(sp):
                        continue
                    try:
                        with open(sp, encoding="utf-8", errors="ignore") as sf:
                            stxt = sf.read()
                    except OSError:
                        continue
                    if "__Fuchsia__" in stxt and re.search(
                        r"#\s*include\s*<fuchsia/[^>]+>", stxt
                    ):
                        incompat[mname] = mname
                        break
                if mname in incompat:
                    break
        changed_prop = True
        while changed_prop:
            changed_prop = False
            for mname, dset in mod_deps.items():
                if mname in incompat:
                    continue
                for dep_m in sorted(dset):
                    if dep_m in incompat:
                        incompat[mname] = incompat[dep_m]
                        changed_prop = True
                        break
        for mname, root_cause_m in list(incompat.items()):
            alias = repo_aliases.get(mname)
            if alias:
                incompat[alias] = root_cause_m
    _fuchsia_incompat_ext_repos_cache[wdir] = incompat
    return incompat


def _ext_repo_dep_labels(bazel_text, dep_labels):
    labels = set(re.findall(r'"(@[^"\s]+)"', bazel_text or ""))
    labels.update(
        label.strip() for label in (dep_labels or ()) if isinstance(label, str)
    )
    return sorted(
        label
        for label in labels
        if label.startswith("@") and not label.startswith(("@//", "@@//"))
    )


def ext_repos_missing_angled_includes(
    workdir, pkg_dir, bazel_text, dep_labels=()
):
    """Returns `//third_party/<prefix>` repos whose upstream BUILD.bazel lacks `includes`.

    Covers external modules mapped in `third_party_target_map.json` that `bazel_text` /
    `dep_labels` reference, whose `third_party/<prefix>/src/BUILD.bazel` sets no `includes`,
    and whose angled `#include <prefix/...>` headers the package's C/C++ sources use (so a
    Fuchsia Bazel build of the package's test fails inside the upstream repo).
    """
    tp_map = load_third_party_target_map(workdir)
    if not tp_map:
        return []
    gn_labels = [
        gn_lbl
        for bz_lbl, gn_lbl in tp_map.items()
        if f'"{bz_lbl}"' in (bazel_text or "")
    ]
    for s in _ext_repo_dep_labels(bazel_text, dep_labels):
        repo_key = s.split("//", 1)[0].split(":", 1)[0]
        gn_labels.append(tp_map.get(s) or tp_map.get(repo_key) or "")
    prefixes = set()
    for gn_lbl in gn_labels:
        if not isinstance(gn_lbl, str) or not gn_lbl.startswith(
            "//third_party/"
        ):
            continue
        sub = gn_lbl[len("//third_party/") :].split(":", 1)[0].strip("/")
        if sub:
            prefixes.add(sub)
            prefixes.add(sub.split("/", 1)[0])
    needed_prefixes = []
    for pref in sorted(prefixes):
        up_bz = os.path.join(workdir, "third_party", pref, "src", "BUILD.bazel")
        try:
            with open(up_bz, encoding="utf-8") as uf:
                up_txt = uf.read()
        except OSError:
            continue
        if not re.search(r"\bincludes\s*=", up_txt):
            needed_prefixes.append(pref)
    if not needed_prefixes:
        return []
    matched = []
    pkg_abs = os.path.join(workdir, pkg_dir.strip("/"))
    try:
        for fn in sorted(os.listdir(pkg_abs)):
            if not fn.endswith((".cc", ".cpp", ".c", ".h", ".hpp")):
                continue
            with open(
                os.path.join(pkg_abs, fn), encoding="utf-8", errors="ignore"
            ) as sf:
                stxt = sf.read()
            for pref in needed_prefixes:
                lbl = f"//third_party/{pref}"
                if lbl not in matched and re.search(
                    r"#\s*include\s*<\s*" + re.escape(pref) + r"/", stxt
                ):
                    matched.append(lbl)
    except OSError:
        return matched
    return matched


def external_repo_test_blockers(
    workdir, pkg_dir, bazel_text, dep_labels=(), device=True
):
    """Returns the external repositories that keep a package's Bazel tests out of Bazel test suites.

    Combines `ext_repos_missing_angled_includes` (any test) with `@<repo>` deps on
    `fuchsia_incompatible_ext_repos` (device tests only, `device=True`).
    """
    blockers = list(
        ext_repos_missing_angled_includes(
            workdir, pkg_dir, bazel_text, dep_labels
        )
    )
    if device:
        incompat = fuchsia_incompatible_ext_repos(workdir)
        if incompat:
            for s in _ext_repo_dep_labels(bazel_text, dep_labels):
                repo_n = s.lstrip("@").split("//", 1)[0].split(":", 1)[0]
                if repo_n in incompat and f"@{repo_n}" not in blockers:
                    blockers.append(f"@{repo_n}")
    return sorted(blockers)


def external_repo_blocked_test_remediation(
    pkg_dir, test_desc="the Bazel test", blockers=()
):
    """Returns the shared remediation for a test blocked by a Fuchsia-incompatible external repo."""
    pkg = pkg_dir.strip("/")
    repo_txt = (
        ", ".join(f"`{b}`" for b in blockers)
        if blockers
        else "the external repository"
    )
    return (
        f"Keep {test_desc} and the other migrated targets in '{pkg}/BUILD.bazel', keep '{pkg}/BUILD.gn' "
        f"dual-built with them synced below `## BAZEL2GN SENTINEL` (re-run `fx bazel2gn -d {pkg}`) so "
        "the generated GN test copy runs in CQ, and keep the Bazel test out of tests.json while "
        f"{repo_txt} cannot build for `@platforms//os:fuchsia`: list `//{pkg}:<test>` in "
        "`exclude_tests` of the area `bazel_test_suite()` whose `tests` pattern matches it (and "
        "don't list it in any `tests`). `fx gen` fails if a `tests` entry matches nothing after "
        f"exclusions, so if an entry like `//{pkg}/...` only matches this test, remove that "
        "entry instead of excluding the test. Name the blocking repository "
        "in the summary and list only exit-0 commands in `Test:` footers and "
        "`CoderReport.test_footers`."
    )


_HOST_ONLY_ENV_NAMES = frozenset(
    {
        "basic_envs",
        "host_env",
        "linux_arm64_env",
        "linux_env",
        "linux_x64_env",
        "mac_env",
    }
)
_DEVICE_ENV_NAME_RE = re.compile(
    r"(?:^|_)(?:aemu|emu|qemu|crosvm|astro|sherlock|nelson|vim3|nuc\d*|iris|"
    r"sorrel|hickory|luis|kola|lilac|kudzu|maple|fuchsia_envs|all_fuchsia_envs|"
    r"ap)(?:_|$)"
)
_ffx_e2e_tag_cache = {}


def _ffx_e2e_test_attaches_e2e_tag(workdir):
    """Returns whether `ffx_e2e_test.bzl` in `workdir` attaches `E2E_TAG`."""
    if not workdir:
        return False
    wdir = os.path.abspath(workdir)
    if wdir in _ffx_e2e_tag_cache:
        return _ffx_e2e_tag_cache[wdir]
    bzl_path = os.path.join(
        wdir, "src/developer/ffx/lib/e2e_emu/ffx_e2e_test.bzl"
    )
    attaches = False
    try:
        with open(bzl_path, encoding="utf-8", errors="replace") as f:
            code = blank_comments(f.read())
        attaches = bool(
            re.search(r"\bE2E_TAG\b", code) or f'"{E2E_TAG}"' in code
        )
    except OSError:
        attaches = False
    _ffx_e2e_tag_cache[wdir] = attaches
    return attaches


def _iter_bazel_ast_tokens(node):
    """Yields `(raw_str_or_name, is_label_literal)` tokens from a Starlark list/select AST expr."""
    if node is None:
        return
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        yield node.value, True
    elif isinstance(node, ast.Name):
        if node.id != "None":
            yield node.id, False
    elif isinstance(node, (ast.List, ast.Tuple)):
        for elt in node.elts:
            yield from _iter_bazel_ast_tokens(elt)
    elif isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        yield from _iter_bazel_ast_tokens(node.left)
        yield from _iter_bazel_ast_tokens(node.right)
    elif (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Name)
        and node.func.id == "select"
        and node.args
        and isinstance(node.args[0], ast.Dict)
    ):
        for val in node.args[0].values:
            yield from _iter_bazel_ast_tokens(val)


def bazel_ast_has_tag(tags_node, tag_literal, tag_symbols=()):
    """Returns True if a Starlark `tags` AST expr statically contains `tag_literal` or a symbol."""
    return any(
        (is_lit and val == tag_literal) or (not is_lit and val in tag_symbols)
        for val, is_lit in _iter_bazel_ast_tokens(tags_node)
    )


def bazel_ast_has_e2e_tag(tags_node):
    """Returns True if a Starlark `tags` AST expr contains `E2E_TAG` / `"fuchsia:e2e"`."""
    return bazel_ast_has_tag(tags_node, E2E_TAG, ("E2E_TAG",))


def bazel_ast_has_device_environments(envs_node):
    """Returns True if a `host_test`-family `environments` AST expr targets a device environment."""
    for raw, is_lit in _iter_bazel_ast_tokens(envs_node):
        if is_lit:
            norm = re.sub(r"^@@?//", "//", raw.strip())
            if norm.startswith("//build/testing/environments:"):
                if norm.split(":", 1)[1] not in _HOST_ONLY_ENV_NAMES:
                    return True
                continue
            env_name = norm.rsplit(":", 1)[-1].rsplit("/", 1)[-1]
        else:
            env_name = raw
        if env_name not in _HOST_ONLY_ENV_NAMES and _DEVICE_ENV_NAME_RE.search(
            env_name
        ):
            return True
    return False


def bazel_test_kind(rule, tags_node=None, envs_node=None, workdir=None):
    """Returns the GN `bazel_test_suite(test_kinds = ...)` kind for a Bazel test call.

    Returns one of `"bootfs"`, `"device"`, `"e2e"`, `"host"`, or `None` when
    `rule` is not a recognized discoverable test rule. Mirrors
    `//build/bazel/scripts/bazel_tests_utils.py`, classifying `host_test`-family
    targets as `"e2e"` strictly by `"fuchsia:e2e"` (`E2E_TAG`) rather than
    `environments`.
    """
    _ = envs_node
    if rule in BOOTFS_TEST_RULES:
        return "bootfs"
    if rule in DEVICE_TEST_RULES:
        return "device"
    if rule in E2E_TEST_RULES:
        return "e2e"
    if rule in HOST_TEST_RULES:
        if bazel_ast_has_e2e_tag(tags_node) or (
            rule == "ffx_e2e_test" and _ffx_e2e_test_attaches_e2e_tag(workdir)
        ):
            return "e2e"
        return "host"
    return None


@dataclasses.dataclass(frozen=True)
class BazelTestPatternGroup:
    """One `bazel_test_suite(tests = ..., exclude_tests = ..., test_kinds = ...)` in GN.

    `tests` and `exclude_tests` hold the literal `//...` strings of those lists,
    and `test_kinds` holds the selected kind strings (defaulting to
    `("bootfs", "device", "host")` when omitted).
    """

    gn_file: str
    line: int
    name: str
    tests: tuple[str, ...]
    exclude_tests: tuple[str, ...]
    test_kinds: tuple[str, ...] = DEFAULT_BAZEL_TEST_KINDS

    @property
    def gn_dir(self):
        return os.path.dirname(self.gn_file)

    @property
    def gn_label(self):
        return f"//{self.gn_dir}:{self.name}"


_BAZEL_TEST_PATTERN_TARGET_RE = re.compile(
    r'\bbazel_test_suite\(\s*"([^"]+)"\s*\)\s*\{'
)
_TEST_KINDS_SCAN_RE = re.compile(
    r'"(?:\\.|[^"\\])*"|([{}])|\btest_kinds\s*([+-]?=)\s*\['
)
_bazel_test_pattern_groups_cache = {}


def normalize_bazel_test_label(label):
    """Returns `label` without a leading `@`/`@@` and with an explicit target name."""
    label = re.sub(r"^@@?//", "//", label.strip())
    if label.endswith("/...") or ":" in label:
        return label
    return f"{label}:{os.path.basename(label.rstrip('/'))}"


def bazel_test_pattern_matches(pattern, label):
    """Returns whether a `tests` entry matches the test `label`.

    This mirrors `_discover_tests` in //build/bazel/scripts/bazel_tests_utils.py:
    `//foo/...` matches every label in `//foo` and its subpackages (but not
    `//foobar`), and anything else must equal the label. Patterns aren't
    normalized, because `fx gen` rejects shorthand like `//foo` or `@//foo:t`.
    """
    label = normalize_bazel_test_label(label)
    if not pattern.endswith("/..."):
        return label == pattern
    package = label.split(":", 1)[0]
    return f"{package}/".startswith(pattern[: -len("...")])


def _gn_string_list(body, attr):
    """`//...` strings assigned or appended to `attr` in a blanked GN block body."""
    out = []
    for m in re.finditer(r"\b" + re.escape(attr) + r"\s*\+?=\s*\[", body):
        end = find_closing_delim(body, m.end() - 1, "[", "]")
        out += re.findall(r'"(//[^"]*)"', body[m.end() : end])
    return out


def _parse_gn_test_kinds(body):
    """Parses `test_kinds` from a comment-blanked GN `bazel_test_suite` block body.

    Mirrors `//scripts/shac/bazel_lint/checks/no_undiscovered_test_targets.py`:
    defaults to `DEFAULT_BAZEL_TEST_KINDS` when omitted, applies unconditional
    `=`, `+=`, and `-=` in order, and unions conditional-only assignments with
    `DEFAULT_BAZEL_TEST_KINDS`.
    """
    kinds = []
    has_uncond_assign = False
    depth = 0
    pos = 0
    while True:
        m = _TEST_KINDS_SCAN_RE.search(body, pos)
        if not m:
            break
        brace, op = m.group(1), m.group(2)
        if brace == "{":
            depth += 1
            pos = m.end()
            continue
        if brace == "}":
            depth = max(0, depth - 1)
            pos = m.end()
            continue
        if not op:
            pos = m.end()
            continue
        end = find_closing_delim(body, m.end() - 1, "[", "]")
        vals = [
            v
            for v in re.findall(r'"([^"]*)"', body[m.end() : end])
            if v in VALID_BAZEL_TEST_KINDS
        ]
        conditional = depth > 0
        if op == "=" and not conditional:
            has_uncond_assign = True
            kinds = list(dict.fromkeys(vals))
        elif op in ("=", "+="):
            kinds = list(dict.fromkeys([*kinds, *vals]))
        elif op == "-=" and not conditional:
            drop = set(vals)
            kinds = [k for k in kinds if k not in drop]
        pos = end + 1
    if has_uncond_assign:
        return tuple(kinds)
    if kinds:
        return tuple(dict.fromkeys((*DEFAULT_BAZEL_TEST_KINDS, *kinds)))
    return DEFAULT_BAZEL_TEST_KINDS


def parse_bazel_test_pattern_groups(gn_text, gn_file):
    """Returns the `BazelTestPatternGroup`s defined in one GN file's text.

    Targets without `tests` are skipped.
    """
    code = blank_comments(gn_text)
    groups = []
    for m in _BAZEL_TEST_PATTERN_TARGET_RE.finditer(code):
        name = m.group(1)
        body = code[m.end() : find_closing_delim(code, m.end() - 1)]
        tests = _gn_string_list(body, "tests")
        if not tests:
            continue
        groups.append(
            BazelTestPatternGroup(
                gn_file=gn_file,
                line=code.count("\n", 0, m.start()) + 1,
                name=name,
                tests=tuple(tests),
                exclude_tests=tuple(_gn_string_list(body, "exclude_tests")),
                test_kinds=_parse_gn_test_kinds(body),
            )
        )
    return groups


def find_bazel_test_pattern_groups(workdir):
    """Returns every `BazelTestPatternGroup` in the worktree's GN files.

    Patterns can sit far from the tests they match (e.g. a product bundle
    group under //bundles), so this scans the whole worktree once with
    `git grep` and caches the result. fuchsia.git ignores /vendor/, so
    vendor/google is grepped as its own repository when it's checked out.
    """
    wdir = os.path.abspath(workdir)
    if wdir in _bazel_test_pattern_groups_cache:
        return _bazel_test_pattern_groups_cache[wdir]
    rels = []
    repo_rels = [""]
    vendor_dir = os.path.join(wdir, "vendor")
    if os.path.isdir(vendor_dir):
        try:
            for entry in sorted(os.listdir(vendor_dir)):
                cand_rel = f"vendor/{entry}"
                cand_dir = os.path.join(wdir, cand_rel)
                if os.path.isdir(cand_dir) and os.path.exists(
                    os.path.join(cand_dir, ".git")
                ):
                    repo_rels.append(cand_rel)
        except OSError:
            pass
    for repo_rel in repo_rels:
        repo_dir = os.path.join(wdir, repo_rel) if repo_rel else wdir
        if repo_rel and not os.path.exists(os.path.join(repo_dir, ".git")):
            continue
        # Query tracked files separately from untracked files: `git grep
        # --untracked` prunes `.gitignore`-matched directories and silently
        # omits force-tracked (`git add -f`) files inside them. Listing
        # untracked non-ignored `.gn`/`.gni` files via `git ls-files` still
        # discovers newly added area BUILD.gn files without grepping the
        # tracked tree twice.
        matched = set()
        for git_args in (
            [
                "grep",
                "-l",
                "-E",
                r"\bbazel_test_suite\(",
                "--",
                "*.gn",
                "*.gni",
            ],
            [
                "ls-files",
                "--others",
                "--exclude-standard",
                "--",
                "*.gn",
                "*.gni",
            ],
        ):
            try:
                out = subprocess.run(
                    ["git", "-C", repo_dir, *git_args],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL,
                    text=True,
                    timeout=300,
                    check=False,
                ).stdout
            except (OSError, subprocess.SubprocessError):
                out = ""
            matched.update(r.strip() for r in out.splitlines() if r.strip())
        rels += [
            os.path.join(repo_rel, r) if repo_rel else r
            for r in sorted(matched)
        ]
    groups = []
    for rel in rels:
        try:
            with open(os.path.join(wdir, rel), encoding="utf-8") as f:
                text = f.read()
        except (OSError, UnicodeDecodeError):
            continue
        groups += parse_bazel_test_pattern_groups(text, rel)
    _bazel_test_pattern_groups_cache[wdir] = groups
    return groups


def bazel_test_selection(groups, label, manual=False, test_kind=None):
    """Returns `(selecting, excluding)` lists of groups for one Bazel test.

    A group selects the test when its `test_kinds` includes `test_kind` (when
    provided), one of its `tests` entries matches, and none of its exclusions
    do. Like `bazel test`, recursive patterns skip tests tagged "manual", so
    those are only selected when listed by label.
    """
    label = normalize_bazel_test_label(label)
    selecting, excluding = [], []
    for g in groups:
        if test_kind is not None and test_kind not in g.test_kinds:
            continue
        if any(bazel_test_pattern_matches(p, label) for p in g.exclude_tests):
            excluding.append(g)
            continue
        if any(
            bazel_test_pattern_matches(p, label)
            and not (manual and p.endswith("/..."))
            for p in g.tests
        ):
            selecting.append(g)
    return selecting, excluding


def nearest_bazel_test_suite_for_package(groups, pkg, test_kind=None):
    """Returns the area `bazel_test_suite` for `pkg`.

    That's the deepest suite in `pkg` or an ancestor whose patterns cover
    `pkg` (and whose `test_kinds` includes `test_kind`, when provided), else
    the deepest matching ancestor suite (except for `test_kind == "e2e"`, where
    non-covering product/specific suites are skipped), or `None` when no
    matching ancestor exists. A deeper suite that doesn't cover `pkg` (e.g.
    one listing a few labels) shouldn't win over an area suite that does.
    """
    pkg = pkg.strip("/")
    probe = f"//{pkg}:_"
    best, best_key = None, None
    for g in groups:
        if test_kind is not None and test_kind not in g.test_kinds:
            continue
        d = g.gn_dir
        if d and pkg != d and not pkg.startswith(d + "/"):
            continue
        covers = any(
            bazel_test_pattern_matches(p, probe) for p in g.tests
        ) and not any(
            bazel_test_pattern_matches(p, probe) for p in g.exclude_tests
        )
        if test_kind == "e2e" and not covers:
            continue
        key = (covers, len(d.split("/")) if d else 0)
        if best_key is None or key > best_key:
            best, best_key = g, key
    return best


def find_closing_delim(code, open_idx, open_ch="{", close_ch="}"):
    """Returns the index of `close_ch` matching `open_ch` at `code[open_idx]`, ignoring strings."""
    depth = 0
    quote = None
    i = open_idx
    n = len(code)
    while i < n:
        c = code[i]
        if quote is not None:
            if c == "\\" and i + 1 < n:
                i += 2
                continue
            if c == quote:
                quote = None
        elif c in ('"', "'"):
            quote = c
        elif c == open_ch:
            depth += 1
        elif c == close_ch:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return n


def quote_bare_gn_list_ident(code, name, value):
    """Replaces bare `name` identifiers used as GN list elements with `"value"`.

    GN `foreach(name, list) { deps += [ name ] }` bodies reference the loop
    variable without quotes; string-only interpolation would otherwise drop
    those list elements. String literals and member accesses are left intact.
    """
    if not name or name not in code:
        return code
    out = []
    i, n, depth = 0, len(code), 0
    while i < n:
        c = code[i]
        if c == '"':
            j = i + 1
            while j < n and code[j] != '"':
                j += 2 if code[j] == "\\" else 1
            out.append(code[i : j + 1])
            i = j + 1
            continue
        if c == "[":
            depth += 1
        elif c == "]":
            depth = max(0, depth - 1)
        elif depth > 0 and (c.isalpha() or c == "_"):
            m = re.match(r"[A-Za-z_]\w*", code[i:])
            tok = m.group(0)
            prev = code[i - 1] if i else ""
            end = i + len(tok)
            nxt = code[end] if end < n else ""
            if (
                tok == name
                and prev not in ".$"
                and not prev.isalnum()
                and nxt not in ".(["
            ):
                out.append('"' + value.replace('"', '\\"') + '"')
            else:
                out.append(tok)
            i = end
            continue
        out.append(c)
        i += 1
    return "".join(out)


def extract_gn_targets(gn_text, include_templates=False):
    """Extracts GN target blocks from `gn_text`.

    Returns a list of dicts with keys:
      `type`, `tmpl`, `rule`, `name`, `line`, `body`, `clean_body`, `start`, `end`.
    """
    if not gn_text:
        return []
    code = blank_comments(gn_text)
    targets = []
    for m in _GN_CALL_RE.finditer(code):
        tmpl = m.group(1)
        name = m.group(2)
        if tmpl in GN_NON_TARGET_KEYWORDS and not (
            include_templates and tmpl == "template"
        ):
            continue
        brace_idx = m.end() - 1
        close_idx = find_closing_delim(code, brace_idx, "{", "}")
        line_no = code.count("\n", 0, m.start(1)) + 1
        raw_body = gn_text[brace_idx + 1 : close_idx]
        clean_body = code[brace_idx + 1 : close_idx]
        targets.append(
            {
                "type": tmpl,
                "tmpl": tmpl,
                "rule": tmpl,
                "name": name,
                "line": line_no,
                "body": raw_body,
                "clean_body": clean_body,
                "start": m.start(1),
                "end": min(len(gn_text), close_idx + 1),
            }
        )
    return targets


def read_imported_gni_text(
    wdir, pkg_rel, raw_imp, base_rev="", prefer_base=False
):
    """Reads an imported `.gni` file from disk or `base_rev`, returning `(text, gni_dir)`."""
    imp = (raw_imp or "").strip()
    if not imp or not wdir:
        return "", ""
    clean_pkg = (pkg_rel or "").strip("/")
    if imp.startswith("//"):
        gni_rel = imp[2:].lstrip("/")
    else:
        gni_rel = os.path.normpath(os.path.join(clean_pkg, imp)).replace(
            "\\", "/"
        )
    if not gni_rel or gni_rel.startswith(".."):
        return "", ""
    gni_dir = os.path.dirname(gni_rel).strip("/")
    cands = [gni_rel]
    if not gni_rel.startswith("build/secondary/"):
        cands.append(f"build/secondary/{gni_rel}")

    git_root, repo_prefix = resolve_git_context(
        wdir, target_dirs=[clean_pkg] if clean_pkg else None
    )

    def _from_base(rel_path):
        if not base_rev:
            return None
        repo_rel = to_repo_path(rel_path, repo_prefix)
        if not repo_rel:
            return None
        try:
            return subprocess.check_output(
                ["git", "-C", git_root, "show", f"{base_rev}:{repo_rel}"],
                stderr=subprocess.DEVNULL,
                text=True,
            )
        except Exception:
            return None

    def _from_disk(rel_path):
        abs_path = os.path.join(wdir, rel_path)
        if not os.path.isfile(abs_path):
            return None
        try:
            with open(abs_path, encoding="utf-8") as gf:
                return gf.read()
        except OSError:
            return None

    readers = (
        (_from_base, _from_disk) if prefer_base else (_from_disk, _from_base)
    )
    for cand_rel in cands:
        for reader in readers:
            txt = reader(cand_rel)
            if txt is not None:
                return txt, gni_dir
    return "", ""


def expand_gn_foreach_or_var_dep_items(
    gn_items, wdir, pkg_rel, base_rev="", tname="", base_gn_text=None
):
    """Expands target-scoped GN `foreach(...)` and `$var`/`${var}` (including `.gni` imports)."""
    if not gn_items or not any("$" in s for s in gn_items):
        return gn_items, False
    clean_pkg = (pkg_rel or "").strip("/")
    gn_rel = f"{clean_pkg}/BUILD.gn" if clean_pkg else "BUILD.gn"
    sec_rel = (
        f"build/secondary/{gn_rel}"
        if clean_pkg and not clean_pkg.startswith("build/secondary/")
        else ""
    )
    gn_cands = [gn_rel] + ([sec_rel] if sec_rel else [])
    base_gn = base_gn_text or ""
    if not base_gn and wdir and base_rev:
        git_root, repo_prefix = resolve_git_context(
            wdir, target_dirs=[clean_pkg] if clean_pkg else None
        )
        for cand_rel in gn_cands:
            repo_cand = to_repo_path(cand_rel, repo_prefix)
            if not repo_cand:
                continue
            try:
                base_gn = subprocess.check_output(
                    ["git", "-C", git_root, "show", f"{base_rev}:{repo_cand}"],
                    stderr=subprocess.DEVNULL,
                    text=True,
                )
                if base_gn:
                    break
            except Exception:
                base_gn = ""
    if not base_gn and wdir:
        for cand_rel in gn_cands:
            gn_path = os.path.join(wdir, cand_rel)
            if os.path.isfile(gn_path):
                try:
                    with open(gn_path, encoding="utf-8") as gf:
                        base_gn = gf.read()
                    if base_gn:
                        break
                except OSError:
                    base_gn = ""
    if not base_gn:
        return gn_items, False
    clean_gn = blank_comments(base_gn)
    str_lit_re = re.compile(r'"((?:[^"\\]|\\.)*)"')
    gn_target_re = re.compile(r'\b([A-Za-z_]\w*)\(\s*"([^"]+)"\s*\)\s*\{')
    skip_blk_re = re.compile(
        r"(?:template|declare_args|forward_variables_from)\s*\([^)]*\)\s*\{"
    )
    fe_blk_re = re.compile(
        r"\bforeach\s*\(\s*([A-Za-z_]\w*)\s*,\s*(?:([A-Za-z_]\w*)|(\[[^\]]*\]))\s*\)\s*\{"
    )
    not_targets = {
        "if",
        "else",
        "template",
        "declare_args",
        "foreach",
        "forward_variables_from",
    }
    target_str_attrs = {
        "name",
        "output_name",
        "crate_name",
        "source_root",
        "edition",
        "package_name",
        "component_name",
        "manifest",
        "test_type",
    }

    def _interp_gn_str(s, svars):
        if not svars or "$" not in s:
            return s
        out = s
        for _ in range(4):
            prev = out
            for k, v in svars.items():
                out = out.replace(f"${{{k}}}", v)
                out = re.sub(
                    rf"\${re.escape(k)}(?![A-Za-z0-9_])",
                    lambda _m, v=v: v,
                    out,
                )
            if out == prev or "$" not in out:
                break
        return out

    def _mask_gn_blocks(txt, mask_targets=True, mask_foreach=True):
        chars = list(txt)
        i, n, in_str = 0, len(txt), False
        while i < n:
            c = txt[i]
            if in_str:
                if c == "\\":
                    i += 2
                    continue
                in_str = c != '"'
                i += 1
                continue
            if c == '"':
                in_str = True
                i += 1
                continue
            if (c.isalpha() or c == "_") and (
                i == 0 or not (txt[i - 1].isalnum() or txt[i - 1] == "_")
            ):
                fm = fe_blk_re.match(txt, i) if mask_foreach else None
                sm = (
                    skip_blk_re.match(txt, i)
                    if not fm and mask_targets
                    else None
                )
                tm = (
                    gn_target_re.match(txt, i)
                    if not fm and not sm and mask_targets
                    else None
                )
                if fm or sm or (tm and tm.group(1) not in not_targets):
                    b_open = (fm or sm or tm).end() - 1
                    b_close = find_closing_delim(txt, b_open, "{", "}")
                    for k in range(b_open + 1, min(b_close, n)):
                        if chars[k] != "\n":
                            chars[k] = " "
                    i = b_close + 1
                    continue
            i += 1
        return "".join(chars)

    def _collect_scope(
        masked_txt, base_strs=None, base_lists=None, in_target=False
    ):
        s_vars = dict(base_strs or {})
        l_vars = {k: list(v) for k, v in (base_lists or {}).items()}
        events = []
        for sm in re.finditer(
            r'(?m)^\s*([A-Za-z_]\w*)\s*=\s*"((?:[^"\\]|\\.)*)"', masked_txt
        ):
            events.append((sm.start(), "str", sm))
        for vm in re.finditer(
            r"(?m)^\s*([A-Za-z_]\w*)\s*(\+?=)\s*\[", masked_txt
        ):
            events.append((vm.start(), "list", vm))
        events.sort(key=lambda e: e[0])
        for _, kind, m in events:
            vname = m.group(1)
            if kind == "str":
                if not (in_target and vname in target_str_attrs):
                    s_vars[vname] = _interp_gn_str(m.group(2), s_vars)
            else:
                b_open = m.end() - 1
                b_close = find_closing_delim(masked_txt, b_open, "[", "]")
                vals = [
                    _interp_gn_str(v, s_vars)
                    for v in str_lit_re.findall(
                        masked_txt[b_open + 1 : b_close]
                    )
                ]
                if m.group(2) == "+=":
                    l_vars.setdefault(vname, []).extend(vals)
                else:
                    l_vars[vname] = vals
        return s_vars, l_vars

    def _collect_foreach_headers(chunk, l_vars, s_vars):
        fe_map = {}
        for fm in fe_blk_re.finditer(chunk):
            vals = (
                l_vars.get(fm.group(2), [])
                if fm.group(2)
                else [
                    _interp_gn_str(v, s_vars)
                    for v in str_lit_re.findall(fm.group(3) or "")
                ]
            )
            if vals:
                fe_map[fm.group(1)] = vals
        return fe_map

    imp_strs, imp_lists, foreach_vars = {}, {}, {}
    if wdir:
        for raw_imp in re.findall(r'\bimport\(\s*"([^"$]+)"\s*\)', clean_gn):
            gni_txt, _ = read_imported_gni_text(
                wdir, clean_pkg, raw_imp, base_rev, prefer_base=bool(base_rev)
            )
            if gni_txt:
                clean_gni = blank_comments(gni_txt)
                imp_strs, imp_lists = _collect_scope(
                    _mask_gn_blocks(clean_gni), imp_strs, imp_lists
                )
                foreach_vars.update(
                    _collect_foreach_headers(
                        _mask_gn_blocks(
                            clean_gni, mask_targets=True, mask_foreach=False
                        ),
                        imp_lists,
                        imp_strs,
                    )
                )

    top_masked = _mask_gn_blocks(clean_gn)
    gn_str_vars, gn_list_vars = _collect_scope(top_masked, imp_strs, imp_lists)
    masked_no_fe = _mask_gn_blocks(
        clean_gn, mask_targets=True, mask_foreach=False
    )
    masked_fe_only = _mask_gn_blocks(
        clean_gn, mask_targets=False, mask_foreach=True
    )

    cand_names = [tname] if tname else [""]
    if tname:
        for suf in ("_unittest", "_test", "_bin"):
            if tname.endswith(suf) and len(tname) > len(suf):
                cand_names.append(tname[: -len(suf)])

    matched_target = False
    for want_tn in cand_names:
        for fm in fe_blk_re.finditer(masked_no_fe):
            if not want_tn:
                break
            lvar = fm.group(1)
            b_open = fm.end() - 1
            b_close = find_closing_delim(clean_gn, b_open, "{", "}")
            fbody = clean_gn[b_open + 1 : b_close]
            pre_strs, pre_lists = _collect_scope(
                top_masked[: fm.start()], imp_strs, imp_lists
            )
            domain_vals = (
                pre_lists.get(fm.group(2), gn_list_vars.get(fm.group(2), []))
                if fm.group(2)
                else [
                    _interp_gn_str(v, pre_strs)
                    for v in str_lit_re.findall(fm.group(3) or "")
                ]
            )
            if not domain_vals:
                continue
            masked_fbody = _mask_gn_blocks(fbody)
            for val in domain_vals:
                iter_strs = dict(pre_strs)
                iter_strs[lvar] = val
                iter_strs, iter_lists = _collect_scope(
                    masked_fbody, iter_strs, pre_lists
                )
                iter_strs[lvar] = val
                for tm in gn_target_re.finditer(fbody):
                    if tm.group(1) in not_targets:
                        continue
                    raw_tn = tm.group(2)
                    if _interp_gn_str(raw_tn, iter_strs) == want_tn:
                        matched_target = True
                        tb_open = tm.end() - 1
                        tb_close = find_closing_delim(fbody, tb_open, "{", "}")
                        tbody = fbody[tb_open + 1 : tb_close]
                        t_strs, t_lists = _collect_scope(
                            _mask_gn_blocks(tbody),
                            iter_strs,
                            iter_lists,
                            in_target=True,
                        )
                        if "$" in raw_tn:
                            gn_str_vars.update(t_strs)
                        else:
                            gn_str_vars.update(
                                {k: v for k, v in t_strs.items() if k != lvar}
                            )
                            foreach_vars[lvar] = domain_vals
                        gn_list_vars.update(t_lists)
                        foreach_vars.update(
                            _collect_foreach_headers(tbody, t_lists, t_strs)
                        )

        t_cursor = 0
        for tm in gn_target_re.finditer(masked_fe_only):
            if tm.start() < t_cursor or tm.group(1) in not_targets:
                continue
            tb_open = tm.end() - 1
            tb_close = find_closing_delim(clean_gn, tb_open, "{", "}")
            t_cursor = tb_close + 1
            pre_strs, pre_lists = _collect_scope(
                top_masked[: tm.start()], imp_strs, imp_lists
            )
            resolved_tname = _interp_gn_str(tm.group(2), pre_strs)
            if want_tn and resolved_tname != want_tn:
                continue
            matched_target = True
            tbody = clean_gn[tb_open + 1 : tb_close]
            t_strs, t_lists = _collect_scope(
                _mask_gn_blocks(tbody), pre_strs, pre_lists, in_target=True
            )
            gn_str_vars.update(t_strs)
            gn_list_vars.update(t_lists)
            foreach_vars.update(
                _collect_foreach_headers(tbody, t_lists, t_strs)
            )
        if matched_target:
            break

    if not matched_target:
        foreach_vars.update(
            _collect_foreach_headers(masked_no_fe, gn_list_vars, gn_str_vars)
        )

    var_token_re = re.compile(r"\$\{([A-Za-z_]\w*)\}|\$([A-Za-z_]\w*)")
    expanded = []
    did_expand = False
    for raw in gn_items:
        cur_list = [re.sub(r"\([^()]*\)$", "", raw).strip()]
        for _ in range(4):
            next_list = []
            changed = False
            for s in cur_list:
                vm = var_token_re.search(s)
                if not vm:
                    next_list.append(s)
                    continue
                vname = vm.group(1) or vm.group(2)
                tok_re = re.compile(
                    rf"\$\{{{re.escape(vname)}\}}|\${re.escape(vname)}(?![A-Za-z0-9_])"
                )
                if vname in gn_str_vars and vname not in foreach_vars:
                    val = gn_str_vars[vname]
                    next_list.append(tok_re.sub(lambda _m, v=val: v, s))
                    changed = True
                    did_expand = True
                else:
                    vals = foreach_vars.get(vname) or gn_list_vars.get(vname)
                    if vals:
                        for v in vals:
                            next_list.append(tok_re.sub(lambda _m, v=v: v, s))
                        changed = True
                        did_expand = True
                    elif vname in gn_str_vars:
                        val = gn_str_vars[vname]
                        next_list.append(tok_re.sub(lambda _m, v=val: v, s))
                        changed = True
                        did_expand = True
                    else:
                        return gn_items, False
            cur_list = next_list
            if not changed:
                break
        if any("$" in s for s in cur_list):
            return gn_items, False
        expanded.extend(cur_list)
    return expanded, did_expand


_SHAC_BAZEL_LINT_ALLOWLIST_RE = re.compile(
    r"^(?:(?P<repo_prefix>vendor/[^/]+)/)?build/bazel/shac/allowlists/[^/]+\.json$"
)


def is_allowed_shac_bazel_lint_allowlist_removal(
    workdir: str,
    change_base: str,
    path: str,
    changed_files: list[str] | set[str] | None = None,
    target_dirs: list[str] | set[str] | None = None,
) -> bool:
    """True if `path` is a shac bazel_lint allowlist JSON removing only stale in-scope entries."""
    norm = path.strip("/")
    m_allow = _SHAC_BAZEL_LINT_ALLOWLIST_RE.fullmatch(norm)
    if not m_allow:
        return False
    allow_prefix = m_allow.group("repo_prefix") or ""
    cur_text = _read_worktree_text(workdir, norm)
    if cur_text is None or not change_base:
        return False
    git_root, repo_prefix = resolve_git_context(
        workdir, target_dirs=target_dirs
    )
    if allow_prefix and not repo_prefix:
        cand_root = os.path.join(os.path.abspath(workdir), allow_prefix)
        if os.path.exists(os.path.join(cand_root, ".git")) or os.path.isdir(
            os.path.join(cand_root, ".jj")
        ):
            git_root = cand_root
            repo_prefix = allow_prefix
    repo_norm = to_repo_path(norm, repo_prefix)
    if not repo_norm:
        return False
    base_text = _git_out(git_root, ["show", f"{change_base}:{repo_norm}"])
    if not base_text:
        return False
    try:
        base_data = json.loads(base_text)
        cur_data = json.loads(cur_text)
    except ValueError:
        return False
    if not isinstance(base_data, dict) or not isinstance(cur_data, dict):
        return False
    if set(base_data.keys()) != set(cur_data.keys()):
        return False
    if any(base_data[k] != cur_data[k] for k in base_data if k != "entries"):
        return False
    base_entries = base_data.get("entries")
    cur_entries = cur_data.get("entries")
    if not isinstance(base_entries, list) or not isinstance(cur_entries, list):
        return False
    if not all(isinstance(e, dict) for e in base_entries + cur_entries):
        return False
    if base_entries == cur_entries:
        return False

    changed_set = {f.strip("/") for f in (changed_files or []) if f.strip("/")}
    in_scope_pkgs = {
        td.strip("/") for td in (target_dirs or []) if td.strip("/")
    }
    for f in changed_set:
        bname = os.path.basename(f)
        if bname in ("BUILD.bazel", "BUILD.gn", "BUILD") or f.endswith(
            (".bzl", ".gni")
        ):
            in_scope_pkgs.add(os.path.dirname(f).strip("/"))

    def _entry_is_in_scope(entry: dict) -> bool:
        ep = entry.get("path")
        if not isinstance(ep, str) or not ep.strip("/"):
            return False
        ep_ws = to_workspace_path(ep.strip("/"), allow_prefix)
        if ep_ws in changed_set:
            return True
        return os.path.dirname(ep_ws).strip("/") in in_scope_pkgs

    def _entry_shrunk_in_place(old_e: dict, new_e: dict) -> tuple[bool, bool]:
        if old_e == new_e:
            return True, False
        if set(old_e.keys()) != set(new_e.keys()) or "targets" not in old_e:
            return False, False
        if any(old_e[k] != new_e[k] for k in old_e if k != "targets"):
            return False, False
        old_t = old_e.get("targets")
        new_t = new_e.get("targets")
        if not (
            isinstance(old_t, list)
            and isinstance(new_t, list)
            and all(isinstance(x, str) for x in old_t + new_t)
        ):
            return False, False
        if not new_t or len(new_t) >= len(old_t):
            return False, False
        it = iter(old_t)
        if not all(any(t == x for x in it) for t in new_t):
            return False, False
        return _entry_is_in_scope(old_e), True

    # Match cur_entries monotonically against base_entries so only strict removals
    # of whole entries or target names belonging to in-scope packages are allowed.
    bi = 0
    n_base = len(base_entries)
    saw_removal = False
    for cur_e in cur_entries:
        matched = False
        while bi < n_base:
            base_e = base_entries[bi]
            bi += 1
            ok, shrunk = _entry_shrunk_in_place(base_e, cur_e)
            if ok:
                if shrunk:
                    saw_removal = True
                matched = True
                break
            if not _entry_is_in_scope(base_e):
                return False
            saw_removal = True
        if not matched:
            return False
    while bi < n_base:
        if not _entry_is_in_scope(base_entries[bi]):
            return False
        saw_removal = True
        bi += 1
    return saw_removal


def has_bazel2gn_skip_comment(src_lines, call_lineno):
    """Returns True if the rule call at 1-based `call_lineno` is preceded by `# @bazel2gn:skip`."""
    idx = call_lineno - 2
    while idx >= 0:
        stripped_line = src_lines[idx].strip()
        if not stripped_line.startswith("#"):
            break
        if re.search(r"^#\s*@bazel2gn:skip\b", stripped_line):
            return True
        idx -= 1
    return False


def _extract_ast_strings(node, var_table=None, depth=0):
    if node is None or depth > 5:
        return []
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return [node.value]
    if var_table and isinstance(node, ast.Name) and node.id in var_table:
        return _extract_ast_strings(var_table[node.id], var_table, depth + 1)
    if isinstance(node, (ast.List, ast.Tuple, ast.Set)):
        out = []
        for elt in node.elts:
            out.extend(_extract_ast_strings(elt, var_table, depth + 1))
        return out
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        return _extract_ast_strings(
            node.left, var_table, depth + 1
        ) + _extract_ast_strings(node.right, var_table, depth + 1)
    if isinstance(node, ast.Call):
        out = []
        for arg in node.args:
            if isinstance(arg, ast.Dict):
                for v in arg.values:
                    out.extend(_extract_ast_strings(v, var_table, depth + 1))
            else:
                out.extend(_extract_ast_strings(arg, var_table, depth + 1))
        for kw in node.keywords:
            out.extend(_extract_ast_strings(kw.value, var_table, depth + 1))
        return out
    return []


def extract_bazel_targets(bazel_text, filename="<BUILD.bazel>"):
    """Extracts Bazel rule targets from `bazel_text`.

    Returns a list of dicts with keys:
      `rule`, `type`, `name`, `line`, `end_line`, `testonly`, `actual`,
      `visibility`, `deps`, `srcs`, `attrs`, `keywords`, `has_bazel2gn_skip`.
    """
    if not bazel_text:
        return []
    src_lines = bazel_text.splitlines()
    try:
        tree = ast.parse(bazel_text, filename=filename)
    except SyntaxError:
        return []

    var_table = {}
    for stmt in tree.body:
        if isinstance(stmt, ast.Assign):
            for tgt in stmt.targets:
                if isinstance(tgt, ast.Name):
                    var_table[tgt.id] = stmt.value

    targets = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        if isinstance(node.func, ast.Name):
            rule = node.func.id
        elif isinstance(node.func, ast.Attribute):
            rule = node.func.attr
        else:
            continue

        tname = None
        actual = None
        is_testonly = False
        kw_map = {}
        for kw in node.keywords:
            if not kw.arg:
                continue
            kw_map[kw.arg] = kw.value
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
            elif kw.arg == "testonly":
                if (
                    isinstance(kw.value, ast.Constant)
                    and kw.value.value is True
                ):
                    is_testonly = True
                elif isinstance(kw.value, ast.Name) and kw.value.id in (
                    "True",
                    "true",
                ):
                    is_testonly = True

        if not tname:
            continue

        vis = _extract_ast_strings(kw_map.get("visibility"), var_table)
        deps = _extract_ast_strings(kw_map.get("deps"), var_table)
        srcs = _extract_ast_strings(kw_map.get("srcs"), var_table)
        lineno = getattr(node, "lineno", 1)
        end_lineno = getattr(node, "end_lineno", lineno)
        targets.append(
            {
                "rule": rule,
                "type": rule,
                "name": tname,
                "line": lineno,
                "end_line": end_lineno,
                "testonly": is_testonly,
                "actual": actual,
                "visibility": vis,
                "deps": deps,
                "srcs": srcs,
                "attrs": set(kw_map.keys()),
                "keywords": kw_map,
                "has_bazel2gn_skip": has_bazel2gn_skip_comment(
                    src_lines, lineno
                ),
            }
        )

    targets.sort(key=lambda t: (t["line"], t["name"]))
    return targets


# Mirrors planter's substrate.Finding JSON fields (waiver: see visibility_audit.sh).
FINDING_FIELDS = (
    "source",
    "category",
    "severity",
    "file",
    "line",
    "message",
    "remediation",
    "waiver",
)


def new_finding(**kw):
    """Creates a finding dict with default empty fields."""
    f = {k: "" for k in FINDING_FIELDS}
    f["line"] = 0
    f.update(kw)
    return f


def is_blocking_finding(finding):
    """Returns True if `finding` has ERROR or WARNING severity."""
    return normalize_severity(finding.get("severity", "")) in (
        "ERROR",
        "WARNING",
    )


def _reject_constant(name):
    raise ValueError(f"invalid JSON constant {name}")


def _go_field(obj, name):
    value = None
    for k, v in obj.items():
        if (k == name or k.lower() == name) and v is not None:
            value = v
    return value


def load_check_manifest(path):
    """Parses `checks/manifest.json` using Go-compatible case-insensitive field matching."""
    try:
        with open(path, encoding="utf-8") as f:
            text = f.read()
    except OSError:
        return None
    try:
        doc = json.loads(text, parse_constant=_reject_constant)
    except ValueError as e:
        raise ValueError(f"invalid JSON: {e}") from e
    if doc is None:
        return []
    if not isinstance(doc, dict):
        raise ValueError("the manifest is not a JSON object")
    version = _go_field(doc, "version")
    if version is not None and (
        isinstance(version, bool) or not isinstance(version, int)
    ):
        raise ValueError('"version" is not an integer')
    checks = _go_field(doc, "checks")
    if checks is None:
        return []
    if not isinstance(checks, list):
        raise ValueError('"checks" is not a list')
    specs = []
    for n, c in enumerate(checks):
        c = {} if c is None else c
        if not isinstance(c, dict):
            raise ValueError(f"checks[{n}] is not an object")
        spec = {
            "name": "",
            "description": "",
            "script_file": "",
            "args": [],
            "enabled": False,
        }
        for field in ("name", "description", "script_file"):
            v = _go_field(c, field)
            if v is not None:
                if not isinstance(v, str):
                    raise ValueError(f"checks[{n}].{field} is not a string")
                spec[field] = v
        v = _go_field(c, "args")
        if v is not None:
            if not isinstance(v, list) or not all(
                a is None or isinstance(a, str) for a in v
            ):
                raise ValueError(f"checks[{n}].args is not a list of strings")
            spec["args"] = ["" if a is None else a for a in v]
        v = _go_field(c, "enabled")
        if v is not None:
            if not isinstance(v, bool):
                raise ValueError(f"checks[{n}].enabled is not a boolean")
            spec["enabled"] = v
        specs.append(spec)
    return specs


def _decode_findings(value):
    ok = True
    out = []
    for el in value:
        f = new_finding()
        if isinstance(el, dict):
            for k, v in el.items():
                name = k if k in f else k.lower() if k.lower() in f else None
                if name is None or v is None:
                    continue
                if name == "line":
                    if (
                        isinstance(v, int)
                        and not isinstance(v, bool)
                        and -(1 << 63) <= v < (1 << 63)
                    ):
                        f["line"] = v
                    else:
                        ok = False
                elif isinstance(v, str):
                    f[name] = v
                else:
                    ok = False
        elif el is not None:
            ok = False
        out.append(f)
    return out, ok


def parse_check_findings(raw):
    """Parses JSON findings output from a check script, recovering trailing JSON arrays if needed."""
    if not raw:
        return [], False
    partial = []
    try:
        whole = json.loads(raw, parse_constant=_reject_constant)
    except ValueError:
        whole = ValueError
    if whole is None:
        return [], True
    if isinstance(whole, list):
        findings, ok = _decode_findings(whole)
        if ok:
            return findings, True
        partial = findings
    decoder = json.JSONDecoder(parse_constant=_reject_constant)
    candidates = []
    start = raw.find("[")
    while start != -1:
        try:
            value, end = decoder.raw_decode(raw, start)
            candidates.append((end, start, value))
        except ValueError:
            pass
        start = raw.find("[", start + 1)
    candidates.sort(key=lambda c: (-c[0], c[1]))
    for _, _, value in candidates:
        findings, ok = _decode_findings(value)
        if ok:
            return findings, True
        partial = findings
    return partial, False


SIGNAL_NAMES = {
    signal.SIGHUP: "hangup",
    signal.SIGINT: "interrupt",
    signal.SIGQUIT: "quit",
    signal.SIGABRT: "aborted",
    signal.SIGBUS: "bus error",
    signal.SIGFPE: "floating point exception",
    signal.SIGKILL: "killed",
    signal.SIGSEGV: "segmentation fault",
    signal.SIGPIPE: "broken pipe",
    signal.SIGTERM: "terminated",
}


def fmt_secs(secs):
    """Formats seconds as e.g. '1.2s' or '2m05s'."""
    return (
        f"{secs:.1f}s"
        if secs < 60
        else f"{int(secs // 60)}m{int(secs % 60):02d}s"
    )


def _stop_proc_tree(proc):
    if proc.poll() is not None:
        return
    children = {}
    for entry in os.listdir("/proc") if os.path.isdir("/proc") else []:
        if entry.isdigit():
            try:
                with open(f"/proc/{entry}/stat") as f:
                    stat = f.read()
                ppid = int(stat[stat.rindex(")") + 2 :].split()[1])
                children.setdefault(ppid, []).append(int(entry))
            except (OSError, ValueError, IndexError):
                pass
    pids, todo = [proc.pid], [proc.pid]
    while todo:
        for child in children.get(todo.pop(), []):
            pids.append(child)
            todo.append(child)
    for sig, wait_s in ((signal.SIGTERM, 10), (signal.SIGKILL, None)):
        for pid in pids:
            try:
                os.kill(pid, sig)
            except OSError:
                pass
        if wait_s:
            try:
                proc.wait(timeout=wait_s)
                return
            except subprocess.TimeoutExpired:
                pass
    proc.wait()


def execute_subprocess(cmd, cwd, env, label="", heartbeat_secs=60, log_fn=None):
    """Runs `cmd` with periodic heartbeat logs and full process-tree cleanup on interrupt."""
    try:
        proc = subprocess.Popen(
            cmd,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
    except OSError as e:
        return "", "", str(e)
    started = time.monotonic()
    try:
        while True:
            try:
                out, err = proc.communicate(timeout=heartbeat_secs)
                break
            except subprocess.TimeoutExpired:
                if log_fn:
                    log_fn(
                        f"{label} still running ({fmt_secs(time.monotonic() - started)})"
                    )
    except BaseException:
        _stop_proc_tree(proc)
        raise
    rc = proc.returncode
    err_text = (
        None
        if rc == 0
        else (
            f"exit status {rc}"
            if rc > 0
            else f"signal: {SIGNAL_NAMES.get(-rc, str(-rc))}"
        )
    )
    return (
        out.decode("utf-8", "replace"),
        err.decode("utf-8", "replace"),
        err_text,
    )


def extract_gn_decomposed_attr_items(base_gn, tname, gn_attr):
    """Extracts string literals assigned to `gn_attr` on `tname` in `base_gn`.

    Expands same-file GN `template(...)` wrappers invoked by `tname` and file or
    target/template GN list variables. Returns `(resolved_ok, items)`.
    """
    clean_base = blank_comments(base_gn)
    tmpl_bodies = {}
    masked_chars = list(clean_base)
    for tm in re.finditer(r'\btemplate\(\s*"([^"$]+)"\s*\)\s*\{', clean_base):
        open_idx = tm.end() - 1
        close_idx = find_closing_delim(clean_base, open_idx, "{", "}")
        if close_idx and close_idx > open_idx:
            tmpl_bodies[tm.group(1)] = clean_base[open_idx + 1 : close_idx]
            for k in range(tm.start(), min(close_idx + 1, len(masked_chars))):
                if masked_chars[k] != "\n":
                    masked_chars[k] = " "
    for cm in re.finditer(
        r'\b([A-Za-z_]\w*)\(\s*"[^"$]*"\s*\)\s*\{', clean_base
    ):
        if cm.group(1) in GN_NON_TARGET_KEYWORDS:
            continue
        open_idx = cm.end() - 1
        close_idx = find_closing_delim(clean_base, open_idx, "{", "}")
        if close_idx and close_idx > open_idx:
            for k in range(cm.start(), min(close_idx + 1, len(masked_chars))):
                if masked_chars[k] != "\n":
                    masked_chars[k] = " "

    def _parse_gn_list_rhs(src, pos, known_vars, allow_invoker=False):
        vals = []
        n = len(src)
        saw_term = False
        while True:
            while pos < n and src[pos].isspace():
                pos += 1
            if pos >= n:
                return (vals, True) if saw_term else ([], False)
            if src[pos] == "[":
                end_b = find_closing_delim(src, pos, "[", "]")
                if end_b <= pos or end_b >= n or src[end_b] != "]":
                    return [], False
                inner = src[pos + 1 : end_b]
                if re.sub(r'"(?:[^"\\]|\\.)*"|[\s,]', "", inner):
                    return [], False
                vals.extend(re.findall(r'"((?:[^"\\]|\\.)*)"', inner))
                pos = end_b + 1
                saw_term = True
            else:
                idm = re.match(r"([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)?)", src[pos:])
                if not idm:
                    return [], False
                ident = idm.group(1)
                pos += idm.end()
                if pos < n and src[pos] == "(":
                    return [], False
                if allow_invoker and ident == f"invoker.{gn_attr}":
                    saw_term = True
                elif known_vars.get(ident) is not None:
                    vals.extend(known_vars[ident])
                    saw_term = True
                else:
                    return [], False
            ws = pos
            while ws < n and src[ws].isspace():
                ws += 1
            if (
                ws < n
                and src[ws] == "+"
                and (ws + 1 >= n or src[ws + 1] != "=")
            ):
                pos = ws + 1
                continue
            break
        return vals, saw_term

    def _apply_gn_var_assign(var_map, vname, op, p_vals, ok, in_branch):
        if not ok:
            var_map[vname] = None
        elif op == "=":
            if not in_branch:
                var_map[vname] = list(p_vals)
            elif vname not in var_map:
                var_map[vname] = list(p_vals)
            elif var_map[vname] is not None:
                var_map[vname].extend(p_vals)
        elif op == "+=":
            if var_map.get(vname) is not None:
                var_map[vname].extend(p_vals)
            else:
                var_map[vname] = None

    def _blank_gn_strings(src):
        return re.sub(
            r'"(?:\\.|[^"\\])*"', lambda m: " " * len(m.group(0)), src
        )

    masked_top = "".join(masked_chars)
    masked_top_nostr = _blank_gn_strings(masked_top)
    gn_list_vars = {}
    for vm in re.finditer(r"(?m)^[ \t]*([A-Za-z_]\w*)\s*(\+?=)\s*", masked_top):
        vname, op = vm.group(1), vm.group(2)
        in_branch = masked_top_nostr.count(
            "{", 0, vm.start()
        ) > masked_top_nostr.count("}", 0, vm.start())
        p_vals, ok = _parse_gn_list_rhs(masked_top, vm.end(), gn_list_vars)
        _apply_gn_var_assign(gn_list_vars, vname, op, p_vals, ok, in_branch)

    if re.search(r"\bforward_variables_from\s*\(", masked_top_nostr):
        return False, []

    known_builtin_tmpls = {
        "rustc_library",
        "rustc_binary",
        "rustc_proc_macro",
        "rustc_test",
        "ffx_plugin",
        "ffx_tool",
        "idk_ffx_tool",
        "rustc_binary_host_tool",
        "idk_rustc_binary_host_tool",
        "sdk_rustc_binary_host_tool",
        "fuchsia_unittest_package",
        "fuchsia_unittest_component",
        "fuchsia_test_package",
        "fuchsia_test_component",
        "group",
        "host_test_data",
        "install_host_tools",
        "install_python_tool",
    }
    gn_ctrl_calls = {
        "if",
        "foreach",
        "template",
        "declare_args",
        "set_defaults",
        "set_default_toolchain",
        "toolchain",
        "config",
        "pool",
    }
    items = []
    found_owner = False
    for gt in extract_gn_targets(base_gn):
        if gt["name"] != tname:
            continue
        found_owner = True
        tmpl_nm = gt.get("tmpl", "")
        if not tmpl_nm:
            return False, []
        tmpl_chain = []
        queue = [tmpl_nm]
        seen_tmpls = set()
        while queue:
            cur_t = queue.pop(0)
            if cur_t in seen_tmpls:
                continue
            seen_tmpls.add(cur_t)
            if cur_t in tmpl_bodies:
                t_body = tmpl_bodies[cur_t]
                tmpl_chain.append(t_body)
                t_nostr = _blank_gn_strings(t_body)
                for cm in re.finditer(r"\b([A-Za-z_]\w*)\s*\(", t_nostr):
                    callee = cm.group(1)
                    p_idx = cm.end()
                    depth = 1
                    while p_idx < len(t_nostr) and depth > 0:
                        if t_nostr[p_idx] == "(":
                            depth += 1
                        elif t_nostr[p_idx] == ")":
                            depth -= 1
                        p_idx += 1
                    while p_idx < len(t_nostr) and t_nostr[p_idx].isspace():
                        p_idx += 1
                    if (
                        depth != 0
                        or p_idx >= len(t_nostr)
                        or t_nostr[p_idx] != "{"
                    ):
                        continue
                    if callee in gn_ctrl_calls:
                        continue
                    if callee in tmpl_bodies:
                        queue.append(callee)
                    elif callee not in known_builtin_tmpls:
                        return False, []
            elif cur_t not in known_builtin_tmpls:
                return False, []
        for is_tmpl, body in [(True, tb) for tb in tmpl_chain] + [
            (False, gt["clean_body"])
        ]:
            if not body:
                continue
            body_nostr = _blank_gn_strings(body)
            for fm in re.finditer(
                r"\bforward_variables_from\s*\(\s*(?:(invoker)\s*,)?",
                body_nostr,
            ):
                if not is_tmpl or fm.group(1) != "invoker":
                    return False, []
            local_vars = {
                k: (list(v) if v is not None else None)
                for k, v in gn_list_vars.items()
            }
            for vm in re.finditer(r"(?m)^\s*([A-Za-z_]\w*)\s*(\+?=)\s*", body):
                vname, op = vm.group(1), vm.group(2)
                if vname != gn_attr:
                    in_branch = body_nostr.count(
                        "{", 0, vm.start()
                    ) > body_nostr.count("}", 0, vm.start())
                    p_vals, ok = _parse_gn_list_rhs(
                        body, vm.end(), local_vars, allow_invoker=is_tmpl
                    )
                    _apply_gn_var_assign(
                        local_vars, vname, op, p_vals, ok, in_branch
                    )
                    continue
                p_vals, ok = _parse_gn_list_rhs(
                    body, vm.end(), local_vars, allow_invoker=is_tmpl
                )
                if not ok:
                    return False, []
                items.extend(p_vals)
    if not found_owner:
        return False, []
    return True, items


_RUST_CHAR_RE = re.compile(
    r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\n])'"
)


def _skip_rust_string_or_char(text, i):
    """Returns end index after a Rust string/char literal starting at `i`, else `i`."""
    n = len(text)
    at_boundary = i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")
    if at_boundary:
        raw_m = re.match(r'(?:b|c)?r(#*)"', text[i:])
        if raw_m:
            close_seq = '"' + raw_m.group(1)
            j = text.find(close_seq, i + raw_m.end())
            return n if j < 0 else j + len(close_seq)
        if text.startswith("b'", i):
            ch_m = _RUST_CHAR_RE.match(text, i + 1)
            if ch_m:
                return ch_m.end()
    if text[i] == '"' or (at_boundary and text.startswith(('b"', 'c"'), i)):
        k = i + (2 if text[i] != '"' else 1)
        while k < n:
            if text[k] == "\\":
                k += 2
                continue
            if text[k] == '"':
                return k + 1
            k += 1
        return n
    if text[i] == "'":
        ch_m = _RUST_CHAR_RE.match(text, i)
        if ch_m:
            return ch_m.end()
    return i


def _blank_preserving_newlines(chunk):
    return "".join("\n" if ch == "\n" else " " for ch in chunk)


def strip_rust_comments(text, blank_strings=False):
    """Replaces Rust comments (and optionally string/char literals) with same-length spaces."""
    if not text:
        return ""
    out, i, n = [], 0, len(text)
    while i < n:
        if text.startswith("//", i):
            j = text.find("\n", i + 2)
            end = n if j < 0 else j
            out.append(" " * (end - i))
            i = end
            continue
        if text.startswith("/*", i):
            depth, k = 1, i + 2
            while k < n and depth > 0:
                if text.startswith("/*", k):
                    depth, k = depth + 1, k + 2
                elif text.startswith("*/", k):
                    depth, k = depth - 1, k + 2
                else:
                    k += 1
            out.append(_blank_preserving_newlines(text[i:k]))
            i = k
            continue
        end_lit = _skip_rust_string_or_char(text, i)
        if end_lit > i:
            out.append(
                _blank_preserving_newlines(text[i:end_lit])
                if blank_strings
                else text[i:end_lit]
            )
            i = end_lit
            continue
        out.append(text[i])
        i += 1
    return "".join(out)


def _is_rust_cfg_test_only_attr(attr_inner):
    s = attr_inner.strip()
    if (
        s == "test"
        or re.match(
            r"^(?:::\s*)?[A-Za-z_]\w*(?:\s*::\s*[A-Za-z_]\w*)*\s*::\s*test(?:\s*\(.*\))?$",
            s,
            re.S,
        )
        or re.match(r"^(?:[\w:]+\s*::\s*)?test_case\s*\(.*\)$", s, re.S)
    ):
        return True
    m = re.match(r"^cfg\s*\((.*)\)\s*$", s, re.S)
    if not m:
        return False
    cfg_body = m.group(1).strip()
    if cfg_body == "test":
        return True
    m_all = re.match(r"^all\s*\((.*)\)\s*$", cfg_body, re.S)
    if not m_all:
        return False
    inner = m_all.group(1)
    depth, start = 0, 0
    k, n = 0, len(inner)
    terms = []
    while k < n:
        end_lit = _skip_rust_string_or_char(inner, k)
        if end_lit > k:
            k = end_lit
            continue
        if inner[k] == "(":
            depth += 1
        elif inner[k] == ")" and depth > 0:
            depth -= 1
        elif inner[k] == "," and depth == 0:
            terms.append(inner[start:k].strip())
            start = k + 1
        k += 1
    terms.append(inner[start:].strip())
    return "test" in terms


def _find_rust_bracket_close(code, open_idx, open_ch, close_ch):
    n = len(code)
    depth = 1
    k = open_idx + 1
    while k < n and depth > 0:
        end_lit = _skip_rust_string_or_char(code, k)
        if end_lit > k:
            k = end_lit
            continue
        if code[k] == open_ch:
            depth += 1
        elif code[k] == close_ch:
            depth -= 1
            if depth == 0:
                return k
        k += 1
    return n - 1


def strip_rust_cfg_test(text):
    """Strips Rust comments and `#[cfg(test)]` / `#[test]` items, preserving string literals."""
    code = strip_rust_comments(text, blank_strings=False)
    if not code:
        return ""
    chars = list(code)
    i, n = 0, len(code)
    top_brace_depth = 0
    while i < n:
        end_lit = _skip_rust_string_or_char(code, i)
        if end_lit > i:
            i = end_lit
            continue
        if code[i] == "{":
            top_brace_depth += 1
            i += 1
            continue
        if code[i] == "}":
            if top_brace_depth > 0:
                top_brace_depth -= 1
            i += 1
            continue
        if code[i] == "#":
            k = i + 1
            while k < n and code[k].isspace():
                k += 1
            is_inner = False
            if k < n and code[k] == "!":
                is_inner = True
                k += 1
                while k < n and code[k].isspace():
                    k += 1
            if k < n and code[k] == "[":
                b_close = _find_rust_bracket_close(code, k, "[", "]")
                attr_inner = code[k + 1 : b_close]
                if _is_rust_cfg_test_only_attr(attr_inner):
                    if is_inner and top_brace_depth == 0:
                        return _blank_preserving_newlines(code)
                    if not is_inner:
                        j = b_close + 1
                        while j < n:
                            while j < n and code[j].isspace():
                                j += 1
                            if j < n and code[j] == "#":
                                a_pos = j + 1
                                while a_pos < n and code[a_pos].isspace():
                                    a_pos += 1
                                if a_pos < n and code[a_pos] == "[":
                                    j = (
                                        _find_rust_bracket_close(
                                            code, a_pos, "[", "]"
                                        )
                                        + 1
                                    )
                                    continue
                            break
                        rem = code[j:]
                        semi_only = False
                        m_kw = re.match(
                            r"(?:pub(?:\s*\([^)]*\))?\s+)*(?:default\s+)?([A-Za-z_]\w*)\b",
                            rem,
                        )
                        if m_kw:
                            kw = m_kw.group(1)
                            if kw in ("use", "type", "static", "let"):
                                semi_only = True
                            elif kw == "const" and not re.match(
                                r"(?:pub(?:\s*\([^)]*\))?\s+)*const\s+(?:unsafe\s+|async\s+|extern(?:\s+\"[^\"]*\")?\s+)*fn\b",
                                rem,
                            ):
                                semi_only = True
                        end_item = n
                        paren_d = bracket_d = brace_d = 0
                        p = j
                        while p < n:
                            p_lit = _skip_rust_string_or_char(code, p)
                            if p_lit > p:
                                p = p_lit
                                continue
                            ch = code[p]
                            if ch == "(":
                                paren_d += 1
                            elif ch == ")" and paren_d > 0:
                                paren_d -= 1
                            elif ch == "[":
                                bracket_d += 1
                            elif ch == "]" and bracket_d > 0:
                                bracket_d -= 1
                            elif ch == "{":
                                if (
                                    not semi_only
                                    and paren_d == 0
                                    and bracket_d == 0
                                ):
                                    end_item = (
                                        _find_rust_bracket_close(
                                            code, p, "{", "}"
                                        )
                                        + 1
                                    )
                                    break
                                brace_d += 1
                            elif ch == "}" and brace_d > 0:
                                brace_d -= 1
                            elif (
                                ch == ";"
                                and paren_d == 0
                                and bracket_d == 0
                                and brace_d == 0
                            ):
                                end_item = p + 1
                                break
                            p += 1
                        for idx in range(i, min(end_item, n)):
                            if chars[idx] != "\n":
                                chars[idx] = " "
                        i = end_item
                        continue
                i = b_close + 1
                continue
        i += 1
    return "".join(chars)


def extract_rust_submodules(text, include_cfg_test=True):
    """Returns `(mod_name, explicit_paths)` for external `mod <name>;` items in `text`."""
    code = (
        strip_rust_comments(text, blank_strings=False)
        if include_cfg_test
        else strip_rust_cfg_test(text)
    )
    if not code:
        return []
    code_nostr = strip_rust_comments(code, blank_strings=True)
    out = []
    for mm in re.finditer(
        r"(?:pub(?:\s*\([^)]*\))?\s+)?\bmod\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\s*;",
        code_nostr,
    ):
        mod_name = mm.group(1)
        pos = mm.start()
        attr_start = pos
        while True:
            k = attr_start - 1
            while k >= 0 and code_nostr[k].isspace():
                k -= 1
            if k < 0 or code_nostr[k] != "]":
                break
            depth = 1
            k -= 1
            while k >= 0 and depth > 0:
                if code_nostr[k] == "]":
                    depth += 1
                elif code_nostr[k] == "[":
                    depth -= 1
                k -= 1
            if depth != 0:
                break
            while k >= 0 and code_nostr[k].isspace():
                k -= 1
            if k < 0 or code_nostr[k] != "#":
                break
            attr_start = k
        attr_blob = code[attr_start:pos]
        explicit_paths = []
        for pm in re.finditer(
            r'(?<![\w.])path\s*=\s*(?:r(#*)"(.*?)"\1|"((?:\\.|[^"\\])*)")',
            attr_blob,
            re.S,
        ):
            val = pm.group(2) if pm.group(2) is not None else pm.group(3)
            if val:
                explicit_paths.append(val)
        out.append((mod_name, explicit_paths))
    return out


def rust_target_non_test_sources_embed(
    workdir, pkg_rel, tname, bz_text, base_name
):
    """True when non-`#[cfg(test)]` Rust sources of `tname` embed `base_name` via `include*!`."""
    if not workdir or not base_name or not bz_text:
        return False
    clean_pkg = (pkg_rel or "").strip("/")
    var_table = {}
    try:
        tree = ast.parse(bz_text)
    except SyntaxError:
        return False
    for st in tree.body:
        if isinstance(st, ast.Assign):
            for tgt in st.targets:
                if isinstance(tgt, ast.Name):
                    var_table[tgt.id] = st.value
    crate_specs = []
    for bt in extract_bazel_targets(bz_text):
        if bt["name"] != tname:
            continue
        kws = bt.get("keywords", {})
        rule = bt.get("rule", "")
        exec_roots = [
            s
            for rk in ("crate_root", "main")
            for s in _extract_ast_strings(kws.get(rk), var_table)
            if s.endswith(".rs")
        ]
        exec_srcs = [
            s
            for s in _extract_ast_strings(kws.get("srcs"), var_table)
            if s.endswith(".rs")
        ]
        args_roots = [
            s
            for rk in ("args_crate_root", "args_source_root")
            for s in _extract_ast_strings(kws.get(rk), var_table)
            if s.endswith(".rs")
        ]
        args_srcs = [
            s
            for sk in ("args_srcs", "args_sources")
            for s in _extract_ast_strings(kws.get(sk), var_table)
            if s.endswith(".rs")
        ]
        if rule == "ffx_plugin":
            has_exec = bool(
                exec_roots
                or exec_srcs
                or (
                    "srcs" in kws
                    and not (
                        isinstance(kws["srcs"], ast.List)
                        and not kws["srcs"].elts
                    )
                )
            )
            if has_exec:
                crate_specs.append(
                    (
                        exec_roots,
                        exec_srcs,
                        ("lib.rs", "main.rs"),
                        ("src/lib.rs", "lib.rs"),
                    )
                )
            crate_specs.append(
                (
                    args_roots,
                    args_srcs,
                    ("args.rs",),
                    ("src/args.rs", "args.rs"),
                )
            )
        else:
            crate_specs.append(
                (
                    exec_roots,
                    exec_srcs,
                    ("lib.rs", "main.rs"),
                    ("src/lib.rs", "src/main.rs", "lib.rs", "main.rs"),
                )
            )
            if args_roots or args_srcs:
                crate_specs.append(
                    (
                        args_roots,
                        args_srcs,
                        ("args.rs",),
                        ("src/args.rs", "args.rs"),
                    )
                )

    def _to_repo_rel(raw):
        r = (raw or "").strip()
        if not r or "$" in r or r.startswith("@"):
            return ""
        if r.startswith("//"):
            p, sep, fpart = r[2:].partition(":")
            cand = (
                f"{p.strip('/')}/{fpart.lstrip('/')}" if sep else p.strip("/")
            )
        else:
            fpart = r.lstrip(":/")
            cand = f"{clean_pkg}/{fpart}".strip("/") if clean_pkg else fpart
        cand = os.path.normpath(cand).replace("\\", "/").strip("/")
        return "" if cand.startswith("..") else cand

    def _cands_for_mod(cur_rs, mod_name, explicit_paths, is_seed=False):
        bdir = os.path.dirname(cur_rs)
        st = os.path.splitext(os.path.basename(cur_rs))[0]
        sdirs = [bdir]
        if st not in ("lib", "main", "mod", "args") and not is_seed:
            sdirs.append(os.path.join(bdir, st))
        cands = []
        if explicit_paths:
            for ep in explicit_paths:
                for sd in dict.fromkeys([bdir, *sdirs]):
                    cands.append(
                        os.path.normpath(os.path.join(sd, ep)).replace(
                            "\\", "/"
                        )
                    )
        else:
            for sd in sdirs:
                cands.append(
                    os.path.normpath(
                        os.path.join(sd, f"{mod_name}.rs")
                    ).replace("\\", "/")
                )
                cands.append(
                    os.path.normpath(
                        os.path.join(sd, mod_name, "mod.rs")
                    ).replace("\\", "/")
                )
        return cands

    def _resolve_crate_seeds(c_roots, c_srcs, std_names, default_cands):
        c_seeds = []
        for raw in c_roots:
            rr = _to_repo_rel(raw)
            if rr and os.path.isfile(os.path.join(workdir, rr)):
                c_seeds.append(rr)
        if not c_seeds and c_srcs:
            norm_srcs = [
                rr
                for raw in c_srcs
                for rr in (_to_repo_rel(raw),)
                if rr and os.path.isfile(os.path.join(workdir, rr))
            ]
            std_roots = [
                rr for rr in norm_srcs if os.path.basename(rr) in std_names
            ]
            if std_roots:
                c_seeds = std_roots
            else:
                prod_mods, all_mods = set(), set()
                for s_rs in norm_srcs:
                    try:
                        with open(
                            os.path.join(workdir, s_rs),
                            encoding="utf-8",
                            errors="ignore",
                        ) as sf:
                            s_txt = sf.read()
                    except OSError:
                        continue
                    for m_nm, ex_p in extract_rust_submodules(
                        s_txt, include_cfg_test=True
                    ):
                        for c in _cands_for_mod(s_rs, m_nm, ex_p):
                            if os.path.isfile(os.path.join(workdir, c)):
                                all_mods.add(c)
                    for m_nm, ex_p in extract_rust_submodules(
                        s_txt, include_cfg_test=False
                    ):
                        for c in _cands_for_mod(s_rs, m_nm, ex_p):
                            if os.path.isfile(os.path.join(workdir, c)):
                                prod_mods.add(c)
                cfg_test_only_mods = all_mods - prod_mods
                c_seeds = [
                    rr for rr in norm_srcs if rr not in cfg_test_only_mods
                ]
        if not c_seeds:
            for cand_root in default_cands:
                rr = (
                    f"{clean_pkg}/{cand_root}".strip("/")
                    if clean_pkg
                    else cand_root
                )
                if os.path.isfile(os.path.join(workdir, rr)):
                    c_seeds.append(rr)
                    break
        return c_seeds

    seeds = []
    for spec in crate_specs:
        for rr in _resolve_crate_seeds(*spec):
            if rr not in seeds:
                seeds.append(rr)
    if not seeds:
        return False

    def _has_own_build(rel_dir):
        return (
            os.path.isfile(os.path.join(workdir, rel_dir, "BUILD.bazel"))
            or os.path.isfile(os.path.join(workdir, rel_dir, "BUILD.gn"))
            or os.path.isfile(os.path.join(workdir, rel_dir, "BUILD"))
        )

    def _same_pkg(rel_rs):
        cur = os.path.dirname(rel_rs).strip("/")
        while (
            cur
            and cur != clean_pkg
            and (not clean_pkg or cur.startswith(clean_pkg + "/"))
        ):
            if _has_own_build(cur):
                return False
            cur = os.path.dirname(cur).strip("/")
        return cur == clean_pkg

    inc_pat = re.compile(
        r"include(?:_(?:str|bytes))?!\s*\([^)]*" + re.escape(base_name), re.S
    )
    seen = set(seeds)
    queue = list(seeds)
    while queue:
        cur_rs = queue.pop(0)
        try:
            with open(
                os.path.join(workdir, cur_rs), encoding="utf-8", errors="ignore"
            ) as rf:
                rs_txt = rf.read()
        except OSError:
            continue
        prod_code = strip_rust_cfg_test(rs_txt)
        if inc_pat.search(prod_code) or (
            "concat!" in prod_code
            and re.search(r"include(?:_(?:str|bytes))?!", prod_code)
            and base_name in prod_code
        ):
            return True
        for mod_name, explicit_paths in extract_rust_submodules(
            rs_txt, include_cfg_test=False
        ):
            for cand in _cands_for_mod(
                cur_rs, mod_name, explicit_paths, is_seed=(cur_rs in seeds)
            ):
                if (
                    cand not in seen
                    and not cand.startswith("..")
                    and _same_pkg(cand)
                    and os.path.isfile(os.path.join(workdir, cand))
                ):
                    seen.add(cand)
                    queue.append(cand)
    return False


GENERIC_RUST_CALLABLE_SYMS = {
    "build",
    "create",
    "default",
    "from",
    "get",
    "init",
    "into",
    "load",
    "main",
    "new",
    "open",
    "parse",
    "read",
    "run",
    "set",
    "setup",
    "start",
    "test",
    "try_from",
    "try_into",
    "update",
    "write",
}

_RS_CONST_OR_STATIC_RE = re.compile(
    r"\b(?:const|static)\s+([A-Za-z_]\w*)\b([^;]*);"
)
_RS_FN_SIG_RE = re.compile(r"\bfn\s+([A-Za-z_]\w*)\b")
_RS_SELF_SKIP_WORDS = {
    "mut",
    "const",
    "dyn",
    "impl",
    "unsafe",
    "extern",
    "fn",
    "crate",
    "super",
    "self",
}


def extract_rust_impl_spans(clean):
    """Returns `(open_brace, close_brace, self_type_ident)` for `impl` blocks in comment-stripped Rust `clean`."""
    if not clean:
        return []
    n = len(clean)
    spans = []

    def _strip_leading_angles(s):
        idx = 0
        sn = len(s)
        while idx < sn and s[idx].isspace():
            idx += 1
        if idx >= sn or s[idx] != "<":
            return s[idx:]
        ad = pd = bd = 0
        k = idx
        while k < sn:
            lit = _skip_rust_string_or_char(s, k)
            if lit > k:
                k = lit
                continue
            if s.startswith(("->", "=>"), k):
                k += 2
                continue
            ch = s[k]
            if ch == "(":
                pd += 1
            elif ch == ")" and pd > 0:
                pd -= 1
            elif ch == "[":
                bd += 1
            elif ch == "]" and bd > 0:
                bd -= 1
            elif pd == 0 and bd == 0:
                if ch == "<":
                    ad += 1
                elif ch == ">" and ad > 0:
                    ad -= 1
                    if ad == 0:
                        return s[k + 1 :]
            k += 1
        return ""

    for im in re.finditer(r"\bimpl\b", clean):
        p = im.start()
        while True:
            while p > 0 and clean[p - 1].isspace():
                p -= 1
            m_prev = re.search(r"\b(?:unsafe|default)$", clean[:p])
            if m_prev:
                p = m_prev.start()
                continue
            break
        if p > 0 and clean[p - 1] not in ";{}]":
            continue
        angle_d = paren_d = bracket_d = 0
        open_b = -1
        k = im.end()
        while k < n:
            lit = _skip_rust_string_or_char(clean, k)
            if lit > k:
                k = lit
                continue
            if clean.startswith(("->", "=>"), k):
                k += 2
                continue
            ch = clean[k]
            if ch == "(":
                paren_d += 1
            elif ch == ")" and paren_d > 0:
                paren_d -= 1
            elif ch == "[":
                bracket_d += 1
            elif ch == "]" and bracket_d > 0:
                bracket_d -= 1
            elif paren_d == 0 and bracket_d == 0:
                if ch == "<":
                    angle_d += 1
                elif ch == ">" and angle_d > 0:
                    angle_d -= 1
                elif angle_d == 0:
                    if ch == ";":
                        break
                    if ch == "{":
                        open_b = k
                        break
            k += 1
        if open_b < 0:
            continue
        close_b = _find_rust_bracket_close(clean, open_b, "{", "}")
        hdr = _strip_leading_angles(clean[im.end() : open_b])
        if not hdr:
            continue
        ad = pd = bd = 0
        where_pos = None
        for_end = None
        hk, hn = 0, len(hdr)
        while hk < hn:
            lit = _skip_rust_string_or_char(hdr, hk)
            if lit > hk:
                hk = lit
                continue
            if hdr.startswith(("->", "=>"), hk):
                hk += 2
                continue
            ch = hdr[hk]
            if ch == "(":
                pd += 1
            elif ch == ")" and pd > 0:
                pd -= 1
            elif ch == "[":
                bd += 1
            elif ch == "]" and bd > 0:
                bd -= 1
            elif pd == 0 and bd == 0:
                if ch == "<":
                    ad += 1
                elif ch == ">" and ad > 0:
                    ad -= 1
                elif ad == 0 and (
                    hk == 0 or not (hdr[hk - 1].isalnum() or hdr[hk - 1] == "_")
                ):
                    if re.match(r"where\b", hdr[hk:]):
                        where_pos = hk
                        break
                    if re.match(r"for\b(?!\s*<)", hdr[hk:]):
                        for_end = hk + 3
            hk += 1
        if where_pos is not None:
            hdr = hdr[:where_pos]
            if for_end is not None and for_end > where_pos:
                for_end = None
        self_seg = hdr[for_end:] if for_end is not None else hdr
        stripped_chars = []
        ad = bd = 0
        in_arr_len = False
        sk, sn = 0, len(self_seg)
        while sk < sn:
            lit = _skip_rust_string_or_char(self_seg, sk)
            if lit > sk:
                sk = lit
                continue
            if self_seg.startswith(("->", "=>"), sk):
                sk += 2
                continue
            ch = self_seg[sk]
            if ad == 0 and ch == "[":
                bd += 1
                in_arr_len = False
            elif ad == 0 and ch == "]" and bd > 0:
                bd -= 1
                in_arr_len = False
            elif ad == 0 and bd > 0 and ch == ";":
                in_arr_len = True
            elif ch == "<":
                ad += 1
            elif ch == ">" and ad > 0:
                ad -= 1
            elif ad == 0 and not in_arr_len:
                stripped_chars.append(ch)
            sk += 1
        no_lt = re.sub(r"'[A-Za-z_]\w*", " ", "".join(stripped_chars))
        idents = [
            tok
            for tok in re.findall(r"[A-Za-z_]\w*", no_lt)
            if tok not in _RS_SELF_SKIP_WORDS
        ]
        if idents:
            spans.append((open_b, close_b, idents[-1]))
    return spans


def _rust_fn_body_span(clean, pos):
    paren_d = bracket_d = angle_d = 0
    i, n = pos, len(clean)
    while i < n:
        lit = _skip_rust_string_or_char(clean, i)
        if lit > i:
            i = lit
            continue
        if clean.startswith(("->", "=>"), i):
            i += 2
            continue
        ch = clean[i]
        if ch == "(":
            paren_d += 1
        elif ch == ")" and paren_d > 0:
            paren_d -= 1
        elif ch == "[":
            bracket_d += 1
        elif ch == "]" and bracket_d > 0:
            bracket_d -= 1
        elif paren_d == 0 and bracket_d == 0:
            if ch == "<":
                angle_d += 1
            elif ch == ">" and angle_d > 0:
                angle_d -= 1
            elif angle_d == 0:
                if ch == ";":
                    return None
                if ch == "{":
                    close_b = _find_rust_bracket_close(clean, i, "{", "}")
                    return i, close_b + 1
        i += 1
    return None


def _load_pkg_rust_files_and_defs(workdir, pkg, rs_cache):
    files_key = ("files", pkg)
    defs_key = ("defs", pkg)
    if defs_key in rs_cache:
        return rs_cache[files_key], rs_cache[defs_key]
    files = []
    root = os.path.join(workdir, pkg)
    if os.path.isdir(root):
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = [
                dn
                for dn in dirnames
                if not dn.startswith(".")
                and not os.path.isfile(os.path.join(dirpath, dn, "BUILD.bazel"))
                and not os.path.isfile(os.path.join(dirpath, dn, "BUILD"))
            ]
            for fn in sorted(filenames):
                if not fn.endswith(".rs"):
                    continue
                fpath = os.path.join(dirpath, fn)
                try:
                    with open(fpath, encoding="utf-8", errors="ignore") as rf:
                        raw = rf.read()
                except OSError:
                    continue
                files.append(
                    (
                        os.path.relpath(fpath, root),
                        strip_rust_comments(raw, blank_strings=False),
                    )
                )
    crate_qual = os.path.basename(pkg.strip("/")).replace("-", "_") or None
    defs = []
    for rel_path, clean in files:
        stem = os.path.splitext(os.path.basename(rel_path))[0]
        mod_qual = stem if stem not in ("lib", "main", "mod") else crate_qual
        impl_spans = extract_rust_impl_spans(clean)
        for cm in _RS_CONST_OR_STATIC_RE.finditer(clean):
            defs.append((cm.group(1), mod_qual, cm.group(2)))
        for fm in _RS_FN_SIG_RE.finditer(clean):
            span = _rust_fn_body_span(clean, fm.end())
            if not span:
                continue
            b_start, b_end = span
            impl_ty = next(
                (ty for s, e, ty in impl_spans if s < fm.start() < e), None
            )
            defs.append(
                (fm.group(1), impl_ty or mod_qual, clean[b_start:b_end])
            )
    rs_cache[files_key] = files
    rs_cache[defs_key] = defs
    return files, defs


def _has_staged_leaf_token(text, leaf_tok):
    if not text or not leaf_tok:
        return False
    return bool(
        re.search(r"(?<![\w.-])" + re.escape(leaf_tok) + r"(?![\w.-])", text)
    )


def _matches_any_rust_callable(caller_clean, callables):
    for ident, qual in callables:
        if not re.search(r"\b" + re.escape(ident) + r"\b", caller_clean):
            continue
        if ident in GENERIC_RUST_CALLABLE_SYMS:
            if qual and re.search(
                r"\b" + re.escape(qual) + r"\b", caller_clean
            ):
                return True
            continue
        return True
    return False


def _pkg_consuming_rust_callables(
    workdir,
    pkg,
    tokens,
    rs_cache,
    downstream_syms=None,
    leaf=None,
    other_leaves=None,
):
    rs_files, defs = _load_pkg_rust_files_and_defs(workdir, pkg, rs_cache)
    if not rs_files:
        return []
    if not downstream_syms and not any(
        tok in clean for _, clean in rs_files for tok in tokens
    ):
        return []
    active_idx = set()
    active_non_generic = set()

    def _targets_other_sibling(body):
        return bool(
            leaf
            and other_leaves
            and not _has_staged_leaf_token(body, leaf)
            and any(_has_staged_leaf_token(body, ol) for ol in other_leaves)
        )

    for idx, (ident, _qual, body) in enumerate(defs):
        if _targets_other_sibling(body):
            continue
        hit = any(tok in body for tok in tokens) or (
            bool(downstream_syms)
            and _matches_any_rust_callable(body, downstream_syms)
        )
        if hit:
            active_idx.add(idx)
            if ident not in GENERIC_RUST_CALLABLE_SYMS:
                active_non_generic.add(ident)
    checked_syms = set()
    while active_non_generic - checked_syms:
        new_syms = sorted(active_non_generic - checked_syms)
        checked_syms.update(new_syms)
        pat = re.compile(
            r"\b(?:" + "|".join(re.escape(s) for s in new_syms) + r")\b"
        )
        for idx, (ident, _qual, body) in enumerate(defs):
            if idx in active_idx or _targets_other_sibling(body):
                continue
            if pat.search(body):
                active_idx.add(idx)
                if ident not in GENERIC_RUST_CALLABLE_SYMS:
                    active_non_generic.add(ident)
    seen = set()
    out = []
    for idx in sorted(active_idx):
        pair = (defs[idx][0], defs[idx][1])
        if pair not in seen:
            seen.add(pair)
            out.append(pair)
    return out


def is_host_test_data_consumed_via_rust_deps(
    workdir,
    caller_clean,
    direct_pkgs,
    hop2_by_pkg,
    tokens,
    leaf=None,
    other_leaves=None,
    rs_cache=None,
):
    """True when `caller_clean` consumes `tokens` via helpers/consts in 1- or 2-hop Rust deps."""
    if not caller_clean or not direct_pkgs or not tokens:
        return False
    cache = rs_cache if rs_cache is not None else {}
    eff_tokens = set(tokens)
    if leaf and other_leaves:
        if not _has_staged_leaf_token(caller_clean, leaf) and any(
            _has_staged_leaf_token(caller_clean, ol) for ol in other_leaves
        ):
            eff_tokens = {t for t in eff_tokens if t == leaf}
            if not eff_tokens:
                return False
    hop2_callables = {}
    for dpkg in direct_pkgs:
        direct_callables = _pkg_consuming_rust_callables(
            workdir,
            dpkg,
            eff_tokens,
            cache,
            leaf=leaf,
            other_leaves=other_leaves,
        )
        if direct_callables and _matches_any_rust_callable(
            caller_clean, direct_callables
        ):
            return True
        hop2_syms = []
        for hpkg in sorted((hop2_by_pkg or {}).get(dpkg) or ()):
            if hpkg not in hop2_callables:
                hop2_callables[hpkg] = _pkg_consuming_rust_callables(
                    workdir,
                    hpkg,
                    eff_tokens,
                    cache,
                    leaf=leaf,
                    other_leaves=other_leaves,
                )
            hop2_syms.extend(hop2_callables[hpkg])
        if hop2_syms:
            wrapped = _pkg_consuming_rust_callables(
                workdir,
                dpkg,
                eff_tokens,
                cache,
                downstream_syms=hop2_syms,
                leaf=leaf,
                other_leaves=other_leaves,
            )
            if wrapped and _matches_any_rust_callable(caller_clean, wrapped):
                return True
            dpkg_files, _ = _load_pkg_rust_files_and_defs(workdir, dpkg, cache)
            if any(
                "pub use " in clean for _, clean in dpkg_files
            ) and _matches_any_rust_callable(caller_clean, hop2_syms):
                return True
    return False


_MANIFEST_PROJECT_RE = re.compile(r"<project\b([^>]*)/?>", re.S)
_MANIFEST_ATTR_RE = re.compile(r'\b(path|revision)\s*=\s*"([^"]+)"')
_GN_ERROR_AT_RE = re.compile(r"(?:ERROR\s+at|See)\s+//([^\s:]+):\d+:\d+")
_GN_PRIMARY_ERROR_AT_RE = re.compile(r"ERROR\s+at\s+//([^\s:]+):\d+:\d+")
_GN_IMPORT_RE = re.compile(r'\bimport\(\s*"([^"$]+)"\s*\)')


def find_skewed_jiri_subprojects(workdir):
    """Collects nested jiri git subprojects whose HEAD differs from `manifests/`."""
    if not workdir:
        return []
    manifests_dir = os.path.join(workdir, "manifests")
    if not os.path.isdir(manifests_dir):
        return []
    pinned = {}
    for root, dirnames, filenames in os.walk(manifests_dir):
        dirnames[:] = [d for d in dirnames if d != ".git"]
        for fn in filenames:
            if fn.endswith((".lock", ".json", ".md", ".py")):
                continue
            fpath = os.path.join(root, fn)
            try:
                with open(fpath, encoding="utf-8", errors="replace") as mf:
                    txt = mf.read()
            except OSError:
                continue
            if "<project" not in txt:
                continue
            txt = re.sub(r"<!--[\s\S]*?-->", "", txt)
            for m_proj in _MANIFEST_PROJECT_RE.finditer(txt):
                attrs = dict(_MANIFEST_ATTR_RE.findall(m_proj.group(1)))
                sub_p = (attrs.get("path") or "").strip("/")
                rev = (attrs.get("revision") or "").strip()
                if (
                    sub_p
                    and sub_p != "."
                    and re.fullmatch(r"[0-9a-f]{40}", rev)
                ):
                    pinned[sub_p] = rev
    skewed = []
    for sub_p, exp_rev in sorted(pinned.items()):
        sub_abs = os.path.join(workdir, sub_p)
        if not os.path.exists(os.path.join(sub_abs, ".git")):
            continue
        act_rev = git_output(
            sub_abs, ["rev-parse", "HEAD"], default="", strip=True, timeout=5
        )
        if re.fullmatch(r"[0-9a-f]{40}", act_rev) and act_rev != exp_rev:
            peeled_exp = git_output(
                sub_abs,
                ["rev-parse", "--verify", f"{exp_rev}^{{commit}}"],
                default="",
                strip=True,
                timeout=5,
            )
            if peeled_exp != act_rev:
                skewed.append((sub_p, act_rev, exp_rev))
    return skewed


def _collect_gn_and_imported_texts(workdir, gn_files, max_depth=2):
    """Resolves literal GN `import(...)` targets up to `max_depth` hops from `gn_files`."""
    seen = set()
    frontier = [os.path.normpath(p).strip("/") for p in gn_files if p]
    texts = []
    touched_files = []
    for _ in range(max_depth + 1):
        next_frontier = []
        for rel_p in frontier:
            if not rel_p or rel_p in seen or rel_p.startswith(".."):
                continue
            seen.add(rel_p)
            touched_files.append(rel_p)
            try:
                with open(
                    os.path.join(workdir, rel_p),
                    encoding="utf-8",
                    errors="replace",
                ) as gf:
                    content = gf.read()
            except OSError:
                continue
            if not content:
                continue
            texts.append(content)
            cur_dir = os.path.dirname(rel_p)
            for imp in _GN_IMPORT_RE.findall(gn_code(content)):
                if imp.startswith("//"):
                    imp_rel = os.path.normpath(imp[2:]).strip("/")
                else:
                    imp_rel = os.path.normpath(
                        os.path.join(cur_dir, imp)
                    ).strip("/")
                if imp_rel not in seen and not imp_rel.startswith(".."):
                    next_frontier.append(imp_rel)
        frontier = next_frontier
        if not frontier:
            break
    return touched_files, "\n".join(texts)


def unrelated_gn_jiri_subproject_skew(
    output,
    workdir,
    changed_paths=(),
    target_dirs=(),
    change_base="HEAD",
    git_root=None,
    repo_prefix=None,
    include_bazel_note=True,
):
    """Detects pre-existing `fx gen` failures in untouched GN files due to jiri skew."""
    if not output or not workdir:
        return None
    primary_files = [
        os.path.normpath(m.group(1)).strip("/")
        for m in _GN_PRIMARY_ERROR_AT_RE.finditer(output)
    ]
    if not primary_files:
        return None
    if changed_paths is None:
        raw_changed = changed_files(
            workdir, change_base=change_base, target_dirs=target_dirs or None
        )
    else:
        raw_changed = changed_paths
    changed_set = {os.path.normpath(p).strip("/") for p in raw_changed if p}
    if any(p == "manifests" or p.startswith("manifests/") for p in changed_set):
        return None
    if git_pathspec_lines(
        workdir, ["diff", "--name-only", "HEAD"], "manifests"
    ):
        return None
    tdirs = [os.path.normpath(d).strip("/") for d in (target_dirs or ()) if d]
    if git_root is None or repo_prefix is None:
        res_root, res_pref = resolve_git_context(
            workdir, target_dirs=tdirs or None
        )
        if git_root is None:
            git_root = res_root
        if repo_prefix is None:
            repo_prefix = res_pref
    trace_files = list(
        dict.fromkeys(
            os.path.normpath(m.group(1)).strip("/")
            for m in _GN_ERROR_AT_RE.finditer(output)
        )
    )
    touched_files, combined_gn_txt = _collect_gn_and_imported_texts(
        workdir, trace_files
    )
    same_git_root = bool(
        git_root and os.path.realpath(git_root) == os.path.realpath(workdir)
    )
    for rel_f in touched_files:
        if rel_f in changed_set:
            return None
        if git_pathspec_lines(
            git_root,
            ["diff", "--name-only", change_base],
            rel_f,
            repo_prefix=repo_prefix,
        ):
            return None
        if (
            not same_git_root
            and to_repo_path(rel_f, repo_prefix) is None
            and git_pathspec_lines(
                workdir, ["diff", "--name-only", "HEAD"], rel_f
            )
        ):
            return None
        if any(rel_f == d or rel_f.startswith(d + "/") for d in tdirs):
            return None
    skewed = find_skewed_jiri_subprojects(workdir)
    if not skewed:
        return None
    search_blob = output + "\n" + combined_gn_txt
    matched = [
        (sub_p, act_rev, exp_rev)
        for sub_p, act_rev, exp_rev in skewed
        if sub_p in search_blob
    ]
    if not matched:
        return None
    shown = ", ".join(
        f"`{sp}` (at {act[:12]}, manifest pins {exp[:12]})"
        for sp, act, exp in matched[:4]
    )
    base_msg = (
        f"`fx gen` failed in untouched `//{primary_files[0]}` because jiri subproject(s) "
        f"({shown}) do not match `manifests/` at `HEAD` (pre-existing workspace jiri skew)."
    )
    if not include_bazel_note:
        return base_msg
    return (
        f"{base_msg} Do not edit `//{primary_files[0]}` or the subproject(s); "
        "the changed packages are still verified by `shac_check` and the Bazel build steps."
    )


# Strip Go line and block comments outside string and raw-string literals.
_GO_COMMENT_OR_STR_RE = re.compile(
    r'("(?:\\.|[^"\\])*"|`[^`]*`)|//[^\n]*|/\*.*?\*/',
    re.S,
)


def _strip_go_comments(go_src):
    if not go_src:
        return ""

    def _repl(match):
        if match.group(1) is not None:
            return match.group(1)
        return "\n" if "\n" in match.group(0) else " "

    return _GO_COMMENT_OR_STR_RE.sub(_repl, go_src)


def _unquote_go_string(lit):
    if len(lit) >= 2 and (
        (lit[0] == "`" and lit[-1] == "`") or (lit[0] == '"' and lit[-1] == '"')
    ):
        return lit[1:-1]
    return lit


# Extract top-level Go string `const` bindings (`ident -> value`) from Go source text.
def extract_go_string_consts(go_src):
    clean = _strip_go_comments(go_src)
    if not clean:
        return {}
    consts = {}
    single_re = re.compile(
        r'\bconst\s+([A-Za-z_]\w*)(?:\s+string)?\s*=\s*("(?:\\.|[^"\\])*"|`[^`]*`)'
    )
    for m in single_re.finditer(clean):
        consts[m.group(1)] = _unquote_go_string(m.group(2))
    block_re = re.compile(
        r'\bconst\s*\(((?:"(?:\\.|[^"\\])*"|`[^`]*`|[^)])*)\)',
        re.S,
    )
    entry_re = re.compile(
        r'(?m)^\s*([A-Za-z_]\w*)(?:\s+string)?\s*=\s*("(?:\\.|[^"\\])*"|`[^`]*`)'
    )
    for bm in block_re.finditer(clean):
        for em in entry_re.finditer(bm.group(1)):
            consts[em.group(1)] = _unquote_go_string(em.group(2))
    return consts


# Parse `bazelRuleToGNTemplate` from `build/tools/bazel2gn` Go sources, resolving Go
# string `const` identifiers declared across the `bazel2gn` package.
def parse_bazel2gn_rule_map(go_src):
    clean = _strip_go_comments(go_src)
    if not clean:
        return {}
    consts = extract_go_string_consts(clean)
    m = re.search(
        r"\bvar\s+(?:bazelRuleToGNTemplate|knownRules)\s*=\s*"
        r'map\[string\][A-Za-z0-9_]+\s*\{((?:"(?:\\.|[^"\\])*"|`[^`]*`|[^}])*)\}',
        clean,
        re.S,
    )
    if m:
        body = m.group(1)
    elif not re.search(r"\b(?:package|func|var)\b", clean):
        body = clean
    else:
        return {}
    entry_re = re.compile(
        r'(?:^|[{,])\s*(?:"([A-Za-z0-9_]+)"|([A-Za-z_]\w*))\s*:\s*'
        r'(?:"([A-Za-z0-9_]+)"|([A-Za-z_]\w*))',
        re.M,
    )
    out = {}
    for em in entry_re.finditer(body):
        lit_key, ident_key, lit_val, ident_val = em.groups()
        rule_name = (
            lit_key if lit_key is not None else consts.get(ident_key, "")
        )
        if not rule_name or not re.fullmatch(
            r"[A-Za-z_][A-Za-z0-9_]*", rule_name
        ):
            continue
        if lit_val is not None:
            gn_tmpl = lit_val
        elif (
            ident_val == "noGNEquivalent"
            or consts.get(ident_val) == "__NO_GN_EQUIVALENT__"
        ):
            gn_tmpl = "noGNEquivalent"
        else:
            gn_tmpl = consts.get(ident_val, ident_val)
        out[rule_name] = gn_tmpl
    return out


# Read concatenated non-test `.go` sources from `build/tools/bazel2gn` in the worktree
# or at `git_rev` so rule maps and cross-file Go constants resolve consistently.
def read_bazel2gn_go_sources(workdir, git_rev=None):
    rel_dir = "build/tools/bazel2gn"
    if git_rev:
        try:
            ls_out = subprocess.run(
                [
                    "git",
                    "-C",
                    workdir,
                    "ls-tree",
                    "--name-only",
                    git_rev,
                    f"{rel_dir}/",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                timeout=30,
                check=False,
            ).stdout
        except (OSError, subprocess.SubprocessError):
            return ""
        specs = [
            f"{git_rev}:{p.strip()}"
            for p in ls_out.splitlines()
            if p.strip().endswith(".go") and not p.strip().endswith("_test.go")
        ]
        if not specs:
            return ""
        try:
            return subprocess.run(
                ["git", "-C", workdir, "show", *specs],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                timeout=30,
                check=False,
            ).stdout
        except (OSError, subprocess.SubprocessError):
            return ""
    b2gn_dir = os.path.join(workdir, "build", "tools", "bazel2gn")
    try:
        names = sorted(os.listdir(b2gn_dir))
    except OSError:
        return ""
    chunks = []
    for fn in names:
        if fn.endswith(".go") and not fn.endswith("_test.go"):
            try:
                with open(os.path.join(b2gn_dir, fn), encoding="utf-8") as gf:
                    chunks.append(gf.read())
            except OSError:
                pass
    return "\n".join(chunks)


_GN_NON_DEP_ATTRS = frozenset(
    {
        "visibility",
        "assert_no_deps",
        "friend",
        "output_name",
        "package_name",
        "component_name",
        "crate_name",
        "binary_name",
        "library_name",
        "test_component_name",
        "sdk_name",
        "manifest",
        "expectations",
        "source_root",
        "sources",
        "public",
        "inputs",
        "outputs",
        "args",
        "cflags",
        "cflags_cc",
        "defines",
        "include_dirs",
        "configs",
        "public_configs",
        "all_dependent_configs",
        "metadata",
    }
)
_GN_TARGET_NAME_RE = re.compile(r"^[A-Za-z0-9_.-]+$")
_GN_IDENT_RE = re.compile(r"[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*")
_GN_INTERP_TOKEN_RE = re.compile(
    r"\$\{([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)\}|\$([A-Za-z_]\w*)(?![A-Za-z0-9_])"
)
_GN_EXCLUDED_ATTR_RE = re.compile(r"^_?excluded_")


def _gn_lookup_var(env, dotted_name):
    """Looks up `ident` or `ident.field...` inside `env`, returning `(found, val)`."""
    parts = dotted_name.split(".")
    if parts[0] not in env:
        return False, None
    cur = env[parts[0]]
    for part in parts[1:]:
        if not isinstance(cur, dict) or part not in cur:
            return False, None
        cur = cur[part]
    return True, cur


def _gn_interp_string(raw_str, env):
    """Expands `${var}`, `${scope.field}`, and `$var` tokens known in `env`."""
    if "$" not in raw_str or not env:
        return raw_str
    out = raw_str
    for _ in range(4):

        def _repl(match):
            key = match.group(1) or match.group(2)
            found, val = _gn_lookup_var(env, key)
            return val if found and isinstance(val, str) else match.group(0)

        nxt = _GN_INTERP_TOKEN_RE.sub(_repl, out)
        if nxt == out or "$" not in nxt:
            return nxt
        out = nxt
    return out


def _gn_extract_local_target_name(label_str, clean_pkg):
    """Returns the local GN target name if `label_str` resolves to `clean_pkg`."""
    if not isinstance(label_str, str):
        return None
    stripped = re.sub(r"\([^()]*\)$", "", label_str.strip())
    if not stripped or "$" in stripped:
        return None
    name = None
    if stripped.startswith(":"):
        name = stripped[1:]
    elif clean_pkg and stripped.startswith(f"//{clean_pkg}:"):
        name = stripped[len(clean_pkg) + 3 :]
    elif clean_pkg and stripped == f"//{clean_pkg}":
        name = os.path.basename(clean_pkg)
    if name and _GN_TARGET_NAME_RE.match(name):
        return name
    return None


def _gn_is_dep_attr(attr_name):
    """True if `attr_name` may hold GN dependency/component/test labels."""
    root = attr_name.split(".", 1)[0]
    return (
        bool(root)
        and not root.startswith("_")
        and root not in _GN_NON_DEP_ATTRS
        and not _GN_EXCLUDED_ATTR_RE.match(root)
    )


def _gn_record_refs(value, clean_pkg, refs):
    """Records resolved local target names from a string or list attribute value."""
    if isinstance(value, str):
        tname = _gn_extract_local_target_name(value, clean_pkg)
        if tname:
            refs.add(tname)
    elif isinstance(value, list):
        for item in value:
            if isinstance(item, str):
                tname = _gn_extract_local_target_name(item, clean_pkg)
                if tname:
                    refs.add(tname)


def _gn_skip_ws(src, pos):
    n = len(src)
    while pos < n and src[pos].isspace():
        pos += 1
    return pos


def _gn_read_string(src, pos):
    """Reads a double-quoted GN string starting at `pos`, returning `(raw, next_pos)`."""
    n = len(src)
    i = pos + 1
    chars = []
    while i < n:
        ch = src[i]
        if ch == "\\" and i + 1 < n:
            chars.append(src[i + 1])
            i += 2
            continue
        if ch == '"':
            return "".join(chars), i + 1
        chars.append(ch)
        i += 1
    return "".join(chars), n


def _gn_clone_env(env):
    cloned = {}
    for k, v in env.items():
        if isinstance(v, list):
            cloned[k] = list(v)
        elif isinstance(v, dict):
            cloned[k] = dict(v)
        else:
            cloned[k] = v
    return cloned


def _gn_merge_branch_envs(base_env, branch_envs):
    """Merges state from uncertain `if`/`else` branches back into `base_env`."""
    all_keys = set(base_env.keys())
    for benv in branch_envs:
        all_keys.update(benv.keys())
    for key in all_keys:
        base_val = base_env.get(key)
        bvals = [benv[key] for benv in branch_envs if key in benv]
        if not bvals:
            continue
        if isinstance(base_val, list) and all(
            isinstance(v, list) for v in bvals
        ):
            merged = list(base_val)
            for blist in bvals:
                tail = (
                    blist[len(base_val) :]
                    if blist[: len(base_val)] == base_val
                    else blist
                )
                for item in tail:
                    if item not in merged:
                        merged.append(item)
            base_env[key] = merged
        elif key not in base_env:
            if all(isinstance(v, list) for v in bvals):
                merged = []
                for blist in bvals:
                    for item in blist:
                        if item not in merged:
                            merged.append(item)
                base_env[key] = merged
            else:
                base_env[key] = bvals[0]
        elif len(bvals) == 1:
            base_env[key] = bvals[0]


def _gn_split_top_level_op(expr, op):
    """Splits `expr` on `op` (`||` or `&&`) outside quotes and parentheses."""
    parts = []
    depth = 0
    in_str = False
    start = 0
    i = 0
    n = len(expr)
    oplen = len(op)
    while i < n:
        ch = expr[i]
        if in_str:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            in_str = ch != '"'
        elif ch == '"':
            in_str = True
        elif ch == "(":
            depth += 1
        elif ch == ")" and depth > 0:
            depth -= 1
        elif depth == 0 and expr[i : i + oplen] == op:
            parts.append(expr[start:i])
            i += oplen
            start = i
            continue
        i += 1
    if not parts:
        return None
    parts.append(expr[start:])
    return parts


def _gn_eval_cond(cond_str, env):
    """Three-valued evaluator (`True`, `False`, or `None` when unknown) for GN conditions."""
    s = cond_str.strip()
    if not s:
        return None
    while (
        s.startswith("(") and find_closing_delim(s, 0, "(", ")") == len(s) - 1
    ):
        s = s[1:-1].strip()
    or_parts = _gn_split_top_level_op(s, "||")
    if or_parts is not None:
        saw_unknown = False
        for part in or_parts:
            res = _gn_eval_cond(part, env)
            if res is True:
                return True
            if res is None:
                saw_unknown = True
        return None if saw_unknown else False
    and_parts = _gn_split_top_level_op(s, "&&")
    if and_parts is not None:
        saw_unknown = False
        for part in and_parts:
            res = _gn_eval_cond(part, env)
            if res is False:
                return False
            if res is None:
                saw_unknown = True
        return None if saw_unknown else True
    if s.startswith("!"):
        inner = _gn_eval_cond(s[1:], env)
        return None if inner is None else (not inner)
    m_def = re.match(r"^defined\(\s*([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)\s*\)$", s)
    if m_def:
        dotted = m_def.group(1)
        parts = dotted.split(".")
        if len(parts) == 1:
            return True if parts[0] in env else None
        if parts[0] not in env:
            return None
        cur = env[parts[0]]
        for part in parts[1:]:
            if not isinstance(cur, dict):
                return None
            if part not in cur:
                return False
            cur = cur[part]
        return True
    m_cmp = re.match(
        r'^([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)\s*(==|!=)\s*"((?:[^"\\]|\\.)*)"$',
        s,
    )
    if m_cmp:
        found, val = _gn_lookup_var(env, m_cmp.group(1))
        if not found or not isinstance(val, str):
            return None
        rhs = _gn_interp_string(m_cmp.group(3), env)
        return (val == rhs) if m_cmp.group(2) == "==" else (val != rhs)
    if s == "true":
        return True
    if s == "false":
        return False
    if _GN_IDENT_RE.fullmatch(s):
        found, val = _gn_lookup_var(env, s)
        return val if found and isinstance(val, bool) else None
    return None


def _gn_eval_primary(
    src, pos, env, top_env, templates, clean_pkg, refs, depth, budget
):
    """Evaluates one primary GN expression starting at `pos`."""
    pos = _gn_skip_ws(src, pos)
    n = len(src)
    if pos >= n:
        return None, pos
    ch = src[pos]
    if ch == '"':
        raw, nxt = _gn_read_string(src, pos)
        return _gn_interp_string(raw, env), nxt
    if ch == "{":
        close_i = find_closing_delim(src, pos, "{", "}")
        scope_dict = {}
        _gn_exec_block(
            src[pos + 1 : close_i],
            _gn_clone_env(env),
            top_env,
            templates,
            clean_pkg,
            refs,
            in_target=False,
            depth=depth + 1,
            budget=budget,
            capture_scope=scope_dict,
        )
        return scope_dict, min(close_i + 1, n)
    if ch == "[":
        close_i = find_closing_delim(src, pos, "[", "]")
        items = []
        cur = pos + 1
        while cur < close_i and budget[0] > 0:
            cur = _gn_skip_ws(src, cur)
            if cur >= close_i:
                break
            if src[cur] == ",":
                cur += 1
                continue
            prev_cur = cur
            item_val, cur = _gn_eval_expr(
                src,
                cur,
                env,
                top_env,
                templates,
                clean_pkg,
                refs,
                depth,
                budget,
            )
            if item_val is not None:
                items.append(item_val)
            cur = _gn_skip_ws(src, cur)
            if cur < close_i and src[cur] == ",":
                cur += 1
            elif cur == prev_cur:
                cur += 1
        return items, min(close_i + 1, n)
    m_num = re.match(r"-?\d+", src[pos:])
    if m_num:
        return None, pos + m_num.end()
    m_id = _GN_IDENT_RE.match(src, pos)
    if m_id:
        ident = m_id.group(0)
        nxt = _gn_skip_ws(src, m_id.end())
        if nxt < n and src[nxt] == "(":
            close_p = find_closing_delim(src, nxt, "(", ")")
            if ident == "get_label_info":
                arg0, _ = _gn_eval_expr(
                    src,
                    nxt + 1,
                    env,
                    top_env,
                    templates,
                    clean_pkg,
                    refs,
                    depth,
                    budget,
                )
                if isinstance(arg0, str):
                    return arg0, min(close_p + 1, n)
            return None, min(close_p + 1, n)
        if ident == "true":
            return True, m_id.end()
        if ident == "false":
            return False, m_id.end()
        found, val = _gn_lookup_var(env, ident)
        if found:
            if isinstance(val, list):
                return list(val), m_id.end()
            if isinstance(val, dict):
                return dict(val), m_id.end()
            return val, m_id.end()
        return None, m_id.end()
    return None, pos


def _gn_eval_expr(
    src, pos, env, top_env, templates, clean_pkg, refs, depth, budget
):
    """Evaluates a GN expression including `+` list concatenation."""
    val, pos = _gn_eval_primary(
        src, pos, env, top_env, templates, clean_pkg, refs, depth, budget
    )
    n = len(src)
    while budget[0] > 0:
        ws = _gn_skip_ws(src, pos)
        if ws >= n or src[ws] != "+" or (ws + 1 < n and src[ws + 1] == "="):
            break
        rhs, nxt = _gn_eval_primary(
            src, ws + 1, env, top_env, templates, clean_pkg, refs, depth, budget
        )
        if nxt <= ws + 1:
            break
        pos = nxt
        if isinstance(val, list) and isinstance(rhs, list):
            val = val + rhs
        elif isinstance(rhs, list) and val is None:
            val = list(rhs)
    return val, pos


def _gn_apply_forward_vars(args_src, env, capture_scope):
    """Applies `forward_variables_from(invoker, ...)` inside a template or target body."""
    m_src = _GN_IDENT_RE.match(args_src.strip())
    if not m_src:
        return
    found, src_scope = _gn_lookup_var(env, m_src.group(0))
    if not found or not isinstance(src_scope, dict):
        return
    rest = args_src[args_src.find(m_src.group(0)) + len(m_src.group(0)) :]
    comma = rest.find(",")
    if comma < 0:
        return
    rest = rest[comma + 1 :].strip()
    keys = []
    excluded = set()
    if rest.startswith('"*"'):
        keys = list(src_scope.keys())
        after = rest[3:].lstrip()
        if after.startswith(","):
            excluded.update(re.findall(r'"((?:[^"\\]|\\.)*)"', after[1:]))
    elif rest.startswith("["):
        end_b = find_closing_delim(rest, 0, "[", "]")
        keys = re.findall(r'"((?:[^"\\]|\\.)*)"', rest[1:end_b])
    for key in keys:
        if key in excluded or key not in src_scope:
            continue
        val = src_scope[key]
        copied = (
            list(val)
            if isinstance(val, list)
            else (dict(val) if isinstance(val, dict) else val)
        )
        env[key] = copied
        if capture_scope is not None:
            capture_scope[key] = copied


def _gn_apply_assign(target_dict, lhs, op, val):
    """Applies `=`, `+=`, or `-=` to `target_dict` (ignoring dotted LHS updates)."""
    if "." in lhs:
        return
    if op == "=":
        if val is not None:
            target_dict[lhs] = val
    elif op == "+=":
        if isinstance(val, list):
            cur = target_dict.get(lhs)
            if isinstance(cur, list):
                cur.extend(val)
            else:
                target_dict[lhs] = list(val)
    elif op == "-=":
        if isinstance(val, list) and isinstance(target_dict.get(lhs), list):
            target_dict[lhs] = [x for x in target_dict[lhs] if x not in val]


def _gn_exec_block(
    src,
    env,
    top_env,
    templates,
    clean_pkg,
    refs,
    in_target=False,
    depth=0,
    budget=None,
    capture_scope=None,
    max_depth=8,
    max_foreach=256,
):
    """Conservatively executes a comment-blanked GN block to expand local label refs."""
    if budget is None:
        budget = [10000]
    if depth > max_depth or budget[0] <= 0:
        return
    pos = 0
    n = len(src)
    while pos < n and budget[0] > 0:
        pos = _gn_skip_ws(src, pos)
        if pos >= n:
            break
        budget[0] -= 1
        prev_pos = pos
        m_id = _GN_IDENT_RE.match(src, pos)
        if not m_id:
            pos += 1
            continue
        ident = m_id.group(0)
        after_id = _gn_skip_ws(src, m_id.end())
        if after_id < n and src[after_id] == "(":
            close_p = find_closing_delim(src, after_id, "(", ")")
            args_str = src[after_id + 1 : close_p]
            after_p = _gn_skip_ws(src, close_p + 1)
            if ident == "if" and after_p < n and src[after_p] == "{":
                branches = []
                cur_cond = args_str
                cur_open = after_p
                while True:
                    cur_close = find_closing_delim(src, cur_open, "{", "}")
                    branches.append((cur_cond, src[cur_open + 1 : cur_close]))
                    nxt = _gn_skip_ws(src, cur_close + 1)
                    m_else = re.match(r"else\b", src[nxt:])
                    if not m_else:
                        pos = min(cur_close + 1, n)
                        break
                    after_else = _gn_skip_ws(src, nxt + m_else.end())
                    m_elif = re.match(r"if\s*\(", src[after_else:])
                    if m_elif:
                        ep_open = after_else + m_elif.end() - 1
                        ep_close = find_closing_delim(src, ep_open, "(", ")")
                        eb_open = _gn_skip_ws(src, ep_close + 1)
                        if eb_open < n and src[eb_open] == "{":
                            cur_cond = src[ep_open + 1 : ep_close]
                            cur_open = eb_open
                            continue
                    if after_else < n and src[after_else] == "{":
                        ec_close = find_closing_delim(src, after_else, "{", "}")
                        branches.append((None, src[after_else + 1 : ec_close]))
                        pos = min(ec_close + 1, n)
                        break
                    pos = min(cur_close + 1, n)
                    break
                uncertain_envs = []
                uncertain_caps = []
                for idx, (b_cond, b_body) in enumerate(branches):
                    cval = (
                        True if b_cond is None else _gn_eval_cond(b_cond, env)
                    )
                    if cval is False:
                        continue
                    if cval is True and not uncertain_envs:
                        _gn_exec_block(
                            b_body,
                            env,
                            top_env,
                            templates,
                            clean_pkg,
                            refs,
                            in_target=in_target,
                            depth=depth + 1,
                            budget=budget,
                            capture_scope=capture_scope,
                            max_depth=max_depth,
                            max_foreach=max_foreach,
                        )
                        break
                    for _, rem_body in branches[idx:]:
                        b_env = _gn_clone_env(env)
                        b_cap = (
                            _gn_clone_env(capture_scope)
                            if capture_scope is not None
                            else None
                        )
                        _gn_exec_block(
                            rem_body,
                            b_env,
                            top_env,
                            templates,
                            clean_pkg,
                            refs,
                            in_target=in_target,
                            depth=depth + 1,
                            budget=budget,
                            capture_scope=b_cap,
                            max_depth=max_depth,
                            max_foreach=max_foreach,
                        )
                        uncertain_envs.append(b_env)
                        if b_cap is not None:
                            uncertain_caps.append(b_cap)
                    break
                if uncertain_envs:
                    _gn_merge_branch_envs(env, uncertain_envs)
                    if capture_scope is not None and uncertain_caps:
                        if in_target:
                            for b_cap in (capture_scope, *uncertain_caps):
                                for bk, bv in b_cap.items():
                                    if _gn_is_dep_attr(bk) and not isinstance(
                                        bv, list
                                    ):
                                        _gn_record_refs(bv, clean_pkg, refs)
                        _gn_merge_branch_envs(capture_scope, uncertain_caps)
                continue
            if ident == "foreach" and after_p < n and src[after_p] == "{":
                close_b = find_closing_delim(src, after_p, "{", "}")
                body = src[after_p + 1 : close_b]
                m_fe = re.match(r"\s*([A-Za-z_]\w*)\s*,", args_str)
                if m_fe:
                    loop_var = m_fe.group(1)
                    iter_val, _ = _gn_eval_expr(
                        args_str,
                        m_fe.end(),
                        env,
                        top_env,
                        templates,
                        clean_pkg,
                        refs,
                        depth,
                        budget,
                    )
                    if isinstance(iter_val, list):
                        had_prev = loop_var in env
                        prev_val = env.get(loop_var)
                        for item in iter_val[:max_foreach]:
                            if budget[0] <= 0:
                                break
                            env[loop_var] = item
                            _gn_exec_block(
                                body,
                                env,
                                top_env,
                                templates,
                                clean_pkg,
                                refs,
                                in_target=in_target,
                                depth=depth + 1,
                                budget=budget,
                                capture_scope=capture_scope,
                                max_depth=max_depth,
                                max_foreach=max_foreach,
                            )
                        if had_prev:
                            env[loop_var] = prev_val
                        else:
                            env.pop(loop_var, None)
                pos = min(close_b + 1, n)
                continue
            if ident == "template" and after_p < n and src[after_p] == "{":
                close_b = find_closing_delim(src, after_p, "{", "}")
                t_name, _ = _gn_eval_expr(
                    args_str,
                    0,
                    env,
                    top_env,
                    templates,
                    clean_pkg,
                    refs,
                    depth,
                    budget,
                )
                if isinstance(t_name, str) and t_name and "$" not in t_name:
                    templates[t_name] = (
                        src[after_p + 1 : close_b],
                        _gn_clone_env(env),
                    )
                pos = min(close_b + 1, n)
                continue
            if ident == "set_defaults" and after_p < n and src[after_p] == "{":
                close_b = find_closing_delim(src, after_p, "{", "}")
                pos = min(close_b + 1, n)
                continue
            if ident == "declare_args" and after_p < n and src[after_p] == "{":
                close_b = find_closing_delim(src, after_p, "{", "}")
                _gn_exec_block(
                    src[after_p + 1 : close_b],
                    env,
                    top_env,
                    templates,
                    clean_pkg,
                    refs,
                    in_target=False,
                    depth=depth + 1,
                    budget=budget,
                    capture_scope=capture_scope,
                    max_depth=max_depth,
                    max_foreach=max_foreach,
                )
                pos = min(close_b + 1, n)
                continue
            if after_p < n and src[after_p] == "{":
                close_b = find_closing_delim(src, after_p, "{", "}")
                body = src[after_p + 1 : close_b]
                resolved_name, _ = _gn_eval_expr(
                    args_str,
                    0,
                    env,
                    top_env,
                    templates,
                    clean_pkg,
                    refs,
                    depth,
                    budget,
                )
                if ident in templates:
                    invoker_scope = {}
                    _gn_exec_block(
                        body,
                        _gn_clone_env(env),
                        top_env,
                        templates,
                        clean_pkg,
                        refs,
                        in_target=False,
                        depth=depth + 1,
                        budget=budget,
                        capture_scope=invoker_scope,
                        max_depth=max_depth,
                        max_foreach=max_foreach,
                    )
                    tmpl_body, def_env = templates[ident]
                    tmpl_env = _gn_clone_env(top_env)
                    tmpl_env.update(_gn_clone_env(def_env))
                    if isinstance(resolved_name, str):
                        tmpl_env["target_name"] = resolved_name
                    tmpl_env["invoker"] = invoker_scope
                    _gn_exec_block(
                        tmpl_body,
                        tmpl_env,
                        top_env,
                        templates,
                        clean_pkg,
                        refs,
                        in_target=False,
                        depth=depth + 1,
                        budget=budget,
                        max_depth=max_depth,
                        max_foreach=max_foreach,
                    )
                else:
                    target_env = _gn_clone_env(env)
                    target_scope = {}
                    if isinstance(resolved_name, str):
                        target_env["target_name"] = resolved_name
                    _gn_exec_block(
                        body,
                        target_env,
                        top_env,
                        templates,
                        clean_pkg,
                        refs,
                        in_target=True,
                        depth=depth + 1,
                        budget=budget,
                        capture_scope=target_scope,
                        max_depth=max_depth,
                        max_foreach=max_foreach,
                    )
                    for attr, attr_val in target_scope.items():
                        if _gn_is_dep_attr(attr):
                            _gn_record_refs(attr_val, clean_pkg, refs)
                pos = min(close_b + 1, n)
                continue
            if ident == "forward_variables_from":
                _gn_apply_forward_vars(args_str, env, capture_scope)
            pos = min(close_p + 1, n)
            continue
        m_op = re.match(r"(\+=|-=|=(?!=))", src[after_id:])
        if m_op:
            op = m_op.group(1)
            val, nxt = _gn_eval_expr(
                src,
                after_id + len(op),
                env,
                top_env,
                templates,
                clean_pkg,
                refs,
                depth,
                budget,
            )
            _gn_apply_assign(env, ident, op, val)
            if depth == 0 and capture_scope is None and not in_target:
                _gn_apply_assign(top_env, ident, op, val)
            if capture_scope is not None:
                _gn_apply_assign(capture_scope, ident, op, val)
            pos = max(nxt, after_id + len(op))
            continue
        pos = max(m_id.end(), prev_pos + 1)


def expand_gn_local_label_refs(gn_text, pkg_dir="", workdir="", base_rev=""):
    """Returns local target names referenced in `gn_text` after expanding GN vars, loops, and templates.

    Evaluates scalar strings, lists, lists of scopes (`[{ field = ... }]`), `foreach(...)`,
    and invocations of same-file (or same-package imported `.gni`) `template(...)` definitions.
    Uninvoked template bodies, unused variables, subtracted deps (`-=`), and non-dep attributes
    (`visibility`, `assert_no_deps`, etc.) are excluded.
    """
    if not gn_text:
        return set()
    clean_pkg = (pkg_dir or "").strip("/")
    clean = blank_comments(gn_text)
    env = {}
    top_env = {}
    templates = {}
    refs = set()
    budget = [10000]
    if workdir and clean_pkg:
        loaded = 0
        for raw_imp in re.findall(r'\bimport\(\s*"([^"$]+)"\s*\)', clean):
            if loaded >= 16:
                break
            is_same_pkg = not raw_imp.startswith("//") or raw_imp.startswith(
                f"//{clean_pkg}/"
            )
            if not is_same_pkg:
                continue
            gni_txt, _ = read_imported_gni_text(
                workdir,
                clean_pkg,
                raw_imp,
                base_rev,
                prefer_base=bool(base_rev),
            )
            if not gni_txt:
                continue
            loaded += 1
            _gn_exec_block(
                blank_comments(gni_txt),
                env,
                top_env,
                templates,
                clean_pkg,
                set(),
                in_target=False,
                depth=0,
                budget=budget,
            )
    _gn_exec_block(
        clean,
        env,
        top_env,
        templates,
        clean_pkg,
        refs,
        in_target=False,
        depth=0,
        budget=budget,
    )
    return refs
