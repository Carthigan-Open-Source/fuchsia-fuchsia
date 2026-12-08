# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Built-in fx workspace and tree inspection subcommands."""

import contextlib
import pathlib
import sys
from collections.abc import Sequence
from typing import TextIO

import registry

from . import common

_GET_SRC_DIR_HELP = """\
usage: fx get-src-dir

Prints the root directory of the Fuchsia source checkout.
"""

_GET_BUILD_DIR_HELP = """\
equivalent to `fx exec echo ${FUCHSIA_BUILD_DIR}`
"""

_LIST_BOARDS_HELP = """\
usage: fx list-boards

Lists all boards that are available for building. These are names that
can be passed to `fx set`
"""

_LIST_PRODUCTS_HELP = """\
usage: fx list-products

Lists all products that are available for building. These are names that
can be passed to `fx set`
"""


def _list_gni_names(
    fuchsia_dir: pathlib.Path, subdir: str, *, unique: bool
) -> Sequence[str]:
    """List sorted *.gni basenames (without .gni) from <subdir> and vendor/*/<subdir>."""
    search_dirs = [fuchsia_dir / subdir]
    vendor_root = fuchsia_dir / "vendor"
    if vendor_root.is_dir():
        for vendor_dir in sorted(vendor_root.iterdir(), key=lambda p: p.name):
            if vendor_dir.is_dir():
                search_dirs.append(vendor_dir / subdir)

    filenames: list[str] = []
    for search_dir in search_dirs:
        if not search_dir.is_dir():
            continue
        for entry in search_dir.iterdir():
            name = entry.name
            if name.endswith(".gni") and not name.startswith("."):
                filenames.append(name)

    sorted_names = sorted(set(filenames)) if unique else sorted(filenames)
    return tuple(name.removesuffix(".gni") for name in sorted_names)


@common.builtin(
    "get-src-dir",
    category="Build",
    summary='print the Fuchsia source directory (checkout root, aka "//")',
    help_text=_GET_SRC_DIR_HELP,
)
def run_get_src_dir(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx get-src-dir`."""
    del build_dir_override
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr
    if args:
        if args[0] in ("-h", "--help"):
            out.write(_GET_SRC_DIR_HELP)
            return 0
        print("usage: fx get-src-dir", file=err)
        return 2
    print(fuchsia_dir.resolve(), file=out)
    return 0


@common.builtin(
    "get-build-dir",
    category="Build",
    summary="print the current fuchsia build directory",
    help_text=_GET_BUILD_DIR_HELP,
)
def run_get_build_dir(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx get-build-dir`."""
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr
    del args
    resolved = common.resolve_build_dir(fuchsia_dir, build_dir_override)
    if resolved is None:
        print(
            'ERROR: No build directory found. Run "fx set" or specify a build dir with --dir or "fx use".',
            file=err,
        )
        return 1
    if not (
        (resolved / "fx.config").is_file() or (resolved / "args.gn").is_file()
    ):
        print(
            f"ERROR: Build directory missing or removed. ({resolved})",
            file=err,
        )
        print(
            'ERROR: run "fx set", or specify a build dir with --dir or "fx use"',
            file=err,
        )
        return 1
    print(resolved, file=out)
    return 0


@common.builtin(
    "registry",
    category="Source tree",
    summary="Manage fx_host_tools.json command registrations.",
)
def run_registry(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx registry` dispatching to registry.main."""
    del build_dir_override
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr
    full_args = ["--fuchsia-dir", str(fuchsia_dir), *args]
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        try:
            return registry.main(full_args)
        except SystemExit as exc:
            code = exc.code
            return code if isinstance(code, int) else 1


@common.builtin(
    "list-boards",
    category="Build",
    summary="list boards available for building",
    help_text=_LIST_BOARDS_HELP,
)
def run_list_boards(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx list-boards`."""
    del args, build_dir_override, stderr
    out = stdout if stdout is not None else sys.stdout
    for board in _list_gni_names(fuchsia_dir, "boards", unique=True):
        print(board, file=out)
    return 0


@common.builtin(
    "list-products",
    category="Build",
    summary="list products available for building",
    help_text=_LIST_PRODUCTS_HELP,
)
def run_list_products(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx list-products`."""
    del args, build_dir_override, stderr
    out = stdout if stdout is not None else sys.stdout
    for product in _list_gni_names(fuchsia_dir, "products", unique=False):
        print(product, file=out)
    return 0
