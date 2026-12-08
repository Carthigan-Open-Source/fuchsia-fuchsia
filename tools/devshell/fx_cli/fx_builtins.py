#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Built-in fx subcommands implemented in Python."""

import contextlib
import dataclasses
import enum
import errno
import io
import json
import os
import pathlib
import platform
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import types
from collections.abc import Mapping, Sequence
from typing import Callable, TextIO

import builder
import locator
import metadata
import registry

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

_SHORT_USAGE = SHORT_USAGE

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

_PLATFORM_ASSIGN_RE = re.compile(r'^readonly\s+([A-Z0-9_]+)="([^"]+)"')
_PLATFORM_APPEND_RE = re.compile(r'^(PREBUILT_(?:ALL|TOOL)_PATHS)\+="([^"]+)"')
_PLATFORM_VAR_REF_RE = re.compile(r"\$\{([A-Z0-9_]+)\}")
_PREBUILT_DEP_SANITIZE_RE = re.compile(r"[^a-zA-Z0-9_]")
_FX_CONFIG_ASSIGN_RE = re.compile(r"^([A-Z0-9_]+)=(.*)$")
_METADATA_VAR_REF_RE = re.compile(r"\$\{([^}]*)\}")
_VALID_ENV_VAR_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_PREBUILT_SPLIT_RE = re.compile(r"[\s,;]+")

_FORWARDED_SIGNALS = tuple(
    sig
    for sig in (
        getattr(signal, "SIGTERM", None),
        getattr(signal, "SIGHUP", None),
    )
    if sig is not None
)

_GET_SRC_DIR_HELP = """\
usage: fx get-src-dir

Prints the root directory of the Fuchsia source checkout.
"""

_GET_BUILD_DIR_HELP = """\
equivalent to `fx exec echo ${FUCHSIA_BUILD_DIR}`
"""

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

_HOST_TOOL_HELP = """\
usage: fx host-tool [--no-build] [--print] TOOLNAME [TOOL_ARGS...]

This looks for a tool named TOOLNAME in fx_host_tools.json first, then falls
back to tool_paths.json, and executes it with the provided TOOL_ARGS.
   --no-build       does not attempt to build the tool if it does not exist
   --print          print the tool path instead of executing it. TOOL_ARGS
                    is ignored, but build behaves the same.

If the tool is not registered in fx_host_tools.json or known to the GN build
graph, a proper message will be printed and the script fails.
This script is specially useful for other scripts, via fx-command-run,
although it can also be used directly by final users.

The tool will be built if host-tool is being run interactively or invoked by
an agent, otherwise an error will be produced if the tool is missing.
"""

OptionalFeature = metadata.OptionalFeature
_find_lib_file = metadata.find_lib_file
_read_lib_text = metadata.read_lib_text
load_agent_env_vars = metadata.load_agent_env_vars
load_optional_features_meta = metadata.load_optional_features_meta
resolve_build_dir = metadata.resolve_build_dir


class _TuiChooserError(Exception):
    """Raised when launching the interactive TUI selector fails."""


class _GnToolLookupError(Exception):
    """Raised when reading, parsing, or validating tool_paths.json fails."""


@enum.unique
class _RegisteredBuildPolicy(enum.Enum):
    """Mutually exclusive build policies for a registered host-tool target."""

    NO_BUILD = "no_build"
    FORCE_BUILD = "force_build"
    NON_TTY_SKIP = "non_tty_skip"
    DELEGATE_TO_ENV = "delegate_to_env"


@dataclasses.dataclass(frozen=True)
class BuiltinCommand:
    """Metadata and handler for a built-in Python fx subcommand."""

    name: str
    handler: Callable[..., int]
    can_handle: Callable[[Sequence[str]], bool] | None = None
    category: str | None = None
    summary: str | None = None
    help_text: str | None = None


class LegacyExecError(Exception):
    """Raised when legacy metadata or prebuilt validation fails."""


@dataclasses.dataclass(frozen=True)
class LegacyExecResolution:
    """Resolved executable command line and status from a legacy script or .fx file."""

    argv: Sequence[str] = ()
    expected_exec: str | None = None


BUILTINS: dict[str, BuiltinCommand] = {}


def _is_stderr_tty(stderr: TextIO) -> bool:
    override = os.environ.get("_FX_TEST_STDERR_IS_TTY")
    if override == "1":
        return True
    if override == "0":
        return False
    try:
        return stderr.isatty()
    except (AttributeError, OSError, ValueError):
        return False


def _fx_info(msg: str, stderr: TextIO) -> None:
    if _is_stderr_tty(stderr):
        print(f"\033[1;34mINFO:\033[0m {msg}", file=stderr)
    else:
        print(f"INFO: {msg}", file=stderr)


def _fx_warn(msg: str, stderr: TextIO) -> None:
    if _is_stderr_tty(stderr):
        print(f"\033[1;33mWARNING:\033[0m {msg}", file=stderr)
    else:
        print(f"WARNING: {msg}", file=stderr)


def _fx_error(msg: str, stderr: TextIO) -> None:
    if _is_stderr_tty(stderr):
        print(f"\033[1;31mERROR:\033[0m {msg}", file=stderr)
    else:
        print(f"ERROR: {msg}", file=stderr)


def _is_invoked_by_agent(fuchsia_dir: pathlib.Path) -> bool:
    return any(
        bool(os.environ.get(var)) for var in load_agent_env_vars(fuchsia_dir)
    )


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
    features = load_optional_features_meta(fuchsia_dir)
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


def _is_text_file(path: pathlib.Path) -> bool:
    try:
        with path.open("rb") as f:
            chunk = f.read(4096)
        return b"\x00" not in chunk
    except OSError:
        return False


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
    if not _is_text_file(file_path):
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


