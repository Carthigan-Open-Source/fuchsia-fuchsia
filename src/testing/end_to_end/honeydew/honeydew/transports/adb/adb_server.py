# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Provides a wrapper for running an isolated adb server process."""

import atexit
import ctypes
import ctypes.util
import logging
import os
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from datetime import timedelta
from pathlib import Path

from honeydew.transports.adb import errors as adb_errors
from honeydew.utils.deadline import (
    Deadline,
    deadline_from_timeout,
    step_timeout,
)

_LOGGER: logging.Logger = logging.getLogger(__name__)

_PR_SET_PDEATHSIG = 1
_SERVER_READY_POLL_INTERVAL_SECS = 0.1
_PGREP_TIMEOUT_SECS = 10.0

_LIBC: ctypes.CDLL | None = None
if sys.platform == "linux":
    _LIBC = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)


def is_tcp_serial(serial_number: str | None) -> bool:
    """Returns True if the given serial number is a TCP host:port address.

    Args:
        serial_number: The ADB device serial number or TCP address.

    Returns:
        True if the given serial number is a TCP host:port address, False
        otherwise.
    """
    if not serial_number:
        return False
    host, sep, port_str = serial_number.rpartition(":")
    if not (
        sep
        and host
        and port_str.isascii()
        and port_str.isdigit()
        and 1 <= int(port_str) <= 65535
    ):
        return False
    if host.startswith("[") or host.endswith("]"):
        return host.startswith("[") and host.endswith("]") and ":" in host[1:-1]
    return ":" not in host


def _set_pdeathsig() -> None:
    """Sets the parent-death signal of the calling process to SIGKILL on Linux.

    Note that PR_SET_PDEATHSIG is bound to the thread that calls fork(). This is
    safe here because subprocess.Popen is called from a dedicated thread that
    immediately blocks on process.wait() for the lifetime of the child process.
    """
    if _LIBC:
        _LIBC.prctl(_PR_SET_PDEATHSIG, signal.SIGKILL)


