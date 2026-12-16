#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for forkserver_wrap.py."""

import json
import os
import pathlib
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from typing import Any
from unittest import mock

from build.scripts.python_forkserver import client, forkserver_wrap, worker

_SRC_DIR = pathlib.Path(__file__).resolve().parent

# A build action that, like many build wrappers, runs its tool through
# signal_utils and records how it was interrupted.
_SIGNAL_ACTION = """\
import json
import os
import sys
from pathlib import Path

from build.scripts import signal_utils

_TOOL = '''
import os, signal, sys, time
from pathlib import Path
d = Path(sys.argv[1])
def on_signal(signum, frame):
    (d / "tool_signal").write_text(signal.Signals(signum).name)
    sys.exit(128 + signum)
for s in (signal.SIGINT, signal.SIGTERM):
    signal.signal(s, on_signal)
# Rename into place so tool_ready is never seen empty.
(d / "tool_ready.tmp").write_text(str(os.getpid()))
os.replace(d / "tool_ready.tmp", d / "tool_ready")
while True:
    time.sleep(0.05)
'''

out = Path(sys.argv[1])
with open(f"/proc/{os.getppid()}/cmdline", "rb") as f:
    parent = [a.decode(errors="replace") for a in f.read().split(b"\\0") if a]
(out / "action.json").write_text(
    json.dumps({"pid": os.getpid(), "pgid": os.getpgid(0), "parent": parent})
)
try:
    rc = signal_utils.run_command([sys.executable, "-S", "-c", _TOOL, str(out)])
except signal_utils.BuildInterruptedError as e:
    (out / "action_interrupted").write_text(str(e.signum))
    rc = e.return_code
sys.exit(rc)
"""


def _fake_checkout(root: pathlib.Path) -> pathlib.Path:
    """Copies the server into a fake checkout at `root`; returns server.py.

    Warm-up then only imports the standard library and files the test wrote,
    whatever the real checkout looks like.
    """
    fs_dir = root / "build" / "scripts" / "python_forkserver"
    fs_dir.mkdir(parents=True)
    for name in (
        "server.py",
        "forker.py",
        "stats.py",
        "client.py",
        "worker.py",
    ):
        shutil.copy2(_SRC_DIR / name, fs_dir / name)
    # The RBE wrappers that warm-up preloads.
    rbe_dir = root / "build" / "rbe"
    rbe_dir.mkdir(parents=True)
    for name in worker._WRAPPER_MODULES:
        (rbe_dir / f"{name}.py").write_text(
            "def main(argv, env):\n    return 0\n"
        )
    return fs_dir / "server.py"


