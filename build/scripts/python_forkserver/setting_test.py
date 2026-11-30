# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build.scripts.python_forkserver.setting."""

import pathlib
import tempfile
import unittest

from build.scripts.python_forkserver import setting as forkserver_setting


class LoadTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.source_dir = pathlib.Path(self._tmp.name)

    def test_off_without_a_config_file(self) -> None:
        self.assertFalse(forkserver_setting.load(self.source_dir))

    def test_same_rule_as_python_forkserver_gni(self) -> None:
        config_dir = self.source_dir / ".fx" / "config"
        config_dir.mkdir(parents=True)
        for content, expected in (
            ("FX_BUILD_INTERNAL_PYTHON_FORKSERVER=1\n", True),
            ("# comment\n FX_BUILD_INTERNAL_PYTHON_FORKSERVER=1 \r\n", True),
            ("FX_BUILD_INTERNAL_PYTHON_FORKSERVER=0\n", False),
            ("FX_BUILD_INTERNAL_PYTHON_FORKSERVER=10\n", False),
            ("FX_BUILD_INTERNAL_PYTHON_FORKSERVER=true\n", False),
            ("export FX_BUILD_INTERNAL_PYTHON_FORKSERVER=1\n", False),
            ("", False),
        ):
            with self.subTest(content=content):
                (config_dir / "python_forkserver").write_text(content)
                self.assertEqual(
                    forkserver_setting.load(self.source_dir), expected
                )


class SaveTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.source_dir = pathlib.Path(self._tmp.name)
        self.config = self.source_dir / ".fx" / "config" / "python_forkserver"

    def test_enable_then_disable(self) -> None:
        forkserver_setting.save(self.source_dir, enabled=True)
        self.assertTrue(forkserver_setting.load(self.source_dir))
        forkserver_setting.save(self.source_dir, enabled=False)
        self.assertFalse(forkserver_setting.load(self.source_dir))
        # Emptied rather than deleted, so that GN notices the change.
        self.assertEqual(self.config.read_text(), "")


if __name__ == "__main__":
    unittest.main()
