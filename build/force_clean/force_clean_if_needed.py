#!/usr/bin/env fuchsia-vendored-python
# Copyright 2022 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""
Process build "force clean fences". If it detects that the build should be clobbered,
it will run `gn clean`.

A fence is crossed when a machine checks out a different revision and
there is a diff between $BUILD_DIR/.force_clean_fences and the content of the
build_fences.txt files or outputs of the get_fences.py script if they exist in
this repository or under vendor/*/build/force_clean/.
"""

# NOTE: Do not import pathlib, as this script must be kept as fast as possible.
import argparse
import os
import subprocess
import sys
from collections.abc import Mapping, Sequence


def read_build_fences_file(path: str) -> str:
    """Read a build_fences.txt file and remove empty and comment lines from it."""
    result = ""
    with open(path) as f:
        for line in f:
            line = line.strip()
            if not line or line[0] == "#":
                continue
            result += line
            result += "\n"
    return result


def force_clean_if_needed(
    gn_bin: str,
    checkout_dir: str,
    build_dir: str,
    output_status: str | None = None,
    verbose: bool = False,
    cwd: str | None = None,
    env: Mapping[str, str] | None = None,
) -> str:
    """Process build force-clean fences and run `gn clean` if needed.

    Returns 'clean: <msg>' if a clean was performed, or 'ok: <msg>' otherwise.
    """

    def _log(msg: str) -> None:
        if verbose:
            print(msg)

    # check that inputs are valid
    if not os.path.isfile(gn_bin):
        raise RuntimeError(f"{gn_bin} is not a file")
    if not os.path.isdir(checkout_dir):
        raise RuntimeError(f"{checkout_dir} is not a directory")
    if not os.path.isdir(build_dir):
        raise RuntimeError(f"{build_dir} is not a directory")

    # Find the main build_fences.txt file and get_fences.py script and all those under vendor/*/
    all_fences_scripts = []
    all_fences_files = []
    subdirs = [checkout_dir]
    vendor_dir = os.path.join(checkout_dir, "vendor")
    if os.path.exists(vendor_dir):
        subdirs.extend(os.listdir(vendor_dir))
    for subdir in subdirs:
        script_path = os.path.join(
            subdir, "build", "force_clean", "get_fences.py"
        )
        if os.path.exists(script_path):
            all_fences_scripts.append(script_path)
        file_path = os.path.join(
            subdir, "build", "force_clean", "build_fences.txt"
        )
        if os.path.exists(file_path):
            all_fences_files.append(file_path)

    current_fences: list[str] = []

    # read fences file directly.
    for path in sorted(all_fences_files):
        current_fences += [read_build_fences_file(path)]

    # execute fences scripts using the same interpreter as us
    for script in sorted(all_fences_scripts):
        _log(f"generating clean-build fences from {script}")
        current_fences.append(
            subprocess.run(
                [sys.executable, "-S", script],
                stdout=subprocess.PIPE,
                text=True,
                check=True,
                cwd=cwd,
                env=env,
            ).stdout
        )

    current_fences_str = "\n".join(current_fences)

    existing_fences = None
    existing_fences_path = os.path.join(build_dir, ".force_clean_fences")
    if os.path.exists(existing_fences_path):
        _log("reading existing build dir's force-clean fences")
        with open(existing_fences_path) as f:
            existing_fences = f.read()

    def _write_fences() -> None:
        _log(
            f"writing new fences:\n=============\n{current_fences_str}\n============="
        )
        with open(existing_fences_path, "w") as f:
            f.write(current_fences_str)

    # clobber if needed
    if existing_fences is None:
        _log("no fences file found, assuming nothing to clean")
        _write_fences()
        status = "ok: no fences found."

    elif existing_fences != current_fences_str:
        print("new //build/force_clean/ fences found, clobbering build...")
        subprocess.run([gn_bin, "clean", build_dir], cwd=cwd, env=env)
        status = "clean: new fences found."
        _write_fences()
    else:
        _log("force_clean fences up-to-date, not clobbering")
        status = "ok: fences are up-to-date."

    if output_status:
        os.makedirs(os.path.dirname(output_status), exist_ok=True)
        with open(output_status, "w") as f:
            f.write(status)

    return status


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    parser = argparse.ArgumentParser(
        description="Process build force-clean fences."
    )
    parser.add_argument(
        "--gn-bin",
        required=True,
        help="Path to prebuilt GN binary.",
    )
    parser.add_argument(
        "--checkout-dir",
        required=True,
        help="Path to $FUCHSIA_DIR.",
    )
    parser.add_argument(
        "--build-dir",
        required=True,
        help="Path to the root build dir, e.g. $FUCHSIA_DIR/out/default.",
    )
    parser.add_argument(
        "--output-status",
        help="Write a status to a file on exit. Will be 'clean: <msg>' if a clean was performed, or 'ok: <msg>' otherwise.",
    )
    parser.add_argument("--verbose", action="store_true")
    args = parser.parse_args(argv)

    force_clean_if_needed(
        gn_bin=args.gn_bin,
        checkout_dir=args.checkout_dir,
        build_dir=args.build_dir,
        output_status=args.output_status,
        verbose=args.verbose,
        env=env,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
