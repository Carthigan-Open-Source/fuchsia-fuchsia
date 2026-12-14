# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import json
import sys
from pathlib import Path
from typing import Any

from cli.commands.base import BaseCommand
from daemon_manager.manager import (
    UDS_PATH,
    DaemonManager,
    DaemonManagerError,
)
from shared.protocol.start import COMMAND_NAME


class Command(BaseCommand):
    COMMAND_NAME = COMMAND_NAME

    @staticmethod
    def register_cli(subparsers: Any) -> None:
        start_parser = subparsers.add_parser(
            Command.COMMAND_NAME, help="Start the daemon"
        )
        start_parser.add_argument(
            "--port", type=int, help="Port for DAP server", default=None
        )
        start_parser.add_argument(
            "--connect",
            action="store_true",
            help="Connect to existing DAP server",
        )
        start_parser.add_argument(
            "--core-file",
            type=str,
            default=None,
            help="Path to a core dump (minidump or zxdump) to debug offline",
        )

    @staticmethod
    async def execute(args: argparse.Namespace) -> int:
        return await start_daemon(
            args.port,
            args.connect,
            core_file=getattr(args, "core_file", None),
        )


def _emit_error(message: str) -> int:
    print(
        json.dumps(
            {
                "success": False,
                "message": message,
            }
        ),
        file=sys.stderr,
    )
    return 1


async def start_daemon(
    port: int | None,
    connect_to_existing: bool = False,
    core_file: str | None = None,
) -> int:
    """Spawns the daemon process and waits for it to be ready."""
    if connect_to_existing and core_file is not None:
        return _emit_error("Cannot specify both --connect and --core-file")

    if core_file is not None:
        if not core_file.strip():
            return _emit_error("--core-file cannot be empty")
        try:
            candidate = Path(core_file).expanduser().resolve()
            is_file = candidate.is_file()
        except (OSError, ValueError, RuntimeError) as e:
            return _emit_error(f"Invalid core file path '{core_file}': {e}")
        if not is_file:
            return _emit_error(f"Core file not found: {core_file}")
        resolved_core_file = candidate
    else:
        resolved_core_file = None

    manager = DaemonManager(
        socket_path=UDS_PATH,
        port=port,
        connect_to_existing=connect_to_existing,
        core_file=resolved_core_file,
    )
    try:
        proc = await manager.start()
        if proc is None:
            print(
                json.dumps(
                    {
                        "success": True,
                        "message": "Connected to existing daemon",
                    }
                )
            )
        else:
            print(
                json.dumps(
                    {
                        "success": True,
                        "message": "Daemon started successfully",
                    }
                )
            )
        return 0
    except DaemonManagerError as e:
        return _emit_error(str(e))
    except Exception as e:
        return _emit_error(f"Failed to start daemon: {e}")
