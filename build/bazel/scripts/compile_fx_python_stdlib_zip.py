#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Precompile a compact Python stdlib zip with deterministic hash-based .pyc files."""

import argparse
import os
import pathlib
import py_compile
import sys
import tempfile
import zipfile
from collections.abc import Sequence

_SKIPPED_TOP_DIRS = frozenset({"lib-dynload", "site-packages", "ensurepip"})
_FIXED_ZIP_DATE_TIME = (1980, 1, 1, 0, 0, 0)


def _should_skip_entry(filename: str) -> bool:
    if filename.endswith("/") or filename.endswith(".pyc"):
        return True
    parts = filename.split("/")
    if parts[0] in _SKIPPED_TOP_DIRS:
        return True
    return "__pycache__" in parts


def _make_zip_info(filename: str) -> zipfile.ZipInfo:
    info = zipfile.ZipInfo(filename, date_time=_FIXED_ZIP_DATE_TIME)
    info.compress_type = zipfile.ZIP_STORED
    return info


def compile_stdlib_zip(
    input_zip: pathlib.Path, output_zip: pathlib.Path
) -> None:
    """Repack `input_zip` with deterministic UNCHECKED_HASH `.pyc` bytecode.

    Strips directories that are never loadable via `zipimport` under `-S`
    (`lib-dynload`, `site-packages`, `ensurepip`) and precompiles every `.py`
    member using PEP 552 `UNCHECKED_HASH` bytecode while keeping the `.py`
    source alongside it for tracebacks and `inspect`.
    """
    output_zip.parent.mkdir(parents=True, exist_ok=True)
    with (
        zipfile.ZipFile(input_zip, "r") as zin,
        tempfile.TemporaryDirectory() as tmp_dir,
        zipfile.ZipFile(
            output_zip, "w", compression=zipfile.ZIP_STORED
        ) as zout,
    ):
        tmp_root = pathlib.Path(tmp_dir)
        entries = sorted(
            (
                info
                for info in zin.infolist()
                if not _should_skip_entry(info.filename)
            ),
            key=lambda info: info.filename,
        )
        for info in entries:
            filename = info.filename
            raw_bytes = zin.read(filename)
            if not filename.endswith(".py"):
                zout.writestr(_make_zip_info(filename), raw_bytes)
                continue

            src_path = tmp_root / "src.py"
            pyc_path = tmp_root / "out.pyc"
            src_path.write_bytes(raw_bytes)
            if pyc_path.exists():
                pyc_path.unlink()
            try:
                py_compile.compile(
                    str(src_path),
                    cfile=str(pyc_path),
                    dfile=filename,
                    doraise=True,
                    optimize=0,
                    invalidation_mode=py_compile.PycInvalidationMode.UNCHECKED_HASH,
                )
            except py_compile.PyCompileError:
                zout.writestr(_make_zip_info(filename), raw_bytes)
                continue

            # Write .pyc alongside .py; CPython's zipimport prefers .pyc while
            # retaining .py for traceback source lines and inspect.getsource().
            zout.writestr(_make_zip_info(f"{filename}c"), pyc_path.read_bytes())
            zout.writestr(_make_zip_info(filename), raw_bytes)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--input-zip",
        type=pathlib.Path,
        required=True,
        help="Path to the source compact Python stdlib zip.",
    )
    parser.add_argument(
        "--output-zip",
        type=pathlib.Path,
        required=True,
        help="Path to write the precompiled deterministic stdlib zip.",
    )
    args = parser.parse_args(argv)
    if not args.input_zip.is_file():
        print(
            f"ERROR: Missing input stdlib zip: {args.input_zip}",
            file=sys.stderr,
        )
        return 1
    tmp_out = args.output_zip.with_name(f"{args.output_zip.name}.tmp")
    compile_stdlib_zip(args.input_zip, tmp_out)
    os.replace(tmp_out, args.output_zip)
    return 0


if __name__ == "__main__":
    sys.exit(main())
