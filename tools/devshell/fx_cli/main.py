#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Python CLI front door for `fx`."""

import contextlib
import dataclasses
import os
import pathlib
import re
import select
import shutil
import subprocess
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from typing import TextIO

# Bootstrap sys.path so direct invocation under PYTHONSAFEPATH=1 can import
# sibling modules from tools/devshell/fx_cli.
_SCRIPT_DIR = pathlib.Path(__file__).absolute().parent
if _SCRIPT_DIR.is_dir() and str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

import fx_builtins  # noqa: E402
import metrics  # noqa: E402
import suggestions  # noqa: E402

_DEBUGINFOD_PUBLIC_URL = "https://storage.googleapis.com/fuchsia-artifacts"
_INOTIFY_EXCLUDE_REGEX = r"/(\.|lock|compile_commands.json|lcov.info)"
_INOTIFY_BATCH_TIMEOUT_SEC = 0.01
_PRE_RESOLVED_ENV_VARS = (
    "_FX_PRE_RESOLVED_CMD",
    "_FX_PRE_RESOLVED_KIND",
    "_FX_PRE_RESOLVED_VENDOR",
    "_FX_PRE_RESOLVED_EXEC",
    "_FX_PRE_RESOLVED_MODE",
)
_SHELL_VERSION_ENV_VARS = (
    "_FX_BASH_VERSION",
    "_FX_ZSH_VERSION",
)


def _clear_pre_resolved_env() -> None:
    """Remove any inherited pre-resolved dispatch handoff variables."""
    for key in _PRE_RESOLVED_ENV_VARS:
        os.environ.pop(key, None)


def _pop_shell_version_env() -> Mapping[str, str]:
    """Pop shell-version handoff variables so they do not leak to children."""
    shell_env: dict[str, str] = {}
    for key in _SHELL_VERSION_ENV_VARS:
        value = os.environ.pop(key, "")
        if value:
            shell_env[key] = value
    return shell_env


# Matches is-valid-device in tools/devshell/lib/vars.sh
# LINT.IfChange
_IPV4_PORT_RE = re.compile(
    r"^[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}(:[0-9]{1,5})?$"
)
_IPV6_BRACKET_RE = re.compile(
    r"^\[[0-9a-fA-F]{0,4}(:[0-9a-fA-F]{0,4}){2,7}(%[0-9a-zA-Z-]+)?\](:[0-9]{1,5})?$"
)
_IPV6_RAW_RE = re.compile(
    r"^[0-9a-fA-F]{0,4}(:[0-9a-fA-F]{0,4}){2,7}(%[0-9a-zA-Z-]+)?$"
)
_NODENAME_RE = re.compile(r"^([a-z0-9][.a-z0-9-]*)?(:[0-9]{1,5})?$")
_USB_OR_VSOCK_RE = re.compile(r"^(usb|vsock):cid:\d+$")
_SERIAL_OR_ID_RE = re.compile(r"^(serial|id):[A-Za-z0-9_.-]+$")
_UART_RE = re.compile(r"^uart:\S+$")
# LINT.ThenChange(//tools/devshell/lib/vars.sh)


_SHORT_USAGE = fx_builtins.SHORT_USAGE


class GlobalArgError(ValueError):
    """Raised when global fx flags are invalid."""

    def __init__(self, message: str, *, show_usage: bool = False) -> None:
        super().__init__(message)
        self.show_usage = show_usage


@dataclasses.dataclass(frozen=True)
class GlobalArgs:
    """Parsed global fx options and target subcommand."""

    build_dir: str | None = None
    target_device: str | None = None
    iterative: bool = False
    trace_x: bool = False
    trace_xx: bool = False
    no_build: bool = False
    force_build: bool = False
    feature_flags: Sequence[tuple[str, str]] = ()
    invoker: str | None = None
    command_name: str = "help"
    command_args: Sequence[str] = ()
    raw_global_args: Sequence[str] = ()


def _is_invoked_by_agent(fuchsia_dir: pathlib.Path) -> bool:
    return any(
        bool(os.environ.get(var))
        for var in fx_builtins.load_agent_env_vars(fuchsia_dir)
    )


