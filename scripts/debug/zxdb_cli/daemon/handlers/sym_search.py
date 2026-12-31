# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import TYPE_CHECKING

from shared.protocol import Response
from shared.protocol.base import format_hex_uint64
from shared.protocol.sym_search import (
    COMMAND_NAME,
    SymSearchModuleResult,
    SymSearchRequest,
    SymSearchResponse,
)
from zxdb_dap import ZxdbSymSearchArguments

__all__ = ["COMMAND_NAME", "handle"]

if TYPE_CHECKING:
    from daemon.daemon import Daemon


async def handle(
    daemon: Daemon, req: SymSearchRequest
) -> Response[SymSearchResponse]:
    """Handles a `sym-search` request via the `zxdb.SymSearch` DAP request."""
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
        sym_resp = await daemon.dap_client.zxdb_sym_search(
            ZxdbSymSearchArguments(
                process_id=pid,
                pattern=req.pattern,
                all=req.all or None,
            )
        )
        if not sym_resp.success:
            return Response(
                success=False,
                message=sym_resp.message or "Failed to search symbols",
            )

        body = sym_resp.body
        modules = [
            SymSearchModuleResult(
                module_name=m.module_name,
                base_address=format_hex_uint64(m.base_address),
                matches=list(m.matches),
            )
            for m in body.modules
        ]
        return Response(
            success=True,
            body=SymSearchResponse(
                process_id=pid,
                modules=modules,
                truncated=body.truncated,
            ),
        )
    except Exception as e:
        return Response(
            success=False,
            message=f"Failed to search symbols: {e}",
        )
