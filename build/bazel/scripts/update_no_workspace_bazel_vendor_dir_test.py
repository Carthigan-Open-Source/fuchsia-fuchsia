#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import pathlib
import subprocess
import tempfile
import unittest
from unittest import mock

from build.bazel.scripts import update_no_workspace_bazel_vendor_dir


def _write_fake_bazel(script_path: pathlib.Path):
    script_path.write_text(
        """#!/bin/sh
set -eu
if [ "${1:-}" = "mod" ] && [ "${2:-}" = "dump_repo_mapping" ]; then
  printf '{"foo":"+third_party+foo","bazel_tools":"bazel_tools"}\\n'
  exit 0
fi
vendor_dir=""
repos=""
for arg in "$@"; do
  case "$arg" in
    --vendor_dir=*) vendor_dir="${arg#--vendor_dir=}" ;;
    --repo=*) repos="$repos ${arg#--repo=}" ;;
  esac
done
mkdir -p "$vendor_dir/_registries/bcr.bazel.build"
for repo in $repos; do
  canonical="${repo#@@}"
  mkdir -p "$vendor_dir/$canonical"
  printf '' > "$vendor_dir/$canonical/REPO.bazel"
  printf 'int x = 1;\\n' > "$vendor_dir/$canonical/foo.c"
  printf 'hash\\n' > "$vendor_dir/@$canonical.marker"
done
printf '# generated\\n' > "$vendor_dir/VENDOR.bazel"
ln -s /nonexistent/external "$vendor_dir/bazel-external"
"""
    )
    script_path.chmod(0o755)


