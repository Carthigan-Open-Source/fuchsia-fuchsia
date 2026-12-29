#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import contextlib
import hashlib
import io
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from typing import Any

_CHECKS_DIR = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(_CHECKS_DIR))

import verify_tests_json_parity as vtp  # noqa: E402

_FAKE_GIT_PY = """\
import fnmatch
import hashlib
import json
import os
import pathlib
import re
import sys


def _scan_worktree(repo: pathlib.Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for dirpath, dirnames, filenames in os.walk(repo):
        dirnames[:] = [
            d
            for d in dirnames
            if d != ".git"
            and not (pathlib.Path(dirpath) / d / ".git").exists()
        ]
        for fname in filenames:
            full = pathlib.Path(dirpath) / fname
            rel = full.relative_to(repo).as_posix()
            out[rel] = full.read_text(encoding="utf-8", errors="replace")
    return out


def _load_gitignore_patterns(repo: pathlib.Path) -> list[str]:
    gi = repo / ".gitignore"
    if not gi.is_file():
        return []
    pats: list[str] = []
    for raw in gi.read_text(encoding="utf-8", errors="replace").splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or line.startswith("!"):
            continue
        pats.append(line)
    return pats


def _is_ignored(rel: str, patterns: list[str]) -> bool:
    parts = rel.split("/")
    for pat in patterns:
        dir_only = pat.endswith("/")
        anchored = pat.startswith("/")
        core = pat.strip("/")
        if not core:
            continue
        if dir_only:
            if anchored or "/" in core:
                if rel.startswith(core + "/"):
                    return True
            elif any(fnmatch.fnmatch(p, core) for p in parts[:-1]):
                return True
        elif anchored or "/" in core:
            if fnmatch.fnmatch(rel, core) or rel.startswith(core + "/"):
                return True
        elif any(fnmatch.fnmatch(p, core) for p in parts):
            return True
    return False


def _git_dir_path(repo: pathlib.Path) -> pathlib.Path:
    dot_git = repo / ".git"
    if dot_git.is_file():
        first = dot_git.read_text(encoding="utf-8").splitlines()[0].strip()
        if first.startswith("gitdir:"):
            raw = first.split(":", 1)[1].strip()
            cand = pathlib.Path(raw)
            return (
                cand.resolve()
                if cand.is_absolute()
                else (repo / cand).resolve()
            )
    return dot_git.resolve()


def _state_path(repo: pathlib.Path) -> pathlib.Path:
    return _git_dir_path(repo) / "fake_state.json"


def _load_state(repo: pathlib.Path) -> dict:
    sp = _state_path(repo)
    if not sp.is_file():
        sys.stderr.write("fatal: not a git repository\\n")
        sys.exit(128)
    return json.loads(sp.read_text(encoding="utf-8"))


def _save_state(repo: pathlib.Path, state: dict) -> None:
    sp = _state_path(repo)
    sp.parent.mkdir(parents=True, exist_ok=True)
    sp.write_text(json.dumps(state), encoding="utf-8")


def _resolve_rev(state: dict, rev_expr: str) -> dict | None:
    expr = rev_expr.strip()
    if not expr:
        return None
    if expr.endswith("^{commit}"):
        expr = expr[: -len("^{commit}")]
    steps = 0
    while True:
        if expr.endswith("^"):
            steps += 1
            expr = expr[:-1]
            continue
        m = re.match(r"^(.*)~(\\d*)$", expr)
        if m:
            steps += int(m.group(2) or "1")
            expr = m.group(1)
            continue
        break
    commits_by_sha = {c["sha"]: c for c in state["commits"]}
    if expr == "HEAD":
        cur_sha = state.get("head", "")
    elif expr in commits_by_sha:
        cur_sha = expr
    else:
        matches = [
            s for s in commits_by_sha if len(expr) >= 4 and s.startswith(expr)
        ]
        cur_sha = matches[0] if len(matches) == 1 else ""
    cur = commits_by_sha.get(cur_sha)
    for _ in range(steps):
        if cur is None or not cur["parent"]:
            return None
        cur = commits_by_sha.get(cur["parent"])
    return cur


def _matches_filters(path: str, filters: list[str]) -> bool:
    if not filters:
        return True
    for raw_f in filters:
        f = raw_f.strip().strip("/")
        if not f or path == f or path.startswith(f + "/"):
            return True
    return False


def main() -> int:
    argv = sys.argv[1:]
    repo = pathlib.Path.cwd()
    idx = 0
    while idx < len(argv):
        arg = argv[idx]
        if arg == "-C" and idx + 1 < len(argv):
            repo = pathlib.Path(argv[idx + 1]).resolve()
            idx += 2
        elif arg.startswith("-C") and len(arg) > 2:
            repo = pathlib.Path(arg[2:]).resolve()
            idx += 1
        elif arg == "--no-optional-locks":
            idx += 1
        else:
            break

    if idx >= len(argv):
        return 1
    cmd = argv[idx]
    sub = argv[idx + 1 :]

    if cmd == "init":
        (repo / ".git").mkdir(parents=True, exist_ok=True)
        (repo / ".git" / "HEAD").write_text(
            "ref: refs/heads/main\\n", encoding="utf-8"
        )
        _save_state(repo, {"commits": [], "head": "", "index": {}})
        return 0

    if cmd == "config":
        _load_state(repo)
        return 0

    if cmd == "rev-parse":
        if "--absolute-git-dir" in sub:
            if _state_path(repo).is_file():
                print(str(_git_dir_path(repo)))
                return 0
            return 128
        if "--git-dir" in sub:
            if _state_path(repo).is_file():
                print(".git")
                return 0
            return 128
        revs = [a for a in sub if not a.startswith("-")]
        if not revs:
            return 128
        state = _load_state(repo)
        c = _resolve_rev(state, revs[-1])
        if c is None:
            return 128
        print(c["sha"])
        return 0

    state = _load_state(repo)

    if cmd == "add":
        wt = _scan_worktree(repo)
        ignore_pats = _load_gitignore_patterns(repo)
        force = "-f" in sub or "--force" in sub
        raw_paths = [
            a
            for a in sub
            if a not in ("-A", "--all", "-u", "--") and not a.startswith("-")
        ]
        prev_index = state["index"]
        if not raw_paths or "." in raw_paths or "-A" in sub or "--all" in sub:
            state["index"] = {
                k: v
                for k, v in wt.items()
                if force or k in prev_index or not _is_ignored(k, ignore_pats)
            }
        else:
            index = dict(prev_index)
            for p in raw_paths:
                norm = p.strip().lstrip("./").strip("/")
                for k in list(index):
                    if not norm or k == norm or k.startswith(norm + "/"):
                        del index[k]
                for k, v in wt.items():
                    if (not norm or k == norm or k.startswith(norm + "/")) and (
                        force
                        or k in prev_index
                        or not _is_ignored(k, ignore_pats)
                    ):
                        index[k] = v
            state["index"] = index
        _save_state(repo, state)
        return 0

    if cmd == "commit":
        msg = ""
        amend = "--amend" in sub
        i = 0
        while i < len(sub):
            if sub[i] == "-m" and i + 1 < len(sub):
                msg = sub[i + 1]
                i += 2
            elif sub[i].startswith("-m") and len(sub[i]) > 2:
                msg = sub[i][2:]
                i += 1
            else:
                i += 1
        head_c = _resolve_rev(state, "HEAD")
        parent_sha = (
            head_c["parent"]
            if (amend and head_c is not None)
            else state.get("head", "")
        )
        tree = dict(state["index"])
        digest_input = json.dumps(
            [len(state["commits"]), parent_sha, msg, tree], sort_keys=True
        ).encode("utf-8")
        sha = hashlib.sha1(digest_input).hexdigest()
        state["commits"].append(
            {
                "sha": sha,
                "parent": parent_sha,
                "message": msg,
                "tree": tree,
            }
        )
        state["head"] = sha
        _save_state(repo, state)
        return 0

    if cmd == "reset":
        revs = [a for a in sub if not a.startswith("-")]
        target_rev = revs[0] if revs else "HEAD"
        c = _resolve_rev(state, target_rev)
        if c is None:
            return 128
        if "--hard" in sub:
            wt = _scan_worktree(repo)
            for k in wt:
                if k not in c["tree"]:
                    (repo / k).unlink()
            for k, v in c["tree"].items():
                dest = repo / k
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_text(v, encoding="utf-8")
        state["head"] = c["sha"]
        state["index"] = dict(c["tree"])
        _save_state(repo, state)
        return 0

    if cmd == "status":
        head_c = _resolve_rev(state, "HEAD")
        head_tree = head_c["tree"] if head_c else {}
        index = state["index"]
        wt = _scan_worktree(repo)
        show_untracked = "--untracked-files=no" not in sub
        for k in sorted(set(head_tree) | set(index)):
            in_h = k in head_tree
            in_i = k in index
            in_w = k in wt
            x = (
                " "
                if (in_h == in_i and head_tree.get(k) == index.get(k))
                else ("A" if not in_h else ("D" if not in_i else "M"))
            )
            y = (
                " "
                if (not in_i or (in_w and wt.get(k) == index.get(k)))
                else ("D" if not in_w else "M")
            )
            if x != " " or y != " ":
                print(f"{x}{y} {k}")
        if show_untracked:
            ignore_pats = _load_gitignore_patterns(repo)
            for k in sorted(set(wt) - set(index) - set(head_tree)):
                if not _is_ignored(k, ignore_pats):
                    print(f"?? {k}")
        return 0

    if cmd == "ls-files":
        if "--" in sub:
            dd = sub.index("--")
            flags, paths = sub[:dd], sub[dd + 1 :]
        else:
            flags = [a for a in sub if a.startswith("-")]
            paths = [a for a in sub if not a.startswith("-")]
        index = state["index"]
        wt = _scan_worktree(repo)
        if "--error-unmatch" in flags:
            norm_paths = [p.strip().lstrip("./").strip("/") for p in paths]
            for p in norm_paths:
                if p not in index:
                    return 1
            for p in norm_paths:
                print(p)
            return 0
        end = "\\0" if "-z" in flags else "\\n"
        if "--others" in flags:
            ignore_pats = (
                _load_gitignore_patterns(repo)
                if "--exclude-standard" in flags
                else []
            )
            for k in sorted(wt):
                if (
                    k not in index
                    and not _is_ignored(k, ignore_pats)
                    and _matches_filters(k, paths)
                ):
                    sys.stdout.write(k + end)
            return 0
        for k in sorted(index):
            if _matches_filters(k, paths):
                sys.stdout.write(k + end)
        return 0

    # Only the `git grep -l` forms that the checks use to find GN files:
    # `-E <regex>`, `-e <pattern>`..., or a lone pattern, optionally with
    # `--fixed-strings`, followed by `-- <globs>`.
    if cmd == "grep":
        dd = sub.index("--") if "--" in sub else len(sub)
        opts, globs = sub[:dd], sub[dd + 1 :]
        fixed = "--fixed-strings" in opts or "-F" in opts
        patterns = [
            opts[i + 1]
            for i, a in enumerate(opts[:-1])
            if a in ("-e", "-E") and not opts[i + 1].startswith("-")
        ] or [a for a in opts if not a.startswith("-")][-1:]
        regexes = [re.compile(re.escape(p) if fixed else p) for p in patterns]
        found = False
        for k, text in sorted(_scan_worktree(repo).items()):
            if not globs or any(fnmatch.fnmatch(k, g) for g in globs):
                if any(r.search(text) for r in regexes):
                    print(k)
                    found = True
        return 0 if found else 1

    if cmd == "diff":
        if "--" in sub:
            dd = sub.index("--")
            before_dd, paths = sub[:dd], sub[dd + 1 :]
        else:
            before_dd, paths = sub, []
        name_status = "--name-status" in before_dd
        revs = [a for a in before_dd if not a.startswith("-")]
        wt = _scan_worktree(repo)
        index = state["index"]
        if len(revs) == 0:
            tree1 = index
            tree2 = {k: wt[k] for k in index if k in wt}
        elif len(revs) == 1:
            c1 = _resolve_rev(state, revs[0])
            if c1 is None:
                return 128
            tree1 = c1["tree"]
            tree2 = {k: wt[k] for k in index if k in wt}
        else:
            c1 = _resolve_rev(state, revs[0])
            c2 = _resolve_rev(state, revs[1])
            if c1 is None or c2 is None:
                return 128
            tree1 = c1["tree"]
            tree2 = c2["tree"]
        for k in sorted(set(tree1) | set(tree2)):
            if not _matches_filters(k, paths):
                continue
            in1 = k in tree1
            in2 = k in tree2
            if in1 and not in2:
                st = "D"
            elif in2 and not in1:
                st = "A"
            elif tree1[k] != tree2[k]:
                st = "M"
            else:
                continue
            end = "\\0" if "-z" in before_dd else "\\n"
            if name_status:
                sys.stdout.write(f"{st}\\t{k}{end}")
            else:
                sys.stdout.write(f"{k}{end}")
        return 0

    if cmd == "ls-tree":
        if "--" in sub:
            dd = sub.index("--")
            before_dd, paths = sub[:dd], sub[dd + 1 :]
        else:
            before_dd, paths = sub, []
        revs = [a for a in before_dd if not a.startswith("-")]
        if not revs:
            return 128
        c = _resolve_rev(state, revs[0])
        if c is None:
            return 128
        end = "\\0" if "-z" in before_dd else "\\n"
        for k in sorted(c["tree"]):
            if not _matches_filters(k, paths):
                continue
            blob_sha = hashlib.sha1(c["tree"][k].encode("utf-8")).hexdigest()
            sys.stdout.write(f"100644 blob {blob_sha}\\t{k}{end}")
        return 0

    if cmd == "cat-file":
        args = [a for a in sub if not a.startswith("-")]
        if len(args) < 2 or args[0] != "blob":
            return 128
        spec = args[1]
        if ":" in spec:
            rev_part, _, path_part = spec.partition(":")
            c = _resolve_rev(state, rev_part)
            norm_p = path_part.lstrip("./")
            if c is None or norm_p not in c["tree"]:
                return 128
            sys.stdout.write(c["tree"][norm_p])
            return 0
        for c in reversed(state["commits"]):
            for val in c["tree"].values():
                if hashlib.sha1(val.encode("utf-8")).hexdigest() == spec:
                    sys.stdout.write(val)
                    return 0
        return 128

    if cmd == "show":
        specs = [a for a in sub if not a.startswith("-")]
        if not specs or ":" not in specs[0]:
            return 128
        rev_part, _, path_part = specs[0].partition(":")
        c = _resolve_rev(state, rev_part)
        norm_p = path_part.lstrip("./")
        if c is None or norm_p not in c["tree"]:
            return 128
        sys.stdout.write(c["tree"][norm_p])
        return 0

    if cmd == "log":
        if "--" in sub:
            dd = sub.index("--")
            before_dd, paths = sub[:dd], sub[dd + 1 :]
        else:
            before_dd, paths = sub, []
        max_count = 10**9
        fmt = "%B"
        revs = []
        i = 0
        while i < len(before_dd):
            a = before_dd[i]
            if a == "-1":
                max_count = 1
                i += 1
            elif a == "-n" and i + 1 < len(before_dd):
                max_count = int(before_dd[i + 1])
                i += 2
            elif a.startswith("-n") and a[2:].isdigit():
                max_count = int(a[2:])
                i += 1
            elif a.startswith("--format="):
                fmt = a[len("--format=") :]
                i += 1
            elif not a.startswith("-"):
                revs.append(a)
                i += 1
            else:
                i += 1
        start_rev = revs[0] if revs else "HEAD"
        cur = _resolve_rev(state, start_rev)
        if cur is None:
            return 128
        commits_by_sha = {c["sha"]: c for c in state["commits"]}
        out_lines: list[str] = []
        while cur is not None and len(out_lines) < max_count:
            parent_c = (
                commits_by_sha.get(cur["parent"]) if cur["parent"] else None
            )
            if paths:
                ptree = parent_c["tree"] if parent_c else {}
                ctree = cur["tree"]
                touched = [
                    k
                    for k in (set(ptree) | set(ctree))
                    if ptree.get(k) != ctree.get(k)
                    and _matches_filters(k, paths)
                ]
                if not touched:
                    cur = parent_c
                    continue
            if fmt == "%s":
                lines = cur["message"].splitlines()
                out_lines.append(lines[0] if lines else "")
            else:
                out_lines.append(cur["message"].rstrip("\\n"))
            cur = parent_c
        if out_lines:
            print("\\n".join(out_lines))
        return 0

    if cmd == "merge-base":
        is_anc = "--is-ancestor" in sub
        revs = [a for a in sub if not a.startswith("-")]
        if len(revs) < 2:
            return 128
        c1 = _resolve_rev(state, revs[0])
        c2 = _resolve_rev(state, revs[1])
        if c1 is None or c2 is None:
            return 128
        commits_by_sha = {c["sha"]: c for c in state["commits"]}
        if is_anc:
            cur = c2
            while cur is not None:
                if cur["sha"] == c1["sha"]:
                    return 0
                cur = (
                    commits_by_sha.get(cur["parent"]) if cur["parent"] else None
                )
            return 1
        anc1: set[str] = set()
        cur = c1
        while cur is not None:
            anc1.add(cur["sha"])
            cur = commits_by_sha.get(cur["parent"]) if cur["parent"] else None
        cur = c2
        while cur is not None:
            if cur["sha"] in anc1:
                print(cur["sha"])
                return 0
            cur = commits_by_sha.get(cur["parent"]) if cur["parent"] else None
        return 1

    return 1


if __name__ == "__main__":
    sys.exit(main())
"""


def _install_hermetic_tool_shims(
    bin_dir: pathlib.Path, *, include_git: bool = True
) -> None:
    """Installs `python3` (and optional `git`) shims for hermetic Swarming bots."""
    bin_dir.mkdir(parents=True, exist_ok=True)
    py_exe = os.path.abspath(sys.executable)

    py3_wrapper = bin_dir / "python3"
    py3_wrapper.write_text(
        f'#!/bin/sh\nexec "{py_exe}" "$@"\n',
        encoding="utf-8",
    )
    py3_wrapper.chmod(0o755)

    if include_git:
        fake_git_py = bin_dir / "_fake_git.py"
        fake_git_py.write_text(_FAKE_GIT_PY, encoding="utf-8")
        git_wrapper = bin_dir / "git"
        git_wrapper.write_text(
            f'#!/bin/sh\nexec "{py_exe}" -B "{fake_git_py}" "$@"\n',
            encoding="utf-8",
        )
        git_wrapper.chmod(0o755)


