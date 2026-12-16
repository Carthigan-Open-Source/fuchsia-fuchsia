# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Host build directory, `zxdb` binary, and symbol-index helpers."""

import contextlib
import json
import logging
import os
import pathlib
import platform
import shutil
import sys
import tempfile
import types
from collections.abc import Mapping
from typing import Any

import build_dir

_LOGGER = logging.getLogger(__name__)

_ARCH_MAP: Mapping[str, str] = types.MappingProxyType(
    {
        "x86_64": "x64",
        "amd64": "x64",
        "aarch64": "arm64",
        "arm64": "arm64",
    }
)
_DEFAULT_SYMBOL_INDEX_KEYS = (
    "includes",
    "build_id_dirs",
    "ids_txts",
    "gcs_flat",
    "debuginfod",
)


def _is_executable_file(path: pathlib.Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _lookup_tool_path(
    build_dir: pathlib.Path, tool_name: str
) -> pathlib.Path | None:
    tool_paths_file = build_dir / "tool_paths.json"
    if not tool_paths_file.is_file():
        return None
    try:
        entries = json.loads(tool_paths_file.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        _LOGGER.warning("Failed to read %s: %s", tool_paths_file, exc)
        return None
    if not isinstance(entries, list):
        return None

    expected_os = host_os()
    expected_cpu = host_cpu()
    fallback: pathlib.Path | None = None
    for entry in entries:
        if not isinstance(entry, Mapping) or entry.get("name") != tool_name:
            continue
        rel_path = entry.get("path")
        if not isinstance(rel_path, str) or not rel_path:
            continue
        entry_os = entry.get("os")
        entry_cpu = entry.get("cpu")
        if entry_os is not None and entry_os != expected_os:
            continue
        if (
            entry_cpu is not None
            and expected_cpu is not None
            and entry_cpu != expected_cpu
        ):
            continue
        candidate = build_dir / rel_path
        if entry_os == expected_os and (
            expected_cpu is None or entry_cpu == expected_cpu
        ):
            return candidate
        if fallback is None:
            fallback = candidate
    return fallback


def _empty_symbol_index() -> dict[str, Any]:
    return {key: [] for key in _DEFAULT_SYMBOL_INDEX_KEYS}


def first_nonempty_env(*names: str) -> str | None:
    """Returns the first stripped non-empty environment variable in `names`."""
    for name in names:
        if (raw := os.environ.get(name)) is not None and (
            stripped := raw.strip()
        ):
            return stripped
    return None


def resolve_build_dir(raw: str | pathlib.Path) -> pathlib.Path:
    """Resolves a build directory path, anchoring relative paths to FUCHSIA_DIR."""
    raw_str = os.fspath(raw)
    if (
        not os.path.isabs(raw_str)
        and (fuchsia_dir := first_nonempty_env("FUCHSIA_DIR")) is not None
    ):
        candidate = os.path.join(fuchsia_dir, raw_str)
    else:
        candidate = raw_str
    return pathlib.Path(os.path.realpath(candidate))


def get_build_dir() -> pathlib.Path | None:
    """Returns the active Fuchsia build directory from environment variables."""
    try:
        fx_dir = os.fspath(build_dir.get_build_directory()).strip()
    except build_dir.GetBuildDirectoryError:
        fx_dir = ""
    raw = fx_dir if fx_dir else first_nonempty_env("FUCHSIA_BUILD_DIR")
    return resolve_build_dir(raw) if raw is not None else None


def host_cpu() -> str | None:
    """Returns the Fuchsia host CPU identifier (`x64` or `arm64`), if known."""
    return _ARCH_MAP.get(platform.machine().lower())


def host_os() -> str:
    """Returns the Fuchsia host OS identifier (`linux` or `mac`)."""
    return "mac" if sys.platform == "darwin" else "linux"


def resolve_zxdb_path() -> pathlib.Path:
    """Locates the executable `zxdb` host tool binary.

    Raises:
        FileNotFoundError: If no executable `zxdb` binary is found.
    """
    candidates: list[pathlib.Path] = []
    if (build_dir := get_build_dir()) is not None:
        if (tool_path := _lookup_tool_path(build_dir, "zxdb")) is not None:
            candidates.append(tool_path)
        if (cpu := host_cpu()) is not None:
            candidates.append(build_dir / f"host_{cpu}" / "zxdb")
    if sys.argv and sys.argv[0]:
        with contextlib.suppress(OSError):
            candidates.append(
                pathlib.Path(sys.argv[0]).resolve().parent / "zxdb"
            )
    if (which_path := shutil.which("zxdb")) is not None:
        candidates.append(pathlib.Path(which_path))

    for candidate in candidates:
        if _is_executable_file(candidate):
            return candidate

    raise FileNotFoundError(
        "zxdb host tool not found; build it with "
        "'fx build //src/developer/debug/zxdb:zxdb'"
    )


def ensure_symbol_index_registered(
    *,
    build_dir: pathlib.Path | None = None,
    global_index_path: pathlib.Path | None = None,
) -> None:
    """Best-effort registration of `<build_dir>/.symbol-index.json`.

    Matches `symbol_index::ensure_symbol_index_registered` so `zxdb` finds local
    build symbols without going through `ffx debug connect`.
    """
    resolved_build_dir = (
        resolve_build_dir(build_dir)
        if build_dir is not None
        else get_build_dir()
    )
    if resolved_build_dir is None:
        return
    symbol_index_entry = os.fspath(resolved_build_dir / ".symbol-index.json")
    resolved_global = (
        global_index_path
        if global_index_path is not None
        else pathlib.Path.home() / ".fuchsia" / "debug" / "symbol-index.json"
    )
    try:
        index: dict[str, Any]
        if resolved_global.is_file():
            raw_text = resolved_global.read_text(encoding="utf-8")
            try:
                loaded = json.loads(raw_text)
            except ValueError:
                loaded = None
            if isinstance(loaded, dict):
                index = dict(loaded)
            else:
                index = _empty_symbol_index()
        else:
            index = _empty_symbol_index()

        raw_includes = index.get("includes")
        includes = list(raw_includes) if isinstance(raw_includes, list) else []
        if symbol_index_entry in includes:
            return
        includes.append(symbol_index_entry)
        index["includes"] = includes

        resolved_global.parent.mkdir(parents=True, exist_ok=True)
        tmp_path: str | None = None
        try:
            with tempfile.NamedTemporaryFile(
                mode="w",
                encoding="utf-8",
                dir=resolved_global.parent,
                prefix=".symbol-index.",
                suffix=".tmp",
                delete=False,
            ) as tmp_file:
                tmp_path = tmp_file.name
                json.dump(index, tmp_file, indent=2)
                tmp_file.write("\n")
            os.replace(tmp_path, resolved_global)
            tmp_path = None
        finally:
            if tmp_path is not None:
                with contextlib.suppress(OSError):
                    os.unlink(tmp_path)
    except Exception as exc:
        _LOGGER.warning(
            "ensure_symbol_index_registered failed, error was: %s", exc
        )
