#!/bin/bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Deterministic check mirroring the CQ static-checks `gn_format` and
# `verify_bazel2gn` GN-formatter version requirements:
# 1. Runs `gn format --dry-run` on every GN file (`BUILD.gn`, `*.gni`, `*.gn`)
#    added or modified by the change, using the `gn/gn/<platform>` `git_revision`
#    pinned in `manifests/jiri.lock` or `manifests/toolchain` (preferring
#    `origin/main` when `origin/main` rolled GN) via a temp CIPD cache when the
#    local `prebuilt/third_party/gn/<platform>/gn` binary is stale.
# 2. Reports `stale_gn_prebuilt` as an ERROR only when formatting actually drifts
#    under the manifest-pinned GN formatter or when the pinned GN binary cannot
#    be fetched/executed to verify all modified GN files; when all modified GN
#    files pass the manifest-pinned formatter, reports `stale_gn_prebuilt` as
#    non-blocking INFO instead of failing on benign upstream GN rolls.
# Prints a JSON array of findings on stdout.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKDIR="${PLANTER_WORKDIR:-.}"
CHANGE_BASE="${PLANTER_RESOLVED_CHANGE_BASE:-${PLANTER_CHANGE_BASE:-HEAD}}"
TARGET_DIR="${PLANTER_TARGET_DIR:-}"
TARGET_DIRS="${PLANTER_TARGET_DIRS:-$TARGET_DIR}"

python3 - "$WORKDIR" "$CHANGE_BASE" "$TARGET_DIRS" "$SCRIPT_DIR" <<'PYEOF'
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

workdir = os.path.abspath(sys.argv[1])
raw_target_dirs = sys.argv[3]
script_dir = os.path.abspath(sys.argv[4]) if len(sys.argv) > 4 else ""
if script_dir and script_dir not in sys.path:
    sys.path.insert(0, script_dir)
import planter_check_lib as pcl

git_root, repo_prefix = pcl.resolve_git_context(
    workdir, target_dirs=raw_target_dirs
)
change_base = pcl.resolve_change_base(
    workdir, sys.argv[2].strip() or "HEAD", target_dirs=raw_target_dirs
)

SENTINEL = "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##"

# Map local prebuilt subdirectories to CIPD package names in manifests/jiri.lock.
PREBUILT_CANDIDATES = (
    ("prebuilt/third_party/gn/linux-x64/gn", "gn/gn/linux-amd64"),
    ("prebuilt/third_party/gn/linux-arm64/gn", "gn/gn/linux-arm64"),
    ("prebuilt/third_party/gn/mac-x64/gn", "gn/gn/mac-amd64"),
    ("prebuilt/third_party/gn/mac-arm64/gn", "gn/gn/mac-arm64"),
)


# Collect modified and untracked GN files across the change in git_root as workspace paths.
def git_ws_lines(args):
    return pcl.git_ws_lines(git_root, args, repo_prefix=repo_prefix)


def collect_changed_gn_files():
    tdirs = pcl._resolve_active_target_dirs(workdir, raw_target_dirs)
    changed = set(git_ws_lines(["diff", "--name-only", change_base]))
    changed.update(git_ws_lines(["ls-files", "--others", "--exclude-standard"]))
    if change_base == "HEAD" and not any(
        p.endswith(".gn") or p.endswith(".gni") for p in changed
    ):
        changed.update(git_ws_lines(["diff", "--name-only", "HEAD~1", "HEAD"]))
    # Exclude GN files from unmodified stacked prerequisite commits outside target_dirs.
    if tdirs:
        worktree_dirty = set(git_ws_lines(["diff", "--name-only", "HEAD"]))
        worktree_dirty.update(
            git_ws_lines(["ls-files", "--others", "--exclude-standard"])
        )
        head_files = set(git_ws_lines(["diff", "--name-only", "HEAD~1", "HEAD"]))
        head_touches_tdirs = any(
            f == td or f.startswith(td + "/")
            for td in tdirs
            for f in head_files
        )
        if not head_touches_tdirs:
            changed = {
                p
                for p in changed
                if p in worktree_dirty
                or any(p == td or p.startswith(td + "/") for td in tdirs)
            }
        else:
            changed = {
                p
                for p in changed
                if p in worktree_dirty
                or p in head_files
                or any(p == td or p.startswith(td + "/") for td in tdirs)
            }
    for d in pcl.parse_target_dirs(raw_target_dirs, workdir):
        changed.add(os.path.join(d, "BUILD.gn"))
    return sorted(
        p for p in changed
        if (p.endswith(".gn") or p.endswith(".gni"))
        and os.path.isfile(os.path.join(workdir, p))
    )


