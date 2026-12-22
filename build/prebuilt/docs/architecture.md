# `//build/prebuilt` System Architecture & Package Guide

`//build/prebuilt` hosts Fuchsia's GN `cipd_prebuilt()` template, centralized
per-prebuilt GN and Bazel packages, and the direct-prebuilt SHAC presubmit
ratchet. For enduring domain concepts (`CIPD Prebuilt Package`,
`Manifest Entry`, `Centralized Prebuilt Package`, `Prebuilt Rule Target`,
`Staged Prebuilt Output`, `Runtime Tool Bundle`, `Direct-Prebuilt Ratchet`, and
`Baseline Allowlist`), see [Ontology & Conceptual Model](ontology.md).

## 1. System Overview & Dependency Boundaries

All build and tool consumers depend inward on centralized packages under
`//build/prebuilt/...`; `//build/prebuilt/...` depends only on the prebuilt
rule implementations, Jiri snapshot metadata, and build platform constraints.

-   **Directed package and integration dependencies**:
    -   `//manifests/*` and `.jiri_root/bin/jiri`: Pin CIPD package names,
        versions, platform filters, and logical `prebuilt/...` paths, and
        fulfill `jiri fetch-package` requests.
    -   `//build/bazel/rules/cipd_prebuilt.bzl` and
        `//build/bazel/scripts/fetch_cipd_prebuilt.py`: Implement Bazel's
        `cipd_prebuilt_file()` and `cipd_prebuilt_directory()` rules and
        `CipdPrebuiltInfo` provider.
    -   `//build/prebuilt/cipd_prebuilt.gni` and
        `//build/prebuilt/fetch_cipd_prebuilt.sh`: Implement GN's
        `cipd_prebuilt()` template and staging wrapper.
    -   `//build/prebuilt/<path>/BUILD.{bazel,gn}`: Centralized packages
        instantiating `cipd_prebuilt*()` rules with narrow `visibility` and
        licensing metadata.
    -   `//build/bazel/rules/host/fx_host_tool.bzl`: Wraps binaries and scripts
        with `fx_host_tool` / `fx_script_host_tool`, consuming `CipdPrebuiltInfo`
        and staging `runtime_tools` into isolated `.runtime_dir/.bin`
        directories.
    -   `//scripts/shac/prebuilts.star`: SHAC check invoking
        `//build/prebuilt/on_demand_migration/scripts/ratchet/ratchet.py`
        against checked-in allowlists to block new raw `//prebuilt/...` paths.
-   **Unidirectional rule**: Never `load()` Starlark modules from `//src/` or
    depend on consumer packages from inside `//build/prebuilt/`.

## 2. Package Structure & File Inventory

-   **`cipd_prebuilt.gni`**: Defines `cipd_prebuilt_root` (the
    `default_toolchain` `root_gen_dir`), `cipd_prebuilt()`, and
    `cipd_prebuilt_license()`.
-   **`fetch_cipd_prebuilt.sh`**: Bash helper invoked by `cipd_prebuilt()`
    actions to call `jiri fetch-package` and materialize requested paths into
    `${cipd_prebuilt_root}/prebuilt/...`.
-   **`BUILD.gn`**: Self-tests (`:tests`) verifying cross-toolchain GN staging,
    `cipd_prebuilt_license()` SPDX generation, `host_test_data()`
    `test_runtime_deps` preservation, and `on_demand_migration:tests`.
-   **`METADATA.textproto` & `OWNERS`**: Issue-tracker governance metadata and
    directory ownership (`include /build/GIT_CLONE_FUCHSIA_OWNERS`).
-   **Mirrored prebuilt packages (`<path>/BUILD.bazel`, `<path>/BUILD.gn`)**:
    Centralized target packages mirroring `//prebuilt/<path>` (for example,
    `third_party/pyrefly/BUILD.bazel`, `third_party/jq/BUILD.bazel`,
    `connectivity/bluetooth/bt-host/BUILD.gn`, `third_party/edk2/BUILD.gn`,
    `third_party/pathspec-py3/BUILD.gn`, `third_party/qemu/BUILD.gn`).
-   **`on_demand_migration/`**:
    -   `schemas/direct_prebuilt_allowlist.schema.json`: JSON Schema validating
        allowlist structure during `fx build //build/prebuilt:tests`.
    -   `scripts/prebuilt_metrics/`: Standalone pin audit and cache invalidation
        probe (`parsers.py`, `prebuilt_metrics.py`) for Bazel and GN targets.
    -   `scripts/ratchet/languages.py`: Language-family classifiers,
        comment-stripping scanners, and per-language remediation messages.
    -   `scripts/ratchet/ratchet.py`: CLI checking affected files against
        allowlists (`--json`, `--files-from`) and regenerating allowlists
        (`--update-allowlists`).
    -   `shac/direct_prebuilt_allowlist.json`: Checked-in public baseline
        counts for `fuchsia.git`.

## 3. Build-System Fetching & Staging Mechanics

### 3.1 GN (`cipd_prebuilt.gni` & `fetch_cipd_prebuilt.sh`)

