# `//build/prebuilt` Ontology & Conceptual Model

`//build/prebuilt` governs how Fuchsia declares, fetches, stages, and enforces
dependencies on CIPD-hosted binary, firmware, data, and toolchain artifacts.
This document defines its core **conceptual ontology** across eight primary
concepts: **CIPD Prebuilt Package**, **Manifest Entry**, **Centralized Prebuilt
Package**, **Prebuilt Rule Target**, **Staged Prebuilt Output**, **Runtime Tool
Bundle**, **Direct-Prebuilt Ratchet**, and **Baseline Allowlist**.

These definitions capture the enduring domain model independent of how Jiri
subcommands, GN templates, Bazel rules, or SHAC scripts are implemented at any
point in time. For how the current codebase wires these concepts, see
[System Architecture](architecture.md).

## 1. Conceptual Integrity Principle

-   **Concepts outlive implementations**: Whether prebuilt fetching is driven
    by `jiri fetch-package`, a local caching proxy, or a future package
    downloader, the distinction between declarative build/tool dependencies and
    implicit checkout-tree reads remains invariant.
-   **Explicit evolution and coherence**: When a core concept or invariant
    genuinely changes, update this document first, then audit [`README.md`](../README.md),
    [`AGENTS.md`](../AGENTS.md), user guides, and SHAC remediation messages for
    coherence.

## 2. Core Ontology at a Glance

-   **CIPD Prebuilt Package**: A version-pinned archive of binaries, headers,
    firmware blobs, or data assets hosted in CIPD and mapped to a logical path
    under `prebuilt/...`.
-   **Manifest Entry**: A `<package>` declaration under `//manifests/` pinning
    a CIPD Prebuilt Package's name, version, supported host platforms, logical
    path, and materialization attributes.
-   **Centralized Prebuilt Package**: A build package under
    `//build/prebuilt/<path>` mirroring `//prebuilt/<path>` that serves as the
    single canonical build-graph declaration site for that prebuilt.
-   **Prebuilt Rule Target**: A Bazel `cipd_prebuilt_file()` /
    `cipd_prebuilt_directory()` target or GN `cipd_prebuilt()` target that
    declares a dependency on one or more logical `//prebuilt/...` paths and
    emits Staged Prebuilt Outputs.
-   **Staged Prebuilt Output**: The materialized file or directory placed inside
    the build output tree (`bazel-out/...` or `${cipd_prebuilt_root}/prebuilt/...`)
    for consumption by downstream build actions, tests, and scripts.
-   **Runtime Tool Bundle**: A packaged `fx` host command (`fx_host_tool` or
    `fx_script_host_tool`) that declares Prebuilt Rule Targets in
    `runtime_tools` and exposes them inside an isolated `FX_RUNTIME_TOOLS_DIR`
    at runtime.
-   **Direct-Prebuilt Ratchet**: The SHAC presubmit check
    (`check_no_new_direct_prebuilts`) that rejects newly added raw
    `//prebuilt/...`, relative `prebuilt/...`, or `${PREBUILT_...}` references
    outside approved rule declarations and devshell metadata headers.
-   **Baseline Allowlist**: A checked-in JSON map recording the maximum allowed
    count of legacy direct prebuilt references per file, ratcheted monotonically
    downward toward zero as callers migrate.

## 3. Core Concepts in Detail

### 3.1 CIPD Prebuilt Package

-   **Definition**: An immutable, versioned artifact bundle stored in CIPD
    containing precompiled host tools, target toolchains, firmware images,
    fonts, or test data that are not built from source in `fuchsia.git`.
-   **Conceptual properties**:
    -   Identified by a CIPD package name and pinned version tag (such as
        `git_revision:...` or `version:...`).
    -   Often host-platform-specific (for example, `linux-amd64` only or
        `linux-amd64,linux-arm64`), requiring platform guards in consumers.
    -   Invalidated in builds whenever the checkout's pinned Jiri snapshot
        changes.
-   **What a CIPD Prebuilt Package is NOT**:
    -   Not a tracked Git source file in `fuchsia.git`.
    -   Not guaranteed to be pre-materialized on disk under `//prebuilt/` prior
        to a build action or tool requesting it.
