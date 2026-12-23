# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Provides methods for Host-(Fuchsia)Target interactions via ADB."""

import atexit
import contextlib
import glob
import logging
import math
import os
import shlex
import shutil
import socket
import stat
import tarfile
import tempfile
import threading
import time
import types
from collections.abc import Callable
from importlib import resources
from pathlib import Path
from typing import Literal

from honeydew import errors
from honeydew.affordances.usb import usb as usb_affordance
from honeydew.transports import transport
from honeydew.transports.adb import errors as adb_errors
from honeydew.transports.adb.adb_server import (
    AdbServer,
)
from honeydew.transports.adb.adb_server import is_tcp_serial as is_tcp_serial
from honeydew.transports.ffx import ffx
from honeydew.utils import common, host_shell
from honeydew.utils.deadline import (
    deadline_from_timeout,
    step_timeout,
)

_ADB_PATH_ENV_VAR = "HONEYDEW_ADB_OVERRIDE"

# Default timeout for `check_connection()` and `on_device_boot()` (per
# attempt), and total budget for `restart_server()`.
DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS = 30.0

# `check_connection(..., wait_for_android_ready=True)` polls Android's
# readiness with ADB commands limited to this timeout, at this interval.
_ANDROID_READY_CMD_TIMEOUT_SECS: float = 10.0
_ANDROID_READY_POLL_INTERVAL_SECS: float = 1.0

_DEFAULT_TCP_CONNECT_TIMEOUT_SECS: float = 10.0
_TCP_CONNECT_POLL_INTERVAL_SECS: float = 1.0
_TCP_RECONNECT_TIMEOUT_SECS: float = 30.0

_DEFAULT_RUN_ATTEMPTS: int = 3

_COLLECT_ADB_DEVICES_TIMEOUT_SECS: float = 2.0
_CACHE_ADBD_PID_TIMEOUT_SECS = 10.0

# Timeout and retry delay for querying adbd's UID in `Adb.verify_root()`. The
# single retry absorbs a transient connection drop (matches Mobly's
# `is_adb_root`).
_ROOT_CHECK_TIMEOUT_SECS: float = 10.0
_ROOT_CHECK_RETRY_DELAY_SECS: float = 0.2

# Retry policy for the `adb root` and `adb unroot` commands themselves. adbd
# acknowledges the request and immediately restarts, which can close the
# connection before the host reads the reply ("adb: unable to connect for root:
# closed"). The number of attempts is the `attempts` argument (the instance's
# default, 3, matches Mobly's `AdbProxy.root()`), and so is the per-attempt
# timeout. The backoff (2s, then 4s) is shorter than Mobly's 10s so that
# root/unroot fits common 30s timeouts, while still giving USB time to
# re-enumerate.
_ROOT_CMD_ATTEMPT_TIMEOUT_SECS: float = 5.0
_ROOT_CMD_INITIAL_RETRY_DELAY_SECS: float = 2.0

# Serializes `adb forward` and `adb reverse` calls across all Adb instances in
# this process. The ADB server has known concurrency issues when it creates or
# removes socket bindings from several threads at once (matches Mobly's
# `ADB_PORT_LOCK`).
_ADB_PORT_LOCK: threading.Lock = threading.Lock()

_LOGGER: logging.Logger = logging.getLogger(__name__)


def _extract_keys_tar(
    tar_path: str | Path,
) -> tempfile.TemporaryDirectory[str]:
    """Extracts an ADB vendor keys tarball into a new temporary directory."""
    temp_dir = tempfile.TemporaryDirectory()
    try:
        target_dir = Path(temp_dir.name).resolve()
        with tarfile.open(tar_path, "r") as tar:
            for member in tar.getmembers():
                if member.issym() or member.islnk():
                    raise adb_errors.AdbError(
                        f"Symbolic or hard links are not allowed in key tar: {member.name}"
                    )
                member_path = target_dir.joinpath(member.name).resolve()
                try:
                    member_path.relative_to(target_dir)
                except ValueError:
                    raise adb_errors.AdbError(
                        f"Unsafe member in tar file: {member.name}"
                    )
            if hasattr(tarfile, "data_filter"):
                tar.extractall(path=temp_dir.name, filter="data")
            else:
                tar.extractall(path=temp_dir.name)
        _LOGGER.info(
            "Extracted adb keys from tarball to %s",
            temp_dir.name,
        )
        return temp_dir
    except Exception:
        temp_dir.cleanup()
        raise


def _get_bundled_keys_tar() -> tempfile.TemporaryDirectory[str] | None:
    """Extracts bundled adb_keys.tar from honeydew.data if present."""
    try:
        # A py_data_package() subpackage, which Pyrefly doesn't see.
        import honeydew.data as data  # pyrefly: ignore[missing-import]

        with resources.as_file(
            resources.files(data).joinpath("adb_keys.tar")
        ) as f:
            if f.exists():
                _LOGGER.info("Using ADB vendor keys path: %s", f)
                return _extract_keys_tar(f)
    except (ImportError, FileNotFoundError, AttributeError, TypeError):
        pass
    return None


def _resolve_vendor_keys_path(
    vendor_keys_path: str | None = None,
) -> tuple[str | None, tempfile.TemporaryDirectory[str] | None]:
    """Resolves the vendor keys path, extracting tar archives if needed.

    Checks in order:
    1. Explicit `vendor_keys_path` argument (directory or `.tar` file).
    2. `ADB_VENDOR_KEYS` environment variable (directory or `.tar` file).
    3. Bundled Python data resource (`honeydew.data/adb_keys.tar`), which is
       packaged at build time from the `honeydew_adb_keys_dir` GN build arg
       (defaults to `//third_party/android/platform/vendor/google/security/adb`
       if present, or can be overridden via
       `fx set ... --args='honeydew_adb_keys_dir="//path/to/keys"'`).

    If the resolved path is a `.tar` archive and exists, extracts it to a
    temporary directory.

    Returns:
        A tuple of (resolved_path, temp_directory_object).
    """
    temp_dir: tempfile.TemporaryDirectory[str] | None = None

    if vendor_keys_path is None:
        vendor_keys_path = os.environ.get("ADB_VENDOR_KEYS")

    if vendor_keys_path:
        if os.path.exists(vendor_keys_path):
            _LOGGER.info("Using ADB vendor keys path: %s", vendor_keys_path)
            if vendor_keys_path.endswith(".tar"):
                temp_dir = _extract_keys_tar(vendor_keys_path)
                vendor_keys_path = temp_dir.name
        else:
            _LOGGER.warning(
                "ADB vendor keys path %s does not exist; falling back to bundled keys.",
                vendor_keys_path,
            )
            vendor_keys_path = None

    if not vendor_keys_path:
        temp_dir = _get_bundled_keys_tar()
        if temp_dir:
            vendor_keys_path = temp_dir.name

    return vendor_keys_path, temp_dir


def _get_adb_binary() -> str:
    """Returns the path to the `adb` binary.

    Prefers resolving from environment variable `HONEYDEW_ADB_OVERRIDE` if
    provided; otherwise, extract from Python resource, set permissions to
    executable, and store on disk. If running outside the build system without
    data resources, falls back to `PATH`.

    Returns:
        Absolute path to `adb` binary.

    Raises:
        adb_errors.AdbInitializationError: If ADB binary is not found.
    """

    bin_path: str | None = os.getenv(_ADB_PATH_ENV_VAR)
    if bin_path is not None:
        return bin_path

    try:
        # A py_data_package() subpackage, which Pyrefly doesn't see.
        import honeydew.data as data  # pyrefly: ignore[missing-import]

        bin_fd = tempfile.NamedTemporaryFile(suffix="adb", delete=False)
        bin_path = bin_fd.name
        bin_fd.close()
        with resources.as_file(resources.files(data).joinpath("adb")) as f:
            shutil.copy2(f, bin_path)
            os.chmod(bin_path, os.stat(bin_path).st_mode | stat.S_IEXEC)
        atexit.register(os.unlink, bin_path)
        return bin_path
    except (ImportError, FileNotFoundError, AttributeError, TypeError):
        pass

    bin_path = shutil.which("adb")
    if bin_path is not None:
        return bin_path

    raise adb_errors.AdbInitializationError(
        "ADB binary was not found in Python data resources, in PATH, or via "
        f"`{_ADB_PATH_ENV_VAR}`."
    )


def _find_usb_device_path(target_serial: str | None = None) -> str | None:
    """Finds the sysfs device path for the given serial (or Google VID)."""
    for dev_path in glob.glob("/sys/bus/usb/devices/*"):
        try:
            if target_serial:
                serial_file = os.path.join(dev_path, "serial")
                if not os.path.exists(serial_file):
                    continue
                with open(serial_file, encoding="utf-8") as f:
                    ser = f.read().strip()
                if ser == target_serial:
                    return dev_path
            else:
                vendor_file = os.path.join(dev_path, "idVendor")
                if not os.path.exists(vendor_file):
                    continue
                with open(vendor_file, encoding="utf-8") as f:
                    vid = f.read().strip()
                if vid == "18d1":
                    return dev_path
        except OSError:
            pass
    return None


def _has_adb_interface(dev_path: str) -> bool:
    """Checks if the given sysfs USB device path exposes an ADB interface."""
    for intf_path in glob.glob(os.path.join(dev_path, "*:*.*/bInterfaceClass")):
        intf_dir = os.path.dirname(intf_path)
        try:
            with open(
                os.path.join(intf_dir, "bInterfaceClass"), encoding="utf-8"
            ) as f:
                cls = f.read().strip()
            with open(
                os.path.join(intf_dir, "bInterfaceSubClass"),
                encoding="utf-8",
            ) as f:
                subcls = f.read().strip()
            with open(
                os.path.join(intf_dir, "bInterfaceProtocol"),
                encoding="utf-8",
            ) as f:
                proto = f.read().strip()

            if cls == "ff" and subcls == "42" and proto == "01":
                return True
        except OSError:
            pass
    return False


