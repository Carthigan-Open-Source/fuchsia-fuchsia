#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Resolves Fuchsia review skills from .agents/code-review/agent_configs.textproto.

This mirrors how the Gerrit CL Review Agent (via CRACS) picks skills, so local
reviews load the same Fuchsia skills as the hosted agent:

  * An entry applies to a file when its `include_filters` match: the project is
    listed (or no project is listed) and the repo-relative path fully matches
    a `path_regex` value (RE2 full match; any path if omitted), and no
    `exclude_filters` block matches it the same way. An empty filter block
    (neither `project` nor `path_regex`) matches nothing.
  * Trailing slashes are stripped; a bare skill name without "/" resolves to
    `.agents/skills/<name>/SKILL.md`, while a skill with "/" (or leading `./`)
    resolves to `<repo root>/<skill>/SKILL.md`, or to `<repo root>/<skill>` if
    it already names `SKILL.md`.
  * Entries without skills (e.g. the default `use_default_subagents` entry) or
    on-demand entries with `automatic: false` add nothing here; the review
    skill's `general` task and explicit `deep`/`simplify` modes cover those.
  * With `--project=vendor/google`, entries from
    `vendor/google/.agents/code-review/agent_configs.textproto` are used too
    (when that file exists), with their skills resolved relative to
    `vendor/google` instead of the fuchsia.git root.

Output is a JSON array of
`{"skill_path": "<absolute SKILL.md path>", "files": ["<repo-relative path>", ...]}`.

Usage:
  resolve_skills.py --files=src/foo.rs,docs/bar.md [--repo_root=DIR] [--project=fuchsia]
