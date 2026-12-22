#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Utilities for signal handling in build scripts."""

import argparse
import contextlib
import signal
import subprocess
import sys
import time
from collections.abc import Callable, Iterator, Sequence
from typing import Any

from build.scripts import managed_process

TERMINATION_SIGNALS: tuple[int, ...] = (
    (signal.SIGINT, signal.SIGHUP, signal.SIGTERM, signal.SIGQUIT)
    if hasattr(signal, "SIGQUIT")
    else (signal.SIGINT, signal.SIGHUP, signal.SIGTERM)
)


@contextlib.contextmanager
def scoped_signal_handlers(
    signals: Sequence[int],
    handler: Callable[[int, Any], Any] | int | signal.Handlers,
) -> Iterator[None]:
    """Context manager to install signal handlers for a scoped block and restore previous handlers on exit."""
    old_handlers: dict[int, Any] = {}
    for sig in signals:
        old_handlers[sig] = signal.signal(sig, handler)
    try:
        yield
    finally:
        for sig, old_h in old_handlers.items():
            signal.signal(sig, old_h)


class DeferredSignals:
    """Tracks termination signals received while inside a defer_signals() block."""

    def __init__(self) -> None:
        self.received: list[int] = []

    @property
    def last(self) -> int:
        return self.received[-1] if self.received else 0


@contextlib.contextmanager
def defer_signals(
    signals: Sequence[int] = TERMINATION_SIGNALS,
) -> Iterator[DeferredSignals]:
    """Records signals without aborting a critical section, restoring handlers on exit."""
    deferred = DeferredSignals()

    def _record(signum: int, _frame: Any) -> None:
        deferred.received.append(signum)

    with scoped_signal_handlers(signals, _record):
        yield deferred


class BuildInterruptedError(KeyboardInterrupt):
    """Raised when a build is interrupted, carrying the child's exit status."""

    def __init__(self, return_code: int, signum: int) -> None:
        super().__init__()
        self.return_code = return_code
        self.signum = signum


