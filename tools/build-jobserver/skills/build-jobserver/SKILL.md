---
name: build-jobserver
description: >
  Centrally-managed, memory- and CPU-aware GNU Make and Ninja FIFO jobserver
  for coordinating concurrent builds across multiple agents and worktrees on a
  workstation. Use when installing, inspecting, tuning, or troubleshooting the
  workstation build jobserver (`build-jobserver.service`), configuring job,
  CPU, or memory thresholds, checking active build concurrency, or setting up
  build coordination on a new workstation. Don't use for build triage or
  debugging compiler errors (use build-triage).
---

# Central build jobserver

Coordinates concurrent `ninja` and GNU `make` builds across agents, shells, and
worktrees on a single Linux workstation using a centrally-managed GNU Make FIFO
jobserver (`--jobserver-auth=fifo:<path>`) with **dynamic token scaling**,
**real-time memory-pressure throttling**, and **leaked token recovery**.

## Checking status and invariants

Check whether the workstation jobserver service is active and which builds are
currently attached to the shared FIFO:

```posix-terminal
systemctl --user is-active build-jobserver.service
build-jobserver status
build-jobserver status --json
```

Keep these invariants:

- **Do not clear or override `MAKEFLAGS`** in build scripts, wrappers, or
  subshells.
- **Prefer the shared FIFO over private pools**: `fx build` forwards a valid
  inherited `MAKEFLAGS` FIFO automatically (and Fuchsia's prebuilt Ninja defers
  to an inherited FIFO even with `--jobserver-pool`), so `enable_jobserver =
  true` in `args.gn` is unnecessary. When invoking the optional `ninja` wrapper
  without `MAKEFLAGS` already exported, omit `--jobserver-pool` unless you
  intentionally want a private pool.
- **Tune, do not restart**: Adjust thresholds with `build-jobserver config ...`
  (hot-reloaded) instead of restarting the service while builds are running.

## System and Python prerequisites

- **Linux and `systemd --user`**:
  - Linux kernel with `/proc` (`procfs` for `/proc/meminfo`, `/proc/stat`,
    `/proc/loadavg`, and `/proc/<pid>/fd`), POSIX named pipes (FIFOs), and the
    `FIONREAD` ioctl.
  - An active user `systemd` manager (`systemctl --user`) for running
    `build-jobserver.service` and propagating session environment variables.
- **Python 3.10+ (standard library only)**:
  - Requires a system `python3` (version 3.10 or newer) on `PATH`.
  - Uses **only the Python standard library** (e.g., `argparse`, `fcntl`, `os`,
    `pathlib`, `subprocess`, `termios`). No third-party `pip` packages,
    virtualenvs, or checkout prebuilt Python distributions are required.
- **Jobserver-capable build tools**:
  - **Ninja**: Ninja `1.13+` (or any Ninja build supporting GNU Make FIFO
    jobserver client mode via `MAKEFLAGS=--jobserver-auth=fifo:<path>`). Note
    that upstream Ninja ignores `MAKEFLAGS` jobserver client mode when given an
    explicit `-j<N>` flag, whereas the Fuchsia prebuilt Ninja
    (`1.13.0.git.fuchsia`) joins the FIFO even with `-j<N>`.
  - **GNU Make**: GNU Make `4.4+` (which supports named-pipe
    `--jobserver-auth=fifo:<path>`). Omit `-j` on the `make` command line when
    attaching via `MAKEFLAGS` (passing `-j` causes GNU Make 4.4 to reset
    jobserver mode and disconnect from the central FIFO).

## How it works

1.  **Baseline local pool and dynamic token scaling
    (`build-jobserver.service`)**:
    - [`/tools/build-jobserver/jobserver.py`](/tools/build-jobserver/jobserver.py)
      installs a single standalone copy to
      `${XDG_CONFIG_HOME:-~/.config}/build-jobserver/jobserver.py` (with a
      `#!/usr/bin/env python3` shebang so the global service stays independent
      of checkouts and worktrees) and runs as a user-level systemd service
      (`${XDG_CONFIG_HOME:-~/.config}/systemd/user/build-jobserver.service`)
      managing `${XDG_RUNTIME_DIR}/build-jobserver.fifo`.
    - **Baseline local pool (`--jobs` / `--jobs-mult`)**: Starts with `CPUs - 1`
      base tokens in the FIFO (using `os.sched_getaffinity(0)` when set, so a
      single local CPU-bound build gets `1` implicit slot + `CPUs - 1` tokens =
      `CPUs` concurrent jobs, preventing instant process storms).
    - **Dynamic token scaling (`--max-jobs` / `--max-jobs-mult`)**: When builds
      consume most available FIFO tokens (`in_fifo` is low) **and** local CPU
      utilization and memory pressure are low (`cpu_util < --cpu-target-pct`
      [default `85%`], `runnable_threads <= 1.05 * CPUs`, and `MemAvailable >=
      mem_soft`), the daemon automatically adds extra dynamic tokens to the FIFO
      at a bounded rate up to `--max-jobs` (default `10 * CPUs` capped by
      `MemTotal // 128 MiB`, e.g., `960` on a 96-CPU / 236 GiB machine). This is
      particularly useful when build actions are executed remotely.
    - **Bounded unclaimed buffer and automatic reclamation**: The daemon never
      allows more than `base_tokens` (`CPUs - 1`) unclaimed tokens to sit idle
      in the FIFO buffer. As soon as jobs finish or local CPU utilization rises
      (`cpu_util >= --cpu-high-pct` [default `95%`] or `runnable_threads > 1.25
      * CPUs`), surplus dynamic tokens are reclaimed back down to `base_tokens`.
    - **Shared token caveat**: Extra dynamic tokens added while remote build
      actions are running can be acquired by a concurrent local CPU-bound build
      before CPU metrics react, and tokens already checked out by active jobs
      cannot be preemptively revoked until those jobs finish. Set
      `--max-jobs-mult 1.0` to strictly cap all builds to `base_tokens`.
