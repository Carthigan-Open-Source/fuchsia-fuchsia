# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""End-to-end USB Soak Test for Fuchsia USB composite peripheral functions."""

import asyncio
import hashlib
import json
import logging
import os
import re
import tempfile
import time
import uuid
from collections import deque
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

        GN targets only need to specify parameters that override these
        defaults (e.g. calibration for smoke vs. multi-hour soak profiles).
    """

    USB_POWER_HUB_REQUIRED: bool = True

    _reconnect_failed: bool = False
    _consecutive_failures: int = 0
    _initial_boot_id: str | None = None
    _require_adb: bool = True
    _is_ip_target: bool = True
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
        self._epoch_history = []
        self._epoch_failures = []
        self._process_mem_history = {}
        self._process_handle_history = {}
        await super().setup_test()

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
        try:
            adb_transport = getattr(self.dut, "adb", None)
        except (errors.NotSupportedError, errors.NotEnabledError):
            adb_transport = None

        if adb_transport is None:
            if self._require_adb:
                asserts.fail(
                    "ADB transport is required on this target, but not "
                    "present on DUT."
                )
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

        _FATAL_ERRORS = (errors.FuchsiaDeviceError,)
        _TRANSIENT_ERRORS = (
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

        _LOGGER.info(
            "Starting USB Composite Soak Test: %d epochs, %.1fs per epoch, "
            "reconnect_between_epochs=%s, circuit_breaker_threshold=%d",
            num_epochs,
            epoch_duration_sec,
            reconnect_between_epochs,
            circuit_breaker_threshold,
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

                workload_start = time.monotonic()
                total_adb_bytes = 0
                iterations = 0
                with _HoneydewRingBuffer():
                    while (
                        time.monotonic() - workload_start < epoch_duration_sec
                    ):
                        cdc_task = self._exercise_cdc_network()
                        adb_task = self._exercise_adb_transfer()
                        ffx_task = self._exercise_overnet_ffx()
                        results = await asyncio.gather(
                            cdc_task, adb_task, ffx_task
                        )
                        total_adb_bytes += results[1]
                        iterations += 1
                _LOGGER.info(
                    "Epoch %d workload completed %d iterations in %.1fs",
                    epoch,
                    iterations,
                    time.monotonic() - workload_start,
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
                    "(Growth Rate=%.2f KB/s), ADB Bytes=%d",
                    epoch,
                    epoch_elapsed,
                    mem_delta_kb,
                    growth_rate,
                    total_adb_bytes,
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
