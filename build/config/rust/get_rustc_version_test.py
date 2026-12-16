# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for get_rustc_version.py."""

import contextlib
import io
import json
import subprocess
import unittest
from unittest import mock

from build.config.rust import get_rustc_version


class ParseRustcVersionTest(unittest.TestCase):
    def test_stable(self) -> None:
        parsed = get_rustc_version.parse_rustc_version(
            "rustc 1.85.0 (4d91de4e4 2025-02-17)\n"
        )
        self.assertEqual(
            parsed.to_json_dict(),
            {
                "description": "rustc 1.85.0 (4d91de4e4 2025-02-17)",
                "minor": 85,
                "patch": 0,
                "channel": "stable",
                "version_expr_lines": (
                    "crate::version::Version {",
                    "    minor: 85,",
                    "    patch: 0,",
                    "    channel: crate::version::Channel::Stable,",
                    "}",
                ),
            },
        )

    def test_stable_without_patch(self) -> None:
        parsed = get_rustc_version.parse_rustc_version("rustc 1.85\n")
        self.assertEqual(
            parsed.to_json_dict(),
            {
                "description": "rustc 1.85",
                "minor": 85,
                "patch": 0,
                "channel": "stable",
                "version_expr_lines": (
                    "crate::version::Version {",
                    "    minor: 85,",
                    "    patch: 0,",
                    "    channel: crate::version::Channel::Stable,",
                    "}",
                ),
            },
        )

    def test_beta(self) -> None:
        parsed = get_rustc_version.parse_rustc_version(
            "rustc 1.86.1-beta.2 (abc123456 2025-03-01)\n"
        )
        self.assertEqual(
            parsed.to_json_dict(),
            {
                "description": "rustc 1.86.1-beta.2 (abc123456 2025-03-01)",
                "minor": 86,
                "patch": 1,
                "channel": "beta",
                "version_expr_lines": (
                    "crate::version::Version {",
                    "    minor: 86,",
                    "    patch: 1,",
                    "    channel: crate::version::Channel::Beta,",
                    "}",
                ),
            },
        )

    def test_nightly_with_date(self) -> None:
        parsed = get_rustc_version.parse_rustc_version(
            "rustc 1.102.0-nightly (29a5d066d 2026-11-12)\n"
        )
        self.assertEqual(
            parsed.to_json_dict(),
            {
                "description": "rustc 1.102.0-nightly (29a5d066d 2026-11-12)",
                "minor": 102,
                "patch": 0,
                "channel": "nightly",
                "nightly_year": 2026,
                "nightly_month": 11,
                "nightly_day": 12,
                "version_expr_lines": (
                    "crate::version::Version {",
                    "    minor: 102,",
                    "    patch: 0,",
                    "    channel: crate::version::Channel::Nightly(",
                    "        crate::date::Date {",
                    "            year: 2026,",
                    "            month: 11,",
                    "            day: 12,",
                    "        },",
                    "    ),",
                    "}",
                ),
            },
        )

    def test_nightly_without_date_is_dev(self) -> None:
        for version_line in (
            "rustc 1.102.0-nightly (29a5d066d)",
            "rustc 1.102.0-nightly",
            "rustc 1.102.0-dev",
        ):
            with self.subTest(version_line=version_line):
                parsed = get_rustc_version.parse_rustc_version(version_line)
                self.assertEqual(
                    parsed.to_json_dict(),
                    {
                        "description": version_line,
                        "minor": 102,
                        "patch": 0,
                        "channel": "dev",
                        "version_expr_lines": (
                            "crate::version::Version {",
                            "    minor: 102,",
                            "    patch: 0,",
                            "    channel: crate::version::Channel::Dev,",
                            "}",
                        ),
                    },
                )

    def test_multiline_uses_last_line(self) -> None:
        parsed = get_rustc_version.parse_rustc_version(
            "warning: some wrapper notice\nrustc 1.90.3 (abcdef012 2025-09-01)\n"
        )
        self.assertEqual(parsed.minor, 90)
        self.assertEqual(parsed.patch, 3)
        self.assertEqual(parsed.channel, "stable")

    def test_invalid_inputs_raise_value_error(self) -> None:
        invalid_cases = (
            "",
            "clippy 0.1.85",
            "rustc",
            "rustc 2.0.0",
            "rustc 1",
            "rustc 1.85.0.1",
            "rustc 1.99999.0",
            "rustc 1.85.0-unknown",
            "rustc 1.102.0-nightly badhash",
            "rustc 1.102.0-nightly (29a5d066d 2026-13-01)",
            "rustc 1.102.0-nightly (29a5d066d 2026-11)",
            "rustc 1.102.0-nightly (29a5d066d 2026-11-12",
        )
        for bad_input in invalid_cases:
            with self.subTest(bad_input=bad_input):
                with self.assertRaises(ValueError):
                    get_rustc_version.parse_rustc_version(bad_input)


class MainTest(unittest.TestCase):
    @mock.patch.object(
        get_rustc_version, "subprocess", autospec=True, spec_set=True
    )
    def test_main_invokes_rustc_and_prints_json(
        self, mock_subprocess: mock.Mock
    ) -> None:
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=("/path/to/rustc", "--version"),
            returncode=0,
            stdout="rustc 1.102.0-nightly (29a5d066d 2026-11-12)\n",
        )

        stdout_buffer = io.StringIO()
        with contextlib.redirect_stdout(stdout_buffer):
            exit_code = get_rustc_version.main(("--rustc", "/path/to/rustc"))

        self.assertEqual(exit_code, 0)
        mock_subprocess.run.assert_called_once()
        call_args = mock_subprocess.run.call_args
        self.assertSequenceEqual(
            call_args.args[0], ("/path/to/rustc", "--version")
        )
        self.assertEqual(call_args.kwargs["env"]["RUSTVERSION"], "1")
        self.assertEqual(
            json.loads(stdout_buffer.getvalue()),
            {
                "description": "rustc 1.102.0-nightly (29a5d066d 2026-11-12)",
                "minor": 102,
                "patch": 0,
                "channel": "nightly",
                "nightly_year": 2026,
                "nightly_month": 11,
                "nightly_day": 12,
                "version_expr_lines": [
                    "crate::version::Version {",
                    "    minor: 102,",
                    "    patch: 0,",
                    "    channel: crate::version::Channel::Nightly(",
                    "        crate::date::Date {",
                    "            year: 2026,",
                    "            month: 11,",
                    "            day: 12,",
                    "        },",
                    "    ),",
                    "}",
                ],
            },
        )

    @mock.patch.object(
        get_rustc_version, "subprocess", autospec=True, spec_set=True
    )
    def test_get_rustc_version_includes_stderr_on_failure(
        self, mock_subprocess: mock.Mock
    ) -> None:
        mock_subprocess.CalledProcessError = subprocess.CalledProcessError
        mock_subprocess.run.side_effect = subprocess.CalledProcessError(
            returncode=127,
            cmd=("/path/to/rustc", "--version"),
            stderr="error while loading shared libraries: librustc_driver.so\n",
        )

        with self.assertRaisesRegex(
            RuntimeError,
            r"exit 127.*librustc_driver\.so",
        ):
            get_rustc_version.get_rustc_version("/path/to/rustc")


if __name__ == "__main__":
    unittest.main()