def _check_adb_sysfs(target_serial: str | None = None) -> bool:
    """Checks sysfs to see if there is an ADB interface for the given serial."""
    dev_path = _find_usb_device_path(target_serial)
    if dev_path:
        return _has_adb_interface(dev_path)
    return False


def _parse_is_root_uid(device_name: str, output: str) -> bool:
    # The output also contains stderr, e.g. adb daemon startup messages, so
    # only parse the last line.
    lines = output.strip().splitlines()
    try:
        return int(lines[-1] if lines else "") == 0
    except ValueError as err:
        raise adb_errors.AdbCommandError(
            f"Unexpected `id -u` output on {device_name}: {output!r}"
        ) from err


class _AdbRootContextManager(
    contextlib.AbstractContextManager[None],
    contextlib.AbstractAsyncContextManager[None],
):
    """Context manager for temporarily enabling root privileges via ADB."""

    def __init__(
        self,
        adb_transport: Adb,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        self._adb: Adb = adb_transport
        self._timeout: float | None = timeout
        self._attempts: int = (
            adb_transport._attempts if attempts is None else attempts
        )

    def __enter__(self) -> None:
        with self._adb._root_lock:
            if self._adb._root_ref_count == 0:
                start_time: float = time.time()
                # Query the device directly; `_is_root` is only a best-effort
                # cache and can be stale if adbd restarted without root.
                try:
                    self._adb._rooted_by_context = not self._adb.verify_root(
                        timeout=self._timeout
                    )
                except adb_errors.AdbUnauthorizedError:
                    raise
                except adb_errors.AdbCommandError as err:
                    if self._attempts <= 1:
                        raise
                    _LOGGER.debug(
                        "Failed to verify root state on %s in `use_adb_root`, "
                        "falling through to `root()`: %s",
                        self._adb._device_name,
                        err,
                    )
                    self._adb._rooted_by_context = True
                if self._adb._rooted_by_context:
                    self._adb.root(
                        timeout=self._adb._get_remaining_timeout(
                            start_time=start_time,
                            timeout=self._timeout,
                            operation="use_adb_root",
                        ),
                        attempts=self._attempts,
                    )
            self._adb._root_ref_count += 1

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: types.TracebackType | None,
    ) -> None:
        with self._adb._root_lock:
            self._adb._root_ref_count -= 1
            if self._adb._root_ref_count == 0:
                if self._adb._rooted_by_context:
                    self._adb._rooted_by_context = False
                    self._adb.unroot(
                        timeout=self._timeout, attempts=self._attempts
                    )

    async def __aenter__(self) -> None:
        self.__enter__()

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: types.TracebackType | None,
    ) -> None:
        self.__exit__(exc_type, exc_val, exc_tb)


