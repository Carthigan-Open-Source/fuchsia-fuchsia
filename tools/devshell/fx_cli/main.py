#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Python CLI front door for `fx`."""

import contextlib
import dataclasses
import errno
import os
import pathlib
import re
import select
import shutil
import signal
import subprocess
import sys
import threading
import time
import types
from collections.abc import Mapping, Sequence
from typing import Callable, TextIO

# Bootstrap sys.path so direct invocation under PYTHONSAFEPATH=1 can import
# sibling modules from tools/devshell/fx_cli.
_SCRIPT_DIR = pathlib.Path(__file__).absolute().parent
if _SCRIPT_DIR.is_dir() and str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

import builder  # noqa: E402
import fx_builtins  # noqa: E402
import locator  # noqa: E402
import metrics  # noqa: E402
import registry  # noqa: E402
import suggestions  # noqa: E402

_DEBUGINFOD_PUBLIC_URL = "https://storage.googleapis.com/fuchsia-artifacts"
_INOTIFY_EXCLUDE_REGEX = r"/(\.|lock|compile_commands.json|lcov.info)"
_INOTIFY_BATCH_TIMEOUT_SEC = 0.01
_METADATA_VAR_REF_RE = re.compile(r"\$\{([^}]*)\}")
_VALID_ENV_VAR_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_PREBUILT_SPLIT_RE = re.compile(r"[\s,;]+")
_PREBUILT_DEP_SANITIZE_RE = re.compile(r"[^a-zA-Z0-9_]")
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


_FORWARDED_SIGNALS = tuple(
    sig
    for sig in (
        getattr(signal, "SIGTERM", None),
        getattr(signal, "SIGHUP", None),
    )
    if sig is not None
)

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

    if not os.environ.get("PYTHONPYCACHEPREFIX"):
        os.environ[
            "PYTHONPYCACHEPREFIX"
        ] = f"{os.environ['FUCHSIA_OUT_DIR']}/_build_caches/__pycache__"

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

    for opt_feat in fx_builtins.load_optional_features_meta(fuchsia_dir):
        disabled_var = f"FUCHSIA_DISABLED_{opt_feat.name}"
        if disabled_var not in os.environ:
            os.environ[disabled_var] = "0" if opt_feat.default_enabled else "1"
        else:
            os.environ[disabled_var] = (
                "0" if os.environ[disabled_var] != "1" else "1"
            )

    if parsed.invoker is not None:
        os.environ["FUCHSIA_FX_INVOKER"] = parsed.invoker

    if _is_invoked_by_agent(fuchsia_dir):
        if os.environ.get("FUCHSIA_DEVSHELL_VERBOSITY") != "1":
            os.environ["FX_BUILD_QUIET"] = "1"
        if not os.environ.get("FUCHSIA_FX_INVOKER"):
            os.environ["FUCHSIA_FX_INVOKER"] = "antigravity"

    os.environ["FX_ARGV"] = " ".join(argv)
    if parsed.command_name != "fx-reentry":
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


def _apply_registered_path(
    fuchsia_dir: pathlib.Path, inject_prebuilt_paths: int
) -> None:
    os.environ["FX_INJECT_PREBUILT_PATHS"] = (
        "1" if inject_prebuilt_paths else "0"
    )
    prebuilt_all_paths = fx_builtins.compute_prebuilt_all_paths(fuchsia_dir)
    current_path = os.environ.get("PATH", "")
    saved_prebuilt = os.environ.get("_FX_SAVED_PREBUILT_ALL_PATHS", "")
    os.environ["PATH"] = locator.compute_isolated_path(
        inject_prebuilt_paths=1 if inject_prebuilt_paths else 0,
        current_path=current_path,
        prebuilt_all_paths=prebuilt_all_paths,
        saved_prebuilt_all_paths=saved_prebuilt,
    )


class _LegacyExecError(Exception):
    """Raised when legacy metadata or prebuilt validation fails."""


