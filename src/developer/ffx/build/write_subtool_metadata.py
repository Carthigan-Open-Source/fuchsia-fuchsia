#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Writes FHO v0 subtool metadata JSON with build_version from //build/info."""

import argparse
import json
import sys
from pathlib import Path


def build_metadata(
    name: str,
    description: str,
    build_version: str | None,
) -> dict[str, object]:
    """Constructs the FHO v0 metadata dictionary for a subtool."""
    metadata: dict[str, object] = {
        "name": name,
        "description": description,
        "requires_fho": 0,
        "fho_details": {
            "version": 0,
        },
    }
    if build_version:
        metadata["build_version"] = build_version
    return metadata


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """Parses command-line arguments."""
    parser = argparse.ArgumentParser(
        description="Write FHO v0 subtool metadata JSON."
    )
    parser.add_argument(
        "--name",
        required=True,
        help="Subcommand name recorded in the metadata JSON.",
    )
    parser.add_argument(
        "--description",
        required=True,
        help="One-line subcommand description recorded in the metadata JSON.",
    )
    parser.add_argument(
        "--version-file",
        required=True,
        type=Path,
        help="Path to the //build/info version file.",
    )
    parser.add_argument(
        "--output",
        required=True,
        type=Path,
        help="Output path for the emitted metadata JSON.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    """Entry point."""
    args = parse_args(argv)
    version = args.version_file.read_text(encoding="utf-8").strip() or None
    metadata = build_metadata(args.name, args.description, version)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(
        json.dumps(metadata, indent=2) + "\n", encoding="utf-8"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
