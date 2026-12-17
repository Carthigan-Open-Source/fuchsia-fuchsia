# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Helpers for scoped README target-label updates during GN-to-Bazel migrations."""

import os
import re
import subprocess

_README_LABEL_REF_RE = re.compile(
    r"(?:^|(?<=[\s`'\"(\[,=]))(?:@[\w.-]*)?//([A-Za-z0-9_./-]+)(?::([A-Za-z0-9_./-]+))?"
)


def _git_out(workdir: str, args: list[str]) -> str:
    try:
        return subprocess.check_output(
            ["git", "-C", workdir] + args, stderr=subprocess.DEVNULL, text=True
        ).strip()
    except Exception:
        return ""


def _is_related_package(pkg: str, scope_pkgs: set[str]) -> bool:
    if pkg in scope_pkgs:
        return True
    return any(
        pkg.startswith(sp + "/") or sp.startswith(pkg + "/")
        for sp in scope_pkgs
    )


def is_package_readme_label_update(
    workdir: str,
    change_base: str,
    path: str,
    changed_files: list[str] | set[str] | None = None,
    target_dirs: list[str] | set[str] | None = None,
) -> bool:
    """True if an existing README.md only updates target label references for changed/in-scope packages."""
    norm = path.strip("/")
    if os.path.basename(norm) != "README.md":
        return False
    readme_pkg = os.path.dirname(norm).strip("/")
    if not readme_pkg:
        return False
    if not os.path.isfile(os.path.join(workdir, norm)) or not change_base:
        return False
    if (
        subprocess.call(
            ["git", "-C", workdir, "cat-file", "-e", f"{change_base}:{norm}"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        != 0
    ):
        return False
    changed_build_pkgs = {
        os.path.dirname(f.strip("/")).strip("/")
        for f in (changed_files or ())
        if os.path.basename(f.strip("/"))
        in ("BUILD.gn", "BUILD.bazel", "BUILD")
        and os.path.dirname(f.strip("/")).strip("/")
    }
    if not changed_build_pkgs:
        return False
    scope_pkgs = set(changed_build_pkgs) | {
        td.strip("/") for td in (target_dirs or ()) if td.strip("/")
    }
    if not _is_related_package(readme_pkg, scope_pkgs):
        return False
    diff_out = _git_out(
        workdir, ["diff", "-U0", "--no-renames", change_base, "--", norm]
    )
    if not diff_out:
        return False
    mod_lines = []
    for raw in diff_out.splitlines():
        if raw.startswith(("+++", "---", "@@ ", "diff ", "index ")):
            continue
        if raw.startswith(("+", "-")):
            body = raw[1:].strip()
            if body:
                mod_lines.append(body)
    if not mod_lines or len(mod_lines) > 20:
        return False
    found_in_scope_label = False
    for line in mod_lines:
        matches = list(_README_LABEL_REF_RE.finditer(line))
        if not matches:
            return False
        for m in matches:
            label_pkg = m.group(1).strip("/").rstrip(".")
            if not label_pkg or not _is_related_package(label_pkg, scope_pkgs):
                return False
            if label_pkg in scope_pkgs:
                found_in_scope_label = True
    return found_in_scope_label
