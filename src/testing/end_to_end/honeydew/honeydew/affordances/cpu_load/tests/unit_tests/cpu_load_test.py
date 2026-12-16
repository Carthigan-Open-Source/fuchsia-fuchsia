# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for CpuLoad affordance."""

import io
import json
import subprocess
import typing
import unittest
from typing import Any
from unittest import mock

from honeydew import errors
from honeydew.affordances.cpu_load import cpu_load
from honeydew.affordances.cpu_load import errors as cpu_load_errors
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_interface
from honeydew.transports.ffx import types as ffx_types

# pylint: disable=protected-access

_STARTED_COMPONENT_JSON = json.dumps({"resolved": {"started": {"runtime": {}}}})
_LOADGEN_LS_OUTPUT = "-    12304 /boot/bin/loadgen\n"


def _configure_supported_ffx(ffx_mock: mock.Mock) -> None:
    ffx_mock.run.side_effect = [_STARTED_COMPONENT_JSON, _LOADGEN_LS_OUTPUT]


class CpuLoadTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for `CpuLoad` affordance."""

    def setUp(self) -> None:
        super().setUp()
        self.ffx = mock.create_autospec(
            ffx_interface.FFX, instance=True, spec_set=True
        )
        _configure_supported_ffx(self.ffx)
        self.cpu_load = cpu_load.CpuLoad(
            device_name="fuchsia-test-device",
            ffx=self.ffx,
        )
        self.ffx.run.side_effect = None
        self.ffx.run.reset_mock()

    def _fake_proc(
        self,
        *,
        early_rc: int | None = None,
        returncode: int = 0,
    ) -> mock.MagicMock:
        proc = typing.cast(
            mock.MagicMock,
            mock.create_autospec(subprocess.Popen, instance=True),
        )
        proc.stdin = mock.create_autospec(
            io.BufferedWriter, instance=True, spec_set=True
        )
        proc.poll.return_value = early_rc
        proc.returncode = returncode
        return proc

    async def test_starts_and_stops_cleanly(self) -> None:
        """Verifies `run` spawns loadgen, writes newline, and runs killall."""
        proc = self._fake_proc()
        self.ffx.popen.return_value = proc

        async with self.cpu_load.run(threads=4):
            self.ffx.popen.assert_called_once_with(
                [
                    "component",
                    "explore",
                    "-l",
                    "namespace",
                    cpu_load._CONSOLE_LAUNCHER_MONIKER,
                    "-c",
                    "/boot/bin/loadgen 4 100 100 0.01 0.01 >/dev/null",
                ],
                text=False,
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=mock.ANY,
            )
            stderr_arg = self.ffx.popen.call_args.kwargs["stderr"]
            self.assertTrue(hasattr(stderr_arg, "fileno"))

        proc.stdin.write.assert_called_once_with(b"\n")
        proc.stdin.flush.assert_called_once_with()
        proc.stdin.close.assert_called_once_with()
        proc.wait.assert_called_once_with(timeout=cpu_load._STOP_TIMEOUT_S)
        proc.terminate.assert_not_called()
        self.ffx.run.assert_called_once_with(
            [
                "component",
                "explore",
                "-l",
                "namespace",
                cpu_load._CONSOLE_LAUNCHER_MONIKER,
                "-c",
                "/boot/bin/killall loadgen",
            ],
            timeout=cpu_load._KILLALL_TIMEOUT_S,
            machine=ffx_types.MachineFormat.RAW,
            log_output=False,
            log_status_on_failure=False,
        )

    async def test_terminates_then_kills_on_timeout(self) -> None:
        """Verifies `run` escalates wait -> terminate -> kill and checks killall."""
        cases: tuple[tuple[str, Any, bool], ...] = (
            ("killall_succeeds", None, False),
            (
                "killall_no_tasks_found",
                ffx_errors.FfxCommandError("no tasks found"),
                False,
            ),
            (
                "killall_fails",
                ffx_errors.FfxCommandError("killall failed"),
                True,
            ),
        )
        for scenario, killall_side_effect, expect_error in cases:
            with self.subTest(scenario=scenario):
                proc = self._fake_proc()
                proc.wait.side_effect = (
                    subprocess.TimeoutExpired("ffx", 5),
                    subprocess.TimeoutExpired("ffx", 5),
                    0,
                )
                self.ffx.popen.side_effect = None
                self.ffx.popen.return_value = proc
                self.ffx.run.reset_mock()
                self.ffx.run.side_effect = killall_side_effect

                with self.assertLogs(cpu_load._LOGGER, level="WARNING") as logs:
                    if expect_error:
                        with self.assertRaisesRegex(
                            cpu_load_errors.CpuLoadError,
                            "failed to confirm loadgen stopped",
                        ):
                            async with self.cpu_load.run():
                                pass
                    else:
                        async with self.cpu_load.run():
                            pass

                proc.terminate.assert_called_once_with()
                proc.kill.assert_called_once_with()
                self.assertEqual(proc.wait.call_count, 3)
                self.assertTrue(
                    any(
                        "terminating ffx explore" in line
                        for line in logs.output
                    ),
                    logs.output,
                )

    async def test_raises_and_warns_on_early_or_nonzero_exit(
        self,
    ) -> None:
        """Verifies early/non-zero loadgen exits raise and clean killall stays debug."""
        with self.subTest(scenario="early_exit"):
            early = self._fake_proc(early_rc=1)

            def _spawn_early(*_args: Any, **kwargs: Any) -> mock.MagicMock:
                kwargs["stderr"].write(b"missing component")
                return early

            self.ffx.popen.side_effect = _spawn_early
            self.ffx.run.reset_mock()
            self.ffx.run.side_effect = None
            with self.assertLogs(cpu_load._LOGGER, level="WARNING") as logs:
                with self.assertRaisesRegex(
                    cpu_load_errors.CpuLoadError, "missing component"
                ):
                    async with self.cpu_load.run():
                        pass
            early.stdin.write.assert_not_called()
            self.assertTrue(
                any("missing component" in line for line in logs.output),
                logs.output,
            )
            self.ffx.run.assert_called_once()

        with self.subTest(scenario="clean_exit_ignores_killall_miss"):
            clean = self._fake_proc()
            self.ffx.popen.side_effect = None
            self.ffx.popen.return_value = clean
            self.ffx.run.side_effect = ffx_errors.FfxCommandError(
                "no tasks found"
            )
            with self.assertLogs(cpu_load._LOGGER, level="DEBUG") as logs:
                async with self.cpu_load.run():
                    pass
            self.assertFalse(
                any("WARNING" in record.levelname for record in logs.records),
                logs.output,
            )

        with self.subTest(scenario="nonzero_exit_warns_and_raises"):
            # Graceful wait returning a non-zero exit code raises CpuLoadError,
            # warns with stderr, and logs killall failure at WARNING.
            nonzero = self._fake_proc(returncode=2)

            def _spawn_nonzero(*_args: Any, **kwargs: Any) -> mock.MagicMock:
                kwargs["stderr"].write(b"loadgen failed")
                return nonzero

            self.ffx.popen.side_effect = _spawn_nonzero
            self.ffx.run.side_effect = ffx_errors.FfxCommandError(
                "killall failed"
            )
            with self.assertLogs(cpu_load._LOGGER, level="WARNING") as logs:
                with self.assertRaisesRegex(
                    cpu_load_errors.CpuLoadError, "loadgen failed"
                ):
                    async with self.cpu_load.run():
                        pass
            self.assertTrue(
                any(
                    "2" in line and "loadgen failed" in line
                    for line in logs.output
                ),
                logs.output,
            )
            self.assertTrue(
                any("ungraceful stop" in line for line in logs.output),
                logs.output,
            )

    async def test_body_exception_cleans_up_and_preserves_error(self) -> None:
        """Verifies body exceptions trigger cleanup and stay unmasked."""
        for scenario, proc in (
            ("healthy_proc", self._fake_proc()),
            ("early_exit_proc", self._fake_proc(early_rc=1)),
        ):
            with self.subTest(scenario=scenario):
                self.ffx.popen.reset_mock()
                self.ffx.run.reset_mock()
                self.ffx.popen.return_value = proc
                with self.assertRaisesRegex(RuntimeError, "caller boom"):
                    async with self.cpu_load.run():
                        raise RuntimeError("caller boom")
                proc.poll.assert_called_once_with()
                self.ffx.run.assert_called_once()

    async def test_popen_error_raises_cpu_load_error(self) -> None:
        """Verifies spawn errors wrap in `CpuLoadError` without `killall`."""
        for err in (
            ffx_errors.FfxCommandError("ffx missing"),
            OSError("spawn failed"),
        ):
            with self.subTest(error=type(err).__name__):
                self.ffx.run.reset_mock()
                self.ffx.popen.side_effect = err
                with self.assertRaisesRegex(
                    cpu_load_errors.CpuLoadError, str(err)
                ):
                    async with self.cpu_load.run():
                        self.fail("entered after popen error")
                self.ffx.run.assert_not_called()

    async def test_rejects_non_positive_threads(self) -> None:
        """Verifies `run` rejects `threads <= 0` before running ffx."""
        with self.assertRaises(ValueError):
            async with self.cpu_load.run(threads=0):
                self.fail("entered with 0 threads")
        self.ffx.popen.assert_not_called()

    def test_verify_supported_checks_console_launcher_and_loadgen(self) -> None:
        """Verifies `verify_supported` checks component running and loadgen binary."""
        ffx = mock.create_autospec(
            ffx_interface.FFX, instance=True, spec_set=True
        )
        _configure_supported_ffx(ffx)

        cpu_load.CpuLoad(device_name="fuchsia-test-device", ffx=ffx)

        ffx.run.assert_has_calls(
            [
                mock.call(
                    ["component", "show", cpu_load._CONSOLE_LAUNCHER_MONIKER],
                    timeout=cpu_load._VERIFY_TIMEOUT_S,
                    machine=ffx_types.MachineFormat.JSON,
                    log_output=False,
                    log_status_on_failure=False,
                ),
                mock.call(
                    [
                        "component",
                        "explore",
                        "-l",
                        "namespace",
                        cpu_load._CONSOLE_LAUNCHER_MONIKER,
                        "-c",
                        "ls /boot/bin/loadgen",
                    ],
                    timeout=cpu_load._VERIFY_TIMEOUT_S,
                    machine=ffx_types.MachineFormat.RAW,
                    log_output=False,
                    log_status_on_failure=False,
                ),
            ]
        )

    def test_verify_supported_raises_not_supported_when_console_launcher_unavailable_or_stopped(
        self,
    ) -> None:
        """Verifies `verify_supported` raises `NotSupportedError` when launcher is missing or stopped."""
        cases: tuple[tuple[str, Any], ...] = (
            ("missing_component", ffx_errors.FfxCommandError("not found")),
            ("non_dict_json", json.dumps([1, 2])),
            ("resolved_none", json.dumps({"resolved": None})),
            ("started_none", json.dumps({"resolved": {"started": None}})),
        )
        for scenario, run_result in cases:
            with self.subTest(scenario=scenario):
                ffx = mock.create_autospec(
                    ffx_interface.FFX, instance=True, spec_set=True
                )
                if isinstance(run_result, Exception):
                    ffx.run.side_effect = run_result
                else:
                    ffx.run.return_value = run_result
                with self.assertRaises(errors.NotSupportedError):
                    cpu_load.CpuLoad(device_name="fuchsia-test-device", ffx=ffx)
                ffx.run.assert_called_once()

    def test_verify_supported_raises_cpu_load_error_on_invalid_json(
        self,
    ) -> None:
        """Verifies `verify_supported` raises `CpuLoadError` on malformed `component show` JSON."""
        ffx = mock.create_autospec(
            ffx_interface.FFX, instance=True, spec_set=True
        )
        ffx.run.return_value = "{not json"

        with self.assertRaises(cpu_load_errors.CpuLoadError):
            cpu_load.CpuLoad(device_name="fuchsia-test-device", ffx=ffx)
        ffx.run.assert_called_once()

    def test_verify_supported_raises_not_supported_when_loadgen_missing(
        self,
    ) -> None:
        """Verifies `verify_supported` raises `NotSupportedError` when loadgen is absent."""
        ffx = mock.create_autospec(
            ffx_interface.FFX, instance=True, spec_set=True
        )
        ffx.run.side_effect = [
            _STARTED_COMPONENT_JSON,
            ffx_errors.FfxCommandError("cannot stat '/boot/bin/loadgen'"),
        ]

        with self.assertRaises(errors.NotSupportedError):
            cpu_load.CpuLoad(device_name="fuchsia-test-device", ffx=ffx)
        self.assertEqual(ffx.run.call_count, 2)

    def test_verify_supported_propagates_transport_errors(self) -> None:
        """Verifies `verify_supported` propagates device connection and timeout errors."""
        for err in (
            errors.DeviceNotConnectedError("disconnected"),
            ffx_errors.FfxTimeoutError("timed out"),
        ):
            with self.subTest(error=type(err).__name__):
                ffx = mock.create_autospec(
                    ffx_interface.FFX, instance=True, spec_set=True
                )
                ffx.run.side_effect = err
                with self.assertRaises(type(err)):
                    cpu_load.CpuLoad(device_name="fuchsia-test-device", ffx=ffx)


if __name__ == "__main__":
    unittest.main()
