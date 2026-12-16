#!/usr/bin/env python3
# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Create a zip archive. Used as a portable alternative to the host `zip` tool."""

import argparse
import os
import posixpath
import sys
import zipfile

_DEFAULT_COMPRESSION_LEVEL = 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_file", help="Output file path.")
    parser.add_argument(
        "source_dir",
        help="Source directory. All files in it will be added to the archive.",
    )
    parser.add_argument(
        "--compression-level",
        help=f"Compression level, default is {_DEFAULT_COMPRESSION_LEVEL}",
    )
    parser.add_argument(
        "--extra-source-dir",
        action="append",
        default=[],
        help=(
            "Additional source directory whose contents will be added to the "
            "archive, optionally formatted as DEST_PREFIX=SRC_DIR."
        ),
    )
    parser.add_argument(
        "--extra-source-file",
        action="append",
        default=[],
        help=(
            "Additional source file to add to the archive, optionally "
            "formatted as DEST_PATH=SRC_FILE."
        ),
    )

    args = parser.parse_args()

    # Get compression level.
    compression_level = _DEFAULT_COMPRESSION_LEVEL
    if args.compression_level:
        try:
            compression_level = int(args.compression_level)
        except ValueError:
            compression_level = -1
        if compression_level < 0 or compression_level > 9:
            parser.error(
                f"Invalid compression level {args.compression_level}, valid values are 0 to 9!"
            )

    def _split_spec(spec: str) -> tuple[str, str]:
        if not os.path.exists(spec) and "=" in spec:
            dest, _, src = spec.partition("=")
            stripped = dest.strip("/")
            if not stripped:
                return ("", src)
            norm_dest = posixpath.normpath(stripped)
            if norm_dest == "..":
                parser.error(f"Invalid archive destination path: {dest!r}")
            if norm_dest.startswith("../"):
                parser.error(f"Invalid archive destination path: {dest!r}")
            return ("" if norm_dest == "." else norm_dest, src)
        return ("", spec)

    dir_specs = [("", args.source_dir)] + [
        _split_spec(spec) for spec in args.extra_source_dir
    ]

    # Map normalized archive entry path -> source file path.
    source_files: dict[str, str] = {}

    def _add_source_file(dst_file: str, src_file: str) -> None:
        if dst_file in source_files:
            parser.error(
                f"Duplicate archive entry {dst_file!r}: "
                f"{source_files[dst_file]} vs {src_file}"
            )
        source_files[dst_file] = src_file

    for dest_prefix, src_dir in dir_specs:
        if not os.path.isdir(src_dir):
            parser.error(f"Source directory does not exist: {src_dir}")
        for root, dirs, files in os.walk(src_dir):
            # Exclude metadata and cache directories for determinism and size.
            dirs[:] = sorted(
                d for d in dirs if d not in (".git", "__pycache__")
            )
            for fname in files:
                if fname.endswith(".pyc"):
                    continue
                src_file = os.path.join(root, fname)
                rel_path = os.path.relpath(src_file, src_dir).replace(
                    os.sep, "/"
                )
                dst_file = (
                    f"{dest_prefix}/{rel_path}" if dest_prefix else rel_path
                )
                _add_source_file(dst_file, src_file)

    for spec in args.extra_source_file:
        dest_path, src_file = _split_spec(spec)
        if not os.path.isfile(src_file):
            parser.error(f"Source file does not exist: {src_file}")
        dst_file = dest_path or os.path.basename(src_file)
        _add_source_file(dst_file, src_file)

    zip_compression = (
        zipfile.ZIP_STORED if compression_level == 0 else zipfile.ZIP_DEFLATED
    )
    with zipfile.ZipFile(
        args.output_file,
        mode="w",
        compression=zip_compression,
        compresslevel=compression_level,
    ) as zip_out:
        for dst_file, src_file in sorted(source_files.items()):
            # Create zip entry with fixed mtime. The ZipInfo() constructor
            # uses 1980-1-1 0:0;0 by default.
            dst_entry = zipfile.ZipInfo(dst_file)

            with open(src_file, "rb") as f:
                src_data = f.read()

            zip_out.writestr(dst_entry, src_data)

    return 0


if __name__ == "__main__":
    sys.exit(main())