class AdbServer:
    """Wrapper for running an isolated adb server process.

    The adb server runs on the host and only allows connection to a single USB device.

    The number of TCP devices the server allows is not limited.

    Running a dedicated, isolated server in each test helps isolate the test
    from other tests and devices in the environment. When sharing the server,
    a badly behaving test or device can crash the server and affect unrelated
    tests and devices.

    adb clients should use the -H (host) and -P (port) arguments to connect to
    this host.
    """

    # adb server host address must be an IP address rather than "localhost".
    # Otherwise, adb client commands try to start their own local server
    # if they cannot already find one. However, we want them to instead connect
    # to the server started by "adb server nodaemon".
    _SERVER_HOST_IP = "127.0.0.1"

    _MIN_ADB_PORT_NUMBER = 50000
    _MAX_ADB_PORT_NUMBER = 60000

    # When the connection between the locally-running adb server and adbd on the device
    # enters a bad state, restarting one or both allows the test to continue and succeed.
    # When restarting, however, the initial call to `adb wait-for-device` can happen before
    # the device is ready. If so, it is reasonable to tear down and restart again.
    # In this situation, 3 server instances are created:
    # - The initial server process, which works for a bit and gets hung
    # - The first retry, which starts the DUT down the path to recovery, and
    # - The second retry, after which the device recovers and we can make progress.
    # More starts than that are not useful.
    _MAX_SERVER_RESTARTS = 3

    def __init__(
        self,
        adb_binary_path: str,
        serial_id: str,
        output_dir: Path | str | None = None,
        vendor_keys_path: str | None = None,
        adb_trace: str = "all",
    ):
        self._adb_binary_path: str = adb_binary_path
        self._serial_id: str = serial_id
        self._output_dir: Path = (
            Path(output_dir) if output_dir else Path(tempfile.gettempdir())
        )
        self._output_dir.mkdir(parents=True, exist_ok=True)
        self._vendor_keys_path: str | None = vendor_keys_path
        self._adb_trace: str = adb_trace

        # Use RLock to allow reentrant calls
        self._lock: threading.RLock = threading.RLock()

        # Run state variables
        self._server_is_ready: threading.Event = threading.Event()
        self._server_stop_requested: threading.Event = threading.Event()
        self._process: subprocess.Popen[str] | None = None
        self._server_port: int | None = None
        self._server_thread: threading.Thread | None = None
        self._attempt_count: int = 0
        self._server_id: int = 0
        atexit.register(self.stop)

    def start(self, timeout: float | None = None) -> None:
        """Starts the isolated ADB server thread and waits until it is ready.

        Args:
            timeout: Maximum time in seconds to wait for the server to become
                ready. Must be positive and not NaN. If None (default) or
                positive infinity, waits indefinitely.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbTimeoutError: If `timeout` expires before the server becomes
                ready.
            AdbServerError: If the restart limit is reached or the server
                thread dies before setting the ready flag.
        """
        deadline = deadline_from_timeout(timeout)
        thread_to_start = None
        with self._lock:
            if self._server_thread and self._server_thread.is_alive():
                _LOGGER.warning(
                    "ADB server thread is still running, not starting a new one."
                )
                return

            if self._server_thread and not self._server_thread.is_alive():
                self._server_thread = None
                self._server_stop_requested.clear()

            if self._server_is_ready.is_set():
                _LOGGER.debug("Not starting ADB server, already started.")
                return

            if self._attempt_count >= AdbServer._MAX_SERVER_RESTARTS:
                # self._attempt_count is updated by self._run_server() and tracks the number
                # of server attempts across both crashes and calls to self.restart().
                _LOGGER.error(
                    "Exceeded maximum number of ADB server restarts. Giving up."
                )
                raise adb_errors.AdbServerError(
                    "Exceeded maximum number of ADB server restarts. Giving up."
                )

            self._server_thread = threading.Thread(
                target=self._run_server,
                name=f"adb_server_thread_{self._serial_id}",
                daemon=True,
            )
            thread_to_start = self._server_thread
            thread_to_start.start()

        # Wait for server to be ready outside the lock to avoid deadlock
        if thread_to_start:
            while not self._server_is_ready.is_set():
                if not thread_to_start.is_alive():
                    raise adb_errors.AdbServerError(
                        "ADB server thread died before setting ready flag"
                    )
                try:
                    sleep_secs = step_timeout(
                        deadline,
                        _SERVER_READY_POLL_INTERVAL_SECS,
                        message=(
                            f"Timed out after {timeout}s waiting for "
                            "isolated ADB server to become ready"
                        ),
                        exception_type=adb_errors.AdbTimeoutError,
                    )
                except adb_errors.AdbTimeoutError:
                    self.stop()
                    raise
                assert sleep_secs is not None  # Set because step_cap is.
                time.sleep(sleep_secs)

    def stop(self) -> None:
        thread_to_join = None
        with self._lock:
            if self._server_thread is None:
                _LOGGER.debug("Not stopping ADB server, already stopped.")
                return

            self._server_stop_requested.set()
            try:
                process = self._process
                if process:  # If the server died, we may not have a process.
                    process.terminate()
                    try:
                        process.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        _LOGGER.warning(
                            "ADB server did not terminate, killing it..."
                        )
                        process.kill()
                        process.wait()

                thread_to_join = self._server_thread
            except Exception as e:
                _LOGGER.error(
                    f"ADB server task failed unexpectedly during stop: {e}"
                )
                raise e

        # Join the thread outside the lock to avoid deadlock
        if thread_to_join:
            thread_to_join.join(timeout=5)
            with self._lock:
                if thread_to_join.is_alive():
                    _LOGGER.warning("ADB server thread did not exit after join")
                else:
                    self._server_thread = None
                    self._server_stop_requested.clear()

    def restart(self, timeout: float | None = None) -> None:
        """Stops and restarts the isolated ADB server.

        Args:
            timeout: Maximum time in seconds budgeted across stopping the
                running server and waiting for the restarted server to become
                ready. Must be positive and not NaN. If None (default) or
                positive infinity, waits indefinitely.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbTimeoutError: If `timeout` expires while stopping or restarting
                the server.
            AdbServerError: If the restart limit is reached or the server
                thread dies before becoming ready.
        """
        deadline = deadline_from_timeout(timeout)
        # Do not use lock here to avoid holding it during stop() join and start() wait
        self.stop()
        remaining = step_timeout(
            deadline,
            message=(
                f"Timed out after {timeout}s stopping isolated ADB "
                "server during restart"
            ),
            exception_type=adb_errors.AdbTimeoutError,
        )
        self.start(timeout=remaining)

    def reset_restart_count(self) -> None:
        """Resets the accumulated server restart count to zero."""
        with self._lock:
            self._attempt_count = 0

    def host(self) -> str:
        return AdbServer._SERVER_HOST_IP

    def port(self) -> int:
        with self._lock:
            if self._server_port is None:
                raise adb_errors.AdbServerError(
                    "ADB server is not running; no port is assigned."
                )
            return self._server_port

    def _run_server(self) -> None:
        """Runs (and re-runs) adb server until another thread requests that it stop.

        This method manages restarting the adb server when it exits. It continues doing so
        until either it hits AdbServer._MAX_SERVER_RESTARTS successive tries, or another thread sets
        self._server_stop_requested.

        It also has two important side effects: incrementing self._attempt_count (which tracks
        server attempts across both crashes AND calls to self.restart()) and self._server_id
        (which generates a unique ID for each server process).

        Raises:
            adb_errors.AdbServerError: If the server crashes too many times in a row, this method
                gives up and raises AdbServerError. This exception does not propagate across
                threads.
        """
        # Handle adb server crashes by restarting the server.
        # TODO(b/331678515): Remove auto-restart once
        # bugs like b/331678515 are solved?
        adb_server_restarts: int = 0
        while not self._server_stop_requested.is_set():
            if os.getppid() == 1:
                break
            if adb_server_restarts >= AdbServer._MAX_SERVER_RESTARTS:
                _LOGGER.error(
                    "Giving up running ADB server due to repeated crashes"
                )
                raise adb_errors.AdbServerError(
                    "ADB server failed to start multiple times. Giving up."
                )
            if adb_server_restarts > 0:
                _LOGGER.info("Restarting ADB server...")
                self._server_stop_requested.wait(1)

            adb_server_restarts += 1
            with self._lock:
                self._attempt_count += 1
                self._server_id += 1
                server_name = f"adb_server_{self._server_id}"

            try:
                self._run_one_server(server_name)
            except Exception as e:
                _LOGGER.warning(f"Failed to run ADB server: {e}")
                raise e

    @staticmethod
    def _is_zombie_process(pid: int) -> bool:
        """Returns True if the process is in zombie ('Z') state in /proc/<pid>/stat."""
        try:
            stat_content = Path(f"/proc/{pid}/stat").read_text(
                encoding="utf-8", errors="replace"
            )
            close_paren = stat_content.rfind(")")
            if close_paren == -1:
                return False
            after_comm = stat_content[close_paren + 1 :].split()
            return bool(after_comm and after_comm[0] == "Z")
        except OSError:
            return False

    @staticmethod
    def _read_proc_cmdline(pid: int) -> list[str]:
        """Reads the NUL-separated command-line arguments from /proc/<pid>/cmdline."""
        try:
            raw = Path(f"/proc/{pid}/cmdline").read_bytes().rstrip(b"\x00")
            if not raw:
                return []
            return [
                arg.decode("utf-8", errors="replace")
                for arg in raw.split(b"\x00")
            ]
        except OSError:
            return []

    @staticmethod
    def _get_process_attribution(pid: int) -> str:
        """Returns 'ppid=<ppid>, uid=<uid>, etime=<elapsed>' for pid, or ''."""
        if Path("/proc/uptime").exists():
            try:
                stat_content = Path(f"/proc/{pid}/stat").read_text(
                    encoding="utf-8", errors="replace"
                )
                close_paren = stat_content.rfind(")")
                if close_paren == -1:
                    return ""
                after_comm = stat_content[close_paren + 1 :].split()
                if len(after_comm) <= 19:
                    return ""
                ppid = int(after_comm[1])
                starttime_ticks = int(after_comm[19])
                uptime_sec = float(
                    Path("/proc/uptime").read_text(encoding="utf-8").split()[0]
                )
                clk_tck = os.sysconf("SC_CLK_TCK")
                if clk_tck <= 0:
                    return ""
                uid = os.stat(f"/proc/{pid}").st_uid
                elapsed = max(0.0, uptime_sec - (starttime_ticks / clk_tck))
                return f"ppid={ppid}, uid={uid}, etime={elapsed:.1f}s"
            except (OSError, ValueError, IndexError):
                return ""
        try:
            res = subprocess.run(
                [
                    "ps",
                    "-o",
                    "ppid=",
                    "-o",
                    "uid=",
                    "-o",
                    "etime=",
                    "-p",
                    str(pid),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            if res.returncode == 0:
                parts = res.stdout.split()
                if len(parts) >= 3:
                    return f"ppid={parts[0]}, uid={parts[1]}, etime={parts[2]}"
        except (OSError, UnicodeDecodeError):
            pass
        return ""

    def _check_for_conflicting_adb_servers(self) -> None:
        """Checks for and terminates conflicting adb server processes.

        If a conflicting adb server is found, logs an error and kills the
        conflicting process so it releases any exclusive USB interface claim.
        A conflicting server is defined as one that:
        1. Does not specify --one-device (USB targets only; unscoped host
           servers such as port 5037 do not hold exclusive Linux USB interface
           claims for TCP serials)
        2. Specifies --one-device with our target serial ID
        """
        is_tcp = is_tcp_serial(self._serial_id)
        uid = os.getuid()
        try:
            # pgrep -u <uid> -af adb lists all processes owned by the current
            # user matching 'adb' in their full command line (avoiding the
            # 15-character /proc/<pid>/comm limit and cross-user matches).
            result = subprocess.run(
                ["pgrep", "-u", str(uid), "-af", "adb"],
                capture_output=True,
                text=True,
                check=False,
                timeout=_PGREP_TIMEOUT_SECS,
            )
        except (OSError, subprocess.TimeoutExpired, UnicodeDecodeError) as e:
            # `subprocess.run()` raises:
            # - `OSError` if `pgrep` cannot be started, e.g. `FileNotFoundError`
            #   if it is not installed.
            # - `subprocess.TimeoutExpired` if `pgrep` stalls past
            #   `_PGREP_TIMEOUT_SECS`.
            # - `UnicodeDecodeError` if the output of `pgrep` cannot be decoded
            #   as text.
            # A non-zero exit status of `pgrep` is handled via
            # `result.returncode` below.
            _LOGGER.warning(
                f"Failed to run pgrep to check for ADB servers: {e}"
            )
            return

        if result.returncode != 0 and result.returncode != 1:
            _LOGGER.warning(
                f"pgrep failed with return code {result.returncode}"
            )
            return

        own_pids: set[int] = {os.getpid()}
        with self._lock:
            if self._process and self._process.pid:
                own_pids.add(self._process.pid)

        killed_pids: list[int] = []
        for line in result.stdout.splitlines():
            parts = line.split(maxsplit=1)
            if not parts:
                continue
            try:
                pid = int(parts[0])
            except ValueError:
                continue

            if pid in own_pids:
                continue

            # Prefer /proc/<pid>/cmdline on Linux to avoid pgrep output
            # truncation or whitespace splitting; fall back to pgrep output
            # (e.g. on macOS where /proc is absent).
            cmd_args = self._read_proc_cmdline(pid)
            if cmd_args:
                cmd = " ".join(cmd_args)
            elif len(parts) >= 2:
                cmd = parts[1]
                cmd_args = cmd.split()
            else:
                continue

            if not cmd_args or not os.path.basename(cmd_args[0]).endswith(
                "adb"
            ):
                continue
            if "server" not in cmd_args and "fork-server" not in cmd_args:
                continue

            conflict_tag: str | None = None
            if "--one-device" not in cmd_args:
                if is_tcp:
                    attr = self._get_process_attribution(pid)
                    attr_suffix = f", {attr}" if attr else ""
                    _LOGGER.info(
                        "[UNSCOPED - IGNORED FOR TCP] ADB server process "
                        f"(PID: {pid}{attr_suffix}): {cmd}"
                    )
                else:
                    conflict_tag = "[UNSCOPED]"
            else:
                idx = cmd_args.index("--one-device")
                if idx + 1 < len(cmd_args):
                    other_serial = cmd_args[idx + 1]
                    if self._serial_id and other_serial == self._serial_id:
                        conflict_tag = "[ACTIVE DUT]"
                    else:
                        attr = self._get_process_attribution(pid)
                        attr_suffix = f", {attr}" if attr else ""
                        _LOGGER.info(
                            "[PEER DEVICE - IGNORED] ADB server process "
                            f"(PID: {pid}{attr_suffix}): {cmd}"
                        )

            if conflict_tag:
                attr = self._get_process_attribution(pid)
                attr_suffix = f", {attr}" if attr else ""
                _LOGGER.error(
                    f"{conflict_tag} Found conflicting ADB server process "
                    f"(PID: {pid}{attr_suffix}): {cmd}"
                )
                try:
                    _LOGGER.info(
                        f"Killing conflicting ADB server process (PID: {pid})..."
                    )
                    os.kill(pid, signal.SIGKILL)
                    killed_pids.append(pid)
                except OSError as e:
                    _LOGGER.warning(
                        f"Failed to kill conflicting ADB server process (PID: {pid}): {e}"
                    )

        if killed_pids:
            deadline = time.monotonic() + 2.0
            while killed_pids and time.monotonic() < deadline:
                remaining_pids: list[int] = []
                for pid in killed_pids:
                    try:
                        os.kill(pid, 0)
                        if not self._is_zombie_process(pid):
                            remaining_pids.append(pid)
                    except (ProcessLookupError, PermissionError):
                        pass
                killed_pids = remaining_pids
                if killed_pids:
                    time.sleep(0.05)
            if killed_pids:
                _LOGGER.warning(
                    "Conflicting ADB server process(es) did not exit within "
                    f"2.0s after SIGKILL (PIDs: {killed_pids})."
                )

    def _run_one_server(self, server_name: str) -> None:
        """Runs a server and waits on the process.

        This method manages self._process, a subprocess object wrapped around an isolated adb
        server. It communicates whether self._process is expected to be alive and responsive by
        setting and clearing self._server_is_ready. While self._process is running, this method
        blocks.

        Before running an isolated server, this method terminates any conflicting adb server
        running on the host.

        Args:
            server_name: Used in log messages and in the log file name. Caller is responsible for
                         ensuring uniqueness.
        """
        assert self._serial_id
        assert self._process is None
        assert not self._server_is_ready.is_set(), "Already running"

        try:
            self._check_for_conflicting_adb_servers()

            with self._lock:
                if self._server_stop_requested.is_set():
                    _LOGGER.info(
                        "Stop requested before starting ADB server process."
                    )
                    return

                if self._server_port is None:
                    # Selecting a random port:
                    with socket.socket(
                        socket.AF_INET, socket.SOCK_STREAM
                    ) as sock:
                        sock.bind(("", 0))
                        self._server_port = sock.getsockname()[1]

                server_cmd: list[str] = [
                    self._adb_binary_path,
                    "-P",
                    str(self._server_port),
                    "--one-device",
                    self._serial_id,
                    "server",
                    "nodaemon",
                ]

                server_env = os.environ.copy()
                if self._adb_trace and self._adb_trace.lower() != "off":
                    server_env["ADB_TRACE"] = self._adb_trace
                else:
                    server_env.pop("ADB_TRACE", None)
                server_env["ADB_MDNS_OPENSCREEN"] = "0"

                if self._vendor_keys_path:
                    server_env["ADB_VENDOR_KEYS"] = self._vendor_keys_path
                else:
                    server_env.pop("ADB_VENDOR_KEYS", None)

                self._output_dir.mkdir(parents=True, exist_ok=True)
                log_file_path = self._output_dir / f"{server_name}_log.txt"
                output_file = open(log_file_path, "w", encoding="utf-8")
                try:
                    _LOGGER.info(
                        f"Starting {server_name} on port {self._server_port}."
                    )
                    self._process = subprocess.Popen(
                        server_cmd,
                        env=server_env,
                        stdout=output_file,
                        stderr=subprocess.STDOUT,
                        text=True,
                        preexec_fn=_set_pdeathsig
                        if sys.platform == "linux"
                        else None,
                    )
                finally:
                    output_file.close()

            # Poll until the port is open
            port_deadline = Deadline.from_timeout(timedelta(seconds=5))
            port_open = False
            while not port_deadline.is_due():
                if self._server_stop_requested.is_set():
                    break
                with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
                    if (
                        sock.connect_ex(
                            (AdbServer._SERVER_HOST_IP, self._server_port)
                        )
                        == 0
                    ):
                        port_open = True
                        break
                time.sleep(0.1)

            if self._server_stop_requested.is_set():
                _LOGGER.info("Stop requested during port polling.")
                return

            if not port_open:
                raise adb_errors.AdbServerError(
                    f"ADB server failed to bind to port {self._server_port} within 5 seconds"
                )

            _LOGGER.info(f"Started {server_name} on port {self._server_port}.")

            self._server_is_ready.set()
            self._process.wait()

            _LOGGER.info(f"Stopped {server_name} on port {self._server_port}.")

            self._server_is_ready.clear()

            if self._server_stop_requested.is_set():
                _LOGGER.info(f"Stopped {server_name} by request.")
            else:
                _LOGGER.warning(
                    f"Stopped {server_name} unexpectedly, returncode={self._process.returncode}"
                )

            _LOGGER.info(f"{server_name} output is saved to {log_file_path}")

        finally:
            with self._lock:
                if self._process:
                    if self._process.poll() is None:
                        _LOGGER.warning(
                            "Terminating leaked ADB server process."
                        )
                        self._process.terminate()
                        try:
                            self._process.wait(timeout=3)
                        except subprocess.TimeoutExpired:
                            self._process.kill()
                            self._process.wait()
                self._process = None
                self._server_port = None
