#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""CLI entrypoint for `fint build`.

Delegates build-wrapper logic to build_lib.py. Protobuf-backed modules are
imported lazily inside main() after argument parsing to avoid protobuf wheel
startup overhead on `--help` and invalid invocations.
"""

import argparse
import os
import pathlib
import sys
from collections.abc import Mapping, Sequence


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


def _main_arg_parser() -> argparse.ArgumentParser:
    """Constructs and returns the command line argument parser."""
    parser = argparse.ArgumentParser(
        description="Python-based fint build command wrapper"
    )
    parser.add_argument(
        "--static",
        required=False,
        default=None,
        type=pathlib.Path,
        help="Path to static spec",
    )
    parser.add_argument(
        "--context",
        required=False,
        default=None,
        type=pathlib.Path,
        help="Path to context spec. If omitted, it will be automatically generated.",
    )
    parser.add_argument(
        "--build-dir",
        required=False,
        default=None,
        type=pathlib.Path,
        help="Path to build directory. If omitted, inferred from --context or active build config.",
    )
    parser.add_argument(
        "--print-artifact-dir",
        action="store_true",
        help="Print the resolved artifact directory from the context spec and exit.",
    )
    parser.add_argument(
        "--print-job-count",
        action="store_true",
        help="Print the resolved job_count from the context spec and exit.",
    )
    parser.add_argument(
        "--ingest-build-metadata",
        type=pathlib.Path,
        default=None,
        help=(
            "Path to output_metadata.json. Ingests active process timeout "
            "diagnostics and the failure summary into build_artifacts.json."
        ),
    )
    parser.add_argument(
        "--use-failure-summary",
        type=pathlib.Path,
        default=None,
        help="Path to a text file containing the failure summary to record in build_artifacts.json if the build fails.",
    )
    parser.add_argument(
        "--verbose",
        "-v",
        action="store_true",
        help="Enable verbose output logging.",
    )
    parser.add_argument(
        "--mode",
        choices=["ninja", "bazel"],
        default="ninja",
        help="Build system wrapper mode (ninja or bazel). Default is ninja.",
    )
    parser.add_argument(
        "--ninja-action-metrics-output",
        dest="ninja_action_metrics_output",
        type=pathlib.Path,
        default=None,
        help="Path where Ninja should write its action metrics (ninja_action_metrics.json).",
    )
    parser.add_argument(
        "wrapped_cmd",
        nargs="*",
        default=None,
        help="The wrapped command to execute (optionally after '--')",
    )
    return parser


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    """Run the `fint build` CLI and return the process exit code.

    Args:
        argv: Command-line arguments excluding the program name.
        env: Process environment mapping forwarded to the build command.

    Returns:
        Process exit code (0 on success, non-zero on error/failure).
    """
    parser = _main_arg_parser()
    args = parser.parse_args(argv)

    # Defer importing build_lib until after argument parsing: zipimporting the
    # vendored protobuf wheel adds ~250 ms even with a warm pycache.
    _ensure_repo_root_on_sys_path()
    from tools.integration.fint import build_lib

    if not (build_lib.fuchsia_root / ".jiri_manifest").exists():
        build_lib.msg(
            f"INTERNAL ERROR: Could not find valid Fuchsia root: {build_lib.fuchsia_root}",
            file=sys.stderr,
        )
        return 1

    if args.print_artifact_dir:
        if not args.context:
            build_lib.msg(
                "Error: --context is required with --print-artifact-dir",
                file=sys.stderr,
            )
            return 1
        context_spec = build_lib.load_context_spec(args.context)
        if context_spec.artifact_dir:
            print(context_spec.artifact_dir)
        return 0

    if args.print_job_count:
        if not args.context:
            build_lib.msg(
                "Error: --context is required with --print-job-count",
                file=sys.stderr,
            )
            return 1
        context_spec = build_lib.load_context_spec(args.context)
        print(context_spec.job_count)
        return 0

    if args.ingest_build_metadata:
        if not args.context:
            build_lib.msg(
                "Error: --context is required with --ingest-build-metadata",
                file=sys.stderr,
            )
            return 1
        return build_lib.ingest_build_metadata(
            args.context, args.ingest_build_metadata, verbose=args.verbose
        )

    is_static_valid = args.static and str(args.static) not in (".", "")
    required_build_args = [
        (is_static_valid, "the following arguments are required: --static"),
        (args.wrapped_cmd, "wrapped_cmd is required for build execution"),
    ]
    for val, err_msg in required_build_args:
        if not val:
            build_lib.msg(f"Error: {err_msg}", file=sys.stderr)
            return 2

    return build_lib.run_build(
        static_path=args.static,
        context_path=args.context,
        build_dir=args.build_dir,
        mode=args.mode,
        wrapped_cmd=args.wrapped_cmd,
        env=env,
        verbose=args.verbose,
        use_failure_summary=args.use_failure_summary,
        ninja_action_metrics_output=args.ninja_action_metrics_output,
    )


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
