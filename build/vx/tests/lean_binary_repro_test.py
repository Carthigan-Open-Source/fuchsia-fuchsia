# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Verifies that `lean_binary` outputs do not embed host/execroot header paths."""

import argparse
import os
import pathlib
from collections.abc import Sequence

_LEAN_HEADER_SUFFIX = b"include/lean/lean.h"


def _extract_matching_c_strings(data: bytes, needle: bytes) -> Sequence[bytes]:
    matches = []
    search_from = 0
    while (idx := data.find(needle, search_from)) != -1:
        start = data.rfind(b"\x00", 0, idx) + 1
        end = data.find(b"\x00", idx)
        if end == -1:
            end = len(data)
        matches.append(data[start:end])
        search_from = end + 1
    return tuple(matches)


def _resolve_runfile(rel_path: str) -> pathlib.Path:
    direct = pathlib.Path(rel_path)
    if direct.exists():
        return direct
    if (runfiles_dir := os.environ.get("RUNFILES_DIR")) is not None:
        candidate = pathlib.Path(runfiles_dir) / "_main" / rel_path
        if candidate.exists():
            return candidate
    raise FileNotFoundError(
        f"Could not locate {rel_path!r} directly or under RUNFILES_DIR"
    )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--binary",
        required=True,
        help="Runfiles-relative path to a compiled `lean_binary` executable.",
    )
    parsed = parser.parse_args()

    binary_path = _resolve_runfile(parsed.binary)
    binary_bytes = binary_path.read_bytes()
    header_paths = _extract_matching_c_strings(
        binary_bytes, _LEAN_HEADER_SUFFIX
    )
    if not header_paths:
        raise AssertionError(
            f"Expected at least one embedded {_LEAN_HEADER_SUFFIX!r} path in "
            f"{binary_path} so prefix-map remapping is exercised."
        )

    for raw_path in header_paths:
        decoded = raw_path.decode("utf-8", errors="replace")
        if raw_path.startswith(b"/"):
            raise AssertionError(
                f"Embedded Lean header path must be relative, got absolute "
                f"path {decoded!r} in {binary_path}"
            )
        if b"execroot" in raw_path:
            raise AssertionError(
                f"Embedded Lean header path must not contain execroot, got "
                f"{decoded!r} in {binary_path}"
            )

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
