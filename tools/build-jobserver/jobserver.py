#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Centrally-managed, memory- and CPU-aware GNU Make/Ninja FIFO jobserver.

Provides a single system-wide FIFO jobserver (`--jobserver-auth=fifo:<path>`)
shared across all concurrent Ninja and GNU Make builds (including multi-agent
worktrees, remote-execution builds, and nested CMake/ExternalProject
sub-builds).

Capabilities:
  1. Dynamic extra token scaling when local CPU utilization and memory pressure
     are low, with rate-limited additions and automatic reclamation when local
     CPU or memory pressure rises.
  2. Real-time memory-pressure throttling via `/proc/meminfo` (`MemAvailable`)
     and `ioctl(fd, FIONREAD)` to prevent workstation OOMs.
  3. Leaked-token recovery via `/proc` once all active FIFO clients have exited.

Prerequisites:
  - Linux with `/proc` (`procfs`), POSIX FIFOs, `FIONREAD` ioctl, and
    `systemd --user` (`systemctl --user`).
  - Python 3.10+ (`python3`) with standard library only (no third-party packages
    or virtualenv required).
  - Ninja 1.13+ and/or GNU Make 4.4+ with FIFO jobserver client support
    (`--jobserver-auth=fifo:<path>`).
"""

import argparse
import array
import dataclasses
import fcntl
import json
import math
import os
import pathlib
import re
import shlex
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import termios
import time
import typing
import zipimport
from typing import Any, TypeAlias

JsonObject: TypeAlias = dict[str, Any]

GIB = 1024**3
MIB = 1024**2
_FIFO_IO_CHUNK = 4096

SERVICE_NAME = "build-jobserver.service"
MANAGED_MARKER = "# Managed by build-jobserver"

_CFG_CHECK_INTERVAL_SEC = 1.0
_PROC_SCAN_INTERVAL_SEC = 2.0
_ACTIVE_SLEEP_SEC = 0.2
_IDLE_SLEEP_SEC = 0.5


_SCRIPT_PATH = pathlib.Path(__file__).resolve()

# Default threshold values and safety clamp bounds.
MIN_TOKENS_FLOOR = 2
DEFAULT_JOBS_MULT = 1.0
MIN_JOBS_MULT = 0.05
DEFAULT_MAX_JOBS_MULT = 10.0
MIN_MAX_JOBS_MULT = 0.1
BYTES_PER_DYNAMIC_TOKEN = 128 * MIB
DEFAULT_MIN_JOBS_DIV = 16

DEFAULT_CPU_TARGET_PCT = 85.0
MIN_CPU_TARGET_PCT = 1.0
MAX_CPU_TARGET_PCT = 98.0
DEFAULT_CPU_HIGH_PCT = 95.0
MIN_CPU_HYSTERESIS_PCT = 2.0
MAX_CPU_HIGH_PCT = 100.0

DEFAULT_MEM_SOFT_PCT = 15.0
MIN_MEM_SOFT_PCT = 0.5
MAX_MEM_SOFT_PCT = 95.0
AUTO_MEM_SOFT_MIN_BYTES = 4 * GIB
AUTO_MEM_SOFT_MAX_FRAC = 0.25
FALLBACK_MEM_SOFT_BYTES = 16 * GIB

DEFAULT_MEM_HARD_PCT = 5.0
MIN_MEM_HARD_PCT = 0.1
MAX_MEM_HARD_PCT = 90.0
AUTO_MEM_HARD_MIN_BYTES = 2 * GIB
AUTO_MEM_HARD_MAX_FRAC = 0.10
FALLBACK_MEM_HARD_BYTES = 6 * GIB


def _msg(text: str, *, err: bool = False, flush: bool = False) -> None:
    """Prints a script-prefixed diagnostic message to stdout or stderr."""
    print(
        f"[{_SCRIPT_PATH.name}] {text}",
        file=sys.stderr if err else sys.stdout,
        flush=flush,
    )


_EXCLUSIVE_CONFIG_PAIRS = (
    ("jobs", "jobs_mult"),
    ("max_jobs", "max_jobs_mult"),
    ("min_jobs", "min_jobs_div"),
    ("mem_soft_gb", "mem_soft_pct"),
    ("mem_hard_gb", "mem_hard_pct"),
)

_EPILOG = """\
Caveats & Build Tool Behavior:
  - Dynamic FIFO Tokens: The POSIX FIFO jobserver protocol models available
    "job slots" as byte values in a shared FIFO. The server creates
    (NUM_CPUs - 1) tokens when it starts (the "base" tokens), then monitors
    system load during the build. Extra "dynamic" tokens are added
    automatically to the FIFO when CPU utilization and memory pressure are low,
    which is particularly useful when build actions are executed remotely (up
    to 10 * NUM_CPUs dynamic tokens by default). Extra tokens added while
    remote actions run can be acquired by a concurrent local compile before CPU
    metrics react, and checked-out tokens cannot be preemptively revoked until
    those jobs finish. Set `--max-jobs-mult 1.0` to disable dynamic scaling.
  - Ninja Explicit `-j` and `--jobserver-pool`: Upstream Ninja ignores
    `MAKEFLAGS` jobserver client mode when passed an explicit `-j<N>` flag,
    whereas Fuchsia's prebuilt Ninja (`1.13.0.git.fuchsia`) joins an inherited
    FIFO even with `-j<N>` or `--jobserver-pool` (creating a private pool only
    when no valid jobserver is inherited), so `fx build` participates
    automatically. When `MAKEFLAGS` is not already exported, passing
    `--jobserver-pool` (or `--jobserver`) explicitly to the optional `ninja`
    wrapper skips FIFO injection so callers can opt into a private pool.
  - GNU Make Version & `-j`: Named-pipe `--jobserver-auth=fifo:<path>` requires
    GNU Make 4.4+. Omit `-j` on the `make` command line when `MAKEFLAGS` carries
    `--jobserver-auth=fifo:<path>` (passing `-j` causes GNU Make 4.4 to reset
    jobserver mode and disconnect from the central FIFO). Exporting `MAKEFLAGS`
    session-wide is opt-in via `install --export-makeflags`.

JSON Schemas:
  config.json (${XDG_CONFIG_HOME:-~/.config}/build-jobserver/config.json):
    Optional object with override keys (mutually exclusive pairs noted):
      "jobs" (int) | "jobs_mult" (float)
      "max_jobs" (int) | "max_jobs_mult" (float)
      "min_jobs" (int) | "min_jobs_div" (int)
      "cpu_target_pct" (float, 1..98)
      "cpu_high_pct" (float, cpu_target_pct+2..100)
      "mem_soft_gb" (float) | "mem_soft_pct" (float, 0.5..95)
      "mem_hard_gb" (float) | "mem_hard_pct" (float, 0.1..90)

  status.json (<fifo_base>.status.json):
    Object written atomically by the daemon:
      "pid" (int), "fifo_path" (str), "config_path" (str),
      "updated_at" (float), "cpus" (int), "base_tokens" (int),
      "max_tokens" (int), "min_tokens" (int), "issued_tokens" (int),
      "in_fifo_tokens" (int), "checked_out_tokens" (int),
      "peak_checked_out_tokens" (int), "elastic_tokens" (int),
      "throttled_tokens" (int), "recovered_tokens_total" (int),
      "cpu_util_pct" (float), "cpu_target_pct" (float), "cpu_high_pct" (float),
      "runnable_threads" (int), "mem_total_bytes" (int),
      "mem_available_bytes" (int), "mem_soft_floor_bytes" (int),
      "mem_hard_floor_bytes" (int), "loadavg" ([float, float, float]),
      "active_clients" ([{"pid": int, "comm": str, "cwd": str, "cmdline": str}])
