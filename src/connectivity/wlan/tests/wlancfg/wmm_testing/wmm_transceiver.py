# Copyright 2025 The Fuchsia Authors
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import dataclasses
import datetime
import ipaddress
import itertools
import json
import logging
import os
import re
import selectors
import subprocess
import threading
import time
import types
from collections.abc import Mapping
from typing import Any

from honeydew.affordances.connectivity.netstack import errors as netstack_errors
from honeydew.affordances.connectivity.netstack import types as netstack_types
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.ffx import types as ffx_types
from iperf import iperf_server
from libs import ip_utils
from mobly import logger, signals

# TODO(https://fxbug.dev/42139724): Add tests to check all DSCP classes are
# mapped to the correct AC. Requires implementation of a sniffer.
_AC_TO_TOS = types.MappingProxyType(
    {
        "AC_VO": "0xC0",
        "AC_VI": "0x80",
        "AC_BE": "0x0",
        "AC_BK": "0x20",
    }
)
_DEFAULT_IPERF_PORT = 5201
_DEFAULT_STREAM_TIME = 10
_DEFAULT_IP_ADDR_TIMEOUT = 15.0
_DEFAULT_PING_TIMEOUT = 60.0
_SERVER_LISTEN_TIMEOUT = 15.0
_CLIENT_TIMEOUT_SLACK = 30.0
_BITS_PER_MEGABIT = 1_000_000

_log_file_lock = threading.Lock()
_log_file_counter = itertools.count()


class WmmTransceiverError(signals.ControllerError):
    pass


@dataclasses.dataclass(frozen=True)
class _ServerHandle:
    port: int
    proc: subprocess.Popen[bytes] | None = None
    remote_pid: str | None = None


def _write_client_log(tag: str, content: bytes) -> str:
    out_dir = os.path.join(getattr(logging, "log_path"), "iperf_client_files")
    with _log_file_lock:
        os.makedirs(out_dir, exist_ok=True)
        index = next(_log_file_counter)
    out_path = os.path.join(out_dir, f"IPerfClient,{tag},{index}.log")
    with open(out_path, "wb") as out_file:
        out_file.write(content)
    return out_path


def _wait_until_listening(
    proc: subprocess.Popen[bytes], timeout_sec: float
) -> bool:
    assert proc.stdout is not None
    fd = proc.stdout.fileno()
    buf = bytearray()
    deadline = time.monotonic() + timeout_sec
    with selectors.DefaultSelector() as sel:
        sel.register(fd, selectors.EVENT_READ)
        while (remaining := deadline - time.monotonic()) > 0:
            if not sel.select(timeout=remaining):
                break
            chunk = os.read(fd, 4096)
            if not chunk:
                break
            buf.extend(chunk)
            if b"Server listening on" in buf:
                return True
    logging.warning(
        "iperf3 server startup did not report listening; output: %s",
        buf.decode("utf-8", errors="replace"),
    )
    return False


def _terminate_process(proc: subprocess.Popen[bytes]) -> None:
    try:
        proc.wait(timeout=2)
    except subprocess.TimeoutExpired:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    if proc.stdout is not None:
        proc.stdout.close()


def _parse_iperf_json(output: bytes, tag: str, log_path: str) -> dict[str, Any]:
    text = output.decode("utf-8", errors="replace")
    sanitized = re.sub(r":\s*nan\b", ": 0", text)
    json_start = sanitized.find("{")
    decoder = json.JSONDecoder()
    try:
        if json_start >= 0:
            parsed, _ = decoder.raw_decode(sanitized, json_start)
        else:
            parsed = json.loads(sanitized)
    except json.JSONDecodeError as err:
        raise WmmTransceiverError(
            f"Failed to parse iperf3 JSON for {tag} ({log_path}): {err}"
        ) from err
    if not isinstance(parsed, dict):
        raise WmmTransceiverError(
            f"Expected JSON object from iperf3 for {tag} ({log_path}), "
            f"got {type(parsed).__name__}"
        )
    return parsed


