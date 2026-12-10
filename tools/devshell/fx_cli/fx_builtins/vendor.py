# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Built-in `fx vendor` implementation for listing and running vendor commands."""

import contextlib
import os
import pathlib
import sys
from collections.abc import Sequence
from typing import TextIO

import metadata
import registry

from . import common

_VENDOR_HELP = metadata.BUILTIN_DOCS["vendor"].help_text


def _list_vendor_commands(
    fuchsia_dir: pathlib.Path,
    vendor_name: str,
    stdout: TextIO,
) -> None:
    """List categorized subcommands for a single vendor directory."""
    devshell_dir = fuchsia_dir / "vendor" / vendor_name / "scripts" / "devshell"
    if not devshell_dir.is_dir():
        return

    by_cat: dict[str, list[tuple[str, str]]] = {}
    seen_display_names: set[str] = set()
    registered_scripts: set[pathlib.Path] = set()

    reg_path = devshell_dir / "fx_host_tools.json"
    if reg_path.is_file():
        reg_entries = registry.load_registry_file(
            reg_path, source_label=f"vendor/{vendor_name}"
        )
        for entry in reg_entries.values():
            display_name = f"vendor {vendor_name} {entry.name}"
            seen_display_names.add(display_name)
            if entry.is_script and entry.script:
                clean_script = entry.script.removeprefix("@//").removeprefix(
                    "//"
                )
                script_abs = fuchsia_dir / clean_script
                registered_scripts.add(script_abs)
                with contextlib.suppress(OSError):
                    registered_scripts.add(script_abs.resolve())
            if entry.deprecated:
                continue
            summary = (
                f"(contrib) {entry.summary}" if entry.contrib else entry.summary
            )
            category = metadata.normalize_category_name(entry.category)
            by_cat.setdefault(category, []).append((display_name, summary))

    cmd_to_file: dict[str, pathlib.Path] = {}
    dir_entries: Sequence[pathlib.Path]
    try:
        dir_entries = tuple(
            sorted(devshell_dir.iterdir(), key=lambda p: p.name)
        )
    except OSError:
        dir_entries = ()
    for dir_entry in dir_entries:
        try:
            if not dir_entry.is_file():
                continue
        except OSError:
            continue
        entry_name = dir_entry.name
        if entry_name.endswith(".fx"):
            base_name = entry_name.removesuffix(".fx")
            if base_name:
                cmd_to_file[base_name] = dir_entry
        elif os.access(dir_entry, os.X_OK):
            if (
                entry_name not in cmd_to_file
                and not (devshell_dir / f"{entry_name}.fx").is_file()
            ):
                cmd_to_file[entry_name] = dir_entry

    for base_name, file_path in sorted(cmd_to_file.items()):
        display_name = f"vendor {vendor_name} {base_name}"
        if display_name in seen_display_names:
            continue
        if file_path in registered_scripts:
            continue
        with contextlib.suppress(OSError):
            if file_path.resolve() in registered_scripts:
                continue
        seen_display_names.add(display_name)
        (
            parsed_summary,
            parsed_category,
            is_deprecated,
        ) = metadata.parse_legacy_help_metadata(file_path)
        if is_deprecated:
            continue
        summary = parsed_summary if parsed_summary is not None else ""
        category = (
            parsed_category
            if parsed_category is not None
            else "unknown category"
        )
        by_cat.setdefault(category, []).append((display_name, summary))

    common.format_categorized_commands(by_cat, stdout)


@common.builtin("vendor")
def run_vendor(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    no_build: bool | None = None,
    force_build: bool | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx vendor`."""
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr

    if args and args[0] in ("-h", "--help"):
        out.write(_VENDOR_HELP)
        out.write("\nFor global options, try `fx help`.\n")
        return 0

    if len(args) < 2:
        out.write(_VENDOR_HELP)
        out.write("\nFor global options, try `fx help`.\n")
        out.flush()
        print("commands: ", file=err, flush=True)
        vendor_root = fuchsia_dir / "vendor"
        if vendor_root.is_dir():
            vendor_dirs: Sequence[pathlib.Path]
            try:
                vendor_dirs = tuple(
                    sorted(vendor_root.iterdir(), key=lambda p: p.name)
                )
            except OSError:
                vendor_dirs = ()
            try:
                for vendor_dir in vendor_dirs:
                    if (
                        vendor_dir.is_dir()
                        and (vendor_dir / "scripts" / "devshell").is_dir()
                    ):
                        _list_vendor_commands(fuchsia_dir, vendor_dir.name, out)
            except registry.RegistryError as exc:
                common.fx_error(str(exc), err)
                return 2
        return 1

    vendor_name = args[0]
    command_name = args[1]
    cmd_args = args[2:]

    if not vendor_name:
        common.fx_error("Empty vendor directory passed to 'fx vendor'", err)
        return 1

    return common.dispatch_subcommand(
        fuchsia_dir,
        command_name,
        cmd_args,
        vendor=vendor_name,
        build_dir_override=build_dir_override,
        no_build=no_build,
        force_build=force_build,
        stdout=out,
        stderr=err,
    )
