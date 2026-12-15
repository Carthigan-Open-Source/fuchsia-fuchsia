# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import os
import pathlib
import stat
import tempfile
import time
import types
import unittest
from typing import Any
from unittest import mock

import fidl
import fidl_fuchsia_debugger as fdebugger
import fuchsia_controller_py as fc
from daemon import debug_agent_bridge, fc_loader, target_discovery


class _FakeDebugAgentServer(fdebugger.DebugAgentServer):
    def __init__(
        self,
        channel: fc.Channel,
        *,
        connect_error: int | None = None,
    ) -> None:
        super().__init__(channel)
        self._connect_error = connect_error
        self.connected_socket: fc.Socket | None = None
        self.connected_event = asyncio.Event()

    def connect(
        self, request: fdebugger.DebugAgentConnectRequest
    ) -> fdebugger.DebugAgentServer.ConnectResponse:
        sock = fc.Socket(request.socket)
        if self._connect_error is not None:
            sock.close()
            return fidl.DomainError(self._connect_error)
        self.connected_socket = sock
        self.connected_event.set()
        return None

    def get_attached_processes(
        self, request: fdebugger.DebugAgentGetAttachedProcessesRequest
    ) -> None:
        raise NotImplementedError

    def attach_to(
        self, request: fdebugger.Filter
    ) -> fdebugger.DebugAgentServer.AttachToResponse:
        raise NotImplementedError

    def get_process_info(
        self, request: fdebugger.DebugAgentGetProcessInfoRequest
    ) -> fdebugger.DebugAgentServer.GetProcessInfoResponse:
        raise NotImplementedError

    def get_minidumps(
        self, request: fdebugger.DebugAgentGetMinidumpsRequest
    ) -> fdebugger.DebugAgentServer.GetMinidumpsResponse:
        raise NotImplementedError

    def dump(
        self, request: fdebugger.DebugAgentDumpRequest
    ) -> fdebugger.DebugAgentServer.DumpResponse:
        raise NotImplementedError


class _FakeLauncherServer(fdebugger.LauncherServer):
    def __init__(
        self,
        channel: fc.Channel,
        *,
        launch_error: int | None = None,
        connect_error: int | None = None,
    ) -> None:
        super().__init__(channel)
        self._launch_error = launch_error
        self._connect_error = connect_error
        self.agent_server: _FakeDebugAgentServer | None = None
        self.agent_serve_task: asyncio.Task[None] | None = None
        self.agent_closed_event = asyncio.Event()

    def launch(
        self, request: fdebugger.LauncherLaunchRequest
    ) -> fdebugger.LauncherServer.LaunchResponse:
        agent_ch = fc.Channel(request.agent)
        if self._launch_error is not None:
            agent_ch.close()
            return fidl.DomainError(self._launch_error)
        server = _FakeDebugAgentServer(
            agent_ch, connect_error=self._connect_error
        )
        self.agent_server = server

        async def _serve_until_closed() -> None:
            try:
                await server.serve()
            finally:
                self.agent_closed_event.set()

        self.agent_serve_task = asyncio.create_task(_serve_until_closed())
        return None

    def get_agents(self, request: fdebugger.LauncherGetAgentsRequest) -> None:
        raise NotImplementedError


class DebugAgentBridgeFidlTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        fidl.GlobalHandleWaker()._reset_for_testing()
        self.ctx = fc.Context(target="")
        self.launcher_tasks: list[asyncio.Task[None]] = []
        self.launcher_servers: list[_FakeLauncherServer] = []
        self.loop_exceptions: list[dict[str, Any]] = []
        loop = asyncio.get_running_loop()
        orig_handler = loop.get_exception_handler()
        self.addCleanup(loop.set_exception_handler, orig_handler)
        loop.set_exception_handler(
            lambda _loop, context: self.loop_exceptions.append(context)
        )

    async def asyncTearDown(self) -> None:
        for server in self.launcher_servers:
            if (
                server.agent_serve_task is not None
                and not server.agent_serve_task.done()
            ):
                server.agent_serve_task.cancel()
                await asyncio.gather(
                    server.agent_serve_task, return_exceptions=True
                )
            if (
                server.agent_server is not None
                and server.agent_server.connected_socket is not None
            ):
                server.agent_server.connected_socket.close()
        for task in self.launcher_tasks:
            if not task.done():
                task.cancel()
        if self.launcher_tasks:
            await asyncio.gather(*self.launcher_tasks, return_exceptions=True)
        self.ctx.close()
        self.assertSequenceEqual(self.loop_exceptions, ())

    def _start_launcher(
        self,
        *,
        launch_error: int | None = None,
        connect_error: int | None = None,
    ) -> tuple[fdebugger.LauncherClient, _FakeLauncherServer]:
        client_ch, server_ch = self.ctx.channel_create()
        server = _FakeLauncherServer(
            server_ch,
            launch_error=launch_error,
            connect_error=connect_error,
        )
        self.launcher_servers.append(server)
        self.launcher_tasks.append(asyncio.create_task(server.serve()))
        return fdebugger.LauncherClient(client_ch), server

    async def _start_bridge(
        self,
        launcher_client: fdebugger.LauncherClient,
        *,
        socket_dir: pathlib.Path | None = None,
        stop_event: asyncio.Event | None = None,
        owns_launcher: bool = False,
        bootstrap_timeout: float = 30.0,
    ) -> debug_agent_bridge.DebugAgentBridge:
        bridge = await debug_agent_bridge.DebugAgentBridge.from_launcher(
            context=self.ctx,
            launcher_client=launcher_client,
            fc_mod=fc,
            fidl_mod=fidl,
            fdebugger_mod=fdebugger,
            socket_dir=socket_dir,
            stop_event=stop_event
            if stop_event is not None
            else asyncio.Event(),
            owns_launcher=owns_launcher,
            bootstrap_timeout=bootstrap_timeout,
        )
        self.addAsyncCleanup(bridge.close)
        return bridge

    async def test_bidirectional_relay_and_agent_lifetime(self) -> None:
        launcher_client, launcher_server = self._start_launcher()
        bridge = await self._start_bridge(launcher_client)
        sock_path = bridge.unix_socket_path
        tmp_dir = sock_path.parent
        self.assertEqual(stat.S_IMODE(os.lstat(tmp_dir).st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(os.lstat(sock_path).st_mode), 0o600)

        assert launcher_server.agent_server is not None
        await asyncio.wait_for(
            launcher_server.agent_server.connected_event.wait(), timeout=2.0
        )
        assert launcher_server.agent_server.connected_socket is not None
        remote_async_sock = fidl.AsyncSocket(
            launcher_server.agent_server.connected_socket
        )

        reader, writer = await asyncio.open_unix_connection(sock_path)
        try:
            payload_to_target = bytes(range(256)) * 40
            payload_to_host = b"debug-ipc-reply:" + bytes(range(128)) * 32

            async def _read_exact_from_remote(expected_len: int) -> bytes:
                received = bytearray()
                while len(received) < expected_len:
                    received.extend(await remote_async_sock.read())
                return bytes(received)

            remote_read_task = asyncio.create_task(
                _read_exact_from_remote(len(payload_to_target))
            )
            writer.write(payload_to_target)
            await writer.drain()
            await asyncio.to_thread(remote_async_sock.write, payload_to_host)

            got_on_target, got_on_host = await asyncio.wait_for(
                asyncio.gather(
                    remote_read_task,
                    reader.readexactly(len(payload_to_host)),
                ),
                timeout=5.0,
            )
            self.assertEqual(got_on_target, payload_to_target)
            self.assertEqual(got_on_host, payload_to_host)

            # DebugAgent channel stays open while the session is active.
            self.assertFalse(launcher_server.agent_closed_event.is_set())
        finally:
            writer.close()
            await writer.wait_closed()

        await bridge.close()
        await asyncio.wait_for(
            launcher_server.agent_closed_event.wait(), timeout=2.0
        )
        self.assertFalse(sock_path.exists())
        self.assertFalse(tmp_dir.exists())
        with self.assertRaises(RuntimeError):
            _ = bridge.unix_socket_path
        # Borrowed launcher_client remains open when owns_launcher=False.
        await asyncio.sleep(0.02)
        self.assertFalse(self.launcher_tasks[-1].done())
        # Idempotent close.
        await bridge.close()

    async def test_target_socket_close_signals_uds_eof(self) -> None:
        launcher_client, launcher_server = self._start_launcher()
        bridge = await self._start_bridge(launcher_client)
        self.addAsyncCleanup(bridge.close)

        reader, writer = await asyncio.open_unix_connection(
            bridge.unix_socket_path
        )
        try:
            assert launcher_server.agent_server is not None
            assert launcher_server.agent_server.connected_socket is not None
            launcher_server.agent_server.connected_socket.close()
            eof = await asyncio.wait_for(reader.read(16), timeout=2.0)
            self.assertEqual(eof, b"")
            await asyncio.wait_for(
                bridge.relay_closed_event.wait(), timeout=2.0
            )
            self.assertIsNone(bridge.relay_error)
        finally:
            writer.close()
            await writer.wait_closed()

    async def test_close_while_reading_has_no_unregister_error(self) -> None:
        launcher_client, _launcher_server = self._start_launcher()
        bridge = await self._start_bridge(launcher_client)

        reader, writer = await asyncio.open_unix_connection(
            bridge.unix_socket_path
        )
        try:
            # Yield so the FIDL-to-UDS relay enters wait_ready().
            await asyncio.sleep(0.05)
            started = time.monotonic()
            await bridge.close()
            elapsed = time.monotonic() - started
            # Closing while a client is connected should tear down the relay
            # before awaiting server.wait_closed() rather than stalling 0.5s.
            self.assertLess(elapsed, 0.4)
            await asyncio.wait_for(
                bridge.relay_closed_event.wait(), timeout=2.0
            )
            eof = await asyncio.wait_for(reader.read(16), timeout=2.0)
            self.assertEqual(eof, b"")
        finally:
            writer.close()
            await writer.wait_closed()

    async def test_extra_uds_connection_is_rejected(self) -> None:
        launcher_client, launcher_server = self._start_launcher()
        bridge = await self._start_bridge(launcher_client)
        self.addAsyncCleanup(bridge.close)

        assert launcher_server.agent_server is not None
        assert launcher_server.agent_server.connected_socket is not None
        remote_async_sock = fidl.AsyncSocket(
            launcher_server.agent_server.connected_socket
        )

        primary_reader, primary_writer = await asyncio.open_unix_connection(
            bridge.unix_socket_path
        )
        extra_reader, extra_writer = await asyncio.open_unix_connection(
            bridge.unix_socket_path
        )
        try:
            self.assertEqual(
                await asyncio.wait_for(extra_reader.read(16), timeout=2.0),
                b"",
            )
            await asyncio.to_thread(remote_async_sock.write, b"still-alive")
            self.assertEqual(
                await asyncio.wait_for(
                    primary_reader.readexactly(len(b"still-alive")),
                    timeout=2.0,
                ),
                b"still-alive",
            )
        finally:
            extra_writer.close()
            await extra_writer.wait_closed()
            primary_writer.close()
            await primary_writer.wait_closed()

    async def test_session_socket_dir_preserved_on_close(self) -> None:
        launcher_client, _launcher_server = self._start_launcher()
        with tempfile.TemporaryDirectory(dir="/tmp") as session_dir:
            session_path = pathlib.Path(session_dir)
            os.chmod(session_path, 0o700)
            bridge = await self._start_bridge(
                launcher_client, socket_dir=session_path
            )
            self.assertEqual(
                bridge.unix_socket_path, session_path / "agent.sock"
            )
            self.assertTrue(bridge.unix_socket_path.exists())
            await bridge.close()
            self.assertFalse((session_path / "agent.sock").exists())
            self.assertTrue(session_path.is_dir())

    async def test_insecure_socket_dir_falls_back_to_tmp(self) -> None:
        launcher_client, _launcher_server = self._start_launcher()
        with tempfile.TemporaryDirectory(dir="/tmp") as insecure_dir:
            insecure_path = pathlib.Path(insecure_dir)
            os.chmod(insecure_path, 0o755)
            bridge = await self._start_bridge(
                launcher_client, socket_dir=insecure_path
            )
            sock_path = bridge.unix_socket_path
            self.assertNotEqual(sock_path.parent, insecure_path)
            self.assertEqual(
                stat.S_IMODE(os.lstat(sock_path.parent).st_mode), 0o700
            )
            await bridge.close()
            self.assertFalse(sock_path.exists())
            self.assertFalse(sock_path.parent.exists())

    async def test_long_socket_dir_falls_back_to_tmp(self) -> None:
        launcher_client, _launcher_server = self._start_launcher()
        with tempfile.TemporaryDirectory(dir="/tmp") as base_dir:
            deep_dir = pathlib.Path(base_dir) / ("a" * 50) / ("b" * 50)
            deep_dir.mkdir(parents=True)
            bridge = await self._start_bridge(
                launcher_client, socket_dir=deep_dir
            )
            sock_path = bridge.unix_socket_path
            self.assertNotEqual(sock_path.parent, deep_dir)
            self.assertTrue(sock_path.exists())
            await bridge.close()
            self.assertFalse(sock_path.exists())
            self.assertFalse(sock_path.parent.exists())

    async def test_launch_error_raises_bridge_error_with_status(self) -> None:
        launcher_client, _launcher_server = self._start_launcher(
            launch_error=fc.ZxStatus.ZX_ERR_INTERNAL
        )
        with self.assertRaises(debug_agent_bridge.DebugAgentBridgeError) as cm:
            await self._start_bridge(launcher_client)
        self.assertIn("Launcher.Launch", str(cm.exception))
        self.assertIn("ZX_ERR_INTERNAL", str(cm.exception))

    async def test_connect_error_raises_bridge_error_with_status(self) -> None:
        launcher_client, launcher_server = self._start_launcher(
            connect_error=fc.ZxStatus.ZX_ERR_ALREADY_BOUND
        )
        with self.assertRaises(debug_agent_bridge.DebugAgentBridgeError) as cm:
            await self._start_bridge(launcher_client)
        self.assertIn("DebugAgent.Connect", str(cm.exception))
        self.assertIn("ZX_ERR_ALREADY_BOUND", str(cm.exception))
        await asyncio.wait_for(
            launcher_server.agent_closed_event.wait(), timeout=2.0
        )

    async def test_bootstrap_stops_when_stop_event_preset(self) -> None:
        launcher_client, launcher_server = self._start_launcher()
        stop_event = asyncio.Event()
        stop_event.set()
        with self.assertRaisesRegex(
            debug_agent_bridge.DebugAgentBridgeError, "Daemon stopping"
        ):
            await self._start_bridge(launcher_client, stop_event=stop_event)
        self.assertIsNone(launcher_server.agent_server)

    async def test_bootstrap_timeout_raises_bridge_error(self) -> None:
        client_ch, server_ch = self.ctx.channel_create()
        self.addCleanup(server_ch.close)
        launcher_client = fdebugger.LauncherClient(client_ch)
        self.addCleanup(launcher_client.close_cleanly)
        with self.assertRaisesRegex(
            debug_agent_bridge.DebugAgentBridgeError,
            "Timed out after",
        ):
            await self._start_bridge(launcher_client, bootstrap_timeout=0.05)

    async def test_non_peer_closed_relay_error_recorded(self) -> None:
        launcher_client, _launcher_server = self._start_launcher()
        bridge = await self._start_bridge(launcher_client)

        async def _boom_read() -> bytes:
            raise RuntimeError("transport exploded")

        assert bridge._async_socket is not None
        with mock.patch.object(
            bridge._async_socket, "read", side_effect=_boom_read
        ):
            _reader, writer = await asyncio.open_unix_connection(
                bridge.unix_socket_path
            )
            try:
                await asyncio.wait_for(
                    bridge.relay_closed_event.wait(), timeout=2.0
                )
            finally:
                writer.close()
                await writer.wait_closed()
        self.assertIsInstance(bridge.relay_error, RuntimeError)
        self.assertIn("transport exploded", str(bridge.relay_error))

    async def test_start_connects_owns_context_and_closes_on_cleanup(
        self,
    ) -> None:
        launcher_ch, launcher_server_ch = self.ctx.channel_create()
        launcher_server = _FakeLauncherServer(launcher_server_ch)
        self.launcher_servers.append(launcher_server)
        self.launcher_tasks.append(asyncio.create_task(launcher_server.serve()))
        fake_ctx = mock.MagicMock()
        fake_ctx.connect_device_proxy.return_value = launcher_ch
        fake_ctx.channel_create.side_effect = self.ctx.channel_create
        fake_ctx.socket_create.side_effect = self.ctx.socket_create

        fake_fc_mod = types.SimpleNamespace(
            FcTransportStatus=fc.FcTransportStatus,
            ZxStatus=fc.ZxStatus,
            Handle=fc.Handle,
            Context=types.SimpleNamespace(
                detect=mock.Mock(return_value=fake_ctx)
            ),
        )
        fake_mods = fc_loader.FcModules(
            fc=fake_fc_mod, fidl=fidl, fdebugger=fdebugger
        )
        with (
            mock.patch.object(
                fc_loader,
                "import_fc_modules",
                return_value=fake_mods,
            ),
            mock.patch.object(
                target_discovery,
                "resolve_target_specifier",
                new=mock.AsyncMock(return_value="fuchsia-target"),
            ),
        ):
            bridge = await debug_agent_bridge.DebugAgentBridge.start(
                socket_dir=None,
                stop_event=asyncio.Event(),
            )
            self.addAsyncCleanup(bridge.close)
            fake_fc_mod.Context.detect.assert_called_once_with(
                target="fuchsia-target"
            )
            fake_ctx.connect_device_proxy.assert_called_once_with(
                "/core/debugger", fdebugger.LauncherMarker
            )
            await bridge.close()
            fake_ctx.close.assert_called_once()
            await asyncio.wait_for(
                launcher_server.agent_closed_event.wait(), timeout=2.0
            )


if __name__ == "__main__":
    unittest.main()
