#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for write_subtool_metadata.py."""

import json
import tempfile
import unittest
from pathlib import Path

from src.developer.ffx.build import write_subtool_metadata


class WriteSubtoolMetadataTest(unittest.TestCase):
    def test_writes_metadata_with_build_version(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            version_file = tmp / "version.txt"
            version_file.write_text(
                "  2026-05-01T12:00:00+00:00\n", encoding="utf-8"
            )
            output = tmp / "nested" / "ffx-example.json"

            rc = write_subtool_metadata.main(
                [
                    "--name",
                    "example",
                    "--description",
                    "An example subtool",
                    "--version-file",
                    str(version_file),
                    "--output",
                    str(output),
                ]
            )
            self.assertEqual(rc, 0)
            content = output.read_text(encoding="utf-8")
            self.assertTrue(content.endswith("\n"))
            self.assertEqual(
                json.loads(content),
                {
                    "name": "example",
                    "description": "An example subtool",
                    "requires_fho": 0,
                    "fho_details": {"version": 0},
                    "build_version": "2026-05-01T12:00:00+00:00",
                },
            )

    def test_omits_build_version_when_empty(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            version_file = tmp / "version.txt"
            version_file.write_text("   \n", encoding="utf-8")
            output = tmp / "ffx-example.json"

            rc = write_subtool_metadata.main(
                [
                    "--name",
                    "example",
                    "--description",
                    "An example subtool",
                    "--version-file",
                    str(version_file),
                    "--output",
                    str(output),
                ]
            )
            self.assertEqual(rc, 0)
            parsed = json.loads(output.read_text(encoding="utf-8"))
            self.assertNotIn("build_version", parsed)
            self.assertEqual(
                parsed,
                {
                    "name": "example",
                    "description": "An example subtool",
                    "requires_fho": 0,
                    "fho_details": {"version": 0},
                },
            )


if __name__ == "__main__":
    unittest.main()
