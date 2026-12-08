# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Built-in `fx help` implementation (short usage, full catalog, and command help)."""

import contextlib
import os
import pathlib
import re
import subprocess
import sys
from collections.abc import Sequence
from typing import TextIO

import builder
import locator
import registry

from . import common

_HELP_HEADER = """\
Run Fuchsia development commands. Must be run from a directory
that is contained in a Platform Source Tree.

  For full help, use `fx help --full`.

  For detailed help on any command, use `fx help <command>`.


host shell extensions: (requires "source scripts/fx-env.sh")
  fx-update-path            Add useful tools to the PATH
  fx-set-prompt             Display the current configuration in the shell prompt
"""

SHORT_USAGE = (
    "usage: fx [--dir BUILD_DIR] [-t DEVICE_NAME] [-i] [-x] [--build|--no-build] COMMAND [...]\n"
    + _HELP_HEADER
    + """\

configure and build
  set <product>.<board>     Set the product and board that will be built
  list-products             List available products
  list-boards               List available  boards
  status                    Show the current target configuration
  build                     Build the currently set configuration
  clean                     Clean the build artifacts

use the emulator
  ffx emu start             Emulate a device and interact with it
  ffx emu start --headless  Run without a graphic terminal
  shell power shutdown      Shut down Fuchsia on the emulator
  ffx emu --help            Show emu help

test
  test <component>          Run a test
  test --info [<pattern>]   List tests in the current build
  help test                 Detailed help for the test command

preparing a fuchsia target and device
  list-devices              List all reachable Fuchsia targets
  set-device                Set the default target for the build
  unset-device              Unset the default target
  flash                     Install Fuchsia from fastboot
  ota                       Send incremental over-the-air update to the device
  serve                     Start the package server and attach to a
                            running Fuchsia target

start a remote shell on a Fuchsia target
  shell                     Initiate an interactive SSH session
  shell <cmd>               Run a command

other
  format-code               Format code, usually to prepare for review
  rfc                       Scaffold RFCs from the template and automatically fills metadata files

example basic workflow using an emulator
  $ fx set core.x64 --with //examples/hello_world
  $ fx build
  $ fx ffx emu start --headless --net tap  # headless with tun/tap-based networking
  $ fx serve                               # [Start in a new window]
  $ fx test hello-world-cpp-unittests      # [Start in a new window] Run test
  $ fx ffx emu stop                        # Shut down the emulator

online documentation
  Fuchsia development:    https://fuchsia.dev/fuchsia-src/development
  Fuchsia workflows:      https://fuchsia.dev/fuchsia-src/development/build/fx
"""
)

_HELP_OPTIONS = """
fx help flags: fx help [OPTION]
  --no-contrib      Hide contrib commands (see //tools/devshell/README.md)
  --deprecated      Do not hide deprecated commands
"""

_HELP_CATEGORY_ORDER = (
    "Source tree",
    "Documentation",
    "Build",
    "Device discovery",
    "Device management",
    "Software delivery",
    "Run, inspect and debug",
    "Other",
)
_HELP_CATEGORY_ORDER_SET = frozenset(_HELP_CATEGORY_ORDER)
_HELP_CATEGORY_RE = re.compile(r"^#### +CATEGORY *= *(.*)$")
_HELP_DEPRECATED_RE = re.compile(r"^#### +DEPRECATED")


def _is_feature_enabled(feature: str, default_enabled: bool) -> bool:
    env_name = f"FUCHSIA_DISABLED_{feature}"
    if env_name not in os.environ:
        return default_enabled
    return os.environ[env_name] != "1"


