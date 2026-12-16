# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""CpuLoad affordance for running synthetic CPU load on a Fuchsia device."""

import asyncio
import contextlib
import dataclasses
import json
import logging
import subprocess
import tempfile
from collections.abc import AsyncIterator
from typing import IO, Any

from honeydew import errors
from honeydew.affordances import affordance
from honeydew.affordances.cpu_load import errors as cpu_load_errors
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_transport
from honeydew.transports.ffx import types as ffx_types

_LOGGER: logging.Logger = logging.getLogger(__name__)

# Matches typical mobile big/mid core counts for steady thermal load.
DEFAULT_THREADS = 6
_CONSOLE_LAUNCHER_MONIKER = "/bootstrap/console-launcher"
_LOADGEN_BIN = "/boot/bin/loadgen"
_KILLALL_BIN = "/boot/bin/killall"
# Loadgen positional timings: <threads> <min_work_ms> <max_work_ms> <min_sleep_ms> <max_sleep_ms>.
_LOADGEN_WORK_MS = 100
_LOADGEN_SLEEP_MS = 0.01
_VERIFY_TIMEOUT_S = 10.0
_STOP_TIMEOUT_S = 5.0
_KILLALL_TIMEOUT_S = 10.0
_MAX_STDERR_BYTES = 4096


@dataclasses.dataclass(frozen=True)
class _StopResult:
    graceful: bool
    error: str | None = None


def _explore_argv(shell_cmd: str) -> list[str]:
    return [
        "component",
        "explore",
        "-l",
        "namespace",
        _CONSOLE_LAUNCHER_MONIKER,
        "-c",
        shell_cmd,
    ]


def _read_stderr_file(stderr_file: IO[bytes]) -> str:
    try:
        stderr_file.flush()
        stderr_file.seek(0)
        raw = stderr_file.read(_MAX_STDERR_BYTES)
    except OSError:
        return ""
    return raw.decode(errors="replace").strip()


def _close_stdin(proc: subprocess.Popen[Any], *, send_newline: bool) -> None:
    if proc.stdin is None:
        return
    if send_newline:
        try:
            proc.stdin.write(b"\n")
            proc.stdin.flush()
        except OSError:
            pass
    try:
        proc.stdin.close()
    except OSError:
        pass