def _parse_platform_vars(
    text: str,
    fuchsia_dir: pathlib.Path,
    host_os: str,
    host_cpu: str,
) -> Mapping[str, str]:
    host_platform = f"{host_os}-{host_cpu}"
    env_vars: dict[str, str] = {
        "FUCHSIA_DIR": str(fuchsia_dir),
        "HOST_OS": host_os,
        "HOST_CPU": host_cpu,
        "HOST_PLATFORM": host_platform,
    }
    appended: dict[str, list[str]] = {
        "PREBUILT_ALL_PATHS": [],
        "PREBUILT_TOOL_PATHS": [],
    }
    for raw_line in text.splitlines():
        line = raw_line.strip()
        m_assign = _PLATFORM_ASSIGN_RE.match(line)
        if m_assign is not None:
            var_name, val_template = m_assign.groups()
            if var_name.startswith("PREBUILT_"):
                env_vars[var_name] = _PLATFORM_VAR_REF_RE.sub(
                    lambda m: env_vars.get(m.group(1), ""), val_template
                )
            continue
        m_append = _PLATFORM_APPEND_RE.match(line)
        if m_append is not None:
            var_name, val_template = m_append.groups()
            appended[var_name].append(
                _PLATFORM_VAR_REF_RE.sub(
                    lambda m: env_vars.get(m.group(1), ""), val_template
                )
            )
    for var_name, parts in appended.items():
        if parts:
            env_vars[var_name] = "".join(parts)
    return env_vars


def _collect_raw_metadata_values(
    key: str, metadata_file: pathlib.Path
) -> Sequence[str]:
    """Collect raw `#### <key>=<value>` values from a metadata header block."""
    if not metadata_file.is_file():
        return ()
    values: list[str] = []
    with metadata_file.open("rb") as f:
        while True:
            raw_bytes = f.readline(65536)
            if not raw_bytes or b"\x00" in raw_bytes:
                break
            raw = raw_bytes.decode("utf-8", errors="replace").rstrip("\r\n")
            trimmed = raw.lstrip()
            if not trimmed:
                continue
            if not trimmed.startswith("#"):
                # Stop at the first non-empty, non-comment line to avoid
                # scanning large scripts or binaries.
                break
            if (
                not (
                    raw.startswith("####") and len(raw) > 4 and raw[4].isspace()
                )
                or "=" not in raw
            ):
                continue
            after_hashes = raw[4:].lstrip()
            parsed_key, _, raw_val = after_hashes.partition("=")
            if parsed_key.rstrip() != key:
                continue
            values.append(raw_val.lstrip())
    return tuple(values)


def _expand_metadata_vars(
    template: str,
    var_map: Mapping[str, str],
    get_host_tools_dir: Callable[[], str],
    *,
    keep_unknown: bool,
) -> str:
    """Expand `${VAR}` placeholders left-to-right without re-scanning values."""

    def _replace(match: re.Match[str]) -> str:
        var = match.group(1)
        if _VALID_ENV_VAR_RE.match(var):
            if var == "HOST_TOOLS_DIR":
                return get_host_tools_dir()
            if (val := var_map.get(var)) is not None:
                return val
        return match.group(0) if keep_unknown else ""

    return _METADATA_VAR_REF_RE.sub(_replace, template)


def _normalize_returncode(returncode: int) -> int:
    return 128 + (-returncode) if returncode < 0 else returncode


def _run_subprocess(
    cmd_argv: Sequence[str],
    *,
    stdout: TextIO,
    stderr: TextIO,
    env: Mapping[str, str] | None = None,
    merge_stdout_to_stderr: bool = False,
) -> int:
    """Run cmd_argv as a child process with signal forwarding and optional stream capture."""
    proc: subprocess.Popen[str] | None = None
    prev_handlers: dict[
        int, Callable[[int, types.FrameType | None], object] | int | None
    ] = {}
    is_main_thread = threading.current_thread() is threading.main_thread()

    def _forward_signal(signum: int, _frame: object) -> None:
        if proc is not None and proc.poll() is None:
            with contextlib.suppress(ProcessLookupError):
                proc.send_signal(signum)

    popen_stdout: TextIO | int
    popen_stderr: TextIO | int
    if merge_stdout_to_stderr:
        if stderr is sys.stderr:
            popen_stdout = sys.stderr
            popen_stderr = sys.stderr
        else:
            popen_stdout = subprocess.PIPE
            popen_stderr = subprocess.STDOUT
    else:
        popen_stdout = stdout if stdout is sys.stdout else subprocess.PIPE
        popen_stderr = stderr if stderr is sys.stderr else subprocess.PIPE

    try:
        if is_main_thread:
            for sig in _FORWARDED_SIGNALS:
                prev_handlers[sig] = signal.getsignal(sig)
                signal.signal(sig, _forward_signal)
        try:
            proc = subprocess.Popen(
                cmd_argv,
                stdout=popen_stdout,
                stderr=popen_stderr,
                env=env,
                text=True,
            )
        except OSError as exc:
            if exc.errno == errno.ENOEXEC and _is_text_file(
                pathlib.Path(cmd_argv[0])
            ):
                resolved_bash = shutil.which("bash")
                bash_bin = (
                    resolved_bash if resolved_bash is not None else "/bin/bash"
                )
                proc = subprocess.Popen(
                    (bash_bin, *cmd_argv),
                    stdout=popen_stdout,
                    stderr=popen_stderr,
                    env=env,
                    text=True,
                )
            else:
                raise
        out_str, err_str = proc.communicate()
    except FileNotFoundError as exc:
        _fx_error(f"Failed to execute {cmd_argv[0]}: {exc}", stderr)
        return 127
    except OSError as exc:
        _fx_error(f"Failed to execute {cmd_argv[0]}: {exc}", stderr)
        return 126
    except KeyboardInterrupt:
        if proc is not None and proc.poll() is None:
            with contextlib.suppress(ProcessLookupError):
                proc.send_signal(signal.SIGINT)
            proc.wait()
        return 130
    finally:
        if is_main_thread:
            for sig, handler in prev_handlers.items():
                signal.signal(sig, handler)

    if merge_stdout_to_stderr:
        if stderr is not sys.stderr and out_str:
            stderr.write(out_str)
    else:
        if stdout is not sys.stdout and out_str:
            stdout.write(out_str)
        if stderr is not sys.stderr and err_str:
            stderr.write(err_str)
    return _normalize_returncode(proc.returncode)


