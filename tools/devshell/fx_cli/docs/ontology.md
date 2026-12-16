# `fx_cli` Ontology & Conceptual Model

This document defines the canonical concepts and relationships used across
`tools/devshell/fx_cli/` and its companion build rules.

## Execution Front Door

-   **Outer Shell Wrapper (`scripts/fx`)**: The repository entrypoint located
    via `.fx-root` tree-root discovery. When `FX_PYTHON_CLI` is unset or not
    `"0"` (and `_FX_LEGACY_FALLBACK != 1`), it clears inherited Python runtime
    variables, sets `PYTHONPYCACHEPREFIX` under `out/_build_caches/__pycache__`,
    and execs vendored Python (`python3 -S`) on
    [`main.py`](../main.py). When `FX_PYTHON_CLI=0`, `scripts/fx` skips
    `main.py` directly in shell mode without invoking `exec_legacy_fx` or
    setting `_FX_LEGACY_FALLBACK=1`.
-   **Python Front Door (`main.py`)**: Parses global `fx` options
    (`parse_global_args`), validates host OS and sandbox constraints, applies
    normalized environment variables, handles `fx fx-reentry`, wraps execution
    with metrics, supports `-i` iterative execution, and dispatches commands.
-   **Legacy Fallback (`exec_legacy_fx`)**: Process replacement (`os.execv`)
    back into [`scripts/fx`](../../../../scripts/fx) with
    `_FX_LEGACY_FALLBACK=1`, used only when a built-in explicitly declines
    handling via `can_handle`.

## Command Categories & Resolution Precedence

-   **Built-in Command (`@builtin`)**: A Python-native `fx` subcommand
    registered in `fx_builtins.BUILTINS` as a `BuiltinCommand` (carrying a
    `handler`, `summary`, `category`, `help_text`, and optional `can_handle`
    predicate). Built-ins run directly in `main.py` before filesystem or
    registry lookup, with one deliberate exception: `fx vendor <vendor> <cmd>`
    bypasses the `vendor` built-in and runs through full subcommand dispatch so
    it retains `--no-build`/`--build`, metrics, lookup logs, and typo
    suggestions ahead of any `"vendor"` entry in `fx_host_tools.json`.
-   **5-Level Vendor-First Resolution (`locator.resolve_command`)**: Evaluates
    non-builtin subcommands in strict precedence order, returning a
    `ResolvedCommand` with a `CommandKind` and `ResolutionMode`:
    1.  **Vendor Registry (`REGISTERED_TARGET` / `REGISTERED_SCRIPT`)**:
        `vendor/<vendor>/scripts/devshell/fx_host_tools.json`. If no explicit
        `<vendor>` is specified and multiple vendor registries define the same
        command name, resolution raises `RegistryError` requiring
        `fx vendor <vendor> <cmd>`.
    2.  **Vendor Legacy Scripts & `.fx` Metadata (`LEGACY_SCRIPT` / `LEGACY_FX_HOST_TOOL`)**:
        Executable files or `<cmd>.fx` metadata files under
        `vendor/<vendor>/scripts/devshell/` and
        `vendor/<vendor>/scripts/devshell/contrib/`. When an explicit vendor is
        requested, resolution stops here rather than falling back to core.
    3.  **Open-Source Core Registry (`REGISTERED_TARGET` / `REGISTERED_SCRIPT`)**:
        `tools/devshell/fx_host_tools.json`.
    4.  **Open-Source Core Legacy Scripts & `.fx` Metadata (`LEGACY_SCRIPT` / `LEGACY_FX_HOST_TOOL`)**:
        Executable files or `<cmd>.fx` metadata files under `tools/devshell/`
        and `tools/devshell/contrib/`.
    5.  **Unregistered Build Host Tools (`LEGACY_FX_HOST_TOOL`, `ResolutionMode.LEGACY_HOST_TOOL`)**:
        Executable binaries already materialized in
        `$FUCHSIA_BUILD_DIR/host-tools/<cmd>`.
