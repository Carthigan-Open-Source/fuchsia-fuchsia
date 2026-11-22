#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build.rbe.reclient_e2e."""

import contextlib
import io
import pathlib
import subprocess
import tempfile
import unittest
from unittest import mock

from build.auth import auth_env
from build.rbe import casfs, rbe_profile, reclient_e2e


class ReclientE2eTest(unittest.TestCase):
    def setUp(self) -> None:
        super().setUp()
        temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(temp_dir.cleanup)
        self.fuchsia_dir = pathlib.Path(temp_dir.name)
        self.profile = rbe_profile.fake(
            rbe_instance="projects/test-proj/instances/default",
            remote_exec_root="/b/f/w",
            auth_type="google",
        )

    @mock.patch.object(subprocess, "run", autospec=True)
    def test_run_pool_probes_both_pools_succeed(
        self, mock_run: mock.Mock
    ) -> None:
        mock_run.return_value = subprocess.CompletedProcess((), 0)

        exit_code = reclient_e2e.main(
            ("--run-pool-probes", f"--fuchsia-dir={self.fuchsia_dir}"),
            {"RBE_instance": "projects/test-proj/instances/default"},
        )
        self.assertEqual(exit_code, 0)
        self.assertEqual(mock_run.call_count, 2)
        first_cmd = mock_run.call_args_list[0].args[0]
        second_cmd = mock_run.call_args_list[1].args[0]
        self.assertIn("--remote-worker-pool=default", first_cmd)
        self.assertIn("--remote-worker-pool=large", second_cmd)

    @mock.patch.object(subprocess, "run", autospec=True)
    def test_run_pool_probes_stops_on_first_failure(
        self, mock_run: mock.Mock
    ) -> None:
        mock_run.return_value = subprocess.CompletedProcess((), 5)

        exit_code = reclient_e2e.main(
            ("--run-pool-probes", f"--fuchsia-dir={self.fuchsia_dir}"),
            {},
        )
        self.assertEqual(exit_code, 5)
        self.assertEqual(mock_run.call_count, 1)

    @mock.patch.object(subprocess, "run", autospec=True)
    @mock.patch.object(rbe_profile, "load", autospec=True)
    def test_run_reclient_e2e_succeeds_first_attempt(
        self, mock_load: mock.Mock, mock_run: mock.Mock
    ) -> None:
        mock_load.return_value = self.profile
        mock_run.return_value = subprocess.CompletedProcess((), 0)
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            reclient_e2e.run_reclient_e2e(
                self.fuchsia_dir,
                {
                    "FX_BUILD_RBE_STATS": "1",
                    casfs.ENV_CASFS_VIRTUALIZE: "1",
                },
                xtrace=True,
            )

        mock_run.assert_called_once()
        called_cmd = mock_run.call_args.args[0]
        self.assertSequenceEqual(
            called_cmd[:3],
            (
                "/bin/bash",
                "-x",
                str(self.fuchsia_dir / "build/rbe/fuchsia-reproxy-wrap.sh"),
            ),
        )
        called_env = mock_run.call_args.kwargs["env"]
        self.assertNotIn("FX_BUILD_RBE_STATS", called_env)
        self.assertNotIn(casfs.ENV_CASFS_VIRTUALIZE, called_env)
        self.assertEqual(called_env["FX_REMOTE_BUILD_METRICS"], "0")
        self.assertEqual(
            called_env["RBE_instance"], "projects/test-proj/instances/default"
        )
        self.assertIn(
            "re-client+RBE authentication successful", stdout.getvalue()
        )

    @mock.patch.object(
        auth_env,
        "resolve_credentials_file",
        autospec=True,
        return_value=pathlib.Path("/tmp/isolated_adc.json"),
    )
    @mock.patch.object(auth_env, "ensure_credentials", autospec=True)
    @mock.patch.object(
        auth_env,
        "resolve_and_cache_auth_type",
        autospec=True,
        return_value="oauth",
    )
    @mock.patch.object(subprocess, "run", autospec=True)
    @mock.patch.object(rbe_profile, "load", autospec=True)
    def test_run_reclient_e2e_retries_and_refreshes_auth(
        self,
        mock_load: mock.Mock,
        mock_run: mock.Mock,
        mock_resolve_auth: mock.Mock,
        mock_ensure_creds: mock.Mock,
        _mock_resolve_creds: mock.Mock,
    ) -> None:
        mock_load.return_value = self.profile
        mock_run.side_effect = (
            subprocess.CompletedProcess((), 1),
            subprocess.CompletedProcess((), 0),
        )

        with contextlib.redirect_stdout(io.StringIO()):
            reclient_e2e.run_reclient_e2e(
                self.fuchsia_dir,
                {},
                gcloud_args=("--no-browser",),
            )

        self.assertEqual(mock_run.call_count, 2)
        mock_resolve_auth.assert_called_once()
        mock_ensure_creds.assert_called_once_with(
            "oauth",
            out_dir=self.fuchsia_dir / "out",
            quota_project="test-proj",
            gcloud_args=("--no-browser",),
            env=mock.ANY,
        )
        second_env = mock_run.call_args_list[1].kwargs["env"]
        self.assertEqual(
            second_env[auth_env.ENV_GOOGLE_APPLICATION_CREDENTIALS],
            "/tmp/isolated_adc.json",
        )

    @mock.patch.object(
        auth_env, "resolve_credentials_file", autospec=True, return_value=None
    )
    @mock.patch.object(auth_env, "ensure_credentials", autospec=True)
    @mock.patch.object(
        auth_env,
        "resolve_and_cache_auth_type",
        autospec=True,
        return_value="loas",
    )
    @mock.patch.object(subprocess, "run", autospec=True)
    @mock.patch.object(rbe_profile, "load", autospec=True)
    def test_run_reclient_e2e_raises_after_three_failures(
        self,
        mock_load: mock.Mock,
        mock_run: mock.Mock,
        _mock_resolve_auth: mock.Mock,
        mock_ensure_creds: mock.Mock,
        _mock_resolve_creds: mock.Mock,
    ) -> None:
        mock_load.return_value = self.profile
        mock_run.return_value = subprocess.CompletedProcess((), 1)

        with (
            contextlib.redirect_stdout(io.StringIO()),
            self.assertRaisesRegex(
                reclient_e2e.ReclientE2eError, "after 3 attempts"
            ),
        ):
            reclient_e2e.run_reclient_e2e(self.fuchsia_dir, {})

        self.assertEqual(mock_run.call_count, 3)
        self.assertEqual(mock_ensure_creds.call_count, 2)


if __name__ == "__main__":
    unittest.main()
