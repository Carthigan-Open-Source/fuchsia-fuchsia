# `readme/` - `README.fuchsia` Adapter & Ecosystem Generators Guide

`go.fuchsia.dev/fuchsia/tools/check-licenses/readme` (target
`//tools/check-licenses:readme`) wraps
`//tools/readme_fuchsia:readme_fuchsia_lib` with repository-aware metadata
lookup, ecosystem manifest fallbacks, `NOTICE.fuchsia` consolidation, and
config-backed policy validation.

## Package Structure & Dependencies

Depends on `//tools/check-licenses:pipeline`,
`//tools/readme_fuchsia:readme_fuchsia_lib`, `github.com/BurntSushi/toml`, and
`gopkg.in/yaml.v2`.

-   **`types.go`**: Re-exports `Readme` / `UnknownField` (`readme_fuchsia`) and
    `ReadmeSegment` / `ReadmeFile` (`pipeline`); defines the narrow `Config`
    interface (`IsSkipped`, `OutOfTreeReadmes`, `HasPolicyException`).
-   **`parser.go`**: Delegates `README.fuchsia` parsing to `readme_fuchsia` and
    adds `ParseAnyMetadata(path)` dispatching on `go.mod`, `Cargo.toml`,
    `pubspec.yaml`, or `README.fuchsia`.
-   **`formatter.go`**: Delegates `Format` directly to `readme_fuchsia.Format`.
-   **`validate.go`**: Wraps `readme_fuchsia.ValidateWithOptions`, honoring
    `ReadmeFuchsiaNeedsUpdate` (skips strict validation) and injecting a
    `HasMissingLicenseException` callback for `AllProjectsMustHaveALicense`.
    Also provides order-insensitive `DeclarationsMatch` /
    `DeclarationsMatchAll` helpers.
-   **`finder.go`**: `DiscoverProjects(rootDir, fuchsiaDir, config)` used by
    `project list`.
-   **`locator.go`**: `FindProjectReadme`, `IsProjectBoundary`,
    `ResolveProjectRoot`, `MatchReadme` (longest-prefix match on `Location`),
    and `IsManifestSubpackage`.
-   **`update.go`**: `UpdateWithClassifiedFiles`,
    `UpdateWithClassifiedFilesDryRun`, and `FilterClassifiedFiles` for
    synchronizing `License`, `License File`, `Generated Notice File`, and
    deduplicated `NOTICE.fuchsia` files.
-   **Ecosystem generators**: `rust.go` (`ParseCargoToml`), `dart.go`
    (`ParsePubspecYaml`), `golib.go` (`ParseGoMod`).
-   **Tests**: `dart_test.go`, `formatter_test.go`, `golib_test.go`,
    `locator_test.go`, `parser_test.go`, `rust_test.go`, `update_test.go`.

## Component Internals & Concerns

-   **Virtual README priority**: When both an out-of-tree Virtual README and an
    in-place `README.fuchsia` exist for the same logical directory, the Virtual
    README wins (with a warning to stderr).
-   **Subpackage manifest gating (`IsManifestSubpackage`)**: Only active under
    `/third_party/` or `/vendor/` (rejected under `/prebuilt/`), filtering out
    non-package directories (`example(s)`, `benchmark(s)`, `test(s)`, `interop`,
    `debug_extension`, `debug_extension_mv3`, `doc(s)`, `tools`, `misc`) past
    minimum depth, and capping `third_party/rust_crates/mirrors/<repo>` depth.
-   **`NOTICE.fuchsia` consolidation (`update.go`)**: Source-file license
    headers whose SPDX IDs are a subset of the project's primary license files
    are omitted; distinct source-file license texts are deduplicated and
    written to `NOTICE.fuchsia` with the list of covered files. Empty primary
    license files are tagged `"Unclassified"`.
-   **Ecosystem generator notes**:
    -   `rust.go`: Skips the `fuchsia-third-party` container, supports
        standalone `[package]`, workspace mirrors, and simple non-glob
        `[workspace].members`, defaulting URLs to `crates.io`.
    -   `dart.go`: Parses `pubspec.yaml`, defaulting URLs to `pub.dev`.
    -   `golib.go`: Line-scans `go.mod` `require` statements and produces only
        sub-project `Readme`s under `vendor/<modulePath>` (no root `Readme`).

## Which Concerns Live Here vs. Elsewhere

-   **Single-file `README.fuchsia` syntax, directive order, aliases, and field
    accessors live in `//tools/readme_fuchsia`**.
-   **Repository-level lookup, ecosystem fallbacks, and `NOTICE.fuchsia`
    generation live here**.

## Testing

```bash
fx bazel test --config=host //tools/check-licenses:readme_test
```
