# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import asyncio
import os
import pathlib
import sys
from collections.abc import Sequence

from daemon import daemon as daemon_mod
from shared import session


def _non_empty_str(raw: str) -> str:
    stripped = raw.strip()
    if not stripped:
        raise argparse.ArgumentTypeError("runtime dir must not be empty")
    return stripped


def _non_empty_ready_fifo(raw: str) -> pathlib.Path:
    stripped = raw.strip()
    if not stripped:
        raise argparse.ArgumentTypeError("ready fifo must not be empty")
    return pathlib.Path(stripped)


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="zxdb daemon")
    parser.add_argument("--port", type=int, help="Port for DAP server")
    ready_group = parser.add_mutually_exclusive_group()
    ready_group.add_argument(
        "--ready-fd", type=int, help="File descriptor to signal readiness"
    )
    ready_group.add_argument(
        "--ready-fifo",
        type=_non_empty_ready_fifo,
        default=None,
        help="Path to a named FIFO to signal readiness",
    )
    parser.add_argument(
        "--session-id",
        type=str,
        default=None,
        help="Explicit session identifier for the daemon socket",
    )
    parser.add_argument(
        "--runtime-dir",
        type=_non_empty_str,
        default=None,
        help="Internal runtime directory override for hermetic tests",
    )
    return parser


def _create_daemon(argv: Sequence[str] | None = None) -> daemon_mod.Daemon:
    parser = _build_parser()
    parsed_args = parser.parse_args(argv)

    try:
        session_id = session.normalize_session_id(parsed_args.session_id)
    except ValueError as err:
        parser.error(str(err))

    if session_id is None and parsed_args.runtime_dir is not None:
        parser.error("--runtime-dir requires --session-id")

    has_runtime_override = parsed_args.runtime_dir is not None
    prev_runtime_dir = os.environ.get("ZXDB_CLI_RUNTIME_DIR")
    if has_runtime_override:
        os.environ["ZXDB_CLI_RUNTIME_DIR"] = parsed_args.runtime_dir
    try:
        return daemon_mod.Daemon(
            port=parsed_args.port,
            ready_fd=parsed_args.ready_fd,
            session_id=session_id,
            ready_fifo=parsed_args.ready_fifo,
        )
    except Exception as err:
        if has_runtime_override:
            if prev_runtime_dir is None:
                os.environ.pop("ZXDB_CLI_RUNTIME_DIR", None)
            else:
                os.environ["ZXDB_CLI_RUNTIME_DIR"] = prev_runtime_dir
        if isinstance(err, ValueError):
            parser.error(str(err))
        raise


def main() -> None:
    sys.exit(asyncio.run(_create_daemon().run()))


if __name__ == "__main__":
    main()
