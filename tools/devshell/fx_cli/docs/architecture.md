# `fx_cli` System Architecture

This document describes the module dependency structure, primary runtime flows,
and documentation map for `tools/devshell/fx_cli/`. For concept definitions,
see [`ontology.md`](ontology.md).

## Module Dependency DAG

Dependencies flow strictly downward from orchestration layers to leaf modules.
No lower layer may import from a higher layer, and [`metrics.py`](../metrics.py)
must remain decoupled from [`fx_builtins/`](../fx_builtins/README.md).

-   **Layer 0 (Dependency-free leaves)**:
    -   [`metadata.py`](../metadata.py): No intra-package imports. Provides
        shared help formatting, `BUILTIN_DOCS`, legacy header parsing, optional
        feature parsing, `platform.sh` / `PREBUILT_ALL_PATHS` parsing, and
        agent environment discovery.
    -   [`registry.py`](../registry.py): No intra-package imports. Owns
        `fx_host_tools.json` schema validation, loading, merging, and the
        `fx registry` management CLI.
    -   [`set_rbe.py`](../set_rbe.py): No intra-package imports. Owns `fx set`
        RBE/ccache settings, `git remote -v` RBE access probing, vendor host
        class detection, and Linux xattr probing (`user.ping`).
    -   [`test_utils.py`](../test_utils.py): No intra-package imports. Shared
        test fixtures and helpers for `*_test.py` suites.
-   **Layer 1 (Core services)**:
    -   [`locator.py`](../locator.py): Imports `registry`. Implements 5-level
        vendor-first resolution and `PATH` isolation.
    -   [`builder.py`](../builder.py): Imports `locator`, `metadata`,
        `registry`, and `build.scripts.lock_utils`. Implements Bazel building,
        BEP artifact lookup, stamp/manifest verification, lock handling, and
        atomic staging.
    -   [`metrics.py`](../metrics.py): Imports `metadata`. Owns analytics
        config I/O, sanitization, event construction, and detached reporting.
    -   [`helpdoc.py`](../helpdoc.py): Imports `metadata` and `registry`. Owns
        standalone Markdown/TOC generation, archive creation, and Ninja
        depfiles.
    -   [`set_prewarm.py`](../set_prewarm.py): Imports `locator` and `registry`.
        Owns `fx set` prewarm configuration (`FX_SET_PREWARM`,
        `.fx/config/prewarm`), provider discovery, and execution.
    -   [`set_args.py`](../set_args.py): Imports `metadata`, `set_prewarm`,
        and `set_rbe` (lazily imports `tools.integration.fint.{common,set_lib}`
        once arguments validate). Owns `fx set` CLI argument parsing, nudges,
        vendor-overlay GNI resolution, and `fint.Static` construction.
-   **Layer 2 (Built-in subcommand package)**:
    -   [`fx_builtins/`](../fx_builtins/README.md): Contains `common.py`
        (`builder`, `locator`, `metadata`, `registry`), `use.py` (`common`,
        `metadata`), `set_cmd.py` (`common`; lazily imports `metrics`,
        `set_args`, `set_prewarm`, `set_rbe`, and
        `tools.integration.fint.{common,set_lib}`),
        `workspace.py` (`common`, `metadata`, `registry`), `vendor.py`
        (`common`, `metadata`, `registry`), `metrics_cmd.py` (`common`,
        `metadata`, `metrics`), and `help.py`, `host_tool.py` (`common`,
        `builder`, `locator`, `metadata`, `registry`), re-exported through
        [`fx_builtins/__init__.py`](../fx_builtins/__init__.py).
-   **Layer 3 (Front door & UX orchestration)**:
    -   [`suggestions.py`](../suggestions.py): Imports `fx_builtins` and
        `registry`. Computes typo suggestions for missing commands.
    -   [`main.py`](../main.py): Imports `fx_builtins`, `metrics`, and
        `suggestions`. Owns end-to-end CLI execution.

## End-to-End Runtime Flows

### 1. Front-Door Dispatch (`scripts/fx` -> `main.py`)

1.  [`scripts/fx`](../../../../scripts/fx) locates the checkout root via
    `.fx-root` (or fast-paths direct `fx fx-reentry` calls matching
    `FUCHSIA_DIR` so nested calls work from any working directory or symlinked
    checkout without running `fx sync`), ensures checkout-local execution, and
    execs vendored Python (`python3 -S`) on [`main.py`](../main.py) whenever
    `FX_PYTHON_CLI != 0` and `_FX_LEGACY_FALLBACK != 1`.
2.  `main.main()` captures `_FX_START_TIME_MICROS` and parses global flags via
    `parse_global_args`.
