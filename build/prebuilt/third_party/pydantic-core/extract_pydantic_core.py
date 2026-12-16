#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Extracts pydantic_core Python modules and native extension from a wheel."""

import argparse
from collections.abc import Sequence
import pathlib
import shutil
import sys
import zipfile

_WHEEL_GLOB = "pydantic_core-*.whl"
_INIT_MEMBER = "pydantic_core/__init__.py"
_CORE_SCHEMA_MEMBER = "pydantic_core/core_schema.py"
_SHLIB_PREFIX = "pydantic_core/"
_SHLIB_SUFFIX = ".so"

_GN_INIT_TEMPLATE = """import importlib.machinery
import importlib.util
from importlib.abc import Loader
import os
from pathlib import Path
import sys


def _init():
    finder = importlib.machinery.PathFinder()

    # Use the build directory set by the fx environment if available, as will be
    # the case when 'fx debug cli' uses this module. Fallback to PWD if not set,
    # which will be the case in infrastructure where tests run from build dir.
    build_dir_env = os.environ.get('FUCHSIA_BUILD_DIR_FROM_FX')
    build_dir = Path(build_dir_env) if build_dir_env else Path('.')

    # Relative path from root_build_dir.
    shlib_dir = build_dir / {shlib_dir}

    # Prefer a colocated DSO in runfiles (for non-zipped Bazel targets),
    # falling back to the GN-staged directory for GN and Bazel .pyz zipapps.
    search_path = [str(Path(__file__).parent), str(shlib_dir)] + sys.path
    spec = finder.find_spec('_pydantic_core', path=search_path)
    if spec is None:
        raise ImportError(f'Could not find _pydantic_core in {{search_path}}')
    mod = importlib.util.module_from_spec(spec)
    mod.__name__ = 'pydantic_core._pydantic_core'
    sys.modules['pydantic_core._pydantic_core'] = mod
    assert isinstance(spec.loader, Loader)
    spec.loader.exec_module(mod)


_init()
"""


def _find_wheel(wheel_dir: pathlib.Path) -> pathlib.Path:
    wheels = tuple(
        path
        for path in sorted(wheel_dir.glob(_WHEEL_GLOB))
        if path.is_file()
    )
    if len(wheels) != 1:
        raise ValueError(
            f"Expected exactly 1 {_WHEEL_GLOB} in {wheel_dir}, "
            f"found {len(wheels)}: {tuple(str(w) for w in wheels)}"
        )
    return wheels[0]


def _find_shlib_member(archive: zipfile.ZipFile) -> str:
    shlib_members = tuple(
        name
        for name in sorted(archive.namelist())
        if name.startswith(_SHLIB_PREFIX)
        and name.endswith(_SHLIB_SUFFIX)
        and "/" not in name.removeprefix(_SHLIB_PREFIX)
    )
    if len(shlib_members) != 1:
        raise ValueError(
            f"Expected exactly 1 native shared library under {_SHLIB_PREFIX}, "
            f"found {len(shlib_members)}: {shlib_members}"
        )
    return shlib_members[0]


def _patch_init_content(original_init: str, shlib_dir: str) -> str:
    body_lines = tuple(
        line
        for line in original_init.splitlines(keepends=True)
        if not line.startswith("from __future__")
    )
    return _GN_INIT_TEMPLATE.format(shlib_dir=repr(shlib_dir)) + "".join(
        body_lines
    )


def _extract_member_to_file(
    archive: zipfile.ZipFile, member: str, output_path: pathlib.Path
):
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with archive.open(member) as src, output_path.open("wb") as dst:
        shutil.copyfileobj(src, dst)


def _write_depfile(
    depfile: pathlib.Path,
    output_path: pathlib.Path,
    wheel_path: pathlib.Path,
):
    if output_path.is_absolute():
        raise ValueError(f"Depfile output path must be relative: {output_path}")
    if wheel_path.is_absolute():
        raise ValueError(f"Depfile input path must be relative: {wheel_path}")
    depfile.parent.mkdir(parents=True, exist_ok=True)
    depfile.write_text(f"{output_path}: {wheel_path}\n", encoding="utf-8")


def main(argv: Sequence[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--wheel-dir",
        type=pathlib.Path,
        required=True,
        help="Directory containing the pydantic_core-*.whl file.",
    )
    parser.add_argument(
        "--output-init",
        type=pathlib.Path,
        required=True,
        help="Destination path for pydantic_core/__init__.py.",
    )
    parser.add_argument(
        "--output-core-schema",
        type=pathlib.Path,
        required=True,
        help="Destination path for pydantic_core/core_schema.py.",
    )
    parser.add_argument(
        "--output-so",
        type=pathlib.Path,
        required=True,
        help="Destination path for the version-agnostic _pydantic_core.so.",
    )
    parser.add_argument(
        "--shlib-dir",
        required=True,
        help=(
            "Build-directory-relative directory containing _pydantic_core.so "
            "at runtime (for GN and Bazel .pyz zipapps)."
        ),
    )
    parser.add_argument(
        "--depfile",
        type=pathlib.Path,
        default=None,
        help="Optional Ninja depfile recording the discovered wheel path.",
    )
    args = parser.parse_args(argv)

    wheel_path = _find_wheel(args.wheel_dir)

    with zipfile.ZipFile(wheel_path) as archive:
        shlib_member = _find_shlib_member(archive)
        _extract_member_to_file(
            archive, _CORE_SCHEMA_MEMBER, args.output_core_schema
        )
        _extract_member_to_file(archive, shlib_member, args.output_so)

        original_init = archive.read(_INIT_MEMBER).decode("utf-8")
        patched_init = _patch_init_content(original_init, args.shlib_dir)
        args.output_init.parent.mkdir(parents=True, exist_ok=True)
        args.output_init.write_text(patched_init, encoding="utf-8")

    if args.depfile is not None:
        _write_depfile(args.depfile, args.output_init, wheel_path)

    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
