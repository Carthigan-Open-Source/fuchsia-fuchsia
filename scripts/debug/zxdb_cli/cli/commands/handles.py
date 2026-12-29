# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
from typing import Any

from cli.commands.base import BaseCommand
from shared.protocol.handles import COMMAND_NAME, MAX_DAP_INTEGER


def _parse_positive_int(value: str) -> int:
    try:
        parsed = int(value, 0)
    except ValueError as e:
        raise argparse.ArgumentTypeError(
            f"invalid positive integer value: {value!r}"
        ) from e
    if parsed <= 0 or parsed > MAX_DAP_INTEGER:
        raise argparse.ArgumentTypeError(
            f"value must be between 1 and {MAX_DAP_INTEGER}: {value!r}"
        )
    return parsed


class Command(BaseCommand):
    """CLI command definition for `handles`."""

    COMMAND_NAME = COMMAND_NAME
    ALIASES = ["handle"]

    @staticmethod
    def register_cli(subparsers: Any) -> None:
        """Registers the `handles` subparser and arguments."""
        parser = subparsers.add_parser(
            Command.COMMAND_NAME,
            aliases=Command.ALIASES,
            help="Get open handles and mapped VMOs for a process",
        )
        parser.add_argument(
            "-p",
            "--pid",
            type=int,
            default=None,
            help=(
                "Process ID (KOID) to get handles for (optional if single"
                " process)."
            ),
        )
        group = parser.add_mutually_exclusive_group(required=False)
        group.add_argument(
            "--handle",
            type=_parse_positive_int,
            default=None,
            help="Filter by handle value (decimal or 0x-prefixed hex).",
        )
        group.add_argument(
            "-k",
            "--koid",
            type=_parse_positive_int,
            default=None,
            help="Filter by object KOID (decimal or 0x-prefixed hex).",
        )
        parser.add_argument(
            "-f",
            "--filter",
            type=str,
            default=None,
            help=(
                "Filter handles by type substring (e.g. 'interrupt', 'vmo',"
                " 'bti', 'channel', 'port')."
            ),
        )
