# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for merge_bootfs_files_packages.py."""

import contextlib
import io
import json
import stat
import tempfile
import typing as T
import unittest
from pathlib import Path

from merge_bootfs_files_packages import MergeError, main, merge_bootfs_blobs

# A fake `package-tool` that records its arguments and creation manifest.
_FAKE_PACKAGE_TOOL = """#!/bin/sh
out="$(dirname "$0")"
printf '%s\\n' "$@" > "$out/args.txt"
cp "$3" "$out/creation_manifest.txt"
exit {exit_code}
"""


class MergeBootfsBlobsTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.tmp_dir = Path(self._tmp.name)

    def _write_manifest(
        self,
        name: str,
        blobs: list[dict[str, str]],
        **extra: T.Any,
    ) -> Path:
        path = self.tmp_dir / name / "package_manifest.json"
        path.parent.mkdir(parents=True)
        path.write_text(
            json.dumps(
                {
                    "version": "1",
                    "package": {"name": name, "version": "0"},
                    "blobs": blobs,
                    **extra,
                }
            )
        )
        return path

    def test_merges_and_skips_meta(self) -> None:
        gn = self._write_manifest(
            "gn",
            [
                {"path": "meta/", "merkle": "m1", "source_path": "gn/meta.far"},
                {"path": "bin/runtests", "merkle": "a", "source_path": "gn/a"},
            ],
        )
        bazel = self._write_manifest(
            "bazel",
            [
                {"path": "meta/", "merkle": "m2", "source_path": "bz/meta.far"},
                {"path": "test/foo", "merkle": "b", "source_path": "bz/b"},
            ],
        )
        self.assertEqual(
            merge_bootfs_blobs([gn, bazel]),
            {"bin/runtests": "gn/a", "test/foo": "bz/b"},
        )

    def test_deduplicates_identical_blobs(self) -> None:
        gn = self._write_manifest(
            "gn",
            [{"path": "lib/libfdio.so", "merkle": "x", "source_path": "gn/f"}],
        )
        bazel = self._write_manifest(
            "bazel",
            [{"path": "lib/libfdio.so", "merkle": "x", "source_path": "bz/f"}],
        )
        self.assertEqual(
            merge_bootfs_blobs([gn, bazel]), {"lib/libfdio.so": "gn/f"}
        )

    def test_conflicting_blobs_fail(self) -> None:
        gn = self._write_manifest(
            "gn",
            [{"path": "lib/libfdio.so", "merkle": "x", "source_path": "gn/f"}],
        )
        bazel = self._write_manifest(
            "bazel",
            [{"path": "lib/libfdio.so", "merkle": "y", "source_path": "bz/f"}],
        )
        with self.assertRaisesRegex(MergeError, "lib/libfdio.so"):
            merge_bootfs_blobs([gn, bazel])

    def test_file_relative_sources(self) -> None:
        manifest = self._write_manifest(
            "rel",
            [{"path": "test/foo", "merkle": "a", "source_path": "blobs/a"}],
            blob_sources_relative="file",
        )
        self.assertEqual(
            merge_bootfs_blobs([manifest]),
            {"test/foo": str(self.tmp_dir / "rel" / "blobs" / "a")},
        )

    def test_skips_bare_meta_blob(self) -> None:
        manifest = self._write_manifest(
            "pkg",
            [
                {"path": "meta/", "merkle": "m", "source_path": "meta.far"},
                {"path": "test/foo", "merkle": "a", "source_path": "a"},
            ],
        )
        self.assertEqual(merge_bootfs_blobs([manifest]), {"test/foo": "a"})

    def test_bootfs_prefix_conflicts_are_detected(self) -> None:
        gn = self._write_manifest(
            "gn",
            [{"path": "data/foo", "merkle": "x", "source_path": "gn/f"}],
        )
        bazel = self._write_manifest(
            "bazel",
            [{"path": "bootfs/data/foo", "merkle": "y", "source_path": "bz/f"}],
        )
        with self.assertRaisesRegex(MergeError, "BootFS path 'data/foo'"):
            merge_bootfs_blobs([gn, bazel])

    def test_bootfs_prefix_duplicates_are_deduplicated(self) -> None:
        gn = self._write_manifest(
            "gn",
            [{"path": "data/foo", "merkle": "x", "source_path": "gn/f"}],
        )
        bazel = self._write_manifest(
            "bazel",
            [{"path": "bootfs/data/foo", "merkle": "x", "source_path": "bz/f"}],
        )
        self.assertEqual(merge_bootfs_blobs([gn, bazel]), {"data/foo": "gn/f"})

    def _write_package_tool(self, exit_code: int = 0) -> Path:
        tool_dir = self.tmp_dir / "tool"
        tool_dir.mkdir()
        tool = tool_dir / "package-tool"
        tool.write_text(_FAKE_PACKAGE_TOOL.format(exit_code=exit_code))
        tool.chmod(tool.stat().st_mode | stat.S_IXUSR)
        return tool

    def test_main_builds_merged_package(self) -> None:
        tool = self._write_package_tool()
        gn = self._write_manifest(
            "gn",
            [{"path": "bin/runtests", "merkle": "a", "source_path": "gn/a"}],
        )
        bazel = self._write_manifest(
            "bazel",
            [{"path": "test/foo", "merkle": "b", "source_path": "bz/b"}],
        )
        ret = main(
            [
                "--package-manifest",
                str(gn),
                "--package-manifest",
                str(bazel),
                "--package-name",
                "merged",
                "--package-tool",
                str(tool),
                "--api-level",
                "HEAD",
                "--output-dir",
                "out_dir",
            ]
        )
        self.assertEqual(ret, 0)
        args = (tool.parent / "args.txt").read_text().splitlines()
        self.assertSequenceEqual(args[:2], ("package", "build"))
        self.assertTrue(args[2].endswith("creation_manifest"))
        self.assertSequenceEqual(
            args[3:],
            (
                "-o",
                "out_dir",
                "--published-name",
                "merged",
                "--api-level",
                "HEAD",
            ),
        )
        entries = (
            (tool.parent / "creation_manifest.txt").read_text().splitlines()
        )
        self.assertTrue(entries[0].startswith("meta/package="))
        self.assertSequenceEqual(
            entries[1:], ("bin/runtests=gn/a", "test/foo=bz/b")
        )

    def test_main_returns_package_tool_failure(self) -> None:
        tool = self._write_package_tool(exit_code=3)
        manifest = self._write_manifest(
            "pkg",
            [{"path": "test/foo", "merkle": "a", "source_path": "a"}],
        )
        ret = main(
            [
                "--package-manifest",
                str(manifest),
                "--package-name",
                "merged",
                "--package-tool",
                str(tool),
                "--api-level",
                "HEAD",
                "--output-dir",
                "out_dir",
            ]
        )
        self.assertEqual(ret, 3)

    def test_main_fails_on_conflict(self) -> None:
        tool = self._write_package_tool()
        gn = self._write_manifest(
            "gn",
            [{"path": "lib/libfdio.so", "merkle": "x", "source_path": "gn/f"}],
        )
        bazel = self._write_manifest(
            "bazel",
            [{"path": "lib/libfdio.so", "merkle": "y", "source_path": "bz/f"}],
        )
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            ret = main(
                [
                    "--package-manifest",
                    str(gn),
                    "--package-manifest",
                    str(bazel),
                    "--package-name",
                    "merged",
                    "--package-tool",
                    str(tool),
                    "--api-level",
                    "HEAD",
                    "--output-dir",
                    "out_dir",
                ]
            )
        self.assertEqual(ret, 1)
        self.assertIn("lib/libfdio.so", stderr.getvalue())
        # package-tool isn't run.
        self.assertFalse((tool.parent / "args.txt").exists())

    def test_subpackages_fail(self) -> None:
        manifest = self._write_manifest(
            "sub",
            [],
            subpackages=[{"name": "child", "merkle": "c"}],
        )
        with self.assertRaisesRegex(MergeError, "subpackages"):
            merge_bootfs_blobs([manifest])

    def test_delivery_blobs_fail(self) -> None:
        manifest = self._write_manifest(
            "delivery",
            [{"path": "test/foo", "merkle": "a", "source_path": "a"}],
            delivery_blob_type=1,
        )
        with self.assertRaisesRegex(MergeError, "Delivery blob"):
            merge_bootfs_blobs([manifest])


if __name__ == "__main__":
    unittest.main()
