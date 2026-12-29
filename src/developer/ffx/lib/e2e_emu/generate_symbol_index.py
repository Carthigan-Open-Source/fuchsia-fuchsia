#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Generates a Bazel runtime .build-id directory and symbol-index.json."""

import argparse
import collections.abc
import json
import os
import pathlib
import shutil
import sys

from build.api.debug_symbols import extract_gnu_build_id


def stage_build_ids(
    binaries: collections.abc.Sequence[pathlib.Path],
    build_id_dir: pathlib.Path,
) -> int:
    """Populate `build_id_dir/<xx>/<yyyy>.debug` from `binaries`."""
    build_id_dir.mkdir(parents=True, exist_ok=True)
    count = 0
    for binary in binaries:
        if not binary.is_file():
            continue
        build_id = extract_gnu_build_id(binary)
        if len(build_id) <= 2:
            continue
        dest = build_id_dir / build_id[:2] / f"{build_id[2:]}.debug"
        dest.parent.mkdir(parents=True, exist_ok=True)
        if dest.exists():
            continue
        try:
            os.link(binary, dest)
        except OSError:
            shutil.copy2(binary, dest)
        count += 1
    return count


def write_symbol_index(
    output_json: pathlib.Path,
    build_id_dirs: collections.abc.Sequence[str],
) -> None:
    """Write symbol-index.json with `build_id_dirs` and gs:// debuginfod."""
    contents = {
        "build_id_dirs": [{"path": p} for p in build_id_dirs],
        "debuginfod": [
            {"url": "gs://fuchsia-artifacts/"},
            {"url": "gs://fuchsia-public-artifacts-release/"},
        ],
    }
    output_json.parent.mkdir(parents=True, exist_ok=True)
    output_json.write_text(json.dumps(contents, indent=2) + "\n")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output-json",
        type=pathlib.Path,
        required=True,
        help="Path to write symbol-index.json.",
    )
    parser.add_argument(
        "--output-build-id-dir",
        type=pathlib.Path,
        required=True,
        help="Path to populate .build-id/<xx>/<yyyy>.debug.",
    )
    parser.add_argument(
        "--build-id-dir-entry",
        action="append",
        default=[],
        help="Relative build_id_dirs entry to include in symbol-index.json.",
    )
    parser.add_argument(
        "--binary",
        action="append",
        default=[],
        type=pathlib.Path,
        help="Unstripped ELF binary to index.",
    )
    args = parser.parse_args()

    stage_build_ids(args.binary, args.output_build_id_dir)
    write_symbol_index(args.output_json, args.build_id_dir_entry)
    return 0


if __name__ == "__main__":
    sys.exit(main())
