# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared helpers for fx_cli unit tests."""

import os
import pathlib
import sys
from collections.abc import Iterable, Mapping


def isolated_python_env(
    extra_env: Mapping[str, str],
    *,
    executable: str = sys.executable,
    version_info: tuple[int, int] = (
        sys.version_info.major,
        sys.version_info.minor,
    ),
) -> dict[str, str]:
    """Build a minimal env for running sys.executable without workspace PYTHONPATH.

    Under Bazel host_py_test, sys.executable points to the compact
    @prebuilt_python interpreter (`python<X>.<Y>-real`) whose stdlib lives in a
    sibling `lib_python<X>.<Y>.zip`. Pass only PYTHONHOME and that stdlib zip so
    CPython can start on isolated Swarming shards without exposing workspace or
    runfiles paths on sys.path.
    """
    env = dict(extra_env)
    # Do not call .resolve(): python<X>.<Y>-real is a symlink pointing outside
    # the compact runtime directory.
    py_path = pathlib.Path(executable).absolute()
    stdlib_zip = (
        py_path.parent / f"lib_python{version_info[0]}.{version_info[1]}.zip"
    )
    if py_path.name.endswith("-real") and stdlib_zip.is_file():
        env["PYTHONHOME"] = str(py_path.parent)
        env["PYTHONPATH"] = str(stdlib_zip)
    return env


def fx_cli_import_root(module_file: str = __file__) -> str:
    """Return the PYTHONPATH entry for importing fx_cli modules in a subprocess.

    Uses .absolute() rather than .resolve() so per-file or CAS symlinked Bazel
    runfiles trees stay inside the runfiles package directory.
    """
    mod_path = pathlib.Path(module_file).absolute()
    if mod_path.is_file():
        return str(mod_path.parent)
    return str(next(p for p in mod_path.parents if p.is_file()))


def fx_cli_subprocess_env(
    extra_env: Mapping[str, str] | None = None,
    *,
    base_env: Mapping[str, str] | None = None,
    remove_keys: Iterable[str] = (),
    module_file: str = __file__,
) -> dict[str, str]:
    """Build an env dict that can import fx_cli modules via sys.executable.

    Preserves the compact @prebuilt_python stdlib (`PYTHONHOME` and stdlib zip
    `PYTHONPATH`) so child interpreters start cleanly on isolated test runners
    even when `base_env`, `extra_env`, `remove_keys`, or a scrubbed
    `os.environ` drops them. When `base_env` is provided, also preserves
    `LD_LIBRARY_PATH` from `os.environ`. Prepends the fx_cli import root to
    `PYTHONPATH` and unsets `PYTHONSAFEPATH`.
    """
    env = dict(os.environ if base_env is None else base_env)
    if extra_env:
        env.update(extra_env)
    for key in remove_keys:
        env.pop(key, None)
    compact_env = isolated_python_env({})
    for key, value in compact_env.items():
        if key == "PYTHONPATH":
            existing = env.get("PYTHONPATH", "")
            if value not in existing.split(os.pathsep):
                env["PYTHONPATH"] = (
                    f"{existing}{os.pathsep}{value}" if existing else value
                )
        else:
            env.setdefault(key, value)
    if base_env is not None:
        ld_lib_path = os.environ.get("LD_LIBRARY_PATH")
        if ld_lib_path:
            env.setdefault("LD_LIBRARY_PATH", ld_lib_path)
    pypath_entry = fx_cli_import_root(module_file)
    existing_pypath = env.get("PYTHONPATH", "")
    env["PYTHONPATH"] = (
        f"{pypath_entry}{os.pathsep}{existing_pypath}"
        if existing_pypath
        else pypath_entry
    )
    env.pop("PYTHONSAFEPATH", None)
    return env
