# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import readme_scope


class ReadmeScopeTest(unittest.TestCase):
    def test_is_package_readme_label_update(self):
        checks_dir = os.path.dirname(os.path.abspath(__file__))
        scope_sh = os.path.join(checks_dir, "build_only_scope.sh")

        with tempfile.TemporaryDirectory() as tmpdir:

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", tmpdir, *args],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

            def write(rel: str, content: str) -> None:
                path = os.path.join(tmpdir, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(textwrap.dedent(content).lstrip("\n"))

            git("init", "-q")
            git("config", "user.email", "test-user")
            git("config", "user.name", "Test")
            write("README.md", "Root readme: //src/a/b:tests\n")
            write("src/a/BUILD.gn", 'group("tests") {}\n')
            write(
                "src/a/b/BUILD.gn",
                'group("tests") { deps = [ "c/tests:pkg" ] }\n',
            )
            write("src/a/b/README.md", "Parent: //src/a/b:tests\n")
            write("src/a/b/c/README.md", "Append `--with //src/a/b:tests`.\n")
            write("src/a/b/c/tests/BUILD.gn", 'group("pkg") {}\n')
            write("src/other/README.md", "Unrelated: //src/other:foo\n")
            git("add", ".")
            git("commit", "-q", "-m", "base")

            # Remove ancestor forwarding group and migrate leaf test package.
            git("rm", "-q", "src/a/b/BUILD.gn", "src/a/b/c/tests/BUILD.gn")
            write(
                "src/a/b/c/tests/BUILD.bazel",
                'package(default_visibility = ["//visibility:public"])\n',
            )
            write("src/a/b/c/README.md", "Append `--with //src/a:tests`.\n")
            write("src/a/b/README.md", "Parent: //src/a:tests\n")

            changed = {
                "src/a/b/BUILD.gn",
                "src/a/b/c/tests/BUILD.gn",
                "src/a/b/c/tests/BUILD.bazel",
                "src/a/b/c/README.md",
                "src/a/b/README.md",
            }
            target_dirs = ["src/a/b/c/tests"]

            self.assertTrue(
                readme_scope.is_package_readme_label_update(
                    tmpdir, "HEAD", "src/a/b/c/README.md", changed, target_dirs
                )
            )
            self.assertTrue(
                readme_scope.is_package_readme_label_update(
                    tmpdir, "HEAD", "src/a/b/README.md", changed, target_dirs
                )
            )

            # build_only_scope.sh passes cleanly with these label-only README edits.
            res = subprocess.run(
                ["bash", scope_sh],
                cwd=tmpdir,
                env={
                    **os.environ,
                    "PLANTER_WORKDIR": tmpdir,
                    "PLANTER_TARGET_DIR": "src/a/b/c/tests",
                },
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(json.loads(res.stdout), [])

            # Prose-only edit without a GN/Bazel label is rejected.
            write(
                "src/a/b/c/README.md",
                "Append `--with //src/a:tests`.\nExtra prose.\n",
            )
            self.assertFalse(
                readme_scope.is_package_readme_label_update(
                    tmpdir, "HEAD", "src/a/b/c/README.md", changed, target_dirs
                )
            )

            # https:// URLs must not satisfy the label check.
            write("src/a/b/c/README.md", "See https://example.com/src/a/b/c\n")
            self.assertFalse(
                readme_scope.is_package_readme_label_update(
                    tmpdir, "HEAD", "src/a/b/c/README.md", changed, target_dirs
                )
            )

            # Unrelated label outside scope is rejected.
            write(
                "src/a/b/c/README.md",
                "Append `--with //src/unrelated:tests`.\n",
            )
            self.assertFalse(
                readme_scope.is_package_readme_label_update(
                    tmpdir, "HEAD", "src/a/b/c/README.md", changed, target_dirs
                )
            )

            # Repo root README.md is never allowed.
            write("README.md", "Root readme: //src/a:tests\n")
            self.assertFalse(
                readme_scope.is_package_readme_label_update(
                    tmpdir,
                    "HEAD",
                    "README.md",
                    changed | {"README.md"},
                    target_dirs,
                )
            )


if __name__ == "__main__":
    unittest.main()
