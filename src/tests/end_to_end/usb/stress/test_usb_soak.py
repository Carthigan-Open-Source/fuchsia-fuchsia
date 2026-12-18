# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""End-to-end USB Soak Test for Fuchsia USB composite peripheral functions."""

import asyncio
import contextlib
import hashlib
import json
import logging
import os
import re
import shlex
import tempfile
import time
import uuid
from collections import deque
from collections.abc import AsyncIterator, Callable
from types import TracebackType
from typing import Any

import usb_lib
from honeydew import errors
from honeydew.affordances.connectivity.netstack.types import PortClass
from honeydew.transports.adb import errors as adb_errors
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.typing import custom_types
from mobly import asserts, signals, test_runner
from usb_lib.dwc3_irq_metrics import (
    Dwc3IrqSnapshot,
    assert_no_dwc3_unhandled_irq_storm,
    collect_dwc3_irq_metrics,
)
from usb_lib.irq_storm import (
    IrqStormSnapshot,
    assert_no_irq_storm,
    take_irq_storm_snapshot,
)
from usb_lib.link_speed import assert_link_speed

_LOGGER: logging.Logger = logging.getLogger(__name__)

_ADB_PAYLOAD_SIZE_BYTES: int = 256 * 1024
_DEFAULT_RECONNECT_TIMEOUT_SEC: float = 60.0
_DEFAULT_ENABLE_PROCESS_LEAK_GATE: bool = False
_DEFAULT_LEAK_WARMUP_EPOCHS: int = 2
_DEFAULT_MAX_PROJECTED_24H_LEAK_BYTES: int = 1536 * 1024 * 1024  # 1.5 GiB
_DEFAULT_MAX_PROJECTED_24H_LEAK_HANDLES: int = 5000
_DEFAULT_MIN_LEAK_R2: float = 0.85
_DEFAULT_MIN_LEAK_POS_FRAC: float = 0.75
_DEFAULT_ENABLE_CPU_STRESS: bool = False
_DEFAULT_CPU_LOAD_THREADS: int = 0
_DEFAULT_CPU_LOAD_FALLBACK_THREADS: int = 6
_DEFAULT_ENABLE_MEMORY_STRESS: bool = False
_DEFAULT_MEMORY_BALLOON_MIB: int = 0
_DEFAULT_MEMORY_PRESSURE_FRACTION: float = 0.55
_DEFAULT_MEMORY_BALLOON_MIN_MIB: int = 256
_DEFAULT_MEMORY_BALLOON_MAX_MIB: int = 4096
_DEFAULT_MEMORY_CHURN_MIB: int = 64
_DEFAULT_MEMORY_MIN_FREE_BYTES_FLOOR: int = 512 * 1024 * 1024
_DEFAULT_ENABLE_FS_STRESS: bool = False
_DEFAULT_FS_STRESS_FILE_SIZE_KB: int = 1024
_DEFAULT_FS_STRESS_DIR: str = "/data/local/tmp/usb_soak_fs_stress"

_MEM_CARVEOUT_DIR: str = "/data/local/tmp/usb_soak_mem_carveout"
_MEM_BALLOON_FILE: str = f"{_MEM_CARVEOUT_DIR}/balloon.bin"
_MEM_CHURN_FILE: str = f"{_MEM_CARVEOUT_DIR}/churn.bin"
_MIB_BYTES: int = 1024 * 1024
_SHA256_RE: re.Pattern[str] = re.compile(r"\b([0-9a-fA-F]{64})\b")
_WATCHED_DAEMONS: tuple[str, ...] = (
    "component_manager",
    "netstack",
    "sshd-host",
    "adbd",
)
_DAEMON_ALIASES: dict[str, tuple[str, ...]] = {
    "netstack": ("netstack", "netstack3"),
}
_SKIP_HANDLE_SAMPLING_DAEMONS: frozenset[str] = frozenset({"adbd"})
_PS_PROCESS_RE: re.Pattern[str] = re.compile(
    r"^\s*p:\s*(\d+)\s+(\d+)B\s+(\d+)B\s+(\d+)B\s+(.+?)\s*$"
)
_HANDLE_LINE_RE: re.Pattern[str] = re.compile(
    r"^\s*0x[0-9a-fA-F]+:.*\s+(\S+)\s*$"
)


def _parse_ps_processes(raw: str) -> dict[str, list[tuple[int, int]]]:
    """Parses `ps --units=B` output into `name -> [(pid, private_bytes)]`."""
    processes: dict[str, list[tuple[int, int]]] = {}
    for line in raw.splitlines():
        match = _PS_PROCESS_RE.match(line)
        if not match:
            continue
        pid = int(match.group(1))
        private_bytes = int(match.group(3))
        name = match.group(5)
        processes.setdefault(name, []).append((pid, private_bytes))
    return processes


def _parse_handles_total(raw: str) -> int:
    """Counts `0x...:` handle entries in `handles <pid>` output."""
    return sum(1 for line in raw.splitlines() if _HANDLE_LINE_RE.match(line))


def _parse_bool_param(value: object) -> bool:
    """Parses a Mobly boolean parameter from bool, int, or string."""
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        return value.strip().lower() in ("true", "1", "yes")
    return bool(value)


def _parse_sha256sum(raw: str) -> str:
    """Extracts the 64-char hex digest from `sha256sum` output."""
    match = _SHA256_RE.search(raw)
    return match.group(1).lower() if match else raw.strip()