-   **Single-toolchain execution**: When `current_toolchain == default_toolchain`,
    `cipd_prebuilt()` emits an `action()` with mnemonic `FETCH`. In all other
    toolchains (such as `host_x64` or shared-library toolchains), it emits a
    `group()` with `public_deps = [ ":$target_name($default_toolchain)" ]` so
    each package is fetched and staged once per build.
-   **Cache invalidation**: Actions declare `//prebuilt/tools/jiri/jiri` and
    `build_info_files.jiri_snapshot` as `inputs` so any Jiri manifest roll
    re-triggers staging.
-   **In-source fast path and out-of-source staging for Ninja convergence**:
    When a requested path already exists under `//prebuilt/` (and, for
    directories, contains at least one entry other than `.jiri_cache_hash`),
    `fetch_cipd_prebuilt.sh` stages directly from `//prebuilt/...` without
    invoking `jiri fetch-package`. Otherwise, it invokes
    `jiri fetch-package -output-dir` into a per-invocation temporary directory
    (leaving `//prebuilt/` untouched). In both cases it copies requested paths
    (`cp -RfL`, without `-p`/`-a`) to `${cipd_prebuilt_root}/prebuilt/...` and
    strips `.jiri_cache_hash` stamps from staged directories. Because unrolled
    CIPD files can carry timestamps older than the latest Jiri snapshot,
    symlinks or hardlinks would appear stale to Ninja on every incremental build
    (violating
    [`//docs/development/build/ninja_no_op.md`](/docs/development/build/ninja_no_op.md)).
-   **Metadata & SPDX license collection**: Each target attaches
    `metadata.cipd_prebuilts` recording its label and checkout-relative `paths`,
    and disables `check_for_output_dir_leaks` and `repeatable` re-execution on
    multi-MB prebuilt payloads. Prebuilts carrying in-archive licenses mirror
    Bazel's build-graph pattern via `cipd_prebuilt_license()`, which stages the
    license file(s) with a private `cipd_prebuilt("${target_name}_text")`
    (`applicable_licenses = [ "//build/licenses:no_license" ]`) and exposes a
    `license(target_name)` target (optionally combining checked-in
    `extra_license_files`) attached via `applicable_licenses`. When explicit
    `applicable_licenses` are set, `BUILDCONFIG.gn` skips legacy source-tree
    `README.fuchsia` lookup, `generated_licenses_spdx()` materializes staged
    licenses via its metadata target's build edges, and `spdx_writer.py`
    canonicalizes staged `cipd_prebuilt_root` `crossRefs` back to
    `prebuilt/...` URLs.

### 3.2 Bazel (`cipd_prebuilt.bzl` & `fetch_cipd_prebuilt.py`)

-   **Action execution requirements**: `cipd_prebuilt_file()` and
    `cipd_prebuilt_directory()` execute `//build/bazel/scripts:fetch_cipd_prebuilt.py`
    with local-only, `"no-sandbox": "1"`, and `"requires-network": "1"`
    execution requirements. When the requested path already exists in
    `$FUCHSIA_DIR/prebuilt/` (and, for directories, contains at least one entry
    other than `.jiri_cache_hash`), `fetch_cipd_prebuilt.py` skips
    `jiri fetch-package` and copies directly from `$FUCHSIA_DIR/prebuilt/`
    into `bazel-out/` (avoiding hardlinks so Bazel's
    `--experimental_writable_outputs` does not mutate read-only checkout or
    CIPD files in place). Otherwise, it runs `jiri fetch-package -output-dir`
    into a per-invocation temporary directory without touching `//prebuilt/`,
    strips `.jiri_cache_hash` stamps, and hardlinks fetched files into
    `bazel-out/` without hitting cross-mount `EXDEV` copies.
-   **Outputs and providers**:
    -   `cipd_prebuilt_file` declares a single output file (defaulting to the
        checkout-relative path, or overridden via `out = "..."`).
    -   `cipd_prebuilt_directory` declares a Bazel TreeArtifact directory.
    -   Both return `DefaultInfo(files = ..., runfiles = ...)` and
        `CipdPrebuiltInfo(source_rel_path = ...)` (used by `fx_host_tool` to
        identify CIPD prebuilts).
-   **Cache invalidation**: Both rules depend on `//build/info:jiri_snapshot`
    so package version rolls invalidate cached fetch actions.

## 4. Cross-Cutting Flows

### 4.1 `fx` Host Tools & Runtime Tool Bundles

1.  A tool author packages a script or binary with `fx_script_host_tool` or
    `fx_host_tool` (from `//build/bazel/rules/host:defs.bzl`), listing
    centralized `//build/prebuilt/...` targets in `runtime_tools` (or `binary`).
2.  `fx registry add` records the command in `fx_host_tools.json`.
3.  On invocation, `fx` builds the Bazel target on demand into
    `out/_fx_host_tools/<cmd>` and stages `runtime_tools` into
    `out/_fx_host_tools/<cmd>.runtime_dir/.bin`.
