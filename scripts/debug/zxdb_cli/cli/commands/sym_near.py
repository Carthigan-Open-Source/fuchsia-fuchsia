# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
from typing import Any

from cli.commands.base import BaseCommand
from shared.protocol.sym_near import COMMAND_NAME


class Command(BaseCommand):
    """CLI command definition for `sym-near`."""

    COMMAND_NAME = COMMAND_NAME
    ALIASES = [
        "sn",
        "sym_near",
        "symNear",
    ]

    @staticmethod
    def register_cli(subparsers: Any) -> None:
        """Registers the `sym-near` subparser and arguments."""
        parser = subparsers.add_parser(
            Command.COMMAND_NAME,
            aliases=Command.ALIASES,
            help="Resolve the nearest symbol to an address or expression",
            description=(
                "Evaluate an address or expression and resolve the nearest"
                " symbol, offset, and source file location."
            ),
        )
        parser.add_argument(
            "-p",
            "--pid",
            type=int,
            default=None,
            help=(
                "Process ID (KOID) to resolve symbols in (optional if single"
                " process). Cannot be combined with -t/--thread-id."
            ),
        )
        parser.add_argument(
            "-t",
            "--thread-id",
            type=int,
            default=None,
            help=(
                "Thread ID whose frame evaluates the expression. Pauses the"
                " thread. Required for locals and registers."
            ),
        )
        parser.add_argument(
            "-f",
            "--frame-index",
            type=int,
            default=0,
            help=(
                "Frame index within the stacktrace (defaults to 0; non-zero"
                " requires -t/--thread-id)."
            ),
        )
        parser.add_argument(
            "address",
            nargs="+",
            help=(
                "Address or expression to resolve. Without -t, it is evaluated"
                " in process scope (numbers and global symbols) without"
                " pausing."
            ),
        )

    @staticmethod
    async def execute(args: argparse.Namespace) -> int | None:
        if isinstance(args.address, list):
            args.address = " ".join(args.address)
        return None
