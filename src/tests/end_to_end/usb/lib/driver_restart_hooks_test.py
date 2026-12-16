# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Host unit tests for the driver restart stress test's USB hooks."""

import asyncio
import dataclasses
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


if __name__ == "__main__":
    unittest.main()