def get_received_rate_mbps(
    iperf_result: Mapping[str, Any],
) -> float | None:
    """Returns received throughput in Mb/s (10^6 bit/s) for a stream.

    iperf3 UDP client JSON sets end.sum.bits_per_second from bytes sent rather
    than bytes received (esnet/iperf#754); scale it by the delivered packet
    fraction reported by the server in end.sum.
    """
    if (error := iperf_result.get("error")) is not None:
        logging.warning("iperf3 stream reported error: %s", error)
        return None
    end = iperf_result.get("end", {})
    if (bps := end.get("sum_received", {}).get("bits_per_second")) is not None:
        return float(bps) / _BITS_PER_MEGABIT
    udp_sum = end.get("sum")
    if not udp_sum or (bps := udp_sum.get("bits_per_second")) is None:
        return None
    avg_rate_mbps = float(bps) / _BITS_PER_MEGABIT
    packets = int(udp_sum.get("packets", 0))
    lost_packets = int(udp_sum.get("lost_packets", 0))
    if packets <= 0:
        return 0.0
    return avg_rate_mbps * max(0, packets - lost_packets) / packets


class PreparedStream:
    """A reserved one-shot iperf3 server and validated client configuration."""

    def __init__(
        self,
        transmitter: WmmTransceiver,
        receiver: WmmTransceiver,
        server: _ServerHandle,
        server_ip: str,
        tag: str,
        access_category: str | None,
        bandwidth: float | None,
        stream_time: int,
    ) -> None:
        self._transmitter = transmitter
        self._receiver = receiver
        self._server = server
        self._server_ip = server_ip
        self._tag = tag
        self._access_category = access_category
        self._bandwidth = bandwidth
        self._stream_time = stream_time
        self._closed = False

    async def run(self, start_time: float | None = None) -> dict[str, Any]:
        if start_time is not None:
            delay = start_time - time.time()
            if delay > 0:
                await asyncio.sleep(delay)
        bw_label = (
            f"{self._bandwidth:.2f} Mb/s"
            if self._bandwidth is not None
            else "Unlimited"
        )
        self._transmitter.log.info(
            "Starting %ss stream %s to %s:%d (AC: %s, Bandwidth: %s)",
            self._stream_time,
            self._tag,
            self._server_ip,
            self._server.port,
            self._access_category,
            bw_label,
        )
        return await asyncio.to_thread(
            self._transmitter._run_client,
            self._server_ip,
            self._server.port,
            self._access_category,
            self._bandwidth,
            self._stream_time,
            self._tag,
        )

    async def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        await asyncio.to_thread(self._receiver._stop_server, self._server)


