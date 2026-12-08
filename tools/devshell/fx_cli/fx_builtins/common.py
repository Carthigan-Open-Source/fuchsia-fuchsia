# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared registry, process, platform, and metadata helpers for fx built-ins."""

import contextlib
import dataclasses
import errno
import os
import pathlib
import platform
import re
import shutil
import signal
import subprocess
import sys
import threading
import types
from collections.abc import Mapping, Sequence
from typing import Callable, TextIO

import metadata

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
        if (m_assign := _PLATFORM_ASSIGN_RE.match(line)) is not None:
            var_name, val_template = m_assign.groups()
            if var_name.startswith("PREBUILT_"):
                env_vars[var_name] = _PLATFORM_VAR_REF_RE.sub(
                    lambda m: env_vars.get(m.group(1), ""), val_template
                )
            continue
        if (m_append := _PLATFORM_APPEND_RE.match(line)) is not None:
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
    get_host_tools_dir: Callable[[], str | None],
    *,
    keep_unknown: bool,
) -> str:
    """Expand `${VAR}` placeholders left-to-right without re-scanning values."""

    def _replace(match: re.Match[str]) -> str:
        var = match.group(1)
        if _VALID_ENV_VAR_RE.match(var):
            if var == "HOST_TOOLS_DIR":
                host_tools_dir = get_host_tools_dir()
                return host_tools_dir if host_tools_dir is not None else ""
            if (val := var_map.get(var)) is not None:
                return val
        return match.group(0) if keep_unknown else ""

    return _METADATA_VAR_REF_RE.sub(_replace, template)


def _normalize_returncode(returncode: int) -> int:
    return 128 + (-returncode) if returncode < 0 else returncode


OptionalFeature = metadata.OptionalFeature
load_agent_env_vars = metadata.load_agent_env_vars
load_optional_features_meta = metadata.load_optional_features_meta
resolve_build_dir = metadata.resolve_build_dir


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


def is_stderr_tty(stderr: TextIO) -> bool:
    """Return whether stderr should be treated as a TTY."""
    override = os.environ.get("_FX_TEST_STDERR_IS_TTY")
    if override == "1":
        return True
    if override == "0":
        return False
    try:
        return stderr.isatty()
    except (AttributeError, OSError, ValueError):
        return False


def fx_info(msg: str, stderr: TextIO) -> None:
    """Print an INFO message to stderr with optional TTY color."""
    if is_stderr_tty(stderr):
        print(f"\033[1;34mINFO:\033[0m {msg}", file=stderr)
    else:
        print(f"INFO: {msg}", file=stderr)


def fx_warn(msg: str, stderr: TextIO) -> None:
    """Print a WARNING message to stderr with optional TTY color."""
    if is_stderr_tty(stderr):
        print(f"\033[1;33mWARNING:\033[0m {msg}", file=stderr)
    else:
        print(f"WARNING: {msg}", file=stderr)


def fx_error(msg: str, stderr: TextIO) -> None:
    """Print an ERROR message to stderr with optional TTY color."""
    if is_stderr_tty(stderr):
        print(f"\033[1;31mERROR:\033[0m {msg}", file=stderr)
    else:
        print(f"ERROR: {msg}", file=stderr)


def is_invoked_by_agent(fuchsia_dir: pathlib.Path) -> bool:
    """Return whether any known coding-agent environment variable is set."""
    return any(
        bool(os.environ.get(var)) for var in load_agent_env_vars(fuchsia_dir)
    )


def is_text_file(path: pathlib.Path) -> bool:
    """Return whether path is readable and appears to be non-binary text."""
    try:
        with path.open("rb") as f:
            chunk = f.read(4096)
        return b"\x00" not in chunk
    except OSError:
        return False


def run_subprocess(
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
            if exc.errno == errno.ENOEXEC and is_text_file(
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
        fx_error(f"Failed to execute {cmd_argv[0]}: {exc}", stderr)
        return 127
    except OSError as exc:
        fx_error(f"Failed to execute {cmd_argv[0]}: {exc}", stderr)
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


def export_build_config_env(build_dir: pathlib.Path) -> None:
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
                        stripped_val = raw_val.strip()
                        val = (
                            stripped_val[1:-1]
                            if len(stripped_val) >= 2
                            and stripped_val[0] == stripped_val[-1]
                            and stripped_val[0] in ("'", '"')
                            else stripped_val
                        )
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


def run_regenerator(
    fuchsia_dir: pathlib.Path,
    build_dir: pathlib.Path,
    extra_args: Sequence[str],
    *,
    stdout: TextIO,
    stderr: TextIO,
) -> int:
    """Invoke build/regenerator for build_dir with optional extra arguments."""
    regenerator = fuchsia_dir / "build" / "regenerator"
    cmd_argv = (
        str(regenerator),
        f"--fuchsia-dir={fuchsia_dir}",
        f"--fuchsia-build-dir={build_dir}",
        *extra_args,
    )
    return run_subprocess(cmd_argv, stdout=stdout, stderr=stderr)


def compute_platform_vars(fuchsia_dir: pathlib.Path) -> Mapping[str, str]:
    """Compute platform and PREBUILT_* variables from tools/devshell/lib/platform.sh."""
    host_os = "mac" if sys.platform == "darwin" else "linux"
    machine = platform.machine()
    host_cpu = "arm64" if machine in ("aarch64", "arm64") else "x64"
    text = metadata.read_lib_text(fuchsia_dir, "platform.sh")
    initial_parsed: Mapping[str, str] = (
        _parse_platform_vars(text, fuchsia_dir, host_os, host_cpu)
        if text
        else {}
    )
    if initial_parsed.get("PREBUILT_ALL_PATHS"):
        parsed = initial_parsed
    elif fallback_text := metadata.read_lib_text(None, "platform.sh"):
        fallback_parsed = _parse_platform_vars(
            fallback_text, fuchsia_dir, host_os, host_cpu
        )
        parsed = {**fallback_parsed, **initial_parsed}
    else:
        parsed = initial_parsed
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

    def _get_host_tools_dir() -> str | None:
        nonlocal host_tools_loaded, host_tools_dir
        if not host_tools_loaded:
            if (
                build_dir is not None
                and build_dir.is_dir()
                and (build_dir / "host-tools").is_dir()
            ):
                host_tools_dir = str(build_dir / "host-tools")
            host_tools_loaded = True
        return host_tools_dir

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
