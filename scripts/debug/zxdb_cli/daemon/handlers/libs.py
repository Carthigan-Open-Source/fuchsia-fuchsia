# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import TYPE_CHECKING

from shared.protocol import Response
from shared.protocol.base import format_hex_uint64
from shared.protocol.libs import (
    COMMAND_NAME,
    LibModuleEntry,
    LibsRequest,
    LibsResponse,
)
from zxdb_dap import ZxdbLibsArguments, ZxdbModuleInfo

__all__ = ["COMMAND_NAME", "handle"]

if TYPE_CHECKING:
    from daemon.daemon import Daemon


def _to_module_entry(module: ZxdbModuleInfo) -> LibModuleEntry:
    return LibModuleEntry(
        load_address=format_hex_uint64(module.load_address),
        name=module.name,
        build_id=module.build_id,
    )


async def handle(daemon: Daemon, req: LibsRequest) -> Response[LibsResponse]:
    """Handles a `libs` request via the `zxdb.Libs` DAP request."""
    if not daemon.zxdb_writer:
        return Response(
            success=False, message="Not connected to zxdb DAP server"
        )

    target_pid, err = daemon.resolve_process_id(req.pid)
    if err is not None:
        return Response(success=False, message=err)
    if target_pid is None:
        return Response(success=False, message="No active processes found")

    try:
        libs_resp = await daemon.dap_client.zxdb_libs(
            ZxdbLibsArguments(
                process_id=target_pid,
                reload=True if req.reload else None,
            )
        )
        if not libs_resp.success:
            return Response(
                success=False,
                message=libs_resp.message or "Failed to get libraries",
            )
        return Response(
            success=True,
            body=LibsResponse(
                process_id=target_pid,
                modules=[_to_module_entry(m) for m in libs_resp.body.modules],
            ),
        )
    except Exception as e:
        return Response(success=False, message=f"Failed to get libraries: {e}")