@dataclasses.dataclass(frozen=True)
class _LegacyExecResolution:
    """Resolved executable command line and status from a legacy script or .fx file."""

    argv: Sequence[str] = ()
    expected_exec: str | None = None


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


def _ensure_prebuilts(
    fuchsia_dir: pathlib.Path,
    items: Sequence[str],
) -> None:
    """Port of fx-ensure-prebuilt from tools/devshell/lib/fx-cmd-locator.sh."""
    if not items:
        raise _LegacyExecError(
            "fx-ensure-prebuilt requires at least one argument"
        )

    prebuilt_root_prefix = f"{fuchsia_dir}/prebuilt/"
    packages_to_fetch: list[str] = []
    pending_env_vars: list[str] = []
    seen_env_vars: set[str] = set()

    for item in items:
        if not item:
            raise _LegacyExecError("Empty path passed to fx-ensure-prebuilt")
        if item.startswith(prebuilt_root_prefix):
            rel_path = f"prebuilt/{item[len(prebuilt_root_prefix) :]}"
        elif item.startswith("//prebuilt/"):
            rel_path = f"prebuilt/{item[len('//prebuilt/') :]}"
        elif item.startswith("prebuilt/"):
            rel_path = item
        else:
            raise _LegacyExecError(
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


def _resolve_legacy_exec_from_path(
    cmd_path_str: str,
    fuchsia_dir: pathlib.Path,
    build_dir: pathlib.Path | None,
) -> _LegacyExecResolution:
    """Port of _resolve_exec_from_path from tools/devshell/lib/fx-cmd-locator.sh."""
    if not cmd_path_str:
        return _LegacyExecResolution()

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
    host_tools_val = ""

    def _get_var_map() -> Mapping[str, str]:
        nonlocal var_map
        if var_map is None:
            platform_vars = fx_builtins.compute_platform_vars(fuchsia_dir)
            var_map = {**os.environ, **platform_vars}
        return var_map

    def _get_host_tools_dir() -> str:
        nonlocal host_tools_loaded, host_tools_val
        if not host_tools_loaded:
            if (
                build_dir is not None
                and build_dir.is_dir()
                and (build_dir / "host-tools").is_dir()
            ):
                host_tools_val = str(build_dir / "host-tools")
            host_tools_loaded = True
        return host_tools_val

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

    if target_exec.startswith(f"{fuchsia_dir}/prebuilt/"):
        prebuilts.append(target_exec)
    if prebuilts:
        _ensure_prebuilts(fuchsia_dir, prebuilts)

    if from_metadata_tokens:
        if cmd_path.is_file():
            is_same = False
            if len(from_metadata_tokens) == 1:
                with contextlib.suppress(OSError):
                    is_same = os.path.samefile(target_exec, cmd_path)
            if not is_same:
                raise _LegacyExecError(
                    f"Invalid {fx_file_path}: if both {cmd_path.name} "
                    "and EXECUTABLE metadata exist, they must point to the "
                    "same file"
                )
        exec_argv = from_metadata_tokens
    else:
        exec_argv = (str(cmd_path),)

    target_path = pathlib.Path(target_exec)
    if not (target_path.is_file() and os.access(target_path, os.X_OK)):
        return _LegacyExecResolution(expected_exec=target_exec)
    return _LegacyExecResolution(argv=exec_argv, expected_exec=target_exec)


def _emit_lookup_log(
    cmd_name: str,
    dispatch: locator.ResolvedCommand,
    stderr: TextIO,
    *,
    fuchsia_dir: pathlib.Path,
    explicit_vendor: str | None,
) -> None:
    env = os.environ
    if not builder._fx_registry_log_enabled(env):
        return
    kind = dispatch.kind
    vendor = str(dispatch.vendor or "")
    target = str(dispatch.target or "")
    script = str(dispatch.script or "")
    if kind == locator.CommandKind.REGISTERED_TARGET:
        if vendor:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': found in vendor '{vendor}' registry (mode=target, target={target})",
                stderr,
                env,
            )
        else:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': found in core registry (mode=target, target={target})",
                stderr,
                env,
            )
    elif kind == locator.CommandKind.REGISTERED_SCRIPT:
        if vendor:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': found in vendor '{vendor}' registry (mode=script, script={script})",
                stderr,
                env,
            )
        else:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': found in core registry (mode=script, script={script})",
                stderr,
                env,
            )
    elif kind in (
        locator.CommandKind.LEGACY_SCRIPT,
        locator.CommandKind.LEGACY_FX_HOST_TOOL,
    ):
        rel_exec = (
            builder._relative(pathlib.Path(dispatch.exec_path), fuchsia_dir)
            if dispatch.exec_path
            else ""
        )
        if explicit_vendor:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': not in vendor '{explicit_vendor}' registry; falling back to legacy vendor path {rel_exec}",
                stderr,
                env,
            )
        elif vendor:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': not in vendor registry; falling back to legacy vendor path {rel_exec}",
                stderr,
                env,
            )
        elif dispatch.mode == locator.ResolutionMode.LEGACY_HOST_TOOL:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': not in registry; falling back to legacy host-tools binary {rel_exec}",
                stderr,
                env,
            )
        else:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': not in registry; falling back to legacy path {rel_exec}",
                stderr,
                env,
            )
    elif kind == locator.CommandKind.NOT_FOUND:
        if explicit_vendor:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': not found in vendor '{explicit_vendor}' registry or legacy paths",
                stderr,
                env,
            )
        else:
            builder._emit_registry_action(
                f"lookup '{cmd_name}': not found in registry or legacy paths",
                stderr,
                env,
            )