class Adb(transport.Transport):
    """Provides methods for Host-(Fuchsia)Target interactions via ADB.

    Note: The USB detection logic (`verify_supported()`) relies on Linux-specific
    sysfs (`/sys/bus/usb/devices/*`) and is only supported on Linux hosts.

    Args:
        device_name: Fuchsia device name.
        serial_number: Target device serial number.
        ffx_transport: FFX transport instance used to restart wedged
            device-side adbd processes during recovery.
        run_isolated_server: Whether to run an isolated ADB server.
        output_dir: Directory where ADB server logs should be stored.
        vendor_keys_path: Path to custom vendor keys.
        attempts: Default maximum number of attempts for ADB commands.
            Defaults to 3.
        usb: Optional USB affordance object to notify before and after USB
            disconnects triggered by ADB operations (such as `adb root`,
            `adb unroot`, and `_recover_adb_server()`).
        adb_trace: Value for the isolated ADB server's `ADB_TRACE` env var.
            Defaults to "all"; pass "" or "off" to disable ADB server tracing.

    Raises:
        AdbTimeoutError: If `DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS` expires
            while starting the isolated ADB server.
        NotSupportedError: If ADB transport is not supported on the device.
        AdbInitializationError: If ADB binary is not found or isolated ADB server fails to start.
        AdbConnectionError: If ADB fails to connect to the device.
    """

    def __init__(
        self,
        device_name: str,
        serial_number: str,
        ffx_transport: ffx.FFX,
        run_isolated_server: bool = True,
        output_dir: Path | str | None = None,
        vendor_keys_path: str | None = None,
        attempts: int = _DEFAULT_RUN_ATTEMPTS,
        usb: usb_affordance.USB | None = None,
        adb_trace: str = "all",
    ) -> None:
        self._device_name: str = device_name
        self._serial_number: str = serial_number
        self._ffx: ffx.FFX = ffx_transport
        self._usb: usb_affordance.USB | None = usb
        self._run_isolated_server: bool = run_isolated_server
        self._output_dir: Path | None = Path(output_dir) if output_dir else None
        if self._run_isolated_server and self._output_dir is None:
            _LOGGER.warning(
                "No output_dir provided for %s; isolated ADB server logs will be written to a temporary directory.",
                self._device_name,
            )
        self._attempts: int = attempts
        self._adb_trace: str = adb_trace
        (
            self._vendor_keys_path,
            self._temp_vendor_keys_dir,
        ) = _resolve_vendor_keys_path(vendor_keys_path)
        self._adb_server: AdbServer | None = None
        self._is_root: bool = False
        self._cached_adbd_pid: str | None = None
        self._last_tcp_connect_error: str | None = None
        self._last_ready_error: adb_errors.AdbError | None = None
        self._root_lock: threading.Lock = threading.Lock()
        self._root_ref_count: int = 0
        self._rooted_by_context: bool = False
        # Tracks whether `_recover_adb_server()` is currently running so that
        # `check_connection()` (invoked via `self._usb.after_connect()` ->
        # `AndroidDevice.health_check()`) only makes a single `wait-for-device`
        # attempt instead of recursively re-entering `_recover_adb_server()`.
        self._is_recovering: bool = False

        try:
            self.verify_supported()

            self._adb_binary: str = _get_adb_binary()

            deadline = deadline_from_timeout(
                DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS
            )
            if self._run_isolated_server:
                try:
                    _LOGGER.info(
                        "Starting isolated ADB server for %s", self._device_name
                    )
                    self._adb_server = AdbServer(
                        adb_binary_path=self._adb_binary,
                        serial_id=self._serial_number,
                        output_dir=self._output_dir,
                        vendor_keys_path=self._vendor_keys_path,
                        adb_trace=self._adb_trace,
                    )
                    self._adb_server.start(
                        timeout=DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS
                    )
                except adb_errors.AdbTimeoutError:
                    raise
                except errors.HoneydewError as err:
                    raise adb_errors.AdbInitializationError(
                        f"Failed to start isolated ADB server for {self._device_name}: {err}"
                    ) from err
                check_timeout = step_timeout(
                    deadline,
                    message=(
                        f"Timed out after "
                        f"{DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS}s starting "
                        f"isolated ADB server for {self._device_name}"
                    ),
                    exception_type=adb_errors.AdbTimeoutError,
                )
            else:
                check_timeout = DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS

            # For TCP targets, `check_connection()` invokes `_connect_tcp()`
            # before running `wait-for-device` (both during `__init__` and
            # after device reboots in `on_device_boot()`). Android may still
            # be booting, so only check that ADB connects.
            self.check_connection(timeout=check_timeout)
            # Cache the remote adbd PID upon initial connection so FFX can kill
            # a wedged adbd out-of-band if ADB later becomes unresponsive.
            self._cache_adbd_pid(timeout=deadline.remaining_seconds())
            atexit.register(self.close)
        except BaseException:
            self.close()
            raise

    @property
    def serial_number(self) -> str:
        """Returns the target device's ADB serial number.

        Returns:
            The target device's ADB serial number or TCP `<host>:<port>` address.
        """
        return self._serial_number

    @property
    def binary_path(self) -> str:
        """Returns the path to the host ADB binary.

        Returns:
            Absolute path to the host `adb` binary.
        """
        return self._adb_binary

    @property
    def server_host_port(self) -> tuple[str, int] | None:
        """Returns the isolated ADB server (host, port) tuple, or None.

        Returns:
            A `(host, port)` tuple for the isolated ADB server if running, or
            None if no isolated server is configured.
        """
        if self._adb_server is None:
            return None
        return (self._adb_server.host(), self._adb_server.port())

    @property
    def attempts(self) -> int:
        """Returns the maximum number of attempts for ADB commands.

        Returns:
            The maximum number of attempts for ADB commands.
        """
        return self._attempts

    def restart_server(
        self,
        timeout: float | None = DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS,
    ) -> None:
        """Restarts the isolated host ADB server, if one is running.

        Use this when the host ADB server holds a stale USB handle to the
        device, e.g. after an in-place USB port reset (`USBDEVFS_RESET`) that
        keeps the device number. Unlike the internal recovery path, this does
        not restart adbd on the device. The restart is intentional, so it does
        not count toward the server's crash restart limit.

        After the restart, re-establishes the ADB connection and re-caches the
        remote adbd PID, as `__init__()` does.

        While ADB is idle, the restart doesn't reset the device's USB stack.
        But if bulk data is in flight, usb-adb-function resets it to flush the
        partial packets, so the USB affordance is notified before and after,
        as `root()` and `unroot()` do.

        Does nothing if no isolated ADB server is configured.

        Must be called from the main thread: `after_connect()` runs the device
        health check, which uses SIGALRM.

        Args:
            timeout: Maximum time in seconds budgeted across restarting the
                server, reconnecting in `check_connection()`, and best-effort
                remote adbd PID caching (capped at
                `_CACHE_ADBD_PID_TIMEOUT_SECS`). Defaults to
                `DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS`. If None or positive
                infinity, no time limit is applied. Must be positive and not
                NaN. Note that `usb.before_disconnect()` and
                `usb.after_connect()` are not individually bounded by this
                timeout.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbTimeoutError: If the timeout budget expires before reconnecting.
            AdbServerError: If the restarted server fails to become ready.
            AdbUnauthorizedError: If the device is unauthorized for ADB
                connections after the restart.
            AdbConnectionError: If ADB fails to reconnect to the device after
                the restart.
            UsbError: If re-establishing the device connection fails after
                the restart.
        """
        deadline = deadline_from_timeout(timeout)
        if self._adb_server is None:
            _LOGGER.info(
                "No isolated ADB server was started for %s during "
                "initialization (run_isolated_server=False), so there is "
                "nothing to restart.",
                self._device_name,
            )
            return
        _LOGGER.info("Restarting isolated ADB server for %s", self._device_name)
        if self._usb is not None:
            self._usb.before_disconnect()
        self._adb_server.reset_restart_count()
        restart_timeout = step_timeout(
            deadline,
            message=(
                f"Timed out after {timeout}s before restarting isolated ADB "
                f"server for {self._device_name}"
            ),
            exception_type=adb_errors.AdbTimeoutError,
        )
        self._adb_server.restart(timeout=restart_timeout)
        remaining_timeout = step_timeout(
            deadline,
            message=(
                f"Timed out after {timeout}s restarting isolated ADB "
                f"server for {self._device_name}"
            ),
            exception_type=adb_errors.AdbTimeoutError,
        )
        # Same as `__init__()`: for TCP targets, `check_connection()` also
        # reconnects over TCP before running `wait-for-device`. A single
        # attempt, since a retry in `run()` would call `_recover_adb_server()`,
        # which restarts adbd on the device.
        self.check_connection(timeout=remaining_timeout, attempts=1)
        # Re-cache the remote adbd PID so FFX can still kill a wedged adbd
        # out-of-band if ADB later becomes unresponsive.
        self._cache_adbd_pid(timeout=deadline.remaining_seconds())
        # Re-open the other host transports in case the USB stack was reset.
        # Only done on success so a failure here never masks a restart error.
        if self._usb is not None:
            self._usb.after_connect()

    @transport.allow_when_unavailable
    def on_device_boot(
        self,
        timeout: float | None = DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS,
    ) -> None:
        """Takes actions after the Fuchsia device reboots.

        Resets cached root state (since Starnix restarts adbd as the shell user
        on boot), verifies the ADB connection is back online, and caches the PID
        of the newly spawned remote adbd process.

        Args:
            timeout: Maximum time in seconds to wait for each connection
                attempt in `check_connection()`. Defaults to
                `DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS`. If None or positive
                infinity, no time limit is applied. Must be positive and not
                NaN. Best-effort caching of the remote adbd PID is capped
                separately at `min(timeout, _CACHE_ADBD_PID_TIMEOUT_SECS)` (or
                `_CACHE_ADBD_PID_TIMEOUT_SECS` when `timeout` is None or
                positive infinity).

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbUnauthorizedError: If the device is unauthorized for ADB
                connections.
            AdbConnectionError: If ADB fails to reconnect to the device.
        """
        resolved_timeout = common.validate_timeout_arg(timeout=timeout)
        with self._root_lock:
            self._is_root = False
            self._rooted_by_context = False
            self._root_ref_count = 0
            self._cached_adbd_pid = None
        if not self.is_available:
            _LOGGER.info(
                "ADB is marked unavailable on %s, so skipping post-boot ADB connection check.",
                self._device_name,
            )
            return
        # Android is still booting, so only check that ADB connects.
        self.check_connection(timeout=resolved_timeout)
        # A device reboot spawns a fresh adbd process in Starnix with a new PID;
        # update the cached PID so FFX can kill it if ADB later wedges.
        self._cache_adbd_pid(timeout=resolved_timeout)

    def _build_adb_cmd(
        self, cmd: list[str], include_serial: bool = True
    ) -> list[str]:
        """Constructs the full ADB command line list."""
        adb_cmd = [self._adb_binary]
        if self._adb_server:
            adb_cmd.extend(
                [
                    "-H",
                    self._adb_server.host(),
                    "-P",
                    str(self._adb_server.port()),
                ]
            )
        if include_serial:
            adb_cmd.extend(["-s", self._serial_number])
        adb_cmd.extend(cmd)
        return adb_cmd

    def _get_command_env(self) -> dict[str, str] | None:
        """Returns the subprocess environment dictionary for ADB commands."""
        env: dict[str, str] | None = None
        if self._vendor_keys_path:
            env = os.environ.copy()
            env["ADB_VENDOR_KEYS"] = self._vendor_keys_path
        elif "ADB_VENDOR_KEYS" in os.environ:
            env = os.environ.copy()
            env.pop("ADB_VENDOR_KEYS", None)
        return env

    def _cache_adbd_pid(
        self, timeout: float | None = _CACHE_ADBD_PID_TIMEOUT_SECS
    ) -> None:
        """Caches the PID of the remote adbd process on the device."""
        cmd_timeout = (
            _CACHE_ADBD_PID_TIMEOUT_SECS
            if timeout is None or math.isnan(timeout)
            else min(timeout, _CACHE_ADBD_PID_TIMEOUT_SECS)
        )
        if cmd_timeout <= 0:
            _LOGGER.debug(
                "Skipping best-effort remote adbd PID cache for %s "
                "(remaining timeout=%.3fs).",
                self._device_name,
                cmd_timeout,
            )
            return
        try:
            output = host_shell.run(
                cmd=self._build_adb_cmd(
                    ["shell", "pidof", "adbd"], include_serial=True
                ),
                capture_output=True,
                capture_error_in_output=True,
                timeout=cmd_timeout,
                env=self._get_command_env(),
            )
            pid = (output or "").strip()
            if pid and pid.isdigit():
                self._cached_adbd_pid = pid
                _LOGGER.debug(
                    "Cached remote adbd PID for %s: %s",
                    self._device_name,
                    self._cached_adbd_pid,
                )
        except errors.HoneydewError as err:
            _LOGGER.debug(
                "Failed to cache remote adbd PID for %s: %s",
                self._device_name,
                err,
            )

    def _restart_adbd(self) -> None:
        """Kills the cached remote adbd process on the device via FFX."""
        if not self._cached_adbd_pid:
            _LOGGER.debug(
                "Not restarting remote adbd on %s (cached_adbd_pid is None).",
                self._device_name,
            )
            return
        _LOGGER.warning(
            "Restarting remote adbd on %s (pid=%s) via FFX...",
            self._device_name,
            self._cached_adbd_pid,
        )
        try:
            self._ffx.run(
                ["starnix", "kill", "-p", self._cached_adbd_pid, "-s", "9"],
                timeout=10.0,
            )
        except errors.HoneydewError as err:
            _LOGGER.warning(
                "Failed to kill remote adbd (pid=%s) on %s via FFX: %s",
                self._cached_adbd_pid,
                self._device_name,
                err,
            )
        finally:
            self._cached_adbd_pid = None

    def _connect_tcp_once(
        self, timeout: float | None = _DEFAULT_TCP_CONNECT_TIMEOUT_SECS
    ) -> bool:
        """Runs a single `adb connect <serial>` command for a TCP target.

        Args:
            timeout: Timeout in seconds for the `adb connect` command.

        Returns:
            True if the TCP connection was established, False otherwise.

        Raises:
            adb_errors.AdbUnauthorizedError: If the device is unauthorized for
                ADB connections.
        """
        cmd = self._build_adb_cmd(
            ["connect", self._serial_number], include_serial=False
        )
        try:
            output = (
                host_shell.run(
                    cmd=cmd,
                    capture_output=True,
                    capture_error_in_output=True,
                    timeout=timeout,
                    env=self._get_command_env(),
                )
                or ""
            )
        except errors.HoneydewError as err:
            err_msg = str(err).strip()
            err_msg_lower = err_msg.lower()
            if (
                "unauthorized" in err_msg_lower
                or "failed to authenticate" in err_msg_lower
            ):
                raise adb_errors.AdbUnauthorizedError(
                    f"Device '{self._device_name}' ({self._serial_number}) is unauthorized. "
                    "Ensure valid ADB vendor keys are bundled or configured via "
                    f"vendor_keys_path / ADB_VENDOR_KEYS. Original error: {err}"
                ) from err
            self._last_tcp_connect_error = err_msg
            _LOGGER.warning(
                "`adb connect %s` failed for %s: %s",
                self._serial_number,
                self._device_name,
                err_msg,
            )
            return False

        output_lower = output.lower()
        if (
            "unauthorized" in output_lower
            or "failed to authenticate" in output_lower
        ):
            raise adb_errors.AdbUnauthorizedError(
                f"Device '{self._device_name}' ({self._serial_number}) is unauthorized. "
                "Ensure valid ADB vendor keys are bundled or configured via "
                f"vendor_keys_path / ADB_VENDOR_KEYS. Output: {output.strip()}"
            )
        if "connected to" in output_lower:
            self._last_tcp_connect_error = None
            return True

        err_msg = output.strip()
        self._last_tcp_connect_error = err_msg
        _LOGGER.warning(
            "`adb connect %s` did not connect for %s: %s",
            self._serial_number,
            self._device_name,
            err_msg,
        )
        return False

    def _connect_tcp(
        self,
        timeout: float | None = _DEFAULT_TCP_CONNECT_TIMEOUT_SECS,
        poll_interval: float = _TCP_CONNECT_POLL_INTERVAL_SECS,
    ) -> None:
        """Connects the host ADB server to a TCP target (`adb connect <serial>`).

        Args:
            timeout: Maximum time in seconds to wait for `adb connect` to
                succeed. Defaults to 10.0 seconds. If None or positive
                infinity, no time limit is applied. Must be positive and not
                NaN.
            poll_interval: Interval in seconds between `adb connect` attempts.
                Defaults to 1.0 second.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            adb_errors.AdbUnauthorizedError: If the device is unauthorized for
                ADB connections.
            adb_errors.AdbConnectionError: If connecting fails or times out.
        """
        resolved_timeout = common.validate_timeout_arg(timeout=timeout)
        _LOGGER.info(
            "Connecting ADB over TCP to %s (%s)...",
            self._device_name,
            self._serial_number,
        )
        self._last_tcp_connect_error = None
        deadline = (
            None
            if resolved_timeout is None
            else time.monotonic() + resolved_timeout
        )
        probe_timeout = (
            _DEFAULT_TCP_CONNECT_TIMEOUT_SECS
            if resolved_timeout is None
            else min(resolved_timeout, _DEFAULT_TCP_CONNECT_TIMEOUT_SECS)
        )
        while True:
            if self._connect_tcp_once(timeout=probe_timeout):
                return
            if deadline is None:
                time.sleep(poll_interval)
                continue
            remaining = deadline - time.monotonic()
            if remaining <= max(0.0, poll_interval):
                break
            time.sleep(poll_interval)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            probe_timeout = min(remaining, _DEFAULT_TCP_CONNECT_TIMEOUT_SECS)

        last_err_suffix = (
            f" (last error: {self._last_tcp_connect_error})"
            if self._last_tcp_connect_error
            else ""
        )
        raise adb_errors.AdbConnectionError(
            f"Timed out after {resolved_timeout}s connecting ADB over TCP to "
            f"{self._device_name} ({self._serial_number}){last_err_suffix}"
        )

    def _reconnect_offline(self) -> None:
        """Runs `adb reconnect offline` to recover an offline ADB connection."""
        _LOGGER.warning(
            "Device %s is offline. Attempting `adb reconnect offline`...",
            self._device_name,
        )
        try:
            host_shell.run(
                cmd=self._build_adb_cmd(
                    ["reconnect", "offline"], include_serial=False
                ),
                capture_output=True,
                capture_error_in_output=True,
                timeout=10.0,
                env=self._get_command_env(),
            )
            if is_tcp_serial(self._serial_number):
                self._connect_tcp()
        except adb_errors.AdbUnauthorizedError:
            raise
        except errors.HoneydewError as err:
            _LOGGER.warning(
                "`adb reconnect offline` failed for %s: %s",
                self._device_name,
                err,
            )

    def _recover_adb_server(self) -> None:
        """Restarts remote adbd (if cached) and isolated host ADB server, restoring root if needed.

        Killing the remote adbd closes its FunctionFS endpoints, which makes the
        device re-enumerate on the host. The USB affordance is notified before
        and after so that FFX treats the drop as intentional and
        Fuchsia-Controller is re-opened on the re-created USB interface.
        """
        assert self._adb_server is not None
        # Mark recovery in progress because `self._usb.after_connect()` below
        # calls `AndroidDevice.health_check()` -> `self.check_connection()`,
        # which by default runs `wait-for-device` with `attempts=3`. If
        # `wait-for-device` failed on attempt 1 during recovery, `self.run()`
        # would otherwise call `_recover_adb_server()` recursively.
        self._is_recovering = True
        try:
            # Killing on-device `adbd` (in `_restart_adbd()`) or running
            # `adb root` below closes `adbd`'s FunctionFS endpoints (`ep0`),
            # causing the composite USB gadget to unbind and re-enumerate on the
            # host with a new Linux network interface index (`ifindex` / IPv6
            # `scope_id`). Notify the USB affordance before and after so FFX
            # treats the drop as intentional and FFX / FuchsiaController refresh
            # their target address / context on the new USB interface.
            if self._usb is not None:
                self._usb.before_disconnect()
            self._restart_adbd()
            # Bound server restart until recovery shares the caller's deadline.
            self._adb_server.restart(
                timeout=DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS
            )
            time.sleep(10)
            if is_tcp_serial(self._serial_number):
                self._connect_tcp(timeout=_TCP_RECONNECT_TIMEOUT_SECS)
            if self._is_root:
                _LOGGER.info(
                    "Restoring root privileges on %s after ADB recovery...",
                    self._device_name,
                )
                try:
                    host_shell.run(
                        cmd=self._build_adb_cmd(["root"], include_serial=True),
                        capture_output=True,
                        capture_error_in_output=True,
                        timeout=30.0,
                        env=self._get_command_env(),
                    )
                    if is_tcp_serial(self._serial_number):
                        self._connect_tcp(timeout=_TCP_RECONNECT_TIMEOUT_SECS)
                    host_shell.run(
                        cmd=self._build_adb_cmd(
                            ["wait-for-device"], include_serial=True
                        ),
                        capture_output=True,
                        capture_error_in_output=True,
                        timeout=30.0,
                        env=self._get_command_env(),
                    )
                except adb_errors.AdbUnauthorizedError:
                    raise
                except errors.HoneydewError as err:
                    _LOGGER.warning(
                        "Failed to restore root privileges on %s after ADB recovery: %s",
                        self._device_name,
                        err,
                    )
            if self._usb is not None:
                try:
                    self._usb.after_connect()
                except errors.HoneydewError as err:
                    # `_recover_adb_server()` is a best-effort recovery step
                    # inside `Adb.run()`'s retry loop (similar to the `adb root`
                    # restoration block above). Catch `HoneydewError` and log a
                    # warning so that if the device fails to come back online
                    # during recovery, `Adb.run()` proceeds to its final retry
                    # attempt and raises the expected `AdbError` /
                    # `AdbCommandError` to the caller rather than aborting inside
                    # `_recover_adb_server()` with a `FuchsiaDeviceError` or
                    # `HealthCheckError`.
                    _LOGGER.warning(
                        "Failed to re-establish USB connection on %s after ADB recovery: %s",
                        self._device_name,
                        err,
                    )
            # Cache the newly spawned remote adbd PID after killing the old adbd
            # process and/or restarting adbd as root.
            self._cache_adbd_pid()
        finally:
            self._is_recovering = False

    def _verify_adb_tcp_support(self) -> None:
        """Verifies that the ADB TCP serial host can be resolved locally.

        Raises:
            adb_errors.AdbConnectionError: If the TCP host cannot be resolved.
        """
        host, _, port_str = self._serial_number.rpartition(":")
        if host.startswith("[") and host.endswith("]"):
            host = host[1:-1]
        host_without_scope = host.split("%", 1)[0]
        try:
            socket.getaddrinfo(
                host_without_scope,
                int(port_str),
                type=socket.SOCK_STREAM,
            )
        except OSError as err:
            raise adb_errors.AdbConnectionError(
                f"ADB TCP serial '{self._serial_number}' on "
                f"{self._device_name} could not be resolved: {err}"
            ) from err
        _LOGGER.info(
            "TCP ADB serial '%s' detected for %s; skipping USB sysfs check.",
            self._serial_number,
            self._device_name,
        )

    def verify_supported(self) -> None:
        """Verifies that ADB transport is supported by the Fuchsia device.

        This method should be called in `__init__()` so that if ADB is used
        on a Fuchsia device that does not support it, it will raise
        NotSupportedError.

        Raises:
            NotSupportedError: If ADB transport is not supported or if a TCP
                ADB serial host cannot be resolved.
        """
        # TCP endpoints (`<host>:<port>`) are not enumerable in host USB sysfs
        # (`/sys/bus/usb/devices/*/serial`). For TCP targets, `verify_supported`
        # runs before the isolated ADB server starts in `__init__`, validates
        # that the TCP host can be resolved locally, and skips the USB sysfs
        # check. Full TCP reachability and authentication are verified
        # immediately afterwards by `self.check_connection()` (which runs
        # `self._connect_tcp()` and `wait-for-device`).
        if is_tcp_serial(self._serial_number):
            try:
                self._verify_adb_tcp_support()
                return
            except errors.HoneydewError as err:
                raise errors.NotSupportedError(
                    f"ADB over TCP transport is not supported on {self._device_name}: {err}"
                ) from err
        if not _check_adb_sysfs(self._serial_number):
            raise errors.NotSupportedError(
                f"ADB transport is not supported on {self._device_name}"
            )

    def _get_remaining_timeout(
        self,
        start_time: float,
        timeout: float | None,
        operation: str | None = None,
    ) -> float | None:
        """Calculates the remaining timeout after an operation.

        Args:
            start_time: The start time (from `time.time()`) of the operation.
            timeout: The original total timeout in seconds, or None.
            operation: Name of the operation being performed.

        Returns:
            The remaining timeout in seconds, or None if `timeout` is None.

        Raises:
            AdbTimeoutError: If the timeout has already expired.
        """
        if timeout is None:
            return None
        if math.isnan(timeout):
            raise ValueError(f"timeout must not be NaN, got {timeout}")
        if math.isinf(timeout) and timeout > 0:
            return None
        elapsed: float = time.time() - start_time
        remaining_timeout: float = timeout - elapsed
        if remaining_timeout <= 0:
            op_desc = f" during '{operation}'" if operation else ""
            raise adb_errors.AdbTimeoutError(
                f"Timed out after {timeout}s{op_desc} on {self._device_name}"
            )
        return remaining_timeout

    def _get_device_state_from_adb_devices(self, devices_output: str) -> str:
        """Returns this device's state from `adb devices -l` output.

        Args:
            devices_output: Output of `adb devices -l`.

        Returns:
            The device state as reported by ADB (e.g. "device", "offline",
            "unauthorized", "no permissions"), or "not listed" if this device's
            serial number is not in the output.
        """
        # Skip the "List of devices attached" header line.
        for line in devices_output.splitlines()[1:]:
            tokens: list[str] = line.split()
            if not tokens or tokens[0] != self._serial_number:
                continue
            if tokens[1:3] == ["no", "permissions"]:
                return "no permissions"
            return tokens[1] if len(tokens) > 1 else "unknown"
        return "not listed"

    def _log_adb_devices(self, reason: str | None = None) -> str | None:
        """Logs `adb devices -l` output and this device's state, for triage.

        With the isolated ADB server, the server is started with
        `--one-device <serial>`, so the output lists at most this device.
        Otherwise the shared host ADB server lists every attached device.

        Args:
            reason: Optional reason why `adb devices -l` is being collected.

        Returns:
            This device's state (see `_get_device_state_from_adb_devices()`),
            or None if `adb devices -l` could not be run.
        """
        if reason:
            _LOGGER.info(
                "%s. Calling `adb devices -l` to collect ADB diagnostic "
                "information.",
                reason,
            )
        else:
            _LOGGER.info(
                "Calling `adb devices -l` to collect ADB diagnostic "
                "information for %s.",
                self._device_name,
            )
        try:
            output = (
                host_shell.run(
                    cmd=self._build_adb_cmd(
                        ["devices", "-l"], include_serial=False
                    ),
                    capture_output=True,
                    capture_error_in_output=True,
                    timeout=_COLLECT_ADB_DEVICES_TIMEOUT_SECS,
                    env=self._get_command_env(),
                )
                or ""
            ).strip()
            state: str = self._get_device_state_from_adb_devices(output)
            _LOGGER.info(
                "ADB Triage: %s (serial %s) state on host: %s. "
                "Host `adb devices -l` output (checking for %s):\n%s",
                self._device_name,
                self._serial_number,
                state,
                self._device_name,
                output,
            )
            return state
        except errors.HoneydewError as err:
            _LOGGER.warning(
                "Failed to collect `adb devices -l` output for %s: %s",
                self._device_name,
                err,
            )
            return None

    def check_connection(
        self,
        timeout: float | None = DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS,
        attempts: int | None = None,
        wait_for_android_ready: bool = False,
    ) -> None:
        """Checks the ADB connection from host to Fuchsia device.

        By default, checks only that ADB connects (`adb wait-for-device`),
        which succeeds as soon as `adbd` runs, early in Android's boot. When
        `wait_for_android_ready` is True, also waits for Android to finish
        booting and be ready for use (see `_wait_for_android_ready()`).

        Args:
            timeout: Maximum time in seconds per `wait-for-device` connection
                attempt, or maximum total time in seconds for
                `wait-for-device` (including retries) and Android readiness
                checks when `wait_for_android_ready` is True. Defaults to
                `DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS`. If None or positive
                infinity, no time limit is applied. Must be positive and not
                NaN.
            attempts: Maximum number of attempts to run the `wait-for-device`
                command. Defaults to the instance's configured default attempts.
            wait_for_android_ready: Whether to also wait for Android to finish
                booting and be ready for use. Defaults to False.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbTimeoutError: If `wait_for_android_ready` is True and Android is
                not ready within `timeout`.
            AdbUnauthorizedError: If the device is unauthorized for ADB connections.
            AdbConnectionError: If ADB fails to connect to the device.
        """
        resolved_timeout = common.validate_timeout_arg(timeout=timeout)
        if wait_for_android_ready:
            self._wait_for_android_ready(
                timeout=resolved_timeout, attempts=attempts
            )
        else:
            self._wait_for_device(timeout=resolved_timeout, attempts=attempts)

    def _wait_for_device(
        self,
        timeout: float | None = DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS,
        attempts: int | None = None,
    ) -> None:
        """Waits for ADB to connect to the device (`adb wait-for-device`).

        Args:
            timeout: Maximum amount of time in seconds to wait for each
                connection attempt. Defaults to
                `DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS`. If None or positive
                infinity, no time limit is applied. Must be positive and not
                NaN.
            attempts: Maximum number of attempts to run the `wait-for-device`
                command. Defaults to the instance's configured default attempts.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbUnauthorizedError: If the device is unauthorized for ADB connections.
            AdbConnectionError: If ADB fails to connect to the device.
        """
        resolved_timeout = common.validate_timeout_arg(timeout=timeout)
        # When called from inside `_recover_adb_server()` (via
        # `self._usb.after_connect()` -> `health_check()` -> `check_connection()`),
        # force a single attempt so a failed `wait-for-device` does not
        # recursively re-trigger `_recover_adb_server()`.
        if self._is_recovering:
            attempts = 1
        elif attempts is None:
            attempts = self._attempts
        try:
            _LOGGER.info(
                "Checking ADB connection from host to %s...",
                self._device_name,
            )
            start_time: float = time.time()
            remaining_timeout: float | None = resolved_timeout
            # Establish or re-establish the TCP ADB connection before running
            # `wait-for-device` (needed both during `__init__` and after a
            # device reboot in `on_device_boot()`, which drops the TCP socket).
            if is_tcp_serial(self._serial_number):
                self._connect_tcp(timeout=remaining_timeout)
                remaining_timeout = self._get_remaining_timeout(
                    start_time=start_time,
                    timeout=resolved_timeout,
                    operation="connect_tcp",
                )
            # Host `adb devices -l` is logged below for any failure, so don't
            # also log it from `run()`.
            self.run(
                ["wait-for-device"],
                timeout=remaining_timeout,
                attempts=attempts,
                log_devices_on_failure=False,
            )
            _LOGGER.info(
                "ADB completed the connection check from host to %s.",
                self._device_name,
            )
        except errors.HoneydewError as err:
            adb_state: str | None = self._log_adb_devices(
                reason=(
                    f"ADB connection check for {self._device_name} "
                    f"failed with error: {err}"
                )
            )
            if isinstance(err, adb_errors.AdbConnectionError):
                raise
            # Keep the state before `err`, which can be long, so it stays
            # visible in truncated failure summaries.
            state_info: str = f" (adb state: {adb_state})" if adb_state else ""
            raise adb_errors.AdbConnectionError(
                f"ADB connection check failed for {self._device_name}"
                f"{state_info} with err: {err}"
            ) from err

    def _android_ready_not_ready_error(
        self,
        resolved_timeout: float | None,
        step_desc: str,
        last_err: adb_errors.AdbError | None = None,
    ) -> adb_errors.AdbTimeoutError:
        """Builds a structured timeout error with ADB device state diagnostics.

        Args:
            resolved_timeout: Validated timeout in seconds, or None for an
                unbounded wait.
            step_desc: Description of the readiness check that did not pass.
            last_err: Last ADB error observed during readiness polling, if any.

        Returns:
            An `AdbTimeoutError` describing the failed readiness step and
            diagnostic details.
        """
        adb_state: str | None = self._log_adb_devices()
        details: list[str] = [step_desc]
        if adb_state:
            details.append(f"adb state: {adb_state}")
        if last_err is not None:
            details.append(f"last adb error: {last_err}")
        timeout_desc = (
            f"{resolved_timeout:.1f} seconds"
            if resolved_timeout is not None
            else "unbounded wait"
        )
        return adb_errors.AdbTimeoutError(
            f"Timed out after {timeout_desc} waiting for Android "
            f"on {self._device_name} to be ready ({', '.join(details)})."
        )

    def _wait_for_android_ready(
        self,
        timeout: float | None = DEFAULT_CHECK_CONNECTION_TIMEOUT_SECS,
        attempts: int | None = None,
        poll_interval: float = _ANDROID_READY_POLL_INTERVAL_SECS,
    ) -> None:
        """Waits for ADB to connect and for Android to be ready for use.

        Runs `_wait_for_device()`, then waits until `sys.boot_completed` is '1',
        user 0 is unlocked and `/data` (or `/storage/emulated`) is mounted, one
        at a time, within what is left of `timeout`. Each readiness check gets
        `_ANDROID_READY_CMD_TIMEOUT_SECS`, or the time left if that is less. A
        check is run as long as any time is left, so a ready device passes
        even with little of `timeout` left.

        Args:
            timeout: Maximum time in seconds, or None / positive infinity for
                an unbounded wait. Must be positive and not NaN.
            attempts: Maximum number of attempts to run the `wait-for-device`
                command. Defaults to the instance's configured default attempts.
            poll_interval: Interval in seconds between polling attempts.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbUnauthorizedError: If the device is unauthorized for ADB
                connections.
            AdbConnectionError: If ADB fails to connect to the device.
            AdbTimeoutError: If Android is not ready within `timeout`.
        """
        resolved_timeout = common.validate_timeout_arg(timeout=timeout)
        deadline: float | None = (
            None
            if resolved_timeout is None
            else time.monotonic() + resolved_timeout
        )
        self._wait_for_device(timeout=resolved_timeout, attempts=attempts)

        steps: tuple[tuple[str, Callable[..., bool]], ...] = (
            ("sys.boot_completed != '1'", self._is_boot_completed),
            ("user not unlocked", self._is_user_unlocked),
            ("/data storage not mounted", self._is_storage_mounted),
        )
        self._last_ready_error = None
        for step_desc, state_fn in steps:
            while True:
                remaining = (
                    None if deadline is None else deadline - time.monotonic()
                )
                if remaining is not None and remaining <= 0:
                    raise self._android_ready_not_ready_error(
                        resolved_timeout, step_desc, self._last_ready_error
                    ) from self._last_ready_error
                cmd_timeout = (
                    _ANDROID_READY_CMD_TIMEOUT_SECS
                    if remaining is None
                    else min(_ANDROID_READY_CMD_TIMEOUT_SECS, remaining)
                )
                self._last_ready_error = None
                if state_fn(timeout=cmd_timeout):
                    self._last_ready_error = None
                    break
                if (
                    deadline is not None
                    and time.monotonic() + poll_interval >= deadline
                ):
                    raise self._android_ready_not_ready_error(
                        resolved_timeout, step_desc, self._last_ready_error
                    ) from self._last_ready_error
                time.sleep(poll_interval)

    def _is_boot_completed(
        self,
        timeout: float = _ANDROID_READY_CMD_TIMEOUT_SECS,
    ) -> bool:
        """Checks whether `sys.boot_completed` is '1'.

        Args:
            timeout: Maximum time in seconds for the ADB command.

        Returns:
            True if `sys.boot_completed` is '1', or False otherwise.

        Raises:
            adb_errors.AdbUnauthorizedError: If the device is unauthorized for
                ADB connections.
        """
        try:
            return (
                self.getprop(
                    "sys.boot_completed",
                    timeout=timeout,
                    attempts=1,
                )
                == "1"
            )
        except adb_errors.AdbUnauthorizedError:
            raise
        except adb_errors.AdbError as err:
            self._last_ready_error = err
            _LOGGER.debug(
                "Error querying sys.boot_completed on %s during boot: %s",
                self._device_name,
                err,
            )
            return False

    def _is_user_unlocked(
        self,
        timeout: float = _ANDROID_READY_CMD_TIMEOUT_SECS,
    ) -> bool:
        """Checks whether user 0 is unlocked (`sys.user.0.ce_available` or `dumpsys user`).

        Args:
            timeout: Maximum total time in seconds for both ADB commands.

        Returns:
            True if user 0 is unlocked, or False otherwise.

        Raises:
            adb_errors.AdbUnauthorizedError: If the device is unauthorized for
                ADB connections.
        """
        start_time: float = time.monotonic()
        try:
            if (
                self.getprop(
                    "sys.user.0.ce_available",
                    timeout=timeout,
                    attempts=1,
                )
                == "true"
            ):
                return True
            remaining: float = timeout - (time.monotonic() - start_time)
            if remaining <= 0:
                return False
            out: str = self.run(
                ["shell", "dumpsys", "user"],
                timeout=remaining,
                attempts=1,
            )
            return (
                "mUserUnlocked=true" in out
                or "State: RUNNING_UNLOCKED" in out
                or "RUNNING_UNLOCKED" in out
            )
        except adb_errors.AdbUnauthorizedError:
            raise
        except adb_errors.AdbError as err:
            self._last_ready_error = err
            _LOGGER.debug(
                "Error checking user unlock state on %s during boot: %s",
                self._device_name,
                err,
            )
            return False

    def _is_storage_mounted(
        self,
        timeout: float = _ANDROID_READY_CMD_TIMEOUT_SECS,
    ) -> bool:
        """Checks whether `/data` or `/storage/emulated` is mounted (`/proc/self/mountinfo`).

        Args:
            timeout: Maximum time in seconds for the ADB command.

        Returns:
            True if `/data` or `/storage/emulated` storage is mounted, or False
            otherwise.

        Raises:
            adb_errors.AdbUnauthorizedError: If the device is unauthorized for
                ADB connections.
        """
        try:
            out: str = self.run(
                ["shell", "cat", "/proc/self/mountinfo"],
                timeout=timeout,
                attempts=1,
            )
            return any(
                "/storage/emulated" in line or "/data" in line
                for line in out.splitlines()
            )
        except adb_errors.AdbUnauthorizedError:
            raise
        except adb_errors.AdbError as err:
            self._last_ready_error = err
            _LOGGER.debug(
                "Error checking storage mount state on %s during boot: %s",
                self._device_name,
                err,
            )
            return False

    def run(
        self,
        cmd: list[str],
        timeout: float | None = None,
        include_serial: bool = True,
        attempts: int | None = None,
        log_devices_on_failure: bool = False,
    ) -> str:
        """Runs an ADB command and returns the output.

        Args:
            cmd: ADB command as a list of strings (excluding 'adb' and '-s <serial>' if include_serial=True).
            timeout: Maximum amount of time in seconds to wait for each command attempt to finish.
                Defaults to None (no time limit), which is recommended to avoid flakiness
                on slow or overloaded test environments. Positive infinity also disables
                the time limit. Must be positive and not NaN.
                Only pass a timeout when explicitly required or for commands expected to
                fail fast.
            include_serial: Whether to include '-s <serial_number>' in the command.
                Defaults to True. Should be set to False for commands like 'adb devices'.
            attempts: Maximum number of attempts to run the command. Defaults to the instance's
                configured default attempts.
            log_devices_on_failure: Whether to log host `adb devices -l` output and this
                device's state if the command fails after all attempts. Useful for
                connection-related commands such as `wait-for-device`. Defaults to False.

        Returns:
            The combined stdout and stderr of the command.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            adb_errors.AdbUnauthorizedError: If the device is unauthorized for ADB commands.
            adb_errors.AdbTimeoutError: If the command times out.
            adb_errors.AdbCommandError: If the command fails.
        """
        attempts = self._attempts if attempts is None else attempts
        resolved_timeout = common.validate_timeout_arg(timeout=timeout)
        if resolved_timeout is not None:
            _LOGGER.info(
                "Timeout of %ss per attempt is set for ADB command '%s'. "
                "Note that timeouts can cause flakiness on overloaded test environments.",
                resolved_timeout,
                " ".join(cmd),
            )

        attempt = 1
        try:
            while True:
                # Construct adb_cmd inside the loop to ensure we use the updated port if restarted
                adb_cmd = self._build_adb_cmd(
                    cmd, include_serial=include_serial
                )

                _LOGGER.debug(
                    "Running ADB command (attempt %d/%d): %s",
                    attempt,
                    attempts,
                    adb_cmd,
                )
                env = self._get_command_env()

                try:
                    output: str = (
                        host_shell.run(
                            cmd=adb_cmd,
                            capture_output=True,
                            capture_error_in_output=True,
                            timeout=resolved_timeout,
                            env=env,
                        )
                        or ""
                    )
                    if self._adb_server:
                        self._adb_server.reset_restart_count()
                    return output

                except errors.HoneydewTimeoutError as err:
                    if attempt < attempts and self._adb_server:
                        _LOGGER.warning(
                            "ADB command timed out. "
                            "Attempting to restart isolated ADB server and retry..."
                        )
                        self._recover_adb_server()
                        attempt += 1
                        continue
                    raise adb_errors.AdbTimeoutError(
                        f"ADB command '{adb_cmd}' timed out after {resolved_timeout} seconds"
                    ) from err

                except errors.HostCmdError as err:
                    err_msg_lower = str(err).lower()
                    if "unauthorized" in err_msg_lower:
                        raise adb_errors.AdbUnauthorizedError(
                            f"Device '{self._device_name}' ({self._serial_number}) is unauthorized. "
                            "Ensure valid ADB vendor keys are bundled or configured via vendor_keys_path / ADB_VENDOR_KEYS. "
                            f"Original error: {err}"
                        ) from err

                    is_retriable = any(
                        x in err_msg_lower
                        for x in [
                            "offline",
                            "not found",
                            "connection refused",
                            "cannot connect",
                            "closed",
                            "protocol fault",
                            "connection reset",
                            "no route to host",
                            "network is unreachable",
                            "connection timed out",
                            # Include the leading ": " (e.g. "failed to read copy response: EOF")
                            # to avoid matching "eof" inside ordinary words or shell syntax errors.
                            ": eof",
                        ]
                    )
                    if is_retriable and attempt < attempts:
                        if "offline" in err_msg_lower and attempt == 1:
                            self._reconnect_offline()
                            time.sleep(2)
                            attempt += 1
                            continue
                        if self._adb_server:
                            _LOGGER.warning(
                                "ADB command failed with connection error: %s. "
                                "Attempting to restart isolated ADB server and retry...",
                                str(err),
                            )
                            self._recover_adb_server()
                            attempt += 1
                            continue
                        elif is_tcp_serial(self._serial_number):
                            _LOGGER.warning(
                                "ADB command failed with connection error: %s. "
                                "Attempting to reconnect ADB over TCP and retry...",
                                str(err),
                            )
                            try:
                                self._connect_tcp(
                                    timeout=_TCP_RECONNECT_TIMEOUT_SECS
                                )
                            except adb_errors.AdbUnauthorizedError:
                                raise
                            except errors.HoneydewError as connect_err:
                                _LOGGER.warning(
                                    "Failed to reconnect ADB over TCP on %s: %s",
                                    self._device_name,
                                    connect_err,
                                )
                            attempt += 1
                            continue
                    raise adb_errors.AdbCommandError(str(err)) from err

                except errors.HoneydewError as err:
                    raise adb_errors.AdbCommandError(
                        f"Failed to run ADB command '{adb_cmd}': {err}"
                    ) from err
        except adb_errors.AdbError as err:
            if log_devices_on_failure:
                self._log_adb_devices(
                    reason=f"ADB command {cmd} failed with error: {err}"
                )
            raise

    def is_rootable(
        self, timeout: float | None = _ROOT_CHECK_TIMEOUT_SECS
    ) -> bool:
        """Checks whether adbd on the device can run as root.

        Args:
            timeout: Maximum time in seconds to wait for the check. Defaults to
                _ROOT_CHECK_TIMEOUT_SECS; pass None for no time limit.

        Returns:
            True if `ro.debuggable` is 1, False otherwise.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbUnauthorizedError: If the device is unauthorized.
            AdbCommandError: If the property cannot be read.
            AdbTimeoutError: If reading the property times out.
        """
        cmd = ["shell", "getprop", "ro.debuggable"]
        output = self.run(cmd, timeout=timeout, attempts=1)
        lines = output.strip().splitlines()
        return (lines[-1].strip() if lines else "") == "1"

    def verify_root(
        self, timeout: float | None = _ROOT_CHECK_TIMEOUT_SECS
    ) -> bool:
        """Checks on the device whether adbd runs as root.

        Queries adbd's UID with `id -u`, retrying once on a command error
        without triggering full ADB server recovery (which could mutate root
        state using the stale `_is_root` flag).

        Args:
            timeout: Maximum time in seconds for the check, including the retry.
               Defaults to _ROOT_CHECK_TIMEOUT_SECS; pass None for no time
               limit.

        Returns:
            True if adbd runs as root (UID 0), False otherwise.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbUnauthorizedError: If the device is unauthorized.
            AdbCommandError: If the query fails twice or returns a non-integer.
            AdbTimeoutError: If the check times out.
        """
        cmd = ["shell", "id", "-u"]
        start_time: float = time.time()
        try:
            self._is_root = _parse_is_root_uid(
                self._device_name,
                self.run(cmd, timeout=timeout, attempts=1),
            )
        except adb_errors.AdbUnauthorizedError:
            raise
        except adb_errors.AdbCommandError as err:
            # Retry command or empty/truncated output errors once directly
            # (`attempts=1`); `run(attempts=2)` invokes `_recover_adb_server()`,
            # which kills adbd and restores root from the potentially stale
            # `_is_root` flag.
            _LOGGER.debug(
                "Querying adbd UID on %s failed, retrying once: %s",
                self._device_name,
                err,
            )
            remaining_timeout = self._get_remaining_timeout(
                start_time=start_time,
                timeout=timeout,
                operation="verify_root",
            )
            if (
                remaining_timeout is not None
                and remaining_timeout <= _ROOT_CHECK_RETRY_DELAY_SECS
            ):
                # Not enough budget left to retry; keep the original error.
                raise
            time.sleep(_ROOT_CHECK_RETRY_DELAY_SECS)
            self._is_root = _parse_is_root_uid(
                self._device_name,
                self.run(
                    cmd,
                    timeout=self._get_remaining_timeout(
                        start_time=start_time,
                        timeout=timeout,
                        operation="verify_root",
                    ),
                    attempts=1,
                ),
            )
        _LOGGER.debug(
            "adbd on %s runs as root: %s", self._device_name, self._is_root
        )
        return self._is_root

    def _run_root_or_unroot(
        self,
        action: Literal["root", "unroot"],
        start_time: float,
        timeout: float | None,
        attempts: int,
    ) -> str:
        """Runs `adb root` or `adb unroot`, then waits for the device.

        The command is retried on the adbd restart race. Each attempt runs with
        `attempts=1`, so `run()` never calls `_recover_adb_server()`, which
        would kill the adbd that is restarting. Attempts are capped at
        _ROOT_CMD_ATTEMPT_TIMEOUT_SECS and retried with exponential backoff,
        within the caller's remaining timeout. For TCP targets, retries first
        re-run `adb connect`, since an adbd restart drops the TCP connection.

        Args:
            action: "root" or "unroot".
            start_time: The start time (from `time.time()`) of the caller.
            timeout: The caller's total timeout in seconds, or None.
            attempts: Maximum number of times to run the command.

        Returns:
            The stripped output of the command.

        Raises:
            AdbUnauthorizedError: If the device is unauthorized.
            AdbCommandError: If every attempt fails, or `wait-for-device` fails.
            AdbConnectionError: If reconnecting to a TCP target fails.
            AdbTimeoutError: If every attempt times out, or the timeout expires.
        """
        attempts = max(1, attempts)
        attempt = 1
        retry_delay = _ROOT_CMD_INITIAL_RETRY_DELAY_SECS
        while True:
            attempt_timeout = self._get_remaining_timeout(
                start_time=start_time, timeout=timeout, operation=action
            )
            if (
                attempt_timeout is None
                or attempt_timeout > _ROOT_CMD_ATTEMPT_TIMEOUT_SECS
            ):
                attempt_timeout = _ROOT_CMD_ATTEMPT_TIMEOUT_SECS
            try:
                run_timeout: float | None = attempt_timeout
                if attempt > 1 and is_tcp_serial(self._serial_number):
                    # The reconnect and the command share one attempt's budget.
                    attempt_start_time = time.time()
                    self._connect_tcp(timeout=attempt_timeout)
                    run_timeout = self._get_remaining_timeout(
                        start_time=attempt_start_time,
                        timeout=attempt_timeout,
                        operation=action,
                    )
                output = self.run(
                    [action], timeout=run_timeout, attempts=1
                ).strip()
                break
            except adb_errors.AdbUnauthorizedError:
                raise
            except (
                adb_errors.AdbCommandError,
                adb_errors.AdbConnectionError,
                adb_errors.AdbTimeoutError,
            ) as err:
                if attempt >= attempts:
                    raise
                remaining_timeout = self._get_remaining_timeout(
                    start_time=start_time, timeout=timeout, operation=action
                )
                if (
                    remaining_timeout is not None
                    and remaining_timeout <= retry_delay
                ):
                    # Not enough budget left to retry; keep the original error.
                    raise
                _LOGGER.warning(
                    "`adb %s` failed on %s (attempt %d/%d), retrying in %ss: %s",
                    action,
                    self._device_name,
                    attempt,
                    attempts,
                    retry_delay,
                    err,
                )
                time.sleep(retry_delay)
                retry_delay *= 2
                attempt += 1

        if is_tcp_serial(self._serial_number):
            # The adbd restart drops the TCP connection, so re-run
            # `adb connect`. If it runs before adbd drops the old socket, it
            # reports "already connected"; the host ADB server then reconnects
            # on its own once adbd is back.
            self._connect_tcp(
                timeout=self._get_remaining_timeout(
                    start_time=start_time, timeout=timeout, operation=action
                )
            )
        # Wait once with the whole remaining timeout: `wait-for-device` already
        # blocks until the device is back, and a retry would make `run()` call
        # `_recover_adb_server()`, which kills the restarting adbd.
        self.run(
            ["wait-for-device"],
            timeout=self._get_remaining_timeout(
                start_time=start_time, timeout=timeout, operation=action
            ),
            attempts=1,
            log_devices_on_failure=True,
        )
        return output

    def root(
        self,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Restarts ADB daemon on device as the root user.

        The `adb root` command itself is retried up to `attempts` times,
        because adbd can drop the connection while restarting.

        Args:
            timeout: Maximum amount of time in seconds to wait for the command to finish.
                If None (default) or positive infinity, no time limit is applied.
                Must be positive and not NaN.
            attempts: Maximum number of times to run the command. Defaults to
                the instance's configured default attempts. Neither the command
                nor `wait-for-device` goes through `run()`'s ADB server
                recovery, which would kill the restarting adbd.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbTimeoutError: If the command times out.
            AdbUnauthorizedError: If the device is unauthorized for ADB
                connections.
            AdbCommandError: If the command fails, or adbd is not running as
                root afterwards (e.g. on a production build).
            AdbConnectionError: If reconnecting to a TCP target fails.
        """
        resolved_timeout = common.validate_timeout_arg(timeout=timeout)
        _LOGGER.info("Enabling root-privileges on %s.", self._device_name)
        start_time: float = time.time()
        # `adb root` restarts the on-device adbd, which closes its FunctionFS
        # endpoints and makes the device re-enumerate on the host. Notify the
        # USB affordance so FFX treats the drop as intentional.
        if self._usb is not None:
            self._usb.before_disconnect()
        root_output = self._run_root_or_unroot(
            "root",
            start_time=start_time,
            timeout=resolved_timeout,
            attempts=self._attempts if attempts is None else attempts,
        )
        # `adb root` can exit successfully without granting root (e.g. "adbd
        # cannot run as root in production builds"), so check the device.
        if not self.verify_root(
            timeout=self._get_remaining_timeout(
                start_time=start_time,
                timeout=resolved_timeout,
                operation="root",
            )
        ):
            reason = "adbd is still not root although the build is debuggable"
            try:
                check_timeout = self._get_remaining_timeout(
                    start_time=start_time,
                    timeout=resolved_timeout,
                    operation="root",
                )
                if (
                    check_timeout is None
                    or check_timeout > _ROOT_CHECK_TIMEOUT_SECS
                ):
                    check_timeout = _ROOT_CHECK_TIMEOUT_SECS
                if not self.is_rootable(timeout=check_timeout):
                    reason = (
                        "`ro.debuggable` is not 1 (e.g. a production build)"
                    )
            except adb_errors.AdbUnauthorizedError:
                # Keep it as is; the `AdbError` clause below would wrap it.
                raise
            except adb_errors.AdbError as err:
                reason = f"could not check `ro.debuggable`: {err}"
            raise adb_errors.AdbCommandError(
                f"`adb root` did not make adbd run as root on "
                f"{self._device_name} (output: {root_output!r}): {reason}"
            )
        # `adb root` terminates the running adbd process and spawns a new adbd
        # process as root (UID 0) with a new PID; update the cached PID.
        self._cached_adbd_pid = None
        pid_timeout = (
            None
            if resolved_timeout is None
            else resolved_timeout - (time.time() - start_time)
        )
        self._cache_adbd_pid(timeout=pid_timeout)
        # Re-open the other host transports on the re-enumerated device. Only
        # done on success so a failure here never masks the `adb root` error.
        if self._usb is not None:
            self._usb.after_connect()

    def unroot(
        self,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Restarts ADB daemon on device as the shell user.

        The `adb unroot` command itself is retried up to `attempts` times,
        because adbd can drop the connection while restarting.

        Args:
            timeout: Maximum amount of time in seconds to wait for the command to finish.
                If None (default) or positive infinity, no time limit is applied.
                Must be positive and not NaN.
            attempts: Maximum number of times to run the command. Defaults to
                the instance's configured default attempts. Neither the command
                nor `wait-for-device` goes through `run()`'s ADB server
                recovery, which would kill the restarting adbd.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbTimeoutError: If the command times out.
            AdbUnauthorizedError: If the device is unauthorized for ADB
                connections.
            AdbCommandError: If the command fails, or adbd still runs as root
                afterwards.
            AdbConnectionError: If reconnecting to a TCP target fails.
        """
        resolved_timeout = common.validate_timeout_arg(timeout=timeout)
        _LOGGER.info("Disabling root-privileges on %s.", self._device_name)
        start_time: float = time.time()
        # `adb unroot` restarts the on-device adbd, which closes its FunctionFS
        # endpoints and makes the device re-enumerate on the host. Notify the
        # USB affordance so FFX treats the drop as intentional.
        if self._usb is not None:
            self._usb.before_disconnect()
        unroot_output = self._run_root_or_unroot(
            "unroot",
            start_time=start_time,
            timeout=resolved_timeout,
            attempts=self._attempts if attempts is None else attempts,
        )
        # On builds where adbd always runs as root (e.g. `ro.secure=0`),
        # `adb unroot` can exit successfully without dropping it.
        if self.verify_root(
            timeout=self._get_remaining_timeout(
                start_time=start_time,
                timeout=resolved_timeout,
                operation="unroot",
            )
        ):
            raise adb_errors.AdbCommandError(
                f"`adb unroot` did not make adbd run as the shell user on "
                f"{self._device_name} (output: {unroot_output!r})"
            )
        # Only cleared on success, so a failed unroot() inside `use_adb_root()`
        # still lets the context manager unroot on exit.
        self._rooted_by_context = False
        # `adb unroot` terminates the running adbd process and spawns a new adbd
        # process as shell (UID 2000) with a new PID; update the cached PID.
        self._cached_adbd_pid = None
        pid_timeout = (
            None
            if resolved_timeout is None
            else resolved_timeout - (time.time() - start_time)
        )
        self._cache_adbd_pid(timeout=pid_timeout)
        # Re-open the other host transports on the re-enumerated device. Only
        # done on success so a failure here never masks the `adb unroot` error.
        if self._usb is not None:
            self._usb.after_connect()

    def use_adb_root(
        self,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> _AdbRootContextManager:
        """Temporarily runs adb as root within a context.

        Does not attempt to root/unroot if ADB daemon is already running as the root user.
        Supports both synchronous (`with`) and asynchronous (`async with`) contexts.

        Usage:
        ```
        with self.use_adb_root():
            ... do something ...
        ```
        or in async functions:
        ```
        async with self.use_adb_root():
            ... do something ...
        ```

        Args:
            timeout: Maximum amount of time in seconds to wait for root/unroot commands.
            attempts: Maximum number of attempts to run the root/unroot commands. Defaults to the
                instance's configured default attempts.

        Returns:
            A context manager enabling root on enter and restoring previous root state on exit.
        """
        attempts = self._attempts if attempts is None else attempts
        return _AdbRootContextManager(self, timeout=timeout, attempts=attempts)

    def setprop(
        self,
        prop_name: str,
        value: str,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> None:
        """Sets a system property on the device via `adb shell setprop <prop_name> <value>`.

        Args:
            prop_name: Name of the system property to set.
            value: Value to set the system property to.
            timeout: Maximum amount of time in seconds to wait for the command to finish.
            attempts: Maximum number of attempts to run the command. Defaults to the
                instance's configured default attempts.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbUnauthorizedError: If the device is unauthorized.
            AdbTimeoutError: If the command times out.
            AdbCommandError: If the command fails.
        """
        attempts = self._attempts if attempts is None else attempts
        _LOGGER.debug(
            "Setting property '%s' = '%s' on %s",
            prop_name,
            value,
            self._device_name,
        )
        self.run(
            ["shell", "setprop", shlex.quote(prop_name), shlex.quote(value)],
            timeout=timeout,
            attempts=attempts,
        )

    def getprop(
        self,
        prop_name: str,
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> str:
        """Gets a system property from the device via `adb shell getprop <prop_name>`.

        Args:
            prop_name: Name of the system property to get.
            timeout: Maximum amount of time in seconds to wait for the command to finish.
            attempts: Maximum number of attempts to run the command. Defaults to the
                instance's configured default attempts.

        Returns:
            The value of the property stripped of whitespace.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbUnauthorizedError: If the device is unauthorized.
            AdbTimeoutError: If the command times out.
            AdbCommandError: If the command fails.
        """
        attempts = self._attempts if attempts is None else attempts
        value = self.run(
            ["shell", "getprop", shlex.quote(prop_name)],
            timeout=timeout,
            attempts=attempts,
        ).strip()
        _LOGGER.debug(
            "Got property '%s' = '%s' on %s",
            prop_name,
            value,
            self._device_name,
        )
        return value

    def forward(
        self,
        args: list[str],
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> str:
        """Runs `adb forward <args>` while holding a process-wide port lock.

        `adb forward <local> <remote>` silently replaces an existing binding on
        the same local socket. To prevent this, this method passes
        `--no-rebind` when creating a binding, so that ADB rejects such a
        rebind.

        Usage:
        ```
        adb.forward(["tcp:8080", "tcp:80"])
        adb.forward(["--remove", "tcp:8080"])
        ```

        Args:
            args: Arguments to `adb forward`, e.g. ["tcp:8080", "tcp:80"],
                ["--remove", "tcp:8080"] or ["--list"].
            timeout: Maximum amount of time in seconds to wait for the command to finish.
            attempts: Maximum number of attempts to run the command. Defaults to the
                instance's configured default attempts.

        Returns:
            The output of the `adb forward` command.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbCommandError: If the command fails, including when the local
                socket is already bound.
            AdbTimeoutError: If the command times out.
        """
        attempts = self._attempts if attempts is None else attempts
        forward_args = list(args)
        # `--no-rebind` only applies when creating a binding, not to options
        # such as `--list`, `--remove` or `--remove-all`.
        if args and not args[0].startswith("-"):
            forward_args.insert(0, "--no-rebind")
        with _ADB_PORT_LOCK:
            return self.run(
                ["forward", *forward_args],
                timeout=timeout,
                attempts=attempts,
            )

    def reverse(
        self,
        args: list[str],
        timeout: float | None = None,
        attempts: int | None = None,
    ) -> str:
        """Runs `adb reverse <args>` while holding a process-wide port lock.

        Usage:
        ```
        adb.reverse(["tcp:8080", "tcp:80"])
        adb.reverse(["--remove-all"])
        ```

        Args:
            args: Arguments to `adb reverse`, e.g. ["tcp:8080", "tcp:80"],
                ["--remove", "tcp:8080"] or ["--list"].
            timeout: Maximum amount of time in seconds to wait for the command to finish.
            attempts: Maximum number of attempts to run the command. Defaults to the
                instance's configured default attempts.

        Returns:
            The output of the `adb reverse` command.

        Raises:
            ValueError: If `timeout` is NaN or `<= 0`.
            AdbCommandError: If the command fails.
            AdbTimeoutError: If the command times out.
        """
        attempts = self._attempts if attempts is None else attempts
        with _ADB_PORT_LOCK:
            return self.run(
                ["reverse", *args],
                timeout=timeout,
                attempts=attempts,
            )

    @transport.allow_when_unavailable
    def close(self) -> None:
        """Cleans up host-side ADB transport resources.

        Stops the isolated ADB server and deletes the temporary vendor keys
        directory without talking to the target. Safe to call multiple times,
        including while ADB is marked unavailable.
        """
        # Unregister so an explicit close() is not repeated at process exit and
        # the atexit registry no longer keeps this instance alive.
        atexit.unregister(self.close)
        if self._adb_server:
            _LOGGER.info(
                "Stopping isolated ADB server for %s", self._device_name
            )
            self._adb_server.stop()
            self._adb_server = None
        if self._temp_vendor_keys_dir:
            self._temp_vendor_keys_dir.cleanup()
            self._temp_vendor_keys_dir = None
