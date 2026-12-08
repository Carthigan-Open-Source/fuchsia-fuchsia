# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Built-in `fx use` implementation for listing and switching build directories."""

import contextlib
import json
import os
import pathlib
import subprocess
import sys
import tempfile
from collections.abc import Sequence
from typing import TextIO

import metadata

from . import common

_USE_HELP = """\
usage: fx use DIR
   or: fx --dir DIR use
   or: fx use

Switches further `fx` commands to using a different build directory.
This only works if `fx --dir DIR set ...` succeeded previously
(and DIR has not been removed since).  The next `fx build` or other
such command will now refer to DIR.  The previous build directory is
left in place, so you can switch back again with `fx use` later.

fx use without arguments will list the available build directories, naming
the current active build directory (if any).

fx use with `ffx.ui.mode = tui` set will prompt you to choose a build director.
ffx.ui.mode can be set using `ffx config set ffx.ui.mode tui`
The UI mode for just fx use can be set with e.g.
`ffx config set ffx.ui.overrides.fx-use text`
"""


class _TuiChooserError(Exception):
    """Raised when launching the interactive TUI selector fails."""


def _lookup_ui_mode_override(
    ffx_binary: pathlib.Path,
    command: str,
    base_mode: str,
    *,
    stderr: TextIO,
) -> str | None:
    try:
        ov_proc = subprocess.run(
            (str(ffx_binary), "config", "get", "ffx.ui.overrides"),
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=False,
        )
    except OSError:
        common.fx_warn(
            f"Error calling ffx config get ffx.ui.overrides, {base_mode}",
            stderr,
        )
        return None

    if ov_proc.returncode not in (0, 2):
        common.fx_warn(
            f"Error calling ffx config get ffx.ui.overrides, {base_mode}",
            stderr,
        )
        return None
    raw_overrides = ov_proc.stdout.strip()
    if not raw_overrides:
        return None
    try:
        parsed_overrides = json.loads(raw_overrides)
    except json.JSONDecodeError:
        common.fx_warn(
            f"Error parsing overrides in fx-get-ui-mode, using {base_mode}",
            stderr,
        )
        return None
    if not isinstance(parsed_overrides, dict):
        common.fx_warn(
            f"Error parsing overrides in fx-get-ui-mode, using {base_mode}",
            stderr,
        )
        return None
    override_val = parsed_overrides.get(command)
    if isinstance(override_val, str) and override_val:
        return override_val
    return None


def _get_ui_mode(
    build_dir: pathlib.Path | None,
    command: str,
    *,
    stderr: TextIO,
) -> str:
    """Port of fx-get-ui-mode from tools/devshell/lib/vars.sh."""
    ffx_binary = (
        build_dir / "host-tools" / "ffx" if build_dir is not None else None
    )
    if ffx_binary is None or not (
        ffx_binary.is_file() and os.access(ffx_binary, os.X_OK)
    ):
        common.fx_warn(
            "ffx not found in build directory. It is needed to check `ffx.ui.mode`. Defaulting to 'text'",
            stderr,
        )
        return "text"

    try:
        mode_proc = subprocess.run(
            (str(ffx_binary), "config", "get", "ffx.ui.mode"),
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=False,
        )
    except OSError:
        common.fx_warn(
            "error running ffx config get ffx.ui.mode, defaulting to 'text'",
            stderr,
        )
        return "text"

    if mode_proc.returncode != 0:
        common.fx_warn(
            "error running ffx config get ffx.ui.mode, defaulting to 'text'",
            stderr,
        )
        return "text"
    raw_mode = mode_proc.stdout.strip()
    if not raw_mode:
        base_mode = "text"
    elif len(raw_mode) >= 2 and raw_mode[0] == '"' and raw_mode[-1] == '"':
        base_mode = raw_mode[1:-1]
    else:
        base_mode = raw_mode

    override_mode = (
        _lookup_ui_mode_override(ffx_binary, command, base_mode, stderr=stderr)
        if command
        else None
    )
    mode = override_mode if override_mode is not None else base_mode

    if mode not in ("text", "tui"):
        common.fx_warn(
            f"Warning: Invalid mode '{mode}' detected for ffx.ui.mode, but 'tui' or 'text' expected: defaulting to 'text'\n"
            "\t (Change the setting with e.g. 'ffx config set ffx.ui.mode tui' )",
            stderr,
        )
        return "text"
    return mode