class SignalManagedProcess:
    """Encapsulates a process whose signals are managed and forwarded.

    This class handles the entire signal management lifecycle:
    1. Child setup (resetting signals and optionally isolating PGID/session).
    2. Process spawning (with signal handlers installed before spawn).
    3. Signal relay loop (forwarding TERMINATION_SIGNALS to the child).
    """

    def __init__(
        self,
        command: Sequence[str],
        *,
        separate_pgrp: bool = True,
        verbose: bool = False,
        timeout: float | None = None,
        timeout_callback: (
            Callable[[managed_process.ManagedProcess, float], None] | None
        ) = None,
        initial_timeout: float | None = None,
        post_spawn_callback: (
            Callable[[managed_process.ManagedProcess], None] | None
        ) = None,
        forward_signal: int | None = None,
        **kwargs: Any,
    ) -> None:
        """Initializes the managed process.

        Args:
            command: The command to run as a sequence of strings.
            separate_pgrp: Whether to isolate the child in a new process group.
            verbose: Whether to log signal receipt and forwarding.
            timeout: Optional interval in seconds to invoke timeout_callback.
            timeout_callback: Callback invoked when timeout expires while waiting.
            initial_timeout: Optional initial timeout before the first timeout_callback.
                If no timeout is set, we only timeout once and then wait
                indefinitely.
            post_spawn_callback: Callback invoked immediately after spawn.
            forward_signal: Optional signal number to send instead of the
                received signal (e.g. signal.SIGTERM to translate all interrupts).
            **kwargs: Additional arguments passed to ManagedProcess.spawn / subprocess.Popen.
        """
        if "preexec_fn" in kwargs:
            raise ValueError(
                "preexec_fn is managed by SignalManagedProcess and cannot be overridden."
            )
        self._command = command
        self._separate_pgrp = separate_pgrp
        self._verbose = verbose
        self._timeout = timeout
        self._timeout_callback = timeout_callback
        self._initial_timeout = initial_timeout
        self._post_spawn_callback = post_spawn_callback
        self._forward_signal_override = forward_signal
        self._popen_kwargs = kwargs

    def _forward_signal(
        self, process: managed_process.ManagedProcess, signum: int
    ) -> None:
        sig_to_send = (
            self._forward_signal_override
            if self._forward_signal_override is not None
            else signum
        )
        sig_name = signal.Signals(signum).name
        target = (
            managed_process.ProcessTarget.GROUP
            if process.is_group_leader
            else managed_process.ProcessTarget.LEADER
        )

        if self._verbose:
            target_desc = (
                f"PGID {process.pgid}"
                if process.is_group_leader
                else f"PID {process.pid}"
            )
            send_name = signal.Signals(sig_to_send).name
            print(
                f"[signal_utils] Received {sig_name}. Child PID: {process.pid}, PGID: {process.pgid}, IsLeader: {process.is_group_leader}",
                file=sys.stderr,
            )
            print(
                f"[signal_utils] Forwarding {send_name} to {target_desc}...",
                file=sys.stderr,
            )

        process.send_signal(sig_to_send, target)
        if self._verbose and process.poll() is not None:
            print(
                f"[signal_utils] Received {sig_name}, but child process {process.pid} has already exited.",
                file=sys.stderr,
            )

    def run(self) -> int:
        """Starts the process and waits for it while forwarding signals.

        Installs signal handlers before spawning so signals arriving during
        spawn are buffered and forwarded immediately once the child exists.

        Returns:
            The return code of the process, converted to a shell-style positive
            status (128 + signum) if terminated by a signal.

        Raises:
            BuildInterruptedError: If a signal was received and forwarded.
        """
        managed_proc: managed_process.ManagedProcess | None = None
        received_signum = 0
        pending_signals: list[int] = []

        def handle_signal(signum: int, _frame: Any) -> None:
            nonlocal received_signum
            received_signum = signum
            if managed_proc is None:
                pending_signals.append(signum)
            else:
                self._forward_signal(managed_proc, signum)

        try:
            with scoped_signal_handlers(TERMINATION_SIGNALS, handle_signal):
                if received_signum != 0:
                    raise BuildInterruptedError(
                        128 + received_signum, received_signum
                    )
                managed_proc = managed_process.ManagedProcess.spawn(
                    self._command,
                    separate_pgrp=self._separate_pgrp,
                    **self._popen_kwargs,
                )
                if self._post_spawn_callback:
                    self._post_spawn_callback(managed_proc)
                if pending_signals:
                    for sig in pending_signals:
                        self._forward_signal(managed_proc, sig)
                    pending_signals.clear()
                return self._wait_for_process(managed_proc)
        finally:
            if received_signum != 0:
                # We determine the final return code here for the exception.
                # If the process exited via our signal, its rc will reflect that.
                final_rc = (
                    managed_proc.returncode
                    if managed_proc is not None
                    else None
                )
                if final_rc is None:
                    final_rc = 128 + received_signum
                elif final_rc < 0:
                    final_rc = 128 - final_rc
                raise BuildInterruptedError(final_rc, received_signum)

    def _wait_for_process(self, process: managed_process.ManagedProcess) -> int:
        """Waits for process termination, handling optional periodic timeouts."""
        first_timeout = (
            self._initial_timeout
            if self._initial_timeout is not None
            else self._timeout
        )
        if first_timeout is None:
            rc = process.wait()
            return 128 - rc if rc < 0 else rc

        start_time = time.monotonic()
        next_timeout = start_time + first_timeout
        while True:
            try:
                wait_timeout = max(0.0, next_timeout - time.monotonic())
                rc = process.wait(timeout=wait_timeout)
                return 128 - rc if rc < 0 else rc
            except subprocess.TimeoutExpired:
                elapsed = time.monotonic() - start_time
                if self._timeout_callback:
                    self._timeout_callback(process, elapsed)
                if self._timeout is not None and self._timeout > 0:
                    next_timeout += self._timeout
                    if next_timeout <= time.monotonic():
                        # This happens if the timeout handler takes longer than the
                        # next timeout interval, in which case we just reset the
                        # timeout.
                        next_timeout = time.monotonic() + self._timeout
                else:
                    next_timeout = float("inf")


def run_command(
    command: Sequence[str],
    *,
    separate_pgrp: bool = True,
    verbose: bool = False,
    **kwargs: Any,
) -> int:
    """One-shot function to run a command with signal management."""
    return SignalManagedProcess(
        command, separate_pgrp=separate_pgrp, verbose=verbose, **kwargs
    ).run()


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Wraps a command and relays signals to it."
    )
    parser.add_argument(
        "--verbose", action="store_true", help="Log signal details."
    )
    parser.add_argument("command", nargs="+", help="The command to run.")
    args = parser.parse_args(argv)

    try:
        return run_command(args.command, verbose=args.verbose)
    except BuildInterruptedError as e:
        # Return the carry-over exit code
        return e.return_code
    except KeyboardInterrupt:
        # Standard fallback for SIGINT if raised elsewhere
        return 130


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
