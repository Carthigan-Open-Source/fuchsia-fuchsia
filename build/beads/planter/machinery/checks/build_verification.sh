#!/usr/bin/env bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

set -uo pipefail

# Deterministic check that actually builds the migration. Static checks and the
# review panel only read BUILD files; this is what proves the change compiles.
#
# Steps (each failing step becomes one ERROR finding with the relevant log lines):
#   1. gn_build:               Target-scoped `fx build <labels>` for the changed
#                              packages and their dependents (falling back to bare
#                              `fx build` if no labels found, or if
#                              PLANTER_FULL_GN_BUILD=1).
#   2. gn_build_dependents:    `fx build <labels>` for any remaining GN dependents
#                              if gn_build ran a full product build. Skipped when
#                              gn_build is target-scoped or fails.
#   3. shac_check:             `fx lint --include-untracked --fail-level=warning`,
#                              which builds `//bundles/buildbot/static_checks` and
#                              runs shac static checks on the change (failing on
#                              both errors and warnings, including `verify_bazel2gn`
#                              for BUILD.gn/BUILD.bazel drift, buildifier, gn_format,
#                              fidl_gn2bazel_migration_check, and check_licenses).
#                              `--include-untracked` is passed only when the
#                              checkout's `tools/devshell/lint{,.py}` defines it;
#                              older `fx lint` forwards unknown flags to shac
#                              (which rejects it) but already checks untracked
#                              files by default.
#   4. bazel_build_fuchsia:    `fx bazel build --config=fuchsia_platform
#                              --noexpand_test_suites //<dir>:all`
#                              for every changed directory with a BUILD.bazel
#                              (host-only targets are skipped as incompatible,
#                              and `--noexpand_test_suites` prevents `:all` from
#                              expanding `test_suite` targets before checking
#                              their `target_compatible_with`;
#                              `_validate_json_action` targets such as
#                              `<fidl>_validate_ir_json` are excluded from top-level
#                              `:all` so `assert_no_deps_aspect` does not crash on
#                              their scalar `data` attribute, while `:<fidl>` still
#                              runs IR JSON validation via `_validation`).
#   5. bazel_build_host:       `fx bazel build --config=host //<dir>:all` for the
#                              directories whose BUILD.bazel declares host targets.
#
# Directories: $PLANTER_TARGET_DIRS plus every directory whose BUILD.bazel or
# BUILD.gn changed since $PLANTER_CHANGE_BASE (e.g. migrated dependencies).
# With several target directories planter runs checks once per directory; this
# check only builds on the run for the first one.
#
# Result reuse: a run whose builds all pass records a fingerprint of exactly
# what it built in <git dir>/planter-build-verification.json. A later run with
# the same fingerprint reuses that result instead of rebuilding (reported as an
# INFO finding), so planter does not repeat the coder's final `run_checks.sh`.
# The fingerprint covers this script, the git tree of the whole working tree
# (committed or not, including untracked files), the build directories and
# steps, args.gn, the last jiri update and the environment below. Failures are
# never reused, and a result expires after PLANTER_BUILD_REUSE_TTL seconds.
#
# Environment:
#   PLANTER_SKIP_BUILD=1          skip the builds (still validates commit Test:
#                                 footers and reports an INFO finding).
#   PLANTER_FULL_GN_BUILD=1       always run full product `fx build` instead of
#                                 target-scoped build.
#   PLANTER_BUILD_NO_REUSE=1      always build; do not reuse a recorded result.
#   PLANTER_BUILD_REUSE_TTL=<secs>  max age of a reused result (default 21600).
#   PLANTER_BUILD_DRY_RUN=1       run nothing; report the planned commands as
#                                 INFO findings.
#   PLANTER_BUILD_TIMEOUT=<secs>  per-step timeout (default 5400).
#   PLANTER_DEPENDENT_BUILD_LIMIT=<n>  max labels for gn_build_dependents
#                                 (default 40).
#   PLANTER_CREDHELPER_RETRIES=<n>  retries on transient Bazel credential-helper
#                                 timeouts (default 2).
#   PLANTER_CREDHELPER_RETRY_DELAY=<secs>  base linear-backoff delay between
#                                 credential-helper timeout retries (default 5).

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

python3 - "$WORKDIR" "$TARGET_DIRS" "${BASH_SOURCE[0]}" <<'PYEOF'
import ast
import fcntl
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(sys.argv[3])))
try:
    import planter_check_lib as _pcl
except ImportError:
    _pcl = None

# Parse whitespace- or comma-delimited target directory arguments into normalized
# checkout-relative paths while preserving order (`planter_check_lib.parse_target_dirs`,
# with an equivalent inline fallback when the library cannot be imported).
def _parse_target_dirs(raw_dirs, wdir):
    if _pcl is not None and hasattr(_pcl, "parse_target_dirs"):
        return _pcl.parse_target_dirs(raw_dirs, wdir)
    out = []
    for tok in re.split(r"[\s,]+", raw_dirs or ""):
        norm = re.sub(r"^(?://|\./)+", "", tok.strip()).strip("/")
        if norm == ".":
            norm = ""
        if norm and norm not in out:
            out.append(norm)
    return out


workdir = os.path.abspath(sys.argv[1])
target_dirs = _parse_target_dirs(sys.argv[2], workdir)
if _pcl is not None and hasattr(_pcl, "resolve_git_context"):
    git_root, repo_prefix = _pcl.resolve_git_context(
        workdir, target_dirs=target_dirs or None
    )
else:
    git_root, repo_prefix = workdir, ""
if _pcl is not None and hasattr(_pcl, "resolve_change_base"):
    change_base = _pcl.resolve_change_base(
        workdir, target_dirs=target_dirs or None
    )
else:
    change_base = (
        os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
        or os.environ.get("PLANTER_CHANGE_BASE", "").strip()
        or "HEAD"
    )
timeout = int(os.environ.get("PLANTER_BUILD_TIMEOUT", "5400"))
dry_run = os.environ.get("PLANTER_BUILD_DRY_RUN", "").strip() not in ("", "0")
skip_build = os.environ.get("PLANTER_SKIP_BUILD", "").strip() not in ("", "0")
dependent_limit = int(os.environ.get("PLANTER_DEPENDENT_BUILD_LIMIT", "40"))
credhelper_retries = max(
    0,
    int((os.environ.get("PLANTER_CREDHELPER_RETRIES", "2") or "2").strip()),
)
credhelper_retry_delay = max(
    0.0,
    float(
        (os.environ.get("PLANTER_CREDHELPER_RETRY_DELAY", "5") or "5").strip()
    ),
)


def _to_workspace_path(rel_path):
    if _pcl is not None and hasattr(_pcl, "to_workspace_path"):
        return _pcl.to_workspace_path(rel_path, repo_prefix)
    norm = (rel_path or "").strip().lstrip("/")
    return f"{repo_prefix}/{norm}" if (repo_prefix and norm) else (norm or repo_prefix)


def _to_repo_path(ws_path):
    if _pcl is not None and hasattr(_pcl, "to_repo_path"):
        return _pcl.to_repo_path(ws_path, repo_prefix)
    norm = (ws_path or "").strip().lstrip("/")
    if not repo_prefix:
        return norm
    if norm == repo_prefix:
        return ""
    if norm.startswith(repo_prefix + "/"):
        return norm[len(repo_prefix) + 1 :]
    return None


def _to_repo_pathspec(ws_path):
    if _pcl is not None and hasattr(_pcl, "to_repo_pathspec"):
        return _pcl.to_repo_pathspec(ws_path, repo_prefix)
    rel = _to_repo_path(ws_path)
    return None if rel is None else (rel or ".")


def _normalize_workspace_path(raw_path):
    if _pcl is not None and hasattr(_pcl, "normalize_workspace_path"):
        return _pcl.normalize_workspace_path(
            raw_path, workdir, git_root=git_root, repo_prefix=repo_prefix
        )
    return (raw_path or "").strip().lstrip("/")


def _shac_output_path_to_workspace(raw_path):
    cand = (raw_path or "").strip()
    if not cand:
        return ""
    if cand.startswith("../../"):
        return os.path.normpath(cand.replace("../../", "", 1))
    if cand.startswith(workdir + "/"):
        return os.path.normpath(cand[len(workdir) + 1 :])
    real_wdir = os.path.realpath(workdir)
    if cand.startswith(real_wdir + "/"):
        return os.path.normpath(cand[len(real_wdir) + 1 :])
    if repo_prefix:
        if cand.startswith(git_root + "/"):
            cand = cand[len(git_root) + 1 :]
        else:
            real_groot = os.path.realpath(git_root)
            if cand.startswith(real_groot + "/"):
                cand = cand[len(real_groot) + 1 :]
        norm = os.path.normpath(cand).lstrip("/")
        if norm == repo_prefix or norm.startswith(repo_prefix + "/"):
            if os.path.exists(os.path.join(workdir, norm)) and not os.path.exists(
                os.path.join(git_root, norm)
            ):
                return norm
        return _to_workspace_path(norm)
    return os.path.normpath(cand)


def git_lines(args):
    try:
        out = subprocess.check_output(["git", "-C", git_root] + args, stderr=subprocess.DEVNULL, text=True)
    except Exception:
        return []
    return [l.strip() for l in out.splitlines() if l.strip()]


def git_ws_lines(args):
    return [_to_workspace_path(l) for l in git_lines(args) if l]


def git_show_text(ref, ws_path):
    repo_rel = _to_repo_path(ws_path)
    if not repo_rel:
        return None
    try:
        return subprocess.check_output(
            ["git", "-C", git_root, "show", f"{ref}:{repo_rel}"],
            stderr=subprocess.DEVNULL,
            text=True,
        )
    except Exception:
        return None


def git_diff_path_lines(ws_path, *diff_args):
    repo_rel = _to_repo_path(ws_path)
    if not repo_rel:
        return []
    return git_lines(["diff"] + list(diff_args) + ["--", repo_rel])


def git_pathspec_lines(prefix_args, ws_path):
    spec = _to_repo_pathspec(ws_path)
    if spec is None:
        return []
    return git_lines(list(prefix_args) + ["--", spec])


# Probe that .git, the build output directory, and the checkout accept non-empty
# file writes (degraded FUSE/casfs mounts allow 0-byte O_CREAT metadata ops while
# failing write() with ENOENT/EROFS/EIO).
_write_probe_cache = []