-   **Unknown-Command Suggestions (`suggestions.py`)**: When resolution yields
    `CommandKind.NOT_FOUND`, `report_command_not_found` searches registered,
    built-in, legacy, and host-tool command names to emit a closest-match hint.

## Declarative Registry & Host Tool Bundles

-   **Registry Entry (`fx_host_tools.json`)**: A normalized `RegistryEntry`
    validated by [`registry.py`](../registry.py) with an exact `Category`
    value, `summary`, optional `contrib` and `deprecated` flags, optional
    `inject_prebuilt_paths` (default `false`), and exactly one execution mode:
    -   **Target mode (`"target"`)**: A Bazel label (`//pkg:target`) referring
        to an `fx_host_tool` or `fx_script_host_tool` target built on demand
        and staged into `out/_fx_host_tools/`.
    -   **Script mode (`"script"`)**: A repo-relative path (`//...`) executed
        directly without a Bazel build (Python scripts run under
        `sys.executable`).
-   **Host Tool Bundle (`fx_host_tool` / `fx_script_host_tool`)**: Relocatable
    Bazel packaging defined in `build/bazel/rules/host/fx_host_tool.bzl` (and
    exported by `build/bazel/rules/host/defs.bzl`). Each target emits a
    launcher binary alongside a `<cmd>.runtime_dir/` TreeArtifact containing:
    -   `<cmd>.runtime_dir/.bin/`: Bundled `runtime_tools` executables exposed
        to the tool through `FX_RUNTIME_TOOLS_DIR` and prepended to its
        isolated `PATH`.
    -   `sources.manifest`: Main-repository source file paths and Git blob
        SHA-1 hashes for fast incremental freshness checks.
    -   `packages.manifest`: Main-repository Bazel package paths whose
        `BUILD.bazel` files contribute to the tool stamp.
    -   `.always_build` (optional): Marker indicating that host Bazel args
        (`bazel_args/host.json`) affect the tool and must participate in stamp
        hashing (and forcing rebuild when `sources.manifest` is absent).

## Staging, Workspaces, Stamps & Locks

-   **Host Tool Staging Area (`out/_fx_host_tools/`)**: Persistent staging root
    (`$FUCHSIA_OUT_DIR/_fx_host_tools/`, with vendor tools isolated under
    `vendor/<vendor>/`). [`builder.py`](../builder.py) atomically swaps staged
    launchers and `<cmd>.runtime_dir/` trees, writes per-tool stamps under
    `.stamps/`, and stores build logs under `.bazel_logs/`.
-   **Shared Runtime Deduplication Pool (`.shared/`)**: Content-addressed
    hardlink pool under `out/_fx_host_tools/.shared/` (guarded by
    `.shared/.gc.lock`) that deduplicates staged runtime files at least 1 MiB
    in size across tools while preserving relocatability. On virtualized
    content-addressed filesystems, staging also leverages filesystem-native
    zero-copy cloning and content-hash metadata when available before falling
    back to byte copies.
-   **Content-Hash Stamp (`.stamps/<cmd>.stamp`)**: Produced by
    `builder.compute_stamp_hash` from lockfiles (`manifests/jiri.lock`,
    `integration/jiri.lock`, `third_party/rust_crates/Cargo.lock`,
    `third_party/golibs/go.sum`), prebuilt and package `BUILD.bazel` files,
    `fx_host_tool.bzl`, `packages.manifest`, and `bazel_args/host.json` when
    `.always_build` is present. Combined with `sources.manifest` verification
    and symlink integrity checks, this lets up-to-date tools skip Bazel
    entirely on the fast path.
-   **Bazel Workspace Modes**:
    -   **Configured build workspace (`$FUCHSIA_BUILD_DIR/gen/build/bazel`)**:
        The active Bazel workspace (configured by `build/bazel/config/bazel_top_dir`
        after `fx set`), invoked directly via `tools/devshell/build --host @<label>`
        with `--remote_download_outputs=toplevel` and a Build Event Protocol
        (BEP) JSON file for locating built artifacts.
    -   **Fallback pre-`fx set` workspace (`out/_fx_bazel`)**: Target design
        workspace (see [Design 0001](designs/0001_fx_cli_restructuring.md)) for
        building standalone host tools before `fx set` creates a build
        directory. Today, `builder.py` requires an active build directory when
        a target-mode tool needs a rebuild.
