#!/usr/bin/env bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

set -uo pipefail

# Compares a Bazel package with the GN package it replaces (package cutover).
#
# A thin wrapper over //build/beads/verifications/verify_package_cutover.py in
# the target checkout. It prints `[]` unless the change cuts a package over
# from GN to Bazel: an added Bazel package with the package name of a GN
# package at the change base (paired by target name, a
# bridge such as `bazel_fuchsia_package`, or a unique package name), or a
# `bazel_inputs/...` label in //bundles/assembly/BUILD.bazel replaced with a
# direct label. A package that can't be paired gets cutover_info_ambiguous.
# A GN package at the change base that the change deletes or bridges without
# such a pair gets cutover_info_not_compared.
#
# Phases (PLANTER_CUTOVER_PHASE=parallel|final, else detected):
#   parallel  GN and Bazel packages both exist: build both, compare them
#             (package content comparison on the build dir's CPU; build
#             command comparison on x64 and arm64), and write a phase-1
#             record with both packages' facts and commands.
#   final     The GN package is gone: rebuild the Bazel package and compare it
#             with the recorded GN package again, noting whether it changed
#             since phase 1. Records from before version 2 have no GN facts:
#             re-emit their findings and check that the Bazel meta.far merkle
#             still matches phase 1 (guard). Without a record, the changed
#             files are temporarily reverted to the change base (journaled
#             like tests_json_parity's reversion) to build the GN package
#             there, and the packages are compared and recorded live.
#
# Records live in PLANTER_CUTOVER_RECORD_DIR (an absolute path) when it is
# set (Planter keeps that directory per task and restores it before each
# run), otherwise in $(git rev-parse --git-common-dir)/planter-cutover/, as
# `<package_name>--<Bazel target>.json`. A record found only in the git
# common dir for this checkout, or under the older `<package_name>.json`
# name, is copied there.
#
# PLANTER_CUTOVER_PACKAGE_ARCH=arm64 builds and compares the packages for
# arm64 instead, in the reusable out dir `<build dir>.cutover-arm64`.
#
# Categories (severity from cutover_categories.json: stage 2 is WARNING,
# otherwise INFO): cutover_diff_<kind> (a difference the uploader
# approves in Planter's cutover review, separately from disputes; matched by
# its key and `fingerprint`), cutover_summary (one per cutover),
# cutover_info_<kind> (coverage and status notes). This wrapper escalates
# `cutover_info_phase1_missing` (and build-failure `cutover_info_not_compared`
# when builds are enabled) to ERROR so unverified cutovers cannot pass checks
# or be uploaded without a phase-1 record.
#
# This check builds, so it is in SERIAL_BUILD_CHECKS in tools/run_checks.sh
# and takes the workdir build lock. PLANTER_SKIP_BUILD=1 reuses existing
# outputs. With several target directories it only runs for the first one.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKDIR="${PLANTER_WORKDIR:-.}"
TARGET_DIR="${PLANTER_TARGET_DIR:-}"
TARGET_DIRS="${PLANTER_TARGET_DIRS:-$TARGET_DIR}"

norm_target_dir="${TARGET_DIR#//}"
norm_target_dir="${norm_target_dir#./}"
norm_target_dir="${norm_target_dir%/}"
first_dir="${TARGET_DIRS%%[ ,]*}"
first_dir="${first_dir#//}"
first_dir="${first_dir#./}"
first_dir="${first_dir%/}"
if [[ -n "$norm_target_dir" && -n "$first_dir" && "$norm_target_dir" != "$first_dir" ]]; then
  echo "[]"
  exit 0
fi

WORKDIR="$(cd "$WORKDIR" && pwd)"
CLI="$WORKDIR/build/beads/verifications/verify_package_cutover.py"

if [[ ! -f "$CLI" ]]; then
  # Without the CLI the cutover cannot be detected precisely. Stay silent
  # unless the change touches a BUILD.bazel file at all.
  python3 - "$WORKDIR" "$SCRIPT_DIR" "$TARGET_DIRS" <<'PYEOF'
import json, os, sys
workdir = os.path.abspath(sys.argv[1])
sys.path.insert(0, os.path.abspath(sys.argv[2]))
import planter_check_lib as pcl

