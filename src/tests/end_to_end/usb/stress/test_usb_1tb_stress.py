# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""1 TB continuous concurrent USB (CDC Ethernet + ADB) stress test."""

import asyncio
import contextlib
import dataclasses
import hashlib
import importlib
import json
import logging
import math
import os
import pathlib
import stat
import subprocess
import tempfile
import time
from collections.abc import Callable, Mapping
from importlib.resources import as_file, files
from typing import IO, Any

import fuchsia_base_test
import usb_lib
from honeydew import errors
from honeydew.affordances.connectivity.netstack.types import PortClass
from honeydew.typing import custom_types
from mobly import asserts, signals, test_runner
from usb_lib import kernel_memory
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

# Default Mobly test parameters.
_DEFAULT_TARGET_BYTES: int = 1_000_000_000_000  # 1 TB
_DEFAULT_MIN_PER_INTERFACE_BYTES: int = 250_000_000_000  # 250 GB
_DEFAULT_EPOCH_DURATION_SEC: float = 300.0
_DEFAULT_MAX_DURATION_SEC: float = 86_400.0  # 24 hours
_DEFAULT_ADB_CHUNK_SIZE_BYTES: int = 50_000_000  # 50 MB
_DEFAULT_ADB_SPOT_CHECK_SIZE_BYTES: int = 2 * 1024 * 1024  # 2 MiB
_DEFAULT_ADB_TRANSFER_TIMEOUT_SEC: float = 120.0
_DEFAULT_EXPECTED_USB_LINK_SPEED: str = "high"
_DEFAULT_MIN_INTERFACE_THROUGHPUT_MB_PER_SEC: float = 1.0
_DEFAULT_IPERF3_PORT: int = 9001
_DEFAULT_IPERF3_PARALLEL_STREAMS: int = 1
_DEFAULT_RECONNECT_BETWEEN_EPOCHS: bool = False
_DEFAULT_VERIFY_NO_IRQ_STORM: bool = True
# Active concurrent CDC/ADB traffic reaches ~20.2k-25.6k req/s (see
# b/523421422), while real spin-loops hit 50k-300k+ req/s (see b/585317021).
_DEFAULT_MAX_DISPATCHER_REQUEST_RATE_HZ: float = 50_000.0
# Active concurrent CDC/ADB traffic reaches ~7.9k-10.6k irq/s (see
# b/523421422), while unmasked GIC hardware IRQ storms fire at 60k-500k irq/s
# (see usb_lib/irq_storm.py).
_DEFAULT_MAX_HW_IRQ_RATE_HZ: float = 20_000.0
_DEFAULT_MAX_DWC3_UNHANDLED_IRQ_DELTA: int = 100

# Operational timeouts and device paths.
_CDC_ROUTING_TIMEOUT_SEC: float = 60.0
_CDC_ROUTING_POLL_INTERVAL_SEC: float = 0.5
_ADB_CONNECTION_TIMEOUT_SEC: float = 30.0
_ADB_CLEANUP_TIMEOUT_SEC: float = 15.0
_FFX_PROBE_TIMEOUT_SEC: float = 5.0
_FFX_SHELL_TIMEOUT_SEC: float = 10.0
_NETSTACK_CALL_TIMEOUT_SEC: float = 10.0
_IPERF3_SERVER_READY_TIMEOUT_SEC: float = 15.0
_IPERF3_SERVER_POLL_INTERVAL_SEC: float = 0.25
_IPERF3_SERVER_STOP_TIMEOUT_SEC: float = 5.0
_IPERF3_CONNECT_TIMEOUT_MS: int = 30_000
_IPERF3_EPOCH_TIMEOUT_PADDING_SEC: float = 120.0
_RAM_DISK_DIR: str = "/dev/shm"
_DEVICE_PULL_PATH: str = "/tmp/usb_1tb_stress_pull.bin"
_DEVICE_SPOT_PATH: str = "/tmp/usb_1tb_stress_spot.bin"
_BYTES_PER_MB: float = 1_000_000.0
_BYTES_PER_GB: float = 1_000_000_000.0
_MIN_DURATION_SEC: float = 1e-6

_USB_CDC_FUNCTION_INSPECT_SELECTOR: str = (
    r"bootstrap/*-drivers\:*:root/usb-cdc-function"
)
_CDC_INSPECT_COUNTER_KEYS: frozenset[str] = frozenset(
    {
        "failed_bytes_tx",
        "failed_bytes_rx",
        "cancelled",
        "NoQueue",
        "QueueFull",
        "SerializeError",
        "DequeueDrop",
        "Malformed",
    }
)


@dataclasses.dataclass(frozen=True)
class _StressParams:
    """Validated configuration parameters for `Usb1TbConcurrentStressTest`."""

    target_bytes: int
    min_per_interface_bytes: int
    epoch_duration_sec: float
    max_duration_sec: float
    adb_chunk_size_bytes: int
    adb_spot_check_size_bytes: int
    adb_transfer_timeout_sec: float
    expected_usb_link_speed: str
    min_interface_throughput_mb_per_sec: float
    iperf3_port: int
    iperf3_bitrate: str | None
    iperf3_parallel_streams: int
    reconnect_between_epochs: bool
    verify_no_irq_storm: bool
    max_dispatcher_request_rate_hz: float
    max_hw_irq_rate_hz: float
    max_dwc3_unhandled_irq_delta: int


def _parse_bool_param(
    user_params: Mapping[str, object], key: str, *, default: bool = False
) -> bool:
    """Parses a Mobly boolean parameter strictly without truthiness coercion."""
    if key not in user_params:
        return default
    raw = user_params[key]
    if isinstance(raw, bool):
        return raw
    if isinstance(raw, int):
        if raw in (0, 1):
            return bool(raw)
        asserts.fail(
            f"Parameter {key} integer value must be 0 or 1, got {raw!r}"
        )
    if isinstance(raw, str):
        normalized = raw.strip().lower()
        if normalized in ("true", "1", "yes"):
            return True
        if normalized in ("false", "0", "no"):
            return False
    asserts.fail(f"Parameter {key} must be a boolean, got {raw!r}")
    raise AssertionError("unreachable")


def _parse_int_param(
    user_params: Mapping[str, object], key: str, default: int
) -> int:
    """Parses a Mobly integer parameter, rejecting booleans and non-integers."""
    if key not in user_params:
        return default
    raw = user_params[key]
    if isinstance(raw, bool):
        asserts.fail(f"Parameter {key} must be an int, got bool {raw!r}")
    if isinstance(raw, int):
        return raw
    if isinstance(raw, str):
        try:
            return int(raw)
        except ValueError:
            pass
    asserts.fail(f"Parameter {key} must be an int, got {raw!r}")
    raise AssertionError("unreachable")


def _parse_float_param(
    user_params: Mapping[str, object], key: str, default: float
) -> float:
    """Parses a finite float parameter, rejecting booleans and NaN/Inf."""
    if key not in user_params:
        return default
    raw = user_params[key]
    if isinstance(raw, bool):
        asserts.fail(f"Parameter {key} must be a float, got bool {raw!r}")
    if isinstance(raw, (int, float)):
        val = float(raw)
    elif isinstance(raw, str):
        try:
            val = float(raw)
        except ValueError:
            asserts.fail(f"Parameter {key} must be a float, got {raw!r}")
    else:
        asserts.fail(f"Parameter {key} must be a float, got {raw!r}")
    if not math.isfinite(val):
        asserts.fail(f"Parameter {key} must be finite, got {raw!r}")
    return val