-   **Build Lock Coordination & Build Policy**:
    -   **Per-tool staging lock (`.stamps/<cmd>.lock`)**: `BlockingFileLock`
        serializing concurrent builds of the same host tool.
    -   **Recursive host-tool build guard (`_FX_HOST_TOOL_BUILDING`)**: On the
        rebuild slow path, `_check_not_recursive_build` checks
        `_FX_HOST_TOOL_BUILDING` and unconditionally aborts with
        `HostToolBuildError` rather than reusing a staged binary.
    -   **Global build lock (`${FUCHSIA_BUILD_DIR}.build_lock`)**: Checked via
        `build.scripts.lock_utils`. If an *ancestor* `fx build` holds the
        sibling build lock, `builder.py` reuses an intact staged binary with a
        warning when `--build` is unset, and aborts immediately with
        `HostToolBuildError` when no intact binary exists or `--build` is set.
        If a *concurrent non-ancestor* `fx build` holds the lock, it reuses an
        intact binary with a warning (unless `--build` is forced) or waits for
        the build to release the lock.
    -   **Build policy switches**: `--no-build` (`FX_NO_BUILD_HOST_TOOL=1` or
        `FX_NO_BUILD=1`) skips all builds and fails if no intact binary is
        staged; `--build` (`FX_FORCE_BUILD_HOST_TOOL=1` or `FX_FORCE_BUILD=1`)
        forces a Bazel rebuild regardless of stamp validity.

## Prebuilt Isolation, Reentry, Metrics & Helpdoc

-   **Prebuilt Path Isolation (`FX_INJECT_PREBUILT_PATHS`)**: Controlled per
    command by `locator.compute_isolated_path`. For migrated commands
    (`FX_INJECT_PREBUILT_PATHS=0`), legacy `PREBUILT_ALL_PATHS` entries and
    inherited `.runtime_dir/.bin` segments are stripped from `PATH` so tools
    rely strictly on explicit `FX_RUNTIME_TOOLS_DIR` dependencies. Legacy
    unmigrated commands retain `FX_INJECT_PREBUILT_PATHS=1`.
-   **Reentry (`FX_ENTRY_CMD` / `fx fx-reentry`)**: Top-level invocations set
    `FX_ENTRY_CMD` and `FX_ENTRY_ARGS`. Nested invocations through
    `fx fx-reentry` (including `fx-command-run` and `fx-command-exec` in
    `tools/devshell/lib/vars.sh`) bypass top-level metrics re-initialization
    and `fx sync`, and route direct commands in Python (delegating `-f`
    shell-function calls to `scripts/fx-reentry` and handling `FX_PYTHON_CLI=0`
    inline in `scripts/fx`).
-   **Metrics Engine (`metrics.py`)**: Reads and validates analytics config
    with Python's standard library (requiring no `jq`), emits opt-in notices,
    tracks `FUCHSIA_METRICS_CALL_STACK`, suppresses reporting in hermetic tests
    when `.fx/metrics.mock` (or legacy `tools/devshell/lib/metrics.sh.mock_side_effects`)
    is present, and spawns detached background reporting for command start,
    finish, build, test, and custom events (invoked directly from
    `tools/devshell/build`, `tools/devshell/test`, and
    `tools/devshell/lib/metrics_custom_report.sh` via `_fx-metrics-run`).
-   **Helpdoc Generator (`tools/devshell/helpdoc` / `helpdoc.py`)**: Generates
    categorized Markdown pages, `_toc.yaml` trees, optional `.tar.gz` archives,
    and Ninja depfiles for `//tools/docsgen:invoke_helpdoc` directly from
    `registry.py`, `metadata.py`, and source metadata headers.
