#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Command discovery and typo suggestions for missing `fx` subcommands."""

import os
import pathlib
import sys
import types
from collections.abc import Collection, Sequence
from typing import TextIO

import fx_builtins
import registry

# Known suggestions for commands that have been moved or migrated to different
# tools. Keys are the command names entered by the user; values are the full
# suggestion messages shown to the user.
_WELL_KNOWN_SUGGESTIONS = types.MappingProxyType[str, str]({})


def _calculate_dl_edit_distance(first: str, second: str) -> int:
    """Calculates the Damerau-Levenshtein distance between two strings.

    Treats adjacent character transpositions as a single edit instead of 2
    edits so simple typos like 'buidl' match 'build'.

    Note: we cannot use an external library here because `fx` runs before the
    build system can realize dependencies.
    """
    len1, len2 = len(first), len(second)
    edits: dict[tuple[int, int], int] = {}

    for i in range(-1, len1 + 1):
        edits[(i, -1)] = i + 1
    for j in range(-1, len2 + 1):
        edits[(-1, j)] = j + 1

    for i in range(len1):
        for j in range(len2):
            edits[(i, j)] = min(
                edits[(i - 1, j)] + 1,  # deletion
                edits[(i, j - 1)] + 1,  # insertion
                edits[(i - 1, j - 1)]
                + (0 if first[i] == second[j] else 1),  # substitution
            )
            if (
                i > 0
                and j > 0
                and first[i] == second[j - 1]
                and first[i - 1] == second[j]
            ):
                edits[(i, j)] = min(
                    edits[(i, j)], edits[(i - 2, j - 2)] + 1
                )  # transposition

    return edits[(len1 - 1, len2 - 1)]


def _closest_match(
    cmd: str, commands: Collection[str], max_distance: int = 1
) -> str | None:
    """Find the closest matching command within max_distance, or None."""
    closest_cmd: str | None = None
    min_dist = max_distance + 1

    for command in commands:
        if command == cmd:
            continue
        dist = _calculate_dl_edit_distance(cmd, command)
        if dist < min_dist:
            min_dist = dist
            closest_cmd = command

    return closest_cmd


def _relative_path(path_str: str, fuchsia_dir: pathlib.Path) -> str:
    if not path_str:
        return ""
    fdir_prefix = f"{fuchsia_dir}/"
    if path_str.startswith(fdir_prefix):
        return f"//{path_str[len(fdir_prefix) :]}"
    candidate = pathlib.Path(path_str)
    if candidate == fuchsia_dir:
        return path_str
    try:
        rel = candidate.relative_to(fuchsia_dir)
        return f"//{rel}"
    except ValueError:
        return path_str


def _collect_dir_commands(
    directory: pathlib.Path, seen: set[str], out: list[str]
) -> None:
    if not directory.is_dir():
        return
    try:
        entries = sorted(directory.iterdir(), key=lambda p: p.name)
    except OSError:
        return
    for entry in entries:
        try:
            if not entry.is_file():
                continue
        except OSError:
            continue
        name = entry.name
        if name.endswith(".fx"):
            cmd_name = name.removesuffix(".fx")
        elif os.access(entry, os.X_OK):
            cmd_name = name
        else:
            continue
        if cmd_name and cmd_name not in seen:
            seen.add(cmd_name)
            out.append(cmd_name)


def _discover_candidate_commands(
    fuchsia_dir: pathlib.Path,
    *,
    build_dir: pathlib.Path | None,
) -> Sequence[str]:
    """Discover all runnable `fx` subcommand names for typo suggestions."""
    seen: set[str] = set()
    candidates: list[str] = []

    def _add(name: str) -> None:
        if name and name not in seen:
            seen.add(name)
            candidates.append(name)

    # 1. Python built-in subcommands.
    for name in sorted(fx_builtins.BUILTINS.keys()):
        _add(name)

    # 2. Vendor devshell scripts / *.fx and core devshell / contrib scripts / *.fx.
    vendor_root = fuchsia_dir / "vendor"
    if vendor_root.is_dir():
        try:
            vendor_dirs = tuple(
                sorted(vendor_root.iterdir(), key=lambda p: p.name)
            )
        except OSError:
            vendor_dirs = ()
        for vd in vendor_dirs:
            if not vd.is_dir():
                continue
            _collect_dir_commands(vd / "scripts" / "devshell", seen, candidates)
            _collect_dir_commands(
                vd / "scripts" / "devshell" / "contrib", seen, candidates
            )

    _collect_dir_commands(fuchsia_dir / "tools" / "devshell", seen, candidates)
    _collect_dir_commands(
        fuchsia_dir / "tools" / "devshell" / "contrib", seen, candidates
    )

    # 3. Registered tools across vendor registries and core fx_host_tools.json.
    for label, reg_path in registry.discover_registry_files(fuchsia_dir):
        try:
            entries = registry.load_registry_file(reg_path, source_label=label)
        except registry.RegistryError:
            continue
        for name in sorted(entries):
            _add(name)

    # 4. Build-produced binaries in $build_dir/host-tools.
    if build_dir is not None and build_dir.is_dir():
        _collect_dir_commands(build_dir / "host-tools", seen, candidates)

    return tuple(candidates)


def _suggest_command(
    cmd: str,
    fuchsia_dir: pathlib.Path,
    *,
    build_dir: pathlib.Path | None,
) -> str | None:
    """Return a suggestion string for an unknown command, or None if none matches."""
    if (known := _WELL_KNOWN_SUGGESTIONS.get(cmd)) is not None:
        return known
    cmd_candidates = _discover_candidate_commands(
        fuchsia_dir, build_dir=build_dir
    )
    match = _closest_match(cmd, cmd_candidates)
    if match is not None:
        return f"Command '{cmd}' not found. Did you mean '{match}'?"
    return None


def _format_command_not_found_error(
    cmd_name: str,
    fuchsia_dir: pathlib.Path,
    *,
    build_dir: pathlib.Path | None = None,
    expected_exec: str | None = None,
    vendor: str | None = None,
) -> str:
    """Format the user-facing error message for a missing fx command."""
    if vendor is not None and vendor:
        return f"command {cmd_name} not found on vendor {vendor}!"

    suggestion = _suggest_command(
        cmd_name,
        fuchsia_dir,
        build_dir=build_dir,
    )
    if suggestion is not None:
        return f"ERROR: {suggestion}"

    path_message = (
        f" in the expected location {_relative_path(expected_exec, fuchsia_dir)}"
        if expected_exec is not None and expected_exec
        else ""
    )
    host_tools_dir = (
        build_dir / "host-tools"
        if (
            build_dir is not None
            and build_dir.is_dir()
            and (build_dir / "host-tools").is_dir()
        )
        else None
    )
    rel_host_tools = (
        _relative_path(str(host_tools_dir), fuchsia_dir)
        if host_tools_dir is not None
        else ""
    )
    return (
        f"ERROR: Cannot find executable for {cmd_name}{path_message}. "
        "If this is a tool produced by the build, make sure your "
        f"`fx set` config produces it in the {rel_host_tools} directory."
    )


def report_command_not_found(
    cmd_name: str,
    fuchsia_dir: pathlib.Path,
    *,
    build_dir: pathlib.Path | None = None,
    expected_exec: str | None = None,
    vendor: str | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Print the missing-command error/suggestion to stderr and return exit status 1."""
    err = sys.stderr if stderr is None else stderr
    print(
        _format_command_not_found_error(
            cmd_name,
            fuchsia_dir,
            build_dir=build_dir,
            expected_exec=expected_exec,
            vendor=vendor,
        ),
        file=err,
    )
    return 1