def _check_running_on_supported_platform(stderr: TextIO) -> bool:
    """Check whether fx is running on a supported host OS."""
    if sys.platform == "darwin":
        print(
            "ERROR: This tool is no longer supported on macOS per go/fuchsia-on-mac.",
            file=stderr,
        )
        return False
    return True


def _check_running_in_agent_sandbox(stderr: TextIO) -> bool:
    """Check whether fx is running inside an agent sandbox and block execution."""
    if os.environ.get("ANTIGRAVITY_AGENT") != "1":
        return True
    # Antigravity's Linux sandbox creates /.sandbox on its private root tmpfs
    # and attaches seccomp filters. Requiring the /.sandbox marker avoids false
    # positives when an unsandboxed agent inherits a benign seccomp filter from
    # a parent process (such as process-wide W^X memory hardening).
    sandbox_marker = pathlib.Path(
        os.environ.get("_FX_SANDBOX_MARKER") or "/.sandbox"
    )
    if not sandbox_marker.is_dir():
        return True
    status_path = pathlib.Path(
        os.environ.get("_FX_PROC_STATUS") or "/proc/self/status"
    )
    if not status_path.is_file():
        return True
    try:
        content = status_path.read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return True
    if re.search(r"^Seccomp:\s*[1-9]", content, re.MULTILINE):
        print(
            "ERROR: Running fx in a sandboxed environment is not supported.",
            file=stderr,
        )
        print(
            "ERROR: Please re-run the command with 'BypassSandbox: true'.",
            file=stderr,
        )
        return False
    return True


def _apply_explicit_global_flags(
    fuchsia_dir: pathlib.Path, parsed: GlobalArgs
) -> None:
    """Apply only global flags explicitly passed on the fx command line."""
    if parsed.build_dir is not None:
        os.environ.pop("FUCHSIA_BUILD_DIR", None)
        bdir_clean = parsed.build_dir.rstrip("/")
        if bdir_clean.startswith("//"):
            os.environ[
                "_FX_BUILD_DIR"
            ] = f"{fuchsia_dir}/{bdir_clean.lstrip('/')}"
        else:
            os.environ["_FX_BUILD_DIR"] = bdir_clean
            os.environ["FUCHSIA_BUILD_DIR_FROM_FX"] = bdir_clean

    if parsed.target_device is not None:
        os.environ.pop("FUCHSIA_DEVICE_ADDR", None)
        os.environ.pop("FUCHSIA_NODENAME_IS_FROM_FILE", None)
        os.environ["FUCHSIA_NODENAME"] = parsed.target_device
        os.environ["_FX_NODENAME"] = parsed.target_device
        os.environ[
            "FUCHSIA_NODENAME_SET_BY_FX_FLAG"
        ] = "FUCHSIA_NODENAME_SET_BY_FX_FLAG"

    if parsed.iterative:
        os.environ["FUCHSIA_FX_ITERATIVE"] = "1"

    if parsed.trace_x:
        os.environ["FX_ENABLE_SHELL_TRACING"] = "true"
        os.environ["FUCHSIA_DEVSHELL_VERBOSITY"] = "1"

    if parsed.no_build:
        os.environ["FX_NO_BUILD_HOST_TOOL"] = "1"
        os.environ.pop("FX_FORCE_BUILD_HOST_TOOL", None)
        os.environ.pop("FX_FORCE_BUILD", None)
    elif parsed.force_build:
        os.environ["FX_FORCE_BUILD_HOST_TOOL"] = "1"
        os.environ.pop("FX_NO_BUILD_HOST_TOOL", None)
        os.environ.pop("FX_NO_BUILD", None)

    for mode, feat in parsed.feature_flags:
        os.environ[f"FX_ENABLE_{feat.upper()}"] = (
            "1" if mode == "enable" else "0"
        )
        os.environ[f"FUCHSIA_DISABLED_{feat}"] = (
            "0" if mode == "enable" else "1"
        )

    if parsed.invoker is not None:
        os.environ["FUCHSIA_FX_INVOKER"] = parsed.invoker


