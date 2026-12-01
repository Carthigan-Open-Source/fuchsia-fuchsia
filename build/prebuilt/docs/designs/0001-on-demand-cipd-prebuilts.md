# Design 0001: On-Demand CIPD Prebuilts and Direct-Prebuilt Ratchet

## 1. Context & Problem Statement

Historically, Fuchsia checkouts materialized all CIPD prebuilt packages upfront
into `//prebuilt/...` during `jiri update`. Build targets, host tools, and
developer scripts then read files directly from `//prebuilt/...` by convention,
without declaring explicit build-graph or tool-runtime dependencies on the
underlying CIPD packages.

This implicit model creates three structural problems:

-   **Unnecessary checkout size and sync latency**: Developers and builders
    download tens of gigabytes of prebuilt binaries, firmware blobs, guest
    images, and test assets that their product configuration or `fx` workflow
    never uses.
-   **Invisible dependency edges**: Because raw `//prebuilt/...` reads bypass
    build target declarations, the build graph cannot determine which prebuilts
    a given target or script requires, nor reliably stage them in isolated
    sandboxes or minimal git-only checkouts.
-   **Silent regressions during migration**: Without static presubmit
    enforcement, newly added build files and scripts naturally copy older
    `//prebuilt/...` patterns faster than existing callers can be migrated.

## 2. Goals & Non-Goals

### Goals

-   **Explicit dependency declarations**: Every build target, test, and
    developer script that consumes a CIPD prebuilt declares that dependency
    through a build-graph target or packaged tool runtime manifest rather than
    hardcoding `//prebuilt/...`.
-   **Centralized package definitions**: Each CIPD prebuilt has one canonical
    build package under `//build/prebuilt/<path>` mirroring `//prebuilt/<path>`
    with narrow visibility and accurate licensing and platform constraints.
-   **Build-staged and tool-bundled consumption**: Build actions consume staged
    outputs from the build output tree, and new `fx` host tools consume
    prebuilt executables from isolated `FX_RUNTIME_TOOLS_DIR` bundles.
-   **Monotonic migration enforcement**: A one-way SHAC presubmit ratchet
    prevents new unmigrated direct prebuilt references from entering the
    repository while tracking legacy burndown toward zero.
-   **Incremental rollout compatibility**: Manifest version pinning and
    automated CIPD rollers continue operating without disruption while
    packages transition from upfront checkout materialization to on-demand
    fetching.

### Non-Goals

-   **Replacing CIPD or Jiri manifest version pinning immediately**: Manifest
    entries remain the single source of truth for pinned package versions and
    automated rollers during this transition.
-   **Eliminating Tier 0 bootstrap tools from checkout initialization**: Core
    bootstrap tools required to launch the build and lint runners themselves
    are fetched before general build actions run.
-   **Flag-day migration of every caller in a single change**: Migration
    proceeds incrementally by product configuration and subsystem, guarded by
    the baseline allowlist.

## 3. Conceptual Model

This design operationalizes the eight concepts defined in
[Ontology & Conceptual Model](../ontology.md):

1.  **Manifest Entries** under `//manifests/` continue pinning each
    **CIPD Prebuilt Package** and mapping it to a logical `prebuilt/...` path.
2.  **Centralized Prebuilt Packages** under `//build/prebuilt/<path>` expose
    canonical **Prebuilt Rule Targets** (`cipd_prebuilt*`) for Bazel and GN.
3.  When a target or tool needs a prebuilt, its **Prebuilt Rule Target**
    invokes `jiri fetch-package` as a tracked build action and emits a
    **Staged Prebuilt Output** inside the build output directory.
4.  Build actions and host tests receive **Staged Prebuilt Outputs** explicitly
    through build-system path expansion and CLI arguments, while developer `fx`
    scripts receive prebuilt executables through a **Runtime Tool Bundle**
    (`fx_script_host_tool` / `fx_host_tool`) with an isolated `PATH`.
5.  The **Direct-Prebuilt Ratchet** checks modified build files, scripts, and
    source files against the **Baseline Allowlist** so unmigrated direct paths
    can never increase.

## 4. Core Invariants

-   **Strict inward dependency direction**: Consumer packages in `//src/`,
    `//tools/`, and `//boards/` depend on `//build/prebuilt/...`; packages
    under `//build/prebuilt/` never depend back on consumer packages.
-   **Snapshot-driven cache invalidation**: Every prebuilt fetch action depends
    on the checkout's Jiri snapshot so version rolls reliably refresh staged
    outputs.
-   **No source-tree timestamp mutation**: Staging into build output
    directories preserves deterministic incremental convergence in Ninja and
    Bazel without modifying timestamps inside `//prebuilt/`.
-   **Output hygiene**: Internal cache stamps written by the package fetcher
    must not leak into staged directory artifacts consumed by downstream
    actions.
-   **Platform-accurate declarations**: Prebuilt targets and consumers must
    respect host-platform availability declared in manifests so non-`linux-x64`
    hosts (such as `linux-arm64`) remain green.
-   **Monotonic ratchet**: Baseline allowlist counts for existing files may
    only decrease or be removed; newly created files always have an implicit
    allowance of zero.

## 5. Consumer Impact

-   **Bazel and GN authors**: Depend on centralized `//build/prebuilt/...`
    labels instead of `//prebuilt/...` file paths, adding a new mirrored
    package under `//build/prebuilt/<path>` when one does not yet exist.
-   **Build-script and host-test authors**: Accept prebuilt paths as explicit
    CLI arguments or environment variables wired from the build graph rather
    than deriving paths from the checkout root.
-   **`fx` command and developer-script authors**: Package new commands with
    `fx_script_host_tool` / `fx_host_tool`, declare `runtime_tools`, and invoke
    tools from `FX_RUNTIME_TOOLS_DIR`. Existing legacy devshell scripts use
    `#### PREBUILTS=` / `#### EXECUTABLE=` headers or `fx-ensure-prebuilt`
    until migrated.
-   **Presubmit / CQ**: Any newly added direct `//prebuilt/...` reference fails
    SHAC's `check_no_new_direct_prebuilts` check with file-type-specific
    remediation pointing to the consumer guides under `//build/prebuilt/`.

## 6. Key Trade-Offs & Alternatives Considered

-   **Build actions vs. Bazel repository rules**: Fetching prebuilts via Bazel
    and GN build actions (rather than Bazel repository rules) keeps downloads
    visible in build traces, tied to the action cache, and restricted strictly
    to targets in the requested build graph instead of running eagerly during
    workspace evaluation.
-   **Centralized `//build/prebuilt/<path>` packages vs. inline consumer rules**:
    Centralizing declarations avoids duplicate fetch actions, keeps visibility
    and licensing auditable in one place, and matches the directory hierarchy
    engineers already expect from `//prebuilt/<path>`.
-   **Copied GN staged outputs vs. symlinks into `//prebuilt/`**: Copying in GN
    staging incurs modest local I/O on version rolls in exchange for guaranteed
    fresh mtimes and Ninja no-op convergence without mutating shared checkout
    directories.
-   **Incremental baseline ratchet vs. flag-day enforcement**: Allowing legacy
    counts to burn down per file enables incremental, low-risk subsystem
    migrations while immediately stopping new unmigrated references on day one.