-   **Examples**:
    -   `fuchsia/third_party/jq/${platform}` mapped to
        `prebuilt/third_party/jq/{{.OS}}-{{.Arch}}`.
    -   `fuchsia/prebuilt/bt-host/x86_64` mapped to
        `prebuilt/connectivity/bluetooth/bt-host/x64`.

### 3.2 Manifest Entry

-   **Definition**: An XML `<package>` element under `//manifests/` that binds a
    CIPD Prebuilt Package to a checkout-relative logical path under
    `prebuilt/...`.
-   **Conceptual properties**:
    -   Serves as the authoritative version pin updated by automated rollers.
    -   Declares platform availability (`platforms="..."`) and optional
        attributes controlling when or whether the package is materialized into
        the source tree.
    -   Used by `jiri fetch-package` to map a requested file or directory path
        back to the owning CIPD package and version.
-   **What a Manifest Entry is NOT**:
    -   Not a GN or Bazel build target; build rules cannot depend directly on
        manifest XML elements without a Prebuilt Rule Target.
-   **Examples**:
    -   `<package name="fuchsia/third_party/3pp/pyrefly/${platform}" path="prebuilt/third_party/pyrefly/{{.OS}}-{{.Arch}}" .../>`
        in `//manifests/prebuilts`.

### 3.3 Centralized Prebuilt Package

-   **Definition**: A directory under `//build/prebuilt/<path>` mirroring the
    logical `//prebuilt/<path>` path and containing the canonical `BUILD.bazel`
    and/or `BUILD.gn` Prebuilt Rule Targets for that prebuilt.
-   **Conceptual properties**:
    -   Provides one canonical build label per prebuilt artifact so duplicate
        fetch rules are not scattered across consumer directories.
    -   Enforces narrow `visibility` lists and consistent license metadata
        (`package(default_applicable_licenses = ["//:license"])` plus any
        prebuilt-specific `license()` target).
    -   Maintains unidirectional dependencies (`//src/...`, `//tools/...`,
        `//boards/...` depend on `//build/prebuilt/...`, never the reverse).
-   **What a Centralized Prebuilt Package is NOT**:
    -   Not the physical directory where CIPD extracts files (that logical path
        is `//prebuilt/<path>`, whereas `//build/prebuilt/<path>` holds tracked
        build files).
-   **Examples**:
    -   `//build/prebuilt/third_party/pyrefly/BUILD.bazel`
    -   `//build/prebuilt/connectivity/bluetooth/bt-host/BUILD.gn`
    -   `//build/prebuilt/cipd/BUILD.bazel` (transitional shared host-tool
        package pending migration into per-prebuilt mirrored directories).

### 3.4 Prebuilt Rule Target

-   **Definition**: A build target instantiated via `cipd_prebuilt_file()` or
    `cipd_prebuilt_directory()` in Bazel, or `cipd_prebuilt()` in GN, that
    ensures a logical `//prebuilt/...` path is fetched on demand during the
    build.
-   **Conceptual properties**:
    -   Takes a logical path under `//prebuilt/...` and depends on the Jiri
        snapshot so version rolls automatically re-trigger fetching.
    -   In GN, executes only in `default_toolchain` and exposes a `group()`
        redirect in non-default toolchains to avoid duplicate fetches.
    -   In Bazel, emits `DefaultInfo` (files and runfiles) plus
        `CipdPrebuiltInfo` recording the logical path.
-   **What a Prebuilt Rule Target is NOT**:
    -   Not an ambient filesystem read or load-time `glob(["prebuilt/..."])`.
    -   Not a Bazel repository rule running outside the action graph.
-   **Examples**:
    -   `//build/prebuilt/third_party/pyrefly:pyrefly`
    -   `//build/prebuilt/connectivity/bluetooth/bt-host:x64`

### 3.5 Staged Prebuilt Output

-   **Definition**: The file or directory materialized inside the build output
    directory by a Prebuilt Rule Target and passed into downstream build
    actions, compilers, or tests.
-   **Conceptual properties**:
    -   In Bazel, lives under `bazel-out/` and is referenced by consumers via
        label dependencies, `$(execpath //build/prebuilt/...)`, `$(rootpath ...)`,
        or runfiles.
    -   In GN, lives under `${cipd_prebuilt_root}/prebuilt/...` and is passed
        explicitly via `inputs`/`sources` and `rebase_path(..., root_build_dir)`
        alongside a `deps` edge on the `cipd_prebuilt()` target.
    -   Produces deterministic Ninja/Bazel dependency tracking without mutating
        source-tree timestamps.