tdirs = pcl.parse_target_dirs(sys.argv[3], workdir)
git_root, repo_prefix = pcl.resolve_git_context(
    workdir, target_dirs=tdirs or None
)
raw_base = (
    os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
    or os.environ.get("PLANTER_CHANGE_BASE", "").strip()
    or "HEAD"
)
base = pcl.resolve_change_base(workdir, raw_base, target_dirs=tdirs or None)
raw_changed = os.environ.get("PLANTER_CHANGED_FILES", "")
if raw_changed.strip():
    changed_paths = pcl.normalize_workspace_paths(
        raw_changed.splitlines(),
        workdir,
        git_root=git_root,
        repo_prefix=repo_prefix,
    )
else:
    changed_paths = pcl.git_ws_lines(
        git_root, ["diff", "--name-only", base], repo_prefix=repo_prefix
    ) + pcl.git_ws_lines(
        git_root,
        ["ls-files", "--others", "--exclude-standard"],
        repo_prefix=repo_prefix,
    )
if not any(os.path.basename(p) == "BUILD.bazel" for p in changed_paths):
    print("[]")
    sys.exit(0)
print(json.dumps([{
    "source": "cutover_consistency",
    "category": "cutover_info_tool_unavailable",
    "severity": "INFO",
    "file": "build/beads/verifications/verify_package_cutover.py",
    "line": 0,
    "message": "[verify_package_cutover.py] The target checkout has no package "
               "cutover CLI, so package cutovers were not checked. Rebase onto a "
               "revision that has //build/beads/verifications/verify_package_cutover.py.",
    "remediation": "",
}], indent=2))
PYEOF
  exit 0
fi

# Resolve nested repository context and normalize PLANTER_CHANGED_FILES before
# invoking verify_package_cutover.py (which currently runs git against outer
# workdir only).
changed_file=""
out_file="$(mktemp)"
trap 'rm -f ${changed_file:+"$changed_file"} "$out_file"' EXIT
raw_changed_env="${PLANTER_CHANGED_FILES:-}"
if [[ -n "${raw_changed_env//[[:space:]]/}" ]]; then
  changed_file="$(mktemp)"
fi
nested_check_out="$(python3 - "$WORKDIR" "$SCRIPT_DIR" "$TARGET_DIRS" "$changed_file" <<'PYEOF'
import json, os, sys
workdir = os.path.abspath(sys.argv[1])
sys.path.insert(0, os.path.abspath(sys.argv[2]))
import planter_check_lib as pcl

tdirs = pcl.parse_target_dirs(sys.argv[3], workdir)
changed_file_out = sys.argv[4]
git_root, repo_prefix = pcl.resolve_git_context(
    workdir, target_dirs=tdirs or None
)
raw_base = (
    os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
    or os.environ.get("PLANTER_CHANGE_BASE", "").strip()
    or "HEAD"
)
base = pcl.resolve_change_base(workdir, raw_base, target_dirs=tdirs or None)
raw_changed = os.environ.get("PLANTER_CHANGED_FILES", "")
if raw_changed.strip():
    changed_paths = pcl.normalize_workspace_paths(
        raw_changed.splitlines(),
        workdir,
        git_root=git_root,
        repo_prefix=repo_prefix,
    )
    if changed_file_out:
        with open(changed_file_out, "w", encoding="utf-8") as fh:
            for p in changed_paths:
                fh.write(p + "\n")
else:
    changed_paths = None

if not repo_prefix:
    sys.exit(0)

if changed_paths is None:
    changed_paths = pcl.git_ws_lines(
        git_root, ["diff", "--name-only", base], repo_prefix=repo_prefix
    ) + pcl.git_ws_lines(
        git_root,
        ["ls-files", "--others", "--exclude-standard"],
        repo_prefix=repo_prefix,
    )
bazel_files = sorted(
    {p for p in changed_paths if os.path.basename(p) == "BUILD.bazel"}
)
if not bazel_files:
    print("[]")
    sys.exit(0)
print(json.dumps([{
    "source": "cutover_consistency",
    "category": "cutover_info_not_compared",
    "severity": "INFO",
    "file": bazel_files[0],
    "line": 0,
    "message": (
        f"[verify_package_cutover.py] Nested repository '{repo_prefix}' is not "
        "yet supported by verify_package_cutover.py / cutover_utils.py, so "
        f"package cutovers under '{repo_prefix}' were not compared."
    ),
    "remediation": "",
}], indent=2))
PYEOF
)"
if [[ -n "$nested_check_out" ]]; then
  printf '%s\n' "$nested_check_out"
  exit 0
fi