class UpdateNoWorkspaceBazelVendorDirTest(unittest.TestCase):
    @mock.patch.object(
        update_no_workspace_bazel_vendor_dir,
        "_clean_gitignored_files",
        autospec=True,
    )
    def test_auto_discovers_repos_strips_metadata_and_preserves_files(
        self, mock_clean_gitignored_files: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            fake_bazel = root / "fake_bazel.sh"
            _write_fake_bazel(fake_bazel)

            workspace = root / "manifests/third_party"
            workspace.mkdir(parents=True)
            vendor_dir = root / "third_party/bazel_vendor/no_workspace"
            vendor_dir.mkdir(parents=True)
            (vendor_dir / "OWNERS").write_text("owner@example.com\n")
            (vendor_dir / "README.md").write_text("# readme\n")
            (vendor_dir / "stale_repo").mkdir()
            (vendor_dir / "stale_repo/old.c").write_text("stale\n")

            return_code = update_no_workspace_bazel_vendor_dir.main(
                (
                    f"--bazel={fake_bazel}",
                    f"--repo-root={root}",
                )
            )

            self.assertEqual(return_code, 0)
            self.assertTrue((vendor_dir / "+third_party+foo/foo.c").is_file())
            self.assertTrue(
                (vendor_dir / "+third_party+foo/REPO.bazel").is_file()
            )
            self.assertEqual(
                (vendor_dir / "OWNERS").read_text(), "owner@example.com\n"
            )
            self.assertEqual(
                (vendor_dir / "README.md").read_text(), "# readme\n"
            )
            self.assertFalse((vendor_dir / "VENDOR.bazel").exists())
            self.assertFalse((vendor_dir / "bazel-external").is_symlink())
            self.assertFalse((vendor_dir / "_registries").exists())
            self.assertFalse((vendor_dir / "@+third_party+foo.marker").exists())
            self.assertFalse((vendor_dir / "stale_repo").exists())
            mock_clean_gitignored_files.assert_called_once_with(vendor_dir)

    @mock.patch.object(
        update_no_workspace_bazel_vendor_dir,
        "_clean_gitignored_files",
        autospec=True,
    )
    def test_single_repo_update_preserves_other_repos_and_replaces_target(
        self, mock_clean_gitignored_files: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            fake_bazel = root / "fake_bazel.sh"
            _write_fake_bazel(fake_bazel)

            workspace = root / "manifests/third_party"
            workspace.mkdir(parents=True)
            vendor_dir = root / "third_party/bazel_vendor/no_workspace"
            vendor_dir.mkdir(parents=True)
            (vendor_dir / "OWNERS").write_text("owner@example.com\n")
            (vendor_dir / "README.md").write_text("# readme\n")

            existing_foo = vendor_dir / "+third_party+foo"
            existing_foo.mkdir()
            (existing_foo / "foo.c").write_text("int x = 0;\n")
            (existing_foo / "stale.c").write_text("stale\n")

            other_repo = vendor_dir / "+third_party+bar"
            other_repo.mkdir()
            (other_repo / "bar.c").write_text("int bar = 2;\n")

            return_code = update_no_workspace_bazel_vendor_dir.main(
                (
                    f"--bazel={fake_bazel}",
                    f"--repo-root={root}",
                    "--repo=@@+third_party+foo",
                )
            )

            self.assertEqual(return_code, 0)
            self.assertEqual(
                (vendor_dir / "+third_party+foo/foo.c").read_text(),
                "int x = 1;\n",
            )
            self.assertTrue(
                (vendor_dir / "+third_party+foo/REPO.bazel").is_file()
            )
            self.assertFalse((vendor_dir / "+third_party+foo/stale.c").exists())
            self.assertEqual(
                (vendor_dir / "+third_party+bar/bar.c").read_text(),
                "int bar = 2;\n",
            )
            self.assertEqual(
                (vendor_dir / "OWNERS").read_text(), "owner@example.com\n"
            )
            self.assertEqual(
                (vendor_dir / "README.md").read_text(), "# readme\n"
            )
            self.assertFalse((vendor_dir / "VENDOR.bazel").exists())
            self.assertFalse((vendor_dir / "bazel-external").is_symlink())
            self.assertFalse((vendor_dir / "_registries").exists())
            self.assertFalse((vendor_dir / "@+third_party+foo.marker").exists())
            mock_clean_gitignored_files.assert_called_once_with(
                vendor_dir, [vendor_dir / "+third_party+foo"]
            )

    @mock.patch.object(
        update_no_workspace_bazel_vendor_dir,
        "_clean_gitignored_files",
        autospec=True,
    )
    def test_single_repo_update_creates_missing_vendor_dir(
        self, mock_clean_gitignored_files: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            fake_bazel = root / "fake_bazel.sh"
            _write_fake_bazel(fake_bazel)

            workspace = root / "manifests/third_party"
            workspace.mkdir(parents=True)
            vendor_dir = root / "third_party/bazel_vendor/no_workspace"

            return_code = update_no_workspace_bazel_vendor_dir.main(
                (
                    f"--bazel={fake_bazel}",
                    f"--repo-root={root}",
                    "--repo=@@+third_party+foo",
                )
            )

            self.assertEqual(return_code, 0)
            self.assertTrue((vendor_dir / "+third_party+foo/foo.c").is_file())
            mock_clean_gitignored_files.assert_called_once_with(
                vendor_dir, [vendor_dir / "+third_party+foo"]
            )

    @mock.patch.object(
        update_no_workspace_bazel_vendor_dir,
        "subprocess",
        autospec=True,
        spec_set=True,
    )
    def test_clean_gitignored_files_skips_when_ignored(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmp:
            vendor_dir = pathlib.Path(tmp)
            mock_subprocess.DEVNULL = subprocess.DEVNULL
            mock_subprocess.run.return_value = subprocess.CompletedProcess(
                args=("git", "check-ignore"), returncode=0
            )

            update_no_workspace_bazel_vendor_dir._clean_gitignored_files(
                vendor_dir
            )

            self.assertEqual(mock_subprocess.run.call_count, 1)

    @mock.patch.object(
        update_no_workspace_bazel_vendor_dir,
        "subprocess",
        autospec=True,
        spec_set=True,
    )
    def test_clean_gitignored_files_cleans_when_not_ignored(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmp:
            vendor_dir = pathlib.Path(tmp)
            mock_subprocess.DEVNULL = subprocess.DEVNULL
            mock_subprocess.run.side_effect = (
                subprocess.CompletedProcess(
                    args=("git", "check-ignore"), returncode=1
                ),
                subprocess.CompletedProcess(
                    args=("git", "clean"), returncode=0
                ),
            )

            update_no_workspace_bazel_vendor_dir._clean_gitignored_files(
                vendor_dir
            )

            self.assertEqual(mock_subprocess.run.call_count, 2)

    @mock.patch.object(
        update_no_workspace_bazel_vendor_dir,
        "subprocess",
        autospec=True,
        spec_set=True,
    )
    def test_clean_gitignored_files_scopes_to_explicit_paths(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmp:
            vendor_dir = pathlib.Path(tmp)
            target_repo = vendor_dir / "+third_party+foo"
            target_repo.mkdir()
            mock_subprocess.DEVNULL = subprocess.DEVNULL
            mock_subprocess.run.side_effect = (
                subprocess.CompletedProcess(
                    args=("git", "check-ignore"), returncode=1
                ),
                subprocess.CompletedProcess(
                    args=("git", "clean"), returncode=0
                ),
            )

            update_no_workspace_bazel_vendor_dir._clean_gitignored_files(
                vendor_dir, (target_repo,)
            )

            self.assertEqual(mock_subprocess.run.call_count, 2)
            clean_call = mock_subprocess.run.call_args_list[1]
            self.assertEqual(
                clean_call.args[0],
                ("git", "clean", "-fdX", str(target_repo.resolve())),
            )


if __name__ == "__main__":
    unittest.main()