"""


@dataclasses.dataclass(frozen=True, kw_only=True)
class JobserverConfig:
    jobs: int | None = None
    jobs_mult: float | None = None
    max_jobs: int | None = None
    max_jobs_mult: float | None = None
    min_jobs: int | None = None
    min_jobs_div: int | None = None
    cpu_target_pct: float | None = None
    cpu_high_pct: float | None = None
    mem_soft_gb: float | None = None
    mem_soft_pct: float | None = None
    mem_hard_gb: float | None = None
    mem_hard_pct: float | None = None

    def to_dict(self) -> JsonObject:
        return {
            k: v for k, v in dataclasses.asdict(self).items() if v is not None
        }

    @classmethod
    def from_dict(cls, d: JsonObject) -> "JobserverConfig":
        fields = {f.name for f in dataclasses.fields(cls)}
        return cls(**{k: v for k, v in d.items() if k in fields})


@dataclasses.dataclass(frozen=True, kw_only=True)
class StatusSnapshot:
    pid: int
    fifo_path: str
    config_path: str
    updated_at: float
    cpus: int
    base_tokens: int
    max_tokens: int
    min_tokens: int
    issued_tokens: int
    in_fifo_tokens: int
    checked_out_tokens: int
    peak_checked_out_tokens: int
    elastic_tokens: int
    throttled_tokens: int
    recovered_tokens_total: int
    cpu_util_pct: float
    cpu_target_pct: float
    cpu_high_pct: float
    runnable_threads: int
    mem_total_bytes: int
    mem_available_bytes: int
    mem_soft_floor_bytes: int
    mem_hard_floor_bytes: int
    loadavg: list[float]
    active_clients: list[JsonObject]

    def to_dict(self) -> JsonObject:
        return dataclasses.asdict(self)


def available_cpus() -> int:
    """Returns the number of usable CPUs, respecting sched_getaffinity."""
    try:
        affinity = os.sched_getaffinity(0)
        if affinity:
            return len(affinity)
    except (AttributeError, OSError):
        pass
    return os.cpu_count() or 1


def default_runtime_dir() -> pathlib.Path:
    """Returns the default runtime directory path without creating it."""
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg and os.path.isdir(xdg):
        return pathlib.Path(xdg)
    return pathlib.Path(f"/tmp/build-jobserver-{os.getuid()}")


def _ensure_private_dir(path: pathlib.Path) -> None:
    """Creates `path` and verifies it is a directory owned by current UID."""
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    st = path.lstat()
    if not stat.S_ISDIR(st.st_mode):
        raise OSError(f"Runtime path is not a directory: {path}")
    if st.st_uid != os.getuid():
        raise OSError(f"Runtime directory {path} is not owned by current user")
    if str(path).startswith("/tmp/"):
        os.chmod(path, 0o700)


def default_fifo_path() -> pathlib.Path:
    """Returns the default FIFO path from environment or runtime directory."""
    override = os.environ.get("BUILD_JOBSERVER_FIFO")
    if override:
        return pathlib.Path(override)
    return default_runtime_dir() / "build-jobserver.fifo"


def default_status_path(fifo_path: pathlib.Path) -> pathlib.Path:
    """Returns the status JSON file path corresponding to `fifo_path`."""
    base = str(fifo_path).removesuffix(".fifo")
    return pathlib.Path(f"{base}.status.json")


def default_lock_path(fifo_path: pathlib.Path) -> pathlib.Path:
    """Returns the lock file path corresponding to `fifo_path`."""
    base = str(fifo_path).removesuffix(".fifo")
    return pathlib.Path(f"{base}.lock")


def _xdg_config_home(home: pathlib.Path | None = None) -> pathlib.Path:
    """Returns the XDG config directory ($XDG_CONFIG_HOME or <home>/.config)."""
    xdg_cfg = os.environ.get("XDG_CONFIG_HOME")
    if xdg_cfg:
        return pathlib.Path(xdg_cfg)
    base_home = home if home is not None else pathlib.Path.home()
    return base_home / ".config"


def default_config_path() -> pathlib.Path:
    """Returns the persistent configuration JSON file path."""
    override = os.environ.get("BUILD_JOBSERVER_CONFIG")
    if override:
        return pathlib.Path(override)
    return _xdg_config_home() / "build-jobserver" / "config.json"


def default_bin_dir() -> pathlib.Path:
    """Returns the default binary directory ($XDG_BIN_HOME or ~/.local/bin)."""
    xdg_bin = os.environ.get("XDG_BIN_HOME")
    if xdg_bin:
        return pathlib.Path(xdg_bin)
    return pathlib.Path.home() / ".local" / "bin"


def _atomic_write_text(
    path: pathlib.Path, content: str, mode: int = 0o644
) -> None:
    """Atomically writes `content` to `path` with permissions `mode`."""
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path: pathlib.Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            dir=path.parent,
            prefix=f".{path.name}.tmp.",
            delete=False,
        ) as f:
            tmp_path = pathlib.Path(f.name)
            f.write(content)
        os.chmod(tmp_path, mode)
        os.replace(tmp_path, path)
    finally:
        if tmp_path is not None:
            tmp_path.unlink(missing_ok=True)


def _write_executable(path: pathlib.Path, content: str) -> None:
    """Atomically writes `content` to `path` with mode `0o755`."""
    _atomic_write_text(path, content, mode=0o755)


def read_meminfo(
    proc_root: pathlib.Path = pathlib.Path("/proc"),
) -> tuple[int, int]:
    """Returns (MemTotal_bytes, MemAvailable_bytes) from <proc_root>/meminfo."""
    mem_total = 0
    mem_avail = 0
    try:
        with open(proc_root / "meminfo", "r", encoding="utf-8") as f:
            for line in f:
                if line.startswith("MemTotal:"):
                    mem_total = int(line.split()[1]) * 1024
                elif line.startswith("MemAvailable:"):
                    mem_avail = int(line.split()[1]) * 1024
                if mem_total and mem_avail:
                    break
    except (OSError, ValueError, IndexError):
        pass
    return mem_total, mem_avail


def read_cpu_jiffies(
    proc_root: pathlib.Path = pathlib.Path("/proc"),
) -> tuple[int, int]:
    """Returns (busy_jiffies, total_jiffies) from <proc_root>/stat."""
    try:
        with open(proc_root / "stat", "r", encoding="utf-8") as f:
            first = f.readline()
        parts = first.split()
        if len(parts) >= 9 and parts[0] == "cpu":
            user, nice, system, idle, iowait, irq, softirq, steal = (
                int(x) for x in parts[1:9]
            )
            idle_all = idle + iowait
            busy = user + nice + system + irq + softirq + steal
            return busy, busy + idle_all
    except (OSError, ValueError, IndexError):
        pass
    return 0, 0


def read_loadavg_and_runnable(
    proc_root: pathlib.Path = pathlib.Path("/proc"),
) -> tuple[float, float, float, int]:
    """Returns (load1, load5, load15, runnable) from <proc_root>/loadavg."""
    try:
        with open(proc_root / "loadavg", "r", encoding="utf-8") as f:
            parts = f.read().split()
        load1 = float(parts[0])
        load5 = float(parts[1])
        load15 = float(parts[2])
        runnable = int(parts[3].split("/")[0])
        return load1, load5, load15, max(0, runnable - 1)
    except (OSError, ValueError, IndexError):
        return 0.0, 0.0, 0.0, 0


def load_config_file(config_path: pathlib.Path) -> JobserverConfig:
    """Loads persistent JSON overrides from `config_path`, or returns default."""
    if not config_path.is_file():
        return JobserverConfig()
    try:
        data = json.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        _msg(f"Warning: failed to read {config_path}: {exc}", err=True)
        return JobserverConfig()
    if not isinstance(data, dict):
        _msg(
            f"Warning: {config_path} must contain a JSON object, "
            f"got {type(data).__name__}.",
            err=True,
        )
        return JobserverConfig()
    return JobserverConfig.from_dict(data)


def _merge_config_overrides(
    base: JobserverConfig, overrides: JobserverConfig | None
) -> JobserverConfig:
    """Merges `overrides` into `base`, clearing mutually exclusive pair keys."""
    merged = base.to_dict()
    if not overrides:
        return JobserverConfig.from_dict(merged)
    clean = overrides.to_dict()
    for key_a, key_b in _EXCLUSIVE_CONFIG_PAIRS:
        if key_a in clean:
            merged.pop(key_b, None)
        if key_b in clean:
            merged.pop(key_a, None)
    merged.update(clean)
    return JobserverConfig.from_dict(merged)


def _safe_int(val: Any, default: int) -> int:
    """Converts `val` to `int`, falling back to `default` on invalid values."""
    if isinstance(val, bool):
        return default
    if isinstance(val, float) and not math.isfinite(val):
        return default
    try:
        return int(val)
    except (ValueError, TypeError, OverflowError):
        return default


def _safe_float(val: Any, default: float) -> float:
    """Converts `val` to a finite `float`, falling back to `default`."""
    if isinstance(val, bool):
        return default
    try:
        num = float(val)
    except (ValueError, TypeError, OverflowError):
        return default
    if not math.isfinite(num):
        return default
    return num


def _finite_float(raw: str) -> float:
    """Argparse type validator that rejects NaN and +/-Infinity."""
    try:
        num = float(raw)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(
            f"invalid float value: {raw!r}"
        ) from exc
    if not math.isfinite(num):
        raise argparse.ArgumentTypeError(
            f"value must be a finite number, got {raw!r}"
        )
    return num


def resolve_thresholds(
    cpus: int,
    mem_total: int,
    cfg: JobserverConfig,
    cli_overrides: JobserverConfig | None = None,
) -> dict[str, Any]:
    """Computes effective job, CPU, and memory thresholds for a workstation.

    Precedence: cli_overrides > config.json (`cfg`) > auto-scaled defaults.
    """
    cpus = max(1, cpus)
    merged = _merge_config_overrides(cfg, cli_overrides).to_dict()

    # 1. Base local tokens: default 1.0 * CPUs - 1 (so 1 implicit + base = CPUs)
    if merged.get("jobs") is not None:
        base_tokens = max(1, _safe_int(merged["jobs"], cpus - 1))
    elif merged.get("jobs_mult") is not None:
        mult = max(
            MIN_JOBS_MULT, _safe_float(merged["jobs_mult"], DEFAULT_JOBS_MULT)
        )
        base_tokens = max(1, int(round(cpus * mult)) - 1)
    else:
        base_tokens = max(1, cpus - 1)

    # 2. Max dynamic tokens: default 10 * CPUs, bounded by total RAM
    #    (~128 MiB per active wrapper) unless explicitly overridden.
    if merged.get("max_jobs") is not None:
        max_tokens = max(
            base_tokens, _safe_int(merged["max_jobs"], base_tokens)
        )
    else:
        mult = max(
            MIN_MAX_JOBS_MULT,
            _safe_float(merged.get("max_jobs_mult"), DEFAULT_MAX_JOBS_MULT),
        )
        if mult <= 1.0:
            raw_max = base_tokens
        else:
            raw_max = max(base_tokens, int(round(cpus * mult)))
        if mem_total > 0 and "max_jobs_mult" not in merged:
            mem_cap = max(
                base_tokens, int(mem_total // BYTES_PER_DYNAMIC_TOKEN)
            )
            max_tokens = min(raw_max, mem_cap)
        else:
            max_tokens = raw_max

    # 3. Minimum emergency tokens under severe memory pressure:
    #    default max(2, CPUs // 16).
    if merged.get("min_jobs") is not None:
        min_tokens = max(
            1, min(base_tokens, _safe_int(merged["min_jobs"], MIN_TOKENS_FLOOR))
        )
    else:
        div = max(
            1, _safe_int(merged.get("min_jobs_div"), DEFAULT_MIN_JOBS_DIV)
        )
        min_tokens = min(base_tokens, max(MIN_TOKENS_FLOOR, cpus // div))

    # 4. CPU utilization thresholds (%) for dynamic token scaling above base.
    raw_target = _safe_float(
        merged.get("cpu_target_pct"), DEFAULT_CPU_TARGET_PCT
    )
    cpu_target_pct = max(
        MIN_CPU_TARGET_PCT, min(MAX_CPU_TARGET_PCT, raw_target)
    )
    raw_high = _safe_float(merged.get("cpu_high_pct"), DEFAULT_CPU_HIGH_PCT)
    cpu_high_pct = max(
        cpu_target_pct + MIN_CPU_HYSTERESIS_PCT,
        min(MAX_CPU_HIGH_PCT, raw_high),
    )

    # 5. Memory thresholds: scale across small (16 GiB) and large (512+ GiB) RAM
    if merged.get("mem_soft_gb") is not None:
        mem_soft = max(
            1,
            int(
                _safe_float(
                    merged["mem_soft_gb"], FALLBACK_MEM_SOFT_BYTES / GIB
                )
                * GIB
            ),
        )
    elif merged.get("mem_soft_pct") is not None and mem_total > 0:
        pct = max(
            MIN_MEM_SOFT_PCT,
            min(
                MAX_MEM_SOFT_PCT,
                _safe_float(merged["mem_soft_pct"], DEFAULT_MEM_SOFT_PCT),
            ),
        )
        mem_soft = int(mem_total * (pct / 100.0))
    elif mem_total > 0:
        mem_soft = min(
            int(mem_total * AUTO_MEM_SOFT_MAX_FRAC),
            max(
                AUTO_MEM_SOFT_MIN_BYTES,
                int(mem_total * (DEFAULT_MEM_SOFT_PCT / 100.0)),
            ),
        )
    else:
        mem_soft = FALLBACK_MEM_SOFT_BYTES

    if merged.get("mem_hard_gb") is not None:
        mem_hard = max(
            1,
            int(
                _safe_float(
                    merged["mem_hard_gb"], FALLBACK_MEM_HARD_BYTES / GIB
                )
                * GIB
            ),
        )
    elif merged.get("mem_hard_pct") is not None and mem_total > 0:
        pct = max(
            MIN_MEM_HARD_PCT,
            min(
                MAX_MEM_HARD_PCT,
                _safe_float(merged["mem_hard_pct"], DEFAULT_MEM_HARD_PCT),
            ),
        )
        mem_hard = int(mem_total * (pct / 100.0))
    elif mem_total > 0:
        mem_hard = min(
            int(mem_total * AUTO_MEM_HARD_MAX_FRAC),
            max(
                AUTO_MEM_HARD_MIN_BYTES,
                int(mem_total * (DEFAULT_MEM_HARD_PCT / 100.0)),
            ),
        )
    else:
        mem_hard = FALLBACK_MEM_HARD_BYTES

    if mem_hard >= mem_soft:
        mem_hard = max(1, mem_soft // 2)

    return {
        "cpus": cpus,
        "mem_total_bytes": mem_total,
        "base_tokens": base_tokens,
        "max_tokens": max_tokens,
        "min_tokens": min_tokens,
        "cpu_target_pct": round(cpu_target_pct, 1),
        "cpu_high_pct": round(cpu_high_pct, 1),
        "mem_soft_bytes": mem_soft,
        "mem_hard_bytes": mem_hard,
    }


class JobserverFifo:
    """Manages non-blocking raw I/O for the POSIX FIFO jobserver pipe."""

    def __init__(self, path: pathlib.Path):
        self.path = path
        self.fd: int | None = None

    def open(self, mode: int = os.O_RDWR | os.O_NONBLOCK) -> None:
        self.fd = os.open(self.path, mode)

    def close(self) -> None:
        if self.fd is not None:
            os.close(self.fd)
            self.fd = None

    def unread_bytes(self) -> int:
        if self.fd is None:
            return 0
        buf = array.array("i", [0])
        fcntl.ioctl(self.fd, termios.FIONREAD, buf, True)
        return int(buf[0])

    def write_tokens(self, count: int) -> int:
        if self.fd is None:
            return 0
        total = 0
        while total < count:
            chunk = min(_FIFO_IO_CHUNK, count - total)
            try:
                written = os.write(self.fd, b"+" * chunk)
                if written <= 0:
                    break
                total += written
            except BlockingIOError:
                break
        return total

    def read_tokens(self, count: int) -> int:
        if self.fd is None:
            return 0
        total = 0
        while total < count:
            chunk = min(_FIFO_IO_CHUNK, count - total)
            try:
                got = os.read(self.fd, chunk)
                if not got:
                    break
                total += len(got)
            except BlockingIOError:
                break
        return total


def _read_boot_time_sec(
    proc_root: pathlib.Path = pathlib.Path("/proc"),
) -> float | None:
    """Returns system boot timestamp (`btime`) in epoch seconds, or `None`."""
    try:
        with open(proc_root / "stat", "r", encoding="utf-8") as f:
            for line in f:
                if line.startswith("btime "):
                    return float(line.split()[1])
    except (OSError, ValueError, IndexError):
        pass
    return None


def _pid_can_be_ignored_on_eacces(
    pid_dir: pathlib.Path,
    threshold_epoch: float,
    *,
    boot_time: float | None,
) -> bool:
    """Returns True if an EACCES `/proc/<pid>/fd` process cannot hold the FIFO.

    On Linux, `exit_mm()` makes every zombie (`Z`) and dead (`X`) process
    non-dumpable (`/proc/<pid>/fd` owned by uid 0, mode 0500), even though
    `exit_files()` has already closed its file descriptors when it is the last
    thread in its thread group (`num_threads == 1`). Treat single-threaded
    `Z`/`X` states as holding zero fds (failing closed if `num_threads > 1`,
    where live sibling threads may still share the fd table); otherwise ignore
    long-lived non-dumpable daemons started before `threshold_epoch` (captured
    once when the daemon creates or opens the FIFO).
    """
    try:
        stat_text = (pid_dir / "stat").read_text(
            encoding="utf-8", errors="replace"
        )
        rparen = stat_text.rfind(")")
        if rparen < 0:
            return False
        fields = stat_text[rparen + 2 :].split()
        if not fields:
            return False
        # State Z (zombie) / X (dead) with num_threads == 1 (field 20, index 17
        # after comm ')'): exit_files() has already closed all fds.
        if (
            fields[0] in ("Z", "X", "x")
            and len(fields) > 17
            and int(fields[17]) == 1
        ):
            return True
        if boot_time is None:
            return False
        clk_tck = float(os.sysconf("SC_CLK_TCK"))
        if clk_tck <= 0:
            return False
        # Field 22 of /proc/<pid>/stat is starttime (index 19 after comm ')').
        # /proc/stat btime is truncated to whole seconds, so add a 2-second
        # safety margin to avoid ignoring clients started right after
        # threshold_epoch.
        start_ticks = int(fields[19])
        start_epoch = boot_time + (start_ticks / clk_tck)
        return (start_epoch + 2.0) < threshold_epoch
    except (OSError, ValueError, IndexError):
        return False


def _scan_fifo_clients(
    fifo_path: pathlib.Path,
    exclude_pid: int | None = None,
    proc_root: pathlib.Path = pathlib.Path("/proc"),
    *,
    created_at: float | None = None,
) -> tuple[list[dict[str, Any]], bool]:
    """Scans `/proc` for same-UID processes holding `fifo_path`.

    Returns `(clients, scan_complete)`. Always collects all readable clients so
    status inspection works even when unrelated non-dumpable processes (e.g.
    `gpg-agent`, `sd-pam`) deny `/proc/<pid>/fd`. Marks `scan_complete=False`
    if `/proc` cannot be scanned or a live same-UID process started at or after
    `created_at` (defaulting to the FIFO's `st_ctime`) denies `/proc/<pid>/fd`,
    so leaked-token recovery fails closed.
    """
    try:
        st = os.stat(fifo_path)
    except OSError:
        return [], False
    target_key = (st.st_dev, st.st_ino)
    threshold_epoch = st.st_ctime if created_at is None else created_at
    uid = os.getuid()
    my_pid = os.getpid()
    clients: list[dict[str, Any]] = []
    scan_complete = True
    boot_time: float | None = None
    boot_time_loaded = False

    try:
        with os.scandir(proc_root) as proc_it:
            proc_entries = list(proc_it)
    except OSError:
        return [], False

    for entry in proc_entries:
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == my_pid or (exclude_pid is not None and pid == exclude_pid):
            continue
        try:
            if entry.stat(follow_symlinks=False).st_uid != uid:
                continue
            pid_dir = proc_root / str(pid)
            fd_dir = pid_dir / "fd"
            has_fifo = False
            try:
                with os.scandir(fd_dir) as fd_it:
                    for fd_entry in fd_it:
                        try:
                            fd_st = os.stat(fd_entry.path)
                            if (fd_st.st_dev, fd_st.st_ino) == target_key:
                                has_fifo = True
                                break
                        except OSError:
                            continue
            except PermissionError:
                if not boot_time_loaded:
                    boot_time = _read_boot_time_sec(proc_root)
                    boot_time_loaded = True
                if not _pid_can_be_ignored_on_eacces(
                    pid_dir, threshold_epoch, boot_time=boot_time
                ):
                    scan_complete = False
                continue
            if not has_fifo:
                continue

            comm = ""
            try:
                with open(
                    pid_dir / "comm", "r", encoding="utf-8", errors="replace"
                ) as f:
                    comm = f.read().strip()
            except OSError:
                pass

            cwd = ""
            try:
                cwd = os.readlink(pid_dir / "cwd")
            except OSError:
                pass

            cmdline = ""
            try:
                with open(pid_dir / "cmdline", "rb") as f:
                    raw = f.read().split(b"\0")
                    args = [
                        a.decode("utf-8", errors="replace") for a in raw if a
                    ]
                    cmdline = " ".join(shlex.quote(a) for a in args)
            except OSError:
                pass

            clients.append(
                {
                    "pid": pid,
                    "comm": comm,
                    "cwd": cwd,
                    "cmdline": cmdline,
                }
            )
        except OSError:
            continue

    return clients, scan_complete


def find_fifo_clients(
    fifo_path: pathlib.Path,
    exclude_pid: int | None = None,
    proc_root: pathlib.Path = pathlib.Path("/proc"),
) -> list[dict[str, Any]]:
    """Returns all readable same-UID processes currently holding `fifo_path`."""
    clients, _ = _scan_fifo_clients(
        fifo_path, exclude_pid=exclude_pid, proc_root=proc_root
    )
    return clients


def _validate_fifo_path(fifo_path: pathlib.Path) -> None:
    """Rejects whitespace in `fifo_path` (breaks MAKEFLAGS token splitting)."""
    raw = str(fifo_path)
    if any(ch.isspace() for ch in raw):
        raise ValueError(
            f"FIFO path must not contain whitespace (breaks MAKEFLAGS "
            f"tokenization): {raw!r}"
        )


def format_makeflags(existing: str, fifo_path: pathlib.Path) -> str:
    """Preserves existing MAKEFLAGS while setting --jobserver-auth=fifo:path."""
    _validate_fifo_path(fifo_path)
    tokens = existing.split()
    auth_flag = f"--jobserver-auth=fifo:{fifo_path}"
    if "--" in tokens:
        sep_idx = tokens.index("--")
        before = [
            t
            for t in tokens[:sep_idx]
            if not t.startswith("--jobserver-auth=")
            and not t.startswith("--jobserver-fds=")
        ]
        after = tokens[sep_idx:]
        return " ".join([*before, auth_flag, *after])
    filtered = [
        t
        for t in tokens
        if not t.startswith("--jobserver-auth=")
        and not t.startswith("--jobserver-fds=")
    ]
    filtered.append(auth_flag)
    return " ".join(filtered)


def compute_mem_ceiling_tokens(
    *,
    mem_avail: int,
    base_tokens: int,
    min_tokens: int,
    mem_soft: int,
    mem_hard: int,
) -> int:
    """Computes the maximum allowed base token count under memory pressure.

    Args:
        mem_avail: Currently available system memory in bytes (`MemAvailable`).
        base_tokens: Nominal baseline token count (dimensionless count).
        min_tokens: Minimum token floor under severe memory pressure (count).
        mem_soft: Soft memory threshold in bytes; throttling begins below this.
        mem_hard: Hard memory threshold in bytes; throttles to `min_tokens` at
            or below this value.

    Returns:
        Token ceiling in `[min_tokens, base_tokens]` (or `base_tokens` when
        memory is healthy or thresholds are non-positive/inverted).
    """
    if mem_avail <= 0 or mem_avail >= mem_soft or mem_soft <= mem_hard:
        return base_tokens
    if mem_avail <= mem_hard:
        return min_tokens
    frac = (mem_avail - mem_hard) / float(mem_soft - mem_hard)
    return max(
        min_tokens,
        min(
            base_tokens,
            int(round(min_tokens + frac * (base_tokens - min_tokens))),
        ),
    )


def regulate_tokens_step(
    fifo: JobserverFifo,
    *,
    issued_tokens: int,
    base_tokens: int,
    max_tokens: int,
    min_tokens: int,
    mem_avail: int,
    mem_soft: int,
    mem_hard: int,
    cpu_util_pct: float,
    cpu_target_pct: float,
    cpu_high_pct: float,
    runnable: int,
    cpus: int,
) -> int:
    """Executes one regulation step on `fifo` and returns the new `issued_tokens`.

    Args:
        fifo: Open `JobserverFifo` wrapper for the jobserver pipe.
        issued_tokens: Current total tokens issued by the daemon (count).
        base_tokens: Baseline local token count (count).
        max_tokens: Upper bound on total issued tokens with dynamic scaling.
        min_tokens: Emergency token floor under hard memory pressure (count).
        mem_avail: Available system memory in bytes (`MemAvailable`).
        mem_soft: Soft memory threshold in bytes.
        mem_hard: Hard memory threshold in bytes.
        cpu_util_pct: Smoothed CPU busy percentage in `[0.0, 100.0]`.
        cpu_target_pct: CPU busy percentage below which dynamic tokens may grow.
        cpu_high_pct: CPU busy percentage at/above which dynamic tokens reclaim.
        runnable: Currently runnable kernel threads from `/proc/loadavg`.
        cpus: Available logical CPU count.

    Returns:
        Updated `issued_tokens` count. May drop below `base_tokens` (down to
        `min_tokens`) under memory pressure, or rise above `base_tokens` (up to
        `max_tokens`) when CPU and memory have headroom. Unclaimed tokens left
        standing in the FIFO are capped at `base_tokens`.
    """
    in_fifo = fifo.unread_bytes()

    # Synchronize accounting if extra tokens were returned to the FIFO (e.g.
    # from a client outliving a previous daemon restart).
    if in_fifo > issued_tokens:
        issued_tokens = in_fifo

    # If max_tokens was lowered (e.g. via live config reload), drain surplus.
    if issued_tokens > max_tokens and in_fifo > 0:
        reclaim = min(issued_tokens - max_tokens, in_fifo)
        issued_tokens -= fifo.read_tokens(reclaim)
        in_fifo = fifo.unread_bytes()

    # 1. Memory pressure regulation vs dynamic token scaling.
    if mem_avail > 0 and mem_avail < mem_soft:
        mem_ceiling = compute_mem_ceiling_tokens(
            mem_avail=mem_avail,
            base_tokens=base_tokens,
            min_tokens=min_tokens,
            mem_soft=mem_soft,
            mem_hard=mem_hard,
        )
        if issued_tokens > mem_ceiling and in_fifo > 0:
            withdraw = min(issued_tokens - mem_ceiling, in_fifo)
            issued_tokens -= fifo.read_tokens(withdraw)
        elif issued_tokens < mem_ceiling:
            release = min(8, mem_ceiling - issued_tokens)
            issued_tokens += fifo.write_tokens(release)
        return issued_tokens

    # Memory is healthy (MemAvailable >= mem_soft).
    # Restore up to base_tokens if previously throttled below base_tokens.
    if issued_tokens < base_tokens:
        release = min(max(8, base_tokens // 4), base_tokens - issued_tokens)
        issued_tokens += fifo.write_tokens(release)
        in_fifo = fifo.unread_bytes()

    # Never allow more than `base_tokens` unclaimed tokens to sit in the FIFO.
    # Dynamic tokens above `base_tokens` exist only while checked out.
    if issued_tokens > base_tokens and in_fifo > base_tokens:
        excess = min(issued_tokens - base_tokens, in_fifo - base_tokens)
        issued_tokens -= fifo.read_tokens(excess)
        in_fifo = fifo.unread_bytes()

    # Reclaim dynamic tokens if CPU is saturated or idle FIFO buffer is high.
    high_idle_watermark = max(1, base_tokens // 2)
    cpu_overloaded = cpu_util_pct >= cpu_high_pct or runnable > int(cpus * 1.25)
    if issued_tokens > base_tokens and in_fifo > 0:
        if cpu_overloaded:
            reclaim = min(
                issued_tokens - base_tokens,
                in_fifo,
                max(4, base_tokens // 4),
            )
            issued_tokens -= fifo.read_tokens(reclaim)
            in_fifo = fifo.unread_bytes()
        elif in_fifo > high_idle_watermark:
            reclaim = min(
                issued_tokens - base_tokens,
                in_fifo - high_idle_watermark,
            )
            issued_tokens -= fifo.read_tokens(reclaim)
            in_fifo = fifo.unread_bytes()

    # Rate-limited dynamic token additions (up to max_tokens) when builds are
    # actively consuming tokens (in_fifo < low_fifo_watermark) and local CPUs
    # have headroom. Additions are capped to at most low_fifo_watermark
    # unclaimed tokens and at most 0.25 * base_tokens per step so CPU metrics
    # can react if a concurrent local build starts.
    low_fifo_watermark = max(1, min(base_tokens - 1, base_tokens // 3))
    cpu_has_headroom = cpu_util_pct < cpu_target_pct and runnable <= int(
        cpus * 1.05
    )
    if (
        max_tokens > base_tokens
        and issued_tokens < max_tokens
        and in_fifo < low_fifo_watermark
        and cpu_has_headroom
    ):
        headroom_frac = max(
            0.2,
            (cpu_target_pct - cpu_util_pct) / max(1.0, cpu_target_pct),
        )
        step = max(2, int(round(base_tokens * 0.25 * headroom_frac)))
        mint = min(
            max_tokens - issued_tokens,
            low_fifo_watermark - in_fifo,
            base_tokens - in_fifo,
            step,
        )
        if mint > 0:
            issued_tokens += fifo.write_tokens(mint)

    return issued_tokens


def _build_status_snapshot(
    *,
    fifo_path: pathlib.Path,
    config_path: pathlib.Path,
    cpus: int,
    base_tokens: int,
    max_tokens: int,
    min_tokens: int,
    issued_tokens: int,
    in_fifo: int,
    checked_out: int,
    peak_checked_out: int,
    elastic_tokens: int,
    throttled_tokens: int,
    recovered_total: int,
    cpu_util_pct: float,
    cpu_target_pct: float,
    cpu_high_pct: float,
    runnable: int,
    mem_total: int,
    mem_avail: int,
    mem_soft: int,
    mem_hard: int,
    load1: float,
    load5: float,
    load15: float,
    active_clients: list[JsonObject],
) -> StatusSnapshot:
    return StatusSnapshot(
        pid=os.getpid(),
        fifo_path=str(fifo_path),
        config_path=str(config_path),
        updated_at=time.time(),
        cpus=cpus,
        base_tokens=base_tokens,
        max_tokens=max_tokens,
        min_tokens=min_tokens,
        issued_tokens=issued_tokens,
        in_fifo_tokens=in_fifo,
        checked_out_tokens=max(0, checked_out),
        peak_checked_out_tokens=peak_checked_out,
        elastic_tokens=elastic_tokens,
        throttled_tokens=throttled_tokens,
        recovered_tokens_total=recovered_total,
        cpu_util_pct=round(cpu_util_pct, 1),
        cpu_target_pct=cpu_target_pct,
        cpu_high_pct=cpu_high_pct,
        runnable_threads=runnable,
        mem_total_bytes=mem_total,
        mem_available_bytes=mem_avail,
        mem_soft_floor_bytes=mem_soft,
        mem_hard_floor_bytes=mem_hard,
        loadavg=[round(load1, 2), round(load5, 2), round(load15, 2)],
        active_clients=active_clients,
    )


def _extract_cli_overrides(args: argparse.Namespace) -> JobserverConfig:
    """Extracts non-None CLI threshold arguments into a config."""
    keys = (
        "jobs",
        "jobs_mult",
        "max_jobs",
        "max_jobs_mult",
        "min_jobs",
        "min_jobs_div",
        "cpu_target_pct",
        "cpu_high_pct",
        "mem_soft_gb",
        "mem_soft_pct",
        "mem_hard_gb",
        "mem_hard_pct",
    )
    res = {
        k: getattr(args, k) for k in keys if getattr(args, k, None) is not None
    }
    return JobserverConfig.from_dict(res)


def _is_lock_held(lock_path: pathlib.Path) -> bool:
    """Returns True if another open file description holds flock on `lock_path`."""
    try:
        st = lock_path.lstat()
    except OSError:
        return False
    if not stat.S_ISREG(st.st_mode):
        return False
    try:
        fd = os.open(lock_path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    except OSError:
        return False
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        except OSError:
            return False
        try:
            fcntl.flock(fd, fcntl.LOCK_UN)
        except OSError:
            pass
        return False
    finally:
        os.close(fd)


def _pid_holds_path(
    pid: int,
    target_path: pathlib.Path,
    proc_root: pathlib.Path = pathlib.Path("/proc"),
) -> bool:
    """Returns True if `pid` currently has `target_path`'s inode open in `/proc`."""
    try:
        target_st = target_path.lstat()
    except OSError:
        return False
    fd_dir = proc_root / str(pid) / "fd"
    if not fd_dir.is_dir():
        return False
    target_key = (target_st.st_dev, target_st.st_ino)
    try:
        with os.scandir(fd_dir) as fd_it:
            for fd_entry in fd_it:
                try:
                    fd_st = os.stat(fd_entry.path)
                    if (fd_st.st_dev, fd_st.st_ino) == target_key:
                        return True
                except OSError:
                    continue
    except OSError:
        return False
    return False


def _get_live_daemon_pid(
    fifo_path: pathlib.Path,
    proc_root: pathlib.Path = pathlib.Path("/proc"),
) -> int | None:
    """Returns the verified live daemon PID from `.status.json`, or `None`."""
    status_path = default_status_path(fifo_path)
    if not status_path.is_file():
        return None
    try:
        data = json.loads(status_path.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            return None
        raw_pid = data.get("pid", 0)
        if isinstance(raw_pid, bool):
            return None
        pid = int(raw_pid)
        if pid <= 0:
            return None
        os.kill(pid, 0)
    except (
        OSError,
        UnicodeDecodeError,
        json.JSONDecodeError,
        ValueError,
        TypeError,
        AttributeError,
    ):
        return None
    lock_path = default_lock_path(fifo_path)
    if not _is_lock_held(lock_path):
        return None
    # Verify the PID holds BOTH the daemon lock file (distinguishing the daemon
    # from build clients) and the FIFO inode.
    if not _pid_holds_path(pid, lock_path, proc_root=proc_root):
        return None
    if not _pid_holds_path(pid, fifo_path, proc_root=proc_root):
        return None
    return pid


def _resolve_path(path: pathlib.Path) -> pathlib.Path:
    """Expands `~` and resolves a path to an absolute canonical Path."""
    return path.expanduser().resolve()


def cmd_daemon(args: argparse.Namespace) -> int:
    """Runs the persistent FIFO jobserver and resource regulator loop."""
    cpus = available_cpus()
    mem_total, _ = read_meminfo()
    config_path = _resolve_path(args.config)
    cli_overrides = _extract_cli_overrides(args)

    cfg_mtime = -1.0
    file_cfg = load_config_file(config_path)
    if config_path.is_file():
        try:
            cfg_mtime = config_path.stat().st_mtime
        except OSError:
            pass

    params = resolve_thresholds(cpus, mem_total, file_cfg, cli_overrides)
    base_tokens = params["base_tokens"]
    max_tokens = params["max_tokens"]
    min_tokens = params["min_tokens"]
    cpu_target_pct = params["cpu_target_pct"]
    cpu_high_pct = params["cpu_high_pct"]
    mem_soft = params["mem_soft_bytes"]
    mem_hard = params["mem_hard_bytes"]

    fifo_path = _resolve_path(args.fifo)
    try:
        _validate_fifo_path(fifo_path)
    except ValueError as exc:
        _msg(str(exc), err=True)
        return 1
    status_path = default_status_path(fifo_path)
    lock_path = default_lock_path(fifo_path)

    try:
        _ensure_private_dir(fifo_path.parent)
        if lock_path.parent != fifo_path.parent:
            _ensure_private_dir(lock_path.parent)
        lock_fd = os.open(
            lock_path,
            os.O_CREAT | os.O_RDWR | getattr(os, "O_NOFOLLOW", 0),
            0o600,
        )
    except OSError as exc:
        _msg(
            f"Cannot initialize runtime directory or lock {lock_path}: {exc}",
            err=True,
        )
        return 1

    acquired = False
    for attempt in range(5):
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            acquired = True
            break
        except BlockingIOError:
            if attempt < 4:
                time.sleep(0.02)
        except OSError:
            break
    if not acquired:
        os.close(lock_fd)
        _msg(f"Another daemon holds lock {lock_path}.", err=True)
        return 1

    # Capture daemon start time once before opening the FIFO so later token
    # writes (which advance the FIFO inode's st_ctime on Linux) never relax
    # fail-closed EACCES filtering in _scan_fifo_clients.
    daemon_start_epoch = time.time()
    try:
        try:
            st = fifo_path.lstat()
        except FileNotFoundError:
            os.mkfifo(fifo_path, 0o600)
        else:
            if not stat.S_ISFIFO(st.st_mode):
                raise OSError(
                    f"Refusing to overwrite non-FIFO path {fifo_path}"
                )
        os.chmod(fifo_path, 0o600)
        fifo = JobserverFifo(fifo_path)
        fifo.open()
    except OSError as exc:
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_UN)
        except OSError:
            pass
        os.close(lock_fd)
        _msg(f"Cannot create FIFO {fifo_path}: {exc}", err=True)
        return 1

    # Drain any leftover tokens from a previous daemon instance and populate.
    fifo.read_tokens(1024 * 1024)
    issued_tokens = fifo.write_tokens(base_tokens)

    orphan_ticks = 0
    last_proc_scan = 0.0
    last_cfg_check = 0.0
    last_status_write = -100.0
    last_reported_issued = -1
    active_clients: list[dict[str, Any]] = []
    recovered_total = 0
    peak_checked_out = 0

    prev_busy, prev_total = read_cpu_jiffies()
    cpu_util_pct = 0.0

    stop_requested = False
    reload_requested = False

    def handle_stop(_signum: int, _frame: Any) -> None:
        nonlocal stop_requested
        stop_requested = True

    def handle_hup(_signum: int, _frame: Any) -> None:
        nonlocal reload_requested
        reload_requested = True

    signal.signal(signal.SIGTERM, handle_stop)
    signal.signal(signal.SIGINT, handle_stop)
    signal.signal(signal.SIGHUP, handle_hup)

    _msg(
        f"Started on {fifo_path} "
        f"(cpus={cpus}, base_tokens={base_tokens}, max_tokens={max_tokens}, "
        f"min_tokens={min_tokens}, cpu_target={cpu_target_pct:.0f}%, "
        f"mem_soft={mem_soft / GIB:.1f}GiB, mem_hard={mem_hard / GIB:.1f}GiB)",
        flush=True,
    )

    try:
        while not stop_requested:
            now = time.monotonic()

            # Check for hot-reload of config.json periodically or
            # unconditionally when SIGHUP is received.
            was_sighup = reload_requested
            if was_sighup or (now - last_cfg_check >= _CFG_CHECK_INTERVAL_SEC):
                last_cfg_check = now
                reload_requested = False
                new_mtime = -1.0
                if config_path.is_file():
                    try:
                        new_mtime = config_path.stat().st_mtime
                    except OSError:
                        pass
                if was_sighup or new_mtime != cfg_mtime:
                    cfg_mtime = new_mtime
                    file_cfg = load_config_file(config_path)
                    params = resolve_thresholds(
                        cpus, mem_total, file_cfg, cli_overrides
                    )
                    base_tokens = params["base_tokens"]
                    max_tokens = params["max_tokens"]
                    min_tokens = params["min_tokens"]
                    cpu_target_pct = params["cpu_target_pct"]
                    cpu_high_pct = params["cpu_high_pct"]
                    mem_soft = params["mem_soft_bytes"]
                    mem_hard = params["mem_hard_bytes"]
                    last_reported_issued = -1
                    _msg(
                        f"Reloaded config: "
                        f"base_tokens={base_tokens}, max_tokens={max_tokens}, "
                        f"min_tokens={min_tokens}, "
                        f"cpu_target={cpu_target_pct:.0f}%, "
                        f"mem_soft={mem_soft / GIB:.1f}GiB, "
                        f"mem_hard={mem_hard / GIB:.1f}GiB",
                        flush=True,
                    )

            mem_total, mem_avail = read_meminfo()
            cur_busy, cur_total = read_cpu_jiffies()
            if cur_total > 0:
                if cur_total > prev_total:
                    inst_pct = (
                        100.0
                        * (cur_busy - prev_busy)
                        / float(cur_total - prev_total)
                    )
                    cpu_util_pct = 0.6 * inst_pct + 0.4 * cpu_util_pct
                prev_busy, prev_total = cur_busy, cur_total

            load1, load5, load15, runnable = read_loadavg_and_runnable()
            in_fifo = fifo.unread_bytes()
            checked_out = max(0, issued_tokens - in_fifo)
            peak_checked_out = max(peak_checked_out, checked_out)

            issued_tokens = regulate_tokens_step(
                fifo=fifo,
                issued_tokens=issued_tokens,
                base_tokens=base_tokens,
                max_tokens=max_tokens,
                min_tokens=min_tokens,
                mem_avail=mem_avail,
                mem_soft=mem_soft,
                mem_hard=mem_hard,
                cpu_util_pct=cpu_util_pct,
                cpu_target_pct=cpu_target_pct,
                cpu_high_pct=cpu_high_pct,
                runnable=runnable,
                cpus=cpus,
            )

            in_fifo = fifo.unread_bytes()
            checked_out = issued_tokens - in_fifo
            peak_checked_out = max(peak_checked_out, max(0, checked_out))

            # Scan /proc when tokens are checked out or dynamic tokens are
            # active (skip when idle under memory pressure).
            if (
                checked_out != 0
                or issued_tokens > base_tokens
                or active_clients
            ):
                if now - last_proc_scan >= _PROC_SCAN_INTERVAL_SEC:
                    last_proc_scan = now
                    in_fifo_before = fifo.unread_bytes()
                    scanned_clients, scan_complete = _scan_fifo_clients(
                        fifo_path, created_at=daemon_start_epoch
                    )
                    active_clients = scanned_clients
                    if not scan_complete:
                        # Scan was incomplete (e.g. recently started
                        # non-dumpable process); fail closed and skip orphan
                        # recovery while still reporting readable clients.
                        orphan_ticks = 0
                    else:
                        # Re-read FIFO bytes after /proc scan so a client that
                        # acquired tokens during the scan is not mistaken for an
                        # orphan, and a client that just returned its final
                        # token and exited is accounted for before checking
                        # leaks.
                        in_fifo = fifo.unread_bytes()
                        if in_fifo > issued_tokens:
                            issued_tokens = in_fifo
                        checked_out = max(0, issued_tokens - in_fifo)
                        if in_fifo < in_fifo_before:
                            orphan_ticks = 0
                        elif not active_clients and (
                            checked_out != 0 or issued_tokens > base_tokens
                        ):
                            orphan_ticks += 1
                            if orphan_ticks >= 2:
                                target_idle = (
                                    compute_mem_ceiling_tokens(
                                        mem_avail=mem_avail,
                                        base_tokens=base_tokens,
                                        min_tokens=min_tokens,
                                        mem_soft=mem_soft,
                                        mem_hard=mem_hard,
                                    )
                                    if (mem_avail > 0 and mem_avail < mem_soft)
                                    else base_tokens
                                )
                                in_fifo_now = fifo.unread_bytes()
                                if in_fifo_now < in_fifo_before:
                                    orphan_ticks = 0
                                else:
                                    checked_out_now = max(
                                        0, issued_tokens - in_fifo_now
                                    )
                                    if in_fifo_now < target_idle:
                                        delta = target_idle - in_fifo_now
                                        written = fifo.write_tokens(delta)
                                        issued_tokens = in_fifo_now + written
                                        if checked_out_now > 0 and written > 0:
                                            leaked = min(
                                                written, checked_out_now
                                            )
                                            recovered_total += leaked
                                            _msg(
                                                f"Recovered {leaked} leaked "
                                                f"token(s) after unclean exit.",
                                                flush=True,
                                            )
                                    elif in_fifo_now > target_idle:
                                        drained = fifo.read_tokens(
                                            in_fifo_now - target_idle
                                        )
                                        issued_tokens = in_fifo_now - drained
                                    else:
                                        issued_tokens = in_fifo_now
                                    orphan_ticks = 0
                                    in_fifo = fifo.unread_bytes()
                                    checked_out = max(
                                        0, issued_tokens - in_fifo
                                    )
                                    last_reported_issued = -1
                        else:
                            orphan_ticks = 0
            else:
                orphan_ticks = 0

            throttled_tokens = max(0, base_tokens - issued_tokens)
            elastic_tokens = max(0, issued_tokens - base_tokens)

            # Write status snapshot on token changes or periodically.
            interval = (
                1.0
                if (checked_out > 0 or issued_tokens != base_tokens)
                else 5.0
            )
            if (
                issued_tokens != last_reported_issued
                or now - last_status_write >= interval
            ):
                last_status_write = now
                last_reported_issued = issued_tokens
                snapshot = _build_status_snapshot(
                    fifo_path=fifo_path,
                    config_path=config_path,
                    cpus=cpus,
                    base_tokens=base_tokens,
                    max_tokens=max_tokens,
                    min_tokens=min_tokens,
                    issued_tokens=issued_tokens,
                    in_fifo=in_fifo,
                    checked_out=checked_out,
                    peak_checked_out=peak_checked_out,
                    elastic_tokens=elastic_tokens,
                    throttled_tokens=throttled_tokens,
                    recovered_total=recovered_total,
                    cpu_util_pct=cpu_util_pct,
                    cpu_target_pct=cpu_target_pct,
                    cpu_high_pct=cpu_high_pct,
                    runnable=runnable,
                    mem_total=mem_total,
                    mem_avail=mem_avail,
                    mem_soft=mem_soft,
                    mem_hard=mem_hard,
                    load1=load1,
                    load5=load5,
                    load15=load15,
                    active_clients=active_clients,
                )
                status_obj = snapshot.to_dict()
                try:
                    _atomic_write_text(
                        status_path,
                        json.dumps(status_obj, indent=2) + "\n",
                        mode=0o600,
                    )
                except OSError:
                    pass

            # Poll faster when builds are active so dynamic scaling responds
            # quickly; poll more slowly when completely idle.
            time.sleep(
                _ACTIVE_SLEEP_SEC
                if (checked_out > 0 or issued_tokens != base_tokens)
                else _IDLE_SLEEP_SEC
            )
    finally:
        # Unlink the FIFO path before closing the O_RDWR descriptor so no
        # client or LD_PRELOAD tracer (e.g. fsatrace) can open the FIFO
        # O_RDONLY after the last writer closes. Never unlink lock_path so
        # concurrent daemons always contend on the same lock inode.
        fifo_path.unlink(missing_ok=True)
        fifo.close()
        status_path.unlink(missing_ok=True)
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_UN)
        except OSError:
            pass
        os.close(lock_fd)
        _msg("Stopped.", flush=True)

    return 0


