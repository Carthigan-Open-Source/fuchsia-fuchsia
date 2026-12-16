# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bidirectional Unix domain socket to FDomain `AsyncSocket` Debug IPC relay."""

import asyncio
import contextlib
import logging
from typing import Any

from daemon import socket_utils

_LOGGER = logging.getLogger(__name__)

_RELAY_CHUNK_SIZE = 4096
_TEARDOWN_GRACE_PERIOD_SECS = 1.0
_PEER_CLOSED_TOKENS = ("ZX_ERR_PEER_CLOSED", "ZX_ERR_BAD_STATE")


def _is_transport_closed_error(
    exc: Exception, status_cls: Any, expected_code: int
) -> bool:
    if not isinstance(exc, status_cls):
        return False
    code_fn = getattr(exc, "code", None)
    err_code = code_fn() if callable(code_fn) else None
    if err_code != expected_code:
        return False
    detail = str(exc)
    return any(token in detail for token in _PEER_CLOSED_TOKENS)


def _record_task_error(task: asyncio.Task[None]) -> Exception | None:
    if task.cancelled():
        return None
    exc = task.exception()
    if isinstance(exc, Exception):
        return exc
    return None


async def _cancel_and_await(
    task: asyncio.Task[Any],
    timeout: float = _TEARDOWN_GRACE_PERIOD_SECS,
) -> None:
    if not task.done():
        task.cancel()
        with contextlib.suppress(TimeoutError):
            async with asyncio.timeout(timeout):
                await asyncio.gather(task, return_exceptions=True)


class DebugIpcRelay:
    """Relays Debug IPC bytes between a single UDS client and an `AsyncSocket`.

    Only the first Unix domain socket client (the supervised `zxdb` process) is
    accepted; any subsequent connection is immediately rejected and closed.
    """

    def __init__(
        self,
        *,
        async_socket: Any,
        fc_transport_status: Any,
        relay_closed_event: asyncio.Event | None = None,
    ) -> None:
        self._async_socket = async_socket
        self._fc_transport_status = fc_transport_status
        self._relay_closed_event = (
            relay_closed_event
            if relay_closed_event is not None
            else asyncio.Event()
        )
        self._client_connected = False
        self._closed = False
        self._uds_writer: asyncio.StreamWriter | None = None
        self._fidl_to_uds_task: asyncio.Task[None] | None = None
        self._uds_to_fidl_task: asyncio.Task[None] | None = None
        self._coordinator_task: asyncio.Task[None] | None = None
        self._relay_error: Exception | None = None

    @property
    def relay_error(self) -> Exception | None:
        """First non-peer-closed relay error, or `None` on clean EOF/close."""
        return self._relay_error

    @property
    def relay_closed_event(self) -> asyncio.Event:
        """Event set once the active client relay finishes shutting down."""
        return self._relay_closed_event

    async def _relay_fidl_to_uds(self, writer: asyncio.StreamWriter) -> None:
        try:
            while True:
                try:
                    chunk = await self._async_socket.read()
                except self._fc_transport_status as exc:
                    if _is_transport_closed_error(
                        exc,
                        self._fc_transport_status,
                        self._fc_transport_status.FC_ERR_FDOMAIN,
                    ):
                        return
                    raise
                if not chunk:
                    return
                writer.write(chunk)
                await writer.drain()
        except OSError:
            return

    async def _relay_uds_to_fidl(self, reader: asyncio.StreamReader) -> None:
        while True:
            try:
                chunk = await reader.read(_RELAY_CHUNK_SIZE)
            except OSError:
                return
            if not chunk:
                return
            try:
                await asyncio.to_thread(self._async_socket.write, chunk)
            except self._fc_transport_status as exc:
                if _is_transport_closed_error(
                    exc,
                    self._fc_transport_status,
                    self._fc_transport_status.FC_ERR_SOCKET_WRITE,
                ):
                    return
                raise
            except ValueError:
                return

    async def handle_client(
        self,
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
    ) -> None:
        """Accepts the first UDS client and relays until either side closes."""
        if self._client_connected or self._closed:
            _LOGGER.warning(
                "Rejecting unexpected extra connection on Debug IPC socket %s",
                writer.get_extra_info("sockname"),
            )
            await socket_utils.close_stream_writer(writer)
            return

        self._client_connected = True
        self._uds_writer = writer
        self._coordinator_task = asyncio.current_task()
        fidl_to_uds = asyncio.create_task(self._relay_fidl_to_uds(writer))
        uds_to_fidl = asyncio.create_task(self._relay_uds_to_fidl(reader))
        self._fidl_to_uds_task = fidl_to_uds
        self._uds_to_fidl_task = uds_to_fidl
        try:
            done, pending = await asyncio.wait(
                (fidl_to_uds, uds_to_fidl),
                return_when=asyncio.FIRST_COMPLETED,
            )
            for task in pending:
                await _cancel_and_await(task)
            for task in (*done, *pending):
                if (
                    task.done()
                    and (err := _record_task_error(task)) is not None
                ):
                    if self._relay_error is None:
                        self._relay_error = err
                    _LOGGER.warning(
                        "Debug IPC relay stopped with error: %s", err
                    )
        finally:
            try:
                await _cancel_and_await(fidl_to_uds)
                await _cancel_and_await(uds_to_fidl)
                self._uds_writer = None
                await socket_utils.close_stream_writer(writer)
            finally:
                self._relay_closed_event.set()

    async def close(self) -> None:
        """Cancels active relay tasks and closes the connected UDS writer.

        Must complete before closing the underlying `AsyncSocket` so
        `GlobalHandleWaker._unregister()` still observes a valid handle ID.
        """
        self._closed = True

        if (fidl_to_uds := self._fidl_to_uds_task) is not None:
            self._fidl_to_uds_task = None
            await _cancel_and_await(fidl_to_uds)

        if (uds_to_fidl := self._uds_to_fidl_task) is not None:
            self._uds_to_fidl_task = None
            await _cancel_and_await(uds_to_fidl)

        if (coordinator := self._coordinator_task) is not None:
            self._coordinator_task = None
            await _cancel_and_await(coordinator)

        if (writer := self._uds_writer) is not None:
            self._uds_writer = None
            await socket_utils.close_stream_writer(writer)
