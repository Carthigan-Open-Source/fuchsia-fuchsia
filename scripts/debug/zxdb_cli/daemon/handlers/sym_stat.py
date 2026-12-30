# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import TYPE_CHECKING

from shared.protocol import Response
from shared.protocol.base import format_hex_uint64
from shared.protocol.sym_stat import (
    COMMAND_NAME,
    ModuleSymbolStatus,
    SymbolIndexStatus,
    SymStatRequest,
    SymStatResponse,
)
from zxdb_dap import ZxdbSymStatArguments

__all__ = ["COMMAND_NAME", "handle"]

if TYPE_CHECKING:
    from daemon.daemon import Daemon


async def handle(
    daemon: Daemon, req: SymStatRequest
) -> Response[SymStatResponse]:
    """Handles a `sym-stat` request via the `zxdb.SymStat` DAP request."""
    if not daemon.zxdb_writer:
        return Response(
            success=False, message="Not connected to zxdb DAP server"
        )

    target_pid, err = daemon.resolve_process_id(req.pid)
    if err is not None:
        return Response(success=False, message=err)

    try:
        dap_resp = await daemon.dap_client.zxdb_sym_stat(
            ZxdbSymStatArguments(process_id=target_pid)
        )
        if not dap_resp.success:
            return Response(
                success=False,
                message=dap_resp.message or "Failed to get symbol status",
            )

        index_status: list[SymbolIndexStatus] = (
            [
                SymbolIndexStatus(
                    source_path=entry.source_path,
                    files_indexed=entry.files_indexed,
                    is_folder=entry.is_folder,
                )
                for entry in dap_resp.body.index_status
            ]
            if dap_resp.body
            else []
        )
        modules: list[ModuleSymbolStatus] = (
            [
                ModuleSymbolStatus(
                    name=mod.name,
                    base=format_hex_uint64(mod.base),
                    build_id=mod.build_id,
                    is_downloading=mod.is_downloading,
                    symbols_loaded=mod.symbols_loaded,
                    symbol_file=mod.symbol_file,
                    files_indexed=mod.files_indexed,
                    functions_indexed=mod.functions_indexed,
                )
                for mod in dap_resp.body.modules
            ]
            if dap_resp.body
            else []
        )
        return Response(
            success=True,
            body=SymStatResponse(
                process_id=target_pid,
                index_status=index_status,
                modules=modules,
            ),
        )
    except Exception as e:
        return Response(
            success=False,
            message=f"Failed to get symbol status: {e}",
        )
