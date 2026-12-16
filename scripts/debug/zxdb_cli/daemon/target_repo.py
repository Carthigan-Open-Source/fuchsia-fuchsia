# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import contextlib
import logging
import typing
from collections.abc import Awaitable, Set

import package_server
from async_utils import command

_logger = logging.getLogger(__name__)

_PREFLIGHT_GRACE_PERIOD_SECS = 5.0
_DEREGISTER_TEARDOWN_GRACE_PERIOD_SECS = 2.0
# ffx repository server stop waits up to 3.0s internally before giving up.
_STOP_TEARDOWN_GRACE_PERIOD_SECS = 6.0
_STOP_EXIT_POLL_TIMEOUT_SECS = 3.0
_STOP_EXIT_POLL_INTERVAL_SECS = 0.1
_STARTUP_TIMEOUT_SECS = 30.0

_T = typing.TypeVar("_T")


class TargetRepoError(Exception):
    """Raised when preparing or starting the target package repository fails."""


class _DaemonStoppingError(Exception):
    """Internal sentinel raised when stop_event aborts startup."""


def _format_command_failure(out: command.CommandOutput | None) -> str:
    if out is None:
        return "(exit code -1)"
    stderr = out.stderr.strip()
    detail = f": {stderr}" if stderr else ""
    if out.was_timeout:
        return (
            f"(timed out after {out.runtime:.1f}s, "
            f"exit code {out.return_code}){detail}"
        )
    return f"(exit code {out.return_code}){detail}"


def _consume_stop_task_exception(task: asyncio.Task[None]) -> None:
    if not task.cancelled():
        exc = task.exception()
        if exc is not None:
            _logger.warning("Target repository stop failed: %s", exc)


async def _await_or_stop(
    awaitable: Awaitable[_T],
    stop_event: asyncio.Event,
) -> _T:
    if stop_event.is_set():
        if asyncio.iscoroutine(awaitable):
            awaitable.close()
        raise _DaemonStoppingError()

    op_task = asyncio.ensure_future(awaitable)
    stop_task = asyncio.create_task(stop_event.wait())
    try:
        done, _ = await asyncio.wait(
            (op_task, stop_task),
            return_when=asyncio.FIRST_COMPLETED,
        )
        if stop_task in done and stop_event.is_set():
            raise _DaemonStoppingError()
        return op_task.result()
    finally:
        if not stop_task.done():
            stop_task.cancel()
        if not op_task.done():
            op_task.cancel()
        await asyncio.gather(stop_task, op_task, return_exceptions=True)


async def _get_running_server_names(stop_event: asyncio.Event) -> Set[str]:
    # Let listing failures and timeouts abort startup because
    # start_background(..., port=0) returns True without target registration
    # when a stale server with the same name is still running on the host.
    return await _await_or_stop(
        package_server.get_running_server_names(),
        stop_event,
    )


async def _try_get_registered_repo_names(
    stop_event: asyncio.Event,
) -> Set[str] | None:
    try:
        return await _await_or_stop(
            package_server.get_registered_fuchsia_repo_names(
                timeout=_PREFLIGHT_GRACE_PERIOD_SECS
            ),
            stop_event,
        )
    except package_server.PackageServingException as e:
        _logger.warning(
            "Failed checking target package repository registrations (%s); "
            "continuing startup",
            e,
        )
        return None


async def _prepare_clean_repo(
    repo_name: str,
    running_names: Set[str],
    registered_names: Set[str] | None,
    stop_event: asyncio.Event,
) -> None:
    # Stop any stale host server before deregistering so its background
    # reconnect loop cannot re-register the dead port onto the target.
    if repo_name in running_names:
        try:
            async with asyncio.timeout(_STOP_TEARDOWN_GRACE_PERIOD_SECS):
                stop_out = await _await_or_stop(
                    package_server.stop(repo_name), stop_event
                )
        except TimeoutError as e:
            raise TargetRepoError(
                f"Timed out stopping stale package server {repo_name} "
                f"after {_STOP_TEARDOWN_GRACE_PERIOD_SECS}s"
            ) from e
        remaining_names = await _get_running_server_names(stop_event)
        if stop_out.return_code == 0 and repo_name in remaining_names:
            # ffx repository server stop returns 0 immediately on ECHILD for a
            # non-child detached server PID, so poll briefly for process exit.
            with contextlib.suppress(TimeoutError):
                async with asyncio.timeout(_STOP_EXIT_POLL_TIMEOUT_SECS):
                    while repo_name in remaining_names:
                        await _await_or_stop(
                            asyncio.sleep(_STOP_EXIT_POLL_INTERVAL_SECS),
                            stop_event,
                        )
                        remaining_names = await _get_running_server_names(
                            stop_event
                        )
        if repo_name in remaining_names:
            raise TargetRepoError(
                f"Failed to stop stale package server {repo_name} "
                f"{_format_command_failure(stop_out)}"
            )
        if stop_out.return_code != 0:
            _logger.warning(
                "Stopping stale package server %s failed %s; server is no "
                "longer running, continuing",
                repo_name,
                _format_command_failure(stop_out),
            )

    confirmed_stale = repo_name in running_names or (
        registered_names is not None and repo_name in registered_names
    )
    if confirmed_stale or registered_names is None:
        deregister_out = await _await_or_stop(
            package_server.deregister(
                repo_name, timeout=_PREFLIGHT_GRACE_PERIOD_SECS
            ),
            stop_event,
        )
        if (
            deregister_out is None
            or deregister_out.was_timeout
            or deregister_out.return_code != 0
        ):
            failure = _format_command_failure(deregister_out)
            if confirmed_stale:
                raise TargetRepoError(
                    f"Failed to deregister stale package repository "
                    f"{repo_name} {failure}"
                )
            _logger.warning(
                "Failed to deregister possible stale package repository "
                "%s %s; continuing startup",
                repo_name,
                failure,
            )


