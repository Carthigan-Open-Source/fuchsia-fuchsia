#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Merges several BootFS files packages into a single Fuchsia package.

TRANSITIONAL: Used by `merge_bootfs_files_packages()` while `bootfs_test()`
targets are migrated from GN to Bazel. See
//build/bazel/rules/packages/merge_bootfs_files_packages.bzl.

Assembly's `bootfs_files_from_package()` installs every non-`meta/` blob of a
BootFS files package into BootFS, at its path without any `bootfs/` prefix, so
only those blobs are merged, and their BootFS destinations are compared. Blobs
with the same destination and merkle (e.g. shared runtime libraries such as
`lib/libfdio.so`) are deduplicated, keeping the first package's copy, while
blobs with the same destination and different merkles are an error, since
Assembly would reject them as well.
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile
import typing as T
from collections.abc import Sequence
from pathlib import Path


class MergeError(Exception):
    """An error caused by incompatible input packages."""


def _blob_source_path(manifest_path: Path, manifest: T.Any, source: str) -> str:
    """Returns the blob source path relative to the current directory."""
    if manifest.get("blob_sources_relative") == "file":
        return os.path.normpath(os.path.join(manifest_path.parent, source))
    return os.path.normpath(source)


def _bootfs_destination(path: str) -> str:
    """Returns the BootFS destination of a package blob, like Assembly does."""
    return path.removeprefix("bootfs/")


def merge_bootfs_blobs(manifest_paths: Sequence[Path]) -> dict[str, str]:
    """Returns the merged BootFS blobs of the given package manifests.

    Args:
        manifest_paths: Paths to `package_manifest.json` files.

    Returns:
        A dict mapping each blob's path in the package to its source path,
        relative to the current directory.

    Raises:
        MergeError: If two packages install different files at the same BootFS
            destination, or if a package has subpackages or delivery blobs.
    """
    # Maps each BootFS destination to the blob's (path, merkle, source,
    # manifest).
    merged: dict[str, tuple[str, str, str, Path]] = {}
    for manifest_path in manifest_paths:
        manifest = json.loads(manifest_path.read_text())
        if manifest.get("subpackages"):
            raise MergeError(
                f"{manifest_path}: BootFS files packages cannot have subpackages."
            )
        if manifest.get("delivery_blob_type") is not None:
            raise MergeError(
                f"{manifest_path}: Delivery blob manifests are not supported."
            )
        for blob in manifest.get("blobs", []):
            path = blob["path"]
            if path == "meta/" or path.startswith("meta/"):
                continue
            merkle = blob["merkle"]
            source = _blob_source_path(
                manifest_path, manifest, blob["source_path"]
            )
            destination = _bootfs_destination(path)
            previous = merged.get(destination)
            if previous is None:
                merged[destination] = (path, merkle, source, manifest_path)
            elif previous[1] != merkle:
                raise MergeError(
                    f"Different files are installed at BootFS path '{destination}':\n"
                    f"  {previous[2]} (merkle {previous[1]}) from {previous[3]}\n"
                    f"  {source} (merkle {merkle}) from {manifest_path}"
                )
    return {path: source for _, (path, _, source, _) in sorted(merged.items())}


def main(argv: Sequence[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--package-manifest",
        type=Path,
        action="append",
        required=True,
        help="A `package_manifest.json` of an input package. Repeatable.",
    )
    parser.add_argument(
        "--package-name",
        required=True,
        help="The name of the merged package.",
    )
    parser.add_argument(
        "--package-tool",
        required=True,
        help="Path to the `package-tool` executable.",
    )
    parser.add_argument(
        "--api-level",
        required=True,
        help="The API level to build the merged package for.",
    )
    parser.add_argument(
        "--output-dir",
        required=True,
        help="Directory for the merged `package_manifest.json` and `meta.far`.",
    )
    args = parser.parse_args(argv)

    try:
        blobs = merge_bootfs_blobs(args.package_manifest)
    except MergeError as e:
        print(f"ERROR: {e}", file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory() as tmp_dir:
        meta_package = Path(tmp_dir) / "meta_package"
        meta_package.write_text(
            json.dumps({"name": args.package_name, "version": "0"})
        )
        creation_manifest = Path(tmp_dir) / "creation_manifest"
        creation_manifest.write_text(
            "".join(
                f"{dest}={src}\n"
                for dest, src in [("meta/package", str(meta_package))]
                + list(blobs.items())
            )
        )
        cmd = [
            args.package_tool,
            "package",
            "build",
            str(creation_manifest),
            "-o",
            args.output_dir,
            "--published-name",
            args.package_name,
            "--api-level",
            args.api_level,
        ]
        return subprocess.run(cmd).returncode


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