def _device_entry(
    pkg: str,
    comp: str = "foo_test",
    label: str = "//src/foo:foo-tests(//build/toolchain/fuchsia:x64)",
    source_label: str = "//src/foo:foo-tests",
    cpu: str = "x64",
    max_severity: str = "WARN",
    build_only: bool = False,
    envs: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    url = f"fuchsia-pkg://fuchsia.com/{pkg}#meta/{comp}.cm"
    entry: dict[str, Any] = {
        "test": {
            "name": url,
            "package_url": url,
            "label": label,
            "source_label": source_label,
            "os": "fuchsia",
            "cpu": cpu,
            "log_settings": {"max_severity": max_severity},
        },
        "build_only": build_only,
    }
    if envs is None:
        envs = [{"dimensions": {"device_type": "AEMU"}}]
    entry["environments"] = envs
    return entry


def _host_entry(
    name: str,
    label: str,
    source_label: str = "",
    cpu: str = "x64",
    build_only: bool = False,
    envs: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "test": {
            "name": name,
            "label": label,
            "source_label": source_label or label,
            "os": "linux",
            "cpu": cpu,
        },
        "build_only": build_only,
        "environments": (
            [{"dimensions": {"cpu": cpu, "os": "Linux"}}]
            if envs is None
            else envs
        ),
    }
    return entry


class VerifyTestsJsonParityTest(unittest.TestCase):
    _shim_temp_dir: tempfile.TemporaryDirectory[str] | None = None
    _orig_path: str | None = None

    @classmethod
    def setUpClass(cls) -> None:
        super().setUpClass()
        cls._shim_temp_dir = tempfile.TemporaryDirectory()
        shim_bin = pathlib.Path(cls._shim_temp_dir.name)
        _install_hermetic_tool_shims(
            shim_bin, include_git=(shutil.which("git") is None)
        )
        cls._orig_path = os.environ.get("PATH")
        existing = cls._orig_path or ""
        os.environ["PATH"] = (
            f"{shim_bin}:{existing}" if existing else str(shim_bin)
        )

    @classmethod
    def tearDownClass(cls) -> None:
        if cls._shim_temp_dir is not None:
            if cls._orig_path is None:
                os.environ.pop("PATH", None)
            else:
                os.environ["PATH"] = cls._orig_path
            cls._shim_temp_dir.cleanup()
            cls._shim_temp_dir = None
        super().tearDownClass()

    def test_01_blind_spot_1_product_args_gn_does_not_inject_leaf_tests(
        self,
    ) -> None:
        original = (
            'import("//boards/x64.gni")\n'
            'import("//products/minimal.gni")\n'
            "target_labels = []\n"
            "host_labels = []\n"
        )
        rendered = vtp.build_product_args_gn(original)
        self.assertIn('target_labels += ["//bundles/buildbot/core"]', rendered)
        self.assertIn('host_labels += ["//bundles/buildbot/host"]', rendered)
        self.assertNotIn(":tests", rendered)

        # Idempotent if product roots are already configured.
        rendered_twice = vtp.build_product_args_gn(rendered)
        self.assertEqual(rendered, rendered_twice)

        # Synthetic `# planter-managed` test label lines (single-line and
        # gn-formatted multi-line) are stripped from both product and scoped
        # `args.gn` so host-only baseline `BUILD.gn` files are never evaluated
        # in `$default_toolchain` via `target_labels` and severed parent
        # `group("tests")` edges are never masked.
        with_planter_managed = (
            original
            + "max_build_concurrency = 192\n"
            + 'target_labels += [ "//src/foo/subtool:tests" ]'
            + "  # planter-managed test label (task sample-subtool)\n"
            + "# planter-managed test label (task sample-wrapped)\n"
            + "target_labels +=\n"
            + '    [ "//src/bar/subtool:tests" ]\n'
        )
        rendered_pm = vtp.build_product_args_gn(with_planter_managed)
        self.assertIn("max_build_concurrency = 192", rendered_pm)
        self.assertIn(
            'target_labels += ["//bundles/buildbot/core"]', rendered_pm
        )
        self.assertIn('host_labels += ["//bundles/buildbot/host"]', rendered_pm)
        self.assertNotIn("subtool:tests", rendered_pm)
        self.assertNotIn("planter-managed", rendered_pm)

        scoped_pm = vtp.build_scoped_args_gn(
            with_planter_managed,
            host_roots=["//src/foo/subtool:tests"],
            device_roots=[],
        )
        self.assertIn('host_labels += ["//src/foo/subtool:tests"]', scoped_pm)
        self.assertNotIn("target_labels +=", scoped_pm)
        self.assertNotIn("planter-managed", scoped_pm)

    def test_02_blind_spot_1_severed_parent_tests_edge_caught_immediately(
        self,
    ) -> None:
        # Parent `src/foo/BUILD.gn` severed `bar:tests`, so `bar-tests` vanished
        # from product `tests.json` even though `src/foo/bar/BUILD.gn` was not
        # edited directly.
        before = [
            _device_entry("bar-tests", source_label="//src/foo/bar:bar-tests")
        ]
        after: list[dict[str, Any]] = []
        states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn='group("tests") { deps = [ "bar:tests" ] }',
                after_gn='group("tests") { deps = [] }',
            )
        }
        findings = vtp.verify_parity(before, after, states)
        self.assertEqual(len(findings), 1)
        self.assertEqual(
            findings[0]["category"], "test_dropped_from_tests_json"
        )
        self.assertEqual(findings[0]["severity"], "ERROR")
        self.assertIn("bar-tests", findings[0]["message"])

    def test_03_blind_spot_2_off_cq_leaf_without_local_group_tests_discovered(
        self,
    ) -> None:
        leaf_gn = """
        rustc_library("leaf") {
          with_unit_tests = true
          sources = [ "src/lib.rs" ]
        }
        fuchsia_unittest_package("leaf-tests") {
          deps = [ ":leaf_test" ]
        }
        """
        gn_targets = vtp.extract_gn_test_targets(leaf_gn, "src/dev/leaf")
        uncovered = vtp.find_uncovered_gn_test_targets(gn_targets, [])
        self.assertTrue(
            any(t["label"] == "//src/dev/leaf:leaf-tests" for t in uncovered)
        )

        # Simulate `fx gn refs` walking from leaf -> mid -> highest enclosing
        # off-CQ developer root `//src/dev:developer_only_tests`.
        refs_graph = {
            "//src/dev/leaf:leaf-tests": ["//src/dev/mid:all_leaf_tests"],
            "//src/dev/leaf:leaf_test": [
                "//src/dev/leaf:leaf-tests",
                "//src/dev:host_dev_tests",
            ],
            "//src/dev/mid:all_leaf_tests": ["//src/dev:developer_only_tests"],
            "//src/dev:developer_only_tests": [],
            "//src/dev:host_dev_tests": [],
        }
        gn_files = {
            "src/dev/leaf": leaf_gn,
            "src/dev/mid": (
                'group("all_leaf_tests") { deps = [ "leaf:leaf-tests" ] }'
            ),
            "src/dev": (
                'group("developer_only_tests") { deps = [ "mid:all_leaf_tests" ] }\n'
                "if (is_host) {\n"
                '  group("host_dev_tests") { deps = [ "leaf:leaf_test" ] }\n'
                "}"
            ),
        }
        host_roots, dev_roots = vtp.resolve_highest_enclosing_groups(
            uncovered,
            lambda lbl: refs_graph.get(lbl, []),
            gn_files,
        )
        self.assertEqual(dev_roots, ["//src/dev:developer_only_tests"])
        self.assertIn("//src/dev:host_dev_tests", host_roots)

    def test_04_blind_spot_3_case1_full_removal_1_gn_to_1_bazel_passes(
        self,
    ) -> None:
        before = [_device_entry("foo-tests")]
        after = [
            _device_entry(
                "foo-tests",
                label="@@//src/foo:foo-tests",
                source_label="//src/foo:foo-tests",
            )
        ]
        states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn='fuchsia_unittest_package("foo-tests") {}',
                after_gn=None,
                after_bazel='fx_unittest_package(name = "foo-tests")',
            )
        }
        findings = vtp.verify_parity(before, after, states)
        self.assertEqual(findings, [])

    def test_05_blind_spot_3_case2_dual_build_requires_both_bazel_and_gn_dual(
        self,
    ) -> None:
        before = [_device_entry("foo-tests")]
        bazel_after = _device_entry(
            "foo-tests",
            label="@@//src/foo:foo-tests",
            source_label="//src/foo:foo-tests",
        )
        gn_dual_after = _device_entry(
            "foo-tests-gn",
            label="//src/foo:foo-tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/foo:foo-tests",
        )
        states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn='fuchsia_unittest_package("foo-tests") {}',
                after_gn=(
                    'group("tests") { deps = [ ":foo-tests" ] }\n'
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'fuchsia_unittest_package("foo-tests") {\n'
                    '  package_name = "foo-tests-gn"\n'
                    "}\n"
                ),
                after_bazel='fx_unittest_package(name = "foo-tests")',
            )
        }
        # Both present -> PASS
        self.assertEqual(
            vtp.verify_parity(before, [bazel_after, gn_dual_after], states), []
        )

        # Dropping `-gn` silently -> ERROR
        drop_gn_findings = vtp.verify_parity(before, [bazel_after], states)
        self.assertEqual(len(drop_gn_findings), 1)
        self.assertEqual(
            drop_gn_findings[0]["category"], "dual_build_gn_variant_dropped"
        )

        # Attested via `Skipped-Dual-Tests:` -> PASS
        attested_findings = vtp.verify_parity(
            before,
            [bazel_after],
            states,
            commit_msg="Skipped-Dual-Tests: //src/foo:foo-tests\nBug: 12345\n",
        )
        self.assertEqual(attested_findings, [])

        # Missing Bazel export (only `-gn` present) -> ERROR
        drop_bz_findings = vtp.verify_parity(before, [gn_dual_after], states)
        self.assertEqual(len(drop_bz_findings), 1)
        self.assertEqual(
            drop_bz_findings[0]["category"], "dual_build_bazel_variant_missing"
        )

    def test_06_blind_spot_3_case3_gn2gone_retires_gn_dual_cleanly_if_envs_kept(
        self,
    ) -> None:
        nuc_env = {"dimensions": {"device_type": "NUC11"}}
        emu_env = {"dimensions": {"device_type": "AEMU"}}
        before = [
            _device_entry(
                "foo-tests",
                label="@@//src/foo:foo-tests",
                source_label="//src/foo:foo-tests",
                envs=[emu_env, nuc_env],
            ),
            _device_entry(
                "foo-tests-gn",
                label="//src/foo:foo-tests(//build/toolchain/fuchsia:x64)",
                source_label="//src/foo:foo-tests",
                envs=[emu_env, nuc_env],
            ),
        ]
        states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn=(
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'fuchsia_unittest_package("foo-tests") {}\n'
                ),
                after_gn=None,
                after_bazel='fx_unittest_package(name = "foo-tests")',
            )
        }
        # Bazel keeps all environments of `gn_dual` -> PASS
        after_ok = [
            _device_entry(
                "foo-tests",
                label="@@//src/foo:foo-tests",
                source_label="//src/foo:foo-tests",
                envs=[emu_env, nuc_env],
            )
        ]
        self.assertEqual(vtp.verify_parity(before, after_ok, states), [])

        # Bazel lost `NUC11` environment that `gn_dual` had -> ERROR
        after_lost_nuc = [
            _device_entry(
                "foo-tests",
                label="@@//src/foo:foo-tests",
                source_label="//src/foo:foo-tests",
                envs=[emu_env],
            )
        ]
        lost_findings = vtp.verify_parity(before, after_lost_nuc, states)
        self.assertTrue(
            any(
                f["category"] == "test_environments_lost" for f in lost_findings
            )
        )

    def test_07_blind_spot_4_build_only_max_severity_and_cpu_regressions(
        self,
    ) -> None:
        before = [_device_entry("foo-tests", max_severity="ERROR")]
        states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn='fuchsia_unittest_package("foo-tests") {}',
                after_gn=None,
                after_bazel='fx_unittest_package(name = "foo-tests")',
            )
        }

        # Flipping `build_only: False -> True` -> ERROR
        after_bo = [
            _device_entry(
                "foo-tests",
                label="@@//src/foo:foo-tests",
                max_severity="ERROR",
                build_only=True,
                envs=[],
            )
        ]
        bo_findings = vtp.verify_parity(before, after_bo, states)
        self.assertEqual(len(bo_findings), 1)
        self.assertEqual(bo_findings[0]["category"], "test_became_build_only")

        # Changing `max_severity` (`ERROR` -> `WARN`) -> ERROR
        after_sev = [
            _device_entry(
                "foo-tests",
                label="@@//src/foo:foo-tests",
                max_severity="WARN",
            )
        ]
        sev_findings = vtp.verify_parity(before, after_sev, states)
        self.assertEqual(len(sev_findings), 1)
        self.assertEqual(
            sev_findings[0]["category"], "test_max_severity_changed"
        )

        # Changing `cpu` (`x64` -> `arm64`) -> ERROR
        after_cpu = [
            _device_entry(
                "foo-tests",
                label="@@//src/foo:foo-tests",
                max_severity="ERROR",
                cpu="arm64",
            )
        ]
        cpu_findings = vtp.verify_parity(before, after_cpu, states)
        self.assertEqual(len(cpu_findings), 1)
        self.assertEqual(cpu_findings[0]["category"], "test_cpu_mismatch")

    def test_08_blind_spot_5_renamed_tests_bijection_and_collapse_rejection(
        self,
    ) -> None:
        before = [
            _device_entry("old-a-tests", source_label="//src/foo:old-a-tests"),
            _device_entry("old-b-tests", source_label="//src/foo:old-b-tests"),
        ]
        after = [
            _device_entry(
                "new-a-tests",
                label="@@//src/foo:new-a-tests",
                source_label="//src/foo:new-a-tests",
            ),
            _device_entry(
                "new-b-tests",
                label="@@//src/foo:new-b-tests",
                source_label="//src/foo:new-b-tests",
            ),
        ]
        states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn="...",
                after_gn=None,
                after_bazel="...",
            )
        }
        valid_msg = (
            "Migrate foo\n\n"
            "Renamed-Tests: //src/foo:old-a-tests -> //src/foo:new-a-tests\n"
            "Renamed-Tests: //src/foo:old-b-tests -> //src/foo:new-b-tests\n"
        )
        self.assertEqual(
            vtp.verify_parity(before, after, states, commit_msg=valid_msg), []
        )

        # Collapsing 2 old tests onto the same new target -> ERROR
        collapse_msg = (
            "Migrate foo\n\n"
            "Renamed-Tests: //src/foo:old-a-tests -> //src/foo:new-a-tests\n"
            "Renamed-Tests: //src/foo:old-b-tests -> //src/foo:new-a-tests\n"
        )
        collapse_findings = vtp.verify_parity(
            before, after[:1], states, commit_msg=collapse_msg
        )
        self.assertTrue(
            any(
                f["category"] == "invalid_renamed_tests_footer"
                for f in collapse_findings
            )
        )

    def test_09_blind_spot_5_host_wrapper_1_to_1_match_and_collapse_detection(
        self,
    ) -> None:
        # Single `//src/foo:foo_lib_test` -> `//src/foo:foo_host_test` passes.
        before_single = [
            _host_entry(
                "host_x64/foo_lib_test",
                "//src/foo:foo_lib_test(//build/toolchain:host_x64)",
                "//src/foo:foo_lib_test",
            )
        ]
        after_single = [
            _host_entry(
                "@@//src/foo:foo_host_test",
                "@@//src/foo:foo_host_test",
                "//src/foo:foo_host_test",
            )
        ]
        states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn='rustc_library("foo") { with_unit_tests = true }',
                after_gn=None,
                after_bazel='wrap_host_rust_test(name = "foo_host_test")',
            )
        }
        self.assertEqual(
            vtp.verify_parity(before_single, after_single, states), []
        )

        # Two baseline host tests sharing a stem (`foo_lib_test` + `foo_bin_test`)
        # collapsed into only ONE Bazel host test MUST fail!
        before_two = before_single + [
            _host_entry(
                "host_x64/foo_bin_test",
                "//src/foo:foo_bin_test(//build/toolchain:host_x64)",
                "//src/foo:foo_bin_test",
            )
        ]
        two_findings = vtp.verify_parity(before_two, after_single, states)
        self.assertEqual(len(two_findings), 1)
        self.assertEqual(
            two_findings[0]["category"], "test_dropped_from_tests_json"
        )

    def test_10_blind_spot_6_remediation_forbids_disputed_findings_waiver(
        self,
    ) -> None:
        self.assertIn("MUST NEVER waive dropped tests", vtp.REMEDIATION)
        self.assertIn("disputed_findings", vtp.REMEDIATION)
        self.assertNotIn("say why in `disputed_findings`", vtp.REMEDIATION)
        self.assertNotIn("say why in disputed_findings", vtp.REMEDIATION)

    def test_11_cli_end_to_end_exit_codes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            before_p = pathlib.Path(tmp) / "before.json"
            after_p = pathlib.Path(tmp) / "after.json"
            states_p = pathlib.Path(tmp) / "states.json"
            before_p.write_text(
                json.dumps([_device_entry("foo-tests")]), encoding="utf-8"
            )
            after_p.write_text(json.dumps([]), encoding="utf-8")
            states_p.write_text(
                json.dumps(
                    {
                        "//src/foo": {
                            "before_gn": 'fuchsia_unittest_package("foo-tests") {}',
                            "after_gn": None,
                            "after_bazel": "",
                        }
                    }
                ),
                encoding="utf-8",
            )
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                rc = vtp.main(
                    [
                        "--before",
                        str(before_p),
                        "--after",
                        str(after_p),
                        "--package-states-json",
                        str(states_p),
                    ]
                )
            self.assertEqual(rc, 1)

    def _init_git_repo(self, root: pathlib.Path) -> None:
        for cmd in (
            ["git", "init", "-q"],
            ["git", "config", "user.email", "test-user"],
            ["git", "config", "user.name", "Test User"],
        ):
            subprocess.run(cmd, cwd=root, check=True)

    def test_13_commit_message_format_rejects_agent_deleted_tests_and_illegal_build_only(
        self,
    ) -> None:
        script = _CHECKS_DIR / "commit_message_format.sh"
        py_bin_dir = str(pathlib.Path(sys.executable).parent)
        env = dict(os.environ)
        env["PATH"] = f"{py_bin_dir}:{env.get('PATH', '')}"
        env["PYTHONDONTWRITEBYTECODE"] = "1"

        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._init_git_repo(repo)
            (repo / "src" / "foo").mkdir(parents=True)
            (repo / "src" / "foo" / "BUILD.gn").write_text(
                'source_set("foo") { sources = [ "foo.cc" ] }\n'
                'fuchsia_unittest_package("foo-tests") {}\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=repo, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            # Commit touching a test rule + claiming Build-Only: true +
            # agent TAG: planter + Deleted-Tests: -> both rejected!
            (repo / "src" / "foo" / "BUILD.gn").write_text(
                'source_set("foo") { sources = [ "foo.cc" ] }\n',
                encoding="utf-8",
            )
            (repo / "src" / "foo" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "foo", srcs = ["foo.cc"], alwayslink = True)\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            commit_msg = (
                "[bazel_migration] //src/foo\n\n"
                "Bug: 123456\n"
                "Deleted-Tests: //src/foo:foo-tests\n"
                "Build-Only: true\n"
                "Bazel-Migration-Target: //src/foo:foo\n"
                "Test: fx bazel build --config=fuchsia_platform @//src/foo\n"
                "Test: fx host-tool shac check\n"
                "TAG: planter\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            subprocess.run(
                ["git", "commit", "-q", "-m", commit_msg], cwd=repo, check=True
            )
            run_env = dict(
                env,
                PLANTER_WORKDIR=str(repo),
                PLANTER_TARGET_DIR="src/foo",
                PLANTER_CHANGE_BASE=base_sha,
            )
            out_bad = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            bad_cats = {f["category"] for f in out_bad}
            self.assertIn("forbidden_deleted_tests_footer", bad_cats)
            self.assertIn("illegal_build_only_footer", bad_cats)

            # Now test a pure library-only migration where test rules in
            # BUILD.gn are untouched and BUILD.bazel adds zero test rules ->
            # Build-Only: true IS permitted!
            (repo / "src" / "foo" / "BUILD.gn").write_text(
                'fuchsia_unittest_package("foo-tests") {}\n'
                "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                'source_set("foo") { sources = [ "foo.cc" ] }\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            clean_msg = (
                "[bazel_migration] //src/foo\n\n"
                "Build-Only: true\n"
                "Bazel-Migration-Target: //src/foo:foo\n"
                "Test: fx bazel build --config=fuchsia_platform @//src/foo\n"
                "Test: fx host-tool shac check\n"
                "TAG: planter\n"
                "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
            )
            subprocess.run(
                ["git", "commit", "--amend", "-q", "-m", clean_msg],
                cwd=repo,
                check=True,
            )
            out_ok = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            ok_cats = {f["category"] for f in out_ok}
            self.assertNotIn("illegal_build_only_footer", ok_cats)
            self.assertNotIn("forbidden_deleted_tests_footer", ok_cats)

    def test_14_hermetic_gitless_shim_executes_shell_checks(self) -> None:
        msg_script = _CHECKS_DIR / "commit_message_format.sh"

        with tempfile.TemporaryDirectory() as shim_tmp, tempfile.TemporaryDirectory() as repo_tmp:
            shim_dir = pathlib.Path(shim_tmp) / "shims"
            sys_bin = pathlib.Path(shim_tmp) / "sys_bin"
            sys_bin.mkdir(parents=True, exist_ok=True)
            for tool in ("sh", "bash", "dirname"):
                found_tool = shutil.which(tool)
                if found_tool:
                    (sys_bin / tool).symlink_to(found_tool)
            _install_hermetic_tool_shims(shim_dir, include_git=True)
            bash_bin = (
                str(sys_bin / "bash")
                if (sys_bin / "bash").exists()
                else "/bin/bash"
            )
            hermetic_env = {
                "PATH": f"{shim_dir}:{sys_bin}",
                "PYTHONDONTWRITEBYTECODE": "1",
                "HOME": shim_tmp,
            }
            repo = pathlib.Path(repo_tmp)
            git_exe = str(shim_dir / "git")
            subprocess.run(
                [git_exe, "init", "-q"],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )
            (repo / "src" / "foo").mkdir(parents=True)
            (repo / "src" / "foo" / "BUILD.gn").write_text(
                'source_set("foo") { sources = [ "foo.cc" ] }\n'
                'fuchsia_unittest_package("foo-tests") {}\n',
                encoding="utf-8",
            )
            subprocess.run(
                [git_exe, "add", "."],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )
            subprocess.run(
                [git_exe, "commit", "-q", "-m", "base"],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )
            base_sha = subprocess.check_output(
                [git_exe, "rev-parse", "HEAD"],
                cwd=repo,
                env=hermetic_env,
                text=True,
            ).strip()

            (repo / "src" / "foo" / "BUILD.gn").write_text(
                'source_set("foo") { sources = [ "foo.cc" ] }\n',
                encoding="utf-8",
            )
            (repo / "src" / "foo" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "foo", srcs = ["foo.cc"], alwayslink = True)\n',
                encoding="utf-8",
            )
            subprocess.run(
                [git_exe, "add", "."],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )
            subprocess.run(
                [
                    git_exe,
                    "commit",
                    "-q",
                    "-m",
                    (
                        "[bazel_migration] //src/foo\n\n"
                        "Build-Only: true\n"
                        "Bazel-Migration-Target: //src/foo:foo\n"
                        "Test: fx bazel build --config=fuchsia_platform @//src/foo\n"
                        "Test: fx host-tool shac check\n"
                        "TAG: planter\n"
                        "Change-Id: I1234567890abcdef1234567890abcdef12345678\n"
                    ),
                ],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )
            run_env = dict(
                hermetic_env,
                PLANTER_WORKDIR=str(repo),
                PLANTER_TARGET_DIR="src/foo",
                PLANTER_CHANGE_BASE=base_sha,
            )
            msg_out = json.loads(
                subprocess.check_output(
                    [bash_bin, str(msg_script)], env=run_env, text=True
                )
            )
            msg_cats = {f["category"] for f in msg_out}
            self.assertIn("illegal_build_only_footer", msg_cats)

    def test_15_reported_bugs_regression_coverage(self) -> None:
        # 1. Pure GN .gni refactoring of :tests groups (fxr/1903531):
        #    `tests.json` before and after are identical -> 0 findings.
        gn_refactor_before = [
            _device_entry(
                "storage-tests", source_label="//src/storage:storage-tests"
            )
        ]
        gn_refactor_states = {
            "//src": vtp.PackageState(
                pkg_dir="src",
                before_gn='group("tests") { deps = [ "storage:tests" ] }',
                after_gn='standardized_test_groups("tests") { tests = [ "storage:tests" ] }',
            ),
            "//src/storage": vtp.PackageState(
                pkg_dir="src/storage",
                before_gn='group("tests") { deps = [ ":storage-tests" ] }',
                after_gn='standardized_test_groups("tests") { hermetic_tests = [ ":storage-tests" ] }',
            ),
        }
        self.assertEqual(
            vtp.verify_parity(
                gn_refactor_before, gn_refactor_before, gn_refactor_states
            ),
            [],
        )

        # 2. Dual-build package where rustc_test("bin_test") is migrated to
        #    BUILD.bazel while fuchsia_test_package("pkg-cache-tests") (or a
        #    custom GN test wrapper) is kept above ## BAZEL2GN SENTINEL
        #    (fxr/1931890) -> 0 findings.
        pkg_cache_entry = _device_entry(
            "pkg-cache-tests",
            comp="pkg-cache-test",
            label="//src/sys/pkg/bin/pkg-cache:pkg-cache-tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/sys/pkg/bin/pkg-cache:pkg-cache-tests",
        )
        pkg_cache_states = {
            "//src/sys/pkg/bin/pkg-cache": vtp.PackageState(
                pkg_dir="src/sys/pkg/bin/pkg-cache",
                before_gn=(
                    'rustc_binary("bin") { with_unit_tests = true }\n'
                    'fuchsia_test_component("pkg-cache-test") { deps = [ ":bin_test" ] }\n'
                    'fuchsia_test_package("pkg-cache-tests") { test_components = [ ":pkg-cache-test" ] }\n'
                    'group("tests") { deps = [ ":pkg-cache-tests" ] }\n'
                ),
                after_gn=(
                    'fuchsia_test_component("pkg-cache-test") { deps = [ ":bin_test" ] }\n'
                    'fuchsia_test_package("pkg-cache-tests") { test_components = [ ":pkg-cache-test" ] }\n'
                    'group("tests") { deps = [ ":pkg-cache-tests" ] }\n'
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'rustc_test("bin_test") { sources = [ "src/main.rs" ] }\n'
                ),
                after_bazel='rustc_test(name = "bin_test", srcs = ["src/main.rs"])\n',
            )
        }
        self.assertEqual(
            vtp.verify_parity(
                [pkg_cache_entry], [pkg_cache_entry], pkg_cache_states
            ),
            [],
        )

        # 3. Pre-existing Bazel-only test in a dual-build package alongside a
        #    newly migrated dual-build test does not trigger false-positive
        #    `dual_build_gn_variant_dropped` -> 0 findings.
        preexisting_bazel = _device_entry(
            "existing-bazel-test",
            label="@@//src/foo:existing-bazel-test",
            source_label="//src/foo:existing-bazel-test",
        )
        new_gn_before = _device_entry(
            "new-tests",
            label="//src/foo:new-tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/foo:new-tests",
        )
        new_bz_after = _device_entry(
            "new-tests",
            label="@@//src/foo:new-tests",
            source_label="//src/foo:new-tests",
        )
        new_gn_dual_after = _device_entry(
            "new-tests-gn",
            label="//src/foo:new-tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/foo:new-tests",
        )
        mixed_states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn=(
                    'fuchsia_unittest_package("new-tests") {}\n'
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                ),
                after_gn=(
                    'fuchsia_unittest_package("new-tests") { package_name = "new-tests-gn" }\n'
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                ),
                after_bazel=(
                    'fx_unittest_package(name = "existing-bazel-test")\n'
                    'fx_unittest_package(name = "new-tests")\n'
                ),
            )
        }
        self.assertEqual(
            vtp.verify_parity(
                [preexisting_bazel, new_gn_before],
                [preexisting_bazel, new_bz_after, new_gn_dual_after],
                mixed_states,
            ),
            [],
        )

        # 4. Verify `cq_reachability.sh` on:
        #    - `test_data` component-only fixture wrapping `rustc_test` with
        #      `fx_component(testonly = True, deps = [":concurrency_test_bin"])`
        #      (fxr/1922326),
        #    - `build_test(tags = ["manual"])` wrapped by `host_test`
        #      (fxr/1932668), and
        #    - pre-existing `tags = ["manual"]` fixtures (fxr/1932747).
        cq_script = _CHECKS_DIR / "cq_reachability.sh"
        with tempfile.TemporaryDirectory() as shim_tmp, tempfile.TemporaryDirectory() as repo_tmp:
            shim_dir = pathlib.Path(shim_tmp) / "shims"
            sys_bin = pathlib.Path(shim_tmp) / "sys_bin"
            sys_bin.mkdir(parents=True, exist_ok=True)
            for tool in ("sh", "bash", "dirname"):
                found_tool = shutil.which(tool)
                if found_tool:
                    (sys_bin / tool).symlink_to(found_tool)
            _install_hermetic_tool_shims(shim_dir, include_git=True)
            bash_bin = (
                str(sys_bin / "bash")
                if (sys_bin / "bash").exists()
                else "/bin/bash"
            )
            hermetic_env = {
                "PATH": f"{shim_dir}:{sys_bin}",
                "PYTHONDONTWRITEBYTECODE": "1",
                "HOME": shim_tmp,
                "PLANTER_SKIP_FETCH": "1",
                "PLANTER_SKIP_BUILD": "1",
            }
            repo = pathlib.Path(repo_tmp)
            git_exe = str(shim_dir / "git")
            subprocess.run(
                [git_exe, "init", "-q"],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )
            (repo / "build" / "bazel" / "rules" / "testing").mkdir(parents=True)
            (
                repo / "build" / "bazel" / "rules" / "testing" / "fx_test.bzl"
            ).write_text("# stub\n", encoding="utf-8")

            # Set up `src/sys/test_runners/rust/test_data/concurrency-test`
            td_pkg = (
                repo
                / "src"
                / "sys"
                / "test_runners"
                / "rust"
                / "test_data"
                / "concurrency-test"
            )
            td_pkg.mkdir(parents=True)
            (td_pkg.parent / "BUILD.gn").write_text(
                'group("test_data") {\n'
                "  testonly = true\n"
                '  deps = [ "concurrency-test" ]\n'
                "}\n",
                encoding="utf-8",
            )
            (td_pkg / "BUILD.gn").write_text(
                'rustc_test("concurrency_test_bin") {\n'
                '  sources = [ "src/lib.rs" ]\n'
                "}\n"
                'fuchsia_component("concurrency-test") {\n'
                "  testonly = true\n"
                '  manifest = "meta/concurrency-test.cml"\n'
                '  deps = [ ":concurrency_test_bin" ]\n'
                "}\n",
                encoding="utf-8",
            )

            # Set up `build/bazel/host_tests` with `build_test(tags = ["manual"])`
            # wrapped by `host_test`, plus a manual `fx_unittest_package` fixture.
            ht_pkg = repo / "build" / "bazel" / "host_tests"
            ht_pkg.mkdir(parents=True)
            (ht_pkg / "BUILD.gn").write_text(
                'import("//build/bazel/bazel_test_suite.gni")\n'
                'bazel_test_suite("bazel_host_tests") {\n'
                '  tests = [ "//build/bazel/host_tests/..." ]\n'
                "}\n"
                'group("tests") {\n'
                "  testonly = true\n"
                '  deps = [ ":bazel_host_tests" ]\n'
                "}\n",
                encoding="utf-8",
            )
            (ht_pkg / "BUILD.bazel").write_text(
                "build_test(\n"
                '    name = "cfg_build_test",\n'
                '    targets = [":some_target"],\n'
                '    tags = ["manual"],\n'
                ")\n"
                "host_test(\n"
                '    name = "cfg_test",\n'
                '    binary = ":cfg_build_test",\n'
                ")\n"
                "fx_unittest_package(\n"
                '    name = "manual_fixture_pkg",\n'
                '    tags = ["manual"],\n'
                ")\n",
                encoding="utf-8",
            )

            subprocess.run(
                [git_exe, "add", "."],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )
            subprocess.run(
                [git_exe, "commit", "-q", "-m", "base"],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )
            base_sha = subprocess.check_output(
                [git_exe, "rev-parse", "HEAD"],
                cwd=repo,
                env=hermetic_env,
                text=True,
            ).strip()

            # Migrate `concurrency-test` to BUILD.bazel + dual-build BUILD.gn
            (td_pkg / "BUILD.bazel").write_text(
                "rustc_test(\n"
                '    name = "concurrency_test_bin",\n'
                '    srcs = ["src/lib.rs"],\n'
                ")\n"
                "fx_component(\n"
                '    name = "concurrency-test",\n'
                "    testonly = True,\n"
                '    manifest = "meta/concurrency-test.cml",\n'
                '    deps = [":concurrency_test_bin"],\n'
                ")\n",
                encoding="utf-8",
            )
            (td_pkg / "BUILD.gn").write_text(
                "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                'rustc_test("concurrency_test_bin") {\n'
                '  sources = [ "src/lib.rs" ]\n'
                "}\n"
                'fuchsia_component("concurrency-test") {\n'
                "  testonly = true,\n"
                '  manifest = "meta/concurrency-test.cml",\n'
                '  deps = [ ":concurrency_test_bin" ],\n'
                "}\n",
                encoding="utf-8",
            )
            subprocess.run(
                [git_exe, "add", "."],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )
            subprocess.run(
                [git_exe, "commit", "-q", "-m", "migrate concurrency-test"],
                cwd=repo,
                env=hermetic_env,
                check=True,
            )

            cq_env = dict(
                hermetic_env,
                PLANTER_WORKDIR=str(repo),
                PLANTER_TARGET_DIRS=(
                    "src/sys/test_runners/rust/test_data/concurrency-test,"
                    "build/bazel/host_tests"
                ),
                PLANTER_CHANGE_BASE=base_sha,
            )
            cq_out = json.loads(
                subprocess.check_output(
                    [bash_bin, str(cq_script)], env=cq_env, text=True
                )
            )
            cq_errors = [
                f
                for f in cq_out
                if str(f.get("severity", "")).lower() == "error"
            ]
            self.assertEqual(cq_errors, [])

    def test_16_unmigrated_gn_package_with_unchanged_bazel_is_not_case1(
        self,
    ) -> None:
        gn = 'group("tests") {\n  deps = [ ":foo_bind_test" ]\n}\n'
        gn_edited = 'group("tests") {\n  deps = []\n}\n'
        license_bazel = 'fuchsia_licenses(name = "pkg")\n'
        self.assertEqual(
            vtp.detect_package_mode(
                gn, gn_edited, license_bazel, before_bazel=license_bazel
            ),
            "gn_only",
        )
        # A newly written BUILD.bazel next to a kept GN file stays Case 1.
        self.assertEqual(
            vtp.detect_package_mode(gn, gn_edited, license_bazel),
            "case1_full_removal",
        )
        # Deleting BUILD.gn stays Case 1 even if BUILD.bazel is unchanged.
        self.assertEqual(
            vtp.detect_package_mode(
                gn, None, license_bazel, before_bazel=license_bazel
            ),
            "case1_full_removal",
        )

    def test_15_multiline_planter_managed_args_gn_and_large_scoped_error(
        self,
    ) -> None:
        mixed_plus_eq = (
            "host_labels += [\n"
            '  "//bundles/buildbot/host",\n'
            '  "//src/foo:tests",  # planter-managed\n'
            "  # planter-managed test label (task bar)\n"
            '  "//src/bar:tests",\n'
            "]\n"
        )
        stripped_plus_eq = vtp.strip_planter_managed_args_gn(mixed_plus_eq)
        self.assertIn('"//bundles/buildbot/host"', stripped_plus_eq)
        self.assertNotIn("//src/foo:tests", stripped_plus_eq)
        self.assertNotIn("//src/bar:tests", stripped_plus_eq)
        self.assertNotIn("planter-managed", stripped_plus_eq)

        preceding_eq_only = (
            "host_labels = [\n"
            "  # planter-managed\n"
            '  "//src/foo:tests",\n'
            "]\n"
        )
        self.assertEqual(
            vtp.strip_planter_managed_args_gn(preceding_eq_only),
            "host_labels = []\n",
        )

        preceding_eq_mixed = (
            "host_labels = [\n"
            "  # planter-managed\n"
            '  "//src/foo:tests",\n'
            '  "//src/keep:tests",\n'
            "]\n"
        )
        stripped_eq_mixed = vtp.strip_planter_managed_args_gn(
            preceding_eq_mixed
        )
        self.assertIn('"//src/keep:tests"', stripped_eq_mixed)
        self.assertNotIn("//src/foo:tests", stripped_eq_mixed)

        compound_args = (
            "host_labels = base_labels + [\n"
            '  "//src/foo:tests",  # planter-managed\n'
            "]\n"
            'developer_test_labels = dev_base + [ "//src/bar:tests" ]  # planter-managed\n'
            "target_labels += extra_base + [\n"
            '  "//src/baz:baz",  # planter-managed\n'
            "]\n"
            'universe_package_labels = ["//src/keep:pkg"] + ["//src/drop:pkg"]  # planter-managed\n'
        )
        self.assertEqual(
            vtp.strip_planter_managed_args_gn(compound_args),
            "host_labels = base_labels + []\n"
            "developer_test_labels = dev_base + []\n"
            "target_labels += extra_base + []\n"
            'universe_package_labels = ["//src/keep:pkg"] + []\n',
        )

        sh_path = _CHECKS_DIR / "tests_json_parity.sh"
        sh_txt = sh_path.read_text(encoding="utf-8")
        self.assertIn("elif total_scoped > 8:", sh_txt)
        self.assertIn(
            'scoped developer-root `fx gen` failed: "',
            sh_txt,
        )

    def test_16_resolve_highest_enclosing_groups_bounds_gn_refs_and_stops_at_product_roots(
        self,
    ) -> None:
        # 1. `test_data` fixture binaries transitively reachable from
        #    `//bundles/buildbot/core` must NOT climb into `//:all_package_manifest_paths`
        #    or `//build/images/...`, must memoize `gn_refs_fn` across sibling
        #    targets, and must emit no redundant scoped developer roots.
        calls: list[str] = []
        refs_graph = {
            "//src/sys/test_runners/gtest/test_data:sample_a": [
                "//src/sys/test_runners/gtest/test_data:gtest-test-data"
            ],
            "//src/sys/test_runners/gtest/test_data:sample_b": [
                "//src/sys/test_runners/gtest/test_data:gtest-test-data"
            ],
            "//src/sys/test_runners/gtest/test_data:gtest-test-data": [
                "//src/sys/test_runners/gtest:tests"
            ],
            "//bundles/buildbot/core:hermetic_tests": [
                "//:all_package_manifest_paths",
                "//build/images/fuchsia:fuchsia",
            ],
            "//:all_package_manifest_paths": ["//:default"],
        }

        def tracked_refs(lbl: str) -> list[str]:
            calls.append(lbl)
            return refs_graph.get(lbl, [])

        gn_files = {
            "src/sys/test_runners/gtest/test_data": (
                'test("sample_a") { sources = [ "a.cc" ] }\n'
                'test("sample_b") { sources = [ "b.cc" ] }\n'
                'fuchsia_package("gtest-test-data") { deps = [ ":sample_a", ":sample_b" ] }\n'
            ),
            "src/sys/test_runners/gtest": (
                'group("tests") { deps = [ "test_data:gtest-test-data" ] }\n'
            ),
            "src/sys": 'group("tests") { deps = [ "test_runners/gtest:tests" ] }\n',
            "bundles/buildbot/core": (
                'group("hermetic_tests") { deps = [ "//src/sys:tests" ] }\n'
            ),
        }
        uncovered = [
            {
                "label": "//src/sys/test_runners/gtest/test_data:sample_a",
                "is_host": False,
            },
            {
                "label": "//src/sys/test_runners/gtest/test_data:sample_b",
                "is_host": False,
            },
        ]
        host_roots, dev_roots = vtp.resolve_highest_enclosing_groups(
            uncovered, tracked_refs, gn_files
        )
        self.assertEqual(host_roots, [])
        self.assertEqual(dev_roots, [])
        self.assertNotIn("//:all_package_manifest_paths", calls)
        self.assertNotIn("//bundles/buildbot/core:hermetic_tests", calls)
        self.assertEqual(
            calls.count(
                "//src/sys/test_runners/gtest/test_data:gtest-test-data"
            ),
            1,
        )

        # 2. Enclosing groups do not climb into non-group ZBI/assembly targets,
        #    and `max_gn_refs_calls` caps total subprocess invocations.
        chain_calls = 0

        def runaway_refs(lbl: str) -> list[str]:
            nonlocal chain_calls
            chain_calls += 1
            idx = (
                int(lbl.rsplit("_", 1)[-1])
                if "_" in lbl and lbl.rsplit("_", 1)[-1].isdigit()
                else 0
            )
            return [f"//src/other:non_group_{idx + 1}"]

        h2, d2 = vtp.resolve_highest_enclosing_groups(
            [{"label": "//src/leaf:my_bin_test", "is_host": False}],
            runaway_refs,
            {"src/leaf": 'test("my_bin_test") {}\ngroup("tests") {}\n'},
            max_gn_refs_calls=5,
        )
        self.assertEqual(chain_calls, 5)
        self.assertEqual(d2, ["//src/leaf:tests"])
        self.assertEqual(h2, [])

        # Verify that a consolidated C++ test binary (`<stem>_tests_bin`) wrapped
        # by `host_test` in GN without `gn_output_name` matches a baseline
        # `test("<stem>_tests")` host entry 1:1 in Case 2 dual-build.
        host_before = _host_entry(
            "host_x64/widget_tests",
            label="//src/lib/widget:widget_tests(//build/toolchain:host_x64)",
            source_label="//src/lib/widget:widget_tests",
        )
        host_bz_after = _host_entry(
            "host_x64/widget_tests_host_test",
            label="@@//src/lib/widget:widget_tests_host_test",
            source_label="//src/lib/widget:widget_tests_host_test",
        )
        host_gn_after = _host_entry(
            "host_x64/widget_tests_bin",
            label="//src/lib/widget:widget_tests_bin(//build/toolchain:host_x64)",
            source_label="//src/lib/widget:widget_tests_bin",
        )
        widget_states = {
            "//src/lib/widget": vtp.PackageState(
                pkg_dir="src/lib/widget",
                before_gn='if (is_host) { test("widget_tests") {} }\n',
                after_gn=(
                    'if (is_host) { host_test("widget_tests_host_test") {} }\n'
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'cc_test_executable("widget_tests_bin") {}\n'
                ),
                after_bazel='fx_cc_test_binary(name = "widget_tests_bin")\n',
            )
        }
        self.assertEqual(
            vtp.verify_parity(
                [host_before],
                [host_bz_after, host_gn_after],
                widget_states,
            ),
            [],
        )

    def test_17_test_pilot_os_linux_component_url_parity(self) -> None:
        # Under `use_test_pilot = true`, GN `fuchsia_test_package` and
        # `fuchsia_unittest_package` emit `os = "linux"` alongside a
        # `fuchsia-pkg://` URL and device environments, while Bazel `fx_test`
        # emits `os = "fuchsia"` for the same component URL.
        def _pilot_gn_device_entry(
            pkg: str,
            label: str = "//src/foo:foo-tests(//build/toolchain/fuchsia:x64)",
            source_label: str = "//src/foo:foo-tests",
            max_severity: str = "WARN",
        ) -> dict[str, Any]:
            rec = _device_entry(
                pkg,
                label=label,
                source_label=source_label,
                max_severity=max_severity,
            )
            rec["test"]["os"] = "linux"
            rec["test"]["path"] = f"{pkg}_foo_test.cm_test.sh"
            return rec

        # 1. Untouched `-gn` dual-build device package + untouched co-located
        #    host unit test + GN device test package must never collide in the
        #    host pool or report false `test_dropped_from_tests_json` /
        #    `test_environments_lost` findings.
        untouched_gn_dual = _pilot_gn_device_entry(
            "other-tests-gn",
            label="//src/other:other-tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/other:other-tests",
        )
        untouched_bz_dev = _device_entry(
            "other-tests",
            label="@@//src/other:other-tests",
            source_label="//src/other:other-tests",
        )
        co_gn_dev = _pilot_gn_device_entry(
            "mixed-tests",
            label="//src/mixed:mixed-tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/mixed:mixed-tests",
        )
        co_bz_host = _host_entry(
            "//src/mixed:mixed_host_test",
            label="@@//src/mixed:mixed_host_test",
            source_label="//src/mixed:mixed_host_test",
        )
        untouched_pool = [
            untouched_gn_dual,
            untouched_bz_dev,
            co_gn_dev,
            co_bz_host,
        ]
        self.assertEqual(vtp.verify_parity(untouched_pool, untouched_pool), [])

        # 2. Case 2 dual-build migration of a `use_test_pilot` GN test package
        #    (`os = "linux"`) to Bazel `fx_unittest_package` (`os = "fuchsia"`)
        #    plus `-gn` GN copy (`os = "linux"`) passes cleanly and still
        #    enforces `max_severity` parity.
        before_mig = [_pilot_gn_device_entry("foo-tests", max_severity="ERROR")]
        after_bz = _device_entry(
            "foo-tests",
            label="@@//src/foo:foo-tests",
            source_label="//src/foo:foo-tests",
            max_severity="ERROR",
        )
        after_gn_dual = _pilot_gn_device_entry(
            "foo-tests-gn",
            max_severity="ERROR",
        )
        dual_states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn='fuchsia_unittest_package("foo-tests") {}',
                after_gn=(
                    'group("tests") { deps = [ ":foo-tests" ] }\n'
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'fuchsia_unittest_package("foo-tests") {\n'
                    '  package_name = "foo-tests-gn"\n'
                    "}\n"
                ),
                after_bazel='fx_unittest_package(name = "foo-tests")',
            )
        }
        self.assertEqual(
            vtp.verify_parity(
                before_mig, [after_bz, after_gn_dual], dual_states
            ),
            [],
        )
        after_bz_bad_sev = _device_entry(
            "foo-tests",
            label="@@//src/foo:foo-tests",
            source_label="//src/foo:foo-tests",
            max_severity="WARN",
        )
        sev_errs = vtp.verify_parity(
            before_mig, [after_bz_bad_sev, after_gn_dual], dual_states
        )
        self.assertEqual(len(sev_errs), 1)
        self.assertEqual(sev_errs[0]["category"], "test_max_severity_changed")

    def test_17_resolve_highest_enclosing_groups_foreach_parent_and_bare_subdir_dep(
        self,
    ) -> None:
        # Leaf rustc_test packaged by a parent foreach loop (like
        # //src/connectivity/network/tests/fidl/interfaces) must resolve via
        # the enclosing parent `:tests` group and bare `"tests"` subdir dep,
        # never falling back to the private leaf target itself.
        gn_files = {
            "src/net/tests/fidl/interfaces": (
                'rustc_test("interfaces") {\n'
                '  sources = [ "src/lib.rs" ]\n'
                '  visibility = [ "//src/net/tests/fidl:*" ]\n'
                "}\n"
            ),
            "src/net/tests/fidl": (
                'non_sharded_tests = [{ label = "interfaces" }]\n'
                "foreach(test, non_sharded_tests) {\n"
                "  _label = test.label\n"
                '  fuchsia_test_component("netstack-${_label}") {\n'
                "    deps = [ _label ]\n"
                "  }\n"
                "}\n"
                'group("tests") { deps = all_non_sharded }\n'
            ),
            "src/net/tests": 'group("tests") { deps = [ "fidl:tests" ] }\n',
            "src/net": 'group("tests") { deps = [ "tests" ] }\n',
        }
        uncovered = [
            {
                "label": "//src/net/tests/fidl/interfaces:interfaces",
                "is_host": False,
            }
        ]
        # 1. Off-CQ tree climbs to highest enclosing group //src/net:tests.
        host_roots, dev_roots = vtp.resolve_highest_enclosing_groups(
            uncovered, lambda _lbl: [], gn_files
        )
        self.assertEqual(host_roots, [])
        self.assertEqual(dev_roots, ["//src/net:tests"])

        # 2. When wired under //bundles/buildbot/core, no scoped root is emitted.
        cq_gn_files = dict(gn_files)
        cq_gn_files[
            "bundles/buildbot/core"
        ] = 'group("no_e2e_dep") { deps = [ "//src/net:tests" ] }\n'
        h2, d2 = vtp.resolve_highest_enclosing_groups(
            uncovered, lambda _lbl: [], cq_gn_files
        )
        self.assertEqual(h2, [])
        self.assertEqual(d2, [])

    def test_18_case2_driver_bind_bytecode_test_exempt_from_gn_dual_copy(
        self,
    ) -> None:
        before_gn = (
            'driver_bind_rules("foo_bind") { tests = "tests.json" }\n'
            'rustc_test("other_host_test") {}\n'
        )
        after_gn = (
            'group("tests") { testonly = true }\n'
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            'driver_bind_rules("foo_bind") {}\n'
        )
        after_bz = (
            'driver_bind_bytecode_test(\n    name = "foo_bind_test",\n    bytecode = ":foo_bind",\n    test_specification = "tests.json",\n)\n'
            'host_rustc_test(\n    name = "other_host_test",\n    srcs = ["lib.rs"],\n)\n'
        )
        states = {
            "src/devices/foo": vtp.PackageState(
                pkg_dir="src/devices/foo",
                before_gn=before_gn,
                after_gn=after_gn,
                after_bazel=after_bz,
            )
        }
        before_bind = [
            _host_entry(
                "host_x64/foo_bind_test",
                "//src/devices/foo:foo_bind_test(//build/toolchain:host_x64)",
                "//src/devices/foo:foo_bind_test",
            )
        ]
        after_bind = [
            _host_entry(
                "@@//src/devices/foo:foo_bind_test",
                "@@//src/devices/foo:foo_bind_test",
                "//src/devices/foo:foo_bind_test",
            )
        ]
        self.assertEqual(
            vtp.verify_parity(before_bind, after_bind, states),
            [],
        )

        # A regular host_rustc_test dropping its GN copy in Case 2 still fails.
        before_rust = [
            _host_entry(
                "host_x64/other_host_test",
                "//src/devices/foo:other_host_test(//build/toolchain:host_x64)",
                "//src/devices/foo:other_host_test",
            )
        ]
        after_rust = [
            _host_entry(
                "@@//src/devices/foo:other_host_test",
                "@@//src/devices/foo:other_host_test",
                "//src/devices/foo:other_host_test",
            )
        ]
        rust_findings = vtp.verify_parity(before_rust, after_rust, states)
        self.assertEqual(len(rust_findings), 1, rust_findings)
        self.assertEqual(
            rust_findings[0]["category"], "dual_build_gn_variant_dropped"
        )

    def test_19_ancillary_dual_build_and_fs_test_suite_above_sentinel(
        self,
    ) -> None:
        # 1. Pre-existing dual-build parent package touched only in BUILD.gn
        #    (BUILD.bazel unchanged) must not flag untouched GN-only tests
        #    (such as custom template suites) while still flagging dropped
        #    `-gn` copies of already dual-built tests.
        custom_gn = _device_entry(
            "demo-custom-suite",
            comp="demo-case",
            label="//src/demo:demo-custom-suite(//build/toolchain/fuchsia:x64)",
            source_label="//src/demo:demo-custom-suite",
        )
        dual_bz = _device_entry(
            "demo-unit-tests",
            comp="demo-unit-test",
            label="@@//src/demo:demo-unit-tests",
            source_label="//src/demo:demo-unit-tests",
        )
        dual_gn = _device_entry(
            "demo-unit-tests-gn",
            comp="demo-unit-test",
            label="//src/demo:demo-unit-tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/demo:demo-unit-tests",
        )
        parent_bazel = (
            'rustc_binary(name = "demo")\n'
            'fx_unittest_package(name = "demo-unit-tests")\n'
        )
        parent_gn_before = (
            'custom_test_suite("demo") {}\n'
            'group("tests") { deps = [ ":demo-unit-tests", "//src/demo/child:tests" ] }\n'
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            'rustc_binary("demo") {}\n'
        )
        parent_gn_after = (
            'custom_test_suite("demo") {}\n'
            'group("tests") { deps = [ ":demo-unit-tests" ] }\n'
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            'rustc_binary("demo") {}\n'
        )
        ancillary_states = {
            "//src/demo": vtp.PackageState(
                pkg_dir="src/demo",
                before_gn=parent_gn_before,
                after_gn=parent_gn_after,
                before_bazel=parent_bazel,
                after_bazel=parent_bazel,
            )
        }
        self.assertEqual(
            vtp.verify_parity(
                [custom_gn, dual_bz, dual_gn],
                [custom_gn, dual_bz, dual_gn],
                ancillary_states,
            ),
            [],
        )
        # Dropping the `-gn` copy of an already dual-built test still errors.
        dropped_dual = vtp.verify_parity(
            [custom_gn, dual_bz, dual_gn],
            [custom_gn, dual_bz],
            ancillary_states,
        )
        self.assertEqual(len(dropped_dual), 1, dropped_dual)
        self.assertEqual(
            dropped_dual[0]["category"], "dual_build_gn_variant_dropped"
        )

        # 2. Even when BUILD.bazel IS edited, `fs_test_suite("demo")` and
        #    `slow_fs_test_suite("demo")` above the sentinel are recognized as
        #    kept GN-only test packages (`demo-fs-tests`, `demo-slow-fs-tests`)
        #    even when `rustc_binary("demo")` shares the stem below the sentinel.
        fs_gn = _device_entry(
            "demo-fs-tests",
            comp="demo-access-tests",
            label="//src/demo:demo-fs-tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/demo:demo-fs-tests",
        )
        slow_fs_gn = _device_entry(
            "demo-slow-fs-tests",
            comp="demo-large-tests",
            label="//src/demo:demo-slow-fs-tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/demo:demo-slow-fs-tests",
        )
        fs_states = {
            "//src/demo": vtp.PackageState(
                pkg_dir="src/demo",
                before_gn=(
                    'fs_test_suite("demo") {}\n'
                    'slow_fs_test_suite("demo") {}\n'
                    'rustc_binary("demo") {}\n'
                ),
                after_gn=(
                    'fs_test_suite("demo") {}\n'
                    'slow_fs_test_suite("demo") {}\n'
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'rustc_binary("demo") {}\n'
                ),
                before_bazel=None,
                after_bazel='rustc_binary(name = "demo")\n',
            )
        }
        self.assertEqual(
            vtp.verify_parity(
                [fs_gn, slow_fs_gn], [fs_gn, slow_fs_gn], fs_states
            ),
            [],
        )

    def test_20_vendor_product_roots_resolution_and_build_product_args_gn(
        self,
    ) -> None:
        vpref = "vendor/acme"
        v_core = f"//{vpref}/bundles/buildbot/core"
        v_host = f"//{vpref}/bundles/buildbot/host"
        original = (
            'import("//boards/x64.gni")\n'
            'import("//products/minimal.gni")\n'
            "target_labels = []\n"
            "host_labels = []\n"
        )

        # 1. Public fuchsia.git dirs resolve to public buildbot roots.
        self.assertEqual(
            vtp.resolve_product_roots(["src/foo"]),
            (["//bundles/buildbot/core"], ["//bundles/buildbot/host"]),
        )

        # 2. Nested vendor target_dirs (and repo_prefix fallback) resolve to
        #    vendor buildbot roots.
        self.assertEqual(
            vtp.resolve_product_roots([f"{vpref}/foo/bar"]),
            ([v_core], [v_host]),
        )
        self.assertEqual(
            vtp.resolve_product_roots([], repo_prefix=vpref),
            ([v_core], [v_host]),
        )
        rendered_v = vtp.build_product_args_gn(
            original, target_dirs=[f"{vpref}/foo/bar"]
        )
        self.assertIn(f'target_labels += ["{v_core}"]', rendered_v)
        self.assertIn(f'host_labels += ["{v_host}"]', rendered_v)
        self.assertNotIn('"//bundles/buildbot/core"', rendered_v)
        self.assertNotIn('"//bundles/buildbot/host"', rendered_v)
        # Idempotent when vendor roots are already configured.
        self.assertEqual(
            vtp.build_product_args_gn(
                rendered_v, target_dirs=[f"{vpref}/foo/bar"]
            ),
            rendered_v,
        )

        # 3. Workdir-aware checks use vendor roots when present, fall back to
        #    public roots for vendor subtrees without buildbot bundles, and
        #    support mixed public + vendor target_dirs.
        with tempfile.TemporaryDirectory() as tmp:
            ws = pathlib.Path(tmp)
            for rel in (
                "bundles/buildbot/core/BUILD.gn",
                "bundles/buildbot/host/BUILD.gn",
                f"{vpref}/bundles/buildbot/core/BUILD.gn",
                f"{vpref}/bundles/buildbot/host/BUILD.gn",
                "vendor/partial/bundles/buildbot/core/BUILD.gn",
            ):
                p = ws / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text('group("default") {}\n', encoding="utf-8")

            self.assertEqual(
                vtp.resolve_product_roots(
                    [f"{vpref}/foo"], repo_prefix=vpref, workdir=str(ws)
                ),
                ([v_core], [v_host]),
            )
            self.assertEqual(
                vtp.resolve_product_roots(
                    ["vendor/nobundles/foo"],
                    repo_prefix="vendor/nobundles",
                    workdir=str(ws),
                ),
                (["//bundles/buildbot/core"], ["//bundles/buildbot/host"]),
            )
            partial_pref = "vendor/partial"
            partial_core = f"//{partial_pref}/bundles/buildbot/core"
            self.assertEqual(
                vtp.resolve_product_roots(
                    [f"{partial_pref}/foo"],
                    repo_prefix=partial_pref,
                    workdir=str(ws),
                ),
                ([partial_core], ["//bundles/buildbot/host"]),
            )
            self.assertEqual(
                vtp.resolve_product_roots(
                    ["src/foo", f"{vpref}/bar"], workdir=str(ws)
                ),
                (
                    ["//bundles/buildbot/core", v_core],
                    ["//bundles/buildbot/host", v_host],
                ),
            )

    def test_21_resolve_highest_enclosing_groups_vendor_cq_vs_product_bundle(
        self,
    ) -> None:
        vpref = "vendor/acme"
        v_core = f"//{vpref}/bundles/buildbot/core"
        v_host = f"//{vpref}/bundles/buildbot/host"
        v_prod = f"//{vpref}/bundles/buildbot/product_a"

        # 1. Fixture binary transitively wired under vendor core buildbot root
        #    is recognized as covered by primary CQ roots -> emits no scoped root.
        gn_files = {
            f"{vpref}/pkg/data": (
                'test("fixture_bin") { sources = [ "a.cc" ] }\n'
                'fuchsia_package("fixture_pkg") { deps = [ ":fixture_bin" ] }\n'
            ),
            f"{vpref}/pkg": (
                'group("tests") { deps = [ "data:fixture_pkg" ] }\n'
            ),
            vpref: 'group("tests") { deps = [ "pkg:tests" ] }\n',
            f"{vpref}/bundles/buildbot/core": (
                f'group("size-limited") {{ deps = [ "//{vpref}:tests" ] }}\n'
                'group("core") { deps = [ ":size-limited" ] }\n'
            ),
        }
        refs_graph = {
            f"//{vpref}/pkg/data:fixture_bin": [
                f"//{vpref}/pkg/data:fixture_pkg"
            ],
            f"//{vpref}/pkg/data:fixture_pkg": [f"//{vpref}/pkg:tests"],
            f"{v_core}:size-limited": ["//:all_package_manifest_paths"],
        }
        calls: list[str] = []

        def tracked_refs(lbl: str) -> list[str]:
            calls.append(lbl)
            return refs_graph.get(lbl, [])

        h_cq, d_cq = vtp.resolve_highest_enclosing_groups(
            [{"label": f"//{vpref}/pkg/data:fixture_bin", "is_host": False}],
            tracked_refs,
            gn_files,
            product_roots=[v_core, v_host],
        )
        self.assertEqual(h_cq, [])
        self.assertEqual(d_cq, [])
        self.assertNotIn("//:all_package_manifest_paths", calls)

        # 2. Off-CQ test wired ONLY into a product/arch-specific vendor bundle
        #    (NOT core/host) preserves the off-CQ `fx gn refs` fallback and
        #    stops below `//vendor/<name>/bundles/`, emitting `//vendor/<name>/off_cq:tests`.
        off_cq_gn = {
            f"{vpref}/off_cq": (
                'fuchsia_unittest_package("off-cq-tests") {}\n'
                'group("tests") { deps = [ ":off-cq-tests" ] }\n'
            ),
            f"{vpref}/bundles/buildbot/product_a": (
                f'group("product_a") {{ deps = [ "//{vpref}/off_cq:tests" ] }}\n'
            ),
        }
        off_cq_refs = {
            f"//{vpref}/off_cq:off-cq-tests": [f"//{vpref}/off_cq:tests"],
            f"//{vpref}/off_cq:tests": [f"{v_prod}:product_a"],
        }
        h_off, d_off = vtp.resolve_highest_enclosing_groups(
            [{"label": f"//{vpref}/off_cq:off-cq-tests", "is_host": False}],
            lambda lbl: off_cq_refs.get(lbl, []),
            off_cq_gn,
            product_roots=[v_core, v_host],
        )
        self.assertEqual(h_off, [])
        self.assertEqual(d_off, [f"//{vpref}/off_cq:tests"])

        # 3. Direct leaf test wired into a product bundle with no local `:tests`
        #    group falls back to the leaf target itself.
        leaf_gn = {
            f"{vpref}/leaf": 'fuchsia_unittest_package("leaf-tests") {}\n',
            f"{vpref}/bundles/buildbot/product_a": (
                f'group("product_a") {{ deps = [ "//{vpref}/leaf:leaf-tests" ] }}\n'
            ),
        }
        h_leaf, d_leaf = vtp.resolve_highest_enclosing_groups(
            [{"label": f"//{vpref}/leaf:leaf-tests", "is_host": False}],
            lambda lbl: (
                [f"{v_prod}:product_a"]
                if lbl == f"//{vpref}/leaf:leaf-tests"
                else []
            ),
            leaf_gn,
            product_roots=[v_core, v_host],
        )
        self.assertEqual(h_leaf, [])
        self.assertEqual(d_leaf, [f"//{vpref}/leaf:leaf-tests"])

        # 4. Dynamically discovered ancestor groups inside a DIFFERENT vendor
        #    repo's `bundles/` or `build/` (absent from initial inputs) must
        #    also stop climbing rather than being emitted as scoped roots.
        other_vpref = "vendor/other"
        cross_gn = {
            f"{vpref}/cross_pkg": (
                'fuchsia_unittest_package("cross-tests") {}\n'
                'group("tests") { deps = [ ":cross-tests" ] }\n'
            ),
        }
        cross_refs = {
            f"//{vpref}/cross_pkg:cross-tests": [f"//{vpref}/cross_pkg:tests"],
            f"//{vpref}/cross_pkg:tests": [
                f"//{other_vpref}/bundles/product_b:product_b",
                f"//{other_vpref}/bundles:all",
                f"//{other_vpref}/build/images:img_tests",
            ],
        }
        h_cross, d_cross = vtp.resolve_highest_enclosing_groups(
            [{"label": f"//{vpref}/cross_pkg:cross-tests", "is_host": False}],
            lambda lbl: cross_refs.get(lbl, []),
            cross_gn,
            product_roots=[v_core, v_host],
        )
        self.assertEqual(h_cross, [])
        self.assertEqual(d_cross, [f"//{vpref}/cross_pkg:tests"])

    def _write_fake_parity_fx(
        self,
        ws: pathlib.Path,
        gen_log: pathlib.Path,
        vpref: str,
    ) -> None:
        fx_py = ws / "scripts" / "_fake_fx.py"
        fx_py.parent.mkdir(parents=True, exist_ok=True)
        fx_py.write_text(
            "import json, os, pathlib, sys\n"
            f"ws = pathlib.Path({str(ws)!r})\n"
            f"gen_log = pathlib.Path({str(gen_log)!r})\n"
            f"vpref = {vpref!r}\n"
            "args = sys.argv[1:]\n"
            "if args[:2] == ['gn', 'refs']:\n"
            "    lbl = args[3] if len(args) > 3 else ''\n"
            "    refs_map = {\n"
            "        f'//{vpref}/off_cq:off-cq-tests': [f'//{vpref}/off_cq:tests'],\n"
            "        f'//{vpref}/off_cq:tests': [f'//{vpref}/bundles/buildbot/product_a:product_a'],\n"
            "    }\n"
            "    for r in refs_map.get(lbl, []):\n"
            "        print(r)\n"
            "    sys.exit(0)\n"
            "if args[:1] != ['gen']:\n"
            "    sys.exit(0)\n"
            "out_dir = ws / 'out' / 'default'\n"
            "args_txt = (out_dir / 'args.gn').read_text(encoding='utf-8')\n"
            "v_foo_gn = (ws / vpref / 'foo' / 'BUILD.gn').read_text(encoding='utf-8') if (ws / vpref / 'foo' / 'BUILD.gn').is_file() else ''\n"
            "v_foo_bz = (ws / vpref / 'foo' / 'BUILD.bazel').read_text(encoding='utf-8') if (ws / vpref / 'foo' / 'BUILD.bazel').is_file() else ''\n"
            "v_off_gn = (ws / vpref / 'off_cq' / 'BUILD.gn').read_text(encoding='utf-8') if (ws / vpref / 'off_cq' / 'BUILD.gn').is_file() else ''\n"
            "v_off_bz = (ws / vpref / 'off_cq' / 'BUILD.bazel').read_text(encoding='utf-8') if (ws / vpref / 'off_cq' / 'BUILD.bazel').is_file() else ''\n"
            "r_foo_gn = (ws / 'src' / 'root_pkg' / 'BUILD.gn').read_text(encoding='utf-8') if (ws / 'src' / 'root_pkg' / 'BUILD.gn').is_file() else ''\n"
            "r_foo_bz = (ws / 'src' / 'root_pkg' / 'BUILD.bazel').read_text(encoding='utf-8') if (ws / 'src' / 'root_pkg' / 'BUILD.bazel').is_file() else ''\n"
            "with open(gen_log, 'a', encoding='utf-8') as lf:\n"
            "    lf.write(json.dumps({\n"
            "        'args_gn': args_txt,\n"
            "        'v_foo_has_bazel': bool(v_foo_bz),\n"
            "        'v_foo_has_gn': bool(v_foo_gn),\n"
            "        'r_foo_has_bazel': bool(r_foo_bz),\n"
            "    }) + '\\n')\n"
            "def dev_rec(pkg, lbl, src_lbl):\n"
            "    url = f'fuchsia-pkg://fuchsia.com/{pkg}#meta/{pkg}.cm'\n"
            "    return {\n"
            "        'test': {\n"
            "            'name': url, 'package_url': url,\n"
            "            'label': lbl, 'source_label': src_lbl,\n"
            "            'os': 'fuchsia', 'cpu': 'x64',\n"
            "            'log_settings': {'max_severity': 'WARN'},\n"
            "        },\n"
            "        'environments': [{'dimensions': {'device_type': 'AEMU'}}],\n"
            "    }\n"
            "entries = []\n"
            "v_core = f'//{vpref}/bundles/buildbot/core'\n"
            "if f'\"{v_core}\"' in args_txt:\n"
            "    if 'fuchsia_unittest_package(\"foo-tests\")' in v_foo_gn:\n"
            "        entries.append(dev_rec('foo-tests', f'//{vpref}/foo:foo-tests(//build/toolchain/fuchsia:x64)', f'//{vpref}/foo:foo-tests'))\n"
            "    if 'fx_unittest_package(name = \"foo-tests\")' in v_foo_bz:\n"
            "        entries.append(dev_rec('foo-tests', f'@@//{vpref}/foo:foo-tests', f'//{vpref}/foo:foo-tests'))\n"
            "if f'\"//{vpref}/off_cq:tests\"' in args_txt:\n"
            "    if 'fuchsia_unittest_package(\"off-cq-tests\")' in v_off_gn:\n"
            "        entries.append(dev_rec('off-cq-tests', f'//{vpref}/off_cq:off-cq-tests(//build/toolchain/fuchsia:x64)', f'//{vpref}/off_cq:off-cq-tests'))\n"
            "    if 'fx_unittest_package(name = \"off-cq-tests\")' in v_off_bz:\n"
            "        entries.append(dev_rec('off-cq-tests', f'@@//{vpref}/off_cq:off-cq-tests', f'//{vpref}/off_cq:off-cq-tests'))\n"
            "if '\"//bundles/buildbot/core\"' in args_txt:\n"
            "    if 'fuchsia_unittest_package(\"root-tests\")' in r_foo_gn:\n"
            "        entries.append(dev_rec('root-tests', '//src/root_pkg:root-tests(//build/toolchain/fuchsia:x64)', '//src/root_pkg:root-tests'))\n"
            "    if 'fx_unittest_package(name = \"root-tests\")' in r_foo_bz:\n"
            "        entries.append(dev_rec('root-tests', '@@//src/root_pkg:root-tests', '//src/root_pkg:root-tests'))\n"
            "(out_dir / 'tests.json').write_text(json.dumps(entries), encoding='utf-8')\n",
            encoding="utf-8",
        )
        fx_sh = ws / "scripts" / "fx"
        py_exe = os.path.abspath(sys.executable)
        fx_sh.write_text(
            f'#!/bin/sh\nexec "{py_exe}" -B "{fx_py}" "$@"\n',
            encoding="utf-8",
        )
        fx_sh.chmod(0o755)

    def test_22_tests_json_parity_sh_nested_vendor_repo_and_root_repo(
        self,
    ) -> None:
        script = _CHECKS_DIR / "tests_json_parity.sh"
        vpref = "vendor/acme"
        v_core = f"//{vpref}/bundles/buildbot/core"
        v_host = f"//{vpref}/bundles/buildbot/host"
        base_env = {
            k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")
        }
        base_env["PYTHONDONTWRITEBYTECODE"] = "1"

        with tempfile.TemporaryDirectory() as tmp:
            ws = pathlib.Path(tmp) / "ws"
            ws.mkdir()
            self._init_git_repo(ws)
            (ws / ".gitignore").write_text(
                "/vendor/\n/out/\n", encoding="utf-8"
            )
            (ws / ".fx-build-dir").write_text("out/default\n", encoding="utf-8")
            for rel in (
                "bundles/buildbot/core/BUILD.gn",
                "bundles/buildbot/host/BUILD.gn",
            ):
                p = ws / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text('group("default") {}\n', encoding="utf-8")
            (ws / "src" / "root_pkg").mkdir(parents=True)
            (ws / "src" / "root_pkg" / "BUILD.gn").write_text(
                'fuchsia_unittest_package("root-tests") {}\n',
                encoding="utf-8",
            )
            gen_log = ws / "out" / "gen.log"
            (ws / "out" / "default").mkdir(parents=True)
            orig_args = (
                'import("//boards/x64.gni")\n'
                'import("//products/minimal.gni")\n'
                "target_labels = []\n"
                "host_labels = []\n"
            )
            (ws / "out" / "default" / "args.gn").write_text(
                orig_args, encoding="utf-8"
            )
            self._write_fake_parity_fx(ws, gen_log, vpref)
            subprocess.run(["git", "add", "."], cwd=ws, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "root base"], cwd=ws, check=True
            )
            root_base = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=ws, text=True
            ).strip()

            # Initialize nested vendor sub-repository under vendor/acme.
            sub = ws / "vendor" / "acme"
            sub.mkdir(parents=True)
            self._init_git_repo(sub)
            for rel in (
                "bundles/buildbot/core/BUILD.gn",
                "bundles/buildbot/host/BUILD.gn",
            ):
                p = sub / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text('group("default") {}\n', encoding="utf-8")
            (sub / "bundles" / "buildbot" / "product_a").mkdir(parents=True)
            (
                sub / "bundles" / "buildbot" / "product_a" / "BUILD.gn"
            ).write_text(
                f'group("product_a") {{ deps = [ "//{vpref}/off_cq:tests" ] }}\n',
                encoding="utf-8",
            )
            (sub / "foo").mkdir(parents=True)
            (sub / "foo" / "BUILD.gn").write_text(
                'fuchsia_unittest_package("foo-tests") {}\n',
                encoding="utf-8",
            )
            (sub / "off_cq").mkdir(parents=True)
            (sub / "off_cq" / "BUILD.gn").write_text(
                'fuchsia_unittest_package("off-cq-tests") {}\n'
                'group("tests") { deps = [ ":off-cq-tests" ] }\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "sub base"], cwd=sub, check=True
            )
            sub_base = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=sub, text=True
            ).strip()

            # Migrate vendor/acme/foo from GN to Bazel (Case 1).
            (sub / "foo" / "BUILD.gn").unlink()
            (sub / "foo" / "BUILD.bazel").write_text(
                'fx_unittest_package(name = "foo-tests")\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "-A"], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", f"Migrate //{vpref}/foo"],
                cwd=sub,
                check=True,
            )

            # 1. Dry-run sees nested repo's changed files and vendor product roots.
            dry_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=f"{vpref}/foo",
                PLANTER_CHANGE_BASE=sub_base,
                PLANTER_BUILD_DRY_RUN="1",
            )
            dry_out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=dry_env, text=True
                )
            )
            self.assertEqual(len(dry_out), 1, dry_out)
            self.assertEqual(dry_out[0]["category"], "build_dry_run")
            self.assertIn(v_core, dry_out[0]["message"])
            self.assertIn(v_host, dry_out[0]["message"])

            # 2. Full parity pass on nested repo succeeds, reverts & restores
            #    files cleanly, and keeps state_dir and planter-workdir-build.lock
            #    under root .git (workdir_git_dir) for wait_for_tests_json_parity_restore.
            run_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=f"{vpref}/foo",
                PLANTER_CHANGE_BASE=sub_base,
                PLANTER_BUILD_NO_REUSE="1",
            )
            out_ok = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            errs_ok = [f for f in out_ok if f["severity"] == "ERROR"]
            self.assertEqual(errs_ok, [], out_ok)
            self.assertTrue(
                any(f["category"] == "tests_json_parity" for f in out_ok),
                out_ok,
            )
            # Working tree and args.gn are completely restored.
            self.assertFalse((sub / "foo" / "BUILD.gn").exists())
            self.assertEqual(
                (sub / "foo" / "BUILD.bazel").read_text(encoding="utf-8"),
                'fx_unittest_package(name = "foo-tests")\n',
            )
            self.assertEqual(
                (ws / "out" / "default" / "args.gn").read_text(
                    encoding="utf-8"
                ),
                orig_args,
            )
            # Baseline `fx gen` saw reverted GN file, removed BUILD.bazel, and
            # vendor buildbot roots; post-change `fx gen` saw BUILD.bazel.
            gen_calls = [
                json.loads(line)
                for line in gen_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertGreaterEqual(len(gen_calls), 2, gen_calls)
            self.assertTrue(gen_calls[0]["v_foo_has_gn"])
            self.assertFalse(gen_calls[0]["v_foo_has_bazel"])
            self.assertIn(f'"{v_core}"', gen_calls[0]["args_gn"])
            self.assertIn(f'"{v_host}"', gen_calls[0]["args_gn"])
            self.assertNotIn(
                '"//bundles/buildbot/core"', gen_calls[0]["args_gn"]
            )
            self.assertTrue(gen_calls[1]["v_foo_has_bazel"])
            self.assertFalse(gen_calls[1]["v_foo_has_gn"])
            # State and workdir build lock both live in workdir_git_dir (root .git).
            ws_state_dir = ws / ".git" / "planter-tests-json-parity"
            self.assertTrue(ws_state_dir.is_dir())
            self.assertFalse((ws_state_dir / "restore.json").exists())
            self.assertFalse(
                (sub / ".git" / "planter-tests-json-parity").exists()
            )
            self.assertTrue(
                (ws / ".git" / "planter-workdir-build.lock").is_file()
            )

            # 3. Dropping the test in the nested repo fails closed with
            #    workspace-relative `file` path.
            (sub / "foo" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "not_a_test")\n', encoding="utf-8"
            )
            out_drop = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            drop_errs = [
                f
                for f in out_drop
                if f["category"] == "test_dropped_from_tests_json"
            ]
            self.assertEqual(len(drop_errs), 1, out_drop)
            self.assertEqual(
                drop_errs[0].get("file"), f"{vpref}/foo/BUILD.bazel"
            )
            # Restore passing BUILD.bazel.
            (sub / "foo" / "BUILD.bazel").write_text(
                'fx_unittest_package(name = "foo-tests")\n',
                encoding="utf-8",
            )

            # 4. Off-CQ product-bundle test in vendor/acme/off_cq triggers the
            #    secondary scoped `fx gen` pass with `developer_test_labels`.
            gen_log.unlink()
            (sub / "off_cq" / "BUILD.gn").write_text(
                'group("tests") { testonly = true }\n', encoding="utf-8"
            )
            (sub / "off_cq" / "BUILD.bazel").write_text(
                'fx_unittest_package(name = "off-cq-tests")\n',
                encoding="utf-8",
            )
            off_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=f"{vpref}/off_cq",
                PLANTER_CHANGE_BASE=sub_base,
                PLANTER_BUILD_NO_REUSE="1",
            )
            out_off = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=off_env, text=True
                )
            )
            self.assertEqual(
                [f for f in out_off if f["severity"] == "ERROR"], [], out_off
            )
            off_calls = [
                json.loads(line)
                for line in gen_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertTrue(
                any(
                    f'developer_test_labels = ["//{vpref}/off_cq:tests"]'
                    in c["args_gn"]
                    for c in off_calls
                ),
                off_calls,
            )

            # 5. Interrupted-run journal stored under workdir_git_dir with
            #    missing backup/ is recovered by
            #    planter_check_lib.wait_for_tests_json_parity_restore(workdir)
            #    even without PLANTER_TARGET_DIR/PLANTER_TARGET_DIRS exported.
            (sub / "off_cq" / "BUILD.gn").write_text(
                'fuchsia_unittest_package("off-cq-tests") {}\n'
                'group("tests") { deps = [ ":off-cq-tests" ] }\n',
                encoding="utf-8",
            )
            (sub / "off_cq" / "BUILD.bazel").unlink()
            head_bz = b'fx_unittest_package(name = "foo-tests")\n'
            reverted_bz = b"# corrupted during interrupted run\n"
            journal_payload = json.dumps(
                {
                    "git_root": str(sub),
                    "repo_prefix": vpref,
                    "paths": [
                        {
                            "path": f"{vpref}/foo/BUILD.bazel",
                            "backup_state": "file:"
                            + hashlib.sha256(head_bz).hexdigest(),
                            "written_states": [
                                "file:"
                                + hashlib.sha256(reverted_bz).hexdigest()
                            ],
                        }
                    ],
                }
            )
            (sub / "foo" / "BUILD.bazel").write_bytes(reverted_bz)
            shutil.rmtree(ws_state_dir / "backup", ignore_errors=True)
            (ws_state_dir / "restore.json").write_text(
                journal_payload, encoding="utf-8"
            )
            subprocess.run(
                [
                    sys.executable,
                    "-c",
                    "import sys; sys.path.insert(0, sys.argv[1]); "
                    "import planter_check_lib as pcl; "
                    "pcl.wait_for_tests_json_parity_restore(sys.argv[2])",
                    str(_CHECKS_DIR),
                    str(ws),
                ],
                env=base_env,
                check=True,
            )
            self.assertEqual(
                (sub / "foo" / "BUILD.bazel").read_bytes(), head_bz
            )
            self.assertFalse((ws_state_dir / "restore.json").exists())

            # Also verify direct recovery under PLANTER_SKIP_BUILD=1 emits
            # `tests_json_parity_restored` and bypasses the bash early-exit
            # guard when PLANTER_IN_TESTS_JSON_PARITY_RESTORE=1.
            (sub / "foo" / "BUILD.bazel").write_bytes(reverted_bz)
            (ws_state_dir / "restore.json").write_text(
                journal_payload, encoding="utf-8"
            )
            rec_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=f"{vpref}/bar",
                PLANTER_TARGET_DIRS=f"{vpref}/foo,{vpref}/bar",
                PLANTER_SKIP_BUILD="1",
                PLANTER_IN_TESTS_JSON_PARITY_RESTORE="1",
            )
            out_rec = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=rec_env, text=True
                )
            )
            self.assertTrue(
                any(
                    f["category"] == "tests_json_parity_restored"
                    for f in out_rec
                ),
                out_rec,
            )
            self.assertEqual(
                (sub / "foo" / "BUILD.bazel").read_bytes(), head_bz
            )
            self.assertFalse((ws_state_dir / "restore.json").exists())

            # 6. Nested `.git` gitfile (`gitdir: ...`) resolves cleanly while
            #    keeping state_dir under workdir_git_dir.
            real_sub_git = ws / ".git" / "modules" / "vendor" / "acme"
            real_sub_git.parent.mkdir(parents=True, exist_ok=True)
            shutil.move(str(sub / ".git"), str(real_sub_git))
            (sub / ".git").write_text(
                f"gitdir: {real_sub_git}\n", encoding="utf-8"
            )
            out_gitfile = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            self.assertEqual(
                [f for f in out_gitfile if f["severity"] == "ERROR"],
                [],
                out_gitfile,
            )
            self.assertTrue(ws_state_dir.is_dir())
            self.assertFalse((ws_state_dir / "restore.json").exists())
            self.assertFalse(
                (real_sub_git / "planter-tests-json-parity").exists()
            )

            # 7. Root fuchsia.git migration still uses public buildbot roots.
            gen_log.unlink()
            (ws / "src" / "root_pkg" / "BUILD.gn").unlink()
            (ws / "src" / "root_pkg" / "BUILD.bazel").write_text(
                'fx_unittest_package(name = "root-tests")\n',
                encoding="utf-8",
            )
            root_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR="src/root_pkg",
                PLANTER_CHANGE_BASE=root_base,
                PLANTER_BUILD_NO_REUSE="1",
            )
            out_root = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=root_env, text=True
                )
            )
            self.assertEqual(
                [f for f in out_root if f["severity"] == "ERROR"], [], out_root
            )
            root_calls = [
                json.loads(line)
                for line in gen_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertGreaterEqual(len(root_calls), 2, root_calls)
            self.assertIn('"//bundles/buildbot/core"', root_calls[0]["args_gn"])
            self.assertIn('"//bundles/buildbot/host"', root_calls[0]["args_gn"])
            self.assertNotIn(f'"{v_core}"', root_calls[0]["args_gn"])
            self.assertFalse(root_calls[0]["r_foo_has_bazel"])
            self.assertTrue(root_calls[1]["r_foo_has_bazel"])

    def test_23_tests_json_parity_sh_nested_repo_hermetic_git_shim(
        self,
    ) -> None:
        script = _CHECKS_DIR / "tests_json_parity.sh"
        vpref = "vendor/acme"
        v_core = f"//{vpref}/bundles/buildbot/core"
        v_host = f"//{vpref}/bundles/buildbot/host"

        with tempfile.TemporaryDirectory() as shim_tmp, tempfile.TemporaryDirectory() as ws_tmp:
            shim_dir = pathlib.Path(shim_tmp) / "shims"
            sys_bin = pathlib.Path(shim_tmp) / "sys_bin"
            sys_bin.mkdir(parents=True, exist_ok=True)
            for tool in ("sh", "bash", "dirname"):
                found_tool = shutil.which(tool)
                if found_tool:
                    (sys_bin / tool).symlink_to(found_tool)
            _install_hermetic_tool_shims(shim_dir, include_git=True)
            bash_bin = (
                str(sys_bin / "bash")
                if (sys_bin / "bash").exists()
                else "/bin/bash"
            )
            hermetic_env = {
                "PATH": f"{shim_dir}:{sys_bin}",
                "PYTHONDONTWRITEBYTECODE": "1",
                "HOME": shim_tmp,
            }
            git_exe = str(shim_dir / "git")
            ws = pathlib.Path(ws_tmp)
            subprocess.run(
                [git_exe, "init", "-q"], cwd=ws, env=hermetic_env, check=True
            )
            (ws / ".gitignore").write_text(
                "/vendor/\n/out/\nfoo/bar/\n", encoding="utf-8"
            )
            (ws / "foo" / "bar").mkdir(parents=True)
            (ws / "foo" / "bar" / "x").write_text("ignored\n", encoding="utf-8")
            (ws / "sub" / "foo" / "bar").mkdir(parents=True)
            (ws / "sub" / "foo" / "bar" / "x").write_text(
                "tracked\n", encoding="utf-8"
            )
            (ws / ".fx-build-dir").write_text("out/default\n", encoding="utf-8")
            (ws / "out" / "default").mkdir(parents=True)
            (ws / "out" / "default" / "args.gn").write_text(
                "target_labels = []\nhost_labels = []\n", encoding="utf-8"
            )
            gen_log = ws / "out" / "gen.log"
            self._write_fake_parity_fx(ws, gen_log, vpref)
            subprocess.run(
                [git_exe, "add", "."], cwd=ws, env=hermetic_env, check=True
            )
            self.assertEqual(
                subprocess.check_output(
                    [git_exe, "ls-files", "out/"],
                    cwd=ws,
                    env=hermetic_env,
                    text=True,
                ).strip(),
                "",
            )
            tracked_ws = set(
                subprocess.check_output(
                    [git_exe, "ls-files"],
                    cwd=ws,
                    env=hermetic_env,
                    text=True,
                ).splitlines()
            )
            self.assertNotIn("foo/bar/x", tracked_ws)
            self.assertIn("sub/foo/bar/x", tracked_ws)
            subprocess.run(
                [git_exe, "commit", "-q", "-m", "root base"],
                cwd=ws,
                env=hermetic_env,
                check=True,
            )

            sub = ws / "vendor" / "acme"
            sub.mkdir(parents=True)
            subprocess.run(
                [git_exe, "init", "-q"], cwd=sub, env=hermetic_env, check=True
            )
            (sub / "foo").mkdir(parents=True)
            (sub / "foo" / "BUILD.gn").write_text(
                'fuchsia_unittest_package("foo-tests") {}\n',
                encoding="utf-8",
            )
            subprocess.run(
                [git_exe, "add", "."], cwd=sub, env=hermetic_env, check=True
            )
            subprocess.run(
                [git_exe, "commit", "-q", "-m", "sub base"],
                cwd=sub,
                env=hermetic_env,
                check=True,
            )
            sub_base = subprocess.check_output(
                [git_exe, "rev-parse", "HEAD"],
                cwd=sub,
                env=hermetic_env,
                text=True,
            ).strip()

            (sub / "foo" / "BUILD.gn").unlink()
            (sub / "foo" / "BUILD.bazel").write_text(
                'fx_unittest_package(name = "foo-tests")\n',
                encoding="utf-8",
            )
            subprocess.run(
                [git_exe, "add", "-A"], cwd=sub, env=hermetic_env, check=True
            )
            subprocess.run(
                [git_exe, "commit", "-q", "-m", f"Migrate //{vpref}/foo"],
                cwd=sub,
                env=hermetic_env,
                check=True,
            )

            run_env = dict(
                hermetic_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=f"{vpref}/foo",
                PLANTER_CHANGE_BASE=sub_base,
                PLANTER_BUILD_NO_REUSE="1",
            )
            out = json.loads(
                subprocess.check_output(
                    [bash_bin, str(script)], env=run_env, text=True
                )
            )
            self.assertEqual(
                [f for f in out if f["severity"] == "ERROR"], [], out
            )
            gen_calls = [
                json.loads(line)
                for line in gen_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertGreaterEqual(len(gen_calls), 2, gen_calls)
            self.assertIn(f'"{v_core}"', gen_calls[0]["args_gn"])
            self.assertIn(f'"{v_host}"', gen_calls[0]["args_gn"])
            self.assertTrue(gen_calls[0]["v_foo_has_gn"])
            self.assertFalse(gen_calls[0]["v_foo_has_bazel"])
            self.assertTrue(gen_calls[1]["v_foo_has_bazel"])

    def test_24_tests_json_parity_sh_bash_early_exit_guard(self) -> None:
        script = _CHECKS_DIR / "tests_json_parity.sh"
        vpref = "vendor/acme"
        base_env = {
            k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")
        }
        base_env["PYTHONDONTWRITEBYTECODE"] = "1"

        with tempfile.TemporaryDirectory() as tmp:
            ws = pathlib.Path(tmp) / "ws"
            ws.mkdir()
            self._init_git_repo(ws)
            (ws / ".gitignore").write_text(
                "/vendor/\n/out/\n", encoding="utf-8"
            )
            (ws / ".fx-build-dir").write_text("out/default\n", encoding="utf-8")
            (ws / "out" / "default").mkdir(parents=True)
            (ws / "out" / "default" / "args.gn").write_text(
                "target_labels = []\nhost_labels = []\n", encoding="utf-8"
            )
            self._write_fake_parity_fx(ws, ws / "out" / "gen.log", vpref)
            subprocess.run(["git", "add", "."], cwd=ws, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "root base"], cwd=ws, check=True
            )

            sub = ws / "vendor" / "acme"
            (sub / "foo").mkdir(parents=True)
            self._init_git_repo(sub)
            (sub / "foo" / "BUILD.gn").write_text(
                'fuchsia_unittest_package("foo-tests") {}\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "sub base"], cwd=sub, check=True
            )
            sub_base = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=sub, text=True
            ).strip()
            (sub / "foo" / "BUILD.bazel").write_text(
                'fx_unittest_package(name = "foo-tests")\n',
                encoding="utf-8",
            )

            # 1. Comma-separated / `//` / `./` / trailing-`/` forms matching the
            #    first directory must NOT early-exit with `[]`.
            for tdir, tdirs in (
                (f"{vpref}/foo", f"//{vpref}/foo/,./{vpref}/bar"),
                (f"./{vpref}/foo/", f"{vpref}/foo,{vpref}/bar"),
                (f"//{vpref}/foo", f" {vpref}/foo , {vpref}/bar "),
            ):
                env = dict(
                    base_env,
                    PLANTER_WORKDIR=str(ws),
                    PLANTER_TARGET_DIR=tdir,
                    PLANTER_TARGET_DIRS=tdirs,
                    PLANTER_CHANGE_BASE=sub_base,
                    PLANTER_BUILD_DRY_RUN="1",
                )
                out = json.loads(
                    subprocess.check_output(
                        ["bash", str(script)], env=env, text=True
                    )
                )
                self.assertEqual(len(out), 1, (tdir, tdirs, out))
                self.assertEqual(out[0]["category"], "build_dry_run")

            # 2. Non-first directory normally early-exits with `[]`.
            skip_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=f"{vpref}/bar",
                PLANTER_TARGET_DIRS=f"{vpref}/foo,{vpref}/bar",
                PLANTER_CHANGE_BASE=sub_base,
                PLANTER_BUILD_DRY_RUN="1",
            )
            skip_out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=skip_env, text=True
                )
            )
            self.assertEqual(skip_out, [])

            # 3. PLANTER_IN_TESTS_JSON_PARITY_RESTORE=1 bypasses the early-exit
            #    guard even when PLANTER_TARGET_DIR is not the first directory.
            restore_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=f"{vpref}/bar",
                PLANTER_TARGET_DIRS=f"{vpref}/foo,{vpref}/bar",
                PLANTER_SKIP_BUILD="1",
                PLANTER_IN_TESTS_JSON_PARITY_RESTORE="1",
            )
            restore_out = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=restore_env, text=True
                )
            )
            self.assertEqual(len(restore_out), 1, restore_out)
            self.assertEqual(
                restore_out[0]["category"], "tests_json_parity_skipped"
            )

    def test_25_vendor_size_limited_fallback_unit(self) -> None:
        vpref = "vendor/acme"
        v_core = f"//{vpref}/bundles/buildbot/core"
        v_sl = f"{v_core}:size-limited"
        v_host = f"//{vpref}/bundles/buildbot/host"

        # 1. `is_missing_prebuilt_read_file_error` matches only genuine missing
        #    prebuilt `read_file(...)` GN errors.
        self.assertTrue(
            vtp.is_missing_prebuilt_read_file_error(
                f"exit 1:\nERROR at //{vpref}/tests/ltp/BUILD.gn:72:37: "
                "Could not read file.\n"
                '  defs = read_file(defs_file, "json")\n'
                'I resolved this to "/ws/prebuilt/internal/vts_x64.json".\n'
            )
        )
        self.assertTrue(
            vtp.is_missing_prebuilt_read_file_error(
                "ERROR at //foo/BUILD.gn:10:1: Could not read file.\n"
                '  x = read_file(defs_path, "json")\n'
                'I resolved this to "/ws/prebuilt/foo/bar.json".\n'
            )
        )
        self.assertFalse(
            vtp.is_missing_prebuilt_read_file_error(
                "exit 1:\nERROR at //foo/BUILD.gn:1:1: Unexpected token.\n"
            )
        )
        self.assertFalse(
            vtp.is_missing_prebuilt_read_file_error(
                "exit 1:\nERROR Unresolved dependencies.\n"
                "//foo:bar needs //baz:qux\n"
            )
        )
        self.assertFalse(
            vtp.is_missing_prebuilt_read_file_error(
                "exit 1:\nERROR at //foo/BUILD.gn:5:1: Could not read file.\n"
                '  x = read_file("local.json", "json")\n'
                'I resolved this to "/ws/src/foo/local.json".\n'
            )
        )
        self.assertFalse(
            vtp.is_missing_prebuilt_read_file_error(
                'ERROR at //foo/BUILD.gn:2:1: Unable to load "/ws/prebuilt/a.gni".\n'
            )
        )

        # 2. Condition (a) and `prefer_size_limited_vendor_core` in
        #    `resolve_product_roots` and `build_product_args_gn`.
        with tempfile.TemporaryDirectory() as tmp:
            ws = pathlib.Path(tmp)
            for rel, body in (
                (
                    f"{vpref}/bundles/buildbot/core/BUILD.gn",
                    'group("size-limited") { testonly = true }\n'
                    'group("core") { testonly = true\n  public_deps = [ ":size-limited" ]\n}\n',
                ),
                (
                    f"{vpref}/bundles/buildbot/host/BUILD.gn",
                    'group("host") { testonly = true }\n',
                ),
                (
                    "vendor/nosl/bundles/buildbot/core/BUILD.gn",
                    '# group("size-limited") {}\n'
                    'group("core") { testonly = true }\n',
                ),
                (
                    "vendor/nosl/bundles/buildbot/host/BUILD.gn",
                    'group("host") { testonly = true }\n',
                ),
            ):
                p = ws / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(body, encoding="utf-8")

            # Without :size-limited in args.gn, full :core is preserved.
            empty_args = "target_labels = []\nhost_labels = []\n"
            self.assertEqual(
                vtp.resolve_product_roots(
                    [f"{vpref}/pkg"],
                    repo_prefix=vpref,
                    workdir=str(ws),
                    original_args=empty_args,
                ),
                ([v_core], [v_host]),
            )

            # Condition (a): args.gn already selects :size-limited -> keeps it
            # without injecting full :core.
            sl_args = (
                f'target_labels = [ "{v_sl}" ]\n'
                f'host_labels = [ "{v_host}" ]\n'
            )
            self.assertEqual(
                vtp.resolve_product_roots(
                    [f"{vpref}/pkg"],
                    repo_prefix=vpref,
                    workdir=str(ws),
                    original_args=sl_args,
                ),
                ([v_sl], [v_host]),
            )
            self.assertEqual(
                vtp.build_product_args_gn(
                    sl_args,
                    target_dirs=[f"{vpref}/pkg"],
                    repo_prefix=vpref,
                    workdir=str(ws),
                ),
                sl_args,
            )

            # Commented-out :size-limited or explicit :core + :size-limited stays on :core.
            comment_sl_args = (
                f'# target_labels = [ "{v_sl}" ]\n'
                "target_labels = []\nhost_labels = []\n"
            )
            self.assertEqual(
                vtp.resolve_product_roots(
                    [f"{vpref}/pkg"],
                    repo_prefix=vpref,
                    workdir=str(ws),
                    original_args=comment_sl_args,
                ),
                ([v_core], [v_host]),
            )
            both_args = (
                f'target_labels = [ "{v_core}", "{v_sl}" ]\nhost_labels = []\n'
            )
            self.assertEqual(
                vtp.resolve_product_roots(
                    [f"{vpref}/pkg"],
                    repo_prefix=vpref,
                    workdir=str(ws),
                    original_args=both_args,
                ),
                ([v_core], [v_host]),
            )

            # `prefer_size_limited_vendor_core=True` rewrites existing :core literals
            # in args.gn to :size-limited while preserving comments.
            core_args = (
                f'# keep comment "{v_core}"\n'
                f'target_labels = [ "{v_core}" ]\n'
                f'host_labels = [ "{v_host}" ]\n'
            )
            rewritten = vtp.build_product_args_gn(
                core_args,
                target_dirs=[f"{vpref}/pkg"],
                repo_prefix=vpref,
                workdir=str(ws),
                prefer_size_limited_vendor_core=True,
            )
            self.assertIn(f'# keep comment "{v_core}"', rewritten)
            self.assertIn(f'target_labels = [ "{v_sl}" ]', rewritten)
            self.assertNotIn(f'target_labels = [ "{v_core}" ]', rewritten)

            # Vendor bundle without `group("size-limited")` stays on :core.
            nosl_pref = "vendor/nosl"
            nosl_core = f"//{nosl_pref}/bundles/buildbot/core"
            nosl_host = f"//{nosl_pref}/bundles/buildbot/host"
            self.assertEqual(
                vtp.resolve_product_roots(
                    [f"{nosl_pref}/pkg"],
                    repo_prefix=nosl_pref,
                    workdir=str(ws),
                    original_args=f'target_labels = [ "{nosl_core}:size-limited" ]\n',
                    prefer_size_limited_vendor_core=True,
                ),
                ([nosl_core], [nosl_host]),
            )

        # 3. `resolve_highest_enclosing_groups` with `:size-limited` as the active
        #    product root: tests under `:size-limited` are covered ([]), whereas
        #    tests wired ONLY under `:core` (not `:size-limited`) are NOT falsely
        #    treated as covered and still emit their enclosing scoped group root.
        gn_files = {
            f"{vpref}/in_sl": (
                'fuchsia_unittest_package("sl-tests") {}\n'
                'group("tests") { deps = [ ":sl-tests" ] }\n'
            ),
            f"{vpref}/core_only": (
                'fuchsia_unittest_package("core-only-tests") {}\n'
                'group("tests") { deps = [ ":core-only-tests" ] }\n'
            ),
            f"{vpref}/bundles/buildbot/core": (
                f'group("size-limited") {{ deps = [ "//{vpref}/in_sl:tests" ] }}\n'
                f'group("core") {{ deps = [ ":size-limited", "//{vpref}/core_only:tests" ] }}\n'
            ),
        }
        h_sl, d_sl = vtp.resolve_highest_enclosing_groups(
            [{"label": f"//{vpref}/in_sl:sl-tests", "is_host": False}],
            lambda _lbl: [],
            gn_files,
            product_roots=[v_sl, v_host],
        )
        self.assertEqual(h_sl, [])
        self.assertEqual(d_sl, [])

        h_co, d_co = vtp.resolve_highest_enclosing_groups(
            [
                {
                    "label": f"//{vpref}/core_only:core-only-tests",
                    "is_host": False,
                }
            ],
            lambda lbl: (
                [f"//{vpref}/core_only:tests"]
                if lbl == f"//{vpref}/core_only:core-only-tests"
                else (
                    [f"{v_core}:core"]
                    if lbl == f"//{vpref}/core_only:tests"
                    else []
                )
            ),
            gn_files,
            product_roots=[v_sl, v_host],
        )
        self.assertEqual(h_co, [])
        self.assertEqual(d_co, [f"//{vpref}/core_only:tests"])

    def test_26_tests_json_parity_sh_size_limited_fallback_e2e(self) -> None:
        script = _CHECKS_DIR / "tests_json_parity.sh"
        vpref = "vendor/acme"
        v_core = f"//{vpref}/bundles/buildbot/core"
        v_sl = f"{v_core}:size-limited"
        v_host = f"//{vpref}/bundles/buildbot/host"
        base_env = {
            k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")
        }
        base_env["PYTHONDONTWRITEBYTECODE"] = "1"

        with tempfile.TemporaryDirectory() as tmp:
            ws = pathlib.Path(tmp) / "ws"
            ws.mkdir()
            self._init_git_repo(ws)
            (ws / ".gitignore").write_text(
                "/vendor/\n/out/\n", encoding="utf-8"
            )
            (ws / ".fx-build-dir").write_text("out/default\n", encoding="utf-8")
            (ws / "out" / "default").mkdir(parents=True)
            gen_log = ws / "out" / "gen.log"
            mode_file = ws / "out" / "core_fail_mode.txt"
            mode_file.write_text("missing_prebuilt", encoding="utf-8")

            fx_py = ws / "scripts" / "_fake_sl_fx.py"
            fx_py.parent.mkdir(parents=True, exist_ok=True)
            fx_py.write_text(
                "import json, pathlib, sys\n"
                f"ws = pathlib.Path({str(ws)!r})\n"
                f"gen_log = pathlib.Path({str(gen_log)!r})\n"
                f"mode_file = pathlib.Path({str(mode_file)!r})\n"
                f"vpref = {vpref!r}\n"
                "args = sys.argv[1:]\n"
                "if args[:2] == ['gn', 'refs']:\n"
                "    lbl = args[3] if len(args) > 3 else ''\n"
                "    refs_map = {\n"
                "        f'//{vpref}/core_only:co-tests': [f'//{vpref}/core_only:tests'],\n"
                "        f'//{vpref}/core_only:tests': [f'//{vpref}/bundles/buildbot/core:core'],\n"
                "    }\n"
                "    for r in refs_map.get(lbl, []):\n"
                "        print(r)\n"
                "    sys.exit(0)\n"
                "if args[:1] != ['gen']:\n"
                "    sys.exit(0)\n"
                "out_dir = ws / 'out' / 'default'\n"
                "args_txt = (out_dir / 'args.gn').read_text(encoding='utf-8')\n"
                "v_core = f'//{vpref}/bundles/buildbot/core'\n"
                "v_sl = f'{v_core}:size-limited'\n"
                "has_core = (f'\"{v_core}\"' in args_txt) or (f'\"{v_core}:core\"' in args_txt)\n"
                "has_sl = f'\"{v_sl}\"' in args_txt\n"
                "with open(gen_log, 'a', encoding='utf-8') as lf:\n"
                "    lf.write(json.dumps({'args_gn': args_txt, 'has_core': has_core, 'has_sl': has_sl}) + '\\n')\n"
                "if has_core:\n"
                "    mode = mode_file.read_text(encoding='utf-8').strip()\n"
                "    if mode == 'missing_prebuilt':\n"
                "        sys.stderr.write(\n"
                "            f'ERROR at //{vpref}/starnix/tests/ltp/BUILD.gn:72:37: Could not read file.\\n'\n"
                "            '  ltp_tests_definitions = read_file(ltp_tests_definitions_file, \"json\")\\n'\n"
                "            'I resolved this to \"/ws/prebuilt/starnix/internal/vts_ltp_x86_64.json\".\\n'\n"
                "        )\n"
                "        sys.exit(1)\n"
                "    elif mode == 'syntax_error':\n"
                "        sys.stderr.write(\n"
                "            f'ERROR at //{vpref}/bundles/buildbot/core/BUILD.gn:1:1: Unexpected token.\\n'\n"
                "        )\n"
                "        sys.exit(1)\n"
                "def dev_rec(pkg, lbl, src_lbl):\n"
                "    url = f'fuchsia-pkg://fuchsia.com/{pkg}#meta/{pkg}.cm'\n"
                "    return {\n"
                "        'test': {\n"
                "            'name': url, 'package_url': url,\n"
                "            'label': lbl, 'source_label': src_lbl,\n"
                "            'os': 'fuchsia', 'cpu': 'x64',\n"
                "            'log_settings': {'max_severity': 'WARN'},\n"
                "        },\n"
                "        'environments': [{'dimensions': {'device_type': 'AEMU'}}],\n"
                "    }\n"
                "entries = []\n"
                "foo_gn = (ws / vpref / 'foo' / 'BUILD.gn').read_text(encoding='utf-8') if (ws / vpref / 'foo' / 'BUILD.gn').is_file() else ''\n"
                "foo_bz = (ws / vpref / 'foo' / 'BUILD.bazel').read_text(encoding='utf-8') if (ws / vpref / 'foo' / 'BUILD.bazel').is_file() else ''\n"
                "co_gn = (ws / vpref / 'core_only' / 'BUILD.gn').read_text(encoding='utf-8') if (ws / vpref / 'core_only' / 'BUILD.gn').is_file() else ''\n"
                "co_bz = (ws / vpref / 'core_only' / 'BUILD.bazel').read_text(encoding='utf-8') if (ws / vpref / 'core_only' / 'BUILD.bazel').is_file() else ''\n"
                "if has_sl or has_core:\n"
                "    if 'fuchsia_unittest_package(\"foo-tests\")' in foo_gn:\n"
                "        entries.append(dev_rec('foo-tests', f'//{vpref}/foo:foo-tests(//build/toolchain/fuchsia:x64)', f'//{vpref}/foo:foo-tests'))\n"
                "    if 'fx_unittest_package(name = \"foo-tests\")' in foo_bz:\n"
                "        entries.append(dev_rec('foo-tests', f'@@//{vpref}/foo:foo-tests', f'//{vpref}/foo:foo-tests'))\n"
                "if f'\"//{vpref}/core_only:tests\"' in args_txt:\n"
                "    if 'fuchsia_unittest_package(\"co-tests\")' in co_gn:\n"
                "        entries.append(dev_rec('co-tests', f'//{vpref}/core_only:co-tests(//build/toolchain/fuchsia:x64)', f'//{vpref}/core_only:co-tests'))\n"
                "    if 'fx_unittest_package(name = \"co-tests\")' in co_bz:\n"
                "        entries.append(dev_rec('co-tests', f'@@//{vpref}/core_only:co-tests', f'//{vpref}/core_only:co-tests'))\n"
                "(out_dir / 'tests.json').write_text(json.dumps(entries), encoding='utf-8')\n",
                encoding="utf-8",
            )
            fx_sh = ws / "scripts" / "fx"
            fx_sh.write_text(
                f'#!/bin/sh\nexec "{os.path.abspath(sys.executable)}" -B "{fx_py}" "$@"\n',
                encoding="utf-8",
            )
            fx_sh.chmod(0o755)
            subprocess.run(["git", "add", "."], cwd=ws, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "root base"], cwd=ws, check=True
            )

            sub = ws / "vendor" / "acme"
            sub.mkdir(parents=True)
            self._init_git_repo(sub)
            (sub / "bundles" / "buildbot" / "core").mkdir(parents=True)
            (sub / "bundles" / "buildbot" / "core" / "BUILD.gn").write_text(
                f'group("size-limited") {{ deps = [ "//{vpref}/foo:tests" ] }}\n'
                f'group("core") {{ deps = [ ":size-limited", "//{vpref}/core_only:tests" ] }}\n',
                encoding="utf-8",
            )
            (sub / "bundles" / "buildbot" / "host").mkdir(parents=True)
            (sub / "bundles" / "buildbot" / "host" / "BUILD.gn").write_text(
                'group("host") { testonly = true }\n', encoding="utf-8"
            )
            (sub / "foo").mkdir(parents=True)
            (sub / "foo" / "BUILD.gn").write_text(
                'fuchsia_unittest_package("foo-tests") {}\n'
                'group("tests") { deps = [ ":foo-tests" ] }\n',
                encoding="utf-8",
            )
            (sub / "core_only").mkdir(parents=True)
            (sub / "core_only" / "BUILD.gn").write_text(
                'fuchsia_unittest_package("co-tests") {}\n'
                'group("tests") { deps = [ ":co-tests" ] }\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "."], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "sub base"], cwd=sub, check=True
            )
            sub_base = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=sub, text=True
            ).strip()

            # Migrate foo (covered by :size-limited).
            (sub / "foo" / "BUILD.gn").unlink()
            (sub / "foo" / "BUILD.bazel").write_text(
                'fx_unittest_package(name = "foo-tests")\n', encoding="utf-8"
            )
            subprocess.run(["git", "add", "-A"], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", f"Migrate //{vpref}/foo"],
                cwd=sub,
                check=True,
            )

            # 1. Condition (a): args.gn already selects :size-limited -> uses
            #    :size-limited directly without attempting :core.
            sl_args = (
                f'target_labels = [ "{v_sl}" ]\n'
                f'host_labels = [ "{v_host}" ]\n'
            )
            (ws / "out" / "default" / "args.gn").write_text(
                sl_args, encoding="utf-8"
            )
            run_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR=f"{vpref}/foo",
                PLANTER_CHANGE_BASE=sub_base,
                PLANTER_BUILD_NO_REUSE="1",
            )
            out_a = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            self.assertEqual(
                [f for f in out_a if f["severity"] == "ERROR"], [], out_a
            )
            self.assertFalse(
                any(
                    f["category"] == "tests_json_parity_size_limited_fallback"
                    for f in out_a
                ),
                out_a,
            )
            calls_a = [
                json.loads(line)
                for line in gen_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertTrue(all(not c["has_core"] for c in calls_a), calls_a)
            self.assertTrue(any(c["has_sl"] for c in calls_a), calls_a)

            # 2. Condition (b): args.gn has empty target_labels; baseline :core
            #    fails on missing //prebuilt/ read_file -> falls back to
            #    :size-limited, emits INFO diagnostic, succeeds, and caches
            #    fallback for subsequent runs.
            gen_log.unlink()
            shutil.rmtree(
                ws / ".git" / "planter-tests-json-parity", ignore_errors=True
            )
            empty_args = "target_labels = []\nhost_labels = []\n"
            (ws / "out" / "default" / "args.gn").write_text(
                empty_args, encoding="utf-8"
            )
            out_b = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            self.assertEqual(
                [f for f in out_b if f["severity"] == "ERROR"], [], out_b
            )
            self.assertTrue(
                any(
                    f["category"] == "tests_json_parity_size_limited_fallback"
                    and f["severity"] == "INFO"
                    for f in out_b
                ),
                out_b,
            )
            calls_b = [
                json.loads(line)
                for line in gen_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            # First call tried :core, second fell back to :size-limited,
            # third (after) used :size-limited directly.
            self.assertGreaterEqual(len(calls_b), 3, calls_b)
            self.assertTrue(calls_b[0]["has_core"], calls_b)
            self.assertTrue(
                calls_b[1]["has_sl"] and not calls_b[1]["has_core"], calls_b
            )
            self.assertTrue(
                calls_b[2]["has_sl"] and not calls_b[2]["has_core"], calls_b
            )
            self.assertEqual(
                (ws / "out" / "default" / "args.gn").read_text(
                    encoding="utf-8"
                ),
                empty_args,
            )

            # Cached baseline reuse skips :core completely on a follow-up run.
            gen_log.unlink()
            out_b_cached = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            self.assertEqual(
                [f for f in out_b_cached if f["severity"] == "ERROR"],
                [],
                out_b_cached,
            )
            self.assertTrue(
                any(
                    f["category"] == "tests_json_parity_size_limited_fallback"
                    for f in out_b_cached
                ),
                out_b_cached,
            )
            calls_cached = [
                json.loads(line)
                for line in gen_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertTrue(
                all(not c["has_core"] for c in calls_cached), calls_cached
            )

            # 3. Condition (b) + test wired ONLY under :core (outside
            #    :size-limited) still discovers it via off-CQ `fx gn refs`.
            gen_log.unlink()
            shutil.rmtree(
                ws / ".git" / "planter-tests-json-parity", ignore_errors=True
            )
            (sub / "core_only" / "BUILD.gn").write_text(
                'group("tests") { testonly = true }\n', encoding="utf-8"
            )
            (sub / "core_only" / "BUILD.bazel").write_text(
                'fx_unittest_package(name = "co-tests")\n', encoding="utf-8"
            )
            co_env = dict(
                run_env,
                PLANTER_TARGET_DIR=f"{vpref}/core_only",
            )
            out_co = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=co_env, text=True
                )
            )
            self.assertEqual(
                [f for f in out_co if f["severity"] == "ERROR"], [], out_co
            )
            calls_co = [
                json.loads(line)
                for line in gen_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertTrue(
                any(
                    f'developer_test_labels = ["//{vpref}/core_only:tests"]'
                    in c["args_gn"]
                    for c in calls_co
                ),
                calls_co,
            )

            # 4. Non-prebuilt GN syntax error on :core must NOT fall back to
            #    :size-limited; fails closed immediately with ERROR.
            gen_log.unlink()
            shutil.rmtree(
                ws / ".git" / "planter-tests-json-parity", ignore_errors=True
            )
            mode_file.write_text("syntax_error", encoding="utf-8")
            out_err = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            err_cats = [
                f["category"] for f in out_err if f["severity"] == "ERROR"
            ]
            self.assertIn("tests_json_parity_fx_gen_failed", err_cats, out_err)
            calls_err = [
                json.loads(line)
                for line in gen_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertTrue(all(not c["has_sl"] for c in calls_err), calls_err)

    def test_27_tests_json_parity_sh_jiri_skew_fails_closed_with_remediation(
        self,
    ) -> None:
        script = _CHECKS_DIR / "tests_json_parity.sh"
        base_env = {
            k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")
        }
        base_env["PYTHONDONTWRITEBYTECODE"] = "1"

        with tempfile.TemporaryDirectory() as tmp:
            ws = pathlib.Path(tmp) / "ws"
            ws.mkdir()
            self._init_git_repo(ws)
            (ws / ".gitignore").write_text(
                "/third_party/\n/out/\n", encoding="utf-8"
            )
            (ws / ".fx-build-dir").write_text("out/default\n", encoding="utf-8")
            (ws / "out" / "default").mkdir(parents=True)
            (ws / "out" / "default" / "args.gn").write_text(
                'target_labels = [ "//bundles/buildbot/core" ]\n'
                'host_labels = [ "//bundles/buildbot/host" ]\n',
                encoding="utf-8",
            )
            (ws / "bundles" / "buildbot" / "core").mkdir(parents=True)
            (ws / "bundles" / "buildbot" / "core" / "BUILD.gn").write_text(
                'group("core") {}\n', encoding="utf-8"
            )
            (ws / "bundles" / "buildbot" / "host").mkdir(parents=True)
            (ws / "bundles" / "buildbot" / "host" / "BUILD.gn").write_text(
                'group("host") {}\n', encoding="utf-8"
            )
            (ws / "build" / "skew").mkdir(parents=True)
            (ws / "build" / "skew" / "BUILD.gn").write_text(
                'import("//third_party/skew/src/foo.gn")\n', encoding="utf-8"
            )
            (ws / "src" / "pkg").mkdir(parents=True)
            (ws / "src" / "pkg" / "BUILD.gn").write_text(
                'source_set("pkg") {}\n', encoding="utf-8"
            )

            sub = ws / "third_party" / "skew" / "src"
            sub.mkdir(parents=True)
            self._init_git_repo(sub)
            (sub / "foo.gn").write_text("# v1\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "v1"], cwd=sub, check=True
            )
            exp_rev = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=sub, text=True
            ).strip()
            (sub / "foo.gn").write_text("# v2\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=sub, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "v2"], cwd=sub, check=True
            )

            (ws / "manifests").mkdir()
            (ws / "manifests" / "all").write_text(
                f'<manifest><projects><project name="skew" path="third_party/skew/src" revision="{exp_rev}"/></projects></manifest>\n',
                encoding="utf-8",
            )

            # Keep the fake `fx` control file outside the test git repo so
            # baseline reversion can never reset it.
            mode_file = pathlib.Path(tmp) / "gen_mode.txt"
            mode_file.write_text("baseline_skew", encoding="utf-8")
            fx_py = ws / "scripts" / "_fake_skew_fx.py"
            fx_py.parent.mkdir(parents=True, exist_ok=True)
            fx_py.write_text(
                "import json, pathlib, sys\n"
                f"ws = pathlib.Path({str(ws)!r})\n"
                f"mode_file = pathlib.Path({str(mode_file)!r})\n"
                "args = sys.argv[1:]\n"
                "if args[:1] != ['gen']:\n"
                "    sys.exit(0)\n"
                "mode = mode_file.read_text(encoding='utf-8').strip()\n"
                "has_bazel = (ws / 'src' / 'pkg' / 'BUILD.bazel').is_file()\n"
                "if (mode == 'baseline_skew' and not has_bazel) or (mode == 'after_fail' and has_bazel):\n"
                "    sys.stderr.write(\n"
                "        'ERROR at //build/skew/BUILD.gn:1:1: Unable to load.\\n'\n"
                "        'Unable to load \"//third_party/skew/src/foo.gn\".\\n'\n"
                "    )\n"
                "    sys.exit(1)\n"
                "(ws / 'out' / 'default' / 'tests.json').write_text('[]', encoding='utf-8')\n",
                encoding="utf-8",
            )
            fx_sh = ws / "scripts" / "fx"
            fx_sh.write_text(
                f'#!/bin/sh\nexec "{os.path.abspath(sys.executable)}" -B "{fx_py}" "$@"\n',
                encoding="utf-8",
            )
            fx_sh.chmod(0o755)
            subprocess.run(["git", "add", "."], cwd=ws, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "base"], cwd=ws, check=True
            )
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=ws, text=True
            ).strip()

            (ws / "src" / "pkg" / "BUILD.bazel").write_text(
                'fx_cc_library(name = "pkg")\n', encoding="utf-8"
            )
            run_env = dict(
                base_env,
                PLANTER_WORKDIR=str(ws),
                PLANTER_TARGET_DIR="src/pkg",
                PLANTER_CHANGE_BASE=base_sha,
                PLANTER_BUILD_NO_REUSE="1",
            )

            # 1. Baseline skew stays fail-closed (ERROR) with jiri-sync remediation.
            out_base = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            errs_base = [f for f in out_base if f["severity"] == "ERROR"]
            self.assertEqual(len(errs_base), 1, out_base)
            self.assertEqual(
                errs_base[0]["category"], "tests_json_parity_fx_gen_failed"
            )
            self.assertIn("third_party/skew/src", errs_base[0]["remediation"])
            self.assertIn("jiri worktree sync", errs_base[0]["remediation"])

            # 2. When baseline passed and post-change `after` fails, standard
            #    remediation is emitted without blaming jiri skew.
            mode_file.write_text("after_fail", encoding="utf-8")
            out_after = json.loads(
                subprocess.check_output(
                    ["bash", str(script)], env=run_env, text=True
                )
            )
            errs_after = [f for f in out_after if f["severity"] == "ERROR"]
            self.assertEqual(len(errs_after), 1, out_after)
            self.assertEqual(
                errs_after[0]["category"], "tests_json_parity_fx_gen_failed"
            )
            self.assertIn(
                "`fx gen` after the change failed", errs_after[0]["message"]
            )
            self.assertNotIn("jiri worktree sync", errs_after[0]["remediation"])

    def test_28_visibility_only_dual_build_and_foreach_kept_gn_tests(
        self,
    ) -> None:
        # 1. Pre-existing dual-build package whose BUILD.bazel only widens
        #    visibility on a helper library (synced into BUILD.gn below the
        #    sentinel) must not flag pre-existing GN-only foreach-generated
        #    tests, while still catching dropped `-gn` copies or dropped tests.
        foreach_gn_before = (
            "foreach(case, cases) {\n"
            '  pkg_name = "demo_${case}_no_err_logs"\n'
            "  fuchsia_test_with_expectations_package(pkg_name) {}\n"
            "}\n"
            'group("tests") { deps = [ ":demo_a_no_err_logs", ":dual_tests" ] }\n'
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            'source_set("util") {\n'
            '  visibility = [ ":*", "//src/other:*" ]\n'
            "}\n"
            'fuchsia_unittest_package("dual_tests") {\n'
            '  package_name = "dual_tests-gn"\n'
            "}\n"
        )
        foreach_gn_after = foreach_gn_before.replace(
            'visibility = [ ":*", "//src/other:*" ]',
            'visibility = [ ":*", "//src/other:*", "//src/downstream:*" ]',
        )
        bazel_before = (
            'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
            "fx_cc_library(\n"
            '    name = "util",\n'
            '    srcs = ["util.cc"],\n'
            '    visibility = ["//src/other:__pkg__"],\n'
            ")\n"
            'fx_unittest_package(name = "dual_tests")\n'
        )
        bazel_vis_after = (
            'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
            "fx_cc_library(\n"
            '    name = "util",\n'
            '    srcs = ["util.cc"],\n'
            "    visibility = [\n"
            '        "//src/downstream:__pkg__",\n'
            '        "//src/other:__pkg__",\n'
            "    ],\n"
            ")\n"
            'fx_unittest_package(name = "dual_tests")\n'
        )
        foreach_entry = _device_entry(
            "demo_a_no_err_logs",
            comp="demo_a_test",
            label="//src/demo:demo_a_no_err_logs(//build/toolchain/fuchsia:x64)",
            source_label="//src/demo:demo_a_no_err_logs",
        )
        dual_bz = _device_entry(
            "dual_tests",
            comp="dual_test",
            label="@@//src/demo:dual_tests",
            source_label="//src/demo:dual_tests",
        )
        dual_gn = _device_entry(
            "dual_tests-gn",
            comp="dual_test",
            label="//src/demo:dual_tests(//build/toolchain/fuchsia:x64)",
            source_label="//src/demo:dual_tests",
        )
        vis_states = {
            "//src/demo": vtp.PackageState(
                pkg_dir="src/demo",
                before_gn=foreach_gn_before,
                after_gn=foreach_gn_after,
                before_bazel=bazel_before,
                after_bazel=bazel_vis_after,
            )
        }
        self.assertTrue(
            vtp._bazel_unchanged_ignoring_visibility(
                bazel_before, bazel_vis_after
            )
        )
        self.assertEqual(
            vtp.verify_parity(
                [foreach_entry, dual_bz, dual_gn],
                [foreach_entry, dual_bz, dual_gn],
                vis_states,
            ),
            [],
        )
        # Dropping `-gn` of an already dual-built test still fails even on a
        # visibility-only BUILD.bazel edit.
        dropped_dual = vtp.verify_parity(
            [foreach_entry, dual_bz, dual_gn],
            [foreach_entry, dual_bz],
            vis_states,
        )
        self.assertEqual(len(dropped_dual), 1, dropped_dual)
        self.assertEqual(
            dropped_dual[0]["category"], "dual_build_gn_variant_dropped"
        )
        # Dropping a foreach test completely still fails.
        dropped_foreach = vtp.verify_parity(
            [foreach_entry, dual_bz, dual_gn],
            [dual_bz, dual_gn],
            vis_states,
        )
        self.assertEqual(
            [f["category"] for f in dropped_foreach],
            ["test_dropped_from_tests_json"],
        )
        # Editing `# @bazel2gn:skip` is semantic, not visibility-only.
        self.assertFalse(
            vtp._bazel_unchanged_ignoring_visibility(
                bazel_before,
                "# @bazel2gn:skip\n" + bazel_before,
            )
        )
        # Sentinel-less GN package with visibility-only BUILD.bazel edit stays gn_only.
        self.assertEqual(
            vtp.detect_package_mode(
                'group("tests") {}\n',
                'group("tests") {}\n',
                bazel_vis_after,
                before_bazel=bazel_before,
            ),
            "gn_only",
        )

        # 2. Even on a brand-new or semantically-changed Case 2 dual-build
        #    migration, unmigrated foreach-generated GN tests kept above the
        #    sentinel pass when absent from post-sentinel GN and BUILD.bazel.
        new_partial_gn = (
            "foreach(case, cases) {\n"
            '  pkg_name = "demo_${case}_no_err_logs"\n'
            "  fuchsia_test_with_expectations_package(pkg_name) {}\n"
            "}\n"
            'group("tests") { deps = [ ":demo_a_no_err_logs" ] }\n'
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            'source_set("util") { sources = [ "util.cc" ] }\n'
            'cc_test_executable("demo_a") { sources = [ "a_test.cc" ] }\n'
        )
        new_partial_bazel = (
            'fx_cc_library(name = "util", srcs = ["util.cc"])\n'
            'fx_cc_test_binary(name = "demo_a", srcs = ["a_test.cc"])\n'
            'host_test(name = "demo_a_host_test", binary = ":demo_a")\n'
        )
        partial_states = {
            "//src/demo": vtp.PackageState(
                pkg_dir="src/demo",
                before_gn=new_partial_gn.split("## BAZEL2GN SENTINEL")[0],
                after_gn=new_partial_gn,
                before_bazel=None,
                after_bazel=new_partial_bazel,
            )
        }
        self.assertEqual(
            vtp.verify_parity([foreach_entry], [foreach_entry], partial_states),
            [],
        )
        # A migrated host_test in BUILD.bazel that lacks its Bazel variant in
        # tests.json MUST still fail even when foreach GN tests exist above.
        host_gn = _host_entry(
            "host_x64/demo_a_host_test",
            "//src/demo:demo_a_host_test(//build/toolchain:host_x64)",
            "//src/demo:demo_a_host_test",
        )
        missing_host_bz = vtp.verify_parity(
            [foreach_entry, host_gn],
            [foreach_entry, host_gn],
            partial_states,
        )
        self.assertEqual(
            [f["category"] for f in missing_host_bz],
            ["dual_build_bazel_variant_missing"],
        )
        # A device test migrated into BUILD.bazel via `package_name = "..."`
        # with `@bazel2gn:skip` (not exported in tests.json) MUST still fail.
        migrated_pkg_bazel = (
            new_partial_bazel
            + 'fx_package(name = "a_pkg", package_name = "demo_a_no_err_logs")\n'
            + 'fx_test(name = "a_test", package = ":a_pkg")\n'
        )
        migrated_pkg_states = {
            "//src/demo": vtp.PackageState(
                pkg_dir="src/demo",
                before_gn=new_partial_gn.split("## BAZEL2GN SENTINEL")[0],
                after_gn=new_partial_gn,
                before_bazel=None,
                after_bazel=migrated_pkg_bazel,
            )
        }
        migrated_pkg_findings = vtp.verify_parity(
            [foreach_entry], [foreach_entry], migrated_pkg_states
        )
        self.assertEqual(
            {f["category"] for f in migrated_pkg_findings},
            {
                "dual_build_bazel_variant_missing",
                "dual_build_gn_variant_dropped",
            },
        )
        # Dynamic Starlark `for`-loop test generation in BUILD.bazel fails
        # closed (does not exempt unverified GN-only tests).
        dyn_bazel_states = {
            "//src/demo": vtp.PackageState(
                pkg_dir="src/demo",
                before_gn=new_partial_gn.split("## BAZEL2GN SENTINEL")[0],
                after_gn=new_partial_gn,
                before_bazel=None,
                after_bazel=(
                    'for c in ["a"]:\n'
                    '    fx_unittest_package(name = "demo_" + c + "_no_err_logs")\n'
                ),
            )
        }
        dyn_findings = vtp.verify_parity(
            [foreach_entry], [foreach_entry], dyn_bazel_states
        )
        self.assertEqual(
            {f["category"] for f in dyn_findings},
            {
                "dual_build_bazel_variant_missing",
                "dual_build_gn_variant_dropped",
            },
        )

    def test_29_case2_bootfs_test_parity(self) -> None:
        # BootFS tests use `/boot/test/<name>` (never `fuchsia-pkg://...` with
        # `-gn`), and `fx_bootfs_test` is `noGNEquivalent` in bazel2gn.
        def _bootfs_entry(
            test_name: str,
            label: str,
            source_label: str,
        ) -> dict[str, Any]:
            path = f"/boot/test/{test_name}"
            return {
                "test": {
                    "build_rule": "bootfs_test",
                    "name": path,
                    "path": path,
                    "label": label,
                    "source_label": source_label,
                    "os": "fuchsia",
                    "cpu": "x64",
                    "log_settings": {"max_severity": "WARN"},
                },
                "environments": [{"dimensions": {"device_type": "QEMU"}}],
            }

        gn_entry = _bootfs_entry(
            "sample-bootfs-test",
            label="//src/demo/bootfs_pkg:sample-bootfs-test(//build/toolchain/fuchsia:x64)",
            source_label="//src/demo/bootfs_pkg:sample-bootfs-test",
        )
        bz_entry = _bootfs_entry(
            "sample-bootfs-test",
            label="@@//src/demo/bootfs_pkg:sample-bootfs-test",
            source_label="//src/demo/bootfs_pkg:sample-bootfs-test",
        )

        # 1. Dual-build package keeping GN `bootfs_test()` above the sentinel
        #    while adding same-named `fx_bootfs_test()` in BUILD.bazel
        #    (excluded from core/minimal area `bazel_test_suite`) -> 0 findings.
        kept_above_states = {
            "//src/demo/bootfs_pkg": vtp.PackageState(
                pkg_dir="src/demo/bootfs_pkg",
                before_gn=(
                    'bootfs_test("sample-bootfs-test") {\n'
                    '  name = "sample-bootfs-test"\n'
                    '  deps = [ ":sample_bin" ]\n'
                    "}\n"
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'cc_test_executable("sample_bin") {}\n'
                ),
                after_gn=(
                    'bootfs_test("sample-bootfs-test") {\n'
                    '  name = "sample-bootfs-test"\n'
                    '  deps = [ ":sample_bin" ]\n'
                    "}\n"
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'cc_test_executable("sample_bin") {}\n'
                ),
                before_bazel='fx_cc_test_binary(name = "sample_bin")\n',
                after_bazel=(
                    'fx_cc_test_binary(name = "sample_bin")\n'
                    "fx_bootfs_test(\n"
                    '    name = "sample-bootfs-test",\n'
                    '    binary = ":sample_bin",\n'
                    ")\n"
                ),
            )
        }
        self.assertEqual(
            vtp.verify_parity([gn_entry], [gn_entry], kept_above_states),
            [],
        )

        # 2. Both GN `bootfs_test` (variant `gn`, not `gn_dual`) and Bazel
        #    `fx_bootfs_test` present in `tests.json` -> 0 findings.
        self.assertEqual(
            vtp.verify_parity(
                [gn_entry], [gn_entry, bz_entry], kept_above_states
            ),
            [],
        )

        # 3. Cut-over `fx_bootfs_test` (GN `bootfs_test` removed while sentinel
        #    remains for other targets, Bazel variant exported) -> 0 findings.
        cutover_states = {
            "//src/demo/bootfs_pkg": vtp.PackageState(
                pkg_dir="src/demo/bootfs_pkg",
                before_gn=kept_above_states["//src/demo/bootfs_pkg"].before_gn,
                after_gn=(
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'cc_test_executable("sample_bin") {}\n'
                ),
                before_bazel='fx_cc_test_binary(name = "sample_bin")\n',
                after_bazel=kept_above_states[
                    "//src/demo/bootfs_pkg"
                ].after_bazel,
            )
        }
        self.assertEqual(
            vtp.verify_parity([gn_entry], [bz_entry], cutover_states),
            [],
        )

        # 4. Dropping the BootFS test completely still fails closed.
        dropped = vtp.verify_parity([gn_entry], [], cutover_states)
        self.assertEqual(len(dropped), 1, dropped)
        self.assertEqual(dropped[0]["category"], "test_dropped_from_tests_json")

    def test_30_case2_attention_skip_pre_upload_and_committed_footer(
        self,
    ) -> None:
        # 1. Pre-upload uncommitted working tree (`commit_msg=""`): an explicit
        #    `# Needs reviewer attention (bazel2gn skip):` + `# @bazel2gn:skip`
        #    on `fx_package`/`fx_test` with the Bazel variant passing parity
        #    emits INFO instead of blocking with `dual_build_gn_variant_dropped`.
        before = [
            _device_entry(
                "foo_test_pkg",
                comp="foo_test",
                label="//src/foo:foo-test(//build/toolchain/fuchsia:x64)",
                source_label="//src/foo:foo-test",
            )
        ]
        bazel_after = [
            _device_entry(
                "foo_test_pkg",
                comp="foo_test",
                label="@@//src/foo:foo-test",
                source_label="//src/foo:foo-test",
            )
        ]
        attn_bazel = (
            "# Needs reviewer attention (bazel2gn skip): test hardcodes\n"
            "# fuchsia-pkg://fuchsia.com/foo_test_pkg#meta/foo.cm so\n"
            "# foo_test_pkg-gn fails at runtime.\n"
            "# @bazel2gn:skip\n"
            "fx_package(\n"
            '    name = "foo-test-pkg",\n'
            '    package_name = "foo_test_pkg",\n'
            '    test_components = [":foo-test-comp"],\n'
            ")\n\n"
            "# Needs reviewer attention (bazel2gn skip): test hardcodes\n"
            "# fuchsia-pkg://fuchsia.com/foo_test_pkg#meta/foo.cm.\n"
            "# @bazel2gn:skip\n"
            "fx_test(\n"
            '    name = "foo-test",\n'
            '    package = ":foo-test-pkg",\n'
            ")\n"
        )
        after_gn = (
            'group("tests") { testonly = true }\n'
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            'executable("bin") {}\n'
        )
        attn_states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn='fuchsia_test_package("foo-test") {}\n',
                after_gn=after_gn,
                after_bazel=attn_bazel,
            )
        }
        pre_upload_findings = vtp.verify_parity(
            before, bazel_after, attn_states, commit_msg=""
        )
        self.assertEqual(len(pre_upload_findings), 1, pre_upload_findings)
        self.assertEqual(pre_upload_findings[0]["severity"], "INFO")
        self.assertEqual(
            pre_upload_findings[0]["category"],
            "dual_build_gn_variant_skipped_pre_upload",
        )

        # 2. Bare `# @bazel2gn:skip` without `# Needs reviewer attention` still
        #    blocks pre-upload with `dual_build_gn_variant_dropped`.
        bare_skip_states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn='fuchsia_test_package("foo-test") {}\n',
                after_gn=after_gn,
                after_bazel=(
                    "# @bazel2gn:skip\n"
                    'fx_test(name = "foo-test", package = ":foo-test-pkg")\n'
                ),
            )
        }
        bare_findings = vtp.verify_parity(
            before, bazel_after, bare_skip_states, commit_msg=""
        )
        self.assertEqual(len(bare_findings), 1, bare_findings)
        self.assertEqual(bare_findings[0]["severity"], "ERROR")
        self.assertEqual(
            bare_findings[0]["category"], "dual_build_gn_variant_dropped"
        )

        # 3. Once committed (`commit_msg` non-empty), `Skipped-Dual-Tests:` is
        #    still required in the commit footers, with amend remediation.
        committed_missing = vtp.verify_parity(
            before,
            bazel_after,
            attn_states,
            commit_msg="[bazel_migration] //src/foo\n\nMigrated.\n",
        )
        self.assertEqual(len(committed_missing), 1, committed_missing)
        self.assertEqual(committed_missing[0]["severity"], "ERROR")
        self.assertEqual(
            committed_missing[0]["category"], "dual_build_gn_variant_dropped"
        )
        self.assertIn("git commit --amend", committed_missing[0]["remediation"])
        self.assertIn(
            "Skipped-Dual-Tests: //src/foo:foo-test",
            committed_missing[0]["remediation"],
        )

        # 4. Committed CL with `Skipped-Dual-Tests:` passes cleanly.
        committed_ok = vtp.verify_parity(
            before,
            bazel_after,
            attn_states,
            commit_msg=(
                "[bazel_migration] //src/foo\n\n"
                "Skipped-Dual-Tests: //src/foo:foo-test\n"
                "Bug: 12345\n"
            ),
        )
        self.assertEqual(committed_ok, [])

        # 5. Host unit test (`with_unit_tests = True`) skipped with attention
        #    marker pre-upload emits INFO while keeping Bazel parity enforced.
        before_host = [
            _host_entry(
                "host_x64/bar_lib_test",
                "//src/foo:bar_test(//build/toolchain:host_x64)",
                "//src/foo:bar_test",
            )
        ]
        after_host = [
            _host_entry(
                "@@//src/foo:bar_test",
                "@@//src/foo:bar_test",
                "//src/foo:bar_test",
            )
        ]
        host_states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn='rustc_library("bar") { with_unit_tests = true }\n',
                after_gn=(
                    "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                    'rustc_library("bar") {}\n'
                ),
                after_bazel=(
                    "rustc_library(\n"
                    '    name = "bar",\n'
                    "    # Needs reviewer attention (bazel2gn skip): expensive.\n"
                    "    # @bazel2gn:skip\n"
                    "    with_unit_tests = True,\n"
                    ")\n"
                ),
            )
        }
        host_pre_upload = vtp.verify_parity(
            before_host, after_host, host_states, commit_msg=""
        )
        self.assertEqual(len(host_pre_upload), 1, host_pre_upload)
        self.assertEqual(host_pre_upload[0]["severity"], "INFO")
        self.assertEqual(
            host_pre_upload[0]["category"],
            "dual_build_gn_variant_skipped_pre_upload",
        )

    def test_31_kept_gn_variable_and_dynamic_target_names(self) -> None:
        # Partial migration with a package-only BUILD.bazel (no sentinel) that
        # keeps GN tests instantiated via local variables, interpolation, and
        # foreach loops must not falsely report test_dropped_from_tests_json.
        after_gn = (
            'bazel_fuchsia_package("example-pkg") {\n'
            '  bazel_config = "fuchsia_platform"\n'
            "}\n"
            'package_name = "var-conformance-test"\n'
            "custom_conformance_test(package_name) {\n"
            "}\n"
            'prefix = "interp"\n'
            'custom_conformance_test("${prefix}-test") {\n'
            "}\n"
            'template("wrapper") {\n'
            "  custom_conformance_test(target_name) {}\n"
            "}\n"
        )
        after_bazel = 'fx_package(name = "example-pkg")\n'
        kept, has_dyn, _, _ = vtp._analyze_kept_gn_targets_above_sentinel(
            after_gn, after_bazel
        )
        self.assertIn("var-conformance-test", kept)
        self.assertIn("interp-test", kept)
        self.assertNotIn("example-pkg", kept)
        # Calls inside `template(...)` definitions must not set `has_dynamic`.
        self.assertFalse(has_dyn)

        before = [
            _device_entry(
                "var-conformance-test",
                source_label="//src/foo:var-conformance-test",
            ),
            _device_entry(
                "interp-test",
                source_label="//src/foo:interp-test",
            ),
        ]
        states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn=after_gn,
                after_gn=after_gn,
                after_bazel=after_bazel,
            )
        }
        self.assertEqual(vtp.verify_parity(before, before, states), [])

        # Dynamic foreach target invocation also preserves unmigrated GN tests,
        # while a target already declared in BUILD.bazel still fails if its
        # Bazel variant is missing from tests.json.
        foreach_gn = (
            "foreach(case, cases) {\n"
            '  name = "dyn-" + case\n'
            "  custom_conformance_test(name) {}\n"
            "}\n"
        )
        foreach_bazel = 'fx_unittest_package(name = "migrated-test")\n'
        foreach_states = {
            "//src/foo": vtp.PackageState(
                pkg_dir="src/foo",
                before_gn=foreach_gn,
                after_gn=foreach_gn,
                after_bazel=foreach_bazel,
            )
        }
        dyn_entry = [
            _device_entry("dyn-a", source_label="//src/foo:dyn-a"),
        ]
        self.assertEqual(
            vtp.verify_parity(dyn_entry, dyn_entry, foreach_states), []
        )
        migrated_only_gn = [
            _device_entry(
                "migrated-test", source_label="//src/foo:migrated-test"
            ),
        ]
        mig_findings = vtp.verify_parity(
            migrated_only_gn, migrated_only_gn, foreach_states
        )
        self.assertEqual(len(mig_findings), 1, mig_findings)
        self.assertEqual(
            mig_findings[0]["category"], "test_dropped_from_tests_json"
        )

    def test_32_wrapped_partial_migration_todo_recognized(self) -> None:
        wrapped_gn = (
            "# TODO(https://fxbug.dev/123456): partial migration: kept in GN\n"
            "# until //src/very/long/blocker:target migrates.\n"
            'fuchsia_test_package("kept-pkg") {\n'
            '  package_name = "kept-custom"\n'
            '  test_components = [ ":c" ]\n'
            "}\n"
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
        )
        kept = vtp._partial_migration_kept_test_packages(wrapped_gn)
        self.assertEqual(kept, {"kept-pkg", "kept-custom"})

    def test_33_python_mobly_test_discovered_as_host_gn_test(self) -> None:
        gn_txt = (
            'python_mobly_test("foo_e2e_test") {\n'
            '  main_source = "foo.py"\n'
            "}\n"
        )
        targets = vtp.extract_gn_test_targets(
            gn_txt, "src/testing/end_to_end/foo"
        )
        self.assertEqual(
            targets,
            [
                {
                    "label": "//src/testing/end_to_end/foo:foo_e2e_test",
                    "name": "foo_e2e_test",
                    "template": "python_mobly_test",
                    "is_host": True,
                }
            ],
        )
        self.assertIn("python_mobly_test", vtp.GN_DIRECT_TEST_TEMPLATES)
        self.assertIn("python_mobly_test", vtp.GN_HOST_ONLY_TEST_TEMPLATES)

    def test_34_tests_json_parity_ancestor_wiring_allows_test_kinds(
        self,
    ) -> None:
        sh_txt = (_CHECKS_DIR / "tests_json_parity.sh").read_text(
            encoding="utf-8"
        )
        m = re.search(
            r"def _is_ancestor_test_wiring_dir\(.*?\n(?=\n\n# Check whether)",
            sh_txt,
            re.S,
        )
        assert m is not None

        diff_by_file: dict[str, str] = {}
        seen_calls: list[list[str]] = []

        def mock_git(args: list[str]) -> str:
            seen_calls.append(args)
            if (
                len(args) == 5
                and args[:4] == ["diff", "-U0", "BASE", "--"]
                and args[4] in diff_by_file
            ):
                return diff_by_file[args[4]]
            raise AssertionError(f"unexpected git args: {args!r}")

        ns: dict[str, Any] = {
            "os": os,
            "re": re,
            "subprocess": subprocess,
            "paths": [
                "src/area/BUILD.gn",
                "src/area/sub/BUILD.bazel",
            ],
            "target_dirs": ["src/area/sub"],
            "change_base": "BASE",
            "git": mock_git,
        }
        exec(m.group(0), ns)
        is_ancestor_wiring = ns["_is_ancestor_test_wiring_dir"]
        paths_set = {"src/area/BUILD.gn", "src/area/sub/BUILD.bazel"}

        diff_by_file["src/area/BUILD.gn"] = (
            "--- a/src/area/BUILD.gn\n"
            "+++ b/src/area/BUILD.gn\n"
            "@@ -1,3 +1,13 @@\n"
            '+import("//build/bazel/bazel_test_suite.gni")\n'
            ' group("tests") {\n'
            "   testonly = true\n"
            "-  deps = []\n"
            '+  deps = [ ":e2e_tests" ]\n'
            " }\n"
            '+bazel_test_suite("e2e_tests") {\n'
            "+  testonly = true\n"
            '+  tests = [ "//src/area/sub:my_e2e_test" ]\n'
            "+  test_kinds = [\n"
            '+    "e2e",\n'
            "+  ]\n"
            "+  exclude_tests = [\n"
            '-    "//src/area/sub:old_test",\n'
            "+  ]\n"
            "+}\n"
        )
        self.assertTrue(is_ancestor_wiring("src/area", paths_set))
        self.assertEqual(
            seen_calls,
            [["diff", "-U0", "BASE", "--", "src/area/BUILD.gn"]],
        )

        diff_by_file["src/area/BUILD.gn"] = (
            "--- a/src/area/BUILD.gn\n"
            "+++ b/src/area/BUILD.gn\n"
            "@@ -1,2 +1,10 @@\n"
            '+group("e2e_tests") {\n'
            "+  testonly = true\n"
            "+  deps = [\n"
            '+    ":bazel_e2e_tests",\n'
            "+  ]\n"
            "+}\n"
            '+group("bootfs-tests") {\n'
            "+  testonly = true\n"
            "+  deps = [\n"
            '+    ":bazel_bootfs_tests",\n'
            "+  ]\n"
            "+}\n"
        )
        self.assertTrue(is_ancestor_wiring("src/area", paths_set))

        diff_by_file["src/area/BUILD.gn"] = (
            "--- a/src/area/BUILD.gn\n"
            "+++ b/src/area/BUILD.gn\n"
            "@@ -1,3 +1,6 @@\n"
            '+executable("helper_bin") {\n'
            '+  sources = [ "helper.cc" ]\n'
            "+}\n"
        )
        self.assertFalse(is_ancestor_wiring("src/area", paths_set))


def main() -> None:
    global _CHECKS_DIR
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--checks-dir", default="")
    args, remaining = parser.parse_known_args()
    if args.checks_dir:
        _CHECKS_DIR = pathlib.Path(args.checks_dir).resolve()
    unittest.main(argv=[sys.argv[0]] + remaining)


if __name__ == "__main__":
    main()