def _choose_tui(
    fuchsia_dir: pathlib.Path,
    options: Sequence[str],
    *,
    header: str,
) -> str | None:
    """Port of fx-choose-tui using prebuilt gum directly when available.

    Returns:
        The selected option string, or None when the user cancels without
        selecting an option.

    Raises:
        _TuiChooserError: If launching the TUI selector subprocess fails.
    """
    platform_vars = common.compute_platform_vars(fuchsia_dir)
    prebuilt_3p_dir = platform_vars.get(
        "PREBUILT_3P_DIR", str(fuchsia_dir / "prebuilt" / "third_party")
    )
    host_platform = platform_vars.get("HOST_PLATFORM", "linux-x64")
    gum_bin = pathlib.Path(prebuilt_3p_dir) / "gum" / host_platform / "gum"
    gum_args = ("choose", *options, "--select-if-one", f"--header={header}")
    if gum_bin.is_file() and os.access(gum_bin, os.X_OK):
        if str(gum_bin).startswith(
            (f"{fuchsia_dir}/prebuilt/", f"{fuchsia_dir.resolve()}/prebuilt/")
        ):
            with contextlib.suppress(ValueError):
                common.ensure_prebuilts(fuchsia_dir, (str(gum_bin),))
        cmd_argv = (str(gum_bin), *gum_args)
    else:
        cmd_argv = (str(fuchsia_dir / "scripts" / "fx"), "gum", *gum_args)
    try:
        completed = subprocess.run(
            cmd_argv,
            stdout=subprocess.PIPE,
            text=True,
            check=False,
        )
    except OSError as exc:
        raise _TuiChooserError(
            f"Failed to launch TUI selector {cmd_argv[0]}: {exc}"
        ) from exc
    chosen = completed.stdout.strip()
    return chosen if chosen else None


