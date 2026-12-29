# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Tests for rebase_package_manifest.py."""

import json
import os
import tempfile
import unittest
from unittest import mock

from packages import rebase_package_manifest


def _write_manifest(
    directory: str,
    name: str,
    package_name: str | None = "example-pkg",
    blob_sources_relative: str = "working_dir",
) -> str:
    manifest: dict[str, object] = {
        "version": "1",
        "blob_sources_relative": blob_sources_relative,
        "blobs": [
            {
                "source_path": os.path.join(directory, "blob.bin"),
                "path": "bin/example",
                "merkle": "0" * 64,
                "size": 4,
            }
        ],
    }
    if package_name is not None:
        manifest["package"] = {"name": package_name, "version": "0"}
    path = os.path.join(directory, name)
    with open(path, "w") as f:
        json.dump(manifest, f)
    return path


class RebasePackageManifestTest(unittest.TestCase):
    def test_expected_package_name_matches(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            src = _write_manifest(tmpdir, "in.json", package_name="example-pkg")
            dst_dir = os.path.join(tmpdir, "out")
            os.mkdir(dst_dir)
            dst = os.path.join(dst_dir, "out.json")

            rebase_package_manifest.rebase_package_manifest(
                src, dst, expected_package_name="example-pkg"
            )

            with open(dst) as f:
                result = json.load(f)
            self.assertEqual(result["package"]["name"], "example-pkg")
            self.assertEqual(result["blob_sources_relative"], "file")
            self.assertEqual(result["blobs"][0]["source_path"], "../blob.bin")

    def test_expected_package_name_mismatch_raises(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            src = _write_manifest(tmpdir, "in.json", package_name="actual-pkg")
            dst = os.path.join(tmpdir, "out.json")

            with self.assertRaisesRegex(
                ValueError,
                r"has package name 'actual-pkg', expected 'wrong-pkg'",
            ):
                rebase_package_manifest.rebase_package_manifest(
                    src, dst, expected_package_name="wrong-pkg"
                )
            self.assertFalse(os.path.exists(dst))

    def test_expected_package_name_missing_package_raises(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            src = _write_manifest(tmpdir, "in.json", package_name=None)
            dst = os.path.join(tmpdir, "out.json")

            with self.assertRaisesRegex(
                ValueError,
                r"has package name None, expected 'expected-pkg'",
            ):
                rebase_package_manifest.rebase_package_manifest(
                    src, dst, expected_package_name="expected-pkg"
                )
            self.assertFalse(os.path.exists(dst))

    def test_expected_package_name_omitted_allows_any_name(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            src = _write_manifest(tmpdir, "in.json", package_name="any-pkg")
            dst = os.path.join(tmpdir, "out.json")

            rebase_package_manifest.rebase_package_manifest(src, dst)

            with open(dst) as f:
                result = json.load(f)
            self.assertEqual(result["package"]["name"], "any-pkg")

    def test_main_exits_nonzero_on_mismatch(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            src = _write_manifest(tmpdir, "in.json", package_name="actual-pkg")
            dst = os.path.join(tmpdir, "out.json")
            argv = [
                "rebase_package_manifest.py",
                "--package-manifest",
                src,
                "--updated-package-manifest",
                dst,
                "--expected-package-name",
                "wrong-pkg",
            ]
            with mock.patch("sys.argv", argv):
                with self.assertRaises(SystemExit) as cm:
                    rebase_package_manifest.main()
            self.assertEqual(cm.exception.code, 1)
            self.assertFalse(os.path.exists(dst))


if __name__ == "__main__":
    unittest.main()
