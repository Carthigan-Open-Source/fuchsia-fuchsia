# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import concurrent.futures
import contextlib
import errno
import fcntl
import json
import os
import pathlib
import shutil
import signal
import socket
import stat
import tempfile
import threading
import types
import unittest
from collections.abc import (
    AsyncIterator,
    Callable,
    Iterator,
    Mapping,
    Sequence,
)
from typing import Any
from unittest import mock
from unittest.mock import AsyncMock, Mock, patch

import build_dir
import daemon.daemon as daemon_mod
import daemon.debug_agent_bridge as bridge_mod
import daemon.host_env as host_env
import daemon.socket_utils as socket_utils
import daemon.target_repo as target_repo_mod
from async_utils.command import AsyncCommand, AsyncCommandError, CommandOutput
from daemon import constants
from daemon.daemon import CommandHandlerRegistry, Daemon
from daemon.state import Process, Thread
from daemon.tests.helpers import DaemonTestCase
from pydap.client import DapError
from pydap.models import AttachRequestArguments, PauseArguments
from pydap.models import Response as DapResponse
from shared import session
from shared.protocol import PROTOCOL_VERSION, BaseRequest, Response
from shared.protocol import start as start_proto
from shared.protocol.attach import AttachRequest
from shared.protocol.continue_request import ContinueRequest
from shared.protocol.start import StartRequest
from zxdb_dap import ZxdbDapClient, ZxdbPauseArguments


def _make_mock_dap_proc(
    exit_event: asyncio.Event | None = None,
    return_code: int = 0,
    *,
    started: asyncio.Event | None = None,
    release: asyncio.Event | None = None,
    cancelled: asyncio.Event | None = None,
) -> mock.NonCallableMock:
    mock_dap_proc = mock.create_autospec(
        AsyncCommand, instance=True, spec_set=True
    )
    assert isinstance(mock_dap_proc, mock.NonCallableMock)
    wait_event = release if release is not None else exit_event
    if wait_event is not None:

        async def wait_for_exit() -> CommandOutput:
            if started is not None:
                started.set()
            try:
                await wait_event.wait()
            except asyncio.CancelledError:
                if cancelled is not None:
                    cancelled.set()
                raise
            return CommandOutput("", "", return_code, 0.1, None)

        mock_dap_proc.run_to_completion.side_effect = wait_for_exit
    if exit_event is not None:
        mock_dap_proc.terminate.side_effect = exit_event.set
    return mock_dap_proc


def _make_connected_daemon(
    *, dap_ready: bool = True
) -> tuple[Daemon, mock.Mock, mock.Mock]:
    daemon = Daemon(port=15678)
    daemon.connect_to_existing = True
    if dap_ready:
        daemon.dap_ready_event.set()
    mock_writer = mock.create_autospec(
        asyncio.StreamWriter, instance=True, spec_set=True
    )
    daemon.zxdb_writer = mock_writer
    mock_dap_client = mock.create_autospec(
        ZxdbDapClient, instance=True, spec_set=True
    )
    mock_dap_client.close.return_value = None
    daemon.dap_client = mock_dap_client
    return daemon, mock_dap_client, mock_writer


def _make_uds_streams(
    request_line: bytes,
) -> tuple[mock.Mock, mock.Mock]:
    mock_reader = mock.create_autospec(
        asyncio.StreamReader, instance=True, spec_set=True
    )
    mock_reader.readline.return_value = request_line
    mock_writer = mock.create_autospec(
        asyncio.StreamWriter, instance=True, spec_set=True
    )
    return mock_reader, mock_writer


def _make_disconnecting_uds_streams(
    request_line: bytes,
) -> tuple[mock.Mock, mock.Mock, asyncio.Event]:
    disconnect_gate = asyncio.Event()

    async def blocking_read(_n: int = -1) -> bytes:
        await disconnect_gate.wait()
        return b""

    mock_reader, mock_writer = _make_uds_streams(request_line)
    mock_reader.read.side_effect = blocking_read
    mock_writer.wait_closed.side_effect = ConnectionResetError("eof")
    return mock_reader, mock_writer, disconnect_gate


async def _own_target_repo(
    target_repo: target_repo_mod.TargetRepoManager,
    mock_package_server: mock.Mock,
    repo_name: str,
) -> None:
    ok_output = CommandOutput("", "", 0, 0.1, None)
    mock_package_server.ephemeral_repository_name.return_value = repo_name
    mock_package_server.get_running_server_names.return_value = frozenset(
        {repo_name}
    )
    mock_package_server.get_registered_fuchsia_repo_names.return_value = (
        frozenset({repo_name})
    )
    mock_package_server.deregister.return_value = ok_output
    mock_package_server.stop.return_value = ok_output
    await target_repo.ensure_serving()
    mock_package_server.ephemeral_repository_name.reset_mock(
        return_value=True, side_effect=True
    )
    mock_package_server.get_running_server_names.reset_mock(
        return_value=True, side_effect=True
    )
    mock_package_server.get_registered_fuchsia_repo_names.reset_mock(
        return_value=True, side_effect=True
    )


