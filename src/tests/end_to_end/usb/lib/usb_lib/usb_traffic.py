# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Pushes real data over the DUT's USB functions.

A control-plane ping (`ffx target echo`, `adb shell echo`) only proves that
EP0 and one small Bulk transfer work. These helpers move megabytes over CDC
(via SSH) and ADB (push and pull), so that a wedged Bulk endpoint or a stale
TRB ring fails loudly.
"""

import asyncio
import concurrent.futures
import contextlib
import datetime
import logging
import os
import subprocess
import tempfile
import typing
from typing import Any

import fuchsia_async_extension
from honeydew import errors as honeydew_errors
from honeydew.transports.ffx import types as ffx_types
from honeydew.typing import custom_types
from honeydew.utils import deadline as honeydew_deadline
from mobly import asserts

from . import cdc_ssh

_LOGGER = logging.getLogger(__name__)

# Timeout of every traffic command. A stuck endpoint fails rather than hangs.
DEFAULT_COMMAND_TIMEOUT_SEC = 60.0
DEFAULT_TRANSFER_SIZE_BYTES = 5 * 1024 * 1024

# `/tmp` is an in-memory tmpfs, so ADB transfers don't hit flash storage.
_ADB_REMOTE_PATH = "/tmp/usb_traffic_check.bin"
_ADB_ECHO_TOKEN = "usb_traffic_check"
_DISCOVERY_BRIDGE_GRACE_SEC = 1.0


def _discover_cdc_endpoint_sync(
    dut: Any,
    *,
    deadline: honeydew_deadline.Deadline,
    serial: str | None = None,
    ffx_cfg: Any = None,
) -> cdc_ssh.CdcEndpoint:
    """Bridge `cdc_ssh.discover_cdc_endpoint` onto `fuchsia_async_extension`."""
    try:
        running_loop = asyncio.get_running_loop()
    except RuntimeError:
        running_loop = None
    if running_loop is not None:
        raise RuntimeError(
            "check_cdc_traffic cannot be called synchronously from a running "
            "event loop thread; run it via asyncio.to_thread or await "
            "cdc_ssh.discover_cdc_endpoint directly."
        )

    loop = fuchsia_async_extension.get_loop()
    discover_kwargs: dict[str, Any] = {"deadline": deadline}
    if serial is not None:
        discover_kwargs["serial"] = serial
    if ffx_cfg is not None:
        discover_kwargs["ffx_cfg"] = ffx_cfg
    coro = cdc_ssh.discover_cdc_endpoint(dut, **discover_kwargs)
    if loop.is_running():
        remaining = deadline.remaining_seconds()
        wait_timeout = (
            max(0.0, remaining) + _DISCOVERY_BRIDGE_GRACE_SEC
            if remaining is not None
            else None
        )
        future = asyncio.run_coroutine_threadsafe(coro, loop)
        try:
            return future.result(timeout=wait_timeout)
        except concurrent.futures.TimeoutError as err:
            future.cancel()
            raise TimeoutError(
                "Timed out waiting for CDC endpoint discovery on async loop"
            ) from err

    task = loop.create_task(coro)
    try:
        return loop.run_until_complete(task)
    except BaseException:
        if not task.done():
            task.cancel()
            with contextlib.suppress(BaseException):
                loop.run_until_complete(task)
        raise


def check_cdc_traffic(
    dut: Any,
    *,
    size_bytes: int = DEFAULT_TRANSFER_SIZE_BYTES,
    timeout_sec: float = DEFAULT_COMMAND_TIMEOUT_SEC,
    phase: str = "",
    serial: str | None = None,
    ffx_cfg: Any = None,
) -> None:
    """Pulls `size_bytes` from the DUT over SSH, i.e. CDC.

    DWC3 endpoints are directional (even = OUT, odd = IN) and CDC's Interrupt
    endpoint is IN, so only Bulk IN endpoints can be reassigned from
    Interrupt; the SSH request exercises Bulk OUT.

    When `dut.ffx` is marked unavailable or `dut.ffx.get_target_address()` is a
    `custom_types.UsbAddress`, FFX routes over VSOCK (or is disabled), so this
    helper targets the CDC Ethernet IPv6 link-local interface directly via
    `cdc_ssh`.

    Args:
        dut: Honeydew device object.
        size_bytes: Exact byte payload size to pull from the DUT (at least 2).
        timeout_sec: Total budget in seconds across discovery and SSH pull.
        phase: Optional label prefix for assertions and logs.
        serial: Optional DUT USB serial number for host-side CDC discovery.
        ffx_cfg: Optional pre-captured `FfxConfigData` for use when `dut.ffx`
            is marked unavailable.

    Raises:
        ValueError: `size_bytes` is less than 2.
        mobly.signals.TestFailure: Fewer bytes than asked for came back.
        honeydew.errors.HoneydewError: The FFX SSH command failed or timed out.
        RuntimeError: CDC endpoint discovery failed, direct CDC SSH failed or
            timed out, or this helper was called synchronously on a running
            event loop thread.
        TimeoutError: Discovery or SSH transfer exceeded `timeout_sec`.
    """
    if size_bytes < 2:
        raise ValueError(f"size_bytes must be at least 2, got {size_bytes}")
    deadline = honeydew_deadline.Deadline.from_timeout(
        datetime.timedelta(seconds=timeout_sec)
    )
    prefix = f"[{phase}] " if phase else ""
    remote_cmd = f'printf "X%{size_bytes - 2}sX" ""'
    use_direct_cdc = not getattr(dut.ffx, "is_available", True) or isinstance(
        dut.ffx.get_target_address(), custom_types.UsbAddress
    )
    if use_direct_cdc:
        endpoint = _discover_cdc_endpoint_sync(
            dut, deadline=deadline, serial=serial, ffx_cfg=ffx_cfg
        )
        ssh_key_paths = (
            cdc_ssh.resolve_ssh_key_paths(dut, ffx_cfg=ffx_cfg)
            if ffx_cfg is not None
            else cdc_ssh.resolve_ssh_key_paths(dut)
        )
        ssh_auth_sock = (
            cdc_ssh.resolve_ssh_auth_sock(dut, ffx_cfg=ffx_cfg)
            if ffx_cfg is not None
            else cdc_ssh.resolve_ssh_auth_sock(dut)
        )
        remaining = deadline.remaining_seconds()
        if remaining is None or remaining <= 0:
            raise TimeoutError(
                f"Timed out after {timeout_sec}s before CDC SSH transfer"
            )
        try:
            completed = cdc_ssh.run_cdc_ssh_cmd(
                endpoint,
                remote_cmd,
                ssh_key_paths=ssh_key_paths,
                ssh_auth_sock=ssh_auth_sock,
                timeout_sec=remaining,
                text=True,
                check=True,
            )
        except subprocess.SubprocessError as err:
            raise RuntimeError(
                f"{prefix}Direct CDC SSH command failed: "
                f"{cdc_ssh.format_ssh_error(err)}"
            ) from err
        output = completed.stdout
    else:
        remaining = deadline.remaining_seconds()
        if remaining is None or remaining <= 0:
            raise TimeoutError(
                f"Timed out after {timeout_sec}s before FFX SSH transfer"
            )
        output = dut.ffx.run(
            ["target", "ssh", remote_cmd],
            timeout=remaining,
            log_output=False,
            machine=ffx_types.MachineFormat.RAW,
            disable_controlmaster=True,
        )
    asserts.assert_equal(
        len(output), size_bytes, f"{prefix}CDC bytes pulled over SSH"
    )
    _LOGGER.info("%sPulled %d bytes over CDC", prefix, size_bytes)


def check_adb_traffic(
    dut: Any,
    *,
    size_bytes: int = DEFAULT_TRANSFER_SIZE_BYTES,
    timeout_sec: float = DEFAULT_COMMAND_TIMEOUT_SEC,
    phase: str = "",
) -> None:
    """Round-trips `size_bytes` of random data over ADB.

    Pushes a random payload, pulls it back, and compares every byte, so that
    data corruption on either Bulk direction fails and not only a hang.

    Raises:
        mobly.signals.TestFailure: The echo or the pulled data is wrong.
        honeydew.errors.HoneydewError: An ADB command failed or timed out.
    """
    prefix = f"[{phase}] " if phase else ""

    def adb(*args: str) -> str:
        return typing.cast(
            str, dut.adb.run(list(args), timeout=timeout_sec, attempts=1)
        )

    output = adb("shell", "echo", _ADB_ECHO_TOKEN)
    asserts.assert_in(_ADB_ECHO_TOKEN, output, f"{prefix}adb shell echo")
    payload = os.urandom(size_bytes)
    with tempfile.TemporaryDirectory() as tmp:
        sent = os.path.join(tmp, "sent.bin")
        received = os.path.join(tmp, "received.bin")
        with open(sent, "wb") as sent_file:
            sent_file.write(payload)
        try:
            adb("push", "-Z", sent, _ADB_REMOTE_PATH)
            adb("pull", "-Z", _ADB_REMOTE_PATH, received)
        finally:
            with contextlib.suppress(honeydew_errors.HoneydewError):
                adb("shell", "rm", "-f", _ADB_REMOTE_PATH)
        with open(received, "rb") as received_file:
            data = received_file.read()
        asserts.assert_equal(
            len(data), len(payload), f"{prefix}Pulled file size mismatch"
        )
        asserts.assert_true(
            data == payload, f"{prefix}The pulled file contents differ"
        )
    _LOGGER.info("%sRound-tripped %d bytes over ADB", prefix, size_bytes)
