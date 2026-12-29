# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Helpers and lifecycle management for temporary Fuchsia GCE targets."""

import asyncio
import atexit
import contextlib
import dataclasses
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import typing
import uuid
from collections.abc import Awaitable, Callable, Mapping, Sequence

import args
import async_utils.command as command
import environment
import event
import execution

# Subprocess and probe timeout constants in seconds.
START_TIMEOUT_SECONDS: float = 900.0
TARGET_WAIT_TIMEOUT_SECONDS: float = 120.0
STOP_TIMEOUT_SECONDS: float = 120.0
PROBE_TIMEOUT_SECONDS: float = 30.0

TEMPORARY_GCE_NAME_ENV = "FX_TEMPORARY_GCE_NAME"
FALLBACK_PB_NAME = "minimal.x64"
FALLBACK_PB_LABEL = "//products/minimal:product_bundle.x64"
FFX_BUILD_DIR_CONFIG_LABEL = "//src/developer/ffx:ffx_build_dir_config_file"
LOOPBACK_SERVE_ADDRESS = "127.0.0.1"

_FFX_CONFIG_NOT_FOUND_EXIT_CODE = 2
_TUNNEL_SUPERVISOR_MARKER = "gce-tunnel-supervisor"
_TUNNEL_SUPERVISOR_MARKER_BYTES = _TUNNEL_SUPERVISOR_MARKER.encode("utf-8")


def set_target_nodename(nodename: str | None) -> None:
    """Set or clear FUCHSIA_NODENAME and clear FUCHSIA_NODENAME_IS_FROM_FILE."""
    if nodename:
        os.environ["FUCHSIA_NODENAME"] = nodename
    else:
        os.environ.pop("FUCHSIA_NODENAME", None)
    os.environ.pop("FUCHSIA_NODENAME_IS_FROM_FILE", None)


@dataclasses.dataclass(frozen=True)
class GceStartResult:
    """Parsed JSON output from `ffx --machine json gce start`."""

    name: str
    ssh_port: int | None = None


@dataclasses.dataclass(frozen=True)
class ResolvedGceName:
    """Resolved GCE instance name and whether it was randomly auto-generated."""

    name: str
    is_auto_generated: bool


@dataclasses.dataclass(frozen=True)
class GceInstanceMetadata:
    """Parsed active instance metadata from a `gce.instance_dir/*.json` file."""

    instance_name: str
    pid: int
    ssh_port: int
    serial_number: str | None = None
    enable_nested_virtualization: bool | None = None


@dataclasses.dataclass
class GceInvocationState:
    """Tracks state for an invocation-scoped temporary GCE target."""

    instance_name: str
    instance_dir: tempfile.TemporaryDirectory[str]
    exec_env: environment.ExecutionEnvironment
    teardown_on_exit: bool = False
    reused_existing: bool = False
    atexit_registered: bool = False


def parse_gce_start_result(stdout: str) -> GceStartResult | None:
    """Parse machine JSON output from `ffx --machine json gce start`."""
    try:
        data = json.loads(stdout.strip())
    except (ValueError, TypeError):
        return None
    if not isinstance(data, dict):
        return None

    name = data.get("name")
    if not isinstance(name, str) or not name.strip():
        return None

    raw_port = (
        data.get("sshPort") if "sshPort" in data else data.get("ssh_port")
    )
    ssh_port: int | None
    if raw_port is None:
        ssh_port = None
    elif (
        isinstance(raw_port, int)
        and not isinstance(raw_port, bool)
        and 1 <= raw_port <= 65535
    ):
        ssh_port = raw_port
    else:
        return None

    return GceStartResult(
        name=name.strip(),
        ssh_port=ssh_port,
    )


def sanitize_rfc1035_name(raw: str) -> str | None:
    """Normalize an arbitrary string into a valid RFC 1035 label (<= 63 chars)."""
    if args.is_valid_rfc1035_name(raw):
        return raw

    sanitized = re.sub(r"[^a-z0-9]+", "-", raw.lower()).strip("-")
    if not sanitized:
        return None
    if not sanitized[0].isalpha():
        sanitized = f"gce-{sanitized}"
    if len(sanitized) > 63:
        digest = hashlib.sha256(raw.encode("utf-8")).hexdigest()[:8]
        prefix = sanitized[: 63 - 1 - len(digest)].rstrip("-")
        sanitized = f"{prefix}-{digest}"
    return sanitized if args.is_valid_rfc1035_name(sanitized) else None


def resolve_temporary_gce_name(
    flags: args.Flags, exec_env: environment.ExecutionEnvironment
) -> ResolvedGceName:
    """Resolve the GCE instance name for a temporary GCE target.

    Precedence:
      1. `--temporary-gce-name` flag.
      2. `FX_TEMPORARY_GCE_NAME` environment variable (RFC 1035 validated).
      3. In `session` lifetime: workspace directory name when the canonical
         `fuchsia_dir` lives under `<...>/fuchsia-workspaces/<workspace>/...`,
         or a deterministic hash of `os.path.realpath(exec_env.fuchsia_dir)`.
      4. In `invocation` lifetime: unique random `fxtest-gce-<hex>` name.
    """
    if flags.temporary_gce_name:
        return ResolvedGceName(
            name=flags.temporary_gce_name, is_auto_generated=False
        )

    env_name = os.environ.get(TEMPORARY_GCE_NAME_ENV)
    if env_name is not None:
        stripped = env_name.strip()
        if not args.is_valid_rfc1035_name(stripped):
            raise ValueError(
                f"{TEMPORARY_GCE_NAME_ENV} must be a valid RFC 1035 label "
                f"(got {env_name!r})."
            )
        return ResolvedGceName(name=stripped, is_auto_generated=False)

    if flags.temporary_target_lifetime is args.TemporaryTargetLifetime.SESSION:
        real_fuchsia_dir = os.path.realpath(exec_env.fuchsia_dir)
        parent_dir = os.path.dirname(real_fuchsia_dir)
        grandparent_dir = os.path.dirname(parent_dir)
        if os.path.basename(grandparent_dir) == "fuchsia-workspaces":
            workspace_name = os.path.basename(parent_dir)
            if sanitized := sanitize_rfc1035_name(workspace_name):
                return ResolvedGceName(name=sanitized, is_auto_generated=False)
        digest = hashlib.sha256(real_fuchsia_dir.encode("utf-8")).hexdigest()[
            :12
        ]
        return ResolvedGceName(
            name=f"fxtest-gce-{digest}", is_auto_generated=False
        )

    return ResolvedGceName(
        name=f"fxtest-gce-{uuid.uuid4().hex[:12]}", is_auto_generated=True
    )


