# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared utilities for Python fint commands (`fint set` and `fint build`).

Provides host platform and prebuilt tool path resolution, Static/Context
textproto loading, PYTHONPYCACHEPREFIX env construction, and live-streaming
subprocess capture. Imports protobuf_support at module load so generated
*_pb2 modules work in non-Bazel vendored-Python invocations; CLI frontends
should import this module lazily after argument/help handling.
"""

import codecs
import contextlib
import os
import pathlib
import platform
import signal
import subprocess
import sys
import threading
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Any, BinaryIO, TextIO

from tools.integration.fint import (  # noqa: F401
    protobuf_support as _protobuf_support,
)

# Keep protobuf_support ahead of google.protobuf when isort sorts imports, so
# the vendored protobuf wheel is bootstrapped before importing protobuf modules.
# isort: split

from google.protobuf import text_format
from tools.integration.fint.proto import context_pb2, static_pb2

_FUCHSIA_DIR_ENV_VAR = "FUCHSIA_DIR"
_TERMINATE_GRACE_SECONDS = 2.0


def load_static_spec(path: pathlib.Path) -> static_pb2.Static:
    """Read and parse a Static .textproto file into a fint.Static proto."""
    spec = static_pb2.Static()
    text_format.Parse(path.read_text(encoding="utf-8"), spec)
    return spec


def load_context_spec(path: pathlib.Path) -> context_pb2.Context:
    """Read and parse a Context .textproto file into a fint.Context proto."""
    spec = context_pb2.Context()
    text_format.Parse(path.read_text(encoding="utf-8"), spec)
    return spec


def default_context_spec() -> context_pb2.Context:
    """Build a default Context proto from $FUCHSIA_DIR when -context is omitted."""
    checkout_dir = os.environ.get(_FUCHSIA_DIR_ENV_VAR)
    if checkout_dir is None:
        raise ValueError(
            f"${_FUCHSIA_DIR_ENV_VAR} must be set if -context is not set"
        )
    return context_pb2.Context(
        checkout_dir=checkout_dir,
        build_dir=str(pathlib.Path(checkout_dir) / "out" / "default"),
    )


@dataclass(frozen=True)
class HostProperties:
    """Represents host system properties and prebuilt tool paths."""

    os: str
    cpu: str

    @classmethod
    def detect(cls) -> HostProperties:
        """Auto-detects the host system's OS and CPU architecture."""
        host_os = platform.system().lower()
        if host_os == "darwin":
            host_os = "mac"
        host_cpu = platform.machine().lower()
        if host_cpu in ("x86_64", "amd64"):
            host_cpu = "x64"
        elif host_cpu in ("aarch64", "arm64"):
            host_cpu = "arm64"
        return cls(os=host_os, cpu=host_cpu)

    @classmethod
    def detect_supported(cls) -> HostProperties:
        """Auto-detects the host and validates that it is a supported Linux build host."""
        host = cls.detect()
        if not host.is_linux:
            raise RuntimeError(f'unsupported OS "{host.os}"')
        if host.cpu not in ("x64", "arm64"):
            raise RuntimeError(f'unsupported arch "{host.cpu}"')
        return host

    @property
    def is_mac(self) -> bool:
        """Returns True if the host is running macOS."""
        return self.os == "mac"

    @property
    def is_linux(self) -> bool:
        """Returns True if the host is running Linux."""
        return self.os == "linux"

    @property
    def platform_dir(self) -> str:
        """Returns the prebuilt platform directory name (e.g. linux-x64)."""
        return f"{self.os}-{self.cpu}"

    def third_party_prebuilt_relative_path(self, name: str) -> pathlib.Path:
        """Returns the checkout-relative path to a third-party prebuilt tool."""
        return (
            pathlib.Path("prebuilt")
            / "third_party"
            / name
            / self.platform_dir
            / name
        )

    def third_party_prebuilt(
        self, checkout_dir: pathlib.Path, name: str
    ) -> pathlib.Path:
        """Returns the path to a third-party prebuilt tool under checkout_dir."""
        return checkout_dir / self.third_party_prebuilt_relative_path(name)

    @property
    def gn_relative_path(self) -> pathlib.Path:
        """Returns the relative path to the prebuilt GN tool."""
        return self.third_party_prebuilt_relative_path("gn")

    @property
    def ninja_relative_path(self) -> pathlib.Path:
        """Returns the relative path to the prebuilt Ninja tool."""
        return self.third_party_prebuilt_relative_path("ninja")


def enum_name_or_number(enum_type: Any, value: int) -> str:
    """Return the proto enum symbol name, falling back to its decimal value."""
    try:
        return str(enum_type.Name(value))
    except ValueError:
        return str(value)


def _write_all(dest_buf: BinaryIO, data: bytes) -> None:
    """Write all bytes to dest_buf, handling short writes on RawIOBase."""
    view = memoryview(data)
    written = 0
    while written < len(view):
        n = dest_buf.write(view[written:])
        if n <= 0:
            raise OSError("short write made no progress")
        written += n