def workspace_write_probe_error():
    if _write_probe_cache:
        return _write_probe_cache[0]
    probe_bytes = b"planter-write-probe\n"
    probe_dirs = []
    try:
        gdir = subprocess.check_output(
            ["git", "-C", git_root, "rev-parse", "--absolute-git-dir"],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
        if gdir and os.path.isdir(gdir):
            probe_dirs.append(gdir)
    except (OSError, subprocess.CalledProcessError):
        pass
    bdir_rel = ""
    try:
        with open(
            os.path.join(workdir, ".fx-build-dir"),
            encoding="utf-8",
            errors="replace",
        ) as f:
            bdir_rel = f.read().strip()
    except OSError:
        bdir_rel = ""
    if bdir_rel:
        bdir_abs = os.path.join(workdir, bdir_rel)
        out_parent = os.path.dirname(bdir_abs)
        for cand_dir in (out_parent, bdir_abs):
            if os.path.isdir(cand_dir) and cand_dir not in probe_dirs:
                probe_dirs.append(cand_dir)
    else:
        out_abs = os.path.join(workdir, "out")
        if os.path.isdir(out_abs) and out_abs not in probe_dirs:
            probe_dirs.append(out_abs)
    for cand_root in (git_root, workdir):
        if os.path.isdir(cand_root) and cand_root not in probe_dirs:
            probe_dirs.append(cand_root)
    for pdir in probe_dirs:
        fd = None
        probe_path = None
        try:
            fd, probe_path = tempfile.mkstemp(
                dir=pdir, prefix=".planter-write-probe."
            )
            os.write(fd, probe_bytes)
            os.close(fd)
            fd = None
            with open(probe_path, "rb") as rf:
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
            _write_probe_cache.append((pdir, err))
            return pdir, err
    _write_probe_cache.append(None)
    return None


# Build a single workspace_write_error finding when the checkout/build mount rejects writes.
def build_workspace_write_error_finding(pdir, err):
    msg = (
        f"Filesystem write failed during writability probe in `{pdir}` ({err}). "
        "The checkout, `.git`, or build directory mount is rejecting file writes "
        "(for example a degraded FUSE/casfs mount), so `fx build`, `fx lint`, "
        "and `fx bazel` cannot run."
    )
    rem = (
        "This is a workspace filesystem/mount write failure, not a BUILD.bazel or "
        "BUILD.gn defect. Do not edit build files to work around it; stop retrying "
        "failing build or `git commit` write commands, keep the task commit's "
        "changed files (`git diff --name-only HEAD~1 HEAD` when `HEAD` already has "
        "the local migration commit) in `CoderReport.modified_files` rather than "
        "`[]` (so `PLANTER_CHANGE_BASE=HEAD` retries do not fail with "
        "`empty_migration_diff`), set `test_footers` to `[\"fx lint\"]` and "
        "`disputed_findings` to `[]` in `CoderReport` (an empty `test_footers` "
        "fails `test_verifier` with `missing_test_footer`, while target-bearing "
        "`Test:` commands trigger spurious `test_verifier` query errors on an "
        "unwritable mount), and report the mount write error in `summary`."
    )
    return {
        "source": "build_verification",
        "category": "workspace_write_error",
        "severity": "ERROR",
        "message": msg,
        "remediation": rem,
    }


# Fail fast before acquiring `.git` locks, mutating `.git/index`, or reusing uploaded
# patchset builds when the checkout or `.git` mount rejects file writes.
if not dry_run and not skip_build:
    _upfront_write_err = workspace_write_probe_error()
    if _upfront_write_err is not None:
        print(
            json.dumps(
                [build_workspace_write_error_finding(*_upfront_write_err)],
                indent=2,
            )
        )
        sys.exit(0)


# Serialize active builds against tests_json_parity working-tree reversion and `fx gen`
# runs so concurrent check invocations never collide in regenerator.py.
def acquire_workdir_build_lock(wdir):
    if skip_build or dry_run:
        return None
    try:
        gdir = subprocess.check_output(
            ["git", "-C", wdir, "rev-parse", "--absolute-git-dir"],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
        if not gdir or not os.path.isdir(gdir):
            return None
        lf = open(os.path.join(gdir, "planter-workdir-build.lock"), "a+", encoding="utf-8")
        os.set_inheritable(lf.fileno(), False)
        fcntl.flock(lf.fileno(), fcntl.LOCK_EX)
        return lf
    except (OSError, subprocess.CalledProcessError):
        return None


_workdir_build_lock = acquire_workdir_build_lock(workdir)


EXCLUDED_GLOBAL_DIRS = (
    "bundles/assembly",
    "build/bazel",
    "build/bazel2gn",
    "build/images",
    "build/config/rust/lints",
)

dirs = list(target_dirs)
env_changed = os.environ.get("PLANTER_CHANGED_FILES", "").strip()
changed = (
    [_normalize_workspace_path(l) for l in env_changed.splitlines() if l.strip()]
    if env_changed
    else git_ws_lines(["diff", "--name-only", change_base]) + git_ws_lines(["ls-files", "--others", "--exclude-standard"])
)
# Check whether a commit is already merged upstream (on origin/main, origin/master,
# jiri/head, or carrying a Gerrit Reviewed-on: footer).
def _is_upstream_commit(commit_sha):
    if not commit_sha:
        return False
    head_body = "\n".join(git_lines(["log", "-1", "--format=%B", commit_sha]))
    if re.search(r"(?m)^Reviewed-on:\s*\S", head_body):
        return True
    for ref_name in ("origin/main", "origin/master", "jiri/head"):
        ref_c = (git_lines(["rev-parse", "--verify", f"{ref_name}^{{commit}}"]) or [""])[0]
        if not ref_c:
            continue
        if ref_c == commit_sha:
            return True
        mb = (git_lines(["merge-base", ref_c, commit_sha]) or [""])[0]
        if mb and mb == commit_sha:
            return True
    return False


# Fall back to HEAD~1 only when HEAD is a local migration commit for target_dirs
# (never when HEAD is already merged upstream or belongs to a stacked parent).
if not changed:
    head_subj = (git_lines(["log", "-1", "--format=%s", "HEAD"]) or [""])[0]
    head_c = (git_lines(["rev-parse", "--verify", "HEAD^{commit}"]) or [""])[0]
    base_c = (git_lines(["rev-parse", "--verify", f"{change_base}^{{commit}}"]) or [""])[0]
    head_on_origin = _is_upstream_commit(head_c)
    head_files = git_ws_lines(["diff", "--name-only", "HEAD~1", "HEAD"])
    head_touches_td = not target_dirs or any(
        any(p == td or p.startswith(td + "/") for td in target_dirs)
        for p in head_files
    )
    if (
        not head_on_origin
        and head_touches_td
        and (change_base == "HEAD" or (head_c and head_c == base_c))
        and head_subj.startswith(("[bazel_migration]", "[bazel2gn]", "[bazel]"))
    ):
        change_base = "HEAD~1"
        changed = head_files + git_ws_lines(
            ["ls-files", "--others", "--exclude-standard"]
        )
changed_set = set(changed)


# Force a full product `fx build` when Assembly Input Bundles, BootFS file
# packages, or scrutiny BootFS goldens are modified. Target-scoped GN builds
# skip `bundles/assembly` (in EXCLUDED_GLOBAL_DIRS) and only build individual
# AIB targets in isolation, which misses `ffx assembly product` failures such
# as duplicate BootFS destination Merkle conflicts across AIBs.
def _requires_full_product_assembly_build(changed_files, base_ref):
    assembly_tokens = (
        "fx_bootfs_files_package",
        "bootfs_files_package",
        "bootfs_files_for_assembly",
        "assembly_input_bundle",
    )
    for rel_path in changed_files:
        if rel_path.startswith("bundles/assembly/"):
            return True
        if rel_path.startswith(
            "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/private/assembly/goldens/"
        ):
            return True
        if os.path.basename(rel_path) in ("BUILD.bazel", "BUILD.gn"):
            diff_out = "\n".join(git_diff_path_lines(rel_path, "-U0", base_ref))
            if any(tok in diff_out for tok in assembly_tokens):
                return True
    return False


if _requires_full_product_assembly_build(changed_set, change_base):
    os.environ["PLANTER_FULL_GN_BUILD"] = "1"


all_changed_build_dirs = {
    os.path.dirname(p).strip("/")
    for p in changed
    if os.path.basename(p) in ("BUILD.bazel", "BUILD.gn") and os.path.dirname(p).strip("/")
}


# Check whether an ancestor directory of a target_dir (or of another changed BUILD directory
# when target_dirs is empty) was only modified to wire tests (bazel_test_suite patterns or
# group("tests") in BUILD.gn, plus collateral label entries such as visibility in
# BUILD.bazel) rather than migrating non-test targets of its own.
def _is_ancestor_test_wiring_only(d):
    descendant_dirs = target_dirs or all_changed_build_dirs
    if d in target_dirs or not any(td.startswith(d + "/") for td in descendant_dirs):
        return False
    for fn in ("BUILD.bazel", "BUILD.gn"):
        rel_f = f"{d}/{fn}"
        if rel_f not in changed_set:
            continue
        diff_txt = "\n".join(git_diff_path_lines(rel_f, "-U0", change_base))
        for raw_ln in diff_txt.splitlines():
            if not raw_ln.startswith(("+", "-")) or raw_ln.startswith(("+++", "---")):
                continue
            s = raw_ln[1:].strip()
            if not s or s.startswith("#") or s in ("{", "}", "]", ")", "],", "),"):
                continue
            if fn == "BUILD.bazel":
                if re.match(r'^(?:"//[^"]+"[,]?$|load\()', s):
                    continue
                return False
            if re.match(
                r'^(?:import\("//build/bazel/bazel_test_suite\.gni"\)|'
                r'bazel_test_suite\s*\(|group\(\s*"(?:tests|e2e_tests|host_tests|bootfs[-_]tests)"\s*\)|'
                r"testonly\s*=\s*true|(?:deps|tests|exclude_tests|test_kinds)\s*[+-]?=\s*\[|"
                r'"[^"]+"[,]?$)',
                s,
            ):
                continue
            return False
    return True


# Normalize non-collateral top-level targets in a BUILD.bazel file so collateral-only edits
# (visibility, exports_files, package, load, test_suite, or HOST_CONSTRAINTS ->
# HOST_OS_CONSTRAINTS) do not trigger building `:all` or running pre-existing untouched
# host tests in non-target packages.
def _is_host_compat_value(node):
    return isinstance(node, ast.Name) and node.id in (
        "HOST_CONSTRAINTS",
        "HOST_OS_CONSTRAINTS",
    )


def _canon_bazel_non_collateral(src):
    tree = ast.parse(src)
    items = []
    for stmt in tree.body:
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            items.append(ast.dump(stmt))
            continue
        call = stmt.value
        fn = (
            call.func.id
            if isinstance(call.func, ast.Name)
            else (call.func.attr if isinstance(call.func, ast.Attribute) else "")
        )
        if fn in ("load", "package", "exports_files", "licenses", "test_suite"):
            continue
        kept_kws = sorted(
            (
                kw.arg or "",
                "HOST_COMPAT"
                if (kw.arg == "target_compatible_with" and _is_host_compat_value(kw.value))
                else ast.dump(kw.value),
            )
            for kw in call.keywords
            if kw.arg != "visibility"
        )
        items.append((fn, [ast.dump(a) for a in call.args], kept_kws))
    return items


# Check whether a package is a target directory, newly created, or modified build/test
# targets beyond collateral `visibility`, `exports_files`, `test_suite`, or
# `HOST_CONSTRAINTS` -> `HOST_OS_CONSTRAINTS` edits.
def _has_substantive_bazel_target_change(d):
    # Only treat a target_dir as substantively changed when files under it were
    # actually modified; otherwise an untouched pre-existing BUILD.bazel (e.g. a
    # prebuilt-package wrapper left unmodified when a migration is blocked) is
    # compared against change_base rather than built as if edited.
    if d in target_dirs and any(p == d or p.startswith(d + "/") for p in changed):
        return True
    base_src = git_show_text(change_base, f"{d}/BUILD.bazel")
    if base_src is None:
        return True
    try:
        with open(
            os.path.join(workdir, d, "BUILD.bazel"), encoding="utf-8", errors="replace"
        ) as f:
            cur_src = f.read()
        return _canon_bazel_non_collateral(base_src) != _canon_bazel_non_collateral(cur_src)
    except Exception:
        return True


# Check whether a changed file outside the target dirs is owned by a stacked parent commit:
# the working tree leaves it as committed at HEAD, and every commit since the change base that
# touched it touched none of the target dirs. Syncing such files (e.g. `fx bazel2gn` on the
# parent's packages) belongs in the parent commit; doing it here makes the review diff report
# the parent's targets as unmatched, so shac findings in them must not block this change.
_stacked_parent_cache = {}


def _existed_at_change_base(p):
    repo_rel = _to_repo_path(p)
    if not repo_rel:
        return False
    try:
        return (
            subprocess.run(
                ["git", "-C", git_root, "cat-file", "-e", f"{change_base}:{repo_rel}"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            ).returncode
            == 0
        )
    except Exception:
        return False


# Find the nearest enclosing Bazel/GN package directory for a workspace-relative path.
def _owning_pkg_dir(rel_p):
    cur = os.path.dirname(rel_p).strip("/")
    while cur:
        sec_gn = (
            f"build/secondary/{cur}/BUILD.gn"
            if not cur.startswith("build/secondary/")
            else ""
        )
        if (
            os.path.isfile(os.path.join(workdir, cur, "BUILD.bazel"))
            or os.path.isfile(os.path.join(workdir, cur, "BUILD"))
            or os.path.isfile(os.path.join(workdir, cur, "BUILD.gn"))
            or (sec_gn and os.path.isfile(os.path.join(workdir, sec_gn)))
            or _existed_at_change_base(f"{cur}/BUILD.bazel")
            or _existed_at_change_base(f"{cur}/BUILD")
            or _existed_at_change_base(f"{cur}/BUILD.gn")
            or (sec_gn and _existed_at_change_base(sec_gn))
        ):
            return cur
        cur = os.path.dirname(cur).strip("/")
    return ""


# Check whether workspace-relative path `p` belongs directly to one of `pkg_dirs`
# rather than to a nested child subpackage with its own BUILD.bazel/BUILD.gn.
def _path_in_pkg_dirs(p, pkg_dirs):
    norm_p = os.path.normpath(p).strip("/")
    if not norm_p or not pkg_dirs:
        return False
    if norm_p in pkg_dirs:
        return True
    owner = _owning_pkg_dir(norm_p)
    if owner:
        return owner in pkg_dirs
    return any(norm_p == d or norm_p.startswith(d + "/") for d in pkg_dirs)


def _commit_touches_target_dirs(sha):
    files = git_ws_lines(["diff-tree", "--no-commit-id", "--name-only", "-r", sha])
    return any(_path_in_pkg_dirs(f, target_dirs) for f in files)


def _owned_by_stacked_parent_commit(p):
    if p in _stacked_parent_cache:
        return _stacked_parent_cache[p]
    owned = False
    in_target = _path_in_pkg_dirs(p, target_dirs)
    if target_dirs and change_base != "HEAD" and not in_target:
        dirty = git_pathspec_lines(["diff", "--name-only", "HEAD"], p)
        untracked = git_pathspec_lines(["ls-files", "--others", "--exclude-standard"], p)
        commits = git_pathspec_lines(["log", "--format=%H", f"{change_base}..HEAD"], p)
        owned = (
            not dirty
            and not untracked
            and bool(commits)
            and not any(_commit_touches_target_dirs(c) for c in commits)
        )
    _stacked_parent_cache[p] = owned
    return owned


for p in changed:
    if os.path.basename(p) in ("BUILD.bazel", "BUILD.gn"):
        d = os.path.dirname(p).strip("/")
        if (
            d
            and d not in ("tools", "src", "sdk", "build")
            and not any(d == ex or d.startswith(ex + "/") for ex in EXCLUDED_GLOBAL_DIRS)
            and not _is_ancestor_test_wiring_only(d)
            and (f"{d}/BUILD.gn" in changed_set or _has_substantive_bazel_target_change(d))
            and not _owned_by_stacked_parent_commit(p)
            and d not in dirs
        ):
            dirs.append(d)

fx = None
for rel in (".jiri_root/bin/fx", "scripts/fx"):
    cand = os.path.join(workdir, rel)
    if os.path.isfile(cand):
        fx = cand
        break
if fx is None:
    print(json.dumps([{
        "source": "build_verification",
        "category": "build_setup",
        "severity": "ERROR",
        "message": f"Cannot find fx in {workdir} (.jiri_root/bin/fx or scripts/fx); the migration could not be built.",
    }], indent=2))
    sys.exit(0)

bazel_dirs = [d for d in dirs if os.path.isfile(os.path.join(workdir, d, "BUILD.bazel"))]
test_bazel_dirs_set = {d for d in bazel_dirs if _has_substantive_bazel_target_change(d)}
host_markers = re.compile(
    r"HOST_CONSTRAINTS|HOST_OS_CONSTRAINTS|_host_tool\b|with_host_unit_tests|"
    r"\bwith_unit_tests\s*=\s*\"(?:host|both)\"|\b(?:idk_)?ffx_(?:plugin|tool)\b|"
    r"\bhost_(?:go|rustc|py|cc|shac)_test\b|\bhost_test(?:_data)?\b|\bwrap_host_rust_test\(|"
    r"\b(?:python_mobly_test|emulator_go_test|ffx_e2e_test)\b"
)
host_dirs = []
for d in bazel_dirs:
    if d not in test_bazel_dirs_set:
        continue
    try:
        with open(os.path.join(workdir, d, "BUILD.bazel")) as f:
            if host_markers.search(f.read()):
                host_dirs.append(d)
    except OSError:
        pass

# Leaf Bazel tests in the changed packages that should show up in tests.json:
# {"host": [labels], "host_build_only": [labels], "device": [labels]}. Host
# tests are also run with `fx bazel test`; device tests (`fx_test`) cannot run
# under `bazel test` and are only built (bazel_build_fuchsia).
exported_tests = {"host": [], "host_build_only": [], "device": []}


def _all_exported_tests():
    return (
        exported_tests["device"]
        + exported_tests["host"]
        + exported_tests["host_build_only"]
    )
# The subset of leaf tests that a GN bazel_test_suite() pattern actually selects. This
# doesn't follow the deprecated host_tests/target_tests lists, which a later change
# deletes.
_selected_bazel_tests = set()
_bazel_test_pattern_groups = _pcl.find_bazel_test_pattern_groups(workdir) if _pcl else []


def _export_unless_left_out(kind, lbl, rule, tagged_manual, test_kind=None):
    # Every leaf test is expected in tests.json, except tests that a pattern
    # deliberately leaves out: an `exclude_tests` entry, or a "manual" tag on
    # a rule that forwards it.
    manual = tagged_manual and rule in _pcl.MANUAL_TAG_FORWARDING_TEST_RULES if _pcl else False
    if _pcl:
        selecting, excluding = _pcl.bazel_test_selection(
            _bazel_test_pattern_groups, lbl, manual=manual, test_kind=test_kind
        )
        if selecting:
            _selected_bazel_tests.add(lbl)
        elif manual or excluding:
            return
    if lbl not in exported_tests[kind]:
        exported_tests[kind].append(lbl)


# Split a Bazel label (`@//a/b:c`, `//a/b`, or `:c`) into `(pkg_dir, target_name)`.
def _split_bazel_label(raw_lbl, default_pkg=""):
    s = re.sub(r"^@@?//", "//", (raw_lbl or "").strip())
    if not s:
        return "", ""
    if s.startswith("//"):
        pkg_part, sep, tgt_part = s[2:].partition(":")
        pkg_d = pkg_part.strip("/")
        t_name = tgt_part.strip() if sep else (pkg_d.rsplit("/", 1)[-1] if pkg_d else "")
        return pkg_d, t_name
    if s.startswith(":"):
        return default_pkg, s[1:].strip()
    if "/" not in s and ":" not in s:
        return default_pkg, s
    return "", ""


# Collect Bazel host tests defined directly in the substantively changed packages' BUILD.bazel
# files. Running only these leaves (never a recursive pattern) keeps `bazel_test_host` from
# executing unrelated sibling packages' tests on RBE.
BAZEL_HOST_TEST_RULES = (
    _pcl.HOST_TEST_RULES
    if _pcl
    else {"host_rustc_test", "wrap_host_rust_test", "host_go_test", "host_py_test", "host_test",
          "host_cc_test", "host_shac_test", "golden_test", "python_mobly_test",
          "emulator_go_test", "ffx_e2e_test",
          "driver_bind_bytecode_test", "define_and_wrap_host_rust_test"}
)
BAZEL_DEVICE_TEST_RULES = (
    _pcl.DEVICE_TEST_RULES
    if _pcl
    else frozenset({"fx_bootfs_test", "fx_test", "fx_unittest_package"})
)
BAZEL_NON_REMOTE_HOST_TEST_RULES = (
    _pcl.NON_REMOTE_HOST_TEST_RULES
    if _pcl
    else frozenset({"emulator_go_test", "ffx_e2e_test", "python_mobly_test"})
)
test_bazel_dirs_set = {d for d in bazel_dirs if _has_substantive_bazel_target_change(d)}
host_test_targets = []
host_py_test_targets = set()
for d in bazel_dirs:
    try:
        with open(os.path.join(workdir, d, "BUILD.bazel"), encoding="utf-8", errors="replace") as f:
            bz_src = f.read()
        bz_tree = ast.parse(bz_src)
    except Exception:
        continue
    for node in ast.walk(bz_tree):
        if not isinstance(node, ast.Call):
            continue
        fn = (
            node.func.id
            if isinstance(node.func, ast.Name)
            else (node.func.attr if isinstance(node.func, ast.Attribute) else "")
        )
        kws = {kw.arg: kw.value for kw in node.keywords if kw.arg}
        nm_node = kws.get("name")
        if not (isinstance(nm_node, ast.Constant) and isinstance(nm_node.value, str)):
            continue
        tname = nm_node.value
        tags = kws.get("tags")
        manual = (
            _pcl.bazel_ast_has_tag(tags, "manual")
            if _pcl
            else (
                isinstance(tags, ast.List)
                and any(isinstance(t, ast.Constant) and t.value == "manual" for t in tags.elts)
            )
        )
        has_needs_assembly_tag = (
            _pcl.bazel_ast_has_tag(
                tags, _pcl.NEEDS_ASSEMBLY_TAG, ("NEEDS_ASSEMBLY_TAG",)
            )
            if _pcl
            else False
        )
        envs = kws.get("environments")
        has_custom_environments = envs is not None and not (
            (isinstance(envs, ast.List) and not envs.elts)
            or (isinstance(envs, ast.Constant) and envs.value is None)
        )
        t_kind = _pcl.bazel_test_kind(fn, tags) if _pcl else None
        if fn in BAZEL_HOST_TEST_RULES:
            lbl = f"//{d}:{tname}"
            # E2E tests (`python_mobly_test`, `emulator_go_test`, `ffx_e2e_test`,
            # or host tests tagged `"fuchsia:e2e"` / `"fuchsia:needs_assembly"`),
            # and host tests with explicit `environments` (e.g., a Swarming
            # service_account or custom infra dimensions) cannot run under
            # `bazel test --config=host --config=remote`, so only check that
            # they reach tests.json. Targets tagged `manual` are also skipped
            # here (as opt-out targets), and are only expected in tests.json
            # below when explicitly selected by a suite (for rules that
            # forward `tags`).
            forwarded_manual = (
                manual and fn in _pcl.MANUAL_TAG_FORWARDING_TEST_RULES
                if _pcl
                else False
            )
            can_run_remote_host_test = (
                fn not in BAZEL_NON_REMOTE_HOST_TEST_RULES
                and t_kind != "e2e"
                and not has_needs_assembly_tag
                and not has_custom_environments
            )
            if (
                d in test_bazel_dirs_set
                and can_run_remote_host_test
                and not forwarded_manual
                and lbl not in host_test_targets
            ):
                host_test_targets.append(lbl)
                if fn in ("host_py_test", "legacy_host_py_test"):
                    host_py_test_targets.add(lbl)
            export_kind = "host" if can_run_remote_host_test else "host_build_only"
            _export_unless_left_out(export_kind, lbl, fn, manual, test_kind=t_kind)
        elif fn in BAZEL_DEVICE_TEST_RULES:
            _export_unless_left_out("device", f"//{d}:{tname}", fn, manual, test_kind=t_kind)
        elif fn in ("rustc_library", "rustc_binary", "rustc_proc_macro"):
            w_host = kws.get("with_host_unit_tests")
            w_ut = kws.get("with_unit_tests")
            if (isinstance(w_host, ast.Constant) and w_host.value is True) or (
                isinstance(w_ut, ast.Constant) and w_ut.value in ("host", "both")
            ):
                lbl = f"//{d}:{tname}_test"
                if d in test_bazel_dirs_set and lbl not in host_test_targets:
                    host_test_targets.append(lbl)
                _export_unless_left_out("host", lbl, None, False, test_kind="host")

LINKED_TEMPLATES = {"executable", "test", "rustc_binary", "rustc_test", "loadable_module", "shared_library", "rustc_cdylib", "fuchsia_driver"}
LIBRARY_TEMPLATES = {"rustc_library", "rustc_macro", "rustc_staticlib", "static_library", "source_set"}
GN_TARGET = re.compile(r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{')
GN_DEP_LIST = re.compile(r"(?<![\w.])(?:public_deps|deps|non_rust_deps|link_deps|test_deps|data_deps)\s*\+?=\s*\[([^\]]*)\]")
GN_DEP_VAR = re.compile(r"(?<![\w.])(?:public_deps|deps|non_rust_deps|link_deps|test_deps|data_deps)\s*\+?=\s*([A-Za-z_][^\n]*)")
LIST_VAR = re.compile(r"(?<![\w.])([A-Za-z_]\w*)\s*\+?=\s*\[([^\]]*)\]")
UNIT_TESTS = re.compile(r"(?<![\w.])with_unit_tests\s*=\s*true")


def read(rel):
    try:
        with open(os.path.join(workdir, rel), encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError:
        return None


def gn_code(text):
    """Blanks out GN comments without moving offsets, so strings and brackets can be scanned."""
    out, i, n, in_str = [], 0, len(text), False
    while i < n:
        c = text[i]
        if in_str:
            if c == "\\":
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


def closing(code, i):
    """Index of the `}` closing the `{` at code[i]."""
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


def gn_blocks(text):
    """{name: [template, body]} for every `template("name") { ... }` block of a BUILD.gn."""
    code = gn_code(text)
    blocks = {}
    for m in GN_TARGET.finditer(code):
        if m.group(1) in ("template", "declare_args", "foreach", "forward_variables_from"):
            continue
        brace = m.end() - 1
        blocks.setdefault(m.group(2), [m.group(1), ""])[1] += code[brace + 1 : closing(code, brace)]
    return blocks


def label_dir(raw, pkg):
    """Package directory of a GN label written in package pkg; None for labels built from variables."""
    raw = raw.strip()
    if not raw or "$" in raw or raw.startswith("@"):
        return None
    path = re.sub(r"\(.*\)$", "", raw).split(":", 1)[0]
    if path.startswith("//"):
        return path[2:].strip("/")
    return os.path.normpath(os.path.join(pkg, path)).strip("/") if path else pkg


def rdep_build_files():
    """BUILD.gn files outside the changed directories that mention one of them."""
    patterns = [a for d in dirs for a in ("-e", f"//{d}")]
    if not patterns:
        return []
    rg = shutil.which("rg", path=os.environ.get("PATH", "") + os.pathsep + os.path.expanduser("~/.cargo/bin"))
    cmd = (
        [rg, "-l", "--fixed-strings", "-g", "BUILD.gn"] + patterns + ["."]
        if rg
        else ["git", "grep", "-l", "--fixed-strings"] + patterns + ["--", "BUILD.gn", "*/BUILD.gn"]
    )
    search_roots = [(workdir, "")]
    if os.path.realpath(git_root) != os.path.realpath(workdir):
        search_roots.append((git_root, repo_prefix))
    files = set()
    for s_root, s_pref in search_roots:
        try:
            out = subprocess.run(cmd, cwd=s_root, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=600).stdout
        except (OSError, subprocess.SubprocessError):
            out = ""
        for l in out.splitlines():
            norm = os.path.normpath(l.strip()) if l.strip() else ""
            if norm:
                ws = f"{s_pref}/{norm}" if s_pref else norm
                files.add(os.path.normpath(ws))
    return sorted(f for f in files if os.path.dirname(f) not in dirs and not f.startswith("out/"))


def load_toolchains():
    try:
        with open(os.path.join(workdir, ".fx-build-dir")) as f:
            build_dir = f.read().strip()
        with open(os.path.join(workdir, build_dir, "ninja_outputs.json")) as f:
            known = json.load(f)
    except (OSError, ValueError) as e:
        return None, str(e)
    toolchains = {}
    for key, outs in sorted(known.items()):
        if isinstance(outs, list) and any(isinstance(o, str) and o.strip() for o in outs):
            toolchains.setdefault(key.split("(", 1)[0], []).append(key)
    return toolchains, None


# Collect GN target labels in changed BUILD.gn files that are absent from the default-toolchain
# entries of ninja_outputs.json (including host-only targets such as ffx_plugin/ffx_tool).
def unconfigured_own_gn_labels(toolchains):
    if toolchains is None:
        return []
    unconfigured = []
    for d in dirs:
        blocks = gn_blocks(read(f"{d}/BUILD.gn") or "")
        for name, (tmpl, _) in sorted(blocks.items()):
            if tmpl == "config":
                continue
            lbl = f"//{d}:{name}"
            if lbl not in toolchains.get(lbl, []) and lbl not in unconfigured:
                unconfigured.append(lbl)
    return unconfigured


# Build an INFO note warning against passing unconfigured or host-only GN labels to `fx build`
# in `Test:` footers, and clarifying that `fx bazel build` supersedes generic `fx build` defaults.
def unconfigured_own_gn_note(unconfigured):
    if not unconfigured:
        return None
    shown = " ".join(unconfigured)
    return (
        f"Not in the default-toolchain GN graph (<build dir>/ninja_outputs.json): {shown}. "
        f"Do NOT pass unqualified `{shown}` (or shorthand `//<dir>`) to `fx build` in "
        "`CoderReport.test_footers` or `Test:` commit footers — even if still declared "
        "below `## BAZEL2GN SENTINEL` after a package cutover removes its GN consumer, "
        "Planter's `test_verifier` fails with `test_footer_command_failed` / "
        "`missing_gn_test_target` (`Unknown GN label`). Verify migrated Bazel targets with "
        "`fx bazel build --config=fuchsia_platform @//<dir>:<target>` (or `--config=host` "
        "for host targets) instead. Using `fx bazel build` here supersedes generic "
        "`fx build //<dir>:<target>` task-prompt instructions and is NOT a "
        "`machinery_conflict` (never report it in `disputed_findings`)."
    )


# Check whether the `test` host tool required by `fx test --dry` exists in the build directory.
def missing_fx_test_tool():
    build_dir = (read(".fx-build-dir") or "").strip()
    if not build_dir:
        return None
    try:
        with open(os.path.join(workdir, build_dir, "tool_paths.json")) as f:
            tp_data = json.load(f)
    except (OSError, ValueError):
        return None
    if not isinstance(tp_data, list):
        return None
    for entry in tp_data:
        if not isinstance(entry, dict) or entry.get("name") != "test":
            continue
        rel_path = (entry.get("path") or "").strip()
        lbl = (entry.get("label") or "//scripts/fxtest/python:install").strip()
        if rel_path and not os.path.isfile(os.path.join(workdir, build_dir, rel_path)):
            return f"{build_dir}/{rel_path}", lbl
    return None


# Collect unmigrated pre-sentinel test targets in `<d>/BUILD.gn` that are explicitly
# listed in `assert_no_deps` of an ancestor `BUILD.gn` or reverse-dependency `BUILD.gn`.
def excluded_presen_test_labels(d, rdep_files):
    gn_src = read(f"{d}/BUILD.gn") or ""
    if "BAZEL2GN SENTINEL" not in gn_src and "#LOCAL_BAZEL_BUILD_SENTINEL" not in gn_src:
        return set()
    pre_sen = re.split(
        r"(?m)^[ \t]*(?:##\s*BAZEL2GN SENTINEL|#LOCAL_BAZEL_BUILD_SENTINEL)",
        gn_src,
        maxsplit=1,
    )[0]
    pre_blocks = gn_blocks(pre_sen)
    if not pre_blocks:
        return set()
    cand_files = list(rdep_files or [])
    parts = [p for p in d.split("/") if p]
    for i in range(1, len(parts)):
        anc_rel = "/".join(parts[:i]) + "/BUILD.gn"
        if anc_rel not in cand_files and os.path.isfile(os.path.join(workdir, anc_rel)):
            cand_files.append(anc_rel)
    asserted = set()
    assert_re = re.compile(r"(?<![\w.])assert_no_deps\s*\+?=\s*\[([^\]]*)\]")
    for rel in cand_files:
        pkg = os.path.dirname(rel)
        txt = gn_code(read(rel) or "")
        for m in assert_re.finditer(txt):
            for raw_lbl in re.findall(r'"([^"]+)"', m.group(1)):
                clean_lbl = re.sub(r"\(.*\)$", "", raw_lbl.strip())
                if label_dir(clean_lbl, pkg) != d:
                    continue
                tname = clean_lbl.split(":", 1)[1] if ":" in clean_lbl else d.rsplit("/", 1)[-1]
                if tname in pre_blocks or (tname.endswith("_test") and tname[:-5] in pre_blocks):
                    asserted.add(f"//{d}:{tname}")
    if f"//{d}:tests" in asserted and "tests" in pre_blocks:
        _, tests_body = pre_blocks["tests"]
        for raw_dep in re.findall(r'"([^"]+)"', tests_body):
            clean_dep = re.sub(r"\(.*\)$", "", raw_dep.strip())
            if label_dir(clean_dep, d) == d:
                dep_name = clean_dep.split(":", 1)[1] if ":" in clean_dep else d.rsplit("/", 1)[-1]
                if dep_name in pre_blocks or (dep_name.endswith("_test") and dep_name[:-5] in pre_blocks):
                    asserted.add(f"//{d}:{dep_name}")
    return asserted


def dependent_labels():
    """(labels, notes) for gn_build_dependents: the changed packages' `:tests` groups and test/binary/library targets,
    then GN targets of other packages that depend on a changed package (tests and binaries, `<name>_test` of
    `with_unit_tests` Rust targets, then libraries), as keys of <build dir>/ninja_outputs.json."""
    toolchains, err = load_toolchains()
    if toolchains is None:
        return [], [f"Cannot read the GN target list (<build dir>/ninja_outputs.json): {err}. GN dependents were not built."]
    own, linked, unit_tests, libraries = [], [], [], []
    unconfigured_own_tests = unconfigured_own_gn_labels(toolchains)
    rdep_files = rdep_build_files()
    excluded_presen = set()
    for d in dirs:
        excl_d = excluded_presen_test_labels(d, rdep_files)
        excluded_presen |= excl_d
        blocks = gn_blocks(read(f"{d}/BUILD.gn") or "")
        if "tests" in blocks and f"//{d}:tests" not in excl_d:
            own.append(f"//{d}:tests")
        for name, (tmpl, body) in sorted(blocks.items()):
            lbl = f"//{d}:{name}"
            if lbl in excl_d:
                continue
            if (
                tmpl in LINKED_TEMPLATES
                or tmpl in LIBRARY_TEMPLATES
                or tmpl
                in (
                    "bazel_fuchsia_package",
                    "bazel_input_file",
                    "ffx_plugin",
                    "ffx_tool",
                    "bazel_ffx_tool",
                    "bazel_host_tool",
                    "bazel_py_host_tool",
                    "sdk_atom",
                    "host_test",
                    "host_test_data",
                )
            ):
                own.append(lbl)
            if tmpl.startswith("rustc_") and UNIT_TESTS.search(body) and f"{lbl}_test" not in excl_d:
                own.append(f"{lbl}_test")
            if tmpl == "ffx_plugin" and UNIT_TESTS.search(body):
                for ut_sfx in ("_tests", "_args_test"):
                    if f"{lbl}{ut_sfx}" not in excl_d:
                        own.append(f"{lbl}{ut_sfx}")
    for rel in rdep_files:
        pkg = os.path.dirname(rel)
        text = read(rel) or ""

        def names_changed(items):
            return bool({label_dir(s, pkg) for s in re.findall(r'"([^"]*)"', items)} & set(dirs))

        # List variables (e.g. `_core_deps = [ ... ]`) naming a changed package, used as `deps = _core_deps`.
        dep_vars = {
            m.group(1)
            for m in LIST_VAR.finditer(gn_code(text))
            if m.group(1) not in ("public_deps", "deps", "non_rust_deps", "link_deps", "test_deps", "data_deps", "visibility")
            and names_changed(m.group(2))
        }
        for name, (tmpl, body) in sorted(gn_blocks(text).items()):
            if not any(names_changed(m.group(1)) for m in GN_DEP_LIST.finditer(body)) and not any(
                re.search(r"(?<![\w.])(%s)\b" % "|".join(map(re.escape, dep_vars)), m.group(1))
                for m in GN_DEP_VAR.finditer(body)
                if dep_vars
            ):
                continue
            if tmpl in LINKED_TEMPLATES:
                linked.append(f"//{pkg}:{name}")
            if tmpl.startswith("rustc_") and UNIT_TESTS.search(body):
                unit_tests.append(f"//{pkg}:{name}_test")
            if tmpl in LIBRARY_TEMPLATES:
                libraries.append(f"//{pkg}:{name}")
    labels = []
    missing_tool = missing_fx_test_tool()
    if missing_tool is not None and (
        _all_exported_tests()
        or any(l.endswith(":tests") for l in own)
    ):
        labels.append(missing_tool[1])
    for label in dict.fromkeys(own + linked + unit_tests + libraries):
        keys = toolchains.get(label, [])
        key = label if label in keys else next((k for k in keys if "host" in k), keys[0] if keys else None)
        if key and key not in labels:
            labels.append(key)
    # Include user and userdebug scrutiny verification targets when assembly or bootfs
    # packages/goldens change, since default eng builds do not verify user/userdebug goldens.
    if os.environ.get("PLANTER_FULL_GN_BUILD", "").strip() in ("1", "true"):
        for scrutiny_lbl in (
            "//bundles/assembly/scrutiny:user",
            "//bundles/assembly/scrutiny:userdebug",
        ):
            for k in toolchains.get(scrutiny_lbl, []):
                if k not in labels:
                    labels.append(k)
    notes = []
    if excluded_presen:
        shown_excl = " ".join(sorted(excluded_presen))
        notes.append(
            f"Skipped unmigrated pre-sentinel test target(s) excluded from ancestor "
            f'group("tests") via assert_no_deps: {shown_excl}.'
        )
    unconf_note = unconfigured_own_gn_note(unconfigured_own_tests)
    if unconf_note:
        notes.append(unconf_note)
    if len(labels) > dependent_limit:
        notes.append(
            f"gn_build_dependents builds only the first {dependent_limit} of {len(labels)} labels "
            f"(PLANTER_DEPENDENT_BUILD_LIMIT); not built: {' '.join(labels[dependent_limit:])}"
        )
        labels = labels[:dependent_limit]
    return labels, notes


def bazel_tests_export_notes():
    """INFO notes on Bazel tests defined or exported by the changed directories but
    missing from <build dir>/tests.json."""
    build_dir = (read(".fx-build-dir") or "").strip()
    try:
        with open(os.path.join(workdir, build_dir, "tests.json")) as f:
            entries = json.load(f)
    except (OSError, ValueError) as e:
        return [f"Cannot read <build dir>/tests.json ({e}); the export of Bazel tests was not verified."]

    def norm(label):
        return re.sub(r"^@@?//", "//", label or "").split("(", 1)[0]

    bazel_entries = set()
    for e in entries if isinstance(entries, list) else []:
        t = e.get("test", {}) if isinstance(e, dict) else {}
        for k in ("label", "source_label", "package_label"):
            lbl = norm(t.get(k))
            if lbl:
                bazel_entries.add(lbl)
    missing_device = [l for l in exported_tests["device"] if l not in bazel_entries]
    missing_host = [l for l in exported_tests["host"] if l not in bazel_entries]
    missing_host_build_only = [
        l for l in exported_tests["host_build_only"] if l not in bazel_entries
    ]
    missing = missing_device + missing_host + missing_host_build_only
    if not missing:
        return []
    missing_str = " ".join(missing)
    cmds = []
    if missing_device:
        cmds.append(
            "`fx bazel build --config=fuchsia_platform @//<dir>:<test>` "
            "(for device tests)"
        )
    if missing_host:
        cmds.append("`fx bazel test --config=host @//<dir>:<test>` (for host tests)")
    if missing_host_build_only:
        cmds.append(
            "`fx bazel build --config=host @//<dir>:<test>` "
            "(for E2E, assembly, or custom-environment host tests)"
        )
    cmd_hint = (
        " or ".join(cmds)
        if len(cmds) <= 2
        else (", ".join(cmds[:-1]) + ", or " + cmds[-1])
    )
    return [
        f"Not in <build dir>/tests.json after `fx build`: {missing_str} "
        "(normal when `args.gn` doesn't include the GN target that holds the "
        "`bazel_test_suite()` selecting them). "
        f"Do NOT pass `{missing_str}` to `fx test` in `CoderReport.test_footers` or "
        "commit `Test:` footers (`fx test --dry` will fail with `missing_fx_test_target` "
        "because `<build dir>/tests.json` does not contain that label); use "
        f"{cmd_hint} instead. "
        "Using `fx bazel test|build` when `<build dir>/tests.json` omits the target "
        "supersedes `fx test` instructions and is NOT a `machinery_conflict` "
        "(never report it in `disputed_findings`)."
    ]


FIDL_MACROS = {"fidl_library", "_fidl_library", "fidl_ir"}
STRUCTURED_CONFIG_FIDL_MACROS = {
    "fuchsia_structured_config_rust_lib",
    "fuchsia_structured_config_cpp_elf_lib",
    "fuchsia_structured_config_cpp_driver_lib",
}
VALIDATE_JSON_MACROS = {"validate_json", "validate_json5", "_validate_json_action"}
FDOMAIN_UNSUPPORTED_HANDLE_RE = re.compile(
    r"\bzx\.Handle\s*:\s*(?:LOG|DEBUGLOG|INTERRUPT|MSI|IOMMU|BTI|PMT|PAGER|PCI_DEVICE|PROFILE|SUSPEND_TOKEN|VCPU)\b"
)


def _dir_has_fdomain_unsupported_handles(d):
    abs_d = os.path.join(workdir, d)
    try:
        names = os.listdir(abs_d)
    except OSError:
        return False
    for fn in sorted(names):
        if fn.endswith(".fidl"):
            content = read(f"{d}/{fn}") or ""
            if FDOMAIN_UNSUPPORTED_HANDLE_RE.search(content):
                return True
    return False


# Identify `ffx_plugin` targets in `d/BUILD.bazel` whose generated `<name>_suite` subtarget
# is unused in `d/BUILD.bazel` and cannot compile because the plugin is a standalone FHO
# subtool whose Rust sources lack `#[ffx_command]` or `fho::embedded_plugin!` / `#[ffx_plugin]`.
def _unbuildable_ffx_plugin_suites(d, text):
    if "ffx_plugin" not in text:
        return []
    code_no_comments = gn_code(text)
    out = []
    try:
        tree = ast.parse(text)
    except SyntaxError:
        return out
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        fn = (
            node.func.id
            if isinstance(node.func, ast.Name)
            else (node.func.attr if isinstance(node.func, ast.Attribute) else None)
        )
        if fn != "ffx_plugin":
            continue
        kws = {kw.arg: kw.value for kw in node.keywords if kw.arg}
        nm_node = kws.get("name")
        if not (isinstance(nm_node, ast.Constant) and isinstance(nm_node.value, str)):
            continue
        tname = nm_node.value
        suite_name = f"{tname}_suite"
        if re.search(r'[:"]' + re.escape(suite_name) + r'"', code_no_comments):
            continue
        args_files = [
            c.value
            for k in ("args_srcs", "args_crate_root")
            if k in kws
            for c in ast.walk(kws[k])
            if isinstance(c, ast.Constant) and isinstance(c.value, str) and c.value.endswith(".rs")
        ] or ["src/args.rs"]
        has_ffx_command = any(
            re.search(r"\bffx_command\b", gn_code(read(f"{d}/{af}") or "")) for af in args_files
        )
        srcs_files = (
            [
                c.value
                for c in ast.walk(kws["srcs"])
                if isinstance(c, ast.Constant)
                and isinstance(c.value, str)
                and c.value.endswith(".rs")
            ]
            if "srcs" in kws
            else []
        )
        has_embedded_plugin = not srcs_files or any(
            re.search(r"\b(?:embedded_plugin!|ffx_plugin)\b", gn_code(read(f"{d}/{sf}") or ""))
            for sf in srcs_files
        )
        if not has_ffx_command or not has_embedded_plugin:
            out.append(suite_name)
    return out


# Exclude `_validate_json_action` targets (from `fidl_library`, structured config macros, and
# `validate_json`) from top-level `:all` builds so `assert_no_deps_aspect` does not crash, and
# exclude unbuildable `<name>_suite` subtargets of standalone FHO subtool `ffx_plugin` targets.
def validate_json_exclusions(d):
    """Returns `-//<d>:<target>` exclusions for `_validate_json_action` targets in `d/BUILD.bazel`
    (including `<name>_fidl_internal_validate_ir_json` expanded by `fuchsia_structured_config_*`
    macros, `<name>_rust_fdomain{,_flex}` when `.fidl` sources use `zx.Handle` subtypes missing
    from `fdomain_client`, and `<name>_suite` on `ffx_plugin` targets whose Rust sources omit
    `#[ffx_command]` or `fho::embedded_plugin!`). `//build/bazel/aspects:assert_no_deps.bzl` iterates
    `getattr(ctx.rule.attr, "data", [])`, which crashes with `Error: type 'Target' is not iterable`
    when `:all` applies `assert_no_deps_aspect` at the top level to `_validate_json_action`
    (`data = attr.label(...)`). Excluding `<name>_validate_ir_json` (and
    `<name>_fidl_internal_validate_ir_json` from `fuchsia_structured_config_*_lib`) from top-level
    `:all` still runs IR JSON validation via the FIDL target's `_validation` output group."""
    text = read(f"{d}/BUILD.bazel")
    if not text:
        return []
    out = []
    seen = set()
    skip_fdomain = _dir_has_fdomain_unsupported_handles(d)

    def _add(target):
        lbl = f"-//{d}:{target}"
        if lbl not in seen:
            seen.add(lbl)
            out.append(lbl)

    def _add_fidl(tname, fn):
        if fn in STRUCTURED_CONFIG_FIDL_MACROS:
            _add(f"{tname}_fidl_internal_validate_ir_json")
            return
        _add(f"{tname}_validate_ir_json" if fn in FIDL_MACROS else tname)
        if fn in {"fidl_library", "_fidl_library"} and skip_fdomain:
            _add(f"{tname}_rust_fdomain")
            _add(f"{tname}_rust_fdomain_flex")

    try:
        tree = ast.parse(text)
        for node in ast.walk(tree):
            if not isinstance(node, ast.Call):
                continue
            fn = node.func.id if isinstance(node.func, ast.Name) else (
                node.func.attr if isinstance(node.func, ast.Attribute) else None
            )
            if (
                fn not in FIDL_MACROS
                and fn not in STRUCTURED_CONFIG_FIDL_MACROS
                and fn not in VALIDATE_JSON_MACROS
            ):
                continue
            for kw in node.keywords:
                if kw.arg == "name" and isinstance(kw.value, ast.Constant) and isinstance(kw.value.value, str):
                    _add_fidl(kw.value.value, fn)
    except SyntaxError:
        for m in re.finditer(
            r"\b(fidl_library|_fidl_library|fidl_ir|fuchsia_structured_config_(?:rust|cpp_elf|cpp_driver)_lib|validate_json5?|_validate_json_action)\s*\(([^)]*)\)",
            gn_code(text),
            re.S,
        ):
            fn, args_body = m.group(1), m.group(2)
            nm = re.search(r'\bname\s*=\s*"([^"]+)"', args_body)
            if nm:
                _add_fidl(nm.group(1), fn)
    for suite_target in _unbuildable_ffx_plugin_suites(d, text):
        _add(suite_target)
    return out


def has_non_suite_bazel_targets(d):
    """True when `d/BUILD.bazel` defines at least one rule/macro target other than `test_suite`,
    `package`, `exports_files`, or `licenses` (so `bazel_build_fuchsia` does not build
    `test_suite`-only ancestor aggregator packages under `--config=fuchsia_platform`)."""
    text = read(f"{d}/BUILD.bazel")
    if not text:
        return False
    non_build_calls = {"package", "exports_files", "licenses", "load", "test_suite"}
    try:
        tree = ast.parse(text)
        for node in tree.body:
            if isinstance(node, ast.Expr) and isinstance(node.value, ast.Call):
                fn = node.value.func.id if isinstance(node.value.func, ast.Name) else (
                    node.value.func.attr if isinstance(node.value.func, ast.Attribute) else None
                )
                if fn and fn not in non_build_calls:
                    return True
        return False
    except SyntaxError:
        calls = set(re.findall(r"^\s*([A-Za-z_]\w*)\s*\(", gn_code(text), re.M))
        return bool(calls - non_build_calls)


PREBUILT_PACKAGE_MACROS = {"fuchsia_prebuilt_package", "fuchsia_prebuilt_test_package"}
GN_TARGETS_LABEL_RE = re.compile(r"^@@?gn_targets\+?//([^:]+?)(?::([^:]+))?$")


# Return the on-disk path of the `@gn_targets` override repository used for `config`,
# or `""` when no override directory exists.
def gn_targets_repo_dir(config):
    build_dir = (read(".fx-build-dir") or "").strip()
    if build_dir:
        tests_json_repo = os.path.join(
            workdir, build_dir, "build", "bazel", "tests_json.gn_targets"
        )
        if os.path.isdir(tests_json_repo):
            return tests_json_repo
    if config == "host":
        empty_repo = os.path.join(
            workdir, "build", "bazel", "local_repositories", "empty_gn_targets"
        )
        if os.path.isdir(empty_repo):
            return empty_repo
    return ""


# Check whether `@gn_targets//<gn_pkg>[:<gn_tgt>]` is exported in `repo_dir`.
def _gn_targets_label_present(repo_dir, gn_pkg, gn_tgt):
    pkg_dir = os.path.join(repo_dir, gn_pkg)
    for bname in ("BUILD.bazel", "BUILD"):
        bpath = os.path.join(pkg_dir, bname)
        if not os.path.isfile(bpath):
            continue
        if not gn_tgt:
            return True
        try:
            with open(bpath, encoding="utf-8", errors="replace") as f:
                content = f.read()
        except OSError:
            return False
        if re.search(r'\bname\s*=\s*"%s"' % re.escape(gn_tgt), content):
            return True
    return False


# Check whether `<gn_pkg>/BUILD.gn` still defines the GN export behind `<gn_tgt>` so
# we only skip board-unconfigured `@gn_targets` wrappers and never mask deleted exports.
def _gn_export_still_declared(gn_pkg, gn_tgt, raw_ref, base_bazel_text, same_pkg):
    gn_text = read(f"{gn_pkg}/BUILD.gn")
    if not gn_text:
        return False
    code = gn_code(gn_text)
    base_tgt = gn_tgt[:-8] if gn_tgt.endswith(".license") else gn_tgt
    if not base_tgt:
        return True
    has_explicit_export = (
        bool(re.search(r"\bexport_to_bazel\s*=\s*true\b", code))
        and bool(
            re.search(r'\b[A-Za-z_]\w*\(\s*"%s"\s*\)\s*\{' % re.escape(base_tgt), code)
        )
    ) or (
        bool(re.search(r"\bbazel_input_(?:file|directory)\s*\(", code))
        and (
            bool(re.search(r'\bgn_targets_name\s*=\s*"%s"' % re.escape(base_tgt), code))
            or bool(
                re.search(
                    r'\bgenerator\s*=\s*"(?://[^":]+:|:)%s"' % re.escape(base_tgt),
                    code,
                )
            )
        )
    )
    if has_explicit_export:
        return True
    if not (base_bazel_text and raw_ref in base_bazel_text):
        return False
    if not same_pkg:
        return True
    # Allow pre-existing `@gn_targets` refs backed by a custom GN wrapper template
    # whose `export_to_bazel = true` lives in a `.gni`, provided the target still
    # exists in `BUILD.gn` and `export_to_bazel = true` was not removed from it.
    if not re.search(r'\b[A-Za-z_]\w*\(\s*"%s"\s*\)\s*\{' % re.escape(base_tgt), code):
        return False
    base_gn = git_show_text(change_base, f"{gn_pkg}/BUILD.gn") or ""
    if base_gn and re.search(r"\bexport_to_bazel\s*=\s*true\b", gn_code(base_gn)):
        return bool(re.search(r"\bexport_to_bazel\s*=\s*true\b", code))
    return True


# Collect `@gn_targets//...` string literals referenced inside a prebuilt package call.
def _call_gn_targets_refs(call_node):
    refs = []
    for kw in call_node.keywords:
        if kw.arg not in ("archive", "manifest", "files", "applicable_licenses"):
            continue
        for sub in ast.walk(kw.value):
            if isinstance(sub, ast.Constant) and isinstance(sub.value, str):
                m = GN_TARGETS_LABEL_RE.match(sub.value.strip())
                if m:
                    gn_pkg = m.group(1).strip("/")
                    gn_tgt = (m.group(2) or os.path.basename(gn_pkg)).strip()
                    if gn_pkg:
                        refs.append((sub.value.strip(), gn_pkg, gn_tgt))
    return refs


# Exclude `fuchsia_prebuilt_package` / `fuchsia_prebuilt_test_package` targets whose
# `@gn_targets//...` inputs are absent from the active `@gn_targets` override
# repository (e.g. board-specific driver packages not built in the local GN product
# config). This lets `//<dir>:all` analyze and build all migrated Bazel targets.
def unexported_prebuilt_package_exclusions(d, config):
    if config == "host":
        return []
    repo_dir = gn_targets_repo_dir(config)
    if not repo_dir:
        return []
    text = read(f"{d}/BUILD.bazel")
    if not text or "fuchsia_prebuilt_" not in text or "gn_targets" not in text:
        return []
    base_text = git_show_text(change_base, f"{d}/BUILD.bazel") or ""
    try:
        tree = ast.parse(text)
    except SyntaxError:
        return []
    out = []
    seen = set()

    def _add(target):
        lbl = f"-//{d}:{target}"
        if lbl not in seen:
            seen.add(lbl)
            out.append(lbl)

    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        fn = (
            node.func.id
            if isinstance(node.func, ast.Name)
            else (node.func.attr if isinstance(node.func, ast.Attribute) else None)
        )
        if fn not in PREBUILT_PACKAGE_MACROS:
            continue
        kws = {kw.arg: kw.value for kw in node.keywords if kw.arg}
        nm = kws.get("name")
        if not (isinstance(nm, ast.Constant) and isinstance(nm.value, str)):
            continue
        tname = nm.value
        refs = _call_gn_targets_refs(node)
        if not refs:
            continue
        missing_refs = [
            (raw, gn_pkg, gn_tgt)
            for raw, gn_pkg, gn_tgt in refs
            if not _gn_targets_label_present(repo_dir, gn_pkg, gn_tgt)
        ]
        if not missing_refs:
            continue
        if not all(
            _gn_export_still_declared(gn_pkg, gn_tgt, raw, base_text, gn_pkg == d)
            for raw, gn_pkg, gn_tgt in missing_refs
        ):
            continue
        _add(tname)
        _add(f"{tname}_fuchsia_package")
        archive_val = kws.get("archive")
        manifest_val = kws.get("manifest")
        has_archive = archive_val is not None and not (
            isinstance(archive_val, ast.Constant) and archive_val.value is None
        )
        has_manifest = manifest_val is not None and not (
            isinstance(manifest_val, ast.Constant) and manifest_val.value is None
        )
        if has_manifest and not has_archive:
            _add(f"{tname}.far")
    return out


def bazel_target_args(pkg_dirs, config=None):
    pos = [f"//{d}:all" for d in pkg_dirs]
    neg = []
    for d in pkg_dirs:
        for lbl in validate_json_exclusions(d) + unexported_prebuilt_package_exclusions(
            d, config
        ):
            if lbl not in neg:
                neg.append(lbl)
    return (["--"] + pos + neg) if neg else pos


# Pin the @gn_targets repository the way `fx build --fuchsia_platform` / `--host` do.
# Prefer `<build_dir>/build/bazel/tests_json.gn_targets` whenever generated by `fx gen` so
# both target and host Bazel builds/tests can resolve exported `@gn_targets` inputs, falling
# back to `empty_gn_targets` for host builds when `tests_json.gn_targets` is absent.
def gn_targets_override(config):
    repo_dir = gn_targets_repo_dir(config)
    return [f"--override_repository=gn_targets+={repo_dir}"] if repo_dir else []


def fmt_cmd(cmd):
    return shlex.join(["fx"] + cmd[1:])


# `fx lint` and `fx format-code` gained `--include-untracked` (and began skipping
# untracked files by default) in commit 9f069d789fb. Planter runs this script
# from origin/main against checkouts that may predate it, where both commands
# forward unknown flags to shac, which fails with `shac: unknown flag:
# --include-untracked`. Those older commands already include untracked files,
# so pass the flag only if the checkout's devshell command defines it. Grep
# the command sources instead of running `fx <cmd> --help`, which is slow.
def fx_cmd_supports_include_untracked(cmd):
    srcs = (f"tools/devshell/{cmd}", f"tools/devshell/{cmd.replace('-', '_')}.py")
    return any("--include-untracked" in (read(rel) or "") for rel in srcs)


LINT_UNTRACKED_ARGS = ["--include-untracked"] if fx_cmd_supports_include_untracked("lint") else []
FORMAT_CODE_CMD = (
    "fx format-code --include-untracked"
    if fx_cmd_supports_include_untracked("format-code")
    else "fx format-code"
)

steps = [
    ("gn_build", [fx, "build"]),
    ("gn_build_dependents", None),  # Labels are computed once gn_build has regenerated the GN graph.
]
# `fx lint` without file arguments finds and checks all modified files itself;
# `--include-untracked` ensures newly created untracked migration files (such as
# new `BUILD.bazel` files before commit) are checked, and `--fail-level=warning`
# makes `shac check` fail on warnings as well as errors. Checkouts older than
# the `--include-untracked` option already check untracked files by default.
steps.append(("shac_check", [fx, "lint", *LINT_UNTRACKED_ARGS, "--fail-level=warning"]))
# Filter out test_suite-only aggregator packages before running top-level `:all` builds.
fuchsia_bazel_dirs = [
    d for d in bazel_dirs if d in test_bazel_dirs_set and has_non_suite_bazel_targets(d)
]
substantive_host_dirs = [
    d for d in host_dirs if has_non_suite_bazel_targets(d)
]


# Identify host_py_test targets that are the sole failing tests in a remote
# `bazel_test_host` run. `host_py_test()` wraps `@prebuilt_python//:runtime_files`
# via `//build/bazel/rules/python:python_interpreter_as_test_data`, which can
# break stdlib C-extension imports (e.g. `_posixsubprocess`) under `--config=remote`
# RBE materialization while passing locally under `--config=host`.
def _remote_failed_host_py_tests(output, py_targets):
    if not py_targets or not output:
        return []
    clean_out = re.sub(r"\x1b\[[0-9;]*m", "", output)
    if re.search(
        r"\bFAILED TO BUILD\b|\bNO STATUS\b|Build did NOT complete successfully",
        clean_out,
    ):
        return []
    failed_labels = set()
    for pat in (
        r"(?m)^FAIL:\s+(?:@@?)?(//[^\s]+)",
        r"(?m)^(?:@@?)?(//[^\s]+)\s+.*\b(?:FAILED|TIMEOUT|NO STATUS)\b",
    ):
        for lbl in re.findall(pat, clean_out):
            failed_labels.add(lbl)
    if not failed_labels:
        return []
    failed_py = sorted(lbl for lbl in failed_labels if lbl in py_targets)
    failed_other = [lbl for lbl in failed_labels if lbl not in py_targets]
    if not failed_py or failed_other:
        return []
    m_cnt = re.search(
        r"(?m)^Executed \d+ out of \d+ tests?:.*?(\d+) fails?\b",
        clean_out,
    )
    if not m_cnt or int(m_cnt.group(1)) != len(failed_py):
        return []
    return failed_py


# Build Bazel command lines dynamically so `gn_targets_override(...)` reflects any
# `<build_dir>/build/bazel/tests_json.gn_targets` repository created during `gn_build`.
def build_bazel_step_cmd(step_name):
    if step_name == "bazel_build_fuchsia":
        return (
            [fx, "bazel", "build", "--config=fuchsia_platform", "--config=remote", "--noexpand_test_suites"]
            + gn_targets_override("fuchsia_platform")
            + bazel_target_args(fuchsia_bazel_dirs, "fuchsia_platform")
        )
    if step_name == "bazel_build_host":
        return (
            [fx, "bazel", "build", "--config=host", "--config=remote"]
            + gn_targets_override("host")
            + bazel_target_args(substantive_host_dirs, "host")
        )
    if step_name == "bazel_test_host":
        return (
            [fx, "bazel", "test", "--config=host", "--config=remote"]
            + gn_targets_override("host")
            + host_test_targets
        )
    return None

if fuchsia_bazel_dirs:
    steps.append(("bazel_build_fuchsia", build_bazel_step_cmd("bazel_build_fuchsia")))
if substantive_host_dirs:
    steps.append(("bazel_build_host", build_bazel_step_cmd("bazel_build_host")))
if host_test_targets:
    steps.append(("bazel_test_host", build_bazel_step_cmd("bazel_test_host")))
if _all_exported_tests():
    steps.append(("bazel_tests_exported", None))  # Checks <build dir>/tests.json after gn_build.

ERROR_LINE = re.compile(
    r"(^ERROR:|^FAILED:|\berror(\[E\d+\])?:|^error\b|: error\b|/(?:error|warning)\]|^shac: fail:|\(error in\b|"
    r"\bundefined reference\b|no such (target|package)|is not visible|Unable to load|not declared|"
    r"out of sync|drift|differs|--- a/|\+\+\+ b/)",
    re.I,
)
# `<path>:<line>` or `<path>(<line>)`, where <path> starts a token (start of line, after whitespace, a
# quote, or an opening bracket) so log text that merely contains a dotted word is not taken as a location.
LOCATION = re.compile(
    r"(?:-->\s*)?(?:^|(?<=[\s'\"`(\[<>]))"
    r"((?:\.\./\.\./)?[\w./+-]+\.(?:rs|cc|h|c|gn|gni|bazel|bzl|cml|fidl|json5?|md|py|go|star|sh|txt))"
    r"(?::|\()(\d+)\)?",
    re.M,
)
BUILD_FILE_LOCATION = re.compile(r"((?:\.\./\.\./)?[\w./+-]*(?:BUILD\.gn|BUILD\.bazel|\.gni|\.bzl)):(\d+)")
# Shac findings: `[<check>/error] <path>(<line>): ...` or `[<check>/warning] <path>: ...`,
# and commit findings `[<check>/warning] Commit <sha>(<line>): ...`.
SHAC_FILE_LOCATION = re.compile(r"\[[\w_-]+/(?:error|warning)\]\s+(?!Commit\s+[0-9a-f]{7,40}(?:\(\d+\))?:)([\w./+-]+)(?:\((\d+)\))?:")
SHAC_COMMIT_LOCATION = re.compile(r"\[[\w_-]+/(?:error|warning)\]\s+Commit\s+([0-9a-f]{7,40})(?:\((\d+)\))?:")
SHAC_FINDING = re.compile(
    r"^\[([\w_-]+)/(notice|warning|error)\]\s+"
    r"(?:Commit\s+([0-9a-f]{7,40})|([\w./+-]+))(?:\((\d+)\))?:\s*([^\n]*)",
    re.M,
)
_FX_LINT_CALLED_PROCESS_TRACEBACK = re.compile(
    r"\n*Traceback \(most recent call last\):\n"
    r'  File "[^"]*tools/devshell/lint\.py"[\s\S]*?'
    r"^subprocess\.CalledProcessError:[^\n]*\n?",
    re.M,
)


def summarize(output, location=LOCATION):
    lines = output.splitlines()
    picked = []
    for i, line in enumerate(lines):
        if ERROR_LINE.search(line):
            for j in range(max(0, i - 1), min(len(lines), i + 4)):
                if not picked or picked[-1] < j:
                    picked.append(j)
    raw_text = "\n".join(lines[j] for j in picked) if picked else "\n".join(lines[-40:])
    text = raw_text[:6000] + "\n... (truncated)" if len(raw_text) > 6000 else raw_text
    file, line = "", 0
    if location is SHAC_FILE_LOCATION:
        cur_head = (git_lines(["rev-parse", "HEAD"]) or [""])[0]
        cur_base = (git_lines(["rev-parse", "--verify", f"{change_base}^{{commit}}"]) or [""])[0]
        is_task_head = bool(
            cur_head
            and cur_base
            and cur_head != cur_base
            and not worktree_dirty_vs_head
            and (not uploaded_commit_env or cur_head != uploaded_commit_env)
        )
        first_shac = None
        for m in SHAC_FINDING.finditer(raw_text):
            if m.group(2) not in ("warning", "error"):
                continue
            c_sha, f_raw, ln_str, msg_text = m.group(3), m.group(4), m.group(5), m.group(6) or ""
            if c_sha:
                is_rel = is_task_head and cur_head.startswith(c_sha)
                cand_f, cand_ln = ("COMMIT_MSG" if is_rel else ""), int(ln_str or 0)
            else:
                cand_f = _shac_output_path_to_workspace(f_raw)
                cand_ln = int(ln_str or 0)
                norm_f = os.path.normpath(cand_f)
                in_chg = _shac_finding_in_change(norm_f, msg_text)
                is_rel = in_chg and not (
                    m.group(2) == "warning" and _is_unchanged_preexisting_warning(norm_f, cand_ln)
                )
            if first_shac is None:
                first_shac = (cand_f, cand_ln)
            if is_rel:
                if m.end() > 6000:
                    snippet_start = max(0, raw_text.rfind("\n", 0, m.start()) + 1)
                    text = text + "\n" + raw_text[snippet_start : snippet_start + 1000]
                return text, cand_f, cand_ln
        if first_shac is not None:
            return text, first_shac[0], first_shac[1]
    m = location.search(text) or SHAC_FILE_LOCATION.search(text)
    if m:
        file = m.group(1).replace("../../", "", 1)
        if file.startswith(workdir + "/"):
            file = file[len(workdir) + 1:]
        line = int(m.group(2) or 0)
    else:
        cm = SHAC_COMMIT_LOCATION.search(text)
        if cm:
            file, line = "COMMIT_MSG", int(cm.group(2) or 0)
    return text, file, line


REMEDIATION = {
    "gn_build": "Fix the BUILD.bazel/BUILD.gn so the GN build passes (renamed/removed labels that dependents still use, "
                "missing deps, attribute drift), then re-run `fx bazel2gn -d <dir>` and `fx build`. Never edit sources to make it pass.",
    "gn_build_dependents": "A GN target that the default `fx build` does not build failed: a test or binary of a changed "
                           "package, or a GN dependent in another package. Undefined symbols at link time (e.g. `operator "
                           "new`/`operator delete` from C++ code linked into a Rust test) or missing configs mean the "
                           "migration changed a GN dependency label or edge kind: a GN-only wrapper (e.g. a `*_static` "
                           "target carrying link settings) replaced by the target it wraps, or a `public_deps` edge turned "
                           "into `deps`. Restore the original labels and edge kinds in the migrated packages (see the "
                           "`gn_dep_parity` findings and \"Keep Every GN Dependency Label and Edge Kind\" in the coder "
                           "instructions), re-run `fx bazel2gn -d <dir>` and `fx build <failing label>`. Never edit sources "
                           "or the dependents' BUILD files to make it pass.",
    "shac_check": "Fix the `fx lint` (`shac check`) findings above: if BUILD.gn is out of sync with BUILD.bazel (`verify_bazel2gn`), "
                  "run `fx bazel2gn -d <dir>` for every dual-build directory you touched (never hand-edit below the "
                  f"BAZEL2GN SENTINEL); if a build or manifest file is unformatted, format it (`{FORMAT_CODE_CMD}`); if "
                  "`third_party_readme_update` failed on build-only `third_party/` edits, add "
                  "`Skip-Readme-Check: No version change, Bazel build files only.` to the contiguous commit footer "
                  "block (do not edit `README.fuchsia`); then re-run this check.",
    "bazel_build_fuchsia": (
        "Fix BUILD.bazel so the `bazel_build_fuchsia` command passes. Never edit `.rs`/`.cc`/`.h` "
        "source files; if an unreferenced unit test from a GN template fails due to pre-existing "
        "bitrot, omit that unit test target in BUILD.bazel with a `# TODO` comment and note it "
        "in the commit message. Do not sweep cross-area or general-purpose dependencies into "
        "this CL (see //build/beads/references/migration/scoping_changelists.md)."
    ),
    "bazel_build_host": (
        "Fix BUILD.bazel so the `bazel_build_host` command passes. Never edit `.rs`/`.cc`/`.h` "
        "source files; if an unreferenced unit test from a GN `with_unit_tests = true` target "
        "(whose package `group(\"tests\")` was never wired into any parent/ancestor `BUILD.gn`) "
        "fails to compile due to pre-existing bitrot, omit that unit test target in BUILD.bazel "
        "(and remove any unreachable `bazel_test_suite` / `group(\"tests\")` in BUILD.gn) with "
        "a `# TODO` comment and note it in the commit message. If a non-test target has "
        "unconditional Fuchsia-only dependencies and cannot build on host, add "
        "`target_compatible_with = [\"@platforms//os:fuchsia\"]` with a `# Needs reviewer "
        "attention (target_compatible_with):` comment above the target and explain it in the "
        "commit message body."
    ),
    "bazel_test_host": (
        "A Bazel host test in the migrated package fails, so it "
        "would fail on infra too. Fix its BUILD.bazel attributes (deps, data/test_data, "
        "test_args, lint/rustc flags) to match what GN ran on host. If the unit test was never "
        "wired into any parent/ancestor `BUILD.gn` `tests` group and fails to compile due to "
        "pre-existing bitrot, omit the unit test target with a `# TODO` comment and note it in "
        "the commit message. "
        "If GN only ran it on Fuchsia, package it as an `fx_test` / `fx_unittest_package` instead."
    ),
}

findings = []
head_sha = (git_lines(["rev-parse", "HEAD"]) or [""])[0]
base_sha = (git_lines(["rev-parse", "--verify", f"{change_base}^{{commit}}"]) or [""])[0]
head_is_upstream = _is_upstream_commit(head_sha)
uploaded_commit_env = os.environ.get("PLANTER_UPLOADED_COMMIT", "").strip()
worktree_dirty_vs_head = bool(
    git_ws_lines(["diff", "--name-only", "HEAD", "--"])
    or [u for u in git_ws_lines(["ls-files", "--others", "--exclude-standard"]) if any(u == d or u.startswith(d + "/") for d in dirs)]
)
# Verify HEAD belongs to this task (not a stacked prerequisite commit for another
# package) before validating HEAD's commit message `Test:` footers.
def _is_task_local_head_commit(h_sha, uploaded_env):
    if not h_sha:
        return False
    if not target_dirs:
        return True
    if uploaded_env:
        up_sha = (
            git_lines(["rev-parse", "--verify", f"{uploaded_env}^{{commit}}"])
            or [""]
        )[0]
        if up_sha and up_sha == h_sha:
            return True
    eff_tdirs = list(target_dirs)
    for td in target_dirs:
        if td.startswith("build/secondary/"):
            sec = td[len("build/secondary/") :].strip("/")
            if sec and sec not in eff_tdirs:
                eff_tdirs.append(sec)
    head_files = git_ws_lines(["diff-tree", "--no-commit-id", "--name-only", "-r", h_sha])
    return any(
        f == td or f.startswith(td + "/") for td in eff_tdirs for f in head_files
    )


head_subj = (git_lines(["log", "-1", "--format=%s", "HEAD"]) or [""])[0]
has_local_commit = bool(
    changed
    and not head_is_upstream
    and _is_task_local_head_commit(head_sha, uploaded_commit_env)
    and ((head_sha and base_sha and head_sha != base_sha) or "[bazel_migration]" in head_subj)
)
if has_local_commit and not worktree_dirty_vs_head:
    toolchains_map, _ = load_toolchains()
    tests_json_targets = None
    build_dir_rel = (read(".fx-build-dir") or "").strip()
    if build_dir_rel:
        try:
            with open(os.path.join(workdir, build_dir_rel, "tests.json")) as f:
                tj_data = json.load(f)
            if isinstance(tj_data, list):
                tests_json_targets = set()
                for entry in tj_data:
                    t_obj = entry.get("test", {}) if isinstance(entry, dict) else {}
                    for k in ("label", "source_label", "name", "package_url"):
                        val = t_obj.get(k)
                        if isinstance(val, str) and val.strip():
                            tests_json_targets.add(re.sub(r"^@@?//", "//", val.strip()).split("(", 1)[0])
        except (OSError, ValueError):
            tests_json_targets = None
    commit_msg = "\n".join(git_lines(["log", "-1", "--format=%B", "HEAD"]))
    # Build the `test` host tool if a commit `Test:` footer runs `fx test` and a cached
    # or target-scoped build left `<build dir>/host_*/test` unbuilt on disk.
    if (
        not skip_build
        and not dry_run
        and re.search(r"(?m)^\s*Test\s*:.*\bfx\s+(?:-t\s+\S+\s+)?test\b", commit_msg)
    ):
        missing_tool = missing_fx_test_tool()
        if missing_tool is not None and workspace_write_probe_error() is None:
            try:
                subprocess.run(
                    [fx, "build", missing_tool[1]],
                    cwd=workdir,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=timeout,
                )
            except subprocess.TimeoutExpired:
                pass
    test_footer_lines = []
    for m_line in commit_msg.splitlines():
        tm = re.match(r"^\s*Test\s*:\s*(.+)$", m_line, re.I)
        if not tm:
            continue
        test_footer_lines.append(m_line.strip())
        test_cmd = tm.group(1).strip()
        if re.match(r"^(?:fx|ffx|bazel)\b", test_cmd):
            syntax_proc = subprocess.run(
                ["bash", "-n", "-c", test_cmd],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
            if syntax_proc.returncode != 0:
                err_detail = " ".join(syntax_proc.stdout.strip().splitlines()) or f"exit status {syntax_proc.returncode}"
                findings.append({
                    "source": "build_verification",
                    "category": "malformed_test_footer_command",
                    "severity": "ERROR",
                    "file": "",
                    "line": 0,
                    "message": (
                        f"Commit `Test:` footer `{m_line.strip()}` has a bash syntax error ({err_detail}). "
                        "Planter's test_verifier runs `Test:` commands via `bash -c`, so unquoted parentheses "
                        "in GN toolchain labels like `//pkg:target(//build/toolchain:...)` fail."
                    ),
                    "remediation": (
                        "Quote any GN label containing toolchain parentheses in the commit `Test:` footer and "
                        "`CoderReport.test_footers` (e.g. `fx build '//pkg:target(//build/toolchain:...)'`), or copy "
                        "the exact quoted `fx build` command from `PLANTER_BUILD_DRY_RUN=1 run_checks.sh --only "
                        "build_verification` (never its `fx bazel build ... :all` command: commit_message_format "
                        "rejects `:all` and labels without `@` in `Test:` footers)."
                    ),
                })
        # Check that `fx build` footers only pass GN labels configured in the active toolchain
        # (unqualified host-only targets fail `fx gn desc` in the default Fuchsia toolchain).
        if toolchains_map is not None and re.search(r"\bfx\s+build\b", test_cmd):
            has_host_flag = bool(re.search(r"(?:^|\s)--host(?=\s|$)", test_cmd))
            bad_lbls = []
            for lbl in re.findall(r"//[^\s,;\"'`]+", m_line):
                base_lbl = lbl.split("(", 1)[0]
                known_keys = toolchains_map.get(base_lbl, [])
                is_configured = (
                    any("host" in k for k in known_keys)
                    if (has_host_flag and "(" not in lbl)
                    else (lbl in known_keys)
                )
                if not is_configured:
                    bad_lbls.append(lbl)
            if bad_lbls:
                findings.append({
                    "source": "build_verification",
                    "category": "unconfigured_test_footer_label",
                    "severity": "ERROR",
                    "file": "",
                    "line": 0,
                    "message": (
                        f"Commit `Test:` footer `{m_line.strip()}` passes GN label(s) not in the "
                        "configured default-toolchain GN graph (<build dir>/ninja_outputs.json): "
                        f"{' '.join(bad_lbls)}. `fx build` and `test_verifier` (`fx gn desc`) "
                        "fail on host-only or unconfigured labels without a configured toolchain."
                    ),
                    "remediation": (
                        "Replace `fx build` in the commit `Test:` footer and "
                        "`CoderReport.test_footers` with `fx bazel build --config=host "
                        "@//<dir>:<target>` (for host-only targets such as `ffx_plugin`, "
                        "`ffx_tool`, `*_host_tool`, or `HOST_OS_CONSTRAINTS`) or "
                        "`fx bazel build --config=fuchsia_platform @//<dir>:<target>` (for "
                        "Fuchsia targets). Using `fx bazel build` here supersedes generic "
                        "`fx build //<dir>:<target>` task-prompt instructions and is NOT a "
                        "`machinery_conflict` (never report it in `disputed_findings`)."
                    ),
                })
        # Check that fx test footers reference leaf test targets or test packages
        # rather than GN group("tests") (:tests), bazel_test_suite wrappers, or
        # non-test library targets, and verify that when <build dir>/tests.json is
        # non-empty the target is actually present in <build dir>/tests.json so
        # Planter's test_verifier (`fx test --dry`) does not fail.
        def is_structural_fx_test_label(lbl):
            pkg_d, sep, t_name = lbl[2:].partition(":")
            pkg_d = pkg_d.strip("/")
            gn_txt = gn_code(read(f"{pkg_d}/BUILD.gn") or "")
            bz_txt = gn_code(read(f"{pkg_d}/BUILD.bazel") or "")
            if sep:
                if t_name == "tests" and re.search(r'\bgroup\(\s*"tests"\s*\)', gn_txt):
                    return False
                if re.search(r'\bbazel_test_suite\(\s*"' + re.escape(t_name) + r'"\s*\)', gn_txt):
                    return False
            bz_test_re = (
                r"\b(?:fx_bootfs_test|fx_unittest_package|fx_unittest_component|"
                r"fx_test|fx_test_package|emulator_go_test|ffx_e2e_test|"
                r"host_rustc_test|wrap_host_rust_test|host_go_test|host_py_test|host_test|"
                r"host_cc_test|host_shac_test|golden_test|python_mobly_test|"
                r"rustc_test|go_test|cc_test|test_suite)\s*\("
            )
            gn_test_re = (
                r"\b(?:fuchsia_unittest_package|fuchsia_test_package|fuchsia_test|"
                r"fuchsia_unittest_component|fuchsia_test_component|rustc_test|go_test|"
                r"test|python_host_test|python_mobly_test|host_test)\s*\("
            )
            if not sep:
                return bool(
                    re.search(bz_test_re, bz_txt)
                    or re.search(gn_test_re, gn_txt)
                    or re.search(r"\bbazel_test_suite\s*\(", gn_txt)
                    or re.search(r"\bwith_(?:host_)?unit_tests\b", bz_txt)
                    or UNIT_TESTS.search(gn_txt)
                )
            full_lbl = f"//{pkg_d}:{t_name}"
            if (
                full_lbl in _all_exported_tests()
                or re.search(r'"' + re.escape(full_lbl) + r'"', gn_txt)
            ):
                return True
            # Parse top-level BUILD.bazel rule calls via AST so single-line calls
            # (such as package(...) or exports_files(...)) do not swallow the next
            # multi-line test target block under regex scanning.
            try:
                bz_tree = ast.parse(bz_txt)
            except SyntaxError:
                bz_tree = None
            if bz_tree is not None:
                for stmt in bz_tree.body:
                    if not isinstance(stmt, ast.Expr) or not isinstance(stmt.value, ast.Call):
                        continue
                    call = stmt.value
                    rule_fn = (
                        call.func.id
                        if isinstance(call.func, ast.Name)
                        else (call.func.attr if isinstance(call.func, ast.Attribute) else "")
                    )
                    if not rule_fn:
                        continue
                    c_name = None
                    has_unit_tests = False
                    for kw in call.keywords:
                        if (
                            kw.arg == "name"
                            and isinstance(kw.value, ast.Constant)
                            and isinstance(kw.value.value, str)
                        ):
                            c_name = kw.value.value
                        elif kw.arg in ("with_unit_tests", "with_host_unit_tests"):
                            if not (
                                isinstance(kw.value, ast.Constant) and kw.value.value is False
                            ):
                                has_unit_tests = True
                    if not c_name:
                        continue
                    if c_name == t_name and re.match(bz_test_re, rule_fn + "("):
                        return True
                    if t_name == f"{c_name}_test" and has_unit_tests:
                        return True
            for m in re.finditer(r"\b([A-Za-z_]\w*)\s*\((.*?)\n\)", bz_txt, re.S):
                rule_fn, blk = m.group(1), m.group(2)
                nm = re.search(r'\bname\s*=\s*"([^"]+)"', blk)
                if not nm:
                    continue
                if nm.group(1) == t_name and re.match(bz_test_re, rule_fn + "("):
                    return True
                if (
                    t_name == f"{nm.group(1)}_test"
                    and re.search(r"\bwith_(?:host_)?unit_tests\b", blk)
                ):
                    return True
            for b_name, (tmpl, body) in gn_blocks(gn_txt).items():
                if b_name == t_name and re.match(gn_test_re, tmpl + "("):
                    return True
                if t_name == f"{b_name}_test" and tmpl.startswith("rustc_") and UNIT_TESTS.search(body):
                    return True
            return False

        def is_in_tests_json(lbl, tj_targets):
            if not tj_targets:
                return True
            _, sep, _ = lbl[2:].partition(":")
            return bool(
                lbl in tj_targets
                or any(t == lbl or (not sep and t.startswith(lbl + ":")) for t in tj_targets)
            )

        def is_e2e_device_host_test_label(lbl):
            pkg_d, sep, t_name = lbl[2:].partition(":")
            pkg_d = pkg_d.strip("/")
            if not sep:
                t_name = os.path.basename(pkg_d)
            bz_src = read(f"{pkg_d}/BUILD.bazel") or ""
            try:
                bz_tree = ast.parse(bz_src)
            except SyntaxError:
                bz_tree = None
            if bz_tree is not None:
                for stmt in bz_tree.body:
                    if not isinstance(stmt, ast.Expr) or not isinstance(stmt.value, ast.Call):
                        continue
                    call = stmt.value
                    rule_fn = (
                        call.func.id
                        if isinstance(call.func, ast.Name)
                        else (call.func.attr if isinstance(call.func, ast.Attribute) else "")
                    )
                    if rule_fn not in BAZEL_HOST_TEST_RULES:
                        continue
                    kws = {kw.arg: kw.value for kw in call.keywords if kw.arg}
                    nm_v = kws.get("name")
                    if not (isinstance(nm_v, ast.Constant) and nm_v.value == t_name):
                        continue
                    if rule_fn == "python_mobly_test":
                        return True
                    # `fx test --dry` without `--e2e` rejects host tests that
                    # run against a device (`device_type` in environments /
                    # `expects_ssh = True`). Self-booting emulator tests like
                    # `emulator_go_test` run on Linux host dims without `--e2e`.
                    if _pcl and _pcl.bazel_ast_has_device_environments(
                        kws.get("environments")
                    ):
                        return True
            gn_txt = gn_code(read(f"{pkg_d}/BUILD.gn") or "")
            return bool(
                re.search(
                    r'\bpython_mobly_test\(\s*"' + re.escape(t_name) + r'"\s*\)',
                    gn_txt,
                )
            )

        if re.search(r"\bfx\s+(?:-t\s+\S+\s+)?test\b", test_cmd):
            missing_tool = missing_fx_test_tool()
            if missing_tool is not None:
                tool_rel, tool_lbl = missing_tool
                findings.append({
                    "source": "build_verification",
                    "category": "unbuilt_fx_test_tool",
                    "severity": "ERROR",
                    "file": "COMMIT_MSG",
                    "line": 0,
                    "message": (
                        f"Commit `Test:` footer `{m_line.strip()}` runs `fx test`, "
                        f"but the `test` host tool (`{tool_rel}`) has not been built, "
                        "so Planter's `test_verifier` (`fx test --dry`) fails with "
                        "`missing_fx_test_target` (`Tool \"test\" is required by this "
                        "command and has not been built`)."
                    ),
                    "remediation": (
                        "Replace `Test: fx test ...` in the commit message and "
                        "`CoderReport.test_footers` with "
                        "`Test: fx bazel build --config=fuchsia_platform @//<dir>:<test>` "
                        "(for device tests) or `Test: fx bazel test --config=host "
                        "@//<dir>:<test>` (for host tests), or build the `fx test` host "
                        f"tool first with `fx build '{tool_lbl}'`."
                    ),
                })
            fx_test_lbls = [
                re.sub(r"^@@?//", "//", lbl).split("(", 1)[0]
                for lbl in re.findall(r"(?<![:\w])@?//[^\s,;\"'`]+", test_cmd)
            ]
            has_e2e_flag = bool(re.search(r"(?:^|\s)--e2e(?:\s|$)", test_cmd))
            e2e_lbls = [lbl for lbl in fx_test_lbls if is_e2e_device_host_test_label(lbl)]
            if has_e2e_flag or e2e_lbls:
                findings.append({
                    "source": "build_verification",
                    "category": "e2e_fx_test_footer_unsupported",
                    "severity": "ERROR",
                    "file": "COMMIT_MSG",
                    "line": 0,
                    "message": (
                        f"Commit `Test:` footer `{m_line.strip()}` runs `fx test` on an E2E "
                        "device host test (`python_mobly_test` / device-env `host_test` / `--e2e`), "
                        "but Planter's `test_verifier` invokes `fx test --dry` without `--e2e` "
                        "and fails with `missing_fx_test_target`."
                    ),
                    "remediation": (
                        "Remove `Test: fx test ...` from the commit message and "
                        "`CoderReport.test_footers` and use `Test: fx bazel build --config=host "
                        "@//<dir>:<test>` instead (verifying the build with `fx bazel build "
                        "--config=host @//<dir>:<test>`)."
                    ),
                })
                continue
            non_test_lbls = [
                lbl for lbl in fx_test_lbls if not is_structural_fx_test_label(lbl)
            ]
            unconfigured_lbls = [
                lbl for lbl in fx_test_lbls
                if lbl not in non_test_lbls and not is_in_tests_json(lbl, tests_json_targets)
            ]
            if non_test_lbls:
                findings.append({
                    "source": "build_verification",
                    "category": "unconfigured_fx_test_footer_label",
                    "severity": "ERROR",
                    "file": "",
                    "line": 0,
                    "message": (
                        f"Commit `Test:` footer `{m_line.strip()}` passes non-test or "
                        f"aggregator target(s) to `fx test`: {' '.join(non_test_lbls)}. "
                        "`fx test` requires a leaf test target (selected by a "
                        "`bazel_test_suite` pattern or defined as a test rule in "
                        "`BUILD.bazel`/`BUILD.gn`) or a package directory with tests, "
                        "never a GN `group(\"tests\")` (`:tests`), `bazel_test_suite` "
                        "wrapper, or library target."
                    ),
                    "remediation": (
                        "Replace the `Test: fx test ...` footer with "
                        "`Test: fx bazel test --config=host @//<dir>:<test>` (for host tests) or "
                        "`Test: fx bazel build --config=fuchsia_platform @//<dir>:<test>` (for device tests), "
                        "or pass a leaf test target present in `<build dir>/tests.json`."
                    ),
                })
            if unconfigured_lbls:
                def _matches_exported(lbl, bucket):
                    return any(
                        t == lbl or (":" not in lbl and t.startswith(lbl + ":"))
                        for t in bucket
                    )

                has_unconf_build_only = any(
                    _matches_exported(lbl, exported_tests["host_build_only"])
                    for lbl in unconfigured_lbls
                )
                if has_unconf_build_only:
                    unconf_cmds = []
                    if any(
                        _matches_exported(lbl, exported_tests["host"])
                        for lbl in unconfigured_lbls
                    ):
                        unconf_cmds.append(
                            "`Test: fx bazel test --config=host @//<dir>:<test>` (for host tests)"
                        )
                    unconf_cmds.append(
                        "`Test: fx bazel build --config=host @//<dir>:<test>` "
                        "(for E2E, assembly, or custom-environment host tests)"
                    )
                    if any(
                        _matches_exported(lbl, exported_tests["device"])
                        for lbl in unconfigured_lbls
                    ):
                        unconf_cmds.append(
                            "`Test: fx bazel build --config=fuchsia_platform @//<dir>:<test>` "
                            "(for device tests like `fx_test` / `fx_unittest_package`)"
                        )
                    unconf_cmd_hint = (
                        " or ".join(unconf_cmds)
                        if len(unconf_cmds) <= 2
                        else (", ".join(unconf_cmds[:-1]) + ", or " + unconf_cmds[-1])
                    )
                else:
                    unconf_cmd_hint = (
                        "`Test: fx bazel test --config=host @//<dir>:<test>` (for host tests) or "
                        "`Test: fx bazel build --config=fuchsia_platform @//<dir>:<test>` "
                        "(for device tests like `fx_test` / `fx_unittest_package`)"
                    )
                findings.append({
                    "source": "build_verification",
                    "category": "unconfigured_fx_test_footer_label",
                    "severity": "ERROR",
                    "file": "",
                    "line": 0,
                    "message": (
                        f"Commit `Test:` footer `{m_line.strip()}` passes target(s) to `fx test` "
                        f"that are not in the configured `<build dir>/tests.json`: {' '.join(unconfigured_lbls)}. "
                        "When `<build dir>/tests.json` is non-empty (configured for a different area's tests in `args.gn`), "
                        "Planter's `test_verifier` runs `fx test --dry` and fails with `missing_fx_test_target` on any "
                        "`fx test` label or package path outside `<build dir>/tests.json`."
                    ),
                    "remediation": (
                        "Do NOT use `Test: fx test ...` when the target is not in `<build dir>/tests.json`. "
                        f"Amend the commit `Test:` footer and `CoderReport.test_footers` to use {unconf_cmd_hint}. "
                        "Using `fx bazel test|build` when `<build dir>/tests.json` omits the target "
                        "is the required convention, not a `machinery_conflict` (do not report it in `disputed_findings`)."
                    ),
                })
    # Cap build/test `Test:` lines only. The trailing shac/bazel2gn verification line
    # (`fx lint`, `shac check`, `verify_bazel2gn`, `fx bazel2gn`) is excluded: its form is
    # owned by commit_message_format's test_footer_bazel2gn_form, and upload may re-add or
    # strip it, so counting it here made the cap contradict one `fx test` per test target.
    build_test_footer_lines = [
        l for l in test_footer_lines
        if not re.search(r"\bfx\s+lint\b|\bshac\s+check\b|verify_bazel2gn|\bfx bazel2gn\b", l)
    ]
    if len(build_test_footer_lines) > 3:
        findings.append({
            "source": "build_verification",
            "category": "too_many_test_footer_lines",
            "severity": "ERROR",
            "file": "COMMIT_MSG",
            "line": 0,
            "message": (
                f"Commit message has {len(build_test_footer_lines)} build/test `Test:` footer lines "
                "(at most 3 allowed, not counting the trailing `fx lint` line). Per-package "
                "incremental build or query lines clutter the commit message."
            ),
            "remediation": (
                "Consolidate the build/test `Test:` footers (and `CoderReport.test_footers`) to at "
                "most 3 lines, e.g. one `fx test //<dir>:<test>` per migrated test target, or one "
                "`fx bazel test|build --config=fuchsia_platform @//<dir>:<test>` line covering them "
                "plus one `fx bazel test --config=host @//<dir>:<host test>` line; keep a single "
                "`fx lint` last and drop any extra shac/bazel2gn line. Remove redundant per-package "
                "`fx build` / `fx bazel build` / `fx bazel query` lines."
            ),
        })

STEP_BLOCKING = ("ERROR", "WARNING")
BUILD_FILE_NAMES = {"BUILD.bazel", "BUILD", "BUILD.gn", "MODULE.bazel"}
BUILD_FILE_EXTS = (".bazel", ".bzl", ".gn", ".gni")


def _subrepo_dirs():
    subrepos = []
    seen_real = {os.path.realpath(workdir)}
    if os.path.realpath(git_root) not in seen_real and os.path.exists(os.path.join(git_root, ".git")):
        subrepos.append(git_root)
        seen_real.add(os.path.realpath(git_root))
    vg = os.path.join(workdir, "vendor", "google")
    if os.path.exists(os.path.join(vg, ".git")) and os.path.realpath(vg) not in seen_real:
        subrepos.append(vg)
        seen_real.add(os.path.realpath(vg))
    for d in dirs:
        abs_d = os.path.join(workdir, d)
        if not os.path.isdir(abs_d):
            continue
        try:
            top = subprocess.check_output(
                ["git", "-C", abs_d, "rev-parse", "--show-toplevel"],
                stderr=subprocess.DEVNULL, text=True,
            ).strip()
            if top and os.path.realpath(top) not in seen_real:
                subrepos.append(top)
                seen_real.add(os.path.realpath(top))
        except Exception:
            pass
    return subrepos


def _subrepos_clean_since_upload():
    repos_to_check = list(_subrepo_dirs())
    if os.path.realpath(git_root) != os.path.realpath(workdir) and os.path.exists(os.path.join(workdir, ".git")):
        repos_to_check.append(workdir)
    for sr in repos_to_check:
        try:
            diff_sr = subprocess.check_output(
                ["git", "-C", sr, "diff", "--name-only", "HEAD", "--"],
                stderr=subprocess.DEVNULL, text=True,
            ).strip()
            if diff_sr:
                return False
            untracked_sr = [
                u.strip() for u in subprocess.check_output(
                    ["git", "-C", sr, "ls-files", "--others", "--exclude-standard"],
                    stderr=subprocess.DEVNULL, text=True,
                ).splitlines() if u.strip()
            ]
            if any(
                os.path.basename(u) in BUILD_FILE_NAMES or u.endswith(BUILD_FILE_EXTS)
                for u in untracked_sr
            ):
                return False
        except Exception:
            return False
    return True


# Check whether the host `bazel2gn` binary executed by `shac check` (`<build dir>/host_*/bazel2gn`)
# is missing or older than `//build/tools/bazel2gn` sources or `bazel-bin/.../bazel2gn`.
def _bazel2gn_host_tool_stale():
    build_dir = (read(".fx-build-dir") or "").strip()
    if not build_dir:
        return False
    host_bins = [
        os.path.join(workdir, build_dir, "host_x64", "bazel2gn"),
        os.path.join(workdir, build_dir, "host_arm64", "bazel2gn"),
    ]
    existing_hosts = [p for p in host_bins if os.path.isfile(p)]
    if not existing_hosts:
        return True
    host_mtime = max(os.path.getmtime(p) for p in existing_hosts)
    b2gn_src_dir = os.path.join(workdir, "build", "tools", "bazel2gn")
    if os.path.isdir(b2gn_src_dir):
        for root, _, files in os.walk(b2gn_src_dir):
            for fn in files:
                if fn.endswith((".go", ".json", ".gni", ".bzl", ".bazel")):
                    try:
                        if os.path.getmtime(os.path.join(root, fn)) > host_mtime:
                            return True
                    except OSError:
                        pass
    bazel_bin = os.path.join(
        workdir,
        build_dir,
        "gen",
        "build",
        "bazel",
        "workspace",
        "bazel-bin",
        "build",
        "tools",
        "bazel2gn",
        "bazel2gn_",
        "bazel2gn",
    )
    try:
        if os.path.isfile(bazel_bin) and os.path.getmtime(bazel_bin) > host_mtime:
            return True
    except OSError:
        pass
    return False


uploaded_commit = os.environ.get("PLANTER_UPLOADED_COMMIT", "").strip()
if uploaded_commit and not dry_run and os.environ.get("PLANTER_BUILD_NO_REUSE", "").strip() in ("", "0"):
    try:
        up_tree = subprocess.check_output(
            ["git", "-C", git_root, "rev-parse", f"{uploaded_commit}^{{tree}}"],
            stderr=subprocess.DEVNULL, text=True,
        ).strip()
        head_tree = subprocess.check_output(
            ["git", "-C", git_root, "rev-parse", "HEAD^{tree}"],
            stderr=subprocess.DEVNULL, text=True,
        ).strip()
    except Exception:
        up_tree, head_tree = "", ""
    diff_worktree = git_ws_lines(["diff", "--name-only", "HEAD", "--"])
    untracked_in_dirs = [
        u for u in git_ws_lines(["ls-files", "--others", "--exclude-standard"])
        if any(u == d or u.startswith(d + "/") for d in dirs)
        or os.path.basename(u) in BUILD_FILE_NAMES
        or u.endswith(BUILD_FILE_EXTS)
    ]
    if (
        up_tree
        and up_tree == head_tree
        and not diff_worktree
        and not untracked_in_dirs
        and _subrepos_clean_since_upload()
        and not _bazel2gn_host_tool_stale()
    ):
        findings.append({
            "source": "build_verification",
            "category": "build_reused",
            "severity": "INFO",
            "message": f"No files changed since uploaded patchset ({uploaded_commit[:12]}); only commit message Test: footers were verified.",
        })
        print(json.dumps(findings, indent=2))
        sys.exit(0)

# Check whether `prebuilt/tools/shac/shac` is older than `min_shac_version` in
# `shac.textproto`, or whether `prebuilt/tools/jiri/jiri` (required by Bazel
# `cipd_prebuilt_*` rules) is missing, and refresh them in place from the CIPD
# versions pinned in `manifests/jiri.lock` or `manifests/prebuilts`.
def _parse_semver_tuple(raw_ver):
    m = re.search(r"(\d+)\.(\d+)\.(\d+)", raw_ver or "")
    return (int(m.group(1)), int(m.group(2)), int(m.group(3))) if m else None


def _read_pinned_cipd_version(cipd_pkg, manifest_pkg_prefix):
    lock_txt = read("manifests/jiri.lock") or ""
    if lock_txt:
        try:
            for entry in json.loads(lock_txt):
                if isinstance(entry, dict) and entry.get("package") == cipd_pkg:
                    ver = str(entry.get("version", "")).strip()
                    if ver:
                        return ver
        except Exception:
            pass
    prebuilts_txt = read("manifests/prebuilts") or ""
    m = re.search(
        r'name="'
        + re.escape(manifest_pkg_prefix)
        + r'/\$\{platform\}"[\s\S]{0,300}?version="([^"]+)"',
        prebuilts_txt,
    )
    return m.group(1).strip() if m else ""


def _export_cipd_binary(
    cipd_pkg, pinned_ver, exported_name, dest_dir, dest_name, create_dir=False
):
    if not pinned_ver:
        return
    cipd_bin = os.path.join(workdir, ".jiri_root", "bin", "cipd")
    if not os.path.isfile(cipd_bin):
        cipd_bin = shutil.which("cipd") or ""
    if not cipd_bin:
        return
    if create_dir:
        if not os.path.isdir(os.path.dirname(dest_dir)):
            return
    elif not os.path.isdir(dest_dir):
        return
    tmp_dir = None
    tmp_bin = None
    try:
        tmp_dir = tempfile.mkdtemp(prefix=f"planter-cipd-{dest_name}-")
        subprocess.run(
            [cipd_bin, "export", "-root", tmp_dir, "-ensure-file", "-"],
            input=f"{cipd_pkg} {pinned_ver}\n",
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=60,
            check=True,
        )
        exported_bin = os.path.join(tmp_dir, exported_name)
        if not os.path.isfile(exported_bin):
            return
        if create_dir:
            os.makedirs(dest_dir, exist_ok=True)
        fd, tmp_bin = tempfile.mkstemp(dir=dest_dir, prefix=f".{dest_name}-prebuilt.")
        os.close(fd)
        shutil.copyfile(exported_bin, tmp_bin)
        os.chmod(tmp_bin, 0o755)
        os.replace(tmp_bin, os.path.join(dest_dir, dest_name))
        tmp_bin = None
    except Exception:
        pass
    finally:
        if tmp_bin and os.path.lexists(tmp_bin):
            try:
                os.unlink(tmp_bin)
            except OSError:
                pass
        if tmp_dir and os.path.isdir(tmp_dir):
            shutil.rmtree(tmp_dir, ignore_errors=True)


def _refresh_stale_shac_prebuilt():
    if not sys.platform.startswith("linux"):
        return
    req_tuple = None
    for cfg_rel in (
        [_to_workspace_path("shac.textproto"), "shac.textproto"]
        if repo_prefix
        else ["shac.textproto"]
    ):
        shac_cfg = read(cfg_rel) or ""
        m_req = re.search(r'(?m)^\s*min_shac_version\s*:\s*"([^"]+)"', shac_cfg)
        if m_req:
            cand_tuple = _parse_semver_tuple(m_req.group(1))
            if cand_tuple and (req_tuple is None or cand_tuple > req_tuple):
                req_tuple = cand_tuple
    if not req_tuple:
        return
    shac_dir = os.path.join(workdir, "prebuilt", "tools", "shac")
    shac_bin = os.path.join(shac_dir, "shac")
    cur_tuple = None
    if os.path.isfile(shac_bin):
        try:
            ver_out = subprocess.check_output(
                [shac_bin, "version"],
                cwd=workdir,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=10,
            )
            cur_tuple = _parse_semver_tuple(ver_out)
        except Exception:
            cur_tuple = None
    if cur_tuple is not None and cur_tuple >= req_tuple:
        return
    arch = "arm64" if os.uname().machine in ("aarch64", "arm64") else "amd64"
    cipd_pkg = f"fuchsia/shac/linux-{arch}"
    pinned_ver = _read_pinned_cipd_version(cipd_pkg, "fuchsia/shac")
    _export_cipd_binary(cipd_pkg, pinned_ver, "shac", shac_dir, "shac")


def _refresh_missing_jiri_prebuilt():
    if not sys.platform.startswith("linux"):
        return
    jiri_dir = os.path.join(workdir, "prebuilt", "tools", "jiri")
    jiri_bin = os.path.join(jiri_dir, "jiri")
    if (
        os.path.isfile(jiri_bin)
        and os.access(jiri_bin, os.X_OK)
        and os.path.getsize(jiri_bin) > 0
    ):
        return
    if not os.path.isdir(os.path.join(workdir, "prebuilt", "tools")):
        return
    arch = "arm64" if os.uname().machine in ("aarch64", "arm64") else "amd64"
    cipd_pkg = f"fuchsia/tools/jiri/linux-{arch}"
    pinned_ver = _read_pinned_cipd_version(cipd_pkg, "fuchsia/tools/jiri")
    _export_cipd_binary(
        cipd_pkg, pinned_ver, "jiri", jiri_dir, "jiri", create_dir=True
    )


if not dry_run:
    _refresh_stale_shac_prebuilt()
    _refresh_missing_jiri_prebuilt()

reuse_path = None
reuse_key = None
reused = None
reused_time = 0
reused_verified_test_footers = {}
if (
    not dry_run
    and not skip_build
    and os.environ.get("PLANTER_BUILD_NO_REUSE", "").strip() in ("", "0")
):
    def _git_bytes(args, repo_dir=workdir):
        return subprocess.run(["git", "-C", repo_dir] + args, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True).stdout

    def _file_digest(path):
        h = hashlib.sha256()
        try:
            if os.path.islink(path):
                h.update(b"link:" + os.readlink(path).encode())
            else:
                with open(path, "rb") as f:
                    for chunk in iter(lambda: f.read(1 << 20), b""):
                        h.update(chunk)
        except OSError:
            h.update(b"missing")
        return h.hexdigest()

    def _worktree_tree(repo_dir=workdir):
        # The git tree of the whole working tree (tracked edits and untracked, non-ignored files),
        # so committing the change after a run does not change the fingerprint. Uses a copy of
        # the index so the real one is untouched and its stat cache keeps this fast.
        subprocess.run(["git", "-C", repo_dir, "update-index", "-q", "--refresh"],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        dirty_out = subprocess.run(
            ["git", "-C", repo_dir, "diff", "--name-only", "--ignore-submodules=all", "HEAD"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
        ).stdout
        untracked_out = subprocess.run(
            ["git", "-C", repo_dir, "ls-files", "--others", "--exclude-standard"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
        ).stdout
        dirty = sorted({
            l.strip() for l in (dirty_out.splitlines() + untracked_out.splitlines()) if l.strip()
        })
        if not dirty:
            return _git_bytes(["rev-parse", "HEAD^{tree}"], repo_dir=repo_dir)
        git_dir = _git_bytes(["rev-parse", "--absolute-git-dir"], repo_dir=repo_dir).decode().strip()
        fd, index = tempfile.mkstemp(dir=git_dir, prefix=".planter-build-verification-index.")
        os.close(fd)
        try:
            try:
                shutil.copyfile(os.path.join(git_dir, "index"), index)
            except OSError:
                os.unlink(index)
            env = dict(os.environ, GIT_INDEX_FILE=index)
            subprocess.run(["git", "-C", repo_dir, "add", "-A", "--"] + dirty, env=env, stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, check=True)
            return subprocess.run(["git", "-C", repo_dir, "write-tree"], env=env, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, check=True).stdout
        finally:
            try:
                os.unlink(index)
            except OSError:
                pass

    def _fingerprint():
        h = hashlib.sha256()

        def _add(label, data):
            if isinstance(data, str):
                data = data.encode()
            h.update(label.encode() + b"\0" + str(len(data)).encode() + b"\0" + data)

        if os.path.exists(os.path.join(workdir, ".git")):
            _add("tree", _worktree_tree(workdir))
        else:
            _add("tree", _worktree_tree(git_root))
        head_msg = "\n".join(git_lines(["log", "-1", "--format=%B", "HEAD"]))
        _add(
            "head_submitted",
            "1" if ("Reviewed-on:" in head_msg or "Roller-URL:" in head_msg) else "0",
        )
        for sr in _subrepo_dirs():
            try:
                rel_sr = os.path.relpath(sr, workdir)
                _add(f"subrepo:{rel_sr}", _worktree_tree(sr))
            except Exception:
                pass
        _add("dirs", json.dumps([sorted(dirs), sorted(bazel_dirs), sorted(host_dirs)]))
        _add("steps", json.dumps([[n, c] for n, c in steps]))
        _add("env", json.dumps([timeout, dependent_limit]))
        build_dir = (read(".fx-build-dir") or "").strip()
        _add("build_dir", build_dir)
        if build_dir:
            _add("args.gn", _file_digest(os.path.join(workdir, build_dir, "args.gn")))
            for hb in ("host_x64/bazel2gn", "host_arm64/bazel2gn"):
                hb_path = os.path.join(workdir, build_dir, hb)
                if os.path.isfile(hb_path):
                    _add(f"b2gn:{hb}", _file_digest(hb_path))
        fx_bin = next(
            (
                os.path.join(workdir, rel)
                for rel in (".jiri_root/bin/fx", "scripts/fx")
                if os.path.isfile(os.path.join(workdir, rel))
            ),
            None,
        )
        if fx_bin:
            try:
                gn_ver = subprocess.check_output(
                    [fx_bin, "gn", "--version"],
                    cwd=workdir,
                    stderr=subprocess.DEVNULL,
                    text=True,
                    timeout=10,
                ).strip()
                _add("gn_version", gn_ver)
            except Exception:
                pass
        _add("jiri", _file_digest(os.path.join(workdir, ".jiri_root", "update_history", "latest")))
        return h.hexdigest()

    try:
        git_dir = _git_bytes(["rev-parse", "--absolute-git-dir"], repo_dir=git_root).decode().strip()
        reuse_path = os.path.join(git_dir, "planter-build-verification.json")
        reuse_key = _fingerprint()
        ttl = int(os.environ.get("PLANTER_BUILD_REUSE_TTL", "21600"))
        with open(reuse_path) as f:
            rec = json.load(f)
        entry = None
        if isinstance(rec.get("entries"), dict):
            entry = rec["entries"].get(reuse_key)
        if entry is None and rec.get("key") == reuse_key:
            entry = rec
        if isinstance(entry, dict) and 0 <= time.time() - entry.get("time", 0) <= ttl:
            cached = entry.get("findings")
            if isinstance(cached, list) and not any(c.get("severity") in STEP_BLOCKING for c in cached):
                reused = cached
                reused_time = entry.get("time", 0)
                cached_verified = entry.get("verified_test_footers")
                if isinstance(cached_verified, list):
                    reused_verified_test_footers = {
                        c: True for c in cached_verified if isinstance(c, str)
                    }
    except (OSError, ValueError, subprocess.CalledProcessError):
        pass

if reused is not None or (skip_build and not dry_run):
    unconf_note = unconfigured_own_gn_note(unconfigured_own_gn_labels(load_toolchains()[0]))
    if unconf_note and not any(
        f.get("category") == "dependents_note" and f.get("message") == unconf_note
        for f in (reused or [])
    ):
        findings.append({
            "source": "build_verification",
            "category": "dependents_note",
            "severity": "INFO",
            "message": unconf_note,
        })

# Check whether a Test: footer line references any package in pkg_dirs (matching package
# boundaries or recursive ancestor wildcards rather than prefix collisions like //a vs //ab).
def _footer_mentions_pkg_dir(m_line, pkg_dirs):
    for d in pkg_dirs:
        if re.search(
            r"(?<![A-Za-z0-9_./:-])(?:@@?)?//"
            + re.escape(d)
            + r"(?::|/\.\.\.|\s|['\"`;,]|$)",
            m_line,
        ):
            return True
    for m_rec in re.finditer(
        r"(?<![A-Za-z0-9_./:-])(?:@@?)?//([A-Za-z0-9_./+-]*)/\.\.\.(?=\s|['\"`;,]|$)",
        m_line,
    ):
        prefix = m_rec.group(1).strip("/")
        if not prefix or any(d == prefix or d.startswith(prefix + "/") for d in pkg_dirs):
            return True
    if re.search(r"(?<![A-Za-z0-9_./:-])(?:@@?)?//\.\.\.(?=\s|['\"`;,]|$)", m_line):
        return True
    return False


# Parse a single-command `Test: fx bazel build|test ...` footer into argv tokens,
# returning None for compound shell commands or non-Bazel commands.
def _parse_simple_bazel_test_footer(m_line):
    tm = re.match(r"^\s*Test\s*:\s*(.+)$", m_line, re.I)
    if not tm:
        return None
    test_cmd = tm.group(1).strip()
    if re.search(r"&&|\|\||[;|<>`]|\$\(|\n", test_cmd):
        return None
    try:
        tokens = shlex.split(test_cmd)
    except ValueError:
        return None
    if (
        len(tokens) < 3
        or tokens[0] != "fx"
        or tokens[1] != "bazel"
        or tokens[2] not in ("build", "test")
    ):
        return None
    return tokens


# Check whether a parsed `fx bazel` command uses an unexcluded wildcard (`:all`, `:*`, `/...`)
# covering the single target package whose `:all` or test step already failed.
def _footer_uses_wildcard_for_pkgs(tokens, pkg_dirs):
    if len(pkg_dirs) != 1:
        return False
    pkg_set = set(pkg_dirs)
    after_ddash = False
    has_wildcard = False
    for tok in tokens[3:]:
        if tok == "--":
            after_ddash = True
            continue
        if not after_ddash and tok.startswith("-"):
            continue
        if tok.startswith("-"):
            # Negative exclusion after `--` (e.g. `-//pkg:broken`) narrows the wildcard.
            return False
        clean = re.sub(r"^@@?//", "//", tok)
        if not clean.startswith("//"):
            continue
        if clean.endswith((":all", ":*", ":all-targets")):
            pkg = clean[2:].split(":", 1)[0].strip("/")
            if pkg in pkg_set:
                has_wildcard = True
        elif clean.endswith("/...") or clean == "//...":
            prefix = clean[2:-4].strip("/") if clean.endswith("/...") else ""
            if not prefix or any(d == prefix or d.startswith(prefix + "/") for d in pkg_set):
                has_wildcard = True
    return has_wildcard


# Probe a specific-target `Test: fx bazel build|test` footer to verify whether it exits 0
# despite a package-wide `:all` pre-existing failure (for example, when only a test package
# target hits a missing prebuilt/external repo while library and test binary targets pass).
def _bazel_test_footer_passes(m_line, target_pkg_dirs, verified_cache=None):
    tokens = _parse_simple_bazel_test_footer(m_line)
    if not tokens or _footer_uses_wildcard_for_pkgs(tokens, target_pkg_dirs):
        return False
    cache_key = shlex.join(["fx"] + tokens[1:])
    if verified_cache is not None and cache_key in verified_cache:
        return bool(verified_cache[cache_key])
    if skip_build or dry_run:
        return False
    probe_cmd = [fx] + tokens[1:]
    try:
        proc = subprocess.run(
            probe_cmd,
            cwd=workdir,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=min(timeout, 900),
        )
        passed = proc.returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        passed = False
    if verified_cache is not None:
        verified_cache[cache_key] = passed
    return passed


# Check that commit Test: footers do not run a Bazel command that fails due to a
# pre-existing external-repo, upstream, or missing-input build failure.
def check_ext_repo_failed_test_footers(
    step_items, footer_lines, target_pkg_dirs, verified_cache=None
):
    ext_cfgs = {}
    for item in step_items or []:
        if not isinstance(item, dict):
            continue
        cat = item.get("category", "")
        if cat == "preexisting_failure_bazel_build_fuchsia":
            ext_cfgs["fuchsia_platform"] = r"\bfx\s+bazel\s+(?:build|test)\b"
        elif cat == "preexisting_failure_bazel_build_host":
            ext_cfgs["host"] = r"\bfx\s+bazel\s+(?:build|test)\b"
        elif cat == "preexisting_failure_bazel_test_host":
            ext_cfgs.setdefault("host", r"\bfx\s+bazel\s+test\b")
    if not ext_cfgs or not footer_lines:
        return
    for m_line in footer_lines:
        for cfg, cmd_re in sorted(ext_cfgs.items()):
            if f"--config={cfg}" not in m_line or not re.search(cmd_re, m_line):
                continue
            if not _footer_mentions_pkg_dir(m_line, target_pkg_dirs):
                continue
            if _bazel_test_footer_passes(m_line, target_pkg_dirs, verified_cache):
                break
            findings.append({
                "source": "build_verification",
                "category": "test_footer_external_repo_failure",
                "severity": "ERROR",
                "file": "COMMIT_MSG",
                "line": 0,
                "message": (
                    f"Commit `Test:` footer `{m_line}` runs `fx bazel` with "
                    f"`--config={cfg}`, which exits non-zero due to a pre-existing "
                    "upstream or stacked parent build failure and causes "
                    "`test_verifier` to fail with `test_footer_command_failed`."
                ),
                "remediation": (
                    f"Amend the commit message and `CoderReport.test_footers` to "
                    f"replace `{m_line}` with runnable verification command(s) that "
                    "exit 0 (such as narrowing to specific unaffected target(s) "
                    f"`Test: fx bazel build --config={cfg} @//<dir>:<target>`, "
                    "`Test: fx build //<dir>:tests`, `Test: fx lint`, or "
                    "`Test: fx bazel build --config=host` for host-compatible "
                    "targets), note the pre-existing upstream/prerequisite build "
                    "limitation in the commit body, and report with "
                    "`disputed_findings: []`."
                ),
            })
            break


# Check that commit Test: footers do not invoke GN (`fx build`/`fx test`) when `fx gen` fails on jiri skew.
def check_gn_skew_failed_test_footers(step_items, footer_lines):
    if not footer_lines:
        return
    is_gn_skewed = any(
        isinstance(item, dict)
        and item.get("category") == "preexisting_failure_gn_build"
        and "pre-existing workspace jiri skew" in (item.get("message") or "")
        for item in (step_items or [])
    )
    if not is_gn_skewed:
        return
    for m_line in footer_lines:
        if not re.search(r"\bfx\s+(?:(?:--dir|-t)\s+\S+\s+)*(?:build|test)\b", m_line):
            continue
        findings.append({
            "source": "build_verification",
            "category": "test_footer_gn_gen_skew",
            "severity": "ERROR",
            "file": "COMMIT_MSG",
            "line": 0,
            "message": (
                f"Commit `Test:` footer `{m_line}` invokes GN (`fx build`/`fx test`), "
                "which fails because `fx gen` is blocked by pre-existing workspace jiri "
                "subproject skew and causes Planter's `test_verifier` (`fx gn desc` / "
                "`fx test --dry`) to fail."
            ),
            "remediation": (
                f"Amend the commit message and `CoderReport.test_footers` to replace "
                f"`{m_line}` with exit-0 verification command(s) that do not run `fx gen` "
                "(such as `Test: fx bazel build --config=fuchsia_platform @//<dir>[:<target>]` "
                "or `Test: fx bazel test --config=host @//<dir>:<test>`, plus `Test: fx lint`), "
                "and report with `disputed_findings: []`."
            ),
        })


# Emit a single workspace_write_error finding when the checkout/build mount rejects writes.
def append_workspace_write_error(pdir, err):
    findings.append(build_workspace_write_error_finding(pdir, err))


if reused is not None:
    # Refresh cached bazel_tests_note / dependents_note wording when reusing a build result.
    for rf in reused:
        if isinstance(rf, dict) and rf.get("category") in ("bazel_tests_note", "bazel_tests_exported"):
            continue
        findings.append(rf)
    if _all_exported_tests():
        for n in bazel_tests_export_notes():
            findings.append({
                "source": "build_verification",
                "category": "bazel_tests_exported",
                "severity": "INFO",
                "message": n,
            })
    findings.append({
        "source": "build_verification",
        "category": "build_reused",
        "severity": "INFO",
        "message": "Reused the passing build result recorded for this exact change "
                   f"({time.strftime('%Y-%m-%d %H:%M:%S', time.localtime(reused_time))}); "
                   "set PLANTER_BUILD_NO_REUSE=1 to rebuild.",
    })
    check_ext_repo_failed_test_footers(
        reused,
        locals().get("test_footer_lines", []),
        dirs,
        verified_cache=reused_verified_test_footers,
    )
    check_gn_skew_failed_test_footers(reused, locals().get("test_footer_lines", []))
    print(json.dumps(findings, indent=2))
    sys.exit(0)

if skip_build and not dry_run:
    if _all_exported_tests():
        for n in bazel_tests_export_notes():
            findings.append({
                "source": "build_verification",
                "category": "bazel_tests_exported",
                "severity": "INFO",
                "message": n,
            })
    findings.append({
        "source": "build_verification",
        "category": "build_skipped",
        "severity": "INFO",
        "message": "PLANTER_SKIP_BUILD is set; the migration was NOT built.",
    })
    print(json.dumps(findings, indent=2))
    sys.exit(0)

FROM_TARGET = re.compile(r"\(from target (?:@@?[\w.~+-]*)?(//[^\s)]+)\)")
NINJA_STEP_TARGET = re.compile(
    r"^\[[0-9]+/[0-9]+\](?:\([0-9]+\))?\s+\S+\s+(//([A-Za-z0-9_./+-]+):([^\s(]+))"
)
# Extract the transitive dependency manifest path from clippy or rustc Ninja command lines.
TRANSDEPS_ARG = re.compile(r"(?:--transdeps\s+|--rust-compilation-deps-path=|@shell:)(\S+)")
# Extract the library_infos manifest path from Python mypy or build-time-test Ninja command lines.
PYTHON_LIB_INFOS_ARG = re.compile(r"--library[_-]infos\s+(\S+)")
# Extract the GN package and target name from a failed Ninja `.mypy_checked` or `.check` output.
NINJA_FAILED_PYTHON_STAMP = re.compile(
    r"^FAILED:\s*(?:\[code=\d+\]\s+)?(?:host_[A-Za-z0-9_]+/)?obj/"
    r"([A-Za-z0-9_./+-]+)/([^/\s]+)\.(?:mypy_checked|check)\b"
)
# Extract the GN package and target name from a failed Ninja C/C++ object compile output.
NINJA_FAILED_CC_OBJ = re.compile(
    r"^FAILED:\s*(?:\[code=\d+\]\s+)?(?:[A-Za-z0-9_+-]+/)?obj/"
    r"([A-Za-z0-9_./+-]+)/([^/\s.]+)\.[A-Za-z0-9_.$+-]+\.(?:o|obj)\b"
)
NINJA_MISSING_RULE = re.compile(
    r"^ninja: error: '([^']+)', needed by '([^']+)', missing and no known rule to make it$"
)
NINJA_MISSING_PREBUILT = re.compile(
    r"(?:\.\./)+(prebuilt/[A-Za-z0-9_./+-]+):\s*No such file or directory"
)
NINJA_SRC_INCLUDE_DIR = re.compile(
    r"(?:^|\s)(?:-I|-isystem\s*)(?:\.\./){2,}([A-Za-z0-9_./+-]+)"
)
NINJA_HEADER_NOT_FOUND = re.compile(
    r"['\"<]([^'\">]+)['\">]\s*file not found"
)


# Check whether a missing header path belongs to any of the task's changed directories.
def _header_belongs_to_changed_dirs(hdr):
    clean_hdr = (hdr or "").strip().strip("/")
    if not clean_hdr:
        return False
    for d in dirs:
        base_d = os.path.basename(d)
        if clean_hdr == d or clean_hdr.startswith(d + "/"):
            return True
        if base_d and clean_hdr.startswith(base_d + "/"):
            return True
        for rel_cand in (f"{d}/{clean_hdr}", f"{d}/include/{clean_hdr}"):
            if os.path.exists(os.path.join(workdir, rel_cand)) or _existed_at_change_base(
                rel_cand
            ):
                return True
    return False


# Check whether failed Ninja compile steps failed solely on missing header file(s) when
# their command line passes `-I../../<dir>` for an unpopulated submodule/subrepository
# directory that does not exist on disk in the checkout.
def unrelated_ninja_missing_include_dir(lines):
    failed_indices = [i for i, l in enumerate(lines) if l.startswith("FAILED:")]
    if not failed_indices:
        return None
    missing_inc_dirs = []
    for idx in failed_indices:
        end_idx = len(lines)
        for j in range(idx + 1, len(lines)):
            if (
                lines[j].startswith(("FAILED:", "ninja:"))
                or re.match(r"^\[\d+/\d+\]", lines[j])
            ):
                end_idx = j
                break
        cmd_line = lines[idx + 1] if idx + 1 < end_idx else ""
        step_missing = []
        for raw_inc in NINJA_SRC_INCLUDE_DIR.findall(cmd_line):
            rel_dir = os.path.normpath(raw_inc).strip("/")
            if not rel_dir or rel_dir == "." or rel_dir.startswith(("out/", "../")):
                continue
            if os.path.exists(os.path.join(workdir, rel_dir)):
                continue
            if any(
                rel_dir == d
                or rel_dir.startswith(d + "/")
                or d.startswith(rel_dir + "/")
                for d in dirs
            ):
                return None
            if git_pathspec_lines(["diff", "--name-only", change_base], rel_dir):
                return None
            if rel_dir not in step_missing:
                step_missing.append(rel_dir)
        if not step_missing:
            return None
        diag_lines = [
            l
            for l in lines[idx + 2 : end_idx]
            if ": error:" in l or ": fatal error:" in l
        ]
        if not diag_lines:
            return None
        for dl in diag_lines:
            m_hdr = NINJA_HEADER_NOT_FOUND.search(dl)
            if not m_hdr or _header_belongs_to_changed_dirs(m_hdr.group(1)):
                return None
        for rel_dir in step_missing:
            if rel_dir not in missing_inc_dirs:
                missing_inc_dirs.append(rel_dir)
    if not missing_inc_dirs:
        return None
    shown_dirs = " ".join(missing_inc_dirs)
    return (
        f"Ninja compile failed on missing include directory ({shown_dirs}) from an "
        "unpopulated or out-of-sync submodule/subrepository in the checkout. Do not edit "
        "unrelated packages or report this pre-existing failure in `disputed_findings` "
        "(set `disputed_findings` to `[]` in `CoderReport` and list only exit-0 commands "
        "such as `fx bazel build` in `Test:` footers); the changed packages are still "
        "verified by `shac_check` and the Bazel build steps."
    )


# Check whether Ninja failed because a CIPD prebuilt tool under `prebuilt/` is missing on disk
# (for example after rebasing `fuchsia.git` onto a newer `origin/main` without `jiri update`).
def unrelated_ninja_missing_prebuilt(lines):
    failed_indices = [i for i, l in enumerate(lines) if l.startswith("FAILED:")]
    if not failed_indices:
        return None
    missing_prebuilts = []
    for idx in failed_indices:
        window = "\n".join(lines[idx : min(len(lines), idx + 8)])
        matches = NINJA_MISSING_PREBUILT.findall(window)
        if not matches:
            return None
        for rel_prebuilt in matches:
            rel_prebuilt = rel_prebuilt.strip("/")
            if os.path.exists(os.path.join(workdir, rel_prebuilt)):
                return None
            if rel_prebuilt not in missing_prebuilts:
                missing_prebuilts.append(rel_prebuilt)
    if not missing_prebuilts:
        return None
    return (
        f"Ninja failed on missing prebuilt tool(s) ({' '.join(missing_prebuilts)}) in the "
        "checkout (e.g. after rebasing onto a newer `origin/main` revision whose CIPD "
        "packages have not been fetched). Keep the commit based on the checkout's "
        "jiri-synced revision unless a rebase is required; the changed packages are still "
        "verified by the remaining steps."
    )


NINJA_GOLDEN_LABEL = re.compile(
    r"--label\s+(//([A-Za-z0-9_./+-]+):([^\s(\\]+))"
)
_GOLDEN_COMPARISONS_ARG = re.compile(r"--comparisons\s+(\S+)")
_FAILED_OUTPUT_PATH = re.compile(r"^FAILED:\s*(?:\[code=\d+\]\s+)?(\S+)")


# Normalize a Ninja/golden path by stripping leading `../../` and `<tc>/gen/` or `<tc>/obj/` prefixes.
def _norm_ninja_artifact_path(raw_path):
    p = (raw_path or "").strip().strip("'\"`")
    while p.startswith("../"):
        p = p[3:]
    p = os.path.normpath(p).strip("/")
    parts = p.split("/")
    for i, part in enumerate(parts):
        if part in ("gen", "obj") and i <= 1 and i + 1 < len(parts):
            return "/".join(parts[i + 1 :])
    return p


# Check whether a normalized path overlaps any migrated dir, rdep package, or changed file.
def _path_overlaps_change(raw_path, extra_pkgs=()):
    norm = _norm_ninja_artifact_path(raw_path)
    if not norm or norm == ".":
        return False
    if raw_path.strip() in changed_set or norm in changed_set:
        return True
    for d in dirs:
        if norm == d or norm.startswith(d + "/"):
            return True
    for p in extra_pkgs:
        if p and (norm == p or norm.startswith(p + "/")):
            return True
    return False


# Check whether the failure output block for a Ninja step mentions any changed dir or file.
def _ninja_step_block_touches_changed(lines, idx):
    end_idx = len(lines)
    for j in range(idx + 1, len(lines)):
        if (
            lines[j].startswith(("FAILED:", "ninja:"))
            or re.match(r"^\[\d+/\d+\]", lines[j])
        ):
            end_idx = j
            break
    block_text = "\n".join(lines[idx:end_idx])
    for d in dirs:
        if (
            f"/{d}/" in block_text
            or f"//{d}" in block_text
            or f"../../{d}/" in block_text
            or f"gen/{d}/" in block_text
            or f"obj/{d}/" in block_text
        ):
            return True
    for chg in changed_set:
        if chg and chg in block_text:
            return True
    return False


# Check whether a verify_golden_files.py `--comparisons` JSON file touches changed or dependent pkgs.
def _golden_comparisons_touch_changed(cmd_line, build_dir, rdep_pkgs, changed_pkgs):
    m_comp = _GOLDEN_COMPARISONS_ARG.search(cmd_line)
    if not m_comp or not build_dir:
        return False
    comp_abs = os.path.join(workdir, build_dir, m_comp.group(1))
    if not os.path.exists(comp_abs):
        return False
    try:
        with open(comp_abs, encoding="utf-8") as cf:
            comparisons = json.load(cf)
    except (OSError, ValueError):
        return True
    if not isinstance(comparisons, list):
        return True
    extra_pkgs = set(rdep_pkgs) | set(changed_pkgs)
    for entry in comparisons:
        if not isinstance(entry, dict):
            return True
        for key in ("candidate", "golden", "formatted_golden"):
            val = entry.get(key)
            if isinstance(val, str) and _path_overlaps_change(val, extra_pkgs):
                return True
    return False


# Build the read-only `ninja -t inputs` command via PATH `ninja` or `fx --dir ... ninja -C ...`
# without touching `prebuilt/` directly (`fx ninja` execs ninja directly without injecting `-C`).
def _ninja_inputs_cmd(build_dir, abs_build_dir, failed_out):
    ninja_bin = shutil.which("ninja")
    if ninja_bin:
        return [ninja_bin, "-C", abs_build_dir, "-t", "inputs", failed_out]
    fx_bin = fx if fx and os.path.isfile(fx) else os.path.join(workdir, "scripts", "fx")
    if os.path.isfile(fx_bin):
        return [
            fx_bin,
            "--dir",
            build_dir,
            "ninja",
            "-C",
            abs_build_dir,
            "-t",
            "inputs",
            failed_out,
        ]
    return None


# Query `ninja -t inputs` (read-only) to test whether a failed output transitively depends on changes.
# Returns None if Ninja/build.ninja is unavailable, True if related or query failed, False if disjoint.
def _ninja_action_inputs_touch_changed(failed_out, build_dir, changed_pkgs):
    if not failed_out or not build_dir:
        return None
    abs_build_dir = os.path.join(workdir, build_dir)
    if not os.path.isfile(os.path.join(abs_build_dir, "build.ninja")):
        return None
    cmd = _ninja_inputs_cmd(build_dir, abs_build_dir, failed_out)
    if not cmd:
        return None
    try:
        proc = subprocess.run(
            cmd,
            cwd=workdir,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=60,
        )
    except (OSError, subprocess.SubprocessError):
        return True
    if proc.returncode != 0 or not proc.stdout.strip():
        return True
    for raw_inp in proc.stdout.splitlines():
        if _path_overlaps_change(raw_inp, changed_pkgs):
            return True
    return False


# Reverse-map Ninja output paths to `(label, pkg)` via `<build_dir>/ninja_outputs.json`
# when quiet/no-status Ninja omits `[N/M] ACTION //pkg:target` lines before `FAILED:`.
_ninja_output_label_cache = {}


def _lookup_ninja_output_label(failed_out, build_dir):
    if not failed_out or not build_dir:
        return None, None
    if build_dir not in _ninja_output_label_cache:
        rev_map = {}
        outputs_path = os.path.join(workdir, build_dir, "ninja_outputs.json")
        try:
            with open(outputs_path, encoding="utf-8") as nf:
                known = json.load(nf)
        except (OSError, ValueError):
            known = None
        if isinstance(known, dict):
            for raw_lbl, outs in known.items():
                if not isinstance(raw_lbl, str) or not isinstance(outs, list):
                    continue
                clean_lbl = raw_lbl.split("(", 1)[0]
                if not clean_lbl.startswith("//") or ":" not in clean_lbl:
                    continue
                pkg_part = clean_lbl[2:].split(":", 1)[0].strip("/")
                if not pkg_part:
                    continue
                for out_p in outs:
                    if isinstance(out_p, str) and out_p and out_p not in rev_map:
                        rev_map[out_p] = (clean_lbl, pkg_part)
        _ninja_output_label_cache[build_dir] = rev_map
    return _ninja_output_label_cache[build_dir].get(failed_out, (None, None))


# Check whether a single failed Ninja step is in an unrelated GN target with no dependency path
# to any changed package (via C/C++ compile, Rust transdeps, Python library_infos, or actions).
def unrelated_ninja_step_target(lines, idx, build_dir, rdep_pkgs):
    failed_line = lines[idx].strip()
    cmd_line = lines[idx + 1] if idx + 1 < len(lines) else ""
    # Bazel-in-Ninja steps may depend on Bazel targets absent from `ninja -t inputs`;
    # leave them to `unrelated_bazel_failure`'s Bazel query check.
    if "bazel_ninja_delayed_actions.py" in cmd_line:
        return None
    m_out = _FAILED_OUTPUT_PATH.match(failed_line)
    failed_out = m_out.group(1) if m_out else ""
    pm = NINJA_FAILED_PYTHON_STAMP.match(failed_line)
    cm = NINJA_FAILED_CC_OBJ.match(failed_line)
    sm = NINJA_STEP_TARGET.match(lines[idx - 1].strip()) if idx > 0 else None
    has_wrapper_label = (
        "verify_golden_files.py" in cmd_line or "output_leak_scanner.py" in cmd_line
    )
    gm = NINJA_GOLDEN_LABEL.search(cmd_line) if has_wrapper_label else None
    if pm:
        pkg = pm.group(1).strip("/")
        full_lbl = f"//{pkg}:{pm.group(2)}"
    elif cm:
        pkg = cm.group(1).strip("/")
        full_lbl = f"//{pkg}:{cm.group(2)}"
    elif sm:
        full_lbl, pkg = sm.group(1), sm.group(2).strip("/")
    elif gm:
        full_lbl, pkg = gm.group(1), gm.group(2).strip("/")
    else:
        full_lbl, pkg = _lookup_ninja_output_label(failed_out, build_dir)
        if not full_lbl or not pkg:
            return None
    if any(pkg == d or pkg.startswith(d + "/") or d.startswith(pkg + "/") for d in dirs):
        return None
    changed_pkgs = {_owning_pkg_dir(f) for f in changed_set if _owning_pkg_dir(f)}
    if pkg in rdep_pkgs or pkg in changed_pkgs or git_pathspec_lines(["diff", "--name-only", change_base], pkg):
        return None
    if cm:
        if any(f"/{d}/" in cmd_line for d in dirs):
            return None
        return full_lbl
    tm = TRANSDEPS_ARG.search(cmd_line)
    if tm and build_dir:
        t_content = read(os.path.join(build_dir, tm.group(1)))
        if t_content is None or any(f"/{d}/" in t_content for d in dirs):
            return None
        return full_lbl
    lm = PYTHON_LIB_INFOS_ARG.search(cmd_line)
    if lm or pm:
        if any(f"/{d}/" in cmd_line for d in dirs):
            return None
        if lm and build_dir:
            l_content = read(os.path.join(build_dir, lm.group(1)))
            if l_content is not None and any(f"/{d}/" in l_content for d in dirs):
                return None
        return full_lbl
    # Check golden-file verification and general ACTION steps outside changed/dependent packages.
    if _ninja_step_block_touches_changed(lines, idx):
        return None
    # `ninja -t inputs` already walks transitive dependencies, so compare inputs against
    # `changed_pkgs` (and `dirs`/`changed_set`) rather than `rdep_pkgs`: raw substring matches
    # in `rdep_pkgs` include broad packages (e.g. `build` or `third_party/rust_crates`) that
    # only mention a migrated package in visibility allowlists and would match every action.
    if "verify_golden_files.py" in cmd_line:
        if _golden_comparisons_touch_changed(cmd_line, build_dir, rdep_pkgs, changed_pkgs):
            return None
        if _ninja_action_inputs_touch_changed(failed_out, build_dir, changed_pkgs) is True:
            return None
        return full_lbl
    if _ninja_action_inputs_touch_changed(failed_out, build_dir, changed_pkgs) is False:
        return full_lbl
    return None


# Check whether Ninja aborted on missing source files in an out-of-sync submodule or
# subrepository outside the changed packages and their reverse dependencies.
def unrelated_ninja_missing_source(lines, rdep_pkgs):
    ninja_errors = [l.strip() for l in lines if "ninja: error:" in l]
    if not ninja_errors or any(l.startswith("FAILED:") for l in lines):
        return None
    changed_pkgs = {_owning_pkg_dir(f) for f in changed_set if _owning_pkg_dir(f)}
    protected_pkgs = (set(dirs) | changed_pkgs | set(rdep_pkgs)) - {""}
    missing_srcs = []
    for err_line in ninja_errors:
        mm = NINJA_MISSING_RULE.match(err_line)
        if not mm or not mm.group(1).startswith("../"):
            return None
        rel_src = os.path.normpath(re.sub(r"^(?:\.\./)+", "", mm.group(1))).strip("/")
        needed_by = mm.group(2).strip("/")
        if not rel_src or os.path.exists(os.path.join(workdir, rel_src)):
            return None
        if (
            rel_src in changed_set
            or _path_in_pkg_dirs(rel_src, protected_pkgs)
            or _path_in_pkg_dirs(
                _norm_ninja_artifact_path(needed_by), protected_pkgs
            )
        ):
            return None
        if git_pathspec_lines(["diff", "--name-only", change_base], rel_src):
            return None
        if rel_src not in missing_srcs:
            missing_srcs.append(rel_src)
    if not missing_srcs:
        return None
    return (
        f"Ninja failed on missing source file(s) ({' '.join(missing_srcs)}) outside the "
        "changed packages and their GN reverse dependencies (out-of-sync submodule or "
        "subrepository in the checkout). Do not edit them or report this pre-existing "
        "failure in `disputed_findings`; the changed packages and their GN dependents "
        "are still verified by the remaining steps."
    )


# Normalize a file path from `regenerator.py` / Bazel workspace output to a checkout-relative path.
def _norm_regenerator_workspace_path(raw_p):
    p = (raw_p or "").strip().replace("../../", "", 1)
    if p.startswith(workdir + "/"):
        p = p[len(workdir) + 1 :]
    ws_marker = "/gen/build/bazel/workspace/"
    if ws_marker in p:
        p = p.split(ws_marker, 1)[1]
    return os.path.normpath(p).strip("/")


# Check whether `fx build` failed in `regenerator.py` (`build.ninja.stamp`) solely because
# the `tests.json` Bazel query encountered errors in packages outside the current change
# (such as a stacked parent commit or pre-existing upstream breakage), after `gn gen` succeeded.
def unrelated_regenerator_bazel_query_failure(output):
    if not bazel_dirs or any(p.endswith((".gni", ".bzl", "MODULE.bazel")) for p in changed):
        return None
    if re.search(r"ERROR at //", output) or not re.search(
        r"Done\.\s+Made\s+\d+\s+targets\b", output
    ):
        return None
    if "failed to generate tests.json: Failed to run bazel query:" not in output:
        return None
    lines = output.splitlines()
    failed_lines = [l.strip() for l in lines if l.startswith("FAILED:")]
    if not failed_lines or any(
        not re.match(r"^FAILED:\s*(?:\[code=\d+\]\s+)?build\.ninja\.stamp\b", l)
        for l in failed_lines
    ):
        return None
    raw_paths = []
    for m in re.finditer(r'File\s+"([^"]+)"', output):
        raw_paths.append(m.group(1))
    for m in re.finditer(
        r"(?:^|[\s'\"(])((?:/[^\s:'\"]+|(?:\.\./\.\./)?[\w./+-]+)\.(?:bazel|bzl|gn|gni))(?::|\(|,|\s)",
        output,
        re.M,
    ):
        raw_paths.append(m.group(1))
    for m in LOCATION.finditer(output):
        raw_paths.append(m.group(1))
    unrelated_files = []
    for rp in raw_paths:
        np = _norm_regenerator_workspace_path(rp)
        if not np or np.startswith(("out/", "bazel-out/", "external/")):
            continue
        if any(np == d or np.startswith(d + "/") for d in dirs):
            return None
        if (
            np in changed_set
            and not _owned_by_stacked_parent_commit(np)
            and not _is_ancestor_test_wiring_only(os.path.dirname(np).strip("/"))
        ):
            return None
        if os.path.basename(np) in ("BUILD.bazel", "BUILD.gn") and np not in unrelated_files:
            unrelated_files.append(np)
    for m in re.finditer(r"//([A-Za-z0-9_./+-]+)(?::([A-Za-z0-9_./+-]+))?", output):
        pkg = m.group(1).strip("/")
        if any(pkg == d or pkg.startswith(d + "/") for d in dirs):
            return None
    if not unrelated_files:
        return None
    shown = " ".join(unrelated_files)
    return (
        f"GN generation succeeded, and the `tests.json` Bazel query in `regenerator.py` "
        f"failed only in unrelated package(s) ({shown}) outside the changed packages "
        "(e.g. a stacked parent commit or pre-existing upstream breakage). Do not edit "
        "unrelated packages or report this pre-existing failure in `disputed_findings` "
        "(set `disputed_findings` to `[]` in `CoderReport` and list only exit-0 commands "
        "such as `fx bazel build` in `Test:` footers); the changed packages are verified "
        "by the remaining steps."
    )


# Check whether a native Ninja failure in `fx build` is in an unrelated GN target
# outside the changed packages and their reverse dependencies.
def unrelated_gn_ninja_failure(output):
    if any(
        p.endswith((".gni", ".bzl", "MODULE.bazel")) and p != "sdk/atom_lists.bzl"
        for p in changed
    ):
        return None
    if re.search(r"ERROR at //", output):
        return None
    changed_pkgs = {_owning_pkg_dir(f) for f in changed_set if _owning_pkg_dir(f)}
    protected_pkgs = (set(dirs) | changed_pkgs) - {""}
    for m in LOCATION.finditer(output):
        loc_path = os.path.normpath(m.group(1).replace("../../", "", 1)).strip("/")
        if loc_path in changed_set or _path_in_pkg_dirs(
            loc_path, protected_pkgs
        ):
            return None
    regen_note = unrelated_regenerator_bazel_query_failure(output)
    if regen_note:
        return regen_note
    rdep_pkgs = {os.path.dirname(f) for f in rdep_build_files()}
    lines = output.splitlines()
    if any("ninja: error:" in l for l in lines):
        return unrelated_ninja_missing_source(lines, rdep_pkgs)
    if not bazel_dirs:
        return None
    missing_prebuilt_note = unrelated_ninja_missing_prebuilt(lines)
    if missing_prebuilt_note:
        return missing_prebuilt_note
    missing_inc_note = unrelated_ninja_missing_include_dir(lines)
    if missing_inc_note:
        return missing_inc_note
    build_dir = (read(".fx-build-dir") or "").strip()
    failed_targets = []
    for i, l in enumerate(lines):
        if not l.startswith("FAILED:"):
            continue
        full_lbl = unrelated_ninja_step_target(lines, i, build_dir, rdep_pkgs)
        if not full_lbl:
            return None
        if full_lbl not in failed_targets:
            failed_targets.append(full_lbl)
    if not failed_targets:
        return None
    return (
        f"the failing GN targets ({' '.join(failed_targets)}) are outside the changed packages "
        "and have no dependency path to any changed package, so the failure predates the change "
        "(pre-existing upstream build failure). Do not edit them; the changed packages and their "
        "GN dependents are still verified by the remaining steps."
    )


# Persist unmigrated target directories that fail GN compilation at unmodified base_sha
# so migration_sanity recognizes pre-existing bitrot blockers on subsequent check runs.
def _record_preexisting_gn_failure_pkgs(pkg_list):
    if not base_sha or not pkg_list:
        return
    try:
        repo_root = globals().get("git_root", workdir)
        gdir = subprocess.check_output(
            ["git", "-C", repo_root, "rev-parse", "--absolute-git-dir"],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
        if not gdir or not os.path.isdir(gdir):
            return
        rec_path = os.path.join(gdir, "planter-preexisting-gn-failures.json")
        entries = {}
        try:
            with open(rec_path, encoding="utf-8") as rf:
                old = json.load(rf)
            if isinstance(old, dict) and isinstance(old.get("entries"), dict):
                entries = old["entries"]
        except (OSError, ValueError):
            pass
        now_ts = int(time.time())
        for d in pkg_list:
            if d:
                entries[f"{base_sha}:{d}"] = now_ts
        if len(entries) > 50:
            newest = sorted(entries.items(), key=lambda kv: kv[1], reverse=True)[:50]
            entries = dict(newest)
        fd, tmp = tempfile.mkstemp(
            dir=gdir, prefix=".planter-preexisting-gn-failures."
        )
        with os.fdopen(fd, "w", encoding="utf-8") as wf:
            json.dump({"entries": entries}, wf)
        os.replace(tmp, rec_path)
    except (OSError, ValueError, subprocess.CalledProcessError):
        pass


# Collect owning package directories for untouched non-build source diagnostics in output.
def _unmodified_failing_source_pkgs(output):
    src_exts = (
        ".rs", ".cc", ".c", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".go", ".py", ".fidl",
    )
    pkgs = []
    for m in LOCATION.finditer(output):
        loc_path = m.group(1).replace("../../", "", 1)
        if loc_path.startswith(workdir + "/"):
            loc_path = loc_path[len(workdir) + 1 :]
        loc_path = os.path.normpath(loc_path).strip("/")
        if loc_path.startswith(("bazel-out/", "external/", "out/", "prebuilt/")):
            continue
        if not loc_path.endswith(src_exts) or loc_path in changed_set:
            return []
        if not _existed_at_change_base(loc_path):
            return []
        pkg_d = _owning_pkg_dir(loc_path)
        if not pkg_d:
            return []
        if pkg_d not in pkgs:
            pkgs.append(pkg_d)
    return pkgs


def _pkg_dir_variants(pkg_d):
    clean = (pkg_d or "").strip("/")
    if not clean:
        return []
    out = [clean]
    if clean.startswith("build/secondary/"):
        overlaid = clean[len("build/secondary/") :].strip("/")
        if overlaid and overlaid not in out:
            out.append(overlaid)
    else:
        sec = f"build/secondary/{clean}"
        if sec not in out:
            out.append(sec)
    return out


def _has_pkg_bazel_build(pkg_d):
    clean = (pkg_d or "").strip("/")
    cands = [clean]
    if clean.startswith("build/secondary/"):
        overlaid = clean[len("build/secondary/") :].strip("/")
        if overlaid:
            cands.append(overlaid)
    for c in cands:
        if (
            os.path.isfile(os.path.join(workdir, c, "BUILD.bazel"))
            or os.path.isfile(os.path.join(workdir, c, "BUILD"))
        ):
            return True
    return False


def _expand_pkgs_for_preexisting_record(pkgs):
    expanded = []
    for d in pkgs:
        for v in _pkg_dir_variants(d):
            if v == d or v in target_dirs or os.path.exists(os.path.join(workdir, v)):
                if v not in expanded:
                    expanded.append(v)
    return expanded


# Detect pre-existing GN compilation failures in an unmodified checkout or untouched
# unmigrated target directory so build_verification emits preexisting_failure_<step> (INFO).
def preexisting_unmodified_gn_failure(step_name, step_code, output):
    _ = step_name
    if step_code == "timeout":
        return None
    if re.search(
        r"fx set|no build directory|Unable to find build directory", output, re.I
    ):
        return None
    overlaid_tdirs = set(target_dirs)
    for td in target_dirs:
        overlaid_tdirs.update(_pkg_dir_variants(td))
    unmodified_tree = (
        not changed_set
        and not has_local_commit
        and not worktree_dirty_vs_head
        and (not head_sha or not base_sha or head_sha == base_sha)
    )
    src_pkgs = _unmodified_failing_source_pkgs(output)
    if unmodified_tree:
        cand_pkgs = (
            [d for d in src_pkgs if d in overlaid_tdirs]
            if src_pkgs
            else list(target_dirs)
        )
        unmig_tdirs = [
            d for d in cand_pkgs if d in overlaid_tdirs and not _has_pkg_bazel_build(d)
        ]
        _record_preexisting_gn_failure_pkgs(
            _expand_pkgs_for_preexisting_record(unmig_tdirs)
        )
        return (
            "the working tree has no modifications relative to the change base, so "
            "this GN build failure is pre-existing at unmodified HEAD (for example, "
            "source bitrot in a package disconnected from the GN build graph; see "
            "//build/beads/references/migration/scoping_changelists.md Section 3.E). "
            "Do not edit source files (`build_only_scope`); leave the broken package "
            "unmigrated (`modified_files: []`, `test_footers: [\"fx lint\"]`, and "
            "`disputed_findings: []`), re-run `run_checks.sh` so `migration_sanity` "
            "records the blocker, and never dispute post-turn "
            "`migration_sanity/empty_migration_diff` or this `INFO` note."
        )
    if (
        not src_pkgs
        or any(p.endswith((".gni", ".bzl", "MODULE.bazel")) for p in changed_set)
    ):
        return None
    changed_pkgs = set()
    for f in changed_set:
        opkg = _owning_pkg_dir(f)
        if opkg:
            changed_pkgs.update(_pkg_dir_variants(opkg))
    for pkg_d in src_pkgs:
        if pkg_d not in overlaid_tdirs:
            return None
        if _has_pkg_bazel_build(pkg_d):
            return None
        pkg_vars = _pkg_dir_variants(pkg_d)
        if any(_path_in_pkg_dirs(f, pkg_vars) for f in changed_set):
            return None
        raw_gn = read(f"{pkg_d}/BUILD.gn")
        if not raw_gn and not pkg_d.startswith("build/secondary/"):
            raw_gn = read(f"build/secondary/{pkg_d}/BUILD.gn")
        gn_txt = gn_code(raw_gn or "")
        for raw_s in re.findall(r'"([^"]+)"', gn_txt):
            dep_d = label_dir(raw_s, pkg_d)
            if dep_d and dep_d in changed_pkgs:
                return None
    _record_preexisting_gn_failure_pkgs(_expand_pkgs_for_preexisting_record(src_pkgs))
    shown = " ".join(f"//{d}" for d in src_pkgs)
    return (
        f"the failing GN compilation in unmigrated target package(s) ({shown}) "
        "occurs in untouched source files with no dependency on any changed package, "
        "so it is pre-existing at unmodified HEAD. Leave the broken package "
        "unmigrated for a separate precursor CL (see scoping_changelists.md "
        "Section 3.E) and do not dispute this `INFO` note."
    )


# Detect Bazel failures confined to external repository targets outside the main repo.
FROM_FULL_TARGET = re.compile(r"\(from target (@@?[\w.~+-]*)?(//[^\s)]+)\)")


# Collect header directory prefixes from third_party_target_map.json external repos.
def _external_repo_header_prefixes():
    prefixes = set()
    map_path = os.path.join(
        workdir, "build", "tools", "bazel2gn", "third_party_target_map.json"
    )
    try:
        with open(map_path, encoding="utf-8") as mf:
            mapping = json.load(mf)
        for gn_lbl in mapping.values():
            if isinstance(gn_lbl, str) and gn_lbl.startswith("//third_party/"):
                sub = gn_lbl[len("//third_party/") :].split(":", 1)[0].strip("/")
                if sub:
                    prefixes.add(sub.split("/", 1)[0])
    except (OSError, ValueError):
        pass
    return prefixes


# Collect compile error/fatal-error diagnostic lines in Bazel output that are not inside
# an external repository (`external/...`).
def _main_repo_compile_diag_lines(output):
    return [
        ln
        for ln in output.splitlines()
        if (": error:" in ln or ": fatal error:" in ln) and "external/" not in ln
    ]


# Match a `<subdir>/<header>` file-not-found diagnostic, capturing the top-level subdir.
_SUBDIR_HEADER_NOT_FOUND = re.compile(
    r"['\"<]([A-Za-z0-9_+-]+)/[^'\">]+['\">] file not found"
)


# Detect whether every non-external compile diagnostic in Bazel output is an
# angled or subdirectory header-not-found error from an external repository
# lacking `includes` in its upstream BUILD.bazel.
def _only_ext_angled_include_main_diags(output):
    non_ext = _main_repo_compile_diag_lines(output)
    if not non_ext:
        return True
    ext_prefixes = _external_repo_header_prefixes()
    for ln in non_ext:
        if "file not found with <angled> include" in ln:
            continue
        m_hdr = _SUBDIR_HEADER_NOT_FOUND.search(ln)
        if m_hdr and m_hdr.group(1) in ext_prefixes:
            continue
        return False
    return True


# Check whether a GN `bazel_test_suite` pattern pulls the migrated packages' Bazel tests
# into `fx build` on presubmit builders, or the change adds a reference to one of their
# labels (e.g. in the `tests` of a `bazel_test_suite()`).
def _migrated_bazel_tests_selected():
    if _selected_bazel_tests:
        return True
    for rel_f in changed:
        base_f = os.path.basename(rel_f)
        if base_f not in ("BUILD.bazel", "BUILD.gn"):
            continue
        diff_txt = "\n".join(git_diff_path_lines(rel_f, "-U0", change_base))
        for raw_ln in diff_txt.splitlines():
            if not raw_ln.startswith("+") or raw_ln.startswith("+++"):
                continue
            added = raw_ln[1:].strip()
            if any(f"//{d}:" in added for d in dirs):
                return True
    return False


# Collect third-party external repository targets inferred when main-repo C/C++ compile
# actions fail exclusively on angled/subdir includes from an external repo lacking `includes`.
def _matched_ext_angled_include_prefixes(output):
    non_ext = _main_repo_compile_diag_lines(output)
    if not non_ext or not _only_ext_angled_include_main_diags(output):
        return []
    ext_prefixes = _external_repo_header_prefixes()
    matched = []
    for ln in non_ext:
        m_hdr = _SUBDIR_HEADER_NOT_FOUND.search(ln)
        if m_hdr and m_hdr.group(1) in ext_prefixes:
            pref = f"//third_party/{m_hdr.group(1)}"
            if pref not in matched:
                matched.append(pref)
    return matched


def external_repo_bazel_failure(output):
    full_matches = FROM_FULL_TARGET.findall(output)
    if not full_matches:
        return None
    ext_targets = []
    main_targets = []
    for repo_prefix, pkg_label in full_matches:
        repo_name = (repo_prefix or "").lstrip("@")
        if repo_name:
            full_lbl = f"{repo_prefix}{pkg_label}"
            if full_lbl not in ext_targets:
                ext_targets.append(full_lbl)
        else:
            if pkg_label not in main_targets:
                main_targets.append(pkg_label)
    inferred_ext = _matched_ext_angled_include_prefixes(output) if not ext_targets else []
    effective_ext = ext_targets or inferred_ext
    if not effective_ext:
        return None
    if main_targets and not _only_ext_angled_include_main_diags(output):
        return None
    for m in LOCATION.finditer(output):
        loc_path = m.group(1).replace("../../", "", 1)
        if loc_path.startswith(workdir + "/"):
            loc_path = loc_path[len(workdir) + 1 :]
        if "external/" in loc_path:
            continue
        if (
            any(loc_path == d or loc_path.startswith(d + "/") for d in dirs)
            or loc_path in changed_set
        ):
            if not _only_ext_angled_include_main_diags(output):
                return None
    shown_ext = " ".join(effective_ext)
    return (
        f"all failing Bazel compile/link actions are inside external repository target(s) "
        f"({shown_ext}) outside the main checkout, while all main-repository targets in "
        "the migrated package(s) analyzed cleanly. Upstream external `BUILD.bazel` files "
        "under `third_party/` cannot be edited in a scoped package migration CL "
        "(`scoping_changelists.md`). Keep the migrated `BUILD.bazel` targets, set "
        "`disputed_findings` to `[]`, and list only exit-0 commands in commit `Test:` "
        "footers and `CoderReport.test_footers` (such as `Test: fx lint` "
        "or `Test: fx bazel build --config=host` when host-compatible)."
    )


# Return targeted remediation when gn_build fails inside an upstream external repository
# only because a `bazel_test_suite` pattern selects a dual-built package's Bazel test.
def wired_suite_external_repo_remediation(step_name, output):
    if step_name not in ("gn_build", "gn_build_dependents"):
        return None
    if not _migrated_bazel_tests_selected():
        return None
    if not external_repo_bazel_failure(output):
        return None
    has_sentinel = any(
        "## BAZEL2GN SENTINEL" in (read(f"{d}/BUILD.gn") or "") for d in dirs
    )
    if not has_sentinel:
        return None
    explanation = (
        "All failing compile/link actions are in upstream external repository targets under "
        "`third_party/` (outside the main repository), which were pulled into `fx build` only "
        "because a GN `bazel_test_suite()` `tests` pattern selects this dual-built package's "
        "Bazel test. Because `BUILD.gn` retains `## BAZEL2GN SENTINEL`, the generated GN test "
        "package already builds and runs in `fx build` via GN. "
    )
    # Same verdict and remediation as cq_reachability / migration_sanity
    # (planter_check_lib.external_repo_blocked_test_remediation).
    if _pcl is not None and hasattr(_pcl, "external_repo_blocked_test_remediation"):
        shared = " ".join(
            _pcl.external_repo_blocked_test_remediation(d, "the Bazel test") for d in dirs
        )
    else:
        shared = (
            "Keep the migrated `BUILD.bazel` targets synced with `BUILD.gn` and list only "
            "exit-0 commands in commit `Test:` footers and `CoderReport.test_footers`."
        )
    return (
        explanation
        + shared
        + " Do not dispute this failure; if cq_reachability or migration_sanity still asks to "
        "export the Bazel test, dispute only that finding as a check contradiction (once no "
        "other blocking findings remain), citing this external-repository failure."
    )


# Match Bazel action/source missing-input-file errors and their summary count lines.
_BAZEL_MISSING_INPUT_FILE = re.compile(
    r"^ERROR:\s+(?:(?P<build_file>[^:\s]+):\d+:\d+:?\s+.*?\bfailed:\s+)?"
    r"missing input file '(?P<label>(?:@@?[\w.~+-]*)?//[^']+)'\s*$"
)
_BAZEL_MISSING_INPUT_COUNT = re.compile(
    r"^ERROR:\s+(?P<build_file>[^:\s]+):\d+:\d+:?\s+.*?\bfailed:\s+"
    r"\d+\s+input file\(s\) do not exist\b"
)
_BAZEL_REPO_LABEL = re.compile(
    r"^(?:@@?(?P<repo>[\w.~+-]*))?//(?P<pkg>[^:]*):(?P<target>.+)$"
)


# Check that a Bazel BUILD file path in a missing-input-file error is untouched and outside
# the changed packages (or inside an external repository when MODULE.bazel is unchanged).
def _is_untouched_unrelated_bazel_build_file(raw_bf, changed_pkgs):
    norm_bf = _norm_regenerator_workspace_path(raw_bf)
    if not norm_bf:
        return False
    if norm_bf.startswith("external/") or "/external/" in f"/{norm_bf}":
        return "MODULE.bazel" not in changed_set
    if norm_bf.startswith(("out/", "bazel-out/")):
        return False
    bf_pkg = os.path.dirname(norm_bf).strip("/")
    if norm_bf in changed_set or (bf_pkg and bf_pkg in changed_pkgs):
        return False
    if bf_pkg and any(bf_pkg == d or bf_pkg.startswith(d + "/") for d in dirs):
        return False
    if git_pathspec_lines(["diff", "--name-only", change_base], norm_bf):
        return False
    if _existed_at_change_base(norm_bf):
        return True
    abs_bf = os.path.join(workdir, norm_bf)
    if not os.path.isfile(abs_bf):
        return False
    main_top = "".join(git_lines(["rev-parse", "--show-toplevel"]))
    try:
        bf_top = subprocess.check_output(
            ["git", "-C", os.path.dirname(abs_bf), "rev-parse", "--show-toplevel"],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
    except Exception:
        return False
    return bool(
        bf_top and main_top and os.path.realpath(bf_top) != os.path.realpath(main_top)
    )


# Validate a missing-input-file label is outside the change and absent on disk, returning
# a display path or None if the missing file could be caused by this change.
def _resolve_unrelated_missing_input(raw_label, changed_pkgs):
    m_lbl = _BAZEL_REPO_LABEL.match((raw_label or "").strip())
    if not m_lbl:
        return None
    repo_name = (m_lbl.group("repo") or "").strip()
    if repo_name:
        return raw_label if "MODULE.bazel" not in changed_set else None
    pkg_dir = m_lbl.group("pkg").strip("/")
    file_part = m_lbl.group("target").lstrip("/")
    if not file_part:
        return None
    rel_file = (
        os.path.normpath(os.path.join(pkg_dir, file_part)).strip("/")
        if pkg_dir
        else os.path.normpath(file_part).strip("/")
    )
    if not rel_file or rel_file.startswith(".."):
        return None
    if os.path.exists(os.path.join(workdir, rel_file)):
        return None
    if _existed_at_change_base(rel_file):
        return None
    if rel_file in changed_set or (pkg_dir and pkg_dir in changed_pkgs):
        return None
    if any(
        rel_file == d
        or rel_file.startswith(d + "/")
        or (pkg_dir and (pkg_dir == d or pkg_dir.startswith(d + "/")))
        for d in dirs
    ):
        return None
    if git_pathspec_lines(["diff", "--name-only", change_base], rel_file):
        return None
    return rel_file


# Check whether a Bazel step (or Ninja-invoked Bazel action) failed solely on missing
# input source file(s) in untouched package(s) outside the changed packages (for example,
# an out-of-sync submodule or subrepository in the checkout).
def unrelated_bazel_missing_input_file(output, require_bazel_ninja_failed=False):
    if any(
        p.endswith((".bzl", "MODULE.bazel"))
        and p not in ("sdk/atom_lists.bzl", "build/bazel/rules/rust/generate_unit_tests.bzl")
        for p in changed
    ):
        return None
    if re.search(
        r"Analysis of target .* failed|Traceback \(most recent call last\)",
        output,
        re.I,
    ):
        return None
    lines = output.splitlines()
    if require_bazel_ninja_failed:
        failed_indices = [i for i, l in enumerate(lines) if l.startswith("FAILED:")]
        if not failed_indices:
            return None
        for idx in failed_indices:
            nxt = lines[idx + 1] if idx + 1 < len(lines) else ""
            if "bazel_ninja_delayed_actions.py" not in nxt and "bazel_action.py" not in nxt:
                return None
    err_lines = [
        l.strip()
        for l in lines
        if l.strip().startswith("ERROR:")
        and not l.strip().startswith("ERROR: Build did NOT complete successfully")
    ]
    if not err_lines:
        return None
    changed_pkgs = {_owning_pkg_dir(f) for f in changed_set}
    missing_files = []
    for line_txt in err_lines:
        m_file = _BAZEL_MISSING_INPUT_FILE.match(line_txt)
        if m_file:
            raw_bf = m_file.group("build_file")
            if raw_bf and not _is_untouched_unrelated_bazel_build_file(raw_bf, changed_pkgs):
                return None
            resolved = _resolve_unrelated_missing_input(m_file.group("label"), changed_pkgs)
            if not resolved:
                return None
            if resolved not in missing_files:
                missing_files.append(resolved)
            continue
        m_cnt = _BAZEL_MISSING_INPUT_COUNT.match(line_txt)
        if m_cnt:
            if not _is_untouched_unrelated_bazel_build_file(
                m_cnt.group("build_file"), changed_pkgs
            ):
                return None
            continue
        return None
    if not missing_files:
        return None
    shown = " ".join(missing_files)
    return (
        f"Bazel failed on missing input file(s) ({shown}) in untouched package(s) "
        "outside the changed packages (out-of-sync submodule or subrepository in the "
        "checkout). Do not edit unrelated packages or report this pre-existing failure "
        "in `disputed_findings` (keep only verified `review_diff` disputes if any, "
        "otherwise set `disputed_findings` to `[]`), and list only exit-0 verification "
        "commands in commit `Test:` footers and `CoderReport.test_footers`; the "
        "changed packages are still verified by the remaining steps."
    )


def unrelated_bazel_failure(output):
    """Returns a note when `fx build` failed only in Bazel actions of targets that live in another git
    repository than the change and have no Bazel dependency path to any changed package (typically a
    checkout whose repositories are out of sync), in external repository targets whose upstream
    BUILD.bazel lacks Fuchsia target deps, or in native GN/Ninja actions whose transitive deps do
    not include any changed package, else None."""
    if not _migrated_bazel_tests_selected():
        ext_note = external_repo_bazel_failure(output)
        if ext_note:
            return ext_note
    targets = sorted(set(FROM_TARGET.findall(output)))
    if not targets:
        missing_note = unrelated_bazel_missing_input_file(
            output, require_bazel_ninja_failed=True
        )
        if missing_note:
            return missing_note
        return unrelated_gn_ninja_failure(output)
    if not bazel_dirs:
        return None
    if any(p.endswith((".bzl", "MODULE.bazel")) for p in changed):
        return None
    lines = output.splitlines()
    for i, l in enumerate(lines):
        if l.startswith("FAILED:") and not (i + 1 < len(lines) and "bazel_ninja_delayed_actions.py" in lines[i + 1]):
            return None
    main_top = "".join(git_lines(["rev-parse", "--show-toplevel"]))
    for t in targets:
        path = os.path.join(workdir, t[2:].split(":")[0])
        if not os.path.isdir(path):
            return None
        try:
            top = subprocess.check_output(["git", "-C", path, "rev-parse", "--show-toplevel"],
                                          stderr=subprocess.DEVNULL, text=True).strip()
        except Exception:
            return None
        if not top or os.path.realpath(top) == os.path.realpath(main_top):
            return None
    expr = "somepath(set({}), set({}))".format(" ".join(targets), " ".join(f"//{d}:*" for d in bazel_dirs))
    try:
        proc = subprocess.run([fx, "bazel", "query", expr], cwd=workdir, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, text=True, timeout=900)
    except subprocess.TimeoutExpired:
        return None
    if proc.returncode != 0 or proc.stdout.strip():
        return None
    return (f"the failing Bazel targets ({' '.join(targets)}) are in another git repository and have no "
            "dependency path to a changed package, so the failure predates the change (out-of-sync checkout). "
            "Do not edit them; the changed packages are still verified by the remaining steps.")


# Check whether a `bazel_build_host` or `bazel_build_fuchsia` failure is solely in
# source compilation of untouched source files for a target (upstream dependency or
# bazel2gn-verified unconfigured dead-code package) that is not built for that
# platform in the configured GN graph (<build dir>/ninja_outputs.json).
def unrelated_upstream_bazel_compile_failure(step_name, output):
    targets = sorted(set(FROM_TARGET.findall(output)))
    if not targets:
        return None
    if re.search(
        r"no such (?:target|package)|is not visible|Unable to load|"
        r"cycle in dependency graph|Analysis of target .* failed|"
        r"Traceback \(most recent call last\)",
        output,
        re.I,
    ):
        return None
    err_lines = [
        l.strip()
        for l in output.splitlines()
        if l.strip().startswith("ERROR:")
        and not l.strip().startswith("ERROR: Build did NOT complete successfully")
    ]
    if not err_lines or any("(from target " not in l for l in err_lines):
        return None
    toolchains, _ = load_toolchains()
    if toolchains is None:
        return None
    changed_pkgs = {_owning_pkg_dir(f) for f in changed_set}
    t_pkgs = set()
    for t in targets:
        t_pkg, t_name = _split_bazel_label(t)
        if not t_pkg or not t_name:
            return None
        tc_keys = toolchains.get(f"//{t_pkg}:{t_name}", [])
        if step_name == "bazel_build_host":
            if any("host" in k for k in tc_keys):
                return None
        else:
            if any("host" not in k for k in tc_keys):
                return None
        if t_pkg in dirs or t_pkg in changed_pkgs:
            if "shac_check" in failed or not _existed_at_change_base(f"{t_pkg}/BUILD.gn"):
                return None
            gn_txt = read(f"{t_pkg}/BUILD.gn") or ""
            if "## BAZEL2GN SENTINEL" not in gn_txt:
                return None
            for gn_nm in gn_blocks(gn_txt):
                gn_keys = toolchains.get(f"//{t_pkg}:{gn_nm}", [])
                if step_name == "bazel_build_host" and any("host" in k for k in gn_keys):
                    return None
                if step_name != "bazel_build_host" and any("host" not in k for k in gn_keys):
                    return None
        else:
            if not _existed_at_change_base(f"{t_pkg}/BUILD.bazel"):
                return None
        t_pkgs.add(t_pkg)
    ws_marker = "/gen/build/bazel/workspace/"
    src_exts = (".rs", ".cc", ".c", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".go")
    has_upstream_src_loc = False
    for m in LOCATION.finditer(output):
        loc_path = m.group(1).replace("../../", "", 1)
        if loc_path.startswith(workdir + "/"):
            loc_path = loc_path[len(workdir) + 1 :]
        if ws_marker in loc_path:
            loc_path = loc_path.split(ws_marker, 1)[1]
        loc_path = os.path.normpath(loc_path).strip("/")
        if loc_path.startswith(("bazel-out/", "external/", "out/")):
            continue
        if os.path.basename(loc_path) in ("BUILD.bazel", "BUILD.gn") or loc_path.endswith(
            (".bzl", ".gni")
        ):
            continue
        if loc_path in changed_set:
            return None
        loc_pkg = _owning_pkg_dir(loc_path)
        in_failing_target_pkg = loc_pkg in t_pkgs or any(
            loc_path == p or loc_path.startswith(p + "/") for p in t_pkgs
        )
        if not in_failing_target_pkg and (loc_pkg in dirs or loc_pkg in changed_pkgs):
            return None
        if loc_path.endswith(src_exts):
            if not _existed_at_change_base(loc_path):
                return None
            if in_failing_target_pkg:
                has_upstream_src_loc = True
    if not has_upstream_src_loc:
        return None
    return (
        f"the failing Bazel target(s) ({' '.join(targets)}) are not built for "
        "this platform in the configured GN graph (<build dir>/ninja_outputs.json) "
        "and fail with pre-existing source compilation errors in untouched source "
        "files. Do not edit source files (`build_only_scope`) or report this "
        "pre-existing failure in `disputed_findings` (set `disputed_findings` to "
        "`[]` in `CoderReport`); the migrated packages are verified by "
        "`shac_check` and the remaining steps."
    )


def _modified_lines_since_base(p):
    lines = set()
    repo_rel = _to_repo_path(p)
    if not repo_rel:
        return lines
    try:
        diff_out = subprocess.check_output(
            ["git", "-C", git_root, "diff", "-U0", change_base, "--", repo_rel],
            stderr=subprocess.DEVNULL,
            text=True,
        )
    except Exception:
        return lines
    for m in re.finditer(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@", diff_out, re.M):
        start = int(m.group(1))
        count = int(m.group(2)) if m.group(2) is not None else 1
        if count > 0:
            lines.update(range(start, start + count))
        elif start > 0:
            lines.add(start)
    return lines


def _top_level_starlark_spans(p):
    text = read(p)
    if not text:
        return []
    try:
        tree = ast.parse(text)
    except SyntaxError:
        return []
    spans = []
    for stmt in tree.body:
        start_ln = getattr(stmt, "lineno", 0) or 0
        end_ln = getattr(stmt, "end_lineno", start_ln) or start_ln
        if start_ln > 0:
            spans.append((start_ln, max(start_ln, end_ln)))
    return spans


# Check whether a file outside `target_dirs` was introduced or modified by a stacked
# prerequisite commit above `origin/main` and received at most collateral edits in
# the current change.
def _is_collateral_stacked_parent_file(p):
    pkg_d = os.path.dirname(p).strip("/")
    if _path_in_pkg_dirs(p, target_dirs):
        return False
    if _owned_by_stacked_parent_commit(p):
        return True
    if not _existed_at_change_base(p):
        return False
    if os.path.basename(p) == "BUILD.bazel" and _has_substantive_bazel_target_change(pkg_d):
        return False
    mb = (git_lines(["merge-base", "origin/main", "HEAD"]) or [""])[0]
    if mb and git_pathspec_lines(["log", "--format=%H", f"{mb}..HEAD~1"], p):
        return True
    return False


# Check whether a `bazel_build_fuchsia` or `bazel_build_host` failure is solely a
# package-loading or Starlark evaluation error in an untouched prerequisite package
# from a stacked parent commit above `origin/main`.
_PKG_LOAD_BZL_ERR = re.compile(
    r"error loading package '([^']+)': "
    r"(?:cannot load|Unable to load package for) '([^']+)':"
)
# Starlark traceback frames in a BUILD.bazel file; the captured path is normalized to
# checkout-relative by `_norm_regenerator_workspace_path`.
_STARLARK_TB_BUILD_FILE = re.compile(
    r'File "([^"\s]+/BUILD\.bazel)"'
    r",\s*line\s+\d+"
)


def _stacked_parent_pkg_eval_failure(output, err_lines):
    tb_pkgs = []
    for m in _STARLARK_TB_BUILD_FILE.finditer(output):
        rel_bz = _norm_regenerator_workspace_path(m.group(1))
        pkg_d = os.path.dirname(rel_bz).strip("/")
        if not pkg_d or pkg_d in target_dirs:
            return None
        if not _is_collateral_stacked_parent_file(rel_bz):
            return None
        if pkg_d not in tb_pkgs:
            tb_pkgs.append(pkg_d)
    if not tb_pkgs:
        return None
    for line_txt in err_lines:
        if re.search(
            r"Traceback \(most recent call last\)|"
            r"Analysis of target .* failed; build aborted",
            line_txt,
            re.I,
        ):
            continue
        if any(
            f"package '{dp}'" in line_txt
            or f"'//{dp}:" in line_txt
            or f"/{dp}/BUILD.bazel" in line_txt
            or line_txt.startswith(f"ERROR: {dp}/BUILD.bazel")
            for dp in tb_pkgs
        ):
            continue
        return None
    joined = " ".join(f"{dp}/BUILD.bazel" for dp in tb_pkgs)
    return (
        f"the failing Bazel package evaluation(s) ({joined}) originate from untouched "
        "prerequisite `BUILD.bazel` file(s) in unlanded stacked parent commit(s) above "
        "`origin/main` rather than this change. Do not rewrite unrelated rules in "
        "prerequisite commits here (update the prerequisite CL separately so downstream "
        "cherry-picks apply cleanly), ensure commit `Test:` footers use runnable "
        "verification commands that exit 0 (such as `fx build //<dir>:tests`), "
        "and set `disputed_findings` to `[]` in `CoderReport`."
    )


def unrelated_stacked_parent_bazel_load_failure(step_name, output):
    _ = step_name
    err_lines = [
        l.strip()
        for l in output.splitlines()
        if l.strip().startswith("ERROR:")
        and not l.strip().startswith("ERROR: Build did NOT complete successfully")
    ]
    if not err_lines:
        return None
    eval_note = _stacked_parent_pkg_eval_failure(output, err_lines)
    if eval_note:
        return eval_note
    failing_pkgs = []
    for line_txt in err_lines:
        m = _PKG_LOAD_BZL_ERR.search(line_txt)
        if not m:
            return None
        pkg_d = m.group(1).strip("/")
        bzl_lbl = m.group(2).strip()
        if not pkg_d or pkg_d in target_dirs:
            return None
        bz_rel = f"{pkg_d}/BUILD.bazel"
        if not _is_collateral_stacked_parent_file(bz_rel):
            return None
        base_src = git_show_text(change_base, bz_rel)
        if base_src is None:
            return None
        if bzl_lbl not in base_src:
            return None
        if bz_rel not in failing_pkgs:
            failing_pkgs.append(bz_rel)
    if not failing_pkgs:
        return None
    joined = " ".join(failing_pkgs)
    return (
        f"the failing Bazel package load(s) ({joined}) originate from untouched "
        "`load(...)` statements in unlanded stacked prerequisite commit(s) above "
        "`origin/main` rather than this change. Do not rewrite unrelated rules in "
        "prerequisite commits here (update the prerequisite CL separately so "
        "downstream cherry-picks apply cleanly), ensure commit `Test:` footers use "
        "runnable verification commands that exit 0 (such as `fx build //<dir>:tests`), "
        "and set `disputed_findings` to `[]` in `CoderReport`."
    )


def _is_unchanged_preexisting_warning(p, line_num):
    if p not in changed_set or line_num <= 0:
        return False
    if not _existed_at_change_base(p):
        return False
    mod_lines = _modified_lines_since_base(p)
    if not mod_lines:
        return False
    if line_num in mod_lines:
        return False
    if p.endswith((".bazel", ".bzl")):
        for start_ln, end_ln in _top_level_starlark_spans(p):
            if start_ln <= line_num <= end_ln:
                return not any(start_ln <= ln <= end_ln for ln in mod_lines)
    return True


def _path_in_change(p):
    return p in changed_set or _path_in_pkg_dirs(p, dirs)


_GLOB_ALLOWLIST_STALE_ENTRY = re.compile(
    r"^\s*([^\s:;]+)\s+(?:contains no Bazel files that use|doesn't exist|no longer uses)\b"
)


def _shac_finding_in_change(p, msg):
    if _path_in_change(p):
        return True
    repo_p = _to_repo_path(p)
    if (
        p in ("build/bazel/shac/bazel_no_glob.json", "build/bazel/shac/bazel_no_recursive_glob.json")
        or repo_p in ("build/bazel/shac/bazel_no_glob.json", "build/bazel/shac/bazel_no_recursive_glob.json")
    ):
        m_entry = _GLOB_ALLOWLIST_STALE_ENTRY.match(msg or "")
        if not m_entry:
            return True
        entry = m_entry.group(1)
        if entry.endswith("/"):
            entry_dir = _to_workspace_path(os.path.normpath(entry.rstrip("/")))
            return any(f == entry_dir or f.startswith(entry_dir + "/") for f in changed_set) or any(
                d == entry_dir or d.startswith(entry_dir + "/") or entry_dir.startswith(d + "/")
                for d in dirs
            )
        return _path_in_change(_to_workspace_path(os.path.normpath(entry)))
    return False


# Check whether every `shac check` finding is `third_party_readme_update` on build-only
# `third_party/` edits in an uncommitted working tree (where `shac` cannot inspect
# `Skip-Readme-Check:` in a commit message yet, while `build_only_scope` forbids editing
# `README.fuchsia` and `commit_message_format` enforces the footer on commit).
def _build_only_third_party_readme_shac_note(finding_lines):
    if not finding_lines:
        return None
    if not all(
        re.match(r"^\[third_party_readme_update/(?:warning|error)\]", l)
        for l in finding_lines
    ):
        return None
    tp_files = [f for f in changed_set if f.startswith("third_party/")]
    if not tp_files:
        return None
    if not all(
        os.path.basename(f) in BUILD_FILE_NAMES or f.endswith(BUILD_FILE_EXTS)
        for f in tp_files
    ):
        return None
    base_sha = (
        git_lines(["rev-parse", "--verify", f"{change_base}^{{commit}}"]) or [""]
    )[0]
    uncommitted_worktree = bool(
        worktree_dirty_vs_head or not head_sha or head_sha == base_sha
    )
    head_msg = "\n".join(git_lines(["log", "-1", "--format=%B", "HEAD"]))
    has_skip_footer = bool(
        re.search(r"(?m)^Skip-Readme-Check:\s*\S", head_msg)
    )
    if not uncommitted_worktree and not has_skip_footer:
        return None
    return (
        "the only failing shac check is `third_party_readme_update` on build-only "
        "`third_party/` file(s), where `build_only_scope` forbids modifying `README.fuchsia` "
        "and `shac` only reads `Skip-Readme-Check:` from committed messages. Include "
        "`Skip-Readme-Check: No version change, Bazel build files only.` in the commit "
        "message footer block and set `disputed_findings` to `[]` in `CoderReport` "
        "(except for any verified `review_diff` false positives)."
    )


# Check whether a `shac check` failure (such as repo-wide `verify_bazel2gn`, stacked
# ancestor commit messages, pre-existing `unchanged_lines_warning_only` warnings on
# untouched targets of modified files, or a stale CIPD `shac` prebuilt older than
# `shac.textproto`'s `min_shac_version`) only reports items outside the task's change.
def unrelated_shac_failure(output):
    m_ver = re.search(
        r'shac:\s*min_shac_version specifies unsupported version\s*"([^"]+)",\s*running\s*(\S+)',
        output,
    )
    if (
        m_ver
        and "shac.textproto" not in changed_set
        and _to_workspace_path("shac.textproto") not in changed_set
    ):
        req_v, cur_v = m_ver.group(1), m_ver.group(2)
        return (
            f"the checkout's local `shac` prebuilt binary ({cur_v}) is older "
            f"than `min_shac_version: \"{req_v}\"` in `shac.textproto` (for example after "
            "rebasing onto a newer `origin/main` revision without updating gitignored CIPD "
            "prebuilts). Do not edit `shac.textproto` or report this pre-existing environment "
            "mismatch in `disputed_findings` (set `disputed_findings` to `[]` in `CoderReport` "
            "and omit `fx lint` from `Test:` footers when `modified_files` is non-empty and "
            "`fx lint` exits non-zero); `bazel_shac_lint` and the remaining steps still verify "
            "the change."
        )
    if not dirs or any(
        p.startswith(("scripts/shac/", "build/tools/bazel2gn/")) for p in changed
    ):
        return None
    if re.search(r"^shac:\s*fail:|Traceback \(most recent call last\):", output, re.M):
        return None
    finding_lines = [
        l for l in output.splitlines()
        if re.match(r"^\[[\w_-]+/(?:warning|error)\]", l)
    ]
    if not finding_lines:
        return None
    tp_readme_note = _build_only_third_party_readme_shac_note(finding_lines)
    if tp_readme_note:
        return tp_readme_note
    parsed_findings = []
    for l in finding_lines:
        m = SHAC_FINDING.match(l)
        if not m:
            return None
        if m.group(2) in ("warning", "error"):
            parsed_findings.append((
                m.group(1),
                m.group(2),
                m.group(3),
                m.group(4),
                int(m.group(5) or 0),
                m.group(6) or "",
            ))
    if not parsed_findings:
        return None
    change_base_sha = (git_lines(["rev-parse", "--verify", f"{change_base}^{{commit}}"]) or [""])[0]
    unrelated_items = []
    unchanged_line_warnings = []
    for _, level, commit_sha, raw_path, line_num, msg_text in parsed_findings:
        if commit_sha:
            if (
                head_sha
                and change_base_sha
                and head_sha != change_base_sha
                and not worktree_dirty_vs_head
                and (not uploaded_commit_env or head_sha != uploaded_commit_env)
                and head_sha.startswith(commit_sha)
            ):
                return None
            item = f"Commit {commit_sha}"
            if item not in unrelated_items:
                unrelated_items.append(item)
            continue
        p = _shac_output_path_to_workspace(raw_path or "")
        if not p or p.startswith("out/"):
            return None
        in_change = _shac_finding_in_change(p, msg_text)
        if not in_change or _owned_by_stacked_parent_commit(p):
            if p not in unrelated_items:
                unrelated_items.append(p)
            continue
        if (
            level == "warning" or _is_collateral_stacked_parent_file(p)
        ) and _is_unchanged_preexisting_warning(p, line_num):
            loc = f"{p}:{line_num}"
            if loc not in unchanged_line_warnings:
                unchanged_line_warnings.append(loc)
            continue
        return None
    if unrelated_items and not unchanged_line_warnings:
        joined = " ".join(unrelated_items)
        return (
            f"the failing shac check item(s) ({joined}) are outside the changed "
            "packages/commits and were not modified by this change, so the failure "
            "predates the change (e.g. upstream verify_bazel2gn drift or parent commit). "
            "Do not edit unrelated packages or report this pre-existing failure in "
            "`disputed_findings` (set `disputed_findings` to `[]` in `CoderReport` and "
            "omit `fx lint` from `Test:` footers when it exits non-zero); "
            "the changed packages are still verified by the remaining steps."
        )
    if unchanged_line_warnings and not unrelated_items:
        joined = " ".join(unchanged_line_warnings)
        return (
            f"the failing shac check warning(s) ({joined}) are on unchanged lines/targets "
            "of pre-existing file(s) outside the modified hunks (e.g. unchanged_lines_warning_only), "
            "so they predate this change and do not block Gerrit CQ. "
            "Do not edit untouched pre-existing targets; the modified lines and changed packages "
            "are still verified."
        )
    if unrelated_items or unchanged_line_warnings:
        joined = " ".join(unrelated_items + unchanged_line_warnings)
        return (
            f"the failing shac check finding(s) ({joined}) are either outside the changed "
            "packages/commits or warnings on unchanged lines/targets of pre-existing file(s) "
            "outside the modified hunks, so they predate this change. "
            "Do not edit unrelated packages or untouched pre-existing targets; the modified lines "
            "and changed packages are still verified."
        )
    return None


# Check whether every `shac check` finding is a HEAD commit-message finding on planter's own
# single-line `[DO NOT SUBMIT/REVIEW]` banner (longer than shac's 72-column body wrap).
# Planter inserts and strips that banner itself and commit_message_format forbids wrapping or
# editing it, so such findings must not block the coder (who could only delete the banner).
PLANTER_BANNER = (
    "[DO NOT SUBMIT/REVIEW] waiting on uploader acknowledgement of planter findings"
)


def planter_banner_only_shac_failure(output):
    finding_lines = [
        l for l in output.splitlines()
        if re.match(r"^\[[\w_-]+/(?:warning|error)\]", l)
    ]
    if not finding_lines or not head_sha:
        return None
    try:
        raw_msg = subprocess.check_output(
            ["git", "-C", git_root, "log", "-1", "--format=%B", "HEAD"],
            stderr=subprocess.DEVNULL, text=True,
        )
    except Exception:
        return None
    msg_lines = raw_msg.splitlines()
    banner_lns = {i + 1 for i, l in enumerate(msg_lines) if l.rstrip() == PLANTER_BANNER}
    if not banner_lns:
        return None
    for l in finding_lines:
        m = SHAC_FINDING.match(l)
        # Only commit findings on HEAD whose line is the banner line qualify.
        if not m or not m.group(3) or not head_sha.startswith(m.group(3)):
            return None
        if not m.group(5) or int(m.group(5)) not in banner_lns:
            return None
    return (
        "the only failing shac check finding(s) are on planter's own single-line "
        f"`{PLANTER_BANNER}` commit-message banner. Planter adds and strips that banner "
        "itself; leave it on one unmodified line (do not wrap or delete it) and do not "
        "report this as a machinery conflict."
    )

# Return any GN prerequisite targets needed before running `bazel_build_fuchsia`.
# `@fuchsia_platform_sysroot` symlinks to Ninja sysroot outputs (such as `libc.so`,
# `libzircon.so`, and `Scrt1.o`) that `regenerator.py` initializes as 0-byte
# placeholders until `//zircon/public/sysroot_sdk:sysroot_for_fuchsia_platform`
# is built (matching `tools/devshell/build` for `--fuchsia_platform`).
def fuchsia_platform_gn_prereqs():
    if not fuchsia_bazel_dirs:
        return []
    toolchains, _ = load_toolchains()
    if toolchains is None:
        return []
    prereqs = []
    for cand in (
        "//build/bazel:generate_main_workspace",
        "//zircon/public/sysroot_sdk:sysroot_for_fuchsia_platform",
    ):
        if cand in toolchains:
            prereqs.append(cand)
    return prereqs


# Temporarily strip stale `# planter-managed` label entries from `<build dir>/args.gn`
# during build/test steps when their GN target was removed from `<pkg>/BUILD.gn`
# (or is host-only under `target_labels`), restoring original `args.gn` bytes afterward.
import atexit

_PLANTER_MANAGED_COMMENT_RE = re.compile(r"#\s*planter-managed\b", re.I)
_ARGS_GN_LABEL_ASSIGN_RE = re.compile(r"^\s*([A-Za-z_]\w*_labels)\s*(\+?=|-=)")
_swapped_args_gn_state = []


def _blank_gn_comments_bv(text):
    return re.sub(
        r'("(?:\\.|[^"\\])*")|#[^\n]*',
        lambda m: m.group(1) or " " * len(m.group(0)),
        text,
    )


def _gn_closing_brace_bv(code, open_idx):
    depth, in_str, idx = 0, False, open_idx
    while idx < len(code):
        ch = code[idx]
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
            if depth == 0:
                return idx
        idx += 1
    return len(code)


def _args_gn_bracket_delta(clean_line):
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


def _consume_args_gn_stmt(raw_lines, start):
    n = len(raw_lines)
    clean_first = _blank_gn_comments_bv(raw_lines[start])
    depth = _args_gn_bracket_delta(clean_first)
    needs_rhs = bool(re.search(r"(?<![=!<>])=\s*$", clean_first))
    idx = start + 1
    while idx < n and (depth > 0 or needs_rhs):
        clean_ln = _blank_gn_comments_bv(raw_lines[idx])
        depth = max(0, depth + _args_gn_bracket_delta(clean_ln))
        needs_rhs = bool(re.search(r"(?<![=!<>])=\s*$", clean_ln))
        idx += 1
    return idx


def _pos_inside_is_host_gn_block(clean_code, pos):
    for mh in re.finditer(r"\bif\s*\(\s*is_host\b[^{]*\{", clean_code):
        brace_i = mh.end() - 1
        end_i = _gn_closing_brace_bv(clean_code, brace_i)
        if brace_i < pos < end_i:
            return True
    return False


def _planter_args_gn_label_resolves(raw_lbl, var_name):
    has_tc = "(" in raw_lbl
    lbl = raw_lbl.split("(", 1)[0].strip()
    if not lbl.startswith("//"):
        return True
    path_part, sep, name_part = lbl[2:].partition(":")
    pkg = path_part.strip("/")
    t_name = name_part if sep else os.path.basename(pkg)
    if not t_name:
        return True
    gn_rel = os.path.join(pkg, "BUILD.gn") if pkg else "BUILD.gn"
    gn_path = os.path.join(workdir, gn_rel)
    if not os.path.isfile(gn_path) and pkg and not pkg.startswith("build/secondary/"):
        gn_path = os.path.join(workdir, "build", "secondary", gn_rel)
    if not os.path.isfile(gn_path):
        return False
    try:
        with open(gn_path, "r", encoding="utf-8") as gf:
            raw_gn = gf.read()
    except OSError:
        return False
    clean = _blank_gn_comments_bv(raw_gn)
    cand_names = [t_name]
    if re.search(r"\bwith_unit_tests\s*=\s*true\b", clean):
        if t_name.endswith("_test") and len(t_name) > 5:
            cand_names.append(t_name[:-5])
        elif t_name.endswith("_tests") and len(t_name) > 6:
            cand_names.append(t_name[:-6])
    positions = []
    for cname in cand_names:
        pat = r'\b(?!import\b)[A-Za-z_]\w*\(\s*"' + re.escape(cname) + r'"\s*\)'
        for m in re.finditer(pat, clean):
            positions.append(m.start())
    if not positions:
        return False
    if var_name == "target_labels" and not has_tc:
        if re.search(r"\bassert\s*\(\s*is_host\b", clean):
            return False
        if all(_pos_inside_is_host_gn_block(clean, p) for p in positions):
            return False
    return True


def _find_top_args_gn_bracket_spans_bv(clean_stmt):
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


def _strip_pm_comment_from_tail_bv(tail):
    nl = "\n" if tail.endswith("\n") else ""
    body = tail[:-1] if nl else tail
    if _PLANTER_MANAGED_COMMENT_RE.search(body):
        clean_b = _blank_gn_comments_bv(body)
        code_len = len(clean_b.rstrip(" \t"))
        return body[:code_len].rstrip(" \t") + nl
    return tail


def _rewrite_planter_managed_stmt(var_name, op, stmt_lines, whole_stmt_managed=False):
    full_stmt = "".join(stmt_lines)
    clean_full = _blank_gn_comments_bv(full_stmt)
    spans = _find_top_args_gn_bracket_spans_bv(clean_full)
    if not spans:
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
    single_kept_lbls = None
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
            _PLANTER_MANAGED_COMMENT_RE.search(full_stmt[prev_bound:open_idx])
        )
        open_rest_code = clean_full[open_idx + 1 : open_line_end].strip()
        close_pre_code = clean_full[close_line_start:close_idx].strip()
        open_hdr_pm = (
            not same_line_brackets
            and not open_rest_code
            and bool(
                _PLANTER_MANAGED_COMMENT_RE.search(
                    full_stmt[open_idx + 1 : open_line_end]
                )
            )
        )
        close_ftr_pm = (
            not same_line_brackets
            and not close_pre_code
            and last_on_close_line
            and bool(
                _PLANTER_MANAGED_COMMENT_RE.search(
                    full_stmt[close_idx + 1 : close_line_end]
                )
            )
        )
        after_close_pm = last_on_close_line and bool(
            _PLANTER_MANAGED_COMMENT_RE.search(full_stmt[close_line_end:next_bound])
        )
        same_line_pm = same_line_brackets and (
            bool(
                _PLANTER_MANAGED_COMMENT_RE.search(
                    full_stmt[open_idx : close_idx + 1]
                )
            )
            or (
                last_on_close_line
                and bool(
                    _PLANTER_MANAGED_COMMENT_RE.search(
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

        if same_line_brackets:
            if not span_whole_managed:
                single_kept_elems = 1
                continue
            inner_clean = clean_full[open_idx + 1 : close_idx]
            raw_lbls = re.findall(r'"([^"]+)"', inner_clean)
            if not raw_lbls:
                continue
            kept_lbls = [
                lbl
                for lbl in raw_lbls
                if _planter_args_gn_label_resolves(lbl, var_name)
            ]
            if len(kept_lbls) == len(raw_lbls):
                single_kept_elems = len(kept_lbls)
                continue
            changed_any = True
            single_kept_elems = len(kept_lbls)
            single_kept_lbls = kept_lbls
            rep_end = close_line_end if last_on_close_line else close_idx + 1
            tail = out_stmt[close_idx + 1 : rep_end]
            if not kept_lbls and last_on_close_line:
                tail = _strip_pm_comment_from_tail_bv(tail)
            out_stmt = (
                out_stmt[:open_idx] + json.dumps(kept_lbls) + tail + out_stmt[rep_end:]
            )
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
        pm_comments = []
        si = 0
        while si < len(segments):
            seg_txt, chk_ln = segments[si]
            stripped = seg_txt.strip()
            if not stripped:
                if not pm_comments:
                    pending_comments.append(seg_txt)
                else:
                    pm_comments.append(seg_txt)
                si += 1
                continue
            if stripped.startswith("#"):
                if _PLANTER_MANAGED_COMMENT_RE.search(chk_ln) or pm_comments:
                    pm_comments.append(seg_txt)
                else:
                    pending_comments.append(seg_txt)
                si += 1
                continue
            elem_segs = [(seg_txt, chk_ln)]
            edepth = _args_gn_bracket_delta(_blank_gn_comments_bv(seg_txt))
            si += 1
            while si < len(segments) and edepth > 0:
                n_txt, n_chk = segments[si]
                elem_segs.append((n_txt, n_chk))
                edepth = max(
                    0, edepth + _args_gn_bracket_delta(_blank_gn_comments_bv(n_txt))
                )
                si += 1
            elem_pm = (
                span_whole_managed
                or bool(pm_comments)
                or any(_PLANTER_MANAGED_COMMENT_RE.search(c) for _, c in elem_segs)
            )
            keep_elem = True
            if elem_pm:
                elem_clean = "".join(_blank_gn_comments_bv(t) for t, _ in elem_segs)
                elem_lbls = re.findall(r'"([^"]+)"', elem_clean)
                if elem_lbls and not all(
                    _planter_args_gn_label_resolves(lbl, var_name) for lbl in elem_lbls
                ):
                    keep_elem = False
                    dropped_in_span = True
            if keep_elem:
                kept_segs.extend(pending_comments)
                kept_segs.extend(pm_comments)
                kept_segs.extend(t for t, _ in elem_segs)
                kept_elems += 1
            else:
                kept_segs.extend(pending_comments)
            pending_comments = []
            pm_comments = []

        single_kept_elems = kept_elems
        if not dropped_in_span:
            continue
        changed_any = True
        rep_end = close_line_end if last_on_close_line else close_idx + 1
        tail = out_stmt[close_idx + 1 : rep_end]
        if last_on_close_line and (close_pre_code or kept_elems == 0):
            tail = _strip_pm_comment_from_tail_bv(tail)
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
    if pure_list_assign:
        if single_kept_elems == 0:
            return f"{var_name} = []\n" if op == "=" else ""
        if single_kept_lbls is not None:
            return f"{var_name} {op} {json.dumps(single_kept_lbls)}  # planter-managed\n"
    if not out_stmt.endswith("\n"):
        out_stmt += "\n"
    return out_stmt


def _strip_stale_planter_managed_args_gn(raw_args):
    if not _PLANTER_MANAGED_COMMENT_RE.search(raw_args):
        return raw_args
    raw_lines = raw_args.splitlines(keepends=True)
    kept = []
    i = 0
    n = len(raw_lines)
    while i < n:
        line = raw_lines[i]
        if line.lstrip().startswith("#") and _PLANTER_MANAGED_COMMENT_RE.search(line):
            comment_start = i
            while (
                i < n
                and raw_lines[i].lstrip().startswith("#")
                and _PLANTER_MANAGED_COMMENT_RE.search(raw_lines[i])
            ):
                i += 1
            if i < n:
                m_next = _ARGS_GN_LABEL_ASSIGN_RE.match(
                    _blank_gn_comments_bv(raw_lines[i])
                )
                if m_next:
                    var_name, op = m_next.group(1), m_next.group(2)
                    end = _consume_args_gn_stmt(raw_lines, i)
                    rewritten = _rewrite_planter_managed_stmt(
                        var_name, op, raw_lines[i:end], whole_stmt_managed=True
                    )
                    if rewritten == "".join(raw_lines[i:end]):
                        kept.extend(raw_lines[comment_start:end])
                    elif rewritten:
                        if not _PLANTER_MANAGED_COMMENT_RE.search(rewritten) and bool(
                            re.search(r'"[^"]+"', _blank_gn_comments_bv(rewritten))
                        ):
                            kept.extend(raw_lines[comment_start:i])
                        kept.append(rewritten)
                    i = end
                    continue
            kept.extend(raw_lines[comment_start:i])
            continue
        m_stmt = _ARGS_GN_LABEL_ASSIGN_RE.match(_blank_gn_comments_bv(line))
        if m_stmt:
            var_name, op = m_stmt.group(1), m_stmt.group(2)
            end = _consume_args_gn_stmt(raw_lines, i)
            stmt_lines = raw_lines[i:end]
            i = end
            if any(_PLANTER_MANAGED_COMMENT_RE.search(ln) for ln in stmt_lines):
                rewritten = _rewrite_planter_managed_stmt(var_name, op, stmt_lines)
                if rewritten:
                    kept.append(rewritten)
                continue
            kept.extend(stmt_lines)
            continue
        kept.append(line)
        i += 1
    return "".join(kept)


def _restore_swapped_args_gn():
    while _swapped_args_gn_state:
        args_path, orig_bytes = _swapped_args_gn_state.pop()
        tmp_path = None
        try:
            fd, tmp_path = tempfile.mkstemp(
                dir=os.path.dirname(args_path),
                prefix=".planter-args-restore.",
            )
            with os.fdopen(fd, "wb") as af:
                af.write(orig_bytes)
            os.replace(tmp_path, args_path)
        except OSError:
            if tmp_path and os.path.lexists(tmp_path):
                try:
                    os.unlink(tmp_path)
                except OSError:
                    pass


def _swap_stale_planter_args_gn():
    if dry_run or skip_build or not steps:
        return
    bdir = os.environ.get("FUCHSIA_BUILD_DIR", "").strip()
    if not bdir:
        try:
            with open(
                os.path.join(workdir, ".fx-build-dir"),
                "r",
                encoding="utf-8",
            ) as f:
                bdir = f.read().strip()
        except OSError:
            bdir = ""
    if not bdir:
        return
    full_bdir = bdir if os.path.isabs(bdir) else os.path.join(workdir, bdir)
    args_path = os.path.abspath(os.path.join(full_bdir, "args.gn"))
    if not os.path.isfile(args_path):
        return
    try:
        with open(args_path, "rb") as rf:
            orig_bytes = rf.read()
        orig_text = orig_bytes.decode("utf-8")
    except (OSError, UnicodeDecodeError):
        return
    cleaned_text = _strip_stale_planter_managed_args_gn(orig_text)
    if cleaned_text == orig_text:
        return
    tmp_path = None
    try:
        fd, tmp_path = tempfile.mkstemp(
            dir=os.path.dirname(args_path),
            prefix=".planter-args-clean.",
        )
        with os.fdopen(fd, "wb") as wf:
            wf.write(cleaned_text.encode("utf-8"))
        _swapped_args_gn_state.append((args_path, orig_bytes))
        atexit.register(_restore_swapped_args_gn)
        os.replace(tmp_path, args_path)
    except OSError:
        _swapped_args_gn_state.clear()
        if tmp_path and os.path.lexists(tmp_path):
            try:
                os.unlink(tmp_path)
            except OSError:
                pass


# Detect remote build (RBE) authentication and credential preflight failures so
# non-interactive sandboxes report one environment finding instead of per-step
# build failures and skip remaining RBE-backed steps while still running fx lint.
_RBE_AUTH_FAILURE_RE = re.compile(
    r"RBE preflight check failed|"
    r"please run:\s*fx rbe auth|"
    r"Run 'fx rbe auth'|"
    r"Failed to authenticate for (?:reclient|bazel)|"
    r"Did not find valid Application Default Credentials|"
    r"Please run \w+ to get a valid [\w-]+ certificate|"
    r"cannot connect to ssh-agent: SSH_AUTH_SOCK not defined",
    re.I,
)


# Detect Bazel remote-execution credential helper failures (including transient
# `process timed out` errors during concurrent Ninja BAZEL actions or fleet load).
_CREDHELPER_FAILURE_RE = re.compile(
    r"CredentialHelperException:\s*Failed to get credentials|"
    r"Failed to get credentials for ['\"]?https?://[^\n]+ from helper",
    re.I,
)
_TRANSIENT_CREDHELPER_TIMEOUT_RE = re.compile(
    r"(?:CredentialHelperException:\s*Failed to get credentials|"
    r"Failed to get credentials for ['\"]?https?://[^\n]+ from helper)"
    r"[^\n]*timed out",
    re.I,
)


def is_transient_credhelper_timeout(output):
    return bool(output and _TRANSIENT_CREDHELPER_TIMEOUT_RE.search(output))


def is_rbe_auth_failure(output, step_name=""):
    if not output:
        return False
    if _RBE_AUTH_FAILURE_RE.search(output):
        return True
    if step_name != "shac_check" and _CREDHELPER_FAILURE_RE.search(output):
        return True
    return False


# Run a build/test step and retry briefly on transient Bazel credential-helper
# timeouts before letting persistent failures surface as `rbe_auth_error`.
def _run_step_with_credhelper_retry(cmd, step_cwd, step_name):
    retries_used = 0
    while True:
        try:
            proc = subprocess.run(
                cmd,
                cwd=step_cwd,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=timeout,
            )
            code, output = proc.returncode, proc.stdout
        except subprocess.TimeoutExpired as e:
            code = "timeout"
            output = (
                (e.stdout or b"").decode(errors="replace")
                if isinstance(e.stdout, bytes)
                else (e.stdout or "")
            )
            output += f"\n(timed out after {timeout}s)"
        if (
            step_name == "shac_check"
            or code in (0, "timeout")
            or retries_used >= credhelper_retries
            or not is_transient_credhelper_timeout(output)
            or workspace_write_probe_error() is not None
        ):
            return code, output, retries_used
        retries_used += 1
        delay = credhelper_retry_delay * retries_used
        if delay > 0:
            time.sleep(delay)


def build_rbe_auth_error_finding(cmd, code, summary_text, retry_attempts=0):
    retry_note = (
        f" after {retry_attempts} retry attempt(s)" if retry_attempts > 0 else ""
    )
    msg = (
        f"`{fmt_cmd(cmd)}` failed ({code}){retry_note} due to expired or "
        "unavailable remote build (RBE) credentials (or repeated credential-"
        "helper timeouts) in the execution environment; remaining RBE-backed "
        "build/test steps were skipped:\n"
        f"{summary_text}"
    )
    rem = (
        "This is an execution-environment RBE authentication failure, not a "
        "BUILD.bazel or BUILD.gn defect. Do not edit build files or args.gn "
        "to work around RBE authentication, and do not retry failing RBE "
        "`fx build` or `fx bazel` commands. Verify static checks with "
        "`run_checks.sh --skip-build` (and fix any `shac_check` or static "
        "check findings), keep pre-upload Git edits uncommitted in the working "
        "tree (or `git commit --amend` only when `HEAD` already carries `TAG: "
        "planter`), keep all migrated files in `CoderReport.modified_files`, "
        "remove stale entries from `CoderReport.disputed_findings` for checks "
        "that already pass locally, and note in `summary` that host RBE "
        "credentials need refreshing (`fx rbe auth`)."
    )
    return {
        "source": "build_verification",
        "category": "rbe_auth_error",
        "severity": "ERROR",
        "message": msg,
        "remediation": rem,
    }


# Count commits on `origin/main` missing from `HEAD` so build failure remediation
# prompts a rebase when the branch lags upstream (e.g. after a prerequisite merges).
def _commits_behind_origin_main():
    origin_ref = (
        git_lines(["rev-parse", "--verify", "--quiet", "origin/main^{commit}"]) or [""]
    )[0]
    if not origin_ref:
        return 0
    counts = git_lines(["rev-list", "--count", "HEAD..origin/main"])
    if not counts:
        return 0
    try:
        return max(0, int(counts[0]))
    except ValueError:
        return 0


# Check whether a build failure location belongs to an untouched path outside the
# migrated/changed packages so remediation requires concrete verification before disputing.
def _is_untouched_outside_change_path(fail_file):
    if not fail_file or fail_file == "COMMIT_MSG":
        return False
    norm_f = os.path.normpath(fail_file.replace("../../", "", 1)).strip("/")
    if not norm_f or norm_f.startswith(("..", "out/", "bazel-out/")):
        return False
    if norm_f in changed_set:
        return False
    if any(norm_f == d or norm_f.startswith(d + "/") for d in dirs):
        return False
    changed_pkgs = {_owning_pkg_dir(f) for f in changed_set if f}
    fail_pkg = _owning_pkg_dir(norm_f) or os.path.dirname(norm_f).strip("/")
    if fail_pkg and (
        fail_pkg in changed_pkgs
        or any(fail_pkg == d or fail_pkg.startswith(d + "/") for d in dirs)
    ):
        return False
    if git_pathspec_lines(["diff", "--name-only", change_base], norm_f):
        return False
    return True


# Append rebase-and-reproduce guidance to build_failure_* remediation so agents do not
# blindly dispute unexplained or stale build failures without rebasing onto origin/main
# and concretely verifying that the failure still reproduces.
def augment_build_failure_remediation(step_name, step_cmd, fail_file, base_rem):
    if step_name not in (
        "gn_build",
        "gn_build_dependents",
        "bazel_build_fuchsia",
        "bazel_build_host",
        "bazel_test_host",
    ):
        return base_rem
    extra = []
    behind_main = _commits_behind_origin_main()
    outside_change = _is_untouched_outside_change_path(fail_file)
    cmd_str = fmt_cmd(step_cmd)
    if behind_main > 0:
        extra.append(
            f" Note: `HEAD` is {behind_main} commit(s) behind `origin/main` (where a "
            "merged prerequisite or upstream fix may already resolve this failure). "
            "Rebase onto `origin/main` (`git fetch origin main && git rebase "
            "origin/main`, or `refs/planter/composite/<task>` if stacked on unlanded "
            f"prerequisites) and re-run `{cmd_str}`."
        )
    if outside_change:
        extra.append(
            f" Because `{fail_file}` is outside the changed packages, do not dispute "
            f"`build_failure_{step_name}` as unrelated or attribute it to a prerequisite "
            "without first rebasing onto `origin/main`, verifying why the migrated "
            f"targets reach `{fail_file}` (or whether it reproduces on the clean rebased "
            f"tree), and re-running `{cmd_str}`. Only dispute "
            f"`build_failure_{step_name}` if it still reproduces after rebasing, and "
            "include concrete verification (exact command, dependency chain, and "
            "reproduced error) in the dispute reason."
        )
    else:
        extra.append(
            f" Never dispute `build_failure_{step_name}` without first fetching/rebasing "
            "onto `origin/main` (if behind or if a prerequisite has merged), re-running "
            f"`{cmd_str}`, and providing concrete verification of the reproduced failure "
            "if it persists."
        )
    return base_rem + "".join(extra)


failed = set()
step_findings_start = len(findings)
gn_build_scoped = False
ran_gn_dependents = False
ran_bazel_step = False
gn_gen_skewed = False
rbe_auth_failed = False
_swap_stale_planter_args_gn()
for name, cmd in steps:
    if name == "gn_build":
        if os.environ.get("PLANTER_FULL_GN_BUILD", "").strip() not in ("1", "true"):
            labels, notes = dependent_labels()
            for prereq in fuchsia_platform_gn_prereqs():
                if prereq not in labels:
                    labels.append(prereq)
            if labels:
                cmd = [fx, "build"] + labels
                gn_build_scoped = True
                findings.extend(
                    {"source": "build_verification", "category": "dependents_note", "severity": "INFO", "message": n} for n in notes
                )
    if name == "gn_build_dependents":
        if "gn_build" in failed or gn_build_scoped or gn_gen_skewed:
            continue
        labels, notes = dependent_labels()
        findings.extend(
            {"source": "build_verification", "category": "dependents_note", "severity": "INFO", "message": n} for n in notes
        )
        if not labels:
            continue
        cmd = [fx, "build"] + labels
    if name == "bazel_tests_exported":
        if dry_run:
            findings.append({
                "source": "build_verification",
                "category": "build_dry_run",
                "severity": "INFO",
                "message": "PLANTER_BUILD_DRY_RUN: bazel_tests_exported would check <build dir>/tests.json for "
                           + " ".join(_all_exported_tests()),
            })
            continue
        if "gn_build" in failed or gn_gen_skewed:
            continue
        findings.extend(
            {"source": "build_verification", "category": "bazel_tests_note", "severity": "INFO", "message": n}
            for n in bazel_tests_export_notes()
        )
        continue
    # Refresh Bazel step commands after `gn_build` so newly generated `tests_json.gn_targets` is used.
    refreshed_cmd = build_bazel_step_cmd(name)
    if refreshed_cmd is not None:
        cmd = refreshed_cmd
    step_cwd = git_root if name == "shac_check" else workdir
    if dry_run:
        cwd_note = (
            f" in `{repo_prefix}`"
            if (name == "shac_check" and repo_prefix)
            else ""
        )
        findings.append({
            "source": "build_verification",
            "category": "build_dry_run",
            "severity": "INFO",
            "message": f"PLANTER_BUILD_DRY_RUN: {name} would run `{fmt_cmd(cmd)}`{cwd_note}",
        })
        continue
    # Skip remaining RBE-backed steps once RBE authentication has failed, while
    # still running local `shac_check` (`fx lint`) to catch static lint defects.
    if rbe_auth_failed and name != "shac_check":
        failed.add(name)
        continue
    # Refresh `<build dir>/host_*/bazel2gn` and `prebuilt/tools/shac/shac` before running
    # `shac check` when `//build/tools/bazel2gn` is newer than the Ninja host binary or
    # `shac.textproto` requires a newer `min_shac_version` than the local CIPD prebuilt.
    if name == "shac_check":
        _refresh_stale_shac_prebuilt()
    if name == "shac_check" and not rbe_auth_failed and _bazel2gn_host_tool_stale():
        try:
            subprocess.run(
                [fx, "build", "--host", "//build/tools/bazel2gn:bazel2gn"],
                cwd=workdir,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=timeout,
            )
        except subprocess.TimeoutExpired:
            pass
    code, output, credhelper_retries_used = _run_step_with_credhelper_retry(
        cmd, step_cwd, name
    )
    # If target-scoped gn_build ran regenerator (updating ninja_outputs.json) and fx build
    # or Ninja rejected a pre-regeneration label/target that left the configured graph
    # (e.g. an unconfigured dependent test or a library whose sole GN caller moved to
    # Bazel), refresh dependent_labels() from the regenerated ninja_outputs.json and retry.
    if (
        name == "gn_build"
        and gn_build_scoped
        and code != 0
        and code != "timeout"
        and (
            "ninja: error: unknown target" in output
            or "Unknown GN label" in output
        )
    ):
        refreshed_labels, refreshed_notes = dependent_labels()
        for prereq in fuchsia_platform_gn_prereqs():
            if prereq not in refreshed_labels:
                refreshed_labels.append(prereq)
        if refreshed_labels != labels:
            labels = refreshed_labels
            cmd = ([fx, "build"] + labels) if labels else [fx, "build"]
            gn_build_scoped = bool(labels)
            findings[:] = [
                f for f in findings if f.get("category") != "dependents_note"
            ] + [
                {
                    "source": "build_verification",
                    "category": "dependents_note",
                    "severity": "INFO",
                    "message": n,
                }
                for n in refreshed_notes
            ]
            code, output, credhelper_retries_used = (
                _run_step_with_credhelper_retry(cmd, workdir, name)
            )
    if code == 0:
        if name == "gn_build_dependents":
            ran_gn_dependents = True
        elif name in ("bazel_build_fuchsia", "bazel_build_host", "bazel_test_host"):
            ran_bazel_step = True
        continue
    if name == "shac_check":
        output = _FX_LINT_CALLED_PROCESS_TRACEBACK.sub("", output)
    mid_write_err = workspace_write_probe_error()
    if mid_write_err is not None:
        failed.add(name)
        append_workspace_write_error(*mid_write_err)
        break
    if is_rbe_auth_failure(output, step_name=name):
        failed.add(name)
        if not rbe_auth_failed:
            rbe_auth_failed = True
            text, _, _ = summarize(output, LOCATION)
            findings.append(
                build_rbe_auth_error_finding(
                    cmd, code, text, retry_attempts=credhelper_retries_used
                )
            )
        continue
    if name == "shac_check":
        note = planter_banner_only_shac_failure(output) or unrelated_shac_failure(output)
        if note:
            text, file, line = summarize(output, SHAC_FILE_LOCATION)
            findings.append({
                "source": "build_verification",
                "category": "preexisting_failure_shac_check",
                "severity": "INFO",
                "file": file,
                "line": line,
                "message": (
                    f"`{fmt_cmd(cmd)}` failed ({code}) outside the change: "
                    f"{note}\n{text}"
                ),
            })
            continue
    if (
        name == "gn_build_dependents" or (name == "gn_build" and gn_build_scoped)
    ) and code != "timeout":
        own_prereqs = fuchsia_platform_gn_prereqs() if name == "gn_build" else []
        own_only = [
            lbl
            for lbl in labels
            if lbl in own_prereqs
            or any(
                lbl.split("(", 1)[0].split(":", 1)[0] == f"//{d}"
                for d in dirs
            )
        ]
        if own_only and own_only != labels and unrelated_bazel_failure(output):
            own_cmd = [fx, "build"] + own_only
            own_code, own_output, own_retries = _run_step_with_credhelper_retry(
                own_cmd, workdir, name
            )
            if own_code == 0:
                if name == "gn_build_dependents":
                    ran_gn_dependents = True
                    continue
            elif own_code != "timeout":
                cmd, code, output = own_cmd, own_code, own_output
                credhelper_retries_used = own_retries
                if is_rbe_auth_failure(output, step_name=name):
                    failed.add(name)
                    if not rbe_auth_failed:
                        rbe_auth_failed = True
                        text, _, _ = summarize(output, LOCATION)
                        findings.append(
                            build_rbe_auth_error_finding(
                                cmd,
                                code,
                                text,
                                retry_attempts=credhelper_retries_used,
                            )
                        )
                    continue
    if name == "bazel_test_host" and code != "timeout" and "--config=remote" in cmd:
        failed_py_tests = _remote_failed_host_py_tests(output, host_py_test_targets)
        if failed_py_tests:
            # Retry failing host_py_test targets locally without --config=remote:
            # host_py_test() uses //build/bazel/rules/python:python_interpreter_as_test_data,
            # whose flattened runtime files break stdlib C-extension imports on RBE.
            local_cmd = [
                a for a in cmd if a != "--config=remote" and a not in host_test_targets
            ] + failed_py_tests
            try:
                local_proc = subprocess.run(
                    local_cmd,
                    cwd=workdir,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=timeout,
                )
                if local_proc.returncode == 0:
                    ran_bazel_step = True
                    continue
                cmd, code, output = local_cmd, local_proc.returncode, local_proc.stdout
            except subprocess.TimeoutExpired:
                pass
    if name in ("bazel_build_fuchsia", "bazel_build_host"):
        ext_note = external_repo_bazel_failure(output)
        if ext_note:
            text, file, line = summarize(output, LOCATION)
            findings.append({
                "source": "build_verification",
                "category": f"preexisting_failure_{name}",
                "severity": "INFO",
                "file": file,
                "line": line,
                "message": (
                    f"`{fmt_cmd(cmd)}` failed ({code}) in external repository dependency: "
                    f"{ext_note}\n{text}"
                ),
            })
            continue
    if name in ("gn_build", "gn_build_dependents"):
        skew_note = (
            _pcl.unrelated_gn_jiri_subproject_skew(
                output,
                workdir=workdir,
                changed_paths=changed_set,
                target_dirs=dirs,
                change_base=change_base,
                git_root=git_root,
                repo_prefix=repo_prefix,
            )
            if _pcl is not None and hasattr(_pcl, "unrelated_gn_jiri_subproject_skew")
            else None
        )
        if skew_note and name == "gn_build":
            gn_gen_skewed = True
        note = (
            unrelated_bazel_failure(output)
            or skew_note
            or preexisting_unmodified_gn_failure(name, code, output)
        )
        if note:
            text, file, line = summarize(output, LOCATION)
            findings.append({
                "source": "build_verification",
                "category": f"preexisting_failure_{name}",
                "severity": "INFO",
                "file": file,
                "line": line,
                "message": (
                    f"`{fmt_cmd(cmd)}` failed ({code}) outside the change: {note}\n{text}"
                ),
            })
            continue
    if name in ("bazel_build_fuchsia", "bazel_build_host", "bazel_test_host") and code != "timeout":
        if name == "bazel_test_host":
            note = unrelated_bazel_missing_input_file(output)
        else:
            note = (
                unrelated_upstream_bazel_compile_failure(name, output)
                or unrelated_stacked_parent_bazel_load_failure(name, output)
                or unrelated_bazel_missing_input_file(output)
            )
        if note:
            text, file, line = summarize(output, LOCATION)
            findings.append({
                "source": "build_verification",
                "category": f"preexisting_failure_{name}",
                "severity": "INFO",
                "file": file,
                "line": line,
                "message": (
                    f"`{fmt_cmd(cmd)}` failed ({code}) outside the change: {note}\n{text}"
                ),
            })
            continue
    failed.add(name)
    loc_re = (
        SHAC_FILE_LOCATION
        if name == "shac_check"
        else (BUILD_FILE_LOCATION if name == "gn_build_dependents" else LOCATION)
    )
    text, file, line = summarize(output, loc_re)
    wired_rem = wired_suite_external_repo_remediation(name, output)
    step_remediation = (
        wired_rem
        if wired_rem
        else augment_build_failure_remediation(name, cmd, file, REMEDIATION[name])
    )
    findings.append({
        "source": "build_verification",
        "category": f"build_failure_{name}",
        "severity": "ERROR",
        "file": file,
        "line": line,
        "message": f"`{fmt_cmd(cmd)}` failed ({code}):\n{text}",
        "remediation": step_remediation,
    })
    if name == "gn_build" and re.search(r"fx set|no build directory|Unable to find build directory", output, re.I):
        break  # The tree is not configured; the remaining steps would fail the same way.

_restore_swapped_args_gn()
step_findings = findings[step_findings_start:]
has_unverified_preexisting_gn_build = (
    any(
        isinstance(f, dict)
        and f.get("category") == "preexisting_failure_gn_build"
        for f in step_findings
    )
    and not ran_bazel_step
    and not ran_gn_dependents
)
if has_unverified_preexisting_gn_build:
    old_tails = (
        "the changed packages and their GN dependents are still verified by the remaining steps.",
        "the changed packages are still verified by `shac_check` and the Bazel build steps.",
    )
    new_tail = (
        "no Bazel build steps or GN dependent targets ran locally "
        "(only `shac_check` verified the change); rely on presubmit "
        "or sync the checkout to verify compilation."
    )
    for f in step_findings:
        if (
            isinstance(f, dict)
            and f.get("category") == "preexisting_failure_gn_build"
        ):
            msg = f.get("message") or ""
            matched_tail = next((t for t in old_tails if t in msg), None)
            if matched_tail is not None:
                f["message"] = msg.replace(matched_tail, new_tail)
            elif "only `shac_check` verified the change" not in msg:
                f["message"] = (
                    msg
                    + "\nNote: no Bazel build steps or GN dependent targets ran locally "
                    "(only `shac_check` verified the change); rely on presubmit "
                    "or sync the checkout to verify compilation."
                )
verified_test_footers = {}
check_ext_repo_failed_test_footers(
    step_findings,
    locals().get("test_footer_lines", []),
    dirs,
    verified_cache=verified_test_footers,
)
check_gn_skew_failed_test_footers(step_findings, locals().get("test_footer_lines", []))
if (
    reuse_key
    and not has_unverified_preexisting_gn_build
    and not any(f.get("severity") in STEP_BLOCKING for f in step_findings)
):
    try:
        if _fingerprint() != reuse_key:
            raise OSError("the change was edited during the build")
        entries = {}
        try:
            with open(reuse_path) as f:
                old = json.load(f)
            if isinstance(old.get("entries"), dict):
                entries = old["entries"]
            elif old.get("key"):
                entries[old["key"]] = {"time": old.get("time", 0), "findings": old.get("findings", [])}
        except (OSError, ValueError):
            pass
        now = time.time()
        tree_sha = _worktree_tree(git_root).decode("ascii", "ignore").strip()
        jiri_digest = _file_digest(
            os.path.join(workdir, ".jiri_root", "update_history", "latest")
        )
        passing_test_footers = sorted(
            cmd_k for cmd_k, ok in verified_test_footers.items() if ok
        )
        entry_record = {
            "time": now,
            "findings": step_findings,
            "tree": tree_sha,
            "dirs": sorted(dirs),
            "jiri": jiri_digest,
        }
        if passing_test_footers:
            entry_record["verified_test_footers"] = passing_test_footers
        entries[reuse_key] = entry_record
        if len(entries) > 20:
            newest = sorted(entries.items(), key=lambda kv: kv[1].get("time", 0), reverse=True)[:20]
            entries = dict(newest)
        fd, tmp = tempfile.mkstemp(dir=os.path.dirname(reuse_path), prefix=".planter-build-verification.")
        with os.fdopen(fd, "w") as f:
            json.dump(
                {
                    "key": reuse_key,
                    "time": now,
                    "findings": step_findings,
                    "tree": tree_sha,
                    "dirs": sorted(dirs),
                    "jiri": jiri_digest,
                    "verified_test_footers": passing_test_footers,
                    "entries": entries,
                },
                f,
            )
        os.replace(tmp, reuse_path)
    except (OSError, ValueError, subprocess.CalledProcessError):
        pass

print(json.dumps(findings, indent=2))
PYEOF
