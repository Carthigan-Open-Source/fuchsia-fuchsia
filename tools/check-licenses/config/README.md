# `config/` - Configuration & Overlay Assembly Guide

`go.fuchsia.dev/fuchsia/tools/check-licenses/config` (target
`//tools/check-licenses:config`) assembles `MasterConfig` from `config.json`,
public and vendor `assets/` overlays, and Jiri XML manifests, and implements
JSON mutators for `allowlist add` and `policy add`. See
[`docs/extending/overlays.md`](../docs/extending/overlays.md) and
[`docs/extending/patterns_and_policies.md`](../docs/extending/patterns_and_policies.md)
for authoring conventions.

## Package Structure & Dependencies

Depends on `stages/discover`, `stages/boundary`, `stages/classify`,
`stages/validate`, and `readme`.

-   **`types.go`**: Defines `MasterConfig`, `ConfigFile`, `SkipEntry`,
    `ExtensionEntry`, `BarrierEntry`, `AllowlistEntry`, bug-requirement check
    (`IsBugRequired`), overlay routing (`AssetRootFor`, `ConfigRootFor`,
    `ReadmeRootFor`, `ResolveReadmeWritePath`), path validation, license
    category lookup, and legacy check-name aliases.
-   **`builder.go`**: Implements `Builder.Assemble()` and `LoadManifests()` to
    inspect Jiri XML files (`manifests/`, `integration/`), recursively walk
    `config.json` includes in order, merge `ConfigFile` entries, and populate
    `OutOfTreeReadmes` and `LicenseCategories`.
-   **`allowlist.go`**: Implements `FindProjectBasename` and
    `(*MasterConfig).AddAllowlistEntry` (writing 4-space-indented JSON under
    `<ConfigRootFor>/allowed_licenses/<category>/<license>/<basename>.json`).
-   **`policy.go`**: Implements `(*MasterConfig).AddPolicyException` (writing
    under `<ConfigRootFor>/policy_exceptions/<checkName>/<basename>.json`).
-   **`builder_test.go`**: Unit tests for config loading, merging, manifests,
    and routing.

## Component Internals & Concerns

-   **Unified `ConfigFile` schema**: Any `.json` file under an included
    overlay's `configs/` subtree (excluding `template.json` and `config.json`)
    may declare `includes`, `skips`, `target_extensions`,
    `copyright_extensions`, `barriers`, `policy_exceptions`, or
    `allowed_licenses`. Decoding is strict (`DisallowUnknownFields` and no
    trailing JSON tokens); `.json` files outside `configs/` (such as auxiliary
    allowlists outside `configs/`) are ignored.
-   **Merge semantics**:
    -   Missing optional `includes` entries are silently skipped.
    -   `skips`, `barriers`, `target_extensions`, `copyright_extensions` merge
        by set union.
    -   `policy_exceptions`, `allowed_licenses`, and `OutOfTreeReadmes` merge
        in include order (later overlays overwrite earlier ones on identical
        keys).
    -   After processing `config.json`, `builder.go` scans any un-included
        `vendor/*/tools/check-licenses/assets` directories for missing
        `OutOfTreeReadmes` and license categories only (it does not parse their
        JSON configs).
-   **Private project routing (`AssetRootFor`)**: Routes `vendor/<name>/...` to
    `vendor/<name>/tools/check-licenses/assets` if present, otherwise routes
    `vendor/` and private Jiri projects (manifest path containing `/internal`,
    or name prefixed with `fuchsia_internal/` or `vendor/`) to
    `vendor/google/tools/check-licenses/assets`, and everything else to
    `tools/check-licenses/assets`.
-   **Bug-requirement quirk**: `ConfigFile.IsBugRequired` exempts
    `default.json`, `hidden_dirs.json`, `test_dirs.json`, and
    `bazel_vendor.json` (plus `require_bug: false` / `is_baseline: true`),
    whereas skip validation in `builder.go` checks its own hardcoded list
    (omitting `hidden_dirs.json`).
-   **`PatternDirs` default**: `NewMasterConfig` initializes
    `Classify.PatternDirs` with both public `assets/patterns` and
    `vendor/google/tools/check-licenses/assets/patterns`.

## Which Concerns Live Here vs. Elsewhere

-   **Overlay discovery, merging, privacy classification, and JSON config
    writes live here**.
-   **Evaluating policy rules against files lives in `stages/validate/`**;
    loading `.txt` classifier snippets lives in `stages/classify/`.

## Testing

```bash
fx bazel test --config=host //tools/check-licenses:config_test
```