2.  **Dynamic memory-pressure throttling (anti-OOM)**:
    - Polls `/proc/meminfo` (`MemAvailable`) and `ioctl(fd, FIONREAD)`.
    - When `MemAvailable` drops below the soft floor (`--mem-soft-pct` [default
      `15%` of RAM, clamped to `4 GiB .. 25%`] or `--mem-soft-gb`), the daemon
      drains all dynamic tokens and progressively absorbs base tokens from the
      FIFO so active builds throttle back new job launches until memory
      recovers.
    - At or below the hard floor (`--mem-hard-pct` [default `5%` of RAM, clamped
      to `2 GiB .. 10%`] or `--mem-hard-gb`), active tokens are capped at
      `--min-jobs` (default `max(2, CPUs // 16)`) to prevent OOM kills without
      deadlocking builds.
3.  **Zero-overhead idle and leaked-token recovery**:
    - Uses `ioctl(fd, FIONREAD)` to check buffered tokens in 1 syscall (`0.00%`
      CPU when idle).
    - When tokens are checked out, periodically checks `/proc` for client
      processes holding the FIFO inode open. Once all client builds have exited
      (including after an unclean `SIGKILL`), the daemon reclaims any leaked
      tokens and restores the FIFO to `base_tokens` within seconds.

## Auto-scaling across workstation sizes

All default thresholds scale automatically from detected `CPUs` and `MemTotal`:

| Size | Base | Max Dynamic | Min | Soft Floor | Hard Floor |
| :--- | :--- | :--- | :--- | :--- | :--- |
| 16 CPU / 64 GiB | `15` (+1=16) | `160` | `2` | `9.6 GiB` | `3.2 GiB` |
| 48 CPU / 128 GiB | `47` (+1=48) | `480` | `3` | `19.2 GiB` | `6.4 GiB` |
| 96 CPU / 236 GiB | `95` (+1=96) | `960` | `6` | `35.4 GiB` | `11.8 GiB` |
| 192 CPU / 512 GiB | `191` (+1=192) | `1920` | `12` | `76.8 GiB` | `25.6 GiB` |

## Configuring thresholds

Configuration overrides are stored in
`${XDG_CONFIG_HOME:-~/.config}/build-jobserver/config.json` and are
**hot-reloaded automatically** by the running daemon (unconditionally on
`SIGHUP` or when file `mtime` changes) without restarting builds.

### View current effective configuration

```posix-terminal
build-jobserver config
build-jobserver config --json
```

### Tune thresholds live

- **Adjust dynamic token ceiling and CPU target**:

  ```posix-terminal
  build-jobserver config --max-jobs-mult 12 \
    --cpu-target-pct 85 --cpu-high-pct 95
  ```

- **Set explicit job counts or memory floors (by `%` of RAM or `GiB`)**:

  ```posix-terminal
  build-jobserver config --jobs 95 --max-jobs 960 \
    --mem-soft-pct 15 --mem-hard-pct 5
  build-jobserver config --mem-soft-gb 32 --mem-hard-gb 10 --min-jobs 6
  ```

- **Disable dynamic scaling (fixed pool equal to base jobs)**:

  ```posix-terminal
  build-jobserver config --max-jobs-mult 1.0
  ```

- **Reset all overrides back to workstation auto-scaled defaults**:

  ```posix-terminal
  build-jobserver config --reset
  ```

## Quick start and everyday commands

- **Install once on a workstation** (copies a standalone `jobserver.py` into
  `${XDG_CONFIG_HOME:-~/.config}/build-jobserver/jobserver.py`, writes and
  starts `build-jobserver.service` and `90-build-jobserver.conf`, and installs
  the `build-jobserver` CLI into `--bin-dir` [default `$XDG_BIN_HOME` or
  `~/.local/bin`]):

  ```posix-terminal
  python3 tools/build-jobserver/jobserver.py install
  python3 tools/build-jobserver/jobserver.py install \
    --install-ninja-shim
  ```

- **Check live status, token usage, CPU and memory pressure, and active
  builds**:

  ```posix-terminal
  build-jobserver status
  build-jobserver status --json
  ```

  Sample status output:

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

- **Run an individual command attached to the jobserver**:

  ```posix-terminal
  build-jobserver exec -- ninja -C out/default
  build-jobserver exec -- make
  ```

- **Uninstall**:

  ```posix-terminal
  build-jobserver uninstall
  ```

## Generated systemd reference

`jobserver.py install` automatically generates and manages a user session
service file under `${XDG_CONFIG_HOME:-~/.config}` (shown here for reference or
custom service setups):

- **`systemd/user/build-jobserver.service`**:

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

## Running tests

Run the hermetic unit tests via `fx test` or directly with standard Python:

```posix-terminal
fx test --host build_jobserver_tests
python3 -B tools/build-jobserver/jobserver_test.py -v
```
