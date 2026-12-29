# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import contextlib
import io
import os
import pathlib
import tempfile
import unittest
from unittest import mock

import args
import config
from parameterized import parameterized


class TestConfig(unittest.TestCase):
    def test_config_loading(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            config_path = os.path.join(td, "testrc")
            with open(config_path, "w", encoding="utf-8") as f:
                f.writelines(
                    [
                        " # This is a comment\n",
                        "--parallel\n",
                        "2\n",
                        "# Another comment\n",
                        "--no-style\n",
                        "--status-lines 40\n\n",
                    ]
                )
            for input_path in (config_path, pathlib.Path(config_path)):
                config_file = config.load_config(input_path)
                self.assertTrue(config_file.is_loaded())
                self.assertEqual(config_path, config_file.path)
                self.assertSequenceEqual(
                    config_file.command_line,
                    ["--parallel", "2", "--no-style", "--status-lines", "40"],
                )
                assert config_file.default_flags is not None
                self.assertEqual(config_file.default_flags.parallel, 2)
                self.assertEqual(config_file.default_flags.style, False)
                self.assertEqual(config_file.default_flags.status_lines, 40)

    def test_missing_or_directory_path_returns_unloaded_config(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            missing_path = os.path.join(td, "missing")
            dir_path = os.path.join(td, "dir_rc")
            os.mkdir(dir_path)

            for candidate in (missing_path, dir_path):
                config_file = config.load_config(candidate)
                self.assertFalse(config_file.is_loaded())
                self.assertIsNone(config_file.default_flags)
                self.assertEqual(candidate, config_file.path)

    @mock.patch.dict(os.environ, {}, clear=True)
    def test_no_home_dir(self) -> None:
        config_file = config.load_config()
        self.assertFalse(config_file.is_loaded())
        self.assertIsNone(config_file.path)

    def test_load_from_home(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            with open(
                os.path.join(td, ".fxtestrc"), "w", encoding="utf-8"
            ) as f:
                f.write("--parallel 100\n")
            with mock.patch.dict(os.environ, {"HOME": td}):
                config_file = config.load_config()
                self.assertTrue(config_file.is_loaded())
                self.assertEqual(
                    config_file.path, os.path.join(td, ".fxtestrc")
                )
                assert config_file.default_flags is not None
                self.assertEqual(config_file.default_flags.parallel, 100)

    @parameterized.expand(
        [
            (
                "invalid_flag",
                "--invalid-arg 33\n",
                r"applying flags from config file",
            ),
            (
                "unclosed_quote",
                '--parallel 2\n--test-filter "unterminated\n',
                r"parsing line 2 in config file",
            ),
            (
                "long_help_flag",
                "--help\n",
                r"help flags are not allowed in config files",
            ),
            (
                "short_help_flag",
                "-h\n",
                r"help flags are not allowed in config files",
            ),
            (
                "advanced_help_flag",
                "--help-advanced\n",
                r"help flags are not allowed in config files",
            ),
            (
                "clustered_short_help_flag",
                "-vh\n",
                r"help flags are not allowed in config files",
            ),
        ]
    )
    def test_invalid_config_raises_without_printing(
        self, _name: str, contents: str, expected_regex: str
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            config_path = os.path.join(td, "config")
            with open(config_path, "w", encoding="utf-8") as f:
                f.write(contents)

            stdout_buf = io.StringIO()
            stderr_buf = io.StringIO()
            with (
                contextlib.redirect_stdout(stdout_buf),
                contextlib.redirect_stderr(stderr_buf),
                self.assertRaisesRegex(argparse.ArgumentError, expected_regex),
            ):
                config.load_config(config_path)

            self.assertEqual(stdout_buf.getvalue(), "")
            self.assertEqual(stderr_buf.getvalue(), "")

    def test_corrupt_or_unreadable_config_raises_argument_error(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bad_utf8 = pathlib.Path(td, "bad_utf8")
            bad_utf8.write_bytes(b"--parallel 2\n\xff\xfe\n")
            with self.assertRaisesRegex(
                argparse.ArgumentError, r"reading config file"
            ):
                config.load_config(bad_utf8)

            if os.geteuid() != 0:
                unreadable = pathlib.Path(td, "unreadable")
                unreadable.write_text("--parallel 2\n", encoding="utf-8")
                unreadable.chmod(0)
                try:
                    with self.assertRaisesRegex(
                        argparse.ArgumentError, r"reading config file"
                    ):
                        config.load_config(unreadable)
                finally:
                    unreadable.chmod(0o600)

    def test_load_config_preserves_quoted_arguments_with_spaces(self) -> None:
        """Test that config loading preserves quoted arguments, inline comments, and -- extra_args."""
        with tempfile.TemporaryDirectory() as td:
            config_path = os.path.join(td, "testrc")
            with open(config_path, "w", encoding="utf-8") as f:
                f.write('--test-filter "foo bar" # inline comment\n')
                f.write("--parallel 4 -- --help\n")
            config_file = config.load_config(config_path)
            self.assertTrue(config_file.is_loaded())
            self.assertSequenceEqual(
                config_file.command_line,
                ["--test-filter", "foo bar", "--parallel", "4", "--", "--help"],
            )
            assert config_file.default_flags is not None
            self.assertSequenceEqual(
                config_file.default_flags.test_filter, ["foo bar"]
            )
            self.assertEqual(config_file.default_flags.parallel, 4)
            self.assertSequenceEqual(
                config_file.default_flags.extra_args, ["--help"]
            )
            self.assertSequenceEqual(
                args.parse_args([], config_file.default_flags).extra_args,
                ["--help"],
            )
            self.assertSequenceEqual(
                args.parse_args(
                    ["my_test", "--", "--cli-arg"], config_file.default_flags
                ).extra_args,
                ["--help", "--cli-arg"],
            )
            self.assertSequenceEqual(
                config_file.default_flags.extra_args, ["--help"]
            )

            bom_path = pathlib.Path(td, "bom_rc")
            bom_path.write_bytes(b"\xef\xbb\xbf--parallel 2\n")
            bom_config = config.load_config(bom_path)
            assert bom_config.default_flags is not None
            self.assertEqual(bom_config.default_flags.parallel, 2)
            self.assertSequenceEqual(bom_config.default_flags.selection, [])

    def test_load_config_temporary_gce_target_flags(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            rc_path = os.path.join(td, ".fxtestrc")
            with open(rc_path, "w", encoding="utf-8") as f:
                f.write(
                    "--temporary-target-backend gce\n"
                    "--temporary-target-lifetime session\n"
                    "--temporary-gce-name workspace-vm-1\n"
                    "--temporary-gce-nested-virtualization\n"
                )
            config_file = config.load_config(rc_path)
            self.assertTrue(config_file.is_loaded())
            assert config_file.default_flags is not None

            inherited = args.parse_args([], defaults=config_file.default_flags)
            inherited.validate()
            self.assertIs(
                inherited.temporary_target_backend,
                args.TemporaryTargetBackend.GCE,
            )
            self.assertIs(
                inherited.temporary_target_lifetime,
                args.TemporaryTargetLifetime.SESSION,
            )
            self.assertEqual(inherited.temporary_gce_name, "workspace-vm-1")
            self.assertTrue(inherited.temporary_gce_nested_virtualization)

            overridden = args.parse_args(
                [
                    "--temporary-target-backend",
                    "emu",
                    "--temporary-target-lifetime",
                    "invocation",
                    "--temporary-gce-name",
                    "override-vm-2",
                    "--no-temporary-gce-nested-virtualization",
                ],
                defaults=config_file.default_flags,
            )
            overridden.validate()
            self.assertIs(
                overridden.temporary_target_backend,
                args.TemporaryTargetBackend.EMU,
            )
            self.assertIs(
                overridden.temporary_target_lifetime,
                args.TemporaryTargetLifetime.INVOCATION,
            )
            self.assertEqual(overridden.temporary_gce_name, "override-vm-2")
            self.assertFalse(overridden.temporary_gce_nested_virtualization)