def _apply_global_env(
    fuchsia_dir: pathlib.Path, parsed: GlobalArgs, argv: Sequence[str]
) -> None:
    os.environ["FUCHSIA_DIR"] = str(fuchsia_dir)
    if not os.environ.get("FUCHSIA_OUT_DIR"):
        os.environ["FUCHSIA_OUT_DIR"] = str(fuchsia_dir / "out")
    os.environ.pop("PYTHONHOME", None)
    os.environ.pop("PYTHONSAFEPATH", None)
    existing_pythonpath = os.environ.get("PYTHONPATH", "")
    if existing_pythonpath:
        if str(fuchsia_dir) not in existing_pythonpath.split(":"):
            os.environ["PYTHONPATH"] = f"{fuchsia_dir}:{existing_pythonpath}"
    else:
        os.environ["PYTHONPATH"] = str(fuchsia_dir)
    os.environ["FX_CACHE_DIR"] = str(fuchsia_dir / ".fx")
    debuginfod_urls = os.environ.get("DEBUGINFOD_URLS", "")
    if _DEBUGINFOD_PUBLIC_URL not in debuginfod_urls:
        os.environ["DEBUGINFOD_URLS"] = (
            f"{debuginfod_urls} {_DEBUGINFOD_PUBLIC_URL}"
            if debuginfod_urls
            else _DEBUGINFOD_PUBLIC_URL
        )
    scripts_dir = str(fuchsia_dir / "scripts")
    current_path = os.environ.get("PATH", "")
    path_entries = [p for p in current_path.split(":") if p]
    if scripts_dir not in path_entries:
        os.environ["PATH"] = (
            f"{scripts_dir}:{current_path}" if current_path else scripts_dir
        )

    if not os.environ.get("PYTHONPYCACHEPREFIX"):
        os.environ[
            "PYTHONPYCACHEPREFIX"
        ] = f"{os.environ['FUCHSIA_OUT_DIR']}/_build_caches/__pycache__"

    _apply_explicit_global_flags(fuchsia_dir, parsed)

    for opt_feat in fx_builtins.load_optional_features_meta(fuchsia_dir):
        disabled_var = f"FUCHSIA_DISABLED_{opt_feat.name}"
        if disabled_var not in os.environ:
            os.environ[disabled_var] = "0" if opt_feat.default_enabled else "1"
        else:
            os.environ[disabled_var] = (
                "0" if os.environ[disabled_var] != "1" else "1"
            )

    if _is_invoked_by_agent(fuchsia_dir):
        if os.environ.get("FUCHSIA_DEVSHELL_VERBOSITY") != "1":
            os.environ["FX_BUILD_QUIET"] = "1"
        if not os.environ.get("FUCHSIA_FX_INVOKER"):
            os.environ["FUCHSIA_FX_INVOKER"] = "antigravity"

    os.environ["FX_ARGV"] = " ".join(argv)
    os.environ["FX_ENTRY_CMD"] = parsed.command_name
    os.environ["FX_ENTRY_ARGS"] = " ".join(parsed.command_args)


def _drain_inotify_batch(fd: int) -> None:
    """Drain subsequent inotifywait events arriving within 10ms (matching read -t .01)."""
    empty_fds: list[int] = []
    while True:
        ready, _, _ = select.select(
            [fd], empty_fds, empty_fds, _INOTIFY_BATCH_TIMEOUT_SEC
        )
        if not ready:
            break
        chunk = os.read(fd, 65536)
        if not chunk:
            break