# Resolve the local GN prebuilt binary and its CIPD package name.
def find_local_gn():
    for rel_path, cipd_pkg in PREBUILT_CANDIDATES:
        abs_path = os.path.join(workdir, rel_path)
        if os.path.isfile(abs_path):
            return abs_path, rel_path, cipd_pkg
    which_gn = shutil.which("gn")
    return which_gn, "gn", None


# Parse the gn/gn/<platform> git_revision from jiri.lock JSON text or toolchain XML text.
def parse_gn_version_from_lock_text(lock_text, cipd_pkg):
    if not lock_text or not cipd_pkg:
        return None, None
    try:
        entries = json.loads(lock_text)
        for entry in entries:
            if isinstance(entry, dict) and entry.get("package") == cipd_pkg:
                ver = str(entry.get("version", "")).strip()
                if ver.startswith("git_revision:"):
                    return ver, ver.split(":", 1)[1]
    except Exception:
        pass
    return None, None


def parse_gn_version_from_toolchain_text(toolchain_text):
    if not toolchain_text:
        return None, None
    m = re.search(
        r'name="gn/gn/\$\{platform\}"\s+version="(git_revision:([0-9a-f]{12,40}))"',
        toolchain_text,
    )
    return (m.group(1), m.group(2)) if m else (None, None)