def strip_gn_toolchain(label: str) -> str:
    """Strip a trailing GN toolchain qualifier `(//...)` from a label."""
    idx = label.find("(")
    return label[:idx] if idx != -1 and label.endswith(")") else label


def parse_ffx_config_string(stdout: str) -> str | None:
    """Parse stdout from `ffx config get <key>` into a non-empty string or None."""
    text = stdout.strip()
    if not text:
        return None
    try:
        parsed = json.loads(text)
    except ValueError:
        unquoted = text.strip('"').strip()
        return None if not unquoted or unquoted == "null" else unquoted
    if isinstance(parsed, str):
        stripped = parsed.strip()
        return stripped or None
    return None


def product_bundle_exists(path: str) -> bool:
    """Return True if `path` contains (or is) an existing `product_bundle.json`."""
    return os.path.isfile(os.path.join(path, "product_bundle.json")) or (
        os.path.basename(path) == "product_bundle.json" and os.path.isfile(path)
    )


def resolve_product_bundle_dir(
    exec_env: environment.ExecutionEnvironment, configured_path: str
) -> str:
    """Resolve a configured `product.path` relative to `out_dir` or `fuchsia_dir`."""
    if os.path.isabs(configured_path):
        return os.path.normpath(configured_path)
    out_candidate = os.path.normpath(
        os.path.join(exec_env.out_dir, configured_path)
    )
    if product_bundle_exists(out_candidate):
        return out_candidate
    root_candidate = os.path.normpath(
        os.path.join(exec_env.fuchsia_dir, configured_path)
    )
    if product_bundle_exists(root_candidate):
        return root_candidate
    return out_candidate


