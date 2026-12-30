# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any

from cli.commands.base import BaseCommand
from shared.protocol.libs import COMMAND_NAME


class Command(BaseCommand):
    """CLI command definition for `libs`."""

    COMMAND_NAME = COMMAND_NAME

    @staticmethod
    def register_cli(subparsers: Any) -> None:
        """Registers the `libs` subparser and arguments."""
        parser = subparsers.add_parser(
            Command.COMMAND_NAME,
            help="List loaded libraries/modules for a process",
        )
        parser.add_argument(
            "-p",
            "--pid",
            type=int,
            default=None,
            help=(
                "Process ID (KOID) to list libraries for (optional if"
                " single process)."
            ),
        )
        parser.add_argument(
            "-r",
            "--reload",
            action="store_true",
            default=False,
            help="Force reloading module symbols from the target.",
        )