# Read the pinned gn/gn/<platform> git_revision from outer workdir's manifests/jiri.lock or
# manifests/toolchain, preferring origin/main's version when origin/main has advanced across a GN roll.
def read_pinned_gn_version(cipd_pkg):
    if not cipd_pkg:
        return None, None, False
    wt_ver, wt_rev = None, None
    lock_path = os.path.join(workdir, "manifests", "jiri.lock")
    if os.path.isfile(lock_path):
        try:
            with open(lock_path, "r", encoding="utf-8") as f:
                wt_ver, wt_rev = parse_gn_version_from_lock_text(f.read(), cipd_pkg)
        except Exception:
            pass
    if not wt_rev:
        toolchain_path = os.path.join(workdir, "manifests", "toolchain")
        if os.path.isfile(toolchain_path):
            try:
                with open(toolchain_path, "r", encoding="utf-8") as f:
                    wt_ver, wt_rev = parse_gn_version_from_toolchain_text(f.read())
            except Exception:
                pass

    # Check if origin/main is ahead of HEAD and rolled gn/gn/<platform> in manifests/jiri.lock.
    try:
        anc = subprocess.run(
            ["git", "-C", workdir, "merge-base", "--is-ancestor", "origin/main", "HEAD"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=5,
        )
        if anc.returncode != 0:
            up_lock = subprocess.check_output(
                ["git", "-C", workdir, "show", "origin/main:manifests/jiri.lock"],
                stderr=subprocess.DEVNULL,
                text=True,
                timeout=5,
            )
            up_ver, up_rev = parse_gn_version_from_lock_text(up_lock, cipd_pkg)
            if not up_rev:
                up_tc = subprocess.check_output(
                    ["git", "-C", workdir, "show", "origin/main:manifests/toolchain"],
                    stderr=subprocess.DEVNULL,
                    text=True,
                    timeout=5,
                )
                up_ver, up_rev = parse_gn_version_from_toolchain_text(up_tc)
            if up_rev and up_rev != wt_rev:
                return up_ver, up_rev, True
    except Exception:
        pass

    return wt_ver, wt_rev, False


# Inspect `gn --version` output (e.g. `2614 (ed7fee04cb30)`) for the short git revision.
def get_gn_binary_short_rev(gn_bin_path):
    if not gn_bin_path:
        return None
    try:
        out = subprocess.check_output(
            [gn_bin_path, "--version"], stderr=subprocess.DEVNULL, text=True, timeout=10
        ).strip()
    except Exception:
        return None
    m = re.search(r"\(([0-9a-f]{7,40})\)", out)
    return m.group(1) if m else None


# Export the manifest-pinned GN binary into a temp cache when the local prebuilt is stale.
def ensure_pinned_gn_in_tmp(cipd_pkg, pinned_version, pinned_rev):
    cache_dir = os.path.join(
        tempfile.gettempdir(), f"planter-cipd-gn-{pinned_rev[:12]}"
    )
    cached_gn = os.path.join(cache_dir, "gn")
    if os.path.isfile(cached_gn) and os.access(cached_gn, os.X_OK):
        cached_rev = get_gn_binary_short_rev(cached_gn)
        if cached_rev and pinned_rev.startswith(cached_rev):
            return cached_gn
    cipd_bin = os.path.join(workdir, ".jiri_root", "bin", "cipd")
    if not os.path.isfile(cipd_bin):
        cipd_bin = shutil.which("cipd")
    if not cipd_bin:
        return None
    try:
        os.makedirs(cache_dir, exist_ok=True)
        subprocess.run(
            [cipd_bin, "export", "-root", cache_dir, "-ensure-file", "-"],
            input=f"{cipd_pkg} {pinned_version}\n",
            capture_output=True,
            text=True,
            timeout=60,
            check=True,
        )
    except Exception:
        return None
    if os.path.isfile(cached_gn) and os.access(cached_gn, os.X_OK):
        cached_rev = get_gn_binary_short_rev(cached_gn)
        if cached_rev and pinned_rev.startswith(cached_rev):
            return cached_gn
    return None


# Check whether a GN file is managed by bazel2gn via the sentinel comment.
def has_bazel2gn_sentinel(rel_path):
    try:
        with open(os.path.join(workdir, rel_path), "r", encoding="utf-8") as f:
            return SENTINEL in f.read()
    except Exception:
        return False


# Run `gn format --dry-run` on each modified GN file and collect formatting/syntax findings.
def check_gn_files_formatting(
    files, fmt_bin, gn_rel_path, is_stale, is_upstream_roll, update_cmd
):
    fmt_findings = []
    checked_count = 0
    drift_files = []
    syntax_files = []
    if not (files and fmt_bin):
        return fmt_findings, checked_count, drift_files, syntax_files

    for rel in files:
        try:
            res = subprocess.run(
                [fmt_bin, "format", "--dry-run", rel],
                cwd=workdir,
                capture_output=True,
                text=True,
                timeout=60,
            )
        except Exception:
            continue
        if res.returncode not in (0, 1, 2):
            continue
        checked_count += 1
        if res.returncode == 2:
            drift_files.append(rel)
            is_sentinel = (
                os.path.basename(rel) == "BUILD.gn" and has_bazel2gn_sentinel(rel)
            )
            rel_dir = os.path.dirname(rel) or "."
            if is_stale and update_cmd:
                rebase_step = (
                    "`git rebase origin/main` and " if is_upstream_roll else ""
                )
                sync_or_fmt = (
                    f"`fx bazel2gn -d {rel_dir}` (so both `gn_format` and "
                    "`verify_bazel2gn` are satisfied)."
                    if is_sentinel
                    else f"`{gn_rel_path} format {rel}`."
                )
                rem = (
                    f"First run {rebase_step}`{update_cmd}` to update the stale "
                    "local GN prebuilt to match manifests/jiri.lock, then run "
                    f"{sync_or_fmt}"
                )
            elif is_sentinel:
                rem = (
                    f"Run `fx bazel2gn -d {rel_dir}` (or `{gn_rel_path} format "
                    f"{rel}`) so BUILD.gn is formatted and in sync with "
                    "BUILD.bazel."
                )
            else:
                rem = (
                    f"Run `{gn_rel_path} format {rel}` (or `fx format-code` from "
                    "the repository root) after every hand edit or bazel2gn run; "
                    "for sorted label lists such as verification .gni files, "
                    "insert new entries in the position `gn format` expects."
                )
            fmt_findings.append({
                "source": "gn_format",
                "category": "gn_format",
                "severity": "error",
                "file": rel,
                "line": 1,
                "message": (
                    f"GN file '{rel}' is not formatted according to the "
                    "manifest-pinned `gn format` (CQ static-checks `gn_format` "
                    "and `verify_bazel2gn` fail)."
                ),
                "remediation": rem,
            })
        elif res.returncode == 1:
            syntax_files.append(rel)
            err_excerpt = (res.stderr or res.stdout).strip()[:300]
            fmt_findings.append({
                "source": "gn_format",
                "category": "gn_syntax_error",
                "severity": "error",
                "file": rel,
                "line": 1,
                "message": f"`gn format` could not parse '{rel}': {err_excerpt}",
                "remediation": (
                    f"Fix the GN syntax error in '{rel}', then run "
                    f"`{gn_rel_path} format {rel}`."
                ),
            })
    return fmt_findings, checked_count, drift_files, syntax_files


# Report a stale local GN prebuilt: ERROR when formatting drifted or the pinned GN binary
# could not be verified on all modified files, and non-blocking INFO when all files passed.
def build_stale_prebuilt_finding(
    files,
    s_dirs,
    gn_rel_path,
    cur_rev,
    pin_ver,
    is_upstream_roll,
    update_cmd,
    pinned_verified,
    checked_count,
    drift_files,
    syntax_files,
):
    manifest_ref = "origin/main" if is_upstream_roll else "HEAD"
    all_checked_with_pinned = pinned_verified and checked_count == len(files)
    if all_checked_with_pinned and not drift_files:
        if syntax_files:
            detail = (
                "Checked modified GN file(s) with the manifest-pinned GN binary "
                "(fix syntax error findings above before verifying formatting)."
            )
        else:
            detail = (
                f"Verified all {len(files)} modified GN file(s) with the "
                "manifest-pinned GN formatter with no formatting drift."
            )
        return {
            "source": "gn_format",
            "category": "stale_gn_prebuilt",
            "severity": "info",
            "file": files[0],
            "line": 1,
            "message": (
                f"Local GN prebuilt '{gn_rel_path}' is at revision "
                f"'{cur_rev or 'unknown'}', while manifests/jiri.lock "
                f"(on {manifest_ref}) pins '{pin_ver}'. {detail}"
            ),
            "remediation": "No action needed for this change.",
        }

    target_file = drift_files[0] if drift_files else files[0]
    if drift_files:
        impact = (
            f"{len(drift_files)} modified GN file(s) failed formatting under the "
            "manifest-pinned GN binary; running `fx bazel2gn` or `fx lint` with "
            "the stale binary produces `BUILD.gn` files that fail `gn_format` "
            "and `verify_bazel2gn` in CQ."
        )
    else:
        impact = (
            "The manifest-pinned GN binary could not be verified locally. "
            "Because `prebuilt/` is gitignored, `git rebase origin/main` does "
            "not update the GN binary; running `fx bazel2gn` or `fx lint` with "
            "the stale binary may produce `BUILD.gn` files that fail `gn_format` "
            "and `verify_bazel2gn` in CQ."
        )
    if s_dirs:
        b2g_sync_cmd = "fx bazel2gn " + " ".join(f"-d {d}" for d in s_dirs)
        follow_up = (
            f"then re-sync bazel2gn directories with `{b2g_sync_cmd}` and "
            f"format any hand-edited GN files with `{gn_rel_path} format <file>`."
        )
    else:
        follow_up = f"then format modified GN files with `{gn_rel_path} format <file>`."
    rem = (
        "Update the local GN prebuilt in place to match manifests/jiri.lock by "
        f"running `{update_cmd}`, {follow_up}"
    )
    return {
        "source": "gn_format",
        "category": "stale_gn_prebuilt",
        "severity": "error",
        "file": target_file,
        "line": 1,
        "message": (
            f"Local GN prebuilt '{gn_rel_path}' is at revision "
            f"'{cur_rev or 'unknown'}', but manifests/jiri.lock "
            f"(on {manifest_ref}) pins '{pin_ver}'. {impact}"
        ),
        "remediation": rem,
    }


gn_files = collect_changed_gn_files()
gn_bin, gn_rel, cipd_pkg = find_local_gn()
pinned_version, pinned_rev, upstream_gn_roll = read_pinned_gn_version(cipd_pkg)
local_rev = get_gn_binary_short_rev(gn_bin)

stale_prebuilt = bool(
    gn_bin
    and cipd_pkg
    and pinned_rev
    and (not local_rev or not pinned_rev.startswith(local_rev))
)

check_gn_bin = gn_bin
pinned_gn_verified = False
if stale_prebuilt:
    cached = ensure_pinned_gn_in_tmp(cipd_pkg, pinned_version, pinned_rev)
    if cached:
        check_gn_bin = cached
        pinned_gn_verified = True

sentinel_dirs = sorted(
    {
        os.path.dirname(p) or "."
        for p in gn_files
        if os.path.basename(p) == "BUILD.gn" and has_bazel2gn_sentinel(p)
    }
)
gn_dir_rel = (
    os.path.dirname(gn_rel)
    if gn_rel != "gn"
    else "prebuilt/third_party/gn/linux-x64"
)
cipd_update_cmd = (
    f'.jiri_root/bin/cipd export -root {gn_dir_rel} -ensure-file - '
    f'<<< "{cipd_pkg} {pinned_version}"'
    if (cipd_pkg and pinned_version)
    else ""
)

format_findings, checked_gn_count, format_drift_files, syntax_error_files = (
    check_gn_files_formatting(
        gn_files,
        check_gn_bin,
        gn_rel,
        stale_prebuilt,
        upstream_gn_roll,
        cipd_update_cmd,
    )
)

findings = []
if gn_files and stale_prebuilt:
    findings.append(
        build_stale_prebuilt_finding(
            gn_files,
            sentinel_dirs,
            gn_rel,
            local_rev,
            pinned_version,
            upstream_gn_roll,
            cipd_update_cmd,
            pinned_gn_verified,
            checked_gn_count,
            format_drift_files,
            syntax_error_files,
        )
    )
findings.extend(format_findings)

print(json.dumps(findings, indent=2))
PYEOF
