# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Tracing affordance implementation using ffx."""

import logging
import os
import shutil
import tempfile
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from datetime import datetime

import fidl_fuchsia_tracing as f_tracing
from honeydew import affordances_capable
from honeydew.affordances import affordance
from honeydew.affordances.tracing.errors import TracingError, TracingStateError
from honeydew.transports.ffx import ffx
from honeydew.transports.ffx.errors import FfxCommandError

_LOGGER: logging.Logger = logging.getLogger(__name__)

# Specified here: https://cs.opensource.google/fuchsia/fuchsia/+/main:src/developer/ffx/plugins/trace/data/config.json;l=4
# LINT.IfChange
DEFAULT_CATEGORIES: list[str] = [
    "app",
    "audio",
    "benchmark",
    "blobfs",
    "driver_dispatcher",
    "dvfs",
    "fxfs",
    "gfx",
    "input",
    "kernel:meta",
    "kernel:power",
    "kernel:sched",
    "magma",
    "memory:kernel",
    "minfs",
    "modular",
    "net",
    "sdmmc",
    "starnix",
    "starnix:binder",
    "starnix:pager",
    "starnix:syscalls",
    "storage",
    "system_metrics",
    "view",
    "flutter",
    "dart",
    "dart:compiler",
    "dart:dart",
    "dart:debugger",
    "dart:embedder",
    "dart:gc",
    "dart:isolate",
    "dart:profiler",
    "dart:vm",
]
# LINT.ThenChange(//src/developer/ffx/plugins/trace/data/config.json)


