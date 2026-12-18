# Copyright 2022 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Rebase paths in package manifest to be relative to artifact_base_path."""

import argparse
import json
import os
import sys


def parse_args() -> argparse.Namespace:
    """Parses command-line arguments."""
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--package-manifest",
        help="original package manifest file",
        required=True,
    )
    parser.add_argument(
        "--updated-package-manifest",
        help="output package manifest file",
        required=True,
    )
    parser.add_argument(
        "--expected-package-name",
        help="if set, fail if the manifest's package.name does not match",
    )
    return parser.parse_args()


def rebase_package_manifest(
    package_manifest_path: str,
    updated_package_manifest_path: str,
    expected_package_name: str | None = None,
) -> None:
    """Rebases blob and subpackage paths relative to the output manifest."""
    with open(package_manifest_path) as f:
        package_manifest_json = json.load(f)

    if expected_package_name is not None:
        actual_package_name = package_manifest_json.get("package", {}).get(
            "name"
        )
        if actual_package_name != expected_package_name:
            raise ValueError(
                f"Package manifest {package_manifest_path} has package name "
                f"{actual_package_name!r}, expected "
                f"{expected_package_name!r}. `package_name` must match the "
                "name in the archive."
            )

    # Package manifests have an optional field `'blob_sources_relative'`, which
    # states whether or not the files referenced in the manifest are relative to
    # some working directory (with the value `working_dir`), or to the directory
    # that contains the package manifest (which is the value `file`). When we're
    # `file`, we will need to first make the paths relative to the manifest
    # directory, before we make it relative to the `file` path.
    blob_sources_relative = package_manifest_json.get(
        "blob_sources_relative", "working_dir"
    )

    # The output manifest contents will always be relative to the manifest.
    package_manifest_json["blob_sources_relative"] = "file"
    package_manifest_dir = os.path.dirname(package_manifest_path)
    updated_package_manifest_dir = os.path.dirname(
        updated_package_manifest_path
    )

    for blob in package_manifest_json["blobs"]:
        source_path = blob["source_path"]

        if blob_sources_relative == "file":
            source_path = os.path.join(package_manifest_dir, source_path)

        blob["source_path"] = os.path.relpath(
            source_path, updated_package_manifest_dir
        )

    try:
        subpackages = package_manifest_json["subpackages"]
    except KeyError:
        pass
    else:
        for subpackage in subpackages:
            manifest_path = subpackage["manifest_path"]

            if blob_sources_relative == "file":
                manifest_path = os.path.join(
                    package_manifest_dir, manifest_path
                )

            subpackage["manifest_path"] = os.path.relpath(
                manifest_path, updated_package_manifest_dir
            )

    with open(updated_package_manifest_path, "w") as f:
        json.dump(package_manifest_json, f, indent=2)


def main() -> None:
    args = parse_args()
    try:
        rebase_package_manifest(
            args.package_manifest,
            args.updated_package_manifest,
            expected_package_name=args.expected_package_name,
        )
    except ValueError as e:
        print(f"ERROR: {e}", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