-   **What a Staged Prebuilt Output is NOT**:
    -   Not a hardcoded `//prebuilt/...` source-tree path.
    -   Not a cache-internal metadata stamp (such as `.jiri_cache_hash`).

### 3.6 Runtime Tool Bundle

-   **Definition**: A host command or script packaged with `fx_host_tool()` or
    `fx_script_host_tool()` and registered in `fx_host_tools.json` so its
    prebuilt executables are staged on demand and isolated from ambient `PATH`.
-   **Conceptual properties**:
    -   Declares prebuilt binary dependencies via `runtime_tools = [...]`
        pointing to Centralized Prebuilt Packages.
    -   Exposes bundled binaries under `FX_RUNTIME_TOOLS_DIR` (`<tool>.runtime_dir/.bin`)
        while running with `FX_INJECT_PREBUILT_PATHS=0`.
    -   Allows developer scripts to shell out to prebuilt tools reliably
        without sourcing legacy `vars.sh` or reading `$FUCHSIA_DIR/prebuilt/`.
-   **What a Runtime Tool Bundle is NOT**:
    -   Not a legacy `tools/devshell/<cmd>` script relying on global
        `PREBUILT_*` environment variables.

### 3.7 Direct-Prebuilt Ratchet

-   **Definition**: The static presubmit check (`check_no_new_direct_prebuilts`
    in `//scripts/shac/prebuilts.star`, backed by `ratchet.py` and
    `languages.py`) preventing regressions back to raw `//prebuilt/...` paths.
-   **Conceptual properties**:
    -   Scans affected build files (`.gn`, `.gni`, `.bazel`, `.bzl`, `.cmake`,
        `CMakeLists.txt`), scripts (`.sh`, `.bash`, `.py`, `.star`, `.fx`,
        extensionless), and source files (`.c`, `.cc`, `.cpp`, `.h`, `.hpp`,
        `.rs`, `.go`, `.dart`).
    -   Ignores comments, paths inside `cipd_prebuilt*()` declarations,
        `${cipd_prebuilt_root}/prebuilt/...` staged GN paths, and legacy
        devshell `#### PREBUILTS=` / `#### EXECUTABLE=` headers.
    -   Emits language-specific remediation errors whenever a file's count of
        unmigrated references exceeds its Baseline Allowlist entry (default `0`
        for new files).
-   **What a Direct-Prebuilt Ratchet is NOT**:
    -   Not a runtime sandbox or build-system enforcement mechanism by itself;
        it prevents new unmigrated references from entering the repository
        during presubmit.

### 3.8 Baseline Allowlist

-   **Definition**: A sorted JSON object mapping repository-relative file paths
    to integer counts of legacy direct prebuilt references currently tolerated
    during migration.
-   **Conceptual properties**:
    -   Validated against `direct_prebuilt_allowlist.schema.json` during
        `fx build //build/prebuilt:tests`.
    -   Monotonically non-increasing: new files default to `0`, and counts are
        reduced or deleted via `ratchet.py --update-allowlists` as legacy
        callers migrate.
-   **What a Baseline Allowlist is NOT**:
    -   Not an exemption mechanism for newly authored targets or scripts.

## 4. How the Eight Concepts Fit Together

1.  A **Manifest Entry** pins a **CIPD Prebuilt Package** at a logical
    `prebuilt/...` path.
2.  A **Centralized Prebuilt Package** under `//build/prebuilt/<path>` wraps
    that logical path in a **Prebuilt Rule Target**.
3.  During a build, the **Prebuilt Rule Target** fetches the package on demand
    and produces a **Staged Prebuilt Output** inside the build output tree.
4.  Downstream GN/Bazel targets and build scripts consume the **Staged Prebuilt
    Output** via explicit label dependencies and CLI arguments, while developer
    `fx` scripts consume prebuilt binaries through a **Runtime Tool Bundle**.
5.  The **Direct-Prebuilt Ratchet** checks every change against the **Baseline
    Allowlist** so new code uses declared dependencies and legacy direct paths
    shrink monotonically over time.
