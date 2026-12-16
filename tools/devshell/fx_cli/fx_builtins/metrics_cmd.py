# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Built-in `fx metrics` implementation for managing fx analytics collection."""

import os
import pathlib
import sys
import uuid
from collections.abc import Sequence
from typing import TextIO

import metadata
import metrics

from . import common

_METRICS_HELP = metadata.BUILTIN_DOCS["metrics"].help_text
_METRICS_PRIVACY_POLICY = (
    "If you opt-in to metrics collection, data will be collected and used by Google\n"
    "in accordance with the Google privacy policy\n"
    "(https://policies.google.com/privacy)\n"
)
_INTERNAL_HOST_DOMAINS = tuple(
    suffix.lstrip(".") for suffix in reversed(metrics._INTERNAL_HOST_SUFFIXES)
)
_GOOGLER_NOTICE = (
    f"You are identified as a Googler since your hostname ends with {_INTERNAL_HOST_DOMAINS[0]}\n"
    f"or {_INTERNAL_HOST_DOMAINS[1]}. Please use `ffx config analytics` to manage your analytics status. See\n"
    "`ffx config analytics --help` for more details.\n"
)


def _styled_metrics_status(enabled: int) -> str:
    """Match `style::echo --bold --green enabled` / `--red disabled` in tools/devshell/metrics."""
    if enabled == 1:
        return "\033[1;92menabled\033[0m"
    return "\033[1;91mdisabled\033[0m"


def _format_metrics_collected(fuchsia_dir: pathlib.Path) -> str:
    cfg_path = metrics._metrics_config_path(fuchsia_dir, os.environ)
    custom_cmds = " ".join(sorted(metrics._ALLOWS_CUSTOM_REPORTING))
    return (
        "When enabled, this tool creates a random unique user ID (UUID) for the Fuchsia\n"
        "repository and uses that to collect the following anonymized metrics of\n"
        "the session and user workflow in order to improve the user experience:\n"
        "\n"
        '1. For every "fx" invocation:\n'
        '   - The output of "uname -rs" (Kernel name and release)\n'
        "   - The version of the shell (bash or zsh)\n"
        '   - The name of the "fx" subcommand invoked (e.g. set, publish cache, etc.)\n'
        "   - Time taken to complete\n"
        "   - Exit status\n"
        "   - Whether ninja persistent mode is enabled\n"
        "   - Analytics UUID associated with other Fuchsia tools, such as ffx, zxdb, etc.\n"
        "\n"
        '2. For "fx set":\n'
        "   - The target name (product.board, e.g. core.x64)\n"
        "   - Packages added by --with or --with-base\n"
        "\n"
        f"3. Custom events for the subcommand(s): [{custom_cmds}]\n"
        "\n"
        "When metrics collection is disabled, any existing UUID is deleted, and a\n"
        "new UUID will be created if metrics is later re-enabled.\n"
        "\n"
        f"When enabled, the UUID and the status are stored in {cfg_path}\n"
        "\n"
    )


@common.builtin("metrics")
def run_metrics(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx metrics`."""
    del build_dir_override
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr

    if metrics.is_internal_user():
        err.write(_GOOGLER_NOTICE)
        return 1

    # Match `fx-standard-switches "$@"` in tools/devshell/metrics.
    expanded_args: list[str] = []
    idx = 0
    while idx < len(args):
        arg = args[idx]
        if arg in ("-h", "--help"):
            out.write(_METRICS_HELP)
            return 0
        if arg == "--":
            expanded_args.extend(args[idx:])
            break
        if arg.startswith("--") and "=" in arg:
            flag, val = arg.split("=", 1)
            expanded_args.extend((flag, val))
        else:
            expanded_args.append(arg)
        idx += 1

    if not expanded_args:
        out.write(_format_metrics_collected(fuchsia_dir))
        out.write(_METRICS_HELP)
        out.write("\nFor global options, try `fx help`.\n")
        return 1

    debug_logfile: str | None = None
    action: str | None = None
    pos = 0
    while pos < len(expanded_args):
        tok = expanded_args[pos]
        if tok == "--log":
            if pos + 1 >= len(expanded_args):
                common.fx_error("Invalid syntax", err)
                out.write(_METRICS_HELP)
                out.write("\nFor global options, try `fx help`.\n")
                return 1
            debug_logfile = expanded_args[pos + 1]
            pos += 2
            continue
        if tok in ("enable", "disable", "status"):
            action = tok
            pos += 1
            continue
        common.fx_error("Invalid syntax", err)
        out.write(_METRICS_HELP)
        out.write("\nFor global options, try `fx help`.\n")
        return 1

    cfg, config_ok = metrics.read_config(fuchsia_dir)
    metrics_enabled = cfg.enabled
    metrics_uuid = cfg.uuid

    if debug_logfile is not None and action != "enable":
        common.fx_error(
            "Invalid syntax, you can only specify --log when enabling metrics",
            err,
        )
        out.write(_METRICS_HELP)
        out.write("\nFor global options, try `fx help`.\n")
        return 1

    active_debug_logfile = (
        debug_logfile if debug_logfile is not None else cfg.debug_log_file
    )

    if action == "status":
        print(
            f"Collection of metrics is currently {_styled_metrics_status(metrics_enabled)} for {fuchsia_dir}",
            file=out,
        )
        if active_debug_logfile:
            print(
                f"Logging metrics collection for debugging purposes to {active_debug_logfile}",
                file=out,
            )
        print("To change it, run fx metrics <enable|disable>", file=out)
        if metrics_enabled == 1:
            print("", file=out)
            out.write(_format_metrics_collected(fuchsia_dir))
        return 0

    if action == "enable":
        if active_debug_logfile:
            print(
                f"Logging metrics collection for debugging purposes to {active_debug_logfile}",
                file=out,
            )
        out.write(_METRICS_PRIVACY_POLICY)
        if metrics_enabled == 1:
            print("Metrics collection is already enabled.", file=out)
            return 0
        next_uuid = metrics_uuid if metrics_uuid else str(uuid.uuid4())
        next_enabled = 1
        metrics.maybe_log(
            active_debug_logfile,
            ("Metrics collection enabled at user's request",),
        )
    elif action == "disable":
        if metrics_enabled == 0:
            if not config_ok:
                metrics.write_config(fuchsia_dir, metrics_enabled, metrics_uuid)
            print("Metrics collection is already disabled.", file=out)
            return 0
        next_uuid = ""
        next_enabled = 0
        metrics.maybe_log(
            active_debug_logfile,
            ("Metrics collection disabled at user's request",),
        )
    else:
        next_uuid = metrics_uuid
        next_enabled = metrics_enabled

    metrics.write_config(
        fuchsia_dir,
        next_enabled,
        next_uuid,
        debug_logfile if debug_logfile is not None else "",
    )
    print(
        f"Collection of metrics is now {_styled_metrics_status(next_enabled)} for {fuchsia_dir}",
        file=out,
    )
    return 0
