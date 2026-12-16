# Copyright 2025 The Fuchsia Authors
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import datetime
import logging
import shlex
import subprocess
import time
from io import BufferedRandom
from pathlib import Path
from types import TracebackType

from libs.commands.command import LinuxCommand
from libs.proc.runner import Runner

_LOGGER = logging.getLogger(__name__)

# Max time to wait for tcpdump to terminate after sending SIGTERM.
TERMINATE_TIMEOUT_SEC: float = 5.0


class LinuxTcpdumpCommand(LinuxCommand):
    """Dump traffic on a network."""

    def __init__(self, runner: Runner, binary: str = "tcpdump") -> None:
        super().__init__(runner, binary)

    def start(self, interface: str, output_dir: Path) -> TcpdumpProcess:
        """Start tcpdump.

        Args:
            interface: Listen on this interface.
            path: Path to output directory

        Returns:
            A context manager to run tcpdump. Must be used in a with statement
            for the process to start and exit correctly.
        """
        seconds, millis = divmod(round(time.time() * 1000), 1000)
        time_stamp = (
            datetime.datetime.fromtimestamp(seconds).strftime("%m-%d_%H-%M-%S.")
            + f"{millis:03d}"
        )
        return TcpdumpProcess(
            self, interface, pcap=Path(output_dir, f"tcpdump_{time_stamp}.pcap")
        )


class TcpdumpProcess:
    """Process running tcpdump."""

    def __init__(
        self,
        tcpdump: LinuxTcpdumpCommand,
        interface: str,
        pcap: Path,
    ) -> None:
        self._tcpdump = tcpdump
        self._interface = interface
        self._pcap_path = pcap
        self._pcap_file: BufferedRandom | None = None
        self._process: subprocess.Popen[bytes] | None = None

    def __enter__(self) -> None:
        _LOGGER.info(
            "Streaming %s packet capture to %s",
            self._interface,
            self._pcap_path,
        )
        self._pcap_file = self._pcap_path.open("w+b")
        # Run tcpdump in the background and stop it with SIGTERM when stdin
        # closes, so it flushes its capture buffer and exits cleanly even when
        # no packets arrive on the interface.
        script = (
            f"{shlex.quote(self._tcpdump.binary())} -i "
            f"{shlex.quote(self._interface)} -w - & "
            "pid=$!; read _; kill -TERM $pid 2>/dev/null; wait $pid"
        )
        cmd = ["sh", "-c", shlex.quote(script)]
        if self._tcpdump._can_sudo:
            cmd = ["sudo"] + cmd
        self._process = self._tcpdump._runner.start(
            cmd,
            stdout=self._pcap_file,
            stderr=subprocess.PIPE,
        )

    def __exit__(
        self,
        _exit_type: type[BaseException] | None,
        _exit_value: BaseException | None,
        _exit_traceback: TracebackType | None,
    ) -> None:
        if self._pcap_file is None or self._process is None:
            # tcpdump is not running.
            return

        process = self._process
        try:
            # Closing stdin via communicate() signals the remote shell wrapper
            # to send SIGTERM to tcpdump and wait for it to flush and exit.
            _, stderr = process.communicate(timeout=TERMINATE_TIMEOUT_SEC)
        except subprocess.TimeoutExpired:
            process.kill()
            if process.stderr is not None:
                process.stderr.close()
            process.wait()
            raise TimeoutError(
                "tcpdump did not terminate after closing stdin"
            ) from None
        finally:
            self._pcap_file.close()
            self._pcap_file = None
            self._process = None

        _LOGGER.info(
            "%s packet capture wrote to %s", self._interface, self._pcap_path
        )
        _LOGGER.debug(
            "tcpdump returned with status %i\nstderr: %s",
            process.returncode,
            stderr.decode("utf-8", errors="replace"),
        )