def _format_global_options(cmd_name: str, fuchsia_dir: pathlib.Path) -> str:
    lines = [
        "",
        f"Global fx options: fx [OPTION] {cmd_name} ...",
        "  --dir=BUILD_DIR                  Path to the build directory to use when running COMMAND.",
        "  -t|--target DEVICE[:SSH_PORT]    Target a specific device.",
        "                                   DEVICE may be a Fuchsia device name to be resolved using",
        "                                   ffx or an IP address.",
        "                                   An IPv4 address must be specified directly, while an IPv6",
        "                                   need to be surrounded by brackets.",
        "                                   SSH_PORT, if specified, will be used for all commands",
        "                                   that rely on SSH to connect to the device instead of the",
        "                                   default SSH port (22).",
        '                                   Note: See "fx help set-device" for more help and to set',
        "                                   the default device for a BUILD_DIR.",
        "  -i                               Iterative mode. Repeat the command whenever a file is",
        "                                   modified under your Fuchsia directory, not including",
        "                                   out/.",
        "  -x                               Print commands and their arguments as they are executed.",
        "  -xx                              Print extra logging of the fx tool itself (implies -x)",
        "  --no-build                       Skip building registered Bazel/GN host tools; fail if missing.",
        "  --build                          Force building registered Bazel host tools on invocation.",
        "  --invoker=INVOKER                Override the command invoker for metrics and logging.",
    ]
    features = common.load_optional_features_meta(fuchsia_dir)
    if features:
        lines.append(
            "  --enable|disable=FEATURE  Enable or disable a feature (non-persistent). Valid features:"
        )
        indent = "      "
        for feat in features:
            default_str = "enabled" if feat.default_enabled else "disabled"
            current_str = (
                "enabled"
                if _is_feature_enabled(feat.name, feat.default_enabled)
                else "disabled"
            )
            lines.append(f"{indent}{feat.name}")
            lines.append(
                f"{indent}{indent}(default={default_str}, current={current_str})"
            )
            for dline in feat.description:
                lines.append(f"{indent}{indent}{dline}")
    return "\n".join(lines) + "\n"


def _extract_doc_comments(
    script_path: pathlib.Path, build_dir_str: str
) -> Sequence[str]:
    """Extract ## documentation lines from a script header (matching fx-print-command-help)."""
    try:
        raw_lines = script_path.read_text(
            encoding="utf-8", errors="replace"
        ).splitlines()
    except OSError:
        return ()
    if not any(line.startswith("## ") for line in raw_lines):
        return ()
    return tuple(
        (line[3:] if line.startswith("## ") else "").replace(
            "_FX_BUILD_DIR", build_dir_str
        )
        for line in raw_lines
        if line.startswith("## ") or line == "##"
    )


def _resolve_legacy_help_path(exec_path: pathlib.Path) -> pathlib.Path:
    if not exec_path.name.endswith(".fx"):
        sibling_fx = exec_path.with_name(f"{exec_path.name}.fx")
        if sibling_fx.is_file():
            return sibling_fx
    return exec_path


def _normalize_category(category: str | None) -> str:
    if not category:
        return "unknown category"
    return category[0].upper() + category[1:].lower()


def _parse_legacy_help_metadata(
    file_path: pathlib.Path,
) -> tuple[str | None, str | None, bool]:
    """Extract (summary, normalized_category, deprecated) from a legacy script or .fx file."""
    if not common.is_text_file(file_path):
        return (None, None, False)
    try:
        raw_lines = file_path.read_text(
            encoding="utf-8", errors="replace"
        ).splitlines()
    except OSError:
        return (None, None, False)
    summary: str | None = None
    category: str | None = None
    deprecated = False
    for line in raw_lines:
        if summary is None and line.startswith("### ") and line[4:]:
            summary = line[4:]
            continue
        if (
            category is None
            and (match := _HELP_CATEGORY_RE.match(line)) is not None
        ):
            # Match awk's FS = " *= *" taking the second field.
            raw_cat = match.group(1).split("=", 1)[0].strip()
            if raw_cat:
                category = _normalize_category(raw_cat)
            continue
        if _HELP_DEPRECATED_RE.match(line) is not None:
            deprecated = True
    return (summary, category, deprecated)


