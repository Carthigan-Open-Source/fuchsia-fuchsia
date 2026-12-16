# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Contains all FFX CLI APIs used in Mobly Driver."""

import ipaddress
import json
import subprocess
from dataclasses import dataclass
from typing import Any

_REMOTE_TARGET_SSH_PORT = 8022
_DEFAULT_SSH_PORT = 22

# `ffx target list` reports this serial when the target has none.
_UNKNOWN_SERIAL = "<unknown>"


class CommandException(Exception):
    """Raised when the FFX command fails."""


class OutputFormatException(Exception):
    """Raised when the FFX command output format is invalid."""


@dataclass(frozen=True)
class TargetUsbAddress:
    """Dataclass that holds a USB Target Address.

    Args:
        target_id: USB Target ID
    """

    target_id: int

    def __str__(self) -> str:
        return f"usb:cid:{self.target_id}"


@dataclass(frozen=True)
class TargetSshAddress:
    """Dataclass that holds IP Address and Port

    Args:
        ip: Ip Address
        port: Port Number
    """

    ip: ipaddress.IPv4Address | ipaddress.IPv6Address
    port: int | None

    def __str__(self) -> str:
        host: str = f"{self.ip}"
        if isinstance(self.ip, ipaddress.IPv6Address):
            host = f"[{host}]"
        if self.port:
            return f"{host}:{self.port}"
        else:
            return host

    def is_remote(self) -> bool:
        """Return True if fuchsia device is connected remotely, else False."""
        # "remote" target will have loopback ip address and 8022 as SSH port
        return self.ip.is_loopback and self.port == _REMOTE_TARGET_SSH_PORT


@dataclass(frozen=True)
class TargetInfo:
    """A Fuchsia target from `ffx --machine json target list`.

    Args:
      nodename: the target's nodename.
      serial: the target's serial number, or None if unknown.
      ssh_address: the target's first IP address, or None if it has none.
      usb_address: the target's first USB address, or None if it has none.
      is_default: whether the target matches ffx's default target.
    """

    nodename: str
    serial: str | None
    ssh_address: TargetSshAddress | None
    usb_address: TargetUsbAddress | None
    is_default: bool


@dataclass(frozen=True)
class TargetListResult:
    """FFX target list output representation.

    Args:
      all_targets: all discovered Fuchsia targets.
      default_targets: the discovered targets that match ffx's default target.
    """

    all_targets: list[TargetInfo]
    default_targets: list[TargetInfo]


def _parse_target(target: dict[str, Any]) -> TargetInfo:
    """Converts one entry of `ffx --machine json target list` output.

    Raises:
      KeyError, TypeError or ValueError if the entry is malformed.
    """
    serial: str | None = target.get("serial")
    if serial in ("", _UNKNOWN_SERIAL):
        serial = None

    ssh_address: TargetSshAddress | None = None
    usb_address: TargetUsbAddress | None = None
    for addr in target.get("addresses", []):
        if addr["type"] == "Ip" and ssh_address is None:
            ssh_address = TargetSshAddress(
                ip=ipaddress.ip_address(addr["ip"]),
                # ffx reports port 0 when the SSH port is unspecified.
                port=addr["ssh_port"] or _DEFAULT_SSH_PORT,
            )
        elif addr["type"] == "Usb" and usb_address is None:
            cid = int(addr["cid"])
            if cid < 0:
                raise ValueError(f"USB cid {cid} is negative")
            usb_address = TargetUsbAddress(cid)

    return TargetInfo(
        nodename=target["nodename"],
        serial=serial,
        ssh_address=ssh_address,
        usb_address=usb_address,
        is_default=bool(target["is_default"]),
    )


class FfxClient:
    def __init__(
        self,
        ffx_path: str,
        ssh_auth_sock: str | None = None,
        identities_only: bool | None = None,
    ):
        self._ffx_path = ffx_path
        self._ssh_auth_sock = ssh_auth_sock
        self._identities_only = identities_only

    def target_list(self) -> TargetListResult:
        """Returns detected Fuchsia targets.

        Returns:
          A TargetListResult object.

        Raises:
          CommandException if FFX command fails.
          OutputFormatException if unable to parse JSON result or JSON
            does not contain expected keys.
        """
        cmd = [self._ffx_path]

        if self._ssh_auth_sock is not None:
            cmd += ["-c", f"ssh.auth-sock={self._ssh_auth_sock}"]

        if self._identities_only is not None:
            cmd += [
                "-c",
                f"ssh.identities-only={str(self._identities_only).lower()}",
            ]

        cmd += [
            "--machine",
            "json",
            "target",
            "list",
        ]

        try:
            output = subprocess.check_output(cmd, timeout=15).decode()
        except (
            subprocess.CalledProcessError,
            subprocess.TimeoutExpired,
        ) as e:
            raise CommandException(
                f"Failed to enumerate devices via {cmd}: {e}"
            )

        try:
            targets = [_parse_target(t) for t in json.loads(output)]
        except (
            json.JSONDecodeError,
            KeyError,
            TypeError,
            ValueError,
        ) as e:
            raise OutputFormatException(
                f"Failed to decode output from {cmd}: {e}"
            )

        return TargetListResult(
            all_targets=targets,
            default_targets=[t for t in targets if t.is_default],
        )
