# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import atexit
import contextlib
import dataclasses
import gc
import io
import os
import signal
import subprocess
import sys
import tempfile
import typing
import unittest
import warnings
import weakref
from collections.abc import Awaitable, Callable, Iterator, Sequence
from typing import Any
from unittest import mock

import agents.agents as agents_lib
import daemon_manager
import debugger
import environment
import event
import portpicker
import test_list_file
import tests_json_file
from parameterized import parameterized

_FOO = "fuchsia-pkg://fuchsia.com/foo_test#meta/foo_test.cm"
_BAR = "fuchsia-pkg://fuchsia.com/bar_test#meta/bar_test.cm"
_WEAK_FOO = ("--execute", f"attach --weak --recursive {_FOO}")
_WEAK_BAR = ("--execute", f"attach --weak --recursive {_BAR}")
_STRONG_FOO = ("--execute", f"attach --recursive {_FOO}")
_DAP_5678 = ("--enable-debug-adapter", "--debug-adapter-port", "5678")
_DAP_1234 = ("--enable-debug-adapter", "--debug-adapter-port", "1234")


@dataclasses.dataclass(frozen=True)
class _CliCase:
    name: str
    attach: Sequence[str]
    urls: Sequence[str] = (_FOO,)
    bof: bool = True
    dap: bool = False
    port: int | None = None
    bps: Sequence[str] = ()
    use_env: bool = False
    prefix: Sequence[str] = ("fx", "ffx", "debug", "connect")
    ctx: Sequence[str] = ("--embedded-mode-context", "test failure")
    tail: Sequence[str] = ()


@dataclasses.dataclass(frozen=True)
class _SpawnCtx:
    popen: Any
    proc: mock.MagicMock
    fifo: str
    cleanup: Callable[[], None]
    tcsetpgrp: Any


_CLI_CASES = tuple(
    (c.name, c)
    for c in (
        _CliCase("single", _WEAK_FOO),
        _CliCase("multi", (*_WEAK_FOO, *_WEAK_BAR), urls=(_FOO, _BAR)),
        _CliCase(
            "bp_only",
            _STRONG_FOO,
            bof=False,
            bps=("f.rs:1",),
            ctx=(),
            tail=("--execute", "break f.rs:1"),
        ),
        _CliCase(
            "bp_and_bof",
            _STRONG_FOO,
            bps=("f.rs:1",),
            tail=("--execute", "break f.rs:1"),
        ),
        _CliCase("dap_default", _WEAK_FOO, dap=True, tail=_DAP_5678),
        _CliCase("dap_port", _WEAK_FOO, dap=True, port=1234, tail=_DAP_1234),
        _CliCase(
            "exec_env",
            _WEAK_FOO,
            use_env=True,
            prefix=("fx", "--dir", "/out/d", "ffx", "debug", "connect"),
        ),
    )
)


def _make_test(url: str = _FOO) -> test_list_file.Test:
    return test_list_file.Test(
        tests_json_file.TestEntry(tests_json_file.TestSection(url, "", ""))
    )


async def _noop_ready() -> None:
    pass


def _setter(ev: asyncio.Event) -> Callable[[], Awaitable[None]]:
    async def _set() -> None:
        ev.set()

    return _set


async def _collect_msgs(rec: event.EventRecorder) -> Sequence[str]:
    rec.emit_end()
    return tuple(
        [
            e.payload.user_message.value
            async for e in rec.iter()
            if e.payload is not None and e.payload.user_message is not None
        ]
    )


def _count_open_fds() -> int | None:
    for fd_dir in ("/proc/self/fd", "/dev/fd"):
        if os.path.isdir(fd_dir):
            return len(os.listdir(fd_dir))
    return None


@contextlib.contextmanager
def _capture_created_tasks(
    *,
    on_done: Callable[[asyncio.Task[Any]], None] | None = None,
) -> Iterator[list[asyncio.Task[Any]]]:
    captured_tasks: list[asyncio.Task[Any]] = []
    real_create_task = asyncio.create_task

    def capture_task(coro: Any, *a: Any, **kw: Any) -> asyncio.Task[Any]:
        task = real_create_task(coro, *a, **kw)
        captured_tasks.append(task)
        if on_done is not None:
            task.add_done_callback(on_done)
        return task

    with mock.patch.object(debugger, "asyncio", wraps=asyncio) as m_asyncio:
        m_asyncio.create_task.side_effect = capture_task
        yield captured_tasks


class TestDebuggerTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        super().setUp()
        self._orig_stdout = sys.stdout
        self._orig_atexit = atexit._ncallbacks()
        self._unraisable: list[sys.UnraisableHookArgs] = []
        self._loop_exceptions: list[dict[str, Any]] = []
        self._orig_hook = sys.unraisablehook
        sys.unraisablehook = self._unraisable.append
        self._warn_cm = warnings.catch_warnings(record=True)
        self._warnings = self._warn_cm.__enter__()
        warnings.simplefilter("always", ResourceWarning)
        self.addCleanup(self._verify_no_leaks)
        scrub = frozenset(agents_lib.get_agent_env_vars()) | {
            "FUCHSIA_NODENAME"
        }
        clean = {k: v for k, v in os.environ.items() if k not in scrub}
        env_p = mock.patch.dict(os.environ, clean, clear=True)
        env_p.start()
        self.addCleanup(env_p.stop)

    async def asyncSetUp(self) -> None:
        await super().asyncSetUp()
        loop = asyncio.get_running_loop()
        loop.set_exception_handler(
            lambda _loop, ctx: self._loop_exceptions.append(ctx)
        )

    def _verify_no_leaks(self) -> None:
        gc.collect()
        self._warn_cm.__exit__(None, None, None)
        sys.unraisablehook = self._orig_hook
        self.assertIs(sys.stdout, self._orig_stdout)
        self.assertFalse(self._orig_stdout.closed)
        self.assertEqual(atexit._ncallbacks(), self._orig_atexit)
        res_w = tuple(
            w for w in self._warnings if issubclass(w.category, ResourceWarning)
        )
        self.assertSequenceEqual(res_w, ())
        self.assertSequenceEqual(self._unraisable, ())
        self.assertSequenceEqual(self._loop_exceptions, ())

    def _spawn_with_mocks(
        self,
        tests: Sequence[test_list_file.Test] = (),
        on_ready: Callable[[], Awaitable[Any]] = _noop_ready,
        *,
        recorder: event.EventRecorder | None = None,
        bof: bool = False,
        dap: bool = False,
        port: int | None = None,
        bps: Sequence[str] | None = None,
        exec_env: environment.ExecutionEnvironment | None = None,
        isatty: bool = False,
        tc_err: Exception | None = None,
    ) -> _SpawnCtx:
        proc = mock.create_autospec(subprocess.Popen, instance=True)
        proc.pid, proc.poll.return_value, proc.wait.return_value = 4321, 0, 0
        captured: list[Callable[[], None]] = []
        real_reg = atexit.register

        def reg(fn: Callable[[], None]) -> Callable[[], None]:
            captured.append(fn)
            self.addCleanup(fn)
            return real_reg(fn)

        p_sub = mock.patch.object(debugger, "subprocess", wraps=subprocess)
        p_os = mock.patch.object(debugger, "os", wraps=os)
        p_ax = mock.patch.object(debugger, "atexit", wraps=atexit)
        with p_sub as m_sub, p_os as m_os, p_ax as m_ax:
            m_sub.STDOUT, m_sub.Popen.return_value = subprocess.STDOUT, proc
            m_os.setpgrp, m_os.isatty.return_value = os.setpgrp, isatty
            m_os.tcsetpgrp.side_effect = tc_err
            m_ax.register.side_effect = reg
            debugger.spawn(
                tests or (_make_test(),),
                on_ready,
                recorder=recorder,
                break_on_failure=bof,
                enable_debug_adapter=dap,
                debug_adapter_port=port,
                breakpoints=bps,
                exec_env=exec_env,
            )
        argv = m_sub.Popen.call_args.kwargs["args"]
        fifo = argv[argv.index("--stream-file") + 1]
        return _SpawnCtx(m_sub.Popen, proc, fifo, captured[0], m_os.tcsetpgrp)

    @parameterized.expand(_CLI_CASES)
    @mock.patch.object(debugger, "portpicker", autospec=True)
    async def test_spawn_command_line(
        self, _n: str, c: _CliCase, m_portpicker: mock.MagicMock
    ) -> None:
        m_portpicker.pick_unused_port.return_value = 5678
        env = (
            environment.ExecutionEnvironment("/f", "/out/d", "", "")
            if c.use_env
            else None
        )
        s = self._spawn_with_mocks(
            tuple(_make_test(u) for u in c.urls),
            bof=c.bof,
            dap=c.dap,
            port=c.port,
            bps=c.bps,
            exec_env=env,
        )
        self.assertTrue(os.path.exists(s.fifo))
        self.assertNotEqual(os.path.dirname(s.fifo), tempfile.gettempdir())
        exp = (
            *c.prefix,
            "--new-agent",
            "--",
            *c.attach,
            "--console-mode",
            "embedded",
            *c.ctx,
            "--stream-file",
            s.fifo,
            "--signal-when-ready",
            str(os.getpid()),
            *c.tail,
        )
        s.popen.assert_called_once_with(
            args=exp, preexec_fn=os.setpgrp, stderr=subprocess.STDOUT
        )
        s.cleanup()
        self.assertFalse(os.path.exists(os.path.dirname(s.fifo)))

    @mock.patch.object(debugger, "tempfile", autospec=True)
    def test_spawn_requires_running_loop_and_valid_port(
        self, mock_tempfile: mock.MagicMock
    ) -> None:
        t = _make_test()
        with self.assertRaises(RuntimeError):
            debugger.spawn((t,), _noop_ready)
        bad_ports: Sequence[Any] = (
            True,
            False,
            0,
            -1,
            65536,
            1234.5,
            1234.0,
            "1234",
        )
        for bad in bad_ports:
            with self.assertRaises(ValueError):
                debugger.spawn(
                    (t,),
                    _noop_ready,
                    enable_debug_adapter=True,
                    debug_adapter_port=bad,
                )
        mock_tempfile.mkdtemp.assert_not_called()

    async def test_startup_failures_clean_up_fifo_process_and_sigusr1(
        self,
    ) -> None:
        self._spawn_with_mocks(dap=False, port=0).cleanup()
        self._spawn_with_mocks(dap=True, port=1).cleanup()
        self._spawn_with_mocks(dap=True, port=65535).cleanup()
        t, real_mkd = _make_test(), tempfile.mkdtemp
        dirs: list[str] = []
        proc = mock.create_autospec(subprocess.Popen, instance=True)
        proc.pid, proc.wait.return_value = 99, 0

        def track_mkd(*a: Any, **kw: Any) -> str:
            d = str(real_mkd(*a, **kw))
            dirs.append(d)
            return d

        with mock.patch.object(
            debugger, "tempfile", wraps=tempfile
        ) as mock_tempfile:
            mock_tempfile.mkdtemp.side_effect = track_mkd
            with (
                mock.patch.object(
                    debugger, "subprocess", wraps=subprocess
                ) as mock_subprocess,
                self.assertRaises(OSError),
            ):
                mock_subprocess.Popen.side_effect = OSError
                debugger.spawn((t,), _noop_ready, break_on_failure=True)
            with (
                mock.patch.object(
                    debugger, "portpicker", wraps=portpicker
                ) as mock_portpicker,
                self.assertRaises(portpicker.NoFreePortFoundError),
            ):
                mock_portpicker.pick_unused_port.side_effect = (
                    portpicker.NoFreePortFoundError
                )
                debugger.spawn((t,), _noop_ready, enable_debug_adapter=True)
            p3 = mock.patch.object(debugger, "subprocess", wraps=subprocess)
            p_os = mock.patch.object(debugger, "os", wraps=os)
            p_ax = mock.patch.object(debugger, "atexit", wraps=atexit)
            sigusr1_during_rollback: list[bool] = []

            def wait_check_sigusr1(timeout: float | None = None) -> int:
                del timeout
                # SIGUSR1 handler must remain active until _terminate_and_reap completes.
                sigusr1_during_rollback.append(
                    signal.getsignal(signal.SIGUSR1) != signal.SIG_DFL
                )
                return 0

            proc.wait.side_effect = wait_check_sigusr1
            with p3 as mock_subprocess, p_os as m_os, p_ax as m_ax, self.assertRaises(
                KeyboardInterrupt
            ):
                mock_subprocess.Popen.return_value = proc
                m_os.isatty.return_value = False
                m_os.getpgid.side_effect = ProcessLookupError
                m_ax.register.side_effect = KeyboardInterrupt()
                debugger.spawn((t,), _noop_ready, break_on_failure=True)
            self.assertSequenceEqual(sigusr1_during_rollback, (True,))
            proc.terminate.assert_called_once()
            proc.wait.assert_called_once_with(timeout=2.0)
            loop = asyncio.get_running_loop()
            self.assertFalse(loop.remove_signal_handler(signal.SIGUSR1))
        self.assertEqual(len(dirs), 3)
        self.assertTrue(all(not os.path.exists(d) for d in dirs))

    async def test_tty_handoff_handles_enotty_closed_and_non_file_stdin(
        self,
    ) -> None:
        s_tty = self._spawn_with_mocks(
            bof=True, isatty=True, tc_err=OSError(25, "ENOTTY")
        )
        s_tty.tcsetpgrp.assert_called_once()
        s_tty.cleanup()
        closed_in = open(os.devnull, "rb")
        closed_in.close()
        with mock.patch.object(debugger, "sys", wraps=sys) as mock_sys:
            mock_sys.stdin = closed_in
            self._spawn_with_mocks(bof=True).cleanup()
        with mock.patch.object(debugger, "sys", wraps=sys) as mock_sys:
            mock_sys.stdin = object()
            self._spawn_with_mocks(bof=True).cleanup()

    async def test_fifo_stdout_streaming_and_idempotent_cleanup(self) -> None:
        fds_before = _count_open_fds()
        ready_ev = asyncio.Event()
        s = self._spawn_with_mocks(on_ready=_setter(ready_ev), bof=True)
        rfd = os.open(s.fifo, os.O_RDONLY | os.O_NONBLOCK)
        try:
            os.kill(os.getpid(), signal.SIGUSR1)
            await asyncio.wait_for(ready_ev.wait(), timeout=2.0)
            self.assertTrue(os.get_blocking(sys.stdout.fileno()))
            sys.stdout.write("hi\ud800\n")
            self.assertEqual(os.read(rfd, 64), b"hi?\n")
            sys.stdout = devnull = open(os.devnull, "w", encoding="utf-8")
            s.cleanup()
            s.cleanup()
            self.assertTrue(devnull.closed)
            self.assertEqual(s.proc.wait.call_count, 1)
        finally:
            os.close(rfd)
        if fds_before is not None:
            self.assertEqual(_count_open_fds(), fds_before)

    async def test_fifo_enxio_fallback_and_fdopen_failure_closes_fd(
        self,
    ) -> None:
        fds_before = _count_open_fds()
        enxio_ev, rec = asyncio.Event(), event.EventRecorder()
        rec.emit_init()
        s2 = self._spawn_with_mocks(
            on_ready=_setter(enxio_ev), recorder=rec, bof=True
        )
        os.kill(os.getpid(), signal.SIGUSR1)
        await asyncio.wait_for(enxio_ev.wait(), timeout=1.0)
        self.assertIsNot(sys.stdout, self._orig_stdout)
        enxio_stream = sys.stdout
        enxio_stream.write("hi\ud800\n")
        # Simulate main.py's shutdown stdout close/redirect after ENXIO fallback.
        sys.stdout.close()
        devnull_after_enxio = open(os.devnull, "w", encoding="utf-8")
        sys.stdout = devnull_after_enxio
        msgs = await _collect_msgs(rec)
        self.assertTrue(
            any("Failed to open zxdb stream pipe" in m for m in msgs)
        )
        rfd2 = os.open(s2.fifo, os.O_RDONLY | os.O_NONBLOCK)
        closed_fds: list[int] = []
        real_close = os.close

        def track_close(fd: int) -> None:
            closed_fds.append(fd)
            real_close(fd)

        try:
            for fd_err in (OSError("boom"), KeyboardInterrupt()):
                p_os = mock.patch.object(debugger, "os", wraps=os)
                with p_os as m_os, self.assertRaises(type(fd_err)):
                    m_os.O_WRONLY = os.O_WRONLY
                    m_os.O_NONBLOCK = os.O_NONBLOCK
                    m_os.fdopen.side_effect = fd_err
                    m_os.close.side_effect = track_close
                    debugger._open_fifo_writer(s2.fifo)
            self.assertEqual(len(closed_fds), 2)
        finally:
            os.close(rfd2)
            s2.cleanup()
        self.assertIs(sys.stdout, self._orig_stdout)
        self.assertFalse(self._orig_stdout.closed)
        self.assertTrue(enxio_stream.closed)
        self.assertTrue(devnull_after_enxio.closed)
        if fds_before is not None:
            self.assertEqual(_count_open_fds(), fds_before)

    async def test_fifo_enxio_with_unopenable_devnull_still_notifies_ready(
        self,
    ) -> None:
        # If open(os.devnull) also fails after FIFO ENXIO, suppress OSError and still notify ready.
        no_devnull_ev = asyncio.Event()
        s_no_devnull = self._spawn_with_mocks(
            on_ready=_setter(no_devnull_ev), bof=True
        )
        with mock.patch.object(debugger, "os", wraps=os) as m_os:
            m_os.O_WRONLY = os.O_WRONLY
            m_os.O_NONBLOCK = os.O_NONBLOCK
            m_os.devnull = os.path.join(
                os.path.dirname(s_no_devnull.fifo), "missing", "devnull"
            )
            os.kill(os.getpid(), signal.SIGUSR1)
            await asyncio.wait_for(no_devnull_ev.wait(), timeout=1.0)
        self.assertIs(sys.stdout, self._orig_stdout)
        s_no_devnull.cleanup()

    async def test_cleanup_restores_stdout_when_set_to_none(self) -> None:
        none_out_ev = asyncio.Event()
        s_none_out = self._spawn_with_mocks(
            on_ready=_setter(none_out_ev), bof=True
        )
        os.kill(os.getpid(), signal.SIGUSR1)
        await asyncio.wait_for(none_out_ev.wait(), timeout=1.0)
        setattr(sys, "stdout", None)
        s_none_out.cleanup()
        self.assertIs(sys.stdout, self._orig_stdout)

    async def test_cleanup_suppresses_fifo_and_stdout_close_oserror(
        self,
    ) -> None:
        fds_before = _count_open_fds()
        err_close_ev = asyncio.Event()
        bad_fifo = mock.create_autospec(
            io.TextIOBase, instance=True, spec_set=True
        )
        bad_fifo.close.side_effect = OSError("fifo close boom")
        bad_out = mock.create_autospec(
            io.TextIOBase, instance=True, spec_set=True
        )
        bad_out.close.side_effect = OSError("stdout close boom")
        with mock.patch.object(
            debugger, "_open_fifo_writer", autospec=True, return_value=bad_fifo
        ):
            s_err_close = self._spawn_with_mocks(
                on_ready=_setter(err_close_ev), bof=True
            )
            os.kill(os.getpid(), signal.SIGUSR1)
            await asyncio.wait_for(err_close_ev.wait(), timeout=1.0)
            sys.stdout = bad_out
            s_err_close.cleanup()
        bad_fifo.close.assert_called_once()
        bad_out.close.assert_called_once()
        if fds_before is not None:
            self.assertEqual(_count_open_fds(), fds_before)

    async def test_daemon_startup_survives_gc_and_runs_before_ready(
        self,
    ) -> None:
        started_ev, ready_ev = asyncio.Event(), asyncio.Event()
        gate_ref: list[weakref.ReferenceType[asyncio.Future[None]]] = []
        mgr = mock.create_autospec(daemon_manager.DaemonManager, instance=True)
        mgr.stop_sync.side_effect = RuntimeError("stop err")

        async def fake_d(_r: Any, _p: int) -> daemon_manager.DaemonManager:
            fut: asyncio.Future[
                None
            ] = asyncio.get_running_loop().create_future()
            gate_ref.append(weakref.ref(fut))
            started_ev.set()
            await fut
            return typing.cast(daemon_manager.DaemonManager, mgr)

        p_d = mock.patch.object(
            debugger, "_start_zxdb_daemon", autospec=True, side_effect=fake_d
        )
        with p_d:
            s = self._spawn_with_mocks(
                on_ready=_setter(ready_ev), dap=True, port=1234
            )
            rfd = os.open(s.fifo, os.O_RDONLY | os.O_NONBLOCK)
            try:
                os.kill(os.getpid(), signal.SIGUSR1)
                await asyncio.wait_for(started_ev.wait(), timeout=1.0)
                gc.collect()
                gc.collect()
                self.assertFalse(ready_ev.is_set())
                gate_fut = gate_ref[0]()
                self.assertIsNotNone(gate_fut)
                assert gate_fut is not None
                gate_fut.set_result(None)
                await asyncio.wait_for(ready_ev.wait(), timeout=1.0)
                s.cleanup()
                mgr.stop_sync.assert_called_once_with(timeout=5.0)
                s.proc.wait.assert_called_once_with(5.0)
            finally:
                os.close(rfd)

    async def test_cleanup_removes_unfired_sigusr1_handler(self) -> None:
        self._spawn_with_mocks(bof=True).cleanup()
        loop = asyncio.get_running_loop()
        self.assertFalse(loop.remove_signal_handler(signal.SIGUSR1))

    async def test_cleanup_cancels_pending_init_task(self) -> None:
        cancel_in, cancelled_ev = asyncio.Event(), asyncio.Event()
        cancel_ready = mock.AsyncMock()
        cancel_rec = event.EventRecorder()
        cancel_rec.emit_init()

        async def cancellable(_r: Any, _p: int) -> daemon_manager.DaemonManager:
            cancel_in.set()
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                cancelled_ev.set()
                raise
            raise AssertionError("unreachable")

        with (
            mock.patch.object(
                debugger,
                "_start_zxdb_daemon",
                autospec=True,
                side_effect=cancellable,
            ),
            _capture_created_tasks() as cancel_tasks,
        ):
            s_cancel = self._spawn_with_mocks(
                on_ready=cancel_ready,
                recorder=cancel_rec,
                dap=True,
                port=2344,
            )
            os.kill(os.getpid(), signal.SIGUSR1)
            await asyncio.wait_for(cancel_in.wait(), timeout=1.0)
            s_cancel.cleanup()
            await asyncio.wait_for(cancelled_ev.wait(), timeout=1.0)
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(cancel_tasks[0], timeout=1.0)
            self.assertTrue(cancel_tasks[0].cancelled())
            cancel_ready.assert_not_called()
        cancel_msgs = await _collect_msgs(cancel_rec)
        self.assertFalse(
            any("Failed to start zxdb-daemon" in m for m in cancel_msgs)
        )

    async def test_cleanup_race_stops_late_daemon_and_skips_ready(self) -> None:
        late_ready = mock.AsyncMock()
        late_mgr = mock.create_autospec(
            daemon_manager.DaemonManager, instance=True
        )
        stopped_ev, race_in, race_out = (
            asyncio.Event(),
            asyncio.Event(),
            asyncio.Event(),
        )

        def stop_and_raise(**_kw: Any) -> None:
            stopped_ev.set()
            raise RuntimeError("late stop err")

        late_mgr.stop_sync.side_effect = stop_and_raise

        async def shielded(_r: Any, _p: int) -> daemon_manager.DaemonManager:
            race_in.set()
            with contextlib.suppress(asyncio.CancelledError):
                await race_out.wait()
            return typing.cast(daemon_manager.DaemonManager, late_mgr)

        with (
            mock.patch.object(
                debugger,
                "_start_zxdb_daemon",
                autospec=True,
                side_effect=shielded,
            ),
            _capture_created_tasks() as race_tasks,
        ):
            s_race = self._spawn_with_mocks(
                on_ready=late_ready, dap=True, port=2345
            )
            os.kill(os.getpid(), signal.SIGUSR1)
            await asyncio.wait_for(race_in.wait(), timeout=1.0)
            s_race.cleanup()
            race_out.set()
            await asyncio.wait_for(stopped_ev.wait(), timeout=1.0)
            await asyncio.wait_for(race_tasks[0], timeout=1.0)
            late_mgr.stop_sync.assert_called_once_with(timeout=5.0)
            late_ready.assert_not_called()

    async def test_cleanup_race_with_late_daemon_error_skips_ready(
        self,
    ) -> None:
        err_in, err_out = asyncio.Event(), asyncio.Event()
        err_ready = mock.AsyncMock()

        async def shielded_fail(
            _r: Any, _p: int
        ) -> daemon_manager.DaemonManager:
            err_in.set()
            with contextlib.suppress(asyncio.CancelledError):
                await err_out.wait()
            raise RuntimeError("late daemon boom")

        with (
            mock.patch.object(
                debugger,
                "_start_zxdb_daemon",
                autospec=True,
                side_effect=shielded_fail,
            ),
            _capture_created_tasks() as err_tasks,
        ):
            s_err = self._spawn_with_mocks(
                on_ready=err_ready, dap=True, port=2346
            )
            os.kill(os.getpid(), signal.SIGUSR1)
            await asyncio.wait_for(err_in.wait(), timeout=1.0)
            s_err.cleanup()
            err_out.set()
            await asyncio.wait_for(err_tasks[0], timeout=1.0)
            err_ready.assert_not_called()

    async def test_queued_sigusr1_after_cleanup_is_ignored(self) -> None:
        loop = asyncio.get_running_loop()
        queued_ready = mock.AsyncMock()
        captured_handlers: list[Callable[[], None]] = []
        real_add_sig = loop.add_signal_handler

        def spy_add_sig(
            sig: int, callback: Callable[..., Any], *cb_args: Any
        ) -> None:
            if sig == signal.SIGUSR1:
                captured_handlers.append(callback)
            real_add_sig(sig, callback, *cb_args)

        with (
            mock.patch.object(
                loop,
                "add_signal_handler",
                autospec=True,
                side_effect=spy_add_sig,
            ),
            _capture_created_tasks() as queued_tasks,
        ):
            s_queued = self._spawn_with_mocks(on_ready=queued_ready, bof=True)
            s_queued.cleanup()
            self.assertEqual(len(captured_handlers), 1)
            captured_handlers[0]()
            tick = asyncio.Event()
            loop.call_soon(tick.set)
            await asyncio.wait_for(tick.wait(), timeout=1.0)
            self.assertSequenceEqual(queued_tasks, ())
            queued_ready.assert_not_called()
            self.assertIs(sys.stdout, self._orig_stdout)

    async def test_on_debugger_ready_exception_handled_without_task_error(
        self,
    ) -> None:
        for use_rec in (True, False):
            done_ev = asyncio.Event()
            ready_rec = event.EventRecorder() if use_rec else None
            if ready_rec is not None:
                ready_rec.emit_init()

            async def failing_ready() -> None:
                raise RuntimeError("ready boom")

            with _capture_created_tasks(on_done=lambda _t: done_ev.set()):
                s_fail = self._spawn_with_mocks(
                    on_ready=failing_ready, recorder=ready_rec, bof=True
                )
                os.kill(os.getpid(), signal.SIGUSR1)
                await asyncio.wait_for(done_ev.wait(), timeout=1.0)
                s_fail.cleanup()
            if ready_rec is not None:
                fail_msgs = await _collect_msgs(ready_rec)
                self.assertTrue(
                    any(
                        "Failed to run on_debugger_ready callback" in m
                        for m in fail_msgs
                    )
                )

    async def test_cleanup_cancelling_init_task_in_on_debugger_ready(
        self,
    ) -> None:
        in_ready_ev, never_ev = asyncio.Event(), asyncio.Event()
        ready_cancel_rec = event.EventRecorder()
        ready_cancel_rec.emit_init()

        async def blocking_ready() -> None:
            in_ready_ev.set()
            await never_ev.wait()

        with _capture_created_tasks() as ready_cancel_tasks:
            s_ready_cancel = self._spawn_with_mocks(
                on_ready=blocking_ready,
                recorder=ready_cancel_rec,
                bof=True,
            )
            os.kill(os.getpid(), signal.SIGUSR1)
            await asyncio.wait_for(in_ready_ev.wait(), timeout=1.0)
            s_ready_cancel.cleanup()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(ready_cancel_tasks[0], timeout=1.0)
            self.assertTrue(ready_cancel_tasks[0].cancelled())
        ready_cancel_msgs = await _collect_msgs(ready_cancel_rec)
        self.assertFalse(
            any(
                "Failed to run on_debugger_ready callback" in m
                for m in ready_cancel_msgs
            )
        )

    @mock.patch.object(debugger, "daemon_manager", autospec=True)
    async def test_start_zxdb_daemon_and_timeout_reap(
        self, m_dm: mock.MagicMock
    ) -> None:
        m_dm_cls = m_dm.DaemonManager
        inst, rec = m_dm_cls.return_value, event.EventRecorder()
        rec.emit_init()
        inst.start.return_value = mock.create_autospec(
            subprocess.Popen, instance=True
        )
        self.assertIs(await debugger._start_zxdb_daemon(rec, 1234), inst)
        m_dm_cls.assert_called_with(
            port=1234,
            connect_to_existing=True,
            reuse_existing_daemon=False,
        )
        inst.start.return_value = None
        with self.assertRaisesRegex(RuntimeError, "was not started"):
            await debugger._start_zxdb_daemon(None, 1234)
        inst.start.side_effect = RuntimeError("conn failed")
        with self.assertRaisesRegex(RuntimeError, "Failed to start"):
            await debugger._start_zxdb_daemon(None, 1234)

        ready_ev = asyncio.Event()
        s = self._spawn_with_mocks(
            on_ready=_setter(ready_ev), recorder=rec, dap=True, port=1234
        )
        os.kill(os.getpid(), signal.SIGUSR1)
        await asyncio.wait_for(ready_ev.wait(), timeout=1.0)
        msgs = await _collect_msgs(rec)
        self.assertTrue(any("fx debug cli wait-for-event" in m for m in msgs))
        self.assertTrue(any("Failed to start zxdb-daemon" in m for m in msgs))

        # Isolated process group is signalled via os.killpg (SIGTERM -> SIGKILL).
        s.proc.poll.return_value = None
        s.proc.wait.side_effect = (
            subprocess.TimeoutExpired("zxdb", 5.0),
            subprocess.TimeoutExpired("zxdb", 2.0),
            0,
        )
        err = io.StringIO()
        with (
            mock.patch.object(debugger, "os", wraps=os) as m_os,
            contextlib.redirect_stderr(err),
        ):
            m_os.getpgid.return_value = s.proc.pid
            m_os.getpgrp.return_value = s.proc.pid + 1
            m_os.killpg.return_value = None
            s.cleanup()
            self.assertSequenceEqual(
                m_os.killpg.call_args_list,
                (
                    mock.call(s.proc.pid, signal.SIGTERM),
                    mock.call(s.proc.pid, signal.SIGKILL),
                ),
            )
        self.assertIn("zxdb did not exit normally", err.getvalue())
        s.proc.terminate.assert_not_called()
        s.proc.kill.assert_not_called()
        self.assertSequenceEqual(
            s.proc.wait.call_args_list,
            (mock.call(5.0), mock.call(timeout=2.0), mock.call()),
        )

        # Fallback to proc.terminate/proc.kill when PGID is not isolated,
        # and keep SIGUSR1 handled until after _terminate_and_reap finishes.
        s_fb = self._spawn_with_mocks(bof=True)
        s_fb.proc.poll.return_value = None
        sigusr1_states: list[bool] = []

        def fb_wait(timeout: float | None = None) -> int:
            sigusr1_states.append(
                signal.getsignal(signal.SIGUSR1) != signal.SIG_DFL
            )
            if len(sigusr1_states) == 1:
                raise subprocess.TimeoutExpired("zxdb", 5.0)
            if len(sigusr1_states) == 2:
                os.kill(os.getpid(), signal.SIGUSR1)
                raise subprocess.TimeoutExpired("zxdb", 2.0)
            return 0

        s_fb.proc.wait.side_effect = fb_wait
        err_fb = io.StringIO()
        with (
            mock.patch.object(debugger, "os", wraps=os) as m_os,
            contextlib.redirect_stderr(err_fb),
        ):
            m_os.getpgid.side_effect = ProcessLookupError
            s_fb.cleanup()
        self.assertSequenceEqual(sigusr1_states, (True, True, True))
        s_fb.proc.terminate.assert_called_once()
        s_fb.proc.kill.assert_called_once()
        loop = asyncio.get_running_loop()
        self.assertFalse(loop.remove_signal_handler(signal.SIGUSR1))


if __name__ == "__main__":
    unittest.main()
