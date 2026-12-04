# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for fx_cli.suggestions."""

import io
import json
import pathlib
import tempfile
import types
import unittest
from unittest import mock

import suggestions


class SuggestionsTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _write_exec(self, rel_path: str) -> pathlib.Path:
        path = self.fuchsia_dir / rel_path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/bash\n", encoding="utf-8")
        path.chmod(0o755)
        return path

    def _write_file(self, rel_path: str, content: str = "") -> pathlib.Path:
        path = self.fuchsia_dir / rel_path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return path

    def test_calculate_dl_edit_distance(self) -> None:
        self.assertEqual(
            suggestions._calculate_dl_edit_distance("build", "build"), 0
        )
        self.assertEqual(
            suggestions._calculate_dl_edit_distance("bild", "build"), 1
        )
        self.assertEqual(
            suggestions._calculate_dl_edit_distance("buidl", "build"), 1
        )
        self.assertEqual(
            suggestions._calculate_dl_edit_distance("hlep", "help"), 1
        )
        self.assertEqual(
            suggestions._calculate_dl_edit_distance("buildd", "build"), 1
        )
        self.assertEqual(
            suggestions._calculate_dl_edit_distance("buald", "build"), 1
        )
        self.assertEqual(suggestions._calculate_dl_edit_distance("", "abc"), 3)
        self.assertEqual(suggestions._calculate_dl_edit_distance("abc", ""), 3)
        self.assertEqual(
            suggestions._calculate_dl_edit_distance("status", "build"), 6
        )

    def test_closest_match(self) -> None:
        commands = ("build", "set", "status", "test", "help")
        self.assertEqual(suggestions._closest_match("bild", commands), "build")
        self.assertEqual(suggestions._closest_match("buidl", commands), "build")
        self.assertEqual(suggestions._closest_match("tets", commands), "test")
        # Exact match is excluded so a broken existing command does not suggest itself.
        self.assertIsNone(suggestions._closest_match("build", ("build", "set")))
        self.assertIsNone(suggestions._closest_match("xyzzy", commands))
        # Custom max_distance=2 allows 2-edit matches, preferring distance 1 over 2.
        self.assertEqual(
            suggestions._closest_match("builx", ("buxld", "build"), 2), "build"
        )
        self.assertEqual(
            suggestions._closest_match("bld", ("build", "set"), 2), "build"
        )
        # Ties keep the first candidate seen.
        self.assertEqual(
            suggestions._closest_match("st", ("set", "sat")), "set"
        )

    def test_discover_candidate_commands_all_sources(self) -> None:
        # Core devshell script, .fx metadata, non-executable file, and subdir.
        self._write_exec("tools/devshell/build")
        self._write_file(
            "tools/devshell/jq.fx",
            "#### EXECUTABLE=${FUCHSIA_DIR}/tools/devshell/jq\n",
        )
        self._write_file("tools/devshell/README.md", "docs\n")
        (self.fuchsia_dir / "tools" / "devshell" / "subdir").mkdir(
            parents=True, exist_ok=True
        )
        # Core contrib script and .fx metadata.
        self._write_exec("tools/devshell/contrib/ffx")
        self._write_file("tools/devshell/contrib/sniff.fx", "")
        # Core registry.
        self._write_file(
            "tools/devshell/fx_host_tools.json",
            json.dumps(
                {
                    "core-reg-tool": {
                        "script": "//tools/devshell/core_reg.sh",
                        "summary": "core reg",
                    },
                    "build": {
                        "script": "//tools/devshell/build",
                        "summary": "duplicate of legacy script",
                    },
                }
            ),
        )
        # Vendor scripts, .fx, and registry.
        self._write_exec("vendor/acme/scripts/devshell/acme-cmd")
        self._write_exec("vendor/acme/scripts/devshell/contrib/acme-contrib")
        self._write_file("vendor/acme/scripts/devshell/acme-fx.fx", "")
        self._write_file(
            "vendor/acme/scripts/devshell/fx_host_tools.json",
            json.dumps(
                {
                    "acme-reg": {
                        "target": "//vendor/acme:acme_reg",
                        "summary": "vendor reg",
                    }
                }
            ),
        )
        # Malformed vendor registry is skipped gracefully.
        self._write_file(
            "vendor/broken/scripts/devshell/fx_host_tools.json",
            "{not-valid-json",
        )
        # Build host-tools binary.
        build_dir = self.fuchsia_dir / "out" / "default"
        self._write_exec("out/default/host-tools/my-host-bin")
        self._write_file("out/default/host-tools/not-exec", "plain")

        candidates = suggestions._discover_candidate_commands(
            self.fuchsia_dir, build_dir=build_dir
        )

        # Built-ins included.
        for builtin_name in (
            "get-build-dir",
            "get-src-dir",
            "help",
            "registry",
        ):
            self.assertIn(builtin_name, candidates)
        # All runnable command sources included.
        for expected in (
            "build",
            "jq",
            "ffx",
            "sniff",
            "core-reg-tool",
            "acme-cmd",
            "acme-contrib",
            "acme-fx",
            "acme-reg",
            "my-host-bin",
        ):
            self.assertIn(expected, candidates)
        # Non-executable files and directories excluded.
        self.assertNotIn("README.md", candidates)
        self.assertNotIn("subdir", candidates)
        self.assertNotIn("not-exec", candidates)
        # Deduplicated and immutable.
        self.assertIsInstance(candidates, tuple)
        self.assertEqual(candidates.count("build"), 1)

    @mock.patch.object(
        suggestions,
        "_WELL_KNOWN_SUGGESTIONS",
        types.MappingProxyType(
            {"old-cmd": "Command 'old-cmd' was replaced by 'fx new-cmd'."}
        ),
    )
    def test_well_known_suggestions_override(self) -> None:
        msg = suggestions._format_command_not_found_error(
            "old-cmd", self.fuchsia_dir
        )
        self.assertEqual(
            msg, "ERROR: Command 'old-cmd' was replaced by 'fx new-cmd'."
        )

    def test_format_and_report_command_not_found_error(self) -> None:
        self._write_exec("tools/devshell/build")
        build_dir = self.fuchsia_dir / "out" / "default"
        (build_dir / "host-tools").mkdir(parents=True, exist_ok=True)

        # Typo suggestion matches scripts/fx output.
        err_typo = io.StringIO()
        rc_typo = suggestions.report_command_not_found(
            "bild", self.fuchsia_dir, build_dir=build_dir, stderr=err_typo
        )
        self.assertEqual(rc_typo, 1)
        self.assertEqual(
            err_typo.getvalue(),
            "ERROR: Command 'bild' not found. Did you mean 'build'?\n",
        )

        # No suggestion without expected_exec and with host-tools dir.
        err_missing = io.StringIO()
        rc_missing = suggestions.report_command_not_found(
            "completely-unknown",
            self.fuchsia_dir,
            build_dir=build_dir,
            stderr=err_missing,
        )
        self.assertEqual(rc_missing, 1)
        self.assertEqual(
            err_missing.getvalue(),
            "ERROR: Cannot find executable for completely-unknown. "
            "If this is a tool produced by the build, make sure your "
            "`fx set` config produces it in the //out/default/host-tools directory.\n",
        )

        # No suggestion with expected_exec inside fuchsia_dir.
        expected_path = str(build_dir / "host-tools" / "mdlint")
        err_expected = io.StringIO()
        rc_expected = suggestions.report_command_not_found(
            "mdlint",
            self.fuchsia_dir,
            build_dir=build_dir,
            expected_exec=expected_path,
            stderr=err_expected,
        )
        self.assertEqual(rc_expected, 1)
        self.assertEqual(
            err_expected.getvalue(),
            "ERROR: Cannot find executable for mdlint in the expected location "
            "//out/default/host-tools/mdlint. "
            "If this is a tool produced by the build, make sure your "
            "`fx set` config produces it in the //out/default/host-tools directory.\n",
        )

        # No suggestion when host-tools dir does not exist and expected_exec is unexpanded var.
        err_unexpanded = io.StringIO()
        rc_unexpanded = suggestions.report_command_not_found(
            "broken-fx",
            self.fuchsia_dir,
            build_dir=None,
            expected_exec="${NOT_A_REAL_VAR}",
            stderr=err_unexpanded,
        )
        self.assertEqual(rc_unexpanded, 1)
        self.assertEqual(
            err_unexpanded.getvalue(),
            "ERROR: Cannot find executable for broken-fx in the expected location "
            "${NOT_A_REAL_VAR}. "
            "If this is a tool produced by the build, make sure your "
            "`fx set` config produces it in the  directory.\n",
        )

        # Missing vendor command matches tools/devshell/vendor verbatim.
        err_vendor = io.StringIO()
        rc_vendor = suggestions.report_command_not_found(
            "missing-cmd",
            self.fuchsia_dir,
            build_dir=build_dir,
            vendor="acme",
            stderr=err_vendor,
        )
        self.assertEqual(rc_vendor, 1)
        self.assertEqual(
            err_vendor.getvalue(),
            "command missing-cmd not found on vendor acme!\n",
        )


if __name__ == "__main__":
    unittest.main()
