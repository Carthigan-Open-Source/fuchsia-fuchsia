# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Trace sessions that save the trace on the host.

Example:
    manager = device.trace_session_manager
    async with manager.trace_session(Config("my_metric"), output_dir) as session:
        ...  # Run the workload.
    trace_path = session.trace_path
"""

import contextlib
import dataclasses
import logging
import pathlib
import time
from collections.abc import AsyncGenerator, Callable, Collection
from typing import Protocol

import fidl_fuchsia_tracing as f_tracing
from honeydew import errors
from honeydew.affordances import affordance
from honeydew.affordances.trace_session import errors as trace_session_errors
from honeydew.affordances.tracing import tracing as tracing_affordance

_LOGGER: logging.Logger = logging.getLogger(__name__)

DEFAULT_CATEGORIES: tuple[str, ...] = (
    # keep-sorted start
    "dvfs",
    "gfx",
    "kernel:contention",
    "kernel:meta",
    "kernel:oom",
    "kernel:power",
    "kernel:sched",
    "magma",
    "memory:capture",
    "memory:kernel",
    "memory:suppress_periodic",
    "starnix:atrace:*",
    "starnix:perfetto:*",
    "system_metrics",
    "system_metrics_logger",
    # keep-sorted end
)


@dataclasses.dataclass(frozen=True)
class Config:
    """Configuration of a trace session.

    Attributes:
        metric_name: Name of the metric suite, used in the trace file name.
        categories: Trace categories to enable.
        buffer_size_mb: Trace buffer size, in MB.
        buffering_mode: Buffering mode of the trace providers.
    """

    metric_name: str
    categories: Collection[str] = DEFAULT_CATEGORIES
    buffer_size_mb: int = 32
    buffering_mode: f_tracing.BufferingMode = f_tracing.BufferingMode.ONESHOT


class Session:
    """A trace session, which has the trace path once it is over."""

    class Checker(Protocol):
        """A session on the device that must not restart while tracing.

        E.g. the Android session of an AndroidDevice.
        """

        def record_session(self) -> object:
            """Records the current session."""

        def verify_same_session(self) -> None:
            """Raises if the session changed since `record_session()`."""

    def __init__(self, checker: Checker | None = None) -> None:
        self._checker = checker
        self._trace_path: pathlib.Path | None = None

    def record(self) -> None:
        if self._checker:
            self._checker.record_session()

    def verify(self) -> None:
        if self._checker:
            self._checker.verify_same_session()

    def finalize(self, trace_path: pathlib.Path) -> None:
        self._trace_path = trace_path

    @property
    def trace_path(self) -> pathlib.Path:
        """Path of the downloaded trace.

        Raises:
            SessionStillActiveError: If the session is not over.
        """
        if self._trace_path is None:
            raise trace_session_errors.SessionStillActiveError(
                "The trace session is not over yet."
            )
        return self._trace_path


@dataclasses.dataclass(frozen=True)
class State:
    """State of the trace in progress."""

    config: Config
    trace_path: pathlib.Path
    session: Session


def _trace_path(config: Config, output_dir: pathlib.Path) -> pathlib.Path:
    now = time.strftime("%m-%d-%Y_%H-%M-%S", time.localtime())
    return output_dir.absolute() / f"{now}_{config.metric_name}_trace.fxt.zst"


class TraceSessionManager(affordance.Affordance):
    """Starts and stops trace sessions on a device.

    If the device has a `Session.Checker`, also checks that its session didn't
    restart while tracing.

    Args:
        tracing: Tracing affordance of the device.
        session_checker: Returns the device's `Session.Checker`, if any.
    """

    def __init__(
        self,
        tracing: tracing_affordance.Tracing,
        session_checker: Callable[[], Session.Checker | None] | None = None,
    ) -> None:
        self._tracing = tracing
        self._session_checker = session_checker
        self._state: State | None = None
        self._in_trace_session = False
        self.verify_supported()

    def verify_supported(self) -> None:
        """Supported wherever the tracing affordance is."""

    @property
    def state(self) -> State | None:
        """The trace in progress, if any."""
        return self._state

    def _new_session(self) -> Session:
        if self._state is not None:
            raise trace_session_errors.TraceSessionStateError(
                "Tracing is already in progress!"
            )
        if self._tracing.is_session_initialized():
            raise trace_session_errors.TraceSessionStateError(
                "Tracing was initialized outside of the trace session manager."
            )
        session = Session(
            self._session_checker() if self._session_checker else None
        )
        session.record()
        return session

    @contextlib.asynccontextmanager
    async def trace_session(
        self, config: Config, output_dir: pathlib.Path
    ) -> AsyncGenerator[Session, None]:
        """Traces the body of the `async with` block.

        Uses the tracing affordance's `trace_session()`.

        Args:
            config: Configuration of the trace.
            output_dir: Host directory to save the trace in.

        Yields:
            The session, which has the trace path once the block exits.

        Raises:
            TraceSessionStateError: If a trace is already in progress, or
                tracing was initialized outside of the manager.
            errors.HoneydewError: If tracing fails, or the session restarted
                while tracing.
        """
        session = self._new_session()
        trace_path = _trace_path(config, output_dir)
        self._state = State(config, trace_path, session)
        self._in_trace_session = True
        try:
            async with self._tracing.trace_session(
                categories=list(config.categories),
                buffer_size=config.buffer_size_mb,
                buffering_mode=config.buffering_mode,
                download=True,
                directory=str(trace_path.parent),
                trace_file=trace_path.name,
            ):
                yield session
        finally:
            self._state = None
            self._in_trace_session = False
        session.verify()
        session.finalize(trace_path)

    async def start_trace(
        self, config: Config, output_dir: pathlib.Path
    ) -> None:
        """Starts tracing, for a later `stop_trace()`.

        Args:
            config: Configuration of the trace.
            output_dir: Host directory to save the trace in.

        Raises:
            TraceSessionStateError: If a trace is already in progress, or
                tracing was initialized outside of the manager.
            errors.HoneydewError: If starting the trace fails.
        """
        session = self._new_session()
        self._tracing.initialize(
            categories=list(config.categories),
            buffer_size=config.buffer_size_mb,
            buffering_mode=config.buffering_mode,
        )
        try:
            await self._tracing.start()
        except Exception:
            try:
                await self._tracing.terminate()
            except errors.HoneydewError as e:
                _LOGGER.warning("Failed to terminate tracing: %s", e)
            raise
        self._state = State(config, _trace_path(config, output_dir), session)

    async def stop_trace(self) -> pathlib.Path:
        """Stops tracing and downloads the trace.

        Returns:
            Path of the trace.

        Raises:
            TraceSessionStateError: If no trace is in progress, or it is in
                a `trace_session()` block.
            errors.HoneydewError: If stopping or downloading the trace fails,
                or the session restarted while tracing.
        """
        if self._state is None:
            raise trace_session_errors.TraceSessionStateError(
                "No trace in progress."
            )
        if self._in_trace_session:
            raise trace_session_errors.TraceSessionStateError(
                "The trace is in a trace_session() block."
            )
        trace_path = self._state.trace_path
        session = self._state.session
        self._state = None
        try:
            await self._tracing.terminate_and_download(
                str(trace_path.parent), trace_path.name
            )
        except Exception:
            try:
                await self._tracing.terminate()
            except errors.HoneydewError as e:
                _LOGGER.warning("Failed to terminate tracing: %s", e)
            raise
        session.verify()
        return trace_path

    async def reset_trace(self) -> None:
        """Aborts any trace in progress without downloading it.

        Logs failures instead of raising them, for use in test teardown.
        """
        self._state = None
        try:
            if self._tracing.is_session_initialized():
                await self._tracing.terminate()
        except (errors.HoneydewError, OSError, RuntimeError) as e:
            _LOGGER.warning("Failed to terminate trace during reset: %s", e)
