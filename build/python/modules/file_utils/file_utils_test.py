#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for file_utils."""

import os
import pathlib
import stat
import tempfile
import unittest

from build.python.modules import file_utils

_OLD_MTIME_NS = 1_600_000_000_000_000_000


class WriteFileIfChangedTest(unittest.TestCase):
    def setUp(self) -> None:
        temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(temp_dir.cleanup)
        self.root = pathlib.Path(temp_dir.name)

    def test_creates_new_file_and_missing_parent_dirs(self) -> None:
        target = self.root / "nested" / "dir" / "out.txt"

        wrote = file_utils.write_file_if_changed(target, "hello\n")

        self.assertTrue(wrote)
        self.assertEqual(target.read_text(encoding="utf-8"), "hello\n")

    def test_accepts_str_path(self) -> None:
        target = self.root / "from_str.txt"

        wrote = file_utils.write_file_if_changed(str(target), "hello\n")

        self.assertTrue(wrote)
        self.assertEqual(target.read_text(encoding="utf-8"), "hello\n")

    def test_preserves_mtime_when_content_unchanged(self) -> None:
        target = self.root / "unchanged.txt"
        self.assertTrue(file_utils.write_file_if_changed(target, "same\n"))
        os.utime(target, ns=(_OLD_MTIME_NS, _OLD_MTIME_NS))

        wrote = file_utils.write_file_if_changed(target, "same\n")

        self.assertFalse(wrote)
        self.assertEqual(target.stat().st_mtime_ns, _OLD_MTIME_NS)
        self.assertEqual(target.read_text(encoding="utf-8"), "same\n")

    def test_updates_file_when_content_changes(self) -> None:
        target = self.root / "changed.txt"
        self.assertTrue(file_utils.write_file_if_changed(target, "old\n"))
        os.utime(target, ns=(_OLD_MTIME_NS, _OLD_MTIME_NS))

        wrote = file_utils.write_file_if_changed(target, "new\n")

        self.assertTrue(wrote)
        self.assertGreater(target.stat().st_mtime_ns, _OLD_MTIME_NS)
        self.assertEqual(target.read_text(encoding="utf-8"), "new\n")

    def test_bytes_input(self) -> None:
        target = self.root / "binary.bin"
        payload = b"\x00\x01\xff\xfe"

        self.assertTrue(file_utils.write_file_if_changed(target, payload))
        self.assertEqual(target.read_bytes(), payload)

        os.utime(target, ns=(_OLD_MTIME_NS, _OLD_MTIME_NS))
        self.assertFalse(file_utils.write_file_if_changed(target, payload))
        self.assertEqual(target.stat().st_mtime_ns, _OLD_MTIME_NS)

        updated = b"\xde\xad\xbe\xef"
        self.assertTrue(file_utils.write_file_if_changed(target, updated))
        self.assertEqual(target.read_bytes(), updated)
        self.assertGreater(target.stat().st_mtime_ns, _OLD_MTIME_NS)

    def test_overwrites_non_utf8_stale_file(self) -> None:
        target = self.root / "corrupt.txt"
        target.write_bytes(b"\xff\xfeinvalid-utf8")

        wrote = file_utils.write_file_if_changed(target, "clean\n")

        self.assertTrue(wrote)
        self.assertEqual(target.read_text(encoding="utf-8"), "clean\n")

    def test_overwrites_readonly_file(self) -> None:
        target = self.root / "readonly.txt"
        target.write_text("stale\n", encoding="utf-8")
        target.chmod(0o444)

        fresh = self.root / "fresh.txt"
        fresh.write_bytes(b"")

        wrote = file_utils.write_file_if_changed(target, "updated\n")

        self.assertTrue(wrote)
        self.assertEqual(target.read_text(encoding="utf-8"), "updated\n")
        self.assertEqual(
            stat.S_IMODE(target.stat().st_mode),
            stat.S_IMODE(fresh.stat().st_mode),
        )

    def test_replaces_symlinks_without_modifying_targets(self) -> None:
        same_target = self.root / "same_target.txt"
        same_target.write_text("same\n", encoding="utf-8")
        diff_target = self.root / "diff_target.txt"
        diff_target.write_text("original\n", encoding="utf-8")

        same_link = self.root / "same_link.txt"
        diff_link = self.root / "diff_link.txt"
        dangling_link = self.root / "dangling_link.txt"
        same_link.symlink_to(same_target)
        diff_link.symlink_to(diff_target)
        dangling_link.symlink_to(self.root / "does_not_exist.txt")

        self.assertTrue(file_utils.write_file_if_changed(same_link, "same\n"))
        self.assertTrue(file_utils.write_file_if_changed(diff_link, "new\n"))
        self.assertTrue(
            file_utils.write_file_if_changed(dangling_link, "materialized\n")
        )

        self.assertFalse(same_link.is_symlink())
        self.assertFalse(diff_link.is_symlink())
        self.assertFalse(dangling_link.is_symlink())
        self.assertEqual(same_link.read_text(encoding="utf-8"), "same\n")
        self.assertEqual(diff_link.read_text(encoding="utf-8"), "new\n")
        self.assertEqual(
            dangling_link.read_text(encoding="utf-8"), "materialized\n"
        )
        self.assertEqual(same_target.read_text(encoding="utf-8"), "same\n")
        self.assertEqual(diff_target.read_text(encoding="utf-8"), "original\n")


if __name__ == "__main__":
    unittest.main()
