#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for transitive header dep reachability in cc_header_deps_and_annotations.sh."""

import json
import os
import subprocess
import tempfile
import unittest
from typing import cast

SCRIPT = os.path.join(
    os.path.dirname(os.path.abspath(__file__)),
    "cc_header_deps_and_annotations.sh",
)

HEADER = """\
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""


def _git(repo: str, *args: str) -> str:
    return subprocess.check_output(
        ["git", "-C", repo, *args], text=True
    ).strip()


def _write_file(repo: str, rel_path: str, content: str) -> None:
    full_path = os.path.join(repo, rel_path)
    os.makedirs(os.path.dirname(full_path), exist_ok=True)
    with open(full_path, "w", encoding="utf-8") as f:
        f.write(content)


def _init_repo(repo: str, files: dict[str, str]) -> str:
    _git(repo, "init", "-q")
    _git(repo, "config", "user.email", "test@example.com")
    _git(repo, "config", "user.name", "Test User")
    for rel_path, content in files.items():
        _write_file(repo, rel_path, content)
    _git(repo, "add", ".")
    _git(repo, "commit", "-q", "-m", "base")
    return _git(repo, "rev-parse", "HEAD")


def _run_check(
    repo: str, base_sha: str, target_dir: str
) -> list[dict[str, object]]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")}
    env.update(
        {
            "PLANTER_WORKDIR": repo,
            "PLANTER_TARGET_DIR": target_dir,
            "PLANTER_TARGET_DIRS": target_dir,
            "PLANTER_CHANGE_BASE": base_sha,
            "PLANTER_RESOLVED_CHANGE_BASE": base_sha,
        }
    )
    out = subprocess.run(
        ["bash", SCRIPT], env=env, capture_output=True, text=True, check=True
    )
    return cast(list[dict[str, object]], json.loads(out.stdout))


class CcHeaderDepsAndAnnotationsTest(unittest.TestCase):
    def test_four_hop_transitive_dep_satisfies_header_check(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/up/foo.h": "#pragma once\n",
                    "src/up/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + 'cc_library(\n    name = "strings",\n    hdrs = ["foo.h"],\n)\n',
                    "src/mid/a.h": '#include "src/up/foo.h"\n',
                    "src/mid/b.h": '#include "src/mid/a.h"\n',
                    "src/mid/c.h": '#include "src/mid/b.h"\n',
                    "src/mid/d.h": '#include "src/mid/c.h"\n',
                    "src/mid/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + 'cc_library(\n    name = "h1",\n    hdrs = ["a.h"],\n    deps = ["//src/up:strings"],\n)\n'
                    + 'cc_library(\n    name = "h2",\n    hdrs = ["b.h"],\n    deps = [":h1"],\n)\n'
                    + 'cc_library(\n    name = "h3",\n    hdrs = ["c.h"],\n    deps = [":h2"],\n)\n'
                    + 'cc_library(\n    name = "h4",\n    hdrs = ["d.h"],\n    deps = [":h3"],\n)\n',
                    "src/leaf/main.cc": '#include "src/up/foo.h"\n',
                },
            )
            _write_file(
                tmpdir,
                "src/leaf/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + 'cc_library(\n    name = "leaf",\n    srcs = ["main.cc"],\n    deps = ["//src/mid:h4"],\n)\n',
            )
            findings = _run_check(tmpdir, base, "src/leaf")
            cats = [f["category"] for f in findings]
            self.assertNotIn("missing_cc_header_dep", cats, findings)

    def test_missing_transitive_dep_still_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/up/foo.h": "#pragma once\n",
                    "src/up/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + 'cc_library(\n    name = "strings",\n    hdrs = ["foo.h"],\n)\n',
                    "src/leaf/main.cc": '#include "src/up/foo.h"\n',
                },
            )
            _write_file(
                tmpdir,
                "src/leaf/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + 'cc_library(\n    name = "leaf",\n    srcs = ["main.cc"],\n    deps = [],\n)\n',
            )
            findings = _run_check(tmpdir, base, "src/leaf")
            cats = [f["category"] for f in findings]
            self.assertIn("missing_cc_header_dep", cats, findings)

    def test_double_slash_include_path_normalized_for_dep_lookup(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    "src/up/pkg/foo.h": "#pragma once\n",
                    "src/up/pkg/BUILD.bazel": HEADER
                    + 'package(default_applicable_licenses = ["//:license"])\n'
                    + 'cc_library(\n    name = "common",\n    hdrs = ["foo.h"],\n)\n',
                    "src/leaf/main.cc": '#include "src/up//pkg/foo.h"\n',
                    "src/leaf/other.cc": '#include "src/up/pkg/./foo.h"\n',
                },
            )
            _write_file(
                tmpdir,
                "src/leaf/BUILD.bazel",
                HEADER
                + 'package(default_applicable_licenses = ["//:license"])\n'
                + 'cc_library(\n    name = "leaf",\n    srcs = ["main.cc", "other.cc"],\n    deps = ["//src/up/pkg:common"],\n)\n',
            )
            findings = _run_check(tmpdir, base, "src/leaf")
            cats = [f["category"] for f in findings]
            self.assertNotIn("missing_cc_header_dep", cats, findings)
            self.assertNotIn("undeclared_upstream_cc_header", cats, findings)


if __name__ == "__main__":
    unittest.main()
