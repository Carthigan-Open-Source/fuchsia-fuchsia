#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Runs source formatters on modified files via SHAC."""

import argparse
import pathlib
import sys
from collections.abc import Collection, Sequence

import shac_runner

_SCRIPT_DIR = pathlib.Path(__file__).resolve().parent


def _parse_args(
    argv: Sequence[str],
) -> tuple[argparse.Namespace, Sequence[str]]:
    """Parses command-line arguments for `fx format-code`.

    Args:
        argv: Command-line arguments.

    Returns:
        A tuple of `(parsed_args, extra_shac_args)`.
    """
    parser = argparse.ArgumentParser(
        prog="fx format-code",
        description="Runs source formatters on modified files via SHAC.",
    )
    parser.add_argument(
        "--emit",
        action="store_true",
        help=(
            "Emit formatted output for a single file to stdout instead of"
            " modifying files (reads the file from disk when stdin is a TTY;"
            " otherwise reads stdin)."
        ),
    )
    parser.add_argument(
        "--all",
        action="store_true",
        help="Format all tracked files in the repository.",
    )
    parser.add_argument(
        "--all-repositories",
        dest="all_repos",
        action="store_true",
        help=(
            "Run in every active repository in the checkout, not only the"
            " one enclosing the current directory."
        ),
    )
    parser.add_argument(
        "--include-untracked",
        action="store_true",
        help="Include untracked files in git repositories.",
    )
    parser.add_argument(
        "--only",
        action="append",
        default=[],
        help="Run only the specified formatter(s) (comma-separated or repeated).",
    )
    parser.add_argument(
        "--skip",
        action="append",
        default=[],
        help="Skip the specified formatter(s) (comma-separated or repeated).",
    )
    parser.add_argument(
        "--files",
        dest="explicit_files",
        action="append",
        default=[],
        help="Comma-separated list of specific files to format.",
    )
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="Print verbose command execution output.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print shac commands without executing.",
    )
    # TODO(b/584784107): Remove this shim and the check below after 2027-03-31.
    parser.add_argument(
        "--args",
        action="store_true",
        help=argparse.SUPPRESS,
    )
    parser.add_argument(
        "files",
        nargs="*",
        help="Specific files to format (defaults to git modified files).",
    )

    if "--" in argv:
        sep_index = argv.index("--")
        args, extra_args = parser.parse_known_args(argv[:sep_index])
        shac_args = (*extra_args, *argv[sep_index + 1 :])
    else:
        args, extra_args = parser.parse_known_args(argv)
        shac_args = tuple(extra_args)

    if args.args:
        parser.error(
            "the '--args' flag is retired; run"
            " 'fx gn format out/default/args.gn' instead."
        )

    return args, shac_args


def _run(args: argparse.Namespace, extra_args: Sequence[str]) -> None:
    fuchsia_dir, build_dir, cwd = shac_runner.resolve_workspace_paths(
        _SCRIPT_DIR.parents[1]
    )

    only_checks = shac_runner.split_comma_separated(args.only)
    skip_checks = shac_runner.split_comma_separated(args.skip)

    if args.emit:
        shac_extra_args = (*extra_args, "--emit")
    else:
        shac_extra_args = extra_args

    explicit_files: Collection[str] | None
    if args.files or args.explicit_files:
        explicit_files = (
            *args.files,
            *shac_runner.split_comma_separated(args.explicit_files),
        )
    else:
        explicit_files = None

    shac_runner.run_shac(
        "fmt",
        fuchsia_dir,
        build_dir,
        cwd,
        all_files=args.all,
        all_repos=args.all_repos,
        include_untracked=args.include_untracked,
        only_checks=only_checks,
        skip_checks=skip_checks,
        explicit_files=explicit_files,
        extra_args=shac_extra_args,
        verbose=args.verbose,
        dry_run=args.dry_run,
    )


def main(argv: Sequence[str]) -> int:
    """Parses CLI arguments for `fx format-code` and runs SHAC formatters.

    Args:
        argv: Command-line arguments.

    Returns:
        Exit status code.
    """
    args, extra_args = _parse_args(argv)
    return shac_runner.cli_exit_status(lambda: _run(args, extra_args))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
