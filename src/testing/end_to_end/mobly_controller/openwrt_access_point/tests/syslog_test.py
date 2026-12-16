# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for openwrt_access_point.lib.syslog."""

import subprocess
import unittest
from unittest import mock

from libs.proc import runner
from libs.ssh import connection
from openwrt_access_point.lib import syslog


class SyslogTest(unittest.TestCase):
    """Tests OpenWrt syslog reading and retry behavior."""

    @mock.patch.object(syslog, "time", autospec=True)
    def test_read_syslog_retries_after_segfault(
        self, mock_time: mock.MagicMock
    ) -> None:
        ssh = mock.create_autospec(connection.SshConnection, instance=True)
        ssh.run.side_effect = (
            runner.CalledProcessError(
                139, "logread", b"", b"Segmentation fault\n"
            ),
            subprocess.CompletedProcess(
                args=(syslog._LOGREAD_NUDGE_CMD,),
                returncode=0,
                stdout=b"",
                stderr=b"",
            ),
            subprocess.CompletedProcess(
                args=("logread",),
                returncode=0,
                stdout=b"recovered\xff\n",
                stderr=b"",
            ),
        )

        self.assertEqual(syslog.read_syslog(ssh), "recovered\ufffd\n")
        self.assertSequenceEqual(
            ssh.run.call_args_list,
            (
                mock.call("logread", log_output=False),
                mock.call(syslog._LOGREAD_NUDGE_CMD),
                mock.call("logread", log_output=False),
            ),
        )
        mock_time.sleep.assert_called_once_with(syslog._LOGREAD_RETRY_DELAY_SEC)

    @mock.patch.object(syslog, "time", autospec=True)
    def test_read_syslog_propagates_after_exhausting_retries(
        self, mock_time: mock.MagicMock
    ) -> None:
        ssh = mock.create_autospec(connection.SshConnection, instance=True)
        segfault = runner.CalledProcessError(
            139, "logread", b"", b"Segmentation fault\n"
        )
        nudge_ok = subprocess.CompletedProcess(
            args=(syslog._LOGREAD_NUDGE_CMD,),
            returncode=0,
            stdout=b"",
            stderr=b"",
        )
        ssh.run.side_effect = (
            segfault,
            nudge_ok,
            segfault,
            nudge_ok,
            segfault,
        )

        with self.assertRaises(runner.CalledProcessError) as ctx:
            syslog.read_syslog(ssh)

        self.assertIs(ctx.exception, segfault)
        self.assertEqual(
            mock_time.sleep.call_count, syslog._LOGREAD_MAX_ATTEMPTS - 1
        )


if __name__ == "__main__":
    unittest.main()