def _parse_and_validate_params(
    user_params: Mapping[str, object],
) -> _StressParams:
    """Parses and validates all Mobly test parameters before device setup."""
    target_bytes = _parse_int_param(
        user_params, "target_bytes", _DEFAULT_TARGET_BYTES
    )
    min_per_interface_bytes = _parse_int_param(
        user_params,
        "min_per_interface_bytes",
        _DEFAULT_MIN_PER_INTERFACE_BYTES,
    )
    epoch_duration_sec = _parse_float_param(
        user_params, "epoch_duration_sec", _DEFAULT_EPOCH_DURATION_SEC
    )
    max_duration_sec = _parse_float_param(
        user_params, "max_duration_sec", _DEFAULT_MAX_DURATION_SEC
    )
    adb_chunk_size_bytes = _parse_int_param(
        user_params, "adb_chunk_size_bytes", _DEFAULT_ADB_CHUNK_SIZE_BYTES
    )
    adb_spot_check_size_bytes = _parse_int_param(
        user_params,
        "adb_spot_check_size_bytes",
        _DEFAULT_ADB_SPOT_CHECK_SIZE_BYTES,
    )
    adb_transfer_timeout_sec = _parse_float_param(
        user_params,
        "adb_transfer_timeout_sec",
        _DEFAULT_ADB_TRANSFER_TIMEOUT_SEC,
    )
    expected_usb_link_speed = str(
        user_params.get(
            "expected_usb_link_speed", _DEFAULT_EXPECTED_USB_LINK_SPEED
        )
    ).strip()
    min_interface_throughput_mb_per_sec = _parse_float_param(
        user_params,
        "min_interface_throughput_mb_per_sec",
        _DEFAULT_MIN_INTERFACE_THROUGHPUT_MB_PER_SEC,
    )
    iperf3_port = _parse_int_param(
        user_params, "iperf3_port", _DEFAULT_IPERF3_PORT
    )
    raw_bitrate = user_params.get("iperf3_bitrate")
    if raw_bitrate is not None and not isinstance(raw_bitrate, str):
        asserts.fail(
            f"Parameter iperf3_bitrate must be a string, got {raw_bitrate!r}"
        )
    iperf3_bitrate = (
        raw_bitrate.strip()
        if isinstance(raw_bitrate, str) and raw_bitrate.strip()
        else None
    )
    iperf3_parallel_streams = _parse_int_param(
        user_params,
        "iperf3_parallel_streams",
        _DEFAULT_IPERF3_PARALLEL_STREAMS,
    )
    reconnect_between_epochs = _parse_bool_param(
        user_params,
        "reconnect_between_epochs",
        default=_DEFAULT_RECONNECT_BETWEEN_EPOCHS,
    )
    verify_no_irq_storm = _parse_bool_param(
        user_params,
        "verify_no_irq_storm",
        default=_DEFAULT_VERIFY_NO_IRQ_STORM,
    )
    max_dispatcher_request_rate_hz = _parse_float_param(
        user_params,
        "max_dispatcher_request_rate_hz",
        _DEFAULT_MAX_DISPATCHER_REQUEST_RATE_HZ,
    )
    max_hw_irq_rate_hz = _parse_float_param(
        user_params, "max_hw_irq_rate_hz", _DEFAULT_MAX_HW_IRQ_RATE_HZ
    )
    max_dwc3_unhandled_irq_delta = _parse_int_param(
        user_params,
        "max_dwc3_unhandled_irq_delta",
        _DEFAULT_MAX_DWC3_UNHANDLED_IRQ_DELTA,
    )

    if reconnect_between_epochs:
        asserts.fail(
            "reconnect_between_epochs=True is unsupported; this test runs "
            "continuous stress without VBUS disconnects."
        )
    asserts.assert_greater(target_bytes, 0, "target_bytes must be > 0")
    asserts.assert_greater_equal(
        min_per_interface_bytes, 0, "min_per_interface_bytes must be >= 0"
    )
    asserts.assert_greater(
        epoch_duration_sec, 0.0, "epoch_duration_sec must be > 0"
    )
    asserts.assert_greater(
        max_duration_sec, 0.0, "max_duration_sec must be > 0"
    )
    asserts.assert_greater(
        adb_chunk_size_bytes, 0, "adb_chunk_size_bytes must be > 0"
    )
    asserts.assert_greater(
        adb_spot_check_size_bytes, 0, "adb_spot_check_size_bytes must be > 0"
    )
    asserts.assert_greater(
        adb_transfer_timeout_sec, 0.0, "adb_transfer_timeout_sec must be > 0"
    )
    asserts.assert_true(
        bool(expected_usb_link_speed),
        "expected_usb_link_speed must be non-empty",
    )
    asserts.assert_greater_equal(
        min_interface_throughput_mb_per_sec,
        0.0,
        "min_interface_throughput_mb_per_sec must be >= 0",
    )
    asserts.assert_true(
        1 <= iperf3_port <= 65535,
        f"iperf3_port must be in [1, 65535], got {iperf3_port}",
    )
    asserts.assert_greater_equal(
        iperf3_parallel_streams, 1, "iperf3_parallel_streams must be >= 1"
    )
    asserts.assert_greater(
        max_dispatcher_request_rate_hz,
        0.0,
        "max_dispatcher_request_rate_hz must be > 0",
    )
    asserts.assert_greater(
        max_hw_irq_rate_hz, 0.0, "max_hw_irq_rate_hz must be > 0"
    )
    asserts.assert_greater_equal(
        max_dwc3_unhandled_irq_delta,
        0,
        "max_dwc3_unhandled_irq_delta must be >= 0",
    )

    return _StressParams(
        target_bytes=target_bytes,
        min_per_interface_bytes=min_per_interface_bytes,
        epoch_duration_sec=epoch_duration_sec,
        max_duration_sec=max_duration_sec,
        adb_chunk_size_bytes=adb_chunk_size_bytes,
        adb_spot_check_size_bytes=adb_spot_check_size_bytes,
        adb_transfer_timeout_sec=adb_transfer_timeout_sec,
        expected_usb_link_speed=expected_usb_link_speed,
        min_interface_throughput_mb_per_sec=min_interface_throughput_mb_per_sec,
        iperf3_port=iperf3_port,
        iperf3_bitrate=iperf3_bitrate,
        iperf3_parallel_streams=iperf3_parallel_streams,
        reconnect_between_epochs=reconnect_between_epochs,
        verify_no_irq_storm=verify_no_irq_storm,
        max_dispatcher_request_rate_hz=max_dispatcher_request_rate_hz,
        max_hw_irq_rate_hz=max_hw_irq_rate_hz,
        max_dwc3_unhandled_irq_delta=max_dwc3_unhandled_irq_delta,
    )


async def _to_thread_drained(
    func: Callable[..., Any], /, *args: Any, **kwargs: Any
) -> Any:
    """Runs `func` in a worker thread and drains it on cancellation."""
    thread_task = asyncio.create_task(asyncio.to_thread(func, *args, **kwargs))
    try:
        return await asyncio.shield(thread_task)
    except asyncio.CancelledError:
        with contextlib.suppress(Exception):
            await thread_task
        raise


