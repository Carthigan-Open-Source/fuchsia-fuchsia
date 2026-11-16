#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for commit_message_format.sh."""

import json
import os
import subprocess
import tempfile
import unittest

SCRIPT = os.path.join(
    os.path.dirname(os.path.abspath(__file__)), "commit_message_format.sh"
)


def _git(repo: str, *args: str) -> str:
    return subprocess.check_output(
        ["git", "-C", repo, *args], text=True
    ).strip()


def _init_repo(tmpdir: str, files: dict[str, str], message: str) -> str:
    _git(tmpdir, "init", "-q")
    _git(tmpdir, "config", "user.email", "test@example.com")
    _git(tmpdir, "config", "user.name", "Test User")
    for rel_path, content in files.items():
        full_path = os.path.join(tmpdir, rel_path)
        os.makedirs(os.path.dirname(full_path), exist_ok=True)
        with open(full_path, "w", encoding="utf-8") as f:
            f.write(content)
    _git(tmpdir, "add", ".")
    _git(tmpdir, "commit", "-q", "-m", "base")
    base_sha = _git(tmpdir, "rev-parse", "HEAD")
    return base_sha


def _run_commit_message_format(
    repo: str, base_sha: str, changed_files: list[str]
) -> list[dict]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")}
    env.update(
        {
            "PLANTER_WORKDIR": repo,
            "PLANTER_CHANGE_BASE": base_sha,
            "PLANTER_RESOLVED_CHANGE_BASE": base_sha,
            "PLANTER_CHANGED_FILES": "\n".join(changed_files),
        }
    )
    git_dir = _git(repo, "rev-parse", "--absolute-git-dir")
    with open(os.path.join(git_dir, "FETCH_HEAD"), "w") as fh:
        fh.write(base_sha + "\n")
    out = subprocess.run(
        ["bash", SCRIPT], env=env, capture_output=True, text=True, check=True
    )
    return json.loads(out.stdout)


class CommitMessageFormatTest(unittest.TestCase):
    def test_source_deletion_wording(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/foo/BUILD.gn": "",
                    "src/foo/lib.cc": "int foo() { return 0; }",
                },
                "base",
            )

            # Delete lib.cc and write new commit message
            _git(tmpdir, "rm", "src/foo/lib.cc")
            msg = """[bazel_migration] //src/foo

Delete lib.cc because it is unused dead code.

Test: fx lint
Change-Id: I1234567890
"""
            _git(tmpdir, "commit", "-q", "-m", msg)

            findings = _run_commit_message_format(
                tmpdir, base, ["src/foo/lib.cc"]
            )
            cats = [
                (f["category"], f.get("message", ""))
                for f in findings
                if f["category"] == "commit_body_unmentioned_source_fix"
            ]
            self.assertEqual(len(cats), 0, cats)


if __name__ == "__main__":
    unittest.main()