class WmmTransceiver:
    """Runs WMM-tagged iperf3 streams on a Fuchsia station or SSH iperf host."""

    def __init__(
        self,
        identifier: str,
        *,
        wlan_device: fuchsia_device.FuchsiaDevice | None = None,
        ssh_server: iperf_server.IPerfServerOverSsh | None = None,
    ) -> None:
        if (wlan_device is None) == (ssh_server is None):
            raise ValueError(
                "Provide exactly one of wlan_device or ssh_server."
            )
        self.identifier = identifier
        self.wlan_device = wlan_device
        self._ssh_server = ssh_server
        self.log = logger.PrefixLoggerAdapter(
            logging.getLogger(),
            {
                logger.PrefixLoggerAdapter.EXTRA_KEY_LOG_PREFIX: (
                    f"[WmmTransceiver | {identifier}]"
                ),
            },
        )
        self._lock = threading.Lock()
        self._next_server_port = _DEFAULT_IPERF_PORT
        self._active_procs: set[subprocess.Popen[bytes]] = set()
        self._active_remote_pids: set[str] = set()

    async def prepare_stream(
        self,
        *,
        receiver: WmmTransceiver,
        subnet: str,
        tag: str,
        access_category: str | None = None,
        bandwidth: float | None = None,
        stream_time: int = _DEFAULT_STREAM_TIME,
    ) -> PreparedStream:
        """Starts a one-shot server on receiver and verifies ping reachability."""
        server = await asyncio.to_thread(receiver._start_server)
        try:
            server_ip = await receiver._wait_for_ipv4_address(subnet)
            await self._wait_until_reachable(server_ip)
        except BaseException:
            await asyncio.to_thread(receiver._stop_server, server)
            raise
        self.log.info(
            "Prepared stream %s to %s (%s:%d).",
            tag,
            receiver.identifier,
            server_ip,
            server.port,
        )
        return PreparedStream(
            transmitter=self,
            receiver=receiver,
            server=server,
            server_ip=server_ip,
            tag=tag,
            access_category=access_category,
            bandwidth=bandwidth,
            stream_time=stream_time,
        )

    async def cleanup(self, *, force_sweep: bool = False) -> None:
        """Stops all active servers and sweeps lingering iperf3 processes."""
        await asyncio.to_thread(self._stop_all_servers, force_sweep)

    def _allocate_port(self) -> int:
        with self._lock:
            port = self._next_server_port
            self._next_server_port += 1
            return port

    def _start_server(self) -> _ServerHandle:
        if self.wlan_device is not None:
            for _ in range(2):
                port = self._allocate_port()
                cmd = self.wlan_device.ffx.generate_ffx_cmd(
                    cmd=[
                        "target",
                        "shell",
                        f"iperf3 -s -p {port} -1 --forceflush",
                    ],
                    machine=ffx_types.MachineFormat.RAW,
                )
                proc = subprocess.Popen(
                    cmd,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    bufsize=0,
                )
                if _wait_until_listening(proc, _SERVER_LISTEN_TIMEOUT):
                    with self._lock:
                        self._active_procs.add(proc)
                    return _ServerHandle(port=port, proc=proc)
                _terminate_process(proc)
            raise WmmTransceiverError(
                f"Failed to start iperf3 server on {self.identifier}"
            )

        assert self._ssh_server is not None
        port = self._allocate_port()
        job_output = self._ssh_server._ssh_session.run_async(
            f"exec iperf3 -s -1 -p {port}"
        )
        pid_str = job_output.stdout.decode("utf-8", errors="replace").strip()
        pid = pid_str if pid_str.isdigit() else None
        if pid is not None:
            with self._lock:
                self._active_remote_pids.add(pid)
        return _ServerHandle(port=port, remote_pid=pid)

    def _stop_server(self, server: _ServerHandle) -> None:
        if server.proc is not None:
            with self._lock:
                self._active_procs.discard(server.proc)
            _terminate_process(server.proc)
            return
        if server.remote_pid is not None:
            assert self._ssh_server is not None
            with self._lock:
                self._active_remote_pids.discard(server.remote_pid)
            self._ssh_server._ssh_session.run(
                ["kill", "-9", server.remote_pid], ignore_status=True
            )

    def _stop_all_servers(self, force_sweep: bool) -> None:
        with self._lock:
            procs = tuple(self._active_procs)
            self._active_procs.clear()
            self._active_remote_pids.clear()
            needs_sweep = (
                force_sweep or self._next_server_port > _DEFAULT_IPERF_PORT
            )
            self._next_server_port = _DEFAULT_IPERF_PORT
        for proc in procs:
            _terminate_process(proc)
        if not needs_sweep:
            return
        if self.wlan_device is not None:
            self.wlan_device.ffx.run_shell_cmd("killall iperf3 || true")
        else:
            assert self._ssh_server is not None
            self._ssh_server._ssh_session.run(
                ["killall", "iperf3"], ignore_status=True
            )

    def _run_client(
        self,
        server_ip: str,
        server_port: int,
        access_category: str | None,
        bandwidth: float | None,
        stream_time: int,
        tag: str,
    ) -> dict[str, Any]:
        args = [
            "iperf3",
            "-c",
            server_ip,
            "-p",
            str(server_port),
            "-i",
            "1",
            "-t",
            str(stream_time),
        ]
        if access_category is not None:
            args.extend(("-S", _AC_TO_TOS[access_category]))
        if bandwidth is not None:
            args.extend(("-u", "-b", str(int(bandwidth * _BITS_PER_MEGABIT))))
        args.append("-J")
        iperf_cmd = " ".join(args)
        timeout_sec = stream_time + _CLIENT_TIMEOUT_SLACK

        if self.wlan_device is not None:
            ffx_cmd = self.wlan_device.ffx.generate_ffx_cmd(
                cmd=["target", "shell", iperf_cmd],
                machine=ffx_types.MachineFormat.RAW,
            )
            completed = subprocess.run(
                ffx_cmd,
                capture_output=True,
                check=False,
                timeout=timeout_sec,
            )
        else:
            assert self._ssh_server is not None
            completed = self._ssh_server._ssh_session.run(
                iperf_cmd,
                timeout_sec=timeout_sec,
                log_output=False,
                ignore_status=True,
            )

        stderr_text = completed.stderr.decode("utf-8", errors="replace").strip()
        if completed.returncode != 0:
            self.log.warning(
                "iperf3 client %s exited with status %d: %s",
                tag,
                completed.returncode,
                stderr_text,
            )
        log_path = _write_client_log(tag, completed.stdout)
        if not completed.stdout.strip():
            raise WmmTransceiverError(
                f"iperf3 client {tag} produced no output "
                f"(rc={completed.returncode}): {stderr_text}"
            )
        return _parse_iperf_json(completed.stdout, tag, log_path)

    async def _wait_for_ipv4_address(self, subnet: str) -> str:
        network = ipaddress.IPv4Network(subnet)
        deadline = time.monotonic() + _DEFAULT_IP_ADDR_TIMEOUT
        while time.monotonic() < deadline:
            if self.wlan_device is not None:
                interfaces = await self.wlan_device.netstack.list_interfaces()
                for iface in interfaces:
                    if iface.port_class is netstack_types.PortClass.WLAN_CLIENT:
                        for ipv4_addr in iface.ipv4_addresses:
                            if ipv4_addr.is_private and ipv4_addr in network:
                                return str(ipv4_addr)
            else:
                assert self._ssh_server is not None
                addresses = await asyncio.to_thread(
                    self._ssh_server.get_interface_ip_addresses,
                    self._ssh_server.test_interface,
                )
                for addr in addresses[ip_utils.AddrType.ipv4_private]:
                    if ipaddress.IPv4Address(addr) in network:
                        return addr
            await asyncio.sleep(1)
        raise WmmTransceiverError(
            f"{self.identifier} has no IPv4 address in subnet {subnet}"
        )

    async def _wait_until_reachable(self, server_ip: str) -> None:
        deadline = time.monotonic() + _DEFAULT_PING_TIMEOUT
        while time.monotonic() < deadline:
            if await self._can_ping(server_ip):
                return
            self.log.debug(
                "Could not ping %s; retrying in 1 second.", server_ip
            )
            await asyncio.sleep(1)
        raise WmmTransceiverError(
            f"IPerfServer address {server_ip} unreachable."
        )

    async def _can_ping(self, dest_ip: str) -> bool:
        if self.wlan_device is not None:
            try:
                ping_output = await self.wlan_device.netstack.ping(
                    dest_ip,
                    count=1,
                    interval=datetime.timedelta(seconds=1),
                    timeout=datetime.timedelta(seconds=1),
                    size=25,
                )
                return ping_output.any_pings_received
            except netstack_errors.HoneydewNetstackError:
                return False

        assert self._ssh_server is not None
        ping_proc = await asyncio.to_thread(
            self._ssh_server._ssh_session.run,
            f"ping -c 1 -W 1 {dest_ip}",
            timeout_sec=5.0,
            log_output=False,
            ignore_status=True,
        )
        return ping_proc.returncode == 0
