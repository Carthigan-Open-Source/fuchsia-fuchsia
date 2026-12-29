# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import asyncio
import importlib
import sys
import typing
from collections.abc import Sequence

import package_server


async def _run_ffx_debug(subcommand: str, ffx_args: Sequence[str]) -> int:
    ffx_cmd = await asyncio.subprocess.create_subprocess_exec(
        "ffx", "debug", subcommand, *ffx_args, stdin=sys.stdin
    )

    try:
        return await ffx_cmd.wait()
    except asyncio.CancelledError:
        # This block triggers if the python script receives SIGINT (Ctrl+C)
        # or SIGTERM, and the ffx subprocess hasn't already exited.
        ffx_cmd.terminate()

        # Give the subprocess a few seconds to clean up internal state.
        await asyncio.wait_for(ffx_cmd.wait(), timeout=3.0)

        # Forcefully kill the subprocess if it hasn't stopped yet.
        if ffx_cmd.returncode is None:
            ffx_cmd.kill()
            await ffx_cmd.wait()
            return -9

        return ffx_cmd.returncode


async def _async_main(args: Sequence[str] | None) -> int:
    resolved_args = sys.argv[1:] if args is None else args
    parser = argparse.ArgumentParser(
        description="Fuchsia Debugging Wrapper", add_help=False
    )
    parser.add_argument(
        "command", nargs="?", help="Command to run (e.g., 'cli', 'dump')"
    )

    parsed_args, fallback_args = parser.parse_known_args(resolved_args)

    if parsed_args.command == "cli":
        # Load cli.cli lazily so --help and interactive fallback avoid importing
        # pydantic_core when FUCHSIA_BUILD_DIR_FROM_FX is unset outside the build dir.
        cli_module = typing.cast(typing.Any, importlib.import_module("cli.cli"))
        return int(await cli_module.main(fallback_args))

    if parsed_args.command == "dump":
        async with package_server.run_and_stop_on_exit():
            return await _run_ffx_debug("dump", fallback_args)

    if resolved_args and resolved_args[0] in ("-h", "--help"):
        print("Fuchsia Debugging Wrapper")
        print("Usage:")
        print("  fx debug cli [command]  : Use the machine-friendly CLI")
        print(
            "  fx debug dump [args...] : Capture a Zircon core dump"
            " (see ffx debug dump --help)"
        )
        print(
            "  fx debug [args...]      : Start interactive zxdb session with args"
            " (see ffx debug connect --help)"
        )
        return 0

    async with package_server.run_and_stop_on_exit():
        # TODO(https://fxbug.dev/464692993): Refactor `//scripts/fxtest/python/debugger.py` into a
        # shared library and use it here.
        return await _run_ffx_debug("connect", resolved_args)


def main(args: Sequence[str] | None = None) -> int:
    return asyncio.run(_async_main(args))


if __name__ == "__main__":
    sys.exit(main())
