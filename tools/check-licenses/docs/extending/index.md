# Extending `check-licenses`

`check-licenses` separates the Go compliance engine from repository-scoped
configurations, patterns, and virtual metadata so most policy updates and
partner onboarding require data changes rather than code edits.

## Extension Points

-   **[Vendor & Repository Overlays (`overlays.md`)](overlays.md)**: Mirror the
    `assets/` layout in a companion `vendor/<name>/tools/check-licenses/`
    repository so private patterns, allowlists, policy exceptions, and virtual
    `README.fuchsia` files stay out of public `fuchsia.git`.
-   **[Patterns, Allowlists & Policy Configs (`patterns_and_policies.md`)](patterns_and_policies.md)**:
    Add license classifier patterns (`assets/patterns/`), license allowlists
    (`assets/configs/allowed_licenses/`), policy exceptions
    (`assets/configs/policy_exceptions/`), project barriers (`barriers/`), skip
    rules (`skips/`), and scanned file extensions (`target_extensions/`,
    `copyright_extensions/`).
-   **[Ecosystem Generators & Pipeline Stages (`ecosystems_and_stages.md`)](ecosystems_and_stages.md)**:
    Add synthetic `README.fuchsia` generators under `readme/`, adjust pipeline
    stages under `stages/`, or add new `pipeline.Renderer` implementations under
    `stages/report/`.

## Where Does My Change Belong?

-   **Public open-source package or general Fuchsia rule**:
    `//tools/check-licenses/assets/` in `fuchsia.git`.
-   **Private or partner package (under `vendor/<name>/` or internal Jiri
    manifest)**: `vendor/<name>/tools/check-licenses/assets/` in that owning
    repository. Never commit private paths, proprietary license texts, or
    restricted terms into `fuchsia.git`.
-   **`README.fuchsia` file syntax or directive schema change**:
    [`//tools/readme_fuchsia`](/tools/readme_fuchsia/docs/architecture.md)
    first, then update `//tools/check-licenses/readme/` only if integration
    behavior changes.
-   **Build-time GN SPDX collection (`license()` / `applicable_licenses`)**:
    [`//build/licenses`](/build/licenses/AGENTS.md).
-   **Bazel SDK license rules (`@rules_license` aspects)**:
    [`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`](/build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl).