def _run_iterative(
    fuchsia_dir: pathlib.Path,
    display_name: str,
    run_once: Callable[[], int],
    *,
    stdout: TextIO,
) -> int:
    """Monitor source changes with inotifywait and re-run run_once on modify events."""
    if shutil.which("inotifywait") is None:
        print("Missing inotifywait", file=stdout)
        print("Try: sudo apt-get install inotify-tools", file=stdout)
        return 1

    inotify_cmd = (
        "inotifywait",
        "-qrme",
        "modify",
        "--exclude",
        _INOTIFY_EXCLUDE_REGEX,
        str(fuchsia_dir),
        f"@{fuchsia_dir}/out",
        f"@{fuchsia_dir}/zircon/public",
    )
    proc = subprocess.Popen(
        inotify_cmd,
        stdout=subprocess.PIPE,
    )
    assert proc.stdout is not None
    fd = proc.stdout.fileno()
    try:
        while True:
            buf = b""
            while b"\n" not in buf:
                chunk = os.read(fd, 4096)
                if not chunk:
                    return 0
                buf += chunk

            _drain_inotify_batch(fd)

            print(
                f"---------------------------------- fx -i {display_name} ---------------------------------------",
                file=stdout,
                flush=True,
            )
            start_sec = int(time.time())
            if run_once() == 130:
                return 130
            end_sec = int(time.time())
            print(
                f"--- Done in {end_sec - start_sec} seconds",
                file=stdout,
                flush=True,
            )
    except KeyboardInterrupt:
        return 130
    finally:
        proc.stdout.close()
        proc.terminate()
        try:
            proc.wait(timeout=1.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def _dispatch_direct_command(
    fuchsia_dir: pathlib.Path,
    cmd_name: str,
    cmd_args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    no_build: bool | None = None,
    force_build: bool | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    before_execute: Callable[[], None] | None = None,
    exec_process: bool = False,
) -> int | None:
    """Execute cmd_name directly in Python.

    Handles Python built-ins, commands registered in fx_host_tools.json,
    legacy devshell scripts, .fx metadata files, $build_dir/host-tools
    binaries, `fx vendor <v> <cmd>`, and unknown-command suggestions. Returns
    None only when a built-in explicitly declines handling via `can_handle` so
    the caller can hand off to //scripts/fx.
    """
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr

    is_vendor_subcommand = (
        cmd_name == "vendor"
        and len(cmd_args) >= 2
        and bool(cmd_args[0])
        and bool(cmd_args[1])
        and not cmd_args[0].startswith("-")
        and not cmd_args[1].startswith("-")
    )

    # 1. Pure Python built-in subcommands registered via @fx_builtins.builtin.
    #    Keep `fx vendor <v> <cmd>` routing through step 2 below so it retains
    #    full dispatch (--no-build/--build, metrics, suggestions, and lookup
    #    logging) ahead of any `fx_host_tools.json` "vendor" entry.
    if not is_vendor_subcommand:
        builtin_cmd = fx_builtins.BUILTINS.get(cmd_name)
        if builtin_cmd is not None:
            if (
                builtin_cmd.can_handle is not None
                and not builtin_cmd.can_handle(cmd_args)
            ):
                return None
            if before_execute is not None:
                before_execute()
            if (
                exec_process
                and builtin_cmd.handler is fx_builtins.run_host_tool
            ):
                return fx_builtins.run_host_tool(
                    fuchsia_dir,
                    cmd_args,
                    build_dir_override=build_dir_override,
                    stdout=out,
                    stderr=err,
                    exec_process=True,
                )
            return builtin_cmd.handler(
                fuchsia_dir,
                cmd_args,
                build_dir_override=build_dir_override,
                stdout=out,
                stderr=err,
            )

    # 2. Resolve and execute subcommand (including `fx vendor <v> <cmd>`)
    vendor: str | None
    if is_vendor_subcommand:
        vendor = cmd_args[0]
        target_cmd = cmd_args[1]
        target_args = cmd_args[2:]
    else:
        vendor = None
        target_cmd = cmd_name
        target_args = cmd_args

    return fx_builtins.dispatch_subcommand(
        fuchsia_dir,
        target_cmd,
        target_args,
        vendor=vendor,
        build_dir_override=build_dir_override,
        no_build=no_build,
        force_build=force_build,
        stdout=out,
        stderr=err,
        before_execute=before_execute,
        on_not_found=lambda cmd, bdir, expected: (
            suggestions.report_command_not_found(
                cmd,
                fuchsia_dir,
                build_dir=bdir,
                expected_exec=expected,
                vendor=vendor,
                stderr=err,
            )
        ),
        exec_process=exec_process,
    )


def is_valid_device(device: str) -> bool:
    """Validate device target format matching is-valid-device in vars.sh."""
    # Empty target is valid (e.g. `fx -t ""` clears any default device).
    if not device:
        return True
    return bool(
        _IPV4_PORT_RE.match(device)
        or _IPV6_BRACKET_RE.match(device)
        or _IPV6_RAW_RE.match(device)
        or _NODENAME_RE.match(device)
        or _USB_OR_VSOCK_RE.match(device)
        or _SERIAL_OR_ID_RE.match(device)
        or _UART_RE.match(device)
    )


_GLOBAL_VALUE_FLAGS = frozenset(
    ("--dir", "-t", "--target", "--enable", "--disable", "--invoker")
)


def _missing_value_error(flag: str) -> GlobalArgError:
    if flag == "--dir":
        return GlobalArgError(
            "ERROR: Missing path to build directory for --dir argument",
            show_usage=True,
        )
    if flag in ("-t", "--target"):
        return GlobalArgError(
            f"ERROR: Missing device name for {flag} argument",
            show_usage=True,
        )
    return GlobalArgError(f"ERROR: Missing argument to {flag}", show_usage=True)


def parse_global_args(
    argv: Sequence[str], *, fuchsia_dir: pathlib.Path | None = None
) -> GlobalArgs:
    """Parse global fx flags preceding the subcommand name."""
    args = tuple(argv)
    build_dir: str | None = None
    target_device: str | None = None
    iterative = False
    trace_x = False
    trace_xx = False
    no_build = False
    force_build = False
    feature_flags: list[tuple[str, str]] = []
    invoker: str | None = None
    raw_global_args: list[str] = []
    valid_optional_features: frozenset[str] | None = None
    i = 0
    n = len(args)

    while i < n:
        arg = args[i]
        if arg == "--":
            raw_global_args.append(arg)
            i += 1
            break
        if arg in ("-h", "--help"):
            raw_global_args.append(arg)
            return GlobalArgs(
                build_dir=build_dir,
                target_device=target_device,
                iterative=iterative,
                trace_x=trace_x,
                trace_xx=trace_xx,
                no_build=no_build,
                force_build=force_build,
                feature_flags=tuple(feature_flags),
                invoker=invoker,
                command_name="help",
                command_args=args[i + 1 :],
                raw_global_args=tuple(raw_global_args),
            )
        if not arg.startswith("-"):
            break

        if arg == "-i":
            raw_global_args.append(arg)
            iterative = True
            i += 1
            continue
        if arg in ("-x", "-xx"):
            raw_global_args.append(arg)
            trace_x = True
            if arg == "-xx":
                trace_xx = True
            i += 1
            continue
        if arg in ("--no-build", "--build"):
            raw_global_args.append(arg)
            no_build = arg == "--no-build"
            force_build = arg == "--build"
            i += 1
            continue

        key, eq, inline_val = arg.partition("=")
        if key in _GLOBAL_VALUE_FLAGS:
            if eq:
                val = inline_val
                raw_global_args.append(arg)
                i += 1
            else:
                if i + 1 >= n:
                    raise _missing_value_error(key)
                val = args[i + 1]
                raw_global_args.extend((arg, val))
                i += 2

            if key == "--dir":
                if "out/" not in val and val != "out":
                    raise GlobalArgError(
                        "ERROR: Build directory (--dir BUILD_DIR) must be a subdirectory of $FUCHSIA_DIR/out.\n"
                        "Examples: fx --dir out/<folder> ..., fx --dir ~/fuchsia/out/<folder> ..."
                    )
                build_dir = val
            elif key in ("-t", "--target"):
                if not is_valid_device(val):
                    raise GlobalArgError(
                        f"ERROR: Invalid device: {val}. See valid values in 'fx help set-device'"
                    )
                target_device = val
            elif key in ("--enable", "--disable"):
                if valid_optional_features is None:
                    valid_optional_features = frozenset(
                        feat.name
                        for feat in fx_builtins.load_optional_features_meta(
                            fuchsia_dir
                        )
                    )
                if val not in valid_optional_features:
                    valid_str = " ".join(sorted(valid_optional_features))
                    raise GlobalArgError(
                        f'ERROR: Unknown feature "{val}". Valid values are: {valid_str}'
                    )
                feature_flags.append(
                    ("enable" if key == "--enable" else "disable", val)
                )
            elif key == "--invoker":
                invoker = val
            continue

        raise GlobalArgError(
            f"ERROR: Unknown global argument {arg}", show_usage=True
        )

    if i >= n:
        raise GlobalArgError("ERROR: Missing command name", show_usage=True)

    return GlobalArgs(
        build_dir=build_dir,
        target_device=target_device,
        iterative=iterative,
        trace_x=trace_x,
        trace_xx=trace_xx,
        no_build=no_build,
        force_build=force_build,
        feature_flags=tuple(feature_flags),
        invoker=invoker,
        command_name=args[i],
        command_args=args[i + 1 :],
        raw_global_args=tuple(raw_global_args),
    )


def exec_legacy_fx(fuchsia_dir: pathlib.Path, argv: Sequence[str]) -> int:
    """Replace this process with //scripts/fx in legacy fallback mode, passing argv through unchanged.

    Used when a built-in explicitly declines direct handling via `can_handle`.
    Because this is an exec rather than a subprocess, exit codes, signals, and
    TTY behaviour are identical to invoking scripts/fx directly.
    """
    os.environ["_FX_LEGACY_FALLBACK"] = "1"
    legacy_fx = fuchsia_dir / "scripts" / "fx"
    with fx_builtins.reset_exec_signals():
        os.execv(str(legacy_fx), [str(legacy_fx), *argv])
    return 1


def run_fx_reentry(
    fuchsia_dir: pathlib.Path,
    argv: Sequence[str],
    *,
    build_dir_override: str | None = None,
    no_build: bool | None = None,
    force_build: bool | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Handle `fx fx-reentry [-f] <cmd> [args...]`."""
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr
    should_exec = out is sys.stdout and err is sys.stderr
    _clear_pre_resolved_env()
    if not os.environ.get("FX_ENTRY_CMD"):
        print(
            "ERROR: Attempting to use fx-reentry without FX_ENTRY_CMD set. "
            "This could be an entry script defect.",
            file=err,
        )
        return 1
    if not argv:
        print("ERROR: No command or function specified.", file=err)
        return 1

    # If -f (function mode) is requested, delegate to scripts/fx-reentry
    if argv[0] != "-f":
        rc = _dispatch_direct_command(
            fuchsia_dir,
            argv[0],
            argv[1:],
            build_dir_override=build_dir_override,
            no_build=no_build,
            force_build=force_build,
            stdout=out,
            stderr=err,
            exec_process=should_exec,
        )
        if rc is not None:
            return rc
    elif len(argv) == 1:
        print("ERROR: No command or function specified.", file=err)
        return 1

    reentry_script = fuchsia_dir / "scripts" / "fx-reentry"
    if reentry_script.is_file():
        reentry_env = (
            os.environ | {"_FX_IN_REENTRY_EXEC": "1"}
            if argv[0] != "-f"
            else None
        )
        reentry_argv = (str(reentry_script), *argv)
        if should_exec:
            return fx_builtins.exec_subprocess(
                reentry_argv,
                stderr=err,
                env=reentry_env,
            )
        return fx_builtins.run_subprocess(
            reentry_argv,
            stdout=out,
            stderr=err,
            env=reentry_env,
            close_fds=False,
        )
    return 1


def main(
    argv: Sequence[str] | None = None,
    *,
    fuchsia_dir: pathlib.Path | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr
    raw_argv = tuple(sys.argv[1:] if argv is None else argv)

    env_start = os.environ.pop("_FX_START_TIME_MICROS", "")
    shell_version_env = _pop_shell_version_env()
    _clear_pre_resolved_env()
    try:
        start_time_micros = (
            int(env_start) if env_start else int(time.time() * 1_000_000)
        )
    except ValueError:
        start_time_micros = int(time.time() * 1_000_000)

    env_fdir = (
        os.environ.get("_FX_TEST_FUCHSIA_DIR")
        or os.environ.get("FUCHSIA_DIR")
        or ""
    )
    fuchsia_dir_was_none = fuchsia_dir is None
    if fuchsia_dir is None:
        if env_fdir:
            fuchsia_dir = pathlib.Path(env_fdir).resolve()
        else:
            fuchsia_dir = (
                pathlib.Path(__file__).resolve().parent.parent.parent.parent
            )

    try:
        parsed = parse_global_args(raw_argv, fuchsia_dir=fuchsia_dir)
    except GlobalArgError as exc:
        if exc.show_usage:
            out.write(_SHORT_USAGE)
        msg = str(exc).replace("$FUCHSIA_DIR", str(fuchsia_dir))
        print(msg, file=err)
        return 1

    if parsed.command_name == "fx-reentry":
        reentry_fdir = (
            pathlib.Path(env_fdir)
            if (fuchsia_dir_was_none and env_fdir)
            else fuchsia_dir
        )
        os.environ.setdefault("FUCHSIA_DIR", str(reentry_fdir))
        _apply_explicit_global_flags(reentry_fdir, parsed)
        return run_fx_reentry(
            reentry_fdir,
            parsed.command_args,
            build_dir_override=parsed.build_dir,
            no_build=True if parsed.no_build else None,
            force_build=True if parsed.force_build else None,
            stdout=out,
            stderr=err,
        )

    orig_env = dict(os.environ)
    _apply_global_env(fuchsia_dir, parsed, raw_argv)

    prior_call_stack = os.environ.get("FUCHSIA_METRICS_CALL_STACK", "")
    if parsed.command_name != "help":
        if not _check_running_on_supported_platform(stderr=err):
            return 1
        if not _check_running_in_agent_sandbox(stderr=err):
            return 1

    metrics_state: metrics.MetricsConfig | None = None
    executed_subcommand = False

    def _metrics_env() -> Mapping[str, str]:
        return (
            {**os.environ, **shell_version_env}
            if shell_version_env
            else os.environ
        )

    def _on_before_execute() -> None:
        nonlocal executed_subcommand, metrics_state
        executed_subcommand = True
        if parsed.command_name != "help":
            with contextlib.suppress(OSError):
                (fuchsia_dir / ".fx").mkdir(parents=True, exist_ok=True)
            try:
                metrics_state = metrics.init_command_metrics(
                    fuchsia_dir,
                    parsed.command_name,
                    parsed.command_args,
                    stderr=err,
                    env=_metrics_env(),
                )
            except (OSError, ValueError):
                metrics_state = None
            os.environ["FUCHSIA_METRICS_CALL_STACK"] = (
                f"{prior_call_stack} fx" if prior_call_stack else "fx"
            )
            if metrics_state is not None:
                with contextlib.suppress(OSError, ValueError):
                    metrics.spawn_command_start_metrics(
                        fuchsia_dir,
                        parsed.command_name,
                        parsed.command_args,
                        metrics_state,
                        env=_metrics_env(),
                    )

    def _invoke_direct(
        before_execute: Callable[[], None] | None = None,
    ) -> int | None:
        return _dispatch_direct_command(
            fuchsia_dir,
            parsed.command_name,
            parsed.command_args,
            build_dir_override=parsed.build_dir,
            no_build=True if parsed.no_build else None,
            force_build=True if parsed.force_build else None,
            stdout=out,
            stderr=err,
            before_execute=before_execute,
        )

    rc = _invoke_direct(before_execute=_on_before_execute)
    if rc is not None:
        if (
            executed_subcommand
            and parsed.iterative
            and rc != 130
            and parsed.command_name != "help"
        ):
            display_name = " ".join((parsed.command_name, *parsed.command_args))
            return _run_iterative(
                fuchsia_dir,
                display_name,
                lambda: rc_val
                if (rc_val := _invoke_direct()) is not None
                else 0,
                stdout=out,
            )
        if (
            executed_subcommand
            and parsed.command_name != "help"
            and metrics_state is not None
        ):
            end_time_micros = int(time.time() * 1_000_000)
            with contextlib.suppress(OSError, ValueError):
                metrics.spawn_command_finish_metrics(
                    fuchsia_dir,
                    parsed.command_name,
                    parsed.command_args,
                    start_time_micros,
                    end_time_micros,
                    rc,
                    metrics_state,
                    env=_metrics_env(),
                )
        return rc

    # Built-in declined direct handling via `can_handle`: hand off to the bash
    # dispatcher in //scripts/fx.
    os.environ.clear()
    os.environ.update(orig_env)
    os.environ["_FX_START_TIME_MICROS"] = str(start_time_micros)
    return exec_legacy_fx(fuchsia_dir, raw_argv)


if __name__ == "__main__":
    sys.exit(main())