def _run_full_help(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None,
    stdout: TextIO,
    stderr: TextIO,
) -> int:
    """Render `fx help --full [--no-contrib] [--deprecated]` purely in Python."""
    del stderr
    hide_contrib = "--no-contrib" in args
    show_deprecated = "--deprecated" in args

    by_cat: dict[str, list[tuple[str, str]]] = {}
    seen_display_names: set[str] = set()
    known_cmd_names: set[str] = set()

    # 1. Registered tools from core and vendor fx_host_tools.json.
    for source_label, reg_path in registry.discover_registry_files(fuchsia_dir):
        try:
            reg_entries = registry.load_registry_file(
                reg_path, source_label=source_label
            )
        except registry.RegistryError:
            continue
        vendor_prefix = (
            source_label.removeprefix("vendor/")
            if source_label.startswith("vendor/")
            else None
        )
        for entry in reg_entries.values():
            display_name = (
                f"vendor {vendor_prefix} {entry.name}"
                if vendor_prefix is not None
                else entry.name
            )
            seen_display_names.add(display_name)
            known_cmd_names.add(entry.name)
            if not show_deprecated and entry.deprecated:
                continue
            if hide_contrib and entry.contrib:
                continue
            contrib_summary = (
                f"(contrib) {entry.summary}" if entry.contrib else entry.summary
            )
            summary = (
                f"(DEPRECATED) {contrib_summary}"
                if entry.deprecated
                else contrib_summary
            )
            category = _normalize_category(entry.category)
            by_cat.setdefault(category, []).append((display_name, summary))

    # 2. Legacy scripts and .fx metadata files (vendor + core + contrib).
    scan_specs: list[tuple[pathlib.Path, str | None, bool]] = []
    vendor_root = fuchsia_dir / "vendor"
    if vendor_root.is_dir():
        with contextlib.suppress(OSError):
            for vendor_dir in sorted(
                vendor_root.iterdir(), key=lambda p: p.name
            ):
                if vendor_dir.is_dir():
                    scan_specs.append(
                        (
                            vendor_dir / "scripts" / "devshell",
                            vendor_dir.name,
                            False,
                        )
                    )
                    scan_specs.append(
                        (
                            vendor_dir / "scripts" / "devshell" / "contrib",
                            vendor_dir.name,
                            True,
                        )
                    )
    scan_specs.append((fuchsia_dir / "tools" / "devshell", None, False))
    scan_specs.append(
        (fuchsia_dir / "tools" / "devshell" / "contrib", None, True)
    )

    for scan_dir, vendor_name, is_contrib in scan_specs:
        if not scan_dir.is_dir():
            continue
        cmd_to_file: dict[str, pathlib.Path] = {}
        try:
            dir_entries = sorted(scan_dir.iterdir(), key=lambda p: p.name)
        except OSError:
            continue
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
                    and not (scan_dir / f"{entry_name}.fx").is_file()
                ):
                    cmd_to_file[entry_name] = dir_entry

        for base_name, file_path in sorted(cmd_to_file.items()):
            known_cmd_names.add(base_name)
            display_name = (
                f"vendor {vendor_name} {base_name}"
                if vendor_name is not None
                else base_name
            )
            if display_name in seen_display_names:
                continue
            seen_display_names.add(display_name)
            (
                parsed_summary,
                parsed_category,
                is_deprecated,
            ) = _parse_legacy_help_metadata(file_path)
            if not show_deprecated and is_deprecated:
                continue
            if is_contrib and hide_contrib:
                continue
            base_summary = parsed_summary if parsed_summary is not None else ""
            contrib_summary = (
                f"(contrib) {base_summary}" if is_contrib else base_summary
            )
            summary = (
                f"(DEPRECATED) {contrib_summary}"
                if is_deprecated
                else contrib_summary
            )
            category = (
                parsed_category
                if parsed_category is not None
                else "unknown category"
            )
            by_cat.setdefault(category, []).append((display_name, summary))

    # 3. Python built-in commands (deduplicated against registered/legacy entries).
    for cmd_name, builtin_entry in sorted(common.BUILTINS.items()):
        if builtin_entry.summary is None:
            continue
        known_cmd_names.add(cmd_name)
        if cmd_name in seen_display_names:
            continue
        seen_display_names.add(cmd_name)
        category = _normalize_category(builtin_entry.category)
        by_cat.setdefault(category, []).append(
            (cmd_name, builtin_entry.summary)
        )

    stdout.write(_HELP_HEADER)
    ordered_categories = (
        *(cat for cat in _HELP_CATEGORY_ORDER if cat in by_cat),
        *sorted(cat for cat in by_cat if cat not in _HELP_CATEGORY_ORDER_SET),
    )
    for category in ordered_categories:
        rows = sorted(by_cat[category], key=lambda item: (item[0], item[1]))
        if not rows:
            continue
        print(f"{category}:", file=stdout)
        col_width = max(len(name) for name, _ in rows)
        for name, summary in rows:
            if summary:
                print(f"  {name:<{col_width}}  {summary}", file=stdout)
            else:
                print(f"  {name}", file=stdout)
        print("", file=stdout)

    # 4. Unannotated $build_dir/host-tools binaries.
    resolved_bdir = common.resolve_build_dir(fuchsia_dir, build_dir_override)
    if resolved_bdir is not None:
        host_tools_dir = resolved_bdir / "host-tools"
        if host_tools_dir.is_dir():
            unannotated: list[str] = []
            with contextlib.suppress(OSError):
                for tool_entry in sorted(
                    host_tools_dir.iterdir(), key=lambda p: p.name
                ):
                    try:
                        if not tool_entry.is_file():
                            continue
                    except OSError:
                        continue
                    if not (
                        tool_entry.name.endswith(".fx")
                        or os.access(tool_entry, os.X_OK)
                    ):
                        continue
                    base_name = tool_entry.name.removesuffix(".fx")
                    if (
                        tool_entry.name in known_cmd_names
                        or base_name in known_cmd_names
                    ):
                        continue
                    unannotated.append(tool_entry.name)
            if unannotated:
                print(
                    "Host binaries produced by the build with no metadata "
                    "(more info at //tools/devshell/README.md):",
                    file=stdout,
                )
                for tool_name in unannotated:
                    print(f"  {tool_name}", file=stdout)

    stdout.write(_HELP_OPTIONS)
    stdout.write(_format_global_options("", fuchsia_dir))
    return 0


