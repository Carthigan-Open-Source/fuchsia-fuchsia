#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for tools/integration/fint/common.py."""

import io
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from collections.abc import Callable
from typing import Any, cast
from unittest import mock

from tools.integration.fint import common
from tools.integration.fint.proto import context_pb2, static_pb2


def _is_process_alive(
    pid: int, *, proc_root: pathlib.Path = pathlib.Path("/proc")
) -> bool:
    """Return True if pid exists and has not exited into zombie/dead state.

    Inside PID namespaces (such as nsjail in CI) or under subreapers, PID 1 may
    be blocked waiting on the test runner and leave orphaned grandchildren as
    unreaped zombies ('Z') until the test exits. `os.kill(pid, 0)` still
    succeeds for zombies, so inspect /proc/<pid>/stat when procfs is available.
    """
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    stat_path = proc_root / str(pid) / "stat"
    try:
        stat = stat_path.read_text(encoding="utf-8", errors="replace")
    except (FileNotFoundError, ProcessLookupError):
        return not (proc_root / "self").exists()
    # Format: "<pid> (<comm>) <state> ..."; <comm> may contain spaces or ')'.
    rparen = stat.rfind(")")
    if rparen != -1:
        state = stat[rparen + 1 :].lstrip()
        if state.startswith(("Z", "X", "x")):
            return False
    return True


