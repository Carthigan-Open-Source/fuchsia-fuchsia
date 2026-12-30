# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any

from cli.commands.base import BaseCommand
from shared.protocol.sym_stat import COMMAND_NAME


class Command(BaseCommand):
    """CLI command definition for `sym-stat`."""

    COMMAND_NAME = COMMAND_NAME
    ALIASES = [
        "sym_stat",
        "symStat",
    ]

    @staticmethod
    def register_cli(subparsers: Any) -> None:
        """Registers the `sym-stat` subparser and arguments."""
        parser = subparsers.add_parser(
            Command.COMMAND_NAME,
            aliases=Command.ALIASES,
            help="Print symbol index and process module symbol status",
        )
        parser.add_argument(
            "-p",
            "--pid",
            type=int,
            default=None,
            help=(
                "Process ID (KOID) to get symbol status for (optional if"
                " single process)."
            ),
        )
