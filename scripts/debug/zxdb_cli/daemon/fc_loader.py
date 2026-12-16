# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Lazy `fuchsia-controller` and FIDL module loader for `zxdb-daemon`."""

import contextlib
import dataclasses
import importlib
import os
import pathlib
import sys
from collections.abc import Callable
from typing import Any

from daemon import host_env

_FC_SHLIB_FILENAME = "libfuchsia_controller_internal.so"


@dataclasses.dataclass(frozen=True)
class FcModules:
    """Lazily imported `fuchsia-controller` and debugger FIDL modules."""

    fc: Any
    fidl: Any
    fdebugger: Any


def _ensure_fc_shlib_on_sys_path() -> None:
    """Adds directories staging libfuchsia_controller_internal.so to sys.path.

    Bazel py_zipapp_binary() archives cannot embed native DSOs and emit an
    import hook with an empty shlib_dir. Adding the directory alongside the
    installed zipapp (and the build directory's host output directory) lets
    standalone `zxdb-daemon` load the extension regardless of working directory.
    """
    candidates: list[pathlib.Path] = []
    cpu = host_env.host_cpu()
    if sys.argv and sys.argv[0]:
        with contextlib.suppress(OSError):
            argv_dir = pathlib.Path(sys.argv[0]).resolve().parent
            candidates.append(argv_dir)
            if argv_dir.name == "host-tools" and cpu is not None:
                candidates.append(argv_dir.parent / f"host_{cpu}")
    if (build_dir := host_env.get_build_dir()) is not None and cpu is not None:
        candidates.append(build_dir / f"host_{cpu}")

    for directory in candidates:
        if (directory / _FC_SHLIB_FILENAME).is_file():
            dir_str = os.fspath(directory)
            if dir_str not in sys.path:
                sys.path.append(dir_str)


def import_fc_modules(
    on_fc_imported: Callable[[], None] | None,
) -> FcModules:
    """Lazily imports `fuchsia_controller_py`, `fidl`, and `fidl_fuchsia_debugger`.

    Args:
        on_fc_imported: Optional callback invoked on the first process load of
            `fuchsia_controller_internal` / `fuchsia_controller_py` (even if a
            subsequent FIDL import fails), allowing callers to reinstall
            asyncio signal handlers.

    Raises:
        ImportError: If any required `fuchsia-controller` or FIDL module fails
            to import.
    """
    was_fc_loaded = (
        "fuchsia_controller_internal" in sys.modules
        or "fuchsia_controller_py" in sys.modules
    )
    _ensure_fc_shlib_on_sys_path()
    try:
        fc_mod = importlib.import_module("fuchsia_controller_py")
        fidl_mod = importlib.import_module("fidl")
        fdebugger_mod = importlib.import_module("fidl_fuchsia_debugger")
    finally:
        now_fc_loaded = (
            "fuchsia_controller_internal" in sys.modules
            or "fuchsia_controller_py" in sys.modules
        )
        if not was_fc_loaded and now_fc_loaded and on_fc_imported is not None:
            on_fc_imported()
    return FcModules(fc=fc_mod, fidl=fidl_mod, fdebugger=fdebugger_mod)