def _stop_loadgen_proc(
    proc: subprocess.Popen[Any], stderr_file: IO[bytes]
) -> _StopResult:
    early_rc = proc.poll()
    if early_rc is not None:
        _close_stdin(proc, send_newline=False)
        err_text = _read_stderr_file(stderr_file)
        detail = (
            f"loadgen exited early with status {early_rc}"
            f"{f': {err_text}' if err_text else ''}"
        )
        _LOGGER.warning("%s", detail)
        return _StopResult(graceful=False, error=detail)

    _close_stdin(proc, send_newline=True)
    graceful = True
    try:
        proc.wait(timeout=_STOP_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        graceful = False
        _LOGGER.warning(
            "loadgen did not exit within %.1fs; terminating ffx explore",
            _STOP_TIMEOUT_S,
        )
        proc.terminate()
        try:
            proc.wait(timeout=_STOP_TIMEOUT_S)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

    if graceful and proc.returncode:
        err_text = _read_stderr_file(stderr_file)
        detail = (
            f"loadgen exited with status {proc.returncode}"
            f"{f': {err_text}' if err_text else ''}"
        )
        _LOGGER.warning("%s", detail)
        return _StopResult(graceful=False, error=detail)
    return _StopResult(graceful=graceful)


class CpuLoad(affordance.Affordance):
    """CpuLoad affordance running `/boot/bin/loadgen` via FFX."""

    def __init__(
        self,
        device_name: str,
        ffx: ffx_transport.FFX,
    ) -> None:
        """Initializes the CpuLoad affordance.

        Args:
            device_name: Target device name.
            ffx: FFX transport instance.

        Raises:
            errors.NotSupportedError: If `/bootstrap/console-launcher` is not
                running or `/boot/bin/loadgen` is unavailable on the device.
            cpu_load_errors.CpuLoadError: If probing component status fails to
                parse.
        """
        self._device_name: str = device_name
        self._ffx: ffx_transport.FFX = ffx
        self.verify_supported()

    def verify_supported(self) -> None:
        """Verifies that CpuLoad affordance is supported by the device.

        Requires `/bootstrap/console-launcher` to be running and `/boot/bin/loadgen`
        (included in `userdebug` and `eng` builds via `bootstrap_userdebug`) to
        be present in its namespace.

        Raises:
            errors.NotSupportedError: If `/bootstrap/console-launcher` is not
                found or not running, or `/boot/bin/loadgen` is unavailable.
            cpu_load_errors.CpuLoadError: If probing component status returns
                malformed JSON.
        """
        try:
            show_output = self._ffx.run(
                ["component", "show", _CONSOLE_LAUNCHER_MONIKER],
                timeout=_VERIFY_TIMEOUT_S,
                machine=ffx_types.MachineFormat.JSON,
                log_output=False,
                log_status_on_failure=False,
            )
        except ffx_errors.FfxCommandError as err:
            raise errors.NotSupportedError(
                f"{_CONSOLE_LAUNCHER_MONIKER} is not available on "
                f"{self._device_name}: {err}"
            ) from err

        try:
            info = json.loads(show_output)
        except json.JSONDecodeError as err:
            raise cpu_load_errors.CpuLoadError(
                f"Failed to parse `ffx component show "
                f"{_CONSOLE_LAUNCHER_MONIKER}` output on "
                f"{self._device_name}: {err}"
            ) from err

        resolved = info.get("resolved") if isinstance(info, dict) else None
        started = (
            resolved.get("started") if isinstance(resolved, dict) else None
        )
        if not started:
            raise errors.NotSupportedError(
                f"{_CONSOLE_LAUNCHER_MONIKER} is not running on "
                f"{self._device_name}"
            )

        try:
            self._ffx.run(
                _explore_argv(f"ls {_LOADGEN_BIN}"),
                timeout=_VERIFY_TIMEOUT_S,
                machine=ffx_types.MachineFormat.RAW,
                log_output=False,
                log_status_on_failure=False,
            )
        except ffx_errors.FfxCommandError as err:
            raise errors.NotSupportedError(
                f"{_LOADGEN_BIN} is not available on {self._device_name}: {err}"
            ) from err

    @contextlib.asynccontextmanager
    async def run(
        self,
        *,
        threads: int = DEFAULT_THREADS,
    ) -> AsyncIterator[None]:
        """Runs `/boot/bin/loadgen` on the device while entered.

        Cleanup runs device-global `killall loadgen`, so overlapping `run()`
        contexts on the same device are not supported.

        Args:
            threads: Positive number of synthetic CPU load threads.

        Raises:
            ValueError: If `threads` is less than 1.
            cpu_load_errors.CpuLoadError: If spawning `loadgen` fails, it exits
                early or with a non-zero status, or stopping cannot be
                confirmed after an ungraceful exit.
        """
        if threads < 1:
            raise ValueError(f"threads must be positive: {threads}")
        loadgen_cmd = (
            f"{_LOADGEN_BIN} {threads} {_LOADGEN_WORK_MS} {_LOADGEN_WORK_MS}"
            f" {_LOADGEN_SLEEP_MS} {_LOADGEN_SLEEP_MS} >/dev/null"
        )
        with tempfile.TemporaryFile() as stderr_file:
            try:
                proc = self._ffx.popen(
                    _explore_argv(loadgen_cmd),
                    text=False,
                    stdin=subprocess.PIPE,
                    stdout=subprocess.DEVNULL,
                    stderr=stderr_file,
                )
            except (errors.HoneydewError, OSError) as err:
                raise cpu_load_errors.CpuLoadError(
                    f"Failed to start loadgen on {self._device_name}: {err}"
                ) from err
            stop_result = _StopResult(graceful=False)
            failure_reason: str | None = None
            unwinding = False
            try:
                yield
            except BaseException:
                unwinding = True
                raise
            finally:
                try:
                    stop_result = await asyncio.to_thread(
                        _stop_loadgen_proc, proc, stderr_file
                    )
                    failure_reason = stop_result.error
                finally:
                    try:
                        await asyncio.to_thread(
                            self._ffx.run,
                            _explore_argv(f"{_KILLALL_BIN} loadgen"),
                            timeout=_KILLALL_TIMEOUT_S,
                            machine=ffx_types.MachineFormat.RAW,
                            log_output=False,
                            log_status_on_failure=False,
                        )
                    except errors.HoneydewError as err:
                        if (
                            stop_result.graceful
                            or "no tasks found" in str(err).lower()
                        ):
                            _LOGGER.debug(
                                "failed to killall loadgen on %s: %s",
                                self._device_name,
                                err,
                            )
                        else:
                            _LOGGER.warning(
                                "failed to killall loadgen after ungraceful"
                                " stop on %s: %s",
                                self._device_name,
                                err,
                            )
                            if failure_reason is None:
                                failure_reason = (
                                    f"failed to confirm loadgen stopped: {err}"
                                )
            if failure_reason is not None and not unwinding:
                raise cpu_load_errors.CpuLoadError(
                    f"{failure_reason} on {self._device_name}"
                )