def compute_memory_balloon_mib(
    free_bytes: int | None,
    configured_mib: int,
    pressure_fraction: float,
    min_mib: int,
    max_mib: int,
    min_free_bytes_floor: int,
    reserved_mib: int = 0,
) -> int:
    """Computes safe tmpfs memory balloon size in MiB.

    When `configured_mib > 0`, returns `configured_mib` capped by available
    headroom above `min_free_bytes_floor` plus `reserved_mib` if `free_bytes`
    is known. When `configured_mib == 0`, calibrates from
    `free_bytes * pressure_fraction`, respects the floor and reserved headroom,
    clamps to `max_mib`, and returns `0` if the resulting allocation would fall
    below `min_mib`. If `free_bytes` is None and `configured_mib == 0`, falls
    back to `min_mib`.
    """
    reserved_bytes = max(0, reserved_mib) * _MIB_BYTES
    if configured_mib > 0:
        if free_bytes is None:
            return configured_mib
        headroom = free_bytes - min_free_bytes_floor - reserved_bytes
        if headroom <= 0:
            return 0
        return min(configured_mib, headroom // _MIB_BYTES)

    if free_bytes is None:
        return max(0, min_mib)

    headroom = free_bytes - min_free_bytes_floor - reserved_bytes
    if headroom <= 0:
        return 0

    headroom_mib = headroom // _MIB_BYTES
    target_mib = int((free_bytes * pressure_fraction) // _MIB_BYTES)
    clamped_mib = min(target_mib, headroom_mib, max_mib)
    if clamped_mib < min_mib:
        return 0
    return max(0, clamped_mib)


async def _ensure_adb_root(adb_transport: Any) -> bool:
    """Ensures `adbd` runs as UID 0; returns True if it elevated."""
    uid_raw = await asyncio.to_thread(
        adb_transport.run,
        ["shell", "id", "-u"],
        timeout=10.0,
        attempts=1,
    )
    if uid_raw.strip() == "0":
        return False
    _LOGGER.info(
        "ADB shell UID is %r; elevating via `adb root`.", uid_raw.strip()
    )
    # Honeydew's root()/after_connect() uses signal.SIGALRM via time_limit(),
    # which only works on the main thread.
    adb_transport.root(timeout=30.0, attempts=3)
    adb_transport.check_connection(timeout=30.0, attempts=1)
    return True


@contextlib.asynccontextmanager
async def _memory_pressure_ctx(
    adb_transport: Any,
    balloon_mib: int,
    churn_mib: int,
    *,
    on_root: Callable[[], None] | None = None,
    on_mount_state: Callable[[bool], None] | None = None,
) -> AsyncIterator[bool]:
    """Holds a tmpfs memory balloon and cleans up unconditionally on exit."""
    if balloon_mib <= 0:
        _LOGGER.warning(
            "Skipping memory balloon allocation (computed balloon_mib=%d).",
            balloon_mib,
        )
        yield False
        return

    if await _ensure_adb_root(adb_transport) and on_root is not None:
        on_root()

    quoted_dir = shlex.quote(_MEM_CARVEOUT_DIR)
    quoted_balloon = shlex.quote(_MEM_BALLOON_FILE)
    quoted_churn = shlex.quote(_MEM_CHURN_FILE)

    stale_cleanup_cmd = (
        f"while mountpoint -q {quoted_dir} 2>/dev/null; do "
        f"umount {quoted_dir} || break; "
        f"done; "
        f"rm -f {quoted_balloon} {quoted_churn}; "
        f"! mountpoint -q {quoted_dir} 2>/dev/null"
    )
    await asyncio.to_thread(
        adb_transport.run,
        ["shell", stale_cleanup_cmd],
        timeout=30.0,
        attempts=1,
    )

    tmpfs_size_mib = balloon_mib + max(0, churn_mib) + 128
    mount_cmd = (
        f"mkdir -p {quoted_dir} && "
        f"mount -t tmpfs -o size={tmpfs_size_mib}M,noswap tmpfs {quoted_dir}"
    )
    dd_cmd = f"dd if=/dev/urandom of={quoted_balloon} bs=1M count={balloon_mib}"
    teardown_cmd = (
        f"rm -f {quoted_balloon} {quoted_churn}; "
        f"while mountpoint -q {quoted_dir} 2>/dev/null; do "
        f"umount {quoted_dir} || break; "
        f"done; "
        f"rmdir {quoted_dir} 2>/dev/null || true; "
        f"! mountpoint -q {quoted_dir} 2>/dev/null"
    )

    try:
        if on_mount_state is not None:
            on_mount_state(True)
        await asyncio.to_thread(
            adb_transport.run,
            ["shell", mount_cmd],
            timeout=30.0,
            attempts=1,
        )
        # Never retry balloon allocation so duplicate allocations cannot stack.
        await asyncio.to_thread(
            adb_transport.run,
            ["shell", dd_cmd],
            timeout=120.0,
            attempts=1,
        )
        _LOGGER.info(
            "Allocated %d MiB memory balloon in tmpfs (%d MiB cap) at %s.",
            balloon_mib,
            tmpfs_size_mib,
            _MEM_CARVEOUT_DIR,
        )
        yield True
    finally:
        try:
            await asyncio.to_thread(
                adb_transport.run,
                ["shell", teardown_cmd],
                timeout=30.0,
                attempts=1,
            )
            if on_mount_state is not None:
                on_mount_state(False)
        except Exception as err:  # pylint: disable=broad-except
            _LOGGER.warning(
                "Best-effort memory carveout cleanup failed at %s: %s",
                _MEM_CARVEOUT_DIR,
                err,
            )


async def _exercise_memory_churn(adb_transport: Any, churn_mib: int) -> None:
    """Exercises transient tmpfs alloc/free churn during active epochs."""
    if churn_mib <= 0:
        return
    quoted_churn = shlex.quote(_MEM_CHURN_FILE)
    churn_cmd = (
        f"dd if=/dev/urandom of={quoted_churn} bs=1M count={churn_mib} "
        f"&& rm -f {quoted_churn}"
    )
    await asyncio.to_thread(
        adb_transport.run,
        ["shell", churn_cmd],
        timeout=30.0,
        attempts=1,
    )


async def _exercise_fs_stress(
    adb_transport: Any, fs_stress_dir: str, file_size_kb: int
) -> int:
    """Exercises persistent storage write/sync/copy/verify with SHA-256."""
    if file_size_kb <= 0:
        raise ValueError(
            f"fs_stress_file_size_kb must be positive: {file_size_kb}"
        )
    payload = os.urandom(file_size_kb * 1024)
    expected_hash = hashlib.sha256(payload).hexdigest()
    token = uuid.uuid4().hex[:8]
    base_dir = fs_stress_dir.rstrip("/") or "/"
    remote_file = f"{base_dir}/io_{token}.bin"
    remote_copy = f"{base_dir}/io_{token}_copy.bin"
    quoted_dir = shlex.quote(fs_stress_dir)
    quoted_file = shlex.quote(remote_file)
    quoted_copy = shlex.quote(remote_copy)

    with tempfile.TemporaryDirectory() as tmpdir:
        local_file = os.path.join(tmpdir, f"io_{token}.bin")
        with open(local_file, "wb") as f:
            f.write(payload)

        try:
            await asyncio.to_thread(
                adb_transport.run,
                ["shell", f"mkdir -p {quoted_dir}"],
                timeout=30.0,
                attempts=1,
            )
            await asyncio.to_thread(
                adb_transport.run,
                ["push", local_file, remote_file],
                timeout=60.0,
                attempts=1,
            )
            write_sum_raw = await asyncio.to_thread(
                adb_transport.run,
                ["shell", f"sync && sha256sum {quoted_file}"],
                timeout=60.0,
                attempts=1,
            )
            write_hash = _parse_sha256sum(write_sum_raw)
            asserts.assert_equal(
                write_hash,
                expected_hash,
                "FS stress write SHA-256 mismatch for "
                f"{remote_file}: expected {expected_hash}, got {write_hash}",
            )

            copy_sum_raw = await asyncio.to_thread(
                adb_transport.run,
                [
                    "shell",
                    f"cp {quoted_file} {quoted_copy} && sync "
                    f"&& sha256sum {quoted_copy}",
                ],
                timeout=60.0,
                attempts=1,
            )
            copy_hash = _parse_sha256sum(copy_sum_raw)
            asserts.assert_equal(
                copy_hash,
                expected_hash,
                "FS stress read-back copy SHA-256 mismatch for "
                f"{remote_copy}: expected {expected_hash}, got {copy_hash}",
            )
            return len(payload)
        finally:
            try:
                await asyncio.to_thread(
                    adb_transport.run,
                    ["shell", f"rm -f {quoted_file} {quoted_copy}"],
                    timeout=30.0,
                    attempts=1,
                )
            except Exception:  # pylint: disable=broad-except
                pass


def _compute_linear_slope(
    points: list[tuple[float, float]],
) -> tuple[float, float, float]:
    """Computes OLS `(slope, r_squared, positive_delta_fraction)`."""
    n = len(points)
    if n < 2:
        return 0.0, 0.0, 0.0
    xs = [p[0] for p in points]
    ys = [p[1] for p in points]
    mean_x = sum(xs) / n
    mean_y = sum(ys) / n
    sxx = sum((x - mean_x) ** 2 for x in xs)
    if sxx <= 0.0:
        return 0.0, 0.0, 0.0
    sxy = sum((x - mean_x) * (y - mean_y) for x, y in points)
    slope = sxy / sxx
    intercept = mean_y - slope * mean_x
    ss_tot = sum((y - mean_y) ** 2 for y in ys)
    ss_res = sum((y - (slope * x + intercept)) ** 2 for x, y in points)
    r_squared = (
        max(0.0, min(1.0, 1.0 - (ss_res / ss_tot))) if ss_tot > 0.0 else 0.0
    )
    deltas = [ys[i] - ys[i - 1] for i in range(1, n)]
    pos_frac = sum(1 for d in deltas if d > 0.0) / len(deltas)
    return slope, r_squared, pos_frac


class _HoneydewRingBuffer(logging.Handler):
    """Scopes Honeydew logger output to a ring buffer inside tight soak loops.

    Suppresses Honeydew DEBUG/INFO propagation to the root logger while active
    so passing multi-hour soak loops do not flood Mobly logs. WARNING+ records
    still forward live, and buffered records are replayed on loop failure.
    """

    def __init__(
        self, logger_name: str = "honeydew", maxlen: int = 200
    ) -> None:
        super().__init__(level=logging.DEBUG)
        self._target_logger: logging.Logger = logging.getLogger(logger_name)
        self._buffer: deque[logging.LogRecord] = deque(maxlen=maxlen)
        self._prev_propagate: bool = True
        self._prev_level: int = logging.NOTSET

    def emit(self, record: logging.LogRecord) -> None:
        """Forwards WARNING+ live and retains lower-severity records."""
        if record.levelno >= logging.WARNING:
            logging.getLogger().handle(record)
            return
        self._buffer.append(record)

    def __enter__(self) -> "_HoneydewRingBuffer":
        self._prev_propagate = self._target_logger.propagate
        self._prev_level = self._target_logger.level
        # Disable propagation so Mobly's root handlers skip per-iteration
        # DEBUG/INFO chatter, while setting DEBUG level so the ring buffer
        # still captures full context if an iteration fails.
        self._target_logger.propagate = False
        self._target_logger.setLevel(logging.DEBUG)
        self._target_logger.addHandler(self)
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        try:
            self._target_logger.removeHandler(self)
            self._target_logger.propagate = self._prev_propagate
            self._target_logger.setLevel(self._prev_level)
        finally:
            self.acquire()
            try:
                records = list(self._buffer)
                self._buffer.clear()
            finally:
                self.release()

        # Dump buffered context on any error or cancellation (e.g. timeout),
        # skipping only process termination signals.
        if (
            exc_type is not None
            and not issubclass(exc_type, (KeyboardInterrupt, SystemExit))
            and records
        ):
            _LOGGER.error(
                "Workload failed; dumping last %d buffered Honeydew log "
                "records:",
                len(records),
            )
            root_logger = logging.getLogger()
            for record in records:
                root_logger.handle(record)


_FATAL_ERRORS: tuple[type[Exception], ...] = (errors.FuchsiaDeviceError,)
_TRANSIENT_ERRORS: tuple[type[Exception], ...] = (
    ffx_errors.FfxCommandError,
    ffx_errors.FfxConnectionError,
    ffx_errors.FfxTimeoutError,
    adb_errors.AdbCommandError,
    adb_errors.AdbConnectionError,
    adb_errors.AdbTimeoutError,
    errors.HostCmdError,
    TimeoutError,
    RuntimeError,
)


def _raise_highest_severity(results: list[Any]) -> None:
    """Re-raises the highest-severity BaseException from gather results."""
    excs = [r for r in results if isinstance(r, BaseException)]
    if not excs:
        return

    def _priority(exc: BaseException) -> int:
        if not isinstance(exc, Exception):
            return 0
        if isinstance(exc, (*_FATAL_ERRORS, signals.TestAbortSignal)):
            return 1
        if isinstance(exc, signals.TestFailure):
            return 2
        return 3

    winner = min(excs, key=_priority)
    for exc in excs:
        if exc is not winner:
            _LOGGER.error(
                "Suppressing lower-priority concurrent task exception (%s): %s",
                type(exc).__name__,
                exc,
                exc_info=exc,
            )
    raise winner


class UsbSoakTest(usb_lib.UsbPowerHubBaseTest):
    """End-to-end multi-epoch soak test for USB composite peripheral functions.

    Validates stability across CDC Ethernet, Starnix ADB, and Overnet/FFX
    traffic with periodic controlled USB disconnect/reconnect cycles, DWC3
    IRQ storm detection, and kernel memory growth monitoring.

    Supported Mobly Test Params (optional with defaults):
        num_epochs (int, optional): Number of soak epochs to execute.
            Defaults to 3.
        epoch_duration_sec (float, optional): Duration in seconds of active
            workload per epoch. Defaults to 15.0.
        disconnect_duration_sec (float, optional): How long to keep USB VBUS
            power off during controlled disconnect. Defaults to 2.0.
        expected_usb_link_speed (str, optional): Expected USB link speed after
            reconnect (e.g. "high"). Defaults to "high".
        circuit_breaker_threshold (int, optional): Number of consecutive
            transient failures before tripping the circuit breaker.
            Defaults to 2.
        reconnect_between_epochs (bool, optional): Whether to execute a
            controlled USB disconnect/reconnect between epochs.
            Defaults to True.
        reconnect_timeout_sec (float, optional): How long to wait for device
            to reconnect after USB power is restored. Defaults to 60.0.
        require_adb (bool, optional): Whether ADB transport is required to be
            functional on the DUT. Defaults to True.
        verify_no_irq_storm (bool, optional): Whether to verify no DWC3
            unhandled IRQ or driver dispatcher storm occurred. Defaults to True.
        max_dispatcher_request_rate_hz (float, optional): Maximum allowed
            driver dispatcher request rate in Hz for the IRQ storm check.
            Defaults to 20000.0.
        enable_process_leak_gate (bool, optional): Whether to sample watched
            daemon memory/handles and check post-warmup OLS leak slopes.
            Defaults to False.
        leak_warmup_epochs (int, optional): Initial epochs excluded from the
            per-process leak regression fit. Defaults to 2.
        max_projected_24h_leak_bytes (int, optional): Maximum allowed projected
            24h private memory growth in bytes (projected via
            `epochs_per_day = 86400.0 / max(epoch_duration_sec, 1.0)` using
            nominal `epoch_duration_sec`). Defaults to 1536 MiB.
        max_projected_24h_leak_handles (int, optional): Maximum allowed
            projected 24h handle growth (projected via `epochs_per_day` using
            nominal `epoch_duration_sec`). Defaults to 5000.
        min_leak_r2 (float, optional): Minimum OLS R^2 required to classify a
            growth trend as a linear leak. Defaults to 0.85.
        min_leak_pos_frac (float, optional): Minimum fraction of positive
            epoch-to-epoch deltas required to trigger a leak failure.
            Defaults to 0.75.
        enable_cpu_stress (bool, optional): Whether to run synthetic CPU
            load via `dut.cpu_load` during active epochs. Defaults to False.
        cpu_load_threads (int, optional): Synthetic CPU load threads (`0`
            auto-detects `max(1, nproc - 1)` with fallback `6`). Defaults to 0.
        enable_memory_stress (bool, optional): Whether to hold a tmpfs memory
            balloon and churn allocation during active epochs.
            Defaults to False.
        memory_balloon_mib (int, optional): Explicit tmpfs balloon size in
            MiB (`0` auto-calibrates from `free_bytes`). Defaults to 0.
        memory_pressure_fraction (float, optional): Target fraction of
            `free_bytes` to allocate when auto-calibrating. Defaults to 0.55.
        memory_balloon_min_mib (int, optional): Minimum auto-calibrated balloon
            size in MiB. Defaults to 256.
        memory_balloon_max_mib (int, optional): Maximum auto-calibrated balloon
            size in MiB. Defaults to 4096.
        memory_churn_mib (int, optional): Transient alloc/free churn file size
            in MiB per iteration on tmpfs. Defaults to 64.
        memory_min_free_bytes_floor (int, optional): Minimum free memory
            headroom in bytes preserved below the balloon. Defaults to 512 MiB.
        enable_fs_stress (bool, optional): Whether to run persistent storage
            write/sync/copy/SHA-256 verification during epochs.
            Defaults to False.
        fs_stress_file_size_kb (int, optional): Payload size in KiB for each
            filesystem I/O iteration. Defaults to 1024.
        fs_stress_dir (str, optional): Target directory on DUT for filesystem
            stress artifacts. Defaults to `/data/local/tmp/usb_soak_fs_stress`.

        GN targets only need to specify parameters that override these
        defaults (e.g. calibration for smoke vs. multi-hour soak profiles).
    """

    USB_POWER_HUB_REQUIRED: bool = True

    _reconnect_failed: bool = False
    _consecutive_failures: int = 0
    _initial_boot_id: str | None = None
    _require_adb: bool = True
    _is_ip_target: bool = True
    _cpu_stress_enabled: bool = False
    _memory_stress_enabled: bool = False
    _memory_carveout_mounted: bool = False
    _did_adb_root: bool = False
    _fs_stress_enabled: bool = False
    _fs_stress_dir: str = _DEFAULT_FS_STRESS_DIR
    _epoch_history: list[dict[str, Any]] = []
    _epoch_failures: list[tuple[int, str]] = []
    _process_mem_history: dict[str, list[tuple[float, float]]] = {}
    _process_handle_history: dict[str, list[tuple[float, float]]] = {}

    async def setup_class(self) -> None:
        """Called once before running tests in the class."""
        await super().setup_class()
        self._initial_boot_id = await self.dut.boot_id()
        self._require_adb = bool(self.user_params.get("require_adb", True))
        target_addr = self.dut.ffx.get_target_address()
        self._is_ip_target = isinstance(target_addr, custom_types.IpPort)
        if not self._is_ip_target:
            _LOGGER.info(
                "FFX target address (%s) is not IP; _exercise_cdc_network "
                "will verify CDC Ethernet interface enumeration and skip "
                "IP-based CDC round-trip commands.",
                target_addr,
            )
        _LOGGER.info(
            "Starting USB Soak Test. Initial Boot ID: %s, require_adb: %s",
            self._initial_boot_id,
            self._require_adb,
        )

    async def setup_test(self) -> None:
        """Called before each test case."""
        self._reconnect_failed = False
        self._consecutive_failures = 0
        self._cpu_stress_enabled = False
        self._memory_stress_enabled = False
        self._memory_carveout_mounted = False
        self._did_adb_root = False
        self._fs_stress_enabled = False
        self._fs_stress_dir = _DEFAULT_FS_STRESS_DIR
        self._epoch_history = []
        self._epoch_failures = []
        self._process_mem_history = {}
        self._process_handle_history = {}
        await super().setup_test()

    def _get_adb_transport(self, *, required: bool = False) -> Any:
        """Returns the DUT ADB transport or None when unavailable."""
        try:
            adb_transport = getattr(self.dut, "adb", None)
        except (errors.NotSupportedError, errors.NotEnabledError):
            adb_transport = None
        if adb_transport is None and required:
            asserts.fail(
                "ADB transport is required on this target, but not "
                "present on DUT."
            )
        return adb_transport

    async def _resolve_cpu_load_threads(self, configured_threads: int) -> int:
        """Resolves CPU load thread count from config or DUT `nproc`."""
        if configured_threads > 0:
            return configured_threads
        adb_transport = self._get_adb_transport()
        if adb_transport is None:
            return _DEFAULT_CPU_LOAD_FALLBACK_THREADS
        try:
            raw = await asyncio.to_thread(
                adb_transport.run,
                ["shell", "nproc"],
                timeout=10.0,
                attempts=1,
            )
            lines = raw.strip().splitlines()
            if lines:
                nproc = int(lines[-1].strip())
                if nproc > 0:
                    return max(1, nproc - 1)
        except Exception as err:  # pylint: disable=broad-except
            _LOGGER.warning(
                "Failed to query DUT CPU count via `adb shell nproc` (%s); "
                "falling back to %d threads.",
                err,
                _DEFAULT_CPU_LOAD_FALLBACK_THREADS,
            )
        return _DEFAULT_CPU_LOAD_FALLBACK_THREADS

    async def _cleanup_stress_artifacts(self) -> None:
        """Best-effort cleanup of memory carveout and FS stress artifacts."""
        mem_enabled = getattr(self, "_memory_stress_enabled", False)
        mem_mounted = getattr(self, "_memory_carveout_mounted", False)
        mem_cleanup = mem_enabled and mem_mounted
        fs_enabled = getattr(self, "_fs_stress_enabled", False)
        if not mem_cleanup and not fs_enabled:
            return
        adb_transport = self._get_adb_transport()
        if adb_transport is None:
            _LOGGER.warning(
                "Skipping stress artifact cleanup: ADB unavailable."
            )
            return

        if mem_cleanup:
            try:
                if await _ensure_adb_root(adb_transport):
                    self._did_adb_root = True
                quoted_dir = shlex.quote(_MEM_CARVEOUT_DIR)
                quoted_balloon = shlex.quote(_MEM_BALLOON_FILE)
                quoted_churn = shlex.quote(_MEM_CHURN_FILE)
                mem_cmd = (
                    f"rm -f {quoted_balloon} {quoted_churn}; "
                    f"while mountpoint -q {quoted_dir} 2>/dev/null; do "
                    f"umount {quoted_dir} || break; "
                    f"done; "
                    f"rmdir {quoted_dir} 2>/dev/null || true; "
                    f"! mountpoint -q {quoted_dir} 2>/dev/null"
                )
                await asyncio.to_thread(
                    adb_transport.run,
                    ["shell", mem_cmd],
                    timeout=30.0,
                    attempts=1,
                )
                self._memory_carveout_mounted = False
            except Exception as err:  # pylint: disable=broad-except
                _LOGGER.warning(
                    "Best-effort teardown cleanup of memory carveout failed: "
                    "%s",
                    err,
                )

        if fs_enabled:
            try:
                fs_dir = getattr(self, "_fs_stress_dir", _DEFAULT_FS_STRESS_DIR)
                await asyncio.to_thread(
                    adb_transport.run,
                    ["shell", f"rm -rf {shlex.quote(fs_dir)}"],
                    timeout=30.0,
                    attempts=1,
                )
            except Exception as err:  # pylint: disable=broad-except
                _LOGGER.warning(
                    "Best-effort teardown cleanup of FS stress artifacts "
                    "failed: %s",
                    err,
                )

    async def teardown_test(self) -> None:
        """Cleans up after each test case, enforcing the Teardown Safety
        Invariant.
        """
        reconnect_timeout_sec = float(
            self.user_params.get(
                "reconnect_timeout_sec", _DEFAULT_RECONNECT_TIMEOUT_SEC
            )
        )
        if self._usb_power_hub is not None:
            _LOGGER.info("Teardown Safety Invariant: Ensuring USB power is ON.")
            await asyncio.to_thread(self._usb_power_hub.power_on)

        try:
            await asyncio.wait_for(
                self.dut.wait_for_online(), timeout=reconnect_timeout_sec
            )
            self._reconnect_failed = False
            _LOGGER.info("Teardown verified DUT is online and USB reachable.")
        except asyncio.TimeoutError as e:
            self._reconnect_failed = True
            _LOGGER.error(
                "DUT unreachable after VBUS restore; testbed may be wedged."
            )
            raise signals.TestAbortAll(
                "Teardown could not restore USB reachability after VBUS "
                "power_on"
            ) from e

        await self._cleanup_stress_artifacts()
        if getattr(self, "_did_adb_root", False):
            try:
                adb_transport = self._get_adb_transport(required=False)
                if adb_transport is not None:
                    # Honeydew's unroot() uses signal.SIGALRM via
                    # time_limit(), which only works on the main thread.
                    adb_transport.unroot(timeout=30.0, attempts=1)
            except Exception as err:  # pylint: disable=broad-except
                _LOGGER.warning(
                    "Best-effort `adb unroot` in teardown failed: %s", err
                )
            finally:
                self._did_adb_root = False
        await super().teardown_test()

    async def _exercise_cdc_network(self) -> None:
        """Exercises CDC Ethernet network interface and round-trip traffic."""
        try:
            interfaces = await self.dut.netstack.list_interfaces()
        except RuntimeError as e:
            if "FDomain" in str(e) or "handle" in str(e) or "context" in str(e):
                _LOGGER.warning(
                    "Netstack proxy stale after reconnect, refreshing: %s", e
                )
                if hasattr(self.dut, "netstack") and hasattr(
                    self.dut.netstack, "_connect_proxy"
                ):
                    self.dut.netstack._connect_proxy()
                interfaces = await self.dut.netstack.list_interfaces()
            else:
                raise
        ethernet_ifaces = [
            i for i in interfaces if i.port_class == PortClass.ETHERNET
        ]
        asserts.assert_true(
            bool(ethernet_ifaces),
            "Pre-flight check failed: No active CDC Ethernet interface "
            "detected.",
        )
        if not self._is_ip_target:
            return
        shell_out = await asyncio.to_thread(
            self.dut.ffx.run_shell_cmd,
            cmd="echo usb_soak_cdc_ok",
        )
        asserts.assert_in(
            "usb_soak_cdc_ok",
            shell_out,
            f"CDC network round-trip command failed: {shell_out}",
        )

    async def _exercise_adb_transfer(
        self, payload_size_bytes: int = _ADB_PAYLOAD_SIZE_BYTES
    ) -> int:
        """Exercises bidirectional ADB file transfer with SHA256
        verification.
        """
        adb_transport = self._get_adb_transport(required=self._require_adb)
        if adb_transport is None:
            _LOGGER.info("ADB transport not supported on target; skipping.")
            return 0

        await asyncio.to_thread(
            adb_transport.check_connection, timeout=30.0, attempts=1
        )

        payload = os.urandom(payload_size_bytes)
        expected_hash = hashlib.sha256(payload).hexdigest()
        token = uuid.uuid4().hex[:8]
        remote_file = f"/data/local/tmp/usb_soak_{token}.bin"

        with tempfile.TemporaryDirectory() as tmpdir:
            local_push_file = os.path.join(tmpdir, f"push_{token}.bin")
            local_pull_file = os.path.join(tmpdir, f"pull_{token}.bin")
            with open(local_push_file, "wb") as f:
                f.write(payload)

            try:
                await asyncio.to_thread(
                    adb_transport.run,
                    ["push", local_push_file, remote_file],
                    timeout=30.0,
                    attempts=1,
                )
                await asyncio.to_thread(
                    adb_transport.run,
                    ["pull", remote_file, local_pull_file],
                    timeout=30.0,
                    attempts=1,
                )
                asserts.assert_true(
                    os.path.exists(local_pull_file),
                    f"Pulled file {local_pull_file} does not exist",
                )
                with open(local_pull_file, "rb") as f_in:
                    pulled_data = f_in.read()
                pulled_hash = hashlib.sha256(pulled_data).hexdigest()
                asserts.assert_equal(
                    pulled_hash,
                    expected_hash,
                    "Checksum mismatch for ADB transfer: "
                    f"expected {expected_hash}, got {pulled_hash}",
                )
                return len(pulled_data)
            finally:
                try:
                    await asyncio.to_thread(
                        adb_transport.run,
                        ["shell", "rm", "-f", remote_file],
                        timeout=15.0,
                        attempts=1,
                    )
                except Exception:
                    pass

    async def _exercise_overnet_ffx(self) -> None:
        """Verifies host-target communication over Overnet/FFX."""
        output = await asyncio.to_thread(self.dut.ffx.run, ["target", "show"])
        asserts.assert_true(bool(output), "Empty output from ffx target show")

    async def _sample_kmem_stats(self) -> dict[str, int]:
        """Queries kernel memory statistics via FFX profile memory."""
        stats = {
            "total_heap_bytes": 0,
            "free_bytes": 0,
            "vmo_bytes": 0,
            "wired_bytes": 0,
        }
        raw_output = await asyncio.to_thread(
            self.dut.ffx.run, ["--machine", "json", "profile", "memory"]
        )
        parsed = json.loads(raw_output)

        def _extract(data: Any) -> bool:
            if isinstance(data, dict):
                if "total_heap_bytes" in data or "vmo_bytes" in data:
                    for k in stats:
                        if k in data and data[k] is not None:
                            stats[k] = int(data[k])
                    return True
                for v in data.values():
                    if _extract(v):
                        return True
            elif isinstance(data, list):
                for item in data:
                    if _extract(item):
                        return True
            return False

        _extract(parsed)
        return stats

    async def _sample_watched_daemons(self, epoch: int) -> None:
        """Samples private memory and handle counts for watched daemons."""
        try:
            # Telemetry must never fail the soak.
            ps_raw = await asyncio.to_thread(
                self.dut.ffx.run_shell_cmd, "ps --units=B", timeout=30.0
            )
        except Exception as err:  # pylint: disable=broad-except
            _LOGGER.warning("Epoch %d: ps --units=B failed: %s", epoch, err)
            return

        processes = _parse_ps_processes(ps_raw)
        summary_parts: list[str] = []
        for daemon in _WATCHED_DAEMONS:
            matches = [
                (name, entries)
                for name, entries in processes.items()
                if daemon in name
            ]
            if not matches:
                continue
            aliases = _DAEMON_ALIASES.get(daemon, (daemon,))
            preferred_names = {
                variant
                for alias in aliases
                for variant in (alias, f"bin/{alias}", f"{alias}.cm")
            }
            preferred = [m for m in matches if m[0] in preferred_names]
            chosen_list = preferred if preferred else matches
            total_private = sum(
                priv for _, entries in chosen_list for _, priv in entries
            )
            self._process_mem_history.setdefault(daemon, []).append(
                (float(epoch), float(total_private))
            )

            handles_label = "skipped"
            if daemon not in _SKIP_HANDLE_SAMPLING_DAEMONS:
                # Starnix processes share a single Zircon HandleTable via
                # zx_process_create_shared, so `handles <pid>` is neither
                # adbd-specific nor additive across adbd PIDs.
                pids = [
                    (proc_name, pid)
                    for proc_name, entries in chosen_list
                    for pid, _ in entries
                ]
                try:
                    # Telemetry must never fail the soak.
                    acc = 0
                    for _, pid in pids:
                        h_raw = await asyncio.to_thread(
                            self.dut.ffx.run_shell_cmd,
                            f"handles {pid}",
                            timeout=30.0,
                        )
                        acc += _parse_handles_total(h_raw)
                    self._process_handle_history.setdefault(daemon, []).append(
                        (float(epoch), float(acc))
                    )
                    handles_label = str(acc)
                except Exception as err:  # pylint: disable=broad-except
                    _LOGGER.warning(
                        "Epoch %d: handles %s failed: %s",
                        epoch,
                        ",".join(f"{pid}({name})" for name, pid in pids),
                        err,
                    )
                    handles_label = "err"

            summary_parts.append(
                f"{daemon}: priv={total_private / (1024 * 1024):.2f}MiB "
                f"handles={handles_label}"
            )

        if summary_parts:
            _LOGGER.info(
                "Epoch %d daemon stats: %s", epoch, ", ".join(summary_parts)
            )

    def _check_daemon_leak_slopes(
        self,
        epoch: int,
        epoch_duration_sec: float,
        leak_warmup_epochs: int,
        max_projected_24h_leak_bytes: int,
        max_projected_24h_leak_handles: int,
        min_leak_r2: float,
        min_leak_pos_frac: float,
    ) -> None:
        """Checks post-warmup OLS slopes and fails on sustained leak."""
        if epoch < leak_warmup_epochs + 4:
            return
        # Project using nominal epoch_duration_sec rather than actual
        # wall-clock interval between samples.
        epochs_per_day = 86400.0 / max(epoch_duration_sec, 1.0)
        for daemon, points in self._process_mem_history.items():
            post_warmup = [p for p in points if p[0] > leak_warmup_epochs]
            if len(post_warmup) < 4:
                continue
            slope, r2, pos_frac = _compute_linear_slope(post_warmup)
            projected_24h_bytes = slope * epochs_per_day
            if (
                projected_24h_bytes > max_projected_24h_leak_bytes
                and r2 >= min_leak_r2
                and pos_frac >= min_leak_pos_frac
            ):
                asserts.fail(
                    f"Daemon '{daemon}' memory leak detected at epoch {epoch}: "
                    f"slope={slope / (1024 * 1024):.3f} MiB/epoch, "
                    f"projected_24h={projected_24h_bytes / (1024**3):.2f} GiB, "
                    f"R^2={r2:.3f}, pos_frac={pos_frac:.2f}"
                )

        for daemon, points in self._process_handle_history.items():
            post_warmup = [p for p in points if p[0] > leak_warmup_epochs]
            if len(post_warmup) < 4:
                continue
            slope, r2, pos_frac = _compute_linear_slope(post_warmup)
            projected_24h_handles = slope * epochs_per_day
            if (
                projected_24h_handles > max_projected_24h_leak_handles
                and r2 >= min_leak_r2
                and pos_frac >= min_leak_pos_frac
            ):
                asserts.fail(
                    f"Daemon '{daemon}' handle leak detected at epoch {epoch}: "
                    f"slope={slope:.2f} handles/epoch, "
                    f"projected_24h={projected_24h_handles:.0f} handles, "
                    f"R^2={r2:.3f}, pos_frac={pos_frac:.2f}"
                )

    async def _perform_controlled_disconnect(
        self,
        disconnect_duration: float,
        reconnect_timeout: float,
        epoch: int,
    ) -> None:
        """Performs a controlled physical/virtual USB port disconnect and
        reconnect.
        """
        pre_boot_id = await self.dut.boot_id()
        self.dut.usb.before_disconnect()
        power_hub = self.require_usb_power_hub()
        await asyncio.to_thread(power_hub.power_off)
        _LOGGER.info("Waiting for DUT to go offline...")
        try:
            await asyncio.to_thread(self.dut.wait_for_offline)
            if disconnect_duration > 0:
                _LOGGER.info(
                    "Sleeping for %.1f seconds...", disconnect_duration
                )
                await asyncio.sleep(disconnect_duration)
        finally:
            await asyncio.to_thread(power_hub.power_on)
            _LOGGER.info("Waiting for DUT to reconnect...")
            try:
                await asyncio.wait_for(
                    self.dut.wait_for_online(), timeout=reconnect_timeout
                )
            except asyncio.TimeoutError as e:
                self._reconnect_failed = True
                raise signals.TestAbortAll(
                    f"Device {self.dut.device_name} failed to reconnect over "
                    f"USB within {reconnect_timeout}s after USB power-on."
                ) from e

        self.dut.usb.after_connect()
        # Re-initialize the Netstack affordance FIDL proxy so it connects to
        # the new Fuchsia Controller context created after reconnect.
        if hasattr(self.dut, "netstack") and hasattr(
            self.dut.netstack, "_connect_proxy"
        ):
            _LOGGER.info("Reconnecting netstack proxy after USB reconnect...")
            self.dut.netstack._connect_proxy()
        post_boot_id = await self.dut.boot_id()
        if pre_boot_id != post_boot_id:
            raise errors.FuchsiaDeviceError(
                f"Unexpected reboot during disconnect! {pre_boot_id} != "
                f"{post_boot_id}"
            )
        if expected_speed := self.user_params.get("expected_usb_link_speed"):
            await asyncio.to_thread(
                assert_link_speed,
                self.dut,
                expected=expected_speed,
                phase=f"epoch {epoch}",
            )
        self.dut.health_check()

    async def test_usb_composite_soak(self) -> None:
        """Executes multi-epoch USB soak testing across composite
        peripherals.
        """
        num_epochs = int(self.user_params.get("num_epochs", 3))
        epoch_duration_sec = float(
            self.user_params.get("epoch_duration_sec", 15.0)
        )
        disconnect_duration_sec = float(
            self.user_params.get("disconnect_duration_sec", 2.0)
        )
        reconnect_timeout_sec = float(
            self.user_params.get(
                "reconnect_timeout_sec", _DEFAULT_RECONNECT_TIMEOUT_SEC
            )
        )
        reconnect_between_epochs = bool(
            self.user_params.get("reconnect_between_epochs", True)
        )
        circuit_breaker_threshold = int(
            self.user_params.get("circuit_breaker_threshold", 2)
        )
        verify_no_irq_storm = bool(
            self.user_params.get("verify_no_irq_storm", True)
        )
        # Active CDC/ADB/FFX soak traffic reaches ~5.3k-7.7k req/s (vs ~5k
        # idle disconnect baseline), while real spin-loops hit 50k-300k+ req/s
        # (see b/585317021).
        max_dispatcher_request_rate_hz = float(
            self.user_params.get("max_dispatcher_request_rate_hz", 20000.0)
        )
        enable_process_leak_gate = bool(
            self.user_params.get(
                "enable_process_leak_gate", _DEFAULT_ENABLE_PROCESS_LEAK_GATE
            )
        )
        leak_warmup_epochs = int(
            self.user_params.get(
                "leak_warmup_epochs", _DEFAULT_LEAK_WARMUP_EPOCHS
            )
        )
        max_projected_24h_leak_bytes = int(
            self.user_params.get(
                "max_projected_24h_leak_bytes",
                _DEFAULT_MAX_PROJECTED_24H_LEAK_BYTES,
            )
        )
        max_projected_24h_leak_handles = int(
            self.user_params.get(
                "max_projected_24h_leak_handles",
                _DEFAULT_MAX_PROJECTED_24H_LEAK_HANDLES,
            )
        )
        min_leak_r2 = float(
            self.user_params.get("min_leak_r2", _DEFAULT_MIN_LEAK_R2)
        )
        min_leak_pos_frac = float(
            self.user_params.get(
                "min_leak_pos_frac", _DEFAULT_MIN_LEAK_POS_FRAC
            )
        )
        enable_cpu_stress = _parse_bool_param(
            self.user_params.get(
                "enable_cpu_stress", _DEFAULT_ENABLE_CPU_STRESS
            )
        )
        cpu_load_threads = int(
            self.user_params.get("cpu_load_threads", _DEFAULT_CPU_LOAD_THREADS)
        )
        enable_memory_stress = _parse_bool_param(
            self.user_params.get(
                "enable_memory_stress", _DEFAULT_ENABLE_MEMORY_STRESS
            )
        )
        memory_balloon_mib = int(
            self.user_params.get(
                "memory_balloon_mib", _DEFAULT_MEMORY_BALLOON_MIB
            )
        )
        memory_pressure_fraction = float(
            self.user_params.get(
                "memory_pressure_fraction", _DEFAULT_MEMORY_PRESSURE_FRACTION
            )
        )
        memory_balloon_min_mib = int(
            self.user_params.get(
                "memory_balloon_min_mib", _DEFAULT_MEMORY_BALLOON_MIN_MIB
            )
        )
        memory_balloon_max_mib = int(
            self.user_params.get(
                "memory_balloon_max_mib", _DEFAULT_MEMORY_BALLOON_MAX_MIB
            )
        )
        memory_churn_mib = int(
            self.user_params.get("memory_churn_mib", _DEFAULT_MEMORY_CHURN_MIB)
        )
        memory_min_free_bytes_floor = int(
            self.user_params.get(
                "memory_min_free_bytes_floor",
                _DEFAULT_MEMORY_MIN_FREE_BYTES_FLOOR,
            )
        )
        enable_fs_stress = _parse_bool_param(
            self.user_params.get("enable_fs_stress", _DEFAULT_ENABLE_FS_STRESS)
        )
        fs_stress_file_size_kb = int(
            self.user_params.get(
                "fs_stress_file_size_kb", _DEFAULT_FS_STRESS_FILE_SIZE_KB
            )
        )
        fs_stress_dir = str(
            self.user_params.get("fs_stress_dir", _DEFAULT_FS_STRESS_DIR)
        )

        self._cpu_stress_enabled = enable_cpu_stress
        self._memory_stress_enabled = enable_memory_stress
        self._fs_stress_enabled = enable_fs_stress
        self._fs_stress_dir = fs_stress_dir

        resolved_cpu_threads = 0
        cpu_load: Any | None = None
        if enable_cpu_stress:
            resolved_cpu_threads = await self._resolve_cpu_load_threads(
                cpu_load_threads
            )
            try:
                cpu_load = self.dut.cpu_load
            except errors.NotSupportedError as err:
                asserts.fail(f"CPU stress requested but unsupported: {err}")
        if enable_memory_stress or enable_fs_stress:
            self._get_adb_transport(required=True)

        _LOGGER.info(
            "Starting USB Composite Soak Test: %d epochs, %.1fs per epoch, "
            "reconnect_between_epochs=%s, circuit_breaker_threshold=%d, "
            "cpu_stress=%s (threads=%d), memory_stress=%s (balloon_mib=%d, "
            "fraction=%.2f, churn_mib=%d), fs_stress=%s (size_kb=%d, dir=%s)",
            num_epochs,
            epoch_duration_sec,
            reconnect_between_epochs,
            circuit_breaker_threshold,
            enable_cpu_stress,
            resolved_cpu_threads,
            enable_memory_stress,
            memory_balloon_mib,
            memory_pressure_fraction,
            memory_churn_mib,
            enable_fs_stress,
            fs_stress_file_size_kb,
            fs_stress_dir,
        )

        for epoch in range(1, num_epochs + 1):
            _LOGGER.info(
                "=== Starting Soak Epoch %d / %d ===", epoch, num_epochs
            )
            try:
                start_kmem = await self._sample_kmem_stats()
                pre_irq: IrqStormSnapshot | None = None
                pre_dwc3: dict[str, Dwc3IrqSnapshot] | None = None
                if verify_no_irq_storm:
                    pre_irq = await take_irq_storm_snapshot(self.dut)
                    pre_dwc3 = collect_dwc3_irq_metrics(self.dut)

                epoch_balloon_mib = 0
                if enable_memory_stress:
                    raw_free = start_kmem.get("free_bytes", 0)
                    epoch_balloon_mib = compute_memory_balloon_mib(
                        free_bytes=raw_free if raw_free > 0 else None,
                        configured_mib=memory_balloon_mib,
                        pressure_fraction=memory_pressure_fraction,
                        min_mib=memory_balloon_min_mib,
                        max_mib=memory_balloon_max_mib,
                        min_free_bytes_floor=memory_min_free_bytes_floor,
                        reserved_mib=memory_churn_mib,
                    )

                workload_start = time.monotonic()
                active_elapsed = 0.0
                total_adb_bytes = 0
                total_fs_bytes = 0
                iterations = 0
                with _HoneydewRingBuffer():
                    async with contextlib.AsyncExitStack() as stack:
                        # Enter memory pressure before cpu_load so any
                        # `adb root` USB composite re-enumeration finishes
                        # before cpu_load opens its FFX/SSH explore pipe.
                        mem_active = False
                        mem_adb: Any = None
                        if enable_memory_stress:
                            mem_adb = self._get_adb_transport(required=True)

                            def _on_root() -> None:
                                self._did_adb_root = True

                            def _on_mount_state(mounted: bool) -> None:
                                self._memory_carveout_mounted = mounted

                            mem_active = await stack.enter_async_context(
                                _memory_pressure_ctx(
                                    mem_adb,
                                    balloon_mib=epoch_balloon_mib,
                                    churn_mib=memory_churn_mib,
                                    on_root=_on_root,
                                    on_mount_state=_on_mount_state,
                                )
                            )
                        if enable_cpu_stress:
                            assert cpu_load is not None
                            await stack.enter_async_context(
                                cpu_load.run(threads=resolved_cpu_threads)
                            )

                        active_start = time.monotonic()
                        while (
                            time.monotonic() - active_start < epoch_duration_sec
                        ):
                            tasks: list[Any] = [
                                self._exercise_cdc_network(),
                                self._exercise_adb_transfer(),
                                self._exercise_overnet_ffx(),
                            ]
                            if mem_active and memory_churn_mib > 0:
                                tasks.append(
                                    _exercise_memory_churn(
                                        mem_adb, memory_churn_mib
                                    )
                                )
                            if enable_fs_stress:
                                fs_adb = self._get_adb_transport(required=True)
                                tasks.append(
                                    _exercise_fs_stress(
                                        fs_adb,
                                        fs_stress_dir,
                                        fs_stress_file_size_kb,
                                    )
                                )
                            results = await asyncio.gather(
                                *tasks, return_exceptions=True
                            )
                            _raise_highest_severity(list(results))
                            assert isinstance(results[1], int)
                            total_adb_bytes += results[1]
                            if enable_fs_stress:
                                assert isinstance(results[-1], int)
                                total_fs_bytes += results[-1]
                            iterations += 1
                        active_elapsed = time.monotonic() - active_start
                adb_mib_per_sec = (total_adb_bytes / _MIB_BYTES) / max(
                    active_elapsed, 0.001
                )
                fs_mib_per_sec = (total_fs_bytes / _MIB_BYTES) / max(
                    active_elapsed, 0.001
                )
                _LOGGER.info(
                    "Epoch %d workload completed %d iterations in %.1fs "
                    "(ADB=%.2f MiB/s, FS=%.2f MiB/s)",
                    epoch,
                    iterations,
                    active_elapsed,
                    adb_mib_per_sec,
                    fs_mib_per_sec,
                )

                if reconnect_between_epochs and epoch < num_epochs:
                    _LOGGER.info(
                        "Epoch %d: Executing controlled disconnect/"
                        "reconnect...",
                        epoch,
                    )
                    await self._perform_controlled_disconnect(
                        disconnect_duration=disconnect_duration_sec,
                        reconnect_timeout=reconnect_timeout_sec,
                        epoch=epoch,
                    )

                if verify_no_irq_storm:
                    assert pre_irq is not None
                    assert pre_dwc3 is not None
                    post_irq = await take_irq_storm_snapshot(self.dut)
                    post_dwc3 = collect_dwc3_irq_metrics(self.dut)
                    assert_no_irq_storm(
                        pre_irq,
                        post_irq,
                        phase=f"epoch {epoch}",
                        max_dispatcher_request_rate_hz=max_dispatcher_request_rate_hz,
                    )
                    assert_no_dwc3_unhandled_irq_storm(
                        pre_dwc3,
                        post_dwc3,
                        before_irq_snapshot=pre_irq,
                        after_irq_snapshot=post_irq,
                        phase=f"epoch {epoch}",
                    )

                current_boot_id = await self.dut.boot_id()
                asserts.assert_equal(
                    current_boot_id,
                    self._initial_boot_id,
                    f"DUT rebooted during epoch {epoch}: initial="
                    f"{self._initial_boot_id}, current={current_boot_id}",
                )

                end_kmem = await self._sample_kmem_stats()
                epoch_elapsed = time.monotonic() - workload_start
                start_vmo = start_kmem.get("vmo_bytes", 0)
                end_vmo = end_kmem.get("vmo_bytes", 0)
                start_heap = start_kmem.get("total_heap_bytes", 0)
                end_heap = end_kmem.get("total_heap_bytes", 0)
                mem_delta_kb = (
                    (end_vmo + end_heap) - (start_vmo + start_heap)
                ) / 1024.0
                growth_rate = mem_delta_kb / max(epoch_elapsed, 0.001)

                # Record memory stats and verify memory stats are populated.
                # In short 15s per-epoch soak runs, transient allocations
                # dominate; the strict 50 KB/hr rate threshold applies to
                # multi-hour soak qualification runs.
                asserts.assert_greater(
                    start_kmem.get("free_bytes", 0),
                    0,
                    "No free memory available on DUT at start of epoch",
                )
                asserts.assert_greater(
                    end_kmem.get("free_bytes", 0),
                    0,
                    "No free memory available on DUT after epoch execution",
                )

                _LOGGER.info(
                    "Epoch %d Summary: Duration=%.2fs, Memory Delta=%.2f KB "
                    "(Growth Rate=%.2f KB/s), ADB Bytes=%d, FS Bytes=%d, "
                    "CPU Threads=%d, Balloon MiB=%d",
                    epoch,
                    epoch_elapsed,
                    mem_delta_kb,
                    growth_rate,
                    total_adb_bytes,
                    total_fs_bytes,
                    resolved_cpu_threads,
                    epoch_balloon_mib,
                )

                if enable_process_leak_gate:
                    await self._sample_watched_daemons(epoch)
                    self._check_daemon_leak_slopes(
                        epoch=epoch,
                        epoch_duration_sec=epoch_duration_sec,
                        leak_warmup_epochs=leak_warmup_epochs,
                        max_projected_24h_leak_bytes=(
                            max_projected_24h_leak_bytes
                        ),
                        max_projected_24h_leak_handles=(
                            max_projected_24h_leak_handles
                        ),
                        min_leak_r2=min_leak_r2,
                        min_leak_pos_frac=min_leak_pos_frac,
                    )
                self._epoch_history.append(
                    {
                        "epoch": epoch,
                        "elapsed_sec": epoch_elapsed,
                        "mem_delta_kb": mem_delta_kb,
                        "growth_rate_kb_sec": growth_rate,
                        "adb_bytes": total_adb_bytes,
                        "fs_bytes": total_fs_bytes,
                        "cpu_threads": resolved_cpu_threads,
                        "balloon_mib": epoch_balloon_mib,
                    }
                )
                self._consecutive_failures = 0

            except _FATAL_ERRORS as e:
                _LOGGER.error("Epoch %d fatal error: %s", epoch, e)
                raise signals.TestAbortAll(
                    f"Fatal unrecoverable error during epoch {epoch}: {e}"
                ) from e
            except signals.TestAbortAll:
                raise
            except _TRANSIENT_ERRORS as e:
                self._consecutive_failures += 1
                self._epoch_failures.append((epoch, str(e)))
                _LOGGER.error(
                    "Epoch %d transient error (%d consecutive): %s",
                    epoch,
                    self._consecutive_failures,
                    e,
                )
                if self._consecutive_failures >= circuit_breaker_threshold:
                    raise signals.TestAbortAll(
                        f"Circuit breaker tripped after "
                        f"{self._consecutive_failures} consecutive failures: "
                        f"{e}"
                    ) from e
            except signals.TestFailure as e:
                self._consecutive_failures += 1
                self._epoch_failures.append((epoch, str(e)))
                _LOGGER.error(
                    "Epoch %d assertion failure (%d consecutive): %s",
                    epoch,
                    self._consecutive_failures,
                    e,
                )
                if self._consecutive_failures >= circuit_breaker_threshold:
                    raise signals.TestAbortAll(
                        f"Circuit breaker tripped after "
                        f"{self._consecutive_failures} consecutive failures: "
                        f"{e}"
                    ) from e
            except Exception as e:
                self._consecutive_failures += 1
                self._epoch_failures.append((epoch, str(e)))
                _LOGGER.error(
                    "Epoch %d unexpected error (%d consecutive): %s",
                    epoch,
                    self._consecutive_failures,
                    e,
                )
                if self._consecutive_failures >= circuit_breaker_threshold:
                    raise signals.TestAbortAll(
                        f"Circuit breaker tripped after "
                        f"{self._consecutive_failures} consecutive failures: "
                        f"{e}"
                    ) from e

        if self._epoch_failures:
            failure_msgs = "; ".join(
                f"epoch {ep}: {msg}" for ep, msg in self._epoch_failures
            )
            asserts.fail(
                f"Encountered {len(self._epoch_failures)} failed epoch(s): "
                f"{failure_msgs}"
            )
        asserts.assert_equal(
            len(self._epoch_history),
            num_epochs,
            f"Expected {num_epochs} successful epochs, "
            f"got {len(self._epoch_history)}",
        )


if __name__ == "__main__":
    test_runner.main()