3.  If the command is `fx-reentry` (including nested `fx-command-run` and
    `fx-command-exec` calls routed from
    [`tools/devshell/lib/vars.sh`](../../lib/vars.sh)), `main.py` applies only
    explicitly passed global flags (preserving symlinked `FUCHSIA_DIR`, caller
    `FX_ARGV`, and cleared `FX_BUILD_QUIET`) before calling `run_fx_reentry`.
    `run_fx_reentry` validates `FX_ENTRY_CMD`, dispatches non-`-f` subcommands
    through `_dispatch_direct_command` (using `fx_builtins.exec_subprocess` /
    `os.execvpe` when stdio is inherited so process identity and inherited FDs
    `> 2` such as `/dev/fd/N` survive), and execs `scripts/fx-reentry` for `-f`
    shell-function calls (or declined built-ins with `_FX_IN_REENTRY_EXEC=1`).
    Under `FX_PYTHON_CLI=0`, `scripts/fx` handles `fx-reentry` inline without
    top-level metrics or re-entering `fx`.
4.  For normal commands, `main.py` applies normalized environment variables via
    `_apply_global_env` (including `FUCHSIA_DIR`, `FUCHSIA_OUT_DIR`,
    `FX_ENTRY_CMD`, optional-feature flags, and quiet defaults for agent
    invokers), checks supported host OS and sandbox constraints (except
    `help`), then runs `_dispatch_direct_command` (wrapping it in
    `_run_iterative` when `-i` is active):
    -   Built-ins registered in `fx_builtins.BUILTINS` execute directly, except
        `fx vendor <vendor> <cmd>`, which skips the `vendor` built-in and
        proceeds to shared `fx_builtins.dispatch_subcommand` so it receives
        `--no-build`/`--build`, metrics, lookup logging, and suggestions ahead
        of any `"vendor"` entry in `fx_host_tools.json`.
    -   If a built-in declines via `can_handle`, `main.py` restores the
        pre-mutation environment and calls `exec_legacy_fx` to exec
        `scripts/fx` with `_FX_LEGACY_FALLBACK=1`.
    -   Otherwise, `fx_builtins.dispatch_subcommand` resolves the target across
        the 5 vendor-first tiers via `locator.resolve_command`. Missing commands
        invoke the `on_not_found` callback (`suggestions.report_command_not_found`
        from `main.py`).
    -   Legacy scripts and `.fx` files resolve through
        `fx_builtins.resolve_legacy_exec_from_path` with
        `FX_INJECT_PREBUILT_PATHS=1`; registered tools resolve through
        `builder.ensure_registered_host_tool` and apply
        `FX_INJECT_PREBUILT_PATHS` from the registry entry (`0` by default).
    -   Child processes run via `fx_builtins.run_subprocess` with
        `SIGTERM`/`SIGHUP` forwarding and `ENOEXEC` fallback for executable text
        scripts.

### 2. Bazel Build & Atomic Staging (`builder.py`)

1.  `ensure_registered_host_tool` reconciles build policy flags (`--no-build`,
    `--build`, and corresponding `FX_*` environment variables). Script-mode
    entries return the repo script path directly without building.
2.  For target-mode entries, `_compute_rebuild_reason` performs an unlocked
    fast-path check against `out/_fx_host_tools/<cmd>` (or
    `vendor/<vendor>/<cmd>`): binary presence, `.stamps/<cmd>.stamp` matching
    `compute_stamp_hash`, `sources.manifest` Git blob hashes, and
    `_staged_host_tool_is_intact` symlink checks. Up-to-date tools return
    immediately without acquiring locks or invoking Bazel.
3.  On a rebuild, `builder.py` first runs `_check_not_recursive_build`
    (unconditionally aborting if `_FX_HOST_TOOL_BUILDING` indicates a recursive
    host-tool build) and then inspects the sibling lock
    `${FUCHSIA_BUILD_DIR}.build_lock` for an ancestor `fx build` (reusing an
    intact binary with a warning when `--build` is unset, or aborting to avoid
    deadlock).
4.  Under the per-tool `BlockingFileLock` (`.stamps/<cmd>.lock`), `builder.py`
    re-checks staleness, coordinates with any concurrent non-ancestor
    `.build_lock` holder (`_wait_for_active_build`), restores
    `FX_INJECT_PREBUILT_PATHS=1` and `PREBUILT_ALL_PATHS` parsed from
    `tools/devshell/lib/platform.sh` onto `PATH` via `_build_fx_build_env`,
    and invokes
    `tools/devshell/build --no-checks --no-status --no-resultstore --skip-auth-check --host @<label> -- --experimental_convenience_symlinks=ignore --remote_download_outputs=toplevel --build_event_json_file=<bep>`,
    streaming logs to `.bazel_logs/` and TTY progress lines to `stderr`.
