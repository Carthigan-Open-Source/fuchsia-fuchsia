# `//build/prebuilt`

`//build/prebuilt` is Fuchsia's centralized home for on-demand CIPD prebuilt
build targets, the GN `cipd_prebuilt()` template, and the direct-prebuilt
migration ratchet. It ensures that build targets, tests, and developer scripts
declare explicit dependencies on CIPD packages instead of hardcoding raw
`//prebuilt/...` checkout paths.

## Using Prebuilts

-   **Core Rule Definitions**:
    -   Bazel rules: [`//build/bazel/rules/cipd_prebuilt.bzl`](/build/bazel/rules/cipd_prebuilt.bzl)
        (`cipd_prebuilt_file` and `cipd_prebuilt_directory`).
    -   GN template: [`cipd_prebuilt.gni`](cipd_prebuilt.gni) (`cipd_prebuilt`
        and `cipd_prebuilt_root`).
-   **`fx` Host Tools & Scripts**:
    -   For new `fx` subcommands and scripts that shell out to prebuilt
        binaries, package them with `fx_script_host_tool` / `fx_host_tool` and
        declare `runtime_tools` pointing at centralized `//build/prebuilt/...`
        targets. See
        [`//tools/devshell/.agents/skills/fx-host-tool/SKILL.md`](/tools/devshell/.agents/skills/fx-host-tool/SKILL.md).
-   **Centralized Package Layout**:
    -   New prebuilt build targets live under `//build/prebuilt/<path>`
        mirroring the corresponding `//prebuilt/<path>` checkout directory (for
        example,
        [`third_party/pyrefly/BUILD.bazel`](third_party/pyrefly/BUILD.bazel) or
        [`connectivity/bluetooth/bt-host/BUILD.gn`](connectivity/bluetooth/bt-host/BUILD.gn)).
        Existing shared host tools in [`cipd/BUILD.bazel`](cipd/BUILD.bazel)
        are a transitional package pending migration into mirrored directories.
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
-   [Design Docs](docs/designs/README.md): Conceptual design documents
    explaining non-trivial evolutions (*what* and *why*).
-   [Direct-Prebuilt Ratchet](on_demand_migration/scripts/ratchet/README.md):
    Language scanners, allowlist regeneration, and local verification commands.
-   [SHAC Baseline Allowlist](on_demand_migration/shac/README.md): Allowlist
    format and ratcheting workflow.
