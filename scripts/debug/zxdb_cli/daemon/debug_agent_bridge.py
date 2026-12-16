# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""In-process fuchsia-controller bridge between zxdb and target DebugAgent."""

import asyncio
import contextlib
import logging
import pathlib
from collections.abc import Awaitable, Callable
from typing import Any, Self, TypeVar

from daemon import (
    debug_ipc_relay,
    fc_loader,
    socket_utils,
    target_discovery,
)
from shared import cleanup

_LOGGER = logging.getLogger(__name__)

_DEBUGGER_MONIKER = "/core/debugger"
_DEFAULT_BOOTSTRAP_TIMEOUT_SECS = 30.0

_T = TypeVar("_T")


class DebugAgentBridgeError(Exception):
    """Raised when setting up the target DebugAgent or local relay fails."""


class _StoppingError(Exception):
    """Internal sentinel raised when stop_event aborts bootstrap."""


def _check_fidl_result(
    operation: str,
    response: Any,
    zx_status_cls: Any,
) -> None:
    framework_err = getattr(response, "framework_err", None)
    if framework_err is not None:
        raise DebugAgentBridgeError(
            f"{operation} failed with FIDL framework error: {framework_err}"
        )
    err = getattr(response, "err", None)
    if err is not None:
        try:
            status_text = str(zx_status_cls(err))
        except Exception:
            status_text = str(err)
        raise DebugAgentBridgeError(f"{operation} failed: {status_text}")


# Black in python_format does not yet parse PEP 695 type parameter lists.
async def _await_or_stop(  # noqa: UP047
    awaitable: Awaitable[_T],
    stop_event: asyncio.Event,
) -> _T:
    if stop_event.is_set():
        if asyncio.iscoroutine(awaitable):
            awaitable.close()
        raise _StoppingError()

    op_task = asyncio.ensure_future(awaitable)
    stop_task = asyncio.create_task(stop_event.wait())
    try:
        done, _ = await asyncio.wait(
            (op_task, stop_task),
            return_when=asyncio.FIRST_COMPLETED,
        )
        if stop_task in done and stop_event.is_set():
            raise _StoppingError()
        return op_task.result()
    finally:
        if not stop_task.done():
            stop_task.cancel()
        if not op_task.done():
            op_task.cancel()
        await asyncio.gather(stop_task, op_task, return_exceptions=True)


