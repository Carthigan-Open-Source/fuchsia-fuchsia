#!/usr/bin/env fuchsia-vendored-python

# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# This script gets an estimate for the time of the most recent commit from the
# integration repo. This is used at runtime as a known-good lower bound on what
# the current time is for cases in which the clock hasn't yet been updated from
# the network.
#
# We do this by taking the CommitDate of the most recent commit from the
# integration repo. Unlike commits in other repositories, the commits in the
# integration repo are always created by server infrastructure, and thus their
# CommitDate fields are more reliable. This is critical since a backstop time
# which is erroneously in the future could break many applications.
#
# The commit date is then truncated to midnight UTC as the extra granularity
# is not needed for the kernel backstop time and because it causes extra work
# on infra builders.

import argparse
import json
import os
import sys
from datetime import datetime, timezone

_SCRIPT_DIR = os.path.dirname(__file__)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Tool for extracting the latest commit date and hash from integration.git"
    )
    parser.add_argument(
        "--build-info-json",
        help="Path to build_info_config.json containing integration commit hash and stamp.",
    )
    parser.add_argument(
        "--input-hash-file",
        help="Path to input commit hash file.",
    )
    parser.add_argument(
        "--input-stamp-file",
        help="Path to input commit stamp file.",
    )
    parser.add_argument(
        "--timestamp-file", help="path to write the unix-style timestamp to"
    )
    parser.add_argument(
        "--date-file", help="path to write the human-readable date string to"
    )
    parser.add_argument(
        "--commit-hash-file", help="path to write the commit hash itself to"
    )
    parser.add_argument(
        "--truncate",
        action="store_true",
        help="truncate the date to midnight UTC and use a fake commit hash",
    )

    args = parser.parse_args()

    if args.build_info_json is not None:
        if (
            args.input_hash_file is not None
            or args.input_stamp_file is not None
        ):
            parser.error(
                "--build-info-json cannot be combined with --input-hash-file or --input-stamp-file"
            )
        # LINT.IfChange(build_info_config_json)
        with open(args.build_info_json) as f:
            build_info = json.load(f)
        latest_commit_hash = str(build_info["integration_commit_hash"]).strip()
        latest_commit_date_unix = str(
            build_info["integration_commit_stamp"]
        ).strip()
        # LINT.ThenChange(//build/regenerator.py:build_info_config_json)
        if not latest_commit_hash:
            raise ValueError(
                f"integration_commit_hash is empty in {args.build_info_json}!"
            )
        if not latest_commit_date_unix:
            raise ValueError(
                f"integration_commit_stamp is empty in {args.build_info_json}!"
            )
    else:
        if args.input_hash_file is None or args.input_stamp_file is None:
            parser.error(
                "Either --build-info-json or both --input-hash-file and --input-stamp-file are required"
            )
        with open(args.input_hash_file) as f:
            latest_commit_hash = f.read().strip()
        if not latest_commit_hash:
            raise ValueError(
                f"Input hash file is empty!: {args.input_hash_file}"
            )

        with open(args.input_stamp_file) as f:
            latest_commit_date_unix = f.read().strip()
        if not latest_commit_date_unix:
            raise ValueError(
                f"Input stamp file is empty!: {args.input_stamp_file}"
            )

    latest_commit_date = datetime.fromtimestamp(
        int(latest_commit_date_unix), timezone.utc
    )

    # Truncate the date if asked to do so, and replace the hash with one synthesized from the date
    if args.truncate:
        latest_commit_date = latest_commit_date.replace(
            hour=0, minute=0, second=0, microsecond=0
        )
        latest_commit_hash = f"{int(latest_commit_date.timestamp())}fedcba9876543210fedcba98765432"

    write_file_if_changed(
        args.timestamp_file, str(int(latest_commit_date.timestamp()))
    )
    write_file_if_changed(args.date_file, latest_commit_date.isoformat())
    write_file_if_changed(args.commit_hash_file, latest_commit_hash)

    return 0


def write_file_if_changed(path: str, contents: str) -> None:
    if path:
        if contents_changed(path, contents):
            with open(path, "w") as file:
                file.write(contents)


def contents_changed(path: str, contents: str) -> bool:
    try:
        with open(path, "r") as file:
            existing_contents = file.read()
            return existing_contents != contents
    except Exception:
        pass
    return True


if __name__ == "__main__":
    sys.exit(main())
