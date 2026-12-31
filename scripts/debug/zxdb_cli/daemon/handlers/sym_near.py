# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import TYPE_CHECKING

from daemon.handlers.frame_utils import resolve_frame_id
from shared.protocol import Response
from shared.protocol.base import format_hex_uint64
from shared.protocol.sym_near import (
    COMMAND_NAME,
    SymNearRequest,
    SymNearResponse,
)
from zxdb_dap import ZxdbSymNearArguments

__all__ = ["COMMAND_NAME", "handle"]

if TYPE_CHECKING:
    from daemon.daemon import Daemon


async def handle(
    daemon: Daemon, req: SymNearRequest
) -> Response[SymNearResponse]:
    """Handles a `sym-near` request via the `zxdb.SymNear` DAP request."""
    if not daemon.zxdb_writer:
        return Response(
            success=False, message="Not connected to zxdb DAP server"
        )

    try:
        if req.thread_id is None:
            pid, err = daemon.resolve_process_id(req.pid)
            if err is not None or pid is None:
                return Response(
                    success=False, message=err or "No active processes found"
                )
            dap_args = ZxdbSymNearArguments(
                process_id=pid, expression=req.address
            )
        else:
            frame_id = await resolve_frame_id(
                daemon, req.thread_id, req.frame_index
            )
            dap_args = ZxdbSymNearArguments(
                frame_id=frame_id, expression=req.address
            )

        sym_resp = await daemon.dap_client.zxdb_sym_near(dap_args)
        if not sym_resp.success:
            return Response(
                success=False,
                message=sym_resp.message
                or "Failed to resolve symbol near address",
            )

        return Response(
            success=True,
            body=SymNearResponse(
                address=format_hex_uint64(sym_resp.body.address),
                symbol_name=sym_resp.body.symbol_name,
                symbol_offset=sym_resp.body.symbol_offset,
                file=sym_resp.body.file,
                line=sym_resp.body.line,
                column=sym_resp.body.column,
            ),
        )
    except Exception as e:
        return Response(
            success=False,
            message=f"Failed to resolve symbol near address: {e}",
        )
