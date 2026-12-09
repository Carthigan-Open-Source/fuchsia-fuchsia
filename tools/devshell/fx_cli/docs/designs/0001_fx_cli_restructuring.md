# Design 0001: Restructuring the `fx` CLI and Host Tool Runtime

## 1. Objective & Context

Historically, `fx` was implemented as a shell dispatcher in `scripts/fx` backed
by sourced shell libraries (`vars.sh`, `fx-cmd-locator.sh`, `metrics.sh`),
`scripts/fx-help.awk`, and dozens of shell subcommands that assumed every
prebuilt binary was materialized upfront in `//prebuilt/...` and exposed on
`PATH` through `PREBUILT_ALL_PATHS`.

That model broke down along five dimensions as Fuchsia's build and checkout
architecture evolved:

-   **On-demand CIPD prebuilts and minimal `git clone` checkouts**: Commands
    that rely on ambient `PREBUILT_ALL_PATHS` or hardcoded `//prebuilt/...`
    paths fail silently or abruptly when a checkout does not download all
    prebuilts upfront.
-   **Stale or unbuilt host tools**: Developer workflows routinely invoke host
    tools produced by the build, yet ad-hoc fallback paths either fail with
    missing-binary errors or run stale binaries after source or lockfile
    changes.
-   **Pre-`fx set` developer commands**: Everyday repository commands such as
    `format-code`, `lint`, and `jq` should not require a full product `fx set`
    configuration just to obtain their host binaries.
-   **Virtualized and content-addressed checkouts**: Naive recursive copies and
    untracked directory scans cause unnecessary network hydration and slow
    staging on virtualized filesystems.
-   **Startup overhead, `jq` coupling, and fragile shell parsing**: Sourcing
    large shell libraries, shelling out to `awk` and `column` for help and
    documentation generation, and invoking `jq` on every analytics event made
    dispatch slow, hard to unit test, and prone to subtle quoting bugs.

### Goals

-   **Declarative host-tool registration with graceful fallback**: Make
    `fx_host_tools.json` the single source of truth for migrated core and
    vendor subcommands while preserving seamless fallback to legacy devshell
    scripts and `.fx` metadata during incremental migration.
-   **Hermetic runtime bundles**: Package migrated host tools and scripts with
    Bazel (`fx_host_tool` and `fx_script_host_tool`) so every tool declares
    its `runtime_tools` explicitly and runs with an isolated `PATH`
    (`FX_INJECT_PREBUILT_PATHS=0`) instead of cascading shell reentry or
    ambient `PREBUILT_ALL_PATHS`.
-   **Fast, lock-safe, filesystem-aware staging**: Stage built tools atomically
    under `out/_fx_host_tools/` with lockfile stamps, source-file freshness
    manifests, shared deduplication, and zero-copy cloning on virtualized
    filesystems so unchanged tools incur near-zero overhead.
-   **Python CLI front door and built-ins**: Move global argument parsing,
    5-level vendor-first resolution, core built-in subcommands, stdlib-JSON
    metrics, reentry routing, and standalone `helpdoc` generation into
    well-tested, strictly typed Python modules under `tools/devshell/fx_cli/`.
-   **Prebuilt path lockdown**: Retire ambient `PREBUILT_ALL_PATHS` injection
    for migrated commands and prevent regressions via the SHAC direct-prebuilt
    ratchet (`build/prebuilt/on_demand_migration/scripts/ratchet/ratchet.py`).

### Non-Goals

-   **Flag-day rewrite of every devshell script**: Legacy subcommands continue
    running unmodified through fallback paths until migrated individually.
-   **Replacing Bazel or GN as the underlying build system**: `fx_cli`
    orchestrates and caches host-tool invocations; it does not introduce a
    third build system.
-   **Breaking `FX_PYTHON_CLI=0` fallback during migration**: While legacy
    shell dispatchers remain in-tree, parity between Python and shell modes is
    preserved so regressions remain diagnosable and reversible.

## 2. Conceptual Model & Invariants

This design builds on the concepts defined in
[Ontology & Conceptual Model](../ontology.md):

-   **Declarative `fx_host_tools.json` registry with 5-level vendor-first
    precedence**: Command lookup checks vendor registries, vendor legacy
    scripts/`.fx` files, the open-source core registry, core legacy
    scripts/`.fx` files, and finally `$FUCHSIA_BUILD_DIR/host-tools/` in strict
    order. Registry entries declare either a Bazel `"target"` or a repo
    `"script"`, enforcing explicit categories and defaulting to
    `inject_prebuilt_paths: false`.
-   **Relocatable Bazel `fx_host_tool` and `fx_script_host_tool` bundles**:
    Each packaged command ships a launcher plus a `<cmd>.runtime_dir/` tree
    whose `.bin/` directory is exported via `FX_RUNTIME_TOOLS_DIR`. Bundled
    commands invoke helper binaries directly from `FX_RUNTIME_TOOLS_DIR`,
    eliminating cascading `fx` reentry and ambient `PATH` dependencies.
-   **Atomic staging under `out/_fx_host_tools/`**: Built launchers and runtime
    trees are staged atomically outside Bazel's volatile output base so
    subsequent runs survive unrelated builds. Large runtime artifacts are
    deduplicated via hardlinks in a content-addressed `.shared/` pool, and
    virtualized content-addressed filesystems use zero-copy cloning and
    metadata-based hashing whenever available to avoid hydrating untouched
    blobs.