5.  `_find_binary_in_bep` locates the launcher artifact in the BEP JSON stream.
    `_stage_artifacts_atomically` materializes ephemeral symlinks, deduplicates
    `>= 1 MiB` runtime files through `.shared/` (under `.shared/.gc.lock`),
    swaps the launcher and `<cmd>.runtime_dir/` atomically into place, and
    writes `.stamps/<cmd>.stamp`. Any unreported `HostToolBuildError` is
    printed exactly once via `report_build_error`.

### 3. Metrics Collection & Upload (`metrics.py`)

1.  Before command execution (for non-`help` commands), `main.py` invokes
    `metrics.init_command_metrics` to load/validate analytics configuration,
    emit opt-in reminders when appropriate, and update
    `FUCHSIA_METRICS_CALL_STACK`.
2.  `spawn_command_start_metrics` and (after completion)
    `spawn_command_finish_metrics` launch detached background invocations of
    [`metrics.py`](../metrics.py) so network reporting never blocks CLI
    latency. Subcommand callers (`tools/devshell/build`, `tools/devshell/test`,
    and `tools/devshell/lib/metrics_custom_report.sh`) invoke `metrics.py`
    directly via `_fx-metrics-run` in `tools/devshell/lib/vars.sh` (including
    `should-track-test`, `track-build-event`, `track-test-event`, and
    `track-custom-event`) without sourcing `lib/metrics.sh` or requiring `jq`.
3.  User-facing management (`fx metrics status|enable|disable`) lives in
    [`fx_builtins/metrics_cmd.py`](../fx_builtins/metrics_cmd.py), calling into
    `metrics.py` without introducing any reverse dependency. Hermetic tests
    suppress telemetry via the Python-native `.fx/metrics.mock` sentinel
    (installed by `btf::mock_metrics` in
    [`tools/devshell/tests/lib/fuchsia-mock.sh`](../../tests/lib/fuchsia-mock.sh),
    alongside legacy `tools/devshell/lib/metrics.sh.mock_side_effects` during
    the `FX_PYTHON_CLI=0` soak window).
4.  Setting `FUCHSIA_ANALYTICS_DISABLED` (to any value, including empty,
    matching Fuchsia's Rust and C++ analytics libraries) suppresses runtime
    notices, config/UUID writes, and reporting while leaving persisted config
    management via `fx metrics` intact.

### 4. Standalone Helpdoc & Docsgen (`tools/devshell/helpdoc` -> `helpdoc.py`)

1.  [`tools/devshell/helpdoc`](../../helpdoc) sets `sys.dont_write_bytecode = True`,
    re-execs vendored Python (`-B`) directly if invoked under Python < 3.11
    (clearing `PYTHONHOME`/`PYTHONSAFEPATH`), and delegates to
    `helpdoc.main()`.
2.  [`helpdoc.py`](../helpdoc.py) discovers core or vendor commands from
    `fx_host_tools.json` (`registry.py`, failing closed on `RegistryError`),
    `metadata.BUILTIN_DOCS`, and legacy devshell scripts/`.fx` files (ensuring
    `.fx` metadata overrides symlink wrappers), renders categorized Markdown and
    `_toc.yaml` outputs (with optional Jinja escaping), optionally packages an
    atomic, deterministic `.tar.gz` via `gzip.GzipFile(..., mtime=0)` and stdlib
    `tarfile` (including the `./` root entry, sorted paths, normalized
    `uid`/`gid`/`mtime`/`uname`/`gname`/`mode`, and sibling temp `os.replace`),
    and writes Ninja depfiles for `//tools/docsgen:invoke_helpdoc`.

## Layer-by-Layer Documentation Map

-   **Entry Point & Canonical Index**: [`../README.md`](../README.md) -- Entry
    point splitting user and developer paths, plus the canonical index of docs,
    designs, top-level modules, external touchpoints, and packages.
-   **Agent Guardrails**: [`../AGENTS.md`](../AGENTS.md) -- Lean, enforceable
    engineering principles, layering invariants, and verification commands.
-   **Conceptual Model**: [`ontology.md`](ontology.md) -- Authoritative terms
    and relationships.
-   **Design Rationale**:
    [`designs/0001_fx_cli_restructuring.md`](designs/0001_fx_cli_restructuring.md)
    -- Code-free *what* and *why* behind the `fx` CLI restructuring.
-   **End-User & Contributor Guides**:
    [`//docs/development/build/fx.md`](../../../../docs/development/build/fx.md)
    (end-user `fx` documentation published to `fuchsia.dev`) and
    [`//tools/devshell/README.md`](../../README.md) (devshell command authoring
    and testing).
-   **Built-ins Subpackage**: [`../fx_builtins/README.md`](../fx_builtins/README.md)
    -- Submodule layout, concern boundaries, and testing for `fx_builtins/`.
