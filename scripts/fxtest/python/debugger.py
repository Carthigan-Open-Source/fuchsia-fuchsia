# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import atexit
import contextlib
import os
import shutil
import signal
import subprocess
import sys
import tempfile
from collections.abc import Awaitable, Sequence
from typing import Any, Callable, TextIO

import daemon_manager
import environment
import event
import portpicker
import test_list_file

_SHUTDOWN_TIMEOUT_SECONDS = 5.0
_TERMINATE_REAP_TIMEOUT_SECONDS = 2.0


async def _start_zxdb_daemon(
    recorder: event.EventRecorder | None, port: int
) -> daemon_manager.DaemonManager:
    try:
        manager = daemon_manager.DaemonManager(
            port=port,
            connect_to_existing=True,
            reuse_existing_daemon=False,
        )
        proc = await manager.start()
        if proc is None:
            raise RuntimeError(
                "Daemon process was not started (already running or failed)"
            )
    except Exception as e:
        raise RuntimeError(f"Failed to start zxdb-daemon: {e}") from e

    # Print a hint when using DAP mode for how to connect with zxdb-cli.
    if recorder is not None:
        recorder.emit_info_message(
            "A new fx debug cli session has been started automatically, "
            "get started with `fx debug cli wait-for-event`."
        )

    return manager


def _open_fifo_writer(fifo_path: str) -> TextIO:
    fd = os.open(fifo_path, os.O_WRONLY | os.O_NONBLOCK)
    try:
        os.set_blocking(fd, True)
        return os.fdopen(
            fd, "w", buffering=1, encoding="utf-8", errors="replace"
        )
    except BaseException:
        os.close(fd)
        raise


def _isolated_pgid(proc: subprocess.Popen[bytes]) -> int | None:
    if proc.pid <= 0:
        return None
    try:
        candidate_pgid = os.getpgid(proc.pid)
    except OSError:
        return None
    if candidate_pgid == proc.pid and candidate_pgid != os.getpgrp():
        return candidate_pgid
    return None