async def _deregister_on_teardown(repo_name: str) -> None:
    try:
        deregister_out = await package_server.deregister(
            repo_name, timeout=_DEREGISTER_TEARDOWN_GRACE_PERIOD_SECS
        )
        if (
            deregister_out is None
            or deregister_out.was_timeout
            or deregister_out.return_code != 0
        ):
            _logger.warning(
                "Failed to deregister package repository %s %s",
                repo_name,
                _format_command_failure(deregister_out),
            )
    except Exception as e:
        _logger.warning(
            "Failed to deregister package repository %s: %s",
            repo_name,
            e,
        )


async def _stop_server_on_teardown(repo_name: str) -> None:
    try:
        async with asyncio.timeout(_STOP_TEARDOWN_GRACE_PERIOD_SECS):
            stop_out = await package_server.stop(repo_name)
        if stop_out.return_code != 0:
            # ffx repository server stop exits 1 with ServerNotFoundByName
            # (src/developer/ffx/plugins/repository/server/stop/src/lib.rs:45)
            # if the server already exited before teardown ran.
            if "no running server" not in stop_out.stderr.lower():
                _logger.warning(
                    "Failed to stop package server %s %s",
                    repo_name,
                    _format_command_failure(stop_out),
                )
    except TimeoutError:
        _logger.warning(
            "Timed out stopping package server %s",
            repo_name,
        )
    except Exception as e:
        _logger.warning(
            "Failed to stop package server %s: %s",
            repo_name,
            e,
        )


class TargetRepoManager:
    """Manages an ephemeral target package repository for zxdb-daemon."""

    def __init__(self, stop_event: asyncio.Event) -> None:
        self._stop_event = stop_event
        self._repo_name: str | None = None
        self._stop_task: asyncio.Task[None] | None = None

    async def _start_and_wait(self, repo_name: str) -> None:
        if self._stop_event.is_set():
            raise _DaemonStoppingError()
        self._repo_name = repo_name
        started = await _await_or_stop(
            package_server.start_background(
                repo_name,
                port=0,
                timeout=_STARTUP_TIMEOUT_SECS,
            ),
            self._stop_event,
        )
        if not started:
            self._repo_name = None
            raise TargetRepoError(
                "Failed to start package server: "
                "The package repository is not built!"
            )

        try:
            async with asyncio.timeout(_STARTUP_TIMEOUT_SECS):
                registered = await _await_or_stop(
                    package_server.wait_for_registration(repo_name=repo_name),
                    self._stop_event,
                )
        except TimeoutError:
            registered = False
        if not registered:
            raise TargetRepoError(
                f"Timed out waiting for package repository "
                f"{repo_name} to register on target device"
            )

    async def ensure_serving(self) -> None:
        """Ensures a package repository is registered on the target device."""
        succeeded = False
        try:
            if self._stop_task is not None and not self._stop_task.done():
                await _await_or_stop(
                    asyncio.shield(self._stop_task), self._stop_event
                )
            running_names = await _get_running_server_names(self._stop_event)
            repo_name = package_server.ephemeral_repository_name("zxdb")
            registered_names: Set[str] | None = None
            if running_names:
                registered_names = await _try_get_registered_repo_names(
                    self._stop_event
                )
                if (
                    registered_names is not None
                    and not running_names.isdisjoint(registered_names)
                ):
                    if (
                        repo_name in running_names
                        and repo_name in registered_names
                    ):
                        self._repo_name = repo_name
                    succeeded = True
                    return

            if not package_server.is_package_repository_built():
                raise TargetRepoError(
                    "Failed to start package server: "
                    "The package repository is not built!"
                )

            if not running_names:
                registered_names = await _try_get_registered_repo_names(
                    self._stop_event
                )

            await _prepare_clean_repo(
                repo_name, running_names, registered_names, self._stop_event
            )
            await self._start_and_wait(repo_name)
            succeeded = True
        except _DaemonStoppingError as e:
            raise TargetRepoError(
                "Daemon stopping while starting package server"
            ) from e
        except (asyncio.CancelledError, TargetRepoError):
            raise
        except Exception as e:
            raise TargetRepoError(f"Failed to start package server: {e}") from e
        finally:
            if not succeeded and self._repo_name is not None:
                await self.stop()

    async def _stop_impl(self) -> None:
        if self._repo_name is None:
            return
        repo_name = self._repo_name
        self._repo_name = None
        # Deregister before stopping (inverse of preflight) so the target
        # drops the rewrite rule before the server process exits.
        await _deregister_on_teardown(repo_name)
        await _stop_server_on_teardown(repo_name)

    async def stop(self) -> None:
        """Deregisters and stops the managed package repository, if any."""
        if self._stop_task is None or self._stop_task.done():
            self._stop_task = asyncio.create_task(self._stop_impl())
            self._stop_task.add_done_callback(_consume_stop_task_exception)
        await asyncio.shield(self._stop_task)