def _process_group_alive(pgid: int) -> bool:
    """Return True if any process still exists in process group pgid."""
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    return True


def _tee_stream(pipe: BinaryIO, chunks: list[bytes], dest: TextIO) -> None:
    """Read raw bytes from pipe until EOF, storing chunks and forwarding to dest."""
    dest_buf: BinaryIO | None = getattr(dest, "buffer", None)
    decoder = (
        codecs.getincrementaldecoder("utf-8")(errors="replace")
        if dest_buf is None
        else None
    )
    forwarding = True
    if dest_buf is not None:
        # Flush buffered text in dest before bypassing it to write raw bytes
        # directly to dest.buffer, preserving output ordering.
        try:
            dest.flush()
        except BrokenPipeError:
            forwarding = False
    try:
        while True:
            data = pipe.read(8192)
            if not data:
                break
            chunks.append(data)
            if not forwarding:
                continue
            try:
                if dest_buf is not None:
                    _write_all(dest_buf, data)
                    dest_buf.flush()
                else:
                    assert decoder is not None
                    text = decoder.decode(data, final=False)
                    if text:
                        dest.write(text)
                        dest.flush()
            except BrokenPipeError:
                forwarding = False
        if forwarding and decoder is not None:
            tail = decoder.decode(b"", final=True)
            if tail:
                with contextlib.suppress(BrokenPipeError):
                    dest.write(tail)
                    dest.flush()
    finally:
        pipe.close()


def run_streaming(
    cmd: Sequence[str],
    *,
    env: Mapping[str, str] | None = None,
) -> tuple[str, str]:
    """Run cmd, forwarding stdout/stderr live while also capturing both.

    Raises subprocess.CalledProcessError (with decoded output/stderr) if the
    command exits non-zero. On interruption, sends SIGTERM to the child's
    process group and escalates to SIGKILL after _TERMINATE_GRACE_SECONDS if
    the process, any inherited output pipes, or any process group member
    remains alive.
    """
    # Flush buffered text on stdout/stderr before starting child output threads
    # that write raw bytes directly to sys.stdout.buffer / sys.stderr.buffer.
    with contextlib.suppress(BrokenPipeError):
        sys.stdout.flush()
    with contextlib.suppress(BrokenPipeError):
        sys.stderr.flush()

    # Use unbuffered pipes (bufsize=0) so read(8192) returns as soon as bytes
    # arrive, process_group=0 to isolate signals for whole-group teardown, and
    # stdin=DEVNULL so a background process group never suspends on SIGTTIN.
    with subprocess.Popen(
        cmd,
        bufsize=0,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        process_group=0,
    ) as proc:
        assert proc.stdout is not None
        assert proc.stderr is not None
        stdout_chunks: list[bytes] = []
        stderr_chunks: list[bytes] = []
        threads = (
            threading.Thread(
                target=_tee_stream,
                args=(proc.stdout, stdout_chunks, sys.stdout),
            ),
            threading.Thread(
                target=_tee_stream,
                args=(proc.stderr, stderr_chunks, sys.stderr),
            ),
        )
        started_threads: list[threading.Thread] = []
        try:
            for t in threads:
                t.start()
                started_threads.append(t)
            returncode = proc.wait()
        except BaseException:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGTERM)
            deadline = time.monotonic() + _TERMINATE_GRACE_SECONDS
            with contextlib.suppress(BaseException):
                proc.wait(timeout=max(0.0, deadline - time.monotonic()))
                for t in started_threads:
                    t.join(timeout=max(0.0, deadline - time.monotonic()))
                while (
                    _process_group_alive(proc.pid)
                    and time.monotonic() < deadline
                ):
                    time.sleep(0.02)
            if (
                proc.poll() is None
                or any(t.is_alive() for t in started_threads)
                or _process_group_alive(proc.pid)
            ):
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGKILL)
            raise
        finally:
            # Join started reader threads before Popen.__exit__ closes the pipes.
            for t in started_threads:
                t.join()

    stdout_str = b"".join(stdout_chunks).decode("utf-8", errors="replace")
    stderr_str = b"".join(stderr_chunks).decode("utf-8", errors="replace")
    if returncode != 0:
        raise subprocess.CalledProcessError(
            returncode, list(cmd), output=stdout_str, stderr=stderr_str
        )
    return stdout_str, stderr_str


def build_subprocess_env(
    context_spec: context_pb2.Context | None,
    base_env: Mapping[str, str] | None = None,
) -> dict[str, str]:
    """Build subprocess env with PYTHONPYCACHEPREFIX inside build_dir if unset.

    Prevents child Python scripts (such as build/regenerator) from writing
    __pycache__ directories into the source tree.
    """
    env = dict(os.environ if base_env is None else base_env)
    if (
        context_spec is not None
        and context_spec.build_dir
        and not env.get("PYTHONPYCACHEPREFIX")
    ):
        env["PYTHONPYCACHEPREFIX"] = str(
            pathlib.Path(context_spec.build_dir) / "__pycache__"
        )
    return env