def cmd_status(args: argparse.Namespace) -> int:
    """Displays live jobserver status, resource metrics, and active builds."""
    fifo_path = _resolve_path(args.fifo)
    config_path = _resolve_path(args.config)
    status_path = default_status_path(fifo_path)
    status_data: dict[str, Any] = {}
    if status_path.is_file():
        try:
            loaded = json.loads(status_path.read_text(encoding="utf-8"))
            if isinstance(loaded, dict):
                status_data = loaded
        except (OSError, UnicodeDecodeError, json.JSONDecodeError):
            pass

    fifo_exists = False
    in_fifo = 0
    try:
        if stat.S_ISFIFO(fifo_path.lstat().st_mode):
            fifo_exists = True
            fifo = JobserverFifo(fifo_path)
            fifo.open(os.O_RDONLY | os.O_NONBLOCK)
            try:
                in_fifo = fifo.unread_bytes()
            finally:
                fifo.close()
    except OSError:
        pass

    daemon_pid = _get_live_daemon_pid(fifo_path)
    if daemon_pid is None:
        status_data = {}
    fifo_active = fifo_exists and (daemon_pid is not None)
    clients = find_fifo_clients(fifo_path, exclude_pid=daemon_pid)
    cpus = available_cpus()
    mem_total, mem_avail = read_meminfo()
    load1, load5, load15, runnable = read_loadavg_and_runnable()

    file_cfg = load_config_file(config_path)
    defaults = resolve_thresholds(cpus, mem_total, file_cfg)

    base_tokens = status_data.get("base_tokens", defaults["base_tokens"])
    max_tokens = status_data.get("max_tokens", defaults["max_tokens"])
    min_tokens = status_data.get("min_tokens", defaults["min_tokens"])
    issued_tokens = status_data.get("issued_tokens", base_tokens)
    throttled = max(0, base_tokens - issued_tokens)
    elastic = max(0, issued_tokens - base_tokens)
    checked_out = max(0, issued_tokens - in_fifo) if fifo_active else 0

    status_summary = {
        "fifo_path": str(fifo_path),
        "config_path": str(config_path),
        "fifo_active": fifo_active,
        "daemon_pid": daemon_pid,
        "cpus": cpus,
        "base_tokens": base_tokens,
        "max_tokens": max_tokens,
        "min_tokens": min_tokens,
        "issued_tokens": issued_tokens,
        "in_fifo_tokens": in_fifo,
        "checked_out_tokens": checked_out,
        "peak_checked_out_tokens": max(
            checked_out, status_data.get("peak_checked_out_tokens", 0)
        ),
        "elastic_tokens": elastic,
        "throttled_tokens": throttled,
        "recovered_tokens_total": status_data.get("recovered_tokens_total", 0),
        "cpu_util_pct": status_data.get("cpu_util_pct", 0.0),
        "cpu_target_pct": status_data.get(
            "cpu_target_pct", defaults["cpu_target_pct"]
        ),
        "cpu_high_pct": status_data.get(
            "cpu_high_pct", defaults["cpu_high_pct"]
        ),
        "runnable_threads": runnable,
        "mem_total_gib": round(mem_total / GIB, 2),
        "mem_available_gib": round(mem_avail / GIB, 2),
        "mem_soft_floor_gib": round(
            status_data.get("mem_soft_floor_bytes", defaults["mem_soft_bytes"])
            / GIB,
            2,
        ),
        "mem_hard_floor_gib": round(
            status_data.get("mem_hard_floor_bytes", defaults["mem_hard_bytes"])
            / GIB,
            2,
        ),
        "loadavg": [round(load1, 2), round(load5, 2), round(load15, 2)],
        "makeflags": os.environ.get("MAKEFLAGS", ""),
        "active_clients": clients,
    }

    if args.json:
        print(json.dumps(status_summary, indent=2))
        return 0 if fifo_active else 1

    state_str = "ACTIVE" if fifo_active else "INACTIVE"
    peak_tok = status_summary["peak_checked_out_tokens"]
    print(f"Build Jobserver: {state_str} ({fifo_path})")
    print(f"  Daemon PID:      {daemon_pid or 'not running'}")
    print(
        f"  Job Tokens:      {checked_out} in use / {in_fifo} available / "
        f"{issued_tokens} issued "
        f"(base {base_tokens}, dynamic +{elastic}, throttled -{throttled}, "
        f"max {max_tokens}, min {min_tokens}, peak {peak_tok})"
    )
    print(
        f"  CPU Headroom:    {status_summary['cpu_util_pct']:.1f}% busy, "
        f"{runnable} runnable / {cpus} CPUs "
        f"(scale-up < {status_summary['cpu_target_pct']:.0f}%, "
        f"reclaim > {status_summary['cpu_high_pct']:.0f}%)"
    )
    print(
        f"  Memory:          {status_summary['mem_available_gib']:.1f} GiB available / "
        f"{status_summary['mem_total_gib']:.1f} GiB total "
        f"(throttle below {status_summary['mem_soft_floor_gib']:.1f} GiB -> "
        f"floor {status_summary['mem_hard_floor_gib']:.1f} GiB)"
    )
    print(f"  Load Average:    {load1:.2f}, {load5:.2f}, {load15:.2f}")
    print(f"  Config File:     {config_path}")
    print(f"  Env MAKEFLAGS:   {status_summary['makeflags'] or '(unset)'}")
    print(f"  Active Builds:   {len(clients)}")
    for c in clients:
        short_cmd = " ".join(c["cmdline"].split())
        if len(short_cmd) > 120:
            short_cmd = short_cmd[:117] + "..."
        print(f"    - PID {c['pid']} ({c['comm']}) in {c['cwd']}: {short_cmd}")
    return 0 if fifo_active else 1