def _wait_for_process_exit(pid: int, timeout: float = 5.0) -> bool:
    """Wait up to timeout seconds for pid to terminate (or become a zombie)."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _is_process_alive(pid):
            return True
        time.sleep(0.02)
    return not _is_process_alive(pid)


class HostPropertiesTest(unittest.TestCase):
    """Tests HostProperties detection, prebuilt paths, and Linux validation."""

    def test_host_properties_attributes_and_paths(self) -> None:
        host = common.HostProperties(os="linux", cpu="x64")
        self.assertEqual(host.os, "linux")
        self.assertEqual(host.cpu, "x64")
        self.assertTrue(host.is_linux)
        self.assertFalse(host.is_mac)
        self.assertEqual(host.platform_dir, "linux-x64")
        self.assertEqual(
            host.gn_relative_path,
            pathlib.Path("prebuilt", "third_party", "gn", "linux-x64", "gn"),
        )
        self.assertEqual(
            host.ninja_relative_path,
            pathlib.Path(
                "prebuilt", "third_party", "ninja", "linux-x64", "ninja"
            ),
        )

    def test_host_properties_detect_supported(self) -> None:
        with mock.patch.object(
            common.HostProperties,
            "detect",
            return_value=common.HostProperties(os="linux", cpu="x64"),
        ):
            host = common.HostProperties.detect_supported()
            self.assertEqual(host.platform_dir, "linux-x64")
            self.assertEqual(
                host.third_party_prebuilt(pathlib.Path("/src"), "gn"),
                pathlib.Path("/src") / host.gn_relative_path,
            )
        with (
            mock.patch.object(
                common.HostProperties,
                "detect",
                return_value=common.HostProperties(os="mac", cpu="arm64"),
            ),
            self.assertRaisesRegex(RuntimeError, "unsupported OS"),
        ):
            common.HostProperties.detect_supported()
        with (
            mock.patch.object(
                common.HostProperties,
                "detect",
                return_value=common.HostProperties(os="linux", cpu="s390x"),
            ),
            self.assertRaisesRegex(RuntimeError, "unsupported arch"),
        ):
            common.HostProperties.detect_supported()


class SpecLoadingTest(unittest.TestCase):
    """Tests Static/Context textproto loading, defaults, and enum helpers."""

    def test_load_static_and_context_specs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            static_path = pathlib.Path(td) / "static.textproto"
            static_path.write_text(
                "compilation_mode: COMPILATION_MODE_RELEASE\n"
                'board: "qemu"\n'
                'product: "workstation"\n'
                'ninja_targets: "default"\n'
                "target_arch: X64\n"
                "skip_if_unaffected: true\n"
            )
            static = common.load_static_spec(static_path)
            self.assertEqual(
                static,
                static_pb2.Static(
                    compilation_mode=static_pb2.Static.COMPILATION_MODE_RELEASE,
                    board="qemu",
                    product="workstation",
                    ninja_targets=["default"],
                    target_arch=static_pb2.Static.X64,
                    skip_if_unaffected=True,
                ),
            )

            ctx_path = pathlib.Path(td) / "context.textproto"
            ctx_path.write_text(
                'checkout_dir: "/a/b/c/fuchsia/"\n'
                'build_dir: "/a/b/c/fuchsia/out/release"\n'
                'artifact_dir: "/a/b/c/fuchsia/out/artifacts"\n'
                'changed_files { path: "src/a.cc" }\n'
            )
            context = common.load_context_spec(ctx_path)
            self.assertEqual(
                context,
                context_pb2.Context(
                    checkout_dir="/a/b/c/fuchsia/",
                    build_dir="/a/b/c/fuchsia/out/release",
                    artifact_dir="/a/b/c/fuchsia/out/artifacts",
                    changed_files=[
                        context_pb2.Context.ChangedFile(path="src/a.cc")
                    ],
                ),
            )

    def test_default_context_spec_from_fuchsia_dir(self) -> None:
        with mock.patch.dict(os.environ, {"FUCHSIA_DIR": "/fake/fuchsia"}):
            ctx = common.default_context_spec()
            self.assertEqual(ctx.checkout_dir, "/fake/fuchsia")
            self.assertEqual(ctx.build_dir, "/fake/fuchsia/out/default")
        with mock.patch.dict(os.environ, {}, clear=True):
            with self.assertRaisesRegex(
                ValueError, r"\$FUCHSIA_DIR must be set"
            ):
                common.default_context_spec()

    def test_enum_name_or_number(self) -> None:
        self.assertEqual(
            common.enum_name_or_number(
                static_pb2.Static.Arch, static_pb2.Static.X64
            ),
            "X64",
        )
        self.assertEqual(
            common.enum_name_or_number(static_pb2.Static.Arch, 999),
            "999",
        )


class SubprocessEnvAndStreamingTest(unittest.TestCase):
    """Tests for subprocess environment setup and common.run_streaming."""

    def test_build_subprocess_env(self) -> None:
        env = common.build_subprocess_env(
            context_pb2.Context(build_dir="/path/to/build"), base_env={}
        )
        self.assertEqual(
            env["PYTHONPYCACHEPREFIX"], "/path/to/build/__pycache__"
        )

        env = common.build_subprocess_env(
            context_pb2.Context(build_dir="/path/to/build"),
            base_env={"PYTHONPYCACHEPREFIX": "/custom"},
        )
        self.assertEqual(env["PYTHONPYCACHEPREFIX"], "/custom")

        env = common.build_subprocess_env(
            context_pb2.Context(build_dir=""), base_env={}
        )
        self.assertNotIn("PYTHONPYCACHEPREFIX", env)

        env = common.build_subprocess_env(None, base_env={})
        self.assertNotIn("PYTHONPYCACHEPREFIX", env)

    def test_run_streaming_captures_and_forwards_both_streams(self) -> None:
        fake_out = io.StringIO()
        fake_err = io.StringIO()
        with (
            mock.patch.object(sys, "stdout", fake_out),
            mock.patch.object(sys, "stderr", fake_err),
            self.assertRaises(subprocess.CalledProcessError) as ctx,
        ):
            common.run_streaming(
                [
                    sys.executable,
                    "-S",
                    "-c",
                    "import sys; sys.stdout.write('out1\\n'); sys.stderr.write('err1\\n'); sys.exit(3)",
                ]
            )
        self.assertEqual(ctx.exception.returncode, 3)
        self.assertEqual(ctx.exception.stdout, "out1\n")
        self.assertEqual(ctx.exception.stderr, "err1\n")
        self.assertEqual(fake_out.getvalue(), "out1\n")
        self.assertEqual(fake_err.getvalue(), "err1\n")

    def test_run_streaming_attaches_devnull_stdin(self) -> None:
        """Child processes reading stdin get immediate EOF rather than SIGTTIN."""
        fake_out = io.StringIO()
        fake_err = io.StringIO()
        with (
            mock.patch.object(sys, "stdout", fake_out),
            mock.patch.object(sys, "stderr", fake_err),
        ):
            stdout_str, stderr_str = common.run_streaming(
                [
                    sys.executable,
                    "-S",
                    "-c",
                    "import sys; data = sys.stdin.read(); print(repr(data))",
                ]
            )
        self.assertEqual(stdout_str, "''\n")
        self.assertEqual(stderr_str, "")

    def test_run_streaming_forwards_output_incrementally_before_eof(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            release_file = pathlib.Path(td) / "release"

            class _IncrementalWriter:
                def __init__(self) -> None:
                    self.parts: list[str] = []
                    self.released = False

                def write(self, data: str) -> int:
                    self.parts.append(data)
                    if not self.released and "chunk1\n" in "".join(self.parts):
                        self.released = True
                        release_file.write_text("go", encoding="utf-8")
                    return len(data)

                def flush(self) -> None:
                    pass

            script = (
                "import pathlib, sys, time\n"
                "sys.stdout.write('chunk1\\n'); sys.stdout.flush()\n"
                f"release = pathlib.Path({str(release_file)!r})\n"
                "deadline = time.monotonic() + 5.0\n"
                "while not release.exists():\n"
                "    if time.monotonic() > deadline:\n"
                "        sys.stderr.write('timed out waiting for chunk1\\n')\n"
                "        sys.exit(1)\n"
                "    time.sleep(0.01)\n"
                "sys.stdout.write('chunk2\\n'); sys.stdout.flush()\n"
            )
            writer = _IncrementalWriter()
            fake_err = io.StringIO()
            with (
                mock.patch.object(sys, "stdout", writer),
                mock.patch.object(sys, "stderr", fake_err),
            ):
                stdout_str, stderr_str = common.run_streaming(
                    [sys.executable, "-S", "-c", script]
                )
            self.assertTrue(writer.released)
            self.assertEqual(stdout_str, "chunk1\nchunk2\n")
            self.assertEqual(stderr_str, "")
            self.assertEqual("".join(writer.parts), "chunk1\nchunk2\n")

    def test_tee_stream_handles_short_writes_on_raw_buffer(self) -> None:
        """Loop with memoryview when an unbuffered RawIOBase performs short writes."""

        class _ShortWriteBuffer:
            def __init__(self, max_chunk: int) -> None:
                self._max_chunk = max_chunk
                self.written = bytearray()
                self.write_calls = 0

            def write(self, data: bytes | memoryview) -> int:
                self.write_calls += 1
                n = min(len(data), self._max_chunk)
                self.written.extend(data[:n])
                return n

            def flush(self) -> None:
                pass

        class _BufferedDest:
            def __init__(self, max_chunk: int) -> None:
                self.buffer = _ShortWriteBuffer(max_chunk)
                self.flushed = False

            def flush(self) -> None:
                self.flushed = True

        payload = b"0123456789abcdef" * 4
        pipe = io.BytesIO(payload)
        chunks: list[bytes] = []
        dest = _BufferedDest(max_chunk=3)
        common._tee_stream(cast(Any, pipe), chunks, cast(Any, dest))
        self.assertTrue(dest.flushed)
        self.assertEqual(bytes(dest.buffer.written), payload)
        self.assertEqual(b"".join(chunks), payload)
        self.assertGreater(dest.buffer.write_calls, 1)

    def test_run_streaming_flushes_buffered_text_wrapper_before_child_output(
        self,
    ) -> None:
        """Buffered text printed before run_streaming appears before child bytes."""
        raw_out = io.BytesIO()
        # Non-line-buffered TextIOWrapper simulates block-buffered piped stdout.
        wrapped_out = io.TextIOWrapper(
            raw_out, encoding="utf-8", line_buffering=False
        )
        fake_err = io.StringIO()
        with (
            mock.patch.object(sys, "stdout", wrapped_out),
            mock.patch.object(sys, "stderr", fake_err),
        ):
            print("before-child")
            # Still buffered in TextIOWrapper until run_streaming flushes it.
            self.assertEqual(raw_out.getvalue(), b"")
            common.run_streaming(
                [sys.executable, "-S", "-c", "print('from-child')"]
            )
            wrapped_out.flush()
        self.assertEqual(
            raw_out.getvalue().decode("utf-8"),
            "before-child\nfrom-child\n",
        )

    def test_streaming_runner_keeps_capturing_after_downstream_broken_pipe(
        self,
    ) -> None:
        class _BrokenTextDest:
            def __init__(self) -> None:
                self.write_calls = 0

            def write(self, _data: str) -> int:
                self.write_calls += 1
                raise BrokenPipeError("downstream closed")

            def flush(self) -> None:
                pass

        class _BrokenBinaryBuffer:
            def __init__(self) -> None:
                self.write_calls = 0

            def write(self, _data: bytes | memoryview) -> int:
                self.write_calls += 1
                raise BrokenPipeError("downstream closed")

            def flush(self) -> None:
                pass

        class _BrokenBufferedDest:
            def __init__(self) -> None:
                self.buffer = _BrokenBinaryBuffer()

            def flush(self) -> None:
                pass

            @property
            def write_calls(self) -> int:
                return self.buffer.write_calls

        expected_out = "".join(f"out-{i:04d}\n" for i in range(2500))
        expected_err = "".join(f"err-{i:04d}\n" for i in range(2500))
        script = (
            "import sys\n"
            "for i in range(2500):\n"
            "    sys.stdout.write(f'out-{i:04d}\\n')\n"
            "    sys.stderr.write(f'err-{i:04d}\\n')\n"
        )
        for name, factory in (
            ("text_dest", _BrokenTextDest),
            ("binary_buffer_dest", _BrokenBufferedDest),
        ):
            with self.subTest(name=name):
                out_dest = factory()
                err_dest = factory()
                thread_errors: list[BaseException | None] = []

                def _record_thread_error(
                    args: threading.ExceptHookArgs,
                    errors: list[BaseException | None] = thread_errors,
                ) -> None:
                    errors.append(args.exc_value)

                with (
                    mock.patch.object(sys, "stdout", out_dest),
                    mock.patch.object(sys, "stderr", err_dest),
                    mock.patch.object(
                        common.threading,
                        "excepthook",
                        side_effect=_record_thread_error,
                    ),
                ):
                    stdout_str, stderr_str = common.run_streaming(
                        [sys.executable, "-S", "-c", script]
                    )
                self.assertEqual(thread_errors, [])
                self.assertEqual(out_dest.write_calls, 1)
                self.assertEqual(err_dest.write_calls, 1)
                self.assertEqual(stdout_str, expected_out)
                self.assertEqual(stderr_str, expected_err)

    def test_tee_stream_handles_split_multibyte_utf8(self) -> None:
        raw = "héllo 🚀 世界".encode() + b"\xc3"

        class _SingleBytePipe:
            def __init__(self, payload: bytes) -> None:
                self._payload = payload
                self._offset = 0
                self.closed = False

            def read(self, _size: int) -> bytes:
                if self._offset >= len(self._payload):
                    return b""
                chunk = self._payload[self._offset : self._offset + 1]
                self._offset += 1
                return chunk

            def close(self) -> None:
                self.closed = True

        pipe = _SingleBytePipe(raw)
        chunks: list[bytes] = []
        dest = io.StringIO()
        common._tee_stream(cast(Any, pipe), chunks, dest)
        self.assertTrue(pipe.closed)
        self.assertEqual(b"".join(chunks), raw)
        self.assertEqual(dest.getvalue(), "héllo 🚀 世界\ufffd")

    def test_run_streaming_terminates_process_group_on_interrupt(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            child_pid_file = pathlib.Path(td) / "child.pid"
            script = (
                "import pathlib, subprocess, sys, time\n"
                "child = subprocess.Popen([sys.executable, '-S', '-c', 'import time; time.sleep(60)'])\n"
                f"pathlib.Path({str(child_pid_file)!r}).write_text(str(child.pid))\n"
                "sys.stdout.write('ready\\n'); sys.stdout.flush()\n"
                "time.sleep(60)\n"
            )
            real_popen = subprocess.Popen
            interrupted = False

            def wait_then_interrupt(
                orig_wait: Callable[..., int],
                timeout: float | None = None,
            ) -> int:
                nonlocal interrupted
                if timeout is None and not interrupted:
                    interrupted = True
                    deadline = time.monotonic() + 5.0
                    while (
                        not child_pid_file.is_file()
                        or not child_pid_file.read_text().strip()
                    ):
                        if time.monotonic() > deadline:
                            raise TimeoutError("child did not write pid file")
                        time.sleep(0.02)
                    raise KeyboardInterrupt()
                return orig_wait(timeout=timeout)

            def popen_wrapper(*args: Any, **kwargs: Any) -> Any:
                proc = real_popen(*args, **kwargs)
                orig_wait = proc.wait
                cast(Any, proc).wait = lambda timeout=None: wait_then_interrupt(
                    orig_wait, timeout
                )
                return proc

            fake_out = io.StringIO()
            fake_err = io.StringIO()
            thread_errors: list[BaseException | None] = []

            def record_thread_error(args: Any) -> None:
                thread_errors.append(args.exc_value)

            with (
                mock.patch.object(sys, "stdout", fake_out),
                mock.patch.object(sys, "stderr", fake_err),
                mock.patch.object(
                    common.subprocess, "Popen", side_effect=popen_wrapper
                ),
                mock.patch.object(
                    common.threading,
                    "excepthook",
                    side_effect=record_thread_error,
                ),
                self.assertRaises(KeyboardInterrupt),
            ):
                common.run_streaming([sys.executable, "-S", "-c", script])

            self.assertEqual(thread_errors, [])
            grandchild_pid = int(child_pid_file.read_text().strip())
            self.assertTrue(
                _wait_for_process_exit(grandchild_pid),
                f"grandchild process {grandchild_pid} was orphaned",
            )

    def test_run_streaming_cleans_up_if_interrupted_starting_threads(
        self,
    ) -> None:
        """If interrupted after starting thread 1, kill process group and join only started threads."""
        real_thread = threading.Thread
        starts = 0

        class _InterruptSecondThread(real_thread):
            def start(self) -> None:
                nonlocal starts
                starts += 1
                if starts == 2:
                    raise KeyboardInterrupt("interrupted before second thread")
                super().start()

        thread_errors: list[BaseException | None] = []

        def record_thread_error(args: Any) -> None:
            thread_errors.append(args.exc_value)

        t0 = time.monotonic()
        with (
            mock.patch.object(sys, "stdout", io.StringIO()),
            mock.patch.object(sys, "stderr", io.StringIO()),
            mock.patch.object(common, "_TERMINATE_GRACE_SECONDS", 0.15),
            mock.patch.object(
                common.threading, "Thread", _InterruptSecondThread
            ),
            mock.patch.object(
                common.threading, "excepthook", side_effect=record_thread_error
            ),
            self.assertRaises(KeyboardInterrupt),
        ):
            common.run_streaming(
                [sys.executable, "-S", "-c", "import time; time.sleep(60)"]
            )
        self.assertLess(time.monotonic() - t0, 5.0)
        self.assertEqual(thread_errors, [])

    def test_run_streaming_sigkills_sigterm_ignoring_grandchild(
        self,
    ) -> None:
        """Escalate to SIGKILL when proc exits on SIGTERM but a grandchild stays alive."""
        with tempfile.TemporaryDirectory() as td:
            ready_file = pathlib.Path(td) / "grandchild.pid"
            # Grandchild ignores SIGTERM and inherits stdout/stderr pipes so
            # reader threads would block indefinitely unless it is SIGKILLed.
            grandchild_script = (
                "import os, pathlib, signal, time; "
                "signal.signal(signal.SIGTERM, signal.SIG_IGN); "
                f"pathlib.Path({str(ready_file)!r}).write_text(str(os.getpid())); "
                "time.sleep(60)"
            )
            child_script = (
                "import subprocess, sys, time; "
                f"subprocess.Popen([sys.executable, '-S', '-c', {grandchild_script!r}]); "
                "time.sleep(60)"
            )
            real_popen = subprocess.Popen
            interrupted = False

            def wait_then_interrupt(
                orig_wait: Callable[..., int],
                timeout: float | None = None,
            ) -> int:
                nonlocal interrupted
                if timeout is None and not interrupted:
                    interrupted = True
                    deadline = time.monotonic() + 5.0
                    while (
                        not ready_file.is_file()
                        or not ready_file.read_text().strip()
                    ):
                        if time.monotonic() > deadline:
                            raise TimeoutError("grandchild did not start")
                        time.sleep(0.02)
                    raise KeyboardInterrupt()
                return orig_wait(timeout=timeout)

            def popen_wrapper(*args: Any, **kwargs: Any) -> Any:
                proc = real_popen(*args, **kwargs)
                orig_wait = proc.wait
                cast(Any, proc).wait = lambda timeout=None: wait_then_interrupt(
                    orig_wait, timeout
                )
                return proc

            thread_errors: list[BaseException | None] = []

            def record_thread_error(args: Any) -> None:
                thread_errors.append(args.exc_value)

            t0 = time.monotonic()
            with (
                mock.patch.object(sys, "stdout", io.StringIO()),
                mock.patch.object(sys, "stderr", io.StringIO()),
                mock.patch.object(common, "_TERMINATE_GRACE_SECONDS", 0.15),
                mock.patch.object(
                    common.subprocess, "Popen", side_effect=popen_wrapper
                ),
                mock.patch.object(
                    common.threading,
                    "excepthook",
                    side_effect=record_thread_error,
                ),
                self.assertRaises(KeyboardInterrupt),
            ):
                common.run_streaming([sys.executable, "-S", "-c", child_script])
            elapsed = time.monotonic() - t0
            self.assertLess(
                elapsed, 5.0, "runner hung on SIGTERM-ignoring grandchild"
            )
            self.assertEqual(thread_errors, [])

            grandchild_pid = int(ready_file.read_text().strip())
            self.assertTrue(
                _wait_for_process_exit(grandchild_pid),
                f"SIGTERM-ignoring grandchild {grandchild_pid} was not SIGKILLed",
            )

    def test_run_streaming_sigkills_sigterm_ignoring_grandchild_with_closed_stdio(
        self,
    ) -> None:
        """Escalate to SIGKILL via killpg(pgid, 0) even when grandchild closed stdio."""
        with tempfile.TemporaryDirectory() as td:
            ready_file = pathlib.Path(td) / "grandchild.pid"
            grandchild_script = (
                "import os, pathlib, signal, time; "
                "signal.signal(signal.SIGTERM, signal.SIG_IGN); "
                f"pathlib.Path({str(ready_file)!r}).write_text(str(os.getpid())); "
                "time.sleep(60)"
            )
            # Redirect grandchild stdout/stderr to DEVNULL so reader threads see
            # EOF as soon as the direct child exits on SIGTERM.
            child_script = (
                "import subprocess, sys, time; "
                f"subprocess.Popen([sys.executable, '-S', '-c', {grandchild_script!r}], "
                "stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); "
                "time.sleep(60)"
            )
            real_popen = subprocess.Popen
            interrupted = False

            def wait_then_interrupt(
                orig_wait: Callable[..., int],
                timeout: float | None = None,
            ) -> int:
                nonlocal interrupted
                if timeout is None and not interrupted:
                    interrupted = True
                    deadline = time.monotonic() + 5.0
                    while (
                        not ready_file.is_file()
                        or not ready_file.read_text().strip()
                    ):
                        if time.monotonic() > deadline:
                            raise TimeoutError("grandchild did not start")
                        time.sleep(0.02)
                    raise KeyboardInterrupt()
                return orig_wait(timeout=timeout)

            def popen_wrapper(*args: Any, **kwargs: Any) -> Any:
                proc = real_popen(*args, **kwargs)
                orig_wait = proc.wait
                cast(Any, proc).wait = lambda timeout=None: wait_then_interrupt(
                    orig_wait, timeout
                )
                return proc

            with (
                mock.patch.object(sys, "stdout", io.StringIO()),
                mock.patch.object(sys, "stderr", io.StringIO()),
                mock.patch.object(common, "_TERMINATE_GRACE_SECONDS", 0.15),
                mock.patch.object(
                    common.subprocess, "Popen", side_effect=popen_wrapper
                ),
                self.assertRaises(KeyboardInterrupt),
            ):
                common.run_streaming([sys.executable, "-S", "-c", child_script])

            grandchild_pid = int(ready_file.read_text().strip())
            self.assertTrue(
                _wait_for_process_exit(grandchild_pid),
                f"closed-stdio SIGTERM-ignoring grandchild {grandchild_pid} was not SIGKILLed",
            )

    def test_is_process_alive_treats_zombie_as_exited(self) -> None:
        self.assertTrue(_is_process_alive(os.getpid()))

        # Synthetic /proc/<pid>/stat entries covering spaces and ')' in <comm>.
        with (
            tempfile.TemporaryDirectory() as td,
            mock.patch.object(os, "kill", autospec=True) as mock_kill,
        ):
            proc_root = pathlib.Path(td)
            (proc_root / "self").mkdir()
            stat_path = proc_root / "42" / "stat"
            stat_path.parent.mkdir()

            stat_path.write_text("42 (my (weird) proc) Z 1 42 42 0\n")
            self.assertFalse(_is_process_alive(42, proc_root=proc_root))

            stat_path.write_text("42 (my (weird) proc) X 1 42 42 0\n")
            self.assertFalse(_is_process_alive(42, proc_root=proc_root))

            stat_path.write_text("42 (my (weird) proc) S 1 42 42 0\n")
            self.assertTrue(_is_process_alive(42, proc_root=proc_root))

            stat_path.unlink()
            self.assertFalse(_is_process_alive(42, proc_root=proc_root))

            mock_kill.side_effect = ProcessLookupError()
            self.assertFalse(_is_process_alive(42, proc_root=proc_root))

        # Real unreaped child process (kernel 'Z' zombie).
        proc = subprocess.Popen([sys.executable, "-S", "-c", "pass"])
        try:
            self.assertTrue(
                _wait_for_process_exit(proc.pid),
                f"unreaped zombie child {proc.pid} reported as alive",
            )
            # Confirm the child was still an unreaped zombie (kill(pid, 0) OK).
            os.kill(proc.pid, 0)
        finally:
            proc.wait()


if __name__ == "__main__":
    unittest.main()