class Tracing(affordance.Affordance):
    """Async Tracing affordance implementation using FFX (`ffx trace`).

    Session Lifecycle State Machine:
        `uninitialized` -> `initialized` -> `active` -> `stopped` -> `uninitialized`

        - `uninitialized`: `is_session_initialized()` is False, `is_active()` is False.
          Calling `initialize()` transitions the session to `initialized`. Calling
          `terminate()` is a safe no-op.
        - `initialized`: `is_session_initialized()` is True, `is_active()` is False.
          Calling `start()` transitions the session to `active`. Calling `terminate()`
          cleans up and transitions back to `uninitialized`.
        - `active`: `is_session_initialized()` is True, `is_active()` is True.
          Calling `stop()` transitions the session to `stopped`. Calling `terminate()`
          aborts/closes the active session and transitions to `uninitialized`.
        - `stopped`: `is_session_initialized()` is True, `is_active()` is False.
          Calling `start()` resumes/restarts tracing (`active`), calling `terminate()`
          discards trace data and resets to `uninitialized`, and calling
          `terminate_and_download()` saves the `.fxt.zst` trace file and resets to
          `uninitialized`.
    """

    def __init__(
        self,
        device_name: str,
        ffx_inst: ffx.FFX,
        reboot_affordance: affordances_capable.RebootCapableDevice,
    ) -> None:
        self._name: str = device_name
        self._ffx: ffx.FFX = ffx_inst
        self._reboot_affordance = reboot_affordance
        self._session_initialized: bool = False
        self._session_started: bool = False
        self._buffer_size: int | None = None
        self._categories: list[str] | None = None
        self._buffering_mode: f_tracing.BufferingMode | None = None
        self._temp_trace_file: str | None = None

        reboot_affordance.register_for_on_device_boot(fn=self.reboot_handler)
        self.verify_supported()

    async def reboot_handler(self) -> None:
        """Resets active/initialized tracing state upon device reboot."""
        _LOGGER.info("Received device boot signal. Resetting")
        await self._reset_state()

    async def _reset_state(self) -> None:
        """Resets internal state tracking variables to correspond to an inactive
        state; i.e. tracing uninitialized and not started.
        """
        try:
            await self.terminate()
        except TracingError:
            pass

        self._buffer_size = None
        self._categories = None
        self._buffering_mode = None

    def verify_supported(self) -> None:
        """Checks if Trace is supported on the DUT.

        Raises:
            NotSupportedError: Tracing affordance is not supported by Fuchsia device.
        """
        # TODO(https://fxbug.dev/409625325): Implement the method logic

    def is_active(self) -> bool:
        """Checks if there is a currently active trace.

        Returns:
            True if tracing is currently running (`active` state), False otherwise.
        """
        return self._session_started

    def is_session_initialized(self) -> bool:
        """Checks if the trace session is initialized or not.

        Returns:
            True if the session is initialized (`initialized`, `active`, or
            `stopped` state), False otherwise (`uninitialized` state).
        """
        return self._session_initialized

    def initialize(
        self,
        categories: list[str] | None = None,
        buffer_size: int | None = None,
        buffering_mode: f_tracing.BufferingMode | None = None,
    ) -> None:
        """Initializes a trace session.

        Args:
            categories: List of categories to trace. If `None`, defaults to
                `DEFAULT_CATEGORIES`. Any `"#default"` or `"default"` element
                expands to `DEFAULT_CATEGORIES` and deduplicates with custom
                categories.
            buffer_size: Buffer size to use in MB.
            buffering_mode: Tells tracing providers how to buffer data:
                ONESHOT - When the buffer fills, the provider drops subsequent
                    records.
                CIRCULAR - When the buffer fills, older records are discarded to
                    make space.
                STREAMING - Data is streamed back to `trace_manager`. Providers
                    may still drop records if events are produced faster than
                    they can be streamed.

        Raises:
            TracingStateError: When trace session is already initialized.
        """
        if categories is None:
            categories = DEFAULT_CATEGORIES
        else:
            new_categories: set[str] = set()
            for category in categories:
                if category == "#default" or category == "default":
                    new_categories.update(DEFAULT_CATEGORIES)
                else:
                    new_categories.add(category)
            categories = list(new_categories)

        if self._session_initialized:
            raise TracingStateError(
                f"Trace session is already initialized on {self._name}. "
                "Can be initialized only once"
            )
        _LOGGER.info("Initializing trace session via FFX on '%s'", self._name)

        self._categories = categories
        self._buffer_size = buffer_size
        self._buffering_mode = buffering_mode
        self._session_initialized = True

    async def start(self) -> None:
        """Starts tracing via `ffx trace start --background`.

        Raises:
            TracingStateError: When trace session is not initialized or is
                already started (`active`).
            TracingError: On `ffx trace start` command failure.
        """
        if not self._session_initialized:
            raise TracingStateError(
                f"Trace session is not initialized on {self._name}"
            )
        if self._session_started:
            raise TracingStateError(
                f"Trace session is already started on {self._name}"
            )
        _LOGGER.info("Starting trace session via FFX on '%s'", self._name)

        # While `ffx trace start` can take a duration, we run it infinitely with
        # --background instead so that it will keep going until we stop it.
        cmd = ["trace", "start", "--background"]
        if self._categories:
            cmd.extend(["--categories", ",".join(self._categories)])
        if self._buffer_size is not None:
            cmd.extend(["--buffer-size", str(self._buffer_size)])
        if self._buffering_mode is not None:
            if self._buffering_mode == f_tracing.BufferingMode.ONESHOT:
                cmd.extend(["--buffering-mode", "oneshot"])
            elif self._buffering_mode == f_tracing.BufferingMode.CIRCULAR:
                cmd.extend(["--buffering-mode", "circular"])
            elif self._buffering_mode == f_tracing.BufferingMode.STREAMING:
                cmd.extend(["--buffering-mode", "streaming"])

        try:
            self._ffx.run(cmd)
        except FfxCommandError as err:
            raise TracingError(
                f"Failed to start FFX trace on {self._name}: {err}"
            ) from err

        self._session_started = True

    async def stop(self, verify_trace: bool = True) -> None:
        """Stops the current trace via `ffx trace stop --compressed --output`.

        The trace is kept zstd-compressed on the host.

        Args:
            verify_trace: If True, verifies that the trace file is valid and
                not empty.

        Raises:
            TracingStateError: When trace session is not started (`active`).
            TracingError: On `ffx trace stop` command failure.
        """
        if not self._session_started:
            raise TracingStateError(
                f"Trace session is not started on {self._name}"
            )
        _LOGGER.info("Stopping trace session via FFX on '%s'", self._name)

        # FFX trace stop does both stopping and downloading.
        # We save it to a tempfile, so terminate_and_download can move it later.
        fd, temp_file_path = tempfile.mkstemp(suffix=".fxt.zst")
        os.close(fd)

        cmd = ["trace", "stop", "--compressed", "--output", temp_file_path]
        if not verify_trace:
            cmd.append("--no-verify-trace")

        succeeded = False
        try:
            self._ffx.run(cmd)
            succeeded = True
        except FfxCommandError as err:
            raise TracingError(
                f"Failed to stop FFX trace on {self._name}: {err}"
            ) from err
        finally:
            if not succeeded and os.path.exists(temp_file_path):
                try:
                    os.remove(temp_file_path)
                except OSError:
                    pass

        self._temp_trace_file = temp_file_path
        self._session_started = False

    async def terminate(self) -> None:
        """Terminates the trace session without saving trace data and resets
        session state to `uninitialized`.

        If tracing is currently active, runs `ffx trace stop --abort`. Also
        removes any temporary trace file captured by a prior `stop()`.

        Raises:
            TracingError: On `ffx trace stop --abort` command failure.
        """
        try:
            if self._session_started:
                self._ffx.run(["trace", "stop", "--abort"])
        except FfxCommandError as err:
            raise TracingError(
                f"Failed to abort FFX trace on {self._name}: {err}"
            ) from err
        finally:
            self._session_started = False
            if self._temp_trace_file and os.path.exists(self._temp_trace_file):
                try:
                    os.remove(self._temp_trace_file)
                except OSError:
                    pass
            self._temp_trace_file = None
            self._session_initialized = False

    async def terminate_and_download(
        self, directory: str, trace_file: str | None = None
    ) -> str:
        """Terminates the trace session, moves the downloaded `.fxt.zst` trace
        file to the specified directory, and resets session state to
        `uninitialized`.

        If tracing is still active (`is_active() == True`), automatically calls
        `stop()` before moving the trace file.

        Args:
            directory: Absolute path on the host where the trace file will be
                saved. Created if it does not exist.
            trace_file: Name of the output trace file. If not provided, defaults
                to `"trace_{device_name}_{'%Y-%m-%d-%I-%M-%S-%p'}.fxt.zst"`.

        Returns:
            The path to the downloaded `.fxt.zst` trace file.

        Raises:
            TracingStateError: When trace session is not initialized.
            ValueError: When `directory` is not an absolute path.
            TracingError: When stopping an active trace fails or the temporary
                trace file is missing.
        """
        if not self._session_initialized:
            raise TracingStateError(
                f"Trace session is not initialized on {self._name}"
            )

        if not os.path.isabs(directory):
            raise ValueError(
                f"Provide a valid absolute path to download the trace. Given: {directory}"
            )
        os.makedirs(directory, exist_ok=True)

        if not trace_file:
            now = datetime.now()
            trace_file = f"trace_{self._name}_{now.strftime('%Y-%m-%d-%I-%M-%S-%p')}.fxt.zst"

        dest_path = os.path.join(directory, trace_file)
        if not trace_file.endswith(".zst"):
            _LOGGER.warning(
                "Trace %s is zstd-compressed; consider naming it *.fxt.zst",
                dest_path,
            )

        if self._session_started:
            await self.stop()

        if self._temp_trace_file and os.path.exists(self._temp_trace_file):
            shutil.move(self._temp_trace_file, dest_path)
            self._temp_trace_file = None
        else:
            raise TracingError(
                f"Trace on {self._name} was not properly stopped or file is missing."
            )

        self._session_initialized = False
        return dest_path

    @asynccontextmanager
    async def trace_session(
        self,
        categories: list[str] | None = None,
        buffer_size: int | None = None,
        download: bool = False,
        directory: str | None = None,
        trace_file: str | None = None,
        buffering_mode: f_tracing.BufferingMode | None = None,
        verify_trace: bool = True,
    ) -> AsyncGenerator[None, None]:
        """Starts and captures trace data within an async context and
        automatically cleans up the trace session on exit.

        If the session is not already initialized on entry, calls `initialize()`.
        Then calls `start()`, yields control to the caller, and in the `finally`
        block calls `stop()` followed by `terminate_and_download()` (when
        `download=True`) or `terminate()` (when `download=False`).

        Args:
            categories: List of categories to trace. If `None`, defaults to
                `DEFAULT_CATEGORIES`. Any `"#default"` or `"default"` element
                expands to `DEFAULT_CATEGORIES`.
            buffer_size: Buffer size to use in MB.
            download: True to download trace on exit, False to skip download.
            directory: Absolute path on the host where the trace file will be
                saved. Required and must be an absolute path if `download` is
                True.
            trace_file: Name of the output trace file, which is
                zstd-compressed, e.g. "trace.fxt.zst". Required if `download`
                is True.
            buffering_mode: Tells tracing providers how to buffer data:
                ONESHOT - When the buffer fills, the provider drops subsequent
                    records.
                CIRCULAR - When the buffer fills, older records are discarded to
                    make space.
                STREAMING - Data is streamed back to `trace_manager`. Providers
                    may still drop records if events are produced faster than
                    they can be streamed.
            verify_trace: If True, verifies that the trace file is valid and
                not empty.

        Raises:
            ValueError: If `download` is True and either `directory` is missing
                or not an absolute path, or `trace_file` is not provided.
            TracingStateError: If session state transitions are invalid.
            TracingError: If trace initialization, start, stop, or download
                fails.
        """
        if not self.is_session_initialized():
            self.initialize(
                categories=categories,
                buffer_size=buffer_size,
                buffering_mode=buffering_mode,
            )
        try:
            await self.start()
            yield
        finally:
            try:
                await self.stop(verify_trace=verify_trace)
            except Exception:
                try:
                    await self.terminate()
                except (
                    Exception
                ) as err:  # pylint: disable=broad-exception-caught
                    _LOGGER.warning(
                        "Failed to terminate trace session after stop() failure on %s: %s",
                        self._name,
                        err,
                    )
                raise
            if download:
                if directory is None or not os.path.isabs(directory):
                    raise ValueError(
                        "Provide a valid absolute path to download the trace."
                    )
                if trace_file is None:
                    raise ValueError(
                        "Provide a valid trace file to download the trace."
                    )
                await self.terminate_and_download(
                    directory=directory,
                    trace_file=trace_file,
                )
            else:
                await self.terminate()
