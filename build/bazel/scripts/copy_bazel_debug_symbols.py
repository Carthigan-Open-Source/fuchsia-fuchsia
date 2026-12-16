# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Copies debug symbols from bazel-out to the Ninja build directory's .build-id/."""

import argparse
import sys
import typing as T
from pathlib import Path

from build.api.debug_symbols import DebugSymbolsManifestParser
from build.bazel.scripts import bazel_action_utils, build_utils
from build.bazel.scripts.bazel_action_impl import (
    copy_debug_symbols_to_build_dir,
    merge_debug_symbol_manifests,
)


def _copy_from_bep_file(
    build_dir: Path, bep_file: Path, fuchsia_dir: Path | None
) -> int:
    """Copy debug symbols reported by generate_manifest in a BEP JSON file."""
    if not bep_file.exists() or bep_file.stat().st_size == 0:
        return 0

    bazel_paths = build_utils.BazelPaths.new(fuchsia_dir, build_dir)
    aspect_outputs = bazel_action_utils.parse_build_event_manifests(
        bep_file, bazel_paths.execroot
    )
    if not aspect_outputs.debug_symbol_manifest_paths:
        return 0

    debug_symbols_manifest, _ = merge_debug_symbol_manifests(
        aspect_outputs.debug_symbol_manifest_paths,
        bazel_execroot=bazel_paths.execroot,
        build_dir=build_dir,
        prebuilt_build_id_dir=bazel_paths.fuchsia_dir
        / "prebuilt"
        / ".build-id",
        time_profile=build_utils.TimeProfile(),
    )
    if debug_symbols_manifest:
        copy_debug_symbols_to_build_dir(build_dir, debug_symbols_manifest)
    return 0


def _copy_from_test_manifests(build_dir: Path) -> int:
    """Fallback to tests.json manifests when no BEP file is available."""
    manifest_files = [
        # LINT.IfChange(bazel_host_tests_debug_symbols_json)
        build_dir / "bazel_host_tests.debug_symbols.json",
        # LINT.ThenChange(//build/bazel/scripts/bazel_tests_utils.py:bazel_host_tests_debug_symbols_json)
        # LINT.IfChange(bazel_device_tests_debug_symbols_json)
        build_dir / "bazel_device_tests.debug_symbols.json",
        # LINT.ThenChange(//build/bazel/scripts/bazel_tests_utils.py:bazel_device_tests_debug_symbols_json)
    ]
    existing_manifests = [f for f in manifest_files if f.exists()]
    if not existing_manifests:
        print("Manifest file not found", file=sys.stderr)
        return 1

    manifest_parser = DebugSymbolsManifestParser(build_dir)
    manifest_parser.enable_build_id_resolution()
    for manifest_file in existing_manifests:
        try:
            manifest_parser.parse_manifest_file(manifest_file)
        except Exception as e:
            print(
                f"Error parsing debug symbols manifest file {manifest_file}: {e}",
                file=sys.stderr,
            )
            return 1

    if not manifest_parser.entries:
        return 0

    copy_debug_symbols_to_build_dir(build_dir, manifest_parser.entries)
    return 0


def main(argv: T.Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Copy debug symbols from bazel-out to the Ninja build directory's .build-id/"
    )
    parser.add_argument(
        "--bep-file",
        type=Path,
        help="Optional Bazel Build Event Protocol JSON file emitted with --aspects=//build/bazel/debug_symbols:aspects.bzl%%generate_manifest.",
    )
    parser.add_argument(
        "--fuchsia-dir",
        type=Path,
        help="Optional path to the Fuchsia source checkout directory (auto-detected when omitted).",
    )
    parser.add_argument("build_dir", type=Path, help="The build directory.")
    args = parser.parse_args(argv)
    build_dir = args.build_dir.resolve()
    if args.bep_file is not None:
        return _copy_from_bep_file(build_dir, args.bep_file, args.fuchsia_dir)
    return _copy_from_test_manifests(build_dir)


if __name__ == "__main__":
    sys.exit(main())
