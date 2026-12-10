# Central build jobserver

Coordinates concurrent `ninja` and GNU `make` builds across multiple trees,
worktrees, and terminal sessions on a single Linux workstation using a central
GNU Make named-pipe (FIFO) jobserver (`--jobserver-auth=fifo:<path>`).

* [Features](#features)
* [Prerequisites](#prerequisites)
* [Quick start](#quick-start)
* [Build tool nuances and caveats](#build-tool-nuances-and-caveats)
* [Tuning thresholds](#tuning-thresholds)
* [Generated session files](#generated-session-files)
* [JSON schemas](#json-schemas)
* [Running tests](#running-tests)
* [License](#license)

## Features {:#features}

* **Baseline local concurrency**: Starts with `CPUs - 1` base tokens (respecting
  `os.sched_getaffinity(0)` when set) so a single local CPU-bound build runs
  `1` implicit job plus `CPUs - 1` token jobs without triggering process storms.
* **Dynamic token scaling**: Automatically adds extra tokens to the FIFO (up to
  `10 * CPUs` or `MemTotal // 128 MiB`) when CPU utilization and memory pressure
  are low, which is particularly useful when build actions are executed
  remotely. Token additions are rate-limited to avoid surges and reclaimed when
  local CPU load rises.
* **Real-time memory throttling**: Continuously monitors `/proc/meminfo`
  (`MemAvailable`) and `ioctl(fd, FIONREAD)`. Drains dynamic tokens and absorbs
  base tokens when available memory drops below the soft floor, throttling down
  to a minimal floor under hard memory pressure to prevent out-of-memory (OOM)
  kills without deadlocking builds.
* **Leaked-token recovery**: Scans `/proc` to verify client processes holding
  the FIFO inode open. Once all active client builds exit (including after
  `SIGKILL`), unreturned tokens are reclaimed automatically.
* **Zero third-party dependencies**: Uses only the Python 3.10+ standard
  library and standard POSIX syscalls (`fcntl`, `termios`, `os`).

## Prerequisites {:#prerequisites}

* **Linux kernel**: Linux with `/proc` (`procfs` for `/proc/meminfo`,
  `/proc/stat`, `/proc/loadavg`, and `/proc/<pid>/fd`), POSIX FIFOs, and the
  `FIONREAD` ioctl.
* **Python**: Python 3.10 or newer on `PATH`.
* **Systemd user manager** (recommended): `systemctl --user` for running
  `build-jobserver.service` and propagating session environment variables.
* **Build tools**:
  * **Ninja**: Ninja 1.13 or newer (supports GNU Make FIFO jobserver client
    mode via `MAKEFLAGS=--jobserver-auth=fifo:<path>`).
  * **GNU Make**: GNU Make 4.4 or newer (required for named-pipe
    `--jobserver-auth=fifo:<path>`).

## Quick start {:#quick-start}

1. [Install the workstation service](#install-the-workstation-service)
2. [Everyday usage](#everyday-usage)
3. [Uninstall](#uninstall)

### Install the workstation service {:#install-the-workstation-service}

Because the jobserver manages a workstation-wide resource shared across all
checkouts and worktrees, install it once into your user profile rather than
running it out of a build directory:

```posix-terminal
python3 tools/build-jobserver/jobserver.py install
```

This command performs four steps:

1. Copies a standalone [`jobserver.py`][jobserver-py] (with a
   `#!/usr/bin/env python3` shebang) to
   `${XDG_CONFIG_HOME:-~/.config}/build-jobserver/jobserver.py` so a single
   user-level service stays independent of ephemeral checkouts and worktrees.
2. Writes and starts
   `${XDG_CONFIG_HOME:-~/.config}/systemd/user/build-jobserver.service`.
3. Writes
   `${XDG_CONFIG_HOME:-~/.config}/environment.d/90-build-jobserver.conf`
   setting `BUILD_JOBSERVER_FIFO`.
4. Installs the `build-jobserver` CLI wrapper into `--bin-dir` (defaults to
   `$XDG_BIN_HOME` or `~/.local/bin`).

Optional installation flags:

* `--bin-dir <dir>`: Target directory for installed CLI wrappers.
* `--export-makeflags`: Exports `MAKEFLAGS=--jobserver-auth=fifo:<path>`
  session-wide via `environment.d` and `systemctl --user set-environment`
  (requires GNU Make 4.4+).
* `--install-ninja-shim`: Installs a transparent `ninja` `PATH` wrapper that
  attaches to the jobserver FIFO when `MAKEFLAGS` is unset while preserving
  `--jobserver-pool`.

### Everyday usage {:#everyday-usage}

Attach your current interactive shell to the central jobserver:

```posix-terminal
eval "$(build-jobserver env)"
ninja -C out/default
```

Run an individual command attached to the jobserver:

```posix-terminal
build-jobserver exec -- ninja -C out/default
build-jobserver exec -- make
```

Inspect live token allocation, CPU headroom, memory pressure, and active client
builds:

```posix-terminal
build-jobserver status
build-jobserver status --json
```

Sample output:

```none
Build Jobserver: ACTIVE (/run/user/1000/build-jobserver.fifo)
  Daemon PID:      4253
  Job Tokens:      14 in use / 1 available / 15 issued (base 15, dynamic +0, throttled -0, max 160, min 2, peak 14)
  CPU Headroom:    22.4% busy, 4 runnable / 16 CPUs (scale-up < 85%, reclaim > 95%)
  Memory:          48.2 GiB available / 64.0 GiB total (throttle below 9.6 GiB -> floor 3.2 GiB)
  Load Average:    3.20, 2.10, 1.50
  Config File:     /home/user/.config/build-jobserver/config.json
  Env MAKEFLAGS:   --jobserver-auth=fifo:/run/user/1000/build-jobserver.fifo
  Active Builds:   1
    - PID 12345 (ninja) in /home/user/src/build: ninja -C out/default
```

### Uninstall {:#uninstall}

Stop and disable the user service, clear session environment settings, and
remove the installed script and wrappers:

```posix-terminal
build-jobserver uninstall
```

## Build tool nuances and caveats {:#build-tool-nuances-and-caveats}

* **Shared FIFO tokens**: Extra dynamic tokens added to the FIFO while remote
  build actions are running can be acquired by a concurrent local compile before
  CPU metrics react, and tokens already checked out by running jobs cannot be
  revoked until those jobs finish. Set `--max-jobs-mult 1.0` to enforce a strict
  ceiling equal to `base_tokens`.
* **Explicit Ninja `-j`**: Upstream Ninja ignores `MAKEFLAGS` jobserver client
  mode when given an explicit `-j<N>` flag, so omit `-j` when running stock
  `ninja` against the central jobserver. Ninja builds that support joining a
  FIFO alongside `-j<N>` (such as Fuchsia's prebuilt Ninja) participate
  automatically.
* **GN `enable_jobserver` arg and `--jobserver-pool`**: Fuchsia's prebuilt
  Ninja (`1.13.0.git.fuchsia`) defers to an inherited `MAKEFLAGS` FIFO jobserver
  even when passed `--jobserver-pool` (it creates a private per-build
  `/tmp/NinjaFIFO*` pool only when no valid jobserver is inherited). Because
  `fx build` forwards a valid `MAKEFLAGS` FIFO automatically regardless of
  `enable_jobserver`, setting `enable_jobserver = true` in `args.gn` is
  unnecessary when using `build-jobserver`. When invoking the optional `ninja`
  wrapper without `MAKEFLAGS` already exported, passing `--jobserver-pool` (or
  `--jobserver`) explicitly skips FIFO injection so callers can opt into a
  private pool.
* **GNU Make `-j` and version**: Named-pipe `--jobserver-auth=fifo:<path>`
  requires GNU Make 4.4+ (upgrade before enabling `--export-makeflags`). When
  `MAKEFLAGS` already carries `--jobserver-auth=fifo:<path>`, omit `-j` on the
  `make` command line (e.g., `build-jobserver exec -- make`): passing `-j` to
  GNU Make 4.4 resets jobserver mode, disconnects from the central FIFO, and
  spawns unbounded parallel jobs.

## Tuning thresholds {:#tuning-thresholds}

Configuration overrides live in
`${XDG_CONFIG_HOME:-~/.config}/build-jobserver/config.json` and hot-reload
automatically (on `SIGHUP` or `mtime` change) without restarting active builds.

View effective settings:

```posix-terminal
build-jobserver config
build-jobserver config --json
```

Update live thresholds:

```posix-terminal
build-jobserver config --max-jobs-mult 12 --cpu-target-pct 85 --cpu-high-pct 95
build-jobserver config --jobs 32 --max-jobs 320 --mem-soft-gb 16 --mem-hard-gb 6 --min-jobs 4
build-jobserver config --max-jobs-mult 1.0
build-jobserver config --reset
```

Default auto-scaled thresholds by workstation size:

| Size | Base | Max Dynamic | Min | Soft Floor | Hard Floor |
| :--- | :--- | :--- | :--- | :--- | :--- |
| 16 CPU / 64 GiB | `15` (+1=16) | `160` | `2` | `9.6 GiB` | `3.2 GiB` |
| 48 CPU / 128 GiB | `47` (+1=48) | `480` | `3` | `19.2 GiB` | `6.4 GiB` |
| 96 CPU / 236 GiB | `95` (+1=96) | `960` | `6` | `35.4 GiB` | `11.8 GiB` |
| 192 CPU / 512 GiB | `191` (+1=192) | `1920` | `12` | `76.8 GiB` | `25.6 GiB` |

## Generated session files {:#generated-session-files}

`jobserver.py install` generates and manages these files under
`${XDG_CONFIG_HOME:-~/.config}`:

* `systemd/user/build-jobserver.service`:

```none
# Managed by build-jobserver
[Unit]
Description=Central Ninja/Make FIFO Jobserver and Resource Regulator

[Service]
Type=simple
ExecStart=/usr/bin/python3 /home/user/.config/build-jobserver/jobserver.py daemon --fifo /run/user/1000/build-jobserver.fifo --config /home/user/.config/build-jobserver/config.json
ExecReload=/bin/kill -HUP $MAINPID
Restart=always
RestartSec=1s

[Install]
WantedBy=default.target
```

* `environment.d/90-build-jobserver.conf` (includes `MAKEFLAGS` only when
  installed with `--export-makeflags`):

```none
# Managed by build-jobserver
BUILD_JOBSERVER_FIFO="/run/user/1000/build-jobserver.fifo"
MAKEFLAGS="--jobserver-auth=fifo:/run/user/1000/build-jobserver.fifo"
```

## JSON schemas {:#json-schemas}

* `config.json` (`${XDG_CONFIG_HOME:-~/.config}/build-jobserver/config.json`):

```json
{
  "jobs": 15,
  "max_jobs": 160,
  "min_jobs": 2,
  "cpu_target_pct": 85.0,
  "cpu_high_pct": 95.0,
  "mem_soft_gb": 9.6,
  "mem_hard_gb": 3.2
}
```

* `status.json` (`${XDG_RUNTIME_DIR}/build-jobserver.status.json`):

```json
{
  "pid": 4253,
  "fifo_path": "/run/user/1000/build-jobserver.fifo",
  "config_path": "/home/user/.config/build-jobserver/config.json",
  "updated_at": 1793589190.5,
  "cpus": 16,
  "base_tokens": 15,
  "max_tokens": 160,
  "min_tokens": 2,
  "issued_tokens": 15,
  "in_fifo_tokens": 1,
  "checked_out_tokens": 14,
  "peak_checked_out_tokens": 14,
  "elastic_tokens": 0,
  "throttled_tokens": 0,
  "recovered_tokens_total": 0,
  "cpu_util_pct": 22.4,
  "cpu_target_pct": 85.0,
  "cpu_high_pct": 95.0,
  "runnable_threads": 4,
  "mem_total_bytes": 68719476736,
  "mem_available_bytes": 51754352640,
  "mem_soft_floor_bytes": 10307921510,
  "mem_hard_floor_bytes": 3435973836,
  "loadavg": [3.2, 2.1, 1.5],
  "active_clients": [
    {
      "pid": 12345,
      "comm": "ninja",
      "cwd": "/home/user/src/build",
      "cmdline": "ninja -C out/default"
    }
  ]
}
```

## Running tests {:#running-tests}

Run the hermetic unit tests via `fx test` or directly with standard Python:

```posix-terminal
fx test --host build_jobserver_tests
python3 -B tools/build-jobserver/jobserver_test.py -v
```

## License {:#license}

This tool is governed by the BSD-style license in [`//LICENSE`][license-file].

[jobserver-py]: /tools/build-jobserver/jobserver.py
[license-file]: /LICENSE