# The CLI imports in-tree build modules that need the vendored Python. It
# runs in a hermetic environment, so pass the Planter variables as flags.
PYTHON="$WORKDIR/scripts/fuchsia-vendored-python"
[[ -x "$PYTHON" ]] || PYTHON=python3
args=(--workdir "$WORKDIR" --json)
base="${PLANTER_RESOLVED_CHANGE_BASE:-${PLANTER_CHANGE_BASE:-}}"
[[ -n "$base" ]] && args+=(--base "$base")
case "${PLANTER_CUTOVER_PHASE:-}" in
  parallel | final) args+=(--phase "$PLANTER_CUTOVER_PHASE") ;;
esac
[[ -n "${PLANTER_SKIP_BUILD:-}" && "${PLANTER_SKIP_BUILD}" != "0" ]] && args+=(--no-build)
[[ "${PLANTER_CUTOVER_PACKAGE_ARCH:-}" == "arm64" ]] && args+=(--package-arch arm64)
record_dir="${PLANTER_CUTOVER_RECORD_DIR:-}"
if [[ -n "${record_dir//[[:space:]]/}" ]] && grep -q -- '--record-dir' "$CLI"; then
  [[ "$record_dir" == /* ]] || record_dir="$PWD/$record_dir"
  args+=(--record-dir "$record_dir")
fi
if [[ -n "$changed_file" && -s "$changed_file" ]]; then
  args+=(--changed-files "$changed_file")
fi
cli_rc=0
(cd "$WORKDIR" && "$PYTHON" "$CLI" "${args[@]}") > "$out_file" || cli_rc=$?
if [[ "$cli_rc" -ne 0 ]]; then
  cat "$out_file"
  exit "$cli_rc"
fi

# Escalate unverified cutover findings (`cutover_info_phase1_missing` and
# build-failure `cutover_info_not_compared`) from INFO to ERROR so cutovers
# without a valid Phase 1 comparison cannot pass checks or be uploaded.
python3 - "$out_file" <<'PYEOF'
import json
import os
import sys

PHASE1_MISSING_REMEDIATION = (
    "A package cutover must not be finalized or uploaded without a Phase 1 comparison "
    "record (`not compared: no phase-1 record`). Keep (or temporarily restore from the "
    "change base if already deleted in the working tree or committed at `HEAD`) the "
    "original GN package definition and any removed assembly/`bazel_inputs` wiring "
    "alongside the new Bazel `fx_package`, build both GN and Bazel packages, "
    "optionally preview `PLANTER_CUTOVER_PHASE=parallel run_checks.sh --only "
    "cutover_consistency`, and stop (skipping final `run_checks.sh`) with "
    "`\"cutover_phase\": \"parallel\"` in `CoderReport` (amending `HEAD` first if it "
    "holds this task's `TAG: planter` commit)."
)

PHASE1_BUILD_FAILED_REMEDIATION = (
    "Phase 1 package comparison failed to build one of the paired packages, so no "
    "phase-1 record was written. Fix the GN or Bazel build error (or verify the "
    "workspace environment/tools) and re-run Phase 1 (`\"cutover_phase\": \"parallel\"`) "
    "before proceeding to Phase 2."
)


def escalate_unverified_cutover_findings(findings, skip_build):
    """Upgrade unverified cutover INFO findings to ERROR with recovery steps."""
    updated = []
    for item in findings:
        if not isinstance(item, dict):
            updated.append(item)
            continue
        cat = item.get("category", "")
        msg = item.get("message", "")
        if cat == "cutover_info_phase1_missing":
            item = dict(item, severity="ERROR")
            if not item.get("remediation"):
                item["remediation"] = PHASE1_MISSING_REMEDIATION
        elif (
            cat == "cutover_info_not_compared"
            and not skip_build
            and ("did not build" in msg or "No package_manifest.json" in msg)
        ):
            item = dict(item, severity="ERROR")
            if not item.get("remediation"):
                item["remediation"] = PHASE1_BUILD_FAILED_REMEDIATION
        updated.append(item)
    return updated


out_path = sys.argv[1]
with open(out_path, encoding="utf-8", errors="replace") as f:
    raw = f.read().strip()

if not raw:
    print("[]")
    sys.exit(0)

try:
    parsed = json.loads(raw)
except ValueError:
    print(raw)
    sys.exit(1)

if not isinstance(parsed, list):
    print(raw)
    sys.exit(0)

skip_build = os.environ.get("PLANTER_SKIP_BUILD", "").strip() not in ("", "0")
print(json.dumps(escalate_unverified_cutover_findings(parsed, skip_build), indent=2))
PYEOF