def _signal_daemon_reload(fifo_path: pathlib.Path) -> None:
    """Sends SIGHUP to the running daemon if its PID is alive."""
    pid = _get_live_daemon_pid(fifo_path)
    if pid is not None:
        try:
            os.kill(pid, signal.SIGHUP)
        except OSError:
            pass


def cmd_config(args: argparse.Namespace) -> int:
    """Views or updates persistent job, CPU, and memory threshold overrides."""
    config_path = _resolve_path(args.config)
    fifo_path = _resolve_path(args.fifo)
    cpus = available_cpus()
    mem_total, _ = read_meminfo()

    if args.reset:
        config_path.unlink(missing_ok=True)
        _signal_daemon_reload(fifo_path)
        if not args.json:
            print(f"Reset {config_path} to workstation-auto-scaled defaults.")

    overrides = _extract_cli_overrides(args)
    if any(v is not None for v in overrides.to_dict().values()):
        current = _merge_config_overrides(
            load_config_file(config_path), overrides
        )
        _atomic_write_text(
            config_path,
            json.dumps(current.to_dict(), indent=2, sort_keys=True) + "\n",
        )
        _signal_daemon_reload(fifo_path)
        if not args.json:
            print(f"Updated {config_path} and signaled daemon reload.")

    saved = load_config_file(config_path)
    effective = resolve_thresholds(cpus, mem_total, saved)
    eff: dict[str, Any] = {
        "cpus": cpus,
        "mem_total_gib": round(mem_total / GIB, 2),
        "base_tokens": effective["base_tokens"],
        "max_tokens": effective["max_tokens"],
        "min_tokens": effective["min_tokens"],
        "cpu_target_pct": effective["cpu_target_pct"],
        "cpu_high_pct": effective["cpu_high_pct"],
        "mem_soft_gib": round(effective["mem_soft_bytes"] / GIB, 2),
        "mem_hard_gib": round(effective["mem_hard_bytes"] / GIB, 2),
    }
    config_summary: dict[str, Any] = {
        "config_path": str(config_path),
        "saved_overrides": saved,
        "effective": eff,
    }
    if args.json:
        print(
            json.dumps(
                config_summary,
                default=lambda o: o.to_dict() if hasattr(o, "to_dict") else o,
                indent=2,
            )
        )
        return 0
    saved_dict = saved.to_dict()
    saved_str = (
        json.dumps(saved_dict)
        if saved_dict
        else "(none - using auto-scaled defaults)"
    )
    print(f"Configuration ({config_path}):")
    print(f"  Saved Overrides: {saved_str}")
    print(f"  Workstation:     {cpus} CPUs, {eff['mem_total_gib']:.1f} GiB RAM")
    print(
        f"  Base Jobs:       {eff['base_tokens']} tokens "
        f"(+1 implicit = {eff['base_tokens'] + 1} local jobs)"
    )
    print(
        f"  Max Dynamic:     {eff['max_tokens']} tokens "
        f"(dynamic ceiling when local CPU < {eff['cpu_target_pct']:.0f}%)"
    )
    print(
        f"  Min Floor Jobs:  {eff['min_tokens']} tokens "
        f"(floor at hard memory limit)"
    )
    print(
        f"  CPU Thresholds:  scale-up < {eff['cpu_target_pct']:.0f}% busy, "
        f"reclaim > {eff['cpu_high_pct']:.0f}% busy"
    )
    print(
        f"  Mem Soft Floor:  {eff['mem_soft_gib']:.1f} GiB available "
        f"(begin throttling below this)"
    )
    print(
        f"  Mem Hard Floor:  {eff['mem_hard_gib']:.1f} GiB available "
        f"(throttle to min jobs at/below this)"
    )
    return 0


