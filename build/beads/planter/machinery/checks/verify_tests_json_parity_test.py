#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import contextlib
import io
import json
import os
import pathlib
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
        dirnames[:] = [d for d in dirnames if d != ".git"]
        for fname in filenames:
            full = pathlib.Path(dirpath) / fname
            rel = full.relative_to(repo).as_posix()
            out[rel] = full.read_text(encoding="utf-8", errors="replace")
    return out


def _state_path(repo: pathlib.Path) -> pathlib.Path:
    return repo / ".git" / "fake_state.json"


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
        raw_paths = [
            a
            for a in sub
            if a not in ("-A", "--all", "-u", "--") and not a.startswith("-")
        ]
        if not raw_paths or "." in raw_paths or "-A" in sub or "--all" in sub:
            state["index"] = wt
        else:
            index = dict(state["index"])
            for p in raw_paths:
                norm = p.strip().lstrip("./").strip("/")
                for k in list(index):
                    if not norm or k == norm or k.startswith(norm + "/"):
                        del index[k]
                for k, v in wt.items():
                    if not norm or k == norm or k.startswith(norm + "/"):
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
            for k in sorted(set(wt) - set(index) - set(head_tree)):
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
        if "--others" in flags:
            for k in sorted(wt):
                if k not in index and _matches_filters(k, paths):
                    print(k)
            return 0
        for k in sorted(index):
            if _matches_filters(k, paths):
                print(k)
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
            if name_status:
                print(f"{st}\\t{k}")
            else:
                print(k)
        return 0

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
