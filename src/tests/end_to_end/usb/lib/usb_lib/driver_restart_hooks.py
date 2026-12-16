# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""USB hooks for the driver restart stress test.

The vendor driver restart stress test restarts a group of drivers over and
over. A group's JSON5 config can name hooks, by import path, that add load or
checks to each restart. The test calls whichever of these methods a hook has:

- `async setup_class(dut)`: once, before the first restart.
- `around_restart(ctx)`: an async context manager. The test enters it just
  before each restart and exits it once the restarted driver is back, or
  once the restart failed, so that a hook can run something during the
  restart and always stop it.
- `async after_restart(ctx)`: after each restart, once every driver is back.
- `async teardown_class(dut)`: once, after the last restart.

`ctx` has `dut`, `phase` (a label for logs, e.g. "usb_phy restart #3"),
`iteration` (from 1) and `num_iterations`. A hook fails a restart by raising,
e.g. with `mobly.asserts`. Hooks are configured per group, e.g.:

    hooks: [
        { hook: "usb_lib.driver_restart_hooks:CdcLoad" },
    ]

These hooks need SSH over CDC networking.
"""

import asyncio
import contextlib
import dataclasses
import logging
import math
import os
import signal
import subprocess
import tempfile
import threading
import time
from collections.abc import AsyncIterator
from typing import IO, Any, Protocol

from mobly import asserts, signals

from .kernel_memory import (
    KernelMemorySnapshot,
    take_kernel_memory_snapshot,
    used_bytes_growth_per_cycle,
)

_LOGGER: logging.Logger = logging.getLogger(__name__)


class RestartContext(Protocol):
    """What the test tells a hook about a restart; see the module docstring."""

    @property
    def dut(self) -> Any:
        ...

    @property
    def phase(self) -> str:
        ...

    @property
    def iteration(self) -> int:
        ...

    @property
    def num_iterations(self) -> int:
        ...


def _check_int(name: str, value: object, minimum: int) -> int:
    """Returns `value` if it's an integer of at least `minimum`, else raises.

    Hook args come from JSON5, so this also rejects floats, and bools, which
    would pass as 0 and 1.
    """
    if isinstance(value, bool) or not isinstance(value, int) or value < minimum:
        raise ValueError(
            f"{name} must be an integer of {minimum} or more, not {value!r}."
        )
    return value


def _mib(num_bytes: float) -> str:
    return f"{num_bytes / (1024 * 1024):.2f} MiB"


def _is_periodic(ctx: RestartContext, every_n: int) -> bool:
    """Whether a check that runs every `every_n` restarts runs in this one.

    The first and last restarts always run it, so that a check that can't run
    at all fails early, and the end state is checked.
    """
    return ctx.iteration in (1, ctx.num_iterations) or (
        ctx.iteration % every_n == 0
    )


@dataclasses.dataclass(frozen=True)
class _CdcLoadResult:
    """What a CDC stream did around a restart."""

    bytes_before_restart: int
    bytes_after_restart: int
    # Seconds from the restart until the stream ended on its own, or None if
    # it was still running when stopped.
    ended_after_restart_sec: float | None


class _CdcStream:
    """Streams data from the device over SSH, i.e. over CDC Bulk IN.

    The device prints 1 MiB of spaces at a time, up to 2 GiB, so that the
    stream lasts well past the restart but still ends if nothing stops it.
    """

    _STREAM_CMD: str = (
        'i=0; while [ "$i" -lt 2048 ]; do '
        'printf "%1048576s" ""; i=$((i+1)); done'
    )
    # How much of the end of ffx's and ssh's stderr failures include.
    _STDERR_TAIL_BYTES: int = 512

    def __init__(self, dut: Any) -> None:
        self._dut = dut
        self._proc: subprocess.Popen[bytes] | None = None
        self._reader: threading.Thread | None = None
        # ffx's and ssh's stderr. A file rather than a pipe, so that nothing
        # has to drain it.
        self._stderr: IO[bytes] | None = None
        self._lock = threading.Lock()
        self._bytes = 0
        self._ended_at: float | None = None
        self._bytes_at_restart = 0
        self._restart_at: float | None = None

    def start(self) -> None:
        """Starts the stream. Call stop() afterwards, even if this raises."""
        self._stderr = tempfile.TemporaryFile()
        self._proc = self._dut.ffx.popen(
            ["target", "ssh", self._STREAM_CMD],
            # A shared SSH connection could outlive the USB link and wedge
            # later SSH commands. Ffx.popen() sets this by default; say it
            # anyway, since this hook depends on it.
            config_overrides={"ssh.controlmaster.mode": "none"},
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=self._stderr,
            text=False,
            # `ffx target ssh` runs ssh as a child process, which holds the
            # pipe open. Its own process group lets stop() end both.
            start_new_session=True,
        )
        reader = threading.Thread(target=self._read, daemon=True)
        reader.start()
        # Only once it started: stop() can't join a thread that never did.
        self._reader = reader

    def _read(self) -> None:
        assert self._proc is not None and self._proc.stdout is not None
        fd = self._proc.stdout.fileno()
        while True:
            try:
                chunk = os.read(fd, 1 << 16)
            except OSError:
                break
            if not chunk:
                break
            with self._lock:
                self._bytes += len(chunk)
        with self._lock:
            self._ended_at = time.monotonic()

    async def wait_until_flowing(
        self, min_bytes: int, timeout_sec: float
    ) -> None:
        """Waits until the stream has carried `min_bytes` and still runs.

        Raises:
            signals.TestFailure: The stream ended or stalled first.
        """
        deadline = time.monotonic() + timeout_sec
        while True:
            with self._lock:
                # A stream that already ended can't load the restart, however
                # much it carried.
                ended = self._ended_at is not None
                carried = self._bytes
            if not ended and carried >= min_bytes:
                return
            # Checks once more after the last sleep, so that bytes arriving
            # during it count.
            if ended or time.monotonic() >= deadline:
                break
            await asyncio.sleep(0.1)
        # Reaping ffx here is safe: stop() then signals its group only while
        # the pipe is still open, i.e. while the group still exists.
        exit_code = self._proc.poll() if self._proc else None
        if ended:
            message = (
                f"The CDC stream ended after carrying {carried} bytes, before "
                f"the restart (exit code {exit_code})."
            )
        else:
            message = (
                f"The CDC stream carried only {carried} bytes in "
                f"{timeout_sec:g}s, short of {min_bytes}, before the restart "
                f"(exit code {exit_code})."
            )
        stderr = self._stderr_tail()
        if stderr:
            message += f" stderr: {stderr!r}"
        raise signals.TestFailure(message)

    def _stderr_tail(self) -> str:
        """Returns the end of what ffx and ssh wrote to stderr so far."""
        if self._stderr is None:
            return ""
        try:
            fd = self._stderr.fileno()
            size = os.fstat(fd).st_size
            # pread() leaves the file offset alone: ffx and ssh write at it.
            tail = os.pread(
                fd,
                self._STDERR_TAIL_BYTES,
                max(size - self._STDERR_TAIL_BYTES, 0),
            )
        except (OSError, ValueError):
            return ""
        return tail.decode(errors="replace").strip()

    def mark_restart(self) -> None:
        """Records that the restart starts now."""
        with self._lock:
            self._bytes_at_restart = self._bytes
            self._restart_at = time.monotonic()

    def stop(self) -> _CdcLoadResult:
        """Stops the stream if it still runs, and returns what it did.

        Returns:
            What the stream did around the restart. Without mark_restart(),
            counts everything as after the restart.
        """
        # Decide before stopping it, since stopping it ends the stream too.
        with self._lock:
            ended_on_its_own = self._ended_at is not None
        if self._proc is not None:
            # Even if ffx has exited: its ssh child can outlive it, holding the
            # pipe open.
            self._signal_group(signal.SIGTERM)
            self._join_reader()
            if self._reader_alive():
                # Something in the group still holds the pipe open, e.g. an
                # ssh that ignores SIGTERM. Kill it before reaping ffx, while
                # the group surely still exists.
                self._signal_group(signal.SIGKILL)
                self._join_reader()
            try:
                self._proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                # Not reaped, so its PID still names the group.
                self._signal_group(signal.SIGKILL)
                try:
                    self._proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    _LOGGER.warning("ffx for the CDC stream didn't exit.")
        if self._reader_alive():
            # Closing the pipe under a blocked read could hand its fd to
            # something else, so leave it.
            _LOGGER.warning("The CDC stream didn't stop.")
        elif self._proc is not None and self._proc.stdout is not None:
            self._proc.stdout.close()
        if self._stderr is not None:
            self._stderr.close()
            self._stderr = None
        with self._lock:
            ended_after: float | None = None
            if (
                ended_on_its_own
                and self._ended_at is not None
                and self._restart_at is not None
            ):
                ended_after = max(self._ended_at - self._restart_at, 0.0)
            return _CdcLoadResult(
                bytes_before_restart=self._bytes_at_restart,
                bytes_after_restart=self._bytes - self._bytes_at_restart,
                ended_after_restart_sec=ended_after,
            )

    def _join_reader(self) -> None:
        if self._reader is not None:
            self._reader.join(timeout=5)

    def _reader_alive(self) -> bool:
        return self._reader is not None and self._reader.is_alive()

    def _signal_group(self, sig: signal.Signals) -> None:
        """Sends `sig` to the stream's process group: ffx and its ssh.

        Skips it once ffx is reaped and the pipe is closed: the group is then
        most likely gone, and its ID could name another group.
        """
        assert self._proc is not None
        if (
            self._proc.returncode is not None
            and self._reader is not None
            and not self._reader.is_alive()
        ):
            return
        try:
            os.killpg(self._proc.pid, sig)
        except ProcessLookupError:
            pass


class CdcLoad:
    """Restarts the drivers while data streams from the device over CDC.

    A restart while transfers are in flight tears down DWC3 and the USB
    function drivers with requests pending, which a restart of an idle USB
    stack doesn't exercise. Before each restart, streams data over SSH, i.e.
    over CDC Bulk IN, and restarts only once `min_bytes` have flowed. Logs how
    much the stream carried before and after the restart, and whether it ended
    on its own or was still running when stopped.

    If the stream doesn't flow, starts a new one once, and warns: on some
    products, new SSH connections to the device sometimes stall for several
    seconds after a restart.

    Args:
        min_bytes: How much the stream must carry before each restart.
        start_timeout_sec: How long the stream may take to carry `min_bytes`.
    """

    def __init__(
        self, min_bytes: int = 1024 * 1024, start_timeout_sec: float = 20.0
    ) -> None:
        if isinstance(min_bytes, bool) or min_bytes < 1:
            raise ValueError(f"min_bytes must be 1 or more, not {min_bytes}.")
        if (
            isinstance(start_timeout_sec, bool)
            or not math.isfinite(start_timeout_sec)
            or start_timeout_sec <= 0
        ):
            raise ValueError(
                "start_timeout_sec must be a finite number above 0, not "
                f"{start_timeout_sec}."
            )
        self._min_bytes = int(min_bytes)
        self._start_timeout_sec = float(start_timeout_sec)

    @contextlib.asynccontextmanager
    async def around_restart(self, ctx: RestartContext) -> AsyncIterator[None]:
        stream = await self._start_flowing(ctx)
        stream.mark_restart()
        try:
            yield
        finally:
            result = await asyncio.to_thread(stream.stop)
            _LOGGER.info(
                "[%s] CDC stream: %d bytes before the restart, %d after; %s",
                ctx.phase,
                result.bytes_before_restart,
                result.bytes_after_restart,
                (
                    f"ended {result.ended_after_restart_sec:.1f}s after "
                    "the restart"
                    if result.ended_after_restart_sec is not None
                    else "still running, so stopped"
                ),
            )

    async def _start_flowing(self, ctx: RestartContext) -> _CdcStream:
        """Starts a stream, and waits until it flows. Tries twice.

        Raises:
            signals.TestFailure: The second stream didn't flow either.
        """
        for attempt in (1, 2):
            stream = _CdcStream(ctx.dut)
            try:
                stream.start()
                await stream.wait_until_flowing(
                    self._min_bytes, self._start_timeout_sec
                )
                return stream
            except BaseException as e:
                await asyncio.to_thread(stream.stop)
                if attempt == 2 or not isinstance(e, signals.TestFailure):
                    raise
                _LOGGER.warning(
                    "[%s] %s Starting it again.", ctx.phase, e.details
                )
        raise AssertionError("unreachable")


class KernelMemoryGrowth:
    """Fails a run whose used kernel memory grows too fast across restarts.

    Restarting a driver host frees whatever the old driver host process held,
    so a leak across restarts shows up as kernel memory that keeps growing,
    e.g. kernel objects that outlive the process. Samples kernel memory before
    the first restart, and in the first and last restarts and every `every_n`
    restarts. At the end, fits used memory growth per restart with least
    squares, logs it, and fails if it's over `max_growth_bytes_per_restart`.

    Args:
        every_n: Sample every this many restarts.
        max_growth_bytes_per_restart: The most used memory may grow per
            restart. None only reports the growth.
    """

    def __init__(
        self,
        every_n: int = 10,
        max_growth_bytes_per_restart: float | None = None,
    ) -> None:
        self._every_n = _check_int("every_n", every_n, 1)
        max_growth = max_growth_bytes_per_restart
        if max_growth is not None and (
            isinstance(max_growth, bool)
            or not isinstance(max_growth, (int, float))
            or not math.isfinite(max_growth)
            or max_growth < 0
        ):
            raise ValueError(
                "max_growth_bytes_per_restart must be a finite number of 0 or "
                f"more, or None, not {max_growth!r}."
            )
        self._max_growth = float(max_growth) if max_growth is not None else None
        # (restarts so far, snapshot), across all of the group's drivers.
        self._samples: list[tuple[int, KernelMemorySnapshot]] = []
        self._restarts = 0

    async def setup_class(self, dut: Any) -> None:
        self._samples.append((0, await take_kernel_memory_snapshot(dut)))

    async def after_restart(self, ctx: RestartContext) -> None:
        self._restarts += 1
        if not _is_periodic(ctx, self._every_n):
            return
        snapshot = await take_kernel_memory_snapshot(ctx.dut)
        self._samples.append((self._restarts, snapshot))
        _LOGGER.info(
            "[%s] Used kernel memory: %d bytes", ctx.phase, snapshot.used_bytes
        )

    async def teardown_class(self, dut: Any) -> None:
        if len(self._samples) < 2:
            return
        growth = used_bytes_growth_per_cycle(self._samples)
        (_, first), (restarts, last) = self._samples[0], self._samples[-1]
        summary = (
            f"{growth:.0f} bytes ({_mib(growth)}) per restart, from "
            f"{_mib(first.used_bytes)} before the first restart to "
            f"{_mib(last.used_bytes)} after {restarts} restarts"
        )
        _LOGGER.info(
            "Used kernel memory grew %s. Samples (restarts, used bytes): %s",
            summary,
            [(n, s.used_bytes) for n, s in self._samples],
        )
        if self._max_growth is not None and growth > self._max_growth:
            asserts.fail(
                f"Used kernel memory grew {summary}, over the limit of "
                f"{self._max_growth:.0f} bytes per restart."
            )