class DebugAgentBridge:
    """Bridges a local Unix domain socket to a remote `DebugAgent` `zx::socket`.

    Concurrency & lifecycle invariants:
        * Single-event-loop affinity: not thread-safe; all methods must be
          called on the asyncio event loop that constructed the bridge.
        * Single-client limit: only the first Unix domain socket client (the
          supervised `zxdb` process) is relayed; any subsequent connection is
          immediately rejected and closed.
        * Public attributes:
          - `relay_error`: First non-peer-closed exception encountered by
            either relay direction, or `None` on normal EOF/close.
          - `relay_closed_event`: Set once the active client relay has finished
            stopping and closed its stream writer.
    """

    def __init__(
        self,
        *,
        fc_transport_status: Any,
        owns_context: bool,
        owns_launcher: bool,
    ) -> None:
        self._fc_transport_status = fc_transport_status
        self._owns_context = owns_context
        self._owns_launcher = owns_launcher
        self._context: Any | None = None
        self._launcher_client: Any | None = None
        self._agent_client: Any | None = None
        self._async_socket: Any | None = None
        self._relay: debug_ipc_relay.DebugIpcRelay | None = None
        self._relay_closed_event = asyncio.Event()
        self._server: asyncio.AbstractServer | None = None
        self._unix_socket_path: pathlib.Path | None = None
        self._owns_socket_dir = False
        self._close_task: asyncio.Task[None] | None = None

    @property
    def relay_error(self) -> Exception | None:
        """First non-peer-closed relay error, or `None` on clean EOF/close."""
        return self._relay.relay_error if self._relay is not None else None

    @property
    def relay_closed_event(self) -> asyncio.Event:
        """Event set once the active client relay finishes shutting down."""
        return self._relay_closed_event

    @property
    def unix_socket_path(self) -> pathlib.Path:
        """Path to the bound local Unix domain socket.

        Raises:
            RuntimeError: If the bridge has not started or has been closed.
        """
        if self._unix_socket_path is None:
            raise RuntimeError("DebugAgentBridge is closed")
        return self._unix_socket_path

    @classmethod
    async def from_launcher(
        cls,
        *,
        context: Any,
        launcher_client: Any,
        fc_mod: Any,
        fidl_mod: Any,
        fdebugger_mod: Any,
        socket_dir: pathlib.Path | None,
        stop_event: asyncio.Event,
        owns_context: bool = False,
        owns_launcher: bool = False,
        bootstrap_timeout: float = _DEFAULT_BOOTSTRAP_TIMEOUT_SECS,
    ) -> Self:
        """Launches a `DebugAgent` via `launcher_client` and starts the UDS relay.

        Args:
            context: `fuchsia_controller_py.Context` used to create handles.
                Must outlive this bridge unless `owns_context=True` transfers
                ownership to the bridge (closed on `close()`).
            launcher_client: `fidl_fuchsia_debugger.LauncherClient` used to
                launch `DebugAgent`. Borrowed by default (`owns_launcher=False`)
                and only closed by `close()` when `owns_launcher=True`.
            fc_mod: Imported `fuchsia_controller_py` module.
            fidl_mod: Imported `fidl` module.
            fdebugger_mod: Imported `fidl_fuchsia_debugger` module.
            socket_dir: Optional private (mode `0700`, owned by current UID)
                directory for `agent.sock`. When `None`, untrusted, or too long
                for `AF_UNIX`, falls back to a new mode-`0700` temp directory
                that the bridge owns and removes on `close()`.
            stop_event: Event signalling daemon shutdown during bootstrap.
            owns_context: If `True`, `close()` closes `context`.
            owns_launcher: If `True`, `close()` closes `launcher_client`.
            bootstrap_timeout: Maximum bootstrap duration in seconds.

        Raises:
            DebugAgentBridgeError: If launching, connecting, or binding fails or
                times out, or if `stop_event` is set during startup.
        """
        bridge = cls(
            fc_transport_status=fc_mod.FcTransportStatus,
            owns_context=owns_context,
            owns_launcher=owns_launcher,
        )
        bridge._context = context
        bridge._launcher_client = launcher_client
        await bridge._run_bootstrap(
            bridge._bootstrap_agent_and_server(
                fc_mod=fc_mod,
                fidl_mod=fidl_mod,
                fdebugger_mod=fdebugger_mod,
                socket_dir=socket_dir,
                stop_event=stop_event,
            ),
            bootstrap_timeout=bootstrap_timeout,
        )
        return bridge

    @classmethod
    async def start(
        cls,
        *,
        socket_dir: pathlib.Path | None,
        stop_event: asyncio.Event,
        on_fc_imported: Callable[[], None] | None = None,
        bootstrap_timeout: float = _DEFAULT_BOOTSTRAP_TIMEOUT_SECS,
    ) -> Self:
        """Connects to `/core/debugger`, launches a `DebugAgent`, and binds UDS.

        Owns the created `Context` and `LauncherClient` and closes both in
        `close()`.

        Args:
            socket_dir: Optional private (mode `0700`, owned by current UID)
                directory for `agent.sock`. Falls back to a bridge-owned
                mode-`0700` temp directory when `None`, untrusted, or too long.
            stop_event: Event signalling daemon shutdown during bootstrap.
            on_fc_imported: Optional synchronous callback invoked on the first
                process load of `fuchsia_controller_internal` /
                `fuchsia_controller_py` (even if a subsequent FIDL import
                fails), allowing callers to reinstall asyncio signal handlers.
            bootstrap_timeout: Maximum bootstrap duration in seconds.

        Raises:
            DebugAgentBridgeError: If target resolution, FDomain connection,
                FIDL launch/connect, or UDS bind fails.
        """
        try:
            mods = fc_loader.import_fc_modules(on_fc_imported)
        except ImportError as exc:
            raise DebugAgentBridgeError(
                f"Failed to import fuchsia-controller modules: {exc}"
            ) from exc

        bridge = cls(
            fc_transport_status=mods.fc.FcTransportStatus,
            owns_context=True,
            owns_launcher=True,
        )

        async def _connect_and_bootstrap() -> None:
            target = await _await_or_stop(
                target_discovery.resolve_target_specifier(), stop_event
            )
            context = await _await_or_stop(
                asyncio.to_thread(mods.fc.Context.detect, target=target),
                stop_event,
            )
            bridge._context = context
            launcher_ch = await _await_or_stop(
                asyncio.to_thread(
                    context.connect_device_proxy,
                    _DEBUGGER_MONIKER,
                    mods.fdebugger.LauncherMarker,
                ),
                stop_event,
            )
            bridge._launcher_client = mods.fdebugger.LauncherClient(launcher_ch)
            await bridge._bootstrap_agent_and_server(
                fc_mod=mods.fc,
                fidl_mod=mods.fidl,
                fdebugger_mod=mods.fdebugger,
                socket_dir=socket_dir,
                stop_event=stop_event,
            )

        await bridge._run_bootstrap(
            _connect_and_bootstrap(),
            bootstrap_timeout=bootstrap_timeout,
        )
        return bridge

    async def close(self) -> None:
        """Idempotently shuts down the relay, FIDL handles, and Unix socket."""
        if self._close_task is None:
            self._close_task = asyncio.create_task(self._close_impl())
        await cleanup.await_shielded_cleanup(
            self._close_task, _LOGGER, "DebugAgentBridge cleanup failed"
        )

    async def _run_bootstrap(
        self,
        bootstrap_coro: Awaitable[None],
        *,
        bootstrap_timeout: float,
    ) -> None:
        try:
            async with asyncio.timeout(bootstrap_timeout):
                await bootstrap_coro
        except _StoppingError as exc:
            await self.close()
            raise DebugAgentBridgeError("Daemon stopping") from exc
        except TimeoutError as exc:
            await self.close()
            raise DebugAgentBridgeError(
                f"Timed out after {bootstrap_timeout}s connecting to "
                f"{_DEBUGGER_MONIKER}"
            ) from exc
        except target_discovery.TargetDiscoveryError as exc:
            await self.close()
            raise DebugAgentBridgeError(str(exc)) from exc
        except DebugAgentBridgeError:
            await self.close()
            raise
        except asyncio.CancelledError:
            await self.close()
            raise
        except Exception as exc:
            await self.close()
            raise DebugAgentBridgeError(
                f"Failed to start DebugAgent bridge: {exc}"
            ) from exc

    async def _bootstrap_agent_and_server(
        self,
        *,
        fc_mod: Any,
        fidl_mod: Any,
        fdebugger_mod: Any,
        socket_dir: pathlib.Path | None,
        stop_event: asyncio.Event,
    ) -> None:
        assert self._context is not None
        assert self._launcher_client is not None

        agent_client_ch, agent_server_ch = await _await_or_stop(
            asyncio.to_thread(self._context.channel_create), stop_event
        )
        self._agent_client = fdebugger_mod.DebugAgentClient(agent_client_ch)
        try:
            if stop_event.is_set():
                raise _StoppingError()
            raw_agent = agent_server_ch.take()
            try:
                launch_coro = self._launcher_client.launch(
                    agent=raw_agent,
                    options=fdebugger_mod.LaunchOptions(),
                )
            except BaseException:
                with contextlib.suppress(Exception):
                    fc_mod.Handle(raw_agent).close()
                raise
            launch_resp = await _await_or_stop(launch_coro, stop_event)
        finally:
            agent_server_ch.close()
        _check_fidl_result(
            "fuchsia.debugger.Launcher.Launch",
            launch_resp,
            fc_mod.ZxStatus,
        )

        local_sock, remote_sock = await _await_or_stop(
            asyncio.to_thread(self._context.socket_create), stop_event
        )
        self._async_socket = fidl_mod.AsyncSocket(local_sock)
        try:
            if stop_event.is_set():
                raise _StoppingError()
            raw_sock = remote_sock.take()
            try:
                connect_coro = self._agent_client.connect(socket=raw_sock)
            except BaseException:
                with contextlib.suppress(Exception):
                    fc_mod.Handle(raw_sock).close()
                raise
            connect_resp = await _await_or_stop(connect_coro, stop_event)
        finally:
            remote_sock.close()
        _check_fidl_result(
            "fuchsia.debugger.DebugAgent.Connect",
            connect_resp,
            fc_mod.ZxStatus,
        )

        self._relay = debug_ipc_relay.DebugIpcRelay(
            async_socket=self._async_socket,
            fc_transport_status=self._fc_transport_status,
            relay_closed_event=self._relay_closed_event,
        )
        (
            self._server,
            self._unix_socket_path,
            self._owns_socket_dir,
        ) = await _await_or_stop(
            socket_utils.bind_agent_unix_server(
                self._relay.handle_client, socket_dir
            ),
            stop_event,
        )

    async def _close_impl(self) -> None:
        # Stop accepting new connections first, then tear down active client
        # relays and close the writer *before* awaiting `server.wait_closed()`,
        # because Python 3.12+ blocks `wait_closed()` until client transports
        # close.
        server = self._server
        self._server = None
        if server is not None:
            server.close()

        if self._relay is not None:
            await self._relay.close()

        if server is not None:
            await socket_utils.close_unix_server(server)

        if (async_socket := self._async_socket) is not None:
            self._async_socket = None
            with contextlib.suppress(Exception):
                async_socket.socket.close()

        if (agent_client := self._agent_client) is not None:
            self._agent_client = None
            with contextlib.suppress(Exception):
                agent_client.close_cleanly()

        if (launcher_client := self._launcher_client) is not None:
            self._launcher_client = None
            if self._owns_launcher:
                with contextlib.suppress(Exception):
                    launcher_client.close_cleanly()

        if (context := self._context) is not None:
            self._context = None
            if self._owns_context:
                with contextlib.suppress(Exception):
                    context.close()

        if (sock_path := self._unix_socket_path) is not None:
            owns_dir = self._owns_socket_dir
            self._unix_socket_path = None
            self._owns_socket_dir = False
            socket_utils.unlink_agent_socket(sock_path, owns_dir)
