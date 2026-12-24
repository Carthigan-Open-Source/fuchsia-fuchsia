# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import re
from typing import TYPE_CHECKING

from shared.protocol import Response
from shared.protocol.aspace import (
    COMMAND_NAME,
    AddressRegionEntry,
    AspaceRequest,
    AspaceResponse,
)
from zxdb_dap import ZxdbAddressRegion, ZxdbAspaceArguments

__all__ = ["COMMAND_NAME", "handle"]

if TYPE_CHECKING:
    from daemon.daemon import Daemon

_MAX_DAP_INT64 = (1 << 63) - 1
_UINT64_MASK = (1 << 64) - 1
_HEX_ADDR_RE = re.compile(r"^0[xX][0-9a-fA-F]+$")
_DEC_ADDR_RE = re.compile(r"^[0-9]+$")


def _format_hex_address(val: int) -> str:
    return f"0x{val & _UINT64_MASK:x}"


def _parse_address(raw: str | None) -> tuple[int | None, str | None]:
    if raw is None:
        return None, None
    if _HEX_ADDR_RE.fullmatch(raw):
        addr = int(raw, 16)
    elif _DEC_ADDR_RE.fullmatch(raw):
        addr = int(raw, 10)
    else:
        return (
            None,
            f"Invalid address {raw!r}: expected decimal or 0x-prefixed hex"
            " string",
        )
    if addr < 0 or addr > _MAX_DAP_INT64:
        return (
            None,
            f"Address {raw!r} exceeds signed 64-bit DAP integer range",
        )
    return addr, None


def _to_region_entry(region: ZxdbAddressRegion) -> AddressRegionEntry:
    return AddressRegionEntry(
        name=region.name,
        base=_format_hex_address(region.base),
        size=region.size,
        depth=region.depth,
        mmu_flags=region.mmu_flags,
        vmo_koid=region.vmo_koid,
        vmo_offset=region.vmo_offset,
        committed_pages=region.committed_pages,
        committed_bytes=region.committed_bytes,
    )


async def handle(
    daemon: Daemon, req: AspaceRequest
) -> Response[AspaceResponse]:
    """Handles an `aspace` request via the `zxdb.Aspace` DAP request."""
    if not daemon.zxdb_writer:
        return Response(
            success=False, message="Not connected to zxdb DAP server"
        )

    pid, err = daemon.resolve_process_id(req.pid)
    if err is not None:
        return Response(success=False, message=err)
    if pid is None:
        return Response(success=False, message="No active processes found")

    parsed_address, addr_err = _parse_address(req.address)
    if addr_err is not None:
        return Response(success=False, message=addr_err)

    try:
        aspace_resp = await daemon.dap_client.zxdb_aspace(
            ZxdbAspaceArguments(
                process_id=pid,
                address=parsed_address,
            )
        )
        if not aspace_resp.success:
            return Response(
                success=False,
                message=aspace_resp.message or "Failed to get address space",
            )
        regions: list[ZxdbAddressRegion] = aspace_resp.body.regions
        if req.filter:
            needle = req.filter.lower()
            regions = [
                r
                for r in regions
                if needle in r.name.lower()
                or needle in r.mmu_flags.lower()
                or (r.vmo_koid != 0 and needle in str(r.vmo_koid))
            ]
        return Response(
            success=True,
            body=AspaceResponse(
                process_id=pid,
                regions=[_to_region_entry(r) for r in regions],
            ),
        )
    except Exception as e:
        return Response(
            success=False,
            message=f"Failed to get address space: {e}",
        )
