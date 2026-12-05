#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""CLI entry point for standalone static Lean 4 forbidden-construct audits."""

import argparse
import pathlib
import sys
from collections.abc import Sequence

import lean_source_audit


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Static Lean 4 forbidden-construct auditor."
    )
    parser.add_argument(
        "--spec-file",
        action="append",
        dest="spec_files",
        default=None,
        metavar="PATH",
    )
    parser.add_argument(
        "--proof-file",
        action="append",
        dest="proof_files",
        default=None,
        metavar="PATH",
    )
    args = parser.parse_args(argv)
    if not args.spec_files and not args.proof_files:
        parser.error("At least one --spec-file or --proof-file is required.")
    return args


def _resolve_input_path(raw_path: str) -> pathlib.Path:
    """Resolves a workspace or Bazel runfiles path without dereferencing symlinks."""
    return lean_source_audit.resolve_runfiles_path(
        raw_path,
        script_file=__file__,
        runfiles_dir_name="lean_source_audit_cli",
    )


def _resolve_entries(
    raw_paths: Sequence[str],
) -> list[tuple[str, pathlib.Path]]:
    entries: list[tuple[str, pathlib.Path]] = []
    for raw in raw_paths:
        resolved = _resolve_input_path(raw)
        if not resolved.is_file():
            raise ValueError(
                f"Required Lean input file does not exist: {resolved}"
            )
        entries.append((raw, resolved))
    return entries


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    raw_spec_files: list[str] = args.spec_files or []
    raw_proof_files: list[str] = args.proof_files or []

    spec_entries = _resolve_entries(raw_spec_files)
    proof_entries = _resolve_entries(raw_proof_files)

    lean_source_audit.check_lean_files(
        spec_files=spec_entries,
        proof_files=proof_entries,
        allow_sorry=False,
    )
    print(
        f"Lean source audit passed ({len(spec_entries)} spec, "
        f"{len(proof_entries)} proof files)."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
