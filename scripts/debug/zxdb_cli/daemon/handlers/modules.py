# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import TYPE_CHECKING

from pydap.client import DapError
from shared.protocol.base import Response, format_hex_uint64
from shared.protocol.modules import (
    COMMAND_NAME,
    ModuleEntry,
    ModulesRequest,
    ModulesResponse,
)
from zxdb_dap import (
    ZxdbLibsArguments,
    ZxdbModuleSymbolStatus,
    ZxdbSymStatArguments,
)

__all__ = [
    "COMMAND_NAME",
    "handle",
]

if TYPE_CHECKING:
    from daemon.daemon import Daemon


def _from_sym_stat_module(mod: ZxdbModuleSymbolStatus) -> ModuleEntry:
    """Converts a `ZxdbModuleSymbolStatus` into a `ModuleEntry`."""
    return ModuleEntry(
        name=mod.name,
        base=format_hex_uint64(mod.base),
        build_id=mod.build_id or None,
        symbols_loaded=mod.symbols_loaded,
        symbol_file=mod.symbol_file or None,
        files_indexed=mod.files_indexed if mod.symbols_loaded else None,
        functions_indexed=mod.functions_indexed if mod.symbols_loaded else None,
    )


def _merge_module_entries(
    libs_entries: list[ModuleEntry], sym_entries: list[ModuleEntry]
) -> list[ModuleEntry]:
    """Merges `zxdb.Libs` and `zxdb.SymStat` module entries by base address."""
    by_base: dict[str, ModuleEntry] = {e.base.lower(): e for e in libs_entries}
    for sym in sym_entries:
        key = sym.base.lower()
        if key in by_base:
            existing = by_base[key]
            existing.build_id = sym.build_id or existing.build_id
            existing.symbols_loaded = sym.symbols_loaded
            existing.symbol_file = sym.symbol_file
            existing.files_indexed = sym.files_indexed
            existing.functions_indexed = sym.functions_indexed
        else:
            by_base[key] = sym

    return sorted(
        by_base.values(),
        key=lambda m: int(m.base, 16) if m.base.startswith("0x") else 0,
    )


async def handle(
    daemon: Daemon, req: ModulesRequest
) -> Response[ModulesResponse]:
    """Handles a `modules` request by combining `zxdb.Libs` and `zxdb.SymStat` output."""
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
        libs_resp = await daemon.dap_client.zxdb_libs(
            ZxdbLibsArguments(
                process_id=pid,
                reload=True if req.force_reload else None,
            )
        )
        if not libs_resp.success:
            return Response(
                success=False,
                message=libs_resp.message or "Failed to query modules via libs",
            )

        libs_entries = [
            ModuleEntry(
                name=m.name,
                base=format_hex_uint64(m.load_address),
                build_id=m.build_id or None,
            )
            for m in libs_resp.body.modules
        ]

        sym_entries: list[ModuleEntry] = []
        try:
            sym_resp = await daemon.dap_client.zxdb_sym_stat(
                ZxdbSymStatArguments(process_id=pid)
            )
            if sym_resp.success and sym_resp.body is not None:
                sym_entries = [
                    _from_sym_stat_module(m) for m in sym_resp.body.modules
                ]
        except DapError:
            sym_entries = []

        modules = _merge_module_entries(libs_entries, sym_entries)
        if req.filter:
            needle = req.filter.lower()
            modules = [
                m
                for m in modules
                if needle in m.name.lower()
                or (m.build_id is not None and needle in m.build_id.lower())
                or (
                    m.symbol_file is not None
                    and needle in m.symbol_file.lower()
                )
            ]

        return Response(
            success=True,
            body=ModulesResponse(pid=pid, modules=modules),
        )
    except Exception as e:
        return Response(success=False, message=f"Failed to query modules: {e}")
