# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import os
import pathlib
import tempfile
import unittest
from unittest import mock

import daemon.main as daemon_main
from daemon import constants
from daemon import daemon as daemon_mod
from daemon.tests import helpers
from shared import session


class TestDaemonMain(helpers.DaemonTestCase):
    def test_create_daemon_defaults_to_uds_path_fallback(self) -> None:
        daemon = daemon_main._create_daemon(())
        self.assertIsNone(daemon.session_id)
        self.assertEqual(daemon.socket_path, constants.UDS_PATH)
        self.assertIsNone(daemon.port)
        self.assertIsNone(daemon.ready_fd)
        self.assertIsNone(daemon.ready_fifo)

    def test_create_daemon_blank_session_id_uses_uds_path_fallback(
        self,
    ) -> None:
        for blank in ("", "   "):
            with self.subTest(blank=blank):
                daemon = daemon_main._create_daemon(("--session-id", blank))
                self.assertIsNone(daemon.session_id)
                self.assertEqual(daemon.socket_path, constants.UDS_PATH)

    def test_create_daemon_session_id_and_runtime_dir(self) -> None:
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp_dir:
            with mock.patch.dict(
                os.environ,
                {"FUCHSIA_BUILD_DIR_FROM_FX": "/out/default"},
                clear=True,
            ):
                daemon = daemon_main._create_daemon(
                    (
                        "--port",
                        "15678",
                        "--ready-fd",
                        "7",
                        "--session-id=-lead-sess",
                        "--runtime-dir",
                        tmp_dir,
                    )
                )
                self.assertEqual(os.environ["ZXDB_CLI_RUNTIME_DIR"], tmp_dir)
                self.assertEqual(daemon.port, 15678)
                self.assertEqual(daemon.ready_fd, 7)
                self.assertIsNone(daemon.ready_fifo)
                self.assertEqual(daemon.session_id, "-lead-sess")
                self.assertEqual(
                    daemon.socket_path,
                    session.get_daemon_socket_path("-lead-sess"),
                )

    def test_create_daemon_session_id_without_runtime_dir(
        self,
    ) -> None:
        daemon = daemon_main._create_daemon(("--session-id", "sess-1"))
        self.assertEqual(daemon.session_id, "sess-1")
        self.assertEqual(
            daemon.socket_path,
            session.get_daemon_socket_path("sess-1"),
        )

    def test_create_daemon_ready_fifo(self) -> None:
        daemon = daemon_main._create_daemon(
            ("--ready-fifo=/tmp/zxdb-ready-test/ready.fifo",)
        )
        self.assertIsNone(daemon.ready_fd)
        self.assertEqual(
            daemon.ready_fifo,
            pathlib.Path("/tmp/zxdb-ready-test/ready.fifo"),
        )

    def test_create_daemon_rejects_invalid_args_without_mutating_env(
        self,
    ) -> None:
        for invalid_argv in (
            ("--runtime-dir", ""),
            ("--runtime-dir", "   "),
            ("--ready-fifo", ""),
            ("--ready-fifo", "   "),
            ("--ready-fd", "7", "--ready-fifo", "/tmp/ready.fifo"),
            ("--session-id", "default"),
            ("--session-id", "."),
            ("--runtime-dir", "/tmp/rt"),
            ("--session-id", "   ", "--runtime-dir", "/tmp/rt"),
            ("--session-id", "sess-1", "--runtime-dir", "relative/runtime"),
            ("--session-id", "sess-1", "--runtime-dir", "/tmp/../runtime"),
        ):
            with (
                self.subTest(argv=invalid_argv),
                mock.patch.dict(os.environ, {}, clear=True),
            ):
                with self.assertRaises(SystemExit) as ctx:
                    daemon_main._create_daemon(invalid_argv)
                self.assertEqual(ctx.exception.code, 2)
                self.assertNotIn("ZXDB_CLI_RUNTIME_DIR", os.environ)

        for invalid_rt in ("relative/runtime", "/tmp/../runtime"):
            with (
                self.subTest(runtime_dir=invalid_rt),
                mock.patch.dict(
                    os.environ,
                    {"ZXDB_CLI_RUNTIME_DIR": "/tmp/prev-rt"},
                    clear=True,
                ),
            ):
                with self.assertRaises(SystemExit) as ctx:
                    daemon_main._create_daemon(
                        ("--session-id", "sess-1", "--runtime-dir", invalid_rt)
                    )
                self.assertEqual(ctx.exception.code, 2)
                self.assertEqual(
                    os.environ.get("ZXDB_CLI_RUNTIME_DIR"), "/tmp/prev-rt"
                )

    @mock.patch.object(
        daemon_main, "_create_daemon", autospec=True, spec_set=True
    )
    def test_main_runs_daemon_and_exits_with_code(
        self, mock_create: mock.Mock
    ) -> None:
        mock_daemon = mock.create_autospec(
            daemon_mod.Daemon, instance=True, spec_set=True
        )
        mock_daemon.run.return_value = 0
        mock_create.return_value = mock_daemon

        with self.assertRaises(SystemExit) as ctx:
            daemon_main.main()

        self.assertEqual(ctx.exception.code, 0)
        mock_create.assert_called_once_with()
        mock_daemon.run.assert_awaited_once_with()


if __name__ == "__main__":
    unittest.main()
