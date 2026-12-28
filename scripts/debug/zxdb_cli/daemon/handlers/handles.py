# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import TYPE_CHECKING

from shared.protocol import Response
from shared.protocol.handles import (
    COMMAND_NAME,
    HandleInfo,
    HandlesRequest,
    HandlesResponse,
    HandleVmoInfo,
)
from zxdb_dap import ZxdbHandleInfo, ZxdbHandlesArguments

__all__ = ["COMMAND_NAME", "handle"]

if TYPE_CHECKING:
    from daemon.daemon import Daemon


def _to_handle_info(item: ZxdbHandleInfo) -> HandleInfo:
    vmo = (
        HandleVmoInfo(
            name=item.vmo.name,
            size_bytes=item.vmo.size_bytes,
            parent_koid=item.vmo.parent_koid,
            num_children=item.vmo.num_children,
            num_mappings=item.vmo.num_mappings,
            share_count=item.vmo.share_count,
            flags=list(item.vmo.flags),
            committed_bytes=item.vmo.committed_bytes,
            cache_policy=item.vmo.cache_policy,
            metadata_bytes=item.vmo.metadata_bytes,
            committed_change_events=item.vmo.committed_change_events,
        )
        if item.vmo is not None
        else None
    )
    return HandleInfo(
        handle_value=item.handle_value,
        type=item.type,
        koid=item.koid,
        related_koid=item.related_koid,
        peer_owner_koid=item.peer_owner_koid,
        rights=list(item.rights),
        vmo=vmo,
    )


async def handle(
    daemon: Daemon, req: HandlesRequest
) -> Response[HandlesResponse]:
    """Handles a `handles` request via the `zxdb.Handles` DAP request."""
    if not daemon.zxdb_writer:
        return Response(
            success=False, message="Not connected to zxdb DAP server"
        )

    pid, err = daemon.resolve_process_id(req.pid)
    if err is not None:
        return Response(success=False, message=err)
    if pid is None:
        return Response(success=False, message="No active processes found")

    try:
        dap_resp = await daemon.dap_client.zxdb_handles(
            ZxdbHandlesArguments(
                process_id=pid,
                handle_value=req.handle,
                koid=req.koid,
            )
        )
        if not dap_resp.success:
            return Response(
                success=False,
                message=dap_resp.message or "Failed to get handles",
            )

        raw_handles: list[ZxdbHandleInfo] = (
            dap_resp.body.handles
            if dap_resp.body and dap_resp.body.handles is not None
            else []
        )
        if req.filter:
            needle = req.filter.lower()
            raw_handles = [h for h in raw_handles if needle in h.type.lower()]

        return Response(
            success=True,
            body=HandlesResponse(
                process_id=pid,
                handles=[_to_handle_info(h) for h in raw_handles],
            ),
        )
    except Exception as e:
        return Response(
            success=False,
            message=f"Failed to get handles: {e}",
        )
