# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""10 GB SSH streaming over USB CDC Ethernet with zero interface resets.

Verifies sustained 10 GiB host-to-DUT bulk transfer stability across Fuchsia's
USB CDC Ethernet driver (`usb-cdc-function`), `usb-peripheral`, and `dwc3`
while polling FFX/RCS and Netstack concurrently (see b/523412079).

Supported Mobly Test Params:
    transfer_size_mb (int): Total MiB to stream when `transfer_size_bytes` is
        unset (default: 10240, i.e., 10 GiB).
    transfer_size_bytes (int): Optional exact byte-count override for testing.
    chunk_size_bytes (int): Fixed host-side stdin write buffer size in bytes
        (default: 1048576, i.e., 1 MiB).
    probe_interval_sec (float): Interval in seconds between concurrent
        FFX/RCS (`ffx target echo`) and Netstack probes (default: 30.0).
    stream_timeout_sec (float): Maximum seconds allowed for the SSH stream
        phase before cancelling and terminating ssh (default: 1500.0).
    probe_timeout_sec (float): Timeout in seconds for each FFX/RCS, Netstack,
        and SSH sink probe (default: 30.0).
    max_dwc3_unhandled_irq_delta (int): Maximum allowed delta for DWC3
        `unhandled_irq_count` across the transfer (default: 100).
