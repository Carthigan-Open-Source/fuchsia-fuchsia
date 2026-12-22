# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Direct SSH helpers targeting a Fuchsia DUT's USB CDC Ethernet interface.

When a composite USB target (such as `cdc,adb,vsock`) exposes FFX over VSOCK
(`custom_types.UsbAddress`), `ffx target ssh` routes over VSOCK instead of the
CDC Ethernet interface. These helpers discover the DUT's CDC Ethernet IPv6
link-local address and corresponding host network interface so tests can run
SSH directly over the USB CDC data plane.
"""

import asyncio
import dataclasses
import datetime
import inspect
import ipaddress
import json
import logging
import os
import pathlib
import re
import shutil
import socket
import subprocess
import tempfile
import typing
from collections.abc import Collection, Sequence
from typing import IO, Any

from honeydew import errors as honeydew_errors
from honeydew.affordances.connectivity.netstack import types as netstack_types
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.ffx import types as ffx_types
from honeydew.utils import deadline as honeydew_deadline

from . import sysfs_usb

_LOGGER = logging.getLogger(__name__)

_DEFAULT_SYSFS_USB_ROOT = pathlib.Path(sysfs_usb.SYSFS_USB_DEVICES_PATH)
_SSH_PORT = 22
_TCP_PROBE_TIMEOUT_SEC = 1.0
_LIST_INTERFACES_TIMEOUT_SEC = 5.0
_SERIAL_QUERY_TIMEOUT_SEC = 5.0
_FFX_TARGET_SHOW_TIMEOUT_SEC = 10.0
_FFX_TARGET_LIST_TIMEOUT_SEC = 15.0
_HOST_IFACE_NAME_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9_.:-]*$")
_HOST_NDP_TIMEOUT_SEC = 2.0
_PROC_IF_INET6_PATH = pathlib.Path("/proc/net/if_inet6")
_PING_FROM_IPV6_RE = re.compile(r"from\s+(fe80:[0-9a-fA-F:]+)", re.IGNORECASE)
_INACTIVE_NEIGH_STATES = frozenset({"FAILED", "INCOMPLETE"})


def _strip_ip_suffixes(addr: Any) -> str:
    """Return bare IP string without brackets, `/prefix`, or `%zone`."""
    text = str(addr).strip()
    if text.startswith("[") and "]" in text:
        text = text[1 : text.index("]")]
    return text.split("/", 1)[0].split("%", 1)[0].strip()


def _normalize_ipv6(addr: str) -> str:
    """Return canonical IPv6 string when valid, else lowercase input."""
    bare = _strip_ip_suffixes(addr)
    try:
        parsed = ipaddress.ip_address(bare)
        if parsed.version == 6:
            return str(parsed)
    except ValueError:
        pass
    return bare.lower()


def _is_link_local_ipv6(addr: str) -> bool:
    """Return True if `addr` is an IPv6 link-local address (`fe80::/10`)."""
    bare = _strip_ip_suffixes(addr)
    try:
        parsed = ipaddress.ip_address(bare)
        return parsed.version == 6 and parsed.is_link_local
    except ValueError:
        return False


def _is_unknown_nodename(name: Any) -> bool:
    return isinstance(name, str) and (
        name == "<unknown>"
        or (name.startswith("<unknown-") and name.endswith(">"))
    )


def _find_host_cdc_interface(
    serial: str,
    *,
    sysfs_usb_root: pathlib.Path = _DEFAULT_SYSFS_USB_ROOT,
) -> tuple[str | None, bool]:
    """Delegate host CDC netdev lookup to `sysfs_usb`."""
    return sysfs_usb.find_host_cdc_interface(
        serial, sysfs_usb_root=sysfs_usb_root
    )


def _extract_cdc_ethernet_ipv6s(
    interfaces: Collection[Any],
) -> Sequence[tuple[str, str]]:
    """Extract `(bare_ipv6, iface_name)` pairs for `PortClass.ETHERNET`.

    Never includes `WLAN_CLIENT` or loopback interfaces. Link-local (`fe80::`)
    addresses are ordered ahead of other IPv6 addresses.

    Args:
        interfaces: Collection of Honeydew `InterfaceProperties` objects.

    Returns:
        Immutable sequence of `(bare_ipv6, iface_name)` tuples with link-local
        addresses first.
    """
    link_local: list[tuple[str, str]] = []
    other: list[tuple[str, str]] = []
    for iface in interfaces:
        if (
            getattr(iface, "port_class", None)
            != netstack_types.PortClass.ETHERNET
        ):
            continue
        iface_name = str(getattr(iface, "name", ""))
        if iface_name == "lo":
            continue
        for raw_ip in getattr(iface, "ipv6_addresses", ()):
            bare = _strip_ip_suffixes(raw_ip)
            if not bare:
                continue
            pair = (bare, iface_name)
            if _is_link_local_ipv6(bare):
                link_local.append(pair)
            else:
                other.append(pair)
    return tuple(link_local + other)


def _parse_addr_with_zone(addr_entry: Any) -> tuple[str, str] | None:
    """Extract `(bare_ip, zone)` from a tagged `ffx target list` Ip dict."""
    if not isinstance(addr_entry, dict) or addr_entry.get("type") != "Ip":
        return None
    raw_ip = addr_entry.get("ip")
    if not isinstance(raw_ip, str) or "%" not in raw_ip:
        return None
    ip_part, zone_part = raw_ip.split("%", 1)
    bare = _strip_ip_suffixes(ip_part)
    zone = zone_part.strip()
    return (bare, zone) if bare and zone else None


def _find_host_iface_via_ffx(
    dut: Any,
    candidate_ipv6s: Collection[str],
    *,
    deadline: honeydew_deadline.Deadline,
) -> tuple[str, str] | None:
    """Fallback host interface lookup via `ffx target list --no-usb`.

    Matches `dut.device_name` (ignoring unset or `<unknown*>` nodenames) and
    finds a tagged `Ip` address entry whose bare IP matches `candidate_ipv6s`
    and carries a `%<host_iface>` zone ID.

    Args:
        dut: Honeydew device object.
        candidate_ipv6s: Candidate DUT IPv6 strings to match.
        deadline: Enclosing deadline bounding the `ffx` invocation.

    Returns:
        `(matched_candidate_ipv6, host_iface)` or `None`.
    """
    if not candidate_ipv6s:
        return None

    ffx_deadline = deadline.subdeadline_with_timeout(
        datetime.timedelta(seconds=_FFX_TARGET_LIST_TIMEOUT_SEC)
    )
    ffx_timeout = ffx_deadline.remaining_seconds()
    if ffx_timeout is None or ffx_timeout <= 0:
        return None

    try:
        raw_output = dut.ffx.run(
            ["target", "list", "--no-usb", "--no-probe"],
            include_target=False,
            machine=ffx_types.MachineFormat.JSON,
            timeout=ffx_timeout,
            log_status_on_failure=False,
        )
        targets = json.loads(raw_output)
    except (
        honeydew_errors.HoneydewError,
        json.JSONDecodeError,
        OSError,
    ) as err:
        _LOGGER.debug("ffx target list fallback failed: %s", err)
        return None

    if not isinstance(targets, list):
        return None

    canonical_candidates = {
        _normalize_ipv6(ip): ip for ip in candidate_ipv6s if ip
    }
    dut_name = getattr(dut, "device_name", None)
    check_name = (
        isinstance(dut_name, str)
        and bool(dut_name)
        and not _is_unknown_nodename(dut_name)
    )

    for target in targets:
        if not isinstance(target, dict):
            continue
        nodename = target.get("nodename")
        if (
            check_name
            and isinstance(nodename, str)
            and nodename
            and not _is_unknown_nodename(nodename)
            and nodename != dut_name
        ):
            continue
        addresses = target.get("addresses")
        if not isinstance(addresses, list):
            continue
        for addr_entry in addresses:
            parsed = _parse_addr_with_zone(addr_entry)
            if parsed is None:
                continue
            bare_ip, zone = parsed
            matched = canonical_candidates.get(_normalize_ipv6(bare_ip))
            if matched is not None:
                return (matched, zone)
    return None


def _probe_cdc_ipv6_reachable(
    ipv6: str,
    host_iface: str,
    port: int = _SSH_PORT,
    timeout_sec: float = _TCP_PROBE_TIMEOUT_SEC,
) -> bool:
    """Return True if TCP connect to `(ipv6%host_iface, port)` succeeds."""
    try:
        if host_iface.isdigit():
            scope_id = int(host_iface)
        elif hasattr(socket, "if_nametoindex"):
            scope_id = socket.if_nametoindex(host_iface)
        else:
            return False
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as sock:
            sock.settimeout(timeout_sec)
            sock.connect((ipv6, port, 0, scope_id))
        return True
    except (OSError, ValueError):
        return False


async def _list_netstack_interfaces(
    dut: Any,
    deadline: honeydew_deadline.Deadline,
) -> Sequence[Any]:
    """List Netstack interfaces, reconnecting stale proxies on HoneydewError."""
    list_deadline = deadline.subdeadline_with_timeout(
        datetime.timedelta(seconds=_LIST_INTERFACES_TIMEOUT_SEC)
    )
    list_timeout = list_deadline.remaining_seconds()
    if list_timeout is None or list_timeout <= 0:
        raise TimeoutError("Timed out before netstack.list_interfaces()")
    try:
        return typing.cast(
            Sequence[Any],
            await asyncio.wait_for(
                dut.netstack.list_interfaces(),
                timeout=list_timeout,
            ),
        )
    except honeydew_errors.HoneydewError as err:
        connect_proxy = getattr(dut.netstack, "_connect_proxy", None)
        if not callable(connect_proxy):
            raise
        _LOGGER.debug(
            "Reconnecting netstack proxy after HoneydewError on %s",
            getattr(dut, "device_name", "<unknown>"),
        )
        # Reconnect on the event loop thread to keep FuchsiaController's
        # handle-notifier affinity intact.
        connect_proxy()
        retry_timeout = list_deadline.remaining_seconds()
        if retry_timeout is None or retry_timeout <= 0:
            raise TimeoutError(
                "Timed out retrying netstack.list_interfaces() after reconnect"
            ) from err
        return typing.cast(
            Sequence[Any],
            await asyncio.wait_for(
                dut.netstack.list_interfaces(),
                timeout=retry_timeout,
            ),
        )


async def _get_dut_serial(
    dut: Any,
    *,
    deadline: honeydew_deadline.Deadline,
) -> str | None:
    """Resolve DUT hardware serial number on the active event loop."""
    serial_fn = getattr(dut, "serial_number", None)
    if callable(serial_fn):
        fidl_deadline = deadline.subdeadline_with_timeout(
            datetime.timedelta(seconds=_SERIAL_QUERY_TIMEOUT_SEC)
        )
        fidl_timeout = fidl_deadline.remaining_seconds()
        if fidl_timeout is not None and fidl_timeout > 0:
            try:
                maybe_serial = serial_fn()
                if inspect.isawaitable(maybe_serial):
                    serial_number = await asyncio.wait_for(
                        maybe_serial,
                        timeout=fidl_timeout,
                    )
                else:
                    serial_number = maybe_serial
                if isinstance(serial_number, str) and serial_number.strip():
                    return serial_number.strip()
            except (
                honeydew_errors.HoneydewError,
                OSError,
                TimeoutError,
            ) as err:
                _LOGGER.debug("Failed calling dut.serial_number(): %s", err)

    ffx_deadline = deadline.subdeadline_with_timeout(
        datetime.timedelta(seconds=_FFX_TARGET_SHOW_TIMEOUT_SEC)
    )
    ffx_timeout = ffx_deadline.remaining_seconds()
    if ffx_timeout is None or ffx_timeout <= 0:
        return None
    try:
        info = await asyncio.to_thread(
            dut.ffx.get_target_info_from_target_show,
            timeout=ffx_timeout,
        )
    except (honeydew_errors.HoneydewError, OSError) as err:
        _LOGGER.debug("Failed querying ffx target info for serial: %s", err)
        return None
    dev_sn = getattr(getattr(info, "device", None), "serial_number", None)
    return str(dev_sn).strip() if dev_sn else None


async def _select_cdc_endpoint(
    dut: Any,
    link_local_ipv6s: Sequence[tuple[str, str]],
    *,
    has_multiple_eth: bool,
    host_iface: str | None,
    usb_device_in_sysfs: bool,
    deadline: honeydew_deadline.Deadline,
) -> CdcEndpoint | None:
    """Select and probe a CDC Ethernet endpoint from link-local candidates."""
    if host_iface is not None:
        for dut_ipv6, dut_iface_name in link_local_ipv6s:
            probe_deadline = deadline.subdeadline_with_timeout(
                datetime.timedelta(seconds=_TCP_PROBE_TIMEOUT_SEC)
            )
            probe_timeout = probe_deadline.remaining_seconds()
            if probe_timeout is None or probe_timeout <= 0:
                return None
            if await asyncio.to_thread(
                _probe_cdc_ipv6_reachable,
                dut_ipv6,
                host_iface,
                timeout_sec=probe_timeout,
            ):
                return CdcEndpoint(
                    dut_ipv6=dut_ipv6,
                    dut_iface_name=dut_iface_name,
                    host_iface_name=host_iface,
                )
        return None

    # Keep polling while multiple Ethernet interfaces exist (to avoid picking
    # wired LAN via unconstrained ffx) or while the USB device is already in
    # sysfs without a bound netdev yet.
    if has_multiple_eth or usb_device_in_sysfs:
        return None

    ffx_match = await asyncio.to_thread(
        _find_host_iface_via_ffx,
        dut,
        tuple(ip for ip, _ in link_local_ipv6s),
        deadline=deadline,
    )
    if ffx_match is not None:
        matched_ip, matched_host_iface = ffx_match
        dut_iface_name = next(
            (name for ip, name in link_local_ipv6s if ip == matched_ip),
            link_local_ipv6s[0][1],
        )
        return CdcEndpoint(
            dut_ipv6=matched_ip,
            dut_iface_name=dut_iface_name,
            host_iface_name=matched_host_iface,
        )
    return None


def _existing_paths(
    candidates: Collection[str | pathlib.Path],
) -> Sequence[str]:
    """Return deduplicated existing file paths from `candidates`."""
    found: list[str] = []
    seen: set[str] = set()
    for raw in candidates:
        if not isinstance(raw, (str, pathlib.Path)):
            continue
        text = str(raw).strip()
        if not text:
            continue
        expanded = str(pathlib.Path(text).expanduser())
        if expanded not in seen and pathlib.Path(expanded).is_file():
            seen.add(expanded)
            found.append(expanded)
    return tuple(found)


def _validate_cdc_endpoint(dut_ipv6: str, host_iface_name: str) -> None:
    """Validate that `dut_ipv6` and `host_iface_name` are safe for OpenSSH."""
    if not isinstance(dut_ipv6, str) or "%" in dut_ipv6:
        raise ValueError(f"Invalid CDC link-local IPv6: {dut_ipv6!r}")
    try:
        parsed = ipaddress.IPv6Address(dut_ipv6)
    except ValueError as err:
        raise ValueError(f"Invalid CDC link-local IPv6: {dut_ipv6!r}") from err
    if parsed.scope_id is not None or not parsed.is_link_local:
        raise ValueError(
            f"CDC IPv6 must be link-local (fe80::/10): {dut_ipv6!r}"
        )
    if not isinstance(
        host_iface_name, str
    ) or not _HOST_IFACE_NAME_RE.fullmatch(host_iface_name):
        raise ValueError(
            f"Invalid host CDC interface name: {host_iface_name!r}"
        )


def _read_host_iface_ipv6s(
    host_iface: str,
    *,
    proc_if_inet6: pathlib.Path = _PROC_IF_INET6_PATH,
) -> frozenset[str]:
    """Return canonical IPv6 addresses assigned to `host_iface` on the host."""
    addrs: set[str] = set()
    try:
        lines = proc_if_inet6.read_text(
            encoding="utf-8", errors="replace"
        ).splitlines()
    except OSError:
        return frozenset()
    for line in lines:
        parts = line.split()
        if len(parts) < 6 or parts[5] != host_iface:
            continue
        raw_hex = parts[0]
        if len(raw_hex) != 32:
            continue
        try:
            addr = ipaddress.IPv6Address(bytes.fromhex(raw_hex))
        except ValueError:
            continue
        addrs.add(str(addr))
    return frozenset(addrs)


def _which_host_tool(name: str, extra_paths: Sequence[str] = ()) -> str | None:
    """Locate a Linux networking CLI even when `/sbin` is omitted from PATH."""
    found = shutil.which(name)
    if found:
        return found
    for candidate in extra_paths:
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    return None


def _discover_peer_ipv6s_via_host_ndp(
    host_iface: str,
    *,
    deadline: honeydew_deadline.Deadline,
    proc_if_inet6: pathlib.Path = _PROC_IF_INET6_PATH,
) -> Sequence[str]:
    """Discover peer link-local IPv6 addresses on `host_iface` without VSOCK.

    Triggers link-local all-nodes multicast ping on the point-to-point USB CDC
    interface and reads the Linux IPv6 neighbor table, excluding the host's own
    addresses on `host_iface`.
    """
    host_ipv6s = _read_host_iface_ipv6s(host_iface, proc_if_inet6=proc_if_inet6)
    candidates: list[str] = []
    seen: set[str] = set()

    def _add_candidate(raw_ip: str) -> None:
        if not _is_link_local_ipv6(raw_ip):
            return
        canonical = _normalize_ipv6(raw_ip)
        if canonical in host_ipv6s or canonical in seen:
            return
        seen.add(canonical)
        candidates.append(canonical)

    ping_bin = _which_host_tool("ping", ("/bin/ping", "/usr/bin/ping"))
    remaining = deadline.remaining_seconds()
    if ping_bin and remaining is not None and remaining > 0:
        try:
            res = subprocess.run(
                [
                    ping_bin,
                    "-6",
                    "-c",
                    "1",
                    "-W",
                    "1",
                    "-I",
                    host_iface,
                    "ff02::1",
                ],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=min(_HOST_NDP_TIMEOUT_SEC, remaining),
                check=False,
            )
            for match in _PING_FROM_IPV6_RE.finditer(res.stdout):
                _add_candidate(match.group(1))
        except (OSError, subprocess.SubprocessError) as err:
            _LOGGER.debug(
                "Host multicast ping on %s failed: %s", host_iface, err
            )

    ip_bin = _which_host_tool("ip", ("/usr/sbin/ip", "/sbin/ip", "/usr/bin/ip"))
    remaining = deadline.remaining_seconds()
    if ip_bin and remaining is not None and remaining > 0:
        try:
            res = subprocess.run(
                [ip_bin, "-6", "neigh", "show", "dev", host_iface],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=min(_HOST_NDP_TIMEOUT_SEC, remaining),
                check=False,
            )
            if res.returncode == 0:
                for line in res.stdout.splitlines():
                    tokens = line.split()
                    if not tokens:
                        continue
                    if tokens[-1].upper() in _INACTIVE_NEIGH_STATES:
                        continue
                    _add_candidate(tokens[0])
        except (OSError, subprocess.SubprocessError) as err:
            _LOGGER.debug("Host ip -6 neigh on %s failed: %s", host_iface, err)

    return tuple(candidates)


def _safe_ffx_config(dut: Any, ffx_cfg: Any = None) -> Any:
    """Return `ffx_cfg` if provided, else `dut.ffx.config` if accessible."""
    if ffx_cfg is not None:
        return ffx_cfg
    ffx = getattr(dut, "ffx", None)
    if ffx is None:
        return None
    try:
        return getattr(ffx, "config", None)
    except honeydew_errors.HoneydewError:
        return None


def _discover_peer_ipv6s_via_ffx_mdns(
    dut: Any,
    host_iface: str,
    *,
    deadline: honeydew_deadline.Deadline,
    ffx_cfg: Any = None,
) -> Sequence[str]:
    """Discover peer link-local IPv6 on `host_iface` via CDC mDNS (`ffx`).

    Invokes `ffx --strict --direct target list --no-usb --no-probe --allow-addrs ip6`
    directly via subprocess so discovery works even when `dut.ffx` is marked
    unavailable (for example, on a VSOCK-booted target switched to CDC-only).
    """
    resolved_ffx_cfg = _safe_ffx_config(dut, ffx_cfg)
    binary = getattr(resolved_ffx_cfg, "binary_path", None)
    if not isinstance(binary, str) or not binary:
        return ()

    ffx_deadline = deadline.subdeadline_with_timeout(
        datetime.timedelta(seconds=_FFX_TARGET_LIST_TIMEOUT_SEC)
    )
    ffx_timeout = ffx_deadline.remaining_seconds()
    if ffx_timeout is None or ffx_timeout <= 0:
        return ()

    base_cfg: dict[str, Any] = {}
    getter = getattr(resolved_ffx_cfg, "get_config_dict", None)
    if callable(getter):
        raw_cfg = getter()
        if isinstance(raw_cfg, dict):
            base_cfg = json.loads(json.dumps(raw_cfg))
    ffx_config.set_nested_config(base_cfg, "connectivity.enable_usb", False)

    try:
        with tempfile.TemporaryDirectory(prefix="cdc_mdns_") as tmp_dir:
            log_file = os.path.join(tmp_dir, "ffx.log")
            cmd = [
                binary,
                "--strict",
                "--machine",
                "json",
                "-o",
                log_file,
                "--direct",
                "-c",
                json.dumps(base_cfg),
                "target",
                "list",
                "--no-usb",
                "--no-probe",
                "--allow-addrs",
                "ip6",
            ]
            completed = subprocess.run(
                cmd,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=ffx_timeout,
                check=False,
            )
            if completed.returncode != 0:
                return ()
            targets = json.loads(completed.stdout)
    except (OSError, subprocess.SubprocessError, json.JSONDecodeError) as err:
        _LOGGER.debug("Host-side CDC mDNS target list failed: %s", err)
        return ()

    if not isinstance(targets, list):
        return ()

    dut_name = getattr(dut, "device_name", None)
    check_name = (
        isinstance(dut_name, str)
        and bool(dut_name)
        and not _is_unknown_nodename(dut_name)
    )
    found: list[str] = []
    seen: set[str] = set()
    for target in targets:
        if not isinstance(target, dict):
            continue
        nodename = target.get("nodename")
        if (
            check_name
            and isinstance(nodename, str)
            and nodename
            and not _is_unknown_nodename(nodename)
            and nodename != dut_name
        ):
            continue
        addresses = target.get("addresses")
        if not isinstance(addresses, list):
            continue
        for addr_entry in addresses:
            parsed = _parse_addr_with_zone(addr_entry)
            if parsed is None:
                continue
            bare_ip, zone = parsed
            if zone != host_iface or not _is_link_local_ipv6(bare_ip):
                continue
            canonical = _normalize_ipv6(bare_ip)
            if canonical not in seen:
                seen.add(canonical)
                found.append(canonical)
    return tuple(found)


@dataclasses.dataclass(frozen=True)
class CdcEndpoint:
    """Resolved CDC Ethernet IPv6 target endpoint and host-side scope."""

    dut_ipv6: str
    dut_iface_name: str
    host_iface_name: str

    def __post_init__(self) -> None:
        _validate_cdc_endpoint(self.dut_ipv6, self.host_iface_name)

    @property
    def target_addr(self) -> str:
        """Return the scoped IPv6 destination accepted by OpenSSH."""
        return f"{self.dut_ipv6}%{self.host_iface_name}"


async def _discover_host_cdc_endpoint(
    dut: Any,
    host_iface: str,
    *,
    deadline: honeydew_deadline.Deadline,
    ffx_cfg: Any = None,
) -> CdcEndpoint | None:
    """Resolve and TCP-probe the DUT CDC IPv6 purely from host-side state."""
    for discover_fn in (
        lambda: _discover_peer_ipv6s_via_host_ndp(
            host_iface, deadline=deadline
        ),
        lambda: _discover_peer_ipv6s_via_ffx_mdns(
            dut, host_iface, deadline=deadline, ffx_cfg=ffx_cfg
        ),
    ):
        candidates = await asyncio.to_thread(discover_fn)
        for dut_ipv6 in candidates:
            probe_deadline = deadline.subdeadline_with_timeout(
                datetime.timedelta(seconds=_TCP_PROBE_TIMEOUT_SEC)
            )
            probe_timeout = probe_deadline.remaining_seconds()
            if probe_timeout is None or probe_timeout <= 0:
                return None
            if await asyncio.to_thread(
                _probe_cdc_ipv6_reachable,
                dut_ipv6,
                host_iface,
                timeout_sec=probe_timeout,
            ):
                _LOGGER.info(
                    "Discovered CDC endpoint %s%%%s via host-side lookup",
                    dut_ipv6,
                    host_iface,
                )
                return CdcEndpoint(
                    dut_ipv6=dut_ipv6,
                    dut_iface_name=host_iface,
                    host_iface_name=host_iface,
                )
    return None


async def discover_cdc_endpoint(
    dut: Any,
    *,
    serial: str | None = None,
    ffx_cfg: Any = None,
    timeout_sec: float = 60.0,
    poll_interval_sec: float = 1.0,
    sysfs_usb_root: pathlib.Path = _DEFAULT_SYSFS_USB_ROOT,
    deadline: honeydew_deadline.Deadline | None = None,
) -> CdcEndpoint:
    """Discover the DUT's CDC Ethernet IPv6 link-local endpoint and host scope.

    First resolves the host USB CDC interface from sysfs (`serial`) and probes
    the peer's link-local IPv6 directly from the host (Linux NDP / multicast
    ping and CDC mDNS) without touching Netstack or VSOCK. If host-side
    discovery has not yielded a reachable endpoint yet and Fuchsia-Controller
    is available, falls back to polling `dut.netstack.list_interfaces()`.

    Args:
        dut: Honeydew device object.
        serial: Optional DUT USB serial number. Passing it avoids querying
            FFX/FC when those transports are unavailable (e.g. CDC-only configs).
        timeout_sec: Maximum seconds to wait when `deadline` is omitted.
        poll_interval_sec: Sleep interval between polls.
        sysfs_usb_root: Root sysfs USB device directory.
        deadline: Optional enclosing Honeydew `Deadline`.

    Returns:
        Resolved `CdcEndpoint`.

    Raises:
        RuntimeError: If no CDC Ethernet link-local IPv6 address or host
            interface can be resolved before the deadline expires.
    """
    active_deadline = (
        deadline
        if deadline is not None
        else honeydew_deadline.Deadline.from_timeout(
            datetime.timedelta(seconds=timeout_sec)
        )
    )
    reported_timeout = (
        max(0.0, active_deadline.remaining_seconds() or 0.0)
        if deadline is not None
        else timeout_sec
    )
    last_eth_ipv6s: Sequence[tuple[str, str]] = ()
    last_error: str | None = None
    resolved_serial: str | None = (
        serial.strip() if isinstance(serial, str) and serial.strip() else None
    )

    while True:
        remaining = active_deadline.remaining_seconds()
        if remaining is not None and remaining <= 0:
            break
        try:
            host_iface: str | None = None
            usb_device_in_sysfs = False
            if resolved_serial:
                host_iface, usb_device_in_sysfs = _find_host_cdc_interface(
                    resolved_serial, sysfs_usb_root=sysfs_usb_root
                )
                if host_iface is not None:
                    host_endpoint = await _discover_host_cdc_endpoint(
                        dut,
                        host_iface,
                        deadline=active_deadline,
                        ffx_cfg=ffx_cfg,
                    )
                    if host_endpoint is not None:
                        return host_endpoint
                    last_error = (
                        f"host CDC interface {host_iface!r} found for serial "
                        f"{resolved_serial!r}, waiting for reachable peer IPv6"
                    )
                elif usb_device_in_sysfs:
                    last_error = (
                        f"USB device {resolved_serial!r} present in sysfs, "
                        "waiting for CDC netdev to bind"
                    )

            fc = getattr(dut, "fuchsia_controller", None)
            fc_available = getattr(fc, "is_available", True)
            if fc_available:
                interfaces = await _list_netstack_interfaces(
                    dut, active_deadline
                )
                eth_iface_count = sum(
                    1
                    for iface in interfaces
                    if getattr(iface, "port_class", None)
                    == netstack_types.PortClass.ETHERNET
                    and str(getattr(iface, "name", "")) != "lo"
                )
                eth_ipv6s = _extract_cdc_ethernet_ipv6s(interfaces)
                last_eth_ipv6s = eth_ipv6s
                link_local_ipv6s = tuple(
                    (ip, name)
                    for ip, name in eth_ipv6s
                    if _is_link_local_ipv6(ip)
                )
                if link_local_ipv6s:
                    if resolved_serial is None:
                        resolved_serial = await _get_dut_serial(
                            dut, deadline=active_deadline
                        )
                    if resolved_serial and host_iface is None:
                        (
                            host_iface,
                            usb_device_in_sysfs,
                        ) = _find_host_cdc_interface(
                            resolved_serial, sysfs_usb_root=sysfs_usb_root
                        )

                    endpoint = await _select_cdc_endpoint(
                        dut,
                        link_local_ipv6s,
                        has_multiple_eth=eth_iface_count > 1,
                        host_iface=host_iface,
                        usb_device_in_sysfs=usb_device_in_sysfs,
                        deadline=active_deadline,
                    )
                    if endpoint is not None:
                        return endpoint

                    last_error = (
                        f"found DUT CDC IPv6(s) {link_local_ipv6s} (serial="
                        f"{resolved_serial!r}, host_iface={host_iface!r}), "
                        "but endpoint is not yet confirmed reachable"
                    )
                else:
                    last_error = (
                        "no PortClass.ETHERNET IPv6 link-local address found "
                        f"(non-link-local Ethernet IPv6s: {eth_ipv6s})"
                    )
        except (
            honeydew_errors.HoneydewError,
            TimeoutError,
            OSError,
            RuntimeError,
            ValueError,
        ) as err:
            last_error = f"{type(err).__name__}: {err}"

        sleep_deadline = active_deadline.subdeadline_with_timeout(
            datetime.timedelta(seconds=poll_interval_sec)
        )
        sleep_sec = sleep_deadline.remaining_seconds()
        if sleep_sec is None or sleep_sec <= 0:
            break
        await asyncio.sleep(sleep_sec)

    raise RuntimeError(
        f"Timed out after {reported_timeout:.1f}s discovering CDC Ethernet SSH "
        f"endpoint for {getattr(dut, 'device_name', '<unknown>')}: "
        f"{last_error or 'unknown failure'} (last Ethernet IPv6s: "
        f"{last_eth_ipv6s})"
    )


def resolve_ssh_key_paths(
    dut: Any,
    *,
    ffx_cfg: Any = None,
) -> Sequence[str]:
    """Resolve existing Fuchsia SSH private key paths for direct CDC SSH.

    Checks in order, returning all deduplicated existing paths from the first
    tier that yields at least one file:
    1. `ffx_cfg.ssh_private_keys` (or `dut.ffx.config.ssh_private_keys` when
       accessible)
    2. `FUCHSIA_SSH_KEY` environment variable
    3. `~/.ssh/fuchsia_ed25519`

    Args:
        dut: Honeydew device object.
        ffx_cfg: Optional pre-captured `FfxConfigData` for use when `dut.ffx`
            is marked unavailable.

    Returns:
        Immutable sequence of existing SSH private key file paths, or an empty
        tuple if none were found.
    """
    resolved_ffx_cfg = _safe_ffx_config(dut, ffx_cfg)
    cfg_keys = getattr(resolved_ffx_cfg, "ssh_private_keys", None)
    if isinstance(cfg_keys, (list, tuple)):
        found = _existing_paths(cfg_keys)
        if found:
            return found

    env_key = os.environ.get("FUCHSIA_SSH_KEY")
    if env_key:
        found = _existing_paths((env_key,))
        if found:
            return found

    default_key = pathlib.Path.home() / ".ssh" / "fuchsia_ed25519"
    found = _existing_paths((default_key,))
    if found:
        return found

    _LOGGER.warning(
        "No Fuchsia SSH private key found via FFX config, FUCHSIA_SSH_KEY, "
        "or %s; direct CDC SSH will rely on default OpenSSH identities.",
        default_key,
    )
    return ()


def resolve_ssh_auth_sock(
    dut: Any,
    *,
    ffx_cfg: Any = None,
) -> str | None:
    """Return non-empty `ssh_auth_sock` from FFX config, if accessible."""
    sock = getattr(_safe_ffx_config(dut, ffx_cfg), "ssh_auth_sock", None)
    return sock.strip() if isinstance(sock, str) and sock.strip() else None


def format_ssh_error(exc: Exception) -> str:
    """Format an SSH exception, including decoded stderr when available."""
    if isinstance(
        exc, (subprocess.CalledProcessError, subprocess.TimeoutExpired)
    ):
        parts: list[str] = []
        if isinstance(exc, subprocess.CalledProcessError):
            parts.append(f"exit code {exc.returncode}")
        else:
            parts.append(f"timeout {exc.timeout}s")
        for stream_name, raw in (
            ("stderr", exc.stderr),
            ("stdout", exc.stdout),
        ):
            if not raw:
                continue
            text = (
                raw.decode("utf-8", errors="replace")
                if isinstance(raw, bytes)
                else str(raw)
            ).strip()
            if text:
                parts.append(f"{stream_name}: {text}")
        return f"{exc} ({'; '.join(parts)})"
    return str(exc)


def build_cdc_ssh_cmd(
    endpoint: CdcEndpoint,
    remote_cmd: str | None = None,
    *,
    ssh_key_paths: Sequence[str] | None = None,
    ssh_auth_sock: str | None = None,
    connect_timeout_sec: int = 10,
    extra_options: Sequence[str] = (),
) -> Sequence[str]:
    """Build an OpenSSH argv targeting `endpoint` directly over CDC IPv6.

    Args:
        endpoint: Target CDC Ethernet IPv6 address and host interface.
        remote_cmd: Optional remote shell command appended after target.
        ssh_key_paths: Optional sequence of SSH private key paths.
        ssh_auth_sock: Optional SSH agent socket path from FFX config.
        connect_timeout_sec: OpenSSH `ConnectTimeout` in seconds.
        extra_options: Optional `-o` option strings prepended before built-in
            OpenSSH options (first-wins). Empty strings are ignored.

    Returns:
        Immutable argument tuple suitable for `subprocess.run`.
    """
    _validate_cdc_endpoint(endpoint.dut_ipv6, endpoint.host_iface_name)
    binary = shutil.which("ssh") or "ssh"
    cmd: list[str] = [
        binary,
        "-F",
        "none",
    ]
    for opt in extra_options:
        if opt:
            cmd.extend(["-o", opt])
    cmd.extend(
        [
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "GlobalKnownHostsFile=/dev/null",
            "-o",
            "CheckHostIP=no",
            "-o",
            "BatchMode=yes",
            "-o",
            "LogLevel=ERROR",
            "-o",
            f"ConnectTimeout={connect_timeout_sec}",
            "-o",
            "ServerAliveInterval=5",
            "-o",
            "ServerAliveCountMax=3",
        ]
    )
    keys = tuple(dict.fromkeys(key for key in (ssh_key_paths or ()) if key))
    if keys:
        for key in keys:
            cmd.extend(["-i", key])
        cmd.extend(["-o", "IdentitiesOnly=yes"])
    auth_sock = (
        ssh_auth_sock.strip()
        if isinstance(ssh_auth_sock, str) and ssh_auth_sock.strip()
        else None
    )
    if auth_sock:
        cmd.extend(["-o", f"IdentityAgent={auth_sock}"])
    elif not keys:
        cmd.extend(["-o", "IdentityAgent=none"])
    cmd.extend(["--", endpoint.target_addr])
    if remote_cmd is not None:
        cmd.append(remote_cmd)
    return tuple(cmd)


def run_cdc_ssh_cmd(
    endpoint: CdcEndpoint,
    remote_cmd: str,
    *,
    ssh_key_paths: Sequence[str] | None = None,
    ssh_auth_sock: str | None = None,
    stdin_file: IO[bytes] | IO[str] | None = None,
    timeout_sec: float = 60.0,
    text: bool = True,
    check: bool = True,
    connect_timeout_sec: int = 10,
) -> subprocess.CompletedProcess[Any]:
    """Execute `remote_cmd` over direct CDC IPv6 SSH using `subprocess.run`.

    Args:
        endpoint: Target CDC Ethernet IPv6 address and host interface.
        remote_cmd: Shell command executed on the target.
        ssh_key_paths: Optional sequence of SSH private key paths.
        ssh_auth_sock: Optional SSH agent socket path from FFX config.
        stdin_file: Optional file object passed via `stdin=`.
        timeout_sec: Subprocess timeout in seconds.
        text: Whether stdout/stderr are decoded as text.
        check: Whether to raise `CalledProcessError` on non-zero exit.
        connect_timeout_sec: OpenSSH `ConnectTimeout` in seconds.

    Returns:
        Completed subprocess result.

    Raises:
        subprocess.CalledProcessError: If `check=True` and SSH exits non-zero.
        subprocess.TimeoutExpired: If SSH exceeds `timeout_sec`.
    """
    cmd = build_cdc_ssh_cmd(
        endpoint,
        remote_cmd,
        ssh_key_paths=ssh_key_paths,
        ssh_auth_sock=ssh_auth_sock,
        connect_timeout_sec=connect_timeout_sec,
    )
    stdin = stdin_file if stdin_file is not None else subprocess.DEVNULL
    return subprocess.run(
        cmd,
        stdin=stdin,
        capture_output=True,
        text=text,
        timeout=timeout_sec,
        check=check,
    )