def _export_build_config_env(build_dir: pathlib.Path) -> None:
    """Export FUCHSIA_BUILD_DIR, FUCHSIA_ARCH (from fx.config), and default target."""
    os.environ.pop("_FX_BUILD_DIR", None)
    os.environ["FUCHSIA_BUILD_DIR"] = str(build_dir)
    fx_config = build_dir / "fx.config"
    if fx_config.is_file():
        with contextlib.suppress(OSError, UnicodeDecodeError):
            for raw_line in fx_config.read_text(encoding="utf-8").splitlines():
                line = raw_line.strip()
                if not line or line.startswith("#"):
                    continue
                if (match := _FX_CONFIG_ASSIGN_RE.match(line)) is not None:
                    key, raw_val = match.groups()
                    if key == "FUCHSIA_ARCH":
                        val = raw_val.strip()
                        if (
                            len(val) >= 2
                            and val[0] == val[-1]
                            and val[0]
                            in (
                                "'",
                                '"',
                            )
                        ):
                            val = val[1:-1]
                        os.environ["FUCHSIA_ARCH"] = val
                        break
    if (
        build_dir.is_dir()
        and not os.environ.get("FUCHSIA_NODENAME_SET_BY_FX_FLAG")
        and (
            not os.environ.get("FUCHSIA_NODENAME")
            or os.environ.get("FUCHSIA_NODENAME_IS_FROM_FILE") == "true"
        )
    ):
        device_file = pathlib.Path(f"{build_dir}.device")
        if device_file.is_file():
            with contextlib.suppress(OSError):
                os.environ["FUCHSIA_NODENAME"] = device_file.read_text(
                    encoding="utf-8"
                ).strip()
                os.environ["FUCHSIA_NODENAME_IS_FROM_FILE"] = "true"