@common.builtin(
    "use",
    category="Build",
    summary="re-use a previous build directory set up by `fx set`",
    help_text=_USE_HELP,
)
def run_use(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx use`."""
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr

    parent_nodename = (
        nodename if (nodename := os.environ.get("FUCHSIA_NODENAME")) else None
    )
    parent_device_addr = (
        device_addr
        if (device_addr := os.environ.get("FUCHSIA_DEVICE_ADDR"))
        else None
    )

    arg_build_dir = args[0] if args else None
    if arg_build_dir in ("-h", "--help"):
        out.write(_USE_HELP)
        out.write("\nFor global options, try `fx help`.\n")
        return 0

    raw_build_dir: str | None
    if arg_build_dir:
        raw_build_dir = arg_build_dir
    elif build_dir_override:
        raw_build_dir = build_dir_override
    else:
        raw_build_dir = (
            env_bdir if (env_bdir := os.environ.get("_FX_BUILD_DIR")) else None
        )

    if raw_build_dir is None:
        current_bdir = common.resolve_build_dir(fuchsia_dir)
        current_rel: str | None
        if current_bdir is None:
            current_rel = None
        else:
            current_str = str(current_bdir)
            prefix = f"{fuchsia_dir}/"
            current_rel = (
                current_str[len(prefix) :]
                if current_str.startswith(prefix)
                else current_str
            )

        possible_build_dirs: list[str] = []
        if current_rel is not None:
            possible_build_dirs.append(f"{current_rel} (current)")

        out_root = fuchsia_dir / "out"
        if out_root.is_dir():
            with contextlib.suppress(OSError):
                for entry in sorted(out_root.iterdir(), key=lambda p: p.name):
                    name = entry.name
                    if name.startswith("."):
                        continue
                    item_rel_path = f"out/{name}"
                    if (
                        item_rel_path == current_rel
                        or name.endswith(".zircon")
                        or name.endswith(".device")
                        or name.endswith("crash.log")
                        or name.endswith(".json")
                        or name.startswith("_")
                        or (
                            name.startswith("repro_")
                            and name.endswith(".instructions")
                        )
                        or name.endswith(".build_lock")
                        or item_rel_path == "out/rust-analyzer"
                    ):
                        continue
                    possible_build_dirs.append(item_rel_path)

        ui_mode = _get_ui_mode(current_bdir, "fx-use", stderr=err)
        if ui_mode == "tui":
            if not possible_build_dirs:
                common.fx_error(
                    "There are no current build directories. Make sure you have run fx set.",
                    err,
                )
                return 1
            try:
                chosen_dir = _choose_tui(
                    fuchsia_dir,
                    possible_build_dirs,
                    header="Select a build dir:",
                )
            except _TuiChooserError as exc:
                common.fx_error(str(exc), err)
                return 1
            if chosen_dir is None or not (
                selected_dir := chosen_dir.removesuffix(" (current)")
            ):
                common.fx_error(
                    "No build directory picked. If you still want to change directories,\n"
                    "run this command again and select a directory.",
                    err,
                )
                return 1
            raw_build_dir = selected_dir
        else:
            common.fx_info("listing build directories:", err)
            for bdir_item in possible_build_dirs:
                print(bdir_item, file=out)
            return 1

    # Strip trailing slashes to avoid writing out/foo/.device instead of out/foo.device.
    build_dir_display = raw_build_dir.rstrip("/")
    normalized_full = metadata.normalize_build_dir(
        fuchsia_dir, build_dir_display
    )
    if normalized_full is None or not (normalized_full / "args.gn").exists():
        common.fx_error(f'"{build_dir_display}" is not a valid build dir.', err)
        print("", file=err)
        out.write(_USE_HELP)
        out.write("\nFor global options, try `fx help`.\n")
        return 1

    # Store a clean checkout-relative path in .fx-build-dir atomically.
    normalized_str = str(normalized_full)
    fdir_prefix = f"{fuchsia_dir}/"
    rel_for_file = (
        normalized_str[len(fdir_prefix) :]
        if normalized_str.startswith(fdir_prefix)
        else normalized_str
    )
    fx_build_dir_path = fuchsia_dir / ".fx-build-dir"
    tmp_fd, tmp_name = tempfile.mkstemp(
        dir=str(fuchsia_dir), prefix=".fx-build-dir.tmp."
    )
    try:
        with os.fdopen(tmp_fd, "w", encoding="utf-8") as tmp_file:
            tmp_file.write(f"{rel_for_file}\n")
        os.replace(tmp_name, fx_build_dir_path)
    except OSError:
        with contextlib.suppress(OSError):
            os.unlink(tmp_name)
        raise

    os.environ.pop("_FX_BUILD_DIR", None)
    os.environ["FUCHSIA_BUILD_DIR"] = normalized_str

    if not (normalized_full / "fx.config").is_file():
        regen_rc = common.run_regenerator(
            fuchsia_dir, normalized_full, (), stdout=out, stderr=err
        )
        if regen_rc != 0:
            return regen_rc

    common.export_build_config_env(normalized_full)

    symlinks_rc = common.run_regenerator(
        fuchsia_dir,
        normalized_full,
        ("--symlinks-only",),
        stdout=out,
        stderr=err,
    )
    if symlinks_rc != 0:
        return symlinks_rc

    device_file = pathlib.Path(f"{normalized_full}.device")
    build_dir_nodename: str | None = None
    if device_file.exists():
        with contextlib.suppress(OSError):
            parsed_nodename = device_file.read_text(encoding="utf-8").rstrip(
                "\r\n"
            )
            if parsed_nodename:
                build_dir_nodename = parsed_nodename

    out_dir_rel = os.path.relpath(normalized_str, str(fuchsia_dir))
    has_printed_status = False

    def _print_default_target_status_once() -> None:
        nonlocal has_printed_status
        if has_printed_status:
            return
        if build_dir_nodename is not None:
            common.fx_info(
                f'The default device for {out_dir_rel} is "{build_dir_nodename}".',
                err,
            )
        else:
            common.fx_info(
                f"The default device for {out_dir_rel} is not set.",
                err,
            )
        has_printed_status = True

    if build_dir_nodename is not None:
        _print_default_target_status_once()

    env_override: tuple[str, str] | None
    if parent_nodename is not None and parent_device_addr is not None:
        env_override = (
            "$FUCHSIA_NODENAME and $FUCHSIA_DEVICE_ADDR",
            f'$FUCHSIA_NODENAME="{parent_nodename}" and '
            f'$FUCHSIA_DEVICE_ADDR="{parent_device_addr}"',
        )
    elif parent_nodename is not None:
        env_override = (
            "$FUCHSIA_NODENAME",
            f'$FUCHSIA_NODENAME="{parent_nodename}"',
        )
    elif parent_device_addr is not None:
        env_override = (
            "$FUCHSIA_DEVICE_ADDR",
            f'$FUCHSIA_DEVICE_ADDR="{parent_device_addr}"',
        )
    else:
        env_override = None

    if env_override is not None:
        env_var_names, env_vars = env_override
        _print_default_target_status_once()
        common.fx_warn(
            f"However, you've overridden this by setting {env_vars}.",
            err,
        )
        if build_dir_nodename is not None:
            common.fx_warn(
                f'If you want to use "{build_dir_nodename}", please unset the '
                f"{env_var_names} environment variable.",
                err,
            )
        else:
            common.fx_warn(
                f"If you want to use leave it unset, please unset the "
                f"{env_var_names} environment variable.",
                err,
            )
    return 0
