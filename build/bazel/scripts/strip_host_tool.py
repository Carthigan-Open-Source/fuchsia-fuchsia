#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Strips debug symbols from an ELF host tool binary, copying non-ELF inputs as-is."""

import argparse
import errno
import os
import shutil
import stat
import subprocess
import sys
from collections.abc import Sequence
from pathlib import Path

_ELF_MAGIC = b"\x7fELF"


def is_elf(path: Path) -> bool:
    """Returns True if `path` starts with the ELF magic header."""
    with path.open("rb") as f:
        return f.read(len(_ELF_MAGIC)) == _ELF_MAGIC


def _remove_if_exists(path: Path) -> None:
    if os.path.lexists(path):
        path.unlink()


def _make_writable(path: Path) -> None:
    mode = path.stat().st_mode
    if mode & stat.S_IWUSR == 0:
        path.chmod(mode | stat.S_IWUSR)


def _link_or_copy(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    _remove_if_exists(dst)
    try:
        os.link(src, dst)
    except OSError as e:
        if e.errno != errno.EXDEV:
            raise
        shutil.copy2(src, dst)
        _make_writable(dst)


def strip_host_tool(
    objcopy: Path, input_path: Path, output_paths: Sequence[Path]
) -> None:
    """Strips `input_path` into `output_paths` if it is an ELF binary, else copies it."""
    if not output_paths:
        raise ValueError("At least one output path is required.")

    first_output = output_paths[0]
    first_output.parent.mkdir(parents=True, exist_ok=True)
    _remove_if_exists(first_output)

    if is_elf(input_path):
        # Workaround for https://github.com/bazel-contrib/rules_python/issues/3518:
        # avoid leaking Python runfiles environment variables to child tools.
        env = dict(os.environ)
        env.pop("RUNFILES_DIR", None)
        env.pop("RUNFILES_MANIFEST_FILE", None)
        subprocess.check_call(
            [str(objcopy), "--strip-all", str(input_path), str(first_output)],
            env=env,
        )
        _make_writable(first_output)
    else:
        shutil.copy2(input_path, first_output)
        _make_writable(first_output)

    first_norm = os.path.normpath(first_output)
    for extra_output in output_paths[1:]:
        if os.path.normpath(extra_output) != first_norm:
            _link_or_copy(first_output, extra_output)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--objcopy",
        type=Path,
        required=True,
        help="Path to llvm-objcopy.",
    )
    parser.add_argument(
        "--input",
        type=Path,
        required=True,
        help="Input unstripped host tool path.",
    )
    parser.add_argument(
        "--output",
        type=Path,
        action="append",
        required=True,
        help="Output path for the stripped host tool (may be repeated).",
    )
    args = parser.parse_args(argv)

    strip_host_tool(args.objcopy, args.input, args.output)
    return 0


if __name__ == "__main__":
    sys.exit(main())
