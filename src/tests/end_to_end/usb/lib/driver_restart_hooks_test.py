# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Host unit tests for the driver restart stress test's USB hooks."""

import asyncio
import dataclasses
import itertools
import math
import os
import subprocess
import sys
import threading
import time
import types
import unittest
from typing import Any
from unittest import mock

from mobly import signals
from usb_lib import driver_restart_hooks as hooks
from usb_lib.kernel_memory import KernelMemorySnapshot

# Streams bytes until killed.
_STREAM_FOREVER = (
    "import sys, time\n"
    "while True:\n"
    "    sys.stdout.buffer.write(b' ' * 65536)\n"
    "    sys.stdout.buffer.flush()\n"
    "    time.sleep(0.01)\n"
)
# Exits at once without output, like an SSH connection that stalls and fails.
_NO_OUTPUT = "pass"
# Exits at once, leaving a child that streams to the same pipe, like ffx exiting
# before its ssh child.
_ORPHANED_STREAM = (
    "import subprocess, sys\n"
    f"subprocess.Popen([sys.executable, '-c', {_STREAM_FOREVER!r}])\n"
)
# The same, but the child ignores SIGTERM, like a wedged ssh.
_STUBBORN_STREAM = (
    "import signal\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
    + _STREAM_FOREVER
)
_ORPHANED_STUBBORN_STREAM = (
    "import subprocess, sys\n"
    f"subprocess.Popen([sys.executable, '-c', {_STUBBORN_STREAM!r}])\n"
)


@dataclasses.dataclass(frozen=True)
class _Ctx:
    dut: Any
    phase: str = "usb_phy restart #1"
    iteration: int = 1
    num_iterations: int = 10


