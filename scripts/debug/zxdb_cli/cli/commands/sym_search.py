# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any

from cli.commands.base import BaseCommand
from shared.protocol.sym_search import COMMAND_NAME


class Command(BaseCommand):
    """CLI command definition for `sym-search`."""

    COMMAND_NAME = COMMAND_NAME
    ALIASES = [
        "sym_search",
        "symSearch",
    ]

    @staticmethod
    def register_cli(subparsers: Any) -> None:
        """Registers the `sym-search` subparser and arguments."""
        parser = subparsers.add_parser(
            Command.COMMAND_NAME,
            aliases=Command.ALIASES,
            help="Search symbols in loaded modules of a process",
        )
        parser.add_argument(
            "pattern",
            nargs="?",
            default=None,
            help=(
                "Case-insensitive RE2 regular expression pattern to search for"
                " (omit to search all symbols)."
            ),
        )
        parser.add_argument(
            "-p",
            "--pid",
            type=int,
            default=None,
            help=(
                "Process ID (KOID) to search symbols in (optional if single"
                " process)."
            ),
        )
        parser.add_argument(
            "-a",
            "--all",
            action="store_true",
            default=False,
            help="Return all matches. Without this flag, results may be truncated.",
        )