def _normalize_returncode(returncode: int) -> int:
    return 128 + (-returncode) if returncode < 0 else returncode


def _is_text_script(path_str: str) -> bool:
    """Return True if path_str appears to be a text file (no NUL bytes in header)."""
    try:
        with open(path_str, "rb") as f:
            sample = f.read(256)
        return b"\x00" not in sample
    except OSError:
        return False


def _run_child_process(
    cmd_argv: Sequence[str],
    *,
    stdout: TextIO,
    stderr: TextIO,
) -> int:
    """Run cmd_argv as a child process, forwarding SIGTERM/SIGHUP if received."""
    proc: subprocess.Popen[str] | None = None
    prev_handlers: dict[
        int, Callable[[int, types.FrameType | None], object] | int | None
    ] = {}
    is_main_thread = threading.current_thread() is threading.main_thread()

    def _forward_signal(signum: int, _frame: object) -> None:
        if proc is not None and proc.poll() is None:
            with contextlib.suppress(ProcessLookupError):
                proc.send_signal(signum)

    try:
        if is_main_thread:
            for sig in _FORWARDED_SIGNALS:
                prev_handlers[sig] = signal.getsignal(sig)
                signal.signal(sig, _forward_signal)

        popen_stdout = stdout if stdout is sys.stdout else subprocess.PIPE
        popen_stderr = stderr if stderr is sys.stderr else subprocess.PIPE
        try:
            proc = subprocess.Popen(
                cmd_argv,
                stdout=popen_stdout,
                stderr=popen_stderr,
                text=True,
            )
        except OSError as exc:
            if exc.errno == errno.ENOEXEC and _is_text_script(cmd_argv[0]):
                # Match bash's ENOEXEC fallback for executable shell scripts
                # lacking a column-0 `#!` shebang (e.g. indented shebang).
                resolved_bash = shutil.which("bash")
                bash_bin = (
                    resolved_bash if resolved_bash is not None else "/bin/bash"
                )
                proc = subprocess.Popen(
                    (bash_bin, *cmd_argv),
                    stdout=popen_stdout,
                    stderr=popen_stderr,
                    text=True,
                )
            else:
                raise
        out_str, err_str = proc.communicate()
    except FileNotFoundError as exc:
        print(f"ERROR: Failed to execute {cmd_argv[0]}: {exc}", file=stderr)
        return 127
    except OSError as exc:
        print(f"ERROR: Failed to execute {cmd_argv[0]}: {exc}", file=stderr)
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

    if stdout is not sys.stdout and out_str:
        stdout.write(out_str)
    if stderr is not sys.stderr and err_str:
        stderr.write(err_str)
    return _normalize_returncode(proc.returncode)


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
) -> int | None:
    """Execute cmd_name directly in Python.

    Handles Python built-ins, commands registered in fx_host_tools.json,
    legacy devshell scripts, .fx metadata files, $build_dir/host-tools
    binaries, `fx vendor <v> <cmd>`, and unknown-command suggestions. Returns
    None only when a built-in declines handling (e.g. `fx help --full`) so the
    caller can hand off to //scripts/fx.
    """
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr

    # 1. Pure Python built-in subcommands registered via @fx_builtins.builtin
    builtin_cmd = fx_builtins.BUILTINS.get(cmd_name)
    if builtin_cmd is not None:
        if builtin_cmd.can_handle is not None and not builtin_cmd.can_handle(
            cmd_args
        ):
            return None
        if before_execute is not None:
            before_execute()
        return builtin_cmd.handler(
            fuchsia_dir,
            cmd_args,
            build_dir_override=build_dir_override,
            stdout=out,
            stderr=err,
        )

    # 2. Resolve subcommand (including `fx vendor <v> <cmd>`)
    vendor: str | None
    if (
        cmd_name == "vendor"
        and len(cmd_args) >= 2
        and bool(cmd_args[0])
        and bool(cmd_args[1])
        and not cmd_args[0].startswith("-")
        and not cmd_args[1].startswith("-")
    ):
        vendor = cmd_args[0]
        target_cmd = cmd_args[1]
        target_args = cmd_args[2:]
    else:
        vendor = None
        target_cmd = cmd_name
        target_args = cmd_args

    resolved_bdir = fx_builtins.resolve_build_dir(
        fuchsia_dir, build_dir_override
    )
    valid_bdir = (
        resolved_bdir
        if (resolved_bdir is not None and resolved_bdir.is_dir())
        else None
    )
    try:
        dispatch = locator.resolve_command(
            fuchsia_dir,
            target_cmd,
            build_dir=valid_bdir,
            vendor_name=vendor,
        )
    except registry.RegistryError as exc:
        print(f"ERROR: {exc}", file=err)
        return 2

    lookup_name = f"vendor {vendor} {target_cmd}" if vendor else target_cmd
    _emit_lookup_log(
        lookup_name,
        dispatch,
        err,
        fuchsia_dir=fuchsia_dir,
        explicit_vendor=vendor,
    )

    kind = dispatch.kind
    if kind == locator.CommandKind.NOT_FOUND:
        return suggestions.report_command_not_found(
            target_cmd,
            fuchsia_dir,
            build_dir=valid_bdir,
            vendor=vendor,
            stderr=err,
        )

    if kind in (
        locator.CommandKind.LEGACY_SCRIPT,
        locator.CommandKind.LEGACY_FX_HOST_TOOL,
    ):
        try:
            resolved_exec = _resolve_legacy_exec_from_path(
                str(dispatch.exec_path or ""),
                fuchsia_dir,
                valid_bdir,
            )
        except _LegacyExecError as exc:
            print(f"ERROR: {exc}", file=err)
            return 1
        if not resolved_exec.argv:
            return suggestions.report_command_not_found(
                target_cmd,
                fuchsia_dir,
                build_dir=valid_bdir,
                expected_exec=resolved_exec.expected_exec,
                vendor=vendor,
                stderr=err,
            )
        _apply_registered_path(fuchsia_dir, 1)
        if before_execute is not None:
            before_execute()
        return _run_child_process(
            (*resolved_exec.argv, *target_args), stdout=out, stderr=err
        )

    if kind == locator.CommandKind.REGISTERED_TARGET and valid_bdir is not None:
        os.environ["FUCHSIA_BUILD_DIR"] = str(valid_bdir)
        if not os.environ.get("FUCHSIA_NODENAME_SET_BY_FX_FLAG") and (
            not os.environ.get("FUCHSIA_NODENAME")
            or os.environ.get("FUCHSIA_NODENAME_IS_FROM_FILE") == "true"
        ):
            device_file = pathlib.Path(f"{valid_bdir}.device")
            if device_file.is_file():
                try:
                    os.environ["FUCHSIA_NODENAME"] = device_file.read_text(
                        encoding="utf-8"
                    ).strip()
                    os.environ["FUCHSIA_NODENAME_IS_FROM_FILE"] = "true"
                except OSError:
                    pass

    try:
        exec_path = builder.ensure_registered_host_tool(
            builder.BuildContext(
                fuchsia_dir=fuchsia_dir,
                build_dir=valid_bdir,
                stderr=err,
            ),
            target_cmd,
            target=str(dispatch.target or ""),
            script_rel=str(dispatch.script or ""),
            vendor=vendor,
            no_build=no_build,
            force_build=force_build,
        )
    except builder.HostToolBuildError as exc:
        builder.report_build_error(err, exc)
        if os.environ.get("FX_NO_BUILD_HOST_TOOL") != "1":
            for sub_arg in target_args:
                if sub_arg in ("--no-build", "--build"):
                    print(
                        f"WARNING: Note: '{sub_arg}' is a global fx option and must precede "
                        f"'{target_cmd}': fx {sub_arg} {target_cmd} ...",
                        file=err,
                    )
                    break
        return 1

    inject_flag = 1 if dispatch.inject_prebuilt_paths else 0
    _apply_registered_path(fuchsia_dir, inject_flag)

    if before_execute is not None:
        before_execute()

    cmd_argv = (
        (sys.executable, str(exec_path), *target_args)
        if str(exec_path).endswith(".py")
        else (str(exec_path), *target_args)
    )
    return _run_child_process(cmd_argv, stdout=out, stderr=err)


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

    Used when a built-in declines direct handling (e.g. `fx help --full` until
    full help rendering is migrated to Python). Because this is an exec rather
    than a subprocess, exit codes, signals, and TTY behaviour are identical to
    invoking scripts/fx directly.
    """
    os.environ["_FX_LEGACY_FALLBACK"] = "1"
    legacy_fx = fuchsia_dir / "scripts" / "fx"
    os.execv(str(legacy_fx), [str(legacy_fx), *argv])
    return 1


def run_fx_reentry(
    fuchsia_dir: pathlib.Path,
    argv: Sequence[str],
    *,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Handle `fx fx-reentry [-f] <cmd> [args...]`."""
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr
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
            stdout=out,
            stderr=err,
        )
        if rc is not None:
            return rc
    elif len(argv) == 1:
        print("ERROR: No command or function specified.", file=err)
        return 1

    reentry_script = fuchsia_dir / "scripts" / "fx-reentry"
    if reentry_script.is_file():
        return _run_child_process(
            (str(reentry_script), *argv), stdout=out, stderr=err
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

    if fuchsia_dir is None:
        env_fdir = (
            os.environ.get("_FX_TEST_FUCHSIA_DIR")
            or os.environ.get("FUCHSIA_DIR")
            or ""
        )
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

    orig_env = dict(os.environ)
    _apply_global_env(fuchsia_dir, parsed, raw_argv)

    if parsed.command_name == "fx-reentry":
        return run_fx_reentry(
            fuchsia_dir, parsed.command_args, stdout=out, stderr=err
        )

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

    # Built-in declined direct handling (e.g. `fx help --full`): hand off to
    # the bash dispatcher in //scripts/fx.
    os.environ.clear()
    os.environ.update(orig_env)
    os.environ["_FX_START_TIME_MICROS"] = str(start_time_micros)
    return exec_legacy_fx(fuchsia_dir, raw_argv)


if __name__ == "__main__":
    sys.exit(main())
