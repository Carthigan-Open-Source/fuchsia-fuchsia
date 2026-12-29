#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""rustdoc_wrapper
Runs rustdoc to document a crate; executed as part of the .rustdoc subtarget.
"""

import json
import re
import shutil
from argparse import ArgumentParser, BooleanOptionalAction, Namespace
from os import walk
from pathlib import Path
from subprocess import run
from sys import argv
from zipfile import ZipFile


def get_aliases(args: Namespace) -> tuple[dict[str, str], dict[Path, str]]:
    """
    Returns `(crate_name_aliases, target_dir_aliases)`.

    Versioned `//third_party/rust_crates` labels (`:<name>-vX_Y_Z.actual`) are
    matched by crate name (sufficient in `//third_party/rust_crates`). Other
    local `:<target>.actual` labels (such as FIDL bindings whose crate name may
    collide with another dependency's) are matched by their output directory
    under `--target-out-dir` so only the aliased target is renamed.
    """
    if args.aliased_deps_map is None:
        return {}, {}
    aliases = json.loads(args.aliased_deps_map.read_text())
    crate_name_aliases: dict[str, str] = {}
    target_dir_aliases: dict[Path, str] = {}
    for alias, label in aliases.items():
        versioned = re.match(r"^:(.+?)-v\d+_\d+_\d+\.actual$", label)
        if versioned is not None:
            crate_name_aliases[versioned.group(1).replace("-", "_")] = alias
            continue
        local = re.match(r"^:([^/]+?)\.actual$", label)
        if local is not None and args.target_out_dir is not None:
            target = local.group(1)
            target_dir_aliases[args.target_out_dir / target] = alias
            target_dir_aliases[args.target_out_dir / f"{target}.actual"] = alias
            continue
        raise AssertionError(
            f"rustdoc_wrapper: the crate name could not be extracted from {label}"
        )
    return crate_name_aliases, target_dir_aliases


def fixup_extern(
    extern: str,
    crate_name_aliases: dict[str, str],
    target_dir_aliases: dict[Path, str],
) -> tuple[str, str]:
    """
    Adjusts the crate name in an --extern or --extern-html-root-url
    to respect the alias maps.
    """
    crate_name, path = extern.split("=")
    parent = Path(path).parent
    if parent in target_dir_aliases:
        crate_name = target_dir_aliases[parent]
    elif crate_name in crate_name_aliases:
        crate_name = crate_name_aliases[crate_name]
    return crate_name, path


def zip_dir(src: Path, dst: Path) -> None:
    """
    Creates a zip archive called `dst`, containing the recursive contents of the `src` directory.
    """
    with ZipFile(dst, mode="w") as zip_file:
        for dirpath, dirnames, filenames in walk(src):
            zip_file.mkdir(str(Path(dirpath).relative_to(src)))
            for filename in filenames:
                path = Path(dirpath, filename)
                zip_file.write(
                    filename=str(path),
                    arcname=str(path.relative_to(src)),
                )


def main(args: Namespace, rustdoc_invocation: list[str]) -> int:
    """Runs rustdoc executable."""
    assert not (
        (args.zip_from is None) ^ (args.zip_to is None)
    ), "must provide either neither or both of --zip-from and --zip-to"

    crate_name_aliases, target_dir_aliases = get_aliases(args)
    extern = (
        f'--extern={"=".join(fixup_extern(e, crate_name_aliases, target_dir_aliases))}'
        for e in args.extern
    )
    extern_html_root_urls = (
        f"--extern-html-root-url={fixup_extern(e, crate_name_aliases, target_dir_aliases)[0]}={args.extern_html_root_url}"
        for e in args.extern
    )
    flags = [
        *rustdoc_invocation,
        "--out-dir",
        args.out_dir,
        *extern,
        *extern_html_root_urls,
    ]

    stdout = None if args.stdout_path is None else args.stdout_path.open("w")
    stderr = None if args.stderr_path is None else args.stderr_path.open("w")

    # remove output to ensure that we document into a clean directory
    shutil.rmtree(args.out_dir, ignore_errors=True)

    completed = run(flags, stdout=stdout, stderr=stderr)

    if args.fail:
        completed.check_returncode()

    if args.zip_to is not None:
        zip_dir(src=args.zip_from, dst=args.zip_to)

    if args.touch is not None:
        args.touch.touch()

    return 0


def _get_ignore_parser() -> ArgumentParser:
    parser = ArgumentParser(
        description="ignore arguments in rustdoc invocation"
    )
    # ignored from //build/rbe/remote_action.py
    parser.add_argument("--remote-disable", nargs="*", help="ignored")
    parser.add_argument("--remote-inputs", nargs="*", help="ignored")
    parser.add_argument("--remote-outputs", nargs="*", help="ignored")
    parser.add_argument("--remote-output-dirs", nargs="*", help="ignored")
    parser.add_argument("--remote-flag", nargs="*", help="ignored")
    parser.add_argument("--remote-worker-pool", help="ignored")
    # ignored from //build/rust/rustc_link_attribute.gni
    parser.add_argument("-l", help="ignored")
    return parser


def _main_arg_parser() -> ArgumentParser:
    parser = ArgumentParser(
        description="runs rustdoc", fromfile_prefix_chars="@"
    )
    parser.add_argument(
        "--fail",
        default=True,
        action=BooleanOptionalAction,
        help="fail this wrapper if rustdoc fails",
    )
    parser.add_argument(
        "--stdout-path",
        type=Path,
        help="path to write rustdoc stdout",
    )
    parser.add_argument(
        "--stderr-path",
        type=Path,
        help="path to write rustdoc stderr",
    )
    parser.add_argument(
        "--touch",
        type=Path,
        help="Touch this file upon script completion",
    )
    parser.add_argument(
        "--extern",
        action="append",
        default=[],
        help="extern crates",
    )
    parser.add_argument(
        "--extern-html-root-url",
        type=str,
        required=True,
        help="use this as the --extern-html-root-url",
    )
    parser.add_argument(
        "--out-dir",
        required=True,
        type=Path,
        help="directory to place documentation",
    )
    parser.add_argument(
        "--aliased-deps-map",
        type=Path,
        help="rename aliases",
    )
    parser.add_argument(
        "--target-out-dir",
        type=Path,
        help="target_out_dir relative to the build directory, for matching local aliased_deps",
    )
    parser.add_argument(
        "--zip-from", type=Path, help="--out-dir of rustdoc invocation"
    )
    parser.add_argument(
        "--zip-to", type=Path, help="path to .zip file to append to or create"
    )
    parser.add_argument(
        "rustdoc_invocation",
        nargs="*",
        help="Provide full rustdoc invocation, including the rustdoc executable, and all intended flags. Will be forwarded to subprocess.run, along with generated externs",
    )

    parser.set_defaults(func=main)
    return parser


def _strip_cmd_prefixes(arg: str) -> str:
    for prefix in ("--remote-only=", "--local-only="):
        arg = arg.removeprefix(prefix)
    return arg


if __name__ == "__main__":
    parser = _main_arg_parser()
    args = parser.parse_args(argv[1:])
    ignore_parser = _get_ignore_parser()
    (_ignored, rustdoc_invocation) = ignore_parser.parse_known_args(
        args.rustdoc_invocation
    )
    # Strip prefixes to make sure flags from Rust configs are correctly applied
    # to rustdoc invocations. See https://fxbug.dev/407713438 for details.
    rustdoc_invocation = [
        _strip_cmd_prefixes(arg) for arg in rustdoc_invocation
    ]
    args.func(args, rustdoc_invocation)
