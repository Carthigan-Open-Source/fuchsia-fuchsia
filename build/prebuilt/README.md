# `//build/prebuilt`

`//build/prebuilt` is Fuchsia's centralized home for on-demand CIPD prebuilt
build targets, the GN `cipd_prebuilt()` template, and the direct-prebuilt
migration ratchet. It ensures that build targets, tests, and developer scripts
declare explicit dependencies on CIPD packages instead of hardcoding raw
`//prebuilt/...` checkout paths.

## Using Prebuilts

-   **Consumer How-To Guides**:
    -   [Using Prebuilts in Bazel and GN Builds (`docs/users/build_targets.md`)](docs/users/build_targets.md):
        Declaring and consuming centralized `//build/prebuilt/<path>` targets
        with `cipd_prebuilt_file()`, `cipd_prebuilt_directory()`, and
        `cipd_prebuilt()`, handling visibility, licenses, platform constraints,
        and dual-built (`bazel2gn`) directories.
    -   [Using Prebuilts in Scripts and Host Tools (`docs/users/scripts_and_tools.md`)](docs/users/scripts_and_tools.md):
        Wiring prebuilt binaries into build scripts, host tests, new
        `fx_script_host_tool` commands (`runtime_tools` and
        `FX_RUNTIME_TOOLS_DIR`), legacy devshell scripts, and standalone
        helpers.
-   **Core Rule Definitions**:
    -   Bazel rules: [`//build/bazel/rules/cipd_prebuilt.bzl`](/build/bazel/rules/cipd_prebuilt.bzl)
        (`cipd_prebuilt_file` and `cipd_prebuilt_directory`).
    -   GN templates: [`cipd_prebuilt.gni`](cipd_prebuilt.gni) (`cipd_prebuilt`,
        `cipd_prebuilt_license`, and `cipd_prebuilt_root`).
-   **Centralized Package Layout**:
    -   Prebuilt build targets live under `//build/prebuilt/<path>`
        mirroring the corresponding `//prebuilt/<path>` checkout directory (for
        example,
        [`third_party/pyrefly/BUILD.bazel`](third_party/pyrefly/BUILD.bazel) or
        [`connectivity/bluetooth/bt-host/BUILD.gn`](connectivity/bluetooth/bt-host/BUILD.gn)).
    -   Never hardcode raw `//prebuilt/...`, relative `prebuilt/...`, or
        `${PREBUILT_...}` paths in new build files, source files, or scripts;
        SHAC enforces this via `check_no_new_direct_prebuilts`.

## Developing `//build/prebuilt`

-   [Engineering Guide (`AGENTS.md`)](AGENTS.md): Engineering principles, build
    and test commands, and complete documentation index.
-   [Ontology & Conceptual Model](docs/ontology.md): Canonical definitions and
    relationships for `CIPD Prebuilt Package`, `Manifest Entry`,
    `Centralized Prebuilt Package`, `Prebuilt Rule Target`,
    `Staged Prebuilt Output`, `Runtime Tool Bundle`, `Direct-Prebuilt Ratchet`,
    and `Baseline Allowlist`.
-   [System Architecture & Package Guide](docs/architecture.md): Dependency
    boundaries, file-by-file inventory, GN/Bazel staging mechanics, `fx`
    runtime tool bundles, SHAC ratchet flow, and concern ownership.
-   [Design Docs](docs/designs/README.md): Conceptual design documents
    explaining non-trivial evolutions (*what* and *why*), starting with
    [0001: On-Demand CIPD Prebuilts](docs/designs/0001-on-demand-cipd-prebuilts.md).
-   [Prebuilt Pin Probe](on_demand_migration/scripts/prebuilt_metrics/README.md):
    Auditing CIPD pin inputs and probing Bazel and GN cache invalidation.
-   [Direct-Prebuilt Ratchet](on_demand_migration/scripts/ratchet/README.md):
    Language scanners, allowlist regeneration, and local verification commands.
-   [SHAC Baseline Allowlist](on_demand_migration/shac/README.md): Allowlist
    format and ratcheting workflow.
