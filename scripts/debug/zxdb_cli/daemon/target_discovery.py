# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Fuchsia target specifier discovery for `fuchsia-controller` sessions."""

from collections.abc import Mapping, Sequence
from typing import Any, TypeGuard

from daemon import ffx_utils, host_env


class TargetDiscoveryError(Exception):
    """Raised when resolving a Fuchsia target specifier fails."""


def _is_non_bool_int(value: Any) -> TypeGuard[int]:
    return isinstance(value, int) and not isinstance(value, bool)


def format_target_address(entry: Any) -> str | None:
    """Formats a `JsonTargetAddress` entry from `ffx target list`."""
    if isinstance(entry, str):
        stripped = entry.strip()
        return stripped if stripped else None
    if not isinstance(entry, Mapping):
        return None
    addr_type = entry.get("type")
    if addr_type == "Usb":
        cid = entry.get("cid")
        return f"usb:cid:{cid}" if _is_non_bool_int(cid) else None
    if addr_type == "VSock":
        cid = entry.get("cid")
        return f"vsock:cid:{cid}" if _is_non_bool_int(cid) else None
    if addr_type == "Uart":
        endpoint = entry.get("endpoint")
        if isinstance(endpoint, str) and (stripped := endpoint.strip()):
            return f"uart:{stripped}"
        return None
    ip = entry.get("ip")
    if not isinstance(ip, str) or not ip.strip():
        return None
    host = ip.strip()
    scope_id = entry.get("scope_id")
    if _is_non_bool_int(scope_id) and scope_id != 0 and "%" not in host:
        host = f"{host}%{scope_id}"
    ssh_port = entry.get("ssh_port")
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    if _is_non_bool_int(ssh_port) and ssh_port > 0:
        return f"{host}:{ssh_port}"
    return host


def _extract_target_specifier(target: Mapping[str, Any]) -> str | None:
    nodename = target.get("nodename")
    if (
        isinstance(nodename, str)
        and (stripped := nodename.strip())
        and not stripped.startswith("<unknown>")
    ):
        return stripped
    addresses = target.get("addresses")
    if isinstance(addresses, Sequence) and not isinstance(
        addresses, (str, bytes)
    ):
        for addr in addresses:
            if (formatted := format_target_address(addr)) is not None:
                return formatted
    serial = target.get("serial")
    if (
        isinstance(serial, str)
        and (stripped_serial := serial.strip())
        and not stripped_serial.startswith("<unknown>")
    ):
        return f"id:{stripped_serial}"
    return None


async def resolve_target_specifier() -> str:
    """Resolves the target specifier for `Context.detect(target=...)`.

    Checks `FUCHSIA_DEVICE_ADDR` then `FUCHSIA_NODENAME` first. When neither is
    set, falls back to a one-shot `ffx --machine json target list` query so a
    default or sole running target works without breaking `Context.detect()`'s
    local-context contract.

    Raises:
        TargetDiscoveryError: If discovery fails or yields zero or ambiguous
            targets.
    """
    if (
        env_target := host_env.first_nonempty_env(
            "FUCHSIA_DEVICE_ADDR", "FUCHSIA_NODENAME"
        )
    ) is not None:
        return env_target

    try:
        raw_targets = await ffx_utils.run_ffx_json("target", "list")
    except Exception as exc:
        raise TargetDiscoveryError(
            f"Failed to discover Fuchsia targets: {exc}"
        ) from exc

    if not isinstance(raw_targets, list):
        raise TargetDiscoveryError(
            "Unexpected JSON output from 'ffx target list'"
        )

    targets = tuple(t for t in raw_targets if isinstance(t, Mapping))
    if not targets:
        raise TargetDiscoveryError(
            "No Fuchsia targets found. Start an emulator or connect a target, "
            "or specify one with 'fx -t <target>'."
        )

    defaults = tuple(t for t in targets if t.get("is_default") is True)
    if len(defaults) == 1:
        chosen = defaults[0]
    elif len(targets) == 1:
        chosen = targets[0]
    else:
        labels = ", ".join(
            label
            for t in targets
            if (label := _extract_target_specifier(t)) is not None
        )
        detail = f" ({labels})" if labels else ""
        raise TargetDiscoveryError(
            f"Multiple Fuchsia targets found{detail}. "
            "Specify one with 'fx -t <target>'."
        )

    specifier = _extract_target_specifier(chosen)
    if specifier is None:
        raise TargetDiscoveryError(
            "Selected Fuchsia target has no usable nodename, address, or serial."
        )
    return specifier