def load_product_bundles_manifest(
    out_dir: str,
) -> Sequence[Mapping[str, typing.Any]]:
    """Load `<out_dir>/product_bundles.json`, returning an empty tuple on error."""
    manifest_path = os.path.join(out_dir, "product_bundles.json")
    try:
        with open(manifest_path, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        return ()
    if not isinstance(data, list):
        return ()
    return tuple(entry for entry in data if isinstance(entry, dict))


def select_suggested_product_bundle(
    bundles: Sequence[Mapping[str, typing.Any]],
) -> tuple[str, str]:
    """Select the best `(name, label)` product bundle suggestion from `product_bundles.json`.

    Preference order:
      1. `minimal.x64` if present with a valid label.
      2. Any `minimal.*` entry (e.g. `minimal.arm64`) with a valid label.
      3. The first entry with a valid non-empty `name` and `label`.
      4. Hardcoded `minimal.x64` fallback when the manifest is empty or unreadable.
    """
    valid_entries = tuple(
        (str(entry["name"]), strip_gn_toolchain(str(entry["label"])))
        for entry in bundles
        if isinstance(entry.get("name"), str)
        and entry["name"]
        and isinstance(entry.get("label"), str)
        and entry["label"]
    )
    for name, label in valid_entries:
        if name == FALLBACK_PB_NAME:
            return (name, label)
    for name, label in valid_entries:
        if name.startswith("minimal."):
            return (name, label)
    if valid_entries:
        return valid_entries[0]
    return (FALLBACK_PB_NAME, FALLBACK_PB_LABEL)


def format_missing_product_bundle_error(
    out_dir: str,
    configured_path: str | None,
    resolved_path: str | None = None,
) -> str:
    """Build an actionable fail-fast error message when no built product bundle is ready."""
    bundles = load_product_bundles_manifest(out_dir)
    pb_name, pb_label = select_suggested_product_bundle(bundles)

    if configured_path:
        norm_configured = os.path.normpath(configured_path)
        real_configured = (
            os.path.realpath(configured_path)
            if os.path.isabs(configured_path)
            else None
        )
        real_resolved = (
            os.path.realpath(resolved_path) if resolved_path else None
        )
        matched_label: str | None = None
        for entry in bundles:
            entry_label = entry.get("label")
            if not isinstance(entry_label, str) or not entry_label:
                continue
            for key in ("path", "json"):
                entry_val = entry.get(key)
                if not isinstance(entry_val, str) or not entry_val:
                    continue
                norm_entry = os.path.normpath(entry_val)
                real_entry = os.path.realpath(os.path.join(out_dir, entry_val))
                if (
                    norm_entry == norm_configured
                    or (
                        real_configured is not None
                        and real_entry == real_configured
                    )
                    or (
                        real_resolved is not None
                        and real_entry == real_resolved
                    )
                ):
                    matched_label = strip_gn_toolchain(entry_label)
                    break
            if matched_label is not None:
                break

        if matched_label is not None:
            return (
                f"Configured product bundle at '{configured_path}' is not built "
                f"(missing product_bundle.json). Build it first with:\n"
                f"  fx build {matched_label}"
            )
        return (
            f"Configured product bundle at '{configured_path}' is not built "
            f"(missing product_bundle.json). Build the configured product bundle "
            f"target, or select and build one with:\n"
            f"  fx set-main-pb {pb_name} && "
            f"fx build {pb_label} {FFX_BUILD_DIR_CONFIG_LABEL}"
        )

    return (
        "No product bundle is configured in ffx (`product.path` is unset or empty), "
        "which is required to start a temporary GCE target. Select and build one "
        "first with:\n"
        f"  fx set-main-pb {pb_name} && fx build {pb_label} {FFX_BUILD_DIR_CONFIG_LABEL}"
    )


def extract_ffx_error_detail(
    output: command.CommandOutput | None,
) -> str | None:
    """Extract an actionable error message from a failed `ffx` command."""
    if output is None:
        return None
    if output.was_timeout:
        return "command timed out"

    stdout = output.stdout.strip()
    if stdout:
        try:
            parsed = json.loads(stdout)
        except ValueError:
            parsed = None
        if isinstance(parsed, dict):
            top_message = parsed.get("message")
            if isinstance(top_message, str) and top_message.strip():
                return top_message.strip()
            for key in ("user_error", "unexpected_error", "bug"):
                envelope = parsed.get(key)
                if isinstance(envelope, dict):
                    message = envelope.get("message")
                    if isinstance(message, str) and message.strip():
                        return message.strip()

    stderr = output.stderr.strip()
    if stderr:
        return stderr
    if stdout:
        return stdout
    return None


async def check_product_bundle_ready(
    exec_env: environment.ExecutionEnvironment,
    recorder: event.EventRecorder,
) -> str | None:
    """Verify that a built product bundle is configured before starting a GCE target.

    Distinguishes `ffx config get` exit code 2 (key not found, which maps to
    `fx set-main-pb` advice) from timeouts and other non-zero exit codes.

    Returns:
        str | None: An actionable error message if no built product bundle is
            available or config lookup failed, or None if ready.
    """
    output = await execution.run_command(
        *exec_env.fx_cmd_line("ffx", "config", "get", "product.path"),
        recorder=recorder,
        quiet_mode=True,
        timeout=PROBE_TIMEOUT_SECONDS,
    )
    if output is None:
        return (
            "Failed to query configured product bundle path via "
            "`ffx config get product.path`."
        )
    if output.was_timeout:
        return (
            "Timed out querying configured product bundle path via "
            "`ffx config get product.path`."
        )
    if output.return_code == _FFX_CONFIG_NOT_FOUND_EXIT_CODE:
        return format_missing_product_bundle_error(exec_env.out_dir, None)
    if output.return_code != 0:
        detail = extract_ffx_error_detail(output)
        if detail:
            return (
                "Failed to query configured product bundle path via "
                f"`ffx config get product.path` (exit code {output.return_code}): "
                f"{detail}"
            )
        return (
            "Failed to query configured product bundle path via "
            f"`ffx config get product.path` (exit code {output.return_code})."
        )

    configured_path = parse_ffx_config_string(output.stdout)
    if not configured_path:
        return format_missing_product_bundle_error(exec_env.out_dir, None)

    resolved_path = resolve_product_bundle_dir(exec_env, configured_path)
    if product_bundle_exists(resolved_path):
        return None

    return format_missing_product_bundle_error(
        exec_env.out_dir, configured_path, resolved_path
    )


def is_pid_running(pid: int) -> bool:
    """Return True if `pid` refers to a live (non-zombie) host process."""
    if isinstance(pid, bool) or pid <= 0:
        return False
    if sys.platform.startswith("linux"):
        try:
            with open(
                f"/proc/{pid}/stat", encoding="utf-8", errors="replace"
            ) as f:
                stat_text = f.read()
        except FileNotFoundError:
            return False
        except OSError:
            pass
        else:
            # Field 2 (comm) is wrapped in parentheses and may contain spaces/parens.
            after_comm = stat_text.rsplit(")", 1)[-1].lstrip()
            if after_comm.startswith("Z"):
                return False
    try:
        os.kill(pid, 0)
        return True
    except PermissionError:
        return True
    except OSError:
        return False


def is_gce_tunnel_supervisor_pid(pid: int) -> bool:
    """Verify `pid` is a live `gce-tunnel-supervisor` process before signaling it.

    Guards against PID reuse by checking the process command line for the
    `gce-tunnel-supervisor` argv marker set by `ffx_gce::GceTunnel`.
    """
    if isinstance(pid, bool) or pid <= 0 or pid == os.getpid():
        return False
    if sys.platform.startswith("linux"):
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                cmdline = f.read()
        except OSError:
            return False
        if not cmdline:
            return False
        return _TUNNEL_SUPERVISOR_MARKER_BYTES in cmdline.split(b"\x00")
    try:
        result = subprocess.run(
            ["ps", "-p", str(pid), "-o", "args="],
            capture_output=True,
            text=True,
            check=False,
            timeout=2.0,
        )
    except Exception:
        return False
    else:
        return (
            result.returncode == 0
            and _TUNNEL_SUPERVISOR_MARKER in result.stdout
        )


def _iter_instance_json_dicts(
    instance_dir: str,
) -> Sequence[Mapping[str, typing.Any]]:
    """Read direct child `.json` object payloads from a `gce.instance_dir`."""
    entries: list[dict[str, typing.Any]] = []
    try:
        dir_entries = list(os.scandir(instance_dir))
    except OSError:
        return ()

    for entry in dir_entries:
        if not entry.name.endswith(".json") or not entry.is_file():
            continue
        try:
            with open(entry.path, encoding="utf-8") as f:
                parsed = json.load(f)
        except (OSError, ValueError):
            continue
        if isinstance(parsed, dict):
            entries.append(parsed)
    return tuple(entries)


def read_active_gce_instances(
    instance_dir: str,
) -> Sequence[GceInstanceMetadata]:
    """Return active GCE instances whose tunnel supervisor PID is currently running."""
    active: list[GceInstanceMetadata] = []
    for data in _iter_instance_json_dicts(instance_dir):
        raw_name = (
            data.get("instance_name")
            if "instance_name" in data
            else data.get("instance")
        )
        raw_pid = data.get("pid")
        raw_port = (
            data.get("ssh_port") if "ssh_port" in data else data.get("port")
        )
        raw_serial = data.get("serial_number")
        if (
            not isinstance(raw_name, str)
            or not raw_name.strip()
            or not isinstance(raw_pid, int)
            or isinstance(raw_pid, bool)
            or raw_pid <= 0
            or not isinstance(raw_port, int)
            or isinstance(raw_port, bool)
            or not (1 <= raw_port <= 65535)
        ):
            continue
        if not is_pid_running(raw_pid):
            continue
        serial_number = (
            raw_serial.strip()
            if isinstance(raw_serial, str) and raw_serial.strip()
            else None
        )
        raw_nested = data.get("enable_nested_virtualization")
        enable_nested_virtualization = (
            raw_nested if isinstance(raw_nested, bool) else None
        )
        active.append(
            GceInstanceMetadata(
                instance_name=raw_name.strip(),
                pid=raw_pid,
                ssh_port=raw_port,
                serial_number=serial_number,
                enable_nested_virtualization=enable_nested_virtualization,
            )
        )
    return tuple(active)


def terminate_recorded_tunnels(instance_dir: str | None) -> Sequence[int]:
    """Terminate any live `gce-tunnel-supervisor` processes recorded in `instance_dir`.

    Returns the PIDs signaled with SIGTERM.
    """
    if not instance_dir:
        return ()
    terminated: list[int] = []
    seen_pids: set[int] = set()
    for data in _iter_instance_json_dicts(instance_dir):
        raw_pid = data.get("pid")
        if (
            not isinstance(raw_pid, int)
            or isinstance(raw_pid, bool)
            or raw_pid <= 0
            or raw_pid in seen_pids
        ):
            continue
        seen_pids.add(raw_pid)
        if not is_gce_tunnel_supervisor_pid(raw_pid):
            continue
        try:
            pgid = os.getpgid(raw_pid)
        except OSError:
            continue
        if pgid == raw_pid and pgid != os.getpgrp():
            with contextlib.suppress(OSError):
                os.killpg(pgid, signal.SIGTERM)
                terminated.append(raw_pid)
        elif raw_pid != os.getpid():
            with contextlib.suppress(OSError):
                os.kill(raw_pid, signal.SIGTERM)
                terminated.append(raw_pid)
    return tuple(terminated)


def has_gce_instance_metadata(instance_dir: str | None) -> bool:
    """Return True if an isolated `gce.instance_dir` contains any committed metadata files."""
    if not instance_dir:
        return False
    try:
        return any(
            entry.name.endswith(".json") and entry.is_file()
            for entry in os.scandir(instance_dir)
        )
    except OSError:
        return False


def matches_gce_instance(target: str, instance: GceInstanceMetadata) -> bool:
    """Return True if a selected target specifier matches `instance`."""
    normalized = target.strip()
    if not normalized:
        return False
    if normalized == instance.instance_name:
        return True
    if normalized == f"{LOOPBACK_SERVE_ADDRESS}:{instance.ssh_port}":
        return True
    if (
        instance.serial_number is not None
        and normalized == instance.serial_number
    ):
        return True
    return False


def _device_has_loopback_port(
    device: Mapping[str, typing.Any], ssh_port: int
) -> bool:
    """Return True if an `ffx target list` JSON entry advertises `127.0.0.1:<ssh_port>`."""
    addresses = device.get("addresses")
    if not isinstance(addresses, list):
        return False
    for addr in addresses:
        if not isinstance(addr, Mapping):
            continue
        if (
            addr.get("ip") == LOOPBACK_SERVE_ADDRESS
            and addr.get("ssh_port") == ssh_port
        ):
            return True
    return False


def _device_matches_gce_instance(
    device: Mapping[str, typing.Any], instance: GceInstanceMetadata
) -> bool:
    """Return True if an `ffx target list` JSON entry matches `instance`."""
    nodename = device.get("nodename")
    if isinstance(nodename, str) and nodename.strip() == instance.instance_name:
        return True
    serial = device.get("serial")
    if (
        instance.serial_number is not None
        and isinstance(serial, str)
        and serial.strip() == instance.serial_number
    ):
        return True
    if instance.serial_number is not None:
        return False
    if isinstance(nodename, str) and nodename.strip():
        return False
    return _device_has_loopback_port(device, instance.ssh_port)


def resolve_active_device_target(
    exec_env: environment.ExecutionEnvironment,
    device: Mapping[str, typing.Any],
) -> str | None:
    """Return the `FUCHSIA_NODENAME` specifier to bind for a single active device.

    For active GCE targets (whose host-side instance name in `gce.instance_dir`
    differs from the guest's MAC-derived runtime nodename), bind the local SSH
    tunnel `127.0.0.1:<ssh_port>` address so session reuse matches the direct
    address bound by `ffx gce start` and avoids repeated discovery. Non-GCE
    devices keep their advertised `nodename`.
    """
    raw_nodename = device.get("nodename")
    nodename = (
        raw_nodename.strip()
        if isinstance(raw_nodename, str) and raw_nodename.strip()
        else None
    )
    raw_serial = device.get("serial")
    serial = (
        raw_serial.strip()
        if isinstance(raw_serial, str) and raw_serial.strip()
        else None
    )

    for instance_dir in find_gce_instance_dirs(exec_env):
        for inst in read_active_gce_instances(instance_dir):
            identity_matches = nodename == inst.instance_name or (
                inst.serial_number is not None and serial == inst.serial_number
            )
            if identity_matches and _device_has_loopback_port(
                device, inst.ssh_port
            ):
                return f"{LOOPBACK_SERVE_ADDRESS}:{inst.ssh_port}"

    return nodename


def _ffx_shared_data_dir() -> str | None:
    """Return ffx's `$SHARED_DATA` directory (mirroring `src/developer/ffx/config/src/paths.rs`)."""
    isolate_dir = os.environ.get("FFX_ISOLATE_DIR", "").strip()
    if isolate_dir:
        return os.path.join(isolate_dir, "shared")
    home = os.environ.get("HOME", "").strip() or os.path.expanduser("~")
    if sys.platform == "darwin":
        state_base = os.path.join(home, "Library")
    else:
        state_base = os.environ.get("XDG_STATE_HOME", "").strip() or (
            os.path.join(home, ".local", "share") if home else ""
        )
    if not state_base:
        return None
    return os.path.join(state_base, "Fuchsia", "ffx", "shared")


def _ffx_user_config_paths() -> Sequence[str]:
    """Return candidate ffx user config file paths."""
    isolate_dir = os.environ.get("FFX_ISOLATE_DIR", "").strip()
    if isolate_dir:
        return (os.path.join(isolate_dir, ".ffx_user_config.json"),)
    home = os.environ.get("HOME", "").strip() or os.path.expanduser("~")
    if sys.platform == "darwin":
        config_base = os.path.join(home, "Library", "Preferences")
    else:
        config_base = os.environ.get("XDG_CONFIG_HOME", "").strip() or (
            os.path.join(home, ".local", "share") if home else ""
        )
    if not config_base:
        return ()
    config_dir = os.path.join(config_base, "Fuchsia", "ffx", "config")
    paths: list[str] = []
    env_file = os.path.join(config_dir, ".ffx_env")
    try:
        with open(env_file, encoding="utf-8") as f:
            env_data = json.load(f)
        if isinstance(env_data, dict):
            user_cfg = env_data.get("user")
            if isinstance(user_cfg, str) and user_cfg.strip():
                paths.append(user_cfg.strip())
    except (OSError, ValueError):
        pass
    default_user_cfg = os.path.join(config_dir, ".ffx_user_config.json")
    if default_user_cfg not in paths:
        paths.append(default_user_cfg)
    return tuple(paths)


def _read_gce_instance_dir_from_config(
    config_path: str,
    *,
    shared_data_dir: str | None,
    build_dir: str,
) -> str | None:
    """Read and expand `gce.instance_dir` from an ffx JSON config file, if set."""
    try:
        with open(config_path, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        return None
    if not isinstance(data, dict):
        return None
    raw_val: typing.Any = None
    gce_section = data.get("gce")
    if isinstance(gce_section, dict) and "instance_dir" in gce_section:
        raw_val = gce_section["instance_dir"]
    elif "gce.instance_dir" in data:
        raw_val = data["gce.instance_dir"]
    if not isinstance(raw_val, str) or not raw_val.strip():
        return None
    expanded = raw_val.strip()
    if shared_data_dir is not None:
        expanded = expanded.replace("$SHARED_DATA", shared_data_dir)
    expanded = expanded.replace("$BUILD_DIR", build_dir)
    home = os.environ.get("HOME", "").strip() or os.path.expanduser("~")
    if home:
        expanded = expanded.replace("$HOME", home)
    return os.path.normpath(expanded)


def find_gce_instance_dirs(
    exec_env: environment.ExecutionEnvironment,
) -> Sequence[str]:
    """Return existing `gce.instance_dir` directories configured in ffx without spawning subprocesses."""
    shared_data_dir = _ffx_shared_data_dir()
    candidates: list[str] = []
    config_files = (
        os.path.join(exec_env.out_dir, "ffx-config.json"),
        *_ffx_user_config_paths(),
    )
    for config_path in config_files:
        configured = _read_gce_instance_dir_from_config(
            config_path,
            shared_data_dir=shared_data_dir,
            build_dir=exec_env.out_dir,
        )
        if configured and configured not in candidates:
            candidates.append(configured)
    if shared_data_dir is not None:
        default_dir = os.path.join(shared_data_dir, "gce_instances")
        if default_dir not in candidates:
            candidates.append(default_dir)
    return tuple(d for d in candidates if os.path.isdir(d))


def _device_matches_target(
    device: Mapping[str, typing.Any], target: str
) -> bool:
    """Return True if an `ffx target list` JSON entry matches `target`."""
    nodename = device.get("nodename")
    if isinstance(nodename, str) and nodename.strip() == target:
        return True
    serial = device.get("serial")
    if isinstance(serial, str) and serial.strip() == target:
        return True
    addresses = device.get("addresses")
    if isinstance(addresses, list):
        for addr in addresses:
            if not isinstance(addr, Mapping):
                continue
            ip = addr.get("ip")
            if not isinstance(ip, str) or not ip:
                continue
            if target == ip:
                return True
            port = addr.get("ssh_port")
            if isinstance(port, int) and not isinstance(port, bool):
                if target in (f"{ip}:{port}", f"[{ip}]:{port}"):
                    return True
    return False


def _parse_ffx_config_bool(stdout: str) -> bool:
    """Parse stdout from `ffx config get <key>` into a boolean."""
    text = stdout.strip()
    if not text:
        return False
    try:
        parsed = json.loads(text)
    except ValueError:
        return text.strip('"').strip().lower() == "true"
    if isinstance(parsed, bool):
        return parsed
    if isinstance(parsed, str):
        return parsed.strip().lower() == "true"
    return False


async def resolve_nested_virtualization_requested(
    exec_env: environment.ExecutionEnvironment,
    recorder: event.EventRecorder,
    flags: args.Flags,
) -> bool:
    """Resolve whether nested virtualization is requested via CLI or ffx config."""
    if flags.temporary_gce_nested_virtualization is not None:
        return flags.temporary_gce_nested_virtualization

    output = await execution.run_command(
        *exec_env.fx_cmd_line(
            "ffx", "config", "get", "gce.enable_nested_virtualization"
        ),
        recorder=recorder,
        quiet_mode=True,
        timeout=PROBE_TIMEOUT_SECONDS,
    )
    if output is None or output.return_code != 0:
        return False
    return _parse_ffx_config_bool(output.stdout)


def _read_all_active_gce_instances(
    exec_env: environment.ExecutionEnvironment,
) -> list[GceInstanceMetadata]:
    """Return active local GCE instances across all configured `gce.instance_dir` paths."""
    active_instances: list[GceInstanceMetadata] = []
    for instance_dir in find_gce_instance_dirs(exec_env):
        active_instances.extend(read_active_gce_instances(instance_dir))
    return active_instances


async def _find_active_gce_instance(
    exec_env: environment.ExecutionEnvironment,
    recorder: event.EventRecorder,
    *,
    get_active_devices: Callable[
        [], Awaitable[Sequence[Mapping[str, typing.Any]]]
    ]
    | None = None,
    active_instances: Sequence[GceInstanceMetadata] | None = None,
) -> GceInstanceMetadata | None:
    """Return the active local GCE instance matching the selected/active target, if any."""
    if active_instances is None:
        active_instances = _read_all_active_gce_instances(exec_env)
    if not active_instances:
        return None

    selected_target = os.environ.get("FUCHSIA_NODENAME", "").strip()
    is_from_default = False
    if not selected_target:
        default_output = await execution.run_command(
            *exec_env.fx_cmd_line("ffx", "target", "default", "get"),
            recorder=recorder,
            quiet_mode=True,
            timeout=PROBE_TIMEOUT_SECONDS,
        )
        if default_output is not None and default_output.return_code == 0:
            selected_target = default_output.stdout.strip()
            is_from_default = bool(selected_target)

    # `_bind_to_active_device()` overrides `ffx target default` and
    # `FUCHSIA_DEVICE_ADDR` whenever `FUCHSIA_NODENAME` is unset and exactly
    # one device is RCS-active, so check single-device binding first even if
    # `ffx target default` names another active-tunnel GCE VM whose RCS is down.
    active_devices: Sequence[Mapping[str, typing.Any]] | None = None
    if (
        not selected_target or is_from_default
    ) and get_active_devices is not None:
        active_devices = await get_active_devices()
        if len(active_devices) == 1:
            for inst in active_instances:
                if _device_matches_gce_instance(active_devices[0], inst):
                    return inst
            return None

    if not selected_target:
        return None

    if get_active_devices is not None:
        if active_devices is None:
            active_devices = await get_active_devices()
        for device in active_devices:
            if _device_matches_target(device, selected_target):
                for inst in active_instances:
                    if _device_matches_gce_instance(device, inst):
                        return inst
                return None

    for inst in active_instances:
        if matches_gce_instance(selected_target, inst):
            return inst

    return None


async def check_active_gce_nested_virtualization(
    exec_env: environment.ExecutionEnvironment,
    recorder: event.EventRecorder,
    flags: args.Flags,
    *,
    get_active_devices: Callable[
        [], Awaitable[Sequence[Mapping[str, typing.Any]]]
    ]
    | None = None,
) -> str | None:
    """Return an error message if an active local GCE VM lacks nested virtualization."""
    if flags.temporary_gce_nested_virtualization is False:
        return None
    # Check local metadata first so non-GCE and all-nested hosts spawn zero
    # subprocesses, then check `gce.enable_nested_virtualization` before
    # running target discovery on default non-nested GCE runs.
    active_instances = _read_all_active_gce_instances(exec_env)
    if not any(
        inst.enable_nested_virtualization is not True
        for inst in active_instances
    ):
        return None
    if not await resolve_nested_virtualization_requested(
        exec_env, recorder, flags
    ):
        return None
    inst = await _find_active_gce_instance(
        exec_env,
        recorder,
        get_active_devices=get_active_devices,
        active_instances=active_instances,
    )
    if inst is None or inst.enable_nested_virtualization is True:
        return None
    state = (
        "disabled"
        if inst.enable_nested_virtualization is False
        else "unknown (missing from local GCE instance metadata)"
    )
    source = (
        "--temporary-gce-nested-virtualization"
        if flags.temporary_gce_nested_virtualization is True
        else "gce.enable_nested_virtualization"
    )
    return (
        f"Active GCE instance '{inst.instance_name}' has nested virtualization "
        f"{state}, but {source} was requested. "
        f"Stop and recreate it with `fx ffx gce stop {inst.instance_name}` "
        "and rerun, or target another VM with `fx -t <target>`."
    )


async def resolve_package_server_bind_address(
    exec_env: environment.ExecutionEnvironment,
    recorder: event.EventRecorder,
    flags: args.Flags | None,
    *,
    started_gce_target: bool = False,
    started_emu_target: bool = False,
    get_active_devices: Callable[
        [], Awaitable[Sequence[Mapping[str, typing.Any]]]
    ]
    | None = None,
) -> str | None:
    """Return `"127.0.0.1"` when serving packages to a GCE target, else `None`.

    Binding to IPv4 loopback forces `ffx repository server start` to use
    Overnet/RCS tunneling rather than direct host networking on `[::]:0`, which
    would advertise an unforwarded ephemeral port to the GCE VM.

    This triggers both when `--temporary-target-backend=gce` is selected (or
    this invocation started a GCE target) and on plain follow-up `fx test` runs
    whose selected/active target matches an active GCE instance in
    `gce.instance_dir`. Local emulators and physical hardware return `None`
    without spawning extra subprocesses.
    """
    if started_gce_target:
        return LOOPBACK_SERVE_ADDRESS
    if (
        flags is not None
        and flags.temporary_target_backend is args.TemporaryTargetBackend.GCE
    ):
        return LOOPBACK_SERVE_ADDRESS
    if started_emu_target:
        return None

    matched = await _find_active_gce_instance(
        exec_env,
        recorder,
        get_active_devices=get_active_devices,
    )
    return LOOPBACK_SERVE_ADDRESS if matched is not None else None


def is_reused_existing_stderr(stderr: str) -> bool:
    """Return True if `ffx gce start` stderr reports reusing a pre-existing VM."""
    return "already running" in stderr or "existing stopped instance" in stderr


def is_creation_started_stderr(stderr: str) -> bool:
    """Return True if `ffx gce start` stderr reports creating a new VM."""
    return "Creating GCE instance" in stderr


def should_cleanup_failed_gce_start(
    *,
    is_auto_generated: bool,
    output: command.CommandOutput | None,
    instance_dir: str | None,
    reused_existing: bool = False,
    creation_started: bool = False,
) -> bool:
    """Decide whether a failed `invocation`-mode `ffx gce start` should run best-effort `gce stop`.

    Pre-existing VMs that were reused are never deleted (only their local
    tunnel PID and isolated `gce.instance_dir` are cleaned up). Newly created
    and auto-generated invocation VMs run best-effort `ffx gce stop` so partial
    failures and timeouts do not leak GCP VMs.
    """
    stderr = output.stderr if output is not None else ""
    if reused_existing or is_reused_existing_stderr(stderr):
        return False
    if is_auto_generated:
        return True
    if creation_started or is_creation_started_stderr(stderr):
        return True
    if output is None or output.was_timeout:
        return False
    if has_gce_instance_metadata(instance_dir):
        return True
    if "Establishing local SSH tunnel" in stderr:
        return True
    return False


class GceTargetManager:
    """Manages temporary GCE target start, readiness wait, and teardown."""

    def __init__(
        self,
        flags: args.Flags,
        recorder: event.EventRecorder,
        end_execution_request_event: asyncio.Event,
    ) -> None:
        self._flags = flags
        self._recorder = recorder
        self._end_execution_request_event = end_execution_request_event
        self._invocation_state: GceInvocationState | None = None
        self._started_gce_target: bool = False

    @property
    def invocation_state(self) -> GceInvocationState | None:
        """Current invocation-scoped GCE target state, if any."""
        return self._invocation_state

    @property
    def started_gce_target(self) -> bool:
        """True if this manager started or connected to a GCE target."""
        return self._started_gce_target

    def _register_atexit(self, state: GceInvocationState) -> None:
        if not state.atexit_registered:
            atexit.register(self._fallback_stop_gce_target)
            state.atexit_registered = True

    def _arm_invocation_teardown(
        self,
        state: GceInvocationState,
        instance_name: str | None = None,
    ) -> None:
        """Arm invocation-scoped GCE teardown and its atexit fallback idempotently.

        Never arms `ffx gce stop` (which deletes the GCP VM) for a
        `reused_existing` VM; only registers `atexit` to clean up the local
        SSH tunnel supervisor and isolated instance directory.
        """
        if instance_name is not None:
            state.instance_name = instance_name
        if state.reused_existing:
            state.teardown_on_exit = False
            self._register_atexit(state)
            return
        state.teardown_on_exit = True
        self._register_atexit(state)

    def _cleanup_instance_dir(
        self, state: GceInvocationState | None = None
    ) -> None:
        """Terminate any recorded tunnel supervisors and remove the isolated directory."""
        target_state = state if state is not None else self._invocation_state
        if target_state is None:
            return
        instance_dir = target_state.instance_dir
        terminate_recorded_tunnels(instance_dir.name)
        try:
            instance_dir.cleanup()
        except Exception as e:
            self._recorder.emit_warning_message(
                "Failed to clean up temporary GCE instance directory at "
                f"{instance_dir.name}: {e}"
            )
        if self._invocation_state is target_state:
            self._invocation_state = None

    def _get_stop_cmd(self, state: GceInvocationState) -> Sequence[str]:
        return tuple(
            state.exec_env.fx_cmd_line(
                "ffx",
                "--machine",
                "json",
                "--config",
                f"gce.instance_dir={state.instance_dir.name}",
                "gce",
                "stop",
                state.instance_name,
            )
        )

    async def start(
        self,
        exec_env: environment.ExecutionEnvironment,
        *,
        resolve_target_ip: Callable[
            [str, tuple[str, ...]], Awaitable[str | None]
        ],
        resolved_name: ResolvedGceName | None = None,
    ) -> bool:
        """Start or reconnect to a temporary Fuchsia GCE target.

        In `invocation` lifetime mode, an isolated `gce.instance_dir` is used
        and newly created VMs are stopped on exit (while reused pre-existing VMs
        are left running and only their local tunnel is closed). In `session`
        lifetime mode, the default shared `gce.instance_dir` is used and the VM
        is left running for reuse.

        Note: As a side effect, this exports os.environ["FUCHSIA_NODENAME"] so
        downstream commands target the GCE instance.

        Returns:
            bool: True if the GCE target starts and becomes ready, False otherwise.
        """
        recorder = self._recorder

        if resolved_name is None:
            try:
                resolved_name = resolve_temporary_gce_name(
                    self._flags, exec_env
                )
            except ValueError as e:
                recorder.emit_warning_message(str(e))
                return False

        gce_name = resolved_name.name
        is_auto_generated = resolved_name.is_auto_generated
        is_invocation = (
            self._flags.temporary_target_lifetime
            is args.TemporaryTargetLifetime.INVOCATION
        )

        state: GceInvocationState | None = None
        config_args: tuple[str, ...] = ()
        instance_dir_path: str | None = None
        if is_invocation:
            instance_dir = tempfile.TemporaryDirectory(prefix="fxtest-gce-")
            instance_dir_path = instance_dir.name
            state = GceInvocationState(
                instance_name=gce_name,
                instance_dir=instance_dir,
                exec_env=exec_env,
            )
            self._invocation_state = state
            config_args = (
                "--config",
                f"gce.instance_dir={instance_dir_path}",
            )
            # Arm teardown before launching `ffx gce start` for auto-generated
            # invocation VMs so timeouts, tunnel failures, or Ctrl+C never leak
            # a newly created VM or orphan its SSH tunnel process.
            if is_auto_generated:
                self._arm_invocation_teardown(state)

        # Clear any stale target selection before invoking `ffx gce start` so
        # `fx_cmd_line` does not inject `-t <stale>` into the start command.
        set_target_nodename(None)

        reused_existing = False
        creation_started = False
        stderr_buf = ""

        def on_start_event(current_event: command.CommandEvent) -> None:
            nonlocal reused_existing, creation_started, stderr_buf
            if not isinstance(current_event, command.StderrEvent):
                return
            stderr_buf += current_event.text.decode("utf-8", errors="replace")
            if is_reused_existing_stderr(stderr_buf):
                reused_existing = True
                if state is not None:
                    state.reused_existing = True
                    state.teardown_on_exit = False
                    self._register_atexit(state)
            elif not reused_existing and is_creation_started_stderr(stderr_buf):
                creation_started = True
                if state is not None and not state.teardown_on_exit:
                    self._arm_invocation_teardown(state)

        start_args = [
            "ffx",
            "--machine",
            "json",
            *config_args,
        ]
        if self._flags.temporary_gce_nested_virtualization is False:
            start_args.extend(
                ["--config", "gce.enable_nested_virtualization=false"]
            )
        start_args.extend(
            [
                "gce",
                "start",
                "--name",
                gce_name,
                "--reuse-image",
            ]
        )
        if self._flags.temporary_gce_nested_virtualization is True:
            start_args.append("--enable-nested-virtualization")

        recorder.emit_instruction_message(
            f"\nNo active device detected. Starting GCE target '{gce_name}'..."
        )
        try:
            output = await execution.run_command(
                *exec_env.fx_cmd_line(*start_args),
                recorder=recorder,
                timeout=START_TIMEOUT_SECONDS,
                abort_signal=self._end_execution_request_event,
                on_event=on_start_event,
            )
        except asyncio.CancelledError:
            if state is not None:
                if state.reused_existing or reused_existing:
                    state.reused_existing = True
                    state.teardown_on_exit = False
                    self._register_atexit(state)
                elif not state.teardown_on_exit and (
                    creation_started
                    or has_gce_instance_metadata(instance_dir_path)
                ):
                    self._arm_invocation_teardown(state)
            raise

        if output is not None and output.stderr:
            if is_reused_existing_stderr(output.stderr):
                reused_existing = True
                if state is not None:
                    state.reused_existing = True
                    state.teardown_on_exit = False
                    self._register_atexit(state)
            if is_creation_started_stderr(output.stderr):
                creation_started = True

        if output is None or output.return_code != 0:
            detail = extract_ffx_error_detail(output)
            if detail:
                recorder.emit_warning_message(
                    f"Failed to start GCE target '{gce_name}': {detail}"
                )
            else:
                recorder.emit_warning_message(
                    f"Failed to start GCE target '{gce_name}'."
                )
            if state is not None:
                if should_cleanup_failed_gce_start(
                    is_auto_generated=is_auto_generated,
                    output=output,
                    instance_dir=instance_dir_path,
                    reused_existing=reused_existing,
                    creation_started=creation_started,
                ):
                    self._arm_invocation_teardown(state)
                else:
                    state.teardown_on_exit = False
                await self.teardown(best_effort=True)
            return False

        start_result = parse_gce_start_result(output.stdout)
        if start_result is None:
            recorder.emit_warning_message(
                f"Failed to parse `ffx gce start` JSON output for '{gce_name}'."
            )
            if state is not None:
                if not state.reused_existing:
                    self._arm_invocation_teardown(state)
                await self.teardown()
            return False

        if state is not None:
            state.instance_name = start_result.name
            if state.reused_existing:
                state.teardown_on_exit = False
                self._register_atexit(state)
                recorder.emit_info_message(
                    f"Reused pre-existing GCE target '{start_result.name}'; "
                    "leaving VM running on exit (only closing the local tunnel)."
                )
            else:
                self._arm_invocation_teardown(state, start_result.name)

        wait_target = (
            f"{LOOPBACK_SERVE_ADDRESS}:{start_result.ssh_port}"
            if start_result.ssh_port is not None
            else start_result.name
        )
        recorder.emit_instruction_message(
            f"Waiting for GCE target '{start_result.name}' to be ready..."
        )
        wait_output = await execution.run_command(
            *exec_env.fx_cmd_line(
                "ffx",
                *config_args,
                "--target",
                wait_target,
                "target",
                "wait",
                "-t",
                str(int(TARGET_WAIT_TIMEOUT_SECONDS)),
            ),
            recorder=recorder,
            timeout=TARGET_WAIT_TIMEOUT_SECONDS,
            abort_signal=self._end_execution_request_event,
        )
        if wait_output is None or wait_output.return_code != 0:
            recorder.emit_warning_message(
                f"GCE target '{start_result.name}' failed to become ready in time."
            )
            if state is not None:
                await self.teardown()
            return False

        target_addr = (
            f"{LOOPBACK_SERVE_ADDRESS}:{start_result.ssh_port}"
            if start_result.ssh_port is not None
            else await resolve_target_ip(start_result.name, config_args)
        )
        if not target_addr:
            recorder.emit_warning_message(
                f"Failed to resolve address for GCE target '{start_result.name}'."
            )
            if state is not None:
                await self.teardown()
            return False

        self._started_gce_target = True
        recorder.emit_instruction_message(
            f"GCE target '{start_result.name}' ready at {target_addr}"
        )
        set_target_nodename(target_addr)
        return True

    async def teardown(self, *, best_effort: bool = False) -> bool:
        """Stop an invocation-scoped GCE target and clean up its temporary directory.

        For `reused_existing` VMs (or states where `teardown_on_exit` is False),
        skips `ffx gce stop` so pre-existing VMs are never deleted, and only
        terminates recorded local tunnel supervisors and removes `instance_dir`.

        Args:
            best_effort (bool): If True, suppress secondary stop-failure warnings
                when cleaning up after a failed `ffx gce start` that may not have
                created a VM yet.

        Returns:
            bool: True if teardown succeeds (or no stop was needed), False if
                `ffx gce stop` failed.
        """
        state = self._invocation_state
        if state is None:
            return True

        if not state.teardown_on_exit or state.reused_existing:
            if state.atexit_registered:
                atexit.unregister(self._fallback_stop_gce_target)
                state.atexit_registered = False
            self._cleanup_instance_dir(state)
            set_target_nodename(None)
            return True

        recorder = self._recorder
        gce_name = state.instance_name
        recorder.emit_instruction_message(
            f"\nCleaning up temporary GCE target '{gce_name}'..."
            if best_effort
            else f"\nStopping temporary GCE target '{gce_name}'..."
        )
        cancelled = False
        try:
            output = await execution.run_command(
                *self._get_stop_cmd(state),
                recorder=recorder,
                timeout=STOP_TIMEOUT_SECONDS,
            )
            if output is None or output.return_code != 0:
                if not best_effort:
                    detail = extract_ffx_error_detail(output)
                    if detail:
                        recorder.emit_warning_message(
                            f"Failed to stop GCE target '{gce_name}': {detail}"
                        )
                    else:
                        recorder.emit_warning_message(
                            f"Failed to stop GCE target '{gce_name}'."
                        )
                return False
            return True
        except asyncio.CancelledError:
            cancelled = True
            raise
        finally:
            if not cancelled:
                if state.atexit_registered:
                    atexit.unregister(self._fallback_stop_gce_target)
                    state.atexit_registered = False
                state.teardown_on_exit = False
                self._cleanup_instance_dir(state)
                set_target_nodename(None)

    def _fallback_stop_gce_target(self) -> None:
        """Stops an invocation-scoped GCE target synchronously, suitable for atexit."""
        state = self._invocation_state
        if state is None:
            return

        try:
            if state.teardown_on_exit and not state.reused_existing:
                subprocess.run(
                    self._get_stop_cmd(state),
                    check=False,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=STOP_TIMEOUT_SECONDS,
                )
        except Exception:
            pass
        finally:
            terminate_recorded_tunnels(state.instance_dir.name)
            try:
                state.instance_dir.cleanup()
            except Exception:
                pass
            state.teardown_on_exit = False
            state.atexit_registered = False
            self._invocation_state = None
            set_target_nodename(None)
