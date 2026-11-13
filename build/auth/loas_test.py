#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build.auth.loas."""

import contextlib
import io
import subprocess
import unittest
from unittest import mock

from build.auth import loas


class CheckLoasRestrictionsTest(unittest.TestCase):
    @mock.patch.object(loas, "shutil", autospec=True)
    def test_missing_tools_raise(self, mock_shutil: mock.Mock) -> None:
        mock_shutil.which.return_value = None
        with self.assertRaises(loas.LoasError):
            loas.check_loas_restrictions(env={"PATH": ""}, platform="linux")

    @mock.patch.object(loas, "shutil", autospec=True)
    def test_non_linux_fails_before_probing_tools(
        self, mock_shutil: mock.Mock
    ) -> None:
        for non_linux in ("darwin", "win32"):
            with self.subTest(platform=non_linux):
                with self.assertRaises(loas.LoasError):
                    loas.check_loas_restrictions(
                        env={"USER": "alice"}, platform=non_linux
                    )
        mock_shutil.which.assert_not_called()

    @mock.patch.object(loas, "shutil", autospec=True)
    @mock.patch.object(loas, "subprocess", autospec=True)
    def test_failed_renewal_returns_restricted(
        self, mock_subprocess: mock.Mock, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/tool"
        mock_subprocess.run.side_effect = [
            subprocess.CompletedProcess((), 1, stdout=""),
            subprocess.CompletedProcess((), 1),
        ]
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            restriction = loas.check_loas_restrictions(
                env={"USER": "alice"}, platform="linux"
            )
        self.assertEqual(restriction, loas.RestrictionType.RESTRICTED)
        self.assertEqual(stderr.getvalue(), "")

    @mock.patch.object(loas, "shutil", autospec=True)
    @mock.patch.object(loas, "_is_executable", autospec=True)
    @mock.patch.object(loas, "subprocess", autospec=True)
    def test_gcertstatus_loas2_classification(
        self,
        mock_subprocess: mock.Mock,
        mock_exec: mock.Mock,
        mock_shutil: mock.Mock,
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/tool"
        cases = (
            (
                'role: "alice"\n[AcctRestrictions]:  {}\n',
                loas.RestrictionType.UNRESTRICTED,
            ),
            (
                "[AcctRestrictions]: {\n  destination_permissions: {\n    type: CORP\n  }\n}\n",
                loas.RestrictionType.UNRESTRICTED,
            ),
            (
                "[AcctRestrictions] {\n  destination_permissions {\n    type: CORP\n  }\n}\n",
                loas.RestrictionType.UNRESTRICTED,
            ),
            (
                "[AcctRestrictions]: {\n"
                "  destination_restriction: {\n"
                "    destination_permissions: {\n"
                "      type: CORP\n"
                "    }\n"
                "    destination_permissions: {\n"
                "      type: PROD\n"
                "    }\n"
                "  }\n"
                "}\n",
                loas.RestrictionType.UNRESTRICTED,
            ),
            (
                "[AcctRestrictions] {\n"
                "  destination_restriction {\n"
                "    destination_permissions {\n"
                "      type: PROD\n"
                "    }\n"
                "  }\n"
                "}\n",
                loas.RestrictionType.UNRESTRICTED,
            ),
            (
                "[AcctRestrictions]: {\n"
                "  destination_restriction: {\n"
                "    destination_permissions: {\n"
                "      type: CORP\n"
                "    }\n"
                "  }\n"
                "}\n",
                loas.RestrictionType.RESTRICTED,
            ),
            (
                "[AcctRestrictions]: {\n"
                "  destination_restriction: {\n"
                "    destination_permissions: {\n"
                "      type: PROD\n"
                "    }\n"
                "  }\n"
                "  restricted_role: true\n"
                "}\n",
                loas.RestrictionType.RESTRICTED,
            ),
            (
                "[AcctRestrictions]: {\n  restricted_role: true\n  destination_permissions: {\n    type: CORP\n  }\n}\n",
                loas.RestrictionType.RESTRICTED,
            ),
            (
                "[AcctRestrictions]: {\n  restricted_role: true\n}\n",
                loas.RestrictionType.RESTRICTED,
            ),
        )
        for loas2_out, expected in cases:
            with self.subTest(loas2_out=loas2_out):
                mock_subprocess.run.return_value = subprocess.CompletedProcess(
                    (), 0, stdout=loas2_out
                )
                self.assertEqual(
                    loas.check_loas_restrictions(
                        env={"USER": "alice"}, platform="linux"
                    ),
                    expected,
                )
        mock_exec.assert_not_called()

    @mock.patch.object(loas, "shutil", autospec=True)
    @mock.patch.object(
        loas, "_is_executable", autospec=True, return_value=False
    )
    @mock.patch.object(loas, "subprocess", autospec=True)
    def test_inaccessible_cred_printer_returns_restricted(
        self,
        mock_subprocess: mock.Mock,
        mock_exec: mock.Mock,
        mock_shutil: mock.Mock,
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/tool"
        mock_subprocess.CalledProcessError = subprocess.CalledProcessError
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            (), 0, stdout=""
        )
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            restriction = loas.check_loas_restrictions(
                env={"USER": "alice"}, platform="linux"
            )
        self.assertEqual(restriction, loas.RestrictionType.RESTRICTED)
        self.assertEqual(stderr.getvalue(), "")

    @mock.patch.object(loas, "shutil", autospec=True)
    @mock.patch.object(loas, "_is_executable", autospec=True, return_value=True)
    @mock.patch.object(loas, "subprocess", autospec=True)
    def test_cred_printer_classification(
        self,
        mock_subprocess: mock.Mock,
        mock_exec: mock.Mock,
        mock_shutil: mock.Mock,
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/tool"
        mock_subprocess.CalledProcessError = subprocess.CalledProcessError
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            (), 0, stdout=""
        )
        cases = (
            (
                "header: 1\n[AcctRestrictions] {\n}\nfooter: 2\n",
                loas.RestrictionType.UNRESTRICTED,
            ),
            (
                "[AcctRestrictions] {\n  restricted_role: true\n}\n",
                loas.RestrictionType.RESTRICTED,
            ),
        )
        for output, expected in cases:
            with self.subTest(expected=expected):
                mock_subprocess.check_output.return_value = output
                stdout = io.StringIO()
                stderr = io.StringIO()
                with (
                    contextlib.redirect_stdout(stdout),
                    contextlib.redirect_stderr(stderr),
                ):
                    self.assertEqual(
                        loas.check_loas_restrictions(
                            env={"USER": "alice"},
                            verbose=True,
                            platform="linux",
                        ),
                        expected,
                    )
                self.assertEqual(stdout.getvalue(), "")
                self.assertIn("Examining credentials file", stderr.getvalue())


class EnsureLoasTest(unittest.TestCase):
    @mock.patch.object(loas, "shutil", autospec=True)
    @mock.patch.object(loas, "subprocess", autospec=True)
    def test_ensure_loas_skips_gcert_when_valid(
        self, mock_subprocess: mock.Mock, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/gcertstatus"
        mock_subprocess.run.return_value = subprocess.CompletedProcess((), 0)
        loas.ensure_loas(env={"PATH": "/usr/bin"})
        mock_subprocess.run.assert_called_once()

    @mock.patch.object(loas, "shutil", autospec=True)
    @mock.patch.object(loas, "subprocess", autospec=True)
    def test_ensure_loas_force_runs_gcert_directly(
        self, mock_subprocess: mock.Mock, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/gcert"
        mock_subprocess.run.return_value = subprocess.CompletedProcess((), 0)
        loas.ensure_loas(force=True, env={"PATH": "/usr/bin"})
        mock_subprocess.run.assert_called_once_with(
            ("/usr/bin/gcert",), env={"PATH": "/usr/bin"}, check=False
        )

    @mock.patch.object(loas, "shutil", autospec=True)
    @mock.patch.object(loas, "subprocess", autospec=True)
    def test_ensure_loas_raises_on_missing_or_failed_gcert(
        self, mock_subprocess: mock.Mock, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = None
        with self.assertRaises(loas.LoasError):
            loas.ensure_loas(force=True, env={"PATH": ""})

        mock_shutil.which.return_value = "/usr/bin/gcert"
        mock_subprocess.run.return_value = subprocess.CompletedProcess((), 1)
        with self.assertRaises(loas.LoasError):
            loas.ensure_loas(force=True, env={"PATH": "/usr/bin"})


if __name__ == "__main__":
    unittest.main()