def _flatten_exceptions(exc: BaseException) -> list[BaseException]:
    """Recursively flattens a `BaseExceptionGroup` in preorder."""
    if isinstance(exc, BaseExceptionGroup):
        flattened: list[BaseException] = []
        for sub_exc in exc.exceptions:
            flattened.extend(_flatten_exceptions(sub_exc))
        return flattened
    return [exc]


def _exception_priority(exc: BaseException) -> int:
    """Ranks exceptions so fatal signals win over generic failures."""
    if not isinstance(exc, Exception):
        return 0
    if isinstance(exc, (signals.TestAbortSignal, errors.FuchsiaDeviceError)):
        return 1
    if isinstance(exc, signals.TestFailure):
        return 2
    return 3


def _unwrap_exception_group(
    exc_group: BaseExceptionGroup[BaseException],
) -> BaseException:
    """Selects one winning exception and logs all secondary exceptions."""
    exceptions = _flatten_exceptions(exc_group)
    winner = min(exceptions, key=_exception_priority)
    for exc in exceptions:
        if exc is not winner:
            _LOGGER.error(
                "Concurrent stress task raised secondary exception: %s",
                exc,
                exc_info=exc,
            )
    return winner


@dataclasses.dataclass(frozen=True)
class CdcEpochStats:
    """Bidirectional iperf3 transfer statistics for one stress epoch."""

    tx_bytes: int
    rx_bytes: int
    retransmits: int
    duration_sec: float

    @property
    def total_bytes(self) -> int:
        """Returns combined TX and RX bytes transferred over CDC."""
        return self.tx_bytes + self.rx_bytes


@dataclasses.dataclass(frozen=True)
class AdbEpochStats:
    """Bidirectional ADB transfer statistics for one stress epoch."""

    tx_bytes: int
    rx_bytes: int
    chunks_pushed: int
    chunks_pulled: int
    duration_sec: float

    @property
    def total_bytes(self) -> int:
        """Returns combined pushed and pulled bytes transferred over ADB."""
        return self.tx_bytes + self.rx_bytes


def parse_iperf3_bidir_json(raw_json: str) -> CdcEpochStats:
    """Parses `iperf3 --bidir --json` output using per-stream `end.streams`.

    `iperf 3.7-FUCHSIA` emits duplicate `"sum_sent"` and `"sum_received"` keys
    under `"end"` in `--bidir` mode, which causes `json.loads()` to overwrite
    one direction's summary. Summing per-stream entries in `end.streams` avoids
    that bug and accurately captures both TX and RX directions.

    Args:
        raw_json: Raw stdout JSON string from `iperf3 --bidir --json`.

    Returns:
        Aggregated bidirectional transfer statistics.

    Raises:
        ValueError: If JSON is malformed, missing stream stats, or lacks
            positive TX and RX byte counts.
        RuntimeError: If the iperf3 JSON payload reports an `"error"` field.
    """
    data = json.loads(raw_json)
    if not isinstance(data, dict):
        raise ValueError("iperf3 JSON root must be a dictionary")

    error_msg = data.get("error")
    if error_msg:
        raise RuntimeError(f"iperf3 reported error: {error_msg}")

    end = data.get("end")
    if not isinstance(end, dict):
        raise ValueError("iperf3 JSON missing 'end' dictionary")

    streams = end.get("streams")
    if not isinstance(streams, list) or not streams:
        raise ValueError("iperf3 JSON missing non-empty 'end.streams' list")

    tx_bytes = 0
    rx_bytes = 0
    retransmits = 0
    max_duration = 0.0

    for stream in streams:
        if not isinstance(stream, dict):
            raise ValueError("iperf3 stream entry must be a dictionary")
        sender = stream.get("sender")
        if not isinstance(sender, dict):
            raise ValueError("iperf3 stream missing 'sender' dictionary")
        receiver = stream.get("receiver")

        is_client_tx = sender.get("sender")
        if not isinstance(is_client_tx, bool):
            raise ValueError(
                "iperf3 stream 'sender.sender' must be a boolean direction flag"
            )

        if not isinstance(receiver, dict):
            raise ValueError("iperf3 stream missing 'receiver' dictionary")
        raw_recv_bytes = receiver.get("bytes")
        if raw_recv_bytes is None:
            raise ValueError("iperf3 stream 'receiver' missing 'bytes'")
        delivered_bytes = int(raw_recv_bytes)
        raw_duration = receiver.get("seconds")
        if raw_duration is None:
            raw_duration = sender.get("seconds")
        stream_duration = (
            float(raw_duration) if raw_duration is not None else 0.0
        )

        if is_client_tx:
            tx_bytes += delivered_bytes
        else:
            rx_bytes += delivered_bytes

        raw_retransmits = sender.get("retransmits")
        retransmits += (
            int(raw_retransmits) if raw_retransmits is not None else 0
        )
        max_duration = max(max_duration, stream_duration)

    if tx_bytes <= 0 or rx_bytes <= 0:
        raise ValueError(
            "iperf3 --bidir must transfer >0 bytes in both directions "
            f"(got tx_bytes={tx_bytes}, rx_bytes={rx_bytes})"
        )

    return CdcEpochStats(
        tx_bytes=tx_bytes,
        rx_bytes=rx_bytes,
        retransmits=retransmits,
        duration_sec=max_duration,
    )


def _extract_usb_cdc_inspect_metrics(inspect_data: Any) -> dict[str, int]:
    """Collects USB CDC drop/error counters from Inspect payloads if present.

    Args:
        inspect_data: Inspect collection returned by `dut.get_inspect_data()`
            or raw dict/list payloads.

    Returns:
        Mapping of found CDC/netstack error counter names to summed values.
    """
    metrics: dict[str, int] = {}

    def _walk(node: Any) -> None:
        if isinstance(node, dict):
            for key, value in node.items():
                if key == "cancelled" and isinstance(value, bool):
                    metrics[key] = metrics.get(key, 0) + int(value)
                elif (
                    key in _CDC_INSPECT_COUNTER_KEYS
                    and isinstance(value, (int, float))
                    and not isinstance(value, bool)
                ):
                    metrics[key] = metrics.get(key, 0) + int(value)
                else:
                    _walk(value)
        elif isinstance(node, list):
            for item in node:
                _walk(item)

    try:
        entries = getattr(inspect_data, "data", None)
        if entries is not None:
            for entry in entries:
                payload = getattr(entry, "payload", None)
                if payload is not None:
                    _walk(payload)
        else:
            _walk(inspect_data)
    except Exception:
        return {}

    return metrics