-   **Workspace selection (`$FUCHSIA_BUILD_DIR/gen/build/bazel` vs
    `out/_fx_bazel`)**: After `fx set`, host tools build in the active
    configured Bazel workspace under `$FUCHSIA_BUILD_DIR/gen/build/bazel`
    (sharing build caches and remote execution configuration). To support
    pre-`fx set` tools such as `format-code`, `lint`, and `jq`, the target
    architecture adds a lightweight `out/_fx_bazel` fallback workspace when no
    build directory has been configured yet.
-   **Python `fx_cli` front door**: `scripts/fx` delegates to `main.py` by
    default (`FX_PYTHON_CLI != 0`). `main.py` owns global option parsing,
    dispatch, built-in execution (`fx_builtins/`), stdlib-JSON metrics
    (`metrics.py`, removing eager `jq` invocations), and `fx fx-reentry`
    handling. Standalone `tools/devshell/helpdoc` shares `registry.py` and
    `metadata.py` directly, removing `scripts/fx-help.awk` and
    `fx-cmd-locator.sh` from docsgen builds.
-   **Prebuilt lockdown and strict module boundaries**: Migrated commands run
    with `FX_INJECT_PREBUILT_PATHS=0`, stripping legacy `PREBUILT_ALL_PATHS`
    and any parent `.runtime_dir/.bin` entries from `PATH`. New direct
    `//prebuilt/...` references are blocked by SHAC's monotonic
    `check_no_new_direct_prebuilts` ratchet (`ratchet.py`). Inside `fx_cli`,
    `metrics.py` stays decoupled from `fx_builtins/`, `metadata.py` and
    `registry.py` stay dependency-free, and source trees stay free of
    `__pycache__` artifacts.

## 3. Alternatives Considered & Trade-Offs

-   **Shell scripts with `#### PREBUILTS=` comments vs. Bazel `fx_host_tool`
    bundles**: Parsing `#### PREBUILTS=` headers in bash requires ad-hoc
    fetching logic, leaves transitive tool dependencies implicit, and cannot
    leverage Bazel's remote cache or hermetic action graph. Packaging tools
    with `fx_host_tool` / `fx_script_host_tool` adds one `BUILD.bazel` target
    per migrated command in exchange for declarative `runtime_tools`, RBE
    caching, and isolated `FX_RUNTIME_TOOLS_DIR` execution.
-   **Running `fx bazel run` on every invocation vs. `out/_fx_host_tools/`
    staging with content-hash stamps**: Invoking Bazel on every `fx` command
    would pay Bazel startup and lock contention latency on every call and block
    whenever `fx build` holds `.build_lock`. Staging into `out/_fx_host_tools/`
    with lockfile stamp hashing and `sources.manifest` verification adds
    materialization complexity in `builder.py` in exchange for millisecond
    warm-path dispatch and clean lock isolation.
-   **Defaulting to `--no-build` vs. auto-build with non-blocking `.build_lock`
    fallback**: Requiring manual rebuilds via `--no-build` by default would
    expose developers to frequent stale or missing tool errors after `jiri`
    syncs or local edits. Auto-building stale targets while reusing an intact
    staged binary whenever a concurrent or ancestor `fx build` holds
    `.build_lock` (and offering explicit `--no-build` and `--build` overrides)
    keeps everyday workflows fast and deadlock-free.
-   **Monolithic dispatcher vs. layered `fx_cli` modules and `fx_builtins/`
    package**: Keeping all dispatch, staging, metrics, helpdoc, and built-in
    logic in one script or module makes dependency boundaries impossible to
    enforce and encourages circular imports. Splitting into leaf modules
    (`metadata.py`, `registry.py`), focused services (`locator.py`,
    `builder.py`, `metrics.py`, `helpdoc.py`), and a cohesive `fx_builtins/`
    package keeps each concern independently testable in both Bazel and GN.

## 4. Verification & Incremental Rollout Phases

Rollout proceeds across four incremental phases, each verified against Bazel
host tests, GN `.pyz` tests with strict Mypy, Pyrefly, SHAC checks, Ninja
docsgen builds (`//tools/docsgen:invoke_helpdoc`), and dual-mode
`FX_PYTHON_CLI=1` vs. `FX_PYTHON_CLI=0` devshell self-tests:

1.  **Phase 1 -- Python front door, core built-ins, metrics, and standalone
    `helpdoc`**: Route `scripts/fx` through `main.py` by default, port core
    built-ins (`help`, `use`, `vendor`, `metrics`, `host-tool`, `registry`,
    `get-src-dir`, `get-build-dir`, `list-boards`, `list-products`) into
    `fx_builtins/`, move metrics to stdlib JSON, and replace shell/awk
    `helpdoc` with standalone Python while keeping legacy shell fallbacks for
    parity validation.
2.  **Phase 2 -- Host-tool migration and pre-`fx set` workspace support**:
    Package core developer commands via `fx_host_tool` / `fx_script_host_tool`,
    register them in `fx_host_tools.json`, and enable the `out/_fx_bazel`
    fallback workspace so pre-`fx set` tools build without a product
    configuration.
3.  **Phase 3 -- Prebuilt path lockdown and legacy helper retirement**: Strip
    ambient `PREBUILT_ALL_PATHS` across migrated commands, burn down direct
    prebuilt allowlist counts via `ratchet.py`, and retire legacy
    `scripts/fx-help.awk` and `fx-cmd-locator.sh` helpers once no callers
    depend on them.
4.  **Phase 4 -- Legacy bash dispatcher removal**: Remove the legacy bash
    fallback path from `scripts/fx` once all devshell self-tests, docsgen
    builds, and contributor workflows are proven green under the Python front
    door.
