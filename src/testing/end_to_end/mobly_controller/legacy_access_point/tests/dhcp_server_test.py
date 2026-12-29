#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import subprocess
import unittest
from unittest.mock import MagicMock, patch

from legacy_access_point.ap_lib.dhcp_config import DhcpConfig
from legacy_access_point.ap_lib.dhcp_server import (
    DhcpServer,
    Error,
)
from libs.proc.runner import CalledProcessError


def _completed(stdout: bytes = b"") -> subprocess.CompletedProcess[bytes]:
    return subprocess.CompletedProcess(args=[], returncode=0, stdout=stdout)


class DhcpServerTest(unittest.TestCase):
    def setUp(self) -> None:
        super().setUp()
        self.runner = MagicMock()
        self.server = DhcpServer(self.runner, interface="wlan0")

    @patch("time.sleep")
    def test_start_uses_exec_and_tracks_pid(self, _sleep: MagicMock) -> None:
        """Start uses exec and checks liveness via kill -0 instead of ps aux."""
        self.runner.run_async.return_value = _completed(b"818")

        lease_polls = 0
        killed = False

        def run_side_effect(
            cmd: list[str], **_kwargs: object
        ) -> subprocess.CompletedProcess[bytes]:
            nonlocal lease_polls, killed
            if cmd == ["ps", "aux"]:
                # Pre-start check: no existing dhcpd running.
                return _completed(b"USER PID COMMAND\n")
            if cmd == ["kill", "-2", "818"]:
                killed = True
                return _completed()
            if cmd == ["kill", "-0", "818"] and killed:
                raise CalledProcessError(1, cmd, b"", b"No such process")
            if cmd[0] == "grep" and "Wrote" in cmd[1]:
                # First poll: dhcpd still loading; second poll: ready.
                lease_polls += 1
                if lease_polls == 1:
                    raise CalledProcessError(1, cmd, b"", b"")
                return _completed(b"Wrote 0 leases to leases file.\n")
            if cmd[0] == "grep":
                raise CalledProcessError(1, cmd, b"", b"")
            return _completed()

        self.runner.run.side_effect = run_side_effect

        self.server.start(DhcpConfig())

        # Launched with exec so PID 818 is dhcpd directly.
        self.runner.run_async.assert_called_once()
        launched_cmd = self.runner.run_async.call_args.args[0]
        self.assertIn('cd "/tmp" && exec dhcpd ', launched_cmd)

        # Liveness check during startup used kill -0 818, not ps aux.
        run_cmds = [c.args[0] for c in self.runner.run.call_args_list]
        self.assertIn(["kill", "-0", "818"], run_cmds)
        self.assertEqual(run_cmds.count(["ps", "aux"]), 1)

        # Subsequent stop() kills by PID and clears tracked PID.
        self.server.stop()
        run_cmds = [c.args[0] for c in self.runner.run.call_args_list]
        self.assertIn(["kill", "-2", "818"], run_cmds)
        self.assertFalse(self.server.is_alive())
        run_cmds = [c.args[0] for c in self.runner.run.call_args_list]
        self.assertEqual(run_cmds.count(["ps", "aux"]), 2)

    def test_start_raises_on_invalid_pid(self) -> None:
        self.runner.run.return_value = _completed(b"")
        self.runner.run_async.return_value = _completed(b"")

        with self.assertRaises(Error):
            self.server.start(DhcpConfig())

    def test_start_raises_when_process_exits(self) -> None:
        self.runner.run_async.return_value = _completed(b"818")

        def run_side_effect(
            cmd: list[str], **_kwargs: object
        ) -> subprocess.CompletedProcess[bytes]:
            if cmd == ["kill", "-0", "818"]:
                raise CalledProcessError(1, cmd, b"", b"No such process")
            if cmd[0] == "grep":
                raise CalledProcessError(1, cmd, b"", b"")
            return _completed()

        self.runner.run.side_effect = run_side_effect

        with self.assertRaises(Error):
            self.server.start(DhcpConfig())

    @patch("time.sleep")
    def test_start_retries_no_interface_error(self, _sleep: MagicMock) -> None:
        self.runner.run_async.side_effect = [
            _completed(b"818"),
            _completed(b"819"),
        ]

        def run_side_effect(
            cmd: list[str], **_kwargs: object
        ) -> subprocess.CompletedProcess[bytes]:
            if cmd == ["kill", "-0", "818"]:
                raise CalledProcessError(1, cmd, b"", b"")
            if cmd[0] == "grep" and "Wrote" in cmd[1]:
                if self.runner.run_async.call_count == 1:
                    raise CalledProcessError(1, cmd, b"", b"")
                return _completed(b"Wrote 0 leases to leases file.\n")
            if cmd[0] == "grep" and "Not configured" in cmd[1]:
                return _completed(b"Not configured to listen on any interfaces")
            if cmd[0] == "grep":
                raise CalledProcessError(1, cmd, b"", b"")
            return _completed()

        self.runner.run.side_effect = run_side_effect

        self.server.start(DhcpConfig())

        self.assertEqual(self.runner.run_async.call_count, 2)


if __name__ == "__main__":
    unittest.main()