def _is_daemon_ready(fifo_path: pathlib.Path) -> bool:
    """Returns True if `fifo_path` is a FIFO backed by a live daemon PID."""
    try:
        if not stat.S_ISFIFO(fifo_path.lstat().st_mode):
            return False
    except OSError:
        return False
    return _get_live_daemon_pid(fifo_path) is not None


class SystemdUserService:
    """Thin wrapper around `systemctl --user` for `build-jobserver.service`."""

    def __init__(self, service_name: str = SERVICE_NAME) -> None:
        self.service_name = service_name

    def _run(
        self,
        *args: str,
        check: bool = False,
        quiet: bool = False,
        capture_stdout: bool = False,
    ) -> subprocess.CompletedProcess[str] | None:
        cmd = ["systemctl", "--user", *args]
        stdout: int | None = (
            subprocess.PIPE
            if capture_stdout
            else (subprocess.DEVNULL if quiet else None)
        )
        stderr: int | None = subprocess.DEVNULL if quiet else None
        try:
            return subprocess.run(
                cmd,
                stdout=stdout,
                stderr=stderr,
                text=capture_stdout,
                check=check,
            )
        except OSError:
            if check:
                raise
            return None

    def daemon_reload(
        self, *, check: bool = False, quiet: bool = False
    ) -> bool:
        res = self._run("daemon-reload", check=check, quiet=quiet)
        return res is not None and res.returncode == 0

    def reset_failed(self) -> bool:
        res = self._run("reset-failed", self.service_name, quiet=True)
        return res is not None and res.returncode == 0

    def is_active(self) -> bool:
        res = self._run("is-active", "--quiet", self.service_name, quiet=True)
        return res is not None and res.returncode == 0

    def is_starting_or_active(self) -> bool:
        res = self._run(
            "is-active", self.service_name, quiet=True, capture_stdout=True
        )
        if res is None:
            return False
        if res.returncode == 0:
            return True
        state = (res.stdout or "").strip()
        return state in ("active", "activating", "reloading")

    def matches_fifo(self, fifo_path: pathlib.Path) -> bool:
        """Returns True if the installed user unit targets `fifo_path`."""
        service_file = (
            _xdg_config_home() / "systemd" / "user" / self.service_name
        )
        if not service_file.is_file():
            return False
        try:
            text = service_file.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            return False
        target = str(fifo_path.expanduser().resolve())
        for line in text.splitlines():
            stripped = line.strip()
            if not stripped.startswith("ExecStart="):
                continue
            try:
                tokens = shlex.split(stripped[len("ExecStart=") :])
            except ValueError:
                return False
            for idx, tok in enumerate(tokens):
                if tok == "--fifo" and idx + 1 < len(tokens):
                    unit_fifo = (
                        tokens[idx + 1].replace("%%", "%").replace("$$", "$")
                    )
                    return (
                        str(pathlib.Path(unit_fifo).expanduser().resolve())
                        == target
                    )
                if tok.startswith("--fifo="):
                    unit_fifo = (
                        tok[len("--fifo=") :]
                        .replace("%%", "%")
                        .replace("$$", "$")
                    )
                    return (
                        str(pathlib.Path(unit_fifo).expanduser().resolve())
                        == target
                    )
        return False

    def start(self) -> bool:
        res = self._run("start", self.service_name, quiet=True)
        return res is not None and res.returncode == 0

    def enable(self, *, now: bool = False, check: bool = True) -> bool:
        cmd = (
            ["enable", "--now", self.service_name]
            if now
            else [
                "enable",
                self.service_name,
            ]
        )
        res = self._run(*cmd, check=check)
        return res is not None and res.returncode == 0

    def restart(self, *, check: bool = True) -> bool:
        res = self._run("restart", self.service_name, check=check)
        return res is not None and res.returncode == 0

    def disable(self, *, now: bool = False) -> bool:
        cmd = (
            ["disable", "--now", self.service_name]
            if now
            else [
                "disable",
                self.service_name,
            ]
        )
        res = self._run(*cmd, quiet=True)
        return res is not None and res.returncode == 0

    def set_environment(self, env_vars: dict[str, str]) -> bool:
        if not env_vars:
            return True
        assignments = [f"{k}={v}" for k, v in env_vars.items()]
        res = self._run("set-environment", *assignments, quiet=True)
        return res is not None and res.returncode == 0

    def unset_environment(self, *keys: str) -> bool:
        if not keys:
            return True
        res = self._run("unset-environment", *keys, quiet=True)
        return res is not None and res.returncode == 0