def _terminate_and_reap(proc: subprocess.Popen[bytes]) -> None:
    pgid = _isolated_pgid(proc)
    if pgid is not None:
        with contextlib.suppress(ProcessLookupError):
            os.killpg(pgid, signal.SIGTERM)
    else:
        proc.terminate()

    try:
        proc.wait(timeout=_TERMINATE_REAP_TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired:
        if pgid is not None:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(pgid, signal.SIGKILL)
        else:
            proc.kill()
        proc.wait()


def spawn(
    tests: Sequence[test_list_file.Test],
    on_debugger_ready: Callable[[], Awaitable[Any]],
    recorder: event.EventRecorder | None = None,
    break_on_failure: bool = False,
    enable_debug_adapter: bool = False,
    debug_adapter_port: int | None = None,
    breakpoints: Sequence[str] | None = None,
    exec_env: environment.ExecutionEnvironment | None = None,
) -> subprocess.Popen[bytes]:
    """Spawn zxdb in a subprocess.

    Spawn zxdb and attach to |tests|, while waiting for a test failure reported by either
    exception or software breakpoint. Standard output for this program is redirected to a fifo,
    which zxdb will stream to the console. The debugger is spawned in a synchronous process since
    zxdb will be handling all of the stdio streams itself and will take control of forwarding IO
    from python back to the console. The caller has no responsibility to deal with any input or
    output from the spawned process.

    Args:
        tests: Sequence of tests selected to be executed.
        on_debugger_ready: An async closure to be issued when the debugger is
            ready for processes to be spawned.
        recorder: Recorder for events. Defaults to None.
        break_on_failure: Whether or not we are in break-on-failure mode.
        enable_debug_adapter: Enables zxdb's DebugAdapter server.
        debug_adapter_port: Port for the DebugAdapter server (`1..65535`). If
            None, a random unused port is assigned.
        breakpoints: Breakpoint locations to install. Note: this may slow down
            test execution significantly.
        exec_env: Optional execution environment used to construct the `ffx`
            command line via `fx_cmd_line`.

    Returns:
        Process handle for the zxdb process group.
    """
    if (
        enable_debug_adapter
        and debug_adapter_port is not None
        and (
            isinstance(debug_adapter_port, bool)
            or not isinstance(debug_adapter_port, int)
            or not (1 <= debug_adapter_port <= 65535)
        )
    ):
        raise ValueError(
            "debug_adapter_port must be an integer between 1 and 65535, "
            f"got {debug_adapter_port!r}"
        )

    loop = asyncio.get_running_loop()
    original_stdout = sys.stdout
    resolved_breakpoints = tuple(breakpoints) if breakpoints else ()

    fifo_dir = tempfile.mkdtemp(prefix="zxdb-")
    fifo = os.path.join(fifo_dir, "zxdbpipe")

    debugger_process: subprocess.Popen[bytes] | None = None
    active_daemon: daemon_manager.DaemonManager | None = None
    fifo_stream: TextIO | None = None
    init_task: asyncio.Task[None] | None = None
    cleaned_up = False
    sigusr1_registered = False

    try:
        os.mkfifo(fifo)

        # If there are no explicit breakpoints, then we can weakly attach to all tests. Explicit
        # breakpoints require us to load symbols proactively.
        attach_prefix = (
            "attach --recursive"
            if resolved_breakpoints
            else "attach --weak --recursive"
        )
        attach_args = tuple(
            arg
            for test in tests
            for arg in ("--execute", f"{attach_prefix} {test.name()}")
        )

        # If only --breakpoint was specified on the command line (we won't get here if neither
        # debug option was specified), we want to output a more general message than "test
        # failure". Zxdb will default to filling in the type of exception in this slot if it's
        # unspecified, so we don't need to specify any additional text. If both options are
        # specified, it is impossible to know which one will happen first, so use the more specific
        # text.
        embedded_mode_context_args = (
            ("--embedded-mode-context", "test failure")
            if break_on_failure
            else ()
        )

        # |enable_debug_adapter| means we're always going to spawn a zxdb-daemon process now.
        # zxdb-daemon will connect to the zxdb that we create below.
        port: int | None
        debug_adapter_args: Sequence[str]
        if enable_debug_adapter:
            port = (
                debug_adapter_port
                if debug_adapter_port is not None
                else portpicker.pick_unused_port()
            )
            debug_adapter_args = (
                "--enable-debug-adapter",
                "--debug-adapter-port",
                str(port),
            )
        else:
            port = None
            debug_adapter_args = ()

        breakpoint_args = tuple(
            arg
            for bp in resolved_breakpoints
            for arg in ("--execute", f"break {bp}")
        )
        ffx_debug_cmd = (
            tuple(exec_env.fx_cmd_line("ffx", "debug", "connect"))
            if exec_env is not None
            else ("fx", "ffx", "debug", "connect")
        )

        zxdb_args = (
            *ffx_debug_cmd,
            "--new-agent",
            "--",
            *attach_args,
            "--console-mode",
            "embedded",
            *embedded_mode_context_args,
            "--stream-file",
            fifo,
            "--signal-when-ready",
            str(os.getpid()),
            *debug_adapter_args,
            *breakpoint_args,
        )

        # Use os.setpgrp instead of start_new_session=True, because we're going to explicitly handoff
        # control of the foreground terminal to zxdb (and take it back during _cleanup below). Using
        # start_new_session=True would create the process in a separate session, which will raise EPERM
        # if we try to give it our TTY.
        spawned_process = subprocess.Popen(
            args=zxdb_args, preexec_fn=os.setpgrp, stderr=subprocess.STDOUT
        )
        debugger_process = spawned_process

        # Give control of the tty to zxdb. This lets zxdb know that it has control of the TTY that we
        # started with.
        #
        # Note that we do NOT need to set this back to our pgrp since our output will be routed through
        # zxdb until the very end. If we try to call tcsetpgrp again during shutdown, we'll race with
        # the shell and could leave a job suspended while waiting on an unnecessary SIGTTOU. This has no
        # effect when running in debug_adapter mode since zxdb will not make use of terminal features in
        # this mode.
        try:
            if hasattr(sys.stdin, "fileno") and os.isatty(sys.stdin.fileno()):
                os.tcsetpgrp(sys.stdin.fileno(), spawned_process.pid)
        except (OSError, ValueError):
            pass

        async def init_debugger() -> None:
            nonlocal active_daemon, fifo_stream
            stream: TextIO | None = None
            try:
                stream = _open_fifo_writer(fifo)
            except OSError as e:
                if recorder is not None:
                    recorder.emit_warning_message(
                        f"Failed to open zxdb stream pipe: {e}"
                    )
                with contextlib.suppress(OSError):
                    stream = open(
                        os.devnull, "w", encoding="utf-8", errors="replace"
                    )
            if stream is not None:
                fifo_stream = stream
                sys.stdout = stream

            if enable_debug_adapter and port is not None:
                try:
                    started_daemon = await _start_zxdb_daemon(recorder, port)
                except Exception as e:
                    if recorder is not None:
                        recorder.emit_warning_message(
                            f"Failed to start zxdb-daemon: {e}"
                        )
                else:
                    if cleaned_up:
                        with contextlib.suppress(Exception):
                            started_daemon.stop_sync(
                                timeout=_SHUTDOWN_TIMEOUT_SECONDS
                            )
                        return
                    active_daemon = started_daemon

            if not cleaned_up:
                try:
                    await on_debugger_ready()
                except Exception as e:
                    if recorder is not None:
                        recorder.emit_warning_message(
                            f"Failed to run on_debugger_ready callback: {e}"
                        )

        def on_sigusr1() -> None:
            nonlocal init_task, sigusr1_registered
            # Remove the signal handler immediately so it doesn't fire again.
            sigusr1_registered = False
            loop.remove_signal_handler(signal.SIGUSR1)
            if not cleaned_up:
                init_task = asyncio.create_task(init_debugger())

        # zxdb will send us a SIGUSR1 when it has successfully connected to DebugAgent and is ready to
        # stream output.
        loop.add_signal_handler(signal.SIGUSR1, on_sigusr1)
        sigusr1_registered = True

        def _cleanup() -> None:
            nonlocal cleaned_up, sigusr1_registered
            if cleaned_up:
                return
            cleaned_up = True
            atexit.unregister(_cleanup)

            if init_task is not None and not init_task.done():
                init_task.cancel()

            if fifo_stream is not None:
                with contextlib.suppress(OSError):
                    fifo_stream.close()

            current_stdout = sys.stdout
            if (
                current_stdout is not None
                and current_stdout is not original_stdout
                and current_stdout is not fifo_stream
            ):
                with contextlib.suppress(OSError):
                    current_stdout.close()
            sys.stdout = original_stdout

            try:
                try:
                    shutil.rmtree(fifo_dir, ignore_errors=True)
                    if active_daemon is not None:
                        with contextlib.suppress(Exception):
                            active_daemon.stop_sync(
                                timeout=_SHUTDOWN_TIMEOUT_SECONDS
                            )
                finally:
                    try:
                        # Give zxdb a chance to gracefully shutdown, in the normal case this should return
                        # immediately, but when handling ctrl+c in embedded mode we wait some time to run
                        # cleanup routines.
                        spawned_process.wait(_SHUTDOWN_TIMEOUT_SECONDS)
                    except subprocess.TimeoutExpired as e:
                        sys.stderr.write(f"{e}\n")
                        sys.stderr.flush()
                    finally:
                        # zxdb should have gracefully exited by now, if it hasn't forcefully terminate and
                        # inform the user that they may need to reset their terminal.
                        if spawned_process.poll() is None:
                            sys.stderr.write(
                                "⚠️  Warning: zxdb did not exit normally. `reset` will fix your terminal ⚠️\n"
                            )
                            sys.stderr.flush()
                            _terminate_and_reap(spawned_process)
            finally:
                if sigusr1_registered:
                    sigusr1_registered = False
                    with contextlib.suppress(RuntimeError):
                        loop.remove_signal_handler(signal.SIGUSR1)

        atexit.register(_cleanup)
        return spawned_process
    except BaseException:
        try:
            if debugger_process is not None:
                _terminate_and_reap(debugger_process)
        finally:
            if sigusr1_registered:
                sigusr1_registered = False
                with contextlib.suppress(RuntimeError):
                    loop.remove_signal_handler(signal.SIGUSR1)
            shutil.rmtree(fifo_dir, ignore_errors=True)
        raise