"""

import argparse
import json
import os
import re
import sys

CONFIG = os.path.join(".agents", "code-review", "agent_configs.textproto")
VENDOR_PROJECT = "vendor/google"
VENDOR_DIR = os.path.join("vendor", "google")

DEFAULT_SKIP_GLOBS = [
    "**/Cargo.lock",
    "**/package-lock.json",
    "**/pnpm-lock.yaml",
    "**/pubspec.lock",
    "**/poetry.lock",
    "**/*.golden",
    "**/*.snap",
    "**/*.png",
    "**/*.jpg",
    "**/*.jpeg",
    "**/*.gif",
    "**/*.ico",
    "**/*.webp",
    "**/*.bin",
    "**/*.tar",
    "**/*.tar.gz",
    "**/*.zip",
    "**/*.pb.go",
    "**/*.pb.h",
    "**/*.pb.cc",
    "out/**",
    ".venvs/**",
]

_TOKEN_RE = re.compile(
    r"\s*(?:(#[^\n]*)|([A-Za-z_][A-Za-z0-9_]*)\s*:?\s*(\{)|"
    r'([A-Za-z_][A-Za-z0-9_]*)\s*:\s*("(?:[^"\\]|\\.)*"|[^\s{}]+)|(\}))'
)


def _unquote(value):
    if value.startswith('"'):
        # Text proto strings use C-style escapes; this is enough for the
        # characters used in agent_configs.textproto (\\ and \").
        return re.sub(r"\\(.)", r"\1", value[1:-1])
    return value


def parse_textproto(text):
    """Parses the subset of text proto used by agent_configs.textproto.

    Returns a dict mapping field name -> list of values, where a value is
    either a string or a nested dict of the same shape.
    """
    root = {}
    stack = [root]
    pos = 0
    while pos < len(text):
        m = _TOKEN_RE.match(text, pos)
        if not m:
            if text[pos:].strip():
                raise ValueError(
                    f"cannot parse text proto near: {text[pos:pos + 40]!r}"
                )
            break
        pos = m.end()
        comment, msg_name, _, field, value, close = m.groups()
        if comment:
            continue
        if msg_name:
            child = {}
            stack[-1].setdefault(msg_name, []).append(child)
            stack.append(child)
        elif field:
            stack[-1].setdefault(field, []).append(_unquote(value))
        elif close:
            stack.pop()
    if len(stack) != 1:
        raise ValueError("unbalanced braces in text proto")
    return root


def glob_to_regex(pat):
    """Converts a glob pattern with `**` support to an anchored regex."""
    i, n = 0, len(pat)
    res = []
    while i < n:
        c = pat[i]
        i += 1
        if c == "*":
            if i < n and pat[i] == "*":
                i += 1
                if i < n and pat[i] == "/":
                    i += 1
                    res.append("(?:.*/)?")
                else:
                    res.append(".*")
            else:
                res.append("[^/]*")
        elif c == "?":
            res.append("[^/]")
        elif c in r"\.+^$()[]{}|":
            res.append("\\" + c)
        else:
            res.append(c)
    return "^" + "".join(res) + "$"


def filter_skipped_files(files, skip_globs):
    """Splits `files` into `(retained_files, skipped_files)`."""
    normalized = [g.lstrip("/") for g in skip_globs if g.lstrip("/")]
    if not normalized:
        return list(files), []
    regexes = [re.compile(glob_to_regex(g)) for g in normalized]
    retained, skipped = [], []
    for f in files:
        if any(rx.match(f) for rx in regexes):
            skipped.append(f)
        else:
            retained.append(f)
    return retained, skipped


def _filter_matches(flt, path, project):
    """True if one include/exclude filter block matches `path`."""
    projects = flt.get("project", [])
    regexes = flt.get("path_regex", [])
    if not projects and not regexes:
        return False
    if projects and project not in projects:
        return False
    return not regexes or any(re.fullmatch(rx, path) for rx in regexes)


def entry_matches(entry, path, project):
    """True if `entry` applies to `path`.

    Like CRACS: any include_filters block must match and no exclude_filters
    block may match.
    """
    if not any(
        _filter_matches(flt, path, project)
        for flt in entry.get("include_filters", [])
    ):
        return False
    return not any(
        _filter_matches(flt, path, project)
        for flt in entry.get("exclude_filters", [])
    )


def skill_file(skill, repo_root):
    ref = skill.strip()
    explicit_relative = ref.startswith("./")
    while ref.startswith("./"):
        ref = ref[2:].lstrip("/")
    ref = ref.rstrip("/")
    if not ref or ref == ".":
        raise ValueError(f"empty skill reference: {skill!r}")
    if os.path.isabs(ref) or ref.startswith("/") or ".." in ref.split("/"):
        raise ValueError(f"skill path escapes repo root: {skill!r}")
    norm_root = os.path.abspath(repo_root)
    if ref.endswith("/SKILL.md") or (explicit_relative and ref == "SKILL.md"):
        # Already names the file; don't append another SKILL.md.
        candidate = os.path.normpath(os.path.join(norm_root, ref))
    elif "/" in ref or explicit_relative:
        candidate = os.path.normpath(os.path.join(norm_root, ref, "SKILL.md"))
    else:
        candidate = os.path.normpath(
            os.path.join(norm_root, ".agents", "skills", ref, "SKILL.md")
        )
    real_root = os.path.realpath(norm_root)
    real_candidate = os.path.realpath(candidate)
    if (
        os.path.commonpath([norm_root, candidate]) != norm_root
        or os.path.commonpath([real_root, real_candidate]) != real_root
    ):
        raise ValueError(f"skill path escapes repo root: {skill!r}")
    return candidate


def resolve(config_text, files, repo_root, project="fuchsia", extra_configs=()):
    """Returns `{"skill_path", "files"}` review tasks for `files`.

    `config_text` is the fuchsia.git config, whose skills resolve relative to
    `repo_root`. `extra_configs` is a sequence of `(config_text, skill_root)`
    pairs for other repositories' configs, whose skills resolve relative to
    `skill_root`.
    """
    entries = []
    for text, skill_root in [(config_text, repo_root), *extra_configs]:
        for entry in parse_textproto(text).get("configs", []):
            entries.append((entry, skill_root))
    by_skill = {}
    for entry, skill_root in entries:
        if any(v.lower() == "false" for v in entry.get("automatic", [])):
            continue
        skills = entry.get("skills", [])
        if not skills:
            continue
        matched = [f for f in files if entry_matches(entry, f, project)]
        if not matched:
            continue
        for skill in skills:
            dest = by_skill.setdefault(skill_file(skill, skill_root), [])
            for f in matched:
                if f not in dest:
                    dest.append(f)
    return [
        {"skill_path": path, "files": sorted(paths)}
        for path, paths in sorted(by_skill.items())
    ]


def extra_configs(root, project):
    """Returns `(config_text, skill_root)` pairs to use besides fuchsia.git's.

    For vendor/google changes this is vendor/google's own config, if present.
    """
    if project != VENDOR_PROJECT:
        return []
    vendor_root = os.path.join(root, VENDOR_DIR)
    vendor_config = os.path.join(vendor_root, CONFIG)
    if not os.path.isfile(vendor_config):
        return []
    with open(vendor_config, encoding="utf-8") as f:
        return [(f.read(), vendor_root)]


def _repo_root(start):
    cur = os.path.abspath(start)
    while True:
        # vendor/google has its own config; keep going up to fuchsia.git.
        is_vendor = cur.endswith(os.sep + VENDOR_DIR) and os.path.isfile(
            os.path.join(os.path.dirname(os.path.dirname(cur)), CONFIG)
        )
        if os.path.isfile(os.path.join(cur, CONFIG)) and not is_vendor:
            return cur
        parent = os.path.dirname(cur)
        if parent == cur:
            raise SystemExit(f"could not find {CONFIG} above {start}")
        cur = parent


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument(
        "--files", required=True, help="comma-separated repo-relative paths"
    )
    ap.add_argument(
        "--repo_root",
        default=None,
        help="fuchsia.git root (default: found from the current dir)",
    )
    ap.add_argument(
        "--project",
        default="fuchsia",
        help="Gerrit project the files belong to",
    )
    ap.add_argument(
        "--skip_globs",
        default=None,
        help="comma-separated additional globs to skip",
    )
    ap.add_argument(
        "--no_default_skips",
        action="store_true",
        help="disable built-in default skip globs",
    )
    ap.add_argument(
        "--output_format",
        choices=("tasks", "envelope"),
        default="tasks",
        help=(
            "'tasks' (default) prints a JSON array of skill tasks; 'envelope'"
            " prints {'tasks', 'retained_files', 'skipped_files'}"
        ),
    )
    args = ap.parse_args(argv)
    root = (
        os.path.abspath(args.repo_root)
        if args.repo_root
        else _repo_root(os.getcwd())
    )
    with open(os.path.join(root, CONFIG), encoding="utf-8") as f:
        text = f.read()
    raw_files = [
        p.strip().lstrip("/") for p in args.files.split(",") if p.strip()
    ]
    globs = [] if args.no_default_skips else list(DEFAULT_SKIP_GLOBS)
    if args.skip_globs:
        globs.extend(
            g.strip().lstrip("/")
            for g in args.skip_globs.split(",")
            if g.strip().lstrip("/")
        )
    files, skipped = filter_skipped_files(raw_files, globs)
    for path in skipped:
        print(f"info: skipped non-reviewable file: {path}", file=sys.stderr)
    results = resolve(
        text,
        files,
        root,
        project=args.project,
        extra_configs=extra_configs(root, args.project),
    )
    missing = [
        r["skill_path"] for r in results if not os.path.isfile(r["skill_path"])
    ]
    for path in missing:
        print(f"warning: skill file not found: {path}", file=sys.stderr)
    output = (
        {
            "tasks": results,
            "retained_files": files,
            "skipped_files": skipped,
        }
        if args.output_format == "envelope"
        else results
    )
    json.dump(output, sys.stdout, indent=2)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
