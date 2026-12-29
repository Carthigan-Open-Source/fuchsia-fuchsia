#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""CLI entrypoint for `fint set`.

Delegates core build-configuration logic to set_lib.py. Protobuf-backed modules
are imported lazily inside main() after argument parsing to avoid protobuf
wheel startup overhead on `-help` and invalid invocations.
"""

import argparse
import contextlib
import logging
import pathlib
import signal
import sys
import threading
from collections.abc import Iterator, Mapping, Sequence
from typing import Any

_FUCHSIA_DIR_ENV_VAR = "FUCHSIA_DIR"
_PACKAGE_LOGGER_NAME = "tools.integration.fint"
_LOG_LEVEL_BY_NAME: Mapping[str, int] = {
    "fatal": logging.CRITICAL,
    "error": logging.ERROR,
    "warning": logging.WARNING,
    "info": logging.INFO,
    "debug": logging.DEBUG,
    "trace": logging.DEBUG,
}


class _SignalInterrupt(KeyboardInterrupt):
    """Raised on SIGTERM so subprocesses tear down via BaseException handlers."""

    def __init__(self, signum: int) -> None:
        super().__init__()
        self.signum = signum


@contextlib.contextmanager
def _scoped_package_logging(level: int) -> Iterator[logging.Logger]:
    """Configure stdlib logging for tools.integration.fint and restore on exit."""
    logger = logging.getLogger(_PACKAGE_LOGGER_NAME)
    prev_level = logger.level
    prev_propagate = logger.propagate
    handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(logging.Formatter("fint %(message)s"))
    logger.setLevel(level)
    logger.addHandler(handler)
    logger.propagate = False
    try:
        yield logger
    finally:
        logger.removeHandler(handler)
        logger.setLevel(prev_level)
        logger.propagate = prev_propagate


def _ensure_repo_root_on_sys_path() -> None:
    """Add the checkout root to sys.path when executed directly without PYTHONPATH."""
    # Check absolute() before resolve() so Bazel runfiles stay ahead of the checkout.
    path = pathlib.Path(__file__)
    for candidate_dir in (path.absolute().parent, path.resolve().parent):
        if candidate_dir.parts[-3:] == ("tools", "integration", "fint"):
            root = str(candidate_dir.parent.parent.parent)
            if root not in sys.path:
                sys.path.insert(0, root)
            return


def _build_arg_parser() -> argparse.ArgumentParser:
    """Construct the CLI parser for `fint set`.

    Single-dash long flags (-static, -context, -skip-local-args, -log-level)
    are retained for Go `flag` CLI compatibility with existing callers such as
    infra recipes.
    """
    parser = argparse.ArgumentParser(
        prog="fint_set.py",
        description="Configure a Fuchsia build directory from fint specs.",
        allow_abbrev=False,
        add_help=False,
    )
    parser.add_argument(
        "-h",
        "-help",
        "--help",
        action="help",
        help="show this help message and exit",
    )
    parser.add_argument(
        "-static",
        "--static",
        required=True,
        dest="static_path",
        help="path to a Static .textproto file",
    )
    parser.add_argument(
        "-context",
        "--context",
        default="",
        dest="context_path",
        help=(
            "path to a Context .textproto file. If unset, "
            f"${_FUCHSIA_DIR_ENV_VAR} will be used to locate the checkout."
        ),
    )
    parser.add_argument(
        "-skip-local-args",
        "--skip-local-args",
        action=argparse.BooleanOptionalAction,
        default=True,
        dest="skip_local_args",
        help="skip inclusion of $CHECKOUT_DIR/local/args.gn (default: true)",
    )
    parser.add_argument(
        "-log-level",
        "--log-level",
        choices=tuple(_LOG_LEVEL_BY_NAME),
        default="debug",
        dest="log_level",
        help="output verbosity (default: debug)",
    )
    return parser


def main(argv: Sequence[str]) -> int:
    """Run the `fint set` CLI and return the process exit code."""
    parser = _build_arg_parser()
    try:
        cli_args = parser.parse_args(argv)
    except SystemExit as exc:
        return exc.code if isinstance(exc.code, int) else 1

    if not cli_args.static_path:
        print("fint -static flag is required", file=sys.stderr)
        return 2

    # Defer importing common/set_lib until after flag parsing: zipimporting the
    # vendored protobuf wheel adds ~250 ms even with a warm pycache
    # (`fint_set.py -help` takes ~51 ms lazy vs ~303 ms eager on linux-x64).
    _ensure_repo_root_on_sys_path()
    from build.scripts import signal_utils
    from tools.integration.fint import common, set_lib

    log_level = _LOG_LEVEL_BY_NAME[cli_args.log_level]
    # common bootstraps the vendored protobuf wheel on import above.
    from google.protobuf import text_format

    def _handle_sigterm(signum: int, _frame: Any) -> None:
        raise _SignalInterrupt(signum)

    sig_ctx: contextlib.AbstractContextManager[None]
    if threading.current_thread() is threading.main_thread():
        sig_ctx = signal_utils.scoped_signal_handlers(
            [signal.SIGTERM], _handle_sigterm
        )
    else:
        sig_ctx = contextlib.nullcontext()

    try:
        with sig_ctx, _scoped_package_logging(log_level) as logger:
            try:
                static_spec = common.load_static_spec(
                    pathlib.Path(cli_args.static_path)
                )
                if cli_args.context_path:
                    context_spec = common.load_context_spec(
                        pathlib.Path(cli_args.context_path)
                    )
                else:
                    context_spec = common.default_context_spec()
            except (OSError, ValueError, text_format.ParseError) as err:
                logger.error("%s", err)
                return 1

            artifacts = None
            set_err: set_lib.SetError | None = None
            try:
                artifacts = set_lib.run_set(
                    static_spec,
                    context_spec,
                    skip_local_args=cli_args.skip_local_args,
                )
            except set_lib.SetError as err:
                artifacts = err.artifacts
                set_err = err

            if context_spec.artifact_dir:
                artifacts_path = (
                    pathlib.Path(context_spec.artifact_dir)
                    / set_lib.SET_ARTIFACTS_MANIFEST
                )
                try:
                    artifacts_path.write_text(
                        set_lib.set_artifacts_to_json(artifacts),
                        encoding="utf-8",
                    )
                except (OSError, ValueError) as write_err:
                    if set_err is not None:
                        logger.error(
                            "%s (original error: %s)", write_err, set_err
                        )
                    else:
                        logger.error("%s", write_err)
                    return 1

            if set_err is not None:
                logger.error("%s", set_err)
                return 1
            return 0
    except _SignalInterrupt as exc:
        return 128 + exc.signum
    except KeyboardInterrupt:
        return 128 + signal.SIGINT


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