class MainTest(unittest.TestCase):
    def _run_main(self) -> tuple[int, mock.Mock, mock.Mock, mock.Mock]:
        """Runs main() with the server and the wrapped command mocked out."""
        with tempfile.TemporaryDirectory() as td:
            server = mock.Mock()
            with (
                mock.patch.object(
                    forkserver_wrap,
                    "start_server",
                    return_value=forkserver_wrap.ServerInfo(
                        server, "fake-socket"
                    ),
                ) as start,
                mock.patch.object(forkserver_wrap, "stop_server") as stop,
                mock.patch.object(
                    forkserver_wrap.signal_utils, "run_command", return_value=7
                ) as run_command,
            ):
                ret = forkserver_wrap.main(
                    [
                        "--build-dir",
                        f"{td}/out",
                        "--logdir",
                        f"{td}/logs",
                        "--",
                        "ninja",
                        "-C",
                        "out",
                    ],
                    {"HOME": td},
                )
                self.assertTrue(pathlib.Path(td, "logs").is_dir())
        return ret, run_command, start, stop

    def test_server_runs_alongside_the_command(self) -> None:
        ret, run_command, start, stop = self._run_main()
        self.assertEqual(ret, 7)
        start.assert_called_once()
        self.assertEqual(start.call_args.args[0].name, "out")
        self.assertEqual(run_command.call_args.args[0], ["ninja", "-C", "out"])
        env = run_command.call_args.kwargs["env"]
        self.assertEqual(env[forkserver_wrap.ENV_SOCKET], "fake-socket")
        stop.assert_called_once_with(start.return_value.process)

    def test_stops_the_server_if_the_build_is_interrupted(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            server = mock.Mock()
            with (
                mock.patch.object(
                    forkserver_wrap,
                    "start_server",
                    return_value=forkserver_wrap.ServerInfo(
                        server, "fake-socket"
                    ),
                ),
                mock.patch.object(forkserver_wrap, "stop_server") as stop,
                mock.patch.object(
                    forkserver_wrap.signal_utils,
                    "run_command",
                    side_effect=forkserver_wrap.signal_utils.BuildInterruptedError(
                        130, signal.SIGINT
                    ),
                ),
            ):
                ret = forkserver_wrap.main(
                    ["--build-dir", td, "--logdir", td, "--", "ninja"],
                    {"HOME": td},
                )
        self.assertEqual(ret, 130)
        stop.assert_called_once_with(server)

    def test_fails_if_the_server_does_not_start(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            with (
                mock.patch.object(
                    forkserver_wrap,
                    "start_server",
                    side_effect=forkserver_wrap.ServerError("boom"),
                ),
                mock.patch.object(
                    forkserver_wrap.signal_utils, "run_command"
                ) as run_command,
                mock.patch("sys.stderr"),
            ):
                ret = forkserver_wrap.main(
                    ["--build-dir", td, "--logdir", td, "--", "ninja"],
                    {"HOME": td},
                )
        self.assertEqual(ret, 1)
        run_command.assert_not_called()

    def test_rearms_the_slow_path_warning(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            marker = pathlib.Path(td, client.SLOW_PATH_MARKER)
            marker.touch()

            def fake_run_command(*_args: object, **_kwargs: object) -> int:
                return int(marker.exists())

            with (
                mock.patch.object(
                    forkserver_wrap,
                    "start_server",
                    return_value=forkserver_wrap.ServerInfo(
                        mock.Mock(), "fake-socket"
                    ),
                ),
                mock.patch.object(forkserver_wrap, "stop_server"),
                mock.patch.object(
                    forkserver_wrap.signal_utils,
                    "run_command",
                    side_effect=fake_run_command,
                ),
            ):
                ret = forkserver_wrap.main(
                    [
                        "--build-dir",
                        td,
                        "--logdir",
                        f"{td}/logs",
                        "--",
                        "ninja",
                    ],
                    {"HOME": td},
                )
        # The marker was gone by the time the build ran.
        self.assertEqual(ret, 0)

    def test_requires_a_command(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            with mock.patch.object(forkserver_wrap, "start_server") as start:
                with mock.patch("sys.stderr"):
                    ret = forkserver_wrap.main(
                        ["--build-dir", td, "--logdir", td], {}
                    )
        self.assertEqual(ret, 2)
        start.assert_not_called()


class LifecycleTest(unittest.TestCase):
    def test_start_and_stop(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            server_py = _fake_checkout(pathlib.Path(td))
            build_dir = pathlib.Path(td, "out")
            build_dir.mkdir()
            log_dir = pathlib.Path(td, "logs")
            log_dir.mkdir()
            env = dict(os.environ)
            for key in ("PYTHONPATH", "LD_PRELOAD", "PYTHONSAFEPATH"):
                env.pop(key, None)
            stdlib_zip = (
                pathlib.Path(sys.executable).parent
                / f"lib_python{sys.version_info.major}.{sys.version_info.minor}.zip"
            )
            if stdlib_zip.is_file():
                env["PYTHONPATH"] = str(stdlib_zip)
            with mock.patch.object(forkserver_wrap, "_SERVER", server_py):
                server, socket_name = forkserver_wrap.start_server(
                    build_dir, log_dir, env
                )
            try:
                # The server warms up in, and serves, the build directory.
                self.assertEqual(
                    os.readlink(f"/proc/{server.pid}/cwd"), str(build_dir)
                )
                # start_server() returns once the socket is listening.
                self.assertTrue(
                    any(
                        line.endswith(f" @{socket_name}")
                        and line.split()[3] == "00010000"
                        for line in pathlib.Path("/proc/net/unix")
                        .read_text(errors="replace")
                        .splitlines()
                    )
                )
            finally:
                forkserver_wrap.stop_server(server)
            self.assertEqual(server.returncode, 0)
            artifacts = forkserver_wrap.forkserver_artifacts(log_dir)
            self.assertTrue(artifacts["stats"].is_file())
            self.assertTrue(artifacts["log"].is_file())

    def test_server_that_exits_before_it_is_ready(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            log_dir = pathlib.Path(td)
            fake_server = log_dir / "server.py"
            fake_server.write_text("import sys; sys.exit(3)\n")
            with mock.patch.object(forkserver_wrap, "_SERVER", fake_server):
                with self.assertRaisesRegex(
                    forkserver_wrap.ServerError, "status 3 before it was ready"
                ):
                    forkserver_wrap.start_server(log_dir, log_dir, os.environ)


class SignalEndToEndTest(unittest.TestCase):
    """Ctrl-C/SIGTERM reach a SignalManagedProcess inside a forked worker.

    Runs forkserver_wrap.py -> client.py -> action (in a forked worker) ->
    tool, where forkserver_wrap.py and the action both use the real
    signal_utils. Checks that a signal sent to forkserver_wrap.py reaches the
    tool, that every layer exits the way it does without the forkserver, and
    that nothing is left running.
    """

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = pathlib.Path(tmp.name)
        self.root = self.tmp / "src"
        server_py = _fake_checkout(self.root)
        self.wrap = server_py.parent / "forkserver_wrap.py"
        self.client = server_py.parent / "client.py"
        shutil.copy2(_SRC_DIR / "forkserver_wrap.py", self.wrap)
        for name in ("signal_utils.py", "managed_process.py"):
            shutil.copy2(_SRC_DIR.parent / name, self.root / "build/scripts")
        self.action = self.root / "action.py"
        self.action.write_text(_SIGNAL_ACTION)
        self.build_dir = self.root / "out" / "default"
        self.build_dir.mkdir(parents=True)
        self.addCleanup(self._kill_leftovers)

    def _env(self) -> dict[str, str]:
        env = dict(os.environ)
        for name in (
            forkserver_wrap.ENV_SOCKET,
            "LD_PRELOAD",
            "PYTHONSAFEPATH",
        ):
            env.pop(name, None)
        env["PYTHONPATH"] = str(self.root)
        stdlib_zip = (
            pathlib.Path(sys.executable).parent
            / f"lib_python{sys.version_info.major}.{sys.version_info.minor}.zip"
        )
        if stdlib_zip.is_file():
            env["PYTHONPATH"] = f"{self.root}{os.pathsep}{stdlib_zip}"
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        return env

    def _interrupt(
        self, outer: list[str], out: pathlib.Path, sig: int
    ) -> tuple[int, dict[str, Any]]:
        """Runs `outer` until the tool is up, sends `sig` to it, and waits."""
        out.mkdir()
        proc = subprocess.Popen(
            outer
            + [
                sys.executable,
                "-S",
                str(self.client),
                str(self.action),
                str(out),
            ],
            cwd=self.build_dir,
            env=self._env(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            deadline = time.monotonic() + 20
            while not (out / "tool_ready").exists():
                if proc.poll() is not None:
                    assert proc.stderr is not None
                    self.fail(f"exited early: {proc.stderr.read()}")
                self.assertLess(
                    time.monotonic(), deadline, "tool never started"
                )
                time.sleep(0.02)
            proc.send_signal(sig)
            rc = proc.wait(timeout=20)
        finally:
            if proc.poll() is None:
                self._kill_leftovers()
                proc.wait()
            if proc.stderr:
                proc.stderr.close()
        return rc, {
            "action": json.loads((out / "action.json").read_text()),
            "tool_signal": (out / "tool_signal").read_text(),
            "action_interrupted": int((out / "action_interrupted").read_text()),
            "tool_pid": int((out / "tool_ready").read_text()),
        }

    @staticmethod
    def _gone(pid: int) -> bool:
        try:
            stat = pathlib.Path(f"/proc/{pid}/stat").read_text()
        except FileNotFoundError:
            return True
        return ") Z " in stat

    def _pids_running(self, path: pathlib.Path) -> list[int]:
        """Returns live processes with `path` (or a path under it) in argv."""
        prefix = str(path).encode()
        pids = []
        for p in os.listdir("/proc"):
            if not p.isdigit():
                continue
            try:
                argv = (
                    pathlib.Path(f"/proc/{p}/cmdline").read_bytes().split(b"\0")
                )
            except OSError:
                continue
            if any(a.startswith(prefix) for a in argv) and not self._gone(
                int(p)
            ):
                pids.append(int(p))
        return pids

    def _kill_leftovers(self) -> None:
        """SIGKILLs everything still running from this test's checkout."""
        for pid in self._pids_running(self.tmp):
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

    def test_signal_reaches_tool_inside_forked_worker(self) -> None:
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(sig=signal.Signals(sig).name):
                logs = self.tmp / f"logs_{sig}"
                # With the forkserver: forkserver_wrap.py starts server.py and
                # forwards `sig` to client.py's process group.
                rc_fs, fs = self._interrupt(
                    [
                        sys.executable,
                        "-S",
                        str(self.wrap),
                        "--build-dir",
                        str(self.build_dir),
                        "--logdir",
                        str(logs),
                        "--",
                    ],
                    self.tmp / f"fs_{sig}",
                    sig,
                )
                # Without it: the same signal_utils layer, but client.py execs
                # the action itself because no server is advertised.
                rc_direct, direct = self._interrupt(
                    [
                        sys.executable,
                        "-S",
                        "-c",
                        "import sys; from build.scripts import signal_utils; "
                        "sys.exit(signal_utils.main(sys.argv[1:]))",
                        "--",
                    ],
                    self.tmp / f"direct_{sig}",
                    sig,
                )

                name = signal.Signals(sig).name
                # The action ran in a worker forked from server.py's forkers,
                # in its own process group.
                self.assertTrue(
                    any(
                        a.endswith("server.py") for a in fs["action"]["parent"]
                    ),
                    fs["action"],
                )
                self.assertEqual(fs["action"]["pid"], fs["action"]["pgid"])
                self.assertFalse(
                    any(
                        a.endswith("server.py")
                        for a in direct["action"]["parent"]
                    ),
                    direct["action"],
                )
                # The signal got all the way down, and every layer exited the
                # same way with and without the forkserver.
                for got in (fs, direct):
                    self.assertEqual(got["tool_signal"], name)
                    self.assertEqual(got["action_interrupted"], sig)
                    self.assertTrue(self._gone(got["tool_pid"]))
                    self.assertTrue(self._gone(got["action"]["pid"]))
                self.assertEqual(rc_fs, 128 + sig)
                self.assertEqual(rc_fs, rc_direct)

                # The server served exactly this request and stopped cleanly.
                stats = json.loads(
                    forkserver_wrap.forkserver_artifacts(logs)[
                        "stats"
                    ].read_text()
                )
                self.assertEqual(stats["requests"], 1)
                self.assertEqual(stats["completed"], 1)
                self.assertEqual(stats["exit_nonzero"], 1)
                self.assertEqual(self._pids_running(self.root), [])


if __name__ == "__main__":
    unittest.main()
