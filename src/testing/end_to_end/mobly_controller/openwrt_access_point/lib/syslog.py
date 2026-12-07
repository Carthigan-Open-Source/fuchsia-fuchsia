# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Helpers for reading syslog from an OpenWrt access point."""

import logging
import subprocess
import time

from libs.ssh import connection

_LOGGER = logging.getLogger(__name__)

_LOGREAD_MAX_ATTEMPTS = 3
_LOGREAD_RETRY_DELAY_SEC = 0.5
_LOGREAD_NUDGE_CMD = "logger 'openwrt_access_point: retrying logread'"


def _format_stderr(stderr: bytes | str | None) -> str:
    if isinstance(stderr, bytes):
        return stderr.decode("utf-8", errors="replace").strip()
    if stderr is None:
        return ""
    return stderr.strip()


def read_syslog(ssh: connection.SshConnection) -> str:
    """Reads the OpenWrt syslog buffer via `logread` with bounded retries.

    OpenWrt 25.12.5's ubox `logd`/`logread` can intermittently segfault when
    the ring buffer wraps (https://fxbug.dev/593564908). On a `CalledProcessError`,
    this helper logs a small marker to advance `logd`'s ring buffer past any
    stale wrap-boundary entry and retries up to `_LOGREAD_MAX_ATTEMPTS` times.

    Args:
        ssh: Active SSH connection to the OpenWrt AP.

    Returns:
        Decoded stdout from `logread`.
    """
    # TODO(https://fxbug.dev/593564908): Remove this retry/nudge workaround once
    # OpenWrt is bumped to 26.xx.
    for attempt in range(1, _LOGREAD_MAX_ATTEMPTS):
        try:
            return ssh.run("logread", log_output=False).stdout.decode(
                "utf-8", errors="replace"
            )
        except subprocess.CalledProcessError as e:
            _LOGGER.warning(
                "OpenWrt logread failed on attempt %d/%d (exit %d): %s; retrying.",
                attempt,
                _LOGREAD_MAX_ATTEMPTS,
                e.returncode,
                _format_stderr(e.stderr),
            )
            try:
                ssh.run(_LOGREAD_NUDGE_CMD)
            except subprocess.CalledProcessError as nudge_err:
                _LOGGER.warning(
                    "OpenWrt syslog retry nudge failed (exit %d): %s",
                    nudge_err.returncode,
                    _format_stderr(nudge_err.stderr),
                )
            time.sleep(_LOGREAD_RETRY_DELAY_SEC)

    return ssh.run("logread", log_output=False).stdout.decode(
        "utf-8", errors="replace"
    )