class _FakeFfx:
    """Runs each `popen` command as a local Python script."""

    def __init__(self, scripts: list[str]) -> None:
        self._scripts = list(scripts)
        self.procs: list[subprocess.Popen[bytes]] = []
        self.popen_calls: list[tuple[list[str], dict[str, Any]]] = []

    def popen(
        self,
        cmd: list[str],
        config_overrides: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> subprocess.Popen[bytes]:
        self.popen_calls.append((cmd, dict(config_overrides or {})))
        proc: subprocess.Popen[bytes] = subprocess.Popen(
            [sys.executable, "-c", self._scripts.pop(0)], **kwargs
        )
        self.procs.append(proc)
        return proc


class IsPeriodicTest(unittest.TestCase):
    def test_first_last_and_every_n(self) -> None:
        dut = object()
        runs = [
            i
            for i in range(1, 26)
            if hooks._is_periodic(_Ctx(dut, iteration=i, num_iterations=25), 10)
        ]
        self.assertEqual(runs, [1, 10, 20, 25])


class CdcLoadTest(unittest.IsolatedAsyncioTestCase):
    async def test_restarts_while_the_stream_flows(self) -> None:
        ffx = _FakeFfx([_STREAM_FOREVER])
        ctx = _Ctx(types.SimpleNamespace(ffx=ffx))
        load = hooks.CdcLoad(min_bytes=256 * 1024, start_timeout_sec=10)
        with self.assertLogs(hooks._LOGGER, "INFO") as logs:
            async with load.around_restart(ctx):
                # The restart runs here, with the stream flowing.
                self.assertIsNone(ffx.procs[0].poll())
        self.assertIsNotNone(ffx.procs[0].poll(), "the stream should stop")
        self.assertIn("still running, so stopped", "\n".join(logs.output))
        cmd, overrides = ffx.popen_calls[0]
        self.assertEqual(cmd[:2], ["target", "ssh"])
        self.assertEqual(overrides, {"ssh.controlmaster.mode": "none"})

    async def test_stops_the_stream_when_the_restart_fails(self) -> None:
        ffx = _FakeFfx([_STREAM_FOREVER])
        ctx = _Ctx(types.SimpleNamespace(ffx=ffx))
        load = hooks.CdcLoad(min_bytes=1024, start_timeout_sec=10)
        with self.assertRaises(RuntimeError):
            async with load.around_restart(ctx):
                raise RuntimeError("restart failed")
        self.assertIsNotNone(ffx.procs[0].poll())

    async def test_starts_a_second_stream_once(self) -> None:
        ffx = _FakeFfx([_NO_OUTPUT, _STREAM_FOREVER])
        ctx = _Ctx(types.SimpleNamespace(ffx=ffx))
        load = hooks.CdcLoad(min_bytes=1024, start_timeout_sec=5)
        with self.assertLogs(hooks._LOGGER, "WARNING") as logs:
            async with load.around_restart(ctx):
                pass
        self.assertEqual(len(ffx.procs), 2)
        self.assertIn("Starting it again", "\n".join(logs.output))

    async def test_fails_if_neither_stream_flows(self) -> None:
        ffx = _FakeFfx([_NO_OUTPUT, _NO_OUTPUT])
        ctx = _Ctx(types.SimpleNamespace(ffx=ffx))
        load = hooks.CdcLoad(min_bytes=1024, start_timeout_sec=5)
        with self.assertRaises(signals.TestFailure):
            async with load.around_restart(ctx):
                self.fail("must not restart without a flowing stream")
        self.assertEqual(len(ffx.procs), 2)

    async def test_stops_the_stream_if_waiting_fails_otherwise(self) -> None:
        ffx = _FakeFfx([_STREAM_FOREVER])
        ctx = _Ctx(types.SimpleNamespace(ffx=ffx))
        load = hooks.CdcLoad(min_bytes=1024, start_timeout_sec=10)
        with mock.patch.object(
            hooks._CdcStream,
            "wait_until_flowing",
            side_effect=RuntimeError("cancelled"),
        ):
            with self.assertRaises(RuntimeError):
                async with load.around_restart(ctx):
                    self.fail("must not restart without a flowing stream")
        self.assertEqual(
            len(ffx.procs), 1, "only a stream that stalls is retried"
        )
        self.assertIsNotNone(ffx.procs[0].poll(), "the stream should stop")

    async def test_stops_the_stream_if_starting_reader_fails(self) -> None:
        ffx = _FakeFfx([_STREAM_FOREVER])
        ctx = _Ctx(types.SimpleNamespace(ffx=ffx))
        load = hooks.CdcLoad(min_bytes=1024, start_timeout_sec=10)
        real_thread = threading.Thread

        def _fake_thread(*args: Any, **kwargs: Any) -> Any:
            if getattr(kwargs.get("target"), "__name__", None) == "_read":
                thread = mock.Mock()
                thread.start.side_effect = RuntimeError("thread start failed")
                return thread
            return real_thread(*args, **kwargs)

        with mock.patch.object(threading, "Thread", side_effect=_fake_thread):
            with self.assertRaises(RuntimeError):
                async with load.around_restart(ctx):
                    self.fail("must not restart without a flowing stream")
        self.assertEqual(len(ffx.procs), 1)
        self.assertIsNotNone(ffx.procs[0].poll(), "the stream should stop")
        assert ffx.procs[0].stdout is not None
        self.assertTrue(ffx.procs[0].stdout.closed, "stdout should close")

    def test_rejects_bad_args(self) -> None:
        bad_kwargs: list[dict[str, Any]] = [
            {"min_bytes": 0},
            {"min_bytes": -1},
            {"min_bytes": True},
            {"min_bytes": False},
            {"start_timeout_sec": 0},
            {"start_timeout_sec": -1.0},
            {"start_timeout_sec": math.nan},
            {"start_timeout_sec": math.inf},
            {"start_timeout_sec": True},
            {"start_timeout_sec": False},
        ]
        for kwargs in bad_kwargs:
            with self.subTest(kwargs=kwargs):
                with self.assertRaises(ValueError):
                    hooks.CdcLoad(**kwargs)


class CdcStreamTest(unittest.IsolatedAsyncioTestCase):
    async def test_stop_ends_a_child_that_outlives_ffx(self) -> None:
        for script in (_ORPHANED_STREAM, _ORPHANED_STUBBORN_STREAM):
            with self.subTest(
                ignores_sigterm=script is _ORPHANED_STUBBORN_STREAM
            ):
                ffx = _FakeFfx([script])
                stream = hooks._CdcStream(types.SimpleNamespace(ffx=ffx))
                stream.start()
                try:
                    await stream.wait_until_flowing(256 * 1024, timeout_sec=10)
                    self.assertEqual(ffx.procs[0].wait(), 0, "ffx should exit")
                    stream.mark_restart()
                finally:
                    # Even if the test failed, so that the child doesn't
                    # outlive it. It can block for a few seconds, so keep it
                    # off the loop.
                    result = await asyncio.to_thread(stream.stop)
                assert stream._reader is not None
                self.assertFalse(
                    stream._reader.is_alive(), "the reader should end"
                )
                self.assertGreaterEqual(result.bytes_before_restart, 256 * 1024)

    async def test_failure_includes_stderr_tail(self) -> None:
        script = "import sys; sys.stderr.write('ssh: connection refused\\n')"
        ffx = _FakeFfx([script])
        stream = hooks._CdcStream(types.SimpleNamespace(ffx=ffx))
        stream.start()
        try:
            with self.assertRaises(signals.TestFailure) as ctx:
                await stream.wait_until_flowing(1024, timeout_sec=5)
            self.assertIn("ssh: connection refused", ctx.exception.details)
        finally:
            await asyncio.to_thread(stream.stop)
        self.assertIsNone(stream._stderr)

    async def test_wait_until_flowing_rejects_ended_stream(self) -> None:
        stream = hooks._CdcStream(types.SimpleNamespace(ffx=None))
        stream._bytes = 1024
        stream._ended_at = 1.0
        with self.assertRaises(signals.TestFailure):
            await stream.wait_until_flowing(1024, timeout_sec=1.0)

    async def test_wait_until_flowing_accepts_bytes_at_deadline(self) -> None:
        stream = hooks._CdcStream(types.SimpleNamespace(ffx=None))

        async def _fake_sleep(_: float) -> None:
            stream._bytes = 1024

        with (
            mock.patch.object(time, "monotonic", side_effect=[0.0, 0.0, 10.0]),
            mock.patch.object(asyncio, "sleep", side_effect=_fake_sleep),
        ):
            await stream.wait_until_flowing(1024, timeout_sec=1.0)

    async def test_stop_skips_killpg_when_reaped_and_reader_exited(
        self,
    ) -> None:
        ffx = _FakeFfx([_NO_OUTPUT])
        stream = hooks._CdcStream(types.SimpleNamespace(ffx=ffx))
        stream.start()
        try:
            self.assertEqual(ffx.procs[0].wait(), 0)
            assert stream._reader is not None
            stream._reader.join(timeout=5)
            self.assertFalse(stream._reader.is_alive())
            with mock.patch.object(os, "killpg") as killpg:
                await asyncio.to_thread(stream.stop)
            killpg.assert_not_called()
        finally:
            await asyncio.to_thread(stream.stop)


class UsbHealthChecksTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        self.dut = object()
        self.ssh = self._patch("_ssh", side_effect=self._echo)
        self.check_cdc_traffic = self._patch("check_cdc_traffic")
        self.find_dut_diag_problems = self._patch(
            "find_dut_diag_problems", return_value=([], "diag output")
        )
        self.collect_dwc3_irq_metrics = self._patch(
            "collect_dwc3_irq_metrics",
            side_effect=[
                {"dwc3": mock.sentinel.dwc3_before},
                {"dwc3": mock.sentinel.dwc3_after},
            ],
        )
        self.take_irq_storm_snapshot = self._patch(
            "take_irq_storm_snapshot",
            side_effect=itertools.cycle(["irq-before", "irq-after"]),
        )
        self.assert_no_irq_storm = self._patch("assert_no_irq_storm")
        self.assert_no_dwc3_storm = self._patch(
            "assert_no_dwc3_unhandled_irq_storm"
        )

    def _patch(self, name: str, **kwargs: Any) -> Any:
        patcher = mock.patch.object(hooks, name, autospec=True, **kwargs)
        self.addCleanup(patcher.stop)
        return patcher.start()

    @staticmethod
    def _echo(dut: Any, command: str) -> str:
        return command.removeprefix("echo ") + "\n"

    async def _restart(self, checks: hooks.UsbHealthChecks, ctx: _Ctx) -> None:
        async with checks.around_restart(ctx):
            pass
        await checks.after_restart(ctx)

    async def test_echo_only_between_periodic_restarts(self) -> None:
        checks = hooks.UsbHealthChecks(every_n=10, check_irq_storm=False)
        await self._restart(checks, _Ctx(self.dut, iteration=3))
        self.ssh.assert_called_once_with(self.dut, "echo driver_restart_3")
        for slower_check in (
            self.check_cdc_traffic,
            self.find_dut_diag_problems,
            self.collect_dwc3_irq_metrics,
            self.take_irq_storm_snapshot,
            self.assert_no_irq_storm,
            self.assert_no_dwc3_storm,
        ):
            slower_check.assert_not_called()

    async def test_irq_storm_check_between_periodic_restarts(self) -> None:
        checks = hooks.UsbHealthChecks(every_n=10)
        ctx = _Ctx(self.dut, iteration=3)
        async with checks.around_restart(ctx):
            self.take_irq_storm_snapshot.assert_called_once_with(self.dut)

        # Checked before the echo adds load.
        def _assert_ssh_not_called(*_args: object, **_kwargs: object):
            self.ssh.assert_not_called()

        self.assert_no_irq_storm.side_effect = _assert_ssh_not_called
        await checks.after_restart(ctx)

        self.assert_no_irq_storm.assert_called_once_with(
            "irq-before", "irq-after", phase=ctx.phase
        )
        self.ssh.assert_called_once_with(self.dut, "echo driver_restart_3")
        for slower_check in (
            self.check_cdc_traffic,
            self.find_dut_diag_problems,
            self.collect_dwc3_irq_metrics,
            self.assert_no_dwc3_storm,
        ):
            slower_check.assert_not_called()

    async def test_irq_storm_fails(self) -> None:
        self.assert_no_irq_storm.side_effect = signals.TestFailure("IRQ storm")
        checks = hooks.UsbHealthChecks(every_n=10)
        with self.assertRaisesRegex(signals.TestFailure, "IRQ storm"):
            await self._restart(checks, _Ctx(self.dut, iteration=3))
        self.ssh.assert_not_called()

    async def test_irq_snapshot_timeout_says_which(self) -> None:
        async def _hang(dut: Any) -> None:
            await asyncio.sleep(60)

        self.take_irq_storm_snapshot.side_effect = _hang
        checks = hooks.UsbHealthChecks(every_n=10)
        with mock.patch.object(hooks, "_COMMAND_TIMEOUT_SEC", 0.01):
            with self.assertRaisesRegex(
                signals.TestFailure,
                r"IRQ storm snapshot before usb_phy restart #3 timed out",
            ):
                await self._restart(
                    checks,
                    _Ctx(self.dut, iteration=3, phase="usb_phy restart #3"),
                )

    async def test_irq_snapshot_timeout_after_the_restart(self) -> None:
        snapshots = 0

        async def _hang_after(dut: Any) -> str:
            nonlocal snapshots
            snapshots += 1
            if snapshots > 1:
                await asyncio.sleep(60)
            return "irq-before"

        self.take_irq_storm_snapshot.side_effect = _hang_after
        checks = hooks.UsbHealthChecks(every_n=10)
        with mock.patch.object(hooks, "_COMMAND_TIMEOUT_SEC", 0.01):
            with self.assertRaisesRegex(
                signals.TestFailure,
                r"IRQ storm snapshot after usb_phy restart #3 timed out",
            ):
                await self._restart(
                    checks,
                    _Ctx(self.dut, iteration=3, phase="usb_phy restart #3"),
                )

    async def test_other_timeouts_pass_through(self) -> None:
        self.take_irq_storm_snapshot.side_effect = TimeoutError("socket")
        checks = hooks.UsbHealthChecks(every_n=10)
        with self.assertRaisesRegex(TimeoutError, "socket"):
            await self._restart(checks, _Ctx(self.dut, iteration=3))

    async def test_restart_after_a_periodic_one_only_echoes(self) -> None:
        checks = hooks.UsbHealthChecks(every_n=10)
        await self._restart(checks, _Ctx(self.dut, iteration=1))
        await self._restart(checks, _Ctx(self.dut, iteration=3))
        for slower_check in (
            self.check_cdc_traffic,
            self.find_dut_diag_problems,
            self.assert_no_dwc3_storm,
        ):
            slower_check.assert_called_once()
        self.assertEqual(self.collect_dwc3_irq_metrics.call_count, 2)
        # Both restarts check for IRQ storms.
        self.assertEqual(self.take_irq_storm_snapshot.await_count, 4)
        self.assertEqual(self.assert_no_irq_storm.call_count, 2)

    async def test_periodic_restart_without_irq_storm_check(self) -> None:
        checks = hooks.UsbHealthChecks(every_n=10, check_irq_storm=False)
        ctx = _Ctx(self.dut, iteration=10)
        await self._restart(checks, ctx)
        # The DWC3 check still takes its two snapshots.
        self.assertEqual(self.take_irq_storm_snapshot.await_count, 2)
        self.assert_no_irq_storm.assert_not_called()
        self.assert_no_dwc3_storm.assert_called_once_with(
            {"dwc3": mock.sentinel.dwc3_before},
            {"dwc3": mock.sentinel.dwc3_after},
            before_irq_snapshot="irq-before",
            after_irq_snapshot="irq-after",
            phase=ctx.phase,
        )

    async def test_periodic_restart_runs_the_slower_checks(self) -> None:
        checks = hooks.UsbHealthChecks(every_n=10, transfer_size_bytes=100)
        ctx = _Ctx(self.dut, iteration=10)
        async with checks.around_restart(ctx):
            # The restart runs here, once DWC3's counters and the driver
            # dispatcher counts are read.
            self.collect_dwc3_irq_metrics.assert_called_once()
            self.take_irq_storm_snapshot.assert_called_once()

        # The after snapshot is taken before the transfer adds load.
        def _assert_two_snapshots(*_args: object, **_kwargs: object):
            self.assertEqual(self.take_irq_storm_snapshot.await_count, 2)

        self.check_cdc_traffic.side_effect = _assert_two_snapshots
        await checks.after_restart(ctx)

        # One snapshot before the restart and one right after it, which both
        # checks share.
        self.assertEqual(self.take_irq_storm_snapshot.await_count, 2)
        self.assert_no_irq_storm.assert_called_once_with(
            "irq-before", "irq-after", phase=ctx.phase
        )
        timeout_sec = hooks._COMMAND_TIMEOUT_SEC
        self.check_cdc_traffic.assert_called_once_with(
            self.dut, size_bytes=100, timeout_sec=timeout_sec, phase=ctx.phase
        )
        self.find_dut_diag_problems.assert_called_once_with(
            self.dut, over_ffx=True, timeout_sec=timeout_sec
        )
        self.assertEqual(
            self.collect_dwc3_irq_metrics.call_args_list,
            [mock.call(self.dut, timeout_sec=timeout_sec)] * 2,
        )
        self.assert_no_dwc3_storm.assert_called_once_with(
            {"dwc3": mock.sentinel.dwc3_before},
            {"dwc3": mock.sentinel.dwc3_after},
            before_irq_snapshot="irq-before",
            after_irq_snapshot="irq-after",
            phase=ctx.phase,
        )

    async def test_wrong_echo_fails(self) -> None:
        self.ssh.side_effect = None
        self.ssh.return_value = "garbled\n"
        checks = hooks.UsbHealthChecks(every_n=10)
        with self.assertRaisesRegex(
            signals.TestFailure, "Unexpected SSH echo output: 'garbled"
        ):
            await self._restart(checks, _Ctx(self.dut, iteration=10))
        self.check_cdc_traffic.assert_not_called()

    async def test_diag_problem_fails(self) -> None:
        self.find_dut_diag_problems.return_value = (
            ["endpoint-0x02 is stalled"],
            "diag output",
        )
        checks = hooks.UsbHealthChecks(every_n=10)
        with self.assertRaisesRegex(
            signals.TestFailure, "endpoint-0x02 is stalled"
        ):
            await self._restart(checks, _Ctx(self.dut, iteration=1))
        self.assert_no_dwc3_storm.assert_not_called()

    def test_rejects_bad_args(self) -> None:
        bad_kwargs: list[dict[str, Any]] = [
            {"every_n": 0},
            {"every_n": True},
            {"every_n": 2.5},
            {"transfer_size_bytes": 1},
            {"transfer_size_bytes": True},
            {"transfer_size_bytes": 1024.0},
            {"check_irq_storm": "true"},
            {"check_irq_storm": 1},
        ]
        for kwargs in bad_kwargs:
            with self.subTest(kwargs=kwargs):
                with self.assertRaises(ValueError):
                    hooks.UsbHealthChecks(**kwargs)


def _memory(used: int) -> KernelMemorySnapshot:
    return KernelMemorySnapshot(
        total_bytes=10_000_000,
        free_bytes=10_000_000 - used,
        vmo_bytes=0,
        ipc_bytes=0,
        other_bytes=0,
    )


class KernelMemoryGrowthTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        self.used = 1_000_000
        self.growth = 1000
        patcher = mock.patch.object(
            hooks,
            "take_kernel_memory_snapshot",
            autospec=True,
            side_effect=self._take_snapshot,
        )
        self.addCleanup(patcher.stop)
        patcher.start()

    def _take_snapshot(self, dut: Any) -> KernelMemorySnapshot:
        snapshot = _memory(self.used)
        self.used += self.growth
        return snapshot

    async def _run(
        self, hook: hooks.KernelMemoryGrowth, num_iterations: int = 5
    ) -> None:
        dut = object()
        await hook.setup_class(dut)
        for i in range(1, num_iterations + 1):
            await hook.after_restart(
                _Ctx(dut, iteration=i, num_iterations=num_iterations)
            )
        await hook.teardown_class(dut)

    async def test_slow_growth_passes(self) -> None:
        await self._run(
            hooks.KernelMemoryGrowth(
                every_n=1, max_growth_bytes_per_restart=4096
            )
        )

    async def test_fast_growth_fails_at_the_end(self) -> None:
        self.growth = 10_000
        with self.assertRaisesRegex(
            signals.TestFailure,
            "grew 10000 bytes .* over the limit of 4096 bytes per restart",
        ):
            await self._run(
                hooks.KernelMemoryGrowth(
                    every_n=1, max_growth_bytes_per_restart=4096
                )
            )

    async def test_unlimited_growth_only_reports(self) -> None:
        self.growth = 10_000
        with self.assertLogs(hooks._LOGGER, "INFO") as logs:
            await self._run(hooks.KernelMemoryGrowth(every_n=1))
        summary = logs.output[-1]
        self.assertIn("grew 10000 bytes (0.01 MiB) per restart", summary)
        self.assertIn("(0, 1000000), (1, 1010000)", summary)

    async def test_samples_only_periodic_restarts(self) -> None:
        hook = hooks.KernelMemoryGrowth(every_n=3)
        await self._run(hook, num_iterations=7)
        # Before the first restart, the first and last, and every third.
        self.assertEqual([n for n, _ in hook._samples], [0, 1, 3, 6, 7])

    async def test_teardown_needs_two_samples(self) -> None:
        dut = object()
        hook = hooks.KernelMemoryGrowth(max_growth_bytes_per_restart=0)
        with self.assertNoLogs(hooks._LOGGER, "INFO"):
            await hook.teardown_class(dut)
            await hook.setup_class(dut)
            await hook.teardown_class(dut)

    def test_rejects_bad_args(self) -> None:
        bad_kwargs: list[dict[str, Any]] = [
            {"every_n": 0},
            {"every_n": -1},
            {"every_n": True},
            {"every_n": 2.5},
            {"every_n": "10"},
            {"max_growth_bytes_per_restart": -1},
            {"max_growth_bytes_per_restart": True},
            {"max_growth_bytes_per_restart": math.nan},
            {"max_growth_bytes_per_restart": math.inf},
            {"max_growth_bytes_per_restart": "4096"},
        ]
        for kwargs in bad_kwargs:
            with self.subTest(kwargs=kwargs):
                with self.assertRaises(ValueError):
                    hooks.KernelMemoryGrowth(**kwargs)


if __name__ == "__main__":
    unittest.main()