4.  `fx`'s dispatch layer sets `FX_INJECT_PREBUILT_PATHS=0` and strips ambient
    checkout prebuilt directories from `PATH` before invoking the staged
    launcher; the generated launcher exports `FX_RUNTIME_TOOLS_DIR` (and
    prepends it to `PATH`) whenever `runtime_tools` is non-empty, preventing
    accidental fallback to ambient checkout prebuilts.

### 4.2 Legacy Devshell Metadata Headers

1.  For legacy scripts still located under `//tools/devshell/`,
    `//tools/devshell/lib/fx-cmd-locator.sh` parses `#### EXECUTABLE=...` and
    `#### PREBUILTS=...` header comments before running the command.
2.  Expanded `//prebuilt/...` paths are passed to `fx-ensure-prebuilt` (and
    scripts with flag-gated dependencies may also call `fx-ensure-prebuilt` at
    runtime). Currently, `fx-ensure-prebuilt` validates and deduplicates paths
    and optionally logs `jiri fetch-package` commands to
    `out/.on-demand-fetch-log` when `FX_ON_DEMAND_PREBUILTS_LOG_FETCHES` is
    enabled, returning `0` as a pending placeholder before direct
    `jiri fetch-package` invocation is enabled.

### 4.3 SHAC Direct-Prebuilt Ratchet

1.  `//scripts/shac/prebuilts.star` filters `ctx.scm.affected_files()` using
    the exclusion prefixes, basenames, and suffixes mirrored in `languages.py`.
2.  SHAC invokes `ratchet.py --root <repo> --json --files-from <manifest>`.
3.  `ratchet.py` classifies each file via `languages.match_language_family()`,
    strips comments and approved blocks (`cipd_prebuilt*()`,
    `${cipd_prebuilt_root}/prebuilt/...`, and legacy devshell headers), and
    compares the match count against `direct_prebuilt_allowlist.json` (default
    `0` for new files).
4.  Any match beyond the baseline emits an inline SHAC error with
    language-specific remediation guidance.

## 5. Which Concerns Live Here vs. Elsewhere

-   **`//build/prebuilt` owns**:
    -   Centralized `//build/prebuilt/<path>` GN and Bazel prebuilt packages.
    -   The GN `cipd_prebuilt()` template and `fetch_cipd_prebuilt.sh` wrapper.
    -   The direct-prebuilt ratchet scanner (`languages.py`, `ratchet.py`),
        JSON Schema, and public `fuchsia.git` baseline allowlist.
    -   The prebuilt pin probe (`on_demand_migration/scripts/prebuilt_metrics/`).
-   **`//build/bazel/rules` and `//build/bazel/scripts` own**:
    -   Bazel `cipd_prebuilt_file()` / `cipd_prebuilt_directory()` rule
        definitions, `fetch_cipd_prebuilt.py`, and `fx_host_tool` /
        `fx_script_host_tool` packaging rules.
-   **`//scripts/shac/prebuilts.star` owns**:
    -   SHAC check registration, SCM affected-file filtering, and finding
        emission.
-   **`//tools/devshell` owns**:
    -   `fx` command dispatch, `fx_host_tools.json` registry management, and
        legacy `fx-cmd-locator.sh` / `fx-ensure-prebuilt` support.
-   **`//manifests/` and `jiri` own**:
    -   CIPD package version pinning, platform filters, cache locking, and
        actual package downloads (`jiri fetch-package`).

## 6. Testing

-   **Include GN tests in the build graph** if not already configured:
    `fx add-test //build/prebuilt:tests` (or
    `fx add-host-test //build/prebuilt/on_demand_migration/scripts/ratchet:tests`
    when adding only the ratchet host tests).
-   **Build-time GN staging, `host_test_data()`, and allowlist JSON schema
    checks**: `fx build //build/prebuilt:tests` executes
    `verify_cipd_prebuilt_test`, `verify_cipd_prebuilt_host_test_data_test`,
    and `direct_prebuilt_allowlist.json` schema validation, and builds
    `languages_test` and `ratchet_test` without running them.
-   **Ratchet Python unit tests**: Run `languages_test` and `ratchet_test` via
    `fx test //build/prebuilt/on_demand_migration/scripts/ratchet` (omitting
    `:tests` so `fx test` matches both leaf `python_host_test` targets), or
    invoke `unittest` directly without a GN build:
    `./scripts/fuchsia-vendored-python -m unittest discover -s build/prebuilt/on_demand_migration/scripts/ratchet -p '*_test.py' -v`.
-   **Prebuilt pin probe Python unit tests**: Run via
    `fx test //build/prebuilt/on_demand_migration/scripts/prebuilt_metrics`, or
    invoke `unittest` directly without a GN build:
    `./scripts/fuchsia-vendored-python -m unittest discover -s build/prebuilt/on_demand_migration/scripts/prebuilt_metrics -p '*_test.py' -v`.
-   **Bazel fetch helper tests**:
    `fx bazel test --config=host //build/bazel/scripts:fetch_cipd_prebuilt_test`
    (or `./scripts/fuchsia-vendored-python -m unittest build/bazel/scripts/fetch_cipd_prebuilt_test.py -v`).
-   **SHAC Starlark integration tests**:
    `fx bazel test --config=host //scripts/shac/tests:prebuilts_test`.