"""

import asyncio
import dataclasses
import hashlib
import ipaddress
import logging
import math
import subprocess
import threading
import time
from collections.abc import Callable, Mapping, Sequence
from typing import Any, cast

import fuchsia_base_test
from honeydew.affordances.connectivity.netstack import types as netstack_types
from mobly import asserts, test_runner
from usb_lib import cdc_ssh

_LOGGER = logging.getLogger(__name__)

_DEFAULT_TRANSFER_SIZE_MB = 10240
_DEFAULT_CHUNK_SIZE_BYTES = 1048576
_DEFAULT_PROBE_INTERVAL_SEC = 30.0
_INITIAL_MIDSTREAM_PROBE_DELAY_SEC = 5.0
_DEFAULT_STREAM_TIMEOUT_SEC = 1500.0
_DEFAULT_PROBE_TIMEOUT_SEC = 30.0
# Match usb_lib.dwc3_irq_metrics: tolerate bounded startup/spurious unhandled
# IRQs without masking an IRQ storm or controller reset during the stream.
_DEFAULT_MAX_DWC3_UNHANDLED_IRQ_DELTA = 100
_DEFAULT_SSH_CONNECT_TIMEOUT_SEC = 30
_SSH_WAIT_TIMEOUT_SEC = 60.0
# First-wins overrides for bulk streaming: disable PTY allocation/compression
# and raise keepalive budget to 60s (15s x 4) under 10 GiB USB saturation.
_CDC_SSH_EXTRA_OPTIONS = (
    "RequestTTY=no",
    "Compression=no",
    "ServerAliveInterval=15",
    "ServerAliveCountMax=4",
)

_ONLINE_WAIT_TIMEOUT_SEC = 120.0
_NETWORK_SETTLE_TIMEOUT_SEC = 60.0
_SINK_PROBE_PAYLOAD = b"12345"

_DWC3_INSPECT_SELECTOR = r"bootstrap/*-drivers\:*:root/dwc3"
_USB_PERIPHERAL_INSPECT_SELECTOR = r"bootstrap/*-drivers\:*:root/usb-peripheral"
_USB_CDC_INSPECT_SELECTOR = r"bootstrap/*-drivers\:*:root/usb-cdc-function"
_STREAM_PATTERN = bytes(range(33, 127))


@dataclasses.dataclass(frozen=True)
class _CdcInterfaceSnapshot:
    """Snapshot of a DUT USB CDC Ethernet interface from Netstack."""

    interface_id: int
    name: str
    mac: str | None
    link_local_ipv6s: tuple[str, ...]


@dataclasses.dataclass(frozen=True)
class _SshTargetConfig:
    """Resolved CDC SSH endpoint and authentication credentials."""

    endpoint: cdc_ssh.CdcEndpoint
    ssh_key_paths: tuple[str, ...]
    ssh_auth_sock: str | None


@dataclasses.dataclass(frozen=True)
class _StreamParams:
    """Validated Mobly user_params for a CDC SSH streaming run."""

    total_bytes: int
    chunk_size_bytes: int
    probe_interval_sec: float
    stream_timeout_sec: float
    probe_timeout_sec: float
    max_dwc3_unhandled_irq_delta: int


@dataclasses.dataclass(frozen=True)
class _Dwc3ResetSnapshot:
    """Point-in-time DWC3 controller reset and error counters from Inspect."""

    moniker: str
    irq_count: int
    unhandled_irq_count: int
    devt_disconnect: int
    devt_usb_reset: int
    core_power_down_count: int
    core_power_up_count: int
    connect_failures: int
    dci_disconnect_stall_count: int
    halt_controller_timeouts: int
    hw_reset_timeouts: int
    cmd_act_timeouts: int


@dataclasses.dataclass(frozen=True)
class _UsbPeripheralSnapshot:
    """Point-in-time usb-peripheral state and disconnect counters."""

    moniker: str
    host_connect_count: int
    host_disconnect_count: int
    unconfigure_all_count: int
    unconfigure_all_error_count: int
    config_generation: int


@dataclasses.dataclass(frozen=True)
class _UsbCdcFunctionSnapshot:
    """Point-in-time usb-cdc-function state and byte counters."""

    moniker: str
    online: bool
    configured: bool
    unconfiguring: bool
    set_configured_true_count: int
    set_configured_false_count: int
    bulk_in_total_bytes_tx: int
    bulk_out_total_bytes_rx: int


@dataclasses.dataclass(frozen=True)
class _UsbInspectSnapshot:
    """Combined Inspect snapshot across DWC3, usb-peripheral, and CDC."""

    dwc3: Mapping[str, _Dwc3ResetSnapshot]
    peripheral: Mapping[str, _UsbPeripheralSnapshot]
    cdc: Mapping[str, _UsbCdcFunctionSnapshot]
    missing_fields: tuple[str, ...] = ()


@dataclasses.dataclass(frozen=True)
class _StreamResult:
    """Outcome of the host-to-DUT SSH streaming transfer."""

    bytes_sent: int
    elapsed_sec: float
    sink_mode: str
    stdout_text: str
    stderr_text: str


def _strip_ipv6_scope(addr_str: str) -> str:
    raw = addr_str.strip().strip("[]")
    base_addr, _, _ = raw.partition("%")
    return str(ipaddress.IPv6Address(base_addr))


def _is_link_local_ipv6(addr_str: str) -> bool:
    try:
        ip_obj = ipaddress.IPv6Address(_strip_ipv6_scope(addr_str))
    except ValueError:
        return False
    return ip_obj.is_link_local


def _extract_cdc_interfaces(
    interfaces: Sequence[Any],
) -> tuple[_CdcInterfaceSnapshot, ...]:
    snapshots: list[_CdcInterfaceSnapshot] = []
    for iface in interfaces:
        if iface.name == "lo":
            continue
        if iface.port_class != netstack_types.PortClass.ETHERNET:
            continue
        link_local_ipv6s = tuple(
            _strip_ipv6_scope(str(ip).split("/")[0])
            for ip in iface.ipv6_addresses
            if _is_link_local_ipv6(str(ip).split("/")[0])
        )
        if not link_local_ipv6s:
            continue
        mac = str(iface.mac) if iface.mac is not None else None
        snapshots.append(
            _CdcInterfaceSnapshot(
                interface_id=int(iface.id_),
                name=str(iface.name),
                mac=mac,
                link_local_ipv6s=link_local_ipv6s,
            )
        )
    return tuple(snapshots)


def _find_cdc_interface_by_ip(
    interfaces: Sequence[Any],
    cdc_ipv6: str,
) -> _CdcInterfaceSnapshot:
    normalized_ip = _strip_ipv6_scope(cdc_ipv6)
    cdc_ifaces = _extract_cdc_interfaces(interfaces)
    matching = tuple(
        iface for iface in cdc_ifaces if normalized_ip in iface.link_local_ipv6s
    )
    asserts.assert_true(
        bool(matching),
        "Pre-flight check failed: No CDC Ethernet interface owns link-local "
        f"IPv6 {normalized_ip}; active={cdc_ifaces}.",
    )
    return matching[0]


def _run_sink_probe_cmd(
    target: _SshTargetConfig,
    remote_cmd: str,
    probe_timeout_sec: float,
) -> tuple[subprocess.CompletedProcess[bytes] | None, str]:
    """Run a short SSH sink probe command, catching timeouts and OS errors."""
    connect_timeout_sec = max(1, min(30, int(probe_timeout_sec)))
    cmd = cdc_ssh.build_cdc_ssh_cmd(
        target.endpoint,
        remote_cmd,
        ssh_key_paths=target.ssh_key_paths,
        ssh_auth_sock=target.ssh_auth_sock,
        connect_timeout_sec=connect_timeout_sec,
        extra_options=_CDC_SSH_EXTRA_OPTIONS,
    )
    try:
        completed = subprocess.run(
            cmd,
            input=_SINK_PROBE_PAYLOAD,
            capture_output=True,
            timeout=probe_timeout_sec,
            check=False,
        )
        return (completed, "")
    except (subprocess.TimeoutExpired, OSError) as err:
        err_msg = cdc_ssh.format_ssh_error(err)
        _LOGGER.warning(
            "Sink probe %r failed on %s: %s",
            remote_cmd,
            target.endpoint.target_addr,
            err_msg,
        )
        return (None, err_msg)


def _probe_sink_mode(
    target: _SshTargetConfig,
    probe_timeout_sec: float,
) -> str:
    # Probe `wc -c` first for minimal DUT CPU overhead, falling back to
    # `sha1sum` (guaranteed in `_sbase_bins_in_base` on eng builds, whereas `wc`
    # is only in on-demand packages), which also verifies payload integrity.
    wc_proc, wc_err = _run_sink_probe_cmd(target, "wc -c", probe_timeout_sec)
    if wc_proc is not None:
        wc_stdout = wc_proc.stdout.decode("utf-8", errors="replace").strip()
        wc_stderr = wc_proc.stderr.decode("utf-8", errors="replace").strip()
        if wc_proc.returncode == 0 and wc_stdout == str(
            len(_SINK_PROBE_PAYLOAD)
        ):
            return "wc"
        wc_desc = (
            f"rc={wc_proc.returncode}, stdout={wc_stdout!r}, "
            f"stderr={wc_stderr!r}"
        )
    else:
        wc_desc = wc_err

    sha_proc, sha_err = _run_sink_probe_cmd(
        target, "sha1sum", probe_timeout_sec
    )
    if sha_proc is not None:
        sha_stdout = sha_proc.stdout.decode("utf-8", errors="replace").strip()
        sha_stderr = sha_proc.stderr.decode("utf-8", errors="replace").strip()
        expected_sha1 = hashlib.sha1(_SINK_PROBE_PAYLOAD).hexdigest()
        sha_tokens = sha_stdout.split()
        if (
            sha_proc.returncode == 0
            and sha_tokens
            and sha_tokens[0].lower() == expected_sha1
        ):
            return "sha1sum"
        sha_desc = (
            f"rc={sha_proc.returncode}, stdout={sha_stdout!r}, "
            f"stderr={sha_stderr!r}"
        )
    else:
        sha_desc = sha_err

    asserts.fail(
        f"Neither 'wc -c' nor 'sha1sum' succeeded on "
        f"{target.endpoint.target_addr} over pinned SSH: "
        f"'wc -c'=({wc_desc}), 'sha1sum'=({sha_desc})"
    )
    raise AssertionError("unreachable")


def _make_deterministic_chunk(chunk_size_bytes: int) -> bytes:
    repeats = (chunk_size_bytes // len(_STREAM_PATTERN)) + 1
    return (_STREAM_PATTERN * repeats)[:chunk_size_bytes]


def _read_stream_to_chunks(stream: Any, chunks: list[bytes]) -> None:
    try:
        while data := stream.read(65536):
            chunks.append(data)
    finally:
        stream.close()


def _terminate_process(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.terminate()
    except (ProcessLookupError, OSError):
        return
    try:
        proc.wait(timeout=5.0)
    except subprocess.TimeoutExpired:
        try:
            proc.kill()
        except (ProcessLookupError, OSError):
            return
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired as err:
            _LOGGER.warning(
                "Timed out waiting for SSH child PID %s after SIGKILL: %s",
                getattr(proc, "pid", None),
                err,
            )


def _stream_payload_over_ssh(
    target: _SshTargetConfig,
    total_bytes: int,
    chunk_size_bytes: int,
    sink_mode: str,
    progress_cb: Callable[[int], None],
    cancel_event: threading.Event,
    register_proc: Callable[[subprocess.Popen[bytes] | None], None],
) -> _StreamResult:
    if sink_mode == "wc":
        remote_cmd = "wc -c"
    elif sink_mode == "sha1sum":
        remote_cmd = "sha1sum"
    else:
        raise ValueError(f"Unsupported sink_mode: {sink_mode!r}")

    chunk = _make_deterministic_chunk(min(chunk_size_bytes, total_bytes))
    chunk_view = memoryview(chunk)
    hasher = hashlib.sha1() if sink_mode == "sha1sum" else None

    proc: subprocess.Popen[bytes] | None = None
    stdout_thread: threading.Thread | None = None
    stderr_thread: threading.Thread | None = None
    stdout_chunks: list[bytes] = []
    stderr_chunks: list[bytes] = []
    start_time = time.monotonic()
    bytes_sent = 0
    stream_error: BaseException | None = None
    returncode: int | None = None

    try:
        cmd = cdc_ssh.build_cdc_ssh_cmd(
            target.endpoint,
            remote_cmd,
            ssh_key_paths=target.ssh_key_paths,
            ssh_auth_sock=target.ssh_auth_sock,
            connect_timeout_sec=_DEFAULT_SSH_CONNECT_TIMEOUT_SEC,
            extra_options=_CDC_SSH_EXTRA_OPTIONS,
        )
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        register_proc(proc)

        stdout_thread = threading.Thread(
            target=_read_stream_to_chunks,
            args=(proc.stdout, stdout_chunks),
            daemon=True,
        )
        stderr_thread = threading.Thread(
            target=_read_stream_to_chunks,
            args=(proc.stderr, stderr_chunks),
            daemon=True,
        )
        stdout_thread.start()
        stderr_thread.start()

        assert proc.stdin is not None
        try:
            while bytes_sent < total_bytes and not cancel_event.is_set():
                to_send = min(len(chunk), total_bytes - bytes_sent)
                payload_slice = (
                    chunk_view
                    if to_send == len(chunk)
                    else chunk_view[:to_send]
                )
                proc.stdin.write(payload_slice)
                if hasher is not None:
                    hasher.update(payload_slice)
                bytes_sent += to_send
                progress_cb(bytes_sent)
            if not cancel_event.is_set():
                proc.stdin.flush()
        except BrokenPipeError:
            _LOGGER.warning(
                "SSH stdin pipe broke after sending %d / %d bytes.",
                bytes_sent,
                total_bytes,
            )
        except BaseException as err:
            stream_error = err
        finally:
            try:
                proc.stdin.close()
            except OSError:
                pass

        if cancel_event.is_set() or stream_error is not None:
            _terminate_process(proc)
            returncode = proc.poll()
        else:
            try:
                returncode = proc.wait(timeout=_SSH_WAIT_TIMEOUT_SEC)
            except subprocess.TimeoutExpired as err:
                _terminate_process(proc)
                asserts.fail(
                    f"Timed out waiting {_SSH_WAIT_TIMEOUT_SEC:.1f}s for SSH "
                    f"process PID {getattr(proc, 'pid', None)} after sending "
                    f"{bytes_sent}/{total_bytes} bytes: {err}"
                )

        if stdout_thread.is_alive():
            stdout_thread.join(timeout=10.0)
        if stderr_thread.is_alive():
            stderr_thread.join(timeout=10.0)
        if stream_error is not None:
            raise stream_error
    finally:
        if proc is not None:
            if proc.poll() is None:
                _terminate_process(proc)
            if stdout_thread is None and proc.stdout is not None:
                try:
                    proc.stdout.close()
                except OSError:
                    pass
            if stderr_thread is None and proc.stderr is not None:
                try:
                    proc.stderr.close()
                except OSError:
                    pass
        if stdout_thread is not None and stdout_thread.is_alive():
            stdout_thread.join(timeout=10.0)
        if stderr_thread is not None and stderr_thread.is_alive():
            stderr_thread.join(timeout=10.0)
        register_proc(None)

    elapsed_sec = max(time.monotonic() - start_time, 1e-6)
    stdout_text = b"".join(stdout_chunks).decode("utf-8", errors="replace")
    stderr_text = b"".join(stderr_chunks).decode("utf-8", errors="replace")

    asserts.assert_equal(
        returncode,
        0,
        f"SSH streaming command {remote_cmd!r} failed with rc={returncode} "
        f"after {bytes_sent}/{total_bytes} bytes. "
        f"stdout={stdout_text!r}, stderr={stderr_text!r}",
    )
    asserts.assert_equal(
        bytes_sent,
        total_bytes,
        f"Streaming ended early: sent {bytes_sent} bytes, expected "
        f"{total_bytes} bytes.",
    )

    if sink_mode == "wc":
        stripped_out = stdout_text.strip()
        asserts.assert_true(
            stripped_out.isdigit(),
            f"Unexpected 'wc -c' output on DUT: {stdout_text!r} "
            f"(stderr={stderr_text!r})",
        )
        asserts.assert_equal(
            int(stripped_out),
            total_bytes,
            f"DUT 'wc -c' byte count mismatch: got {stripped_out}, expected "
            f"{total_bytes}.",
        )
    else:
        assert hasher is not None
        expected_sha1 = hasher.hexdigest()
        tokens = stdout_text.strip().split()
        asserts.assert_true(
            bool(tokens),
            f"Empty 'sha1sum' output on DUT (stderr={stderr_text!r})",
        )
        asserts.assert_equal(
            tokens[0].lower(),
            expected_sha1,
            f"DUT 'sha1sum' digest mismatch: got {tokens[0]!r}, expected "
            f"{expected_sha1!r}.",
        )

    return _StreamResult(
        bytes_sent=bytes_sent,
        elapsed_sec=elapsed_sec,
        sink_mode=sink_mode,
        stdout_text=stdout_text.strip(),
        stderr_text=stderr_text.strip(),
    )


def _read_required_dict(
    mapping: Mapping[str, Any],
    key: str,
    path: str,
    missing_fields: list[str],
) -> Mapping[str, Any] | None:
    val = mapping.get(key)
    if not isinstance(val, Mapping):
        missing_fields.append(f"Missing Inspect node {path}.{key}")
        return None
    return val


def _read_required_int(
    mapping: Mapping[str, Any],
    key: str,
    path: str,
    missing_fields: list[str],
) -> int:
    val = mapping.get(key)
    if isinstance(val, bool) or not isinstance(val, int):
        missing_fields.append(f"Missing Inspect key {path}.{key}")
        return 0
    return int(val)


def _read_required_bool(
    mapping: Mapping[str, Any],
    key: str,
    path: str,
    missing_fields: list[str],
) -> bool:
    val = mapping.get(key)
    if not isinstance(val, bool):
        missing_fields.append(f"Missing Inspect key {path}.{key}")
        return False
    return val


def _capture_usb_inspect_snapshot(
    dut: Any,
    *,
    timeout_sec: float = _DEFAULT_PROBE_TIMEOUT_SEC,
) -> _UsbInspectSnapshot:
    inspect_collection = dut.get_inspect_data(
        selectors=[
            _DWC3_INSPECT_SELECTOR,
            _USB_PERIPHERAL_INSPECT_SELECTOR,
            _USB_CDC_INSPECT_SELECTOR,
        ],
        timeout=timeout_sec,
    )
    dwc3_map: dict[str, _Dwc3ResetSnapshot] = {}
    peripheral_map: dict[str, _UsbPeripheralSnapshot] = {}
    cdc_map: dict[str, _UsbCdcFunctionSnapshot] = {}
    missing_fields: list[str] = []

    for entry in inspect_collection.data:
        moniker = str(getattr(entry, "moniker", ""))
        root = (entry.payload or {}).get("root", {})
        if not isinstance(root, dict):
            continue

        dwc3_node = root.get("dwc3")
        if isinstance(dwc3_node, dict):
            dwc3_path = f"dwc3[{moniker}]"
            event_counts = _read_required_dict(
                dwc3_node, "event_counts", dwc3_path, missing_fields
            )
            suspend_metrics = _read_required_dict(
                dwc3_node, "suspend_metrics", dwc3_path, missing_fields
            )
            irq_count = _read_required_int(
                dwc3_node, "irq_count", dwc3_path, missing_fields
            )
            unhandled_irq_count = _read_required_int(
                dwc3_node, "unhandled_irq_count", dwc3_path, missing_fields
            )
            if event_counts is not None and suspend_metrics is not None:
                events_path = f"{dwc3_path}.event_counts"
                suspend_path = f"{dwc3_path}.suspend_metrics"
                dwc3_map[moniker] = _Dwc3ResetSnapshot(
                    moniker=moniker,
                    irq_count=irq_count,
                    unhandled_irq_count=unhandled_irq_count,
                    devt_disconnect=_read_required_int(
                        event_counts,
                        "DEVT_DISCONNECT",
                        events_path,
                        missing_fields,
                    ),
                    devt_usb_reset=_read_required_int(
                        event_counts,
                        "DEVT_USB_RESET",
                        events_path,
                        missing_fields,
                    ),
                    core_power_down_count=_read_required_int(
                        suspend_metrics,
                        "core_power_down_count",
                        suspend_path,
                        missing_fields,
                    ),
                    core_power_up_count=_read_required_int(
                        suspend_metrics,
                        "core_power_up_count",
                        suspend_path,
                        missing_fields,
                    ),
                    connect_failures=_read_required_int(
                        suspend_metrics,
                        "connect_failures",
                        suspend_path,
                        missing_fields,
                    ),
                    dci_disconnect_stall_count=_read_required_int(
                        suspend_metrics,
                        "dci_disconnect_stall_count",
                        suspend_path,
                        missing_fields,
                    ),
                    halt_controller_timeouts=_read_required_int(
                        suspend_metrics,
                        "halt_controller_timeouts",
                        suspend_path,
                        missing_fields,
                    ),
                    hw_reset_timeouts=_read_required_int(
                        suspend_metrics,
                        "hw_reset_timeouts",
                        suspend_path,
                        missing_fields,
                    ),
                    cmd_act_timeouts=_read_required_int(
                        suspend_metrics,
                        "cmd_act_timeouts",
                        suspend_path,
                        missing_fields,
                    ),
                )

        peripheral_node = root.get("usb-peripheral")
        if isinstance(peripheral_node, dict):
            periph_path = f"usb-peripheral[{moniker}]"
            p_state = _read_required_dict(
                peripheral_node, "peripheral_state", periph_path, missing_fields
            )
            if p_state is not None:
                state_path = f"{periph_path}.peripheral_state"
                peripheral_map[moniker] = _UsbPeripheralSnapshot(
                    moniker=moniker,
                    host_connect_count=_read_required_int(
                        p_state,
                        "host_connect_count",
                        state_path,
                        missing_fields,
                    ),
                    host_disconnect_count=_read_required_int(
                        p_state,
                        "host_disconnect_count",
                        state_path,
                        missing_fields,
                    ),
                    unconfigure_all_count=_read_required_int(
                        p_state,
                        "unconfigure_all_count",
                        state_path,
                        missing_fields,
                    ),
                    unconfigure_all_error_count=_read_required_int(
                        p_state,
                        "unconfigure_all_error_count",
                        state_path,
                        missing_fields,
                    ),
                    config_generation=_read_required_int(
                        p_state,
                        "config_generation",
                        state_path,
                        missing_fields,
                    ),
                )

        cdc_node = root.get("usb-cdc-function")
        if isinstance(cdc_node, dict):
            cdc_path = f"usb-cdc-function[{moniker}]"
            bulk_in = _read_required_dict(
                cdc_node, "bulk_in", cdc_path, missing_fields
            )
            bulk_out = _read_required_dict(
                cdc_node, "bulk_out", cdc_path, missing_fields
            )
            online = _read_required_bool(
                cdc_node, "online", cdc_path, missing_fields
            )
            configured = _read_required_bool(
                cdc_node, "configured", cdc_path, missing_fields
            )
            unconfiguring = _read_required_bool(
                cdc_node, "unconfiguring", cdc_path, missing_fields
            )
            set_true = _read_required_int(
                cdc_node,
                "set_configured_true_count",
                cdc_path,
                missing_fields,
            )
            set_false = _read_required_int(
                cdc_node,
                "set_configured_false_count",
                cdc_path,
                missing_fields,
            )
            if bulk_in is not None and bulk_out is not None:
                cdc_map[moniker] = _UsbCdcFunctionSnapshot(
                    moniker=moniker,
                    online=online,
                    configured=configured,
                    unconfiguring=unconfiguring,
                    set_configured_true_count=set_true,
                    set_configured_false_count=set_false,
                    bulk_in_total_bytes_tx=_read_required_int(
                        bulk_in,
                        "total_bytes_tx",
                        f"{cdc_path}.bulk_in",
                        missing_fields,
                    ),
                    bulk_out_total_bytes_rx=_read_required_int(
                        bulk_out,
                        "total_bytes_rx",
                        f"{cdc_path}.bulk_out",
                        missing_fields,
                    ),
                )

    return _UsbInspectSnapshot(
        dwc3=dwc3_map,
        peripheral=peripheral_map,
        cdc=cdc_map,
        missing_fields=tuple(missing_fields),
    )


def _assert_cdc_interface_unchanged(
    baseline: _CdcInterfaceSnapshot,
    interfaces: Sequence[Any],
    phase: str,
) -> _CdcInterfaceSnapshot:
    cdc_ifaces = _extract_cdc_interfaces(interfaces)
    matching = tuple(
        iface
        for iface in cdc_ifaces
        if iface.interface_id == baseline.interface_id
    )
    asserts.assert_true(
        bool(matching),
        f"[{phase}] CDC Ethernet interface id={baseline.interface_id} "
        f"({baseline.name}) disappeared or reset; active={cdc_ifaces}",
    )
    current = matching[0]
    for ip in baseline.link_local_ipv6s:
        asserts.assert_in(
            ip,
            current.link_local_ipv6s,
            f"[{phase}] CDC interface {current.name} lost link-local IPv6 "
            f"{ip}: current={current.link_local_ipv6s}",
        )
    return current


def _assert_zero_counter_deltas(
    violations: list[str],
    layer: str,
    moniker: str,
    before_obj: object,
    after_obj: object,
    fields: Sequence[str],
) -> None:
    for field in fields:
        before_val = int(getattr(before_obj, field))
        after_val = int(getattr(after_obj, field))
        delta = after_val - before_val
        if delta != 0:
            violations.append(
                f"{layer}[{moniker}].{field} changed: "
                f"{before_val} -> {after_val} (delta={delta:+d})"
            )


def _assert_zero_resets(
    before: _UsbInspectSnapshot,
    after: _UsbInspectSnapshot,
    *,
    total_bytes: int,
    max_dwc3_unhandled_irq_delta: int,
) -> None:
    violations: list[str] = []

    for phase, snapshot in (("before", before), ("after", after)):
        for missing in snapshot.missing_fields:
            violations.append(f"[{phase}] {missing}")

    for label, mapping in (
        ("before.dwc3", before.dwc3),
        ("after.dwc3", after.dwc3),
        ("before.peripheral", before.peripheral),
        ("after.peripheral", after.peripheral),
        ("before.cdc", before.cdc),
        ("after.cdc", after.cdc),
    ):
        if not mapping:
            violations.append(f"Missing Inspect snapshot for {label}")

    if set(before.dwc3.keys()) != set(after.dwc3.keys()):
        violations.append(
            f"DWC3 monikers changed: {sorted(before.dwc3)} -> "
            f"{sorted(after.dwc3)}"
        )
    if set(before.peripheral.keys()) != set(after.peripheral.keys()):
        violations.append(
            f"usb-peripheral monikers changed: {sorted(before.peripheral)} -> "
            f"{sorted(after.peripheral)}"
        )
    if set(before.cdc.keys()) != set(after.cdc.keys()):
        violations.append(
            f"usb-cdc-function monikers changed: {sorted(before.cdc)} -> "
            f"{sorted(after.cdc)}"
        )

    dwc3_zero_fields = (
        "devt_disconnect",
        "devt_usb_reset",
        "core_power_down_count",
        "core_power_up_count",
        "connect_failures",
        "dci_disconnect_stall_count",
        "halt_controller_timeouts",
        "hw_reset_timeouts",
        "cmd_act_timeouts",
    )
    for moniker in sorted(set(before.dwc3) & set(after.dwc3)):
        pre_dwc3 = before.dwc3[moniker]
        post_dwc3 = after.dwc3[moniker]
        _assert_zero_counter_deltas(
            violations, "dwc3", moniker, pre_dwc3, post_dwc3, dwc3_zero_fields
        )
        unhandled_delta = (
            post_dwc3.unhandled_irq_count - pre_dwc3.unhandled_irq_count
        )
        irq_delta = post_dwc3.irq_count - pre_dwc3.irq_count
        _LOGGER.info(
            "Inspect dwc3[%s]: irq_delta=%+d unhandled_irq_delta=%+d "
            "devt_reset=%+d devt_disconnect=%+d suspend_metrics("
            "power_down=%d->%d power_up=%d->%d connect_failures=%d->%d "
            "dci_stall=%d->%d halt_to=%d->%d hw_reset_to=%d->%d "
            "cmd_act_to=%d->%d)",
            moniker,
            irq_delta,
            unhandled_delta,
            post_dwc3.devt_usb_reset - pre_dwc3.devt_usb_reset,
            post_dwc3.devt_disconnect - pre_dwc3.devt_disconnect,
            pre_dwc3.core_power_down_count,
            post_dwc3.core_power_down_count,
            pre_dwc3.core_power_up_count,
            post_dwc3.core_power_up_count,
            pre_dwc3.connect_failures,
            post_dwc3.connect_failures,
            pre_dwc3.dci_disconnect_stall_count,
            post_dwc3.dci_disconnect_stall_count,
            pre_dwc3.halt_controller_timeouts,
            post_dwc3.halt_controller_timeouts,
            pre_dwc3.hw_reset_timeouts,
            post_dwc3.hw_reset_timeouts,
            pre_dwc3.cmd_act_timeouts,
            post_dwc3.cmd_act_timeouts,
        )
        if (
            unhandled_delta < 0
            or unhandled_delta > max_dwc3_unhandled_irq_delta
        ):
            violations.append(
                f"dwc3[{moniker}].unhandled_irq_count delta {unhandled_delta} "
                f"exceeded [0, {max_dwc3_unhandled_irq_delta}]"
            )

    peripheral_zero_fields = (
        "host_connect_count",
        "host_disconnect_count",
        "unconfigure_all_count",
        "unconfigure_all_error_count",
        "config_generation",
    )
    for moniker in sorted(set(before.peripheral) & set(after.peripheral)):
        pre_periph = before.peripheral[moniker]
        post_periph = after.peripheral[moniker]
        _assert_zero_counter_deltas(
            violations,
            "usb-peripheral",
            moniker,
            pre_periph,
            post_periph,
            peripheral_zero_fields,
        )
        _LOGGER.info(
            "Inspect usb-peripheral[%s]: host_connect=%d->%d "
            "host_disconnect=%d->%d unconfigure_all=%d->%d config_gen=%d->%d",
            moniker,
            pre_periph.host_connect_count,
            post_periph.host_connect_count,
            pre_periph.host_disconnect_count,
            post_periph.host_disconnect_count,
            pre_periph.unconfigure_all_count,
            post_periph.unconfigure_all_count,
            pre_periph.config_generation,
            post_periph.config_generation,
        )

    cdc_zero_fields = (
        "set_configured_true_count",
        "set_configured_false_count",
    )
    total_cdc_rx_delta = 0
    for moniker in sorted(set(before.cdc) & set(after.cdc)):
        pre_cdc = before.cdc[moniker]
        post_cdc = after.cdc[moniker]
        if not post_cdc.online:
            violations.append(
                f"usb-cdc-function[{moniker}].online is False post-stream"
            )
        if not post_cdc.configured:
            violations.append(
                f"usb-cdc-function[{moniker}].configured is False post-stream"
            )
        if post_cdc.unconfiguring:
            violations.append(
                f"usb-cdc-function[{moniker}].unconfiguring is True post-stream"
            )
        _assert_zero_counter_deltas(
            violations,
            "usb-cdc-function",
            moniker,
            pre_cdc,
            post_cdc,
            cdc_zero_fields,
        )
        rx_delta = (
            post_cdc.bulk_out_total_bytes_rx - pre_cdc.bulk_out_total_bytes_rx
        )
        tx_delta = (
            post_cdc.bulk_in_total_bytes_tx - pre_cdc.bulk_in_total_bytes_tx
        )
        total_cdc_rx_delta += rx_delta
        _LOGGER.info(
            "Inspect usb-cdc-function[%s]: online=%s configured=%s "
            "bulk_out_rx_delta=%d bytes bulk_in_tx_delta=%d bytes",
            moniker,
            post_cdc.online,
            post_cdc.configured,
            rx_delta,
            tx_delta,
        )

    if before.cdc and after.cdc and total_cdc_rx_delta < total_bytes:
        violations.append(
            f"usb-cdc-function total bulk_out_total_bytes_rx delta "
            f"({total_cdc_rx_delta}) < streamed bytes ({total_bytes}); "
            "traffic may not have traversed USB CDC!"
        )

    asserts.assert_false(
        bool(violations),
        "USB/CDC/DWC3 reset or transport invariants violated:\n  - "
        + "\n  - ".join(violations),
    )


def _parse_int_param(
    user_params: Mapping[str, Any],
    name: str,
    default: int,
    *,
    min_value: int,
) -> int:
    raw = user_params.get(name, default)
    if isinstance(raw, bool):
        asserts.fail(f"{name} must be an integer, got bool {raw!r}.")
    try:
        value = int(raw)
    except (TypeError, ValueError) as err:
        asserts.fail(f"Invalid integer for {name}: {raw!r} ({err}).")
        raise AssertionError("unreachable") from err
    asserts.assert_true(
        value >= min_value,
        f"{name} must be >= {min_value}, got {value}.",
    )
    return value


def _parse_float_param(
    user_params: Mapping[str, Any],
    name: str,
    default: float,
) -> float:
    raw = user_params.get(name, default)
    if isinstance(raw, bool):
        asserts.fail(f"{name} must be a finite number, got bool {raw!r}.")
    try:
        value = float(raw)
    except (TypeError, ValueError) as err:
        asserts.fail(f"Invalid float for {name}: {raw!r} ({err}).")
        raise AssertionError("unreachable") from err
    asserts.assert_true(
        math.isfinite(value) and value > 0.0,
        f"{name} must be finite and > 0, got {value!r}.",
    )
    return value


def _parse_stream_params(user_params: Mapping[str, Any]) -> _StreamParams:
    """Validate and normalize Mobly `user_params` for streaming."""
    if user_params.get("transfer_size_bytes") is not None:
        total_bytes = _parse_int_param(
            user_params, "transfer_size_bytes", 0, min_value=1
        )
    else:
        transfer_mb = _parse_int_param(
            user_params,
            "transfer_size_mb",
            _DEFAULT_TRANSFER_SIZE_MB,
            min_value=1,
        )
        total_bytes = transfer_mb * 1024 * 1024

    return _StreamParams(
        total_bytes=total_bytes,
        chunk_size_bytes=_parse_int_param(
            user_params,
            "chunk_size_bytes",
            _DEFAULT_CHUNK_SIZE_BYTES,
            min_value=1,
        ),
        probe_interval_sec=_parse_float_param(
            user_params,
            "probe_interval_sec",
            _DEFAULT_PROBE_INTERVAL_SEC,
        ),
        stream_timeout_sec=_parse_float_param(
            user_params,
            "stream_timeout_sec",
            _DEFAULT_STREAM_TIMEOUT_SEC,
        ),
        probe_timeout_sec=_parse_float_param(
            user_params,
            "probe_timeout_sec",
            _DEFAULT_PROBE_TIMEOUT_SEC,
        ),
        max_dwc3_unhandled_irq_delta=_parse_int_param(
            user_params,
            "max_dwc3_unhandled_irq_delta",
            _DEFAULT_MAX_DWC3_UNHANDLED_IRQ_DELTA,
            min_value=0,
        ),
    )


async def _list_netstack_interfaces(
    dut: Any,
    timeout_sec: float,
) -> Sequence[Any]:
    """List Netstack interfaces within `timeout_sec`, reconnecting if stale."""
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout_sec
    try:
        return cast(
            Sequence[Any],
            await asyncio.wait_for(
                dut.netstack.list_interfaces(),
                timeout=timeout_sec,
            ),
        )
    except Exception as err:
        connect_proxy = getattr(dut.netstack, "_connect_proxy", None)
        if not callable(connect_proxy):
            raise
        remaining = deadline - loop.time()
        if remaining <= 0:
            raise TimeoutError(
                "Timed out listing Netstack interfaces before proxy reconnect"
            ) from err
        _LOGGER.debug(
            "Reconnecting netstack proxy after %s: %s",
            type(err).__name__,
            err,
        )
        try:
            connect_proxy()
        except Exception as reconnect_err:
            _LOGGER.debug("Netstack proxy reconnect failed: %s", reconnect_err)
            raise err from reconnect_err
        remaining = deadline - loop.time()
        if remaining <= 0:
            raise TimeoutError(
                "Timed out listing Netstack interfaces after proxy reconnect"
            ) from err
        return cast(
            Sequence[Any],
            await asyncio.wait_for(
                dut.netstack.list_interfaces(),
                timeout=remaining,
            ),
        )


async def _drain_stream_task(
    stream_task: asyncio.Task[_StreamResult],
    primary_err: BaseException,
) -> None:
    """Wait briefly for cancelled `stream_task` and log secondary errors."""
    done, _ = await asyncio.wait({stream_task}, timeout=20.0)
    if stream_task in done:
        if stream_task.cancelled():
            return
        exc = stream_task.exception()
        if exc is not None and exc is not primary_err:
            _LOGGER.warning(
                "Stream task raised secondary exception during cleanup: %s",
                exc,
                exc_info=exc,
            )
        return

    _LOGGER.warning(
        "Timed out waiting 20.0s for SSH stream worker task to exit."
    )

    def _consume_late_exception(task: asyncio.Task[_StreamResult]) -> None:
        if task.cancelled():
            return
        exc = task.exception()
        if exc is not None and exc is not primary_err:
            _LOGGER.warning(
                "Late SSH stream task exception after drain timeout: %s",
                exc,
                exc_info=exc,
            )

    stream_task.add_done_callback(_consume_late_exception)


def _log_failure_inspect_snapshot(
    dut: Any,
    pre_inspect: _UsbInspectSnapshot,
    timeout_sec: float,
) -> None:
    """Capture and log a best-effort Inspect reset snapshot on failure."""
    try:
        fail_inspect = _capture_usb_inspect_snapshot(
            dut, timeout_sec=timeout_sec
        )
        dwc3_summary = [
            (
                f"{moniker}:unhandled="
                f"{pre_inspect.dwc3[moniker].unhandled_irq_count}->"
                f"{snap.unhandled_irq_count},"
                f"reset={pre_inspect.dwc3[moniker].devt_usb_reset}->"
                f"{snap.devt_usb_reset},"
                f"disconnect={pre_inspect.dwc3[moniker].devt_disconnect}->"
                f"{snap.devt_disconnect}"
            )
            if moniker in pre_inspect.dwc3
            else (
                f"{moniker}:unhandled={snap.unhandled_irq_count},"
                f"reset={snap.devt_usb_reset},"
                f"disconnect={snap.devt_disconnect}"
            )
            for moniker, snap in sorted(fail_inspect.dwc3.items())
        ]
        cdc_summary = [
            (
                f"{moniker}:online={snap.online},configured={snap.configured},"
                f"set_false={snap.set_configured_false_count},"
                f"rx={snap.bulk_out_total_bytes_rx}"
            )
            for moniker, snap in sorted(fail_inspect.cdc.items())
        ]
        _LOGGER.error(
            "Failure Inspect snapshot: dwc3=[%s] cdc=[%s] missing=%s",
            "; ".join(dwc3_summary),
            "; ".join(cdc_summary),
            fail_inspect.missing_fields,
        )
    except Exception as err:
        _LOGGER.warning("Best-effort failure Inspect snapshot failed: %s", err)


class Cdc10GbStreamingTest(fuchsia_base_test.FuchsiaBaseTest):
    """Mobly suite streaming 10 GiB over USB CDC SSH with FFX/RCS polling."""

    async def setup_class(self) -> None:
        """Validates DUT health and pins the USB CDC link-local IPv6 route."""
        await super().setup_class()
        self._ssh_target: _SshTargetConfig | None = None
        await self._wait_for_cdc_ready()

    async def _wait_for_cdc_ready(self) -> None:
        await asyncio.to_thread(
            self.dut.ffx.run,
            ["target", "wait", "--timeout", str(int(_ONLINE_WAIT_TIMEOUT_SEC))],
            timeout=_ONLINE_WAIT_TIMEOUT_SEC + 5.0,
            log_status_on_failure=False,
            disable_controlmaster=True,
        )
        self.dut.health_check()

        try:
            endpoint = await cdc_ssh.discover_cdc_endpoint(
                self.dut,
                timeout_sec=_NETWORK_SETTLE_TIMEOUT_SEC,
            )
        except RuntimeError as err:
            asserts.fail(str(err))
            raise AssertionError("unreachable") from err

        ssh_keys = tuple(cdc_ssh.resolve_ssh_key_paths(self.dut))
        ssh_auth_sock = cdc_ssh.resolve_ssh_auth_sock(self.dut)
        self._ssh_target = _SshTargetConfig(
            endpoint=endpoint,
            ssh_key_paths=ssh_keys,
            ssh_auth_sock=ssh_auth_sock,
        )
        _LOGGER.info(
            "Pinned CDC SSH target: %s | FFX/RCS target=%s | "
            "host_iface=%s (endpoint.dut_iface=%s)",
            endpoint.target_addr,
            self.dut.ffx.get_target_address(),
            endpoint.host_iface_name,
            endpoint.dut_iface_name,
        )

    async def _run_ffx_and_netstack_probe(
        self,
        baseline_cdc: _CdcInterfaceSnapshot,
        probe_timeout_sec: float,
        phase: str,
    ) -> _CdcInterfaceSnapshot:
        loop = asyncio.get_running_loop()
        probe_end = loop.time() + probe_timeout_sec
        await asyncio.to_thread(
            self.dut.ffx.run,
            ["target", "echo"],
            timeout=probe_timeout_sec,
            log_status_on_failure=False,
            disable_controlmaster=True,
        )
        remaining = probe_end - loop.time()
        if remaining <= 0:
            raise TimeoutError(
                f"[{phase}] FFX/RCS echo consumed the entire "
                f"{probe_timeout_sec:.1f}s probe budget before Netstack poll."
            )
        interfaces = await _list_netstack_interfaces(self.dut, remaining)
        return _assert_cdc_interface_unchanged(baseline_cdc, interfaces, phase)

    async def test_cdc_10gb_streaming(self) -> None:
        """Streams 10 GiB over pinned CDC SSH while probing FFX/RCS/Inspect."""
        params = _parse_stream_params(self.user_params)
        assert self._ssh_target is not None
        target = self._ssh_target

        pre_boot_id = await asyncio.wait_for(
            self.dut.boot_id(), timeout=params.probe_timeout_sec
        )
        pre_interfaces = await _list_netstack_interfaces(
            self.dut, params.probe_timeout_sec
        )
        pre_cdc = _find_cdc_interface_by_ip(
            pre_interfaces, _strip_ipv6_scope(target.endpoint.dut_ipv6)
        )
        await self._run_ffx_and_netstack_probe(
            pre_cdc, params.probe_timeout_sec, "pre-stream"
        )
        pre_inspect = await asyncio.to_thread(
            _capture_usb_inspect_snapshot,
            self.dut,
            timeout_sec=params.probe_timeout_sec,
        )

        sink_mode = await asyncio.to_thread(
            _probe_sink_mode, target, params.probe_timeout_sec
        )
        _LOGGER.info(
            "Starting %d-byte (%.2f GiB) host-to-DUT stream via %s "
            "(sink=%s, chunk=%d bytes, probe_interval=%.1fs, "
            "ffx_target=%s).",
            params.total_bytes,
            params.total_bytes / (1024**3),
            target.endpoint.target_addr,
            sink_mode,
            params.chunk_size_bytes,
            params.probe_interval_sec,
            self.dut.ffx.get_target_address(),
        )

        progress_lock = threading.Lock()
        bytes_sent_state = [0]
        active_proc_ref: list[subprocess.Popen[bytes] | None] = [None]
        cancel_event = threading.Event()

        def _update_progress(sent: int) -> None:
            with progress_lock:
                bytes_sent_state[0] = sent

        def _register_proc(proc: subprocess.Popen[bytes] | None) -> None:
            with progress_lock:
                active_proc_ref[0] = proc
                already_cancelled = proc is not None and cancel_event.is_set()
            if already_cancelled and proc is not None:
                try:
                    proc.kill()
                except (ProcessLookupError, OSError):
                    pass

        def _cancel_active_proc() -> None:
            cancel_event.set()
            with progress_lock:
                proc = active_proc_ref[0]
            if proc is not None:
                try:
                    proc.kill()
                except (ProcessLookupError, OSError):
                    pass

        stream_task = asyncio.create_task(
            asyncio.to_thread(
                _stream_payload_over_ssh,
                target,
                params.total_bytes,
                params.chunk_size_bytes,
                sink_mode,
                _update_progress,
                cancel_event,
                _register_proc,
            )
        )

        loop = asyncio.get_running_loop()
        stream_start = loop.time()
        stream_deadline = stream_start + params.stream_timeout_sec
        next_probe_at = stream_start + min(
            params.probe_interval_sec, _INITIAL_MIDSTREAM_PROBE_DELAY_SEC
        )
        probe_count = 0

        try:
            while not stream_task.done():
                now = loop.time()
                elapsed = now - stream_start
                if elapsed >= params.stream_timeout_sec:
                    _cancel_active_proc()
                    with progress_lock:
                        sent_at_timeout = bytes_sent_state[0]
                    asserts.fail(
                        f"Timed out after {params.stream_timeout_sec:.1f}s "
                        f"streaming {params.total_bytes} bytes over CDC SSH "
                        f"(sent={sent_at_timeout}, probes={probe_count})."
                    )

                wait_slice = min(
                    max(next_probe_at - now, 0.0),
                    max(params.stream_timeout_sec - elapsed, 0.0),
                    1.0,
                )
                await asyncio.wait({stream_task}, timeout=wait_slice)
                if stream_task.done():
                    break

                now = loop.time()
                if now >= next_probe_at:
                    if stream_deadline - now < params.probe_timeout_sec:
                        # Avoid letting a probe overrun the stream deadline.
                        next_probe_at = stream_deadline
                        continue
                    probe_count += 1
                    with progress_lock:
                        sent = bytes_sent_state[0]
                    elapsed_so_far = max(now - stream_start, 1e-6)
                    avg_mb_s = (sent / 1_000_000.0) / elapsed_so_far
                    _LOGGER.info(
                        "Mid-stream probe #%d: sent=%.2f / %.2f MB (%.1f%%), "
                        "elapsed=%.1fs, avg=%.2f MB/s",
                        probe_count,
                        sent / 1_000_000.0,
                        params.total_bytes / 1_000_000.0,
                        (sent * 100.0) / params.total_bytes,
                        elapsed_so_far,
                        avg_mb_s,
                    )
                    await self._run_ffx_and_netstack_probe(
                        pre_cdc,
                        params.probe_timeout_sec,
                        f"mid-stream#{probe_count}",
                    )
                    next_probe_at = loop.time() + params.probe_interval_sec

            stream_result = await stream_task
        except Exception as primary_err:
            _cancel_active_proc()
            await asyncio.to_thread(
                _log_failure_inspect_snapshot,
                self.dut,
                pre_inspect,
                params.probe_timeout_sec,
            )
            await _drain_stream_task(stream_task, primary_err)
            raise
        except BaseException as primary_err:
            _cancel_active_proc()
            await _drain_stream_task(stream_task, primary_err)
            raise

        post_boot_id = await asyncio.wait_for(
            self.dut.boot_id(), timeout=params.probe_timeout_sec
        )
        asserts.assert_equal(
            post_boot_id,
            pre_boot_id,
            f"Unexpected DUT reboot during CDC stream: {pre_boot_id} != "
            f"{post_boot_id}",
        )
        await self._run_ffx_and_netstack_probe(
            pre_cdc, params.probe_timeout_sec, "post-stream"
        )
        post_inspect = await asyncio.to_thread(
            _capture_usb_inspect_snapshot,
            self.dut,
            timeout_sec=params.probe_timeout_sec,
        )
        _assert_zero_resets(
            pre_inspect,
            post_inspect,
            total_bytes=params.total_bytes,
            max_dwc3_unhandled_irq_delta=params.max_dwc3_unhandled_irq_delta,
        )

        mb_per_sec = (stream_result.bytes_sent / 1_000_000.0) / (
            stream_result.elapsed_sec
        )
        mib_per_sec = (stream_result.bytes_sent / (1024.0 * 1024.0)) / (
            stream_result.elapsed_sec
        )
        _LOGGER.info(
            "Completed CDC 10GB streaming test: bytes=%d, elapsed=%.2fs, "
            "throughput=%.2f MB/s (%.2f MiB/s), sink=%s, midstream_probes=%d.",
            stream_result.bytes_sent,
            stream_result.elapsed_sec,
            mb_per_sec,
            mib_per_sec,
            stream_result.sink_mode,
            probe_count,
        )


if __name__ == "__main__":
    test_runner.main()