@common.builtin("help")
def run_help(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    vendor: str | None = None,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx help`."""
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr

    # Bare `fx help` / `fx -h` / `fx --help`.
    if not args:
        out.write(SHORT_USAGE)
        return 0

    # `fx help --full [--no-contrib] [--deprecated]`.
    if args[0].startswith("--full"):
        return _run_full_help(
            fuchsia_dir,
            args,
            build_dir_override=build_dir_override,
            stdout=out,
            stderr=err,
        )

    # `--*` flags other than `--full*` print short usage (matching scripts/fx).
    if args[0].startswith("--"):
        out.write(SHORT_USAGE)
        return 0

    # `fx help vendor <vendor> <cmd>` or `fx help <cmd>`.
    resolved_vendor: str | None
    if (
        vendor is None
        and len(args) == 3
        and args[0] == "vendor"
        and bool(args[1])
        and bool(args[2])
        and not args[1].startswith("-")
        and not args[2].startswith("-")
    ):
        resolved_vendor = args[1]
        cmd_name = args[2]
        display_cmd = f"vendor {resolved_vendor} {cmd_name}"
    elif len(args) == 1:
        resolved_vendor = vendor
        cmd_name = args[0]
        display_cmd = (
            f"vendor {resolved_vendor} {cmd_name}"
            if resolved_vendor is not None
            else cmd_name
        )
    else:
        print(f"Command {' '.join(args)} not found. Try `fx help`", file=out)
        return 0

    resolved_bdir = common.resolve_build_dir(fuchsia_dir, build_dir_override)
    bdir_str = (
        str(resolved_bdir) if resolved_bdir is not None else "out/default"
    )
    try:
        resolved_cmd = locator.resolve_command(
            fuchsia_dir,
            cmd_name,
            build_dir=resolved_bdir,
            vendor_name=resolved_vendor,
        )
    except registry.RegistryError as exc:
        print(f"ERROR: {exc}", file=err)
        return 2

    kind = resolved_cmd.kind
    effective_vendor = (
        resolved_vendor
        if resolved_vendor is not None
        else (resolved_cmd.vendor if resolved_cmd.vendor else None)
    )
    if kind in (
        locator.CommandKind.REGISTERED_SCRIPT,
        locator.CommandKind.REGISTERED_TARGET,
    ):
        script_rel = resolved_cmd.script if resolved_cmd.script else None
        target_label = resolved_cmd.target if resolved_cmd.target else None
        inject_val = 1 if resolved_cmd.inject_prebuilt_paths else 0
        prebuilt_all_paths = os.environ.get(
            "PREBUILT_ALL_PATHS"
        ) or common.compute_prebuilt_all_paths(fuchsia_dir)
        existing_pythonpath = (
            pypath if (pypath := os.environ.get("PYTHONPATH")) else None
        )
        if existing_pythonpath is not None:
            if str(fuchsia_dir) in existing_pythonpath.split(":"):
                new_pythonpath = existing_pythonpath
            else:
                new_pythonpath = f"{fuchsia_dir}:{existing_pythonpath}"
        else:
            new_pythonpath = str(fuchsia_dir)
        help_env = os.environ | {
            "PYTHONPATH": new_pythonpath,
            "FX_INJECT_PREBUILT_PATHS": str(inject_val),
            "PATH": locator.compute_isolated_path(
                inject_prebuilt_paths=inject_val,
                current_path=os.environ.get("PATH", ""),
                prebuilt_all_paths=prebuilt_all_paths,
                saved_prebuilt_all_paths=os.environ.get(
                    "_FX_SAVED_PREBUILT_ALL_PATHS", ""
                ),
            ),
        }
        if script_rel is not None:
            script_abs = fuchsia_dir / script_rel.lstrip("@/")
            if script_abs.is_file():
                completed_process: subprocess.CompletedProcess[str] | None
                if script_abs.suffix == ".py" or os.access(script_abs, os.X_OK):
                    cmd_argv = (
                        (sys.executable, str(script_abs), "--help")
                        if script_abs.suffix == ".py"
                        else (str(script_abs), "--help")
                    )
                    try:
                        completed_process = subprocess.run(
                            cmd_argv,
                            cwd=str(fuchsia_dir),
                            env=help_env,
                            stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE,
                            text=True,
                            check=False,
                        )
                    except (OSError, subprocess.TimeoutExpired):
                        completed_process = None
                else:
                    completed_process = None
                if (
                    completed_process is not None
                    and completed_process.returncode == 0
                    and completed_process.stdout.strip()
                ):
                    out.write(completed_process.stdout)
                    if completed_process.stderr:
                        err.write(completed_process.stderr)
                    if (
                        "For global options, try"
                        not in completed_process.stdout
                    ):
                        out.write(
                            _format_global_options(display_cmd, fuchsia_dir)
                        )
                    return 0
                doc_lines = _extract_doc_comments(script_abs, bdir_str)
                if doc_lines:
                    for dline in doc_lines:
                        print(dline, file=out)
                    out.write(_format_global_options(display_cmd, fuchsia_dir))
                    return 0
                if completed_process is not None:
                    if completed_process.stdout:
                        out.write(completed_process.stdout)
                    if completed_process.stderr:
                        err.write(completed_process.stderr)
                    if (
                        completed_process.returncode == 0
                        and "For global options, try"
                        not in (completed_process.stdout or "")
                    ):
                        out.write(
                            _format_global_options(display_cmd, fuchsia_dir)
                        )
                    return completed_process.returncode
            print(f"{resolved_cmd.summary}\n", file=out)
            print(f"Category: {resolved_cmd.category}", file=out)
            print(
                f"Registry: {resolved_cmd.mode} {resolved_cmd.spec}",
                file=out,
            )
            out.write(_format_global_options(display_cmd, fuchsia_dir))
            return 0
        if target_label is not None:
            out_root = pathlib.Path(
                os.environ.get("FUCHSIA_OUT_DIR") or (fuchsia_dir / "out")
            )
            vendor_sub = (
                pathlib.Path("vendor") / effective_vendor
                if effective_vendor is not None
                else pathlib.Path()
            )
            candidates = (
                (
                    out_root / "_fx_host_tools" / vendor_sub / cmd_name,
                    resolved_bdir.parent
                    / "_fx_host_tools"
                    / vendor_sub
                    / cmd_name,
                    resolved_bdir / "host-tools" / cmd_name,
                )
                if resolved_bdir is not None and resolved_bdir.is_dir()
                else (out_root / "_fx_host_tools" / vendor_sub / cmd_name,)
            )
            for tool_bin in candidates:
                if tool_bin.is_file() and os.access(tool_bin, os.X_OK):
                    try:
                        completed_process = subprocess.run(
                            (str(tool_bin), "--help"),
                            cwd=str(fuchsia_dir),
                            env=help_env,
                            stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE,
                            text=True,
                            check=False,
                        )
                    except (OSError, subprocess.TimeoutExpired):
                        continue
                    if completed_process.stdout:
                        out.write(completed_process.stdout)
                    if completed_process.stderr:
                        err.write(completed_process.stderr)
                    if (
                        completed_process.returncode == 0
                        and "For global options, try"
                        not in (completed_process.stdout or "")
                    ):
                        out.write(
                            _format_global_options(display_cmd, fuchsia_dir)
                        )
                    return completed_process.returncode
            summary = (
                resolved_cmd.summary or f"registered host tool ({target_label})"
            )
            category = resolved_cmd.category if resolved_cmd.category else None
            print(f"fx {display_cmd}: {summary}", file=out)
            if category is not None:
                print(f"  Category: {category}", file=out)
            print(f"  Target: {target_label}\n", file=out)
            print(
                f"Run fx {display_cmd} --help to build and view full flag documentation.",
                file=out,
            )
            out.write(_format_global_options(display_cmd, fuchsia_dir))
            return 0
    elif kind in (
        locator.CommandKind.LEGACY_SCRIPT,
        locator.CommandKind.LEGACY_FX_HOST_TOOL,
    ):
        exec_path_str = (
            resolved_cmd.exec_path if resolved_cmd.exec_path else None
        )
        if exec_path_str is not None:
            exec_path = pathlib.Path(exec_path_str)
            if exec_path.is_file():
                help_path = _resolve_legacy_help_path(exec_path)
                if common.is_text_file(help_path):
                    doc_lines = _extract_doc_comments(help_path, bdir_str)
                    if doc_lines:
                        for dline in doc_lines:
                            print(dline, file=out)
                    else:
                        print(
                            f"No help found. Try `fx {display_cmd} -h`",
                            file=out,
                        )
                    out.write(_format_global_options(display_cmd, fuchsia_dir))
                    return 0
                rel_str = builder._relative(help_path, fuchsia_dir)
                print(
                    f"'{rel_str}' is a host tool and no metadata was found. "
                    f"Try running `fx {display_cmd} -h`",
                    file=out,
                )
                return 0
        print(f"Command {display_cmd} not found. Try `fx help`", file=out)
        return 0

    if (
        resolved_vendor is None
        and (builtin_entry := common.BUILTINS.get(cmd_name)) is not None
        and builtin_entry.help_text is not None
    ):
        out.write(builtin_entry.help_text)
        out.write(_format_global_options(display_cmd, fuchsia_dir))
        return 0

    print(f"Command {display_cmd} not found. Try `fx help`", file=out)
    return 0
