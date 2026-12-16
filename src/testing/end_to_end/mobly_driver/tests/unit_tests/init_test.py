# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for Mobly driver's __init__.py."""

import builtins
import os
import signal
import subprocess
import sys
import threading
import unittest
from datetime import timedelta
from typing import Any
from unittest import mock

import mobly_driver
from parameterized import parameterized


class MoblyDriverLibTest(unittest.TestCase):
    """Mobly Driver lib tests"""

    def setUp(self) -> None:
        self.mock_tmp = mock.Mock()
        self.mock_process = mock.Mock()
        self.mock_driver = mock.Mock()
        self.mock_driver.generate_test_config.return_value = ""
        # Tests that mock out Popen must never walk the real /proc of the test
        # runner (and kill whatever children it may have). Functional tests
        # that need the real tree walk stop this patcher explicitly.
        self._list_processes_patcher = mock.patch(
            "mobly_driver._list_processes", return_value={}
        )
        self._list_processes_patcher.start()
        self.addCleanup(self._list_processes_patcher.stop)

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_run_success(self, mock_popen: Any, *unused_args: Any) -> None:
        """Test case to ensure run succeeds"""
        self.mock_process.wait.return_value = 0
        mock_popen.return_value.__enter__.return_value = self.mock_process

        mobly_driver.run(self.mock_driver, "/py/path", "/test/path")

        self.mock_driver.generate_test_config.assert_called()
        self.mock_driver.teardown.assert_called()

    @parameterized.expand(
        [
            ["invalid_driver", None, "/py/path", "/test/path", 0],
            ["invalid_python_path", mock.Mock(), "", "/test/path", 0],
            ["invalid_test_path", mock.Mock(), "/py/path", "", 0],
            ["invalid_timeout", mock.Mock(), "/py/path", "/test/path", -1],
        ]
    )
    def test_run_invalid_argument_raises_exception(
        self,
        unused_name: str,
        driver: Any,
        python_path: str,
        test_path: str,
        timeout_sec: int,
    ) -> None:
        """Test case to ensure exception raised on invalid args"""
        with self.assertRaises(ValueError):
            mobly_driver.run(
                driver,
                python_path,
                test_path,
                timeout=timedelta(seconds=timeout_sec),
            )

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_run_mobly_test_failure_raises_exception(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Test case to ensure exception raised on test failure"""
        expected_return_code = 42
        self.mock_process.wait.return_value = expected_return_code
        mock_popen.return_value.__enter__.return_value = self.mock_process

        with self.assertRaises(mobly_driver.MoblyTestFailureException) as cm:
            mobly_driver.run(self.mock_driver, "/py/path", "/test/path")
        self.assertEqual(cm.exception.return_code, expected_return_code)

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_run_mobly_test_timeout_exception(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Test case to ensure exception raised on test timeout"""
        mock_popen.return_value.__enter__.return_value = self.mock_process
        self.mock_process.wait.side_effect = [
            subprocess.TimeoutExpired("", 0),  # Main test times out
            # No cleanup period
            subprocess.TimeoutExpired("", 0),  # Final warning 1 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 2 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 3 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 4 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 5 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 6 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 7 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 8 times out
            0,  # Kill wait succeeds
        ]

        with self.assertRaises(mobly_driver.MoblyTestTimeoutException):
            mobly_driver.run(self.mock_driver, "/py/path", "/test/path")
        self.mock_process.kill.assert_called()

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_run_with_cleanup_period_sends_sigterm(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Testcase to ensure SIGTERM is sent when main test times out with cleanup_period set"""
        mock_popen.return_value.__enter__.return_value = self.mock_process
        self.mock_process.wait.side_effect = [
            subprocess.TimeoutExpired("", 0),  # Main test times out
            0,  # Cleanup period succeeds
        ]

        with self.assertRaises(mobly_driver.MoblyTestTimeoutException):
            mobly_driver.run(
                self.mock_driver,
                "/py/path",
                "/test/path",
                timeout=timedelta(seconds=30),
                cleanup_period=timedelta(seconds=10),
            )

        self.mock_process.terminate.assert_called_once()
        self.mock_process.kill.assert_not_called()
        self.mock_driver.teardown.assert_called_once_with(
            timed_out=True,
            test_timeout=timedelta(0),
        )

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_run_with_bo_cleanup_period_sends_sigterm_grace_period_succeeds(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Testcase to ensure SIGTERM is sent when main test times out with cleanup_period set"""
        mock_popen.return_value.__enter__.return_value = self.mock_process
        self.mock_process.wait.side_effect = [
            subprocess.TimeoutExpired("", 0),  # Main test times out
            # No cleanup period
            0,  # Grace period succeeds
        ]

        with self.assertRaises(mobly_driver.MoblyTestTimeoutException):
            mobly_driver.run(
                self.mock_driver,
                "/py/path",
                "/test/path",
                timeout=timedelta(seconds=30),
            )

        self.mock_process.terminate.assert_called_once()
        self.mock_process.kill.assert_not_called()
        self.mock_driver.teardown.assert_called_once_with(
            timed_out=True,
            test_timeout=timedelta(0),
        )

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_run_with_cleanup_period_sends_sigkill(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Testcase to ensure SIGKILL is sent when cleanup period also times out"""
        mock_popen.return_value.__enter__.return_value = self.mock_process
        self.mock_process.wait.side_effect = [
            subprocess.TimeoutExpired("", 0),  # Main test times out
            subprocess.TimeoutExpired("", 0),  # Cleanup period times out
            subprocess.TimeoutExpired("", 0),  # Final warning 1 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 2 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 3 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 4 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 5 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 6 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 7 times out
            subprocess.TimeoutExpired("", 0),  # Final warning 8 times out
            0,  # Kill wait succeeds
        ]

        with self.assertRaises(mobly_driver.MoblyTestTimeoutException):
            mobly_driver.run(
                self.mock_driver,
                "/py/path",
                "/test/path",
                timeout=timedelta(seconds=30),
                cleanup_period=timedelta(seconds=10),
            )

        # It calls terminate for each timeout before the last one
        self.assertEqual(self.mock_process.terminate.call_count, 9)
        self.mock_process.kill.assert_called_once()

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_interrupted_error_also_works(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Testcase to ensure SIGKILL is sent when cleanup period also times out"""
        mock_popen.return_value.__enter__.return_value = self.mock_process
        self.mock_process.wait.side_effect = [
            InterruptedError,  # Main test interrupted
            InterruptedError,  # Cleanup period interrupted
            InterruptedError,  # Final warning 1 interrupted
            InterruptedError,  # Final warning 2 interrupted
            InterruptedError,  # Final warning 3 interrupted
            InterruptedError,  # Final warning 4 interrupted
            InterruptedError,  # Final warning 5 interrupted
            InterruptedError,  # Final warning 6 interrupted
            InterruptedError,  # Final warning 7 interrupted
            InterruptedError,  # Final warning 8 interrupted
            0,  # Kill wait succeeds
        ]

        with self.assertRaises(mobly_driver.MoblyTestTimeoutException):
            mobly_driver.run(
                self.mock_driver,
                "/py/path",
                "/test/path",
                timeout=timedelta(seconds=30),
                cleanup_period=timedelta(seconds=10),
            )

        # It calls terminate for each timeout before the last one
        self.assertEqual(self.mock_process.terminate.call_count, 9)
        self.mock_process.kill.assert_called_once()

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_interrupted_error_grace_period_succeeds_marks_timed_out(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Testcase to ensure teardown receives timed_out=True when interrupted by SIGTERM."""
        mock_popen.return_value.__enter__.return_value = self.mock_process
        self.mock_process.wait.side_effect = [
            InterruptedError,  # Main test interrupted by external SIGTERM
            0,  # Grace period succeeds
        ]

        with self.assertRaises(mobly_driver.MoblyTestTimeoutException):
            mobly_driver.run(
                self.mock_driver,
                "/py/path",
                "/test/path",
            )

        self.mock_process.terminate.assert_called_once()
        self.mock_process.kill.assert_not_called()
        self.mock_driver.teardown.assert_called_once_with(
            timed_out=True,
            test_timeout=None,
        )

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_keyboard_interrupt_triggers_graceful_cleanup(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Testcase to ensure KeyboardInterrupt (SIGINT) triggers graceful SIGTERM cleanup."""
        mock_popen.return_value.__enter__.return_value = self.mock_process
        self.mock_process.wait.side_effect = [
            KeyboardInterrupt,  # Main test interrupted by SIGINT
            0,  # Grace period succeeds
        ]

        with self.assertRaises(mobly_driver.MoblyTestTimeoutException):
            mobly_driver.run(
                self.mock_driver,
                "/py/path",
                "/test/path",
            )

        self.mock_process.terminate.assert_called_once()
        self.mock_process.kill.assert_not_called()
        self.mock_driver.teardown.assert_called_once_with(
            timed_out=True,
            test_timeout=None,
        )

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_keyboard_interrupt_escalates_to_sigkill(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Testcase to ensure repeated KeyboardInterrupt escalates to SIGKILL."""
        mock_popen.return_value.__enter__.return_value = self.mock_process
        self.mock_process.wait.side_effect = [
            KeyboardInterrupt,  # Main test interrupted by SIGINT
            KeyboardInterrupt,  # Cleanup period interrupted
            KeyboardInterrupt,  # Final warning 1 interrupted
            KeyboardInterrupt,  # Final warning 2 interrupted
            KeyboardInterrupt,  # Final warning 3 interrupted
            KeyboardInterrupt,  # Final warning 4 interrupted
            KeyboardInterrupt,  # Final warning 5 interrupted
            KeyboardInterrupt,  # Final warning 6 interrupted
            KeyboardInterrupt,  # Final warning 7 interrupted
            KeyboardInterrupt,  # Final warning 8 interrupted
            0,  # Kill wait succeeds
        ]

        with self.assertRaises(mobly_driver.MoblyTestTimeoutException):
            mobly_driver.run(
                self.mock_driver,
                "/py/path",
                "/test/path",
                timeout=timedelta(seconds=30),
                cleanup_period=timedelta(seconds=10),
            )

        self.assertEqual(self.mock_process.terminate.call_count, 9)
        self.mock_process.kill.assert_called_once()
        self.mock_driver.teardown.assert_called_once_with(
            timed_out=True,
            test_timeout=timedelta(0),
        )

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_keyboard_interrupt_during_terminate_and_kill_still_cleans_up(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Testcase to ensure KeyboardInterrupt during terminate/kill/wait does not escape."""
        mock_popen.return_value.__enter__.return_value = self.mock_process
        self.mock_process.wait.side_effect = [
            KeyboardInterrupt,  # Main test interrupted by SIGINT
            KeyboardInterrupt,  # Kill wait interrupted once
            0,  # Retry kill wait succeeds
        ]
        self.mock_process.terminate.side_effect = [KeyboardInterrupt] * 9
        self.mock_process.kill.side_effect = [KeyboardInterrupt, None, None]

        with self.assertRaises(mobly_driver.MoblyTestTimeoutException):
            mobly_driver.run(
                self.mock_driver,
                "/py/path",
                "/test/path",
                timeout=timedelta(seconds=30),
                cleanup_period=timedelta(seconds=10),
            )

        self.assertEqual(self.mock_process.terminate.call_count, 9)
        self.assertEqual(self.mock_process.kill.call_count, 3)
        self.mock_driver.teardown.assert_called_once_with(
            timed_out=True,
            test_timeout=timedelta(0),
        )

    @parameterized.expand(
        [
            ["normal_exit", 0, None],
            ["failure_exit", 1, mobly_driver.MoblyTestFailureException],
            [
                "keyboard_interrupt",
                [KeyboardInterrupt, 0],
                mobly_driver.MoblyTestTimeoutException,
            ],
        ]
    )
    @mock.patch("builtins.print")
    @mock.patch("mobly_driver._kill_process_tree")
    @mock.patch("subprocess.Popen")
    def test_signal_handlers_ignored_during_cleanup_and_restored(
        self,
        unused_name: str,
        wait_behavior: Any,
        expected_exception: type[BaseException] | None,
        mock_popen: Any,
        mock_kill_tree: Any,
        *unused_args: Any,
    ) -> None:
        """Testcase to ensure SIGTERM/SIGINT are ignored during _kill_process_tree and restored."""
        orig_sigterm = signal.getsignal(signal.SIGTERM)
        orig_sigint = signal.getsignal(signal.SIGINT)
        self.addCleanup(signal.signal, signal.SIGTERM, orig_sigterm)
        self.addCleanup(signal.signal, signal.SIGINT, orig_sigint)

        def custom_sigterm_handler(signum: int, frame: Any) -> None:
            pass

        signal.signal(signal.SIGTERM, custom_sigterm_handler)

        observed_signals: list[tuple[Any, Any]] = []

        def record_signals_during_cleanup(*args: Any, **kwargs: Any) -> None:
            observed_signals.append(
                (
                    signal.getsignal(signal.SIGTERM),
                    signal.getsignal(signal.SIGINT),
                )
            )

        mock_kill_tree.side_effect = record_signals_during_cleanup
        mock_popen.return_value.__enter__.return_value = self.mock_process
        if isinstance(wait_behavior, list):
            self.mock_process.wait.side_effect = wait_behavior
        else:
            self.mock_process.wait.return_value = wait_behavior

        if expected_exception is not None:
            with self.assertRaises(expected_exception):
                mobly_driver.run(self.mock_driver, "/py/path", "/test/path")
        else:
            mobly_driver.run(self.mock_driver, "/py/path", "/test/path")

        self.assertEqual(observed_signals, [(signal.SIG_IGN, signal.SIG_IGN)])
        self.assertIs(signal.getsignal(signal.SIGTERM), custom_sigterm_handler)
        self.assertIs(signal.getsignal(signal.SIGINT), orig_sigint)

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    def test_run_teardown_runs_despite_subprocess_error(
        self, mock_popen: Any, *unused_args: Any
    ) -> None:
        """Test case to ensure teardown always executes"""
        self.mock_process.wait.return_value = 1
        mock_popen.return_value.__enter__.return_value = self.mock_process

        with self.assertRaises(mobly_driver.MoblyTestFailureException):
            mobly_driver.run(self.mock_driver, "/py/path", "/test/path")
        self.mock_driver.teardown.assert_called()

    @parameterized.expand([[True], [False]])
    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    @mock.patch("mobly_driver.NamedTemporaryFile")
    def test_run_passes_params_to_popen(
        self,
        verbose: bool,
        mock_tempfile: Any,
        mock_popen: Any,
        *unused_args: Any,
    ) -> None:
        """Test case to ensure correct params are passed to Popen"""
        tmp_path = "/tmp/path"
        py_path = "/py/path"
        test_path = "/test/path"
        self.mock_tmp.name = tmp_path
        self.mock_process.wait.return_value = 0
        mock_tempfile.return_value.__enter__.return_value = self.mock_tmp
        mock_popen.return_value.__enter__.return_value = self.mock_process

        mobly_driver.run(self.mock_driver, py_path, test_path, verbose=verbose)
        mock_popen.assert_called_once_with(
            [py_path, test_path, "-c", tmp_path] + (["-v"] if verbose else []),
            universal_newlines=mock.ANY,
            env=mock.ANY,
            preexec_fn=mock.ANY,
        )

    @parameterized.expand(
        [
            [True, ["/test/path", "-c", "/tmp/path"]],
            [False, ["/py/path", "/test/path", "-c", "/tmp/path"]],
        ]
    )
    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    @mock.patch("mobly_driver.NamedTemporaryFile")
    def test_run_hermetic(
        self,
        hermetic: bool,
        expected_args: list[str],
        mock_tempfile: Any,
        mock_popen: Any,
        *unused_args: Any,
    ) -> None:
        """Test case to ensure correct params are passed to Popen"""
        self.mock_tmp.name = "/tmp/path"
        self.mock_process.wait.return_value = 0
        mock_tempfile.return_value.__enter__.return_value = self.mock_tmp
        mock_popen.return_value.__enter__.return_value = self.mock_process

        mobly_driver.run(
            self.mock_driver, "/py/path", "/test/path", hermetic=hermetic
        )
        mock_popen.assert_called_once_with(
            expected_args,
            universal_newlines=mock.ANY,
            env=mock.ANY,
            preexec_fn=mock.ANY,
        )

    @mock.patch("builtins.print")
    @mock.patch("subprocess.Popen")
    @mock.patch("mobly_driver.NamedTemporaryFile")
    def test_run_sets_rules_python_extract_root(
        self,
        mock_tempfile: Any,
        mock_popen: Any,
        *unused_args: Any,
    ) -> None:
        """Test case to ensure the test gets a temporary RULES_PYTHON_EXTRACT_ROOT."""
        self.mock_tmp.name = "/tmp/path"
        self.mock_process.wait.return_value = 0
        mock_tempfile.return_value.__enter__.return_value = self.mock_tmp
        extract_root_existed_during_test = []

        def popen(*args: Any, env: dict[str, str], **kwargs: Any) -> Any:
            extract_root_existed_during_test.append(
                os.path.isdir(env["RULES_PYTHON_EXTRACT_ROOT"])
            )
            return mock.DEFAULT

        mock_popen.side_effect = popen
        mock_popen.return_value.__enter__.return_value = self.mock_process

        mobly_driver.run(self.mock_driver, "/py/path", "/test/path")

        extract_root = mock_popen.call_args.kwargs["env"][
            "RULES_PYTHON_EXTRACT_ROOT"
        ]
        self.assertEqual(extract_root_existed_during_test, [True])
        self.assertFalse(os.path.exists(extract_root))

    @mock.patch.object(
        mobly_driver, "_LEFTOVER_PROCESS_GRACE_PERIOD", timedelta(seconds=0)
    )
    @mock.patch("builtins.print")
    @mock.patch("os.kill")
    @mock.patch("mobly_driver._list_processes")
    @mock.patch("subprocess.Popen")
    def test_run_kills_orphaned_descendants_when_test_killed_by_sigkill(
        self,
        mock_popen: Any,
        mock_list_processes: Any,
        mock_kill: Any,
        *unused_args: Any,
    ) -> None:
        """Test case to ensure leftover test descendants are killed even when proc.wait returns -9."""
        self.mock_process.pid = 4242
        self.mock_process.wait.return_value = -9
        mock_popen.return_value.__enter__.return_value = self.mock_process
        me = os.getpid()
        # In container environments (e.g. Swarming nsjail), `me` may be PID 1.
        # Ensure unrelated processes use a parent PID distinct from `me`.
        unrelated_ppid = me + 50000
        # Simulated /proc after the test (4242) died: its adb server (4300)
        # was reparented to us (the subreaper), the adb server has a live
        # child (4301) and a zombie child (4302). 9999 is unrelated.
        mock_list_processes.return_value = {
            me: (unrelated_ppid, "S", "python3"),
            4300: (me, "S", "adb"),
            4301: (4300, "S", "adb"),
            4302: (4300, "Z", "adb"),
            9999: (unrelated_ppid, "S", "bash"),
        }

        with self.assertRaises(mobly_driver.MoblyTestFailureException) as cm:
            mobly_driver.run(self.mock_driver, "/py/path", "/test/path")

        self.assertEqual(cm.exception.return_code, -9)
        # Deepest live descendant first; SIGTERM sent first, then escalated to SIGKILL.
        self.assertEqual(
            mock_kill.call_args_list,
            [
                mock.call(4301, signal.SIGTERM),
                mock.call(4300, signal.SIGTERM),
                mock.call(4301, signal.SIGKILL),
                mock.call(4300, signal.SIGKILL),
            ],
        )

    @mock.patch.object(
        mobly_driver, "_LEFTOVER_PROCESS_GRACE_PERIOD", timedelta(seconds=1)
    )
    @mock.patch("builtins.print")
    @mock.patch("os.kill")
    @mock.patch("mobly_driver._list_processes")
    @mock.patch("subprocess.Popen")
    def test_run_kills_orphaned_descendants_cleanly_on_sigterm(
        self,
        mock_popen: Any,
        mock_list_processes: Any,
        mock_kill: Any,
        *unused_args: Any,
    ) -> None:
        """Test case to ensure leftover test descendants exit cleanly on SIGTERM without SIGKILL."""
        self.mock_process.pid = 4242
        self.mock_process.wait.return_value = -9
        mock_popen.return_value.__enter__.return_value = self.mock_process
        me = os.getpid()
        # In container environments (e.g. Swarming nsjail), `me` may be PID 1.
        # Ensure unrelated processes use a parent PID distinct from `me`.
        unrelated_ppid = me + 50000
        mock_list_processes.return_value = {
            me: (unrelated_ppid, "S", "python3"),
            4300: (me, "S", "adb"),
            4301: (4300, "S", "adb"),
            9999: (unrelated_ppid, "S", "bash"),
        }

        # os.kill(pid, 0) raises ProcessLookupError, simulating processes exiting immediately on SIGTERM.
        def fake_kill(pid: int, sig: int) -> None:
            if sig == 0:
                raise ProcessLookupError

        mock_kill.side_effect = fake_kill

        with self.assertRaises(mobly_driver.MoblyTestFailureException):
            mobly_driver.run(self.mock_driver, "/py/path", "/test/path")

        # Deepest first; SIGTERM sent, checked via kill(pid, 0) which finds them gone, no SIGKILL needed.
        self.assertEqual(
            mock_kill.call_args_list,
            [
                mock.call(4301, signal.SIGTERM),
                mock.call(4300, signal.SIGTERM),
                mock.call(4301, 0),
                mock.call(4300, 0),
            ],
        )

    @mock.patch("builtins.print")
    @mock.patch("os.kill")
    @mock.patch("mobly_driver._list_processes", return_value={})
    @mock.patch("subprocess.Popen")
    def test_run_does_not_kill_anything_when_no_descendants_remain(
        self,
        mock_popen: Any,
        mock_list_processes: Any,
        mock_kill: Any,
        *unused_args: Any,
    ) -> None:
        """Test case to ensure a clean exit does not send any signals."""
        self.mock_process.pid = 4242
        self.mock_process.wait.return_value = 0
        mock_popen.return_value.__enter__.return_value = self.mock_process

        mobly_driver.run(self.mock_driver, "/py/path", "/test/path")

        mock_kill.assert_not_called()

    @mock.patch("mobly_driver._list_processes")
    def test_find_descendants_handles_cycles_safely(
        self, mock_list_processes: Any
    ) -> None:
        """Test case to ensure cyclic parent-child references do not cause infinite loops."""
        mock_list_processes.return_value = {
            200: (100, "S", "child1"),
            300: (200, "S", "child2"),
            100: (300, "S", "root"),
        }
        descendants = mobly_driver._find_descendants(100)
        self.assertIsInstance(descendants, list)

    @mock.patch("mobly_driver._list_processes")
    def test_find_descendants_skips_zombies(
        self, mock_list_processes: Any
    ) -> None:
        """Test case to ensure zombie descendants are skipped."""
        mock_list_processes.return_value = {
            100: (1, "S", "root"),
            200: (100, "Z", "zombie"),
            300: (100, "S", "alive"),
        }
        descendants = mobly_driver._find_descendants(100)
        self.assertEqual(descendants, [(300, "alive")])

    @mock.patch("mobly_driver._LIBC")
    def test_set_child_subreaper_calls_prctl(self, mock_libc: Any) -> None:
        """Test case to ensure prctl is called with PR_SET_CHILD_SUBREAPER on Linux."""
        if sys.platform != "linux":
            self.skipTest("Linux only")
        mock_libc.prctl.return_value = 0
        mobly_driver._set_child_subreaper()
        mock_libc.prctl.assert_called_once_with(36, 1)

    @mock.patch("mobly_driver._LIBC")
    def test_set_pdeathsig_calls_prctl(self, mock_libc: Any) -> None:
        """Test case to ensure prctl is called with PR_SET_PDEATHSIG on Linux."""
        if sys.platform != "linux":
            self.skipTest("Linux only")
        mobly_driver._set_pdeathsig()
        mock_libc.prctl.assert_called_once_with(1, signal.SIGKILL)

    @mock.patch.object(os, "waitpid", autospec=True)
    def test_reap_zombie_children_reaps_only_matching_zombies(
        self, mock_waitpid: Any
    ) -> None:
        """Test that only non-excluded zombie children are reaped."""
        self._list_processes_patcher.stop()
        me = os.getpid()
        unrelated_ppid = me + 50000
        mock_waitpid.side_effect = [(100, 0), (0, 0)]

        with mock.patch.object(
            mobly_driver, "_list_processes", autospec=True
        ) as mock_list_processes:
            mock_list_processes.return_value = {
                100: (me, "Z", "ssh"),
                101: (me, "Z", "mobly"),
                102: (me, "S", "adb"),
                103: (unrelated_ppid, "Z", "other"),
                104: (me, "Z", "ssh2"),
            }
            reaped = mobly_driver._reap_zombie_children(exclude_pid=101)

        self.assertEqual(reaped, 1)
        self.assertEqual(
            mock_waitpid.call_args_list,
            [mock.call(100, os.WNOHANG), mock.call(104, os.WNOHANG)],
        )

    @mock.patch.object(os, "waitpid", autospec=True)
    def test_reap_zombie_children_ignores_child_process_error(
        self,
        mock_waitpid: Any,
    ) -> None:
        """Test that ChildProcessError is ignored when reaping zombies."""
        self._list_processes_patcher.stop()
        me = os.getpid()
        mock_waitpid.side_effect = ChildProcessError("already reaped")

        with mock.patch.object(
            mobly_driver, "_list_processes", autospec=True
        ) as mock_list_processes:
            mock_list_processes.return_value = {100: (me, "Z", "ssh")}
            reaped = mobly_driver._reap_zombie_children(exclude_pid=-1)

        self.assertEqual(reaped, 0)
        mock_waitpid.assert_called_once_with(100, os.WNOHANG)

    @mock.patch.object(mobly_driver, "_ZOMBIE_REAP_INTERVAL_SEC", 0.01)
    @mock.patch.object(builtins, "print", autospec=True)
    @mock.patch.object(mobly_driver._LOGGER, "info", autospec=True)
    @mock.patch.object(mobly_driver, "_reap_zombie_children", autospec=True)
    @mock.patch.object(subprocess, "Popen", autospec=True)
    def test_execute_test_reaps_zombie_grandchildren_and_logs(
        self,
        mock_popen: Any,
        mock_reap: Any,
        mock_info: Any,
        *unused_args: Any,
    ) -> None:
        """Test periodic and final zombie reaping and summary logging."""
        if sys.platform != "linux":
            self.skipTest("Linux only")
        main_thread_id = threading.get_ident()
        reaped_during_wait = threading.Event()
        self.mock_process.pid = 4242

        def reap_side_effect(exclude_pid: int) -> int:
            if threading.get_ident() != main_thread_id:
                if not reaped_during_wait.is_set():
                    reaped_during_wait.set()
                    return 2
                return 0
            return 1

        mock_reap.side_effect = reap_side_effect

        def wait_side_effect(*args: Any, **kwargs: Any) -> int:
            self.assertTrue(
                reaped_during_wait.wait(timeout=2.0),
                "Expected background zombie reaper to run during proc.wait",
            )
            return 0

        self.mock_process.wait.side_effect = wait_side_effect
        mock_popen.return_value.__enter__.return_value = self.mock_process

        mobly_driver.run(self.mock_driver, "/py/path", "/test/path")

        self.assertGreaterEqual(mock_reap.call_count, 2)
        for call in mock_reap.call_args_list:
            self.assertEqual(call, mock.call(exclude_pid=4242))
        mock_info.assert_any_call("Reaped 3 orphaned zombie subprocesses.")

    @mock.patch.object(mobly_driver, "_ZOMBIE_REAP_INTERVAL_SEC", 0.01)
    @mock.patch.object(builtins, "print", autospec=True)
    @mock.patch.object(mobly_driver._LOGGER, "info", autospec=True)
    @mock.patch.object(mobly_driver._LOGGER, "warning", autospec=True)
    @mock.patch.object(mobly_driver, "_reap_zombie_children", autospec=True)
    @mock.patch.object(subprocess, "Popen", autospec=True)
    def test_execute_test_reaper_loop_survives_exceptions(
        self,
        mock_popen: Any,
        mock_reap: Any,
        mock_warning: Any,
        mock_info: Any,
        *unused_args: Any,
    ) -> None:
        """Test that the reaper loop logs errors and keeps running."""
        if sys.platform != "linux":
            self.skipTest("Linux only")
        recovered = threading.Event()
        self.mock_process.pid = 4242
        attempts = 0

        def reap_side_effect(exclude_pid: int) -> int:
            nonlocal attempts
            attempts += 1
            if attempts == 1:
                raise RuntimeError("boom")
            if attempts == 2:
                recovered.set()
            return 0

        mock_reap.side_effect = reap_side_effect

        def wait_side_effect(*args: Any, **kwargs: Any) -> int:
            self.assertTrue(
                recovered.wait(timeout=2.0),
                "Expected reaper loop to continue after an exception",
            )
            return 0

        self.mock_process.wait.side_effect = wait_side_effect
        mock_popen.return_value.__enter__.return_value = self.mock_process

        mobly_driver.run(self.mock_driver, "/py/path", "/test/path")

        mock_warning.assert_any_call("Failed to reap zombie children: boom")
        for call in mock_info.call_args_list:
            self.assertNotIn("Reaped ", str(call))

    @mock.patch.object(builtins, "print", autospec=True)
    @mock.patch.object(mobly_driver, "_kill_process_tree", autospec=True)
    @mock.patch.object(threading.Thread, "join", autospec=True)
    @mock.patch.object(
        threading.Thread,
        "start",
        autospec=True,
        side_effect=RuntimeError("can't start new thread"),
    )
    @mock.patch.object(subprocess, "Popen", autospec=True)
    def test_execute_test_skips_join_if_reaper_start_fails(
        self,
        mock_popen: Any,
        mock_start: Any,
        mock_join: Any,
        mock_kill_tree: Any,
        *unused_args: Any,
    ) -> None:
        """Test that join is skipped and cleanup runs if start() raises."""
        if sys.platform != "linux":
            self.skipTest("Linux only")
        self.mock_process.pid = 4242
        mock_popen.return_value.__enter__.return_value = self.mock_process

        with self.assertRaisesRegex(RuntimeError, "can't start new thread"):
            mobly_driver.run(self.mock_driver, "/py/path", "/test/path")

        mock_start.assert_called_once()
        mock_join.assert_not_called()
        mock_kill_tree.assert_called_once_with(os.getpid(), include_root=False)