class Usb1TbConcurrentStressTest(fuchsia_base_test.FuchsiaBaseTest):
    """1 TB concurrent bidirectional CDC Ethernet and ADB USB stress test.

    Runs concurrent `iperf3 --bidir` over USB CDC Ethernet and `adb push`/`pull`
    `-Z` transfers between host `/dev/shm` and device `/tmp` across continuous
    epochs without VBUS disconnects until target volume floors are met.

    Supported Mobly Test Params (optional with defaults):
        target_bytes (int): Total combined CDC+ADB bytes required. Defaults to
            1,000,000,000,000 (1 TB).
        min_per_interface_bytes (int): Minimum combined TX+RX bytes required on
            each of CDC and ADB. Defaults to 250,000,000,000 (250 GB).
        epoch_duration_sec (float): Target active workload duration per epoch
            in seconds. Defaults to 300.0.
        max_duration_sec (float): Maximum total test duration in seconds before
            failing. Defaults to 86400.0 (24 hours).
        adb_chunk_size_bytes (int): Size in bytes of each ADB push/pull chunk.
            Defaults to 50,000,000 (50 MB).
        adb_spot_check_size_bytes (int): Size in bytes of per-epoch SHA-256
            ADB integrity spot check. Defaults to 2 MiB.
        adb_transfer_timeout_sec (float): Timeout in seconds per ADB chunk
            transfer. Defaults to 120.0.
        expected_usb_link_speed (str): Expected USB link speed ("high", etc.).
            Defaults to "high".
        min_interface_throughput_mb_per_sec (float): Minimum per-epoch
            throughput floor in MB/s on both CDC and ADB. Defaults to 1.0.
        iperf3_port (int): TCP port for DUT `iperf3 --server`. Defaults to
            9001.
        iperf3_bitrate (str | None): Optional `--bitrate` cap passed to
            `iperf3`. Defaults to None (uncapped).
        iperf3_parallel_streams (int): Number of `iperf3 --parallel` streams
            per direction. Defaults to 1.
        reconnect_between_epochs (bool): Must be False; this test enforces
            continuous stress without VBUS cuts. Defaults to False.
        verify_no_irq_storm (bool): Whether to check driver dispatcher and
            DWC3/kernel IRQ storm invariants each epoch. Defaults to True.
        max_dispatcher_request_rate_hz (float): Maximum allowed Driver Runtime
            dispatcher request rate in Hz. Defaults to 50000.0.
        max_hw_irq_rate_hz (float): Maximum allowed kernel hardware IRQ rate in
            Hz. Defaults to 20000.0.
        max_dwc3_unhandled_irq_delta (int): Maximum allowed DWC3 unhandled IRQ
            counter delta per epoch. Defaults to 100.
    """

    def _init_state(self) -> None:
        """Initializes mutable instance state before setup or unit tests."""
        self._initial_boot_id: str | None = None
        self._cdc_server_ip: str = ""
        self._cdc_iface_id: int | None = None
        self._cdc_iface_name: str | None = None
        self._is_usb_target: bool = False
        self._usb_skip_reason: str = ""
        self._iperf3_setup_started: bool = False
        self._setup_adb_used: bool = False
        self._params: _StressParams | None = None
        self._host_iperf3_path: pathlib.Path | None = None
        self._iperf3_server_proc: subprocess.Popen[Any] | None = None
        self._iperf3_server_log: IO[bytes] | None = None
        self._host_ram_file: IO[bytes] | None = None
        self._host_ram_path: str = ""
        self._device_pull_path: str = _DEVICE_PULL_PATH
        self._device_spot_path: str = _DEVICE_SPOT_PATH
        self._exit_stack: contextlib.ExitStack = contextlib.ExitStack()

    def _get_adb_transport(self) -> Any:
        """Returns the DUT ADB transport or fails if unavailable.

        Raises:
            mobly.signals.TestFailure: If ADB transport is missing or disabled.
        """
        try:
            adb_transport = getattr(self.dut, "adb", None)
        except (errors.NotSupportedError, errors.NotEnabledError) as err:
            asserts.fail(f"ADB transport unavailable on DUT: {err}")
        asserts.assert_is_not_none(
            adb_transport,
            "ADB transport is required on this target, but missing on DUT.",
        )
        return adb_transport

    def _extract_host_iperf3(self) -> pathlib.Path:
        """Extracts and marks executable the bundled host `iperf3` binary.

        Returns:
            Path to the executable host `iperf3` binary.

        Raises:
            ImportError: If `test_data` package is not bundled.
            OSError: If extracting or chmodding the binary fails.
        """
        test_data_pkg = importlib.import_module("test_data")
        host_bin = self._exit_stack.enter_context(
            as_file(files(test_data_pkg).joinpath("iperf3"))
        )
        host_bin.chmod(host_bin.stat().st_mode | stat.S_IEXEC)
        return host_bin

    def _create_host_ram_payload(self, size_bytes: int) -> IO[bytes]:
        """Creates a temporary payload file on host `/dev/shm` RAM disk.

        Args:
            size_bytes: Payload size in bytes.

        Returns:
            Open temporary file handle positioned at offset 0.

        Raises:
            mobly.signals.TestFailure: If `/dev/shm` is missing or not writable.
        """
        if not (
            os.path.exists(_RAM_DISK_DIR) and os.access(_RAM_DISK_DIR, os.W_OK)
        ):
            asserts.fail(
                f"Host RAM disk ({_RAM_DISK_DIR}) is not available or writable."
            )
        ram_file = tempfile.NamedTemporaryFile(
            dir=_RAM_DISK_DIR, prefix="usb_1tb_adb_"
        )
        ram_file.truncate(size_bytes)
        ram_file.flush()
        ram_file.seek(0)
        return ram_file

    async def _verify_cdc_routing(self) -> None:
        """Verifies via Netstack FIDL that FFX SSH routes over USB CDC.

        Populates `self._cdc_iface_id`, `self._cdc_iface_name`, and
        `self._cdc_server_ip` (retaining any `%zone` suffix for IPv6
        link-local addressing).

        Raises:
            mobly.signals.TestFailure: If no CDC Ethernet IPs appear within
                `_CDC_ROUTING_TIMEOUT_SEC` seconds or SSH IP routes over WLAN.
            errors.HoneydewError: If querying Netstack FIDL fails.
        """
        cdc_ips: list[str] = []
        wlan_ips: list[str] = []
        eth_ifaces: list[tuple[int, str, list[str]]] = []
        deadline = time.monotonic() + _CDC_ROUTING_TIMEOUT_SEC

        while (remaining := deadline - time.monotonic()) > 0:
            call_timeout = min(_NETSTACK_CALL_TIMEOUT_SEC, max(0.5, remaining))
            try:
                interfaces = await asyncio.wait_for(
                    self.dut.netstack.list_interfaces(),
                    timeout=call_timeout,
                )
            except TimeoutError as err:
                _LOGGER.debug(
                    "Timed out listing Netstack interfaces (%.1fs remaining): "
                    "%s",
                    remaining,
                    err,
                )
                await asyncio.sleep(
                    min(
                        _CDC_ROUTING_POLL_INTERVAL_SEC,
                        max(0.0, deadline - time.monotonic()),
                    )
                )
                continue

            cdc_ips = []
            wlan_ips = []
            eth_ifaces = []
            for iface in interfaces:
                if iface.name == "lo":
                    continue
                ip_strs = [
                    str(ip).split("/")[0].split("%")[0]
                    for ip in (iface.ipv4_addresses + iface.ipv6_addresses)
                ]
                if iface.port_class == PortClass.ETHERNET:
                    cdc_ips.extend(ip_strs)
                    eth_ifaces.append((iface.id_, iface.name, ip_strs))
                    _LOGGER.info(
                        "Verified CDC Ethernet interface '%s' (ID: %s, "
                        "MAC: %s, IPs: %s)",
                        iface.name,
                        iface.id_,
                        iface.mac,
                        ip_strs,
                    )
                elif iface.port_class == PortClass.WLAN_CLIENT:
                    wlan_ips.extend(ip_strs)
            if cdc_ips:
                break
            await asyncio.sleep(
                min(
                    _CDC_ROUTING_POLL_INTERVAL_SEC,
                    max(0.0, deadline - time.monotonic()),
                )
            )

        asserts.assert_true(
            bool(cdc_ips),
            "Pre-flight check failed: No active CDC USB Ethernet IP addresses "
            "detected via FIDL.",
        )

        target_addr = self.dut.ffx.get_target_address()
        asserts.assert_true(
            isinstance(target_addr, custom_types.IpPort),
            "Pre-flight check failed: FFX target address is not an IpPort: "
            f"{target_addr!r}",
        )
        assert isinstance(target_addr, custom_types.IpPort)
        full_ip = str(target_addr.ip)
        raw_ssh_ip = full_ip.split("%")[0]
        _LOGGER.info(
            "Active FFX SSH IP: %s (raw: %s) | CDC IPs: %s | WLAN IPs: %s",
            full_ip,
            raw_ssh_ip,
            cdc_ips,
            wlan_ips,
        )
        matched_iface = next(
            (
                (iface_id, iface_name)
                for iface_id, iface_name, ip_strs in eth_ifaces
                if raw_ssh_ip in ip_strs
            ),
            None,
        )
        if matched_iface is None:
            asserts.fail(
                f"Pre-flight check failed: SSH IP '{raw_ssh_ip}' does not "
                f"match CDC Ethernet ({cdc_ips}). Traffic may be leaking "
                f"over WLAN ({wlan_ips})!"
            )
        assert matched_iface is not None
        self._cdc_iface_id, self._cdc_iface_name = matched_iface
        self._cdc_server_ip = full_ip

    async def _start_iperf3_server(self, port: int) -> None:
        """Starts a persistent `iperf3 --server` on the DUT and awaits ready.

        Redirects server stdout/stderr to a log file instead of pipes so a
        multi-hour stress run never blocks on full pipe buffers.

        Args:
            port: TCP port number for the DUT `iperf3` server.

        Raises:
            RuntimeError: If `iperf3 --server` exits prematurely or fails to
                accept localhost probes before
                `_IPERF3_SERVER_READY_TIMEOUT_SEC` seconds elapse.
            ffx_errors.FfxCommandError: If launching via `ffx.popen` fails.
        """
        try:
            await asyncio.to_thread(
                self.dut.ffx.run_shell_cmd,
                cmd="killall iperf3",
                timeout=_FFX_SHELL_TIMEOUT_SEC,
                log_status_on_failure=False,
            )
        except Exception as err:
            _LOGGER.debug("Best-effort pre-start killall iperf3: %s", err)

        log_dir = (
            self.log_path
            if getattr(self, "log_path", None) and os.path.isdir(self.log_path)
            else tempfile.gettempdir()
        )
        log_path = os.path.join(log_dir, f"iperf3_server_{port}.log")
        self._iperf3_server_log = open(log_path, "wb")
        self._iperf3_setup_started = True
        self._iperf3_server_proc = self.dut.ffx.popen(
            ["target", "shell", f"iperf3 --server --port {port}"],
            stdout=self._iperf3_server_log,
            stderr=subprocess.STDOUT,
        )

        deadline = time.monotonic() + _IPERF3_SERVER_READY_TIMEOUT_SEC
        last_err: Exception | str = "timeout"
        while (remaining := deadline - time.monotonic()) > 0:
            if self._iperf3_server_proc.poll() is not None:
                raise RuntimeError(
                    "DUT iperf3 server exited early with code "
                    f"{self._iperf3_server_proc.returncode}"
                )
            probe_timeout = min(_FFX_PROBE_TIMEOUT_SEC, max(0.5, remaining))
            try:
                probe_out = await asyncio.to_thread(
                    self.dut.ffx.run_shell_cmd,
                    cmd=f"iperf3 -n 1 -c 127.0.0.1 -p {port}",
                    timeout=probe_timeout,
                    log_status_on_failure=False,
                )
                if "iperf Done." in probe_out:
                    _LOGGER.info(
                        "DUT iperf3 server ready on port %d (log: %s).",
                        port,
                        log_path,
                    )
                    return
                last_err = probe_out.strip()
            except Exception as err:
                last_err = err
            await asyncio.sleep(_IPERF3_SERVER_POLL_INTERVAL_SEC)

        raise RuntimeError(
            f"DUT iperf3 server on port {port} not ready within "
            f"{_IPERF3_SERVER_READY_TIMEOUT_SEC}s (last probe: {last_err})"
        )

    async def setup_class(self) -> None:
        """Sets up CDC routing, ADB payload, and DUT `iperf3` server.

        Raises:
            mobly.signals.TestFailure: If parameter validation, CDC routing,
                link speed, or RAM disk pre-flight checks fail.
            errors.HoneydewError: If FFX/ADB/Netstack device setup fails.
            RuntimeError: If starting the DUT `iperf3` server fails.
        """
        await super().setup_class()
        self._init_state()

        target_addr = self.dut.ffx.get_target_address()
        if isinstance(target_addr, custom_types.UsbAddress):
            self._is_usb_target = True
            self._usb_skip_reason = (
                "1 TB concurrent CDC+ADB stress test requires an IP/CDC "
                f"FFX target address (got UsbAddress {target_addr!r})."
            )
            _LOGGER.info(self._usb_skip_reason)
            return

        params = _parse_and_validate_params(self.user_params)
        self._params = params

        await self._verify_cdc_routing()
        self._initial_boot_id = await self.dut.boot_id()
        _LOGGER.info("Initial DUT boot_id: %s", self._initial_boot_id)

        await asyncio.to_thread(
            assert_link_speed,
            self.dut,
            expected=params.expected_usb_link_speed,
            phase="setup",
        )

        adb_transport = self._get_adb_transport()
        await asyncio.to_thread(
            adb_transport.check_connection,
            timeout=_ADB_CONNECTION_TIMEOUT_SEC,
            attempts=1,
        )

        self._host_iperf3_path = self._extract_host_iperf3()
        target_iperf_ver = await asyncio.to_thread(
            self.dut.ffx.run_shell_cmd,
            cmd="iperf3 --version",
            timeout=_FFX_SHELL_TIMEOUT_SEC,
            log_status_on_failure=False,
        )
        _LOGGER.info(
            "Target iperf3 version: %s",
            target_iperf_ver.strip().splitlines()[0]
            if target_iperf_ver.strip()
            else "<unknown>",
        )

        self._host_ram_file = self._create_host_ram_payload(
            params.adb_chunk_size_bytes
        )
        self._host_ram_path = self._host_ram_file.name
        self._setup_adb_used = True
        await asyncio.to_thread(
            adb_transport.run,
            ["push", "-Z", self._host_ram_path, self._device_pull_path],
            timeout=params.adb_transfer_timeout_sec,
            attempts=1,
        )

        await self._start_iperf3_server(params.iperf3_port)

    async def setup_test(self) -> None:
        """Skips before per-test setup when FFX connects over USB."""
        if getattr(self, "_is_usb_target", False):
            reason = (
                getattr(self, "_usb_skip_reason", "")
                or "1 TB concurrent CDC+ADB stress test requires an IP/CDC "
                "FFX target address."
            )
            asserts.skip(reason)
        await super().setup_test()

    async def teardown_test(self) -> None:
        """Skips per-test teardown when `setup_test` skipped early."""
        if getattr(self, "_is_usb_target", False):
            return
        await super().teardown_test()

    async def teardown_class(self) -> None:
        """Stops DUT `iperf3` server, deletes temp files, and tears down."""
        try:
            try:
                proc = getattr(self, "_iperf3_server_proc", None)
                if proc is not None and proc.poll() is None:
                    proc.terminate()
                    try:
                        await asyncio.to_thread(
                            proc.wait, timeout=_IPERF3_SERVER_STOP_TIMEOUT_SEC
                        )
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        await asyncio.to_thread(proc.wait)
            except Exception as err:
                _LOGGER.warning(
                    "Failed to stop DUT iperf3 server cleanly: %s", err
                )

            try:
                if (
                    getattr(self, "_iperf3_setup_started", False)
                    and getattr(self, "dut", None) is not None
                ):
                    await asyncio.to_thread(
                        self.dut.ffx.run_shell_cmd,
                        cmd="killall iperf3",
                        timeout=_FFX_SHELL_TIMEOUT_SEC,
                        log_status_on_failure=False,
                    )
            except Exception as err:
                _LOGGER.debug("Best-effort teardown killall iperf3: %s", err)

            server_log = getattr(self, "_iperf3_server_log", None)
            if server_log is not None:
                try:
                    server_log.close()
                except OSError:
                    pass

            try:
                if getattr(self, "_setup_adb_used", False):
                    adb_transport = getattr(
                        getattr(self, "dut", None), "adb", None
                    )
                    if adb_transport is not None:
                        await asyncio.to_thread(
                            adb_transport.run,
                            [
                                "shell",
                                "rm",
                                "-f",
                                getattr(
                                    self,
                                    "_device_pull_path",
                                    _DEVICE_PULL_PATH,
                                ),
                                getattr(
                                    self,
                                    "_device_spot_path",
                                    _DEVICE_SPOT_PATH,
                                ),
                            ],
                            timeout=_ADB_CLEANUP_TIMEOUT_SEC,
                            attempts=1,
                        )
            except Exception as err:
                _LOGGER.warning("Failed to clean up device temp files: %s", err)

            ram_file = getattr(self, "_host_ram_file", None)
            if ram_file is not None:
                try:
                    ram_file.close()
                except OSError:
                    pass

            exit_stack = getattr(self, "_exit_stack", None)
            if exit_stack is not None:
                try:
                    exit_stack.close()
                except Exception as err:
                    _LOGGER.warning(
                        "Failed to close exit stack cleanly: %s", err
                    )
        finally:
            await super().teardown_class()

    async def _run_cdc_iperf3_epoch(
        self,
        duration_sec: float,
        bitrate: str | None,
        port: int = _DEFAULT_IPERF3_PORT,
        parallel: int = _DEFAULT_IPERF3_PARALLEL_STREAMS,
    ) -> CdcEpochStats:
        """Executes one bidirectional host-to-DUT `iperf3` epoch over CDC.

        Args:
            duration_sec: Epoch duration in seconds.
            bitrate: Optional `--bitrate` limit string, or None for uncapped.
            port: TCP port of the DUT `iperf3` server.
            parallel: Number of parallel `iperf3` streams per direction.

        Returns:
            Parsed bidirectional CDC transfer statistics.

        Raises:
            RuntimeError: If the DUT server died, host `iperf3` times out, or
                host `iperf3` exits non-zero.
            ValueError: If `iperf3` JSON output is invalid or unidirectional.
        """
        if (
            self._iperf3_server_proc is None
            or self._iperf3_server_proc.poll() is not None
        ):
            rc = (
                self._iperf3_server_proc.returncode
                if self._iperf3_server_proc is not None
                else None
            )
            raise RuntimeError(
                f"DUT iperf3 server is not running (returncode={rc})"
            )
        if self._host_iperf3_path is None:
            raise RuntimeError("Host iperf3 binary path is not initialized")

        cmd = [
            str(self._host_iperf3_path),
            "--client",
            self._cdc_server_ip,
            "--port",
            str(port),
            "--bidir",
            "--time",
            str(max(1, int(round(duration_sec)))),
            "--parallel",
            str(max(1, parallel)),
            "--json",
            "--connect-timeout",
            str(_IPERF3_CONNECT_TIMEOUT_MS),
        ]
        if bitrate:
            cmd.extend(["--bitrate", bitrate])

        proc = await asyncio.create_subprocess_exec(
            *cmd,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        comm_timeout = duration_sec + _IPERF3_EPOCH_TIMEOUT_PADDING_SEC
        try:
            try:
                stdout_b, stderr_b = await asyncio.wait_for(
                    proc.communicate(), timeout=comm_timeout
                )
            except TimeoutError as err:
                raise RuntimeError(
                    f"Host iperf3 timed out after {comm_timeout:.1f}s"
                ) from err
        finally:
            if proc.returncode is None:
                with contextlib.suppress(ProcessLookupError):
                    proc.kill()
                await proc.wait()

        stdout_str = stdout_b.decode("utf-8", errors="replace")
        stderr_str = stderr_b.decode("utf-8", errors="replace")
        if proc.returncode != 0:
            raise RuntimeError(
                f"Host iperf3 failed (rc={proc.returncode}): "
                f"stderr={stderr_str.strip()!r}, "
                f"stdout_head={stdout_str[:400]!r}"
            )

        return parse_iperf3_bidir_json(stdout_str)

    async def _run_adb_epoch(
        self,
        duration_sec: float,
        chunk_size_bytes: int = _DEFAULT_ADB_CHUNK_SIZE_BYTES,
        transfer_timeout_sec: float = _DEFAULT_ADB_TRANSFER_TIMEOUT_SEC,
    ) -> AdbEpochStats:
        """Alternates ADB `-Z` push/pull to `/dev/null` for `duration_sec`.

        Guarantees at least one push and one pull per epoch before checking the
        deadline so both directions are always exercised.

        Args:
            duration_sec: Epoch target duration in seconds.
            chunk_size_bytes: Byte size of each ADB chunk payload.
            transfer_timeout_sec: Timeout in seconds per ADB transfer command.

        Returns:
            Aggregated ADB transfer statistics for the epoch.

        Raises:
            adb_errors.AdbError: If any ADB push or pull fails or times out.
        """
        adb_transport = self._get_adb_transport()
        start = time.monotonic()
        deadline = start + duration_sec
        tx_bytes = 0
        rx_bytes = 0
        chunks_pushed = 0
        chunks_pulled = 0

        while chunks_pushed == 0 or time.monotonic() < deadline:
            await _to_thread_drained(
                adb_transport.run,
                ["push", "-Z", self._host_ram_path, "/dev/null"],
                timeout=transfer_timeout_sec,
                attempts=1,
            )
            tx_bytes += chunk_size_bytes
            chunks_pushed += 1

            if chunks_pulled == 0 or time.monotonic() < deadline:
                await _to_thread_drained(
                    adb_transport.run,
                    ["pull", "-Z", self._device_pull_path, "/dev/null"],
                    timeout=transfer_timeout_sec,
                    attempts=1,
                )
                rx_bytes += chunk_size_bytes
                chunks_pulled += 1

        return AdbEpochStats(
            tx_bytes=tx_bytes,
            rx_bytes=rx_bytes,
            chunks_pushed=chunks_pushed,
            chunks_pulled=chunks_pulled,
            duration_sec=time.monotonic() - start,
        )

    async def _run_adb_spot_check(
        self,
        epoch: int,
        spot_size_bytes: int = _DEFAULT_ADB_SPOT_CHECK_SIZE_BYTES,
        transfer_timeout_sec: float = _DEFAULT_ADB_TRANSFER_TIMEOUT_SEC,
    ) -> None:
        """Verifies end-to-end ADB data integrity via SHA-256 round-trip.

        Args:
            epoch: Current epoch index for diagnostic messages.
            spot_size_bytes: Size in bytes of the random payload to verify.
            transfer_timeout_sec: Timeout in seconds per ADB command.

        Raises:
            mobly.signals.TestFailure: If pulled payload checksum mismatches.
            adb_errors.AdbError: If ADB push/pull fails.
        """
        adb_transport = self._get_adb_transport()
        payload = os.urandom(spot_size_bytes)
        expected_hash = hashlib.sha256(payload).hexdigest()

        with tempfile.TemporaryDirectory(dir=_RAM_DISK_DIR) as tmpdir:
            sent_path = os.path.join(tmpdir, f"spot_sent_{epoch}.bin")
            recv_path = os.path.join(tmpdir, f"spot_recv_{epoch}.bin")
            with open(sent_path, "wb") as f_out:
                f_out.write(payload)

            try:
                self._setup_adb_used = True
                await asyncio.to_thread(
                    adb_transport.run,
                    ["push", "-Z", sent_path, self._device_spot_path],
                    timeout=transfer_timeout_sec,
                    attempts=1,
                )
                await asyncio.to_thread(
                    adb_transport.run,
                    ["pull", "-Z", self._device_spot_path, recv_path],
                    timeout=transfer_timeout_sec,
                    attempts=1,
                )
                asserts.assert_true(
                    os.path.exists(recv_path),
                    f"Epoch {epoch}: Spot-check pulled file missing: "
                    f"{recv_path}",
                )
                with open(recv_path, "rb") as f_in:
                    actual_hash = hashlib.sha256(f_in.read()).hexdigest()
                asserts.assert_equal(
                    actual_hash,
                    expected_hash,
                    f"Epoch {epoch}: ADB SHA-256 mismatch "
                    f"(expected={expected_hash}, actual={actual_hash})",
                )
                _LOGGER.info(
                    "Epoch %d: ADB SHA-256 spot check passed (%d bytes, "
                    "sha256=%s)",
                    epoch,
                    spot_size_bytes,
                    actual_hash,
                )
            finally:
                try:
                    await asyncio.to_thread(
                        adb_transport.run,
                        ["shell", "rm", "-f", self._device_spot_path],
                        timeout=_ADB_CLEANUP_TIMEOUT_SEC,
                        attempts=1,
                    )
                except errors.HoneydewError as err:
                    _LOGGER.warning(
                        "Epoch %d: Failed to remove %s: %s",
                        epoch,
                        self._device_spot_path,
                        err,
                    )

    async def _sample_cdc_inspect_metrics(self) -> dict[str, int]:
        """Collects best-effort USB CDC / netstack drop counters via Inspect."""
        selectors = [_USB_CDC_FUNCTION_INSPECT_SELECTOR]
        if self._cdc_iface_id is not None:
            selectors.append(
                f"core/network/netstack:root/Devices/{self._cdc_iface_id}"
            )
        try:
            inspect_data = await asyncio.to_thread(
                self.dut.get_inspect_data, selectors=selectors
            )
            return _extract_usb_cdc_inspect_metrics(inspect_data)
        except Exception as err:
            _LOGGER.debug("Best-effort CDC Inspect query failed: %s", err)
            return {}

    async def test_usb_1tb_concurrent_stress(self) -> None:
        """Runs concurrent CDC+ADB stress epochs until byte floors are met.

        Raises:
            mobly.signals.TestFailure: If throughput, bidirectional byte,
                reboot, link speed, memory, IRQ storm, integrity, or duration
                invariants are violated.
            errors.HoneydewError: If FFX, FIDL, or ADB transport calls fail.
            RuntimeError: If `iperf3` server or client encounters a fatal error.
        """
        params = (
            self._params
            if self._params is not None
            else _parse_and_validate_params(self.user_params)
        )

        total_cdc_tx = 0
        total_cdc_rx = 0
        total_adb_tx = 0
        total_adb_rx = 0
        total_retransmits = 0
        epoch = 0
        test_start = time.monotonic()

        _LOGGER.info(
            "Starting 1 TB Concurrent USB Stress: target=%.2f GB, "
            "min_per_iface=%.2f GB, epoch=%.1fs, max_duration=%.1fs",
            params.target_bytes / _BYTES_PER_GB,
            params.min_per_interface_bytes / _BYTES_PER_GB,
            params.epoch_duration_sec,
            params.max_duration_sec,
        )

        initial_kmem = await kernel_memory.take_kernel_memory_snapshot(self.dut)
        asserts.assert_greater(
            initial_kmem.free_bytes,
            0,
            "No free kernel memory before stress loop",
        )

        while not (
            (total_cdc_tx + total_cdc_rx + total_adb_tx + total_adb_rx)
            >= params.target_bytes
            and (total_cdc_tx + total_cdc_rx) >= params.min_per_interface_bytes
            and (total_adb_tx + total_adb_rx) >= params.min_per_interface_bytes
        ):
            elapsed_total = time.monotonic() - test_start
            cdc_cum = total_cdc_tx + total_cdc_rx
            adb_cum = total_adb_tx + total_adb_rx
            total_cum = cdc_cum + adb_cum
            if elapsed_total >= params.max_duration_sec:
                asserts.fail(
                    f"Exceeded max_duration_sec={params.max_duration_sec:.1f}s "
                    f"(elapsed={elapsed_total:.1f}s) before reaching targets: "
                    f"total={total_cum}/{params.target_bytes} B, "
                    f"cdc={cdc_cum}/{params.min_per_interface_bytes} B, "
                    f"adb={adb_cum}/{params.min_per_interface_bytes} B"
                )

            epoch += 1
            pre_irq: IrqStormSnapshot | None = None
            pre_dwc3: dict[str, Dwc3IrqSnapshot] | None = None
            if params.verify_no_irq_storm:
                pre_irq = await take_irq_storm_snapshot(self.dut)
                pre_dwc3 = collect_dwc3_irq_metrics(self.dut)

            with usb_lib.HoneydewRingBuffer():
                winner: BaseException | None = None
                try:
                    async with asyncio.TaskGroup() as tg:
                        cdc_task = tg.create_task(
                            self._run_cdc_iperf3_epoch(
                                duration_sec=params.epoch_duration_sec,
                                bitrate=params.iperf3_bitrate,
                                port=params.iperf3_port,
                                parallel=params.iperf3_parallel_streams,
                            )
                        )
                        adb_task = tg.create_task(
                            self._run_adb_epoch(
                                duration_sec=params.epoch_duration_sec,
                                chunk_size_bytes=params.adb_chunk_size_bytes,
                                transfer_timeout_sec=(
                                    params.adb_transfer_timeout_sec
                                ),
                            )
                        )
                except BaseExceptionGroup as exc_group:
                    winner = _unwrap_exception_group(exc_group)
                if winner is not None:
                    raise winner
            cdc_stats = cdc_task.result()
            adb_stats = adb_task.result()

            await self._run_adb_spot_check(
                epoch=epoch,
                spot_size_bytes=params.adb_spot_check_size_bytes,
                transfer_timeout_sec=params.adb_transfer_timeout_sec,
            )

            asserts.assert_greater(
                cdc_stats.tx_bytes,
                0,
                f"Epoch {epoch}: CDC TX bytes must be > 0",
            )
            asserts.assert_greater(
                cdc_stats.rx_bytes,
                0,
                f"Epoch {epoch}: CDC RX bytes must be > 0",
            )
            asserts.assert_greater(
                adb_stats.tx_bytes,
                0,
                f"Epoch {epoch}: ADB TX bytes must be > 0",
            )
            asserts.assert_greater(
                adb_stats.rx_bytes,
                0,
                f"Epoch {epoch}: ADB RX bytes must be > 0",
            )

            cdc_dur = max(cdc_stats.duration_sec, _MIN_DURATION_SEC)
            adb_dur = max(adb_stats.duration_sec, _MIN_DURATION_SEC)
            cdc_mb_s = cdc_stats.total_bytes / (_BYTES_PER_MB * cdc_dur)
            adb_mb_s = adb_stats.total_bytes / (_BYTES_PER_MB * adb_dur)
            asserts.assert_greater_equal(
                cdc_mb_s,
                params.min_interface_throughput_mb_per_sec,
                f"Epoch {epoch}: CDC throughput {cdc_mb_s:.2f} MB/s below "
                f"floor {params.min_interface_throughput_mb_per_sec:.2f} MB/s",
            )
            asserts.assert_greater_equal(
                adb_mb_s,
                params.min_interface_throughput_mb_per_sec,
                f"Epoch {epoch}: ADB throughput {adb_mb_s:.2f} MB/s below "
                f"floor {params.min_interface_throughput_mb_per_sec:.2f} MB/s",
            )

            total_cdc_tx += cdc_stats.tx_bytes
            total_cdc_rx += cdc_stats.rx_bytes
            total_adb_tx += adb_stats.tx_bytes
            total_adb_rx += adb_stats.rx_bytes
            total_retransmits += cdc_stats.retransmits

            current_boot_id = await self.dut.boot_id()
            asserts.assert_equal(
                current_boot_id,
                self._initial_boot_id,
                f"DUT rebooted during epoch {epoch}: "
                f"initial={self._initial_boot_id}, current={current_boot_id}",
            )
            _LOGGER.debug(
                "Epoch %d: boot_id verified (%s)", epoch, current_boot_id
            )

            await asyncio.to_thread(
                assert_link_speed,
                self.dut,
                expected=params.expected_usb_link_speed,
                phase=f"epoch {epoch}",
            )

            if params.verify_no_irq_storm:
                assert pre_irq is not None
                assert pre_dwc3 is not None
                post_irq = await take_irq_storm_snapshot(self.dut)
                post_dwc3 = collect_dwc3_irq_metrics(self.dut)
                assert_no_irq_storm(
                    pre_irq,
                    post_irq,
                    phase=f"epoch {epoch}",
                    max_dispatcher_request_rate_hz=(
                        params.max_dispatcher_request_rate_hz
                    ),
                    max_hw_irq_rate_hz=params.max_hw_irq_rate_hz,
                )
                assert_no_dwc3_unhandled_irq_storm(
                    pre_dwc3,
                    post_dwc3,
                    before_irq_snapshot=pre_irq,
                    after_irq_snapshot=post_irq,
                    phase=f"epoch {epoch}",
                    max_dwc3_unhandled_irq_delta=(
                        params.max_dwc3_unhandled_irq_delta
                    ),
                )

            end_kmem = await kernel_memory.take_kernel_memory_snapshot(self.dut)
            asserts.assert_greater(
                end_kmem.free_bytes,
                0,
                f"Epoch {epoch}: No free memory after epoch",
            )

            cdc_inspect = await self._sample_cdc_inspect_metrics()

            cdc_cum = total_cdc_tx + total_cdc_rx
            adb_cum = total_adb_tx + total_adb_rx
            total_cum = cdc_cum + adb_cum
            elapsed_now = max(time.monotonic() - test_start, _MIN_DURATION_SEC)
            pct_done = min(
                100.0, 100.0 * total_cum / max(params.target_bytes, 1)
            )
            avg_rate_b_s = total_cum / elapsed_now
            remaining_bytes = max(0, params.target_bytes - total_cum)
            eta_sec = (
                remaining_bytes / avg_rate_b_s
                if avg_rate_b_s > 0
                else float("inf")
            )
            cdc_tx_mb_s = cdc_stats.tx_bytes / (_BYTES_PER_MB * cdc_dur)
            cdc_rx_mb_s = cdc_stats.rx_bytes / (_BYTES_PER_MB * cdc_dur)
            adb_tx_mb_s = adb_stats.tx_bytes / (_BYTES_PER_MB * adb_dur)
            adb_rx_mb_s = adb_stats.rx_bytes / (_BYTES_PER_MB * adb_dur)

            _LOGGER.info(
                "Epoch %d: CDC TX=%.2f RX=%.2f MB/s (retrans=%d) | "
                "ADB TX=%.2f RX=%.2f MB/s (chunks=%d/%d) | "
                "Cum=%.2f/%.2f GB (%.1f%%, CDC=%.2f GB, ADB=%.2f GB) | "
                "ETA=%.0fs | mem(free=%d, vmo=%d, used=%d B) | inspect=%s",
                epoch,
                cdc_tx_mb_s,
                cdc_rx_mb_s,
                cdc_stats.retransmits,
                adb_tx_mb_s,
                adb_rx_mb_s,
                adb_stats.chunks_pushed,
                adb_stats.chunks_pulled,
                total_cum / _BYTES_PER_GB,
                params.target_bytes / _BYTES_PER_GB,
                pct_done,
                cdc_cum / _BYTES_PER_GB,
                adb_cum / _BYTES_PER_GB,
                eta_sec,
                end_kmem.free_bytes,
                end_kmem.vmo_bytes,
                end_kmem.used_bytes,
                cdc_inspect,
            )

        cdc_total = total_cdc_tx + total_cdc_rx
        adb_total = total_adb_tx + total_adb_rx
        grand_total = cdc_total + adb_total
        asserts.assert_greater_equal(grand_total, params.target_bytes)
        asserts.assert_greater_equal(cdc_total, params.min_per_interface_bytes)
        asserts.assert_greater_equal(adb_total, params.min_per_interface_bytes)
        asserts.assert_greater(total_cdc_tx, 0)
        asserts.assert_greater(total_cdc_rx, 0)
        asserts.assert_greater(total_adb_tx, 0)
        asserts.assert_greater(total_adb_rx, 0)

        total_elapsed = time.monotonic() - test_start
        _LOGGER.info(
            "1 TB Concurrent USB Stress PASSED in %d epochs (%.1fs): "
            "total=%.2f GB, CDC=%.2f GB (tx=%d, rx=%d, retrans=%d), "
            "ADB=%.2f GB (tx=%d, rx=%d)",
            epoch,
            total_elapsed,
            grand_total / _BYTES_PER_GB,
            cdc_total / _BYTES_PER_GB,
            total_cdc_tx,
            total_cdc_rx,
            total_retransmits,
            adb_total / _BYTES_PER_GB,
            total_adb_tx,
            total_adb_rx,
        )


if __name__ == "__main__":
    test_runner.main()
