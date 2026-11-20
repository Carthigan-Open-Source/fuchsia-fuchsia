#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for build.rbe.reclient."""

import tempfile
import unittest
from pathlib import Path

from build.rbe import reclient


class ReclientFlagsTests(unittest.TestCase):
    def test_cfg_path_to_flags(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cfg = Path(td) / "test.cfg"
            cfg.write_text("# comment\nfoo=bar\nbaz=qux\n")
            self.assertEqual(
                reclient.cfg_path_to_flags(cfg),
                ["--foo=bar", "--baz=qux"],
            )

    def test_gcert_auth_flags(self) -> None:
        flags = reclient.gcert_auth_flags()
        self.assertIn("--use_application_default_credentials=false", flags)
        self.assertIn("--credentials_helper=execrel://", flags)
        self.assertIn(
            "--credentials_helper_args=--auth_source=automaticAuth --gcert_refresh_timeout=10",
            flags,
        )
        self.assertIn("--use_external_auth_token=true", flags)

    def test_gce_auth_flags(self) -> None:
        self.assertEqual(
            reclient.gce_auth_flags(),
            ["--use_gce_credentials=true"],
        )

    def test_adc_auth_flags(self) -> None:
        self.assertEqual(
            reclient.adc_auth_flags(),
            ["--use_application_default_credentials=true"],
        )


class CanonicalWorkingDirTests(unittest.TestCase):
    def test_empty(self) -> None:
        self.assertEqual(reclient.canonical_working_dir(Path("")), Path(""))

    def test_one_level(self) -> None:
        self.assertEqual(
            reclient.canonical_working_dir(Path("build-here")),
            Path("set_by_reclient"),
        )

    def test_two_levels(self) -> None:
        self.assertEqual(
            reclient.canonical_working_dir(Path("build/there")),
            Path("set_by_reclient/a"),
        )

    def test_three_levels(self) -> None:
        self.assertEqual(
            reclient.canonical_working_dir(Path("build/inside/there")),
            Path("set_by_reclient/a/a"),
        )


if __name__ == "__main__":
    unittest.main()