def _resolve_system_python() -> str:
    """Returns a stable system python3 path outside any Fuchsia checkout."""
    excluded_roots: list[pathlib.Path] = []
    if fuchsia_dir := os.environ.get("FUCHSIA_DIR"):
        excluded_roots.append(pathlib.Path(fuchsia_dir).resolve())
    for parent in _self_entry_path().parents:
        if (parent / ".git").exists() or (parent / ".jiri_root").exists():
            excluded_roots.append(parent)
            break
    clean_dirs: list[str] = []
    for raw_dir in os.environ.get("PATH", "").split(os.pathsep):
        if not raw_dir:
            continue
        resolved = pathlib.Path(raw_dir).expanduser().resolve()
        if any(resolved.is_relative_to(root) for root in excluded_roots):
            continue
        clean_dirs.append(raw_dir)
    if clean_dirs and (
        found := shutil.which("python3", path=os.pathsep.join(clean_dirs))
    ):
        return os.path.abspath(found)
    if os.access("/usr/bin/python3", os.X_OK):
        return "/usr/bin/python3"
    fallback = shutil.which("python3") or sys.executable or "/usr/bin/python3"
    return os.path.abspath(fallback)


def ensure_daemon_running(
    *,
    fifo_path: pathlib.Path,
    script_path: pathlib.Path,
    config_path: pathlib.Path,
    systemd: SystemdUserService | None = None,
) -> bool:
    """Ensures the jobserver FIFO exists and is backed by a running daemon."""
    if _is_daemon_ready(fifo_path):
        return True

    svc = systemd if systemd is not None else SystemdUserService()
    if svc.matches_fifo(fifo_path) and svc.start():
        for _ in range(50):
            if _is_daemon_ready(fifo_path):
                return True
            time.sleep(0.05)
        # Do not spawn a competing unmanaged daemon if systemd is still
        # starting or running the unit for this exact FIFO.
        if svc.is_starting_or_active():
            return False

    # Fallback: spawn detached daemon process directly.
    try:
        subprocess.Popen(
            [
                _resolve_system_python(),
                str(script_path),
                "daemon",
                "--fifo",
                str(fifo_path),
                "--config",
                str(config_path),
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except OSError:
        return False
    for _ in range(20):
        if _is_daemon_ready(fifo_path):
            return True
        time.sleep(0.05)
    return False


def _self_entry_path() -> pathlib.Path:
    """Returns the runnable file or `.pyz` archive path for this module."""
    loader = globals().get("__loader__")
    if isinstance(loader, zipimport.zipimporter) and getattr(
        loader, "archive", None
    ):
        return pathlib.Path(loader.archive).resolve()
    return pathlib.Path(__file__).resolve()


def cmd_env(args: argparse.Namespace) -> int:
    """Prints a shell `export MAKEFLAGS=...` command for the active FIFO."""
    fifo_path = _resolve_path(args.fifo)
    try:
        _validate_fifo_path(fifo_path)
    except ValueError as exc:
        _msg(str(exc), err=True)
        return 1
    config_path = _resolve_path(args.config)
    if not ensure_daemon_running(
        fifo_path=fifo_path,
        script_path=_self_entry_path(),
        config_path=config_path,
    ):
        _msg(f"Failed to start jobserver daemon for {fifo_path}.", err=True)
        return 1
    mf = format_makeflags(os.environ.get("MAKEFLAGS", ""), fifo_path)
    print(f"export MAKEFLAGS={shlex.quote(mf)}")
    return 0


def cmd_exec(args: argparse.Namespace) -> int:
    """Executes a command with `MAKEFLAGS` wired to the central jobserver."""
    cmd = list(args.cmd)
    if cmd and cmd[0] == "--":
        cmd = cmd[1:]
    if not cmd:
        print("Error: exec requires a command.", file=sys.stderr)
        return 2
    fifo_path = _resolve_path(args.fifo)
    try:
        _validate_fifo_path(fifo_path)
    except ValueError as exc:
        _msg(str(exc), err=True)
        return 1
    config_path = _resolve_path(args.config)
    if ensure_daemon_running(
        fifo_path=fifo_path,
        script_path=_self_entry_path(),
        config_path=config_path,
    ):
        os.environ["MAKEFLAGS"] = format_makeflags(
            os.environ.get("MAKEFLAGS", ""), fifo_path
        )
    else:
        _msg(
            f"Warning: failed to start jobserver daemon for {fifo_path}; "
            "running command without jobserver.",
            err=True,
        )
    try:
        os.execvp(cmd[0], cmd)
    except OSError as exc:
        _msg(f"Failed to exec {cmd[0]}: {exc}", err=True)
        return 127


def _read_own_source_text() -> str:
    """Reads the source text of this module from disk or a `.pyz` archive."""
    raw_file = __file__
    source_path = pathlib.Path(raw_file)
    if source_path.is_file():
        return source_path.read_text(encoding="utf-8")
    loader = globals().get("__loader__")
    if isinstance(loader, zipimport.zipimporter):
        return loader.get_data(raw_file).decode("utf-8")
    raise FileNotFoundError(raw_file)


_SAFE_SYSTEMD_TOKEN_RE = re.compile(r"^[A-Za-z0-9_./:@=+-]+$")


def _quote_systemd_exec_arg(arg: str) -> str:
    """Quotes an argument for systemd `ExecStart=`, escaping `%`, `$`, `\\`, `"`."""
    if "\n" in arg or "\r" in arg:
        raise ValueError(
            f"Newline not allowed in systemd ExecStart arg: {arg!r}"
        )
    if arg and _SAFE_SYSTEMD_TOKEN_RE.match(arg):
        return arg
    escaped = (
        arg.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("%", "%%")
        .replace("$", "$$")
    )
    return f'"{escaped}"'


def _quote_env_d_value(value: str) -> str:
    """Quotes a value for `environment.d(5)` double-quoted assignments.

    Rejects newlines and `$`/backticks because `systemd-environment-d-generator`
    expands `$VAR` references even inside double quotes.
    """
    if any(ch in value for ch in ("\n", "\r", "$", "`")):
        raise ValueError(
            f"Unsupported character (newline, '$', or '`') in environment.d "
            f"value: {value!r}"
        )
    escaped = value.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def _is_managed_file(path: pathlib.Path) -> bool:
    """Returns True if `path` is a regular file containing `MANAGED_MARKER`."""
    try:
        st = path.lstat()
    except OSError:
        return False
    if not stat.S_ISREG(st.st_mode):
        return False
    try:
        return MANAGED_MARKER in path.read_text(
            encoding="utf-8", errors="ignore"
        )
    except OSError:
        return False


def _path_exists_lstat(path: pathlib.Path) -> bool:
    """Returns True if `path` exists (including broken symlinks)."""
    try:
        path.lstat()
        return True
    except OSError:
        return False


def _check_gnu_make_fifo_support() -> tuple[bool, str]:
    """Checks whether `make` on PATH is GNU Make >= 4.4 (supports `fifo:`)."""
    try:
        with subprocess.Popen(
            ["make", "--version"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        ) as proc:
            first_line = proc.stdout.readline().strip() if proc.stdout else ""
            if proc.stdout:
                for _ in proc.stdout:
                    pass
            proc.wait()
    except OSError as exc:
        return False, f"make not found ({exc})"

    match = re.search(r"GNU Make\s+(\d+)\.(\d+)", first_line)
    if not match:
        return False, first_line or "unrecognized make version"
    major = int(match.group(1))
    minor = int(match.group(2))
    if (major, minor) >= (4, 4):
        return True, f"GNU Make {major}.{minor}"
    return False, f"GNU Make {major}.{minor} (< 4.4)"


def _stop_detached_daemon(fifo_path: pathlib.Path) -> None:
    """Stops any detached daemon currently holding `fifo_path` and its lock."""
    live_pid = _get_live_daemon_pid(fifo_path)
    if live_pid is None or live_pid == os.getpid():
        return
    try:
        os.kill(live_pid, signal.SIGTERM)
        for _ in range(20):
            if not _is_daemon_ready(fifo_path):
                break
            time.sleep(0.05)
    except OSError:
        pass


def cmd_install(args: argparse.Namespace) -> int:
    """Installs and starts the user systemd service, env hooks, and wrappers."""
    home = pathlib.Path.home()
    source_script = pathlib.Path(__file__).resolve()
    fifo_path = _resolve_path(args.fifo)
    config_path = _resolve_path(args.config)
    bin_dir = _resolve_path(
        args.bin_dir if args.bin_dir is not None else default_bin_dir()
    )
    python_bin = _resolve_system_python()
    install_ninja_shim = bool(getattr(args, "install_ninja_shim", False))

    export_makeflags = bool(getattr(args, "export_makeflags", False))
    if export_makeflags:
        ok, make_ver = _check_gnu_make_fifo_support()
        if not ok:
            print(
                f"Error: --export-makeflags requires GNU Make 4.4+ "
                f"(detected {make_ver}). GNU Make <= 4.3 cannot parse "
                f"`--jobserver-auth=fifo:<path>`.",
                file=sys.stderr,
            )
            return 1

    # Refuse to overwrite unmanaged existing targets before mutating any
    # service or config files.
    cfg_home = _xdg_config_home(home)
    systemd_dir = cfg_home / "systemd" / "user"
    service_file = systemd_dir / SERVICE_NAME
    env_d_file = cfg_home / "environment.d" / "90-build-jobserver.conf"
    installed_script = config_path.parent / "jobserver.py"
    cli_wrapper = bin_dir / "build-jobserver"
    ninja_wrapper = bin_dir / "ninja"
    managed_targets = [service_file, env_d_file, cli_wrapper]
    if install_ninja_shim:
        managed_targets.append(ninja_wrapper)
    if source_script != installed_script:
        managed_targets.append(installed_script)
    for target in managed_targets:
        if _path_exists_lstat(target) and not _is_managed_file(target):
            print(
                f"Error: refusing to overwrite unmanaged existing file "
                f"{target} (missing `{MANAGED_MARKER}` marker).",
                file=sys.stderr,
            )
            return 1

    # Validate paths can be safely serialized into systemd / environment.d /
    # MAKEFLAGS.
    daemon_cmd = [
        python_bin,
        str(installed_script),
        "daemon",
        "--fifo",
        str(fifo_path),
        "--config",
        str(config_path),
    ]
    try:
        _validate_fifo_path(fifo_path)
        new_makeflags = format_makeflags("", fifo_path)
        env_vars: dict[str, str] = {"BUILD_JOBSERVER_FIFO": str(fifo_path)}
        if export_makeflags:
            env_vars["MAKEFLAGS"] = new_makeflags
        exec_start = " ".join(_quote_systemd_exec_arg(c) for c in daemon_cmd)
        env_d_lines = [
            MANAGED_MARKER,
            *(f"{k}={_quote_env_d_value(v)}" for k, v in env_vars.items()),
        ]
    except ValueError as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    env_d_content = "\n".join(env_d_lines) + "\n"

    # Install a standalone copy of jobserver.py next to config.json with a
    # standard python3 shebang so the service and wrappers remain valid even if
    # installed from an ephemeral checkout or worktree.
    script_changed = False
    if source_script != installed_script:
        src_lines = _read_own_source_text().splitlines()
        if src_lines and src_lines[0].startswith("#!"):
            src_lines[:1] = ["#!/usr/bin/env python3", MANAGED_MARKER]
        new_script_text = "\n".join(src_lines) + "\n"
        old_script_text = (
            installed_script.read_text(encoding="utf-8")
            if installed_script.is_file()
            else ""
        )
        if new_script_text != old_script_text:
            _write_executable(installed_script, new_script_text)
            script_changed = True
    script_path = installed_script

    # Persist any CLI threshold overrides to config.json so the daemon uses them
    overrides = _extract_cli_overrides(args)
    if any(v is not None for v in overrides.to_dict().values()):
        current = _merge_config_overrides(
            load_config_file(config_path), overrides
        )
        _atomic_write_text(
            config_path,
            json.dumps(current.to_dict(), indent=2, sort_keys=True) + "\n",
        )

    # 1. Create and enable user systemd service.
    service_content = f"""{MANAGED_MARKER}
[Unit]
Description=Central Ninja/Make FIFO Jobserver and Resource Regulator

[Service]
Type=simple
ExecStart={exec_start}
ExecReload=/bin/kill -HUP $MAINPID
Restart=always
RestartSec=1s

[Install]
WantedBy=default.target
"""
    old_service = (
        service_file.read_text(encoding="utf-8")
        if service_file.is_file()
        else ""
    )
    unit_changed = service_content != old_service
    _atomic_write_text(service_file, service_content)

    svc = SystemdUserService()
    try:
        svc.daemon_reload(check=True)
        svc.reset_failed()
        if not svc.is_active():
            _stop_detached_daemon(fifo_path)
            svc.enable(now=True, check=True)
        else:
            svc.enable(now=False, check=True)
            if unit_changed or script_changed:
                svc.restart(check=True)
            else:
                _signal_daemon_reload(fifo_path)
    except (subprocess.CalledProcessError, OSError) as exc:
        _msg(f"Failed to configure systemd user service: {exc}", err=True)
        return 1

    # Wait briefly for live daemon readiness.
    for _ in range(30):
        if _is_daemon_ready(fifo_path):
            break
        time.sleep(0.05)

    # 2. Export BUILD_JOBSERVER_FIFO (and opt-in MAKEFLAGS) in systemd user
    #    manager and environment.d.
    svc.set_environment(env_vars)
    if not export_makeflags:
        svc.unset_environment("MAKEFLAGS")
    _atomic_write_text(env_d_file, env_d_content)

    # 3. Install CLI wrapper (and optional ninja shim) in --bin-dir.
    q_py = shlex.quote(python_bin)
    q_script = shlex.quote(str(script_path))
    q_fifo = shlex.quote(str(fifo_path))
    q_config = shlex.quote(str(config_path))
    _write_executable(
        cli_wrapper,
        f"""#!/bin/sh
{MANAGED_MARKER}
if [ -z "${{BUILD_JOBSERVER_FIFO:-}}" ]; then
  export BUILD_JOBSERVER_FIFO={q_fifo}
fi
if [ -z "${{BUILD_JOBSERVER_CONFIG:-}}" ]; then
  export BUILD_JOBSERVER_CONFIG={q_config}
fi
exec {q_py} {q_script} "$@"
""",
    )

    installed_wrappers = [str(cli_wrapper)]
    if install_ninja_shim:
        _write_executable(
            ninja_wrapper,
            f"""#!/bin/bash
{MANAGED_MARKER}
if [[ -z "${{BUILD_JOBSERVER_FIFO:-}}" ]]; then
  FIFO={q_fifo}
else
  FIFO="$BUILD_JOBSERVER_FIFO"
fi
if [[ -z "${{BUILD_JOBSERVER_CONFIG:-}}" ]]; then
  CFG={q_config}
else
  CFG="$BUILD_JOBSERVER_CONFIG"
fi
LOCK="${{FIFO%.fifo}}.lock"
STATUS="${{FIFO%.fifo}}.status.json"
need_start=0
if [[ ! -p "$FIFO" || ! -f "$STATUS" ]]; then
  need_start=1
elif command -v flock >/dev/null 2>&1; then
  if flock -s -n "$LOCK" true 2>/dev/null; then
    need_start=1
  fi
fi
fifo_ready=1
if (( need_start )); then
  if ! {q_py} {q_script} env --fifo "$FIFO" --config "$CFG" >/dev/null 2>&1; then
    fifo_ready=0
  fi
fi
if (( fifo_ready )) && [[ -p "$FIFO" ]]; then
  # Skip shim injection when the caller explicitly passes --jobserver-pool or
  # --jobserver (and MAKEFLAGS is not already exported) so callers can opt into
  # a private pool; an already-exported MAKEFLAGS FIFO is still inherited.
  has_pool_arg=0
  for arg in "$@"; do
    if [[ "$arg" == "--jobserver-pool" || "$arg" == "--jobserver" ]]; then
      has_pool_arg=1
      break
    fi
  done
  if (( ! has_pool_arg )) && \\
     [[ " ${{MAKEFLAGS:-}} " != *" --jobserver-auth="* ]]; then
    auth_flag="--jobserver-auth=fifo:${{FIFO}}"
    if [[ "${{MAKEFLAGS:-}}" == "--" ]]; then
      export MAKEFLAGS="${{auth_flag}} --"
    elif [[ "${{MAKEFLAGS:-}}" == "-- "* ]]; then
      export MAKEFLAGS="${{auth_flag}} -- ${{MAKEFLAGS#-- }}"
    elif [[ "${{MAKEFLAGS:-}}" == *" -- "* ]]; then
      mf_before="${{MAKEFLAGS%% -- *}}"
      mf_after="${{MAKEFLAGS#* -- }}"
      export MAKEFLAGS="${{mf_before}} ${{auth_flag}} -- ${{mf_after}}"
    elif [[ "${{MAKEFLAGS:-}}" == *" --" ]]; then
      export MAKEFLAGS="${{MAKEFLAGS% --}} ${{auth_flag}} --"
    else
      export MAKEFLAGS="${{MAKEFLAGS:+${{MAKEFLAGS}} }}${{auth_flag}}"
    fi
  fi
fi

# Resolve this shim's real path so symlinks to it cannot recurse, then exec the
# first distinct `ninja` in PATH without reordering PATH for child processes.
self_real="$(readlink -f -- "${{BASH_SOURCE[0]}}" 2>/dev/null || true)"
if [[ -z "$self_real" ]]; then
  self_dir="$(CDPATH="" cd -P -- "$(dirname "${{BASH_SOURCE[0]}}")" && pwd -P)"
  self_real="${{self_dir}}/$(basename "${{BASH_SOURCE[0]}}")"
fi
IFS=: read -r -a path_dirs <<< "${{PATH:-}}"
next_ninja_bin=""
for d in "${{path_dirs[@]}}"; do
  [[ -z "$d" ]] && continue
  cand="$d/ninja"
  if [[ -x "$cand" && ! -d "$cand" ]]; then
    cand_real="$(readlink -f -- "$cand" 2>/dev/null || true)"
    if [[ -n "$cand_real" && "$cand_real" == "$self_real" ]]; then
      continue
    fi
    next_ninja_bin="$cand"
    break
  fi
done
if [[ -n "$next_ninja_bin" ]]; then
  exec "$next_ninja_bin" "$@"
fi
echo "ninja: command not found in PATH" >&2
exit 127
""",
        )
        installed_wrappers.append(str(ninja_wrapper))
    elif _is_managed_file(ninja_wrapper):
        ninja_wrapper.unlink(missing_ok=True)

    print(f"Installed and started {SERVICE_NAME}")
    print(f"  FIFO:           {fifo_path}")
    print(f"  Daemon script:  {script_path}")
    print(f"  Config file:    {config_path}")
    mf_note = (
        "exported session-wide"
        if export_makeflags
        else "use `build-jobserver env` or `exec`"
    )
    print(f"  MAKEFLAGS:      {new_makeflags} ({mf_note})")
    print(f"  Systemd unit:   {service_file}")
    print(f"  Environment.d:  {env_d_file}")
    print(f"  Wrappers:       {', '.join(installed_wrappers)}")

    path_entries = [
        pathlib.Path(p).expanduser()
        for p in os.environ.get("PATH", "").split(os.pathsep)
        if p
    ]
    resolved_entries = {p.resolve() for p in path_entries if p.exists()}
    if bin_dir not in path_entries and bin_dir not in resolved_entries:
        print(
            f"  PATH hint:      {bin_dir} is not on PATH; add to your shell "
            f'profile:\n                    export PATH="{bin_dir}:$PATH"'
        )

    return cmd_status(
        argparse.Namespace(fifo=fifo_path, config=config_path, json=False)
    )


def cmd_uninstall(args: argparse.Namespace) -> int:
    """Stops the service and removes installed wrappers and env hooks."""
    home = pathlib.Path.home()
    cfg_home = _xdg_config_home(home)
    fifo_path = _resolve_path(args.fifo)
    config_path = _resolve_path(args.config)
    bin_dir = _resolve_path(
        args.bin_dir if args.bin_dir is not None else default_bin_dir()
    )

    svc = SystemdUserService()
    service_file = cfg_home / "systemd" / "user" / SERVICE_NAME
    if _is_managed_file(service_file):
        svc.disable(now=True)
        service_file.unlink(missing_ok=True)
        svc.daemon_reload(check=False, quiet=True)
    svc.unset_environment("BUILD_JOBSERVER_FIFO", "MAKEFLAGS")

    # Stop any detached or custom-FIFO daemon still holding this FIFO/lock.
    _stop_detached_daemon(fifo_path)

    env_d_file = cfg_home / "environment.d" / "90-build-jobserver.conf"
    if _is_managed_file(env_d_file):
        env_d_file.unlink(missing_ok=True)

    for name in ("build-jobserver", "ninja"):
        p = bin_dir / name
        if _is_managed_file(p):
            p.unlink(missing_ok=True)

    installed_script = config_path.parent / "jobserver.py"
    if _is_managed_file(installed_script):
        header = installed_script.read_text(
            encoding="utf-8", errors="ignore"
        ).splitlines()[:5]
        if MANAGED_MARKER in header:
            installed_script.unlink(missing_ok=True)

    try:
        if stat.S_ISFIFO(fifo_path.lstat().st_mode):
            fifo_path.unlink(missing_ok=True)
    except OSError:
        pass
    status_path = default_status_path(fifo_path)
    try:
        if stat.S_ISREG(status_path.lstat().st_mode):
            status_path.unlink(missing_ok=True)
    except OSError:
        pass
    print(f"Uninstalled {SERVICE_NAME} and removed wrappers.")
    return 0


def _add_threshold_args(parser: argparse.ArgumentParser) -> None:
    """Registers job, CPU, and memory threshold CLI flags on `parser`."""
    parser.add_argument(
        "--jobs",
        type=int,
        default=None,
        help="Base token count for local CPU-bound builds (default: CPUs - 1).",
    )
    parser.add_argument(
        "--jobs-mult",
        type=_finite_float,
        default=None,
        help="Base jobs as a multiplier of CPUs (default: 1.0).",
    )
    parser.add_argument(
        "--max-jobs",
        type=int,
        default=None,
        help="Max dynamic token count when CPU has headroom (default: 10*CPUs).",
    )
    parser.add_argument(
        "--max-jobs-mult",
        type=_finite_float,
        default=None,
        help="Max dynamic tokens as a multiplier of CPUs (default: 10.0).",
    )
    parser.add_argument(
        "--min-jobs",
        type=int,
        default=None,
        help="Minimum token floor under severe memory pressure.",
    )
    parser.add_argument(
        "--min-jobs-div",
        type=int,
        default=None,
        help="Divisor of CPUs for minimum token floor (default: 16).",
    )
    parser.add_argument(
        "--cpu-target-pct",
        type=_finite_float,
        default=None,
        help="CPU busy %% below which extra dynamic tokens are added (default: 85).",
    )
    parser.add_argument(
        "--cpu-high-pct",
        type=_finite_float,
        default=None,
        help="CPU busy %% above which extra dynamic tokens are reclaimed (default: 95).",
    )
    parser.add_argument(
        "--mem-soft-gb",
        type=_finite_float,
        default=None,
        help="Available GiB below which memory throttling begins.",
    )
    parser.add_argument(
        "--mem-soft-pct",
        type=_finite_float,
        default=None,
        help="Available RAM %% below which throttling begins (default: 15%%).",
    )
    parser.add_argument(
        "--mem-hard-gb",
        dest="mem_hard_gb",
        type=_finite_float,
        default=None,
        help="Available GiB at which tokens throttle to --min-jobs.",
    )
    parser.add_argument(
        "--mem-hard-pct",
        type=_finite_float,
        default=None,
        help="Available RAM %% at which tokens hit --min-jobs (default: 5%%).",
    )


def build_parser() -> argparse.ArgumentParser:
    """Constructs and returns the top-level CLI argument parser."""
    common_top = argparse.ArgumentParser(add_help=False)
    common_top.add_argument(
        "--fifo",
        type=pathlib.Path,
        default=default_fifo_path(),
        help="Path to the jobserver FIFO (default: %(default)s).",
    )
    common_top.add_argument(
        "--config",
        type=pathlib.Path,
        default=default_config_path(),
        help="Path to persistent JSON configuration (default: %(default)s).",
    )
    common_sub = argparse.ArgumentParser(add_help=False)
    common_sub.add_argument(
        "--fifo",
        type=pathlib.Path,
        default=argparse.SUPPRESS,
        help="Path to the jobserver FIFO.",
    )
    common_sub.add_argument(
        "--config",
        type=pathlib.Path,
        default=argparse.SUPPRESS,
        help="Path to persistent JSON configuration.",
    )
    parser = argparse.ArgumentParser(
        prog="build-jobserver",
        description=__doc__,
        epilog=_EPILOG,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        parents=[common_top],
    )
    sub = parser.add_subparsers(dest="subcommand", required=True)

    p_daemon = sub.add_parser(
        "daemon", parents=[common_sub], help="Run the jobserver daemon."
    )
    _add_threshold_args(p_daemon)
    p_daemon.set_defaults(func=cmd_daemon)

    p_status = sub.add_parser(
        "status",
        parents=[common_sub],
        help="Show live jobserver status and active builds.",
    )
    p_status.add_argument(
        "--json", action="store_true", help="Output status as JSON."
    )
    p_status.set_defaults(func=cmd_status)

    p_config = sub.add_parser(
        "config",
        aliases=["configure"],
        parents=[common_sub],
        help="View or live-update job, CPU, and memory thresholds.",
    )
    _add_threshold_args(p_config)
    p_config.add_argument(
        "--reset",
        action="store_true",
        help="Reset config file to workstation auto-scaled defaults.",
    )
    p_config.add_argument(
        "--json", action="store_true", help="Output configuration as JSON."
    )
    p_config.set_defaults(func=cmd_config)

    p_env = sub.add_parser(
        "env",
        parents=[common_sub],
        help="Print export MAKEFLAGS=... for shell eval.",
    )
    p_env.set_defaults(func=cmd_env)

    p_exec = sub.add_parser(
        "exec",
        parents=[common_sub],
        help="Run a command attached to the jobserver.",
    )
    p_exec.add_argument(
        "cmd", nargs=argparse.REMAINDER, help="Command and arguments."
    )
    p_exec.set_defaults(func=cmd_exec)

    p_install = sub.add_parser(
        "install",
        parents=[common_sub],
        help="Install user systemd service, env configs, and CLI wrapper.",
    )
    p_install.add_argument(
        "--bin-dir",
        type=pathlib.Path,
        default=None,
        help=(
            "Directory for CLI and optional wrapper scripts "
            "(default: $XDG_BIN_HOME or ~/.local/bin)."
        ),
    )
    p_install.add_argument(
        "--export-makeflags",
        action="store_true",
        help=(
            "Export MAKEFLAGS=--jobserver-auth=fifo:<path> session-wide via "
            "systemd environment.d and systemctl --user (requires GNU Make "
            "4.4+)."
        ),
    )
    p_install.add_argument(
        "--install-ninja-shim",
        action="store_true",
        help=(
            "Install an optional PATH wrapper for ninja in --bin-dir that "
            "attaches to the jobserver FIFO when MAKEFLAGS is unset."
        ),
    )
    _add_threshold_args(p_install)
    p_install.set_defaults(func=cmd_install)

    p_uninstall = sub.add_parser(
        "uninstall",
        parents=[common_sub],
        help="Uninstall service, env configs, and wrappers.",
    )
    p_uninstall.add_argument(
        "--bin-dir",
        type=pathlib.Path,
        default=None,
        help=(
            "Directory from which to remove installed wrapper scripts "
            "(default: $XDG_BIN_HOME or ~/.local/bin)."
        ),
    )
    p_uninstall.set_defaults(func=cmd_uninstall)

    return parser


def main() -> int:
    """CLI entrypoint."""
    parser = build_parser()
    args = parser.parse_args()
    # argparse attributes are untyped; every subcommand handler returns int.
    return typing.cast(int, args.func(args))


if __name__ == "__main__":
    sys.exit(main())