def _run_regenerator(
    fuchsia_dir: pathlib.Path,
    build_dir: pathlib.Path,
    extra_args: Sequence[str],
    *,
    stdout: TextIO,
    stderr: TextIO,
) -> int:
    regenerator = fuchsia_dir / "build" / "regenerator"
    cmd_argv = (
        str(regenerator),
        f"--fuchsia-dir={fuchsia_dir}",
        f"--fuchsia-build-dir={build_dir}",
        *extra_args,
    )
    return _run_subprocess(cmd_argv, stdout=stdout, stderr=stderr)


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
        _fx_warn(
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
        _fx_warn(
            "error running ffx config get ffx.ui.mode, defaulting to 'text'",
            stderr,
        )
        return "text"

    if mode_proc.returncode != 0:
        _fx_warn(
            "error running ffx config get ffx.ui.mode, defaulting to 'text'",
            stderr,
        )
        return "text"
    raw_mode = mode_proc.stdout.strip()
    if not raw_mode:
        mode = "text"
    elif len(raw_mode) >= 2 and raw_mode[0] == '"' and raw_mode[-1] == '"':
        mode = raw_mode[1:-1]
    else:
        mode = raw_mode

    if command:
        try:
            ov_proc = subprocess.run(
                (str(ffx_binary), "config", "get", "ffx.ui.overrides"),
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                check=False,
            )
        except OSError:
            _fx_warn(
                f"Error calling ffx config get ffx.ui.overrides, {mode}",
                stderr,
            )
            return mode

        if ov_proc.returncode not in (0, 2):
            _fx_warn(
                f"Error calling ffx config get ffx.ui.overrides, {mode}",
                stderr,
            )
            return mode
        raw_overrides = ov_proc.stdout.strip()
        if raw_overrides:
            try:
                parsed_overrides = json.loads(raw_overrides)
            except json.JSONDecodeError:
                _fx_warn(
                    f"Error parsing overrides in fx-get-ui-mode, using {mode}",
                    stderr,
                )
                return mode
            if not isinstance(parsed_overrides, dict):
                _fx_warn(
                    f"Error parsing overrides in fx-get-ui-mode, using {mode}",
                    stderr,
                )
                return mode
            override_val = parsed_overrides.get(command)
            if isinstance(override_val, str) and override_val:
                mode = override_val

    if mode not in ("text", "tui"):
        _fx_warn(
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
    platform_vars = compute_platform_vars(fuchsia_dir)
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
                ensure_prebuilts(fuchsia_dir, (str(gum_bin),))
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


def _list_gni_names(
    fuchsia_dir: pathlib.Path, subdir: str, *, unique: bool
) -> Sequence[str]:
    """List sorted *.gni basenames (without .gni) from <subdir> and vendor/*/<subdir>."""
    search_dirs: list[pathlib.Path] = [fuchsia_dir / subdir]
    vendor_root = fuchsia_dir / "vendor"
    if vendor_root.is_dir():
        with contextlib.suppress(OSError):
            for vendor_dir in sorted(
                vendor_root.iterdir(), key=lambda p: p.name
            ):
                if vendor_dir.is_dir():
                    search_dirs.append(vendor_dir / subdir)

    filenames: list[str] = []
    for search_dir in search_dirs:
        if not search_dir.is_dir():
            continue
        with contextlib.suppress(OSError):
            for entry in search_dir.iterdir():
                name = entry.name
                if name.endswith(".gni") and not name.startswith("."):
                    filenames.append(name)

    sorted_names = sorted(set(filenames)) if unique else sorted(filenames)
    return tuple(name.removesuffix(".gni") for name in sorted_names)


def _prepare_host_tool_env(
    fuchsia_dir: pathlib.Path,
    *,
    build_dir: pathlib.Path | None,
    inject_prebuilt_paths: int,
) -> dict[str, str]:
    """Prepare child environment with host_symbolizer.sh vars and PATH isolation/injection."""
    platform_vars = compute_platform_vars(fuchsia_dir)
    prebuilt_all_paths = platform_vars.get("PREBUILT_ALL_PATHS", "")
    clang_dir = os.environ.get("PREBUILT_CLANG_DIR") or platform_vars.get(
        "PREBUILT_CLANG_DIR", ""
    )
    symbolizer = f"{clang_dir}/bin/llvm-symbolizer"
    existing_tsan = os.environ.get("TSAN_OPTIONS", "")
    tsan_options = (
        f"{existing_tsan} external_symbolizer_path={symbolizer}"
        if existing_tsan
        else f"external_symbolizer_path={symbolizer}"
    )
    bdir_str = (
        str(build_dir)
        if build_dir is not None
        else os.environ.get("FUCHSIA_BUILD_DIR", "")
    )
    isolated_path = locator.compute_isolated_path(
        inject_prebuilt_paths=1 if inject_prebuilt_paths else 0,
        current_path=os.environ.get("PATH", ""),
        prebuilt_all_paths=prebuilt_all_paths,
        saved_prebuilt_all_paths=os.environ.get(
            "_FX_SAVED_PREBUILT_ALL_PATHS", ""
        ),
    )
    return dict(os.environ) | {
        "ASAN_SYMBOLIZER_PATH": symbolizer,
        "LSAN_SYMBOLIZER_PATH": symbolizer,
        "MSAN_SYMBOLIZER_PATH": symbolizer,
        "UBSAN_SYMBOLIZER_PATH": symbolizer,
        "TSAN_OPTIONS": tsan_options,
        "LLVM_SYMBOLIZER_OPTS": f"--debug-file-directory={bdir_str}",
        "FX_INJECT_PREBUILT_PATHS": "1" if inject_prebuilt_paths else "0",
        "PATH": isolated_path,
    }


def _lookup_gn_tool_path(
    build_dir: pathlib.Path,
    toolname: str,
    host_os: str,
    host_cpu: str,
    *,
    stderr: TextIO,
) -> tuple[str, str] | None:
    """Resolve (path, label) for a GN host tool from tool_paths.json.

    Raises:
        _GnToolLookupError: If tool_paths.json cannot be read, decoded, parsed
            as JSON, or does not contain a JSON array.
    """
    tool_paths_file = build_dir / "tool_paths.json"
    try:
        raw_data = json.loads(tool_paths_file.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise _GnToolLookupError(
            f"Failed to read {tool_paths_file}: {exc}"
        ) from exc

    if not isinstance(raw_data, list):
        raise _GnToolLookupError(f"Expected JSON array in {tool_paths_file}")

    matches: list[tuple[str, str]] = []
    for entry in raw_data:
        if not isinstance(entry, dict):
            continue
        if (
            entry.get("name") == toolname
            and entry.get("os") == host_os
            and entry.get("cpu") == host_cpu
        ):
            raw_path = entry.get("path")
            raw_label = entry.get("label")
            path_str = raw_path if isinstance(raw_path, str) else ""
            label_str = raw_label if isinstance(raw_label, str) else ""
            if path_str:
                matches.append((path_str, label_str))

    if not matches:
        _fx_error(
            f'found no artifacts in the GN graph of type "tools" with '
            f'(name, os, cpu, type) == ("{toolname}", "{host_os}", "{host_cpu}", "*")',
            stderr,
        )
        return None
    if len(matches) > 1:
        paths_str = " ".join(path for path, _ in matches)
        _fx_error(
            f"expected one artifact; found multiple: {paths_str}",
            stderr,
        )
        return None
    return matches[0]


def _run_gn_build_for_tool(
    fuchsia_dir: pathlib.Path,
    build_dir: pathlib.Path,
    tool_label: str,
    *,
    stderr: TextIO,
) -> int:
    """Build a missing GN host tool via `fx build <label>` with stdout redirected to stderr."""
    resolved_build = locator.resolve_command(
        fuchsia_dir, "build", build_dir=build_dir
    )
    cmd_argv: Sequence[str]
    if resolved_build.kind in (
        locator.CommandKind.LEGACY_SCRIPT,
        locator.CommandKind.LEGACY_FX_HOST_TOOL,
    ):
        try:
            resolved_exec = resolve_legacy_exec_from_path(
                str(resolved_build.exec_path or ""),
                fuchsia_dir,
                build_dir,
            )
        except LegacyExecError as exc:
            _fx_error(str(exc), stderr)
            return 1
        if not resolved_exec.argv:
            expected = (
                resolved_exec.expected_exec
                if resolved_exec.expected_exec is not None
                else str(resolved_build.exec_path or "build")
            )
            _fx_error(
                f"Failed to execute {expected}: not found or not executable",
                stderr,
            )
            return 127
        cmd_argv = (*resolved_exec.argv, tool_label)
    elif resolved_build.kind in (
        locator.CommandKind.REGISTERED_SCRIPT,
        locator.CommandKind.REGISTERED_TARGET,
    ):
        try:
            exec_path = builder.ensure_registered_host_tool(
                builder.BuildContext(
                    fuchsia_dir=fuchsia_dir,
                    build_dir=build_dir,
                    stderr=stderr,
                ),
                "build",
                target=str(resolved_build.target or ""),
                script_rel=str(resolved_build.script or ""),
                vendor=resolved_build.vendor or None,
            )
        except builder.HostToolBuildError:
            return 1
        cmd_argv = (
            (sys.executable, str(exec_path), tool_label)
            if str(exec_path).endswith(".py")
            else (str(exec_path), tool_label)
        )
    else:
        reentry_script = fuchsia_dir / "scripts" / "fx-reentry"
        cmd_argv = (str(reentry_script), "build", tool_label)

    build_env = _prepare_host_tool_env(
        fuchsia_dir, build_dir=build_dir, inject_prebuilt_paths=1
    )
    build_env["FUCHSIA_BUILD_DIR"] = str(build_dir)
    return _run_subprocess(
        cmd_argv,
        stdout=stderr,
        stderr=stderr,
        env=build_env,
        merge_stdout_to_stderr=True,
    )


def _resolve_registered_build_policy(
    fuchsia_dir: pathlib.Path,
    *,
    no_build_flag: bool,
    force_build_flag: bool,
    stderr: TextIO,
) -> _RegisteredBuildPolicy:
    """Resolve the mutually exclusive build policy for a registered host-tool target."""
    if no_build_flag:
        return _RegisteredBuildPolicy.NO_BUILD
    if force_build_flag:
        return _RegisteredBuildPolicy.FORCE_BUILD
    if os.environ.get("FX_FORCE_BUILD_HOST_TOOL") == "1":
        # Let builder.py honor FX_FORCE_BUILD_HOST_TOOL=1 (or reject conflicts
        # with FX_NO_BUILD_HOST_TOOL=1).
        return _RegisteredBuildPolicy.DELEGATE_TO_ENV
    if os.environ.get("FX_NO_BUILD_HOST_TOOL") == "1":
        return _RegisteredBuildPolicy.NO_BUILD
    if os.environ.get("FX_FORCE_BUILD") == "1":
        return _RegisteredBuildPolicy.DELEGATE_TO_ENV
    if os.environ.get("FX_NO_BUILD") == "1":
        return _RegisteredBuildPolicy.NO_BUILD
    if not _is_stderr_tty(stderr) and not _is_invoked_by_agent(fuchsia_dir):
        return _RegisteredBuildPolicy.NON_TTY_SKIP
    return _RegisteredBuildPolicy.DELEGATE_TO_ENV


def _should_build_gn_tool(
    fuchsia_dir: pathlib.Path,
    *,
    no_build_flag: bool,
    force_build_flag: bool,
    stderr: TextIO,
) -> bool:
    """Return whether a missing GN host tool should be built automatically."""
    if no_build_flag:
        return False
    if force_build_flag:
        return True
    env_force_host = os.environ.get("FX_FORCE_BUILD_HOST_TOOL") == "1"
    if not env_force_host and os.environ.get("FX_NO_BUILD_HOST_TOOL") == "1":
        return False
    if (
        not env_force_host
        and os.environ.get("FX_FORCE_BUILD") != "1"
        and os.environ.get("FX_NO_BUILD") == "1"
    ):
        return False
    return _is_stderr_tty(stderr) or _is_invoked_by_agent(fuchsia_dir)


def _run_registered_host_tool(
    fuchsia_dir: pathlib.Path,
    toolname: str,
    reg_cmd: locator.ResolvedCommand,
    tool_args: Sequence[str],
    *,
    resolved_bdir: pathlib.Path | None,
    no_build_flag: bool,
    force_build_flag: bool,
    print_only: bool,
    stdout: TextIO,
    stderr: TextIO,
) -> int:
    reg_vendor = reg_cmd.vendor
    reg_vendor_opt = reg_vendor if reg_vendor else None
    reg_target = reg_cmd.target
    reg_script = reg_cmd.script
    is_target = reg_cmd.kind == locator.CommandKind.REGISTERED_TARGET
    scope_desc = (
        f"vendor '{reg_vendor}' registry" if reg_vendor else "core registry"
    )
    mode_desc = (
        f"mode=target, target={reg_target}"
        if is_target
        else f"mode=script, script={reg_script}"
    )
    builder._emit_registry_action(
        f"lookup '{toolname}': found in {scope_desc} ({mode_desc})",
        stderr,
        os.environ,
    )

    if is_target and resolved_bdir is not None:
        _export_build_config_env(resolved_bdir)

    policy = (
        _resolve_registered_build_policy(
            fuchsia_dir,
            no_build_flag=no_build_flag,
            force_build_flag=force_build_flag,
            stderr=stderr,
        )
        if is_target
        else _RegisteredBuildPolicy.DELEGATE_TO_ENV
    )
    ensure_err_buf = (
        io.StringIO() if policy == _RegisteredBuildPolicy.NON_TTY_SKIP else None
    )
    ensure_no_build = (
        True
        if policy
        in (
            _RegisteredBuildPolicy.NO_BUILD,
            _RegisteredBuildPolicy.NON_TTY_SKIP,
        )
        else None
    )
    ensure_force_build = (
        True if policy == _RegisteredBuildPolicy.FORCE_BUILD else None
    )

    try:
        exec_path = builder.ensure_registered_host_tool(
            builder.BuildContext(
                fuchsia_dir=fuchsia_dir,
                build_dir=resolved_bdir,
                stderr=ensure_err_buf if ensure_err_buf is not None else stderr,
            ),
            toolname,
            target=reg_target,
            script_rel=reg_script,
            vendor=reg_vendor_opt,
            no_build=ensure_no_build,
            force_build=ensure_force_build,
        )
    except builder.HostToolBuildError:
        if policy == _RegisteredBuildPolicy.NON_TTY_SKIP:
            clean_label = reg_target.lstrip("@")
            builder._emit_registry_action(
                f"build '{toolname}' ({reg_target}): binary missing and stderr is not a TTY",
                stderr,
                os.environ,
            )
            _fx_error(
                f'Tool "{toolname}" is required by this command and has not been built.',
                stderr,
            )
            _fx_error(
                f"Please build it first: fx build --host @{clean_label}",
                stderr,
            )
            return 2
        if policy == _RegisteredBuildPolicy.NO_BUILD:
            return 2
        return 1

    if ensure_err_buf is not None and (
        buffered_err := ensure_err_buf.getvalue()
    ):
        stderr.write(buffered_err)

    if print_only:
        print(exec_path, file=stdout)
        return 0

    inject_val = 1 if reg_cmd.inject_prebuilt_paths else 0
    child_env = _prepare_host_tool_env(
        fuchsia_dir,
        build_dir=resolved_bdir,
        inject_prebuilt_paths=inject_val,
    )
    cmd_argv = (
        (sys.executable, str(exec_path), *tool_args)
        if str(exec_path).endswith(".py")
        else (str(exec_path), *tool_args)
    )
    return _run_subprocess(
        cmd_argv, stdout=stdout, stderr=stderr, env=child_env
    )


def _run_gn_host_tool(
    fuchsia_dir: pathlib.Path,
    toolname: str,
    tool_args: Sequence[str],
    platform_vars: Mapping[str, str],
    *,
    resolved_bdir: pathlib.Path | None,
    no_build_flag: bool,
    force_build_flag: bool,
    print_only: bool,
    stdout: TextIO,
    stderr: TextIO,
) -> int:
    builder._emit_registry_action(
        f"lookup '{toolname}': not in registry; falling back to tool_paths.json",
        stderr,
        os.environ,
    )
    if resolved_bdir is None:
        _fx_error("No build directory found.", stderr)
        _fx_error(
            'Run "fx set" to create a new build directory, or specify one with --dir',
            stderr,
        )
        return 1

    if not (resolved_bdir / "fx.config").is_file():
        if not (resolved_bdir / "args.gn").is_file():
            _fx_error(
                f"Build directory missing or removed. ({resolved_bdir})", stderr
            )
            _fx_error(
                'run "fx set", or specify a build dir with --dir or "fx use"',
                stderr,
            )
            return 1
        regen_rc = _run_regenerator(
            fuchsia_dir,
            resolved_bdir,
            (),
            stdout=stderr if print_only else stdout,
            stderr=stderr,
        )
        if regen_rc != 0:
            return regen_rc

    _export_build_config_env(resolved_bdir)

    host_os = platform_vars.get("HOST_OS", "linux")
    host_cpu = platform_vars.get("HOST_CPU", "x64")
    try:
        gn_tool = _lookup_gn_tool_path(
            resolved_bdir, toolname, host_os, host_cpu, stderr=stderr
        )
    except _GnToolLookupError as exc:
        _fx_error(str(exc), stderr)
        return 1
    if gn_tool is None:
        return 1
    tool_rel_path, tool_label = gn_tool

    tool_full_path = resolved_bdir / tool_rel_path
    resolved_tool = pathlib.Path(os.path.realpath(str(tool_full_path)))
    if str(resolved_tool).startswith(
        (f"{fuchsia_dir}/prebuilt/", f"{fuchsia_dir.resolve()}/prebuilt/")
    ):
        try:
            ensure_prebuilts(fuchsia_dir, (str(resolved_tool),))
        except ValueError as exc:
            _fx_error(str(exc), stderr)
            return 1

    if not tool_full_path.is_file():
        if not _should_build_gn_tool(
            fuchsia_dir,
            no_build_flag=no_build_flag,
            force_build_flag=force_build_flag,
            stderr=stderr,
        ):
            _fx_error(
                f'Tool "{toolname}" is required by this command and has not been built.',
                stderr,
            )
            _fx_error(f"Please build it first: fx build {tool_label}", stderr)
            return 2
        print(
            f"Building required tool '{toolname}' from \"{tool_label}\"...",
            file=stderr,
        )
        build_rc = _run_gn_build_for_tool(
            fuchsia_dir, resolved_bdir, tool_label, stderr=stderr
        )
        if build_rc != 0:
            return build_rc

    if print_only:
        print(tool_full_path, file=stdout)
        return 0

    gn_env = _prepare_host_tool_env(
        fuchsia_dir, build_dir=resolved_bdir, inject_prebuilt_paths=1
    )
    return _run_subprocess(
        (str(tool_full_path), *tool_args),
        stdout=stdout,
        stderr=stderr,
        env=gn_env,
    )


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
            summary = entry.summary
            if entry.contrib:
                summary = f"(contrib) {summary}"
            if entry.deprecated:
                summary = f"(DEPRECATED) {summary}"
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
            summary = parsed_summary if parsed_summary is not None else ""
            if is_contrib:
                summary = f"(contrib) {summary}"
            if is_deprecated:
                summary = f"(DEPRECATED) {summary}"
            category = (
                parsed_category
                if parsed_category is not None
                else "unknown category"
            )
            by_cat.setdefault(category, []).append((display_name, summary))

    # 3. Python built-in commands (deduplicated against registered/legacy entries).
    for cmd_name, builtin_entry in sorted(BUILTINS.items()):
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
    resolved_bdir = resolve_build_dir(fuchsia_dir, build_dir_override)
    if resolved_bdir is not None:
        host_tools_dir = resolved_bdir / "host-tools"
        if host_tools_dir.is_dir():
            unannotated: list[str] = []
            with contextlib.suppress(OSError):
                for entry in sorted(
                    host_tools_dir.iterdir(), key=lambda p: p.name
                ):
                    try:
                        if not entry.is_file():
                            continue
                    except OSError:
                        continue
                    if not (
                        entry.name.endswith(".fx") or os.access(entry, os.X_OK)
                    ):
                        continue
                    base_name = entry.name.removesuffix(".fx")
                    if (
                        entry.name in known_cmd_names
                        or base_name in known_cmd_names
                    ):
                        continue
                    unannotated.append(entry.name)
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


def builtin(
    name: str,
    *,
    can_handle: Callable[[Sequence[str]], bool] | None = None,
    category: str | None = None,
    summary: str | None = None,
    help_text: str | None = None,
) -> Callable[[Callable[..., int]], Callable[..., int]]:
    """Register a Python function as an `fx` built-in subcommand."""

    def _decorator(fn: Callable[..., int]) -> Callable[..., int]:
        BUILTINS[name] = BuiltinCommand(
            name=name,
            handler=fn,
            can_handle=can_handle,
            category=category,
            summary=summary,
            help_text=help_text,
        )
        return fn

    return _decorator


def compute_platform_vars(fuchsia_dir: pathlib.Path) -> Mapping[str, str]:
    """Compute platform and PREBUILT_* variables from tools/devshell/lib/platform.sh."""
    host_os = "mac" if sys.platform == "darwin" else "linux"
    machine = platform.machine()
    host_cpu = "arm64" if machine in ("aarch64", "arm64") else "x64"
    text = _read_lib_text(fuchsia_dir, "platform.sh")
    parsed: Mapping[str, str] = (
        _parse_platform_vars(text, fuchsia_dir, host_os, host_cpu)
        if text
        else {}
    )
    if not parsed.get("PREBUILT_ALL_PATHS"):
        fallback_text = _read_lib_text(None, "platform.sh")
        if fallback_text:
            fallback_parsed = _parse_platform_vars(
                fallback_text, fuchsia_dir, host_os, host_cpu
            )
            parsed = {**fallback_parsed, **parsed}
    if not parsed:
        return {
            "FUCHSIA_DIR": str(fuchsia_dir),
            "HOST_OS": host_os,
            "HOST_CPU": host_cpu,
            "HOST_PLATFORM": f"{host_os}-{host_cpu}",
        }
    return parsed


def compute_prebuilt_all_paths(fuchsia_dir: pathlib.Path) -> str:
    """Compute the colon-separated PREBUILT_ALL_PATHS list from tools/devshell/lib/platform.sh."""
    return compute_platform_vars(fuchsia_dir).get("PREBUILT_ALL_PATHS", "")


def ensure_prebuilts(
    fuchsia_dir: pathlib.Path,
    items: Sequence[str],
) -> None:
    """Port of fx-ensure-prebuilt from tools/devshell/lib/fx-cmd-locator.sh."""
    if not items:
        raise ValueError("fx-ensure-prebuilt requires at least one argument")

    prebuilt_root_prefix = f"{fuchsia_dir}/prebuilt/"
    resolved_root_prefix = f"{fuchsia_dir.resolve()}/prebuilt/"
    packages_to_fetch: list[str] = []
    pending_env_vars: list[str] = []
    seen_env_vars: set[str] = set()

    for item in items:
        if not item:
            raise ValueError("Empty path passed to fx-ensure-prebuilt")
        if item.startswith(prebuilt_root_prefix):
            rel_path = f"prebuilt/{item[len(prebuilt_root_prefix) :]}"
        elif item.startswith(resolved_root_prefix):
            rel_path = f"prebuilt/{item[len(resolved_root_prefix) :]}"
        elif item.startswith("//prebuilt/"):
            rel_path = f"prebuilt/{item[len('//prebuilt/') :]}"
        elif item.startswith("prebuilt/"):
            rel_path = item
        else:
            raise ValueError(
                f"Invalid prebuilt path '{item}': paths passed to "
                "fx-ensure-prebuilt must be in //prebuilt"
            )

        env_var = "_FX_LOADED_DEP_" + _PREBUILT_DEP_SANITIZE_RE.sub(
            "_", rel_path
        )
        if os.environ.get(env_var) or env_var in seen_env_vars:
            continue
        seen_env_vars.add(env_var)
        pending_env_vars.append(env_var)
        packages_to_fetch.append(rel_path)

    for env_var in pending_env_vars:
        os.environ[env_var] = "1"

    if not packages_to_fetch:
        return

    log_flag = os.environ.get("FX_ON_DEMAND_PREBUILTS_LOG_FETCHES", "")
    if log_flag and log_flag not in ("0", "false"):
        out_dir = fuchsia_dir / "out"
        out_dir.mkdir(parents=True, exist_ok=True)
        log_file = out_dir / ".on-demand-fetch-log"
        with log_file.open("a", encoding="utf-8") as f:
            f.write(f"jiri fetch-package {' '.join(packages_to_fetch)}\n")


def resolve_legacy_exec_from_path(
    cmd_path_str: str,
    fuchsia_dir: pathlib.Path,
    build_dir: pathlib.Path | None,
) -> LegacyExecResolution:
    """Port of _resolve_exec_from_path from tools/devshell/lib/fx-cmd-locator.sh."""
    if not cmd_path_str:
        return LegacyExecResolution()

    base_path_str = (
        cmd_path_str[:-3] if cmd_path_str.endswith(".fx") else cmd_path_str
    )
    cmd_path = pathlib.Path(base_path_str)
    fx_file_path = pathlib.Path(f"{base_path_str}.fx")

    raw_prebuilts: list[str] = []
    for meta_file in (fx_file_path, cmd_path):
        raw_prebuilts.extend(
            _collect_raw_metadata_values("PREBUILTS", meta_file)
        )
    raw_execs = (
        _collect_raw_metadata_values("EXECUTABLE", fx_file_path)
        if fx_file_path.is_file()
        else ()
    )

    var_map: Mapping[str, str] | None = None
    host_tools_loaded = False
    host_tools_dir: str | None = None

    def _get_var_map() -> Mapping[str, str]:
        nonlocal var_map
        if var_map is None:
            platform_vars = compute_platform_vars(fuchsia_dir)
            var_map = {**os.environ, **platform_vars}
        return var_map

    def _get_host_tools_dir() -> str:
        nonlocal host_tools_loaded, host_tools_dir
        if not host_tools_loaded:
            if (
                build_dir is not None
                and build_dir.is_dir()
                and (build_dir / "host-tools").is_dir()
            ):
                host_tools_dir = str(build_dir / "host-tools")
            host_tools_loaded = True
        return host_tools_dir if host_tools_dir is not None else ""

    prebuilts: list[str] = []
    if raw_prebuilts:
        vars_ctx = _get_var_map()
        for raw_val in raw_prebuilts:
            for raw_tok in _PREBUILT_SPLIT_RE.split(raw_val.strip()):
                if not raw_tok:
                    continue
                expanded = _expand_metadata_vars(
                    raw_tok,
                    vars_ctx,
                    _get_host_tools_dir,
                    keep_unknown=False,
                )
                if expanded:
                    prebuilts.append(expanded)

    from_metadata_tokens: Sequence[str]
    if raw_execs:
        vars_ctx = _get_var_map()
        from_metadata_tokens = tuple(
            tok
            for raw_tok in raw_execs[0].split()
            if (
                tok := _expand_metadata_vars(
                    raw_tok,
                    vars_ctx,
                    _get_host_tools_dir,
                    keep_unknown=True,
                )
            )
        )
    else:
        from_metadata_tokens = ()

    target_exec = (
        from_metadata_tokens[0] if from_metadata_tokens else str(cmd_path)
    )

    if target_exec.startswith(
        (f"{fuchsia_dir}/prebuilt/", f"{fuchsia_dir.resolve()}/prebuilt/")
    ):
        prebuilts.append(target_exec)
    if prebuilts:
        try:
            ensure_prebuilts(fuchsia_dir, prebuilts)
        except ValueError as exc:
            raise LegacyExecError(str(exc)) from exc

    if from_metadata_tokens:
        if cmd_path.is_file():
            is_same = False
            if len(from_metadata_tokens) == 1:
                with contextlib.suppress(OSError):
                    is_same = os.path.samefile(target_exec, cmd_path)
            if not is_same:
                raise LegacyExecError(
                    f"Invalid {fx_file_path}: if both {cmd_path.name} "
                    "and EXECUTABLE metadata exist, they must point to the "
                    "same file"
                )
        exec_argv = from_metadata_tokens
    else:
        exec_argv = (str(cmd_path),)

    target_path = pathlib.Path(target_exec)
    if not (target_path.is_file() and os.access(target_path, os.X_OK)):
        return LegacyExecResolution(expected_exec=target_exec)
    return LegacyExecResolution(argv=exec_argv, expected_exec=target_exec)


@builtin(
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


@builtin(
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
    resolved = resolve_build_dir(fuchsia_dir, build_dir_override)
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


@builtin(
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
            return int(code) if isinstance(code, int) else 1


@builtin("help")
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
        out.write(_SHORT_USAGE)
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
        out.write(_SHORT_USAGE)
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

    resolved_bdir = resolve_build_dir(fuchsia_dir, build_dir_override)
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
    if kind in ("registered_script", "registered_target"):
        script_rel = str(resolved_cmd.script or "")
        target_label = str(resolved_cmd.target or "")
        inject_val = 1 if resolved_cmd.inject_prebuilt_paths else 0
        prebuilt_all_paths = os.environ.get(
            "PREBUILT_ALL_PATHS"
        ) or compute_prebuilt_all_paths(fuchsia_dir)
        existing_pythonpath = os.environ.get("PYTHONPATH", "")
        if existing_pythonpath:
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
        if script_rel:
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
        if target_label:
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
                str(resolved_cmd.summary or "")
                or f"registered host tool ({target_label})"
            )
            category = str(resolved_cmd.category or "")
            print(f"fx {display_cmd}: {summary}", file=out)
            if category:
                print(f"  Category: {category}", file=out)
            print(f"  Target: {target_label}\n", file=out)
            print(
                f"Run fx {display_cmd} --help to build and view full flag documentation.",
                file=out,
            )
            out.write(_format_global_options(display_cmd, fuchsia_dir))
            return 0
    elif kind in ("legacy_script", "legacy_fx_host_tool"):
        exec_path_str = str(resolved_cmd.exec_path or "")
        if exec_path_str:
            exec_path = pathlib.Path(exec_path_str)
            if exec_path.is_file():
                help_path = _resolve_legacy_help_path(exec_path)
                if _is_text_file(help_path):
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
        and (builtin_entry := BUILTINS.get(cmd_name)) is not None
        and builtin_entry.help_text is not None
    ):
        out.write(builtin_entry.help_text)
        out.write(_format_global_options(display_cmd, fuchsia_dir))
        return 0

    print(f"Command {display_cmd} not found. Try `fx help`", file=out)
    return 0


@builtin(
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

    parent_nodename: str | None = os.environ.get("FUCHSIA_NODENAME") or None
    parent_device_addr: str | None = (
        os.environ.get("FUCHSIA_DEVICE_ADDR") or None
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
        raw_build_dir = os.environ.get("_FX_BUILD_DIR") or None

    if raw_build_dir is None:
        current_bdir = resolve_build_dir(fuchsia_dir)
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
                _fx_error(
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
                _fx_error(str(exc), err)
                return 1
            if chosen_dir is None or not (
                selected_dir := chosen_dir.removesuffix(" (current)")
            ):
                _fx_error(
                    "No build directory picked. If you still want to change directories,\n"
                    "run this command again and select a directory.",
                    err,
                )
                return 1
            raw_build_dir = selected_dir
        else:
            _fx_info("listing build directories:", err)
            for bdir_item in possible_build_dirs:
                print(bdir_item, file=out)
            return 1

    # Strip trailing slashes to avoid writing out/foo/.device instead of out/foo.device.
    build_dir_display = raw_build_dir.rstrip("/")
    normalized_full = metadata.normalize_build_dir(
        fuchsia_dir, build_dir_display
    )
    if normalized_full is None or not (normalized_full / "args.gn").exists():
        _fx_error(f'"{build_dir_display}" is not a valid build dir.', err)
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
        regen_rc = _run_regenerator(
            fuchsia_dir, normalized_full, (), stdout=out, stderr=err
        )
        if regen_rc != 0:
            return regen_rc

    _export_build_config_env(normalized_full)

    symlinks_rc = _run_regenerator(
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
            _fx_info(
                f'The default device for {out_dir_rel} is "{build_dir_nodename}".',
                err,
            )
        else:
            _fx_info(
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
        _fx_warn(
            f"However, you've overridden this by setting {env_vars}.",
            err,
        )
        if build_dir_nodename is not None:
            _fx_warn(
                f'If you want to use "{build_dir_nodename}", please unset the '
                f"{env_var_names} environment variable.",
                err,
            )
        else:
            _fx_warn(
                f"If you want to use leave it unset, please unset the "
                f"{env_var_names} environment variable.",
                err,
            )
    return 0


@builtin(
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


@builtin(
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


@builtin(
    "host-tool",
    category="Run, inspect and debug",
    summary="run a host tool produced by the build",
    help_text=_HOST_TOOL_HELP,
)
def run_host_tool(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx host-tool`."""
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr

    no_build_flag = False
    force_build_flag = False
    print_only = False
    idx = 0
    while idx < len(args) and args[idx].startswith("-"):
        arg = args[idx]
        if arg in ("-h", "--help"):
            out.write(_HOST_TOOL_HELP)
            out.write("\nFor global options, try `fx help`.\n")
            return 0
        if arg == "--no-build":
            no_build_flag = True
            force_build_flag = False
            idx += 1
        elif arg == "--build":
            force_build_flag = True
            no_build_flag = False
            idx += 1
        elif arg == "--print":
            print_only = True
            idx += 1
        elif arg.startswith("--"):
            _fx_error(f"Unrecognized option: {arg}", err)
            out.write(_HOST_TOOL_HELP)
            out.write("\nFor global options, try `fx help`.\n")
            return 1
        else:
            _fx_error("Invalid syntax", err)
            out.write(_HOST_TOOL_HELP)
            out.write("\nFor global options, try `fx help`.\n")
            return 1

    if idx >= len(args):
        _fx_error("Invalid syntax", err)
        out.write(_HOST_TOOL_HELP)
        out.write("\nFor global options, try `fx help`.\n")
        return 1

    toolname = args[idx]
    tool_args = args[idx + 1 :]

    platform_vars = compute_platform_vars(fuchsia_dir)
    clang_dir = os.environ.get("PREBUILT_CLANG_DIR") or platform_vars.get(
        "PREBUILT_CLANG_DIR", ""
    )
    if clang_dir and clang_dir.startswith(
        (f"{fuchsia_dir}/prebuilt/", f"{fuchsia_dir.resolve()}/prebuilt/")
    ):
        try:
            ensure_prebuilts(fuchsia_dir, (clang_dir,))
        except ValueError as exc:
            _fx_error(str(exc), err)
            return 1

    try:
        reg_cmd = locator.resolve_command(
            fuchsia_dir,
            toolname,
            registered_only=True,
        )
    except registry.RegistryError as exc:
        _fx_error(str(exc), err)
        return 2

    resolved_bdir = resolve_build_dir(fuchsia_dir, build_dir_override)

    if reg_cmd.kind in (
        locator.CommandKind.REGISTERED_TARGET,
        locator.CommandKind.REGISTERED_SCRIPT,
    ):
        return _run_registered_host_tool(
            fuchsia_dir,
            toolname,
            reg_cmd,
            tool_args,
            resolved_bdir=resolved_bdir,
            no_build_flag=no_build_flag,
            force_build_flag=force_build_flag,
            print_only=print_only,
            stdout=out,
            stderr=err,
        )

    return _run_gn_host_tool(
        fuchsia_dir,
        toolname,
        tool_args,
        platform_vars,
        resolved_bdir=resolved_bdir,
        no_build_flag=no_build_flag,
        force_build_flag=force_build_flag,
        print_only=print_only,
        stdout=out,
        stderr=err,
    )