class TestDaemonCore(DaemonTestCase):
    async def test_register_and_handle(self) -> None:
        registry = CommandHandlerRegistry()

        async def mock_handler(_req: BaseRequest[Any]) -> Response[Any]:
            return Response(success=True, body={"data": "handled"})

        registry.register("test_cmd", mock_handler)

        resp = await registry.handle(
            "test_cmd", BaseRequest[Any](command="test_cmd")
        )

        self.assertTrue(resp.success)
        self.assertEqual(resp.body, {"data": "handled"})

    async def test_unknown_command(self) -> None:
        registry = CommandHandlerRegistry()
        resp = await registry.handle(
            "unknown", BaseRequest[Any](command="unknown")
        )

        self.assertFalse(resp.success)
        self.assertIsNotNone(resp.message)
        self.assertIn("Unknown command", resp.message or "")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_request_waits_for_startup_lock_instead_of_failing(
        self, mock_dap_client_class: Mock
    ) -> None:
        """Verifies requests arriving while start is executing wait on _command_lock.

        Otherwise, it would show "Not connected to zxdb DAP server" because of an uninitialized zxdb_writer.
        """
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = None  # DAP server not yet connected

        mock_dap_client = mock_dap_client_class.return_value
        mock_dap_client.attach = AsyncMock(
            return_value=Mock(dump_dap=lambda: {"success": True})
        )

        # Acquire the command lock during simulated start initialization
        await daemon._command_lock.acquire()

        # Release the lock after simulated DAP connection delay
        async def complete_dap_startup_after_delay() -> None:
            await asyncio.sleep(0.05)
            daemon.zxdb_writer = Mock()
            daemon._command_lock.release()

        startup_task = asyncio.create_task(complete_dap_startup_after_delay())

        # Dispatch an operational command while startup is still locked.
        # It should block for 50ms, acquire the lock after startup completes, and succeed.
        req = AttachRequest(filter="my_process")
        async with daemon._command_lock:
            resp = await daemon.registry.handle("attach", req)

        self.assertTrue(resp.success)
        mock_dap_client.attach.assert_called_once()
        await startup_task

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_commands_execute_in_strict_fifo_order(
        self, mock_dap_client_class: Mock
    ) -> None:
        """Verifies multiple commands arriving concurrently execute in FIFO order without interleaving."""
        execution_log: list[str] = []

        async def delayed_attach_side_effect(
            *_args: Any, **_kwargs: Any
        ) -> Mock:
            execution_log.append("attach_start")
            await asyncio.sleep(0.05)
            execution_log.append("attach_end")
            return Mock(dump_dap=lambda: {"success": True})

        async def continue_side_effect(*_args: Any, **_kwargs: Any) -> Mock:
            execution_log.append("continue_start")
            await asyncio.sleep(0.01)
            execution_log.append("continue_end")
            return Mock(dump_dap=lambda: {"success": True})

        mock_dap_client = mock_dap_client_class.return_value
        mock_dap_client.attach = AsyncMock(
            side_effect=delayed_attach_side_effect
        )
        mock_dap_client.continue_thread = AsyncMock(
            side_effect=continue_side_effect
        )

        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock()

        async def dispatch(cmd: str, req: Any) -> Response[Any]:
            async with daemon._command_lock:
                return await daemon.registry.handle(cmd, req)

        # Launch attach first (takes 50ms)
        task1 = asyncio.create_task(
            dispatch("attach", AttachRequest(filter="proc1"))
        )
        # Ensure task1 acquires the lock first
        await asyncio.sleep(0.005)
        # Launch continue second (takes 10ms); should wait for attach to finish
        task2 = asyncio.create_task(
            dispatch("continue", ContinueRequest(thread_id=1))
        )

        resp1, resp2 = await asyncio.gather(task1, task2)

        self.assertTrue(resp1.success)
        self.assertTrue(resp2.success)
        self.assertEqual(
            execution_log,
            ["attach_start", "attach_end", "continue_start", "continue_end"],
        )

    def test_update_resumed_threads_single_thread_none_raises(self) -> None:
        daemon = Daemon(port=15678)
        with self.assertRaises(ValueError) as ctx:
            daemon.update_resumed_threads(None, single_thread=True)
        self.assertIn(
            "Single thread resumed without providing thread_id!",
            str(ctx.exception),
        )

    def test_process_resume(self) -> None:
        daemon = Daemon(port=15678)
        proc = daemon.get_or_create_process(1234)
        thread1 = daemon.get_or_create_thread(1, process_id=1234)
        thread2 = daemon.get_or_create_thread(2, process_id=1234)
        thread1.is_stopped = True
        thread2.is_stopped = True
        self.assertTrue(proc.all_threads_stopped)

        proc.resume()
        self.assertFalse(thread1.is_stopped)
        self.assertFalse(thread2.is_stopped)
        self.assertFalse(proc.all_threads_stopped)

    def test_thread_resume(self) -> None:
        daemon = Daemon(port=15678)
        thread = daemon.get_or_create_thread(1, process_id=1234)
        thread.is_stopped = True

        thread.resume()
        self.assertFalse(thread.is_stopped)

    def test_thread_resume_without_process(self) -> None:
        daemon = Daemon(port=15678)
        thread = daemon.get_or_create_thread(1)
        thread.is_stopped = True

        thread.resume()
        self.assertFalse(thread.is_stopped)

    async def test_update_thread_cache_evicts_stale_threads(self) -> None:
        daemon = Daemon(port=15678)
        daemon.get_or_create_thread(1, process_id=1234)
        daemon.get_or_create_thread(2, process_id=1234)
        daemon.get_or_create_thread(3, process_id=5678)

        mock_thread1 = Mock()
        mock_thread1.id = 1
        mock_thread1.process_id = 1234

        daemon.update_thread_cache([mock_thread1])

        self.assertEqual(list(daemon.threads.keys()), [1])
        assert daemon.threads[1].process is not None
        self.assertEqual(daemon.threads[1].process.id, 1234)

    def test_thread_and_process_equality(self) -> None:
        p1 = Process(id=123, name="p1")
        t1 = Thread(id=1, name="t1", is_stopped=False, process=p1)
        p1.threads[1] = t1

        p2 = Process(id=123, name="p2")
        t2 = Thread(id=1, name="t2", is_stopped=True, process=p2)
        p2.threads[1] = t2

        # Verify comparisons succeed without recursion error and match on ID only.
        self.assertEqual(t1, t2)
        self.assertEqual(p1, p2)

        t3 = Thread(id=2, process=p1)
        p3 = Process(id=456)
        self.assertNotEqual(t1, t3)
        self.assertNotEqual(p1, p3)

    def test_update_resumed_threads_clears_orphan_threads(self) -> None:
        """Verifies whole-system resume clears stopped state on orphan threads."""
        daemon = Daemon(port=15678)
        bound_thread = daemon.get_or_create_thread(
            101, process_id=1001, is_stopped=True
        )
        orphan_thread = daemon.get_or_create_thread(
            102, process_id=None, is_stopped=True
        )
        self.assertTrue(bound_thread.is_stopped)
        self.assertTrue(orphan_thread.is_stopped)

        daemon.update_resumed_threads(thread_id=101, single_thread=False)

        self.assertFalse(bound_thread.is_stopped)
        self.assertFalse(orphan_thread.is_stopped)

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_ensure_process_stopped_already_stopped(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = Daemon(port=15678)
        daemon.get_or_create_process(12345)
        daemon.get_or_create_thread(1, process_id=12345).is_stopped = True

        await daemon.ensure_process_stopped(12345)
        mock_dap_client.zxdb_pause_process.assert_not_called()

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_ensure_process_stopped_failure(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value

        mock_dap_client.zxdb_pause_process = AsyncMock(
            return_value=DapResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=False,
                message="Process not found",
            )
        )

        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock()

        with self.assertRaises(Exception) as ctx:
            await daemon.ensure_process_stopped(12345)
        self.assertIn("Process not found", str(ctx.exception))

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_ensure_process_stopped_when_not_stopped(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value

        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock()
        proc = daemon.get_or_create_process(12345)
        thread = daemon.get_or_create_thread(1, process_id=12345)
        self.assertFalse(proc.all_threads_stopped)

        async def mock_pause_side_effect(
            args: ZxdbPauseArguments,
        ) -> DapResponse:
            assert args.process_id is not None
            thread.is_stopped = True
            daemon.event_waiter.notify_process_stop(
                args.process_id,
                {
                    "type": "event",
                    "event": "processStopped",
                    "body": {"processId": args.process_id, "name": "p1"},
                },
            )
            return DapResponse(
                seq=1, type="response", request_seq=1, success=True
            )

        mock_dap_client.zxdb_pause_process = AsyncMock(
            side_effect=mock_pause_side_effect
        )

        await daemon.ensure_process_stopped(12345)
        mock_dap_client.zxdb_pause_process.assert_called_once_with(
            ZxdbPauseArguments(process_id=12345)
        )
        self.assertTrue(proc.all_threads_stopped)

    async def test_ensure_process_stopped_not_connected(self) -> None:
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = None
        with self.assertRaises(Exception) as ctx:
            await daemon.ensure_process_stopped(12345)
        self.assertIn("Not connected to zxdb DAP server", str(ctx.exception))

    @patch("daemon.daemon.ZxdbDapClient")
    @patch("daemon.daemon.asyncio.wait_for", side_effect=asyncio.TimeoutError)
    async def test_ensure_process_stopped_timeout(
        self, _mock_wait_for: Mock, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value

        mock_dap_client.zxdb_pause_process = AsyncMock(
            return_value=DapResponse(
                seq=1, type="response", request_seq=1, success=True
            )
        )
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock()

        with self.assertRaises(Exception) as ctx:
            await daemon.ensure_process_stopped(12345)
        self.assertIn(
            "Timed out waiting for process 12345 to stop", str(ctx.exception)
        )

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_ensure_stopped_already_stopped(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = Daemon(port=15678)
        daemon.get_or_create_thread(1).is_stopped = True

        await daemon.ensure_stopped(1)
        mock_dap_client.pause_thread.assert_not_called()

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_ensure_stopped_when_not_stopped(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value

        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock()
        thread = daemon.get_or_create_thread(1)
        self.assertFalse(thread.is_stopped)

        async def mock_pause_thread_side_effect(
            args: PauseArguments,
        ) -> dict[str, Any]:
            assert args.thread_id is not None
            thread.is_stopped = True
            daemon.event_waiter.notify_thread_stop(
                args.thread_id,
                {
                    "type": "event",
                    "event": "stopped",
                    "body": {"reason": "pause", "threadId": args.thread_id},
                },
            )
            return {"success": True}

        mock_dap_client.pause_thread = AsyncMock(
            side_effect=mock_pause_thread_side_effect
        )

        await daemon.ensure_stopped(1)
        mock_dap_client.pause_thread.assert_called_once_with(
            PauseArguments(threadId=1)
        )
        self.assertTrue(thread.is_stopped)

    async def test_ensure_stopped_not_connected(self) -> None:
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = None
        with self.assertRaises(Exception) as ctx:
            await daemon.ensure_stopped(1)
        self.assertIn("Not connected to zxdb DAP server", str(ctx.exception))

    @patch("daemon.daemon.ZxdbDapClient")
    @patch("daemon.daemon.asyncio.wait_for", side_effect=asyncio.TimeoutError)
    async def test_ensure_stopped_timeout(
        self, _mock_wait_for: Mock, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        mock_dap_client.pause_thread = AsyncMock(return_value={"success": True})
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock()

        with self.assertRaises(Exception) as ctx:
            await daemon.ensure_stopped(1)
        self.assertIn(
            "Timed out waiting for thread 1 to stop", str(ctx.exception)
        )

    @contextlib.asynccontextmanager
    async def _running_daemon(
        self, daemon: Daemon
    ) -> AsyncIterator[asyncio.Task[int]]:
        ready_event = asyncio.Event()
        with mock.patch.object(
            daemon,
            "_notify_ready",
            autospec=True,
            side_effect=ready_event.set,
        ):
            run_task = asyncio.create_task(daemon.run())
            try:
                await asyncio.wait_for(ready_event.wait(), timeout=2.0)
                yield run_task
            finally:
                if not run_task.done():
                    daemon.stop_event.set()
                    await asyncio.wait_for(run_task, timeout=2.0)

    @mock.patch.object(session, "cleanup_session_dir", autospec=True)
    @mock.patch.object(daemon_mod, "ZxdbDapClient", autospec=True)
    async def test_run_cleanup_detach_on_existing_session(
        self,
        mock_dap_client_class: Mock,
        mock_cleanup_dir: Mock,
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        mock_dap_client.zxdb_detach = AsyncMock()
        mock_dap_client.close = AsyncMock()

        daemon = Daemon(port=15678, session_id="detach-existing")
        self.assertEqual(daemon.session_id, "detach-existing")
        daemon.connect_to_existing = True
        daemon.dap_ready_event.set()
        daemon.zxdb_writer = mock.create_autospec(
            asyncio.StreamWriter, instance=True, spec_set=True
        )  # Simulate active connection

        async with self._running_daemon(daemon) as run_task:
            daemon.stop_event.set()
            await asyncio.wait_for(run_task, timeout=2.0)

        # Verify zxdb_detach was called with all=True
        mock_dap_client.zxdb_detach.assert_called_once()
        args, _ = mock_dap_client.zxdb_detach.call_args
        self.assertTrue(args[0].detach_all)
        self.assertFalse(daemon.socket_path.exists())
        mock_cleanup_dir.assert_called_once_with(daemon.socket_path)

    @mock.patch.object(session, "cleanup_session_dir", autospec=True)
    async def test_run_cleanup_error_still_closes_server_and_sets_shutdown_complete(
        self,
        mock_cleanup_dir: Mock,
    ) -> None:
        _, mock_server, server_started = self._setup_run_server_mocks()
        mock_cleanup_dir.side_effect = PermissionError("insecure")

        daemon = Daemon(port=15678, session_id="session-cleanup-err")
        with self.assertLogs(daemon_mod.logger, level="WARNING") as logs:
            run_task = asyncio.create_task(daemon.run())
            await asyncio.wait_for(server_started.wait(), timeout=1.0)
            self.assertTrue(daemon.socket_path.exists())
            daemon.stop_event.set()
            exit_code = await asyncio.wait_for(run_task, timeout=1.0)

        self.assertEqual(exit_code, 0)
        self.assertIn("insecure", "\n".join(logs.output))
        mock_cleanup_dir.assert_called_once_with(daemon.socket_path)
        mock_server.close.assert_called_once_with()
        self.assertTrue(daemon.shutdown_complete_event.is_set())
        mock_server.wait_closed.assert_awaited_once_with()
        self.assertFalse(daemon.socket_path.exists())

    @mock.patch.object(daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 10.0)
    async def test_teardown_resources_cancels_startup_handlers_immediately(
        self,
    ) -> None:
        daemon = Daemon(port=15678)
        started = asyncio.Event()
        cancelled = False

        async def blocked_startup_handler() -> None:
            nonlocal cancelled
            started.set()
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                cancelled = True
                raise

        startup_task = asyncio.create_task(blocked_startup_handler())
        await started.wait()
        daemon.active_handlers.add(startup_task)
        daemon.startup_handlers.add(startup_task)

        await asyncio.wait_for(daemon._teardown_resources(), timeout=1.0)

        self.assertTrue(cancelled)
        self.assertTrue(startup_task.cancelled())

    async def test_teardown_resources_drains_and_cancels_handlers_before_detach(
        self,
    ) -> None:
        with self.subTest(case="drains_inflight_attach_before_detach"):
            events: list[str] = []
            handler_started = asyncio.Event()
            release_handler = asyncio.Event()

            daemon, mock_dap_client, _mock_writer = _make_connected_daemon()

            async def record_attach(*_args: Any, **_kwargs: Any) -> Mock:
                events.append("attach")
                return Mock()

            async def record_detach(*_args: Any, **_kwargs: Any) -> Mock:
                events.append("zxdb_detach")
                return Mock()

            mock_dap_client.attach.side_effect = record_attach
            mock_dap_client.zxdb_detach.side_effect = record_detach

            async def inflight_attach_handler() -> None:
                handler_started.set()
                await release_handler.wait()
                await daemon.dap_client.attach(
                    AttachRequestArguments(restart=None)
                )

            handler_task = asyncio.create_task(inflight_attach_handler())
            await handler_started.wait()
            daemon.active_handlers.add(handler_task)

            asyncio.get_running_loop().call_soon(release_handler.set)
            with mock.patch.object(
                daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 10.0
            ):
                await asyncio.wait_for(
                    daemon._teardown_resources(), timeout=1.0
                )

            self.assertSequenceEqual(events, ("attach", "zxdb_detach"))

        with self.subTest(case="cancels_hung_attach_before_detach"):
            handler_started = asyncio.Event()

            daemon, mock_dap_client, _mock_writer = _make_connected_daemon()

            async def hung_attach_handler() -> None:
                handler_started.set()
                await asyncio.Event().wait()
                await daemon.dap_client.attach(
                    AttachRequestArguments(restart=None)
                )

            handler_task = asyncio.create_task(hung_attach_handler())
            await handler_started.wait()
            daemon.active_handlers.add(handler_task)

            with mock.patch.object(
                daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 0.01
            ):
                await asyncio.wait_for(
                    daemon._teardown_resources(), timeout=1.0
                )

            self.assertTrue(handler_task.cancelled())
            mock_dap_client.attach.assert_not_called()
            mock_dap_client.zxdb_detach.assert_awaited_once()

    async def test_teardown_resources_skips_detach_when_dap_not_ready(
        self,
    ) -> None:
        daemon, mock_dap_client, mock_writer = _make_connected_daemon(
            dap_ready=False
        )

        await asyncio.wait_for(daemon._teardown_resources(), timeout=1.0)

        mock_dap_client.zxdb_detach.assert_not_called()
        mock_dap_client.close.assert_awaited_once_with()
        mock_writer.close.assert_called_once_with()
        mock_writer.wait_closed.assert_awaited_once_with()
        self.assertIsNone(daemon.zxdb_writer)
        self.assertIsNone(daemon.connect_to_existing)

    async def test_teardown_resources_waits_for_inflight_cleanup_before_detach(
        self,
    ) -> None:
        with self.subTest(case="completes_concurrent_close_without_detach"):
            daemon, mock_dap_client, mock_writer = _make_connected_daemon()
            close_started = asyncio.Event()
            release_close = asyncio.Event()
            self.addCleanup(release_close.set)

            async def blocking_close() -> None:
                close_started.set()
                await release_close.wait()

            mock_dap_client.close.side_effect = blocking_close

            prior_cleanup = asyncio.create_task(
                daemon.cleanup_session_resources()
            )
            await asyncio.wait_for(close_started.wait(), timeout=1.0)

            teardown_task = asyncio.create_task(daemon._teardown_resources())
            await asyncio.sleep(0)
            self.assertFalse(teardown_task.done())
            mock_dap_client.zxdb_detach.assert_not_called()

            release_close.set()
            await asyncio.wait_for(teardown_task, timeout=1.0)
            await asyncio.wait_for(prior_cleanup, timeout=1.0)

            self.assertEqual(mock_dap_client.close.await_count, 2)
            mock_dap_client.zxdb_detach.assert_not_called()
            mock_writer.close.assert_called_once_with()
            mock_writer.wait_closed.assert_awaited_once_with()
            self.assertIsNone(daemon.zxdb_writer)
            self.assertFalse(daemon.dap_ready_event.is_set())

        with self.subTest(
            case="logs_and_continues_when_inflight_reap_fails"
        ), mock.patch.object(
            target_repo_mod, "package_server", autospec=True, spec_set=True
        ) as mock_package_server:
            daemon, mock_dap_client, mock_writer = _make_connected_daemon()
            reap_started = asyncio.Event()
            release_reap = asyncio.Event()
            self.addCleanup(release_reap.set)

            mock_dap_proc = _make_mock_dap_proc(
                started=reap_started, release=release_reap
            )
            mock_dap_proc.terminate.side_effect = PermissionError(
                "Operation not permitted"
            )
            daemon.dap_proc = mock_dap_proc
            await _own_target_repo(
                daemon.target_repo, mock_package_server, "zxdb-inflight"
            )

            with self.assertLogs(
                daemon_mod.logger, level="WARNING"
            ) as logs, mock.patch.object(
                daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 10.0
            ):
                prior_cleanup = asyncio.create_task(
                    daemon.cleanup_session_resources()
                )
                await asyncio.wait_for(reap_started.wait(), timeout=1.0)

                teardown_task = asyncio.create_task(
                    daemon._teardown_resources()
                )
                await asyncio.sleep(0)
                self.assertFalse(teardown_task.done())
                release_reap.set()
                await asyncio.wait_for(teardown_task, timeout=1.0)
                await asyncio.wait_for(prior_cleanup, timeout=1.0)

            self.assertIn("Operation not permitted", "\n".join(logs.output))
            mock_dap_client.zxdb_detach.assert_not_called()
            mock_writer.close.assert_called_once_with()
            mock_package_server.deregister.assert_awaited_once()
            mock_package_server.stop.assert_awaited_once_with("zxdb-inflight")
            self.assertIsNone(daemon.zxdb_writer)
            self.assertIsNone(daemon.dap_proc)
            await daemon.target_repo.stop()
            mock_package_server.deregister.assert_awaited_once()
            mock_package_server.stop.assert_awaited_once_with("zxdb-inflight")
            self.assertFalse(daemon.dap_ready_event.is_set())

        with self.subTest(
            case="logs_and_continues_when_inflight_cleanup_raises"
        ):
            daemon, mock_dap_client, _mock_writer = _make_connected_daemon()
            cleanup_started = asyncio.Event()
            release_cleanup = asyncio.Event()
            self.addCleanup(release_cleanup.set)
            cleanup_calls = 0

            async def flaky_cleanup_impl() -> None:
                nonlocal cleanup_calls
                cleanup_calls += 1
                if cleanup_calls == 1:
                    cleanup_started.set()
                    await release_cleanup.wait()
                    daemon.dap_ready_event.clear()
                    daemon.connect_to_existing = None
                    daemon.zxdb_writer = None
                    raise RuntimeError("cleanup boom")

            with mock.patch.object(
                daemon,
                "_cleanup_session_resources_impl",
                autospec=True,
                side_effect=flaky_cleanup_impl,
            ), self.assertLogs(daemon_mod.logger, level="WARNING") as logs:
                prior_cleanup = asyncio.create_task(
                    daemon.cleanup_session_resources()
                )
                await asyncio.wait_for(cleanup_started.wait(), timeout=1.0)

                teardown_task = asyncio.create_task(
                    daemon._teardown_resources()
                )
                await asyncio.sleep(0)
                self.assertFalse(teardown_task.done())

                release_cleanup.set()
                await asyncio.wait_for(teardown_task, timeout=1.0)
                with self.assertRaises(RuntimeError):
                    await asyncio.wait_for(prior_cleanup, timeout=1.0)

            self.assertEqual(cleanup_calls, 2)
            self.assertIn(
                "Session cleanup during teardown failed: cleanup boom",
                "\n".join(logs.output),
            )
            mock_dap_client.zxdb_detach.assert_not_called()
            self.assertIsNone(daemon.zxdb_writer)
            self.assertIsNone(daemon.connect_to_existing)
            self.assertFalse(daemon.dap_ready_event.is_set())

    async def test_cleanup_session_resources_cleans_handles_and_stops_target_repo(
        self,
    ) -> None:
        daemon = Daemon(port=15678)
        self.addAsyncCleanup(daemon.dap_client.close)
        daemon.connect_to_existing = True
        daemon.dap_initialized_event.set()
        daemon.dap_ready_event.set()
        bg_task = asyncio.create_task(asyncio.sleep(60.0))
        daemon.background_tasks.add(bg_task)
        mock_writer = mock.create_autospec(
            asyncio.StreamWriter, instance=True, spec_set=True
        )
        daemon.dap_client.run(
            asyncio.StreamReader(), mock_writer, daemon.event_queue
        )
        self.assertTrue(daemon.dap_client.is_running)
        daemon.zxdb_writer = mock_writer
        daemon.zxdb_reader = mock.create_autospec(
            asyncio.StreamReader, instance=True, spec_set=True
        )
        mock_dap_proc = mock.create_autospec(
            AsyncCommand, instance=True, spec_set=True
        )
        daemon.dap_proc = mock_dap_proc

        with mock.patch.object(
            daemon.target_repo, "stop", autospec=True
        ) as mock_target_repo_stop:
            await daemon.cleanup_session_resources()
            await daemon.cleanup_session_resources()

        self.assertFalse(daemon.dap_client.is_running)
        self.assertTrue(daemon.event_queue.empty())
        self.assertFalse(daemon.dap_initialized_event.is_set())
        self.assertFalse(daemon.dap_ready_event.is_set())
        self.assertIsNone(daemon.connect_to_existing)
        self.assertTrue(bg_task.cancelled())
        self.assertEqual(len(daemon.background_tasks), 0)
        mock_writer.close.assert_called_once_with()
        mock_writer.wait_closed.assert_awaited_once_with()
        self.assertIsNone(daemon.zxdb_writer)
        self.assertIsNone(daemon.zxdb_reader)
        mock_dap_proc.terminate.assert_called_once_with()
        self.assertIsNone(daemon.dap_proc)
        self.assertEqual(mock_target_repo_stop.await_count, 2)
        mock_target_repo_stop.assert_awaited_with()

    async def test_cleanup_session_resources_allows_subsequent_start_after_dap_failure(
        self,
    ) -> None:
        daemon = Daemon(port=15678)
        self.addAsyncCleanup(daemon.dap_client.close)
        mock_writer = mock.create_autospec(
            asyncio.StreamWriter, instance=True, spec_set=True
        )
        daemon.dap_client.run(
            asyncio.StreamReader(), mock_writer, daemon.event_queue
        )
        daemon.dap_initialized_event.set()
        daemon.dap_ready_event.set()
        daemon.connect_to_existing = False

        await daemon.cleanup_session_resources()

        # Verify _process_events does not exit early on a stale READER_STOPPED_EVENT.
        self.assertTrue(daemon.event_queue.empty())
        process_task = asyncio.create_task(daemon._process_events())
        await daemon.event_queue.put({"type": "event", "event": "initialized"})
        await asyncio.wait_for(daemon.dap_initialized_event.wait(), timeout=1.0)
        self.assertFalse(process_task.done())
        process_task.cancel()
        await asyncio.gather(process_task, return_exceptions=True)

    async def test_cleanup_session_resources_clears_caches_populated_before_connect_failure(
        self,
    ) -> None:
        daemon = Daemon(port=15678)
        self.addAsyncCleanup(daemon.dap_client.close)

        async def connect_with_concurrent_events() -> bool:
            process_task = asyncio.create_task(daemon._process_events())
            daemon.background_tasks.add(process_task)
            await daemon.event_queue.put(
                {
                    "type": "event",
                    "event": "process",
                    "body": {"systemProcessId": 1001, "name": "demo.cm"},
                }
            )
            await daemon.event_queue.put(
                {
                    "type": "event",
                    "event": "thread",
                    "body": {
                        "threadId": 2001,
                        "processId": 1001,
                        "isStopped": False,
                    },
                }
            )
            await daemon.event_queue.put(
                {
                    "type": "event",
                    "event": "stopped",
                    "body": {"threadId": 2001},
                }
            )
            async with daemon.new_event_condition:
                while daemon.latest_seq < 3:
                    await daemon.new_event_condition.wait()
            return False

        with mock.patch.object(
            daemon,
            "_connect_to_dap",
            autospec=True,
            side_effect=connect_with_concurrent_events,
        ):
            resp = await daemon.registry.handle(
                "start", StartRequest(connect=True)
            )

        self.assertFalse(resp.success)
        self.assertEqual(daemon.processes, {})
        self.assertEqual(daemon.threads, {})
        self.assertEqual(daemon.next_target_id, 1)
        self.assertEqual(daemon.active_watchpoints, {})
        self.assertEqual(daemon.watchpoint_ids_by_bp_id, {})
        self.assertEqual(daemon.all_events, {})
        self.assertEqual(daemon.latest_seq, 0)

    @mock.patch.object(daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 10.0)
    @mock.patch.object(
        target_repo_mod, "package_server", autospec=True, spec_set=True
    )
    async def test_cleanup_session_resources_serializes_overlapping_calls(
        self, mock_package_server: mock.Mock
    ) -> None:
        wait_closed_entered = asyncio.Event()
        release_wait_closed = asyncio.Event()
        self.addCleanup(release_wait_closed.set)

        async def blocking_wait_closed() -> None:
            wait_closed_entered.set()
            await release_wait_closed.wait()

        mock_writer = mock.create_autospec(
            asyncio.StreamWriter, instance=True, spec_set=True
        )
        mock_writer.wait_closed.side_effect = blocking_wait_closed

        daemon = Daemon(port=15678)
        daemon.zxdb_writer = mock_writer
        await _own_target_repo(
            daemon.target_repo, mock_package_server, "zxdb-lock123"
        )

        first_call = asyncio.create_task(daemon.cleanup_session_resources())
        await wait_closed_entered.wait()
        second_call = asyncio.create_task(daemon.cleanup_session_resources())
        await asyncio.sleep(0)
        self.assertFalse(second_call.done())

        release_wait_closed.set()
        await asyncio.gather(first_call, second_call)

        mock_writer.close.assert_called_once_with()
        mock_writer.wait_closed.assert_awaited_once_with()
        self.assertIsNone(daemon.zxdb_writer)
        mock_package_server.deregister.assert_awaited_once()
        mock_package_server.stop.assert_awaited_once_with("zxdb-lock123")

    @mock.patch.object(daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 10.0)
    @mock.patch.object(
        target_repo_mod, "package_server", autospec=True, spec_set=True
    )
    async def test_teardown_shields_inflight_target_repo_stop(
        self, mock_package_server: mock.Mock
    ) -> None:
        deregister_entered = asyncio.Event()
        release_deregister = asyncio.Event()
        self.addCleanup(release_deregister.set)

        async def blocking_deregister(
            _name: str, **_kwargs: Any
        ) -> CommandOutput | None:
            deregister_entered.set()
            await release_deregister.wait()
            return CommandOutput("", "", 0, 0.1, None)

        mock_package_server.deregister.side_effect = blocking_deregister

        daemon = Daemon(port=15678)
        await _own_target_repo(
            daemon.target_repo, mock_package_server, "zxdb-shield123"
        )

        startup_task = asyncio.create_task(daemon.target_repo.stop())
        await deregister_entered.wait()
        daemon.active_handlers.add(startup_task)
        daemon.startup_handlers.add(startup_task)

        teardown_task = asyncio.create_task(daemon._teardown_resources())
        await asyncio.gather(startup_task, return_exceptions=True)
        self.assertTrue(startup_task.cancelled())
        self.assertFalse(teardown_task.done())

        release_deregister.set()
        await asyncio.wait_for(teardown_task, timeout=1.0)

        mock_package_server.deregister.assert_awaited_once()
        mock_package_server.stop.assert_awaited_once_with("zxdb-shield123")

    async def test_reap_dap_proc_escalates_to_sigkill_on_timeout(self) -> None:
        killed = asyncio.Event()

        async def exit_only_on_kill() -> CommandOutput:
            await killed.wait()
            return CommandOutput("", "", -9, 0.1, None)

        mock_dap_proc = mock.create_autospec(
            AsyncCommand, instance=True, spec_set=True
        )
        mock_dap_proc.run_to_completion.side_effect = exit_only_on_kill
        mock_dap_proc.kill.side_effect = killed.set

        daemon = Daemon(port=15678)
        daemon.dap_proc = mock_dap_proc
        with mock.patch.object(daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 0.01):
            await asyncio.wait_for(
                daemon.cleanup_session_resources(), timeout=1.0
            )

        mock_dap_proc.terminate.assert_called_once_with()
        mock_dap_proc.kill.assert_called_once_with()
        self.assertIsNone(daemon.dap_proc)

    async def test_reap_dap_proc_handles_ended_stream_without_wait_task(
        self,
    ) -> None:
        mock_dap_proc = mock.create_autospec(
            AsyncCommand, instance=True, spec_set=True
        )
        mock_dap_proc.run_to_completion.side_effect = AsyncCommandError(
            "Event stream unexpectedly stopped"
        )

        daemon = Daemon(port=15678)
        daemon.dap_proc = mock_dap_proc
        await daemon.cleanup_session_resources()

        mock_dap_proc.terminate.assert_called_once_with()
        mock_dap_proc.kill.assert_not_called()
        self.assertIsNone(daemon.dap_proc)

    async def test_reap_dap_proc_skips_terminate_when_wait_task_completed_cleanly(
        self,
    ) -> None:
        mock_dap_proc = _make_mock_dap_proc()
        mock_dap_proc.run_to_completion.return_value = CommandOutput(
            "", "", 0, 0.1, None
        )
        wait_task = asyncio.create_task(mock_dap_proc.run_to_completion())
        await wait_task

        daemon = Daemon(port=15678)
        daemon.dap_proc = mock_dap_proc
        daemon._dap_wait_task = wait_task
        await daemon.cleanup_session_resources()

        mock_dap_proc.terminate.assert_not_called()
        mock_dap_proc.kill.assert_not_called()
        self.assertIsNone(daemon.dap_proc)
        self.assertIsNone(daemon._dap_wait_task)

    async def test_reap_dap_proc_isolates_signal_permission_errors(
        self,
    ) -> None:
        release_wait = asyncio.Event()
        self.addCleanup(release_wait.set)
        mock_dap_proc = _make_mock_dap_proc(release=release_wait)
        mock_dap_proc.terminate.side_effect = PermissionError("deny term")
        mock_dap_proc.kill.side_effect = PermissionError("deny kill")

        daemon = Daemon(port=15678)
        daemon.dap_proc = mock_dap_proc
        with self.assertLogs(
            daemon_mod.logger, level="WARNING"
        ) as logs, mock.patch.object(
            daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 0.01
        ):
            await asyncio.wait_for(
                daemon.cleanup_session_resources(),
                timeout=1.0,
            )

        log_output = "\n".join(logs.output)
        self.assertIn("deny term", log_output)
        self.assertIn("deny kill", log_output)
        mock_dap_proc.terminate.assert_called_once_with()
        mock_dap_proc.kill.assert_called_once_with()
        self.assertIsNone(daemon.dap_proc)

    async def test_reap_dap_proc_ignores_cancelled_or_failed_wait_task(
        self,
    ) -> None:
        async def wait_forever() -> CommandOutput:
            await asyncio.Event().wait()
            return CommandOutput("", "", 0, 0.1, None)

        async def raise_error() -> CommandOutput:
            raise AsyncCommandError("wait failed")

        cancelled_task = asyncio.create_task(wait_forever())
        cancelled_task.cancel()
        await asyncio.gather(cancelled_task, return_exceptions=True)

        failed_task = asyncio.create_task(raise_error())
        await asyncio.gather(failed_task, return_exceptions=True)

        for case_name, prior_task in (
            ("cancelled", cancelled_task),
            ("failed", failed_task),
        ):
            with self.subTest(case=case_name):
                killed = asyncio.Event()

                async def exit_on_kill(
                    killed_event: asyncio.Event = killed,
                ) -> CommandOutput:
                    await killed_event.wait()
                    return CommandOutput("", "", -9, 0.1, None)

                mock_dap_proc = _make_mock_dap_proc()
                mock_dap_proc.run_to_completion.side_effect = exit_on_kill
                mock_dap_proc.kill.side_effect = killed.set

                daemon = Daemon(port=15678)
                daemon.dap_proc = mock_dap_proc
                daemon._dap_wait_task = prior_task
                with mock.patch.object(
                    daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 0.01
                ):
                    await asyncio.wait_for(
                        daemon.cleanup_session_resources(),
                        timeout=1.0,
                    )

                mock_dap_proc.terminate.assert_called_once_with()
                mock_dap_proc.kill.assert_called_once_with()
                mock_dap_proc.run_to_completion.assert_called_once_with()
                self.assertIsNone(daemon.dap_proc)
                self.assertIsNone(daemon._dap_wait_task)

    async def test_handle_uds_client_cancels_start_on_client_disconnect(
        self,
    ) -> None:
        daemon = Daemon(port=15678)
        start_entered = asyncio.Event()
        start_cancelled = False

        async def blocking_start_dap_server() -> Response[Any] | None:
            nonlocal start_cancelled
            start_entered.set()
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                start_cancelled = True
                raise
            return None

        (
            mock_reader,
            mock_writer,
            disconnect_gate,
        ) = _make_disconnecting_uds_streams(b'{"command": "start"}\n')

        with mock.patch.object(
            daemon,
            "_start_dap_server",
            autospec=True,
            side_effect=blocking_start_dap_server,
        ), mock.patch.object(
            daemon,
            "cleanup_session_resources",
            autospec=True,
            wraps=daemon.cleanup_session_resources,
        ) as mock_cleanup:
            client_task = asyncio.create_task(
                daemon.handle_uds_client(mock_reader, mock_writer)
            )
            await start_entered.wait()
            self.assertTrue(daemon._command_lock.locked())
            self.assertFalse(daemon.connect_to_existing)

            disconnect_gate.set()
            await asyncio.wait_for(client_task, timeout=1.0)

        self.assertTrue(start_cancelled)
        mock_cleanup.assert_awaited_once_with()
        self.assertIsNone(daemon.connect_to_existing)
        self.assertFalse(daemon._command_lock.locked())
        self.assertEqual(len(daemon.startup_handlers), 0)
        self.assertEqual(len(daemon.active_handlers), 0)
        mock_writer.close.assert_called_once_with()

    async def test_teardown_cancels_startup_handler_while_disconnect_cleanup_awaits(
        self,
    ) -> None:
        daemon = Daemon(port=15678)
        start_entered = asyncio.Event()
        cleanup_started = asyncio.Event()
        release_cleanup = asyncio.Event()
        forwarded_cancel_seen = asyncio.Event()
        self.addCleanup(release_cleanup.set)
        cleanup_finished = False

        async def blocking_start_dap_server() -> Response[Any] | None:
            nonlocal cleanup_finished
            start_entered.set()
            try:
                await asyncio.Event().wait()
            finally:
                cleanup_started.set()
                release_task = asyncio.create_task(release_cleanup.wait())
                while not release_task.done():
                    try:
                        await asyncio.shield(release_task)
                    except asyncio.CancelledError:
                        forwarded_cancel_seen.set()
                cleanup_finished = True
            return None

        (
            mock_reader,
            mock_writer,
            disconnect_gate,
        ) = _make_disconnecting_uds_streams(b'{"command": "start"}\n')

        with mock.patch.object(
            daemon,
            "_start_dap_server",
            autospec=True,
            side_effect=blocking_start_dap_server,
        ):
            client_task = asyncio.create_task(
                daemon.handle_uds_client(mock_reader, mock_writer)
            )
            await asyncio.wait_for(start_entered.wait(), timeout=1.0)

            disconnect_gate.set()
            await asyncio.wait_for(cleanup_started.wait(), timeout=1.0)

            daemon.stop_event.set()
            teardown_task = asyncio.create_task(daemon._teardown_resources())
            await asyncio.wait_for(forwarded_cancel_seen.wait(), timeout=1.0)

            self.assertFalse(teardown_task.done())
            self.assertFalse(client_task.done())
            self.assertFalse(cleanup_finished)

            release_cleanup.set()
            await asyncio.wait_for(teardown_task, timeout=1.0)
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(client_task, timeout=1.0)

        self.assertTrue(cleanup_finished)
        self.assertEqual(len(daemon.startup_handlers), 0)
        self.assertEqual(len(daemon.active_handlers), 0)
        mock_writer.close.assert_called_once_with()

    async def test_failed_or_disconnected_start_restores_initial_port(
        self,
    ) -> None:
        with self.subTest(case="disconnect_cancelled_start_restores_none_port"):
            daemon = Daemon(port=None)
            self.addAsyncCleanup(daemon.cleanup_session_resources)
            connect_entered = asyncio.Event()

            async def blocking_connect() -> bool:
                connect_entered.set()
                await asyncio.Event().wait()
                return False

            (
                mock_reader,
                mock_writer,
                disconnect_gate,
            ) = _make_disconnecting_uds_streams(
                b'{"command": "start", "connect": true, "port": 9999}\n'
            )

            with mock.patch.object(
                daemon,
                "_connect_to_dap",
                autospec=True,
                side_effect=blocking_connect,
            ):
                client_task = asyncio.create_task(
                    daemon.handle_uds_client(mock_reader, mock_writer)
                )
                await connect_entered.wait()
                self.assertEqual(daemon.port, 9999)

                disconnect_gate.set()
                await asyncio.wait_for(client_task, timeout=1.0)

            self.assertIsNone(daemon.port)
            self.assertIsNone(daemon.connect_to_existing)

        with self.subTest(case="explicit_initial_port_preserved_on_failure"):
            daemon = Daemon(port=15678)
            self.addAsyncCleanup(daemon.cleanup_session_resources)
            with mock.patch.object(
                daemon, "_connect_to_dap", autospec=True, return_value=False
            ):
                resp = await daemon.registry.handle(
                    "start",
                    StartRequest(connect=True, port=9999),
                )
            self.assertFalse(resp.success)
            self.assertEqual(daemon.port, 15678)
            self.assertIsNone(daemon.connect_to_existing)

    @mock.patch.object(daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 10.0)
    async def test_handle_uds_client_operational_command_waits_for_inflight_cleanup(
        self,
    ) -> None:
        daemon = Daemon(port=15678)
        cleanup_in_flight = asyncio.Event()
        release_cleanup = asyncio.Event()

        mock_zxdb_writer = mock.create_autospec(
            asyncio.StreamWriter, instance=True, spec_set=True
        )

        async def blocking_wait_closed() -> None:
            cleanup_in_flight.set()
            await release_cleanup.wait()

        mock_zxdb_writer.wait_closed.side_effect = blocking_wait_closed

        async def failing_connect() -> bool:
            daemon.zxdb_writer = mock_zxdb_writer
            return False

        (
            start_reader,
            start_writer,
            disconnect_gate,
        ) = _make_disconnecting_uds_streams(b'{"command": "start"}\n')

        op_reader, op_writer = _make_uds_streams(b'{"command": "get-state"}\n')

        with mock.patch.object(
            daemon, "_start_dap_server", autospec=True, return_value=None
        ), mock.patch.object(
            daemon,
            "_connect_to_dap",
            autospec=True,
            side_effect=failing_connect,
        ), mock.patch.object(
            daemon.dap_client, "zxdb_threads", autospec=True
        ) as mock_zxdb_threads:
            start_task = asyncio.create_task(
                daemon.handle_uds_client(start_reader, start_writer)
            )
            await cleanup_in_flight.wait()

            # Disconnecting the start client releases _command_lock while the
            # shielded cleanup task is still running with zxdb_writer non-None.
            disconnect_gate.set()
            await asyncio.wait_for(start_task, timeout=1.0)
            self.assertFalse(daemon._command_lock.locked())
            self.assertIsNotNone(daemon._cleanup_task)
            assert daemon._cleanup_task is not None
            self.assertFalse(daemon._cleanup_task.done())
            self.assertIs(daemon.zxdb_writer, mock_zxdb_writer)

            op_task = asyncio.create_task(
                daemon.handle_uds_client(op_reader, op_writer)
            )
            await asyncio.sleep(0)
            self.assertTrue(daemon._command_lock.locked())
            self.assertFalse(op_task.done())
            mock_zxdb_threads.assert_not_awaited()

            release_cleanup.set()
            await asyncio.wait_for(op_task, timeout=1.0)

        self.assertIsNone(daemon.zxdb_writer)
        mock_zxdb_threads.assert_not_awaited()
        op_writer.write.assert_called_once()
        payload = json.loads(op_writer.write.call_args.args[0].decode("utf-8"))
        self.assertFalse(payload["success"])
        self.assertEqual(payload["message"], "Not connected to zxdb DAP server")

    def _setup_run_server_mocks(
        self,
    ) -> tuple[pathlib.Path, mock.Mock, asyncio.Event]:
        tmp_dir = tempfile.mkdtemp(dir="/tmp")
        self.addCleanup(shutil.rmtree, tmp_dir, True)
        sock_path = pathlib.Path(tmp_dir) / "daemon.sock"
        self.enterContext(mock.patch.object(constants, "UDS_PATH", sock_path))
        mock_server = mock.create_autospec(
            asyncio.Server, instance=True, spec_set=True
        )
        server_started = asyncio.Event()

        async def fake_start_unix_server(*_args: Any, **kwargs: Any) -> object:
            if isinstance(kwargs.get("sock"), socket.socket):
                self.addCleanup(kwargs["sock"].close)
            server_started.set()
            return mock_server

        self.enterContext(
            mock.patch.object(
                socket_utils,
                "asyncio",
                types.SimpleNamespace(
                    **(
                        vars(asyncio)
                        | {
                            "start_unix_server": mock.create_autospec(
                                asyncio.start_unix_server,
                                spec_set=True,
                                side_effect=fake_start_unix_server,
                            )
                        }
                    )
                ),
            )
        )
        loop = asyncio.get_running_loop()
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGUSR1):
            self.addCleanup(loop.remove_signal_handler, sig)
        return sock_path, mock_server, server_started

    async def test_run_installs_persistent_sigusr1_handler(self) -> None:
        _, _, server_started = self._setup_run_server_mocks()
        sigusr1_handled = asyncio.Event()
        orig_ignore_sigusr1 = daemon_mod._ignore_sigusr1

        def record_sigusr1() -> None:
            sigusr1_handled.set()
            orig_ignore_sigusr1()

        loop = asyncio.get_running_loop()
        with mock.patch.object(
            daemon_mod,
            "_ignore_sigusr1",
            autospec=True,
            side_effect=record_sigusr1,
        ):
            daemon = Daemon(port=15678)
            run_task = asyncio.create_task(daemon.run())
            await server_started.wait()
            tick = loop.create_future()
            loop.call_soon(tick.set_result, None)
            await tick

            self.assertNotIn(
                signal.getsignal(signal.SIGUSR1),
                (signal.SIG_DFL, signal.SIG_IGN),
            )
            os.kill(os.getpid(), signal.SIGUSR1)
            await asyncio.wait_for(sigusr1_handled.wait(), timeout=1.0)
            self.assertFalse(daemon.stop_event.is_set())
            self.assertFalse(run_task.done())

            daemon.stop_event.set()
            self.assertEqual(await asyncio.wait_for(run_task, timeout=1.0), 0)

    async def test_shutdown_rejects_non_stop_commands_without_invoking_handlers(
        self,
    ) -> None:
        with self.subTest(case="handle_uds_client_while_stop_event_set"):
            daemon = Daemon(port=15678)
            daemon.stop_event.set()
            hello_line = (
                json.dumps(
                    {"command": "hello", "version": PROTOCOL_VERSION}
                ).encode("utf-8")
                + b"\n"
            )
            mock_reader, mock_writer = _make_uds_streams(hello_line)

            with mock.patch.object(
                daemon.registry, "handle", autospec=True
            ) as mock_handle:
                await daemon.handle_uds_client(mock_reader, mock_writer)

            mock_handle.assert_not_awaited()
            mock_writer.write.assert_called_once()
            payload = json.loads(
                mock_writer.write.call_args.args[0].decode("utf-8")
            )
            self.assertFalse(payload["success"])
            self.assertEqual(payload["message"], "Daemon is shutting down")

        with self.subTest(case="dispatch_locked_while_stop_event_set"):
            daemon = Daemon(port=15678)
            daemon.stop_event.set()
            cleanup_started = asyncio.Event()
            release_cleanup = asyncio.Event()
            self.addCleanup(release_cleanup.set)

            async def blocking_cleanup() -> None:
                cleanup_started.set()
                await release_cleanup.wait()

            daemon._cleanup_task = asyncio.create_task(blocking_cleanup())
            await asyncio.wait_for(cleanup_started.wait(), timeout=1.0)

            try:
                with mock.patch.object(
                    daemon.registry, "handle", autospec=True
                ) as mock_handle:
                    resp = await asyncio.wait_for(
                        daemon._dispatch_locked(
                            BaseRequest[Any](command="get-state")
                        ),
                        timeout=1.0,
                    )
            finally:
                release_cleanup.set()
                await asyncio.wait_for(daemon._cleanup_task, timeout=1.0)

            mock_handle.assert_not_awaited()
            self.assertFalse(resp.success)
            self.assertEqual(resp.message, "Daemon is shutting down")

        with self.subTest(
            case="dispatch_locked_stop_set_while_waiting_on_cleanup_task"
        ):
            daemon = Daemon(port=15678)
            cleanup_started = asyncio.Event()
            release_cleanup = asyncio.Event()

            async def blocking_cleanup() -> None:
                cleanup_started.set()
                await release_cleanup.wait()

            daemon._cleanup_task = asyncio.create_task(blocking_cleanup())
            await cleanup_started.wait()

            with mock.patch.object(
                daemon.registry, "handle", autospec=True
            ) as mock_handle:
                dispatch_task = asyncio.create_task(
                    daemon._dispatch_locked(
                        BaseRequest[Any](command="get-state")
                    )
                )
                await asyncio.sleep(0)
                self.assertFalse(dispatch_task.done())

                daemon.stop_event.set()
                release_cleanup.set()
                resp = await asyncio.wait_for(dispatch_task, timeout=1.0)

            mock_handle.assert_not_awaited()
            self.assertFalse(resp.success)
            self.assertEqual(resp.message, "Daemon is shutting down")

    async def test_run_unlinks_uds_path_before_setting_shutdown_complete_event(
        self,
    ) -> None:
        events: list[str] = []
        (
            sock_path,
            mock_server,
            server_started,
        ) = self._setup_run_server_mocks()

        daemon = Daemon(port=15678)
        real_cleanup_daemon_socket = socket_utils.cleanup_daemon_socket

        def record_cleanup(
            socket_path: pathlib.Path,
            socket_id: tuple[int, int] | None,
            session_id: str | None,
        ) -> None:
            self.assertEqual(socket_path, sock_path)
            self.assertFalse(daemon.shutdown_complete_event.is_set())
            real_cleanup_daemon_socket(socket_path, socket_id, session_id)
            self.assertFalse(sock_path.exists())
            if server_started.is_set():
                events.append("unlink")

        mock_server.close.side_effect = lambda: events.append("close")

        async def record_wait_closed() -> None:
            self.assertTrue(daemon.shutdown_complete_event.is_set())
            events.append("wait_closed")

        mock_server.wait_closed.side_effect = record_wait_closed

        orig_set = daemon.shutdown_complete_event.set

        def record_shutdown_complete() -> None:
            events.append("shutdown_complete")
            orig_set()

        with (
            mock.patch.object(
                socket_utils,
                "cleanup_daemon_socket",
                autospec=True,
                side_effect=record_cleanup,
            ),
            mock.patch.object(
                daemon.shutdown_complete_event,
                "set",
                autospec=True,
                side_effect=record_shutdown_complete,
            ),
        ):
            run_task = asyncio.create_task(daemon.run())
            await asyncio.wait_for(server_started.wait(), timeout=1.0)
            daemon.stop_event.set()
            self.assertEqual(await asyncio.wait_for(run_task, timeout=1.0), 0)

        self.assertSequenceEqual(
            events, ("unlink", "close", "shutdown_complete", "wait_closed")
        )

    async def test_run_registers_signal_handlers_before_notifying_ready(
        self,
    ) -> None:
        self._setup_run_server_mocks()
        loop = asyncio.get_running_loop()

        events: list[str] = []
        orig_add = loop.add_signal_handler

        def record_add_signal_handler(
            sig: int, callback: Any, *args: Any
        ) -> None:
            events.append(f"signal:{sig}")
            orig_add(sig, callback, *args)

        daemon = Daemon(port=15678)

        def record_notify() -> None:
            events.append("notify_ready")
            daemon.stop_event.set()

        with mock.patch.object(
            loop,
            "add_signal_handler",
            autospec=True,
            side_effect=record_add_signal_handler,
        ), mock.patch.object(
            daemon, "_notify_ready", autospec=True, side_effect=record_notify
        ):
            self.assertEqual(
                await asyncio.wait_for(daemon.run(), timeout=1.0), 0
            )

        self.assertSequenceEqual(
            events,
            (
                f"signal:{signal.SIGINT}",
                f"signal:{signal.SIGTERM}",
                f"signal:{signal.SIGUSR1}",
                "notify_ready",
            ),
        )

    async def test_handle_uds_client_handles_disconnect_during_response_drain(
        self,
    ) -> None:
        with self.subTest(case="normal_response_disconnect"):
            daemon = Daemon(port=15678)
            mock_reader, mock_writer = _make_uds_streams(
                f'{{"command": "hello", "version": {PROTOCOL_VERSION}}}\n'.encode()
            )
            mock_writer.drain.side_effect = BrokenPipeError("broken pipe")

            await daemon.handle_uds_client(mock_reader, mock_writer)

            mock_writer.write.assert_called_once()
            mock_writer.drain.assert_awaited_once_with()
            mock_writer.close.assert_called_once_with()
            mock_writer.wait_closed.assert_awaited_once_with()
            self.assertEqual(len(daemon.active_handlers), 0)

        with self.subTest(case="error_response_disconnect"):
            daemon = Daemon(port=15678)
            mock_reader, mock_writer = _make_uds_streams(b"not valid json\n")
            mock_writer.drain.side_effect = ConnectionResetError(
                "connection reset"
            )

            await daemon.handle_uds_client(mock_reader, mock_writer)

            mock_writer.write.assert_called_once()
            payload = json.loads(
                mock_writer.write.call_args.args[0].decode("utf-8")
            )
            self.assertFalse(payload["success"])
            self.assertIn("Error:", payload["message"])
            mock_writer.drain.assert_awaited_once_with()
            mock_writer.close.assert_called_once_with()
            mock_writer.wait_closed.assert_awaited_once_with()
            self.assertEqual(len(daemon.active_handlers), 0)

    @mock.patch.object(
        target_repo_mod, "package_server", autospec=True, spec_set=True
    )
    async def test_teardown_clears_state_when_detach_close_and_stop_fail(
        self, mock_package_server: mock.Mock
    ) -> None:
        hang_event = asyncio.Event()
        self.addCleanup(hang_event.set)

        async def hang(*_args: Any, **_kwargs: Any) -> Any:
            await hang_event.wait()

        cases = (
            ("timeouts", hang, hang),
            ("errors", DapError("detach"), OSError("close")),
        )
        for case_name, detach_effect, wait_closed_effect in cases:
            with self.subTest(case=case_name):
                mock_package_server.deregister.reset_mock(
                    return_value=True, side_effect=True
                )
                mock_package_server.stop.reset_mock(
                    return_value=True, side_effect=True
                )

                daemon, mock_dap_client, mock_writer = _make_connected_daemon()
                await _own_target_repo(
                    daemon.target_repo,
                    mock_package_server,
                    f"zxdb-{case_name}",
                )
                mock_package_server.deregister.side_effect = (
                    build_dir.GetBuildDirectoryError("deregister")
                )
                mock_package_server.stop.side_effect = AsyncCommandError("stop")
                mock_dap_client.zxdb_detach.side_effect = detach_effect
                mock_writer.wait_closed.side_effect = wait_closed_effect
                daemon.zxdb_reader = mock.create_autospec(
                    asyncio.StreamReader, instance=True, spec_set=True
                )

                with mock.patch.object(
                    daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 0.01
                ):
                    await asyncio.wait_for(
                        daemon._teardown_resources(), timeout=1.0
                    )

                mock_dap_client.zxdb_detach.assert_awaited_once()
                mock_writer.close.assert_called_once_with()
                mock_writer.wait_closed.assert_awaited_once_with()
                mock_package_server.deregister.assert_awaited_once_with(
                    f"zxdb-{case_name}",
                    timeout=target_repo_mod._DEREGISTER_TEARDOWN_GRACE_PERIOD_SECS,
                )
                mock_package_server.stop.assert_awaited_once_with(
                    f"zxdb-{case_name}"
                )
                self.assertIsNone(daemon.zxdb_writer)
                self.assertIsNone(daemon.zxdb_reader)
                await daemon.target_repo.stop()
                mock_package_server.deregister.assert_awaited_once()
                mock_package_server.stop.assert_awaited_once_with(
                    f"zxdb-{case_name}"
                )

    async def test_run_completes_server_teardown_when_final_cleanup_fails(
        self,
    ) -> None:
        (
            sock_path,
            mock_server,
            server_started,
        ) = self._setup_run_server_mocks()
        daemon = Daemon(port=15678)

        with (
            mock.patch.object(
                daemon,
                "cleanup_session_resources",
                autospec=True,
                side_effect=RuntimeError("final cleanup failed"),
            ),
            mock.patch.object(
                socket_utils,
                "cleanup_daemon_socket",
                autospec=True,
                wraps=socket_utils.cleanup_daemon_socket,
            ) as mock_cleanup_socket,
            self.assertLogs(daemon_mod.logger, level="WARNING") as logs,
        ):
            run_task = asyncio.create_task(daemon.run())
            await asyncio.wait_for(server_started.wait(), timeout=1.0)
            daemon.stop_event.set()
            exit_code = await asyncio.wait_for(run_task, timeout=1.0)

        self.assertEqual(exit_code, 0)
        self.assertIn("final cleanup failed", "\n".join(logs.output))
        mock_server.close.assert_called_once_with()
        mock_cleanup_socket.assert_called_once_with(
            sock_path, daemon._socket_id, None
        )
        self.assertFalse(sock_path.exists())
        self.assertTrue(daemon.shutdown_complete_event.is_set())
        mock_server.wait_closed.assert_awaited_once_with()

    async def test_run_finally_cleans_up_and_removes_signals_on_cancel(
        self,
    ) -> None:
        loop = asyncio.get_running_loop()
        _, mock_server, server_started = self._setup_run_server_mocks()
        daemon = Daemon(port=15678)
        teardown_entered = asyncio.Event()
        allow_teardown = asyncio.Event()

        async def slow_cleanup() -> None:
            teardown_entered.set()
            await allow_teardown.wait()

        with (
            mock.patch.object(
                daemon,
                "cleanup_session_resources",
                autospec=True,
                side_effect=slow_cleanup,
            ) as mock_cleanup,
            mock.patch.object(
                loop,
                "remove_signal_handler",
                autospec=True,
                wraps=loop.remove_signal_handler,
            ) as mock_remove_signal,
        ):
            run_task = asyncio.create_task(daemon.run())
            await asyncio.wait_for(server_started.wait(), timeout=1.0)
            run_task.cancel()
            await asyncio.wait_for(teardown_entered.wait(), timeout=1.0)
            # Second cancel mid-teardown is deferred until cleanup finishes.
            run_task.cancel()
            await asyncio.sleep(0)
            self.assertFalse(run_task.done())
            mock_remove_signal.assert_not_called()

            allow_teardown.set()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(run_task, timeout=1.0)

        mock_cleanup.assert_awaited_once_with()
        mock_server.close.assert_called_once_with()
        self.assertTrue(daemon.shutdown_complete_event.is_set())
        mock_remove_signal.assert_has_calls(
            (
                mock.call(signal.SIGINT),
                mock.call(signal.SIGTERM),
                mock.call(signal.SIGUSR1),
            )
        )

    async def test_run_finally_cleans_up_and_removes_signals_on_error(
        self,
    ) -> None:
        loop = asyncio.get_running_loop()
        _, mock_server, _ = self._setup_run_server_mocks()
        daemon = Daemon(port=15678)

        with (
            mock.patch.object(
                daemon.stop_event,
                "wait",
                autospec=True,
                side_effect=RuntimeError("wait failed"),
            ),
            mock.patch.object(
                loop,
                "remove_signal_handler",
                autospec=True,
                wraps=loop.remove_signal_handler,
            ) as mock_remove_signal,
        ):
            with self.assertRaisesRegex(RuntimeError, "wait failed"):
                await asyncio.wait_for(daemon.run(), timeout=1.0)

        mock_server.close.assert_called_once_with()
        self.assertTrue(daemon.shutdown_complete_event.is_set())
        mock_remove_signal.assert_has_calls(
            (
                mock.call(signal.SIGINT),
                mock.call(signal.SIGTERM),
                mock.call(signal.SIGUSR1),
            )
        )

    async def test_run_cancels_stalled_idle_uds_readers_during_teardown(
        self,
    ) -> None:
        tmp_dir = tempfile.mkdtemp(dir="/tmp")
        self.addCleanup(shutil.rmtree, tmp_dir, True)
        sock_path = pathlib.Path(tmp_dir) / "daemon.sock"
        with mock.patch.object(constants, "UDS_PATH", sock_path):
            daemon = Daemon(port=15678)
        reader_registered = asyncio.Event()
        original_handle_uds_client = daemon.handle_uds_client

        async def track_idle_reader(
            client_reader: asyncio.StreamReader,
            client_writer: asyncio.StreamWriter,
        ) -> None:
            original_readline = client_reader.readline

            async def notify_before_readline() -> bytes:
                reader_registered.set()
                return await original_readline()

            with mock.patch.object(
                client_reader,
                "readline",
                autospec=True,
                side_effect=notify_before_readline,
            ):
                await original_handle_uds_client(client_reader, client_writer)

        with mock.patch.object(
            daemon,
            "handle_uds_client",
            autospec=True,
            side_effect=track_idle_reader,
        ):
            async with self._running_daemon(daemon) as run_task:
                reader, writer = await asyncio.open_unix_connection(
                    str(sock_path)
                )
                try:
                    await asyncio.wait_for(
                        reader_registered.wait(), timeout=2.0
                    )
                    self.assertEqual(len(daemon.idle_readers), 1)

                    daemon.stop_event.set()
                    exit_code = await asyncio.wait_for(run_task, timeout=2.0)
                    self.assertEqual(exit_code, 0)
                    self.assertFalse(daemon.idle_readers)
                    self.assertFalse(sock_path.exists())
                    self.assertEqual(
                        await asyncio.wait_for(reader.read(), timeout=1.0),
                        b"",
                    )
                finally:
                    writer.close()
                    with contextlib.suppress(ConnectionError):
                        await writer.wait_closed()

    async def test_run_unlink_owned_socket_inode_check(self) -> None:
        with self.subTest(case="preserves_replaced_inode"):
            daemon = Daemon(port=15678, session_id="unlink-inode-preserve")
            sock_path = daemon.socket_path
            async with self._running_daemon(daemon) as run_task:
                replacement = sock_path.with_name("replacement.sock")
                replacement.touch()
                os.replace(replacement, sock_path)
                daemon.stop_event.set()
                exit_code = await asyncio.wait_for(run_task, timeout=2.0)
            self.assertEqual(exit_code, 0)
            self.assertTrue(sock_path.exists())

        with self.subTest(case="unlinks_matching_inode"):
            daemon = Daemon(port=15678, session_id="unlink-inode-match")
            sock_path = daemon.socket_path
            async with self._running_daemon(daemon) as run_task:
                daemon.stop_event.set()
                exit_code = await asyncio.wait_for(run_task, timeout=2.0)
            self.assertEqual(exit_code, 0)
            self.assertFalse(sock_path.exists())

        with self.subTest(case="skips_unlink_when_socket_id_is_none"):
            daemon = Daemon(port=15678, session_id="unlink-none-id")
            sock_path = daemon.socket_path
            sock_path.parent.mkdir(parents=True, exist_ok=True)
            sock_path.touch()
            daemon._socket_id = None
            with mock.patch.object(
                session, "cleanup_session_dir", autospec=True
            ) as mock_cleanup_dir:
                daemon._cleanup_runtime_files()
            self.assertTrue(sock_path.exists())
            mock_cleanup_dir.assert_not_called()

    async def test_shutdown_teardown_aborts_clients_on_wait_closed_timeout(
        self,
    ) -> None:
        with self.subTest(case="server_with_abort_clients"):
            daemon = Daemon(port=15678)
            mock_server = mock.create_autospec(
                asyncio.Server, instance=True, spec_set=True
            )
            hang_event = asyncio.Event()
            self.addCleanup(hang_event.set)
            wait_calls = 0

            async def wait_closed_effect() -> None:
                nonlocal wait_calls
                wait_calls += 1
                if wait_calls == 1:
                    await hang_event.wait()

            mock_server.wait_closed.side_effect = wait_closed_effect

            with mock.patch.object(
                daemon_mod, "_SERVER_WAIT_CLOSED_TIMEOUT_SECS", 0.01
            ):
                await asyncio.wait_for(
                    daemon._shutdown_teardown(mock_server), timeout=1.0
                )

            mock_server.close.assert_called_once_with()
            self.assertTrue(daemon.shutdown_complete_event.is_set())
            mock_server.abort_clients.assert_called_once_with()

        with self.subTest(case="server_without_abort_clients"):
            daemon = Daemon(port=15678)
            hang_event = asyncio.Event()
            self.addCleanup(hang_event.set)

            class _FakeServerWithoutAbort:
                def __init__(self) -> None:
                    self.closed = False

                def close(self) -> None:
                    self.closed = True

                async def wait_closed(self) -> None:
                    await hang_event.wait()

            fake_server = _FakeServerWithoutAbort()
            teardown_server: Any = fake_server
            with mock.patch.object(
                daemon_mod, "_SERVER_WAIT_CLOSED_TIMEOUT_SECS", 0.01
            ):
                await asyncio.wait_for(
                    daemon._shutdown_teardown(teardown_server), timeout=1.0
                )

            self.assertTrue(fake_server.closed)
            self.assertTrue(daemon.shutdown_complete_event.is_set())

    def test_daemon_init_default_and_normalized_session_id(self) -> None:
        with self.subTest(case="uds_fallback"):
            default_daemon = Daemon(port=15678)
            self.assertIsNone(default_daemon.session_id)
            self.assertEqual(default_daemon.socket_path, constants.UDS_PATH)

        with self.subTest(case="normalized_session"):
            norm_daemon = Daemon(port=15678, session_id="my/session")
            self.assertEqual(
                norm_daemon.session_id,
                session.normalize_session_id("my/session"),
            )
            self.assertEqual(
                norm_daemon.socket_path,
                session.get_daemon_socket_path("my/session"),
            )

    def test_check_already_running_session(self) -> None:
        for label, session_id, expected_sid in (
            ("session_scoped", "active-sess", "active-sess"),
            ("uds_fallback", None, None),
        ):
            with self.subTest(case=label):
                daemon = Daemon(port=15678, session_id=session_id)
                daemon.dap_ready_event.set()
                daemon.connect_to_existing = True

                match_resp = daemon._check_already_running(
                    start_proto.StartRequest(connect=True)
                )
                self.assertIsNotNone(match_resp)
                assert match_resp is not None
                self.assertTrue(match_resp.success)
                self.assertEqual(
                    match_resp.body,
                    {
                        "uds_path": str(daemon.socket_path),
                        "session_id": expected_sid,
                    },
                )

                mismatch_resp = daemon._check_already_running(
                    start_proto.StartRequest(connect=False)
                )
                self.assertIsNotNone(mismatch_resp)
                assert mismatch_resp is not None
                self.assertFalse(mismatch_resp.success)

    async def test_run_binds_real_unix_server_and_cleans_up_session_dir(
        self,
    ) -> None:
        sock_dir = tempfile.mkdtemp(dir="/tmp")
        self.addCleanup(shutil.rmtree, sock_dir, True)
        read_fd, write_fd = os.pipe()

        def close_fd_ignore_ebadf(fd: int) -> None:
            try:
                os.close(fd)
            except OSError as err:
                if err.errno != errno.EBADF:
                    raise

        self.addCleanup(close_fd_ignore_ebadf, read_fd)
        self.addCleanup(close_fd_ignore_ebadf, write_fd)
        os.set_blocking(read_fd, False)

        loop = asyncio.get_running_loop()
        ready_fut = loop.create_future()

        def on_ready() -> None:
            try:
                data = os.read(read_fd, 1)
            except BlockingIOError:
                return
            except BaseException as err:
                if not ready_fut.done():
                    ready_fut.set_exception(err)
                loop.remove_reader(read_fd)
                return
            if not ready_fut.done():
                ready_fut.set_result(data)
            loop.remove_reader(read_fd)

        with mock.patch.dict(
            os.environ,
            {
                "ZXDB_CLI_RUNTIME_DIR": sock_dir,
                "FUCHSIA_BUILD_DIR_FROM_FX": "/out/default",
            },
            clear=True,
        ):
            daemon = Daemon(
                port=15678, ready_fd=write_fd, session_id="real-uds"
            )
            run_task = asyncio.create_task(daemon.run())
            loop.add_reader(read_fd, on_ready)
            try:
                done, _ = await asyncio.wait(
                    (ready_fut, run_task),
                    return_when=asyncio.FIRST_COMPLETED,
                    timeout=5.0,
                )
                if not done:
                    self.fail("Timed out waiting for daemon startup")
                if run_task.done() and not ready_fut.done():
                    await run_task
                    self.fail("Daemon exited before signaling readiness")
                self.assertEqual(await ready_fut, b"1")
                self.assertTrue(
                    stat.S_ISSOCK(os.lstat(daemon.socket_path).st_mode)
                )
                self.assertIsNotNone(daemon._socket_id)
            finally:
                loop.remove_reader(read_fd)
                if not ready_fut.done():
                    ready_fut.cancel()
                close_fd_ignore_ebadf(read_fd)
                daemon.stop_event.set()
                if not run_task.done():
                    await asyncio.wait_for(run_task, timeout=5.0)

            self.assertEqual(run_task.result(), 0)
            self.assertFalse(daemon.socket_path.exists())
            self.assertFalse(daemon.socket_path.parent.exists())

    def test_init_rejects_both_ready_fd_and_ready_fifo(self) -> None:
        with self.assertRaisesRegex(
            ValueError, "Cannot specify both ready_fd and ready_fifo"
        ):
            Daemon(
                port=15678,
                ready_fd=5,
                ready_fifo=pathlib.Path("/tmp/ready.fifo"),
            )

    def test_notify_ready_fifo_guards_and_writes_signal(self) -> None:
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp_dir:
            tmp_root = pathlib.Path(tmp_dir)
            fifo_path = tmp_root / "ready.fifo"
            os.mkfifo(fifo_path, 0o600)

            # No reader attached -> O_NONBLOCK hits ENXIO without blocking.
            Daemon(port=15678, ready_fifo=fifo_path)._notify_ready()

            # Reader attached -> writes b"1".
            read_fd = os.open(fifo_path, os.O_RDWR | os.O_NONBLOCK)
            try:
                Daemon(port=15678, ready_fifo=fifo_path)._notify_ready()
                self.assertEqual(os.read(read_fd, 1), b"1")
            finally:
                os.close(read_fd)

            # Regular file -> refused without modifying contents.
            regular_file = tmp_root / "regular.txt"
            regular_file.write_bytes(b"keep")
            with self.assertLogs(daemon_mod.logger, level="WARNING"):
                Daemon(port=15678, ready_fifo=regular_file)._notify_ready()
            self.assertEqual(regular_file.read_bytes(), b"keep")

            # Symlink to a FIFO -> refused via lstat / O_NOFOLLOW.
            symlink_fifo = tmp_root / "link.fifo"
            symlink_fifo.symlink_to(fifo_path)
            read_fd = os.open(fifo_path, os.O_RDWR | os.O_NONBLOCK)
            try:
                with self.assertLogs(daemon_mod.logger, level="WARNING"):
                    Daemon(port=15678, ready_fifo=symlink_fifo)._notify_ready()
                with self.assertRaises(BlockingIOError):
                    os.read(read_fd, 1)
            finally:
                os.close(read_fd)

    async def test_run_signals_readiness_via_ready_fifo(self) -> None:
        sock_dir = self.enterContext(tempfile.TemporaryDirectory(dir="/tmp"))
        fifo_path = pathlib.Path(sock_dir) / "ready.fifo"
        os.mkfifo(fifo_path, 0o600)
        read_fd = os.open(fifo_path, os.O_RDWR | os.O_NONBLOCK)
        loop = asyncio.get_running_loop()
        ready_fut: asyncio.Future[bytes] = loop.create_future()

        def on_ready() -> None:
            try:
                data = os.read(read_fd, 1)
            except BlockingIOError:
                return
            if not ready_fut.done():
                ready_fut.set_result(data)
            loop.remove_reader(read_fd)

        with mock.patch.dict(
            os.environ,
            {
                "ZXDB_CLI_RUNTIME_DIR": sock_dir,
                "FUCHSIA_BUILD_DIR_FROM_FX": "/out/default",
            },
            clear=True,
        ):
            daemon = Daemon(
                port=15678, ready_fifo=fifo_path, session_id="real-fifo"
            )
            run_task = asyncio.create_task(daemon.run())
            loop.add_reader(read_fd, on_ready)
            try:
                self.assertEqual(
                    await asyncio.wait_for(ready_fut, timeout=5.0), b"1"
                )
                self.assertTrue(
                    stat.S_ISSOCK(os.lstat(daemon.socket_path).st_mode)
                )
            finally:
                loop.remove_reader(read_fd)
                os.close(read_fd)
                daemon.stop_event.set()
                if not run_task.done():
                    await asyncio.wait_for(run_task, timeout=5.0)
            self.assertEqual(run_task.result(), 0)
            self.assertFalse(daemon.socket_path.exists())
            self.assertFalse(daemon.socket_path.parent.exists())

    async def test_run_cleans_empty_session_dir_when_bind_raises(self) -> None:
        captured_sockets: list[socket.socket] = []

        def fail_start(*_args: Any, **kwargs: Any) -> Any:
            if isinstance(kwargs.get("sock"), socket.socket):
                captured_sockets.append(kwargs["sock"])
            raise OSError("bind failed")

        daemon = Daemon(port=15678, session_id="bind-raise")
        with mock.patch.object(
            socket_utils, "asyncio", wraps=asyncio
        ) as mock_asyncio:
            mock_asyncio.start_unix_server = mock.create_autospec(
                asyncio.start_unix_server, side_effect=fail_start
            )
            with self.assertRaisesRegex(OSError, "bind failed"):
                await daemon.run()
        self.assertEqual(len(captured_sockets), 1)
        self.assertEqual(captured_sockets[0].fileno(), -1)
        self.assertIsNone(daemon._socket_id)
        self.assertFalse(daemon.socket_path.parent.exists())

    async def test_run_cancellation_during_start_serving_cleans_up_socket_and_dir(
        self,
    ) -> None:
        daemon = Daemon(port=15678, session_id="cancel-start-serving")
        real_start_unix_server = asyncio.start_unix_server
        start_serving_entered = asyncio.Event()
        real_server_ref: list[asyncio.AbstractServer] = []

        async def wrapped_start_unix_server(
            *args: Any, **kwargs: Any
        ) -> asyncio.AbstractServer:
            self.assertFalse(kwargs["start_serving"])
            self.assertFalse(kwargs["cleanup_socket"])
            server = await real_start_unix_server(*args, **kwargs)
            real_server_ref.append(server)

            async def blocking_start_serving() -> None:
                start_serving_entered.set()
                await asyncio.Future()

            patcher = mock.patch.object(
                server,
                "start_serving",
                autospec=True,
                side_effect=blocking_start_serving,
            )
            patcher.start()
            self.addCleanup(patcher.stop)
            return server

        with mock.patch.object(
            socket_utils, "asyncio", wraps=asyncio
        ) as mock_asyncio:
            mock_asyncio.start_unix_server = mock.create_autospec(
                real_start_unix_server, side_effect=wrapped_start_unix_server
            )
            run_task = asyncio.create_task(daemon.run())
            wait_task = asyncio.create_task(start_serving_entered.wait())
            try:
                done, _ = await asyncio.wait(
                    (wait_task, run_task),
                    return_when=asyncio.FIRST_COMPLETED,
                    timeout=5.0,
                )
                if not done:
                    self.fail("Timed out waiting for start_serving")
                if run_task.done() and not wait_task.done():
                    await run_task
                    self.fail("Daemon exited before start_serving")
                await wait_task
                self.assertTrue(daemon.socket_path.exists())
                run_task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await run_task
            finally:
                if not wait_task.done():
                    wait_task.cancel()
                    with contextlib.suppress(asyncio.CancelledError):
                        await wait_task
                if not run_task.done():
                    run_task.cancel()
                    with contextlib.suppress(asyncio.CancelledError):
                        await run_task

        self.assertIsNone(daemon._socket_id)
        self.assertFalse(daemon.socket_path.exists())
        self.assertFalse(daemon.socket_path.parent.exists())
        self.assertEqual(len(real_server_ref), 1)
        self.assertFalse(real_server_ref[0].is_serving())

    @mock.patch.object(session, "cleanup_session_dir", autospec=True)
    async def test_run_skips_cleanup_when_bind_fails_before_socket_id(
        self, mock_cleanup_dir: Mock
    ) -> None:
        daemon = Daemon(port=15678, session_id="sess-bind-fail")
        # Creating a directory at socket_path causes session.prepare_session_socket()
        # to raise PermissionError before a socket inode is bound.
        daemon.socket_path.mkdir(parents=True, exist_ok=True)
        with self.assertRaises(PermissionError):
            await daemon.run()

        self.assertIsNone(daemon._socket_id)
        mock_cleanup_dir.assert_not_called()
        self.assertTrue(daemon.socket_path.is_dir())

    def test_cleanup_runtime_files_holds_runtime_lock_before_session_dir_cleanup(
        self,
    ) -> None:
        daemon = Daemon(port=15678, session_id="sess-lock-order")
        with session.prepare_session_socket("sess-lock-order") as sock_path:
            sock_path.touch()
            st = os.lstat(sock_path)
            daemon._socket_id = (st.st_dev, st.st_ino)

        real_runtime_lock = session.runtime_lock
        real_cleanup_session_dir = session.cleanup_session_dir
        lock_depth = 0
        socket_unlinked_under_lock = False
        cleanup_saw_socket_missing = False

        @contextlib.contextmanager
        def tracking_lock(
            build_runtime_dir: pathlib.Path,
        ) -> Iterator[None]:
            nonlocal lock_depth, socket_unlinked_under_lock
            lock_depth += 1
            try:
                with real_runtime_lock(build_runtime_dir):
                    existed_on_enter = daemon.socket_path.exists()
                    yield
                    if (
                        existed_on_enter
                        and not daemon.socket_path.exists()
                        and lock_depth > 0
                    ):
                        socket_unlinked_under_lock = True
            finally:
                lock_depth -= 1

        def tracking_cleanup(path: pathlib.Path) -> None:
            nonlocal cleanup_saw_socket_missing
            cleanup_saw_socket_missing = not daemon.socket_path.exists()
            real_cleanup_session_dir(path)

        with (
            mock.patch.object(
                session,
                "runtime_lock",
                autospec=True,
                side_effect=tracking_lock,
            ),
            mock.patch.object(
                session,
                "cleanup_session_dir",
                autospec=True,
                side_effect=tracking_cleanup,
            ),
        ):
            daemon._cleanup_runtime_files()

        self.assertTrue(socket_unlinked_under_lock)
        self.assertTrue(cleanup_saw_socket_missing)
        self.assertFalse(daemon.socket_path.exists())
        self.assertFalse(daemon.socket_path.parent.exists())

    @mock.patch.object(session, "cleanup_session_dir", autospec=True)
    def test_cleanup_runtime_files_waits_for_runtime_lock_and_preserves_replacement(
        self, mock_cleanup_dir: Mock
    ) -> None:
        daemon = Daemon(port=15678, session_id="sess-lock-race")
        with session.prepare_session_socket("sess-lock-race") as sock_path:
            sock_path.touch()
            st_old = os.lstat(sock_path)
            daemon._socket_id = (st_old.st_dev, st_old.st_ino)

        build_runtime_dir = session.get_build_dir_runtime_dir()
        real_runtime_lock = session.runtime_lock
        entering_lock = threading.Event()

        @contextlib.contextmanager
        def signaling_lock(
            target_runtime_dir: pathlib.Path,
        ) -> Iterator[None]:
            entering_lock.set()
            with real_runtime_lock(target_runtime_dir):
                yield

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            with (
                real_runtime_lock(build_runtime_dir),
                mock.patch.object(
                    session,
                    "runtime_lock",
                    autospec=True,
                    side_effect=signaling_lock,
                ),
            ):
                cleanup_future = pool.submit(daemon._cleanup_runtime_files)
                self.assertTrue(entering_lock.wait(timeout=5.0))
                self.assertTrue(daemon.socket_path.exists())

                replacement = daemon.socket_path.parent / "replacement.tmp"
                replacement.touch()
                os.replace(replacement, daemon.socket_path)
                st_new = os.lstat(daemon.socket_path)

            cleanup_future.result(timeout=5.0)
        self.assertTrue(daemon.socket_path.exists())
        st_after = os.lstat(daemon.socket_path)
        self.assertEqual(
            (st_after.st_dev, st_after.st_ino),
            (st_new.st_dev, st_new.st_ino),
        )
        mock_cleanup_dir.assert_not_called()

    def test_cleanup_runtime_files_skips_lock_for_missing_runtime_dir(
        self,
    ) -> None:
        with (
            mock.patch.object(
                session, "runtime_lock", autospec=True
            ) as mock_lock,
            mock.patch.object(
                session, "cleanup_session_dir", autospec=True
            ) as mock_cleanup_dir,
        ):
            session_daemon = Daemon(port=15678, session_id="sess-missing-rt")
            session_daemon._socket_id = (1, 2)
            session_daemon._cleanup_runtime_files()
            mock_lock.assert_not_called()
            mock_cleanup_dir.assert_called_once_with(session_daemon.socket_path)

    def test_cleanup_runtime_files_propagates_unexpected_oserror(self) -> None:
        daemon = Daemon(port=15678, session_id="sess-perm-err")
        with session.prepare_session_socket("sess-perm-err") as sock_path:
            sock_path.touch()
            st = os.lstat(sock_path)
            daemon._socket_id = (st.st_dev, st.st_ino)

        with mock.patch.object(socket_utils, "os", wraps=os) as mock_os:
            mock_os.lstat.side_effect = PermissionError("denied")
            with self.assertRaises(PermissionError):
                daemon._cleanup_runtime_files()

    @mock.patch.object(session, "cleanup_session_dir", autospec=True)
    def test_cleanup_runtime_files_ignores_symlinks_and_path_errors(
        self, mock_cleanup_dir: Mock
    ) -> None:
        with self.subTest(case="symlink_parent"):
            with tempfile.TemporaryDirectory(dir="/tmp") as tmp_dir:
                real_dir = pathlib.Path(tmp_dir) / "real"
                real_dir.mkdir()
                victim = real_dir / "daemon.sock"
                victim.touch()
                build_runtime_dir = session.get_build_dir_runtime_dir()
                build_runtime_dir.mkdir(parents=True, mode=0o700)
                (build_runtime_dir / "sess-sym-parent").symlink_to(real_dir)

                sym_daemon = Daemon(port=15678, session_id="sess-sym-parent")
                st = os.lstat(victim)
                sym_daemon._socket_id = (st.st_dev, st.st_ino)
                sym_daemon._cleanup_runtime_files()
                self.assertTrue(victim.exists())
                mock_cleanup_dir.assert_not_called()

        with self.subTest(case="symlink_build_runtime_dir_and_lock"):
            with tempfile.TemporaryDirectory(dir="/tmp") as tmp_dir:
                tmp_root = pathlib.Path(tmp_dir)
                runtime_root = tmp_root / "runtime"
                runtime_root.mkdir(mode=0o700)
                target_dir = tmp_root / "real_runtime"
                target_sock = target_dir / "sess-sym" / "daemon.sock"
                target_sock.parent.mkdir(parents=True, mode=0o700)
                target_sock.touch()
                st = os.lstat(target_sock)

                with mock.patch.dict(
                    os.environ,
                    {
                        "ZXDB_CLI_RUNTIME_DIR": str(runtime_root),
                        "FUCHSIA_BUILD_DIR_FROM_FX": "/out/default",
                    },
                    clear=True,
                ):
                    build_runtime_dir = session.get_build_dir_runtime_dir()
                    build_runtime_dir.symlink_to(target_dir)
                    sym_daemon = Daemon(port=15678, session_id="sess-sym")
                    sym_daemon._socket_id = (st.st_dev, st.st_ino)
                    sym_daemon._cleanup_runtime_files()
                    self.assertTrue(target_sock.exists())
                    build_runtime_dir.unlink()

                    build_runtime_dir.mkdir(mode=0o700)
                    (build_runtime_dir / ".lock").symlink_to(
                        tmp_root / "outside"
                    )
                    lock_daemon = Daemon(port=15678, session_id="sess-lock-sym")
                    lock_daemon.socket_path.parent.mkdir(mode=0o700)
                    lock_daemon.socket_path.touch()
                    lock_st = os.lstat(lock_daemon.socket_path)
                    lock_daemon._socket_id = (lock_st.st_dev, lock_st.st_ino)
                    lock_daemon._cleanup_runtime_files()
                    self.assertTrue(lock_daemon.socket_path.exists())
                    mock_cleanup_dir.assert_not_called()

        for err_no in (errno.ELOOP, errno.ENAMETOOLONG):
            with self.subTest(errno=err_no):
                daemon = Daemon(port=15678, session_id="sess-lstat-err")
                with session.prepare_session_socket("sess-lstat-err") as sock:
                    sock.touch()
                    st = os.lstat(sock)
                    daemon._socket_id = (st.st_dev, st.st_ino)
                with mock.patch.object(socket_utils, "os", wraps=os) as mock_os:
                    mock_os.lstat.side_effect = OSError(err_no, "path error")
                    daemon._cleanup_runtime_files()
                mock_cleanup_dir.assert_not_called()

    async def test_bind_and_cleanup_daemon_socket_legacy_smoke(self) -> None:
        tmp_dir = tempfile.mkdtemp(dir="/tmp")
        self.addCleanup(shutil.rmtree, tmp_dir, True)
        sock_path = pathlib.Path(tmp_dir) / "legacy.sock"

        async def noop_cb(
            _reader: asyncio.StreamReader, writer: asyncio.StreamWriter
        ) -> None:
            writer.close()
            await writer.wait_closed()

        (
            server,
            bound_path,
            socket_id,
        ) = await socket_utils.bind_daemon_unix_server(
            noop_cb, sock_path, session_id=None
        )
        try:
            self.assertEqual(bound_path, sock_path)
            self.assertTrue(session.is_unix_socket_live(sock_path))
            with self.assertRaises(FileExistsError) as ctx:
                await socket_utils.bind_daemon_unix_server(
                    noop_cb, sock_path, session_id=None
                )
            self.assertEqual(ctx.exception.errno, errno.EADDRINUSE)
        finally:
            server.close()
            await server.wait_closed()
            socket_utils.cleanup_daemon_socket(
                bound_path, socket_id, session_id=None
            )
        self.assertFalse(sock_path.exists())

    async def test_bind_daemon_unix_server_rollback_aborts_clients_and_bounds_wait_closed(
        self,
    ) -> None:
        self.assertGreater(socket_utils._BIND_ROLLBACK_WAIT_CLOSED_TIMEOUT_S, 0)
        sock_path = session.get_daemon_socket_path("rollback-wait-timeout")
        real_start_unix_server = asyncio.start_unix_server
        real_wait_for = asyncio.wait_for
        allow_wait_closed = asyncio.Event()
        real_servers: list[tuple[asyncio.AbstractServer, Any, Any]] = []
        wait_for_timeouts: list[float | None] = []
        abort_mock_ref: list[Mock] = []

        async def noop_cb(
            _reader: asyncio.StreamReader, writer: asyncio.StreamWriter
        ) -> None:
            writer.close()
            await writer.wait_closed()

        lock_file = session.get_build_dir_runtime_dir() / ".lock"

        def assert_runtime_lock_released() -> None:
            with open(lock_file, "r+b") as lock_fh:
                fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                fcntl.flock(lock_fh.fileno(), fcntl.LOCK_UN)

        with contextlib.ExitStack() as stack:

            async def failing_start_unix_server(
                *args: Any, **kwargs: Any
            ) -> asyncio.AbstractServer:
                assert_runtime_lock_released()
                self.assertTrue(session.is_unix_socket_live(sock_path))
                server = await real_start_unix_server(*args, **kwargs)
                real_close = server.close
                real_wait_closed = server.wait_closed
                real_abort = getattr(server, "abort_clients", None)
                self.assertIsNotNone(real_abort)
                assert real_abort is not None
                real_servers.append((server, real_close, real_wait_closed))

                async def fail_start_serving() -> None:
                    assert_runtime_lock_released()
                    self.assertTrue(session.is_unix_socket_live(sock_path))
                    raise RuntimeError("serve boom")

                async def stalled_wait_closed() -> None:
                    await allow_wait_closed.wait()

                stack.enter_context(
                    mock.patch.object(
                        server,
                        "start_serving",
                        autospec=True,
                        side_effect=fail_start_serving,
                    )
                )
                abort_mock_ref.append(
                    stack.enter_context(
                        mock.patch.object(
                            server,
                            "abort_clients",
                            autospec=True,
                            wraps=real_abort,
                        )
                    )
                )
                stack.enter_context(
                    mock.patch.object(
                        server,
                        "wait_closed",
                        autospec=True,
                        side_effect=stalled_wait_closed,
                    )
                )
                return server

            async def spy_wait_for(
                fut: Any, timeout: float | None = None
            ) -> Any:
                assert_runtime_lock_released()
                wait_for_timeouts.append(timeout)
                return await real_wait_for(fut, timeout=timeout)

            mock_asyncio = stack.enter_context(
                mock.patch.object(socket_utils, "asyncio", wraps=asyncio)
            )
            mock_asyncio.start_unix_server = mock.create_autospec(
                real_start_unix_server, side_effect=failing_start_unix_server
            )
            mock_asyncio.wait_for = mock.create_autospec(
                real_wait_for, side_effect=spy_wait_for
            )
            stack.enter_context(
                mock.patch.object(
                    socket_utils, "_BIND_ROLLBACK_WAIT_CLOSED_TIMEOUT_S", 0.0
                )
            )

            try:
                with self.assertRaisesRegex(RuntimeError, "serve boom"):
                    await socket_utils.bind_daemon_unix_server(
                        noop_cb, sock_path, session_id="rollback-wait-timeout"
                    )
            finally:
                allow_wait_closed.set()
                await asyncio.sleep(0)
                for _server, real_close, real_wait_closed in real_servers:
                    real_close()
                    await real_wait_closed()

        self.assertEqual(len(abort_mock_ref), 1)
        abort_mock_ref[0].assert_called_once_with()
        self.assertSequenceEqual(wait_for_timeouts, (0.0,))
        self.assertFalse(sock_path.exists())
        self.assertFalse(sock_path.parent.exists())
        assert_runtime_lock_released()


@contextlib.contextmanager
def _intercept_sigusr1_handlers(
    on_register: Callable[[Callable[..., Any]], Callable[..., Any] | None]
    | None = None,
    *,
    install: bool = True,
) -> Iterator[Sequence[Callable[..., Any]]]:
    loop = asyncio.get_running_loop()
    registered: list[Callable[..., Any]] = []
    orig_add = loop.add_signal_handler

    def wrapped_add(sig: int, callback: Callable[..., Any], *args: Any) -> None:
        if sig == signal.SIGUSR1:
            registered.append(callback)
            effective_cb = (
                on_register(callback) if on_register is not None else None
            )
            if install:
                orig_add(
                    sig,
                    effective_cb if effective_cb is not None else callback,
                    *args,
                )
        else:
            orig_add(sig, callback, *args)

    with mock.patch.object(
        loop, "add_signal_handler", autospec=True, side_effect=wrapped_add
    ):
        yield registered


class TestStartDapServer(DaemonTestCase):
    def setUp(self) -> None:
        super().setUp()
        self.zxdb_path = pathlib.Path("/out/default/host_x64/zxdb")
        self.agent_socket_path = pathlib.Path("/tmp/zxdb-agent-test/agent.sock")
        self.mock_bridge = mock.create_autospec(
            bridge_mod.DebugAgentBridge, instance=True, spec_set=True
        )
        self.mock_bridge.unix_socket_path = self.agent_socket_path
        self.mock_bridge.relay_error = None
        self.mock_bridge.close.return_value = None
        self.mock_resolve_zxdb = self.enterContext(
            mock.patch.object(
                host_env,
                "resolve_zxdb_path",
                autospec=True,
                spec_set=True,
                return_value=self.zxdb_path,
            )
        )
        self.mock_register_symbols = self.enterContext(
            mock.patch.object(
                host_env,
                "ensure_symbol_index_registered",
                autospec=True,
                spec_set=True,
            )
        )
        self.mock_bridge_start = self.enterContext(
            mock.patch.object(
                bridge_mod.DebugAgentBridge,
                "start",
                autospec=True,
                return_value=self.mock_bridge,
            )
        )
        self.mock_async_cmd_create = self.enterContext(
            mock.patch.object(
                AsyncCommand,
                "create",
                autospec=True,
            )
        )
        self.mock_ensure_serving = self.enterContext(
            mock.patch.object(
                target_repo_mod.TargetRepoManager,
                "ensure_serving",
                autospec=True,
                spec_set=True,
                return_value=None,
            )
        )
        self.mock_dap_proc = _make_mock_dap_proc()
        self.mock_async_cmd_create.return_value = self.mock_dap_proc

    def _capture_loop_exceptions(self) -> Sequence[Mapping[str, Any]]:
        loop = asyncio.get_running_loop()
        loop_exceptions: list[dict[str, Any]] = []
        orig_exception_handler = loop.get_exception_handler()
        self.addCleanup(loop.set_exception_handler, orig_exception_handler)
        loop.set_exception_handler(
            lambda _loop, context: loop_exceptions.append(context)
        )
        return loop_exceptions

    async def test_start_dap_server_returns_target_repo_error(self) -> None:
        self.mock_ensure_serving.side_effect = target_repo_mod.TargetRepoError(
            "Failed to start package server"
        )

        daemon = Daemon(port=15678)
        resp = await daemon._start_dap_server()

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.assertEqual(resp.message, "Failed to start package server")
        self.mock_resolve_zxdb.assert_called_once_with()
        self.mock_ensure_serving.assert_awaited_once_with(daemon.target_repo)
        self.mock_register_symbols.assert_not_called()
        self.mock_bridge_start.assert_not_awaited()
        self.mock_async_cmd_create.assert_not_awaited()

    async def test_start_dap_server_returns_missing_zxdb_error(self) -> None:
        self.mock_resolve_zxdb.side_effect = FileNotFoundError(
            "zxdb host tool not found"
        )

        daemon = Daemon(port=15678)
        resp = await daemon._start_dap_server()

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.assertEqual(resp.message, "zxdb host tool not found")
        self.mock_ensure_serving.assert_not_awaited()
        self.mock_register_symbols.assert_not_called()
        self.mock_bridge_start.assert_not_awaited()
        self.mock_async_cmd_create.assert_not_awaited()

    async def test_start_dap_server_returns_bridge_start_error(self) -> None:
        self.mock_bridge_start.side_effect = bridge_mod.DebugAgentBridgeError(
            "No Fuchsia targets found"
        )

        daemon = Daemon(port=15678)
        resp = await daemon._start_dap_server()

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.assertEqual(resp.message, "No Fuchsia targets found")
        self.mock_register_symbols.assert_called_once_with()
        self.mock_async_cmd_create.assert_not_awaited()
        self.assertIsNone(daemon._debug_bridge)

    async def test_start_dap_server_spawns_zxdb_directly_with_bridge_socket(
        self,
    ) -> None:
        terminated = asyncio.Event()
        events: list[str] = []
        mock_dap_proc = _make_mock_dap_proc(terminated, return_code=-15)
        orig_terminate = mock_dap_proc.terminate.side_effect

        def record_terminate() -> None:
            events.append("terminate_zxdb")
            if orig_terminate is not None:
                orig_terminate()

        mock_dap_proc.terminate.side_effect = record_terminate

        async def record_bridge_close() -> None:
            events.append("close_bridge")

        self.mock_bridge.close.side_effect = record_bridge_close
        self.mock_async_cmd_create.return_value = mock_dap_proc
        loop = asyncio.get_running_loop()

        def trigger_sigusr1(callback: Callable[..., Any]) -> None:
            if callback is not daemon_mod._ignore_sigusr1:
                loop.call_soon(callback)

        daemon = Daemon(port=15678)
        with _intercept_sigusr1_handlers(trigger_sigusr1):
            resp = await daemon._start_dap_server()

        self.assertIsNone(resp)
        self.mock_register_symbols.assert_called_once_with()
        self.mock_bridge_start.assert_awaited_once_with(
            socket_dir=None,
            stop_event=daemon.stop_event,
            on_fc_imported=daemon._reinstall_shutdown_signal_handlers,
            bootstrap_timeout=daemon_mod._DAP_READY_TIMEOUT_SECS,
        )
        self.mock_async_cmd_create.assert_awaited_once_with(
            os.fspath(self.zxdb_path),
            f"--unix-connect={self.agent_socket_path}",
            "--enable-debug-adapter",
            f"--signal-when-ready={os.getpid()}",
            "--debug-adapter-port",
            "15678",
        )
        await daemon.cleanup_session_resources()
        self.assertSequenceEqual(events, ("terminate_zxdb", "close_bridge"))
        self.assertIsNone(daemon._debug_bridge)

    async def test_start_dap_server_passes_session_socket_dir_and_omits_none_port(
        self,
    ) -> None:
        self.mock_async_cmd_create.return_value = _make_mock_dap_proc(
            asyncio.Event()
        )
        loop = asyncio.get_running_loop()

        def trigger_sigusr1(callback: Callable[..., Any]) -> None:
            if callback is not daemon_mod._ignore_sigusr1:
                loop.call_soon(callback)

        daemon = Daemon(port=None, session_id="my-session")
        with _intercept_sigusr1_handlers(trigger_sigusr1):
            resp = await daemon._start_dap_server()

        self.assertIsNone(resp)
        self.mock_bridge_start.assert_awaited_once_with(
            socket_dir=daemon.socket_path.parent,
            stop_event=daemon.stop_event,
            on_fc_imported=daemon._reinstall_shutdown_signal_handlers,
            bootstrap_timeout=daemon_mod._DAP_READY_TIMEOUT_SECS,
        )
        self.mock_async_cmd_create.assert_awaited_once_with(
            os.fspath(self.zxdb_path),
            f"--unix-connect={self.agent_socket_path}",
            "--enable-debug-adapter",
            f"--signal-when-ready={os.getpid()}",
        )
        await daemon.cleanup_session_resources()

    async def test_reinstall_shutdown_signal_handlers_respects_flag(
        self,
    ) -> None:
        daemon = Daemon(port=15678)
        loop = asyncio.get_running_loop()
        with mock.patch.object(loop, "add_signal_handler") as mock_add:
            daemon._reinstall_shutdown_signal_handlers()
            mock_add.assert_not_called()

            daemon._shutdown_signals_registered = True
            daemon._reinstall_shutdown_signal_handlers()
            self.assertEqual(mock_add.call_count, 2)
            mock_add.assert_any_call(signal.SIGINT, daemon.stop_event.set)
            mock_add.assert_any_call(signal.SIGTERM, daemon.stop_event.set)

    async def test_stop_event_after_bridge_start_closes_bridge_without_spawning_zxdb(
        self,
    ) -> None:
        daemon = Daemon(port=15678)

        async def start_and_stop(**_kwargs: Any) -> Any:
            daemon.stop_event.set()
            return self.mock_bridge

        self.mock_bridge_start.side_effect = start_and_stop
        resp = await daemon._start_dap_server()

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.assertEqual(resp.message, "Daemon stopping")
        self.mock_async_cmd_create.assert_not_awaited()
        self.mock_bridge.close.assert_awaited_once_with()
        self.assertIsNone(daemon._debug_bridge)

    async def test_shared_startup_timeout_exhausted_by_bridge_skips_zxdb(
        self,
    ) -> None:
        daemon = Daemon(port=15678)

        async def slow_bridge_start(**_kwargs: Any) -> Any:
            await asyncio.sleep(0.02)
            return self.mock_bridge

        self.mock_bridge_start.side_effect = slow_bridge_start
        with mock.patch.object(daemon_mod, "_DAP_READY_TIMEOUT_SECS", 0.01):
            resp = await daemon._start_dap_server()

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.assertIn("Timed out waiting 0.01s", resp.message or "")
        self.mock_async_cmd_create.assert_not_awaited()
        self.mock_bridge.close.assert_awaited_once_with()
        self.assertIsNone(daemon._debug_bridge)

    async def test_early_exit_includes_bridge_relay_error(self) -> None:
        self.mock_bridge.relay_error = RuntimeError("fdomain reset")
        self.mock_dap_proc.run_to_completion.return_value = CommandOutput(
            stdout="",
            stderr="",
            return_code=1,
            runtime=0.1,
            wrapper_return_code=None,
        )

        daemon = Daemon(port=15678)
        resp = await daemon._start_dap_server()

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.assertIn("zxdb exited early with code 1", resp.message or "")
        self.assertIn(
            "Debug IPC bridge error: fdomain reset", resp.message or ""
        )

    async def test_start_dap_server_core_file_skips_target_repo_and_bridge(
        self,
    ) -> None:
        self.mock_dap_proc.run_to_completion.return_value = CommandOutput(
            stdout="",
            stderr="bad dump\n",
            return_code=1,
            runtime=0.1,
            wrapper_return_code=None,
        )

        daemon = Daemon(port=15678)
        daemon.core_file = "/tmp/archivist.a.zst"
        resp = await daemon._start_dap_server()

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.mock_ensure_serving.assert_not_awaited()
        self.mock_bridge_start.assert_not_awaited()
        self.mock_register_symbols.assert_called_once_with()
        self.mock_async_cmd_create.assert_awaited_once_with(
            os.fspath(self.zxdb_path),
            "--core=/tmp/archivist.a.zst",
            "--enable-debug-adapter",
            f"--signal-when-ready={os.getpid()}",
            "--debug-adapter-port",
            "15678",
        )
        self.assertIsNone(daemon._debug_bridge)

    def test_check_already_running_rejects_core_file_mismatch(self) -> None:
        daemon = Daemon(port=15678)
        daemon.dap_ready_event.set()
        daemon.connect_to_existing = False
        daemon.core_file = "/tmp/a.zst"

        match_resp = daemon._check_already_running(
            StartRequest(port=15678, connect=False, core_file="/tmp/a.zst")
        )
        self.assertIsNotNone(match_resp)
        assert match_resp is not None
        self.assertTrue(match_resp.success)

        mismatch_resp = daemon._check_already_running(
            StartRequest(port=15678, connect=False, core_file="/tmp/b.zst")
        )
        self.assertIsNotNone(mismatch_resp)
        assert mismatch_resp is not None
        self.assertFalse(mismatch_resp.success)
        assert mismatch_resp.message is not None
        self.assertIn("core_file", mismatch_resp.message)

    async def test_start_dap_server_early_exit(self) -> None:
        # Simulate early exit without stderr/stdout output.
        self.mock_dap_proc.run_to_completion.return_value = CommandOutput(
            stdout="",
            stderr="",
            return_code=123,
            runtime=0.1,
            wrapper_return_code=None,
        )

        daemon = Daemon(port=15678)
        resp = await daemon._start_dap_server()

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.assertEqual(resp.message, "zxdb exited early with code 123")
        self.mock_dap_proc.terminate.assert_not_called()
        self.mock_dap_proc.kill.assert_not_called()
        self.assertEqual(self.mock_bridge.close.await_count, 1)
        self.assertIsNone(daemon._debug_bridge)

        # Simulate early exit with stderr, stdout, and oversized output.
        self.mock_dap_proc.run_to_completion.return_value = CommandOutput(
            stdout="stdout detail\n",
            stderr="RepositoryNotFound\n",
            return_code=1,
            runtime=0.1,
            wrapper_return_code=None,
        )
        resp_with_err = await daemon._start_dap_server()
        self.assertIsNotNone(resp_with_err)
        assert resp_with_err is not None
        self.assertFalse(resp_with_err.success)
        self.assertEqual(
            resp_with_err.message,
            "zxdb exited early with code 1: RepositoryNotFound\nstdout detail",
        )
        self.mock_dap_proc.terminate.assert_not_called()
        self.mock_dap_proc.kill.assert_not_called()
        self.assertEqual(self.mock_bridge.close.await_count, 2)

        self.mock_dap_proc.run_to_completion.return_value = CommandOutput(
            stdout="HEAD" + "x" * 3000 + "TAIL",
            stderr="",
            return_code=2,
            runtime=0.1,
            wrapper_return_code=None,
        )
        resp_long = await daemon._start_dap_server()
        self.assertIsNotNone(resp_long)
        assert resp_long is not None
        self.assertFalse(resp_long.success)
        self.assertIsNotNone(resp_long.message)
        assert resp_long.message is not None
        self.assertIn("zxdb exited early with code 2: ...", resp_long.message)
        self.assertIn("TAIL", resp_long.message)
        self.assertNotIn("HEAD", resp_long.message)
        self.assertLessEqual(len(resp_long.message), 2100)
        self.mock_dap_proc.terminate.assert_not_called()
        self.mock_dap_proc.kill.assert_not_called()
        self.assertEqual(self.mock_bridge.close.await_count, 3)

        # Simulate SIGUSR1 and immediate process exit completing together.
        loop = asyncio.get_running_loop()
        self.mock_dap_proc.run_to_completion.return_value = CommandOutput(
            stdout="",
            stderr="crash after ready\n",
            return_code=7,
            runtime=0.1,
            wrapper_return_code=None,
        )

        def fire_sigusr1_before_wait(callback: Callable[..., Any]) -> None:
            if callback is not daemon_mod._ignore_sigusr1:
                loop.call_soon(callback)

        with _intercept_sigusr1_handlers(
            fire_sigusr1_before_wait, install=False
        ):
            resp_race = await daemon._start_dap_server()
        self.assertIsNotNone(resp_race)
        assert resp_race is not None
        self.assertFalse(resp_race.success)
        self.assertEqual(
            resp_race.message,
            "zxdb exited early with code 7: crash after ready",
        )
        self.assertEqual(len(daemon.background_tasks), 0)
        self.assertIsNone(daemon._dap_wait_task)
        self.assertEqual(self.mock_bridge.close.await_count, 4)
        self.assertIsNone(daemon._debug_bridge)

    async def test_start_dap_server_aborts_on_stop_event_and_cancels_dap_wait_task(
        self,
    ) -> None:
        dap_wait_started = asyncio.Event()
        dap_wait_cancelled = asyncio.Event()
        release_wait = asyncio.Event()
        self.addCleanup(release_wait.set)
        self.mock_dap_proc = _make_mock_dap_proc(
            started=dap_wait_started,
            release=release_wait,
            cancelled=dap_wait_cancelled,
        )
        self.mock_async_cmd_create.return_value = self.mock_dap_proc

        daemon = Daemon(port=15678)
        with mock.patch.object(daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 0.01):
            start_task = asyncio.create_task(daemon._start_dap_server())
            await dap_wait_started.wait()
            daemon.stop_event.set()
            resp = await asyncio.wait_for(start_task, timeout=1.0)

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.assertEqual(resp.message, "Daemon stopping")
        self.assertTrue(dap_wait_cancelled.is_set())
        self.assertEqual(len(daemon.background_tasks), 0)
        self.mock_dap_proc.terminate.assert_called_once_with()
        self.mock_dap_proc.kill.assert_called_once_with()
        self.mock_bridge.close.assert_awaited_once_with()
        self.assertIsNone(daemon.dap_proc)
        self.assertIsNone(daemon._debug_bridge)
        self.assertNotIn(
            signal.getsignal(signal.SIGUSR1), (signal.SIG_DFL, signal.SIG_IGN)
        )

    async def test_start_dap_server_cancellation_terminates_dap_proc(
        self,
    ) -> None:
        dap_wait_started = asyncio.Event()
        release_wait = asyncio.Event()
        self.addCleanup(release_wait.set)
        self.mock_dap_proc = _make_mock_dap_proc(
            started=dap_wait_started, release=release_wait
        )
        self.mock_async_cmd_create.return_value = self.mock_dap_proc

        daemon = Daemon(port=15678)
        with mock.patch.object(daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 0.01):
            start_task = asyncio.create_task(daemon._start_dap_server())
            await dap_wait_started.wait()
            start_task.cancel()

            with self.assertRaises(asyncio.CancelledError):
                await start_task

        self.mock_dap_proc.terminate.assert_called_once_with()
        self.mock_dap_proc.kill.assert_called_once_with()
        self.mock_bridge.close.assert_awaited_once_with()
        self.assertIsNone(daemon.dap_proc)
        self.assertIsNone(daemon._debug_bridge)
        self.assertNotIn(
            signal.getsignal(signal.SIGUSR1), (signal.SIG_DFL, signal.SIG_IGN)
        )

    async def test_reap_dap_proc_graceful_terminate_without_sigkill(
        self,
    ) -> None:
        with self.subTest(
            case="cleanup_session_resources_reuses_dap_wait_task"
        ):
            terminated = asyncio.Event()
            mock_dap_proc = _make_mock_dap_proc(terminated, return_code=-15)
            self.mock_async_cmd_create.return_value = mock_dap_proc

            loop = asyncio.get_running_loop()

            def trigger_sigusr1(callback: Callable[..., Any]) -> None:
                if callback is not daemon_mod._ignore_sigusr1:
                    loop.call_soon(callback)

            daemon = Daemon(port=15678)
            with _intercept_sigusr1_handlers(trigger_sigusr1):
                resp = await daemon._start_dap_server()

            self.assertIsNone(resp)
            self.assertIsNotNone(daemon._dap_wait_task)
            dap_wait_task = daemon._dap_wait_task
            assert dap_wait_task is not None

            await asyncio.wait_for(
                daemon.cleanup_session_resources(), timeout=1.0
            )

            self.assertEqual(mock_dap_proc.run_to_completion.call_count, 1)
            self.assertFalse(dap_wait_task.cancelled())
            self.assertTrue(dap_wait_task.done())
            mock_dap_proc.terminate.assert_called_once_with()
            mock_dap_proc.kill.assert_not_called()
            self.assertEqual(self.mock_bridge.close.await_count, 1)
            self.assertIsNone(daemon.dap_proc)
            self.assertIsNone(daemon._dap_wait_task)
            self.assertIsNone(daemon._debug_bridge)

        with self.subTest(case="start_dap_server_stop_event_graceful_exit"):
            terminated = asyncio.Event()
            wait_started = asyncio.Event()
            mock_dap_proc = _make_mock_dap_proc(
                terminated, return_code=-15, started=wait_started
            )
            self.mock_async_cmd_create.return_value = mock_dap_proc

            daemon = Daemon(port=15678)
            start_task = asyncio.create_task(daemon._start_dap_server())
            await wait_started.wait()
            daemon.stop_event.set()
            resp = await asyncio.wait_for(start_task, timeout=1.0)

            self.assertIsNotNone(resp)
            assert resp is not None
            self.assertFalse(resp.success)
            self.assertEqual(resp.message, "Daemon stopping")
            mock_dap_proc.terminate.assert_called_once_with()
            mock_dap_proc.kill.assert_not_called()
            self.assertEqual(self.mock_bridge.close.await_count, 2)
            self.assertIsNone(daemon.dap_proc)
            self.assertIsNone(daemon._debug_bridge)

    @mock.patch.object(daemon_mod, "_TEARDOWN_GRACE_PERIOD_SECS", 10.0)
    async def test_start_dap_server_finally_completes_cleanup_on_repeated_cancellation(
        self,
    ) -> None:
        dap_wait_started = asyncio.Event()
        terminate_called = asyncio.Event()
        allow_exit = asyncio.Event()
        self.addCleanup(allow_exit.set)
        dap_wait_cancelled = asyncio.Event()

        self.mock_dap_proc = _make_mock_dap_proc(
            terminate_called,
            return_code=-15,
            started=dap_wait_started,
            release=allow_exit,
            cancelled=dap_wait_cancelled,
        )
        self.mock_async_cmd_create.return_value = self.mock_dap_proc

        daemon = Daemon(port=15678)
        with _intercept_sigusr1_handlers() as registered_handlers:
            start_task = asyncio.create_task(daemon._start_dap_server())
            await dap_wait_started.wait()
            start_task.cancel()
            await asyncio.wait_for(terminate_called.wait(), timeout=1.0)

            self.assertEqual(len(registered_handlers), 2)
            self.assertIs(registered_handlers[1], daemon_mod._ignore_sigusr1)

            # Send repeated cancellations while _reap_dap_proc is awaiting exit.
            start_task.cancel()
            await asyncio.sleep(0)
            start_task.cancel()
            await asyncio.sleep(0)
            self.assertFalse(start_task.done())

            allow_exit.set()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(start_task, timeout=1.0)

        self.assertFalse(dap_wait_cancelled.is_set())
        self.mock_dap_proc.terminate.assert_called_once_with()
        self.mock_dap_proc.kill.assert_not_called()
        self.mock_bridge.close.assert_awaited_once_with()
        self.assertIsNone(daemon.dap_proc)
        self.assertIsNone(daemon._debug_bridge)

    async def test_start_dap_server_duplicate_sigusr1_is_safe(self) -> None:
        terminated = asyncio.Event()
        self.mock_async_cmd_create.return_value = _make_mock_dap_proc(
            terminated
        )

        daemon = Daemon(port=15678)
        self.addAsyncCleanup(daemon.cleanup_session_resources)
        loop = asyncio.get_running_loop()
        loop_exceptions = self._capture_loop_exceptions()
        first_registration = True

        def fire_duplicate(callback: Callable[..., Any]) -> None:
            nonlocal first_registration
            if first_registration:
                first_registration = False
                loop.call_soon(callback)
                loop.call_soon(callback)

        with _intercept_sigusr1_handlers(
            fire_duplicate, install=False
        ) as registered_handlers, mock.patch.object(
            loop,
            "remove_signal_handler",
            autospec=True,
            wraps=loop.remove_signal_handler,
        ) as mock_remove:
            resp = await daemon._start_dap_server()

        self.assertIsNone(resp)
        self.assertSequenceEqual(loop_exceptions, ())
        mock_remove.assert_not_called()
        self.assertEqual(len(registered_handlers), 2)
        self.assertIs(registered_handlers[1], daemon_mod._ignore_sigusr1)
        self.assertEqual(len(daemon.background_tasks), 1)

    async def test_start_dap_server_handles_early_sigusr1_during_zxdb_start_repeatedly(
        self,
    ) -> None:
        terminated = asyncio.Event()
        mock_dap_proc = _make_mock_dap_proc(terminated)
        sigusr1_handled = asyncio.Event()

        def wrap_sigusr1_handler(
            callback: Callable[..., Any],
        ) -> Callable[..., Any]:
            def wrapped_callback(*cb_args: Any) -> None:
                try:
                    callback(*cb_args)
                finally:
                    sigusr1_handled.set()

            return wrapped_callback

        async def start_and_signal(*_args: Any) -> AsyncCommand:
            self.assertNotIn(
                signal.getsignal(signal.SIGUSR1),
                (signal.SIG_DFL, signal.SIG_IGN),
            )
            sigusr1_handled.clear()
            os.kill(os.getpid(), signal.SIGUSR1)
            await asyncio.wait_for(sigusr1_handled.wait(), timeout=1.0)
            return mock_dap_proc

        self.mock_async_cmd_create.side_effect = start_and_signal

        daemon = Daemon(port=15678)
        self.addAsyncCleanup(daemon.cleanup_session_resources)

        with _intercept_sigusr1_handlers(wrap_sigusr1_handler):
            first_resp = await daemon._start_dap_server()
            self.assertIsNone(first_resp)
            self.assertEqual(len(daemon.background_tasks), 1)

            await daemon.cleanup_session_resources()
            terminated.clear()

            second_resp = await daemon._start_dap_server()
            self.assertIsNone(second_resp)
            self.assertEqual(len(daemon.background_tasks), 1)
            self.assertNotIn(
                signal.getsignal(signal.SIGUSR1),
                (signal.SIG_DFL, signal.SIG_IGN),
            )

    async def test_start_dap_server_absorbs_late_sigusr1_without_removing_handler(
        self,
    ) -> None:
        loop = asyncio.get_running_loop()
        loop_exceptions = self._capture_loop_exceptions()

        sigusr1_handled = asyncio.Event()
        orig_ignore_sigusr1 = daemon_mod._ignore_sigusr1

        def record_sigusr1() -> None:
            try:
                orig_ignore_sigusr1()
            finally:
                sigusr1_handled.set()

        self.mock_dap_proc.run_to_completion.return_value = CommandOutput(
            "", "", 1, 0.1, None
        )

        daemon = Daemon(port=15678)
        self.addAsyncCleanup(daemon.cleanup_session_resources)

        with mock.patch.object(
            daemon_mod,
            "_ignore_sigusr1",
            autospec=True,
            side_effect=record_sigusr1,
        ), mock.patch.object(
            loop,
            "remove_signal_handler",
            autospec=True,
            wraps=loop.remove_signal_handler,
        ) as mock_remove:
            with self.subTest(case="after_early_exit"):
                self.mock_async_cmd_create.side_effect = None
                self.mock_async_cmd_create.return_value = self.mock_dap_proc
                resp = await daemon._start_dap_server()
                self.assertIsNotNone(resp)
                assert resp is not None
                self.assertFalse(resp.success)
                self.assertEqual(self.mock_bridge.close.await_count, 1)
                mock_remove.assert_not_called()
                self.assertNotIn(
                    signal.getsignal(signal.SIGUSR1),
                    (signal.SIG_DFL, signal.SIG_IGN),
                )
                sigusr1_handled.clear()
                os.kill(os.getpid(), signal.SIGUSR1)
                await asyncio.wait_for(sigusr1_handled.wait(), timeout=1.0)

            with self.subTest(case="after_spawn_failure"):
                self.mock_async_cmd_create.side_effect = RuntimeError(
                    "spawn failed"
                )
                resp = await daemon._start_dap_server()
                self.assertIsNotNone(resp)
                assert resp is not None
                self.assertFalse(resp.success)
                self.assertIsNotNone(resp.message)
                assert resp.message is not None
                self.assertIn("spawn failed", resp.message)
                self.assertEqual(self.mock_bridge.close.await_count, 2)
                self.assertIsNone(daemon._debug_bridge)
                mock_remove.assert_not_called()
                self.assertNotIn(
                    signal.getsignal(signal.SIGUSR1),
                    (signal.SIG_DFL, signal.SIG_IGN),
                )
                sigusr1_handled.clear()
                os.kill(os.getpid(), signal.SIGUSR1)
                await asyncio.wait_for(sigusr1_handled.wait(), timeout=1.0)

        self.assertSequenceEqual(loop_exceptions, ())

    async def test_start_dap_server_times_out_and_reaps_dap_proc(self) -> None:
        terminated = asyncio.Event()
        events: list[str] = []
        mock_dap_proc = _make_mock_dap_proc(terminated)
        orig_terminate = mock_dap_proc.terminate.side_effect

        def record_terminate() -> None:
            events.append("terminate_zxdb")
            if orig_terminate is not None:
                orig_terminate()

        mock_dap_proc.terminate.side_effect = record_terminate

        async def record_bridge_close() -> None:
            events.append("close_bridge")

        self.mock_bridge.close.side_effect = record_bridge_close
        self.mock_bridge.relay_error = RuntimeError("socket stalled")
        self.mock_async_cmd_create.return_value = mock_dap_proc

        daemon = Daemon(port=15678)
        with mock.patch.object(daemon_mod, "_DAP_READY_TIMEOUT_SECS", 0.01):
            resp = await asyncio.wait_for(
                daemon._start_dap_server(), timeout=1.0
            )

        self.assertIsNotNone(resp)
        assert resp is not None
        self.assertFalse(resp.success)
        self.assertEqual(
            resp.message,
            "Timed out waiting 0.01s for zxdb debug adapter to become ready "
            "(Debug IPC bridge error: socket stalled)",
        )
        mock_dap_proc.terminate.assert_called_once_with()
        mock_dap_proc.kill.assert_not_called()
        mock_dap_proc.run_to_completion.assert_called_once_with()
        self.mock_bridge.close.assert_awaited_once_with()
        self.assertSequenceEqual(events, ("terminate_zxdb", "close_bridge"))
        self.assertIsNone(daemon.dap_proc)
        self.assertIsNone(daemon._dap_wait_task)
        self.assertIsNone(daemon._debug_bridge)
        self.assertEqual(len(daemon.background_tasks), 0)
        self.assertNotIn(
            signal.getsignal(signal.SIGUSR1), (signal.SIG_DFL, signal.SIG_IGN)
        )


class TestDaemonTestCase(unittest.TestCase):
    def test_restores_custom_sigusr1_handler_after_loop_teardown(self) -> None:
        orig_handler = signal.getsignal(signal.SIGUSR1)
        self.addCleanup(signal.signal, signal.SIGUSR1, orig_handler)

        def custom_handler(_signum: int, _frame: Any) -> None:
            pass

        signal.signal(signal.SIGUSR1, custom_handler)

        class _AsyncSignalTest(DaemonTestCase):
            async def test_leaves_sigusr1_registered_on_loop(self) -> None:
                asyncio.get_running_loop().add_signal_handler(
                    signal.SIGUSR1, daemon_mod._ignore_sigusr1
                )

        test_result = _AsyncSignalTest(
            "test_leaves_sigusr1_registered_on_loop"
        ).run()
        self.assertIsNotNone(test_result)
        assert test_result is not None
        self.assertTrue(test_result.wasSuccessful())
        self.assertIs(signal.getsignal(signal.SIGUSR1), custom_handler)


if __name__ == "__main__":
    unittest.main()
