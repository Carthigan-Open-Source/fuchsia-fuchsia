# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any

from cli.commands.base import BaseCommand
from shared.protocol.aspace import COMMAND_NAME


class Command(BaseCommand):
    """CLI command definition for `aspace`."""

    COMMAND_NAME = COMMAND_NAME
    ALIASES = ["as"]

    @staticmethod
    def register_cli(subparsers: Any) -> None:
        """Registers the `aspace` subparser and arguments."""
        parser = subparsers.add_parser(
            Command.COMMAND_NAME,
            aliases=Command.ALIASES,
            help="Get address space regions for a process",
        )
        parser.add_argument(
            "address",
            nargs="?",
            type=str,
            default=None,
            help=(
                "Optional unsigned 64-bit decimal or 0x-prefixed hex address"
                " to filter regions containing that address."
            ),
        )
        parser.add_argument(
            "-p",
            "--pid",
            type=int,
            default=None,
            help=(
                "Process ID (KOID) to get address space for (optional if"
                " single process)."
            ),
        )
        parser.add_argument(
            "-f",
            "--filter",
            default=None,
            type=str,
            help=(
                "Optional substring filter on region name, permissions, or VMO"
                " KOID."
            ),
        )
