#!/usr/bin/env fuchsia-vendored-python
# Copyright 2018 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import pathlib
import sys
from collections.abc import Sequence

try:
    import file_utils
except ImportError:
    # When invoked directly by a GN action() without PYTHONPATH, resolve
    # //build/python/modules relative to this script.
    sys.path.append(
        str(pathlib.Path(__file__).resolve().parents[1] / "python" / "modules")
    )
    import file_utils


def main(argv: Sequence[str] | None = None) -> None:
    parser = argparse.ArgumentParser(
        description="Generate response file for FIDL frontend. "
        "Arguments not mentioned here are forwarded as is to fidlc."
    )
    parser.add_argument(
        "--out-response-file",
        help="The path for for the response file to generate",
        type=pathlib.Path,
        required=True,
    )
    parser.add_argument(
        "--out-libraries",
        help="The path for for the libraries file to generate",
        type=pathlib.Path,
        required=True,
    )
    parser.add_argument(
        "--sources", help="List of FIDL source files", nargs="+", required=True
    )
    parser.add_argument(
        "--dep-libraries", help="List of dependent libraries", nargs="*"
    )
    args, args_to_forward = parser.parse_known_args(argv)

    # Each line contains a library's source files separated by spaces.
    # We use a dict instead of a set to maintain insertion order.
    dep_lines: dict[str, bool] = {}
    for path in args.dep_libraries or []:
        with open(path) as f:
            for line in f:
                dep_lines[line.rstrip()] = True
    libraries = list(dep_lines)
    libraries.append(" ".join(sorted(args.sources)))

    file_utils.write_file_if_changed(
        args.out_libraries, "\n".join(libraries) + "\n"
    )

    fidlc_args = args_to_forward + ["--files " + line for line in libraries]
    file_utils.write_file_if_changed(
        args.out_response_file, " ".join(fidlc_args) + "\n"
    )


if __name__ == "__main__":
    main()
